use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_ipc::{
    AddDownloadParams, CategoryKind, CookieSpec, DownloadState, ErrorCode, ExtOpenAddDialogParams,
    ExtReportMediaStreamParams, FtpMode, MediaStreamKind, ProxyConfig, RpcError, TelemetryMode,
};

#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use zing_ipc::{
    PipePeerInfo, PipeServer, WireMessage, query_pipe_peer_info, read_frame, write_frame,
};

use crate::engine::{DownloadEngine, ListDownloadsQuery};
use crate::error::CoreError;

/// Maximum time a Named Pipe client connection may remain idle or mid-frame before closing.
pub const DEFAULT_PIPE_CLIENT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Peer executable verification policy applied to accepted Windows Named Pipe connections.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipePeerPolicy {
    /// Production default: verifies `GetNamedPipeClientProcessId` + executable path against
    /// known sibling binaries (`zing.exe`, `idmctl.exe`, `zing-desktop.exe`, `zing-nmh.exe`).
    StrictExecutable,
    /// Integration-test helper allowing same-PID test runners to exercise `Cli`/`UiMain` RPCs.
    TrustSameProcessForTest,
}

/// Verified trust classification of an accepted Named Pipe peer process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipePeerTrust {
    VerifiedCli,
    VerifiedUiMain,
    VerifiedNmh,
    Unverified,
}

#[cfg(windows)]
fn classify_pipe_peer(
    peer: Option<&PipePeerInfo>,
    claimed: zing_ipc::ClientKind,
    policy: PipePeerPolicy,
) -> PipePeerTrust {
    let Some(info) = peer else {
        return PipePeerTrust::Unverified;
    };
    if policy == PipePeerPolicy::TrustSameProcessForTest && info.pid == std::process::id() {
        return match claimed {
            zing_ipc::ClientKind::Cli => PipePeerTrust::VerifiedCli,
            zing_ipc::ClientKind::UiMain => PipePeerTrust::VerifiedUiMain,
            zing_ipc::ClientKind::NmhChrome | zing_ipc::ClientKind::NmhFirefox => {
                PipePeerTrust::VerifiedNmh
            }
            zing_ipc::ClientKind::UiBasket | zing_ipc::ClientKind::UiDialog => {
                PipePeerTrust::Unverified
            }
        };
    }

    let Some(ref raw_exe) = info.exe_path else {
        return PipePeerTrust::Unverified;
    };
    let canon_exe = std::fs::canonicalize(raw_exe).unwrap_or_else(|_| raw_exe.clone());
    let Some(fname) = canon_exe.file_name().and_then(|s| s.to_str()) else {
        return PipePeerTrust::Unverified;
    };
    let lower_name = fname.to_ascii_lowercase();

    let server_dir = std::env::current_exe()
        .ok()
        .and_then(|p| std::fs::canonicalize(p).ok())
        .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
    let same_install_dir = match (server_dir.as_deref(), canon_exe.parent()) {
        (Some(srv_d), Some(peer_d)) => {
            srv_d == peer_d
                || std::fs::canonicalize(srv_d.join("bin"))
                    .ok()
                    .as_deref()
                    == Some(peer_d)
                || std::fs::canonicalize(peer_d.join("bin"))
                    .ok()
                    .as_deref()
                    == Some(srv_d)
        }
        _ => false,
    };
    if !same_install_dir {
        return PipePeerTrust::Unverified;
    }

    match lower_name.as_str() {
        "zing.exe" | "idmctl.exe" | "zing-cli.exe" => PipePeerTrust::VerifiedCli,
        "zing-desktop.exe" => PipePeerTrust::VerifiedUiMain,
        "zing-nmh.exe" => PipePeerTrust::VerifiedNmh,
        _ => PipePeerTrust::Unverified,
    }
}

/// Hosts the local Windows Named Pipe JSON-RPC server backed by `DownloadEngine`.
#[cfg(windows)]
pub async fn serve_named_pipe(
    pipe_name: String,
    engine: Arc<DownloadEngine>,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    serve_named_pipe_with_timeout(
        pipe_name,
        engine,
        shutdown,
        DEFAULT_PIPE_CLIENT_IDLE_TIMEOUT,
    )
    .await
}

/// Test-only Named Pipe server allowing same-PID Cargo integration tests to exercise `Cli`/`UiMain`.
#[cfg(windows)]
#[doc(hidden)]
pub async fn serve_named_pipe_for_test(
    pipe_name: String,
    engine: Arc<DownloadEngine>,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    let server = PipeServer::bind(pipe_name)?;
    serve_bound_named_pipe_with_policy(
        server,
        engine,
        shutdown,
        DEFAULT_PIPE_CLIENT_IDLE_TIMEOUT,
        PipePeerPolicy::TrustSameProcessForTest,
    )
    .await
}

/// Hosts an already-bound Windows Named Pipe JSON-RPC server backed by `DownloadEngine`.
/// Allows callers (such as `zing-desktop`) to bind the pipe synchronously during early boot
/// before spawning the accept loop.
#[cfg(windows)]
pub async fn serve_bound_named_pipe(
    server: PipeServer,
    engine: Arc<DownloadEngine>,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    serve_bound_named_pipe_with_timeout(
        server,
        engine,
        shutdown,
        DEFAULT_PIPE_CLIENT_IDLE_TIMEOUT,
    )
    .await
}

/// Hosts the Windows Named Pipe JSON-RPC server with a configurable per-client idle read/write
/// timeout so half-written frames or stalled peers cannot leak handles or Tokio tasks.
#[cfg(windows)]
pub async fn serve_named_pipe_with_timeout(
    pipe_name: String,
    engine: Arc<DownloadEngine>,
    shutdown: CancellationToken,
    idle_timeout: Duration,
) -> std::io::Result<()> {
    let server = PipeServer::bind(pipe_name)?;
    serve_bound_named_pipe_with_timeout(server, engine, shutdown, idle_timeout).await
}

