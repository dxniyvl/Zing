use std::path::Path;

use crate::shell;

pub const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const STARTUP_APPROVED_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
pub const AUTOSTART_VALUE_NAME: &str = "Zing";

#[cfg(windows)]
const STARTUP_APPROVED_ENABLED_BYTES: [u8; 12] = [
    0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Current Windows per-user startup (`HKCU\...\Run`) registration status.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AutostartStatus {
    pub supported: bool,
    pub registered: bool,
    pub matches_current_exe: bool,
    pub disabled_by_task_manager: bool,
    pub command: Option<String>,
}

/// Strips any Windows verbatim `\\?\` prefix so `HKCU\...\Run` stores a standard path Explorer
/// can invoke directly (preserving UNC paths unchanged if ever encountered).
pub fn normalize_exe_path(exe_path: &Path) -> String {
    let raw = exe_path.to_string_lossy();
    if let Some(stripped) = raw.strip_prefix(r"\\?\")
        && !stripped.to_ascii_uppercase().starts_with("UNC\\")
    {
        return stripped.to_string();
    }
    raw.into_owned()
}

/// Formats the quoted Windows `HKCU\...\Run` command line launching Zing silently into the tray.
/// Always quotes the executable path so install paths containing spaces (e.g. `F:\Zing 2\Zing\zing-desktop.exe`
/// or `C:\Program Files\Zing\zing-desktop.exe`) execute reliably on Windows logon.
pub fn format_run_command(exe_path: &Path) -> String {
    format!("\"{}\" --background", normalize_exe_path(exe_path))
}

/// Returns `true` when a Windows `Explorer\StartupApproved\Run` binary blob indicates the user
/// disabled the startup entry in Task Manager / Windows Settings.
pub fn is_startup_approved_disabled(bytes: &[u8]) -> bool {
    if bytes.len() < 12 {
        return false;
    }
    let enabled_flag = matches!(bytes[0], 0x02 | 0x06);
    let zero_timestamp = bytes[4..12].iter().all(|&b| b == 0);
    !(enabled_flag && zero_timestamp)
}

fn autostart_disallowed_reason(is_msix: bool, is_portable: bool) -> Option<&'static str> {
    if is_msix {
        Some("Startup for the Microsoft Store edition is managed in Windows Settings -> Apps -> Startup.")
    } else if is_portable {
        Some("Autostart is disabled in Portable Mode to avoid modifying host Windows Registry keys.")
    } else {
        None
    }
}

/// Inspects `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\Zing` and Task Manager's
/// `StartupApproved\Run\Zing` override state.
pub fn get_status() -> AutostartStatus {
    if autostart_disallowed_reason(shell::is_msix_packaged(), shell::is_portable_mode()).is_some() {
        return AutostartStatus {
            supported: false,
            registered: false,
            matches_current_exe: false,
            disabled_by_task_manager: false,
            command: None,
        };
    }

    let expected_cmd = std::env::current_exe().ok().map(|p| format_run_command(&p));
    let existing_cmd = read_hkcu_string(RUN_SUBKEY, AUTOSTART_VALUE_NAME);
    let registered = existing_cmd.as_deref().is_some_and(|s| !s.trim().is_empty());
    let matches_current_exe = match (existing_cmd.as_deref(), expected_cmd.as_deref()) {
        (Some(cur), Some(exp)) => cur.trim().eq_ignore_ascii_case(exp.trim()),
        _ => false,
    };
    let disabled_by_task_manager = read_hkcu_bytes(STARTUP_APPROVED_SUBKEY, AUTOSTART_VALUE_NAME)
        .as_deref()
        .is_some_and(is_startup_approved_disabled);

    AutostartStatus {
        supported: cfg!(windows),
        registered,
        matches_current_exe,
        disabled_by_task_manager,
        command: existing_cmd,
    }
}

/// Explicitly enables or disables Zing's per-user Windows logon startup entry.
/// When enabling, writes a properly quoted `HKCU\...\Run\Zing` command and resets any prior
/// Task Manager `StartupApproved\Run` disable override.
pub fn set_enabled(enabled: bool) -> Result<AutostartStatus, String> {
    if let Some(reason) =
        autostart_disallowed_reason(shell::is_msix_packaged(), shell::is_portable_mode())
    {
        return Err(reason.to_string());
    }

    #[cfg(windows)]
    {
        if enabled {
            let exe = std::env::current_exe()
                .map_err(|e| format!("failed to locate current desktop executable: {e}"))?;
            let cmd = format_run_command(&exe);
            write_hkcu_string(RUN_SUBKEY, AUTOSTART_VALUE_NAME, &cmd)?;
            // Best-effort clear of any Task Manager disable flag when the user explicitly turns
            // startup ON in Zing Settings.
            let _ = write_hkcu_bytes_if_key_exists(
                STARTUP_APPROVED_SUBKEY,
                AUTOSTART_VALUE_NAME,
                &STARTUP_APPROVED_ENABLED_BYTES,
            );
        } else {
            delete_hkcu_value(RUN_SUBKEY, AUTOSTART_VALUE_NAME)?;
        }
    }

    #[cfg(not(windows))]
    {
        let _ = enabled;
    }

    Ok(get_status())
}

/// Self-heals `HKCU\...\Run\Zing` at app startup when `launch_on_startup == true` in SQLite,
/// repairing missing keys (e.g. after reinstall preserving `state.db`), unquoted legacy entries,
/// or stale paths after moving Zing to a new folder — without overriding an explicit Task Manager
/// disable in `StartupApproved\Run`.
pub fn reconcile_on_boot(setting_enabled: bool) {
    if !setting_enabled
        || autostart_disallowed_reason(shell::is_msix_packaged(), shell::is_portable_mode()).is_some()
    {
        return;
    }

    #[cfg(windows)]
    {
        let status = get_status();
        if status.registered && status.matches_current_exe {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let cmd = format_run_command(&exe);
        if let Err(err) = write_hkcu_string(RUN_SUBKEY, AUTOSTART_VALUE_NAME, &cmd) {
            tracing::warn!("failed to reconcile Windows startup registry entry: {err}");
        } else {
            tracing::info!("reconciled Windows startup registry entry -> {cmd}");
        }
    }
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn write_hkcu_string(subkey: &str, value_name: &str, value: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegSetValueExW,
    };

    let subkey_w = to_wide_null(subkey);
    let name_w = to_wide_null(value_name);
    let value_w = to_wide_null(value);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Null-terminated UTF-16 slices; opened HKEY is closed before returning.
    unsafe {
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        );
        if rc != 0 {
            return Err(format!(
                "RegCreateKeyExW failed for HKCU\\{subkey}: Win32 error {rc}"
            ));
        }

        let byte_len = (value_w.len() * std::mem::size_of::<u16>()) as u32;
        let rc2 = RegSetValueExW(
            hkey,
            name_w.as_ptr(),
            0,
            REG_SZ,
            value_w.as_ptr().cast(),
            byte_len,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            return Err(format!(
                "RegSetValueExW failed for HKCU\\{subkey}\\{value_name}: Win32 error {rc2}"
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn write_hkcu_bytes_if_key_exists(
    subkey: &str,
    value_name: &str,
    data: &[u8],
) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_BINARY, RegCloseKey, RegOpenKeyExW,
        RegSetValueExW,
    };

    let subkey_w = to_wide_null(subkey);
    let name_w = to_wide_null(value_name);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Null-terminated UTF-16 strings and valid byte slice; HKEY closed before returning.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        ) != 0
        {
            return Ok(());
        }
        let rc = RegSetValueExW(
            hkey,
            name_w.as_ptr(),
            0,
            REG_BINARY,
            data.as_ptr(),
            data.len() as u32,
        );
        RegCloseKey(hkey);
        if rc != 0 {
            return Err(format!(
                "RegSetValueExW failed for HKCU\\{subkey}\\{value_name}: Win32 error {rc}"
            ));
        }
    }
    Ok(())
}

#[cfg(windows)]
fn read_hkcu_string(subkey: &str, value_name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    let subkey_w = to_wide_null(subkey);
    let name_w = to_wide_null(value_name);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Standard two-step Registry string query with null-terminated UTF-16 strings.
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }
        let mut bytes_needed: u32 = 0;
        let mut kind: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            std::ptr::null_mut(),
            &mut bytes_needed,
        );
        if rc != 0 || (kind != REG_SZ && kind != REG_EXPAND_SZ) {
            RegCloseKey(hkey);
            return None;
        }
        if bytes_needed == 0 {
            RegCloseKey(hkey);
            return Some(String::new());
        }
        let mut buf = vec![0u16; (bytes_needed as usize).div_ceil(2)];
        let rc2 = RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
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

#[cfg(not(windows))]
fn read_hkcu_string(_subkey: &str, _value_name: &str) -> Option<String> {
    None
}

#[cfg(windows)]
fn read_hkcu_bytes(subkey: &str, value_name: &str) -> Option<Vec<u8>> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_BINARY, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };

    let subkey_w = to_wide_null(subkey);
    let name_w = to_wide_null(value_name);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Standard two-step Registry binary query; HKEY closed before returning.
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }
        let mut bytes_needed: u32 = 0;
        let mut kind: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            std::ptr::null_mut(),
            &mut bytes_needed,
        );
        if rc != 0 || kind != REG_BINARY || bytes_needed == 0 || bytes_needed > 256 {
            RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u8; bytes_needed as usize];
        let rc2 = RegQueryValueExW(
            hkey,
            name_w.as_ptr(),
            std::ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr(),
            &mut bytes_needed,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            return None;
        }
        buf.truncate(bytes_needed as usize);
        Some(buf)
    }
}

