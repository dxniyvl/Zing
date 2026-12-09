use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_core::engine::{DownloadEngine, EngineConfig};
use zing_core::ipc_server::{
    dispatch_rpc, is_nmh_method_allowed, serve_named_pipe_for_test as serve_named_pipe,
};
use zing_ipc::{
    ClientKind, ConflictPolicy, ExtInterceptAction, ExtInterceptParams, PipeClient, ServerEvent,
};

#[tokio::test]
async fn ext_intercept_torrent_and_magnet_emit_prompt_and_respect_bypass_and_incognito() {
    let tmp = TempDir::new().expect("temp dir");
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let cfg = EngineConfig::new(db_path.clone(), save_dir.clone());
    let engine = DownloadEngine::new(cfg).expect("engine");
    dispatch_rpc(
        &engine,
        "settings.update",
        json!({ "bypass_domains": ["ignored.example"] }),
        std::time::Instant::now(),
        &CancellationToken::new(),
    )
    .await
    .expect("update bypass_domains");
    let mut events = engine.subscribe_events();

    // 1. magnet: click with ui_behavior="prompt_dialog" & ephemeral_session=true emits TorrentPromptRequested + FocusUi
    let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=IncognitoUbuntu";
    let res = engine
        .ext_intercept_download_async(ExtInterceptParams {
            url: magnet.to_string(),
            final_url: None,
            method: "GET".to_string(),
            tab_url: Some("https://tracker.example.org/release".to_string()),
            tab_title: Some("Release Page".to_string()),
            referrer: Some("https://tracker.example.org/release".to_string()),
            mime_type: None,
            suggested_filename: None,
            content_length: None,
            user_agent: None,
            request_headers: HashMap::new(),
            cookies: vec![],
            ephemeral_session: true,
            ui_behavior: "prompt_dialog".to_string(),
        })
        .await
        .expect("intercept magnet");
    assert_eq!(res.action, ExtInterceptAction::TakeOver);
    assert_eq!(res.download_id, None);
    assert_eq!(res.reason.as_deref(), Some("torrent_prompt"));

    let mut saw_prompt = false;
    let mut saw_focus = false;
    for _ in 0..8 {
        let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(250), events.recv()).await
        else {
            break;
        };
        match ev {
            ServerEvent::TorrentPromptRequested {
                input,
                source,
                ephemeral_session,
            } => {
                assert_eq!(input, magnet);
                assert_eq!(source, "extension");
                assert!(ephemeral_session);
                saw_prompt = true;
            }
            ServerEvent::FocusUi { window } => {
                assert_eq!(window, "main");
                saw_focus = true;
            }
            _ => {}
        }
        if saw_prompt && saw_focus {
            break;
        }
    }
    assert!(saw_prompt, "expected TorrentPromptRequested event");
    assert!(saw_focus, "expected FocusUi(main) event");

    // 2. .torrent download via MIME application/x-bittorrent also emits TorrentPromptRequested
    let torrent_dl = engine
        .ext_intercept_download_async(ExtInterceptParams {
            url: "https://cdn.example.org/get?id=77".to_string(),
            final_url: None,
            method: "GET".to_string(),
            tab_url: Some("https://cdn.example.org/list".to_string()),
            tab_title: None,
            referrer: None,
            mime_type: Some("application/x-bittorrent".to_string()),
            suggested_filename: Some("distro.torrent".to_string()),
            content_length: Some(32_000),
            user_agent: None,
            request_headers: HashMap::new(),
            cookies: vec![],
            ephemeral_session: false,
            ui_behavior: "prompt_dialog".to_string(),
        })
        .await
        .expect("intercept .torrent mime");
    assert_eq!(torrent_dl.action, ExtInterceptAction::TakeOver);
    assert_eq!(torrent_dl.reason.as_deref(), Some("torrent_prompt"));

    // 3. Bypassed domain (either URL host or originating tab host on magnet:) returns Ignore
    let bypassed_magnet = engine
        .ext_intercept_download_async(ExtInterceptParams {
            url: magnet.to_string(),
            final_url: None,
            method: "GET".to_string(),
            tab_url: Some("https://sub.ignored.example/item".to_string()),
            tab_title: None,
            referrer: None,
            mime_type: None,
            suggested_filename: None,
            content_length: None,
            user_agent: None,
            request_headers: HashMap::new(),
            cookies: vec![],
            ephemeral_session: false,
            ui_behavior: "prompt_dialog".to_string(),
        })
        .await
        .expect("bypassed magnet");
    assert_eq!(bypassed_magnet.action, ExtInterceptAction::Ignore);
    assert_eq!(bypassed_magnet.reason.as_deref(), Some("bypass_domain"));

    // 4. Confirm ephemeral/prompted intercepts wrote zero torrent rows into state.db
    engine.shutdown_graceful().await;
    let conn = Connection::open(&db_path).expect("open sqlite");
    let dl_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM downloads", [], |r| r.get(0))
        .expect("count downloads");
    let tor_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM torrents", [], |r| r.get(0))
        .expect("count torrents");
    assert_eq!(dl_count, 0);
    assert_eq!(tor_count, 0);
}

