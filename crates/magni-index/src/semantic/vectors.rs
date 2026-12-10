//! Per-volume passage vectors.
//!
//! Storage (`<data>/semantic/<volume>.vec` + `.meta`):
//! - `.vec`: 16-byte header (`MSVEC001`, dim u32, rows u32) then `rows × dim` signed bytes.
//!   Memory-mapped read-only, so vectors cost page cache, not heap: 100K passages ≈ 37 MB on
//!   disk and only touched pages are resident.
//! - `.meta`: bincode [`Meta`] (files, per-row file/line range/anchor/scale), held in RAM
//!   (~60 bytes per passage).
//!
//! Vectors are unit-length and quantized per row to int8 (`v ≈ q · scale`), which keeps
//! cosine rankings essentially unchanged (rank correlation > 0.99 for e5) at a quarter of the
//! size. Queries stay f32 (asymmetric dot product). New passages go to a RAM delta; replaced
//! or deleted ones are tombstoned. [`VolumeVectors::save`] rewrites both files with only live
//! rows, so the segment is compacted on every save.
//!
//! Search is exact (flat) behind the [`VectorIndex`] trait: at personal-knowledge scale
//! (≤ a few hundred thousand passages) a full int8 scan takes milliseconds, needs no extra
//! index memory, never returns approximate misses, and updates are free. An ANN index (e.g.
//! HNSW) can be added behind the same trait if collections outgrow it.

use anyhow::{Context, Result, bail};
use magni_core::VolumeId;
use memmap2::Mmap;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};

const VEC_MAGIC: &[u8; 8] = b"MSVEC001";
const VEC_HEADER: usize = 16;
const META_MAGIC: u32 = 0x4D53_4D31; // "MSM1"
const META_VERSION: u32 = 1;
const DEAD: u32 = u32::MAX;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub rel_path: String,
    pub size: u64,
    pub mtime_ms: i64,
    pub rows: Vec<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RowMeta {
    /// Slot in `files`, or `DEAD`.
    pub file: u32,
    pub line_start: u32,
    pub line_end: u32,
    pub anchor: Option<String>,
    pub scale: f32,
}

#[derive(Serialize, Deserialize)]
struct Meta {
    magic: u32,
    version: u32,
    model_id: String,
    dim: u32,
    files: Vec<Option<FileEntry>>,
    rows: Vec<RowMeta>,
}

/// A passage to store: location + its (unit-length) embedding.
pub struct PassageVector<'a> {
    pub line_start: u32,
    pub line_end: u32,
    pub anchor: Option<String>,
    pub vector: &'a [f32],
}

#[derive(Debug, Clone)]
pub struct VectorHit {
    pub rel_path: String,
    pub size: u64,
    pub mtime_ms: i64,
    pub similarity: f32,
    pub line_start: u32,
    pub line_end: u32,
    pub anchor: Option<String>,
}

/// Nearest-neighbour search over one volume's passages.
pub trait VectorIndex {
    /// Best passage per file for the top `k` files, most similar first. `keep` filters files.
    fn search_files(&self, query: &[f32], k: usize, keep: &dyn Fn(&FileEntry) -> bool)
    -> Vec<VectorHit>;
}

pub struct VolumeVectors {
    pub volume_id: VolumeId,
    model_id: String,
    dim: usize,
    files: Vec<Option<FileEntry>>,
    free_files: Vec<u32>,
    by_path: HashMap<String, u32>,
    rows: Vec<RowMeta>,
    dead_rows: usize,
    /// Rows `0..base_rows` live in the mmap; later rows in `delta`.
    base: Option<Mmap>,
    base_rows: usize,
    delta: Vec<i8>,
    dirty: bool,
}

fn key(rel: &str) -> String {
    rel.to_lowercase()
}

fn safe_name(volume_id: &VolumeId) -> String {
    volume_id
        .as_str()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

pub fn semantic_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("semantic")
}

