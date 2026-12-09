use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_core::ipc_server::serve_named_pipe_for_test as serve_named_pipe;
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{ClientKind, DownloadState};
use zing_nmh::framing::{read_native_message, write_native_message};
use zing_nmh::relay::{RelayConfig, run_relay};

/// Deterministic local HTTP mock server simulating signed-token expiration:
/// - `/file.bin?token=expired` returns first chunk then switches to HTTP `403 Forbidden`
/// - `/file.bin?token=fresh` requires `Cookie: session=fresh_cookie` and serves full Range bytes
/// - `/file.bin?token=corrupt` serves mutated bytes to verify 64-byte canary rejection
struct TokenExpiryMockServer {
    addr: SocketAddr,
    expire_old_token: Arc<AtomicBool>,
    shutdown: CancellationToken,
}

impl TokenExpiryMockServer {
    async fn start(payload: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let expire_old_token = Arc::new(AtomicBool::new(false));
        let shutdown = CancellationToken::new();

        let payload = Arc::new(payload);
        let expired_flag = expire_old_token.clone();
        let cancel = shutdown.clone();

        tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    _ = cancel.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut sock, _)) = accept else { break };
                let payload = payload.clone();
                let expired_flag = expired_flag.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = sock.read(&mut buf).await else { return };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let path = parts.next().unwrap_or("/");

                    // Simulate expired signed link returning HTTP 403 Forbidden
                    if path.contains("token=expired") && expired_flag.load(Ordering::Relaxed) {
                        let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 13\r\nConnection: close\r\n\r\nToken Expired";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        return;
                    }

                    // Fresh signed link also validates browser-handed-off cookie
                    if path.contains("token=fresh") {
                        let has_cookie = req.lines().any(|l| {
                            l.to_ascii_lowercase().starts_with("cookie:")
                                && l.contains("session=fresh_cookie")
                        });
                        if !has_cookie {
                            let resp = "HTTP/1.1 401 Unauthorized\r\nContent-Length: 14\r\nConnection: close\r\n\r\nMissing Cookie";
                            let _ = sock.write_all(resp.as_bytes()).await;
                            return;
                        }
                    }

                    let corrupt = path.contains("token=corrupt");
                    let total = payload.len();

                    let range_hdr = req
                        .lines()
                        .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                        .and_then(|l| l.split_once(':'))
                        .map(|(_, v)| v.trim().to_string());

                    if method == "HEAD" {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: \"release-v5\"\r\nContent-Disposition: attachment; filename=\"release-v5.bin\"\r\nConnection: close\r\n\r\n"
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
                            e_str
                                .parse()
                                .unwrap_or(total.saturating_sub(1))
                                .min(total.saturating_sub(1))
                        };
                        let mut slice = payload[start..=end].to_vec();
                        if corrupt {
                            for b in &mut slice {
                                *b ^= 0xFF;
                            }
                        }

                        // For `token=expired`, serve first 128 KiB slowly then drop TCP and expire token
                        if path.contains("token=expired") && slice.len() > 64 * 1024 {
                            let resp = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"release-v5\"\r\nConnection: close\r\n\r\n",
                                slice.len(),
                                start,
                                end,
                                total
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let partial = slice.len().min(128 * 1024);
                            let _ = sock.write_all(&slice[..partial]).await;
                            let _ = sock.flush().await;
                            expired_flag.store(true, Ordering::Relaxed);
                            return;
                        }

                        let resp = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nETag: \"release-v5\"\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            start,
                            end,
                            total
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(&slice).await;
                    } else {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nAccept-Ranges: bytes\r\nETag: \"release-v5\"\r\nConnection: close\r\n\r\n"
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(&payload).await;
                    }
                });
            }
        });

        Self {
            addr,
            expire_old_token,
            shutdown,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }
}

