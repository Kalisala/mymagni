use crate::volume::VolumeId;
use serde::{Deserialize, Serialize};

/// Canonical file metadata stored per volume relative to its root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRecord {
    /// Forward-slash normalized relative path under the volume root (e.g. `Users/Michael/notes.md`).
    pub rel_path: String,
    pub size: u64,
    /// Modified timestamp in Unix epoch milliseconds.
    pub mtime_ms: i64,
    pub is_dir: bool,
}

impl FileRecord {
    pub fn file_name(&self) -> &str {
        self.rel_path
            .rsplit('/')
            .next()
            .unwrap_or(self.rel_path.as_str())
    }

    pub fn extension(&self) -> Option<&str> {
        if self.is_dir {
            return None;
        }
        let name = self.file_name();
        let dot = name.rfind('.')?;
        if dot == 0 || dot + 1 >= name.len() {
            return None;
        }
        Some(&name[dot + 1..])
    }
}

/// Single line within a content match context hunk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextLine {
    /// 1-based line number in the file.
    pub line_number: u64,
    pub text: String,
    pub is_match: bool,
    /// Byte highlight ranges `(start, end)` within `text` for matched spans.
    pub match_ranges: Vec<(usize, usize)>,
}

/// Contiguous block of matching + surrounding context lines (separated by `--` in CLI/UI).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextHunk {
    pub lines: Vec<ContextLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub volume_id: VolumeId,
    pub volume_label: String,
    pub online: bool,
    pub full_path: String,
    pub rel_path: String,
    pub file_name: String,
    pub size: u64,
    pub mtime_ms: i64,
    pub is_dir: bool,
    pub score: f32,
    /// Byte highlight ranges inside `file_name` (for filename mode).
    pub name_highlights: Vec<(usize, usize)>,
    /// Total matched lines found in this file (content/regex mode).
    pub match_count: usize,
    /// Context snippet hunks (populated in content/regex/hybrid mode).
    pub context_hunks: Vec<ContextHunk>,
    /// K4: best semantically matching passage (hybrid mode only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<crate::semantic::SemanticMatch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResponse {
    pub query: String,
    pub hits: Vec<SearchHit>,
    pub total_candidates: usize,
    pub elapsed_us: u64,
    pub offline_volumes_searched: usize,
}

/// K5: a cited line range read from an indexed document (plain text or cached rich-doc extraction).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChunkReadResult {
    pub full_path: String,
    pub rel_path: String,
    /// 1-based inclusive first line returned (0 if the document is empty).
    pub line_start: u32,
    /// 1-based inclusive last line returned (0 if the document is empty).
    pub line_end: u32,
    pub total_lines: u32,
    /// Nearest preceding `[Page N]`, `[Sheet: X]`, `[Slide N]` or Markdown heading anchor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
    pub has_more: bool,
    pub text: String,
}
