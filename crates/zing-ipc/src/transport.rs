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
    use zeroize::Zeroize;

    let mut frame = Vec::with_capacity(256);
    frame.extend_from_slice(&[0u8; 4]);
    let ser_res = serde_json::to_writer(&mut frame, msg);
    if let Err(e) = ser_res {
        frame.zeroize();
        return Err(IpcError::Serde(e));
    }
    let payload_len = frame.len() - 4;
    if payload_len > MAX_FRAME_BYTES {
        frame.zeroize();
        return Err(IpcError::FrameTooLarge(payload_len));
    }
    frame[..4].copy_from_slice(&(payload_len as u32).to_le_bytes());
    let io_res = writer.write_all(&frame).await;
    frame.zeroize();
    io_res?;
    writer.flush().await?;
    Ok(())
}

/// Reads a single length-prefixed (`u32` little-endian) UTF-8 JSON frame,
/// zeroizing the transient byte buffer after parsing.
/// Returns `Ok(None)` on clean EOF before the length header.
pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<WireMessage>, IpcError> {
    use zeroize::Zeroize;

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
    let mut buf = Vec::with_capacity(frame_len.min(CHUNK_CAP));
    let mut scratch = vec![0u8; frame_len.min(CHUNK_CAP)];
    let mut remaining = frame_len;
    while remaining > 0 {
        let to_read = remaining.min(scratch.len());
        match reader.read(&mut scratch[..to_read]).await {
            Ok(0) => {
                scratch.zeroize();
                buf.zeroize();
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
                scratch.zeroize();
                buf.zeroize();
                return Err(IpcError::Io(e));
            }
        }
    }
    scratch.zeroize();
    let parsed = serde_json::from_slice::<WireMessage>(&buf);
    buf.zeroize();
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

/// Returns the default per-user Windows Named Pipe path: `\\.\pipe\zing-ipc-v1-<UserSID>`.
pub fn default_pipe_name() -> String {
    format!(r"\\.\pipe\zing-ipc-v1-{}", current_user_sid())
}

/// Returns the default per-user Windows Named Mutex name: `Local\Zing.Instance.<UserSID>`.
pub fn default_mutex_name() -> String {
    format!(r"Local\Zing.Instance.{}", current_user_sid())
}

#[cfg(windows)]
pub use windows_impl::{PipeClient, PipeServer, SingleInstanceGuard};

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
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
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::System::Threading::{
        CreateMutexW, GetCurrentProcess, OpenProcessToken,
    };

    fn to_wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s).encode_wide().chain(Some(0)).collect()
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
            if needed == 0 {
                CloseHandle(token);
                return None;
            }

            let mut buf = vec![0u8; needed as usize];
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            );
            CloseHandle(token);
            if ok == 0 {
                return None;
            }

            let token_user = &*(buf.as_ptr().cast::<TOKEN_USER>());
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

    /// Multi-client Windows Named Pipe IPC server.
    pub struct PipeServer {
        pipe_name: String,
        next_instance: NamedPipeServer,
    }

    impl PipeServer {
        /// Binds the initial Named Pipe instance at `pipe_name`.
        pub fn bind(pipe_name: impl Into<String>) -> std::io::Result<Self> {
            let pipe_name = pipe_name.into();
            let first = create_secured_pipe_instance(&pipe_name, true)?;
            Ok(Self {
                pipe_name,
                next_instance: first,
            })
        }

        pub fn pipe_name(&self) -> &str {
            &self.pipe_name
        }

        /// Waits for the next client connection and immediately pre-creates the following
        /// pipe instance so concurrent CLI/NMH clients never see `ERROR_FILE_NOT_FOUND`.
        pub async fn accept(&mut self) -> std::io::Result<NamedPipeServer> {
            self.next_instance.connect().await?;
            let replacement = create_secured_pipe_instance(&self.pipe_name, false)?;
            Ok(std::mem::replace(&mut self.next_instance, replacement))
        }
    }

    /// Windows Named Pipe RPC client.
    pub struct PipeClient {
        pipe_name: String,
    }

    impl PipeClient {
        pub fn new(pipe_name: impl Into<String>) -> Self {
            Self {
                pipe_name: pipe_name.into(),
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
            self.call_with_retry_options(client, method, params, Duration::from_secs(3), true)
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
            self.call_with_retry_options(client, method, params, timeout, true)
                .await
        }

        async fn call_with_retry_options(
            &self,
            client: ClientKind,
            method: impl Into<String>,
            params: Value,
            timeout: Duration,
            retry_not_found: bool,
        ) -> Result<Value, IpcError> {
            let mut stream = self.connect_with_retry(timeout, retry_not_found).await?;
            let (req_id, req_msg) = WireMessage::request(client, method, params);
            write_frame(&mut stream, &req_msg).await?;

            match read_frame(&mut stream).await? {
                Some(WireMessage::Res {
                    id,
                    ok: true,
                    result,
                    ..
                }) if id == req_id => Ok(result.unwrap_or(Value::Null)),
                Some(WireMessage::Res {
                    id,
                    ok: false,
                    error: Some(err),
                    ..
                }) if id == req_id => Err(IpcError::Rpc(err)),
                _ => Err(IpcError::UnexpectedFrame),
            }
        }

        /// Probes whether a Zing server is currently listening on this Named Pipe without
        /// waiting for a non-existent pipe to appear (retries `ERROR_PIPE_BUSY` only).
        pub async fn is_running(&self) -> bool {
            self.call_with_retry_options(
                ClientKind::Cli,
                "system.ping",
                Value::Object(Default::default()),
                Duration::from_millis(250),
                false,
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
            let mut backoff_ms = 15u64;
            loop {
                match ClientOptions::new().open(&self.pipe_name) {
                    Ok(client) => return Ok(client),
                    Err(e)
                        if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                            || (retry_not_found
                                && e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32)) =>
                    {
                        if tokio::time::Instant::now() >= deadline {
                            return Err(IpcError::Io(e));
                        }
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                        backoff_ms = (backoff_ms + 10).min(50);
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
                let handle = CreateMutexW(std::ptr::null(), 1, wide.as_ptr());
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
}
