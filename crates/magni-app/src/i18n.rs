use crate::backend::{IndexingStage, IndexingSummaryDetail, PreviewNote};
use crate::theme::ThemeMode;
use magni_core::{FileCategory, QueryMode, SortOrder};
use serde::{Deserialize, Serialize};
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Locale {
    #[default]
    #[serde(rename = "en")]
    En,
    #[serde(rename = "zh-TW")]
    ZhTw,
}

impl Locale {
    pub const ALL: &'static [Self] = &[Self::En, Self::ZhTw];

    pub const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::ZhTw => "zh-TW",
        }
    }

    pub const fn native_name(self) -> &'static str {
        match self {
            Self::En => "English",
            Self::ZhTw => "繁體中文 (台灣)",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::En => "EN",
            Self::ZhTw => "繁中",
        }
    }

    pub fn from_code(s: &str) -> Option<Self> {
        let norm = s.trim().replace('_', "-").to_ascii_lowercase();
        if norm == "en" || norm.starts_with("en-") {
            Some(Self::En)
        } else if norm == "zh-tw"
            || norm == "zh-hant"
            || norm.starts_with("zh-hant-")
            || norm == "zh-hk"
            || norm == "zh-mo"
        {
            Some(Self::ZhTw)
        } else {
            None
        }
    }

    /// Detect the best supported locale from the OS user locale (falls back to English).
    pub fn detect_system() -> Self {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Globalization::GetUserDefaultLocaleName;
            let mut buf = [0u16; 85];
            let len = unsafe { GetUserDefaultLocaleName(buf.as_mut_ptr(), buf.len() as i32) };
            if len > 1 {
                let name = String::from_utf16_lossy(&buf[..(len as usize - 1)]);
                if let Some(locale) = Self::from_code(&name) {
                    return locale;
                }
            }
        }
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(val) = std::env::var(key) {
                let tag = val.split('.').next().unwrap_or(&val);
                if let Some(locale) = Self::from_code(tag) {
                    return locale;
                }
            }
        }
        Self::En
    }

    pub const fn t(self) -> &'static Strings {
        match self {
            Self::En => &EN,
            Self::ZhTw => &ZH_TW,
        }
    }

    pub const fn placeholder(self, mode: QueryMode) -> &'static str {
        let s = self.t();
        match mode {
            QueryMode::Content => s.placeholder_content,
            QueryMode::Hybrid => s.placeholder_hybrid,
            QueryMode::Regex => s.placeholder_regex,
            QueryMode::Filename => s.placeholder_filename,
        }
    }

    pub const fn category_label(self, cat: FileCategory) -> &'static str {
        let s = self.t();
        match cat {
            FileCategory::All => s.cat_all,
            FileCategory::Code => s.cat_code,
            FileCategory::Documents => s.cat_docs,
            FileCategory::Config => s.cat_config,
            FileCategory::Images => s.cat_images,
            FileCategory::Media => s.cat_media,
            FileCategory::Archives => s.cat_archives,
        }
    }

    pub const fn sort_label(self, order: SortOrder) -> &'static str {
        let s = self.t();
        match order {
            SortOrder::Relevance => s.sort_relevance,
            SortOrder::Newest => s.sort_newest,
            SortOrder::Oldest => s.sort_oldest,
            SortOrder::Largest => s.sort_largest,
            SortOrder::Smallest => s.sort_smallest,
            SortOrder::NameAsc => s.sort_name_asc,
        }
    }

    pub const fn sort_menu_label(self, order: SortOrder) -> &'static str {
        let s = self.t();
        match order {
            SortOrder::Relevance => s.sort_menu_relevance,
            SortOrder::Newest => s.sort_menu_newest,
            SortOrder::Oldest => s.sort_menu_oldest,
            SortOrder::Largest => s.sort_menu_largest,
            SortOrder::Smallest => s.sort_menu_smallest,
            SortOrder::NameAsc => s.sort_menu_name_asc,
        }
    }

    pub const fn indexing_stage(self, stage: IndexingStage) -> &'static str {
        let s = self.t();
        match stage {
            IndexingStage::CheckingDiff => s.stage_checking_diff,
            IndexingStage::ScanningFiles => s.stage_scanning_files,
            IndexingStage::IndexingContent => s.stage_indexing_content,
        }
    }

    pub fn preview_note(self, note: &PreviewNote) -> String {
        match (self, note) {
            (Self::En, PreviewNote::OfflineDrive) => {
                "Drive is currently offline. Connect the drive to preview raw file contents.".into()
            }
            (Self::ZhTw, PreviewNote::OfflineDrive) => {
                "磁碟目前離線。請連接磁碟以預覽原始檔案內容。".into()
            }
            (Self::En, PreviewNote::DirectoryListing(n)) => {
                format!("Directory listing (first {n} entries)")
            }
            (Self::ZhTw, PreviewNote::DirectoryListing(n)) => {
                format!("目錄清單（前 {n} 筆項目）")
            }
            (Self::En, PreviewNote::UnsupportedRichOrBinary) => {
                "Binary, oversized, or rich document — use Content/Regex mode for cached snippet preview.".into()
            }
            (Self::ZhTw, PreviewNote::UnsupportedRichOrBinary) => {
                "二進位檔、過大或複合文件 — 請使用「內容」或「正規」模式檢視快取片段預覽。".into()
            }
        }
    }

    pub fn theme_toast(self, theme: ThemeMode) -> String {
        match (self, theme) {
            (Self::En, ThemeMode::Light) => "Switched to Light theme".into(),
            (Self::En, ThemeMode::Dark) => "Switched to Dark theme".into(),
            (Self::ZhTw, ThemeMode::Light) => "已切換至淺色主題".into(),
            (Self::ZhTw, ThemeMode::Dark) => "已切換至深色主題".into(),
        }
    }

    pub fn filters_badge(self, count: usize) -> String {
        match self {
            Self::En => {
                if count > 0 {
                    format!("Filters · {count}")
                } else {
                    "Filters".into()
                }
            }
            Self::ZhTw => {
                if count > 0 {
                    format!("篩選 · {count}")
                } else {
                    "篩選".into()
                }
            }
        }
    }

    pub fn folders_button(self, pct: Option<u64>, is_indexing: bool, count: usize) -> String {
        match self {
            Self::En => match pct {
                Some(p) => format!("Indexing {p}%"),
                None if is_indexing => "Syncing...".into(),
                None if count > 0 => format!("Folders ({count})"),
                None => "Folders".into(),
            },
            Self::ZhTw => match pct {
                Some(p) => format!("索引中 {p}%"),
                None if is_indexing => "同步中...".into(),
                None if count > 0 => format!("資料夾 ({count})"),
                None => "資料夾".into(),
            },
        }
    }

    pub fn type_trigger(self, folders_only: bool, cat: FileCategory) -> String {
        let value = if folders_only {
            self.t().cat_folders
        } else {
            self.category_label(cat)
        };
        match self {
            Self::En => format!("Type: {value}"),
            Self::ZhTw => format!("類型：{value}"),
        }
    }

    pub fn sort_trigger(self, order: SortOrder) -> String {
        let value = self.sort_label(order);
        match self {
            Self::En => format!("Sort: {value}"),
            Self::ZhTw => format!("排序：{value}"),
        }
    }

    pub fn context_trigger(self, lines: usize) -> String {
        match self {
            Self::En => match lines {
                0 => "Display: Match only".into(),
                1 => "Display: ±1 line".into(),
                n => format!("Display: ±{n} lines"),
            },
            Self::ZhTw => match lines {
                0 => "顯示：僅符合行".into(),
                n => format!("顯示：上下 {n} 行"),
            },
        }
    }

    pub fn context_option(self, lines: usize) -> String {
        match self {
            Self::En => match lines {
                0 => "Match line only (±0)".into(),
                1 => "±1 surrounding line".into(),
                n => format!("±{n} surrounding lines"),
            },
            Self::ZhTw => match lines {
                0 => "僅符合行 (±0)".into(),
                n => format!("上下各 {n} 行 (±{n})"),
            },
        }
    }

    pub fn watching_subtitle(self, watchers: usize) -> String {
        match self {
            Self::En => format!("Watching {watchers} active source(s) · live diff enabled"),
            Self::ZhTw => format!("正在監控 {watchers} 個作用中來源 · 已啟用即時差異更新"),
        }
    }

    pub fn volume_stats(self, files: u64, fs: &str, synced: &str) -> String {
        match self {
            Self::En => {
                if synced.is_empty() {
                    format!("{files} files · {fs}")
                } else {
                    format!("{files} files · {fs} · Synced {synced}")
                }
            }
            Self::ZhTw => {
                if synced.is_empty() {
                    format!("{files} 個檔案 · {fs}")
                } else {
                    format!("{files} 個檔案 · {fs} · 同步於 {synced}")
                }
            }
        }
    }

    pub fn indexing_path(self, path: &str) -> String {
        match self {
            Self::En => format!("Indexing {path}..."),
            Self::ZhTw => format!("正在索引 {path}..."),
        }
    }

    pub fn ready_files_hint(self, total_indexed: u64) -> String {
        match self {
            Self::En => format!("Ready — {total_indexed} files indexed. Start typing to search."),
            Self::ZhTw => format!("就緒 — 已索引 {total_indexed} 個檔案。開始輸入即可搜尋。"),
        }
    }

    pub fn match_count_badge(self, match_count: usize, size_str: &str) -> String {
        match self {
            Self::En => format!(
                "{match_count} match{} · {size_str}",
                if match_count == 1 { "" } else { "es" }
            ),
            Self::ZhTw => format!("{match_count} 處符合 · {size_str}"),
        }
    }

    pub fn offline_volume_badge(self, volume_label: &str) -> String {
        match self {
            Self::En => format!("OFFLINE: {volume_label}"),
            Self::ZhTw => format!("離線：{volume_label}"),
        }
    }

    pub fn status_telemetry(
        self,
        total_files: u64,
        content_docs: u64,
        cached_text_docs: usize,
        total_volumes: usize,
        active_watchers: usize,
    ) -> String {
        match self {
            Self::En => format!(
                "{total_files} files · {content_docs} content docs · {cached_text_docs} rich cached · {total_volumes} source(s) · {active_watchers} live watcher(s)"
            ),
            Self::ZhTw => format!(
                "{total_files} 個檔案 · {content_docs} 份內文 · {cached_text_docs} 份快取文件 · {total_volumes} 個來源 · {active_watchers} 個即時監控"
            ),
        }
    }

    pub fn query_stats(self, hits: usize, candidates: usize, ms: f64) -> String {
        match self {
            Self::En => format!("{hits} hits ({candidates} cand) in {ms:.2} ms"),
            Self::ZhTw => format!("{hits} 筆結果（{candidates} 筆候選），耗時 {ms:.2} ms"),
        }
    }

    pub fn status_shortcuts(self, hotkey: &str) -> String {
        match self {
            Self::En => {
                format!("↑↓ Select · Enter Open · {hotkey} Toggle · Esc Hide · Ctrl+Q Quit")
            }
            Self::ZhTw => {
                format!("↑↓ 選擇 · Enter 開啟 · {hotkey} 顯示/隱藏 · Esc 隱藏 · Ctrl+Q 結束")
            }
        }
    }

    pub fn about_subtitle(self, author: &str) -> String {
        match self {
            Self::En => format!("Author: {author} · License: MIT · Pure Rust + GPUI"),
            Self::ZhTw => format!("作者：{author} · 授權：MIT · 純 Rust + GPUI"),
        }
    }

    pub fn toast_copied_path(self, path: &str) -> String {
        match self {
            Self::En => format!("Copied: {path}"),
            Self::ZhTw => format!("已複製：{path}"),
        }
    }

    pub fn toast_live_changes(self, changes: usize) -> String {
        match self {
            Self::En => format!(
                "Auto-updated {changes} file change{}",
                if changes == 1 { "" } else { "s" }
            ),
            Self::ZhTw => format!("已自動更新 {changes} 項檔案變更"),
        }
    }

    pub fn toast_volume_removed(self, volume_id: &str) -> String {
        match self {
            Self::En => format!("Removed indexed source ({volume_id})"),
            Self::ZhTw => format!("已移除索引來源 ({volume_id})"),
        }
    }

    pub fn toast_remove_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Remove failed: {err}"),
            Self::ZhTw => format!("移除失敗：{err}"),
        }
    }

    pub fn toast_index_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Index failed: {err}"),
            Self::ZhTw => format!("索引失敗：{err}"),
        }
    }

    pub fn toast_indexed_summary(
        self,
        name: &str,
        files_indexed: u64,
        content_indexed: u64,
        elapsed_ms: u64,
        detail: Option<&IndexingSummaryDetail>,
    ) -> String {
        match detail {
            Some(IndexingSummaryDetail::UsnDiff {
                via_service,
                changed,
                removed,
                raw_events,
            }) => match self {
                Self::En => {
                    let src = if *via_service {
                        "USN diff (service)"
                    } else {
                        "USN diff (direct)"
                    };
                    format!(
                        "{name}: {src}: {changed} changed, {removed} removed ({raw_events} raw USN events) ({elapsed_ms} ms)"
                    )
                }
                Self::ZhTw => {
                    let src = if *via_service {
                        "USN 差異 (服務)"
                    } else {
                        "USN 差異 (直接)"
                    };
                    format!(
                        "{name}：{src}：變更 {changed}、移除 {removed}（{raw_events} 筆 USN 事件，{elapsed_ms} ms）"
                    )
                }
            },
            Some(IndexingSummaryDetail::ScanDiff {
                backend,
                added,
                updated,
                removed,
            }) => match self {
                Self::En => {
                    let label = backend.as_deref().unwrap_or("Scan diff");
                    format!("{name}: {label}: +{added} ~{updated} -{removed} ({elapsed_ms} ms)")
                }
                Self::ZhTw => {
                    let label = backend.as_deref().unwrap_or("掃描差異");
                    format!("{name}：{label}：+{added} ~{updated} -{removed}（{elapsed_ms} ms）")
                }
            },
            None => match self {
                Self::En => format!(
                    "Indexed {name} ({files_indexed} files, {content_indexed} content docs in {elapsed_ms} ms)"
                ),
                Self::ZhTw => format!(
                    "已完成索引 {name}（{files_indexed} 個檔案、{content_indexed} 份內文，耗時 {elapsed_ms} ms）"
                ),
            },
        }
    }

    // Tray strings
    pub fn tray_open(self, hotkey: &str) -> String {
        match self {
            Self::En => format!("Open MyMagni ({hotkey})"),
            Self::ZhTw => format!("開啟 MyMagni ({hotkey})"),
        }
    }

    pub fn tray_tooltip_ready(self, hotkey: &str) -> String {
        match self {
            Self::En => format!("MyMagni — Ready ({hotkey})"),
            Self::ZhTw => format!("MyMagni — 就緒 ({hotkey})"),
        }
    }

    pub fn tray_tooltip_indexing_folder(self, folder: &str) -> String {
        match self {
            Self::En => format!("MyMagni — Indexing {folder}..."),
            Self::ZhTw => format!("MyMagni — 正在索引 {folder}..."),
        }
    }

    pub fn tray_tooltip_indexing_pct(self, pct: u64, done: u64, total: u64) -> String {
        match self {
            Self::En => format!("MyMagni — Indexing {pct}% ({done}/{total})"),
            Self::ZhTw => format!("MyMagni — 索引進度 {pct}% ({done}/{total})"),
        }
    }

    pub fn tray_tooltip_stage(self, stage: IndexingStage) -> String {
        format!("MyMagni — {}", self.indexing_stage(stage))
    }

    pub fn tray_tooltip_indexed_ready(self, files: u64, hotkey: &str) -> String {
        match self {
            Self::En => format!("MyMagni — {files} files · Ready ({hotkey})"),
            Self::ZhTw => format!("MyMagni — {files} 個檔案 · 就緒 ({hotkey})"),
        }
    }

    pub fn tray_tooltip_live_watching(self, total_files: u64, hotkey: &str) -> String {
        match self {
            Self::En => format!("MyMagni — {total_files} files · Live watching ({hotkey})"),
            Self::ZhTw => format!("MyMagni — {total_files} 個檔案 · 即時監控 ({hotkey})"),
        }
    }

    // K4 semantic search strings
    pub fn semantic_badge(self, similarity: f32, anchor: Option<&str>) -> String {
        let pct = (similarity.clamp(0.0, 1.0) * 100.0).round() as u32;
        match anchor {
            Some(a) if !a.is_empty() => format!("~{pct}% · {a}"),
            _ => format!("~{pct}%"),
        }
    }

    pub fn semantic_preview_banner(
        self,
        similarity: f32,
        line_start: u32,
        line_end: u32,
        anchor: Option<&str>,
    ) -> String {
        let pct = (similarity.clamp(0.0, 1.0) * 100.0).round() as u32;
        let loc = if line_end > line_start {
            format!("L{line_start}–{line_end}")
        } else {
            format!("L{line_start}")
        };
        match (self, anchor.filter(|a| !a.is_empty())) {
            (Self::En, Some(a)) => format!("Semantic match · {pct}% · {a} ({loc})"),
            (Self::En, None) => format!("Semantic match · {pct}% ({loc})"),
            (Self::ZhTw, Some(a)) => format!("語意相符 · {pct}% · {a} ({loc})"),
            (Self::ZhTw, None) => format!("語意相符 · {pct}% ({loc})"),
        }
    }

    pub fn semantic_downloading(self, done: u64, total: u64) -> String {
        let done_mb = done as f64 / (1024.0 * 1024.0);
        let total_mb = total as f64 / (1024.0 * 1024.0);
        match self {
            Self::En => format!("Downloading model ({done_mb:.0} / {total_mb:.0} MB)…"),
            Self::ZhTw => format!("下載模型中（{done_mb:.0} / {total_mb:.0} MB）…"),
        }
    }

    pub fn semantic_summary(self, chunks: u64, pending: u64) -> String {
        match self {
            Self::En => {
                if pending > 0 {
                    format!("{chunks} passages · {pending} pending")
                } else {
                    format!("{chunks} passages")
                }
            }
            Self::ZhTw => {
                if pending > 0 {
                    format!("{chunks} 個段落 · {pending} 份待處理")
                } else {
                    format!("{chunks} 個段落")
                }
            }
        }
    }

    pub fn toast_semantic_failed(self, err: &str) -> String {
        match self {
            Self::En => format!("Semantic search: {err}"),
            Self::ZhTw => format!("語意搜尋：{err}"),
        }
    }

    pub fn ask_sources_header(self, total: usize, cited: usize, model: &str, ms: u64) -> String {
        match self {
            Self::En => format!("Sources ({cited}/{total} cited · {model} · {ms} ms)"),
            Self::ZhTw => format!("引用來源（已引用 {cited}/{total} · {model} · {ms} ms）"),
        }
    }

    pub fn map_stats(self, files: usize, topics: usize, edges: usize) -> String {
        match self {
            Self::En => format!("{files} files · {topics} topics · {edges} connections"),
            Self::ZhTw => format!("{files} 個檔案 · {topics} 個主題 · {edges} 條連結"),
        }
    }

    pub fn mcp_exposed_summary(self, count: usize) -> String {
        match self {
            Self::En => {
                if count == 0 {
                    self.t().mcp_footer_none.to_string()
                } else if count == 1 {
                    "MCP: 1 folder exposed (read-only)".to_string()
                } else {
                    format!("MCP: {count} folders exposed (read-only)")
                }
            }
            Self::ZhTw => {
                if count == 0 {
                    self.t().mcp_footer_none.to_string()
                } else {
                    format!("MCP：已開放 {count} 個資料夾（唯讀）")
                }
            }
        }
    }

    pub fn map_edge_reason(self, kind: magni_core::GraphEdgeKind, weight: f32) -> String {
        match (self, kind) {
            (Self::En, magni_core::GraphEdgeKind::Link) => "Link".into(),
            (Self::ZhTw, magni_core::GraphEdgeKind::Link) => "連結".into(),
            (Self::En, magni_core::GraphEdgeKind::Tag) => "Topic".into(),
            (Self::ZhTw, magni_core::GraphEdgeKind::Tag) => "主題".into(),
            (Self::En, magni_core::GraphEdgeKind::Similar) => {
                format!("Similar ~{}%", (weight.clamp(0.0, 1.0) * 100.0).round() as u32)
            }
            (Self::ZhTw, magni_core::GraphEdgeKind::Similar) => {
                format!("相似 ~{}%", (weight.clamp(0.0, 1.0) * 100.0).round() as u32)
            }
        }
    }
}

