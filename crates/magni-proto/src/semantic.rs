//! K4 semantic search types: related notes, semantic match details and engine status.

use serde::{Deserialize, Serialize};

/// Why an item is related to the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelatedReason {
    /// Close in meaning (embedding similarity).
    Similar,
    /// The source links to this file.
    LinksTo,
    /// This file links to the source.
    LinkedFrom,
}

/// One related file, with the passage that made it similar (when `Similar`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelatedItem {
    pub full_path: String,
    pub rel_path: String,
    /// Fused rank score; higher is more related. Only meaningful for ordering.
    pub score: f32,
    /// Cosine similarity of the best matching passage, if semantically similar.
    #[serde(default)]
    pub similarity: Option<f32>,
    pub reasons: Vec<RelatedReason>,
    /// 1-based first line of the best matching passage (or of the link).
    #[serde(default)]
    pub line: Option<u32>,
    /// `Page 3`, `Sheet: Q1`, `Slide 2` or the Markdown heading of the passage.
    #[serde(default)]
    pub anchor: Option<String>,
    /// Short excerpt of the passage.
    #[serde(default)]
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RelatedResponse {
    pub items: Vec<RelatedItem>,
    /// False when semantic search is off, not set up for this folder, or the model is missing;
    /// link neighbours are still returned.
    pub semantic_available: bool,
}

/// Semantic match details attached to a hybrid search hit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticMatch {
    /// Cosine similarity of the best passage.
    pub similarity: f32,
    pub line_start: u32,
    pub line_end: u32,
    #[serde(default)]
    pub anchor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum ModelState {
    /// Model or ONNX Runtime not downloaded yet.
    Missing,
    Downloading { done: u64, total: u64 },
    /// On disk, not loaded (no RAM used).
    Ready,
    /// Loaded in memory.
    Loaded,
    Failed { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticRoot {
    pub path: String,
    pub files: u64,
    pub chunks: u64,
    /// Files waiting to be embedded.
    pub pending: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticStatus {
    pub model_id: String,
    pub model: ModelState,
    pub roots: Vec<SemanticRoot>,
    pub total_chunks: u64,
    /// Bytes of vector data on disk (memory-mapped, not resident).
    pub vector_bytes: u64,
    /// Indexing paused because the machine runs on battery.
    pub paused_on_battery: bool,
}
