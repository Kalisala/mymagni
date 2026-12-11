use crate::trigram::extract_trigrams;
use chrono::Utc;
use magni_core::{FileRecord, Query, SearchHit, TypeFilter, VolumeInfo};
use memchr::memmem;
use roaring::RoaringBitmap;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default)]
pub struct DeltaStats {
    pub added: u64,
    pub updated: u64,
    pub removed: u64,
    pub unchanged: u64,
}

#[derive(Debug, Clone)]
struct EntrySlot {
    path_offset: u32,
    path_len: u32,
    name_rel_offset: u32,
    lower_offset: u32,
    lower_len: u32,
    lower_name_rel_offset: u32,
    size: u64,
    mtime_ms: i64,
    is_dir: bool,
    alive: bool,
}

/// Per-volume compact in-RAM filename & metadata partition with Roaring-bitmap trigram indexing.
/// Stores paths relative to the volume root so drive-letter changes (E:\ -> G:\) remap instantly.
pub struct VolumePartition {
    pub info: VolumeInfo,
    path_arena: Vec<u8>,
    lower_arena: Vec<u8>,
    entries: Vec<EntrySlot>,
    /// Normalized lowercase relative path -> entry id for O(1) incremental updates & delta reconnects.
    path_to_id: HashMap<String, u32>,
    /// 24-bit trigram -> RoaringBitmap of entry ids.
    trigrams: HashMap<u32, RoaringBitmap>,
    /// Lowercase extension -> interned id.
    ext_to_id: HashMap<String, u16>,
    /// Extension id -> RoaringBitmap of entry ids.
    ext_bitmaps: HashMap<u16, RoaringBitmap>,
    /// Dead/replaced entry ids subtracted from bitmap queries.
    tombstones: RoaringBitmap,
    alive_count: u64,
}

impl VolumePartition {
    pub fn new(info: VolumeInfo) -> Self {
        Self {
            info,
            path_arena: Vec::with_capacity(64 * 1024),
            lower_arena: Vec::with_capacity(64 * 1024),
            entries: Vec::with_capacity(1024),
            path_to_id: HashMap::with_capacity(1024),
            trigrams: HashMap::with_capacity(4096),
            ext_to_id: HashMap::with_capacity(128),
            ext_bitmaps: HashMap::with_capacity(128),
            tombstones: RoaringBitmap::new(),
            alive_count: 0,
        }
    }

    pub fn from_records(mut info: VolumeInfo, records: Vec<FileRecord>) -> Self {
        let mut part = Self::new(info.clone());
        let cap = records.len();
        part.entries.reserve(cap);
        part.path_to_id.reserve(cap);
        part.path_arena.reserve(cap.saturating_mul(48));
        part.lower_arena.reserve(cap.saturating_mul(48));

        let mut trigram_buf = Vec::with_capacity(128);
        for rec in records {
            part.insert_internal(rec, &mut trigram_buf);
        }
        info.indexed_files = part.alive_count;
        part.info = info;
        part
    }

    pub fn alive_count(&self) -> u64 {
        self.alive_count
    }

    pub fn export_records(&self) -> Vec<FileRecord> {
        let mut out = Vec::with_capacity(self.alive_count as usize);
        for slot in &self.entries {
            if !slot.alive {
                continue;
            }
            let rel_path = self.slot_path(slot).to_string();
            out.push(FileRecord {
                rel_path,
                size: slot.size,
                mtime_ms: slot.mtime_ms,
                is_dir: slot.is_dir,
            });
        }
        out
    }

    /// Case-insensitive lookup of one alive entry; returns it with its indexed (canonical) casing.
    pub fn lookup(&self, rel_path: &str) -> Option<FileRecord> {
        let id = *self.path_to_id.get(&normalize_key(rel_path))?;
        let slot = self.entries.get(id as usize).filter(|s| s.alive)?;
        Some(FileRecord {
            rel_path: self.slot_path(slot).to_string(),
            size: slot.size,
            mtime_ms: slot.mtime_ms,
            is_dir: slot.is_dir,
        })
    }

    pub fn upsert(&mut self, record: FileRecord) {
        let mut trigram_buf = Vec::with_capacity(128);
        self.insert_internal(record, &mut trigram_buf);
        self.info.indexed_files = self.alive_count;
    }

