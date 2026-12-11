use magni_core::{
    FileAnnotations, FilesystemKind, IgnoreRules, KnowledgeMapOptions, KnowledgeMapResponse,
    MagniConfig, Query, SearchResponse, SemanticStatus, VolumeId, VolumeInfo,
};
use magni_fs::ntfs::{
    DEFAULT_USN_PIPE, NTFS_ROOT_FRN_INDEX, UsnCursor, UsnCursorStore, UsnDeltaStatus,
    UsnPathDeltaBatch, query_usn_journal_direct, read_usn_path_deltas_direct,
};
use magni_fs::{
    FsChange, FsChangeKind, VolumeWatchManager, discover_mounted_volumes, inspect_root, scan_root,
};
use magni_index::content::ingest::read_text_file;
use magni_index::{IndexManager, IndexStatus};
use magni_ipc::usn::{UsnRequest, UsnResponse, send_usn_request};
use magni_ipc::{IpcRequest, IpcResponse, send_request};
use parking_lot::Mutex;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
enum QueryCmd {
    Search { gen_id: u64, query: Query },
    LoadPreview { gen_id: u64, full_path: String, online: bool },
    Annotate { full_path: String, op: AnnotOp },
    RefreshStatus,
    RefreshSemantic,
}

/// K3 annotation operations on one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnnotOp {
    Load,
    AddTags(Vec<String>),
    RemoveTags(Vec<String>),
    SetNote(Option<String>),
}

impl AnnotOp {
    fn to_request(&self, path: PathBuf) -> IpcRequest {
        match self.clone() {
            AnnotOp::Load => IpcRequest::Annotations { path },
            AnnotOp::AddTags(tags) => IpcRequest::AddTags { path, tags },
            AnnotOp::RemoveTags(tags) => IpcRequest::RemoveTags { path, tags },
            AnnotOp::SetNote(note) => IpcRequest::SetNote { path, note },
        }
    }
}

