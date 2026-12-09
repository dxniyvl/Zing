use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_cli::args::parse_cli_args;
use zing_cli::{CliOutcome, execute_cli_for_test as execute_cli};
use zing_core::ipc_server::serve_named_pipe_for_test as serve_named_pipe;
use zing_core::storage::file::compute_sha256_file;
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::DownloadState;

async fn start_simple_http_server(payload: Vec<u8>) -> (String, tokio::sync::oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let payload = Arc::new(payload);
    let (tx, mut rx) = tokio::sync::oneshot::channel();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break; };
                    let payload = payload.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        loop {
                            let mut req = String::new();
                            if reader.read_line(&mut req).await.unwrap_or(0) == 0 {
                                break;
                            }
                            let method = req.split_whitespace().next().unwrap_or("GET");
                            let mut range = None;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("range")
                                {
                                    range = Some(v.trim().to_string());
                                }
                            }
                            let total = payload.len();
                            if let Some(raw) = range
                                && let Some(spec) = raw.strip_prefix("bytes=")
                                && let Some((s, e)) = spec.split_once('-')
                                && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
                            {
                                let end = end.min(total - 1);
                                let slice = &payload[start..=end];
                                let hdr = format!(
                                    "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{total}\r\n\r\n",
                                    slice.len()
                                );
                                if w.write_all(hdr.as_bytes()).await.is_err() { break; }
                                if method != "HEAD" && w.write_all(slice).await.is_err() { break; }
                            } else {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {total}\r\n\r\n"
                                );
                                if w.write_all(hdr.as_bytes()).await.is_err() { break; }
                                if method != "HEAD" && w.write_all(&payload).await.is_err() { break; }
                            }
                        }
                    });
                }
            }
        }
    });

    (format!("http://{addr}/release.bin"), tx)
}

#[tokio::test]
async fn cli_forwards_idm_flags_over_named_pipe_to_running_daemon() {
    let payload: Vec<u8> = (0..1_200_000u32).map(|i| (i.wrapping_mul(31) & 0xFF) as u8).collect();
    let expected_hash = {
        let mut h = Sha256::new();
        h.update(&payload);
        hex::encode(h.finalize())
    };
    let (url, _srv_stop) = start_simple_http_server(payload).await;

    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("daemon.db");
    let save_dir = tmp.path().join("out");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let pipe_name = format!(r"\\.\pipe\zing-cli-test-{}", Uuid::now_v7());
    let engine = Arc::new(
        DownloadEngine::new(EngineConfig::new(db_path, save_dir.clone())).expect("engine"),
    );
    let shutdown = CancellationToken::new();

    let srv_pipe = pipe_name.clone();
    let srv_engine = engine.clone();
    let srv_shutdown = shutdown.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(srv_pipe, srv_engine, srv_shutdown).await;
    });

    // Give pipe listener a brief moment to bind
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Invoke CLI using classic IDM flags + modern options pointing at the running daemon's Named Pipe
    let args = parse_cli_args([
        "idmctl",
        "/d",
        &url,
        "/p",
        &save_dir.to_string_lossy(),
        "/f",
        "ipc_handoff.bin",
        "/n",
        "--segments",
        "4",
        "--category",
        "programs",
        "--pipe",
        &pipe_name,
        "--wait",
    ])
    .expect("parse args");

    let outcome = execute_cli(args).await.expect("execute cli over IPC");
    match outcome {
        CliOutcome::ForwardedOverIpc {
            method,
            download_id,
            ..
        } => {
            assert_eq!(method, "download.add");
            assert!(download_id.is_some());
        }
        other => panic!("expected ForwardedOverIpc, got {other:?}"),
    }

    let final_path = save_dir.join("ipc_handoff.bin");
    assert!(final_path.exists());
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha"),
        expected_hash
    );

    shutdown.cancel();
    let _ = srv_handle.await;
    engine.shutdown_graceful().await;
}

