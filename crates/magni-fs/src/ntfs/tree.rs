use crate::ntfs::{FRN_INDEX_MASK, NTFS_ROOT_FRN_INDEX, RawMftEntry, UsnEvent, reason};
use magni_core::{FileRecord, IgnoreRules};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct MftNode {
    pub parent_idx: u64,
    pub name: String,
    pub is_dir: bool,
    pub is_reparse_point: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsnApplyAction {
    Upsert { rel_path: String, is_dir: bool },
    Remove { rel_path: String },
    Rename { old_rel_path: String, new_rel_path: String, is_dir: bool },
}

/// In-memory NTFS FRN -> parent/name tree for sub-second path reconstruction and incremental USN updates.
/// Keys use the lower 48-bit MFT record index so sequence-number bumps never break parent pointers.
pub struct MftTree {
    root_idx: u64,
    nodes: HashMap<u64, MftNode>,
}

impl MftTree {
    pub fn new(root_frn: u64, capacity: usize) -> Self {
        let root_idx = if root_frn == 0 {
            NTFS_ROOT_FRN_INDEX
        } else {
            root_frn & FRN_INDEX_MASK
        };
        Self {
            root_idx,
            nodes: HashMap::with_capacity(capacity),
        }
    }

    pub fn from_raw_entries(root_frn: u64, entries: Vec<RawMftEntry>) -> Self {
        let mut tree = Self::new(root_frn, entries.len());
        for e in entries {
            let idx = e.frn & FRN_INDEX_MASK;
            let parent_idx = e.parent_frn & FRN_INDEX_MASK;
            tree.nodes.insert(
                idx,
                MftNode {
                    parent_idx,
                    name: e.name,
                    is_dir: e.is_dir,
                    is_reparse_point: e.is_reparse_point,
                },
            );
        }
        tree
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Reconstruct all non-ignored relative paths in a single memoized pass.
    /// Any directory matched by `IgnoreRules` (or reparse-point loop / orphan) prunes its entire subtree.
    pub fn build_records(&self, ignore: &IgnoreRules) -> Vec<FileRecord> {
        let mut cache: HashMap<u64, ResolvedDir> = HashMap::with_capacity(self.nodes.len() / 4);
        let mut out = Vec::with_capacity(self.nodes.len());

        // Helper stack for iterative resolution (avoids recursion depth issues on deep paths).
        let mut chain: Vec<u64> = Vec::with_capacity(32);

        for (&idx, node) in &self.nodes {
            if idx == self.root_idx {
                continue;
            }

            // Skip NTFS internal metafiles starting with `$` directly under root (e.g. $MFT, $Extend, $LogFile).
            if node.parent_idx == self.root_idx && node.name.starts_with('$') {
                continue;
            }
            if node.is_dir && ignore.should_skip_dir_name(&node.name) {
                cache.insert(idx, ResolvedDir::Excluded);
                continue;
            }

            // Resolve parent path iteratively.
            let parent_resolved = resolve_dir(
                node.parent_idx,
                self.root_idx,
                &self.nodes,
                ignore,
                &mut cache,
                &mut chain,
            );

            let rel_path = match parent_resolved {
                ResolvedDir::Excluded => continue,
                ResolvedDir::Valid(ref p) if p.is_empty() => node.name.clone(),
                ResolvedDir::Valid(ref p) => format!("{p}/{}", node.name),
            };

            if node.is_dir {
                cache.insert(idx, ResolvedDir::Valid(rel_path.clone()));
            }

            out.push(FileRecord {
                rel_path,
                // MFT enumeration yields instant names/attributes without per-file stat I/O;
                // size & mtime are populated lazily during Tier 2 indexing or live events.
                size: 0,
                mtime_ms: 0,
                is_dir: node.is_dir,
            });
        }

        out
    }

    /// Resolve a single FRN index to its relative path, returning `None` if orphaned or excluded.
    pub fn resolve_frn(&self, frn: u64, ignore: &IgnoreRules) -> Option<String> {
        let mut idx = frn & FRN_INDEX_MASK;
        if idx == self.root_idx {
            return Some(String::new());
        }
        let mut parts: Vec<&str> = Vec::with_capacity(16);
        let mut steps = 0usize;

        while idx != self.root_idx {
            steps += 1;
            if steps > 128 {
                return None; // Cycle guard
            }
            let node = self.nodes.get(&idx)?;
            if node.parent_idx == self.root_idx && node.name.starts_with('$') {
                return None;
            }
            if node.is_dir && ignore.should_skip_dir_name(&node.name) {
                return None;
            }
            parts.push(&node.name);
            idx = node.parent_idx;
        }

        parts.reverse();
        Some(parts.join("/"))
    }

    /// Apply a USN journal event to the FRN tree and emit the corresponding index action(s).
    pub fn apply_usn_event(
        &mut self,
        ev: &UsnEvent,
        ignore: &IgnoreRules,
    ) -> Option<UsnApplyAction> {
        let idx = ev.frn & FRN_INDEX_MASK;
        let parent_idx = ev.parent_frn & FRN_INDEX_MASK;

        if (ev.reason & reason::FILE_DELETE) != 0 {
            let old_path = self.resolve_frn(idx, ignore);
            self.nodes.remove(&idx);
            return old_path.map(|rel_path| UsnApplyAction::Remove { rel_path });
        }

        if (ev.reason & reason::RENAME_NEW_NAME) != 0 {
            let old_path = self.resolve_frn(idx, ignore);
            self.nodes.insert(
                idx,
                MftNode {
                    parent_idx,
                    name: ev.name.clone(),
                    is_dir: ev.is_dir,
                    is_reparse_point: ev.is_reparse_point,
                },
            );
            let new_path = self.resolve_frn(idx, ignore);
            return match (old_path, new_path) {
                (Some(old_rel_path), Some(new_rel_path)) if old_rel_path != new_rel_path => {
                    Some(UsnApplyAction::Rename {
                        old_rel_path,
                        new_rel_path,
                        is_dir: ev.is_dir,
                    })
                }
                (Some(old_rel_path), None) => Some(UsnApplyAction::Remove {
                    rel_path: old_rel_path,
                }),
                (_, Some(new_rel_path)) => Some(UsnApplyAction::Upsert {
                    rel_path: new_rel_path,
                    is_dir: ev.is_dir,
                }),
                (None, None) => None,
            };
        }

        if (ev.reason
            & (reason::FILE_CREATE
                | reason::DATA_OVERWRITE
                | reason::DATA_EXTEND
                | reason::DATA_TRUNCATION
                | reason::CLOSE))
            != 0
        {
            self.nodes.insert(
                idx,
                MftNode {
                    parent_idx,
                    name: ev.name.clone(),
                    is_dir: ev.is_dir,
                    is_reparse_point: ev.is_reparse_point,
                },
            );
            let rel_path = self.resolve_frn(idx, ignore)?;
            return Some(UsnApplyAction::Upsert {
                rel_path,
                is_dir: ev.is_dir,
            });
        }

        None
    }
}

#[derive(Clone)]
enum ResolvedDir {
    Valid(String),
    Excluded,
}

fn resolve_dir(
    start_idx: u64,
    root_idx: u64,
    nodes: &HashMap<u64, MftNode>,
    ignore: &IgnoreRules,
    cache: &mut HashMap<u64, ResolvedDir>,
    chain: &mut Vec<u64>,
) -> ResolvedDir {
    if start_idx == root_idx {
        return ResolvedDir::Valid(String::new());
    }
    if let Some(hit) = cache.get(&start_idx) {
        return hit.clone();
    }

    chain.clear();
    let mut cur = start_idx;
    let base: ResolvedDir = loop {
        if cur == root_idx {
            break ResolvedDir::Valid(String::new());
        }
        if let Some(hit) = cache.get(&cur) {
            break hit.clone();
        }
        if chain.len() > 128 || chain.contains(&cur) {
            break ResolvedDir::Excluded;
        }
        let Some(node) = nodes.get(&cur) else {
            break ResolvedDir::Excluded;
        };
        if (node.parent_idx == root_idx && node.name.starts_with('$'))
            || (node.is_dir && ignore.should_skip_dir_name(&node.name))
            || node.is_reparse_point
        {
            cache.insert(cur, ResolvedDir::Excluded);
            break ResolvedDir::Excluded;
        }
        chain.push(cur);
        cur = node.parent_idx;
    };

    let mut acc = base;
    for &dir_id in chain.iter().rev() {
        acc = match acc {
            ResolvedDir::Excluded => ResolvedDir::Excluded,
            ResolvedDir::Valid(ref parent_path) => {
                let name = &nodes[&dir_id].name;
                if parent_path.is_empty() {
                    ResolvedDir::Valid(name.clone())
                } else {
                    ResolvedDir::Valid(format!("{parent_path}/{name}"))
                }
            }
        };
        cache.insert(dir_id, acc.clone());
    }
    acc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconstructs_mft_paths_prunes_ignored_subtrees_and_applies_usn_events() {
        let ignore = IgnoreRules::default_rules();
        let root_frn = 0x0005_0000_0000_0005u64;

        let entries = vec![
            RawMftEntry {
                frn: 0x0001_0000_0000_0010,
                parent_frn: root_frn,
                name: "Projects".into(),
                is_dir: true,
                is_reparse_point: false,
            },
            RawMftEntry {
                frn: 0x0002_0000_0000_0011,
                parent_frn: 0x0009_0000_0000_0010, // different seq#, same 48-bit index!
                name: "mymagni.rs".into(),
                is_dir: false,
                is_reparse_point: false,
            },
            RawMftEntry {
                frn: 0x0001_0000_0000_0020,
                parent_frn: 0x0001_0000_0000_0010,
                name: "node_modules".into(),
                is_dir: true,
                is_reparse_point: false,
            },
            RawMftEntry {
                frn: 0x0001_0000_0000_0021,
                parent_frn: 0x0001_0000_0000_0020,
                name: "ignored_pkg.js".into(),
                is_dir: false,
                is_reparse_point: false,
            },
            RawMftEntry {
                frn: 0x0001_0000_0000_0030,
                parent_frn: root_frn,
                name: "$MFT".into(),
                is_dir: false,
                is_reparse_point: false,
            },
        ];

        let mut tree = MftTree::from_raw_entries(root_frn, entries);
        let records = tree.build_records(&ignore);
        let paths: Vec<&str> = records.iter().map(|r| r.rel_path.as_str()).collect();
        assert!(paths.contains(&"Projects"));
        assert!(paths.contains(&"Projects/mymagni.rs"));
        assert!(!paths.iter().any(|p| p.contains("node_modules")));
        assert!(!paths.iter().any(|p| p.contains("$MFT")));

        // Apply USN rename event
        let rename = tree.apply_usn_event(
            &UsnEvent {
                usn: 100,
                frn: 0x0002_0000_0000_0011,
                parent_frn: 0x0001_0000_0000_0010,
                name: "engine.rs".into(),
                is_dir: false,
                is_reparse_point: false,
                reason: reason::RENAME_NEW_NAME | reason::CLOSE,
            },
            &ignore,
        );
        assert_eq!(
            rename,
            Some(UsnApplyAction::Rename {
                old_rel_path: "Projects/mymagni.rs".into(),
                new_rel_path: "Projects/engine.rs".into(),
                is_dir: false,
            })
        );

        // Apply USN delete event
        let del = tree.apply_usn_event(
            &UsnEvent {
                usn: 200,
                frn: 0x0002_0000_0000_0011,
                parent_frn: 0x0001_0000_0000_0010,
                name: "engine.rs".into(),
                is_dir: false,
                is_reparse_point: false,
                reason: reason::FILE_DELETE | reason::CLOSE,
            },
            &ignore,
        );
        assert_eq!(
            del,
            Some(UsnApplyAction::Remove {
                rel_path: "Projects/engine.rs".into(),
            })
        );
    }
}
