use std::path::{Path, PathBuf};

/// Rejects UNC / network share paths (`\\host\share`, `//host/share`, `\\?\UNC\...`) so shell
/// open/reveal operations cannot trigger remote SMB/NTLM authentication or remote execution.
pub fn reject_unc_path(path: &Path) -> Result<(), String> {
    let raw = path.to_string_lossy();
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with(r"\\?\unc\")
        || (raw.starts_with(r"\\") && !raw.starts_with(r"\\?\"))
        || raw.starts_with("//")
    {
        return Err("UNC network paths are not permitted for shell open/reveal".to_string());
    }
    Ok(())
}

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

/// Returns `true` when running inside a Windows MSIX / Microsoft Store package.
pub fn is_msix_packaged() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
        use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;

        let mut len: u32 = 0;
        // SAFETY: Passing a zero-length buffer queries whether the current process has a package identity.
        let rc = unsafe { GetCurrentPackageFullName(&mut len, std::ptr::null_mut()) };
        rc == ERROR_INSUFFICIENT_BUFFER || rc == ERROR_SUCCESS
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Returns `true` when the desktop binary is running in portable mode (`portable.marker`
/// present next to the executable).
pub fn is_portable_mode() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().and_then(resolve_portable_data_dir))
        .is_some()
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

/// Opens Windows Explorer and highlights the exact downloaded file (or opens its parent folder)
/// using Win32 `SHOpenFolderAndSelectItems` (never spawning `explorer.exe /select,...`, which
/// misparses paths containing commas).
pub fn reveal_in_explorer(path: &Path) -> Result<(), String> {
    reject_unc_path(path)?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize,
        };
        use windows_sys::Win32::UI::Shell::{
            ILCreateFromPathW, ILFree, SHOpenFolderAndSelectItems, ShellExecuteW,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        if path.is_file() {
            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            // SAFETY: `wide` is NUL-terminated UTF-16; `ILCreateFromPathW` returns an owned PIDL
            // freed via `ILFree`; `CoUninitialize` is called only if `CoInitializeEx` succeeded.
            unsafe {
                let hr_init = CoInitializeEx(
                    std::ptr::null(),
                    (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
                );
                let should_uninit = hr_init >= 0;

                let pidl = ILCreateFromPathW(wide.as_ptr());
                if pidl.is_null() {
                    if should_uninit {
                        CoUninitialize();
                    }
                    return Err(format!(
                        "failed to resolve Explorer item for {}",
                        path.display()
                    ));
                }
                let hr = SHOpenFolderAndSelectItems(pidl, 0, std::ptr::null(), 0);
                ILFree(pidl);
                if should_uninit {
                    CoUninitialize();
                }
                if hr < 0 {
                    return Err(format!(
                        "SHOpenFolderAndSelectItems failed (HRESULT 0x{:08X})",
                        hr as u32
                    ));
                }
            }
            return Ok(());
        }

        let target_dir = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        reject_unc_path(target_dir)?;
        if !target_dir.exists() {
            return Err(format!("folder does not exist: {}", target_dir.display()));
        }

        let operation: Vec<u16> = "explore\0".encode_utf16().collect();
        let target: Vec<u16> = target_dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `operation` and `target` are NUL-terminated UTF-16 slices live for the call.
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
                "failed to open folder in Explorer (code {})",
                rc as isize
            ));
        }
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
    reject_unc_path(path)?;
    if !path.is_file() {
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
