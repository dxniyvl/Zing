mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, Utc};
use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_core::ipc_server::{dispatch_rpc, serve_named_pipe_with_timeout};
use zing_core::{CoreError, DownloadEngine, EngineConfig, PowerActionExecutor};
use zing_ipc::{
    AddDownloadParams, AntivirusConfig, CategoryKind, ChecksumAlgo, ChecksumSpec, DownloadState,
    ErrorCode, MediaSelection, PostQueueAction, QueueConfig, ScheduleConfig, ServerEvent,
    StartMode, Weekday,
};

use common::{MockHttpServer, compile_mock_av_exe};

#[derive(Debug, Default)]
struct RecordingPowerExecutor {
    executed: Mutex<Vec<PostQueueAction>>,
}

impl RecordingPowerExecutor {
    fn actions(&self) -> Vec<PostQueueAction> {
        self.executed.lock().expect("lock").clone()
    }
}

impl PowerActionExecutor for RecordingPowerExecutor {
    fn execute(&self, action: &PostQueueAction) -> Result<(), CoreError> {
        self.executed.lock().expect("lock").push(action.clone());
        Ok(())
    }
}

fn local_weekday_to_zing(w: chrono::Weekday) -> Weekday {
    match w {
        chrono::Weekday::Mon => Weekday::Mon,
        chrono::Weekday::Tue => Weekday::Tue,
        chrono::Weekday::Wed => Weekday::Wed,
        chrono::Weekday::Thu => Weekday::Thu,
        chrono::Weekday::Fri => Weekday::Fri,
        chrono::Weekday::Sat => Weekday::Sat,
        chrono::Weekday::Sun => Weekday::Sun,
    }
}

