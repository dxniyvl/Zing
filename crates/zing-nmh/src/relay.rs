use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use uuid::Uuid;
use zing_ipc::{ClientKind, ErrorCode, PROTOCOL_VERSION, RpcError, default_pipe_name};

#[cfg(windows)]
use zing_ipc::{IpcError, PipeClient};

use crate::framing::{read_native_message, write_native_message};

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
        .creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW)
        .spawn()?;
    Ok(())
}

/// Normalizes an incoming browser Native Messaging JSON object into `(id, client, method, params)`.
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

    let client = msg
        .get("client")
        .cloned()
        .and_then(|v| serde_json::from_value::<ClientKind>(v).ok())
        .unwrap_or(default_client);

    let params = msg
        .get("params")
        .cloned()
        .unwrap_or_else(|| Value::Object(Default::default()));

    Ok((id, client, method.to_string(), params))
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

/// Runs the Native Messaging Host relay loop over arbitrary `AsyncRead`/`AsyncWrite` streams
/// (real `stdin`/`stdout` in production, or in-memory `tokio::io::duplex` in tests).
pub async fn run_relay<R, W>(
    mut reader: R,
    mut writer: W,
    cfg: RelayConfig,
) -> Result<(), anyhow::Error>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    #[cfg(windows)]
    let client = PipeClient::new(cfg.pipe_name.clone());
    let mut last_cold_start: Option<Instant> = None;

    while let Some(raw_msg) = read_native_message(&mut reader).await? {
        let (req_id, client_kind, method, params) =
            match parse_browser_request(&raw_msg, cfg.default_client) {
                Ok(parsed) => parsed,
                Err((id, err)) => {
                    write_native_message(&mut writer, &err_envelope(id, err)).await?;
                    continue;
                }
            };

        let response = {
            #[cfg(windows)]
            {
                let first = client
                    .call_with_timeout(
                        client_kind,
                        method.clone(),
                        params.clone(),
                        Duration::from_millis(300),
                    )
                    .await;

                let cold_start_ready = last_cold_start
                    .map(|t| t.elapsed() >= COLD_START_COOLDOWN)
                    .unwrap_or(true);

                match first {
                    Ok(val) => {
                        // Reset cold-start guard once the desktop pipe is healthy so a future
                        // handoff after the user quits Zing can cold-start cleanly again.
                        last_cold_start = None;
                        ok_envelope(req_id, val)
                    }
                    Err(IpcError::Rpc(rpc_err)) => {
                        last_cold_start = None;
                        err_envelope(req_id, rpc_err)
                    }
                    Err(IpcError::Io(io_err))
                        if io_err.raw_os_error() == Some(2)
                            && is_cold_start_allowed(&method)
                            && cold_start_ready
                            && cfg.desktop_exe_path.is_some() =>
                    {
                        // ERROR_FILE_NOT_FOUND on an active handoff RPC -> cold-start Zing minimized
                        last_cold_start = Some(Instant::now());
                        if let Some(ref exe) = cfg.desktop_exe_path {
                            let _ = spawn_desktop_background(exe);
                        }
                        match client
                            .call_with_timeout(
                                client_kind,
                                method,
                                params,
                                cfg.cold_start_timeout,
                            )
                            .await
                        {
                            Ok(val) => {
                                last_cold_start = None;
                                ok_envelope(req_id, val)
                            }
                            Err(IpcError::Rpc(rpc_err)) => {
                                last_cold_start = None;
                                err_envelope(req_id, rpc_err)
                            }
                            Err(e) => err_envelope(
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
                let _ = (client_kind, method, params, &mut last_cold_start);
                err_envelope(
                    req_id,
                    RpcError::new(
                        ErrorCode::InternalError,
                        "Named Pipe relay is only supported on Windows",
                        false,
                    ),
                )
            }
        };

        write_native_message(&mut writer, &response).await?;
    }

    Ok(())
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

    rt.block_on(run_relay(tokio::io::stdin(), tokio::io::stdout(), cfg))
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
