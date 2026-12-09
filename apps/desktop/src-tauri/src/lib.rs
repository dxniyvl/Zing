pub mod associations;
pub mod autostart;
pub mod clipboard;
pub mod commands;
pub mod dwm;
pub mod shell;
pub mod tray;
pub mod updater;

use std::backtrace::Backtrace;
use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_window_state::{AppHandleExt, StateFlags, WindowExt};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{ServerEvent, TelemetryMode};

#[cfg(windows)]
use zing_ipc::{
    ClientKind, IpcError, PipeClient, SingleInstanceGuard, default_mutex_name, default_pipe_name,
};

const MAX_PENDING_MAIN_EVENTS: usize = 64;

/// Payload delivered to the `main` WebView to open the Download File Info modal pre-filled from
/// the browser extension (e.g., clicking "Trim / Clip" in the floating video pill).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AddDownloadPromptPayload {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_page_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<zing_ipc::MediaManifestSummary>,
    #[serde(default)]
    pub focus_trim: bool,
    #[serde(default)]
    pub ephemeral_session: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_token: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct OpenTorrentInputsPayload {
    pub inputs: Vec<String>,
    pub ephemeral_session: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct OpenTorrentFilesPayload {
    pub files: Vec<commands::PickedTorrentFile>,
    pub ephemeral_session: bool,
}

/// Queued `main`-targeted UI events buffered while the `main` WebView2 is destroyed in tray or
/// still booting after reopen so zero clipboard/Drop-Basket/deep-link actions are ever dropped.
#[derive(Debug, Clone)]
pub enum PendingMainEvent {
    DroppedUrls(Vec<String>),
    ClipboardUrls(Vec<String>),
    OpenTorrentInputs(OpenTorrentInputsPayload),
    OpenTorrentFiles(OpenTorrentFilesPayload),
    OpenAddDownloadPrompt(AddDownloadPromptPayload),
    UiAction(String),
}

/// Synchronizes window readiness, suspended state, and buffered `main` events under a single lock
/// so concurrent `emit_or_queue_main_event` calls cannot race `notify_main_ready` or `flush_pending_main_events`.
#[derive(Debug, Default)]
pub struct MainEventGate {
    pub ready: bool,
    pub suspended: bool,
    pub flushing: bool,
    pub queue: VecDeque<PendingMainEvent>,
}

impl MainEventGate {
    pub fn new(suspended: bool) -> Self {
        Self {
            ready: false,
            suspended,
            flushing: false,
            queue: VecDeque::new(),
        }
    }

    pub fn decide_or_enqueue(
        &mut self,
        has_window: bool,
        ev: PendingMainEvent,
    ) -> Option<PendingMainEvent> {
        if has_window && self.ready && !self.suspended && !self.flushing {
            return Some(ev);
        }
        while self.queue.len() >= MAX_PENDING_MAIN_EVENTS {
            self.queue.pop_front();
        }
        self.queue.push_back(ev);
        None
    }

    pub fn set_ready_and_drain(&mut self, has_window: bool) -> Vec<PendingMainEvent> {
        self.ready = true;
        if has_window && !self.suspended {
            self.queue.drain(..).collect()
        } else {
            Vec::new()
        }
    }

    pub fn flush_if_ready(&mut self, has_window: bool) -> Vec<PendingMainEvent> {
        if has_window && self.ready && !self.suspended {
            self.queue.drain(..).collect()
        } else {
            Vec::new()
        }
    }

    pub fn begin_flush_if_ready(&mut self, has_window: bool) -> Option<Vec<PendingMainEvent>> {
        if has_window && self.ready && !self.suspended && !self.flushing && !self.queue.is_empty() {
            self.flushing = true;
            Some(self.queue.drain(..).collect())
        } else {
            None
        }
    }

    pub fn set_ready_and_begin_flush(
        &mut self,
        has_window: bool,
    ) -> Option<Vec<PendingMainEvent>> {
        self.ready = true;
        self.begin_flush_if_ready(has_window)
    }

    pub fn continue_or_finish_flush(&mut self, has_window: bool) -> Vec<PendingMainEvent> {
        if has_window && self.ready && !self.suspended && !self.queue.is_empty() {
            self.queue.drain(..).collect()
        } else {
            self.flushing = false;
            Vec::new()
        }
    }

    pub fn set_suspended(&mut self, suspended: bool) {
        self.suspended = suspended;
    }

    pub fn set_ready(&mut self, ready: bool) {
        self.ready = ready;
    }
}

/// Shared application state managed by the Tauri v2 host.
pub struct AppState {
    pub engine: Arc<DownloadEngine>,
    pub started_at: Instant,
    pub shutdown: CancellationToken,
    pub data_dir: PathBuf,
    pub clipboard_enabled: Arc<AtomicBool>,
    pub clipboard_wake: Arc<Notify>,
    pub clipboard_self_copied: Arc<Mutex<Option<(String, Instant)>>>,
    pub close_to_tray: Arc<AtomicBool>,
    pub quitting: Arc<AtomicBool>,
    pub main_suspended: Arc<AtomicBool>,
    pub main_minimized: Arc<AtomicBool>,
    pub main_dirty: Arc<AtomicBool>,
    pub main_pending_reveal: Arc<AtomicBool>,
    pub main_reveal_gen: Arc<AtomicU64>,
    pub main_destroying: Arc<AtomicBool>,
    pub main_reopen_requested: Arc<AtomicBool>,
    pub basket_destroying: Arc<AtomicBool>,
    pub basket_reopen_requested: Arc<AtomicBool>,
    pub main_thread_id: std::thread::ThreadId,
    pub main_event_gate: Mutex<MainEventGate>,
    pub last_appearance: Mutex<(String, String)>,
    pub tray: Mutex<Option<tray::TrayHandles>>,
    pub event_subs: Mutex<HashMap<String, CancellationToken>>,
    pub update_check_cache:
        tokio::sync::Mutex<Option<(Instant, Option<updater::AppUpdateInfo>)>>,
    pub dismissed_update_version: Mutex<Option<String>>,
    pub update_installing: Arc<AtomicBool>,
    pub locked_installer: Mutex<Option<std::fs::File>>,
}

#[inline]
pub(crate) fn webview_data_dir(state: &AppState) -> PathBuf {
    state.data_dir.join("EBWebView")
}

fn emit_pending_event_now(app: &tauri::AppHandle, ev: PendingMainEvent) {
    match ev {
        PendingMainEvent::DroppedUrls(urls) => {
            let _ = app.emit_to("main", "zing://dropped-urls", &urls);
        }
        PendingMainEvent::ClipboardUrls(urls) => {
            let _ = app.emit_to("main", "zing://clipboard-urls", &urls);
        }
        PendingMainEvent::OpenTorrentInputs(payload) => {
            let _ = app.emit_to("main", "zing://open-torrent-inputs", &payload);
        }
        PendingMainEvent::OpenTorrentFiles(payload) => {
            let _ = app.emit_to("main", "zing://open-torrent-files", &payload);
        }
        PendingMainEvent::OpenAddDownloadPrompt(prompt) => {
            let _ = app.emit_to("main", "zing://open-add-download-prompt", &prompt);
        }
        PendingMainEvent::UiAction(act) => {
            let _ = app.emit_to("main", "zing://ui-action", act);
        }
    }
}

/// Parses `--open <arg>` and positional `.torrent` / `magnet:` startup arguments.
pub(crate) fn parse_startup_torrent_inputs<I, S>(args: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut iter = args.into_iter().map(Into::into);
    let _ = iter.next();

    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut expect_open = false;

    for token in iter {
        let trimmed = token.trim();
        if expect_open {
            expect_open = false;
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
            continue;
        }
        if trimmed == "--open" {
            expect_open = true;
            continue;
        }
        if trimmed.starts_with('-') {
            continue;
        }
        let lower = trimmed.to_ascii_lowercase();
        if (lower.starts_with("magnet:") || lower.ends_with(".torrent"))
            && seen.insert(trimmed.to_string())
        {
            out.push(trimmed.to_string());
        }
    }
    out
}

async fn enqueue_torrent_inputs_for_ui(
    app: &tauri::AppHandle,
    state: &AppState,
    inputs: Vec<String>,
    ephemeral_session: bool,
) {
    let mut magnets = Vec::new();
    let mut files = Vec::new();

    for raw in inputs {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if zing_core::torrent::is_magnet_uri(trimmed) {
            magnets.push(trimmed.to_string());
        } else {
            let p = std::path::Path::new(trimmed);
            if p.extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("torrent"))
            {
                match commands::read_torrent_file_limited(p).await {
                    Ok(picked) => files.push(picked),
                    Err(err) => warn!("ignoring startup/forwarded .torrent '{}': {err}", p.display()),
                }
            }
        }
    }

    if !magnets.is_empty() {
        emit_or_queue_main_event(
            app,
            state,
            PendingMainEvent::OpenTorrentInputs(OpenTorrentInputsPayload {
                inputs: magnets,
                ephemeral_session,
            }),
        );
    }
    if !files.is_empty() {
        emit_or_queue_main_event(
            app,
            state,
            PendingMainEvent::OpenTorrentFiles(OpenTorrentFilesPayload {
                files,
                ephemeral_session,
            }),
        );
    }
}

