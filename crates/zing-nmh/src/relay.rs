use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use uuid::Uuid;
use zing_ipc::{ClientKind, ErrorCode, PROTOCOL_VERSION, RpcError, default_pipe_name};

#[cfg(windows)]
use zing_ipc::{IpcError, PipeClient};

use crate::framing::{NativeFrameReader, write_native_message};

/// Configuration for the Native Messaging Host stdio <-> Named Pipe relay loop.
#[derive(Debug, Clone)]
pub struct RelayConfig {
    pub pipe_name: String,
    pub desktop_exe_path: Option<PathBuf>,
    pub cold_start_timeout: Duration,
    pub default_client: ClientKind,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            pipe_name: default_pipe_name(),
            desktop_exe_path: discover_desktop_binary(),
            cold_start_timeout: Duration::from_secs(3),
            default_client: ClientKind::NmhChrome,
        }
    }
}

/// Discovers `zing-desktop.exe` from the directory containing `zing-nmh.exe` (either in the same
/// directory for dev builds, or one level up from `<install_dir>\bin\zing-nmh.exe` in NSIS, WiX,
/// and Portable ZIP layouts).
pub fn discover_desktop_binary_from_exe_dir(exe_dir: &Path) -> Option<PathBuf> {
    let same_dir = exe_dir.join("zing-desktop.exe");
    if same_dir.is_file() {
        return Some(same_dir);
    }
    if let Some(parent) = exe_dir.parent() {
        let parent_candidate = parent.join("zing-desktop.exe");
        if parent_candidate.is_file() {
            return Some(parent_candidate);
        }
    }
    None
}

/// Discovers `zing-desktop.exe` adjacent to `zing-nmh.exe` / `idm-native-host.exe` or in its
/// parent directory (`<install_dir>\zing-desktop.exe` when running from `<install_dir>\bin\`).
pub fn discover_desktop_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    discover_desktop_binary_from_exe_dir(dir)
}

/// Spawns `zing-desktop.exe --background` detached so browser-triggered downloads work
/// transparently even when Zing is closed (`docs/PROTOCOL.md` §1).
#[cfg(windows)]
fn spawn_desktop_background(desktop_exe: &PathBuf) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    std::process::Command::new(desktop_exe)
        .arg("--background")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

/// Strict RPC method allowlist permitted from browser extensions over Native Messaging.
///
/// Any other method (such as `settings.get`, `settings.update`, `zip.extract`, `queue.upsert`,
/// `grabber.*`, `credential.*`, `tools.*`, or `system.shutdown`) is rejected immediately before
/// touching the Named Pipe or cold-starting `zing-desktop.exe`.
pub fn is_browser_method_allowed(method: &str) -> bool {
    matches!(
        method,
        "system.ping"
            | "system.focus_ui"
            | "ext.get_status"
            | "ext.get_refresh_watchers"
            | "ext.intercept_download"
            | "ext.report_media_stream"
            | "media.probe_manifest"
            | "media.probe_playlist"
            | "download.add"
            | "download.add_batch"
            | "download.refresh_address"
    )
}

/// Normalizes an incoming browser Native Messaging JSON object into `(id, client, method, params)`.
///
/// Always pins `client` to `default_client` (never trusting caller-supplied `client`) and enforces
/// [`is_browser_method_allowed`].
fn parse_browser_request(
    msg: &Value,
    default_client: ClientKind,
) -> Result<(String, ClientKind, String, Value), (String, RpcError)> {
    let id = msg
        .get("id")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .unwrap_or_else(|| Uuid::now_v7().to_string());

    let Some(method) = msg
        .get("method")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err((
            id,
            RpcError::new(
                ErrorCode::InvalidParams,
                "native message missing 'method' string",
                false,
            ),
        ));
    };

    if !is_browser_method_allowed(method) {
        return Err((
            id,
            RpcError::new(
                ErrorCode::InvalidParams,
                format!("method '{method}' is not permitted over Native Messaging"),
                false,
            ),
        ));
    }

    let params = msg
        .get("params")
        .cloned()
        .unwrap_or_else(|| Value::Object(Default::default()));

    Ok((id, default_client, method.to_string(), params))
}