#[tokio::test]
async fn one_shot_schedule_disarms_after_firing_so_later_additions_stay_queued() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let mut cfg = EngineConfig::new(tmp.path().join("state.db"), tmp.path().join("dl"));
    cfg.scheduler_tick_ms = 25;
    let engine = DownloadEngine::new(cfg).expect("engine");

    // Configure a pure one-shot schedule due immediately.
    engine
        .upsert_queue(QueueConfig {
            id: "oneshot".to_string(),
            name: "One-Shot".to_string(),
            max_concurrent: 2,
            max_retries: 2,
            speed_limit_bps: None,
            schedule: ScheduleConfig {
                enabled: true,
                start_at_ms: Some(Utc::now().timestamp_millis() - 50),
                recurring_days: Vec::new(),
                daily_start_hhmm: None,
                daily_stop_hhmm: None,
            },
            post_action: PostQueueAction::None,
            post_action_grace_secs: 0,
            running: false,
        })
        .expect("upsert oneshot");

    let mut p1 = AddDownloadParams::new(server.url("/range/65536"));
    p1.queue_id = "oneshot".to_string();
    p1.start_mode = StartMode::Queue;
    p1.filename_override = Some("first.bin".to_string());
    let d1 = engine.add_download(p1).expect("add d1");

    let done1 = engine
        .wait_for_terminal(d1.id, Duration::from_secs(10))
        .await
        .expect("d1 completes via one-shot schedule");
    assert_eq!(done1.state, DownloadState::Completed);

    // Wait for queue drain transition to complete.
    engine
        .wait_for_queue_idle("oneshot", Duration::from_secs(5))
        .await
        .expect("oneshot queue drains");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let q_now = engine
            .get_queue("oneshot")
            .expect("get queue")
            .expect("exists");
        if !q_now.running {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "oneshot queue did not transition to running=false after draining"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // One-shot trigger must now be disarmed in SQLite.
    let q_after = engine
        .get_queue("oneshot")
        .expect("get queue")
        .expect("exists");
    assert!(
        q_after.schedule.start_at_ms.is_none(),
        "one-shot start_at_ms must be cleared after firing"
    );
    assert!(
        !q_after.schedule.enabled,
        "pure one-shot schedule must disable after firing"
    );

    // Adding a second item later MUST remain Queued and NEVER auto-start!
    let mut p2 = AddDownloadParams::new(server.url("/range/65536"));
    p2.queue_id = "oneshot".to_string();
    p2.start_mode = StartMode::Queue;
    p2.filename_override = Some("later.bin".to_string());
    let d2 = engine.add_download(p2).expect("add d2");

    tokio::time::sleep(Duration::from_millis(180)).await;
    let s2 = engine.get_download(d2.id).expect("get d2");
    assert_eq!(
        s2.state,
        DownloadState::Queued,
        "item added after one-shot disarmed must NOT auto-start"
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn manual_stop_queue_suppresses_scheduler_restart_during_active_window() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let mut cfg = EngineConfig::new(tmp.path().join("state.db"), tmp.path().join("dl"));
    cfg.scheduler_tick_ms = 25;
    let engine = DownloadEngine::new(cfg).expect("engine");

    // Configure a recurring local-time window active right now (today's local weekday).
    let today_local = local_weekday_to_zing(Local::now().weekday());
    engine
        .upsert_queue(QueueConfig {
            id: "active-win".to_string(),
            name: "Active Window Queue".to_string(),
            max_concurrent: 1,
            max_retries: 2,
            speed_limit_bps: Some(150 * 1024),
            schedule: ScheduleConfig {
                enabled: true,
                start_at_ms: None,
                recurring_days: vec![today_local],
                daily_start_hhmm: Some((0, 0)),
                daily_stop_hhmm: Some((23, 59)),
            },
            post_action: PostQueueAction::None,
            post_action_grace_secs: 0,
            running: false,
        })
        .expect("upsert active-win");

    // Enqueue 2 large throttled items so the scheduler starts item #1 and leaves item #2 Queued.
    let mut p1 = AddDownloadParams::new(server.url("/range/2097152"));
    p1.queue_id = "active-win".to_string();
    p1.start_mode = StartMode::Queue;
    p1.filename_override = Some("w1.bin".to_string());
    let d1 = engine.add_download(p1).expect("add d1");

    let mut p2 = AddDownloadParams::new(server.url("/range/2097152"));
    p2.queue_id = "active-win".to_string();
    p2.start_mode = StartMode::Queue;
    p2.filename_override = Some("w2.bin".to_string());
    let d2 = engine.add_download(p2).expect("add d2");

    // Wait for scheduler to auto-start the queue.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while engine.active_count_in_queue("active-win") == 0 {
        assert!(tokio::time::Instant::now() < deadline, "queue did not auto-start");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    // User manually stops the queue while the schedule window is still active!
    engine.stop_queue("active-win").await.expect("stop_queue");
    assert_eq!(engine.active_count_in_queue("active-win"), 0);

    // Wait across ~10 scheduler ticks (250ms) and verify the scheduler NEVER restarts the queue!
    tokio::time::sleep(Duration::from_millis(250)).await;
    let q = engine
        .get_queue("active-win")
        .expect("get queue")
        .expect("exists");
    assert!(!q.running, "manual stop_queue must stay stopped during active window");
    assert_eq!(engine.active_count_in_queue("active-win"), 0);
    assert_eq!(engine.get_download(d1.id).expect("d1").state, DownloadState::Paused);
    assert_eq!(engine.get_download(d2.id).expect("d2").state, DownloadState::Queued);

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn post_queue_power_action_does_not_fire_when_all_items_failed() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let power = Arc::new(RecordingPowerExecutor::default());

    let mut cfg = EngineConfig::new(tmp.path().join("state.db"), tmp.path().join("dl"));
    cfg.scheduler_tick_ms = 25;
    cfg.power_executor = power.clone();
    let engine = DownloadEngine::new(cfg).expect("engine");

    engine
        .upsert_queue(QueueConfig {
            id: "all-fail".to_string(),
            name: "All Fail".to_string(),
            max_concurrent: 2,
            max_retries: 0,
            speed_limit_bps: None,
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::Shutdown,
            post_action_grace_secs: 0,
            running: false,
        })
        .expect("upsert all-fail");

    let mut ids = Vec::new();
    for i in 0..2 {
        let mut p = AddDownloadParams::new(server.url("/status/404"));
        p.queue_id = "all-fail".to_string();
        p.start_mode = StartMode::Queue;
        p.filename_override = Some(format!("missing_{i}.bin"));
        ids.push(engine.add_download(p).expect("enqueue").id);
    }

    engine.start_queue("all-fail").await.expect("start");
    engine
        .wait_for_queue_idle("all-fail", Duration::from_secs(10))
        .await
        .expect("idle");

    for id in ids {
        assert_eq!(engine.get_download(id).expect("get").state, DownloadState::Error);
    }

    // Wait several scheduler ticks and confirm Shutdown was NOT executed!
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        power.actions().is_empty(),
        "power-off/sleep must NOT fire when 0 items completed and all failed: {:?}",
        power.actions()
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn explicit_category_override_is_preserved_and_resolves_category_save_dir() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let base_dir = tmp.path().join("Downloads");
    std::fs::create_dir_all(&base_dir).expect("mkdir");

    let engine =
        DownloadEngine::new(EngineConfig::new(tmp.path().join("state.db"), base_dir.clone()))
            .expect("engine");

    // 1. `.zip` file with explicit `--category music` and NO explicit save_dir:
    //    Must NOT be overwritten to `Compressed`, and must save under `Downloads/Music`!
    let mut p = AddDownloadParams::new(server.url("/range/65536"));
    p.filename_override = Some("soundtrack_pack.zip".to_string());
    p.category_override = Some(CategoryKind::Music);
    let added = engine.add_download(p).expect("add");
    assert_eq!(added.category, CategoryKind::Music);
    assert_eq!(Path::new(&added.save_dir), base_dir.join("Music"));

    let done = engine
        .wait_for_terminal(added.id, Duration::from_secs(15))
        .await
        .expect("complete");
    assert_eq!(done.state, DownloadState::Completed);
    assert_eq!(
        done.category,
        CategoryKind::Music,
        "auto-routing must NOT overwrite explicit category_override"
    );
    assert_eq!(
        Path::new(&done.save_dir),
        base_dir.join("Music"),
        "default save_dir must resolve from overridden category's configured folder"
    );
    assert!(base_dir.join("Music").join("soundtrack_pack.zip").exists());

    // 2. `.zip` file with BOTH `category_override = Video` AND explicit `save_dir_override`:
    //    Both category and explicit save_dir must be preserved.
    let custom_dir = tmp.path().join("ExplicitOut");
    std::fs::create_dir_all(&custom_dir).expect("mkdir");
    let mut p2 = AddDownloadParams::new(server.url("/range/65536"));
    p2.filename_override = Some("clip_archive.zip".to_string());
    p2.category_override = Some(CategoryKind::Video);
    p2.save_dir_override = Some(custom_dir.to_string_lossy().into_owned());
    let added2 = engine.add_download(p2).expect("add2");
    let done2 = engine
        .wait_for_terminal(added2.id, Duration::from_secs(15))
        .await
        .expect("complete2");
    assert_eq!(done2.state, DownloadState::Completed);
    assert_eq!(done2.category, CategoryKind::Video);
    assert_eq!(Path::new(&done2.save_dir), custom_dir);

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn zero_byte_download_runs_checksum_verification_and_antivirus_scanning() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let save_dir = tmp.path().join("out");
    std::fs::create_dir_all(&save_dir).expect("mkdir");
    let engine =
        DownloadEngine::new(EngineConfig::new(tmp.path().join("state.db"), save_dir.clone()))
            .expect("engine");

    // 1. 0-byte download with WRONG SHA-256 must fail with ChecksumMismatch!
    let mut p_bad_hash = AddDownloadParams::new(server.url("/range/0"));
    p_bad_hash.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_bad_hash.filename_override = Some("empty_bad_hash.bin".to_string());
    p_bad_hash.expected_checksum = Some(ChecksumSpec {
        algo: ChecksumAlgo::Sha256,
        hex: "0000000000000000000000000000000000000000000000000000000000000000".to_string(),
    });
    let d1 = engine.add_download(p_bad_hash).expect("add 0-byte bad hash");
    let res1 = engine
        .wait_for_terminal(d1.id, Duration::from_secs(10))
        .await
        .expect("wait");
    assert_eq!(res1.state, DownloadState::Error);
    assert_eq!(res1.error.expect("err").code, ErrorCode::ChecksumMismatch);
    assert!(!save_dir.join("empty_bad_hash.bin").exists());

    // 2. 0-byte download with valid empty SHA-256 + mock AV returning threat (exit code 2) -> AntivirusDetected!
    let mock_av = compile_mock_av_exe();
    engine.set_antivirus_config(AntivirusConfig {
        enabled: true,
        executable_path: Some(mock_av.to_string_lossy().into_owned()),
        args_template: vec![
            "--exit-code".to_string(),
            "2".to_string(),
            "--echo".to_string(),
            "EmptyThreat".to_string(),
            "--file".to_string(),
            "{file}".to_string(),
        ],
        quarantine_on_detect: true,
        timeout_secs: 15,
    });

    let mut p_av = AddDownloadParams::new(server.url("/range/0"));
    p_av.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_av.filename_override = Some("empty_av_hit.bin".to_string());
    p_av.expected_checksum = Some(ChecksumSpec {
        algo: ChecksumAlgo::Sha256,
        hex: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
    });
    let d2 = engine.add_download(p_av).expect("add 0-byte av");
    let res2 = engine
        .wait_for_terminal(d2.id, Duration::from_secs(10))
        .await
        .expect("wait2");
    assert_eq!(res2.state, DownloadState::Error);
    assert_eq!(res2.error.expect("err").code, ErrorCode::AntivirusDetected);
    assert!(!save_dir.join("empty_av_hit.bin").exists());
    assert!(save_dir.join("empty_av_hit.bin.zingpart.zingquarantine").exists());

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn queued_count_boot_init_remove_decrement_and_live_telemetry_overlay() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let mut queued_ids = Vec::new();
    {
        let e1 = DownloadEngine::new(EngineConfig::new(db_path.clone(), save_dir.clone()))
            .expect("e1");
        for i in 0..3 {
            let mut p = AddDownloadParams::new(server.url("/range/65536"));
            p.start_mode = StartMode::Queue;
            p.filename_override = Some(format!("q_{i}.bin"));
            queued_ids.push(e1.add_download(p).expect("add").id);
        }
        assert_eq!(e1.queued_count(), 3);
        e1.shutdown_graceful().await;
    }

    // Re-open fresh engine -> queued_count must initialize from SQLite (= 3) and decrement on remove!
    let e2 = DownloadEngine::new(EngineConfig::new(db_path, save_dir.clone())).expect("e2");
    assert_eq!(e2.queued_count(), 3, "queued_count must initialize from SQLite on boot");

    e2.remove(queued_ids[0], false).await.expect("remove queued");
    assert_eq!(e2.queued_count(), 2, "remove() must decrement queued_count");

    // Active throttled transfer -> live `speed_bps` & `eta_seconds` overlaid on BOTH `get_download` and `list_downloads`!
    let mut p_live = AddDownloadParams::new(server.url("/range/4194304"));
    p_live.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_live.filename_override = Some("live_overlay.bin".to_string());
    p_live.speed_limit_bps = Some(400 * 1024);
    p_live.max_connections = Some(2);
    let live = e2.add_download(p_live).expect("add live");

    let mut saw_live_overlay = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(60)).await;
        let g = e2.get_download(live.id).expect("get");
        let list = e2.list_downloads().expect("list");
        let from_list = list.iter().find(|i| i.id == live.id).expect("in list");
        if g.speed_bps > 0 && g.eta_seconds.is_some() && from_list.speed_bps > 0 && from_list.eta_seconds.is_some() {
            saw_live_overlay = true;
            break;
        }
    }
    assert!(
        saw_live_overlay,
        "expected live speed_bps and eta_seconds overlaid on both get_download() and list_downloads()"
    );

    e2.pause(live.id).await.expect("pause");
    e2.shutdown_graceful().await;
}