/// Emits a `main`-targeted UI event immediately if `main` is live and ready, or buffers it in
/// `main_event_gate` until `notify_main_ready` fires after reopen.
pub(crate) fn emit_or_queue_main_event(
    app: &tauri::AppHandle,
    state: &AppState,
    ev: PendingMainEvent,
) {
    let has_window = app.get_webview_window("main").is_some();
    let immediate = state
        .main_event_gate
        .lock()
        .ok()
        .and_then(|mut gate| gate.decide_or_enqueue(has_window, ev));
    if let Some(ev) = immediate {
        emit_pending_event_now(app, ev);
    }
}

struct MainFlushGuard<'a> {
    gate: &'a Mutex<MainEventGate>,
}

impl Drop for MainFlushGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut gate) = self.gate.lock() {
            gate.flushing = false;
        }
    }
}

fn drain_gate_in_fifo_order(
    app: &tauri::AppHandle,
    state: &AppState,
    initial_batch: Option<Vec<PendingMainEvent>>,
) {
    let Some(mut batch) = initial_batch else {
        return;
    };
    let _guard = MainFlushGuard {
        gate: &state.main_event_gate,
    };
    while !batch.is_empty() {
        for ev in batch {
            emit_pending_event_now(app, ev);
        }
        let has_window = app.get_webview_window("main").is_some();
        batch = state
            .main_event_gate
            .lock()
            .map(|mut gate| gate.continue_or_finish_flush(has_window))
            .unwrap_or_default();
    }
}

/// Flushes any buffered `PendingMainEvent`s once `main` is visible and JS listeners are attached.
pub(crate) fn flush_pending_main_events(app: &tauri::AppHandle, state: &AppState) {
    let has_window = app.get_webview_window("main").is_some();
    let initial = state
        .main_event_gate
        .lock()
        .ok()
        .and_then(|mut gate| gate.begin_flush_if_ready(has_window));
    drain_gate_in_fifo_order(app, state, initial);
}

/// Reveals and focuses a newly created `main` window once React hydration + DWM appearance sync
/// complete (or if the safety fallback timer fires), applying saved maximize state and refreshing
/// native DWM material on the now-visible HWND so the very first visible frame has no transparent flash.
pub(crate) fn reveal_main_window_if_pending(app: &tauri::AppHandle, state: &AppState) {
    if !state.main_pending_reveal.swap(false, Ordering::AcqRel) {
        return;
    }
    let Some(win) = app.get_webview_window("main") else {
        return;
    };
    let (theme, backdrop) = state
        .last_appearance
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| ("system".to_string(), "auto".to_string()));
    if !shell::is_portable_mode() {
        let _ = win.restore_state(StateFlags::MAXIMIZED);
    }
    let _ = dwm::apply_window_material(&win, &theme, &backdrop, false);
    let _ = win.show();
    let _ = win.set_focus();
    recompute_telemetry_mode(app, state);
}

/// Marks `main` ready, reveals the freshly hydrated window if still pending, and atomically drains
/// any buffered events queued prior to readiness.
pub(crate) fn mark_main_ready_and_flush(app: &tauri::AppHandle, state: &AppState) {
    reveal_main_window_if_pending(app, state);
    let has_window = app.get_webview_window("main").is_some();
    let initial = state
        .main_event_gate
        .lock()
        .ok()
        .and_then(|mut gate| gate.set_ready_and_begin_flush(has_window));
    drain_gate_in_fifo_order(app, state, initial);
}

pub(crate) fn compute_telemetry_mode(
    main_visible: bool,
    main_focused: bool,
    basket_visible: bool,
    has_inspected: bool,
) -> TelemetryMode {
    if main_visible && main_focused && has_inspected {
        TelemetryMode::Interactive60Hz
    } else if main_visible && main_focused {
        TelemetryMode::Balanced30Hz
    } else if main_visible {
        TelemetryMode::Background15Hz
    } else if basket_visible {
        TelemetryMode::Basket4Hz
    } else {
        TelemetryMode::Idle0Hz
    }
}

/// Computes the exact engine telemetry cadence from live window visibility, focus, minimize,
/// basket presence, and active inspector state — eliminating stuck high-rate ticks when hidden
/// or minimized and ensuring the Drop Basket always receives ticks when open.
pub(crate) fn recompute_telemetry_mode(app: &tauri::AppHandle, state: &AppState) {
    let main_win = app.get_webview_window("main");
    let main_visible = main_win
        .as_ref()
        .is_some_and(|w| w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false));
    let main_focused = main_visible
        && main_win
            .as_ref()
            .is_some_and(|w| w.is_focused().unwrap_or(false));
    let basket_visible = app
        .get_webview_window("basket")
        .is_some_and(|w| w.is_visible().unwrap_or(false));
    let has_inspected = state.engine.has_inspected_download();

    let next_mode = compute_telemetry_mode(main_visible, main_focused, basket_visible, has_inspected);
    state.engine.set_telemetry_mode(next_mode);
}

pub(crate) fn handle_main_window_build_error(
    pending_reveal: &AtomicBool,
    main_already_exists: bool,
) {
    if !main_already_exists {
        pending_reveal.store(false, Ordering::Release);
    }
}

/// Lazily creates (or restores/focuses) the `main` WebView2 window, keeping a newly created
/// window hidden until `notify_main_ready` (with a safety timeout fallback) so it never paints
/// an empty/uncomposited frame before downloads & DWM backdrop are ready.
pub(crate) fn show_or_create_main_window(
    app: &tauri::AppHandle,
    state: &AppState,
) -> Result<(), String> {
    if std::thread::current().id() == state.main_thread_id {
        return show_or_create_main_window_on_main_thread(app, state);
    }
    let handle = app.clone();
    app.run_on_main_thread(move || {
        if let Some(st) = handle.try_state::<Arc<AppState>>() {
            let _ = show_or_create_main_window_on_main_thread(&handle, &st);
        }
    })
    .map_err(|e| e.to_string())
}

