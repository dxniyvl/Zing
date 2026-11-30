use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};
use tokio_util::sync::CancellationToken;
use zing_core::engine::DownloadEngine;
use zing_ipc::ServerEvent;

use crate::AppState;

pub const TRAY_ID: &str = "zing-tray";

pub struct TrayHandles {
    pub clipboard_item: CheckMenuItem<tauri::Wry>,
    pub basket_item: CheckMenuItem<tauri::Wry>,
}

/// Builds and installs the Windows system tray icon and context menu.
pub fn init_tray(app: &AppHandle) -> tauri::Result<TrayHandles> {
    let show_item = MenuItem::with_id(app, "tray_show", "Open Zing", true, None::<&str>)?;
    let basket_item = CheckMenuItem::with_id(
        app,
        "tray_basket",
        "Floating Drop Basket",
        true,
        false,
        None::<&str>,
    )?;
    let clipboard_item = CheckMenuItem::with_id(
        app,
        "tray_clipboard",
        "Clipboard URL Watcher",
        true,
        false,
        None::<&str>,
    )?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let resume_all = MenuItem::with_id(app, "tray_resume_all", "Resume All", true, None::<&str>)?;
    let pause_all = MenuItem::with_id(app, "tray_pause_all", "Pause All", true, None::<&str>)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "tray_quit", "Exit Zing", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[
            &show_item,
            &basket_item,
            &clipboard_item,
            &sep1,
            &resume_all,
            &pause_all,
            &sep2,
            &quit_item,
        ],
    )?;

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip("Zing — Idle")
        .show_menu_on_left_click(false);

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }

    builder
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                restore_main_window(app);
            }
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray_show" => {
                restore_main_window(app);
            }
            "tray_basket" => {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    let visible = app
                        .get_webview_window("basket")
                        .and_then(|w| w.is_visible().ok())
                        .unwrap_or(false);
                    let next = !visible;
                    if visible {
                        crate::destroy_basket(app, &state);
                    } else {
                        let _ = crate::show_or_create_basket(app, &state);
                    }
                    let engine = state.engine.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = engine
                            .update_settings_async(serde_json::json!({ "show_drop_basket": next }))
                            .await;
                    });
                }
            }
            "tray_clipboard" => {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    let prev = state.clipboard_enabled.load(Ordering::Relaxed);
                    let next = !prev;
                    state.clipboard_enabled.store(next, Ordering::Relaxed);
                    state.clipboard_wake.notify_one();
                    if let Ok(guard) = state.tray.lock()
                        && let Some(handles) = guard.as_ref()
                    {
                        let _ = handles.clipboard_item.set_checked(next);
                    }
                    let _ = app.emit_to("main", "zing://clipboard-watcher-changed", next);
                    let engine = state.engine.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = engine
                            .update_settings_async(serde_json::json!({ "clipboard_watcher": next }))
                            .await;
                    });
                }
            }
            "tray_pause_all" => {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    let engine = state.engine.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = engine.pause_all_async().await;
                    });
                }
            }
            "tray_resume_all" => {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    let engine = state.engine.clone();
                    tauri::async_runtime::spawn(async move {
                        let _ = engine.resume_all_async().await;
                    });
                }
            }
            "tray_quit" => {
                crate::initiate_graceful_exit(app.clone());
            }
            _ => {}
        })
        .build(app)?;

    Ok(TrayHandles {
        clipboard_item,
        basket_item,
    })
}

/// Restores (or recreates) and focuses the `main` window cleanly from the tray or IPC triggers.
pub fn restore_main_window(app: &AppHandle) {
    if let Some(state) = app.try_state::<Arc<AppState>>() {
        let _ = crate::show_or_create_main_window(app, &state);
    }
}

fn format_speed_human(bps: u64) -> String {
    if bps == 0 {
        return "0 B/s".to_string();
    }
    const UNITS: [&str; 5] = ["B/s", "KB/s", "MB/s", "GB/s", "TB/s"];
    let mut val = bps as f64;
    let mut idx = 0usize;
    while val >= 1024.0 && idx + 1 < UNITS.len() {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bps} B/s")
    } else if val >= 100.0 {
        format!("{val:.0} {}", UNITS[idx])
    } else if val >= 10.0 {
        format!("{val:.1} {}", UNITS[idx])
    } else {
        format!("{val:.2} {}", UNITS[idx])
    }
}