#[tokio::test]
async fn dispatch_rpc_covers_all_reconciled_methods_and_telemetry_mode_scoping() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let save_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let engine = Arc::new(
        DownloadEngine::new(EngineConfig::new(tmp.path().join("rpc.db"), save_dir.clone()))
            .expect("engine"),
    );
    let started_at = Instant::now();
    let shutdown = CancellationToken::new();
    let mut events = engine.subscribe_events();

    // 1. system.ping includes ffmpeg_available
    let ping = dispatch_rpc(&engine, "system.ping", json!({}), started_at, &shutdown)
        .await
        .expect("system.ping");
    assert!(ping.get("version").and_then(|v| v.as_str()).is_some());
    assert!(ping.get("pid").and_then(|v| v.as_u64()).is_some());
    assert!(ping.get("uptime_ms").and_then(|v| v.as_u64()).is_some());
    assert!(
        ping.get("ffmpeg_available").and_then(|v| v.as_bool()).is_some(),
        "system.ping must include ffmpeg_available"
    );

    // 2. system.focus_ui emits evt.focus_ui and rejects invalid window
    let focus_ok = dispatch_rpc(
        &engine,
        "system.focus_ui",
        json!({ "window": "basket" }),
        started_at,
        &shutdown,
    )
    .await
    .expect("system.focus_ui");
    assert_eq!(focus_ok["ok"], true);
    let ev = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("ev")
        .expect("recv");
    assert_eq!(
        ev,
        ServerEvent::FocusUi {
            window: "basket".to_string()
        }
    );
    let focus_err = dispatch_rpc(
        &engine,
        "system.focus_ui",
        json!({ "window": "bogus" }),
        started_at,
        &shutdown,
    )
    .await
    .expect_err("invalid window must fail");
    assert_eq!(focus_err.code, ErrorCode::InvalidParams);

    // 3. settings.get & settings.update
    let init_settings = dispatch_rpc(&engine, "settings.get", json!({}), started_at, &shutdown)
        .await
        .expect("settings.get");
    assert_eq!(init_settings["accent_hex"], "#71717A");

    let updated_settings = dispatch_rpc(
        &engine,
        "settings.update",
        json!({
            "theme": "dark",
            "accent_hex": "#3B82F6",
            "default_connections": 12,
            "capture_extensions": ["zip", "iso"]
        }),
        started_at,
        &shutdown,
    )
    .await
    .expect("settings.update");
    assert_eq!(updated_settings["theme"], "dark");
    assert_eq!(updated_settings["accent_hex"], "#3B82F6");
    assert_eq!(updated_settings["default_connections"], 12);

    let reloaded_settings = dispatch_rpc(&engine, "settings.get", json!({}), started_at, &shutdown)
        .await
        .expect("settings.get persisted");
    assert_eq!(reloaded_settings["theme"], "dark");
    assert_eq!(reloaded_settings["capture_extensions"], json!(["zip", "iso"]));

    // 4. download.probe
    let probe_url = server.url("/range/131072");
    let probe = dispatch_rpc(
        &engine,
        "download.probe",
        json!({ "url": probe_url }),
        started_at,
        &shutdown,
    )
    .await
    .expect("download.probe");
    assert_eq!(probe["total_bytes"], 131072);
    assert_eq!(probe["resumable"], true);
    assert!(probe["duplicate_of_id"].is_null());

    // 5. download.add (with media_selection + sensitive header) & download.get & download.inspect
    let mut add_params = AddDownloadParams::new(server.url("/range/65536"));
    add_params.start_mode = StartMode::Paused;
    add_params.filename_override = Some("alpha_secret.pdf".to_string());
    add_params.category_override = Some(CategoryKind::Documents);
    add_params
        .headers
        .insert("Authorization".to_string(), "Bearer super-secret-token".to_string());
    add_params
        .headers
        .insert("X-Custom".to_string(), "visible".to_string());
    add_params.media_selection = Some(MediaSelection {
        stream_key: "stream-1".to_string(),
        video_variant_id: Some("1080p".to_string()),
        audio_track_id: Some("en".to_string()),
        subtitle_track_ids: vec!["sub-en".to_string()],
        container: "mp4".to_string(),
        ..Default::default()
    });

    let add_res = dispatch_rpc(
        &engine,
        "download.add",
        serde_json::to_value(&add_params).expect("val"),
        started_at,
        &shutdown,
    )
    .await
    .expect("download.add");
    let id1 = Uuid::parse_str(add_res["item"]["id"].as_str().expect("id")).expect("uuid");

    let got = dispatch_rpc(
        &engine,
        "download.get",
        json!({ "id": id1 }),
        started_at,
        &shutdown,
    )
    .await
    .expect("download.get");
    assert_eq!(got["item"]["filename"], "alpha_secret.pdf");

    let inspected = dispatch_rpc(
        &engine,
        "download.inspect",
        json!({ "id": id1 }),
        started_at,
        &shutdown,
    )
    .await
    .expect("download.inspect");
    assert_eq!(inspected["item"]["id"], id1.to_string());
    assert_eq!(inspected["request_headers"]["Authorization"], "[REDACTED]");
    assert_eq!(inspected["request_headers"]["X-Custom"], "visible");

    // 6. download.set_connections (valid + out-of-range rejection)
    dispatch_rpc(
        &engine,
        "download.set_connections",
        json!({ "id": id1, "max_connections": 16 }),
        started_at,
        &shutdown,
    )
    .await
    .expect("download.set_connections");
    assert_eq!(engine.get_download(id1).expect("get").max_connections, 16);

    let bad_conn = dispatch_rpc(
        &engine,
        "download.set_connections",
        json!({ "id": id1, "max_connections": 0 }),
        started_at,
        &shutdown,
    )
    .await
    .expect_err("0 connections must fail");
    assert_eq!(bad_conn.code, ErrorCode::InvalidParams);

    // 7. download.add_batch (atomic with queue_id + naming_pattern)
    let mut b_items = Vec::new();
    for _ in 0..3 {
        let mut p = AddDownloadParams::new(server.url("/range/32768"));
        p.start_mode = StartMode::Queue;
        b_items.push(p);
    }
    let batch_res = dispatch_rpc(
        &engine,
        "download.add_batch",
        json!({
            "items": b_items,
            "queue_id": "sync",
            "naming_pattern": "batch_pic_{index}.png"
        }),
        started_at,
        &shutdown,
    )
    .await
    .expect("download.add_batch");
    let added_ids = batch_res["added_ids"].as_array().expect("added_ids");
    assert_eq!(added_ids.len(), 3);
    assert_eq!(batch_res["items"][0]["queue_id"], "sync");
    assert_eq!(batch_res["items"][0]["filename"], "batch_pic_1.png");

    // 8. download.list with filter_state, category, queue_id, search, limit + cursor pagination
    let list_sync = dispatch_rpc(
        &engine,
        "download.list",
        json!({ "queue_id": "sync", "filter_state": "queued", "search": "batch_pic", "limit": 2 }),
        started_at,
        &shutdown,
    )
    .await
    .expect("download.list page 1");
    assert_eq!(list_sync["items"].as_array().expect("items").len(), 2);
    let cursor = list_sync["next_cursor"]
        .as_str()
        .expect("expected next_cursor on page 1");

    let list_sync_p2 = dispatch_rpc(
        &engine,
        "download.list",
        json!({ "queue_id": "sync", "filter_state": "queued", "search": "batch_pic", "cursor": cursor, "limit": 2 }),
        started_at,
        &shutdown,
    )
    .await
    .expect("download.list page 2");
    assert_eq!(list_sync_p2["items"].as_array().expect("items").len(), 1);
    assert!(list_sync_p2["next_cursor"].is_null());

    // 9. download.retry on an Error item
    let mut p_err = AddDownloadParams::new(server.url("/status/404"));
    p_err.filename_override = Some("err_item.bin".to_string());
    let err_add = engine.add_download(p_err).expect("add err");
    let err_done = engine
        .wait_for_terminal(err_add.id, Duration::from_secs(10))
        .await
        .expect("err terminal");
    assert_eq!(err_done.state, DownloadState::Error);

    let retry_res = dispatch_rpc(
        &engine,
        "download.retry",
        json!({ "ids": [err_add.id] }),
        started_at,
        &shutdown,
    )
    .await
    .expect("download.retry");
    assert_eq!(retry_res["updated"], json!([err_add.id.to_string()]));

    // 10. queue.update + queue.upsert + queue.start (returning BOTH `queue` and `started_ids`) + queue.stop
    let q_list = dispatch_rpc(&engine, "queue.list", json!({}), started_at, &shutdown)
        .await
        .expect("queue.list");
    assert!(q_list["queues"].as_array().expect("queues").len() >= 2);

    let custom_q = QueueConfig {
        id: "custom-rpc".to_string(),
        name: "Custom RPC Queue".to_string(),
        max_concurrent: 2,
        max_retries: 2,
        speed_limit_bps: None,
        schedule: ScheduleConfig::default(),
        post_action: PostQueueAction::None,
        post_action_grace_secs: 30,
        running: false,
    };
    let q_upd = dispatch_rpc(
        &engine,
        "queue.update",
        serde_json::to_value(&custom_q).expect("val"),
        started_at,
        &shutdown,
    )
    .await
    .expect("queue.update");
    assert_eq!(q_upd["queue"]["id"], "custom-rpc");

    let q_start = dispatch_rpc(
        &engine,
        "queue.start",
        json!({ "queue_id": "custom-rpc" }),
        started_at,
        &shutdown,
    )
    .await
    .expect("queue.start");
    assert_eq!(q_start["queue"]["running"], true);
    assert!(q_start["started_ids"].is_array());

    let q_stop = dispatch_rpc(
        &engine,
        "queue.stop",
        json!({ "queue_id": "custom-rpc" }),
        started_at,
        &shutdown,
    )
    .await
    .expect("queue.stop");
    assert_eq!(q_stop["ok"], true);
    assert_eq!(q_stop["queue"]["running"], false);

    // 11. telemetry.set_mode scoping verification:
    //     Start a throttled multi-segment download so active segments & bytes are live!
    let mut p_telem = AddDownloadParams::new(server.url("/range/4194304"));
    p_telem.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_telem.filename_override = Some("telem_scope.bin".to_string());
    p_telem.max_connections = Some(4);
    p_telem.speed_limit_bps = Some(400 * 1024);
    let telem_item = engine.add_download(p_telem).expect("add telem");
    let mut tick_rx = engine.subscribe_progress();

    // (a) Interactive60Hz + inspected_id -> MUST emit `inspected_segments` and `items`!
    dispatch_rpc(
        &engine,
        "telemetry.set_mode",
        json!({ "mode": "interactive_60hz", "inspected_id": telem_item.id }),
        started_at,
        &shutdown,
    )
    .await
    .expect("set interactive_60hz");

    let mut saw_segments = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        if tick_rx.changed().await.is_ok()
            && let Some(tick) = tick_rx.borrow().clone()
            && let Some(ref segs) = tick.inspected_segments
            && segs.id == telem_item.id
            && !segs.spans.is_empty()
        {
            assert!(tick.overall_ratio.is_none());
            saw_segments = true;
            break;
        }
    }
    assert!(
        saw_segments,
        "Interactive60Hz must emit inspected_segments for the inspected download"
    );

    // Live-adjust `max_connections` on the running download via `download.set_connections` without pausing.
    dispatch_rpc(
        &engine,
        "download.set_connections",
        json!({ "id": telem_item.id, "max_connections": 6 }),
        started_at,
        &shutdown,
    )
    .await
    .expect("live download.set_connections");
    assert_eq!(
        engine.get_download(telem_item.id).expect("get telem").max_connections,
        6
    );

    // (b) Background15Hz -> MUST omit `inspected_segments` while still emitting row deltas!
    dispatch_rpc(
        &engine,
        "telemetry.set_mode",
        json!({ "mode": "background_15hz" }),
        started_at,
        &shutdown,
    )
    .await
    .expect("set background_15hz");

    let mut saw_bg_tick = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if tick_rx.changed().await.is_ok()
            && let Some(tick) = tick_rx.borrow().clone()
            && tick.inspected_segments.is_none()
            && tick.overall_ratio.is_none()
            && !tick.items.is_empty()
        {
            saw_bg_tick = true;
            break;
        }
    }
    assert!(
        saw_bg_tick,
        "Background15Hz must emit row deltas and omit inspected_segments"
    );

    // (c) Basket4Hz -> MUST emit ONLY basket summary (`overall_ratio`, `global_bps`, `active_count`, `queued_count`),
    //     empty `items`, no `inspected_segments`, compact JSON (< 140 bytes)!
    dispatch_rpc(
        &engine,
        "telemetry.set_mode",
        json!({ "mode": "basket_4hz" }),
        started_at,
        &shutdown,
    )
    .await
    .expect("set basket_4hz");

    let mut saw_basket_tick = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if tick_rx.changed().await.is_ok()
            && let Some(tick) = tick_rx.borrow().clone()
            && tick.overall_ratio.is_some()
        {
            assert!(
                tick.items.is_empty(),
                "Basket4Hz must omit per-item row deltas"
            );
            assert!(
                tick.inspected_segments.is_none(),
                "Basket4Hz must omit inspected_segments"
            );
            let encoded = serde_json::to_string(&tick).expect("serialize basket tick");
            assert!(
                !encoded.contains("\"items\""),
                "empty items must be omitted on the wire in Basket4Hz: {encoded}"
            );
            assert!(
                encoded.len() < 140,
                "Basket4Hz JSON should stay ultra-compact, got {} bytes: {encoded}",
                encoded.len()
            );
            saw_basket_tick = true;
            break;
        }
    }
    assert!(saw_basket_tick, "expected Basket4Hz aggregate tick");

    // 12. system.shutdown cancels shutdown token
    let sd_res = dispatch_rpc(&engine, "system.shutdown", json!({}), started_at, &shutdown)
        .await
        .expect("system.shutdown");
    assert_eq!(sd_res["ok"], true);
    assert!(shutdown.is_cancelled());

    engine.shutdown_graceful().await;
}