#[cfg(windows)]
#[tokio::test]
async fn nmh_pipe_security_boundaries_and_ephemeral_download_add() {
    let tmp = TempDir::new().expect("temp dir");
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).expect("mkdir");

    let cfg = EngineConfig::new(db_path.clone(), save_dir.clone());
    let engine = Arc::new(DownloadEngine::new(cfg).expect("engine"));
    let pipe_name = format!(r"\\.\pipe\zing-tor-nmh-{}", Uuid::now_v7());
    let shutdown = CancellationToken::new();

    let srv_engine = engine.clone();
    let srv_pipe = pipe_name.clone();
    let srv_cancel = shutdown.clone();
    let srv = tokio::spawn(async move {
        let _ = serve_named_pipe(srv_pipe, srv_engine, srv_cancel).await;
    });
    tokio::time::sleep(Duration::from_millis(40)).await;

    let client = PipeClient::new_for_test(pipe_name);

    // NMH allowlist permits ext.intercept_download & download.add, never torrent.* / settings.* / open_torrent_inputs
    assert!(is_nmh_method_allowed("ext.intercept_download"));
    assert!(!is_nmh_method_allowed("torrent.preview"));
    assert!(!is_nmh_method_allowed("torrent.start_seeding"));
    assert!(!is_nmh_method_allowed("system.open_torrent_inputs"));

    for disallowed in [
        "torrent.preview",
        "torrent.set_file_selection",
        "torrent.start_seeding",
        "torrent.stop_seeding",
        "system.open_torrent_inputs",
        "settings.get",
    ] {
        let err = client
            .call(ClientKind::NmhChrome, disallowed, json!({}))
            .await
            .expect_err(&format!("NMH must reject {disallowed}"));
        assert!(err.to_string().contains("not permitted"));
    }

    // NmhChrome & NmhFirefox cannot override save_dir or set conflict_policy=Overwrite
    for nmh_client in [ClientKind::NmhChrome, ClientKind::NmhFirefox] {
        let dir_err = client
            .call(
                nmh_client,
                "download.add",
                json!({
                    "url": "https://example.test/file.torrent",
                    "save_dir_override": save_dir.to_string_lossy(),
                    "start_mode": "paused",
                    "ephemeral_session": true
                }),
            )
            .await
            .expect_err("NMH save_dir_override must fail");
        assert!(dir_err.to_string().contains("save_dir_override"));

        let ow_err = client
            .call(
                nmh_client,
                "download.add",
                json!({
                    "url": "https://example.test/file.torrent",
                    "conflict_policy": ConflictPolicy::Overwrite,
                    "start_mode": "paused"
                }),
            )
            .await
            .expect_err("NMH overwrite must fail");
        assert!(ow_err.to_string().contains("overwrite"));
    }

    // NmhFirefox download.add must reject HTTP .torrent URLs (must go through prompt_dialog)
    let tor_err = client
        .call(
            ClientKind::NmhFirefox,
            "download.add",
            json!({
                "url": "https://example.test/private.torrent",
                "start_mode": "paused"
            }),
        )
        .await
        .expect_err("NMH download.add must reject .torrent URL");
    assert!(tor_err.to_string().contains("not permitted"));

    // Ephemeral session download.add from NmhFirefox redacts URL, headers, cookies & source_page_url in SQLite
    let add_res = client
        .call(
            ClientKind::NmhFirefox,
            "download.add",
            json!({
                "url": "https://example.test/private.bin?token=secret",
                "source_page_url": "https://private-tracker.test/secret",
                "headers": { "Authorization": "Bearer topsecret" },
                "cookies": [{ "name": "sid", "value": "cookie123", "domain": "example.test", "path": "/", "secure": true, "http_only": true }],
                "start_mode": "paused",
                "ephemeral_session": true
            }),
        )
        .await
        .expect("ephemeral add from Firefox NMH");
    let item_id = add_res["item"]["id"].as_str().expect("item id").to_string();

    // ext.intercept_download with magnet: and ui_behavior='auto_start' must still prompt, never auto-start
    let auto_mag = client
        .call(
            ClientKind::NmhFirefox,
            "ext.intercept_download",
            json!({
                "url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=AutoStartBlocked",
                "ui_behavior": "auto_start"
            }),
        )
        .await
        .expect("ext.intercept_download magnet auto_start");
    assert_eq!(auto_mag["action"], "take_over");
    assert_eq!(auto_mag["reason"], "torrent_prompt");
    assert!(auto_mag["download_id"].is_null());

    shutdown.cancel();
    let _ = srv.await;
    engine.shutdown_graceful().await;

    use rusqlite::OptionalExtension;
    let conn = Connection::open(&db_path).expect("open sqlite");
    let row: Option<String> = conn
        .query_row(
            "SELECT url FROM downloads WHERE id = ?1",
            [&item_id],
            |r| r.get(0),
        )
        .optional()
        .expect("query ephemeral download row");
    assert!(
        row.is_none(),
        "ephemeral download must not be persisted to SQLite downloads table, got {row:?}"
    );
}
