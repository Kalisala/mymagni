use crate::assets::logo_image;
use crate::backend::{BackendEvent, SearchBackend, open_path_default, reveal_in_file_manager};
use crate::tray::{TrayEvent, TrayHandle};
use chrono::{DateTime, Local, TimeZone, Utc};
use gpui::{
    App, Bounds, ClickEvent, ClipboardItem, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId,
    HighlightStyle, Image, IntoElement, KeyDownEvent, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, PathPromptOptions, Pixels, Point, ScrollStrategy,
    ShapedLine, SharedString, Style, StyledText, TextRun, Transformation, UTF16Selection,
    UnderlineStyle, UniformListScrollHandle, Window, anchored, deferred, div, fill, img,
    percentage, point, prelude::*, px, relative, rgb, rgba, size, svg, uniform_list,
};
use magni_core::{
    FileCategory, MagniConfig, OnlineFilter, Query, QueryMode, SearchHit, SizeConstraint,
    SortOrder, TypeFilter, VolumeInfo,
};
use magni_index::IndexStatus;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::Duration;

// Dark Obsidian / Tokyo-Night inspired palette
const BG_WINDOW: u32 = 0x0F1117;
const BG_PANEL: u32 = 0x151922;
const BG_INPUT: u32 = 0x1B202C;
const BG_SELECTED: u32 = 0x1F283D;
const BG_HOVER: u32 = 0x1A202E;
const BG_SNIPPET: u32 = 0x11151F;
const BORDER_SUBTLE: u32 = 0x262D3F;
const ACCENT_BLUE: u32 = 0x3B82F6;
const ACCENT_VIOLET: u32 = 0x8B5CF6;
const ACCENT_EMERALD: u32 = 0x10B981;
const ACCENT_AMBER: u32 = 0xF59E0B;
const TEXT_PRIMARY: u32 = 0xE6EAF2;
const TEXT_SECONDARY: u32 = 0x94A0B8;
const TEXT_MUTED: u32 = 0x5C667D;
const TEXT_LINE_NUM: u32 = 0x4ADE80;

