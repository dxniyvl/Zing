use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use zing_ipc::{AntivirusConfig, AntivirusScanOutcome};

use crate::error::CoreError;
use crate::media::ffmpeg::{drain_stderr_tail, spawn_in_kill_on_close_job};
use crate::storage::file::to_windows_extended_path;

const DEFENDER_EXIT_CLEAN: i32 = 0;
const DEFENDER_EXIT_THREAT_DETECTED: i32 = 2;

/// Parses a Windows Defender Platform version directory name (e.g. `"4.18.24090.11-0"`)
/// into a numeric version tuple so version comparison is numerical rather than lexicographical.
fn parse_version_tuple(dir_name: &str) -> Vec<u64> {
    dir_name
        .split(['.', '-'])
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

/// Discovers the highest-versioned `MpCmdRun.exe` inside a Defender `Platform` directory,
/// sorting version directories numerically by parsed version tuple.
pub fn discover_windows_defender_in(platform_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(platform_dir).ok()?;
    let mut candidates: Vec<(Vec<u64>, String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let exe = e.path().join("MpCmdRun.exe");
            if !exe.is_file() {
                return None;
            }
            let dir_name = e.file_name().to_string_lossy().into_owned();
            let version = parse_version_tuple(&dir_name);
            Some((version, dir_name, exe))
        })
        .collect();

    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    candidates.pop().map(|(_, _, path)| path)
}

/// Discovers Windows Defender's `MpCmdRun.exe` (checking latest Platform dir first, then legacy path).
pub fn discover_windows_defender() -> Option<PathBuf> {
    if let Some(program_data) = std::env::var_os("ProgramData") {
        let platform_dir = PathBuf::from(program_data)
            .join("Microsoft")
            .join("Windows Defender")
            .join("Platform");
        if let Some(latest) = discover_windows_defender_in(&platform_dir) {
            return Some(latest);
        }
    }

    if let Some(program_files) = std::env::var_os("ProgramFiles") {
        let legacy = PathBuf::from(program_files)
            .join("Windows Defender")
            .join("MpCmdRun.exe");
        if legacy.is_file() {
            return Some(legacy);
        }
    }

    None
}

fn validate_scanner_executable_single(exe: &Path) -> Result<(), CoreError> {
    let raw = exe.to_string_lossy();
    if raw.trim().is_empty() || raw.contains('\0') {
        return Err(CoreError::Internal(
            "antivirus scanner executable path is empty or invalid".to_string(),
        ));
    }

    if let Some(ext) = exe.extension().and_then(|e| e.to_str()) {
        let ext_lower = ext.to_ascii_lowercase();
        if matches!(
            ext_lower.as_str(),
            "bat"
                | "cmd"
                | "ps1"
                | "vbs"
                | "vbe"
                | "js"
                | "jse"
                | "wsf"
                | "wsh"
                | "com"
                | "msi"
                | "scr"
                | "hta"
                | "lnk"
                | "py"
                | "pyw"
        ) {
            return Err(CoreError::Internal(format!(
                "refusing to invoke shell script wrapper '.{ext_lower}' as antivirus scanner (use a native executable)"
            )));
        }
        #[cfg(windows)]
        if ext_lower != "exe" {
            return Err(CoreError::Internal(format!(
                "antivirus scanner path must be a native .exe binary on Windows, got '.{ext_lower}'"
            )));
        }
    } else {
        #[cfg(windows)]
        return Err(CoreError::Internal(
            "antivirus scanner path must be a native .exe binary on Windows".to_string(),
        ));
    }

    if let Some(fname) = exe.file_name().and_then(|n| n.to_str()) {
        if fname.contains(':') {
            return Err(CoreError::Internal(format!(
                "refusing NTFS alternate data stream path '{fname}' as antivirus scanner"
            )));
        }
        let fname_lower = fname.to_ascii_lowercase();
        if matches!(
            fname_lower.as_str(),
            "cmd"
                | "cmd.exe"
                | "command.com"
                | "powershell"
                | "powershell.exe"
                | "pwsh"
                | "pwsh.exe"
                | "wscript"
                | "wscript.exe"
                | "cscript"
                | "cscript.exe"
                | "mshta"
                | "mshta.exe"
                | "rundll32"
                | "rundll32.exe"
                | "regsvr32"
                | "regsvr32.exe"
                | "msiexec"
                | "msiexec.exe"
                | "python"
                | "python.exe"
                | "python3"
                | "python3.exe"
                | "pythonw"
                | "pythonw.exe"
                | "node"
                | "node.exe"
                | "wsl"
                | "wsl.exe"
                | "sh"
                | "bash"
                | "bash.exe"
        ) {
            return Err(CoreError::Internal(format!(
                "refusing to invoke shell interpreter '{fname}' as antivirus scanner (use a native executable)"
            )));
        }
    }

    if !exe.is_absolute() {
        return Err(CoreError::Internal(
            "antivirus scanner executable path must be an absolute path".to_string(),
        ));
    }

    Ok(())
}

