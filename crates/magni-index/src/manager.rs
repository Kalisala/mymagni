use crate::content::{
    CompiledMatcher, ContentBatchStats, TrigramPlan, VolumeContentIndex,
};
use crate::links::{self, LinkBatchStats, ParsedNote, VolumeLinkIndex};
use crate::partition::{DeltaStats, VolumePartition};
use crate::persistence;
use anyhow::{Result, anyhow};
use chrono::Utc;
use magni_core::{
    BacklinksResponse, CollectionInfo, DriveKind, FileRecord, LinkCompletion, LinkTarget,
    OnlineFilter, OutlinksResponse, Query, QueryMode, SearchHit, SearchResponse, SortOrder,
    VolumeId, VolumeInfo,
};
use crate::annotations::AnnotState;
use parking_lot::{Mutex, RwLock};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexStatus {
    pub total_files: u64,
    pub total_volumes: usize,
    pub online_volumes: usize,
    pub offline_volumes: usize,
    pub content_docs: u64,
    pub content_shards: usize,
    pub content_l0_docs: usize,
    pub content_disk_bytes: u64,
    pub cached_text_docs: usize,
    pub cached_text_bytes: u64,
    pub data_dir: PathBuf,
    /// Note collections (Obsidian / Logseq / manual) tracked by the K1 link graph.
    #[serde(default)]
    pub link_collections: usize,
    /// Markdown notes parsed into the link graph.
    #[serde(default)]
    pub link_notes: u64,
}

/// Thread-safe coordinator over Tier 1 (per-volume RAM filename partitions)
/// and Tier 2 (per-volume mmap'd trigram content shards + hot L0 delta shard).
pub struct IndexManager {
    data_dir: PathBuf,
    max_content_file_bytes: u64,
    pub(crate) partitions: RwLock<HashMap<VolumeId, VolumePartition>>,
    pub(crate) content_indices: RwLock<HashMap<VolumeId, VolumeContentIndex>>,
    /// K1 link graph, only for volumes containing at least one note collection.
    pub(crate) links: RwLock<HashMap<VolumeId, VolumeLinkIndex>>,
    /// K3 sidecar annotations (`annotations.sqlite`), opened on first use.
    pub(crate) annotations: Mutex<AnnotState>,
    /// K4 semantic roots, passage vectors and the (lazily loaded) embedding model.
    pub(crate) semantic: crate::semantic::Semantic,
}

impl IndexManager {
    pub fn new(data_dir: PathBuf) -> Self {
        Self::with_max_content_bytes(data_dir, 8 * 1024 * 1024)
    }

    pub fn with_max_content_bytes(data_dir: PathBuf, max_content_file_bytes: u64) -> Self {
        let semantic = crate::semantic::Semantic::new(&data_dir);
        Self {
            data_dir,
            max_content_file_bytes,
            partitions: RwLock::new(HashMap::new()),
            content_indices: RwLock::new(HashMap::new()),
            links: RwLock::new(HashMap::new()),
            annotations: Mutex::new(AnnotState::Unopened),
            semantic,
        }
    }

    pub fn load_from_disk(&self) -> Result<usize> {
        let loaded = persistence::load_all_partitions(&self.data_dir)?;
        let count = loaded.len();

        let mut vol_ids = Vec::with_capacity(count);
        {
            let mut guard = self.partitions.write();
            for part in loaded {
                vol_ids.push(part.info.id.clone());
                guard.insert(part.info.id.clone(), part);
            }
        }

        self.restore_links(&vol_ids);
        self.semantic_refresh_roots();

        // Open existing Tier 2 mmap'd content indices for each loaded volume (near-zero idle RAM).
        let mut content_guard = self.content_indices.write();
        for vid in vol_ids {
            match VolumeContentIndex::open_or_create(&self.data_dir, vid.clone()) {
                Ok(cidx) => {
                    if cidx.stats().indexed_docs > 0 || cidx.stats().shard_count > 0 {
                        content_guard.insert(vid, cidx);
                    }
                }
                Err(err) => {
                    tracing::warn!(volume = %vid, error = %err, "failed opening content index");
                }
            }
        }

        Ok(count)
    }

    /// Reconcile currently mounted volumes with persisted partitions:
    /// - Remaps drive letters (e.g. exFAT E:\ -> G:\) by stable VolumeId without re-indexing.
    /// - Marks unplugged volumes offline while preserving their searchable index.
    pub fn sync_mounted_volumes(&self, mounted: &[VolumeInfo]) {
        let mut guard = self.partitions.write();
        let mounted_ids: HashSet<&VolumeId> = mounted.iter().map(|v| &v.id).collect();

        for (id, part) in guard.iter_mut() {
            if !mounted_ids.contains(id) {
                // Folder-scoped roots (`root-...` / DriveKind::Folder) are not returned by
                // drive-letter enumeration; check whether the directory itself is accessible.
                let is_folder_root =
                    part.info.drive_kind == DriveKind::Folder || id.as_str().starts_with("root-");
                if is_folder_root && part.info.last_mount_point.exists() {
                    part.info.online = true;
                    part.info.mount_point = Some(part.info.last_mount_point.clone());
                } else {
                    part.info.online = false;
                    part.info.mount_point = None;
                }
            }
        }

        for mv in mounted {
            if let Some(part) = guard.get_mut(&mv.id) {
                part.info.online = true;
                part.info.mount_point = mv.mount_point.clone();
                if let Some(mp) = &mv.mount_point {
                    part.info.last_mount_point = mp.clone();
                }
                if !mv.label.is_empty() {
                    part.info.label = mv.label.clone();
                }
                part.info.filesystem = mv.filesystem;
                part.info.drive_kind = mv.drive_kind;
            }
        }
        drop(guard);
        self.semantic_refresh_roots();
    }

    /// Mark a volume offline (e.g. before Safe Eject or on unmount) while keeping its index searchable.
    pub fn mark_volume_offline(&self, volume_id: &VolumeId) -> bool {
        {
            let mut cguard = self.content_indices.write();
            if let Some(cidx) = cguard.get_mut(volume_id) {
                let _ = cidx.flush_l0();
                let _ = cidx.save_manifest();
            }
        }

        let mut guard = self.partitions.write();
        if let Some(part) = guard.get_mut(volume_id) {
            part.info.online = false;
            part.info.mount_point = None;
            return true;
        }
        false
    }

    /// Completely remove a volume from Tier 1, Tier 2, and disk snapshots/cache.
    pub fn remove_volume(&self, volume_id: &VolumeId) -> Result<bool> {
        let removed_t1 = self.partitions.write().remove(volume_id).is_some();
        // Drop mmap handles BEFORE deleting shard files on Windows.
        let removed_t2 = self.content_indices.write().remove(volume_id).is_some();

        let snap = persistence::snapshot_path(&self.data_dir, volume_id);
        if snap.exists() {
            let _ = std::fs::remove_file(snap);
        }
        let content_dir = VolumeContentIndex::volume_dir(&self.data_dir, volume_id);
        if content_dir.exists() {
            let _ = std::fs::remove_dir_all(content_dir);
        }
        let cache_dir = magni_extract::TextCache::volume_dir(&self.data_dir, volume_id);
        if cache_dir.exists() {
            let _ = std::fs::remove_dir_all(cache_dir);
        }
        self.links.write().remove(volume_id);
        self.semantic_forget_volume(volume_id);
        let links_file = links::links_path(&self.data_dir, volume_id);
        if links_file.exists() {
            let _ = std::fs::remove_file(links_file);
        }

        Ok(removed_t1 || removed_t2)
    }

