use anyhow::Result;
use clap::Parser;
use magni_core::{FilesystemKind, IgnoreRules, MagniConfig};
use magni_fs::ntfs::{
    DEFAULT_USN_PIPE, NTFS_ROOT_FRN_INDEX, UsnCursor, UsnCursorStore, UsnDeltaStatus,
    UsnPathDeltaBatch, enumerate_mft_direct, query_usn_journal_direct, read_usn_path_deltas_direct,
};
use magni_fs::{
    FsChangeKind, VolumeWatchManager, discover_mounted_volumes, inspect_root, scan_root,
};
use magni_index::IndexManager;
use magni_ipc::usn::{UsnRequest, UsnResponse, send_usn_request};
use magni_ipc::{IndexSummary, IpcRequest, IpcResponse, PROTO_VERSION, read_frame, write_frame};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;
use tracing::{error, info, warn};

#[derive(Debug, Parser)]
#[command(name = "magnid", about = "MyMagni background indexing & search daemon")]
struct Args {
    /// Directory for persisted volume index snapshots.
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Named pipe / IPC endpoint override.
    #[arg(long)]
    pipe: Option<String>,

    /// Optional elevated `magni-usn-svc` Named Pipe override.
    #[arg(long, default_value = DEFAULT_USN_PIPE)]
    usn_pipe: String,

    /// Initial root path(s) to scan and watch on startup.
    #[arg(long = "root")]
    roots: Vec<PathBuf>,

    /// Disable live filesystem watchers.
    #[arg(long)]
    no_watch: bool,

    /// Skip Tier 2 content trigram indexing on startup roots (filename-only).
    #[arg(long)]
    filename_only: bool,
}

