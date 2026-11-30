pub mod clipboard;
pub mod commands;
pub mod dwm;
pub mod shell;
pub mod tray;

use std::backtrace::Backtrace;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tauri::{Emitter, Manager, WindowEvent};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{ServerEvent, TelemetryMode};

#[cfg(windows)]
use zing_ipc::{
    ClientKind, IpcError, PipeClient, SingleInstanceGuard, default_mutex_name, default_pipe_name,
};

/// Shared application state managed by the Tauri v2 host.
pub struct AppState {
    pub engine: Arc<DownloadEngine>,
    pub started_at: Instant,
    pub shutdown: CancellationToken,
    pub clipboard_enabled: Arc<AtomicBool>,
    pub close_to_tray: Arc<AtomicBool>,
    pub quitting: Arc<AtomicBool>,
    pub tray: Mutex<Option<tray::TrayHandles>>,
    pub event_subs: Mutex<HashMap<String, CancellationToken>>,
    pub telemetry_subs: Mutex<HashMap<String, CancellationToken>>,
}

/// Appends a timestamped crash/fatal diagnostic entry to `%LOCALAPPDATA%\Zing\logs\crash.log`
/// (or `$ZING_DATA_DIR/logs/crash.log`) so panics and startup failures are never silently lost
/// when running under `windows_subsystem = "windows"` with `panic = "abort"`.
fn append_crash_log(kind: &str, details: &str) {
    let log_dir = shell::resolve_data_dir().join("logs");
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("crash.log");
    let unix_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(file, "[unix={unix_secs}] [{kind}] {details}");
        let _ = file.flush();
    }
}

/// Installs a process-wide panic hook that persists panic location, payload, thread name, and
/// backtrace to `crash.log` before forwarding to the previous panic hook.
fn install_panic_hook() {
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("<unnamed>")
            .to_string();
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };
        let backtrace = Backtrace::force_capture();
        append_crash_log(
            "PANIC",
            &format!(
                "thread={thread_name} location={location} message={payload}\nbacktrace:\n{backtrace}"
            ),
        );
        prev_hook(info);
    }));
}

/// Idempotently triggers graceful engine shutdown (pausing active transfers, stopping background
/// services, and flushing SQLite) before terminating the Tauri event loop cleanly.
pub(crate) fn initiate_graceful_exit(app: tauri::AppHandle) {
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        app.exit(0);
        return;
    };
    if state.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    let engine = state.engine.clone();
    let shutdown = state.shutdown.clone();
    tauri::async_runtime::spawn(async move {
        shutdown.cancel();
        engine.shutdown_graceful().await;
        app.exit(0);
    });
}