    /// Flush all pending L0 content shards and persist manifests (called on daemon shutdown).
    pub fn flush_all(&self) -> Result<()> {
        {
            let mut cguard = self.content_indices.write();
            for cidx in cguard.values_mut() {
                cidx.flush_l0()?;
                cidx.save_manifest()?;
            }
        }
        self.save_semantic(true)?;
        self.save_dirty_links(None)
    }

    /// Compact all Tier 2 content indices (merges shards & purges tombstones).
    pub fn compact_all(&self) -> Result<usize> {
        let mut cguard = self.content_indices.write();
        let mut compacted = 0usize;
        for cidx in cguard.values_mut() {
            cidx.compact()?;
            compacted += 1;
        }
        Ok(compacted)
    }

    /// Insert or delta-reconcile a scanned volume into Tier 1 and persist its snapshot.
    pub fn upsert_volume_scan(
        &self,
        mut info: VolumeInfo,
        records: Vec<FileRecord>,
        persist: bool,
    ) -> Result<DeltaStats> {
        info.online = true;
        info.last_indexed_ms = Utc::now().timestamp_millis();

        let (stats, snap_needed) = {
            let mut guard = self.partitions.write();
            if let Some(existing) = guard.get_mut(&info.id) {
                existing.info.online = true;
                existing.info.mount_point = info.mount_point.clone();
                if let Some(mp) = &info.mount_point {
                    existing.info.last_mount_point = mp.clone();
                }
                if !info.label.is_empty() {
                    existing.info.label = info.label.clone();
                }
                let delta = existing.reconcile_scan(records);
                let changed = delta.added > 0 || delta.updated > 0 || delta.removed > 0;
                (delta, persist && changed)
            } else {
                let added = records.len() as u64;
                let part = VolumePartition::from_records(info.clone(), records);
                guard.insert(info.id.clone(), part);
                (
                    DeltaStats {
                        added,
                        ..Default::default()
                    },
                    persist,
                )
            }
        };

        if snap_needed {
            self.persist_volume(&info.id)?;
        }
        if stats.added > 0 || stats.updated > 0 || stats.removed > 0 {
            self.reconcile_annotations(&info.id);
        }
        if self.semantic_active() {
            self.semantic_refresh_roots();
            self.semantic_reconcile(&info.id);
        }

        Ok(stats)
    }

    /// Run Tier 2 parallel content trigram indexing for a scanned volume (skips unchanged files).
    pub fn index_volume_content(
        &self,
        volume_id: &VolumeId,
        root: &Path,
        records: &[FileRecord],
    ) -> Result<ContentBatchStats> {
        self.index_volume_content_with_progress(volume_id, root, records, |_, _| {})
    }

    pub fn index_volume_content_with_progress<F>(
        &self,
        volume_id: &VolumeId,
        root: &Path,
        records: &[FileRecord],
        on_progress: F,
    ) -> Result<ContentBatchStats>
    where
        F: FnMut(u64, u64),
    {
        // Phase A (brief lock): ensure VolumeContentIndex exists & snapshot known (indexed + skipped) files.
        let known = {
            let mut cguard = self.content_indices.write();
            let cidx = match cguard.get_mut(volume_id) {
                Some(existing) => existing,
                None => {
                    let created =
                        VolumeContentIndex::open_or_create(&self.data_dir, volume_id.clone())?;
                    cguard.insert(volume_id.clone(), created);
                    cguard.get_mut(volume_id).unwrap()
                }
            };
            cidx.snapshot_known_state()
        };

        // Phase B (LOCK-FREE): heavy parallel disk I/O + PDF/Office parsing + trigram extraction.
        // Live searches stay <5 ms and NEVER wait on indexing!
        let prepared = VolumeContentIndex::prepare_batch_lockfree(
            root,
            records,
            &known,
            self.max_content_file_bytes,
            on_progress,
        );

        // Phase C (brief write lock): commit new shard, tombstones, skipped_docs, and manifest.
        let mut cguard = self.content_indices.write();
        if let Some(cidx) = cguard.get_mut(volume_id) {
            cidx.commit_prepared_batch(prepared)
        } else {
            Ok(ContentBatchStats::default())
        }
    }

    pub fn persist_volume(&self, volume_id: &VolumeId) -> Result<()> {
        {
            let guard = self.partitions.read();
            if let Some(part) = guard.get(volume_id) {
                persistence::save_partition(&self.data_dir, part)?;
            }
        }
        self.save_dirty_links(Some(volume_id))
    }

    pub fn upsert_file(&self, volume_id: &VolumeId, record: FileRecord) {
        let mount_root = {
            let mut guard = self.partitions.write();
            if let Some(part) = guard.get_mut(volume_id) {
                part.upsert(record.clone());
                part.info.mount_point.clone()
            } else {
                None
            }
        };

        // Also update Tier 2 hot L0 shard if this volume has content indexing active.
        if let Some(root) = mount_root {
            let mut cguard = self.content_indices.write();
            if let Some(cidx) = cguard.get_mut(volume_id) {
                if let Err(err) =
                    cidx.upsert_live_file(&root, &record, self.max_content_file_bytes)
                {
                    tracing::warn!(volume = %volume_id, path = %record.rel_path, error = %err, "live content upsert failed");
                }
            }
            drop(cguard);
            self.links_upsert(volume_id, &record, &root);
            self.annot_seen(volume_id, &record, &root);
            self.semantic_upsert(volume_id, &record);
        }
    }

    pub fn remove_file(&self, volume_id: &VolumeId, rel_path: &str) {
        {
            let mut guard = self.partitions.write();
            if let Some(part) = guard.get_mut(volume_id) {
                part.remove_by_rel_path(rel_path);
            }
        }
        {
            let mut cguard = self.content_indices.write();
            if let Some(cidx) = cguard.get_mut(volume_id) {
                cidx.remove_file(rel_path);
            }
        }
        self.links_remove(volume_id, rel_path);
        self.annot_gone(volume_id, rel_path, false);
        self.semantic_remove(volume_id, rel_path, false);
    }

    /// Remove an entire directory subtree (dir + all indexed descendants) from both Tier 1 and Tier 2.
    pub fn remove_dir_prefix(&self, volume_id: &VolumeId, rel_dir_prefix: &str) -> usize {
        let removed_paths = {
            let mut guard = self.partitions.write();
            if let Some(part) = guard.get_mut(volume_id) {
                part.remove_by_rel_prefix(rel_dir_prefix)
            } else {
                Vec::new()
            }
        };
        if !removed_paths.is_empty() {
            let mut cguard = self.content_indices.write();
            if let Some(cidx) = cguard.get_mut(volume_id) {
                for p in &removed_paths {
                    cidx.remove_file(p);
                }
            }
        }
        self.links_remove(volume_id, rel_dir_prefix);
        self.annot_gone(volume_id, rel_dir_prefix, true);
        self.semantic_remove(volume_id, rel_dir_prefix, true);
        removed_paths.len()
    }

    /// Update a volume's `last_indexed_ms` timestamp after a zero-change incremental USN delta check.
    pub fn touch_volume_indexed_time(&self, volume_id: &VolumeId) {
        let mut guard = self.partitions.write();
        if let Some(part) = guard.get_mut(volume_id) {
            part.info.last_indexed_ms = Utc::now().timestamp_millis();
        }
    }

