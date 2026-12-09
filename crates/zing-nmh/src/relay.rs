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
    #[doc(hidden)]
    pub trust_same_process_for_test: bool,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            pipe_name: default_pipe_name(),
            desktop_exe_path: discover_desktop_binary(),
            cold_start_timeout: Duration::from_secs(8),
            default_client: ClientKind::NmhChrome,
            trust_same_process_for_test: false,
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
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let work_dir = desktop_exe
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);

    std::process::Command::new(desktop_exe)
        .arg("--background")
        .current_dir(work_dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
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
            | "ext.open_add_dialog"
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

    if let Some(v) = msg.get("v").and_then(Value::as_u64)
        && v != PROTOCOL_VERSION as u64
    {
        return Err((
            id,
            RpcError::new(
                ErrorCode::InvalidParams,
                format!("unsupported Native Messaging protocol version '{v}'"),
                false,
            ),
        ));
    }

    if let Some(kind) = msg.get("kind").and_then(Value::as_str)
        && kind != "req"
    {
        return Err((
            id,
            RpcError::new(
                ErrorCode::InvalidParams,
                format!("unexpected Native Messaging envelope kind '{kind}'"),
                false,
            ),
        ));
    }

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
            | "ext.open_add_dialog"
            | "download.add"
            | "download.add_batch"
            | "download.refresh_address"
            | "system.focus_ui"
    )
}

const MAX_FAST_LANE_IN_FLIGHT: usize = 64;
const MAX_MEDIA_PROBES_IN_FLIGHT: usize = 6;

fn is_media_probe_method(method: &str) -> bool {
    matches!(
        method,
        "ext.report_media_stream" | "media.probe_manifest" | "media.probe_playlist"
    )
}

fn rpc_total_timeout(method: &str, cold_start_timeout: Duration) -> Duration {
    match method {
        "ext.get_status" | "ext.get_refresh_watchers" | "system.ping" => {
            Duration::from_millis(2400)
        }
        "ext.report_media_stream" | "media.probe_manifest" | "media.probe_playlist" => {
            Duration::from_secs(45)
        }
        "ext.intercept_download"
        | "ext.open_add_dialog"
        | "download.add"
        | "download.add_batch"
        | "download.refresh_address"
        | "system.focus_ui" => Duration::from_secs(10).max(cold_start_timeout + Duration::from_secs(4)),
        _ => Duration::from_secs(10),
    }
}

fn rpc_pipe_read_timeout(method: &str, cold_start_timeout: Duration) -> Duration {
    rpc_total_timeout(method, cold_start_timeout)
        .saturating_sub(Duration::from_secs(2))
        .max(Duration::from_secs(12))
}

/// Classifies browser Native Messaging client kind from host CLI arguments.
pub fn detect_client_kind_from_args<I, S>(args: I) -> ClientKind
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let is_firefox = args.into_iter().any(|arg| {
        let lower = arg.as_ref().to_ascii_lowercase();
        lower.contains("zing@zing-dm.dev") || lower.ends_with(".firefox.json")
    });
    if is_firefox {
        ClientKind::NmhFirefox
    } else {
        ClientKind::NmhChrome
    }
}

