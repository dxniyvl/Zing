use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crc32fast::Hasher as Crc32Hasher;
use flate2::Compression;
use flate2::write::DeflateEncoder;
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use zing_core::ipc_server::dispatch_rpc;
use zing_core::media::{
    DEFAULT_MAX_EXTRACT_BYTES, ManagedToolsManifest, ToolAssetSource, ToolEndpoints,
    ZipExtractTarget, detect_ytdlp_js_runtime_arg_for, extract_zip_filtered, is_valid_sha256_hex,
    load_managed_manifest, managed_ffmpeg_dir, managed_ffmpeg_path, managed_ffprobe_path,
    managed_quickjs_path, managed_ytdlp_path, parse_sha256_checksum, resolve_ffmpeg_binary_in,
    resolve_ffmpeg_binary_in_dirs, resolve_ffmpeg_binary_with_dirs,
    resolve_ffprobe_binary_in_dirs, resolve_ffprobe_binary_with_dirs, resolve_quickjs_binary_in,
    resolve_quickjs_binary_in_dirs, resolve_quickjs_binary_with_dirs, resolve_ytdlp_binary_in,
    validate_configured_quickjs_path, verify_quickjs_binary,
};
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{
    AppSettings, MediaToolKind, MediaToolSource, MediaToolsStatus, ServerEvent, ToolInstallStage,
};

struct MockToolBinaries {
    _dir: TempDir,
    ytdlp_bytes: Vec<u8>,
    quickjs_bytes: Vec<u8>,
    ffmpeg_bytes: Vec<u8>,
    ffprobe_bytes: Vec<u8>,
    custom_ytdlp_path: PathBuf,
    custom_quickjs_path: PathBuf,
    old_quickjs_path: PathBuf,
    custom_ffmpeg_path: PathBuf,
}

static MOCK_BINS: OnceLock<MockToolBinaries> = OnceLock::new();

