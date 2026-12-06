use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MagniConfig {
    /// Directory where volume index snapshots and metadata are persisted.
    pub data_dir: PathBuf,
    /// Optional explicit root paths to index. If empty, auto-discovers mounted volumes.
    pub roots: Vec<PathBuf>,
    /// Keep persisted indices for unplugged removable/exFAT volumes searchable.
    pub retain_offline_volumes: bool,
    /// Lowercase directory names to skip during scanning.
    pub excluded_dir_names: Vec<String>,
    /// Maximum plain-text file size (in bytes) indexed by Tier 2 content trigram engine.
    pub max_content_file_bytes: u64,
    /// Named pipe / IPC endpoint name.
    pub pipe_name: String,
}

impl Default for MagniConfig {
    fn default() -> Self {
        Self {
            data_dir: default_data_dir(),
            roots: Vec::new(),
            retain_offline_volumes: true,
            excluded_dir_names: default_excluded_dirs(),
            max_content_file_bytes: 8 * 1024 * 1024, // 8 MiB
            pipe_name: default_pipe_name(),
        }
    }
}

pub fn default_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local).join("MyMagni");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".local/share/mymagni");
    }
    PathBuf::from(".magni-data")
}

pub fn default_pipe_name() -> String {
    #[cfg(windows)]
    {
        r"\\.\pipe\mymagni-v1".to_string()
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir()
            .join("mymagni-v1.sock")
            .to_string_lossy()
            .into_owned()
    }
}

pub fn default_excluded_dirs() -> Vec<String> {
    [
        "$recycle.bin",
        "system volume information",
        "$windows.~bt",
        "$windows.~ws",
        "winsxs",
        "node_modules",
        ".git",
        "__pycache__",
        ".venv",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Fast O(1) lookup set for directory exclusion during parallel scans.
#[derive(Debug, Clone)]
pub struct IgnoreRules {
    excluded_dirs: HashSet<String>,
}

impl IgnoreRules {
    pub fn from_config(config: &MagniConfig) -> Self {
        Self {
            excluded_dirs: config
                .excluded_dir_names
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect(),
        }
    }

    pub fn default_rules() -> Self {
        Self {
            excluded_dirs: default_excluded_dirs().into_iter().collect(),
        }
    }

    pub fn should_skip_dir_name(&self, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        let lower = name.to_ascii_lowercase();
        self.excluded_dirs.contains(&lower)
    }
}