/// Runs the Native Messaging Host relay loop over arbitrary `AsyncRead`/`AsyncWrite` streams
/// (real `stdin`/`stdout` in production, or in-memory `tokio::io::duplex` in tests).
///
/// Separates background media probes (`MAX_MEDIA_PROBES_IN_FLIGHT`) from the interactive fast lane
/// so `stdin` is never head-of-line blocked even under heavy media-probe saturation.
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
    let media_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_MEDIA_PROBES_IN_FLIGHT));
    let fast_sem = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_FAST_LANE_IN_FLIGHT));
    #[cfg(windows)]
    let shared_client = if cfg.trust_same_process_for_test {
        PipeClient::new_for_test(cfg.pipe_name.clone())
    } else {
        PipeClient::new(cfg.pipe_name.clone())
    };

    loop {
        tokio::select! {
            msg_res = frame_reader.read_next() => {
                match msg_res {
                    Ok(Some(raw_msg)) => {
                        let (req_id, client_kind, method, params) =
                            match parse_browser_request(&raw_msg, cfg.default_client) {
                                Ok(parsed) => parsed,
                                Err((id, err)) => {
                                    write_response_or_oversized_err(&mut writer, &err_envelope(id, err)).await?;
                                    continue;
                                }
                            };

                        let permit = if is_media_probe_method(&method) {
                            match media_sem.clone().try_acquire_owned() {
                                Ok(p) => p,
                                Err(_) => {
                                    let busy = err_envelope(
                                        req_id,
                                        RpcError::new(
                                            ErrorCode::InternalError,
                                            format!("media probe lane busy for '{method}'"),
                                            true,
                                        ),
                                    );
                                    write_response_or_oversized_err(&mut writer, &busy).await?;
                                    continue;
                                }
                            }
                        } else {
                            match fast_sem.clone().try_acquire_owned() {
                                Ok(p) => p,
                                Err(_) => {
                                    let busy = err_envelope(
                                        req_id,
                                        RpcError::new(
                                            ErrorCode::InternalError,
                                            format!("native messaging relay busy for '{method}'"),
                                            true,
                                        ),
                                    );
                                    write_response_or_oversized_err(&mut writer, &busy).await?;
                                    continue;
                                }
                            }
                        };

                        #[cfg(windows)]
                        let pipe_client = shared_client.clone();
                        #[cfg(not(windows))]
                        let pipe_name = cfg.pipe_name.clone();
                        let desktop_exe = cfg.desktop_exe_path.clone();
                        let cold_start_timeout = cfg.cold_start_timeout;
                        let cold_start_guard = last_cold_start.clone();
                        in_flight.spawn(async move {
                            let _permit = permit;
                            dispatch_relay_rpc(
                                #[cfg(windows)]
                                pipe_client,
                                #[cfg(not(windows))]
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
                    Ok(None) => {
                        // Browser closed stdin — it can no longer read any responses, so abort
                        // any stuck in-flight pipe tasks immediately instead of stranding zing-nmh.
                        in_flight.abort_all();
                        break;
                    }
                    Err(crate::framing::NativeFramingError::Json(e)) => {
                        let err = err_envelope(
                            "unknown".to_string(),
                            RpcError::new(
                                ErrorCode::InvalidParams,
                                format!("malformed Native Messaging JSON frame: {e}"),
                                false,
                            ),
                        );
                        write_response_or_oversized_err(&mut writer, &err).await?;
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Some(done) = in_flight.join_next(), if !in_flight.is_empty() => {
                match done {
                    Ok(response) => {
                        write_response_or_oversized_err(&mut writer, &response).await?;
                    }
                    Err(join_err) => {
                        eprintln!("zing-nmh relay worker failed: {join_err}");
                    }
                }
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_relay_rpc(
    #[cfg(windows)] client: PipeClient,
    #[cfg(not(windows))] pipe_name: String,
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
        let started_at = Instant::now();
        let may_cold_start = is_cold_start_allowed(&method) && desktop_exe_path.is_some();
        let total_timeout = rpc_total_timeout(&method, cold_start_timeout);
        let pipe_read_timeout = rpc_pipe_read_timeout(&method, cold_start_timeout);
        let retry_params = if may_cold_start {
            Some(params.clone())
        } else {
            None
        };

        let first = match tokio::time::timeout(
            total_timeout,
            client.call_fast_fail_with_read_timeout(
                client_kind,
                method.clone(),
                params,
                Duration::from_millis(500),
                pipe_read_timeout,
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
                enum ColdStartDecision {
                    Spawn(Duration),
                    WaitRemaining(Duration),
                    Reject,
                }

                let decision = last_cold_start
                    .lock()
                    .map(|mut g| match *g {
                        None => {
                            *g = Some(Instant::now());
                            ColdStartDecision::Spawn(cold_start_timeout)
                        }
                        Some(t) if t.elapsed() >= COLD_START_COOLDOWN => {
                            *g = Some(Instant::now());
                            ColdStartDecision::Spawn(cold_start_timeout)
                        }
                        Some(t) => {
                            let elapsed = t.elapsed();
                            if elapsed < cold_start_timeout {
                                ColdStartDecision::WaitRemaining(
                                    cold_start_timeout.saturating_sub(elapsed),
                                )
                            } else {
                                ColdStartDecision::Reject
                            }
                        }
                    })
                    .unwrap_or(ColdStartDecision::Reject);

                let wait_budget = match decision {
                    ColdStartDecision::Reject => {
                        return err_envelope(
                            req_id,
                            RpcError::new(
                                ErrorCode::InternalError,
                                format!("Zing desktop app is not reachable: {io_err}"),
                                true,
                            ),
                        );
                    }
                    ColdStartDecision::Spawn(budget) => {
                        if let Some(ref exe) = desktop_exe_path
                            && let Err(spawn_err) = spawn_desktop_background(exe)
                        {
                            if let Ok(mut g) = last_cold_start.lock() {
                                *g = None;
                            }
                            return err_envelope(
                                req_id,
                                RpcError::new(
                                    ErrorCode::InternalError,
                                    format!(
                                        "failed to launch Zing desktop app '{}': {spawn_err}",
                                        exe.display()
                                    ),
                                    true,
                                ),
                            );
                        }
                        budget
                    }
                    ColdStartDecision::WaitRemaining(remaining_boot) => remaining_boot,
                };

                let remaining_total = total_timeout.saturating_sub(started_at.elapsed());
                if remaining_total.is_zero() || wait_budget.is_zero() {
                    return err_envelope(
                        req_id,
                        RpcError::new(
                            ErrorCode::InternalError,
                            "Zing desktop app RPC timed out before cold-start wait",
                            true,
                        ),
                    );
                }

                let retry_res = tokio::time::timeout(
                    remaining_total,
                    client.call_with_connect_and_read_timeout(
                        client_kind,
                        method,
                        retry_params.unwrap_or(Value::Null),
                        wait_budget.min(remaining_total),
                        pipe_read_timeout.min(remaining_total),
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
    let default_client = detect_client_kind_from_args(std::env::args());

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
    fn media_probe_pipe_read_timeout_exceeds_server_budget_within_nmh_total() {
        for method in [
            "ext.report_media_stream",
            "media.probe_manifest",
            "media.probe_playlist",
        ] {
            let total = rpc_total_timeout(method, Duration::from_secs(6));
            let pipe_read = rpc_pipe_read_timeout(method, Duration::from_secs(6));
            assert_eq!(total, Duration::from_secs(45));
            assert_eq!(pipe_read, Duration::from_secs(43));
            assert!(pipe_read > Duration::from_secs(40));
            assert!(pipe_read < total);
        }
    }

    #[test]
    fn cold_start_restricted_to_active_handoff_rpcs() {
        assert!(is_cold_start_allowed("ext.intercept_download"));
        assert!(is_cold_start_allowed("ext.open_add_dialog"));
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

    #[test]
    fn detects_firefox_client_from_addon_id_or_manifest_suffix() {
        assert_eq!(
            detect_client_kind_from_args(["zing-nmh.exe", "zing@zing-dm.dev"]),
            ClientKind::NmhFirefox
        );
        assert_eq!(
            detect_client_kind_from_args([
                "zing-nmh.exe",
                r"C:\Users\u\AppData\Roaming\Zing\native-messaging\com.zing.nmh.firefox.json",
                "custom-unsigned@example.org",
            ]),
            ClientKind::NmhFirefox
        );
        assert_eq!(
            detect_client_kind_from_args(["zing-nmh.exe", "chrome-extension://abc/"]),
            ClientKind::NmhChrome
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn run_relay_fast_lane_not_blocked_by_20_slow_media_probes_and_survives_malformed_json() {
        use tokio::io::AsyncWriteExt;
        use zing_ipc::{PipeServer, WireMessage, read_frame, write_frame};

        let pipe_name = format!(r"\\.\pipe\zing-relay-lane-test-{}", Uuid::now_v7());
        let mut server = PipeServer::bind(&pipe_name).expect("bind pipe");

        let srv_handle = tokio::spawn(async move {
            loop {
                let Ok(mut stream) = server.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    while let Ok(Some(WireMessage::Req { id, method, .. })) =
                        read_frame(&mut stream).await
                    {
                        if method == "ext.report_media_stream" {
                            tokio::time::sleep(Duration::from_millis(600)).await;
                        }
                        let reply = WireMessage::ok_response(
                            id,
                            json!({ "action": "take_over", "method": method }),
                        );
                        if write_frame(&mut stream, &reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let (mut browser_tx, nmh_stdin) = tokio::io::duplex(256 * 1024);
        let (nmh_stdout, mut browser_rx) = tokio::io::duplex(256 * 1024);

        let relay_handle = tokio::spawn(async move {
            run_relay(
                nmh_stdin,
                nmh_stdout,
                RelayConfig {
                    pipe_name,
                    desktop_exe_path: None,
                    cold_start_timeout: Duration::from_secs(2),
                    default_client: ClientKind::NmhChrome,
                    trust_same_process_for_test: true,
                },
            )
            .await
            .expect("relay clean exit");
        });

        // 1. Send 20 slow media probes
        for i in 0..20 {
            write_native_message(
                &mut browser_tx,
                &json!({
                    "v": 1,
                    "kind": "req",
                    "id": format!("media-{i}"),
                    "method": "ext.report_media_stream",
                    "params": {}
                }),
            )
            .await
            .expect("write media req");
        }

        // 2. Send a malformed JSON frame (valid length prefix, invalid JSON payload)
        let bad_json = b"{not valid json";
        browser_tx
            .write_all(&(bad_json.len() as u32).to_le_bytes())
            .await
            .expect("write bad len");
        browser_tx.write_all(bad_json).await.expect("write bad body");
        browser_tx.flush().await.expect("flush bad");

        // 3. Send a fast-lane ext.intercept_download while media probes are saturated/sleeping
        let t_fast = Instant::now();
        write_native_message(
            &mut browser_tx,
            &json!({
                "v": 1,
                "kind": "req",
                "id": "fast-intercept",
                "method": "ext.intercept_download",
                "params": {}
            }),
        )
        .await
        .expect("write fast req");

        let mut fast_elapsed = None;
        let mut saw_malformed_err = false;
        let mut busy_count = 0usize;
        let mut completed_count = 0usize;

        while completed_count < 22 {
            let frame = tokio::time::timeout(
                Duration::from_secs(3),
                crate::framing::read_native_message(&mut browser_rx),
            )
            .await
            .expect("timeout reading relay response")
            .expect("read frame")
            .expect("non-eof");
            completed_count += 1;

            let id = frame["id"].as_str().unwrap_or("");
            if id == "fast-intercept" {
                assert_eq!(frame["ok"], true, "fast-intercept failed: {frame:?}");
                assert_eq!(frame["result"]["action"], "take_over");
                fast_elapsed = Some(t_fast.elapsed());
            } else if id == "unknown" {
                assert_eq!(frame["ok"], false);
                saw_malformed_err = true;
            } else if frame["ok"] == false && frame["error"]["retryable"] == true {
                busy_count += 1;
            }
        }

        let fast_dt = fast_elapsed.expect("must receive fast-intercept response");
        assert!(
            fast_dt < Duration::from_millis(300),
            "fast lane ext.intercept_download took {:?}, expected <300ms despite 20 slow media probes",
            fast_dt
        );
        assert!(saw_malformed_err, "relay must return error envelope for malformed JSON frame");
        assert_eq!(
            busy_count, 14,
            "6 media probes allowed in flight, remaining 14 of 20 must fast-reject with retryable=true"
        );

        drop(browser_tx);
        relay_handle.await.expect("relay exit");
        srv_handle.abort();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn dispatch_relay_rpc_propagates_spawn_failure_immediately() {
        let missing_pipe = format!(r"\\.\pipe\zing-missing-spawn-{}", Uuid::now_v7());
        let missing_exe = std::env::temp_dir().join(format!("nonexistent-zing-{}.exe", Uuid::now_v7()));
        let guard = std::sync::Arc::new(std::sync::Mutex::new(None));

        let t0 = Instant::now();
        let res = dispatch_relay_rpc(
            PipeClient::new(missing_pipe),
            Some(missing_exe),
            Duration::from_secs(8),
            guard.clone(),
            "spawn-err-1".to_string(),
            ClientKind::NmhChrome,
            "ext.intercept_download".to_string(),
            json!({}),
        )
        .await;

        assert!(
            t0.elapsed() < Duration::from_millis(250),
            "spawn failure should return immediately, took {:?}",
            t0.elapsed()
        );
        assert_eq!(res["ok"], false);
        let msg = res["error"]["message"].as_str().unwrap_or("");
        assert!(
            msg.contains("failed to launch Zing desktop app"),
            "unexpected error message: {msg}"
        );
        assert!(guard.lock().unwrap().is_none(), "last_cold_start must be cleared on spawn failure");
    }
}