    pub fn remove_by_rel_path(&mut self, rel_path: &str) -> bool {
        let key = normalize_key(rel_path);
        if let Some(id) = self.path_to_id.remove(&key) {
            self.mark_dead(id);
            self.info.indexed_files = self.alive_count;
            true
        } else {
            false
        }
    }

    /// Remove a directory and all indexed descendants under `rel_dir_prefix` (returns removed paths).
    pub fn remove_by_rel_prefix(&mut self, rel_dir_prefix: &str) -> Vec<String> {
        let base = normalize_key(rel_dir_prefix).trim_end_matches('/').to_string();
        if base.is_empty() {
            return Vec::new();
        }
        let slash_prefix = format!("{base}/");
        let matching: Vec<(String, u32)> = self
            .path_to_id
            .iter()
            .filter(|(k, _)| *k == &base || k.starts_with(&slash_prefix))
            .map(|(k, &id)| (k.clone(), id))
            .collect();

        let mut removed_paths = Vec::with_capacity(matching.len());
        for (k, id) in matching {
            self.path_to_id.remove(&k);
            if let Some(slot) = self.entries.get(id as usize) {
                if slot.alive {
                    removed_paths.push(self.slot_path(slot).to_string());
                }
            }
            self.mark_dead(id);
        }
        self.info.indexed_files = self.alive_count;
        removed_paths
    }

    /// Reconcile a full or reconnect scan against the existing partition (ideal for exFAT reconnects).
    /// Unchanged `(rel_path, size, mtime_ms, is_dir)` entries are skipped; deleted entries are tombstoned.
    pub fn reconcile_scan(&mut self, records: Vec<FileRecord>) -> DeltaStats {
        let mut stats = DeltaStats::default();
        let mut seen_ids: HashSet<u32> = HashSet::with_capacity(records.len());
        let mut trigram_buf = Vec::with_capacity(128);

        for rec in records {
            let key = normalize_key(&rec.rel_path);
            if let Some(&existing_id) = self.path_to_id.get(&key) {
                let slot = &self.entries[existing_id as usize];
                if slot.alive
                    && slot.size == rec.size
                    && slot.mtime_ms == rec.mtime_ms
                    && slot.is_dir == rec.is_dir
                    && self.slot_path(slot) == rec.rel_path
                {
                    seen_ids.insert(existing_id);
                    stats.unchanged += 1;
                    continue;
                }
                let new_id = self.insert_internal(rec, &mut trigram_buf);
                seen_ids.insert(new_id);
                stats.updated += 1;
            } else {
                let new_id = self.insert_internal(rec, &mut trigram_buf);
                seen_ids.insert(new_id);
                stats.added += 1;
            }
        }

        // Remove any previously alive paths no longer present on disk.
        let to_remove: Vec<(String, u32)> = self
            .path_to_id
            .iter()
            .filter(|&(_, id)| !seen_ids.contains(id))
            .map(|(k, &id)| (k.clone(), id))
            .collect();

        for (k, id) in to_remove {
            self.path_to_id.remove(&k);
            self.mark_dead(id);
            stats.removed += 1;
        }

        self.info.indexed_files = self.alive_count;
        self.info.last_indexed_ms = Utc::now().timestamp_millis();
        stats
    }

    fn insert_internal(&mut self, record: FileRecord, trigram_buf: &mut Vec<u32>) -> u32 {
        let normalized_rel = record.rel_path.replace('\\', "/");
        let lower_rel = normalized_rel.to_lowercase();

        if let Some(&old_id) = self.path_to_id.get(&lower_rel) {
            self.mark_dead(old_id);
        }

        let id = self.entries.len() as u32;
        let path_offset = self.path_arena.len() as u32;
        self.path_arena.extend_from_slice(normalized_rel.as_bytes());
        let path_len = normalized_rel.len() as u32;

        let name_rel_offset = normalized_rel
            .rfind('/')
            .map(|pos| (pos + 1) as u32)
            .unwrap_or(0);

        let lower_offset = self.lower_arena.len() as u32;
        self.lower_arena.extend_from_slice(lower_rel.as_bytes());
        let lower_len = lower_rel.len() as u32;

        let lower_name_rel_offset = lower_rel
            .rfind('/')
            .map(|pos| (pos + 1) as u32)
            .unwrap_or(0);

        let ext_id = if record.is_dir {
            0
        } else {
            let name = &lower_rel[lower_name_rel_offset as usize..];
            match name.rfind('.') {
                Some(dot) if dot > 0 && dot + 1 < name.len() => {
                    let ext = &name[dot + 1..];
                    self.intern_ext(ext)
                }
                _ => 0,
            }
        };

        extract_trigrams(lower_rel.as_bytes(), trigram_buf);
        for &tri in trigram_buf.iter() {
            self.trigrams.entry(tri).or_default().insert(id);
        }

        if ext_id != 0 {
            self.ext_bitmaps.entry(ext_id).or_default().insert(id);
        }

        self.entries.push(EntrySlot {
            path_offset,
            path_len,
            name_rel_offset,
            lower_offset,
            lower_len,
            lower_name_rel_offset,
            size: record.size,
            mtime_ms: record.mtime_ms,
            is_dir: record.is_dir,
            alive: true,
        });

        self.path_to_id.insert(lower_rel, id);
        self.alive_count += 1;
        id
    }

