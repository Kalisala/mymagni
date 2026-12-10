//! K1 link graph: Markdown link/tag/alias extraction and per-collection resolution.

pub mod index;
pub mod parse;

pub use index::{VolumeLinkIndex, detect_collections};
pub use parse::{ParsedNote, is_note_path, parse_note};

use anyhow::{Context, Result, bail};
use index::{LINKS_MAGIC, LINKS_VERSION, LinkSnapshot};
use magni_core::VolumeId;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read};
use std::path::{Path, PathBuf};

/// Notes larger than this are tracked as files but not parsed for links.
pub const MAX_NOTE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LinkBatchStats {
    pub collections: usize,
    pub notes: usize,
    pub parsed: usize,
    pub elapsed_ms: u64,
}

pub fn links_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("links")
}

pub fn links_path(data_dir: &Path, volume_id: &VolumeId) -> PathBuf {
    let safe: String = volume_id
        .as_str()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    links_dir(data_dir).join(format!("{safe}.links"))
}

pub fn save_links(data_dir: &Path, idx: &VolumeLinkIndex) -> Result<()> {
    fs::create_dir_all(links_dir(data_dir))?;
    let target = links_path(data_dir, &idx.volume_id);
    let tmp = target.with_extension("links.tmp");
    {
        let file = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        bincode::serialize_into(BufWriter::new(file), &idx.to_snapshot())?;
    }
    if target.exists() {
        let _ = fs::remove_file(&target);
    }
    fs::rename(&tmp, &target)?;
    Ok(())
}

pub fn load_links(data_dir: &Path, volume_id: &VolumeId) -> Result<Option<VolumeLinkIndex>> {
    let path = links_path(data_dir, volume_id);
    if !path.exists() {
        return Ok(None);
    }
    let file = File::open(&path)?;
    let snap: LinkSnapshot = bincode::deserialize_from(BufReader::new(file))?;
    if snap.magic != LINKS_MAGIC || snap.version != LINKS_VERSION {
        bail!("unsupported link snapshot {}", path.display());
    }
    Ok(Some(VolumeLinkIndex::from_snapshot(volume_id.clone(), snap)))
}

/// Read and parse a note from disk. Returns None if it cannot be read (locked, vanished, too big).
pub fn read_and_parse(full_path: &Path) -> Option<ParsedNote> {
    let mut file = File::open(full_path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > MAX_NOTE_BYTES {
        return Some(ParsedNote::default());
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.read_to_end(&mut bytes).ok()?;
    Some(parse_note(&decode_text(&bytes)))
}

fn decode_text(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let (s, _) = encoding_rs::UTF_16LE.decode_with_bom_removal(bytes);
        return s.into_owned();
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let (s, _) = encoding_rs::UTF_16BE.decode_with_bom_removal(bytes);
        return s.into_owned();
    }
    String::from_utf8_lossy(bytes).into_owned()
}
