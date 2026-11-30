use std::sync::Arc;
use std::sync::atomic::Ordering;

use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager};

use crate::{AppState, dwm};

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
                if let Some(win) = app.get_webview_window("basket") {
                    let visible = win.is_visible().unwrap_or(false);
                    if visible {
                        let _ = win.hide();
                    } else {
                        dwm::ensure_basket_in_bounds(&win);
                        let _ = win.show();
                    }
                    let next = !visible;
                    if let Some(state) = app.try_state::<Arc<AppState>>() {
                        if let Ok(guard) = state.tray.lock()
                            && let Some(handles) = guard.as_ref()
                        {
                            let _ = handles.basket_item.set_checked(next);
                        }
                        let _ = app.emit("zing://basket-visibility", next);
                    }
                }
            }
            "tray_clipboard" => {
                if let Some(state) = app.try_state::<Arc<AppState>>() {
                    let prev = state.clipboard_enabled.load(Ordering::Relaxed);
                    let next = !prev;
                    state.clipboard_enabled.store(next, Ordering::Relaxed);
                    if let Ok(guard) = state.tray.lock()
                        && let Some(handles) = guard.as_ref()
                    {
                        let _ = handles.clipboard_item.set_checked(next);
                    }
                    let _ = app.emit("zing://clipboard-watcher-changed", next);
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

/// Restores, unminimizes, and focuses the hidden or minimized `main` window in `< 16 ms`.
pub fn restore_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}