impl Drop for TokenExpiryMockServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[cfg(windows)]
#[tokio::test]
async fn nmh_stdio_relay_end_to_end_expired_403_refresh_and_canary_guard() {
    let payload: Vec<u8> = (0..(1024 * 1024))
        .map(|i| ((i * 29 + 13) % 251) as u8)
        .collect();
    let expected_sha = hex::encode(Sha256::digest(&payload));

    let server = TokenExpiryMockServer::start(payload.clone()).await;

    let tmp = std::env::temp_dir().join(format!("zing_nmh_e2e_{}", Uuid::now_v7()));
    let db_path = tmp.join("state.db");
    let save_dir = tmp.join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let mut cfg = EngineConfig::new(db_path, save_dir.clone());
    cfg.default_connections = 1;
    cfg.max_retries = 1;
    cfg.retry_base_delay_ms = 20;
    let engine = Arc::new(DownloadEngine::new(cfg).expect("engine"));

    let pipe_name = format!(r"\\.\pipe\zing-nmh-test-{}", Uuid::now_v7());
    let shutdown = CancellationToken::new();

    let pipe_engine = engine.clone();
    let pipe_shutdown = shutdown.clone();
    let pipe_name_srv = pipe_name.clone();
    let pipe_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(pipe_name_srv, pipe_engine, pipe_shutdown).await;
    });

    // Give pipe server a moment to bind
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Wire in-memory browser stdio duplex streams to `zing-nmh::relay::run_relay`
    let (mut browser_to_nmh, nmh_stdin) = tokio::io::duplex(64 * 1024);
    let (nmh_stdout, mut nmh_to_browser) = tokio::io::duplex(64 * 1024);

    let relay_cfg = RelayConfig {
        pipe_name: pipe_name.clone(),
        desktop_exe_path: None,
        cold_start_timeout: Duration::from_secs(1),
        default_client: ClientKind::NmhChrome,
        trust_same_process_for_test: true,
    };
    let relay_handle = tokio::spawn(async move {
        run_relay(nmh_stdin, nmh_stdout, relay_cfg)
            .await
            .expect("relay clean exit");
    });

    // Helper: send Native Messaging request frame and read matched response frame
    async fn nmh_call(
        tx: &mut tokio::io::DuplexStream,
        rx: &mut tokio::io::DuplexStream,
        id: &str,
        method: &str,
        params: serde_json::Value,
    ) -> serde_json::Value {
        write_native_message(
            tx,
            &json!({
                "v": 1,
                "kind": "req",
                "id": id,
                "client": "nmh_chrome",
                "method": method,
                "params": params,
            }),
        )
        .await
        .expect("write native req");
        read_native_message(rx)
            .await
            .expect("read native res")
            .expect("response frame")
    }

    // 1. Handshake & status check over Native Messaging stdio
    let ping = nmh_call(&mut browser_to_nmh, &mut nmh_to_browser, "r1", "system.ping", json!({})).await;
    assert_eq!(ping["ok"], true);
    assert_eq!(ping["id"], "r1");

    let status = nmh_call(&mut browser_to_nmh, &mut nmh_to_browser, "r2", "ext.get_status", json!({})).await;
    assert_eq!(status["ok"], true);
    assert_eq!(status["result"]["accent_hex"], "#71717A");

    // 2. Browser intercepts initial download -> partial bytes written -> token expires -> HTTP 403 Error
    let expired_url = server.url("/file.bin?token=expired");
    let intercepted = nmh_call(
        &mut browser_to_nmh,
        &mut nmh_to_browser,
        "r3",
        "ext.intercept_download",
        json!({
            "url": expired_url,
            "tab_url": "https://downloads.example.test/releases/v5",
            "suggested_filename": "release-v5.bin",
            "user_agent": "ZingTestBrowser/1.0",
            "cookies": []
        }),
    )
    .await;
    assert_eq!(intercepted["ok"], true);
    assert_eq!(intercepted["result"]["action"], "take_over");
    let dl_id = Uuid::parse_str(
        intercepted["result"]["download_id"]
            .as_str()
            .expect("download_id"),
    )
    .expect("uuid");

    // Wait for download to hit Error (HTTP 403 after partial transfer)
    let errored = engine
        .wait_for_terminal(dl_id, Duration::from_secs(10))
        .await
        .expect("terminal error");
    assert_eq!(errored.state, DownloadState::Error);
    assert!(
        errored.downloaded_bytes >= 64 * 1024,
        "expected partial bytes saved before 403, got {}",
        errored.downloaded_bytes
    );
    assert_eq!(
        errored.source_page_url.as_deref(),
        Some("https://downloads.example.test/releases/v5")
    );
    assert!(server.expire_old_token.load(Ordering::Relaxed));

    // 3. Arm "Refresh Download Address" (desktop UI action) & verify extension sees active watcher
    let armed = engine.arm_link_refresh_async(dl_id).await.expect("arm link refresh");
    assert_eq!(armed.download_id, dl_id);

    let watchers = nmh_call(
        &mut browser_to_nmh,
        &mut nmh_to_browser,
        "r5",
        "ext.get_refresh_watchers",
        json!({}),
    )
    .await;
    assert_eq!(watchers["result"]["watchers"].as_array().expect("arr").len(), 1);
    assert_eq!(
        watchers["result"]["watchers"][0]["download_id"],
        dl_id.to_string()
    );

    // 4. Security check: a corrupted replacement URL MUST fail the 64-byte canary check!
    let corrupt_url = server.url("/file.bin?token=corrupt");
    let corrupt_res = nmh_call(
        &mut browser_to_nmh,
        &mut nmh_to_browser,
        "r6",
        "ext.intercept_download",
        json!({
            "url": corrupt_url,
            "tab_url": "https://downloads.example.test/releases/v5",
            "suggested_filename": "release-v5.bin"
        }),
    )
    .await;
    assert_eq!(corrupt_res["ok"], false);
    assert_eq!(corrupt_res["error"]["code"], "CHECKSUM_MISMATCH");

    // 5. Legitimate refreshed URL + fresh browser cookie -> canary passes -> matched_refresh -> seamless resume!
    let fresh_url = server.url("/file.bin?token=fresh");
    let refreshed = nmh_call(
        &mut browser_to_nmh,
        &mut nmh_to_browser,
        "r7",
        "ext.intercept_download",
        json!({
            "url": fresh_url,
            "tab_url": "https://downloads.example.test/releases/v5",
            "suggested_filename": "release-v5.bin",
            "cookies": [
                {
                    "name": "session",
                    "value": "fresh_cookie",
                    "domain": "127.0.0.1",
                    "path": "/",
                    "secure": false,
                    "http_only": true
                }
            ]
        }),
    )
    .await;
    assert_eq!(refreshed["ok"], true, "refresh failed: {refreshed:?}");
    assert_eq!(refreshed["result"]["action"], "matched_refresh");
    assert_eq!(refreshed["result"]["download_id"], dl_id.to_string());

    // Wait for resumed download to complete and verify exact SHA-256!
    let done = engine
        .wait_for_terminal(dl_id, Duration::from_secs(10))
        .await
        .expect("complete after refresh");
    assert_eq!(done.state, DownloadState::Completed);

    let final_path = save_dir.join(&done.filename);
    let final_bytes = std::fs::read(&final_path).expect("read final file");
    assert_eq!(final_bytes.len(), payload.len());
    assert_eq!(hex::encode(Sha256::digest(&final_bytes)), expected_sha);

    // Cleanly close stdio EOF -> relay exits cleanly
    drop(browser_to_nmh);
    relay_handle.await.expect("relay join");
    shutdown.cancel();
    pipe_handle.await.expect("pipe join");
    engine.shutdown_graceful().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[cfg(windows)]
