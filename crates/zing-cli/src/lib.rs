pub mod args;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_core::ipc_server::serve_named_pipe;
use zing_core::net::proxy::parse_proxy_url;
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{
    AddDownloadParams, ClientKind, DownloadState, DownloadSummary, IpcError, PipeClient,
    SingleInstanceGuard, StartMode, ZipArchivePreview, default_mutex_name, default_pipe_name,
};

use crate::args::{
    CliArgs, CliSubcommand, parse_category, parse_ftp_mode, parse_rate_limit,
};

const DAEMON_CONNECT_RETRY_TIMEOUT: Duration = Duration::from_secs(5);

/// Outcome returned by `execute_cli` for programmatic verification and CLI stdout reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliOutcome {
    ForwardedOverIpc {
        method: String,
        download_id: Option<Uuid>,
        started_ids: Vec<Uuid>,
    },
    ExecutedHeadless {
        download_id: Option<Uuid>,
        final_state: Option<DownloadState>,
        started_ids: Vec<Uuid>,
    },
    Listed(Vec<DownloadSummary>),
    ZipPreviewed(ZipArchivePreview),
    DaemonExited,
    NoOp,
}

enum ExecutionRoute {
    Ipc(PipeClient),
    Headless(SingleInstanceGuard),
}

/// Entrypoint invoked by both `zing` and `idmctl` binaries.
pub async fn run_from_env() -> Result<()> {
    let normalized = args::normalize_idm_args(std::env::args());
    let args = match <args::CliArgs as clap::Parser>::try_parse_from(normalized) {
        Ok(parsed) => parsed,
        Err(err)
            if matches!(
                err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) =>
        {
            err.print()?;
            return Ok(());
        }
        Err(err) => return Err(anyhow::Error::from(err)),
    };
    let silent = args.silent;
    let outcome = execute_cli(args).await?;

    if !silent {
        match outcome {
            CliOutcome::ForwardedOverIpc {
                method,
                download_id,
                started_ids,
            } => {
                if let Some(id) = download_id {
                    println!("Forwarded `{method}` to running Zing instance (id={id})");
                } else if !started_ids.is_empty() {
                    println!(
                        "Started {} queued download(s) in running Zing instance",
                        started_ids.len()
                    );
                } else {
                    println!("Forwarded `{method}` to running Zing instance");
                }
            }
            CliOutcome::ExecutedHeadless {
                download_id,
                final_state,
                started_ids,
            } => {
                if let Some(id) = download_id {
                    println!("Headless download {id} finished with state: {final_state:?}");
                } else if !started_ids.is_empty() {
                    println!("Headless queue finished ({} item(s))", started_ids.len());
                }
            }
            CliOutcome::Listed(items) => {
                for item in items {
                    println!(
                        "{}  {:12}  {}/{}  {}",
                        item.id,
                        format!("{:?}", item.state),
                        item.downloaded_bytes,
                        item.total_bytes
                            .map_or_else(|| "?".to_string(), |v| v.to_string()),
                        item.filename
                    );
                }
            }
            CliOutcome::ZipPreviewed(preview) => {
                println!(
                    "Remote ZIP ({}, fetched {}/{} bytes, zip64={}): {} entries",
                    preview.url,
                    preview.bytes_fetched,
                    preview.total_archive_bytes,
                    preview.is_zip64,
                    preview.entries.len()
                );
                for e in preview.entries {
                    println!(
                        "  [{:02}] {:10} -> {:10}  crc={:08x}  {}",
                        e.index, e.compressed_size, e.uncompressed_size, e.crc32, e.name
                    );
                }
            }
            CliOutcome::DaemonExited | CliOutcome::NoOp => {}
        }
    }

    Ok(())
}

