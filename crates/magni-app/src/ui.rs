use crate::assets::logo_image;
use crate::backend::{
    AnnotOp, BackendEvent, IndexingStage, PreviewNote, SearchBackend, find_mymd,
    first_match_line, is_markdown_path, open_hit_path, open_path_default, reveal_in_file_manager,
};
use crate::textfield::TextField;
use crate::i18n::Locale;
use crate::map::KnowledgeMapState;
use crate::prefs::{UiPrefs, load_mcp_config, save_mcp_config};
use crate::theme::{ThemeMode, ThemePalette};
use crate::tray::{TrayEvent, TrayHandle};
use chrono::{DateTime, Local, TimeZone, Utc};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, ClipboardItem, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId,
    HighlightStyle, Image, IntoElement, KeyDownEvent, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, PathPromptOptions, Pixels, Point, ScrollStrategy,
    ScrollWheelEvent, ShapedLine, SharedString, Style, StyledText, TextRun, Transformation,
    UTF16Selection, UnderlineStyle, UniformListScrollHandle, Window, anchored, canvas, deferred,
    div, fill, img, percentage, point, prelude::*, px, relative, rgb, rgba, size, svg,
    uniform_list,
};
use magni_core::{
    FileAnnotations, FileCategory, GraphEdgeKind, GraphNodeKind, KnowledgeMapOptions, MagniConfig,
    McpConfig, ModelState, OnlineFilter, Query, QueryMode, SearchHit, SemanticStatus,
    SizeConstraint, SortOrder, TypeFilter, VolumeInfo, normalize_mcp_key,
};
use magni_index::IndexStatus;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::Duration;

const MIN_LEFT_PANE_PX: f32 = 280.0;
const MAX_LEFT_PANE_PX: f32 = 860.0;

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const APP_AUTHOR: &str = "Kai fong Chang";
const LICENSE_TEXT: &str = include_str!("../../../LICENSE");
const THIRD_PARTY_NOTICES_TEXT: &str = include_str!("../../../THIRD_PARTY_NOTICES.txt");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainView {
    Search,
    Map,
}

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
    Language,
    MapScope,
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

    fn trigger_label(self, locale: Locale) -> &'static str {
        let s = locale.t();
        match self {
            Self::Any => s.date_trigger_any,
            Self::Today => s.date_trigger_today,
            Self::Past7Days => s.date_trigger_7d,
            Self::Past30Days => s.date_trigger_30d,
            Self::PastYear => s.date_trigger_1y,
            Self::OlderThanYear => s.date_trigger_older,
        }
    }

    fn menu_label(self, locale: Locale) -> &'static str {
        let s = locale.t();
        match self {
            Self::Any => s.date_menu_any,
            Self::Today => s.date_menu_today,
            Self::Past7Days => s.date_menu_7d,
            Self::Past30Days => s.date_menu_30d,
            Self::PastYear => s.date_menu_1y,
            Self::OlderThanYear => s.date_menu_older,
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

    fn trigger_label(self, locale: Locale) -> &'static str {
        let s = locale.t();
        match self {
            Self::Any => s.size_trigger_any,
            Self::Tiny => s.size_trigger_tiny,
            Self::Small => s.size_trigger_small,
            Self::Medium => s.size_trigger_medium,
            Self::Large => s.size_trigger_large,
            Self::Huge => s.size_trigger_huge,
        }
    }

    fn menu_label(self, locale: Locale) -> &'static str {
        let s = locale.t();
        match self {
            Self::Any => s.size_menu_any,
            Self::Tiny => s.size_menu_tiny,
            Self::Small => s.size_menu_small,
            Self::Medium => s.size_menu_medium,
            Self::Large => s.size_menu_large,
            Self::Huge => s.size_menu_huge,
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
    stage: IndexingStage,
    done: u64,
    total: u64,
}

pub struct MagniAppView {
    focus_handle: FocusHandle,
    data_dir: PathBuf,
    theme: ThemeMode,
    locale: Locale,
    backend: SearchBackend,
    tray: TrayHandle,
    allow_quit: Arc<AtomicBool>,
    pending_focus: bool,
    titlebar_theme_synced: bool,
    logo_image: Arc<Image>,
    // Native IME-aware text inputs; key / IME input goes to `active_input`.
    query: TextField,
    tag_input: TextField,
    note_input: TextField,
    ask_input: TextField,
    active_input: InputTarget,
    // K3 annotations of the selected file
    annotations: Option<FileAnnotations>,
    /// Path of the file whose note is being edited, with the note text when editing began.
    editing_note: Option<(String, String)>,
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
    semantic_status: Option<SemanticStatus>,
    mcp_config: McpConfig,
    volumes: Vec<VolumeInfo>,
    active_watchers: usize,
    indexing_progress: Option<IndexingProgressState>,
    auto_bootstrap_done: bool,
    startup_sync_done: bool,
    preview_path: Option<String>,
    preview_lines: Vec<String>,
    preview_note: Option<PreviewNote>,
    last_search_gen: u64,
    last_preview_gen: u64,
    toast_msg: Option<String>,
    // About modal (License & Third-Party Notices)
    show_about_modal: bool,
    about_tab: AboutTab,
    tpn_lines: Arc<Vec<String>>,
    tpn_scroll: UniformListScrollHandle,
    // K6 Ask with Citations modal
    show_ask_modal: bool,
    ask_loading: bool,
    last_ask_gen: u64,
    ask_config: magni_ask::AskConfig,
    ask_result: Option<magni_ask::AskResult>,
    ask_error: Option<String>,
    // K7 Knowledge Map view
    main_view: MainView,
    map_state: KnowledgeMapState,
    map_scope: Option<PathBuf>,
    map_loading: bool,
    map_loaded: bool,
    last_map_gen: u64,
    refining_path: Option<String>,
}