fn ok_envelope(id: String, result: Value) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "kind": "res",
        "id": id,
        "ok": true,
        "result": result,
    })
}

fn err_envelope(id: String, err: RpcError) -> Value {
    json!({
        "v": PROTOCOL_VERSION,
        "kind": "res",
        "id": id,
        "ok": false,
        "error": err,
    })
}

/// Minimum interval between background cold-start attempts if the desktop binary fails to come up.
const COLD_START_COOLDOWN: Duration = Duration::from_secs(15);

/// Returns `true` only for active user/browser handoff RPCs that should cold-start
/// `zing-desktop.exe --background` when Zing is closed. Passive status/ping polls must never
/// respawn a desktop app that the user intentionally exited.
pub fn is_cold_start_allowed(method: &str) -> bool {
    matches!(
        method,
        "ext.intercept_download"
            | "download.add"
            | "download.add_batch"
            | "download.refresh_address"
            | "system.focus_ui"
    )
}

const MAX_IN_FLIGHT_RPCS: usize = 16;

/// Runs the Native Messaging Host relay loop over arbitrary `AsyncRead`/`AsyncWrite` streams
/// (real `stdin`/`stdout` in production, or in-memory `tokio::io::duplex` in tests).
///
/// Dispatches up to `MAX_IN_FLIGHT_RPCS` Named Pipe calls concurrently so slow media probes
/// (e.g. `yt-dlp` on YouTube) never head-of-line block concurrent `ext.intercept_download` calls.
pub async fn run_relay<R, W>(
    reader: R,
    mut writer: W,
    cfg: RelayConfig,
) -> Result<(), anyhow::Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut frame_reader = NativeFrameReader::new(reader);
    let last_cold_start = std::sync::Arc::new(std::sync::Mutex::new(None::<Instant>));
    let mut in_flight: tokio::task::JoinSet<Value> = tokio::task::JoinSet::new();
    let stdin_eof = false;

    while !stdin_eof || !in_flight.is_empty() {
        if !stdin_eof && in_flight.len() < MAX_IN_FLIGHT_RPCS {
            tokio::select! {
                msg_res = frame_reader.read_next() => {
                    match msg_res? {
                        Some(raw_msg) => {
                            let (req_id, client_kind, method, params) =
                                match parse_browser_request(&raw_msg, cfg.default_client) {
                                    Ok(parsed) => parsed,
                                    Err((id, err)) => {
                                        write_native_message(&mut writer, &err_envelope(id, err)).await?;
                                        continue;
                                    }
                                };
                            let pipe_name = cfg.pipe_name.clone();
                            let desktop_exe = cfg.desktop_exe_path.clone();
                            let cold_start_timeout = cfg.cold_start_timeout;
                            let cold_start_guard = last_cold_start.clone();
                            in_flight.spawn(async move {
                                dispatch_relay_rpc(
                                    pipe_name,
                                    desktop_exe,
                                    cold_start_timeout,
                                    cold_start_guard,
                                    req_id,
                                    client_kind,
                                    method,
                                    params,
                                )
                                .await
                            });
                        }
                        None => {
                            // Browser closed stdin — it can no longer read any responses, so abort
                            // any stuck in-flight pipe tasks immediately instead of stranding zing-nmh.
                            in_flight.abort_all();
                            break;
                        }
                    }
                }
                Some(done) = in_flight.join_next(), if !in_flight.is_empty() => {
                    if let Ok(response) = done {
                        write_response_or_oversized_err(&mut writer, &response).await?;
                    }
                }
            }
        } else if let Some(done) = in_flight.join_next().await {
            if let Ok(response) = done {
                write_response_or_oversized_err(&mut writer, &response).await?;
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_relay_rpc(
    pipe_name: String,
    desktop_exe_path: Option<PathBuf>,
    cold_start_timeout: Duration,
    last_cold_start: std::sync::Arc<std::sync::Mutex<Option<Instant>>>,
    req_id: String,
    client_kind: ClientKind,
    method: String,
    params: Value,
) -> Value {
    #[cfg(windows)]
    {
        let client = PipeClient::new(pipe_name);
        let may_cold_start = is_cold_start_allowed(&method) && desktop_exe_path.is_some();
        let retry_params = if may_cold_start {
            Some(params.clone())
        } else {
            None
        };

        const RPC_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
        let first = match tokio::time::timeout(
            RPC_TOTAL_TIMEOUT,
            client.call_with_timeout(
                client_kind,
                method.clone(),
                params,
                Duration::from_millis(300),
            ),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => {
                return err_envelope(
                    req_id,
                    RpcError::new(
                        ErrorCode::InternalError,
                        format!("Native Messaging RPC '{method}' timed out"),
                        true,
                    ),
                );
            }
        };

        match first {
            Ok(val) => {
                if let Ok(mut g) = last_cold_start.lock() {
                    *g = None;
                }
                ok_envelope(req_id, val)
            }
            Err(IpcError::Rpc(rpc_err)) => {
                if let Ok(mut g) = last_cold_start.lock() {
                    *g = None;
                }
                err_envelope(req_id, rpc_err)
            }
            Err(IpcError::Io(io_err)) if io_err.raw_os_error() == Some(2) && may_cold_start => {
                // Distinguish:
                // - `should_spawn`: cooldown elapsed -> spawn desktop & wait `cold_start_timeout`
                // - `boot_in_progress`: another concurrent request just spawned desktop -> don't
                //   spawn a duplicate, still wait `cold_start_timeout` for the pipe to come up.
                let (should_spawn, boot_in_progress) = last_cold_start
                    .lock()
                    .map(|mut g| match *g {
                        None => {
                            *g = Some(Instant::now());
                            (true, false)
                        }
                        Some(t) if t.elapsed() >= COLD_START_COOLDOWN => {
                            *g = Some(Instant::now());
                            (true, false)
                        }
                        Some(t) if t.elapsed() < cold_start_timeout => (false, true),
                        Some(_) => (false, false),
                    })
                    .unwrap_or((false, false));

                if !should_spawn && !boot_in_progress {
                    return err_envelope(
                        req_id,
                        RpcError::new(
                            ErrorCode::InternalError,
                            format!("Zing desktop app is not reachable: {io_err}"),
                            true,
                        ),
                    );
                }

                if should_spawn
                    && let Some(ref exe) = desktop_exe_path
                {
                    let _ = spawn_desktop_background(exe);
                }
                let retry_res = tokio::time::timeout(
                    RPC_TOTAL_TIMEOUT,
                    client.call_with_timeout(
                        client_kind,
                        method,
                        retry_params.unwrap_or(Value::Null),
                        cold_start_timeout,
                    ),
                )
                .await;
                match retry_res {
                    Err(_) => err_envelope(
                        req_id,
                        RpcError::new(
                            ErrorCode::InternalError,
                            "Zing desktop app RPC timed out after cold-start",
                            true,
                        ),
                    ),
                    Ok(Ok(val)) => {
                        if let Ok(mut g) = last_cold_start.lock() {
                            *g = None;
                        }
                        ok_envelope(req_id, val)
                    }
                    Ok(Err(IpcError::Rpc(rpc_err))) => {
                        if let Ok(mut g) = last_cold_start.lock() {
                            *g = None;
                        }
                        err_envelope(req_id, rpc_err)
                    }
                    Ok(Err(e)) => err_envelope(
                        req_id,
                        RpcError::new(
                            ErrorCode::InternalError,
                            format!("failed to connect to Zing engine after cold start: {e}"),
                            true,
                        ),
                    ),
                }
            }
            Err(e) => err_envelope(
                req_id,
                RpcError::new(
                    ErrorCode::InternalError,
                    format!("Zing desktop app is not reachable: {e}"),
                    true,
                ),
            ),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (
            pipe_name,
            desktop_exe_path,
            cold_start_timeout,
            last_cold_start,
            client_kind,
            method,
            params,
        );
        err_envelope(
            req_id,
            RpcError::new(
                ErrorCode::InternalError,
                "Named Pipe relay is only supported on Windows",
                false,
            ),
        )
    }
}

/// Entrypoint shared by both `zing-nmh.exe` and `idm-native-host.exe`.
/// Strictly writes ONLY length-prefixed Native Messaging JSON frames to `stdout`.
pub fn run_stdio_host() -> anyhow::Result<()> {
    let default_client = if std::env::args().any(|a| a.contains("zing@zing-dm.dev")) {
        ClientKind::NmhFirefox
    } else {
        ClientKind::NmhChrome
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let cfg = RelayConfig {
        default_client,
        ..RelayConfig::default()
    };

    let res = rt.block_on(run_relay(tokio::io::stdin(), tokio::io::stdout(), cfg));
    // Avoid blocking indefinitely in `Runtime::drop` on `tokio::io::stdin()`'s blocking ReadFile.
    rt.shutdown_background();
    res
}

async fn write_response_or_oversized_err<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &Value,
) -> Result<(), crate::framing::NativeFramingError> {
    match write_native_message(writer, response).await {
        Ok(()) => Ok(()),
        Err(crate::framing::NativeFramingError::MessageTooLarge { len, limit }) => {
            let req_id = response
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let compact = err_envelope(
                req_id,
                RpcError::new(
                    ErrorCode::InternalError,
                    format!(
                        "native messaging response exceeded browser 1 MiB limit ({len} > {limit} bytes)"
                    ),
                    false,
                ),
            );
            write_native_message(writer, &compact).await
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_start_restricted_to_active_handoff_rpcs() {
        assert!(is_cold_start_allowed("ext.intercept_download"));
        assert!(is_cold_start_allowed("download.add"));
        assert!(is_cold_start_allowed("download.add_batch"));
        assert!(is_cold_start_allowed("download.refresh_address"));
        assert!(is_cold_start_allowed("system.focus_ui"));

        assert!(!is_cold_start_allowed("system.ping"));
        assert!(!is_cold_start_allowed("ext.get_status"));
        assert!(!is_cold_start_allowed("ext.get_refresh_watchers"));
        assert!(!is_cold_start_allowed("settings.get"));
    }

    #[test]
    fn discovers_desktop_binary_in_flat_dev_and_packaged_bin_layouts() {
        let tmp = std::env::temp_dir().join(format!("zing_nmh_desktop_{}", Uuid::now_v7()));
        let flat_dir = tmp.join("flat");
        let pkg_root = tmp.join("packaged");
        let pkg_bin = pkg_root.join("bin");
        std::fs::create_dir_all(&flat_dir).expect("mkdir flat");
        std::fs::create_dir_all(&pkg_bin).expect("mkdir pkg/bin");

        let flat_desktop = flat_dir.join("zing-desktop.exe");
        let pkg_desktop = pkg_root.join("zing-desktop.exe");
        std::fs::write(&flat_desktop, b"MZ").expect("write flat desktop");
        std::fs::write(&pkg_desktop, b"MZ").expect("write pkg desktop");

        assert_eq!(
            discover_desktop_binary_from_exe_dir(&flat_dir),
            Some(flat_desktop)
        );
        assert_eq!(
            discover_desktop_binary_from_exe_dir(&pkg_bin),
            Some(pkg_desktop)
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