/// Core CLI command dispatcher: enforces single-instance ownership via `SingleInstanceGuard`
/// before ever opening SQLite headlessly, and retries Named Pipe IPC on both `ERROR_PIPE_BUSY`
/// and `ERROR_FILE_NOT_FOUND` whenever another Zing instance already holds the mutex.
pub async fn execute_cli(args: CliArgs) -> Result<CliOutcome> {
    let pipe_name = args.pipe_name.clone().unwrap_or_else(default_pipe_name);
    let db_path = args.db_path.clone().unwrap_or_else(default_db_path);
    let default_save_dir = args
        .local_path
        .clone()
        .unwrap_or_else(default_downloads_dir);
    let mutex_name = mutex_name_for(&args, &pipe_name);
    let transfer_timeout = args.timeout_secs.map(Duration::from_secs);

    // Handle daemon subcommand directly (never forwards to itself).
    if matches!(args.command, Some(CliSubcommand::Daemon)) {
        let guard = SingleInstanceGuard::acquire(&mutex_name)
            .context("failed to acquire single-instance mutex")?;

        let mut cfg = EngineConfig::new(db_path.clone(), default_save_dir);
        if let Some(parent) = db_path.parent() {
            cfg.managed_tools_dir = Some(parent.join("bin"));
        }
        if let Some(lim) = &args.limit {
            cfg.global_speed_limit_bps = parse_rate_limit(lim)?;
        }
        if let Some(proxy_raw) = &args.proxy {
            cfg.default_proxy = Some(parse_proxy_url(proxy_raw)?);
        }

        let shutdown = CancellationToken::new();
        cfg.power_executor =
            zing_core::scheduler::WindowsPowerExecutor::with_shutdown(shutdown.clone());
        let engine = Arc::new(DownloadEngine::new_with_guard(cfg, guard)?);
        let shutdown_sig = shutdown.clone();
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            shutdown_sig.cancel();
        });

        serve_named_pipe(pipe_name, engine.clone(), shutdown).await?;
        engine.shutdown_graceful().await;
        return Ok(CliOutcome::DaemonExited);
    }

    // Validate arguments early before acquiring mutex or opening IPC/SQLite when possible.
    if args.command.is_none()
        && args.url.is_none()
        && !args.start_main_queue
        && args.limit.is_none()
        && !args.quit_after_done
    {
        bail!("No download URL (/d), queue action (/s), or subcommand specified. Run with --help.");
    }

    // Acquire either an active IPC connection to the running daemon OR the exclusive OS mutex
    // for headless SQLite access. Never open SQLite while another instance holds the mutex!
    let skip_pipe_probe = args.db_path.is_some() && args.pipe_name.is_none();
    let route = resolve_execution_route(
        &mutex_name,
        &pipe_name,
        DAEMON_CONNECT_RETRY_TIMEOUT,
        skip_pipe_probe,
    )
    .await?;

    // Handle explicit subcommands first.
    if let Some(sub) = &args.command {
        return match sub {
            CliSubcommand::List => match route {
                ExecutionRoute::Ipc(ipc_client) => {
                    let res = ipc_client
                        .call(ClientKind::Cli, "download.list", json!({}))
                        .await?;
                    let items: Vec<DownloadSummary> = serde_json::from_value(
                        res.get("items").cloned().unwrap_or_else(|| json!([])),
                    )?;
                    Ok(CliOutcome::Listed(items))
                }
                ExecutionRoute::Headless(guard) => {
                    let engine = DownloadEngine::new_with_guard(
                        EngineConfig::new(db_path, default_save_dir),
                        guard,
                    )?;
                    let items = engine.list_downloads()?;
                    engine.shutdown_graceful().await;
                    Ok(CliOutcome::Listed(items))
                }
            },
            CliSubcommand::Pause { id } => {
                let uuid = Uuid::parse_str(id)?;
                match route {
                    ExecutionRoute::Ipc(ipc_client) => {
                        ipc_client
                            .call(ClientKind::Cli, "download.pause", json!({ "ids": [uuid] }))
                            .await?;
                        Ok(CliOutcome::ForwardedOverIpc {
                            method: "download.pause".to_string(),
                            download_id: Some(uuid),
                            started_ids: Vec::new(),
                        })
                    }
                    ExecutionRoute::Headless(guard) => {
                        let engine = DownloadEngine::new_with_guard(
                            EngineConfig::new(db_path, default_save_dir),
                            guard,
                        )?;
                        engine.pause(uuid).await?;
                        engine.shutdown_graceful().await;
                        Ok(CliOutcome::ExecutedHeadless {
                            download_id: Some(uuid),
                            final_state: Some(DownloadState::Paused),
                            started_ids: Vec::new(),
                        })
                    }
                }
            }
            CliSubcommand::Resume { id } => {
                let uuid = Uuid::parse_str(id)?;
                match route {
                    ExecutionRoute::Ipc(ipc_client) => {
                        ipc_client
                            .call(ClientKind::Cli, "download.resume", json!({ "ids": [uuid] }))
                            .await?;
                        if args.wait || args.quit_after_done {
                            let done = poll_remote_until_terminal(
                                &ipc_client,
                                uuid,
                                transfer_timeout,
                            )
                            .await?;
                            if args.quit_after_done {
                                let _ = ipc_client
                                    .call(ClientKind::Cli, "system.shutdown", json!({}))
                                    .await;
                            }
                            if done.state == DownloadState::Error {
                                let detail = done
                                    .error
                                    .as_ref()
                                    .map(|e| e.message.as_str())
                                    .unwrap_or("download failed");
                                bail!("Download {uuid} failed: {detail}");
                            }
                        }
                        Ok(CliOutcome::ForwardedOverIpc {
                            method: "download.resume".to_string(),
                            download_id: Some(uuid),
                            started_ids: Vec::new(),
                        })
                    }
                    ExecutionRoute::Headless(guard) => {
                        let engine = DownloadEngine::new_with_guard(
                            EngineConfig::new(db_path, default_save_dir),
                            guard,
                        )?;
                        engine.resume(uuid)?;
                        let done = engine
                            .wait_for_terminal_opt(uuid, transfer_timeout)
                            .await?;
                        engine.shutdown_graceful().await;
                        if done.state == DownloadState::Error {
                            let detail = done
                                .error
                                .as_ref()
                                .map(|e| e.message.as_str())
                                .unwrap_or("download failed");
                            bail!("Download {uuid} failed: {detail}");
                        }
                        Ok(CliOutcome::ExecutedHeadless {
                            download_id: Some(uuid),
                            final_state: Some(done.state),
                            started_ids: Vec::new(),
                        })
                    }
                }
            }
            CliSubcommand::Remove { id, delete_file } => {
                let uuid = Uuid::parse_str(id)?;
                match route {
                    ExecutionRoute::Ipc(ipc_client) => {
                        ipc_client
                            .call(
                                ClientKind::Cli,
                                "download.remove",
                                json!({ "ids": [uuid], "delete_files": delete_file }),
                            )
                            .await?;
                        Ok(CliOutcome::ForwardedOverIpc {
                            method: "download.remove".to_string(),
                            download_id: Some(uuid),
                            started_ids: Vec::new(),
                        })
                    }
                    ExecutionRoute::Headless(guard) => {
                        let engine = DownloadEngine::new_with_guard(
                            EngineConfig::new(db_path, default_save_dir),
                            guard,
                        )?;
                        engine.remove(uuid, *delete_file).await?;
                        engine.shutdown_graceful().await;
                        Ok(CliOutcome::ExecutedHeadless {
                            download_id: Some(uuid),
                            final_state: None,
                            started_ids: Vec::new(),
                        })
                    }
                }
            }
            CliSubcommand::ZipPreview { url } => match route {
                ExecutionRoute::Ipc(ipc_client) => {
                    let res = ipc_client
                        .call(ClientKind::Cli, "zip.preview", json!({ "url": url }))
                        .await?;
                    let preview: ZipArchivePreview = serde_json::from_value(res)?;
                    Ok(CliOutcome::ZipPreviewed(preview))
                }
                ExecutionRoute::Headless(guard) => {
                    let mut cfg = EngineConfig::new(db_path, default_save_dir);
                    if let Some(proxy_raw) = &args.proxy {
                        cfg.default_proxy = Some(parse_proxy_url(proxy_raw)?);
                    }
                    let engine = DownloadEngine::new_with_guard(cfg, guard)?;
                    let preview = engine
                        .preview_remote_zip(url, &Default::default(), &[])
                        .await?;
                    engine.shutdown_graceful().await;
                    Ok(CliOutcome::ZipPreviewed(preview))
                }
            },
            CliSubcommand::Daemon => unreachable!(),
        };
    }

    // Standard IDM-style top-level invocation (`/d`, `/p`, `/f`, `/n`, `/q`, `/s`, `/a`, `--limit`, etc.)
    let speed_limit_bps = match &args.limit {
        Some(raw) => parse_rate_limit(raw)?,
        None => None,
    };

    if args.url.is_none() && !args.start_main_queue {
        if args.limit.is_some()
            && let ExecutionRoute::Ipc(ref ipc_client) = route
        {
            ipc_client
                .call(
                    ClientKind::Cli,
                    "download.set_speed_limit",
                    json!({ "bps": speed_limit_bps }),
                )
                .await?;
            if args.quit_after_done {
                let _ = ipc_client
                    .call(ClientKind::Cli, "system.shutdown", json!({}))
                    .await;
            }
            return Ok(CliOutcome::ForwardedOverIpc {
                method: "download.set_speed_limit".to_string(),
                download_id: None,
                started_ids: Vec::new(),
            });
        }
        if args.quit_after_done {
            return match route {
                ExecutionRoute::Ipc(ipc_client) => {
                    ipc_client
                        .call(ClientKind::Cli, "system.shutdown", json!({}))
                        .await?;
                    Ok(CliOutcome::ForwardedOverIpc {
                        method: "system.shutdown".to_string(),
                        download_id: None,
                        started_ids: Vec::new(),
                    })
                }
                ExecutionRoute::Headless(_guard) => Ok(CliOutcome::NoOp),
            };
        }
        bail!("No download URL (/d), queue action (/s), or subcommand specified. Run with --help.");
    }

    let add_params = if let Some(url) = &args.url {
        let mut p = AddDownloadParams::new(url.clone());
        p.save_dir_override = args
            .local_path
            .as_ref()
            .map(|pb| pb.to_string_lossy().into_owned());
        p.filename_override = args.local_filename.clone();
        p.max_connections = args.segments.map(|s| s.clamp(1, 32));
        p.speed_limit_bps = speed_limit_bps;
        p.category_override = match &args.category {
            Some(c) => Some(parse_category(c)?),
            None => None,
        };
        p.proxy = match &args.proxy {
            Some(pr) => Some(parse_proxy_url(pr)?),
            None => None,
        };
        p.ftp_mode = parse_ftp_mode(&args.ftp_mode)?;
        // Always keep `StartMode::Queue` when `/a` is specified (even alongside `/s`) so
        // `queue.start` enforces `max_concurrent` rather than bypassing the queue cap.
        p.start_mode = if args.add_only {
            StartMode::Queue
        } else {
            StartMode::Now
        };
        Some(p)
    } else {
        None
    };

    match route {
        // Route 1: Running instance found -> forward over Named Pipe IPC!
        ExecutionRoute::Ipc(ipc_client) => {
            let mut download_id = None;
            let mut started_ids = Vec::new();
            let mut primary_method = String::new();

            if let Some(params) = add_params {
                let res = ipc_client
                    .call(
                        ClientKind::Cli,
                        "download.add",
                        serde_json::to_value(&params)?,
                    )
                    .await?;
                if let Some(id_str) = res
                    .get("item")
                    .and_then(|i| i.get("id"))
                    .and_then(Value::as_str)
                {
                    download_id = Uuid::parse_str(id_str).ok();
                }
                primary_method = "download.add".to_string();
            }

            if args.start_main_queue {
                let res = ipc_client
                    .call(ClientKind::Cli, "queue.start", json!({ "queue_id": "main" }))
                    .await?;
                if let Some(arr) = res.get("started_ids").and_then(Value::as_array) {
                    for v in arr {
                        if let Some(s) = v.as_str()
                            && let Ok(u) = Uuid::parse_str(s)
                        {
                            started_ids.push(u);
                        }
                    }
                }
                if primary_method.is_empty() {
                    primary_method = "queue.start".to_string();
                }
            }

            let mut terminal_error: Option<String> = None;
            if args.wait || args.quit_after_done {
                let deadline = transfer_timeout.map(|d| tokio::time::Instant::now() + d);
                let remaining = || {
                    deadline.map(|dl| dl.saturating_duration_since(tokio::time::Instant::now()))
                };
                if args.start_main_queue {
                    poll_remote_queue_until_idle(&ipc_client, "main", remaining()).await?;
                }
                if let Some(id) = download_id
                    && (!args.add_only || args.start_main_queue)
                {
                    let done = poll_remote_until_terminal(&ipc_client, id, remaining()).await?;
                    if done.state == DownloadState::Error {
                        let detail = done
                            .error
                            .as_ref()
                            .map(|e| e.message.as_str())
                            .unwrap_or("download failed");
                        terminal_error = Some(format!("Download {id} failed: {detail}"));
                    }
                }
                if args.quit_after_done {
                    let _ = ipc_client
                        .call(ClientKind::Cli, "system.shutdown", json!({}))
                        .await;
                }
            }
            if let Some(err_msg) = terminal_error {
                bail!("{err_msg}");
            }

            Ok(CliOutcome::ForwardedOverIpc {
                method: primary_method,
                download_id,
                started_ids,
            })
        }

        // Route 2: Exclusive mutex acquired & no daemon running -> execute headlessly on SQLite.
        ExecutionRoute::Headless(guard) => {
            let mut cfg = EngineConfig::new(db_path.clone(), default_save_dir);
            if let Some(parent) = db_path.parent() {
                cfg.managed_tools_dir = Some(parent.join("bin"));
            }
            if speed_limit_bps.is_some() {
                cfg.global_speed_limit_bps = speed_limit_bps;
            }
            if let Some(proxy_raw) = &args.proxy {
                cfg.default_proxy = Some(parse_proxy_url(proxy_raw)?);
            }
            let engine = DownloadEngine::new_with_guard(cfg, guard)?;

            let mut download_id = None;
            let mut final_state = None;
            let mut final_error_msg: Option<String> = None;
            let mut started_ids = Vec::new();
            let deadline = transfer_timeout.map(|d| tokio::time::Instant::now() + d);
            let remaining = || {
                deadline.map(|dl| dl.saturating_duration_since(tokio::time::Instant::now()))
            };

            if let Some(params) = add_params {
                let should_wait = params.start_mode == StartMode::Now;
                let summary = engine.add_download_async(params).await?;
                download_id = Some(summary.id);
                final_state = Some(summary.state);

                if should_wait {
                    let done = engine
                        .wait_for_terminal_opt(summary.id, remaining())
                        .await?;
                    final_state = Some(done.state);
                    if done.state == DownloadState::Error {
                        final_error_msg = Some(
                            done.error
                                .as_ref()
                                .map(|e| e.message.clone())
                                .unwrap_or_else(|| "download failed".to_string()),
                        );
                    }
                }
            }

            if args.start_main_queue {
                started_ids = engine.start_queue("main").await?;
                engine
                    .wait_for_queue_idle_opt("main", remaining())
                    .await?;
                if let Some(id) = download_id
                    && let Ok(updated) = engine.get_download_async(id).await
                {
                    final_state = Some(updated.state);
                    if updated.state == DownloadState::Error {
                        final_error_msg = Some(
                            updated
                                .error
                                .as_ref()
                                .map(|e| e.message.clone())
                                .unwrap_or_else(|| "download failed".to_string()),
                        );
                    }
                }
            }

            engine.shutdown_graceful().await;
            if final_state == Some(DownloadState::Error) {
                let detail = final_error_msg.as_deref().unwrap_or("download failed");
                if let Some(id) = download_id {
                    bail!("Download {id} failed: {detail}");
                }
                bail!("Download failed: {detail}");
            }
            Ok(CliOutcome::ExecutedHeadless {
                download_id,
                final_state,
                started_ids,
            })
        }
    }
}

