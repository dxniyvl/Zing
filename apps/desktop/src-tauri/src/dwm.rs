use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tauri::{Theme, WebviewWindow};

/// Shared WebView2 browser arguments passed identically to every WebView2 window so they share
/// a single environment without `HRESULT 0x8007139F` (`ERROR_INVALID_STATE`).
pub const WEBVIEW_BROWSER_ARGS: &str = "--disable-features=SpareRendererForSitePerProcess,msEdgeAutofillServerCommunication,msSmartScreenProtection,Translate --disable-background-networking --disable-component-update --disable-domain-reliability";

/// Resolved visual appearance state returned to the webview so `data-theme` and `data-backdrop`
/// stay synchronized with native Win32 DWM attributes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppearanceState {
    pub effective_theme: String,
    pub effective_backdrop: String,
    pub windows_build: u32,
}

/// Pure backdrop selection logic decoupled from Win32 HWNDs for deterministic unit testing.
pub fn resolve_effective_backdrop(
    requested_mode: &str,
    windows_build: u32,
    transparency_enabled: bool,
    is_basket: bool,
) -> &'static str {
    resolve_effective_backdrop_with_power(
        requested_mode,
        windows_build,
        transparency_enabled,
        false,
        is_basket,
    )
}

/// Full backdrop resolution incorporating Windows *Battery Saver* (`battery_saver == true` forces
/// crisp solid rendering on transient surfaces and auto backdrops per `docs/DESIGN_SYSTEM.md` §1.2).
pub fn resolve_effective_backdrop_with_power(
    requested_mode: &str,
    windows_build: u32,
    transparency_enabled: bool,
    battery_saver: bool,
    is_basket: bool,
) -> &'static str {
    let mode = requested_mode.trim().to_ascii_lowercase();
    if mode == "solid" || !transparency_enabled {
        return "solid";
    }
    if battery_saver && (is_basket || mode == "auto") {
        return "solid";
    }
    if windows_build >= 22000 {
        // Windows 11+: Mica is default for main window; transient Acrylic or Mica for basket.
        match mode.as_str() {
            "acrylic" => "acrylic",
            "mica" => "mica",
            _ => {
                if is_basket {
                    "acrylic"
                } else {
                    "mica"
                }
            }
        }
    } else {
        // Windows 10: force solid theme fallback because Mica and Win11 Acrylic effects
        // rely on Windows 11 DWM visual features unavailable on Windows 10.
        "solid"
    }
}

/// Returns true when Windows Battery Saver / Energy Saver is currently active.
pub fn is_battery_saver_active() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
        let mut status: SYSTEM_POWER_STATUS = unsafe { std::mem::zeroed() };
        // SAFETY: `status` is a valid zero-initialized `SYSTEM_POWER_STATUS` out-parameter.
        let ok = unsafe { GetSystemPowerStatus(&mut status) };
        ok != 0 && status.SystemStatusFlag == 1
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Resolves `"system" | "dark" | "light"` into `"dark"` or `"light"` using OS theme preference.
pub fn resolve_effective_theme(requested_theme: &str, system_prefers_dark: bool) -> &'static str {
    match requested_theme.trim().to_ascii_lowercase().as_str() {
        "dark" => "dark",
        "light" => "light",
        _ => {
            if system_prefers_dark {
                "dark"
            } else {
                "light"
            }
        }
    }
}

/// Queries the Windows build number from the registry (`CurrentBuildNumber`) once and caches it.
pub fn detect_windows_build() -> u32 {
    static CACHED_BUILD: OnceLock<u32> = OnceLock::new();
    *CACHED_BUILD.get_or_init(|| {
        #[cfg(windows)]
        {
            read_reg_string(
                windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE,
                r"SOFTWARE\Microsoft\Windows NT\CurrentVersion",
                "CurrentBuildNumber",
            )
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0)
        }
        #[cfg(not(windows))]
        {
            0
        }
    })
}

