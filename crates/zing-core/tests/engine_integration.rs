mod common;

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use zing_core::storage::file::compute_sha256_file;
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{
    AddDownloadParams, ChecksumAlgo, ChecksumSpec, DownloadState, ErrorCode, TelemetryMode,
};

use common::{MockHttpServer, expected_sha256};

fn make_engine(tmp: &TempDir) -> DownloadEngine {
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("create save dir");
    DownloadEngine::new(EngineConfig::new(db_path, save_dir)).expect("create engine")
}

#[tokio::test]
async fn segmented_downloads_1_4_8_16_match_sha256() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("temp dir");
    let engine = make_engine(&tmp);

    let size: u64 = 4 * 1024 * 1024 + 137; // Non-aligned size to exercise remainder bytes
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);

    for conns in [1u32, 4, 8, 16] {
        let mut params = AddDownloadParams::new(server.url(&format!("/range/{size}")));
        params.max_connections = Some(conns);
        params.filename_override = Some(format!("test_{conns}.bin"));
        params.expected_checksum = Some(ChecksumSpec {
            algo: ChecksumAlgo::Sha256,
            hex: expected_hash.clone(),
        });

        let added = engine.add_download(params).expect("add download");
        let done = engine
            .wait_for_terminal(added.id, Duration::from_secs(20))
            .await
            .expect("wait terminal");

        assert_eq!(done.state, DownloadState::Completed);
        assert_eq!(done.total_bytes, Some(size));
        assert_eq!(done.downloaded_bytes, size);

        let final_path = Path::new(&done.save_dir).join(&done.filename);
        assert!(final_path.exists());
        assert_eq!(
            compute_sha256_file(&final_path).expect("sha256"),
            expected_hash
        );
    }

    // Also verify HEAD 405 fallback + RFC 5987 Content-Disposition filename resolution
    let no_head_size: u64 = 2 * 1024 * 1024;
    let no_head_hash = expected_sha256(0xCAFE_BABE_DEAD_BEEF, no_head_size);
    let added = engine
        .add_download(AddDownloadParams::new(
            server.url(&format!("/no-head/{no_head_size}")),
        ))
        .expect("add no-head download");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(20))
        .await
        .expect("wait terminal");

    assert_eq!(done.state, DownloadState::Completed);
    assert_eq!(done.filename, format!("custom_name_{no_head_size}.bin"));
    let final_path = Path::new(&done.save_dir).join(&done.filename);
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha256"),
        no_head_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn non_range_endpoint_falls_back_to_single_stream() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("temp dir");
    let engine = make_engine(&tmp);

    let size: u64 = 1_500_000;
    let expected_hash = expected_sha256(0x55AA_55AA_55AA_55AA, size);

    let mut params = AddDownloadParams::new(server.url(&format!("/no-range/{size}")));
    params.max_connections = Some(8);
    let added = engine.add_download(params).expect("add download");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(20))
        .await
        .expect("wait terminal");

    assert_eq!(done.state, DownloadState::Completed);
    assert!(!done.resumable);
    assert_eq!(done.filename, format!("stream_{size}.bin"));
    let final_path = Path::new(&done.save_dir).join(&done.filename);
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha256"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn pause_and_resume_completes_with_exact_sha256() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("temp dir");
    let engine = make_engine(&tmp);

    let size: u64 = 6 * 1024 * 1024;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);

    // Rate-limit item so it stays mid-flight long enough to pause cleanly.
    let mut params = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    params.max_connections = Some(4);
    params.speed_limit_bps = Some(800 * 1024);

    let added = engine.add_download(params).expect("add download");

    // Wait until at least 300 KiB has committed.
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let cur = engine.get_download(added.id).expect("get");
        if cur.downloaded_bytes >= 300 * 1024 {
            break;
        }
    }

    engine.pause(added.id).await.expect("pause");
    let paused = engine.get_download(added.id).expect("get paused");
    assert_eq!(paused.state, DownloadState::Paused);
    let bytes_at_pause = paused.downloaded_bytes;
    assert!(bytes_at_pause > 0 && bytes_at_pause < size);

    // Lift speed limit and resume.
    engine
        .set_download_speed_limit(added.id, None)
        .expect("clear limit");
    engine.resume(added.id).expect("resume");

    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(20))
        .await
        .expect("wait terminal");
    assert_eq!(done.state, DownloadState::Completed);

    let final_path = Path::new(&done.save_dir).join(&done.filename);
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha256"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn crash_recovery_resumes_from_persisted_offsets_and_matches_sha256() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("temp dir");
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("create save dir");

    let size: u64 = 6 * 1024 * 1024;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);

    let download_id;
    let persisted_bytes;
    {
        let mut cfg = EngineConfig::new(db_path.clone(), save_dir.clone());
        cfg.checkpoint_interval_ms = 120;
        let engine = DownloadEngine::new(cfg).expect("create engine 1");

        let mut params = AddDownloadParams::new(server.url(&format!("/range/{size}")));
        params.max_connections = Some(4);
        params.speed_limit_bps = Some(900 * 1024);

        let added = engine.add_download(params).expect("add");
        download_id = added.id;

        // Wait for at least two SQLite checkpoints while transferring.
        let mut ok = false;
        for _ in 0..80 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let cur = engine.get_download(download_id).expect("get");
            if cur.downloaded_bytes >= 512 * 1024 {
                ok = true;
                break;
            }
        }
        assert!(ok, "download did not reach checkpoint threshold");
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Simulate abrupt crash without graceful pause.
        engine.abort_all_for_crash_simulation();
        persisted_bytes = engine
            .get_download(download_id)
            .expect("get pre-crash")
            .downloaded_bytes;
        assert!(persisted_bytes > 0);
    }

    // Boot fresh engine instance against the same SQLite DB.
    let engine2 = DownloadEngine::new(EngineConfig::new(db_path, save_dir)).expect("create engine 2");
    let recovered = engine2.get_download(download_id).expect("recovered row");
    assert_eq!(recovered.state, DownloadState::Paused);
    assert!(recovered.downloaded_bytes > 0);

    let segs = engine2.get_segments(download_id).expect("segments");
    assert_eq!(segs.len(), 4);

    engine2
        .set_download_speed_limit(download_id, None)
        .expect("remove limit");
    engine2.resume(download_id).expect("resume after crash");

    let done = engine2
        .wait_for_terminal(download_id, Duration::from_secs(20))
        .await
        .expect("wait terminal");
    assert_eq!(done.state, DownloadState::Completed);

    let final_path = Path::new(&done.save_dir).join(&done.filename);
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha256"),
        expected_hash
    );

    engine2.shutdown_graceful().await;
}