/// Acquires either a live Named Pipe connection or the single-instance mutex for headless mode.
/// When `SingleInstanceGuard::acquire` returns `AlreadyRunning`, retries connecting to the
/// Named Pipe (handling both `ERROR_PIPE_BUSY` and `ERROR_FILE_NOT_FOUND`) and never opens
/// SQLite directly while another instance holds the mutex.
async fn resolve_execution_route(
    mutex_name: &str,
    pipe_name: &str,
    retry_timeout: Duration,
    skip_pipe_probe: bool,
) -> Result<ExecutionRoute> {
    let ipc_client = PipeClient::new(pipe_name);

    match SingleInstanceGuard::acquire(mutex_name) {
        Ok(guard) => {
            // Handle servers launched without the mutex (e.g. embedded test fixtures), unless
            // `--db` was explicitly passed without `--pipe` (isolated headless DB mode).
            if !skip_pipe_probe && ipc_client.is_running().await {
                drop(guard);
                return Ok(ExecutionRoute::Ipc(ipc_client));
            }
            Ok(ExecutionRoute::Headless(guard))
        }
        Err(IpcError::AlreadyRunning) => {
            let deadline = tokio::time::Instant::now() + retry_timeout;
            let mut backoff_ms = 20u64;
            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                let slice = remaining.min(Duration::from_millis(200));
                if !slice.is_zero() && ipc_client.wait_until_ready(slice).await.is_ok() {
                    return Ok(ExecutionRoute::Ipc(ipc_client));
                }

                // If the previous holder was a transient headless CLI that finished without
                // ever opening a pipe, we can safely take ownership of the mutex now.
                match SingleInstanceGuard::acquire(mutex_name) {
                    Ok(guard) => {
                        if ipc_client.is_running().await {
                            drop(guard);
                            return Ok(ExecutionRoute::Ipc(ipc_client));
                        }
                        return Ok(ExecutionRoute::Headless(guard));
                    }
                    Err(IpcError::AlreadyRunning) => {}
                    Err(err) => return Err(err.into()),
                }

                if tokio::time::Instant::now() >= deadline {
                    bail!(
                        "another Zing instance is already running (mutex '{mutex_name}') but IPC pipe '{pipe_name}' did not become ready within {:?}",
                        retry_timeout
                    );
                }
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms + 15).min(50);
            }
        }
        Err(err) => Err(err.into()),
    }
}

