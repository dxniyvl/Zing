use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use base64::Engine as _;
use serde_json::Value;
use tauri::ipc::Channel;
use tauri::{AppHandle, Emitter, Manager, State, WebviewWindow};
use tokio::io::AsyncReadExt as _;
use zing_core::ipc_server::dispatch_rpc;
use zing_core::nmh_installer::{
    NmhInstallOptions, discover_nmh_binary_path, inspect_browser_integration,
    install_native_messaging_hosts, uninstall_native_messaging_hosts,
};
use zing_ipc::{
    BrowserIntegrationStatus, BrowserTarget, ProgressTick, RpcError, ServerEvent, SourceKind,
    TorrentAssociationStatus,
};

use crate::dwm::{self, AppearanceState};
use crate::updater::{AppUpdateCheckResult, AppUpdateProgress};
use crate::{AppState, PendingMainEvent, associations, autostart, clipboard, shell, tray, updater};

fn ensure_main_window(window: &WebviewWindow) -> Result<(), String> {
    if window.label() != "main" {
        return Err("unauthorized window caller".to_string());
    }
    Ok(())
}

/// Direct in-process JSON-RPC dispatch into `zing-core`, avoiding Named Pipe loopback overhead.
#[tauri::command]
pub async fn rpc_call(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, Arc<AppState>>,
    method: String,
    params: Option<Value>,
) -> Result<Value, RpcError> {
    if window.label() != "main" && !matches!(method.as_str(), "download.pause_all" | "settings.get")
    {
        return Err(RpcError::new(
            zing_ipc::ErrorCode::InvalidParams,
            format!("RPC method '{method}' is restricted to the main window"),
            false,
        ));
    }
    let payload = params.unwrap_or_else(|| Value::Object(Default::default()));

    // Apply Windows startup registry changes BEFORE persisting `launch_on_startup` so SQLite and
    // HKCU\...\Run never silently diverge if registration fails.
    if method == "settings.update"
        && let Some(desired) = payload.get("launch_on_startup").and_then(Value::as_bool)
    {
        autostart::set_enabled(desired).map_err(|msg| {
            RpcError::new(zing_ipc::ErrorCode::InternalError, msg, false)
        })?;
    }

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
/// Skips `Channel::send` (`ExecuteScript`) while `main` is suspended/minimized, marking
/// `main_dirty` so a single `zing://resync` fires on restore.
#[tauri::command]
pub async fn subscribe_events(
    window: tauri::WebviewWindow,
    state: State<'_, Arc<AppState>>,
    on_event: Channel<ServerEvent>,
) -> Result<(), String> {
    let label = window.label().to_string();
    let is_main = label == "main";
    let main_suspended = state.main_suspended.clone();
    let main_dirty = state.main_dirty.clone();
    let mut rx = state.engine.subscribe_events();
    let sub_tok = state.shutdown.child_token();
    if let Ok(mut subs) = state.event_subs.lock()
        && let Some(prev) = subs.insert(label, sub_tok.clone())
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
                            if is_main && main_suspended.load(Ordering::Acquire) {
                                main_dirty.store(true, Ordering::Release);
                                continue;
                            }
                            if on_event.send(evt).is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            if is_main {
                                if main_suspended.load(Ordering::Acquire) {
                                    main_dirty.store(true, Ordering::Release);
                                } else {
                                    let _ = window.emit("zing://resync", ());
                                }
                            }
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    Ok(())
}

/// Pull-based telemetry snapshot read invoked by visible frontend windows (`main` at 10–16.7 Hz,
/// `basket` at 4 Hz, and 0 Hz when idle or hidden) — zero `Channel::send` / `ExecuteScript` calls.
#[tauri::command]
pub fn poll_telemetry(
    state: State<'_, Arc<AppState>>,
    inspected_id: Option<String>,
    include_items: bool,
) -> ProgressTick {
    let parsed_id = inspected_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| uuid::Uuid::parse_str(s).ok());
    state
        .engine
        .poll_telemetry_snapshot(parsed_id, include_items)
}

/// Applies theme (`dark` | `light` | `system`) and native DWM backdrop (`auto` | `mica` | `acrylic` | `solid`)
/// atomically across both the `main` window and the floating `basket` window (if open).
#[tauri::command]
pub fn apply_appearance(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, Arc<AppState>>,
    theme: String,
    backdrop_mode: String,
) -> Result<AppearanceState, String> {
    ensure_main_window(&window)?;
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
        let basket_resolved =
            dwm::apply_window_material_with_env(&basket_win, &theme, &backdrop_mode, true, env);
        let _ = app.emit_to("basket", "zing://appearance-changed", &basket_resolved);
    }

    Ok(resolved)
}