impl FromStr for Locale {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_code(s)
            .ok_or_else(|| format!("unsupported language '{s}' (supported: en, zh-TW)"))
    }
}

pub struct Strings {
    pub window_title: &'static str,

    // Search placeholders
    pub placeholder_content: &'static str,
    pub placeholder_hybrid: &'static str,
    pub placeholder_regex: &'static str,
    pub placeholder_filename: &'static str,

    // Top bar
    pub searching_badge: &'static str,
    pub mode_content: &'static str,
    pub mode_hybrid: &'static str,
    pub mode_regex: &'static str,
    pub mode_files: &'static str,
    pub about: &'static str,
    pub theme_dark: &'static str,
    pub theme_light: &'static str,

    // File categories
    pub cat_all: &'static str,
    pub cat_code: &'static str,
    pub cat_docs: &'static str,
    pub cat_config: &'static str,
    pub cat_images: &'static str,
    pub cat_media: &'static str,
    pub cat_archives: &'static str,
    pub cat_folders: &'static str,

    // Type menu items
    pub type_menu_all: &'static str,
    pub type_menu_code: &'static str,
    pub type_menu_docs: &'static str,
    pub type_menu_config: &'static str,
    pub type_menu_images: &'static str,
    pub type_menu_media: &'static str,
    pub type_menu_archives: &'static str,
    pub type_menu_folders: &'static str,