/// Returns true if Windows *Transparency effects* are enabled for the current user.
pub fn is_transparency_enabled() -> bool {
    #[cfg(windows)]
    {
        read_reg_dword(
            windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "EnableTransparency",
        )
        .map(|v| v != 0)
        .unwrap_or(true)
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Returns true if Windows *AppsUseLightTheme* is `0` (i.e. Dark Mode is active).
pub fn is_system_dark_mode() -> bool {
    #[cfg(windows)]
    {
        read_reg_dword(
            windows_sys::Win32::System::Registry::HKEY_CURRENT_USER,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "AppsUseLightTheme",
        )
        .map(|v| v == 0)
        .unwrap_or(true)
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Snapshot of OS visual environment queried once per `apply_appearance` call.
#[derive(Debug, Clone, Copy)]
pub struct OsVisualEnv {
    pub windows_build: u32,
    pub transparency_enabled: bool,
    pub battery_saver: bool,
    pub system_dark: bool,
}

impl OsVisualEnv {
    pub fn query() -> Self {
        Self {
            windows_build: detect_windows_build(),
            transparency_enabled: is_transparency_enabled(),
            battery_saver: is_battery_saver_active(),
            system_dark: is_system_dark_mode(),
        }
    }
}

/// Applies native DWM Mica/Acrylic/Solid backdrop, `DWMWCP_ROUND` rounded corners, and
/// `DWMWA_USE_IMMERSIVE_DARK_MODE` atomically to a Tauri window.
pub fn apply_window_material(
    window: &WebviewWindow,
    requested_theme: &str,
    requested_backdrop: &str,
    is_basket: bool,
) -> AppearanceState {
    let env = OsVisualEnv::query();
    apply_window_material_with_env(window, requested_theme, requested_backdrop, is_basket, env)
}

/// Applies native DWM material using a pre-queried `OsVisualEnv` (avoiding redundant Win32 Registry
/// queries when updating both `main` and `basket` in one pass).
pub fn apply_window_material_with_env(
    window: &WebviewWindow,
    requested_theme: &str,
    requested_backdrop: &str,
    is_basket: bool,
    env: OsVisualEnv,
) -> AppearanceState {
    let windows_build = env.windows_build;
    let effective_theme = resolve_effective_theme(requested_theme, env.system_dark);
    let is_dark = effective_theme == "dark";
    let effective_backdrop = resolve_effective_backdrop_with_power(
        requested_backdrop,
        windows_build,
        env.transparency_enabled,
        env.battery_saver,
        is_basket,
    );

    let tauri_theme = if is_dark { Theme::Dark } else { Theme::Light };
    let _ = window.set_theme(Some(tauri_theme));

    #[cfg(windows)]
    {
        if let Ok(hwnd) = window.hwnd() {
            let raw_hwnd = hwnd.0;
            apply_dwm_attributes(raw_hwnd, is_dark, is_basket);
        }

        let applied_backdrop = match effective_backdrop {
            "mica" => {
                if window_vibrancy::apply_mica(window, Some(is_dark)).is_ok() {
                    "mica"
                } else {
                    "solid"
                }
            }
            "acrylic" => {
                let tint = if is_dark {
                    Some((18, 18, 22, 155))
                } else {
                    Some((246, 246, 248, 170))
                };
                if window_vibrancy::apply_acrylic(window, tint).is_ok() {
                    "acrylic"
                } else {
                    "solid"
                }
            }
            _ => "solid",
        };

        if applied_backdrop == "solid" {
            let _ = window_vibrancy::clear_mica(window);
            let _ = window_vibrancy::clear_acrylic(window);
        }

        if let Ok(hwnd) = window.hwnd() {
            extend_dwm_frame(hwnd.0, applied_backdrop != "solid");
        }

        let bg_color = match (applied_backdrop, is_dark) {
            ("solid", true) => tauri::window::Color(9, 9, 11, 255),
            ("solid", false) => tauri::window::Color(250, 250, 250, 255),
            _ => tauri::window::Color(0, 0, 0, 0),
        };
        let _ = window.set_background_color(Some(bg_color));

        AppearanceState {
            effective_theme: effective_theme.to_string(),
            effective_backdrop: applied_backdrop.to_string(),
            windows_build,
        }
    }

    #[cfg(not(windows))]
    {
        AppearanceState {
            effective_theme: effective_theme.to_string(),
            effective_backdrop: effective_backdrop.to_string(),
            windows_build,
        }
    }
}

/// Hardens WebView2 runtime settings to disable unused browser subsystems (DevTools in release,
/// autofill, password autosave, status bar, built-in error pages, default context menus, pinch zoom,
/// swipe navigation, and browser accelerator keys in release).
pub fn configure_webview_settings(window: &WebviewWindow) {
    #[cfg(windows)]
    {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            ICoreWebView2Settings3, ICoreWebView2Settings4, ICoreWebView2Settings5,
            ICoreWebView2Settings6,
        };
        use windows_core::Interface;

        let _ = window.with_webview(|wv| unsafe {
            let Ok(core) = wv.controller().CoreWebView2() else {
                return;
            };
            let Ok(settings) = core.Settings() else {
                return;
            };

            let _ = settings.SetAreDevToolsEnabled(cfg!(debug_assertions));
            let _ = settings.SetIsStatusBarEnabled(false);
            let _ = settings.SetIsBuiltInErrorPageEnabled(false);
            let _ = settings.SetAreDefaultContextMenusEnabled(false);

            if let Ok(s3) = settings.cast::<ICoreWebView2Settings3>() {
                let _ = s3.SetAreBrowserAcceleratorKeysEnabled(cfg!(debug_assertions));
            }
            if let Ok(s4) = settings.cast::<ICoreWebView2Settings4>() {
                let _ = s4.SetIsGeneralAutofillEnabled(false);
                let _ = s4.SetIsPasswordAutosaveEnabled(false);
            }
            if let Ok(s5) = settings.cast::<ICoreWebView2Settings5>() {
                let _ = s5.SetIsPinchZoomEnabled(false);
            }
            if let Ok(s6) = settings.cast::<ICoreWebView2Settings6>() {
                let _ = s6.SetIsSwipeNavigationEnabled(false);
            }
        });
    }
    #[cfg(not(windows))]
    {
        let _ = window;
    }
}

/// Suspends a hidden/minimized WebView2 renderer via `ICoreWebView2_19::SetMemoryUsageTargetLevel(LOW)`
/// and `ICoreWebView2_3::TrySuspend()` so CPU drops to 0% and Chromium trims renderer heaps/caches.
pub fn suspend_webview(window: &WebviewWindow) {
    #[cfg(windows)]
    {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW, ICoreWebView2_3, ICoreWebView2_19,
        };
        use webview2_com::TrySuspendCompletedHandler;
        use windows_core::Interface;

        let _ = window.with_webview(|wv| unsafe {
            let controller = wv.controller();
            let _ = controller.SetIsVisible(false);
            if let Ok(core) = controller.CoreWebView2() {
                if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
                    let _ = core19
                        .SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
                }
                if let Ok(core3) = core.cast::<ICoreWebView2_3>() {
                    let handler = TrySuspendCompletedHandler::create(Box::new(|_hr, _ok| Ok(())));
                    let _ = core3.TrySuspend(&handler);
                }
            }
        });
    }
    #[cfg(not(windows))]
    {
        let _ = window;
    }
}

/// Restores `NORMAL` memory usage target level and resumes a suspended WebView2 renderer via
/// `ICoreWebView2_3::Resume()` right before showing.
pub fn resume_webview(window: &WebviewWindow) {
    #[cfg(windows)]
    {
        use webview2_com::Microsoft::Web::WebView2::Win32::{
            COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL, ICoreWebView2_3, ICoreWebView2_19,
        };
        use windows_core::Interface;

        let _ = window.with_webview(|wv| unsafe {
            let controller = wv.controller();
            if let Ok(core) = controller.CoreWebView2() {
                if let Ok(core19) = core.cast::<ICoreWebView2_19>() {
                    let _ = core19
                        .SetMemoryUsageTargetLevel(COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
                }
                if let Ok(core3) = core.cast::<ICoreWebView2_3>() {
                    let _ = core3.Resume();
                }
            }
            let _ = controller.SetIsVisible(true);
        });
    }
    #[cfg(not(windows))]
    {
        let _ = window;
    }
}

/// Applies `WS_EX_TOOLWINDOW` to the floating Drop Basket so it never appears in Alt+Tab
/// and preserves native rounded corners.
pub fn configure_drop_basket_window(window: &WebviewWindow) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowLongPtrW, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, WS_EX_APPWINDOW,
            WS_EX_TOOLWINDOW,
        };

        if let Ok(hwnd) = window.hwnd() {
            let raw = hwnd.0;
            // SAFETY: Valid Win32 HWND owned by the live Tauri window; setting WS_EX_TOOLWINDOW
            // hides the floating drop basket from Alt+Tab and `SWP_FRAMECHANGED` flushes cached style.
            unsafe {
                let ex_style = GetWindowLongPtrW(raw, GWL_EXSTYLE);
                let updated = (ex_style | WS_EX_TOOLWINDOW as isize) & !(WS_EX_APPWINDOW as isize);
                SetWindowLongPtrW(raw, GWL_EXSTYLE, updated);
                SetWindowPos(
                    raw,
                    std::ptr::null_mut(),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
        }
    }
}

/// Monitor work area rectangle in physical screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkArea {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Returns `true` when `rect` has zero intersection with every provided monitor work area
/// (i.e. the window is completely off-screen and must be repositioned onto a visible monitor).
pub fn should_reposition_window_rect(rect: WorkArea, monitors: &[WorkArea]) -> bool {
    if monitors.is_empty() {
        return false;
    }
    !monitors.iter().any(|m| {
        rect.left < m.right && rect.right > m.left && rect.top < m.bottom && rect.bottom > m.top
    })
}

/// Ensures the `main` window is visible on at least one active monitor without disturbing
/// Windows 11 Snap Layouts (e.g. top-left `(0, 0)`), edge-snapped positions, or minimized state.
pub fn ensure_main_window_visible(window: &WebviewWindow) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{POINT, RECT};
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITOR_DEFAULTTONULL, MONITORINFO,
            MonitorFromPoint, MonitorFromRect,
        };

        if window.is_minimized().unwrap_or(false) || window.is_maximized().unwrap_or(false) {
            return;
        }
        let Ok(pos) = window.outer_position() else {
            return;
        };
        let Ok(size) = window.outer_size() else {
            return;
        };
        let rect = RECT {
            left: pos.x,
            top: pos.y,
            right: pos.x.saturating_add(size.width.max(1) as i32),
            bottom: pos.y.saturating_add(size.height.max(1) as i32),
        };

        // SAFETY: `rect` is a valid stack `RECT` and `MONITORINFO` has `cbSize` initialized.
        let primary_work = unsafe {
            let hmon = MonitorFromRect(&rect, MONITOR_DEFAULTTONULL);
            if !hmon.is_null() {
                return;
            }
            let primary = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if !primary.is_null() && GetMonitorInfoW(primary, &mut info) != 0 {
                Some(WorkArea {
                    left: info.rcWork.left,
                    top: info.rcWork.top,
                    right: info.rcWork.right,
                    bottom: info.rcWork.bottom,
                })
            } else {
                None
            }
        };

        if let Some(area) = primary_work {
            let (tx, ty) = clamp_point_to_work_area(
                (pos.x, pos.y),
                (size.width as i32, size.height as i32),
                area,
                0,
            );
            let _ = window.set_position(tauri::PhysicalPosition::new(tx, ty));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window;
    }
}

