//! K5: read-only Model Context Protocol (MCP) stdio server (`magni mcp`).
//!
//! Proxies read-only knowledge queries (`search`, `read_chunk`, `backlinks`, `related`, `tags`)
//! to `magnid` (falling back to local index snapshots when `--standalone` or no daemon is
//! running).
//!
//! Security boundary: ONLY files inside explicitly exposed roots (`<data_dir>/mcp.json` via
//! `magni mcp expose <path>`, or `--expose <path>` for the session) are visible. Every tool
//! fails closed when nothing is exposed and strictly filters both inputs and outputs against
//! the allowlist. All results cite path + line or page/sheet/slide/heading anchor.

use crate::{dispatch_standalone, load_standalone_manager, min_proto, parse_mode};
use anyhow::{Context, Result, bail};
use magni_core::{
    BacklinksResponse, ChunkReadResult, MagniConfig, McpConfig, Query, QueryMode, RelatedReason,
    RelatedResponse, SearchHit, TagCount, mcp_config_path, mcp_path_is_under as is_under,
    normalize_mcp_key as normalize_key, resolve_clean_mcp_path as resolve_clean,
};
use magni_index::IndexManager;
use magni_ipc::{IpcRequest, IpcResponse, PROTO_VERSION, send_request};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

const SUPPORTED_PROTOCOLS: &[&str] = &["2025-03-26", "2024-11-05"];
const DEFAULT_PROTOCOL: &str = "2025-03-26";
const SERVER_NAME: &str = "mymagni";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn load_config(data_dir: &Path) -> McpConfig {
    std::fs::read(mcp_config_path(data_dir))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn save_config(cfg: &McpConfig, data_dir: &Path) -> Result<()> {
    let path = mcp_config_path(data_dir);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(cfg)?)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Runtime allowlist enforcing the K5 collection exposure boundary.
#[derive(Debug, Clone)]
pub struct McpScope {
    /// Original display paths of exposed roots (pruned of redundant nested subfolders).
    roots: Vec<PathBuf>,
    /// Canonicalized / normalized prefix keys matching `roots` (forward slashes, no trailing `/`,
    /// lowercased on Windows).
    keys: Vec<String>,
}

impl McpScope {
    pub fn from_roots(roots: Vec<PathBuf>) -> Self {
        let mut entries: Vec<(PathBuf, String)> = Vec::new();
        for r in roots {
            let key = normalize_key(&r);
            if key.is_empty() || entries.iter().any(|(_, k)| k == &key) {
                continue;
            }
            entries.push((r, key));
        }
        // Sort shortest key first so parent roots come before nested children.
        entries.sort_by(|a, b| a.1.len().cmp(&b.1.len()).then_with(|| a.1.cmp(&b.1)));
        let mut pruned_roots = Vec::new();
        let mut pruned_keys: Vec<String> = Vec::new();
        for (path, key) in entries {
            if pruned_keys.iter().any(|parent| is_under(&key, parent)) {
                continue;
            }
            pruned_roots.push(path);
            pruned_keys.push(key);
        }
        Self {
            roots: pruned_roots,
            keys: pruned_keys,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn keys(&self) -> &[String] {
        &self.keys
    }

    pub fn root_strings(&self) -> Vec<String> {
        self.roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    pub fn is_exposed(&self, path: &Path) -> bool {
        if self.keys.is_empty() {
            return false;
        }
        let key = normalize_key(path);
        self.keys.iter().any(|root| is_under(&key, root))
    }

    pub fn ensure_any_exposed(&self) -> Result<()> {
        if self.is_empty() {
            bail!(
                "no collections are exposed to MCP; toggle MCP in MyMagni's Folders menu, run `magni mcp expose <path>`, or pass `--expose <path>`"
            );
        }
        Ok(())
    }

    pub fn ensure_exposed(&self, path: &Path) -> Result<PathBuf> {
        self.ensure_any_exposed()?;
        let abs = resolve_clean(path);
        if !self.is_exposed(&abs) {
            bail!(
                "access denied: {} is outside the exposed MCP collections",
                path.display()
            );
        }
        Ok(abs)
    }
}

// ------------------------------------------------------------------------------------------------
// Citations
// ------------------------------------------------------------------------------------------------

fn format_citation(
    path: &str,
    line_start: Option<u32>,
    line_end: Option<u32>,
    anchor: Option<&str>,
) -> String {
    let lines = match (line_start, line_end) {
        (Some(s), Some(e)) if e > s => Some(format!("L{s}-{e}")),
        (Some(s), _) if s > 0 => Some(format!("L{s}")),
        _ => None,
    };
    match (anchor.filter(|a| !a.is_empty()), lines) {
        (Some(a), Some(l)) => format!("{path} ({a}, {l})"),
        (Some(a), None) => format!("{path} ({a})"),
        (None, Some(l)) => format!("{path}:{l}"),
        (None, None) => path.to_string(),
    }
}

// ------------------------------------------------------------------------------------------------
// Warm MCP Execution Engine (session-cached daemon IPC + warm standalone IndexManager cache)
// ------------------------------------------------------------------------------------------------

const DAEMON_RETRY_BACKOFF: Duration = Duration::from_secs(5);
const FINGERPRINT_RECHECK_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
struct DaemonSession {
    /// Cached negotiated `magnid` protocol version for this MCP server session.
    proto_version: Option<u32>,
    /// Brief negative-cache window after a failed pipe probe so back-to-back calls don't stall.
    unavailable_until: Option<Instant>,
}

type IndexFingerprint = Vec<(String, u64, u128)>;

struct CachedIndex {
    mgr: Arc<IndexManager>,
    fingerprint: IndexFingerprint,
    last_checked: Instant,
}

/// Lightweight fingerprint of persisted index files so standalone cache reloads only on change.
fn fingerprint_index(data_dir: &Path) -> IndexFingerprint {
    let mut out = Vec::new();
    let mut record = |tag: String, path: &Path| {
        if let Ok(meta) = std::fs::metadata(path) {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            out.push((tag, meta.len(), mtime));
        }
    };

    for sub in ["volumes", "content", "links", "semantic"] {
        let dir = data_dir.join(sub);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_file() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    record(format!("{sub}/{name}"), &p);
                }
            }
        }
    }
    out.sort();
    out
}

#[derive(Clone)]
struct McpEngine {
    config: MagniConfig,
    standalone: bool,
    daemon: Arc<Mutex<DaemonSession>>,
    cached: Arc<Mutex<Option<CachedIndex>>>,
    /// Single-flight guard so background warm-up and the first tool call never double-load.
    load_lock: Arc<tokio::sync::Mutex<()>>,
}

impl McpEngine {
    fn new(config: MagniConfig, standalone: bool) -> Self {
        Self {
            config,
            standalone,
            daemon: Arc::new(Mutex::new(DaemonSession::default())),
            cached: Arc::new(Mutex::new(None)),
            load_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Negotiate with `magnid` once, or pre-load the standalone `IndexManager` in the background
    /// if no daemon is running, so the first tool call hits warm RAM.
    fn warm_in_background(&self) {
        let this = self.clone();
        tokio::spawn(async move {
            if !this.standalone {
                if this.negotiate_daemon_proto().await.is_some() {
                    return;
                }
            }
            let _ = this.get_or_load_standalone().await;
        });
    }

    async fn negotiate_daemon_proto(&self) -> Option<u32> {
        {
            let st = self.daemon.lock().unwrap();
            if let Some(v) = st.proto_version {
                return Some(v);
            }
            if st
                .unavailable_until
                .is_some_and(|until| Instant::now() < until)
            {
                return None;
            }
        }
        let hello = IpcRequest::Hello {
            client: "magni-mcp".into(),
            proto_version: PROTO_VERSION,
        };
        match send_request(&self.config.pipe_name, &hello).await {
            Ok(IpcResponse::Hello { proto_version, .. }) => {
                {
                    let mut st = self.daemon.lock().unwrap();
                    st.proto_version = Some(proto_version);
                    st.unavailable_until = None;
                }
                // Daemon is alive: release any stale standalone RAM cache.
                *self.cached.lock().unwrap() = None;
                Some(proto_version)
            }
            _ => {
                let mut st = self.daemon.lock().unwrap();
                st.proto_version = None;
                st.unavailable_until = Some(Instant::now() + DAEMON_RETRY_BACKOFF);
                None
            }
        }
    }

    async fn get_or_load_standalone(&self) -> Result<Arc<IndexManager>> {
        // Fast path: cached index is warm and checked recently.
        {
            let guard = self.cached.lock().unwrap();
            if let Some(c) = guard.as_ref() {
                if c.last_checked.elapsed() < FINGERPRINT_RECHECK_INTERVAL {
                    return Ok(Arc::clone(&c.mgr));
                }
            }
        }

        // Single-flight: prevent warm_in_background() and the first tool call from double-loading.
        let _load_guard = self.load_lock.lock().await;
        {
            let guard = self.cached.lock().unwrap();
            if let Some(c) = guard.as_ref() {
                if c.last_checked.elapsed() < FINGERPRINT_RECHECK_INTERVAL {
                    return Ok(Arc::clone(&c.mgr));
                }
            }
        }

        let data_dir = self.config.data_dir.clone();
        let fp = tokio::task::spawn_blocking(move || fingerprint_index(&data_dir))
            .await
            .context("fingerprint task failed")?;

        {
            let mut guard = self.cached.lock().unwrap();
            if let Some(c) = guard.as_mut() {
                if c.fingerprint == fp {
                    c.last_checked = Instant::now();
                    return Ok(Arc::clone(&c.mgr));
                }
            }
        }

        let cfg = self.config.clone();
        let mgr = tokio::task::spawn_blocking(move || load_standalone_manager(&cfg))
            .await
            .context("standalone index load task failed")??;
        let mgr = Arc::new(mgr);

        let mut guard = self.cached.lock().unwrap();
        *guard = Some(CachedIndex {
            mgr: Arc::clone(&mgr),
            fingerprint: fp,
            last_checked: Instant::now(),
        });
        Ok(mgr)
    }

    /// Execute an IPC request via `magnid` (with session-cached `Hello`) or the warm standalone
    /// `IndexManager` cache. Returns `(response, backend_label)`.
    async fn request(&self, req: IpcRequest) -> Result<(IpcResponse, &'static str)> {
        if !self.standalone {
            let needed = min_proto(&req);
            if let Some(ver) = self.negotiate_daemon_proto().await {
                if ver >= needed {
                    match send_request(&self.config.pipe_name, &req).await {
                        Ok(resp) => return Ok((resp, "daemon")),
                        Err(_) => {
                            // Pipe dropped (e.g. daemon restarted): clear cache and retry once.
                            {
                                let mut st = self.daemon.lock().unwrap();
                                st.proto_version = None;
                                st.unavailable_until = None;
                            }
                            if let Some(v2) = self.negotiate_daemon_proto().await {
                                if v2 >= needed {
                                    if let Ok(resp) =
                                        send_request(&self.config.pipe_name, &req).await
                                    {
                                        return Ok((resp, "daemon"));
                                    }
                                }
                            }
                            let mut st = self.daemon.lock().unwrap();
                            st.proto_version = None;
                            st.unavailable_until = Some(Instant::now() + DAEMON_RETRY_BACKOFF);
                        }
                    }
                }
            }
        }

        let mgr = self.get_or_load_standalone().await?;
        let resp = tokio::task::spawn_blocking(move || dispatch_standalone(&mgr, req))
            .await
            .context("standalone dispatch task failed")??;
        Ok((resp, "standalone-cached"))
    }
}

fn round_ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1000.0 * 100.0).round() / 100.0
}

// ------------------------------------------------------------------------------------------------
// MCP Server (JSON-RPC 2.0 over newline-delimited stdio)
// ------------------------------------------------------------------------------------------------

pub struct McpServer {
    config: MagniConfig,
    engine: McpEngine,
    /// When `Some`, uses a fixed scope (used in unit tests). When `None`, reloads
    /// `<data_dir>/mcp.json` on each call merged with `cli_expose` so GUI/CLI toggles take effect
    /// immediately without restarting the MCP server.
    static_scope: Option<McpScope>,
    cli_expose: Vec<PathBuf>,
}

impl McpServer {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn new(config: MagniConfig, standalone: bool, scope: McpScope) -> Self {
        let engine = McpEngine::new(config.clone(), standalone);
        Self {
            config,
            engine,
            static_scope: Some(scope),
            cli_expose: Vec::new(),
        }
    }

    pub fn new_live(config: MagniConfig, standalone: bool, cli_expose: Vec<PathBuf>) -> Self {
        let engine = McpEngine::new(config.clone(), standalone);
        Self {
            config,
            engine,
            static_scope: None,
            cli_expose,
        }
    }

    fn current_scope(&self) -> McpScope {
        if let Some(scope) = &self.static_scope {
            return scope.clone();
        }
        let mut roots = load_config(&self.config.data_dir).exposed;
        roots.extend(self.cli_expose.iter().cloned());
        McpScope::from_roots(roots)
    }

    /// Run the JSON-RPC 2.0 stdio loop until stdin reaches EOF.
    pub async fn serve_stdio(&self) -> Result<()> {
        self.engine.warm_in_background();
        let stdin = std::io::stdin();
        let stdout = std::io::stdout();
        let mut reader = std::io::BufReader::new(stdin.lock());
        let mut writer = std::io::BufWriter::new(stdout.lock());
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).context("reading MCP stdin")?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(reply) = self.handle_line(trimmed).await {
                writeln!(writer, "{reply}").context("writing MCP stdout")?;
                writer.flush().context("flushing MCP stdout")?;
            }
        }
        Ok(())
    }

    /// Process a single JSON-RPC 2.0 message line; returns `None` for notifications.
    pub async fn handle_line(&self, line: &str) -> Option<String> {
        let req: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(err) => {
                return Some(
                    json_rpc_error(Value::Null, -32700, &format!("parse error: {err}")).to_string(),
                );
            }
        };
        let id = req.get("id").cloned();
        let Some(method) = req.get("method").and_then(Value::as_str) else {
            // Notification or response without method: only respond if an `id` was given.
            return id.map(|id| json_rpc_error(id, -32600, "invalid request: missing method").to_string());
        };
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications have no `id` and must not elicit a response.
        let Some(id) = id else {
            return None;
        };

        let resp = match method {
            "initialize" => self.handle_initialize(&params),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(self.handle_tools_list()),
            "tools/call" => self.handle_tools_call(&params).await,
            other => Err((-32601, format!("method not found: {other}"))),
        };
        let payload = match resp {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, msg)) => json_rpc_error(id, code, &msg),
        };
        Some(payload.to_string())
    }

    fn handle_initialize(&self, params: &Value) -> std::result::Result<Value, (i64, String)> {
        let client_ver = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_PROTOCOL);
        let negotiated = if SUPPORTED_PROTOCOLS.contains(&client_ver) {
            client_ver
        } else {
            DEFAULT_PROTOCOL
        };
        let scope = self.current_scope();
        let exposed_note = if scope.is_empty() {
            "No collections are exposed yet. Toggle MCP in MyMagni's Folders menu, run `magni mcp expose <path>`, or pass `--expose <path>`.".to_string()
        } else {
            format!(
                "Read-only access scoped to {} exposed root(s): {}. Every result cites path + line or page/heading anchor.",
                scope.roots().len(),
                scope.root_strings().join(", ")
            )
        };
        Ok(json!({
            "protocolVersion": negotiated,
            "capabilities": {
                "tools": { "listChanged": false }
            },
            "serverInfo": {
                "name": SERVER_NAME,
                "version": SERVER_VERSION
            },
            "instructions": exposed_note
        }))
    }

    fn handle_tools_list(&self) -> Value {
        let ro = json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false
        });
        json!({
            "tools": [
                {
                    "name": "search",
                    "description": "Search exposed MyMagni collections using hybrid (keyword + semantic meaning), exact content, regex, or filename search. Returns cited hits with paths, line numbers, snippets, and page/heading anchors.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": {
                                "type": "string",
                                "description": "Search terms (supports MyMagni filters such as ext:md,pdf or -exclude)."
                            },
                            "mode": {
                                "type": "string",
                                "enum": ["hybrid", "content", "regex", "filename"],
                                "default": "hybrid",
                                "description": "Search mode. 'hybrid' combines lexical and semantic matches (falls back to content when semantic is off)."
                            },
                            "limit": {
                                "type": "integer",
                                "minimum": 1,
                                "maximum": 50,
                                "default": 10,
                                "description": "Maximum number of files to return."
                            },
                            "scope": {
                                "type": "string",
                                "description": "Optional subfolder path (must be inside an exposed collection)."
                            },
                            "ext": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Optional file extensions to include (e.g. [\"md\", \"pdf\"])."
                            },
                            "context_lines": {
                                "type": "integer",
                                "minimum": 0,
                                "maximum": 5,
                                "default": 2,
                                "description": "Surrounding context lines around lexical matches."
                            }
                        },
                        "required": ["query"]
                    },
                    "annotations": ro
                },
                {
                    "name": "read_chunk",
                    "description": "Read a cited line range from an indexed file inside an exposed collection (uses extracted text for PDF/DOCX/XLSX/PPTX so page/sheet/slide citations match search hits and work offline).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Full path to an indexed file inside an exposed collection."
                            },
                            "line": {
                                "type": "integer",
                                "minimum": 1,
                                "default": 1,
                                "description": "1-based start line to read from."
                            },
                            "max_lines": {
                                "type": "integer",
                                "minimum": 1,
                                "maximum": 400,
                                "default": 80,
                                "description": "Maximum number of lines to return."
                            },
                            "anchor": {
                                "type": "string",
                                "description": "Optional page/sheet/slide anchor (e.g. 'Page 3', 'Sheet: Q1', 'Slide 2') or Markdown heading to jump to."
                            }
                        },
                        "required": ["path"]
                    },
                    "annotations": ro
                },
                {
                    "name": "backlinks",
                    "description": "List notes inside exposed collections that link to the given note or attachment, citing source path, line, and link context.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Full path to a note or attachment inside an exposed collection."
                            }
                        },
                        "required": ["path"]
                    },
                    "annotations": ro
                },
                {
                    "name": "related",
                    "description": "Find files related to a note or to free text by combining semantic similarity with link-graph neighbours across exposed collections.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "path": {
                                "type": "string",
                                "description": "Full path to a file inside an exposed collection (provide either path or text)."
                            },
                            "text": {
                                "type": "string",
                                "description": "Free-text query or passage to find related files for."
                            },
                            "limit": {
                                "type": "integer",
                                "minimum": 1,
                                "maximum": 50,
                                "default": 10,
                                "description": "Maximum number of related files to return."
                            }
                        }
                    },
                    "annotations": ro
                },
                {
                    "name": "tags",
                    "description": "List merged tags (file frontmatter/inline tags + MyMagni sidecar tags) across exposed collections, or list exposed files carrying a specific tag (including nested child tags).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "tag": {
                                "type": "string",
                                "description": "Optional tag to filter files by (e.g. 'project' or 'project/k5'). Omit to list tag counts."
                            },
                            "scope": {
                                "type": "string",
                                "description": "Optional subfolder path (must be inside an exposed collection)."
                            }
                        }
                    },
                    "annotations": ro
                }
            ]
        })
    }

    async fn handle_tools_call(
        &self,
        params: &Value,
    ) -> std::result::Result<Value, (i64, String)> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| (-32602, "missing tool name".to_string()))?;
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));

        let outcome = match name {
            "search" => self.tool_search(&args).await,
            "read_chunk" => self.tool_read_chunk(&args).await,
            "backlinks" => self.tool_backlinks(&args).await,
            "related" => self.tool_related(&args).await,
            "tags" => self.tool_tags(&args).await,
            other => return Err((-32602, format!("unknown tool: {other}"))),
        };
        match outcome {
            Ok(data) => Ok(tool_ok(data)),
            Err(err) => Ok(tool_error(&format!("{err:#}"))),
        }
    }

    // ---------------------------------------------------------------- tools

    async fn tool_search(&self, args: &Value) -> Result<Value> {
        let scope = self.current_scope();
        scope.ensure_any_exposed()?;
        let raw_query = args
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("`query` must be a non-empty string")?;
        let mode_str = args
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("hybrid");
        let mode = parse_mode(mode_str)?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .clamp(1, 50) as usize;
        let wall_start = Instant::now();
        let context_lines = args
            .get("context_lines")
            .and_then(Value::as_u64)
            .unwrap_or(1)
            .clamp(0, 5) as usize;

        let sub_scope = match args.get("scope").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => Some(scope.ensure_exposed(Path::new(s))?),
            _ => None,
        };
        let sub_scope_key = sub_scope.as_deref().map(normalize_key);

        let mut q = if mode == QueryMode::Regex && !raw_query.contains("re:") {
            let mut parsed = Query::parse_with_mode("", QueryMode::Regex);
            parsed.raw = raw_query.to_string();
            parsed.regex_patterns.push(raw_query.to_string());
            parsed
        } else {
            Query::parse_with_mode(raw_query, mode)
        };
        if let Some(exts) = args.get("ext").and_then(Value::as_array) {
            for e in exts.iter().filter_map(Value::as_str) {
                let clean = e.trim().trim_start_matches('.').to_ascii_lowercase();
                if !clean.is_empty() && !q.extensions.contains(&clean) {
                    q.extensions.push(clean);
                }
            }
        }
        // Push the MCP allowlist directly into the search engine so unexposed volumes and files
        // are skipped before touching disk or running content matchers.
        q.allowed_roots = match &sub_scope_key {
            Some(sk) => vec![sk.clone()],
            None => scope.keys().to_vec(),
        };
        q.limit = limit;
        q.before_context = context_lines;
        q.after_context = context_lines;
        q.max_matches_per_file = 3;

        let (raw_resp, backend) = self.engine.request(IpcRequest::Search(q)).await?;
        let resp = match raw_resp {
            IpcResponse::Search(r) => r,
            IpcResponse::Error { message } => bail!(message),
            other => bail!("unexpected response: {other:?}"),
        };
        let mut hits_json = Vec::new();
        for hit in resp.hits {
            let p = Path::new(&hit.full_path);
            if !scope.is_exposed(p) {
                continue;
            }
            if let Some(sk) = &sub_scope_key {
                if !is_under(&normalize_key(p), sk) {
                    continue;
                }
            }
            hits_json.push(format_search_hit(&hit));
            if hits_json.len() >= limit {
                break;
            }
        }

        Ok(json!({
            "query": raw_query,
            "mode": mode_str,
            "backend": backend,
            "exposed_roots": scope.root_strings(),
            "count": hits_json.len(),
            "elapsed_ms": (resp.elapsed_us as f64 / 1000.0 * 100.0).round() / 100.0,
            "wall_ms": round_ms(wall_start.elapsed()),
            "hits": hits_json
        }))
    }

    async fn tool_read_chunk(&self, args: &Value) -> Result<Value> {
        let wall_start = Instant::now();
        let scope = self.current_scope();
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("`path` is required")?;
        let path = scope.ensure_exposed(Path::new(raw_path))?;
        let start_line = args
            .get("line")
            .and_then(Value::as_u64)
            .map(|n| n.clamp(1, u32::MAX as u64) as u32);
        let max_lines = args
            .get("max_lines")
            .and_then(Value::as_u64)
            .unwrap_or(80)
            .clamp(1, 400) as usize;
        let anchor = args
            .get("anchor")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);

        let (resp, backend) = self
            .engine
            .request(IpcRequest::ReadChunk {
                path,
                start_line,
                max_lines,
                anchor,
            })
            .await?;
        let chunk = match resp {
            IpcResponse::Chunk(c) => c,
            IpcResponse::Error { message } => bail!(message),
            other => bail!("unexpected response: {other:?}"),
        };
        let mut out = format_chunk(&chunk);
        if let Some(obj) = out.as_object_mut() {
            obj.insert("backend".into(), json!(backend));
            obj.insert("wall_ms".into(), json!(round_ms(wall_start.elapsed())));
        }
        Ok(out)
    }

    async fn tool_backlinks(&self, args: &Value) -> Result<Value> {
        let wall_start = Instant::now();
        let scope = self.current_scope();
        let raw_path = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("`path` is required")?;
        let path = scope.ensure_exposed(Path::new(raw_path))?;
        let (resp, backend) = self.engine.request(IpcRequest::Backlinks { path }).await?;
        let bl: BacklinksResponse = match resp {
            IpcResponse::Backlinks(b) => b,
            IpcResponse::Error { message } => bail!(message),
            other => bail!("unexpected response: {other:?}"),
        };
        let items: Vec<Value> = bl
            .backlinks
            .into_iter()
            .filter(|b| scope.is_exposed(Path::new(&b.source_full_path)))
            .map(|b| {
                let citation = format_citation(
                    &b.source_full_path,
                    Some(b.link.line),
                    Some(b.link.line),
                    None,
                );
                json!({
                    "source_path": b.source_full_path,
                    "title": b.source_title,
                    "line": b.link.line,
                    "col": b.link.col,
                    "context": b.link.context,
                    "citation": citation
                })
            })
            .collect();
        Ok(json!({
            "path": bl.full_path,
            "backend": backend,
            "wall_ms": round_ms(wall_start.elapsed()),
            "count": items.len(),
            "backlinks": items
        }))
    }

    async fn tool_related(&self, args: &Value) -> Result<Value> {
        let wall_start = Instant::now();
        let scope = self.current_scope();
        scope.ensure_any_exposed()?;
        let path = match args.get("path").and_then(Value::as_str) {
            Some(p) if !p.trim().is_empty() => Some(scope.ensure_exposed(Path::new(p))?),
            _ => None,
        };
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if path.is_none() && text.is_none() {
            bail!("provide either `path` or `text`");
        }
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .clamp(1, 50) as usize;

        let (resp, backend) = self
            .engine
            .request(IpcRequest::Related {
                path,
                text,
                limit: (limit * 3).clamp(10, 100),
            })
            .await?;
        let rel: RelatedResponse = match resp {
            IpcResponse::Related(r) => r,
            IpcResponse::Error { message } => bail!(message),
            other => bail!("unexpected response: {other:?}"),
        };
        let items: Vec<Value> = rel
            .items
            .into_iter()
            .filter(|it| scope.is_exposed(Path::new(&it.full_path)))
            .take(limit)
            .map(|it| {
                let reasons: Vec<&str> = it
                    .reasons
                    .iter()
                    .map(|r| match r {
                        RelatedReason::Similar => "similar",
                        RelatedReason::LinksTo => "links_to",
                        RelatedReason::LinkedFrom => "linked_from",
                    })
                    .collect();
                let citation =
                    format_citation(&it.full_path, it.line, it.line, it.anchor.as_deref());
                json!({
                    "path": it.full_path,
                    "reasons": reasons,
                    "similarity": it.similarity.map(|s| (s * 1000.0).round() / 1000.0),
                    "line": it.line,
                    "anchor": it.anchor,
                    "snippet": it.snippet,
                    "citation": citation
                })
            })
            .collect();
        Ok(json!({
            "semantic_available": rel.semantic_available,
            "backend": backend,
            "wall_ms": round_ms(wall_start.elapsed()),
            "count": items.len(),
            "items": items
        }))
    }

    async fn tool_tags(&self, args: &Value) -> Result<Value> {
        let wall_start = Instant::now();
        let scope = self.current_scope();
        scope.ensure_any_exposed()?;
        let scopes: Vec<PathBuf> = match args.get("scope").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => vec![scope.ensure_exposed(Path::new(s))?],
            _ => scope.roots().to_vec(),
        };

        if let Some(tag) = args
            .get("tag")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut seen = BTreeSet::new();
            let mut files = Vec::new();
            let mut backend = "standalone-cached";
            for sc in &scopes {
                let (resp, used) = self
                    .engine
                    .request(IpcRequest::ByTag {
                        tag: tag.to_string(),
                        scope: Some(sc.clone()),
                    })
                    .await?;
                backend = used;
                match resp {
                    IpcResponse::Notes(notes) => {
                        for n in notes {
                            if !scope.is_exposed(Path::new(&n)) {
                                continue;
                            }
                            let key = normalize_key(Path::new(&n));
                            if seen.insert(key) {
                                files.push(json!({
                                    "path": n,
                                    "citation": n
                                }));
                            }
                        }
                    }
                    IpcResponse::Error { message } => bail!(message),
                    other => bail!("unexpected response: {other:?}"),
                }
            }
            return Ok(json!({
                "tag": tag,
                "backend": backend,
                "wall_ms": round_ms(wall_start.elapsed()),
                "count": files.len(),
                "files": files
            }));
        }

        // Tag counts across exposed scopes (roots are already pruned of nested overlaps).
        let mut counts: BTreeMap<String, u64> = BTreeMap::new();
        let mut backend = "standalone-cached";
        for sc in &scopes {
            let (resp, used) = self
                .engine
                .request(IpcRequest::Tags {
                    scope: Some(sc.clone()),
                })
                .await?;
            backend = used;
            match resp {
                IpcResponse::Tags(tags) => {
                    for TagCount { tag, count } in tags {
                        *counts.entry(tag).or_insert(0) += count;
                    }
                }
                IpcResponse::Error { message } => bail!(message),
                other => bail!("unexpected response: {other:?}"),
            }
        }
        let mut sorted: Vec<(String, u64)> = counts.into_iter().collect();
        sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let list: Vec<Value> = sorted
            .into_iter()
            .map(|(tag, count)| json!({ "tag": tag, "count": count }))
            .collect();
        Ok(json!({
            "backend": backend,
            "wall_ms": round_ms(wall_start.elapsed()),
            "exposed_roots": scopes.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
            "count": list.len(),
            "tags": list
        }))
    }
}