fn show_or_create_main_window_on_main_thread(
    app: &tauri::AppHandle,
    state: &AppState,
) -> Result<(), String> {
    if state.main_destroying.load(Ordering::Acquire) {
        state.main_reopen_requested.store(true, Ordering::Release);
        return Ok(());
    }
    if let Some(win) = app.get_webview_window("main") {
        if state.main_pending_reveal.load(Ordering::Acquire) {
            return Ok(());
        }
        state.main_minimized.store(false, Ordering::Release);
        state.main_suspended.store(false, Ordering::Release);
        if let Ok(mut gate) = state.main_event_gate.lock() {
            gate.set_suspended(false);
        }
        dwm::resume_webview(&win);
        if win.is_minimized().unwrap_or(false) {
            let _ = win.unminimize();
        }
        if !win.is_maximized().unwrap_or(false) {
            dwm::ensure_main_window_visible(&win);
        }
        let _ = win.show();
        let _ = win.set_focus();
        recompute_telemetry_mode(app, state);
        flush_pending_main_events(app, state);
        if state.main_dirty.swap(false, Ordering::AcqRel) {
            let _ = app.emit_to("main", "zing://resync", ());
        }
        return Ok(());
    }

    if let Ok(mut gate) = state.main_event_gate.lock() {
        gate.set_ready(false);
        gate.set_suspended(false);
    }
    state.main_minimized.store(false, Ordering::Release);
    state.main_suspended.store(false, Ordering::Release);
    state.main_dirty.store(false, Ordering::Release);
    state.main_pending_reveal.store(true, Ordering::Release);
    let reveal_gen = state.main_reveal_gen.fetch_add(1, Ordering::AcqRel) + 1;

    let (theme, backdrop) = state
        .last_appearance
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| ("system".to_string(), "auto".to_string()));

    let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("Zing")
        .inner_size(1480.0, 680.0)
        .min_inner_size(860.0, 540.0)
        .center()
        .resizable(true)
        .decorations(false)
        .transparent(true)
        .shadow(true)
        .visible(false)
        .data_directory(webview_data_dir(state));

    #[cfg(windows)]
    {
        builder = builder.additional_browser_args(dwm::WEBVIEW_BROWSER_ARGS);
    }

    let win = match builder.build() {
        Ok(win) => win,
        Err(e) => {
            handle_main_window_build_error(
                &state.main_pending_reveal,
                app.get_webview_window("main").is_some(),
            );
            return Err(e.to_string());
        }
    };
    let _ = dwm::apply_window_material(&win, &theme, &backdrop, false);
    dwm::configure_webview_settings(&win);

    // Safety fallback: reveal `main` on the GUI thread if frontend boot ever stalls > 1.5 s.
    let app_handle = app.clone();
    let shutdown = state.shutdown.clone();
    tauri::async_runtime::spawn(async move {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(std::time::Duration::from_millis(1500)) => {}
        }
        let main_handle = app_handle.clone();
        let _ = app_handle.run_on_main_thread(move || {
            if let Some(st) = main_handle.try_state::<Arc<AppState>>()
                && st.main_reveal_gen.load(Ordering::Acquire) == reveal_gen
                && st.main_pending_reveal.load(Ordering::Acquire)
            {
                reveal_main_window_if_pending(&main_handle, &st);
            }
        });
    });

    Ok(())
}

/// Saves window geometry, cancels `main` IPC subscriptions, and destroys the `main` WebView2
/// window so closing to tray frees 100% of `main` renderer + GPU WebView2 Private Commit.
pub(crate) fn destroy_main_window(app: &tauri::AppHandle, state: &AppState) {
    if std::thread::current().id() == state.main_thread_id {
        destroy_main_window_on_main_thread(app, state);
        return;
    }
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(st) = handle.try_state::<Arc<AppState>>() {
            destroy_main_window_on_main_thread(&handle, &st);
        }
    });
}

fn destroy_main_window_on_main_thread(app: &tauri::AppHandle, state: &AppState) {
    if !shell::is_portable_mode() {
        let _ = app.save_window_state(StateFlags::all());
    }
    state.main_pending_reveal.store(false, Ordering::Release);
    state.main_reveal_gen.fetch_add(1, Ordering::AcqRel);
    if let Ok(mut subs) = state.event_subs.lock()
        && let Some(tok) = subs.remove("main")
    {
        tok.cancel();
    }
    if let Ok(mut gate) = state.main_event_gate.lock() {
        gate.set_suspended(true);
        gate.set_ready(false);
    }
    state.main_suspended.store(true, Ordering::Release);
    state.main_minimized.store(false, Ordering::Release);
    if let Some(main_win) = app.get_webview_window("main") {
        // Hide immediately before async `destroy()` so `recompute_telemetry_mode` sees `Idle0Hz`
        // right away instead of observing stale `is_visible() == true` while `WM_DESTROY` is queued.
        state.main_destroying.store(true, Ordering::Release);
        let _ = main_win.hide();
        if main_win.destroy().is_err() {
            state.main_destroying.store(false, Ordering::Release);
        }
    }
    recompute_telemetry_mode(app, state);
    let eng = state.engine.clone();
    tauri::async_runtime::spawn(async move {
        eng.trim_idle_memory_async().await;
    });
}

/// Lazily creates (or reveals) the Floating Drop Basket window backed by the lean `basket.html`
/// entry point, clamping it inside visible monitor bounds and applying native DWM styling.
pub(crate) fn show_or_create_basket(
    app: &tauri::AppHandle,
    state: &AppState,
) -> Result<(), String> {
    if std::thread::current().id() == state.main_thread_id {
        return show_or_create_basket_on_main_thread(app, state);
    }
    let handle = app.clone();
    app.run_on_main_thread(move || {
        if let Some(st) = handle.try_state::<Arc<AppState>>() {
            let _ = show_or_create_basket_on_main_thread(&handle, &st);
        }
    })
    .map_err(|e| e.to_string())
}

pub(crate) fn show_or_create_basket_on_main_thread(
    app: &tauri::AppHandle,
    state: &AppState,
) -> Result<(), String> {
    if state.basket_destroying.load(Ordering::Acquire) {
        state.basket_reopen_requested.store(true, Ordering::Release);
        return Ok(());
    }
    let (theme, backdrop) = state
        .last_appearance
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| ("system".to_string(), "auto".to_string()));

    let mut created = false;
    let basket = if let Some(existing) = app.get_webview_window("basket") {
        existing
    } else {
        created = true;
        let mut builder =
            WebviewWindowBuilder::new(app, "basket", WebviewUrl::App("basket.html".into()))
                .title("Zing Drop Basket")
                .inner_size(148.0, 50.0)
                .position(0.0, 0.0)
                .resizable(false)
                .maximizable(false)
                .minimizable(false)
                .decorations(false)
                .transparent(true)
                .always_on_top(true)
                .skip_taskbar(true)
                .shadow(true)
                .focused(false)
                .visible(false)
                .data_directory(webview_data_dir(state));

        #[cfg(windows)]
        {
            builder = builder.additional_browser_args(dwm::WEBVIEW_BROWSER_ARGS);
        }

        builder.build().map_err(|e| e.to_string())?
    };

    dwm::configure_drop_basket_window(&basket);
    if created {
        dwm::configure_webview_settings(&basket);
    }
    let _ = dwm::apply_window_material(&basket, &theme, &backdrop, true);
    dwm::ensure_basket_in_bounds(&basket);
    basket.show().map_err(|e| e.to_string())?;

    if let Ok(guard) = state.tray.lock()
        && let Some(handles) = guard.as_ref()
    {
        let _ = handles.basket_item.set_checked(true);
    }
    let _ = app.emit_to("main", "zing://basket-visibility", true);
    recompute_telemetry_mode(app, state);
    Ok(())
}

