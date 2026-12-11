pub mod usn;

use anyhow::{Context, Result, bail};
use magni_core::{
    BacklinksResponse, ChunkReadResult, CollectionInfo, FileAnnotations, Highlight, HighlightInput,
    ImportMode, ImportStats, KnowledgeMapOptions, KnowledgeMapResponse, LinkCompletion, LinkTarget,
    OutlinksResponse, Query, RelatedResponse, SavedSearch, SearchResponse, SemanticStatus,
    TagCount, VolumeId, VolumeInfo,
};
use magni_index::{ContentBatchStats, IndexStatus, LinkBatchStats};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// IPC protocol version. Bump when requests/responses change incompatibly.
/// v1: original search/index protocol. v2: `Hello` handshake + K1 link-graph requests.
/// v3: K3 sidecar annotations. v4: K4 semantic search (`Related`, `SemanticStatus`, ...).
/// v5: K5 `ReadChunk` (cited document reading for `magni mcp`).
/// v6: K7 `KnowledgeMap` & `SetAutoLabels` (auto-labeling + interactive Knowledge Map).
/// Client apps (`magni-proto` v4, e.g. MyMD) stay compatible since v5/v6 are strictly additive.
pub const PROTO_VERSION: u32 = 6;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcRequest {
    Ping,
    Status,
    ListVolumes,
    Search(Query),
    IndexPath {
        path: PathBuf,
        watch: bool,
        index_content: bool,
    },
    Compact,
    /// Stop watching and completely remove an indexed folder/volume and its persisted data.
    RemoveVolume { volume_id: VolumeId },
    /// Release watcher handles and mark volume offline while retaining its searchable index.
    PrepareEject { volume_id: VolumeId },
    Shutdown,

    /// Version handshake; clients (e.g. MyMD) send this first and degrade gracefully.
    Hello { client: String, proto_version: u32 },
    /// Files whose links resolve to `path` (notes and attachments alike).
    Backlinks { path: PathBuf },
    /// Links written in the note at `path`, each resolved within its collection.
    Outlinks { path: PathBuf },
    /// Resolve a wiki target (`Name#heading|alias`) as if written in `from`.
    ResolveLink { from: PathBuf, target: String },
    /// `[[` completion candidates for the note being edited at `from`.
    CompleteLink { from: PathBuf, prefix: String, limit: usize },
    /// Tag counts (note tags merged with user tags) for the collection or folder containing
    /// `scope`, or everything.
    Tags { scope: Option<PathBuf> },
    /// Files tagged `tag` (nested tags included), from note tags and user tags.
    ByTag { tag: String, scope: Option<PathBuf> },
    ListCollections,
    /// Add (`enabled = true`) or remove a manual note collection rooted at `path`.
    SetCollection { path: PathBuf, enabled: bool },

    /// K3: user tags, note and highlights of a file, plus its own tags.
    Annotations { path: PathBuf },
    SavedSearches,
    AddTags { path: PathBuf, tags: Vec<String> },
    RemoveTags { path: PathBuf, tags: Vec<String> },
    /// `None` (or blank) deletes the note.
    SetNote { path: PathBuf, note: Option<String> },
    AddHighlight { path: PathBuf, highlight: HighlightInput },
    RemoveHighlight { id: i64 },
    PutSavedSearch {
        name: String,
        query: String,
        mode: Option<String>,
        scope: Option<String>,
    },
    DeleteSavedSearch { name: String },
    /// Annotated files that vanished and were not re-found.
    MissingAnnotations,
    /// Forget annotations of files missing longer than `older_than_days` (None = all missing).
    PruneMissingAnnotations { older_than_days: Option<u32> },
    ExportAnnotations,
    ImportAnnotations { json: String, mode: ImportMode },

    /// K4: files related to `path` or to free `text` (semantic ∪ link neighbours).
    Related { path: Option<PathBuf>, text: Option<String>, limit: usize },
    SemanticStatus,
    /// Opt a folder in to (or out of) semantic indexing. Enabling also starts the one-time,
    /// verified model download if needed.
    SetSemanticRoot { path: PathBuf, enabled: bool },
    /// Download the model and ONNX Runtime now (no-op if present).
    SemanticSetup,

    /// K5: read a cited slice of lines from an indexed document (uses extracted-text cache for
    /// PDF/Office documents).
    ReadChunk {
        path: PathBuf,
        start_line: Option<u32>,
        max_lines: usize,
        anchor: Option<String>,
    },

    /// K7: build the auto-labeled Knowledge Map graph (documents, topic hubs, links & similarity).
    KnowledgeMap(KnowledgeMapOptions),
    /// K7: persist user-edited or AI-refined auto-labels and summary for a file.
    SetAutoLabels {
        path: PathBuf,
        labels: Vec<String>,
        summary: Option<String>,
        ai_refined: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexSummary {
    pub volume: VolumeInfo,
    pub added: u64,
    pub updated: u64,
    pub removed: u64,
    pub unchanged: u64,
    pub scan_elapsed_ms: u64,
    pub scan_backend: String,
    pub content: Option<ContentBatchStats>,
    #[serde(default)]
    pub links: Option<LinkBatchStats>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum IpcResponse {
    Pong,
    Status {
        index: IndexStatus,
        active_watchers: usize,
    },
    Volumes(Vec<VolumeInfo>),
    Search(SearchResponse),
    Indexed(IndexSummary),
    Ack { message: String },
    Error { message: String },

    Hello { proto_version: u32, server_version: String },
    Backlinks(BacklinksResponse),
    Outlinks(OutlinksResponse),
    LinkTarget(LinkTarget),
    Completions(Vec<LinkCompletion>),
    Tags(Vec<TagCount>),
    Notes(Vec<String>),
    Collections(Vec<CollectionInfo>),
    LinksIndexed(LinkBatchStats),

    Annotations(FileAnnotations),
    SavedSearches(Vec<SavedSearch>),
    SavedSearch(SavedSearch),
    Highlight(Highlight),
    AnnotationList(Vec<FileAnnotations>),
    /// Generic count / success result (`RemoveHighlight`, `DeleteSavedSearch`, prune).
    Count(u64),
    /// Pretty JSON export document.
    AnnotationsExport(String),
    AnnotationsImported(ImportStats),

    Related(RelatedResponse),
    SemanticStatus(SemanticStatus),
    Chunk(ChunkReadResult),
    KnowledgeMap(KnowledgeMapResponse),
}

pub async fn write_frame<W, T>(writer: &mut W, value: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_FRAME_BYTES {
        bail!("IPC frame too large: {} bytes", payload.len());
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_frame<R, T>(reader: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len > MAX_FRAME_BYTES {
        bail!("IPC frame exceeds max size: {len} bytes");
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let value = serde_json::from_slice(&buf)?;
    Ok(value)
}

/// Send a single request to the running `magnid` daemon and return its response.
pub async fn send_request(pipe_name: &str, req: &IpcRequest) -> Result<IpcResponse> {
    #[cfg(windows)]
    {
        use tokio::net::windows::named_pipe::ClientOptions;

        let mut attempts = 0;
        let mut client = loop {
            match ClientOptions::new().open(pipe_name) {
                Ok(c) => break c,
                Err(e) if e.raw_os_error() == Some(231) && attempts < 20 => {
                    // ERROR_PIPE_BUSY: wait briefly and retry.
                    attempts += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("failed to connect to magnid daemon at {pipe_name}")
                    });
                }
            }
        };

        write_frame(&mut client, req).await?;
        read_frame(&mut client).await
    }

    #[cfg(not(windows))]
    {
        use tokio::net::UnixStream;
        let mut stream = UnixStream::connect(pipe_name)
            .await
            .with_context(|| format!("failed to connect to magnid daemon at {pipe_name}"))?;
        write_frame(&mut stream, req).await?;
        read_frame(&mut stream).await
    }
}

#[cfg(test)]
mod wire_compat {
    //! `magni-proto` (vendored into MyMD) must stay wire-compatible with this crate.
    use super::*;
    use magni_core::{BacklinksResponse, LinkCompletion, LinkKind, NoteLink};
    use magni_proto::{ClientRequest, ClientResponse};

    fn via_json<A: Serialize, B: for<'de> Deserialize<'de>>(a: &A) -> B {
        serde_json::from_slice(&serde_json::to_vec(a).unwrap()).unwrap()
    }

    #[test]
    fn client_requests_decode_as_ipc_requests() {
        let reqs = vec![
            ClientRequest::Ping,
            ClientRequest::Hello { client: "mymd".into(), proto_version: 2 },
            ClientRequest::Backlinks { path: "C:/v/a.md".into() },
            ClientRequest::Outlinks { path: "C:/v/a.md".into() },
            ClientRequest::ResolveLink { from: "C:/v/a.md".into(), target: "b#h|x".into() },
            ClientRequest::CompleteLink { from: "C:/v/a.md".into(), prefix: "p".into(), limit: 9 },
            ClientRequest::Tags { scope: None },
            ClientRequest::ByTag { tag: "t".into(), scope: Some("C:/v".into()) },
            ClientRequest::ListCollections,
            ClientRequest::Annotations { path: "C:/v/a.pdf".into() },
            ClientRequest::SavedSearches,
            ClientRequest::Related { path: Some("C:/v/a.md".into()), text: None, limit: 5 },
            ClientRequest::Related { path: None, text: Some("貓".into()), limit: 5 },
            ClientRequest::SemanticStatus,
        ];
        for r in reqs {
            let ipc: IpcRequest = via_json(&r);
            let back: ClientRequest = via_json(&ipc);
            assert_eq!(format!("{r:?}"), format!("{back:?}"));
        }
    }

    #[test]
    fn ipc_link_responses_decode_as_client_responses() {
        let link = NoteLink {
            kind: LinkKind::Wiki,
            target: "b".into(),
            anchor: Some("h".into()),
            alias: None,
            line: 3,
            col: 1,
            context: "x [[b#h]]".into(),
        };
        let resps = vec![
            IpcResponse::Pong,
            IpcResponse::Error { message: "nope".into() },
            IpcResponse::Hello { proto_version: PROTO_VERSION, server_version: "0.1.4".into() },
            IpcResponse::Backlinks(BacklinksResponse {
                full_path: "C:/v/b.md".into(),
                collection_root: "C:/v".into(),
                backlinks: vec![magni_core::Backlink {
                    source_full_path: "C:/v/a.md".into(),
                    source_rel_path: "v/a.md".into(),
                    source_title: "a".into(),
                    link: link.clone(),
                }],
                elapsed_us: 1,
            }),
            IpcResponse::LinkTarget(magni_core::LinkTarget::Ambiguous { candidates: vec!["x".into()] }),
            IpcResponse::Completions(vec![LinkCompletion {
                insert: "b".into(),
                label: "b".into(),
                full_path: "C:/v/b.md".into(),
                rel_path: "v/b.md".into(),
                via_alias: None,
            }]),
            IpcResponse::Tags(vec![]),
            IpcResponse::Notes(vec!["C:/v/a.md".into()]),
            IpcResponse::Collections(vec![]),
            IpcResponse::Annotations(FileAnnotations {
                full_path: "C:/v/a.pdf".into(),
                volume_id: "ntfs-1".into(),
                rel_path: "v/a.pdf".into(),
                tags: vec!["work".into()],
                file_tags: vec!["x".into()],
                note: Some(magni_core::FileNote { body: "n".into(), updated_ms: 1 }),
                highlights: vec![Highlight {
                    id: 1,
                    quote: "q".into(),
                    prefix: String::new(),
                    suffix: String::new(),
                    start: Some(1),
                    end: Some(2),
                    page: None,
                    color: None,
                    comment: None,
                    created_ms: 3,
                }],
                missing: false,
            }),
            IpcResponse::SavedSearches(vec![SavedSearch {
                name: "s".into(),
                query: "q".into(),
                mode: None,
                scope: None,
                created_ms: 1,
                updated_ms: 2,
            }]),
            IpcResponse::Related(RelatedResponse {
                items: vec![magni_core::RelatedItem {
                    full_path: "C:/v/b.md".into(),
                    rel_path: "v/b.md".into(),
                    score: 0.03,
                    similarity: Some(0.8),
                    reasons: vec![magni_core::RelatedReason::Similar, magni_core::RelatedReason::LinkedFrom],
                    line: Some(4),
                    anchor: Some("Page 2".into()),
                    snippet: Some("x".into()),
                }],
                semantic_available: true,
            }),
            IpcResponse::SemanticStatus(SemanticStatus {
                model_id: "m".into(),
                model: magni_core::ModelState::Downloading { done: 1, total: 2 },
                roots: vec![magni_core::SemanticRoot { path: "C:/v".into(), files: 1, chunks: 2, pending: 0 }],
                total_chunks: 2,
                vector_bytes: 3,
                paused_on_battery: false,
            }),
        ];
        for r in resps {
            let c: ClientResponse = via_json(&r);
            let back: IpcResponse = via_json(&c);
            assert_eq!(format!("{r:?}"), format!("{back:?}"));
        }
    }
}