impl MagniAppView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: MagniConfig,
        initial_query: Option<String>,
        start_in_map: bool,
        theme: ThemeMode,
        locale: Locale,
        tray: TrayHandle,
        tray_rx: Option<Receiver<TrayEvent>>,
        allow_quit: Arc<AtomicBool>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        let data_dir = config.data_dir.clone();
        let (backend, evt_rx) = SearchBackend::spawn(config);
        backend.refresh_status();

        cx.spawn(async move |this, cx| {
            poll_backend_events(this, evt_rx, tray_rx, cx).await;
        })
        .detach();

        let query_text = initial_query.unwrap_or_default();

        let tpn_lines: Arc<Vec<String>> = Arc::new(
            THIRD_PARTY_NOTICES_TEXT
                .lines()
                .map(|l| l.to_string())
                .collect(),
        );

        let ask_config = magni_ask::AskConfig::load_effective(&data_dir);
        let mcp_config = load_mcp_config(&data_dir);
        let mut view = Self {
            focus_handle,
            data_dir,
            theme,
            locale,
            backend,
            tray,
            allow_quit,
            pending_focus: false,
            titlebar_theme_synced: false,
            logo_image: logo_image(),
            query: TextField::new(query_text),
            tag_input: TextField::default(),
            note_input: TextField::default(),
            ask_input: TextField::default(),
            active_input: InputTarget::Query,
            annotations: None,
            editing_note: None,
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
            semantic_status: None,
            mcp_config,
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
            show_ask_modal: false,
            ask_loading: false,
            last_ask_gen: 0,
            ask_config,
            ask_result: None,
            ask_error: None,
            main_view: if start_in_map {
                MainView::Map
            } else {
                MainView::Search
            },
            map_state: KnowledgeMapState::default(),
            map_scope: None,
            map_loading: false,
            map_loaded: false,
            last_map_gen: 0,
            refining_path: None,
        };

        if start_in_map {
            view.request_knowledge_map(false);
        } else if !view.query.text.is_empty() {
            view.trigger_search();
        }
        view
    }

    fn palette(&self) -> ThemePalette {
        self.theme.palette()
    }

    fn save_prefs(&self) {
        let prefs = UiPrefs {
            theme: Some(self.theme),
            locale: Some(self.locale),
            // Not editable in the UI yet: preserve whatever is in ui_prefs.json.
            markdown_opener: UiPrefs::load(&self.data_dir).markdown_opener,
        };
        prefs.save(&self.data_dir);
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        self.theme = self.theme.toggle();
        self.titlebar_theme_synced = self.tray.set_window_dark_mode(self.theme.is_dark());
        self.save_prefs();
        self.toast_msg = Some(self.locale.theme_toast(self.theme));
        cx.notify();
    }

    fn set_locale(&mut self, locale: Locale, window: &mut Window, cx: &mut Context<Self>) {
        self.open_dropdown = None;
        if self.locale != locale {
            self.locale = locale;
            self.tray.set_locale(locale);
            window.set_window_title(locale.t().window_title);
            let hotkey = self.tray.hotkey_label();
            if let Some(status) = &self.status {
                self.tray.set_idle_tooltip(
                    locale.tray_tooltip_live_watching(status.total_files, &hotkey),
                );
            } else {
                self.tray
                    .set_idle_tooltip(locale.tray_tooltip_ready(&hotkey));
            }
            self.save_prefs();
            self.toast_msg = None;
        }
        cx.notify();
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
            TrayEvent::SetQueryAndShow(query) => {
                self.open_dropdown = None;
                self.show_about_modal = false;
                self.query.set_text(query);
                self.active_input = InputTarget::Query;
                self.trigger_search();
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
        self.show_ask_modal = false;
        self.show_about_modal = true;
        cx.notify();
    }

    fn close_about_modal(&mut self, cx: &mut Context<Self>) {
        if self.show_about_modal {
            self.show_about_modal = false;
            cx.notify();
        }
    }

    fn open_ask_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_dropdown = None;
        self.show_about_modal = false;
        self.ask_config = magni_ask::AskConfig::load_effective(&self.data_dir);
        if self.ask_input.text.trim().is_empty() && !self.query.text.trim().is_empty() {
            self.ask_input.set_text(self.query.text.trim().to_string());
        }
        self.show_ask_modal = true;
        self.focus_input(InputTarget::Ask, window);
        cx.notify();
    }

    fn close_ask_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.show_ask_modal {
            self.show_ask_modal = false;
            self.focus_input(InputTarget::Query, window);
            cx.notify();
        }
    }

    fn apply_ask_preset(&mut self, preset: &str, cx: &mut Context<Self>) {
        if let Ok(mut cfg) = magni_ask::AskConfig::preset(preset) {
            cfg.apply_env_overrides();
            let _ = cfg.save(&self.data_dir);
            self.ask_config = cfg;
            self.ask_error = None;
            cx.notify();
        }
    }

    fn submit_ask(&mut self, cx: &mut Context<Self>) {
        let q = self.ask_input.text.trim().to_string();
        if q.is_empty() || self.ask_loading {
            return;
        }
        self.ask_config = magni_ask::AskConfig::load_effective(&self.data_dir);
        self.ask_loading = true;
        self.ask_error = None;
        self.last_ask_gen = self.backend.ask(q, self.ask_config.clone());
        cx.notify();
    }

    fn is_animating(&self) -> bool {
        self.is_searching
            || self.indexing_progress.is_some()
            || self.ask_loading
            || self.map_loading
            || self.refining_path.is_some()
    }

    fn advance_spinner(&mut self, cx: &mut Context<Self>) {
        let mut notify = false;
        if self.is_animating() {
            self.spinner_phase = (self.spinner_phase + 0.03) % 1.0;
            notify = true;
        }
        if self.main_view == MainView::Map && self.map_state.is_simulating() {
            self.map_state.step_physics();
            notify = true;
        }
        if notify {
            cx.notify();
        }
    }

    // ---------------------------------------------------------------- K7 Knowledge Map

    fn map_options(&self, rebuild_labels: bool) -> KnowledgeMapOptions {
        KnowledgeMapOptions {
            scope: self.map_scope.clone(),
            include_links: self.map_state.show_links,
            include_topics: self.map_state.show_topics,
            include_similar: self.map_state.show_similar,
            include_orphans: self.map_state.show_orphans,
            min_similarity: None,
            max_nodes: 800,
            rebuild_labels,
        }
    }

    fn set_map_scope(&mut self, scope: Option<PathBuf>, cx: &mut Context<Self>) {
        self.open_dropdown = None;
        if self.map_scope != scope {
            self.map_scope = scope;
            self.map_state.selected = None;
            self.request_knowledge_map(false);
        }
        cx.notify();
    }

    fn prompt_map_scope_folder(&mut self, cx: &mut Context<Self>) {
        self.open_dropdown = None;
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(self.locale.t().map_scope_picker_prompt.into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(path) = paths.into_iter().next() {
                    let _ = this.update(cx, |view, cx| {
                        view.set_map_scope(Some(path), cx);
                    });
                }
            }
        })
        .detach();
    }

    fn request_knowledge_map(&mut self, rebuild_labels: bool) {
        self.map_loading = true;
        let opts = self.map_options(rebuild_labels);
        self.last_map_gen = self.backend.load_knowledge_map(opts);
    }

    fn set_main_view(&mut self, view: MainView, cx: &mut Context<Self>) {
        if self.main_view != view {
            self.main_view = view;
            self.open_dropdown = None;
            if view == MainView::Map && !self.map_loaded && !self.map_loading {
                self.request_knowledge_map(false);
            }
            cx.notify();
        }
    }

    fn focus_map_node(&mut self, idx: usize, cx: &mut Context<Self>) {
        if let Some(pos) = self.map_state.positions.get(idx).copied() {
            self.map_state.selected = Some(idx);
            self.map_state.pan = (-pos.x, -pos.y);
            if self.map_state.zoom < 1.1 {
                self.map_state.zoom = 1.1;
            }
            cx.notify();
        }
    }

    fn focus_topic_by_name(&mut self, topic: &str, cx: &mut Context<Self>) {
        let want = format!("#{}", topic.trim_start_matches('#').to_lowercase());
        if let Some(idx) = self
            .map_state
            .graph
            .nodes
            .iter()
            .position(|n| n.kind == GraphNodeKind::Topic && n.label.to_lowercase() == want)
        {
            self.focus_map_node(idx, cx);
        }
    }

    fn on_map_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(bounds) = self.map_state.last_bounds else {
            return;
        };
        let mx: f32 = event.position.x.into();
        let my: f32 = event.position.y.into();
        self.map_state.last_mouse = Some((mx, my));
        if let Some(hit_idx) = self.map_state.hit_test(event.position, bounds) {
            self.map_state.selected = Some(hit_idx);
            if event.click_count >= 2 {
                if let Some(path) = self
                    .map_state
                    .graph
                    .nodes
                    .get(hit_idx)
                    .and_then(|n| n.full_path.as_deref())
                {
                    open_hit_path(path, None);
                }
            } else {
                self.map_state.dragging_node = Some(hit_idx);
                self.map_state.alpha = self.map_state.alpha.max(0.35);
            }
        } else {
            self.map_state.panning = true;
            if event.click_count >= 2 {
                self.map_state.fit_to_bounds(bounds);
            }
        }
        cx.notify();
    }

    fn on_map_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(bounds) = self.map_state.last_bounds else {
            return;
        };
        let mx: f32 = event.position.x.into();
        let my: f32 = event.position.y.into();
        if let Some(idx) = self.map_state.dragging_node {
            if event.pressed_button == Some(MouseButton::Left) {
                let (wx, wy) = self.map_state.screen_to_world(event.position, bounds);
                if let Some(p) = self.map_state.positions.get_mut(idx) {
                    p.x = wx;
                    p.y = wy;
                    p.vx = 0.0;
                    p.vy = 0.0;
                }
                self.map_state.alpha = self.map_state.alpha.max(0.25);
                cx.notify();
                return;
            } else {
                self.map_state.dragging_node = None;
            }
        }
        if self.map_state.panning {
            if event.pressed_button == Some(MouseButton::Left) {
                if let Some((lx, ly)) = self.map_state.last_mouse {
                    let dx = (mx - lx) / self.map_state.zoom;
                    let dy = (my - ly) / self.map_state.zoom;
                    self.map_state.pan.0 += dx;
                    self.map_state.pan.1 += dy;
                    self.map_state.last_mouse = Some((mx, my));
                    cx.notify();
                    return;
                }
            } else {
                self.map_state.panning = false;
            }
        }
        let next_hover = self.map_state.hit_test(event.position, bounds);
        if next_hover != self.map_state.hovered {
            self.map_state.hovered = next_hover;
            cx.notify();
        }
    }

    fn on_map_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.map_state.dragging_node.is_some() || self.map_state.panning {
            self.map_state.dragging_node = None;
            self.map_state.panning = false;
            self.map_state.last_mouse = None;
            cx.notify();
        }
    }

    fn on_map_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(bounds) = self.map_state.last_bounds else {
            return;
        };
        let dy: f32 = event.delta.pixel_delta(px(28.0)).y.into();
        if dy.abs() < 0.01 {
            return;
        }
        let factor = if dy > 0.0 { 1.12 } else { 1.0 / 1.12 };
        self.map_state.zoom_at(factor, event.position, bounds);
        cx.notify();
    }

    fn field(&self) -> &TextField {
        self.field_for(self.active_input)
    }

    fn field_mut(&mut self) -> &mut TextField {
        self.field_for_mut(self.active_input)
    }

    fn field_for(&self, target: InputTarget) -> &TextField {
        match target {
            InputTarget::Query => &self.query,
            InputTarget::Tag => &self.tag_input,
            InputTarget::Note => &self.note_input,
            InputTarget::Ask => &self.ask_input,
        }
    }

    fn field_for_mut(&mut self, target: InputTarget) -> &mut TextField {
        match target {
            InputTarget::Query => &mut self.query,
            InputTarget::Tag => &mut self.tag_input,
            InputTarget::Note => &mut self.note_input,
            InputTarget::Ask => &mut self.ask_input,
        }
    }

    fn placeholder_for(&self, target: InputTarget) -> &'static str {
        match target {
            InputTarget::Query => self.placeholder_text(),
            InputTarget::Tag => self.locale.t().annot_tag_placeholder,
            InputTarget::Note => self.locale.t().annot_note_placeholder,
            InputTarget::Ask => self.locale.t().ask_placeholder,
        }
    }

    fn placeholder_text(&self) -> &'static str {
        if self.main_view == MainView::Map {
            self.locale.t().map_filter_placeholder
        } else {
            self.locale.placeholder(self.mode)
        }
    }

    /// After an edit of the active input: the search box re-runs the search (or filters Map).
    fn after_edit(&mut self, changed: bool, cx: &mut Context<Self>) {
        if changed && self.active_input == InputTarget::Query && self.main_view == MainView::Search
        {
            self.trigger_search();
        }
        cx.notify();
    }

    fn focus_input(&mut self, target: InputTarget, window: &mut Window) {
        self.active_input = target;
        window.focus(&self.focus_handle);
    }

    fn on_input_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_input(InputTarget::Query, window);
        self.query
            .mouse_down(event.position, event.click_count, event.modifiers.shift);
        cx.notify();
    }

    fn on_tag_input_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_input(InputTarget::Tag, window);
        self.tag_input
            .mouse_down(event.position, event.click_count, event.modifiers.shift);
        cx.notify();
    }

    fn on_note_input_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_input(InputTarget::Note, window);
        self.note_input
            .mouse_down(event.position, event.click_count, event.modifiers.shift);
        cx.notify();
    }

    fn on_ask_input_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_input(InputTarget::Ask, window);
        self.ask_input
            .mouse_down(event.position, event.click_count, event.modifiers.shift);
        cx.notify();
    }

    fn clear_query(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.query.clear();
        self.trigger_search();
        self.focus_input(InputTarget::Query, window);
        cx.notify();
    }

    // ---------------------------------------------------------------- K3 annotations

    /// The selected hit, if it is a file annotations can be written to.
    fn annot_target_path(&self) -> Option<String> {
        self.hits
            .get(self.selected_idx)
            .filter(|h| h.online && !h.is_dir)
            .map(|h| h.full_path.clone())
    }

    /// Selection moved: finish in-progress edits for the previous file, load the new one's.
    fn sync_annotations_to_selection(&mut self) {
        let current = self
            .hits
            .get(self.selected_idx)
            .filter(|h| !h.is_dir)
            .map(|h| h.full_path.clone());
        let shown = self.annotations.as_ref().map(|a| a.full_path.clone());
        let same = matches!((&current, &shown), (Some(c), Some(s)) if c.eq_ignore_ascii_case(s));
        if same {
            return;
        }
        // An unsaved note edit is saved, never silently dropped.
        if let Some((path, original)) = self.editing_note.take() {
            let body = self.note_input.text.replace('↵', "\n");
            if body != original {
                self.backend.annotate(
                    path,
                    AnnotOp::SetNote((!body.trim().is_empty()).then_some(body)),
                );
            }
        }
        self.note_input.clear();
        self.tag_input.clear();
        self.active_input = InputTarget::Query;
        self.annotations = None;
        if let Some(path) = current {
            self.backend.annotate(path, AnnotOp::Load);
        }
    }

    fn commit_tag_input(&mut self, cx: &mut Context<Self>) {
        let raw = std::mem::take(&mut self.tag_input.text);
        self.tag_input.clear();
        let tags: Vec<String> = raw
            .split([',', '，'])
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(String::from)
            .collect();
        if let (false, Some(path)) = (tags.is_empty(), self.annot_target_path()) {
            self.backend.annotate(path, AnnotOp::AddTags(tags));
        }
        cx.notify();
    }

    fn remove_tag(&mut self, tag: String, cx: &mut Context<Self>) {
        if let Some(path) = self.annot_target_path() {
            self.backend.annotate(path, AnnotOp::RemoveTags(vec![tag]));
        }
        cx.notify();
    }

    fn start_note_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.annot_target_path() else {
            return;
        };
        let original = self
            .annotations
            .as_ref()
            .and_then(|a| a.note.as_ref())
            .map(|n| n.body.replace("\r\n", "\n"))
            .unwrap_or_default();
        self.note_input.set_text(original.replace('\n', "↵"));
        self.editing_note = Some((path, original));
        self.focus_input(InputTarget::Note, window);
        cx.notify();
    }

    fn commit_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((path, original)) = self.editing_note.take() {
            let body = self.note_input.text.replace('↵', "\n");
            if body != original {
                self.backend.annotate(
                    path,
                    AnnotOp::SetNote((!body.trim().is_empty()).then_some(body)),
                );
            }
        }
        self.note_input.clear();
        self.focus_input(InputTarget::Query, window);
        cx.notify();
    }

    fn cancel_aux_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tag_input.clear();
        self.note_input.clear();
        self.editing_note = None;
        self.focus_input(InputTarget::Query, window);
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
            BackendEvent::Annotations {
                full_path,
                mutation,
                result,
            } => {
                let current = self
                    .hits
                    .get(self.selected_idx)
                    .is_some_and(|h| h.full_path.eq_ignore_ascii_case(&full_path));
                match result {
                    Ok(mut a) if current => {
                        // Keep the hit's spelling so selection comparisons stay stable.
                        a.full_path = full_path;
                        self.annotations = Some(a);
                    }
                    Ok(_) => {}
                    Err(err) if mutation => {
                        self.toast_msg = Some(format!("{}: {err}", self.locale.t().annot_failed));
                    }
                    Err(err) => {
                        tracing::debug!(path = %full_path, error = %err, "annotations unavailable");
                    }
                }
                cx.notify();
            }
            BackendEvent::IndexingStarted { path } => {
                let folder_name = path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string());
                self.tray.set_indexing(
                    true,
                    self.locale.tray_tooltip_indexing_folder(&folder_name),
                );
                self.indexing_progress = Some(IndexingProgressState {
                    path: path.clone(),
                    stage: IndexingStage::CheckingDiff,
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
                    self.locale.tray_tooltip_indexing_pct(pct, done, total)
                } else {
                    self.locale.tray_tooltip_stage(stage)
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
                    self.locale
                        .tray_tooltip_indexed_ready(files_indexed, &hotkey),
                );
                self.toast_msg = Some(match error {
                    Some(err) => self.locale.toast_index_failed(&err),
                    None => {
                        let name = path
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        self.locale.toast_indexed_summary(
                            &name,
                            files_indexed,
                            content_indexed,
                            elapsed_ms,
                            detail.as_ref(),
                        )
                    }
                });
                if !self.query.text.trim().is_empty() {
                    self.trigger_search();
                }
                cx.notify();
            }
            BackendEvent::VolumeRemoved { volume_id, error } => {
                self.toast_msg = Some(match error {
                    Some(err) => self.locale.toast_remove_failed(&err),
                    None => self.locale.toast_volume_removed(&volume_id.to_string()),
                });
                if !self.query.text.trim().is_empty() || self.active_filter_count() > 0 {
                    self.trigger_search();
                }
                cx.notify();
            }
            BackendEvent::LiveChangesApplied { changes } => {
                self.toast_msg = Some(self.locale.toast_live_changes(changes));
                if !self.query.text.trim().is_empty() || self.active_filter_count() > 0 {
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
                self.tray.set_idle_tooltip(
                    self.locale
                        .tray_tooltip_live_watching(total_files, &hotkey),
                );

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
            BackendEvent::SemanticStatus(st) => {
                self.semantic_status = Some(st);
                cx.notify();
            }
            BackendEvent::SemanticError(err) => {
                self.toast_msg = Some(self.locale.toast_semantic_failed(&err));
                cx.notify();
            }
            BackendEvent::AskResult { gen_id, result } => {
                if gen_id < self.last_ask_gen {
                    return;
                }
                self.ask_loading = false;
                match result {
                    Ok(res) => {
                        self.ask_result = Some(res);
                        self.ask_error = None;
                    }
                    Err(err) => {
                        self.ask_error = Some(err);
                    }
                }
                cx.notify();
            }
            BackendEvent::KnowledgeMapLoaded { gen_id, result } => {
                if gen_id < self.last_map_gen {
                    return;
                }
                self.map_loading = false;
                self.map_loaded = true;
                match result {
                    Ok(graph) => {
                        self.map_state.load_graph(graph);
                    }
                    Err(err) => {
                        if self.map_scope.is_some() {
                            self.map_scope = None;
                        }
                        self.toast_msg = Some(err);
                    }
                }
                cx.notify();
            }
            BackendEvent::LabelsRefined { full_path, result } => {
                if self.refining_path.as_deref() == Some(full_path.as_str()) {
                    self.refining_path = None;
                }
                match result {
                    Ok(_) => {
                        self.toast_msg = Some(self.locale.t().map_toast_refined.into());
                        self.request_knowledge_map(false);
                    }
                    Err(err) => {
                        self.toast_msg = Some(err);
                    }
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
        let raw = self.query.text.trim();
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
        let has_query = !self.query.text.trim().is_empty()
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
        self.sync_annotations_to_selection();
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
            prompt: Some(self.locale.t().folder_picker_prompt.into()),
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
            QueryMode::Content => QueryMode::Hybrid,
            QueryMode::Hybrid => QueryMode::Regex,
            QueryMode::Regex => QueryMode::Filename,
            QueryMode::Filename => QueryMode::Content,
        };
        self.trigger_search();
        cx.notify();
    }

    fn set_mode(&mut self, mode: QueryMode, cx: &mut Context<Self>) {
        let switched_view = self.main_view != MainView::Search;
        self.main_view = MainView::Search;
        if self.mode != mode || switched_view {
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

    fn toggle_mcp_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let mut cfg = load_mcp_config(&self.data_dir);
        if cfg.is_directly_exposed(&path) {
            cfg.unexpose(&path);
        } else {
            cfg.expose(path);
        }
        if let Err(err) = save_mcp_config(&cfg, &self.data_dir) {
            self.toast_msg = Some(err);
        } else {
            self.mcp_config = cfg;
        }
        cx.notify();
    }

    fn unexpose_mcp_folder(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let mut cfg = load_mcp_config(&self.data_dir);
        cfg.unexpose(&path);
        if let Err(err) = save_mcp_config(&cfg, &self.data_dir) {
            self.toast_msg = Some(err);
        } else {
            self.mcp_config = cfg;
        }
        cx.notify();
    }

    fn prompt_expose_mcp_subfolder(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(self.locale.t().mcp_subfolder_picker_prompt.into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                if let Some(path) = paths.into_iter().next() {
                    let _ = this.update(cx, |view, cx| {
                        let mut cfg = load_mcp_config(&view.data_dir);
                        cfg.expose(path);
                        if let Err(err) = save_mcp_config(&cfg, &view.data_dir) {
                            view.toast_msg = Some(err);
                        } else {
                            view.mcp_config = cfg;
                        }
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn toggle_dropdown(&mut self, which: ActiveDropdown, cx: &mut Context<Self>) {
        self.open_dropdown = if self.open_dropdown == Some(which) {
            None
        } else {
            if which == ActiveDropdown::Folders {
                self.backend.refresh_semantic_status();
                self.mcp_config = load_mcp_config(&self.data_dir);
            }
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
            self.toast_msg = Some(self.locale.toast_copied_path(&path));
            cx.notify();
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.field().is_composing() {
            return;
        }

        let ks = &event.keystroke;
        let ctrl = ks.modifiers.control || ks.modifiers.platform;
        let shift = ks.modifiers.shift;
        let target = self.active_input;
        let aux = target != InputTarget::Query;
        self.toast_msg = None;

        match ks.key.as_str() {
            "down" if !aux => {
                if !self.hits.is_empty() && self.selected_idx + 1 < self.hits.len() {
                    self.select_index(self.selected_idx + 1, cx);
                }
            }
            "up" if !aux => {
                if self.selected_idx > 0 {
                    self.select_index(self.selected_idx - 1, cx);
                }
            }
            "tab" if !aux => {
                self.cycle_mode(cx);
            }
            "enter" if target == InputTarget::Tag => self.commit_tag_input(cx),
            "enter" if target == InputTarget::Ask => self.submit_ask(cx),
            "enter" if target == InputTarget::Note => {
                if shift {
                    self.note_input.replace_text_in_range(None, "↵");
                    cx.notify();
                } else {
                    self.commit_note(window, cx);
                }
            }
            "enter" => {
                if let Some(hit) = self.hits.get(self.selected_idx) {
                    if ctrl {
                        reveal_in_file_manager(&hit.full_path);
                    } else if hit.online {
                        open_hit_path(&hit.full_path, first_match_line(hit));
                    } else {
                        self.toast_msg = Some(self.locale.t().toast_offline_cannot_open.into());
                        cx.notify();
                    }
                }
            }
            "escape" if target == InputTarget::Ask => self.close_ask_modal(window, cx),
            "escape" if aux => self.cancel_aux_input(window, cx),
            "escape" => {
                if self.show_ask_modal {
                    self.close_ask_modal(window, cx);
                } else if self.show_about_modal {
                    self.close_about_modal(cx);
                } else if self.open_dropdown.is_some() {
                    self.close_dropdown(cx);
                } else if !self.query.text.is_empty() {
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
                let changed = self.field_mut().backspace(ctrl);
                self.after_edit(changed, cx);
            }
            "delete" => {
                let changed = self.field_mut().delete_forward();
                self.after_edit(changed, cx);
            }
            "left" => {
                self.field_mut().left(shift);
                cx.notify();
            }
            "right" => {
                self.field_mut().right(shift);
                cx.notify();
            }
            "home" => {
                self.field_mut().home(shift);
                cx.notify();
            }
            "end" => {
                self.field_mut().end(shift);
                cx.notify();
            }
            "a" if ctrl => {
                self.field_mut().select_all();
                cx.notify();
            }
            "v" if ctrl => {
                if let Some(item) = cx.read_from_clipboard() {
                    if let Some(pasted) = item.text() {
                        let clean = if target == InputTarget::Note {
                            pasted.replace("\r\n", "\n").replace(['\r', '\n'], "↵")
                        } else {
                            pasted.replace(['\r', '\n'], " ")
                        };
                        self.field_mut().replace_text_in_range(None, &clean);
                        self.after_edit(true, cx);
                    }
                }
            }
            "x" if ctrl => {
                if let Some(text) = self.field().selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    let range = self.field().selected_range.clone();
                    let changed = self.field_mut().delete_range(range);
                    self.after_edit(changed, cx);
                }
            }
            "c" if ctrl && shift && !aux => {
                self.copy_selected_path(cx);
            }
            "c" if ctrl => {
                if let Some(text) = self.field().selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                } else if !aux {
                    self.copy_selected_path(cx);
                }
            }
            "c" if ks.modifiers.alt && !aux => {
                self.copy_selected_path(cx);
            }
            "o" if ctrl && !aux => {
                self.toggle_online_only(cx);
            }
            "u" if ctrl => {
                if aux {
                    self.field_mut().clear();
                    cx.notify();
                } else {
                    self.clear_query(window, cx);
                }
            }
            _ => {}
        }
    }

    fn render_top_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        let loc = self.locale;
        let s = loc.t();

        let mode_btn = |id: &'static str,
                        label: &'static str,
                        target: QueryMode,
                        color: u32,
                        cx: &mut Context<Self>| {
            let active = self.main_view == MainView::Search && self.mode == target;
            div()
                .id(id)
                .px_2p5()
                .py_1()
                .rounded_md()
                .text_xs()
                .cursor_pointer()
                .bg(if active {
                    rgb(color)
                } else {
                    rgb(p.bg_input)
                })
                .text_color(if active {
                    rgb(p.text_on_accent)
                } else {
                    rgb(p.text_secondary)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_mode(target, cx);
                }))
                .child(label)
        };

        let has_query = !self.query.text.is_empty();
        let active_filters = self.active_filter_count();
        let folder_count = self.volumes.len();
        let indexing_pct = self.indexing_progress.as_ref().and_then(|prog| {
            if prog.total > 0 {
                Some(((prog.done * 100) / prog.total.max(1)).min(100))
            } else {
                None
            }
        });
        let is_indexing = self.indexing_progress.is_some();
        let idx_btn_label = loc.folders_button(indexing_pct, is_indexing, folder_count);
        let folders_open = self.open_dropdown == Some(ActiveDropdown::Folders);
        let lang_open = self.open_dropdown == Some(ActiveDropdown::Language);

        let lang_menu = lang_open.then(|| {
            let items = Locale::ALL
                .iter()
                .map(|&choice| {
                    let id = match choice {
                        Locale::En => "opt-lang-en",
                        Locale::ZhTw => "opt-lang-zh-tw",
                    };
                    self.render_menu_option(
                        id,
                        choice.native_name(),
                        self.locale == choice,
                        move |this, _, window, cx| this.set_locale(choice, window, cx),
                        cx,
                    )
                })
                .collect();
            self.render_dropdown_menu("menu-language", 165.0, items)
        });

        div()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .py_2p5()
            .bg(rgb(p.bg_panel))
            .border_b_1()
            .border_color(rgb(p.border_subtle))
            // Brand logo (click opens About & Third-Party Notices)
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
                    .bg(rgb(p.bg_input))
                    .border_1()
                    .border_color(if self.is_searching {
                        rgb(p.accent_amber)
                    } else {
                        rgb(p.accent_blue)
                    })
                    .text_sm()
                    .text_color(rgb(p.text_primary))
                    // Left search icon
                    .child(
                        svg()
                            .path("icons/search.svg")
                            .size(px(15.0))
                            .flex_shrink_0()
                            .text_color(rgb(p.text_muted)),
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
                            .child(TextInputElement {
                                view: cx.entity(),
                                target: InputTarget::Query,
                            }),
                    )
                    // Live "Searching..." animated SVG spinner inside textbox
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
                                .bg(rgb(p.bg_accent_amber_tint))
                                .child(
                                    svg()
                                        .path("icons/spinner.svg")
                                        .size(px(13.0))
                                        .text_color(rgb(p.accent_amber))
                                        .with_transformation(Transformation::rotate(percentage(
                                            self.spinner_phase,
                                        ))),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(p.accent_amber))
                                        .child(s.searching_badge),
                                ),
                        )
                    })
                    // Crisp SVG "X" clear button inside textbox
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
                                .text_color(rgb(p.text_secondary))
                                .hover(move |st| {
                                    st.bg(rgb(p.bg_clear_hover)).text_color(rgb(p.text_primary))
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.clear_query(window, cx);
                                }))
                                .child(
                                    svg()
                                        .path("icons/close.svg")
                                        .size(px(13.0))
                                        .text_color(rgb(p.text_secondary)),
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
                    .child(mode_btn(
                        "mode-content",
                        s.mode_content,
                        QueryMode::Content,
                        p.accent_blue,
                        cx,
                    ))
                    .child(mode_btn(
                        "mode-hybrid",
                        s.mode_hybrid,
                        QueryMode::Hybrid,
                        p.accent_amber,
                        cx,
                    ))
                    .child(mode_btn(
                        "mode-regex",
                        s.mode_regex,
                        QueryMode::Regex,
                        p.accent_violet,
                        cx,
                    ))
                    .child(mode_btn(
                        "mode-files",
                        s.mode_files,
                        QueryMode::Filename,
                        p.accent_emerald,
                        cx,
                    )),
            )
            // K7 Knowledge Map toggle pill
            .child(
                div()
                    .id("btn-view-map")
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .bg(if self.main_view == MainView::Map {
                        rgb(p.accent_emerald)
                    } else {
                        rgb(p.bg_input)
                    })
                    .border_1()
                    .border_color(if self.main_view == MainView::Map {
                        rgb(p.accent_emerald)
                    } else {
                        rgb(p.border_subtle)
                    })
                    .hover(move |st| st.border_color(rgb(p.accent_emerald)))
                    .text_xs()
                    .text_color(if self.main_view == MainView::Map {
                        rgb(p.text_on_accent)
                    } else {
                        rgb(p.text_secondary)
                    })
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        let next = if this.main_view == MainView::Map {
                            MainView::Search
                        } else {
                            MainView::Map
                        };
                        this.set_main_view(next, cx);
                    }))
                    .child(s.view_map),
            )
            // K6 Ask with Citations button
            .child(
                div()
                    .id("btn-ask-modal")
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2p5()
                    .py_1()
                    .rounded_md()
                    .bg(if self.show_ask_modal {
                        rgb(p.bg_accent_blue_tint)
                    } else {
                        rgb(p.bg_input)
                    })
                    .border_1()
                    .border_color(if self.show_ask_modal {
                        rgb(p.accent_blue)
                    } else {
                        rgb(p.border_subtle)
                    })
                    .hover(move |st| st.border_color(rgb(p.accent_blue)))
                    .text_xs()
                    .text_color(if self.show_ask_modal {
                        rgb(p.text_primary)
                    } else {
                        rgb(p.text_secondary)
                    })
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_ask_modal(window, cx);
                    }))
                    .child(s.btn_ask),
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
                        rgb(p.bg_accent_blue_tint)
                    } else {
                        rgb(p.bg_input)
                    })
                    .border_1()
                    .border_color(if active_filters > 0 {
                        rgb(p.accent_blue)
                    } else {
                        rgb(p.border_subtle)
                    })
                    .hover(move |st| st.border_color(rgb(p.accent_blue)))
                    .text_xs()
                    .text_color(if active_filters > 0 {
                        rgb(p.text_primary)
                    } else {
                        rgb(p.text_secondary)
                    })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_filters_bar(cx)))
                    .child(
                        svg()
                            .path("icons/filter.svg")
                            .size(px(13.0))
                            .text_color(if active_filters > 0 {
                                rgb(p.accent_blue)
                            } else {
                                rgb(p.text_secondary)
                            }),
                    )
                    .child(loc.filters_badge(active_filters)),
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
                        rgb(p.bg_accent_amber_tint)
                    } else if folders_open {
                        rgb(p.bg_accent_blue_tint)
                    } else {
                        rgb(p.bg_button_elevated)
                    })
                    .border_1()
                    .border_color(if is_indexing {
                        rgb(p.accent_amber)
                    } else if folders_open {
                        rgb(p.accent_blue)
                    } else {
                        rgb(p.border_subtle)
                    })
                    .hover(move |st| st.border_color(rgb(p.accent_blue)))
                    .text_xs()
                    .text_color(if is_indexing {
                        rgb(p.accent_amber)
                    } else {
                        rgb(p.text_primary)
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
                            .text_color(rgb(p.accent_amber))
                            .with_transformation(Transformation::rotate(percentage(
                                self.spinner_phase,
                            )))
                            .into_any_element()
                    } else {
                        svg()
                            .path("icons/folder-plus.svg")
                            .size(px(14.0))
                            .text_color(rgb(p.accent_blue))
                            .into_any_element()
                    })
                    .child(idx_btn_label)
                    .child(
                        svg()
                            .path("icons/chevron-down.svg")
                            .size(px(12.0))
                            .text_color(rgb(p.text_muted)),
                    )
                    .children(if folders_open {
                        Some(self.render_folders_panel(cx))
                    } else {
                        None
                    }),
            )
            // Theme toggle button (Light <-> Dark)
            .child(
                div()
                    .id("btn-theme-toggle")
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(p.bg_input))
                    .border_1()
                    .border_color(rgb(p.border_subtle))
                    .hover(move |st| st.border_color(rgb(p.accent_blue)))
                    .text_xs()
                    .text_color(rgb(p.text_secondary))
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_theme(cx);
                    }))
                    .child(
                        svg()
                            .path(if self.theme.is_dark() {
                                "icons/sun.svg"
                            } else {
                                "icons/moon.svg"
                            })
                            .size(px(14.0))
                            .text_color(if self.theme.is_dark() {
                                rgb(p.accent_amber)
                            } else {
                                rgb(p.accent_violet)
                            }),
                    )
                    .child(if self.theme.is_dark() {
                        s.theme_light
                    } else {
                        s.theme_dark
                    }),
            )
            // Language selector dropdown
            .child(
                div()
                    .id("btn-language")
                    .relative()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(if lang_open {
                        rgb(p.bg_accent_blue_tint)
                    } else {
                        rgb(p.bg_input)
                    })
                    .border_1()
                    .border_color(if lang_open {
                        rgb(p.accent_blue)
                    } else {
                        rgb(p.border_subtle)
                    })
                    .hover(move |st| st.border_color(rgb(p.accent_blue)))
                    .text_xs()
                    .text_color(if lang_open {
                        rgb(p.text_primary)
                    } else {
                        rgb(p.text_secondary)
                    })
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_dropdown(ActiveDropdown::Language, cx);
                    }))
                    .child(
                        svg()
                            .path("icons/globe.svg")
                            .size(px(14.0))
                            .text_color(if lang_open {
                                rgb(p.accent_blue)
                            } else {
                                rgb(p.text_secondary)
                            }),
                    )
                    .child(loc.short_label())
                    .child(
                        svg()
                            .path("icons/chevron-down.svg")
                            .size(px(12.0))
                            .text_color(rgb(p.text_muted)),
                    )
                    .children(lang_menu),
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
                        rgb(p.bg_accent_blue_tint)
                    } else {
                        rgb(p.bg_input)
                    })
                    .border_1()
                    .border_color(if self.show_about_modal {
                        rgb(p.accent_blue)
                    } else {
                        rgb(p.border_subtle)
                    })
                    .hover(move |st| st.border_color(rgb(p.accent_blue)))
                    .text_xs()
                    .text_color(if self.show_about_modal {
                        rgb(p.text_primary)
                    } else {
                        rgb(p.text_secondary)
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
                                rgb(p.accent_blue)
                            } else {
                                rgb(p.text_secondary)
                            }),
                    )
                    .child(s.about),
            )
    }

    fn render_about_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        let loc = self.locale;
        let s = loc.t();
        let is_license = self.about_tab == AboutTab::License;
        let tpn_lines = Arc::clone(&self.tpn_lines);
        let tpn_count = tpn_lines.len();

        deferred(
            div()
                .id("about-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(p.bg_modal_backdrop))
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
                        .bg(rgb(p.bg_panel))
                        .border_1()
                        .border_color(rgb(p.border_strong))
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
                                                                .text_color(rgb(p.text_primary))
                                                                .child("MyMagni"),
                                                        )
                                                        .child(
                                                            div()
                                                                .px_2()
                                                                .py_0p5()
                                                                .rounded_full()
                                                                .bg(rgb(p.bg_accent_blue_tint))
                                                                .border_1()
                                                                .border_color(rgb(
                                                                    p.border_accent_blue_tint,
                                                                ))
                                                                .text_xs()
                                                                .text_color(rgb(p.accent_blue))
                                                                .child(format!("v{APP_VERSION}")),
                                                        ),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(p.text_secondary))
                                                        .child(loc.about_subtitle(APP_AUTHOR)),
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
                                        .hover(move |st| st.bg(rgb(p.bg_dropdown_hover)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_about_modal(cx);
                                        }))
                                        .child(
                                            svg()
                                                .path("icons/close.svg")
                                                .size(px(14.0))
                                                .text_color(rgb(p.text_secondary)),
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
                                            rgb(p.accent_blue)
                                        } else {
                                            rgb(p.bg_input)
                                        })
                                        .border_1()
                                        .border_color(if is_license {
                                            rgb(p.accent_blue)
                                        } else {
                                            rgb(p.border_subtle)
                                        })
                                        .text_color(if is_license {
                                            rgb(p.text_on_accent)
                                        } else {
                                            rgb(p.text_secondary)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.about_tab = AboutTab::License;
                                            cx.notify();
                                        }))
                                        .child(s.tab_license),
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
                                            rgb(p.accent_blue)
                                        } else {
                                            rgb(p.bg_input)
                                        })
                                        .border_1()
                                        .border_color(if !is_license {
                                            rgb(p.accent_blue)
                                        } else {
                                            rgb(p.border_subtle)
                                        })
                                        .text_color(if !is_license {
                                            rgb(p.text_on_accent)
                                        } else {
                                            rgb(p.text_secondary)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.about_tab = AboutTab::ThirdPartyNotices;
                                            cx.notify();
                                        }))
                                        .child(s.tab_tpn),
                                ),
                        )
                        // Scrollable content body
                        .child(
                            div()
                                .w_full()
                                .h(px(330.0))
                                .rounded_md()
                                .bg(rgb(p.bg_snippet))
                                .border_1()
                                .border_color(rgb(p.border_subtle))
                                .p_3()
                                .overflow_hidden()
                                .child(if is_license {
                                    div()
                                        .id("about-license-scroll")
                                        .size_full()
                                        .overflow_y_scroll()
                                        .text_xs()
                                        .line_height(px(18.0))
                                        .text_color(rgb(p.text_primary))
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
                                                        rgb(p.accent_blue)
                                                    } else if line.starts_with("- ") {
                                                        rgb(p.text_primary)
                                                    } else if line.starts_with("---")
                                                        || line.starts_with("===")
                                                    {
                                                        rgb(p.text_tpn_divider)
                                                    } else {
                                                        rgb(p.text_secondary)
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
                                        .bg(rgb(p.bg_input))
                                        .border_1()
                                        .border_color(rgb(p.border_subtle))
                                        .hover(move |st| st.border_color(rgb(p.accent_blue)))
                                        .text_xs()
                                        .text_color(rgb(p.text_primary))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if is_license {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    LICENSE_TEXT.to_string(),
                                                ));
                                                this.toast_msg =
                                                    Some(this.locale.t().toast_copied_license.into());
                                            } else {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    THIRD_PARTY_NOTICES_TEXT.to_string(),
                                                ));
                                                this.toast_msg =
                                                    Some(this.locale.t().toast_copied_tpn.into());
                                            }
                                            cx.notify();
                                        }))
                                        .child(if is_license {
                                            s.copy_license
                                        } else {
                                            s.copy_tpn
                                        }),
                                )
                                .child(
                                    div()
                                        .id("btn-about-close")
                                        .px_3p5()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(p.accent_blue))
                                        .text_xs()
                                        .text_color(rgb(p.text_on_accent))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.close_about_modal(cx);
                                        }))
                                        .child(s.close),
                                ),
                        ),
                ),
        )
    }

    fn render_ask_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        let loc = self.locale;
        let s = loc.t();
        let cfg = &self.ask_config;
        let ep_lower = cfg.endpoint.to_ascii_lowercase();
        let active_preset = if cfg.provider == magni_ask::ProviderKind::Anthropic {
            "anthropic"
        } else if ep_lower.contains("11434") {
            "ollama"
        } else if ep_lower.contains("1234") {
            "lmstudio"
        } else if ep_lower.contains("openai.com") {
            "openai"
        } else {
            ""
        };
        let config_summary = format!(
            "{} · {} · {}",
            cfg.model,
            cfg.endpoint,
            cfg.api_key_status()
        );

        let preset_btn = |id: &'static str, label: &'static str, key: &'static str, cx: &mut Context<Self>| {
            let active = active_preset == key;
            div()
                .id(id)
                .px_2()
                .py_0p5()
                .rounded_sm()
                .bg(if active {
                    rgb(p.bg_accent_blue_tint)
                } else {
                    rgb(p.bg_input)
                })
                .border_1()
                .border_color(if active {
                    rgb(p.accent_blue)
                } else {
                    rgb(p.border_subtle)
                })
                .hover(move |st| st.border_color(rgb(p.accent_blue)))
                .text_xs()
                .text_color(if active {
                    rgb(p.text_primary)
                } else {
                    rgb(p.text_secondary)
                })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.apply_ask_preset(key, cx);
                }))
                .child(label)
        };

        let answer_text_for_copy = self.ask_result.as_ref().map(|r| r.answer.clone());

        let body_el: AnyElement = if self.ask_loading {
            div()
                .py_8()
                .flex()
                .items_center()
                .justify_center()
                .gap_2()
                .text_sm()
                .text_color(rgb(p.text_secondary))
                .child(
                    svg()
                        .path("icons/spinner.svg")
                        .size(px(16.0))
                        .text_color(rgb(p.accent_amber))
                        .with_transformation(Transformation::rotate(percentage(
                            self.spinner_phase,
                        ))),
                )
                .child(s.ask_thinking)
                .into_any_element()
        } else if let Some(err) = &self.ask_error {
            div()
                .p_3()
                .rounded_md()
                .bg(rgb(p.bg_danger_tint))
                .border_1()
                .border_color(rgb(p.border_danger))
                .text_xs()
                .text_color(rgb(p.text_danger))
                .child(err.clone())
                .into_any_element()
        } else if let Some(res) = &self.ask_result {
            let mut src_rows: Vec<AnyElement> = Vec::with_capacity(res.sources.len());
            for src in &res.sources {
                let cited = res.cited_indices.contains(&src.index);
                let open_path = src.full_path.clone();
                let open_line = (src.line_start > 0).then_some(src.line_start as u64);
                let loc_label = {
                    let lines = if src.line_end > src.line_start {
                        format!("L{}-{}", src.line_start, src.line_end)
                    } else if src.line_start > 0 {
                        format!("L{}", src.line_start)
                    } else {
                        String::new()
                    };
                    match (src.anchor.as_deref().filter(|a| !a.is_empty()), lines.is_empty()) {
                        (Some(a), false) => format!("{a} · {lines}"),
                        (Some(a), true) => a.to_string(),
                        (None, false) => lines,
                        (None, true) => String::new(),
                    }
                };
                let preview_line = src
                    .excerpt
                    .lines()
                    .find(|l| !l.trim().is_empty())
                    .map(|l| l.trim().to_string())
                    .unwrap_or_default();
                src_rows.push(
                    div()
                        .id(("ask-src", src.index))
                        .px_2p5()
                        .py_2()
                        .rounded_md()
                        .bg(rgb(p.bg_window))
                        .border_1()
                        .border_color(if cited {
                            rgb(p.accent_amber)
                        } else {
                            rgb(p.border_subtle)
                        })
                        .hover(move |st| st.border_color(rgb(p.accent_blue)))
                        .cursor_pointer()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .on_click(move |_, _, _| {
                            open_hit_path(&open_path, open_line);
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(if cited {
                                                    rgb(p.bg_accent_amber_tint)
                                                } else {
                                                    rgb(p.bg_meta_pill)
                                                })
                                                .text_xs()
                                                .text_color(if cited {
                                                    rgb(p.accent_amber)
                                                } else {
                                                    rgb(p.text_secondary)
                                                })
                                                .child(format!("[{}]", src.index)),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(rgb(p.text_primary))
                                                .child(src.file_name.clone()),
                                        )
                                        .when(!loc_label.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .flex_shrink_0()
                                                    .px_1p5()
                                                    .py_0p5()
                                                    .rounded_sm()
                                                    .bg(rgb(p.bg_meta_pill))
                                                    .text_xs()
                                                    .text_color(rgb(p.text_secondary))
                                                    .child(loc_label),
                                            )
                                        })
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(rgb(p.text_muted))
                                                .truncate()
                                                .child(src.rel_path.clone()),
                                        ),
                                )
                                .when(cited, |el| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(rgb(p.accent_amber))
                                            .child(s.ask_cited_badge),
                                    )
                                }),
                        )
                        .when(!preview_line.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(p.text_muted))
                                    .truncate()
                                    .child(preview_line),
                            )
                        })
                        .into_any_element(),
                );
            }

            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .p_3()
                        .rounded_md()
                        .bg(rgb(p.bg_window))
                        .border_1()
                        .border_color(rgb(p.border_subtle))
                        .text_sm()
                        .line_height(px(21.0))
                        .text_color(rgb(p.text_primary))
                        .child(res.answer.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1p5()
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(p.text_secondary))
                                .child(loc.ask_sources_header(
                                    res.sources.len(),
                                    res.cited_indices.len(),
                                    &res.model,
                                    res.elapsed_ms,
                                )),
                        )
                        .children(src_rows),
                )
                .into_any_element()
        } else {
            div()
                .py_6()
                .px_2()
                .flex()
                .flex_col()
                .gap_1p5()
                .text_xs()
                .text_color(rgb(p.text_muted))
                .child(s.ask_empty_hint)
                .child(s.ask_config_hint)
                .into_any_element()
        };

        deferred(
            div()
                .id("ask-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(p.bg_modal_backdrop))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.close_ask_modal(window, cx);
                }))
                .child(
                    div()
                        .id("ask-modal-card")
                        .w(px(740.0))
                        .max_h(px(640.0))
                        .p_5()
                        .rounded_lg()
                        .bg(rgb(p.bg_panel))
                        .border_1()
                        .border_color(rgb(p.border_strong))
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
                        // Header
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_base()
                                        .text_color(rgb(p.text_primary))
                                        .child(s.ask_title),
                                )
                                .child(
                                    div()
                                        .id("btn-ask-close-x")
                                        .size(px(24.0))
                                        .rounded_sm()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .hover(move |st| st.bg(rgb(p.bg_hover)))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_ask_modal(window, cx);
                                        }))
                                        .child(
                                            svg()
                                                .path("icons/close.svg")
                                                .size(px(14.0))
                                                .text_color(rgb(p.text_secondary)),
                                        ),
                                ),
                        )
                        // Provider presets + active endpoint/model summary
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .child(preset_btn("ask-preset-ollama", "Ollama", "ollama", cx))
                                        .child(preset_btn("ask-preset-lmstudio", "LM Studio", "lmstudio", cx))
                                        .child(preset_btn("ask-preset-openai", "OpenAI", "openai", cx))
                                        .child(preset_btn("ask-preset-anthropic", "Anthropic", "anthropic", cx)),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_right()
                                        .text_xs()
                                        .text_color(rgb(p.text_muted))
                                        .truncate()
                                        .child(config_summary),
                                ),
                        )
                        // Question input + submit button
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .id("ask-input-box")
                                        .flex_1()
                                        .h(px(36.0))
                                        .px_3()
                                        .rounded_md()
                                        .bg(rgb(p.bg_input))
                                        .border_1()
                                        .border_color(if self.active_input == InputTarget::Ask {
                                            rgb(p.accent_blue)
                                        } else {
                                            rgb(p.border_subtle)
                                        })
                                        .flex()
                                        .items_center()
                                        .cursor(CursorStyle::IBeam)
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(Self::on_ask_input_mouse_down),
                                        )
                                        .child(TextInputElement {
                                            view: cx.entity().clone(),
                                            target: InputTarget::Ask,
                                        }),
                                )
                                .child(
                                    div()
                                        .id("btn-ask-submit")
                                        .flex_shrink_0()
                                        .h(px(36.0))
                                        .px_4()
                                        .rounded_md()
                                        .bg(rgb(p.accent_blue))
                                        .flex()
                                        .items_center()
                                        .text_xs()
                                        .text_color(rgb(p.text_on_accent))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.submit_ask(cx);
                                        }))
                                        .child(s.ask_submit),
                                ),
                        )
                        // Scrollable answer + cited sources
                        .child(
                            div()
                                .id("ask-modal-scroll")
                                .flex_1()
                                .min_h(px(140.0))
                                .max_h(px(410.0))
                                .overflow_y_scroll()
                                .child(body_el),
                        )
                        // Footer
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div().when_some(answer_text_for_copy, |el, txt| {
                                        el.child(
                                            div()
                                                .id("btn-ask-copy")
                                                .px_3()
                                                .py_1()
                                                .rounded_md()
                                                .bg(rgb(p.bg_input))
                                                .border_1()
                                                .border_color(rgb(p.border_subtle))
                                                .hover(move |st| {
                                                    st.border_color(rgb(p.accent_blue))
                                                })
                                                .text_xs()
                                                .text_color(rgb(p.text_primary))
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(txt.clone()),
                                                    );
                                                    this.toast_msg = Some(
                                                        this.locale.t().ask_toast_copied.into(),
                                                    );
                                                    cx.notify();
                                                }))
                                                .child(s.ask_copy_answer),
                                        )
                                    }),
                                )
                                .child(
                                    div()
                                        .id("btn-ask-close")
                                        .px_3p5()
                                        .py_1()
                                        .rounded_md()
                                        .bg(rgb(p.bg_input))
                                        .border_1()
                                        .border_color(rgb(p.border_subtle))
                                        .hover(move |st| st.border_color(rgb(p.accent_blue)))
                                        .text_xs()
                                        .text_color(rgb(p.text_primary))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.close_ask_modal(window, cx);
                                        }))
                                        .child(s.close),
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
        let p = self.palette();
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
                        .bg(rgb(p.bg_dropdown))
                        .border_1()
                        .border_color(rgb(p.border_strong))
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
        &self,
        id: &'static str,
        label: impl Into<SharedString>,
        selected: bool,
        on_pick: impl Fn(&mut Self, &ClickEvent, &mut Window, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = self.palette();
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
                rgb(p.bg_accent_blue_tint)
            } else {
                rgb(p.bg_dropdown)
            })
            .text_color(if selected {
                rgb(p.text_primary)
            } else {
                rgb(p.text_secondary)
            })
            .hover(move |st| st.bg(rgb(p.bg_dropdown_hover)).text_color(rgb(p.text_primary)))
            .on_click(cx.listener(on_pick))
            .child(label)
            .when(selected, |el| {
                el.child(
                    svg()
                        .path("icons/check.svg")
                        .size(px(12.0))
                        .flex_shrink_0()
                        .text_color(rgb(p.accent_blue)),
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
        let p = self.palette();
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
                rgb(p.bg_accent_blue_tint)
            } else {
                rgb(p.bg_control)
            })
            .border_1()
            .border_color(if is_open || active {
                rgb(accent)
            } else {
                rgb(p.border_subtle)
            })
            .hover(move |st| st.border_color(rgb(accent)))
            .text_xs()
            .text_color(if is_open || active {
                rgb(p.text_primary)
            } else {
                rgb(p.text_secondary)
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
                        rgb(p.text_muted)
                    }),
            )
    }

    fn render_filter_bar(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.show_filters {
            return None;
        }

        let p = self.palette();
        let loc = self.locale;
        let s = loc.t();

        let type_active = self.folders_only || self.file_category != FileCategory::All;
        let type_label = loc.type_trigger(self.folders_only, self.file_category);
        let date_active = self.date_preset != DatePreset::Any;
        let size_active = self.size_preset != SizePreset::Any;
        let sort_active = self.sort_order != SortOrder::Relevance;
        let has_any = self.active_filter_count() > 0;

        // Build dropdown menus only when open
        let type_menu = (self.open_dropdown == Some(ActiveDropdown::Type)).then(|| {
            let items = vec![
                self.render_menu_option(
                    "opt-type-all",
                    s.type_menu_all,
                    !self.folders_only && self.file_category == FileCategory::All,
                    |this, _, _, cx| this.set_category(FileCategory::All, cx),
                    cx,
                ),
                self.render_menu_option(
                    "opt-type-code",
                    s.type_menu_code,
                    !self.folders_only && self.file_category == FileCategory::Code,
                    |this, _, _, cx| this.set_category(FileCategory::Code, cx),
                    cx,
                ),
                self.render_menu_option(
                    "opt-type-docs",
                    s.type_menu_docs,
                    !self.folders_only && self.file_category == FileCategory::Documents,
                    |this, _, _, cx| this.set_category(FileCategory::Documents, cx),
                    cx,
                ),
                self.render_menu_option(
                    "opt-type-cfg",
                    s.type_menu_config,
                    !self.folders_only && self.file_category == FileCategory::Config,
                    |this, _, _, cx| this.set_category(FileCategory::Config, cx),
                    cx,
                ),
                self.render_menu_option(
                    "opt-type-img",
                    s.type_menu_images,
                    !self.folders_only && self.file_category == FileCategory::Images,
                    |this, _, _, cx| this.set_category(FileCategory::Images, cx),
                    cx,
                ),
                self.render_menu_option(
                    "opt-type-media",
                    s.type_menu_media,
                    !self.folders_only && self.file_category == FileCategory::Media,
                    |this, _, _, cx| this.set_category(FileCategory::Media, cx),
                    cx,
                ),
                self.render_menu_option(
                    "opt-type-arch",
                    s.type_menu_archives,
                    !self.folders_only && self.file_category == FileCategory::Archives,
                    |this, _, _, cx| this.set_category(FileCategory::Archives, cx),
                    cx,
                ),
                self.render_menu_option(
                    "opt-type-folders",
                    s.type_menu_folders,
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
                    self.render_menu_option(
                        id,
                        preset.menu_label(loc),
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
                    self.render_menu_option(
                        id,
                        preset.menu_label(loc),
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
                ("opt-sort-rel", SortOrder::Relevance),
                ("opt-sort-new", SortOrder::Newest),
                ("opt-sort-old", SortOrder::Oldest),
                ("opt-sort-big", SortOrder::Largest),
                ("opt-sort-small", SortOrder::Smallest),
                ("opt-sort-name", SortOrder::NameAsc),
            ];
            let items = options
                .into_iter()
                .map(|(id, order)| {
                    self.render_menu_option(
                        id,
                        loc.sort_menu_label(order),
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
                .bg(rgb(p.bg_filter_bar))
                .border_b_1()
                .border_color(rgb(p.border_subtle))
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
                                p.accent_blue,
                                cx,
                            )
                            .children(type_menu),
                        )
                        .child(
                            self.render_dropdown_trigger(
                                "dd-date",
                                ActiveDropdown::Date,
                                self.date_preset.trigger_label(loc).to_string(),
                                date_active,
                                p.accent_blue,
                                cx,
                            )
                            .children(date_menu),
                        )
                        .child(
                            self.render_dropdown_trigger(
                                "dd-size",
                                ActiveDropdown::Size,
                                self.size_preset.trigger_label(loc).to_string(),
                                size_active,
                                p.accent_blue,
                                cx,
                            )
                            .children(size_menu),
                        )
                        .child(
                            self.render_dropdown_trigger(
                                "dd-sort",
                                ActiveDropdown::Sort,
                                loc.sort_trigger(self.sort_order),
                                sort_active,
                                p.accent_violet,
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
                                    rgb(p.bg_accent_blue_tint)
                                } else {
                                    rgb(p.bg_control)
                                })
                                .border_1()
                                .border_color(if self.case_sensitive {
                                    rgb(p.accent_blue)
                                } else {
                                    rgb(p.border_subtle)
                                })
                                .hover(move |st| st.border_color(rgb(p.accent_blue)))
                                .text_xs()
                                .text_color(if self.case_sensitive {
                                    rgb(p.text_primary)
                                } else {
                                    rgb(p.text_secondary)
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_case_sensitive(cx)
                                }))
                                .child(s.match_case),
                        )
                        .child(
                            div()
                                .id("online-toggle")
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .bg(if self.online_only {
                                    rgb(p.bg_accent_emerald_tint)
                                } else {
                                    rgb(p.bg_control)
                                })
                                .border_1()
                                .border_color(if self.online_only {
                                    rgb(p.accent_emerald)
                                } else {
                                    rgb(p.border_subtle)
                                })
                                .hover(move |st| st.border_color(rgb(p.accent_blue)))
                                .text_xs()
                                .text_color(if self.online_only {
                                    rgb(p.accent_emerald)
                                } else {
                                    rgb(p.text_secondary)
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.toggle_online_only(cx)
                                }))
                                .child(if self.online_only {
                                    s.offline_drives_off
                                } else {
                                    s.offline_drives_on
                                }),
                        )
                        .when(has_any, |el| {
                            el.child(
                                div()
                                    .id("filter-reset")
                                    .px_2p5()
                                    .py_1()
                                    .rounded_sm()
                                    .bg(rgb(p.bg_danger_tint))
                                    .border_1()
                                    .border_color(rgb(p.border_danger_hover))
                                    .text_xs()
                                    .text_color(rgb(p.text_danger))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.reset_filters(cx)
                                    }))
                                    .child(s.reset),
                            )
                        }),
                ),
        )
    }

    /// Floating manager listing all indexed folders/drives, live-watch state, re-index, remove, and add.
    fn render_folders_panel(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        let loc = self.locale;
        let s = loc.t();
        let is_indexing = self.indexing_progress.is_some();
        let watchers_active = self.active_watchers;

        let mut rows: Vec<gpui::AnyElement> = Vec::new();
        if self.volumes.is_empty() {
            rows.push(
                div()
                    .px_3()
                    .py_4()
                    .text_xs()
                    .text_color(rgb(p.text_muted))
                    .child(s.folders_empty)
                    .into_any_element(),
            );
        } else {
            for (idx, vol) in self.volumes.iter().enumerate() {
                let vid_remove = vol.id.clone();
                let path_reindex = vol.mount_point.clone();
                let path_semantic = vol.mount_point.clone();
                let online = vol.online;
                let path_str = vol.last_mount_point.display().to_string();
                let vol_mcp_path = vol
                    .mount_point
                    .clone()
                    .unwrap_or_else(|| vol.last_mount_point.clone());
                let mcp_enabled = self.mcp_config.is_directly_exposed(&vol_mcp_path);
                let sem_root = self.semantic_status.as_ref().and_then(|st| {
                    let norm = normalize_path_key(&path_str);
                    st.roots
                        .iter()
                        .find(|r| normalize_path_key(&r.path) == norm)
                });
                let sem_enabled = sem_root.is_some();
                let synced_str = format_datetime_short(vol.last_indexed_ms);
                let fs_str = vol.filesystem.to_string();
                let stats_line = match sem_root {
                    Some(sr) => format!(
                        "{} · {}",
                        loc.volume_stats(vol.indexed_files, &fs_str, &synced_str),
                        loc.semantic_summary(sr.chunks, sr.pending)
                    ),
                    None => loc.volume_stats(vol.indexed_files, &fs_str, &synced_str),
                };

                rows.push(
                    div()
                        .id(("vol-row", idx))
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(rgb(p.border_row_divider))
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
                                                    rgb(p.accent_emerald)
                                                } else {
                                                    rgb(p.accent_amber)
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(p.text_primary))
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
                                                    rgb(p.bg_accent_emerald_tint)
                                                } else {
                                                    rgb(p.bg_accent_amber_tint)
                                                })
                                                .text_xs()
                                                .line_height(px(12.0))
                                                .text_color(if online {
                                                    rgb(p.accent_emerald)
                                                } else {
                                                    rgb(p.accent_amber)
                                                })
                                                .child(if online {
                                                    s.badge_auto_watch
                                                } else {
                                                    s.badge_offline
                                                }),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(p.text_secondary))
                                        .truncate()
                                        .child(path_str),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(p.text_muted))
                                        .child(stats_line),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .id(("vol-mcp", idx))
                                        .px_2()
                                        .py_1()
                                        .rounded_sm()
                                        .bg(if mcp_enabled {
                                            rgb(p.bg_accent_emerald_tint)
                                        } else {
                                            rgb(p.bg_input)
                                        })
                                        .border_1()
                                        .border_color(if mcp_enabled {
                                            rgb(p.accent_emerald)
                                        } else {
                                            rgb(p.border_subtle)
                                        })
                                        .hover(move |st| {
                                            st.border_color(rgb(p.accent_emerald))
                                                .text_color(rgb(p.text_primary))
                                        })
                                        .text_xs()
                                        .text_color(if mcp_enabled {
                                            rgb(p.accent_emerald)
                                        } else {
                                            rgb(p.text_secondary)
                                        })
                                        .whitespace_nowrap()
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_mcp_folder(vol_mcp_path.clone(), cx);
                                        }))
                                        .child(if mcp_enabled { s.mcp_on } else { s.mcp_off }),
                                )
                                .when_some(path_semantic, |el, mp| {
                                    el.child(
                                        div()
                                            .id(("vol-semantic", idx))
                                            .px_2()
                                            .py_1()
                                            .rounded_sm()
                                            .bg(if sem_enabled {
                                                rgb(p.bg_accent_amber_tint)
                                            } else {
                                                rgb(p.bg_input)
                                            })
                                            .border_1()
                                            .border_color(if sem_enabled {
                                                rgb(p.accent_amber)
                                            } else {
                                                rgb(p.border_subtle)
                                            })
                                            .hover(move |st| {
                                                st.border_color(rgb(p.accent_amber))
                                                    .text_color(rgb(p.text_primary))
                                            })
                                            .text_xs()
                                            .text_color(if sem_enabled {
                                                rgb(p.accent_amber)
                                            } else {
                                                rgb(p.text_secondary)
                                            })
                                            .whitespace_nowrap()
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.backend
                                                    .set_semantic_root(mp.clone(), !sem_enabled);
                                                cx.notify();
                                            }))
                                            .child(if sem_enabled {
                                                s.semantic_on
                                            } else {
                                                s.semantic_off
                                            }),
                                    )
                                })
                                .when_some(path_reindex, |el, mp| {
                                    el.child(
                                        div()
                                            .id(("vol-sync", idx))
                                            .px_2()
                                            .py_1()
                                            .rounded_sm()
                                            .bg(rgb(p.bg_input))
                                            .border_1()
                                            .border_color(rgb(p.border_subtle))
                                            .hover(move |st| {
                                                st.border_color(rgb(p.accent_blue))
                                                    .text_color(rgb(p.text_primary))
                                            })
                                            .text_xs()
                                            .text_color(rgb(p.text_secondary))
                                            .whitespace_nowrap()
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_dropdown = None;
                                                this.backend.index_path(mp.clone());
                                                cx.notify();
                                            }))
                                            .child(s.btn_reindex),
                                    )
                                })
                                .child(
                                    div()
                                        .id(("vol-remove", idx))
                                        .px_2()
                                        .py_1()
                                        .rounded_sm()
                                        .bg(rgb(p.bg_danger_tint))
                                        .border_1()
                                        .border_color(rgb(p.border_danger))
                                        .hover(move |st| st.border_color(rgb(p.border_danger_hover)))
                                        .text_xs()
                                        .text_color(rgb(p.text_danger))
                                        .whitespace_nowrap()
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.backend.remove_volume(vid_remove.clone());
                                            cx.notify();
                                        }))
                                        .child(s.btn_remove),
                                ),
                        )
                        .into_any_element(),
                );
            }
        }

        // Custom MCP paths that aren't one of the top-level volume rows (e.g. exposed subfolders).
        let vol_keys: Vec<String> = self
            .volumes
            .iter()
            .map(|v| {
                normalize_mcp_key(
                    v.mount_point
                        .as_deref()
                        .unwrap_or(v.last_mount_point.as_path()),
                )
            })
            .collect();
        let extra_mcp_chips: Vec<AnyElement> = self
            .mcp_config
            .exposed
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                let k = normalize_mcp_key(p);
                !vol_keys.iter().any(|vk| vk == &k)
            })
            .map(|(i, path)| {
                let rm_path = path.clone();
                let label = format!("{} ×", short_scope_name(path));
                div()
                    .id(("mcp-sub-chip", i))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(rgb(p.bg_accent_emerald_tint))
                    .border_1()
                    .border_color(rgb(p.accent_emerald))
                    .text_xs()
                    .text_color(rgb(p.accent_emerald))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.unexpose_mcp_folder(rm_path.clone(), cx);
                    }))
                    .child(label)
                    .into_any_element()
            })
            .collect();
        let mcp_exposed_count = self.mcp_config.exposed.len();

        deferred(
            anchored()
                .snap_to_window_with_margin(px(12.0))
                .offset(point(px(0.0), px(32.0)))
                .child(
                    div()
                        .id("folders-manager-panel")
                        .w(px(700.0))
                        .rounded_md()
                        .bg(rgb(p.bg_dropdown))
                        .border_1()
                        .border_color(rgb(p.border_strong))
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
                                .bg(rgb(p.bg_dropdown_header))
                                .border_b_1()
                                .border_color(rgb(p.border_subtle))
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
                                                .text_color(rgb(p.text_primary))
                                                .truncate()
                                                .child(s.folders_title),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(p.text_muted))
                                                .truncate()
                                                .child(loc.watching_subtitle(watchers_active)),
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
                                                .bg(rgb(p.bg_input))
                                                .border_1()
                                                .border_color(rgb(p.border_subtle))
                                                .hover(move |st| st.border_color(rgb(p.accent_blue)))
                                                .text_xs()
                                                .text_color(rgb(p.text_secondary))
                                                .whitespace_nowrap()
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.open_dropdown = None;
                                                    this.backend.sync_all_online();
                                                    cx.notify();
                                                }))
                                                .child(if is_indexing {
                                                    s.syncing
                                                } else {
                                                    s.sync_all
                                                }),
                                        )
                                        .child(
                                            div()
                                                .id("panel-add-folder")
                                                .flex_shrink_0()
                                                .px_2p5()
                                                .py_1()
                                                .rounded_sm()
                                                .bg(rgb(p.accent_blue))
                                                .text_xs()
                                                .text_color(rgb(p.text_on_accent))
                                                .whitespace_nowrap()
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.open_dropdown = None;
                                                    this.prompt_index_folder(cx);
                                                }))
                                                .child(s.add_folder),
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
                        )
                        // K5 MCP access footer (toggle subfolders + live status)
                        .child(
                            div()
                                .px_3()
                                .py_2()
                                .bg(rgb(p.bg_dropdown_header))
                                .border_t_1()
                                .border_color(rgb(p.border_subtle))
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .text_color(if mcp_exposed_count > 0 {
                                                    rgb(p.accent_emerald)
                                                } else {
                                                    rgb(p.text_muted)
                                                })
                                                .truncate()
                                                .child(loc.mcp_exposed_summary(mcp_exposed_count)),
                                        )
                                        .child(
                                            div()
                                                .id("mcp-expose-subfolder")
                                                .flex_shrink_0()
                                                .px_2()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(rgb(p.bg_input))
                                                .border_1()
                                                .border_color(rgb(p.border_subtle))
                                                .hover(move |st| {
                                                    st.border_color(rgb(p.accent_emerald))
                                                        .text_color(rgb(p.text_primary))
                                                })
                                                .text_xs()
                                                .text_color(rgb(p.text_secondary))
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.prompt_expose_mcp_subfolder(cx);
                                                }))
                                                .child(s.mcp_expose_subfolder),
                                        ),
                                )
                                .when(!extra_mcp_chips.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .gap_1()
                                            .children(extra_mcp_chips),
                                    )
                                }),
                        )
                        // K4 semantic status footer
                        .when_some(self.semantic_status.clone(), |el, st| {
                            let pending: u64 = st.roots.iter().map(|r| r.pending).sum();
                            let (model_label, show_setup, is_err) = match &st.model {
                                ModelState::Missing => (s.semantic_model_missing.to_string(), true, false),
                                ModelState::Downloading { done, total } => {
                                    (loc.semantic_downloading(*done, *total), false, false)
                                }
                                ModelState::Ready => (s.semantic_model_ready.to_string(), false, false),
                                ModelState::Loaded => (s.semantic_model_loaded.to_string(), false, false),
                                ModelState::Failed { message } => {
                                    (format!("{} ({message})", s.semantic_model_missing), true, true)
                                }
                            };
                            let detail = if st.paused_on_battery {
                                format!(
                                    "{} · {}",
                                    loc.semantic_summary(st.total_chunks, pending),
                                    s.semantic_paused_battery
                                )
                            } else if st.total_chunks > 0 || pending > 0 {
                                loc.semantic_summary(st.total_chunks, pending)
                            } else {
                                String::new()
                            };
                            el.child(
                                div()
                                    .px_3()
                                    .py_2()
                                    .bg(rgb(p.bg_dropdown_header))
                                    .border_t_1()
                                    .border_color(rgb(p.border_subtle))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(if is_err {
                                                rgb(p.text_danger)
                                            } else {
                                                rgb(p.text_muted)
                                            })
                                            .truncate()
                                            .child(if detail.is_empty() {
                                                model_label
                                            } else {
                                                format!("{model_label} · {detail}")
                                            }),
                                    )
                                    .when(show_setup, |el| {
                                        el.child(
                                            div()
                                                .id("panel-semantic-setup")
                                                .flex_shrink_0()
                                                .px_2()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(rgb(p.bg_accent_amber_tint))
                                                .border_1()
                                                .border_color(rgb(p.accent_amber))
                                                .text_xs()
                                                .text_color(rgb(p.accent_amber))
                                                .whitespace_nowrap()
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.backend.semantic_setup();
                                                    cx.notify();
                                                }))
                                                .child(s.semantic_setup_btn),
                                        )
                                    }),
                            )
                        }),
                ),
        )
        .with_priority(20)
    }

    /// Preview display dropdown for surrounding context lines (belongs to Preview display, not Filters).
    fn render_context_display_dropdown(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        let loc = self.locale;
        let label = loc.context_trigger(self.context_lines);

        let menu = (self.open_dropdown == Some(ActiveDropdown::Context)).then(|| {
            let options = [
                ("opt-ctx-0", 0usize),
                ("opt-ctx-1", 1usize),
                ("opt-ctx-2", 2usize),
                ("opt-ctx-4", 4usize),
                ("opt-ctx-8", 8usize),
            ];
            let items = options
                .into_iter()
                .map(|(id, n)| {
                    self.render_menu_option(
                        id,
                        loc.context_option(n),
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
            p.accent_blue,
            cx,
        )
        .children(menu)
    }

    /// Live progress bar banner rendered directly under the top bar while indexing a folder/drive.
    fn render_indexing_progress_bar(&self) -> Option<impl IntoElement> {
        let prog = self.indexing_progress.as_ref()?;
        let p = self.palette();
        let loc = self.locale;
        let s = loc.t();
        let folder_name = prog
            .path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| prog.path.display().to_string());
        let stage_text = loc.indexing_stage(prog.stage);

        let (pct_frac, detail) = if prog.total > 0 {
            let frac = (prog.done as f32 / prog.total as f32).clamp(0.02, 1.0);
            let pct = (frac * 100.0).round() as u64;
            (
                frac,
                format!(
                    "{} — {} ({} / {} · {}%)",
                    folder_name, stage_text, prog.done, prog.total, pct
                ),
            )
        } else {
            // Smooth indeterminate pulse width while initial directory scan runs
            let pulse = 0.25 + 0.35 * ((self.spinner_phase * std::f32::consts::TAU).sin() * 0.5 + 0.5);
            (pulse, format!("{} — {}", folder_name, stage_text))
        };

        Some(
            div()
                .w_full()
                .px_4()
                .py_1p5()
                .bg(rgb(p.bg_progress_bar))
                .border_b_1()
                .border_color(rgb(p.border_subtle))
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
                                .text_color(rgb(p.text_primary))
                                .child(
                                    svg()
                                        .path("icons/spinner.svg")
                                        .size(px(12.0))
                                        .text_color(rgb(p.accent_blue))
                                        .with_transformation(Transformation::rotate(percentage(
                                            self.spinner_phase,
                                        ))),
                                )
                                .child(detail),
                        )
                        .child(
                            div()
                                .text_color(rgb(p.text_muted))
                                .child(s.indexing_keep_searching),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(4.0))
                        .rounded_full()
                        .bg(rgb(p.bg_progress_track))
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(pct_frac))
                                .rounded_full()
                                .bg(rgb(p.accent_blue)),
                        ),
                ),
        )
    }

    /// K7: Interactive GPU Knowledge Map (force-directed graph + layer controls + Node Inspector).
    fn render_knowledge_map_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        let loc = self.locale;
        let s = loc.t();
        let stats = &self.map_state.graph.stats;
        let view_entity = cx.entity().clone();
        let theme = self.theme;
        let filter_query = self.query.text.clone();

        let toggle_pill = |id: &'static str,
                           label: &'static str,
                           on: bool,
                           accent: u32,
                           handler: fn(&mut Self, &mut Context<Self>),
                           cx: &mut Context<Self>| {
            div()
                .id(id)
                .px_2()
                .py_0p5()
                .rounded_sm()
                .bg(if on {
                    rgb(p.bg_accent_blue_tint)
                } else {
                    rgb(p.bg_input)
                })
                .border_1()
                .border_color(if on {
                    rgb(accent)
                } else {
                    rgb(p.border_subtle)
                })
                .hover(move |st| st.border_color(rgb(accent)))
                .text_xs()
                .text_color(if on {
                    rgb(p.text_primary)
                } else {
                    rgb(p.text_muted)
                })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| handler(this, cx)))
                .child(label)
        };

        let scope_label = match &self.map_scope {
            None => s.map_scope_all.to_string(),
            Some(path) => format!("{}{}", s.map_scope_prefix, short_scope_name(path)),
        };
        let scope_menu = (self.open_dropdown == Some(ActiveDropdown::MapScope)).then(|| {
            let mut items: Vec<AnyElement> = Vec::new();
            items.push(self.render_menu_option(
                "map-scope-all",
                s.map_scope_all_option,
                self.map_scope.is_none(),
                |this, _, _, cx| this.set_map_scope(None, cx),
                cx,
            ));

            let mut scope_matched_volume = self.map_scope.is_none();
            for (idx, vol) in self.volumes.iter().enumerate() {
                let vol_path = vol
                    .mount_point
                    .clone()
                    .unwrap_or_else(|| vol.last_mount_point.clone());
                let is_sel = self.map_scope.as_ref().is_some_and(|sp| {
                    normalize_path_key(&sp.to_string_lossy())
                        == normalize_path_key(&vol_path.to_string_lossy())
                });
                if is_sel {
                    scope_matched_volume = true;
                }
                let display = short_scope_name(&vol_path);
                let sub = vol_path.to_string_lossy().to_string();
                let pick_path = vol_path.clone();
                items.push(
                    div()
                        .id(("map-scope-vol", idx))
                        .px_2p5()
                        .py_1p5()
                        .mx_1()
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .cursor_pointer()
                        .bg(if is_sel {
                            rgb(p.bg_accent_blue_tint)
                        } else {
                            rgb(p.bg_dropdown)
                        })
                        .hover(move |st| st.bg(rgb(p.bg_dropdown_hover)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_map_scope(Some(pick_path.clone()), cx);
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(if is_sel {
                                            rgb(p.text_primary)
                                        } else {
                                            rgb(p.text_secondary)
                                        })
                                        .truncate()
                                        .child(display),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(p.text_muted))
                                        .truncate()
                                        .child(sub),
                                ),
                        )
                        .when(is_sel, |el| {
                            el.child(
                                svg()
                                    .path("icons/check.svg")
                                    .size(px(12.0))
                                    .flex_shrink_0()
                                    .text_color(rgb(p.accent_blue)),
                            )
                        })
                        .into_any_element(),
                );
            }

            // If a nested subfolder is currently selected, show it clearly as checked.
            if !scope_matched_volume {
                if let Some(custom) = self.map_scope.clone() {
                    let display = short_scope_name(&custom);
                    let sub = custom.to_string_lossy().to_string();
                    items.push(
                        div()
                            .id("map-scope-custom")
                            .px_2p5()
                            .py_1p5()
                            .mx_1()
                            .rounded_sm()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .bg(rgb(p.bg_accent_blue_tint))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(p.text_primary))
                                            .truncate()
                                            .child(display),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(p.text_muted))
                                            .truncate()
                                            .child(sub),
                                    ),
                            )
                            .child(
                                svg()
                                    .path("icons/check.svg")
                                    .size(px(12.0))
                                    .flex_shrink_0()
                                    .text_color(rgb(p.accent_blue)),
                            )
                            .into_any_element(),
                    );
                }
            }

            items.push(
                div()
                    .my_1()
                    .mx_2()
                    .h(px(1.0))
                    .bg(rgb(p.border_subtle))
                    .into_any_element(),
            );
            items.push(self.render_menu_option(
                "map-scope-pick",
                s.map_scope_pick_subfolder,
                false,
                |this, _, _, cx| this.prompt_map_scope_folder(cx),
                cx,
            ));

            self.render_dropdown_menu("menu-map-scope", 280.0, items)
        });

        let toolbar = div()
            .px_4()
            .py_1p5()
            .bg(rgb(p.bg_filter_bar))
            .border_b_1()
            .border_color(rgb(p.border_subtle))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        self.render_dropdown_trigger(
                            "dd-map-scope",
                            ActiveDropdown::MapScope,
                            scope_label,
                            self.map_scope.is_some(),
                            p.accent_emerald,
                            cx,
                        )
                        .children(scope_menu),
                    )
                    .child(
                        div()
                            .w(px(1.0))
                            .h(px(14.0))
                            .mx_0p5()
                            .bg(rgb(p.border_subtle)),
                    )
                    .child(toggle_pill(
                        "map-tog-topics",
                        s.map_toggle_topics,
                        self.map_state.show_topics,
                        p.accent_amber,
                        |this, cx| {
                            this.map_state.show_topics = !this.map_state.show_topics;
                            this.request_knowledge_map(false);
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(toggle_pill(
                        "map-tog-links",
                        s.map_toggle_links,
                        self.map_state.show_links,
                        p.accent_blue,
                        |this, cx| {
                            this.map_state.show_links = !this.map_state.show_links;
                            this.request_knowledge_map(false);
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(toggle_pill(
                        "map-tog-similar",
                        s.map_toggle_similar,
                        self.map_state.show_similar,
                        p.accent_violet,
                        |this, cx| {
                            this.map_state.show_similar = !this.map_state.show_similar;
                            this.request_knowledge_map(false);
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(toggle_pill(
                        "map-tog-orphans",
                        s.map_toggle_orphans,
                        self.map_state.show_orphans,
                        p.accent_emerald,
                        |this, cx| {
                            this.map_state.show_orphans = !this.map_state.show_orphans;
                            this.request_knowledge_map(false);
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(toggle_pill(
                        "map-tog-labels",
                        s.map_toggle_labels,
                        self.map_state.show_labels,
                        p.accent_blue,
                        |this, cx| {
                            this.map_state.show_labels = !this.map_state.show_labels;
                            cx.notify();
                        },
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(p.text_muted))
                            .child(loc.map_stats(
                                stats.total_files,
                                stats.topic_nodes,
                                self.map_state.graph.edges.len(),
                            )),
                    )
                    .child(
                        div()
                            .id("map-btn-fit")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgb(p.bg_input))
                            .border_1()
                            .border_color(rgb(p.border_subtle))
                            .hover(move |st| st.border_color(rgb(p.accent_blue)))
                            .text_xs()
                            .text_color(rgb(p.text_secondary))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(b) = this.map_state.last_bounds {
                                    this.map_state.fit_to_bounds(b);
                                }
                                cx.notify();
                            }))
                            .child(s.map_btn_fit),
                    )
                    .child(
                        div()
                            .id("map-btn-relayout")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgb(p.bg_input))
                            .border_1()
                            .border_color(rgb(p.border_subtle))
                            .hover(move |st| st.border_color(rgb(p.accent_blue)))
                            .text_xs()
                            .text_color(rgb(p.text_secondary))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.map_state.reheat();
                                cx.notify();
                            }))
                            .child(s.map_btn_relayout),
                    )
                    .child(
                        div()
                            .id("map-btn-rebuild")
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgb(p.bg_input))
                            .border_1()
                            .border_color(rgb(p.border_subtle))
                            .hover(move |st| st.border_color(rgb(p.accent_emerald)))
                            .text_xs()
                            .text_color(rgb(p.text_secondary))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.request_knowledge_map(true);
                                cx.notify();
                            }))
                            .child(s.map_btn_rebuild),
                    ),
            );

        let graph_area: AnyElement = if self.map_loading && self.map_state.graph.nodes.is_empty() {
            div()
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .gap_2()
                .bg(rgb(if theme.is_dark() { 0x162026 } else { 0xF1F5F8 }))
                .text_sm()
                .text_color(rgb(p.text_secondary))
                .child(
                    svg()
                        .path("icons/spinner.svg")
                        .size(px(16.0))
                        .text_color(rgb(p.accent_amber))
                        .with_transformation(Transformation::rotate(percentage(
                            self.spinner_phase,
                        ))),
                )
                .child(s.map_loading)
                .into_any_element()
        } else if self.map_state.graph.nodes.is_empty() {
            div()
                .flex_1()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_3()
                .bg(rgb(if theme.is_dark() { 0x162026 } else { 0xF1F5F8 }))
                .text_sm()
                .text_color(rgb(p.text_muted))
                .child(s.map_empty)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .when(self.map_scope.is_some(), |el| {
                            el.child(
                                div()
                                    .id("map-empty-clear-scope")
                                    .px_3()
                                    .py_1p5()
                                    .rounded_md()
                                    .bg(rgb(p.accent_emerald))
                                    .text_xs()
                                    .text_color(rgb(p.text_on_accent))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.set_map_scope(None, cx);
                                    }))
                                    .child(s.map_scope_clear),
                            )
                        })
                        .child(
                            div()
                                .id("map-empty-add-folder")
                                .px_3()
                                .py_1p5()
                                .rounded_md()
                                .bg(rgb(p.accent_blue))
                                .text_xs()
                                .text_color(rgb(p.text_on_accent))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.prompt_index_folder(cx);
                                }))
                                .child(s.choose_folder_cta),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .id("knowledge-map-canvas-wrap")
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_hidden()
                .cursor(if self.map_state.dragging_node.is_some() || self.map_state.panning {
                    CursorStyle::ClosedHand
                } else if self.map_state.hovered.is_some() {
                    CursorStyle::PointingHand
                } else {
                    CursorStyle::OpenHand
                })
                .on_mouse_down(MouseButton::Left, cx.listener(Self::on_map_mouse_down))
                .on_mouse_move(cx.listener(Self::on_map_mouse_move))
                .on_mouse_up(MouseButton::Left, cx.listener(Self::on_map_mouse_up))
                .on_scroll_wheel(cx.listener(Self::on_map_scroll_wheel))
                .child(
                    canvas(
                        move |bounds, _window, cx| {
                            view_entity.update(cx, |this, _| {
                                this.map_state.last_bounds = Some(bounds);
                                if this.map_state.needs_fit {
                                    this.map_state.fit_to_bounds(bounds);
                                }
                            });
                            view_entity
                        },
                        move |bounds, view_entity, window, cx| {
                            let snap = view_entity.read(cx).map_state.clone();
                            snap.paint(bounds, theme, &filter_query, window, cx);
                        },
                    )
                    .size_full(),
                )
                .into_any_element()
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(toolbar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .overflow_hidden()
                    .child(graph_area)
                    .child(self.render_map_inspector(cx)),
            )
    }

    /// Right-hand inspector panel for the Knowledge Map: shows auto-labels, manual tags, AI
    /// refine action, and clickable connected nodes (or top Topic hubs when nothing is selected).
    fn render_map_inspector(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        let loc = self.locale;
        let s = loc.t();
        let selected_node = self
            .map_state
            .selected
            .and_then(|i| self.map_state.graph.nodes.get(i).map(|n| (i, n)));

        let body: AnyElement = match selected_node {
            None => {
                // Show top Topic hubs so the user can explore constellations with one click.
                let mut topics: Vec<(usize, &magni_core::GraphNode)> = self
                    .map_state
                    .graph
                    .nodes
                    .iter()
                    .enumerate()
                    .filter(|(_, n)| n.kind == GraphNodeKind::Topic)
                    .collect();
                topics.sort_by(|a, b| b.1.degree.cmp(&a.1.degree));
                let topic_pills: Vec<AnyElement> = topics
                    .into_iter()
                    .take(24)
                    .map(|(idx, n)| {
                        div()
                            .id(("map-top-topic", idx))
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(p.bg_window))
                            .border_1()
                            .border_color(rgb(p.border_subtle))
                            .hover(move |st| st.border_color(rgb(p.accent_amber)))
                            .text_xs()
                            .text_color(rgb(p.text_primary))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.focus_map_node(idx, cx);
                            }))
                            .child(format!("{} ({})", n.label, n.degree))
                            .into_any_element()
                    })
                    .collect();

                div()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(18.0))
                            .text_color(rgb(p.text_muted))
                            .child(s.map_inspector_hint),
                    )
                    .when(!topic_pills.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(p.text_secondary))
                                        .child(s.map_toggle_topics),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap_1p5()
                                        .children(topic_pills),
                                ),
                        )
                    })
                    .into_any_element()
            }
            Some((sel_idx, node)) => {
                let full_path = node.full_path.clone();
                let is_refining = full_path
                    .as_deref()
                    .is_some_and(|fp| self.refining_path.as_deref() == Some(fp));
                let neighbors = self.map_state.neighbors(sel_idx);

                let auto_chips: Vec<AnyElement> = node
                    .auto_labels
                    .iter()
                    .enumerate()
                    .map(|(i, lbl)| {
                        let lbl_click = lbl.clone();
                        div()
                            .id(("map-auto-lbl", i))
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgb(p.bg_accent_amber_tint))
                            .text_xs()
                            .text_color(rgb(p.accent_amber))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.focus_topic_by_name(&lbl_click, cx);
                            }))
                            .child(format!("#{lbl}"))
                            .into_any_element()
                    })
                    .collect();

                let manual_chips: Vec<AnyElement> = node
                    .manual_tags
                    .iter()
                    .enumerate()
                    .map(|(i, tag)| {
                        let tag_click = tag.clone();
                        div()
                            .id(("map-man-tag", i))
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(rgb(p.bg_accent_blue_tint))
                            .text_xs()
                            .text_color(rgb(p.accent_blue))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.focus_topic_by_name(&tag_click, cx);
                            }))
                            .child(format!("#{tag}"))
                            .into_any_element()
                    })
                    .collect();

                let conn_rows: Vec<AnyElement> = neighbors
                    .into_iter()
                    .take(40)
                    .filter_map(|(nb_idx, kind, weight)| {
                        let nb = self.map_state.graph.nodes.get(nb_idx)?;
                        let badge = loc.map_edge_reason(kind, weight);
                        let (badge_bg, badge_fg) = match kind {
                            GraphEdgeKind::Link => (p.bg_accent_blue_tint, p.accent_blue),
                            GraphEdgeKind::Tag => (p.bg_accent_emerald_tint, p.accent_emerald),
                            GraphEdgeKind::Similar => (p.bg_accent_amber_tint, p.accent_amber),
                        };
                        let nb_title = display_node_title(nb);
                        let nb_parent = node_parent_dir(nb);
                        Some(
                            div()
                                .id(("map-nb", nb_idx))
                                .px_2()
                                .py_1p5()
                                .rounded_sm()
                                .bg(rgb(p.bg_window))
                                .border_1()
                                .border_color(rgb(p.border_subtle))
                                .hover(move |st| st.border_color(rgb(p.accent_blue)))
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.focus_map_node(nb_idx, cx);
                                }))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(p.text_primary))
                                                .truncate()
                                                .child(nb_title),
                                        )
                                        .when_some(nb_parent, |el, parent| {
                                            el.child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(p.text_muted))
                                                    .truncate()
                                                    .child(parent),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgb(badge_bg))
                                        .text_xs()
                                        .text_color(rgb(badge_fg))
                                        .child(badge),
                                )
                                .into_any_element(),
                        )
                    })
                    .collect();

                let display_title = display_node_title(node);
                let (kind_badge, kind_bg, kind_fg) = match node.kind {
                    GraphNodeKind::Topic => (
                        s.map_topic_hub_badge,
                        p.bg_accent_amber_tint,
                        p.accent_amber,
                    ),
                    GraphNodeKind::Document => (
                        s.map_badge_doc,
                        p.bg_accent_blue_tint,
                        p.accent_blue,
                    ),
                    GraphNodeKind::Code => (
                        s.map_badge_code,
                        p.bg_accent_emerald_tint,
                        p.accent_emerald,
                    ),
                };

                let mut col = div().p_3().flex().flex_col().gap_3();
                // Title & kind badge
                col = col.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_sm()
                                        .text_color(rgb(p.text_primary))
                                        .truncate()
                                        .child(display_title),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(rgb(kind_bg))
                                        .text_xs()
                                        .text_color(rgb(kind_fg))
                                        .child(kind_badge),
                                )
                                .when(node.ai_refined, |el| {
                                    el.child(
                                        div()
                                            .flex_shrink_0()
                                            .px_1p5()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(rgb(p.bg_accent_emerald_tint))
                                            .text_xs()
                                            .text_color(rgb(p.accent_emerald))
                                            .child(s.map_ai_refined_badge),
                                    )
                                }),
                        )
                        .when_some(node.full_path.clone(), |el, fp| {
                            el.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .text_xs()
                                    .line_height(px(16.0))
                                    .text_color(rgb(p.text_muted))
                                    .child(wrappable_path(&fp)),
                            )
                        })
                        .when_some(node.summary.clone(), |el, sum| {
                            el.child(
                                div()
                                    .mt_1()
                                    .p_2()
                                    .rounded_sm()
                                    .bg(rgb(p.bg_window))
                                    .text_xs()
                                    .line_height(px(17.0))
                                    .text_color(rgb(p.text_secondary))
                                    .child(sum),
                            )
                        }),
                );

                // Actions for file nodes (Open / Explorer / AI Refine)
                if let Some(fp) = full_path {
                    let fp_open = fp.clone();
                    let fp_reveal = fp.clone();
                    let fp_ai = fp.clone();
                    let title_ai = node.label.clone();
                    let is_md = is_markdown_path(&fp) && find_mymd().is_some();
                    col = col.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1p5()
                            .child(
                                div()
                                    .id("map-insp-open")
                                    .px_2p5()
                                    .py_1()
                                    .rounded_sm()
                                    .bg(rgb(p.accent_blue))
                                    .text_xs()
                                    .text_color(rgb(p.text_on_accent))
                                    .cursor_pointer()
                                    .on_click(move |_, _, _| open_hit_path(&fp_open, None))
                                    .child(if is_md { s.btn_open_mymd } else { s.btn_open }),
                            )
                            .child(
                                div()
                                    .id("map-insp-explorer")
                                    .px_2()
                                    .py_1()
                                    .rounded_sm()
                                    .bg(rgb(p.bg_input))
                                    .border_1()
                                    .border_color(rgb(p.border_subtle))
                                    .hover(move |st| st.border_color(rgb(p.accent_blue)))
                                    .text_xs()
                                    .text_color(rgb(p.text_secondary))
                                    .cursor_pointer()
                                    .on_click(move |_, _, _| reveal_in_file_manager(&fp_reveal))
                                    .child(s.btn_explorer),
                            )
                            .child(
                                div()
                                    .id("map-insp-ai-refine")
                                    .px_2()
                                    .py_1()
                                    .rounded_sm()
                                    .bg(rgb(p.bg_accent_amber_tint))
                                    .border_1()
                                    .border_color(rgb(p.accent_amber))
                                    .text_xs()
                                    .text_color(rgb(p.accent_amber))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if this.refining_path.is_none() {
                                            let cfg =
                                                magni_ask::AskConfig::load_effective(&this.data_dir);
                                            this.refining_path = Some(fp_ai.clone());
                                            this.backend.refine_labels_ai(
                                                fp_ai.clone(),
                                                title_ai.clone(),
                                                cfg,
                                            );
                                            cx.notify();
                                        }
                                    }))
                                    .child(if is_refining {
                                        s.map_refining_ai
                                    } else {
                                        s.map_refine_ai
                                    }),
                            ),
                    );
                }

                // Auto-labels
                if !auto_chips.is_empty() {
                    col = col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(p.text_secondary))
                                    .child(s.map_auto_labels),
                            )
                            .child(div().flex().flex_wrap().gap_1().children(auto_chips)),
                    );
                }

                // Manual tags
                if !manual_chips.is_empty() {
                    col = col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(p.text_secondary))
                                    .child(s.map_manual_tags),
                            )
                            .child(div().flex().flex_wrap().gap_1().children(manual_chips)),
                    );
                }

                // Connections list
                if !conn_rows.is_empty() {
                    let conn_count = conn_rows.len();
                    col = col.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(p.text_secondary))
                                    .child(format!("{} ({conn_count})", s.map_connections)),
                            )
                            .children(conn_rows),
                    );
                }

                col.into_any_element()
            }
        };

        div()
            .id("map-inspector-panel")
            .w(px(320.0))
            .flex_shrink_0()
            .h_full()
            .bg(rgb(p.bg_panel))
            .border_l_1()
            .border_color(rgb(p.border_subtle))
            .overflow_y_scroll()
            .child(body)
    }

    fn render_results_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        let loc = self.locale;
        let s = loc.t();
        let count = self.hits.len();
        let total_indexed = self.status.as_ref().map(|s| s.total_files).unwrap_or(0);

        div()
            .w(px(self.left_pane_width))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(p.bg_window))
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
                    .text_color(rgb(p.text_muted))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_sm()
                            .text_color(rgb(p.text_secondary))
                            .when(self.is_searching, |el| {
                                el.child(
                                    svg()
                                        .path("icons/spinner.svg")
                                        .size(px(15.0))
                                        .text_color(rgb(p.accent_amber))
                                        .with_transformation(Transformation::rotate(percentage(
                                            self.spinner_phase,
                                        ))),
                                )
                            })
                            .child(if self.is_searching {
                                s.searching_files.to_string()
                            } else if let Some(ref prog) = self.indexing_progress {
                                loc.indexing_path(&prog.path.display().to_string())
                            } else if total_indexed == 0 {
                                s.no_folders_indexed.to_string()
                            } else if self.query.text.trim().is_empty() {
                                loc.ready_files_hint(total_indexed)
                            } else {
                                s.no_matches_found.to_string()
                            }),
                    )
                    .child(div().text_xs().child(s.syntax_hint))
                    .when(total_indexed == 0 && self.indexing_progress.is_none(), |el| {
                        el.child(
                            div()
                                .id("empty-index-btn")
                                .mt_2()
                                .px_3()
                                .py_1p5()
                                .rounded_md()
                                .bg(rgb(p.accent_blue))
                                .text_xs()
                                .text_color(rgb(p.text_on_accent))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.prompt_index_folder(cx);
                                }))
                                .child(s.choose_folder_cta),
                        )
                    })
                    .into_any_element()
            } else {
                // Spacious 84px rows with explicit line heights & clean vertical rhythm — zero clipping!
                uniform_list(
                    "results-list",
                    count,
                    cx.processor(|this, range: Range<usize>, _window, cx| {
                        let p = this.palette();
                        let loc = this.locale;
                        let s = loc.t();
                        let mut rows = Vec::with_capacity(range.len());
                        for ix in range {
                            let Some(hit) = this.hits.get(ix) else {
                                continue;
                            };
                            let selected = ix == this.selected_idx;
                            let full_path_click = hit.full_path.clone();
                            let online_click = hit.online;
                            let line_click = first_match_line(hit);

                            let snippet = first_match_snippet(hit);
                            let date_str = format_date_short(hit.mtime_ms);
                            let meta_badge = if hit.match_count > 0 {
                                loc.match_count_badge(hit.match_count, &format_size(hit.size))
                            } else if hit.is_dir {
                                if date_str.is_empty() {
                                    s.badge_dir.to_string()
                                } else {
                                    format!("{} · {date_str}", s.badge_dir)
                                }
                            } else if date_str.is_empty() {
                                format_size(hit.size)
                            } else {
                                format!("{} · {date_str}", format_size(hit.size))
                            };

                            let name_el = render_highlighted_text(
                                &hit.file_name,
                                &hit.name_highlights,
                                p,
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
                                        rgb(p.bg_selected)
                                    } else {
                                        rgb(p.bg_window)
                                    })
                                    .hover(move |st| {
                                        st.bg(if selected {
                                            rgb(p.bg_selected)
                                        } else {
                                            rgb(p.bg_hover)
                                        })
                                    })
                                    .border_b_1()
                                    .border_color(rgb(p.border_subtle))
                                    .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                                        this.select_index(ix, cx);
                                        if ev.click_count() >= 2 && online_click {
                                            open_hit_path(&full_path_click, line_click);
                                        }
                                    }))
                                    // Dedicated 3px left selection indicator bar
                                    .child(
                                        div()
                                            .w(px(3.0))
                                            .flex_shrink_0()
                                            .h_full()
                                            .bg(if selected {
                                                rgb(p.accent_blue)
                                            } else {
                                                rgb(p.bg_window)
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
                                                            .text_color(rgb(p.text_primary))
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
                                                                        .bg(rgb(
                                                                            p.bg_accent_amber_tint,
                                                                        ))
                                                                        .text_xs()
                                                                        .line_height(px(14.0))
                                                                        .text_color(rgb(
                                                                            p.accent_amber,
                                                                        ))
                                                                        .child(
                                                                            s.badge_offline_upper,
                                                                        ),
                                                                )
                                                            })
                                                            .when_some(hit.semantic.as_ref(), |el, m| {
                                                                el.child(
                                                                    div()
                                                                        .px_1p5()
                                                                        .py_0p5()
                                                                        .rounded_sm()
                                                                        .bg(rgb(
                                                                            p.bg_accent_amber_tint,
                                                                        ))
                                                                        .text_xs()
                                                                        .line_height(px(14.0))
                                                                        .text_color(rgb(
                                                                            p.accent_amber,
                                                                        ))
                                                                        .child(loc.semantic_badge(
                                                                            m.similarity,
                                                                            m.anchor.as_deref(),
                                                                        )),
                                                                )
                                                            })
                                                            .child(
                                                                div()
                                                                    .px_1p5()
                                                                    .py_0p5()
                                                                    .rounded_sm()
                                                                    .bg(rgb(p.bg_meta_pill))
                                                                    .text_xs()
                                                                    .line_height(px(14.0))
                                                                    .text_color(rgb(
                                                                        p.text_secondary,
                                                                    ))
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
                                                    .text_color(rgb(p.text_secondary))
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .child(hit.full_path.clone()),
                                            )
                                            // Line 3: Crisp monospace snippet pill
                                            .when_some(snippet, |el, sn| {
                                                el.child(
                                                    div()
                                                        .w_full()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .bg(rgb(p.bg_snippet))
                                                        .font_family("Consolas")
                                                        .text_xs()
                                                        .line_height(px(17.0))
                                                        .text_color(rgb(p.text_muted))
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .child(sn),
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

    /// Interactive draggable 6px splitter between results list and preview pane.
    fn render_splitter(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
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
                rgb(p.bg_splitter_hover)
            } else {
                rgb(p.bg_window)
            })
            .hover(move |st| st.bg(rgb(p.bg_splitter_hover)))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_splitter_mouse_down))
            .child(
                div()
                    .w(px(if active { 2.0 } else { 1.0 }))
                    .h_full()
                    .bg(if active {
                        rgb(p.accent_blue)
                    } else {
                        rgb(p.border_subtle)
                    }),
            )
    }

    fn render_preview_pane(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = self.palette();
        let loc = self.locale;
        let s = loc.t();
        let selected = self.hits.get(self.selected_idx);

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(p.bg_panel))
            .overflow_hidden()
            .child(match selected {
                None => div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(rgb(p.text_muted))
                    .child(s.preview_select_prompt)
                    .into_any_element(),
                Some(hit) => {
                    let path_open = hit.full_path.clone();
                    let path_reveal = hit.full_path.clone();
                    let is_online = hit.online;
                    let line_open = first_match_line(hit);
                    // Markdown opens in MyMD; offer the OS default app as a secondary choice.
                    let path_open_default = hit.full_path.clone();
                    let offer_default_app =
                        is_markdown_path(&hit.full_path) && find_mymd().is_some();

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
                                .border_color(rgb(p.border_subtle))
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
                                                        .text_color(rgb(p.text_primary))
                                                        .truncate()
                                                        .child(hit.file_name.clone()),
                                                )
                                                .when(!hit.online, |el| {
                                                    el.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px_1p5()
                                                            .rounded_sm()
                                                            .bg(rgb(p.bg_accent_amber_tint))
                                                            .text_xs()
                                                            .text_color(rgb(p.accent_amber))
                                                            .child(loc.offline_volume_badge(
                                                                &hit.volume_label,
                                                            )),
                                                    )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(p.text_muted))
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
                                                    .bg(rgb(p.accent_blue))
                                                    .text_xs()
                                                    .text_color(rgb(p.text_on_accent))
                                                    .cursor_pointer()
                                                    .on_click(move |_, _, _| {
                                                        open_hit_path(&path_open, line_open);
                                                    })
                                                    .child(if offer_default_app {
                                                        s.btn_open_mymd
                                                    } else {
                                                        s.btn_open
                                                    }),
                                            )
                                            .when(offer_default_app, |el| {
                                                el.child(
                                                    div()
                                                        .id("btn-open-default")
                                                        .px_2()
                                                        .py_1()
                                                        .rounded_sm()
                                                        .bg(rgb(p.bg_input))
                                                        .border_1()
                                                        .border_color(rgb(p.border_subtle))
                                                        .hover(move |st| {
                                                            st.border_color(rgb(p.accent_blue))
                                                        })
                                                        .text_xs()
                                                        .text_color(rgb(p.text_secondary))
                                                        .cursor_pointer()
                                                        .on_click(move |_, _, _| {
                                                            open_path_default(&path_open_default);
                                                        })
                                                        .child(s.btn_open_default_app),
                                                )
                                            })
                                            .child(
                                                div()
                                                    .id("btn-explorer")
                                                    .px_2()
                                                    .py_1()
                                                    .rounded_sm()
                                                    .bg(rgb(p.bg_input))
                                                    .border_1()
                                                    .border_color(rgb(p.border_subtle))
                                                    .hover(move |st| {
                                                        st.border_color(rgb(p.accent_blue))
                                                    })
                                                    .text_xs()
                                                    .text_color(rgb(p.text_secondary))
                                                    .cursor_pointer()
                                                    .on_click(move |_, _, _| {
                                                        reveal_in_file_manager(&path_reveal);
                                                    })
                                                    .child(s.btn_explorer),
                                            )
                                        })
                                        .child(
                                            div()
                                                .id("btn-copy")
                                                .px_2()
                                                .py_1()
                                                .rounded_sm()
                                                .bg(rgb(p.bg_input))
                                                .border_1()
                                                .border_color(rgb(p.border_subtle))
                                                .hover(move |st| st.border_color(rgb(p.accent_blue)))
                                                .text_xs()
                                                .text_color(rgb(p.text_secondary))
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.copy_selected_path(cx);
                                                }))
                                                .child(s.btn_copy),
                                        ),
                                ),
                        )
                        .children(self.render_annotations(hit, cx))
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

    /// K3: tag chips, tag input and the file note, under the preview header.
    fn render_annotations(&self, hit: &SearchHit, cx: &mut Context<Self>) -> Option<AnyElement> {
        if hit.is_dir {
            return None;
        }
        let p = self.palette();
        let s = self.locale.t();
        let editable = hit.online;
        let ann = self
            .annotations
            .as_ref()
            .filter(|a| a.full_path.eq_ignore_ascii_case(&hit.full_path));
        let user_tags: Vec<String> = ann.map(|a| a.tags.clone()).unwrap_or_default();
        let file_tags: Vec<String> = ann
            .map(|a| {
                a.file_tags
                    .iter()
                    .filter(|t| !user_tags.iter().any(|u| u.eq_ignore_ascii_case(t)))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let note = ann.and_then(|a| a.note.as_ref()).map(|n| n.body.clone());
        let editing_note = self
            .editing_note
            .as_ref()
            .is_some_and(|(path, _)| path.eq_ignore_ascii_case(&hit.full_path));
        if !editable && user_tags.is_empty() && file_tags.is_empty() && note.is_none() {
            return None;
        }

        let chip = |label: String| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .px_1p5()
                .py_0p5()
                .rounded_sm()
                .text_xs()
                .child(label)
        };

        let mut tags_row = div().flex().flex_wrap().items_center().gap_1();
        for (i, tag) in user_tags.into_iter().enumerate() {
            let remove = tag.clone();
            let mut el = chip(format!("#{tag}"))
                .bg(rgb(p.bg_accent_blue_tint))
                .border_1()
                .border_color(rgb(p.border_accent_blue_tint))
                .text_color(rgb(p.accent_blue));
            if editable {
                el = el.child(
                    div()
                        .id(("tag-remove", i))
                        .px_0p5()
                        .rounded_sm()
                        .text_color(rgb(p.text_muted))
                        .hover(move |st| st.text_color(rgb(p.text_danger)))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.remove_tag(remove.clone(), cx);
                        }))
                        .child("×"),
                );
            }
            tags_row = tags_row.child(el);
        }
        for tag in file_tags {
            tags_row = tags_row.child(
                chip(format!("#{tag}"))
                    .bg(rgb(p.bg_meta_pill))
                    .text_color(rgb(p.text_secondary)),
            );
        }
        if editable {
            let active = self.active_input == InputTarget::Tag;
            tags_row = tags_row.child(
                div()
                    .id("tag-input")
                    .w(px(120.0))
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .bg(rgb(p.bg_input))
                    .border_1()
                    .border_color(rgb(if active { p.accent_blue } else { p.border_subtle }))
                    .text_xs()
                    .text_color(rgb(p.text_primary))
                    .cursor(CursorStyle::IBeam)
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_tag_input_mouse_down))
                    .child(TextInputElement {
                        view: cx.entity(),
                        target: InputTarget::Tag,
                    }),
            );
        }

        let small_button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .flex_shrink_0()
                .px_2()
                .py_0p5()
                .rounded_sm()
                .bg(rgb(p.bg_input))
                .border_1()
                .border_color(rgb(p.border_subtle))
                .hover(move |st| st.border_color(rgb(p.accent_blue)))
                .text_xs()
                .text_color(rgb(p.text_secondary))
                .cursor_pointer()
                .child(label)
        };

        let note_el: Option<AnyElement> = if editing_note {
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .id("note-input")
                            .w_full()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(rgb(p.bg_input))
                            .border_1()
                            .border_color(rgb(if self.active_input == InputTarget::Note {
                                p.accent_blue
                            } else {
                                p.border_subtle
                            }))
                            .text_xs()
                            .text_color(rgb(p.text_primary))
                            .cursor(CursorStyle::IBeam)
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(Self::on_note_input_mouse_down),
                            )
                            .child(TextInputElement {
                                view: cx.entity(),
                                target: InputTarget::Note,
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(rgb(p.text_muted))
                                    .child(s.annot_note_hint),
                            )
                            .child(small_button("note-cancel", s.annot_cancel).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.cancel_aux_input(window, cx);
                                }),
                            ))
                            .child(
                                small_button("note-save", s.annot_save)
                                    .bg(rgb(p.accent_blue))
                                    .text_color(rgb(p.text_on_accent))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.commit_note(window, cx);
                                    })),
                            ),
                    )
                    .into_any_element(),
            )
        } else if let Some(body) = note {
            let mut text = div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .text_xs()
                .text_color(rgb(p.text_secondary));
            for line in body.lines().take(6) {
                text = text.child(div().child(if line.is_empty() {
                    " ".to_string()
                } else {
                    line.to_string()
                }));
            }
            if body.lines().count() > 6 {
                text = text.child(div().text_color(rgb(p.text_muted)).child("…"));
            }
            let mut row = div()
                .flex()
                .items_start()
                .gap_2()
                .pl_2()
                .border_l_2()
                .border_color(rgb(p.accent_amber))
                .child(text);
            if editable {
                row = row.child(small_button("note-edit", s.annot_edit_note).on_click(
                    cx.listener(|this, _, window, cx| this.start_note_edit(window, cx)),
                ));
            }
            Some(row.into_any_element())
        } else if editable {
            Some(
                div()
                    .flex()
                    .child(small_button("note-add", s.annot_add_note).on_click(cx.listener(
                        |this, _, window, cx| this.start_note_edit(window, cx),
                    )))
                    .into_any_element(),
            )
        } else {
            None
        };

        Some(
            div()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(rgb(p.border_subtle))
                .flex()
                .flex_col()
                .gap_1p5()
                .child(tags_row)
                .children(note_el)
                .into_any_element(),
        )
    }

    fn render_preview_body(&self, hit: &SearchHit) -> impl IntoElement {
        let p = self.palette();
        let mut container = div().flex().flex_col().gap_0p5();

        if let Some(m) = &hit.semantic {
            container = container.child(
                div()
                    .mb_1p5()
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(p.bg_accent_amber_tint))
                    .text_color(rgb(p.accent_amber))
                    .child(self.locale.semantic_preview_banner(
                        m.similarity,
                        m.line_start,
                        m.line_end,
                        m.anchor.as_deref(),
                    )),
            );
        }

        if !hit.context_hunks.is_empty() {
            for (hunk_idx, hunk) in hit.context_hunks.iter().enumerate() {
                if hunk_idx > 0 {
                    container = container.child(
                        div()
                            .py_1()
                            .text_color(rgb(p.text_muted))
                            .child("  ──────────────────────────────"),
                    );
                }
                for line in &hunk.lines {
                    let sep = if line.is_match { ":" } else { " " };
                    let text_el = if line.is_match && !line.match_ranges.is_empty() {
                        render_highlighted_text(&line.text, &line.match_ranges, p)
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
                                rgb(p.bg_match_line)
                            } else {
                                rgb(p.bg_panel)
                            })
                            .child(
                                div()
                                    .w(px(44.0))
                                    .flex_shrink_0()
                                    .text_right()
                                    .text_color(if line.is_match {
                                        rgb(p.text_line_num)
                                    } else {
                                        rgb(p.text_muted)
                                    })
                                    .child(format!("{}{sep}", line.line_number)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .line_height(px(18.0))
                                    .text_color(if line.is_match {
                                        rgb(p.text_primary)
                                    } else {
                                        rgb(p.text_secondary)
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
                    .bg(rgb(p.bg_accent_amber_tint))
                    .text_color(rgb(p.accent_amber))
                    .child(self.locale.preview_note(note)),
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
                            .text_color(rgb(p.text_muted))
                            .child(format!("{}", i + 1)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .line_height(px(18.0))
                            .text_color(rgb(p.text_secondary))
                            .child(line.clone()),
                    ),
            );
        }

        container
    }

    fn render_status_bar(&self) -> impl IntoElement {
        let p = self.palette();
        let loc = self.locale;
        let s = loc.t();
        let (dot_color, conn_label) = if self.daemon_connected {
            (p.accent_emerald, s.conn_daemon)
        } else {
            (p.accent_amber, s.conn_standalone)
        };

        let telemetry = match &self.status {
            Some(st) => loc.status_telemetry(
                st.total_files,
                st.content_docs,
                st.cached_text_docs,
                st.total_volumes,
                self.active_watchers,
            ),
            None => s.loading_telemetry.to_string(),
        };

        let query_stat = if self.is_searching {
            s.searching_ellipsis.to_string()
        } else if self.query.text.trim().is_empty() {
            String::new()
        } else {
            let ms = self.last_elapsed_us as f64 / 1000.0;
            loc.query_stats(self.hits.len(), self.total_candidates, ms)
        };

        div()
            .h(px(30.0))
            .px_4()
            .bg(rgb(p.bg_status_bar))
            .border_t_1()
            .border_color(rgb(p.border_subtle))
            .flex()
            .items_center()
            .justify_between()
            .text_xs()
            .text_color(rgb(p.text_muted))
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
                            .child(div().text_color(rgb(p.text_secondary)).child(conn_label)),
                    )
                    .child(telemetry),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .when_some(self.toast_msg.clone(), |el, msg| {
                        el.child(div().text_color(rgb(p.accent_emerald)).child(msg))
                    })
                    .when(!query_stat.is_empty(), |el| {
                        el.child(
                            div()
                                .text_color(if self.is_searching {
                                    rgb(p.accent_amber)
                                } else {
                                    rgb(p.accent_blue)
                                })
                                .child(query_stat),
                        )
                    })
                    .child(loc.status_shortcuts(&self.tray.hotkey_label())),
            )
    }
}

