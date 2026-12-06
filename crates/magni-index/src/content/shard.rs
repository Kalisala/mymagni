use anyhow::{Context, Result, bail};
use memmap2::Mmap;
use roaring::RoaringBitmap;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

const SHARD_MAGIC: &[u8; 4] = b"MGC1";
const SHARD_VERSION: u32 = 1;
const HEADER_LEN: usize = 32;
const DIR_ENTRY_LEN: usize = 16;

/// Immutable, memory-mapped Tier 2 trigram posting shard (`.ctri`).
/// Binary layout:
///   [0..32]            Header (magic, version, trigram_count, reserved, dir_offset, doc_count)
///   [32..dir_offset]   Concatenated serialized `RoaringBitmap` posting lists
///   [dir_offset..EOF]  Sorted 16-byte directory entries `(trigram: u32, offset: u64, len: u32)`
pub struct MmapContentShard {
    pub id: u64,
    pub path: PathBuf,
    mmap: Mmap,
    trigram_count: usize,
    dir_offset: usize,
    pub doc_count: u64,
}

impl MmapContentShard {
    /// Write postings atomically to a `.ctri` shard file and return an opened mmap handle.
    pub fn write(
        id: u64,
        path: PathBuf,
        postings: &BTreeMap<u32, RoaringBitmap>,
        doc_count: u64,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let tmp_path = path.with_extension("ctri.tmp");
        {
            let file = File::create(&tmp_path)
                .with_context(|| format!("creating temp shard {}", tmp_path.display()))?;
            let mut writer = BufWriter::with_capacity(256 * 1024, file);

            // Placeholder header (written again at the end once dir_offset is known).
            writer.write_all(&[0u8; HEADER_LEN])?;

            let mut dir_entries: Vec<(u32, u64, u32)> = Vec::with_capacity(postings.len());
            let mut cursor: u64 = HEADER_LEN as u64;
            let mut bitmap_buf: Vec<u8> = Vec::with_capacity(4096);

            for (&trigram, bm) in postings {
                if bm.is_empty() {
                    continue;
                }
                bitmap_buf.clear();
                bm.serialize_into(&mut bitmap_buf)?;
                let len = bitmap_buf.len() as u32;
                writer.write_all(&bitmap_buf)?;
                dir_entries.push((trigram, cursor, len));
                cursor += len as u64;
            }

            let dir_offset = cursor;
            for (tri, off, len) in &dir_entries {
                writer.write_all(&tri.to_le_bytes())?;
                writer.write_all(&off.to_le_bytes())?;
                writer.write_all(&len.to_le_bytes())?;
            }
            writer.flush()?;

            // Seek back to write final header.
            use std::io::{Seek, SeekFrom};
            let mut file = writer.into_inner()?;
            file.seek(SeekFrom::Start(0))?;
            let mut header = [0u8; HEADER_LEN];
            header[0..4].copy_from_slice(SHARD_MAGIC);
            header[4..8].copy_from_slice(&SHARD_VERSION.to_le_bytes());
            header[8..12].copy_from_slice(&(dir_entries.len() as u32).to_le_bytes());
            header[12..16].copy_from_slice(&0u32.to_le_bytes());
            header[16..24].copy_from_slice(&dir_offset.to_le_bytes());
            header[24..32].copy_from_slice(&doc_count.to_le_bytes());
            file.write_all(&header)?;
            file.sync_all()?;
        }

        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        fs::rename(&tmp_path, &path)?;
        Self::open(id, path)
    }

    /// High-throughput shard writer from a sorted slice of `(trigram, ascending_doc_ids)`.
    /// Avoids building hundreds of thousands of `RoaringBitmap`s in RAM simultaneously.
    pub fn write_from_sorted_lists(
        id: u64,
        path: PathBuf,
        postings: &[(u32, Vec<u32>)],
        doc_count: u64,
    ) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let tmp_path = path.with_extension("ctri.tmp");
        {
            let file = File::create(&tmp_path)
                .with_context(|| format!("creating temp shard {}", tmp_path.display()))?;
            let mut writer = BufWriter::with_capacity(512 * 1024, file);
            writer.write_all(&[0u8; HEADER_LEN])?;

            let mut dir_entries: Vec<(u32, u64, u32)> = Vec::with_capacity(postings.len());
            let mut cursor: u64 = HEADER_LEN as u64;
            let mut bitmap_buf: Vec<u8> = Vec::with_capacity(4096);

            for (trigram, doc_ids) in postings {
                if doc_ids.is_empty() {
                    continue;
                }
                let bm = RoaringBitmap::from_sorted_iter(doc_ids.iter().copied())
                    .unwrap_or_else(|_| doc_ids.iter().copied().collect());
                bitmap_buf.clear();
                bm.serialize_into(&mut bitmap_buf)?;
                let len = bitmap_buf.len() as u32;
                writer.write_all(&bitmap_buf)?;
                dir_entries.push((*trigram, cursor, len));
                cursor += len as u64;
            }

            let dir_offset = cursor;
            for (tri, off, len) in &dir_entries {
                writer.write_all(&tri.to_le_bytes())?;
                writer.write_all(&off.to_le_bytes())?;
                writer.write_all(&len.to_le_bytes())?;
            }
            writer.flush()?;

            use std::io::{Seek, SeekFrom};
            let mut file = writer.into_inner()?;
            file.seek(SeekFrom::Start(0))?;
            let mut header = [0u8; HEADER_LEN];
            header[0..4].copy_from_slice(SHARD_MAGIC);
            header[4..8].copy_from_slice(&SHARD_VERSION.to_le_bytes());
            header[8..12].copy_from_slice(&(dir_entries.len() as u32).to_le_bytes());
            header[12..16].copy_from_slice(&0u32.to_le_bytes());
            header[16..24].copy_from_slice(&dir_offset.to_le_bytes());
            header[24..32].copy_from_slice(&doc_count.to_le_bytes());
            file.write_all(&header)?;
            file.sync_all()?;
        }