/// Returns the resolved appearance state (`effective_theme`, `effective_backdrop`, `windows_build`)
/// for either the `main` window or the floating `basket` window without re-applying DWM attributes.
#[tauri::command]
pub fn get_appearance_state(
    state: State<'_, Arc<AppState>>,
    is_basket: Option<bool>,
) -> AppearanceState {
    let (theme, backdrop_mode) = state
        .last_appearance
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| ("system".to_string(), "auto".to_string()));
    let env = dwm::OsVisualEnv::query();
    AppearanceState {
        effective_theme: dwm::resolve_effective_theme(&theme, env.system_dark).to_string(),
        effective_backdrop: dwm::resolve_effective_backdrop_with_power(
            &backdrop_mode,
            env.windows_build,
            env.transparency_enabled,
            env.battery_saver,
            is_basket.unwrap_or(false),
        )
        .to_string(),
        windows_build: env.windows_build,
    }
}

/// Shows (lazily creating) or hides (destroying to reclaim WebView2 RAM) the Floating Drop Basket.
#[tauri::command]
pub async fn set_basket_visible(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    visible: bool,
) -> Result<bool, String> {
    if std::thread::current().id() == state.main_thread_id {
        if visible {
            crate::show_or_create_basket(&app, &state)?;
        } else {
            crate::destroy_basket(&app, &state);
        }
    } else {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let handle = app.clone();
        app.run_on_main_thread(move || {
            let res = if let Some(st) = handle.try_state::<Arc<AppState>>() {
                if visible {
                    crate::show_or_create_basket(&handle, &st)
                } else {
                    crate::destroy_basket(&handle, &st);
                    Ok(())
                }
            } else {
                Err("AppState unavailable".to_string())
            };
            let _ = tx.send(res);
        })
        .map_err(|e| e.to_string())?;
        rx.await.map_err(|_| "main thread cancelled".to_string())??;
    }
    let engine = state.engine.clone();
    tauri::async_runtime::spawn(async move {
        let _ = engine
            .update_settings_async(serde_json::json!({ "show_drop_basket": visible }))
            .await;
    });
    Ok(visible)
}

/// Returns whether the Floating Drop Basket window is currently visible.
#[tauri::command]
pub fn is_basket_visible(app: AppHandle) -> bool {
    app.get_webview_window("basket")
        .and_then(|w| w.is_visible().ok())
        .unwrap_or(false)
}

/// Signals that the `main` React frontend has registered all Tauri event listeners and is
/// ready to receive any buffered `dropped-urls` / `clipboard-urls` / `ui-action` events.
#[tauri::command]
pub fn notify_main_ready(app: AppHandle, state: State<'_, Arc<AppState>>) {
    crate::mark_main_ready_and_flush(&app, &state);
}

/// Restores (or creates) and focuses the main window (invoked from Drop Basket or tray).
#[tauri::command]
pub fn open_main_window(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    action: Option<String>,
) -> Result<(), String> {
    if let Some(act) = action {
        crate::emit_or_queue_main_event(&app, &state, PendingMainEvent::UiAction(act));
    }
    tray::restore_main_window(&app);
    Ok(())
}

pub(crate) const MAX_TORRENT_FILE_READ_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PickedTorrentFile {
    pub filename: String,
    pub base64: String,
}

/// Safely validates and reads a `.torrent` file (up to 32 MiB, non-UNC) in Rust so WebView JS
/// never inspects raw local filesystem paths.
pub(crate) async fn read_torrent_file_limited(path: &Path) -> Result<PickedTorrentFile, String> {
    shell::reject_unc_path(path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if ext != "torrent" {
        return Err("only .torrent files are supported".to_string());
    }
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| format!("failed to stat torrent file: {e}"))?;
    if !meta.is_file() {
        return Err("selected torrent path is not a regular file".to_string());
    }
    if meta.len() == 0 {
        return Err("selected torrent file is empty".to_string());
    }
    if meta.len() > MAX_TORRENT_FILE_READ_BYTES {
        return Err(format!(
            "selected torrent file exceeds {} MiB limit",
            MAX_TORRENT_FILE_READ_BYTES / (1024 * 1024)
        ));
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("failed to open torrent file: {e}"))?;
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_TORRENT_FILE_READ_BYTES as usize));
    let mut limited = file.take(MAX_TORRENT_FILE_READ_BYTES + 1);
    limited
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| format!("failed to read torrent file: {e}"))?;
    if bytes.is_empty() {
        return Err("selected torrent file is empty".to_string());
    }
    if bytes.len() as u64 > MAX_TORRENT_FILE_READ_BYTES {
        return Err(format!(
            "selected torrent file exceeds {} MiB limit",
            MAX_TORRENT_FILE_READ_BYTES / (1024 * 1024)
        ));
    }
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("download.torrent")
        .to_string();
    Ok(PickedTorrentFile {
        filename,
        base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
    })
}

