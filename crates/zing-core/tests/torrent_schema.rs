use std::collections::HashMap;

use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;
use zing_core::engine::{DownloadEngine, EngineConfig};
use zing_core::error::CoreError;
use zing_core::storage::db::{
    PersistedDownload, PersistedTorrent, PersistedTorrentFile, StateDb,
};
use zing_ipc::{
    AddDownloadParams, AppSettings, CategoryKind, ConflictPolicy, DownloadState, ErrorCode,
    FtpMode, ProgressDelta, SeedingMode, SeedingPolicy, ServerEvent, SourceKind, TorrentSelection,
    TorrentSettings,
};

fn make_torrent_download_record(id: Uuid, save_dir: &str, ephemeral: bool) -> PersistedDownload {
    PersistedDownload {
        summary: zing_ipc::DownloadSummary {
            id,
            url: if ephemeral {
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string()
            } else {
                "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01".to_string()
            },
            source_page_url: None,
            filename: "ubuntu-24.04.iso".to_string(),
            save_dir: save_dir.to_string(),
            category: CategoryKind::Programs,
            queue_id: "main".to_string(),
            state: DownloadState::Downloading,
            total_bytes: Some(4_000_000),
            downloaded_bytes: 2_000_000,
            resumable: true,
            max_connections: 8,
            active_connections: 0,
            speed_bps: 0,
            eta_seconds: None,
            speed_limit_bps: None,
            source_kind: SourceKind::Torrent,
            etag: None,
            last_modified: None,
            expected_checksum: None,
            error: None,
            link_refresh_armed: false,
            created_at_ms: 1_700_000_000_000,
            completed_at_ms: None,
            ephemeral_session: ephemeral,
            torrent: None,
        },
        headers: HashMap::new(),
        cookies: Vec::new(),
        part_path: String::new(),
        proxy: None,
        ftp_mode: FtpMode::Passive,
        conflict_policy: ConflictPolicy::AutoRename,
        explicit_save_dir: false,
        explicit_category: false,
        ephemeral_session: ephemeral,
        media_selection: None,
    }
}

#[tokio::test]
async fn sqlite_v1_to_v2_migration_preserves_rows_and_creates_torrent_tables() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("legacy_v1.db");
    let save_dir = tmp.path().join("downloads");
    let existing_id = Uuid::now_v7();

    // Create a minimal v1 database (`PRAGMA user_version = 1`) with an existing HTTP row.
    {
        let conn = Connection::open(&db_path).expect("open raw v1 sqlite");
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
            PRAGMA user_version = 1;
            ",
        )
        .expect("seed v1 schema");

        conn.execute(
            "INSERT INTO downloads (
                id, url, filename, save_dir, part_path, category, queue_id, state,
                total_bytes, downloaded_bytes, resumable, max_connections, source_kind, created_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, 'general', 'main', 'completed', 1024, 1024, 1, 8, 'http', 123456)",
            rusqlite::params![
                existing_id.to_string(),
                "https://example.com/archive.zip",
                "archive.zip",
                save_dir.to_string_lossy().as_ref(),
                save_dir.join("archive.zip.zingpart").to_string_lossy().as_ref(),
            ],
        )
        .expect("insert v1 row");
    }

    // Open with StateDb to trigger v1 -> v2 migration.
    let db = StateDb::open_with_save_dir(&db_path, &save_dir).expect("migrate v1 -> v2");

    let summaries = db
        .load_all_download_summaries_async()
        .await
        .expect("load summaries");
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].id, existing_id);
    assert_eq!(summaries[0].filename, "archive.zip");
    assert_eq!(summaries[0].source_kind, SourceKind::Http);
    assert!(summaries[0].torrent.is_none());

    drop(db);

    // Inspect schema version, tables, and index directly.
    let conn = Connection::open(&db_path).expect("reopen migrated sqlite");
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("read user_version");
    assert!(version >= 2, "expected migrated schema version >= 2, got {version}");

    let has_torrents: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'torrents'",
            [],
            |r| r.get(0),
        )
        .expect("check torrents table");
    let has_torrent_files: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'torrent_files'",
            [],
            |r| r.get(0),
        )
        .expect("check torrent_files table");
    let has_idx: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_torrents_info_hash'",
            [],
            |r| r.get(0),
        )
        .expect("check idx_torrents_info_hash");
    assert_eq!(has_torrents, 1);
    assert_eq!(has_torrent_files, 1);
    assert_eq!(has_idx, 1);
}

