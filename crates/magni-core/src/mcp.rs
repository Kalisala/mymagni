//! Shared K5 MCP allowlist types (`<data_dir>/mcp.json`) used by both the CLI and GUI.

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

/// Persisted MCP allowlist (`<data_dir>/mcp.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpConfig {
    #[serde(default)]
    pub exposed: Vec<PathBuf>,
}

pub fn mcp_config_path(data_dir: &Path) -> PathBuf {
    data_dir.join("mcp.json")
}

impl McpConfig {
    /// Add `path` to the allowlist. Returns `true` if added, `false` if already present.
    pub fn expose(&mut self, path: PathBuf) -> bool {
        let key = normalize_mcp_key(&path);
        if self.exposed.iter().any(|p| normalize_mcp_key(p) == key) {
            return false;
        }
        self.exposed.push(path);
        true
    }

    /// Remove `path` from the allowlist. Returns `true` if removed.
    pub fn unexpose(&mut self, path: &Path) -> bool {
        let key = normalize_mcp_key(path);
        let before = self.exposed.len();
        self.exposed.retain(|p| normalize_mcp_key(p) != key);
        self.exposed.len() != before
    }

    /// True if `path` itself is explicitly listed in `exposed`.
    pub fn is_directly_exposed(&self, path: &Path) -> bool {
        let key = normalize_mcp_key(path);
        self.exposed.iter().any(|p| normalize_mcp_key(p) == key)
    }

    /// True if `path` (or any ancestor of `path`) is in `exposed`.
    pub fn is_covered(&self, path: &Path) -> bool {
        let key = normalize_mcp_key(path);
        self.exposed
            .iter()
            .any(|p| mcp_path_is_under(&key, &normalize_mcp_key(p)))
    }
}

/// Strip Windows `\\?\` verbatim prefix if present.
pub fn strip_verbatim(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        p.to_path_buf()
    }
}

/// Resolve `.` and `..` lexically without hitting the filesystem (safe for offline paths).
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Resolve a path cleanly: canonicalize if it exists on disk (resolving symlinks/junctions),
/// otherwise make absolute and lexically resolve `.` / `..`.
pub fn resolve_clean_mcp_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return strip_verbatim(&canon);
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_lexical(&strip_verbatim(&abs))
}

/// Normalized comparison key: forward slashes, no trailing slash, case-folded on Windows.
pub fn normalize_mcp_key(path: &Path) -> String {
    let clean = resolve_clean_mcp_path(path);
    let mut s = clean.to_string_lossy().replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') {
        // Keep drive root like `C:/` as `C:` so `mcp_path_is_under("c:/foo", "c:")` works.
        s.pop();
    }
    if cfg!(windows) {
        s.to_lowercase()
    } else {
        s
    }
}

pub fn mcp_path_is_under(child_key: &str, root_key: &str) -> bool {
    if child_key == root_key {
        return true;
    }
    if root_key == "/" {
        return child_key.starts_with('/');
    }
    child_key
        .strip_prefix(root_key)
        .is_some_and(|rest| rest.starts_with('/'))
}