/// Keeps the Windows tray tooltip fresh from Rust at <= 1 Hz ONLY while downloads are active,
/// parking completely at 0 Hz when idle (replacing the unconditional JS `setInterval`).
pub fn spawn_tray_tooltip_watcher(
    app: AppHandle,
    engine: Arc<DownloadEngine>,
    shutdown: CancellationToken,
) {
    tauri::async_runtime::spawn(async move {
        let mut progress_rx = engine.subscribe_progress();
        let mut events_rx = engine.subscribe_events();
        let mut last_tooltip = String::from("Zing — Idle");
        let mut last_update = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now);
        let mut active_hint = engine.active_transfer_snapshot().0 > 0;

        let apply_tooltip = |next: String, last: &mut String, last_ts: &mut Instant| {
            if next != *last {
                if let Some(tray) = app.tray_by_id(TRAY_ID) {
                    let _ = tray.set_tooltip(Some(next.as_str()));
                }
                *last = next;
                *last_ts = Instant::now();
            }
        };

        loop {
            if shutdown.is_cancelled() {
                break;
            }

            if active_hint {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    changed = progress_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        let tick = progress_rx.borrow_and_update().clone();
                        if let Some(t) = tick {
                            active_hint = t.active_count > 0;
                            if !active_hint {
                                apply_tooltip(
                                    "Zing — Idle".to_string(),
                                    &mut last_tooltip,
                                    &mut last_update,
                                );
                            } else if last_update.elapsed() >= Duration::from_secs(1) {
                                let label = format!(
                                    "Zing — {} active ({})",
                                    t.active_count,
                                    format_speed_human(t.global_bps)
                                );
                                apply_tooltip(label, &mut last_tooltip, &mut last_update);
                            }
                        }
                    }
                    ev = events_rx.recv() => {
                        match ev {
                            Ok(ServerEvent::StateChanged { .. } | ServerEvent::ItemRemoved { .. })
                            | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                let (active_count, _) = engine.active_transfer_snapshot();
                                active_hint = active_count > 0;
                                if !active_hint {
                                    apply_tooltip(
                                        "Zing — Idle".to_string(),
                                        &mut last_tooltip,
                                        &mut last_update,
                                    );
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            _ => {}
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {
                        // Fallback when hidden in tray (`Idle0Hz` telemetry mode) so active count
                        // still reflects background progress without waking WebView2.
                        let (active_count, global_bps) = engine.active_transfer_snapshot();
                        active_hint = active_count > 0;
                        let label = if active_hint {
                            if global_bps > 0 {
                                format!(
                                    "Zing — {} active ({})",
                                    active_count,
                                    format_speed_human(global_bps)
                                )
                            } else {
                                format!("Zing — {} active", active_count)
                            }
                        } else {
                            "Zing — Idle".to_string()
                        };
                        apply_tooltip(label, &mut last_tooltip, &mut last_update);
                    }
                }
            } else {
                // Completely idle: park at 0 Hz until a download transitions to an active state.
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    changed = progress_rx.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        if let Some(t) = progress_rx.borrow_and_update().clone()
                            && t.active_count > 0
                        {
                            active_hint = true;
                            let label = format!(
                                "Zing — {} active ({})",
                                t.active_count,
                                format_speed_human(t.global_bps)
                            );
                            apply_tooltip(label, &mut last_tooltip, &mut last_update);
                        }
                    }
                    ev = events_rx.recv() => {
                        match ev {
                            Ok(ServerEvent::StateChanged { item, .. }) if item.state.is_active() => {
                                active_hint = true;
                                let (active_count, _) = engine.active_transfer_snapshot();
                                if active_count > 0 {
                                    let label = format!("Zing — {} active", active_count);
                                    apply_tooltip(label, &mut last_tooltip, &mut last_update);
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                active_hint = engine.active_transfer_snapshot().0 > 0;
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            _ => {}
                        }
                    }
                }
            }
        }
    });
}