#[cfg(feature = "in-process-engine")]
#[tokio::test]
async fn cli_headless_queues_with_slash_a_and_starts_main_queue_with_slash_s() {
    let payload: Vec<u8> = (0..600_000u32).map(|i| (i.wrapping_mul(17) & 0xFF) as u8).collect();
    let expected_hash = {
        let mut h = Sha256::new();
        h.update(&payload);
        hex::encode(h.finalize())
    };
    let (url, _srv_stop) = start_simple_http_server(payload).await;

    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("headless.db");
    let save_dir = tmp.path().join("out");
    std::fs::create_dir_all(&save_dir).expect("mkdir");
    let unused_pipe = format!(r"\\.\pipe\zing-unused-{}", Uuid::now_v7());

    // Step 1: `/a` queues into SQLite without starting immediately (no daemon running).
    let q_args = parse_cli_args([
        "idmctl",
        "/d",
        &url,
        "/p",
        &save_dir.to_string_lossy(),
        "/f",
        "queued_item.bin",
        "/a",
        "/n",
        "--pipe",
        &unused_pipe,
        "--db",
        &db_path.to_string_lossy(),
    ])
    .expect("parse queue args");

    let q_outcome = execute_cli(q_args).await.expect("queue headless");
    assert!(matches!(
        q_outcome,
        CliOutcome::ExecutedHeadless {
            final_state: Some(DownloadState::Queued),
            ..
        }
    ));
    assert!(!save_dir.join("queued_item.bin").exists());

    // Step 2: `/s` starts the main queue headlessly and completes the download.
    let s_args = parse_cli_args([
        "idmctl",
        "/s",
        "/n",
        "--pipe",
        &unused_pipe,
        "--db",
        &db_path.to_string_lossy(),
    ])
    .expect("parse /s args");

    let s_outcome = execute_cli(s_args).await.expect("start main queue");
    match s_outcome {
        CliOutcome::ExecutedHeadless { started_ids, .. } => {
            assert_eq!(started_ids.len(), 1);
        }
        other => panic!("expected ExecutedHeadless, got {other:?}"),
    }

    let final_path = save_dir.join("queued_item.bin");
    assert!(final_path.exists());
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha"),
        expected_hash
    );
}