/// Native OS IME / TSF / IMM32 input handler for the search bar (Chinese, Japanese, Korean, dead keys).
/// Which text input receives keyboard / IME input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputTarget {
    Query,
    Tag,
    Note,
    Ask,
}

impl EntityInputHandler for MagniAppView {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        self.field().text_for_range(range_utf16, actual_range)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(self.field().selected_utf16())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.field().marked_utf16()
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.field_mut().marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.field_mut().replace_text_in_range(range_utf16, new_text);
        self.after_edit(true, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.field_mut()
            .replace_and_mark_text_in_range(range_utf16, new_text, new_selected_range_utf16);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        self.field().bounds_for_range(range_utf16, bounds)
    }

    fn character_index_for_point(
        &mut self,
        pt: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.field().character_index_for_point(pt)
    }
}

/// Paints one `TextField` of the view; only the active one receives input and shows a caret.
struct TextInputElement {
    view: Entity<MagniAppView>,
    target: InputTarget,
}

struct TextInputPrepaint {
    line: Option<ShapedLine>,
    cursor: Option<PaintQuad>,
    selection: Option<PaintQuad>,
}

impl IntoElement for TextInputElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextInputElement {
    type RequestLayoutState = ();
    type PrepaintState = TextInputPrepaint;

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
        let p = view.palette();
        let field = view.field_for(self.target);
        let content = field.text.clone();
        let selected_range = field.selected_range.clone();
        let cursor = field.cursor_offset();
        let marked_range = field.marked_range.clone();
        let placeholder = view.placeholder_for(self.target);
        let style = window.text_style();

