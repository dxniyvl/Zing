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
    app: AppHandle,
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
            state.clipboard_wake.notify_one();
            if let Ok(guard) = state.tray.lock()
                && let Some(handles) = guard.as_ref()
            {
                let _ = handles.clipboard_item.set_checked(cw);
            }
        }
        if let Some(ct) = res.get("close_to_tray").and_then(Value::as_bool) {
            state.close_to_tray.store(ct, Ordering::Relaxed);
        }
    } else if method == "telemetry.set_mode" {
        crate::recompute_telemetry_mode(&app, &state);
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

fn slim_tick_for_basket(mut tick: ProgressTick) -> ProgressTick {
    if tick.overall_ratio.is_none() && !tick.items.is_empty() {
        let mut dl_sum = 0u64;
        let mut tot_sum = 0u64;
        for item in &tick.items {
            if let Some(tot) = item.total_bytes
                && tot > 0
            {
                dl_sum = dl_sum.saturating_add(item.dl_bytes.min(tot));
                tot_sum = tot_sum.saturating_add(tot);
            }
        }
        if tot_sum > 0 {
            tick.overall_ratio = Some((dl_sum as f32 / tot_sum as f32).clamp(0.0, 1.0));
        }
    }
    tick.items.clear();
    tick.inspected_segments = None;
    tick
}

/// Subscribes a webview window to coalesced `ProgressTick` telemetry snapshots.
/// Uses `tokio::sync::watch` latest-wins semantics so slow frames never queue or cause lag spikes.
/// The `basket` window receives a slimmed 4 Hz projection (`items` and 32-segment arrays stripped).
#[tauri::command]
pub async fn subscribe_telemetry(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<'_, Arc<AppState>>,
    mode: Option<TelemetryMode>,
    on_tick: Channel<ProgressTick>,
) -> Result<(), String> {
    let label = window.label().to_string();
    let is_basket = label == "basket";
    if !is_basket && mode.is_some() {
        crate::recompute_telemetry_mode(&app, &state);
    }

    let mut rx = state.engine.subscribe_progress();
    let sub_tok = state.shutdown.child_token();
    if let Ok(mut subs) = state.telemetry_subs.lock()
        && let Some(prev) = subs.insert(label, sub_tok.clone())
    {
        prev.cancel();
    }

    // Send latest tick immediately if available.
    if let Some(initial) = rx.borrow().clone() {
        let payload = if is_basket {
            slim_tick_for_basket(initial)
        } else {
            initial
        };
        let _ = on_tick.send(payload);
    }

    tauri::async_runtime::spawn(async move {
        let mut last_basket_send = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(300))
            .unwrap_or_else(std::time::Instant::now);
        loop {
            tokio::select! {
                _ = sub_tok.cancelled() => break,
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    if is_basket {
                        if !window.is_visible().unwrap_or(false) {
                            let _ = rx.borrow_and_update();
                            continue;
                        }
                        if last_basket_send.elapsed() < std::time::Duration::from_millis(250) {
                            let _ = rx.borrow_and_update();
                            continue;
                        }
                    }
                    let latest = rx.borrow_and_update().clone();
                    if let Some(tick) = latest {
                        let payload = if is_basket {
                            last_basket_send = std::time::Instant::now();
                            slim_tick_for_basket(tick)
                        } else {
                            tick
                        };
                        if on_tick.send(payload).is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });

    Ok(())
}

/// Applies theme (`dark` | `light` | `system`) and native DWM backdrop (`auto` | `mica` | `acrylic` | `solid`)
/// atomically across both the `main` window and the floating `basket` window (if open).
#[tauri::command]
pub fn apply_appearance(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    theme: String,
    backdrop_mode: String,
) -> Result<AppearanceState, String> {
    if let Ok(mut guard) = state.last_appearance.lock() {
        *guard = (theme.clone(), backdrop_mode.clone());
    }
    let env = dwm::OsVisualEnv::query();
    let mut resolved = AppearanceState {
        effective_theme: dwm::resolve_effective_theme(&theme, env.system_dark).to_string(),
        effective_backdrop: dwm::resolve_effective_backdrop_with_power(
            &backdrop_mode,
            env.windows_build,
            env.transparency_enabled,
            env.battery_saver,
            false,
        )
        .to_string(),
        windows_build: env.windows_build,
    };

    if let Some(main_win) = app.get_webview_window("main") {
        resolved =
            dwm::apply_window_material_with_env(&main_win, &theme, &backdrop_mode, false, env);
    }
    if let Some(basket_win) = app.get_webview_window("basket") {
        let _ =
            dwm::apply_window_material_with_env(&basket_win, &theme, &backdrop_mode, true, env);
        let _ = app.emit_to("basket", "zing://appearance-changed", &resolved);
    }

    Ok(resolved)
}

/// Shows (lazily creating) or hides (destroying to reclaim WebView2 RAM) the Floating Drop Basket.
#[tauri::command]
pub fn set_basket_visible(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    visible: bool,
) -> Result<bool, String> {
    if visible {
        crate::show_or_create_basket(&app, &state)?;
    } else {
        crate::destroy_basket(&app, &state);
    }
    Ok(visible)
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
        let _ = app.emit_to("main", "zing://ui-action", act);
    }
    Ok(())
}

/// Extracts URLs from text/files dropped onto the Drop Basket or Main Window and forwards
/// them to the Main Window's Add Download / Batch flow.
#[tauri::command]
pub async fn dispatch_dropped_payload(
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
                && let Ok(content) = tokio::fs::read_to_string(&path).await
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
        let _ = app.emit_to("main", "zing://dropped-urls", &urls);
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
    state.clipboard_wake.notify_one();
    if let Ok(guard) = state.tray.lock()
        && let Some(handles) = guard.as_ref()
    {
        let _ = handles.clipboard_item.set_checked(enabled);
    }
    let _ = app.emit_to("main", "zing://clipboard-watcher-changed", enabled);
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
pub async fn read_text_file(path: String) -> Result<String, String> {
    tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("failed to read '{path}': {e}"))
}

/// Writes a UTF-8 text file (`.txt` / `.ef2`) chosen by the user for batch export.
#[tauri::command]
pub async fn write_text_file(path: String, content: String) -> Result<(), String> {
    tokio::fs::write(&path, content)
        .await
        .map_err(|e| format!("failed to write '{path}': {e}"))
}

/// Inspects Windows Registry & manifest status for Chrome, Edge, Brave, and Firefox.
#[tauri::command]
pub async fn get_browser_integration_status() -> Result<BrowserIntegrationStatus, String> {
    tokio::task::spawn_blocking(|| {
        let manifest_dir = shell::resolve_data_dir().join("native-messaging");
        let host_bin = discover_nmh_binary_path();
        inspect_browser_integration(&manifest_dir, &host_bin, true)
    })
    .await
    .map_err(|e| e.to_string())
}

/// Installs Native Messaging Host manifests and `HKCU` Registry keys for Chromium & Firefox.
#[tauri::command]
pub async fn install_browser_integration(
    chromium_extension_ids: Option<Vec<String>>,
    browsers: Option<Vec<BrowserTarget>>,
) -> Result<BrowserIntegrationStatus, String> {
    tokio::task::spawn_blocking(move || {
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
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Removes Native Messaging Host `HKCU` Registry keys and manifest files.
#[tauri::command]
pub async fn uninstall_browser_integration() -> Result<BrowserIntegrationStatus, String> {
    tokio::task::spawn_blocking(|| {
        let manifest_dir = shell::resolve_data_dir().join("native-messaging");
        let host_bin = discover_nmh_binary_path();
        let opts = NmhInstallOptions::default_for_host(host_bin, manifest_dir);
        uninstall_native_messaging_hosts(&opts).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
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
