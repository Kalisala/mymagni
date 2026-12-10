//! Lossless JSON export/import format — the canonical serialization of the schema in
//! [`crate::store`], used for backups and for moving between storage backends.

use magni_proto::{FileNote, Highlight, SavedSearch};
use serde::{Deserialize, Serialize};

pub const EXPORT_FORMAT: &str = "mymagni-annotations";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportDoc {
    pub format: String,
    pub schema_version: u32,
    pub exported_ms: i64,
    pub files: Vec<ExportFile>,
    pub saved_searches: Vec<SavedSearch>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportFile {
    pub volume_id: String,
    pub rel_path: String,
    #[serde(default)]
    pub content_hash: Option<String>,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub mtime_ms: i64,
    #[serde(default)]
    pub missing_since_ms: Option<i64>,
    #[serde(default)]
    pub created_ms: i64,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub note: Option<FileNote>,
    #[serde(default)]
    pub highlights: Vec<Highlight>,
}
