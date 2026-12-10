//! MyMagni client protocol.
//!
//! A dependency-light (serde + serde_json only), synchronous client for the `magnid` daemon,
//! intended for embedding in other apps such as MyMD. It speaks the same wire format as
//! `magni-ipc` (u32 little-endian length prefix + JSON body) and its request/response enums are
//! *wire-compatible subsets* of `magni_ipc::IpcRequest` / `IpcResponse` (same variant names and
//! field names). `magni-ipc` has tests that keep the two in lock-step.
//!
//! This crate is vendored verbatim into MyMD (`vendor/magni-proto`); keep it standalone.

pub mod annotations;
pub mod links;
pub mod semantic;

pub use annotations::{
    FileAnnotations, FileNote, Highlight, HighlightInput, ImportMode, ImportStats, SavedSearch,
};

pub use semantic::{
    ModelState, RelatedItem, RelatedReason, RelatedResponse, SemanticMatch, SemanticRoot,
    SemanticStatus,
};

pub use links::{
    Backlink, BacklinksResponse, CollectionInfo, CollectionKind, LinkCompletion, LinkKind,
    LinkTarget, NoteLink, OutLink, OutlinksResponse, TagCount,
};

use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

/// Protocol version spoken by this client (must match `magni_ipc::PROTO_VERSION` semantics).
/// v2: `Hello` handshake + K1 link-graph requests.
/// v3: K3 sidecar annotations (`Annotations`, `SavedSearches`).
/// v4: K4 semantic search (`Related`, `SemanticStatus`).
pub const PROTO_VERSION: u32 = 4;

/// Minimum daemon protocol version that understands link-graph requests.
pub const MIN_LINKS_PROTO: u32 = 2;

/// Minimum daemon protocol version that understands annotation requests.
pub const MIN_ANNOTATIONS_PROTO: u32 = 3;

/// Minimum daemon protocol version that understands `Related` / `SemanticStatus`.
pub const MIN_SEMANTIC_PROTO: u32 = 4;

const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Requests a client may send. Variant and field names mirror `magni_ipc::IpcRequest`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientRequest {
    Ping,
    Hello { client: String, proto_version: u32 },
    Backlinks { path: PathBuf },
    Outlinks { path: PathBuf },
    ResolveLink { from: PathBuf, target: String },
    CompleteLink { from: PathBuf, prefix: String, limit: usize },
    Tags { scope: Option<PathBuf> },
    ByTag { tag: String, scope: Option<PathBuf> },
    ListCollections,
    Annotations { path: PathBuf },
    SavedSearches,
    /// Files related to `path` (or to free `text`): semantic neighbours ∪ link neighbours.
    Related { path: Option<PathBuf>, text: Option<String>, limit: usize },
    SemanticStatus,
}

/// Responses a client may receive. Variant and field names mirror `magni_ipc::IpcResponse`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClientResponse {
    Pong,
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
    Annotations(FileAnnotations),
    SavedSearches(Vec<SavedSearch>),
    Related(RelatedResponse),
    SemanticStatus(SemanticStatus),
}

#[derive(Debug)]
pub enum ClientError {
    /// The daemon is not running (or the pipe does not exist).
    NotRunning,
    Io(std::io::Error),
    Protocol(String),
    /// The daemon answered with `IpcResponse::Error`.
    Server(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::NotRunning => f.write_str("MyMagni (magnid) is not running"),
            ClientError::Io(e) => write!(f, "MyMagni IPC error: {e}"),
            ClientError::Protocol(m) => write!(f, "MyMagni protocol error: {m}"),
            ClientError::Server(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<std::io::Error> for ClientError {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => {
                ClientError::NotRunning
            }
            _ => ClientError::Io(e),
        }
    }
}

/// Default daemon endpoint (same as `magni_core::config::default_pipe_name`).
pub fn default_pipe_name() -> String {
    #[cfg(windows)]
    {
        r"\\.\pipe\mymagni-v1".to_string()
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir()
            .join("mymagni-v1.sock")
            .to_string_lossy()
            .into_owned()
    }
}

/// Synchronous one-request-per-connection client. Calls block; run them off the UI thread.
#[derive(Debug, Clone)]
pub struct Client {
    pipe_name: String,
    client_name: String,
}

impl Client {
    pub fn new(client_name: impl Into<String>) -> Self {
        Self::with_pipe(client_name, default_pipe_name())
    }

    pub fn with_pipe(client_name: impl Into<String>, pipe_name: impl Into<String>) -> Self {
        Self {
            pipe_name: pipe_name.into(),
            client_name: client_name.into(),
        }
    }