fn paths(data_dir: &Path, volume_id: &VolumeId) -> (PathBuf, PathBuf) {
    let base = semantic_dir(data_dir).join(safe_name(volume_id));
    (base.with_extension("vec"), base.with_extension("meta"))
}

pub fn delete_files(data_dir: &Path, volume_id: &VolumeId) {
    let (v, m) = paths(data_dir, volume_id);
    let _ = fs::remove_file(v);
    let _ = fs::remove_file(m);
}

/// Quantize a unit vector to int8 with a per-row scale.
fn quantize(v: &[f32], out: &mut Vec<i8>) -> f32 {
    let max = v.iter().fold(0f32, |m, x| m.max(x.abs()));
    if max == 0.0 {
        out.extend(std::iter::repeat_n(0i8, v.len()));
        return 0.0;
    }
    let s = 127.0 / max;
    out.extend(v.iter().map(|x| (x * s).round().clamp(-127.0, 127.0) as i8));
    max / 127.0
}

#[inline]
fn dot_i8(q: &[f32], row: &[i8]) -> f32 {
    // Chunked accumulation lets the compiler vectorize the i8 → f32 widening.
    let mut acc = [0f32; 8];
    let mut qc = q.chunks_exact(8);
    let mut rc = row.chunks_exact(8);
    for (a, b) in (&mut qc).zip(&mut rc) {
        for i in 0..8 {
            acc[i] += a[i] * b[i] as f32;
        }
    }
    let mut s: f32 = acc.iter().sum();
    for (a, b) in qc.remainder().iter().zip(rc.remainder()) {
        s += a * *b as f32;
    }
    s
}

impl VolumeVectors {
    pub fn new(volume_id: VolumeId, model_id: &str, dim: usize) -> Self {
        Self {
            volume_id,
            model_id: model_id.to_string(),
            dim,
            files: Vec::new(),
            free_files: Vec::new(),
            by_path: HashMap::new(),
            rows: Vec::new(),
            dead_rows: 0,
            base: None,
            base_rows: 0,
            delta: Vec::new(),
            dirty: false,
        }
    }