struct DaemonState {
    index: IndexManager,
    watchers: VolumeWatchManager,
    ignore: IgnoreRules,
    excluded_dir_names: Vec<String>,
    usn_pipe: String,
    usn_cursors: UsnCursorStore,
    watch_enabled: bool,
    shutdown_flag: AtomicBool,
    shutdown_notify: Notify,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "magnid=info,magni_index=info,magni_fs=info".into()),
        )
        .init();

    let args = Args::parse();
    let mut config = MagniConfig::default();
    if let Some(dir) = args.data_dir {
        config.data_dir = dir;
    }
    if let Some(pipe) = args.pipe {
        config.pipe_name = pipe;
    }

    let ignore = IgnoreRules::from_config(&config);
    let index = IndexManager::with_max_content_bytes(
        config.data_dir.clone(),
        config.max_content_file_bytes,
    );

    let loaded = index.load_from_disk()?;
    if loaded > 0 {
        info!(loaded_volumes = loaded, data_dir = %config.data_dir.display(), "loaded persisted volume snapshots");
    }

    // Reconcile currently mounted volumes (remaps drive letters, marks unplugged drives offline).
    let mounted: Vec<_> = discover_mounted_volumes()
        .into_iter()
        .map(|d| d.info)
        .collect();
    index.sync_mounted_volumes(&mounted);
    info!(mounted_volumes = mounted.len(), "synced mounted volumes");

    let (fs_tx, fs_rx) = std::sync::mpsc::channel();
    let watchers = VolumeWatchManager::new(fs_tx, ignore.clone());

    let usn_cursors = UsnCursorStore::new(&config.data_dir);
    let state = Arc::new(DaemonState {
        index,
        watchers,
        ignore,
        excluded_dir_names: config.excluded_dir_names.clone(),
        usn_pipe: args.usn_pipe.clone(),
        usn_cursors,
        watch_enabled: !args.no_watch,
        shutdown_flag: AtomicBool::new(false),
        shutdown_notify: Notify::new(),
    });

    // Background thread applying live watcher events into the Tier 1 index.
    {
        let state_bg = Arc::clone(&state);
        std::thread::Builder::new()
            .name("magni-fs-events".into())
            .spawn(move || {
                while let Ok(change) = fs_rx.recv() {
                    match change.kind {
                        FsChangeKind::Upsert(rec) => {
                            state_bg.index.upsert_file(&change.volume_id, rec);
                        }
                        FsChangeKind::Remove { rel_path } => {
                            state_bg.index.remove_file(&change.volume_id, &rel_path);
                        }
                    }
                }
            })?;
    }

    // Catch up note collections edited while the daemon was down (only changed notes are parsed).
    {
        let state_links = Arc::clone(&state);
        std::thread::Builder::new()
            .name("magni-links-catchup".into())
            .spawn(move || {
                state_links.index.index_all_links();
                if let Err(err) = state_links.index.save_dirty_links(None) {
                    warn!(error = %err, "failed saving link graphs");
                }
            })?;
    }

    // K4: background semantic embedding (opt-in folders only; idle otherwise).
    spawn_semantic_worker(Arc::clone(&state))?;

    // Start watchers for any already-indexed mounted volumes.
    if state.watch_enabled {
        for vol in state.index.list_volumes() {
            if vol.online {
                if let Some(mp) = vol.mount_point {
                    if let Err(err) = state.watchers.watch_volume(vol.id.clone(), mp.clone()) {
                        warn!(volume = %vol.id, path = %mp.display(), error = %err, "failed to watch volume");
                    }
                }
            }
        }
    }

    // Index explicit startup roots if supplied.
    let index_content_on_start = !args.filename_only;
    for root in args.roots {
        let state_scan = Arc::clone(&state);
        tokio::spawn(async move {
            match index_root_async(Arc::clone(&state_scan), root.clone(), true, index_content_on_start).await {
                Ok(summary) => {
                    info!(
                        volume = %summary.volume.id,
                        path = %root.display(),
                        backend = %summary.scan_backend,
                        added = summary.added,
                        updated = summary.updated,
                        removed = summary.removed,
                        unchanged = summary.unchanged,
                        elapsed_ms = summary.scan_elapsed_ms,
                        content_indexed = summary.content.as_ref().map(|c| c.indexed).unwrap_or(0),
                        "indexed startup root"
                    );
                }
                Err(err) => {
                    error!(path = %root.display(), error = %err, "failed to index startup root");
                }
            }
        });
    }

    info!(pipe = %config.pipe_name, "magnid listening for IPC requests");
    let res = run_ipc_server(&config.pipe_name, Arc::clone(&state)).await;
    if let Err(err) = state.index.flush_all() {
        warn!(error = %err, "error flushing Tier 2 content shards on shutdown");
    }
    res
}