    /// Handshake. Returns the daemon's protocol version.
    pub fn hello(&self) -> Result<u32, ClientError> {
        match self.request(&ClientRequest::Hello {
            client: self.client_name.clone(),
            proto_version: PROTO_VERSION,
        })? {
            ClientResponse::Hello { proto_version, .. } => Ok(proto_version),
            other => Err(unexpected(other)),
        }
    }

    /// True if a daemon that understands link-graph requests is reachable.
    pub fn supports_links(&self) -> bool {
        matches!(self.hello(), Ok(v) if v >= MIN_LINKS_PROTO)
    }

    pub fn backlinks(&self, path: impl Into<PathBuf>) -> Result<BacklinksResponse, ClientError> {
        match self.request(&ClientRequest::Backlinks { path: path.into() })? {
            ClientResponse::Backlinks(r) => Ok(r),
            other => Err(unexpected(other)),
        }
    }

    pub fn outlinks(&self, path: impl Into<PathBuf>) -> Result<OutlinksResponse, ClientError> {
        match self.request(&ClientRequest::Outlinks { path: path.into() })? {
            ClientResponse::Outlinks(r) => Ok(r),
            other => Err(unexpected(other)),
        }
    }

    pub fn resolve_link(
        &self,
        from: impl Into<PathBuf>,
        target: impl Into<String>,
    ) -> Result<LinkTarget, ClientError> {
        match self.request(&ClientRequest::ResolveLink {
            from: from.into(),
            target: target.into(),
        })? {
            ClientResponse::LinkTarget(t) => Ok(t),
            other => Err(unexpected(other)),
        }
    }

    pub fn complete_link(
        &self,
        from: impl Into<PathBuf>,
        prefix: impl Into<String>,
        limit: usize,
    ) -> Result<Vec<LinkCompletion>, ClientError> {
        match self.request(&ClientRequest::CompleteLink {
            from: from.into(),
            prefix: prefix.into(),
            limit,
        })? {
            ClientResponse::Completions(c) => Ok(c),
            other => Err(unexpected(other)),
        }
    }

    pub fn tags(&self, scope: Option<PathBuf>) -> Result<Vec<TagCount>, ClientError> {
        match self.request(&ClientRequest::Tags { scope })? {
            ClientResponse::Tags(t) => Ok(t),
            other => Err(unexpected(other)),
        }
    }

    pub fn collections(&self) -> Result<Vec<CollectionInfo>, ClientError> {
        match self.request(&ClientRequest::ListCollections)? {
            ClientResponse::Collections(c) => Ok(c),
            other => Err(unexpected(other)),
        }
    }

    /// Sidecar annotations (user tags, note, highlights) plus the file's own tags. Needs proto ≥ 3.
    pub fn annotations(&self, path: impl Into<PathBuf>) -> Result<FileAnnotations, ClientError> {
        match self.request(&ClientRequest::Annotations { path: path.into() })? {
            ClientResponse::Annotations(a) => Ok(a),
            other => Err(unexpected(other)),
        }
    }

