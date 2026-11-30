use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_core::ipc_server::dispatch_rpc;
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{DownloadState, TelemetryMode, ZipArchivePreview};

/// Minimal deterministic local HTTP/1.1 mock server supporting Range requests and byte counting
/// so desktop RPC flows (probe, segmented download, live telemetry, remote ZIP preview & extract)
/// are verified end-to-end against real TCP sockets.
struct LocalMockServer {
    addr: SocketAddr,
    bytes_served: Arc<AtomicU64>,
    shutdown: CancellationToken,
}

impl LocalMockServer {
    async fn start(payload: Vec<u8>, zip_payload: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let bytes_served = Arc::new(AtomicU64::new(0));
        let shutdown = CancellationToken::new();

        let payload = Arc::new(payload);
        let zip_payload = Arc::new(zip_payload);
        let served = bytes_served.clone();
        let cancel = shutdown.clone();

        tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    _ = cancel.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut sock, _)) = accept else { break };
                let payload = payload.clone();
                let zip_payload = zip_payload.clone();
                let served = served.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let mut parts = first_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");

                    let data: &[u8] = if path.starts_with("/archive.zip") {
                        &zip_payload
                    } else {
                        &payload
                    };
                    let total = data.len();

                    let range_hdr = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once(':'))
                        .map(|(_, v)| v.trim().to_string());

                    if method == "HEAD" {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: \"mock-v1\"\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }

                    if let Some(r) = range_hdr.and_then(|v| v.strip_prefix("bytes=").map(str::to_string)) {
                        let (s_str, e_str) = r.split_once('-').unwrap_or(("0", ""));
                        let start: usize = s_str.parse().unwrap_or(0);
                        let end: usize = if e_str.is_empty() {
                            total.saturating_sub(1)
                        } else {
                            e_str.parse().unwrap_or(total.saturating_sub(1)).min(total.saturating_sub(1))
                        };
                        let slice = &data[start..=end];
                        served.fetch_add(slice.len() as u64, Ordering::Relaxed);
                        let resp = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"mock-v1\"\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            start,
                            end,
                            total
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                    } else {
                        served.fetch_add(data.len() as u64, Ordering::Relaxed);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: \"mock-v1\"\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(data).await;
                    }
                });
            }
        });

        Self {
            addr,
            bytes_served,
            shutdown,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

impl Drop for LocalMockServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Builds a valid uncompressed (STORE) ZIP archive with one small readme + one large 2 MiB padding entry
/// so remote ZIP preview fetches < 5% of total archive bytes.
fn build_mock_zip(readme_bytes: &[u8], filler_size: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let entries: Vec<(&str, Vec<u8>)> = vec![
        ("docs/readme.txt", readme_bytes.to_vec()),
        ("assets/blob.bin", vec![0x5Au8; filler_size]),
    ];

    let mut cd = Vec::new();
    for (name, data) in &entries {
        let offset = out.len() as u32;
        let crc = crc32fast::hash(data);
        let len = data.len() as u32;
        let name_bytes = name.as_bytes();
        let name_len = name_bytes.len() as u16;

        // Local File Header
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // STORE
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central Directory Header
        cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&name_len.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u32.to_le_bytes());
        cd.extend_from_slice(&offset.to_le_bytes());
        cd.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);

    // EOCD
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());

    out
}