#[tokio::test]
async fn torrent_crud_left_join_ephemeral_redaction_and_cascade_delete() {
    let tmp = TempDir::new().expect("tempdir");
    let db_path = tmp.path().join("torrent_v2.db");
    let save_dir = tmp.path().join("downloads");
    let db = StateDb::open_with_save_dir(&db_path, &save_dir).expect("open v2 db");

    let normal_id = Uuid::now_v7();
    let save_dir_str = save_dir.to_string_lossy().into_owned();
    let rec = make_torrent_download_record(normal_id, &save_dir_str, false);
    db.upsert_download_async(rec).await.expect("upsert download");

    let info_hash = "abcdef0123456789abcdef0123456789abcdef01".to_string();
    let torrent_meta = PersistedTorrent {
        download_id: normal_id,
        info_hash: info_hash.clone(),
        magnet_uri: Some(format!("magnet:?xt=urn:btih:{info_hash}")),
        torrent_file_path: Some("C:\\Downloads\\ubuntu.torrent".to_string()),
        seeding_policy: SeedingPolicy {
            mode: SeedingMode::SeedUntilRatio,
            ratio_limit_percent: 150,
            time_limit_secs: 7200,
        },
        seeding_active: true,
        uploaded_bytes: 1_000_000,
        seeding_elapsed_ms: 42_000,
        selected_files_only: true,
        sequential: true,
        piece_count: 16,
        piece_length: 262_144,
        private_torrent: true,
        files: vec![
            PersistedTorrentFile {
                file_index: 0,
                rel_path: "ubuntu/ubuntu.iso".to_string(),
                length_bytes: 3_500_000,
                downloaded_bytes: 1_750_000,
                selected: true,
                priority: 4,
            },
            PersistedTorrentFile {
                file_index: 1,
                rel_path: "ubuntu/README.txt".to_string(),
                length_bytes: 500_000,
                downloaded_bytes: 250_000,
                selected: false,
                priority: 1,
            },
        ],
    };

    db.upsert_torrent_metadata_async(normal_id, torrent_meta.clone())
        .await
        .expect("upsert torrent metadata");

    // Verify load_torrent_metadata_async roundtrip.
    let loaded_meta = db
        .load_torrent_metadata_async(normal_id)
        .await
        .expect("load torrent metadata")
        .expect("torrent metadata exists");
    assert_eq!(loaded_meta, torrent_meta);

    // Verify LEFT JOIN summary hydration on both list and single load.
    let summaries = db
        .load_all_download_summaries_async()
        .await
        .expect("load summaries");
    assert_eq!(summaries.len(), 1);
    let summary_torrent = summaries[0]
        .torrent
        .as_ref()
        .expect("LEFT JOIN hydrated summary.torrent");
    assert_eq!(summary_torrent.info_hash, info_hash);
    assert!(summary_torrent.seeding);
    assert_eq!(summary_torrent.uploaded_bytes, 1_000_000);
    assert_eq!(summary_torrent.ratio_percent, 50);
    assert_eq!(summary_torrent.piece_count, 16);
    assert_eq!(summary_torrent.seeding_policy.ratio_limit_percent, 150);
    assert!(summary_torrent.private_torrent);

    let full_rec = db
        .load_download_async(normal_id)
        .await
        .expect("load download")
        .expect("download exists");
    assert_eq!(full_rec.summary.torrent.as_ref(), Some(summary_torrent));

    // Verify file selection update and selected_files_only recomputation.
    db.update_torrent_file_selection_async(normal_id, &[0, 1])
        .await
        .expect("select all files");
    let after_select_all = db
        .load_torrent_metadata_async(normal_id)
        .await
        .expect("load metadata after select all")
        .expect("metadata exists after select all");
    assert!(!after_select_all.selected_files_only);
    assert!(after_select_all.files.iter().all(|f| f.selected));

    db.update_torrent_file_selection_async(normal_id, &[1])
        .await
        .expect("select single file");
    let after_select_one = db
        .load_torrent_metadata_async(normal_id)
        .await
        .expect("load metadata after select one")
        .expect("metadata exists after select one");
    assert!(after_select_one.selected_files_only);
    assert!(!after_select_one.files[0].selected);
    assert!(after_select_one.files[1].selected);

    // Verify seeding state update.
    db.update_torrent_seeding_state_async(
        normal_id,
        true,
        3_000_000,
        90_000,
        Some(SeedingPolicy {
            mode: SeedingMode::SeedUntilTime,
            ratio_limit_percent: 200,
            time_limit_secs: 1800,
        }),
    )
    .await
    .expect("update seeding state");
    let after_seeding = db
        .load_torrent_metadata_async(normal_id)
        .await
        .expect("load metadata after seeding update")
        .expect("metadata exists after seeding update");
    assert!(after_seeding.seeding_active);
    assert_eq!(after_seeding.uploaded_bytes, 3_000_000);
    assert_eq!(after_seeding.seeding_elapsed_ms, 90_000);
    assert_eq!(after_seeding.seeding_policy.mode, SeedingMode::SeedUntilTime);
    assert_eq!(after_seeding.seeding_policy.time_limit_secs, 1800);

    // Startup recovery must reset `seeding_active` back to false (0).
    db.recover_interrupted_on_startup()
        .expect("recover interrupted");
    let after_recover = db
        .load_torrent_metadata_async(normal_id)
        .await
        .expect("load metadata after recover")
        .expect("metadata exists after recover");
    assert!(!after_recover.seeding_active);

    // Duplicate info_hash detection (case-insensitive).
    let dup = db
        .find_duplicate_torrent_by_info_hash_async(&info_hash.to_ascii_uppercase())
        .await
        .expect("find duplicate");
    assert_eq!(dup, Some(normal_id));

    // Ephemeral session redaction + exclusion from duplicate lookup.
    let eph_id = Uuid::now_v7();
    let eph_rec = make_torrent_download_record(eph_id, &save_dir_str, true);
    db.upsert_download_async(eph_rec)
        .await
        .expect("upsert ephemeral download");

    let eph_hash = "0123456789abcdef0123456789abcdef01234567".to_string();
    let eph_meta = PersistedTorrent {
        download_id: eph_id,
        info_hash: eph_hash.clone(),
        magnet_uri: Some(format!("magnet:?xt=urn:btih:{eph_hash}")),
        torrent_file_path: Some("C:\\Secret\\private.torrent".to_string()),
        seeding_policy: SeedingPolicy::default(),
        seeding_active: false,
        uploaded_bytes: 0,
        seeding_elapsed_ms: 0,
        selected_files_only: false,
        sequential: false,
        piece_count: 4,
        piece_length: 65_536,
        private_torrent: false,
        files: vec![PersistedTorrentFile {
            file_index: 0,
            rel_path: "secret.bin".to_string(),
            length_bytes: 262_144,
            downloaded_bytes: 0,
            selected: true,
            priority: 1,
        }],
    };
    db.upsert_torrent_metadata_async(eph_id, eph_meta)
        .await
        .expect("upsert ephemeral torrent metadata");

    let loaded_eph = db
        .load_torrent_metadata_async(eph_id)
        .await
        .expect("load ephemeral metadata")
        .expect("ephemeral metadata exists");
    assert_eq!(loaded_eph.info_hash, "ephemeral");
    assert_eq!(loaded_eph.magnet_uri, None);
    assert_eq!(loaded_eph.torrent_file_path, None);

    assert_eq!(
        db.find_duplicate_torrent_by_info_hash_async(&eph_hash)
            .await
            .expect("lookup ephemeral real hash"),
        None
    );
    assert_eq!(
        db.find_duplicate_torrent_by_info_hash_async("ephemeral")
            .await
            .expect("lookup literal ephemeral"),
        None
    );

    // ON DELETE CASCADE removes torrents + torrent_files when the download is deleted.
    db.delete_download_async(normal_id)
        .await
        .expect("delete normal download");
    assert!(
        db.load_torrent_metadata_async(normal_id)
            .await
            .expect("check deleted torrent metadata")
            .is_none()
    );
    drop(db);

    let conn = Connection::open(&db_path).expect("open sqlite for cascade check");
    let remaining_torrents: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM torrents WHERE download_id = ?1",
            rusqlite::params![normal_id.to_string()],
            |r| r.get(0),
        )
        .expect("count remaining torrents");
    let remaining_files: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM torrent_files WHERE download_id = ?1",
            rusqlite::params![normal_id.to_string()],
            |r| r.get(0),
        )
        .expect("count remaining torrent_files");
    assert_eq!(remaining_torrents, 0);
    assert_eq!(remaining_files, 0);
}

