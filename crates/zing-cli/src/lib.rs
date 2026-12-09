pub mod args;

#[cfg(not(feature = "in-process-engine"))]
use std::ffi::OsString;
#[cfg(any(test, not(feature = "in-process-engine")))]
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
#[cfg(any(test, not(feature = "in-process-engine")))]
use std::process::{Command, Stdio};
#[cfg(feature = "in-process-engine")]
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
#[cfg(feature = "in-process-engine")]
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
#[cfg(feature = "in-process-engine")]
use zing_core::ipc_server::serve_named_pipe;
#[cfg(feature = "in-process-engine")]
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{
    AddDownloadParams, ClientKind, DownloadState, DownloadSummary, IpcError, PipeClient,
    SingleInstanceGuard, StartMode, TorrentPreview, TorrentSelection, ZipArchivePreview,
    default_mutex_name, default_pipe_name,
};

use crate::args::{
    CliArgs, CliSubcommand, parse_category, parse_ftp_mode, parse_proxy_url, parse_rate_limit,
};

const MAX_TORRENT_BYTES: usize = 11 * 1024 * 1024;
#[cfg(not(feature = "in-process-engine"))]
const COLD_START_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(feature = "in-process-engine")]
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
    TorrentPreviewed(TorrentPreview),
    DaemonExited,
    NoOp,
}

enum ExecutionRoute {
    Ipc(PipeClient),
    #[cfg(feature = "in-process-engine")]
    Headless(SingleInstanceGuard),
    #[cfg(not(feature = "in-process-engine"))]
    NoOp,
}

fn is_magnet_uri(raw: &str) -> bool {
    raw.trim_start()
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
}

fn is_torrent_file_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    parsed.path().to_ascii_lowercase().ends_with(".torrent")
}

/// Discovers `zing-desktop.exe` from the directory containing `zing.exe` (either in the same
/// directory for dev builds in `target\debug`, or one level up from `<install_dir>\bin\zing.exe`
/// in NSIS, WiX, and Portable ZIP layouts).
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

/// Discovers `zing-desktop.exe` adjacent to `zing.exe` or in its parent directory.
pub fn discover_desktop_binary() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    discover_desktop_binary_from_exe_dir(dir)
}

#[cfg(all(windows, not(feature = "in-process-engine")))]
fn spawn_desktop_background(desktop_exe: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let work_dir = desktop_exe
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);

    Command::new(desktop_exe)
        .arg("--background")
        .current_dir(work_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP)
        .spawn()?;
    Ok(())
}