    /// Check whether a volume partition is already loaded in memory.
    pub fn has_volume(&self, volume_id: &VolumeId) -> bool {
        self.partitions.read().contains_key(volume_id)
    }

    /// Return alive file count for a specific volume.
    pub fn volume_file_count(&self, volume_id: &VolumeId) -> u64 {
        self.partitions
            .read()
            .get(volume_id)
            .map(|p| p.alive_count())
            .unwrap_or(0)
    }

    pub fn list_volumes(&self) -> Vec<VolumeInfo> {
        let guard = self.partitions.read();
        let mut vols: Vec<VolumeInfo> = guard.values().map(|p| p.info.clone()).collect();
        vols.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| a.last_mount_point.cmp(&b.last_mount_point))
        });
        vols
    }

    pub fn status(&self) -> IndexStatus {
        let guard = self.partitions.read();
        let mut total_files = 0u64;
        let mut online_volumes = 0usize;
        let mut offline_volumes = 0usize;
        for part in guard.values() {
            total_files += part.alive_count();
            if part.info.online {
                online_volumes += 1;
            } else {
                offline_volumes += 1;
            }
        }
        drop(guard);

        let cguard = self.content_indices.read();
        let mut content_docs = 0u64;
        let mut content_shards = 0usize;
        let mut content_l0_docs = 0usize;
        let mut content_disk_bytes = 0u64;
        let mut cached_text_docs = 0usize;
        let mut cached_text_bytes = 0u64;
        for cidx in cguard.values() {
            let st = cidx.stats();
            content_docs += st.indexed_docs;
            content_shards += st.shard_count;
            content_l0_docs += st.l0_docs;
            content_disk_bytes += st.disk_bytes;
            cached_text_docs += st.cached_text_docs;
            cached_text_bytes += st.cached_text_bytes;
        }

        let (link_collections, link_notes) = {
            let lguard = self.links.read();
            lguard.values().fold((0usize, 0u64), |(c, n), li| {
                (c + li.collection_count(), n + li.note_count() as u64)
            })
        };

        IndexStatus {
            link_collections,
            link_notes,
            total_files,
            total_volumes: online_volumes + offline_volumes,
            online_volumes,
            offline_volumes,
            content_docs,
            content_shards,
            content_l0_docs,
            content_disk_bytes,
            cached_text_docs,
            cached_text_bytes,
            data_dir: self.data_dir.clone(),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub(crate) fn max_content_file_bytes(&self) -> u64 {
        self.max_content_file_bytes
    }

    /// Execute a multi-volume parallel search across Tier 1 (Filename) or Tier 2 (Content / Regex).
    pub fn search(&self, query: &Query) -> SearchResponse {
        match query.mode {
            QueryMode::Filename => self.search_filename(query),
            QueryMode::Content | QueryMode::Regex => self.search_content(query),
            QueryMode::Hybrid => self.search_hybrid(query),
        }
    }

    fn search_filename(&self, query: &Query) -> SearchResponse {
        let start = Instant::now();
        let guard = self.partitions.read();

        let eligible: Vec<&VolumePartition> = guard
            .values()
            .filter(|part| volume_matches_query(&part.info, query))
            .collect();

        let offline_volumes_searched = eligible.iter().filter(|p| !p.info.online).count();

        let per_volume: Vec<(Vec<SearchHit>, usize)> = eligible
            .par_iter()
            .map(|part| part.search(query))
            .collect();

        let mut all_hits = Vec::new();
        let mut total_candidates = 0usize;
        for (hits, checked) in per_volume {
            total_candidates += checked;
            all_hits.extend(hits);
        }

        sort_hits(&mut all_hits, query.sort_order, false);
        all_hits.truncate(query.limit);

        SearchResponse {
            query: query.raw.clone(),
            hits: all_hits,
            total_candidates,
            elapsed_us: start.elapsed().as_micros() as u64,
            offline_volumes_searched,
        }
    }

    pub(crate) fn search_content(&self, query: &Query) -> SearchResponse {
        let start = Instant::now();
        let Ok(matcher) = CompiledMatcher::compile(query) else {
            return SearchResponse {
                query: query.raw.clone(),
                hits: Vec::new(),
                total_candidates: 0,
                elapsed_us: start.elapsed().as_micros() as u64,
                offline_volumes_searched: 0,
            };
        };
        let plan = TrigramPlan::from_query(query);

        let pguard = self.partitions.read();
        let cguard = self.content_indices.read();

        let eligible: Vec<(&VolumeInfo, &VolumeContentIndex)> = pguard
            .iter()
            .filter(|(_, part)| volume_matches_query(&part.info, query))
            .filter_map(|(vid, part)| cguard.get(vid).map(|cidx| (&part.info, cidx)))
            .collect();

        let offline_volumes_searched = eligible.iter().filter(|(info, _)| !info.online).count();
        let max_bytes = self.max_content_file_bytes;

        let per_volume: Vec<(Vec<SearchHit>, usize)> = eligible
            .par_iter()
            .map(|(info, cidx)| cidx.search(info, query, &plan, &matcher, max_bytes))
            .collect();

        let mut all_hits = Vec::new();
        let mut total_candidates = 0usize;
        for (hits, checked) in per_volume {
            total_candidates += checked;
            all_hits.extend(hits);
        }

        sort_hits(&mut all_hits, query.sort_order, true);
        all_hits.truncate(query.limit);

        SearchResponse {
            query: query.raw.clone(),
            hits: all_hits,
            total_candidates,
            elapsed_us: start.elapsed().as_micros() as u64,
            offline_volumes_searched,
        }
    }
}

// -------------------------------------------------------------------------------------------------
// K1 link graph
// -------------------------------------------------------------------------------------------------

impl IndexManager {
    /// Re-detect collections and (re)parse new or changed notes of a volume. Call after a scan.
    /// Unchanged notes (same size + mtime) are not re-read, so this is cheap on rescans.
    pub fn index_volume_links(&self, volume_id: &VolumeId) -> Result<LinkBatchStats> {
        let start = Instant::now();
        let (records, root) = {
            let guard = self.partitions.read();
            let Some(part) = guard.get(volume_id) else {
                return Ok(LinkBatchStats::default());
            };
            (part.export_records(), part.info.mount_point.clone())
        };

        let todo = {
            let mut lguard = self.links.write();
            let idx = match lguard.remove(volume_id) {
                Some(existing) => existing,
                None => self.load_or_new_links(volume_id),
            };
            let mut idx = idx;
            let todo = idx.rebuild(&records);
            if idx.has_collections() {
                lguard.insert(volume_id.clone(), idx);
            } else {
                let stale = links::links_path(&self.data_dir, volume_id);
                if stale.exists() {
                    let _ = std::fs::remove_file(stale);
                }
                return Ok(LinkBatchStats {
                    elapsed_ms: start.elapsed().as_millis() as u64,
                    ..Default::default()
                });
            }
            todo
        };

        // Lock-free parallel read + parse (offline volumes keep their last parsed state).
        let parsed: Vec<(FileRecord, ParsedNote)> = match &root {
            Some(root) => todo
                .par_iter()
                .filter_map(|rec| {
                    links::read_and_parse(&root.join(&rec.rel_path)).map(|p| (rec.clone(), p))
                })
                .collect(),
            None => Vec::new(),
        };
        let parsed_count = parsed.len();

        let mut lguard = self.links.write();
        let Some(idx) = lguard.get_mut(volume_id) else {
            return Ok(LinkBatchStats::default());
        };
        for (rec, note) in parsed {
            idx.apply_parsed(&rec, note);
        }
        Ok(LinkBatchStats {
            collections: idx.collection_count(),
            notes: idx.note_count(),
            parsed: parsed_count,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    /// Re-run link indexing for every online volume that has (or may have) collections.
    pub fn index_all_links(&self) {
        let vids: Vec<VolumeId> = self
            .partitions
            .read()
            .values()
            .filter(|p| p.info.online)
            .map(|p| p.info.id.clone())
            .collect();
        for vid in vids {
            if let Err(err) = self.index_volume_links(&vid) {
                tracing::warn!(volume = %vid, error = %err, "link indexing failed");
            }
        }
    }

    /// Designate (or un-designate) a folder as a manual note collection.
    pub fn set_collection(&self, path: &Path, enabled: bool) -> Result<LinkBatchStats> {
        let (info, rel) = self
            .locate(path)
            .ok_or_else(|| anyhow!("{} is not inside an indexed folder or drive", path.display()))?;
        let changed = {
            let mut lguard = self.links.write();
            let idx = match lguard.remove(&info.id) {
                Some(existing) => existing,
                None => self.load_or_new_links(&info.id),
            };
            let mut idx = idx;
            let changed = idx.set_manual_root(&rel, enabled);
            lguard.insert(info.id.clone(), idx);
            changed
        };
        let stats = self.index_volume_links(&info.id)?;
        if changed {
            self.save_dirty_links(Some(&info.id))?;
        }
        Ok(stats)
    }

    pub fn collections(&self) -> Vec<CollectionInfo> {
        let pguard = self.partitions.read();
        let lguard = self.links.read();
        let mut out: Vec<CollectionInfo> = lguard
            .iter()
            .filter_map(|(vid, li)| pguard.get(vid).map(|p| li.collections_info(&p.info)))
            .flatten()
            .collect();
        out.sort_by(|a, b| a.root_full_path.cmp(&b.root_full_path));
        out
    }

    pub fn backlinks(&self, path: &Path) -> Result<BacklinksResponse> {
        let start = Instant::now();
        let (info, rel) = self.locate_required(path)?;
        let lguard = self.links.read();
        let li = lguard.get(&info.id).ok_or_else(|| not_in_collection(path))?;
        let root = li.collection_root_of(&rel).ok_or_else(|| not_in_collection(path))?;
        let backlinks = li.backlinks(&info, &rel).unwrap_or_default();
        Ok(BacklinksResponse {
            full_path: info.resolve_path(&li.canonical(&rel).unwrap_or(rel)),
            collection_root: info.resolve_path(&root),
            backlinks,
            elapsed_us: start.elapsed().as_micros() as u64,
        })
    }

    pub fn outlinks(&self, path: &Path) -> Result<OutlinksResponse> {
        let start = Instant::now();
        let (info, rel) = self.locate_required(path)?;
        let lguard = self.links.read();
        let li = lguard.get(&info.id).ok_or_else(|| not_in_collection(path))?;
        let root = li.collection_root_of(&rel).ok_or_else(|| not_in_collection(path))?;
        let links = li.outlinks(&info, &rel).unwrap_or_default();
        Ok(OutlinksResponse {
            full_path: info.resolve_path(&li.canonical(&rel).unwrap_or(rel)),
            collection_root: info.resolve_path(&root),
            links,
            elapsed_us: start.elapsed().as_micros() as u64,
        })
    }

    /// Resolve a wiki-style target (`Name#heading|alias`) as if written inside `from`.
    pub fn resolve_link(&self, from: &Path, target: &str) -> Result<LinkTarget> {
        let (info, rel) = self.locate_required(from)?;
        let lguard = self.links.read();
        let li = lguard.get(&info.id).ok_or_else(|| not_in_collection(from))?;
        li.resolve_raw(&info, &rel, target)
            .ok_or_else(|| not_in_collection(from))
    }

    /// `[[` completion candidates for a note being edited at `from`.
    pub fn complete_link(&self, from: &Path, prefix: &str, limit: usize) -> Result<Vec<LinkCompletion>> {
        let (info, rel) = self.locate_required(from)?;
        let lguard = self.links.read();
        let li = lguard.get(&info.id).ok_or_else(|| not_in_collection(from))?;
        li.complete(&info, &rel, prefix, limit)
            .ok_or_else(|| not_in_collection(from))
    }

    fn restore_links(&self, vol_ids: &[VolumeId]) {
        let pguard = self.partitions.read();
        let mut lguard = self.links.write();
        for vid in vol_ids {
            let Some(part) = pguard.get(vid) else { continue };
            let mut idx = self.load_or_new_links(vid);
            // Volumes load offline: rebuild maps from persisted notes, parse later on rescan.
            let _ = idx.rebuild(&part.export_records());
            if idx.has_collections() {
                lguard.insert(vid.clone(), idx);
            }
        }
    }

    fn load_or_new_links(&self, volume_id: &VolumeId) -> VolumeLinkIndex {
        match links::load_links(&self.data_dir, volume_id) {
            Ok(Some(idx)) => idx,
            Ok(None) => VolumeLinkIndex::new(volume_id.clone()),
            Err(err) => {
                tracing::warn!(volume = %volume_id, error = %err, "discarding unreadable link snapshot");
                VolumeLinkIndex::new(volume_id.clone())
            }
        }
    }

    /// Persist link graphs that changed since the last save (`None` = all volumes).
    pub fn save_dirty_links(&self, only: Option<&VolumeId>) -> Result<()> {
        let mut lguard = self.links.write();
        for (vid, li) in lguard.iter_mut() {
            if only.is_some_and(|o| o != vid) || !li.is_dirty() {
                continue;
            }
            links::save_links(&self.data_dir, li)?;
            li.mark_clean();
        }
        Ok(())
    }

    fn links_upsert(&self, volume_id: &VolumeId, record: &FileRecord, root: &Path) {
        if VolumeLinkIndex::is_marker_path(&record.rel_path) {
            if let Err(err) = self.index_volume_links(volume_id) {
                tracing::warn!(volume = %volume_id, error = %err, "link re-indexing failed");
            }
            return;
        }
        let needs_parse = match self.links.write().get_mut(volume_id) {
            Some(li) => li.upsert_file(record),
            None => return,
        };
        if !needs_parse {
            return;
        }
        let Some(parsed) = links::read_and_parse(&root.join(&record.rel_path)) else {
            return;
        };
        if let Some(li) = self.links.write().get_mut(volume_id) {
            li.apply_parsed(record, parsed);
        }
    }

    fn links_remove(&self, volume_id: &VolumeId, rel_path: &str) {
        let needs_rebuild = {
            let mut lguard = self.links.write();
            let Some(li) = lguard.get_mut(volume_id) else {
                return;
            };
            let affects_root = li.removes_root(rel_path);
            li.remove_path(rel_path);
            affects_root || VolumeLinkIndex::is_marker_path(rel_path)
        };
        if needs_rebuild {
            if let Err(err) = self.index_volume_links(volume_id) {
                tracing::warn!(volume = %volume_id, error = %err, "link re-indexing failed");
            }
        }
    }

    fn locate_required(&self, path: &Path) -> Result<(VolumeInfo, String)> {
        self.locate(path)
            .ok_or_else(|| anyhow!("{} is not inside an indexed folder or drive", path.display()))
    }

    /// Map an absolute path to (volume, forward-slash rel path). The deepest matching volume
    /// root wins (a folder root inside an indexed drive); online volumes win ties.
    pub fn locate(&self, path: &Path) -> Option<(VolumeInfo, String)> {
        let p = path.to_string_lossy().replace('\\', "/");
        let p = p.trim_end_matches('/');
        let guard = self.partitions.read();
        let mut best: Option<(usize, bool, &VolumeInfo, String)> = None;
        for part in guard.values() {
            let base_path = part
                .info
                .mount_point
                .as_ref()
                .unwrap_or(&part.info.last_mount_point);
            let base = base_path.to_string_lossy().replace('\\', "/");
            let base = base.trim_end_matches('/');
            if base.is_empty() || p.len() < base.len() || !p.is_char_boundary(base.len()) {
                continue;
            }
            if !p[..base.len()].eq_ignore_ascii_case(base) {
                continue;
            }
            let rel = if p.len() == base.len() {
                String::new()
            } else if p.as_bytes()[base.len()] == b'/' {
                p[base.len() + 1..].to_string()
            } else {
                continue;
            };
            let better = match &best {
                None => true,
                Some((len, online, _, _)) => {
                    base.len() > *len || (base.len() == *len && part.info.online && !*online)
                }
            };
            if better {
                best = Some((base.len(), part.info.online, &part.info, rel));
            }
        }
        best.map(|(_, _, info, rel)| (info.clone(), rel))
    }
}

fn not_in_collection(path: &Path) -> anyhow::Error {
    anyhow!(
        "{} is not inside a note collection (a folder with .obsidian/ or logseq/, or one added with `magni collections add`)",
        path.display()
    )
}

pub(crate) fn sort_hits(hits: &mut [SearchHit], order: SortOrder, prefer_match_count: bool) {
    match order {
        SortOrder::Relevance => hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    if prefer_match_count {
                        b.match_count.cmp(&a.match_count)
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .then_with(|| b.mtime_ms.cmp(&a.mtime_ms))
        }),
        SortOrder::Newest => hits.sort_by(|a, b| {
            b.mtime_ms
                .cmp(&a.mtime_ms)
                .then_with(|| a.file_name.to_ascii_lowercase().cmp(&b.file_name.to_ascii_lowercase()))
        }),
        SortOrder::Oldest => hits.sort_by(|a, b| {
            a.mtime_ms
                .cmp(&b.mtime_ms)
                .then_with(|| a.file_name.to_ascii_lowercase().cmp(&b.file_name.to_ascii_lowercase()))
        }),
        SortOrder::Largest => hits.sort_by(|a, b| {
            b.size
                .cmp(&a.size)
                .then_with(|| b.mtime_ms.cmp(&a.mtime_ms))
        }),
        SortOrder::Smallest => hits.sort_by(|a, b| {
            a.size
                .cmp(&b.size)
                .then_with(|| b.mtime_ms.cmp(&a.mtime_ms))
        }),
        SortOrder::NameAsc => hits.sort_by(|a, b| {
            a.file_name
                .to_ascii_lowercase()
                .cmp(&b.file_name.to_ascii_lowercase())
                .then_with(|| a.full_path.cmp(&b.full_path))
        }),
    }
}

/// How `query.allowed_roots` restricts a single indexed volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VolumeRootScope {
    /// Every file in this volume is allowed (no `allowed_roots`, or the entire volume is under an allowed root).
    All,
    /// No file in this volume can match `allowed_roots` (skip the entire volume).
    None,
    /// Only files whose forward-slash `rel_path` falls under one of these normalized relative prefixes.
    RelPrefixes(Vec<String>),
}

impl VolumeRootScope {
    pub(crate) fn allows_rel(&self, rel_path: &str) -> bool {
        match self {
            Self::All => true,
            Self::None => false,
            Self::RelPrefixes(prefixes) => {
                let norm = if cfg!(windows) {
                    rel_path.replace('\\', "/").to_lowercase()
                } else {
                    rel_path.replace('\\', "/")
                };
                prefixes
                    .iter()
                    .any(|p| magni_core::mcp_path_is_under(&norm, p))
            }
        }
    }
}

pub(crate) fn volume_root_scope(info: &VolumeInfo, query: &Query) -> VolumeRootScope {
    if query.allowed_roots.is_empty() {
        return VolumeRootScope::All;
    }
    let mp = info.mount_point.as_deref().unwrap_or(&info.last_mount_point);
    let vol_key = magni_core::normalize_mcp_key(mp);
    if vol_key.is_empty() {
        return VolumeRootScope::None;
    }
    let mut rel_prefixes = Vec::new();
    for raw in &query.allowed_roots {
        let root_key = if raw.contains('\\') || raw.ends_with('/') {
            magni_core::normalize_mcp_key(Path::new(raw))
        } else if cfg!(windows) {
            raw.to_lowercase()
        } else {
            raw.clone()
        };
        if root_key.is_empty() {
            continue;
        }
        // Entire volume is inside (or equal to) this allowed root.
        if magni_core::mcp_path_is_under(&vol_key, &root_key) {
            return VolumeRootScope::All;
        }
        // Allowed root is a subfolder inside this volume.
        if magni_core::mcp_path_is_under(&root_key, &vol_key) {
            let suffix = root_key[vol_key.len()..].trim_start_matches('/');
            if suffix.is_empty() {
                return VolumeRootScope::All;
            }
            rel_prefixes.push(suffix.to_string());
        }
    }
    if rel_prefixes.is_empty() {
        VolumeRootScope::None
    } else {
        VolumeRootScope::RelPrefixes(rel_prefixes)
    }
}

pub(crate) fn volume_matches_query(info: &VolumeInfo, query: &Query) -> bool {
    let online_ok = match query.online_filter {
        OnlineFilter::All => true,
        OnlineFilter::OnlineOnly => info.online,
        OnlineFilter::OfflineOnly => !info.online,
    };
    if !online_ok {
        return false;
    }
    if volume_root_scope(info, query) == VolumeRootScope::None {
        return false;
    }
    if query.volume_filters.is_empty() {
        return true;
    }
    let label = info.label.to_ascii_lowercase();
    let id = info.id.as_str().to_ascii_lowercase();
    let mp = info.last_mount_point.to_string_lossy().to_ascii_lowercase();
    query
        .volume_filters
        .iter()
        .any(|vf| label.contains(vf) || id.contains(vf) || mp.contains(vf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use magni_core::{DriveKind, FilesystemKind, ImportMode, LinkTarget};

    fn walk(root: &Path, dir: &Path, out: &mut Vec<FileRecord>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            let meta = e.metadata().unwrap();
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            out.push(FileRecord {
                rel_path: rel,
                size: meta.len(),
                mtime_ms: meta
                    .modified()
                    .unwrap()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64,
                is_dir: meta.is_dir(),
            });
            if meta.is_dir() {
                walk(root, &p, out);
            }
        }
    }

    fn folder_volume(root: &Path) -> VolumeInfo {
        VolumeInfo {
            id: VolumeId::from_root_path(root),
            label: String::new(),
            filesystem: FilesystemKind::Ntfs,
            drive_kind: DriveKind::Folder,
            serial_number: None,
            mount_point: Some(root.to_path_buf()),
            last_mount_point: root.to_path_buf(),
            online: true,
            indexed_files: 0,
            last_indexed_ms: 0,
        }
    }

    #[test]
    fn link_graph_end_to_end_live_updates_and_persistence() {
        let tmp = std::env::temp_dir().join(format!(
            "mymagni-links-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let root = tmp.join("data_root");
        let vault = root.join("Vault");
        std::fs::create_dir_all(vault.join(".obsidian")).unwrap();
        std::fs::create_dir_all(vault.join("Projects")).unwrap();
        std::fs::write(vault.join("Projects/Plan.md"), "---\naliases: [Roadmap]\n---\n# Plan\n").unwrap();
        std::fs::write(vault.join("Daily.md"), "Work on [[Plan]] and [[Roadmap#Q1]] #work\n").unwrap();
        std::fs::write(root.join("loose.md"), "[[Plan]]").unwrap(); // outside the vault

        let data = tmp.join("data");
        let mgr = IndexManager::new(data.clone());
        let vol = folder_volume(&root);
        let mut records = Vec::new();
        walk(&root, &root, &mut records);
        mgr.upsert_volume_scan(vol.clone(), records, true).unwrap();
        let stats = mgr.index_volume_links(&vol.id).unwrap();
        assert_eq!((stats.collections, stats.notes, stats.parsed), (1, 2, 2));

        let plan = vault.join("Projects").join("Plan.md");
        let bl = mgr.backlinks(&plan).unwrap();
        assert_eq!(bl.backlinks.len(), 2);
        assert!(bl.backlinks.iter().all(|b| b.source_rel_path == "Vault/Daily.md"));
        assert!(mgr.backlinks(&root.join("loose.md")).is_err());
        assert_eq!(mgr.collections().len(), 1);
        assert_eq!(mgr.tags(None).unwrap()[0].tag, "work");

        // Live edit: Daily now links to a brand-new note.
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(vault.join("Daily.md"), "Only [[Ideas]] now\n").unwrap();
        std::fs::write(vault.join("Ideas.md"), "").unwrap();
        let t0 = Instant::now();
        for name in ["Daily.md", "Ideas.md"] {
            let meta = std::fs::metadata(vault.join(name)).unwrap();
            mgr.upsert_file(
                &vol.id,
                FileRecord {
                    rel_path: format!("Vault/{name}"),
                    size: meta.len(),
                    mtime_ms: Utc::now().timestamp_millis(),
                    is_dir: false,
                },
            );
        }
        assert!(t0.elapsed() < std::time::Duration::from_millis(200));
        assert!(mgr.backlinks(&plan).unwrap().backlinks.is_empty());
        assert_eq!(mgr.backlinks(&vault.join("Ideas.md")).unwrap().backlinks.len(), 1);

        // Deleting the target makes the link unresolved again.
        mgr.remove_file(&vol.id, "Vault/Ideas.md");
        let out = mgr.outlinks(&vault.join("Daily.md")).unwrap();
        assert_eq!(out.links[0].target, LinkTarget::Unresolved);

        // Persist, reload offline: the graph is still queryable without touching the files.
        mgr.persist_volume(&vol.id).unwrap();
        mgr.flush_all().unwrap();
        let mgr2 = IndexManager::new(data.clone());
        mgr2.load_from_disk().unwrap();
        mgr2.sync_mounted_volumes(&[]);
        assert_eq!(mgr2.status().link_notes, 2);
        assert_eq!(mgr2.outlinks(&vault.join("Daily.md")).unwrap().links.len(), 1);

        // Manual collection on a folder without markers.
        let notes = root.join("Notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(notes.join("a.md"), "[[b]]").unwrap();
        std::fs::write(notes.join("b.md"), "").unwrap();
        let mut records = Vec::new();
        walk(&root, &root, &mut records);
        mgr.upsert_volume_scan(vol.clone(), records, true).unwrap();
        mgr.index_volume_links(&vol.id).unwrap();
        assert!(mgr.backlinks(&notes.join("b.md")).is_err());
        mgr.set_collection(&notes, true).unwrap();
        assert_eq!(mgr.backlinks(&notes.join("b.md")).unwrap().backlinks.len(), 1);
        assert_eq!(mgr.collections().len(), 2);
        mgr.set_collection(&notes, false).unwrap();
        assert_eq!(mgr.collections().len(), 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn annotations_follow_files_and_merge_with_note_tags() {
        let tmp = std::env::temp_dir().join(format!(
            "mymagni-annot-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let root = tmp.join("data_root");
        let vault = root.join("Vault");
        std::fs::create_dir_all(vault.join(".obsidian")).unwrap();
        std::fs::create_dir_all(root.join("Docs")).unwrap();
        std::fs::write(vault.join("Plan.md"), "---\ntags: [work]\n---\n# Plan\n").unwrap();
        std::fs::write(root.join("Docs/report.pdf"), "pdf body unique 42").unwrap();

        let data = tmp.join("data");
        let mgr = IndexManager::new(data.clone());
        let vol = folder_volume(&root);
        let mut records = Vec::new();
        walk(&root, &root, &mut records);
        mgr.upsert_volume_scan(vol.clone(), records, true).unwrap();
        mgr.index_volume_links(&vol.id).unwrap();

        // Reading never creates the database.
        let report = root.join("Docs").join("report.pdf");
        assert!(mgr.annotations(&report).unwrap().is_empty());
        assert!(!mgr.annotations_path().exists());

        // User tag on a note merges with its frontmatter tag (counted once per file).
        let plan = vault.join("Plan.md");
        let fa = mgr.add_tags(&plan, &["Work".into(), "review".into()]).unwrap();
        assert_eq!(fa.tags, vec!["review", "Work"]);
        assert_eq!(fa.file_tags, vec!["work"]);
        assert_eq!(fa.all_tags(), vec!["review", "Work"]);
        // Wrong path casing still finds the indexed (canonical) file.
        let upper = PathBuf::from(plan.to_string_lossy().to_uppercase());
        assert_eq!(mgr.annotations(&upper).unwrap().rel_path, "Vault/Plan.md");

        mgr.add_tags(&report, &["work".into(), "finance/2026".into()]).unwrap();
        mgr.set_note(&report, Some("check page 3")).unwrap();
        let tags = mgr.tags(None).unwrap();
        let count = |t: &str| tags.iter().find(|c| c.tag.eq_ignore_ascii_case(t)).map(|c| c.count);
        assert_eq!(count("work"), Some(2), "{tags:?}");
        assert_eq!(count("finance/2026"), Some(1));
        assert_eq!(mgr.notes_by_tag("finance", None).unwrap().len(), 1, "nested");
        assert_eq!(mgr.notes_by_tag("work", None).unwrap().len(), 2);
        // Scoped to the vault: only the note.
        assert_eq!(mgr.notes_by_tag("work", Some(&plan)).unwrap().len(), 1);
        // Scoped to a plain folder.
        assert_eq!(mgr.tags(Some(&root.join("Docs"))).unwrap().len(), 2);

        // Rename via watcher events: remove + upsert at a new path re-links by content hash.
        let moved = root.join("Docs").join("Q3 report.pdf");
        std::fs::rename(&report, &moved).unwrap();
        mgr.remove_file(&vol.id, "Docs/report.pdf");
        assert_eq!(mgr.missing_annotations().unwrap().len(), 1);
        let md = std::fs::metadata(&moved).unwrap();
        mgr.upsert_file(
            &vol.id,
            FileRecord { rel_path: "Docs/Q3 report.pdf".into(), size: md.len(), mtime_ms: 5, is_dir: false },
        );
        let fa = mgr.annotations(&moved).unwrap();
        assert_eq!(fa.note.unwrap().body, "check page 3");
        assert!(mgr.missing_annotations().unwrap().is_empty());

        // Move while the app was closed: a full rescan re-links.
        let moved2 = root.join("archive.pdf");
        std::fs::rename(&moved, &moved2).unwrap();
        let mut records = Vec::new();
        walk(&root, &root, &mut records);
        mgr.upsert_volume_scan(vol.clone(), records, true).unwrap();
        assert_eq!(mgr.annotations(&moved2).unwrap().tags.len(), 2);

        // Persisted: a fresh manager sees the same data; export/import round-trips.
        let mgr2 = IndexManager::new(data.clone());
        mgr2.load_from_disk().unwrap();
        mgr2.sync_mounted_volumes(&[]);
        assert_eq!(mgr2.annotations(&moved2).unwrap().tags.len(), 2);
        let json = mgr2.export_annotations().unwrap();
        mgr2.import_annotations("{\"format\":\"mymagni-annotations\",\"schema_version\":1,\"exported_ms\":0,\"files\":[],\"saved_searches\":[]}", ImportMode::Replace).unwrap();
        assert!(mgr2.annotations(&moved2).unwrap().is_empty());
        let st = mgr2.import_annotations(&json, ImportMode::Merge).unwrap();
        assert_eq!(st.files, 2);
        assert_eq!(mgr2.annotations(&moved2).unwrap().tags.len(), 2);

        mgr2.put_saved_search("pdfs", "ext:pdf", Some("filename".into()), None).unwrap();
        assert_eq!(mgr2.saved_searches().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn persists_offline_exfat_and_remaps_drive_letter() {
        let tmp = std::env::temp_dir().join(format!(
            "mymagni-test-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let mgr = IndexManager::new(tmp.clone());

        let vol = VolumeInfo {
            id: VolumeId::from_serial("exfat", 0x11223344),
            label: "TravelSSD".into(),
            filesystem: FilesystemKind::ExFat,
            drive_kind: DriveKind::Removable,
            serial_number: Some(0x11223344),
            mount_point: Some(PathBuf::from("E:\\")),
            last_mount_point: PathBuf::from("E:\\"),
            online: true,
            indexed_files: 0,
            last_indexed_ms: 0,
        };

        mgr.upsert_volume_scan(
            vol.clone(),
            vec![FileRecord {
                rel_path: "Photos/2026/kyoto_trip.jpg".into(),
                size: 4_200_000,
                mtime_ms: 1_750_000_000_000,
                is_dir: false,
            }],
            true,
        )
        .unwrap();

        // Reload in a fresh manager with NO mounted drives -> volume is offline yet searchable!
        let mgr2 = IndexManager::new(tmp.clone());
        assert_eq!(mgr2.load_from_disk().unwrap(), 1);
        mgr2.sync_mounted_volumes(&[]);

        let resp_all = mgr2.search(&Query::parse("kyoto"));
        assert_eq!(resp_all.hits.len(), 1);
        assert!(!resp_all.hits[0].online);
        assert_eq!(resp_all.offline_volumes_searched, 1);

        let resp_online_only = mgr2.search(&Query::parse("kyoto online:only"));
        assert!(resp_online_only.hits.is_empty());

        // Now simulate plugging the same exFAT drive back in as H:\ -> instant remap!
        let mut remounted = vol;
        remounted.mount_point = Some(PathBuf::from("H:\\"));
        remounted.last_mount_point = PathBuf::from("H:\\");
        mgr2.sync_mounted_volumes(&[remounted]);

        let resp_remount = mgr2.search(&Query::parse("kyoto online:only"));
        assert_eq!(resp_remount.hits.len(), 1);
        assert!(resp_remount.hits[0].online);
        assert!(resp_remount.hits[0].full_path.starts_with("H:"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn hash_embedder_mgr(mgr: &IndexManager) {
        use magni_embed::{Embedder, HashEmbedder};
        mgr.set_embedder_factory(
            "test-hash",
            64,
            std::sync::Arc::new(|| Ok(std::sync::Arc::new(HashEmbedder { dim: 64 }) as std::sync::Arc<dyn Embedder>)),
        );
    }

    #[test]
    fn semantic_roots_hybrid_related_live_updates_and_persistence() {
        use magni_core::{QueryMode, RelatedReason};
        let tmp = std::env::temp_dir().join(format!(
            "mymagni-sem-{}",
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let root = tmp.join("data_root");
        let vault = root.join("Vault");
        std::fs::create_dir_all(vault.join(".obsidian")).unwrap();
        std::fs::create_dir_all(root.join("Outside")).unwrap();
        std::fs::write(
            vault.join("Cats.md"),
            "# Cats\nThe cat sleeps on the sofa all afternoon.\n\n## Food\nCats eat fish and chicken.\n",
        )
        .unwrap();
        std::fs::write(vault.join("Dogs.md"), "# Dogs\nThe dog plays fetch in the park. See [[Cats]].\n").unwrap();
        std::fs::write(vault.join("Budget.md"), "# Budget\nQuarterly revenue and expenses review.\n").unwrap();
        std::fs::write(vault.join("tool.rs"), "fn cat_sleeps_sofa() {}\n").unwrap();
        std::fs::write(vault.join(".obsidian/workspace.md"), "cat sofa").unwrap();
        std::fs::write(root.join("Outside/sofa.txt"), "cat sleeps sofa afternoon").unwrap();

        let data = tmp.join("data");
        let mgr = IndexManager::new(data.clone());
        hash_embedder_mgr(&mgr);
        let vol = folder_volume(&root);
        let mut records = Vec::new();
        walk(&root, &root, &mut records);
        mgr.upsert_volume_scan(vol.clone(), records, true).unwrap();
        mgr.index_volume_links(&vol.id).unwrap();

        assert!(!mgr.semantic_active());
        assert!(mgr.set_semantic_root(&tmp.join("elsewhere"), true).is_err(), "must be indexed");
        let st = mgr.set_semantic_root(&vault, true).unwrap();
        assert_eq!(st.roots.len(), 1);
        assert_eq!(st.roots[0].pending, 3, "prose only: no code, no app folders, nothing outside");

        let step = mgr.semantic_step(10).unwrap();
        assert_eq!((step.files, step.remaining), (3, 0));
        assert!(step.passages >= 4, "{step:?}");

        let hits = mgr.semantic_search("cat sleeps sofa afternoon", 5, None).unwrap();
        assert_eq!(hits[0].1.rel_path, "Vault/Cats.md");
        assert_eq!((hits[0].1.line_start, hits[0].1.anchor.as_deref()), (1, Some("Cats")));
        let food = mgr.semantic_search("fish chicken", 5, None).unwrap();
        assert_eq!((food[0].1.line_start, food[0].1.anchor.as_deref()), (4, Some("Food")), "cites the section");

        // Hybrid: no content index here, so the semantic side supplies hits with excerpts.
        let q = Query {
            raw: "sofa afternoon".into(),
            mode: QueryMode::Hybrid,
            terms: vec!["sofa".into(), "afternoon".into()],
            limit: 10,
            ..Default::default()
        };
        let resp = mgr.search(&q);
        assert_eq!(resp.hits[0].file_name, "Cats.md");
        let sm = resp.hits[0].semantic.as_ref().unwrap();
        assert_eq!(sm.anchor.as_deref(), Some("Cats"));
        assert!(resp.hits[0].context_hunks[0].lines[0].text.contains("Cats"));
        // Filters apply to semantic hits too.
        let q_ext = Query { extensions: vec!["txt".into()], ..q.clone() };
        assert!(mgr.search(&q_ext).hits.is_empty());

        // Related: Dogs links to Cats (backlink) even though the topics differ.
        let rel = mgr.related(Some(&vault.join("Cats.md")), None, 10).unwrap();
        assert!(rel.semantic_available);
        assert!(rel.items.iter().all(|i| !i.rel_path.ends_with("Cats.md")), "never itself");
        let dogs = rel.items.iter().find(|i| i.rel_path.ends_with("Dogs.md")).unwrap();
        assert!(dogs.reasons.contains(&RelatedReason::LinkedFrom), "{:?}", dogs.reasons);
        assert!(dogs.reasons.contains(&RelatedReason::Similar));
        assert_eq!(rel.items[0].rel_path, "Vault/Dogs.md", "similar + linked ranks first");
        let rel_text = mgr.related(None, Some("fish and chicken"), 3).unwrap();
        assert_eq!(rel_text.items[0].rel_path, "Vault/Cats.md");
        assert!(rel_text.items[0].snippet.as_deref().unwrap().contains("fish"));
        // A note outside the roots is embedded on demand.
        let out = mgr.related(Some(&root.join("Outside/sofa.txt")), None, 3).unwrap();
        assert_eq!(out.items[0].rel_path, "Vault/Cats.md");

        // Live edit: re-embedded; delete: gone.
        std::fs::write(vault.join("Budget.md"), "# Budget\nThe cat budget: sofa and fish.\n").unwrap();
        let md = std::fs::metadata(vault.join("Budget.md")).unwrap();
        mgr.upsert_file(&vol.id, FileRecord { rel_path: "Vault/Budget.md".into(), size: md.len(), mtime_ms: 99, is_dir: false });
        assert_eq!(mgr.semantic_pending(), 1);
        mgr.semantic_step(10).unwrap();
        mgr.remove_file(&vol.id, "Vault/Dogs.md");
        let hits = mgr.semantic_search("dog plays fetch park", 5, None).unwrap();
        assert!(hits.iter().all(|h| h.1.rel_path != "Vault/Dogs.md"));

        // Persistence: a fresh manager finds everything current (nothing re-embedded).
        mgr.persist_volume(&vol.id).unwrap();
        mgr.flush_all().unwrap();
        drop(mgr);
        let mgr = IndexManager::new(data.clone());
        hash_embedder_mgr(&mgr);
        mgr.load_from_disk().unwrap();
        mgr.semantic_reconcile_all();
        assert_eq!(mgr.semantic_pending(), 0);
        let st = mgr.semantic_status();
        assert_eq!(st.roots[0].files, 2);
        assert!(st.vector_bytes > 0);
        let hits = mgr.semantic_search("budget sofa fish", 5, None).unwrap();
        assert_eq!(hits[0].1.rel_path, "Vault/Budget.md");

        // Disable: vectors for the folder are dropped.
        let st = mgr.set_semantic_root(&vault, false).unwrap();
        assert!(st.roots.is_empty() && st.total_chunks == 0, "{st:?}");
        assert!(!mgr.semantic_active());
        let resp = mgr.search(&q);
        assert!(resp.hits.iter().all(|h| h.semantic.is_none()), "hybrid falls back to lexical");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_chunk_resolves_headings_page_anchors_and_bounds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("docs");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&root).unwrap();

        let md = root.join("guide.md");
        std::fs::write(
            &md,
            "# Intro\nLine two\n```md\n# FakeHeadingInFence\n```\n## Real Section\nBody line A\nBody line B\n",
        )
        .unwrap();
        let txt = root.join("pages.txt");
        std::fs::write(&txt, "[Page 1]\nFirst page\n[Page 2]\nSecond page\nMore on page two\n")
            .unwrap();

        let mgr = IndexManager::new(data);
        let vol = folder_volume(&root);
        let mut records = Vec::new();
        walk(&root, &root, &mut records);
        mgr.upsert_volume_scan(vol, records, true).unwrap();

        // Jump to real Markdown heading; fenced `# FakeHeadingInFence` is ignored.
        let c = mgr.read_chunk(&md, None, 2, Some("Real Section")).unwrap();
        assert_eq!((c.line_start, c.line_end, c.has_more), (6, 7, true));
        assert_eq!(c.anchor.as_deref(), Some("Real Section"));
        assert!(c.text.contains("Body line A"));
        let err = mgr
            .read_chunk(&md, None, 5, Some("FakeHeadingInFence"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("available anchors"), "{err}");

        // Rich-doc style `[Page N]` anchor jump and line range bounds.
        let p2 = mgr.read_chunk(&txt, None, 10, Some("Page 2")).unwrap();
        assert_eq!((p2.line_start, p2.line_end, p2.has_more), (3, 5, false));
        assert_eq!(p2.anchor.as_deref(), Some("Page 2"));
        assert!(p2.text.contains("Second page"));

        // Reading mid-section reports the nearest preceding anchor.
        let mid = mgr.read_chunk(&txt, Some(5), 5, None).unwrap();
        assert_eq!(mid.anchor.as_deref(), Some("Page 2"));
        assert!(mgr.read_chunk(&txt, Some(99), 5, None).is_err());
    }

    #[test]
    fn allowed_roots_prunes_candidates_before_disk_verification() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ws");
        let exposed = root.join("public");
        let hidden = root.join("private");
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&exposed).unwrap();
        std::fs::create_dir_all(&hidden).unwrap();

        std::fs::write(exposed.join("pub.md"), "unique_engine_token in public file\n").unwrap();
        std::fs::write(hidden.join("priv.md"), "unique_engine_token in private file\n").unwrap();

        let mgr = IndexManager::new(data);
        let vol = folder_volume(&root);
        let mut records = Vec::new();
        walk(&root, &root, &mut records);
        mgr.upsert_volume_scan(vol.clone(), records.clone(), true).unwrap();
        mgr.index_volume_content(&vol.id, &root, &records).unwrap();

        let mut q = Query::parse_with_mode("unique_engine_token", QueryMode::Hybrid);
        q.allowed_roots = vec![magni_core::normalize_mcp_key(&exposed)];
        let resp = mgr.search(&q);
        assert_eq!(resp.hits.len(), 1);
        assert_eq!(resp.total_candidates, 1, "private file must be excluded before disk verification");
        assert!(resp.hits[0].full_path.ends_with("pub.md"));

        // Filename mode also enforces allowed_roots.
        let mut qf = Query::parse_with_mode("md", QueryMode::Filename);
        qf.allowed_roots = vec![magni_core::normalize_mcp_key(&exposed)];
        let rf = mgr.search(&qf);
        assert_eq!(rf.hits.len(), 1);
        assert!(rf.hits[0].full_path.ends_with("pub.md"));
    }
}