#[tokio::test]
async fn app_settings_backward_compatibility_and_engine_validation() {
    // Legacy v1.1.0 JSON without `"torrent"` must deserialize cleanly with defaults.
    let legacy_json = r##"{
        "theme": "dark",
        "accent_hex": "#71717A",
        "locale": "en",
        "backdrop_mode": "mica",
        "reduced_motion": "system",
        "default_save_dir": "C:\\Downloads",
        "default_connections": 8,
        "auto_route_categories": true,
        "ytdlp_enabled": true
    }"##;
    let parsed: AppSettings =
        serde_json::from_str(legacy_json).expect("legacy v1.1.0 settings must deserialize");
    assert_eq!(parsed.torrent, TorrentSettings::default());
    assert_eq!(
        parsed.torrent.default_seeding_policy.mode,
        SeedingMode::SeedUntilRatio
    );
    assert_eq!(parsed.torrent.default_seeding_policy.ratio_limit_percent, 100);
    assert_eq!(parsed.torrent.default_seeding_policy.time_limit_secs, 3600);
    assert_eq!(parsed.torrent.max_peers_per_torrent, 50);
    assert!(parsed.torrent.enable_dht);
    assert!(parsed.torrent.enable_pex);
    assert!(parsed.torrent.enable_upnp);
    assert!(parsed.torrent.clipboard_capture_magnets);
    assert!(!parsed.torrent.sequential_default);

    // Engine settings clamping & persistence.
    let tmp = TempDir::new().expect("tempdir");
    let cfg = EngineConfig::new(tmp.path().join("zing.db"), tmp.path().join("downloads"));
    let engine = DownloadEngine::new(cfg).expect("start engine");

    let updated = engine
        .update_settings_async(json!({
            "torrent": {
                "default_seeding_policy": {
                    "mode": "seed_until_ratio",
                    "ratio_limit_percent": 50000,
                    "time_limit_secs": 900
                },
                "max_peers_per_torrent": 999,
                "enable_dht": false,
                "sequential_default": true
            }
        }))
        .await
        .expect("update torrent settings");
    assert_eq!(updated.torrent.max_peers_per_torrent, 200);
    assert_eq!(
        updated.torrent.default_seeding_policy.ratio_limit_percent,
        10_000
    );
    assert!(!updated.torrent.enable_dht);
    assert!(updated.torrent.sequential_default);

    let low = engine
        .update_settings_async(json!({
            "torrent": {
                "max_peers_per_torrent": 1
            }
        }))
        .await
        .expect("clamp low max_peers_per_torrent");
    assert_eq!(low.torrent.max_peers_per_torrent, 5);

    let fetched = engine.get_settings_async().await.expect("get settings");
    assert_eq!(fetched.torrent, low.torrent);

    engine.shutdown_graceful().await;
}

