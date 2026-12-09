mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use zing_core::engine::segment::{SegmentPool, validate_persisted_segments};
use zing_core::net::probe::sanitize_windows_filename;
use zing_core::storage::file::{compute_sha256_file, part_path_for, to_windows_extended_path};
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{
    AddDownloadParams, DomainScope, DownloadState, GrabberProject, GrabberRunState,
    GrabberTemplate, PeriodicSyncConfig, ProxyConfig, ProxyKind, QueueConfig, SegmentSpan,
    StartMode, SyncFrequency, SyncTrackedUrl, TelemetryMode,
};

use common::{MockHttpServer, expected_sha256};

const RANGE_SEED: u64 = 0xDEAD_BEEF_1337_C0DE;

fn test_engine(tmp: &TempDir) -> DownloadEngine {
    let mut cfg = EngineConfig::new(
        tmp.path().join("state.db"),
        tmp.path().join("downloads"),
    );
    cfg.checkpoint_interval_ms = 50;
    cfg.retry_base_delay_ms = 20;
    cfg.scheduler_tick_ms = 50;
    DownloadEngine::new(cfg).expect("create engine")
}

/// Lightweight mock HTTP server with custom routes, ETag / `304 Not Modified`, and request counters.
struct MiniSiteServer {
    addr: SocketAddr,
    shutdown: CancellationToken,
    routes: Arc<RwLock<HashMap<String, (String, String, Vec<u8>)>>>, // path -> (content_type, etag, body)
    get_hits: Arc<AtomicU32>,
    head_hits: Arc<AtomicU32>,
}