    // Date presets
    pub date_trigger_any: &'static str,
    pub date_trigger_today: &'static str,
    pub date_trigger_7d: &'static str,
    pub date_trigger_30d: &'static str,
    pub date_trigger_1y: &'static str,
    pub date_trigger_older: &'static str,
    pub date_menu_any: &'static str,
    pub date_menu_today: &'static str,
    pub date_menu_7d: &'static str,
    pub date_menu_30d: &'static str,
    pub date_menu_1y: &'static str,
    pub date_menu_older: &'static str,

    // Size presets
    pub size_trigger_any: &'static str,
    pub size_trigger_tiny: &'static str,
    pub size_trigger_small: &'static str,
    pub size_trigger_medium: &'static str,
    pub size_trigger_large: &'static str,
    pub size_trigger_huge: &'static str,
    pub size_menu_any: &'static str,
    pub size_menu_tiny: &'static str,
    pub size_menu_small: &'static str,
    pub size_menu_medium: &'static str,
    pub size_menu_large: &'static str,
    pub size_menu_huge: &'static str,

    // Sort labels
    pub sort_relevance: &'static str,
    pub sort_newest: &'static str,
    pub sort_oldest: &'static str,
    pub sort_largest: &'static str,
    pub sort_smallest: &'static str,
    pub sort_name_asc: &'static str,
    pub sort_menu_relevance: &'static str,
    pub sort_menu_newest: &'static str,
    pub sort_menu_oldest: &'static str,
    pub sort_menu_largest: &'static str,
    pub sort_menu_smallest: &'static str,
    pub sort_menu_name_asc: &'static str,

