use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::CoreError;

const HASH_BUF_SIZE: usize = 256 * 1024;
/// Windows legacy MAX_PATH threshold (260 chars minus room for `.zingpart` and null terminator).
pub const WINDOWS_EXTENDED_PATH_THRESHOLD: usize = 240;

/// Converts long Windows paths (`>= 240` UTF-16 code units once resolved) into extended-length
/// `\\?\` (or `\\?\UNC\`) paths using `std::path::absolute` + WTF-16 encoding so Win32 file APIs
/// handle long relative paths, drive-relative paths (`C:foo`), and unpaired surrogates cleanly.
pub fn to_windows_extended_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let raw_wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        let prefix_ext_disk: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
        let prefix_dev: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16];
        if raw_wide.starts_with(&prefix_ext_disk) || raw_wide.starts_with(&prefix_dev) {
            return path.to_path_buf();
        }

        let Ok(abs_raw) = std::path::absolute(path) else {
            return path.to_path_buf();
        };
        let mut abs = PathBuf::new();
        for comp in abs_raw.components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    abs.pop();
                }
                other => abs.push(other.as_os_str()),
            }
        }
        let abs_wide: Vec<u16> = abs.as_os_str().encode_wide().collect();
        if abs_wide.len() < WINDOWS_EXTENDED_PATH_THRESHOLD {
            return path.to_path_buf();
        }
        if abs_wide.starts_with(&prefix_ext_disk) || abs_wide.starts_with(&prefix_dev) {
            return abs;
        }
        let prefix_unc: [u16; 2] = [b'\\' as u16, b'\\' as u16];
        if abs_wide.starts_with(&prefix_unc) {
            let mut ext: Vec<u16> = OsString::from(r"\\?\UNC\").encode_wide().collect();
            ext.extend_from_slice(&abs_wide[2..]);
            PathBuf::from(OsString::from_wide(&ext))
        } else {
            let mut ext: Vec<u16> = OsString::from(r"\\?\").encode_wide().collect();
            ext.extend_from_slice(&abs_wide);
            PathBuf::from(OsString::from_wide(&ext))
        }
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// Writes `data` to `path`, creating parent directories and transparently supporting Windows
/// extended-length (`> 260` char) paths.
pub fn write_bytes_to_path(path: &Path, data: &[u8]) -> Result<(), CoreError> {
    let eff = to_windows_extended_path(path);
    if let Some(parent) = eff.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&eff, data)?;
    Ok(())
}

/// Computes the `.zingpart` path for a given final file path.
pub fn part_path_for(final_path: &Path) -> PathBuf {
    let mut os = final_path.as_os_str().to_os_string();
    os.push(".zingpart");
    PathBuf::from(os)
}

/// Applies Windows `FILE_FLAG_OVERLAPPED` so concurrent segment workers perform parallel
/// positioned I/O without acquiring the kernel's per-file synchronous lock.
pub(crate) fn apply_windows_overlapped_flag(opts: &mut OpenOptions) {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;
        opts.custom_flags(FILE_FLAG_OVERLAPPED);
    }
    #[cfg(not(windows))]
    {
        let _ = opts;
    }
}

const EXFAT_SET_LEN_GUARD_BYTES: u64 = 64 * 1024 * 1024;

/// Applies NTFS sparse mode and logical EOF pre-allocation to an already-opened `.zingpart` handle.
pub fn configure_part_file(
    file: File,
    total_bytes: Option<u64>,
    resume: bool,
) -> Result<File, CoreError> {
    #[cfg(windows)]
    let sparse_ok = try_mark_sparse(&file);
    #[cfg(not(windows))]
    let sparse_ok = true;

    if let Some(len) = total_bytes {
        let current_len = file.metadata()?.len();
        if (!resume || current_len != len)
            && (sparse_ok || len <= EXFAT_SET_LEN_GUARD_BYTES || current_len > len)
        {
            file.set_len(len)?;
        }
    }

    Ok(file)
}