#[cfg(windows)]
fn pipe_rpc_timeout(client: zing_ipc::ClientKind, method: &str) -> Duration {
    if matches!(
        client,
        zing_ipc::ClientKind::NmhChrome | zing_ipc::ClientKind::NmhFirefox
    ) {
        return match method {
            "ext.get_status" | "ext.get_refresh_watchers" | "system.ping" => {
                Duration::from_millis(2000)
            }
            "ext.report_media_stream" | "media.probe_manifest" | "media.probe_playlist" => {
                Duration::from_secs(40)
            }
            "ext.intercept_download"
            | "ext.open_add_dialog"
            | "download.add"
            | "download.add_batch"
            | "download.refresh_address"
            | "system.focus_ui" => Duration::from_millis(8500),
            _ => Duration::from_secs(10),
        };
    }
    Duration::from_secs(60)
}

/// Hosts an already-bound Windows Named Pipe JSON-RPC server with a configurable idle timeout.
#[cfg(windows)]
pub async fn serve_bound_named_pipe_with_timeout(
    server: PipeServer,
    engine: Arc<DownloadEngine>,
    shutdown: CancellationToken,
    idle_timeout: Duration,
) -> std::io::Result<()> {
    serve_bound_named_pipe_with_policy(
        server,
        engine,
        shutdown,
        idle_timeout,
        PipePeerPolicy::StrictExecutable,
    )
    .await
}

#[cfg(windows)]
pub async fn serve_bound_named_pipe_with_policy(
    mut server: PipeServer,
    engine: Arc<DownloadEngine>,
    shutdown: CancellationToken,
    idle_timeout: Duration,
    peer_policy: PipePeerPolicy,
) -> std::io::Result<()> {
    let started_at = Instant::now();
    let client_permits = Arc::new(tokio::sync::Semaphore::new(128));

    loop {
        let conn = tokio::select! {
            _ = shutdown.cancelled() => break,
            res = server.accept() => match res {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("transient Named Pipe accept error (continuing): {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
        };

        let Ok(permit) = client_permits.clone().try_acquire_owned() else {
            tracing::warn!("Named Pipe client capacity reached (128); dropping excess connection");
            drop(conn);
            continue;
        };

        let peer_info = query_pipe_peer_info(&conn);
        let engine = engine.clone();
        let shutdown_clone = shutdown.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let mut stream = conn;
            loop {
                let read_res = tokio::select! {
                    biased;
                    _ = shutdown_clone.cancelled() => break,
                    res = tokio::time::timeout(idle_timeout, read_frame(&mut stream)) => res,
                };
                let msg = match read_res {
                    Ok(Ok(Some(msg))) => msg,
                    // Clean EOF, malformed/truncated/oversized frame, or idle timeout -> close.
                    Ok(Ok(None)) | Ok(Err(_)) | Err(_) => break,
                };

                let WireMessage::Req {
                    v,
                    id,
                    client,
                    method,
                    params,
                } = msg
                else {
                    // Close immediately on unexpected non-Req frames so peers cannot reset idle timers.
                    break;
                };

                if v != zing_ipc::PROTOCOL_VERSION {
                    let frame = WireMessage::err_response(
                        id,
                        RpcError::new(
                            ErrorCode::InvalidParams,
                            format!(
                                "unsupported IPC protocol version {v} (expected {})",
                                zing_ipc::PROTOCOL_VERSION
                            ),
                            false,
                        ),
                    );
                    let _ = tokio::time::timeout(
                        idle_timeout.min(Duration::from_secs(2)),
                        write_frame(&mut stream, &frame),
                    )
                    .await;
                    break;
                }

                let peer_trust = classify_pipe_peer(peer_info.as_ref(), client, peer_policy);
                let reply = match tokio::time::timeout(
                    pipe_rpc_timeout(client, &method),
                    dispatch_pipe_rpc_with_peer(
                        &engine,
                        client,
                        peer_trust,
                        &method,
                        params,
                        started_at,
                        &shutdown_clone,
                    ),
                )
                .await
                {
                    Ok(res) => res,
                    Err(_) => Err(RpcError::new(
                        ErrorCode::InternalError,
                        format!("IPC RPC '{method}' timed out"),
                        true,
                    )),
                };
                let frame = match reply {
                    Ok(val) => WireMessage::ok_response(id, val),
                    Err(err) => WireMessage::err_response(id, err),
                };
                let write_timeout = if shutdown_clone.is_cancelled() {
                    idle_timeout.min(Duration::from_secs(2))
                } else {
                    idle_timeout
                };
                let write_res =
                    tokio::time::timeout(write_timeout, write_frame(&mut stream, &frame)).await;
                if !matches!(write_res, Ok(Ok(())))
                    || peer_trust == PipePeerTrust::Unverified
                    || shutdown_clone.is_cancelled()
                {
                    break;
                }
            }
        });
    }

    Ok(())
}

#[derive(Debug, Deserialize)]
struct ProbeParams {
    url: String,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    cookies: Vec<CookieSpec>,
    #[serde(default)]
    proxy: Option<ProxyConfig>,
    #[serde(default)]
    ftp_mode: FtpMode,
}