    pub fn saved_searches(&self) -> Result<Vec<SavedSearch>, ClientError> {
        match self.request(&ClientRequest::SavedSearches)? {
            ClientResponse::SavedSearches(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    /// Files related to the note at `path`. Needs proto ≥ 4.
    pub fn related(
        &self,
        path: impl Into<PathBuf>,
        limit: usize,
    ) -> Result<RelatedResponse, ClientError> {
        match self.request(&ClientRequest::Related {
            path: Some(path.into()),
            text: None,
            limit,
        })? {
            ClientResponse::Related(r) => Ok(r),
            other => Err(unexpected(other)),
        }
    }

    /// Files related to free text (a selection, a draft paragraph). Needs proto ≥ 4.
    pub fn related_to_text(
        &self,
        text: impl Into<String>,
        limit: usize,
    ) -> Result<RelatedResponse, ClientError> {
        match self.request(&ClientRequest::Related {
            path: None,
            text: Some(text.into()),
            limit,
        })? {
            ClientResponse::Related(r) => Ok(r),
            other => Err(unexpected(other)),
        }
    }

    pub fn semantic_status(&self) -> Result<SemanticStatus, ClientError> {
        match self.request(&ClientRequest::SemanticStatus)? {
            ClientResponse::SemanticStatus(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    /// Send one request and read one response. `Error` responses become `ClientError::Server`.
    pub fn request(&self, req: &ClientRequest) -> Result<ClientResponse, ClientError> {
        let mut stream = connect(&self.pipe_name)?;
        write_frame(&mut stream, req)?;
        match read_frame::<ClientResponse>(&mut stream)? {
            ClientResponse::Error { message } => Err(ClientError::Server(message)),
            resp => Ok(resp),
        }
    }
}

fn unexpected(resp: ClientResponse) -> ClientError {
    ClientError::Protocol(format!("unexpected response: {resp:?}"))
}

#[cfg(windows)]
fn connect(pipe_name: &str) -> Result<std::fs::File, ClientError> {
    // A named pipe client is an ordinary file handle. ERROR_PIPE_BUSY (231) means all server
    // instances are momentarily taken; magnid recreates one immediately, so retry briefly.
    let mut attempts = 0;
    loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(pipe_name)
        {
            Ok(f) => return Ok(f),
            Err(e) if e.raw_os_error() == Some(231) && attempts < 20 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(not(windows))]
fn connect(socket_path: &str) -> Result<std::os::unix::net::UnixStream, ClientError> {
    let s = std::os::unix::net::UnixStream::connect(socket_path)?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
    Ok(s)
}

pub fn write_frame<W: Write, T: Serialize>(w: &mut W, value: &T) -> Result<(), ClientError> {
    let payload = serde_json::to_vec(value).map_err(|e| ClientError::Protocol(e.to_string()))?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(ClientError::Protocol("frame too large".into()));
    }
    w.write_all(&(payload.len() as u32).to_le_bytes())?;
    w.write_all(&payload)?;
    w.flush()?;
    Ok(())
}

pub fn read_frame<T: for<'de> Deserialize<'de>>(r: &mut impl Read) -> Result<T, ClientError> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(ClientError::Protocol(format!("frame too large: {len} bytes")));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    serde_json::from_slice(&buf).map_err(|e| ClientError::Protocol(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let mut buf = Vec::new();
        write_frame(
            &mut buf,
            &ClientRequest::CompleteLink {
                from: "C:/v/a.md".into(),
                prefix: "pl".into(),
                limit: 5,
            },
        )
        .unwrap();
        let back: ClientRequest = read_frame(&mut buf.as_slice()).unwrap();
        assert!(matches!(back, ClientRequest::CompleteLink { limit: 5, .. }));
    }

    /// Opt-in: `MAGNI_LIVE_PIPE=<pipe> MAGNI_LIVE_NOTE=<note path> cargo test -p magni-proto live`
    #[test]
    fn live_daemon_round_trip() {
        let (Ok(pipe), Ok(note)) = (std::env::var("MAGNI_LIVE_PIPE"), std::env::var("MAGNI_LIVE_NOTE")) else {
            return;
        };
        let c = Client::with_pipe("magni-proto-test", pipe);
        assert!(c.hello().unwrap() >= MIN_LINKS_PROTO);
        let bl = c.backlinks(&note).unwrap();
        println!("backlinks: {}", bl.backlinks.len());
        assert!(!bl.backlinks.is_empty());
        let comps = c.complete_link(&note, "", 100).unwrap();
        println!("completions: {:?}", comps.iter().map(|x| &x.insert).collect::<Vec<_>>());
        assert!(!comps.is_empty());
        let t = c.resolve_link(&note, "Notebook").unwrap();
        println!("resolve Notebook: {t:?}");
        assert!(matches!(t, LinkTarget::Resolved { .. }));
        assert!(matches!(c.backlinks("Z:/nowhere/x.md"), Err(ClientError::Server(_))));
        if c.hello().unwrap() >= MIN_ANNOTATIONS_PROTO {
            let a = c.annotations(&note).unwrap();
            println!("annotations: tags {:?}, file tags {:?}", a.tags, a.file_tags);
            assert!(!a.rel_path.is_empty());
            c.saved_searches().unwrap();
        }
        if c.hello().unwrap() >= MIN_SEMANTIC_PROTO {
            let st = c.semantic_status().unwrap();
            println!("semantic: model={}, chunks={}", st.model_id, st.total_chunks);
            let rel = c.related(&note, 5).unwrap();
            println!("related: {} items (semantic_available={})", rel.items.len(), rel.semantic_available);
        }
    }

    #[test]
    fn missing_daemon_is_not_running() {
        let c = Client::with_pipe("test", if cfg!(windows) {
            r"\\.\pipe\mymagni-definitely-missing"
        } else {
            "/tmp/mymagni-definitely-missing.sock"
        });
        assert!(matches!(c.hello(), Err(ClientError::NotRunning)));
    }
}