#[derive(Debug, Clone)]
enum IndexerCmd {
    IndexPath { path: PathBuf },
    RemoveVolume { volume_id: VolumeId },
    SyncAllOnline,
    SetSemanticRoot { path: PathBuf, enabled: bool },
    SemanticSetup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexingStage {
    CheckingDiff,
    ScanningFiles,
    IndexingContent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewNote {
    OfflineDrive,
    DirectoryListing(usize),
    UnsupportedRichOrBinary,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexingSummaryDetail {
    UsnDiff {
        via_service: bool,
        changed: u64,
        removed: u64,
        raw_events: u64,
    },
    ScanDiff {
        backend: Option<String>,
        added: u64,
        updated: u64,
        removed: u64,
    },
}

#[derive(Debug, Clone)]
pub enum BackendEvent {
    SearchResult {
        gen_id: u64,
        daemon_connected: bool,
        response: SearchResponse,
    },
    PreviewLoaded {
        gen_id: u64,
        full_path: String,
        lines: Vec<String>,
        note: Option<PreviewNote>,
    },
    Annotations {
        full_path: String,
        /// The request changed something (errors are worth surfacing).
        mutation: bool,
        result: Result<FileAnnotations, String>,
    },
    IndexingStarted {
        path: PathBuf,
    },
    IndexingProgress {
        path: PathBuf,
        stage: IndexingStage,
        done: u64,
        total: u64,
    },
    IndexingFinished {
        path: PathBuf,
        files_indexed: u64,
        content_indexed: u64,
        elapsed_ms: u64,
        detail: Option<IndexingSummaryDetail>,
        error: Option<String>,
    },
    VolumeRemoved {
        volume_id: VolumeId,
        error: Option<String>,
    },
    LiveChangesApplied {
        changes: usize,
    },
    Status {
        daemon_connected: bool,
        index: IndexStatus,
        volumes: Vec<VolumeInfo>,
        active_watchers: usize,
    },
    SemanticStatus(SemanticStatus),
    SemanticError(String),
    AskResult {
        gen_id: u64,
        result: Result<magni_ask::AskResult, String>,
    },
    KnowledgeMapLoaded {
        gen_id: u64,
        result: Result<KnowledgeMapResponse, String>,
    },
    LabelsRefined {
        full_path: String,
        result: Result<(Vec<String>, Option<String>), String>,
    },
}

struct StandaloneRuntime {
    mgr: Arc<IndexManager>,
    watchers: VolumeWatchManager,
    usn_cursors: UsnCursorStore,
}

impl StandaloneRuntime {
    fn init(config: &MagniConfig, evt_tx: Sender<BackendEvent>) -> Arc<Self> {
        let mgr = Arc::new(IndexManager::with_max_content_bytes(
            config.data_dir.clone(),
            config.max_content_file_bytes,
        ));
        let _ = mgr.load_from_disk();
        let mounted: Vec<_> = discover_mounted_volumes()
            .into_iter()
            .map(|d| d.info)
            .collect();
        mgr.sync_mounted_volumes(&mounted);

        let ignore = IgnoreRules::from_config(config);
        let (fs_tx, fs_rx) = mpsc::channel::<FsChange>();
        let watchers = VolumeWatchManager::new(fs_tx, ignore);

        for vol in mgr.list_volumes() {
            if vol.online {
                if let Some(mp) = vol.mount_point {
                    let _ = watchers.watch_volume(vol.id, mp);
                }
            }
        }

        // Catch up note collections edited while the app was closed.
        let mgr_links = Arc::clone(&mgr);
        let _ = std::thread::Builder::new()
            .name("magni-app-links-catchup".into())
            .spawn(move || {
                mgr_links.index_all_links();
                let _ = mgr_links.save_dirty_links(None);
            });

        // K4 semantic background worker (idle = zero work, model stays unloaded).
        let mgr_sem = Arc::clone(&mgr);
        let evt_sem = evt_tx.clone();
        let _ = std::thread::Builder::new()
            .name("magni-app-semantic".into())
            .spawn(move || {
                mgr_sem.semantic_reconcile_all();
                loop {
                    mgr_sem.semantic_maintenance(Duration::from_secs(120));
                    if mgr_sem.semantic_pending() == 0 {
                        std::thread::sleep(Duration::from_secs(2));
                        continue;
                    }
                    let t = Instant::now();
                    match mgr_sem.semantic_step(4) {
                        Ok(step) if step.blocked => std::thread::sleep(Duration::from_secs(5)),
                        Ok(step) => {
                            if step.files > 0 || step.remaining == 0 {
                                let _ = evt_sem
                                    .send(BackendEvent::SemanticStatus(mgr_sem.semantic_status()));
                            }
                            std::thread::sleep(t.elapsed().min(Duration::from_secs(2)));
                        }
                        Err(_) => std::thread::sleep(Duration::from_secs(30)),
                    }
                }
            });

        let mgr_bg = Arc::clone(&mgr);
        let _ = std::thread::Builder::new()
            .name("magni-app-live-watch".into())
            .spawn(move || {
                let mut dirty_volumes: HashSet<VolumeId> = HashSet::new();
                let mut last_flush = Instant::now();

                loop {
                    match fs_rx.recv_timeout(Duration::from_millis(500)) {
                        Ok(first) => {
                            let mut batch = vec![first];
                            let deadline = Instant::now() + Duration::from_millis(120);
                            while Instant::now() < deadline {
                                match fs_rx.recv_timeout(Duration::from_millis(25)) {
                                    Ok(more) => batch.push(more),
                                    Err(_) => break,
                                }
                            }

                            let count = batch.len();
                            for change in batch {
                                dirty_volumes.insert(change.volume_id.clone());
                                match change.kind {
                                    FsChangeKind::Upsert(rec) => {
                                        mgr_bg.upsert_file(&change.volume_id, rec);
                                    }
                                    FsChangeKind::Remove { rel_path } => {
                                        mgr_bg.remove_file(&change.volume_id, &rel_path);
                                    }
                                }
                            }

                            let _ = evt_tx.send(BackendEvent::LiveChangesApplied { changes: count });
                            let _ = evt_tx.send(BackendEvent::Status {
                                daemon_connected: false,
                                index: mgr_bg.status(),
                                volumes: mgr_bg.list_volumes(),
                                active_watchers: dirty_volumes.len().max(1),
                            });
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }

                    if !dirty_volumes.is_empty() && last_flush.elapsed() >= Duration::from_secs(15)
                    {
                        for vid in dirty_volumes.drain() {
                            let _ = mgr_bg.persist_volume(&vid);
                        }
                        let _ = mgr_bg.flush_all();
                        last_flush = Instant::now();
                    }
                }
            });

        let usn_cursors = UsnCursorStore::new(&config.data_dir);
        Arc::new(Self {
            mgr,
            watchers,
            usn_cursors,
        })
    }

    fn flush_now(&self) {
        for vol in self.mgr.list_volumes() {
            let _ = self.mgr.persist_volume(&vol.id);
        }
        let _ = self.mgr.save_semantic(true);
        let _ = self.mgr.flush_all();
    }

    fn ensure_watching_all_online(&self) {
        for vol in self.mgr.list_volumes() {
            if vol.online {
                if let Some(mp) = vol.mount_point {
                    let _ = self.watchers.watch_volume(vol.id, mp);
                }
            }
        }
    }
}

type SharedStandalone = Arc<Mutex<Option<Arc<StandaloneRuntime>>>>;

fn get_or_init_standalone(
    shared: &SharedStandalone,
    config: &MagniConfig,
    evt_tx: &Sender<BackendEvent>,
) -> Arc<StandaloneRuntime> {
    let mut guard = shared.lock();
    if let Some(existing) = guard.as_ref() {
        return Arc::clone(existing);
    }
    let created = StandaloneRuntime::init(config, evt_tx.clone());
    *guard = Some(Arc::clone(&created));
    created
}

/// Non-blocking dual-lane backend:
/// - Lane 1 (`magni-ui-query`): dedicated sub-5ms Search / Preview / Status thread (NEVER blocked by indexing!)
/// - Lane 2 (`magni-ui-indexer`): background lock-free indexing & delta sync thread
pub struct SearchBackend {
    config: MagniConfig,
    evt_tx: Sender<BackendEvent>,
    query_tx: Sender<QueryCmd>,
    indexer_tx: Sender<IndexerCmd>,
    shared_standalone: SharedStandalone,
    spawned_daemon: Arc<AtomicBool>,
    latest_search_gen: Arc<AtomicU64>,
    latest_preview_gen: Arc<AtomicU64>,
    latest_ask_gen: Arc<AtomicU64>,
    latest_map_gen: Arc<AtomicU64>,
}

impl SearchBackend {
    pub fn spawn(config: MagniConfig) -> (Self, Receiver<BackendEvent>) {
        let (query_tx, query_rx) = mpsc::channel::<QueryCmd>();
        let (indexer_tx, indexer_rx) = mpsc::channel::<IndexerCmd>();
        let (evt_tx, evt_rx) = mpsc::channel::<BackendEvent>();

        let latest_search_gen = Arc::new(AtomicU64::new(0));
        let latest_preview_gen = Arc::new(AtomicU64::new(0));
        let latest_ask_gen = Arc::new(AtomicU64::new(0));
        let latest_map_gen = Arc::new(AtomicU64::new(0));
        let shared_standalone: SharedStandalone = Arc::new(Mutex::new(None));
        let spawned_daemon = Arc::new(AtomicBool::new(false));
        let daemon_init = Arc::new((std::sync::Mutex::new(false), Condvar::new()));
        let config_for_self = config.clone();
        let evt_for_self = evt_tx.clone();

        // Lane 1: Fast Query / Preview thread (NEVER blocks on indexing!)
        {
            let cfg = config.clone();
            let evt = evt_tx.clone();
            let shared = Arc::clone(&shared_standalone);
            let spawned = Arc::clone(&spawned_daemon);
            let init_gate = Arc::clone(&daemon_init);
            let search_gen_bg = Arc::clone(&latest_search_gen);
            let preview_gen_bg = Arc::clone(&latest_preview_gen);

            std::thread::Builder::new()
                .name("magni-ui-query".into())
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("failed creating query runtime");

                    // Ensure a shared `magnid` daemon is running when installed beside `mymagni`,
                    // so GUI, CLI, `magni mcp`, and MyMD share one warm in-RAM index.
                    try_autostart_daemon(&rt, &cfg, &spawned);
                    {
                        let (lock, cv) = &*init_gate;
                        if let Ok(mut ready) = lock.lock() {
                            *ready = true;
                            cv.notify_all();
                        }
                    }
                    send_status_event(&rt, &cfg, &shared, &evt);

                    while let Ok(first_cmd) = query_rx.recv() {
                        let mut pending = vec![first_cmd];
                        while let Ok(more) = query_rx.try_recv() {
                            pending.push(more);
                        }

                        for cmd in pending {
                            match cmd {
                                QueryCmd::Search { gen_id, query } => {
                                    if gen_id < search_gen_bg.load(Ordering::Acquire) {
                                        continue;
                                    }
                                    let (connected, response) =
                                        run_search(&rt, &cfg, &shared, &evt, &query);
                                    if gen_id >= search_gen_bg.load(Ordering::Acquire) {
                                        let _ = evt.send(BackendEvent::SearchResult {
                                            gen_id,
                                            daemon_connected: connected,
                                            response,
                                        });
                                    }
                                }
                                QueryCmd::LoadPreview {
                                    gen_id,
                                    full_path,
                                    online,
                                } => {
                                    if gen_id < preview_gen_bg.load(Ordering::Acquire) {
                                        continue;
                                    }
                                    let (lines, note) = load_file_preview(&full_path, online);
                                    if gen_id >= preview_gen_bg.load(Ordering::Acquire) {
                                        let _ = evt.send(BackendEvent::PreviewLoaded {
                                            gen_id,
                                            full_path,
                                            lines,
                                            note,
                                        });
                                    }
                                }
                                QueryCmd::Annotate { full_path, op } => {
                                    let result =
                                        run_annotate(&rt, &cfg, &shared, &evt, &full_path, &op);
                                    let _ = evt.send(BackendEvent::Annotations {
                                        full_path,
                                        mutation: op != AnnotOp::Load,
                                        result,
                                    });
                                }
                                QueryCmd::RefreshStatus => {
                                    send_status_event(&rt, &cfg, &shared, &evt);
                                }
                                QueryCmd::RefreshSemantic => {
                                    if let Some(st) =
                                        fetch_semantic_status(&rt, &cfg, &shared, &evt)
                                    {
                                        let _ = evt.send(BackendEvent::SemanticStatus(st));
                                    }
                                }
                            }
                        }
                    }
                })
                .expect("failed spawning query thread");
        }

        // Lane 2: Background Indexing / Sync thread (runs completely independently of searches!)
        {
            let cfg = config;
            let evt = evt_tx;
            let shared = Arc::clone(&shared_standalone);
            let init_gate = Arc::clone(&daemon_init);

            std::thread::Builder::new()
                .name("magni-ui-indexer".into())
                .spawn(move || {
                    let (lock, cv) = &*init_gate;
                    if let Ok(mut ready) = lock.lock() {
                        while !*ready {
                            match cv.wait(ready) {
                                Ok(g) => ready = g,
                                Err(_) => break,
                            }
                        }
                    }

                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("failed creating indexer runtime");

                    while let Ok(cmd) = indexer_rx.recv() {
                        match cmd {
                            IndexerCmd::IndexPath { path } => {
                                let _ = evt.send(BackendEvent::IndexingStarted {
                                    path: path.clone(),
                                });
                                let res = run_index_path(&rt, &cfg, &shared, &path, &evt);
                                match res {
                                    Ok((files_indexed, content_indexed, elapsed_ms, detail)) => {
                                        let _ = evt.send(BackendEvent::IndexingFinished {
                                            path,
                                            files_indexed,
                                            content_indexed,
                                            elapsed_ms,
                                            detail,
                                            error: None,
                                        });
                                    }
                                    Err(err) => {
                                        let _ = evt.send(BackendEvent::IndexingFinished {
                                            path,
                                            files_indexed: 0,
                                            content_indexed: 0,
                                            elapsed_ms: 0,
                                            detail: None,
                                            error: Some(err.to_string()),
                                        });
                                    }
                                }
                                send_status_event(&rt, &cfg, &shared, &evt);
                            }
                            IndexerCmd::RemoveVolume { volume_id } => {
                                let err = run_remove_volume(&rt, &cfg, &shared, &evt, &volume_id)
                                    .err()
                                    .map(|e| e.to_string());
                                let _ = evt.send(BackendEvent::VolumeRemoved {
                                    volume_id,
                                    error: err,
                                });
                                send_status_event(&rt, &cfg, &shared, &evt);
                            }
                            IndexerCmd::SyncAllOnline => {
                                let (_, _, vols, _) = fetch_status(&rt, &cfg, &shared, &evt);
                                for vol in vols {
                                    if !vol.online {
                                        continue;
                                    }
                                    let Some(mp) = vol.mount_point else {
                                        continue;
                                    };
                                    let _ = evt.send(BackendEvent::IndexingStarted {
                                        path: mp.clone(),
                                    });
                                    match run_index_path(&rt, &cfg, &shared, &mp, &evt) {
                                        Ok((files_indexed, content_indexed, elapsed_ms, detail)) => {
                                            let _ = evt.send(BackendEvent::IndexingFinished {
                                                path: mp,
                                                files_indexed,
                                                content_indexed,
                                                elapsed_ms,
                                                detail,
                                                error: None,
                                            });
                                        }
                                        Err(err) => {
                                            let _ = evt.send(BackendEvent::IndexingFinished {
                                                path: mp,
                                                files_indexed: 0,
                                                content_indexed: 0,
                                                elapsed_ms: 0,
                                                detail: None,
                                                error: Some(err.to_string()),
                                            });
                                        }
                                    }
                                }
                                send_status_event(&rt, &cfg, &shared, &evt);
                            }
                            IndexerCmd::SetSemanticRoot { path, enabled } => {
                                match run_set_semantic_root(&rt, &cfg, &shared, &evt, &path, enabled)
                                {
                                    Ok(st) => {
                                        let _ = evt.send(BackendEvent::SemanticStatus(st));
                                    }
                                    Err(err) => {
                                        let _ = evt.send(BackendEvent::SemanticError(err));
                                    }
                                }
                            }
                            IndexerCmd::SemanticSetup => {
                                if let Err(err) = run_semantic_setup(&rt, &cfg, &shared, &evt) {
                                    let _ = evt.send(BackendEvent::SemanticError(err));
                                } else if let Some(st) =
                                    fetch_semantic_status(&rt, &cfg, &shared, &evt)
                                {
                                    let _ = evt.send(BackendEvent::SemanticStatus(st));
                                }
                            }
                        }
                    }
                })
                .expect("failed spawning indexer thread");
        }

        (
            Self {
                config: config_for_self,
                evt_tx: evt_for_self,
                query_tx,
                indexer_tx,
                shared_standalone,
                spawned_daemon,
                latest_search_gen,
                latest_preview_gen,
                latest_ask_gen,
                latest_map_gen,
            },
            evt_rx,
        )
    }

    /// Persist all dirty standalone partitions & Tier 2 shards synchronously before clean exit,
    /// and shut down `magnid` if this MyMagni tray session auto-started it.
    pub fn flush_for_shutdown(&self) {
        if let Some(st) = self.shared_standalone.lock().clone() {
            st.flush_now();
        }
        if self.spawned_daemon.swap(false, Ordering::AcqRel) {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                let pipe = self.config.pipe_name.clone();
                let _ = rt.block_on(async move {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(1500),
                        send_request(&pipe, &IpcRequest::Shutdown),
                    )
                    .await;
                });
            }
        }
    }