#[cfg(all(not(windows), not(feature = "in-process-engine")))]
fn spawn_desktop_background(desktop_exe: &Path) -> std::io::Result<()> {
    Command::new(desktop_exe)
        .arg("--background")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

#[cfg(all(windows, any(test, not(feature = "in-process-engine"))))]
struct KillOnCloseJob(windows_sys::Win32::Foundation::HANDLE);

#[cfg(all(windows, any(test, not(feature = "in-process-engine"))))]
impl KillOnCloseJob {
    fn create_and_assign(child: &std::process::Child) -> Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: Valid pointers and sizes for Win32 Job Object setup; handle is owned and closed on Drop.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return Err(anyhow::anyhow!(
                    "CreateJobObjectW failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let guard = Self(job);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok_set = SetInformationJobObject(
                guard.0,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok_set == 0 {
                return Err(anyhow::anyhow!(
                    "SetInformationJobObject(KILL_ON_JOB_CLOSE) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let proc_handle = child.as_raw_handle() as windows_sys::Win32::Foundation::HANDLE;
            if AssignProcessToJobObject(guard.0, proc_handle) == 0 {
                let err = std::io::Error::last_os_error();
                return Err(anyhow::anyhow!("AssignProcessToJobObject failed: {err}"));
            }
            Ok(guard)
        }
    }
}

#[cfg(all(windows, any(test, not(feature = "in-process-engine"))))]
impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is an owned Win32 Job Object handle created by `CreateJobObjectW`.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(not(feature = "in-process-engine"))]
fn build_daemon_forward_args(args: &CliArgs) -> Vec<OsString> {
    let mut out = vec![OsString::from("--daemon")];
    if let Some(ref pipe) = args.pipe_name {
        out.push(OsString::from("--pipe"));
        out.push(OsString::from(pipe));
    }
    if let Some(ref db) = args.db_path {
        out.push(OsString::from("--db"));
        out.push(db.as_os_str().to_os_string());
    }
    if let Some(ref path) = args.local_path {
        out.push(OsString::from("--path"));
        out.push(path.as_os_str().to_os_string());
    }
    if let Some(ref limit) = args.limit {
        out.push(OsString::from("--limit"));
        out.push(OsString::from(limit));
    }
    if let Some(ref proxy) = args.proxy {
        out.push(OsString::from("--proxy"));
        out.push(OsString::from(proxy));
    }
    out
}

#[cfg(any(test, not(feature = "in-process-engine")))]
fn pump_pipes_concurrently<R1, R2, W1, W2>(
    stdout_pipe: Option<R1>,
    stderr_pipe: Option<R2>,
    mut out_sink: W1,
    mut err_sink: W2,
) -> (usize, usize)
where
    R1: Read + Send + 'static,
    R2: Read + Send + 'static,
    W1: Write + Send + 'static,
    W2: Write + Send + 'static,
{
    let stdout_thread = std::thread::spawn(move || {
        let mut total = 0usize;
        if let Some(mut reader) = stdout_pipe {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n;
                        let _ = out_sink.write_all(&buf[..n]);
                        let _ = out_sink.flush();
                    }
                }
            }
        }
        total
    });

    let stderr_thread = std::thread::spawn(move || {
        let mut total = 0usize;
        if let Some(mut reader) = stderr_pipe {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        total += n;
                        let _ = err_sink.write_all(&buf[..n]);
                        let _ = err_sink.flush();
                    }
                }
            }
        }
        total
    });

    let out_bytes = stdout_thread.join().unwrap_or(0);
    let err_bytes = stderr_thread.join().unwrap_or(0);
    (out_bytes, err_bytes)
}

/// Spawns `zing-desktop.exe --daemon ...`, attaches a `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
/// Job Object, and pumps `stdout` and `stderr` concurrently on two separate threads until both
/// reach EOF BEFORE calling `child.wait()` (avoiding Windows 4 KiB pipe buffer deadlocks).
#[cfg(not(feature = "in-process-engine"))]
fn spawn_and_relay_daemon_blocking(desktop_exe: &Path, forward_args: &[OsString]) -> Result<()> {
    let mut cmd = Command::new(desktop_exe);
    cmd.args(forward_args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn daemon '{}'", desktop_exe.display()))?;

    #[cfg(windows)]
    let _job_guard = match KillOnCloseJob::create_and_assign(&child) {
        Ok(g) => Some(g),
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let _ = pump_pipes_concurrently(stdout_pipe, stderr_pipe, std::io::stdout(), std::io::stderr());

    let status = child
        .wait()
        .context("failed waiting for spawned Zing daemon process")?;
    if !status.success() {
        bail!("Zing daemon exited with status {status}");
    }
    Ok(())
}

/// Entrypoint invoked by `zing.exe` (and forwarded by `idmctl.exe`).
pub async fn run_from_env() -> Result<()> {
    let raw_args: Vec<String> = std::env::args_os()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let normalized = args::normalize_idm_args(raw_args);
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
            CliOutcome::TorrentPreviewed(preview) => {
                println!(
                    "Torrent '{}' (info_hash={}, total={} bytes, files={}, private={})",
                    preview.name,
                    preview.info_hash,
                    preview.total_bytes,
                    preview.files.len(),
                    preview.private_torrent
                );
                if !preview.trackers.is_empty() {
                    println!("  Trackers: {}", preview.trackers.join(", "));
                }
                for f in preview.files {
                    println!("  [{:03}] {:12}  {}", f.index, f.size_bytes, f.path);
                }
            }
            CliOutcome::DaemonExited | CliOutcome::NoOp => {}
        }
    }

    Ok(())
}

