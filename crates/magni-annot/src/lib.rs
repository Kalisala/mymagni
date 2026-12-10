//! K3 sidecar annotations.
//!
//! * [`AnnotationStore`] — backend-neutral primitive storage contract (decision D2). Implemented by
//!   [`SqliteStore`] (production) and [`MemoryStore`] (reference); both pass [`conformance`].
//! * [`Annotations`] — the service callers use. Owns all policy: tag normalization, garbage
//!   collection of empty rows, re-linking moved files by content hash, JSON export/import.
//!
//! Annotations never modify the annotated files.

pub mod conformance;
pub mod export;
pub mod hash;
pub mod memory;
pub mod sqlite;
pub mod store;

pub use export::{EXPORT_FORMAT, ExportDoc, ExportFile};
pub use memory::MemoryStore;
pub use sqlite::SqliteStore;
pub use store::{AnnotationStore, FileId, FileRow, SCHEMA_VERSION, path_key, tag_key};

use anyhow::{Result, anyhow, bail};
use magni_proto::{
    FileAnnotations, FileNote, Highlight, HighlightInput, ImportMode, ImportStats, SavedSearch,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// File-system facts about a file being annotated.
#[derive(Debug, Clone, Copy)]
pub struct FileMeta<'a> {
    pub volume_id: &'a str,
    pub rel_path: &'a str,
    /// Where to read the file for hashing.
    pub full_path: &'a Path,
    pub size: u64,
    pub mtime_ms: i64,
}

/// An orphaned annotation row was matched to a file at a new path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relinked {
    pub volume_id: String,
    pub from: String,
    pub to: String,
}

pub struct Annotations {
    store: Box<dyn AnnotationStore>,
    /// `(volume_id, path_key)` of present (non-missing) annotated files.
    present: HashSet<(String, String)>,
    /// Sizes of missing annotated files → count; a new file of such a size may be a moved one.
    orphan_sizes: HashMap<u64, usize>,
}

