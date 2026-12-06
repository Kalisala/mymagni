use crate::partition::VolumePartition;
use anyhow::{Context, Result, bail};
use magni_core::{FileRecord, VolumeId, VolumeInfo};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{BufReader, BufWriter};
use std::path::{Path, PathBuf};

const SNAPSHOT_MAGIC: u32 = 0x4D47_4E31; // "MGN1"
const SNAPSHOT_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct VolumeSnapshot {
    magic: u32,
    version: u32,
    info: VolumeInfo,
    records: Vec<FileRecord>,
}

pub fn volumes_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("volumes")
}

pub fn snapshot_path(data_dir: &Path, volume_id: &VolumeId) -> PathBuf {
    let safe_name: String = volume_id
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
    volumes_dir(data_dir).join(format!("{safe_name}.magni"))
}

pub fn save_partition(data_dir: &Path, partition: &VolumePartition) -> Result<PathBuf> {
    let dir = volumes_dir(data_dir);
    fs::create_dir_all(&dir)?;

    let target = snapshot_path(data_dir, &partition.info.id);
    let tmp = target.with_extension("magni.tmp");

    let snap = VolumeSnapshot {
        magic: SNAPSHOT_MAGIC,
        version: SNAPSHOT_VERSION,
        info: partition.info.clone(),
        records: partition.export_records(),
    };

    {
        let file = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let mut writer = BufWriter::new(file);
        bincode::serialize_into(&mut writer, &snap)?;
    }

    // Atomic replace on same filesystem
    if target.exists() {
        let _ = fs::remove_file(&target);
    }
    fs::rename(&tmp, &target)?;
    Ok(target)
}

pub fn load_partition(path: &Path) -> Result<VolumePartition> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let reader = BufReader::new(file);
    let snap: VolumeSnapshot = bincode::deserialize_from(reader)?;
    if snap.magic != SNAPSHOT_MAGIC || snap.version != SNAPSHOT_VERSION {
        bail!(
            "unsupported snapshot header in {} (magic={:#x}, version={})",
            path.display(),
            snap.magic,
            snap.version
        );
    }
    let mut info = snap.info;
    // Loaded partitions start offline until reconciled with currently mounted volumes.
    info.online = false;
    info.mount_point = None;
    Ok(VolumePartition::from_records(info, snap.records))
}

pub fn load_all_partitions(data_dir: &Path) -> Result<Vec<VolumePartition>> {
    let dir = volumes_dir(data_dir);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(&dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) == Some("magni") {
            match load_partition(&path) {
                Ok(part) => out.push(part),
                Err(err) => {
                    tracing::warn!(path = %path.display(), error = %err, "skipping corrupt volume snapshot");
                }
            }
        }
    }
    Ok(out)
}
