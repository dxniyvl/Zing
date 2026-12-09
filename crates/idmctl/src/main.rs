use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sibling_zing_exe_from(current_exe: &Path) -> Option<PathBuf> {
    let dir = current_exe.parent()?;
    let bin_name = if cfg!(windows) { "zing.exe" } else { "zing" };
    Some(dir.join(bin_name))
}

fn resolve_sibling_zing_exe() -> Result<PathBuf, String> {
    let current_exe = std::env::current_exe()
        .map_err(|e| format!("failed to locate current executable: {e}"))?;
    let candidate = sibling_zing_exe_from(&current_exe)
        .ok_or_else(|| format!("executable '{}' has no parent directory", current_exe.display()))?;
    if candidate.is_file() {
        return Ok(candidate);
    }
    Err(format!(
        "sibling zing executable not found at '{}'",
        candidate.display()
    ))
}

#[cfg(windows)]
fn ignore_ctrl_c_in_wrapper() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    // SAFETY: `None` with `TRUE` (1) instructs Windows to ignore CTRL+C in this wrapper parent
    // while waiting for `zing.exe`. Called AFTER `Command::spawn()` so `zing.exe` does NOT
    // inherit the ignore attribute and still handles Ctrl+C cleanly (e.g. during `--wait`).
    unsafe {
        let _ = SetConsoleCtrlHandler(None, 1);
    }
}

#[cfg(not(windows))]
fn ignore_ctrl_c_in_wrapper() {}

fn run_wrapper(zing_exe: &Path, args: Vec<OsString>) -> Result<i32, String> {
    let mut cmd = Command::new(zing_exe);
    cmd.args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to launch '{}': {e}", zing_exe.display()))?;

    ignore_ctrl_c_in_wrapper();

    let status = child
        .wait()
        .map_err(|e| format!("failed waiting for '{}': {e}", zing_exe.display()))?;

    Ok(status.code().unwrap_or(1))
}

fn exit_status_code(code: i32) -> i32 {
    code
}

fn main() {
    let zing_exe = match resolve_sibling_zing_exe() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("idmctl error: {err}");
            std::process::exit(1);
        }
    };

    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match run_wrapper(&zing_exe, args) {
        Ok(code) => std::process::exit(exit_status_code(code)),
        Err(err) => {
            eprintln!("idmctl error: {err}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_sibling_zing_exe_in_same_directory() {
        let self_path = Path::new(r"C:\Program Files\Zing\bin\idmctl.exe");
        let expected = if cfg!(windows) {
            PathBuf::from(r"C:\Program Files\Zing\bin\zing.exe")
        } else {
            PathBuf::from(r"C:\Program Files\Zing\bin\zing")
        };
        assert_eq!(sibling_zing_exe_from(self_path), Some(expected));
    }

    #[test]
    fn preserves_full_32bit_exit_codes_without_u8_truncation() {
        assert_eq!(exit_status_code(256), 256);
        assert_eq!(exit_status_code(-1_073_741_510), -1_073_741_510);
    }
}