#[derive(Debug, Deserialize)]
struct AddBatchParams {
    items: Vec<AddDownloadParams>,
    #[serde(default)]
    queue_id: Option<String>,
    #[serde(default)]
    naming_pattern: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct ListParams {
    #[serde(default)]
    filter_state: Option<DownloadState>,
    #[serde(default)]
    category: Option<CategoryKind>,
    #[serde(default)]
    queue_id: Option<String>,
    #[serde(default)]
    search: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

/// Strict RPC method allowlist for browser Native Messaging Host (`zing-nmh`) callers.
pub fn is_nmh_method_allowed(method: &str) -> bool {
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

const MAX_EXTERNAL_BATCH_ITEMS: usize = 200;

/// Strict RPC method allowlist for external Windows Named Pipe callers (CLI & NMH).
///
/// Privileged UI-only RPCs (`settings.*`, `zip.extract`, `queue.upsert`/`update`/`delete`,
/// `grabber.*`, `category.upsert`/`delete`, `credential.*`, `tools.*`, `batch.*`) are ONLY
/// accessible via in-process Tauri commands calling [`dispatch_rpc`] directly.
pub fn is_pipe_method_allowed(client: zing_ipc::ClientKind, method: &str) -> bool {
    match client {
        zing_ipc::ClientKind::NmhChrome | zing_ipc::ClientKind::NmhFirefox => {
            is_nmh_method_allowed(method)
        }
        zing_ipc::ClientKind::UiMain => matches!(
            method,
            "system.ping" | "system.focus_ui" | "system.open_torrent_inputs"
        ),
        zing_ipc::ClientKind::UiBasket | zing_ipc::ClientKind::UiDialog => false,
        zing_ipc::ClientKind::Cli => {
            is_nmh_method_allowed(method)
                || matches!(
                    method,
                    "system.shutdown"
                        | "system.open_torrent_inputs"
                        | "download.get"
                        | "download.list"
                        | "download.pause"
                        | "download.resume"
                        | "download.remove"
                        | "download.set_speed_limit"
                        | "queue.start"
                        | "queue.list"
                        | "zip.preview"
                        | "torrent.preview"
                        | "torrent.set_file_selection"
                        | "torrent.start_seeding"
                        | "torrent.stop_seeding"
                )
        }
    }
}

/// Checks both the claimed [`ClientKind`] allowlist AND the OS-verified [`PipePeerTrust`].
pub fn is_pipe_method_allowed_for_peer(
    client: zing_ipc::ClientKind,
    peer_trust: PipePeerTrust,
    method: &str,
) -> bool {
    match client {
        zing_ipc::ClientKind::Cli => {
            peer_trust == PipePeerTrust::VerifiedCli && is_pipe_method_allowed(client, method)
        }
        zing_ipc::ClientKind::UiMain => {
            peer_trust == PipePeerTrust::VerifiedUiMain && is_pipe_method_allowed(client, method)
        }
        zing_ipc::ClientKind::NmhChrome | zing_ipc::ClientKind::NmhFirefox => {
            peer_trust == PipePeerTrust::VerifiedNmh && is_nmh_method_allowed(method)
        }
        zing_ipc::ClientKind::UiBasket | zing_ipc::ClientKind::UiDialog => false,
    }
}

fn validate_external_add_params(
    client: zing_ipc::ClientKind,
    p: &AddDownloadParams,
) -> Result<(), RpcError> {
    if p.conflict_policy == zing_ipc::ConflictPolicy::Overwrite {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "conflict_policy 'overwrite' is not permitted over external IPC",
            false,
        ));
    }
    if p.session_token.is_some() {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            "session_token is not permitted over external IPC",
            false,
        ));
    }
    if matches!(
        client,
        zing_ipc::ClientKind::NmhChrome | zing_ipc::ClientKind::NmhFirefox
    ) {
        if p.conflict_policy == zing_ipc::ConflictPolicy::ResumeExisting {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "conflict_policy 'resume_existing' is not permitted from browser Native Messaging",
                false,
            ));
        }
        if p.save_dir_override.is_some() {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "save_dir_override is not permitted from browser Native Messaging",
                false,
            ));
        }
        if p.proxy.is_some() {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "proxy override is not permitted from browser Native Messaging",
                false,
            ));
        }
        if p.torrent_selection.is_some() {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "torrent_selection is not permitted in download.add from browser Native Messaging",
                false,
            ));
        }
        let trimmed = p.url.trim_start();
        let lower_prefix: String = trimmed.chars().take(12).collect::<String>().to_ascii_lowercase();
        if crate::torrent::is_magnet_uri(trimmed)
            || crate::torrent::is_torrent_file_url(trimmed)
            || lower_prefix.starts_with("torrent://")
            || lower_prefix.starts_with("file://")
        {
            return Err(RpcError::new(
                ErrorCode::InvalidParams,
                "magnet/torrent/file URLs are not permitted in download.add from browser Native Messaging",
                false,
            ));
        }
    }
    Ok(())
}

/// Dispatches a JSON-RPC method received over the external Windows Named Pipe,
/// verifying both OS peer executable trust (`GetNamedPipeClientProcessId`) and parameter limits.
pub async fn dispatch_pipe_rpc_with_peer(
    engine: &DownloadEngine,
    client: zing_ipc::ClientKind,
    peer_trust: PipePeerTrust,
    method: &str,
    params: Value,
    started_at: Instant,
    shutdown: &CancellationToken,
) -> Result<Value, RpcError> {
    if !is_pipe_method_allowed_for_peer(client, peer_trust, method) {
        return Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("method '{method}' is not permitted for client '{client:?}' over external IPC"),
            false,
        ));
    }

    let is_nmh = matches!(
        client,
        zing_ipc::ClientKind::NmhChrome | zing_ipc::ClientKind::NmhFirefox
    );

    match method {
        "download.add" => {
            let parsed: AddDownloadParams = serde_json::from_value(params.clone())
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            validate_external_add_params(client, &parsed)?;
        }
        "download.add_batch" => {
            let parsed: AddBatchParams = serde_json::from_value(params.clone())
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            if parsed.items.len() > MAX_EXTERNAL_BATCH_ITEMS {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    format!(
                        "download.add_batch exceeds maximum of {MAX_EXTERNAL_BATCH_ITEMS} items"
                    ),
                    false,
                ));
            }
            for item in &parsed.items {
                validate_external_add_params(client, item)?;
            }
        }
        "download.probe" | "media.probe_manifest" | "media.probe_playlist" => {
            if params.get("session_token").is_some_and(|v| !v.is_null()) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "session_token is not permitted over external IPC",
                    false,
                ));
            }
            if is_nmh && params.get("proxy").is_some_and(|v| !v.is_null()) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "proxy override is not permitted from browser Native Messaging",
                    false,
                ));
            }
        }
        "download.refresh_address" if is_nmh => {
            let has_new_url = params
                .get("new_url")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.trim().is_empty());
            if !has_new_url {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "download.refresh_address requires 'new_url' from browser Native Messaging",
                    false,
                ));
            }
            let target_id = parse_uuid_field(&params, "id")?;
            if !engine.is_link_refresh_armed_async(target_id).await {
                return Err(RpcError::new(
                    ErrorCode::InvalidStateTransition,
                    "download is not armed for browser link refresh",
                    false,
                ));
            }
        }
        _ => {}
    }

    dispatch_rpc(engine, method, params, started_at, shutdown).await
}