    // Filter toggles
    pub match_case: &'static str,
    pub offline_drives_on: &'static str,
    pub offline_drives_off: &'static str,
    pub reset: &'static str,

    // Folders manager
    pub folders_title: &'static str,
    pub folders_empty: &'static str,
    pub sync_all: &'static str,
    pub syncing: &'static str,
    pub add_folder: &'static str,
    pub folder_picker_prompt: &'static str,
    pub badge_auto_watch: &'static str,
    pub badge_offline: &'static str,
    pub btn_reindex: &'static str,
    pub btn_remove: &'static str,
    pub semantic_on: &'static str,
    pub semantic_off: &'static str,
    pub mcp_on: &'static str,
    pub mcp_off: &'static str,
    pub mcp_footer_none: &'static str,
    pub mcp_expose_subfolder: &'static str,
    pub mcp_subfolder_picker_prompt: &'static str,
    pub semantic_setup_btn: &'static str,
    pub semantic_model_missing: &'static str,
    pub semantic_model_ready: &'static str,
    pub semantic_model_loaded: &'static str,
    pub semantic_paused_battery: &'static str,

    // Indexing banner
    pub stage_checking_diff: &'static str,
    pub stage_scanning_files: &'static str,
    pub stage_indexing_content: &'static str,
    pub indexing_keep_searching: &'static str,