/// Destroys the Floating Drop Basket WebView2 window and cancels its telemetry subscription
/// so hiding the basket reclaims 100% of its WebView2 RAM (~35–80 MB).
pub(crate) fn destroy_basket(app: &tauri::AppHandle, state: &AppState) {
    if std::thread::current().id() == state.main_thread_id {
        destroy_basket_on_main_thread(app, state);
        return;
    }
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(st) = handle.try_state::<Arc<AppState>>() {
            destroy_basket_on_main_thread(&handle, &st);
        }
    });
}

fn destroy_basket_on_main_thread(app: &tauri::AppHandle, state: &AppState) {
    if let Ok(mut subs) = state.event_subs.lock()
        && let Some(tok) = subs.remove("basket")
    {
        tok.cancel();
    }
    if let Some(basket) = app.get_webview_window("basket") {
        state.basket_destroying.store(true, Ordering::Release);
        let _ = basket.hide();
        if basket.destroy().is_err() {
            state.basket_destroying.store(false, Ordering::Release);
        }
    }
    if let Ok(guard) = state.tray.lock()
        && let Some(handles) = guard.as_ref()
    {
        let _ = handles.basket_item.set_checked(false);
    }
    let _ = app.emit_to("main", "zing://basket-visibility", false);
    recompute_telemetry_mode(app, state);
}

const CRASH_LOG_ROTATE_BYTES: u64 = 1024 * 1024;

fn rotate_crash_log_in_dir(log_dir: &std::path::Path) {
    let log_path = log_dir.join("crash.log");
    if let Ok(meta) = std::fs::metadata(&log_path)
        && meta.len() > CRASH_LOG_ROTATE_BYTES
    {
        let rotated = log_dir.join("crash.log.1");
        let _ = std::fs::remove_file(&rotated);
        let _ = std::fs::rename(&log_path, &rotated);
    }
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

#[derive(Debug, Default)]
struct DaemonCliOptions {
    db_path: Option<PathBuf>,
    pipe_name: Option<String>,
    save_dir: Option<PathBuf>,
    limit: Option<String>,
    proxy: Option<String>,
}

fn should_run_headless_daemon<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter().skip(1).any(|arg| {
        let s = arg.as_ref();
        s == "--daemon" || s == "--db" || s.starts_with("--db=")
    })
}

fn parse_daemon_cli_options<I, S>(args: I) -> DaemonCliOptions
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut opts = DaemonCliOptions::default();
    let mut iter = args.into_iter().map(Into::into);
    let _ = iter.next();
    while let Some(tok) = iter.next() {
        if let Some(v) = tok.strip_prefix("--db=") {
            opts.db_path = Some(PathBuf::from(v));
        } else if tok == "--db" {
            if let Some(v) = iter.next() {
                opts.db_path = Some(PathBuf::from(v));
            }
        } else if let Some(v) = tok.strip_prefix("--pipe=") {
            opts.pipe_name = Some(v.to_string());
        } else if tok == "--pipe" {
            if let Some(v) = iter.next() {
                opts.pipe_name = Some(v);
            }
        } else if let Some(v) = tok.strip_prefix("--path=") {
            opts.save_dir = Some(PathBuf::from(v));
        } else if tok == "--path" {
            if let Some(v) = iter.next() {
                opts.save_dir = Some(PathBuf::from(v));
            }
        } else if let Some(v) = tok.strip_prefix("--limit=") {
            opts.limit = Some(v.to_string());
        } else if tok == "--limit" {
            if let Some(v) = iter.next() {
                opts.limit = Some(v);
            }
        } else if let Some(v) = tok.strip_prefix("--proxy=") {
            opts.proxy = Some(v.to_string());
        } else if tok == "--proxy"
            && let Some(v) = iter.next()
        {
            opts.proxy = Some(v);
        }
    }
    opts
}

fn parse_daemon_rate_limit(raw: &str) -> Result<Option<u64>, String> {
    let s = raw.trim().to_ascii_uppercase();
    if s.is_empty() || s == "OFF" || s == "NONE" || s == "0" || s == "UNLIMITED" {
        return Ok(None);
    }
    let (num_part, mult): (&str, f64) = if let Some(n) = s
        .strip_suffix("GB/S")
        .or_else(|| s.strip_suffix("GB"))
        .or_else(|| s.strip_suffix('G'))
    {
        (n, 1024.0 * 1024.0 * 1024.0)
    } else if let Some(n) = s
        .strip_suffix("MB/S")
        .or_else(|| s.strip_suffix("MB"))
        .or_else(|| s.strip_suffix('M'))
    {
        (n, 1024.0 * 1024.0)
    } else if let Some(n) = s
        .strip_suffix("KB/S")
        .or_else(|| s.strip_suffix("KB"))
        .or_else(|| s.strip_suffix('K'))
    {
        (n, 1024.0)
    } else if let Some(n) = s.strip_suffix("B/S").or_else(|| s.strip_suffix('B')) {
        (n, 1.0)
    } else {
        (s.as_str(), 1.0)
    };
    let val: f64 = num_part
        .trim()
        .parse()
        .map_err(|e| format!("invalid --limit '{raw}': {e}"))?;
    if !val.is_finite() || val < 0.0 {
        return Err(format!("--limit must be non-negative: '{raw}'"));
    }
    let bps = (val * mult).round() as u64;
    Ok((bps > 0).then_some(bps))
}

fn resolve_daemon_pipe_name(pipe_arg: Option<&str>, db_arg: Option<&std::path::Path>) -> String {
    use sha2::{Digest, Sha256};
    if let Some(p) = pipe_arg {
        return p.to_string();
    }
    if let Some(db) = db_arg {
        let normalized = zing_ipc::normalize_db_path_for_pipe_hash(db);
        let mut hasher = Sha256::new();
        hasher.update(zing_ipc::current_user_sid().as_bytes());
        hasher.update(b":");
        hasher.update(zing_ipc::current_session_id().to_le_bytes());
        hasher.update(b":");
        hasher.update(normalized.as_bytes());
        let digest = hex::encode(hasher.finalize());
        return format!(r"\\.\pipe\zing.engine.db.{}", &digest[..16]);
    }
    #[cfg(windows)]
    {
        default_pipe_name()
    }
    #[cfg(not(windows))]
    {
        r"\\.\pipe\zing.engine.v1".to_string()
    }
}

fn mimalloc_idle_trim_hook() -> Arc<dyn Fn() + Send + Sync> {
    // `libmimalloc-sys` always compiles `mi_collect` in its static C library, though its Rust
    // binding is gated behind `extended` (which requires `cty`). Importing the symbol directly
    // keeps `Cargo.lock` unchanged while calling `mi_collect(true)` on idle trim.
    unsafe extern "C" {
        fn mi_collect(force: bool);
    }
    Arc::new(|| {
        // SAFETY: `mi_collect(true)` asks mimalloc to release unused segments back to the OS.
        unsafe {
            mi_collect(true);
        }
    })
}