/// Dispatches a JSON-RPC method received over the external Windows Named Pipe.
///
/// Enforces a strict method allowlist and parameter restrictions so neither browser extensions
/// nor external local pipe clients can invoke privileged UI-only operations (such as modifying
/// antivirus/tool paths, reading proxy secrets, extracting ZIPs to arbitrary folders, or
/// scheduling OS power actions).
pub async fn dispatch_pipe_rpc(
    engine: &DownloadEngine,
    client: zing_ipc::ClientKind,
    method: &str,
    params: Value,
    started_at: Instant,
    shutdown: &CancellationToken,
) -> Result<Value, RpcError> {
    let default_trust = match client {
        zing_ipc::ClientKind::Cli => PipePeerTrust::VerifiedCli,
        zing_ipc::ClientKind::UiMain => PipePeerTrust::VerifiedUiMain,
        zing_ipc::ClientKind::NmhChrome | zing_ipc::ClientKind::NmhFirefox => {
            PipePeerTrust::VerifiedNmh
        }
        zing_ipc::ClientKind::UiBasket | zing_ipc::ClientKind::UiDialog => {
            PipePeerTrust::Unverified
        }
    };
    dispatch_pipe_rpc_with_peer(
        engine,
        client,
        default_trust,
        method,
        params,
        started_at,
        shutdown,
    )
    .await
}

fn redact_proxy_json_value(proxy_val: &mut Value) {
    let Some(obj) = proxy_val.as_object_mut() else {
        return;
    };
    let has_pw = obj
        .get("password")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    obj.insert("password".to_string(), Value::Null);
    obj.insert("has_password".to_string(), Value::Bool(has_pw));
    if let Some(fallbacks) = obj.get_mut("fallback_proxies").and_then(Value::as_array_mut) {
        for fb in fallbacks {
            redact_proxy_json_value(fb);
        }
    }
}

fn redact_settings_json_for_ipc(settings_val: &mut Value) {
    if let Some(proxy_val) = settings_val.get_mut("default_proxy") {
        redact_proxy_json_value(proxy_val);
    }
}

