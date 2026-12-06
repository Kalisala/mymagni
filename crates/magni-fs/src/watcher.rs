use anyhow::Result;
use magni_core::{FileRecord, IgnoreRules, VolumeId};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::UNIX_EPOCH;
use tracing::{debug, warn};

#[derive(Debug, Clone)]
pub enum FsChangeKind {
    Upsert(FileRecord),
    Remove { rel_path: String },
}

#[derive(Debug, Clone)]
pub struct FsChange {
    pub volume_id: VolumeId,
    pub kind: FsChangeKind,
}

struct ActiveWatch {
    _watcher: RecommendedWatcher,
    mount_point: PathBuf,
}

/// Manages per-volume live filesystem watchers (ReadDirectoryChangesW on Windows,
/// working across both NTFS and exFAT) with instant handle teardown for Safe Eject.
pub struct VolumeWatchManager {
    watches: Mutex<HashMap<VolumeId, ActiveWatch>>,
    tx: Sender<FsChange>,
    ignore: IgnoreRules,
}

impl VolumeWatchManager {
    pub fn new(tx: Sender<FsChange>, ignore: IgnoreRules) -> Self {
        Self {
            watches: Mutex::new(HashMap::new()),
            tx,
            ignore,
        }
    }

    pub fn watch_volume(&self, volume_id: VolumeId, root: PathBuf) -> Result<()> {
        let mut guard = self.watches.lock();
        if let Some(existing) = guard.get(&volume_id) {
            if existing.mount_point == root {
                return Ok(());
            }
        }
        // Drop any old watcher handle first.
        guard.remove(&volume_id);

        let root_clone = root.clone();
        let vid_clone = volume_id.clone();
        let tx = self.tx.clone();
        let ignore = self.ignore.clone();

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| match res {
            Ok(event) => handle_notify_event(&vid_clone, &root_clone, &ignore, &tx, event),
            Err(err) => {
                warn!(volume = %vid_clone, error = %err, "filesystem watcher error");
            }
        })?;

        watcher.watch(&root, RecursiveMode::Recursive)?;
        debug!(volume = %volume_id, root = %root.display(), "started live watcher");
        guard.insert(
            volume_id,
            ActiveWatch {
                _watcher: watcher,
                mount_point: root,
            },
        );
        Ok(())
    }

    /// Immediately release directory handles for a volume (critical for exFAT/USB Safe Eject).
    pub fn unwatch_volume(&self, volume_id: &VolumeId) -> bool {
        let removed = self.watches.lock().remove(volume_id).is_some();
        if removed {
            debug!(volume = %volume_id, "released live watcher handles");
        }
        removed
    }

    pub fn active_count(&self) -> usize {
        self.watches.lock().len()
    }
}

fn handle_notify_event(
    volume_id: &VolumeId,
    root: &Path,
    ignore: &IgnoreRules,
    tx: &Sender<FsChange>,
    event: Event,
) {
    let is_remove = matches!(event.kind, EventKind::Remove(_));
    for path in event.paths {
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        if path_contains_excluded_dir(rel, ignore) {
            continue;
        }
        let rel_path = rel.to_string_lossy().replace('\\', "/");
        if is_remove || !path.exists() {
            let _ = tx.send(FsChange {
                volume_id: volume_id.clone(),
                kind: FsChangeKind::Remove { rel_path },
            });
        } else if let Ok(meta) = std::fs::symlink_metadata(&path) {
            let is_dir = meta.is_dir();
            let size = if is_dir { 0 } else { meta.len() };
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let _ = tx.send(FsChange {
                volume_id: volume_id.clone(),
                kind: FsChangeKind::Upsert(FileRecord {
                    rel_path,
                    size,
                    mtime_ms,
                    is_dir,
                }),
            });
        }
    }
}

fn path_contains_excluded_dir(rel: &Path, ignore: &IgnoreRules) -> bool {
    for comp in rel.components() {
        let s = comp.as_os_str().to_string_lossy();
        if ignore.should_skip_dir_name(&s) {
            return true;
        }
    }
    false
}