const MIN_LEFT_PANE_PX: f32 = 280.0;
const MAX_LEFT_PANE_PX: f32 = 860.0;

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const APP_AUTHOR: &str = "Kai fong Chang";
const LICENSE_TEXT: &str = include_str!("../../../LICENSE");
const THIRD_PARTY_NOTICES_TEXT: &str = include_str!("../../../THIRD_PARTY_NOTICES.txt");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AboutTab {
    License,
    ThirdPartyNotices,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveDropdown {
    Type,
    Date,
    Size,
    Sort,
    Context,
    Folders,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DatePreset {
    Any,
    Today,
    Past7Days,
    Past30Days,
    PastYear,
    OlderThanYear,
}

impl DatePreset {
    const ALL: [Self; 6] = [
        Self::Any,
        Self::Today,
        Self::Past7Days,
        Self::Past30Days,
        Self::PastYear,
        Self::OlderThanYear,
    ];

    fn trigger_label(self) -> &'static str {
        match self {
            Self::Any => "Date: Any",
            Self::Today => "Date: Today",
            Self::Past7Days => "Date: Past 7d",
            Self::Past30Days => "Date: Past 30d",
            Self::PastYear => "Date: Past 1y",
            Self::OlderThanYear => "Date: >1y old",
        }
    }

    fn menu_label(self) -> &'static str {
        match self {
            Self::Any => "Any Time",
            Self::Today => "Today",
            Self::Past7Days => "Past 7 Days",
            Self::Past30Days => "Past 30 Days",
            Self::PastYear => "Past Year",
            Self::OlderThanYear => "Older than 1 Year",
        }
    }

    fn bounds_ms(self) -> (Option<i64>, Option<i64>) {
        let now = Utc::now();
        let now_ms = now.timestamp_millis();
        const DAY_MS: i64 = 86_400 * 1000;
        match self {
            Self::Any => (None, None),
            Self::Today => {
                let start = Utc
                    .from_utc_datetime(&now.date_naive().and_hms_opt(0, 0, 0).unwrap())
                    .timestamp_millis();
                (Some(start), None)
            }
            Self::Past7Days => (Some(now_ms - 7 * DAY_MS), None),
            Self::Past30Days => (Some(now_ms - 30 * DAY_MS), None),
            Self::PastYear => (Some(now_ms - 365 * DAY_MS), None),
            Self::OlderThanYear => (None, Some(now_ms - 365 * DAY_MS)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SizePreset {
    Any,
    Tiny,   // < 10 KB
    Small,  // 10 KB - 1 MB
    Medium, // 1 MB - 10 MB
    Large,  // 10 MB - 100 MB
    Huge,   // > 100 MB
}

impl SizePreset {
    const ALL: [Self; 6] = [
        Self::Any,
        Self::Tiny,
        Self::Small,
        Self::Medium,
        Self::Large,
        Self::Huge,
    ];

    fn trigger_label(self) -> &'static str {
        match self {
            Self::Any => "Size: Any",
            Self::Tiny => "Size: <10 KB",
            Self::Small => "Size: 10 KB–1 MB",
            Self::Medium => "Size: 1–10 MB",
            Self::Large => "Size: 10–100 MB",
            Self::Huge => "Size: >100 MB",
        }
    }

    fn menu_label(self) -> &'static str {
        match self {
            Self::Any => "Any Size",
            Self::Tiny => "Tiny (< 10 KB)",
            Self::Small => "Small (10 KB – 1 MB)",
            Self::Medium => "Medium (1 – 10 MB)",
            Self::Large => "Large (10 – 100 MB)",
            Self::Huge => "Huge (> 100 MB)",
        }
    }

    fn constraints(self) -> Vec<SizeConstraint> {
        const KB: u64 = 1024;
        const MB: u64 = 1024 * 1024;
        match self {
            Self::Any => Vec::new(),
            Self::Tiny => vec![SizeConstraint::LessThan(10 * KB)],
            Self::Small => vec![
                SizeConstraint::AtLeast(10 * KB),
                SizeConstraint::LessThan(MB),
            ],
            Self::Medium => vec![
                SizeConstraint::AtLeast(MB),
                SizeConstraint::LessThan(10 * MB),
            ],
            Self::Large => vec![
                SizeConstraint::AtLeast(10 * MB),
                SizeConstraint::LessThan(100 * MB),
            ],
            Self::Huge => vec![SizeConstraint::AtLeast(100 * MB)],
        }
    }
}

#[derive(Debug, Clone)]
struct IndexingProgressState {
    path: PathBuf,
    stage: String,
    done: u64,
    total: u64,
}

pub struct MagniAppView {
    focus_handle: FocusHandle,
    backend: SearchBackend,
    tray: TrayHandle,
    allow_quit: Arc<AtomicBool>,
    pending_focus: bool,
    logo_image: Arc<Image>,
    // Native IME-aware text state
    query_text: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<ShapedLine>,
    last_bounds: Option<Bounds<Pixels>>,
    // Resizable split pane state
    left_pane_width: f32,
    resizing_splitter: bool,
    // Search & filter state
    mode: QueryMode,
    show_filters: bool,
    open_dropdown: Option<ActiveDropdown>,
    file_category: FileCategory,
    folders_only: bool,
    date_preset: DatePreset,
    size_preset: SizePreset,
    sort_order: SortOrder,
    case_sensitive: bool,
    online_only: bool,
    context_lines: usize,
    is_searching: bool,
    spinner_phase: f32,
    hits: Vec<SearchHit>,
    selected_idx: usize,
    list_scroll: UniformListScrollHandle,
    total_candidates: usize,
    last_elapsed_us: u64,
    offline_volumes_searched: usize,
    daemon_connected: bool,
    status: Option<IndexStatus>,
    volumes: Vec<VolumeInfo>,
    active_watchers: usize,
    indexing_progress: Option<IndexingProgressState>,
    auto_bootstrap_done: bool,
    startup_sync_done: bool,
    preview_path: Option<String>,
    preview_lines: Vec<String>,
    preview_note: Option<String>,
    last_search_gen: u64,
    last_preview_gen: u64,
    toast_msg: Option<String>,
    // About modal (License & Third-Party Notices)
    show_about_modal: bool,
    about_tab: AboutTab,
    tpn_lines: Arc<Vec<String>>,
    tpn_scroll: UniformListScrollHandle,
}

impl MagniAppView {
    pub fn new(
        config: MagniConfig,
        initial_query: Option<String>,
        tray: TrayHandle,
        tray_rx: Option<Receiver<TrayEvent>>,
        allow_quit: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let (backend, evt_rx) = SearchBackend::spawn(config);
        backend.refresh_status();

        cx.spawn(async move |this, cx| {
            poll_backend_events(this, evt_rx, tray_rx, cx).await;
        })
        .detach();

        let query_text = initial_query.unwrap_or_default();
        let end = query_text.len();

        let tpn_lines: Arc<Vec<String>> = Arc::new(
            THIRD_PARTY_NOTICES_TEXT
                .lines()
                .map(|l| l.to_string())
                .collect(),
        );

        let mut view = Self {
            focus_handle,
            backend,
            tray,
            allow_quit,
            pending_focus: false,
            logo_image: logo_image(),
            query_text,
            selected_range: end..end,
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            last_bounds: None,
            left_pane_width: 470.0,
            resizing_splitter: false,
            mode: QueryMode::Content,
            show_filters: true,
            open_dropdown: None,
            file_category: FileCategory::All,
            folders_only: false,
            date_preset: DatePreset::Any,
            size_preset: SizePreset::Any,
            sort_order: SortOrder::Relevance,
            case_sensitive: false,
            online_only: false,
            context_lines: 2,
            is_searching: false,
            spinner_phase: 0.0,
            hits: Vec::new(),
            selected_idx: 0,
            list_scroll: UniformListScrollHandle::new(),
            total_candidates: 0,
            last_elapsed_us: 0,
            offline_volumes_searched: 0,
            daemon_connected: false,
            status: None,
            volumes: Vec::new(),
            active_watchers: 0,
            indexing_progress: None,
            auto_bootstrap_done: false,
            startup_sync_done: false,
            preview_path: None,
            preview_lines: Vec::new(),
            preview_note: None,
            last_search_gen: 0,
            last_preview_gen: 0,
            toast_msg: None,
            show_about_modal: false,
            about_tab: AboutTab::License,
            tpn_lines,
            tpn_scroll: UniformListScrollHandle::new(),
        };

        if !view.query_text.is_empty() {
            view.trigger_search();
        }
        view
    }

    fn quit_app(&mut self, cx: &mut Context<Self>) {
        self.allow_quit.store(true, Ordering::Release);
        self.backend.flush_for_shutdown();
        self.tray.shutdown();
        cx.quit();
    }

    fn apply_tray_event(&mut self, evt: TrayEvent, cx: &mut Context<Self>) {
        match evt {
            TrayEvent::WindowShown => {
                self.pending_focus = true;
                cx.notify();
            }
            TrayEvent::ShowAbout => {
                self.open_dropdown = None;
                self.show_about_modal = true;
                self.pending_focus = true;
                cx.notify();
            }
            TrayEvent::SyncAll => {
                self.backend.sync_all_online();
                cx.notify();
            }
            TrayEvent::Quit => {
                self.quit_app(cx);
            }
        }
    }

    fn open_about_modal(&mut self, cx: &mut Context<Self>) {
        self.open_dropdown = None;
        self.show_about_modal = true;
        cx.notify();
    }

    fn close_about_modal(&mut self, cx: &mut Context<Self>) {
        if self.show_about_modal {
            self.show_about_modal = false;
            cx.notify();
        }
    }

    fn is_animating(&self) -> bool {
        self.is_searching || self.indexing_progress.is_some()
    }

    fn advance_spinner(&mut self, cx: &mut Context<Self>) {
        if self.is_animating() {
            self.spinner_phase = (self.spinner_phase + 0.03) % 1.0;
            cx.notify();
        }
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn placeholder_text(&self) -> &'static str {
        match self.mode {
            QueryMode::Content => {
                "Search file contents (supports IME/Chinese, ext:rs,pdf, in:folder)..."
            }
            QueryMode::Regex => {
                "Regex search with trigram acceleration (e.g. fn\\s+parse_\\w+)..."
            }
            QueryMode::Filename | QueryMode::Hybrid => {
                "Instant filename search (e.g. invoice 2026 ext:pdf -draft)..."
            }
        }
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.query_text.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.query_text.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn move_cursor_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let clamped = clamp_char_boundary(&self.query_text, offset);
        self.selected_range = clamped..clamped;
        self.selection_reversed = false;
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let clamped = clamp_char_boundary(&self.query_text, offset);
        if self.selection_reversed {
            self.selected_range.start = clamped;
        } else {
            self.selected_range.end = clamped;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify();
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        if self.query_text.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return self.query_text.len();
        };
        if position.x <= bounds.left() {
            return 0;
        }
        if position.x >= bounds.right() {
            return self.query_text.len();
        }
        line.closest_index_for_x(position.x - bounds.left())
    }

    fn on_input_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle);
        let offset = self.index_for_mouse_position(event.position);
        if event.click_count >= 2 {
            self.selected_range = 0..self.query_text.len();
            self.selection_reversed = false;
            cx.notify();
        } else if event.modifiers.shift {
            self.select_to(offset, cx);
        } else {
            self.move_cursor_to(offset, cx);
        }
    }

    fn clear_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query_text.clear();
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.trigger_search();
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn on_splitter_mouse_down(
        &mut self,
        _event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.resizing_splitter = true;
        cx.notify();
    }

    fn on_root_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.resizing_splitter {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.resizing_splitter = false;
            cx.notify();
            return;
        }
        let viewport_w: f32 = window.viewport_size().width.into();
        let max_w = (viewport_w - 280.0).clamp(MIN_LEFT_PANE_PX, MAX_LEFT_PANE_PX);
        let target: f32 = event.position.x.into();
        let clamped = target.clamp(MIN_LEFT_PANE_PX, max_w);
        if (clamped - self.left_pane_width).abs() >= 1.0 {
            self.left_pane_width = clamped;
            cx.notify();
        }
    }

    fn on_root_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.resizing_splitter {
            self.resizing_splitter = false;
            cx.notify();
        }
    }

    fn apply_backend_event(&mut self, evt: BackendEvent, cx: &mut Context<Self>) {
        match evt {
            BackendEvent::SearchResult {
                gen_id,
                daemon_connected,
                response,
            } => {
                if gen_id < self.last_search_gen {
                    return;
                }
                self.is_searching = false;
                self.daemon_connected = daemon_connected;
                self.hits = response.hits;
                self.total_candidates = response.total_candidates;
                self.last_elapsed_us = response.elapsed_us;
                self.offline_volumes_searched = response.offline_volumes_searched;
                self.selected_idx = 0;
                if !self.hits.is_empty() {
                    self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
                }
                self.request_selected_preview();
                cx.notify();
            }
            BackendEvent::PreviewLoaded {
                gen_id,
                full_path,
                lines,
                note,
            } => {
                if gen_id < self.last_preview_gen {
                    return;
                }
                self.preview_path = Some(full_path);
                self.preview_lines = lines;
                self.preview_note = note;
                cx.notify();
            }
            BackendEvent::IndexingStarted { path } => {
                let folder_name = path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                self.tray
                    .set_indexing(true, format!("MyMagni — Indexing {folder_name}..."));
                self.indexing_progress = Some(IndexingProgressState {
                    path: path.clone(),
                    stage: "Checking diff...".into(),
                    done: 0,
                    total: 0,
                });
                self.toast_msg = None;
                cx.notify();
            }
            BackendEvent::IndexingProgress {
                path,
                stage,
                done,
                total,
            } => {
                let tip = if total > 0 {
                    let pct = ((done * 100) / total.max(1)).min(100);
                    format!("MyMagni — Indexing {pct}% ({done}/{total})")
                } else {
                    format!("MyMagni — {stage}")
                };
                self.tray.set_indexing(true, tip);
                self.indexing_progress = Some(IndexingProgressState {
                    path,
                    stage,
                    done,
                    total,
                });
                cx.notify();
            }
            BackendEvent::IndexingFinished {
                path,
                files_indexed,
                content_indexed,
                elapsed_ms,
                detail,
                error,
            } => {
                self.indexing_progress = None;
                let hotkey = self.tray.hotkey_label();
                self.tray.set_indexing(
                    false,
                    format!("MyMagni — {files_indexed} files · Ready ({hotkey})"),
                );
                self.toast_msg = Some(match error {
                    Some(err) => format!("Index failed: {err}"),
                    None => {
                        let name = path
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        match detail {
                            Some(d) => format!("{name}: {d} ({elapsed_ms} ms)"),
                            None => format!(
                                "Indexed {name} ({files_indexed} files, {content_indexed} content docs in {elapsed_ms} ms)"
                            ),
                        }
                    }
                });
                if !self.query_text.trim().is_empty() {
                    self.trigger_search();
                }
                cx.notify();
            }
            BackendEvent::VolumeRemoved { volume_id, error } => {
                self.toast_msg = Some(match error {
                    Some(err) => format!("Remove failed: {err}"),
                    None => format!("Removed indexed source ({volume_id})"),
                });
                if !self.query_text.trim().is_empty() || self.active_filter_count() > 0 {
                    self.trigger_search();
                }
                cx.notify();
            }
            BackendEvent::LiveChangesApplied { changes } => {
                self.toast_msg = Some(format!(
                    "Auto-updated {changes} file change{}",
                    if changes == 1 { "" } else { "s" }
                ));
                if !self.query_text.trim().is_empty() || self.active_filter_count() > 0 {
                    self.trigger_search();
                }
                cx.notify();
            }
            BackendEvent::Status {
                daemon_connected,
                index,
                volumes,
                active_watchers,
            } => {
                self.daemon_connected = daemon_connected;
                let empty_index = index.total_files == 0 && volumes.is_empty();
                let now_ms = Utc::now().timestamp_millis();
                // Only auto-sync stale volumes (>1 hour since last full sync) on startup;
                // recent volumes rely on instant persisted snapshots + live ReadDirectoryChangesW watchers.
                const STALE_SYNC_MS: i64 = 60 * 60 * 1000;
                let has_stale_online = volumes
                    .iter()
                    .any(|v| v.online && now_ms.saturating_sub(v.last_indexed_ms) > STALE_SYNC_MS);
                let total_files = index.total_files;
                self.status = Some(index);
                self.volumes = volumes;
                self.active_watchers = active_watchers;
                let hotkey = self.tray.hotkey_label();
                self.tray.set_idle_tooltip(format!(
                    "MyMagni — {total_files} files · Live watching ({hotkey})"
                ));

                if empty_index && !self.auto_bootstrap_done && self.indexing_progress.is_none() {
                    self.auto_bootstrap_done = true;
                    self.startup_sync_done = true;
                    if let Some(default_root) = pick_bootstrap_folder() {
                        self.backend.index_path(default_root);
                    }
                } else if !empty_index
                    && has_stale_online
                    && !self.startup_sync_done
                    && self.indexing_progress.is_none()
                {
                    self.startup_sync_done = true;
                    self.backend.sync_all_online();
                } else if !empty_index {
                    self.startup_sync_done = true;
                }
                cx.notify();
            }
        }
    }

    fn active_filter_count(&self) -> usize {
        let mut n = 0;
        if self.file_category != FileCategory::All || self.folders_only {
            n += 1;
        }
        if self.date_preset != DatePreset::Any {
            n += 1;
        }
        if self.size_preset != SizePreset::Any {
            n += 1;
        }
        if self.sort_order != SortOrder::Relevance {
            n += 1;
        }
        if self.case_sensitive {
            n += 1;
        }
        if self.online_only {
            n += 1;
        }
        n
    }

    fn build_query(&self) -> Query {
        let raw = self.query_text.trim();
        let has_ui_filters = self.file_category != FileCategory::All
            || self.folders_only
            || self.date_preset != DatePreset::Any
            || self.size_preset != SizePreset::Any
            || self.sort_order != SortOrder::Relevance;

        // When no text terms are typed but filters are active (e.g. "Docs from Past 7d" or ">100 MB"),
        // run a fast Tier 1 file-metadata query so users can browse filtered files directly!
        let effective_mode = if raw.is_empty() && has_ui_filters {
            QueryMode::Filename
        } else {
            self.mode
        };

        let mut q =
            if effective_mode == QueryMode::Regex && !raw.contains("re:") && !raw.is_empty() {
                let mut parsed = Query::parse_with_mode("", QueryMode::Regex);
                parsed.raw = raw.to_string();
                parsed.regex_patterns.push(raw.to_string());
                parsed
            } else {
                Query::parse_with_mode(raw, effective_mode)
            };

        // Merge UI filter bar selections without overriding explicit typed tokens.
        if self.folders_only {
            q.type_filter = TypeFilter::DirsOnly;
        } else if self.file_category != FileCategory::All && q.category == FileCategory::All {
            q.category = self.file_category;
            if q.type_filter == TypeFilter::All {
                q.type_filter = TypeFilter::FilesOnly;
            }
        }

        let (after_ms, before_ms) = self.date_preset.bounds_ms();
        if q.modified_after_ms.is_none() {
            q.modified_after_ms = after_ms;
        }
        if q.modified_before_ms.is_none() {
            q.modified_before_ms = before_ms;
        }

        if q.size_constraints.is_empty() {
            q.size_constraints.extend(self.size_preset.constraints());
            if self.size_preset != SizePreset::Any && q.type_filter == TypeFilter::All {
                q.type_filter = TypeFilter::FilesOnly;
            }
        }

        if q.sort_order == SortOrder::Relevance {
            q.sort_order = self.sort_order;
        }
        if self.case_sensitive {
            q.case_sensitive = true;
        }

        q.limit = 200;
        q.before_context = self.context_lines;
        q.after_context = self.context_lines;
        q.max_matches_per_file = 8;
        if self.online_only {
            q.online_filter = OnlineFilter::OnlineOnly;
        }
        q
    }

    fn trigger_search(&mut self) {
        let q = self.build_query();
        let has_query = !self.query_text.trim().is_empty()
            || q.has_filters()
            || self.sort_order != SortOrder::Relevance;
        if !has_query {
            self.is_searching = false;
            self.hits.clear();
            self.selected_idx = 0;
            self.total_candidates = 0;
            self.last_elapsed_us = 0;
            self.preview_path = None;
            self.preview_lines.clear();
            self.preview_note = None;
            return;
        }
        self.is_searching = true;
        self.last_search_gen = self.backend.submit_search(q);
    }

    fn request_selected_preview(&mut self) {
        let Some(hit) = self.hits.get(self.selected_idx) else {
            self.preview_path = None;
            self.preview_lines.clear();
            self.preview_note = None;
            return;
        };
        if !hit.context_hunks.is_empty() {
            self.preview_path = Some(hit.full_path.clone());
            self.preview_lines.clear();
            self.preview_note = None;
            return;
        }
        self.last_preview_gen = self
            .backend
            .request_preview(hit.full_path.clone(), hit.online);
    }

    fn select_index(&mut self, idx: usize, cx: &mut Context<Self>) {
        if self.hits.is_empty() {
            return;
        }
        let clamped = idx.min(self.hits.len() - 1);
        if clamped != self.selected_idx {
            self.selected_idx = clamped;
            self.list_scroll
                .scroll_to_item(clamped, ScrollStrategy::Center);
            self.request_selected_preview();
            cx.notify();
        }
    }

    fn prompt_index_folder(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Select folder or drive to index".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(path) = paths.into_iter().next() {
                    let _ = this.update(cx, |view, cx| {
                        view.backend.index_path(path);
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn cycle_mode(&mut self, cx: &mut Context<Self>) {
        self.mode = match self.mode {
            QueryMode::Content => QueryMode::Regex,
            QueryMode::Regex => QueryMode::Filename,
            QueryMode::Filename | QueryMode::Hybrid => QueryMode::Content,
        };
        self.trigger_search();
        cx.notify();
    }

    fn set_mode(&mut self, mode: QueryMode, cx: &mut Context<Self>) {
        if self.mode != mode {
            self.mode = mode;
            self.trigger_search();
            cx.notify();
        }
    }

    fn toggle_online_only(&mut self, cx: &mut Context<Self>) {
        self.online_only = !self.online_only;
        self.trigger_search();
        cx.notify();
    }

    fn toggle_dropdown(&mut self, which: ActiveDropdown, cx: &mut Context<Self>) {
        self.open_dropdown = if self.open_dropdown == Some(which) {
            None
        } else {
            Some(which)
        };
        cx.notify();
    }

    fn close_dropdown(&mut self, cx: &mut Context<Self>) {
        if self.open_dropdown.is_some() {
            self.open_dropdown = None;
            cx.notify();
        }
    }

    fn toggle_filters_bar(&mut self, cx: &mut Context<Self>) {
        self.show_filters = !self.show_filters;
        self.open_dropdown = None;
        cx.notify();
    }

    fn set_category(&mut self, cat: FileCategory, cx: &mut Context<Self>) {
        self.folders_only = false;
        self.file_category = cat;
        self.open_dropdown = None;
        self.trigger_search();
        cx.notify();
    }

    fn set_folders_only(&mut self, cx: &mut Context<Self>) {
        self.folders_only = true;
        self.file_category = FileCategory::All;
        self.open_dropdown = None;
        self.trigger_search();
        cx.notify();
    }

    fn set_date_preset(&mut self, preset: DatePreset, cx: &mut Context<Self>) {
        self.date_preset = preset;
        self.open_dropdown = None;
        self.trigger_search();
        cx.notify();
    }

    fn set_size_preset(&mut self, preset: SizePreset, cx: &mut Context<Self>) {
        self.size_preset = preset;
        self.open_dropdown = None;
        self.trigger_search();
        cx.notify();
    }

    fn set_sort_order(&mut self, order: SortOrder, cx: &mut Context<Self>) {
        self.sort_order = order;
        self.open_dropdown = None;
        self.trigger_search();
        cx.notify();
    }

    fn set_context_lines(&mut self, lines: usize, cx: &mut Context<Self>) {
        self.context_lines = lines;
        self.open_dropdown = None;
        self.trigger_search();
        cx.notify();
    }

    fn toggle_case_sensitive(&mut self, cx: &mut Context<Self>) {
        self.case_sensitive = !self.case_sensitive;
        self.open_dropdown = None;
        self.trigger_search();
        cx.notify();
    }

    fn reset_filters(&mut self, cx: &mut Context<Self>) {
        self.file_category = FileCategory::All;
        self.folders_only = false;
        self.date_preset = DatePreset::Any;
        self.size_preset = SizePreset::Any;
        self.sort_order = SortOrder::Relevance;
        self.case_sensitive = false;
        self.online_only = false;
        self.open_dropdown = None;
        self.trigger_search();
        cx.notify();
    }

    fn copy_selected_path(&mut self, cx: &mut Context<Self>) {
        if let Some(hit) = self.hits.get(self.selected_idx) {
            let path = hit.full_path.clone();
            cx.write_to_clipboard(ClipboardItem::new_string(path.clone()));
            self.toast_msg = Some(format!("Copied: {path}"));
            cx.notify();
        }
    }

    fn delete_range(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        if range.start >= range.end || range.end > self.query_text.len() {
            return;
        }
        self.query_text.replace_range(range.clone(), "");
        self.selected_range = range.start..range.start;
        self.selection_reversed = false;
        self.marked_range = None;
        self.trigger_search();
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.is_some() {
            return;
        }

        let ks = &event.keystroke;
        let ctrl = ks.modifiers.control || ks.modifiers.platform;
        let shift = ks.modifiers.shift;
        self.toast_msg = None;

        match ks.key.as_str() {
            "down" => {
                if !self.hits.is_empty() && self.selected_idx + 1 < self.hits.len() {
                    self.select_index(self.selected_idx + 1, cx);
                }
            }
            "up" => {
                if self.selected_idx > 0 {
                    self.select_index(self.selected_idx - 1, cx);
                }
            }
            "tab" => {
                self.cycle_mode(cx);
            }
            "enter" => {
                if let Some(hit) = self.hits.get(self.selected_idx) {
                    if ctrl {
                        reveal_in_file_manager(&hit.full_path);
                    } else if hit.online {
                        open_path_default(&hit.full_path);
                    } else {
                        self.toast_msg = Some("Drive is offline — cannot open file.".into());
                        cx.notify();
                    }
                }
            }
            "escape" => {
                if self.show_about_modal {
                    self.close_about_modal(cx);
                } else if self.open_dropdown.is_some() {
                    self.close_dropdown(cx);
                } else if !self.query_text.is_empty() {
                    self.clear_query(window, cx);
                } else {
                    // Hide cleanly to the system tray (live watchers stay active!)
                    self.tray.hide_app_window();
                }
            }
            "q" if ctrl => {
                self.quit_app(cx);
            }
            "backspace" => {
                if !self.selected_range.is_empty() {
                    self.delete_range(self.selected_range.clone(), cx);
                } else {
                    let cursor = self.cursor_offset();
                    if cursor > 0 {
                        let start = if ctrl {
                            let before = &self.query_text[..cursor];
                            let trimmed_end = before.trim_end().len();
                            before[..trimmed_end]
                                .rfind(char::is_whitespace)
                                .map(|i| i + 1)
                                .unwrap_or(0)
                        } else {
                            prev_char_boundary(&self.query_text, cursor)
                        };
                        self.delete_range(start..cursor, cx);
                    }
                }
            }
            "delete" => {
                if !self.selected_range.is_empty() {
                    self.delete_range(self.selected_range.clone(), cx);
                } else {
                    let cursor = self.cursor_offset();
                    if cursor < self.query_text.len() {
                        let end = next_char_boundary(&self.query_text, cursor);
                        self.delete_range(cursor..end, cx);
                    }
                }
            }
            "left" => {
                if shift {
                    let prev = prev_char_boundary(&self.query_text, self.cursor_offset());
                    self.select_to(prev, cx);
                } else if self.selected_range.is_empty() {
                    let prev = prev_char_boundary(&self.query_text, self.cursor_offset());
                    self.move_cursor_to(prev, cx);
                } else {
                    self.move_cursor_to(self.selected_range.start, cx);
                }
            }
            "right" => {
                if shift {
                    let next = next_char_boundary(&self.query_text, self.cursor_offset());
                    self.select_to(next, cx);
                } else if self.selected_range.is_empty() {
                    let next = next_char_boundary(&self.query_text, self.cursor_offset());
                    self.move_cursor_to(next, cx);
                } else {
                    self.move_cursor_to(self.selected_range.end, cx);
                }
            }
            "home" => {
                if shift {
                    self.select_to(0, cx);
                } else {
                    self.move_cursor_to(0, cx);
                }
            }
            "end" => {
                let end = self.query_text.len();
                if shift {
                    self.select_to(end, cx);
                } else {
                    self.move_cursor_to(end, cx);
                }
            }
            "a" if ctrl => {
                self.selected_range = 0..self.query_text.len();
                self.selection_reversed = false;
                cx.notify();
            }
            "v" if ctrl => {
                if let Some(item) = cx.read_from_clipboard() {
                    if let Some(pasted) = item.text() {
                        let clean = pasted.replace(['\r', '\n'], " ");
                        self.replace_text_in_range(None, &clean, window, cx);
                    }
                }
            }
            "x" if ctrl => {
                if !self.selected_range.is_empty() {
                    let text = self.query_text[self.selected_range.clone()].to_string();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    self.delete_range(self.selected_range.clone(), cx);
                }
            }
            "c" if ctrl && shift => {
                self.copy_selected_path(cx);
            }
            "c" if ctrl => {
                if !self.selected_range.is_empty() {
                    let text = self.query_text[self.selected_range.clone()].to_string();
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                } else {
                    self.copy_selected_path(cx);
                }
            }
            "c" if ks.modifiers.alt => {
                self.copy_selected_path(cx);
            }
            "o" if ctrl => {
                self.toggle_online_only(cx);
            }
            "u" if ctrl => {
                self.clear_query(window, cx);
            }
            _ => {}
        }
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mode_btn = |id: &'static str, label: &'static str, target: QueryMode, color: u32| {
            let active = self.mode == target;
            div()
                .id(id)
                .px_2p5()
                .py_1()
                .rounded_md()
                .text_xs()
                .cursor_pointer()
                .bg(if active { rgb(color) } else { rgb(BG_INPUT) })
                .text_color(if active {
                    rgb(0xFFFFFF)
                } else {
                    rgb(TEXT_SECONDARY)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_mode(target, cx);
                }))
                .child(label)
        };

        let has_query = !self.query_text.is_empty();
        let active_filters = self.active_filter_count();
        let folder_count = self.volumes.len();
        let idx_btn_label = match &self.indexing_progress {
            Some(p) if p.total > 0 => {
                let pct = ((p.done * 100) / p.total.max(1)).min(100);
                format!("Indexing {pct}%")
            }
            Some(_) => "Syncing...".to_string(),
            None if folder_count > 0 => format!("Folders ({folder_count})"),
            None => "Folders".to_string(),
        };
        let is_indexing = self.indexing_progress.is_some();
        let folders_open = self.open_dropdown == Some(ActiveDropdown::Folders);

        div()
            .flex()
            .items_center()
            .gap_2p5()
            .px_4()
            .py_2p5()
            .bg(rgb(BG_PANEL))
            .border_b_1()
            .border_color(rgb(BORDER_SUBTLE))
            // Item 2: Brand logo (click opens About & Third-Party Notices)
            .child(
                div()
                    .id("btn-logo-about")
                    .flex_shrink_0()
                    .size(px(34.0))
                    .rounded_md()
                    .overflow_hidden()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_about_modal(cx);
                    }))
                    .child(img(self.logo_image.clone()).size(px(34.0))),
            )
            // Native IME-enabled Search Input Box with left Search SVG, right Searching Spinner SVG, and right Clear X SVG
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .h(px(36.0))
                    .px_2p5()
                    .rounded_md()
                    .bg(rgb(BG_INPUT))
                    .border_1()
                    .border_color(if self.is_searching {
                        rgb(ACCENT_AMBER)
                    } else {
                        rgb(ACCENT_BLUE)
                    })
                    .text_sm()
                    .text_color(rgb(TEXT_PRIMARY))
                    // Left search icon (or searching spinner)
                    .child(
                        svg()
                            .path("icons/search.svg")
                            .size(px(15.0))
                            .flex_shrink_0()
                            .text_color(rgb(TEXT_MUTED)),
                    )
                    // Text input region
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .items_center()
                            .cursor(CursorStyle::IBeam)
                            .overflow_hidden()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(Self::on_input_mouse_down),
                            )
                            .child(SearchInputElement { view: cx.entity() }),
                    )
                    // Item 5: Live "Searching..." animated SVG spinner inside textbox
                    .when(self.is_searching, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_1()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(0x2A2417))
                                .child(
                                    svg()
                                        .path("icons/spinner.svg")
                                        .size(px(13.0))
                                        .text_color(rgb(ACCENT_AMBER))
                                        .with_transformation(Transformation::rotate(percentage(
                                            self.spinner_phase,
                                        ))),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(ACCENT_AMBER))
                                        .child("Searching"),
                                ),
                        )
                    })
                    // Item 3: Crisp SVG "X" clear button inside textbox
                    .when(has_query, |el| {
                        el.child(
                            div()
                                .id("btn-clear-query")
                                .flex_shrink_0()
                                .size(px(22.0))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .text_color(rgb(TEXT_SECONDARY))
                                .hover(|s| s.bg(rgb(0x2D3548)).text_color(rgb(TEXT_PRIMARY)))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_query(window, cx);
                                }))
                                .child(
                                    svg()
                                        .path("icons/close.svg")
                                        .size(px(13.0))
                                        .text_color(rgb(TEXT_SECONDARY)),
                                ),
                        )
                    }),
            )
            // Mode selector pills
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(mode_btn("mode-content", "Content", QueryMode::Content, ACCENT_BLUE))
                    .child(mode_btn("mode-regex", "Regex", QueryMode::Regex, ACCENT_VIOLET))
                    .child(mode_btn("mode-files", "Files", QueryMode::Filename, ACCENT_EMERALD)),
            )
            // Collapsible Filters toggle pill with active count badge
            .child(
                div()
                    .id("btn-toggle-filters")
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .bg(if self.show_filters || active_filters > 0 {
                        rgb(0x1E2A42)
                    } else {
                        rgb(BG_INPUT)
                    })
                    .border_1()
                    .border_color(if active_filters > 0 {
                        rgb(ACCENT_BLUE)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .hover(|s| s.border_color(rgb(ACCENT_BLUE)))
                    .text_xs()
                    .text_color(if active_filters > 0 {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_SECONDARY)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_filters_bar(cx)))
                    .child(
                        svg()
                            .path("icons/filter.svg")
                            .size(px(13.0))
                            .text_color(if active_filters > 0 {
                                rgb(ACCENT_BLUE)
                            } else {
                                rgb(TEXT_SECONDARY)
                            }),
                    )
                    .child(if active_filters > 0 {
                        format!("Filters · {active_filters}")
                    } else {
                        "Filters".to_string()
                    }),
            )
            // Indexed Folders & Drives manager button + floating popover panel
            .child(
                div()
                    .id("btn-index-folder")
                    .relative()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .bg(if is_indexing {
                        rgb(0x2D2616)
                    } else if folders_open {
                        rgb(0x1E2E4A)
                    } else {
                        rgb(0x1E293B)
                    })
                    .border_1()
                    .border_color(if is_indexing {
                        rgb(ACCENT_AMBER)
                    } else if folders_open {
                        rgb(ACCENT_BLUE)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .hover(|s| s.border_color(rgb(ACCENT_BLUE)))
                    .text_xs()
                    .text_color(if is_indexing {
                        rgb(ACCENT_AMBER)
                    } else {
                        rgb(TEXT_PRIMARY)
                    })
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_dropdown(ActiveDropdown::Folders, cx);
                    }))
                    .child(if is_indexing {
                        svg()
                            .path("icons/spinner.svg")
                            .size(px(13.0))
                            .text_color(rgb(ACCENT_AMBER))
                            .with_transformation(Transformation::rotate(percentage(
                                self.spinner_phase,
                            )))
                            .into_any_element()
                    } else {
                        svg()
                            .path("icons/folder-plus.svg")
                            .size(px(14.0))
                            .text_color(rgb(ACCENT_BLUE))
                            .into_any_element()
                    })
                    .child(idx_btn_label)
                    .child(
                        svg()
                            .path("icons/chevron-down.svg")
                            .size(px(12.0))
                            .text_color(rgb(TEXT_MUTED)),
                    )
                    .children(if folders_open {
                        Some(self.render_folders_panel(cx))
                    } else {
                        None
                    }),
            )
            // About / License / Third-Party Notices button
            .child(
                div()
                    .id("btn-about")
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(if self.show_about_modal {
                        rgb(0x1E2E4A)
                    } else {
                        rgb(BG_INPUT)
                    })
                    .border_1()
                    .border_color(if self.show_about_modal {
                        rgb(ACCENT_BLUE)
                    } else {
                        rgb(BORDER_SUBTLE)
                    })
                    .hover(|s| s.border_color(rgb(ACCENT_BLUE)))
                    .text_xs()
                    .text_color(if self.show_about_modal {
                        rgb(TEXT_PRIMARY)
                    } else {
                        rgb(TEXT_SECONDARY)
                    })
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_about_modal(cx);
                    }))
                    .child(
                        svg()
                            .path("icons/info.svg")
                            .size(px(14.0))
                            .text_color(if self.show_about_modal {
                                rgb(ACCENT_BLUE)
                            } else {
                                rgb(TEXT_SECONDARY)
                            }),
                    )
                    .child("About"),
            )
    }

    fn render_about_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_license = self.about_tab == AboutTab::License;
        let tpn_lines = Arc::clone(&self.tpn_lines);
        let tpn_count = tpn_lines.len();

        deferred(
            div()
                .id("about-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x05070DC8))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.close_about_modal(cx);
                }))
                .child(
                    div()
                        .id("about-modal-card")
                        .w(px(640.0))
                        .max_w(px(680.0))
                        .p_5()
                        .rounded_lg()
                        .bg(rgb(BG_PANEL))
                        .border_1()
                        .border_color(rgb(0x343B52))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .on_click(|_, _, cx| {
                            cx.stop_propagation();
                        })
                        // Header row: Logo + Title + Version pill + Close X
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2p5()
                                        .child(
                                            div()
                                                .size(px(36.0))
                                                .rounded_md()
                                                .overflow_hidden()
                                                .child(img(self.logo_image.clone()).size(px(36.0))),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            div()
                                                                .text_base()
                                                                .text_color(rgb(TEXT_PRIMARY))
                                                                .child("MyMagni"),
                                                        )
                                                        .child(
                                                            div()
                                                                .px_2()
                                                                .py_0p5()
                                                                .rounded_full()
                                                                .bg(rgb(0x1B263B))
                                                                .border_1()
                                                                .border_color(rgb(0x2F4670))
                                                                .text_xs()
                                                                .text_color(rgb(ACCENT_BLUE))
                                                                .child(format!("v{APP_VERSION}")),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(TEXT_SECONDARY))
                                                        .child(format!(
                                                            "Author: {APP_AUTHOR} · License: MIT · Pure Rust + GPUI"
                                                        )),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("btn-about-close-x")
                                        .size(px(26.0))
                                        .rounded_md()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0x252D40)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_about_modal(cx);
                                        }))
                                        .child(
                                            svg()
                                                .path("icons/close.svg")
                                                .size(px(14.0))
                                                .text_color(rgb(TEXT_SECONDARY)),
                                        ),
                                ),
                        )
                        // Tab switcher: License | Third-Party Notices
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .id("about-tab-license")
                                        .px_3()
                                        .py_1()
                                        .rounded_md()
                                        .text_xs()
                                        .cursor_pointer()
                                        .bg(if is_license {
                                            rgb(ACCENT_BLUE)
                                        } else {
                                            rgb(BG_INPUT)
                                        })
                                        .border_1()
                                        .border_color(if is_license {
                                            rgb(ACCENT_BLUE)
                                        } else {
                                            rgb(BORDER_SUBTLE)
                                        })
                                        .text_color(if is_license {
                                            rgb(0xFFFFFF)
                                        } else {
                                            rgb(TEXT_SECONDARY)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.about_tab = AboutTab::License;
                                            cx.notify();
                                        }))
                                        .child("License"),
                                )
                                .child(
                                    div()
                                        .id("about-tab-tpn")
                                        .px_3()
                                        .py_1()
                                        .rounded_md()
                                        .text_xs()
                                        .cursor_pointer()
                                        .bg(if !is_license {
                                            rgb(ACCENT_BLUE)
                                        } else {
                                            rgb(BG_INPUT)
                                        })
                                        .border_1()
                                        .border_color(if !is_license {
                                            rgb(ACCENT_BLUE)
                                        } else {
                                            rgb(BORDER_SUBTLE)
                                        })
                                        .text_color(if !is_license {
                                            rgb(0xFFFFFF)
                                        } else {
                                            rgb(TEXT_SECONDARY)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.about_tab = AboutTab::ThirdPartyNotices;
                                            cx.notify();
                                        }))
                                        .child("Third-Party Notices"),
                                ),
                        )
                        // Scrollable content body
                        .child(
                            div()
                                .w_full()
                                .h(px(330.0))
                                .rounded_md()
                                .bg(rgb(BG_SNIPPET))
                                .border_1()
                                .border_color(rgb(BORDER_SUBTLE))
                                .p_3()
                                .overflow_hidden()
                                .child(if is_license {
                                    div()
                                        .id("about-license-scroll")
                                        .size_full()
                                        .overflow_y_scroll()
                                        .text_xs()
                                        .line_height(px(18.0))
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .child(LICENSE_TEXT)
                                        .into_any_element()
                                } else {
                                    uniform_list(
                                        "about-tpn-list",
                                        tpn_count,
                                        move |range, _window, _cx| {
                                            range
                                                .map(|ix| {
                                                    let line = tpn_lines
                                                        .get(ix)
                                                        .map(String::as_str)
                                                        .unwrap_or("");
                                                    let color = if line.starts_with("1. ")
                                                        || line.starts_with("2. ")
                                                        || line.starts_with("MyMagni")
                                                    {
                                                        rgb(ACCENT_BLUE)
                                                    } else if line.starts_with("- ") {
                                                        rgb(TEXT_PRIMARY)
                                                    } else if line.starts_with("---")
                                                        || line.starts_with("===")
                                                    {
                                                        rgb(0x3B455E)
                                                    } else {
                                                        rgb(TEXT_SECONDARY)
                                                    };
                                                    div()
                                                        .w(px(572.0))
                                                        .h(px(18.0))
                                                        .text_xs()
                                                        .line_height(px(18.0))
                                                        .text_color(color)
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .child(line.to_string())
                                                })
                                                .collect()
                                        },
                                    )
                                    .track_scroll(self.tpn_scroll.clone())
                                    .size_full()
                                    .into_any_element()
                                }),
                        )
                        // Footer actions: Copy + Close
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .id("btn-about-copy")
                                        .px_3()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(BG_INPUT))
                                        .border_1()
                                        .border_color(rgb(BORDER_SUBTLE))
                                        .hover(|s| s.border_color(rgb(ACCENT_BLUE)))
                                        .text_xs()
                                        .text_color(rgb(TEXT_PRIMARY))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if is_license {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    LICENSE_TEXT.to_string(),
                                                ));
                                                this.toast_msg =
                                                    Some("Copied MIT License to clipboard".into());
                                            } else {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    THIRD_PARTY_NOTICES_TEXT.to_string(),
                                                ));
                                                this.toast_msg = Some(
                                                    "Copied Third-Party Notices to clipboard"
                                                        .into(),
                                                );
                                            }
                                            cx.notify();
                                        }))
                                        .child(if is_license {
                                            "Copy License"
                                        } else {
                                            "Copy Third-Party Notices"
                                        }),
                                )
                                .child(
                                    div()
                                        .id("btn-about-close")
                                        .px_3p5()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(ACCENT_BLUE))
                                        .text_xs()
                                        .text_color(rgb(0xFFFFFF))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_about_modal(cx);
                                        }))
                                        .child("Close"),
                                ),
                        ),
                ),
        )
    }

    fn render_dropdown_menu(
        &self,
        id: &'static str,
        width: f32,
        items: Vec<gpui::AnyElement>,
    ) -> impl IntoElement {
        deferred(
            anchored()
                .snap_to_window_with_margin(px(8.0))
                .offset(point(px(0.0), px(28.0)))
                .child(
                    div()
                        .id(id)
                        .w(px(width))
                        .py_1()
                        .rounded_md()
                        .bg(rgb(0x181D29))
                        .border_1()
                        .border_color(rgb(0x323B52))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .children(items),
                ),
        )
        .with_priority(10)
    }

    fn render_menu_option(
        id: &'static str,
        label: impl Into<SharedString>,
        selected: bool,
        on_pick: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let label = label.into();
        div()
            .id(id)
            .px_2p5()
            .py_1p5()
            .mx_1()
            .rounded_sm()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .text_xs()
            .cursor_pointer()
            .bg(if selected {
                rgb(0x1E2E4A)
            } else {
                rgb(0x181D29)
            })
            .text_color(if selected {
                rgb(TEXT_PRIMARY)
            } else {
                rgb(TEXT_SECONDARY)
            })
            .hover(|s| s.bg(rgb(0x252E42)).text_color(rgb(TEXT_PRIMARY)))
            .on_click(cx.listener(on_pick))
            .child(label)
            .when(selected, |el| {
                el.child(
                    svg()
                        .path("icons/check.svg")
                        .size(px(12.0))
                        .flex_shrink_0()
                        .text_color(rgb(ACCENT_BLUE)),
                )
            })
            .into_any_element()
    }

    fn render_dropdown_trigger(
        &self,
        id: &'static str,
        which: ActiveDropdown,
        label: String,
        active: bool,
        accent: u32,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let is_open = self.open_dropdown == Some(which);
        div()
            .id(id)
            .relative()
            .flex()
            .items_center()
            .gap_1p5()
            .px_2p5()
            .py_1()
            .rounded_sm()
            .bg(if is_open || active {
                rgb(0x1E2A42)
            } else {
                rgb(BG_INPUT)
            })
            .border_1()
            .border_color(if is_open || active {
                rgb(accent)
            } else {
                rgb(BORDER_SUBTLE)
            })
            .hover(|s| s.border_color(rgb(accent)))
            .text_xs()
            .text_color(if is_open || active {
                rgb(TEXT_PRIMARY)
            } else {
                rgb(TEXT_SECONDARY)
            })
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_dropdown(which, cx);
            }))
            .child(label)
            .child(
                svg()
                    .path("icons/chevron-down.svg")
                    .size(px(12.0))
                    .flex_shrink_0()
                    .text_color(if is_open || active {
                        rgb(accent)
                    } else {
                        rgb(TEXT_MUTED)
                    }),
            )
    }

    fn render_filter_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.show_filters {
            return None;
        }

        let type_active = self.folders_only || self.file_category != FileCategory::All;
        let type_label = if self.folders_only {
            "Type: Folders".to_string()
        } else {
            format!("Type: {}", self.file_category.label())
        };
        let date_active = self.date_preset != DatePreset::Any;
        let size_active = self.size_preset != SizePreset::Any;
        let sort_active = self.sort_order != SortOrder::Relevance;
        let has_any = self.active_filter_count() > 0;

        // Build dropdown menus only when open
        let type_menu = (self.open_dropdown == Some(ActiveDropdown::Type)).then(|| {
            let items = vec![
                Self::render_menu_option(
                    "opt-type-all",
                    "All Files & Folders",
                    !self.folders_only && self.file_category == FileCategory::All,
                    |this, _, _, cx| this.set_category(FileCategory::All, cx),
                    cx,
                ),
                Self::render_menu_option(
                    "opt-type-code",
                    "Code (.rs, .ts, .py, .go...)",
                    !self.folders_only && self.file_category == FileCategory::Code,
                    |this, _, _, cx| this.set_category(FileCategory::Code, cx),
                    cx,
                ),
                Self::render_menu_option(
                    "opt-type-docs",
                    "Documents (.pdf, .docx, .xlsx, .md)",
                    !self.folders_only && self.file_category == FileCategory::Documents,
                    |this, _, _, cx| this.set_category(FileCategory::Documents, cx),
                    cx,
                ),
                Self::render_menu_option(
                    "opt-type-cfg",
                    "Config (.json, .toml, .yaml, .xml)",
                    !self.folders_only && self.file_category == FileCategory::Config,
                    |this, _, _, cx| this.set_category(FileCategory::Config, cx),
                    cx,
                ),
                Self::render_menu_option(
                    "opt-type-img",
                    "Images (.png, .jpg, .svg, .webp)",
                    !self.folders_only && self.file_category == FileCategory::Images,
                    |this, _, _, cx| this.set_category(FileCategory::Images, cx),
                    cx,
                ),
                Self::render_menu_option(
                    "opt-type-media",
                    "Media (.mp4, .mp3, .wav, .mkv)",
                    !self.folders_only && self.file_category == FileCategory::Media,
                    |this, _, _, cx| this.set_category(FileCategory::Media, cx),
                    cx,
                ),
                Self::render_menu_option(
                    "opt-type-arch",
                    "Archives (.zip, .7z, .tar, .gz)",
                    !self.folders_only && self.file_category == FileCategory::Archives,
                    |this, _, _, cx| this.set_category(FileCategory::Archives, cx),
                    cx,
                ),
                Self::render_menu_option(
                    "opt-type-folders",
                    "Folders Only",
                    self.folders_only,
                    |this, _, _, cx| this.set_folders_only(cx),
                    cx,
                ),
            ];
            self.render_dropdown_menu("menu-type", 240.0, items)
        });

        let date_menu = (self.open_dropdown == Some(ActiveDropdown::Date)).then(|| {
            let ids = [
                "opt-date-any",
                "opt-date-today",
                "opt-date-7d",
                "opt-date-30d",
                "opt-date-1y",
                "opt-date-old",
            ];
            let items = DatePreset::ALL
                .into_iter()
                .zip(ids)
                .map(|(preset, id)| {
                    Self::render_menu_option(
                        id,
                        preset.menu_label(),
                        self.date_preset == preset,
                        move |this, _, _, cx| this.set_date_preset(preset, cx),
                        cx,
                    )
                })
                .collect();
            self.render_dropdown_menu("menu-date", 180.0, items)
        });

        let size_menu = (self.open_dropdown == Some(ActiveDropdown::Size)).then(|| {
            let ids = [
                "opt-size-any",
                "opt-size-tiny",
                "opt-size-small",
                "opt-size-med",
                "opt-size-large",
                "opt-size-huge",
            ];
            let items = SizePreset::ALL
                .into_iter()
                .zip(ids)
                .map(|(preset, id)| {
                    Self::render_menu_option(
                        id,
                        preset.menu_label(),
                        self.size_preset == preset,
                        move |this, _, _, cx| this.set_size_preset(preset, cx),
                        cx,
                    )
                })
                .collect();
            self.render_dropdown_menu("menu-size", 195.0, items)
        });

        let sort_menu = (self.open_dropdown == Some(ActiveDropdown::Sort)).then(|| {
            let options = [
                ("opt-sort-rel", SortOrder::Relevance, "Relevance"),
                ("opt-sort-new", SortOrder::Newest, "Newest Modified"),
                ("opt-sort-old", SortOrder::Oldest, "Oldest Modified"),
                ("opt-sort-big", SortOrder::Largest, "Largest Size"),
                ("opt-sort-small", SortOrder::Smallest, "Smallest Size"),
                ("opt-sort-name", SortOrder::NameAsc, "Name (A–Z)"),
            ];
            let items = options
                .into_iter()
                .map(|(id, order, label)| {
                    Self::render_menu_option(
                        id,
                        label,
                        self.sort_order == order,
                        move |this, _, _, cx| this.set_sort_order(order, cx),
                        cx,
                    )
                })
                .collect();
            self.render_dropdown_menu("menu-sort", 175.0, items)
        });

        Some(
            div()
                .w_full()
                .px_4()
                .py_1p5()
                .bg(rgb(0x12161F))
                .border_b_1()
                .border_color(rgb(BORDER_SUBTLE))
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                // Left group: Filter dropdowns (Type, Date, Size, Sort)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            self.render_dropdown_trigger(
                                "dd-type",
                                ActiveDropdown::Type,
                                type_label,
                                type_active,
                                ACCENT_BLUE,
                                cx,
                            )
                            .children(type_menu),
                        )
                        .child(
                            self.render_dropdown_trigger(
                                "dd-date",
                                ActiveDropdown::Date,
                                self.date_preset.trigger_label().to_string(),
                                date_active,
                                ACCENT_BLUE,
                                cx,
                            )
                            .children(date_menu),
                        )
                        .child(
                            self.render_dropdown_trigger(
                                "dd-size",
                                ActiveDropdown::Size,
                                self.size_preset.trigger_label().to_string(),
                                size_active,
                                ACCENT_BLUE,
                                cx,
                            )
                            .children(size_menu),
                        )
                        .child(
                            self.render_dropdown_trigger(
                                "dd-sort",
                                ActiveDropdown::Sort,
                                format!("Sort: {}", self.sort_order.label()),
                                sort_active,
                                ACCENT_VIOLET,
                                cx,
                            )
                            .children(sort_menu),
                        ),
                )
                // Right group: Match Case, Offline Drives, Reset
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("filter-case")
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .bg(if self.case_sensitive {
                                    rgb(0x1E2E4A)
                                } else {
                                    rgb(BG_INPUT)
                                })
                                .border_1()
                                .border_color(if self.case_sensitive {
                                    rgb(ACCENT_BLUE)
                                } else {
                                    rgb(BORDER_SUBTLE)
                                })
                                .hover(|s| s.border_color(rgb(ACCENT_BLUE)))
                                .text_xs()
                                .text_color(if self.case_sensitive {
                                    rgb(TEXT_PRIMARY)
                                } else {
                                    rgb(TEXT_SECONDARY)
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_case_sensitive(cx)
                                }))
                                .child("Match Case (Aa)"),
                        )
                        .child(
                            div()
                                .id("online-toggle")
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .bg(if self.online_only {
                                    rgb(0x1E3A2F)
                                } else {
                                    rgb(BG_INPUT)
                                })
                                .border_1()
                                .border_color(if self.online_only {
                                    rgb(ACCENT_EMERALD)
                                } else {
                                    rgb(BORDER_SUBTLE)
                                })
                                .hover(|s| s.border_color(rgb(ACCENT_BLUE)))
                                .text_xs()
                                .text_color(if self.online_only {
                                    rgb(ACCENT_EMERALD)
                                } else {
                                    rgb(TEXT_SECONDARY)
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_online_only(cx)
                                }))
                                .child(if self.online_only {
                                    "Offline Drives: Off"
                                } else {
                                    "Offline Drives: On"
                                }),
                        )
                        .when(has_any, |el| {
                            el.child(
                                div()
                                    .id("filter-reset")
                                    .px_2p5()
                                    .py_1()
                                    .rounded_sm()
                                    .bg(rgb(0x3B1D26))
                                    .border_1()
                                    .border_color(rgb(0xEF4444))
                                    .text_xs()
                                    .text_color(rgb(0xFCA5A5))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reset_filters(cx)
                                    }))
                                    .child("Reset"),
                            )
                        }),
                ),
        )
    }

    /// Floating manager listing all indexed folders/drives, live-watch state, re-index, remove, and add.
    fn render_folders_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let is_indexing = self.indexing_progress.is_some();
        let watchers_active = self.active_watchers;

        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        if self.volumes.is_empty() {
            rows.push(
                div()
                    .px_3()
                    .py_4()
                    .text_xs()
                    .text_color(rgb(TEXT_MUTED))
                    .child("No folders or drives indexed yet. Click \"+ Add Folder\" to begin.")
                    .into_any_element(),
            );
        } else {
            for (idx, vol) in self.volumes.iter().enumerate() {
                let vid_remove = vol.id.clone();
                let path_reindex = vol.mount_point.clone();
                let online = vol.online;
                let path_str = vol.last_mount_point.display().to_string();
                let synced_str = format_datetime_short(vol.last_indexed_ms);
                let stats_line = if synced_str.is_empty() {
                    format!("{} files · {}", vol.indexed_files, vol.filesystem)
                } else {
                    format!(
                        "{} files · {} · Synced {}",
                        vol.indexed_files, vol.filesystem, synced_str
                    )
                };

                rows.push(
                    div()
                        .id(("vol-row", idx))
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(rgb(0x22293A))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_0p5()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .size(px(7.0))
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .bg(if online {
                                                    rgb(ACCENT_EMERALD)
                                                } else {
                                                    rgb(ACCENT_AMBER)
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(TEXT_PRIMARY))
                                                .truncate()
                                                .child(vol.display_name()),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(if online {
                                                    rgb(0x163329)
                                                } else {
                                                    rgb(0x3B2F14)
                                                })
                                                .text_xs()
                                                .line_height(px(12.0))
                                                .text_color(if online {
                                                    rgb(ACCENT_EMERALD)
                                                } else {
                                                    rgb(ACCENT_AMBER)
                                                })
                                                .child(if online {
                                                    "Auto-Watch"
                                                } else {
                                                    "Offline"
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(TEXT_SECONDARY))
                                        .truncate()
                                        .child(path_str),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(TEXT_MUTED))
                                        .child(stats_line),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_1()
                                .when_some(path_reindex, |el, mp| {
                                    el.child(
                                        div()
                                            .id(("vol-sync", idx))
                                            .px_2()
                                            .py_1()
                                            .rounded_sm()
                                            .bg(rgb(BG_INPUT))
                                            .border_1()
                                            .border_color(rgb(BORDER_SUBTLE))
                                            .hover(|s| {
                                                s.border_color(rgb(ACCENT_BLUE))
                                                    .text_color(rgb(TEXT_PRIMARY))
                                            })
                                            .text_xs()
                                            .text_color(rgb(TEXT_SECONDARY))
                                            .whitespace_nowrap()
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_dropdown = None;
                                                this.backend.index_path(mp.clone());
                                                cx.notify();
                                            }))
                                            .child("Re-index"),
                                    )
                                })
                                .child(
                                    div()
                                        .id(("vol-remove", idx))
                                        .px_2()
                                        .py_1()
                                        .rounded_sm()
                                        .bg(rgb(0x2C1820))
                                        .border_1()
                                        .border_color(rgb(0x7F1D1D))
                                        .hover(|s| s.border_color(rgb(0xEF4444)))
                                        .text_xs()
                                        .text_color(rgb(0xFCA5A5))
                                        .whitespace_nowrap()
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.backend.remove_volume(vid_remove.clone());
                                            cx.notify();
                                        }))
                                        .child("Remove"),
                                ),
                        )
                        .into_any_element(),
                );
            }
        }

        deferred(
            anchored()
                .snap_to_window_with_margin(px(12.0))
                .offset(point(px(0.0), px(32.0)))
                .child(
                    div()
                        .id("folders-manager-panel")
                        .w(px(560.0))
                        .rounded_md()
                        .bg(rgb(0x181D29))
                        .border_1()
                        .border_color(rgb(0x323B52))
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        // Header
                        .child(
                            div()
                                .px_3()
                                .py_2p5()
                                .bg(rgb(0x131822))
                                .border_b_1()
                                .border_color(rgb(BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(TEXT_PRIMARY))
                                                .truncate()
                                                .child("Indexed Folders & Drives"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(TEXT_MUTED))
                                                .truncate()
                                                .child(format!(
                                                    "Watching {watchers_active} active source(s) · live diff enabled"
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .id("panel-sync-all")
                                                .flex_shrink_0()
                                                .px_2p5()
                                                .py_1()
                                                .rounded_sm()
                                                .bg(rgb(BG_INPUT))
                                                .border_1()
                                                .border_color(rgb(BORDER_SUBTLE))
                                                .hover(|s| s.border_color(rgb(ACCENT_BLUE)))
                                                .text_xs()
                                                .text_color(rgb(TEXT_SECONDARY))
                                                .whitespace_nowrap()
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.open_dropdown = None;
                                                    this.backend.sync_all_online();
                                                    cx.notify();
                                                }))
                                                .child(if is_indexing {
                                                    "Syncing..."
                                                } else {
                                                    "Sync All"
                                                }),
                                        )
                                        .child(
                                            div()
                                                .id("panel-add-folder")
                                                .flex_shrink_0()
                                                .px_2p5()
                                                .py_1()
                                                .rounded_sm()
                                                .bg(rgb(ACCENT_BLUE))
                                                .text_xs()
                                                .text_color(rgb(0xFFFFFF))
                                                .whitespace_nowrap()
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.open_dropdown = None;
                                                    this.prompt_index_folder(cx);
                                                }))
                                                .child("+ Add Folder"),
                                        ),
                                ),
                        )
                        // Scrollable folder rows
                        .child(
                            div()
                                .id("folders-list-scroll")
                                .max_h(px(340.0))
                                .overflow_y_scroll()
                                .flex()
                                .flex_col()
                                .children(rows),
                        ),
                ),
        )
        .with_priority(20)
    }

    /// Preview display dropdown for surrounding context lines (belongs to Preview display, not Filters).
    fn render_context_display_dropdown(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let label = match self.context_lines {
            0 => "Display: Match only".to_string(),
            1 => "Display: ±1 line".to_string(),
            n => format!("Display: ±{n} lines"),
        };

        let menu = (self.open_dropdown == Some(ActiveDropdown::Context)).then(|| {
            let options = [
                ("opt-ctx-0", 0usize, "Match line only (±0)"),
                ("opt-ctx-1", 1usize, "±1 surrounding line"),
                ("opt-ctx-2", 2usize, "±2 surrounding lines"),
                ("opt-ctx-4", 4usize, "±4 surrounding lines"),
                ("opt-ctx-8", 8usize, "±8 surrounding lines"),
            ];
            let items = options
                .into_iter()
                .map(|(id, n, text)| {
                    Self::render_menu_option(
                        id,
                        text,
                        self.context_lines == n,
                        move |this, _, _, cx| this.set_context_lines(n, cx),
                        cx,
                    )
                })
                .collect();
            self.render_dropdown_menu("menu-context", 185.0, items)
        });

        self.render_dropdown_trigger(
            "dd-context",
            ActiveDropdown::Context,
            label,
            false,
            ACCENT_BLUE,
            cx,
        )
        .children(menu)
    }

    /// Item 7: Live progress bar banner rendered directly under the top bar while indexing a folder/drive.
    fn render_indexing_progress_bar(&self) -> Option<impl IntoElement> {
        let prog = self.indexing_progress.as_ref()?;
        let folder_name = prog
            .path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| prog.path.display().to_string());

        let (pct_frac, detail) = if prog.total > 0 {
            let frac = (prog.done as f32 / prog.total as f32).clamp(0.02, 1.0);
            let pct = (frac * 100.0).round() as u64;
            (
                frac,
                format!(
                    "{} — {} ({} / {} · {}%)",
                    folder_name, prog.stage, prog.done, prog.total, pct
                ),
            )
        } else {
            // Smooth indeterminate pulse width while initial directory scan runs
            let pulse = 0.25 + 0.35 * ((self.spinner_phase * std::f32::consts::TAU).sin() * 0.5 + 0.5);
            (pulse, format!("{} — {}", folder_name, prog.stage))
        };

        Some(
            div()
                .w_full()
                .px_4()
                .py_1p5()
                .bg(rgb(0x131926))
                .border_b_1()
                .border_color(rgb(BORDER_SUBTLE))
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .text_color(rgb(TEXT_PRIMARY))
                                .child(
                                    svg()
                                        .path("icons/spinner.svg")
                                        .size(px(12.0))
                                        .text_color(rgb(ACCENT_BLUE))
                                        .with_transformation(Transformation::rotate(percentage(
                                            self.spinner_phase,
                                        ))),
                                )
                                .child(detail),
                        )
                        .child(
                            div()
                                .text_color(rgb(TEXT_MUTED))
                                .child("You can keep searching while indexing runs"),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(4.0))
                        .rounded_full()
                        .bg(rgb(0x232B3E))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(pct_frac))
                                .rounded_full()
                                .bg(rgb(ACCENT_BLUE)),
                        ),
                ),
        )
    }

    fn render_results_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.hits.len();
        let total_indexed = self.status.as_ref().map(|s| s.total_files).unwrap_or(0);

        div()
            .w(px(self.left_pane_width))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(BG_WINDOW))
            .overflow_hidden()
            .child(if count == 0 {
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2p5()
                    .px_6()
                    .text_color(rgb(TEXT_MUTED))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .text_color(rgb(TEXT_SECONDARY))
                            .when(self.is_searching, |el| {
                                el.child(
                                    svg()
                                        .path("icons/spinner.svg")
                                        .size(px(15.0))
                                        .text_color(rgb(ACCENT_AMBER))
                                        .with_transformation(Transformation::rotate(percentage(
                                            self.spinner_phase,
                                        ))),
                                )
                            })
                            .child(if self.is_searching {
                                "Searching indexed files...".to_string()
                            } else if let Some(ref p) = self.indexing_progress {
                                format!("Indexing {}...", p.path.display())
                            } else if total_indexed == 0 {
                                "No folders indexed yet".to_string()
                            } else if self.query_text.trim().is_empty() {
                                format!(
                                    "Ready — {total_indexed} files indexed. Start typing to search."
                                )
                            } else {
                                "No matches found".to_string()
                            }),
                    )
                    .child(div().text_xs().child(
                        "Syntax: ext:pdf,rs  kind:docs  date:2026-01-01..2026-12-31  size:1mb..50mb  sort:newest  -exclude",
                    ))
                    .when(total_indexed == 0 && self.indexing_progress.is_none(), |el| {
                        el.child(
                            div()
                                .id("empty-index-btn")
                                .mt_2()
                                .px_3()
                                .py_1p5()
                                .rounded_md()
                                .bg(rgb(ACCENT_BLUE))
                                .text_xs()
                                .text_color(rgb(0xFFFFFF))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.prompt_index_folder(cx);
                                }))
                                .child("Choose Folder or Drive to Index"),
                        )
                    })
                    .into_any_element()
            } else {
                // Item 8: Spacious 84px rows with explicit line heights & clean vertical rhythm — zero clipping!
                uniform_list(
                    "results-list",
                    count,
                    cx.processor(|this, range: Range<usize>, _window, cx| {
                        let mut rows = Vec::with_capacity(range.len());
                        for ix in range {
                            let Some(hit) = this.hits.get(ix) else {
                                continue;
                            };
                            let selected = ix == this.selected_idx;
                            let full_path_click = hit.full_path.clone();
                            let online_click = hit.online;

                            let snippet = first_match_snippet(hit);
                            let date_str = format_date_short(hit.mtime_ms);
                            let meta_badge = if hit.match_count > 0 {
                                format!(
                                    "{} match{} · {}",
                                    hit.match_count,
                                    if hit.match_count == 1 { "" } else { "es" },
                                    format_size(hit.size)
                                )
                            } else if hit.is_dir {
                                if date_str.is_empty() {
                                    "DIR".to_string()
                                } else {
                                    format!("DIR · {date_str}")
                                }
                            } else if date_str.is_empty() {
                                format_size(hit.size)
                            } else {
                                format!("{} · {date_str}", format_size(hit.size))
                            };

                            let name_el = render_highlighted_text(
                                &hit.file_name,
                                &hit.name_highlights,
                                TEXT_PRIMARY,
                            );

                            let row_w = this.left_pane_width;
                            let content_w = (row_w - 3.0).max(200.0);

                            rows.push(
                                div()
                                    .id(ix)
                                    .h(px(84.0))
                                    .w(px(row_w))
                                    .flex()
                                    .flex_row()
                                    .overflow_hidden()
                                    .cursor_pointer()
                                    .bg(if selected {
                                        rgb(BG_SELECTED)
                                    } else {
                                        rgb(BG_WINDOW)
                                    })
                                    .hover(|s| {
                                        s.bg(if selected {
                                            rgb(BG_SELECTED)
                                        } else {
                                            rgb(BG_HOVER)
                                        })
                                    })
                                    .border_b_1()
                                    .border_color(rgb(BORDER_SUBTLE))
                                    .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                                        this.select_index(ix, cx);
                                        if ev.click_count() >= 2 && online_click {
                                            open_path_default(&full_path_click);
                                        }
                                    }))
                                    // Dedicated 3px left selection indicator bar
                                    .child(
                                        div()
                                            .w(px(3.0))
                                            .flex_shrink_0()
                                            .h_full()
                                            .bg(if selected {
                                                rgb(ACCENT_BLUE)
                                            } else {
                                                rgb(BG_WINDOW)
                                            }),
                                    )
                                    // Main row content column with explicit pixel width (prevents uniform_list 0px collapse)
                                    .child(
                                        div()
                                            .w(px(content_w))
                                            .flex_shrink_0()
                                            .h_full()
                                            .px_3()
                                            .py_2()
                                            .flex()
                                            .flex_col()
                                            .justify_center()
                                            .gap_1()
                                            .overflow_hidden()
                                            // Line 1: Filename + offline pill + match count/size
                                            .child(
                                                div()
                                                    .w_full()
                                                    .flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap_2()
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .text_sm()
                                                            .line_height(px(20.0))
                                                            .overflow_hidden()
                                                            .whitespace_nowrap()
                                                            .child(name_el),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .flex()
                                                            .items_center()
                                                            .gap_1p5()
                                                            .when(!hit.online, |el| {
                                                                el.child(
                                                                    div()
                                                                        .px_1p5()
                                                                        .py_0p5()
                                                                        .rounded_sm()
                                                                        .bg(rgb(0x3B2F14))
                                                                        .text_xs()
                                                                        .line_height(px(14.0))
                                                                        .text_color(rgb(ACCENT_AMBER))
                                                                        .child("OFFLINE"),
                                                                )
                                                            })
                                                            .child(
                                                                div()
                                                                    .px_1p5()
                                                                    .py_0p5()
                                                                    .rounded_sm()
                                                                    .bg(rgb(0x1B2233))
                                                                    .text_xs()
                                                                    .line_height(px(14.0))
                                                                    .text_color(rgb(TEXT_SECONDARY))
                                                                    .child(meta_badge),
                                                            ),
                                                    ),
                                            )
                                            // Line 2: Full path
                                            .child(
                                                div()
                                                    .w_full()
                                                    .text_xs()
                                                    .line_height(px(17.0))
                                                    .text_color(rgb(TEXT_SECONDARY))
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .child(hit.full_path.clone()),
                                            )
                                            // Line 3: Crisp monospace snippet pill
                                            .when_some(snippet, |el, s| {
                                                el.child(
                                                    div()
                                                        .w_full()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .bg(rgb(BG_SNIPPET))
                                                        .font_family("Consolas")
                                                        .text_xs()
                                                        .line_height(px(17.0))
                                                        .text_color(rgb(TEXT_MUTED))
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .child(s),
                                                )
                                            }),
                                    ),
                            );
                        }
                        rows
                    }),
                )
                .track_scroll(self.list_scroll.clone())
                .w_full()
                .h_full()
                .into_any_element()
            })
    }

    /// Item 4: Interactive draggable 6px splitter between results list and preview pane.
    fn render_splitter(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.resizing_splitter;
        div()
            .id("pane-splitter")
            .w(px(6.0))
            .flex_shrink_0()
            .h_full()
            .flex()
            .items_center()
            .justify_center()
            .cursor(CursorStyle::ResizeColumn)
            .bg(if active {
                rgb(0x1B263B)
            } else {
                rgb(BG_WINDOW)
            })
            .hover(|s| s.bg(rgb(0x1B263B)))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_splitter_mouse_down))
            .child(
                div()
                    .w(px(if active { 2.0 } else { 1.0 }))
                    .h_full()
                    .bg(if active {
                        rgb(ACCENT_BLUE)
                    } else {
                        rgb(BORDER_SUBTLE)
                    }),
            )
    }

    fn render_preview_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.hits.get(self.selected_idx);

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(BG_PANEL))
            .overflow_hidden()
            .child(match selected {
                None => div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(rgb(TEXT_MUTED))
                    .child("Select a result to inspect context & preview")
                    .into_any_element(),
                Some(hit) => {
                    let path_open = hit.full_path.clone();
                    let path_reveal = hit.full_path.clone();
                    let is_online = hit.online;

                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .child(
                            div()
                                .px_4()
                                .py_2p5()
                                .border_b_1()
                                .border_color(rgb(BORDER_SUBTLE))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_0p5()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .text_color(rgb(TEXT_PRIMARY))
                                                        .truncate()
                                                        .child(hit.file_name.clone()),
                                                )
                                                .when(!hit.online, |el| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px_1p5()
                                                            .rounded_sm()
                                                            .bg(rgb(0x3B2F14))
                                                            .text_xs()
                                                            .text_color(rgb(ACCENT_AMBER))
                                                            .child(format!(
                                                                "OFFLINE: {}",
                                                                hit.volume_label
                                                            )),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(TEXT_MUTED))
                                                .truncate()
                                                .child(hit.full_path.clone()),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        // Display option: surrounding context lines around each match
                                        .when(self.mode != QueryMode::Filename, |el| {
                                            el.child(self.render_context_display_dropdown(cx))
                                        })
                                        .when(is_online, |el| {
                                            el.child(
                                                div()
                                                    .id("btn-open")
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_sm()
                                                    .bg(rgb(ACCENT_BLUE))
                                                    .text_xs()
                                                    .text_color(rgb(0xFFFFFF))
                                                    .cursor_pointer()
                                                    .on_click(move |_, _, _| {
                                                        open_path_default(&path_open);
                                                    })
                                                    .child("Open"),
                                            )
                                            .child(
                                                div()
                                                    .id("btn-explorer")
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_sm()
                                                    .bg(rgb(BG_INPUT))
                                                    .border_1()
                                                    .border_color(rgb(BORDER_SUBTLE))
                                                    .text_xs()
                                                    .text_color(rgb(TEXT_SECONDARY))
                                                    .cursor_pointer()
                                                    .on_click(move |_, _, _| {
                                                        reveal_in_file_manager(&path_reveal);
                                                    })
                                                    .child("Explorer"),
                                            )
                                        })
                                        .child(
                                            div()
                                                .id("btn-copy")
                                                .px_2()
                                                .py_1()
                                                .rounded_sm()
                                                .bg(rgb(BG_INPUT))
                                                .border_1()
                                                .border_color(rgb(BORDER_SUBTLE))
                                                .text_xs()
                                                .text_color(rgb(TEXT_SECONDARY))
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.copy_selected_path(cx);
                                                }))
                                                .child("Copy"),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("preview-scroll")
                                .flex_1()
                                .overflow_y_scroll()
                                .p_3()
                                .font_family("Consolas")
                                .text_xs()
                                .child(self.render_preview_body(hit)),
                        )
                        .into_any_element()
                }
            })
    }

    fn render_preview_body(&self, hit: &SearchHit) -> impl IntoElement {
        let mut container = div().flex().flex_col().gap_0p5();

        if !hit.context_hunks.is_empty() {
            for (hunk_idx, hunk) in hit.context_hunks.iter().enumerate() {
                if hunk_idx > 0 {
                    container = container.child(
                        div()
                            .py_1()
                            .text_color(rgb(TEXT_MUTED))
                            .child("  ──────────────────────────────"),
                    );
                }
                for line in &hunk.lines {
                    let sep = if line.is_match { ":" } else { " " };
                    let text_el = if line.is_match && !line.match_ranges.is_empty() {
                        render_highlighted_text(&line.text, &line.match_ranges, TEXT_PRIMARY)
                    } else {
                        StyledText::new(SharedString::from(line.text.clone()))
                    };

                    container = container.child(
                        div()
                            .flex()
                            .gap_2()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(if line.is_match {
                                rgb(0x1E2638)
                            } else {
                                rgb(BG_PANEL)
                            })
                            .child(
                                div()
                                    .w(px(44.0))
                                    .flex_shrink_0()
                                    .text_right()
                                    .text_color(if line.is_match {
                                        rgb(TEXT_LINE_NUM)
                                    } else {
                                        rgb(TEXT_MUTED)
                                    })
                                    .child(format!("{}{sep}", line.line_number)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .line_height(px(18.0))
                                    .text_color(if line.is_match {
                                        rgb(TEXT_PRIMARY)
                                    } else {
                                        rgb(TEXT_SECONDARY)
                                    })
                                    .child(text_el),
                            ),
                    );
                }
            }
            return container;
        }

        if let Some(note) = &self.preview_note {
            container = container.child(
                div()
                    .mb_2()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(BG_INPUT))
                    .text_color(rgb(ACCENT_AMBER))
                    .child(note.clone()),
            );
        }

        for (i, line) in self.preview_lines.iter().enumerate() {
            container = container.child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        div()
                            .w(px(40.0))
                            .flex_shrink_0()
                            .text_right()
                            .text_color(rgb(TEXT_MUTED))
                            .child(format!("{}", i + 1)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .line_height(px(18.0))
                            .text_color(rgb(TEXT_SECONDARY))
                            .child(line.clone()),
                    ),
            );
        }

        container
    }

    fn render_status_bar(&self) -> impl IntoElement {
        let (dot_color, conn_label) = if self.daemon_connected {
            (ACCENT_EMERALD, "Daemon")
        } else {
            (ACCENT_AMBER, "Standalone")
        };

        let telemetry = match &self.status {
            Some(s) => format!(
                "{} files · {} content docs · {} rich cached · {} source(s) · {} live watcher(s)",
                s.total_files,
                s.content_docs,
                s.cached_text_docs,
                s.total_volumes,
                self.active_watchers
            ),
            None => "Loading index telemetry...".to_string(),
        };

        let query_stat = if self.is_searching {
            "Searching...".to_string()
        } else if self.query_text.trim().is_empty() {
            String::new()
        } else {
            let ms = self.last_elapsed_us as f64 / 1000.0;
            format!(
                "{} hits ({} cand) in {:.2} ms",
                self.hits.len(),
                self.total_candidates,
                ms
            )
        };

        div()
            .h(px(30.0))
            .px_4()
            .bg(rgb(0x0B0D12))
            .border_t_1()
            .border_color(rgb(BORDER_SUBTLE))
            .flex()
            .items_center()
            .justify_between()
            .text_xs()
            .text_color(rgb(TEXT_MUTED))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(div().size(px(8.0)).rounded_full().bg(rgb(dot_color)))
                            .child(div().text_color(rgb(TEXT_SECONDARY)).child(conn_label)),
                    )
                    .child(telemetry),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .when_some(self.toast_msg.clone(), |el, msg| {
                        el.child(div().text_color(rgb(ACCENT_EMERALD)).child(msg))
                    })
                    .when(!query_stat.is_empty(), |el| {
                        el.child(
                            div()
                                .text_color(if self.is_searching {
                                    rgb(ACCENT_AMBER)
                                } else {
                                    rgb(ACCENT_BLUE)
                                })
                                .child(query_stat),
                        )
                    })
                    .child(format!(
                        "↑↓ Select · Enter Open · {} Toggle · Esc Hide · Ctrl+Q Quit",
                        self.tray.hotkey_label()
                    )),
            )
    }
}

