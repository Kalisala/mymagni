use crate::trigram::pack_trigram;
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Maximum unique trigrams accepted from a single file before skipping (prevents minified/base64 bloat).
const MAX_UNIQUE_TRIGRAMS_PER_FILE: usize = 120_000;

/// Fast extension blacklist for files that are never plain text/source code.
pub fn is_known_binary_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "exe"
            | "dll"
            | "sys"
            | "pdb"
            | "lib"
            | "obj"
            | "o"
            | "a"
            | "so"
            | "dylib"
            | "rlib"
            | "rmeta"
            | "wasm"
            | "class"
            | "pyc"
            | "pyo"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "ico"
            | "tif"
            | "tiff"
            | "psd"
            | "mp3"
            | "wav"
            | "flac"
            | "ogg"
            | "m4a"
            | "mp4"
            | "mkv"
            | "avi"
            | "mov"
            | "webm"
            | "zip"
            | "gz"
            | "bz2"
            | "xz"
            | "zst"
            | "tar"
            | "7z"
            | "rar"
            | "cab"
            | "msi"
            | "iso"
            | "img"
            | "vhd"
            | "vhdx"
            | "vmdk"
            | "sqlite"
            | "db"
            | "mdb"
            | "ttf"
            | "otf"
            | "woff"
            | "woff2"
            | "eot"
            | "magni"
            | "ctri"
    )
}

/// Read a text file safely into UTF-8:
/// - Rejects known binary extensions & oversized files.
/// - Sniffs the first 8 KiB for NUL bytes (while transparently decoding UTF-16LE / UTF-16BE BOMs).
pub fn read_text_file(path: &Path, max_bytes: u64) -> Option<String> {
    if is_known_binary_extension(path) {
        return None;
    }

    let mut file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    if len == 0 || len > max_bytes {
        return None;
    }

    let mut buf = Vec::with_capacity(len as usize);
    file.read_to_end(&mut buf).ok()?;
    decode_text_bytes(&buf)
}

/// Decode raw bytes into UTF-8 text if they represent valid text (UTF-8 or UTF-16 BOM).
pub fn decode_text_bytes(buf: &[u8]) -> Option<String> {
    if buf.is_empty() {
        return None;
    }

    // Check UTF-16 BOMs (very common on Windows configs/logs/PowerShell output).
    if buf.len() >= 2 && buf[0] == 0xFF && buf[1] == 0xFE {
        let (cow, _, _) = encoding_rs::UTF_16LE.decode(&buf[2..]);
        return Some(cow.into_owned());
    }
    if buf.len() >= 2 && buf[0] == 0xFE && buf[1] == 0xFF {
        let (cow, _, _) = encoding_rs::UTF_16BE.decode(&buf[2..]);
        return Some(cow.into_owned());
    }

    // Strip UTF-8 BOM if present.
    let slice = if buf.len() >= 3 && buf[0] == 0xEF && buf[1] == 0xBB && buf[2] == 0xBF {
        &buf[3..]
    } else {
        buf
    };

    // Fast SIMD NUL-byte check in first 8 KiB to reject binaries immediately.
    let sniff_len = slice.len().min(8192);
    if memchr::memchr(0, &slice[..sniff_len]).is_some() {
        return None;
    }

    match std::str::from_utf8(slice) {
        Ok(s) => Some(s.to_string()),
        Err(_) => {
            // Check ratio of replacement / control chars when falling back to Windows-1252.
            let (cow, _, had_errors) = encoding_rs::WINDOWS_1252.decode(slice);
            if had_errors {
                return None;
            }
            let bad_ctrl = cow
                .bytes()
                .take(4096)
                .filter(|&b| b < 0x09 || (b > 0x0D && b < 0x20))
                .count();
            if bad_ctrl > 8 {
                return None;
            }
            Some(cow.into_owned())
        }
    }
}

use std::cell::RefCell;

// 2^24 bits = 2,097,152 bytes = 262,144 u64 words per worker thread.
// Gives O(1) exact trigram deduplication with zero sorting and minimal allocations.
const TRIGRAM_BITSET_WORDS: usize = (1 << 24) / 64;

thread_local! {
    static TRIGRAM_SEEN: RefCell<Vec<u64>> = RefCell::new(vec![0u64; TRIGRAM_BITSET_WORDS]);
}

/// Extract deduplicated ASCII-folded 3-byte trigrams from text in O(N) using a thread-local 2 MiB bitset.
/// Returns `None` if the file exceeds the pathological unique-trigram threshold.
pub fn extract_content_trigrams(text: &str) -> Option<Vec<u32>> {
    let bytes = text.as_bytes();
    if bytes.len() < 3 {
        return Some(Vec::new());
    }

    TRIGRAM_SEEN.with(|cell| {
        let mut bitset = cell.borrow_mut();
        let mut tris = Vec::with_capacity((bytes.len() / 4).clamp(64, 16_384));

        let mut b0 = bytes[0].to_ascii_lowercase();
        let mut b1 = bytes[1].to_ascii_lowercase();
        let mut exceeded = false;

        for &raw_b2 in &bytes[2..] {
            let b2 = raw_b2.to_ascii_lowercase();
            let tri = pack_trigram(b0, b1, b2);
            b0 = b1;
            b1 = b2;

            let word_idx = (tri >> 6) as usize;
            let mask = 1u64 << (tri & 63);
            let word = &mut bitset[word_idx];
            if (*word & mask) == 0 {
                *word |= mask;
                tris.push(tri);
                if tris.len() > MAX_UNIQUE_TRIGRAMS_PER_FILE {
                    exceeded = true;
                    break;
                }
            }
        }

        // O(unique) reset — only clear words touched by this file.
        for &tri in &tris {
            bitset[(tri >> 6) as usize] = 0;
        }

        if exceeded { None } else { Some(tris) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_binary_nul_bytes_and_decodes_utf16() {
        assert!(decode_text_bytes(b"hello\x00world").is_none());
        assert_eq!(decode_text_bytes(b"hello world").as_deref(), Some("hello world"));

        // UTF-16LE "Hi" with BOM
        let utf16le = [0xFF, 0xFE, b'H', 0, b'i', 0];
        assert_eq!(decode_text_bytes(&utf16le).as_deref(), Some("Hi"));
    }

    #[test]
    fn folds_ascii_case_in_trigrams() {
        let mut t1 = extract_content_trigrams("SearchEngine").unwrap();
        let mut t2 = extract_content_trigrams("searchengine").unwrap();
        t1.sort_unstable();
        t2.sort_unstable();
        assert_eq!(t1, t2);
    }
}