async fn read_dropped_text_file_limited(path: &Path, max_bytes: u64) -> Result<String, String> {
    shell::reject_unc_path(path)?;
    let meta = tokio::fs::metadata(path)
        .await
        .map_err(|e| format!("failed to stat dropped file: {e}"))?;
    if !meta.is_file() {
        return Err("dropped path is not a regular file".to_string());
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "dropped text file exceeds maximum allowed {max_bytes} bytes"
        ));
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("failed to open dropped file: {e}"))?;
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(max_bytes as usize));
    let mut limited = file.take(max_bytes + 1);
    limited
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| format!("failed to read dropped file: {e}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!(
            "dropped text file exceeds maximum allowed {max_bytes} bytes"
        ));
    }
    String::from_utf8(bytes).map_err(|e| format!("dropped file is not valid UTF-8: {e}"))
}

/// Extracts URLs, `magnet:` URIs, and `.torrent` files dropped onto the Drop Basket or Main Window
/// and forwards them to the Main Window's Add Download / Batch / Torrent Preview flows.
#[tauri::command]
pub async fn dispatch_dropped_payload(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, Arc<AppState>>,
    raw_text: Option<String>,
    file_paths: Option<Vec<String>>,
) -> Result<Vec<String>, String> {
    let mut regular_urls = Vec::new();
    let mut magnet_uris = Vec::new();
    let mut torrent_files = Vec::new();
    let mut push_extracted = |extracted: Vec<String>| {
        for u in extracted {
            if zing_core::torrent::is_magnet_uri(&u) {
                magnet_uris.push(u);
            } else {
                regular_urls.push(u);
            }
        }
    };

    if let Some(text) = raw_text {
        push_extracted(clipboard::extract_download_urls(&text));
    }

    if let Some(paths) = file_paths {
        for p in paths {
            let path = PathBuf::from(&p);
            shell::reject_unc_path(&path)?;
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            if ext == "torrent" {
                if let Ok(picked) = read_torrent_file_limited(&path).await {
                    torrent_files.push(picked);
                }
            } else if matches!(ext.as_str(), "txt" | "ef2" | "url") {
                const MAX_EF2_BYTES: u64 = 2 * 1024 * 1024;
                const MAX_TEXT_BYTES: u64 = 512 * 1024;
                let max_bytes = if ext == "ef2" {
                    MAX_EF2_BYTES
                } else {
                    MAX_TEXT_BYTES
                };
                if let Ok(content) = read_dropped_text_file_limited(&path, max_bytes).await {
                    if ext == "ef2" {
                        if let Ok(entries) = zing_core::batch::import_ef2(&content) {
                            push_extracted(entries.iter().map(|e| e.url.clone()).collect());
                        }
                    } else {
                        push_extracted(clipboard::extract_download_urls(&content));
                    }
                }
            }
        }
    }

    let mut returned = Vec::with_capacity(regular_urls.len() + magnet_uris.len() + torrent_files.len());
    returned.extend(regular_urls.iter().cloned());
    returned.extend(magnet_uris.iter().cloned());
    for tf in &torrent_files {
        returned.push(format!("torrent://local/{}", tf.filename));
    }

    if !regular_urls.is_empty() {
        crate::emit_or_queue_main_event(&app, &state, PendingMainEvent::DroppedUrls(regular_urls));
    }
    if !magnet_uris.is_empty() {
        crate::emit_or_queue_main_event(
            &app,
            &state,
            PendingMainEvent::OpenTorrentInputs(crate::OpenTorrentInputsPayload {
                inputs: magnet_uris,
                ephemeral_session: false,
            }),
        );
    }
    if !torrent_files.is_empty() {
        crate::emit_or_queue_main_event(
            &app,
            &state,
            PendingMainEvent::OpenTorrentFiles(crate::OpenTorrentFilesPayload {
                files: torrent_files,
                ephemeral_session: false,
            }),
        );
    }
    if !returned.is_empty() {
        tray::restore_main_window(&app);
    }
    if window.label() != "main" {
        return Ok(Vec::new());
    }
    Ok(returned)
}

