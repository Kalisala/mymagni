//! K3 sidecar annotations: user tags, file notes, highlights and saved searches that MyMagni keeps
//! *beside* files (never inside them). Wire types shared by `magni-annot`, `magnid` and clients.

use serde::{Deserialize, Serialize};

/// Everything MyMagni knows about one file's annotations.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileAnnotations {
    /// Current absolute path (empty if the file's volume is not indexed).
    pub full_path: String,
    pub volume_id: String,
    /// Forward-slash path relative to the volume root.
    pub rel_path: String,
    /// Tags the user attached in MyMagni (sidecar, editable).
    pub tags: Vec<String>,
    /// Tags read from the file itself (YAML frontmatter / inline `#tags`), read-only here.
    #[serde(default)]
    pub file_tags: Vec<String>,
    pub note: Option<FileNote>,
    pub highlights: Vec<Highlight>,
    /// The annotated file disappeared and has not been re-found (by path or content hash) yet.
    #[serde(default)]
    pub missing: bool,
}

impl FileAnnotations {
    /// User tags followed by file tags, de-duplicated case-insensitively.
    pub fn all_tags(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        self.tags
            .iter()
            .chain(self.file_tags.iter())
            .filter(|t| seen.insert(t.to_lowercase()))
            .cloned()
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.tags.is_empty() && self.note.is_none() && self.highlights.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileNote {
    pub body: String,
    pub updated_ms: i64,
}

/// A highlighted passage, anchored W3C-annotation style: a text-quote selector (`quote` with
/// surrounding `prefix` / `suffix`) that survives edits, plus an optional position hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Highlight {
    pub id: i64,
    pub quote: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub suffix: String,
    /// Character offsets into the extracted text at creation time (a hint, not authoritative).
    #[serde(default)]
    pub start: Option<u64>,
    #[serde(default)]
    pub end: Option<u64>,
    /// 1-based page / slide for paginated documents.
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
    pub created_ms: i64,
}

/// A highlight before the store has assigned it an id / timestamp.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HighlightInput {
    pub quote: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub suffix: String,
    #[serde(default)]
    pub start: Option<u64>,
    #[serde(default)]
    pub end: Option<u64>,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
}

/// A named query ("smart collection"). `mode` uses the search modes' wire names
/// (`filename`, `content`, `regex`, `hybrid`); `scope` is an `in:` path filter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedSearch {
    pub name: String,
    pub query: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    pub created_ms: i64,
    pub updated_ms: i64,
}

/// How `ImportAnnotations` combines a JSON export with existing data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ImportMode {
    /// Union tags, keep existing notes, add highlights not already present, upsert saved searches.
    #[default]
    Merge,
    /// Wipe everything first, then load the export exactly.
    Replace,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportStats {
    pub files: u64,
    pub tags: u64,
    pub notes: u64,
    pub highlights: u64,
    pub saved_searches: u64,
}
