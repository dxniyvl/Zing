use std::path::{Path, PathBuf};

use serde_json::json;
use zing_ipc::{BrowserIntegrationStatus, BrowserRegistrationStatus, BrowserTarget};

use crate::error::CoreError;

/// Canonical Native Messaging Host identifier registered in Chromium and Firefox.
pub const NATIVE_HOST_NAME: &str = "com.zing.nmh";

/// Default Gecko add-on ID declared in `apps/extension` Firefox manifest.
pub const FIREFOX_EXTENSION_ID: &str = "zing@zing-dm.dev";

/// Deterministic Chromium extension ID (`[a-p]{32}`) derived from the RSA-2048 SPKI `"key"`
/// embedded in `apps/extension/src/shared/manifest-factory.mjs`.
pub const DEFAULT_CHROMIUM_EXTENSION_ID: &str = "flenmfgcogbmkpkofogapodpcohdbjhf";

/// Options for installing/uninstalling Native Messaging manifests and Windows Registry keys.
#[derive(Debug, Clone)]
pub struct NmhInstallOptions {
    pub host_binary_path: PathBuf,
    pub manifest_dir: PathBuf,
    pub browsers: Vec<BrowserTarget>,
    /// Additional Chrome/Edge/Brave extension IDs (32-char `a-p` IDs from Developer Mode).
    pub chromium_extension_ids: Vec<String>,
    /// Additional Firefox Gecko extension IDs.
    pub firefox_extension_ids: Vec<String>,
    /// When `true`, writes manifest files into `manifest_dir` without modifying Windows Registry.
    pub dry_run: bool,
}

impl NmhInstallOptions {
    pub fn default_for_host(host_binary_path: PathBuf, manifest_dir: PathBuf) -> Self {
        Self {
            host_binary_path,
            manifest_dir,
            browsers: vec![
                BrowserTarget::Chrome,
                BrowserTarget::Edge,
                BrowserTarget::Brave,
                BrowserTarget::Firefox,
            ],
            chromium_extension_ids: Vec::new(),
            firefox_extension_ids: Vec::new(),
            dry_run: false,
        }
    }
}