        let is_empty = content.is_empty();
        let (display_text, text_color) = if is_empty {
            (SharedString::from(placeholder), rgb(p.text_muted).into())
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
                            color: rgb(p.accent_amber).into(),
                            underline: Some(UnderlineStyle {
                                color: Some(rgb(p.accent_amber).into()),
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
                    rgb(p.accent_blue),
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
                    rgba(p.selection_bg),
                )),
                None,
            )
        };

        TextInputPrepaint {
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
        let (focus_handle, active) = {
            let view = self.view.read(cx);
            (view.focus_handle.clone(), view.active_input == self.target)
        };
        if active {
            window.handle_input(
                &focus_handle,
                ElementInputHandler::new(bounds, self.view.clone()),
                cx,
            );
        }

        if active {
            if let Some(selection) = prepaint.selection.take() {
                window.paint_quad(selection);
            }
        }
        let line = prepaint.line.take().unwrap();
        let _ = line.paint(bounds.origin, window.line_height(), window, cx);

        if active && focus_handle.is_focused(window) {
            if let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        }

        let target = self.target;
        self.view.update(cx, |view, _cx| {
            let field = view.field_for_mut(target);
            field.last_layout = Some(line);
            field.last_bounds = Some(bounds);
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
        if !self.titlebar_theme_synced {
            self.titlebar_theme_synced = self.tray.set_window_dark_mode(self.theme.is_dark());
        }
        let p = self.palette();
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
            .bg(rgb(p.bg_window))
            .text_color(rgb(p.text_primary))
            .child(self.render_top_bar(cx))
            .children(if self.main_view == MainView::Search {
                self.render_filter_bar(cx).map(|el| el.into_any_element())
            } else {
                None
            })
            .children(self.render_indexing_progress_bar())
            .child(if self.main_view == MainView::Map {
                self.render_knowledge_map_view(cx).into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .overflow_hidden()
                    .child(self.render_results_pane(cx))
                    .child(self.render_splitter(cx))
                    .child(self.render_preview_pane(cx))
                    .into_any_element()
            })
            .child(self.render_status_bar())
            .children(if self.show_about_modal {
                Some(self.render_about_modal(cx))
            } else {
                None
            })
            .children(if self.show_ask_modal {
                Some(self.render_ask_modal(cx))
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
    palette: ThemePalette,
) -> StyledText {
    let highlight = HighlightStyle {
        color: Some(rgb(palette.highlight_text).into()),
        background_color: Some(rgba(palette.highlight_bg).into()),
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
    // Semantic-only hybrid hits carry passage excerpts with `is_match = false`.
    for hunk in &hit.context_hunks {
        for line in &hunk.lines {
            let trimmed = line.text.trim();
            if !trimmed.is_empty() {
                return Some(format!("L{}: {trimmed}", line.line_number));
            }
        }
    }
    None
}

fn normalize_path_key(p: &str) -> String {
    p.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

fn display_node_title(node: &magni_core::GraphNode) -> String {
    if node.kind == GraphNodeKind::Topic {
        return node.label.clone();
    }
    if let Some(fp) = &node.full_path {
        if let Some(name) = std::path::Path::new(fp).file_name().and_then(|n| n.to_str()) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    node.label.clone()
}

fn node_parent_dir(node: &magni_core::GraphNode) -> Option<String> {
    if node.kind == GraphNodeKind::Topic {
        return None;
    }
    let rel = node.rel_path.as_deref()?;
    let (parent, _) = rel.rsplit_once('/')?;
    if parent.is_empty() {
        None
    } else {
        Some(parent.to_string())
    }
}

fn short_scope_name(path: &std::path::Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| path.to_string_lossy().to_string())
}

/// Insert zero-width spaces after path separators so GPUI wraps long Windows paths cleanly at
/// folder boundaries instead of clipping them mid-folder.
fn wrappable_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 16);
    for ch in path.chars() {
        out.push(ch);
        if ch == '\\' || ch == '/' {
            out.push('\u{200B}');
        }
    }
    out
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

#[cfg(test)]
mod map_ui_tests {
    use super::*;
    use magni_core::GraphNode;
    use std::path::Path;

    #[test]
    fn node_display_shows_filename_ext_parent_and_wrappable_path() {
        let doc = GraphNode {
            id: 0,
            kind: GraphNodeKind::Document,
            label: "errors".into(),
            full_path: Some(r"C:\Users\Michael\Documents\Codex\worktrees\docs\errors.md".into()),
            rel_path: Some("Codex/worktrees/docs/errors.md".into()),
            volume_id: None,
            cluster: 0,
            degree: 2,
            auto_labels: vec![],
            manual_tags: vec![],
            summary: None,
            ai_refined: false,
        };
        assert_eq!(display_node_title(&doc), "errors.md");
        assert_eq!(
            node_parent_dir(&doc).as_deref(),
            Some("Codex/worktrees/docs")
        );
        let wrapped = wrappable_path(doc.full_path.as_deref().unwrap());
        assert!(wrapped.contains("\\\u{200B}errors.md"));
        assert_eq!(short_scope_name(Path::new(r"C:\Users\Michael\Documents\Notes")), "Notes");
        assert_eq!(short_scope_name(Path::new(r"D:\")), r"D:\");
    }
}