fn compile_stub_exe(dir: &Path, filename: &str, stdout_line: &str) -> PathBuf {
    let src_path = dir.join(format!("{filename}.rs"));
    let exe_path = dir.join(filename);
    let src = format!(
        "fn main() {{\n    println!({stdout_line:?});\n}}\n"
    );
    std::fs::write(&src_path, src).expect("write stub src");
    let out = Command::new("rustc")
        .arg("-O")
        .arg("--crate-name")
        .arg("mock_tool_stub")
        .arg(&src_path)
        .arg("-o")
        .arg(&exe_path)
        .output()
        .expect("invoke rustc for mock tool binary");
    assert!(
        out.status.success(),
        "rustc failed compiling {filename}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    exe_path
}

fn mock_tool_binaries() -> &'static MockToolBinaries {
    MOCK_BINS.get_or_init(|| {
        let dir = TempDir::new().expect("mock bins dir");
        let ytdlp_name = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };
        let quickjs_name = if cfg!(windows) { "qjs.exe" } else { "qjs" };
        let old_quickjs_name = if cfg!(windows) {
            "qjs-old.exe"
        } else {
            "qjs-old"
        };
        let ffmpeg_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        let ffprobe_name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };

        let ytdlp = compile_stub_exe(dir.path(), ytdlp_name, "2026.11.30");
        let quickjs = compile_stub_exe(dir.path(), quickjs_name, "0.18.0");
        let ffmpeg = compile_stub_exe(
            dir.path(),
            ffmpeg_name,
            "ffmpeg version 9.1-lgpl-shared Copyright (c) 2000-2026 the FFmpeg developers",
        );
        let ffprobe = compile_stub_exe(
            dir.path(),
            ffprobe_name,
            "ffprobe version 9.1-lgpl-shared Copyright (c) 2000-2026 the FFmpeg developers",
        );

        let custom_dir = dir.path().join("custom");
        std::fs::create_dir_all(&custom_dir).expect("custom dir");
        let custom_ytdlp = compile_stub_exe(&custom_dir, ytdlp_name, "2099.01.01");
        let custom_quickjs = compile_stub_exe(&custom_dir, quickjs_name, "0.99.0");
        let old_quickjs = compile_stub_exe(&custom_dir, old_quickjs_name, "0.11.0");
        let custom_ffmpeg = compile_stub_exe(
            &custom_dir,
            ffmpeg_name,
            "ffmpeg version 9.9-custom Copyright (c) FFmpeg",
        );

        MockToolBinaries {
            ytdlp_bytes: std::fs::read(&ytdlp).expect("read mock ytdlp"),
            quickjs_bytes: std::fs::read(&quickjs).expect("read mock quickjs"),
            ffmpeg_bytes: std::fs::read(&ffmpeg).expect("read mock ffmpeg"),
            ffprobe_bytes: std::fs::read(&ffprobe).expect("read mock ffprobe"),
            custom_ytdlp_path: custom_ytdlp,
            custom_quickjs_path: custom_quickjs,
            old_quickjs_path: old_quickjs,
            custom_ffmpeg_path: custom_ffmpeg,
            _dir: dir,
        }
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Builds a deterministic in-memory ZIP archive (Deflate compressed) from `(entry_name, bytes)`.
fn build_zip_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();

    for &(name, data) in entries {
        let local_offset = out.len() as u32;
        let mut crc = Crc32Hasher::new();
        crc.update(data);
        let crc32 = crc.finalize();

        let mut enc = DeflateEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(data).expect("deflate write");
        let compressed = enc.finish().expect("deflate finish");

        let name_bytes = name.as_bytes();
        let name_len = name_bytes.len() as u16;
        let comp_len = compressed.len() as u32;
        let uncomp_len = data.len() as u32;

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&8u16.to_le_bytes()); // Deflate
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc32.to_le_bytes());
        out.extend_from_slice(&comp_len.to_le_bytes());
        out.extend_from_slice(&uncomp_len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        // Central directory header
        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&8u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc32.to_le_bytes());
        cd.extend_from_slice(&comp_len.to_le_bytes());
        cd.extend_from_slice(&uncomp_len.to_le_bytes());
        cd.extend_from_slice(&name_len.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&local_offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    let count = entries.len() as u16;
    out.extend_from_slice(&cd);

    // End of central directory record
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[derive(Clone)]
enum MockRoute {
    Redirect(String),
    Bytes {
        body: Vec<u8>,
        chunk_delay_ms: u64,
        chunk_size: usize,
    },
}

struct MockServer {
    base_url: String,
    active_asset_downloads: Arc<AtomicUsize>,
    max_concurrent_asset_downloads: Arc<AtomicUsize>,
    total_asset_requests: Arc<AtomicUsize>,
    shutdown: CancellationToken,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

async fn spawn_mock_server(routes: HashMap<String, MockRoute>) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock tools server");
    let addr = listener.local_addr().expect("local addr");
    let routes = Arc::new(routes);
    let active = Arc::new(AtomicUsize::new(0));
    let max_conc = Arc::new(AtomicUsize::new(0));
    let total_reqs = Arc::new(AtomicUsize::new(0));
    let shutdown = CancellationToken::new();

    let srv_shutdown = shutdown.clone();
    let srv_active = active.clone();
    let srv_max = max_conc.clone();
    let srv_total = total_reqs.clone();

    tokio::spawn(async move {
        loop {
            let accept = tokio::select! {
                _ = srv_shutdown.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((mut sock, _)) = accept else {
                break;
            };
            let routes = routes.clone();
            let active = srv_active.clone();
            let max_conc = srv_max.clone();
            let total = srv_total.clone();

            tokio::spawn(async move {
                let mut req_buf = vec![0u8; 4096];
                let Ok(n) = sock.read(&mut req_buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req_text = String::from_utf8_lossy(&req_buf[..n]);
                let mut first_line = req_text.lines().next().unwrap_or("").split_whitespace();
                let method = first_line.next().unwrap_or("GET");
                let path = first_line.next().unwrap_or("/");

                match routes.get(path) {
                    Some(MockRoute::Redirect(loc)) => {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                    Some(MockRoute::Bytes {
                        body,
                        chunk_delay_ms,
                        chunk_size,
                    }) => {
                        let is_asset = path.ends_with(".exe") || path.ends_with(".zip");
                        if is_asset && method == "GET" {
                            total.fetch_add(1, Ordering::SeqCst);
                            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                            max_conc.fetch_max(cur, Ordering::SeqCst);
                        }
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        if sock.write_all(header.as_bytes()).await.is_ok() && method != "HEAD" {
                            if *chunk_delay_ms == 0 {
                                let _ = sock.write_all(body).await;
                            } else {
                                let step = (*chunk_size).max(1);
                                for chunk in body.chunks(step) {
                                    if sock.write_all(chunk).await.is_err() {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_millis(*chunk_delay_ms)).await;
                                }
                            }
                        }
                        if is_asset && method == "GET" {
                            active.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    None => {
                        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                }
            });
        }
    });

    MockServer {
        base_url: format!("http://127.0.0.1:{}", addr.port()),
        active_asset_downloads: active,
        max_concurrent_asset_downloads: max_conc,
        total_asset_requests: total_reqs,
        shutdown,
    }
}

fn endpoints_for_mock(base: &str) -> ToolEndpoints {
    ToolEndpoints {
        ytdlp: ToolAssetSource {
            latest_release_url: Some(format!("{base}/yt-dlp/yt-dlp/releases/latest")),
            asset_url: format!("{base}/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe"),
            checksum_url: format!("{base}/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS"),
            asset_filename: "yt-dlp.exe".to_string(),
            checksum_filename: "SHA2-256SUMS".to_string(),
        },
        quickjs: ToolAssetSource {
            latest_release_url: None,
            asset_url: format!("{base}/dxniyvl/Zing/releases/latest/download/qjs.exe"),
            checksum_url: format!(
                "{base}/dxniyvl/Zing/releases/latest/download/MEDIA_TOOLS_SHA256SUMS.txt"
            ),
            asset_filename: "qjs.exe".to_string(),
            checksum_filename: "MEDIA_TOOLS_SHA256SUMS.txt".to_string(),
        },
        ffmpeg: ToolAssetSource {
            latest_release_url: None,
            asset_url: format!(
                "{base}/dxniyvl/Zing/releases/latest/download/zing-ffmpeg-win64-lgpl.zip"
            ),
            checksum_url: format!(
                "{base}/dxniyvl/Zing/releases/latest/download/MEDIA_TOOLS_SHA256SUMS.txt"
            ),
            asset_filename: "zing-ffmpeg-win64-lgpl.zip".to_string(),
            checksum_filename: "MEDIA_TOOLS_SHA256SUMS.txt".to_string(),
        },
        ..ToolEndpoints::default()
    }
}

fn has_staging_dirs(managed_dir: &Path) -> bool {
    std::fs::read_dir(managed_dir)
        .ok()
        .is_some_and(|mut it| {
            it.any(|entry| {
                entry
                    .ok()
                    .and_then(|e| e.file_name().into_string().ok())
                    .is_some_and(|name| name.starts_with(".staging-"))
            })
        })
}

fn make_engine(tmp: &TempDir, managed_dir: PathBuf, endpoints: ToolEndpoints) -> DownloadEngine {
    let mut cfg = EngineConfig::new(tmp.path().join("state.db"), tmp.path().join("downloads"));
    cfg.managed_tools_dir = Some(managed_dir);
    cfg.tool_endpoints = Some(endpoints);
    DownloadEngine::new(cfg).expect("create DownloadEngine")
}

#[test]
fn parses_media_tools_checksums_strictly_matching_exact_filenames() {
    let qjs_digest = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
    let ffmpeg_digest = "b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90a1";
    let decoys = "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff";

    // MEDIA_TOOLS_SHA256SUMS.txt format with decoy prefix/suffix filenames
    let media_tools_sums = format!(
        "{decoys}  not-qjs.exe\n\
         {decoys}  qjs.exe.bak\n\
         {qjs_digest}  qjs.exe\n\
         {decoys}  zing-ffmpeg-win64-lgpl.zip.sig\n\
         {ffmpeg_digest}  zing-ffmpeg-win64-lgpl.zip\n"
    );
    assert_eq!(
        parse_sha256_checksum(&media_tools_sums, Some("qjs.exe")).expect("exact qjs.exe match"),
        qjs_digest
    );
    assert_eq!(
        parse_sha256_checksum(&media_tools_sums, Some("zing-ffmpeg-win64-lgpl.zip"))
            .expect("exact zing-ffmpeg-win64-lgpl.zip match"),
        ffmpeg_digest
    );

    // GNU SHA2-256SUMS format (with multiple entries & binary `*` marker)
    let gnu = format!(
        "{decoys}  yt-dlp\n\
         {qjs_digest} *yt-dlp.exe\n\
         1111111111111111111111111111111111111111111111111111111111111111  yt-dlp.tar.gz\n"
    );
    assert_eq!(
        parse_sha256_checksum(&gnu, Some("yt-dlp.exe")).expect("parse gnu checksum"),
        qjs_digest
    );

    // Windows PowerShell `Get-FileHash | Format-List` & tabular formats
    let ps_list = format!(
        "\r\nAlgorithm : SHA256\r\nHash      : {}\r\nPath      : C:\\a\\qjs\\qjs.exe\r\n",
        qjs_digest.to_ascii_uppercase()
    );
    assert_eq!(
        parse_sha256_checksum(&ps_list, Some("qjs.exe")).expect("parse ps list checksum"),
        qjs_digest
    );

    let ps_table = format!(
        "Algorithm       Hash                                                                   Path\n\
         ---------       ----                                                                   ----\n\
         SHA256          {}       C:\\tmp\\qjs.exe\n",
        qjs_digest.to_ascii_uppercase()
    );
    assert_eq!(
        parse_sha256_checksum(&ps_table, Some("qjs.exe")).expect("parse ps table checksum"),
        qjs_digest
    );

    // Explicitly assert "Algorithm" is NEVER accepted as a hash under any format
    assert!(!is_valid_sha256_hex("Algorithm"));
    let only_header = "Algorithm : SHA256\nPath : qjs.exe\n";
    assert!(parse_sha256_checksum(only_header, Some("qjs.exe")).is_err());
    let bad_hash = "Algorithm : SHA256\nHash : Algorithm\nPath : qjs.exe\n";
    assert!(parse_sha256_checksum(bad_hash, Some("qjs.exe")).is_err());
    let gnu_bad = "Algorithm  qjs.exe\n";
    assert!(parse_sha256_checksum(gnu_bad, Some("qjs.exe")).is_err());
}

#[tokio::test]
async fn atomic_install_checksums_manifest_cleanup_and_resolution_priority() {
    let bins = mock_tool_binaries();
    let ffmpeg_zip = build_zip_bytes(&[
        (
            if cfg!(windows) {
                "bin/ffmpeg.exe"
            } else {
                "bin/ffmpeg"
            },
            &bins.ffmpeg_bytes,
        ),
        (
            if cfg!(windows) {
                "bin/ffprobe.exe"
            } else {
                "bin/ffprobe"
            },
            &bins.ffprobe_bytes,
        ),
        ("bin/avutil-60.dll", b"MOCK_LGPL_DLL_PAYLOAD"),
        ("COPYING.LGPLv2.1", b"GNU LESSER GENERAL PUBLIC LICENSE v2.1"),
        ("doc/README.txt", b"must not be extracted"),
    ]);

    let ytdlp_sha = sha256_hex(&bins.ytdlp_bytes);
    let quickjs_sha = sha256_hex(&bins.quickjs_bytes);
    let ffmpeg_sha = sha256_hex(&ffmpeg_zip);

    let mut routes = HashMap::new();
    // 302 tag locking for yt-dlp
    routes.insert(
        "/yt-dlp/yt-dlp/releases/latest".to_string(),
        MockRoute::Redirect("/yt-dlp/yt-dlp/releases/tag/2026.11.30".to_string()),
    );
    routes.insert(
        "/yt-dlp/yt-dlp/releases/download/2026.11.30/SHA2-256SUMS".to_string(),
        MockRoute::Bytes {
            body: format!("{ytdlp_sha}  yt-dlp.exe\n").into_bytes(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    routes.insert(
        "/yt-dlp/yt-dlp/releases/download/2026.11.30/yt-dlp.exe".to_string(),
        MockRoute::Bytes {
            body: bins.ytdlp_bytes.clone(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );

    // Zing-hosted MEDIA_TOOLS_SHA256SUMS.txt + qjs.exe + zing-ffmpeg-win64-lgpl.zip
    let media_sums = format!(
        "0000000000000000000000000000000000000000000000000000000000000000  not-qjs.exe\n\
         {quickjs_sha}  qjs.exe\n\
         {ffmpeg_sha}  zing-ffmpeg-win64-lgpl.zip\n"
    );
    routes.insert(
        "/dxniyvl/Zing/releases/latest/download/MEDIA_TOOLS_SHA256SUMS.txt".to_string(),
        MockRoute::Bytes {
            body: media_sums.into_bytes(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    routes.insert(
        "/dxniyvl/Zing/releases/latest/download/qjs.exe".to_string(),
        MockRoute::Bytes {
            body: bins.quickjs_bytes.clone(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    routes.insert(
        "/dxniyvl/Zing/releases/latest/download/zing-ffmpeg-win64-lgpl.zip".to_string(),
        MockRoute::Bytes {
            body: ffmpeg_zip,
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );

    let server = spawn_mock_server(routes).await;
    let tmp = TempDir::new().expect("tmp");
    let managed_dir = tmp.path().join("managed-bin");
    std::fs::create_dir_all(&managed_dir).expect("managed_dir");

    // Seed stale 1.0.1 deno.exe + legacy manifest.json with `"deno"` entry
    let stale_deno = managed_dir.join(if cfg!(windows) { "deno.exe" } else { "deno" });
    std::fs::write(&stale_deno, b"legacy deno").expect("write stale deno");
    let legacy_manifest = r#"{
        "tools": {
            "deno": {
                "version": "2.9.8",
                "release_tag": "v2.9.8",
                "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "installed_at_ms": 1700000000000
            }
        }
    }"#;
    std::fs::write(managed_dir.join("manifest.json"), legacy_manifest).expect("write legacy manifest");
    assert!(
        serde_json::from_str::<ManagedToolsManifest>(legacy_manifest).is_ok(),
        "legacy manifest.json must deserialize cleanly"
    );

    let engine = make_engine(&tmp, managed_dir.clone(), endpoints_for_mock(&server.base_url));
    let mut rx = engine.subscribe_events();
    let shutdown = CancellationToken::new();

    // Install all three tools via `tools.install` RPC
    let res = dispatch_rpc(
        &engine,
        "tools.install",
        json!({ "tools": ["ytdlp", "quickjs", "ffmpeg"] }),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect("tools.install succeeds");
    let status: MediaToolsStatus = serde_json::from_value(res).expect("parse MediaToolsStatus");

    // Verify installed paths, LGPL COPYING preserved, README skipped, stale deno.exe cleaned, zero staging dirs
    assert!(managed_ytdlp_path(&managed_dir).is_file());
    assert!(managed_quickjs_path(&managed_dir).is_file());
    assert!(!stale_deno.exists(), "stale deno.exe must be deleted after quickjs install");
    assert!(managed_ffmpeg_path(&managed_dir).is_file());
    assert!(managed_ffprobe_path(&managed_dir).is_file());
    assert!(managed_ffmpeg_dir(&managed_dir).join("avutil-60.dll").is_file());
    assert!(managed_ffmpeg_dir(&managed_dir).join("COPYING.LGPLv2.1").is_file());
    assert!(!managed_ffmpeg_dir(&managed_dir).join("README.txt").exists());
    assert!(!has_staging_dirs(&managed_dir));

    // Verify manifest.json persisted records and pruned legacy `"deno"`
    let manifest = load_managed_manifest(&managed_dir);
    assert!(!manifest.tools.contains_key("deno"));
    assert_eq!(manifest.tools["ytdlp"].release_tag.as_deref(), Some("2026.11.30"));
    assert_eq!(manifest.tools["ytdlp"].version, "2026.11.30");
    assert_eq!(manifest.tools["quickjs"].version, "0.18.0");
    assert_eq!(manifest.tools["ffmpeg"].version, "9.1-lgpl-shared");

    // Verify `tools.status` reports `managed` source and `up_to_date == Some(true)` for all three
    assert_eq!(status.ytdlp.source, MediaToolSource::Managed);
    assert_eq!(status.quickjs.source, MediaToolSource::Managed);
    assert_eq!(status.ffmpeg.source, MediaToolSource::Managed);
    assert_eq!(status.ytdlp.version.as_deref(), Some("2026.11.30"));
    assert_eq!(status.quickjs.version.as_deref(), Some("0.18.0"));
    assert_eq!(status.ffmpeg.version.as_deref(), Some("9.1-lgpl-shared"));
    assert_eq!(status.ytdlp.up_to_date, Some(true));
    assert_eq!(status.quickjs.up_to_date, Some(true));
    assert_eq!(status.ffmpeg.up_to_date, Some(true));

    // Explicitly verify `tools.status({ check_updates: true })` confirms up-to-date state
    let checked_status: MediaToolsStatus = serde_json::from_value(
        dispatch_rpc(
            &engine,
            "tools.status",
            json!({ "check_updates": true }),
            Instant::now(),
            &shutdown,
        )
        .await
        .expect("tools.status check_updates"),
    )
    .expect("parse checked MediaToolsStatus");
    assert_eq!(checked_status.ytdlp.up_to_date, Some(true));
    assert_eq!(checked_status.quickjs.up_to_date, Some(true));
    assert_eq!(checked_status.ffmpeg.up_to_date, Some(true));
    assert_eq!(checked_status.ytdlp.latest_version.as_deref(), Some("2026.11.30"));

    // Verify `--js-runtimes quickjs:<managed_path>` is emitted for yt-dlp
    let js_arg = detect_ytdlp_js_runtime_arg_for(None, Some(&managed_dir))
        .expect("quickjs runtime arg must be present");
    assert_eq!(
        js_arg,
        format!("quickjs:{}", managed_quickjs_path(&managed_dir).display())
    );

    // Verify `system.ping` surfaces `quickjs_available` & `quickjs_version`
    let ping = dispatch_rpc(&engine, "system.ping", json!({}), Instant::now(), &shutdown)
        .await
        .expect("system.ping");
    assert_eq!(ping["ffmpeg_available"], json!(true));
    assert_eq!(ping["ytdlp_available"], json!(true));
    assert_eq!(ping["ytdlp_version"], json!("2026.11.30"));
    assert_eq!(ping["quickjs_available"], json!(true));
    assert_eq!(ping["quickjs_version"], json!("0.18.0"));

    // Verify `evt.tools_install_progress` emitted completed events for all 3 tools
    let mut completed_tools = Vec::new();
    while let Ok(evt) = rx.try_recv() {
        if let ServerEvent::ToolsInstallProgress {
            tool,
            stage: ToolInstallStage::Completed,
            ..
        } = evt
        {
            completed_tools.push(tool);
        }
    }
    assert_eq!(
        completed_tools,
        vec![MediaToolKind::Ytdlp, MediaToolKind::Quickjs, MediaToolKind::Ffmpeg]
    );

    // Verify outdated QuickJS (< 0.12.0) and invalid custom stems/wrappers are rejected
    assert!(verify_quickjs_binary(&bins.old_quickjs_path).await.is_err());
    assert!(validate_configured_quickjs_path(r"C:\tools\evil.bat").is_err());
    assert!(validate_configured_quickjs_path(r"C:\tools\deno.exe").is_err());

    // Verify resolution priority: `custom` beats `managed` beats `path`
    let _ = dispatch_rpc(
        &engine,
        "settings.update",
        json!({
            "ytdlp_path": bins.custom_ytdlp_path.to_string_lossy(),
            "quickjs_path": bins.custom_quickjs_path.to_string_lossy(),
            "ffmpeg_path": bins.custom_ffmpeg_path.to_string_lossy(),
        }),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect("settings.update custom tool paths");

    let custom_status: MediaToolsStatus = serde_json::from_value(
        dispatch_rpc(&engine, "tools.status", json!({}), Instant::now(), &shutdown)
            .await
            .expect("tools.status"),
    )
    .expect("parse tools.status");
    assert_eq!(custom_status.ytdlp.source, MediaToolSource::Custom);
    assert_eq!(custom_status.ytdlp.version.as_deref(), Some("2099.01.01"));
    assert_eq!(custom_status.quickjs.source, MediaToolSource::Custom);
    assert_eq!(custom_status.quickjs.version.as_deref(), Some("0.99.0"));
    assert_eq!(custom_status.ffmpeg.source, MediaToolSource::Custom);
    assert_eq!(custom_status.ffmpeg.version.as_deref(), Some("9.9-custom"));

    // Direct resolver priority unit assertions (`custom` > `managed`)
    assert_eq!(
        resolve_ytdlp_binary_in(
            Some(bins.custom_ytdlp_path.to_str().expect("utf8")),
            Some(&managed_dir)
        ),
        Some((bins.custom_ytdlp_path.clone(), MediaToolSource::Custom))
    );
    assert_eq!(
        resolve_ytdlp_binary_in(None, Some(&managed_dir)),
        Some((managed_ytdlp_path(&managed_dir), MediaToolSource::Managed))
    );
    assert_eq!(
        resolve_quickjs_binary_in(
            Some(bins.custom_quickjs_path.to_str().expect("utf8")),
            Some(&managed_dir)
        ),
        Some((bins.custom_quickjs_path.clone(), MediaToolSource::Custom))
    );
    assert_eq!(
        resolve_quickjs_binary_in(None, Some(&managed_dir)),
        Some((managed_quickjs_path(&managed_dir), MediaToolSource::Managed))
    );
    assert_eq!(
        resolve_ffmpeg_binary_in(
            Some(bins.custom_ffmpeg_path.to_str().expect("utf8")),
            Some(&managed_dir)
        ),
        Some((bins.custom_ffmpeg_path.clone(), MediaToolSource::Custom))
    );
    assert_eq!(
        resolve_ffmpeg_binary_in(None, Some(&managed_dir)),
        Some((managed_ffmpeg_path(&managed_dir), MediaToolSource::Managed))
    );

    // Verify legacy v1.0.1 SQLite settings row containing `"deno_path"` deserializes cleanly
    let legacy_settings_json = r#"{"theme":"dark","deno_path":"C:\\old\\deno.exe","ytdlp_enabled":true}"#;
    let migrated: AppSettings =
        serde_json::from_str(legacy_settings_json).expect("legacy AppSettings deserializes");
    assert_eq!(migrated.quickjs_path, None);
}

#[tokio::test]
async fn checksum_mismatch_aborts_and_cleans_staging() {
    let bins = mock_tool_binaries();
    let wrong_sha = "0000000000000000000000000000000000000000000000000000000000000000";

    let mut routes = HashMap::new();
    routes.insert(
        "/yt-dlp/yt-dlp/releases/latest".to_string(),
        MockRoute::Redirect("/yt-dlp/yt-dlp/releases/tag/2026.11.30".to_string()),
    );
    routes.insert(
        "/yt-dlp/yt-dlp/releases/download/2026.11.30/SHA2-256SUMS".to_string(),
        MockRoute::Bytes {
            body: format!("{wrong_sha}  yt-dlp.exe\n").into_bytes(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    routes.insert(
        "/yt-dlp/yt-dlp/releases/download/2026.11.30/yt-dlp.exe".to_string(),
        MockRoute::Bytes {
            body: bins.ytdlp_bytes.clone(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );

    let server = spawn_mock_server(routes).await;
    let tmp = TempDir::new().expect("tmp");
    let managed_dir = tmp.path().join("managed-bin");
    let engine = make_engine(&tmp, managed_dir.clone(), endpoints_for_mock(&server.base_url));
    let shutdown = CancellationToken::new();

    let err = dispatch_rpc(
        &engine,
        "tools.install",
        json!({ "tools": ["ytdlp"] }),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect_err("checksum mismatch must fail");
    assert_eq!(err.code, zing_ipc::ErrorCode::ChecksumMismatch);
    assert!(!managed_ytdlp_path(&managed_dir).exists());
    assert!(!has_staging_dirs(&managed_dir));
}

#[tokio::test]
async fn zip_slip_and_64mib_cap_are_rejected_for_ffmpeg() {
    assert_eq!(DEFAULT_MAX_EXTRACT_BYTES, 64 * 1024 * 1024);
    let bins = mock_tool_binaries();

    let evil_ffmpeg_zip = build_zip_bytes(&[
        ("ffmpeg-master/bin/../../evil_ffmpeg.dll", b"PWNED"),
        (
            if cfg!(windows) {
                "ffmpeg-master/bin/ffmpeg.exe"
            } else {
                "ffmpeg-master/bin/ffmpeg"
            },
            &bins.ffmpeg_bytes,
        ),
        (
            if cfg!(windows) {
                "ffmpeg-master/bin/ffprobe.exe"
            } else {
                "ffmpeg-master/bin/ffprobe"
            },
            &bins.ffprobe_bytes,
        ),
    ]);

    let ffmpeg_sha = sha256_hex(&evil_ffmpeg_zip);

    let mut routes = HashMap::new();
    routes.insert(
        "/dxniyvl/Zing/releases/latest/download/MEDIA_TOOLS_SHA256SUMS.txt".to_string(),
        MockRoute::Bytes {
            body: format!("{ffmpeg_sha}  zing-ffmpeg-win64-lgpl.zip\n").into_bytes(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    routes.insert(
        "/dxniyvl/Zing/releases/latest/download/zing-ffmpeg-win64-lgpl.zip".to_string(),
        MockRoute::Bytes {
            body: evil_ffmpeg_zip,
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );

    let server = spawn_mock_server(routes).await;
    let tmp = TempDir::new().expect("tmp");
    let managed_dir = tmp.path().join("managed-bin");
    let engine = make_engine(&tmp, managed_dir.clone(), endpoints_for_mock(&server.base_url));
    let shutdown = CancellationToken::new();

    let ffmpeg_err = dispatch_rpc(
        &engine,
        "tools.install",
        json!({ "tools": ["ffmpeg"] }),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect_err("Zip-Slip in ffmpeg archive must be rejected");
    assert!(
        ffmpeg_err.message.to_ascii_lowercase().contains("zip-slip"),
        "expected Zip-Slip error, got: {}",
        ffmpeg_err.message
    );
    assert!(!managed_ffmpeg_path(&managed_dir).exists());
    assert!(!tmp.path().join("evil_ffmpeg.dll").exists());
    assert!(!has_staging_dirs(&managed_dir));

    // Also verify tight extract byte cap enforcement
    let cap_zip = build_zip_bytes(&[
        (
            if cfg!(windows) {
                "bin/ffmpeg.exe"
            } else {
                "bin/ffmpeg"
            },
            &bins.ffmpeg_bytes,
        ),
        (
            if cfg!(windows) {
                "bin/ffprobe.exe"
            } else {
                "bin/ffprobe"
            },
            &bins.ffprobe_bytes,
        ),
    ]);
    let cap_zip_path = tmp.path().join("cap.zip");
    std::fs::write(&cap_zip_path, cap_zip).expect("write cap zip");
    assert!(
        extract_zip_filtered(
            &cap_zip_path,
            &tmp.path().join("cap-out"),
            ZipExtractTarget::Ffmpeg,
            1024
        )
        .is_err(),
        "extract_zip_filtered must abort when uncompressed size exceeds cap"
    );
}

#[tokio::test]
async fn serializes_concurrent_installs_and_cleans_up_on_cancel() {
    let bins = mock_tool_binaries();
    let ytdlp_sha = sha256_hex(&bins.ytdlp_bytes);

    let mut routes = HashMap::new();
    routes.insert(
        "/yt-dlp/yt-dlp/releases/latest".to_string(),
        MockRoute::Redirect("/yt-dlp/yt-dlp/releases/tag/2026.11.30".to_string()),
    );
    routes.insert(
        "/yt-dlp/yt-dlp/releases/download/2026.11.30/SHA2-256SUMS".to_string(),
        MockRoute::Bytes {
            body: format!("{ytdlp_sha}  yt-dlp.exe\n").into_bytes(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    // Stream slowly across ~8 chunks (~120 ms total) so two concurrent installs would overlap without mutex
    let chunk_size = (bins.ytdlp_bytes.len() / 8).max(1);
    routes.insert(
        "/yt-dlp/yt-dlp/releases/download/2026.11.30/yt-dlp.exe".to_string(),
        MockRoute::Bytes {
            body: bins.ytdlp_bytes.clone(),
            chunk_delay_ms: 15,
            chunk_size,
        },
    );

    let server = spawn_mock_server(routes).await;
    let tmp = TempDir::new().expect("tmp");
    let managed_dir = tmp.path().join("managed-bin");
    let engine = Arc::new(make_engine(
        &tmp,
        managed_dir.clone(),
        endpoints_for_mock(&server.base_url),
    ));
    let shutdown = CancellationToken::new();

    // 1. Concurrent install serialization: fire two overlapping `tools.install` requests
    let e1 = Arc::clone(&engine);
    let e2 = Arc::clone(&engine);
    let s1 = shutdown.clone();
    let s2 = shutdown.clone();
    let (r1, r2) = tokio::join!(
        dispatch_rpc(&e1, "tools.install", json!({ "tools": ["ytdlp"] }), Instant::now(), &s1),
        dispatch_rpc(&e2, "tools.install", json!({ "tools": ["ytdlp"] }), Instant::now(), &s2),
    );
    r1.expect("first serialized install succeeds");
    r2.expect("second serialized install succeeds");
    assert_eq!(server.total_asset_requests.load(Ordering::SeqCst), 2);
    assert_eq!(
        server.max_concurrent_asset_downloads.load(Ordering::SeqCst),
        1,
        "concurrent tools.install calls must be serialized behind an async mutex"
    );
    assert_eq!(server.active_asset_downloads.load(Ordering::SeqCst), 0);
    assert!(!has_staging_dirs(&managed_dir));

    // 2. Cancellation mid-download cleans up staging directory cleanly
    let mut slow_routes = HashMap::new();
    slow_routes.insert(
        "/yt-dlp/yt-dlp/releases/latest".to_string(),
        MockRoute::Redirect("/yt-dlp/yt-dlp/releases/tag/2026.11.30".to_string()),
    );
    slow_routes.insert(
        "/yt-dlp/yt-dlp/releases/download/2026.11.30/SHA2-256SUMS".to_string(),
        MockRoute::Bytes {
            body: format!("{ytdlp_sha}  yt-dlp.exe\n").into_bytes(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    slow_routes.insert(
        "/yt-dlp/yt-dlp/releases/download/2026.11.30/yt-dlp.exe".to_string(),
        MockRoute::Bytes {
            body: bins.ytdlp_bytes.clone(),
            chunk_delay_ms: 120,
            chunk_size: (bins.ytdlp_bytes.len() / 20).max(1),
        },
    );
    let slow_server = spawn_mock_server(slow_routes).await;
    let tmp_cancel = TempDir::new().expect("tmp cancel");
    let cancel_managed = tmp_cancel.path().join("managed-bin");
    let cancel_engine = Arc::new(make_engine(
        &tmp_cancel,
        cancel_managed.clone(),
        endpoints_for_mock(&slow_server.base_url),
    ));
    let mut rx = cancel_engine.subscribe_events();
    let ce = Arc::clone(&cancel_engine);
    let cs = shutdown.clone();
    let install_task = tokio::spawn(async move {
        dispatch_rpc(&ce, "tools.install", json!({ "tools": ["ytdlp"] }), Instant::now(), &cs).await
    });

    // Wait until download has actually started streaming
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "timed out waiting for Downloading progress event");
        if let Ok(Ok(ServerEvent::ToolsInstallProgress {
            stage: ToolInstallStage::Downloading,
            ..
        })) = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await
        {
            break;
        }
    }

    let cancel_res = dispatch_rpc(
        &cancel_engine,
        "tools.cancel",
        json!({}),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect("tools.cancel RPC succeeds");
    assert_eq!(cancel_res["cancelled"], json!(true));

    let install_outcome = install_task.await.expect("install task joined");
    assert!(install_outcome.is_err(), "cancelled install must return error");
    assert!(!managed_ytdlp_path(&cancel_managed).exists());
    assert!(
        !has_staging_dirs(&cancel_managed),
        "staging dir must be cleaned up after cancellation"
    );
}

#[test]
fn resolver_priority_custom_managed_bundled_path() {
    let bins = mock_tool_binaries();
    let tmp = TempDir::new().expect("tmp");

    let managed_dir = tmp.path().join("managed");
    let exe_dir = tmp.path().join("app-root");
    let path_dir = tmp.path().join("sys-path");
    std::fs::create_dir_all(managed_ffmpeg_dir(&managed_dir)).expect("managed_ffmpeg_dir");
    std::fs::create_dir_all(exe_dir.join("bin").join("ffmpeg")).expect("bundled_ffmpeg_dir");
    std::fs::create_dir_all(&path_dir).expect("path_dir");

    let qjs_name = if cfg!(windows) { "qjs.exe" } else { "qjs" };
    let ffmpeg_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let ffprobe_name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };

    // 1. Seed PATH only
    let path_qjs = path_dir.join(qjs_name);
    let path_ffmpeg = path_dir.join(ffmpeg_name);
    let path_ffprobe = path_dir.join(ffprobe_name);
    std::fs::write(&path_qjs, &bins.quickjs_bytes).expect("write path qjs");
    std::fs::write(&path_ffmpeg, &bins.ffmpeg_bytes).expect("write path ffmpeg");
    std::fs::write(&path_ffprobe, &bins.ffprobe_bytes).expect("write path ffprobe");
    let path_os = path_dir.as_os_str();

    assert_eq!(
        resolve_quickjs_binary_with_dirs(None, Some(&managed_dir), Some(&exe_dir), Some(path_os)),
        Some((path_qjs.clone(), MediaToolSource::Path))
    );
    assert_eq!(
        resolve_ffmpeg_binary_with_dirs(None, Some(&managed_dir), Some(&exe_dir), Some(path_os)),
        Some((path_ffmpeg.clone(), MediaToolSource::Path))
    );
    assert_eq!(
        resolve_ffprobe_binary_with_dirs(None, Some(&managed_dir), Some(&exe_dir), Some(path_os)),
        Some(path_ffprobe.clone())
    );

    // 2. Add Bundled (<exe_dir>/bin/qjs.exe, <exe_dir>/bin/ffmpeg/ffmpeg.exe) -> beats PATH
    let bundled_qjs = exe_dir.join("bin").join(qjs_name);
    let bundled_ffmpeg = exe_dir.join("bin").join("ffmpeg").join(ffmpeg_name);
    let bundled_ffprobe = exe_dir.join("bin").join("ffmpeg").join(ffprobe_name);
    std::fs::write(&bundled_qjs, &bins.quickjs_bytes).expect("write bundled qjs");
    std::fs::write(&bundled_ffmpeg, &bins.ffmpeg_bytes).expect("write bundled ffmpeg");
    std::fs::write(&bundled_ffprobe, &bins.ffprobe_bytes).expect("write bundled ffprobe");

    assert_eq!(
        resolve_quickjs_binary_with_dirs(None, Some(&managed_dir), Some(&exe_dir), Some(path_os)),
        Some((bundled_qjs.clone(), MediaToolSource::Bundled))
    );
    assert_eq!(
        resolve_ffmpeg_binary_with_dirs(None, Some(&managed_dir), Some(&exe_dir), Some(path_os)),
        Some((bundled_ffmpeg.clone(), MediaToolSource::Bundled))
    );
    assert_eq!(
        resolve_ffprobe_binary_with_dirs(None, Some(&managed_dir), Some(&exe_dir), Some(path_os)),
        Some(bundled_ffprobe.clone())
    );

    // Also verify fallback <exe_dir>/bin/ffmpeg/bin/ffmpeg.exe layout
    let nested_exe_dir = tmp.path().join("app-root-nested");
    let nested_ffmpeg_bin = nested_exe_dir.join("bin").join("ffmpeg").join("bin");
    std::fs::create_dir_all(&nested_ffmpeg_bin).expect("nested_ffmpeg_bin");
    let nested_ffmpeg = nested_ffmpeg_bin.join(ffmpeg_name);
    let nested_ffprobe = nested_ffmpeg_bin.join(ffprobe_name);
    std::fs::write(&nested_ffmpeg, &bins.ffmpeg_bytes).expect("write nested ffmpeg");
    std::fs::write(&nested_ffprobe, &bins.ffprobe_bytes).expect("write nested ffprobe");
    assert_eq!(
        resolve_ffmpeg_binary_with_dirs(
            None,
            Some(&managed_dir),
            Some(&nested_exe_dir),
            Some(path_os)
        ),
        Some((nested_ffmpeg, MediaToolSource::Bundled))
    );
    assert_eq!(
        resolve_ffprobe_binary_with_dirs(
            None,
            Some(&managed_dir),
            Some(&nested_exe_dir),
            Some(path_os)
        ),
        Some(nested_ffprobe)
    );

    // 3. Add Managed -> beats Bundled and PATH
    let managed_qjs = managed_quickjs_path(&managed_dir);
    let managed_ffm = managed_ffmpeg_path(&managed_dir);
    let managed_ffp = managed_ffprobe_path(&managed_dir);
    std::fs::write(&managed_qjs, &bins.quickjs_bytes).expect("write managed qjs");
    std::fs::write(&managed_ffm, &bins.ffmpeg_bytes).expect("write managed ffmpeg");
    std::fs::write(&managed_ffp, &bins.ffprobe_bytes).expect("write managed ffprobe");

    assert_eq!(
        resolve_quickjs_binary_with_dirs(None, Some(&managed_dir), Some(&exe_dir), Some(path_os)),
        Some((managed_qjs, MediaToolSource::Managed))
    );
    assert_eq!(
        resolve_ffmpeg_binary_with_dirs(None, Some(&managed_dir), Some(&exe_dir), Some(path_os)),
        Some((managed_ffm, MediaToolSource::Managed))
    );
    assert_eq!(
        resolve_ffprobe_binary_with_dirs(None, Some(&managed_dir), Some(&exe_dir), Some(path_os)),
        Some(managed_ffp)
    );

    // 4. Explicit Custom -> beats Managed, Bundled, and PATH
    let custom_qjs = bins.custom_quickjs_path.clone();
    let custom_ffm = bins.custom_ffmpeg_path.clone();
    let custom_ffp = custom_ffm.parent().expect("parent").join(ffprobe_name);
    std::fs::write(&custom_ffp, &bins.ffprobe_bytes).expect("write custom ffprobe");

    assert_eq!(
        resolve_quickjs_binary_with_dirs(
            Some(custom_qjs.to_str().expect("utf8")),
            Some(&managed_dir),
            Some(&exe_dir),
            Some(path_os)
        ),
        Some((custom_qjs, MediaToolSource::Custom))
    );
    assert_eq!(
        resolve_ffmpeg_binary_with_dirs(
            Some(custom_ffm.to_str().expect("utf8")),
            Some(&managed_dir),
            Some(&exe_dir),
            Some(path_os)
        ),
        Some((custom_ffm.clone(), MediaToolSource::Custom))
    );
    assert_eq!(
        resolve_ffprobe_binary_with_dirs(
            Some(custom_ffm.to_str().expect("utf8")),
            Some(&managed_dir),
            Some(&exe_dir),
            Some(path_os)
        ),
        Some(custom_ffp)
    );
}

#[test]
fn resolver_priority_tools_dir_resource_dir_beats_exe_dir_beats_path() {
    let bins = mock_tool_binaries();
    let tmp = TempDir::new().expect("tmp");

    let managed_dir = tmp.path().join("managed");
    let resource_dir = tmp.path().join("resources");
    let exe_dir = tmp.path().join("portable-exe");
    let path_dir = tmp.path().join("sys-path");
    std::fs::create_dir_all(&managed_dir).expect("managed_dir");
    std::fs::create_dir_all(resource_dir.join("tools")).expect("resource_tools");
    std::fs::create_dir_all(exe_dir.join("tools")).expect("exe_tools");
    std::fs::create_dir_all(&path_dir).expect("path_dir");

    let qjs_name = if cfg!(windows) { "qjs.exe" } else { "qjs" };
    let ffmpeg_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let ffprobe_name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };

    // Seed PATH only
    let path_qjs = path_dir.join(qjs_name);
    let path_ffm = path_dir.join(ffmpeg_name);
    let path_ffp = path_dir.join(ffprobe_name);
    std::fs::write(&path_qjs, &bins.quickjs_bytes).expect("write path qjs");
    std::fs::write(&path_ffm, &bins.ffmpeg_bytes).expect("write path ffm");
    std::fs::write(&path_ffp, &bins.ffprobe_bytes).expect("write path ffp");
    let path_os = path_dir.as_os_str();

    // Seed <exe_dir>/tools/<bin> -> beats PATH
    let exe_qjs = exe_dir.join("tools").join(qjs_name);
    let exe_ffm = exe_dir.join("tools").join(ffmpeg_name);
    let exe_ffp = exe_dir.join("tools").join(ffprobe_name);
    std::fs::write(&exe_qjs, &bins.quickjs_bytes).expect("write exe qjs");
    std::fs::write(&exe_ffm, &bins.ffmpeg_bytes).expect("write exe ffm");
    std::fs::write(&exe_ffp, &bins.ffprobe_bytes).expect("write exe ffp");

    assert_eq!(
        resolve_quickjs_binary_in_dirs(None, Some(&managed_dir), Some(&resource_dir), Some(&exe_dir), Some(path_os)),
        Some((exe_qjs, MediaToolSource::Bundled))
    );
    assert_eq!(
        resolve_ffmpeg_binary_in_dirs(None, Some(&managed_dir), Some(&resource_dir), Some(&exe_dir), Some(path_os)),
        Some((exe_ffm, MediaToolSource::Bundled))
    );
    assert_eq!(
        resolve_ffprobe_binary_in_dirs(None, Some(&managed_dir), Some(&resource_dir), Some(&exe_dir), Some(path_os)),
        Some(exe_ffp)
    );

    // Seed <resource_dir>/tools/<bin> -> beats <exe_dir>/tools/<bin>
    let res_qjs = resource_dir.join("tools").join(qjs_name);
    let res_ffm = resource_dir.join("tools").join(ffmpeg_name);
    let res_ffp = resource_dir.join("tools").join(ffprobe_name);
    std::fs::write(&res_qjs, &bins.quickjs_bytes).expect("write res qjs");
    std::fs::write(&res_ffm, &bins.ffmpeg_bytes).expect("write res ffm");
    std::fs::write(&res_ffp, &bins.ffprobe_bytes).expect("write res ffp");

    assert_eq!(
        resolve_quickjs_binary_in_dirs(None, Some(&managed_dir), Some(&resource_dir), Some(&exe_dir), Some(path_os)),
        Some((res_qjs, MediaToolSource::Bundled))
    );
    assert_eq!(
        resolve_ffmpeg_binary_in_dirs(None, Some(&managed_dir), Some(&resource_dir), Some(&exe_dir), Some(path_os)),
        Some((res_ffm, MediaToolSource::Bundled))
    );
    assert_eq!(
        resolve_ffprobe_binary_in_dirs(None, Some(&managed_dir), Some(&resource_dir), Some(&exe_dir), Some(path_os)),
        Some(res_ffp)
    );
}