/// Returns the `HKCU` subkey path for a given browser's Native Messaging host registration.
pub fn registry_subkey_for(browser: BrowserTarget) -> String {
    match browser {
        BrowserTarget::Chrome => {
            format!(r"Software\Google\Chrome\NativeMessagingHosts\{NATIVE_HOST_NAME}")
        }
        BrowserTarget::Edge => {
            format!(r"Software\Microsoft\Edge\NativeMessagingHosts\{NATIVE_HOST_NAME}")
        }
        BrowserTarget::Brave => {
            format!(r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\{NATIVE_HOST_NAME}")
        }
        BrowserTarget::Firefox => {
            format!(r"Software\Mozilla\NativeMessagingHosts\{NATIVE_HOST_NAME}")
        }
    }
}

/// Returns the per-browser manifest filename written for a browser target so Chromium-family
/// installations (Chrome, Edge, Brave) stay isolated and never clobber one another.
pub fn manifest_path_for(manifest_dir: &Path, browser: BrowserTarget) -> PathBuf {
    let filename = match browser {
        BrowserTarget::Firefox => format!("{NATIVE_HOST_NAME}.firefox.json"),
        BrowserTarget::Chrome => format!("{NATIVE_HOST_NAME}.chrome.json"),
        BrowserTarget::Edge => format!("{NATIVE_HOST_NAME}.edge.json"),
        BrowserTarget::Brave => format!("{NATIVE_HOST_NAME}.brave.json"),
    };
    manifest_dir.join(filename)
}

/// Generates the Native Messaging Host JSON manifest for Chromium or Firefox.
pub fn build_manifest_json(
    browser: BrowserTarget,
    host_binary_path: &Path,
    chromium_extension_ids: &[String],
    firefox_extension_ids: &[String],
) -> serde_json::Value {
    let path_str = host_binary_path.to_string_lossy().to_string();
    match browser {
        BrowserTarget::Firefox => {
            let mut allowed = vec![FIREFOX_EXTENSION_ID.to_string()];
            for id in firefox_extension_ids {
                let trimmed = id.trim();
                if !trimmed.is_empty() && !allowed.iter().any(|x| x == trimmed) {
                    allowed.push(trimmed.to_string());
                }
            }
            json!({
                "name": NATIVE_HOST_NAME,
                "description": "Zing Download Manager Native Messaging Host",
                "path": path_str,
                "type": "stdio",
                "allowed_extensions": allowed
            })
        }
        BrowserTarget::Chrome | BrowserTarget::Edge | BrowserTarget::Brave => {
            // Always retain the canonical pinned unpacked/release Chromium extension ID so adding
            // custom Developer Mode or Store IDs never breaks the bundled extension.
            let mut origins = vec![format!("chrome-extension://{DEFAULT_CHROMIUM_EXTENSION_ID}/")];
            for id in chromium_extension_ids {
                let normalized = id
                    .trim()
                    .trim_start_matches("chrome-extension://")
                    .trim_end_matches('/')
                    .to_ascii_lowercase();
                let valid_chromium_id = normalized.len() == 32
                    && normalized.bytes().all(|b| (b'a'..=b'p').contains(&b));
                if valid_chromium_id {
                    let origin = format!("chrome-extension://{normalized}/");
                    if !origins.iter().any(|x| x == &origin) {
                        origins.push(origin);
                    }
                }
            }
            json!({
                "name": NATIVE_HOST_NAME,
                "description": "Zing Download Manager Native Messaging Host",
                "path": path_str,
                "type": "stdio",
                "allowed_origins": origins
            })
        }
    }
}

/// Locates `zing-nmh.exe` inside `exe_dir` (dev/flat layout) or
/// `exe_dir/bin/` (NSIS, WiX, and Portable ZIP packaged layout).
pub fn discover_nmh_binary_in_dir(exe_dir: &Path) -> PathBuf {
    let names = ["zing-nmh.exe", "zing-nmh"];
    for name in names {
        let cand = exe_dir.join(name);
        if cand.is_file() {
            return cand;
        }
    }
    let bin_dir = exe_dir.join("bin");
    for name in names {
        let cand = bin_dir.join(name);
        if cand.is_file() {
            return cand;
        }
    }
    if bin_dir.is_dir() {
        bin_dir.join("zing-nmh.exe")
    } else {
        exe_dir.join("zing-nmh.exe")
    }
}

fn is_msix_packaged() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS};
        use windows_sys::Win32::Storage::Packaging::Appx::GetCurrentPackageFullName;

        let mut len: u32 = 0;
        // SAFETY: Passing a zero-length buffer queries whether the current process has a package identity.
        let rc = unsafe { GetCurrentPackageFullName(&mut len, std::ptr::null_mut()) };
        rc == ERROR_INSUFFICIENT_BUFFER || rc == ERROR_SUCCESS
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn host_binary_exists(path: &Path) -> bool {
    // Windows MSIX AppExecutionAlias entries use `IO_REPARSE_TAG_APPEXECLINK`, where `is_file()`
    // can return false; `symlink_metadata` inspects the alias stub itself without resolving it.
    path.is_file() || std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_dir())
}

/// Locates `zing-nmh.exe` alongside the current executable or in its
/// `bin/` subdirectory (NSIS/WiX/Portable packaged layouts), preferring the
/// stable `WindowsApps` execution alias when running as an MSIX package.
pub fn discover_nmh_binary_path() -> PathBuf {
    if is_msix_packaged()
        && let Some(local_app_data) = std::env::var_os("LOCALAPPDATA")
    {
        let alias = PathBuf::from(local_app_data)
            .join("Microsoft")
            .join("WindowsApps")
            .join("zing-nmh.exe");
        if host_binary_exists(&alias) {
            return alias;
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        return discover_nmh_binary_in_dir(dir);
    }
    PathBuf::from("zing-nmh.exe")
}

/// Repairs a single legacy Native Messaging manifest JSON file whose `"path"` still points to
/// `idm-native-host.exe` (case-insensitive) when sibling `zing-nmh.exe` exists.
/// Preserves all other fields (`allowed_origins`, `allowed_extensions`, etc.) and rewrites
/// the file atomically via a sibling temp file + rename.
pub fn repair_legacy_nmh_manifest_file(manifest_path: &Path) -> Result<bool, CoreError> {
    if !manifest_path.is_file() {
        return Ok(false);
    }
    let Ok(raw) = std::fs::read_to_string(manifest_path) else {
        return Ok(false);
    };
    let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Ok(false);
    };
    let Some(obj) = val.as_object_mut() else {
        return Ok(false);
    };
    let Some(path_str) = obj.get("path").and_then(serde_json::Value::as_str) else {
        return Ok(false);
    };
    let old_path = Path::new(path_str.trim());
    let matches_legacy_name = old_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("idm-native-host.exe"));
    if !matches_legacy_name {
        return Ok(false);
    }
    let new_host_path = old_path.with_file_name("zing-nmh.exe");
    if !new_host_path.is_file() {
        return Ok(false);
    }

    obj.insert(
        "path".to_string(),
        serde_json::Value::String(new_host_path.to_string_lossy().into_owned()),
    );
    let pretty =
        serde_json::to_string_pretty(&val).map_err(|e| CoreError::Internal(e.to_string()))?;

    let parent = manifest_path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = manifest_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("manifest.json");
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", uuid::Uuid::now_v7()));
    if let Err(err) = (|| -> Result<(), CoreError> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp_path)?;
        f.write_all(pretty.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp_path, manifest_path)?;
        Ok(())
    })() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(true)
}