fn drive_letter_if_root(path: &std::path::Path) -> Option<char> {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else if bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

fn drive_letter_of_path(path: &std::path::Path) -> Option<char> {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

async fn try_read_usn_path_deltas(
    state: &DaemonState,
    drive: char,
    cursor: &UsnCursor,
    scope_root: PathBuf,
) -> Option<(UsnPathDeltaBatch, &'static str)> {
    // 1) Prefer elevated `magni-usn-svc` Named Pipe bridge
    if let Ok(UsnResponse::PathDeltas(batch)) = send_usn_request(
        &state.usn_pipe,
        &UsnRequest::ReadPathDeltas {
            drive,
            journal_id: cursor.journal_id,
            start_usn: cursor.next_usn,
            scope_root: scope_root.clone(),
            excluded_dir_names: state.excluded_dir_names.clone(),
        },
    )
    .await
    {
        return Some((batch, "ntfs-usn-delta-service"));
    }

    // 2) Fallback to direct IOCTL (works when `magnid` itself is elevated)
    let ignore = state.ignore.clone();
    let journal_id = cursor.journal_id;
    let start_usn = cursor.next_usn;
    if let Ok(Ok(batch)) = tokio::task::spawn_blocking(move || {
        read_usn_path_deltas_direct(drive, journal_id, start_usn, &scope_root, &ignore)
    })
    .await
    {
        return Some((batch, "ntfs-usn-delta-direct"));
    }

    None
}

async fn try_query_usn_bookmark(
    state: &DaemonState,
    volume_id: &magni_core::VolumeId,
    drive: char,
) -> Option<UsnCursor> {
    if let Ok(UsnResponse::Journal(info)) =
        send_usn_request(&state.usn_pipe, &UsnRequest::QueryJournal { drive }).await
    {
        return Some(UsnCursor {
            volume_id: volume_id.clone(),
            drive,
            journal_id: info.journal_id,
            next_usn: info.next_usn,
            root_frn: NTFS_ROOT_FRN_INDEX,
            updated_ms: 0,
        });
    }
    if let Ok(Ok(info)) =
        tokio::task::spawn_blocking(move || query_usn_journal_direct(drive)).await
    {
        return Some(UsnCursor {
            volume_id: volume_id.clone(),
            drive,
            journal_id: info.journal_id,
            next_usn: info.next_usn,
            root_frn: NTFS_ROOT_FRN_INDEX,
            updated_ms: 0,
        });
    }
    None
}

async fn index_root_async(
    state: Arc<DaemonState>,
    path: PathBuf,
    watch: bool,
    index_content: bool,
) -> Result<IndexSummary> {
    let mut vol_info = inspect_root(&path);
    let root_path = vol_info
        .mount_point
        .clone()
        .unwrap_or_else(|| path.clone());
    let is_ntfs = matches!(
        vol_info.filesystem,
        FilesystemKind::Ntfs | FilesystemKind::Refs
    );
    let any_drive = drive_letter_of_path(&root_path);
    let drive_opt = drive_letter_if_root(&root_path);

    // Fast path: True OS-level `git diff` via NTFS USN Journal delta replay!
    // Works for BOTH full NTFS drives (C:\) and specific NTFS subfolders (C:\Users\Me\Documents).
    if is_ntfs && state.index.has_volume(&vol_info.id) {
        if let Some(drive) = any_drive {
            if let Ok(Some(saved_cursor)) = state.usn_cursors.load(&vol_info.id) {
                if let Some((batch, backend_name)) =
                    try_read_usn_path_deltas(&state, drive, &saved_cursor, root_path.clone()).await
                {
                    if matches!(batch.status, UsnDeltaStatus::Ok) {
                        let state_apply = Arc::clone(&state);
                        let vol_id = vol_info.id.clone();
                        let root_apply = root_path.clone();
                        let res = tokio::task::spawn_blocking(move || -> Result<IndexSummary> {
                            let mut removed = 0u64;
                            let mut updated = 0u64;

                            for dir in &batch.deleted_dirs {
                                removed += state_apply.index.remove_dir_prefix(&vol_id, dir) as u64;
                            }
                            for file in &batch.deleted_files {
                                state_apply.index.remove_file(&vol_id, file);
                                removed += 1;
                            }
                            for rec in &batch.upserts {
                                state_apply.index.upsert_file(&vol_id, rec.clone());
                                updated += 1;
                            }
                            for rel_dir in &batch.rescan_dirs {
                                let sub_abs = root_apply.join(rel_dir.replace('/', "\\"));
                                if let Ok((sub_recs, _)) = scan_root(&sub_abs, &state_apply.ignore) {
                                    let prefix = rel_dir.trim_end_matches('/');
                                    for mut sr in sub_recs {
                                        sr.rel_path = format!("{prefix}/{}", sr.rel_path);
                                        state_apply.index.upsert_file(&vol_id, sr);
                                        updated += 1;
                                    }
                                }
                            }

                            state_apply.index.touch_volume_indexed_time(&vol_id);
                            if updated > 0 || removed > 0 {
                                let _ = state_apply.index.persist_volume(&vol_id);
                                let _ = state_apply.index.flush_all();
                            }

                            let new_cursor = UsnCursor {
                                next_usn: batch.next_usn,
                                ..saved_cursor
                            };
                            let _ = state_apply.usn_cursors.save(&new_cursor);

                            if watch && state_apply.watch_enabled {
                                let _ = state_apply
                                    .watchers
                                    .watch_volume(vol_id.clone(), root_apply);
                            }

                            let alive = state_apply.index.volume_file_count(&vol_id);
                            vol_info.indexed_files = alive;
                            Ok(IndexSummary {
                                volume: vol_info,
                                added: 0,
                                updated,
                                removed,
                                unchanged: alive.saturating_sub(updated),
                                scan_elapsed_ms: batch.elapsed_ms,
                                scan_backend: backend_name.to_string(),
                                content: None,
                                links: None,
                            })
                        })
                        .await?;
                        return res;
                    } else if let UsnDeltaStatus::ResyncRequired { reason } = batch.status {
                        info!(volume = %vol_info.id, reason = %reason, "USN cursor requires resync; falling back to full scan");
                    }
                }
            }
        }
    }

    // Bookmark the current USN journal position BEFORE scanning (for subfolder NTFS roots)
    // so any file created/edited during the scan is captured on the very next USN diff!
    let pre_scan_bookmark = if is_ntfs && drive_opt.is_none() {
        if let Some(drive) = any_drive {
            try_query_usn_bookmark(&state, &vol_info.id, drive).await
        } else {
            None
        }
    } else {
        None
    };

    // Try Turbo NTFS MFT enumeration when indexing an NTFS/ReFS drive root:
    // 1) Elevated `magni-usn-svc` Named Pipe bridge (recommended zero-admin daemon setup)
    // 2) Direct in-process IOCTL (if `magnid` itself was launched elevated)
    // 3) Seamless fallback to parallel Win32 `FindFirstFileExW` (also always used for exFAT/FAT32/folders)
    let mut mft_result: Option<(Vec<magni_core::FileRecord>, u64, String, UsnCursor)> = None;

    if is_ntfs {
        if let Some(drive) = drive_opt {
            // Try magni-usn-svc first
            if let Ok(UsnResponse::MftSnapshot(snap)) = send_usn_request(
                &state.usn_pipe,
                &UsnRequest::EnumMft {
                    drive,
                    excluded_dir_names: state.excluded_dir_names.clone(),
                },
            )
            .await
            {
                let cursor = UsnCursor {
                    volume_id: vol_info.id.clone(),
                    drive,
                    journal_id: snap.journal_id,
                    next_usn: snap.next_usn,
                    root_frn: snap.root_frn,
                    updated_ms: 0,
                };
                mft_result = Some((
                    snap.records,
                    snap.elapsed_ms,
                    "ntfs-mft-service".to_string(),
                    cursor,
                ));
            } else {
                // Try direct MFT IOCTL (succeeds if magnid is elevated; otherwise cleanly falls back)
                let ignore_clone = state.ignore.clone();
                let direct = tokio::task::spawn_blocking(move || {
                    enumerate_mft_direct(drive, &ignore_clone)
                })
                .await;
                if let Ok(Ok((snap, _tree))) = direct {
                    let cursor = UsnCursor {
                        volume_id: vol_info.id.clone(),
                        drive,
                        journal_id: snap.journal_id,
                        next_usn: snap.next_usn,
                        root_frn: snap.root_frn,
                        updated_ms: 0,
                    };
                    mft_result = Some((
                        snap.records,
                        snap.elapsed_ms,
                        "ntfs-mft-direct".to_string(),
                        cursor,
                    ));
                }
            }
        }
    }

    tokio::task::spawn_blocking(move || {
        let (records, scan_elapsed_ms, scan_backend) = match mft_result {
            Some((recs, ms, backend, cursor)) => {
                if let Err(err) = state.usn_cursors.save(&cursor) {
                    warn!(volume = %vol_info.id, error = %err, "failed saving USN cursor");
                }
                (recs, ms, backend)
            }
            None => {
                let (recs, scan_stats) = scan_root(&path, &state.ignore)?;
                if let Some(cursor) = pre_scan_bookmark {
                    if let Err(err) = state.usn_cursors.save(&cursor) {
                        warn!(volume = %vol_info.id, error = %err, "failed saving subfolder USN bookmark");
                    }
                }
                (recs, scan_stats.elapsed_ms, "portable-scanner".to_string())
            }
        };

        let delta = state
            .index
            .upsert_volume_scan(vol_info.clone(), records.clone(), true)?;
        vol_info.indexed_files = delta.added + delta.updated + delta.unchanged;

        let content = if index_content {
            let root_path = vol_info.mount_point.as_deref().unwrap_or(path.as_path());
            Some(
                state
                    .index
                    .index_volume_content(&vol_info.id, root_path, &records)?,
            )
        } else {
            None
        };

        let links = match state.index.index_volume_links(&vol_info.id) {
            Ok(stats) => {
                if let Err(err) = state.index.save_dirty_links(Some(&vol_info.id)) {
                    warn!(volume = %vol_info.id, error = %err, "failed saving link graph");
                }
                Some(stats)
            }
            Err(err) => {
                warn!(volume = %vol_info.id, error = %err, "link indexing failed");
                None
            }
        };

        if watch && state.watch_enabled {
            if let Some(mp) = vol_info.mount_point.clone() {
                if let Err(err) = state.watchers.watch_volume(vol_info.id.clone(), mp) {
                    warn!(volume = %vol_info.id, error = %err, "failed to attach watcher after scan");
                }
            }
        }

        Ok(IndexSummary {
            volume: vol_info,
            added: delta.added,
            updated: delta.updated,
            removed: delta.removed,
            unchanged: delta.unchanged,
            scan_elapsed_ms,
            scan_backend,
            content,
            links,
        })
    })
    .await?
}

async fn handle_request(state: Arc<DaemonState>, req: IpcRequest) -> IpcResponse {
    match req {
        IpcRequest::Ping => IpcResponse::Pong,
        IpcRequest::Status => IpcResponse::Status {
            index: state.index.status(),
            active_watchers: state.watchers.active_count(),
        },
        IpcRequest::ListVolumes => IpcResponse::Volumes(state.index.list_volumes()),
        IpcRequest::Search(query) => {
            let state_clone = Arc::clone(&state);
            match tokio::task::spawn_blocking(move || state_clone.index.search(&query)).await {
                Ok(resp) => IpcResponse::Search(resp),
                Err(e) => IpcResponse::Error {
                    message: format!("search task failed: {e}"),
                },
            }
        }
        IpcRequest::IndexPath {
            path,
            watch,
            index_content,
        } => match index_root_async(state, path, watch, index_content).await {
            Ok(summary) => IpcResponse::Indexed(summary),
            Err(e) => IpcResponse::Error {
                message: format!("indexing failed: {e}"),
            },
        },
        IpcRequest::Compact => {
            let state_clone = Arc::clone(&state);
            match tokio::task::spawn_blocking(move || state_clone.index.compact_all()).await {
                Ok(Ok(n)) => IpcResponse::Ack {
                    message: format!("compacted {n} volume content index(es)"),
                },
                Ok(Err(e)) => IpcResponse::Error {
                    message: format!("compaction failed: {e}"),
                },
                Err(e) => IpcResponse::Error {
                    message: format!("compaction task panicked: {e}"),
                },
            }
        }
        IpcRequest::RemoveVolume { volume_id } => {
            state.watchers.unwatch_volume(&volume_id);
            match state.index.remove_volume(&volume_id) {
                Ok(removed) => IpcResponse::Ack {
                    message: format!("removed volume {} (existed={})", volume_id, removed),
                },
                Err(e) => IpcResponse::Error {
                    message: format!("failed removing volume: {e}"),
                },
            }
        }
        IpcRequest::PrepareEject { volume_id } => {
            let unwatched = state.watchers.unwatch_volume(&volume_id);
            let _ = state.index.persist_volume(&volume_id);
            let marked = state.index.mark_volume_offline(&volume_id);
            IpcResponse::Ack {
                message: format!(
                    "volume {} prepared for safe eject (watcher_released={}, marked_offline={})",
                    volume_id, unwatched, marked
                ),
            }
        }
        IpcRequest::Hello { client, proto_version } => {
            info!(client = %client, client_proto = proto_version, "client hello");
            IpcResponse::Hello {
                proto_version: PROTO_VERSION,
                server_version: env!("CARGO_PKG_VERSION").to_string(),
            }
        }
        IpcRequest::Backlinks { path } => {
            blocking(state, move |s| s.index.backlinks(&path).map(IpcResponse::Backlinks)).await
        }
        IpcRequest::Outlinks { path } => {
            blocking(state, move |s| s.index.outlinks(&path).map(IpcResponse::Outlinks)).await
        }
        IpcRequest::ResolveLink { from, target } => {
            blocking(state, move |s| {
                s.index.resolve_link(&from, &target).map(IpcResponse::LinkTarget)
            })
            .await
        }
        IpcRequest::CompleteLink { from, prefix, limit } => {
            blocking(state, move |s| {
                s.index
                    .complete_link(&from, &prefix, limit.clamp(1, 500))
                    .map(IpcResponse::Completions)
            })
            .await
        }
        IpcRequest::Tags { scope } => {
            blocking(state, move |s| s.index.tags(scope.as_deref()).map(IpcResponse::Tags)).await
        }
        IpcRequest::ByTag { tag, scope } => {
            blocking(state, move |s| {
                s.index
                    .notes_by_tag(&tag, scope.as_deref())
                    .map(IpcResponse::Notes)
            })
            .await
        }
        IpcRequest::ListCollections => IpcResponse::Collections(state.index.collections()),
        IpcRequest::SetCollection { path, enabled } => {
            blocking(state, move |s| {
                s.index
                    .set_collection(&path, enabled)
                    .map(IpcResponse::LinksIndexed)
            })
            .await
        }
        IpcRequest::Annotations { path } => {
            blocking(state, move |s| s.index.annotations(&path).map(IpcResponse::Annotations)).await
        }
        IpcRequest::SavedSearches => {
            blocking(state, move |s| s.index.saved_searches().map(IpcResponse::SavedSearches)).await
        }
        IpcRequest::AddTags { path, tags } => {
            blocking(state, move |s| s.index.add_tags(&path, &tags).map(IpcResponse::Annotations))
                .await
        }
        IpcRequest::RemoveTags { path, tags } => {
            blocking(state, move |s| {
                s.index.remove_tags(&path, &tags).map(IpcResponse::Annotations)
            })
            .await
        }
        IpcRequest::SetNote { path, note } => {
            blocking(state, move |s| {
                s.index
                    .set_note(&path, note.as_deref())
                    .map(IpcResponse::Annotations)
            })
            .await
        }
        IpcRequest::AddHighlight { path, highlight } => {
            blocking(state, move |s| {
                s.index
                    .add_highlight(&path, highlight)
                    .map(IpcResponse::Highlight)
            })
            .await
        }
        IpcRequest::RemoveHighlight { id } => {
            blocking(state, move |s| {
                s.index
                    .remove_highlight(id)
                    .map(|ok| IpcResponse::Count(ok as u64))
            })
            .await
        }
        IpcRequest::PutSavedSearch { name, query, mode, scope } => {
            blocking(state, move |s| {
                s.index
                    .put_saved_search(&name, &query, mode, scope)
                    .map(IpcResponse::SavedSearch)
            })
            .await
        }
        IpcRequest::DeleteSavedSearch { name } => {
            blocking(state, move |s| {
                s.index
                    .delete_saved_search(&name)
                    .map(|ok| IpcResponse::Count(ok as u64))
            })
            .await
        }
        IpcRequest::MissingAnnotations => {
            blocking(state, move |s| {
                s.index.missing_annotations().map(IpcResponse::AnnotationList)
            })
            .await
        }
        IpcRequest::PruneMissingAnnotations { older_than_days } => {
            blocking(state, move |s| {
                s.index
                    .prune_missing_annotations(older_than_days)
                    .map(|n| IpcResponse::Count(n as u64))
            })
            .await
        }
        IpcRequest::ExportAnnotations => {
            blocking(state, move |s| {
                s.index.export_annotations().map(IpcResponse::AnnotationsExport)
            })
            .await
        }
        IpcRequest::ImportAnnotations { json, mode } => {
            blocking(state, move |s| {
                s.index
                    .import_annotations(&json, mode)
                    .map(IpcResponse::AnnotationsImported)
            })
            .await
        }
        IpcRequest::Related { path, text, limit } => {
            blocking(state, move |s| {
                s.index
                    .related(path.as_deref(), text.as_deref(), limit)
                    .map(IpcResponse::Related)
            })
            .await
        }
        IpcRequest::SemanticStatus => {
            blocking(state, move |s| Ok(IpcResponse::SemanticStatus(s.index.semantic_status()))).await
        }
        IpcRequest::SetSemanticRoot { path, enabled } => {
            let resp = blocking(Arc::clone(&state), move |s| {
                s.index
                    .set_semantic_root(&path, enabled)
                    .map(IpcResponse::SemanticStatus)
            })
            .await;
            if enabled && !state.index.semantic_model_ready() {
                spawn_semantic_setup(state);
            }
            resp
        }
        IpcRequest::SemanticSetup => {
            if state.index.semantic_model_ready() {
                IpcResponse::Ack { message: "semantic model already installed".into() }
            } else {
                spawn_semantic_setup(state);
                IpcResponse::Ack { message: "downloading the semantic model".into() }
            }
        }
        IpcRequest::ReadChunk {
            path,
            start_line,
            max_lines,
            anchor,
        } => {
            blocking(state, move |s| {
                s.index
                    .read_chunk(&path, start_line, max_lines, anchor.as_deref())
                    .map(IpcResponse::Chunk)
            })
            .await
        }
        IpcRequest::KnowledgeMap(opts) => {
            blocking(state, move |s| {
                s.index.knowledge_map(&opts).map(IpcResponse::KnowledgeMap)
            })
            .await
        }
        IpcRequest::SetAutoLabels {
            path,
            labels,
            summary,
            ai_refined,
        } => {
            blocking(state, move |s| {
                s.index
                    .set_auto_labels(&path, labels, summary, ai_refined)?;
                Ok(IpcResponse::Ack {
                    message: "auto-labels updated".into(),
                })
            })
            .await
        }
        IpcRequest::Shutdown => {
            state.shutdown_flag.store(true, Ordering::SeqCst);
            state.shutdown_notify.notify_waiters();
            IpcResponse::Ack {
                message: "shutting down magnid".to_string(),
            }
        }
    }
}

/// One-time, SHA-256-verified download of the embedding model and ONNX Runtime.
fn spawn_semantic_setup(state: Arc<DaemonState>) {
    let _ = std::thread::Builder::new()
        .name("magni-semantic-setup".into())
        .spawn(move || {
            info!("downloading semantic model");
            match state.index.semantic_setup(|_, _| {}) {
                Ok(()) => info!("semantic model ready"),
                Err(err) => warn!(error = %err, "semantic model download failed"),
            }
        });
}

/// Embeds queued documents under semantic roots. Throttled so it never competes with the user:
/// background thread priority (CPU and I/O), one inference thread, ~50% duty cycle, paused on
/// battery, model unloaded after 2 minutes idle.
fn spawn_semantic_worker(state: Arc<DaemonState>) -> Result<()> {
    use std::time::{Duration, Instant};
    std::thread::Builder::new()
        .name("magni-semantic".into())
        .spawn(move || {
            enter_background_mode();
            state.index.semantic_reconcile_all();
            if state.index.semantic_active() && !state.index.semantic_model_ready() {
                spawn_semantic_setup(Arc::clone(&state));
            }
            let mut was_busy = false;
            while !state.shutdown_flag.load(Ordering::Relaxed) {
                state.index.semantic_maintenance(Duration::from_secs(120));
                if state.index.semantic_pending() == 0 {
                    if was_busy {
                        info!("semantic indexing caught up");
                        was_busy = false;
                    }
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
                let paused = state.index.semantic_pause_on_battery() && on_battery();
                state.index.set_semantic_paused(paused);
                if paused {
                    std::thread::sleep(Duration::from_secs(30));
                    continue;
                }
                let t = Instant::now();
                match state.index.semantic_step(4) {
                    Ok(step) if step.blocked => std::thread::sleep(Duration::from_secs(5)),
                    Ok(step) => {
                        was_busy = true;
                        if step.files > 0 {
                            tracing::debug!(files = step.files, passages = step.passages, remaining = step.remaining, "embedded");
                        }
                        std::thread::sleep(t.elapsed().min(Duration::from_secs(2)));
                    }
                    Err(err) => {
                        warn!(error = %err, "semantic indexing failed; retrying in 60 s");
                        std::thread::sleep(Duration::from_secs(60));
                    }
                }
            }
        })?;
    Ok(())
}

#[cfg(windows)]
fn enter_background_mode() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
    };
    // SAFETY: pseudo-handle of the calling thread; lowers its CPU, I/O and memory priority.
    unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN);
    }
}