fn resolve_confined_subpath(root: &Path, rel: &str) -> Option<PathBuf> {
    let rel_path = Path::new(rel);
    if rel.trim().is_empty()
        || !rel_path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    let candidate = root.join(rel_path);
    let canon_root = root.canonicalize().ok()?;
    let canon_cand = candidate.canonicalize().ok()?;
    if canon_cand.starts_with(&canon_root) {
        Some(candidate)
    } else {
        None
    }
}

async fn resolve_torrent_shell_target(
    engine: &zing_core::DownloadEngine,
    summary: &zing_ipc::DownloadSummary,
    for_open: bool,
) -> PathBuf {
    let default_target = PathBuf::from(&summary.save_dir).join(&summary.filename);
    if summary.source_kind != SourceKind::Torrent {
        return default_target;
    }

    if for_open
        && default_target.is_dir()
        && let Ok(detail) = engine.inspect_download_async(summary.id).await
        && let Some(t) = detail.torrent
    {
        let selected: Vec<_> = t.files.iter().filter(|f| f.selected).collect();
        if selected.len() == 1
            && let Some(candidate) = resolve_confined_subpath(&default_target, &selected[0].path)
            && candidate.is_file()
        {
            return candidate;
        }
    }

    if default_target.exists() {
        return default_target;
    }

    PathBuf::from(&summary.save_dir)
}

/// Reveals a known download or Grabber project folder in Windows Explorer.
/// Resolves the canonical target strictly from `StateDb` so JS never controls raw shell paths.
#[tauri::command]
pub async fn reveal_in_explorer(
    window: WebviewWindow,
    state: State<'_, Arc<AppState>>,
    download_id: Option<String>,
    grabber_project_id: Option<String>,
) -> Result<(), String> {
    ensure_main_window(&window)?;
    let target: PathBuf = if let Some(raw_id) = download_id {
        let id = uuid::Uuid::parse_str(raw_id.trim())
            .map_err(|e| format!("invalid download_id: {e}"))?;
        let summary = state
            .engine
            .get_download_async(id)
            .await
            .map_err(|e| e.to_string())?;
        resolve_torrent_shell_target(&state.engine, &summary, false).await
    } else if let Some(raw_proj_id) = grabber_project_id {
        let proj_id = raw_proj_id.trim();
        let projects = state
            .engine
            .list_grabber_projects_async()
            .await
            .map_err(|e| e.to_string())?;
        let proj = projects
            .into_iter()
            .find(|p| p.id == proj_id)
            .ok_or_else(|| format!("grabber project not found: {proj_id}"))?;
        PathBuf::from(&proj.save_dir)
    } else {
        return Err("missing download_id or grabber_project_id".to_string());
    };

    tokio::task::spawn_blocking(move || shell::reveal_in_explorer(&target))
        .await
        .map_err(|e| format!("reveal_in_explorer join error: {e}"))?
}

/// Opens a completed download with its associated default application (or opens Explorer for
/// multi-file torrent directories). Resolves target strictly from `StateDb`.
#[tauri::command]
pub async fn open_downloaded_file(
    window: WebviewWindow,
    state: State<'_, Arc<AppState>>,
    download_id: String,
) -> Result<(), String> {
    ensure_main_window(&window)?;
    let id = uuid::Uuid::parse_str(download_id.trim())
        .map_err(|e| format!("invalid download_id: {e}"))?;
    let summary = state
        .engine
        .get_download_async(id)
        .await
        .map_err(|e| e.to_string())?;
    if summary.state != zing_ipc::DownloadState::Completed {
        return Err("only completed downloads can be opened".to_string());
    }
    let target = resolve_torrent_shell_target(&state.engine, &summary, true).await;
    let is_multi_file_dir = summary.source_kind == SourceKind::Torrent && target.is_dir();
    tokio::task::spawn_blocking(move || {
        if is_multi_file_dir {
            shell::reveal_in_explorer(&target)
        } else {
            shell::open_downloaded_file(&target)
        }
    })
    .await
    .map_err(|e| format!("open_downloaded_file join error: {e}"))?
}