#[tokio::test]
async fn cli_slash_s_slash_q_waits_for_queue_idle_over_ipc_and_shuts_down_daemon() {
    let payload: Vec<u8> = (0..400_000u32).map(|i| (i.wrapping_mul(19) & 0xFF) as u8).collect();
    let expected_hash = {
        let mut h = Sha256::new();
        h.update(&payload);
        hex::encode(h.finalize())
    };
    let (url, _srv_stop) = start_simple_http_server(payload).await;

    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("daemon_sq.db");
    let save_dir = tmp.path().join("out");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let pipe_name = format!(r"\\.\pipe\zing-cli-sq-{}", Uuid::now_v7());
    let engine = Arc::new(
        DownloadEngine::new(EngineConfig::new(db_path, save_dir.clone())).expect("engine"),
    );

    // Pre-queue 2 items in `main` queue.
    for i in 0..2 {
        let mut p = zing_ipc::AddDownloadParams::new(&url);
        p.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
        p.filename_override = Some(format!("sq_item_{i}.bin"));
        p.start_mode = zing_ipc::StartMode::Queue;
        engine.add_download(p).expect("enqueue");
    }

    let shutdown = CancellationToken::new();
    let srv_pipe = pipe_name.clone();
    let srv_engine = engine.clone();
    let srv_shutdown = shutdown.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(srv_pipe, srv_engine, srv_shutdown).await;
    });

    tokio::time::sleep(Duration::from_millis(40)).await;

    // Run `idmctl /s /q` over IPC -> must start main queue, wait until idle, AND invoke system.shutdown!
    let args = parse_cli_args(["idmctl", "/s", "/q", "/n", "--pipe", &pipe_name]).expect("args");
    let outcome = execute_cli(args).await.expect("execute /s /q over IPC");
    match outcome {
        CliOutcome::ForwardedOverIpc {
            method,
            started_ids,
            ..
        } => {
            assert_eq!(method, "queue.start");
            assert_eq!(started_ids.len(), 2);
        }
        other => panic!("expected ForwardedOverIpc, got {other:?}"),
    }

    assert!(
        shutdown.is_cancelled(),
        "`idmctl /s /q` must trigger `system.shutdown` after queue drains"
    );
    tokio::time::timeout(Duration::from_secs(5), srv_handle)
        .await
        .expect("pipe server exited promptly")
        .expect("join");

    for i in 0..2 {
        let p = save_dir.join(format!("sq_item_{i}.bin"));
        assert!(p.exists(), "queued file {i} must complete before shutdown");
        assert_eq!(compute_sha256_file(&p).expect("sha"), expected_hash);
    }

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn cli_slash_a_with_slash_s_keeps_queue_mode_and_respects_max_concurrent() {
    let payload: Vec<u8> = (0..500_000u32).map(|i| (i.wrapping_mul(13) & 0xFF) as u8).collect();
    let (url, _srv_stop) = start_simple_http_server(payload).await;

    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("daemon_as.db");
    let save_dir = tmp.path().join("out");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let pipe_name = format!(r"\\.\pipe\zing-cli-as-{}", Uuid::now_v7());
    let engine = Arc::new(
        DownloadEngine::new(EngineConfig::new(db_path, save_dir.clone())).expect("engine"),
    );

    // Limit `main` queue to `max_concurrent = 1` with a slow speed cap so slot occupancy is observable.
    let mut main_q = engine.get_queue("main").expect("get").expect("main");
    main_q.max_concurrent = 1;
    main_q.speed_limit_bps = Some(400 * 1024);
    engine.upsert_queue(main_q).expect("upsert main");

    // Pre-enqueue one item and start `main` so its 1 slot is occupied.
    let mut p0 = zing_ipc::AddDownloadParams::new(&url);
    p0.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p0.filename_override = Some("slot_occupant.bin".to_string());
    p0.start_mode = zing_ipc::StartMode::Queue;
    engine.add_download(p0).expect("add p0");
    let started0 = engine.start_queue("main").await.expect("start main");
    assert_eq!(started0.len(), 1);

    let shutdown = CancellationToken::new();
    let srv_pipe = pipe_name.clone();
    let srv_engine = engine.clone();
    let srv_shutdown = shutdown.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(srv_pipe, srv_engine, srv_shutdown).await;
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    // Invoke `idmctl /d <url> /a /s`: MUST add as StartMode::Queue (NOT Now) so max_concurrent=1 is respected!
    let args = parse_cli_args([
        "idmctl",
        "/d",
        &url,
        "/p",
        &save_dir.to_string_lossy(),
        "/f",
        "queued_second.bin",
        "/a",
        "/s",
        "/n",
        "--pipe",
        &pipe_name,
    ])
    .expect("parse /a /s");

    let outcome = execute_cli(args).await.expect("execute /a /s");
    let second_id = match outcome {
        CliOutcome::ForwardedOverIpc {
            download_id: Some(id),
            started_ids,
            ..
        } => {
            assert!(
                started_ids.is_empty(),
                "slot was already full (max_concurrent=1); queue.start must not over-promote"
            );
            id
        }
        other => panic!("expected ForwardedOverIpc with download_id, got {other:?}"),
    };

    assert!(
        engine.active_count_in_queue("main") <= 1,
        "`/a /s` breached max_concurrent=1!"
    );

    // Lift speed cap and wait for both to finish cleanly.
    let mut fast_q = engine.get_queue("main").expect("get").expect("main");
    fast_q.speed_limit_bps = None;
    engine.upsert_queue(fast_q).expect("lift cap");

    let done2 = engine
        .wait_for_terminal(second_id, Duration::from_secs(15))
        .await
        .expect("second completes");
    assert_eq!(done2.state, DownloadState::Completed);

    shutdown.cancel();
    let _ = srv_handle.await;
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn cli_retries_pipe_when_daemon_holds_mutex_before_pipe_is_bound() {
    let payload: Vec<u8> = (0..200_000u32).map(|i| (i.wrapping_mul(29) & 0xFF) as u8).collect();
    let expected_hash = {
        let mut h = Sha256::new();
        h.update(&payload);
        hex::encode(h.finalize())
    };
    let (url, _srv_stop) = start_simple_http_server(payload).await;

    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("race.db");
    let save_dir = tmp.path().join("out");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let pipe_name = format!(r"\\.\pipe\zing-cli-startup-race-{}", Uuid::now_v7());
    let sanitized: String = pipe_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let mutex_name = format!("Local\\Zing.Instance.Custom.{sanitized}");

    // Daemon acquires SingleInstanceGuard FIRST, simulating startup BEFORE PipeServer is bound!
    let guard = zing_ipc::SingleInstanceGuard::acquire(&mutex_name).expect("daemon acquires mutex");
    let engine = Arc::new(
        DownloadEngine::new_with_guard(
            EngineConfig::new(db_path.clone(), save_dir.clone()),
            guard,
        )
        .expect("daemon engine"),
    );
    let shutdown = CancellationToken::new();

    // Launch CLI concurrently while the pipe does NOT exist yet (ERROR_FILE_NOT_FOUND)!
    let cli_url = url.clone();
    let cli_save = save_dir.clone();
    let cli_pipe = pipe_name.clone();
    let cli_db = db_path.clone();
    let cli_handle = tokio::spawn(async move {
        let args = parse_cli_args([
            "idmctl",
            "/d",
            &cli_url,
            "/p",
            &cli_save.to_string_lossy(),
            "/f",
            "startup_race.bin",
            "/n",
            "--pipe",
            &cli_pipe,
            "--db",
            &cli_db.to_string_lossy(),
            "--wait",
        ])
        .expect("parse");
        execute_cli(args).await
    });

    // Delay binding the Named Pipe by 250ms while CLI is retrying!
    tokio::time::sleep(Duration::from_millis(250)).await;
    let srv_pipe = pipe_name.clone();
    let srv_engine = engine.clone();
    let srv_shutdown = shutdown.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(srv_pipe, srv_engine, srv_shutdown).await;
    });

    // CLI must forward over IPC once the pipe binds and NEVER fall back to opening SQLite directly.
    let outcome = tokio::time::timeout(Duration::from_secs(15), cli_handle)
        .await
        .expect("cli did not time out")
        .expect("cli join")
        .expect("cli succeeded");

    assert!(
        matches!(outcome, CliOutcome::ForwardedOverIpc { .. }),
        "expected ForwardedOverIpc after mutex+pipe retry, got {outcome:?}"
    );

    let final_path = save_dir.join("startup_race.bin");
    assert!(final_path.exists());
    assert_eq!(compute_sha256_file(&final_path).expect("sha"), expected_hash);

    // Verify daemon's SQLite DB cleanly holds the single completed record with zero corruption.
    let all = engine.list_downloads().expect("list db");
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].state, DownloadState::Completed);

    shutdown.cancel();
    let _ = srv_handle.await;
    engine.shutdown_graceful().await;
}

fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x6745_2301, 0xEFCD_AB89, 0x98BA_DCFE, 0x1032_5476, 0xC3D2_E1F0];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn bencode_str(raw: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", raw.len()).into_bytes();
    out.extend_from_slice(raw);
    out
}

fn build_two_file_torrent(
    tracker_url: &str,
    name: &str,
    file0: (&str, &[u8]),
    file1: (&str, &[u8]),
    piece_len: usize,
) -> (Vec<u8>, String) {
    let mut stream = Vec::with_capacity(file0.1.len() + file1.1.len());
    stream.extend_from_slice(file0.1);
    stream.extend_from_slice(file1.1);
    let mut pieces = Vec::new();
    for chunk in stream.chunks(piece_len) {
        pieces.extend_from_slice(&sha1_digest(chunk));
    }

    let mut info = Vec::new();
    info.push(b'd');
    info.extend_from_slice(&bencode_str(b"files"));
    info.push(b'l');
    for (fname, fbytes) in [file0, file1] {
        info.push(b'd');
        info.extend_from_slice(&bencode_str(b"length"));
        info.extend_from_slice(format!("i{}e", fbytes.len()).as_bytes());
        info.extend_from_slice(&bencode_str(b"path"));
        info.push(b'l');
        info.extend_from_slice(&bencode_str(fname.as_bytes()));
        info.push(b'e');
        info.push(b'e');
    }
    info.push(b'e');
    info.extend_from_slice(&bencode_str(b"name"));
    info.extend_from_slice(&bencode_str(name.as_bytes()));
    info.extend_from_slice(&bencode_str(b"piece length"));
    info.extend_from_slice(format!("i{piece_len}e").as_bytes());
    info.extend_from_slice(&bencode_str(b"pieces"));
    info.extend_from_slice(&bencode_str(&pieces));
    info.push(b'e');

    let info_hash = hex::encode(sha1_digest(&info));

    let mut root = Vec::new();
    root.push(b'd');
    root.extend_from_slice(&bencode_str(b"announce"));
    root.extend_from_slice(&bencode_str(tracker_url.as_bytes()));
    root.extend_from_slice(&bencode_str(b"info"));
    root.extend_from_slice(&info);
    root.push(b'e');
    (root, info_hash)
}

async fn start_mock_tracker(
    peer_port: Arc<std::sync::atomic::AtomicU16>,
    shutdown: CancellationToken,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind tracker");
    let addr = listener.local_addr().expect("tracker addr");
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                res = listener.accept() => {
                    let Ok((stream, _)) = res else { break; };
                    let port_ref = peer_port.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.into_split();
                        let mut reader = BufReader::new(r);
                        let mut line = String::new();
                        while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                            if line == "\r\n" { break; }
                            line.clear();
                        }
                        let port = port_ref.load(std::sync::atomic::Ordering::Acquire);
                        let mut body = Vec::new();
                        if port > 0 {
                            body.extend_from_slice(b"d8:intervali2e5:peers6:");
                            body.extend_from_slice(&[127, 0, 0, 1, (port >> 8) as u8, (port & 0xff) as u8]);
                            body.push(b'e');
                        } else {
                            body.extend_from_slice(b"d8:intervali1e5:peers0:e");
                        }
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = w.write_all(hdr.as_bytes()).await;
                        let _ = w.write_all(&body).await;
                    });
                }
            }
        }
    });
    format!("http://{addr}/announce")
}