/// Initializes the single-instance desktop shell, embeds `DownloadEngine`, binds the
/// per-user Windows Named Pipe RPC server, applies native DWM Mica + `DWMWCP_ROUND`,
/// and wires the Floating Drop Basket and System Tray.
pub fn run() {
    install_panic_hook();

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,zing_core=info")),
        )
        .try_init();

    let start_background = std::env::args().any(|a| a == "--background");

    // Enforce single authoritative engine instance per Windows user session.
    #[cfg(windows)]
    let instance_guard = match SingleInstanceGuard::acquire(&default_mutex_name()) {
        Ok(guard) => Some(guard),
        Err(IpcError::AlreadyRunning) => {
            if !start_background {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                if let Ok(rt) = rt {
                    let client = PipeClient::new(default_pipe_name());
                    let _ = rt.block_on(client.call(
                        ClientKind::UiMain,
                        "system.focus_ui",
                        serde_json::json!({ "window": "main" }),
                    ));
                }
            }
            return;
        }
        Err(e) => {
            warn!("failed to acquire single-instance mutex: {e}");
            None
        }
    };

    let data_dir = shell::resolve_data_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    let db_path = data_dir.join("state.db");
    let default_downloads = shell::resolve_default_downloads_dir();
    let _ = std::fs::create_dir_all(&default_downloads);

    let shutdown = CancellationToken::new();
    let mut cfg = EngineConfig::new(db_path, default_downloads);
    cfg.power_executor =
        zing_core::scheduler::WindowsPowerExecutor::with_shutdown(shutdown.clone());

    // Strip `StateFlags::VISIBLE` so `tauri-plugin-window-state` never shows `main` or `basket`
    // before DWM Mica/theme styling is applied or during `--background` tray launches.
    let mut window_state_flags = tauri_plugin_window_state::StateFlags::all()
        .difference(tauri_plugin_window_state::StateFlags::VISIBLE);
    if start_background {
        // On Windows, `maximize()` triggers `ShowWindow(SW_MAXIMIZE)` which makes a hidden window
        // visible; keep background launches strictly hidden until restored from the tray.
        window_state_flags =
            window_state_flags.difference(tauri_plugin_window_state::StateFlags::MAXIMIZED);
    }

    // Tauri invokes `.setup()` on the main GUI thread without entering its Tokio runtime, so we
    // explicitly enter `tauri::async_runtime::handle()` while constructing `DownloadEngine`.
    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(window_state_flags)
                .build(),
        )
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            Some(vec!["--background"]),
        ));

    #[cfg(windows)]
    let guard_slot = Arc::new(Mutex::new(instance_guard));

    let shutdown_for_setup = shutdown.clone();
    builder = builder
        .setup(move |app| {
            let engine_res = {
                // Enter Tauri's Tokio runtime strictly while constructing `DownloadEngine` (which
                // spawns telemetry & scheduler tasks), then drop the guard before `block_on` below.
                let rt_handle = tauri::async_runtime::handle();
                let _tokio_guard = rt_handle.inner().enter();
                #[cfg(windows)]
                {
                    let taken = guard_slot.lock().ok().and_then(|mut g| g.take());
                    match taken {
                        Some(guard) => DownloadEngine::new_with_guard(cfg.clone(), guard),
                        None => DownloadEngine::new(cfg.clone()),
                    }
                }
                #[cfg(not(windows))]
                {
                    DownloadEngine::new(cfg.clone())
                }
            };

            let engine = Arc::new(engine_res.map_err(|e| -> Box<dyn std::error::Error> {
                Box::new(std::io::Error::other(e.to_string()))
            })?);

            let initial_settings = tauri::async_runtime::block_on(engine.get_settings_async())
                .unwrap_or_default();

            let clipboard_enabled = Arc::new(AtomicBool::new(initial_settings.clipboard_watcher));
            let close_to_tray = Arc::new(AtomicBool::new(initial_settings.close_to_tray));
            let quitting = Arc::new(AtomicBool::new(false));

            let app_state = Arc::new(AppState {
                engine: engine.clone(),
                started_at: Instant::now(),
                shutdown: shutdown_for_setup.clone(),
                clipboard_enabled: clipboard_enabled.clone(),
                close_to_tray: close_to_tray.clone(),
                quitting: quitting.clone(),
                tray: Mutex::new(None),
                event_subs: Mutex::new(HashMap::new()),
                telemetry_subs: Mutex::new(HashMap::new()),
            });

            app.manage(app_state.clone());

            // Initialize system tray
            match tray::init_tray(app.handle()) {
                Ok(handles) => {
                    let _ = handles
                        .clipboard_item
                        .set_checked(initial_settings.clipboard_watcher);
                    let _ = handles
                        .basket_item
                        .set_checked(initial_settings.show_drop_basket);
                    if let Ok(mut guard) = app_state.tray.lock() {
                        *guard = Some(handles);
                    }
                }
                Err(e) => warn!("system tray init failed: {e}"),
            }

            // Apply DWM Mica + DWMWCP_ROUND + Dark/Light mode BEFORE showing windows (zero white flash)
            if let Some(main_win) = app.get_webview_window("main") {
                let _ = dwm::apply_window_material(
                    &main_win,
                    &initial_settings.theme,
                    &initial_settings.backdrop_mode,
                    false,
                );
                if !start_background {
                    let _ = main_win.show();
                    let _ = main_win.set_focus();
                }
            }

            if let Some(basket_win) = app.get_webview_window("basket") {
                dwm::configure_drop_basket_window(&basket_win);
                let _ = dwm::apply_window_material(
                    &basket_win,
                    &initial_settings.theme,
                    &initial_settings.backdrop_mode,
                    true,
                );
                if initial_settings.show_drop_basket {
                    dwm::ensure_basket_in_bounds(&basket_win);
                    let _ = basket_win.show();
                }
            }

            // Start Windows Named Pipe JSON-RPC server so `zing.exe` / `idmctl.exe` & NMH talk to live GUI
            #[cfg(windows)]
            {
                let pipe_name = default_pipe_name();
                let pipe_engine = engine.clone();
                let pipe_shutdown = shutdown_for_setup.clone();
                tauri::async_runtime::spawn(async move {
                    info!("binding Zing Named Pipe RPC server on {pipe_name}");
                    if let Err(e) = zing_core::ipc_server::serve_named_pipe(
                        pipe_name,
                        pipe_engine,
                        pipe_shutdown,
                    )
                    .await
                    {
                        warn!("Named Pipe RPC server stopped: {e}");
                    }
                });
            }

            // Forward `ServerEvent::FocusUi` to restore `main` or `basket` on duplicate launch / CLI trigger
            {
                let mut ev_rx = engine.subscribe_events();
                let handle = app.handle().clone();
                let ev_shutdown = shutdown_for_setup.clone();
                tauri::async_runtime::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = ev_shutdown.cancelled() => break,
                            res = ev_rx.recv() => {
                                match res {
                                    Ok(ServerEvent::FocusUi { window }) => {
                                        if window == "basket" {
                                            if let Some(b) = handle.get_webview_window("basket") {
                                                dwm::ensure_basket_in_bounds(&b);
                                                let _ = b.show();
                                                let _ = b.set_focus();
                                            }
                                        } else {
                                            tray::restore_main_window(&handle);
                                        }
                                    }
                                    Ok(_) => {}
                                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                                }
                            }
                        }
                    }
                });
            }

            // Start deduplicated clipboard URL watcher
            clipboard::spawn_clipboard_watcher(
                app.handle().clone(),
                clipboard_enabled,
                shutdown_for_setup.clone(),
            );

            // Watch `shutdown` so external `system.shutdown` RPCs (e.g. `zing.exe /q` or `/s /q`)
            // and `PostQueueAction::ExitApp` cleanly flush the engine and exit the Tauri event loop.
            {
                let shutdown_watch = shutdown_for_setup.clone();
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    shutdown_watch.cancelled().await;
                    // Brief grace window so a `system.shutdown` Named Pipe OK reply flushes first.
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    initiate_graceful_exit(handle);
                });
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            let label = window.label();
            let app = window.app_handle();
            let Some(state) = app.try_state::<Arc<AppState>>() else {
                return;
            };

            match event {
                WindowEvent::CloseRequested { api, .. } => {
                    if label == "main" {
                        if !state.quitting.load(Ordering::SeqCst)
                            && state.close_to_tray.load(Ordering::Relaxed)
                        {
                            api.prevent_close();
                            let _ = window.hide();
                            let basket_vis = app
                                .get_webview_window("basket")
                                .and_then(|w| w.is_visible().ok())
                                .unwrap_or(false);
                            state.engine.set_telemetry_mode(if basket_vis {
                                TelemetryMode::Basket4Hz
                            } else {
                                TelemetryMode::Idle0Hz
                            });
                        } else {
                            api.prevent_close();
                            let _ = window.hide();
                            initiate_graceful_exit(app.clone());
                        }
                    } else if label == "basket" {
                        api.prevent_close();
                        let _ = window.hide();
                        let _ = app.emit("zing://basket-visibility", false);
                    }
                }
                WindowEvent::Focused(focused) if label == "main" => {
                    if *focused {
                        state.engine.set_telemetry_mode(TelemetryMode::Balanced30Hz);
                    } else {
                        let visible = window.is_visible().unwrap_or(false);
                        if visible {
                            state
                                .engine
                                .set_telemetry_mode(TelemetryMode::Background15Hz);
                        }
                    }
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::rpc_call,
            commands::subscribe_events,
            commands::subscribe_telemetry,
            commands::apply_appearance,
            commands::set_basket_visible,
            commands::is_basket_visible,
            commands::open_main_window,
            commands::dispatch_dropped_payload,
            commands::reveal_in_explorer,
            commands::open_downloaded_file,
            commands::set_clipboard_watcher,
            commands::get_clipboard_watcher,
            commands::update_tray_tooltip,
            commands::read_text_file,
            commands::write_text_file,
            commands::get_browser_integration_status,
            commands::install_browser_integration,
            commands::uninstall_browser_integration,
            commands::open_external_url,
            commands::quit_app,
        ]);

    if let Err(e) = builder.run(tauri::generate_context!()) {
        append_crash_log(
            "FATAL",
            &format!("fatal error running Zing desktop application: {e}"),
        );
        eprintln!("fatal error running Zing desktop application: {e}");
    }
}
