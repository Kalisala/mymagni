use crate::content::{
    CompiledMatcher, ContentBatchStats, TrigramPlan, VolumeContentIndex,
};
use crate::partition::{DeltaStats, VolumePartition};
use crate::persistence;
use anyhow::Result;
use chrono::Utc;
use magni_core::{
    DriveKind, FileRecord, OnlineFilter, Query, QueryMode, SearchHit, SearchResponse, SortOrder,
    VolumeId, VolumeInfo,
};
use parking_lot::RwLock;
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
}

/// Thread-safe coordinator over Tier 1 (per-volume RAM filename partitions)
/// and Tier 2 (per-volume mmap'd trigram content shards + hot L0 delta shard).
pub struct IndexManager {
    data_dir: PathBuf,
    max_content_file_bytes: u64,
    partitions: RwLock<HashMap<VolumeId, VolumePartition>>,
    content_indices: RwLock<HashMap<VolumeId, VolumeContentIndex>>,
}

impl IndexManager {
    pub fn new(data_dir: PathBuf) -> Self {
        Self::with_max_content_bytes(data_dir, 8 * 1024 * 1024)
    }

    pub fn with_max_content_bytes(data_dir: PathBuf, max_content_file_bytes: u64) -> Self {
        Self {
            data_dir,
            max_content_file_bytes,
            partitions: RwLock::new(HashMap::new()),
            content_indices: RwLock::new(HashMap::new()),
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

        Ok(removed_t1 || removed_t2)
    }

    /// Flush all pending L0 content shards and persist manifests (called on daemon shutdown).
    pub fn flush_all(&self) -> Result<()> {
        let mut cguard = self.content_indices.write();
        for cidx in cguard.values_mut() {
            cidx.flush_l0()?;
            cidx.save_manifest()?;
        }
        Ok(())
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
        let guard = self.partitions.read();
        if let Some(part) = guard.get(volume_id) {
            persistence::save_partition(&self.data_dir, part)?;
        }
        Ok(())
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
        }
    }

    pub fn remove_file(&self, volume_id: &VolumeId, rel_path: &str) {
        {
            let mut guard = self.partitions.write();
            if let Some(part) = guard.get_mut(volume_id) {
                part.remove_by_rel_path(rel_path);
            }
        }
        let mut cguard = self.content_indices.write();
        if let Some(cidx) = cguard.get_mut(volume_id) {
            cidx.remove_file(rel_path);
        }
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

        IndexStatus {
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

    /// Execute a multi-volume parallel search across Tier 1 (Filename) or Tier 2 (Content / Regex).
    pub fn search(&self, query: &Query) -> SearchResponse {
        match query.mode {
            QueryMode::Filename => self.search_filename(query),
            QueryMode::Content | QueryMode::Regex | QueryMode::Hybrid => self.search_content(query),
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

    fn search_content(&self, query: &Query) -> SearchResponse {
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

fn sort_hits(hits: &mut [SearchHit], order: SortOrder, prefer_match_count: bool) {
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

fn volume_matches_query(info: &VolumeInfo, query: &Query) -> bool {
    let online_ok = match query.online_filter {
        OnlineFilter::All => true,
        OnlineFilter::OnlineOnly => info.online,
        OnlineFilter::OfflineOnly => !info.online,
    };
    if !online_ok {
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
    use magni_core::{DriveKind, FilesystemKind};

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
}