/// Native OS IME / TSF / IMM32 input handler for the search bar (Chinese, Japanese, Korean, dead keys).
impl EntityInputHandler for MagniAppView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.query_text[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());

        let clean = new_text.replace(['\r', '\n'], "");
        self.query_text.replace_range(range.clone(), &clean);
        let new_cursor = range.start + clean.len();
        self.selected_range = new_cursor..new_cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.trigger_search();
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());

        self.query_text.replace_range(range.clone(), new_text);
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .map(|nr| {
                let s = clamp_char_boundary(&self.query_text, nr.start + range.start);
                let e = clamp_char_boundary(&self.query_text, nr.end + range.start);
                s..e
            })
            .unwrap_or_else(|| {
                let end = range.start + new_text.len();
                end..end
            });
        self.selection_reversed = false;
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let last_layout = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        Some(Bounds::from_corners(
            point(
                bounds.left() + last_layout.x_for_index(range.start),
                bounds.top(),
            ),
            point(
                bounds.left() + last_layout.x_for_index(range.end),
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        pt: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let line_point = self.last_bounds?.localize(&pt)?;
        let last_layout = self.last_layout.as_ref()?;
        let utf8_index = last_layout.index_for_x(pt.x - line_point.x)?;
        Some(self.offset_to_utf16(utf8_index))
    }
}

struct SearchInputElement {
    view: Entity<MagniAppView>,
}

struct SearchInputPrepaint {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl IntoElement for SearchInputElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SearchInputElement {
    type RequestLayoutState = ();
    type PrepaintState = SearchInputPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = window.line_height().into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let view = self.view.read(cx);
        let content = view.query_text.clone();
        let selected_range = view.selected_range.clone();
        let cursor = view.cursor_offset();
        let marked_range = view.marked_range.clone();
        let placeholder = view.placeholder_text();
        let style = window.text_style();

        let is_empty = content.is_empty();
        let (display_text, text_color) = if is_empty {
            (SharedString::from(placeholder), rgb(TEXT_MUTED).into())
        } else {
            (SharedString::from(content), style.color)
        };

        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };

        let runs = if !is_empty {
            if let Some(mr) = marked_range.as_ref() {
                if mr.start <= mr.end && mr.end <= display_text.len() {
                    vec![
                        TextRun {
                            len: mr.start,
                            ..run.clone()
                        },
                        TextRun {
                            len: mr.end - mr.start,
                            color: rgb(ACCENT_AMBER).into(),
                            underline: Some(UnderlineStyle {
                                color: Some(rgb(ACCENT_AMBER).into()),
                                thickness: px(1.5),
                                wavy: false,
                            }),
                            ..run.clone()
                        },
                        TextRun {
                            len: display_text.len() - mr.end,
                            ..run
                        },
                    ]
                    .into_iter()
                    .filter(|r| r.len > 0)
                    .collect()
                } else {
                    vec![run]
                }
            } else {
                vec![run]
            }
        } else {
            vec![run]
        };

        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window
            .text_system()
            .shape_line(display_text, font_size, &runs, None);

        let cursor_pos = if is_empty {
            px(0.0)
        } else {
            line.x_for_index(cursor)
        };

        let (selection, cursor_quad) = if selected_range.is_empty() || is_empty {
            (
                None,
                Some(fill(
                    Bounds::new(
                        point(bounds.left() + cursor_pos, bounds.top()),
                        size(px(2.0), bounds.bottom() - bounds.top()),
                    ),
                    rgb(ACCENT_BLUE),
                )),
            )
        } else {
            (
                Some(fill(
                    Bounds::from_corners(
                        point(
                            bounds.left() + line.x_for_index(selected_range.start),
                            bounds.top(),
                        ),
                        point(
                            bounds.left() + line.x_for_index(selected_range.end),
                            bounds.bottom(),
                        ),
                    ),
                    rgba(0x3B82F644),
                )),
                None,
            )
        };

        SearchInputPrepaint {
            line: Some(line),
            cursor: cursor_quad,
            selection,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.view.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.view.clone()),
            cx,
        );

        if let Some(selection) = prepaint.selection.take() {
            window.paint_quad(selection);
        }
        let line = prepaint.line.take().unwrap();
        let _ = line.paint(bounds.origin, window.line_height(), window, cx);

        if focus_handle.is_focused(window) {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }

        self.view.update(cx, |view, _cx| {
            view.last_layout = Some(line);
            view.last_bounds = Some(bounds);
        });
    }
}

