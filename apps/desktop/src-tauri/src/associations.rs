use std::path::Path;

use zing_ipc::TorrentAssociationStatus;

use crate::shell;

pub const PROGID: &str = "Zing.Torrent";
pub const SUBKEY_PROGID: &str = r"Software\Classes\Zing.Torrent";
pub const SUBKEY_PROGID_ICON: &str = r"Software\Classes\Zing.Torrent\DefaultIcon";
pub const SUBKEY_PROGID_CMD: &str = r"Software\Classes\Zing.Torrent\shell\open\command";
pub const SUBKEY_EXT_TORRENT: &str = r"Software\Classes\.torrent";
pub const SUBKEY_EXT_OPENWITH: &str = r"Software\Classes\.torrent\OpenWithProgids";
pub const SUBKEY_MAGNET: &str = r"Software\Classes\magnet";
pub const SUBKEY_MAGNET_ICON: &str = r"Software\Classes\magnet\DefaultIcon";
pub const SUBKEY_MAGNET_CMD: &str = r"Software\Classes\magnet\shell\open\command";
pub const BACKUP_VALUE_TORRENT: &str = "ZingBackup";
pub const BACKUP_VALUE_MAGNET_CMD: &str = "ZingBackupCmd";

/// Strips the Win32 `\\?\` extended-length path prefix (`\\?\UNC\...` -> `\\...`, `\\?\C:\...` -> `C:\...`)
/// so Windows Shell registry values remain valid for Explorer and `DefaultIcon`.
pub fn strip_win32_extended_prefix(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(unc_rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc_rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    }
}

/// Formats the Windows shell `open\command` string for opening `.torrent` / `magnet:` targets.
pub fn format_open_command(exe_path: &Path) -> String {
    format!("\"{}\" --open \"%1\"", strip_win32_extended_prefix(exe_path))
}

/// Formats the `DefaultIcon` registry value pointing to `zing-desktop.exe`.
pub fn format_default_icon(exe_path: &Path) -> String {
    format!("\"{}\",0", strip_win32_extended_prefix(exe_path))
}

/// Returns `true` when an existing Windows Registry command line targets Zing (`zing-desktop.exe`).
pub fn command_belongs_to_zing(command: &str) -> bool {
    command.to_ascii_lowercase().contains("zing-desktop.exe")
}

/// Computes `TorrentAssociationStatus` from queried Registry values cleanly.
pub fn evaluate_association_status(
    is_portable: bool,
    current_exe: String,
    torrent_ext_default: Option<String>,
    progid_cmd: Option<String>,
    magnet_url_protocol: Option<String>,
    magnet_cmd: Option<String>,
) -> TorrentAssociationStatus {
    let torrent_registered = torrent_ext_default
        .as_deref()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(PROGID))
        && progid_cmd
            .as_deref()
            .is_some_and(command_belongs_to_zing);

    let magnet_registered = magnet_url_protocol.is_some()
        && magnet_cmd
            .as_deref()
            .is_some_and(command_belongs_to_zing);

    let registered_command = if torrent_registered {
        progid_cmd.or(magnet_cmd)
    } else if magnet_registered {
        magnet_cmd
    } else {
        None
    };

    TorrentAssociationStatus {
        is_portable,
        torrent_registered,
        magnet_registered,
        registered_command,
        current_exe,
    }
}

/// Inspects current per-user (`HKCU\Software\Classes`) `.torrent` and `magnet:` associations.
pub fn get_status() -> TorrentAssociationStatus {
    let current_exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let is_portable = shell::is_portable_mode();

    let torrent_ext_default = read_hkcu_string(SUBKEY_EXT_TORRENT, None);
    let progid_cmd = read_hkcu_string(SUBKEY_PROGID_CMD, None);
    let magnet_url_protocol = read_hkcu_string(SUBKEY_MAGNET, Some("URL Protocol"));
    let magnet_cmd = read_hkcu_string(SUBKEY_MAGNET_CMD, None);

    evaluate_association_status(
        is_portable,
        current_exe,
        torrent_ext_default,
        progid_cmd,
        magnet_url_protocol,
        magnet_cmd,
    )
}

fn associations_disallowed_reason(is_portable: bool, is_msix: bool) -> Option<&'static str> {
    if is_portable {
        Some("File/protocol associations are disabled in Portable Mode to avoid modifying host Windows Registry keys.")
    } else if is_msix {
        Some("File/protocol associations for the Microsoft Store edition are managed by Windows.")
    } else {
        None
    }
}