#[tokio::test]
async fn cli_torrent_preview_and_loopback_wait_exits_at_completed_without_blocking_on_seeding() {
    assert_eq!(
        hex::encode(sha1_digest(b"abc")),
        "a9993e364706816aba3e25717850c26c9cd0d89d"
    );

    let tmp = TempDir::new().expect("tmp");
    let shutdown = CancellationToken::new();
    let tracker_port = Arc::new(std::sync::atomic::AtomicU16::new(0));
    let tracker_url = start_mock_tracker(tracker_port.clone(), shutdown.clone()).await;

    let alpha_data: Vec<u8> = (0..16_384u32).map(|i| (i.wrapping_mul(13) & 0xff) as u8).collect();
    let beta_data: Vec<u8> = (0..16_384u32).map(|i| (i.wrapping_mul(31) & 0xff) as u8).collect();
    let expected_alpha_sha = {
        let mut h = Sha256::new();
        h.update(&alpha_data);
        hex::encode(h.finalize())
    };
    let (torrent_bytes, info_hash) = build_two_file_torrent(
        &tracker_url,
        "cli_pack",
        ("alpha.bin", &alpha_data),
        ("beta.bin", &beta_data),
        16_384,
    );
    let torrent_path = tmp.path().join("cli_pack.torrent");
    std::fs::write(&torrent_path, &torrent_bytes).expect("write .torrent");

    let unused_pipe = format!(r"\\.\pipe\zing-cli-unused-{}", Uuid::now_v7());
    // 1. Headless `torrent-preview <local.torrent>` (only when `in-process-engine` is enabled)
    #[cfg(feature = "in-process-engine")]
    {
        let preview_db = tmp.path().join("preview_data").join("preview.db");
        let preview_args = parse_cli_args([
            "zing",
            "--pipe",
            &unused_pipe,
            "--db",
            &preview_db.to_string_lossy(),
            "torrent-preview",
            &torrent_path.to_string_lossy(),
        ])
        .expect("parse headless torrent-preview");
        let preview_out = execute_cli(preview_args)
            .await
            .expect("headless torrent-preview");
        match preview_out {
            CliOutcome::TorrentPreviewed(p) => {
                assert_eq!(p.info_hash, info_hash);
                assert_eq!(p.name, "cli_pack");
                assert_eq!(p.files.len(), 2);
                assert_eq!(p.total_bytes, 32_768);
            }
            other => panic!("expected TorrentPreviewed, got {other:?}"),
        }
    }
    #[cfg(not(feature = "in-process-engine"))]
    let _ = &unused_pipe;

    // 2. Spin up isolated seeder DownloadEngine + isolated daemon DownloadEngine.
    let seeder_dl = tmp.path().join("seeder_dl");
    let seeder_pack = seeder_dl.join("cli_pack");
    std::fs::create_dir_all(&seeder_pack).expect("mkdir seeder_pack");
    std::fs::write(seeder_pack.join("alpha.bin"), &alpha_data).expect("write alpha");
    std::fs::write(seeder_pack.join("beta.bin"), &beta_data).expect("write beta");

    let seeder = DownloadEngine::new(EngineConfig::new(
        tmp.path().join("seeder_data").join("seeder.db"),
        seeder_dl.clone(),
    ))
    .expect("start seeder");
    seeder
        .update_settings_async(serde_json::json!({
            "auto_route_categories": false,
            "torrent": {
                "enable_dht": false,
                "enable_pex": false,
                "enable_upnp": false,
                "default_seeding_policy": {
                    "mode": "unlimited",
                    "ratio_limit_percent": 100,
                    "time_limit_secs": 600
                }
            }
        }))
        .await
        .expect("configure seeder");

    use base64::Engine as _;
    let torrent_b64 = base64::engine::general_purpose::STANDARD.encode(&torrent_bytes);
    let mut seed_params = zing_ipc::AddDownloadParams::new(format!("magnet:?xt=urn:btih:{info_hash}"));
    seed_params.save_dir_override = Some(seeder_dl.to_string_lossy().into_owned());
    seed_params.conflict_policy = zing_ipc::ConflictPolicy::Overwrite;
    seed_params.torrent_selection = Some(zing_ipc::TorrentSelection {
        info_hash: Some(info_hash.clone()),
        selected_file_indices: None,
        torrent_base64: Some(torrent_b64),
        seeding_policy: Some(zing_ipc::SeedingPolicy {
            mode: zing_ipc::SeedingMode::Unlimited,
            ratio_limit_percent: 100,
            time_limit_secs: 600,
        }),
        sequential: false,
        preview_token: None,
    });
    let seeder_added = seeder.add_download_async(seed_params).await.expect("add seeder");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let d = seeder.get_download_async(seeder_added.id).await.expect("get seeder");
        if d.state == DownloadState::Completed && d.torrent.as_ref().is_some_and(|t| t.seeding) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "seeder timed out: {d:?}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let seeder_port = seeder
        .torrent_listen_port_async()
        .await
        .expect("seeder port");
    tracker_port.store(seeder_port, std::sync::atomic::Ordering::Release);

    // 3. Running daemon with Named Pipe IPC: test `torrent-preview` + `--seed-time 600 --files 0 --wait`
    //    AND `system.open_torrent_inputs` forwarding.
    let daemon_dl = tmp.path().join("daemon_dl");
    std::fs::create_dir_all(&daemon_dl).expect("mkdir daemon_dl");
    let pipe_name = format!(r"\\.\pipe\zing-cli-torrent-{}", Uuid::now_v7());
    let daemon = Arc::new(
        DownloadEngine::new(EngineConfig::new(
            tmp.path().join("daemon_data").join("daemon.db"),
            daemon_dl.clone(),
        ))
        .expect("start daemon"),
    );
    daemon
        .update_settings_async(serde_json::json!({
            "auto_route_categories": false,
            "torrent": {
                "enable_dht": false,
                "enable_pex": false,
                "enable_upnp": false
            }
        }))
        .await
        .expect("configure daemon");

    let srv_pipe = pipe_name.clone();
    let srv_eng = daemon.clone();
    let srv_tok = shutdown.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(srv_pipe, srv_eng, srv_tok).await;
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    // 3a. Named Pipe `torrent-preview`
    let ipc_preview_args = parse_cli_args([
        "zing",
        "--pipe",
        &pipe_name,
        "torrent-preview",
        &torrent_path.to_string_lossy(),
    ])
    .expect("parse ipc torrent-preview");
    let ipc_preview = execute_cli(ipc_preview_args)
        .await
        .expect("ipc torrent-preview");
    assert!(matches!(
        ipc_preview,
        CliOutcome::TorrentPreviewed(ref p) if p.info_hash == info_hash && p.files.len() == 2
    ));

    // 3b. `system.open_torrent_inputs` from UiMain emits TorrentPromptRequested + FocusUi, rejected from NmhChrome.
    let mut daemon_ev = daemon.subscribe_events();
    let pipe_client = zing_ipc::PipeClient::new_for_test(&pipe_name);
    let nmh_res = pipe_client
        .call(
            zing_ipc::ClientKind::NmhChrome,
            "system.open_torrent_inputs",
            serde_json::json!({ "inputs": ["magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"] }),
        )
        .await;
    assert!(nmh_res.is_err(), "NMH must not invoke system.open_torrent_inputs");

    pipe_client
        .call(
            zing_ipc::ClientKind::UiMain,
            "system.open_torrent_inputs",
            serde_json::json!({ "inputs": [format!("magnet:?xt=urn:btih:{info_hash}")], "source": "cli_open" }),
        )
        .await
        .expect("UiMain system.open_torrent_inputs");
    let mut saw_prompt = false;
    let mut saw_focus = false;
    for _ in 0..4 {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_secs(2), daemon_ev.recv()).await {
            match ev {
                zing_ipc::ServerEvent::TorrentPromptRequested { input, .. }
                    if input.contains(&info_hash) =>
                {
                    saw_prompt = true;
                }
                zing_ipc::ServerEvent::FocusUi { window } if window == "main" => {
                    saw_focus = true;
                }
                _ => {}
            }
        }
        if saw_prompt && saw_focus {
            break;
        }
    }
    assert!(saw_prompt && saw_focus, "expected TorrentPromptRequested + FocusUi");

    // 3c. IPC download with `--seed-time 600 --files 0 --wait` completes immediately at Completed
    //     without blocking 600s on seeding!
    let ipc_dl_args = parse_cli_args([
        "zing",
        "/d",
        &torrent_path.to_string_lossy(),
        "/p",
        &daemon_dl.to_string_lossy(),
        "--seed-time",
        "600",
        "--files",
        "0",
        "--wait",
        "--timeout",
        "20",
        "--pipe",
        &pipe_name,
    ])
    .expect("parse ipc torrent download");
    let ipc_dl_out = execute_cli(ipc_dl_args)
        .await
        .expect("ipc torrent download --wait completes without blocking on seeding");
    assert!(matches!(ipc_dl_out, CliOutcome::ForwardedOverIpc { .. }));
    assert_eq!(
        compute_sha256_file(&daemon_dl.join("cli_pack").join("alpha.bin")).expect("sha alpha"),
        expected_alpha_sha
    );

    // 4. Headless download via positional `.torrent` + `--no-seed` exits cleanly at Completed.
    #[cfg(feature = "in-process-engine")]
    {
        let headless_dl = tmp.path().join("headless_dl");
        let headless_db = tmp.path().join("headless_data").join("headless.db");
        let headless_engine_pre = DownloadEngine::new(EngineConfig::new(
            headless_db.clone(),
            headless_dl.clone(),
        ))
        .expect("preconfig headless");
        headless_engine_pre
            .update_settings_async(serde_json::json!({
                "auto_route_categories": false,
                "torrent": { "enable_dht": false, "enable_pex": false, "enable_upnp": false }
            }))
            .await
            .expect("settings headless");
        headless_engine_pre.shutdown_graceful().await;
        drop(headless_engine_pre);

        let headless_args = parse_cli_args([
            "zing",
            &torrent_path.to_string_lossy(),
            "--path",
            &headless_dl.to_string_lossy(),
            "--no-seed",
            "--sequential",
            "--files",
            "0",
            "--timeout",
            "20",
            "--pipe",
            &unused_pipe,
            "--db",
            &headless_db.to_string_lossy(),
        ])
        .expect("parse headless positional torrent");
        let headless_out = execute_cli(headless_args)
            .await
            .expect("headless torrent transfer");
        assert!(matches!(
            headless_out,
            CliOutcome::ExecutedHeadless {
                final_state: Some(DownloadState::Completed),
                ..
            }
        ));
        assert_eq!(
            compute_sha256_file(&headless_dl.join("cli_pack").join("alpha.bin"))
                .expect("sha headless alpha"),
            expected_alpha_sha
        );
    }
    #[cfg(not(feature = "in-process-engine"))]
    let _ = expected_alpha_sha;

    shutdown.cancel();
    let _ = srv_handle.await;
    daemon.shutdown_graceful().await;
    seeder.shutdown_graceful().await;
}