/// Opens or creates the `.zingpart` file, enabling NTFS sparse mode when supported
/// and pre-allocating `total_bytes` on fresh downloads.
pub fn prepare_part_file(
    part_path: &Path,
    total_bytes: Option<u64>,
    resume: bool,
) -> Result<File, CoreError> {
    let eff_path = to_windows_extended_path(part_path);
    if let Some(parent) = eff_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(true)
        .create(true)
        .truncate(!resume);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_SHARE_READ (0x1): allow read-only inspection while blocking concurrent writers.
        opts.share_mode(0x0000_0001);
    }
    apply_windows_overlapped_flag(&mut opts);
    let file = opts.open(&eff_path).map_err(|e| {
        if e.raw_os_error() == Some(32) {
            CoreError::FileConflict {
                path: part_path.display().to_string(),
            }
        } else {
            CoreError::Io(e)
        }
    })?;

    configure_part_file(file, total_bytes, resume)
}

#[cfg(windows)]
struct OverlappedEvent(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for OverlappedEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` was created by `CreateEventW` and is owned exclusively by this wrapper.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn with_overlapped_event<F, R>(
    event: windows_sys::Win32::Foundation::HANDLE,
    offset: u64,
    f: F,
) -> std::io::Result<R>
where
    F: FnOnce(&mut windows_sys::Win32::System::IO::OVERLAPPED) -> std::io::Result<R>,
{
    use windows_sys::Win32::System::IO::OVERLAPPED;
    use windows_sys::Win32::System::Threading::ResetEvent;

    if event.is_null() {
        let err = std::io::Error::last_os_error();
        return Err(if err.raw_os_error().unwrap_or(0) != 0 {
            err
        } else {
            std::io::Error::other("Win32 CreateEventW returned null overlapped event handle")
        });
    }
    // SAFETY: `event` is a valid manual-reset event handle owned by this thread.
    unsafe {
        if ResetEvent(event) == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    // SAFETY: Zero-initializing `OVERLAPPED` is valid for Win32 overlapped I/O.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.Anonymous.Anonymous.Offset = offset as u32;
    ov.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
    ov.hEvent = event;
    f(&mut ov)
}

#[cfg(windows)]
fn with_thread_local_overlapped<F, R>(offset: u64, f: F) -> std::io::Result<R>
where
    F: FnOnce(&mut windows_sys::Win32::System::IO::OVERLAPPED) -> std::io::Result<R>,
{
    use windows_sys::Win32::System::Threading::CreateEventW;

    std::thread_local! {
        static THREAD_OV_EVENT: std::cell::RefCell<OverlappedEvent> = std::cell::RefCell::new(OverlappedEvent({
            // SAFETY: Creating an unnamed manual-reset initially-unsignaled Win32 event is FFI-safe.
            unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) }
        }));
    }

    THREAD_OV_EVENT.with(|cell| {
        let mut ev = cell.borrow_mut();
        if ev.0.is_null() {
            // SAFETY: Retry event creation if an earlier transient handle exhaustion failed.
            ev.0 = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        }
        with_overlapped_event(ev.0, offset, f)
    })
}

#[cfg(windows)]
fn set_sparse_state(file: &File, enable: bool) -> bool {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, GetLastError, HANDLE};
    use windows_sys::Win32::System::IO::{DeviceIoControl, GetOverlappedResult};

    // Standard WinIoCtl value: CTL_CODE(FILE_DEVICE_FILE_SYSTEM, 49, METHOD_BUFFERED, FILE_SPECIAL_ACCESS)
    const FSCTL_SET_SPARSE: u32 = 0x0009_00C4;
    #[repr(C)]
    struct FileSetSparseBuffer {
        set_sparse: u8,
    }

    let buf = FileSetSparseBuffer {
        set_sparse: u8::from(enable),
    };
    let mut bytes_returned: u32 = 0;

    with_thread_local_overlapped(0, |ov| {
        // SAFETY: `file.as_raw_handle()` is valid, `buf` is POD for `FSCTL_SET_SPARSE`, and
        // passing `OVERLAPPED` supports both synchronous and `FILE_FLAG_OVERLAPPED` handles.
        unsafe {
            let ok = DeviceIoControl(
                file.as_raw_handle() as HANDLE,
                FSCTL_SET_SPARSE,
                (&buf as *const FileSetSparseBuffer).cast(),
                std::mem::size_of::<FileSetSparseBuffer>() as u32,
                std::ptr::null_mut(),
                0,
                &mut bytes_returned,
                ov,
            );
            if ok != 0 {
                return Ok(true);
            }
            if GetLastError() == ERROR_IO_PENDING {
                return Ok(GetOverlappedResult(
                    file.as_raw_handle() as HANDLE,
                    ov,
                    &mut bytes_returned,
                    1,
                ) != 0);
            }
            Ok(false)
        }
    })
    .unwrap_or(false)
}

#[cfg(windows)]
fn try_mark_sparse(file: &File) -> bool {
    set_sparse_state(file, true)
}

/// Clears the NTFS sparse file attribute once all byte ranges have been written cleanly.
pub fn clear_sparse_flag(file: &File) {
    #[cfg(windows)]
    {
        let _ = set_sparse_state(file, false);
    }
    #[cfg(not(windows))]
    {
        let _ = file;
    }
}

/// Writes the entire slice at `offset` using positional I/O (safe across concurrent segment workers).
pub fn write_all_at(file: &File, mut offset: u64, mut data: &[u8]) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, GetLastError, HANDLE};
        use windows_sys::Win32::Storage::FileSystem::WriteFile;
        use windows_sys::Win32::System::IO::GetOverlappedResult;

        let handle = file.as_raw_handle() as HANDLE;
        while !data.is_empty() {
            let chunk_len = data.len().min(u32::MAX as usize) as u32;
            let mut written: u32 = 0;
            let written_bytes: u32 = with_thread_local_overlapped(offset, |ov| {
                // SAFETY: `handle` is open and `data` remains valid until synchronous or overlapped completion.
                unsafe {
                    let ok = WriteFile(
                        handle,
                        data.as_ptr(),
                        chunk_len,
                        &mut written,
                        ov,
                    );
                    if ok != 0 {
                        Ok(written)
                    } else {
                        let err = GetLastError();
                        if err == ERROR_IO_PENDING {
                            let wait_ok = GetOverlappedResult(handle, ov, &mut written, 1);
                            if wait_ok != 0 {
                                Ok(written)
                            } else {
                                Err(std::io::Error::last_os_error())
                            }
                        } else {
                            Err(std::io::Error::from_raw_os_error(err as i32))
                        }
                    }
                }
            })?;
            let n = written_bytes as usize;
            if n == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "failed to write whole buffer at offset",
                ));
            }
            data = &data[n..];
            offset += n as u64;
        }
        Ok(())
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.write_all_at(data, offset)
    }
}

/// Reads up to `buf.len()` bytes starting at `offset`.
pub fn read_at(file: &File, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{
            ERROR_HANDLE_EOF, ERROR_IO_PENDING, GetLastError, HANDLE,
        };
        use windows_sys::Win32::Storage::FileSystem::ReadFile;
        use windows_sys::Win32::System::IO::GetOverlappedResult;

        if buf.is_empty() {
            return Ok(0);
        }
        let handle = file.as_raw_handle() as HANDLE;
        let read_len = buf.len().min(u32::MAX as usize) as u32;
        let mut bytes_read: u32 = 0;

        with_thread_local_overlapped(offset, |ov| {
            // SAFETY: `handle` is open and `buf` remains exclusively borrowed until completion.
            unsafe {
                let ok = ReadFile(
                    handle,
                    buf.as_mut_ptr(),
                    read_len,
                    &mut bytes_read,
                    ov,
                );
                if ok != 0 {
                    return Ok(bytes_read as usize);
                }
                let err = GetLastError();
                if err == ERROR_HANDLE_EOF {
                    return Ok(0);
                }
                if err == ERROR_IO_PENDING {
                    let wait_ok = GetOverlappedResult(handle, ov, &mut bytes_read, 1);
                    if wait_ok != 0 {
                        return Ok(bytes_read as usize);
                    }
                    let wait_err = GetLastError();
                    if wait_err == ERROR_HANDLE_EOF {
                        return Ok(0);
                    }
                    return Err(std::io::Error::from_raw_os_error(wait_err as i32));
                }
                Err(std::io::Error::from_raw_os_error(err as i32))
            }
        })
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_at(buf, offset)
    }
}

/// Atomically renames/replaces the completed `.zingpart` file to `final_path`.
/// Caller MUST drop all open `File` handles to `part_path` beforehand.
pub fn finalize_part_file(part_path: &Path, final_path: &Path) -> Result<(), CoreError> {
    let eff_part = to_windows_extended_path(part_path);
    let eff_final = to_windows_extended_path(final_path);
    if let Some(parent) = eff_final.parent() {
        std::fs::create_dir_all(parent)?;
    }

    #[cfg(windows)]
    {
        finalize_part_file_windows(&eff_part, &eff_final)?;
        Ok(())
    }

    #[cfg(not(windows))]
    {
        std::fs::rename(&eff_part, &eff_final)?;
        Ok(())
    }
}

#[cfg(windows)]
fn finalize_part_file_windows(part_path: &Path, final_path: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::ERROR_NOT_SAME_DEVICE;

    match move_file_ex_with_retry(part_path, final_path) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error().map(|c| c as u32) == Some(ERROR_NOT_SAME_DEVICE) => {
            // Cross-volume fallback: copy into a short temporary sibling wrapped with extended-path
            // prefix (so 215..239-char final paths never exceed MAX_PATH), flush, and replace.
            let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
            let temp_path = to_windows_extended_path(
                &parent.join(format!(".zingtmp.{}", uuid::Uuid::now_v7())),
            );

            let copy_res = (|| -> std::io::Result<()> {
                use std::io::Write;
                let mut src = File::open(part_path)?;
                let mut dst = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&temp_path)?;
                let mut buf = vec![0u8; 512 * 1024];
                loop {
                    let n = src.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    dst.write_all(&buf[..n])?;
                }
                dst.sync_data()?;
                Ok(())
            })();

            if let Err(copy_err) = copy_res {
                let _ = std::fs::remove_file(&temp_path);
                return Err(copy_err);
            }

            if let Err(move_err) = move_file_ex_with_retry(&temp_path, final_path) {
                let _ = std::fs::remove_file(&temp_path);
                return Err(move_err);
            }

            let _ = std::fs::remove_file(part_path);
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Atomically replaces `dst` with `src` using `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`
/// with sharing-violation retry backoff on Windows, or `std::fs::rename` elsewhere.
pub fn move_file_ex_replace(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        move_file_ex_with_retry(src, dst)
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(src, dst)
    }
}

/// Writes Windows Mark-of-the-Web (`:Zone.Identifier` NTFS Alternate Data Stream with `ZoneId=3`)
/// onto `path`. For `ephemeral_session == true` (Incognito), omits `ReferrerUrl` and `HostUrl`.
/// Best-effort: silently ignores errors on filesystems without ADS support (e.g., exFAT/FAT32).
pub fn write_mark_of_the_web(
    path: &Path,
    source_url: Option<&str>,
    referrer_url: Option<&str>,
    ephemeral_session: bool,
) {
    #[cfg(windows)]
    {
        let ext = to_windows_extended_path(path);
        if !std::fs::symlink_metadata(&ext).is_ok_and(|m| m.is_file()) {
            return;
        }
        let mut content = String::from("[ZoneTransfer]\r\nZoneId=3\r\n");
        if !ephemeral_session {
            if let Some(raw_ref) = referrer_url.map(str::trim).filter(|s| !s.is_empty())
                && let Ok(parsed) = url::Url::parse(raw_ref)
                && matches!(parsed.scheme(), "http" | "https")
            {
                let safe = zing_ipc::redact_url_userinfo(parsed.as_str()).replace(['\r', '\n'], "");
                content.push_str("ReferrerUrl=");
                content.push_str(&safe);
                content.push_str("\r\n");
            }
            if let Some(raw_src) = source_url.map(str::trim).filter(|s| !s.is_empty())
                && let Ok(parsed) = url::Url::parse(raw_src)
                && matches!(parsed.scheme(), "http" | "https" | "ftp" | "ftps")
            {
                let safe = zing_ipc::redact_url_userinfo(parsed.as_str()).replace(['\r', '\n'], "");
                content.push_str("HostUrl=");
                content.push_str(&safe);
                content.push_str("\r\n");
            }
        }
        let mut ads_os = ext.into_os_string();
        ads_os.push(":Zone.Identifier");
        let _ = std::fs::write(PathBuf::from(ads_os), content.as_bytes());
    }
    #[cfg(not(windows))]
    {
        let _ = (path, source_url, referrer_url, ephemeral_session);
    }
}

/// Applies [`write_mark_of_the_web`] to a single file or recursively across a directory tree
/// (for completed single-file and multi-file BitTorrent payloads).
pub fn write_mark_of_the_web_tree(
    path: &Path,
    source_url: Option<&str>,
    referrer_url: Option<&str>,
    ephemeral_session: bool,
) {
    #[cfg(windows)]
    {
        let ext = to_windows_extended_path(path);
        let Ok(meta) = std::fs::symlink_metadata(&ext) else {
            return;
        };
        if meta.is_file() {
            write_mark_of_the_web(&ext, source_url, referrer_url, ephemeral_session);
            return;
        }
        if meta.is_dir() {
            let mut stack = vec![ext];
            while let Some(dir) = stack.pop() {
                let Ok(entries) = std::fs::read_dir(&dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let p = entry.path();
                    if let Ok(ft) = entry.file_type() {
                        if ft.is_dir() {
                            stack.push(p);
                        } else if ft.is_file() {
                            write_mark_of_the_web(&p, source_url, referrer_url, ephemeral_session);
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (path, source_url, referrer_url, ephemeral_session);
    }
}

/// Resolves the user's Downloads folder (`FOLDERID_Downloads` via Win32 `SHGetKnownFolderPath`
/// on Windows, falling back to `USERPROFILE\Downloads` or current working directory).
pub fn default_downloads_dir() -> PathBuf {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        use windows_sys::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath};

        let mut raw_ptr: *mut u16 = std::ptr::null_mut();
        // SAFETY: Valid KNOWNFOLDERID reference and output pointer; freed with CoTaskMemFree.
        let hr = unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, 0, std::ptr::null_mut(), &mut raw_ptr) };
        let resolved = if hr == 0 && !raw_ptr.is_null() {
            let mut len = 0usize;
            // SAFETY: `SHGetKnownFolderPath` returns a null-terminated UTF-16 buffer when S_OK.
            while unsafe { *raw_ptr.add(len) } != 0 {
                len += 1;
            }
            // SAFETY: Slice covers exact UTF-16 code units before the null terminator.
            let slice = unsafe { std::slice::from_raw_parts(raw_ptr, len) };
            Some(PathBuf::from(String::from_utf16_lossy(slice)))
        } else {
            None
        };
        if !raw_ptr.is_null() {
            // SAFETY: Allocated by Shell Known Folder API for `CoTaskMemFree` (even on non-zero HRESULT).
            unsafe {
                CoTaskMemFree(raw_ptr.cast());
            }
        }
        if let Some(path) = resolved
            && !path.as_os_str().is_empty()
        {
            return path;
        }
    }

    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(|p| PathBuf::from(p).join("Downloads"))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

#[cfg(windows)]
fn move_file_ex_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::time::Duration;
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
    };

    let src_wide: Vec<u16> = src
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let dst_wide: Vec<u16> = dst
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    const MAX_RETRIES: u32 = 6;
    for attempt in 0..=MAX_RETRIES {
        // SAFETY: Both pointers are valid null-terminated UTF-16 slices for the duration of the call.
        let ok = unsafe {
            MoveFileExW(
                src_wide.as_ptr(),
                dst_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        let raw = err.raw_os_error().map(|c| c as u32);
        if matches!(raw, Some(ERROR_SHARING_VIOLATION | ERROR_ACCESS_DENIED))
            && attempt < MAX_RETRIES
        {
            std::thread::sleep(Duration::from_millis(15 * (1u64 << attempt.min(4))));
            continue;
        }
        return Err(err);
    }

    Err(std::io::Error::other("MoveFileExW retry loop exhausted"))
}

/// Generates a non-colliding path (`name (1).ext`, `name (2).ext`, ...) if `desired` already exists
/// and isn't already owned by an active download.
pub fn unique_target_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !to_windows_extended_path(&candidate).exists()
        && !to_windows_extended_path(&part_path_for(&candidate)).exists()
    {
        return candidate;
    }

    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download");
    let ext = path.extension().and_then(|s| s.to_str());

    for n in 1..10_000 {
        let next_name = match ext {
            Some(e) if !e.is_empty() => format!("{stem} ({n}).{e}"),
            _ => format!("{stem} ({n})"),
        };
        let next_path = dir.join(&next_name);
        if !to_windows_extended_path(&next_path).exists()
            && !to_windows_extended_path(&part_path_for(&next_path)).exists()
        {
            return next_path;
        }
    }

    dir.join(format!("{}_{filename}", uuid::Uuid::now_v7()))
}

/// Returns available free bytes on the filesystem containing `dir` (or its nearest existing ancestor).
pub fn free_disk_space_bytes(dir: &Path) -> Option<u64> {
    let mut probe = dir;
    while !to_windows_extended_path(probe).exists() {
        probe = probe.parent()?;
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

        let eff_probe = to_windows_extended_path(probe);
        let wide: Vec<u16> = eff_probe
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free_bytes_available: u64 = 0;
        // SAFETY: `wide` is null-terminated UTF-16 and `free_bytes_available` is a valid out-pointer.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut free_bytes_available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok != 0 {
            Some(free_bytes_available)
        } else {
            None
        }
    }

    #[cfg(not(windows))]
    {
        let _ = probe;
        None
    }
}

/// Computes the lowercase hex SHA-256 digest of a file using streaming 256 KiB reads.
pub fn compute_sha256_file(path: &Path) -> Result<String, CoreError> {
    compute_sha256_file_cancellable(path, &tokio_util::sync::CancellationToken::new())
}

/// Cancellable counterpart of [`compute_sha256_file`], checking `cancel.is_cancelled()` between
/// 256 KiB read chunks so pausing or shutting down aborts multi-GB verification within milliseconds.
pub fn compute_sha256_file_cancellable(
    path: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, CoreError> {
    let eff = to_windows_extended_path(path);
    let mut file = File::open(eff)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_BUF_SIZE];
    loop {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Computes the lowercase hex MD5 digest of a file using streaming 256 KiB reads.
pub fn compute_md5_file(path: &Path) -> Result<String, CoreError> {
    compute_md5_file_cancellable(path, &tokio_util::sync::CancellationToken::new())
}

/// Cancellable counterpart of [`compute_md5_file`], checking `cancel.is_cancelled()` between
/// 256 KiB read chunks.
pub fn compute_md5_file_cancellable(
    path: &Path,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, CoreError> {
    use md5::Md5;
    let eff = to_windows_extended_path(path);
    let mut file = File::open(eff)?;
    let mut hasher = Md5::new();
    let mut buf = vec![0u8; HASH_BUF_SIZE];
    loop {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[cfg(windows)]
    #[test]
    fn with_overlapped_event_rejects_null_handle_without_invoking_io() {
        let err = with_overlapped_event::<_, usize>(std::ptr::null_mut(), 0, |_ov| {
            panic!("overlapped I/O closure must not run when hEvent is NULL");
        })
        .expect_err("null event handle must fail closed");
        assert!(
            !err.to_string().is_empty(),
            "expected descriptive OS or null-handle error"
        );
    }

    #[test]
    fn finalize_part_file_replaces_existing_atomically_and_preserves_target_on_missing_source() {
        let tmp = TempDir::new().expect("tmp");
        let final_path = tmp.path().join("target.bin");
        let part_path = part_path_for(&final_path);

        std::fs::write(&final_path, b"original-content").expect("write original");

        // Missing source must fail WITHOUT deleting existing target file!
        assert!(finalize_part_file(&part_path, &final_path).is_err());
        assert_eq!(
            std::fs::read(&final_path).expect("read original"),
            b"original-content"
        );

        // Valid source atomically replaces target file.
        std::fs::write(&part_path, b"new-content").expect("write part");
        finalize_part_file(&part_path, &final_path).expect("finalize replace");
        assert!(!part_path.exists());
        assert_eq!(
            std::fs::read(&final_path).expect("read replaced"),
            b"new-content"
        );
    }

    #[test]
    fn concurrent_overlapped_write_and_read_at_exact_offsets() {
        let tmp = TempDir::new().expect("tmp");
        let part_path = tmp.path().join("concurrent.bin.zingpart");
        let total = 8 * 256 * 1024u64;
        let file = prepare_part_file(&part_path, Some(total), false).expect("prepare part");

        std::thread::scope(|s| {
            for idx in 0..8usize {
                let f = file.try_clone().expect("clone handle");
                s.spawn(move || {
                    let payload = vec![(idx as u8).wrapping_add(17); 256 * 1024];
                    write_all_at(&f, (idx as u64) * 256 * 1024, &payload).expect("write_all_at");
                });
            }
        });
        file.sync_data().expect("sync_data");

        for idx in 0..8usize {
            let mut buf = vec![0u8; 256 * 1024];
            let n = read_at(&file, (idx as u64) * 256 * 1024, &mut buf).expect("read_at");
            assert_eq!(n, 256 * 1024);
            let expected = (idx as u8).wrapping_add(17);
            assert!(buf.iter().all(|&b| b == expected));
        }

        // EOF read past end returns Ok(0) cleanly without erroring.
        let mut eof_buf = [0u8; 64];
        assert_eq!(read_at(&file, total, &mut eof_buf).expect("eof read"), 0);
    }

    #[cfg(windows)]
    #[test]
    fn marks_and_clears_ntfs_sparse_attribute_on_completion() {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x0000_0200;

        let tmp = TempDir::new().expect("tmp");
        let part_path = tmp.path().join("sparse_clear.bin.zingpart");
        let len = 1024 * 1024u64;
        let file = prepare_part_file(&part_path, Some(len), false).expect("prepare part");
        let attrs_before = file.metadata().expect("meta before").file_attributes();
        if (attrs_before & FILE_ATTRIBUTE_SPARSE_FILE) != 0 {
            let full = vec![0xA5u8; len as usize];
            write_all_at(&file, 0, &full).expect("write full payload");
            clear_sparse_flag(&file);
            file.sync_data().expect("sync");
            let attrs_after = file.metadata().expect("meta after").file_attributes();
            assert_eq!(
                attrs_after & FILE_ATTRIBUTE_SPARSE_FILE,
                0,
                "sparse flag should clear cleanly after writing all bytes"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn writes_zone_identifier_ads_for_normal_and_ephemeral_downloads() {
        let tmp = TempDir::new().expect("tmp");
        let normal = tmp.path().join("setup.exe");
        std::fs::write(&normal, b"MZ").expect("write normal");
        write_mark_of_the_web(
            &normal,
            Some("https://user:pass@cdn.example.com/setup.exe"),
            Some("https://example.com/download"),
            false,
        );
        let mut normal_ads = to_windows_extended_path(&normal).into_os_string();
        normal_ads.push(":Zone.Identifier");
        if let Ok(ads_text) = std::fs::read_to_string(PathBuf::from(normal_ads)) {
            assert!(ads_text.contains("ZoneId=3"));
            assert!(ads_text.contains("ReferrerUrl=https://example.com/download"));
            assert!(ads_text.contains("HostUrl=https://cdn.example.com/setup.exe"));
            assert!(!ads_text.contains("user:pass"));
        }

        let incog = tmp.path().join("incog.exe");
        std::fs::write(&incog, b"MZ").expect("write incog");
        write_mark_of_the_web(
            &incog,
            Some("https://secret.example.com/incog.exe"),
            Some("https://secret.example.com/"),
            true,
        );
        let mut incog_ads = to_windows_extended_path(&incog).into_os_string();
        incog_ads.push(":Zone.Identifier");
        if let Ok(ads_text) = std::fs::read_to_string(PathBuf::from(incog_ads)) {
            assert!(ads_text.contains("ZoneId=3"));
            assert!(!ads_text.contains("HostUrl="));
            assert!(!ads_text.contains("ReferrerUrl="));
            assert!(!ads_text.contains("secret.example.com"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn to_windows_extended_path_resolves_relative_drive_relative_unc_and_wtf8() {
        use std::ffi::OsString;
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        // Long relative path (>= 240 UTF-16 once resolved)
        let rel = PathBuf::from("sub").join("a".repeat(245));
        let ext_rel = to_windows_extended_path(&rel);
        let rel_w: Vec<u16> = ext_rel.as_os_str().encode_wide().collect();
        let prefix_disk: Vec<u16> = OsString::from(r"\\?\").encode_wide().collect();
        assert!(rel_w.starts_with(&prefix_disk));

        // Drive-relative path `C:foo\...` must resolve cleanly to `\\?\C:\...`, never `\\?\C:foo`
        let drv_rel = PathBuf::from(format!(r"C:rel_sub\{}", "b".repeat(245)));
        let ext_drv = to_windows_extended_path(&drv_rel);
        let drv_s = ext_drv.to_string_lossy();
        assert!(drv_s.starts_with(r"\\?\C:\"), "got: {drv_s}");

        // UNC path -> `\\?\UNC\server\share\...`
        let unc = PathBuf::from(format!(r"\\fileserver\share\{}", "c".repeat(245)));
        let ext_unc = to_windows_extended_path(&unc);
        assert!(ext_unc.to_string_lossy().starts_with(r"\\?\UNC\fileserver\share\"));

        // Unpaired surrogate (WTF-8) must survive round-trip intact
        let mut wtf_units: Vec<u16> = OsString::from(r"C:\deep\").encode_wide().collect();
        wtf_units.extend(std::iter::repeat_n(b'x' as u16, 240));
        wtf_units.push(0xD800); // lone high surrogate
        let wtf_path = PathBuf::from(OsString::from_wide(&wtf_units));
        let ext_wtf = to_windows_extended_path(&wtf_path);
        let out_units: Vec<u16> = ext_wtf.as_os_str().encode_wide().collect();
        assert_eq!(out_units.last().copied(), Some(0xD800));
    }

    #[cfg(windows)]
    #[test]
    fn to_windows_extended_path_collapses_parent_and_cur_dir_components() {
        let leaf = "d".repeat(240);
        let disk_dotdot = PathBuf::from(format!(r"C:\alpha\beta\..\gamma\.\{leaf}"));
        let ext_disk = to_windows_extended_path(&disk_dotdot);
        let ext_disk_s = ext_disk.to_string_lossy();
        assert_eq!(ext_disk_s, format!(r"\\?\C:\alpha\gamma\{leaf}"));
        assert!(!ext_disk_s.contains(r"\..\") && !ext_disk_s.contains(r"\.\"));

        let unc_dotdot = PathBuf::from(format!(r"\\server\share\dir1\..\dir2\.\{leaf}"));
        let ext_unc = to_windows_extended_path(&unc_dotdot);
        let ext_unc_s = ext_unc.to_string_lossy();
        assert_eq!(ext_unc_s, format!(r"\\?\UNC\server\share\dir2\{leaf}"));
        assert!(!ext_unc_s.contains(r"\..\") && !ext_unc_s.contains(r"\.\"));
    }
}