/// Computes the deterministic IPC pipe name for a CLI invocation:
/// - explicit `--pipe` wins
/// - `--db <path>` without `--pipe` derives an isolated pipe derived from the DB path so custom
///   `daemon` instances never collide with the primary `zing.engine.v1` pipe
/// - otherwise falls back to [`default_pipe_name`].
pub fn resolve_pipe_name(pipe_arg: Option<&str>, db_arg: Option<&Path>) -> String {
    if let Some(p) = pipe_arg {
        return p.to_string();
    }
    if let Some(db) = db_arg {
        let normalized = zing_ipc::normalize_db_path_for_pipe_hash(db);
        let mut hasher = Sha256::new();
        hasher.update(zing_ipc::current_user_sid().as_bytes());
        hasher.update(b":");
        hasher.update(zing_ipc::current_session_id().to_le_bytes());
        hasher.update(b":");
        hasher.update(normalized.as_bytes());
        let digest = hex::encode(hasher.finalize());
        return format!(r"\\.\pipe\zing.engine.db.{}", &digest[..16]);
    }
    default_pipe_name()
}

/// Core CLI command dispatcher: connects over Named Pipe IPC, auto-spawning `zing-desktop.exe --background`
/// when no daemon is running (or delegating `daemon` / `--daemon` to `zing-desktop.exe --daemon`).
pub async fn execute_cli(args: CliArgs) -> Result<CliOutcome> {
    execute_cli_inner(args, false).await
}

/// Test-only entrypoint allowing same-PID Cargo integration tests to connect to an in-process
/// Named Pipe server hosted by the test runner executable.
#[doc(hidden)]
pub async fn execute_cli_for_test(args: CliArgs) -> Result<CliOutcome> {
    execute_cli_inner(args, true).await
}

