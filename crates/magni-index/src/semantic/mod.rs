//! K4: hybrid semantic search.
//!
//! Opt-in per folder ("semantic roots", `<data>/semantic/config.json`). Documents under a root
//! are split into cited passages ([`chunk`]), embedded by a local multilingual model
//! (`magni-embed`), and stored per volume ([`vectors`]). A background worker (driven by the
//! daemon through [`IndexManager::semantic_step`]) keeps them current; the embedding model is
//! loaded only while there is work or queries, and dropped when idle.
//!
//! Queries: `QueryMode::Hybrid` fuses lexical content hits with semantic hits by Reciprocal
//! Rank Fusion; [`IndexManager::related`] fuses semantic neighbours with link-graph neighbours.

pub mod chunk;
pub mod vectors;

use crate::content::ingest::read_text_file;
use crate::content::store::passes_filters;
use crate::manager::IndexManager;
use anyhow::{Context, Result, anyhow, bail};
use magni_core::{
    ChunkReadResult, ContextHunk, ContextLine, FileRecord, ModelState, Query, RelatedItem,
    RelatedReason, RelatedResponse, SearchHit, SemanticMatch, SemanticRoot, SemanticStatus,
    VolumeId, VolumeInfo,
};
use magni_embed::{E5_SMALL, EmbedKind, Embedder, OnnxEmbedder, ModelSpec};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use vectors::{PassageVector, VectorHit, VectorIndex, VolumeVectors, under_prefix};

/// Document types worth embedding: prose, not code or data.
pub const SEMANTIC_EXTENSIONS: &[&str] = &[
    "md", "markdown", "mdx", "txt", "text", "org", "rst", "adoc", "pdf", "docx", "xlsx", "pptx",
];

/// Reciprocal Rank Fusion constant (Cormack et al.); 60 is the standard, robust choice.
const RRF_K: f32 = 60.0;
/// Passages embedded per model call.
const EMBED_BATCH: usize = 8;

pub type EmbedderFactory = Arc<dyn Fn() -> Result<Arc<dyn Embedder>> + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticConfig {
    #[serde(default)]
    pub roots: Vec<PathBuf>,
    /// Pause background embedding while on battery (the daemon checks the power state).
    #[serde(default = "yes")]
    pub pause_on_battery: bool,
}

fn yes() -> bool {
    true
}

impl Default for SemanticConfig {
    fn default() -> Self {
        Self { roots: Vec::new(), pause_on_battery: true }
    }
}