#[tokio::test]
async fn p0_1_nmh_and_pipe_enforce_allowlists_and_redact_proxy_passwords() {
    use zing_core::ipc_server::dispatch_rpc;
    use zing_ipc::PipeClient;

    let tmp = std::env::temp_dir().join(format!("zing_p0_1_ipc_{}", Uuid::now_v7()));
    let db_path = tmp.join("state.db");
    let save_dir = tmp.join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let engine = Arc::new(
        DownloadEngine::new(EngineConfig::new(db_path, save_dir.clone())).expect("engine"),
    );

    // 1. In-process `dispatch_rpc`: configure a proxy with a secret password and verify
    //    `settings.get` NEVER exposes plaintext password, exposes `has_password: true`,
    //    and round-tripping `settings.update` with redacted `password: null` preserves the secret.
    let started_at = std::time::Instant::now();
    let shutdown = CancellationToken::new();

    let updated = dispatch_rpc(
        &engine,
        "settings.update",
        json!({
            "default_proxy": {
                "kind": "http",
                "host": "proxy.example.test",
                "port": 8080,
                "username": "alice",
                "password": "super-secret-proxy-password",
                "no_proxy": []
            }
        }),
        started_at,
        &shutdown,
    )
    .await
    .expect("in-process settings.update");
    assert!(updated["default_proxy"]["password"].is_null());
    assert_eq!(updated["default_proxy"]["has_password"], true);

    let fetched = dispatch_rpc(&engine, "settings.get", json!({}), started_at, &shutdown)
        .await
        .expect("in-process settings.get");
    assert!(fetched["default_proxy"]["password"].is_null());
    assert_eq!(fetched["default_proxy"]["has_password"], true);

    // Round-trip redacted settings (like SettingsModal Save) -> stored secret must remain intact
    let _ = dispatch_rpc(
        &engine,
        "settings.update",
        json!({ "default_proxy": fetched["default_proxy"] }),
        started_at,
        &shutdown,
    )
    .await
    .expect("round-trip redacted proxy");
    let internal = engine.get_settings_async().await.expect("internal settings");
    assert_eq!(
        internal
            .default_proxy
            .as_ref()
            .and_then(|p| p.password.as_deref()),
        Some("super-secret-proxy-password")
    );

    // Explicit clear via `has_password: false` must remove stored password
    let cleared = dispatch_rpc(
        &engine,
        "settings.update",
        json!({
            "default_proxy": {
                "kind": "http",
                "host": "proxy.example.test",
                "port": 8080,
                "username": "alice",
                "password": null,
                "has_password": false,
                "no_proxy": []
            }
        }),
        started_at,
        &shutdown,
    )
    .await
    .expect("explicit clear proxy password");
    assert_eq!(cleared["default_proxy"]["has_password"], false);
    let internal_after = engine.get_settings_async().await.expect("internal settings");
    assert_eq!(
        internal_after
            .default_proxy
            .as_ref()
            .and_then(|p| p.password.as_deref()),
        None
    );

    // 2. Start external Named Pipe + NMH relay
    let pipe_name = format!(r"\\.\pipe\zing-p0-1-test-{}", Uuid::now_v7());
    let pipe_engine = engine.clone();
    let pipe_shutdown = shutdown.clone();
    let pipe_name_srv = pipe_name.clone();
    let pipe_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(pipe_name_srv, pipe_engine, pipe_shutdown).await;
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let (mut browser_to_nmh, nmh_stdin) = tokio::io::duplex(64 * 1024);
    let (nmh_stdout, mut nmh_to_browser) = tokio::io::duplex(64 * 1024);
    let relay_cfg = RelayConfig {
        pipe_name: pipe_name.clone(),
        desktop_exe_path: None,
        cold_start_timeout: Duration::from_secs(1),
        default_client: ClientKind::NmhChrome,
        trust_same_process_for_test: true,
    };
    let relay_handle = tokio::spawn(async move {
        run_relay(nmh_stdin, nmh_stdout, relay_cfg)
            .await
            .expect("relay clean exit");
    });

    async fn nmh_raw(
        tx: &mut tokio::io::DuplexStream,
        rx: &mut tokio::io::DuplexStream,
        msg: serde_json::Value,
    ) -> serde_json::Value {
        write_native_message(tx, &msg).await.expect("write");
        read_native_message(rx)
            .await
            .expect("read")
            .expect("some")
    }

    // 3. Privileged RPCs must be rejected by NMH even when spoofing `client: "ui_main"`
    for blocked in [
        "settings.get",
        "settings.update",
        "zip.extract",
        "queue.upsert",
        "grabber.run",
        "system.shutdown",
        "download.arm_link_refresh",
    ] {
        let res = nmh_raw(
            &mut browser_to_nmh,
            &mut nmh_to_browser,
            json!({
                "v": 1,
                "kind": "req",
                "id": format!("blk-{blocked}"),
                "client": "ui_main",
                "method": blocked,
                "params": {}
            }),
        )
        .await;
        assert_eq!(res["ok"], false, "NMH must block {blocked}: {res:?}");
    }

    // 4. NMH `download.add` must reject `save_dir_override` and `conflict_policy: "overwrite"`
    let res_dir = nmh_raw(
        &mut browser_to_nmh,
        &mut nmh_to_browser,
        json!({
            "v": 1,
            "kind": "req",
            "id": "blk-savedir",
            "client": "ui_main",
            "method": "download.add",
            "params": {
                "url": "https://example.test/a.bin",
                "save_dir_override": save_dir.to_string_lossy(),
                "start_mode": "paused"
            }
        }),
    )
    .await;
    assert_eq!(res_dir["ok"], false, "NMH must reject save_dir_override: {res_dir:?}");

    let res_ow = nmh_raw(
        &mut browser_to_nmh,
        &mut nmh_to_browser,
        json!({
            "v": 1,
            "kind": "req",
            "id": "blk-overwrite",
            "client": "nmh_chrome",
            "method": "download.add",
            "params": {
                "url": "https://example.test/a.bin",
                "conflict_policy": "overwrite",
                "start_mode": "paused"
            }
        }),
    )
    .await;
    assert_eq!(res_ow["ok"], false, "NMH must reject overwrite: {res_ow:?}");

    // 5. Direct Named Pipe client (even spoofing `ClientKind::UiMain`) must ALSO be blocked
    //    from privileged UI-only methods & `overwrite`, while legitimate CLI methods succeed.
    let pipe_client = PipeClient::new_for_test(pipe_name);
    for blocked in ["settings.get", "settings.update", "zip.extract", "queue.upsert", "grabber.run"] {
        let err = pipe_client
            .call(ClientKind::UiMain, blocked, json!({}))
            .await
            .expect_err(&format!("Named Pipe must block {blocked}"));
        assert!(
            err.to_string().contains("not permitted"),
            "unexpected error for {blocked}: {err}"
        );
    }

    let ow_err = pipe_client
        .call(
            ClientKind::Cli,
            "download.add",
            json!({
                "url": "https://example.test/b.bin",
                "conflict_policy": "overwrite",
                "start_mode": "paused"
            }),
        )
        .await
        .expect_err("Named Pipe CLI must block overwrite");
    assert!(ow_err.to_string().contains("overwrite"));

    let ping_ok = pipe_client
        .call(ClientKind::Cli, "system.ping", json!({}))
        .await
        .expect("CLI system.ping must succeed");
    assert!(ping_ok.get("version").is_some());

    drop(browser_to_nmh);
    relay_handle.await.expect("relay join");
    shutdown.cancel();
    pipe_handle.await.expect("pipe join");
    engine.shutdown_graceful().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[cfg(windows)]
#[tokio::test]
async fn nmh_relays_incognito_torrent_prompt_and_respects_method_allowlist() {
    let tmp = std::env::temp_dir().join(format!("zing_nmh_tor_{}", Uuid::now_v7()));
    let db_path = tmp.join("state.db");
    let save_dir = tmp.join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let engine = Arc::new(DownloadEngine::new(EngineConfig::new(db_path.clone(), save_dir)).expect("engine"));
    let mut events = engine.subscribe_events();

    let pipe_name = format!(r"\\.\pipe\zing-nmh-tor-{}", Uuid::now_v7());
    let shutdown = CancellationToken::new();
    let pipe_engine = engine.clone();
    let pipe_shutdown = shutdown.clone();
    let pipe_name_srv = pipe_name.clone();
    let pipe_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(pipe_name_srv, pipe_engine, pipe_shutdown).await;
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let (mut browser_to_nmh, nmh_stdin) = tokio::io::duplex(64 * 1024);
    let (nmh_stdout, mut nmh_to_browser) = tokio::io::duplex(64 * 1024);
    let relay_cfg = RelayConfig {
        pipe_name,
        desktop_exe_path: None,
        cold_start_timeout: Duration::from_secs(1),
        default_client: ClientKind::NmhFirefox,
        trust_same_process_for_test: true,
    };
    let relay_handle = tokio::spawn(async move {
        run_relay(nmh_stdin, nmh_stdout, relay_cfg)
            .await
            .expect("relay clean exit");
    });

    // 1. Relay Incognito magnet prompt over stdio -> Named Pipe -> DownloadEngine
    let magnet = "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01&dn=PrivateArchive";
    write_native_message(
        &mut browser_to_nmh,
        &json!({
            "v": 1,
            "kind": "req",
            "id": "tor-1",
            "client": "nmh_firefox",
            "method": "ext.intercept_download",
            "params": {
                "url": magnet,
                "tab_url": "https://mirror.example.org/",
                "ephemeral_session": true,
                "ui_behavior": "prompt_dialog"
            }
        }),
    )
    .await
    .expect("write native magnet prompt");

    let res = read_native_message(&mut nmh_to_browser)
        .await
        .expect("read native res")
        .expect("some frame");
    assert_eq!(res["ok"], true, "NMH must relay magnet ext.intercept_download: {res:?}");
    assert_eq!(res["result"]["action"], "take_over");
    assert_eq!(res["result"]["reason"], "torrent_prompt");

    let mut saw_ephemeral_prompt = false;
    for _ in 0..6 {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(250), events.recv()).await
        else {
            break;
        };
        if let zing_ipc::ServerEvent::TorrentPromptRequested {
            input,
            source,
            ephemeral_session,
        } = ev
        {
            assert_eq!(input, magnet);
            assert_eq!(source, "extension");
            assert!(ephemeral_session);
            saw_ephemeral_prompt = true;
            break;
        }
    }
    assert!(saw_ephemeral_prompt, "expected ephemeral TorrentPromptRequested");

    // 2. Browser NMH cannot call CLI/UI torrent RPCs or system.open_torrent_inputs
    for blocked in ["torrent.preview", "torrent.start_seeding", "system.open_torrent_inputs"] {
        write_native_message(
            &mut browser_to_nmh,
            &json!({
                "v": 1,
                "kind": "req",
                "id": format!("blk-{blocked}"),
                "client": "cli",
                "method": blocked,
                "params": {}
            }),
        )
        .await
        .expect("write blocked msg");
        let blk_res = read_native_message(&mut nmh_to_browser)
            .await
            .expect("read blocked res")
            .expect("some");
        assert_eq!(blk_res["ok"], false, "NMH must reject {blocked}");
    }

    drop(browser_to_nmh);
    relay_handle.await.expect("relay join");
    shutdown.cancel();
    pipe_handle.await.expect("pipe join");
    engine.shutdown_graceful().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn p1_3_nmh_70_idle_clients_and_relay_envelope_validation() {
    use tokio::net::windows::named_pipe::ClientOptions;

    let tmp = std::env::temp_dir().join(format!("zing_nmh_p13_{}", Uuid::now_v7()));
    let db_path = tmp.join("state.db");
    let save_dir = tmp.join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let engine = Arc::new(
        DownloadEngine::new(EngineConfig::new(db_path, save_dir)).expect("engine"),
    );
    let pipe_name = format!(r"\\.\pipe\zing-nmh-p13-{}", Uuid::now_v7());
    let shutdown = CancellationToken::new();

    let pipe_srv = pipe_name.clone();
    let engine_srv = engine.clone();
    let shutdown_srv = shutdown.clone();
    let pipe_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(pipe_srv, engine_srv, shutdown_srv).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut idle_conns = Vec::with_capacity(70);
    for _ in 0..70 {
        let c = loop {
            match ClientOptions::new().open(&pipe_name) {
                Ok(c) => break c,
                Err(_) => tokio::time::sleep(Duration::from_millis(2)).await,
            }
        };
        idle_conns.push(c);
    }

    let (nmh_rx, mut browser_to_nmh) = tokio::io::duplex(64 * 1024);
    let (mut nmh_to_browser, nmh_tx) = tokio::io::duplex(64 * 1024);
    let cfg = RelayConfig {
        pipe_name: pipe_name.clone(),
        desktop_exe_path: None,
        cold_start_timeout: Duration::from_secs(2),
        default_client: ClientKind::NmhChrome,
        trust_same_process_for_test: true,
    };
    let relay_handle = tokio::spawn(async move {
        let _ = run_relay(nmh_rx, nmh_tx, cfg).await;
    });

    // Reject bad protocol version `v: 99` and unexpected `kind: "res"`.
    for bad_msg in [
        json!({ "v": 99, "kind": "req", "id": "bad-v", "method": "system.ping", "params": {} }),
        json!({ "v": 1, "kind": "res", "id": "bad-kind", "method": "system.ping", "params": {} }),
    ] {
        write_native_message(&mut browser_to_nmh, &bad_msg).await.unwrap();
        let res = read_native_message(&mut nmh_to_browser).await.unwrap().unwrap();
        assert_eq!(res["ok"], false, "must reject invalid envelope: {res:?}");
        assert_eq!(res["error"]["code"], "INVALID_PARAMS");
    }

    // Valid NMH fast-lane status check succeeds promptly even with 70 idle pipe connections.
    write_native_message(
        &mut browser_to_nmh,
        &json!({ "v": 1, "kind": "req", "id": "ok-status", "method": "ext.get_status", "params": {} }),
    )
    .await
    .unwrap();
    let status_res = tokio::time::timeout(
        Duration::from_secs(2),
        read_native_message(&mut nmh_to_browser),
    )
    .await
    .expect("ext.get_status must not stall under 70 idle clients")
    .unwrap()
    .unwrap();
    assert_eq!(status_res["ok"], true);
    assert_eq!(status_res["result"]["connected"], true);

    drop(idle_conns);
    drop(browser_to_nmh);
    relay_handle.await.expect("relay join");
    shutdown.cancel();
    pipe_handle.await.expect("pipe join");
    engine.shutdown_graceful().await;
    let _ = std::fs::remove_dir_all(&tmp);
}