impl Focusable for MagniAppView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for MagniAppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.pending_focus {
            self.pending_focus = false;
            window.focus(&self.focus_handle);
        }
        div()
            .key_context("MagniSpotlight")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, _, cx| {
                this.close_dropdown(cx);
            }))
            .on_mouse_move(cx.listener(Self::on_root_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_root_mouse_up))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG_WINDOW))
            .text_color(rgb(TEXT_PRIMARY))
            .child(self.render_top_bar(cx))
            .children(self.render_filter_bar(cx))
            .children(self.render_indexing_progress_bar())
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .overflow_hidden()
                    .child(self.render_results_pane(cx))
                    .child(self.render_splitter(cx))
                    .child(self.render_preview_pane(cx)),
            )
            .child(self.render_status_bar())
            .children(if self.show_about_modal {
                Some(self.render_about_modal(cx))
            } else {
                None
            })
    }
}

fn pick_bootstrap_folder() -> Option<PathBuf> {
    if let Ok(cwd) = std::env::current_dir() {
        let lower = cwd.to_string_lossy().to_ascii_lowercase();
        if !lower.contains("\\windows\\system32") && cwd.exists() {
            return Some(cwd);
        }
    }
    #[cfg(windows)]
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let docs = PathBuf::from(&profile).join("Documents");
        if docs.exists() {
            return Some(docs);
        }
        let p = PathBuf::from(profile);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

async fn poll_backend_events(
    this: gpui::WeakEntity<MagniAppView>,
    rx: Receiver<BackendEvent>,
    tray_rx: Option<Receiver<TrayEvent>>,
    cx: &mut gpui::AsyncApp,
) {
    loop {
        let mut drained = Vec::new();
        while let Ok(evt) = rx.try_recv() {
            drained.push(evt);
        }
        let mut drained_tray = Vec::new();
        if let Some(trx) = &tray_rx {
            while let Ok(tevt) = trx.try_recv() {
                drained_tray.push(tevt);
            }
        }
        let res = this.update(cx, |view, cx| {
            for evt in drained {
                view.apply_backend_event(evt, cx);
            }
            for tevt in drained_tray {
                view.apply_tray_event(tevt, cx);
            }
            view.advance_spinner(cx);
        });
        if res.is_err() {
            break;
        }
        cx.background_executor()
            .timer(Duration::from_millis(16))
            .await;
    }
}

fn render_highlighted_text(
    text: &str,
    ranges: &[(usize, usize)],
    _base_color: u32,
) -> StyledText {
    let highlight = HighlightStyle {
        color: Some(rgb(ACCENT_AMBER).into()),
        background_color: Some(rgba(0xF59E0B33).into()),
        ..Default::default()
    };

    let valid: Vec<(Range<usize>, HighlightStyle)> = ranges
        .iter()
        .filter_map(|&(s, e)| {
            if s < e && e <= text.len() && text.is_char_boundary(s) && text.is_char_boundary(e) {
                Some((s..e, highlight))
            } else {
                None
            }
        })
        .collect();

    if valid.is_empty() {
        StyledText::new(SharedString::from(text.to_string()))
    } else {
        StyledText::new(SharedString::from(text.to_string())).with_highlights(valid)
    }
}

fn first_match_snippet(hit: &SearchHit) -> Option<String> {
    for hunk in &hit.context_hunks {
        for line in &hunk.lines {
            if line.is_match {
                let trimmed = line.text.trim();
                if !trimmed.is_empty() {
                    return Some(format!("L{}: {trimmed}", line.line_number));
                }
            }
        }
    }
    None
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 {
        return 0;
    }
    let mut i = idx.min(s.len()) - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn format_date_short(mtime_ms: i64) -> String {
    if mtime_ms <= 0 {
        return String::new();
    }
    let Some(utc) = DateTime::<Utc>::from_timestamp_millis(mtime_ms) else {
        return String::new();
    };
    let local: DateTime<Local> = utc.with_timezone(&Local);
    local.format("%Y-%m-%d").to_string()
}

fn format_datetime_short(mtime_ms: i64) -> String {
    if mtime_ms <= 0 {
        return String::new();
    }
    let Some(utc) = DateTime::<Utc>::from_timestamp_millis(mtime_ms) else {
        return String::new();
    };
    let local: DateTime<Local> = utc.with_timezone(&Local);
    local.format("%Y-%m-%d %H:%M").to_string()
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