    // Results pane
    pub searching_files: &'static str,
    pub no_folders_indexed: &'static str,
    pub no_matches_found: &'static str,
    pub syntax_hint: &'static str,
    pub choose_folder_cta: &'static str,
    pub badge_dir: &'static str,
    pub badge_offline_upper: &'static str,

    // Preview pane
    pub preview_select_prompt: &'static str,
    pub btn_open: &'static str,
    pub btn_open_mymd: &'static str,
    pub btn_open_default_app: &'static str,
    pub annot_tag_placeholder: &'static str,
    pub annot_add_note: &'static str,
    pub annot_edit_note: &'static str,
    pub annot_note_placeholder: &'static str,
    pub annot_note_hint: &'static str,
    pub annot_save: &'static str,
    pub annot_cancel: &'static str,
    pub annot_failed: &'static str,
    pub btn_explorer: &'static str,
    pub btn_copy: &'static str,

    // Status bar
    pub conn_daemon: &'static str,
    pub conn_standalone: &'static str,
    pub loading_telemetry: &'static str,
    pub searching_ellipsis: &'static str,

    // About modal
    pub tab_license: &'static str,
    pub tab_tpn: &'static str,
    pub copy_license: &'static str,
    pub copy_tpn: &'static str,
    pub close: &'static str,
    pub toast_copied_license: &'static str,
    pub toast_copied_tpn: &'static str,
    pub toast_offline_cannot_open: &'static str,

    // Tray menu
    pub tray_status_indexing: &'static str,
    pub tray_status_watching: &'static str,
    pub tray_sync_all: &'static str,
    pub tray_about: &'static str,
    pub tray_quit: &'static str,

    // K6 Ask with Citations modal
    pub btn_ask: &'static str,
    pub ask_title: &'static str,
    pub ask_placeholder: &'static str,
    pub ask_submit: &'static str,
    pub ask_thinking: &'static str,
    pub ask_copy_answer: &'static str,
    pub ask_toast_copied: &'static str,
    pub ask_cited_badge: &'static str,
    pub ask_empty_hint: &'static str,
    pub ask_config_hint: &'static str,

    // K7 Knowledge Map
    pub view_map: &'static str,
    pub map_filter_placeholder: &'static str,
    pub map_toggle_topics: &'static str,
    pub map_toggle_links: &'static str,
    pub map_toggle_similar: &'static str,
    pub map_toggle_orphans: &'static str,
    pub map_toggle_labels: &'static str,
    pub map_btn_fit: &'static str,
    pub map_btn_relayout: &'static str,
    pub map_btn_rebuild: &'static str,
    pub map_loading: &'static str,
    pub map_empty: &'static str,
    pub map_inspector_hint: &'static str,
    pub map_auto_labels: &'static str,
    pub map_manual_tags: &'static str,
    pub map_connections: &'static str,
    pub map_refine_ai: &'static str,
    pub map_refining_ai: &'static str,
    pub map_ai_refined_badge: &'static str,
    pub map_topic_hub_badge: &'static str,
    pub map_badge_doc: &'static str,
    pub map_badge_code: &'static str,
    pub map_scope_all: &'static str,
    pub map_scope_prefix: &'static str,
    pub map_scope_all_option: &'static str,
    pub map_scope_pick_subfolder: &'static str,
    pub map_scope_picker_prompt: &'static str,
    pub map_scope_clear: &'static str,
    pub map_toast_refined: &'static str,
}

