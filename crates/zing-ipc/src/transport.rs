use std::time::Duration;

use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::RpcError;
use crate::protocol::{ClientKind, MAX_FRAME_BYTES, WireMessage};

/// Errors occurring on the local IPC transport layer.
#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC frame exceeds maximum size ({0} > {MAX_FRAME_BYTES} bytes)")]
    FrameTooLarge(usize),

    #[error("IPC serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("remote RPC error ({:?}): {}", .0.code, .0.message)]
    Rpc(RpcError),

    #[error("unexpected IPC response frame")]
    UnexpectedFrame,

    #[error("another Zing instance is already running")]
    AlreadyRunning,
}

/// Writes a length-prefixed (`u32` little-endian) UTF-8 JSON frame in a single write syscall,
/// zeroizing the transient buffer before deallocation so sensitive cookies/headers do not linger.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &WireMessage,
) -> Result<(), IpcError> {
    use zeroize::Zeroizing;

    let mut frame = Zeroizing::new(Vec::with_capacity(256));
    frame.extend_from_slice(&[0u8; 4]);
    serde_json::to_writer(&mut *frame, msg)?;
    let payload_len = frame.len() - 4;
    if payload_len > MAX_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge(payload_len));
    }
    frame[..4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    writer.write_all(&frame).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a single length-prefixed (`u32` little-endian) UTF-8 JSON frame,
/// zeroizing the transient byte buffer after parsing (including on async cancellation).
/// Returns `Ok(None)` on clean EOF before the length header.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<WireMessage>, IpcError> {
    use zeroize::Zeroizing;

    let mut len_buf = [0u8; 4];
    let mut read_so_far = 0usize;
    while read_so_far < 4 {
        let n = reader.read(&mut len_buf[read_so_far..]).await?;
        if n == 0 {
            if read_so_far == 0 {
                return Ok(None);
            }
            return Err(IpcError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "truncated frame header",
            )));
        }
        read_so_far += n;
    }

    let frame_len = u32::from_le_bytes(len_buf) as usize;
    if frame_len > MAX_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge(frame_len));
    }

    // Grow incrementally in bounded chunks rather than allocating `vec![0u8; frame_len]` upfront
    // so a malicious 4-byte length prefix cannot trigger an immediate 16 MiB OOM per connection.
    const CHUNK_CAP: usize = 64 * 1024;
    let mut buf = Zeroizing::new(Vec::with_capacity(frame_len.min(CHUNK_CAP)));
    let mut scratch = Zeroizing::new(vec![0u8; frame_len.min(CHUNK_CAP)]);
    let mut remaining = frame_len;
    while remaining > 0 {
        let to_read = remaining.min(scratch.len());
        match reader.read(&mut scratch[..to_read]).await {
            Ok(0) => {
                return Err(IpcError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated frame payload",
                )));
            }
            Ok(n) => {
                buf.extend_from_slice(&scratch[..n]);
                remaining -= n;
            }
            Err(e) => {
                return Err(IpcError::Io(e));
            }
        }
    }
    let parsed = serde_json::from_slice::<WireMessage>(&buf);
    Ok(Some(parsed?))
}

/// Resolves the current Windows user SID string (or sanitized username fallback).
pub fn current_user_sid() -> String {
    #[cfg(windows)]
    {
        if let Some(sid) = windows_impl::query_current_user_sid() {
            return sid;
        }
    }
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "default".to_string())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