async fn poll_remote_until_terminal(
    client: &PipeClient,
    id: Uuid,
    timeout: Option<Duration>,
) -> Result<DownloadSummary> {
    let deadline = timeout.map(|d| tokio::time::Instant::now() + d);
    loop {
        let res = client
            .call(ClientKind::Cli, "download.get", json!({ "id": id }))
            .await?;
        let item: DownloadSummary = serde_json::from_value(
            res.get("item")
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("missing item in download.get response"))?,
        )?;
        if item.state.is_terminal() {
            return Ok(item);
        }
        if let Some(dl) = deadline
            && tokio::time::Instant::now() >= dl
        {
            bail!("timed out waiting for remote download {id}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn poll_remote_queue_until_idle(
    client: &PipeClient,
    queue_id: &str,
    timeout: Option<Duration>,
) -> Result<()> {
    let deadline = timeout.map(|d| tokio::time::Instant::now() + d);
    loop {
        let res = client
            .call(
                ClientKind::Cli,
                "download.list",
                json!({ "queue_id": queue_id }),
            )
            .await?;
        let items: Vec<DownloadSummary> = serde_json::from_value(
            res.get("items").cloned().unwrap_or_else(|| json!([])),
        )?;
        let busy = items
            .iter()
            .any(|item| item.state == DownloadState::Queued || item.state.is_active());
        if !busy {
            return Ok(());
        }
        if let Some(dl) = deadline
            && tokio::time::Instant::now() >= dl
        {
            bail!("timed out waiting for remote queue '{queue_id}' to become idle");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn mutex_name_for(args: &CliArgs, pipe_name: &str) -> String {
    if args.pipe_name.is_some() {
        format!(
            "Local\\Zing.Instance.Custom.{}",
            sanitize_mutex_suffix(pipe_name)
        )
    } else if let Some(db) = &args.db_path {
        format!(
            "Local\\Zing.Instance.Db.{}",
            sanitize_mutex_suffix(&db.to_string_lossy())
        )
    } else {
        default_mutex_name()
    }
}

/// Resolves the database directory using the same precedence as `zing-desktop`:
/// 1. `ZING_DATA_DIR` environment variable
/// 2. Portable mode: `<dir>\data` when `portable.marker` sits next to the executable or its parent
/// 3. Standard user data directory: `%LOCALAPPDATA%\Zing`
pub fn resolve_data_dir_from(custom_env: Option<&str>, exe_path: Option<&Path>) -> PathBuf {
    if let Some(custom) = custom_env.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(custom);
    }
    if let Some(exe_dir) = exe_path.and_then(|p| p.parent()) {
        if exe_dir.join("portable.marker").exists() {
            return exe_dir.join("data");
        }
        if let Some(parent_dir) = exe_dir.parent()
            && parent_dir.join("portable.marker").exists()
        {
            return parent_dir.join("data");
        }
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("Zing")
}

fn default_db_path() -> PathBuf {
    let custom_env = std::env::var("ZING_DATA_DIR").ok();
    let exe_path = std::env::current_exe().ok();
    resolve_data_dir_from(custom_env.as_deref(), exe_path.as_deref()).join("state.db")
}

fn default_downloads_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Downloads"))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn sanitize_mutex_suffix(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn resolves_portable_marker_in_exe_or_parent_dir_and_zing_data_dir_env() {
        let tmp = TempDir::new().expect("tmp");
        let portable_root = tmp.path().join("ZingPortable");
        let bin_dir = portable_root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let bin_exe = bin_dir.join("zing.exe");
        std::fs::write(&bin_exe, b"").unwrap();

        // Mark portable in parent directory (matches `bin\zing.exe` layout)
        std::fs::write(portable_root.join("portable.marker"), b"").unwrap();
        assert_eq!(
            resolve_data_dir_from(None, Some(&bin_exe)),
            portable_root.join("data")
        );

        // Mark portable directly next to exe (flat layout)
        let flat_exe = tmp.path().join("flat").join("zing.exe");
        std::fs::create_dir_all(flat_exe.parent().unwrap()).unwrap();
        std::fs::write(flat_exe.parent().unwrap().join("portable.marker"), b"").unwrap();
        assert_eq!(
            resolve_data_dir_from(None, Some(&flat_exe)),
            tmp.path().join("flat").join("data")
        );

        // Explicit ZING_DATA_DIR overrides portable.marker
        let custom = tmp.path().join("custom_data");
        assert_eq!(
            resolve_data_dir_from(Some(&custom.to_string_lossy()), Some(&bin_exe)),
            custom
        );
    }
}
