mod common;

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tempfile::TempDir;
use zing_core::storage::db::StateDb;
use zing_core::storage::file::{compute_sha256_file, part_path_for};
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{
    AddDownloadParams, ConflictPolicy, DownloadState, ErrorCode, PostQueueAction, QueueConfig,
    ScheduleConfig, SegmentSpan, StartMode,
};

use common::{MockHttpServer, expected_sha256, fill_deterministic};

fn make_engine(tmp: &TempDir) -> DownloadEngine {
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("create save dir");
    let mut cfg = EngineConfig::new(db_path, save_dir);
    cfg.scheduler_tick_ms = 30;
    DownloadEngine::new(cfg).expect("create engine")
}

#[tokio::test]
async fn fast_failing_mms_and_404_tasks_do_not_deadlock_max_concurrent_1_queue() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    engine
        .upsert_queue(QueueConfig {
            id: "serial".to_string(),
            name: "Serial Queue".to_string(),
            max_concurrent: 1,
            max_retries: 0,
            speed_limit_bps: None,
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::None,
            post_action_grace_secs: 0,
            running: false,
        })
        .expect("upsert queue");

    let mut failed_ids = Vec::new();
    // Interleave synchronous-failure `mms://` URLs and fast HTTP 404s to stress the `running` map insert/remove race.
    for i in 0..8 {
        let url = if i % 2 == 0 {
            format!("mms://stream.example.invalid/live_{i}.wmv")
        } else {
            server.url("/status/404")
        };
        let mut p = AddDownloadParams::new(url);
        p.queue_id = "serial".to_string();
        p.start_mode = StartMode::Queue;
        failed_ids.push(engine.add_download(p).expect("enqueue bad").id);
    }

    let good_size: u64 = 256 * 1024;
    let good_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, good_size);
    let mut p_good = AddDownloadParams::new(server.url(&format!("/range/{good_size}")));
    p_good.queue_id = "serial".to_string();
    p_good.start_mode = StartMode::Queue;
    p_good.filename_override = Some("survivor.bin".to_string());
    let good_id = engine.add_download(p_good).expect("enqueue good").id;

    let started = engine.start_queue("serial").await.expect("start serial");
    assert_eq!(started.len(), 1);

    engine
        .wait_for_queue_idle("serial", Duration::from_secs(15))
        .await
        .expect("serial queue must not deadlock after fast-failing items");

    assert_eq!(engine.active_count_in_queue("serial"), 0);
    for fid in failed_ids {
        let item = engine.get_download(fid).expect("get failed");
        assert_eq!(item.state, DownloadState::Error);
    }

    let good = engine.get_download(good_id).expect("get good");
    assert_eq!(good.state, DownloadState::Completed);
    assert_eq!(
        compute_sha256_file(&Path::new(&good.save_dir).join(&good.filename)).expect("sha"),
        good_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn concurrent_start_queue_promotions_never_breach_max_concurrent_or_double_spawn() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = Arc::new(make_engine(&tmp));

    engine
        .upsert_queue(QueueConfig {
            id: "strict".to_string(),
            name: "Strict Queue".to_string(),
            max_concurrent: 2,
            max_retries: 2,
            speed_limit_bps: Some(1_200_000),
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::None,
            post_action_grace_secs: 0,
            running: false,
        })
        .expect("upsert strict");

    let size: u64 = 512 * 1024;
    let hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);
    let mut ids = Vec::new();
    for i in 0..6 {
        let mut p = AddDownloadParams::new(server.url(&format!("/range/{size}")));
        p.queue_id = "strict".to_string();
        p.start_mode = StartMode::Queue;
        p.filename_override = Some(format!("strict_{i}.bin"));
        ids.push(engine.add_download(p).expect("enqueue").id);
    }

    // Hammer `start_queue` concurrently across 6 tasks while the scheduler loop is also ticking.
    let mut handles = Vec::new();
    for _ in 0..6 {
        let eng = engine.clone();
        handles.push(tokio::spawn(async move {
            eng.start_queue("strict").await.expect("start_queue")
        }));
    }

    let mut all_started = Vec::new();
    for h in handles {
        all_started.extend(h.await.expect("join"));
    }

    let unique_started: HashSet<_> = all_started.iter().copied().collect();
    assert_eq!(
        unique_started.len(),
        all_started.len(),
        "concurrent start_queue double-spawned an item: {all_started:?}"
    );
    assert!(
        all_started.len() <= 2,
        "concurrent start_queue exceeded max_concurrent=2: started={}",
        all_started.len()
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let active = engine.active_count_in_queue("strict");
        assert!(active <= 2, "active={active} exceeded max_concurrent=2");
        if ids
            .iter()
            .all(|id| engine.get_download(*id).expect("get").state == DownloadState::Completed)
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "queue timed out");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    for id in ids {
        let item = engine.get_download(id).expect("item");
        assert_eq!(
            compute_sha256_file(&Path::new(&item.save_dir).join(&item.filename)).expect("sha"),
            hash
        );
    }

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn resume_existing_preserves_and_resumes_existing_zingpart() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);
    let save_dir = tmp.path().join("downloads");

    // Case 1: Pre-existing standalone `.zingpart` containing the first 256 KiB of a 1 MiB file.
    let size: u64 = 1024 * 1024;
    let prefix_len: u64 = 256 * 1024;
    let seed = 0xDEAD_BEEF_1337_C0DE;
    let expected_hash = expected_sha256(seed, size);

    let final_path = save_dir.join("existing_part.bin");
    let part_path = part_path_for(&final_path);
    let mut prefix = vec![0u8; prefix_len as usize];
    fill_deterministic(seed, 0, &mut prefix);
    std::fs::write(&part_path, &prefix).expect("write existing .zingpart");

    {
        server
            .stats
            .recorded_range_starts
            .lock()
            .expect("lock")
            .clear();
    }

    let mut params = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    params.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    params.filename_override = Some("existing_part.bin".to_string());
    params.conflict_policy = ConflictPolicy::ResumeExisting;
    params.max_connections = Some(2);

    let added = engine.add_download(params).expect("add resume existing");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("wait terminal");

    assert_eq!(done.state, DownloadState::Completed);
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha256"),
        expected_hash
    );

    let starts = server
        .stats
        .recorded_range_starts
        .lock()
        .expect("lock")
        .clone();
    assert!(!starts.is_empty(), "expected range requests for remaining bytes");
    let canary_mid_start = prefix_len / 2 - 32;
    let canary_tail_start = prefix_len.saturating_sub(64);
    assert!(
        starts
            .iter()
            .filter(|&&s| s != 0 && s != canary_mid_start && s != canary_tail_start)
            .all(|&s| s >= prefix_len),
        "ResumeExisting re-downloaded bulk bytes below preserved prefix {prefix_len}: starts={starts:?}"
    );

    // Case 2: Paused download in SQLite + new download targeting same filename with ResumeExisting.
    let size2: u64 = 4 * 1024 * 1024;
    let hash2 = expected_sha256(seed, size2);
    let mut p1 = AddDownloadParams::new(server.url(&format!("/range/{size2}")));
    p1.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p1.filename_override = Some("db_resumed.bin".to_string());
    p1.max_connections = Some(2);
    p1.speed_limit_bps = Some(600 * 1024);

    let d1 = engine.add_download(p1).expect("add d1");
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        if engine.get_download(d1.id).expect("get").downloaded_bytes >= 256 * 1024 {
            break;
        }
    }
    engine.pause(d1.id).await.expect("pause d1");
    let paused = engine.get_download(d1.id).expect("paused d1");
    assert!(paused.downloaded_bytes >= 256 * 1024);
    let paused_segs = engine.get_segments(d1.id).expect("d1 segments");
    let expected_resume_offsets: HashSet<u64> = paused_segs
        .iter()
        .filter(|s| s.downloaded_bytes < s.end_byte - s.start_byte)
        .map(|s| s.start_byte + s.downloaded_bytes)
        .collect();
    assert!(
        paused_segs.iter().any(|s| s.downloaded_bytes > 0),
        "expected at least one segment with persisted progress before ResumeExisting"
    );

    {
        server
            .stats
            .recorded_range_starts
            .lock()
            .expect("lock")
            .clear();
    }

    let mut p2 = AddDownloadParams::new(server.url(&format!("/range/{size2}")));
    p2.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p2.filename_override = Some("db_resumed.bin".to_string());
    p2.conflict_policy = ConflictPolicy::ResumeExisting;
    p2.max_connections = Some(2);

    let d2 = engine.add_download(p2).expect("add d2 resume existing");
    let done2 = engine
        .wait_for_terminal(d2.id, Duration::from_secs(15))
        .await
        .expect("wait d2");
    assert_eq!(done2.state, DownloadState::Completed);
    assert_eq!(
        compute_sha256_file(&save_dir.join("db_resumed.bin")).expect("sha2"),
        hash2
    );

    let starts2 = server
        .stats
        .recorded_range_starts
        .lock()
        .expect("lock")
        .clone();
    assert!(
        expected_resume_offsets.iter().all(|off| starts2.contains(off)),
        "DB-backed ResumeExisting did not resume from persisted offsets: expected={expected_resume_offsets:?}, actual={starts2:?}"
    );
    // Confirm the already-downloaded segment did NOT restart from its original start_byte.
    for seg in &paused_segs {
        if seg.downloaded_bytes > 0 {
            assert!(
                !starts2.contains(&seg.start_byte),
                "DB-backed ResumeExisting restarted segment {} from start_byte {} despite {} persisted bytes: starts={starts2:?}",
                seg.index,
                seg.start_byte,
                seg.downloaded_bytes
            );
        }
    }

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn concurrent_identical_filename_downloads_do_not_overwrite_each_other() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);
    let save_dir = tmp.path().join("downloads");

    // AutoRename: 6 concurrent downloads targeting the exact same filename with distinct payload sizes.
    let sizes: Vec<u64> = (0..6).map(|i| 128 * 1024 + (i as u64) * 8192).collect();
    let mut ids_and_hashes = Vec::new();
    for &sz in &sizes {
        let mut p = AddDownloadParams::new(server.url(&format!("/range/{sz}")));
        p.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
        p.filename_override = Some("collision.bin".to_string());
        p.conflict_policy = ConflictPolicy::AutoRename;
        p.max_connections = Some(2);
        let added = engine.add_download(p).expect("add collision");
        ids_and_hashes.push((added.id, expected_sha256(0xDEAD_BEEF_1337_C0DE, sz)));
    }

    let mut final_names = HashSet::new();
    for (id, expected_hash) in ids_and_hashes {
        let done = engine
            .wait_for_terminal(id, Duration::from_secs(15))
            .await
            .expect("wait terminal");
        assert_eq!(done.state, DownloadState::Completed);
        assert!(
            final_names.insert(done.filename.clone()),
            "duplicate final filename produced: {}",
            done.filename
        );
        let path = Path::new(&done.save_dir).join(&done.filename);
        assert!(path.exists());
        assert_eq!(compute_sha256_file(&path).expect("sha"), expected_hash);
    }
    assert_eq!(final_names.len(), 6);

    // Prompt: 4 concurrent downloads targeting identical filename -> exactly 1 succeeds, 3 get FileConflict.
    let mut prompt_ids = Vec::new();
    for _ in 0..4 {
        let mut p = AddDownloadParams::new(server.url("/range/131072"));
        p.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
        p.filename_override = Some("prompt_race.bin".to_string());
        p.conflict_policy = ConflictPolicy::Prompt;
        prompt_ids.push(engine.add_download(p).expect("add prompt").id);
    }

    let mut completed = 0usize;
    let mut conflicts = 0usize;
    for id in prompt_ids {
        let done = engine
            .wait_for_terminal(id, Duration::from_secs(15))
            .await
            .expect("wait prompt");
        match done.state {
            DownloadState::Completed => completed += 1,
            DownloadState::Error => {
                assert_eq!(done.error.expect("err").code, ErrorCode::FileConflict);
                conflicts += 1;
            }
            other => panic!("unexpected state {other:?}"),
        }
    }
    assert_eq!(completed, 1, "expected exactly 1 winner under Prompt");
    assert_eq!(conflicts, 3, "expected 3 FileConflict errors under Prompt");

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn shared_queue_speed_cap_enforces_total_cap_and_survives_clearing_item_limit() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    let queue_cfg = QueueConfig {
        id: "throttled-q".to_string(),
        name: "Throttled Queue".to_string(),
        max_concurrent: 4,
        max_retries: 2,
        speed_limit_bps: Some(400 * 1024),
        schedule: ScheduleConfig::default(),
        post_action: PostQueueAction::None,
        post_action_grace_secs: 0,
        running: false,
    };
    engine.upsert_queue(queue_cfg.clone()).expect("upsert queue");

    let size: u64 = 2 * 1024 * 1024;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);

    // Start two concurrent downloads via StartMode::Now in the capped queue, initially with per-item caps.
    let mut pa = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    pa.queue_id = "throttled-q".to_string();
    pa.start_mode = StartMode::Now;
    pa.filename_override = Some("qcap_a.bin".to_string());
    pa.speed_limit_bps = Some(1_000_000);

    let mut pb = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    pb.queue_id = "throttled-q".to_string();
    pb.start_mode = StartMode::Now;
    pb.filename_override = Some("qcap_b.bin".to_string());
    pb.speed_limit_bps = Some(1_000_000);

    let da = engine.add_download(pa).expect("add a");
    let db = engine.add_download(pb).expect("add b");

    // Clear per-item limits on both downloads: the shared 400 KiB/s queue cap MUST remain in effect!
    engine
        .set_download_speed_limit(da.id, None)
        .expect("clear a item cap");
    engine
        .set_download_speed_limit(db.id, None)
        .expect("clear b item cap");

    tokio::time::sleep(Duration::from_millis(900)).await;
    let sum_a = engine.get_download(da.id).expect("a");
    let sum_b = engine.get_download(db.id).expect("b");
    let combined = sum_a.downloaded_bytes + sum_b.downloaded_bytes;

    // 400 KiB/s * 0.9s = 360 KiB + small initial burst (~16 KiB) + one in-flight slab (~256 KiB per worker).
    // If the queue cap were not shared or had been wiped by clearing item limits, 2 x 2 MiB on loopback
    // would complete (4 MiB) in <50ms!
    assert!(
        combined < 1_500 * 1024,
        "shared 400 KiB/s queue cap was breached after clearing item limits: combined={combined} bytes"
    );
    assert_ne!(sum_a.state, DownloadState::Completed);
    assert_ne!(sum_b.state, DownloadState::Completed);

    // Update the queue cap live via `upsert_queue` to unlimited -> both should complete rapidly.
    let mut uncapped = queue_cfg;
    uncapped.speed_limit_bps = None;
    let lifted_at = Instant::now();
    engine.upsert_queue(uncapped).expect("lift queue cap live");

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
    assert!(
        lifted_at.elapsed() < Duration::from_secs(4),
        "live queue cap lift took too long: {:?}",
        lifted_at.elapsed()
    );
    assert_eq!(
        compute_sha256_file(&Path::new(&done_a.save_dir).join(&done_a.filename)).expect("sha a"),
        expected_hash
    );
    assert_eq!(
        compute_sha256_file(&Path::new(&done_b.save_dir).join(&done_b.filename)).expect("sha b"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn mismatched_206_content_range_errors_instead_of_corrupting() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    let size: u64 = 1024 * 1024;
    let mut params = AddDownloadParams::new(server.url(&format!("/bad-content-range/{size}")));
    params.filename_override = Some("corrupt_guard.bin".to_string());
    params.max_connections = Some(2);

    let added = engine.add_download(params).expect("add bad cr");
    let failed = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("wait terminal");

    assert_eq!(failed.state, DownloadState::Error);
    let err = failed.error.expect("error info");
    assert_eq!(err.code, ErrorCode::RemoteFileChanged);
    assert!(
        !Path::new(&failed.save_dir).join(&failed.filename).exists(),
        "corrupted final file must never be exposed"
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn head_accept_ranges_bytes_with_get_200_ok_falls_back_cleanly() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    let size: u64 = 1_500_000;
    let expected_hash = expected_sha256(0x2468_ACE0_1357_9BDF, size);

    let mut params = AddDownloadParams::new(server.url(&format!("/lying-range/{size}")));
    params.max_connections = Some(4);

    let added = engine.add_download(params).expect("add lying range");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("wait terminal");

    assert_eq!(done.state, DownloadState::Completed);
    assert!(!done.resumable);
    assert_eq!(done.downloaded_bytes, size);
    assert_eq!(
        compute_sha256_file(&Path::new(&done.save_dir).join(&done.filename)).expect("sha"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn max_connections_1_pause_and_resume_resumes_from_persisted_offset() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    let size: u64 = 4 * 1024 * 1024;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);

    let mut params = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    params.max_connections = Some(1);
    params.speed_limit_bps = Some(700 * 1024);
    params.filename_override = Some("single_conn_resume.bin".to_string());

    let added = engine.add_download(params).expect("add 1-conn");
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(30)).await;
        if engine
            .get_download(added.id)
            .expect("get")
            .downloaded_bytes
            >= 300 * 1024
        {
            break;
        }
    }

    engine.pause(added.id).await.expect("pause");
    let paused = engine.get_download(added.id).expect("paused");
    assert_eq!(paused.state, DownloadState::Paused);
    assert!(paused.downloaded_bytes >= 300 * 1024 && paused.downloaded_bytes < size);

    let segs = engine.get_segments(added.id).expect("segments");
    assert_eq!(segs.len(), 1);
    assert_eq!(segs[0].downloaded_bytes, paused.downloaded_bytes);

    {
        server
            .stats
            .recorded_range_starts
            .lock()
            .expect("lock")
            .clear();
    }

    engine
        .set_download_speed_limit(added.id, None)
        .expect("clear limit");
    engine.resume(added.id).expect("resume");

    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("wait terminal");
    assert_eq!(done.state, DownloadState::Completed);

    let resume_starts = server
        .stats
        .recorded_range_starts
        .lock()
        .expect("lock")
        .clone();
    assert_eq!(
        resume_starts,
        vec![paused.downloaded_bytes],
        "1-connection resume must request Range starting at persisted offset"
    );
    assert_eq!(
        compute_sha256_file(&Path::new(&done.save_dir).join(&done.filename)).expect("sha"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn unknown_size_resume_does_not_fabricate_empty_completed_download() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let size: u64 = 512 * 1024;
    let expected_hash = expected_sha256(0xFACE_B00C_1234_5678, size);

    let engine = DownloadEngine::new(EngineConfig::new(db_path.clone(), save_dir.clone()))
        .expect("engine");

    // Seed a paused download record with `total_bytes = None`, `downloaded_bytes = 65536`, and an
    // existing `.zingpart` to simulate resuming an unknown-size transfer.
    let mut p = AddDownloadParams::new(server.url(&format!("/unknown-size/{size}")));
    p.start_mode = StartMode::Paused;
    p.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p.filename_override = Some("unknown_len.bin".to_string());
    let added = engine.add_download(p).expect("add paused");

    let part_path = part_path_for(&save_dir.join("unknown_len.bin"));
    std::fs::write(&part_path, vec![0xAAu8; 65_536]).expect("write stale part");
    let db = StateDb::open_with_save_dir(&db_path, &save_dir).expect("open db");
    let mut rec = db
        .load_download(added.id)
        .expect("load")
        .expect("exists");
    rec.summary.downloaded_bytes = 65_536;
    rec.summary.total_bytes = None;
    rec.part_path = part_path.to_string_lossy().into_owned();
    db.upsert_download(&rec).expect("upsert");

    engine.resume(added.id).expect("resume unknown size");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("wait terminal");

    assert_eq!(done.state, DownloadState::Completed);
    assert_eq!(done.downloaded_bytes, size);
    let final_path = save_dir.join("unknown_len.bin");
    assert_eq!(std::fs::metadata(&final_path).expect("meta").len(), size);
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn resuming_with_more_segments_than_max_connections_completes_every_byte_range() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let size: u64 = 3 * 1024 * 1024;
    let seed = 0xDEAD_BEEF_1337_C0DE;
    let expected_hash = expected_sha256(seed, size);

    let engine = DownloadEngine::new(EngineConfig::new(db_path.clone(), save_dir.clone()))
        .expect("engine");

    // Create a paused download with `max_connections = 2`, but 6 incomplete persisted segments
    // (as happens after work-stealing or lowering `max_connections` before resume).
    let mut p = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    p.start_mode = StartMode::Paused;
    p.max_connections = Some(2);
    p.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p.filename_override = Some("many_segs.bin".to_string());
    let added = engine.add_download(p).expect("add paused");

    let part_path = part_path_for(&save_dir.join("many_segs.bin"));
    let seg_len = size / 6;
    let prefilled_per_seg: u64 = 64 * 1024;
    let mut part_bytes = vec![0u8; size as usize];
    let mut spans = Vec::new();
    for i in 0..6u32 {
        let start = u64::from(i) * seg_len;
        let end = if i == 5 { size } else { start + seg_len };
        fill_deterministic(
            seed,
            start,
            &mut part_bytes[start as usize..(start + prefilled_per_seg) as usize],
        );
        spans.push(SegmentSpan {
            index: i,
            start_byte: start,
            end_byte: end,
            downloaded_bytes: prefilled_per_seg,
            active: false,
        });
    }
    std::fs::write(&part_path, &part_bytes).expect("write part");

    let db = StateDb::open_with_save_dir(&db_path, &save_dir).expect("open db");
    let mut rec = db
        .load_download(added.id)
        .expect("load")
        .expect("exists");
    rec.summary.total_bytes = Some(size);
    rec.summary.downloaded_bytes = prefilled_per_seg * 6;
    rec.summary.resumable = true;
    rec.summary.etag = Some(format!("\"range-{size}\""));
    rec.part_path = part_path.to_string_lossy().into_owned();
    db.upsert_download(&rec).expect("upsert");
    db.checkpoint_segments(added.id, rec.summary.downloaded_bytes, &spans)
        .expect("checkpoint 6 spans");

    engine.resume(added.id).expect("resume 6 segments on 2 workers");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(20))
        .await
        .expect("wait terminal");

    assert_eq!(done.state, DownloadState::Completed);
    assert_eq!(done.downloaded_bytes, size);

    // Completed downloads prune their persisted `segments` rows in the same transaction.
    let final_spans = engine.get_segments(added.id).expect("final spans");
    assert!(
        final_spans.is_empty(),
        "completed download segments must be pruned, got {final_spans:?}"
    );
    assert_eq!(
        compute_sha256_file(&save_dir.join("many_segs.bin")).expect("sha"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn p0_3_orphan_part_weak_etag_content_range_overwrite_and_unknown_size_guards() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    // 1. Orphan sparse-zero `.zingpart` under `ResumeExisting` must be rejected by canary check
    //    and re-downloaded cleanly from byte 0 without leaving zeros in final file.
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let orphan_size: u64 = 512 * 1024;
    let expected_orphan_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, orphan_size);
    let orphan_final = save_dir.join("orphan_zero.bin");
    let orphan_part = part_path_for(&orphan_final);
    std::fs::write(&orphan_part, vec![0u8; 128 * 1024]).expect("write zero orphan part");

    let engine =
        DownloadEngine::new(EngineConfig::new(db_path.clone(), save_dir.clone())).expect("engine");
    let mut p_orphan =
        AddDownloadParams::new(server.url(&format!("/range/{orphan_size}")));
    p_orphan.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_orphan.filename_override = Some("orphan_zero.bin".to_string());
    p_orphan.conflict_policy = ConflictPolicy::ResumeExisting;
    let added_orphan = engine.add_download(p_orphan).expect("add orphan");
    let done_orphan = engine
        .wait_for_terminal(added_orphan.id, Duration::from_secs(15))
        .await
        .expect("wait orphan");
    assert_eq!(done_orphan.state, DownloadState::Completed, "err={:?}", done_orphan.error);
    assert_eq!(
        compute_sha256_file(&orphan_final).expect("orphan sha"),
        expected_orphan_hash
    );

    // 2. Weak ETag `W/"weak-1"` must NOT be sent in `If-Range`, and resume still succeeds.
    let weak_payload: Vec<u8> = (0..(256 * 1024u32))
        .map(|i| (i.wrapping_mul(29) ^ (i >> 8)) as u8)
        .collect();
    let weak_hash = {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(&weak_payload))
    };
    let saw_weak_if_range = Arc::new(AtomicBool::new(false));
    let saw_weak_srv = Arc::clone(&saw_weak_if_range);
    let weak_data = Arc::new(weak_payload);
    let weak_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind weak");
    let weak_addr = weak_listener.local_addr().expect("addr");
    let weak_data_srv = Arc::clone(&weak_data);
    let weak_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = weak_listener.accept().await {
            let data = Arc::clone(&weak_data_srv);
            let saw_weak = Arc::clone(&saw_weak_srv);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let method = req_line.split_whitespace().next().unwrap_or("");
                let mut range_hdr = None;
                let mut if_range_hdr = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    let trimmed = line.trim();
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.eq_ignore_ascii_case("Range") {
                            range_hdr = Some(v.trim().to_string());
                        } else if k.eq_ignore_ascii_case("If-Range") {
                            if_range_hdr = Some(v.trim().to_string());
                        }
                    }
                }
                if let Some(ir) = if_range_hdr
                    && (ir.starts_with("W/") || ir.starts_with("w/"))
                {
                    saw_weak.store(true, Ordering::Release);
                    // Per RFC 9110 §13.1.5, weak ETag in If-Range must fail conditional range and return 200 OK.
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: W/\"weak-1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        data.len()
                    );
                    let _ = w.write_all(hdr.as_bytes()).await;
                    if method != "HEAD" {
                        let _ = w.write_all(&data).await;
                    }
                    return;
                }
                if let Some(rg) = range_hdr
                    && let Some(spec) = rg.strip_prefix("bytes=")
                    && let Some((s_str, e_str)) = spec.split_once('-')
                    && let Ok(start) = s_str.parse::<usize>()
                {
                    let end = e_str
                        .parse::<usize>()
                        .unwrap_or(data.len() - 1)
                        .min(data.len() - 1);
                    let slice = &data[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nETag: W/\"weak-1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = w.write_all(hdr.as_bytes()).await;
                    if method != "HEAD" {
                        let _ = w.write_all(slice).await;
                    }
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: W/\"weak-1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = w.write_all(hdr.as_bytes()).await;
                if method != "HEAD" {
                    let _ = w.write_all(&data).await;
                }
            });
        }
    });

    // Seed a paused download with weak ETag + valid prefix in .zingpart, then resume it.
    let mut p_weak = AddDownloadParams::new(format!("http://{weak_addr}/weak.bin"));
    p_weak.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_weak.filename_override = Some("weak.bin".to_string());
    p_weak.start_mode = StartMode::Paused;
    let weak_added = engine.add_download(p_weak).expect("add paused weak");
    let weak_final = save_dir.join("weak.bin");
    let weak_part = part_path_for(&weak_final);
    let mut weak_part_bytes = vec![0u8; weak_data.len()];
    weak_part_bytes[..65_536].copy_from_slice(&weak_data[..65_536]);
    std::fs::write(&weak_part, &weak_part_bytes).expect("write weak part");
    let db = StateDb::open_with_save_dir(&db_path, &save_dir).expect("open db");
    let mut weak_rec = db.load_download(weak_added.id).unwrap().unwrap();
    weak_rec.summary.total_bytes = Some(weak_data.len() as u64);
    weak_rec.summary.downloaded_bytes = 65_536;
    weak_rec.summary.resumable = true;
    weak_rec.summary.etag = Some("W/\"weak-1\"".to_string());
    weak_rec.part_path = weak_part.to_string_lossy().into_owned();
    db.upsert_download(&weak_rec).unwrap();
    db.checkpoint_segments(
        weak_added.id,
        65_536,
        &[SegmentSpan {
            index: 0,
            start_byte: 0,
            end_byte: weak_data.len() as u64,
            downloaded_bytes: 65_536,
            active: false,
        }],
    )
    .unwrap();

    engine.resume(weak_added.id).expect("resume weak");
    let weak_done = engine
        .wait_for_terminal(weak_added.id, Duration::from_secs(15))
        .await
        .expect("wait weak");
    assert_eq!(weak_done.state, DownloadState::Completed, "err={:?}", weak_done.error);
    assert!(
        !saw_weak_if_range.load(Ordering::Acquire),
        "weak ETag W/\"...\" must never be sent in If-Range header"
    );
    assert_eq!(compute_sha256_file(&weak_final).expect("weak sha"), weak_hash);
    weak_srv.abort();

    // 3. `ConflictPolicy::Overwrite` targeting an active/paused download's `part_path` must fail with
    //    `FileConflict` and NOT truncate the paused download's `.zingpart`.
    let mut p_paused = AddDownloadParams::new(server.url(&format!("/range/{orphan_size}")));
    p_paused.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_paused.filename_override = Some("paused_owned.bin".to_string());
    p_paused.start_mode = StartMode::Paused;
    let paused_owned = engine.add_download(p_paused).expect("add paused owned");
    let paused_part = part_path_for(&save_dir.join("paused_owned.bin"));
    std::fs::write(&paused_part, vec![0xABu8; 4096]).expect("write paused part");
    let mut owned_rec = db.load_download(paused_owned.id).unwrap().unwrap();
    owned_rec.part_path = paused_part.to_string_lossy().into_owned();
    db.upsert_download(&owned_rec).unwrap();

    let mut p_overwrite = AddDownloadParams::new(server.url(&format!("/range/{orphan_size}")));
    p_overwrite.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_overwrite.filename_override = Some("paused_owned.bin".to_string());
    p_overwrite.conflict_policy = ConflictPolicy::Overwrite;
    let ow_added = engine.add_download(p_overwrite).expect("add overwrite");
    let ow_done = engine
        .wait_for_terminal(ow_added.id, Duration::from_secs(10))
        .await
        .expect("wait ow");
    assert_eq!(ow_done.state, DownloadState::Error);
    assert_eq!(
        ow_done.error.as_ref().map(|e| e.code),
        Some(ErrorCode::FileConflict)
    );
    assert_eq!(
        std::fs::read(&paused_part).expect("paused part preserved"),
        vec![0xABu8; 4096]
    );

    // 4. Unknown-size (`total_bytes = None`) resume with a shorter server response must truncate stale tail bytes,
    //    and Content-Range exceeding requested `req_end` must error cleanly.
    let bad_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind bad");
    let bad_addr = bad_listener.local_addr().expect("addr");
    let bad_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = bad_listener.accept().await {
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("/");
                let mut has_range = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("range:") {
                        has_range = true;
                    }
                }
                if path == "/short-unknown" {
                    let _ = w
                        .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                        .await;
                    if method != "HEAD" {
                        let _ = w.write_all(&vec![0x5Eu8; 1024]).await;
                    }
                    return;
                }
                if has_range && method != "HEAD" {
                    // Claim end_inclusive way beyond requested end!
                    let body = vec![0x33u8; 1000];
                    let hdr = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-999999/1000\r\nContent-Length: 1000\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n";
                    let _ = w.write_all(hdr.as_bytes()).await;
                    let _ = w.write_all(&body).await;
                } else {
                    let hdr = "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n";
                    let _ = w.write_all(hdr.as_bytes()).await;
                    if method != "HEAD" {
                        let _ = w.write_all(&vec![0x33u8; 1000]).await;
                    }
                }
            });
        }
    });

    let mut p_unknown_short =
        AddDownloadParams::new(format!("http://{bad_addr}/short-unknown"));
    p_unknown_short.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_unknown_short.filename_override = Some("unknown_short.bin".to_string());
    p_unknown_short.start_mode = StartMode::Paused;
    let short_added = engine.add_download(p_unknown_short).expect("add unknown short");
    let short_final = save_dir.join("unknown_short.bin");
    let short_part = part_path_for(&short_final);
    std::fs::write(&short_part, vec![0xCCu8; 16_384]).expect("write longer stale part");
    let mut short_rec = db.load_download(short_added.id).unwrap().unwrap();
    short_rec.summary.downloaded_bytes = 16_384;
    short_rec.summary.total_bytes = None;
    short_rec.part_path = short_part.to_string_lossy().into_owned();
    db.upsert_download(&short_rec).unwrap();
    engine.resume(short_added.id).expect("resume short");
    let short_done = engine
        .wait_for_terminal(short_added.id, Duration::from_secs(10))
        .await
        .expect("wait short");
    assert_eq!(short_done.state, DownloadState::Completed);
    assert_eq!(std::fs::read(&short_final).expect("read short"), vec![0x5Eu8; 1024]);

    let mut p_cr_overflow = AddDownloadParams::new(format!("http://{bad_addr}/cr-overflow"));
    p_cr_overflow.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_cr_overflow.filename_override = Some("cr_overflow.bin".to_string());
    let cr_added = engine.add_download(p_cr_overflow).expect("add cr overflow");
    let cr_done = engine
        .wait_for_terminal(cr_added.id, Duration::from_secs(10))
        .await
        .expect("wait cr overflow");
    assert_eq!(cr_done.state, DownloadState::Error);

    bad_srv.abort();
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn p1_4_sql_filtered_download_list_and_like_escape_and_cursor_pagination() {
    use zing_ipc::CategoryKind;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);
    let save_dir = tmp.path().join("downloads");

    for (name, cat, q, eph) in [
        ("alpha_100%_report.pdf", CategoryKind::Documents, "main", false),
        ("beta_other_file.zip", CategoryKind::Compressed, "main", false),
        ("alpha_200%_secret.pdf", CategoryKind::Documents, "main", true),
    ] {
        let mut p = AddDownloadParams::new(format!("https://example.invalid/{name}"));
        p.filename_override = Some(name.to_string());
        p.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
        p.category_override = Some(cat);
        p.queue_id = q.to_string();
        p.start_mode = StartMode::Paused;
        p.ephemeral_session = eph;
        engine.add_download(p).expect("add paused item");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Search for literal "100%" MUST NOT match "200%" (tests SQL LIKE escaping!)
    let (matched, cursor) = engine
        .list_downloads_filtered_async(zing_core::engine::ListDownloadsQuery {
            filter_state: Some(DownloadState::Paused),
            category: Some(CategoryKind::Documents),
            queue_id: Some("main".to_string()),
            search: Some("100%".to_string()),
            cursor: None,
            limit: Some(10),
        })
        .await
        .expect("filtered query");
    assert!(cursor.is_none());
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].filename, "alpha_100%_report.pdf");

    // Cursor pagination page 1 (limit 2) + page 2 (remaining 1) across persistent + ephemeral rows
    let (page1, cur1) = engine
        .list_downloads_filtered_async(zing_core::engine::ListDownloadsQuery {
            filter_state: Some(DownloadState::Paused),
            category: None,
            queue_id: None,
            search: None,
            cursor: None,
            limit: Some(2),
        })
        .await
        .expect("page 1");
    assert_eq!(page1.len(), 2);
    let cur1_uuid = uuid::Uuid::parse_str(cur1.as_deref().expect("next cursor")).unwrap();
    let (page2, cur2) = engine
        .list_downloads_filtered_async(zing_core::engine::ListDownloadsQuery {
            filter_state: Some(DownloadState::Paused),
            category: None,
            queue_id: None,
            search: None,
            cursor: Some(cur1_uuid),
            limit: Some(2),
        })
        .await
        .expect("page 2");
    assert_eq!(page2.len(), 1);
    assert!(cur2.is_none());

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn sendgb_style_open_ended_206_segmented_and_resume_succeeds() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let size: u64 = 4 * 1024 * 1024;
    let seed: u64 = 0x5EED_6B00_CAFE_BABE;
    let expected_hash = expected_sha256(seed, size);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let method = req_line.split_whitespace().next().unwrap_or("");
                let mut range_start = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("range")
                        && let Some(spec) = v.trim().strip_prefix("bytes=")
                        && let Some((s, _)) = spec.split_once('-')
                        && let Ok(start) = s.trim().parse::<u64>()
                    {
                        range_start = Some(start.min(size.saturating_sub(1)));
                    }
                }

                if method == "HEAD" {
                    let hdr = "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 19\r\nConnection: close\r\n\r\nMethod Not Allowed\n";
                    let _ = w.write_all(hdr.as_bytes()).await;
                    return;
                }

                if let Some(start) = range_start {
                    let len = size - start;
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\nContent-Range: bytes {start}-{}/{size}\r\nConnection: close\r\n\r\n",
                        size - 1
                    );
                    if w.write_all(hdr.as_bytes()).await.is_err() {
                        return;
                    }
                    let mut pos = start;
                    let mut buf = vec![0u8; 32 * 1024];
                    while pos < size {
                        let n = ((size - pos) as usize).min(buf.len());
                        for (i, b) in buf[..n].iter_mut().enumerate() {
                            let idx = pos + i as u64;
                            *b = ((idx.wrapping_mul(31) ^ seed) & 0xFF) as u8;
                        }
                        if w.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        pos += n as u64;
                    }
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
                    );
                    if w.write_all(hdr.as_bytes()).await.is_err() {
                        return;
                    }
                    let mut pos = 0u64;
                    let mut buf = vec![0u8; 32 * 1024];
                    while pos < size {
                        let n = ((size - pos) as usize).min(buf.len());
                        for (i, b) in buf[..n].iter_mut().enumerate() {
                            let idx = pos + i as u64;
                            *b = ((idx.wrapping_mul(31) ^ seed) & 0xFF) as u8;
                        }
                        if w.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        pos += n as u64;
                    }
                }
            });
        }
    });

    // Compute exact expected hash matching the deterministic byte generator above.
    let expected_hash = {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        let mut pos = 0u64;
        let mut buf = vec![0u8; 32 * 1024];
        while pos < size {
            let n = ((size - pos) as usize).min(buf.len());
            for (i, b) in buf[..n].iter_mut().enumerate() {
                let idx = pos + i as u64;
                *b = ((idx.wrapping_mul(31) ^ seed) & 0xFF) as u8;
            }
            h.update(&buf[..n]);
            pos += n as u64;
        }
        let _ = expected_hash;
        hex::encode(h.finalize())
    };

    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    // 1. Fresh 8-connection segmented transfer against open-ended 206 server
    let mut p1 = AddDownloadParams::new(format!("http://{addr}/stream-resumable"));
    p1.filename_override = Some("sendgb_open_ended.zip".to_string());
    p1.max_connections = Some(8);
    let added1 = engine.add_download(p1).expect("add 1");
    let done1 = engine
        .wait_for_terminal(added1.id, Duration::from_secs(15))
        .await
        .expect("wait 1");
    assert_eq!(done1.state, DownloadState::Completed);
    assert!(done1.resumable);
    assert_eq!(done1.downloaded_bytes, size);
    assert_eq!(
        compute_sha256_file(&Path::new(&done1.save_dir).join(&done1.filename)).expect("sha 1"),
        expected_hash
    );

    // 2. Pause + resume (with canary integrity check, no ETag/Last-Modified) on open-ended 206 server
    let mut p2 = AddDownloadParams::new(format!("http://{addr}/stream-resumable"));
    p2.filename_override = Some("sendgb_resume.zip".to_string());
    p2.max_connections = Some(8);
    let added2 = engine.add_download(p2).expect("add 2");
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let cur = engine.get_download(added2.id).expect("get 2");
        if cur.downloaded_bytes >= 256 * 1024 || cur.state == DownloadState::Completed {
            break;
        }
    }
    let _ = engine.pause(added2.id).await;
    if engine.get_download(added2.id).expect("state").state == DownloadState::Paused {
        engine.resume(added2.id).expect("resume 2");
    }
    let done2 = engine
        .wait_for_terminal(added2.id, Duration::from_secs(15))
        .await
        .expect("wait 2");
    assert_eq!(done2.state, DownloadState::Completed);
    assert_eq!(done2.downloaded_bytes, size);
    assert_eq!(
        compute_sha256_file(&Path::new(&done2.save_dir).join(&done2.filename)).expect("sha 2"),
        expected_hash
    );

    srv.abort();
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn head_accept_ranges_206_missing_content_range_falls_back_cleanly() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let size: u64 = 2_500_000;
    let seed: u64 = 0xABCD_EF01_2345_6789;
    let payload: Vec<u8> = (0..size)
        .map(|i| ((i.wrapping_mul(17) ^ seed) & 0xFF) as u8)
        .collect();
    let expected_hash = {
        use sha2::{Digest, Sha256};
        hex::encode(Sha256::digest(&payload))
    };
    let payload_arc = std::sync::Arc::new(payload);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let body = payload_arc.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let method = req_line.split_whitespace().next().unwrap_or("");
                let mut has_range = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("range:") {
                        has_range = true;
                    }
                }
                if method == "HEAD" {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = w.write_all(hdr.as_bytes()).await;
                } else if has_range {
                    // Misbehaving server: returns 206 WITHOUT Content-Range header
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
                    );
                    if w.write_all(hdr.as_bytes()).await.is_ok() {
                        let _ = w.write_all(&body).await;
                    }
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n"
                    );
                    if w.write_all(hdr.as_bytes()).await.is_ok() {
                        let _ = w.write_all(&body).await;
                    }
                }
            });
        }
    });

    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);

    let mut params = AddDownloadParams::new(format!("http://{addr}/missing-cr.bin"));
    params.max_connections = Some(4);
    let added = engine.add_download(params).expect("add");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("wait");

    assert_eq!(done.state, DownloadState::Completed);
    assert!(!done.resumable);
    assert_eq!(done.downloaded_bytes, size);
    assert_eq!(
        compute_sha256_file(&Path::new(&done.save_dir).join(&done.filename)).expect("sha"),
        expected_hash
    );

    srv.abort();
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn cross_origin_refresh_and_canary_strip_sensitive_headers_and_host_cookies() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let payload: Vec<u8> = (0..(256 * 1024))
        .map(|i| ((i * 31 + 7) % 251) as u8)
        .collect();
    let tmp = TempDir::new().expect("tmp");
    let expected_path = tmp.path().join("expected_mirror.bin");
    std::fs::write(&expected_path, &payload).expect("write expected");
    let expected_hash = compute_sha256_file(&expected_path).expect("expected sha");
    let data = Arc::new(payload);

    let leaked_headers = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let listener_b = TcpListener::bind("127.0.0.1:0").await.expect("bind B");
    let addr_b = listener_b.local_addr().expect("addr B");
    let data_b = Arc::clone(&data);
    let leaked_b = Arc::clone(&leaked_headers);
    let srv_b = tokio::spawn(async move {
        while let Ok((stream, _)) = listener_b.accept().await {
            let data = Arc::clone(&data_b);
            let leaked = Arc::clone(&leaked_b);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let method = req_line.split_whitespace().next().unwrap_or("");
                let mut range_hdr = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                    let trimmed = line.trim();
                    if let Some((k, v)) = trimmed.split_once(':') {
                        let kl = k.to_ascii_lowercase();
                        if kl == "authorization" || kl == "cookie" {
                            if let Ok(mut g) = leaked.lock() {
                                g.push(format!("{kl}: {}", v.trim()));
                            }
                        } else if kl == "range" {
                            range_hdr = Some(v.trim().to_string());
                        }
                    }
                }
                if let Some(rg) = range_hdr
                    && let Some(spec) = rg.strip_prefix("bytes=")
                    && let Some((s_str, e_str)) = spec.split_once('-')
                    && let Ok(start) = s_str.parse::<usize>()
                {
                    let end = e_str
                        .parse::<usize>()
                        .unwrap_or(data.len() - 1)
                        .min(data.len() - 1);
                    let slice = &data[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = w.write_all(hdr.as_bytes()).await;
                    if method != "HEAD" {
                        let _ = w.write_all(slice).await;
                    }
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = w.write_all(hdr.as_bytes()).await;
                if method != "HEAD" {
                    let _ = w.write_all(&data).await;
                }
            });
        }
    });

    let save_dir = tmp.path().join("downloads");
    let db_path = tmp.path().join("state.db");
    let engine = make_engine(&tmp);

    let mut params = AddDownloadParams::new("http://127.0.0.1:9/origin.bin".to_string());
    params.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    params.filename_override = Some("mirror.bin".to_string());
    params.start_mode = StartMode::Paused;
    params.headers
        .insert("Authorization".to_string(), "Bearer old-origin-secret".to_string());
    params.cookies.push(zing_ipc::CookieSpec {
        name: "sid".to_string(),
        value: "host-only-secret".to_string(),
        domain: String::new(),
        path: "/".to_string(),
        secure: false,
        http_only: true,
        host_only: false,
        expires_at_ms: None,
    });
    let added = engine.add_download(params).expect("add paused");

    let final_path = save_dir.join("mirror.bin");
    let part_path = part_path_for(&final_path);
    let mut part_bytes = vec![0u8; data.len()];
    part_bytes[..65_536].copy_from_slice(&data[..65_536]);
    std::fs::write(&part_path, &part_bytes).expect("write part");

    let db = StateDb::open_with_save_dir(&db_path, &save_dir).expect("open db");
    let mut rec = db.load_download(added.id).unwrap().unwrap();
    rec.summary.total_bytes = Some(data.len() as u64);
    rec.summary.downloaded_bytes = 65_536;
    rec.summary.resumable = true;
    rec.part_path = part_path.to_string_lossy().into_owned();
    db.upsert_download(&rec).unwrap();
    db.checkpoint_segments(
        added.id,
        65_536,
        &[SegmentSpan {
            index: 0,
            start_byte: 0,
            end_byte: data.len() as u64,
            downloaded_bytes: 65_536,
            active: false,
        }],
    )
    .unwrap();
    drop(db);

    engine
        .refresh_download_address_with_context_async(
            added.id,
            Some(format!("http://{addr_b}/mirror.bin")),
            None,
            None,
            true,
        )
        .await
        .expect("cross-origin refresh");

    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("wait");
    assert_eq!(done.state, DownloadState::Completed);
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha"),
        expected_hash
    );

    let leaked = leaked_headers.lock().expect("lock").clone();
    assert!(
        leaked.is_empty(),
        "old-origin credentials leaked to new origin: {leaked:?}"
    );

    srv_b.abort();
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn orphan_part_with_valid_head_but_zero_tail_fails_canary_and_truncates_cleanly() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let payload: Vec<u8> = (0..(256 * 1024))
        .map(|i| ((i * 29 + 11) % 251) as u8)
        .collect();
    let tmp = TempDir::new().expect("tmp");
    let expected_path = tmp.path().join("expected_orphan_tail.bin");
    std::fs::write(&expected_path, &payload).expect("write expected");
    let expected_hash = compute_sha256_file(&expected_path).expect("expected sha");
    let data = Arc::new(payload);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let data_srv = Arc::clone(&data);
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let data = Arc::clone(&data_srv);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let method = req_line.split_whitespace().next().unwrap_or("");
                let mut range_hdr = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                    if let Some((k, v)) = line.trim().split_once(':')
                        && k.eq_ignore_ascii_case("range")
                    {
                        range_hdr = Some(v.trim().to_string());
                    }
                }
                if let Some(rg) = range_hdr
                    && let Some(spec) = rg.strip_prefix("bytes=")
                    && let Some((s_str, e_str)) = spec.split_once('-')
                    && let Ok(start) = s_str.parse::<usize>()
                {
                    let end = e_str
                        .parse::<usize>()
                        .unwrap_or(data.len() - 1)
                        .min(data.len() - 1);
                    let slice = &data[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = w.write_all(hdr.as_bytes()).await;
                    if method != "HEAD" {
                        let _ = w.write_all(slice).await;
                    }
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = w.write_all(hdr.as_bytes()).await;
                if method != "HEAD" {
                    let _ = w.write_all(&data).await;
                }
            });
        }
    });

    let engine = make_engine(&tmp);
    let save_dir = tmp.path().join("downloads");
    let final_path = save_dir.join("orphan_tail.bin");
    let part_path = part_path_for(&final_path);
    let mut orphan = vec![0u8; 128 * 1024];
    orphan[..65_536].copy_from_slice(&data[..65_536]);
    std::fs::write(&part_path, &orphan).expect("write orphan");

    let mut params = AddDownloadParams::new(format!("http://{addr}/orphan_tail.bin"));
    params.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    params.filename_override = Some("orphan_tail.bin".to_string());
    params.conflict_policy = ConflictPolicy::ResumeExisting;
    let added = engine.add_download(params).expect("add");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("wait");
    assert_eq!(done.state, DownloadState::Completed);
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha"),
        expected_hash
    );

    srv.abort();
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn non_resumable_fallback_with_larger_orphan_part_truncates_cleanly() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let payload: Vec<u8> = (0..(64 * 1024))
        .map(|i| ((i * 19 + 3) % 251) as u8)
        .collect();
    let tmp = TempDir::new().expect("tmp");
    let expected_path = tmp.path().join("expected_non_resumable.bin");
    std::fs::write(&expected_path, &payload).expect("write expected");
    let expected_hash = compute_sha256_file(&expected_path).expect("expected sha");
    let data = Arc::new(payload);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let data_srv = Arc::clone(&data);
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let data = Arc::clone(&data_srv);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let method = req_line.split_whitespace().next().unwrap_or("");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = w.write_all(hdr.as_bytes()).await;
                if method != "HEAD" {
                    let _ = w.write_all(&data).await;
                }
            });
        }
    });

    let engine = make_engine(&tmp);
    let save_dir = tmp.path().join("downloads");
    let final_path = save_dir.join("non_resumable.bin");
    let part_path = part_path_for(&final_path);
    std::fs::write(&part_path, vec![0xAAu8; 128 * 1024]).expect("write larger orphan");

    let mut params = AddDownloadParams::new(format!("http://{addr}/non_resumable.bin"));
    params.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    params.filename_override = Some("non_resumable.bin".to_string());
    params.conflict_policy = ConflictPolicy::ResumeExisting;
    let added = engine.add_download(params).expect("add");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("wait");
    assert_eq!(done.state, DownloadState::Completed);
    assert_eq!(
        std::fs::metadata(&final_path).expect("meta").len(),
        data.len() as u64
    );
    assert_eq!(
        compute_sha256_file(&final_path).expect("sha"),
        expected_hash
    );

    srv.abort();
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn speed_limited_pause_and_immediate_remove_never_leaks_part_file_handle() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);
    let save_dir = tmp.path().join("downloads");
    let final_path = save_dir.join("limited_cancel.bin");
    let part_path = part_path_for(&final_path);

    let mut params = AddDownloadParams::new(server.url("/range/4194304"));
    params.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    params.filename_override = Some("limited_cancel.bin".to_string());
    params.speed_limit_bps = Some(128 * 1024);
    params.max_connections = Some(4);
    let added = engine.add_download(params).expect("add");

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if part_path.exists()
            && engine
                .get_download_async(added.id)
                .await
                .is_ok_and(|s| s.downloaded_bytes > 0)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(120)).await;

    let _ = engine.pause(added.id).await;
    engine
        .remove(added.id, true)
        .await
        .expect("remove with delete_files must succeed without Windows sharing violation");
    assert!(
        !part_path.exists(),
        ".zingpart must be deleted cleanly without leaked file handle"
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn http_429_step_down_never_orphans_segment_or_fails_transfer() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let size = 1024 * 1024usize;
    let payload: Vec<u8> = (0..size).map(|i| ((i * 13 + 5) % 251) as u8).collect();
    let tmp = TempDir::new().expect("tmp");
    let expected_path = tmp.path().join("expected_429.bin");
    std::fs::write(&expected_path, &payload).expect("write expected");
    let expected_hash = compute_sha256_file(&expected_path).expect("expected sha");
    let data = Arc::new(payload);
    let returned_429 = Arc::new(AtomicBool::new(false));

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let data_srv = Arc::clone(&data);
    let ret_429_srv = Arc::clone(&returned_429);
    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let data = Arc::clone(&data_srv);
            let ret_429 = Arc::clone(&ret_429_srv);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let method = req_line.split_whitespace().next().unwrap_or("");
                let mut range_hdr = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0
                        || line == "\r\n"
                        || line == "\n"
                    {
                        break;
                    }
                    if let Some((k, v)) = line.trim().split_once(':')
                        && k.eq_ignore_ascii_case("range")
                    {
                        range_hdr = Some(v.trim().to_string());
                    }
                }
                if let Some(rg) = range_hdr
                    && let Some(spec) = rg.strip_prefix("bytes=")
                    && let Some((s_str, e_str)) = spec.split_once('-')
                    && let Ok(start) = s_str.parse::<usize>()
                {
                    if start == 0 && !ret_429.swap(true, Ordering::AcqRel) {
                        let _ = w
                            .write_all(
                                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            )
                            .await;
                        return;
                    }
                    let end = e_str
                        .parse::<usize>()
                        .unwrap_or(data.len() - 1)
                        .min(data.len() - 1);
                    let slice = &data[start..=end];
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                        data.len(),
                        slice.len()
                    );
                    let _ = w.write_all(hdr.as_bytes()).await;
                    if method != "HEAD" {
                        let _ = w.write_all(slice).await;
                    }
                    return;
                }
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = w.write_all(hdr.as_bytes()).await;
                if method != "HEAD" {
                    let _ = w.write_all(&data).await;
                }
            });
        }
    });

    let engine = make_engine(&tmp);
    let save_dir = tmp.path().join("downloads");
    let mut params = AddDownloadParams::new(format!("http://{addr}/stepdown.bin"));
    params.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    params.filename_override = Some("stepdown.bin".to_string());
    params.max_connections = Some(2);
    let added = engine.add_download(params).expect("add");
    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("wait");
    assert_eq!(done.state, DownloadState::Completed, "err={:?}", done.error);
    assert!(returned_429.load(Ordering::Acquire));
    assert_eq!(
        compute_sha256_file(&save_dir.join("stepdown.bin")).expect("sha"),
        expected_hash
    );

    srv.abort();
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn resume_vs_remove_never_resurrects_deleted_download_or_drifts_queued_count() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = make_engine(&tmp);
    let save_dir = tmp.path().join("downloads");

    // Part A: Race resume_async(id, true) vs remove(id, true) across 10 iterations.
    for i in 0..10 {
        let mut p = AddDownloadParams::new(server.url("/range/1048576"));
        p.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
        p.filename_override = Some(format!("race_rm_{i}.bin"));
        p.start_mode = StartMode::Paused;
        let added = engine.add_download(p).expect("add paused");

        let (res_resume, res_remove) =
            tokio::join!(engine.resume_async(added.id, true), engine.remove(added.id, true));
        let _ = res_resume;
        // Wait for any in-flight supervisor cleanup, then verify the deleted item stays deleted.
        tokio::time::sleep(Duration::from_millis(25)).await;
        if res_remove.is_ok() {
            let lookup = engine.get_download_async(added.id).await;
            assert!(
                matches!(lookup, Err(zing_core::CoreError::NotFound(_))),
                "deleted download {} resurrected after resume/remove race: {lookup:?}",
                added.id
            );
        }
    }

    // Part B: Race two concurrent resume_async(id, true) calls on a Queued item.
    let mut pq1 = AddDownloadParams::new(server.url("/range/262144"));
    pq1.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    pq1.filename_override = Some("queued_race_1.bin".to_string());
    pq1.start_mode = StartMode::Queue;
    let q1 = engine.add_download(pq1).expect("add q1").id;

    let mut pq2 = AddDownloadParams::new(server.url("/range/262144"));
    pq2.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    pq2.filename_override = Some("queued_race_2.bin".to_string());
    pq2.start_mode = StartMode::Queue;
    let q2 = engine.add_download(pq2).expect("add q2").id;

    assert_eq!(engine.queued_count(), 2);
    let (r1, r2) = tokio::join!(engine.resume_async(q1, true), engine.resume_async(q1, true));
    r1.expect("first resume");
    r2.expect("second resume");
    assert_eq!(
        engine.queued_count(),
        1,
        "concurrent resume_async(q1, true) must decrement queued_count exactly once"
    );

    let _ = engine.remove(q1, true).await;
    let _ = engine.remove(q2, true).await;
    engine.shutdown_graceful().await;
}