/// Toggles the deduplicated background clipboard URL watcher.
#[tauri::command]
pub fn set_clipboard_watcher(
    app: AppHandle,
    window: WebviewWindow,
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<bool, String> {
    ensure_main_window(&window)?;
    state.clipboard_enabled.store(enabled, Ordering::Relaxed);
    state.clipboard_wake.notify_one();
    if let Ok(guard) = state.tray.lock()
        && let Some(handles) = guard.as_ref()
    {
        let _ = handles.clipboard_item.set_checked(enabled);
    }
    let _ = app.emit_to("main", "zing://clipboard-watcher-changed", enabled);
    Ok(enabled)
}

/// Records a URL just copied by Zing's own "Copy URL" action so the clipboard watcher ignores it.
#[tauri::command]
pub fn suppress_clipboard_url(
    window: WebviewWindow,
    state: State<'_, Arc<AppState>>,
    url: String,
) -> Result<(), String> {
    ensure_main_window(&window)?;
    if let Ok(mut guard) = state.clipboard_self_copied.lock() {
        *guard = Some((url.trim().to_string(), std::time::Instant::now()));
    }
    Ok(())
}

/// Updates the Windows tray icon tooltip with live transfer summary.
#[tauri::command]
pub fn update_tray_tooltip(app: AppHandle, tooltip: String) {
    if let Some(t) = app.tray_by_id(tray::TRAY_ID) {
        let _ = t.set_tooltip(Some(tooltip));
    }
}

const MAX_BATCH_FILE_READ_BYTES: u64 = 10 * 1024 * 1024;

#[derive(Debug, serde::Serialize)]
pub struct PickedBatchFile {
    pub filename: String,
    pub content: String,
}

/// Opens a native file dialog for `.ef2`/`.txt` batch import and reads up to 10 MiB in Rust so
/// webview JavaScript never controls raw filesystem paths.
#[tauri::command]
pub async fn pick_and_read_batch_file(
    window: WebviewWindow,
    app: AppHandle,
) -> Result<Option<PickedBatchFile>, String> {
    ensure_main_window(&window)?;
    use tauri_plugin_dialog::DialogExt;

    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .add_filter("Batch Lists", &["ef2", "txt"])
        .pick_file(move |picked| {
            let _ = tx.send(picked);
        });

    let Some(file_path) = rx.await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let path = file_path
        .into_path()
        .map_err(|e| format!("invalid selected file path: {e}"))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if ext != "ef2" && ext != "txt" {
        return Err("only .ef2 and .txt batch files are supported".to_string());
    }
    let meta = tokio::fs::metadata(&path)
        .await
        .map_err(|e| format!("failed to stat selected file: {e}"))?;
    if meta.len() > MAX_BATCH_FILE_READ_BYTES {
        return Err(format!(
            "selected file exceeds {} MiB limit",
            MAX_BATCH_FILE_READ_BYTES / (1024 * 1024)
        ));
    }
    let content = tokio::fs::read_to_string(&path)
        .await
        .map_err(|e| format!("failed to read selected file: {e}"))?;
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("batch.txt")
        .to_string();
    Ok(Some(PickedBatchFile { filename, content }))
}

/// Opens a native save dialog for `.ef2` batch export and writes the UTF-8 content in Rust so
/// webview JavaScript never controls raw filesystem write paths.
#[tauri::command]
pub async fn pick_and_write_ef2_file(
    window: WebviewWindow,
    app: AppHandle,
    content: String,
) -> Result<bool, String> {
    ensure_main_window(&window)?;
    use tauri_plugin_dialog::DialogExt;

    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_file_name("zing-export.ef2")
        .add_filter("IDM Export (.ef2)", &["ef2"])
        .save_file(move |picked| {
            let _ = tx.send(picked);
        });

    let Some(file_path) = rx.await.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    let path = file_path
        .into_path()
        .map_err(|e| format!("invalid export path: {e}"))?;
    tokio::fs::write(&path, content)
        .await
        .map_err(|e| format!("failed to write export file: {e}"))?;
    Ok(true)
}

/// Inspects Windows `HKCU\...\Run\Zing` and Task Manager `StartupApproved\Run` status.
#[tauri::command]
pub async fn get_autostart_status() -> Result<autostart::AutostartStatus, String> {
    tokio::task::spawn_blocking(autostart::get_status)
        .await
        .map_err(|e| e.to_string())
}

/// Explicitly enables or disables Zing's quoted `HKCU\...\Run\Zing` startup entry.
#[tauri::command]
pub async fn set_autostart_enabled(
    window: WebviewWindow,
    enabled: bool,
) -> Result<autostart::AutostartStatus, String> {
    ensure_main_window(&window)?;
    tokio::task::spawn_blocking(move || autostart::set_enabled(enabled))
        .await
        .map_err(|e| e.to_string())?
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
    window: WebviewWindow,
    chromium_extension_ids: Option<Vec<String>>,
    browsers: Option<Vec<BrowserTarget>>,
) -> Result<BrowserIntegrationStatus, String> {
    ensure_main_window(&window)?;
    if shell::is_portable_mode() {
        return Err(
            "Browser integration installation is disabled in Portable Mode to avoid modifying host Windows Registry keys."
                .to_string(),
        );
    }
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
pub async fn uninstall_browser_integration(
    window: WebviewWindow,
) -> Result<BrowserIntegrationStatus, String> {
    ensure_main_window(&window)?;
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
pub fn open_external_url(
    window: WebviewWindow,
    app: AppHandle,
    url: String,
) -> Result<(), String> {
    ensure_main_window(&window)?;
    use tauri_plugin_opener::OpenerExt;

    let parsed = url::Url::parse(url.trim()).map_err(|e| format!("invalid URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!("refusing to open non-HTTP URL scheme '{}'", parsed.scheme()));
    }
    app.opener()
        .open_url(parsed.as_str(), None::<&str>)
        .map_err(|e| format!("failed to launch browser: {e}"))
}

fn is_update_dismissed(state: &AppState, version: &str) -> bool {
    state
        .dismissed_update_version
        .lock()
        .ok()
        .is_some_and(|guard| guard.as_deref() == Some(version))
}

const UPDATE_CHECK_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

/// Checks GitHub Releases once per launch (or forces a fresh check when invoked from Settings)
/// and caches the result for 6 hours across close-to-tray main window reopen cycles.
#[tauri::command]
pub async fn check_app_update(
    window: WebviewWindow,
    state: State<'_, Arc<AppState>>,
    force: bool,
) -> Result<AppUpdateCheckResult, String> {
    ensure_main_window(&window)?;
    let current_version = env!("CARGO_PKG_VERSION").to_string();
    if shell::is_msix_packaged() {
        return Ok(AppUpdateCheckResult {
            current_version,
            update: None,
            dismissed: false,
            managed_by_store: true,
        });
    }
    let mut cache = state.update_check_cache.lock().await;

    if !force
        && let Some((checked_at, cached)) = cache.as_ref()
        && checked_at.elapsed() < UPDATE_CHECK_CACHE_TTL
    {
        let dismissed = cached
            .as_ref()
            .is_some_and(|info| is_update_dismissed(&state, &info.latest_version));
        return Ok(AppUpdateCheckResult {
            current_version,
            update: cached.clone(),
            dismissed,
            managed_by_store: false,
        });
    }

    let proxy = state
        .engine
        .get_settings_async()
        .await
        .ok()
        .and_then(|s| s.default_proxy);

    match updater::check_latest_release(proxy.as_ref()).await {
        Ok(maybe_info) => {
            *cache = Some((std::time::Instant::now(), maybe_info.clone()));
            if force && maybe_info.is_some()
                && let Ok(mut dismissed_guard) = state.dismissed_update_version.lock()
            {
                *dismissed_guard = None;
            }
            let dismissed = maybe_info
                .as_ref()
                .is_some_and(|info| is_update_dismissed(&state, &info.latest_version));
            Ok(AppUpdateCheckResult {
                current_version,
                update: maybe_info,
                dismissed,
                managed_by_store: false,
            })
        }
        Err(e) => {
            if force {
                Err(e)
            } else {
                tracing::debug!("launch update check skipped/failed: {e}");
                // Do not cache transient launch/boot network errors so tray reopen retries once online.
                Ok(AppUpdateCheckResult {
                    current_version,
                    update: None,
                    dismissed: false,
                    managed_by_store: false,
                })
            }
        }
    }
}

/// Remembers for this session that the user dismissed the prompt for `version`.
#[tauri::command]
pub fn dismiss_app_update(
    window: WebviewWindow,
    state: State<'_, Arc<AppState>>,
    version: String,
) -> Result<(), String> {
    ensure_main_window(&window)?;
    if let Ok(mut guard) = state.dismissed_update_version.lock() {
        *guard = Some(version);
    }
    Ok(())
}

struct UpdateInstallGuard {
    flag: Arc<std::sync::atomic::AtomicBool>,
    armed: bool,
}

impl UpdateInstallGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for UpdateInstallGuard {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(false, Ordering::Release);
        }
    }
}

/// Downloads and SHA-256 verifies the cached release package (NSIS `.exe`, MSI `.msi`, or
/// Portable `.zip`), opens/launches it directly, and for NSIS/MSI installers triggers a graceful
/// exit so files can be replaced cleanly.
#[tauri::command]
pub async fn install_app_update(
    window: WebviewWindow,
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    on_progress: Channel<AppUpdateProgress>,
) -> Result<(), String> {
    ensure_main_window(&window)?;
    if shell::is_msix_packaged() {
        return Err(
            "Updates for the Microsoft Store edition are delivered through Microsoft Store."
                .to_string(),
        );
    }
    let cached_info = {
        let cache = state.update_check_cache.lock().await;
        cache.as_ref().and_then(|(_, opt)| opt.clone())
    }
    .ok_or_else(|| "no update available".to_string())?;

    if state.update_installing.swap(true, Ordering::AcqRel) {
        return Err("update already in progress".to_string());
    }
    let mut install_guard = UpdateInstallGuard {
        flag: state.update_installing.clone(),
        armed: true,
    };

    let settings = state.engine.get_settings_async().await.ok();
    let proxy = settings.as_ref().and_then(|s| s.default_proxy.clone());
    let download_dir = if cached_info.is_portable {
        settings
            .as_ref()
            .map(|s| s.default_save_dir.trim())
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(shell::resolve_default_downloads_dir)
    } else {
        state.data_dir.join("updates")
    };

    let (installer_path, verified_sha256) = updater::download_and_verify_installer_with_digest(
        &cached_info,
        &download_dir,
        proxy.as_ref(),
        |progress| {
            let _ = on_progress.send(progress);
        },
    )
    .await?;

    if cached_info.is_portable {
        let _ = on_progress.send(AppUpdateProgress {
            stage: "opening".to_string(),
            downloaded_bytes: 0,
            total_bytes: None,
        });
        let target = installer_path.clone();
        tokio::task::spawn_blocking(move || {
            if shell::open_downloaded_file(&target).is_err() {
                shell::reveal_in_explorer(&target)?;
            }
            Ok::<(), String>(())
        })
        .await
        .map_err(|e| format!("portable update open task failed: {e}"))??;
        return Ok(());
    }

    let _ = on_progress.send(AppUpdateProgress {
        stage: "launching".to_string(),
        downloaded_bytes: 0,
        total_bytes: None,
    });

    // Claim the quitting flag BEFORE cancelling `state.shutdown` so `shutdown_watch` ->
    // `initiate_graceful_exit` does not race `app.exit(0)` and kill the process before the
    // installer spawns.
    state.quitting.store(true, Ordering::SeqCst);

    // Shut down the download engine cleanly BEFORE launching the installer so SQLite/file locks
    // are released before NSIS/MSI checks for running processes.
    state.shutdown.cancel();
    state.engine.shutdown_graceful().await;

    let is_msi = installer_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("msi"));
    let launch_path = installer_path.clone();
    let launch_res = tokio::task::spawn_blocking(move || {
        // Re-verify SHA-256 and hold a write-blocking handle across spawn to prevent TOCTOU swaps.
        let locked_installer =
            updater::reverify_and_lock_installer(&launch_path, &verified_sha256)?;
        if is_msi {
            let msiexec = std::env::var("SystemRoot")
                .map(|root| PathBuf::from(root).join("System32").join("msiexec.exe"))
                .unwrap_or_else(|_| PathBuf::from("msiexec.exe"));
            std::process::Command::new(msiexec)
                .arg("/i")
                .arg(&launch_path)
                .spawn()
                .map(|_| locked_installer)
                .map_err(|e| format!("failed to launch MSI installer: {e}"))
        } else {
            shell::open_trusted_installer(&launch_path)
                .map(|_| locked_installer)
                .map_err(|e| format!("failed to launch installer: {e}"))
        }
    })
    .await
    .map_err(|e| format!("installer launch task panicked: {e}"))
    .and_then(|res| res);

    match launch_res {
        Ok(locked_file) => {
            if let Ok(mut guard) = state.locked_installer.lock() {
                *guard = Some(locked_file);
            }
        }
        Err(err) => {
            state.quitting.store(false, Ordering::SeqCst);
            return Err(err);
        }
    }

    install_guard.disarm();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        app.exit(0);
    });
    Ok(())
}