/// A configured root resolved to its volume.
#[derive(Debug, Clone)]
struct MappedRoot {
    volume_id: VolumeId,
    /// Volume-relative, forward slashes, `""` = whole volume.
    prefix: String,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct SemanticStep {
    pub files: usize,
    pub passages: usize,
    pub remaining: usize,
    /// Work is waiting but the model is not available (missing / downloading / failed).
    pub blocked: bool,
}

struct EmbedderSlot {
    model_id: String,
    dim: usize,
    factory: EmbedderFactory,
    ready: Arc<dyn Fn() -> bool + Send + Sync>,
    loaded: Option<Arc<dyn Embedder>>,
    last_used: Instant,
}

struct SemState {
    config: SemanticConfig,
    roots: Vec<MappedRoot>,
    volumes: HashMap<VolumeId, VolumeVectors>,
    pending: BTreeSet<(VolumeId, String)>,
    /// Overrides the on-disk model state while downloading or after a failure.
    model_override: Option<ModelState>,
    paused_on_battery: bool,
    dirty_since: Option<Instant>,
}

pub(crate) struct Semantic {
    state: Mutex<SemState>,
    slot: Mutex<EmbedderSlot>,
    /// Fast path for file hooks: false while no folder has semantic search enabled.
    active: AtomicBool,
    downloading: AtomicBool,
}

pub fn models_root(data_dir: &Path) -> PathBuf {
    data_dir.join("models")
}

fn config_path(data_dir: &Path) -> PathBuf {
    vectors::semantic_dir(data_dir).join("config.json")
}

fn default_slot(data_dir: &Path, spec: &'static ModelSpec) -> EmbedderSlot {
    let root = models_root(data_dir);
    let root2 = root.clone();
    EmbedderSlot {
        model_id: spec.id.to_string(),
        dim: spec.dim,
        factory: Arc::new(move || {
            let rt = magni_embed::find_runtime(&root)
                .ok_or_else(|| anyhow!("ONNX Runtime is not installed (run `magni semantic setup`)"))?;
            let dir = magni_embed::model_dir(&root, spec);
            // One intra-op thread: inference runs on the caller's (low-priority) thread.
            Ok(Arc::new(OnnxEmbedder::load(&dir, &rt, spec, 1)?) as Arc<dyn Embedder>)
        }),
        ready: Arc::new(move || {
            magni_embed::model_present(&root2, spec) && magni_embed::find_runtime(&root2).is_some()
        }),
        loaded: None,
        last_used: Instant::now(),
    }
}

impl Semantic {
    pub(crate) fn new(data_dir: &Path) -> Self {
        let config: SemanticConfig = std::fs::read(config_path(data_dir))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let active = !config.roots.is_empty();
        Self {
            state: Mutex::new(SemState {
                config,
                roots: Vec::new(),
                volumes: HashMap::new(),
                pending: BTreeSet::new(),
                model_override: None,
                paused_on_battery: false,
                dirty_since: None,
            }),
            slot: Mutex::new(default_slot(data_dir, &E5_SMALL)),
            active: AtomicBool::new(active),
            downloading: AtomicBool::new(false),
        }
    }
}

pub fn is_semantic_path(rel: &str) -> bool {
    if rel.split('/').any(|c| c.starts_with('.') && c.len() > 1) {
        return false;
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.rfind('.')
        .map(|d| name[d + 1..].to_ascii_lowercase())
        .is_some_and(|e| SEMANTIC_EXTENSIONS.contains(&e.as_str()))
}

fn is_markdown(rel: &str) -> bool {
    let l = rel.to_ascii_lowercase();
    l.ends_with(".md") || l.ends_with(".markdown") || l.ends_with(".mdx")
}

fn stem(rel: &str) -> &str {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.rfind('.').map(|d| &name[..d]).filter(|s| !s.is_empty()).unwrap_or(name)
}

fn rrf(rank: usize) -> f32 {
    1.0 / (RRF_K + rank as f32 + 1.0)
}

fn same_path(a: &Path, b: &Path) -> bool {
    let n = |p: &Path| p.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_lowercase();
    n(a) == n(b)
}

impl SemState {
    fn covered(&self, vid: &VolumeId, rel: &str) -> bool {
        self.roots.iter().any(|r| &r.volume_id == vid && under_prefix(rel, &r.prefix))
    }

    fn mark_dirty(&mut self) {
        self.dirty_since.get_or_insert_with(Instant::now);
    }
}

impl IndexManager {
    fn sem(&self) -> &Semantic {
        &self.semantic
    }

    /// Use a different embedding model (tests, alternative models). Existing vectors from
    /// another model are ignored and files are re-embedded.
    pub fn set_embedder_factory(&self, model_id: &str, dim: usize, factory: EmbedderFactory) {
        {
            let mut slot = self.sem().slot.lock();
            slot.model_id = model_id.to_string();
            slot.dim = dim;
            slot.factory = factory;
            slot.ready = Arc::new(|| true);
            slot.loaded = None;
        }
        let mut st = self.sem().state.lock();
        st.volumes.clear();
        drop(st);
        self.semantic_refresh_roots();
    }

    fn model_spec(&self) -> (String, usize) {
        let slot = self.sem().slot.lock();
        (slot.model_id.clone(), slot.dim)
    }

    fn model_ready(&self) -> bool {
        let ready = self.sem().slot.lock().ready.clone();
        ready()
    }

    /// Load (or reuse) the embedder. Slow the first time (~0.3–1 s); never call with `state` held.
    fn embedder(&self) -> Result<Arc<dyn Embedder>> {
        let mut slot = self.sem().slot.lock();
        slot.last_used = Instant::now();
        if let Some(e) = &slot.loaded {
            return Ok(e.clone());
        }
        let e = (slot.factory)()?;
        slot.loaded = Some(e.clone());
        Ok(e)
    }

    /// Vectors for `vid`, loading them from disk on first use.
    fn vectors_mut<'a>(&self, st: &'a mut SemState, vid: &VolumeId) -> &'a mut VolumeVectors {
        if !st.volumes.contains_key(vid) {
            let (model_id, dim) = self.model_spec();
            let v = match VolumeVectors::load(self.data_dir(), vid, &model_id, dim) {
                Ok(Some(v)) => v,
                Ok(None) => VolumeVectors::new(vid.clone(), &model_id, dim),
                Err(err) => {
                    tracing::warn!(volume = %vid, error = %err, "discarding unreadable semantic store");
                    VolumeVectors::new(vid.clone(), &model_id, dim)
                }
            };
            st.volumes.insert(vid.clone(), v);
        }
        st.volumes.get_mut(vid).unwrap()
    }