#[cfg(not(windows))]
fn read_hkcu_bytes(_subkey: &str, _value_name: &str) -> Option<Vec<u8>> {
    None
}

#[cfg(windows)]
fn delete_hkcu_value(subkey: &str, value_name: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
    };

    let subkey_w = to_wide_null(subkey);
    let name_w = to_wide_null(value_name);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Null-terminated UTF-16 strings; HKEY closed before returning.
    unsafe {
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        ) != 0
        {
            return Ok(());
        }
        let _ = RegDeleteValueW(hkey, name_w.as_ptr());
        RegCloseKey(hkey);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_quoted_run_command_for_paths_with_spaces_and_strips_verbatim_prefix() {
        let with_spaces = Path::new(r"F:\Zing 2\Zing\zing-desktop.exe");
        assert_eq!(
            format_run_command(with_spaces),
            r#""F:\Zing 2\Zing\zing-desktop.exe" --background"#
        );

        let verbatim = Path::new(r"\\?\C:\Program Files\Zing\zing-desktop.exe");
        assert_eq!(
            format_run_command(verbatim),
            r#""C:\Program Files\Zing\zing-desktop.exe" --background"#
        );
    }

    #[test]
    fn detects_task_manager_startup_approved_override() {
        let enabled = [0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let enabled_alt = [0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let disabled = [0x03, 0, 0, 0, 0x10, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x01];
        let disabled_zero_ts = [0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

        assert!(!is_startup_approved_disabled(&enabled));
        assert!(!is_startup_approved_disabled(&enabled_alt));
        assert!(is_startup_approved_disabled(&disabled));
        assert!(is_startup_approved_disabled(&disabled_zero_ts));
        assert!(!is_startup_approved_disabled(&[0x03, 0]));
    }

    #[test]
    fn portable_and_msix_modes_disallow_hkcu_autostart_writes() {
        assert!(autostart_disallowed_reason(false, false).is_none());
        assert!(autostart_disallowed_reason(true, false).is_some());
        assert!(autostart_disallowed_reason(false, true).is_some());
    }
}
