use crate::content::ingest::{
    extract_content_trigrams, is_known_binary_extension, read_text_file,
};
use crate::content::planner::TrigramPlan;
use crate::content::shard::MmapContentShard;
use crate::content::verify::CompiledMatcher;
use anyhow::{Context, Result};
use magni_core::{FileRecord, Query, SearchHit, VolumeId, VolumeInfo};
use magni_extract::{ExtractOptions, TextCache, extract_rich_document, is_rich_doc_path};
use rayon::prelude::*;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::{BuildHasherDefault, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Fast non-cryptographic hasher for `u32` trigram keys (avoids SipHash overhead on millions of inserts).
#[derive(Default)]
struct TrigramHasher(u64);

impl Hasher for TrigramHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = h.wrapping_mul(0x517cc1b727220a95).wrapping_add(b as u64);
        }
        self.0 = h;
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (i as u64).wrapping_mul(0x9e3779b97f4a7c15);
    }
}

type FastTrigramMap<V> = HashMap<u32, V, BuildHasherDefault<TrigramHasher>>;

const MANIFEST_VERSION: u32 = 1;
const AUTO_FLUSH_L0_DOCS: usize = 256;
const AUTO_COMPACT_SHARDS: usize = 5;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContentIndexStats {
    pub indexed_docs: u64,
    pub shard_count: usize,
    pub l0_docs: usize,
    pub disk_bytes: u64,
    pub cached_text_docs: usize,
    pub cached_text_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContentBatchStats {
    pub indexed: u64,
    pub rich_docs_indexed: u64,
    pub unchanged: u64,
    pub skipped_binary_or_large: u64,
    pub removed: u64,
    pub bytes_ingested: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContentDocMeta {
    pub doc_id: u32,
    pub rel_path: String,
    pub size: u64,
    pub mtime_ms: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct ContentManifest {
    version: u32,
    next_doc_id: u32,
    next_shard_id: u64,
    shard_ids: Vec<u64>,
    tombstones: Vec<u32>,
    docs: Vec<ContentDocMeta>,
    /// Files previously attempted and skipped (scanned/corrupt PDF, binary, oversized, etc.),
    /// keyed by lowercase rel_path -> `(size, mtime_ms)` so re-indexing skips them in O(1).
    #[serde(default)]
    skipped_docs: Vec<(String, u64, i64)>,
}

/// Snapshot of known indexed and skipped file signatures for lock-free parallel extraction.
#[derive(Debug, Clone)]
pub struct KnownContentState {
    pub indexed: HashMap<String, (u64, i64)>,
    pub skipped: HashMap<String, (u64, i64)>,
}

/// Output of lock-free parallel file reading + rich-doc extraction + trigram extraction.
pub struct PreparedContentBatch {
    pub extracted: Vec<(FileRecord, Vec<u32>, Option<String>)>,
    pub newly_skipped: Vec<(String, u64, i64)>,
    pub seen_keys: HashSet<String>,
    pub unchanged: u64,
    pub skipped_count: u64,
    pub bytes_ingested: u64,
    pub elapsed_ms: u64,
}

/// Per-volume Tier 2 sharded mmap'd trigram content index with hot L0 delta shard,
/// tombstones, atomic manifest, and LSM compaction.
pub struct VolumeContentIndex {
    pub volume_id: VolumeId,
    dir: PathBuf,
    next_doc_id: u32,
    next_shard_id: u64,
    shards: Vec<MmapContentShard>,
    /// Hot in-memory delta postings for real-time watcher edits (<200 ms latency).
    l0_postings: HashMap<u32, RoaringBitmap>,
    l0_doc_count: usize,
    /// Dead/superseded doc_ids subtracted from all shard & L0 lookups.
    tombstones: RoaringBitmap,
    /// Lowercase normalized rel_path -> doc_id.
    path_to_doc: HashMap<String, u32>,
    /// Active doc_id -> ContentDocMeta.
    doc_meta: HashMap<u32, ContentDocMeta>,
    /// Previously attempted & skipped files (lowercase rel_path -> `(size, mtime_ms)`).
    skipped_docs: HashMap<String, (u64, i64)>,
    /// Zstd-compressed extracted text cache for rich documents (PDF, DOCX, XLSX, PPTX).
    text_cache: TextCache,
}

impl VolumeContentIndex {
    pub fn volume_dir(data_dir: &Path, volume_id: &VolumeId) -> PathBuf {
        let safe: String = volume_id
            .as_str()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        data_dir.join("content").join(safe)
    }

    pub fn open_or_create(data_dir: &Path, volume_id: VolumeId) -> Result<Self> {
        let dir = Self::volume_dir(data_dir, &volume_id);
        let text_cache = TextCache::open_or_create(data_dir, &volume_id)?;
        let manifest_path = dir.join("manifest.json");
        if !manifest_path.exists() {
            return Ok(Self {
                volume_id,
                dir,
                next_doc_id: 1,
                next_shard_id: 1,
                shards: Vec::new(),
                l0_postings: HashMap::new(),
                l0_doc_count: 0,
                tombstones: RoaringBitmap::new(),
                path_to_doc: HashMap::new(),
                doc_meta: HashMap::new(),
                skipped_docs: HashMap::new(),
                text_cache,
            });
        }

        let raw = fs::read_to_string(&manifest_path)
            .with_context(|| format!("reading {}", manifest_path.display()))?;
        let manifest: ContentManifest = serde_json::from_str(&raw)
            .with_context(|| format!("parsing {}", manifest_path.display()))?;

        let mut shards = Vec::with_capacity(manifest.shard_ids.len());
        for sid in manifest.shard_ids {
            let p = MmapContentShard::shard_file_path(&dir, sid);
            if p.exists() {
                match MmapContentShard::open(sid, p) {
                    Ok(s) => shards.push(s),
                    Err(e) => {
                        tracing::warn!(volume = %volume_id, shard = sid, error = %e, "skipping unreadable content shard");
                    }
                }
            }
        }

        let mut tombstones = RoaringBitmap::new();
        for id in manifest.tombstones {
            tombstones.insert(id);
        }

        let mut path_to_doc = HashMap::with_capacity(manifest.docs.len());
        let mut doc_meta = HashMap::with_capacity(manifest.docs.len());
        for d in manifest.docs {
            path_to_doc.insert(normalize_key(&d.rel_path), d.doc_id);
            doc_meta.insert(d.doc_id, d);
        }
        let mut skipped_docs = HashMap::with_capacity(manifest.skipped_docs.len());
        for (k, sz, mt) in manifest.skipped_docs {
            skipped_docs.insert(k, (sz, mt));
        }

        Ok(Self {
            volume_id,
            dir,
            next_doc_id: manifest.next_doc_id.max(1),
            next_shard_id: manifest.next_shard_id.max(1),
            shards,
            l0_postings: HashMap::new(),
            l0_doc_count: 0,
            tombstones,
            path_to_doc,
            doc_meta,
            skipped_docs,
            text_cache,
        })
    }

    /// Snapshot known indexed & skipped file signatures so heavy disk I/O + PDF/Office parsing
    /// can run completely lock-free without blocking live searches.
    pub fn snapshot_known_state(&self) -> KnownContentState {
        let mut indexed = HashMap::with_capacity(self.path_to_doc.len());
        for (k, &id) in &self.path_to_doc {
            if let Some(m) = self.doc_meta.get(&id) {
                indexed.insert(k.clone(), (m.size, m.mtime_ms));
            }
        }
        KnownContentState {
            indexed,
            skipped: self.skipped_docs.clone(),
        }
    }

    /// Run all heavy file reading, binary sniffing, PDF/Office extraction, and trigram extraction
    /// completely lock-free outside any `RwLock`.
    pub fn prepare_batch_lockfree<F>(
        root: &Path,
        records: &[FileRecord],
        known: &KnownContentState,
        max_file_bytes: u64,
        mut on_progress: F,
    ) -> PreparedContentBatch
    where
        F: FnMut(u64, u64),
    {
        let start = Instant::now();
        let mut seen_keys: HashSet<String> = HashSet::with_capacity(records.len());
        let mut to_index: Vec<&FileRecord> = Vec::new();
        let mut unchanged: u64 = 0;
        let mut skipped_count: u64 = 0;

        for rec in records {
            if rec.is_dir {
                continue;
            }
            let key = normalize_key(&rec.rel_path);
            seen_keys.insert(key.clone());

            if known.indexed.get(&key) == Some(&(rec.size, rec.mtime_ms)) {
                unchanged += 1;
                continue;
            }
            if known.skipped.get(&key) == Some(&(rec.size, rec.mtime_ms)) {
                skipped_count += 1;
                continue;
            }

            let is_rich = is_rich_doc_path(Path::new(&rec.rel_path));
            let size_cap = if is_rich {
                ExtractOptions::default().max_file_bytes
            } else {
                max_file_bytes
            };

            if rec.size == 0
                || rec.size > size_cap
                || (!is_rich && is_known_binary_extension(Path::new(&rec.rel_path)))
            {
                skipped_count += 1;
                continue;
            }

            to_index.push(rec);
        }

        const CHUNK_SIZE: usize = 512;
        let total_to_index = to_index.len() as u64;
        let mut processed: u64 = 0;
        on_progress(0, total_to_index);

        let extract_opts = ExtractOptions::default();
        let bytes_counter = AtomicU64::new(0);
        let mut all_extracted: Vec<(FileRecord, Vec<u32>, Option<String>)> = Vec::new();
        let mut newly_skipped: Vec<(String, u64, i64)> = Vec::new();

        for chunk in to_index.chunks(CHUNK_SIZE) {
            let chunk_len = chunk.len() as u64;
            let results: Vec<Result<(FileRecord, Vec<u32>, Option<String>), (String, u64, i64)>> =
                chunk
                    .par_iter()
                    .map(|&rec| {
                        let full_path = join_root_rel(root, &rec.rel_path);
                        let is_rich = is_rich_doc_path(&full_path);
                        let text = if is_rich {
                            extract_rich_document(&full_path, &extract_opts)
                        } else {
                            read_text_file(&full_path, max_file_bytes)
                        };
                        let Some(text) = text else {
                            return Err((normalize_key(&rec.rel_path), rec.size, rec.mtime_ms));
                        };
                        bytes_counter.fetch_add(text.len() as u64, Ordering::Relaxed);
                        let Some(tris) = extract_content_trigrams(&text) else {
                            return Err((normalize_key(&rec.rel_path), rec.size, rec.mtime_ms));
                        };
                        let cached_text = if is_rich { Some(text) } else { None };
                        Ok((rec.clone(), tris, cached_text))
                    })
                    .collect();

            for r in results {
                match r {
                    Ok(item) => all_extracted.push(item),
                    Err(skip) => {
                        skipped_count += 1;
                        newly_skipped.push(skip);
                    }
                }
            }
            processed += chunk_len;
            on_progress(processed, total_to_index);
        }

        PreparedContentBatch {
            extracted: all_extracted,
            newly_skipped,
            seen_keys,
            unchanged,
            skipped_count,
            bytes_ingested: bytes_counter.load(Ordering::Relaxed),
            elapsed_ms: start.elapsed().as_millis() as u64,
        }
    }

    /// Commit a lock-free `PreparedContentBatch` quickly under write lock.
    pub fn commit_prepared_batch(
        &mut self,
        prepared: PreparedContentBatch,
    ) -> Result<ContentBatchStats> {
        let start = Instant::now();
        let mut stats = ContentBatchStats {
            indexed: 0,
            rich_docs_indexed: 0,
            unchanged: prepared.unchanged,
            skipped_binary_or_large: prepared.skipped_count,
            removed: 0,
            bytes_ingested: prepared.bytes_ingested,
            elapsed_ms: 0,
        };

        // Prune deleted files from doc_meta and skipped_docs.
        let missing: Vec<(String, u32)> = self
            .path_to_doc
            .iter()
            .filter(|(k, _)| !prepared.seen_keys.contains(*k))
            .map(|(k, &id)| (k.clone(), id))
            .collect();
        for (k, old_id) in missing {
            self.path_to_doc.remove(&k);
            self.doc_meta.remove(&old_id);
            self.text_cache.remove(old_id);
            self.tombstones.insert(old_id);
            stats.removed += 1;
        }
        let skipped_before = self.skipped_docs.len();
        self.skipped_docs
            .retain(|k, _| prepared.seen_keys.contains(k));
        let mut skipped_dirty = self.skipped_docs.len() != skipped_before;

        for (k, sz, mt) in prepared.newly_skipped {
            if let Some(old_id) = self.path_to_doc.remove(&k) {
                self.doc_meta.remove(&old_id);
                self.text_cache.remove(old_id);
                self.tombstones.insert(old_id);
                stats.removed += 1;
            }
            self.skipped_docs.insert(k, (sz, mt));
            skipped_dirty = true;
        }

        if !prepared.extracted.is_empty() {
            let mut postings: FastTrigramMap<Vec<u32>> =
                FastTrigramMap::with_capacity_and_hasher(65_536, Default::default());
            let mut cache_batch: Vec<(u32, u64, i64, String)> = Vec::new();
            let batch_doc_count = prepared.extracted.len() as u64;

            for (rec, tris, cached_text) in prepared.extracted {
                let key = normalize_key(&rec.rel_path);
                self.skipped_docs.remove(&key);
                if let Some(old_id) = self.path_to_doc.remove(&key) {
                    self.tombstones.insert(old_id);
                    self.doc_meta.remove(&old_id);
                    self.text_cache.remove(old_id);
                }

                let doc_id = self.next_doc_id;
                self.next_doc_id = self.next_doc_id.checked_add(1).unwrap_or(1);

                for tri in tris {
                    postings.entry(tri).or_default().push(doc_id);
                }

                if let Some(text) = cached_text {
                    cache_batch.push((doc_id, rec.size, rec.mtime_ms, text));
                    stats.rich_docs_indexed += 1;
                }

                self.path_to_doc.insert(key, doc_id);
                self.doc_meta.insert(
                    doc_id,
                    ContentDocMeta {
                        doc_id,
                        rel_path: rec.rel_path.replace('\\', "/"),
                        size: rec.size,
                        mtime_ms: rec.mtime_ms,
                    },
                );
                stats.indexed += 1;
            }

            if !cache_batch.is_empty() {
                self.text_cache.put_batch(&cache_batch)?;
            }

            if !postings.is_empty() {
                let mut sorted: Vec<(u32, Vec<u32>)> = postings.into_iter().collect();
                sorted.par_sort_unstable_by_key(|(tri, _)| *tri);

                let shard_id = self.next_shard_id;
                self.next_shard_id += 1;
                let shard_path = MmapContentShard::shard_file_path(&self.dir, shard_id);
                let shard = MmapContentShard::write_from_sorted_lists(
                    shard_id,
                    shard_path,
                    &sorted,
                    batch_doc_count,
                )?;
                self.shards.push(shard);
            }
        }

        if self.shards.len() >= AUTO_COMPACT_SHARDS {
            self.compact()?;
        } else if stats.indexed > 0 || stats.removed > 0 || skipped_dirty {
            self.save_manifest()?;
        }

        stats.elapsed_ms = prepared.elapsed_ms + start.elapsed().as_millis() as u64;
        Ok(stats)
    }

    pub fn stats(&self) -> ContentIndexStats {
        let disk_bytes: u64 = self.shards.iter().map(|s| s.byte_len()).sum();
        let cache_stats = self.text_cache.stats();
        ContentIndexStats {
            indexed_docs: self.doc_meta.len() as u64,
            shard_count: self.shards.len(),
            l0_docs: self.l0_doc_count,
            disk_bytes,
            cached_text_docs: cache_stats.cached_docs,
            cached_text_bytes: cache_stats.disk_bytes,
        }
    }

    /// Parallel content ingestion for a full or delta volume scan:
    /// - Skips unchanged `(size, mtime_ms)` files without reading disk.
    /// - Writes new postings directly to an immutable mmap'd `.ctri` shard.
    /// - Tombstones removed/modified docs and auto-compacts when shard count grows.
    pub fn index_batch(
        &mut self,
        root: &Path,
        records: &[FileRecord],
        max_file_bytes: u64,
    ) -> Result<ContentBatchStats> {
        self.index_batch_with_progress(root, records, max_file_bytes, |_, _| {})
    }

    pub fn index_batch_with_progress<F>(
        &mut self,
        root: &Path,
        records: &[FileRecord],
        max_file_bytes: u64,
        on_progress: F,
    ) -> Result<ContentBatchStats>
    where
        F: FnMut(u64, u64),
    {
        let known = self.snapshot_known_state();
        let prepared =
            Self::prepare_batch_lockfree(root, records, &known, max_file_bytes, on_progress);
        self.commit_prepared_batch(prepared)
    }

    /// Real-time single-file upsert into the hot L0 shard (for live watcher edits).
    pub fn upsert_live_file(
        &mut self,
        root: &Path,
        rec: &FileRecord,
        max_file_bytes: u64,
    ) -> Result<bool> {
        if rec.is_dir {
            return Ok(false);
        }
        let key = normalize_key(&rec.rel_path);
        if let Some(&old_id) = self.path_to_doc.get(&key) {
            if let Some(meta) = self.doc_meta.get(&old_id) {
                if meta.size == rec.size && meta.mtime_ms == rec.mtime_ms {
                    return Ok(false);
                }
            }
        }

        let full_path = join_root_rel(root, &rec.rel_path);
        let is_rich = is_rich_doc_path(&full_path);
        let text = if is_rich {
            extract_rich_document(&full_path, &ExtractOptions::default())
        } else {
            read_text_file(&full_path, max_file_bytes)
        };
        let Some(text) = text else {
            self.remove_file(&rec.rel_path);
            return Ok(false);
        };
        let Some(tris) = extract_content_trigrams(&text) else {
            self.remove_file(&rec.rel_path);
            return Ok(false);
        };

        if let Some(old_id) = self.path_to_doc.remove(&key) {
            self.tombstones.insert(old_id);
            self.doc_meta.remove(&old_id);
            self.text_cache.remove(old_id);
        }

        let doc_id = self.next_doc_id;
        self.next_doc_id = self.next_doc_id.checked_add(1).unwrap_or(1);

        for tri in tris {
            self.l0_postings.entry(tri).or_default().insert(doc_id);
        }
        self.l0_doc_count += 1;

        if is_rich {
            let _ = self.text_cache.put_one(doc_id, rec.size, rec.mtime_ms, &text);
        }

        self.path_to_doc.insert(key, doc_id);
        self.doc_meta.insert(
            doc_id,
            ContentDocMeta {
                doc_id,
                rel_path: rec.rel_path.replace('\\', "/"),
                size: rec.size,
                mtime_ms: rec.mtime_ms,
            },
        );

        if self.l0_doc_count >= AUTO_FLUSH_L0_DOCS {
            self.flush_l0()?;
        }
        Ok(true)
    }

    /// Extracted text of a rich document from the text cache, if current.
    pub fn cached_text(&self, rel_path: &str) -> Option<String> {
        let id = *self.path_to_doc.get(&normalize_key(rel_path))?;
        let doc = self.doc_meta.get(&id)?;
        self.text_cache.get(doc.doc_id, doc.size, doc.mtime_ms)
    }

    pub fn remove_file(&mut self, rel_path: &str) -> bool {
        let key = normalize_key(rel_path);
        if let Some(old_id) = self.path_to_doc.remove(&key) {
            self.doc_meta.remove(&old_id);
            self.text_cache.remove(old_id);
            self.tombstones.insert(old_id);
            true
        } else {
            false
        }
    }

    /// Flush the in-memory L0 delta shard to an immutable `.ctri` shard on disk.
    pub fn flush_l0(&mut self) -> Result<()> {
        if self.l0_postings.is_empty() {
            return Ok(());
        }
        let mut sorted: BTreeMap<u32, RoaringBitmap> = BTreeMap::new();
        for (tri, mut bm) in self.l0_postings.drain() {
            if !self.tombstones.is_empty() {
                bm -= &self.tombstones;
            }
            if !bm.is_empty() {
                sorted.insert(tri, bm);
            }
        }
        let docs = self.l0_doc_count as u64;
        self.l0_doc_count = 0;

        if !sorted.is_empty() {
            let shard_id = self.next_shard_id;
            self.next_shard_id += 1;
            let shard_path = MmapContentShard::shard_file_path(&self.dir, shard_id);
            let shard = MmapContentShard::write(shard_id, shard_path, &sorted, docs)?;
            self.shards.push(shard);
        }

        if self.shards.len() >= AUTO_COMPACT_SHARDS {
            self.compact()?;
        } else {
            self.save_manifest()?;
        }
        Ok(())
    }

    /// LSM compaction: merge all mmap shards + L0 into a single clean `.ctri` shard,
    /// stripping tombstones and deleting superseded shard files.
    pub fn compact(&mut self) -> Result<()> {
        let mut merged: BTreeMap<u32, RoaringBitmap> = BTreeMap::new();

        for shard in &self.shards {
            for (tri, mut bm) in shard.iter_postings() {
                if !self.tombstones.is_empty() {
                    bm -= &self.tombstones;
                }
                if !bm.is_empty() {
                    *merged.entry(tri).or_default() |= bm;
                }
            }
        }

        for (tri, mut bm) in self.l0_postings.drain() {
            if !self.tombstones.is_empty() {
                bm -= &self.tombstones;
            }
            if !bm.is_empty() {
                *merged.entry(tri).or_default() |= bm;
            }
        }
        self.l0_doc_count = 0;

        let old_paths: Vec<PathBuf> = self.shards.iter().map(|s| s.path.clone()).collect();
        // Drop old mmap handles BEFORE deleting old shard files (required on Windows!).
        self.shards.clear();
        self.tombstones.clear();

        if !merged.is_empty() {
            let shard_id = self.next_shard_id;
            self.next_shard_id += 1;
            let shard_path = MmapContentShard::shard_file_path(&self.dir, shard_id);
            let new_shard = MmapContentShard::write(
                shard_id,
                shard_path,
                &merged,
                self.doc_meta.len() as u64,
            )?;
            self.shards.push(new_shard);
        }

        self.save_manifest()?;

        let live_ids: HashSet<u32> = self.doc_meta.keys().copied().collect();
        self.text_cache.compact(&live_ids)?;

        for old in old_paths {
            let _ = fs::remove_file(old);
        }
        Ok(())
    }

    /// Release mmap file handles cleanly (used on shutdown or volume eviction).
    pub fn save_manifest(&self) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        let manifest = ContentManifest {
            version: MANIFEST_VERSION,
            next_doc_id: self.next_doc_id,
            next_shard_id: self.next_shard_id,
            shard_ids: self.shards.iter().map(|s| s.id).collect(),
            tombstones: self.tombstones.iter().collect(),
            docs: self.doc_meta.values().cloned().collect(),
            skipped_docs: self
                .skipped_docs
                .iter()
                .map(|(k, &(sz, mt))| (k.clone(), sz, mt))
                .collect(),
        };
        let target = self.dir.join("manifest.json");
        let tmp = self.dir.join("manifest.json.tmp");
        let json = serde_json::to_vec(&manifest)?;
        fs::write(&tmp, json)?;
        if target.exists() {
            let _ = fs::remove_file(&target);
        }
        fs::rename(&tmp, &target)?;
        Ok(())
    }

    /// Lookup one trigram across all mmap shards + hot L0 delta shard.
    fn lookup_trigram(&self, tri: u32) -> RoaringBitmap {
        let mut union = RoaringBitmap::new();
        for shard in &self.shards {
            if let Some(bm) = shard.lookup(tri) {
                union |= bm;
            }
        }
        if let Some(l0_bm) = self.l0_postings.get(&tri) {
            union |= l0_bm;
        }
        if !self.tombstones.is_empty() {
            union -= &self.tombstones;
        }
        union
    }

    fn eval_plan(&self, plan: &TrigramPlan) -> Option<RoaringBitmap> {
        match plan {
            TrigramPlan::All => None,
            TrigramPlan::Trigram(tri) => Some(self.lookup_trigram(*tri)),
            TrigramPlan::And(children) => {
                let mut bitmaps: Vec<RoaringBitmap> = Vec::new();
                for child in children {
                    if let Some(bm) = self.eval_plan(child) {
                        if bm.is_empty() {
                            return Some(RoaringBitmap::new());
                        }
                        bitmaps.push(bm);
                    }
                }
                if bitmaps.is_empty() {
                    return None;
                }
                // Smallest-cardinality first intersection for minimal work.
                bitmaps.sort_unstable_by_key(|b| b.len());
                let mut iter = bitmaps.into_iter();
                let mut acc = iter.next().unwrap();
                for bm in iter {
                    acc &= bm;
                    if acc.is_empty() {
                        break;
                    }
                }
                Some(acc)
            }
            TrigramPlan::Or(branches) => {
                let mut union = RoaringBitmap::new();
                for br in branches {
                    match self.eval_plan(br) {
                        Some(bm) => union |= bm,
                        None => return None,
                    }
                }
                Some(union)
            }
        }
    }

    /// Run Tier 2 content search on this volume:
    /// 1. Narrow candidates via mmap'd trigram bitmaps + metadata filters (`ext:`, `in:`, `size:`, `modified:`).
    /// 2. Verify online candidates in parallel with exact/regex matcher + extract `-B/-A` context hunks.
    /// 3. For offline volumes (e.g. unplugged exFAT SSD), still return trigram-matched candidate files badged offline!
    pub fn search(
        &self,
        vol_info: &VolumeInfo,
        query: &Query,
        plan: &TrigramPlan,
        matcher: &CompiledMatcher,
        max_file_bytes: u64,
    ) -> (Vec<SearchHit>, usize) {
        if self.doc_meta.is_empty() {
            return (Vec::new(), 0);
        }

        let root_scope = crate::manager::volume_root_scope(vol_info, query);
        if root_scope == crate::manager::VolumeRootScope::None {
            return (Vec::new(), 0);
        }

        let candidate_ids: Vec<u32> = match self.eval_plan(plan) {
            Some(bm) => bm.iter().collect(),
            None => self.doc_meta.keys().copied().collect(),
        };

        // Apply cheap metadata + allowed_roots filters before touching disk.
        let mut filtered_docs: Vec<&ContentDocMeta> = candidate_ids
            .into_iter()
            .filter_map(|id| self.doc_meta.get(&id))
            .filter(|doc| root_scope.allows_rel(&doc.rel_path) && passes_metadata_filters(doc, query))
            .collect();

        let candidates_checked = filtered_docs.len();
        if filtered_docs.is_empty() {
            return (Vec::new(), 0);
        }

        // When sorting by relevance over a large candidate pool, verify the most promising files
        // first (filename match + recency + shallower path) and stop opening extra files once we
        // already have plenty of verified hits to fill `query.limit`.
        let verify_cap = if query.sort_order == magni_core::SortOrder::Relevance
            && query.limit > 0
            && filtered_docs.len() > query.limit.saturating_mul(8)
        {
            let terms_lower: Vec<String> = query
                .terms
                .iter()
                .map(|t| t.to_ascii_lowercase())
                .collect();
            filtered_docs.sort_unstable_by(|a, b| {
                let name_a = a.rel_path.rsplit('/').next().unwrap_or(&a.rel_path).to_ascii_lowercase();
                let name_b = b.rel_path.rsplit('/').next().unwrap_or(&b.rel_path).to_ascii_lowercase();
                let hit_a = terms_lower.iter().any(|t| name_a.contains(t));
                let hit_b = terms_lower.iter().any(|t| name_b.contains(t));
                hit_b
                    .cmp(&hit_a)
                    .then_with(|| b.mtime_ms.cmp(&a.mtime_ms))
                    .then_with(|| a.rel_path.len().cmp(&b.rel_path.len()))
            });
            Some(query.limit.saturating_mul(4).max(40))
        } else {
            None
        };
        let verified_count = std::sync::atomic::AtomicUsize::new(0);

        let vol_label = vol_info.display_name();
        let mount_root = vol_info.mount_point.as_deref();

        // Parallel verification & context hunk extraction:
        // - Rich docs (PDF/DOCX/XLSX/PPTX) verify straight from the zstd TextCache in <1 ms,
        //   giving full `-B/-A` context hunks with `[Page N]` / `[Sheet: ...]` / `[Slide N]` anchors
        //   EVEN WHEN THE VOLUME IS OFFLINE (e.g. unplugged exFAT SSD)!
        // - Plain text files verify directly from disk when online, or return offline trigram hits.
        let hits: Vec<SearchHit> = filtered_docs
            .par_iter()
            .filter_map(|doc| {
                if let Some(cap) = verify_cap {
                    if verified_count.load(std::sync::atomic::Ordering::Relaxed) >= cap {
                        return None;
                    }
                }
                let file_name = doc
                    .rel_path
                    .rsplit('/')
                    .next()
                    .unwrap_or(&doc.rel_path)
                    .to_string();

                let cached_text = self.text_cache.get(doc.doc_id, doc.size, doc.mtime_ms);
                let text_opt = match cached_text {
                    Some(t) => Some(t),
                    None if vol_info.online => {
                        let root = mount_root?;
                        let full_path_buf = join_root_rel(root, &doc.rel_path);
                        read_text_file(&full_path_buf, max_file_bytes)
                    }
                    None => {
                        // Uncached plain text on an offline volume: report trigram match badged offline.
                        return Some(SearchHit {
                            volume_id: vol_info.id.clone(),
                            volume_label: vol_label.clone(),
                            online: false,
                            full_path: vol_info.resolve_path(&doc.rel_path),
                            rel_path: doc.rel_path.clone(),
                            file_name,
                            size: doc.size,
                            mtime_ms: doc.mtime_ms,
                            is_dir: false,
                            score: 10.0,
                            name_highlights: Vec::new(),
                            match_count: 0,
                            context_hunks: Vec::new(),
                            semantic: None,
                        });
                    }
                };

                let text = text_opt?;
                let ver = matcher.verify_text(&text)?;
                if verify_cap.is_some() {
                    verified_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }

                let mut score = 20.0 + (ver.match_count.min(20) as f32) * 3.0;
                if vol_info.online {
                    score += 2.0;
                }
                let lower_name = file_name.to_ascii_lowercase();
                for t in &query.terms {
                    if lower_name.contains(&t.to_ascii_lowercase()) {
                        score += 15.0;
                    }
                }
                score -= (doc.rel_path.len() as f32) * 0.01;

                Some(SearchHit {
                    volume_id: vol_info.id.clone(),
                    volume_label: vol_label.clone(),
                    online: vol_info.online,
                    full_path: vol_info.resolve_path(&doc.rel_path),
                    rel_path: doc.rel_path.clone(),
                    file_name,
                    size: doc.size,
                    mtime_ms: doc.mtime_ms,
                    is_dir: false,
                    score,
                    name_highlights: Vec::new(),
                    match_count: ver.match_count,
                    context_hunks: ver.hunks,
                    semantic: None,
                })
            })
            .collect();

        (hits, candidates_checked)
    }
}

fn passes_metadata_filters(doc: &ContentDocMeta, query: &Query) -> bool {
    passes_filters(&doc.rel_path, doc.size, doc.mtime_ms, query)
}

/// `ext:` / `kind:` / `in:` / `size:` / `modified:` filters for one file.
pub(crate) fn passes_filters(rel_path: &str, size: u64, mtime_ms: i64, query: &Query) -> bool {
    let eff_exts = query.effective_extensions();
    if !eff_exts.is_empty() {
        let ext = rel_path
            .rsplit('/')
            .next()
            .and_then(|n| n.rfind('.').map(|d| &n[d + 1..]))
            .map(|e| e.to_ascii_lowercase());
        match ext {
            Some(e) if eff_exts.iter().any(|allowed| allowed == &e) => {}
            _ => return false,
        }
    }

    if !query.path_filters.is_empty() {
        let lower = rel_path.to_ascii_lowercase();
        for pf in &query.path_filters {
            if !lower.contains(pf) {
                return false;
            }
        }
    }

    for sc in &query.size_constraints {
        if !sc.matches(size) {
            return false;
        }
    }

    if let Some(after_ms) = query.modified_after_ms {
        if mtime_ms < after_ms {
            return false;
        }
    }
    if let Some(before_ms) = query.modified_before_ms {
        if mtime_ms == 0 || mtime_ms > before_ms {
            return false;
        }
    }

    true
}

fn normalize_key(rel_path: &str) -> String {
    rel_path.replace('\\', "/").to_lowercase()
}

fn join_root_rel(root: &Path, rel_path: &str) -> PathBuf {
    #[cfg(windows)]
    {
        root.join(rel_path.replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        root.join(rel_path.replace('\\', "/"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use magni_core::{DriveKind, FilesystemKind, QueryMode};

    #[test]
    fn indexes_searches_updates_and_compacts_content_shards() {
        let base = std::env::temp_dir().join(format!(
            "mymagni-content-test-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let data_dir = base.join("data");
        let root = base.join("src_root");
        fs::create_dir_all(&root).unwrap();

        fs::write(
            root.join("auth.rs"),
            "pub fn refresh_token(user: &str) -> bool {\n    // validate jwt session\n    true\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("db.rs"),
            "pub fn connect_pool() {\n    // postgres pool setup\n}\n",
        )
        .unwrap();
        fs::write(root.join("blob.bin"), b"\x00\x01\x02\x03binary").unwrap();

        let vol = VolumeInfo {
            id: VolumeId::from_root_path(&root),
            label: "TestRepo".into(),
            filesystem: FilesystemKind::Ntfs,
            drive_kind: DriveKind::Folder,
            serial_number: None,
            mount_point: Some(root.clone()),
            last_mount_point: root.clone(),
            online: true,
            indexed_files: 3,
            last_indexed_ms: 0,
        };

        let records = vec![
            FileRecord {
                rel_path: "auth.rs".into(),
                size: fs::metadata(root.join("auth.rs")).unwrap().len(),
                mtime_ms: 1000,
                is_dir: false,
            },
            FileRecord {
                rel_path: "db.rs".into(),
                size: fs::metadata(root.join("db.rs")).unwrap().len(),
                mtime_ms: 1000,
                is_dir: false,
            },
            FileRecord {
                rel_path: "blob.bin".into(),
                size: 10,
                mtime_ms: 1000,
                is_dir: false,
            },
        ];

        let mut store = VolumeContentIndex::open_or_create(&data_dir, vol.id.clone()).unwrap();
        let batch = store.index_batch(&root, &records, 8 * 1024 * 1024).unwrap();
        assert_eq!(batch.indexed, 2);
        assert_eq!(batch.skipped_binary_or_large, 1);

        // Exact + context query
        let q = Query::parse_with_mode("refresh_token context:1", QueryMode::Content);
        let plan = TrigramPlan::from_query(&q);
        let matcher = CompiledMatcher::compile(&q).unwrap();
        let (hits, checked) = store.search(&vol, &q, &plan, &matcher, 8 * 1024 * 1024);
        assert_eq!(checked, 1);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file_name, "auth.rs");
        assert_eq!(hits[0].match_count, 1);
        assert_eq!(hits[0].context_hunks[0].lines.len(), 2);

        // Live edit into hot L0 shard + regex search
        fs::write(
            root.join("db.rs"),
            "pub fn parse_connection_uri() {\n    // updated live\n}\n",
        )
        .unwrap();
        let updated_rec = FileRecord {
            rel_path: "db.rs".into(),
            size: fs::metadata(root.join("db.rs")).unwrap().len(),
            mtime_ms: 2000,
            is_dir: false,
        };
        assert!(store.upsert_live_file(&root, &updated_rec, 8 * 1024 * 1024).unwrap());

        let rq = Query::parse_with_mode(r"re:fn\s+parse_\w+", QueryMode::Regex);
        let rplan = TrigramPlan::from_query(&rq);
        let rmatcher = CompiledMatcher::compile(&rq).unwrap();
        let (rhits, rchecked) = store.search(&vol, &rq, &rplan, &rmatcher, 8 * 1024 * 1024);
        assert_eq!(rchecked, 1);
        assert_eq!(rhits.len(), 1);
        assert_eq!(rhits[0].file_name, "db.rs");

        // Compact shards + reopen from disk and verify results persist
        store.compact().unwrap();
        assert_eq!(store.stats().shard_count, 1);
        drop(store);

        let reopened = VolumeContentIndex::open_or_create(&data_dir, vol.id.clone()).unwrap();
        let (rhits2, _) = reopened.search(&vol, &rq, &rplan, &rmatcher, 8 * 1024 * 1024);
        assert_eq!(rhits2.len(), 1);
        assert_eq!(rhits2[0].file_name, "db.rs");

        drop(reopened);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn searches_cjk_unicode_content_with_context() {
        let base = std::env::temp_dir().join(format!(
            "mymagni-cjk-test-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let data_dir = base.join("data");
        let root = base.join("docs");
        fs::create_dir_all(&root).unwrap();

        let doc_path = root.join("中文笔记.md");
        fs::write(&doc_path, "第一行说明\nMyMagni 支持超快的中文全文搜索和上下文匹配\n第三行结尾\n").unwrap();

        let vol = VolumeInfo {
            id: VolumeId::from_root_path(&root),
            label: "CJKDocs".into(),
            filesystem: FilesystemKind::Ntfs,
            drive_kind: DriveKind::Folder,
            serial_number: None,
            mount_point: Some(root.clone()),
            last_mount_point: root.clone(),
            online: true,
            indexed_files: 1,
            last_indexed_ms: 0,
        };

        let records = vec![FileRecord {
            rel_path: "中文笔记.md".into(),
            size: fs::metadata(&doc_path).unwrap().len(),
            mtime_ms: 1000,
            is_dir: false,
        }];

        let mut store = VolumeContentIndex::open_or_create(&data_dir, vol.id.clone()).unwrap();
        let batch = store.index_batch(&root, &records, 8 * 1024 * 1024).unwrap();
        assert_eq!(batch.indexed, 1);

        let q = Query::parse_with_mode("中文全文搜索 context:1", QueryMode::Content);
        let plan = TrigramPlan::from_query(&q);
        let matcher = CompiledMatcher::compile(&q).unwrap();
        let (hits, checked) = store.search(&vol, &q, &plan, &matcher, 8 * 1024 * 1024);
        assert_eq!(checked, 1);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].file_name, "中文笔记.md");
        assert_eq!(hits[0].context_hunks[0].lines.len(), 3);
        assert!(hits[0].context_hunks[0].lines[1].is_match);

        drop(store);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn remembers_skipped_unextractable_files_across_reopen() {
        let base = std::env::temp_dir().join(format!(
            "mymagni-skip-cache-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let data_dir = base.join("data");
        let root = base.join("docs");
        fs::create_dir_all(&root).unwrap();

        // Unknown extension containing binary NUL bytes -> attempted once, then cached in skipped_docs.
        let bad_file = root.join("weird.dat");
        fs::write(&bad_file, b"\x00\x01\x02\x03not_text").unwrap();
        let good_file = root.join("ok.txt");
        fs::write(&good_file, "hello fast rescan world\n").unwrap();

        let vid = VolumeId::from_root_path(&root);
        let records = vec![
            FileRecord {
                rel_path: "weird.dat".into(),
                size: fs::metadata(&bad_file).unwrap().len(),
                mtime_ms: 1000,
                is_dir: false,
            },
            FileRecord {
                rel_path: "ok.txt".into(),
                size: fs::metadata(&good_file).unwrap().len(),
                mtime_ms: 1000,
                is_dir: false,
            },
        ];

        let mut store = VolumeContentIndex::open_or_create(&data_dir, vid.clone()).unwrap();
        let first = store.index_batch(&root, &records, 8 * 1024 * 1024).unwrap();
        assert_eq!(first.indexed, 1);
        assert_eq!(first.skipped_binary_or_large, 1);
        drop(store);

        // Reopen and re-run with progress callback -> `total_to_index` MUST be 0 (nothing re-opened)!
        let mut reopened = VolumeContentIndex::open_or_create(&data_dir, vid).unwrap();
        let mut saw_total = 999u64;
        let second = reopened
            .index_batch_with_progress(&root, &records, 8 * 1024 * 1024, |_, total| {
                saw_total = total;
            })
            .unwrap();
        assert_eq!(saw_total, 0);
        assert_eq!(second.indexed, 0);
        assert_eq!(second.unchanged, 1);
        assert_eq!(second.skipped_binary_or_large, 1);

        drop(reopened);
        let _ = fs::remove_dir_all(&base);
    }
}
