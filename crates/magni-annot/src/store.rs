//! The backend-neutral storage contract (decision D2).
//!
//! # Canonical schema, version [`SCHEMA_VERSION`]
//!
//! Every backend stores exactly these entities; the JSON export ([`crate::export::ExportDoc`]) is
//! their lossless canonical serialization and the migration path between backends.
//!
//! | entity          | key                                   | fields |
//! |-----------------|---------------------------------------|--------|
//! | `file`          | `id`; unique `(volume_id, path_key)`  | `rel_path`, `content_hash?`, `size`, `mtime_ms`, `missing_since_ms?`, `created_ms` |
//! | `tag`           | `(file_id, tag_key)`                  | `tag` (display form) |
//! | `note`          | `file_id`                             | `body`, `updated_ms` |
//! | `highlight`     | `id`; indexed by `file_id`            | `quote`, `prefix`, `suffix`, `start?`, `end?`, `page?`, `color?`, `comment?`, `created_ms` |
//! | `saved_search`  | `name`                                | `query`, `mode?`, `scope?`, `created_ms`, `updated_ms` |
//!
//! * `path_key` = [`path_key`]`(rel_path)`: path identity is case-insensitive (NTFS / exFAT).
//! * `tag_key` = [`tag_key`]`(tag)`: tags are case-insensitive, display case is kept.
//! * Deleting a `file` deletes its tags, note and highlights.
//! * Ids are positive and never reused within a store's lifetime.
//!
//! Stores implement *primitive* operations only; policy (normalization, garbage collection,
//! re-linking moved files by content hash, export/import) lives in [`crate::Annotations`], so a
//! new backend only has to pass [`crate::conformance`].

use anyhow::Result;
use magni_proto::{FileNote, Highlight, SavedSearch};

/// Version of the canonical schema above. Bump together with a numbered migration in every backend.
pub const SCHEMA_VERSION: u32 = 1;

pub type FileId = i64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRow {
    /// Assigned by the store; ignored by [`AnnotationStore::insert_file`].
    pub id: FileId,
    pub volume_id: String,
    pub rel_path: String,
    pub content_hash: Option<String>,
    pub size: u64,
    pub mtime_ms: i64,
    pub missing_since_ms: Option<i64>,
    pub created_ms: i64,
}

pub trait AnnotationStore: Send {
    /// Short backend name for diagnostics (`"sqlite"`, `"memory"`).
    fn backend(&self) -> &'static str;
    fn schema_version(&self) -> Result<u32>;

    /// Transactions are not nested; [`crate::Annotations`] brackets multi-step changes.
    fn begin(&mut self) -> Result<()>;
    fn commit(&mut self) -> Result<()>;
    fn rollback(&mut self) -> Result<()>;

    fn file_by_path(&self, volume_id: &str, rel_path: &str) -> Result<Option<FileRow>>;
    fn file_by_id(&self, id: FileId) -> Result<Option<FileRow>>;
    fn files(&self) -> Result<Vec<FileRow>>;
    /// Fails if `(volume_id, path_key)` already exists.
    fn insert_file(&mut self, row: &FileRow) -> Result<FileId>;
    /// Overwrites every field of the row with `row.id`. Fails on a path collision.
    fn update_file(&mut self, row: &FileRow) -> Result<()>;
    /// Removes the file and everything attached to it.
    fn delete_file(&mut self, id: FileId) -> Result<()>;

    /// Tags of one file, sorted by `tag_key`.
    fn tags_of(&self, id: FileId) -> Result<Vec<String>>;
    /// Replaces the file's tag set. Callers pass already-normalized, de-duplicated tags.
    fn set_tags(&mut self, id: FileId, tags: &[String]) -> Result<()>;
    /// Every `(file_id, tag)` pair.
    fn all_tags(&self) -> Result<Vec<(FileId, String)>>;

    fn note_of(&self, id: FileId) -> Result<Option<FileNote>>;
    fn set_note(&mut self, id: FileId, note: Option<&FileNote>) -> Result<()>;

    /// Highlights of one file, ordered by id.
    fn highlights_of(&self, id: FileId) -> Result<Vec<Highlight>>;
    /// Keeps `h.id` when it is positive and unused (lossless import); otherwise assigns one.
    fn insert_highlight(&mut self, file: FileId, h: &Highlight) -> Result<i64>;
    /// Returns the owning file, or `None` if no such highlight.
    fn highlight_owner(&self, id: i64) -> Result<Option<FileId>>;
    fn delete_highlight(&mut self, id: i64) -> Result<bool>;

    /// Ordered by name.
    fn saved_searches(&self) -> Result<Vec<SavedSearch>>;
    fn put_saved_search(&mut self, s: &SavedSearch) -> Result<()>;
    fn delete_saved_search(&mut self, name: &str) -> Result<bool>;

    /// Delete all data (schema stays).
    fn clear(&mut self) -> Result<()>;
}

/// Case-insensitive identity of a volume-relative path.
pub fn path_key(rel_path: &str) -> String {
    rel_path.replace('\\', "/").trim_matches('/').to_lowercase()
}

/// Case-insensitive identity of a tag.
pub fn tag_key(tag: &str) -> String {
    tag.to_lowercase()
}