#[cfg(any(windows, test))]
fn daemon_mutex_name(
    pipe_arg: Option<&str>,
    db_arg: Option<&std::path::Path>,
    resolved_pipe_name: &str,
) -> String {
    use sha2::{Digest, Sha256};
    if pipe_arg.is_some() {
        let mut hasher = Sha256::new();
        hasher.update(resolved_pipe_name.as_bytes());
        let digest = hex::encode(hasher.finalize());
        format!("Local\\Zing.Instance.Custom.{}", &digest[..16])
    } else if let Some(db) = db_arg {
        let normalized = zing_ipc::normalize_db_path_for_pipe_hash(db);
        let mut hasher = Sha256::new();
        hasher.update(normalized.as_bytes());
        let digest = hex::encode(hasher.finalize());
        format!("Local\\Zing.Instance.Db.{}", &digest[..16])
    } else {
        #[cfg(windows)]
        {
            default_mutex_name()
        }
        #[cfg(not(windows))]
        {
            "Local\\Zing.Instance.Default".to_string()
        }
    }
}

fn absolutize_torrent_inputs(inputs: Vec<String>) -> Vec<String> {
    inputs
        .into_iter()
        .map(|raw| {
            let trimmed = raw.trim();
            if zing_core::torrent::is_magnet_uri(trimmed) {
                return trimmed.to_string();
            }
            std::path::absolute(std::path::Path::new(trimmed))
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| trimmed.to_string())
        })
        .collect()
}

fn run_headless_daemon_from_args() {
    let raw_args: Vec<String> = std::env::args_os()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let opts = parse_daemon_cli_options(raw_args);
    let data_dir = shell::resolve_data_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    let db_path = opts.db_path.clone().unwrap_or_else(|| data_dir.join("state.db"));
    let default_downloads = opts
        .save_dir
        .clone()
        .unwrap_or_else(shell::resolve_default_downloads_dir);
    let _ = std::fs::create_dir_all(&default_downloads);
    let pipe_name = resolve_daemon_pipe_name(opts.pipe_name.as_deref(), opts.db_path.as_deref());

    let worker_threads = 4.min(
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4),
    );
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(64)
        .thread_keep_alive(std::time::Duration::from_secs(15))
        .thread_stack_size(1024 * 1024)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            append_crash_log("FATAL", &format!("daemon Tokio runtime build failed: {e}"));
            eprintln!("failed to build Tokio runtime: {e}");
            std::process::exit(1);
        }
    };

    let res: Result<(), String> = rt.block_on(async move {
        let shutdown = CancellationToken::new();
        let mut cfg = EngineConfig::new(db_path.clone(), default_downloads);
        cfg.managed_tools_dir = Some(
            db_path
                .parent()
                .map(|p| p.join("bin"))
                .unwrap_or_else(|| data_dir.join("bin")),
        );
        cfg.power_executor =
            zing_core::scheduler::WindowsPowerExecutor::with_shutdown(shutdown.clone());
        cfg.on_idle_trim = Some(mimalloc_idle_trim_hook());

        if let Some(ref lim) = opts.limit {
            cfg.global_speed_limit_bps = parse_daemon_rate_limit(lim)?;
        }
        if let Some(ref proxy_raw) = opts.proxy {
            cfg.default_proxy = Some(
                zing_core::net::proxy::parse_proxy_url(proxy_raw)
                    .map_err(|e| e.to_string())?,
            );
        }

        #[cfg(windows)]
        let engine = {
            let mutex_name = daemon_mutex_name(
                opts.pipe_name.as_deref(),
                opts.db_path.as_deref(),
                &pipe_name,
            );
            let guard = SingleInstanceGuard::acquire(&mutex_name)
                .map_err(|e| format!("failed to acquire single-instance mutex: {e}"))?;
            Arc::new(
                DownloadEngine::new_with_guard(cfg, guard).map_err(|e| e.to_string())?,
            )
        };
        #[cfg(not(windows))]
        let engine = Arc::new(DownloadEngine::new(cfg).map_err(|e| e.to_string())?);

        let shutdown_sig = shutdown.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            shutdown_sig.cancel();
        });

        #[cfg(windows)]
        {
            zing_core::ipc_server::serve_named_pipe(pipe_name, engine.clone(), shutdown)
                .await
                .map_err(|e| e.to_string())?;
        }
        #[cfg(not(windows))]
        {
            shutdown.cancelled().await;
        }
        engine.shutdown_graceful().await;
        Ok(())
    });

    if let Err(err) = res {
        append_crash_log("FATAL", &format!("headless daemon error: {err}"));
        eprintln!("Zing headless daemon error: {err}");
        std::process::exit(1);
    }
}