    /// Load the persisted store. `Ok(None)` if absent or built by a different model (vectors from
    /// different models are not comparable; the caller re-embeds).
    pub fn load(data_dir: &Path, volume_id: &VolumeId, model_id: &str, dim: usize) -> Result<Option<Self>> {
        let (vec_path, meta_path) = paths(data_dir, volume_id);
        if !meta_path.exists() || !vec_path.exists() {
            return Ok(None);
        }
        let meta: Meta = bincode::deserialize_from(BufReader::new(File::open(&meta_path)?))
            .with_context(|| format!("reading {}", meta_path.display()))?;
        if meta.magic != META_MAGIC || meta.version != META_VERSION {
            bail!("unsupported semantic metadata {}", meta_path.display());
        }
        if meta.model_id != model_id || meta.dim as usize != dim {
            return Ok(None);
        }
        let file = File::open(&vec_path)?;
        // SAFETY: the file is only ever replaced via rename, never modified in place.
        let mmap = unsafe { Mmap::map(&file)? };
        if mmap.len() < VEC_HEADER || &mmap[..8] != VEC_MAGIC {
            bail!("bad vector file {}", vec_path.display());
        }
        let fdim = u32::from_le_bytes(mmap[8..12].try_into().unwrap()) as usize;
        let n = u32::from_le_bytes(mmap[12..16].try_into().unwrap()) as usize;
        if fdim != dim || n != meta.rows.len() || mmap.len() != VEC_HEADER + n * dim {
            bail!("vector file {} does not match its metadata", vec_path.display());
        }
        let mut by_path = HashMap::new();
        let mut free_files = Vec::new();
        for (i, f) in meta.files.iter().enumerate() {
            match f {
                Some(f) => {
                    by_path.insert(key(&f.rel_path), i as u32);
                }
                None => free_files.push(i as u32),
            }
        }
        let dead_rows = meta.rows.iter().filter(|r| r.file == DEAD).count();
        Ok(Some(Self {
            volume_id: volume_id.clone(),
            model_id: model_id.to_string(),
            dim,
            files: meta.files,
            free_files,
            by_path,
            rows: meta.rows,
            dead_rows,
            base: Some(mmap),
            base_rows: n,
            delta: Vec::new(),
            dirty: false,
        }))
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    fn row(&self, i: usize) -> &[i8] {
        if i < self.base_rows {
            let m = self.base.as_ref().expect("base rows imply a mapping");
            let off = VEC_HEADER + i * self.dim;
            // SAFETY: i8 and u8 have identical layout.
            unsafe { std::slice::from_raw_parts(m[off..off + self.dim].as_ptr() as *const i8, self.dim) }
        } else {
            let off = (i - self.base_rows) * self.dim;
            &self.delta[off..off + self.dim]
        }
    }

    /// Write live rows only (compacting), then remap.
    pub fn save(&mut self, data_dir: &Path) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let (vec_path, meta_path) = paths(data_dir, &self.volume_id);
        fs::create_dir_all(semantic_dir(data_dir))?;
        let vec_tmp = vec_path.with_extension("vec.tmp");
        let meta_tmp = meta_path.with_extension("meta.tmp");

        let mut remap = vec![DEAD; self.rows.len()];
        let mut new_rows = Vec::with_capacity(self.rows.len() - self.dead_rows);
        {
            let mut w = BufWriter::new(File::create(&vec_tmp)?);
            let live = self.rows.len() - self.dead_rows;
            w.write_all(VEC_MAGIC)?;
            w.write_all(&(self.dim as u32).to_le_bytes())?;
            w.write_all(&(live as u32).to_le_bytes())?;
            for (i, r) in self.rows.iter().enumerate() {
                if r.file == DEAD {
                    continue;
                }
                remap[i] = new_rows.len() as u32;
                new_rows.push(r.clone());
                let row = self.row(i);
                // SAFETY: i8 and u8 have identical layout.
                w.write_all(unsafe { std::slice::from_raw_parts(row.as_ptr() as *const u8, row.len()) })?;
            }
            w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
        }
        let mut files = self.files.clone();
        for f in files.iter_mut().flatten() {
            for r in &mut f.rows {
                *r = remap[*r as usize];
            }
        }
        let meta = Meta {
            magic: META_MAGIC,
            version: META_VERSION,
            model_id: self.model_id.clone(),
            dim: self.dim as u32,
            files,
            rows: new_rows,
        };
        {
            let f = File::create(&meta_tmp)?;
            bincode::serialize_into(BufWriter::new(f), &meta)?;
        }
        // Windows refuses to replace a mapped file: unmap first.
        self.base = None;
        fs::rename(&vec_tmp, &vec_path)?;
        fs::rename(&meta_tmp, &meta_path)?;
        let reloaded = Self::load(data_dir, &self.volume_id, &self.model_id, self.dim)?
            .context("semantic store vanished while saving")?;
        *self = reloaded;
        Ok(())
    }

    pub fn file(&self, rel: &str) -> Option<&FileEntry> {
        self.by_path.get(&key(rel)).and_then(|&i| self.files[i as usize].as_ref())
    }

    pub fn files(&self) -> impl Iterator<Item = &FileEntry> {
        self.files.iter().flatten()
    }

    pub fn file_count(&self) -> usize {
        self.by_path.len()
    }

    pub fn live_rows(&self) -> usize {
        self.rows.len() - self.dead_rows
    }

    /// Bytes on disk for the mapped segment.
    pub fn disk_bytes(&self) -> u64 {
        self.base.as_ref().map(|m| m.len() as u64).unwrap_or(0)
    }