/// Silently scans HKCU Native Messaging registrations for Chrome, Edge, Brave, and Firefox
/// and rewrites legacy `idm-native-host.exe` `"path"` entries to sibling `zing-nmh.exe` when
/// present on disk. Returns the number of manifests repaired.
pub fn repair_legacy_nmh_manifests() -> usize {
    let browsers = [
        BrowserTarget::Chrome,
        BrowserTarget::Edge,
        BrowserTarget::Brave,
        BrowserTarget::Firefox,
    ];
    let mut repaired = 0usize;
    for browser in browsers {
        let subkey = registry_subkey_for(browser);
        if let Some(raw_manifest_path) = read_hkcu_default_string(&subkey) {
            let trimmed = raw_manifest_path.trim();
            if !trimmed.is_empty()
                && matches!(repair_legacy_nmh_manifest_file(Path::new(trimmed)), Ok(true))
            {
                repaired += 1;
            }
        }
    }
    repaired
}

/// Installs Native Messaging Host manifest JSON files and registers `HKCU` Registry keys
/// for Chrome, Edge, Brave, and Firefox (skipping Registry mutation when `opts.dry_run` is true).
pub fn install_native_messaging_hosts(
    opts: &NmhInstallOptions,
) -> Result<BrowserIntegrationStatus, CoreError> {
    if !opts.dry_run && !host_binary_exists(&opts.host_binary_path) {
        return Err(CoreError::Internal(format!(
            "Native Messaging host binary not found at '{}'",
            opts.host_binary_path.display()
        )));
    }
    std::fs::create_dir_all(&opts.manifest_dir)?;

    let host_exists = host_binary_exists(&opts.host_binary_path);
    let host_path_str = opts.host_binary_path.to_string_lossy().to_string();
    let mut statuses = Vec::with_capacity(opts.browsers.len());
    for &browser in &opts.browsers {
        let manifest_path = manifest_path_for(&opts.manifest_dir, browser);
        let manifest = build_manifest_json(
            browser,
            &opts.host_binary_path,
            &opts.chromium_extension_ids,
            &opts.firefox_extension_ids,
        );
        let pretty = serde_json::to_string_pretty(&manifest)
            .map_err(|e| CoreError::Internal(e.to_string()))?;
        std::fs::write(&manifest_path, pretty)?;

        let subkey = registry_subkey_for(browser);
        let installed = if opts.dry_run {
            true
        } else {
            write_hkcu_default_string(&subkey, &manifest_path.to_string_lossy())?;
            true
        };

        statuses.push(BrowserRegistrationStatus {
            browser,
            registry_key: format!(r"HKCU\{subkey}"),
            manifest_path: manifest_path.to_string_lossy().to_string(),
            installed,
            manifest_exists: manifest_path.is_file(),
            host_binary_exists: host_exists,
            path_matches_current: host_exists,
            registered_host_path: Some(host_path_str.clone()),
            issue: if host_exists {
                None
            } else {
                Some("Host binary does not exist".to_string())
            },
        });
    }

    Ok(BrowserIntegrationStatus {
        host_name: NATIVE_HOST_NAME.to_string(),
        host_binary_path: host_path_str,
        browsers: statuses,
    })
}