/// Initializes the single-instance desktop shell, embeds `DownloadEngine`, binds the
/// per-user Windows Named Pipe RPC server, applies native DWM Mica + `DWMWCP_ROUND`,
/// and wires the Floating Drop Basket and System Tray.
pub fn run() {
    install_panic_hook();
    rotate_crash_log_in_dir(&shell::resolve_data_dir().join("logs"));

    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,zing_core=info")),
        )
        .try_init();

    // Early headless daemon/DB check BEFORE any Tauri/WebView2 setup.
    let raw_args: Vec<String> = std::env::args_os()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    if should_run_headless_daemon(&raw_args) {
        run_headless_daemon_from_args();
        return;
    }

    let startup_torrent_inputs = parse_startup_torrent_inputs(raw_args.iter().cloned());
    let start_background =
        raw_args.iter().any(|a| a == "--background") && startup_torrent_inputs.is_empty();

    // Enforce single authoritative engine instance per Windows user session.
    #[cfg(windows)]
    let instance_guard = match SingleInstanceGuard::acquire(&default_mutex_name()) {
        Ok(guard) => Some(guard),
        Err(IpcError::AlreadyRunning) => {
            if !startup_torrent_inputs.is_empty() {
                let forwarded_inputs = absolutize_torrent_inputs(startup_torrent_inputs);
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                if let Ok(rt) = rt {
                    let client = PipeClient::new(default_pipe_name());
                    if let Err(err) = rt.block_on(client.call_with_timeout(
                        ClientKind::UiMain,
                        "system.open_torrent_inputs",
                        serde_json::json!({
                            "inputs": forwarded_inputs,
                            "source": "cli_open",
                        }),
                        std::time::Duration::from_secs(5),
                    )) {
                        warn!("failed to forward startup torrent inputs to running instance: {err}");
                    }
                }
            } else if !start_background {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                if let Ok(rt) = rt {
                    let client = PipeClient::new(default_pipe_name());
                    if let Err(err) = rt.block_on(client.call_with_timeout(
                        ClientKind::UiMain,
                        "system.focus_ui",
                        serde_json::json!({ "window": "main" }),
                        std::time::Duration::from_secs(5),
                    )) {
                        warn!("failed to focus running instance over IPC: {err}");
                    }
                }
            }
            return;
        }
        Err(e) => {
            let msg = format!("failed to acquire single-instance mutex: {e}");
            append_crash_log("FATAL", &msg);
            eprintln!("Zing startup error: {msg}");
            std::process::exit(1);
        }
    };

    let is_portable = shell::is_portable_mode();
    let is_msix = shell::is_msix_packaged();
    let data_dir = shell::resolve_data_dir();
    let _ = std::fs::create_dir_all(&data_dir);
    if !is_portable && !is_msix {
        let _ = zing_core::nmh_installer::repair_legacy_nmh_manifests();
    }
    let db_path = data_dir.join("state.db");
    let default_downloads = shell::resolve_default_downloads_dir();
    let _ = std::fs::create_dir_all(&default_downloads);

    let shutdown = CancellationToken::new();
    let mut cfg = EngineConfig::new(db_path, default_downloads);
    cfg.managed_tools_dir = Some(data_dir.join("bin"));
    cfg.power_executor =
        zing_core::scheduler::WindowsPowerExecutor::with_shutdown(shutdown.clone());
    cfg.on_idle_trim = Some(mimalloc_idle_trim_hook());

    // Strip `StateFlags::VISIBLE` and `StateFlags::MAXIMIZED` from automatic plugin restore so
    // `main` stays strictly hidden while DWM Mica + theme styling are applied before `.show()`,
    // and maximize is applied right after `apply_window_material`.
    let window_state_flags = StateFlags::all()
        .difference(StateFlags::VISIBLE)
        .difference(StateFlags::MAXIMIZED);

    // Bound Tokio worker threads (max 4) and blocking pool (max 64) so 8–24 thread CPUs
    // avoid excess worker stacks while 2–4 concurrent downloads × 16–32 workers can overlap
    // blocking disk I/O without head-of-line queuing stalls.
    let worker_threads = 4.min(
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4),
    );
    let tokio_rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(64)
        .thread_keep_alive(std::time::Duration::from_secs(15))
        .thread_stack_size(1024 * 1024)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            append_crash_log("FATAL", &format!("failed to build Tokio runtime: {e}"));
            eprintln!("failed to build Tokio runtime: {e}");
            return;
        }
    };
    tauri::async_runtime::set(tokio_rt.handle().clone());

    // Tauri invokes `.setup()` on the main GUI thread without entering its Tokio runtime, so we
    // explicitly enter `tauri::async_runtime::handle()` while constructing `DownloadEngine`.
    let mut builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_opener::init());
    if !is_portable {
        builder = builder.plugin(
            tauri_plugin_window_state::Builder::default()
                .with_denylist(&["basket"])
                .with_state_flags(window_state_flags)
                .build(),
        );
    }

    #[cfg(windows)]
    let guard_slot = Arc::new(Mutex::new(instance_guard));

    let shutdown_for_setup = shutdown.clone();
    let startup_torrents_for_setup = startup_torrent_inputs.clone();
    builder = builder
        .setup(move |app| {
            let mut cfg = cfg.clone();
            if let Ok(res_dir) = app.path().resource_dir() {
                cfg.resource_dir = Some(res_dir);
            }
            // Bind the Named Pipe server BEFORE synchronous SQLite/engine initialization so any
            // fast-fail probe or secondary cold-start sees the listening pipe handle immediately
            // rather than `ERROR_FILE_NOT_FOUND`.
            #[cfg(windows)]
            let prebound_pipe = {
                let pipe_name = default_pipe_name();
                let rt_handle = tauri::async_runtime::handle();
                let _tokio_guard = rt_handle.inner().enter();
                match zing_ipc::PipeServer::bind(&pipe_name) {
                    Ok(srv) => Some((pipe_name, srv)),
                    Err(e) => {
                        warn!("failed to pre-bind Named Pipe RPC server on {pipe_name}: {e}");
                        None
                    }
                }
            };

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

            // Subscribe before spawning the Named Pipe server so any early `FocusUi` or
            // `TorrentPromptRequested` event arriving during UI setup is buffered and never missed.
            let mut early_ev_rx = engine.subscribe_events();

            // Start serving the pre-bound Named Pipe JSON-RPC server immediately after engine
            // creation — BEFORE tray init, `show_or_create_main_window`, or `show_or_create_basket`.
            #[cfg(windows)]
            if let Some((pipe_name, server)) = prebound_pipe {
                let pipe_engine = engine.clone();
                let pipe_shutdown = shutdown_for_setup.clone();
                tauri::async_runtime::spawn(async move {
                    info!("serving Zing Named Pipe RPC server on {pipe_name}");
                    if let Err(e) = zing_core::ipc_server::serve_bound_named_pipe(
                        server,
                        pipe_engine,
                        pipe_shutdown,
                    )
                    .await
                    {
                        warn!("Named Pipe RPC server stopped: {e}");
                    }
                });
            }

            let initial_settings = tauri::async_runtime::block_on(engine.get_settings_async())
                .unwrap_or_default();

            // Self-heal HKCU\...\Run\Zing on boot so reinstalling/moving Zing or legacy unquoted
            // registry values never leave `launch_on_startup: true` silently broken.
            autostart::reconcile_on_boot(initial_settings.launch_on_startup);

            let clipboard_enabled = Arc::new(AtomicBool::new(initial_settings.clipboard_watcher));
            let clipboard_wake = Arc::new(Notify::new());
            let clipboard_self_copied: Arc<Mutex<Option<(String, Instant)>>> =
                Arc::new(Mutex::new(None));
            let close_to_tray = Arc::new(AtomicBool::new(initial_settings.close_to_tray));
            let quitting = Arc::new(AtomicBool::new(false));
            let initial_theme_str = initial_settings.theme.clone();
            let initial_backdrop_str = initial_settings.backdrop_mode.clone();

            let app_state = Arc::new(AppState {
                engine: engine.clone(),
                started_at: Instant::now(),
                shutdown: shutdown_for_setup.clone(),
                data_dir,
                clipboard_enabled: clipboard_enabled.clone(),
                clipboard_wake: clipboard_wake.clone(),
                clipboard_self_copied: clipboard_self_copied.clone(),
                close_to_tray: close_to_tray.clone(),
                quitting: quitting.clone(),
                main_suspended: Arc::new(AtomicBool::new(start_background)),
                main_minimized: Arc::new(AtomicBool::new(false)),
                main_dirty: Arc::new(AtomicBool::new(false)),
                main_pending_reveal: Arc::new(AtomicBool::new(false)),
                main_reveal_gen: Arc::new(AtomicU64::new(0)),
                main_destroying: Arc::new(AtomicBool::new(false)),
                main_reopen_requested: Arc::new(AtomicBool::new(false)),
                basket_destroying: Arc::new(AtomicBool::new(false)),
                basket_reopen_requested: Arc::new(AtomicBool::new(false)),
                main_thread_id: std::thread::current().id(),
                main_event_gate: Mutex::new(MainEventGate::new(start_background)),
                last_appearance: Mutex::new((initial_theme_str.clone(), initial_backdrop_str.clone())),
                tray: Mutex::new(None),
                event_subs: Mutex::new(HashMap::new()),
                update_check_cache: tokio::sync::Mutex::new(None),
                dismissed_update_version: Mutex::new(None),
                update_installing: Arc::new(AtomicBool::new(false)),
                locked_installer: Mutex::new(None),
            });

            if !shell::is_msix_packaged() {
                updater::cleanup_stale_installers(&app_state.data_dir);
            }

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
                    tray::spawn_tray_tooltip_watcher(
                        app.handle().clone(),
                        engine.clone(),
                        shutdown_for_setup.clone(),
                    );
                }
                Err(e) => warn!("system tray init failed: {e}"),
            }

            // Queue any startup `.torrent` / `magnet:` inputs before creating `main` so they
            // flush cleanly via `notify_main_ready`.
            if !startup_torrents_for_setup.is_empty() {
                tauri::async_runtime::block_on(enqueue_torrent_inputs_for_ui(
                    app.handle(),
                    &app_state,
                    startup_torrents_for_setup,
                    false,
                ));
            }

            // Defer creating the `main` WebView2 window on `--background` launches so autostart
            // consumes 0 WebView2 RAM until the user opens the UI from tray / extension / CLI.
            if !start_background {
                let _ = show_or_create_main_window(app.handle(), &app_state);
            }

            // Only create the Floating Drop Basket WebView2 if enabled in settings (saves RAM when off).
            if initial_settings.show_drop_basket {
                let _ = show_or_create_basket(app.handle(), &app_state);
            }
            recompute_telemetry_mode(app.handle(), &app_state);

            // Forward `ServerEvent::FocusUi` and `ServerEvent::TorrentPromptRequested` to `main`.
            {
                let handle = app.handle().clone();
                let ev_shutdown = shutdown_for_setup.clone();
                tauri::async_runtime::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = ev_shutdown.cancelled() => break,
                            res = early_ev_rx.recv() => {
                                match res {
                                    Ok(ServerEvent::FocusUi { window }) => {
                                        if window == "basket" {
                                            if let Some(st) = handle.try_state::<Arc<AppState>>() {
                                                let _ = show_or_create_basket(&handle, &st);
                                            }
                                        } else {
                                            tray::restore_main_window(&handle);
                                        }
                                    }
                                    Ok(ServerEvent::TorrentPromptRequested {
                                        input,
                                        ephemeral_session,
                                        ..
                                    }) => {
                                        if let Some(st) = handle.try_state::<Arc<AppState>>() {
                                            enqueue_torrent_inputs_for_ui(
                                                &handle,
                                                &st,
                                                vec![input],
                                                ephemeral_session,
                                            )
                                            .await;
                                        }
                                        tray::restore_main_window(&handle);
                                    }
                                    Ok(ServerEvent::AddDownloadPromptRequested {
                                        url,
                                        source_page_url,
                                        manifest,
                                        focus_trim,
                                        ephemeral_session,
                                        session_token,
                                    }) => {
                                        if let Some(st) = handle.try_state::<Arc<AppState>>() {
                                            emit_or_queue_main_event(
                                                &handle,
                                                &st,
                                                PendingMainEvent::OpenAddDownloadPrompt(
                                                    AddDownloadPromptPayload {
                                                        url,
                                                        source_page_url,
                                                        manifest,
                                                        focus_trim,
                                                        ephemeral_session,
                                                        session_token,
                                                    },
                                                ),
                                            );
                                        }
                                        tray::restore_main_window(&handle);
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

            // Start deduplicated clipboard URL watcher (0 Hz parked when disabled)
            clipboard::spawn_clipboard_watcher(
                app.handle().clone(),
                engine.clone(),
                clipboard_enabled,
                clipboard_wake,
                clipboard_self_copied,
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
                            destroy_main_window(app, &state);
                        } else {
                            api.prevent_close();
                            let _ = window.hide();
                            initiate_graceful_exit(app.clone());
                        }
                    } else if label == "basket" {
                        api.prevent_close();
                        destroy_basket(app, &state);
                    }
                }
                WindowEvent::Resized(_) if label == "main" => {
                    let is_min = window.is_minimized().unwrap_or(false);
                    let was_min = state.main_minimized.swap(is_min, Ordering::AcqRel);
                    if is_min && !was_min {
                        if let Ok(mut gate) = state.main_event_gate.lock() {
                            gate.set_suspended(true);
                        }
                        state.main_suspended.store(true, Ordering::Release);
                        if let Some(main_win) = app.get_webview_window("main") {
                            dwm::suspend_webview(&main_win);
                        }
                    } else if !is_min && was_min {
                        if let Ok(mut gate) = state.main_event_gate.lock() {
                            gate.set_suspended(false);
                        }
                        state.main_suspended.store(false, Ordering::Release);
                        if let Some(main_win) = app.get_webview_window("main") {
                            dwm::resume_webview(&main_win);
                        }
                        flush_pending_main_events(app, &state);
                        if state.main_dirty.swap(false, Ordering::AcqRel) {
                            let _ = app.emit_to("main", "zing://resync", ());
                        }
                    }
                    recompute_telemetry_mode(app, &state);
                }
                WindowEvent::Focused(_) if label == "main" => {
                    recompute_telemetry_mode(app, &state);
                }
                WindowEvent::Destroyed => {
                    if label == "main" {
                        state.main_destroying.store(false, Ordering::Release);
                        if state.main_reopen_requested.swap(false, Ordering::AcqRel) {
                            let handle = app.clone();
                            let _ = app.run_on_main_thread(move || {
                                if let Some(st) = handle.try_state::<Arc<AppState>>() {
                                    let _ = show_or_create_main_window_on_main_thread(&handle, &st);
                                }
                            });
                        }
                    } else if label == "basket" {
                        state.basket_destroying.store(false, Ordering::Release);
                        if state.basket_reopen_requested.swap(false, Ordering::AcqRel) {
                            let handle = app.clone();
                            let _ = app.run_on_main_thread(move || {
                                if let Some(st) = handle.try_state::<Arc<AppState>>() {
                                    let _ = show_or_create_basket_on_main_thread(&handle, &st);
                                }
                            });
                        }
                    }
                    recompute_telemetry_mode(app, &state);
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::rpc_call,
            commands::subscribe_events,
            commands::poll_telemetry,
            commands::notify_main_ready,
            commands::apply_appearance,
            commands::get_appearance_state,
            commands::set_basket_visible,
            commands::is_basket_visible,
            commands::open_main_window,
            commands::dispatch_dropped_payload,
            commands::reveal_in_explorer,
            commands::open_downloaded_file,
            commands::set_clipboard_watcher,
            commands::suppress_clipboard_url,
            commands::update_tray_tooltip,
            commands::pick_and_read_batch_file,
            commands::pick_and_write_ef2_file,
            commands::pick_and_read_torrent_file,
            commands::get_torrent_association_status,
            commands::register_torrent_associations,
            commands::unregister_torrent_associations,
            commands::get_autostart_status,
            commands::set_autostart_enabled,
            commands::get_browser_integration_status,
            commands::install_browser_integration,
            commands::uninstall_browser_integration,
            commands::open_external_url,
            commands::check_app_update,
            commands::dismiss_app_update,
            commands::install_app_update,
            commands::quit_app,
        ]);

    match builder.build(tauri::generate_context!()) {
        Ok(app) => {
            app.run(|app_handle, event| {
                if let tauri::RunEvent::ExitRequested { api, code, .. } = event {
                    let is_quitting = app_handle
                        .try_state::<Arc<AppState>>()
                        .is_some_and(|st| st.quitting.load(Ordering::Acquire));
                    if code.is_none() && !is_quitting {
                        api.prevent_exit();
                    }
                }
            });
        }
        Err(e) => {
            append_crash_log(
                "FATAL",
                &format!("fatal error running Zing desktop application: {e}"),
            );
            eprintln!("fatal error running Zing desktop application: {e}");
        }
    }
}