/// Returns the current Windows Terminal Services session ID (or `0` on non-Windows).
pub fn current_session_id() -> u32 {
    #[cfg(windows)]
    {
        windows_impl::current_session_id()
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// Normalizes a SQLite DB path deterministically before hashing into a per-user Named Pipe name
/// so non-existent (`--db` before creation) and existing (`--db` after creation) paths hash identically.
pub fn normalize_db_path_for_pipe_hash(db: &std::path::Path) -> String {
    let abs = std::path::absolute(db).unwrap_or_else(|_| db.to_path_buf());
    let raw = abs.to_string_lossy();
    let stripped = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(disk) = raw.strip_prefix(r"\\?\") {
        disk.to_string()
    } else {
        raw.into_owned()
    };
    #[cfg(windows)]
    {
        stripped.replace('/', r"\").to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped
    }
}

/// Returns the default per-user, per-session Windows Named Pipe path:
/// `\\.\pipe\zing-ipc-v1-<UserSID>-s<SessionID>`.
pub fn default_pipe_name() -> String {
    #[cfg(windows)]
    {
        format!(
            r"\\.\pipe\zing-ipc-v1-{}-s{}",
            current_user_sid(),
            windows_impl::current_session_id()
        )
    }
    #[cfg(not(windows))]
    {
        format!(r"\\.\pipe\zing-ipc-v1-{}", current_user_sid())
    }
}

/// Returns the default per-user, per-session Windows Named Mutex name: `Local\Zing.Instance.<UserSID>`.
pub fn default_mutex_name() -> String {
    format!(r"Local\Zing.Instance.{}", current_user_sid())
}

#[cfg(windows)]
pub use windows_impl::{
    PipeClient, PipePeerInfo, PipeServer, PipeServerPeerPolicy, SingleInstanceGuard,
    query_pipe_peer_info, query_pipe_server_info,
};

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::AsRawHandle;
    use std::path::PathBuf;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, GetLastError,
        HANDLE, HLOCAL, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER, TokenSessionId, TokenUser,
    };
    use windows_sys::Win32::System::Pipes::{
        GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    };
    use windows_sys::Win32::System::Threading::{
        CreateMutexW, GetCurrentProcess, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    pub(super) fn current_session_id() -> u32 {
        // SAFETY: Standard Win32 token query for `TokenSessionId` into a `u32` buffer.
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return 0;
            }
            let mut session_id: u32 = 0;
            let mut needed: u32 = 0;
            let ok = GetTokenInformation(
                token,
                TokenSessionId,
                (&mut session_id as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
                &mut needed,
            );
            CloseHandle(token);
            if ok == 0 { 0 } else { session_id }
        }
    }

    /// OS-verified identity of a connected Windows Named Pipe client process.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct PipePeerInfo {
        pub pid: u32,
        pub exe_path: Option<PathBuf>,
    }

    /// Queries the connecting Named Pipe peer's PID (`GetNamedPipeClientProcessId`) and
    /// full executable image path (`QueryFullProcessImageNameW`).
    pub fn query_pipe_peer_info(stream: &NamedPipeServer) -> Option<PipePeerInfo> {
        let mut pid: u32 = 0;
        // SAFETY: `stream` is a live `NamedPipeServer` handle and `pid` is a valid out-pointer.
        let ok = unsafe { GetNamedPipeClientProcessId(stream.as_raw_handle() as HANDLE, &mut pid) };
        if ok == 0 || pid == 0 {
            return None;
        }
        let exe_path = query_process_image_path(pid);
        Some(PipePeerInfo { pid, exe_path })
    }

    /// Queries the listening Named Pipe server's PID (`GetNamedPipeServerProcessId`) and
    /// full executable image path (`QueryFullProcessImageNameW`).
    pub fn query_pipe_server_info(
        stream: &tokio::net::windows::named_pipe::NamedPipeClient,
    ) -> Option<PipePeerInfo> {
        let mut pid: u32 = 0;
        // SAFETY: `stream` is a live `NamedPipeClient` handle and `pid` is a valid out-pointer.
        let ok = unsafe { GetNamedPipeServerProcessId(stream.as_raw_handle() as HANDLE, &mut pid) };
        if ok == 0 || pid == 0 {
            return None;
        }
        let exe_path = query_process_image_path(pid);
        Some(PipePeerInfo { pid, exe_path })
    }

    /// Policy controlling how `PipeClient` authenticates the listening Named Pipe server process.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PipeServerPeerPolicy {
        /// Production default: verifies `GetNamedPipeServerProcessId` resolves to a trusted
        /// Zing server executable (`zing-desktop.exe` / `zing.exe`) in the same install tree.
        StrictExecutable,
        /// Test-only: permits same-PID connections so Cargo test runners can host in-process pipes.
        TrustSameProcessForTest,
    }

    fn verify_pipe_server_peer(
        stream: &tokio::net::windows::named_pipe::NamedPipeClient,
        policy: PipeServerPeerPolicy,
    ) -> std::io::Result<()> {
        let Some(info) = query_pipe_server_info(stream) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "unable to verify Named Pipe server identity",
            ));
        };
        if policy == PipeServerPeerPolicy::TrustSameProcessForTest
            && info.pid == std::process::id()
        {
            return Ok(());
        }
        let Some(exe) = info.exe_path.as_ref() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refused Named Pipe connection to untrusted server executable",
            ));
        };
        let Ok(canon_server) = std::fs::canonicalize(exe) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refused Named Pipe connection to untrusted server executable",
            ));
        };
        let lower_name = canon_server
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if !matches!(
            lower_name.as_str(),
            "zing-desktop.exe" | "zing.exe" | "zing-cli.exe"
        ) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refused Named Pipe connection to untrusted server executable",
            ));
        }
        let client_dir = std::env::current_exe()
            .ok()
            .and_then(|p| std::fs::canonicalize(p).ok())
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
        let same_install_tree = match (client_dir.as_deref(), canon_server.parent()) {
            (Some(cli_d), Some(srv_d)) => {
                cli_d == srv_d
                    || cli_d.parent() == Some(srv_d)
                    || srv_d.parent() == Some(cli_d)
            }
            _ => false,
        };
        if !same_install_tree {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refused Named Pipe connection to untrusted server executable",
            ));
        }
        Ok(())
    }

    fn query_process_image_path(pid: u32) -> Option<PathBuf> {
        // SAFETY: Opens the target PID with minimal `PROCESS_QUERY_LIMITED_INFORMATION` rights,
        // queries its Win32 image path into a stack buffer, and closes the handle before returning.
        unsafe {
            let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if proc_handle.is_null() {
                return None;
            }
            let mut buf = vec![0u16; 4096];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(proc_handle, 0, buf.as_mut_ptr(), &mut len);
            CloseHandle(proc_handle);
            if ok == 0 || len == 0 {
                return None;
            }
            let os = std::ffi::OsString::from_wide(&buf[..len as usize]);
            Some(PathBuf::from(os))
        }
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
    }

    pub(super) fn validate_token_user_buffer_len(needed: u32) -> Option<usize> {
        let len = needed as usize;
        if len < std::mem::size_of::<TOKEN_USER>() {
            return None;
        }
        Some(len.div_ceil(std::mem::size_of::<u64>()))
    }

    pub(super) fn query_current_user_sid() -> Option<String> {
        // SAFETY: Standard Win32 token query for the current process user SID; handles and
        // string buffers returned by Windows are freed before returning.
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return None;
            }

            let mut needed: u32 = 0;
            let _ = GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            let Some(word_count) = validate_token_user_buffer_len(needed) else {
                CloseHandle(token);
                return None;
            };

            let mut buf = vec![0u64; word_count];
            let buf_bytes = (buf.len() * std::mem::size_of::<u64>()) as u32;
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                buf_bytes,
                &mut needed,
            );
            CloseHandle(token);
            if ok == 0 || validate_token_user_buffer_len(needed).is_none() {
                return None;
            }

            let ptr = buf.as_ptr().cast::<TOKEN_USER>();
            if !ptr.is_aligned() {
                return None;
            }
            let token_user = &*ptr;
            let mut sid_ptr: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(token_user.User.Sid, &mut sid_ptr) == 0 || sid_ptr.is_null() {
                return None;
            }

            let mut len = 0usize;
            while *sid_ptr.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(sid_ptr, len);
            let sid = String::from_utf16_lossy(slice);
            LocalFree(sid_ptr as HLOCAL);
            Some(sid)
        }
    }

    fn cached_pipe_sddl_wide() -> Option<&'static [u16]> {
        static SDDL_WIDE: std::sync::OnceLock<Option<Vec<u16>>> = std::sync::OnceLock::new();
        SDDL_WIDE
            .get_or_init(|| {
                let sid = query_current_user_sid()?;
                let sddl = format!("D:P(A;;GA;;;SY)(A;;GA;;;{sid})");
                Some(to_wide_null(&sddl))
            })
            .as_deref()
    }

    /// Creates a per-user Named Pipe server instance protected by `PIPE_REJECT_REMOTE_CLIENTS`
    /// and a Win32 DACL allowing access strictly to `SYSTEM` and the current user SID.
    /// Fails closed if the current user SID or SDDL security descriptor cannot be constructed.
    fn create_secured_pipe_instance(
        pipe_name: &str,
        first_instance: bool,
    ) -> std::io::Result<NamedPipeServer> {
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first_instance)
            .reject_remote_clients(true);

        let sddl_w = cached_pipe_sddl_wide().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "failed to query current Windows user SID for Named Pipe DACL",
            )
        })?;
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();

        // SAFETY: `ConvertStringSecurityDescriptorToSecurityDescriptorW` allocates `sd`
        // which remains valid for the synchronous `create_with_security_attributes_raw` call
        // and is freed immediately afterward via `LocalFree`.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl_w.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            ) == 0
                || sd.is_null()
            {
                return Err(std::io::Error::last_os_error());
            }

            let mut sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            let res = opts.create_with_security_attributes_raw(
                pipe_name,
                (&mut sa as *mut SECURITY_ATTRIBUTES).cast(),
            );
            LocalFree(sd as HLOCAL);
            res
        }
    }

    /// Multi-client Windows Named Pipe IPC server maintaining a standby listening handle
    /// so concurrent CLI/NMH clients never experience a zero-handle gap across `accept()`.
    pub struct PipeServer {
        pipe_name: String,
        next_instance: NamedPipeServer,
        standby_instance: NamedPipeServer,
    }

    impl PipeServer {
        /// Binds the initial two Named Pipe instances at `pipe_name`.
        pub fn bind(pipe_name: impl Into<String>) -> std::io::Result<Self> {
            let pipe_name = pipe_name.into();
            let first = create_secured_pipe_instance(&pipe_name, true)?;
            let second = create_secured_pipe_instance(&pipe_name, false)?;
            Ok(Self {
                pipe_name,
                next_instance: first,
                standby_instance: second,
            })
        }

        pub fn pipe_name(&self) -> &str {
            &self.pipe_name
        }

        /// Waits for the next client connection while keeping `standby_instance` listening at
        /// all times so concurrent CLI/NMH clients never observe `ERROR_FILE_NOT_FOUND`.
        pub async fn accept(&mut self) -> std::io::Result<NamedPipeServer> {
            let connect_res = self.next_instance.connect().await;
            let mut replacement_res = create_secured_pipe_instance(&self.pipe_name, false);
            if replacement_res.is_err() {
                for _ in 0..3 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    replacement_res = create_secured_pipe_instance(&self.pipe_name, false);
                    if replacement_res.is_ok() {
                        break;
                    }
                }
            }
            let replacement = replacement_res?;
            let next_listening = std::mem::replace(&mut self.standby_instance, replacement);
            let current = std::mem::replace(&mut self.next_instance, next_listening);
            connect_res?;
            Ok(current)
        }
    }

    const MAX_POOLED_STREAMS: usize = 8;
    const POOLED_STREAM_MAX_IDLE: Duration = Duration::from_secs(25);

    struct PooledPipeStream {
        stream: tokio::net::windows::named_pipe::NamedPipeClient,
        last_used: std::time::Instant,
    }

    /// Windows Named Pipe RPC client with a bounded pool of reusable persistent streams.
    #[derive(Clone)]
    pub struct PipeClient {
        pipe_name: String,
        server_policy: PipeServerPeerPolicy,
        pool: std::sync::Arc<std::sync::Mutex<Vec<PooledPipeStream>>>,
    }

    const DEFAULT_RPC_READ_TIMEOUT: Duration = Duration::from_secs(30);

    fn is_idempotent_rpc_method(method: &str) -> bool {
        matches!(
            method,
            "system.ping"
                | "system.focus_ui"
                | "ext.get_status"
                | "ext.get_refresh_watchers"
                | "download.get"
                | "download.list"
                | "download.inspect"
                | "download.probe"
                | "queue.list"
                | "zip.preview"
                | "torrent.preview"
                | "media.probe_manifest"
                | "media.probe_playlist"
        )
    }

    enum StreamSendOutcome {
        Ok(Value),
        Rpc(RpcError),
        WriteIo(std::io::Error),
        PostWriteIo(std::io::Error),
        Other(IpcError),
    }

    impl PipeClient {
        pub fn new(pipe_name: impl Into<String>) -> Self {
            Self {
                pipe_name: pipe_name.into(),
                server_policy: PipeServerPeerPolicy::StrictExecutable,
                pool: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        /// Test-only constructor allowing same-PID Cargo integration tests to connect to
        /// an in-process `PipeServer` hosted by the test runner executable.
        #[doc(hidden)]
        pub fn new_for_test(pipe_name: impl Into<String>) -> Self {
            Self {
                pipe_name: pipe_name.into(),
                server_policy: PipeServerPeerPolicy::TrustSameProcessForTest,
                pool: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn pop_pooled_stream(&self) -> Option<tokio::net::windows::named_pipe::NamedPipeClient> {
            let mut guard = self.pool.lock().ok()?;
            while let Some(entry) = guard.pop() {
                if entry.last_used.elapsed() < POOLED_STREAM_MAX_IDLE {
                    return Some(entry.stream);
                }
            }
            None
        }

        fn return_pooled_stream(&self, stream: tokio::net::windows::named_pipe::NamedPipeClient) {
            if let Ok(mut guard) = self.pool.lock() {
                guard.retain(|e| e.last_used.elapsed() < POOLED_STREAM_MAX_IDLE);
                if guard.len() < MAX_POOLED_STREAMS {
                    guard.push(PooledPipeStream {
                        stream,
                        last_used: std::time::Instant::now(),
                    });
                }
            }
        }

        /// Sends a single RPC request over the Named Pipe and awaits the matching response,
        /// retrying transient `ERROR_PIPE_BUSY` and `ERROR_FILE_NOT_FOUND` responses while
        /// a daemon is starting or cycling pipe instances.
        pub async fn call(
            &self,
            client: ClientKind,
            method: impl Into<String>,
            params: Value,
        ) -> Result<Value, IpcError> {
            self.call_with_retry_options(
                client,
                method,
                params,
                Duration::from_secs(3),
                true,
                DEFAULT_RPC_READ_TIMEOUT,
            )
            .await
        }

        /// Sends a single RPC request with an explicit connection retry timeout.
        pub async fn call_with_timeout(
            &self,
            client: ClientKind,
            method: impl Into<String>,
            params: Value,
            timeout: Duration,
        ) -> Result<Value, IpcError> {
            self.call_with_retry_options(
                client,
                method,
                params,
                timeout,
                true,
                timeout.max(DEFAULT_RPC_READ_TIMEOUT),
            )
            .await
        }

        /// Sends a single RPC request with explicit connect and read timeouts.
        pub async fn call_with_connect_and_read_timeout(
            &self,
            client: ClientKind,
            method: impl Into<String>,
            params: Value,
            connect_timeout: Duration,
            read_timeout: Duration,
        ) -> Result<Value, IpcError> {
            self.call_with_retry_options(
                client,
                method,
                params,
                connect_timeout,
                true,
                read_timeout,
            )
            .await
        }

        /// Sends a single RPC request failing immediately (`<1ms`) on `ERROR_FILE_NOT_FOUND`
        /// while still retrying transient `ERROR_PIPE_BUSY` up to `busy_timeout`.
        pub async fn call_fast_fail(
            &self,
            client: ClientKind,
            method: impl Into<String>,
            params: Value,
            busy_timeout: Duration,
        ) -> Result<Value, IpcError> {
            self.call_fast_fail_with_read_timeout(
                client,
                method,
                params,
                busy_timeout,
                busy_timeout.max(Duration::from_secs(12)),
            )
            .await
        }

        /// Sends a single RPC request failing immediately (`<1ms`) on `ERROR_FILE_NOT_FOUND`
        /// with an explicit pipe response `read_timeout`.
        pub async fn call_fast_fail_with_read_timeout(
            &self,
            client: ClientKind,
            method: impl Into<String>,
            params: Value,
            busy_timeout: Duration,
            read_timeout: Duration,
        ) -> Result<Value, IpcError> {
            self.call_with_retry_options(
                client,
                method,
                params,
                busy_timeout,
                false,
                read_timeout,
            )
            .await
        }

        async fn send_on_stream(
            stream: &mut tokio::net::windows::named_pipe::NamedPipeClient,
            client: ClientKind,
            method: &str,
            params: &Value,
            read_timeout: Duration,
        ) -> StreamSendOutcome {
            let (req_id, req_msg) = WireMessage::request(client, method, params.clone());
            if let Err(err) = write_frame(stream, &req_msg).await {
                return match err {
                    IpcError::Io(io_err) => StreamSendOutcome::WriteIo(io_err),
                    other => StreamSendOutcome::Other(other),
                };
            }

            let read_res = match tokio::time::timeout(read_timeout, read_frame(stream)).await {
                Ok(res) => res,
                Err(_) => {
                    return StreamSendOutcome::PostWriteIo(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!(
                            "timed out after {}ms awaiting reply for '{method}'",
                            read_timeout.as_millis()
                        ),
                    ));
                }
            };

            match read_res {
                Ok(Some(WireMessage::Res {
                    id,
                    ok: true,
                    result,
                    ..
                })) if id == req_id => StreamSendOutcome::Ok(result.unwrap_or(Value::Null)),
                Ok(Some(WireMessage::Res {
                    id,
                    ok: false,
                    error: Some(err),
                    ..
                })) if id == req_id => StreamSendOutcome::Rpc(err),
                Ok(None) => StreamSendOutcome::PostWriteIo(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "named pipe closed by peer",
                )),
                Ok(Some(_)) => StreamSendOutcome::Other(IpcError::UnexpectedFrame),
                Err(IpcError::Io(io_err)) => StreamSendOutcome::PostWriteIo(io_err),
                Err(other) => StreamSendOutcome::Other(other),
            }
        }

        async fn call_with_retry_options(
            &self,
            client: ClientKind,
            method: impl Into<String>,
            params: Value,
            timeout: Duration,
            retry_not_found: bool,
            read_timeout: Duration,
        ) -> Result<Value, IpcError> {
            let method = method.into();
            if let Some(mut pooled) = self.pop_pooled_stream() {
                match Self::send_on_stream(&mut pooled, client, &method, &params, read_timeout).await
                {
                    StreamSendOutcome::Ok(val) => {
                        self.return_pooled_stream(pooled);
                        return Ok(val);
                    }
                    StreamSendOutcome::Rpc(err) => {
                        self.return_pooled_stream(pooled);
                        return Err(IpcError::Rpc(err));
                    }
                    // Pre-write IO failure: request was never transmitted, safe to retry any method.
                    StreamSendOutcome::WriteIo(_) => {}
                    // Post-write EOF/reset on pooled pipe: only safe to retry idempotent reads.
                    StreamSendOutcome::PostWriteIo(io_err) => {
                        if !is_idempotent_rpc_method(&method) {
                            return Err(IpcError::Io(io_err));
                        }
                    }
                    StreamSendOutcome::Other(other) => return Err(other),
                }
            }

            let mut stream = self.connect_with_retry(timeout, retry_not_found).await?;
            match Self::send_on_stream(&mut stream, client, &method, &params, read_timeout).await {
                StreamSendOutcome::Ok(val) => {
                    self.return_pooled_stream(stream);
                    Ok(val)
                }
                StreamSendOutcome::Rpc(err) => {
                    self.return_pooled_stream(stream);
                    Err(IpcError::Rpc(err))
                }
                StreamSendOutcome::WriteIo(io_err) | StreamSendOutcome::PostWriteIo(io_err) => {
                    Err(IpcError::Io(io_err))
                }
                StreamSendOutcome::Other(other) => Err(other),
            }
        }

        /// Probes whether a Zing server is currently listening on this Named Pipe without
        /// waiting for a non-existent pipe to appear (retries `ERROR_PIPE_BUSY` only).
        pub async fn is_running(&self) -> bool {
            self.call_fast_fail(
                ClientKind::Cli,
                "system.ping",
                Value::Object(Default::default()),
                Duration::from_millis(150),
            )
            .await
            .is_ok()
        }

        /// Waits until a Zing server responds to `system.ping`, retrying both
        /// `ERROR_PIPE_BUSY` and `ERROR_FILE_NOT_FOUND` up to `timeout`.
        pub async fn wait_until_ready(&self, timeout: Duration) -> Result<(), IpcError> {
            self.call_with_retry_options(
                ClientKind::Cli,
                "system.ping",
                Value::Object(Default::default()),
                timeout,
                true,
                timeout.max(DEFAULT_RPC_READ_TIMEOUT),
            )
            .await
            .map(|_| ())
        }

        async fn connect_with_retry(
            &self,
            timeout: Duration,
            retry_not_found: bool,
        ) -> Result<tokio::net::windows::named_pipe::NamedPipeClient, IpcError> {
            let deadline = tokio::time::Instant::now() + timeout;
            let mut not_found_backoff_ms = 15u64;
            let mut busy_backoff_ms = 2u64;
            loop {
                match ClientOptions::new().open(&self.pipe_name) {
                    Ok(client) => {
                        verify_pipe_server_peer(&client, self.server_policy)
                            .map_err(IpcError::Io)?;
                        return Ok(client);
                    }
                    Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                        if tokio::time::Instant::now() >= deadline {
                            return Err(IpcError::Io(e));
                        }
                        tokio::time::sleep(Duration::from_millis(busy_backoff_ms)).await;
                        busy_backoff_ms = (busy_backoff_ms * 2).min(10);
                    }
                    Err(e)
                        if retry_not_found
                            && e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) =>
                    {
                        if tokio::time::Instant::now() >= deadline {
                            return Err(IpcError::Io(e));
                        }
                        tokio::time::sleep(Duration::from_millis(not_found_backoff_ms)).await;
                        not_found_backoff_ms = (not_found_backoff_ms + 10).min(50);
                    }
                    Err(e) => return Err(IpcError::Io(e)),
                }
            }
        }
    }

    /// Per-user Windows Named Mutex preventing split-brain engine instances.
    pub struct SingleInstanceGuard {
        handle: HANDLE,
    }

    // SAFETY: Windows Mutex HANDLEs can be closed from any thread once ownership is transferred.
    unsafe impl Send for SingleInstanceGuard {}
    unsafe impl Sync for SingleInstanceGuard {}

    impl SingleInstanceGuard {
        /// Acquires the named mutex or returns `IpcError::AlreadyRunning` if another instance owns it.
        pub fn acquire(mutex_name: &str) -> Result<Self, IpcError> {
            let wide = to_wide_null(mutex_name);
            // SAFETY: `wide` is a valid null-terminated UTF-16 string; we check for null handle
            // and `ERROR_ALREADY_EXISTS`, closing the handle immediately on duplicate instance.
            unsafe {
                let handle = CreateMutexW(std::ptr::null(), 0, wide.as_ptr());
                if handle.is_null() {
                    return Err(IpcError::Io(std::io::Error::last_os_error()));
                }
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    CloseHandle(handle);
                    return Err(IpcError::AlreadyRunning);
                }
                Ok(Self { handle })
            }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: `self.handle` was created by `CreateMutexW` and is closed exactly once on drop.
                unsafe {
                    CloseHandle(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_roundtrip_and_size_guard() {
        let (mut a, mut b) = tokio::io::duplex(4096);
        let (id, req) = WireMessage::request(ClientKind::Cli, "system.ping", serde_json::json!({}));
        write_frame(&mut a, &req).await.expect("write");
        let decoded = read_frame(&mut b).await.expect("read").expect("some");
        match decoded {
            WireMessage::Req {
                id: got_id, method, ..
            } => {
                assert_eq!(got_id, id);
                assert_eq!(method, "system.ping");
            }
            _ => panic!("unexpected frame variant"),
        }

        // Clean EOF returns Ok(None)
        drop(a);
        assert!(read_frame(&mut b).await.expect("clean eof").is_none());
    }

    #[tokio::test]
    async fn rejects_frames_exceeding_max_frame_bytes() {
        // 1. Reader rejects length header > MAX_FRAME_BYTES without allocating oversized buffer.
        let (mut w, mut r) = tokio::io::duplex(64);
        let oversized = (MAX_FRAME_BYTES as u32) + 1;
        w.write_all(&oversized.to_le_bytes()).await.expect("write len");
        drop(w);
        let err = read_frame(&mut r).await.expect_err("must reject oversized frame");
        assert!(
            matches!(err, IpcError::FrameTooLarge(n) if n == MAX_FRAME_BYTES + 1),
            "expected FrameTooLarge, got {err:?}"
        );

        // 2. Writer rejects serialized payloads > MAX_FRAME_BYTES before writing any bytes.
        let (mut w2, _r2) = tokio::io::duplex(64);
        let huge = "x".repeat(MAX_FRAME_BYTES + 64);
        let (_, req) = WireMessage::request(ClientKind::Cli, "test.huge", serde_json::json!({ "data": huge }));
        let write_err = write_frame(&mut w2, &req)
            .await
            .expect_err("must reject oversized write");
        assert!(matches!(write_err, IpcError::FrameTooLarge(_)));
    }

    #[tokio::test]
    async fn rejects_truncated_header_and_truncated_body_frames() {
        // 1. Partial 2-byte length header followed by EOF -> UnexpectedEof
        let (mut w, mut r) = tokio::io::duplex(64);
        w.write_all(&[0x10, 0x00]).await.expect("write partial hdr");
        drop(w);
        let err = read_frame(&mut r).await.expect_err("truncated header must fail");
        assert!(
            matches!(err, IpcError::Io(ref io) if io.kind() == std::io::ErrorKind::UnexpectedEof),
            "expected UnexpectedEof on truncated header, got {err:?}"
        );

        // 2. Valid 4-byte length header claiming 100 bytes, followed by only 10 bytes + EOF -> UnexpectedEof
        let (mut w2, mut r2) = tokio::io::duplex(256);
        w2.write_all(&100u32.to_le_bytes()).await.expect("write len");
        w2.write_all(b"{\"v\":1,\"ki").await.expect("write partial body");
        drop(w2);
        let err2 = read_frame(&mut r2).await.expect_err("truncated body must fail");
        assert!(
            matches!(err2, IpcError::Io(ref io) if io.kind() == std::io::ErrorKind::UnexpectedEof),
            "expected UnexpectedEof on truncated body, got {err2:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn single_instance_mutex_blocks_duplicate() {
        let name = format!("Local\\Zing.TestMutex.{}", uuid::Uuid::now_v7());
        let g1 = SingleInstanceGuard::acquire(&name).expect("first acquire");
        let err = SingleInstanceGuard::acquire(&name);
        assert!(matches!(err, Err(IpcError::AlreadyRunning)));
        drop(g1);
        let _g2 = SingleInstanceGuard::acquire(&name).expect("re-acquire after drop");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pipe_client_fast_fail_and_connection_pool_reuse_and_reconnect() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // 1. Fast-fail on ERROR_FILE_NOT_FOUND completes well under 50ms
        let missing_pipe = format!(r"\\.\pipe\zing-missing-{}", uuid::Uuid::now_v7());
        let missing_client = PipeClient::new(&missing_pipe);
        let t0 = std::time::Instant::now();
        let err = missing_client
            .call_fast_fail(
                ClientKind::NmhChrome,
                "ext.get_status",
                serde_json::json!({}),
                Duration::from_millis(150),
            )
            .await
            .expect_err("missing pipe should fail");
        assert!(
            t0.elapsed() < Duration::from_millis(50),
            "fast-fail took {:?}, expected <50ms",
            t0.elapsed()
        );
        assert!(matches!(err, IpcError::Io(ref io) if io.raw_os_error() == Some(2)));

        // 2. Pooled connection reuse & transparent reconnect on server drop
        let pipe_name = format!(r"\\.\pipe\zing-pool-test-{}", uuid::Uuid::now_v7());
        let mut server = PipeServer::bind(&pipe_name).expect("bind test pipe");
        let accept_count = Arc::new(AtomicUsize::new(0));
        let drop_after_next = Arc::new(tokio::sync::Notify::new());
        let accept_count_srv = accept_count.clone();
        let drop_signal = drop_after_next.clone();

        let srv_task = tokio::spawn(async move {
            for idx in 0..2 {
                let mut conn = server.accept().await.expect("accept");
                accept_count_srv.fetch_add(1, Ordering::SeqCst);
                loop {
                    tokio::select! {
                        _ = drop_signal.notified(), if idx == 0 => {
                            // Drop first persistent connection to simulate idle timeout/restart
                            break;
                        }
                        frame = read_frame(&mut conn) => {
                            let Ok(Some(WireMessage::Req { id, .. })) = frame else {
                                break;
                            };
                            let reply = WireMessage::ok_response(id, serde_json::json!({ "ok": true }));
                            if write_frame(&mut conn, &reply).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });

        let client = PipeClient::new_for_test(&pipe_name);
        for _ in 0..10 {
            let res = client
                .call_fast_fail(
                    ClientKind::NmhChrome,
                    "system.ping",
                    serde_json::json!({}),
                    Duration::from_millis(150),
                )
                .await
                .expect("pooled rpc");
            assert_eq!(res["ok"], true);
        }
        assert_eq!(
            accept_count.load(Ordering::SeqCst),
            1,
            "10 sequential calls must reuse 1 persistent pipe connection"
        );

        // Drop the server-side stream; client must transparently reconnect on the next call
        drop_after_next.notify_one();
        tokio::time::sleep(Duration::from_millis(25)).await;

        let res_after_drop = client
            .call_fast_fail(
                ClientKind::NmhChrome,
                "system.ping",
                serde_json::json!({}),
                Duration::from_millis(250),
            )
            .await
            .expect("transparent reconnect after server drop");
        assert_eq!(res_after_drop["ok"], true);
        assert_eq!(accept_count.load(Ordering::SeqCst), 2);

        drop(client);
        let _ = tokio::time::timeout(Duration::from_secs(2), srv_task).await;
    }

    #[cfg(windows)]
    #[test]
    fn query_current_user_sid_and_token_user_bounds_check() {
        let min_len = std::mem::size_of::<windows_sys::Win32::Security::TOKEN_USER>() as u32;
        assert!(windows_impl::validate_token_user_buffer_len(0).is_none());
        assert!(windows_impl::validate_token_user_buffer_len(min_len - 1).is_none());
        assert!(windows_impl::validate_token_user_buffer_len(min_len).is_some());
        let sid = windows_impl::query_current_user_sid().expect("current user sid");
        assert!(sid.starts_with("S-1-"), "unexpected sid: {sid}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn pipe_client_strict_rejects_untrusted_server_executable() {
        let pipe_name = format!(r"\\.\pipe\zing-ipc-strict-srv-{}", uuid::Uuid::now_v7());
        let mut server = PipeServer::bind(&pipe_name).expect("bind test pipe");
        let saw_frame = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_frame_srv = saw_frame.clone();
        let srv_task = tokio::spawn(async move {
            if let Ok(mut conn) = server.accept().await {
                let mut buf = [0u8; 16];
                if let Ok(n) = tokio::io::AsyncReadExt::read(&mut conn, &mut buf).await
                    && n > 0
                {
                    saw_frame_srv.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        });

        let strict_client = PipeClient::new(&pipe_name);
        let err = strict_client
            .call_fast_fail(
                ClientKind::NmhChrome,
                "system.ping",
                serde_json::json!({}),
                Duration::from_millis(150),
            )
            .await
            .expect_err("strict PipeClient must reject untrusted server executable");
        assert!(
            matches!(err, IpcError::Io(ref io) if io.kind() == std::io::ErrorKind::PermissionDenied),
            "expected PermissionDenied, got {err:?}"
        );
        assert!(
            !saw_frame.load(std::sync::atomic::Ordering::SeqCst),
            "strict PipeClient must abort before transmitting any frame"
        );
        let _ = tokio::time::timeout(Duration::from_secs(1), srv_task).await;
    }
}
