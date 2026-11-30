use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_cli::args::parse_cli_args;
use zing_cli::{CliOutcome, execute_cli};
use zing_core::ipc_server::serve_named_pipe;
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
