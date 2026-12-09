mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use tempfile::TempDir;
use zing_core::batch::{
    expand_url_pattern, export_ef2, export_txt_urls, import_ef2, import_txt_urls,
};
use zing_core::storage::file::compute_sha256_file;
use zing_core::{CoreError, DownloadEngine, EngineConfig, PowerActionExecutor};
use zing_ipc::{
    AddDownloadParams, AntivirusConfig, CategoryKind, CategoryRule, ConflictPolicy, DownloadState,
    Ef2Entry, ErrorCode, PostQueueAction, QueueConfig, ScheduleConfig, ServerEvent, StartMode,
};

use common::{MockHttpServer, compile_mock_av_exe, expected_sha256};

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

#[tokio::test]
async fn category_auto_routing_custom_priority_and_collision_policies() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("state.db");
    let base_dir = tmp.path().join("Downloads");
    std::fs::create_dir_all(&base_dir).expect("mkdir");

    let engine = DownloadEngine::new(EngineConfig::new(db_path, base_dir.clone())).expect("engine");

    // 1. Default IDM categories should be seeded automatically.
    let cats = engine.list_categories().expect("list categories");
    for id in ["compressed", "documents", "music", "programs", "video", "general"] {
        assert!(cats.iter().any(|c| c.id == id), "missing default category '{id}'");
    }

    // 2. Built-in extension routing: `.zip` -> Downloads/Compressed
    let size: u64 = 128 * 1024;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);
    let mut p_zip = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    p_zip.filename_override = Some("bundle.zip".to_string());
    let d_zip = engine.add_download(p_zip).expect("add zip");
    let done_zip = engine
        .wait_for_terminal(d_zip.id, Duration::from_secs(15))
        .await
        .expect("wait zip");
    assert_eq!(done_zip.state, DownloadState::Completed);
    assert_eq!(done_zip.category, CategoryKind::Compressed);
    assert_eq!(Path::new(&done_zip.save_dir), base_dir.join("Compressed"));

    // 3. Collision policies in Downloads/Compressed:
    //    a) AutoRename -> `bundle (1).zip`
    let mut p_dup = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    p_dup.filename_override = Some("bundle.zip".to_string());
    p_dup.conflict_policy = ConflictPolicy::AutoRename;
    let d_dup = engine.add_download(p_dup).expect("add dup");
    let done_dup = engine
        .wait_for_terminal(d_dup.id, Duration::from_secs(15))
        .await
        .expect("wait dup");
    assert_eq!(done_dup.state, DownloadState::Completed);
    assert_eq!(done_dup.filename, "bundle (1).zip");

    //    b) Prompt -> returns `ErrorCode::FileConflict` cleanly without overwriting
    let mut p_prompt = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    p_prompt.filename_override = Some("bundle.zip".to_string());
    p_prompt.conflict_policy = ConflictPolicy::Prompt;
    let d_prompt = engine.add_download(p_prompt).expect("add prompt");
    let done_prompt = engine
        .wait_for_terminal(d_prompt.id, Duration::from_secs(15))
        .await
        .expect("wait prompt");
    assert_eq!(done_prompt.state, DownloadState::Error);
    assert_eq!(done_prompt.error.expect("err").code, ErrorCode::FileConflict);

    // 4. Custom user category with higher priority domain wildcard overrides built-in `.zip`!
    let custom_dir = tmp.path().join("CustomLocalhost");
    engine
        .upsert_category(CategoryRule {
            id: "local-mirror".to_string(),
            name: "Local Mirror".to_string(),
            kind: CategoryKind::Programs,
            save_dir: custom_dir.to_string_lossy().into_owned(),
            extensions: Vec::new(),
            mime_patterns: Vec::new(),
            domain_patterns: vec!["127.0.0.1".to_string()],
            priority: 100,
            builtin: false,
        })
        .expect("upsert custom category");

    let mut p_custom = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    p_custom.filename_override = Some("override.zip".to_string());
    let d_custom = engine.add_download(p_custom).expect("add custom");
    let done_custom = engine
        .wait_for_terminal(d_custom.id, Duration::from_secs(15))
        .await
        .expect("wait custom");
    assert_eq!(done_custom.state, DownloadState::Completed);
    assert_eq!(Path::new(&done_custom.save_dir), custom_dir);
    assert_eq!(
        compute_sha256_file(&custom_dir.join("override.zip")).expect("sha"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn queue_concurrency_enforcement_and_post_queue_actions_with_cancellation() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let power = Arc::new(RecordingPowerExecutor::default());

    let mut cfg = EngineConfig::new(tmp.path().join("state.db"), tmp.path().join("dl"));
    cfg.scheduler_tick_ms = 30;
    cfg.power_executor = power.clone();
    let engine = DownloadEngine::new(cfg).expect("engine");

    // Configure custom queue with max_concurrent = 2 and Sleep post-action (0s grace for fast test).
    engine
        .upsert_queue(QueueConfig {
            id: "night".to_string(),
            name: "Night Queue".to_string(),
            max_concurrent: 2,
            max_retries: 3,
            speed_limit_bps: Some(1_500_000),
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::Sleep,
            post_action_grace_secs: 0,
            running: false,
        })
        .expect("upsert night queue");

    let size: u64 = 512 * 1024;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);

    let mut ids = Vec::new();
    for i in 0..5 {
        let mut p = AddDownloadParams::new(server.url(&format!("/range/{size}")));
        p.queue_id = "night".to_string();
        p.start_mode = StartMode::Queue;
        p.filename_override = Some(format!("qitem_{i}.bin"));
        p.max_connections = Some(2);
        ids.push(engine.add_download(p).expect("enqueue").id);
    }

    let started = engine.start_queue("night").await.expect("start night queue");
    assert_eq!(started.len(), 2, "must not exceed max_concurrent=2 on initial start");

    let mut peak_active = 0usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let active = engine.active_count_in_queue("night");
        peak_active = peak_active.max(active);
        assert!(
            active <= 2,
            "queue concurrency limit violated: active={active} > max_concurrent=2"
        );

        let all_done = ids
            .iter()
            .all(|id| engine.get_download(*id).expect("get").state == DownloadState::Completed);
        if all_done {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out draining night queue"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    assert!(peak_active <= 2);
    for id in &ids {
        let s = engine.get_download(*id).expect("done");
        assert_eq!(
            compute_sha256_file(&Path::new(&s.save_dir).join(&s.filename)).expect("sha"),
            expected_hash
        );
    }

    // Wait briefly for scheduler to detect drained queue and execute PostQueueAction::Sleep.
    for _ in 0..40 {
        if !power.actions().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert_eq!(power.actions(), vec![PostQueueAction::Sleep]);

    // Verify cancellable grace timer prevents Shutdown when cancelled in time!
    let mut events = engine.subscribe_events();
    engine
        .upsert_queue(QueueConfig {
            id: "cancel-test".to_string(),
            name: "Cancel Test".to_string(),
            max_concurrent: 1,
            max_retries: 2,
            speed_limit_bps: None,
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::Shutdown,
            post_action_grace_secs: 30,
            running: false,
        })
        .expect("upsert cancel-test");

    let mut p_c = AddDownloadParams::new(server.url("/range/65536"));
    p_c.queue_id = "cancel-test".to_string();
    p_c.start_mode = StartMode::Queue;
    p_c.filename_override = Some("tiny.bin".to_string());
    engine.add_download(p_c).expect("add tiny");
    engine.start_queue("cancel-test").await.expect("start cancel-test");

    let mut saw_pending = false;
    let wait_until = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < wait_until {
        if let Ok(Ok(ServerEvent::PostQueueActionPending {
            queue_id,
            action,
            grace_secs,
        })) = tokio::time::timeout(Duration::from_millis(200), events.recv()).await
            && queue_id == "cancel-test"
        {
            assert_eq!(action, PostQueueAction::Shutdown);
            assert_eq!(grace_secs, 30);
            saw_pending = true;
            assert!(engine.cancel_post_queue_action("cancel-test"));
            break;
        }
    }
    assert!(saw_pending, "expected PostQueueActionPending event");
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        power.actions(),
        vec![PostQueueAction::Sleep],
        "cancelled Shutdown must NOT execute"
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn scheduled_queue_persists_across_restart_and_auto_starts() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("sched.db");
    let save_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let size: u64 = 128 * 1024;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);

    // Boot #1: Persist a scheduled queue due in the future (+250ms), enqueue item, shut down before it fires.
    let dl_id;
    {
        let mut cfg = EngineConfig::new(db_path.clone(), save_dir.clone());
        cfg.scheduler_tick_ms = 5000;
        let engine1 = DownloadEngine::new(cfg).expect("engine1");
        engine1
            .upsert_queue(QueueConfig {
                id: "sync".to_string(),
                name: "Synchronization Queue".to_string(),
                max_concurrent: 2,
                max_retries: 3,
                speed_limit_bps: None,
                schedule: ScheduleConfig {
                    enabled: true,
                    start_at_ms: Some(Utc::now().timestamp_millis() + 150),
                    recurring_days: Vec::new(),
                    daily_start_hhmm: None,
                    daily_stop_hhmm: None,
                },
                post_action: PostQueueAction::None,
                post_action_grace_secs: 30,
                running: false,
            })
            .expect("upsert sync schedule");

        let mut p = AddDownloadParams::new(server.url(&format!("/range/{size}")));
        p.queue_id = "sync".to_string();
        p.start_mode = StartMode::Queue;
        p.filename_override = Some("scheduled_file.bin".to_string());
        dl_id = engine1.add_download(p).expect("enqueue").id;
        engine1.shutdown_graceful().await;
    }

    tokio::time::sleep(Duration::from_millis(200)).await;

    // Boot #2: Fresh engine loads persisted schedule from SQLite and automatically starts the queue!
    let mut cfg2 = EngineConfig::new(db_path, save_dir);
    cfg2.scheduler_tick_ms = 30;
    let engine2 = DownloadEngine::new(cfg2).expect("engine2");

    let done = engine2
        .wait_for_terminal(dl_id, Duration::from_secs(10))
        .await
        .expect("scheduled download auto-completed");
    assert_eq!(done.state, DownloadState::Completed);
    assert_eq!(
        compute_sha256_file(&Path::new(&done.save_dir).join(&done.filename)).expect("sha"),
        expected_hash
    );

    engine2.shutdown_graceful().await;
}

#[tokio::test]
async fn batch_pattern_expansion_and_txt_ef2_roundtrip_download() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine =
        DownloadEngine::new(EngineConfig::new(tmp.path().join("state.db"), tmp.path().join("dl")))
            .expect("engine");

    // Expand numeric zero-padded range and verify .txt + .ef2 round-trip
    let pattern = format!("{}/range/65536?part=[01..04]", server.url(""));
    let expanded = expand_url_pattern(&pattern).expect("expand batch");
    assert_eq!(expanded.len(), 4);

    let txt = export_txt_urls(&expanded.iter().map(|i| i.url.clone()).collect::<Vec<_>>());
    assert_eq!(import_txt_urls(&txt).len(), 4);

    let ef2_entries: Vec<Ef2Entry> = expanded
        .iter()
        .enumerate()
        .map(|(idx, item)| Ef2Entry {
            url: item.url.clone(),
            referer: Some("https://example.com/gallery".to_string()),
            cookies: None,
            user_agent: None,
            description: None,
            filename: Some(format!("batch_{idx:02}.bin")),
            save_dir: None,
            username: None,
            password: None,
        })
        .collect();
    let ef2_text = export_ef2(&ef2_entries);
    let imported = import_ef2(&ef2_text).expect("import ef2");
    assert_eq!(imported, ef2_entries);

    let add_items: Vec<AddDownloadParams> = imported
        .iter()
        .map(|e| {
            let mut p = AddDownloadParams::new(e.url.clone());
            p.filename_override = e.filename.clone();
            p.start_mode = StartMode::Now;
            p
        })
        .collect();

    let added = engine.add_batch(add_items).expect("add batch");
    assert_eq!(added.len(), 4);
    for item in added {
        let done = engine
            .wait_for_terminal(item.id, Duration::from_secs(15))
            .await
            .expect("wait batch item");
        assert_eq!(done.state, DownloadState::Completed);
    }

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn antivirus_scanner_handles_clean_and_quarantines_infected_files() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let save_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let engine =
        DownloadEngine::new(EngineConfig::new(tmp.path().join("state.db"), save_dir.clone()))
            .expect("engine");

    let size: u64 = 65_536;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);

    let mock_av = compile_mock_av_exe();
    let mock_av_str = mock_av.to_string_lossy().into_owned();

    // 1. Clean scan (mock native scanner exits 0) -> download completes normally.
    engine.set_antivirus_config(AntivirusConfig {
        enabled: true,
        executable_path: Some(mock_av_str.clone()),
        args_template: vec![
            "--exit-code".to_string(),
            "0".to_string(),
            "--file".to_string(),
            "{file}".to_string(),
        ],
        quarantine_on_detect: true,
        timeout_secs: 15,
    });

    let mut p_clean = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    p_clean.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_clean.filename_override = Some("clean_app.bin".to_string());
    let d_clean = engine.add_download(p_clean).expect("add clean");
    let done_clean = engine
        .wait_for_terminal(d_clean.id, Duration::from_secs(15))
        .await
        .expect("wait clean");
    assert_eq!(done_clean.state, DownloadState::Completed);
    assert_eq!(
        compute_sha256_file(&save_dir.join("clean_app.bin")).expect("sha"),
        expected_hash
    );

    // 2. Infected scan (mock native scanner exits 2) -> download fails with AntivirusDetected & quarantines `.zingpart`!
    engine.set_antivirus_config(AntivirusConfig {
        enabled: true,
        executable_path: Some(mock_av_str),
        args_template: vec![
            "--exit-code".to_string(),
            "2".to_string(),
            "--echo".to_string(),
            "ThreatDetected:EICAR-Test-Signature".to_string(),
            "--file".to_string(),
            "{file}".to_string(),
        ],
        quarantine_on_detect: true,
        timeout_secs: 15,
    });

    let mut p_bad = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    p_bad.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    p_bad.filename_override = Some("infected_app.bin".to_string());
    let d_bad = engine.add_download(p_bad).expect("add infected");
    let done_bad = engine
        .wait_for_terminal(d_bad.id, Duration::from_secs(15))
        .await
        .expect("wait infected");

    assert_eq!(done_bad.state, DownloadState::Error);
    let err = done_bad.error.expect("antivirus error info");
    assert_eq!(err.code, ErrorCode::AntivirusDetected);
    assert!(err.message.contains("EICAR-Test-Signature"));
    assert!(
        !save_dir.join("infected_app.bin").exists(),
        "infected file must NEVER be exposed at final path"
    );
    assert!(
        save_dir.join("infected_app.bin.zingpart.zingquarantine").exists(),
        "expected infected partial file to be quarantined"
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn pause_during_running_shutdown_queue_never_triggers_post_action() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("Downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let power = Arc::new(RecordingPowerExecutor::default());
    let mut cfg = EngineConfig::new(db_path, save_dir);
    cfg.scheduler_tick_ms = 10;
    cfg.power_executor = power.clone();
    let engine = DownloadEngine::new(cfg).expect("engine");

    engine
        .upsert_queue(QueueConfig {
            id: "pause_race".to_string(),
            name: "Pause Race Queue".to_string(),
            max_concurrent: 2,
            max_retries: 0,
            speed_limit_bps: None,
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::Shutdown,
            post_action_grace_secs: 0,
            running: false,
        })
        .expect("upsert queue");

    let mut p_fast = AddDownloadParams::new(server.url("/range/65536"));
    p_fast.queue_id = "pause_race".to_string();
    p_fast.start_mode = StartMode::Queue;
    p_fast.filename_override = Some("fast.bin".to_string());
    let fast_id = engine.add_download(p_fast).expect("add fast").id;

    let mut p_slow = AddDownloadParams::new(server.url("/range/2097152"));
    p_slow.queue_id = "pause_race".to_string();
    p_slow.start_mode = StartMode::Queue;
    p_slow.speed_limit_bps = Some(32 * 1024);
    p_slow.max_connections = Some(2);
    p_slow.filename_override = Some("slow.bin".to_string());
    let slow_id = engine.add_download(p_slow).expect("add slow").id;

    engine.start_queue("pause_race").await.expect("start queue");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let fast = engine.get_download(fast_id).expect("fast");
        let slow = engine.get_download(slow_id).expect("slow");
        if fast.state == DownloadState::Completed && slow.state == DownloadState::Downloading {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for fast complete & slow downloading");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    engine.pause(slow_id).await.expect("pause slow");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        power.actions().is_empty(),
        "pausing active item in Shutdown queue must NEVER trigger post-queue power action: {:?}",
        power.actions()
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn remove_and_move_active_download_never_trigger_spurious_shutdown() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("Downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let power = Arc::new(RecordingPowerExecutor::default());
    let mut cfg = EngineConfig::new(db_path, save_dir);
    cfg.scheduler_tick_ms = 10;
    cfg.power_executor = power.clone();
    let engine = DownloadEngine::new(cfg).expect("engine");

    engine
        .upsert_queue(QueueConfig {
            id: "rm_race".to_string(),
            name: "Remove Race Queue".to_string(),
            max_concurrent: 2,
            max_retries: 0,
            speed_limit_bps: None,
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::Shutdown,
            post_action_grace_secs: 0,
            running: false,
        })
        .expect("upsert rm_race");

    engine
        .upsert_queue(QueueConfig {
            id: "other_q".to_string(),
            name: "Other Queue".to_string(),
            max_concurrent: 2,
            max_retries: 0,
            speed_limit_bps: None,
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::None,
            post_action_grace_secs: 0,
            running: false,
        })
        .expect("upsert other_q");

    // Case 1: active item removed while 1 item already completed in Shutdown queue
    let mut p_fast = AddDownloadParams::new(server.url("/range/65536"));
    p_fast.queue_id = "rm_race".to_string();
    p_fast.start_mode = StartMode::Queue;
    p_fast.filename_override = Some("fast1.bin".to_string());
    let fast1 = engine.add_download(p_fast).expect("add fast1").id;

    let mut p_slow = AddDownloadParams::new(server.url("/range/2097152"));
    p_slow.queue_id = "rm_race".to_string();
    p_slow.start_mode = StartMode::Queue;
    p_slow.speed_limit_bps = Some(32 * 1024);
    p_slow.filename_override = Some("slow1.bin".to_string());
    let slow1 = engine.add_download(p_slow).expect("add slow1").id;

    engine.start_queue("rm_race").await.expect("start rm_race");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if engine.get_download(fast1).expect("fast1").state == DownloadState::Completed
            && engine.get_download(slow1).expect("slow1").state == DownloadState::Downloading
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for case 1");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    engine.remove(slow1, true).await.expect("remove slow1");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        power.actions().is_empty(),
        "removing active item in Shutdown queue must NEVER trigger post-queue power action: {:?}",
        power.actions()
    );

    // Case 2: active item moved to another queue while 1 item already completed in Shutdown queue
    let mut p_fast2 = AddDownloadParams::new(server.url("/range/65536"));
    p_fast2.queue_id = "rm_race".to_string();
    p_fast2.start_mode = StartMode::Queue;
    p_fast2.filename_override = Some("fast2.bin".to_string());
    let fast2 = engine.add_download(p_fast2).expect("add fast2").id;

    let mut p_slow2 = AddDownloadParams::new(server.url("/range/2097152"));
    p_slow2.queue_id = "rm_race".to_string();
    p_slow2.start_mode = StartMode::Queue;
    p_slow2.speed_limit_bps = Some(32 * 1024);
    p_slow2.filename_override = Some("slow2.bin".to_string());
    let slow2 = engine.add_download(p_slow2).expect("add slow2").id;

    engine.start_queue("rm_race").await.expect("restart rm_race");
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if engine.get_download(fast2).expect("fast2").state == DownloadState::Completed
            && engine.get_download(slow2).expect("slow2").state == DownloadState::Downloading
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline2, "timed out waiting for case 2");
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    engine
        .move_download_to_queue_async(slow2, "other_q")
        .await
        .expect("move slow2");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        power.actions().is_empty(),
        "moving active item out of Shutdown queue must NEVER trigger post-queue power action: {:?}",
        power.actions()
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn post_queue_countdown_cancelled_on_queue_restart_and_new_download() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let power = Arc::new(RecordingPowerExecutor::default());
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("save dir");
    let mut cfg = EngineConfig::new(db_path, save_dir);
    cfg.power_executor = power.clone();
    cfg.scheduler_tick_ms = 25;
    let engine = DownloadEngine::new(cfg).expect("create engine");

    engine
        .upsert_queue(QueueConfig {
            id: "grace_q".to_string(),
            name: "Grace Queue".to_string(),
            max_concurrent: 2,
            max_retries: 0,
            speed_limit_bps: None,
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::Shutdown,
            post_action_grace_secs: 1,
            running: false,
        })
        .expect("upsert grace_q");

    // 1. Drain queue -> enters 1s grace countdown -> start_queue immediately cancels it.
    let mut p1 = AddDownloadParams::new(server.url("/range/32768"));
    p1.queue_id = "grace_q".to_string();
    p1.start_mode = StartMode::Queue;
    p1.filename_override = Some("g1.bin".to_string());
    let d1 = engine.add_download(p1).expect("add d1").id;
    engine.start_queue("grace_q").await.expect("start grace_q");
    assert_eq!(
        engine
            .wait_for_terminal(d1, Duration::from_secs(10))
            .await
            .expect("d1 terminal")
            .state,
        DownloadState::Completed
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    engine
        .start_queue("grace_q")
        .await
        .expect("restart grace_q cancels countdown");
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(
        power.actions().is_empty(),
        "start_queue must cancel pending post-queue countdown: {:?}",
        power.actions()
    );

    // 2. Drain queue again -> immediately add_download in same queue cancels countdown.
    let mut p2 = AddDownloadParams::new(server.url("/range/32768"));
    p2.queue_id = "grace_q".to_string();
    p2.start_mode = StartMode::Queue;
    p2.filename_override = Some("g2.bin".to_string());
    let d2 = engine.add_download(p2).expect("add d2").id;
    engine
        .start_queue("grace_q")
        .await
        .expect("start grace_q for d2");
    assert_eq!(
        engine
            .wait_for_terminal(d2, Duration::from_secs(10))
            .await
            .expect("d2 terminal")
            .state,
        DownloadState::Completed
    );
    tokio::time::sleep(Duration::from_millis(80)).await;

    let mut p3 = AddDownloadParams::new(server.url("/range/524288"));
    p3.queue_id = "grace_q".to_string();
    p3.start_mode = StartMode::Now;
    p3.speed_limit_bps = Some(32 * 1024);
    p3.filename_override = Some("g3.bin".to_string());
    let d3 = engine.add_download(p3).expect("add d3").id;
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(
        power.actions().is_empty(),
        "add_download must cancel pending post-queue countdown: {:?}",
        power.actions()
    );
    let _ = engine.remove(d3, true).await;

    engine.shutdown_graceful().await;
}