fn format_search_hit(hit: &SearchHit) -> Value {
    let first_match_line = hit
        .context_hunks
        .iter()
        .flat_map(|h| h.lines.iter())
        .find(|l| l.is_match)
        .map(|l| l.line_number as u32);
    let (line_start, line_end, anchor, similarity) = match &hit.semantic {
        Some(m) => (
            Some(first_match_line.unwrap_or(m.line_start)),
            Some(if first_match_line.is_some() {
                first_match_line.unwrap()
            } else {
                m.line_end
            }),
            m.anchor.as_deref(),
            Some((m.similarity * 1000.0).round() / 1000.0),
        ),
        None => (first_match_line, first_match_line, None, None),
    };
    let citation = format_citation(&hit.full_path, line_start, line_end, anchor);
    let matches: Vec<Value> = hit
        .context_hunks
        .iter()
        .filter(|h| !h.lines.is_empty())
        .map(|h| {
            let ls = h.lines.first().map(|l| l.line_number).unwrap_or(0);
            let le = h.lines.last().map(|l| l.line_number).unwrap_or(0);
            let lines: Vec<String> = h
                .lines
                .iter()
                .map(|l| {
                    let mark = if l.is_match { ":" } else { "-" };
                    format!("{}{mark} {}", l.line_number, l.text)
                })
                .collect();
            json!({
                "line_start": ls,
                "line_end": le,
                "lines": lines
            })
        })
        .collect();
    json!({
        "path": hit.full_path,
        "citation": citation,
        "online": hit.online,
        "line_start": line_start,
        "line_end": line_end,
        "anchor": anchor,
        "similarity": similarity,
        "match_count": hit.match_count,
        "matches": matches
    })
}