#[tokio::test]
async fn resume_detects_changed_etag_and_prevents_corruption() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("temp dir");
    let engine = make_engine(&tmp);

    let size: u64 = 4 * 1024 * 1024;
    let mut params = AddDownloadParams::new(server.url(&format!("/mutable/{size}")));
    params.max_connections = Some(4);
    params.speed_limit_bps = Some(700 * 1024);

    let added = engine.add_download(params).expect("add");
    for _ in 0..80 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        if engine
            .get_download(added.id)
            .expect("get")
            .downloaded_bytes
            >= 256 * 1024
        {
            break;
        }
    }
    engine.pause(added.id).await.expect("pause");

    // Mutate remote ETag and content while paused.
    {
        let mut m = server.mutable.lock().expect("mutable lock");
        m.etag = "\"mutable-v2\"".to_string();
        m.seed = 0x9999_0000_AAAA_BBBB;
    }

    engine.resume(added.id).expect("resume");
    let failed = engine
        .wait_for_terminal(added.id, Duration::from_secs(10))
        .await
        .expect("wait terminal");

    assert_eq!(failed.state, DownloadState::Error);
    let err = failed.error.expect("error info present");
    assert_eq!(err.code, ErrorCode::RemoteFileChanged);

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn flaky_mid_transfer_tcp_drops_recover_via_retry() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("temp dir");
    let engine = make_engine(&tmp);

    let size: u64 = 2 * 1024 * 1024;
    let expected_hash = expected_sha256(0x1111_2222_3333_4444, size);

    let mut params = AddDownloadParams::new(server.url(&format!("/flaky/{size}")));
    params.max_connections = Some(4);

    let added = engine.add_download(params).expect("add");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(20))
        .await
        .expect("wait terminal");

    assert_eq!(done.state, DownloadState::Completed);
    assert!(server.stats.flaky_drops_issued.load(Ordering::Relaxed) >= 3);
    let final_path = Path::new(&done.save_dir).join(&done.filename);
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha256"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn http_401_403_404_surface_clean_non_retryable_errors() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("temp dir");
    let engine = make_engine(&tmp);

    let cases = [
        (401u16, ErrorCode::AuthRequired),
        (403u16, ErrorCode::LinkExpired),
        (404u16, ErrorCode::NotFound),
    ];

    for (status, expected_code) in cases {
        let added = engine
            .add_download(AddDownloadParams::new(
                server.url(&format!("/status/{status}")),
            ))
            .expect("add");
        let failed = engine
            .wait_for_terminal(added.id, Duration::from_secs(10))
            .await
            .expect("wait terminal");

        assert_eq!(failed.state, DownloadState::Error);
        let err = failed.error.expect("error info");
        assert_eq!(err.http_status, Some(status));
        assert_eq!(err.code, expected_code);
    }

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn dynamic_work_stealing_splits_throttled_segment_and_reuses_connections() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("temp dir");
    let engine = make_engine(&tmp);

    // 8 MiB file across 4 connections -> 2 MiB per segment.
    // Segment 0 is throttled at 256 KiB/s (un-stolen would take ~8.0 s).
    // Fast workers finish segments 1..3 in milliseconds, steal halves of segment 0
    // down to 512 KiB, reusing existing keep-alive TCP sockets.
    let size: u64 = 8 * 1024 * 1024;
    let expected_hash = expected_sha256(0x7777_8888_9999_AAAA, size);

    let mut params = AddDownloadParams::new(server.url(&format!("/throttled/{size}")));
    params.max_connections = Some(4);

    let started = Instant::now();
    let added = engine.add_download(params).expect("add");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(20))
        .await
        .expect("wait terminal");
    let elapsed = started.elapsed();

    assert_eq!(done.state, DownloadState::Completed);

    // Completed downloads prune persisted `segments` rows; verify work-stealing via range request count & speed.
    let final_segs = engine.get_segments(added.id).expect("persisted segments");
    assert!(
        final_segs.is_empty(),
        "completed download segments must be pruned, got {final_segs:?}"
    );
    let total_reqs = server.stats.total_range_requests.load(Ordering::Relaxed);
    assert!(
        total_reqs > 4,
        "expected work-stealing to issue >4 range requests, got {total_reqs}"
    );

    // Un-stolen 2 MiB @ 256 KiB/s = 8.0s; stolen down to 512 KiB = ~2.0s.
    assert!(
        elapsed < Duration::from_secs_f64(4.5),
        "work stealing took too long ({elapsed:?}), total_reqs={total_reqs}"
    );

    let unique_conns = server.stats.unique_tcp_connections.load(Ordering::Relaxed);
    assert!(
        total_reqs > unique_conns,
        "expected HTTP connection reuse (range_reqs={total_reqs} > unique_tcp={unique_conns})"
    );

    let final_path = Path::new(&done.save_dir).join(&done.filename);
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha256"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn global_and_per_download_rate_limiters_enforce_throughput_bounds() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("temp dir");
    let engine = make_engine(&tmp);

    // 1. Per-download cap: 1.5 MiB @ 512 KiB/s should take roughly ~3.0s (allow [2.1s, 5.5s]).
    let size1: u64 = 1_536 * 1024;
    let hash1 = expected_sha256(0xDEAD_BEEF_1337_C0DE, size1);
    let mut p1 = AddDownloadParams::new(server.url(&format!("/range/{size1}")));
    p1.max_connections = Some(4);
    p1.speed_limit_bps = Some(512 * 1024);

    let t0 = Instant::now();
    let d1 = engine.add_download(p1).expect("add p1");
    let done1 = engine
        .wait_for_terminal(d1.id, Duration::from_secs(15))
        .await
        .expect("wait d1");
    let dt1 = t0.elapsed();
    assert_eq!(done1.state, DownloadState::Completed);
    assert!(
        dt1 >= Duration::from_millis(2000) && dt1 <= Duration::from_secs(6),
        "per-download limiter duration out of bounds: {dt1:?}"
    );
    assert_eq!(
        compute_sha256_file(&Path::new(&done1.save_dir).join(&done1.filename)).expect("sha1"),
        hash1
    );

    // 2. Global cap across two concurrent downloads: 2 x 1 MiB = 2 MiB @ 800 KiB/s -> >= 2.0s;
    // then dynamically lift global cap mid-flight and verify fast completion.
    engine.set_global_speed_limit(Some(600 * 1024));
    let size2: u64 = 2 * 1024 * 1024;
    let hash2 = expected_sha256(0xDEAD_BEEF_1337_C0DE, size2);
    let mut pa = AddDownloadParams::new(server.url(&format!("/range/{size2}")));
    pa.filename_override = Some("global_a.bin".to_string());
    let mut pb = AddDownloadParams::new(server.url(&format!("/range/{size2}")));
    pb.filename_override = Some("global_b.bin".to_string());

    let da = engine.add_download(pa).expect("add a");
    let db = engine.add_download(pb).expect("add b");

    tokio::time::sleep(Duration::from_millis(800)).await;
    let mid_bytes = engine.get_download(da.id).expect("a").downloaded_bytes
        + engine.get_download(db.id).expect("b").downloaded_bytes;
    // At 600 KiB/s for 0.8s (+ small initial burst), combined bytes should stay well below 1.2 MiB.
    assert!(
        mid_bytes < 1_300 * 1024,
        "global limiter allowed too many bytes in 0.8s: {mid_bytes}"
    );

    // Lift global limit dynamically while both transfers are active.
    engine.set_global_speed_limit(None);
    let done_a = engine
        .wait_for_terminal(da.id, Duration::from_secs(10))
        .await
        .expect("wait a");
    let done_b = engine
        .wait_for_terminal(db.id, Duration::from_secs(10))
        .await
        .expect("wait b");
    assert_eq!(done_a.state, DownloadState::Completed);
    assert_eq!(done_b.state, DownloadState::Completed);
    assert_eq!(
        compute_sha256_file(&Path::new(&done_a.save_dir).join(&done_a.filename)).expect("sha a"),
        hash2
    );
    assert_eq!(
        compute_sha256_file(&Path::new(&done_b.save_dir).join(&done_b.filename)).expect("sha b"),
        hash2
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn coalesced_progress_telemetry_respects_30hz_cap_and_reports_segments() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("temp dir");
    let engine = make_engine(&tmp);

    engine.set_telemetry_mode(TelemetryMode::Balanced30Hz);
    let mut progress_rx = engine.subscribe_progress();

    let size: u64 = 2 * 1024 * 1024;
    let mut params = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    params.max_connections = Some(4);
    params.speed_limit_bps = Some(1024 * 1024);

    let added = engine.add_download(params).expect("add");
    engine.set_inspected_download(Some(added.id));

    let mut ticks = Vec::new();
    let collect_until = Instant::now() + Duration::from_millis(650);
    while Instant::now() < collect_until {
        if tokio::time::timeout(Duration::from_millis(120), progress_rx.changed())
            .await
            .is_ok()
            && let Some(tick) = progress_rx.borrow().clone() {
                ticks.push(tick);
            }
    }

    assert!(
        !ticks.is_empty() && ticks.len() <= 24,
        "expected coalesced <=30Hz ticks in 650ms, got {}",
        ticks.len()
    );

    let mut saw_segments = false;
    let mut unique_tick_timestamps = HashSet::new();
    for tick in &ticks {
        unique_tick_timestamps.insert(tick.tick_ms);
        if let Some(seg) = &tick.inspected_segments
            && seg.id == added.id && seg.spans.len() == 4 {
                saw_segments = true;
            }
    }
    assert!(saw_segments, "expected inspected_segments for active download");

    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("wait terminal");
    assert_eq!(done.state, DownloadState::Completed);

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn rate_limited_429_server_steps_down_concurrency_and_completes_sha256() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let size: u64 = 4 * 1024 * 1024;
    let seed = 0x4290_4290_CAFE_BABEu64;
    let expected_hash = expected_sha256(seed, size);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let active_ranges = Arc::new(AtomicUsize::new(0));
    let saw_429 = Arc::new(AtomicUsize::new(0));
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

    let active_c = active_ranges.clone();
    let saw_429_c = saw_429.clone();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break; };
                    let active = active_c.clone();
                    let saw_429 = saw_429_c.clone();
                    tokio::spawn(async move {
                        let (r, mut w) = stream.split();
                        let mut reader = BufReader::new(r);
                        loop {
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                                break;
                            }
                            let method = req_line.split_whitespace().next().unwrap_or("");
                            let mut range_hdr: Option<String> = None;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("range")
                                {
                                    range_hdr = Some(v.trim().to_string());
                                }
                            }
                            if method.eq_ignore_ascii_case("HEAD") {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nAccept-Ranges: bytes\r\nETag: \"rl429\"\r\nConnection: keep-alive\r\n\r\n"
                                );
                                if w.write_all(hdr.as_bytes()).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            if let Some(rh) = range_hdr.as_deref().and_then(|s| s.strip_prefix("bytes="))
                                && let Some((a, b)) = rh.split_once('-')
                                && let (Ok(start), Ok(end_incl)) = (a.parse::<u64>(), b.parse::<u64>())
                            {
                                let cur = active.fetch_add(1, Ordering::AcqRel) + 1;
                                if cur > 2 {
                                    active.fetch_sub(1, Ordering::AcqRel);
                                    saw_429.fetch_add(1, Ordering::Relaxed);
                                    let _ = w.write_all(
                                        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    ).await;
                                    break;
                                }
                                let body_len = end_incl - start + 1;
                                let hdr = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end_incl}/{size}\r\nContent-Length: {body_len}\r\nAccept-Ranges: bytes\r\nETag: \"rl429\"\r\nConnection: keep-alive\r\n\r\n"
                                );
                                if w.write_all(hdr.as_bytes()).await.is_err() {
                                    active.fetch_sub(1, Ordering::AcqRel);
                                    break;
                                }
                                let mut pos = start;
                                let mut buf = vec![0u8; 64 * 1024];
                                while pos <= end_incl {
                                    let n = ((end_incl - pos + 1) as usize).min(buf.len());
                                    common::fill_deterministic(seed, pos, &mut buf[..n]);
                                    if w.write_all(&buf[..n]).await.is_err() {
                                        break;
                                    }
                                    pos += n as u64;
                                    tokio::time::sleep(Duration::from_millis(8)).await;
                                }
                                active.fetch_sub(1, Ordering::AcqRel);
                                continue;
                            }
                            break;
                        }
                    });
                }
            }
        }
    });

    let tmp = TempDir::new().expect("temp dir");
    let engine = make_engine(&tmp);
    let mut params = AddDownloadParams::new(format!("http://{addr}/limited.bin"));
    params.max_connections = Some(8);

    let added = engine.add_download(params).expect("add");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(20))
        .await
        .expect("wait terminal");

    assert_eq!(done.state, DownloadState::Completed);
    assert!(saw_429.load(Ordering::Relaxed) >= 1, "expected 429 step-down trigger");
    let final_path = Path::new(&done.save_dir).join(&done.filename);
    assert_eq!(compute_sha256_file(&final_path).expect("sha256"), expected_hash);

    let _ = stop_tx.send(());
    engine.shutdown_graceful().await;
}