pub const EN: Strings = Strings {
    window_title: "MyMagni — Ultra-Fast Machine Search",

    placeholder_content: "Search file contents (supports IME/Chinese, ext:rs,pdf, in:folder)...",
    placeholder_hybrid: "Hybrid search: keywords + meaning (e.g. quarterly revenue growth)...",
    placeholder_regex: "Regex search with trigram acceleration (e.g. fn\\s+parse_\\w+)...",
    placeholder_filename: "Instant filename search (e.g. invoice 2026 ext:pdf -draft)...",

    searching_badge: "Searching",
    mode_content: "Content",
    mode_hybrid: "Hybrid",
    mode_regex: "Regex",
    mode_files: "Files",
    about: "About",
    theme_dark: "Dark",
    theme_light: "Light",

    cat_all: "All",
    cat_code: "Code",
    cat_docs: "Docs",
    cat_config: "Config",
    cat_images: "Images",
    cat_media: "Media",
    cat_archives: "Archives",
    cat_folders: "Folders",

    type_menu_all: "All Files & Folders",
    type_menu_code: "Code (.rs, .ts, .py, .go...)",
    type_menu_docs: "Documents (.pdf, .docx, .xlsx, .md)",
    type_menu_config: "Config (.json, .toml, .yaml, .xml)",
    type_menu_images: "Images (.png, .jpg, .svg, .webp)",
    type_menu_media: "Media (.mp4, .mp3, .wav, .mkv)",
    type_menu_archives: "Archives (.zip, .7z, .tar, .gz)",
    type_menu_folders: "Folders Only",

    date_trigger_any: "Date: Any",
    date_trigger_today: "Date: Today",
    date_trigger_7d: "Date: Past 7d",
    date_trigger_30d: "Date: Past 30d",
    date_trigger_1y: "Date: Past 1y",
    date_trigger_older: "Date: >1y old",
    date_menu_any: "Any Time",
    date_menu_today: "Today",
    date_menu_7d: "Past 7 Days",
    date_menu_30d: "Past 30 Days",
    date_menu_1y: "Past Year",
    date_menu_older: "Older than 1 Year",

    size_trigger_any: "Size: Any",
    size_trigger_tiny: "Size: <10 KB",
    size_trigger_small: "Size: 10 KB–1 MB",
    size_trigger_medium: "Size: 1–10 MB",
    size_trigger_large: "Size: 10–100 MB",
    size_trigger_huge: "Size: >100 MB",
    size_menu_any: "Any Size",
    size_menu_tiny: "Tiny (< 10 KB)",
    size_menu_small: "Small (10 KB – 1 MB)",
    size_menu_medium: "Medium (1 – 10 MB)",
    size_menu_large: "Large (10 – 100 MB)",
    size_menu_huge: "Huge (> 100 MB)",

    sort_relevance: "Relevance",
    sort_newest: "Newest",
    sort_oldest: "Oldest",
    sort_largest: "Largest",
    sort_smallest: "Smallest",
    sort_name_asc: "Name A–Z",
    sort_menu_relevance: "Relevance",
    sort_menu_newest: "Newest Modified",
    sort_menu_oldest: "Oldest Modified",
    sort_menu_largest: "Largest Size",
    sort_menu_smallest: "Smallest Size",
    sort_menu_name_asc: "Name (A–Z)",

    match_case: "Match Case (Aa)",
    offline_drives_on: "Offline Drives: On",
    offline_drives_off: "Offline Drives: Off",
    reset: "Reset",

    folders_title: "Indexed Folders & Drives",
    folders_empty: "No folders or drives indexed yet. Click \"+ Add Folder\" to begin.",
    sync_all: "Sync All",
    syncing: "Syncing...",
    add_folder: "+ Add Folder",
    folder_picker_prompt: "Select folder or drive to index",
    badge_auto_watch: "Auto-Watch",
    badge_offline: "Offline",
    btn_reindex: "Re-index",
    btn_remove: "Remove",
    semantic_on: "Semantic: On",
    semantic_off: "Semantic",
    mcp_on: "MCP: On",
    mcp_off: "MCP",
    mcp_footer_none: "MCP: Off (no folders exposed)",
    mcp_expose_subfolder: "+ Expose subfolder",
    mcp_subfolder_picker_prompt: "Select a folder or subfolder to expose to MCP agents",
    semantic_setup_btn: "Download model (~135 MB)",
    semantic_model_missing: "Semantic model not installed",
    semantic_model_ready: "Semantic model ready",
    semantic_model_loaded: "Semantic model loaded",
    semantic_paused_battery: "Paused on battery",

    stage_checking_diff: "Checking diff...",
    stage_scanning_files: "Scanning files...",
    stage_indexing_content: "Indexing new/changed files",
    indexing_keep_searching: "You can keep searching while indexing runs",

    searching_files: "Searching indexed files...",
    no_folders_indexed: "No folders indexed yet",
    no_matches_found: "No matches found",
    syntax_hint: "Syntax: ext:pdf,rs  kind:docs  date:2026-01-01..2026-12-31  size:1mb..50mb  sort:newest  -exclude",
    choose_folder_cta: "Choose Folder or Drive to Index",
    badge_dir: "DIR",
    badge_offline_upper: "OFFLINE",

    preview_select_prompt: "Select a result to inspect context & preview",
    btn_open: "Open",
    btn_open_mymd: "Open in MyMD",
    btn_open_default_app: "Default app",
    annot_tag_placeholder: "+ tag",
    annot_add_note: "+ Add note",
    annot_edit_note: "Edit",
    annot_note_placeholder: "Write a note about this file…",
    annot_note_hint: "Enter to save · Shift+Enter new line · Esc to cancel",
    annot_save: "Save",
    annot_cancel: "Cancel",
    annot_failed: "Annotation failed",
    btn_explorer: "Explorer",
    btn_copy: "Copy",

    conn_daemon: "Daemon",
    conn_standalone: "Standalone",
    loading_telemetry: "Loading index telemetry...",
    searching_ellipsis: "Searching...",

    tab_license: "License",
    tab_tpn: "Third-Party Notices",
    copy_license: "Copy License",
    copy_tpn: "Copy Third-Party Notices",
    close: "Close",
    toast_copied_license: "Copied MIT License to clipboard",
    toast_copied_tpn: "Copied Third-Party Notices to clipboard",
    toast_offline_cannot_open: "Drive is offline — cannot open file.",

    tray_status_indexing: "Status: Indexing changes...",
    tray_status_watching: "Status: Live watching active",
    tray_sync_all: "Sync All Folders Now",
    tray_about: "About MyMagni",
    tray_quit: "Quit MyMagni",

    btn_ask: "Ask",
    ask_title: "Ask with Citations",
    ask_placeholder: "Ask a question about your indexed notes and documents…",
    ask_submit: "Ask",
    ask_thinking: "Retrieving chunks & asking model…",
    ask_copy_answer: "Copy answer",
    ask_toast_copied: "Copied answer to clipboard",
    ask_cited_badge: "Cited",
    ask_empty_hint: "Press Enter to answer using retrieved passages with inline [1], [2] citations. Click any source to open it at the cited line.",
    ask_config_hint: "Customize model/URL via `magni ask config` or env vars (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `MAGNI_ASK_*`).",

    view_map: "Map",
    map_filter_placeholder: "Filter or highlight nodes, topics, or tags...",
    map_toggle_topics: "Topics",
    map_toggle_links: "Links",
    map_toggle_similar: "Similar",
    map_toggle_orphans: "Orphans",
    map_toggle_labels: "Labels",
    map_btn_fit: "Fit",
    map_btn_relayout: "Re-layout",
    map_btn_rebuild: "Rebuild Labels",
    map_loading: "Auto-labeling documents & building Knowledge Map...",
    map_empty: "No indexable documents yet. Index a folder to generate your Knowledge Map.",
    map_inspector_hint: "Click any node to inspect its auto-labels & connections. Double-click to open. Scroll to zoom, drag to pan.",
    map_auto_labels: "Auto-labels",
    map_manual_tags: "Tags",
    map_connections: "Connections",
    map_refine_ai: "Refine with AI",
    map_refining_ai: "Refining...",
    map_ai_refined_badge: "AI",
    map_topic_hub_badge: "Topic Hub",
    map_badge_doc: "Document",
    map_badge_code: "Code",
    map_scope_all: "Scope: All",
    map_scope_prefix: "Scope: ",
    map_scope_all_option: "All indexed folders",
    map_scope_pick_subfolder: "Choose subfolder...",
    map_scope_picker_prompt: "Select an indexed folder or subfolder for the Knowledge Map",
    map_scope_clear: "Show all folders",
    map_toast_refined: "Refined document labels with AI",
};