/// Dispatches a single JSON-RPC method against `DownloadEngine`.
/// Invoked directly by trusted in-process Tauri UI commands; external Named Pipe clients are
/// gated through [`dispatch_pipe_rpc`].
pub async fn dispatch_rpc(
    engine: &DownloadEngine,
    method: &str,
    params: Value,
    started_at: Instant,
    shutdown: &CancellationToken,
) -> Result<Value, RpcError> {
    match method {
        "system.ping" => {
            let (ytdlp_available, ytdlp_version) = engine.ytdlp_status_async().await;
            let (quickjs_available, quickjs_version) = engine.quickjs_status_async().await;
            Ok(json!({
                "version": env!("CARGO_PKG_VERSION"),
                "pid": std::process::id(),
                "uptime_ms": started_at.elapsed().as_millis() as u64,
                "ffmpeg_available": engine.ffmpeg_available(),
                "ytdlp_available": ytdlp_available,
                "ytdlp_version": ytdlp_version,
                "quickjs_available": quickjs_available,
                "quickjs_version": quickjs_version,
            }))
        }
        "tools.status" => {
            let check_updates = parse_optional_bool(&params, "check_updates", false)?;
            let status = engine.tools_status_async(check_updates).await;
            serde_json::to_value(status)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "tools.install" => {
            #[derive(Deserialize)]
            struct ToolsInstallReq {
                tools: Vec<zing_ipc::MediaToolKind>,
            }
            let req: ToolsInstallReq = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            if req.tools.is_empty() {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "tools array must contain at least one tool ('ytdlp', 'ffmpeg', or 'quickjs')",
                    false,
                ));
            }
            let status = engine
                .install_tools_async(&req.tools)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(status)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "tools.cancel" => {
            let cancelled = engine.cancel_tools_install();
            Ok(json!({ "cancelled": cancelled }))
        }
        "system.focus_ui" => {
            let window = parse_optional_str(&params, "window")?.unwrap_or("main");
            engine.focus_ui(window).map_err(core_err_to_rpc)?;
            Ok(json!({ "ok": true }))
        }
        "system.open_torrent_inputs" => {
            #[derive(Deserialize)]
            struct OpenTorrentInputsReq {
                inputs: Vec<String>,
                #[serde(default = "default_open_torrent_source")]
                source: String,
                #[serde(default)]
                ephemeral_session: bool,
            }
            fn default_open_torrent_source() -> String {
                "cli_open".to_string()
            }
            let req: OpenTorrentInputsReq = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            if req.inputs.len() > 32 {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "too many torrent inputs (max 32)",
                    false,
                ));
            }
            let accepted = engine
                .open_torrent_inputs(&req.inputs, &req.source, req.ephemeral_session)
                .map_err(core_err_to_rpc)?;
            Ok(json!({ "accepted": accepted, "ok": true }))
        }
        "system.shutdown" => {
            let graceful_timeout_ms = params
                .get("graceful_timeout_ms")
                .and_then(Value::as_u64)
                .map(|ms| ms.min(30_000));
            shutdown.cancel();
            Ok(json!({ "ok": true, "graceful_timeout_ms": graceful_timeout_ms }))
        }
        "download.probe" => {
            let req: ProbeParams = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let result = engine
                .probe_download(
                    &req.url,
                    &req.headers,
                    &req.cookies,
                    req.proxy.as_ref(),
                    req.ftp_mode,
                )
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(result)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "download.add" => {
            let req: AddDownloadParams = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let item = engine
                .add_download_async(req)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "item": item }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "download.add_batch" => {
            let mut req: AddBatchParams = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            for (idx, item) in req.items.iter_mut().enumerate() {
                if let Some(ref qid) = req.queue_id
                    && item.queue_id == "main"
                {
                    item.queue_id = qid.clone();
                }
                if item.filename_override.is_none()
                    && let Some(ref pat) = req.naming_pattern
                {
                    let n = (idx + 1).to_string();
                    item.filename_override = Some(
                        pat.replace("{index}", &n)
                            .replace("{n}", &n),
                    );
                }
            }
            let added = engine
                .add_batch_async(req.items)
                .await
                .map_err(core_err_to_rpc)?;
            let added_ids: Vec<Uuid> = added.iter().map(|i| i.id).collect();
            serde_json::to_value(json!({ "added_ids": added_ids, "items": added }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "download.list" => {
            let req: ListParams = if params.is_null() {
                ListParams::default()
            } else {
                serde_json::from_value(params)
                    .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?
            };
            let cursor = match req.cursor {
                Some(raw) if !raw.trim().is_empty() => Some(
                    Uuid::parse_str(raw.trim()).map_err(|e| {
                        RpcError::new(
                            ErrorCode::InvalidParams,
                            format!("invalid cursor '{raw}': {e}"),
                            false,
                        )
                    })?,
                ),
                _ => None,
            };
            let query = ListDownloadsQuery {
                filter_state: req.filter_state,
                category: req.category,
                queue_id: req.queue_id,
                search: req.search,
                cursor,
                limit: req.limit,
            };
            let (items, next_cursor) = engine
                .list_downloads_filtered_async(query)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "items": items, "next_cursor": next_cursor }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "download.get" => {
            let id = parse_uuid_field(&params, "id")?;
            let item = engine
                .get_download_async(id)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "item": item }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "download.inspect" => {
            let id = parse_uuid_field(&params, "id")?;
            let detail = engine
                .inspect_download_async(id)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(detail)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "download.pause" => {
            let ids = parse_uuid_array(&params, "ids")?;
            for id in &ids {
                engine.pause(*id).await.map_err(core_err_to_rpc)?;
            }
            Ok(json!({ "updated": ids }))
        }
        "download.resume" => {
            let ids = parse_uuid_array(&params, "ids")?;
            let force = parse_optional_bool(&params, "force", true)?;
            for id in &ids {
                engine
                    .resume_async(*id, force)
                    .await
                    .map_err(core_err_to_rpc)?;
            }
            Ok(json!({ "updated": ids }))
        }
        "download.retry" => {
            let ids = parse_uuid_array(&params, "ids")?;
            for id in &ids {
                engine.retry_async(*id).await.map_err(core_err_to_rpc)?;
            }
            Ok(json!({ "updated": ids }))
        }
        "download.pause_all" => {
            let updated = engine.pause_all_async().await.map_err(core_err_to_rpc)?;
            Ok(json!({ "updated": updated }))
        }
        "download.resume_all" => {
            let updated = engine.resume_all_async().await.map_err(core_err_to_rpc)?;
            Ok(json!({ "updated": updated }))
        }
        "download.move_to_queue" => {
            let ids = parse_uuid_array(&params, "ids")?;
            let queue_id = params
                .get("queue_id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::InvalidParams, "missing 'queue_id'", false)
                })?;
            let mut updated = Vec::with_capacity(ids.len());
            for id in ids {
                let item = engine
                    .move_download_to_queue_async(id, queue_id)
                    .await
                    .map_err(core_err_to_rpc)?;
                updated.push(item);
            }
            serde_json::to_value(json!({ "items": updated }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "download.arm_link_refresh" => {
            let id = parse_uuid_field(&params, "id")?;
            let watcher = engine
                .arm_link_refresh_async(id)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "watcher": watcher }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "download.refresh_address" => {
            let id = parse_uuid_field(&params, "id")?;
            let new_url = parse_optional_str(&params, "new_url")?
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let headers: Option<HashMap<String, String>> = params
                .get("headers")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let cookies: Option<Vec<CookieSpec>> = params
                .get("cookies")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let resume = parse_optional_bool(&params, "resume", true)?;
            let ephemeral_session = parse_optional_bool(&params, "ephemeral_session", false)?;
            let item = engine
                .refresh_download_address_with_ephemeral_async(
                    id,
                    new_url,
                    headers,
                    cookies,
                    resume,
                    ephemeral_session,
                )
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "item": item }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "ext.intercept_download" => {
            let req: zing_ipc::ExtInterceptParams = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let res = engine
                .ext_intercept_download_async(req)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(res)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "ext.get_refresh_watchers" => {
            let watchers = engine.list_refresh_watchers();
            serde_json::to_value(json!({ "watchers": watchers }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "ext.open_add_dialog" => {
            let req: ExtOpenAddDialogParams = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            engine
                .open_add_dialog_prompt(req)
                .map_err(core_err_to_rpc)?;
            Ok(json!({ "ok": true }))
        }
        "ext.report_media_stream" => {
            let req: ExtReportMediaStreamParams = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let summary = engine
                .report_media_stream_async(req)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(summary)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "media.probe_manifest" => {
            #[derive(Deserialize)]
            struct MediaProbeReq {
                url: String,
                #[serde(default)]
                stream_type: Option<MediaStreamKind>,
                #[serde(default)]
                title: Option<String>,
                #[serde(default)]
                headers: HashMap<String, String>,
                #[serde(default)]
                cookies: Vec<CookieSpec>,
                #[serde(default)]
                proxy: Option<ProxyConfig>,
                #[serde(default)]
                ephemeral_session: bool,
                #[serde(default)]
                session_token: Option<String>,
            }
            let mut req: MediaProbeReq = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            if let Some(ref token) = req.session_token
                && let Some((stashed_headers, stashed_cookies, stashed_ephemeral)) =
                    engine.peek_prompt_session(token.trim())
            {
                if req.headers.is_empty() {
                    req.headers = stashed_headers;
                }
                if req.cookies.is_empty() {
                    req.cookies = stashed_cookies;
                }
                if stashed_ephemeral {
                    req.ephemeral_session = true;
                }
            }
            let summary = engine
                .probe_media_manifest_with_privacy_async(
                    &req.url,
                    req.stream_type,
                    req.title.as_deref(),
                    &req.headers,
                    &req.cookies,
                    req.proxy.as_ref(),
                    req.ephemeral_session,
                )
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(summary)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "media.probe_playlist" => {
            #[derive(Deserialize)]
            struct PlaylistProbeReq {
                url: String,
                #[serde(default)]
                headers: HashMap<String, String>,
                #[serde(default)]
                cookies: Vec<CookieSpec>,
                #[serde(default)]
                proxy: Option<ProxyConfig>,
                #[serde(default)]
                ephemeral_session: bool,
            }
            let req: PlaylistProbeReq = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let summary = engine
                .probe_media_playlist_with_privacy_async(
                    &req.url,
                    &req.headers,
                    &req.cookies,
                    req.proxy.as_ref(),
                    req.ephemeral_session,
                )
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(summary)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "ext.get_status" => {
            let settings = engine
                .get_settings_async()
                .await
                .map_err(core_err_to_rpc)?;
            let (active_count, global_bps) = engine.live_transfer_stats();
            let watchers = engine.list_refresh_watchers();
            serde_json::to_value(json!({
                "connected": true,
                "version": env!("CARGO_PKG_VERSION"),
                "theme": settings.theme,
                "accent_hex": settings.accent_hex,
                "active_count": active_count,
                "global_bps": global_bps,
                "capture_extensions": settings.capture_extensions,
                "bypass_domains": settings.bypass_domains,
                "refresh_watchers": watchers,
            }))
            .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "download.remove" => {
            let ids = parse_uuid_array(&params, "ids")?;
            let delete_files = parse_optional_bool(&params, "delete_files", false)?;
            for id in &ids {
                engine
                    .remove(*id, delete_files)
                    .await
                    .map_err(core_err_to_rpc)?;
            }
            Ok(json!({ "removed": ids }))
        }
        "download.set_speed_limit" => {
            let bps = parse_optional_u64(&params, "bps")?;
            if let Some(id_val) = parse_optional_str(&params, "id")? {
                let id = Uuid::parse_str(id_val)
                    .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
                engine
                    .set_download_speed_limit_async(id, bps)
                    .await
                    .map_err(core_err_to_rpc)?;
            } else {
                engine.set_global_speed_limit(bps);
            }
            Ok(json!({ "ok": true }))
        }
        "download.set_connections" => {
            let id = parse_uuid_field(&params, "id")?;
            let max_conns_raw = parse_optional_u64(&params, "max_connections")?.ok_or_else(|| {
                RpcError::new(ErrorCode::InvalidParams, "missing 'max_connections'", false)
            })?;
            if !(1..=32).contains(&max_conns_raw) {
                return Err(RpcError::new(
                    ErrorCode::InvalidParams,
                    "max_connections must be between 1 and 32",
                    false,
                ));
            }
            engine
                .set_download_connections_async(id, max_conns_raw as u32)
                .await
                .map_err(core_err_to_rpc)?;
            Ok(json!({ "ok": true }))
        }
        "telemetry.set_mode" => {
            let mode_val = params.get("mode").cloned().ok_or_else(|| {
                RpcError::new(ErrorCode::InvalidParams, "missing 'mode'", false)
            })?;
            let mode: TelemetryMode = serde_json::from_value(mode_val)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            engine.set_telemetry_mode(mode);

            if let Some(inspected_val) = params.get("inspected_id") {
                if inspected_val.is_null() {
                    engine.set_inspected_download(None);
                } else if let Some(s) = inspected_val.as_str() {
                    let id = Uuid::parse_str(s).map_err(|e| {
                        RpcError::new(ErrorCode::InvalidParams, e.to_string(), false)
                    })?;
                    engine.set_inspected_download(Some(id));
                } else {
                    return Err(RpcError::new(
                        ErrorCode::InvalidParams,
                        "'inspected_id' must be a UUID string or null",
                        false,
                    ));
                }
            }
            serde_json::to_value(json!({ "ok": true, "mode": mode }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "queue.start" => {
            let queue_id = parse_optional_str(&params, "queue_id")?.unwrap_or("main");
            let (queue, started) = engine
                .start_queue_with_state(queue_id)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "queue": queue, "started_ids": started }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "queue.stop" => {
            let queue_id = parse_optional_str(&params, "queue_id")?.unwrap_or("main");
            let queue = engine
                .stop_queue_with_state(queue_id)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "queue": queue, "ok": true }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "queue.list" => {
            let queues = engine.list_queues_async().await.map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "queues": queues }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "queue.update" | "queue.upsert" => {
            let cfg: zing_ipc::QueueConfig = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let queue = engine
                .upsert_queue_async(cfg)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "queue": queue, "ok": true }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "queue.cancel_post_action" => {
            let queue_id = parse_optional_str(&params, "queue_id")?.unwrap_or("main");
            let cancelled = engine.cancel_post_queue_action(queue_id);
            Ok(json!({ "cancelled": cancelled }))
        }
        "queue.delete" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'id'", false))?;
            engine
                .delete_queue_async(id)
                .await
                .map_err(core_err_to_rpc)?;
            Ok(json!({ "ok": true }))
        }
        "scheduler.list_downloads" => {
            let queue_id = parse_optional_str(&params, "queue_id")?.map(str::to_string);
            let items = engine
                .list_scheduled_downloads_async(queue_id)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "items": items }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "scheduler.schedule_download" => {
            let p: zing_ipc::CreateScheduledDownloadParams = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let item = engine
                .schedule_download_async(p)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "item": item }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "scheduler.cancel_download" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'id'", false))?;
            engine
                .cancel_scheduled_download_async(id)
                .await
                .map_err(core_err_to_rpc)?;
            Ok(json!({ "ok": true }))
        }
        "settings.get" => {
            let settings = engine
                .get_settings_async()
                .await
                .map_err(core_err_to_rpc)?;
            let mut val = serde_json::to_value(settings)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))?;
            redact_settings_json_for_ipc(&mut val);
            Ok(val)
        }
        "settings.update" => {
            let settings = engine
                .update_settings_async(params)
                .await
                .map_err(core_err_to_rpc)?;
            let mut val = serde_json::to_value(settings)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))?;
            redact_settings_json_for_ipc(&mut val);
            Ok(val)
        }
        "category.list" => {
            let categories = engine
                .list_categories_async()
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "categories": categories }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "category.upsert" => {
            let rule: zing_ipc::CategoryRule = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            engine
                .upsert_category_async(rule)
                .await
                .map_err(core_err_to_rpc)?;
            Ok(json!({ "ok": true }))
        }
        "category.delete" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'id'", false))?;
            engine
                .delete_category_async(id)
                .await
                .map_err(core_err_to_rpc)?;
            Ok(json!({ "ok": true }))
        }
        "batch.expand" => {
            let pattern = params
                .get("pattern")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::InvalidParams, "missing 'pattern'", false)
                })?;
            let items = crate::batch::expand_url_pattern(pattern).map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "items": items }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "batch.parse_ef2" => {
            let content = params
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::InvalidParams, "missing 'content'", false)
                })?;
            let entries = crate::batch::import_ef2(content).map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "entries": entries }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "batch.format_ef2" => {
            let entries: Vec<zing_ipc::Ef2Entry> = serde_json::from_value(
                params
                    .get("entries")
                    .cloned()
                    .unwrap_or_else(|| Value::Array(Vec::new())),
            )
            .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let content = crate::batch::export_ef2(&entries);
            Ok(json!({ "content": content }))
        }
        "zip.preview" => {
            let url = params
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'url'", false))?;
            let preview = engine
                .preview_remote_zip(url, &Default::default(), &[])
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(preview)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "zip.extract" => {
            let dest_dir = params
                .get("dest_dir")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::InvalidParams, "missing 'dest_dir'", false)
                })?;
            let root = std::path::PathBuf::from(dest_dir);

            if let Some(token) = params.get("preview_token").and_then(Value::as_str)
                && let Some(raw_indices) = params.get("entry_indices")
            {
                let entry_indices: Vec<usize> = serde_json::from_value(raw_indices.clone())
                    .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
                let paths = engine
                    .extract_remote_zip_by_token_to_dir(token, &entry_indices, &root)
                    .await
                    .map_err(core_err_to_rpc)?;
                let extracted: Vec<String> = paths
                    .into_iter()
                    .map(|p| p.to_string_lossy().to_string())
                    .collect();
                return Ok(json!({ "extracted_paths": extracted }));
            }

            let url = params
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'url'", false))?;
            let entries: Vec<zing_ipc::ZipEntryInfo> = serde_json::from_value(
                params
                    .get("entries")
                    .cloned()
                    .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'entries'", false))?,
            )
            .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            crate::zip_preview::validate_zip_extract_batch(&entries).map_err(core_err_to_rpc)?;
            let mut extracted = Vec::with_capacity(entries.len());
            for entry in &entries {
                let path = engine
                    .extract_remote_zip_entry_to_dir(url, &Default::default(), &[], entry, &root)
                    .await
                    .map_err(core_err_to_rpc)?;
                extracted.push(path.to_string_lossy().to_string());
            }
            Ok(json!({ "extracted_paths": extracted }))
        }
        "grabber.list" => {
            let projects = engine
                .list_grabber_projects_async()
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "projects": projects }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "grabber.upsert" => {
            let project: zing_ipc::GrabberProject = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let saved = engine
                .upsert_grabber_project_async(project)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "project": saved }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "grabber.delete" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'id'", false))?;
            engine
                .delete_grabber_project_async(id)
                .await
                .map_err(core_err_to_rpc)?;
            Ok(json!({ "ok": true }))
        }
        "grabber.assets" => {
            let project_id = params
                .get("project_id")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::InvalidParams, "missing 'project_id'", false)
                })?;
            let assets = engine
                .list_grabber_assets_async(project_id)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "assets": assets }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "grabber.run" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'id'", false))?;
            let wait = parse_optional_bool(&params, "wait", false)?;
            if wait {
                let report = engine
                    .run_grabber_project_async(id)
                    .await
                    .map_err(core_err_to_rpc)?;
                serde_json::to_value(report)
                    .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
            } else {
                let project = engine
                    .start_grabber_project_background(id)
                    .await
                    .map_err(core_err_to_rpc)?;
                serde_json::to_value(json!({ "project": project, "started": true }))
                    .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
            }
        }
        "grabber.cancel" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'id'", false))?;
            let cancelled = engine.cancel_grabber_project(id);
            Ok(json!({ "cancelled": cancelled }))
        }
        "sync.list" => {
            let items = engine
                .list_sync_items_async()
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "items": items }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "sync.upsert" => {
            let item: zing_ipc::SyncTrackedUrl = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let saved = engine
                .upsert_sync_item_async(item)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(json!({ "item": saved }))
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "sync.delete" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'id'", false))?;
            engine
                .delete_sync_item_async(id)
                .await
                .map_err(core_err_to_rpc)?;
            Ok(json!({ "ok": true }))
        }
        "sync.run_now" => {
            let id = params
                .get("id")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'id'", false))?;
            let outcome = engine
                .run_sync_item_async(id)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(outcome)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "torrent.preview" => {
            #[derive(Default, Deserialize)]
            #[serde(default)]
            struct TorrentPreviewParams {
                input: Option<String>,
                url: Option<String>,
                torrent_base64: Option<String>,
                headers: HashMap<String, String>,
                cookies: Vec<CookieSpec>,
                proxy: Option<ProxyConfig>,
                ephemeral_session: bool,
            }
            let p: TorrentPreviewParams = serde_json::from_value(params)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let preview = engine
                .preview_torrent_with_options_async(
                    p.input.or(p.url),
                    p.torrent_base64,
                    p.headers,
                    p.cookies,
                    p.proxy,
                    p.ephemeral_session,
                )
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(preview)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "torrent.set_file_selection" => {
            let id = parse_uuid_field(&params, "id")?;
            let indices: Vec<u32> = params
                .get("selected_indices")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?
                .ok_or_else(|| {
                    RpcError::new(ErrorCode::InvalidParams, "missing 'selected_indices'", false)
                })?;
            let summary = engine
                .set_torrent_file_selection_async(id, indices)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(summary)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "torrent.start_seeding" => {
            let id = parse_uuid_field(&params, "id")?;
            let seeding_policy: Option<zing_ipc::SeedingPolicy> = params
                .get("seeding_policy")
                .filter(|v| !v.is_null())
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let summary = engine
                .start_seeding_async(id, seeding_policy)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(summary)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "torrent.stop_seeding" => {
            let id = parse_uuid_field(&params, "id")?;
            let summary = engine
                .stop_seeding_async(id)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(summary)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        "torrent.set_seeding_policy" => {
            let id = parse_uuid_field(&params, "id")?;
            let raw_policy = params
                .get("seeding_policy")
                .cloned()
                .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, "missing 'seeding_policy'", false))?;
            let seeding_policy: zing_ipc::SeedingPolicy = serde_json::from_value(raw_policy)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))?;
            let summary = engine
                .set_torrent_seeding_policy_async(id, seeding_policy)
                .await
                .map_err(core_err_to_rpc)?;
            serde_json::to_value(summary)
                .map_err(|e| RpcError::new(ErrorCode::InternalError, e.to_string(), false))
        }
        _ => Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("unknown RPC method '{method}'"),
            false,
        )),
    }
}