    pub fn submit_search(&self, query: Query) -> u64 {
        let gen_id = self.latest_search_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.query_tx.send(QueryCmd::Search { gen_id, query });
        gen_id
    }

    pub fn request_preview(&self, full_path: String, online: bool) -> u64 {
        let gen_id = self.latest_preview_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.query_tx.send(QueryCmd::LoadPreview {
            gen_id,
            full_path,
            online,
        });
        gen_id
    }

    /// Load or change a file's annotations; answered with `BackendEvent::Annotations`.
    pub fn annotate(&self, full_path: String, op: AnnotOp) {
        let _ = self.query_tx.send(QueryCmd::Annotate { full_path, op });
    }

    pub fn index_path(&self, path: PathBuf) {
        let _ = self.indexer_tx.send(IndexerCmd::IndexPath { path });
    }

    pub fn remove_volume(&self, volume_id: VolumeId) {
        let _ = self.indexer_tx.send(IndexerCmd::RemoveVolume { volume_id });
    }

    pub fn sync_all_online(&self) {
        let _ = self.indexer_tx.send(IndexerCmd::SyncAllOnline);
    }

    pub fn refresh_status(&self) {
        let _ = self.query_tx.send(QueryCmd::RefreshStatus);
    }

    pub fn refresh_semantic_status(&self) {
        let _ = self.query_tx.send(QueryCmd::RefreshSemantic);
    }

