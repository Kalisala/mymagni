pub mod config;
pub mod file;
pub mod graph;
pub mod mcp;
/// K1 knowledge-graph types live in `magni-proto` so client apps (MyMD) can share them.
pub use magni_proto::annotations;
pub use magni_proto::links;
pub use magni_proto::semantic;
pub use semantic::{
    ModelState, RelatedItem, RelatedReason, RelatedResponse, SemanticMatch, SemanticRoot,
    SemanticStatus,
};
pub use annotations::{
    FileAnnotations, FileNote, Highlight, HighlightInput, ImportMode, ImportStats, SavedSearch,
};
pub mod query;
pub mod volume;

pub use config::{IgnoreRules, MagniConfig};
pub use links::{
    Backlink, BacklinksResponse, CollectionInfo, CollectionKind, LinkCompletion, LinkKind, LinkTarget,
    NoteLink, OutLink, OutlinksResponse, TagCount,
};
pub use file::{ChunkReadResult, ContextHunk, ContextLine, FileRecord, SearchHit, SearchResponse};
pub use graph::{
    GraphEdge, GraphEdgeKind, GraphNode, GraphNodeKind, KnowledgeMapOptions, KnowledgeMapResponse,
    KnowledgeMapStats,
};
pub use mcp::{
    McpConfig, mcp_config_path, mcp_path_is_under, normalize_mcp_key, resolve_clean_mcp_path,
};
pub use query::{
    FileCategory, OnlineFilter, Query, QueryMode, SizeConstraint, SortOrder, TypeFilter,
};
pub use volume::{DriveKind, FilesystemKind, VolumeId, VolumeInfo};