/// Removes Native Messaging Host `HKCU` Registry keys and deletes manifest JSON files.
pub fn uninstall_native_messaging_hosts(
    opts: &NmhInstallOptions,
) -> Result<BrowserIntegrationStatus, CoreError> {
    let mut statuses = Vec::with_capacity(opts.browsers.len());
    for &browser in &opts.browsers {
        let manifest_path = manifest_path_for(&opts.manifest_dir, browser);
        let subkey = registry_subkey_for(browser);

        if !opts.dry_run {
            delete_hkcu_subkey(&subkey)?;
        }
        if manifest_path.exists() {
            let _ = std::fs::remove_file(&manifest_path);
        }

        statuses.push(BrowserRegistrationStatus {
            browser,
            registry_key: format!(r"HKCU\{subkey}"),
            manifest_path: manifest_path.to_string_lossy().to_string(),
            installed: false,
            manifest_exists: manifest_path.exists(),
            host_binary_exists: opts.host_binary_path.is_file(),
            path_matches_current: false,
            registered_host_path: None,
            issue: None,
        });
    }

    Ok(BrowserIntegrationStatus {
        host_name: NATIVE_HOST_NAME.to_string(),
        host_binary_path: opts.host_binary_path.to_string_lossy().to_string(),
        browsers: statuses,
    })
}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => {
            #[cfg(windows)]
            {
                host_binary_exists(a)
                    && host_binary_exists(b)
                    && a.to_string_lossy()
                        .eq_ignore_ascii_case(&b.to_string_lossy())
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
}

fn validate_manifest_file(
    browser: BrowserTarget,
    manifest_file: &Path,
    expected_host_binary: &Path,
) -> (Option<String>, bool, Option<String>) {
    let Ok(raw) = std::fs::read_to_string(manifest_file) else {
        return (
            None,
            false,
            Some("Manifest file is missing or unreadable".to_string()),
        );
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return (None, false, Some("Manifest file is not valid JSON".to_string()));
    };

    let registered_host = val
        .get("path")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    if val.get("name").and_then(serde_json::Value::as_str) != Some(NATIVE_HOST_NAME) {
        return (
            registered_host,
            false,
            Some(format!("Manifest 'name' must be '{NATIVE_HOST_NAME}'")),
        );
    }
    if val.get("type").and_then(serde_json::Value::as_str) != Some("stdio") {
        return (
            registered_host,
            false,
            Some("Manifest 'type' must be 'stdio'".to_string()),
        );
    }

    match browser {
        BrowserTarget::Firefox => {
            let has_canonical_ext = val
                .get("allowed_extensions")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .any(|id| id == FIREFOX_EXTENSION_ID)
                });
            if !has_canonical_ext {
                return (
                    registered_host,
                    false,
                    Some(format!(
                        "Manifest 'allowed_extensions' missing '{FIREFOX_EXTENSION_ID}'"
                    )),
                );
            }
        }
        BrowserTarget::Chrome | BrowserTarget::Edge | BrowserTarget::Brave => {
            let expected_origin = format!("chrome-extension://{DEFAULT_CHROMIUM_EXTENSION_ID}/");
            let has_canonical_origin = val
                .get("allowed_origins")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .any(|orig| orig.eq_ignore_ascii_case(&expected_origin))
                });
            if !has_canonical_origin {
                return (
                    registered_host,
                    false,
                    Some(format!(
                        "Manifest 'allowed_origins' missing '{expected_origin}'"
                    )),
                );
            }
        }
    }

    let Some(ref host_str) = registered_host else {
        return (None, false, Some("Manifest missing 'path'".to_string()));
    };
    let host_path = Path::new(host_str);
    if !host_binary_exists(host_path) {
        return (
            registered_host,
            false,
            Some("Registered host binary does not exist".to_string()),
        );
    }
    if !paths_refer_to_same_file(host_path, expected_host_binary) {
        return (
            registered_host,
            false,
            Some("Registered host binary points to a different Zing build".to_string()),
        );
    }

    (registered_host, true, None)
}

