//! Content identity used to re-find annotated files after a move or rename.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Files up to this size are hashed in full; larger ones are sampled.
pub const FULL_HASH_MAX: u64 = 64 * 1024 * 1024;
const SAMPLE: u64 = 1024 * 1024;

/// `b3:<hex>` — blake3 of the whole file, or for files over [`FULL_HASH_MAX`]
/// `b3s:<hex>` — blake3 of (length, first / middle / last MiB). The sampled form keeps tagging a
/// multi-GB video instant; a false match additionally requires an identical size.
pub fn content_hash(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut hasher = blake3::Hasher::new();
    if len <= FULL_HASH_MAX {
        hasher.update_reader(&mut file)?;
        return Ok(format!("b3:{}", hasher.finalize().to_hex()));
    }
    hasher.update(&len.to_le_bytes());
    let mut buf = vec![0u8; SAMPLE as usize];
    for offset in [0, len / 2 - SAMPLE / 2, len - SAMPLE] {
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut buf)?;
        hasher.update(&buf);
    }
    Ok(format!("b3s:{}", hasher.finalize().to_hex()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_content_same_hash() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        std::fs::write(&a, "hello").unwrap();
        std::fs::write(&b, "hello").unwrap();
        let ha = content_hash(&a).unwrap();
        assert!(ha.starts_with("b3:"));
        assert_eq!(ha, content_hash(&b).unwrap());
        std::fs::write(&b, "hellp").unwrap();
        assert_ne!(ha, content_hash(&b).unwrap());
    }
}