/// Cleanly initiates application exit (flushes SQLite WAL and pauses active transfers).
#[tauri::command]
pub async fn quit_app(
    window: WebviewWindow,
    app: AppHandle,
    _state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    ensure_main_window(&window)?;
    crate::initiate_graceful_exit(app);
    Ok(())
}

/// Opens a native file dialog for `.torrent` files and reads up to 32 MiB in Rust.
#[tauri::command]
pub async fn pick_and_read_torrent_file(
    window: WebviewWindow,
    app: AppHandle,
) -> Result<Option<PickedTorrentFile>, String> {
    ensure_main_window(&window)?;
    use tauri_plugin_dialog::DialogExt;

    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .add_filter("BitTorrent Files", &["torrent"])
        .pick_file(move |picked| {
            let _ = tx.send(picked);
        });

    let Some(file_path) = rx.await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    let path = file_path
        .into_path()
        .map_err(|e| format!("invalid selected torrent path: {e}"))?;
    read_torrent_file_limited(&path).await.map(Some)
}

/// Returns the current opt-in Windows `.torrent` and `magnet:` HKCU association status.
#[tauri::command]
pub async fn get_torrent_association_status() -> Result<TorrentAssociationStatus, String> {
    tokio::task::spawn_blocking(associations::get_status)
        .await
        .map_err(|e| e.to_string())
}