    pub fn set_semantic_root(&self, path: PathBuf, enabled: bool) {
        let _ = self
            .indexer_tx
            .send(IndexerCmd::SetSemanticRoot { path, enabled });
    }

    pub fn semantic_setup(&self) {
        let _ = self.indexer_tx.send(IndexerCmd::SemanticSetup);
    }

    /// K6: run grounded Q&A on a dedicated thread so neither search nor indexing ever blocks.
    pub fn ask(&self, question: String, ask_cfg: magni_ask::AskConfig) -> u64 {
        let gen_id = self.latest_ask_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let cfg = self.config.clone();
        let shared = Arc::clone(&self.shared_standalone);
        let evt = self.evt_tx.clone();
        let latest = Arc::clone(&self.latest_ask_gen);
        let _ = std::thread::Builder::new()
            .name("magni-ui-ask".into())
            .spawn(move || {
                let res = run_ask(&cfg, &shared, &evt, &question, ask_cfg);
                if gen_id >= latest.load(Ordering::Acquire) {
                    let _ = evt.send(BackendEvent::AskResult {
                        gen_id,
                        result: res.map_err(|e| format!("{e:#}")),
                    });
                }
            });
        gen_id
    }

    /// K7: build the auto-labeled Knowledge Map off the UI thread.
    pub fn load_knowledge_map(&self, opts: KnowledgeMapOptions) -> u64 {
        let gen_id = self.latest_map_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let cfg = self.config.clone();
        let shared = Arc::clone(&self.shared_standalone);
        let evt = self.evt_tx.clone();
        let latest = Arc::clone(&self.latest_map_gen);
        let _ = std::thread::Builder::new()
            .name("magni-ui-map".into())
            .spawn(move || {
                let res = run_knowledge_map(&cfg, &shared, &evt, opts);
                if gen_id >= latest.load(Ordering::Acquire) {
                    let _ = evt.send(BackendEvent::KnowledgeMapLoaded {
                        gen_id,
                        result: res.map_err(|e| format!("{e:#}")),
                    });
                }
            });
        gen_id
    }

    /// K7: refine a document's auto-labels & summary with the configured K6 LLM and persist them.
    pub fn refine_labels_ai(
        &self,
        full_path: String,
        title: String,
        ask_cfg: magni_ask::AskConfig,
    ) {
        let cfg = self.config.clone();
        let shared = Arc::clone(&self.shared_standalone);
        let evt = self.evt_tx.clone();
        let _ = std::thread::Builder::new()
            .name("magni-ui-refine-labels".into())
            .spawn(move || {
                let res = run_refine_labels(&cfg, &shared, &evt, &full_path, &title, ask_cfg);
                let _ = evt.send(BackendEvent::LabelsRefined {
                    full_path,
                    result: res.map_err(|e| format!("{e:#}")),
                });
            });
    }
}

