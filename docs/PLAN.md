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

---

# Knowledge Engine Roadmap (K1–K6)

MyMagni grows from machine-wide search into a **local knowledge engine**: it indexes, links, annotates and semantically searches files. **Viewing and editing are delegated to [MyMD](../../mymd)**.

## Ground Rules

- MyMagni never writes to user files; all knowledge-layer data lives in MyMagni's data dir.
- MyMD never builds its own index; it is a thin client of `magnid`.
- MyMD stays fully functional when `magnid` is not running (engine-backed panels hide).
- Both apps release independently, so the IPC protocol is versioned (`Hello { proto_version }` handshake).

## Decisions

| # | Topic | Decision |
| :--- | :--- | :--- |
| D1 | Link resolution scope | **Per collection.** A collection is a user-designated root, or any folder containing `.obsidian/` or `logseq/`. Names never resolve across collections. |
| D2 | Annotation store | **SQLite** (`rusqlite`, bundled) behind a storage trait. The schema is backend-neutral so the engine can be swapped later without changing the data model. |
| D3 | Opening files in MyMD | **Always a new MyMD window** (`mymd <path> --line N`); no single-instance forwarding. |
| D4 | Embedding model | **Multilingual** INT8 ONNX model (must handle zh-TW / CJK well). |
| D5 | MCP server timing | **After** hybrid semantic search (K4). |

## K1 — Link Graph (engine) · L — ✅ implemented (branch `k1-link-graph`)

- New `magni-index/src/links/` module; Markdown parsing at index time:
  - `[text](path.md)`, `[[name]]`, `[[name|alias]]`, `[[name#heading]]`, `![[embed]]`.
  - YAML frontmatter `title`, `aliases`, `tags`; inline `#tags`; headings (for `#heading` targets).