/// Explicitly registers opt-in per-user (`HKCU\Software\Classes`) `.torrent` file and `magnet:`
/// URI handlers pointing to the current `zing-desktop.exe` binary.
pub fn register() -> Result<TorrentAssociationStatus, String> {
    if let Some(reason) =
        associations_disallowed_reason(shell::is_portable_mode(), shell::is_msix_packaged())
    {
        return Err(reason.to_string());
    }
    let exe = std::env::current_exe()
        .map_err(|e| format!("failed to locate current desktop executable: {e}"))?;
    let cmd = format_open_command(&exe);
    let icon = format_default_icon(&exe);

    // 1. Register `Zing.Torrent` ProgID.
    write_hkcu_string(SUBKEY_PROGID, None, "BitTorrent File")?;
    write_hkcu_string(SUBKEY_PROGID_ICON, None, &icon)?;
    write_hkcu_string(SUBKEY_PROGID_CMD, None, &cmd)?;

    // 2. Associate `.torrent` extension cleanly, backing up any prior non-Zing ProgID.
    if let Some(prev) = read_hkcu_string(SUBKEY_EXT_TORRENT, None) {
        let trimmed = prev.trim();
        if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case(PROGID) {
            write_hkcu_string(SUBKEY_EXT_TORRENT, Some(BACKUP_VALUE_TORRENT), trimmed)?;
        }
    }
    write_hkcu_string(SUBKEY_EXT_TORRENT, None, PROGID)?;
    write_hkcu_string(SUBKEY_EXT_OPENWITH, Some(PROGID), "")?;

    // 3. Associate `magnet:` protocol cleanly, backing up any prior third-party command.
    if let Some(prev_cmd) = read_hkcu_string(SUBKEY_MAGNET_CMD, None) {
        let trimmed = prev_cmd.trim();
        if !trimmed.is_empty() && !command_belongs_to_zing(trimmed) {
            write_hkcu_string(SUBKEY_MAGNET, Some(BACKUP_VALUE_MAGNET_CMD), trimmed)?;
        }
    }
    write_hkcu_string(SUBKEY_MAGNET, None, "URL:Magnet Protocol")?;
    write_hkcu_string(SUBKEY_MAGNET, Some("URL Protocol"), "")?;
    write_hkcu_string(SUBKEY_MAGNET_ICON, None, &icon)?;
    write_hkcu_string(SUBKEY_MAGNET_CMD, None, &cmd)?;

    notify_shell_assoc_changed();
    Ok(get_status())
}

/// Removes Zing's per-user `.torrent` and `magnet:` registrations without clobbering third-party handlers.
pub fn unregister() -> Result<TorrentAssociationStatus, String> {
    if let Some(reason) =
        associations_disallowed_reason(shell::is_portable_mode(), shell::is_msix_packaged())
    {
        return Err(reason.to_string());
    }
    // 1. Restore or clear `.torrent` default if currently owned by Zing.
    if read_hkcu_string(SUBKEY_EXT_TORRENT, None)
        .as_deref()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(PROGID))
    {
        if let Some(backup) = read_hkcu_string(SUBKEY_EXT_TORRENT, Some(BACKUP_VALUE_TORRENT)) {
            let trimmed = backup.trim();
            if !trimmed.is_empty() {
                let _ = write_hkcu_string(SUBKEY_EXT_TORRENT, None, trimmed);
            } else {
                let _ = delete_hkcu_value(SUBKEY_EXT_TORRENT, None);
            }
            let _ = delete_hkcu_value(SUBKEY_EXT_TORRENT, Some(BACKUP_VALUE_TORRENT));
        } else {
            let _ = delete_hkcu_value(SUBKEY_EXT_TORRENT, None);
        }
    }
    let _ = delete_hkcu_value(SUBKEY_EXT_OPENWITH, Some(PROGID));
    let _ = delete_hkcu_empty_key(SUBKEY_EXT_OPENWITH);
    let _ = delete_hkcu_empty_key(SUBKEY_EXT_TORRENT);

    // 2. Remove `Zing.Torrent` ProgID subtree.
    for key in [
        SUBKEY_PROGID_CMD,
        r"Software\Classes\Zing.Torrent\shell\open",
        r"Software\Classes\Zing.Torrent\shell",
        SUBKEY_PROGID_ICON,
        SUBKEY_PROGID,
    ] {
        let _ = delete_hkcu_empty_key(key);
    }

    // 3. Remove or restore `magnet:` only if currently pointing to `zing-desktop.exe`.
    if read_hkcu_string(SUBKEY_MAGNET_CMD, None)
        .as_deref()
        .is_some_and(command_belongs_to_zing)
    {
        let restored_prev = if let Some(prev_cmd) =
            read_hkcu_string(SUBKEY_MAGNET, Some(BACKUP_VALUE_MAGNET_CMD))
        {
            let _ = delete_hkcu_value(SUBKEY_MAGNET, Some(BACKUP_VALUE_MAGNET_CMD));
            let trimmed = prev_cmd.trim();
            if !trimmed.is_empty() {
                let _ = write_hkcu_string(SUBKEY_MAGNET_CMD, None, trimmed);
                true
            } else {
                false
            }
        } else {
            false
        };
        if !restored_prev {
            for key in [
                SUBKEY_MAGNET_CMD,
                r"Software\Classes\magnet\shell\open",
                r"Software\Classes\magnet\shell",
                SUBKEY_MAGNET_ICON,
                SUBKEY_MAGNET,
            ] {
                let _ = delete_hkcu_empty_key(key);
            }
        }
    }

    notify_shell_assoc_changed();
    Ok(get_status())
}