#[tokio::test]
async fn p1_3_70_concurrent_idle_clients_do_not_starve_fast_fail_probes() {
    use tokio::net::windows::named_pipe::ClientOptions;

    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("daemon_70.db");
    let save_dir = tmp.path().join("out");
    std::fs::create_dir_all(&save_dir).expect("mkdir");
    let pipe_name = format!(r"\\.\pipe\zing-p13-70idle-{}", Uuid::now_v7());

    let engine = Arc::new(
        DownloadEngine::new(EngineConfig::new(db_path, save_dir)).expect("engine"),
    );
    let shutdown = CancellationToken::new();
    let srv_pipe = pipe_name.clone();
    let srv_engine = engine.clone();
    let srv_shutdown = shutdown.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(srv_pipe, srv_engine, srv_shutdown).await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Hold 70 Named Pipe connections open and completely idle simultaneously.
    let mut idle_conns = Vec::with_capacity(70);
    for idx in 0..70 {
        let mut backoff = 1u64;
        let stream = loop {
            match ClientOptions::new().open(&pipe_name) {
                Ok(c) => break c,
                Err(e) if e.raw_os_error() == Some(231) || e.raw_os_error() == Some(2) => {
                    tokio::time::sleep(Duration::from_millis(backoff)).await;
                    backoff = (backoff * 2).min(20);
                }
                Err(e) => panic!("failed to open idle client #{idx}: {e}"),
            }
        };
        idle_conns.push(stream);
    }

    // Fast-fail probe & active RPC MUST succeed promptly while 70 idle clients sit open!
    let probe_client = zing_ipc::PipeClient::new_for_test(&pipe_name);
    let started = std::time::Instant::now();
    assert!(
        probe_client.is_running().await,
        "fast-fail probe must succeed despite 70 concurrent idle clients"
    );
    let pong = probe_client
        .call_fast_fail(
            zing_ipc::ClientKind::Cli,
            "system.ping",
            serde_json::json!({}),
            Duration::from_millis(500),
        )
        .await
        .expect("system.ping over 70 idle connections");
    assert!(pong.get("version").is_some(), "expected version in ping response: {pong:?}");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "fast-fail ping took {:?} with 70 idle clients",
        started.elapsed()
    );

    drop(idle_conns);
    shutdown.cancel();
    let _ = srv_handle.await;
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn p2_3_cli_headless_limit_derived_pipe_add_only_wait_and_quit_on_failure() {
    let tmp = TempDir::new().expect("tmp");
    let db_a = tmp.path().join("custom_a.db");
    let db_b = tmp.path().join("custom_b.db");

    // 1. `--db` without `--pipe` derives distinct, deterministic DB-scoped pipe names
    let pipe_a = zing_cli::resolve_pipe_name(None, Some(&db_a));
    let pipe_b = zing_cli::resolve_pipe_name(None, Some(&db_b));
    assert_ne!(pipe_a, zing_ipc::default_pipe_name());
    assert_ne!(pipe_b, zing_ipc::default_pipe_name());
    assert_ne!(pipe_a, pipe_b);
    assert_eq!(
        zing_cli::resolve_pipe_name(Some(r"\\.\pipe\explicit"), Some(&db_a)),
        r"\\.\pipe\explicit"
    );

    // 2. Standalone `--limit` in Headless mode persists global_speed_limit_bps into state.db
    #[cfg(feature = "in-process-engine")]
    {
        let lim_args = parse_cli_args([
            "zing",
            "--limit",
            "1M",
            "--db",
            &db_a.to_string_lossy(),
        ])
        .expect("parse limit args");
        let lim_out = execute_cli(lim_args)
            .await
            .expect("headless --limit persists setting");
        assert!(matches!(
            lim_out,
            CliOutcome::ExecutedHeadless {
                download_id: None,
                ..
            }
        ));
        let check_engine =
            DownloadEngine::new(EngineConfig::new(db_a.clone(), tmp.path().to_path_buf()))
                .expect("reopen db_a");
        let settings = check_engine.get_settings_async().await.expect("get settings");
        assert_eq!(settings.global_speed_limit_bps, Some(1_048_576));
        check_engine.shutdown_graceful().await;
    }

    // 3. `--add-only` + `--wait` without `--start-main-queue` fails cleanly upfront
    let bad_combo = parse_cli_args([
        "zing",
        "/d",
        "https://example.com/file.bin",
        "/a",
        "--wait",
        "--db",
        &db_b.to_string_lossy(),
    ])
    .expect("parse combo");
    let combo_err = execute_cli(bad_combo)
        .await
        .expect_err("--add-only + --wait without /s must fail clearly");
    assert!(combo_err.to_string().contains("--add-only"));

    // 4. `--quit` over IPC skips `system.shutdown` if the download terminates in Error state
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let err_addr = listener.local_addr().expect("addr");
    let stop_srv = CancellationToken::new();
    let stop_c = stop_srv.clone();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let acc = tokio::select! {
                _ = stop_c.cancelled() => break,
                r = listener.accept() => r,
            };
            let Ok((mut sock, _)) = acc else { break };
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            });
        }
    });

    let err_pipe = format!(r"\\.\pipe\zing-p23-errquit-{}", Uuid::now_v7());
    let daemon_db = tmp.path().join("daemon_quit_err.db");
    let daemon = Arc::new(
        DownloadEngine::new(EngineConfig::new(daemon_db, tmp.path().to_path_buf()))
            .expect("daemon"),
    );
    let shutdown = CancellationToken::new();
    let srv_pipe = err_pipe.clone();
    let srv_engine = daemon.clone();
    let srv_shutdown = shutdown.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = serve_named_pipe(srv_pipe, srv_engine, srv_shutdown).await;
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let fail_args = parse_cli_args([
        "idmctl",
        "/d",
        &format!("http://{err_addr}/missing.bin"),
        "/p",
        &tmp.path().to_string_lossy(),
        "/f",
        "missing.bin",
        "/q",
        "/n",
        "--pipe",
        &err_pipe,
    ])
    .expect("parse fail args");
    let fail_res = execute_cli(fail_args)
        .await
        .expect_err("failed download must propagate error");
    assert!(fail_res.to_string().contains("failed"));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        !shutdown.is_cancelled(),
        "--quit must NOT send system.shutdown when the download fails"
    );

    stop_srv.cancel();
    shutdown.cancel();
    let _ = srv_handle.await;
    daemon.shutdown_graceful().await;
}