/// Validates that the configured scanner executable is an absolute native binary (never a shell
/// wrapper, script interpreter, or symlink/reparse point resolving to one) and returns the
/// canonicalized path when the file exists on disk.
pub fn resolve_validated_scanner_executable(exe: &Path) -> Result<PathBuf, CoreError> {
    validate_scanner_executable_single(exe)?;
    let ext_exe = to_windows_extended_path(exe);
    if std::fs::symlink_metadata(&ext_exe).is_ok() {
        let canonical = std::fs::canonicalize(&ext_exe).map_err(|e| {
            CoreError::Internal(format!(
                "failed to canonicalize antivirus scanner path {}: {e}",
                exe.display()
            ))
        })?;
        validate_scanner_executable_single(&canonical)?;
        return Ok(canonical);
    }
    Ok(ext_exe)
}

/// Validates that the configured scanner executable is an absolute native binary (never a shell
/// wrapper, script interpreter, or symlink/reparse point resolving to one).
pub fn validate_scanner_executable(exe: &Path) -> Result<(), CoreError> {
    let _ = resolve_validated_scanner_executable(exe)?;
    Ok(())
}

/// Validates that `args_template` contains `{file}` as a standalone argument token
/// and never embeds `{file}` inside a composite string or shell command.
pub fn validate_args_template(args_template: &[String]) -> Result<(), CoreError> {
    let mut has_file_token = false;
    for arg in args_template {
        if arg.contains('\0') {
            return Err(CoreError::Internal(
                "antivirus args_template contains forbidden NUL byte".to_string(),
            ));
        }
        if arg == "{file}" {
            has_file_token = true;
        } else if arg.contains("{file}") {
            return Err(CoreError::Internal(format!(
                "antivirus args_template must pass '{{file}}' as a standalone argument token, not interpolated inside '{arg}'"
            )));
        }
    }
    if !has_file_token {
        return Err(CoreError::Internal(
            "antivirus args_template must contain '{file}' as a standalone argument token"
                .to_string(),
        ));
    }
    Ok(())
}

/// Runs the configured antivirus scanner (or Windows Defender `MpCmdRun.exe`) against `file_path`.
///
/// Exit code semantics (Windows Defender `MpCmdRun.exe` convention):
/// - `0` -> `AntivirusScanOutcome::Clean`
/// - `2` -> `AntivirusScanOutcome::ThreatDetected` (quarantines file when `quarantine_on_detect == true`)
/// - any other non-zero exit code (e.g. `1`, lock/service errors) -> `AntivirusScanOutcome::ScanError`
///   WITHOUT quarantining the file.
pub async fn scan_file(
    config: &AntivirusConfig,
    file_path: &Path,
) -> Result<AntivirusScanOutcome, CoreError> {
    scan_file_cancellable(config, file_path, &CancellationToken::new()).await
}

fn strip_verbatim_prefix_for_short_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        if let Some(s) = path.to_str()
            && let Some(stripped) = s.strip_prefix(r"\\?\")
            && !stripped.starts_with(r"UNC\")
        {
            let candidate = Path::new(stripped);
            if candidate.as_os_str().encode_wide().count() < 240 {
                return candidate.to_path_buf();
            }
        }
    }
    path.to_path_buf()
}

fn threat_exit_code_for_scanner(exe: &Path) -> i32 {
    let fname = exe
        .file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(
        fname.as_str(),
        "clamscan" | "clamscan.exe" | "clamdscan" | "clamdscan.exe"
    ) {
        1
    } else {
        DEFENDER_EXIT_THREAT_DETECTED
    }
}