fn format_chunk(chunk: &ChunkReadResult) -> Value {
    let citation = format_citation(
        &chunk.full_path,
        (chunk.line_start > 0).then_some(chunk.line_start),
        (chunk.line_end > 0).then_some(chunk.line_end),
        chunk.anchor.as_deref(),
    );
    let numbered: String = if chunk.line_start == 0 {
        String::new()
    } else {
        chunk
            .text
            .lines()
            .enumerate()
            .map(|(i, l)| format!("{}: {l}", chunk.line_start + i as u32))
            .collect::<Vec<_>>()
            .join("\n")
    };
    json!({
        "path": chunk.full_path,
        "citation": citation,
        "line_start": chunk.line_start,
        "line_end": chunk.line_end,
        "total_lines": chunk.total_lines,
        "anchor": chunk.anchor,
        "has_more": chunk.has_more,
        "text": numbered
    })
}

fn tool_ok(data: Value) -> Value {
    let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| data.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false
    })
}

fn tool_error(msg: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": msg }],
        "isError": true
    })
}

fn json_rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use magni_core::IgnoreRules;
    use magni_fs::{inspect_root, scan_root};
    use magni_index::IndexManager;

    #[test]
    fn scope_enforces_prefix_boundaries_traversal_and_pruning() {
        let dir = tempfile::tempdir().unwrap();
        let allowed = dir.path().join("notes");
        let nested = allowed.join("sub");
        let sibling = dir.path().join("notes2");
        let secret = dir.path().join("secret");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::create_dir_all(&secret).unwrap();

        // Nested child root is pruned in favor of its parent.
        let scope = McpScope::from_roots(vec![nested.clone(), allowed.clone()]);
        assert_eq!(scope.roots().len(), 1);

        assert!(scope.is_exposed(&allowed.join("a.md")));
        assert!(scope.is_exposed(&nested.join("b.md")));
        // Sibling with matching string prefix ("notes2" vs "notes") MUST NOT match.
        assert!(!scope.is_exposed(&sibling.join("leak.md")));
        // Parent traversal out of exposed dir MUST NOT match.
        assert!(!scope.is_exposed(&allowed.join("..").join("secret").join("private.md")));
        assert!(scope.ensure_exposed(&secret.join("private.md")).is_err());
    }

    #[test]
    fn config_persists_expose_and_unexpose() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("vault_a");
        let b = dir.path().join("vault_b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();

        let mut cfg = load_config(dir.path());
        assert!(cfg.exposed.is_empty());
        assert!(cfg.expose(a.clone()));
        assert!(!cfg.expose(a.clone())); // duplicate ignored
        assert!(cfg.expose(b.clone()));
        save_config(&cfg, dir.path()).unwrap();

        let reloaded = load_config(dir.path());
        assert_eq!(reloaded.exposed.len(), 2);
        let mut reloaded = reloaded;
        assert!(reloaded.unexpose(&a));
        assert!(!reloaded.unexpose(&a));
        save_config(&reloaded, dir.path()).unwrap();
        assert_eq!(load_config(dir.path()).exposed.len(), 1);
    }

    #[tokio::test]
    async fn mcp_protocol_and_all_five_tools_enforce_exposure_and_citations() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        let root = dir.path().join("workspace");
        let exposed = root.join("public_vault");
        let secret = root.join("private_vault");
        std::fs::create_dir_all(exposed.join(".obsidian")).unwrap();
        std::fs::create_dir_all(secret.join(".obsidian")).unwrap();

        let alpha = exposed.join("alpha.md");
        let beta = exposed.join("beta.md");
        let secret_note = secret.join("secret.md");
        std::fs::write(
            &alpha,
            "---\ntags: [shared, public_only]\n---\n# Alpha Guide\n\n## Architecture\nMyMagni indexes notes locally.\nSee [[beta]] for details.\n",
        )
        .unwrap();
        std::fs::write(
            &beta,
            "# Beta Reference\n\nDetailed notes referenced by [[alpha]].\n",
        )
        .unwrap();
        std::fs::write(
            &secret_note,
            "---\ntags: [shared, top_secret]\n---\n# Private\n\nMyMagni secret password alpha.\n",
        )
        .unwrap();

        // Index the whole workspace (both public_vault and private_vault are indexed),
        // but expose ONLY public_vault to MCP!
        let cfg = MagniConfig {
            data_dir: data_dir.clone(),
            ..MagniConfig::default()
        };
        let mgr = IndexManager::new(data_dir.clone());
        let ignore = IgnoreRules::from_config(&cfg);
        let vol = inspect_root(&root);
        let (records, _) = scan_root(&root, &ignore).unwrap();
        mgr.upsert_volume_scan(vol.clone(), records.clone(), true).unwrap();
        mgr.index_volume_content(&vol.id, &root, &records).unwrap();
        mgr.index_volume_links(&vol.id).unwrap();
        mgr.save_dirty_links(Some(&vol.id)).unwrap();
        mgr.persist_volume(&vol.id).unwrap();
        mgr.flush_all().unwrap();

        let scope = McpScope::from_roots(vec![exposed.clone()]);
        let server = McpServer::new(cfg.clone(), true, scope);

        // 1. initialize + notification + ping + tools/list
        let init: Value = serde_json::from_str(
            &server
                .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "mymagni");
        assert!(
            server
                .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .await
                .is_none()
        );
        let list: Value = serde_json::from_str(
            &server
                .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
                .await
                .unwrap(),
        )
        .unwrap();
        let tool_names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(tool_names, vec!["search", "read_chunk", "backlinks", "related", "tags"]);

        let call = |name: &str, args: Value| {
            let server = &server;
            let req = json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "tools/call",
                "params": { "name": name, "arguments": args }
            })
            .to_string();
            async move {
                let raw = server.handle_line(&req).await.unwrap();
                let v: Value = serde_json::from_str(&raw).unwrap();
                let is_err = v["result"]["isError"].as_bool().unwrap();
                let txt = v["result"]["content"][0]["text"].as_str().unwrap().to_string();
                (is_err, txt)
            }
        };

        // 2. search: matches alpha.md (with citation), NEVER leaks secret.md!
        let (is_err, txt) = call("search", json!({ "query": "MyMagni", "mode": "content" })).await;
        assert!(!is_err, "{txt}");
        let res: Value = serde_json::from_str(&txt).unwrap();
        assert_eq!(res["count"], 1);
        assert!(res["hits"][0]["path"].as_str().unwrap().ends_with("alpha.md"));
        assert!(res["hits"][0]["citation"].as_str().unwrap().contains(":L"));
        assert!(!txt.contains("secret.md"));

        // 3. read_chunk: allowed file with heading anchor works; secret file denied!
        let (is_err, txt) = call(
            "read_chunk",
            json!({ "path": alpha, "anchor": "Architecture", "max_lines": 5 }),
        )
        .await;
        assert!(!is_err, "{txt}");
        let res: Value = serde_json::from_str(&txt).unwrap();
        assert_eq!(res["anchor"], "Architecture");
        assert!(res["citation"].as_str().unwrap().contains("Architecture"));
        assert!(res["text"].as_str().unwrap().contains("MyMagni indexes notes locally."));

        let (is_err, txt) = call("read_chunk", json!({ "path": secret_note })).await;
        assert!(is_err);
        assert!(txt.contains("access denied"));

        // 4. backlinks: beta.md is linked from alpha.md (with line citation).
        let (is_err, txt) = call("backlinks", json!({ "path": beta })).await;
        assert!(!is_err, "{txt}");
        let res: Value = serde_json::from_str(&txt).unwrap();
        assert_eq!(res["count"], 1);
        assert!(res["backlinks"][0]["source_path"].as_str().unwrap().ends_with("alpha.md"));
        assert!(res["backlinks"][0]["citation"].as_str().unwrap().contains(":L"));

        // 5. related: beta.md returns link neighbour alpha.md; secret_note denied.
        let (is_err, txt) = call("related", json!({ "path": beta })).await;
        assert!(!is_err, "{txt}");
        let res: Value = serde_json::from_str(&txt).unwrap();
        assert_eq!(res["count"], 1);
        assert!(res["items"][0]["path"].as_str().unwrap().ends_with("alpha.md"));

        let (is_err, _) = call("related", json!({ "path": secret_note })).await;
        assert!(is_err);

        // 6. tags: only public_vault tags appear (top_secret never leaks; shared counts 1, not 2!).
        let (is_err, txt) = call("tags", json!({})).await;
        assert!(!is_err, "{txt}");
        assert!(txt.contains("public_only"));
        assert!(!txt.contains("top_secret"));
        let res: Value = serde_json::from_str(&txt).unwrap();
        let shared = res["tags"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["tag"] == "shared")
            .unwrap();
        assert_eq!(shared["count"], 1);

        let (is_err, txt) = call("tags", json!({ "tag": "shared" })).await;
        assert!(!is_err, "{txt}");
        let res: Value = serde_json::from_str(&txt).unwrap();
        assert_eq!(res["count"], 1);
        assert!(res["files"][0]["path"].as_str().unwrap().ends_with("alpha.md"));

        // 7. Empty allowlist fails closed.
        let empty = McpServer::new(cfg.clone(), true, McpScope::from_roots(vec![]));
        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "search", "arguments": { "query": "MyMagni" } }
        })
        .to_string();
        let raw = empty.handle_line(&req).await.unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["result"]["isError"], true);
        assert!(v["result"]["content"][0]["text"].as_str().unwrap().contains("no collections are exposed"));

        // 8. Live server reloads `<data_dir>/mcp.json` on every call without restarting, reports
        // backend/wall_ms metadata, and sees live text edits immediately through cached IndexManager.
        let live = McpServer::new_live(cfg.clone(), true, vec![]);
        let raw = live.handle_line(&req).await.unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["result"]["isError"], true);

        let mut mcfg = McpConfig::default();
        mcfg.expose(exposed.clone());
        save_config(&mcfg, &data_dir).unwrap();
        let raw = live.handle_line(&req).await.unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["result"]["isError"], false);
        let search_body: Value =
            serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(search_body["backend"], "standalone-cached");
        assert!(search_body["wall_ms"].as_f64().is_some());

        // Edit alpha.md on disk after IndexManager is already warm in cache: read_chunk sees it immediately.
        std::fs::write(
            &alpha,
            "---\ntags: [shared, public_only]\n---\n# Alpha Guide\n\n## Architecture\nMyMagni live edited line!\nSee [[beta]] for details.\n",
        )
        .unwrap();
        let read_req = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "read_chunk", "arguments": { "path": alpha, "anchor": "Architecture", "max_lines": 5 } }
        })
        .to_string();
        let raw = live.handle_line(&read_req).await.unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["result"]["isError"], false);
        let chunk_body: Value =
            serde_json::from_str(v["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(chunk_body["backend"], "standalone-cached");
        assert!(chunk_body["text"].as_str().unwrap().contains("MyMagni live edited line!"));

        mcfg.unexpose(&exposed);
        save_config(&mcfg, &data_dir).unwrap();
        let raw = live.handle_line(&req).await.unwrap();
        let v: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["result"]["isError"], true);
    }
}