#[cfg(windows)]
#[tokio::test]
async fn named_pipe_server_closes_half_written_idle_client_and_shuts_down_cleanly() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::windows::named_pipe::ClientOptions;

    let tmp = TempDir::new().expect("tmp");
    let save_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&save_dir).expect("mkdir");
    let engine = Arc::new(
        DownloadEngine::new(EngineConfig::new(tmp.path().join("pipe.db"), save_dir))
            .expect("engine"),
    );

    let pipe_name = format!(r"\\.\pipe\zing-idle-timeout-{}", Uuid::now_v7());
    let shutdown = CancellationToken::new();
    let srv_pipe = pipe_name.clone();
    let srv_engine = engine.clone();
    let srv_shutdown = shutdown.clone();
    let srv_handle = tokio::spawn(async move {
        let _ = serve_named_pipe_with_timeout(
            srv_pipe,
            srv_engine,
            srv_shutdown,
            Duration::from_millis(120),
        )
        .await;
    });

    tokio::time::sleep(Duration::from_millis(40)).await;

    // Connect a misbehaving client that writes only 2 bytes of the 4-byte length prefix and hangs.
    let mut client = ClientOptions::new().open(&pipe_name).expect("open pipe");
    client.write_all(&[0x20, 0x00]).await.expect("write half header");

    // Server must time out the half-written frame (~120ms) and close the pipe cleanly (EOF / BrokenPipe).
    let mut buf = [0u8; 16];
    let read_res = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
        .await
        .expect("server must close stalled client within idle timeout");
    match read_res {
        Ok(0) | Err(_) => {}
        Ok(n) => panic!("unexpected {n} bytes returned to half-written client"),
    }

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), srv_handle)
        .await
        .expect("pipe server shut down promptly")
        .expect("join");
    engine.shutdown_graceful().await;
}
