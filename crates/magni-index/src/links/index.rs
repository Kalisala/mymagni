//! Per-volume link graph: collections, note facts, name/alias maps, and a reverse "link key"
//! index that makes backlink queries a few hash lookups plus exact re-resolution.
//!
//! Resolution happens on demand (never cached), so links written before their target exists
//! resolve as soon as the target is created, and ambiguity is always computed from live state.

use super::parse::{ParsedNote, is_note_path};
use magni_core::{
    Backlink, CollectionInfo, CollectionKind, FileRecord, LinkCompletion, LinkKind, LinkTarget,
    NoteLink, OutLink, TagCount, VolumeId, VolumeInfo,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteEntry {
    pub size: u64,
    pub mtime_ms: i64,
    pub parsed: ParsedNote,
}

#[derive(Debug, Default)]
struct CollectionMaps {
    /// `file_key` -> rel paths (all files in the collection, notes and attachments).
    by_key: HashMap<String, Vec<String>>,
    /// lowercase alias -> note rel paths.
    by_alias: HashMap<String, Vec<String>>,
    /// lowercase rel path -> actual rel path (all files in the collection).
    files_ci: HashMap<String, String>,
    /// link key -> note rel paths containing at least one link with that key.
    inbound: HashMap<String, HashSet<String>>,
    note_count: u64,
}

/// Internal resolution result in volume-relative terms.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RelTarget {
    Resolved(String),
    Ambiguous(Vec<String>),
    Unresolved,
}

#[derive(Debug)]
pub struct VolumeLinkIndex {
    pub volume_id: VolumeId,
    manual_roots: BTreeSet<String>,
    detected_roots: BTreeMap<String, CollectionKind>,
    notes: HashMap<String, NoteEntry>,
    collections: BTreeMap<String, CollectionMaps>,
    dirty: bool,
}

/// Persisted form (`links/<volume>.links`).
#[derive(Debug, Serialize, Deserialize)]
pub struct LinkSnapshot {
    pub magic: u32,
    pub version: u32,
    pub manual_roots: Vec<String>,
    pub notes: Vec<(String, NoteEntry)>,
}

pub const LINKS_MAGIC: u32 = 0x4D47_4C4B; // "MGLK"
pub const LINKS_VERSION: u32 = 1;

impl VolumeLinkIndex {
    pub fn new(volume_id: VolumeId) -> Self {
        Self {
            volume_id,
            manual_roots: BTreeSet::new(),
            detected_roots: BTreeMap::new(),
            notes: HashMap::new(),
            collections: BTreeMap::new(),
            dirty: false,
        }
    }

    pub fn from_snapshot(volume_id: VolumeId, snap: LinkSnapshot) -> Self {
        let mut idx = Self::new(volume_id);
        idx.manual_roots = snap.manual_roots.into_iter().collect();
        idx.notes = snap.notes.into_iter().collect();
        idx
    }

