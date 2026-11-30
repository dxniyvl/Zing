use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::Value;
use tauri::ipc::Channel;
use tauri::{AppHandle, Emitter, Manager, State};
use zing_core::ipc_server::dispatch_rpc;
use zing_core::nmh_installer::{
    NmhInstallOptions, discover_nmh_binary_path, inspect_browser_integration,
    install_native_messaging_hosts, uninstall_native_messaging_hosts,
};
use zing_ipc::{
    BrowserIntegrationStatus, BrowserTarget, ProgressTick, RpcError, ServerEvent, TelemetryMode,
};

use crate::dwm::{self, AppearanceState};
use crate::{AppState, clipboard, shell, tray};

/// Direct in-process JSON-RPC dispatch into `zing-core`, avoiding Named Pipe loopback overhead.
#[tauri::command]
pub async fn rpc_call(
    state: State<'_, Arc<AppState>>,
    method: String,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    let payload = params.unwrap_or_else(|| Value::Object(Default::default()));
    let res = dispatch_rpc(
        &state.engine,
        &method,
        payload,
        state.started_at,
        &state.shutdown,
    )
    .await?;

    // Sync runtime toggles when settings are updated.
    if method == "settings.update" {
        if let Some(cw) = res.get("clipboard_watcher").and_then(Value::as_bool) {
            state.clipboard_enabled.store(cw, Ordering::Relaxed);
            if let Ok(guard) = state.tray.lock()
                && let Some(handles) = guard.as_ref()
            {
                let _ = handles.clipboard_item.set_checked(cw);
            }
        }
        if let Some(ct) = res.get("close_to_tray").and_then(Value::as_bool) {
            state.close_to_tray.store(ct, Ordering::Relaxed);
        }
    }

    Ok(res)
}

