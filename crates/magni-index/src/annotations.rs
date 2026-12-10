//! K3: sidecar annotations wired into the index — identity tracking on file-system events,
//! tag merging with the K1 link graph, and the public annotation API.

use crate::manager::IndexManager;
use anyhow::{Context, Result, anyhow};
use magni_annot::{Annotations, FileMeta, FileRow};
use magni_core::{
    FileAnnotations, FileRecord, Highlight, HighlightInput, ImportMode, ImportStats, SavedSearch,
    TagCount, VolumeId, VolumeInfo,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const ANNOTATIONS_FILE: &str = "annotations.sqlite";

/// Lazily opened annotation database.
pub(crate) enum AnnotState {
    Unopened,
    Open(Box<Annotations>),
    /// Opening failed (e.g. a newer schema); reported on every explicit request.
    Failed(String),
}

impl IndexManager {
    pub fn annotations_path(&self) -> PathBuf {
        self.data_dir().join(ANNOTATIONS_FILE)
    }

    /// Run `f` against the annotation store, opening (and creating) it on first use.
    fn with_annot<T>(&self, f: impl FnOnce(&mut Annotations) -> Result<T>) -> Result<T> {
        let mut guard = self.annotations.lock();
        if matches!(*guard, AnnotState::Unopened) {
            *guard = match Annotations::open_sqlite(&self.annotations_path()) {
                Ok(a) => AnnotState::Open(Box::new(a)),
                Err(e) => AnnotState::Failed(format!("{e:#}")),
            };
        }
        match &mut *guard {
            AnnotState::Open(a) => f(a),
            AnnotState::Failed(msg) => Err(anyhow!("annotation database unavailable: {msg}")),
            AnnotState::Unopened => unreachable!(),
        }
    }

    /// Like [`Self::with_annot`] for background hooks: never creates the database, never errors
    /// loudly. Returns `None` if there is no annotation database (yet).
    fn with_existing_annot<T>(&self, f: impl FnOnce(&mut Annotations) -> Result<T>) -> Option<T> {
        {
            let guard = self.annotations.lock();
            if matches!(*guard, AnnotState::Unopened) && !self.annotations_path().exists() {
                return None;
            }
        }
        match self.with_annot(f) {
            Ok(v) => Some(v),
            Err(err) => {
                tracing::warn!(error = %err, "annotation tracking failed");
                None
            }
        }
    }

    // ------------------------------------------------------------------ event hooks

    pub(crate) fn annot_seen(&self, volume_id: &VolumeId, record: &FileRecord, root: &Path) {
        if record.is_dir {
            return;
        }
        let full = root.join(&record.rel_path);
        let relinked = self.with_existing_annot(|a| {
            if !a.interested(&volume_id.0, &record.rel_path, record.size) {
                return Ok(None);
            }
            a.file_seen(&FileMeta {
                volume_id: &volume_id.0,
                rel_path: &record.rel_path,
                full_path: &full,
                size: record.size,
                mtime_ms: record.mtime_ms,
            })
        });
        if let Some(Some(r)) = relinked {
            tracing::info!(volume = %r.volume_id, from = %r.from, to = %r.to, "re-linked annotations of moved file");
        }
    }

    pub(crate) fn annot_gone(&self, volume_id: &VolumeId, rel_path: &str, is_dir: bool) {
        self.with_existing_annot(|a| a.file_gone(&volume_id.0, rel_path, is_dir));
    }

    /// After a full scan: mark vanished annotated files missing, refresh changed ones, and try to
    /// re-link orphans against same-size files on this volume.
    pub fn reconcile_annotations(&self, volume_id: &VolumeId) {
        let Some(root) = self
            .partitions
            .read()
            .get(volume_id)
            .and_then(|p| p.info.mount_point.clone())
        else {
            return;
        };
        let relinked = self.with_existing_annot(|a| {
            {
                let pguard = self.partitions.read();
                let Some(part) = pguard.get(volume_id) else {
                    return Ok(Vec::new());
                };
                let lookup = |rel: &str| {
                    part.lookup(rel)
                        .filter(|r| !r.is_dir)
                        .map(|r| (r.size, r.mtime_ms))
                };
                a.reconcile_volume(&volume_id.0, &root, &lookup)?;
            }
            if !a.has_orphans() {
                return Ok(Vec::new());
            }
            let sizes: HashSet<u64> = a.orphan_sizes().collect();
            let candidates: Vec<FileRecord> = {
                let pguard = self.partitions.read();
                let Some(part) = pguard.get(volume_id) else {
                    return Ok(Vec::new());
                };
                part.export_records()
                    .into_iter()
                    .filter(|r| !r.is_dir && sizes.contains(&r.size))
                    .filter(|r| !a.is_annotated(&volume_id.0, &r.rel_path))
                    .collect()
            };
            let mut out = Vec::new();
            for rec in candidates {
                if !a.has_orphans() {
                    break;
                }
                let full = root.join(&rec.rel_path);
                if let Some(r) = a.file_seen(&FileMeta {
                    volume_id: &volume_id.0,
                    rel_path: &rec.rel_path,
                    full_path: &full,
                    size: rec.size,
                    mtime_ms: rec.mtime_ms,
                })? {
                    out.push(r);
                }
            }
            Ok(out)
        });
        for r in relinked.unwrap_or_default() {
            tracing::info!(volume = %r.volume_id, from = %r.from, to = %r.to, "re-linked annotations of moved file");
        }
    }

    // ------------------------------------------------------------------ helpers

    /// Locate an existing file: volume, canonical rel path, size, mtime, full path.
    fn locate_file(&self, path: &Path) -> Result<(VolumeInfo, String, u64, i64, PathBuf)> {
        let (info, rel) = self
            .locate(path)
            .ok_or_else(|| anyhow!("{} is not inside an indexed folder or drive", path.display()))?;
        let md = std::fs::metadata(path).with_context(|| format!("{}", path.display()))?;
        if md.is_dir() {
            return Err(anyhow!("{} is a folder; annotations attach to files", path.display()));
        }
        let rel = self
            .partitions
            .read()
            .get(&info.id)
            .and_then(|p| p.lookup(&rel))
            .map(|r| r.rel_path)
            .unwrap_or(rel);
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        Ok((info, rel, md.len(), mtime, path.to_path_buf()))
    }

    fn volume_info(&self, volume_id: &str) -> Option<VolumeInfo> {
        self.partitions
            .read()
            .get(&VolumeId(volume_id.to_string()))
            .map(|p| p.info.clone())
    }

    fn finish(&self, mut fa: FileAnnotations) -> FileAnnotations {
        if let Some(info) = self.volume_info(&fa.volume_id) {
            fa.full_path = info.resolve_path(&fa.rel_path);
            fa.file_tags = self
                .links
                .read()
                .get(&info.id)
                .and_then(|li| li.note_tags(&fa.rel_path).map(<[String]>::to_vec))
                .unwrap_or_default();
        }
        fa
    }

    fn mutate(
        &self,
        path: &Path,
        f: impl FnOnce(&mut Annotations, &FileMeta<'_>) -> Result<FileAnnotations>,
    ) -> Result<FileAnnotations> {
        let (info, rel, size, mtime, full) = self.locate_file(path)?;
        let meta = FileMeta {
            volume_id: &info.id.0,
            rel_path: &rel,
            full_path: &full,
            size,
            mtime_ms: mtime,
        };
        let fa = self.with_annot(|a| f(a, &meta))?;
        Ok(self.finish(fa))
    }

    // ------------------------------------------------------------------ public API

    /// Sidecar annotations of a file plus its own (frontmatter / inline) tags.
    pub fn annotations(&self, path: &Path) -> Result<FileAnnotations> {
        let (info, rel) = self
            .locate(path)
            .ok_or_else(|| anyhow!("{} is not inside an indexed folder or drive", path.display()))?;
        let rel = self
            .partitions
            .read()
            .get(&info.id)
            .and_then(|p| p.lookup(&rel))
            .map(|r| r.rel_path)
            .unwrap_or(rel);
        let existing = if self.annotations_path().exists()
            || !matches!(*self.annotations.lock(), AnnotState::Unopened)
        {
            self.with_annot(|a| a.get(&info.id.0, &rel))?
        } else {
            None
        };
        let fa = existing.unwrap_or_else(|| FileAnnotations {
            volume_id: info.id.0.clone(),
            rel_path: rel,
            ..Default::default()
        });
        Ok(self.finish(fa))
    }

    pub fn add_tags(&self, path: &Path, tags: &[String]) -> Result<FileAnnotations> {
        self.mutate(path, |a, m| a.add_tags(m, tags))
    }

    pub fn remove_tags(&self, path: &Path, tags: &[String]) -> Result<FileAnnotations> {
        let (info, rel) = self
            .locate(path)
            .ok_or_else(|| anyhow!("{} is not inside an indexed folder or drive", path.display()))?;
        let fa = self.with_annot(|a| a.remove_tags(&info.id.0, &rel, tags))?;
        Ok(self.finish(fa))
    }

    pub fn set_note(&self, path: &Path, note: Option<&str>) -> Result<FileAnnotations> {
        self.mutate(path, |a, m| a.set_note(m, note))
    }

    pub fn add_highlight(&self, path: &Path, input: HighlightInput) -> Result<Highlight> {
        let (info, rel, size, mtime, full) = self.locate_file(path)?;
        self.with_annot(|a| {
            a.add_highlight(
                &FileMeta {
                    volume_id: &info.id.0,
                    rel_path: &rel,
                    full_path: &full,
                    size,
                    mtime_ms: mtime,
                },
                input,
            )
        })
    }

    pub fn remove_highlight(&self, id: i64) -> Result<bool> {
        self.with_annot(|a| a.remove_highlight(id))
    }

    pub fn saved_searches(&self) -> Result<Vec<SavedSearch>> {
        if !self.annotations_path().exists()
            && matches!(*self.annotations.lock(), AnnotState::Unopened)
        {
            return Ok(Vec::new());
        }
        self.with_annot(|a| a.saved_searches())
    }

    pub fn put_saved_search(
        &self,
        name: &str,
        query: &str,
        mode: Option<String>,
        scope: Option<String>,
    ) -> Result<SavedSearch> {
        self.with_annot(|a| a.put_saved_search(name, query, mode, scope))
    }

    pub fn delete_saved_search(&self, name: &str) -> Result<bool> {
        self.with_annot(|a| a.delete_saved_search(name))
    }

    /// Annotated files that vanished and were not re-found.
    pub fn missing_annotations(&self) -> Result<Vec<FileAnnotations>> {
        let rows = self.with_annot(|a| {
            a.missing()?
                .into_iter()
                .map(|r| a.get(&r.volume_id, &r.rel_path).map(Option::unwrap_or_default))
                .collect::<Result<Vec<_>>>()
        })?;
        Ok(rows.into_iter().map(|fa| self.finish(fa)).collect())
    }

    /// Forget annotations of files missing for longer than `older_than_days` (None = all).
    pub fn prune_missing_annotations(&self, older_than_days: Option<u32>) -> Result<usize> {
        let cutoff = match older_than_days {
            None => i64::MAX,
            Some(d) => chrono::Utc::now().timestamp_millis() - i64::from(d) * 86_400_000,
        };
        self.with_annot(|a| a.prune_missing(cutoff))
    }

    pub fn export_annotations(&self) -> Result<String> {
        self.with_annot(|a| a.export_json())
    }

    pub fn import_annotations(&self, json: &str, mode: ImportMode) -> Result<ImportStats> {
        self.with_annot(|a| a.import_json(json, mode))
    }

    // ------------------------------------------------------------------ merged tag views

    /// Present annotated files with user tags: `(volume_id, rel_path, tags)`.
    fn user_tagged(&self) -> Vec<(String, String, Vec<String>)> {
        let rows: Vec<(FileRow, Vec<String>)> = if self.annotations_path().exists()
            || !matches!(*self.annotations.lock(), AnnotState::Unopened)
        {
            self.with_annot(|a| a.tagged_files()).unwrap_or_else(|err| {
                tracing::warn!(error = %err, "reading annotation tags failed");
                Vec::new()
            })
        } else {
            Vec::new()
        };
        rows.into_iter()
            .filter(|(r, _)| r.missing_since_ms.is_none())
            .map(|(r, t)| (r.volume_id, r.rel_path, t))
            .collect()
    }

    /// Resolve a tag scope: the containing note collection's root, else the path itself (folder).
    fn tag_scope(&self, path: &Path) -> Result<(VolumeInfo, String, bool)> {
        let (info, rel) = self
            .locate(path)
            .ok_or_else(|| anyhow!("{} is not inside an indexed folder or drive", path.display()))?;
        let root = self
            .links
            .read()
            .get(&info.id)
            .and_then(|li| li.collection_root_of(&rel));
        Ok(match root {
            Some(r) => (info, r, true),
            None => (info, rel, false),
        })
    }

    /// Tag counts merged from note tags (K1) and user tags (K3); each file counts a tag once.
    /// `scope` limits to the containing collection, or to a folder.
    pub fn tags(&self, scope: Option<&Path>) -> Result<Vec<TagCount>> {
        let scope = scope.map(|p| self.tag_scope(p)).transpose()?;
        // (volume, lowercase rel) -> lowercase tag -> display tag
        let mut per_file: HashMap<(String, String), BTreeMap<String, String>> = HashMap::new();
        let mut add = |vol: &str, rel: &str, tags: &[String]| {
            let set = per_file
                .entry((vol.to_string(), rel.to_lowercase()))
                .or_default();
            for t in tags {
                set.entry(t.to_lowercase()).or_insert_with(|| t.clone());
            }
        };
        for (vol, rel, tags) in self.user_tagged() {
            if let Some((info, root, _)) = &scope {
                if info.id.0 != vol || !within(root, &rel) {
                    continue;
                }
            }
            add(&vol, &rel, &tags);
        }
        {
            let lguard = self.links.read();
            for (vid, li) in lguard.iter() {
                let only_root = match &scope {
                    Some((info, root, true)) if &info.id == vid => Some(root.as_str()),
                    Some((info, root, false)) if &info.id == vid => {
                        for (rel, tags) in li.tagged_notes(None) {
                            if within(root, rel) {
                                add(&vid.0, rel, tags);
                            }
                        }
                        continue;
                    }
                    Some(_) => continue,
                    None => None,
                };
                for (rel, tags) in li.tagged_notes(only_root) {
                    add(&vid.0, rel, tags);
                }
            }
        }
        let mut counts: HashMap<String, TagCount> = HashMap::new();
        for set in per_file.into_values() {
            for (key, display) in set {
                counts
                    .entry(key)
                    .and_modify(|c| c.count += 1)
                    .or_insert(TagCount { tag: display, count: 1 });
            }
        }
        let mut out: Vec<TagCount> = counts.into_values().collect();
        out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.tag.cmp(&b.tag)));
        Ok(out)
    }

    /// Full paths of files tagged `tag` (nested `tag/child` included), from note tags and user tags.
    pub fn notes_by_tag(&self, tag: &str, scope: Option<&Path>) -> Result<Vec<String>> {
        let scope = scope.map(|p| self.tag_scope(p)).transpose()?;
        let wanted = tag.trim().trim_start_matches('#').to_lowercase();
        let nested = format!("{wanted}/");
        let matches = |t: &String| {
            let t = t.to_lowercase();
            t == wanted || t.starts_with(&nested)
        };
        let mut out: BTreeMap<String, String> = BTreeMap::new();
        let mut push = |info: &VolumeInfo, rel: &str| {
            let full = info.resolve_path(rel);
            out.entry(full.to_lowercase()).or_insert(full);
        };
        for (vol, rel, tags) in self.user_tagged() {
            if !tags.iter().any(matches) {
                continue;
            }
            if let Some((info, root, _)) = &scope {
                if info.id.0 != vol || !within(root, &rel) {
                    continue;
                }
            }
            if let Some(info) = self.volume_info(&vol) {
                push(&info, &rel);
            }
        }
        let pguard = self.partitions.read();
        let lguard = self.links.read();
        for (vid, li) in lguard.iter() {
            let Some(part) = pguard.get(vid) else { continue };
            if scope.as_ref().is_some_and(|(info, _, _)| &info.id != vid) {
                continue;
            }
            for (rel, tags) in li.tagged_notes(None) {
                if let Some((_, root, _)) = &scope {
                    if !within(root, rel) {
                        continue;
                    }
                }
                if tags.iter().any(matches) {
                    push(&part.info, rel);
                }
            }
        }
        Ok(out.into_values().collect())
    }
}

/// `rel` is `root` or inside it (case-insensitive; empty root = whole volume).
fn within(root: &str, rel: &str) -> bool {
    let root = root.trim_matches('/').to_lowercase();
    if root.is_empty() {
        return true;
    }
    let rel = rel.to_lowercase();
    rel == root || (rel.starts_with(&root) && rel.as_bytes().get(root.len()) == Some(&b'/'))
}