/// Inspects current Native Messaging registration status across Chrome, Edge, Brave, and Firefox.
pub fn inspect_browser_integration(
    manifest_dir: &Path,
    host_binary_path: &Path,
    check_registry: bool,
) -> BrowserIntegrationStatus {
    let browsers = [
        BrowserTarget::Chrome,
        BrowserTarget::Edge,
        BrowserTarget::Brave,
        BrowserTarget::Firefox,
    ];

    let host_exists = host_binary_exists(host_binary_path);
    let mut statuses = Vec::with_capacity(browsers.len());
    for browser in browsers {
        let manifest_path = manifest_path_for(manifest_dir, browser);
        let subkey = registry_subkey_for(browser);
        let manifest_exists = manifest_path.is_file();

        let mut effective_manifest_path = manifest_path.clone();
        let mut effective_manifest_exists = manifest_exists;

        let (installed, path_matches_current, registered_host_path, issue) = if check_registry {
            match read_hkcu_default_string(&subkey) {
                None => (
                    false,
                    false,
                    None,
                    Some("Registry entry missing".to_string()),
                ),
                Some(val) if val.trim().is_empty() => (
                    false,
                    false,
                    None,
                    Some("Registry entry is empty".to_string()),
                ),
                Some(val) => {
                    let reg_manifest_path = PathBuf::from(val.trim());
                    effective_manifest_path = reg_manifest_path.clone();
                    effective_manifest_exists = reg_manifest_path.is_file();
                    if !effective_manifest_exists {
                        (
                            false,
                            false,
                            None,
                            Some("Registry points to a missing manifest file".to_string()),
                        )
                    } else {
                        let (reg_host, matches_host, manifest_issue) =
                            validate_manifest_file(browser, &reg_manifest_path, host_binary_path);
                        if let Some(err) = manifest_issue {
                            (false, matches_host, reg_host, Some(err))
                        } else if !paths_refer_to_same_file(&reg_manifest_path, &manifest_path) {
                            (
                                false,
                                matches_host,
                                reg_host,
                                Some("Registry points to a manifest in a different data directory".to_string()),
                            )
                        } else {
                            (true, true, reg_host, None)
                        }
                    }
                }
            }
        } else if !manifest_exists {
            (
                false,
                false,
                None,
                Some("Manifest file does not exist".to_string()),
            )
        } else {
            let (reg_host, matches_host, manifest_issue) =
                validate_manifest_file(browser, &manifest_path, host_binary_path);
            let ok = manifest_issue.is_none();
            (ok, matches_host, reg_host, manifest_issue)
        };

        statuses.push(BrowserRegistrationStatus {
            browser,
            registry_key: format!(r"HKCU\{subkey}"),
            manifest_path: effective_manifest_path.to_string_lossy().to_string(),
            installed,
            manifest_exists: effective_manifest_exists,
            host_binary_exists: host_exists,
            path_matches_current,
            registered_host_path,
            issue,
        });
    }

    BrowserIntegrationStatus {
        host_name: NATIVE_HOST_NAME.to_string(),
        host_binary_path: host_binary_path.to_string_lossy().to_string(),
        browsers: statuses,
    }
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

#[cfg(windows)]
fn write_hkcu_default_string(subkey: &str, value: &str) -> Result<(), CoreError> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
        RegCreateKeyExW, RegSetValueExW,
    };

    let subkey_w = to_wide_null(subkey);
    let value_w = to_wide_null(value);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Valid null-terminated UTF-16 strings; created/opened HKEY is closed before returning.
    unsafe {
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            subkey_w.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        );
        if rc != 0 {
            return Err(CoreError::Internal(format!(
                "RegCreateKeyExW failed for HKCU\\{subkey}: Win32 error {rc}"
            )));
        }

        let byte_len = (value_w.len() * std::mem::size_of::<u16>()) as u32;
        let rc2 = RegSetValueExW(
            hkey,
            std::ptr::null(),
            0,
            REG_SZ,
            value_w.as_ptr().cast(),
            byte_len,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            return Err(CoreError::Internal(format!(
                "RegSetValueExW failed for HKCU\\{subkey}: Win32 error {rc2}"
            )));
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn write_hkcu_default_string(_subkey: &str, _value: &str) -> Result<(), CoreError> {
    Ok(())
}

#[cfg(windows)]
fn expand_env_vars(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 1..];
        if let Some(end) = after_start.find('%') {
            let var_name = &after_start[..end];
            if !var_name.is_empty()
                && let Ok(val) = std::env::var(var_name)
            {
                out.push_str(&val);
            } else {
                out.push('%');
                out.push_str(var_name);
                out.push('%');
            }
            rest = &after_start[end + 1..];
        } else {
            out.push('%');
            rest = after_start;
            break;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(windows)]
fn read_hkcu_default_string(subkey: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey, RegOpenKeyExW,
        RegQueryValueExW,
    };

    let subkey_w = to_wide_null(subkey);
    let mut hkey: HKEY = std::ptr::null_mut();

    // SAFETY: Standard two-step Registry default value read with null-terminated UTF-16 key.
    unsafe {
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey_w.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return None;
        }
        let mut bytes_needed: u32 = 0;
        let mut kind: u32 = 0;
        let rc = RegQueryValueExW(
            hkey,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut kind,
            std::ptr::null_mut(),
            &mut bytes_needed,
        );
        if rc != 0 || (kind != REG_SZ && kind != REG_EXPAND_SZ) || bytes_needed < 2 {
            RegCloseKey(hkey);
            return None;
        }
        let mut buf = vec![0u16; (bytes_needed as usize).div_ceil(2)];
        let rc2 = RegQueryValueExW(
            hkey,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut kind,
            buf.as_mut_ptr().cast(),
            &mut bytes_needed,
        );
        RegCloseKey(hkey);
        if rc2 != 0 {
            return None;
        }
        let nul = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let raw = String::from_utf16_lossy(&buf[..nul]);
        if kind == REG_EXPAND_SZ {
            Some(expand_env_vars(&raw))
        } else {
            Some(raw)
        }
    }
}