/// Locate a sibling `magnid` executable beside `mymagni.exe`, spawn it hidden if no daemon is
/// already serving `config.pipe_name`, and wait until it accepts `Ping` (or exits early).
fn try_autostart_daemon(
    rt: &tokio::runtime::Runtime,
    config: &MagniConfig,
    spawned_daemon: &AtomicBool,
) {
    // Already running (started externally or by an earlier session)? Reuse it without taking ownership.
    if rt.block_on(send_request(&config.pipe_name, &IpcRequest::Ping)).is_ok() {
        return;
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    let daemon_name = if cfg!(windows) { "magnid.exe" } else { "magnid" };
    let daemon_path = dir.join(daemon_name);
    if !daemon_path.is_file() {
        return;
    }

    let mut cmd = std::process::Command::new(&daemon_path);
    cmd.arg("--data-dir")
        .arg(&config.data_dir)
        .arg("--pipe")
        .arg(&config.pipe_name)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let Ok(mut child) = cmd.spawn() else {
        tracing::warn!("failed spawning sibling {}", daemon_path.display());
        return;
    };
    spawned_daemon.store(true, Ordering::Release);

    // Wait up to 15 s for `magnid` to finish loading persisted snapshots and bind the named pipe.
    // Abort immediately if the child process exits unexpectedly.
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if rt.block_on(send_request(&config.pipe_name, &IpcRequest::Ping)).is_ok() {
            tracing::info!("auto-started shared magnid at {}", daemon_path.display());
            return;
        }
        if let Ok(Some(status)) = child.try_wait() {
            tracing::warn!("auto-started magnid exited early with {status}");
            spawned_daemon.store(false, Ordering::Release);
            return;
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    tracing::warn!("timed out waiting for auto-started magnid pipe; falling back to standalone");
}

fn send_status_event(
    rt: &tokio::runtime::Runtime,
    config: &MagniConfig,
    shared: &SharedStandalone,
    evt_tx: &Sender<BackendEvent>,
) {
    let (connected, index, volumes, active_watchers) = fetch_status(rt, config, shared, evt_tx);
    let _ = evt_tx.send(BackendEvent::Status {
        daemon_connected: connected,
        index,
        volumes,
        active_watchers,
    });
    if let Some(st) = fetch_semantic_status(rt, config, shared, evt_tx) {
        let _ = evt_tx.send(BackendEvent::SemanticStatus(st));
    }
}

fn run_search(
    rt: &tokio::runtime::Runtime,
    config: &MagniConfig,
    shared: &SharedStandalone,
    evt_tx: &Sender<BackendEvent>,
    query: &Query,
) -> (bool, SearchResponse) {
    let pipe_res = rt.block_on(send_request(
        &config.pipe_name,
        &IpcRequest::Search(query.clone()),
    ));
    if let Ok(IpcResponse::Search(resp)) = pipe_res {
        return (true, resp);
    }
    let st = get_or_init_standalone(shared, config, evt_tx);
    (false, st.mgr.search(query))
}

/// Annotations go to `magnid` when it speaks protocol v3+, else to the embedded engine.
fn run_annotate(
    rt: &tokio::runtime::Runtime,
    config: &MagniConfig,
    shared: &SharedStandalone,
    evt_tx: &Sender<BackendEvent>,
    full_path: &str,
    op: &AnnotOp,
) -> Result<FileAnnotations, String> {
    let path = PathBuf::from(full_path);
    let hello = IpcRequest::Hello {
        client: "mymagni-app".into(),
        proto_version: magni_ipc::PROTO_VERSION,
    };
    if let Ok(IpcResponse::Hello { proto_version, .. }) =
        rt.block_on(send_request(&config.pipe_name, &hello))
    {
        if proto_version >= magni_proto::MIN_ANNOTATIONS_PROTO {
            return match rt.block_on(send_request(&config.pipe_name, &op.to_request(path))) {
                Ok(IpcResponse::Annotations(a)) => Ok(a),
                Ok(IpcResponse::Error { message }) => Err(message),
                Ok(other) => Err(format!("unexpected response: {other:?}")),
                Err(e) => Err(e.to_string()),
            };
        }
    }
    let st = get_or_init_standalone(shared, config, evt_tx);
    let res = match op {
        AnnotOp::Load => st.mgr.annotations(&path),
        AnnotOp::AddTags(tags) => st.mgr.add_tags(&path, tags),
        AnnotOp::RemoveTags(tags) => st.mgr.remove_tags(&path, tags),
        AnnotOp::SetNote(note) => st.mgr.set_note(&path, note.as_deref()),
    };
    res.map_err(|e| format!("{e:#}"))
}

fn daemon_supports_semantic(rt: &tokio::runtime::Runtime, config: &MagniConfig) -> bool {
    let hello = IpcRequest::Hello {
        client: "mymagni-app".into(),
        proto_version: magni_ipc::PROTO_VERSION,
    };
    matches!(
        rt.block_on(send_request(&config.pipe_name, &hello)),
        Ok(IpcResponse::Hello { proto_version, .. }) if proto_version >= magni_proto::MIN_SEMANTIC_PROTO
    )
}

fn fetch_semantic_status(
    rt: &tokio::runtime::Runtime,
    config: &MagniConfig,
    shared: &SharedStandalone,
    evt_tx: &Sender<BackendEvent>,
) -> Option<SemanticStatus> {
    if daemon_supports_semantic(rt, config) {
        if let Ok(IpcResponse::SemanticStatus(st)) =
            rt.block_on(send_request(&config.pipe_name, &IpcRequest::SemanticStatus))
        {
            return Some(st);
        }
    }
    let st = get_or_init_standalone(shared, config, evt_tx);
    Some(st.mgr.semantic_status())
}

fn run_set_semantic_root(
    rt: &tokio::runtime::Runtime,
    config: &MagniConfig,
    shared: &SharedStandalone,
    evt_tx: &Sender<BackendEvent>,
    path: &Path,
    enabled: bool,
) -> Result<SemanticStatus, String> {
    if daemon_supports_semantic(rt, config) {
        return match rt.block_on(send_request(
            &config.pipe_name,
            &IpcRequest::SetSemanticRoot {
                path: path.to_path_buf(),
                enabled,
            },
        )) {
            Ok(IpcResponse::SemanticStatus(st)) => Ok(st),
            Ok(IpcResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("unexpected response: {other:?}")),
            Err(e) => Err(e.to_string()),
        };
    }
    let st = get_or_init_standalone(shared, config, evt_tx);
    let status = st
        .mgr
        .set_semantic_root(path, enabled)
        .map_err(|e| format!("{e:#}"))?;
    if enabled && !st.mgr.semantic_model_ready() {
        let mgr = Arc::clone(&st.mgr);
        let evt = evt_tx.clone();
        let _ = std::thread::Builder::new()
            .name("magni-app-semantic-setup".into())
            .spawn(move || {
                let mut last = Instant::now();
                let res = mgr.semantic_setup(|_, _| {
                    if last.elapsed() >= Duration::from_millis(400) {
                        last = Instant::now();
                        let _ = evt.send(BackendEvent::SemanticStatus(mgr.semantic_status()));
                    }
                });
                let _ = evt.send(BackendEvent::SemanticStatus(mgr.semantic_status()));
                if let Err(err) = res {
                    let _ = evt.send(BackendEvent::SemanticError(format!("{err:#}")));
                }
            });
    }
    Ok(status)
}

fn run_semantic_setup(
    rt: &tokio::runtime::Runtime,
    config: &MagniConfig,
    shared: &SharedStandalone,
    evt_tx: &Sender<BackendEvent>,
) -> Result<(), String> {
    if daemon_supports_semantic(rt, config) {
        return match rt.block_on(send_request(&config.pipe_name, &IpcRequest::SemanticSetup)) {
            Ok(IpcResponse::Ack { .. }) => Ok(()),
            Ok(IpcResponse::Error { message }) => Err(message),
            Ok(other) => Err(format!("unexpected response: {other:?}")),
            Err(e) => Err(e.to_string()),
        };
    }
    let st = get_or_init_standalone(shared, config, evt_tx);
    let mut last = Instant::now();
    let res = st
        .mgr
        .semantic_setup(|_, _| {
            if last.elapsed() >= Duration::from_millis(400) {
                last = Instant::now();
                let _ = evt_tx.send(BackendEvent::SemanticStatus(st.mgr.semantic_status()));
            }
        })
        .map_err(|e| format!("{e:#}"));
    let _ = evt_tx.send(BackendEvent::SemanticStatus(st.mgr.semantic_status()));
    res
}

fn run_ask(
    config: &MagniConfig,
    shared: &SharedStandalone,
    evt_tx: &Sender<BackendEvent>,
    question: &str,
    ask_cfg: magni_ask::AskConfig,
) -> anyhow::Result<magni_ask::AskResult> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let k = ask_cfg.top_k.clamp(1, 20);
    let mut query = Query::parse_with_mode(question, magni_core::QueryMode::Hybrid);
    query.limit = (k * 4).max(30);
    query.before_context = 2;
    query.after_context = 2;
    let (_, resp) = run_search(&rt, config, shared, evt_tx, &query);

    let daemon_has_read_chunk = {
        let hello = IpcRequest::Hello {
            client: "mymagni-app".into(),
            proto_version: magni_ipc::PROTO_VERSION,
        };
        matches!(
            rt.block_on(send_request(&config.pipe_name, &hello)),
            Ok(IpcResponse::Hello { proto_version, .. }) if proto_version >= 5
        )
    };

    let sources = magni_ask::build_sources(
        &resp.hits,
        k,
        ask_cfg.max_chunk_lines,
        |path, start_line, max_lines| {
            if daemon_has_read_chunk {
                let req = IpcRequest::ReadChunk {
                    path: path.to_path_buf(),
                    start_line: Some(start_line),
                    max_lines,
                    anchor: None,
                };
                if let Ok(IpcResponse::Chunk(c)) =
                    rt.block_on(send_request(&config.pipe_name, &req))
                {
                    return Ok(c);
                }
            }
            let st = get_or_init_standalone(shared, config, evt_tx);
            st.mgr.read_chunk(path, Some(start_line), max_lines, None)
        },
    );

    let client = magni_ask::HttpLlmClient::new(ask_cfg);
    magni_ask::ask_with_client(question, sources, &client)
}

fn run_knowledge_map(
    config: &MagniConfig,
    shared: &SharedStandalone,
    evt_tx: &Sender<BackendEvent>,
    opts: KnowledgeMapOptions,
) -> anyhow::Result<KnowledgeMapResponse> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let hello = IpcRequest::Hello {
        client: "mymagni-app".into(),
        proto_version: magni_ipc::PROTO_VERSION,
    };
    if let Ok(IpcResponse::Hello { proto_version, .. }) =
        rt.block_on(send_request(&config.pipe_name, &hello))
    {
        if proto_version >= 6 {
            match rt.block_on(send_request(
                &config.pipe_name,
                &IpcRequest::KnowledgeMap(opts.clone()),
            )) {
                Ok(IpcResponse::KnowledgeMap(m)) => return Ok(m),
                Ok(IpcResponse::Error { message }) => anyhow::bail!(message),
                _ => {}
            }
        }
    }
    let st = get_or_init_standalone(shared, config, evt_tx);
    st.mgr.knowledge_map(&opts)
}