pub const ZH_TW: Strings = Strings {
    window_title: "MyMagni — 極速本機全文搜尋",

    placeholder_content: "搜尋檔案內容（支援中文輸入法、ext:rs,pdf、in:資料夾）...",
    placeholder_hybrid: "混合搜尋：關鍵字與語意（例如 季度營收成長）...",
    placeholder_regex: "正規表達式搜尋（支援三元組加速，例如 fn\\s+parse_\\w+）...",
    placeholder_filename: "即時檔名搜尋（例如 報表 2026 ext:pdf -草稿）...",

    searching_badge: "搜尋中",
    mode_content: "內容",
    mode_hybrid: "混合",
    mode_regex: "正規",
    mode_files: "檔名",
    about: "關於",
    theme_dark: "深色",
    theme_light: "淺色",

    cat_all: "全部",
    cat_code: "程式碼",
    cat_docs: "文件",
    cat_config: "設定檔",
    cat_images: "圖片",
    cat_media: "影音",
    cat_archives: "壓縮檔",
    cat_folders: "資料夾",

    type_menu_all: "所有檔案與資料夾",
    type_menu_code: "程式碼 (.rs, .ts, .py, .go...)",
    type_menu_docs: "文件 (.pdf, .docx, .xlsx, .md)",
    type_menu_config: "設定檔 (.json, .toml, .yaml, .xml)",
    type_menu_images: "圖片 (.png, .jpg, .svg, .webp)",
    type_menu_media: "影音 (.mp4, .mp3, .wav, .mkv)",
    type_menu_archives: "壓縮檔 (.zip, .7z, .tar, .gz)",
    type_menu_folders: "僅資料夾",

    date_trigger_any: "日期：不限",
    date_trigger_today: "日期：今天",
    date_trigger_7d: "日期：過去 7 天",
    date_trigger_30d: "日期：過去 30 天",
    date_trigger_1y: "日期：過去 1 年",
    date_trigger_older: "日期：超過 1 年",
    date_menu_any: "不限時間",
    date_menu_today: "今天",
    date_menu_7d: "過去 7 天",
    date_menu_30d: "過去 30 天",
    date_menu_1y: "過去 1 年",
    date_menu_older: "超過 1 年前",

    size_trigger_any: "大小：不限",
    size_trigger_tiny: "大小：<10 KB",
    size_trigger_small: "大小：10 KB–1 MB",
    size_trigger_medium: "大小：1–10 MB",
    size_trigger_large: "大小：10–100 MB",
    size_trigger_huge: "大小：>100 MB",
    size_menu_any: "不限大小",
    size_menu_tiny: "極小 (< 10 KB)",
    size_menu_small: "小型 (10 KB – 1 MB)",
    size_menu_medium: "中型 (1 – 10 MB)",
    size_menu_large: "大型 (10 – 100 MB)",
    size_menu_huge: "超大型 (> 100 MB)",

    sort_relevance: "關聯度",
    sort_newest: "最新修改",
    sort_oldest: "最舊修改",
    sort_largest: "檔案最大",
    sort_smallest: "檔案最小",
    sort_name_asc: "名稱 A–Z",
    sort_menu_relevance: "關聯度",
    sort_menu_newest: "最新修改時間",
    sort_menu_oldest: "最舊修改時間",
    sort_menu_largest: "檔案由大到小",
    sort_menu_smallest: "檔案由小到大",
    sort_menu_name_asc: "名稱 (A–Z)",

    match_case: "區分大小寫 (Aa)",
    offline_drives_on: "離線磁碟：開啟",
    offline_drives_off: "離線磁碟：關閉",
    reset: "重設",

    folders_title: "已索引的資料夾與磁碟",
    folders_empty: "尚未索引任何資料夾或磁碟。點擊「+ 新增資料夾」開始。",
    sync_all: "全部同步",
    syncing: "同步中...",
    add_folder: "+ 新增資料夾",
    folder_picker_prompt: "選擇要索引的資料夾或磁碟",
    badge_auto_watch: "自動監控",
    badge_offline: "離線",
    btn_reindex: "重新索引",
    btn_remove: "移除",
    semantic_on: "語意：開",
    semantic_off: "語意",
    mcp_on: "MCP：開",
    mcp_off: "MCP",
    mcp_footer_none: "MCP：關閉（尚未開放資料夾）",
    mcp_expose_subfolder: "+ 開放子資料夾",
    mcp_subfolder_picker_prompt: "選擇要開放給 MCP 代理讀取的資料夾或子資料夾",
    semantic_setup_btn: "下載模型 (~135 MB)",
    semantic_model_missing: "尚未安裝語意模型",
    semantic_model_ready: "語意模型就緒",
    semantic_model_loaded: "語意模型已載入",
    semantic_paused_battery: "電池供電已暫停",

    stage_checking_diff: "正在檢查差異...",
    stage_scanning_files: "正在掃描檔案...",
    stage_indexing_content: "正在索引新增／變更的檔案",
    indexing_keep_searching: "索引期間仍可繼續搜尋",

    searching_files: "正在搜尋已索引的檔案...",
    no_folders_indexed: "尚未索引任何資料夾",
    no_matches_found: "找不到符合的結果",
    syntax_hint: "語法：ext:pdf,rs  kind:docs  date:2026-01-01..2026-12-31  size:1mb..50mb  sort:newest  -排除詞",
    choose_folder_cta: "選擇要索引的資料夾或磁碟",
    badge_dir: "資料夾",
    badge_offline_upper: "離線",

    preview_select_prompt: "選擇一筆結果以檢視上下文與預覽",
    btn_open: "開啟",
    btn_open_mymd: "以 MyMD 開啟",
    btn_open_default_app: "預設程式",
    annot_tag_placeholder: "+ 標籤",
    annot_add_note: "+ 新增備註",
    annot_edit_note: "編輯",
    annot_note_placeholder: "為這個檔案寫點備註…",
    annot_note_hint: "Enter 儲存 · Shift+Enter 換行 · Esc 取消",
    annot_save: "儲存",
    annot_cancel: "取消",
    annot_failed: "註記失敗",
    btn_explorer: "檔案總管",
    btn_copy: "複製路徑",

    conn_daemon: "背景服務",
    conn_standalone: "獨立模式",
    loading_telemetry: "正在載入索引狀態...",
    searching_ellipsis: "搜尋中...",

    tab_license: "授權條款",
    tab_tpn: "第三方聲明",
    copy_license: "複製授權條款",
    copy_tpn: "複製第三方聲明",
    close: "關閉",
    toast_copied_license: "已複製 MIT 授權條款至剪貼簿",
    toast_copied_tpn: "已複製第三方聲明至剪貼簿",
    toast_offline_cannot_open: "磁碟已離線 — 無法開啟檔案。",

    tray_status_indexing: "狀態：正在建立變更索引...",
    tray_status_watching: "狀態：即時監控運作中",
    tray_sync_all: "立即同步所有資料夾",
    tray_about: "關於 MyMagni",
    tray_quit: "結束 MyMagni",

    btn_ask: "問答",
    ask_title: "引文問答",
    ask_placeholder: "輸入關於已索引筆記與文件的問題…",
    ask_submit: "提問",
    ask_thinking: "正在檢索段落並詢問模型…",
    ask_copy_answer: "複製回答",
    ask_toast_copied: "已複製回答至剪貼簿",
    ask_cited_badge: "已引用",
    ask_empty_hint: "按 Enter 依檢索段落作答並附上 [1]、[2] 行內引文。點擊任一來源即可跳至該行開啟。",
    ask_config_hint: "可使用 `magni ask config` 或環境變數（`OPENAI_API_KEY`、`ANTHROPIC_API_KEY`、`MAGNI_ASK_*`）自訂模型與端點。",

    view_map: "圖譜",
    map_filter_placeholder: "在知識圖譜中篩選或高亮節點、自動主題與標籤...",
    map_toggle_topics: "主題",
    map_toggle_links: "連結",
    map_toggle_similar: "相似",
    map_toggle_orphans: "孤立",
    map_toggle_labels: "標籤",
    map_btn_fit: "置中",
    map_btn_relayout: "重排",
    map_btn_rebuild: "重建標籤",
    map_loading: "正在自動標記文件並建立知識圖譜...",
    map_empty: "尚無可建立圖譜的文件。請先索引資料夾以產生知識圖譜。",
    map_inspector_hint: "點擊節點檢視自動標籤與關聯；雙擊開啟檔案；滾輪縮放、拖曳平移。",
    map_auto_labels: "自動標籤",
    map_manual_tags: "手動標籤",
    map_connections: "關聯節點",
    map_refine_ai: "AI 優化標籤",
    map_refining_ai: "優化中...",
    map_ai_refined_badge: "AI",
    map_topic_hub_badge: "主題樞紐",
    map_badge_doc: "文件",
    map_badge_code: "程式碼",
    map_scope_all: "範圍：全部",
    map_scope_prefix: "範圍：",
    map_scope_all_option: "全部已索引資料夾",
    map_scope_pick_subfolder: "選擇子資料夾...",
    map_scope_picker_prompt: "選擇要顯示在知識圖譜中的已索引資料夾或子資料夾",
    map_scope_clear: "顯示全部資料夾",
    map_toast_refined: "已使用 AI 更新文件標籤",
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_locale_codes() {
        assert_eq!(Locale::from_code("en"), Some(Locale::En));
        assert_eq!(Locale::from_code("en-US"), Some(Locale::En));
        assert_eq!(Locale::from_code("zh-TW"), Some(Locale::ZhTw));
        assert_eq!(Locale::from_code("zh_tw"), Some(Locale::ZhTw));
        assert_eq!(Locale::from_code("zh-Hant-TW"), Some(Locale::ZhTw));
        assert_eq!(Locale::from_code("zh-HK"), Some(Locale::ZhTw));
        assert_eq!(Locale::from_code("fr-FR"), None);
    }

    #[test]
    fn window_titles_preserve_mymagni_prefix_for_tray_lookup() {
        for &loc in Locale::ALL {
            assert!(
                loc.t().window_title.starts_with("MyMagni"),
                "locale {} window title must start with MyMagni",
                loc.code()
            );
        }
    }

    #[test]
    fn localized_strings_are_non_empty() {
        for &loc in Locale::ALL {
            let s = loc.t();
            assert!(!s.mode_content.is_empty());
            assert!(!s.placeholder_content.is_empty());
            assert!(!s.folders_title.is_empty());
            assert!(!s.tray_quit.is_empty());
            assert!(!loc.preview_note(&PreviewNote::OfflineDrive).is_empty());
            assert!(!loc.preview_note(&PreviewNote::DirectoryListing(80)).is_empty());
            assert!(!loc.preview_note(&PreviewNote::UnsupportedRichOrBinary).is_empty());
        }
    }
}