fn parse_optional_bool(params: &Value, field: &str, default: bool) -> Result<bool, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(RpcError::new(
            ErrorCode::InvalidParams,
            format!("'{field}' must be a boolean"),
            false,
        )),
    }
}

fn parse_optional_u64(params: &Value, field: &str) -> Result<Option<u64>, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| {
            RpcError::new(
                ErrorCode::InvalidParams,
                format!("'{field}' must be a non-negative integer or null"),
                false,
            )
        }),
    }
}

fn parse_optional_str<'a>(params: &'a Value, field: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_str().map(Some).ok_or_else(|| {
            RpcError::new(
                ErrorCode::InvalidParams,
                format!("'{field}' must be a string or null"),
                false,
            )
        }),
    }
}

fn parse_uuid_field(params: &Value, field: &str) -> Result<Uuid, RpcError> {
    let raw = params
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new(ErrorCode::InvalidParams, format!("missing '{field}'"), false))?;
    Uuid::parse_str(raw)
        .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))
}

fn parse_uuid_array(params: &Value, field: &str) -> Result<Vec<Uuid>, RpcError> {
    let arr = params
        .get(field)
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RpcError::new(
                ErrorCode::InvalidParams,
                format!("missing '{field}' array"),
                false,
            )
        })?;
    arr.iter()
        .map(|v| {
            let s = v.as_str().ok_or_else(|| {
                RpcError::new(ErrorCode::InvalidParams, "UUID must be string", false)
            })?;
            Uuid::parse_str(s)
                .map_err(|e| RpcError::new(ErrorCode::InvalidParams, e.to_string(), false))
        })
        .collect()
}