- Collections (D1). Resolution order (Obsidian-compatible): relative/explicit path → shortest unique basename → frontmatter alias. Ambiguities are reported, not guessed.
- Per-volume `links.bin` next to existing partitions: forward links (source → target, line, kind) + reverse index. Unresolved links are kept by normalized name and auto-resolve when the target appears.
- Incremental via existing `IndexManager::upsert_file` / `remove_file` / `remove_dir_prefix`. Links are resolved **on demand** (never cached), so moving a note keeps its name-based links working, links to not-yet-existing notes resolve the moment the target appears, and renaming a file breaks links that still name the old file (MyMagni never rewrites user files; fixing link text is MyMD's job).
- App-internal folders (`.obsidian/`, `.trash/`, `logseq/` incl. `logseq/bak/`) are excluded from the graph.
- IPC: `Hello`, `Backlinks { path }`, `Outlinks { path }`, `ResolveLink { from, name }`, `Tags { collection }`, `ByTag { tag }`.
- CLI: `magni links|backlinks|tags <path>`.
- **Acceptance:** 10K-note fixture graph builds < 2 s; backlink query < 5 ms; save → updated backlinks < 200 ms.
- **Measured (release, Windows 11):** 10K notes / 50 MB parsed in ~325 ms (warm cache; first read of freshly written files is dominated by Defender scanning); unchanged rescan 0 parsed / ~200 ms; typical backlink query ~0.1 ms; live edit → backlinks visible after the watcher debounce (< 1 s end-to-end via `magnid`).
- **Shipped surface:** `magni-core::links` (shared types), `magni-index::links` (`parse`, `index`, persistence at `<data>/links/<volume>.links`), IPC protocol v2 (`PROTO_VERSION = 2`; `Hello`, `Backlinks`, `Outlinks`, `ResolveLink`, `CompleteLink`, `Tags`, `ByTag`, `ListCollections`, `SetCollection`), CLI `magni backlinks | links | tags [--tag] | collections [add|remove]`, `IndexStatus.link_collections / link_notes`.

## K2 — MyMD Integration v1 · M — ✅ implemented (MyMagni branch `k2-mymd-integration`, MyMD branch `k2-knowledge-client`)

- Split protocol types out of `magni-ipc` into a lightweight client crate (serde + bincode + sync Named Pipe, **no tokio**) to protect MyMD's small binary size.
- MyMD:
  - CLI `path:line[:col]` / `--line N`.
  - `[[wikilink]]` rendering, click-through, and `[[` completion via `ResolveLink`.
  - **Backlinks** sidebar tab beside Files / Outline; hidden when daemon is unreachable.
- MyMagni: setting "Open Markdown with: MyMD / system default" (MyMD detected via install path); Markdown hits open in a **new** MyMD window at the hit line (D3).
- **Acceptance:** clicking a hit opens MyMD at the right line; Backlinks update live while editing.
- **Shipped:**
  - `crates/magni-proto`: standalone client crate (serde + serde_json only, sync Named Pipe / Unix socket client, link types). `magni-core` re-exports its link types; `magni-ipc` tests enforce wire compatibility; vendored verbatim into MyMD at `vendor/magni-proto` (see its `VENDORED.md`).
  - MyMagni app: Markdown hits (Enter, double-click, Open) launch a new MyMD window with `--line <first match>`; a "Default app" button keeps the OS association one click away. MyMD is found via `MYMD_EXE`, `%ProgramFiles%\MyMD`, `%LOCALAPPDATA%\Programs\MyMD`, then `PATH`. `ui_prefs.json` → `"markdown_opener": "system"` opts out.
  - MyMD: `path --line N [--col N]` and `path:line[:col]`; `[[wikilinks]]` rendered (pulldown-cmark wikilinks) and followed via `ResolveLink` (ambiguous / missing targets reported by toast; local sibling/name fallback without the engine); `[[` completion (notes, aliases, attachments) from `CompleteLink`, falling back to a bounded local folder scan; **Backlinks** sidebar tab (only shown when the engine answers `Hello` with proto ≥ 2), refreshed every 3 s while visible and after save, click → open source note at the link's line/col. All IPC runs on a worker thread.
  - MyMD config: unknown `side_panel_tab` values now fall back to `Files` instead of resetting the whole config (older MyMD builds still reset on `"Backlinks"` — note for downgrades).
- **Verified end-to-end** against a live `magnid`: launch-at-line, Backlinks panel, backlink click-through, wikilink follow (resolved / ambiguous / missing), `[[` popup with alias and duplicate-name disambiguation.
- **Follow-ups (not in K2):** MyMD renders YAML frontmatter as text (enable metadata blocks in its preview); `![[embed]]` of notes is shown as an image link only.

## K3 — Sidecar Annotations · M — ✅ implemented (MyMagni branch `k3-annotations`, MyMD branch `k3-annotations-display`)

- **Storage abstraction (D2):**
  - `AnnotationStore` trait in a new `magni-annot` crate exposing domain operations only (no SQL leaks into callers).
  - Canonical, versioned schema defined once (entities, fields, keys, indexes) in a backend-neutral form; `SqliteStore` is the first implementation.
  - Schema migrations are numbered and backend-agnostic in intent; each backend implements them.
  - Lossless JSON export/import of the full schema doubles as backup and as the migration path between backends.
  - A conformance test suite runs against every `AnnotationStore` implementation.
- **Identity:** blake3 content hash + `(VolumeId, rel_path)`; survives moves/renames, re-links after edits via path.
- **Entities:** tags (merged with frontmatter tags), file notes, highlights (text-quote + position anchors, W3C-annotation style), saved searches / smart collections.
- **UI:** tag chips + note field in MyMagni preview pane; MyMD displays tags (read-only for now).

**Shipped**

- **`magni-annot` crate.**
  - `AnnotationStore` is a small set of *primitive* operations (files, tags, notes, highlights, saved searches, transactions, clear) with no SQL in its surface. A replacement backend only implements those.
  - All policy lives in the `Annotations` service: tag normalization, garbage-collecting empty rows, hash re-linking, and export/import.
  - The canonical schema (v1) is documented once in `store.rs`.
  - `SqliteStore` (bundled `rusqlite`, WAL, numbered `MIGRATIONS` tracked by `PRAGMA user_version`) refuses to open a database with a newer schema. `MemoryStore` is the reference implementation.
  - `conformance::run` is the backend contract (10 checks). Both stores pass it, and so does SQLite on disk.
  - JSON export round-trips losslessly between backends (Memory → SQLite → export is identical). Import supports `merge` and `replace`, is atomic, and rejects a newer schema.
- **Identity and move tracking.**
  - Rows are keyed by `(volume_id, case-insensitive path)` plus a content hash: `b3:` is blake3 of the whole file; `b3s:` is a sampled hash for files over 64 MiB, so tagging a huge video stays instant.
  - A removed annotated file is marked *missing*, not deleted. A file that appears with the same size and hash is re-linked:
    - live through the watcher (verified: a rename under `magnid` is re-linked in under 3 s);
    - or after a rescan (a move while nothing was running).
  - Only annotated paths, and new files whose size matches a missing one, are ever hashed.
  - `magni annot missing` / `prune` manage leftovers.
- **Storage location:** `<data>/annotations.sqlite`. It is opened lazily and never created by reads or background hooks.
- **Merged tags.**
  - `Tags` / `ByTag` combine note tags (K1) with user tags; each file counts a tag once.
  - A scope can be a note collection or any indexed folder. Nested `tag/child` matches.
- **Protocol v3.**
  - `magni-proto` adds `Annotations { path }` and `SavedSearches`, used by MyMD.
  - `magni-ipc` adds the write side: `AddTags`, `RemoveTags`, `SetNote`, `AddHighlight`, `RemoveHighlight`, `PutSavedSearch`, `DeleteSavedSearch`, `MissingAnnotations`, `PruneMissingAnnotations`, `ExportAnnotations`, `ImportAnnotations`.
- **CLI:**
  - `magni tag` / `untag`
  - `magni note FILE ["text" | - | --clear]`
  - `magni annot show|highlight|unhighlight|missing|prune|export|import`
  - `magni saved [add|remove|run]`
  - All of these go through the daemon when it speaks v3, otherwise standalone.
- **MyMagni app.**
  - The single hard-wired search-box text state became a reusable IME-aware `TextField`; key and IME input go to the active input (search, tag, or note).
  - The preview pane shows user tag chips (× removes), read-only file-tag chips, and a `+ tag` input (comma-separated, CJK and nested tags OK).
  - The note shows inline with Edit; the single-line editor uses `↵` for line breaks (Shift+Enter). An unsaved note edit is saved when the selection moves.
- **MyMD:** read-only tag chips and the note at the top of the Backlinks panel (daemon proto ≥ 3).
- **Follow-ups:**
  - highlights have no GUI yet (CLI / IPC only);
  - saved searches are not yet listed in the app;
  - no `tag:` query filter in the search syntax yet.

## K4 — Hybrid Semantic Search (supersedes Phase 6) · L — ✅ implemented (MyMagni branch `k4-semantic`, MyMD branch `k4-related-tab`)

- Chunking aligned to Markdown headings and existing `[Page N]` / `[Sheet: X]` / `[Slide N]` anchors so every hit has a precise citation.
- Multilingual INT8 ONNX embeddings via `ort` (D4); mmap'd int8 vector store behind a `VectorIndex` trait (exact search now; swap-ready for HNSW later); Reciprocal Rank Fusion with lexical results.
- Opt-in per collection/folder; throttled on battery and under load; mmap'd vectors and idle model unloading to respect the < 150 MB idle RAM target.
- `Related { path | text }` = semantic neighbours ∪ link-graph neighbours → **Related** tab in MyMD.

**Shipped**

- **`magni-embed` crate.**
  - `Embedder` trait with `OnnxEmbedder` (`intfloat/multilingual-e5-small` INT8 ONNX, 384 dims, MIT, pinned Hugging Face revision `761b726` verified by SHA-256) and deterministic `HashEmbedder` for tests.
  - Dynamic ONNX Runtime loading (`ort` `load-dynamic`): CPU-only `onnxruntime.dll` (1.32.0, MIT) is fetched and SHA-256-verified on opt-in alongside the model (~135 MB total), keeping binaries lean (`magni` 9.1 MB, `magnid` 9.3 MB) and using OS SChannel TLS (`ureq` `native-tls-no-default`).
  - Minimal SentencePiece Unigram tokenizer (`unigram.rs` + `spm_precompiled`) verified token-for-token against Hugging Face `tokenizers` on a multilingual corpus (saving ~3.4 MB per binary).
- **Semantic engine (`magni-index/src/semantic/`).**
  - `chunk.rs`: section-aligned passage chunker preserving Markdown heading breadcrumbs and `[Page N]` / `[Sheet: X]` / `[Slide N]` anchors, with CJK-aware token budgeting.
  - `vectors.rs`: per-volume int8-quantized mmap'd vector store (`<data>/semantic/<volume>.vecs` + `.meta`) with in-RAM delta, tombstones and compaction behind a `VectorIndex` trait.
  - `mod.rs`: opt-in folder roots (`<data>/semantic/config.json`), live watcher/rescan hooks, background `semantic_step`, `QueryMode::Hybrid` (RRF fusion with lexical content hits, falling back cleanly when semantic is off), and `related(path | text)` (semantic ∪ link neighbours).
- **Daemon throttling (`magnid`).**
  - Background worker runs at Windows `THREAD_MODE_BACKGROUND_BEGIN` with 1 intra-op thread, ~50% duty cycle, pauses automatically on battery (`GetSystemPowerStatus`), persists after idle, and unloads the ONNX model after 2 minutes idle.
- **Protocol v4 (`magni-proto` 0.4.0 / `magni-ipc`).**
  - `magni-proto` adds `Related { path, text, limit }` and `SemanticStatus` (`MIN_SEMANTIC_PROTO = 4`); `magni-ipc` adds `SetSemanticRoot` and `SemanticSetup`.
- **CLI:** `magni search -y/--hybrid`, `magni semantic [status|enable|disable|setup|index]`, `magni related <path> | --text <text>`.
- **MyMagni app:** `Hybrid` search mode pill (and `Tab` cycling), semantic similarity + anchor pills on hits, semantic citation banner in preview, per-folder `Semantic` toggle + model status/download footer in the Folders panel (`en` + `zh-TW`), and line-accurate MyMD launch for semantic-only Markdown hits.
- **MyMD:** **Related** sidebar tab (shown when `magnid` speaks proto ≥ 4), displaying semantic + link neighbours with reason/similarity badges, passage anchors/snippets, and click-to-jump.
- **Measured (release, Windows 11):** real e5-small INT8 hybrid query ~6–7 ms end-to-end over the named pipe (~5 ms per text embed); `magni.exe` 9.13 MB, `magnid.exe` 9.29 MB.

## K5 — MCP Server · S — ✅ implemented (branch `k5-mcp-server`)

- `magni mcp` stdio server proxying to `magnid`.
- Read-only tools: `search`, `read_chunk`, `backlinks`, `related`, `tags`.
- Only explicitly exposed collections are visible; all results cite path + line/page.

**Shipped**

- **Protocol v5 (`magni-ipc` / `magnid`):** adds `IpcRequest::ReadChunk { path, start_line, max_lines, anchor }` → `IpcResponse::Chunk(ChunkReadResult)` backed by `IndexManager::read_chunk`, which uses the zstd extracted-text cache for PDF/Office docs (works offline, matches search line numbers) and jumps to `[Page N]` / `[Sheet: X]` / `[Slide N]` anchors or Markdown headings (ignoring headings inside code fences). `magni-proto` v4 (MyMD) remains compatible without changes.
- **Explicit allowlist (`<data>/mcp.json`):** `magni mcp expose <PATH>`, `magni mcp unexpose <PATH>`, `magni mcp status [--json]`, plus per-session `--expose <PATH>` on `magni mcp [serve]`. Enforces canonical/lexical path normalization, rejects `..` traversal and prefix-collision paths (`notes2` vs `notes`), prunes nested duplicate roots, fails closed when empty, and filters both inputs and outputs across every tool.
- **Stdio JSON-RPC 2.0 MCP server (`crates/magni-cli/src/mcp.rs`, zero extra dependencies):** negotiates protocol `2025-03-26` / `2024-11-05`, marks all 5 tools with MCP read-only annotations (`readOnlyHint: true`), proxies to `magnid` (standalone fallback when no daemon or `--standalone`), and attaches explicit `citation` strings (`path:Lstart-Lend` or `path (Anchor, Lstart-Lend)`) to every result.
- **Verified:** unit tests for `McpScope`, `McpConfig`, `IndexManager::read_chunk`, and all 5 tools (including negative leak tests against an indexed-but-unexposed vault), plus a live end-to-end stdio JSON-RPC 2.0 run against `magnid` v5 with `multilingual-e5-small`.

## K6 — Ask with Citations (optional) · M — ✅ implemented (branch `k6-ask-citations`)

- Q&A over retrieved chunks from K4, with BYO API key or a local model; every answer cites its source chunks.

**Shipped**

- **`magni-ask` crate (zero new dependencies, reuses workspace `ureq` + OS SChannel TLS):**
  - `AskConfig` (`<data>/ask.json` + `MAGNI_ASK_*` / `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` env vars) with one-command presets for `ollama`, `lmstudio`, `openai`, and `anthropic`. Raw keys are masked in every status output; local loopback endpoints need no API key.
  - `HttpLlmClient` supporting both OpenAI-compatible (`/v1/chat/completions` — OpenAI, Ollama, LM Studio, llama.cpp, OpenRouter, Groq, DeepSeek) and native Anthropic Messages API (`/v1/messages`).
  - Grounded retrieval & citation pipeline: queries `QueryMode::Hybrid`, expands top-K hits into cited excerpts via `ReadChunk` (with heading / `[Page N]` / `[Sheet: X]` / `[Slide N]` anchors and hunk fallback), prompts for strict inline `[1]`/`[2]` citations matching the question's language, and extracts verified cited source indices.
- **CLI:** `magni ask "<question>" [--scope <DIR>] [--top-k N] [--provider ...] [--endpoint ...] [--model ...] [--sources-only] [--json]` and `magni ask config [--preset ollama|lmstudio|openai|anthropic] ...`.
- **MyMagni app:** **Ask** button in the top bar opening the **Ask with Citations** modal (`en` + `zh-TW`), with IME-aware question input, one-click provider presets (`Ollama`, `LM Studio`, `OpenAI`, `Anthropic`), answer copy button, and clickable source cards that jump straight to the cited line (in MyMD for Markdown or OS default for PDF/Office).
- **Verified:** unit tests (including real loopback OpenAI-compatible and Anthropic HTTP servers), live end-to-end `magni ask` against `magnid` v5 + `multilingual-e5-small` + local mock OpenAI server, and visual GUI check of the Ask modal.

## K7 — Auto-Labeling & Interactive Knowledge Map · L — ✅ implemented (branch `k7-knowledge-map`)

- **Automatic local tagging & labeling (`crates/magni-index/src/graph/mod.rs`):**
  - Fast multilingual (English + CJK) TF-IDF keyphrase extractor with title/heading boosting and stopword filtering automatically extracts top topic labels and a 1-line summary for every indexed document (Markdown, PDF, Office, TXT, code) — works offline on Day 1 with zero manual `#tags`, zero `[[wikilinks]]`, and zero model download required.
  - Cached in `<data>/auto_labels.json` keyed by `(volume_id, rel_path, size, mtime_ms)` so unchanged files stay instant and user files are never modified.
  - Optional **Refine with AI** action (`magni_ask::generate_labels`) uses the configured K6 local/BYO LLM to replace a document's auto-labels and 1-line summary and persists the refined labels.
- **Automatic multi-layer connections + community clustering:**
  - Combines three toggleable layers: explicit `[[wikilinks]]` / `[md](links)` (K1), shared Topic/Tag hub nodes (`GraphNodeKind::Topic`, merging auto-labels + frontmatter + K3 user tags into hub-and-spoke constellations), and content-to-content similarity (`GraphEdgeKind::Similar`, using K4 semantic vectors when available or instant TF-IDF cosine similarity otherwise).
  - Weighted Label Propagation community detection assigns cohesive colors to related constellations; unconnected orphans orbit smoothly on an outer halo ring.
- **Protocol v6 (`magni-ipc` / `magnid`):** adds `KnowledgeMap(KnowledgeMapOptions)` and `SetAutoLabels { path, labels, summary, ai_refined }` (strictly additive; `magni-proto` v4 / MyMD remain compatible).
- **CLI:** `magni map [--scope <DIR>] [--no-links] [--no-topics] [--no-similar] [--no-orphans] [--rebuild-labels] [--json]`.
- **MyMagni GUI (`crates/magni-app/src/map.rs`, `ui.rs`, `backend.rs`, `i18n.rs`):**
  - **Map** view toggle in the top bar (and `--map` launch flag) rendering a GPU force-directed Knowledge Map via GPUI `canvas()`, batched `PathBuilder::stroke` edges, and anti-aliased `paint_quad` hub/document nodes (`en` + `zh-TW`, dark + light themes).
  - Interactive pan, cursor-anchored scroll zoom, live node dragging, hover 1-hop neighborhood highlight, live top-bar search filter highlighting, layer toggles (`Topics`, `Links`, `Similar`, `Orphans`, `Labels`), `Fit` / `Re-layout` / `Rebuild Labels`, and a right-hand **Node Inspector** with clickable auto-label chips, manual tags, connected nodes, Open / Open in MyMD, and **Refine with AI**.

## Cross-Cutting

- Fixture collection: wikilinks, aliases, name collisions, CJK names, renames, unresolved links.
- Protocol version checks in both apps.
- `en` + `zh-TW` strings for every new UI surface.

**Order:** K1 → K2 → (K3 ∥ K4) → K5 → K6.
