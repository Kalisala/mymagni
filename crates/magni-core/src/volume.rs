use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};

/// Stable volume identifier decoupled from transient Windows drive letters (e.g. E:\ -> G:\).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct VolumeId(pub String);

impl VolumeId {
    pub fn from_serial(fs_tag: &str, serial: u32) -> Self {
        Self(format!("{}-{:08x}", fs_tag.to_ascii_lowercase(), serial))
    }

    pub fn from_root_path(path: &Path) -> Self {
        // Stable FNV-1a 64-bit hash of normalized path for folder-scoped or non-serial roots.
        let normalized = path
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        let mut hash: u64 = 0xcbf29ce484222325;
        for b in normalized.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        Self(format!("root-{hash:016x}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for VolumeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FilesystemKind {
    Ntfs,
    ExFat,
    Fat32,
    Refs,
    Network,
    Other,
}

impl FilesystemKind {
    pub fn from_fs_name(name: &str) -> Self {
        match name.to_ascii_uppercase().as_str() {
            "NTFS" => Self::Ntfs,
            "EXFAT" => Self::ExFat,
            "FAT32" | "FAT" => Self::Fat32,
            "REFS" => Self::Refs,
            _ => Self::Other,
        }
    }

    pub fn supports_usn_journal(self) -> bool {
        matches!(self, Self::Ntfs | Self::Refs)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ntfs => "NTFS",
            Self::ExFat => "exFAT",
            Self::Fat32 => "FAT32",
            Self::Refs => "ReFS",
            Self::Network => "Network",
            Self::Other => "Other",
        }
    }
}

impl fmt::Display for FilesystemKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriveKind {
    Fixed,
    Removable,
    Remote,
    Folder,
    Other,
}

impl fmt::Display for DriveKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Fixed => "Fixed",
            Self::Removable => "Removable",
            Self::Remote => "Network",
            Self::Folder => "Folder",
            Self::Other => "Other",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub id: VolumeId,
    pub label: String,
    pub filesystem: FilesystemKind,
    pub drive_kind: DriveKind,
    pub serial_number: Option<u32>,
    /// Current mount point (e.g., `C:\`, `E:\`, or custom folder root). `None` when unplugged/offline.
    pub mount_point: Option<PathBuf>,
    /// Last known mount point even if currently offline.
    pub last_mount_point: PathBuf,
    pub online: bool,
    pub indexed_files: u64,
    pub last_indexed_ms: i64,
}

impl VolumeInfo {
    pub fn display_name(&self) -> String {
        if !self.label.is_empty() {
            self.label.clone()
        } else if let Some(mp) = &self.mount_point {
            mp.to_string_lossy().into_owned()
        } else {
            self.last_mount_point.to_string_lossy().into_owned()
        }
    }

    /// Resolve a stored relative path into a full path using the current (or last known) mount point.
    pub fn resolve_path(&self, rel_path: &str) -> String {
        let base = self
            .mount_point
            .as_deref()
            .unwrap_or(&self.last_mount_point);
        let base_str = base.to_string_lossy();
        let trimmed_base = base_str.trim_end_matches(['\\', '/']);
        let trimmed_rel = rel_path.trim_start_matches(['\\', '/']);
        if trimmed_rel.is_empty() {
            return format!("{trimmed_base}\\");
        }
        #[cfg(windows)]
        {
            let rel_win = trimmed_rel.replace('/', "\\");
            format!("{trimmed_base}\\{rel_win}")
        }
        #[cfg(not(windows))]
        {
            let rel_unix = trimmed_rel.replace('\\', "/");
            format!("{trimmed_base}/{rel_unix}")
        }
    }
}
