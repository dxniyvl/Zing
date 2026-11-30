use std::path::{Path, PathBuf};
use std::process::Command;

/// Resolves the active data directory using the following precedence:
/// 1. `ZING_DATA_DIR` environment variable (isolated test / custom installs)
/// 2. Portable mode: `<exe_dir>\data` when a `portable.marker` file exists alongside `zing-desktop.exe`
/// 3. Standard Windows user install: `%LOCALAPPDATA%\Zing`
pub fn resolve_data_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("ZING_DATA_DIR") {
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(exe_dir) = exe.parent()
        && let Some(portable) = resolve_portable_data_dir(exe_dir)
    {
        return portable;
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local_app_data).join("Zing");
    }
    std::env::temp_dir().join("Zing")
}

/// Returns `Some(exe_dir.join("data"))` when `portable.marker` is present next to the executable.
pub fn resolve_portable_data_dir(exe_dir: &Path) -> Option<PathBuf> {
    if exe_dir.join("portable.marker").exists() {
        Some(exe_dir.join("data"))
    } else {
        None
    }
}

/// Resolves the user's default Downloads folder (`%USERPROFILE%\Downloads`).
pub fn resolve_default_downloads_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let candidate = PathBuf::from(profile).join("Downloads");
        if candidate.exists() {
            return candidate;
        }
    }
    resolve_data_dir().join("Downloads")
}

/// Opens Windows Explorer and highlights the exact downloaded file (or opens its parent folder).
pub fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        if path.is_file() {
            let arg = format!("/select,{}", path.display());
            Command::new("explorer.exe")
                .arg(arg)
                .spawn()
                .map_err(|e| format!("failed to launch Explorer: {e}"))?;
            return Ok(());
        }
        let target_dir = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        if !target_dir.exists() {
            return Err(format!("folder does not exist: {}", target_dir.display()));
        }
        Command::new("explorer.exe")
            .arg(target_dir)
            .spawn()
            .map_err(|e| format!("failed to open folder in Explorer: {e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("reveal_in_explorer is only supported on Windows".to_string())
    }
}

/// Opens a completed downloaded file with its associated default Windows application using
/// direct Win32 `ShellExecuteW` (never spawning `cmd.exe`, eliminating shell metacharacter risks).
pub fn open_downloaded_file(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err(format!("file does not exist: {}", path.display()));
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        let target: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: `operation` and `target` are NUL-terminated UTF-16 slices live for the entire
        // synchronous `ShellExecuteW` call.
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if (rc as isize) <= 32 {
            return Err(format!(
                "failed to open file via ShellExecuteW (code {})",
                rc as isize
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err("open_downloaded_file is only supported on Windows".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_marker_selects_local_data_directory() {
        let base = std::env::temp_dir().join(format!("zing_portable_test_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&base).expect("create temp dir");
        assert_eq!(resolve_portable_data_dir(&base), None);

        std::fs::write(base.join("portable.marker"), b"portable").expect("write marker");
        assert_eq!(resolve_portable_data_dir(&base), Some(base.join("data")));

        let _ = std::fs::remove_dir_all(&base);
    }
}