#[cfg(not(windows))]
fn enter_background_mode() {}

#[cfg(windows)]
fn on_battery() -> bool {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut s: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: plain out-parameter. ACLineStatus: 0 = offline (battery), 1 = online, 255 = unknown.
    unsafe { GetSystemPowerStatus(&mut s) != 0 && s.ACLineStatus == 0 }
}

#[cfg(not(windows))]
fn on_battery() -> bool {
    false
}

/// Run an index call on the blocking pool and map errors into `IpcResponse::Error`.
async fn blocking<F>(state: Arc<DaemonState>, f: F) -> IpcResponse
where
    F: FnOnce(&DaemonState) -> Result<IpcResponse> + Send + 'static,
{
    match tokio::task::spawn_blocking(move || f(&state)).await {
        Ok(Ok(resp)) => resp,
        Ok(Err(e)) => IpcResponse::Error {
            message: e.to_string(),
        },
        Err(e) => IpcResponse::Error {
            message: format!("task failed: {e}"),
        },
    }
}

#[cfg(windows)]
async fn run_ipc_server(pipe_name: &str, state: Arc<DaemonState>) -> Result<()> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(pipe_name)?;

    loop {
        tokio::select! {
            _ = state.shutdown_notify.notified() => {
                info!("shutdown signal received");
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                info!("ctrl-c received, shutting down");
                break;
            }
            res = server.connect() => {
                res?;
                let connected = server;
                // Immediately create next pipe instance so concurrent clients never block.
                server = ServerOptions::new().create(pipe_name)?;

                let state_conn = Arc::clone(&state);
                tokio::spawn(async move {
                    let mut conn = connected;
                    match read_frame::<_, IpcRequest>(&mut conn).await {
                        Ok(req) => {
                            let resp = handle_request(state_conn, req).await;
                            if let Err(err) = write_frame(&mut conn, &resp).await {
                                warn!(error = %err, "failed writing IPC response");
                            }
                        }
                        Err(err) => {
                            warn!(error = %err, "failed reading IPC request");
                        }
                    }
                });
            }
        }
        if state.shutdown_flag.load(Ordering::SeqCst) {
            break;
        }
    }

    Ok(())
}

#[cfg(not(windows))]
async fn run_ipc_server(socket_path: &str, state: Arc<DaemonState>) -> Result<()> {
    use tokio::net::UnixListener;

    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)?;

    loop {
        tokio::select! {
            _ = state.shutdown_notify.notified() => break,
            _ = tokio::signal::ctrl_c() => break,
            res = listener.accept() => {
                let (mut stream, _) = res?;
                let state_conn = Arc::clone(&state);
                tokio::spawn(async move {
                    if let Ok(req) = read_frame::<_, IpcRequest>(&mut stream).await {
                        let resp = handle_request(state_conn, req).await;
                        let _ = write_frame(&mut stream, &resp).await;
                    }
                });
            }
        }
        if state.shutdown_flag.load(Ordering::SeqCst) {
            break;
        }
    }

    let _ = std::fs::remove_file(socket_path);
    Ok(())
}