        if path.exists() {
            let _ = fs::remove_file(&path);
        }
        fs::rename(&tmp_path, &path)?;
        Self::open(id, path)
    }

    pub fn open(id: u64, path: PathBuf) -> Result<Self> {
        let file = File::open(&path).with_context(|| format!("opening shard {}", path.display()))?;
        // Safety: shard files are immutable once renamed into place; handles are dropped before deletion.
        let mmap = unsafe { Mmap::map(&file)? };
        if mmap.len() < HEADER_LEN {
            bail!("corrupt content shard (too short): {}", path.display());
        }
        if &mmap[0..4] != SHARD_MAGIC {
            bail!("invalid shard magic in {}", path.display());
        }
        let version = u32::from_le_bytes(mmap[4..8].try_into().unwrap());
        if version != SHARD_VERSION {
            bail!("unsupported shard version {version} in {}", path.display());
        }
        let trigram_count = u32::from_le_bytes(mmap[8..12].try_into().unwrap()) as usize;
        let dir_offset = u64::from_le_bytes(mmap[16..24].try_into().unwrap()) as usize;
        let doc_count = u64::from_le_bytes(mmap[24..32].try_into().unwrap());

        let expected_end = dir_offset
            .checked_add(trigram_count.saturating_mul(DIR_ENTRY_LEN))
            .ok_or_else(|| anyhow::anyhow!("shard directory overflow"))?;
        if expected_end > mmap.len() {
            bail!("truncated shard directory in {}", path.display());
        }

        Ok(Self {
            id,
            path,
            mmap,
            trigram_count,
            dir_offset,
            doc_count,
        })
    }

    pub fn byte_len(&self) -> u64 {
        self.mmap.len() as u64
    }

    pub fn trigram_count(&self) -> usize {
        self.trigram_count
    }

    /// O(log T) zero-copy binary search in the mmap'd directory + targeted RoaringBitmap decode.
    pub fn lookup(&self, trigram: u32) -> Option<RoaringBitmap> {
        if self.trigram_count == 0 {
            return None;
        }
        let dir = &self.mmap[self.dir_offset..self.dir_offset + self.trigram_count * DIR_ENTRY_LEN];
        let mut lo = 0usize;
        let mut hi = self.trigram_count;

        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let base = mid * DIR_ENTRY_LEN;
            let mid_tri = u32::from_le_bytes(dir[base..base + 4].try_into().unwrap());
            match mid_tri.cmp(&trigram) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => {
                    let off = u64::from_le_bytes(dir[base + 4..base + 12].try_into().unwrap())
                        as usize;
                    let len = u32::from_le_bytes(dir[base + 12..base + 16].try_into().unwrap())
                        as usize;
                    let slice = self.mmap.get(off..off + len)?;
                    return RoaringBitmap::deserialize_unchecked_from(slice).ok();
                }
            }
        }
        None
    }

    /// Stream every `(trigram, RoaringBitmap)` in this shard (used during LSM compaction).
    pub fn iter_postings(&self) -> impl Iterator<Item = (u32, RoaringBitmap)> + '_ {
        let dir = &self.mmap[self.dir_offset..self.dir_offset + self.trigram_count * DIR_ENTRY_LEN];
        (0..self.trigram_count).filter_map(move |idx| {
            let base = idx * DIR_ENTRY_LEN;
            let tri = u32::from_le_bytes(dir[base..base + 4].try_into().unwrap());
            let off = u64::from_le_bytes(dir[base + 4..base + 12].try_into().unwrap()) as usize;
            let len = u32::from_le_bytes(dir[base + 12..base + 16].try_into().unwrap()) as usize;
            let slice = self.mmap.get(off..off + len)?;
            let bm = RoaringBitmap::deserialize_unchecked_from(slice).ok()?;
            Some((tri, bm))
        })
    }

    pub fn shard_file_path(volume_dir: &Path, shard_id: u64) -> PathBuf {
        volume_dir.join(format!("shard-{shard_id:06}.ctri"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trigram::pack_trigram;

    #[test]
    fn roundtrips_mmap_shard_and_binary_search() {
        let dir = std::env::temp_dir().join(format!(
            "mymagni-shard-test-{}",
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let path = MmapContentShard::shard_file_path(&dir, 1);

        let mut postings = BTreeMap::new();
        let mut bm1 = RoaringBitmap::new();
        bm1.insert(10);
        bm1.insert(42);
        let mut bm2 = RoaringBitmap::new();
        bm2.insert(42);
        bm2.insert(99);

        let t1 = pack_trigram(b'a', b'b', b'c');
        let t2 = pack_trigram(b'x', b'y', b'z');
        postings.insert(t1, bm1.clone());
        postings.insert(t2, bm2.clone());

        let shard = MmapContentShard::write(1, path, &postings, 3).unwrap();
        assert_eq!(shard.trigram_count(), 2);
        assert_eq!(shard.doc_count, 3);
        assert_eq!(shard.lookup(t1).unwrap(), bm1);
        assert_eq!(shard.lookup(t2).unwrap(), bm2);
        assert!(shard.lookup(pack_trigram(b'm', b'n', b'o')).is_none());

        drop(shard);
        let _ = fs::remove_dir_all(&dir);
    }
}