    /// Replace the passages of `rel_path`. An empty `passages` still records the file as done.
    pub fn upsert_file(&mut self, rel_path: &str, size: u64, mtime_ms: i64, passages: &[PassageVector]) {
        self.remove_file(rel_path);
        let slot = match self.free_files.pop() {
            Some(s) => s,
            None => {
                self.files.push(None);
                (self.files.len() - 1) as u32
            }
        };
        let mut rows = Vec::with_capacity(passages.len());
        for p in passages {
            debug_assert_eq!(p.vector.len(), self.dim);
            let scale = quantize(p.vector, &mut self.delta);
            rows.push(self.rows.len() as u32);
            self.rows.push(RowMeta {
                file: slot,
                line_start: p.line_start,
                line_end: p.line_end,
                anchor: p.anchor.clone(),
                scale,
            });
        }
        self.files[slot as usize] = Some(FileEntry {
            rel_path: rel_path.to_string(),
            size,
            mtime_ms,
            rows,
        });
        self.by_path.insert(key(rel_path), slot);
        self.dirty = true;
    }

    pub fn remove_file(&mut self, rel_path: &str) -> bool {
        let Some(slot) = self.by_path.remove(&key(rel_path)) else {
            return false;
        };
        if let Some(f) = self.files[slot as usize].take() {
            for r in f.rows {
                self.rows[r as usize].file = DEAD;
                self.dead_rows += 1;
            }
        }
        self.free_files.push(slot);
        self.dirty = true;
        true
    }

    /// Remove every file under `rel_prefix` (a folder; `""` = everything). Returns files removed.
    pub fn remove_prefix(&mut self, rel_prefix: &str) -> usize {
        let victims: Vec<String> = self
            .files()
            .filter(|f| under_prefix(&f.rel_path, rel_prefix))
            .map(|f| f.rel_path.clone())
            .collect();
        for v in &victims {
            self.remove_file(v);
        }
        victims.len()
    }

    /// Unit-length mean of a file's passage vectors (its "topic"), if it has any.
    pub fn file_vector(&self, rel: &str) -> Option<Vec<f32>> {
        let f = self.file(rel)?;
        if f.rows.is_empty() {
            return None;
        }
        let mut acc = vec![0f32; self.dim];
        for &r in &f.rows {
            let scale = self.rows[r as usize].scale;
            for (a, q) in acc.iter_mut().zip(self.row(r as usize)) {
                *a += *q as f32 * scale;
            }
        }
        magni_embed::l2_normalize(&mut acc);
        Some(acc)
    }
}

impl VectorIndex for VolumeVectors {
    fn search_files(&self, query: &[f32], k: usize, keep: &dyn Fn(&FileEntry) -> bool) -> Vec<VectorHit> {
        if k == 0 || query.len() != self.dim {
            return Vec::new();
        }
        let allowed: Vec<bool> = self
            .files
            .iter()
            .map(|f| f.as_ref().is_some_and(|f| keep(f)))
            .collect();
        let mut best: HashMap<u32, (f32, usize)> = HashMap::new();
        for (i, r) in self.rows.iter().enumerate() {
            if r.file == DEAD || !allowed[r.file as usize] {
                continue;
            }
            let s = dot_i8(query, self.row(i)) * r.scale;
            let e = best.entry(r.file).or_insert((f32::MIN, i));
            if s > e.0 {
                *e = (s, i);
            }
        }
        let mut hits: Vec<(f32, u32, usize)> = best.into_iter().map(|(f, (s, i))| (s, f, i)).collect();
        hits.sort_by(|a, b| b.0.total_cmp(&a.0));
        hits.truncate(k);
        hits.into_iter()
            .filter_map(|(s, f, i)| {
                let fe = self.files[f as usize].as_ref()?;
                let r = &self.rows[i];
                Some(VectorHit {
                    rel_path: fe.rel_path.clone(),
                    size: fe.size,
                    mtime_ms: fe.mtime_ms,
                    similarity: s,
                    line_start: r.line_start,
                    line_end: r.line_end,
                    anchor: r.anchor.clone(),
                })
            })
            .collect()
    }
}

