mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use chrono::Utc;
use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_core::ipc_server::{dispatch_rpc, is_nmh_method_allowed, is_pipe_method_allowed};
use zing_core::storage::db::StateDb;
use zing_core::storage::file::compute_sha256_file;
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{
    ClientKind, CreateScheduledDownloadParams, DownloadState, ErrorCode, PostQueueAction,
    QueueConfig, ScheduleConfig, ScheduledDownloadStatus,
};

use common::{MockHttpServer, expected_sha256};

#[tokio::test]
async fn sqlite_v2_to_v3_migration_preserves_rows_and_creates_scheduled_downloads() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("legacy_v2.db");
    let save_dir = tmp.path().join("downloads");
    let existing_dl_id = Uuid::now_v7();

    {
        let conn = Connection::open(&db_path).expect("open raw v2 sqlite");
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;
            CREATE TABLE downloads (
                id TEXT PRIMARY KEY,
                url TEXT NOT NULL,
                source_page_url TEXT,
                filename TEXT NOT NULL,
                save_dir TEXT NOT NULL,
                part_path TEXT NOT NULL,
                category TEXT NOT NULL,
                queue_id TEXT NOT NULL,
                state TEXT NOT NULL,
                total_bytes INTEGER,
                downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                resumable INTEGER NOT NULL DEFAULT 0,
                max_connections INTEGER NOT NULL,
                speed_limit_bps INTEGER,
                source_kind TEXT NOT NULL,
                etag TEXT,
                last_modified TEXT,
                expected_checksum_json TEXT,
                error_json TEXT,
                headers_json TEXT NOT NULL DEFAULT '{}',
                cookies_json TEXT NOT NULL DEFAULT '[]',
                link_refresh_armed INTEGER NOT NULL DEFAULT 0,
                created_at_ms INTEGER NOT NULL,
                completed_at_ms INTEGER,
                proxy_blob BLOB,
                ftp_mode TEXT NOT NULL DEFAULT 'passive',
                conflict_policy TEXT NOT NULL DEFAULT 'auto_rename',
                explicit_save_dir INTEGER NOT NULL DEFAULT 0,
                headers_blob BLOB,
                cookies_blob BLOB,
                ephemeral_session INTEGER NOT NULL DEFAULT 0,
                explicit_category INTEGER NOT NULL DEFAULT 0,
                media_selection_json TEXT
            );
            CREATE TABLE segments (
                download_id TEXT NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
                seg_index INTEGER NOT NULL,
                start_byte INTEGER NOT NULL,
                current_byte INTEGER NOT NULL,
                end_byte INTEGER NOT NULL,
                PRIMARY KEY (download_id, seg_index)
            );
            CREATE TABLE torrents (
                download_id TEXT PRIMARY KEY REFERENCES downloads(id) ON DELETE CASCADE,
                info_hash TEXT NOT NULL,
                magnet_uri TEXT,
                torrent_file_path TEXT,
                seeding_policy_json TEXT NOT NULL,
                seeding_active INTEGER NOT NULL DEFAULT 0,
                uploaded_bytes INTEGER NOT NULL DEFAULT 0,
                seeding_elapsed_ms INTEGER NOT NULL DEFAULT 0,
                selected_files_only INTEGER NOT NULL DEFAULT 1,
                sequential INTEGER NOT NULL DEFAULT 0,
                piece_count INTEGER NOT NULL DEFAULT 0,
                piece_length INTEGER NOT NULL DEFAULT 0,
                private_torrent INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE torrent_files (
                download_id TEXT NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
                file_index INTEGER NOT NULL,
                rel_path TEXT NOT NULL,
                length_bytes INTEGER NOT NULL,
                downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                selected INTEGER NOT NULL DEFAULT 1,
                priority INTEGER NOT NULL DEFAULT 1,
                PRIMARY KEY (download_id, file_index)
            );
            CREATE TABLE categories (
                id TEXT PRIMARY KEY,
                rule_json TEXT NOT NULL,
                priority INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE queues (
                id TEXT PRIMARY KEY,
                config_json TEXT NOT NULL
            );
            CREATE TABLE credentials (
                scope TEXT NOT NULL,
                host TEXT NOT NULL,
                realm TEXT NOT NULL DEFAULT '',
                scheme TEXT,
                domain TEXT,
                username TEXT NOT NULL,
                secret_blob BLOB NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                PRIMARY KEY (scope, host, realm)
            );
            CREATE TABLE settings (
                key TEXT PRIMARY KEY,
                value_json TEXT NOT NULL
            );
            CREATE TABLE grabber_projects (
                id TEXT PRIMARY KEY,
                config_json TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE grabber_assets (
                project_id TEXT NOT NULL REFERENCES grabber_projects(id) ON DELETE CASCADE,
                url TEXT NOT NULL,
                asset_json TEXT NOT NULL,
                PRIMARY KEY (project_id, url)
            );
            CREATE TABLE sync_items (
                id TEXT PRIMARY KEY,
                item_json TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL DEFAULT 0
            );
            PRAGMA user_version = 2;
            ",
        )
        .expect("create v2 schema");

        conn.execute(
            "INSERT INTO downloads (
                id, url, filename, save_dir, part_path, category, queue_id, state,
                total_bytes, downloaded_bytes, resumable, max_connections, source_kind, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'compressed', 'main', 'completed', 1024, 1024, 1, 4, 'http', 1700000000000)",
            rusqlite::params![
                existing_dl_id.to_string(),
                "https://example.com/archive.zip",
                "archive.zip",
                save_dir.to_string_lossy().as_ref(),
                save_dir.join("archive.zip.zingpart").to_string_lossy().as_ref(),
            ],
        )
        .expect("insert v2 download");

        conn.execute(
            "INSERT INTO torrents (download_id, info_hash, seeding_policy_json) VALUES (?1, 'deadbeef', '{\"mode\":\"stop_at100\"}')",
            rusqlite::params![existing_dl_id.to_string()],
        )
        .expect("insert v2 torrent");

        let custom_q = QueueConfig {
            id: "custom-v2".to_string(),
            name: "Custom V2 Queue".to_string(),
            max_concurrent: 3,
            max_retries: 4,
            speed_limit_bps: None,
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::None,
            post_action_grace_secs: 30,
            running: false,
        };
        conn.execute(
            "INSERT INTO queues (id, config_json) VALUES (?1, ?2)",
            rusqlite::params![
                custom_q.id,
                serde_json::to_string(&custom_q).expect("serialize queue")
            ],
        )
        .expect("insert v2 queue");
    }

    let db = StateDb::open_with_save_dir(&db_path, &save_dir).expect("migrate v2 -> v3");
    let summaries = db
        .load_all_download_summaries_async()
        .await
        .expect("load summaries");
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].id, existing_dl_id);
    assert!(summaries[0].torrent.is_some());

    let queues = db.list_queues_async().await.expect("list queues");
    assert!(queues.iter().any(|q| q.id == "custom-v2"));

    drop(db);

    let conn = Connection::open(&db_path).expect("reopen migrated v4 db");
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("user_version");
    assert!(version >= 4, "expected schema version >= 4, got {version}");

    let has_table: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'scheduled_downloads'",
            [],
            |r| r.get(0),
        )
        .expect("table count");
    let has_idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_scheduled_downloads_status_at'",
            [],
            |r| r.get(0),
        )
        .expect("index count");
    assert_eq!(has_table, 1);
    assert_eq!(has_idx, 1);
}