fn run_refine_labels(
    config: &MagniConfig,
    shared: &SharedStandalone,
    evt_tx: &Sender<BackendEvent>,
    full_path: &str,
    title: &str,
    ask_cfg: magni_ask::AskConfig,
) -> anyhow::Result<(Vec<String>, Option<String>)> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let path = PathBuf::from(full_path);
    let hello = IpcRequest::Hello {
        client: "mymagni-app".into(),
        proto_version: magni_ipc::PROTO_VERSION,
    };
    let proto_v = match rt.block_on(send_request(&config.pipe_name, &hello)) {
        Ok(IpcResponse::Hello { proto_version, .. }) => proto_version,
        _ => 0,
    };
    // Read the first ~100 lines of document text (works for PDF/Office too via ReadChunk).
    let excerpt = if proto_v >= 5 {
        match rt.block_on(send_request(
            &config.pipe_name,
            &IpcRequest::ReadChunk {
                path: path.clone(),
                start_line: Some(1),
                max_lines: 100,
                anchor: None,
            },
        )) {
            Ok(IpcResponse::Chunk(c)) => c.text,
            _ => {
                let st = get_or_init_standalone(shared, config, evt_tx);
                st.mgr.read_chunk(&path, Some(1), 100, None)?.text
            }
        }
    } else {
        let st = get_or_init_standalone(shared, config, evt_tx);
        st.mgr.read_chunk(&path, Some(1), 100, None)?.text
    };

    let client = magni_ask::HttpLlmClient::new(ask_cfg);
    let (labels, summary) = magni_ask::generate_labels(title, &excerpt, &client)?;

    if proto_v >= 6 {
        let _ = rt.block_on(send_request(
            &config.pipe_name,
            &IpcRequest::SetAutoLabels {
                path: path.clone(),
                labels: labels.clone(),
                summary: summary.clone(),
                ai_refined: true,
            },
        ));
    } else {
        let st = get_or_init_standalone(shared, config, evt_tx);
        st.mgr
            .set_auto_labels(&path, labels.clone(), summary.clone(), true)?;
    }
    Ok((labels, summary))
}

