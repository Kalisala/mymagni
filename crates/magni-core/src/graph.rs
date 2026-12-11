//! K7: Knowledge Map graph types (auto-labeled documents, topic hubs, and content connections).

use crate::volume::VolumeId;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphNodeKind {
    /// Markdown, PDF, DOCX, XLSX, PPTX, TXT, etc.
    Document,
    /// Source code / configuration file.
    Code,
    /// Auto-extracted topic or user/frontmatter `#tag` hub node.
    Topic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphEdgeKind {
    /// Explicit `[[wikilink]]` or `[md](link)` (K1).
    Link,
    /// File belongs to an auto-extracted topic or manual/frontmatter `#tag` hub.
    Tag,
    /// Content-to-content similarity (K4 embeddings, or TF-IDF cosine fallback).
    Similar,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: u32,
    pub kind: GraphNodeKind,
    /// Display name (note title / filename / `#topic`).
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub full_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_id: Option<VolumeId>,
    /// Community / constellation ID for cohesive map coloring.
    pub cluster: u32,
    /// Number of incident edges (scales hub radius).
    pub degree: u32,
    #[serde(default)]
    pub auto_labels: Vec<String>,
    #[serde(default)]
    pub manual_tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// True if labels were refined by an LLM (K6).
    #[serde(default)]
    pub ai_refined: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphEdge {
    pub source: u32,
    pub target: u32,
    pub kind: GraphEdgeKind,
    /// Strength in `0.0..=1.0` (1.0 for explicit links, cosine similarity for `Similar`).
    pub weight: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnowledgeMapOptions {
    /// Optional folder/collection scope (defaults to all indexed folders).
    #[serde(default)]
    pub scope: Option<PathBuf>,
    #[serde(default = "yes")]
    pub include_links: bool,
    #[serde(default = "yes")]
    pub include_topics: bool,
    #[serde(default = "yes")]
    pub include_similar: bool,
    #[serde(default = "yes")]
    pub include_orphans: bool,
    /// Minimum cosine similarity for `Similar` edges (auto-tuned per backend when `None`).
    #[serde(default)]
    pub min_similarity: Option<f32>,
    #[serde(default = "default_max_nodes")]
    pub max_nodes: usize,
    /// Force re-extracting auto-labels even for cached files.
    #[serde(default)]
    pub rebuild_labels: bool,
}

fn yes() -> bool {
    true
}

fn default_max_nodes() -> usize {
    800
}

impl Default for KnowledgeMapOptions {
    fn default() -> Self {
        Self {
            scope: None,
            include_links: true,
            include_topics: true,
            include_similar: true,
            include_orphans: true,
            min_similarity: None,
            max_nodes: default_max_nodes(),
            rebuild_labels: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KnowledgeMapStats {
    pub total_files: usize,
    pub auto_labeled_files: usize,
    pub topic_nodes: usize,
    pub link_edges: usize,
    pub tag_edges: usize,
    pub similar_edges: usize,
    /// True when K4 semantic vectors contributed similarity edges (else TF-IDF fallback).
    pub used_semantic_vectors: bool,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KnowledgeMapResponse {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub stats: KnowledgeMapStats,
}
