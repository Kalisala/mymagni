mod mcp;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use magni_core::{
    DriveKind, FileAnnotations, FileRecord, FilesystemKind, HighlightInput, IgnoreRules,
    ImportMode, LinkTarget, MagniConfig, OnlineFilter, Query, QueryMode, RelatedReason, SearchResponse, VolumeId,
    VolumeInfo,
};
use magni_fs::ntfs::{DEFAULT_USN_PIPE, UsnCursorStore, query_usn_journal_direct};
use magni_fs::{discover_mounted_volumes, inspect_root, scan_root};
use magni_index::{ContentBatchStats, IndexManager};
use magni_ipc::usn::{UsnRequest, UsnResponse, send_usn_request};
use magni_ipc::{IpcRequest, IpcResponse, PROTO_VERSION, send_request};
use std::path::PathBuf;
use std::time::Instant;

#[derive(Debug, Parser)]
#[command(
    name = "magni",
    about = "MyMagni — ultra-fast machine-wide filename & context-match search (NTFS, exFAT & offline drives)"
)]
struct Cli {
    /// Override persisted index data directory.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    /// Override Named Pipe / IPC endpoint.
    #[arg(long, global = true)]
    pipe: Option<String>,

    /// Bypass running daemon and operate directly against local index snapshots.
    #[arg(long, global = true)]
    standalone: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Search filenames (default) or contents (`-c` / `-r`).
    Search {
        /// Query terms and filters (ext:, in:, vol:, size:, modified:, online:only, -exclude).
        query: Vec<String>,

        /// Search inside file contents (Tier 2 trigram index + context lines).
        #[arg(short = 'c', long)]
        content: bool,

        /// Treat query as regex (implies content search).
        #[arg(short = 'r', long)]
        regex: bool,

        /// Hybrid: content matches fused with semantic (meaning) matches from folders with
        /// semantic search enabled (`magni semantic enable`).
        #[arg(short = 'y', long)]
        hybrid: bool,

        /// Case-sensitive matching.
        #[arg(short = 's', long)]
        case_sensitive: bool,

        /// Context lines before and after each content match.
        #[arg(short = 'C', long, default_value_t = 2)]
        context: usize,

        /// Maximum file hits to return.
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,

        /// Restrict to currently mounted/online drives only.
        #[arg(long)]
        online_only: bool,

        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Instant machine-wide content & regex search with surrounding context lines (Tier 2).
    #[command(alias = "g")]
    Grep {
        /// Query terms/pattern and filters (ext:, in:, vol:, size:, modified:, -exclude).
        query: Vec<String>,

        /// Treat the primary query as a regex pattern.
        #[arg(short = 'r', long)]
        regex: bool,

        /// Case-sensitive matching.
        #[arg(short = 's', long)]
        case_sensitive: bool,

        /// Symmetric context lines before & after each match.
        #[arg(short = 'C', long)]
        context: Option<usize>,

        /// Context lines before each match.
        #[arg(short = 'B', long)]
        before: Option<usize>,

        /// Context lines after each match.
        #[arg(short = 'A', long)]
        after: Option<usize>,

        /// Filter by comma-separated extensions (e.g. --ext rs,ts,md).
        #[arg(long)]
        ext: Option<String>,

        /// Filter by path substring.
        #[arg(long = "in")]
        in_path: Option<String>,

        /// Maximum matching files to return.
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,

        /// Maximum matched lines shown per file.
        #[arg(short = 'm', long, default_value_t = 5)]
        max_matches: usize,

        /// Restrict to currently mounted/online drives only.
        #[arg(long)]
        online_only: bool,

        /// Disable ANSI color output.
        #[arg(long)]
        no_color: bool,

        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,
    },

    /// Scan and index a drive or directory (Tier 1 filenames + Tier 2 content trigrams).
    Index {
        /// Drive root (e.g. E:\) or folder path to scan.
        path: PathBuf,

        /// Do not attach a live watcher in the daemon.
        #[arg(long)]
        no_watch: bool,

        /// Index filenames & metadata only (skip Tier 2 content indexing).
        #[arg(long)]
        filename_only: bool,
    },

    /// Compact Tier 2 content trigram shards and purge tombstones.
    Compact,

    /// List detected OS volumes (NTFS, exFAT, removable) and indexed/offline partitions.
    Volumes,

    /// Release watcher handles and mark a volume offline for clean Safe Eject.
    Eject {
        /// Volume ID (from `magni volumes`).
        volume_id: String,
    },

    /// Inspect NTFS MFT / USN Journal service status, cursors, or probe a drive.
    Usn {
        #[command(subcommand)]
        action: UsnCommands,
    },

    /// Show daemon and Tier 1 / Tier 2 index statistics.
    Status,

    /// Show which notes link to a note or attachment (backlinks).
    Backlinks {
        /// Note or attachment path.
        path: PathBuf,
    },

    /// Show the links written in a note and where each one resolves.
    Links {
        /// Note path.
        path: PathBuf,
    },

    /// List tags (note tags + MyMagni tags) everywhere, or in the collection / folder at PATH.
    Tags {
        /// A path inside a collection (limits to that collection) or a folder.
        path: Option<PathBuf>,
        /// List the files carrying this tag (nested tags included) instead of tag counts.
        #[arg(long)]
        tag: Option<String>,
    },

    /// List note collections, or add / remove a manual one.
    Collections {
        #[command(subcommand)]
        action: Option<CollectionCommands>,
    },

    /// Attach tags to a file (stored beside the file in MyMagni; the file is not modified).
    Tag {
        path: PathBuf,
        #[arg(required = true)]
        tags: Vec<String>,
    },

    /// Remove MyMagni tags from a file.
    Untag {
        path: PathBuf,
        #[arg(required = true)]
        tags: Vec<String>,
    },

    /// Show, set (`magni note FILE "text"`, `-` reads stdin) or clear a file's note.
    Note {
        path: PathBuf,
        text: Option<String>,
        #[arg(long, conflicts_with = "text")]
        clear: bool,
    },

    /// File annotations: show, highlights, missing files, export / import.
    Annot {
        #[command(subcommand)]
        action: AnnotCommands,
    },

    /// Semantic (meaning-based) search: opt folders in, see progress, fetch the model.
    Semantic {
        #[command(subcommand)]
        action: Option<SemanticCommands>,
    },

    /// Files related to a note (similar meaning + links), or to `--text`.
    Related {
        path: Option<PathBuf>,
        /// Find files related to this text instead of a file.
        #[arg(long)]
        text: Option<String>,
        #[arg(short = 'n', long, default_value_t = 10)]
        limit: usize,
        #[arg(long)]
        json: bool,
    },

    /// Saved searches: list, add, remove, run.
    Saved {
        #[command(subcommand)]
        action: Option<SavedCommands>,
    },

    /// Read-only MCP (Model Context Protocol) stdio server and collection allowlist.
    Mcp {
        /// Expose folder(s) for this MCP server session (in addition to `magni mcp expose`).
        #[arg(long = "expose")]
        expose: Vec<PathBuf>,
        #[command(subcommand)]
        action: Option<McpCommands>,
    },

    /// Ask a question over retrieved K4 chunks with inline citations (BYO API key or local model).
    Ask {
        #[command(subcommand)]
        action: Option<AskCommands>,
        /// Question to answer (e.g. `magni ask "What drove Q3 revenue?"`).
        question: Vec<String>,
        /// Restrict retrieval to files inside this folder.
        #[arg(long)]
        scope: Option<PathBuf>,
        /// Number of source chunks to pass to the model (default from config, 6).
        #[arg(short = 'k', long)]
        top_k: Option<usize>,
        /// Override provider (`openai-compatible` or `anthropic`).
        #[arg(long)]
        provider: Option<String>,
        /// Override LLM base URL (e.g. `http://localhost:11434/v1`).
        #[arg(long)]
        endpoint: Option<String>,
        /// Override model name (e.g. `qwen2.5:7b`, `gpt-4o-mini`).
        #[arg(short = 'm', long)]
        model: Option<String>,
        /// Retrieve and print cited source chunks without calling an LLM.
        #[arg(long)]
        sources_only: bool,
        #[arg(long)]
        json: bool,
    },

    /// Build/inspect the auto-labeled Knowledge Map (topics, links, and content similarity).
    Map {
        /// Optional folder scope.
        #[arg(long)]
        scope: Option<PathBuf>,
        /// Hide explicit `[[wikilink]]` edges.
        #[arg(long)]
        no_links: bool,
        /// Hide auto-extracted topic/tag hub nodes.
        #[arg(long)]
        no_topics: bool,
        /// Hide content-similarity edges.
        #[arg(long)]
        no_similar: bool,
        /// Hide unconnected orphan nodes.
        #[arg(long)]
        no_orphans: bool,
        /// Re-extract auto-labels instead of reusing cached ones.
        #[arg(long)]
        rebuild_labels: bool,
        #[arg(long)]
        json: bool,
    },

    /// Stop the running `magnid` daemon.
    Stop,

    /// Benchmark Tier 1 filename scanning and query latency.
    Bench {
        /// Number of synthetic files to generate if `--dir` is omitted.
        #[arg(long, default_value_t = 250_000)]
        count: usize,

        /// Optional real directory to scan & benchmark instead of synthetic data.
        #[arg(long)]
        dir: Option<PathBuf>,

        /// Query string to benchmark.
        #[arg(long, default_value = "invoice 2026 ext:pdf")]
        query: String,
    },

    /// Benchmark Tier 2 content trigram indexing throughput & context-match query latency.
    BenchContent {
        /// Directory to scan and index into a temporary Tier 2 benchmark store.
        #[arg(long)]
        dir: PathBuf,

        /// Query string to benchmark.
        #[arg(long)]
        query: String,

        /// Treat query as regex.
        #[arg(short = 'r', long)]
        regex: bool,

        /// Context lines around each match.
        #[arg(short = 'C', long, default_value_t = 2)]
        context: usize,
    },
}

#[derive(Debug, Subcommand)]
enum CollectionCommands {
    /// Treat a folder as a note collection (links resolve inside it).
    Add { path: PathBuf },
    /// Stop treating a manually added folder as a note collection.
    Remove { path: PathBuf },
}

#[derive(Debug, Subcommand)]
enum AnnotCommands {
    /// Show a file's tags, note and highlights.
    Show {
        path: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Highlight a passage of a file.
    Highlight {
        path: PathBuf,
        /// The exact highlighted text.
        quote: String,
        #[arg(long)]
        page: Option<u32>,
        #[arg(long)]
        comment: Option<String>,
        #[arg(long)]
        color: Option<String>,
    },
    /// Delete a highlight by id (see `magni annot show`).
    Unhighlight { id: i64 },
    /// List annotated files that disappeared and were not re-found by content.
    Missing,
    /// Forget annotations of missing files.
    Prune {
        /// Only those missing for more than N days.
        #[arg(long)]
        older_than_days: Option<u32>,
    },
    /// Write every annotation as JSON (to FILE, or stdout).
    Export { file: Option<PathBuf> },
    /// Load a JSON export (merging by default).
    Import {
        file: PathBuf,
        /// Wipe existing annotations first instead of merging.
        #[arg(long)]
        replace: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SemanticCommands {
    /// Show folders, progress and model state (default).
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Enable semantic search for a folder (downloads the ~135 MB model once, verified).
    Enable { path: PathBuf },
    /// Disable semantic search for a folder and delete its vectors.
    Disable { path: PathBuf },
    /// Download the model and ONNX Runtime now.
    Setup,
    /// Embed pending documents in the foreground (standalone; the daemon does this itself).
    Index,
}

#[derive(Debug, Subcommand)]
enum SavedCommands {
    /// Save (or overwrite) a named search.
    Add {
        name: String,
        query: String,
        /// filename (default), content, regex or hybrid.
        #[arg(long)]
        mode: Option<String>,
        /// Limit to paths containing this (an `in:` filter).
        #[arg(long)]
        scope: Option<String>,
    },
    Remove { name: String },
    /// Run a saved search.
    Run {
        name: String,
        #[arg(short = 'n', long, default_value_t = 30)]
        limit: usize,
    },
}

#[derive(Debug, Subcommand)]
enum McpCommands {
    /// Start the read-only stdio MCP server (default when no subcommand is given).
    Serve {
        /// Expose folder(s) for this MCP server session (in addition to `magni mcp expose`).
        #[arg(long = "expose")]
        expose: Vec<PathBuf>,
    },
    /// Show collections currently exposed to MCP.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Expose a collection or folder to the MCP server (saved in `<data>/mcp.json`).
    Expose { path: PathBuf },
    /// Remove a collection or folder from the MCP allowlist.
    Unexpose { path: PathBuf },
}

#[derive(Debug, Subcommand)]
enum AskCommands {
    /// View or update K6 LLM settings (`<data>/ask.json`).
    Config {
        /// Apply a named preset (`ollama`, `lmstudio`, `openai`, `anthropic`).
        #[arg(long)]
        preset: Option<String>,
        /// Provider kind (`openai-compatible` or `anthropic`).
        #[arg(long)]
        provider: Option<String>,
        /// Base URL (e.g. `http://localhost:11434/v1`, `https://api.openai.com/v1`).
        #[arg(long)]
        endpoint: Option<String>,
        /// Model name (e.g. `qwen2.5:7b`, `gpt-4o-mini`, `claude-sonnet-4-20250514`).
        #[arg(long)]
        model: Option<String>,
        /// Environment variable holding the API key (preferred over storing raw keys).
        #[arg(long)]
        api_key_env: Option<String>,
        /// Store a raw API key in `<data>/ask.json` (prefer `--api-key-env`).
        #[arg(long)]
        api_key: Option<String>,
        /// Remove any stored raw API key from `<data>/ask.json`.
        #[arg(long)]
        clear_api_key: bool,
        /// Default number of source chunks retrieved per question.
        #[arg(long)]
        top_k: Option<usize>,
        /// Default maximum lines read per source chunk.
        #[arg(long)]
        max_lines: Option<usize>,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum UsnCommands {
    /// Check `magni-usn-svc` bridge availability and list saved USN cursors.
    Status {
        /// Override USN bridge Named Pipe.
        #[arg(long, default_value = DEFAULT_USN_PIPE)]
        usn_pipe: String,
    },
    /// Probe NTFS USN Journal metadata on a drive (e.g. `magni usn probe C`).
    Probe {
        /// Drive letter (e.g. C or C:\).
        drive: String,
        /// Override USN bridge Named Pipe.
        #[arg(long, default_value = DEFAULT_USN_PIPE)]
        usn_pipe: String,
    },
}

fn main() -> Result<()> {
    // Run on a dedicated 8 MiB stack and heap-box the CLI dispatch future so unoptimized
    // debug builds on Windows (1 MiB default main stack) never overflow.
    std::thread::Builder::new()
        .name("magni-main".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(8 * 1024 * 1024)
                .build()?
                .block_on(Box::pin(async_main()))
        })?
        .join()
        .unwrap_or_else(|_| bail!("magni-main thread panicked"))
}

async fn async_main() -> Result<()> {
    let cli = Cli::parse();
    let mut config = MagniConfig::default();
    if let Some(dir) = cli.data_dir {
        config.data_dir = dir;
    }
    if let Some(pipe) = cli.pipe {
        config.pipe_name = pipe;
    }

    match cli.command {
        Commands::Search {
            query,
            content,
            regex,
            hybrid,
            case_sensitive,
            context,
            limit,
            online_only,
            json,
        } => {
            let raw = query.join(" ");
            let mode = if regex {
                QueryMode::Regex
            } else if hybrid {
                QueryMode::Hybrid
            } else if content {
                QueryMode::Content
            } else {
                QueryMode::Filename
            };
            let mut q = if regex && !raw.contains("re:") {
                let mut parsed = Query::parse_with_mode("", QueryMode::Regex);
                parsed.raw = raw.clone();
                parsed.regex_patterns.push(raw);
                parsed
            } else {
                Query::parse_with_mode(&raw, mode)
            };
            q.limit = limit;
            q.before_context = context;
            q.after_context = context;
            if case_sensitive {
                q.case_sensitive = true;
            }
            if online_only {
                q.online_filter = OnlineFilter::OnlineOnly;
            }

            let resp = execute_query(&config, cli.standalone, &q).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if q.mode == QueryMode::Filename {
                print_filename_results(&resp);
            } else {
                print_content_results(&resp, true);
            }
        }

        Commands::Grep {
            query,
            regex,
            case_sensitive,
            context,
            before,
            after,
            ext,
            in_path,
            limit,
            max_matches,
            online_only,
            no_color,
            json,
        } => {
            let raw = query.join(" ");
            let mut q = if regex && !raw.contains("re:") {
                let mut parsed = Query::parse_with_mode("", QueryMode::Regex);
                parsed.raw = raw.clone();
                parsed.regex_patterns.push(raw);
                parsed
            } else {
                Query::parse_with_mode(&raw, QueryMode::Content)
            };

            if let Some(c) = context {
                q.before_context = c;
                q.after_context = c;
            }
            if let Some(b) = before {
                q.before_context = b;
            }
            if let Some(a) = after {
                q.after_context = a;
            }
            if let Some(exts) = ext {
                for e in exts.split(',').filter(|s| !s.is_empty()) {
                    q.extensions
                        .push(e.trim_start_matches('.').to_ascii_lowercase());
                }
            }
            if let Some(p) = in_path {
                q.path_filters
                    .push(p.replace('\\', "/").to_ascii_lowercase());
            }
            if case_sensitive {
                q.case_sensitive = true;
            }
            if online_only {
                q.online_filter = OnlineFilter::OnlineOnly;
            }
            q.limit = limit;
            q.max_matches_per_file = max_matches;

            let resp = execute_query(&config, cli.standalone, &q).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else {
                print_content_results(&resp, !no_color);
            }
        }

        Commands::Index {
            path,
            no_watch,
            filename_only,
        } => {
            let index_content = !filename_only;
            if !cli.standalone {
                if let Ok(resp) = send_request(
                    &config.pipe_name,
                    &IpcRequest::IndexPath {
                        path: path.clone(),
                        watch: !no_watch,
                        index_content,
                    },
                )
                .await
                {
                    match resp {
                        IpcResponse::Indexed(s) => {
                            println!(
                                "Indexed {} [{} | {} | {}] in {} ms (+{} added, ~{} updated, -{} removed, ={} unchanged)",
                                s.volume.display_name(),
                                s.volume.id,
                                s.volume.filesystem,
                                s.scan_backend,
                                s.scan_elapsed_ms,
                                s.added,
                                s.updated,
                                s.removed,
                                s.unchanged
                            );
                            if let Some(c) = s.content {
                                print_content_batch_stats(&c);
                            }
                            if let Some(l) = s.links {
                                print_link_batch_stats(&l);
                            }
                            return Ok(());
                        }
                        IpcResponse::Error { message } => bail!(message),
                        _ => {}
                    }
                }
            }

            // Standalone indexing fallback (persists Tier 1 + Tier 2 to data_dir).
            let ignore = IgnoreRules::from_config(&config);
            let mgr = IndexManager::with_max_content_bytes(
                config.data_dir.clone(),
                config.max_content_file_bytes,
            );
            let _ = mgr.load_from_disk();
            let vol = inspect_root(&path);
            let (records, scan_stats) = scan_root(&path, &ignore)?;
            let delta = mgr.upsert_volume_scan(vol.clone(), records.clone(), true)?;
            println!(
                "Indexed (standalone) {} [{} | {}] in {} ms (+{} added, ~{} updated, -{} removed, ={} unchanged)",
                vol.display_name(),
                vol.id,
                vol.filesystem,
                scan_stats.elapsed_ms,
                delta.added,
                delta.updated,
                delta.removed,
                delta.unchanged
            );
            if index_content {
                let root_path = vol.mount_point.as_deref().unwrap_or(path.as_path());
                let cstats = mgr.index_volume_content(&vol.id, root_path, &records)?;
                print_content_batch_stats(&cstats);
            }
            let lstats = mgr.index_volume_links(&vol.id)?;
            mgr.save_dirty_links(Some(&vol.id))?;
            print_link_batch_stats(&lstats);
        }

        Commands::Compact => {
            if !cli.standalone {
                if let Ok(resp) = send_request(&config.pipe_name, &IpcRequest::Compact).await {
                    match resp {
                        IpcResponse::Ack { message } => {
                            println!("{message}");
                            return Ok(());
                        }
                        IpcResponse::Error { message } => bail!(message),
                        _ => {}
                    }
                }
            }
            let mgr = IndexManager::new(config.data_dir.clone());
            mgr.load_from_disk()?;
            let n = mgr.compact_all()?;
            println!("Compacted {n} volume content index(es) (standalone)");
        }

        Commands::Volumes => {
            println!("=== Detected Mounted OS Volumes ===");
            let os_vols = discover_mounted_volumes();
            if os_vols.is_empty() {
                println!("  (none detected)");
            } else {
                for v in &os_vols {
                    let i = &v.info;
                    println!(
                        "  {:<6} {:<18} {:<8} {:<10} id={}  usn={}",
                        i.last_mount_point.display(),
                        if i.label.is_empty() {
                            "(no label)"
                        } else {
                            &i.label
                        },
                        i.filesystem,
                        i.drive_kind,
                        i.id,
                        if i.filesystem.supports_usn_journal() {
                            "supported"
                        } else {
                            "portable"
                        }
                    );
                }
            }

            println!("\n=== Indexed Volumes (Online & Offline) ===");
            let indexed = if !cli.standalone {
                match send_request(&config.pipe_name, &IpcRequest::ListVolumes).await {
                    Ok(IpcResponse::Volumes(v)) => v,
                    _ => load_volumes_standalone(&config)?,
                }
            } else {
                load_volumes_standalone(&config)?
            };

            if indexed.is_empty() {
                println!("  (no indexed volumes yet — run `magni index <path>`)");
            } else {
                for v in indexed {
                    let state = if v.online { "ONLINE " } else { "OFFLINE" };
                    println!(
                        "  [{}] {:<18} {:<8} {:>9} files  mount={}  id={}",
                        state,
                        v.display_name(),
                        v.filesystem,
                        v.indexed_files,
                        v.last_mount_point.display(),
                        v.id
                    );
                }
            }
        }

        Commands::Eject { volume_id } => {
            let resp = send_request(
                &config.pipe_name,
                &IpcRequest::PrepareEject {
                    volume_id: VolumeId(volume_id),
                },
            )
            .await?;
            match resp {
                IpcResponse::Ack { message } => println!("{message}"),
                IpcResponse::Error { message } => bail!(message),
                other => println!("{other:?}"),
            }
        }

        Commands::Usn { action } => match action {
            UsnCommands::Status { usn_pipe } => {
                match send_usn_request(&usn_pipe, &UsnRequest::Ping).await {
                    Ok(UsnResponse::Pong { service_version }) => {
                        println!("USN Service:     RUNNING (v{service_version} at {usn_pipe})");
                    }
                    _ => {
                        println!(
                            "USN Service:     NOT RUNNING (zero-admin portable scanner active; run `magni-usn-svc install` as Admin for Turbo NTFS MFT)"
                        );
                    }
                }
                let store = UsnCursorStore::new(&config.data_dir);
                let cursors = store.list_all()?;
                if cursors.is_empty() {
                    println!("Saved cursors:   (none)");
                } else {
                    println!("Saved cursors:");
                    for c in cursors {
                        println!(
                            "  {}:\\  id={}  journal={:#x}  next_usn={}",
                            c.drive, c.volume_id, c.journal_id, c.next_usn
                        );
                    }
                }
            }
            UsnCommands::Probe { drive, usn_pipe } => {
                let ch = drive
                    .chars()
                    .find(|c| c.is_ascii_alphabetic())
                    .ok_or_else(|| anyhow::anyhow!("invalid drive letter: `{drive}`"))?
                    .to_ascii_uppercase();

                let info = match send_usn_request(&usn_pipe, &UsnRequest::QueryJournal { drive: ch })
                    .await
                {
                    Ok(UsnResponse::Journal(j)) => Ok(("magni-usn-svc", j)),
                    Ok(UsnResponse::Error { message }) => Err(message),
                    _ => query_usn_journal_direct(ch)
                        .map(|j| ("direct-ioctl", j))
                        .map_err(|e| e.to_string()),
                };

                match info {
                    Ok((via, j)) => {
                        println!("NTFS USN Journal on {}:\\ (via {via}):", j.drive);
                        println!("  Journal ID:       {:#018x}", j.journal_id);
                        println!("  First USN:        {}", j.first_usn);
                        println!("  Lowest Valid USN: {}", j.lowest_valid_usn);
                        println!("  Next USN:         {}", j.next_usn);
                        println!("  Max Size:         {}", format_size(j.maximum_size));
                    }
                    Err(msg) => {
                        println!("Could not open NTFS USN journal on {ch}:\\: {msg}");
                        println!(
                            "Note: MyMagni automatically uses the fast zero-admin portable scanner for non-elevated NTFS and all exFAT/FAT32 drives."
                        );
                    }
                }
            }
        },

        Commands::Status => {
            if !cli.standalone {
                if let Ok(IpcResponse::Status {
                    index,
                    active_watchers,
                }) = send_request(&config.pipe_name, &IpcRequest::Status).await
                {
                    println!("Daemon:          RUNNING ({})", config.pipe_name);
                    println!("Tier 1 files:    {}", index.total_files);
                    println!(
                        "Volumes:         {} ({} online, {} offline)",
                        index.total_volumes, index.online_volumes, index.offline_volumes
                    );
                    println!(
                        "Tier 2 content:  {} docs | {} shard(s) | {} L0 pending | {} on disk",
                        index.content_docs,
                        index.content_shards,
                        index.content_l0_docs,
                        format_size(index.content_disk_bytes)
                    );
                    println!(
                        "Rich doc cache:  {} docs | {} zstd-compressed",
                        index.cached_text_docs,
                        format_size(index.cached_text_bytes)
                    );
                    println!("Active watchers: {}", active_watchers);
                    println!("Data dir:        {}", index.data_dir.display());
                    return Ok(());
                }
            }
            let mgr = IndexManager::new(config.data_dir.clone());
            let _ = mgr.load_from_disk();
            let mounted: Vec<_> = discover_mounted_volumes()
                .into_iter()
                .map(|d| d.info)
                .collect();
            mgr.sync_mounted_volumes(&mounted);
            let s = mgr.status();
            println!("Daemon:          STOPPED (showing persisted snapshots)");
            println!("Tier 1 files:    {}", s.total_files);
            println!(
                "Volumes:         {} ({} online, {} offline)",
                s.total_volumes, s.online_volumes, s.offline_volumes
            );
            println!(
                "Tier 2 content:  {} docs | {} shard(s) | {} on disk",
                s.content_docs,
                s.content_shards,
                format_size(s.content_disk_bytes)
            );
            println!(
                "Rich doc cache:  {} docs | {} zstd-compressed",
                s.cached_text_docs,
                format_size(s.cached_text_bytes)
            );
            println!(
                "Link graph:      {} collection(s) | {} note(s)",
                s.link_collections, s.link_notes
            );
            println!("Data dir:        {}", s.data_dir.display());
        }

        Commands::Stop => {
            let resp = send_request(&config.pipe_name, &IpcRequest::Shutdown).await?;
            match resp {
                IpcResponse::Ack { message } => println!("{message}"),
                IpcResponse::Error { message } => bail!(message),
                other => println!("{other:?}"),
            }
        }

        Commands::Backlinks { path } => {
            let req = IpcRequest::Backlinks { path: absolute(&path) };
            match engine_request(&config, cli.standalone, req).await? {
                IpcResponse::Backlinks(r) => {
                    println!(
                        "{} backlink(s) to {}  [collection {}] in {} µs",
                        r.backlinks.len(),
                        r.full_path,
                        r.collection_root,
                        r.elapsed_us
                    );
                    for b in &r.backlinks {
                        println!(
                            "  {}:{}:{}  {}",
                            b.source_full_path, b.link.line, b.link.col, b.link.context
                        );
                    }
                }
                other => unexpected(other)?,
            }
        }

        Commands::Links { path } => {
            let req = IpcRequest::Outlinks { path: absolute(&path) };
            match engine_request(&config, cli.standalone, req).await? {
                IpcResponse::Outlinks(r) => {
                    println!(
                        "{} link(s) in {}  [collection {}] in {} µs",
                        r.links.len(),
                        r.full_path,
                        r.collection_root,
                        r.elapsed_us
                    );
                    for o in &r.links {
                        let written = match &o.link.anchor {
                            Some(a) => format!("{}#{a}", o.link.target),
                            None => o.link.target.clone(),
                        };
                        let target = match &o.target {
                            LinkTarget::Resolved { full_path, .. } => format!("-> {full_path}"),
                            LinkTarget::Ambiguous { candidates } => {
                                format!("AMBIGUOUS: {}", candidates.join(" | "))
                            }
                            LinkTarget::Unresolved => "UNRESOLVED".to_string(),
                        };
                        println!(
                            "  {:>5}:{:<3} {:?} {}  {}",
                            o.link.line, o.link.col, o.link.kind, written, target
                        );
                    }
                }
                other => unexpected(other)?,
            }
        }

        Commands::Tags { path, tag } => {
            let scope = path.as_deref().map(absolute);
            let req = match tag {
                Some(tag) => IpcRequest::ByTag { tag, scope },
                None => IpcRequest::Tags { scope },
            };
            match engine_request(&config, cli.standalone, req).await? {
                IpcResponse::Tags(tags) => {
                    if tags.is_empty() {
                        println!("(no tags)");
                    }
                    for t in tags {
                        println!("  {:>6}  #{}", t.count, t.tag);
                    }
                }
                IpcResponse::Notes(notes) => {
                    println!("{} file(s)", notes.len());
                    for n in notes {
                        println!("  {n}");
                    }
                }
                other => unexpected(other)?,
            }
        }

        Commands::Collections { action } => {
            let req = match &action {
                None => IpcRequest::ListCollections,
                Some(CollectionCommands::Add { path }) => IpcRequest::SetCollection {
                    path: absolute(path),
                    enabled: true,
                },
                Some(CollectionCommands::Remove { path }) => IpcRequest::SetCollection {
                    path: absolute(path),
                    enabled: false,
                },
            };
            match engine_request(&config, cli.standalone, req).await? {
                IpcResponse::Collections(cols) => {
                    if cols.is_empty() {
                        println!(
                            "(no note collections — index a folder containing .obsidian/ or logseq/, or run `magni collections add <folder>`)"
                        );
                    }
                    for c in cols {
                        println!(
                            "  {:<9} {:<7} {:>6} notes {:>7} files  {}",
                            format!("{:?}", c.kind),
                            if c.online { "online" } else { "offline" },
                            c.notes,
                            c.files,
                            c.root_full_path
                        );
                    }
                }
                IpcResponse::LinksIndexed(s) => println!(
                    "Updated: {} collection(s), {} note(s) on this volume ({} parsed in {} ms)",
                    s.collections, s.notes, s.parsed, s.elapsed_ms
                ),
                other => unexpected(other)?,
            }
        }

        Commands::Tag { path, tags } => {
            let req = IpcRequest::AddTags { path: absolute(&path), tags };
            print_annotations(&expect_annotations(engine_request(&config, cli.standalone, req).await?)?);
        }

        Commands::Untag { path, tags } => {
            let req = IpcRequest::RemoveTags { path: absolute(&path), tags };
            print_annotations(&expect_annotations(engine_request(&config, cli.standalone, req).await?)?);
        }

        Commands::Note { path, text, clear } => {
            let path = absolute(&path);
            let req = if clear {
                IpcRequest::SetNote { path, note: None }
            } else if let Some(text) = text {
                let text = if text == "-" {
                    let mut buf = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)?;
                    buf
                } else {
                    text
                };
                IpcRequest::SetNote { path, note: Some(text) }
            } else {
                IpcRequest::Annotations { path }
            };
            let fa = expect_annotations(engine_request(&config, cli.standalone, req).await?)?;
            match &fa.note {
                Some(n) => println!("{}", n.body),
                None => println!("(no note)"),
            }
        }

        Commands::Annot { action } => match action {
            AnnotCommands::Show { path, json } => {
                let req = IpcRequest::Annotations { path: absolute(&path) };
                let fa = expect_annotations(engine_request(&config, cli.standalone, req).await?)?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&fa)?);
                } else {
                    print_annotations(&fa);
                }
            }
            AnnotCommands::Highlight { path, quote, page, comment, color } => {
                let req = IpcRequest::AddHighlight {
                    path: absolute(&path),
                    highlight: HighlightInput { quote, page, comment, color, ..Default::default() },
                };
                match engine_request(&config, cli.standalone, req).await? {
                    IpcResponse::Highlight(h) => println!("highlight #{} added", h.id),
                    other => unexpected(other)?,
                }
            }
            AnnotCommands::Unhighlight { id } => {
                match engine_request(&config, cli.standalone, IpcRequest::RemoveHighlight { id }).await? {
                    IpcResponse::Count(1) => println!("highlight #{id} removed"),
                    IpcResponse::Count(_) => bail!("no highlight #{id}"),
                    other => unexpected(other)?,
                }
            }
            AnnotCommands::Missing => {
                match engine_request(&config, cli.standalone, IpcRequest::MissingAnnotations).await? {
                    IpcResponse::AnnotationList(list) => {
                        if list.is_empty() {
                            println!("(no missing annotated files)");
                        }
                        for fa in list {
                            println!(
                                "  {}  [{} tag(s){}{}]",
                                if fa.full_path.is_empty() { &fa.rel_path } else { &fa.full_path },
                                fa.tags.len(),
                                if fa.note.is_some() { ", note" } else { "" },
                                if fa.highlights.is_empty() { String::new() } else { format!(", {} highlight(s)", fa.highlights.len()) },
                            );
                        }
                    }
                    other => unexpected(other)?,
                }
            }
            AnnotCommands::Prune { older_than_days } => {
                let req = IpcRequest::PruneMissingAnnotations { older_than_days };
                match engine_request(&config, cli.standalone, req).await? {
                    IpcResponse::Count(n) => println!("forgot annotations of {n} missing file(s)"),
                    other => unexpected(other)?,
                }
            }
            AnnotCommands::Export { file } => {
                match engine_request(&config, cli.standalone, IpcRequest::ExportAnnotations).await? {
                    IpcResponse::AnnotationsExport(json) => match file {
                        Some(f) => {
                            std::fs::write(&f, json)?;
                            println!("exported to {}", f.display());
                        }
                        None => println!("{json}"),
                    },
                    other => unexpected(other)?,
                }
            }
            AnnotCommands::Import { file, replace } => {
                let json = std::fs::read_to_string(&file)?;
                let mode = if replace { ImportMode::Replace } else { ImportMode::Merge };
                match engine_request(&config, cli.standalone, IpcRequest::ImportAnnotations { json, mode }).await? {
                    IpcResponse::AnnotationsImported(s) => println!(
                        "imported {} file(s): {} tag(s), {} note(s), {} highlight(s), {} saved search(es)",
                        s.files, s.tags, s.notes, s.highlights, s.saved_searches
                    ),
                    other => unexpected(other)?,
                }
            }
        },

        Commands::Semantic { action } => {
            let action = action.unwrap_or(SemanticCommands::Status { json: false });
            let (req, json) = match action {
                SemanticCommands::Status { json } => (IpcRequest::SemanticStatus, json),
                SemanticCommands::Enable { path } => {
                    (IpcRequest::SetSemanticRoot { path: absolute(&path), enabled: true }, false)
                }
                SemanticCommands::Disable { path } => {
                    (IpcRequest::SetSemanticRoot { path: absolute(&path), enabled: false }, false)
                }
                SemanticCommands::Setup => (IpcRequest::SemanticSetup, false),
                SemanticCommands::Index => {
                    semantic_index_foreground(&config)?;
                    (IpcRequest::SemanticStatus, false)
                }
            };
            match engine_request(&config, cli.standalone, req).await? {
                IpcResponse::SemanticStatus(st) if json => println!("{}", serde_json::to_string_pretty(&st)?),
                IpcResponse::SemanticStatus(st) => print_semantic_status(&st),
                IpcResponse::Ack { message } => println!("{message}"),
                IpcResponse::Error { message } => bail!(message),
                other => bail!("unexpected response: {other:?}"),
            }
        }

        Commands::Related { path, text, limit, json } => {
            if path.is_none() && text.is_none() {
                bail!("give a file path or --text");
            }
            let req = IpcRequest::Related { path: path.as_deref().map(absolute), text, limit };
            match engine_request(&config, cli.standalone, req).await? {
                IpcResponse::Related(r) if json => println!("{}", serde_json::to_string_pretty(&r)?),
                IpcResponse::Related(r) => {
                    if !r.semantic_available {
                        println!("(semantic search unavailable here — showing links only; see `magni semantic`)");
                    }
                    if r.items.is_empty() {
                        println!("(nothing related found)");
                    }
                    for it in &r.items {
                        let why: Vec<&str> = it
                            .reasons
                            .iter()
                            .map(|r| match r {
                                RelatedReason::Similar => "similar",
                                RelatedReason::LinksTo => "links to",
                                RelatedReason::LinkedFrom => "linked from",
                            })
                            .collect();
                        let loc = match (&it.anchor, it.line) {
                            (Some(a), _) => format!("  [{a}]"),
                            (None, Some(l)) => format!(":{l}"),
                            _ => String::new(),
                        };
                        let sim = it.similarity.map(|s| format!(" {s:.2}")).unwrap_or_default();
                        println!("{}{loc}  ({}{sim})", it.full_path, why.join(", "));
                        if let Some(sn) = &it.snippet {
                            println!("    {sn}");
                        }
                    }
                }
                IpcResponse::Error { message } => bail!(message),
                other => bail!("unexpected response: {other:?}"),
            }
        }

        Commands::Saved { action } => match action {
            None => match engine_request(&config, cli.standalone, IpcRequest::SavedSearches).await? {
                IpcResponse::SavedSearches(list) => {
                    if list.is_empty() {
                        println!("(no saved searches — `magni saved add <name> <query>`)");
                    }
                    for s in list {
                        println!(
                            "  {:<20} {}{}{}",
                            s.name,
                            s.query,
                            s.mode.map(|m| format!("  [{m}]")).unwrap_or_default(),
                            s.scope.map(|sc| format!("  in:{sc}")).unwrap_or_default()
                        );
                    }
                }
                other => unexpected(other)?,
            },
            Some(SavedCommands::Add { name, query, mode, scope }) => {
                if let Some(m) = &mode {
                    parse_mode(m)?;
                }
                if scope.as_deref().is_some_and(|s| s.chars().any(char::is_whitespace)) {
                    bail!("--scope cannot contain spaces (it is an `in:` filter)");
                }
                let req = IpcRequest::PutSavedSearch { name, query, mode, scope };
                match engine_request(&config, cli.standalone, req).await? {
                    IpcResponse::SavedSearch(s) => println!("saved \"{}\"", s.name),
                    other => unexpected(other)?,
                }
            }
            Some(SavedCommands::Remove { name }) => {
                match engine_request(&config, cli.standalone, IpcRequest::DeleteSavedSearch { name: name.clone() }).await? {
                    IpcResponse::Count(1) => println!("removed \"{name}\""),
                    IpcResponse::Count(_) => bail!("no saved search named \"{name}\""),
                    other => unexpected(other)?,
                }
            }
            Some(SavedCommands::Run { name, limit }) => {
                let list = match engine_request(&config, cli.standalone, IpcRequest::SavedSearches).await? {
                    IpcResponse::SavedSearches(l) => l,
                    other => return unexpected(other),
                };
                let Some(s) = list.into_iter().find(|s| s.name == name) else {
                    bail!("no saved search named \"{name}\"");
                };
                let mode = s.mode.as_deref().map(parse_mode).transpose()?.unwrap_or(QueryMode::Filename);
                let raw = match &s.scope {
                    Some(scope) => format!("{} in:{}", s.query, scope.replace('\\', "/")),
                    None => s.query.clone(),
                };
                let mut q = Query::parse_with_mode(&raw, mode);
                q.limit = limit;
                let resp = execute_query(&config, cli.standalone, &q).await?;
                if q.mode == QueryMode::Filename {
                    print_filename_results(&resp);
                } else {
                    print_content_results(&resp, true);
                }
            }
        },

        Commands::Mcp { expose, action } => match action {
            None => {
                let extra: Vec<PathBuf> = expose.into_iter().map(|p| absolute(&p)).collect();
                let server = mcp::McpServer::new_live(config.clone(), cli.standalone, extra);
                server.serve_stdio().await?;
            }
            Some(McpCommands::Serve { expose: extra }) => {
                let cli_expose: Vec<PathBuf> = expose
                    .into_iter()
                    .chain(extra)
                    .map(|p| absolute(&p))
                    .collect();
                let server = mcp::McpServer::new_live(config.clone(), cli.standalone, cli_expose);
                server.serve_stdio().await?;
            }
            Some(McpCommands::Status { json }) => {
                let cfg = mcp::load_config(&config.data_dir);
                if json {
                    println!("{}", serde_json::to_string_pretty(&cfg)?);
                } else if cfg.exposed.is_empty() {
                    println!("No collections are exposed to MCP.");
                    println!("Toggle MCP in MyMagni's Folders menu, run `magni mcp expose <path>`, or pass `magni mcp --expose <path>`.");
                } else {
                    println!("Exposed MCP collections ({}):", cfg.exposed.len());
                    for p in &cfg.exposed {
                        println!("  {}", p.display());
                    }
                }
            }
            Some(McpCommands::Expose { path }) => {
                let abs = absolute(&path);
                if !abs.exists() {
                    bail!("path does not exist: {}", abs.display());
                }
                let mut cfg = mcp::load_config(&config.data_dir);
                let added = cfg.expose(abs.clone());
                mcp::save_config(&cfg, &config.data_dir)?;
                if added {
                    println!("Exposed to MCP: {}", abs.display());
                } else {
                    println!("Already exposed to MCP: {}", abs.display());
                }
            }
            Some(McpCommands::Unexpose { path }) => {
                let abs = absolute(&path);
                let mut cfg = mcp::load_config(&config.data_dir);
                let removed = cfg.unexpose(&abs);
                mcp::save_config(&cfg, &config.data_dir)?;
                if removed {
                    println!("Removed from MCP: {}", abs.display());
                } else {
                    println!("Was not exposed to MCP: {}", abs.display());
                }
            }
        },

        Commands::Ask {
            action,
            question,
            scope,
            top_k,
            provider,
            endpoint,
            model,
            sources_only,
            json,
        } => match action {
            Some(AskCommands::Config {
                preset,
                provider,
                endpoint,
                model,
                api_key_env,
                api_key,
                clear_api_key,
                top_k,
                max_lines,
                json,
            }) => {
                let mut cfg = match preset.as_deref() {
                    Some(p) => magni_ask::AskConfig::preset(p)?,
                    None => magni_ask::AskConfig::load_effective(&config.data_dir),
                };
                let mut mutated = preset.is_some();
                if let Some(p) = provider {
                    cfg.provider = magni_ask::ProviderKind::parse(&p)?;
                    mutated = true;
                }
                if let Some(ep) = endpoint {
                    cfg.endpoint = ep;
                    mutated = true;
                }
                if let Some(m) = model {
                    cfg.model = m;
                    mutated = true;
                }
                if let Some(var) = api_key_env {
                    cfg.api_key_env = (!var.trim().is_empty()).then_some(var);
                    mutated = true;
                }
                if let Some(k) = api_key {
                    cfg.api_key = (!k.trim().is_empty()).then_some(k);
                    mutated = true;
                }
                if clear_api_key {
                    cfg.api_key = None;
                    mutated = true;
                }
                if let Some(k) = top_k {
                    cfg.top_k = k.clamp(1, 20);
                    mutated = true;
                }
                if let Some(ml) = max_lines {
                    cfg.max_chunk_lines = ml.clamp(5, 200);
                    mutated = true;
                }
                if mutated {
                    cfg.save(&config.data_dir)?;
                }
                if json {
                    // Never emit raw API key even in --json output.
                    let mut safe = cfg.clone();
                    if safe.api_key.is_some() {
                        safe.api_key = Some(magni_ask::mask_secret(
                            safe.api_key.as_deref().unwrap_or(""),
                        ));
                    }
                    println!("{}", serde_json::to_string_pretty(&safe)?);
                } else {
                    println!("provider:  {}", cfg.provider.as_str());
                    println!("endpoint:  {}", cfg.endpoint);
                    println!("model:     {}", cfg.model);
                    println!("api_key:   {}", cfg.api_key_status());
                    println!(
                        "retrieval: top_k={}, max_chunk_lines={}",
                        cfg.top_k, cfg.max_chunk_lines
                    );
                    println!("config:    {}", magni_ask::config_path(&config.data_dir).display());
                }
            }
            None => {
                let qtext = question.join(" ");
                if qtext.trim().is_empty() {
                    bail!(
                        "provide a question (e.g. `magni ask \"What drove Q3 revenue?\"`) or run `magni ask config`"
                    );
                }
                let mut ask_cfg = magni_ask::AskConfig::load_effective(&config.data_dir);
                if let Some(p) = provider {
                    ask_cfg.provider = magni_ask::ProviderKind::parse(&p)?;
                }
                if let Some(ep) = endpoint {
                    ask_cfg.endpoint = ep;
                }
                if let Some(m) = model {
                    ask_cfg.model = m;
                }
                let k = top_k.unwrap_or(ask_cfg.top_k).clamp(1, 20);

                let mut query = Query::parse_with_mode(&qtext, QueryMode::Hybrid);
                query.limit = (k * 4).max(30);
                query.before_context = 2;
                query.after_context = 2;
                let resp = execute_query(&config, cli.standalone, &query).await?;

                let scope_filter = scope.map(|p| mcp::McpScope::from_roots(vec![absolute(&p)]));
                let hits: Vec<_> = resp
                    .hits
                    .into_iter()
                    .filter(|h| {
                        scope_filter
                            .as_ref()
                            .is_none_or(|sf| sf.is_exposed(std::path::Path::new(&h.full_path)))
                    })
                    .collect();

                let rt_handle = tokio::runtime::Handle::current();
                let sources = magni_ask::build_sources(
                    &hits,
                    k,
                    ask_cfg.max_chunk_lines,
                    |path, start_line, max_lines| {
                        let req = IpcRequest::ReadChunk {
                            path: path.to_path_buf(),
                            start_line: Some(start_line),
                            max_lines,
                            anchor: None,
                        };
                        let r = tokio::task::block_in_place(|| {
                            rt_handle.block_on(engine_request(&config, cli.standalone, req))
                        })?;
                        match r {
                            IpcResponse::Chunk(c) => Ok(c),
                            IpcResponse::Error { message } => bail!(message),
                            other => bail!("unexpected response: {other:?}"),
                        }
                    },
                );

                if sources_only {
                    if json {
                        println!("{}", serde_json::to_string_pretty(&sources)?);
                    } else if sources.is_empty() {
                        println!("No relevant indexed passages found.");
                    } else {
                        for s in &sources {
                            let sim = s
                                .similarity
                                .map(|v| format!("  (similarity {:.2})", v))
                                .unwrap_or_default();
                            println!("[{}] {}{sim}", s.index, s.citation);
                            for (i, line) in s.excerpt.lines().take(6).enumerate() {
                                println!("  {:>4}: {line}", s.line_start + i as u32);
                            }
                            println!();
                        }
                    }
                } else {
                    let client = magni_ask::HttpLlmClient::new(ask_cfg);
                    let result = tokio::task::block_in_place(|| {
                        magni_ask::ask_with_client(&qtext, sources, &client)
                    })?;
                    if json {
                        println!("{}", serde_json::to_string_pretty(&result)?);
                    } else {
                        println!("{}\n", result.answer);
                        println!("Sources ({}, {} ms):", result.model, result.elapsed_ms);
                        for s in &result.sources {
                            let mark = if result.cited_indices.contains(&s.index) {
                                "*"
                            } else {
                                " "
                            };
                            println!(" {mark}[{}] {}", s.index, s.citation);
                        }
                    }
                }
            }
        },

        Commands::Map {
            scope,
            no_links,
            no_topics,
            no_similar,
            no_orphans,
            rebuild_labels,
            json,
        } => {
            let opts = magni_core::KnowledgeMapOptions {
                scope: scope.map(|p| absolute(&p)),
                include_links: !no_links,
                include_topics: !no_topics,
                include_similar: !no_similar,
                include_orphans: !no_orphans,
                rebuild_labels,
                ..Default::default()
            };
            match engine_request(&config, cli.standalone, IpcRequest::KnowledgeMap(opts)).await? {
                IpcResponse::KnowledgeMap(m) if json => {
                    println!("{}", serde_json::to_string_pretty(&m)?);
                }
                IpcResponse::KnowledgeMap(m) => {
                    println!(
                        "Knowledge Map: {} files ({} auto-labeled), {} topic hubs, {} edges (links={}, topics={}, similar={}) in {} ms",
                        m.stats.total_files,
                        m.stats.auto_labeled_files,
                        m.stats.topic_nodes,
                        m.edges.len(),
                        m.stats.link_edges,
                        m.stats.tag_edges,
                        m.stats.similar_edges,
                        m.stats.elapsed_ms,
                    );
                    let mut topics: Vec<_> = m
                        .nodes
                        .iter()
                        .filter(|n| n.kind == magni_core::GraphNodeKind::Topic)
                        .collect();
                    topics.sort_by(|a, b| b.degree.cmp(&a.degree));
                    if !topics.is_empty() {
                        println!("\nTop topic hubs:");
                        for t in topics.into_iter().take(15) {
                            println!("  {:<24} ({} docs)", t.label, t.degree);
                        }
                    }
                }
                other => unexpected(other)?,
            }
        }

        Commands::Bench { count, dir, query } => {
            run_bench(count, dir, &query)?;
        }

        Commands::BenchContent {
            dir,
            query,
            regex,
            context,
        } => {
            run_bench_content(&dir, &query, regex, context)?;
        }
    }