/// Normalize a user-entered tag: trim, drop leading `#`, inner whitespace → `-`, trim `/`.
pub fn normalize_tag(raw: &str) -> Option<String> {
    let t = raw.trim().trim_start_matches('#');
    let t: String = t
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-");
    let t = t.trim_matches('/').to_string();
    (!t.is_empty()).then_some(t)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn tags_match(tag: &str, wanted_key: &str) -> bool {
    let k = tag_key(tag);
    k == wanted_key || (k.len() > wanted_key.len() && k.starts_with(wanted_key) && k.as_bytes()[wanted_key.len()] == b'/')
}

impl Annotations {
    pub fn new(store: Box<dyn AnnotationStore>) -> Result<Self> {
        let mut a = Self {
            store,
            present: HashSet::new(),
            orphan_sizes: HashMap::new(),
        };
        a.refresh_cache()?;
        Ok(a)
    }

    pub fn open_sqlite(path: &Path) -> Result<Self> {
        Self::new(Box::new(SqliteStore::open(path)?))
    }

    pub fn in_memory() -> Self {
        Self::new(Box::new(MemoryStore::new())).expect("memory store cannot fail")
    }

    pub fn backend(&self) -> &'static str {
        self.store.backend()
    }

    fn refresh_cache(&mut self) -> Result<()> {
        self.present.clear();
        self.orphan_sizes.clear();
        for f in self.store.files()? {
            if f.missing_since_ms.is_some() {
                *self.orphan_sizes.entry(f.size).or_default() += 1;
            } else {
                self.present.insert((f.volume_id.clone(), path_key(&f.rel_path)));
            }
        }
        Ok(())
    }

    /// Run `f` in a store transaction, rolling back on error, then refresh the caches.
    fn tx<T>(&mut self, f: impl FnOnce(&mut dyn AnnotationStore) -> Result<T>) -> Result<T> {
        self.store.begin()?;
        let out = f(self.store.as_mut());
        match out {
            Ok(v) => {
                self.store.commit()?;
                self.refresh_cache()?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.store.rollback();
                Err(e)
            }
        }
    }

    // ---------------------------------------------------------------- reads

    /// Sidecar annotations of a file, or `None` if it has none. `full_path` / `file_tags` are left
    /// for the caller (it knows mount points and parsed note tags).
    pub fn get(&self, volume_id: &str, rel_path: &str) -> Result<Option<FileAnnotations>> {
        let Some(row) = self.store.file_by_path(volume_id, rel_path)? else {
            return Ok(None);
        };
        Ok(Some(self.assemble(&row)?))
    }

    fn assemble(&self, row: &FileRow) -> Result<FileAnnotations> {
        Ok(FileAnnotations {
            full_path: String::new(),
            volume_id: row.volume_id.clone(),
            rel_path: row.rel_path.clone(),
            tags: self.store.tags_of(row.id)?,
            file_tags: Vec::new(),
            note: self.store.note_of(row.id)?,
            highlights: self.store.highlights_of(row.id)?,
            missing: row.missing_since_ms.is_some(),
        })
    }

    /// Every annotated file row with its user tags (missing files included).
    pub fn tagged_files(&self) -> Result<Vec<(FileRow, Vec<String>)>> {
        let rows: HashMap<FileId, FileRow> =
            self.store.files()?.into_iter().map(|f| (f.id, f)).collect();
        let mut by_file: HashMap<FileId, Vec<String>> = HashMap::new();
        for (id, tag) in self.store.all_tags()? {
            by_file.entry(id).or_default().push(tag);
        }
        let mut out: Vec<(FileRow, Vec<String>)> = by_file
            .into_iter()
            .filter_map(|(id, tags)| rows.get(&id).map(|r| (r.clone(), tags)))
            .collect();
        out.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        Ok(out)
    }

    /// Present files carrying `tag` or a nested `tag/child`.
    pub fn files_with_tag(&self, tag: &str) -> Result<Vec<FileRow>> {
        let Some(t) = normalize_tag(tag) else {
            return Ok(Vec::new());
        };
        let key = tag_key(&t);
        Ok(self
            .tagged_files()?
            .into_iter()
            .filter(|(row, tags)| {
                row.missing_since_ms.is_none() && tags.iter().any(|x| tags_match(x, &key))
            })
            .map(|(row, _)| row)
            .collect())
    }

    /// Annotated files that disappeared and were not re-found.
    pub fn missing(&self) -> Result<Vec<FileRow>> {
        Ok(self
            .store
            .files()?
            .into_iter()
            .filter(|f| f.missing_since_ms.is_some())
            .collect())
    }

    // ---------------------------------------------------------------- writes

    /// Find or create the row for a present file (clears a stale "missing" mark, refreshes stats).
    fn ensure_file(store: &mut dyn AnnotationStore, meta: &FileMeta<'_>) -> Result<FileId> {
        if let Some(mut row) = store.file_by_path(meta.volume_id, meta.rel_path)? {
            let changed = row.size != meta.size || row.mtime_ms != meta.mtime_ms;
            if changed || row.missing_since_ms.is_some() || row.rel_path != meta.rel_path {
                if changed || row.content_hash.is_none() {
                    row.content_hash = hash::content_hash(meta.full_path).ok();
                }
                row.size = meta.size;
                row.mtime_ms = meta.mtime_ms;
                row.missing_since_ms = None;
                row.rel_path = meta.rel_path.to_string();
                store.update_file(&row)?;
            }
            return Ok(row.id);
        }
        store.insert_file(&FileRow {
            id: 0,
            volume_id: meta.volume_id.to_string(),
            rel_path: meta.rel_path.to_string(),
            content_hash: hash::content_hash(meta.full_path).ok(),
            size: meta.size,
            mtime_ms: meta.mtime_ms,
            missing_since_ms: None,
            created_ms: now_ms(),
        })
    }

    /// Delete the row if nothing is attached any more.
    fn gc(store: &mut dyn AnnotationStore, id: FileId) -> Result<bool> {
        if store.tags_of(id)?.is_empty()
            && store.note_of(id)?.is_none()
            && store.highlights_of(id)?.is_empty()
        {
            store.delete_file(id)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn get_or_empty(&self, meta_vol: &str, meta_rel: &str) -> Result<FileAnnotations> {
        Ok(self.get(meta_vol, meta_rel)?.unwrap_or_else(|| FileAnnotations {
            volume_id: meta_vol.to_string(),
            rel_path: meta_rel.to_string(),
            ..Default::default()
        }))
    }

    /// Add tags (normalized, case-insensitively de-duplicated).
    pub fn add_tags(&mut self, meta: &FileMeta<'_>, tags: &[String]) -> Result<FileAnnotations> {
        let new: Vec<String> = tags.iter().filter_map(|t| normalize_tag(t)).collect();
        if new.is_empty() {
            bail!("no valid tags given");
        }
        self.tx(|s| {
            let id = Self::ensure_file(s, meta)?;
            let mut current = s.tags_of(id)?;
            for t in new {
                if !current.iter().any(|c| tag_key(c) == tag_key(&t)) {
                    current.push(t);
                }
            }
            s.set_tags(id, &current)
        })?;
        self.get_or_empty(meta.volume_id, meta.rel_path)
    }

    /// Remove tags (case-insensitive). Removing a tag never removes nested `tag/child` tags.
    pub fn remove_tags(
        &mut self,
        volume_id: &str,
        rel_path: &str,
        tags: &[String],
    ) -> Result<FileAnnotations> {
        let drop: HashSet<String> = tags
            .iter()
            .filter_map(|t| normalize_tag(t))
            .map(|t| tag_key(&t))
            .collect();
        self.tx(|s| {
            let Some(row) = s.file_by_path(volume_id, rel_path)? else {
                return Ok(());
            };
            let kept: Vec<String> = s
                .tags_of(row.id)?
                .into_iter()
                .filter(|t| !drop.contains(&tag_key(t)))
                .collect();
            s.set_tags(row.id, &kept)?;
            Self::gc(s, row.id)?;
            Ok(())
        })?;
        self.get_or_empty(volume_id, rel_path)
    }

    /// Set (or with `None` / blank text, delete) the file's note.
    pub fn set_note(&mut self, meta: &FileMeta<'_>, body: Option<&str>) -> Result<FileAnnotations> {
        let body = body.map(str::trim_end).filter(|b| !b.trim().is_empty());
        self.tx(|s| match body {
            Some(b) => {
                let id = Self::ensure_file(s, meta)?;
                s.set_note(
                    id,
                    Some(&FileNote {
                        body: b.to_string(),
                        updated_ms: now_ms(),
                    }),
                )
            }
            None => {
                if let Some(row) = s.file_by_path(meta.volume_id, meta.rel_path)? {
                    s.set_note(row.id, None)?;
                    Self::gc(s, row.id)?;
                }
                Ok(())
            }
        })?;
        self.get_or_empty(meta.volume_id, meta.rel_path)
    }

    pub fn add_highlight(&mut self, meta: &FileMeta<'_>, input: HighlightInput) -> Result<Highlight> {
        if input.quote.trim().is_empty() {
            bail!("a highlight needs a non-empty quote");
        }
        if let (Some(a), Some(b)) = (input.start, input.end) {
            if b < a {
                bail!("highlight end ({b}) is before start ({a})");
            }
        }
        let h = Highlight {
            id: 0,
            quote: input.quote,
            prefix: input.prefix,
            suffix: input.suffix,
            start: input.start,
            end: input.end,
            page: input.page,
            color: input.color,
            comment: input.comment.filter(|c| !c.trim().is_empty()),
            created_ms: now_ms(),
        };
        self.tx(|s| {
            let id = Self::ensure_file(s, meta)?;
            let hid = s.insert_highlight(id, &h)?;
            Ok(Highlight { id: hid, ..h })
        })
    }

    pub fn remove_highlight(&mut self, id: i64) -> Result<bool> {
        self.tx(|s| {
            let Some(owner) = s.highlight_owner(id)? else {
                return Ok(false);
            };
            s.delete_highlight(id)?;
            Self::gc(s, owner)?;
            Ok(true)
        })
    }

    // ---------------------------------------------------------------- saved searches

    pub fn saved_searches(&self) -> Result<Vec<SavedSearch>> {
        self.store.saved_searches()
    }

    pub fn put_saved_search(
        &mut self,
        name: &str,
        query: &str,
        mode: Option<String>,
        scope: Option<String>,
    ) -> Result<SavedSearch> {
        let name = name.trim();
        if name.is_empty() {
            bail!("a saved search needs a name");
        }
        if query.trim().is_empty() {
            bail!("a saved search needs a query");
        }
        let now = now_ms();
        let created = self
            .store
            .saved_searches()?
            .into_iter()
            .find(|s| s.name == name)
            .map(|s| s.created_ms)
            .unwrap_or(now);
        let s = SavedSearch {
            name: name.to_string(),
            query: query.to_string(),
            mode,
            scope,
            created_ms: created,
            updated_ms: now,
        };
        self.tx(|st| st.put_saved_search(&s))?;
        Ok(s)
    }

    pub fn delete_saved_search(&mut self, name: &str) -> Result<bool> {
        self.tx(|s| s.delete_saved_search(name.trim()))
    }

    // ---------------------------------------------------------------- file-system events

    /// Cheap pre-check for watcher events: is this file annotated, or could it be a moved one?
    pub fn interested(&self, volume_id: &str, rel_path: &str, size: u64) -> bool {
        self.orphan_sizes.contains_key(&size)
            || self
                .present
                .contains(&(volume_id.to_string(), path_key(rel_path)))
    }

    pub fn has_orphans(&self) -> bool {
        !self.orphan_sizes.is_empty()
    }

    pub fn orphan_sizes(&self) -> impl Iterator<Item = u64> + '_ {
        self.orphan_sizes.keys().copied()
    }

    pub fn is_annotated(&self, volume_id: &str, rel_path: &str) -> bool {
        self.present
            .contains(&(volume_id.to_string(), path_key(rel_path)))
    }

    /// A file appeared or changed. Refreshes an annotated file's identity, or re-links an orphan
    /// whose content hash matches (a move / rename).
    pub fn file_seen(&mut self, meta: &FileMeta<'_>) -> Result<Option<Relinked>> {
        if !self.interested(meta.volume_id, meta.rel_path, meta.size) {
            return Ok(None);
        }
        if self.is_annotated(meta.volume_id, meta.rel_path) {
            self.tx(|s| Self::ensure_file(s, meta).map(|_| ()))?;
            return Ok(None);
        }
        // Possibly a moved file. Also covers a file returning to its old path.
        let Ok(hash) = hash::content_hash(meta.full_path) else {
            return Ok(None);
        };
        let candidates: Vec<FileRow> = self
            .store
            .files()?
            .into_iter()
            .filter(|f| {
                f.missing_since_ms.is_some()
                    && f.size == meta.size
                    && f.content_hash.as_deref() == Some(hash.as_str())
            })
            .collect();
        // Prefer the same volume, then the most recently lost one.
        let Some(mut row) = candidates.into_iter().max_by_key(|f| {
            (f.volume_id == meta.volume_id, f.missing_since_ms.unwrap_or(0))
        }) else {
            return Ok(None);
        };
        let relinked = Relinked {
            volume_id: meta.volume_id.to_string(),
            from: row.rel_path.clone(),
            to: meta.rel_path.to_string(),
        };
        self.tx(|s| {
            // A stale row at the destination path cannot be live (not annotated → missing).
            if let Some(existing) = s.file_by_path(meta.volume_id, meta.rel_path)? {
                if existing.id != row.id {
                    s.delete_file(existing.id)?;
                }
            }
            row.volume_id = meta.volume_id.to_string();
            row.rel_path = meta.rel_path.to_string();
            row.mtime_ms = meta.mtime_ms;
            row.missing_since_ms = None;
            s.update_file(&row)
        })?;
        Ok(Some(relinked))
    }

    /// A file (or, with `is_dir`, a whole subtree) was removed. Its annotations are kept and
    /// marked missing so a later [`Self::file_seen`] can re-link them. Returns rows marked.
    pub fn file_gone(&mut self, volume_id: &str, rel_path: &str, is_dir: bool) -> Result<usize> {
        let key = path_key(rel_path);
        let prefix = format!("{key}/");
        let hit = |p: &str| {
            let k = path_key(p);
            k == key || (is_dir && (key.is_empty() || k.starts_with(&prefix)))
        };
        if !self
            .present
            .iter()
            .any(|(v, p)| v == volume_id && hit(p))
        {
            return Ok(0);
        }
        let now = now_ms();
        self.tx(|s| {
            let mut n = 0;
            for mut row in s.files()? {
                if row.volume_id == volume_id && row.missing_since_ms.is_none() && hit(&row.rel_path) {
                    row.missing_since_ms = Some(now);
                    s.update_file(&row)?;
                    n += 1;
                }
            }
            Ok(n)
        })
    }

    /// After a full scan of a volume: mark annotated files that no longer exist as missing and
    /// refresh identities of changed ones. `lookup(rel)` returns `(size, mtime_ms)` if present.
    /// Re-linking orphans is done by the caller feeding candidate files to [`Self::file_seen`].
    pub fn reconcile_volume(
        &mut self,
        volume_id: &str,
        root: &Path,
        lookup: &dyn Fn(&str) -> Option<(u64, i64)>,
    ) -> Result<usize> {
        let rows: Vec<FileRow> = self
            .store
            .files()?
            .into_iter()
            .filter(|f| f.volume_id == volume_id && f.missing_since_ms.is_none())
            .collect();
        let now = now_ms();
        let mut touched = 0;
        let mut updates = Vec::new();
        for mut row in rows {
            match lookup(&row.rel_path) {
                None => {
                    row.missing_since_ms = Some(now);
                    updates.push(row);
                }
                Some((size, mtime)) if size != row.size || mtime != row.mtime_ms => {
                    row.content_hash =
                        hash::content_hash(&root.join(&row.rel_path)).ok().or(row.content_hash);
                    row.size = size;
                    row.mtime_ms = mtime;
                    updates.push(row);
                }
                Some(_) => {}
            }
        }
        if updates.is_empty() {
            return Ok(0);
        }
        self.tx(|s| {
            for row in &updates {
                s.update_file(row)?;
                touched += 1;
            }
            Ok(touched)
        })
    }

    /// Permanently drop missing rows lost before `before_ms` (`i64::MAX` = all). Returns count.
    pub fn prune_missing(&mut self, before_ms: i64) -> Result<usize> {
        self.tx(|s| {
            let mut n = 0;
            for row in s.files()? {
                if row.missing_since_ms.is_some_and(|m| m < before_ms) {
                    s.delete_file(row.id)?;
                    n += 1;
                }
            }
            Ok(n)
        })
    }

    // ---------------------------------------------------------------- export / import

    pub fn export(&self) -> Result<ExportDoc> {
        let mut files = Vec::new();
        for row in self.store.files()? {
            files.push(ExportFile {
                tags: self.store.tags_of(row.id)?,
                note: self.store.note_of(row.id)?,
                highlights: self.store.highlights_of(row.id)?,
                volume_id: row.volume_id,
                rel_path: row.rel_path,
                content_hash: row.content_hash,
                size: row.size,
                mtime_ms: row.mtime_ms,
                missing_since_ms: row.missing_since_ms,
                created_ms: row.created_ms,
            });
        }
        Ok(ExportDoc {
            format: EXPORT_FORMAT.to_string(),
            schema_version: SCHEMA_VERSION,
            exported_ms: now_ms(),
            files,
            saved_searches: self.store.saved_searches()?,
        })
    }

    pub fn export_json(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(&self.export()?)?)
    }

    pub fn import_json(&mut self, json: &str, mode: ImportMode) -> Result<ImportStats> {
        let doc: ExportDoc =
            serde_json::from_str(json).map_err(|e| anyhow!("not a MyMagni annotation export: {e}"))?;
        self.import(doc, mode)
    }

    /// Atomic: either the whole export is applied or nothing changes.
    pub fn import(&mut self, doc: ExportDoc, mode: ImportMode) -> Result<ImportStats> {
        if doc.format != EXPORT_FORMAT {
            bail!("not a MyMagni annotation export (format {:?})", doc.format);
        }
        if doc.schema_version > SCHEMA_VERSION {
            bail!(
                "export uses schema v{}, newer than this MyMagni (v{SCHEMA_VERSION})",
                doc.schema_version
            );
        }
        // Older exports would be upgraded here once SCHEMA_VERSION > 1.
        self.tx(|s| {
            let mut st = ImportStats::default();
            if mode == ImportMode::Replace {
                s.clear()?;
            }
            for f in doc.files {
                let tags: Vec<String> = f.tags.iter().filter_map(|t| normalize_tag(t)).collect();
                let existing = s.file_by_path(&f.volume_id, &f.rel_path)?;
                let id = match existing {
                    Some(row) => row.id,
                    None => s.insert_file(&FileRow {
                        id: 0,
                        volume_id: f.volume_id.clone(),
                        rel_path: f.rel_path.clone(),
                        content_hash: f.content_hash.clone(),
                        size: f.size,
                        mtime_ms: f.mtime_ms,
                        missing_since_ms: f.missing_since_ms,
                        created_ms: f.created_ms,
                    })?,
                };
                st.files += 1;

                let mut current = s.tags_of(id)?;
                for t in tags {
                    if !current.iter().any(|c| tag_key(c) == tag_key(&t)) {
                        current.push(t);
                        st.tags += 1;
                    }
                }
                s.set_tags(id, &current)?;

                if let Some(note) = &f.note {
                    if s.note_of(id)?.is_none() {
                        s.set_note(id, Some(note))?;
                        st.notes += 1;
                    }
                }

                let have = s.highlights_of(id)?;
                for mut h in f.highlights {
                    let dup = have.iter().any(|x| {
                        x.quote == h.quote && x.start == h.start && x.end == h.end && x.page == h.page
                    });
                    if dup {
                        continue;
                    }
                    if mode == ImportMode::Merge {
                        h.id = 0;
                    }
                    s.insert_highlight(id, &h)?;
                    st.highlights += 1;
                }
                Self::gc(s, id)?;
            }
            for ss in doc.saved_searches {
                s.put_saved_search(&ss)?;
                st.saved_searches += 1;
            }
            Ok(st)
        })
    }
}

#[cfg(test)]
mod tests;