#[cfg(test)]
mod startup_tests {
    use super::*;

    #[test]
    fn parses_open_flags_and_positional_torrent_inputs() {
        let parsed = parse_startup_torrent_inputs([
            "zing-desktop.exe",
            "--background",
            "--open",
            r"C:\Downloads\ubuntu.torrent",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "--open",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "ignore-unrelated-positional",
        ]);
        assert_eq!(
            parsed,
            vec![
                r"C:\Downloads\ubuntu.torrent".to_string(),
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string(),
            ]
        );
    }

    #[test]
    fn main_event_gate_races_100_concurrent_events_against_notify_ready_without_drops() {
        let gate = Arc::new(Mutex::new(MainEventGate::new(false)));
        let delivered = Arc::new(Mutex::new(Vec::<String>::new()));

        std::thread::scope(|scope| {
            for i in 0..100usize {
                let gate_ref = Arc::clone(&gate);
                let deliv_ref = Arc::clone(&delivered);
                scope.spawn(move || {
                    if i % 7 == 0 {
                        std::thread::yield_now();
                    }
                    let ev = PendingMainEvent::UiAction(format!("act-{i}"));
                    let imm = gate_ref.lock().unwrap().decide_or_enqueue(true, ev);
                    if let Some(PendingMainEvent::UiAction(s)) = imm {
                        deliv_ref.lock().unwrap().push(s);
                    }
                });
            }

            std::thread::yield_now();
            let drained = gate.lock().unwrap().set_ready_and_drain(true);
            let mut deliv = delivered.lock().unwrap();
            for ev in drained {
                if let PendingMainEvent::UiAction(s) = ev {
                    deliv.push(s);
                }
            }
        });

        let g = gate.lock().unwrap();
        assert!(g.ready);
        assert!(g.queue.is_empty(), "zero events may remain stranded after notify_main_ready");
        let got = delivered.lock().unwrap();
        assert_eq!(got.len(), 100, "expected all 100 events delivered");
    }