    Ok(())
}

async fn execute_query(
    config: &MagniConfig,
    standalone: bool,
    q: &Query,
) -> Result<SearchResponse> {
    if !standalone {
        match send_request(&config.pipe_name, &IpcRequest::Search(q.clone())).await {
            Ok(IpcResponse::Search(r)) => return Ok(r),
            Ok(IpcResponse::Error { message }) => bail!(message),
            _ => {}
        }
    }
    search_standalone(config, q)
}

fn search_standalone(config: &MagniConfig, query: &Query) -> Result<SearchResponse> {
    let mgr = IndexManager::with_max_content_bytes(
        config.data_dir.clone(),
        config.max_content_file_bytes,
    );
    mgr.load_from_disk()?;
    let mounted: Vec<_> = discover_mounted_volumes()
        .into_iter()
        .map(|d| d.info)
        .collect();
    mgr.sync_mounted_volumes(&mounted);
    Ok(mgr.search(query))
}

fn absolute(path: &std::path::Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn unexpected(resp: IpcResponse) -> Result<()> {
    match resp {
        IpcResponse::Error { message } => bail!(message),
        other => bail!("unexpected response: {other:?}"),
    }
}

/// Send a knowledge-engine request (links, tags, annotations) to `magnid`, falling back to the
/// persisted index when the daemon is not running or is too old for the request.
async fn engine_request(
    config: &MagniConfig,
    standalone: bool,
    req: IpcRequest,
) -> Result<IpcResponse> {
    if !standalone {
        let hello = IpcRequest::Hello {
            client: "magni-cli".into(),
            proto_version: PROTO_VERSION,
        };
        if let Ok(IpcResponse::Hello { proto_version, .. }) =
            send_request(&config.pipe_name, &hello).await
        {
            if proto_version >= min_proto(&req) {
                return send_request(&config.pipe_name, &req).await;
            }
        }
    }
    engine_standalone(config, req)
}

/// Daemon protocol version needed for a request (v2 links, v3 annotations, v4 semantic).
pub(crate) fn min_proto(req: &IpcRequest) -> u32 {
    match req {
        IpcRequest::Search(_) => 1,
        IpcRequest::Backlinks { .. }
        | IpcRequest::Outlinks { .. }
        | IpcRequest::ResolveLink { .. }
        | IpcRequest::CompleteLink { .. }
        | IpcRequest::ListCollections
        | IpcRequest::SetCollection { .. } => 2,
        IpcRequest::Related { .. }
        | IpcRequest::SemanticStatus
        | IpcRequest::SetSemanticRoot { .. }
        | IpcRequest::SemanticSetup => 4,
        IpcRequest::ReadChunk { .. } => 5,
        IpcRequest::KnowledgeMap(_) | IpcRequest::SetAutoLabels { .. } => 6,
        // Tag listings merge user tags since v3.
        _ => 3,
    }
}

fn parse_mode(m: &str) -> Result<QueryMode> {
    Ok(match m.to_ascii_lowercase().as_str() {
        "filename" | "name" => QueryMode::Filename,
        "content" => QueryMode::Content,
        "regex" => QueryMode::Regex,
        "hybrid" => QueryMode::Hybrid,
        other => bail!("unknown mode {other:?} (filename, content, regex, hybrid)"),
    })
}

fn expect_annotations(resp: IpcResponse) -> Result<FileAnnotations> {
    match resp {
        IpcResponse::Annotations(a) => Ok(a),
        IpcResponse::Error { message } => bail!(message),
        other => bail!("unexpected response: {other:?}"),
    }
}

fn print_annotations(fa: &FileAnnotations) {
    println!("{}{}", if fa.full_path.is_empty() { &fa.rel_path } else { &fa.full_path }, if fa.missing { "  (MISSING)" } else { "" });
    let tags: Vec<String> = fa.tags.iter().map(|t| format!("#{t}")).collect();
    println!("  tags:       {}", if tags.is_empty() { "-".to_string() } else { tags.join(" ") });
    if !fa.file_tags.is_empty() {
        let ft: Vec<String> = fa.file_tags.iter().map(|t| format!("#{t}")).collect();
        println!("  file tags:  {}  (from the file itself)", ft.join(" "));
    }
    match &fa.note {
        Some(n) => {
            let mut lines = n.body.lines();
            println!("  note:       {}", lines.next().unwrap_or(""));
            for l in lines {
                println!("              {l}");
            }
        }
        None => println!("  note:       -"),
    }
    for h in &fa.highlights {
        let page = h.page.map(|p| format!(" p.{p}")).unwrap_or_default();
        let comment = h.comment.as_ref().map(|c| format!("  — {c}")).unwrap_or_default();
        println!("  highlight #{}{page}: \"{}\"{comment}", h.id, h.quote);
    }
}

pub(crate) fn load_standalone_manager(config: &MagniConfig) -> Result<IndexManager> {
    let mgr = IndexManager::with_max_content_bytes(
        config.data_dir.clone(),
        config.max_content_file_bytes,
    );
    mgr.load_from_disk()?;
    let mounted: Vec<_> = discover_mounted_volumes()
        .into_iter()
        .map(|d| d.info)
        .collect();
    mgr.sync_mounted_volumes(&mounted);
    Ok(mgr)
}

fn engine_standalone(config: &MagniConfig, req: IpcRequest) -> Result<IpcResponse> {
    let mgr = load_standalone_manager(config)?;
    dispatch_standalone(&mgr, req)
}

pub(crate) fn dispatch_standalone(mgr: &IndexManager, req: IpcRequest) -> Result<IpcResponse> {
    let resp = match req {
        IpcRequest::Search(q) => IpcResponse::Search(mgr.search(&q)),
        IpcRequest::Backlinks { path } => IpcResponse::Backlinks(mgr.backlinks(&path)?),
        IpcRequest::Outlinks { path } => IpcResponse::Outlinks(mgr.outlinks(&path)?),
        IpcRequest::ResolveLink { from, target } => {
            IpcResponse::LinkTarget(mgr.resolve_link(&from, &target)?)
        }
        IpcRequest::CompleteLink {
            from,
            prefix,
            limit,
        } => IpcResponse::Completions(mgr.complete_link(&from, &prefix, limit)?),
        IpcRequest::Tags { scope } => IpcResponse::Tags(mgr.tags(scope.as_deref())?),
        IpcRequest::ByTag { tag, scope } => {
            IpcResponse::Notes(mgr.notes_by_tag(&tag, scope.as_deref())?)
        }
        IpcRequest::ListCollections => IpcResponse::Collections(mgr.collections()),
        IpcRequest::SetCollection { path, enabled } => {
            let stats = mgr.set_collection(&path, enabled)?;
            mgr.save_dirty_links(None)?;
            IpcResponse::LinksIndexed(stats)
        }
        IpcRequest::Annotations { path } => IpcResponse::Annotations(mgr.annotations(&path)?),
        IpcRequest::SavedSearches => IpcResponse::SavedSearches(mgr.saved_searches()?),
        IpcRequest::AddTags { path, tags } => IpcResponse::Annotations(mgr.add_tags(&path, &tags)?),
        IpcRequest::RemoveTags { path, tags } => {
            IpcResponse::Annotations(mgr.remove_tags(&path, &tags)?)
        }
        IpcRequest::SetNote { path, note } => {
            IpcResponse::Annotations(mgr.set_note(&path, note.as_deref())?)
        }
        IpcRequest::AddHighlight { path, highlight } => {
            IpcResponse::Highlight(mgr.add_highlight(&path, highlight)?)
        }
        IpcRequest::RemoveHighlight { id } => IpcResponse::Count(mgr.remove_highlight(id)? as u64),
        IpcRequest::PutSavedSearch { name, query, mode, scope } => {
            IpcResponse::SavedSearch(mgr.put_saved_search(&name, &query, mode, scope)?)
        }
        IpcRequest::DeleteSavedSearch { name } => {
            IpcResponse::Count(mgr.delete_saved_search(&name)? as u64)
        }
        IpcRequest::MissingAnnotations => IpcResponse::AnnotationList(mgr.missing_annotations()?),
        IpcRequest::PruneMissingAnnotations { older_than_days } => {
            IpcResponse::Count(mgr.prune_missing_annotations(older_than_days)? as u64)
        }
        IpcRequest::ExportAnnotations => IpcResponse::AnnotationsExport(mgr.export_annotations()?),
        IpcRequest::ImportAnnotations { json, mode } => {
            IpcResponse::AnnotationsImported(mgr.import_annotations(&json, mode)?)
        }
        IpcRequest::Related { path, text, limit } => {
            IpcResponse::Related(mgr.related(path.as_deref(), text.as_deref(), limit)?)
        }
        IpcRequest::SemanticStatus => {
            mgr.semantic_reconcile_all();
            IpcResponse::SemanticStatus(mgr.semantic_status())
        }
        IpcRequest::SetSemanticRoot { path, enabled } => {
            let st = mgr.set_semantic_root(&path, enabled)?;
            if enabled {
                println!(
                    "Semantic search enabled for {} ({} documents queued).",
                    path.display(),
                    st.roots.iter().map(|r| r.pending).sum::<u64>()
                );
                println!("No daemon running: run `magni semantic index` to embed them now, or start magnid.");
            }
            IpcResponse::SemanticStatus(st)
        }
        IpcRequest::SemanticSetup => {
            semantic_setup_with_progress(&mgr)?;
            IpcResponse::Ack { message: "semantic model installed".into() }
        }
        IpcRequest::ReadChunk {
            path,
            start_line,
            max_lines,
            anchor,
        } => IpcResponse::Chunk(mgr.read_chunk(&path, start_line, max_lines, anchor.as_deref())?),
        IpcRequest::KnowledgeMap(opts) => IpcResponse::KnowledgeMap(mgr.knowledge_map(&opts)?),
        IpcRequest::SetAutoLabels {
            path,
            labels,
            summary,
            ai_refined,
        } => {
            mgr.set_auto_labels(&path, labels, summary, ai_refined)?;
            IpcResponse::Ack {
                message: "auto-labels updated".into(),
            }
        }
        other => bail!("not a knowledge-engine request: {other:?}"),
    };
    Ok(resp)
}

fn semantic_setup_with_progress(mgr: &IndexManager) -> Result<()> {
    if mgr.semantic_model_ready() {
        return Ok(());
    }
    let mut last = std::time::Instant::now();
    mgr.semantic_setup(|done, total| {
        if last.elapsed().as_millis() > 250 || done == total {
            last = std::time::Instant::now();
            eprint!("\r  downloading model: {:.1} / {:.1} MB   ", done as f64 / 1e6, total as f64 / 1e6);
        }
    })?;
    eprintln!();
    Ok(())
}

/// Standalone: download the model if needed and embed every pending document, with progress.
fn semantic_index_foreground(config: &MagniConfig) -> Result<()> {
    let mgr = IndexManager::new(config.data_dir.clone());
    mgr.load_from_disk()?;
    let mounted: Vec<_> = discover_mounted_volumes().into_iter().map(|d| d.info).collect();
    mgr.sync_mounted_volumes(&mounted);
    mgr.semantic_reconcile_all();
    let total = mgr.semantic_pending();
    if total == 0 {
        println!("Nothing to embed.");
        return Ok(());
    }
    semantic_setup_with_progress(&mgr)?;
    let start = std::time::Instant::now();
    let (mut files, mut passages) = (0usize, 0usize);
    loop {
        let step = mgr.semantic_step(8)?;
        files += step.files;
        passages += step.passages;
        eprint!("\r  embedded {files} / {total} documents ({passages} passages)   ");
        if step.remaining == 0 || step.blocked {
            break;
        }
    }
    eprintln!();
    mgr.save_semantic(true)?;
    println!("Done in {:.1} s.", start.elapsed().as_secs_f64());
    Ok(())
}

fn print_semantic_status(st: &magni_core::SemanticStatus) {
    use magni_core::ModelState;
    let model = match &st.model {
        ModelState::Missing => "not downloaded (`magni semantic setup`)".to_string(),
        ModelState::Downloading { done, total } => {
            format!("downloading {:.1} / {:.1} MB", *done as f64 / 1e6, *total as f64 / 1e6)
        }
        ModelState::Ready => "ready (not loaded)".to_string(),
        ModelState::Loaded => "loaded".to_string(),
        ModelState::Failed { message } => format!("FAILED: {message}"),
    };
    println!("model:    {} — {model}", st.model_id);
    if st.roots.is_empty() {
        println!("folders:  none (`magni semantic enable <folder>`)");
        return;
    }
    println!(
        "vectors:  {} passages, {:.1} MB on disk{}",
        st.total_chunks,
        st.vector_bytes as f64 / 1e6,
        if st.paused_on_battery { "  (paused: on battery)" } else { "" }
    );
    println!("folders:");
    for r in &st.roots {
        let pending = if r.pending > 0 { format!(", {} pending", r.pending) } else { String::new() };
        println!("  {}  ({} documents, {} passages{pending})", r.path, r.files, r.chunks);
    }
}

fn load_volumes_standalone(config: &MagniConfig) -> Result<Vec<VolumeInfo>> {
    let mgr = IndexManager::new(config.data_dir.clone());
    mgr.load_from_disk()?;
    let mounted: Vec<_> = discover_mounted_volumes()
        .into_iter()
        .map(|d| d.info)
        .collect();
    mgr.sync_mounted_volumes(&mounted);
    Ok(mgr.list_volumes())
}

fn print_link_batch_stats(l: &magni_index::LinkBatchStats) {
    if l.collections > 0 {
        println!(
            "  Link graph: {} collection(s), {} note(s), {} parsed in {} ms",
            l.collections, l.notes, l.parsed, l.elapsed_ms
        );
    }
}

fn print_content_batch_stats(c: &ContentBatchStats) {
    let mb = c.bytes_ingested as f64 / (1024.0 * 1024.0);
    let secs = (c.elapsed_ms.max(1) as f64) / 1000.0;
    let mb_s = mb / secs;
    println!(
        "  Tier 2 content: {} indexed ({} rich PDF/Office, {:.2} MiB @ {:.1} MiB/s), {} unchanged, {} binary/large skipped, {} removed in {} ms",
        c.indexed, c.rich_docs_indexed, mb, mb_s, c.unchanged, c.skipped_binary_or_large, c.removed, c.elapsed_ms
    );
}

fn print_filename_results(resp: &SearchResponse) {
    let ms = resp.elapsed_us as f64 / 1000.0;
    println!(
        "Found {} hits (checked {} candidates) in {:.2} ms{}",
        resp.hits.len(),
        resp.total_candidates,
        ms,
        if resp.offline_volumes_searched > 0 {
            format!(" [{} offline volume(s) included]", resp.offline_volumes_searched)
        } else {
            String::new()
        }
    );
    for hit in &resp.hits {
        let badge = if hit.online {
            String::new()
        } else {
            format!(" [OFFLINE: {}]", hit.volume_label)
        };
        let kind = if hit.is_dir { "DIR " } else { "FILE" };
        println!(
            "  {} {:>9}  {}{}",
            kind,
            format_size(hit.size),
            hit.full_path,
            badge
        );
    }
}

fn print_content_results(resp: &SearchResponse, color: bool) {
    let ms = resp.elapsed_us as f64 / 1000.0;
    let (c_path, c_line, c_match, c_dim, c_reset) = if color {
        ("\x1b[35;1m", "\x1b[32m", "\x1b[31;1m", "\x1b[90m", "\x1b[0m")
    } else {
        ("", "", "", "", "")
    };

    println!(
        "Found {} matching files (verified {} trigram candidates) in {:.2} ms{}",
        resp.hits.len(),
        resp.total_candidates,
        ms,
        if resp.offline_volumes_searched > 0 {
            format!(" [{} offline volume(s) included]", resp.offline_volumes_searched)
        } else {
            String::new()
        }
    );

    for hit in &resp.hits {
        let badge = if hit.online {
            format!(
                " ({} match{})",
                hit.match_count,
                if hit.match_count == 1 { "" } else { "es" }
            )
        } else if !hit.context_hunks.is_empty() {
            format!(
                " [OFFLINE: {} — cached context, {} match{}]",
                hit.volume_label,
                hit.match_count,
                if hit.match_count == 1 { "" } else { "es" }
            )
        } else {
            format!(" [OFFLINE: {} — trigram match]", hit.volume_label)
        };
        let badge = match &hit.semantic {
            Some(m) if hit.match_count == 0 => format!(
                " (semantic {:.2}{})",
                m.similarity,
                m.anchor.as_ref().map(|a| format!(", {a}")).unwrap_or_default()
            ),
            Some(m) => format!("{badge} (+ semantic {:.2})", m.similarity),
            None => badge,
        };
        println!("\n{c_path}{}{c_reset}{c_dim}{badge}{c_reset}", hit.full_path);

        for (hunk_idx, hunk) in hit.context_hunks.iter().enumerate() {
            if hunk_idx > 0 {
                println!("{c_dim}  --{c_reset}");
            }
            for line in &hunk.lines {
                let sep = if line.is_match { ":" } else { "-" };
                let rendered = if line.is_match && !line.match_ranges.is_empty() && color {
                    highlight_line(&line.text, &line.match_ranges, c_match, c_reset)
                } else {
                    line.text.clone()
                };
                println!(
                    "  {c_line}{:>5}{c_reset}{c_dim}{sep}{c_reset} {rendered}",
                    line.line_number
                );
            }
        }
    }
}

fn highlight_line(text: &str, ranges: &[(usize, usize)], start_esc: &str, end_esc: &str) -> String {
    let mut out = String::with_capacity(text.len() + ranges.len() * 12);
    let mut cursor = 0usize;
    for &(s, e) in ranges {
        if s >= cursor && e <= text.len() && text.is_char_boundary(s) && text.is_char_boundary(e) {
            out.push_str(&text[cursor..s]);
            out.push_str(start_esc);
            out.push_str(&text[s..e]);
            out.push_str(end_esc);
            cursor = e;
        }
    }
    if cursor < text.len() {
        out.push_str(&text[cursor..]);
    }
    out
}

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn run_bench(count: usize, dir: Option<PathBuf>, query_str: &str) -> Result<()> {
    let mgr = IndexManager::new(std::env::temp_dir().join("mymagni-bench"));
    if let Some(root) = dir {
        let ignore = IgnoreRules::default_rules();
        let vol = inspect_root(&root);
        let (records, scan) = scan_root(&root, &ignore)?;
        let n = records.len();
        let build_start = Instant::now();
        mgr.upsert_volume_scan(vol, records, false)?;
        let build_ms = build_start.elapsed().as_millis();
        println!(
            "Scanned {} entries in {} ms | Built Tier 1 trigram index in {} ms",
            n, scan.elapsed_ms, build_ms
        );
    } else {
        let gen_start = Instant::now();
        let exts = ["rs", "ts", "md", "pdf", "docx", "xlsx", "json", "toml", "txt"];
        let folders = ["Projects", "Documents", "Finance", "Archive", "Media", "Work"];
        let mut records = Vec::with_capacity(count);
        for i in 0..count {
            let f = folders[i % folders.len()];
            let e = exts[i % exts.len()];
            let name = if i % 5000 == 0 {
                format!("{f}/2026/client_invoice_2026_{i}.pdf")
            } else {
                format!("{f}/sub_{}/module_{}_{}.{}", i % 200, i % 97, i, e)
            };
            records.push(FileRecord {
                rel_path: name,
                size: ((i as u64) * 137) % 10_000_000,
                mtime_ms: 1_700_000_000_000 + (i as i64) * 1000,
                is_dir: false,
            });
        }
        let vol = VolumeInfo {
            id: VolumeId::from_serial("exfat", 0xCAFEBABE),
            label: "SyntheticExFatSSD".to_string(),
            filesystem: FilesystemKind::ExFat,
            drive_kind: DriveKind::Removable,
            serial_number: Some(0xCAFEBABE),
            mount_point: Some(PathBuf::from("E:\\")),
            last_mount_point: PathBuf::from("E:\\"),
            online: true,
            indexed_files: 0,
            last_indexed_ms: 0,
        };
        let build_start = Instant::now();
        mgr.upsert_volume_scan(vol, records, false)?;
        println!(
            "Generated & indexed {} synthetic files in {} ms (index build: {} ms)",
            count,
            gen_start.elapsed().as_millis(),
            build_start.elapsed().as_millis()
        );
    }

    let q = Query::parse(query_str);
    let _ = mgr.search(&q);
    let mut times_us = Vec::with_capacity(10);
    let mut last_resp = None;
    for _ in 0..10 {
        let resp = mgr.search(&q);
        times_us.push(resp.elapsed_us);
        last_resp = Some(resp);
    }
    times_us.sort_unstable();
    let median_ms = times_us[times_us.len() / 2] as f64 / 1000.0;
    let min_ms = times_us[0] as f64 / 1000.0;
    if let Some(resp) = last_resp {
        println!(
            "Query `{}` -> {} hits (checked {} candidates) | min={:.3} ms, median={:.3} ms",
            query_str,
            resp.hits.len(),
            resp.total_candidates,
            min_ms,
            median_ms
        );
    }
    Ok(())
}

fn run_bench_content(dir: &PathBuf, query_str: &str, regex: bool, context: usize) -> Result<()> {
    let tmp = std::env::temp_dir().join(format!(
        "mymagni-bench-content-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp);

    let ignore = IgnoreRules::default_rules();
    let mgr = IndexManager::new(tmp.clone());
    let vol = inspect_root(dir);
    let (records, scan) = scan_root(dir, &ignore)?;
    mgr.upsert_volume_scan(vol.clone(), records.clone(), false)?;

    let root_path = vol.mount_point.as_deref().unwrap_or(dir.as_path());
    let cstats = mgr.index_volume_content(&vol.id, root_path, &records)?;
    let status = mgr.status();

    println!(
        "Scanned {} entries in {} ms",
        records.len(),
        scan.elapsed_ms
    );
    print_content_batch_stats(&cstats);
    println!(
        "Tier 2 index on disk: {} ({} shard(s))",
        format_size(status.content_disk_bytes),
        status.content_shards
    );

    let mut q = if regex {
        let mut parsed = Query::parse_with_mode("", QueryMode::Regex);
        parsed.raw = query_str.to_string();
        parsed.regex_patterns.push(query_str.to_string());
        parsed
    } else {
        Query::parse_with_mode(query_str, QueryMode::Content)
    };
    q.before_context = context;
    q.after_context = context;

    // Warmup + 10 runs
    let _ = mgr.search(&q);
    let mut times_us = Vec::with_capacity(10);
    let mut last_resp = None;
    for _ in 0..10 {
        let resp = mgr.search(&q);
        times_us.push(resp.elapsed_us);
        last_resp = Some(resp);
    }
    times_us.sort_unstable();
    let min_ms = times_us[0] as f64 / 1000.0;
    let median_ms = times_us[times_us.len() / 2] as f64 / 1000.0;

    if let Some(resp) = last_resp {
        println!(
            "Content query `{}` -> {} files (verified {} trigram candidates) | min={:.3} ms, median={:.3} ms",
            query_str,
            resp.hits.len(),
            resp.total_candidates,
            min_ms,
            median_ms
        );
    }

    drop(mgr);
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}
