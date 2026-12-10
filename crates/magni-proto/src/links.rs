//! Shared knowledge-graph types (K1 link graph).
//!
//! These types cross the IPC boundary (`magnid` <-> MyMagni / MyMD / CLI), so they are kept
//! plain, serde-friendly and independent of the index internals.

use serde::{Deserialize, Serialize};

/// Syntactic form of a link found in a Markdown note.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkKind {
    /// `[[name]]`, `[[name|alias]]`, `[[name#heading]]`
    Wiki,
    /// `![[name]]`
    WikiEmbed,
    /// `[text](path.md)`
    Markdown,
    /// `![alt](path.png)`
    MarkdownEmbed,
}

impl LinkKind {
    pub fn is_wiki(self) -> bool {
        matches!(self, LinkKind::Wiki | LinkKind::WikiEmbed)
    }

    pub fn is_embed(self) -> bool {
        matches!(self, LinkKind::WikiEmbed | LinkKind::MarkdownEmbed)
    }
}

/// A single outgoing link as written in a note's source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteLink {
    pub kind: LinkKind,
    /// Link target without anchor/alias (e.g. `Projects/Plan` for `[[Projects/Plan#Goals|plan]]`).
    /// Empty for same-note links such as `[[#Heading]]` or `[x](#heading)`.
    pub target: String,
    /// Heading (`Goals`) or block reference (`^abc123`) after `#`.
    pub anchor: Option<String>,
    /// Display text: wiki alias after `|`, or Markdown link text.
    pub alias: Option<String>,
    /// 1-based line number in the source file.
    pub line: u32,
    /// 1-based column (in Unicode scalar values) where the link starts.
    pub col: u32,
    /// Trimmed source line, truncated, for backlink previews.
    pub context: String,
}

/// Where a link points after resolution within its collection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkTarget {
    Resolved {
        full_path: String,
        rel_path: String,
    },
    /// Several files match (e.g. two `index.md` in different folders); never guessed.
    Ambiguous { candidates: Vec<String> },
    /// No matching file yet. Resolves automatically once the target is created.
    Unresolved,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutLink {
    pub link: NoteLink,
    pub target: LinkTarget,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Backlink {
    pub source_full_path: String,
    pub source_rel_path: String,
    pub source_title: String,
    pub link: NoteLink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollectionKind {
    /// Folder containing `.obsidian/`.
    Obsidian,
    /// Folder containing `logseq/config.edn`.
    Logseq,
    /// Folder the user designated explicitly.
    Manual,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollectionInfo {
    /// Volume identifier (`magni_core::VolumeId` string form).
    pub volume_id: String,
    pub kind: CollectionKind,
    pub root_full_path: String,
    /// Forward-slash path of the collection root relative to the volume root (`""` = volume root).
    pub root_rel_path: String,
    pub notes: u64,
    pub files: u64,
    pub online: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagCount {
    pub tag: String,
    pub count: u64,
}

/// A link-completion candidate for `[[` autocompletion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkCompletion {
    /// Text to insert inside `[[...]]` (shortest unambiguous form).
    pub insert: String,
    /// Display label (file stem, or the matched alias).
    pub label: String,
    pub full_path: String,
    pub rel_path: String,
    /// The alias that matched, if the match came from frontmatter `aliases`.
    pub via_alias: Option<String>,
}

/// Backlinks for one file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BacklinksResponse {
    pub full_path: String,
    pub collection_root: String,
    pub backlinks: Vec<Backlink>,
    pub elapsed_us: u64,
}

/// Outgoing links for one note.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutlinksResponse {
    pub full_path: String,
    pub collection_root: String,
    pub links: Vec<OutLink>,
    pub elapsed_us: u64,
}