    pub fn to_snapshot(&self) -> LinkSnapshot {
        LinkSnapshot {
            magic: LINKS_MAGIC,
            version: LINKS_VERSION,
            manual_roots: self.manual_roots.iter().cloned().collect(),
            notes: self
                .notes
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn mark_clean(&mut self) {
        self.dirty = false;
    }

    pub fn has_collections(&self) -> bool {
        !self.manual_roots.is_empty() || !self.detected_roots.is_empty()
    }

    pub fn note_count(&self) -> usize {
        self.notes.len()
    }

    pub fn collection_count(&self) -> usize {
        self.collections.len()
    }

    pub fn detected_roots(&self) -> &BTreeMap<String, CollectionKind> {
        &self.detected_roots
    }

    /// Returns true if the set of manual roots changed.
    pub fn set_manual_root(&mut self, rel_root: &str, enabled: bool) -> bool {
        let root = normalize_root(rel_root);
        let changed = if enabled {
            self.manual_roots.insert(root)
        } else {
            let lower = root.to_lowercase();
            let before = self.manual_roots.len();
            self.manual_roots.retain(|r| r.to_lowercase() != lower);
            before != self.manual_roots.len()
        };
        if changed {
            self.dirty = true;
        }
        changed
    }

    fn all_roots(&self) -> BTreeMap<String, CollectionKind> {
        let mut roots = self.detected_roots.clone();
        for r in &self.manual_roots {
            let lower = r.to_lowercase();
            if !roots.keys().any(|k| k.to_lowercase() == lower) {
                roots.insert(r.clone(), CollectionKind::Manual);
            }
        }
        roots
    }

    /// Longest collection root containing `rel_path`.
    fn collection_of(&self, rel_path: &str) -> Option<&str> {
        let lower = rel_path.to_lowercase();
        self.collections
            .keys()
            .filter(|root| is_within(&root.to_lowercase(), &lower))
            .max_by_key(|root| root.len())
            .map(|s| s.as_str())
    }

    /// Rebuild collections and maps from the full volume file list. Notes outside any collection
    /// or no longer present are dropped. Returns the note records that need (re)parsing.
    pub fn rebuild(&mut self, records: &[FileRecord]) -> Vec<FileRecord> {
        self.detected_roots = detect_collections(records);
        let roots = self.all_roots();

        self.collections = roots
            .keys()
            .map(|r| (r.clone(), CollectionMaps::default()))
            .collect();

        let mut needs_parse = Vec::new();
        let mut present_notes: HashSet<String> = HashSet::new();

        for rec in records.iter().filter(|r| !r.is_dir) {
            let Some(root) = self.collection_of(&rec.rel_path).map(str::to_string) else {
                continue;
            };
            if is_app_internal(&root, &rec.rel_path) {
                continue;
            }
            let maps = self.collections.get_mut(&root).unwrap();
            add_file(maps, &rec.rel_path);

            if is_note_path(&rec.rel_path) {
                present_notes.insert(rec.rel_path.clone());
                match self.notes.get(&rec.rel_path) {
                    Some(e) if e.size == rec.size && e.mtime_ms == rec.mtime_ms => {}
                    _ => needs_parse.push(rec.clone()),
                }
            }
        }

        let before = self.notes.len();
        self.notes.retain(|k, _| present_notes.contains(k));
        if self.notes.len() != before {
            self.dirty = true;
        }

        // Register contributions of notes that are already parsed and unchanged.
        let keys: Vec<String> = self.notes.keys().cloned().collect();
        for rel in keys {
            let root = self.collection_of(&rel).map(str::to_string);
            if let (Some(root), Some(entry)) = (root, self.notes.get(&rel)) {
                let parsed = entry.parsed.clone();
                let maps = self.collections.get_mut(&root).unwrap();
                add_note_contributions(maps, &rel, &parsed);
            }
        }

        needs_parse
    }

    /// Track a created/modified file. Returns true if it is a note that must be (re)parsed.
    pub fn upsert_file(&mut self, rec: &FileRecord) -> bool {
        if rec.is_dir {
            return false;
        }
        let Some(root) = self.collection_of(&rec.rel_path).map(str::to_string) else {
            return false;
        };
        if is_app_internal(&root, &rec.rel_path) {
            return false;
        }
        let maps = self.collections.get_mut(&root).unwrap();
        add_file(maps, &rec.rel_path);
        if !is_note_path(&rec.rel_path) {
            return false;
        }
        !matches!(self.notes.get(&rec.rel_path), Some(e) if e.size == rec.size && e.mtime_ms == rec.mtime_ms)
    }

    pub fn apply_parsed(&mut self, rec: &FileRecord, parsed: ParsedNote) {
        let Some(root) = self.collection_of(&rec.rel_path).map(str::to_string) else {
            return;
        };
        let maps = self.collections.get_mut(&root).unwrap();
        add_file(maps, &rec.rel_path);
        if let Some(old) = self.notes.remove(&rec.rel_path) {
            remove_note_contributions(maps, &rec.rel_path, &old.parsed);
        }
        add_note_contributions(maps, &rec.rel_path, &parsed);
        self.notes.insert(
            rec.rel_path.clone(),
            NoteEntry {
                size: rec.size,
                mtime_ms: rec.mtime_ms,
                parsed,
            },
        );
        self.dirty = true;
    }

    /// Remove a file, or (if it was a directory) everything beneath it.
    pub fn remove_path(&mut self, rel_path: &str) {
        let lower = rel_path.to_lowercase();
        let prefix = format!("{}/", lower.trim_end_matches('/'));
        let roots: Vec<String> = self.collections.keys().cloned().collect();
        for root in roots {
            let maps = self.collections.get_mut(&root).unwrap();
            let doomed: Vec<String> = maps
                .files_ci
                .iter()
                .filter(|(k, _)| **k == lower || k.starts_with(&prefix))
                .map(|(_, v)| v.clone())
                .collect();
            for rel in doomed {
                remove_file_from_maps(maps, &rel);
                if let Some(old) = self.notes.remove(&rel) {
                    remove_note_contributions(maps, &rel, &old.parsed);
                    self.dirty = true;
                }
            }
        }
    }

    /// Is `rel_path` a collection marker whose appearance/disappearance changes collections?
    pub fn is_marker_path(rel_path: &str) -> bool {
        let lower = rel_path.to_lowercase();
        let name = lower.rsplit('/').next().unwrap_or(&lower);
        name == ".obsidian" || lower.ends_with("logseq/config.edn") || name == "logseq"
    }

    /// Does removing `rel_path` remove a collection root (or a dir containing one)?
    pub fn removes_root(&self, rel_path: &str) -> bool {
        let lower = rel_path.to_lowercase();
        self.collections
            .keys()
            .any(|r| is_within(&lower, &r.to_lowercase()))
    }

    // -----------------------------------------------------------------------------------------
    // Queries
    // -----------------------------------------------------------------------------------------

    /// Canonical rel path (stored case) of a file in some collection.
    pub fn canonical(&self, rel_path: &str) -> Option<String> {
        let root = self.collection_of(rel_path)?;
        self.collections[root]
            .files_ci
            .get(&rel_path.to_lowercase())
            .cloned()
    }

    pub fn collection_root_of(&self, rel_path: &str) -> Option<String> {
        self.collection_of(rel_path).map(str::to_string)
    }

    pub fn backlinks(&self, info: &VolumeInfo, target_rel: &str) -> Option<Vec<Backlink>> {
        let root = self.collection_of(target_rel)?.to_string();
        let maps = &self.collections[&root];
        let target = maps
            .files_ci
            .get(&target_rel.to_lowercase())
            .cloned()
            .unwrap_or_else(|| target_rel.to_string());
        let target_lower = target.to_lowercase();

        let mut keys: HashSet<String> = HashSet::new();
        keys.insert(file_key(&target));
        if let Some(e) = self.notes.get(&target) {
            for a in &e.parsed.aliases {
                keys.insert(a.to_lowercase());
            }
        }

        let mut sources: BTreeSet<&String> = BTreeSet::new();
        for k in &keys {
            if let Some(set) = maps.inbound.get(k) {
                sources.extend(set.iter());
            }
        }

        let mut out = Vec::new();
        for src in sources {
            let Some(entry) = self.notes.get(src) else { continue };
            for link in &entry.parsed.links {
                let Some(k) = link_key(link) else { continue };
                if !keys.contains(&k) {
                    continue;
                }
                if let RelTarget::Resolved(r) = resolve(&root, maps, src, link) {
                    if r.to_lowercase() == target_lower {
                        out.push(Backlink {
                            source_full_path: info.resolve_path(src),
                            source_rel_path: src.clone(),
                            source_title: note_title(src, &entry.parsed),
                            link: link.clone(),
                        });
                    }
                }
            }
        }
        out.sort_by(|a, b| {
            a.source_rel_path
                .cmp(&b.source_rel_path)
                .then(a.link.line.cmp(&b.link.line))
                .then(a.link.col.cmp(&b.link.col))
        });
        Some(out)
    }

    pub fn outlinks(&self, info: &VolumeInfo, source_rel: &str) -> Option<Vec<OutLink>> {
        let root = self.collection_of(source_rel)?.to_string();
        let maps = &self.collections[&root];
        let source = maps.files_ci.get(&source_rel.to_lowercase())?;
        let entry = self.notes.get(source)?;
        Some(
            entry
                .parsed
                .links
                .iter()
                .map(|link| OutLink {
                    link: link.clone(),
                    target: to_public(info, resolve(&root, maps, source, link)),
                })
                .collect(),
        )
    }

    /// Resolve a raw wiki-style target (`name#anchor|alias`) as if written in `from_rel`.
    pub fn resolve_raw(&self, info: &VolumeInfo, from_rel: &str, raw: &str) -> Option<LinkTarget> {
        let root = self.collection_of(from_rel)?.to_string();
        let maps = &self.collections[&root];
        let raw = raw.trim().trim_start_matches("[[").trim_end_matches("]]");
        let target_part = raw.split('|').next().unwrap_or(raw).trim_end_matches('\\');
        let target = target_part.split('#').next().unwrap_or("").trim().to_string();
        let link = NoteLink {
            kind: LinkKind::Wiki,
            target,
            anchor: None,
            alias: None,
            line: 0,
            col: 0,
            context: String::new(),
        };
        let source = maps
            .files_ci
            .get(&from_rel.to_lowercase())
            .cloned()
            .unwrap_or_else(|| from_rel.to_string());
        Some(to_public(info, resolve(&root, maps, &source, &link)))
    }

    pub fn complete(
        &self,
        info: &VolumeInfo,
        from_rel: &str,
        prefix: &str,
        limit: usize,
    ) -> Option<Vec<LinkCompletion>> {
        let root = self.collection_of(from_rel)?.to_string();
        let maps = &self.collections[&root];
        let q = prefix.trim().to_lowercase();

        // (rank, label_len, completion)
        let mut scored: Vec<(u8, usize, LinkCompletion)> = Vec::new();
        for (key, paths) in &maps.by_key {
            let rank = match_rank(key, &q);
            let Some(rank) = rank else { continue };
            for p in paths {
                let insert = if paths.len() == 1 {
                    display_name(p)
                } else {
                    strip_note_ext(rel_to_root(&root, p))
                };
                scored.push((
                    rank,
                    key.chars().count(),
                    LinkCompletion {
                        label: display_name(p),
                        insert,
                        full_path: info.resolve_path(p),
                        rel_path: p.clone(),
                        via_alias: None,
                    },
                ));
            }
        }
        for (alias_lower, paths) in &maps.by_alias {
            let Some(rank) = match_rank(alias_lower, &q) else { continue };
            for p in paths {
                let alias = self
                    .notes
                    .get(p)
                    .and_then(|e| {
                        e.parsed
                            .aliases
                            .iter()
                            .find(|a| a.to_lowercase() == *alias_lower)
                            .cloned()
                    })
                    .unwrap_or_else(|| alias_lower.clone());
                let base = if maps.by_key.get(&file_key(p)).map(|v| v.len()) == Some(1) {
                    display_name(p)
                } else {
                    strip_note_ext(rel_to_root(&root, p))
                };
                scored.push((
                    rank + 1,
                    alias.chars().count(),
                    LinkCompletion {
                        label: alias.clone(),
                        insert: format!("{base}|{alias}"),
                        full_path: info.resolve_path(p),
                        rel_path: p.clone(),
                        via_alias: Some(alias),
                    },
                ));
            }
        }
        scored.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.cmp(&b.1))
                .then_with(|| a.2.rel_path.cmp(&b.2.rel_path))
        });
        Some(scored.into_iter().take(limit).map(|s| s.2).collect())
    }

    /// Tag counts for one collection (`Some(root)`) or all collections on this volume.
    pub fn tags(&self, only_root: Option<&str>) -> Vec<TagCount> {
        let mut counts: HashMap<String, (String, u64)> = HashMap::new();
        for (rel, entry) in &self.notes {
            if let Some(r) = only_root {
                if self.collection_of(rel) != Some(r) {
                    continue;
                }
            }
            for t in &entry.parsed.tags {
                let e = counts
                    .entry(t.to_lowercase())
                    .or_insert_with(|| (t.clone(), 0));
                e.1 += 1;
            }
        }
        counts
            .into_values()
            .map(|(tag, count)| TagCount { tag, count })
            .collect()
    }

    /// Tags parsed from one note (frontmatter + inline), case-insensitive path lookup.
    pub fn note_tags(&self, rel_path: &str) -> Option<&[String]> {
        let entry = self.notes.get(rel_path).or_else(|| {
            let canon = self.canonical(rel_path)?;
            self.notes.get(&canon)
        })?;
        Some(&entry.parsed.tags)
    }

    /// `(rel_path, tags)` of every tagged note, optionally limited to one collection root.
    pub fn tagged_notes(&self, only_root: Option<&str>) -> Vec<(&str, &[String])> {
        self.notes
            .iter()
            .filter(|(_, e)| !e.parsed.tags.is_empty())
            .filter(|(rel, _)| only_root.is_none() || self.collection_of(rel) == only_root)
            .map(|(rel, e)| (rel.as_str(), e.parsed.tags.as_slice()))
            .collect()
    }

    /// Notes carrying `tag` (or a nested `tag/child`).
    pub fn notes_with_tag(&self, info: &VolumeInfo, tag: &str, only_root: Option<&str>) -> Vec<String> {
        let t = tag.trim_start_matches('#').to_lowercase();
        let nested = format!("{t}/");
        let mut out: Vec<String> = self
            .notes
            .iter()
            .filter(|(rel, _)| only_root.is_none() || self.collection_of(rel) == only_root)
            .filter(|(_, e)| {
                e.parsed.tags.iter().any(|x| {
                    let x = x.to_lowercase();
                    x == t || x.starts_with(&nested)
                })
            })
            .map(|(rel, _)| info.resolve_path(rel))
            .collect();
        out.sort();
        out
    }

    pub fn collections_info(&self, info: &VolumeInfo) -> Vec<CollectionInfo> {
        let roots = self.all_roots();
        self.collections
            .iter()
            .map(|(root, maps)| CollectionInfo {
                volume_id: self.volume_id.0.clone(),
                kind: roots.get(root).copied().unwrap_or(CollectionKind::Manual),
                root_full_path: info.resolve_path(root),
                root_rel_path: root.clone(),
                notes: maps.note_count,
                files: maps.files_ci.len() as u64,
                online: info.online,
            })
            .collect()
    }
}