#[test]
fn ipc_torrent_contracts_error_mapping_and_redaction() {
    // TorrentSelection Debug must never leak raw base64 payload.
    let raw_b64 = "dDEwOmFubm91bmNlLXNlY3JldC1wYXlsb2Fk";
    let sel = TorrentSelection {
        info_hash: Some("0123456789abcdef0123456789abcdef01234567".to_string()),
        selected_file_indices: Some(vec![0, 2]),
        torrent_base64: Some(raw_b64.to_string()),
        seeding_policy: Some(SeedingPolicy::default()),
        sequential: true,
        preview_token: Some("tok-1".to_string()),
    };
    let dbg = format!("{sel:?}");
    assert!(!dbg.contains(raw_b64));
    assert!(dbg.contains(&raw_b64.len().to_string()));

    let mut params = AddDownloadParams::new("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567");
    params.torrent_selection = Some(sel);
    let params_dbg = format!("{params:?}");
    assert!(!params_dbg.contains(raw_b64));

    // Error mapping parity.
    assert_eq!(
        CoreError::TorrentMetadata("bad bencode".to_string())
            .to_error_info(1)
            .code,
        ErrorCode::TorrentMetadataFailed
    );
    assert_eq!(
        CoreError::TorrentPeer("handshake timeout".to_string())
            .to_error_info(1)
            .code,
        ErrorCode::TorrentPeerError
    );

    // ProgressDelta omits None torrent fields and serializes Some fields cleanly.
    let delta = ProgressDelta {
        id: Uuid::nil(),
        dl_bytes: 100,
        total_bytes: Some(200),
        bps: 50,
        eta_s: Some(2),
        conn: 4,
        stage_pct: None,
        total_estimated: None,
        up_bps: None,
        peers: None,
        seeds: None,
        seeding: None,
        uploaded_bytes: None,
    };
    let delta_json = serde_json::to_value(&delta).expect("serialize delta");
    assert!(delta_json.get("up_bps").is_none());
    assert!(delta_json.get("peers").is_none());

    // ServerEvent::TorrentPromptRequested wire format.
    let evt = ServerEvent::TorrentPromptRequested {
        input: "magnet:?xt=urn:btih:abcd".to_string(),
        source: "clipboard".to_string(),
        ephemeral_session: false,
    };
    let evt_json = serde_json::to_value(&evt).expect("serialize event");
    assert_eq!(evt_json["topic"], "evt.torrent_prompt_requested");
    assert_eq!(evt_json["payload"]["source"], "clipboard");
    assert_eq!(evt_json["payload"]["ephemeral_session"], false);
}
