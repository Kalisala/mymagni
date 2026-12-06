use anyhow::{Context, Result};
use magni_core::VolumeId;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const CACHE_VERSION: u32 = 1;
const ZSTD_LEVEL: i32 = 3;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TextCacheStats {
    pub cached_docs: usize,
    pub disk_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    doc_id: u32,
    offset: u64,
    comp_len: u32,
    size: u64,
    mtime_ms: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct CacheManifest {
    version: u32,
    entries: Vec<CacheEntry>,
}

/// Per-volume zstd-compressed extracted-text pack (`texts.pack` + `cache_manifest.json`).
/// Enables instant `<1 ms` context-line extraction for PDF/DOCX/XLSX/PPTX files without re-parsing
/// binary documents — AND works even when an exFAT/removable drive is unplugged/offline!
pub struct TextCache {
    dir: PathBuf,
    pack_path: PathBuf,
    manifest_path: PathBuf,
    entries: HashMap<u32, CacheEntry>,
    pack_len: u64,
}

impl TextCache {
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
        data_dir.join("cache").join(safe)
    }

    pub fn open_or_create(data_dir: &Path, volume_id: &VolumeId) -> Result<Self> {
        let dir = Self::volume_dir(data_dir, volume_id);
        let pack_path = dir.join("texts.pack");
        let manifest_path = dir.join("cache_manifest.json");

        if !manifest_path.exists() || !pack_path.exists() {
            return Ok(Self {
                dir,
                pack_path,
                manifest_path,
                entries: HashMap::new(),
                pack_len: 0,
            });
        }

        let raw = fs::read_to_string(&manifest_path)
            .with_context(|| format!("reading {}", manifest_path.display()))?;
        let manifest: CacheManifest = serde_json::from_str(&raw)
            .with_context(|| format!("parsing {}", manifest_path.display()))?;

        let pack_len = fs::metadata(&pack_path).map(|m| m.len()).unwrap_or(0);
        let mut entries = HashMap::with_capacity(manifest.entries.len());
        for e in manifest.entries {
            if e.offset + (e.comp_len as u64) <= pack_len {
                entries.insert(e.doc_id, e);
            }
        }

        Ok(Self {
            dir,
            pack_path,
            manifest_path,
            entries,
            pack_len,
        })
    }

    pub fn stats(&self) -> TextCacheStats {
        TextCacheStats {
            cached_docs: self.entries.len(),
            disk_bytes: self.pack_len,
        }
    }

    /// Append a batch of `(doc_id, size, mtime_ms, text)` entries into `texts.pack` and persist manifest.
    pub fn put_batch(&mut self, items: &[(u32, u64, i64, String)]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        fs::create_dir_all(&self.dir)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.pack_path)
            .with_context(|| format!("opening {}", self.pack_path.display()))?;

        let mut offset = file.metadata()?.len();
        for (doc_id, size, mtime_ms, text) in items {
            let compressed = zstd::bulk::compress(text.as_bytes(), ZSTD_LEVEL)?;
            file.write_all(&compressed)?;
            let comp_len = compressed.len() as u32;
            self.entries.insert(
                *doc_id,
                CacheEntry {
                    doc_id: *doc_id,
                    offset,
                    comp_len,
                    size: *size,
                    mtime_ms: *mtime_ms,
                },
            );
            offset += comp_len as u64;
        }
        file.flush()?;
        self.pack_len = offset;
        self.save_manifest()
    }

    pub fn put_one(&mut self, doc_id: u32, size: u64, mtime_ms: i64, text: &str) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.pack_path)?;
        let offset = file.metadata()?.len();
        let compressed = zstd::bulk::compress(text.as_bytes(), ZSTD_LEVEL)?;
        file.write_all(&compressed)?;
        file.flush()?;

        let comp_len = compressed.len() as u32;
        self.entries.insert(
            doc_id,
            CacheEntry {
                doc_id,
                offset,
                comp_len,
                size,
                mtime_ms,
            },
        );
        self.pack_len = offset + comp_len as u64;
        self.save_manifest()
    }

    pub fn remove(&mut self, doc_id: u32) {
        self.entries.remove(&doc_id);
    }

    /// Thread-safe read & zstd decompression of a cached document's extracted text.
    /// Verifies `(size, mtime_ms)` so stale cached text is never returned.
    pub fn get(&self, doc_id: u32, size: u64, mtime_ms: i64) -> Option<String> {
        let entry = self.entries.get(&doc_id)?;
        if entry.size != size || entry.mtime_ms != mtime_ms {
            return None;
        }
        let mut file = File::open(&self.pack_path).ok()?;
        file.seek(SeekFrom::Start(entry.offset)).ok()?;
        let mut comp = vec![0u8; entry.comp_len as usize];
        file.read_exact(&mut comp).ok()?;
        let raw = zstd::stream::decode_all(&comp[..]).ok()?;
        String::from_utf8(raw).ok()
    }

    /// Compact `texts.pack` by copying only entries belonging to `live_doc_ids`.
    pub fn compact(&mut self, live_doc_ids: &HashSet<u32>) -> Result<()> {
        self.entries.retain(|id, _| live_doc_ids.contains(id));
        if self.entries.is_empty() {
            let _ = fs::remove_file(&self.pack_path);
            let _ = fs::remove_file(&self.manifest_path);
            self.pack_len = 0;
            return Ok(());
        }
        if !self.pack_path.exists() {
            return Ok(());
        }

        let tmp_pack = self.pack_path.with_extension("pack.tmp");
        let mut src = File::open(&self.pack_path)?;
        let mut dst = File::create(&tmp_pack)?;
        let mut new_entries = HashMap::with_capacity(self.entries.len());
        let mut new_offset = 0u64;

        for (&doc_id, entry) in &self.entries {
            src.seek(SeekFrom::Start(entry.offset))?;
            let mut buf = vec![0u8; entry.comp_len as usize];
            src.read_exact(&mut buf)?;
            dst.write_all(&buf)?;
            new_entries.insert(
                doc_id,
                CacheEntry {
                    doc_id,
                    offset: new_offset,
                    comp_len: entry.comp_len,
                    size: entry.size,
                    mtime_ms: entry.mtime_ms,
                },
            );
            new_offset += entry.comp_len as u64;
        }
        dst.flush()?;
        drop(src);
        drop(dst);

        if self.pack_path.exists() {
            let _ = fs::remove_file(&self.pack_path);
        }
        fs::rename(&tmp_pack, &self.pack_path)?;

        self.entries = new_entries;
        self.pack_len = new_offset;
        self.save_manifest()
    }

    pub fn save_manifest(&self) -> Result<()> {
        fs::create_dir_all(&self.dir)?;
        let manifest = CacheManifest {
            version: CACHE_VERSION,
            entries: self.entries.values().cloned().collect(),
        };
        let tmp = self.manifest_path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec(&manifest)?)?;
        if self.manifest_path.exists() {
            let _ = fs::remove_file(&self.manifest_path);
        }
        fs::rename(&tmp, &self.manifest_path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_and_compacts_zstd_text_cache() {
        let dir = std::env::temp_dir().join(format!("mymagni-cache-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let vid = VolumeId("exfat-aabbccdd".into());

        let mut cache = TextCache::open_or_create(&dir, &vid).unwrap();
        cache
            .put_batch(&[
                (1, 500, 1000, "[Page 1]\nHello PDF World\n".into()),
                (2, 600, 2000, "[Sheet: Q1]\nRevenue\t99000\n".into()),
            ])
            .unwrap();

        assert_eq!(
            cache.get(1, 500, 1000).as_deref(),
            Some("[Page 1]\nHello PDF World\n")
        );
        // Mismatched mtime returns None
        assert!(cache.get(1, 500, 9999).is_none());

        // Reopen from disk and compact keeping only doc 2
        let mut cache2 = TextCache::open_or_create(&dir, &vid).unwrap();
        let mut live = HashSet::new();
        live.insert(2u32);
        cache2.compact(&live).unwrap();
        assert!(cache2.get(1, 500, 1000).is_none());
        assert_eq!(
            cache2.get(2, 600, 2000).as_deref(),
            Some("[Sheet: Q1]\nRevenue\t99000\n")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