fn drive_letter_of_path(path: &Path) -> Option<char> {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

fn try_read_usn_path_deltas(
    rt: &tokio::runtime::Runtime,
    config: &MagniConfig,
    ignore: &IgnoreRules,
    drive: char,
    cursor: &UsnCursor,
    scope_root: &Path,
) -> Option<(UsnPathDeltaBatch, bool)> {
    // 1) Try elevated `magni-usn-svc` Named Pipe bridge first (zero-admin GUI!)
    if let Ok(UsnResponse::PathDeltas(batch)) = rt.block_on(send_usn_request(
        DEFAULT_USN_PIPE,
        &UsnRequest::ReadPathDeltas {
            drive,
            journal_id: cursor.journal_id,
            start_usn: cursor.next_usn,
            scope_root: scope_root.to_path_buf(),
            excluded_dir_names: config.excluded_dir_names.clone(),
        },
    )) {
        return Some((batch, true));
    }

    // 2) Try direct IOCTL (works when `mymagni` is run elevated)
    if let Ok(batch) = read_usn_path_deltas_direct(
        drive,
        cursor.journal_id,
        cursor.next_usn,
        scope_root,
        ignore,
    ) {
        return Some((batch, false));
    }

    None
}

fn try_query_usn_bookmark(
    rt: &tokio::runtime::Runtime,
    volume_id: &VolumeId,
    drive: char,
) -> Option<UsnCursor> {
    if let Ok(UsnResponse::Journal(info)) =
        rt.block_on(send_usn_request(DEFAULT_USN_PIPE, &UsnRequest::QueryJournal { drive }))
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
    if let Ok(info) = query_usn_journal_direct(drive) {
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

fn run_index_path(
    rt: &tokio::runtime::Runtime,
    config: &MagniConfig,
    shared: &SharedStandalone,
    path: &Path,
    evt_tx: &Sender<BackendEvent>,
) -> anyhow::Result<(u64, u64, u64, Option<IndexingSummaryDetail>)> {
    let _ = evt_tx.send(BackendEvent::IndexingProgress {
        path: path.to_path_buf(),
        stage: IndexingStage::CheckingDiff,
        done: 0,
        total: 0,
    });

    if let Ok(resp) = rt.block_on(send_request(
        &config.pipe_name,
        &IpcRequest::IndexPath {
            path: path.to_path_buf(),
            watch: true,
            index_content: true,
        },
    )) {
        match resp {
            IpcResponse::Indexed(s) => {
                *shared.lock() = None;
                let files = s.added + s.updated + s.unchanged;
                let content = s
                    .content
                    .as_ref()
                    .map(|c| c.indexed + c.unchanged)
                    .unwrap_or(0);
                let elapsed = s.scan_elapsed_ms
                    + s.content.as_ref().map(|c| c.elapsed_ms).unwrap_or(0);
                let detail = Some(IndexingSummaryDetail::ScanDiff {
                    backend: Some(s.scan_backend),
                    added: s.added,
                    updated: s.updated,
                    removed: s.removed,
                });
                return Ok((files, content, elapsed, detail));
            }
            IpcResponse::Error { message } => anyhow::bail!(message),
            _ => {}
        }
    }

    let st = get_or_init_standalone(shared, config, evt_tx);
    let ignore = IgnoreRules::from_config(config);
    let vol = inspect_root(path);
    let root_path = vol.mount_point.as_deref().unwrap_or(path);
    let is_ntfs = matches!(vol.filesystem, FilesystemKind::Ntfs | FilesystemKind::Refs);

    // Fast path: True NTFS USN Journal delta replay (zero directory walk!).
    if is_ntfs && st.mgr.has_volume(&vol.id) {
        if let Some(drive) = drive_letter_of_path(root_path) {
            if let Ok(Some(saved_cursor)) = st.usn_cursors.load(&vol.id) {
                if let Some((batch, via_service)) =
                    try_read_usn_path_deltas(rt, config, &ignore, drive, &saved_cursor, root_path)
                {
                    if matches!(batch.status, UsnDeltaStatus::Ok) {
                        let start_apply = Instant::now();
                        let mut removed = 0u64;
                        let mut changed = 0u64;

                        for dir in &batch.deleted_dirs {
                            removed += st.mgr.remove_dir_prefix(&vol.id, dir) as u64;
                        }
                        for file in &batch.deleted_files {
                            st.mgr.remove_file(&vol.id, file);
                            removed += 1;
                        }
                        for rec in &batch.upserts {
                            st.mgr.upsert_file(&vol.id, rec.clone());
                            changed += 1;
                        }
                        for rel_dir in &batch.rescan_dirs {
                            let sub_abs = root_path.join(rel_dir.replace('/', "\\"));
                            if let Ok((sub_recs, _)) = scan_root(&sub_abs, &ignore) {
                                let prefix = rel_dir.trim_end_matches('/');
                                for mut sr in sub_recs {
                                    sr.rel_path = format!("{prefix}/{}", sr.rel_path);
                                    st.mgr.upsert_file(&vol.id, sr);
                                    changed += 1;
                                }
                            }
                        }

                        st.mgr.touch_volume_indexed_time(&vol.id);
                        if changed > 0 || removed > 0 {
                            let _ = st.mgr.persist_volume(&vol.id);
                            let _ = st.mgr.flush_all();
                        }

                        let new_cursor = UsnCursor {
                            next_usn: batch.next_usn,
                            ..saved_cursor
                        };
                        let _ = st.usn_cursors.save(&new_cursor);
                        st.ensure_watching_all_online();

                        let total_ms = batch.elapsed_ms + start_apply.elapsed().as_millis() as u64;
                        let alive = st.mgr.volume_file_count(&vol.id);
                        let content_docs = st.mgr.status().content_docs;
                        let detail = Some(IndexingSummaryDetail::UsnDiff {
                            via_service,
                            changed,
                            removed,
                            raw_events: batch.raw_events,
                        });
                        return Ok((alive, content_docs, total_ms, detail));
                    }
                }
            }
        }
    }

    // Bookmark current USN journal position BEFORE scanning on NTFS so next sync is an instant USN diff!
    let pre_scan_bookmark = if is_ntfs {
        drive_letter_of_path(root_path)
            .and_then(|drive| try_query_usn_bookmark(rt, &vol.id, drive))
    } else {
        None
    };

    let _ = evt_tx.send(BackendEvent::IndexingProgress {
        path: path.to_path_buf(),
        stage: IndexingStage::ScanningFiles,
        done: 0,
        total: 0,
    });

    let (records, scan_stats) = scan_root(path, &ignore)?;

    let delta = st
        .mgr
        .upsert_volume_scan(vol.clone(), records.clone(), true)?;
    let path_owned = path.to_path_buf();
    let cstats = st.mgr.index_volume_content_with_progress(
        &vol.id,
        root_path,
        &records,
        |done, total| {
            if total > 0 {
                let _ = evt_tx.send(BackendEvent::IndexingProgress {
                    path: path_owned.clone(),
                    stage: IndexingStage::IndexingContent,
                    done,
                    total,
                });
            }
        },
    )?;

    if let Some(cursor) = pre_scan_bookmark {
        let _ = st.usn_cursors.save(&cursor);
    }

    // K1 link graph: detect note collections and parse new/changed notes.
    if st.mgr.index_volume_links(&vol.id).is_ok() {
        let _ = st.mgr.save_dirty_links(Some(&vol.id));
    }

    st.ensure_watching_all_online();

    let detail = Some(IndexingSummaryDetail::ScanDiff {
        backend: None,
        added: delta.added,
        updated: delta.updated,
        removed: delta.removed,
    });
    Ok((
        delta.added + delta.updated + delta.unchanged,
        cstats.indexed + cstats.unchanged,
        scan_stats.elapsed_ms + cstats.elapsed_ms,
        detail,
    ))
}

fn run_remove_volume(
    rt: &tokio::runtime::Runtime,
    config: &MagniConfig,
    shared: &SharedStandalone,
    evt_tx: &Sender<BackendEvent>,
    volume_id: &VolumeId,
) -> anyhow::Result<()> {
    if let Ok(resp) = rt.block_on(send_request(
        &config.pipe_name,
        &IpcRequest::RemoveVolume {
            volume_id: volume_id.clone(),
        },
    )) {
        match resp {
            IpcResponse::Ack { .. } => {
                *shared.lock() = None;
                return Ok(());
            }
            IpcResponse::Error { message } => anyhow::bail!(message),
            _ => {}
        }
    }

    let st = get_or_init_standalone(shared, config, evt_tx);
    st.watchers.unwatch_volume(volume_id);
    st.mgr.remove_volume(volume_id)?;
    Ok(())
}

fn fetch_status(
    rt: &tokio::runtime::Runtime,
    config: &MagniConfig,
    shared: &SharedStandalone,
    evt_tx: &Sender<BackendEvent>,
) -> (bool, IndexStatus, Vec<VolumeInfo>, usize) {
    if let Ok(IpcResponse::Status {
        index,
        active_watchers,
    }) = rt.block_on(send_request(&config.pipe_name, &IpcRequest::Status))
    {
        let volumes = match rt.block_on(send_request(&config.pipe_name, &IpcRequest::ListVolumes)) {
            Ok(IpcResponse::Volumes(v)) => v,
            _ => Vec::new(),
        };
        return (true, index, volumes, active_watchers);
    }
    let st = get_or_init_standalone(shared, config, evt_tx);
    st.ensure_watching_all_online();
    (
        false,
        st.mgr.status(),
        st.mgr.list_volumes(),
        st.watchers.active_count(),
    )
}

fn load_file_preview(full_path: &str, online: bool) -> (Vec<String>, Option<PreviewNote>) {
    if !online {
        return (Vec::new(), Some(PreviewNote::OfflineDrive));
    }
    let path = Path::new(full_path);
    if path.is_dir() {
        let mut entries = Vec::new();
        if let Ok(rd) = std::fs::read_dir(path) {
            for e in rd.flatten().take(80) {
                let name = e.file_name().to_string_lossy().into_owned();
                let suffix = if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    "/"
                } else {
                    ""
                };
                entries.push(format!("{name}{suffix}"));
            }
        }
        entries.sort();
        return (entries, Some(PreviewNote::DirectoryListing(80)));
    }

    match read_text_file(path, 512 * 1024) {
        Some(text) => {
            let lines: Vec<String> = text
                .lines()
                .take(150)
                .map(|l| {
                    if l.len() > 300 {
                        let mut end = 300;
                        while end > 0 && !l.is_char_boundary(end) {
                            end -= 1;
                        }
                        format!("{}...", &l[..end])
                    } else {
                        l.to_string()
                    }
                })
                .collect();
            (lines, None)
        }
        None => (Vec::new(), Some(PreviewNote::UnsupportedRichOrBinary)),
    }
}

/// Whether Markdown hits open in MyMD (set from `UiPrefs::markdown_opener` at startup).
static PREFER_MYMD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_prefer_mymd(prefer: bool) {
    PREFER_MYMD.store(prefer, std::sync::atomic::Ordering::Relaxed);
}

/// Markdown files open in MyMD (the knowledge front-end) when it is installed.
pub fn is_markdown_path(full_path: &str) -> bool {
    let lower = full_path.to_ascii_lowercase();
    lower.ends_with(".md") || lower.ends_with(".markdown")
}

/// Locate the MyMD executable: `MYMD_EXE`, the MSI install folders, then `PATH`. Cached.
pub fn find_mymd() -> Option<PathBuf> {
    static FOUND: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    FOUND
        .get_or_init(|| {
            let exe = if cfg!(windows) { "mymd.exe" } else { "mymd" };
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Ok(p) = std::env::var("MYMD_EXE") {
                candidates.push(PathBuf::from(p));
            }
            for var in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
                if let Ok(base) = std::env::var(var) {
                    candidates.push(PathBuf::from(base).join("MyMD").join(exe));
                }
            }
            if let Ok(local) = std::env::var("LOCALAPPDATA") {
                candidates.push(PathBuf::from(local).join("Programs").join("MyMD").join(exe));
            }
            if let Some(paths) = std::env::var_os("PATH") {
                candidates.extend(std::env::split_paths(&paths).map(|d| d.join(exe)));
            }
            candidates.into_iter().find(|p| p.is_file())
        })
        .clone()
}

/// Line of the first content match in a hit (1-based), falling back to the best semantic passage.
pub fn first_match_line(hit: &magni_core::SearchHit) -> Option<u64> {
    hit.context_hunks
        .iter()
        .flat_map(|h| h.lines.iter())
        .find(|l| l.is_match)
        .map(|l| l.line_number)
        .or_else(|| hit.semantic.as_ref().map(|m| m.line_start as u64))
}

/// Open a search hit: Markdown goes to a new MyMD window at `line` (decision D3) when MyMD is
/// installed and preferred; everything else uses the OS default application.
pub fn open_hit_path(full_path: &str, line: Option<u64>) {
    if is_markdown_path(full_path) && PREFER_MYMD.load(std::sync::atomic::Ordering::Relaxed) {
        if let Some(exe) = find_mymd() {
            if open_in_mymd(&exe, full_path, line) {
                return;
            }
        }
    }
    open_path_default(full_path);
}

fn open_in_mymd(exe: &Path, full_path: &str, line: Option<u64>) -> bool {
    if !Path::new(full_path).exists() {
        return false;
    }
    let mut cmd = std::process::Command::new(exe);
    cmd.arg(full_path);
    if let Some(line) = line {
        cmd.arg("--line").arg(line.to_string());
    }
    cmd.spawn().is_ok()
}

/// Open a file using the OS default application.
pub fn open_path_default(full_path: &str) {
    let p = PathBuf::from(full_path);
    if !p.exists() {
        return;
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "start", "", full_path])
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(full_path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(full_path).spawn();
    }
}

/// Reveal and select a file inside Windows Explorer (or OS file manager).
pub fn reveal_in_file_manager(full_path: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer.exe")
            .arg(format!("/select,{full_path}"))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .args(["-R", full_path])
            .spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(parent) = Path::new(full_path).parent() {
            let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
        }
    }
}