    #[test]
    fn rotates_oversized_crash_log_over_1mib() {
        let tmp = std::env::temp_dir().join(format!("zing_crash_rotate_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let log_path = tmp.join("crash.log");
        let rotated_path = tmp.join("crash.log.1");

        // Under 1 MiB -> must not rotate
        std::fs::write(&log_path, vec![b'a'; 1024]).expect("write small");
        rotate_crash_log_in_dir(&tmp);
        assert!(log_path.is_file());
        assert!(!rotated_path.exists());

        // Over 1 MiB -> rotates to crash.log.1
        std::fs::write(&log_path, vec![b'b'; 1024 * 1024 + 1]).expect("write large");
        rotate_crash_log_in_dir(&tmp);
        assert!(!log_path.exists());
        assert!(rotated_path.is_file());
        assert_eq!(std::fs::metadata(&rotated_path).unwrap().len(), 1024 * 1024 + 1);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn detects_and_parses_headless_daemon_argv() {
        assert!(!should_run_headless_daemon(["zing-desktop.exe", "--background"]));
        assert!(should_run_headless_daemon(["zing-desktop.exe", "--daemon"]));
        assert!(should_run_headless_daemon([
            "zing-desktop.exe",
            "--db",
            r"C:\tmp\state.db"
        ]));
        assert!(should_run_headless_daemon([
            "zing-desktop.exe",
            r"--db=C:\tmp\state.db"
        ]));

        let opts = parse_daemon_cli_options([
            "zing-desktop.exe",
            "--daemon",
            "--db",
            r"C:\tmp\test.db",
            "--pipe",
            r"\\.\pipe\custom",
            "--limit=2M",
            "--proxy",
            "socks5://127.0.0.1:1080",
        ]);
        assert_eq!(opts.db_path, Some(PathBuf::from(r"C:\tmp\test.db")));
        assert_eq!(opts.pipe_name.as_deref(), Some(r"\\.\pipe\custom"));
        assert_eq!(opts.limit.as_deref(), Some("2M"));
        assert_eq!(opts.proxy.as_deref(), Some("socks5://127.0.0.1:1080"));
    }

    #[test]
    fn compute_telemetry_mode_drops_to_idle_0hz_when_all_windows_hidden() {
        assert_eq!(
            compute_telemetry_mode(false, false, false, true),
            TelemetryMode::Idle0Hz
        );
        assert_eq!(
            compute_telemetry_mode(false, false, true, false),
            TelemetryMode::Basket4Hz
        );
        assert_eq!(
            compute_telemetry_mode(true, false, false, false),
            TelemetryMode::Background15Hz
        );
        assert_eq!(
            compute_telemetry_mode(true, true, false, false),
            TelemetryMode::Balanced30Hz
        );
        assert_eq!(
            compute_telemetry_mode(true, true, false, true),
            TelemetryMode::Interactive60Hz
        );
    }

    #[test]
    fn handle_main_window_build_error_preserves_pending_reveal_when_window_exists() {
        let pending = AtomicBool::new(true);
        handle_main_window_build_error(&pending, true);
        assert!(
            pending.load(Ordering::Acquire),
            "concurrent build error when main already exists must not cancel winner's reveal"
        );

        handle_main_window_build_error(&pending, false);
        assert!(
            !pending.load(Ordering::Acquire),
            "build error when no main window exists must clear pending_reveal"
        );
    }

    #[test]
    fn resolve_daemon_pipe_name_is_stable_before_and_after_db_file_creation() {
        let tmp = std::env::temp_dir().join(format!("zing_daemon_pipe_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        let fresh_db = tmp.join("fresh.db");
        let before = resolve_daemon_pipe_name(None, Some(&fresh_db));
        std::fs::write(&fresh_db, b"").expect("create db");
        let after = resolve_daemon_pipe_name(None, Some(&fresh_db));
        assert_eq!(before, after);
        assert!(before.starts_with(r"\\.\pipe\zing.engine.db."));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn capabilities_allow_basket_clipboard_read_and_omit_autostart_plugin() {
        let basket: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/basket.json"))
                .expect("parse basket.json");
        let basket_perms = basket["permissions"]
            .as_array()
            .expect("basket permissions array");
        assert!(
            basket_perms
                .iter()
                .any(|p| p.as_str() == Some("clipboard-manager:allow-read-text")),
            "basket.json must allow clipboard-manager:allow-read-text"
        );

        let default_cap: serde_json::Value =
            serde_json::from_str(include_str!("../capabilities/default.json"))
                .expect("parse default.json");
        let default_perms = default_cap["permissions"]
            .as_array()
            .expect("default permissions array");
        assert!(
            !default_perms
                .iter()
                .any(|p| p.as_str().is_some_and(|s| s.starts_with("autostart:"))),
            "default.json must not expose unused autostart: permissions"
        );
    }

    #[test]
    fn main_event_gate_preserves_strict_fifo_when_new_events_arrive_mid_flush() {
        let mut gate = MainEventGate::new(false);
        assert!(gate
            .decide_or_enqueue(true, PendingMainEvent::UiAction("first".into()))
            .is_none());
        assert!(gate
            .decide_or_enqueue(true, PendingMainEvent::UiAction("second".into()))
            .is_none());

        let batch1 = gate
            .set_ready_and_begin_flush(true)
            .expect("initial flush batch");
        assert!(gate.flushing);

        // New event arriving while batch1 is being emitted must be queued, not emitted ahead of batch1.
        assert!(gate
            .decide_or_enqueue(true, PendingMainEvent::UiAction("third".into()))
            .is_none());

        let batch2 = gate.continue_or_finish_flush(true);
        assert_eq!(batch1.len(), 2);
        assert_eq!(batch2.len(), 1);
        assert!(gate.continue_or_finish_flush(true).is_empty());
        assert!(!gate.flushing);

        let order: Vec<String> = batch1
            .into_iter()
            .chain(batch2)
            .filter_map(|e| match e {
                PendingMainEvent::UiAction(s) => Some(s),
                _ => None,
            })
            .collect();
        assert_eq!(order, vec!["first", "second", "third"]);
    }

    #[test]
    fn daemon_mutex_name_hashes_long_db_paths_within_max_path_and_absolutizes_torrents() {
        let long_dir = "a".repeat(280);
        let long_db = std::path::PathBuf::from(format!(r"C:\tmp\{long_dir}\state.db"));
        let mutex = daemon_mutex_name(None, Some(&long_db), r"\\.\pipe\zing.engine.db.1234567890abcdef");
        assert!(mutex.len() < 64, "mutex name must stay short: {mutex}");
        assert!(mutex.starts_with(r"Local\Zing.Instance.Db."));

        let inputs = absolutize_torrent_inputs(vec![
            "relative_sample.torrent".to_string(),
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string(),
        ]);
        assert!(std::path::Path::new(&inputs[0]).is_absolute());
        assert_eq!(
            inputs[1],
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
        );
    }
}