/// Subscribes a webview window to reliable discrete lifecycle events (`ServerEvent`).
/// Re-subscribing from the same window cleanly cancels the previous stream task so StrictMode /
/// HMR remounts never leak duplicate background tasks.
#[tauri::command]
pub async fn subscribe_events(
    window: tauri::WebviewWindow,
    state: State<'_, Arc<AppState>>,
    on_event: Channel<ServerEvent>,
) -> Result<(), String> {
    let mut rx = state.engine.subscribe_events();
    let sub_tok = state.shutdown.child_token();
    if let Ok(mut subs) = state.event_subs.lock()
        && let Some(prev) = subs.insert(window.label().to_string(), sub_tok.clone())
    {
        prev.cancel();
    }

    tauri::async_runtime::spawn(async move {
        loop {
            tokio::select! {
                _ = sub_tok.cancelled() => break,
                res = rx.recv() => {
                    match res {
                        Ok(evt) => {
                            if on_event.send(evt).is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    Ok(())
}

/// Subscribes a webview window to coalesced `ProgressTick` telemetry snapshots.
/// Uses `tokio::sync::watch` latest-wins semantics so slow frames never queue or cause lag spikes.
/// Only the `main` window may set global telemetry cadence on subscribe, preventing the hidden
/// `basket` webview from downgrading active main-window telemetry to `basket_4hz`.
#[tauri::command]
pub async fn subscribe_telemetry(
    window: tauri::WebviewWindow,
    state: State<'_, Arc<AppState>>,
    mode: Option<TelemetryMode>,
    on_tick: Channel<ProgressTick>,
) -> Result<(), String> {
    if window.label() == "main"
        && let Some(m) = mode
    {
        state.engine.set_telemetry_mode(m);
    }

    let mut rx = state.engine.subscribe_progress();
    let sub_tok = state.shutdown.child_token();
    if let Ok(mut subs) = state.telemetry_subs.lock()
        && let Some(prev) = subs.insert(window.label().to_string(), sub_tok.clone())
    {
        prev.cancel();
    }

    // Send latest tick immediately if available.
    if let Some(initial) = rx.borrow().clone() {
        let _ = on_tick.send(initial);
    }

    tauri::async_runtime::spawn(async move {
        loop {
            tokio::select! {
                _ = sub_tok.cancelled() => break,
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let latest = rx.borrow_and_update().clone();
                    if let Some(tick) = latest
                        && on_tick.send(tick).is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    Ok(())
}

/// Applies theme (`dark` | `light` | `system`) and native DWM backdrop (`auto` | `mica` | `acrylic` | `solid`)
/// atomically across both the `main` window and the floating `basket` window.
#[tauri::command]
pub fn apply_appearance(
    app: AppHandle,
    theme: String,
    backdrop_mode: String,
) -> Result<AppearanceState, String> {
    let mut resolved = AppearanceState {
        effective_theme: dwm::resolve_effective_theme(&theme, dwm::is_system_dark_mode())
            .to_string(),
        effective_backdrop: dwm::resolve_effective_backdrop(
            &backdrop_mode,
            dwm::detect_windows_build(),
            dwm::is_transparency_enabled(),
            false,
        )
        .to_string(),
        windows_build: dwm::detect_windows_build(),
    };

    if let Some(main_win) = app.get_webview_window("main") {
        resolved = dwm::apply_window_material(&main_win, &theme, &backdrop_mode, false);
    }
    if let Some(basket_win) = app.get_webview_window("basket") {
        let _ = dwm::apply_window_material(&basket_win, &theme, &backdrop_mode, true);
    }

    let _ = app.emit("zing://appearance-changed", &resolved);
    Ok(resolved)
}

/// Shows or hides the always-on-top Floating Drop Basket window, clamping to visible monitor bounds.
#[tauri::command]
pub fn set_basket_visible(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    visible: bool,
) -> Result<bool, String> {
    if let Some(basket) = app.get_webview_window("basket") {
        if visible {
            dwm::configure_drop_basket_window(&basket);
            dwm::ensure_basket_in_bounds(&basket);
            basket.show().map_err(|e| e.to_string())?;
        } else {
            basket.hide().map_err(|e| e.to_string())?;
        }
        if let Ok(guard) = state.tray.lock()
            && let Some(handles) = guard.as_ref()
        {
            let _ = handles.basket_item.set_checked(visible);
        }
        let _ = app.emit("zing://basket-visibility", visible);
        Ok(visible)
    } else {
        Err("basket window not initialized".to_string())
    }
}

/// Returns whether the Floating Drop Basket window is currently visible.
#[tauri::command]
pub fn is_basket_visible(app: AppHandle) -> bool {
    app.get_webview_window("basket")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false)
}

/// Restores and focuses the main window (invoked from Drop Basket or tray).
#[tauri::command]
pub fn open_main_window(app: AppHandle, action: Option<String>) -> Result<(), String> {
    tray::restore_main_window(&app);
    if let Some(act) = action {
        let _ = app.emit("zing://ui-action", act);
    }
    Ok(())
}

/// Extracts URLs from text/files dropped onto the Drop Basket or Main Window and forwards
/// them to the Main Window's Add Download / Batch flow.
#[tauri::command]
pub fn dispatch_dropped_payload(
    app: AppHandle,
    raw_text: Option<String>,
    file_paths: Option<Vec<String>>,
) -> Result<Vec<String>, String> {
    let mut urls = Vec::new();
    if let Some(text) = raw_text {
        urls.extend(clipboard::extract_download_urls(&text));
    }
    if let Some(paths) = file_paths {
        for p in paths {
            let path = PathBuf::from(&p);
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if matches!(ext.as_str(), "txt" | "ef2" | "url")
                && let Ok(content) = std::fs::read_to_string(&path)
            {
                if ext == "ef2" {
                    if let Ok(entries) = zing_core::batch::import_ef2(&content) {
                        urls.extend(entries.into_iter().map(|e| e.url));
                    }
                } else {
                    urls.extend(clipboard::extract_download_urls(&content));
                }
            }
        }
    }

    if !urls.is_empty() {
        tray::restore_main_window(&app);
        let _ = app.emit("zing://dropped-urls", &urls);
    }
    Ok(urls)
}

/// Reveals a downloaded file in Windows Explorer with exact item selection.
#[tauri::command]
pub fn reveal_in_explorer(path: String) -> Result<(), String> {
    shell::reveal_in_explorer(std::path::Path::new(&path))
}

/// Opens a downloaded file with its associated default application.
#[tauri::command]
pub fn open_downloaded_file(path: String) -> Result<(), String> {
    shell::open_downloaded_file(std::path::Path::new(&path))
}

/// Toggles the deduplicated background clipboard URL watcher.
#[tauri::command]
pub fn set_clipboard_watcher(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> bool {
    state.clipboard_enabled.store(enabled, Ordering::Relaxed);
    if let Ok(guard) = state.tray.lock()
        && let Some(handles) = guard.as_ref()
    {
        let _ = handles.clipboard_item.set_checked(enabled);
    }
    let _ = app.emit("zing://clipboard-watcher-changed", enabled);
    enabled
}

#[tauri::command]
pub fn get_clipboard_watcher(state: State<'_, Arc<AppState>>) -> bool {
    state.clipboard_enabled.load(Ordering::Relaxed)
}

/// Updates the Windows tray icon tooltip with live transfer summary.
#[tauri::command]
pub fn update_tray_tooltip(app: AppHandle, tooltip: String) {
    if let Some(t) = app.tray_by_id(tray::TRAY_ID) {
        let _ = t.set_tooltip(Some(tooltip));
    }
}

/// Reads a UTF-8 text file (`.txt` / `.ef2`) chosen by the user for batch import.
#[tauri::command]
pub fn read_text_file(path: String) -> Result<String, String> {
    std::fs::read_to_string(&path).map_err(|e| format!("failed to read '{path}': {e}"))
}

/// Writes a UTF-8 text file (`.txt` / `.ef2`) chosen by the user for batch export.
#[tauri::command]
pub fn write_text_file(path: String, content: String) -> Result<(), String> {
    std::fs::write(&path, content).map_err(|e| format!("failed to write '{path}': {e}"))
}

/// Inspects Windows Registry & manifest status for Chrome, Edge, Brave, and Firefox.
#[tauri::command]
pub fn get_browser_integration_status() -> BrowserIntegrationStatus {
    let manifest_dir = shell::resolve_data_dir().join("native-messaging");
    let host_bin = discover_nmh_binary_path();
    inspect_browser_integration(&manifest_dir, &host_bin, true)
}

/// Installs Native Messaging Host manifests and `HKCU` Registry keys for Chromium & Firefox.
#[tauri::command]
pub fn install_browser_integration(
    chromium_extension_ids: Option<Vec<String>>,
    browsers: Option<Vec<BrowserTarget>>,
) -> Result<BrowserIntegrationStatus, String> {
    let manifest_dir = shell::resolve_data_dir().join("native-messaging");
    let host_bin = discover_nmh_binary_path();
    let mut opts = NmhInstallOptions::default_for_host(host_bin, manifest_dir);
    if let Some(ids) = chromium_extension_ids {
        opts.chromium_extension_ids = ids;
    }
    if let Some(list) = browsers
        && !list.is_empty()
    {
        opts.browsers = list;
    }
    install_native_messaging_hosts(&opts).map_err(|e| e.to_string())
}

/// Removes Native Messaging Host `HKCU` Registry keys and manifest files.
#[tauri::command]
pub fn uninstall_browser_integration() -> Result<BrowserIntegrationStatus, String> {
    let manifest_dir = shell::resolve_data_dir().join("native-messaging");
    let host_bin = discover_nmh_binary_path();
    let opts = NmhInstallOptions::default_for_host(host_bin, manifest_dir);
    uninstall_native_messaging_hosts(&opts).map_err(|e| e.to_string())
}

/// Opens an `http://` or `https://` URL in the user's default browser (e.g. `source_page_url`
/// when refreshing an expired download link) via `tauri-plugin-opener` without invoking a shell.
#[tauri::command]
pub fn open_external_url(app: AppHandle, url: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;

    let parsed = url::Url::parse(url.trim()).map_err(|e| format!("invalid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("refusing to open non-HTTP URL scheme '{}'", parsed.scheme()));
    }
    app.opener()
        .open_url(parsed.as_str(), None::<&str>)
        .map_err(|e| format!("failed to launch browser: {e}"))
}

/// Cleanly initiates application exit (flushes SQLite WAL and pauses active transfers).
#[tauri::command]
pub async fn quit_app(app: AppHandle, _state: State<'_, Arc<AppState>>) -> Result<(), String> {
    crate::initiate_graceful_exit(app);
    Ok(())
}