    fn save_semantic_config(&self, config: &SemanticConfig) -> Result<()> {
        let path = config_path(self.data_dir());
        std::fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(config)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Re-map configured roots onto volumes (after loading, mounting, or scanning).
    pub fn semantic_refresh_roots(&self) {
        let roots = self.sem().state.lock().config.roots.clone();
        self.sem().active.store(!roots.is_empty(), Ordering::Relaxed);
        let mapped: Vec<MappedRoot> = roots
            .iter()
            .filter_map(|p| {
                self.locate(p)
                    .map(|(info, rel)| MappedRoot { volume_id: info.id, prefix: rel })
            })
            .collect();
        self.sem().state.lock().roots = mapped;
    }

    /// Queue new or changed documents under semantic roots of `vid`; forget vanished ones.
    pub fn semantic_reconcile(&self, vid: &VolumeId) {
        if !self.sem().active.load(Ordering::Relaxed) {
            return;
        }
        if !self.sem().state.lock().roots.iter().any(|r| &r.volume_id == vid) {
            return;
        }
        let records = {
            let guard = self.partitions.read();
            match guard.get(vid) {
                Some(p) => p.export_records(),
                None => return,
            }
        };
        let mut st = self.sem().state.lock();
        let mut live: HashMap<String, (u64, i64, String)> = HashMap::new();
        for r in records {
            if !r.is_dir && is_semantic_path(&r.rel_path) && st.covered(vid, &r.rel_path) {
                live.insert(r.rel_path.to_lowercase(), (r.size, r.mtime_ms, r.rel_path));
            }
        }
        let vecs = self.vectors_mut(&mut st, vid);
        let stale: Vec<String> = vecs
            .files()
            .filter(|f| !live.contains_key(&f.rel_path.to_lowercase()))
            .map(|f| f.rel_path.clone())
            .collect();
        let mut todo = Vec::new();
        for (size, mtime, rel) in live.into_values() {
            match vecs.file(&rel) {
                Some(f) if f.size == size && f.mtime_ms == mtime => {}
                _ => todo.push(rel),
            }
        }
        for s in &stale {
            vecs.remove_file(s);
        }
        if !stale.is_empty() {
            st.mark_dirty();
        }
        let roots = st.roots.clone();
        st.pending.retain(|(v, rel)| v != vid || st_covered_static(&roots, v, rel));
        for rel in todo {
            st.pending.insert((vid.clone(), rel));
        }
    }

    /// Reconcile every volume that has a semantic root (startup catch-up).
    pub fn semantic_reconcile_all(&self) {
        self.semantic_refresh_roots();
        let vids: BTreeSet<VolumeId> =
            self.sem().state.lock().roots.iter().map(|r| r.volume_id.clone()).collect();
        for v in vids {
            self.semantic_reconcile(&v);
        }
    }

    pub(crate) fn semantic_upsert(&self, vid: &VolumeId, record: &FileRecord) {
        if !self.sem().active.load(Ordering::Relaxed) || record.is_dir || !is_semantic_path(&record.rel_path) {
            return;
        }
        let mut st = self.sem().state.lock();
        if !st.covered(vid, &record.rel_path) {
            return;
        }
        let unchanged = self
            .vectors_mut(&mut st, vid)
            .file(&record.rel_path)
            .is_some_and(|f| f.size == record.size && f.mtime_ms == record.mtime_ms);
        if !unchanged {
            st.pending.insert((vid.clone(), record.rel_path.clone()));
        }
    }

    pub(crate) fn semantic_remove(&self, vid: &VolumeId, rel: &str, is_prefix: bool) {
        if !self.sem().active.load(Ordering::Relaxed) {
            return;
        }
        let mut st = self.sem().state.lock();
        let Some(vecs) = st.volumes.get_mut(vid) else {
            return;
        };
        let changed = if is_prefix { vecs.remove_prefix(rel) > 0 } else { vecs.remove_file(rel) };
        if changed {
            st.mark_dirty();
        }
        st.pending
            .retain(|(v, p)| v != vid || !(if is_prefix { under_prefix(p, rel) } else { p.eq_ignore_ascii_case(rel) }));
    }

    pub(crate) fn semantic_forget_volume(&self, vid: &VolumeId) {
        let mut st = self.sem().state.lock();
        st.volumes.remove(vid);
        st.pending.retain(|(v, _)| v != vid);
        vectors::delete_files(self.data_dir(), vid);
    }

    /// Turn semantic search on or off for a folder (or drive). Enabling queues its documents;
    /// the model is fetched separately ([`Self::semantic_setup`]).
    pub fn set_semantic_root(&self, path: &Path, enabled: bool) -> Result<SemanticStatus> {
        let mut config = self.sem().state.lock().config.clone();
        if enabled {
            if self.locate(path).is_none() {
                bail!(
                    "{} is not inside an indexed folder or drive; index it first",
                    path.display()
                );
            }
            if !config.roots.iter().any(|r| same_path(r, path)) {
                config.roots.push(path.to_path_buf());
            }
        } else {
            let before = config.roots.len();
            config.roots.retain(|r| !same_path(r, path));
            if config.roots.len() == before {
                bail!("semantic search is not enabled for {}", path.display());
            }
        }
        self.save_semantic_config(&config)?;
        self.sem().state.lock().config = config;
        self.semantic_refresh_roots();

        if let Some((info, rel)) = self.locate(path) {
            if enabled {
                self.semantic_reconcile(&info.id);
            } else {
                let mut st = self.sem().state.lock();
                let roots = st.roots.clone();
                let vid = info.id.clone();
                let vecs = self.vectors_mut(&mut st, &vid);
                let victims: Vec<String> = vecs
                    .files()
                    .filter(|f| under_prefix(&f.rel_path, &rel) && !st_covered_static(&roots, &vid, &f.rel_path))
                    .map(|f| f.rel_path.clone())
                    .collect();
                for v in &victims {
                    vecs.remove_file(v);
                }
                st.pending.retain(|(v, p)| st_covered_static(&roots, v, p));
                st.mark_dirty();
                drop(st);
                self.save_semantic(true)?;
            }
        }
        Ok(self.semantic_status())
    }

    /// Download (verified) the model and ONNX Runtime if missing. Blocking; reports progress
    /// through [`Self::semantic_status`]. No-op when already present or a download is running.
    pub fn semantic_setup(&self, mut progress: impl FnMut(u64, u64)) -> Result<()> {
        if self.model_ready() {
            return Ok(());
        }
        if self.sem().downloading.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let root = models_root(self.data_dir());
        let total = magni_embed::pending_download_bytes(&root, &E5_SMALL);
        let set = |m: Option<ModelState>| self.sem().state.lock().model_override = m;
        set(Some(ModelState::Downloading { done: 0, total }));
        let mut done_rt = 0u64;
        let result = (|| -> Result<()> {
            magni_embed::ensure_runtime(&root, |d, _| {
                done_rt = d;
                set(Some(ModelState::Downloading { done: d, total }));
                progress(d, total);
            })?;
            let base = done_rt;
            magni_embed::ensure_model(&root, &E5_SMALL, |d, _| {
                set(Some(ModelState::Downloading { done: base + d, total }));
                progress(base + d, total);
            })?;
            Ok(())
        })();
        self.sem().downloading.store(false, Ordering::SeqCst);
        match &result {
            Ok(()) => set(None),
            Err(e) => set(Some(ModelState::Failed { message: format!("{e:#}") })),
        }
        result
    }

    /// Model and ONNX Runtime are on disk.
    pub fn semantic_model_ready(&self) -> bool {
        self.model_ready()
    }

    /// True if any folder has semantic search enabled.
    pub fn semantic_active(&self) -> bool {
        self.sem().active.load(Ordering::Relaxed)
    }

    pub fn semantic_pending(&self) -> usize {
        self.sem().state.lock().pending.len()
    }

    pub fn semantic_pause_on_battery(&self) -> bool {
        self.sem().state.lock().config.pause_on_battery
    }

    pub fn set_semantic_paused(&self, paused: bool) {
        self.sem().state.lock().paused_on_battery = paused;
    }

    /// Embed up to `max_files` queued documents. Call repeatedly from a background thread.
    pub fn semantic_step(&self, max_files: usize) -> Result<SemanticStep> {
        let pending = self.semantic_pending();
        if pending == 0 {
            return Ok(SemanticStep::default());
        }
        if !self.model_ready() {
            return Ok(SemanticStep { remaining: pending, blocked: true, ..Default::default() });
        }
        let embedder = match self.embedder() {
            Ok(e) => e,
            Err(err) => {
                self.sem().state.lock().model_override =
                    Some(ModelState::Failed { message: format!("{err:#}") });
                return Err(err);
            }
        };
        let batch: Vec<(VolumeId, String)> = {
            let mut st = self.sem().state.lock();
            let take: Vec<_> = st.pending.iter().take(max_files).cloned().collect();
            for t in &take {
                st.pending.remove(t);
            }
            take
        };
        let mut out = SemanticStep::default();
        for (vid, rel) in batch {
            let Some((info, rec)) = self.current_record(&vid, &rel) else {
                self.semantic_remove(&vid, &rel, false);
                continue;
            };
            let chunks = match self.document_text(&info, &rec) {
                Some(text) => chunk::chunk_text(&text, stem(&rec.rel_path), is_markdown(&rec.rel_path)),
                None => Vec::new(),
            };
            let mut vecs: Vec<Vec<f32>> = Vec::with_capacity(chunks.len());
            for group in chunks.chunks(EMBED_BATCH) {
                let texts: Vec<&str> = group.iter().map(|c| c.text.as_str()).collect();
                match embedder.embed(&texts, EmbedKind::Passage) {
                    Ok(v) => vecs.extend(v),
                    Err(err) => {
                        // Put the file back; a broken model must not mark documents as done.
                        self.sem().state.lock().pending.insert((vid.clone(), rel.clone()));
                        return Err(err.context(format!("embedding {}", rec.rel_path)));
                    }
                }
            }
            self.sem().slot.lock().last_used = Instant::now();
            let passages: Vec<PassageVector> = chunks
                .iter()
                .zip(&vecs)
                .map(|(c, v)| PassageVector {
                    line_start: c.line_start,
                    line_end: c.line_end,
                    anchor: c.anchor.clone(),
                    vector: v,
                })
                .collect();
            let mut st = self.sem().state.lock();
            // The file may have changed while we were embedding: requeue instead of storing.
            match self.current_record(&vid, &rel) {
                Some((_, now)) if now.size == rec.size && now.mtime_ms == rec.mtime_ms => {
                    if st.covered(&vid, &rec.rel_path) {
                        self.vectors_mut(&mut st, &vid)
                            .upsert_file(&rec.rel_path, rec.size, rec.mtime_ms, &passages);
                        st.mark_dirty();
                        out.files += 1;
                        out.passages += passages.len();
                    }
                }
                Some(_) => {
                    st.pending.insert((vid.clone(), rel.clone()));
                }
                None => {}
            }
        }
        out.remaining = self.semantic_pending();
        Ok(out)
    }

    /// Periodic housekeeping: persist vectors once the queue is idle (or every 5 minutes during
    /// long runs) and unload the model after `unload_after` without use.
    pub fn semantic_maintenance(&self, unload_after: Duration) {
        let save_now = {
            let st = self.sem().state.lock();
            st.dirty_since.is_some_and(|t| {
                (st.pending.is_empty() && t.elapsed() > Duration::from_secs(3))
                    || t.elapsed() > Duration::from_secs(300)
            })
        };
        if save_now {
            if let Err(err) = self.save_semantic(false) {
                tracing::warn!(error = %err, "failed saving semantic vectors");
            }
        }
        let mut slot = self.sem().slot.lock();
        if slot.loaded.is_some() && slot.last_used.elapsed() > unload_after {
            slot.loaded = None;
            tracing::info!("semantic model unloaded after idle");
        }
    }

    /// Persist dirty vector stores (`force` also when not idle).
    pub fn save_semantic(&self, _force: bool) -> Result<()> {
        let mut st = self.sem().state.lock();
        let dir = self.data_dir().to_path_buf();
        for v in st.volumes.values_mut() {
            if v.is_dirty() {
                v.save(&dir)?;
            }
        }
        st.dirty_since = None;
        Ok(())
    }

    fn current_record(&self, vid: &VolumeId, rel: &str) -> Option<(VolumeInfo, FileRecord)> {
        let guard = self.partitions.read();
        let part = guard.get(vid)?;
        let rec = part.lookup(rel)?;
        Some((part.info.clone(), rec))
    }

    /// Full text of a document: extracted-text cache for rich documents (works offline), else
    /// the file itself.
    pub(crate) fn document_text(&self, info: &VolumeInfo, rec: &FileRecord) -> Option<String> {
        if magni_extract::is_rich_doc_path(Path::new(&rec.rel_path)) {
            if let Some(t) = self
                .content_indices
                .read()
                .get(&info.id)
                .and_then(|c| c.cached_text(&rec.rel_path))
            {
                return Some(t);
            }
            if !info.online {
                return None;
            }
            let full = PathBuf::from(info.resolve_path(&rec.rel_path));
            return magni_extract::extract_rich_document(&full, &magni_extract::ExtractOptions::default());
        }
        if !info.online {
            return None;
        }
        read_text_file(Path::new(&info.resolve_path(&rec.rel_path)), self.max_content_file_bytes())
    }

    /// Lines `start..=end` (1-based) of a document, trimmed to a short excerpt.
    fn excerpt(&self, vid: &VolumeId, rel: &str, start: u32, end: u32, max_lines: usize) -> Vec<(u32, String)> {
        let Some((info, rec)) = self.current_record(vid, rel) else {
            return Vec::new();
        };
        let Some(text) = self.document_text(&info, &rec) else {
            return Vec::new();
        };
        text.lines()
            .enumerate()
            .skip(start.saturating_sub(1) as usize)
            .take((end.saturating_sub(start) as usize + 1).min(max_lines))
            .filter(|(_, l)| !l.trim().is_empty())
            .map(|(i, l)| {
                let l = l.trim_end();
                let cut = l.char_indices().nth(240).map(|(b, _)| &l[..b]).unwrap_or(l);
                ((i + 1) as u32, cut.to_string())
            })
            .collect()
    }

    /// Stored document-level L2-normalized semantic vector (if K4 indexed this file).
    pub(crate) fn semantic_file_vector(&self, vid: &VolumeId, rel: &str) -> Option<Vec<f32>> {
        if !self.sem().active.load(Ordering::Relaxed) {
            return None;
        }
        let mut st = self.sem().state.lock();
        if !st.roots.iter().any(|r| &r.volume_id == vid) {
            return None;
        }
        self.vectors_mut(&mut st, vid).file_vector(rel)
    }

    fn has_vectors(&self) -> bool {
        let st = self.sem().state.lock();
        !st.roots.is_empty()
    }

    /// Top passages (best per file) across all volumes, most similar first.
    fn vector_search(
        &self,
        vector: &[f32],
        k: usize,
        query: Option<&Query>,
        exclude: Option<(&VolumeId, &str)>,
    ) -> Vec<(VolumeInfo, VectorHit)> {
        let infos: HashMap<VolumeId, VolumeInfo> = self
            .partitions
            .read()
            .iter()
            .map(|(k, p)| (k.clone(), p.info.clone()))
            .collect();
        let mut st = self.sem().state.lock();
        let vids: BTreeSet<VolumeId> = st.roots.iter().map(|r| r.volume_id.clone()).collect();
        let mut all = Vec::new();
        for vid in vids {
            let Some(info) = infos.get(&vid) else { continue };
            if let Some(q) = query {
                if !crate::manager::volume_matches_query(info, q) {
                    continue;
                }
            }
            let root_scope = query
                .map(|q| crate::manager::volume_root_scope(info, q))
                .unwrap_or(crate::manager::VolumeRootScope::All);
            if root_scope == crate::manager::VolumeRootScope::None {
                continue;
            }
            let vecs = self.vectors_mut(&mut st, &vid);
            let keep = |f: &vectors::FileEntry| {
                if exclude.is_some_and(|(ev, er)| ev == &vid && er.eq_ignore_ascii_case(&f.rel_path)) {
                    return false;
                }
                if !root_scope.allows_rel(&f.rel_path) {
                    return false;
                }
                query.is_none_or(|q| passes_filters(&f.rel_path, f.size, f.mtime_ms, q))
            };
            for h in vecs.search_files(vector, k, &keep) {
                all.push((info.clone(), h));
            }
        }
        all.sort_by(|a, b| b.1.similarity.total_cmp(&a.1.similarity));
        all.truncate(k);
        all
    }

    /// Semantic-only search for `text` (as a question/query).
    pub fn semantic_search(&self, text: &str, k: usize, query: Option<&Query>) -> Result<Vec<(VolumeInfo, VectorHit)>> {
        if !self.has_vectors() {
            return Ok(Vec::new());
        }
        if !self.model_ready() {
            bail!("the semantic model is not installed yet (run `magni semantic setup`)");
        }
        let e = self.embedder()?;
        let v = e
            .embed(&[text], EmbedKind::Query)?
            .pop()
            .context("embedder returned no vector")?;
        Ok(self.vector_search(&v, k, query, None))
    }

    /// `QueryMode::Hybrid`: lexical content hits ∪ semantic hits, fused by Reciprocal Rank
    /// Fusion. Falls back to plain content search when semantic search is unavailable.
    pub(crate) fn search_hybrid(&self, query: &Query) -> magni_core::SearchResponse {
        let text = query.terms.join(" ");
        // Fast path: when semantic search is disabled or query has no free text, run plain content
        // search directly without inflating `query.limit` to the fusion pool size!
        if text.trim().is_empty() || !self.semantic_active() {
            return self.search_content(query);
        }
        let start = Instant::now();
        let pool = query.limit.saturating_mul(2).max(50);
        let mut lexical_q = query.clone();
        lexical_q.limit = pool;
        let mut lexical = self.search_content(&lexical_q);
        let semantic = match self.semantic_search(&text, pool, Some(query)) {
            Ok(s) => s,
            Err(err) => {
                tracing::debug!(error = %err, "hybrid search without semantic results");
                Vec::new()
            }
        };
        if semantic.is_empty() {
            lexical.hits.truncate(query.limit);
            return lexical;
        }

        let mut fused: Vec<SearchHit> = Vec::with_capacity(lexical.hits.len() + semantic.len());
        let mut index: HashMap<String, usize> = HashMap::new();
        for (rank, mut h) in std::mem::take(&mut lexical.hits).into_iter().enumerate() {
            h.score = rrf(rank);
            index.insert(h.full_path.to_lowercase(), fused.len());
            fused.push(h);
        }
        for (rank, (info, v)) in semantic.into_iter().enumerate() {
            let full_path = info.resolve_path(&v.rel_path);
            let m = SemanticMatch {
                similarity: v.similarity,
                line_start: v.line_start,
                line_end: v.line_end,
                anchor: v.anchor.clone(),
            };
            if let Some(&i) = index.get(&full_path.to_lowercase()) {
                fused[i].score += rrf(rank);
                fused[i].semantic = Some(m);
                continue;
            }
            index.insert(full_path.to_lowercase(), fused.len());
            fused.push(SearchHit {
                volume_id: info.id.clone(),
                volume_label: info.display_name(),
                online: info.online,
                full_path,
                rel_path: v.rel_path.clone(),
                file_name: v.rel_path.rsplit('/').next().unwrap_or(&v.rel_path).to_string(),
                size: v.size,
                mtime_ms: v.mtime_ms,
                is_dir: false,
                score: rrf(rank),
                name_highlights: Vec::new(),
                match_count: 0,
                context_hunks: Vec::new(),
                semantic: Some(m),
            });
        }
        crate::manager::sort_hits(&mut fused, query.sort_order, false);
        fused.truncate(query.limit);
        // Excerpts only for semantic-only hits that made the cut (lexical ones have hunks).
        for h in fused.iter_mut().filter(|h| h.context_hunks.is_empty()) {
            if let Some(m) = &h.semantic {
                let lines = self.excerpt(&h.volume_id, &h.rel_path, m.line_start, m.line_end, 4);
                if !lines.is_empty() {
                    h.context_hunks.push(ContextHunk {
                        lines: lines
                            .into_iter()
                            .map(|(n, text)| ContextLine {
                                line_number: n as u64,
                                text,
                                is_match: false,
                                match_ranges: Vec::new(),
                            })
                            .collect(),
                    });
                }
            }
        }
        magni_core::SearchResponse {
            query: query.raw.clone(),
            total_candidates: lexical.total_candidates + fused.len(),
            hits: fused,
            elapsed_us: start.elapsed().as_micros() as u64,
            offline_volumes_searched: lexical.offline_volumes_searched,
        }
    }

    /// Files related to `path` (or to free `text`): semantic neighbours ∪ link neighbours,
    /// fused by Reciprocal Rank Fusion.
    pub fn related(&self, path: Option<&Path>, text: Option<&str>, limit: usize) -> Result<RelatedResponse> {
        let limit = limit.clamp(1, 100);
        let located = match path {
            Some(p) => Some(self.locate(p).ok_or_else(|| {
                anyhow!("{} is not inside an indexed folder or drive", p.display())
            })?),
            None => None,
        };
        if located.is_none() && text.is_none_or(|t| t.trim().is_empty()) {
            bail!("give a path or some text");
        }

        // Semantic neighbours.
        let mut semantic_available = false;
        let mut sem_hits: Vec<(VolumeInfo, VectorHit)> = Vec::new();
        if self.has_vectors() && self.model_ready() {
            let vector = match (&located, text) {
                (Some((info, rel)), _) => {
                    let stored = {
                        let mut st = self.sem().state.lock();
                        self.vectors_mut(&mut st, &info.id).file_vector(rel)
                    };
                    match stored {
                        Some(v) => Some(v),
                        None => self.embed_document_now(info, rel)?,
                    }
                }
                (None, Some(t)) => self.embedder()?.embed(&[t], EmbedKind::Passage)?.pop(),
                (None, None) => None,
            };
            if let Some(v) = vector {
                semantic_available = true;
                let exclude = located.as_ref().map(|(i, r)| (&i.id, r.as_str()));
                sem_hits = self.vector_search(&v, limit * 2, None, exclude);
            }
        }

        // Link neighbours (only for notes inside a collection).
        let mut link_items: Vec<(String, String, RelatedReason, u32, String)> = Vec::new();
        if let Some(p) = path {
            if let Ok(out) = self.outlinks(p) {
                for l in out.links {
                    if let magni_core::LinkTarget::Resolved { full_path, rel_path } = l.target {
                        link_items.push((full_path, rel_path, RelatedReason::LinksTo, l.link.line, l.link.context));
                    }
                }
            }
            if let Ok(back) = self.backlinks(p) {
                for b in back.backlinks {
                    link_items.push((
                        b.source_full_path,
                        b.source_rel_path,
                        RelatedReason::LinkedFrom,
                        b.link.line,
                        b.link.context,
                    ));
                }
            }
        }

        let self_key = path.map(|p| p.to_string_lossy().replace('\\', "/").to_lowercase());
        let mut items: Vec<RelatedItem> = Vec::new();
        let mut by_path: HashMap<String, usize> = HashMap::new();
        for (rank, (info, h)) in sem_hits.iter().enumerate() {
            let full_path = info.resolve_path(&h.rel_path);
            let snippet = self
                .excerpt(&info.id, &h.rel_path, h.line_start, h.line_end, 3)
                .into_iter()
                .map(|(_, l)| l)
                .collect::<Vec<_>>()
                .join(" ");
            by_path.insert(full_path.replace('\\', "/").to_lowercase(), items.len());
            items.push(RelatedItem {
                full_path,
                rel_path: h.rel_path.clone(),
                score: rrf(rank),
                similarity: Some(h.similarity),
                reasons: vec![RelatedReason::Similar],
                line: Some(h.line_start),
                anchor: h.anchor.clone(),
                snippet: (!snippet.is_empty()).then(|| truncate_chars(&snippet, 240)),
            });
        }
        let mut link_rank = 0usize;
        for (full_path, rel_path, reason, line, context) in link_items {
            let k = full_path.replace('\\', "/").to_lowercase();
            if self_key.as_deref() == Some(k.as_str()) {
                continue;
            }
            match by_path.get(&k) {
                Some(&i) => {
                    let it = &mut items[i];
                    if !it.reasons.contains(&reason) {
                        if it.reasons.len() == 1 && it.reasons[0] == RelatedReason::Similar {
                            it.score += rrf(link_rank);
                            link_rank += 1;
                        }
                        it.reasons.push(reason);
                    }
                }
                None => {
                    by_path.insert(k, items.len());
                    items.push(RelatedItem {
                        full_path,
                        rel_path,
                        score: rrf(link_rank),
                        similarity: None,
                        reasons: vec![reason],
                        line: (reason == RelatedReason::LinkedFrom).then_some(line),
                        anchor: None,
                        snippet: (reason == RelatedReason::LinkedFrom && !context.is_empty())
                            .then_some(context),
                    });
                    link_rank += 1;
                }
            }
        }
        items.sort_by(|a, b| b.score.total_cmp(&a.score));
        items.truncate(limit);
        Ok(RelatedResponse { items, semantic_available })
    }

    /// Topic vector of a document outside the semantic roots (embedded on demand, first 16
    /// passages), so Related also works for notes that are not indexed semantically.
    fn embed_document_now(&self, info: &VolumeInfo, rel: &str) -> Result<Option<Vec<f32>>> {
        let Some((info, rec)) = self.current_record(&info.id, rel) else {
            return Ok(None);
        };
        let Some(text) = self.document_text(&info, &rec) else {
            return Ok(None);
        };
        let chunks = chunk::chunk_text(&text, stem(rel), is_markdown(rel));
        let texts: Vec<&str> = chunks.iter().take(16).map(|c| c.text.as_str()).collect();
        if texts.is_empty() {
            return Ok(None);
        }
        let vecs = self.embedder()?.embed(&texts, EmbedKind::Passage)?;
        let dim = vecs[0].len();
        let mut acc = vec![0f32; dim];
        for v in &vecs {
            for (a, x) in acc.iter_mut().zip(v) {
                *a += x;
            }
        }
        magni_embed::l2_normalize(&mut acc);
        Ok(Some(acc))
    }

    pub fn semantic_status(&self) -> SemanticStatus {
        let (model_id, _) = self.model_spec();
        let loaded = self.sem().slot.lock().loaded.is_some();
        let ready = self.model_ready();
        let mut st = self.sem().state.lock();
        let model = match &st.model_override {
            Some(m) => m.clone(),
            None if loaded => ModelState::Loaded,
            None if ready => ModelState::Ready,
            None => ModelState::Missing,
        };
        let config_roots = st.config.roots.clone();
        let mut roots = Vec::new();
        let mut total_chunks = 0u64;
        let mut vector_bytes = 0u64;
        let vids: BTreeSet<VolumeId> = st.roots.iter().map(|r| r.volume_id.clone()).collect();
        for vid in &vids {
            let v = self.vectors_mut(&mut st, vid);
            total_chunks += v.live_rows() as u64;
            vector_bytes += v.disk_bytes();
        }
        for p in config_roots {
            let mut r = SemanticRoot { path: p.to_string_lossy().into_owned(), files: 0, chunks: 0, pending: 0 };
            if let Some((info, prefix)) = self.locate(&p) {
                let v = self.vectors_mut(&mut st, &info.id);
                for f in v.files().filter(|f| under_prefix(&f.rel_path, &prefix)) {
                    r.files += 1;
                    r.chunks += f.rows.len() as u64;
                }
                r.pending = st
                    .pending
                    .iter()
                    .filter(|(v, rel)| v == &info.id && under_prefix(rel, &prefix))
                    .count() as u64;
            }
            roots.push(r);
        }
        SemanticStatus {
            model_id,
            model,
            roots,
            total_chunks,
            vector_bytes,
            paused_on_battery: st.paused_on_battery,
        }
    }

    /// K5: read a cited slice of lines from an indexed document (uses the extracted-text cache for
    /// PDF/Office documents so line numbers match search hits and work offline).
    pub fn read_chunk(
        &self,
        path: &Path,
        start_line: Option<u32>,
        max_lines: usize,
        anchor: Option<&str>,
    ) -> Result<ChunkReadResult> {
        let (info, rel) = self
            .locate(path)
            .ok_or_else(|| anyhow!("{} is not inside an indexed folder or drive", path.display()))?;
        let (info, rec) = self
            .current_record(&info.id, &rel)
            .ok_or_else(|| anyhow!("{} is not in the index", path.display()))?;
        if rec.is_dir {
            bail!("{} is a directory, not a file", path.display());
        }
        let text = self
            .document_text(&info, &rec)
            .ok_or_else(|| anyhow!("cannot read text from {} (binary, oversized, or offline without cached text)", path.display()))?;
        let lines: Vec<&str> = text.lines().collect();
        let total_lines = lines.len() as u32;
        let full_path = info.resolve_path(&rec.rel_path);
        if total_lines == 0 {
            return Ok(ChunkReadResult {
                full_path,
                rel_path: rec.rel_path,
                line_start: 0,
                line_end: 0,
                total_lines: 0,
                anchor: None,
                has_more: false,
                text: String::new(),
            });
        }

        // Track rich-document anchors (`[Page N]`, `[Sheet: X]`, `[Slide N]`) and Markdown headings.
        let md = is_markdown(&rec.rel_path);
        let mut active_anchor: Option<String> = None;
        let mut line_anchors: Vec<Option<String>> = Vec::with_capacity(lines.len());
        let mut anchor_positions: Vec<(u32, String)> = Vec::new();
        let mut fence: Option<&'static str> = None;
        for (idx, line) in lines.iter().enumerate() {
            let line_no = (idx + 1) as u32;
            if let Some(a) = chunk::anchor_label(line) {
                let s = a.to_string();
                anchor_positions.push((line_no, s.clone()));
                active_anchor = Some(s);
            } else if md {
                if let Some(m) = chunk::fence_marker(line) {
                    if fence == Some(m) {
                        fence = None;
                    } else if fence.is_none() {
                        fence = Some(m);
                    }
                } else if fence.is_none() {
                    if let Some((_, h)) = chunk::heading(line) {
                        if !h.is_empty() {
                            let s = h.to_string();
                            anchor_positions.push((line_no, s.clone()));
                            active_anchor = Some(s);
                        }
                    }
                }
            }
            line_anchors.push(active_anchor.clone());
        }

        let start = if let Some(want) = anchor.map(str::trim).filter(|a| !a.is_empty()) {
            let want_clean = want.trim_start_matches('[').trim_end_matches(']').to_lowercase();
            let found = anchor_positions
                .iter()
                .find(|(_, a)| a.to_lowercase() == want_clean)
                .or_else(|| {
                    anchor_positions
                        .iter()
                        .find(|(_, a)| a.to_lowercase().contains(&want_clean))
                })
                .map(|(ln, _)| *ln);
            match found {
                Some(ln) => ln,
                None => {
                    let sample: Vec<&str> =
                        anchor_positions.iter().take(10).map(|(_, a)| a.as_str()).collect();
                    if sample.is_empty() {
                        bail!("anchor {want:?} not found (document has no headings or page/sheet anchors)");
                    } else {
                        bail!(
                            "anchor {want:?} not found; available anchors include: {}",
                            sample.join(", ")
                        );
                    }
                }
            }
        } else {
            start_line.unwrap_or(1).max(1)
        };

        if start > total_lines {
            bail!("line {start} is past end of document ({total_lines} lines)");
        }
        let max_lines = if max_lines == 0 { 80 } else { max_lines.min(400) };
        let start_idx = (start - 1) as usize;
        let end_idx = (start_idx + max_lines).min(lines.len());
        let line_end = end_idx as u32;
        let anchor_at_start = line_anchors[start_idx].clone();
        Ok(ChunkReadResult {
            full_path,
            rel_path: rec.rel_path,
            line_start: start,
            line_end,
            total_lines,
            anchor: anchor_at_start,
            has_more: end_idx < lines.len(),
            text: lines[start_idx..end_idx].join("\n"),
        })
    }
}

fn st_covered_static(roots: &[MappedRoot], vid: &VolumeId, rel: &str) -> bool {
    roots.iter().any(|r| &r.volume_id == vid && under_prefix(rel, &r.prefix))
}

fn truncate_chars(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((b, _)) => format!("{}…", &s[..b]),
        None => s.to_string(),
    }
}