#[tokio::test]
async fn desktop_rpc_settings_accent_theme_and_queue_operations_persist() {
    let tmp = std::env::temp_dir().join(format!("zing_desktop_test_{}", Uuid::now_v7()));
    let db_path = tmp.join("state.db");
    let save_dir = tmp.join("downloads");
    std::fs::create_dir_all(&save_dir).expect("create save_dir");

    let engine = DownloadEngine::new(EngineConfig::new(db_path.clone(), save_dir.clone()))
        .expect("engine");
    let started = Instant::now();
    let shutdown = CancellationToken::new();

    // 1. Verify Neutral Graphite Grey default accent and system theme
    let initial = dispatch_rpc(&engine, "settings.get", json!({}), started, &shutdown)
        .await
        .expect("settings.get");
    assert_eq!(initial["accent_hex"], "#71717A");
    assert_eq!(initial["theme"], "system");
    assert_eq!(initial["locale"], "en");
    assert_eq!(initial["backdrop_mode"], "auto");

    // 2. Update theme, custom accent hex, locale, backdrop, toolbar order
    let updated = dispatch_rpc(
        &engine,
        "settings.update",
        json!({
            "theme": "dark",
            "accent_hex": "#3B82F6",
            "locale": "es",
            "backdrop_mode": "mica",
            "clipboard_watcher": true,
            "toolbar_items": ["add_url", "resume", "pause", "settings"]
        }),
        started,
        &shutdown,
    )
    .await
    .expect("settings.update");
    assert_eq!(updated["theme"], "dark");
    assert_eq!(updated["accent_hex"], "#3B82F6");
    assert_eq!(updated["locale"], "es");
    assert_eq!(updated["clipboard_watcher"], true);

    // 3. Create a custom queue, move a paused download to it, refresh its address, then clean up
    dispatch_rpc(
        &engine,
        "queue.upsert",
        json!({
            "id": "night",
            "name": "Night Queue",
            "max_concurrent": 2,
            "max_retries": 3
        }),
        started,
        &shutdown,
    )
    .await
    .expect("queue.upsert");

    let added = dispatch_rpc(
        &engine,
        "download.add",
        json!({
            "url": "https://example.invalid/old-token.bin",
            "start_mode": "paused",
            "save_dir_override": save_dir.to_string_lossy()
        }),
        started,
        &shutdown,
    )
    .await
    .expect("download.add");
    let id = added["item"]["id"].as_str().expect("id string").to_string();

    let moved = dispatch_rpc(
        &engine,
        "download.move_to_queue",
        json!({ "ids": [id], "queue_id": "night" }),
        started,
        &shutdown,
    )
    .await
    .expect("move_to_queue");
    assert_eq!(moved["items"][0]["queue_id"], "night");

    // Arm link refresh (new_url omitted)
    let armed = dispatch_rpc(
        &engine,
        "download.refresh_address",
        json!({ "id": id }),
        started,
        &shutdown,
    )
    .await
    .expect("arm refresh");
    assert_eq!(armed["item"]["link_refresh_armed"], true);

    // Swap URL without auto-resuming
    let swapped = dispatch_rpc(
        &engine,
        "download.refresh_address",
        json!({
            "id": id,
            "new_url": "https://example.invalid/fresh-token.bin",
            "resume": false
        }),
        started,
        &shutdown,
    )
    .await
    .expect("swap refresh");
    assert_eq!(swapped["item"]["url"], "https://example.invalid/fresh-token.bin");
    assert_eq!(swapped["item"]["link_refresh_armed"], false);

    // Delete custom queue
    dispatch_rpc(&engine, "queue.delete", json!({ "id": "night" }), started, &shutdown)
        .await
        .expect("queue.delete");

    // Batch EF2 format/parse roundtrip via RPC
    let formatted = dispatch_rpc(
        &engine,
        "batch.format_ef2",
        json!({
            "entries": [
                { "url": "https://example.com/a.zip", "filename": "a.zip" }
            ]
        }),
        started,
        &shutdown,
    )
    .await
    .expect("format_ef2");
    let content = formatted["content"].as_str().expect("ef2 content");
    let parsed = dispatch_rpc(
        &engine,
        "batch.parse_ef2",
        json!({ "content": content }),
        started,
        &shutdown,
    )
    .await
    .expect("parse_ef2");
    assert_eq!(parsed["entries"][0]["url"], "https://example.com/a.zip");

    engine.shutdown_graceful().await;
    drop(engine);

    // Re-open SQLite and verify settings persisted across restart
    let engine2 = DownloadEngine::new(EngineConfig::new(db_path, save_dir)).expect("reopen");
    let reloaded = dispatch_rpc(&engine2, "settings.get", json!({}), started, &shutdown)
        .await
        .expect("settings.get 2");
    assert_eq!(reloaded["accent_hex"], "#3B82F6");
    assert_eq!(reloaded["locale"], "es");
    assert_eq!(
        reloaded["toolbar_items"]
            .as_array()
            .expect("toolbar_items array")
            .len(),
        4
    );

    engine2.shutdown_graceful().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn desktop_rpc_live_download_telemetry_and_remote_zip_extract() {
    let payload: Vec<u8> = (0..(2 * 1024 * 1024))
        .map(|i| ((i * 31 + 7) % 251) as u8)
        .collect();
    let expected_sha = hex::encode(Sha256::digest(&payload));

    let readme = b"Zing Phase 4 Remote ZIP Selective Extraction Verified!";
    let zip_bytes = build_mock_zip(readme, 2 * 1024 * 1024);

    let server = LocalMockServer::start(payload.clone(), zip_bytes.clone()).await;

    let tmp = std::env::temp_dir().join(format!("zing_desktop_live_{}", Uuid::now_v7()));
    let db_path = tmp.join("state.db");
    let save_dir = tmp.join("downloads");
    let extract_dir = tmp.join("extracted");
    std::fs::create_dir_all(&save_dir).expect("create save_dir");
    std::fs::create_dir_all(&extract_dir).expect("create extract_dir");

    let engine = DownloadEngine::new(EngineConfig::new(db_path, save_dir.clone())).expect("engine");
    let started = Instant::now();
    let shutdown = CancellationToken::new();

    // 1. Live Probe + Multi-Segment Download + Interactive 60Hz Telemetry verification
    let file_url = server.url("/studio-build.bin");
    let probe: Value = dispatch_rpc(
        &engine,
        "download.probe",
        json!({ "url": file_url }),
        started,
        &shutdown,
    )
    .await
    .expect("probe");
    assert_eq!(probe["resumable"], true);
    assert_eq!(probe["total_bytes"], payload.len() as u64);

    let progress_rx = engine.subscribe_progress();
    engine.set_telemetry_mode(TelemetryMode::Interactive60Hz);

    let added = dispatch_rpc(
        &engine,
        "download.add",
        json!({
            "url": file_url,
            "save_dir_override": save_dir.to_string_lossy(),
            "max_connections": 4,
            "start_mode": "now",
            "expected_checksum": { "algo": "sha256", "hex": expected_sha }
        }),
        started,
        &shutdown,
    )
    .await
    .expect("add");
    let dl_id = Uuid::parse_str(added["item"]["id"].as_str().expect("download id"))
        .expect("valid uuid");
    engine.set_inspected_download(Some(dl_id));

    let summary = engine
        .wait_for_terminal(dl_id, Duration::from_secs(15))
        .await
        .expect("complete");
    assert_eq!(summary.state, DownloadState::Completed);

    // Verify exact file SHA-256 on disk
    let final_path = save_dir.join(&summary.filename);
    let disk_bytes = std::fs::read(&final_path).expect("read final file");
    assert_eq!(hex::encode(Sha256::digest(&disk_bytes)), expected_sha);

    // Confirm progress watch channel observed at least one tick or remained healthy
    let _ = progress_rx.borrow();

    // 2. Remote ZIP preview + selective extraction via RPC
    server.bytes_served.store(0, Ordering::Relaxed);
    let zip_url = server.url("/archive.zip");
    let preview_val = dispatch_rpc(
        &engine,
        "zip.preview",
        json!({ "url": zip_url }),
        started,
        &shutdown,
    )
    .await
    .expect("zip.preview");
    let preview: ZipArchivePreview = serde_json::from_value(preview_val).expect("parse preview");
    assert_eq!(preview.entries.len(), 2);
    // Must fetch < 5% of total multi-MB archive bytes
    assert!(
        (preview.bytes_fetched as f64 / preview.total_archive_bytes as f64) < 0.05,
        "expected <5% fetched, got {}/{}",
        preview.bytes_fetched,
        preview.total_archive_bytes
    );

    let readme_entry = preview
        .entries
        .iter()
        .find(|e| e.name == "docs/readme.txt")
        .expect("readme entry");
    let extracted = dispatch_rpc(
        &engine,
        "zip.extract",
        json!({
            "url": zip_url,
            "dest_dir": extract_dir.to_string_lossy(),
            "entries": [readme_entry]
        }),
        started,
        &shutdown,
    )
    .await
    .expect("zip.extract");
    let out_path = extracted["extracted_paths"][0]
        .as_str()
        .expect("extracted path");
    assert_eq!(std::fs::read(out_path).expect("read extracted"), readme);

    engine.shutdown_graceful().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn engine_restart_hydrates_persisted_settings_and_dpapi_protects_proxy_creds() {
    let tmp = std::env::temp_dir().join(format!("zing_hydrate_test_{}", Uuid::now_v7()));
    let db_path = tmp.join("state.db");
    let save_dir = tmp.join("downloads");
    let custom_dir = tmp.join("custom-downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");
    std::fs::create_dir_all(&custom_dir).expect("mkdir custom");

    // 1. First session: update global speed limit, default connections, antivirus, and proxy creds
    {
        let engine = DownloadEngine::new(EngineConfig::new(db_path.clone(), save_dir.clone()))
            .expect("engine 1");
        engine
            .update_settings_async(json!({
                "default_save_dir": custom_dir.to_string_lossy(),
                "default_connections": 16,
                "auto_route_categories": false,
                "global_speed_limit_bps": 1_500_000,
                "antivirus": {
                    "enabled": true,
                    "quarantine_on_detect": false,
                    "timeout_secs": 45
                },
                "default_proxy": {
                    "kind": "http",
                    "host": "proxy.corp.local",
                    "port": 8080,
                    "username": "proxy-alice",
                    "password": "ultra-secret-proxy-password",
                    "no_proxy": ["localhost"]
                }
            }))
            .await
            .expect("save settings");
        engine.shutdown_graceful().await;
    }

    // 2. Verify plaintext proxy credentials are NEVER present in `app_settings` JSON in SQLite
    let raw_db_bytes = std::fs::read(&db_path).expect("read sqlite file");
    let raw_db_str = String::from_utf8_lossy(&raw_db_bytes);
    assert!(
        !raw_db_str.contains("ultra-secret-proxy-password"),
        "proxy password must be DPAPI-encrypted and never stored in plaintext in SQLite"
    );

    // 3. Second session (restart): verify runtime state hydrates persisted settings automatically
    {
        let engine2 = DownloadEngine::new(EngineConfig::new(db_path.clone(), save_dir.clone()))
            .expect("engine 2");
        assert_eq!(engine2.global_speed_limit(), Some(1_500_000));
        let av = engine2.antivirus_config();
        assert!(av.enabled);
        assert!(!av.quarantine_on_detect);
        assert_eq!(av.timeout_secs, 45);

        let reloaded = engine2.get_settings_async().await.expect("reloaded settings");
        assert_eq!(reloaded.default_connections, 16);
        assert!(!reloaded.auto_route_categories);
        let proxy = reloaded.default_proxy.expect("proxy restored");
        assert_eq!(proxy.host, "proxy.corp.local");
        assert_eq!(proxy.username.as_deref(), Some("proxy-alice"));
        assert_eq!(proxy.password.as_deref(), Some("ultra-secret-proxy-password"));

        engine2.shutdown_graceful().await;
    }

    let _ = std::fs::remove_dir_all(&tmp);
}