/// Clamps `(x, y)` coordinates of a floating window of size `(width, height)` inside the
/// nearest monitor's work area (or primary monitor work area).
pub fn clamp_point_to_work_area(
    pos: (i32, i32),
    size: (i32, i32),
    work: WorkArea,
    margin: i32,
) -> (i32, i32) {
    let min_x = work.left + margin;
    let min_y = work.top + margin;
    let max_x = (work.right - size.0 - margin).max(min_x);
    let max_y = (work.bottom - size.1 - margin).max(min_y);
    (pos.0.clamp(min_x, max_x), pos.1.clamp(min_y, max_y))
}

/// Positions the Drop Basket within the nearest visible monitor's work area (defaulting to
/// bottom-right with a subtle 24px margin on first show).
pub fn ensure_basket_in_bounds(window: &WebviewWindow) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::POINT;
        use windows_sys::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
        };

        let size = window.outer_size().unwrap_or(tauri::PhysicalSize::new(148, 50));
        let pos = window.outer_position().ok();
        let pt = match pos {
            Some(p) => POINT { x: p.x, y: p.y },
            None => POINT { x: 0, y: 0 },
        };

        // SAFETY: `MONITORINFO` is zero-initialized with `cbSize` set to its struct size.
        let work = unsafe {
            let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
            let mut info: MONITORINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
            if !hmon.is_null() && GetMonitorInfoW(hmon, &mut info) != 0 {
                Some(info.rcWork)
            } else {
                None
            }
        };

        if let Some(rc) = work {
            let area = WorkArea {
                left: rc.left,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            };
            let (target_x, target_y) = match pos {
                Some(p) if p.x != 0 || p.y != 0 => clamp_point_to_work_area(
                    (p.x, p.y),
                    (size.width as i32, size.height as i32),
                    area,
                    12,
                ),
                _ => (
                    (rc.right - size.width as i32 - 28).max(rc.left + 12),
                    (rc.bottom - size.height as i32 - 28).max(rc.top + 12),
                ),
            };
            let _ = window.set_position(tauri::PhysicalPosition::new(target_x, target_y));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window;
    }
}