async fn execute_cli_inner(args: CliArgs, trust_same_process_for_test: bool) -> Result<CliOutcome> {
    if args.add_only && args.wait && !args.start_main_queue {
        bail!(
            "--wait cannot be combined with --add-only (/a) unless --start-main-queue (/s) is also specified"
        );
    }
    let pipe_name = resolve_pipe_name(args.pipe_name.as_deref(), args.db_path.as_deref());
    let mutex_name = mutex_name_for(&args, &pipe_name);
    let transfer_timeout = args.timeout_secs.map(Duration::from_secs);

    // Handle daemon mode (`zing daemon` or `zing --daemon`).
    if args.daemon || matches!(args.command, Some(CliSubcommand::Daemon)) {
        #[cfg(feature = "in-process-engine")]
        {
            let db_path = args.db_path.clone().unwrap_or_else(default_db_path);
            let default_save_dir = args
                .local_path
                .clone()
                .unwrap_or_else(zing_core::storage::file::default_downloads_dir);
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
        #[cfg(not(feature = "in-process-engine"))]
        {
            let desktop_exe = discover_desktop_binary().ok_or_else(|| {
                anyhow::anyhow!("failed to locate sibling zing-desktop.exe for --daemon mode")
            })?;
            let forward_args = build_daemon_forward_args(&args);
            let shutdown_pipe = pipe_name.clone();
            let mut relay_task = tokio::task::spawn_blocking(move || {
                spawn_and_relay_daemon_blocking(&desktop_exe, &forward_args)
            });
            tokio::select! {
                res = &mut relay_task => {
                    res.context("daemon launcher task panicked")??;
                }
                _ = tokio::signal::ctrl_c() => {
                    let client = if trust_same_process_for_test {
                        PipeClient::new_for_test(&shutdown_pipe)
                    } else {
                        PipeClient::new(&shutdown_pipe)
                    };
                    let _ = client
                        .call_with_timeout(
                            ClientKind::Cli,
                            "system.shutdown",
                            json!({}),
                            Duration::from_secs(3),
                        )
                        .await;
                    if let Ok(joined) = tokio::time::timeout(Duration::from_secs(5), relay_task).await {
                        let _ = joined;
                    }
                }
            }
            return Ok(CliOutcome::DaemonExited);
        }
    }

    // Validate arguments early before touching IPC/mutex when possible.
    if args.command.is_none()
        && args.target_url().is_none()
        && !args.start_main_queue
        && args.limit.is_none()
        && !args.quit_after_done
    {
        bail!("No download URL (/d), queue action (/s), or subcommand specified. Run with --help.");
    }

    let is_standalone_quit = args.command.is_none()
        && args.target_url().is_none()
        && !args.start_main_queue
        && args.limit.is_none()
        && args.quit_after_done;

    let is_custom_target = args.pipe_name.is_some() || args.db_path.is_some();
    let route = resolve_execution_route(
        &mutex_name,
        &pipe_name,
        !is_standalone_quit && !is_custom_target,
        trust_same_process_for_test,
    )
    .await?;
    if is_custom_target && !is_standalone_quit && matches!(route, ExecutionRoute::NoOp) {
        bail!(
            "Custom Zing daemon pipe '{pipe_name}' is not reachable (start `zing daemon` with matching --pipe/--db first)"
        );
    }

    #[cfg(feature = "in-process-engine")]
    let db_path = args.db_path.clone().unwrap_or_else(default_db_path);
    #[cfg(feature = "in-process-engine")]
    let default_save_dir = args
        .local_path
        .clone()
        .unwrap_or_else(zing_core::storage::file::default_downloads_dir);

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
                #[cfg(feature = "in-process-engine")]
                ExecutionRoute::Headless(guard) => {
                    let engine = DownloadEngine::new_with_guard(
                        EngineConfig::new(db_path, default_save_dir),
                        guard,
                    )?;
                    let items = engine.list_downloads()?;
                    engine.shutdown_graceful().await;
                    Ok(CliOutcome::Listed(items))
                }
                #[cfg(not(feature = "in-process-engine"))]
                ExecutionRoute::NoOp => Ok(CliOutcome::NoOp),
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
                    #[cfg(feature = "in-process-engine")]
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
                    #[cfg(not(feature = "in-process-engine"))]
                    ExecutionRoute::NoOp => Ok(CliOutcome::NoOp),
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
                            if done.state == DownloadState::Error {
                                let detail = done
                                    .error
                                    .as_ref()
                                    .map(|e| e.message.as_str())
                                    .unwrap_or("download failed");
                                bail!("Download {uuid} failed: {detail}");
                            }
                            if args.quit_after_done {
                                let _ = ipc_client
                                    .call(ClientKind::Cli, "system.shutdown", json!({}))
                                    .await;
                            }
                        }
                        Ok(CliOutcome::ForwardedOverIpc {
                            method: "download.resume".to_string(),
                            download_id: Some(uuid),
                            started_ids: Vec::new(),
                        })
                    }
                    #[cfg(feature = "in-process-engine")]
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
                    #[cfg(not(feature = "in-process-engine"))]
                    ExecutionRoute::NoOp => Ok(CliOutcome::NoOp),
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
                    #[cfg(feature = "in-process-engine")]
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
                    #[cfg(not(feature = "in-process-engine"))]
                    ExecutionRoute::NoOp => Ok(CliOutcome::NoOp),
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
                #[cfg(feature = "in-process-engine")]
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
                #[cfg(not(feature = "in-process-engine"))]
                ExecutionRoute::NoOp => Ok(CliOutcome::NoOp),
            },
            CliSubcommand::TorrentPreview { input } => {
                let (preview_url, torrent_b64) = read_torrent_preview_input(input)?;
                match route {
                    ExecutionRoute::Ipc(ipc_client) => {
                        let proxy = args.proxy.as_deref().map(parse_proxy_url).transpose()?;
                        let res = ipc_client
                            .call(
                                ClientKind::Cli,
                                "torrent.preview",
                                json!({
                                    "input": preview_url,
                                    "torrent_base64": torrent_b64,
                                    "proxy": proxy,
                                }),
                            )
                            .await?;
                        let preview: TorrentPreview = serde_json::from_value(res)?;
                        Ok(CliOutcome::TorrentPreviewed(preview))
                    }
                    #[cfg(feature = "in-process-engine")]
                    ExecutionRoute::Headless(guard) => {
                        let mut cfg = EngineConfig::new(db_path, default_save_dir);
                        if let Some(proxy_raw) = &args.proxy {
                            cfg.default_proxy = Some(parse_proxy_url(proxy_raw)?);
                        }
                        let engine = DownloadEngine::new_with_guard(cfg, guard)?;
                        let preview = engine
                            .preview_torrent_async(
                                preview_url,
                                torrent_b64,
                                Default::default(),
                                Vec::new(),
                                None,
                            )
                            .await?;
                        engine.shutdown_graceful().await;
                        Ok(CliOutcome::TorrentPreviewed(preview))
                    }
                    #[cfg(not(feature = "in-process-engine"))]
                    ExecutionRoute::NoOp => Ok(CliOutcome::NoOp),
                }
            }
            CliSubcommand::Daemon => unreachable!(),
        };
    }

    // Standard IDM-style top-level invocation (`/d`, `/p`, `/f`, `/n`, `/q`, `/s`, `/a`, `--limit`, etc.)
    let speed_limit_bps = match &args.limit {
        Some(raw) => parse_rate_limit(raw)?,
        None => None,
    };
    let resolved_policy = args.resolve_seeding_policy()?;
    let target_url = args.target_url().map(ToOwned::to_owned);

    if target_url.is_none() && !args.start_main_queue {
        if args.limit.is_some() {
            return match route {
                ExecutionRoute::Ipc(ipc_client) => {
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
                    Ok(CliOutcome::ForwardedOverIpc {
                        method: "download.set_speed_limit".to_string(),
                        download_id: None,
                        started_ids: Vec::new(),
                    })
                }
                #[cfg(feature = "in-process-engine")]
                ExecutionRoute::Headless(guard) => {
                    let cfg = EngineConfig::new(db_path.clone(), default_save_dir);
                    let engine = DownloadEngine::new_with_guard(cfg, guard)?;
                    engine
                        .update_settings_async(json!({ "global_speed_limit_bps": speed_limit_bps }))
                        .await?;
                    engine.shutdown_graceful().await;
                    Ok(CliOutcome::ExecutedHeadless {
                        download_id: None,
                        final_state: None,
                        started_ids: Vec::new(),
                    })
                }
                #[cfg(not(feature = "in-process-engine"))]
                ExecutionRoute::NoOp => Ok(CliOutcome::NoOp),
            };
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
                #[cfg(feature = "in-process-engine")]
                ExecutionRoute::Headless(_guard) => Ok(CliOutcome::NoOp),
                #[cfg(not(feature = "in-process-engine"))]
                ExecutionRoute::NoOp => Ok(CliOutcome::NoOp),
            };
        }
        bail!("No download URL (/d), queue action (/s), or subcommand specified. Run with --help.");
    }

    let add_params = if let Some(raw_target) = target_url {
        let (effective_url, torrent_base64) = resolve_torrent_add_input(&raw_target)?;
        let mut p = AddDownloadParams::new(effective_url.clone());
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
        if torrent_base64.is_some()
            || is_magnet_uri(&effective_url)
            || is_torrent_file_url(&effective_url)
            || args.has_torrent_flags()
        {
            p.torrent_selection = Some(TorrentSelection {
                info_hash: None,
                selected_file_indices: if args.files.is_empty() {
                    None
                } else {
                    Some(args.files.clone())
                },
                torrent_base64,
                seeding_policy: resolved_policy,
                sequential: args.sequential,
                preview_token: None,
            });
        }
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
                if args.quit_after_done && terminal_error.is_none() {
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

        #[cfg(feature = "in-process-engine")]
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

        #[cfg(not(feature = "in-process-engine"))]
        ExecutionRoute::NoOp => Ok(CliOutcome::NoOp),
    }
}