// ---------------------------------------------------------------------------------------------
// Collection detection
// ---------------------------------------------------------------------------------------------

pub fn detect_collections(records: &[FileRecord]) -> BTreeMap<String, CollectionKind> {
    let mut out = BTreeMap::new();
    for rec in records {
        let lower = rec.rel_path.to_lowercase();
        if rec.is_dir && file_name(&lower) == ".obsidian" {
            out.insert(parent(&rec.rel_path).to_string(), CollectionKind::Obsidian);
        } else if !rec.is_dir && (lower == "logseq/config.edn" || lower.ends_with("/logseq/config.edn")) {
            let logseq_dir = parent(&rec.rel_path);
            out.entry(parent(logseq_dir).to_string())
                .or_insert(CollectionKind::Logseq);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Map maintenance
// ---------------------------------------------------------------------------------------------

fn add_file(maps: &mut CollectionMaps, rel: &str) {
    let lower = rel.to_lowercase();
    if maps.files_ci.contains_key(&lower) {
        return;
    }
    maps.files_ci.insert(lower, rel.to_string());
    maps.by_key.entry(file_key(rel)).or_default().push(rel.to_string());
}

fn remove_file_from_maps(maps: &mut CollectionMaps, rel: &str) {
    if maps.files_ci.remove(&rel.to_lowercase()).is_none() {
        return;
    }
    let key = file_key(rel);
    if let Some(v) = maps.by_key.get_mut(&key) {
        v.retain(|p| p != rel);
        if v.is_empty() {
            maps.by_key.remove(&key);
        }
    }
}

fn add_note_contributions(maps: &mut CollectionMaps, rel: &str, parsed: &ParsedNote) {
    maps.note_count += 1;
    for a in &parsed.aliases {
        let v = maps.by_alias.entry(a.to_lowercase()).or_default();
        if !v.iter().any(|p| p == rel) {
            v.push(rel.to_string());
        }
    }
    for link in &parsed.links {
        if let Some(k) = link_key(link) {
            maps.inbound.entry(k).or_default().insert(rel.to_string());
        }
    }
}

fn remove_note_contributions(maps: &mut CollectionMaps, rel: &str, parsed: &ParsedNote) {
    maps.note_count = maps.note_count.saturating_sub(1);
    for a in &parsed.aliases {
        let key = a.to_lowercase();
        if let Some(v) = maps.by_alias.get_mut(&key) {
            v.retain(|p| p != rel);
            if v.is_empty() {
                maps.by_alias.remove(&key);
            }
        }
    }
    for link in &parsed.links {
        if let Some(k) = link_key(link) {
            if let Some(set) = maps.inbound.get_mut(&k) {
                set.remove(rel);
                if set.is_empty() {
                    maps.inbound.remove(&k);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Resolution
// ---------------------------------------------------------------------------------------------

fn resolve(root: &str, maps: &CollectionMaps, source: &str, link: &NoteLink) -> RelTarget {
    let target = link.target.replace('\\', "/");
    if target.is_empty() {
        return RelTarget::Resolved(source.to_string());
    }
    let root_lower = root.to_lowercase();
    let lookup = |rel: &str| -> Option<String> {
        let lower = rel.to_lowercase();
        if !is_within(&root_lower, &lower) {
            return None;
        }
        maps.files_ci
            .get(&lower)
            .or_else(|| maps.files_ci.get(&format!("{lower}.md")))
            .cloned()
    };

    if matches!(link.kind, LinkKind::Markdown | LinkKind::MarkdownEmbed) {
        let candidates = if let Some(abs) = target.strip_prefix('/') {
            vec![join_norm(root, abs)]
        } else {
            vec![join_norm(parent(source), &target), join_norm(root, &target)]
        };
        for c in candidates.into_iter().flatten() {
            if let Some(hit) = lookup(&c) {
                return RelTarget::Resolved(hit);
            }
        }
    } else if target.contains('/') {
        if let Some(hit) = join_norm(root, target.trim_start_matches('/')).and_then(|p| lookup(&p)) {
            return RelTarget::Resolved(hit);
        }
        // Path-suffix match: `[[sub/Note]]` matches `.../sub/Note.md` anywhere in the collection.
        let tail = target.trim_start_matches('/').to_lowercase();
        let tail_md = format!("{tail}.md");
        if let Some(key) = link_key(link) {
            if let Some(cands) = maps.by_key.get(&key) {
                let m: Vec<String> = cands
                    .iter()
                    .filter(|c| {
                        let l = c.to_lowercase();
                        l.ends_with(&format!("/{tail}"))
                            || l.ends_with(&format!("/{tail_md}"))
                            || l == tail
                            || l == tail_md
                    })
                    .cloned()
                    .collect();
                if let Some(r) = pick(m, source) {
                    return r;
                }
            }
        }
        return RelTarget::Unresolved;
    }

    // Name lookup (wiki links and Markdown-link fallback).
    let Some(key) = link_key(link) else {
        return RelTarget::Unresolved;
    };
    if let Some(cands) = maps.by_key.get(&key) {
        if let Some(r) = pick(cands.clone(), source) {
            return r;
        }
    }
    if link.kind.is_wiki() {
        if let Some(cands) = maps.by_alias.get(&link.target.to_lowercase()) {
            if let Some(r) = pick(cands.clone(), source) {
                return r;
            }
        }
    }
    RelTarget::Unresolved
}

/// Unique candidate wins; with several, a single candidate in the source's own folder wins;
/// otherwise the link is ambiguous (never guessed).
fn pick(mut cands: Vec<String>, source: &str) -> Option<RelTarget> {
    match cands.len() {
        0 => None,
        1 => Some(RelTarget::Resolved(cands.pop().unwrap())),
        _ => {
            let src_dir = parent(source).to_lowercase();
            let same: Vec<&String> = cands
                .iter()
                .filter(|c| parent(c).to_lowercase() == src_dir)
                .collect();
            if same.len() == 1 {
                return Some(RelTarget::Resolved(same[0].clone()));
            }
            cands.sort();
            Some(RelTarget::Ambiguous(cands))
        }
    }
}

fn to_public(info: &VolumeInfo, t: RelTarget) -> LinkTarget {
    match t {
        RelTarget::Resolved(rel) => LinkTarget::Resolved {
            full_path: info.resolve_path(&rel),
            rel_path: rel,
        },
        RelTarget::Ambiguous(c) => LinkTarget::Ambiguous {
            candidates: c.iter().map(|r| info.resolve_path(r)).collect(),
        },
        RelTarget::Unresolved => LinkTarget::Unresolved,
    }
}

// ---------------------------------------------------------------------------------------------
// Path helpers
// ---------------------------------------------------------------------------------------------

/// Files owned by the note app itself (settings, trash, Logseq backups) are not part of the graph;
/// Logseq's `logseq/bak/` holds `.md` copies that would otherwise make every name ambiguous.
fn is_app_internal(root: &str, rel: &str) -> bool {
    let inner = rel_to_root(root, rel).to_lowercase();
    inner.starts_with(".obsidian/") || inner.starts_with(".trash/") || inner.starts_with("logseq/")
}

fn normalize_root(rel: &str) -> String {
    rel.replace('\\', "/").trim_matches('/').to_string()
}

/// Is `path` (lowercase) inside `root` (lowercase)? The root itself counts.
fn is_within(root: &str, path: &str) -> bool {
    root.is_empty()
        || path == root
        || (path.len() > root.len() && path.starts_with(root) && path.as_bytes()[root.len()] == b'/')
}

fn parent(rel: &str) -> &str {
    rel.rfind('/').map(|i| &rel[..i]).unwrap_or("")
}

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn strip_note_ext(s: &str) -> String {
    let lower = s.to_lowercase();
    if lower.ends_with(".md") {
        s[..s.len() - 3].to_string()
    } else if lower.ends_with(".markdown") {
        s[..s.len() - 9].to_string()
    } else {
        s.to_string()
    }
}

/// Name key of a file: lowercase file name, with a Markdown extension stripped.
fn file_key(rel: &str) -> String {
    strip_note_ext(file_name(rel)).to_lowercase()
}

/// Name key a link targets (last path segment, lowercase, Markdown extension stripped).
fn link_key(link: &NoteLink) -> Option<String> {
    let t = link.target.replace('\\', "/");
    let t = t.trim_end_matches('/');
    if t.is_empty() {
        return None;
    }
    Some(strip_note_ext(file_name(t)).to_lowercase())
}

fn display_name(rel: &str) -> String {
    strip_note_ext(file_name(rel))
}

fn rel_to_root<'a>(root: &str, rel: &'a str) -> &'a str {
    if root.is_empty() {
        rel
    } else {
        rel.get(root.len() + 1..).unwrap_or(rel)
    }
}

/// Join `base` (a rel dir) with a relative `path`, resolving `.` and `..`.
/// Returns None if the path climbs above the volume root.
fn join_norm(base: &str, path: &str) -> Option<String> {
    let mut parts: Vec<&str> = base.split('/').filter(|s| !s.is_empty()).collect();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

fn match_rank(candidate: &str, q: &str) -> Option<u8> {
    if q.is_empty() || candidate.starts_with(q) {
        Some(0)
    } else if candidate.contains(q) {
        Some(2)
    } else {
        None
    }
}

fn note_title(rel: &str, parsed: &ParsedNote) -> String {
    parsed
        .title
        .clone()
        .unwrap_or_else(|| display_name(rel))
}

#[cfg(test)]
mod tests {
    use super::super::parse::parse_note;
    use super::*;
    use magni_core::{DriveKind, FilesystemKind};
    use std::path::PathBuf;

    fn info() -> VolumeInfo {
        VolumeInfo {
            id: VolumeId("root-test".into()),
            label: String::new(),
            filesystem: FilesystemKind::Ntfs,
            drive_kind: DriveKind::Folder,
            serial_number: None,
            mount_point: Some(PathBuf::from("C:\\Data")),
            last_mount_point: PathBuf::from("C:\\Data"),
            online: true,
            indexed_files: 0,
            last_indexed_ms: 0,
        }
    }

    fn rec(p: &str) -> FileRecord {
        FileRecord {
            rel_path: p.into(),
            size: 1,
            mtime_ms: 1,
            is_dir: !p.contains('.') || p.ends_with(".obsidian"),
        }
    }

    /// Builds an index from (path, content) pairs; directories are inferred.
    fn build(files: &[(&str, &str)], extra: &[&str]) -> VolumeLinkIndex {
        let mut records: Vec<FileRecord> = extra.iter().map(|p| rec(p)).collect();
        records.extend(files.iter().map(|(p, _)| FileRecord {
            rel_path: (*p).into(),
            size: 1,
            mtime_ms: 1,
            is_dir: false,
        }));
        let mut idx = VolumeLinkIndex::new(VolumeId("root-test".into()));
        let todo = idx.rebuild(&records);
        for r in todo {
            let text = files.iter().find(|(p, _)| *p == r.rel_path).unwrap().1;
            idx.apply_parsed(&r, parse_note(text));
        }
        idx
    }

    fn resolved(t: &LinkTarget) -> Option<&str> {
        match t {
            LinkTarget::Resolved { rel_path, .. } => Some(rel_path),
            _ => None,
        }
    }

    #[test]
    fn detects_obsidian_and_logseq_collections() {
        let d = detect_collections(&[
            rec("Vault/.obsidian"),
            FileRecord {
                rel_path: "Graph/logseq/config.edn".into(),
                size: 1,
                mtime_ms: 1,
                is_dir: false,
            },
        ]);
        assert_eq!(d.get("Vault"), Some(&CollectionKind::Obsidian));
        assert_eq!(d.get("Graph"), Some(&CollectionKind::Logseq));
    }

    #[test]
    fn notes_outside_collections_are_ignored() {
        let idx = build(
            &[("Vault/a.md", "[[b]]"), ("Vault/b.md", ""), ("Other/c.md", "[[b]]")],
            &["Vault/.obsidian"],
        );
        assert_eq!(idx.note_count(), 2);
        let bl = idx.backlinks(&info(), "Vault/b.md").unwrap();
        assert_eq!(bl.len(), 1);
        assert_eq!(bl[0].source_rel_path, "Vault/a.md");
        assert!(idx.backlinks(&info(), "Other/c.md").is_none());
    }

    #[test]
    fn resolves_wiki_md_alias_and_attachments() {
        let idx = build(
            &[
                ("V/Notes/Plan.md", "---\naliases: [Roadmap]\n---\n"),
                (
                    "V/Daily/today.md",
                    "[[plan]] [[Roadmap]] ![[chart.png]] [rel](../Notes/Plan.md) [abs](/Notes/Plan.md) [[Missing]] [[report.pdf]]",
                ),
                ("V/img/chart.png", ""),
                ("V/docs/report.pdf", ""),
            ],
            &["V/.obsidian"],
        );
        let out = idx.outlinks(&info(), "V/Daily/today.md").unwrap();
        let r: Vec<Option<&str>> = out.iter().map(|o| resolved(&o.target)).collect();
        assert_eq!(
            r,
            vec![
                Some("V/Notes/Plan.md"),
                Some("V/Notes/Plan.md"),
                Some("V/img/chart.png"),
                Some("V/Notes/Plan.md"),
                Some("V/Notes/Plan.md"),
                None,
                Some("V/docs/report.pdf"),
            ]
        );
        assert_eq!(out[5].target, LinkTarget::Unresolved);

        // Backlinks reach non-Markdown attachments too.
        assert_eq!(idx.backlinks(&info(), "V/docs/report.pdf").unwrap().len(), 1);
        // Plan has 4 inbound links from today.md (name, alias, relative, vault-absolute).
        assert_eq!(idx.backlinks(&info(), "v/notes/PLAN.md").unwrap().len(), 4);
    }

    #[test]
    fn colliding_names_are_ambiguous_unless_same_folder_or_path_qualified() {
        let idx = build(
            &[
                ("V/a/index.md", ""),
                ("V/b/index.md", ""),
                ("V/a/src.md", "[[index]]"),
                ("V/top.md", "[[index]] [[b/index]]"),
            ],
            &["V/.obsidian"],
        );
        let a = idx.outlinks(&info(), "V/a/src.md").unwrap();
        assert_eq!(resolved(&a[0].target), Some("V/a/index.md"));

        let top = idx.outlinks(&info(), "V/top.md").unwrap();
        assert!(matches!(&top[0].target, LinkTarget::Ambiguous { candidates } if candidates.len() == 2));
        assert_eq!(resolved(&top[1].target), Some("V/b/index.md"));
    }

    #[test]
    fn collections_are_isolated_and_nested_roots_win() {
        let idx = build(
            &[
                ("A/x.md", "[[shared]]"),
                ("A/shared.md", ""),
                ("B/shared.md", ""),
                ("A/Inner/y.md", "[[shared]]"),
            ],
            &["A/.obsidian", "B/.obsidian", "A/Inner/.obsidian"],
        );
        assert_eq!(idx.collection_count(), 3);
        let bl = idx.backlinks(&info(), "A/shared.md").unwrap();
        assert_eq!(bl.len(), 1);
        let y = idx.outlinks(&info(), "A/Inner/y.md").unwrap();
        assert_eq!(y[0].target, LinkTarget::Unresolved);
    }

    #[test]
    fn unresolved_links_resolve_when_target_appears_and_break_on_delete() {
        let mut idx = build(&[("V/a.md", "[[Later]]")], &["V/.obsidian"]);
        assert_eq!(idx.outlinks(&info(), "V/a.md").unwrap()[0].target, LinkTarget::Unresolved);

        let later = FileRecord {
            rel_path: "V/Later.md".into(),
            size: 0,
            mtime_ms: 5,
            is_dir: false,
        };
        assert!(idx.upsert_file(&later));
        idx.apply_parsed(&later, parse_note(""));
        assert_eq!(idx.backlinks(&info(), "V/Later.md").unwrap().len(), 1);

        idx.remove_path("V/Later.md");
        assert_eq!(idx.outlinks(&info(), "V/a.md").unwrap()[0].target, LinkTarget::Unresolved);
    }

    #[test]
    fn edits_replace_old_links() {
        let mut idx = build(&[("V/a.md", "[[b]]"), ("V/b.md", ""), ("V/c.md", "")], &["V/.obsidian"]);
        let a = FileRecord {
            rel_path: "V/a.md".into(),
            size: 2,
            mtime_ms: 2,
            is_dir: false,
        };
        assert!(idx.upsert_file(&a));
        idx.apply_parsed(&a, parse_note("[[c]]"));
        assert!(idx.backlinks(&info(), "V/b.md").unwrap().is_empty());
        assert_eq!(idx.backlinks(&info(), "V/c.md").unwrap().len(), 1);
    }

    #[test]
    fn app_internal_folders_are_excluded() {
        let idx = build(
            &[
                ("G/pages/Topic.md", "[[Other]]"),
                ("G/pages/Other.md", ""),
                ("G/logseq/bak/pages/Other.md", ""),
                ("G/logseq/config.edn", ""),
            ],
            &[],
        );
        assert_eq!(idx.note_count(), 2);
        let out = idx.outlinks(&info(), "G/pages/Topic.md").unwrap();
        assert_eq!(resolved(&out[0].target), Some("G/pages/Other.md"));
    }

    #[test]
    fn removing_a_directory_removes_its_notes() {
        let mut idx = build(&[("V/d/a.md", "[[b]]"), ("V/b.md", "")], &["V/.obsidian"]);
        idx.remove_path("V/d");
        assert_eq!(idx.note_count(), 1);
        assert!(idx.backlinks(&info(), "V/b.md").unwrap().is_empty());
    }

    #[test]
    fn manual_root_and_completion_and_tags() {
        let records = vec![
            FileRecord { rel_path: "Notes/Alpha.md".into(), size: 1, mtime_ms: 1, is_dir: false },
            FileRecord { rel_path: "Notes/sub/Alpine.md".into(), size: 1, mtime_ms: 1, is_dir: false },
        ];
        let mut idx = VolumeLinkIndex::new(VolumeId("root-test".into()));
        assert!(idx.rebuild(&records).is_empty());
        assert!(idx.set_manual_root("Notes", true));
        let todo = idx.rebuild(&records);
        assert_eq!(todo.len(), 2);
        idx.apply_parsed(&todo[0], parse_note("---\naliases: [Ascent]\ntags: [proj/x]\n---\n"));
        idx.apply_parsed(&todo[1], parse_note("#proj"));

        let c = idx.complete(&info(), "Notes/Alpha.md", "al", 10).unwrap();
        let labels: Vec<_> = c.iter().map(|x| x.label.as_str()).collect();
        assert_eq!(labels, vec!["Alpha", "Alpine"]);
        let c2 = idx.complete(&info(), "Notes/Alpha.md", "asc", 10).unwrap();
        assert_eq!(c2[0].via_alias.as_deref(), Some("Ascent"));
        assert!(c2[0].insert.ends_with("|Ascent"));

        assert_eq!(idx.notes_with_tag(&info(), "#proj", None).len(), 2);
        assert_eq!(idx.notes_with_tag(&info(), "proj/x", None).len(), 1);
        assert_eq!(idx.tags(None).len(), 2);
    }
}