/// Case-insensitive "`rel` is `prefix` or inside it" (`""` matches everything).
pub fn under_prefix(rel: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    if prefix.is_empty() {
        return true;
    }
    let (r, p) = (rel.to_lowercase(), prefix.to_lowercase());
    r == p || (r.starts_with(&p) && r.as_bytes().get(p.len()) == Some(&b'/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(v: &[f32]) -> Vec<f32> {
        let mut v = v.to_vec();
        magni_embed::l2_normalize(&mut v);
        v
    }

    fn pv(v: &[f32], line: u32) -> PassageVector<'_> {
        PassageVector { line_start: line, line_end: line, anchor: None, vector: v }
    }

    #[test]
    fn quantized_search_persist_compact_and_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let vid = VolumeId("vol-test".into());
        let mut s = VolumeVectors::new(vid.clone(), "m", 4);
        let a = unit(&[1.0, 0.1, 0.0, 0.0]);
        let b = unit(&[0.0, 1.0, 0.2, 0.0]);
        let c = unit(&[0.0, 0.0, 1.0, 0.3]);
        s.upsert_file("notes/A.md", 1, 1, &[pv(&a, 1), pv(&b, 5)]);
        s.upsert_file("notes/B.md", 2, 2, &[pv(&c, 1)]);
        s.upsert_file("empty.md", 0, 0, &[]);

        let q = unit(&[0.0, 1.0, 0.0, 0.0]);
        let hits = s.search_files(&q, 10, &|_| true);
        assert_eq!(hits[0].rel_path, "notes/A.md");
        assert_eq!(hits[0].line_start, 5, "best passage per file");
        assert!((hits[0].similarity - 0.98).abs() < 0.02, "{}", hits[0].similarity);
        assert_eq!(hits.len(), 2, "files without passages never match");

        s.save(dir.path()).unwrap();
        assert!(!s.is_dirty() && s.disk_bytes() == (16 + 3 * 4) as u64);

        // Replace A (tombstones 2 rows into the delta), drop B, then compact on save.
        s.upsert_file("NOTES/a.md", 3, 3, &[pv(&c, 9)]);
        assert!(s.remove_file("notes/b.md"));
        assert_eq!(s.live_rows(), 1);
        s.save(dir.path()).unwrap();
        let back = VolumeVectors::load(dir.path(), &vid, "m", 4).unwrap().unwrap();
        assert_eq!(back.live_rows(), 1);
        assert_eq!(back.disk_bytes(), (16 + 4) as u64);
        assert_eq!(back.file("notes/a.md").unwrap().size, 3);
        assert!(back.file("empty.md").is_some(), "processed-but-empty files are remembered");
        let hits = back.search_files(&unit(&[0.0, 0.0, 1.0, 0.3]), 5, &|_| true);
        assert_eq!((hits[0].rel_path.as_str(), hits[0].line_start), ("NOTES/a.md", 9));

        // Another model's vectors are not comparable: treated as absent.
        assert!(VolumeVectors::load(dir.path(), &vid, "other", 4).unwrap().is_none());
    }

    #[test]
    fn filters_prefixes_and_file_vectors() {
        let vid = VolumeId("v".into());
        let mut s = VolumeVectors::new(vid, "m", 2);
        let x = unit(&[1.0, 0.0]);
        let y = unit(&[0.0, 1.0]);
        s.upsert_file("a/x.md", 1, 1, &[pv(&x, 1), pv(&y, 2)]);
        s.upsert_file("ab/y.md", 1, 1, &[pv(&y, 1)]);
        let fv = s.file_vector("a/x.md").unwrap();
        assert!((fv[0] - fv[1]).abs() < 0.01 && (fv[0] - 0.707).abs() < 0.01);
        let hits = s.search_files(&y, 5, &|f| f.rel_path.starts_with("ab/"));
        assert_eq!(hits.len(), 1);
        assert!(under_prefix("A/x.md", "a") && !under_prefix("ab/y.md", "a") && under_prefix("x", ""));
        assert_eq!(s.remove_prefix("a"), 1);
        assert!(s.file("a/x.md").is_none() && s.file("ab/y.md").is_some());
    }
}
