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

/// Returns the manifest filename written for a browser target.
pub fn manifest_path_for(manifest_dir: &Path, browser: BrowserTarget) -> PathBuf {
    let filename = match browser {
        BrowserTarget::Firefox => format!("{NATIVE_HOST_NAME}.firefox.json"),
        BrowserTarget::Chrome | BrowserTarget::Edge | BrowserTarget::Brave => {
            format!("{NATIVE_HOST_NAME}.chromium.json")
        }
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

/// Locates `zing-nmh.exe` (or `idm-native-host.exe`) inside `exe_dir` (dev/flat layout) or
/// `exe_dir/bin/` (NSIS, WiX, and Portable ZIP packaged layout).
pub fn discover_nmh_binary_in_dir(exe_dir: &Path) -> PathBuf {
    let names = ["zing-nmh.exe", "idm-native-host.exe", "zing-nmh"];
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

/// Locates `zing-nmh.exe` (or `idm-native-host.exe`) alongside the current executable or in its
/// `bin/` subdirectory (NSIS/WiX/Portable packaged layouts).
pub fn discover_nmh_binary_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        return discover_nmh_binary_in_dir(dir);
    }
    PathBuf::from("zing-nmh.exe")
}

/// Installs Native Messaging Host manifest JSON files and registers `HKCU` Registry keys
/// for Chrome, Edge, Brave, and Firefox (skipping Registry mutation when `opts.dry_run` is true).
pub fn install_native_messaging_hosts(
    opts: &NmhInstallOptions,
) -> Result<BrowserIntegrationStatus, CoreError> {
    std::fs::create_dir_all(&opts.manifest_dir)?;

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
            manifest_exists: manifest_path.exists(),
            host_binary_exists: opts.host_binary_path.exists(),
        });
    }

    Ok(BrowserIntegrationStatus {
        host_name: NATIVE_HOST_NAME.to_string(),
        host_binary_path: opts.host_binary_path.to_string_lossy().to_string(),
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
            let _ = delete_hkcu_subkey(&subkey);
        }
        let keep_shared_chromium = matches!(
            browser,
            BrowserTarget::Chrome | BrowserTarget::Edge | BrowserTarget::Brave
        ) && [BrowserTarget::Chrome, BrowserTarget::Edge, BrowserTarget::Brave]
            .into_iter()
            .any(|other| {
                !opts.browsers.contains(&other)
                    && !opts.dry_run
                    && read_hkcu_default_string(&registry_subkey_for(other)).is_some()
            });
        if !keep_shared_chromium && manifest_path.exists() {
            let _ = std::fs::remove_file(&manifest_path);
        }

        statuses.push(BrowserRegistrationStatus {
            browser,
            registry_key: format!(r"HKCU\{subkey}"),
            manifest_path: manifest_path.to_string_lossy().to_string(),
            installed: false,
            manifest_exists: manifest_path.exists(),
            host_binary_exists: opts.host_binary_path.exists(),
        });
    }

    Ok(BrowserIntegrationStatus {
        host_name: NATIVE_HOST_NAME.to_string(),
        host_binary_path: opts.host_binary_path.to_string_lossy().to_string(),
        browsers: statuses,
    })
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

    let mut statuses = Vec::with_capacity(browsers.len());
    for browser in browsers {
        let manifest_path = manifest_path_for(manifest_dir, browser);
        let subkey = registry_subkey_for(browser);
        let manifest_exists = manifest_path.exists();
        let manifest_path_valid = |p: &Path| -> bool {
            let Ok(raw) = std::fs::read_to_string(p) else {
                return false;
            };
            let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
                return false;
            };
            val.get("path")
                .and_then(serde_json::Value::as_str)
                .map(|s| Path::new(s).is_file())
                .unwrap_or(false)
        };
        let installed = if check_registry {
            read_hkcu_default_string(&subkey)
                .map(|val| {
                    let p = Path::new(val.trim());
                    !val.trim().is_empty() && p.is_file() && manifest_path_valid(p)
                })
                .unwrap_or(false)
        } else {
            manifest_exists && manifest_path_valid(&manifest_path)
        };

        statuses.push(BrowserRegistrationStatus {
            browser,
            registry_key: format!(r"HKCU\{subkey}"),
            manifest_path: manifest_path.to_string_lossy().to_string(),
            installed,
            manifest_exists,
            host_binary_exists: host_binary_path.exists(),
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
fn read_hkcu_default_string(subkey: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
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
        if rc != 0 || kind != REG_SZ || bytes_needed < 2 {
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
        Some(String::from_utf16_lossy(&buf[..nul]))
    }
}

#[cfg(not(windows))]
fn read_hkcu_default_string(_subkey: &str) -> Option<String> {
    None
}

#[cfg(windows)]
fn delete_hkcu_subkey(subkey: &str) -> Result<(), CoreError> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteKeyW};
    let subkey_w = to_wide_null(subkey);
    // SAFETY: Valid null-terminated UTF-16 subkey under HKCU.
    unsafe {
        let _ = RegDeleteKeyW(HKEY_CURRENT_USER, subkey_w.as_ptr());
    }
    Ok(())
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
}