#[cfg(windows)]
fn apply_dwm_attributes(hwnd: windows_sys::Win32::Foundation::HWND, is_dark: bool, is_basket: bool) {
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
        DWMWCP_ROUNDSMALL, DwmSetWindowAttribute,
    };

    let dark_val: i32 = i32::from(is_dark);
    let corner_pref: u32 = if is_basket {
        DWMWCP_ROUNDSMALL as u32
    } else {
        DWMWCP_ROUND as u32
    };

    // SAFETY: Standard Win32 DWM attribute calls with correctly sized stack scalars on a valid HWND.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&dark_val as *const i32).cast(),
            std::mem::size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&corner_pref as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[cfg(windows)]
fn extend_dwm_frame(hwnd: windows_sys::Win32::Foundation::HWND, extend: bool) {
    use windows_sys::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
    use windows_sys::Win32::UI::Controls::MARGINS;

    let margins = if extend {
        MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        }
    } else {
        MARGINS {
            cxLeftWidth: 0,
            cxRightWidth: 0,
            cyTopHeight: 0,
            cyBottomHeight: 0,
        }
    };
    // SAFETY: `margins` is a valid stack-allocated `MARGINS` struct passed to `DwmExtendFrameIntoClientArea`
    // for a live HWND owned by the desktop shell.
    unsafe {
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
    }
}