#[tokio::test]
async fn standalone_scheduled_download_triggers_once_and_enforces_speed_limit() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("standalone.db");
    let save_dir = tmp.path().join("dl");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let mut cfg = EngineConfig::new(db_path.clone(), save_dir.clone());
    cfg.scheduler_tick_ms = 50;
    let engine = DownloadEngine::new(cfg).expect("engine");

    // 256 KiB payload capped at 128 KiB/s (131_072 B/s)
    let size: u64 = 256 * 1024;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);
    let url = server.url(&format!("/range/{size}"));
    let scheduled_at_ms = Utc::now().timestamp_millis() + 450;

    let scheduled = engine
        .schedule_download_async(CreateScheduledDownloadParams {
            queue_id: "main".to_string(),
            url,
            scheduled_at_ms,
            speed_limit_bps: Some(131_072),
        })
        .await
        .expect("schedule download");
    assert_eq!(scheduled.status, ScheduledDownloadStatus::Pending);
    assert_eq!(scheduled.speed_limit_bps, Some(131_072));

    // Before the deadline, no download row should be materialized yet.
    tokio::time::sleep(Duration::from_millis(100)).await;
    if Utc::now().timestamp_millis() + 30 < scheduled_at_ms {
        let early_list = engine.list_downloads().expect("list early downloads");
        assert!(
            early_list.is_empty(),
            "download must stay uncreated before scheduled_at_ms"
        );
    }

    // Wait for scheduled_downloads row to transition to Triggered.
    let started_at = Instant::now();
    let dl_id = loop {
        let items = engine
            .list_scheduled_downloads_async(Some("main".to_string()))
            .await
            .expect("list scheduled");
        let item = items.into_iter().find(|i| i.id == scheduled.id).expect("item");
        if item.status == ScheduledDownloadStatus::Triggered {
            break Uuid::parse_str(item.download_id.as_deref().expect("download_id"))
                .expect("uuid");
        }
        assert!(
            started_at.elapsed() < Duration::from_secs(5),
            "timed out waiting for scheduled download trigger"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    let done = engine
        .wait_for_terminal(dl_id, Duration::from_secs(15))
        .await
        .expect("wait terminal");
    let elapsed_after_trigger = started_at.elapsed();
    assert_eq!(done.state, DownloadState::Completed);
    assert_eq!(done.speed_limit_bps, Some(131_072));
    assert!(
        elapsed_after_trigger >= Duration::from_millis(900),
        "expected speed limit (128 KiB/s on 256 KiB) to throttle transfer; elapsed={elapsed_after_trigger:?}"
    );
    assert_eq!(
        compute_sha256_file(&Path::new(&done.save_dir).join(&done.filename)).expect("sha"),
        expected_hash
    );

    engine.shutdown_graceful().await;

    // Restart engine on the same DB -> zero duplicate downloads created.
    let mut cfg2 = EngineConfig::new(db_path, save_dir);
    cfg2.scheduler_tick_ms = 50;
    let engine2 = DownloadEngine::new(cfg2).expect("engine2");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let all_downloads = engine2.list_downloads().expect("list after restart");
    assert_eq!(
        all_downloads.len(),
        1,
        "restarting engine must not duplicate an already triggered scheduled download"
    );
    engine2.shutdown_graceful().await;
}

#[tokio::test]
async fn scheduled_download_paired_with_scheduled_window_waits_until_window_active() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let mut cfg = EngineConfig::new(tmp.path().join("paired.db"), tmp.path().join("dl"));
    cfg.scheduler_tick_ms = 40;
    let engine = DownloadEngine::new(cfg).expect("engine");

    let window_start_ms = Utc::now().timestamp_millis() + 1_800;
    // Queue has an active window starting 1800ms in the future -> currently Inactive.
    engine
        .upsert_queue_async(QueueConfig {
            id: "paired-q".to_string(),
            name: "Paired Queue".to_string(),
            max_concurrent: 2,
            max_retries: 3,
            speed_limit_bps: None,
            schedule: ScheduleConfig {
                enabled: true,
                start_at_ms: Some(window_start_ms),
                recurring_days: Vec::new(),
                daily_start_hhmm: None,
                daily_stop_hhmm: None,
            },
            post_action: PostQueueAction::None,
            post_action_grace_secs: 30,
            running: false,
        })
        .await
        .expect("upsert paired queue");

    let size: u64 = 128 * 1024;
    let expected_hash = expected_sha256(0xDEAD_BEEF_1337_C0DE, size);
    let scheduled = engine
        .schedule_download_async(CreateScheduledDownloadParams {
            queue_id: "paired-q".to_string(),
            url: server.url(&format!("/range/{size}")),
            scheduled_at_ms: Utc::now().timestamp_millis() + 300,
            speed_limit_bps: None,
        })
        .await
        .expect("schedule paired download");

    // Wait until scheduled_at_ms triggers while window is still Inactive.
    let wait_start = Instant::now();
    let dl_id = loop {
        let items = engine
            .list_scheduled_downloads_async(Some("paired-q".to_string()))
            .await
            .expect("list");
        let item = items.into_iter().find(|i| i.id == scheduled.id).expect("item");
        if item.status == ScheduledDownloadStatus::Triggered {
            break Uuid::parse_str(item.download_id.as_deref().expect("download_id"))
                .expect("uuid");
        }
        assert!(wait_start.elapsed() < Duration::from_secs(3));
        tokio::time::sleep(Duration::from_millis(25)).await;
    };

    // Must remain Queued (not started prematurely outside the queue's Scheduled Window).
    tokio::time::sleep(Duration::from_millis(250)).await;
    let parked = engine.get_download_async(dl_id).await.expect("get parked");
    assert_eq!(
        parked.state,
        DownloadState::Queued,
        "download triggered during inactive Scheduled Window must stay Queued"
    );
    assert_eq!(engine.active_count_in_queue("paired-q"), 0);

    // Once start_at_ms arrives, Scheduled Window becomes Active and completes the download.
    let done = engine
        .wait_for_terminal(dl_id, Duration::from_secs(10))
        .await
        .expect("wait completion");
    assert_eq!(done.state, DownloadState::Completed);
    assert_eq!(
        compute_sha256_file(&Path::new(&done.save_dir).join(&done.filename)).expect("sha"),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn scheduler_validation_and_rpc_security_boundary() {
    // 1. Security: scheduler.* RPCs must NOT be exposed to NMH or external pipe clients.
    for method in [
        "scheduler.list_downloads",
        "scheduler.schedule_download",
        "scheduler.cancel_download",
    ] {
        assert!(!is_nmh_method_allowed(method), "{method} must be blocked on NMH");
        assert!(
            !is_pipe_method_allowed(ClientKind::NmhChrome, method),
            "{method} must be blocked on NmhChrome pipe"
        );
        assert!(
            !is_pipe_method_allowed(ClientKind::NmhFirefox, method),
            "{method} must be blocked on NmhFirefox pipe"
        );
        assert!(
            !is_pipe_method_allowed(ClientKind::Cli, method),
            "{method} must be UI-only"
        );
    }

    let tmp = TempDir::new().expect("tmp");
    let engine = DownloadEngine::new(EngineConfig::new(
        tmp.path().join("sec.db"),
        tmp.path().join("dl"),
    ))
    .expect("engine");

    // 2. Reject past timestamps, empty URLs, unsupported schemes, and missing queues.
    let future_ms = Utc::now().timestamp_millis() + 60_000;
    let past_ms = Utc::now().timestamp_millis() - 5_000;

    let err_empty = engine
        .schedule_download_async(CreateScheduledDownloadParams {
            queue_id: "main".to_string(),
            url: "   ".to_string(),
            scheduled_at_ms: future_ms,
            speed_limit_bps: None,
        })
        .await
        .expect_err("empty URL must fail");
    assert_eq!(err_empty.to_error_info(0).code, ErrorCode::InvalidParams);

    let err_scheme = engine
        .schedule_download_async(CreateScheduledDownloadParams {
            queue_id: "main".to_string(),
            url: "file:///C:/secret.txt".to_string(),
            scheduled_at_ms: future_ms,
            speed_limit_bps: None,
        })
        .await
        .expect_err("unsupported scheme must fail");
    assert_eq!(err_scheme.to_error_info(0).code, ErrorCode::InvalidParams);

    let err_past = engine
        .schedule_download_async(CreateScheduledDownloadParams {
            queue_id: "main".to_string(),
            url: "https://example.com/file.zip".to_string(),
            scheduled_at_ms: past_ms,
            speed_limit_bps: None,
        })
        .await
        .expect_err("past timestamp must fail");
    assert_eq!(err_past.to_error_info(0).code, ErrorCode::InvalidParams);

    let err_queue = engine
        .schedule_download_async(CreateScheduledDownloadParams {
            queue_id: "nonexistent".to_string(),
            url: "https://example.com/file.zip".to_string(),
            scheduled_at_ms: future_ms,
            speed_limit_bps: None,
        })
        .await
        .expect_err("missing queue must fail");
    assert_eq!(err_queue.to_error_info(0).code, ErrorCode::NotFound);

    // 3. UI dispatch_rpc roundtrip (schedule -> list -> cancel)
    let started_at = Instant::now();
    let shutdown = CancellationToken::new();
    let created = dispatch_rpc(
        &engine,
        "scheduler.schedule_download",
        json!({
            "queue_id": "main",
            "url": "https://example.com/future.iso",
            "scheduled_at_ms": future_ms,
            "speed_limit_bps": 262144
        }),
        started_at,
        &shutdown,
    )
    .await
    .expect("dispatch schedule");
    let item_id = created["item"]["id"].as_str().expect("id").to_string();

    let listed = dispatch_rpc(
        &engine,
        "scheduler.list_downloads",
        json!({ "queue_id": "main" }),
        started_at,
        &shutdown,
    )
    .await
    .expect("dispatch list");
    assert_eq!(listed["items"].as_array().expect("arr").len(), 1);

    dispatch_rpc(
        &engine,
        "scheduler.cancel_download",
        json!({ "id": item_id }),
        started_at,
        &shutdown,
    )
    .await
    .expect("dispatch cancel");

    let listed_after = dispatch_rpc(
        &engine,
        "scheduler.list_downloads",
        json!({ "queue_id": "main" }),
        started_at,
        &shutdown,
    )
    .await
    .expect("dispatch list after cancel");
    assert!(listed_after["items"].as_array().expect("arr").is_empty());

    engine.shutdown_graceful().await;
}
