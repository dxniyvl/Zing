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
    ToolAssetSource, ToolEndpoints, detect_ytdlp_js_runtime_arg_for, is_valid_sha256_hex,
    load_managed_manifest, managed_deno_path, managed_ffmpeg_dir, managed_ffmpeg_path,
    managed_ffprobe_path, managed_ytdlp_path, parse_sha256_checksum, resolve_deno_binary_in,
    resolve_ffmpeg_binary_in, resolve_ytdlp_binary_in,
};
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{MediaToolKind, MediaToolSource, MediaToolsStatus, ServerEvent, ToolInstallStage};

struct MockToolBinaries {
    _dir: TempDir,
    ytdlp_bytes: Vec<u8>,
    deno_bytes: Vec<u8>,
    ffmpeg_bytes: Vec<u8>,
    ffprobe_bytes: Vec<u8>,
    custom_ytdlp_path: PathBuf,
    custom_deno_path: PathBuf,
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
        let deno_name = if cfg!(windows) { "deno.exe" } else { "deno" };
        let ffmpeg_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        let ffprobe_name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };

        let ytdlp = compile_stub_exe(dir.path(), ytdlp_name, "2026.11.30");
        let deno = compile_stub_exe(
            dir.path(),
            deno_name,
            "deno 2.9.9 (stable, release, x86_64-pc-windows-msvc)",
        );
        let ffmpeg = compile_stub_exe(
            dir.path(),
            ffmpeg_name,
            "ffmpeg version 7.1-lgpl-shared Copyright (c) 2000-2026 the FFmpeg developers",
        );
        let ffprobe = compile_stub_exe(
            dir.path(),
            ffprobe_name,
            "ffprobe version 7.1-lgpl-shared Copyright (c) 2000-2026 the FFmpeg developers",
        );

        let custom_dir = dir.path().join("custom");
        std::fs::create_dir_all(&custom_dir).expect("custom dir");
        let custom_ytdlp = compile_stub_exe(&custom_dir, ytdlp_name, "2099.01.01");
        let custom_deno = compile_stub_exe(&custom_dir, deno_name, "deno 9.9.9 (custom)");
        let custom_ffmpeg = compile_stub_exe(
            &custom_dir,
            ffmpeg_name,
            "ffmpeg version 9.9-custom Copyright (c) FFmpeg",
        );

        MockToolBinaries {
            ytdlp_bytes: std::fs::read(&ytdlp).expect("read mock ytdlp"),
            deno_bytes: std::fs::read(&deno).expect("read mock deno"),
            ffmpeg_bytes: std::fs::read(&ffmpeg).expect("read mock ffmpeg"),
            ffprobe_bytes: std::fs::read(&ffprobe).expect("read mock ffprobe"),
            custom_ytdlp_path: custom_ytdlp,
            custom_deno_path: custom_deno,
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
        deno: ToolAssetSource {
            latest_release_url: Some(format!("{base}/denoland/deno/releases/latest")),
            asset_url: format!(
                "{base}/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip"
            ),
            checksum_url: format!(
                "{base}/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip.sha256sum"
            ),
            asset_filename: "deno-x86_64-pc-windows-msvc.zip".to_string(),
            checksum_filename: "deno-x86_64-pc-windows-msvc.zip.sha256sum".to_string(),
        },
        ffmpeg: ToolAssetSource {
            latest_release_url: None,
            asset_url: format!(
                "{base}/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-lgpl-shared.zip"
            ),
            checksum_url: format!(
                "{base}/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/checksums.sha256"
            ),
            asset_filename: "ffmpeg-master-latest-win64-lgpl-shared.zip".to_string(),
            checksum_filename: "checksums.sha256".to_string(),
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
fn parses_gnu_and_powershell_checksums_strictly_rejecting_algorithm() {
    let digest = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";

    // GNU SHA2-256SUMS format (with multiple entries & binary `*` marker)
    let gnu = format!(
        "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff  yt-dlp\n\
         {digest} *yt-dlp.exe\n\
         1111111111111111111111111111111111111111111111111111111111111111  yt-dlp.tar.gz\n"
    );
    assert_eq!(
        parse_sha256_checksum(&gnu, Some("yt-dlp.exe")).expect("parse gnu checksum"),
        digest
    );

    // Windows PowerShell `Get-FileHash | Format-List` format (real deno release format)
    let ps_list = format!(
        "\r\nAlgorithm : SHA256\r\nHash      : {}\r\nPath      : C:\\a\\deno\\target\\release\\deno-x86_64-pc-windows-msvc.zip\r\n",
        digest.to_ascii_uppercase()
    );
    assert_eq!(
        parse_sha256_checksum(&ps_list, Some("deno-x86_64-pc-windows-msvc.zip"))
            .expect("parse ps list checksum"),
        digest
    );

    // Windows PowerShell tabular `Get-FileHash` format
    let ps_table = format!(
        "Algorithm       Hash                                                                   Path\n\
         ---------       ----                                                                   ----\n\
         SHA256          {}       C:\\tmp\\deno-x86_64-pc-windows-msvc.zip\n",
        digest.to_ascii_uppercase()
    );
    assert_eq!(
        parse_sha256_checksum(&ps_table, Some("deno-x86_64-pc-windows-msvc.zip"))
            .expect("parse ps table checksum"),
        digest
    );

    // Explicitly assert "Algorithm" is NEVER accepted as a hash under any format
    assert!(!is_valid_sha256_hex("Algorithm"));
    let only_header = "Algorithm : SHA256\nPath : deno-x86_64-pc-windows-msvc.zip\n";
    assert!(parse_sha256_checksum(only_header, Some("deno-x86_64-pc-windows-msvc.zip")).is_err());
    let bad_hash = "Algorithm : SHA256\nHash : Algorithm\nPath : deno-x86_64-pc-windows-msvc.zip\n";
    assert!(parse_sha256_checksum(bad_hash, Some("deno-x86_64-pc-windows-msvc.zip")).is_err());
    let gnu_bad = "Algorithm  deno-x86_64-pc-windows-msvc.zip\n";
    assert!(parse_sha256_checksum(gnu_bad, Some("deno-x86_64-pc-windows-msvc.zip")).is_err());
}

#[tokio::test]
async fn atomic_install_tag_locking_manifest_and_resolution_priority() {
    let bins = mock_tool_binaries();
    let deno_zip = build_zip_bytes(&[
        (if cfg!(windows) { "deno.exe" } else { "deno" }, &bins.deno_bytes),
    ]);
    let ffmpeg_zip = build_zip_bytes(&[
        (
            if cfg!(windows) {
                "ffmpeg-master-latest-win64-lgpl-shared/bin/ffmpeg.exe"
            } else {
                "ffmpeg-master-latest-win64-lgpl-shared/bin/ffmpeg"
            },
            &bins.ffmpeg_bytes,
        ),
        (
            if cfg!(windows) {
                "ffmpeg-master-latest-win64-lgpl-shared/bin/ffprobe.exe"
            } else {
                "ffmpeg-master-latest-win64-lgpl-shared/bin/ffprobe"
            },
            &bins.ffprobe_bytes,
        ),
        (
            "ffmpeg-master-latest-win64-lgpl-shared/bin/avutil-60.dll",
            b"MOCK_LGPL_DLL_PAYLOAD",
        ),
        (
            "ffmpeg-master-latest-win64-lgpl-shared/doc/README.txt",
            b"must not be extracted",
        ),
    ]);

    let ytdlp_sha = sha256_hex(&bins.ytdlp_bytes);
    let deno_sha = sha256_hex(&deno_zip);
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

    // 302 tag locking + PowerShell Get-FileHash checksum for deno
    routes.insert(
        "/denoland/deno/releases/latest".to_string(),
        MockRoute::Redirect("/denoland/deno/releases/tag/v2.9.9".to_string()),
    );
    routes.insert(
        "/denoland/deno/releases/download/v2.9.9/deno-x86_64-pc-windows-msvc.zip.sha256sum"
            .to_string(),
        MockRoute::Bytes {
            body: format!(
                "\r\nAlgorithm : SHA256\r\nHash      : {}\r\nPath      : C:\\a\\deno\\deno-x86_64-pc-windows-msvc.zip\r\n",
                deno_sha.to_ascii_uppercase()
            )
            .into_bytes(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    routes.insert(
        "/denoland/deno/releases/download/v2.9.9/deno-x86_64-pc-windows-msvc.zip".to_string(),
        MockRoute::Bytes {
            body: deno_zip,
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );

    // FFmpeg LGPL shared rolling latest tag
    routes.insert(
        "/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/checksums.sha256".to_string(),
        MockRoute::Bytes {
            body: format!("{ffmpeg_sha}  ffmpeg-master-latest-win64-lgpl-shared.zip\n").into_bytes(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    routes.insert(
        "/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-lgpl-shared.zip".to_string(),
        MockRoute::Bytes {
            body: ffmpeg_zip,
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );

    let server = spawn_mock_server(routes).await;
    let tmp = TempDir::new().expect("tmp");
    let managed_dir = tmp.path().join("managed-bin");
    let engine = make_engine(&tmp, managed_dir.clone(), endpoints_for_mock(&server.base_url));
    let mut rx = engine.subscribe_events();
    let shutdown = CancellationToken::new();

    // Install all three tools via `tools.install` RPC
    let res = dispatch_rpc(
        &engine,
        "tools.install",
        json!({ "tools": ["ytdlp", "deno", "ffmpeg"] }),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect("tools.install succeeds");
    let status: MediaToolsStatus = serde_json::from_value(res).expect("parse MediaToolsStatus");

    // Verify installed paths, filtered extraction (DLL kept, README skipped), and zero staging dirs
    assert!(managed_ytdlp_path(&managed_dir).is_file());
    assert!(managed_deno_path(&managed_dir).is_file());
    assert!(managed_ffmpeg_path(&managed_dir).is_file());
    assert!(managed_ffprobe_path(&managed_dir).is_file());
    assert!(managed_ffmpeg_dir(&managed_dir).join("avutil-60.dll").is_file());
    assert!(!managed_ffmpeg_dir(&managed_dir).join("README.txt").exists());
    assert!(!has_staging_dirs(&managed_dir));

    // Verify manifest.json persisted release tags, versions, and SHA-256 digests
    let manifest = load_managed_manifest(&managed_dir);
    assert_eq!(manifest.tools["ytdlp"].release_tag.as_deref(), Some("2026.11.30"));
    assert_eq!(manifest.tools["ytdlp"].version, "2026.11.30");
    assert_eq!(manifest.tools["deno"].release_tag.as_deref(), Some("v2.9.9"));
    assert_eq!(manifest.tools["deno"].version, "2.9.9");
    assert_eq!(manifest.tools["ffmpeg"].version, "7.1-lgpl-shared");

    // Verify `tools.status` reports `managed` source and `up_to_date == Some(true)` for all three
    assert_eq!(status.ytdlp.source, MediaToolSource::Managed);
    assert_eq!(status.deno.source, MediaToolSource::Managed);
    assert_eq!(status.ffmpeg.source, MediaToolSource::Managed);
    assert_eq!(status.ytdlp.version.as_deref(), Some("2026.11.30"));
    assert_eq!(status.deno.version.as_deref(), Some("2.9.9"));
    assert_eq!(status.ffmpeg.version.as_deref(), Some("7.1-lgpl-shared"));
    assert_eq!(status.ytdlp.up_to_date, Some(true));
    assert_eq!(status.deno.up_to_date, Some(true));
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
    assert_eq!(checked_status.deno.up_to_date, Some(true));
    assert_eq!(checked_status.ffmpeg.up_to_date, Some(true));
    assert_eq!(checked_status.ytdlp.latest_version.as_deref(), Some("2026.11.30"));
    assert_eq!(checked_status.deno.latest_version.as_deref(), Some("2.9.9"));

    // Verify `--js-runtimes deno:<managed_path>` is emitted for yt-dlp
    let js_arg = detect_ytdlp_js_runtime_arg_for(None, Some(&managed_dir))
        .expect("deno js runtime arg must be present");
    assert_eq!(
        js_arg,
        format!("deno:{}", managed_deno_path(&managed_dir).display())
    );

    // Verify `system.ping` surfaces `deno_available` & `deno_version`
    let ping = dispatch_rpc(&engine, "system.ping", json!({}), Instant::now(), &shutdown)
        .await
        .expect("system.ping");
    assert_eq!(ping["ffmpeg_available"], json!(true));
    assert_eq!(ping["ytdlp_available"], json!(true));
    assert_eq!(ping["ytdlp_version"], json!("2026.11.30"));
    assert_eq!(ping["deno_available"], json!(true));
    assert_eq!(ping["deno_version"], json!("2.9.9"));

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
        vec![MediaToolKind::Ytdlp, MediaToolKind::Deno, MediaToolKind::Ffmpeg]
    );

    // Verify resolution priority: `custom` beats `managed` beats `path`
    let _ = dispatch_rpc(
        &engine,
        "settings.update",
        json!({
            "ytdlp_path": bins.custom_ytdlp_path.to_string_lossy(),
            "deno_path": bins.custom_deno_path.to_string_lossy(),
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
    assert_eq!(custom_status.deno.source, MediaToolSource::Custom);
    assert_eq!(custom_status.deno.version.as_deref(), Some("9.9.9"));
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
        resolve_deno_binary_in(
            Some(bins.custom_deno_path.to_str().expect("utf8")),
            Some(&managed_dir)
        ),
        Some((bins.custom_deno_path.clone(), MediaToolSource::Custom))
    );
    assert_eq!(
        resolve_deno_binary_in(None, Some(&managed_dir)),
        Some((managed_deno_path(&managed_dir), MediaToolSource::Managed))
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
async fn zip_slip_archives_are_rejected_for_deno_and_ffmpeg() {
    let bins = mock_tool_binaries();

    let evil_deno_zip = build_zip_bytes(&[
        ("../../evil_deno.exe", b"PWNED"),
        (if cfg!(windows) { "deno.exe" } else { "deno" }, &bins.deno_bytes),
    ]);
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

    let deno_sha = sha256_hex(&evil_deno_zip);
    let ffmpeg_sha = sha256_hex(&evil_ffmpeg_zip);

    let mut routes = HashMap::new();
    routes.insert(
        "/denoland/deno/releases/latest".to_string(),
        MockRoute::Redirect("/denoland/deno/releases/tag/v2.9.9".to_string()),
    );
    routes.insert(
        "/denoland/deno/releases/download/v2.9.9/deno-x86_64-pc-windows-msvc.zip.sha256sum"
            .to_string(),
        MockRoute::Bytes {
            body: format!(
                "Algorithm : SHA256\nHash : {deno_sha}\nPath : deno-x86_64-pc-windows-msvc.zip\n"
            )
            .into_bytes(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    routes.insert(
        "/denoland/deno/releases/download/v2.9.9/deno-x86_64-pc-windows-msvc.zip".to_string(),
        MockRoute::Bytes {
            body: evil_deno_zip,
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    routes.insert(
        "/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/checksums.sha256".to_string(),
        MockRoute::Bytes {
            body: format!("{ffmpeg_sha}  ffmpeg-master-latest-win64-lgpl-shared.zip\n").into_bytes(),
            chunk_delay_ms: 0,
            chunk_size: 4096,
        },
    );
    routes.insert(
        "/FFmpeg-Builds/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-lgpl-shared.zip".to_string(),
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

    let deno_err = dispatch_rpc(
        &engine,
        "tools.install",
        json!({ "tools": ["deno"] }),
        Instant::now(),
        &shutdown,
    )
    .await
    .expect_err("Zip-Slip in deno archive must be rejected");
    assert!(
        deno_err.message.to_ascii_lowercase().contains("zip-slip"),
        "expected Zip-Slip error, got: {}",
        deno_err.message
    );
    assert!(!managed_deno_path(&managed_dir).exists());
    assert!(!tmp.path().join("evil_deno.exe").exists());
    assert!(!has_staging_dirs(&managed_dir));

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