fn notify_shell_assoc_changed() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
        // SAFETY: Standard Win32 notification that file/protocol associations changed.
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED as i32,
                SHCNF_IDLIST,
                std::ptr::null(),
                std::ptr::null(),
            );
        }
    }
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[cfg(windows)]
fn write_hkcu_string(subkey: &str, value_name: Option<&str>, value: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegSetValueExW,
    };

    let subkey_w = to_wide_null(subkey);
    let name_w = value_name.map(to_wide_null);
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

        let name_ptr = name_w
            .as_ref()
            .map_or(std::ptr::null(), |w| w.as_ptr());
        let byte_len = (value_w.len() * std::mem::size_of::<u16>()) as u32;
        let rc2 = RegSetValueExW(
            hkey,
            name_ptr,
            0,
            REG_SZ,
            value_w.as_ptr().cast(),
            byte_len,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            return Err(format!(
                "RegSetValueExW failed for HKCU\\{subkey}: Win32 error {rc2}"
            ));
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn write_hkcu_string(_subkey: &str, _value_name: Option<&str>, _value: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn read_hkcu_string(subkey: &str, value_name: Option<&str>) -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    let subkey_w = to_wide_null(subkey);
    let name_w = value_name.map(to_wide_null);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Standard two-step Registry string query with null-terminated UTF-16 strings.
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }
        let name_ptr = name_w
            .as_ref()
            .map_or(std::ptr::null(), |w| w.as_ptr());
        let mut bytes_needed: u32 = 0;
        let mut kind: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            name_ptr,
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
            name_ptr,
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
fn read_hkcu_string(_subkey: &str, _value_name: Option<&str>) -> Option<String> {
    None
}

#[cfg(windows)]
fn delete_hkcu_value(subkey: &str, value_name: Option<&str>) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
    };

    let subkey_w = to_wide_null(subkey);
    let name_w = value_name.map(to_wide_null);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Null-terminated UTF-16 subkey/value name; HKEY closed before returning.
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
        let name_ptr = name_w
            .as_ref()
            .map_or(std::ptr::null(), |w| w.as_ptr());
        let _ = RegDeleteValueW(hkey, name_ptr);
        RegCloseKey(hkey);
    }
    Ok(())
}

#[cfg(not(windows))]
fn delete_hkcu_value(_subkey: &str, _value_name: Option<&str>) -> Result<(), String> {
    Ok(())
}

#[cfg(windows)]
fn delete_hkcu_empty_key(subkey: &str) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteKeyW};
    let subkey_w = to_wide_null(subkey);
    // SAFETY: Null-terminated UTF-16 subkey under HKCU.
    unsafe {
        let _ = RegDeleteKeyW(HKEY_CURRENT_USER, subkey_w.as_ptr());
    }
    Ok(())
}

#[cfg(not(windows))]
fn delete_hkcu_empty_key(_subkey: &str) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn formats_registry_commands_icons_and_ownership_checks() {
        let exe = PathBuf::from(r"C:\Program Files\Zing\zing-desktop.exe");
        assert_eq!(
            format_open_command(&exe),
            r#""C:\Program Files\Zing\zing-desktop.exe" --open "%1""#
        );
        assert_eq!(
            format_default_icon(&exe),
            r#""C:\Program Files\Zing\zing-desktop.exe",0"#
        );

        let ext_exe = PathBuf::from(r"\\?\C:\Program Files\Zing\zing-desktop.exe");
        assert_eq!(
            format_open_command(&ext_exe),
            r#""C:\Program Files\Zing\zing-desktop.exe" --open "%1""#
        );
        assert_eq!(
            format_default_icon(&ext_exe),
            r#""C:\Program Files\Zing\zing-desktop.exe",0"#
        );

        assert!(command_belongs_to_zing(
            r#""C:\Portable\Zing\Zing-Desktop.EXE" --open "%1""#
        ));
        assert!(!command_belongs_to_zing(
            r#""C:\Program Files\qBittorrent\qbittorrent.exe" "%1""#
        ));
    }

    #[test]
    fn evaluates_association_status_and_portable_detection() {
        let status = evaluate_association_status(
            true,
            r"D:\ZingPortable\zing-desktop.exe".to_string(),
            Some("Zing.Torrent".to_string()),
            Some(r#""D:\ZingPortable\zing-desktop.exe" --open "%1""#.to_string()),
            Some(String::new()),
            Some(r#""C:\OtherClient\client.exe" "%1""#.to_string()),
        );
        assert!(status.is_portable);
        assert!(status.torrent_registered);
        assert!(!status.magnet_registered);
        assert_eq!(
            status.registered_command.as_deref(),
            Some(r#""D:\ZingPortable\zing-desktop.exe" --open "%1""#)
        );
    }

    #[test]
    fn portable_and_msix_modes_disallow_association_registry_writes() {
        assert!(associations_disallowed_reason(false, false).is_none());
        assert!(associations_disallowed_reason(true, false).is_some());
        assert!(associations_disallowed_reason(false, true).is_some());
    }
}
