#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod assets;
mod backend;
mod i18n;
mod map;
mod prefs;
mod textfield;
mod theme;
mod tray;
mod ui;

use assets::EmbeddedAssets;
use clap::Parser;
use gpui::{
    App, Application, Bounds, Focusable, TitlebarOptions, WindowBounds, WindowOptions, prelude::*,
    px, size,
};
use i18n::Locale;
use magni_core::MagniConfig;
use prefs::UiPrefs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use theme::ThemeMode;
use tray::{SingleInstanceGuard, TrayHandle, activate_existing_instance};
use ui::MagniAppView;

#[derive(Debug, Parser)]
#[command(
    name = "mymagni",
    about = "MyMagni — pure-Rust GPUI ultra-fast machine-wide search app"
)]
struct Args {
    /// Override persisted index data directory.
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Override `magnid` Named Pipe endpoint.
    #[arg(long)]
    pipe: Option<String>,

    /// Optional initial search query on launch.
    #[arg(short = 'q', long)]
    query: Option<String>,

    /// Override UI color theme (`dark` or `light`).
    #[arg(long)]
    theme: Option<ThemeMode>,

    /// Override UI language (`en` or `zh-TW`).
    #[arg(long)]
    lang: Option<Locale>,

    /// Start minimized to the Windows system tray (quiet live-watcher mode).
    #[arg(long)]
    minimized: bool,

    /// Open directly into the K7 Knowledge Map view.
    #[arg(long)]
    map: bool,
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "magni_app=info".into()),
        )
        .init();

    let args = Args::parse();

    let Some(_instance_guard) = SingleInstanceGuard::acquire() else {
        tracing::info!("another MyMagni instance is already running; activating existing window");
        if !args.minimized || args.query.is_some() {
            activate_existing_instance(args.query.as_deref());
        }
        return;
    };

    let mut config = MagniConfig::default();
    if let Some(dir) = args.data_dir {
        config.data_dir = dir;
    }
    if let Some(pipe) = args.pipe {
        config.pipe_name = pipe;
    }
    let prefs = UiPrefs::load(&config.data_dir);
    backend::set_prefer_mymd(prefs.markdown_opener != Some(prefs::MarkdownOpener::System));
    let initial_theme = prefs.effective_theme(args.theme);
    let initial_locale = prefs.effective_locale(args.lang);
    tracing::info!(
        theme = ?initial_theme,
        locale = initial_locale.code(),
        "starting MyMagni"
    );
    let initial_query = args.query;
    let start_minimized = args.minimized;
    let start_in_map = args.map;

    let (tray_handle, tray_rx) = TrayHandle::spawn(initial_locale);
    let tray_rx = std::sync::Mutex::new(Some(tray_rx));
    let allow_quit = Arc::new(AtomicBool::new(false));

    Application::new()
        .with_assets(EmbeddedAssets)
        .run(move |cx: &mut App| {
            let bounds = Bounds::centered(None, size(px(1160.0), px(740.0)), cx);
            let window_opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(initial_locale.t().window_title.into()),
                    appears_transparent: false,
                    traffic_light_position: None,
                }),
                focus: !start_minimized,
                show: !start_minimized,
                ..Default::default()
            };

            let tray_for_win = tray_handle.clone();
            let allow_quit_for_win = Arc::clone(&allow_quit);
            let rx_opt = tray_rx.lock().unwrap().take();

            cx.open_window(window_opts, move |window, cx| {
                let tray_close = tray_for_win.clone();
                let allow_quit_close = Arc::clone(&allow_quit_for_win);
                window.on_window_should_close(cx, move |_window, _cx| {
                    if allow_quit_close.load(Ordering::Acquire) {
                        true
                    } else {
                        // Minimize cleanly to the system tray so live watchers keep running!
                        tray_close.hide_app_window();
                        false
                    }
                });

                tray_for_win.set_window_dark_mode(initial_theme.is_dark());

                let view = cx.new(|cx| {
                    MagniAppView::new(
                        config.clone(),
                        initial_query.clone(),
                        start_in_map,
                        initial_theme,
                        initial_locale,
                        tray_for_win.clone(),
                        rx_opt,
                        Arc::clone(&allow_quit_for_win),
                        cx,
                    )
                });
                if !start_minimized {
                    let focus = view.read(cx).focus_handle(cx);
                    window.focus(&focus);
                }
                view
            })
            .expect("failed to open MyMagni GPUI window");

            if !start_minimized {
                cx.activate(true);
            }
        });
}
