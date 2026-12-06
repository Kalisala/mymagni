# MyMagni Architecture & Implementation Plan

**MyMagni** is a Windows-first, ultra-fast machine-wide search tool combining Everything-class instant file discovery, Zoekt/ripgrep-class exact & regex content search with surrounding context lines, rich document indexing (PDF & Office), exFAT/removable offline-drive support, and optional local semantic/hybrid search.

## Performance Targets

| Capability | Target |
| :--- | :--- |
| Filename/path search (1M+ files) | < 5 ms |
| Exact / substring / regex content search with context lines (500K files) | < 30 ms |
| Hybrid (lexical + local semantic) search | < 80 ms |
| Incremental update (file saved -> searchable) | < 200 ms |
| Idle RAM (daemon + 1M files indexed) | < 150 MB |
| Desktop UI RAM (GPUI, zero WebView) | ~20–40 MB (0 MB when hidden to tray / closed) |

## Crate Architecture

- `crates/magni-core` — Domain types (`VolumeId`, `VolumeInfo`, `FileMeta`), query parser/AST, config, ignore rules.
- `crates/magni-fs` — Per-volume discovery & live watchers:
  - Portable fast Win32 `FindFirstFileExW` (`FindExInfoBasic` + `FIND_FIRST_EX_LARGE_FETCH`) + `ReadDirectoryChangesW` (`notify`) supporting NTFS, exFAT, FAT32, SMB, and non-Windows drives.
  - Safe eject (`DBT_DEVICEQUERYREMOVE`) handle teardown.
  - Phase 4: Optional NTFS MFT (`FSCTL_ENUM_USN_DATA`) & USN Journal (`FSCTL_READ_USN_JOURNAL`) backend.
- `crates/magni-index` — 3-tier search engine:
  - **Tier 1 (Phase 1):** Per-volume compact RAM path arena + Roaring-bitmap filename trigrams, persisted per `VolumeId` (supports drive-letter remapping and offline removable-drive search).
  - **Tier 2 (Phase 2):** Sharded mmap'd content trigram index (Roaring bitmaps + LSM compaction) + `grep-searcher` / `regex-automata` exact/regex verification & `-B/-A/-C` context line extraction.
  - **Tier 3 (Phase 6):** Opt-in local INT8 ONNX embeddings (`ort`) + `usearch` HNSW vector index + Reciprocal Rank Fusion (RRF).
- `crates/magni-extract` (Phase 3) — Streaming text extraction (UTF-8/16, DOCX/XLSX/PPTX, timeout-guarded PDF) + zstd text cache.
- `crates/magni-ipc` — Native Windows Named Pipe (`\\.\pipe\mymagni-v1`) / Unix Domain Socket framed protocol with cancellation support.
- `crates/magni-daemon` (`magnid`) — Background user-space indexer & query server.
- `crates/magni-usn-svc` (Phase 4) — Optional minimal `LocalSystem` Windows Service streaming NTFS MFT/USN deltas over ACL-locked Named Pipe.
- `crates/magni-cli` (`magni`) — Fast CLI client with colored context output, volume management, and benchmarks.
- `crates/magni-app` (`mymagni`, Phase 5) — Pure-Rust **GPUI** GPU-accelerated desktop app (DirectX 11 + DirectWrite on Windows, Metal on macOS, Vulkan on Linux) — zero WebView2/JS runtime overhead, `global-hotkey` + `tray-icon`, `uniform_list` virtualized results, inline context snippets, and native syntax-highlighted preview pane.

## exFAT & Removable Drive Support

- **Per-Volume Partitioning:** Each volume is keyed by `VolumeId` (Volume Serial Number + label/root fingerprint) and stores paths relative to volume root. Drive-letter changes (`E:\` -> `G:\`) remap without re-indexing.
- **Offline Drive Search:** Unplugged volumes retain their persisted index partitions and remain searchable (marked `offline`), or can be filtered with `online:only`.
- **Fast Delta Reconnect:** When an exFAT drive reconnects, a parallel `FindFirstFileExW` scan diffs `(relative_path, size, mtime)` against the persisted partition, only re-indexing changed or added files and tombstoning removed ones.
- **Safe Eject:** Watchers release directory handles on unmount/device-removal so "Safely Remove Hardware" is never blocked.

## Phases

1. **Phase 1:** Workspace, portable fast Win32/exFAT scanner, live watcher, Tier 1 per-volume filename index (with persistence, drive-letter remapping & offline search), Named Pipe daemon (`magnid`), and CLI (`magni`).
2. **Phase 2:** Tier 2 sharded mmap'd trigram content index, exact/regex verification, `-B/-A/-C` context lines, live incremental updates.
3. **Phase 3:** Rich document extractors (PDF, DOCX, XLSX, PPTX) + zstd extracted-text cache.
4. **Phase 4:** Windows NTFS MFT & USN Journal engine (`magni-usn-svc`).
5. **Phase 5:** Pure-Rust **GPUI** Desktop Spotlight App (`crates/magni-app`) — frameless GPU-rendered search overlay, global hotkey, system tray, `uniform_list` virtualized context snippets, native preview pane, and settings/index dashboard.
6. **Phase 6:** Local ONNX semantic embeddings + `usearch` HNSW + hybrid RRF search.
7. **Phase 7:** Full-scale benchmarks (1M files / 20GB corpus), crash-recovery testing, Windows installer.