impl MiniSiteServer {
    async fn start(initial: HashMap<String, (String, String, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let shutdown = CancellationToken::new();
        let routes = Arc::new(RwLock::new(initial));
        let get_hits = Arc::new(AtomicU32::new(0));
        let head_hits = Arc::new(AtomicU32::new(0));

        let sh = shutdown.clone();
        let rt = routes.clone();
        let gh = get_hits.clone();
        let hh = head_hits.clone();

        tokio::spawn(async move {
            loop {
                let accept = tokio::select! {
                    _ = sh.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((mut stream, _)) = accept else {
                    break;
                };
                let rt_c = rt.clone();
                let gh_c = gh.clone();
                let hh_c = hh.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let mut lines = req_str.lines();
                    let first = lines.next().unwrap_or("");
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("GET");
                    let raw_path = parts.next().unwrap_or("/");
                    let path = raw_path.split('?').next().unwrap_or("/");

                    let mut if_none_match: Option<String> = None;
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':')
                            && k.trim().eq_ignore_ascii_case("if-none-match")
                        {
                            if_none_match = Some(v.trim().to_string());
                        }
                    }

                    if method == "HEAD" {
                        hh_c.fetch_add(1, Ordering::Relaxed);
                    } else {
                        gh_c.fetch_add(1, Ordering::Relaxed);
                    }

                    let map = rt_c.read().await;
                    let Some((ct, etag, body)) = map.get(path) else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                        return;
                    };

                    if if_none_match.as_deref() == Some(etag.as_str()) {
                        let resp = format!(
                            "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                        return;
                    }

                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nETag: {etag}\r\nLast-Modified: Mon, 01 Jan 2026 00:00:00 GMT\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(header.as_bytes()).await;
                    if method != "HEAD" {
                        let _ = stream.write_all(body).await;
                    }
                });
            }
        });

        Self {
            addr,
            shutdown,
            routes,
            get_hits,
            head_hits,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

impl Drop for MiniSiteServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[tokio::test]
async fn grabber_offline_mirror_rewrites_html_css_respects_robots_and_304_sync() {
    let mut routes = HashMap::new();
    routes.insert(
        "/robots.txt".to_string(),
        (
            "text/plain".to_string(),
            "\"r1\"".to_string(),
            b"User-agent: *\nDisallow: /secret/\n".to_vec(),
        ),
    );
    routes.insert(
        "/".to_string(),
        (
            "text/html; charset=utf-8".to_string(),
            "\"idx-1\"".to_string(),
            br#"<!doctype html><html><head><link rel="stylesheet" href="/assets/style.css"></head>
<body>
  <a href="/docs/guide.html">Guide</a>
  <a href="/secret/hidden.html">Hidden</a>
  <img src="/assets/logo.png">
  <a href="/files/oversized.bin">Big</a>
  <a href="https://external.invalid/out.html">External</a>
</body></html>"#
                .to_vec(),
        ),
    );
    routes.insert(
        "/docs/guide.html".to_string(),
        (
            "text/html; charset=utf-8".to_string(),
            "\"guide-1\"".to_string(),
            br#"<html><body><a href="/">Home</a><img src="/assets/logo.png"></body></html>"#
                .to_vec(),
        ),
    );
    routes.insert(
        "/secret/hidden.html".to_string(),
        (
            "text/html".to_string(),
            "\"sec-1\"".to_string(),
            b"<html><body>SECRET</body></html>".to_vec(),
        ),
    );
    routes.insert(
        "/assets/style.css".to_string(),
        (
            "text/css".to_string(),
            "\"css-1\"".to_string(),
            br#"body { background: url("/assets/bg.png"); }"#.to_vec(),
        ),
    );
    routes.insert(
        "/assets/logo.png".to_string(),
        (
            "image/png".to_string(),
            "\"logo-1\"".to_string(),
            vec![0x89, 0x50, 0x4E, 0x47, 1, 2, 3, 4],
        ),
    );
    routes.insert(
        "/assets/bg.png".to_string(),
        (
            "image/png".to_string(),
            "\"bg-1\"".to_string(),
            vec![0x89, 0x50, 0x4E, 0x47, 9, 8, 7, 6],
        ),
    );
    routes.insert(
        "/files/oversized.bin".to_string(),
        (
            "application/octet-stream".to_string(),
            "\"big-1\"".to_string(),
            vec![0xAA; 16 * 1024],
        ),
    );

    let site = MiniSiteServer::start(routes).await;
    let tmp = TempDir::new().expect("tmp");
    let engine = test_engine(&tmp);
    let mirror_dir = tmp.path().join("mirror_out");

    let proj = GrabberProject {
        id: "proj-mirror-1".to_string(),
        name: "Offline Site Mirror".to_string(),
        start_url: site.url("/"),
        save_dir: mirror_dir.to_string_lossy().into_owned(),
        template: GrabberTemplate::OfflineMirror,
        max_depth: 2,
        domain_scope: DomainScope::SameDomain,
        external_max_depth: 0,
        include_extensions: Vec::new(),
        exclude_extensions: Vec::new(),
        include_mime_patterns: Vec::new(),
        exclude_mime_patterns: Vec::new(),
        min_file_bytes: None,
        max_file_bytes: Some(8192), // Exclude oversized.bin (16 KiB)
        respect_robots_txt: true,
        concurrency: 4,
        request_delay_ms: 0,
        max_files: 100,
        rewrite_links_offline: true,
        sync: PeriodicSyncConfig {
            enabled: true,
            frequency: SyncFrequency::Hourly,
            last_sync_ms: None,
            next_sync_ms: None,
        },
        state: GrabberRunState::Idle,
        pages_crawled: 0,
        assets_matched: 0,
        assets_downloaded: 0,
        assets_skipped_unchanged: 0,
        last_error: None,
        created_at_ms: 0,
        last_run_at_ms: None,
    };

    engine
        .upsert_grabber_project_async(proj)
        .await
        .expect("save grabber project");

    // First crawl: downloads pages & assets and rewrites links to relative local paths
    let report1 = engine
        .run_grabber_project_async("proj-mirror-1")
        .await
        .expect("run grabber 1");
    assert_eq!(report1.state, GrabberRunState::Completed);
    assert!(report1.assets_downloaded >= 5, "report1={report1:?}");
    assert!(report1.links_rewritten >= 4, "expected HTML & CSS links rewritten");

    // Verify robots.txt blocked /secret/hidden.html and max_file_bytes blocked /files/oversized.bin
    assert!(!mirror_dir.join("secret").join("hidden.html").exists());
    assert!(!mirror_dir.join("files").join("oversized.bin").exists());

    // Verify mirrored HTML & CSS files exist and contain relative links
    let index_html = std::fs::read_to_string(mirror_dir.join("index.html")).expect("read index");
    assert!(index_html.contains(r#"href="assets/style.css""#), "index={index_html}");
    assert!(index_html.contains(r#"href="docs/guide.html""#), "index={index_html}");
    assert!(index_html.contains(r#"src="assets/logo.png""#), "index={index_html}");

    let guide_html =
        std::fs::read_to_string(mirror_dir.join("docs").join("guide.html")).expect("read guide");
    assert!(guide_html.contains(r#"src="../assets/logo.png""#), "guide={guide_html}");
    assert!(guide_html.contains(r#"href="../index.html""#), "guide={guide_html}");

    let style_css =
        std::fs::read_to_string(mirror_dir.join("assets").join("style.css")).expect("read css");
    assert!(style_css.contains(r#"url("bg.png")"#), "css={style_css}");

    // Second crawl (Periodic Sync): server returns `304 Not Modified` on `If-None-Match` -> zero re-downloads!
    let report2 = engine
        .run_grabber_project_async("proj-mirror-1")
        .await
        .expect("run grabber 2");
    assert_eq!(report2.state, GrabberRunState::Completed);
    assert_eq!(report2.assets_downloaded, 0, "no files should re-download on 304");
    assert!(
        report2.assets_skipped_unchanged >= 5,
        "all cached assets should be skipped via 304"
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn periodic_url_sync_uses_etag_and_head_checks_to_download_only_updates() {
    let v1_body = b"release-version-1-payload".to_vec();
    let v2_body = b"release-version-2-updated-payload-longer".to_vec();

    let mut routes = HashMap::new();
    routes.insert(
        "/latest.bin".to_string(),
        (
            "application/octet-stream".to_string(),
            "\"v1-etag\"".to_string(),
            v1_body.clone(),
        ),
    );

    let site = MiniSiteServer::start(routes).await;
    let tmp = TempDir::new().expect("tmp");
    let engine = test_engine(&tmp);
    let sync_dir = tmp.path().join("synced");

    let item = SyncTrackedUrl {
        id: "sync-latest".to_string(),
        url: site.url("/latest.bin"),
        filename: Some("latest.bin".to_string()),
        save_dir: sync_dir.to_string_lossy().into_owned(),
        queue_id: "sync".to_string(),
        sync: PeriodicSyncConfig {
            enabled: true,
            frequency: SyncFrequency::Hourly,
            last_sync_ms: None,
            next_sync_ms: None,
        },
        last_etag: None,
        last_modified: None,
        last_content_length: None,
        last_status: "never".to_string(),
        last_error: None,
        last_download_id: None,
        created_at_ms: 0,
    };

    engine.upsert_sync_item_async(item).await.expect("save sync item");

    // 1. Initial sync -> downloads v1
    let out1 = engine.run_sync_item_async("sync-latest").await.expect("sync 1");
    assert!(out1.updated);
    assert_eq!(out1.status, "updated");
    let dl1_id = out1.download_id.expect("download id 1");
    let done1 = engine
        .wait_for_terminal(dl1_id, Duration::from_secs(10))
        .await
        .expect("wait dl1");
    assert_eq!(done1.state, DownloadState::Completed);
    assert_eq!(
        std::fs::read(sync_dir.join("latest.bin")).expect("read v1"),
        v1_body
    );

    // 2. Second sync with identical ETag -> server replies 304 Not Modified via HEAD -> skipped!
    let gets_before = site.get_hits.load(Ordering::Relaxed);
    let heads_before = site.head_hits.load(Ordering::Relaxed);
    let out2 = engine.run_sync_item_async("sync-latest").await.expect("sync 2");
    assert!(!out2.updated);
    assert_eq!(out2.status, "unchanged");
    assert!(
        site.head_hits.load(Ordering::Relaxed) > heads_before,
        "conditional sync must issue a HEAD check"
    );
    assert_eq!(
        site.get_hits.load(Ordering::Relaxed),
        gets_before,
        "unchanged 304 sync must not issue a GET download"
    );

    // 3. Remote file changes -> scheduled periodic sync evaluation triggers v2 download
    {
        let mut w = site.routes.write().await;
        w.insert(
            "/latest.bin".to_string(),
            (
                "application/octet-stream".to_string(),
                "\"v2-etag\"".to_string(),
                v2_body.clone(),
            ),
        );
    }

    // Advance simulated wall clock by +2 hours so hourly sync is due
    let future_ms = chrono::Utc::now().timestamp_millis() + 2 * 60 * 60 * 1000;
    let outcomes = engine
        .evaluate_periodic_sync_once_async(future_ms)
        .await
        .expect("evaluate periodic sync");
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].updated);
    let dl2_id = outcomes[0].download_id.expect("download id 2");
    let done2 = engine
        .wait_for_terminal(dl2_id, Duration::from_secs(10))
        .await
        .expect("wait dl2");
    assert_eq!(done2.state, DownloadState::Completed);
    assert_eq!(
        std::fs::read(sync_dir.join("latest.bin")).expect("read v2"),
        v2_body
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn edge_case_over_4gb_64bit_offsets_and_zip64_preview() {
    // 1. Verify 64-bit segment offsets > 4 GiB (6 GiB) partition, validate, and survive SQLite roundtrip
    let six_gib: u64 = 6 * 1024 * 1024 * 1024;
    let pool = SegmentPool::new_partitioned(six_gib, 8);
    let spans = pool.snapshot_spans();
    assert_eq!(spans.len(), 8);
    assert_eq!(spans.first().unwrap().start_byte, 0);
    assert_eq!(spans.last().unwrap().end_byte, six_gib);
    assert!(spans.last().unwrap().start_byte > u32::MAX as u64);
    assert!(validate_persisted_segments(&spans, six_gib, Some(six_gib)).is_ok());

    let tmp = TempDir::new().expect("tmp");
    let engine = test_engine(&tmp);
    let db = zing_core::storage::db::StateDb::open_with_save_dir(
        &tmp.path().join("over4gb.db"),
        &tmp.path().join("downloads"),
    )
    .expect("open db");
    let dl_id = uuid::Uuid::now_v7();
    let rec = zing_core::storage::db::PersistedDownload {
        summary: zing_ipc::DownloadSummary {
            id: dl_id,
            url: "https://example.com/huge-6gb.iso".to_string(),
            source_page_url: None,
            filename: "huge-6gb.iso".to_string(),
            save_dir: tmp.path().to_string_lossy().into_owned(),
            category: zing_ipc::CategoryKind::Compressed,
            queue_id: "main".to_string(),
            state: DownloadState::Paused,
            total_bytes: Some(six_gib),
            downloaded_bytes: 5 * 1024 * 1024 * 1024,
            resumable: true,
            max_connections: 8,
            active_connections: 0,
            speed_bps: 0,
            eta_seconds: None,
            speed_limit_bps: None,
            source_kind: zing_ipc::SourceKind::Http,
            etag: Some("\"6gb\"".to_string()),
            last_modified: None,
            expected_checksum: None,
            error: None,
            link_refresh_armed: false,
            created_at_ms: 1,
            completed_at_ms: None,
            ephemeral_session: false,
            torrent: None,
        },
        headers: HashMap::new(),
        cookies: Vec::new(),
        part_path: tmp.path().join("huge-6gb.iso.zingpart").to_string_lossy().into_owned(),
        proxy: None,
        ftp_mode: zing_ipc::FtpMode::Passive,
        conflict_policy: zing_ipc::ConflictPolicy::AutoRename,
        explicit_save_dir: false,
        explicit_category: false,
        ephemeral_session: false,
        media_selection: None,
    };
    db.upsert_download_async(rec).await.expect("upsert 6gb");
    db.checkpoint_segments_async(dl_id, 5 * 1024 * 1024 * 1024, spans.clone())
        .await
        .expect("checkpoint 6gb spans");
    let loaded = db.load_segments_async(dl_id).await.expect("load 6gb spans");
    assert_eq!(loaded.len(), 8);
    assert_eq!(loaded.last().unwrap().end_byte, six_gib);
    assert!(loaded.last().unwrap().start_byte > u32::MAX as u64);

    // 2. Verify ZIP64 remote preview over a virtual >5 GiB archive (offsets > 4 GiB!)
    let entry_name = b"models/weights-fp16.safetensors";
    let local_hdr_offset: u64 = 4_500_000_000; // > 4 GiB
    let cd_offset: u64 = 5_000_000_000; // > 4 GiB

    // Build 1 ZIP64 Central Directory entry with 0x0001 extra field
    let mut extra = Vec::new();
    extra.extend_from_slice(&0x0001u16.to_le_bytes()); // ZIP64 tag
    extra.extend_from_slice(&24u16.to_le_bytes()); // 3 x u64
    extra.extend_from_slice(&(500_000_000u64).to_le_bytes()); // uncompressed
    extra.extend_from_slice(&(490_000_000u64).to_le_bytes()); // compressed
    extra.extend_from_slice(&local_hdr_offset.to_le_bytes()); // local header offset (>4 GiB)

    let mut cd = Vec::new();
    cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
    cd.extend_from_slice(&45u16.to_le_bytes()); // version made by
    cd.extend_from_slice(&45u16.to_le_bytes()); // version needed
    cd.extend_from_slice(&0u16.to_le_bytes()); // flags
    cd.extend_from_slice(&0u16.to_le_bytes()); // stored
    cd.extend_from_slice(&0u16.to_le_bytes()); // mod time
    cd.extend_from_slice(&0u16.to_le_bytes()); // mod date
    cd.extend_from_slice(&0x1234_5678u32.to_le_bytes()); // crc32
    cd.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // compressed sentinel
    cd.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // uncompressed sentinel
    cd.extend_from_slice(&(entry_name.len() as u16).to_le_bytes());
    cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
    cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
    cd.extend_from_slice(&0u16.to_le_bytes()); // disk start
    cd.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
    cd.extend_from_slice(&0u32.to_le_bytes()); // external attrs
    cd.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // local header offset sentinel
    cd.extend_from_slice(entry_name);
    cd.extend_from_slice(&extra);

    let cd_size = cd.len() as u64;
    let z64_eocd_offset = cd_offset + cd_size;

    let mut z64_eocd = Vec::new();
    z64_eocd.extend_from_slice(&0x0606_4B50u32.to_le_bytes());
    z64_eocd.extend_from_slice(&44u64.to_le_bytes()); // size of remaining record
    z64_eocd.extend_from_slice(&45u16.to_le_bytes());
    z64_eocd.extend_from_slice(&45u16.to_le_bytes());
    z64_eocd.extend_from_slice(&0u32.to_le_bytes()); // disk
    z64_eocd.extend_from_slice(&0u32.to_le_bytes()); // cd disk
    z64_eocd.extend_from_slice(&1u64.to_le_bytes()); // entries on disk
    z64_eocd.extend_from_slice(&1u64.to_le_bytes()); // total entries
    z64_eocd.extend_from_slice(&cd_size.to_le_bytes());
    z64_eocd.extend_from_slice(&cd_offset.to_le_bytes());

    let mut z64_loc = Vec::new();
    z64_loc.extend_from_slice(&0x0706_4B50u32.to_le_bytes());
    z64_loc.extend_from_slice(&0u32.to_le_bytes());
    z64_loc.extend_from_slice(&z64_eocd_offset.to_le_bytes());
    z64_loc.extend_from_slice(&1u32.to_le_bytes());

    let mut eocd = Vec::new();
    eocd.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&0xFFFFu16.to_le_bytes());
    eocd.extend_from_slice(&0xFFFFu16.to_le_bytes());
    eocd.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    eocd.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());

    let mut tail_blob = Vec::new();
    tail_blob.extend_from_slice(&cd);
    tail_blob.extend_from_slice(&z64_eocd);
    tail_blob.extend_from_slice(&z64_loc);
    tail_blob.extend_from_slice(&eocd);

    let total_virtual_zip = cd_offset + tail_blob.len() as u64;
    let tail_blob = Arc::new(tail_blob);

    // Sparse virtual 5 GiB Range server
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind zip64");
    let zip_addr = listener.local_addr().expect("zip addr");
    let stop = CancellationToken::new();
    let stop_c = stop.clone();
    let tail_c = tail_blob.clone();

    tokio::spawn(async move {
        loop {
            let acc = tokio::select! {
                _ = stop_c.cancelled() => break,
                r = listener.accept() => r,
            };
            let Ok((mut s, _)) = acc else { break };
            let tb = tail_c.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = s.read(&mut buf).await else { return };
                let req = String::from_utf8_lossy(&buf[..n]);
                let method = req.split_whitespace().next().unwrap_or("GET");
                let mut range_hdr = None;
                for line in req.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("range")
                    {
                        range_hdr = Some(v.trim().to_string());
                    }
                }

                if method == "HEAD" {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {total_virtual_zip}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    return;
                }

                if let Some(r) = range_hdr
                    && let Some(spec) = r.strip_prefix("bytes=")
                    && let Some((a, b)) = spec.split_once('-')
                    && let (Ok(start), Ok(end)) = (a.parse::<u64>(), b.parse::<u64>())
                {
                    let end = end.min(total_virtual_zip - 1);
                    let len = (end - start + 1) as usize;
                    let mut out = vec![0u8; len];
                    // Overlay `tail_blob` starting at `cd_offset`
                    for (i, byte) in out.iter_mut().enumerate() {
                        let abs = start + i as u64;
                        if abs >= cd_offset && (abs - cd_offset) < tb.len() as u64 {
                            *byte = tb[(abs - cd_offset) as usize];
                        }
                    }
                    let hdr = format!(
                        "HTTP/1.1 206 Partial Content\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total_virtual_zip}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = s.write_all(hdr.as_bytes()).await;
                    let _ = s.write_all(&out).await;
                }
            });
        }
    });

    let preview = engine
        .preview_remote_zip(&format!("http://{zip_addr}/massive.zip"), &HashMap::new(), &[])
        .await
        .expect("preview 5 GiB ZIP64");
    assert!(preview.is_zip64);
    assert!(preview.total_archive_bytes > 5_000_000_000);
    assert!(preview.bytes_fetched < 100_000, "should fetch tiny tail only");
    assert_eq!(preview.entries.len(), 1);
    assert_eq!(preview.entries[0].name, "models/weights-fp16.safetensors");
    assert_eq!(preview.entries[0].local_header_offset, local_hdr_offset);

    stop.cancel();
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn edge_case_unicode_bidi_reserved_names_and_max_path_over_260() {
    // 1. Unicode, BiDi RLO spoofing strip, forbidden chars, and reserved DOS names
    assert_eq!(
        sanitize_windows_filename("日本語_تقرير_🚀.pdf"),
        "日本語_تقرير_🚀.pdf"
    );
    assert_eq!(
        sanitize_windows_filename("bad<>:\"|?*name.txt"),
        "bad_______name.txt"
    );
    // Path traversal separators strip leading directories before sanitizing basename
    assert_eq!(
        sanitize_windows_filename("../../evil/dir\\bad<>:\"|?*name.txt"),
        "bad_______name.txt"
    );
    // RLO trojan spoofing (`\u{202E}`) stripped cleanly
    assert_eq!(
        sanitize_windows_filename("invoice_\u{202E}gpj.exe"),
        "invoice_gpj.exe"
    );
    assert_eq!(sanitize_windows_filename("CON.txt"), "_CON.txt");
    assert_eq!(sanitize_windows_filename("LPT9 .iso"), "_LPT9 .iso");

    // 2. Deep >260 char Windows MAX_PATH download end-to-end with Unicode filename
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = test_engine(&tmp);

    let mut deep_dir = tmp.path().to_path_buf();
    for i in 0..8 {
        deep_dir.push(format!("nested_folder_segment_{i:02}_xxxxxxxxxxxxxxxx"));
    }
    let unicode_name = "日本語_ملف_проверка_maxpath_test.bin";
    let expected_full = deep_dir.join(unicode_name);
    assert!(
        expected_full.to_string_lossy().len() > 270,
        "full path must exceed Windows MAX_PATH 260 chars: {}",
        expected_full.display()
    );

    let size = 64 * 1024;
    let expected_hash = expected_sha256(RANGE_SEED, size as u64);

    let mut params = AddDownloadParams::new(server.url(&format!("/range/{size}")));
    params.save_dir_override = Some(deep_dir.to_string_lossy().into_owned());
    params.filename_override = Some(unicode_name.to_string());
    params.max_connections = Some(2);

    let item = engine.add_download_async(params).await.expect("add max_path");
    let done = engine
        .wait_for_terminal(item.id, Duration::from_secs(15))
        .await
        .expect("wait max_path");
    assert_eq!(done.state, DownloadState::Completed, "err={:?}", done.error);
    assert_eq!(
        compute_sha256_file(&expected_full).expect("hash >260 path"),
        expected_hash
    );

    // P1-16: Verify pause + resume + remove(delete_files=true) on >260 char Windows MAX_PATH
    let long_name_2 = "日本語_ملف_проверка_maxpath_resume_delete.bin";
    let expected_full_2 = deep_dir.join(long_name_2);
    assert!(expected_full_2.to_string_lossy().len() > 270);
    let dl_size = 512 * 1024;
    let dl_hash = expected_sha256(RANGE_SEED, dl_size as u64);
    let mut p2 = AddDownloadParams::new(server.url(&format!("/range/{dl_size}")));
    p2.save_dir_override = Some(deep_dir.to_string_lossy().into_owned());
    p2.filename_override = Some(long_name_2.to_string());
    p2.max_connections = Some(2);
    p2.start_mode = StartMode::Paused;
    let item2 = engine.add_download_async(p2).await.unwrap();
    engine.resume_async(item2.id, true).await.unwrap();
    let done2 = engine
        .wait_for_terminal(item2.id, Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(done2.state, DownloadState::Completed, "err={:?}", done2.error);
    assert_eq!(compute_sha256_file(&expected_full_2).unwrap(), dl_hash);
    assert!(to_windows_extended_path(&expected_full_2).is_file());
    engine.remove(item2.id, true).await.unwrap();
    assert!(
        !to_windows_extended_path(&expected_full_2).exists(),
        "remove(delete_files=true) must delete >260 char MAX_PATH file cleanly"
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn stress_test_120_queued_and_active_downloads_sqlite_and_telemetry() {
    let server = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let engine = test_engine(&tmp);

    // Configure main queue with 12 concurrent workers for 120 downloads
    let mut main_q = engine
        .list_queues_async()
        .await
        .expect("queues")
        .into_iter()
        .find(|q| q.id == "main")
        .unwrap_or(QueueConfig {
            id: "main".to_string(),
            name: "Main".to_string(),
            max_concurrent: 12,
            max_retries: 3,
            speed_limit_bps: None,
            schedule: Default::default(),
            post_action: Default::default(),
            post_action_grace_secs: 30,
            running: false,
        });
    main_q.max_concurrent = 12;
    engine.upsert_queue_async(main_q).await.expect("update queue");

    engine.set_telemetry_mode(TelemetryMode::Balanced30Hz);
    let mut tick_rx = engine.subscribe_progress();
    let tick_count = Arc::new(AtomicUsize::new(0));
    let tick_count_c = tick_count.clone();
    let tick_stop = CancellationToken::new();
    let tick_stop_c = tick_stop.clone();

    let tick_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tick_stop_c.cancelled() => break,
                res = tick_rx.changed() => {
                    if res.is_err() { break; }
                    tick_count_c.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    });

    // Atomically enqueue 120 downloads
    const TOTAL: usize = 120;
    let mut batch = Vec::with_capacity(TOTAL);
    for i in 0..TOTAL {
        let mut p = AddDownloadParams::new(server.url("/range/32768"));
        p.filename_override = Some(format!("stress_{i:03}.bin"));
        p.queue_id = "main".to_string();
        p.start_mode = StartMode::Queue;
        p.max_connections = Some(2);
        batch.push(p);
    }

    let started = Instant::now();
    let added = engine.add_batch_async(batch).await.expect("add 120 batch");
    assert_eq!(added.len(), TOTAL);

    // Start queue and concurrently hammer SQLite reads while transfers run
    engine.start_queue_with_state("main").await.expect("start queue");

    let deadline = Instant::now() + Duration::from_secs(45);
    let mut sqlite_reads = 0usize;
    loop {
        let (list, _) = engine
            .list_downloads_filtered_async(Default::default())
            .await
            .expect("concurrent SQLite WAL read must never fail or lock");
        sqlite_reads += 1;
        let completed = list
            .iter()
            .filter(|d| d.state == DownloadState::Completed)
            .count();
        let errored = list
            .iter()
            .filter(|d| d.state == DownloadState::Error)
            .count();
        assert_eq!(errored, 0, "unexpected error during 120-download stress test");
        if completed == TOTAL {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for 120 downloads (completed={completed}/{TOTAL})"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let elapsed = started.elapsed();
    tick_stop.cancel();
    let _ = tick_task.await;

    assert!(sqlite_reads >= 2);
    // Bounded IPC telemetry check: at 30 Hz, ticks must both fire (> 0) and never flood beyond ~65/sec
    let observed_ticks = tick_count.load(Ordering::Relaxed);
    let max_expected_ticks = ((elapsed.as_secs_f64() * 65.0) as usize).max(30);
    assert!(
        observed_ticks > 0 && observed_ticks <= max_expected_ticks,
        "telemetry ticks out of bounds: observed {observed_ticks} ticks in {elapsed:?} (max={max_expected_ticks})"
    );

    engine.shutdown_graceful().await;
}

/// Minimal forwarding HTTP proxy for proxy-failover verification.
async fn start_simple_http_proxy() -> (SocketAddr, Arc<AtomicU32>, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let addr = listener.local_addr().expect("proxy addr");
    let hits = Arc::new(AtomicU32::new(0));
    let stop = CancellationToken::new();

    let hits_c = hits.clone();
    let stop_c = stop.clone();

    tokio::spawn(async move {
        loop {
            let acc = tokio::select! {
                _ = stop_c.cancelled() => break,
                r = listener.accept() => r,
            };
            let Ok((mut client_s, _)) = acc else { break };
            let hc = hits_c.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let Ok(n) = client_s.read(&mut buf).await else { return };
                if n == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let first_line = raw.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let target = parts.next().unwrap_or("");
                let version = parts.next().unwrap_or("HTTP/1.1");

                let Ok(url) = url::Url::parse(target) else {
                    return;
                };
                let host = url.host_str().unwrap_or("127.0.0.1");
                let port = url.port().unwrap_or(80);
                let Ok(mut upstream) = TcpStream::connect((host, port)).await else {
                    return;
                };
                hc.fetch_add(1, Ordering::Relaxed);

                let path_q = match url.query() {
                    Some(q) => format!("{}?{q}", url.path()),
                    None => url.path().to_string(),
                };
                let mut forwarded = format!("{method} {path_q} {version}\r\n");
                for line in raw.lines().skip(1) {
                    if line.is_empty() {
                        break;
                    }
                    if line.to_ascii_lowercase().starts_with("proxy-") {
                        continue;
                    }
                    forwarded.push_str(line);
                    forwarded.push_str("\r\n");
                }
                forwarded.push_str("Connection: close\r\n\r\n");
                if upstream.write_all(forwarded.as_bytes()).await.is_err() {
                    return;
                }
                let _ = tokio::io::copy(&mut upstream, &mut client_s).await;
            });
        }
    });

    (addr, hits, stop)
}

#[tokio::test]
async fn proxy_failover_recovers_from_unreachable_primary_to_backup_proxy() {
    let origin = MockHttpServer::start().await;
    let (backup_addr, backup_hits, backup_stop) = start_simple_http_proxy().await;

    // Bind & immediately drop a listener to obtain a guaranteed closed (unreachable) port
    let dead_port = {
        let l = TcpListener::bind("127.0.0.1:0").await.expect("bind temp");
        l.local_addr().unwrap().port()
    };

    let tmp = TempDir::new().expect("tmp");
    let engine = test_engine(&tmp);
    let size = 128 * 1024;
    let expected_hash = expected_sha256(RANGE_SEED, size as u64);

    let mut params = AddDownloadParams::new(origin.url(&format!("/range/{size}")));
    params.filename_override = Some("failover.bin".to_string());
    params.max_connections = Some(2);
    params.proxy = Some(ProxyConfig {
        kind: ProxyKind::Http,
        host: "127.0.0.1".to_string(),
        port: dead_port, // Dead primary proxy!
        username: None,
        password: None,
        no_proxy: Vec::new(),
        fallback_proxies: vec![ProxyConfig {
            kind: ProxyKind::Http,
            host: backup_addr.ip().to_string(),
            port: backup_addr.port(),
            username: None,
            password: None,
            no_proxy: Vec::new(),
            fallback_proxies: Vec::new(),
            fallback_to_direct: false,
        }],
        fallback_to_direct: false,
    });

    let item = engine.add_download_async(params).await.expect("add failover dl");
    let done = engine
        .wait_for_terminal(item.id, Duration::from_secs(20))
        .await
        .expect("wait failover");
    assert_eq!(done.state, DownloadState::Completed, "err={:?}", done.error);
    assert!(
        backup_hits.load(Ordering::Relaxed) >= 1,
        "backup proxy must have served the download after primary failed"
    );
    assert_eq!(
        compute_sha256_file(&Path::new(&done.save_dir).join(&done.filename)).expect("sha"),
        expected_hash
    );

    backup_stop.cancel();
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn corrupt_part_file_and_segment_metadata_recover_cleanly_on_resume() {
    let origin = MockHttpServer::start().await;
    let tmp = TempDir::new().expect("tmp");
    let db_path = tmp.path().join("state.db");
    let dl_dir = tmp.path().join("downloads");
    let engine = test_engine(&tmp);

    let size = 256 * 1024;
    let expected_hash = expected_sha256(RANGE_SEED, size as u64);

    // Case A: Truncated `.zingpart` file on disk despite committed SQLite segments -> must recover cleanly
    let mut p1 = AddDownloadParams::new(origin.url(&format!("/range/{size}")));
    p1.filename_override = Some("corrupt_trunc.bin".to_string());
    p1.start_mode = StartMode::Paused;
    p1.max_connections = Some(4);
    let item1 = engine.add_download_async(p1).await.expect("add paused 1");

    // Simulate interrupted partial state where DB claims 128 KiB committed, but `.zingpart` was truncated to 16 bytes!
    let db = zing_core::storage::db::StateDb::open_with_save_dir(&db_path, &dl_dir).expect("db");
    let mut rec1 = db.load_download_async(item1.id).await.unwrap().unwrap();
    rec1.summary.total_bytes = Some(size as u64);
    rec1.summary.resumable = true;
    rec1.summary.downloaded_bytes = 128 * 1024;
    db.upsert_download_async(rec1.clone()).await.unwrap();
    db.checkpoint_segments_async(
        item1.id,
        128 * 1024,
        vec![
            SegmentSpan {
                index: 0,
                start_byte: 0,
                end_byte: 128 * 1024,
                downloaded_bytes: 128 * 1024,
                active: false,
            },
            SegmentSpan {
                index: 1,
                start_byte: 128 * 1024,
                end_byte: size as u64,
                downloaded_bytes: 0,
                active: false,
            },
        ],
    )
    .await
    .unwrap();
    std::fs::create_dir_all(&dl_dir).unwrap();
    let part1 = part_path_for(&dl_dir.join("corrupt_trunc.bin"));
    std::fs::write(&part1, b"TRUNCATED_JUNK!!").unwrap();

    engine.resume_async(item1.id, true).await.expect("resume truncated");
    let done1 = engine
        .wait_for_terminal(item1.id, Duration::from_secs(15))
        .await
        .expect("wait recovered 1");
    assert_eq!(done1.state, DownloadState::Completed, "err={:?}", done1.error);
    assert_eq!(
        compute_sha256_file(&to_windows_extended_path(&dl_dir.join("corrupt_trunc.bin"))).unwrap(),
        expected_hash,
        "recovered file must be byte-exact (zero silent zero-fill corruption)"
    );

    // Case B: Corrupt overlapping SQLite segments -> must detect & recover cleanly from byte 0
    let mut p2 = AddDownloadParams::new(origin.url(&format!("/range/{size}")));
    p2.filename_override = Some("corrupt_meta.bin".to_string());
    p2.start_mode = StartMode::Paused;
    let item2 = engine.add_download_async(p2).await.expect("add paused 2");

    let mut rec2 = db.load_download_async(item2.id).await.unwrap().unwrap();
    rec2.summary.total_bytes = Some(size as u64);
    rec2.summary.resumable = true;
    rec2.summary.downloaded_bytes = 64 * 1024;
    db.upsert_download_async(rec2).await.unwrap();
    // Overlapping invalid spans (0..200_000 and 100_000..size)
    db.checkpoint_segments_async(
        item2.id,
        64 * 1024,
        vec![
            SegmentSpan {
                index: 0,
                start_byte: 0,
                end_byte: 200_000,
                downloaded_bytes: 64 * 1024,
                active: false,
            },
            SegmentSpan {
                index: 1,
                start_byte: 100_000,
                end_byte: size as u64,
                downloaded_bytes: 0,
                active: false,
            },
        ],
    )
    .await
    .unwrap();
    let part2 = part_path_for(&dl_dir.join("corrupt_meta.bin"));
    std::fs::write(&part2, vec![0xFFu8; size]).unwrap();

    engine.resume_async(item2.id, true).await.expect("resume corrupt meta");
    let done2 = engine
        .wait_for_terminal(item2.id, Duration::from_secs(15))
        .await
        .expect("wait recovered 2");
    assert_eq!(done2.state, DownloadState::Completed, "err={:?}", done2.error);
    assert_eq!(
        compute_sha256_file(&dl_dir.join("corrupt_meta.bin")).unwrap(),
        expected_hash
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn grabber_enforces_robots_and_scope_on_redirects_and_rewrites_trailing_slash_aliases() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind redirect server");
    let addr = listener.local_addr().expect("addr");
    let stop = CancellationToken::new();
    let stop_c = stop.clone();

    tokio::spawn(async move {
        loop {
            let acc = tokio::select! {
                _ = stop_c.cancelled() => break,
                r = listener.accept() => r,
            };
            let Ok((mut stream, _)) = acc else { break };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = stream.read(&mut buf).await else { return };
                if n == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let path = raw
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                let resp = match path {
                    "/robots.txt" => {
                        let body = "User-agent: *\nDisallow: /secret/\nCrawl-delay: 0\n";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/" => {
                        let body = r#"<html><body>
                            <a href="/docs">Docs</a>
                            <a href="/out_secret">Leak</a>
                            <a href="/out_external">External</a>
                            <a href="/loop_a">Loop</a>
                        </body></html>"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/docs" => "HTTP/1.1 301 Moved Permanently\r\nLocation: /docs/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/docs/" => {
                        let body = "<html><body><h1>Docs OK</h1></body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/out_secret" => "HTTP/1.1 302 Found\r\nLocation: /secret/vault.html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/secret/vault.html" => {
                        let body = "<html><body>SECRET_DATA_MUST_NOT_BE_SAVED</body></html>";
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    }
                    "/out_external" => "HTTP/1.1 302 Found\r\nLocation: https://evil.example/payload.html\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/loop_a" => "HTTP/1.1 302 Found\r\nLocation: /loop_b\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    "/loop_b" => "HTTP/1.1 302 Found\r\nLocation: /loop_a\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let tmp = TempDir::new().expect("tmp");
    let mirror_dir = tmp.path().join("redirect_mirror");
    let engine = test_engine(&tmp);

    let project = GrabberProject {
        id: "proj-redirect-safety".to_string(),
        name: "Redirect Safety Test".to_string(),
        start_url: format!("http://{addr}/"),
        save_dir: mirror_dir.to_string_lossy().into_owned(),
        template: GrabberTemplate::OfflineMirror,
        max_depth: 2,
        domain_scope: DomainScope::SameDomain,
        external_max_depth: 0,
        include_extensions: Vec::new(),
        exclude_extensions: Vec::new(),
        include_mime_patterns: Vec::new(),
        exclude_mime_patterns: Vec::new(),
        min_file_bytes: None,
        max_file_bytes: None,
        respect_robots_txt: true,
        concurrency: 4,
        request_delay_ms: 0,
        max_files: 100,
        rewrite_links_offline: true,
        sync: PeriodicSyncConfig::default(),
        state: GrabberRunState::Idle,
        pages_crawled: 0,
        assets_matched: 0,
        assets_downloaded: 0,
        assets_skipped_unchanged: 0,
        last_run_at_ms: None,
        last_error: None,
        created_at_ms: 0,
    };

    let saved = engine.upsert_grabber_project_async(project).await.unwrap();
    let report = engine.run_grabber_project_async(&saved.id).await.unwrap();
    assert_eq!(report.state, GrabberRunState::Completed);

    // 1. Disallowed redirect target `/secret/vault.html` MUST NOT be saved
    assert!(
        !mirror_dir.join("secret").join("vault.html").exists(),
        "302 redirect into robots-disallowed /secret/ must be blocked"
    );
    // 2. Same-domain `/docs` -> `/docs/` redirect MUST be saved AND rewritten offline
    assert!(mirror_dir.join("docs").join("index.html").is_file());
    let index_html = std::fs::read_to_string(mirror_dir.join("index.html")).unwrap();
    assert!(
        index_html.contains(r#"href="docs/index.html""#),
        "expected /docs alias rewritten to docs/index.html, got:\n{index_html}"
    );

    stop.cancel();
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn p1_grabber_304_original_urls_crash_recovery_and_sync_hardening() {
    // 1. Test Grabber 304 Not Modified traverses original `/docs/guide` instead of rewritten `docs/guide.html`
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let stop_c = stop.clone();
    let seen_paths = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let seen_c = seen_paths.clone();

    tokio::spawn(async move {
        loop {
            let acc = tokio::select! {
                _ = stop_c.cancelled() => break,
                r = listener.accept() => r,
            };
            let Ok((mut s, _)) = acc else { break };
            let sc = seen_c.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = s.read(&mut buf).await else { return };
                if n == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let first = raw.lines().next().unwrap_or("");
                let path = first.split_whitespace().nth(1).unwrap_or("/").to_string();
                let mut if_none_match = None;
                for line in raw.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("if-none-match")
                    {
                        if_none_match = Some(v.trim().to_string());
                    }
                }
                sc.lock().await.push(path.clone());
                let resp = match path.as_str() {
                    "/" => {
                        if if_none_match.as_deref() == Some("\"v1\"") {
                            "HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n".to_string()
                        } else {
                            let body = r#"<html><body><a href="/docs/guide">Guide</a></body></html>"#;
                            format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                        }
                    }
                    "/docs/guide" => {
                        if if_none_match.as_deref() == Some("\"g1\"") {
                            "HTTP/1.1 304 Not Modified\r\nETag: \"g1\"\r\nConnection: close\r\n\r\n".to_string()
                        } else {
                            let body = "<html><body><h1>Extensionless Guide</h1></body></html>";
                            format!("HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nETag: \"g1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                        }
                    }
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                };
                let _ = s.write_all(resp.as_bytes()).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("state.db");
    let dl_dir = tmp.path().join("downloads");
    let mirror_dir = tmp.path().join("mirror_304");
    let engine = test_engine(&tmp);

    let mut proj = GrabberProject {
        id: "proj-304-orig".to_string(),
        name: "304 Original URLs".to_string(),
        start_url: format!("http://{addr}/"),
        save_dir: mirror_dir.to_string_lossy().into_owned(),
        template: GrabberTemplate::OfflineMirror,
        max_depth: 2,
        domain_scope: DomainScope::SameDomain,
        external_max_depth: 0,
        include_extensions: Vec::new(),
        exclude_extensions: Vec::new(),
        include_mime_patterns: Vec::new(),
        exclude_mime_patterns: Vec::new(),
        min_file_bytes: None,
        max_file_bytes: None,
        respect_robots_txt: false,
        concurrency: 2,
        request_delay_ms: 0,
        max_files: 50,
        rewrite_links_offline: true,
        sync: PeriodicSyncConfig::default(),
        state: GrabberRunState::Idle,
        pages_crawled: 0,
        assets_matched: 0,
        assets_downloaded: 0,
        assets_skipped_unchanged: 0,
        last_run_at_ms: None,
        last_error: None,
        created_at_ms: 0,
    };
    engine.upsert_grabber_project_async(proj.clone()).await.unwrap();
    let r1 = engine.run_grabber_project_async("proj-304-orig").await.unwrap();
    assert_eq!(r1.assets_downloaded, 2);
    assert!(mirror_dir.join("docs").join("guide.html").is_file());

    seen_paths.lock().await.clear();
    let r2 = engine.run_grabber_project_async("proj-304-orig").await.unwrap();
    assert_eq!(r2.assets_skipped_unchanged, 2);
    let reqs_run2 = seen_paths.lock().await.clone();
    assert!(reqs_run2.iter().any(|p| p == "/docs/guide"), "run2={reqs_run2:?}");
    assert!(
        !reqs_run2.iter().any(|p| p.contains("guide.html")),
        "304 sync must NEVER crawl already-rewritten guide.html path: {reqs_run2:?}"
    );

    // 2. P1-15: Simulated crash leaving GrabberProject in Crawling is reset to Cancelled on startup
    proj.state = GrabberRunState::Crawling;
    engine.upsert_grabber_project_async(proj).await.unwrap();
    engine.shutdown_graceful().await;
    drop(engine);

    let cfg2 = EngineConfig::new(db_path, dl_dir);
    let engine2 = DownloadEngine::new(cfg2).unwrap();
    let recovered = engine2.list_grabber_projects_async().await.unwrap();
    assert_eq!(recovered[0].state, GrabberRunState::Cancelled);
    stop.cancel();

    // 3. P1-14: HEAD 405 -> GET Range: bytes=0-0 uses Content-Range total (not Content-Length: 1) AND
    // ETag is NOT committed before download completes when GET fails
    let sync_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sync_addr = sync_listener.local_addr().unwrap();
    let sync_stop = CancellationToken::new();
    let sync_stop_c = sync_stop.clone();
    let mode = Arc::new(AtomicU32::new(1)); // 1=405/206 len100, 2=405/206 len200, 3=v1 ok, 4=v2 ETag + GET 500
    let mode_c = mode.clone();

    tokio::spawn(async move {
        loop {
            let acc = tokio::select! {
                _ = sync_stop_c.cancelled() => break,
                r = sync_listener.accept() => r,
            };
            let Ok((mut s, _)) = acc else { break };
            let mc = mode_c.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let Ok(n) = s.read(&mut buf).await else { return };
                if n == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let first = raw.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let m = mc.load(Ordering::Relaxed);

                if path == "/405_file.bin" {
                    if method == "HEAD" {
                        let _ = s.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        return;
                    }
                    let total_len = if m == 1 { 12usize } else { 18usize };
                    let payload = vec![b'X'; total_len];
                    let range_hdr = raw.lines().find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        if k.trim().eq_ignore_ascii_case("range") {
                            Some(v.trim().to_string())
                        } else {
                            None
                        }
                    });
                    if let Some(rv) = range_hdr {
                        let bounds = rv
                            .strip_prefix("bytes=")
                            .and_then(|r| r.split_once('-'))
                            .and_then(|(s, e)| {
                                let start = s.parse::<usize>().ok()?;
                                let end = if e.is_empty() {
                                    total_len.checked_sub(1)?
                                } else {
                                    e.parse::<usize>().ok()?.min(total_len - 1)
                                };
                                (start <= end).then_some((start, end))
                            });
                        if let Some((start, end)) = bounds {
                            let slice = &payload[start..=end];
                            let resp = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total_len}\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                slice.len()
                            );
                            let _ = s.write_all(resp.as_bytes()).await;
                            let _ = s.write_all(slice).await;
                        } else {
                            let _ = s.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nConnection: close\r\n\r\n").await;
                        }
                    } else {
                        let hdr = format!("HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {total_len}\r\nConnection: close\r\n\r\n");
                        let _ = s.write_all(hdr.as_bytes()).await;
                        let _ = s.write_all(&payload).await;
                    }
                    return;
                }

                if path == "/fail_v2.bin" {
                    if m == 3 {
                        let body = b"v1-good";
                        let hdr = format!("HTTP/1.1 200 OK\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                        let _ = s.write_all(hdr.as_bytes()).await;
                        if method != "HEAD" {
                            let _ = s.write_all(body).await;
                        }
                    } else {
                        // HEAD returns ETag "v2", but full GET download fails with 500!
                        if method == "HEAD" {
                            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nETag: \"v2\"\r\nContent-Length: 10\r\nConnection: close\r\n\r\n").await;
                        } else {
                            let _ = s.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        }
                    }
                }
            });
        }
    });

    let sync_dir = tmp.path().join("sync_p1_out");
    let sync_405 = SyncTrackedUrl {
        id: "sync-405".to_string(),
        url: format!("http://{sync_addr}/405_file.bin"),
        filename: Some("405_file.bin".to_string()),
        save_dir: sync_dir.to_string_lossy().into_owned(),
        queue_id: "sync".to_string(),
        sync: PeriodicSyncConfig::default(),
        last_etag: None,
        last_modified: None,
        last_content_length: None,
        last_status: "never".to_string(),
        last_error: None,
        last_download_id: None,
        created_at_ms: 0,
    };
    engine2.upsert_sync_item_async(sync_405).await.unwrap();
    let o1 = engine2.run_sync_item_async("sync-405").await.unwrap();
    assert!(o1.updated);
    let d1 = engine2
        .wait_for_terminal(o1.download_id.unwrap(), Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(d1.state, DownloadState::Completed);

    // Same total_len (12): unchanged
    let o2 = engine2.run_sync_item_async("sync-405").await.unwrap();
    assert!(!o2.updated);
    assert_eq!(o2.status, "unchanged");

    // Remote grows from 12 -> 18 while 206 still has Content-Length: 1 -> MUST detect update!
    mode.store(2, Ordering::Relaxed);
    let o3 = engine2.run_sync_item_async("sync-405").await.unwrap();
    assert!(o3.updated, "must detect Content-Range total growth 12->18, not 1==1");
    let d3 = engine2
        .wait_for_terminal(o3.download_id.unwrap(), Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(d3.state, DownloadState::Completed);

    // Deferred ETag commit test:
    mode.store(3, Ordering::Relaxed);
    let fail_item = SyncTrackedUrl {
        id: "sync-fail-v2".to_string(),
        url: format!("http://{sync_addr}/fail_v2.bin"),
        filename: Some("fail_v2.bin".to_string()),
        save_dir: sync_dir.to_string_lossy().into_owned(),
        queue_id: "sync".to_string(),
        sync: PeriodicSyncConfig::default(),
        last_etag: None,
        last_modified: None,
        last_content_length: None,
        last_status: "never".to_string(),
        last_error: None,
        last_download_id: None,
        created_at_ms: 0,
    };
    engine2.upsert_sync_item_async(fail_item).await.unwrap();
    let f1 = engine2.run_sync_item_async("sync-fail-v2").await.unwrap();
    let fd1 = engine2
        .wait_for_terminal(f1.download_id.unwrap(), Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(fd1.state, DownloadState::Completed);

    mode.store(4, Ordering::Relaxed);
    let f2 = engine2.run_sync_item_async("sync-fail-v2").await.unwrap();
    assert!(f2.updated);
    let fd2 = engine2
        .wait_for_terminal(f2.download_id.unwrap(), Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(fd2.state, DownloadState::Error);

    let after_fail = engine2
        .list_sync_items_async()
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.id == "sync-fail-v2")
        .unwrap();
    assert_eq!(
        after_fail.last_etag.as_deref(),
        Some("\"v1\""),
        "failed v2 download must NOT prematurely commit v2 ETag"
    );

    sync_stop.cancel();
    engine2.shutdown_graceful().await;
}

#[tokio::test]
async fn p2_2_sync_check_url_freshness_sends_vault_auth_and_routes_through_proxy() {
    use zing_core::net::auth::build_basic_header;
    use zing_core::net::proxy::build_http_client_with_proxy;
    use zing_core::storage::vault::{CredentialEntry, CredentialScope};
    use zing_core::sync::check_url_freshness;

    let tmp = TempDir::new().expect("tmp");
    let engine = test_engine(&tmp);
    let expected_auth = build_basic_header("alice", "wonderland");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let srv_addr = listener.local_addr().expect("addr");
    let srv_stop = CancellationToken::new();
    let srv_stop_c = srv_stop.clone();
    let expected_auth_c = expected_auth.clone();

    tokio::spawn(async move {
        loop {
            let acc = tokio::select! {
                _ = srv_stop_c.cancelled() => break,
                r = listener.accept() => r,
            };
            let Ok((mut sock, _)) = acc else { break };
            let auth_hdr = expected_auth_c.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else { return };
                let req = String::from_utf8_lossy(&buf[..n]);
                let has_auth = req
                    .lines()
                    .any(|l| l.trim().eq_ignore_ascii_case(&format!("Authorization: {auth_hdr}")));
                let has_if_none_match = req
                    .lines()
                    .any(|l| l.to_ascii_lowercase().starts_with("if-none-match:") && l.contains("\"auth-v1\""));

                let resp = if !has_auth {
                    "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"sync\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                } else if has_if_none_match {
                    "HTTP/1.1 304 Not Modified\r\nETag: \"auth-v1\"\r\nConnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\nETag: \"auth-v1\"\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n"
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    let (proxy_addr, proxy_hits, proxy_stop) = start_simple_http_proxy().await;
    let proxy_cfg = ProxyConfig {
        kind: ProxyKind::Http,
        host: proxy_addr.ip().to_string(),
        port: proxy_addr.port(),
        username: None,
        password: None,
        no_proxy: Vec::new(),
        fallback_proxies: Vec::new(),
        fallback_to_direct: false,
    };

    let vault = engine.vault().expect("vault");
    vault
        .save(&CredentialEntry {
            scope: CredentialScope::Site,
            host: srv_addr.ip().to_string(),
            realm: "sync".to_string(),
            scheme: Some(zing_ipc::AuthScheme::Basic),
            domain: None,
            username: "alice".to_string(),
            password: "wonderland".to_string(),
        })
        .expect("save credential");

    let client = build_http_client_with_proxy(Some(&proxy_cfg)).expect("proxy client");
    let mut item = SyncTrackedUrl {
        id: "sync-auth-1".to_string(),
        url: format!("http://{srv_addr}/protected/nightly.zip"),
        filename: Some("nightly.zip".to_string()),
        save_dir: tmp.path().to_string_lossy().into_owned(),
        queue_id: "sync".to_string(),
        sync: PeriodicSyncConfig::default(),
        last_etag: None,
        last_modified: None,
        last_content_length: None,
        last_status: "never".to_string(),
        last_error: None,
        last_download_id: None,
        created_at_ms: 0,
    };

    let first = check_url_freshness(&client, &item, false, Some(&proxy_cfg), Some(&vault))
        .await
        .expect("initial authenticated sync freshness check through proxy");
    assert!(first.updated);
    assert_eq!(first.etag.as_deref(), Some("\"auth-v1\""));
    assert!(
        proxy_hits.load(Ordering::Relaxed) >= 2,
        "401 challenge + authenticated retry must route through proxy"
    );

    item.last_etag = first.etag;
    let second = check_url_freshness(&client, &item, true, Some(&proxy_cfg), Some(&vault))
        .await
        .expect("conditional 304 check");
    assert!(!second.updated);
    assert!(second.reason.contains("304"));

    proxy_stop.cancel();
    srv_stop.cancel();
    engine.shutdown_graceful().await;
}
