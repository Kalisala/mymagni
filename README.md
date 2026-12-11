<p align="center">
  <img src="assets/icon.svg" width="88" height="88" alt="MyMagni icon">
</p>

<h1 align="center">MyMagni</h1>

<p align="center">
  Ultra-fast, pure-Rust Windows machine-wide file &amp; content search — GPUI desktop app, trigram full-text &amp; regex engine, PDF/Office indexing, exFAT offline drives, and millisecond NTFS USN Journal diffs.
</p>

---

## Highlights

- **Pure-Rust GPUI Desktop App (`mymagni.exe`)** — Native hardware-accelerated UI with zero Electron / WebView2 overhead, full Windows CJK/IME input support, resizable split preview pane, and clickable filter dropdowns (Type, Date, Size, Sort, Match Case, Offline Drives, Preview Context Lines).
- **Animated System Tray & Global Hotkey (`Alt+Space`)** — Stays quietly resident in the Windows system tray keeping live `ReadDirectoryChangesW` watchers active, animates a cyan orbital sweep while indexing, and toggles instantly from anywhere with `Alt+Space` (falls back to `Ctrl+Alt+Space` if claimed).
- **Instant Filename & Full-Text / Regex Search** —
  - **Tier 1:** Compact path arena + `RoaringBitmap` filename trigrams (< 1 ms on 500K+ files).
  - **Tier 2:** Memory-mapped LSM `.ctri` trigram content shards with regex HIR planning (`regex-syntax`), lock-free background ingestion, and exact `-B/-A` surrounding context line highlighting.
- **Rich Document Extraction (`PDF`, `DOCX`, `XLSX`, `PPTX`)** — Pure-Rust extractors with `[Page N]`, `[Sheet: Name]`, and `[Slide N]` anchors plus per-volume zstd-compressed text caching so full context snippets remain searchable even when external drives are unplugged.
- **First-Class exFAT & Offline Removable Drives** — Partitioned by Volume Serial Number so drive-letter changes (`E:\` → `G:\`) remap without re-indexing, safe-eject watcher cleanup, and instant offline search.
- **True Millisecond NTFS Diffing (`magni-usn-svc.exe`)** — Optional minimal metadata-only Windows Service for NTFS MFT enumeration and USN Journal delta replay (works for both whole drives and specific NTFS folders across reboots).

## Binaries Included

| Binary | Role |
| --- | --- |
| `mymagni.exe` | Pure-Rust GPUI desktop search app (supports `--minimized`, `-q <query>`, `--data-dir`) |
| `magni.exe` | Command-line search, indexing, and NTFS USN diagnostics (`magni usn status`) |
| `magnid.exe` | Background indexing & Named Pipe IPC daemon |
| `magni-usn-svc.exe` | Optional metadata-only Windows Service for NTFS MFT & USN Journal diffs |

## Install (Windows)

Download `mymagni-0.2.1-x86_64.msi` from the [Releases](../../releases) page and run the installer. You can choose whether to install:

- **NTFS USN Journal Service** (automatic millisecond NTFS diffs)
- **Desktop Shortcut**
- **Start Minimized with Windows**
- **Add to PATH**

## Building from Source

Requires Rust (2024 edition) + MSVC Build Tools on Windows.

```powershell
# Run tests
cargo test --workspace

# Build all release binaries
cargo build --release --workspace

# Build & validate the WiX 5 MSI installer (requires WiX Toolset v5 + WixToolset.UI.wixext)
.\wix\build-msi.ps1 -Build
```

## License

MIT — see [LICENSE](LICENSE).