#[cfg(windows)]
fn read_reg_dword(
    root: windows_sys::Win32::System::Registry::HKEY,
    subkey: &str,
    value_name: &str,
) -> Option<u32> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Registry::{
        HKEY, KEY_READ, REG_DWORD, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };

    let subkey_w: Vec<u16> = OsStr::new(subkey).encode_wide().chain(Some(0)).collect();
    let value_w: Vec<u16> = OsStr::new(value_name).encode_wide().chain(Some(0)).collect();
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Valid null-terminated UTF-16 strings and properly sized stack buffer; key is closed on exit.
    unsafe {
        if RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }
        let mut data: u32 = 0;
        let mut data_len: u32 = std::mem::size_of::<u32>() as u32;
        let mut kind: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            (&mut data as *mut u32).cast(),
            &mut data_len,
        );
        RegCloseKey(hkey);
        if rc == 0 && kind == REG_DWORD {
            Some(data)
        } else {
            None
        }
    }
}

#[cfg(windows)]
fn read_reg_string(
    root: windows_sys::Win32::System::Registry::HKEY,
    subkey: &str,
    value_name: &str,
) -> Option<String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Registry::{
        HKEY, KEY_READ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };

    let subkey_w: Vec<u16> = OsStr::new(subkey).encode_wide().chain(Some(0)).collect();
    let value_w: Vec<u16> = OsStr::new(value_name).encode_wide().chain(Some(0)).collect();
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Two-step query using properly sized UTF-16 buffer; registry key is always closed.
    unsafe {
        if RegOpenKeyExW(root, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }
        let mut bytes_needed: u32 = 0;
        let mut kind: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            std::ptr::null_mut(),
            &mut bytes_needed,
        );
        if rc != 0 || kind != REG_SZ || bytes_needed < 2 {
            RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u16; (bytes_needed as usize).div_ceil(2)];
        let rc2 = RegQueryValueExW(
            hkey,
            value_w.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr().cast(),
            &mut bytes_needed,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            return None;
        }
        let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..nul]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backdrop_resolution_win11_vs_win10_and_fallback() {
        assert_eq!(resolve_effective_backdrop("auto", 22631, true, false), "mica");
        assert_eq!(resolve_effective_backdrop("mica", 22631, true, false), "mica");
        assert_eq!(resolve_effective_backdrop("acrylic", 22631, true, false), "acrylic");
        assert_eq!(resolve_effective_backdrop("auto", 22631, true, true), "acrylic");
        assert_eq!(resolve_effective_backdrop("auto", 22631, false, false), "solid");
        assert_eq!(resolve_effective_backdrop("solid", 22631, true, false), "solid");

        // Windows 10 (< 22000) forces solid theme fallback across auto, mica, and acrylic modes
        assert_eq!(resolve_effective_backdrop("auto", 19045, true, false), "solid");
        assert_eq!(resolve_effective_backdrop("mica", 19045, true, false), "solid");
        assert_eq!(resolve_effective_backdrop("acrylic", 19045, true, false), "solid");
        assert_eq!(resolve_effective_backdrop("acrylic", 19045, false, false), "solid");

        // Battery Saver forces solid on auto mode & Drop Basket even on Windows 11
        assert_eq!(
            resolve_effective_backdrop_with_power("auto", 22631, true, true, false),
            "solid"
        );
        assert_eq!(
            resolve_effective_backdrop_with_power("acrylic", 22631, true, true, true),
            "solid"
        );
        assert_eq!(
            resolve_effective_backdrop_with_power("auto", 26100, true, false, false),
            "mica"
        );
    }

    #[test]
    fn theme_resolution_respects_system_and_overrides() {
        assert_eq!(resolve_effective_theme("dark", false), "dark");
        assert_eq!(resolve_effective_theme("light", true), "light");
        assert_eq!(resolve_effective_theme("system", true), "dark");
        assert_eq!(resolve_effective_theme("system", false), "light");
    }

    #[test]
    fn monitor_work_area_clamping_keeps_basket_visible() {
        let primary = WorkArea {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        // Off-screen negative coordinates clamp to work_left + margin
        assert_eq!(
            clamp_point_to_work_area((-500, -300), (148, 50), primary, 12),
            (12, 12)
        );
        // Off-screen bottom-right clamps neatly inside right/bottom work bounds
        assert_eq!(
            clamp_point_to_work_area((2500, 1400), (148, 50), primary, 12),
            (1920 - 148 - 12, 1040 - 50 - 12)
        );
        // Secondary monitor to the left (negative work area coordinates)
        let left_monitor = WorkArea {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1040,
        };
        assert_eq!(
            clamp_point_to_work_area((-900, 200), (148, 50), left_monitor, 12),
            (-900, 200)
        );
    }

    #[test]
    fn main_window_visibility_preserves_snapped_and_secondary_monitors() {
        let primary = WorkArea {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let secondary = WorkArea {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1040,
        };
        let monitors = [primary, secondary];

        // Top-left snapped main window at (0, 0) must never be repositioned
        assert!(!should_reposition_window_rect(
            WorkArea {
                left: 0,
                top: 0,
                right: 960,
                bottom: 1040,
            },
            &monitors
        ));
        // Secondary monitor window must stay put
        assert!(!should_reposition_window_rect(
            WorkArea {
                left: 2000,
                top: 100,
                right: 3000,
                bottom: 700,
            },
            &monitors
        ));
        // Completely off-screen window (e.g. disconnected monitor) must reposition
        assert!(should_reposition_window_rect(
            WorkArea {
                left: -4000,
                top: -4000,
                right: -3000,
                bottom: -3400,
            },
            &monitors
        ));
    }
}