/// Registers opt-in HKCU `.torrent` and `magnet:` protocol associations pointing to `zing-desktop.exe`.
#[tauri::command]
pub async fn register_torrent_associations(
    window: WebviewWindow,
) -> Result<TorrentAssociationStatus, String> {
    ensure_main_window(&window)?;
    tokio::task::spawn_blocking(associations::register)
        .await
        .map_err(|e| e.to_string())?
}

/// Removes Zing's per-user HKCU `.torrent` and `magnet:` registrations cleanly.
#[tauri::command]
pub async fn unregister_torrent_associations(
    window: WebviewWindow,
) -> Result<TorrentAssociationStatus, String> {
    ensure_main_window(&window)?;
    tokio::task::spawn_blocking(associations::unregister)
        .await
        .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_torrent_file_limited_validates_extension_unc_size_and_b64() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "zing_cmd_torrent_test_{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&tmp_dir).expect("mkdir");

        let txt = tmp_dir.join("not_a_torrent.txt");
        std::fs::write(&txt, b"hello").expect("write txt");
        assert!(read_torrent_file_limited(&txt).await.is_err());

        let empty = tmp_dir.join("empty.torrent");
        std::fs::write(&empty, b"").expect("write empty");
        assert!(read_torrent_file_limited(&empty).await.is_err());

        let unc = PathBuf::from(r"\\evil-server\share\sample.torrent");
        assert!(read_torrent_file_limited(&unc).await.is_err());

        let valid = tmp_dir.join("sample.torrent");
        let payload = b"d4:infod4:name4:testee";
        std::fs::write(&valid, payload).expect("write valid torrent");
        let picked = read_torrent_file_limited(&valid)
            .await
            .expect("read valid torrent");
        assert_eq!(picked.filename, "sample.torrent");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(picked.base64)
            .expect("decode b64");
        assert_eq!(decoded, payload);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn resolve_confined_subpath_blocks_traversal_and_absolute_paths() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "zing_cmd_confine_test_{}",
            uuid::Uuid::now_v7()
        ));
        let root = tmp_dir.join("torrent_root");
        let sub = root.join("sub");
        std::fs::create_dir_all(&sub).expect("mkdir");
        let safe_file = sub.join("movie.mkv");
        std::fs::write(&safe_file, b"ok").expect("write safe");
        let outside = tmp_dir.join("evil.exe");
        std::fs::write(&outside, b"MZ").expect("write outside");

        assert!(resolve_confined_subpath(&root, "sub/movie.mkv").is_some());
        assert!(resolve_confined_subpath(&root, "../evil.exe").is_none());
        assert!(resolve_confined_subpath(&root, r"..\evil.exe").is_none());
        assert!(resolve_confined_subpath(&root, r"C:\Windows\System32\cmd.exe").is_none());
        assert!(resolve_confined_subpath(&root, r"\\host\share\x.exe").is_none());
        assert!(resolve_confined_subpath(&root, "").is_none());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[tokio::test]
    async fn read_dropped_text_file_limited_rejects_unc_and_directories() {
        for unc in [
            r"\\host\share\urls.txt",
            r"\/host\share\urls.txt",
            "//host/share/urls.ef2",
        ] {
            assert!(read_dropped_text_file_limited(Path::new(unc), 512 * 1024).await.is_err());
        }

        let tmp_dir = std::env::temp_dir().join(format!(
            "zing_cmd_drop_txt_{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&tmp_dir).expect("mkdir");
        assert!(read_dropped_text_file_limited(&tmp_dir, 512 * 1024).await.is_err());

        let ok_txt = tmp_dir.join("urls.txt");
        std::fs::write(&ok_txt, "https://example.com/a.zip\n").expect("write txt");
        let content = read_dropped_text_file_limited(&ok_txt, 512 * 1024)
            .await
            .expect("read local txt");
        assert!(content.contains("https://example.com/a.zip"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