#[cfg(feature = "in-process-engine")]
async fn resolve_execution_route(
    mutex_name: &str,
    pipe_name: &str,
    _auto_spawn_if_missing: bool,
    trust_same_process_for_test: bool,
) -> Result<ExecutionRoute> {
    let ipc_client = if trust_same_process_for_test {
        PipeClient::new_for_test(pipe_name)
    } else {
        PipeClient::new(pipe_name)
    };
    let retry_timeout = DAEMON_CONNECT_RETRY_TIMEOUT;

    match SingleInstanceGuard::acquire(mutex_name) {
        Ok(guard) => {
            if ipc_client.is_running().await {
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

#[cfg(not(feature = "in-process-engine"))]
async fn resolve_execution_route(
    mutex_name: &str,
    pipe_name: &str,
    auto_spawn_if_missing: bool,
    trust_same_process_for_test: bool,
) -> Result<ExecutionRoute> {
    let ipc_client = if trust_same_process_for_test {
        PipeClient::new_for_test(pipe_name)
    } else {
        PipeClient::new(pipe_name)
    };
    let mut spawned = false;
    let mut deadline = tokio::time::Instant::now() + COLD_START_TIMEOUT;
    let mut backoff_ms = 20u64;

    loop {
        if ipc_client.is_running().await {
            return Ok(ExecutionRoute::Ipc(ipc_client));
        }

        match SingleInstanceGuard::acquire(mutex_name) {
            Ok(guard) => {
                if ipc_client.is_running().await {
                    drop(guard);
                    return Ok(ExecutionRoute::Ipc(ipc_client));
                }
                if !auto_spawn_if_missing {
                    drop(guard);
                    return Ok(ExecutionRoute::NoOp);
                }
                // Drop mutex guard BEFORE spawning `zing-desktop.exe --background` so the desktop
                // instance can acquire ownership immediately on startup.
                drop(guard);
                if !spawned {
                    let desktop_exe = discover_desktop_binary().ok_or_else(|| {
                        anyhow::anyhow!(
                            "Zing Named Pipe '{pipe_name}' is not reachable and zing-desktop.exe was not found"
                        )
                    })?;
                    spawn_desktop_background(&desktop_exe).with_context(|| {
                        format!("failed to auto-start '{}'", desktop_exe.display())
                    })?;
                    spawned = true;
                    deadline = tokio::time::Instant::now() + COLD_START_TIMEOUT;
                }
            }
            Err(IpcError::AlreadyRunning) => {
                // Another Zing instance already owns the mutex (likely cold-starting); wait for pipe.
            }
            Err(err) => return Err(err.into()),
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            bail!(
                "timed out after {:?} waiting for Zing Named Pipe '{pipe_name}'",
                COLD_START_TIMEOUT
            );
        }
        let slice = remaining.min(Duration::from_millis(200));
        if ipc_client.wait_until_ready(slice).await.is_ok() {
            return Ok(ExecutionRoute::Ipc(ipc_client));
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "timed out after {:?} waiting for Zing Named Pipe '{pipe_name}'",
                COLD_START_TIMEOUT
            );
        }
        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
        backoff_ms = (backoff_ms + 15).min(50);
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
        tokio::time::sleep(Duration::from_millis(250)).await;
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
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

fn read_local_torrent_b64(path: &Path) -> Result<(String, String)> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("failed to access torrent file '{}'", path.display()))?;
    if !meta.is_file() {
        bail!("torrent path is not a file: '{}'", path.display());
    }
    if meta.len() == 0 {
        bail!("torrent file is empty: '{}'", path.display());
    }
    if meta.len() > MAX_TORRENT_BYTES as u64 {
        bail!(
            "torrent file exceeds {} MiB limit: '{}'",
            MAX_TORRENT_BYTES / (1024 * 1024),
            path.display()
        );
    }
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed to read torrent file '{}'", path.display()))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("download.torrent")
        .replace(['\\', '/', '\0'], "_");
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    if b64.len() + 4096 >= zing_ipc::MAX_FRAME_BYTES {
        bail!(
            "encoded .torrent payload exceeds {} MiB IPC frame limit: '{}'",
            zing_ipc::MAX_FRAME_BYTES / (1024 * 1024),
            path.display()
        );
    }
    Ok((name, b64))
}

fn looks_like_remote_or_magnet(raw: &str) -> bool {
    let t = raw.trim();
    is_magnet_uri(t)
        || t.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || t.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://"))
        || t.get(..6).is_some_and(|p| p.eq_ignore_ascii_case("ftp://"))
        || t.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("ftps://"))
        || t.get(..10)
            .is_some_and(|p| p.eq_ignore_ascii_case("torrent://"))
}

fn looks_like_local_torrent_file(path: &Path, trimmed: &str) -> bool {
    if trimmed.to_ascii_lowercase().ends_with(".torrent") {
        return true;
    }
    if !path.is_file() {
        return false;
    }
    // Only treat an extensionless/renamed local file as a `.torrent` if it starts with a bencode dict (`d`).
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut first = [0u8; 1];
    std::io::Read::read_exact(&mut f, &mut first).is_ok() && first[0] == b'd'
}

fn resolve_torrent_add_input(raw: &str) -> Result<(String, Option<String>)> {
    let trimmed = raw.trim();
    if looks_like_remote_or_magnet(trimmed) {
        return Ok((trimmed.to_string(), None));
    }
    let path = Path::new(trimmed);
    if looks_like_local_torrent_file(path, trimmed) {
        let (name, b64) = read_local_torrent_b64(path)?;
        return Ok((format!("torrent://local/{name}"), Some(b64)));
    }
    Ok((trimmed.to_string(), None))
}

fn read_torrent_preview_input(raw: &str) -> Result<(Option<String>, Option<String>)> {
    let trimmed = raw.trim();
    if looks_like_remote_or_magnet(trimmed) {
        return Ok((Some(trimmed.to_string()), None));
    }
    let path = Path::new(trimmed);
    if looks_like_local_torrent_file(path, trimmed) {
        let (_name, b64) = read_local_torrent_b64(path)?;
        return Ok((None, Some(b64)));
    }
    Ok((Some(trimmed.to_string()), None))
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

#[cfg(feature = "in-process-engine")]
fn default_db_path() -> PathBuf {
    let custom_env = std::env::var("ZING_DATA_DIR").ok();
    let exe_path = std::env::current_exe().ok();
    resolve_data_dir_from(custom_env.as_deref(), exe_path.as_deref()).join("state.db")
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

    #[test]
    fn resolve_pipe_name_is_stable_before_and_after_db_file_creation() {
        let tmp = TempDir::new().expect("tmp");
        let fresh_db = tmp.path().join("fresh_state.db");
        let before = resolve_pipe_name(None, Some(&fresh_db));
        std::fs::write(&fresh_db, b"").expect("create db");
        let after = resolve_pipe_name(None, Some(&fresh_db));
        assert_eq!(before, after);
        assert!(before.starts_with(r"\\.\pipe\zing.engine.db."));
    }

    #[test]
    fn read_local_torrent_b64_caps_size_within_ipc_frame_limit() {
        let tmp = TempDir::new().expect("tmp");
        let small = tmp.path().join("small.torrent");
        std::fs::write(&small, vec![0x61u8; 1024]).expect("write small");
        let (_, b64) = read_local_torrent_b64(&small).expect("small torrent");
        assert!(b64.len() + 4096 < zing_ipc::MAX_FRAME_BYTES);

        let huge = tmp.path().join("huge.torrent");
        let f = std::fs::File::create(&huge).expect("create huge");
        f.set_len((MAX_TORRENT_BYTES as u64) + 1).expect("set_len");
        assert!(read_local_torrent_b64(&huge).is_err());
    }

    #[test]
    fn discovers_desktop_binary_in_flat_dev_and_packaged_bin_layouts() {
        let tmp = TempDir::new().expect("tmp");
        let flat_dir = tmp.path().join("flat");
        let pkg_root = tmp.path().join("packaged");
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
    }

    #[cfg(windows)]
    #[test]
    fn concurrent_stdout_stderr_pipe_pump_handles_over_32kb_without_deadlock() {
        // Create two real 4 KiB Windows OS pipes and write 64 KiB to stderr BEFORE writing 64 KiB
        // to stdout on a single writer thread — sequential stdout-then-stderr reading would deadlock,
        // whereas `pump_pipes_concurrently` drains both cleanly.
        let (out_r, mut out_w) = std::io::pipe().expect("stdout pipe");
        let (err_r, mut err_w) = std::io::pipe().expect("stderr pipe");

        let writer = std::thread::spawn(move || {
            let err_payload = vec![b'E'; 64 * 1024];
            let out_payload = vec![b'O'; 64 * 1024];
            err_w.write_all(&err_payload).expect("write 64KiB stderr");
            out_w.write_all(&out_payload).expect("write 64KiB stdout");
            drop(err_w);
            drop(out_w);
        });

        let (out_bytes, err_bytes) =
            pump_pipes_concurrently(Some(out_r), Some(err_r), std::io::sink(), std::io::sink());
        writer.join().expect("join writer");
        assert_eq!(out_bytes, 64 * 1024);
        assert_eq!(err_bytes, 64 * 1024);

        // Also verify KillOnCloseJob assigns cleanly to a spawned child process.
        let mut child = Command::new("cmd")
            .args(["/C", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child");
        let _job = KillOnCloseJob::create_and_assign(&child).expect("assign job");
        assert!(child.wait().expect("wait child").success());
    }

    #[test]
    fn looks_like_local_torrent_file_ignores_plain_text_files() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let txt = dir.path().join("notes.txt");
        std::fs::write(&txt, b"hello world").expect("write txt");
        assert!(!looks_like_local_torrent_file(&txt, &txt.to_string_lossy()));

        let tor = dir.path().join("linux.torrent");
        std::fs::write(&tor, b"d4:infod4:name4:teste").expect("write tor");
        assert!(looks_like_local_torrent_file(&tor, &tor.to_string_lossy()));
    }
}