/// Cancellable counterpart of [`scan_file`]: immediately terminates the scanner child process
/// (and its Win32 Kill-on-Close Job Object) if `cancel` is triggered.
pub async fn scan_file_cancellable(
    config: &AntivirusConfig,
    file_path: &Path,
    cancel: &CancellationToken,
) -> Result<AntivirusScanOutcome, CoreError> {
    if !config.enabled {
        return Ok(AntivirusScanOutcome::Skipped);
    }
    if cancel.is_cancelled() {
        return Err(CoreError::Cancelled);
    }

    let exe = match &config.executable_path {
        Some(custom) if !custom.trim().is_empty() => PathBuf::from(custom.trim()),
        _ => tokio::task::spawn_blocking(discover_windows_defender)
            .await
            .ok()
            .flatten()
            .ok_or_else(|| {
                CoreError::Internal(
                    "Windows Defender MpCmdRun.exe not found and no custom antivirus path configured"
                        .to_string(),
                )
            })?,
    };

    let exe_check = exe.clone();
    let validated_exe = tokio::task::spawn_blocking(move || resolve_validated_scanner_executable(&exe_check))
        .await
        .map_err(|e| CoreError::Internal(e.to_string()))??;
    validate_args_template(&config.args_template)?;

    let ext_file_path = to_windows_extended_path(file_path);
    let canonical_path = strip_verbatim_prefix_for_short_path(&tokio::fs::canonicalize(&ext_file_path).await?);

    let mut cmd = Command::new(&validated_exe);
    for arg in &config.args_template {
        if arg == "{file}" {
            cmd.arg(&canonical_path);
        } else {
            cmd.arg(arg);
        }
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let (mut child, mut job_guard) = spawn_in_kill_on_close_job(&mut cmd).map_err(CoreError::Io)?;
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let mut stdout_task = tokio::spawn(async move {
        if let Some(io) = stdout_pipe {
            drain_stderr_tail(io, 16 * 1024).await
        } else {
            String::new()
        }
    });
    let mut stderr_task = tokio::spawn(async move {
        if let Some(io) = stderr_pipe {
            drain_stderr_tail(io, 16 * 1024).await
        } else {
            String::new()
        }
    });

    let timeout = Duration::from_secs(config.timeout_secs.max(5));
    let (status, stdout_raw, stderr_raw) = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            stdout_task.abort();
            stderr_task.abort();
            let _ = child.kill().await;
            if let Some(job) = job_guard.take() {
                job.terminate_and_wait(Duration::from_secs(2)).await;
            }
            return Err(CoreError::Cancelled);
        }
        timed = tokio::time::timeout(timeout, async {
            let st = child.wait().await.map_err(CoreError::Io)?;
            let out = (&mut stdout_task).await.unwrap_or_default();
            let err = (&mut stderr_task).await.unwrap_or_default();
            Ok::<_, CoreError>((st, out, err))
        }) => {
            match timed {
                Ok(res) => res?,
                Err(_) => {
                    stdout_task.abort();
                    stderr_task.abort();
                    let _ = child.kill().await;
                    if let Some(job) = job_guard.take() {
                        job.terminate_and_wait(Duration::from_secs(2)).await;
                    }
                    return Err(CoreError::Internal(format!(
                        "antivirus scan timed out after {}s",
                        config.timeout_secs
                    )));
                }
            }
        }
    };

    let exit_code = status.code().unwrap_or(-1);
    if exit_code == DEFENDER_EXIT_CLEAN {
        return Ok(AntivirusScanOutcome::Clean);
    }

    let stdout = stdout_raw.trim().to_string();
    let stderr = stderr_raw.trim().to_string();
    let details = match (stdout.is_empty(), stderr.is_empty()) {
        (false, false) => format!("{stdout} | {stderr}"),
        (false, true) => stdout,
        (true, false) => stderr,
        (true, true) => format!("scanner exited with code {exit_code}"),
    };

    if exit_code == threat_exit_code_for_scanner(&validated_exe) {
        let quarantined_path = if config.quarantine_on_detect {
            quarantine_detected_file(file_path).await
        } else {
            None
        };

        return Ok(AntivirusScanOutcome::ThreatDetected {
            exit_code,
            quarantined_path,
            details,
        });
    }

    // Exit code 1 or other non-zero codes indicate scanner/service/lock failures — never quarantine.
    Ok(AntivirusScanOutcome::ScanError { exit_code, details })
}