    fn mark_dead(&mut self, id: u32) {
        if let Some(slot) = self.entries.get_mut(id as usize) {
            if slot.alive {
                slot.alive = false;
                self.tombstones.insert(id);
                self.alive_count = self.alive_count.saturating_sub(1);
            }
        }
    }

    fn intern_ext(&mut self, ext: &str) -> u16 {
        if let Some(&id) = self.ext_to_id.get(ext) {
            return id;
        }
        let next = (self.ext_to_id.len() + 1).min(u16::MAX as usize) as u16;
        if next == u16::MAX {
            return 0;
        }
        self.ext_to_id.insert(ext.to_string(), next);
        next
    }

    #[inline]
    fn slot_path(&self, slot: &EntrySlot) -> &str {
        let start = slot.path_offset as usize;
        let end = start + slot.path_len as usize;
        // Safe because we only push valid UTF-8 strings.
        unsafe { std::str::from_utf8_unchecked(&self.path_arena[start..end]) }
    }

    #[inline]
    fn slot_lower(&self, slot: &EntrySlot) -> &str {
        let start = slot.lower_offset as usize;
        let end = start + slot.lower_len as usize;
        unsafe { std::str::from_utf8_unchecked(&self.lower_arena[start..end]) }
    }

    /// Execute a Tier 1 filename/path search on this partition.
    pub fn search(&self, query: &Query) -> (Vec<SearchHit>, usize) {
        if self.alive_count == 0 {
            return (Vec::new(), 0);
        }
        let root_scope = crate::manager::volume_root_scope(&self.info, query);
        if root_scope == crate::manager::VolumeRootScope::None {
            return (Vec::new(), 0);
        }

        // 1. Build candidate bitmap from extension filter + trigrams (smallest-first intersection).
        let mut bitmap_refs: Vec<&RoaringBitmap> = Vec::new();
        let mut owned_ext_union: Option<RoaringBitmap> = None;

        let eff_exts = query.effective_extensions();
        if !eff_exts.is_empty() {
            let mut union = RoaringBitmap::new();
            for ext in &eff_exts {
                if let Some(&eid) = self.ext_to_id.get(ext.as_str()) {
                    if let Some(bm) = self.ext_bitmaps.get(&eid) {
                        union |= bm;
                    }
                }
            }
            if union.is_empty() {
                return (Vec::new(), 0);
            }
            owned_ext_union = Some(union);
        }

        let mut tri_buf = Vec::new();
        for term in query.terms.iter().chain(query.path_filters.iter()) {
            let lower = term.to_lowercase();
            extract_trigrams(lower.as_bytes(), &mut tri_buf);
            for &tri in &tri_buf {
                match self.trigrams.get(&tri) {
                    Some(bm) => bitmap_refs.push(bm),
                    None => return (Vec::new(), 0), // Trigram absent => 0 matches guaranteed!
                }
            }
        }

        let candidate_bitmap: Option<RoaringBitmap> =
            if owned_ext_union.is_some() || !bitmap_refs.is_empty() {
                bitmap_refs.sort_unstable_by_key(|b| b.len());

                let mut acc = if let Some(ext_bm) = owned_ext_union {
                    ext_bm
                } else {
                    bitmap_refs[0].clone()
                };

                for bm in bitmap_refs {
                    acc &= bm;
                    if acc.is_empty() {
                        return (Vec::new(), 0);
                    }
                }

                if !self.tombstones.is_empty() {
                    acc -= &self.tombstones;
                }
                Some(acc)
            } else {
                None
            };

        // Prebuild SIMD substring finders for fast exact verification.
        let pos_finders: Vec<(String, memmem::Finder<'static>)> = query
            .terms
            .iter()
            .map(|t| {
                let needle = if query.case_sensitive {
                    t.clone()
                } else {
                    t.to_lowercase()
                };
                let finder = memmem::Finder::new(needle.as_bytes()).into_owned();
                (needle, finder)
            })
            .collect();

        let neg_finders: Vec<memmem::Finder<'static>> = query
            .exclude_terms
            .iter()
            .map(|t| {
                let needle = if query.case_sensitive {
                    t.clone()
                } else {
                    t.to_lowercase()
                };
                memmem::Finder::new(needle.as_bytes()).into_owned()
            })
            .collect();

        let path_finders: Vec<memmem::Finder<'static>> = query
            .path_filters
            .iter()
            .map(|p| memmem::Finder::new(p.as_bytes()).into_owned())
            .collect();

        let mut hits = Vec::new();
        let mut candidates_checked = 0usize;
        let volume_label = self.info.display_name();

        let mut eval_entry = |id: u32| {
            let slot = &self.entries[id as usize];
            if !slot.alive {
                return;
            }
            candidates_checked += 1;

            // Type filter
            match query.type_filter {
                TypeFilter::All => {}
                TypeFilter::FilesOnly if slot.is_dir => return,
                TypeFilter::DirsOnly if !slot.is_dir => return,
                _ => {}
            }

            // Size filter
            for sc in &query.size_constraints {
                if !sc.matches(slot.size) {
                    return;
                }
            }

            // Modified date range filter
            if let Some(after_ms) = query.modified_after_ms {
                if slot.mtime_ms < after_ms {
                    return;
                }
            }
            if let Some(before_ms) = query.modified_before_ms {
                if slot.mtime_ms == 0 || slot.mtime_ms > before_ms {
                    return;
                }
            }

            let orig_path = self.slot_path(slot);
            if !root_scope.allows_rel(orig_path) {
                return;
            }
            let lower_path = self.slot_lower(slot);
            let haystack = if query.case_sensitive {
                orig_path
            } else {
                lower_path
            };

            // Path filters (`in:...`) always checked against lower_path.
            for pf in &path_finders {
                if pf.find(lower_path.as_bytes()).is_none() {
                    return;
                }
            }

            // Exclusions (`-term`)
            for nf in &neg_finders {
                if nf.find(haystack.as_bytes()).is_some() {
                    return;
                }
            }

            let orig_name = &orig_path[slot.name_rel_offset as usize..];
            let cmp_name = if query.case_sensitive {
                orig_name
            } else {
                &lower_path[slot.lower_name_rel_offset as usize..]
            };

            // Verify all positive terms & compute relevance score + highlight spans.
            let mut score: f32 = 0.0;
            let mut highlights: Vec<(usize, usize)> = Vec::new();

            for (needle, finder) in &pos_finders {
                if let Some(pos) = finder.find(cmp_name.as_bytes()) {
                    // Match directly in file name -> highest boost.
                    if pos == 0 && needle.len() == cmp_name.len() {
                        score += 100.0;
                    } else if pos == 0 {
                        score += 60.0;
                    } else {
                        score += 40.0;
                    }
                    // Map highlight span safely into orig_name if byte lengths match (true for ASCII).
                    if orig_name.len() == cmp_name.len() {
                        highlights.push((pos, pos + needle.len()));
                    }
                } else if finder.find(haystack.as_bytes()).is_some() {
                    // Match in parent path.
                    score += 15.0;
                } else {
                    return;
                }
            }

            // Slight preference for online files & shorter paths & non-dirs on tie.
            if self.info.online {
                score += 2.0;
            }
            if !slot.is_dir {
                score += 0.5;
            }
            score -= (orig_path.len() as f32) * 0.01;

            hits.push(SearchHit {
                volume_id: self.info.id.clone(),
                volume_label: volume_label.clone(),
                online: self.info.online,
                full_path: self.info.resolve_path(orig_path),
                rel_path: orig_path.to_string(),
                file_name: orig_name.to_string(),
                size: slot.size,
                mtime_ms: slot.mtime_ms,
                is_dir: slot.is_dir,
                score,
                name_highlights: highlights,
                match_count: 0,
                context_hunks: Vec::new(),
                semantic: None,
            });
        };

        if let Some(bm) = candidate_bitmap {
            for id in bm.iter() {
                eval_entry(id);
            }
        } else {
            for id in 0..self.entries.len() as u32 {
                eval_entry(id);
            }
        }

        (hits, candidates_checked)
    }
}

fn normalize_key(rel_path: &str) -> String {
    rel_path.replace('\\', "/").to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use magni_core::{DriveKind, FilesystemKind, VolumeId};
    use std::path::PathBuf;

    fn sample_volume(online: bool) -> VolumeInfo {
        VolumeInfo {
            id: VolumeId::from_serial("exfat", 0xDEADBEEF),
            label: "BackupSSD".to_string(),
            filesystem: FilesystemKind::ExFat,
            drive_kind: DriveKind::Removable,
            serial_number: Some(0xDEADBEEF),
            mount_point: if online {
                Some(PathBuf::from("E:\\"))
            } else {
                None
            },
            last_mount_point: PathBuf::from("E:\\"),
            online,
            indexed_files: 0,
            last_indexed_ms: 0,
        }
    }

    #[test]
    fn trigram_search_and_exfat_delta_reconnect() {
        let records = vec![
            FileRecord {
                rel_path: "Finance/2026/tax_invoice_march.pdf".into(),
                size: 120_000,
                mtime_ms: 1_700_000_000_000,
                is_dir: false,
            },
            FileRecord {
                rel_path: "Finance/2026/tax_draft.pdf".into(),
                size: 50_000,
                mtime_ms: 1_700_000_000_000,
                is_dir: false,
            },
            FileRecord {
                rel_path: "Code/mymagni/src/main.rs".into(),
                size: 4_096,
                mtime_ms: 1_700_000_000_000,
                is_dir: false,
            },
        ];

        let mut part = VolumePartition::from_records(sample_volume(true), records);
        assert_eq!(part.alive_count(), 3);

        // Query with extension + exclusion
        let q = Query::parse("tax ext:pdf -draft");
        let (hits, _) = part.search(&q);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file_name, "tax_invoice_march.pdf");

        // Simulate drive remounting on G:\ with 1 unchanged, 1 updated, 1 removed, 1 added
        part.info.mount_point = Some(PathBuf::from("G:\\"));
        part.info.last_mount_point = PathBuf::from("G:\\");
        let delta = part.reconcile_scan(vec![
            FileRecord {
                rel_path: "Finance/2026/tax_invoice_march.pdf".into(),
                size: 120_000,
                mtime_ms: 1_700_000_000_000,
                is_dir: false,
            },
            FileRecord {
                rel_path: "Code/mymagni/src/main.rs".into(),
                size: 8_192, // modified size
                mtime_ms: 1_700_000_500_000,
                is_dir: false,
            },
            FileRecord {
                rel_path: "Notes/roadmap.md".into(),
                size: 2_048,
                mtime_ms: 1_700_000_600_000,
                is_dir: false,
            },
        ]);

        assert_eq!(delta.unchanged, 1);
        assert_eq!(delta.updated, 1);
        assert_eq!(delta.removed, 1);
        assert_eq!(delta.added, 1);
        assert_eq!(part.alive_count(), 3);

        // Verify remapped drive letter G:\ in full_path
        let (hits2, _) = part.search(&Query::parse("invoice"));
        assert_eq!(hits2.len(), 1);
        assert!(hits2[0].full_path.starts_with("G:"));
    }

    #[test]
    fn remove_by_rel_prefix_removes_subtree_only() {
        let records = vec![
            FileRecord {
                rel_path: "Docs".into(),
                size: 0,
                mtime_ms: 1,
                is_dir: true,
            },
            FileRecord {
                rel_path: "Docs/a.txt".into(),
                size: 10,
                mtime_ms: 1,
                is_dir: false,
            },
            FileRecord {
                rel_path: "Docs/sub/b.txt".into(),
                size: 20,
                mtime_ms: 1,
                is_dir: false,
            },
            FileRecord {
                rel_path: "DocsBackup/keep.txt".into(),
                size: 30,
                mtime_ms: 1,
                is_dir: false,
            },
        ];

        let mut part = VolumePartition::from_records(sample_volume(true), records);
        assert_eq!(part.alive_count(), 4);

        let removed = part.remove_by_rel_prefix("Docs");
        assert_eq!(removed.len(), 3);
        assert_eq!(part.alive_count(), 1);

        let (hits, _) = part.search(&Query::parse("keep"));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file_name, "keep.txt");
    }
}