#[cfg(not(windows))]
fn read_hkcu_default_string(_subkey: &str) -> Option<String> {
    None
}

#[cfg(windows)]
fn delete_hkcu_subkey(subkey: &str) -> Result<(), CoreError> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteKeyW};
    let subkey_w = to_wide_null(subkey);
    // SAFETY: Valid null-terminated UTF-16 subkey under HKCU.
    let rc = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, subkey_w.as_ptr()) } as u32;
    if rc == ERROR_SUCCESS || rc == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        Err(CoreError::Io(std::io::Error::from_raw_os_error(rc as i32)))
    }
}

#[cfg(not(windows))]
fn delete_hkcu_subkey(_subkey: &str) -> Result<(), CoreError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn generates_valid_chromium_and_firefox_manifests_and_registry_keys_in_dry_run() {
        let tmp = std::env::temp_dir().join(format!("zing_nmh_test_{}", Uuid::now_v7()));
        let fake_exe = tmp.join("zing-nmh.exe");
        std::fs::create_dir_all(&tmp).expect("mkdir");
        std::fs::write(&fake_exe, b"MZ").expect("write fake exe");

        let manifest_dir = tmp.join("manifests");
        let mut opts = NmhInstallOptions::default_for_host(fake_exe.clone(), manifest_dir.clone());
        opts.chromium_extension_ids = vec!["abcdefghijklmnopabcdefghijklmnop".to_string()];
        opts.dry_run = true;

        let installed = install_native_messaging_hosts(&opts).expect("dry-run install");
        assert_eq!(installed.host_name, NATIVE_HOST_NAME);
        assert_eq!(installed.browsers.len(), 4);

        // Verify Chromium-family targets write isolated per-browser manifests
        let chrome_path = manifest_path_for(&manifest_dir, BrowserTarget::Chrome);
        let edge_path = manifest_path_for(&manifest_dir, BrowserTarget::Edge);
        let brave_path = manifest_path_for(&manifest_dir, BrowserTarget::Brave);
        let firefox_path = manifest_path_for(&manifest_dir, BrowserTarget::Firefox);
        let unique_paths: std::collections::HashSet<_> =
            [&chrome_path, &edge_path, &brave_path, &firefox_path].into_iter().collect();
        assert_eq!(unique_paths.len(), 4);
        for b in &installed.browsers {
            assert!(b.installed);
            assert!(b.manifest_exists);
            assert!(b.host_binary_exists);
        }

        // Verify Chromium manifest schema
        let chrome_manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(manifest_path_for(&manifest_dir, BrowserTarget::Chrome))
                .expect("read chrome manifest"),
        )
        .expect("parse chrome manifest");
        assert_eq!(chrome_manifest["name"], NATIVE_HOST_NAME);
        assert_eq!(chrome_manifest["type"], "stdio");
        assert_eq!(
            chrome_manifest["allowed_origins"][0],
            format!("chrome-extension://{DEFAULT_CHROMIUM_EXTENSION_ID}/")
        );
        assert_eq!(
            chrome_manifest["allowed_origins"][1],
            "chrome-extension://abcdefghijklmnopabcdefghijklmnop/"
        );

        // Verify Firefox manifest schema
        let ff_manifest: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(manifest_path_for(&manifest_dir, BrowserTarget::Firefox))
                .expect("read ff manifest"),
        )
        .expect("parse ff manifest");
        assert_eq!(ff_manifest["name"], NATIVE_HOST_NAME);
        assert_eq!(ff_manifest["type"], "stdio");
        assert_eq!(ff_manifest["allowed_extensions"][0], FIREFOX_EXTENSION_ID);

        // Verify Registry subkey paths
        assert!(registry_subkey_for(BrowserTarget::Chrome).contains(r"Google\Chrome"));
        assert!(registry_subkey_for(BrowserTarget::Edge).contains(r"Microsoft\Edge"));
        assert!(registry_subkey_for(BrowserTarget::Brave).contains(r"BraveSoftware\Brave-Browser"));
        assert!(registry_subkey_for(BrowserTarget::Firefox).contains(r"Mozilla\NativeMessagingHosts"));

        // Verify dry-run uninstall removes manifest files cleanly
        let uninstalled = uninstall_native_messaging_hosts(&opts).expect("dry-run uninstall");
        for b in &uninstalled.browsers {
            assert!(!b.installed);
            assert!(!b.manifest_exists);
        }

        // Verify default Chromium extension ID is strictly 32 chars in [a-p]
        assert_eq!(DEFAULT_CHROMIUM_EXTENSION_ID.len(), 32);
        assert!(
            DEFAULT_CHROMIUM_EXTENSION_ID
                .bytes()
                .all(|b| (b'a'..=b'p').contains(&b)),
            "DEFAULT_CHROMIUM_EXTENSION_ID must strictly match [a-p]{{32}}"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn discovers_nmh_binary_in_flat_dev_and_packaged_bin_layouts() {
        let tmp = std::env::temp_dir().join(format!("zing_nmh_layout_{}", Uuid::now_v7()));
        let flat_dir = tmp.join("flat");
        let packaged_dir = tmp.join("packaged");
        std::fs::create_dir_all(&flat_dir).expect("mkdir flat");
        std::fs::create_dir_all(packaged_dir.join("bin")).expect("mkdir packaged/bin");

        let flat_exe = flat_dir.join("zing-nmh.exe");
        let pkg_exe = packaged_dir.join("bin").join("zing-nmh.exe");
        std::fs::write(&flat_exe, b"MZ").expect("write flat");
        std::fs::write(&pkg_exe, b"MZ").expect("write pkg");

        assert_eq!(discover_nmh_binary_in_dir(&flat_dir), flat_exe);
        assert_eq!(discover_nmh_binary_in_dir(&packaged_dir), pkg_exe);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn inspect_detects_stale_host_path_and_invalid_manifest_schema() {
        let tmp = std::env::temp_dir().join(format!("zing_nmh_inspect_{}", Uuid::now_v7()));
        let debug_dir = tmp.join("debug");
        let release_dir = tmp.join("release");
        let manifest_dir = tmp.join("manifests");
        std::fs::create_dir_all(&debug_dir).expect("mkdir debug");
        std::fs::create_dir_all(&release_dir).expect("mkdir release");

        let debug_exe = debug_dir.join("zing-nmh.exe");
        let release_exe = release_dir.join("zing-nmh.exe");
        std::fs::write(&debug_exe, b"MZ").expect("write debug exe");
        std::fs::write(&release_exe, b"MZ").expect("write release exe");

        // 1. Install pointing to debug_exe
        let mut opts = NmhInstallOptions::default_for_host(debug_exe.clone(), manifest_dir.clone());
        opts.dry_run = true;
        install_native_messaging_hosts(&opts).expect("install debug");

        // Inspecting as debug_exe -> installed & path_matches_current == true
        let ok_status = inspect_browser_integration(&manifest_dir, &debug_exe, false);
        assert!(ok_status.browsers.iter().all(|b| b.installed && b.path_matches_current && b.issue.is_none()));

        // Inspecting as release_exe -> stale path detected!
        let stale_status = inspect_browser_integration(&manifest_dir, &release_exe, false);
        for b in &stale_status.browsers {
            assert!(!b.installed, "stale build path must not report installed");
            assert!(!b.path_matches_current);
            assert!(b.registered_host_path.is_some());
            assert!(
                b.issue
                    .as_deref()
                    .is_some_and(|i| i.contains("different Zing build")),
                "expected stale build issue, got {:?}",
                b.issue
            );
        }

        // 2. Corrupt Chromium manifest (missing canonical allowed_origins) & Firefox manifest (wrong type)
        let chrome_manifest_path = manifest_path_for(&manifest_dir, BrowserTarget::Chrome);
        std::fs::write(
            &chrome_manifest_path,
            serde_json::to_string_pretty(&json!({
                "name": NATIVE_HOST_NAME,
                "type": "stdio",
                "path": release_exe.to_string_lossy(),
                "allowed_origins": ["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/"]
            }))
            .unwrap(),
        )
        .expect("write bad chrome manifest");

        let ff_manifest_path = manifest_path_for(&manifest_dir, BrowserTarget::Firefox);
        std::fs::write(
            &ff_manifest_path,
            serde_json::to_string_pretty(&json!({
                "name": NATIVE_HOST_NAME,
                "type": "websocket",
                "path": release_exe.to_string_lossy(),
                "allowed_extensions": [FIREFOX_EXTENSION_ID]
            }))
            .unwrap(),
        )
        .expect("write bad ff manifest");

        let invalid_status = inspect_browser_integration(&manifest_dir, &release_exe, false);
        let chrome = invalid_status
            .browsers
            .iter()
            .find(|b| b.browser == BrowserTarget::Chrome)
            .unwrap();
        assert!(!chrome.installed);
        assert!(chrome.issue.as_deref().is_some_and(|i| i.contains("allowed_origins")));

        let ff = invalid_status
            .browsers
            .iter()
            .find(|b| b.browser == BrowserTarget::Firefox)
            .unwrap();
        assert!(!ff.installed);
        assert!(ff.issue.as_deref().is_some_and(|i| i.contains("stdio")));

        // 3. Non-dry-run install with missing binary fails explicitly
        let mut missing_opts =
            NmhInstallOptions::default_for_host(tmp.join("missing-zing-nmh.exe"), manifest_dir.clone());
        missing_opts.dry_run = false;
        let err = install_native_messaging_hosts(&missing_opts)
            .expect_err("non-dry-run install must fail when host binary is missing");
        assert!(err.to_string().contains("not found"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn repairs_legacy_idm_native_host_manifest_preserving_origins_and_extensions() {
        let tmp = std::env::temp_dir().join(format!("zing_nmh_repair_{}", Uuid::now_v7()));
        let bin_dir = tmp.join("bin");
        let manifest_dir = tmp.join("manifests");
        std::fs::create_dir_all(&bin_dir).expect("mkdir bin");
        std::fs::create_dir_all(&manifest_dir).expect("mkdir manifests");

        let legacy_exe = bin_dir.join("idm-native-host.exe");
        let new_exe = bin_dir.join("zing-nmh.exe");
        // Simulate portable overwrite upgrade where old idm-native-host.exe still lingers on disk.
        std::fs::write(&legacy_exe, b"MZ").expect("write legacy");

        let chrome_manifest = manifest_dir.join("com.zing.nmh.chrome.json");
        let custom_origin = "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/";
        std::fs::write(
            &chrome_manifest,
            serde_json::to_string_pretty(&json!({
                "name": NATIVE_HOST_NAME,
                "description": "Zing",
                "path": bin_dir.join("IDM-Native-Host.EXE").to_string_lossy(),
                "type": "stdio",
                "allowed_origins": [
                    format!("chrome-extension://{DEFAULT_CHROMIUM_EXTENSION_ID}/"),
                    custom_origin
                ]
            }))
            .unwrap(),
        )
        .expect("write chrome manifest");

        // Without sibling zing-nmh.exe -> must not rewrite.
        assert!(!repair_legacy_nmh_manifest_file(&chrome_manifest).expect("no sibling"));

        // Once sibling zing-nmh.exe exists (even with legacy exe still present) -> rewrites path!
        std::fs::write(&new_exe, b"MZ").expect("write zing-nmh");
        assert!(repair_legacy_nmh_manifest_file(&chrome_manifest).expect("repair chrome"));
        let repaired_chrome: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&chrome_manifest).unwrap()).unwrap();
        assert_eq!(repaired_chrome["path"], new_exe.to_string_lossy().as_ref());
        assert_eq!(repaired_chrome["allowed_origins"][1], custom_origin);

        // Firefox manifest with allowed_extensions preserved
        let ff_manifest = manifest_dir.join("com.zing.nmh.firefox.json");
        std::fs::write(
            &ff_manifest,
            serde_json::to_string_pretty(&json!({
                "name": NATIVE_HOST_NAME,
                "path": legacy_exe.to_string_lossy(),
                "type": "stdio",
                "allowed_extensions": [FIREFOX_EXTENSION_ID, "custom@example.org"]
            }))
            .unwrap(),
        )
        .expect("write ff manifest");
        assert!(repair_legacy_nmh_manifest_file(&ff_manifest).expect("repair ff"));
        let repaired_ff: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&ff_manifest).unwrap()).unwrap();
        assert_eq!(repaired_ff["path"], new_exe.to_string_lossy().as_ref());
        assert_eq!(repaired_ff["allowed_extensions"][1], "custom@example.org");

        // Invalid JSON -> safely ignored (returns Ok(false))
        let bad_manifest = manifest_dir.join("bad.json");
        std::fs::write(&bad_manifest, b"{not json").expect("write bad");
        assert!(!repair_legacy_nmh_manifest_file(&bad_manifest).expect("invalid json"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