async fn quarantine_detected_file(file_path: &Path) -> Option<String> {
    let ext_file_path = to_windows_extended_path(file_path);
    if !tokio::fs::try_exists(&ext_file_path).await.unwrap_or(false) {
        return None;
    }
    let mut q_os = file_path.as_os_str().to_os_string();
    q_os.push(".zingquarantine");
    let q_path = PathBuf::from(q_os);
    let ext_q_path = to_windows_extended_path(&q_path);
    let src = ext_file_path;
    let dst = ext_q_path;
    match tokio::task::spawn_blocking(move || crate::storage::file::move_file_ex_replace(&src, &dst))
        .await
    {
        Ok(Ok(())) => Some(q_path.to_string_lossy().into_owned()),
        Ok(Err(err)) => {
            tracing::warn!(
                path = %file_path.display(),
                error = %err,
                "failed to quarantine threat-detected file (likely already removed or locked by real-time AV); preserving ThreatDetected outcome"
            );
            None
        }
        Err(join_err) => {
            tracing::warn!(
                path = %file_path.display(),
                error = %join_err,
                "quarantine task join failed; preserving ThreatDetected outcome"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn defender_discovery_sorts_versions_numerically() {
        let tmp = TempDir::new().expect("tmp");
        let older = tmp.path().join("4.18.9999.0-0");
        let newer = tmp.path().join("4.18.24090.11-0");
        let oldest = tmp.path().join("4.9.100.0-0");

        for dir in [&older, &newer, &oldest] {
            std::fs::create_dir_all(dir).expect("mkdir");
            std::fs::write(dir.join("MpCmdRun.exe"), b"stub").expect("write");
        }

        let found = discover_windows_defender_in(tmp.path()).expect("found defender");
        assert_eq!(found, newer.join("MpCmdRun.exe"));
    }

    #[test]
    fn rejects_shell_wrappers_and_interpolated_file_templates() {
        assert!(validate_scanner_executable(Path::new("cmd.exe")).is_err());
        assert!(validate_scanner_executable(Path::new(r"C:\Windows\System32\cmd.exe")).is_err());
        assert!(validate_scanner_executable(Path::new("scan.bat")).is_err());
        assert!(validate_scanner_executable(Path::new("scan.CMD")).is_err());
        assert!(validate_scanner_executable(Path::new("MpCmdRun.exe")).is_err());
        assert!(validate_scanner_executable(Path::new(r"C:\Windows\System32\cmd.exe:x.exe")).is_err());
        assert!(
            validate_scanner_executable(Path::new(r"C:\Program Files\Windows Defender\MpCmdRun.exe"))
                .is_ok()
        );
        assert_eq!(threat_exit_code_for_scanner(Path::new(r"C:\ClamAV\clamscan.exe")), 1);
        assert_eq!(
            threat_exit_code_for_scanner(Path::new(r"C:\Program Files\Windows Defender\MpCmdRun.exe")),
            2
        );
        #[cfg(windows)]
        {
            let short = Path::new(r"\\?\C:\Windows\notepad.exe");
            assert_eq!(strip_verbatim_prefix_for_short_path(short), Path::new(r"C:\Windows\notepad.exe"));
        }

        assert!(validate_args_template(&["-Scan".into()]).is_err());
        assert!(validate_args_template(&["-File={file}".into()]).is_err());
        assert!(validate_args_template(&["echo {file}".into()]).is_err());
        assert!(validate_args_template(&["-File".into(), "{file}".into()]).is_ok());
    }

    #[tokio::test]
    async fn quarantine_detected_file_handles_missing_and_existing_files_without_error() {
        let tmp = TempDir::new().expect("tmp");
        let missing = tmp.path().join("already_quarantined_by_defender.exe");
        assert_eq!(quarantine_detected_file(&missing).await, None);

        let present = tmp.path().join("eicar.bin");
        std::fs::write(&present, b"eicar").expect("write");
        let q = quarantine_detected_file(&present).await.expect("quarantined");
        assert!(q.ends_with("eicar.bin.zingquarantine"));
        assert!(!present.exists());
        assert!(Path::new(&q).exists());
    }
}