fn core_err_to_rpc(err: CoreError) -> RpcError {
    let info = err.to_error_info(0);
    RpcError::new(info.code, info.message, err.is_retryable())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EngineConfig;
    use tempfile::TempDir;

    #[test]
    fn media_probe_pipe_rpc_timeout_allows_full_probe_budget() {
        for client in [
            zing_ipc::ClientKind::NmhChrome,
            zing_ipc::ClientKind::NmhFirefox,
        ] {
            assert_eq!(
                pipe_rpc_timeout(client, "ext.report_media_stream"),
                Duration::from_secs(40)
            );
            assert_eq!(
                pipe_rpc_timeout(client, "media.probe_manifest"),
                Duration::from_secs(40)
            );
            assert_eq!(
                pipe_rpc_timeout(client, "media.probe_playlist"),
                Duration::from_secs(40)
            );
        }
    }

    #[tokio::test]
    async fn rejects_malformed_optional_typed_rpc_params_with_invalid_params() {
        let tmp = TempDir::new().expect("tmp");
        let engine = DownloadEngine::new(EngineConfig::new(
            tmp.path().join("state.db"),
            tmp.path().to_path_buf(),
        ))
        .expect("engine");
        let shutdown = CancellationToken::new();
        let started_at = Instant::now();

        let err = dispatch_rpc(
            &engine,
            "download.set_speed_limit",
            json!({ "bps": "fast" }),
            started_at,
            &shutdown,
        )
        .await
        .expect_err("non-integer bps must fail with InvalidParams");
        assert_eq!(err.code, ErrorCode::InvalidParams);

        let neg_err = dispatch_rpc(
            &engine,
            "download.set_speed_limit",
            json!({ "bps": -10 }),
            started_at,
            &shutdown,
        )
        .await
        .expect_err("negative bps must fail with InvalidParams");
        assert_eq!(neg_err.code, ErrorCode::InvalidParams);

        let bad_bool = dispatch_rpc(
            &engine,
            "tools.status",
            json!({ "check_updates": "yes" }),
            started_at,
            &shutdown,
        )
        .await
        .expect_err("non-bool check_updates must fail with InvalidParams");
        assert_eq!(bad_bool.code, ErrorCode::InvalidParams);

        // Null clears the speed limit cleanly
        let ok = dispatch_rpc(
            &engine,
            "download.set_speed_limit",
            json!({ "bps": null }),
            started_at,
            &shutdown,
        )
        .await
        .expect("null bps clears speed limit");
        assert_eq!(ok["ok"], json!(true));

        engine.shutdown_graceful().await;
    }
}
