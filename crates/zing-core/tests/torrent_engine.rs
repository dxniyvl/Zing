use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use bytes::Bytes;
use librqbit::spawn_utils::BlockingSpawner;
use librqbit::{CreateTorrentOptions, create_torrent};
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use zing_core::engine::{DownloadEngine, EngineConfig};
use zing_core::error::CoreError;
use zing_core::scheduler::PowerActionExecutor;
use zing_ipc::{
    AddDownloadParams, ConflictPolicy, DownloadState, DownloadSummary, FtpMode, PostQueueAction,
    QueueConfig, ScheduleConfig, SeedingMode, SeedingPolicy, SourceKind, StartMode,
    TorrentSelection,
};

#[derive(Debug, Default)]
struct RecordingPowerExecutor {
    executed: Mutex<Vec<PostQueueAction>>,
}

impl RecordingPowerExecutor {
    fn snapshot(&self) -> Vec<PostQueueAction> {
        self.executed
            .lock()
            .expect("recording power executor lock")
            .clone()
    }
}

impl PowerActionExecutor for RecordingPowerExecutor {
    fn execute(&self, action: &PostQueueAction) -> Result<(), CoreError> {
        self.executed
            .lock()
            .expect("recording power executor lock")
            .push(action.clone());
        Ok(())
    }
}

async fn spawn_mock_http_tracker(
    peer_port: Arc<AtomicU16>,
    shutdown: Arc<AtomicBool>,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock tracker");
    let addr = listener.local_addr().expect("tracker local_addr");
    let handle = tokio::spawn(async move {
        while !shutdown.load(Ordering::Acquire) {
            let accept_res =
                tokio::time::timeout(Duration::from_millis(100), listener.accept()).await;
            let Ok(Ok((mut stream, _))) = accept_res else {
                continue;
            };
            let peer_port_ref = Arc::clone(&peer_port);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let mut filled = 0usize;
                while filled < buf.len() {
                    let Ok(n) = stream.read(&mut buf[filled..]).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    filled += n;
                    if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }

                let port = peer_port_ref.load(Ordering::Acquire);
                let mut body = Vec::new();
                if port > 0 {
                    body.extend_from_slice(b"d8:intervali2e5:peers6:");
                    body.extend_from_slice(&[127, 0, 0, 1]);
                    body.push((port >> 8) as u8);
                    body.push((port & 0xff) as u8);
                    body.push(b'e');
                } else {
                    body.extend_from_slice(b"d8:intervali1e5:peers0:e");
                }

                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(header.as_bytes()).await;
                let _ = stream.write_all(&body).await;
                let _ = stream.flush().await;
            });
        }
    });
    (format!("http://{addr}/announce"), handle)
}

async fn spawn_http_file_server(payload: Arc<Vec<u8>>) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock http server");
    let addr = listener.local_addr().expect("http server local_addr");
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let data = Arc::clone(&payload);
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let mut filled = 0usize;
                while filled < buf.len() {
                    let Ok(n) = stream.read(&mut buf[filled..]).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    filled += n;
                    if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let req = String::from_utf8_lossy(&buf[..filled]);
                let is_head = req.starts_with("HEAD ");
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    data.len()
                );
                let _ = stream.write_all(hdr.as_bytes()).await;
                if !is_head {
                    let _ = stream.write_all(&data).await;
                }
                let _ = stream.flush().await;
            });
        }
    });
    (format!("http://{addr}/payload.bin"), handle)
}

fn deterministic_bytes(seed: u8, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut x = seed;
    for i in 0..len {
        x = x.wrapping_mul(37).wrapping_add((i & 0xff) as u8).wrapping_add(13);
        out.push(x);
    }
    out
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().into()
}

fn sha256_file(path: &Path) -> [u8; 32] {
    let bytes = std::fs::read(path).expect("read downloaded file for sha256");
    sha256_bytes(&bytes)
}

async fn create_torrent_fixture(
    content_dir: &Path,
    torrent_name: &str,
    tracker_url: &str,
    files: &[(&str, Vec<u8>)],
    piece_length: u32,
) -> (Bytes, String, HashMap<String, [u8; 32]>) {
    std::fs::create_dir_all(content_dir).expect("create torrent fixture dir");
    let mut hashes = HashMap::new();
    for (rel, payload) in files {
        let target = content_dir.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("create fixture parent dir");
        }
        std::fs::write(&target, payload).expect("write fixture file");
        hashes.insert((*rel).to_string(), sha256_bytes(payload));
    }

    let spawner = BlockingSpawner::new(1);
    let source_path = if files.len() == 1 {
        content_dir.join(files[0].0)
    } else {
        content_dir.to_path_buf()
    };
    let created = create_torrent(
        &source_path,
        CreateTorrentOptions {
            name: if files.len() == 1 {
                Some(files[0].0)
            } else {
                Some(torrent_name)
            },
            trackers: vec![tracker_url.to_string()],
            piece_length: Some(piece_length),
        },
        &spawner,
    )
    .await
    .expect("create_torrent fixture");
    let info_hash = created.info_hash().as_string();
    let bytes = created.as_bytes().expect("serialize created .torrent");
    (bytes, info_hash, hashes)
}

fn make_add_params(
    url: String,
    save_dir: Option<&Path>,
    queue_id: &str,
    torrent_selection: Option<TorrentSelection>,
    ephemeral_session: bool,
) -> AddDownloadParams {
    AddDownloadParams {
        url,
        source_page_url: None,
        filename_override: None,
        save_dir_override: save_dir.map(|p| p.to_string_lossy().into_owned()),
        category_override: None,
        queue_id: queue_id.to_string(),
        max_connections: None,
        headers: HashMap::new(),
        cookies: Vec::new(),
        proxy: None,
        ftp_mode: FtpMode::Passive,
        conflict_policy: ConflictPolicy::Overwrite,
        expected_checksum: None,
        speed_limit_bps: None,
        start_mode: StartMode::Now,
        ephemeral_session,
        media_selection: None,
        torrent_selection,
        session_token: None,
    }
}

async fn configure_isolated_torrent_engine(
    engine: &DownloadEngine,
    upload_limit_bps: Option<u64>,
    default_policy: SeedingPolicy,
) {
    engine
        .update_settings_async(json!({
            "auto_route_categories": false,
            "torrent": {
                "default_seeding_policy": default_policy,
                "global_upload_limit_bps": upload_limit_bps,
                "enable_dht": false,
                "enable_pex": false,
                "enable_upnp": false,
                "max_peers_per_torrent": 20,
                "sequential_default": false
            }
        }))
        .await
        .expect("configure isolated torrent settings");
}

async fn wait_for_summary<F>(
    engine: &DownloadEngine,
    id: uuid::Uuid,
    timeout: Duration,
    label: &str,
    predicate: F,
) -> DownloadSummary
where
    F: Fn(&DownloadSummary) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut last_summary: Option<DownloadSummary> = None;
    while Instant::now() < deadline {
        if let Ok(detail) = engine.inspect_download_async(id).await {
            if predicate(&detail.item) {
                return detail.item;
            }
            if detail.item.state == DownloadState::Error {
                panic!(
                    "download {id} failed while waiting for '{label}': {:?}",
                    detail.item.error
                );
            }
            last_summary = Some(detail.item);
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
    panic!(
        "timed out after {:?} waiting for '{label}' on {id}; last={last_summary:?}",
        timeout
    );
}

fn bencode_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", raw.len()).into_bytes();
    out.extend_from_slice(raw);
    out
}

fn build_malicious_torrent_bytes(name: &str, file_path_parts: &[&str]) -> Vec<u8> {
    let mut info = Vec::new();
    info.push(b'd');
    info.extend_from_slice(&bencode_bytes(b"files"));
    info.push(b'l');
    info.push(b'd');
    info.extend_from_slice(&bencode_bytes(b"length"));
    info.extend_from_slice(b"i16384e");
    info.extend_from_slice(&bencode_bytes(b"path"));
    info.push(b'l');
    for part in file_path_parts {
        info.extend_from_slice(&bencode_bytes(part.as_bytes()));
    }
    info.push(b'e');
    info.push(b'e');
    info.push(b'e');
    info.extend_from_slice(&bencode_bytes(b"name"));
    info.extend_from_slice(&bencode_bytes(name.as_bytes()));
    info.extend_from_slice(&bencode_bytes(b"piece length"));
    info.extend_from_slice(b"i16384e");
    info.extend_from_slice(&bencode_bytes(b"pieces"));
    info.extend_from_slice(&bencode_bytes(&[0xaa; 20]));
    info.push(b'e');

    let mut root = Vec::new();
    root.push(b'd');
    root.extend_from_slice(&bencode_bytes(b"info"));
    root.extend_from_slice(&info);
    root.push(b'e');
    root
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lazy_torrent_runtime_remains_inactive_until_torrent_workflow() {
    let tmp = TempDir::new().expect("tempdir");
    let mut cfg = EngineConfig::new(tmp.path().join("zing.db"), tmp.path().join("downloads"));
    cfg.power_executor = Arc::new(RecordingPowerExecutor::default());
    let engine = DownloadEngine::new(cfg).expect("start engine");

    assert!(!engine.is_torrent_runtime_active());
    assert!(engine.torrent_listen_port_async().await.is_none());

    let http_payload = Arc::new(deterministic_bytes(7, 32 * 1024));
    let (http_url, server_handle) = spawn_http_file_server(Arc::clone(&http_payload)).await;
    let added = engine
        .add_download_async(make_add_params(
            http_url,
            Some(&tmp.path().join("downloads")),
            "main",
            None,
            false,
        ))
        .await
        .expect("add http download");
    let done = wait_for_summary(&engine, added.id, Duration::from_secs(10), "http complete", |s| {
        s.state == DownloadState::Completed
    })
    .await;
    assert_eq!(done.downloaded_bytes, http_payload.len() as u64);
    assert!(!engine.is_torrent_runtime_active());

    server_handle.abort();
    engine.shutdown_graceful().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn local_torrent_preview_selective_files_loopback_transfer_and_sha256() {
    let tmp = TempDir::new().expect("tempdir");
    let tracker_peer_port = Arc::new(AtomicU16::new(0));
    let tracker_stop = Arc::new(AtomicBool::new(false));
    let (tracker_url, tracker_handle) =
        spawn_mock_http_tracker(Arc::clone(&tracker_peer_port), Arc::clone(&tracker_stop)).await;

    let seeder_save_dir = tmp.path().join("seeder_dl");
    let seeder_content_dir = seeder_save_dir.join("sample_pack");
    let alpha = deterministic_bytes(11, 64 * 1024);
    let beta = deterministic_bytes(29, 64 * 1024);
    let gamma = deterministic_bytes(53, 32 * 1024);
    let (torrent_bytes, info_hash, expected_hashes) = create_torrent_fixture(
        &seeder_content_dir,
        "sample_pack",
        &tracker_url,
        &[("alpha.bin", alpha), ("beta.bin", beta), ("gamma.bin", gamma)],
        16_384,
    )
    .await;
    let torrent_b64 = base64::engine::general_purpose::STANDARD.encode(&torrent_bytes);

    let seeder_cfg = EngineConfig::new(
        tmp.path().join("seeder_data").join("seeder.db"),
        seeder_save_dir.clone(),
    );
    let seeder = DownloadEngine::new(seeder_cfg).expect("start seeder engine");
    configure_isolated_torrent_engine(
        &seeder,
        None,
        SeedingPolicy {
            mode: SeedingMode::Unlimited,
            ratio_limit_percent: 100,
            time_limit_secs: 600,
        },
    )
    .await;

    let seeder_added = seeder
        .add_download_async(make_add_params(
            format!("magnet:?xt=urn:btih:{info_hash}"),
            Some(&seeder_save_dir),
            "main",
            Some(TorrentSelection {
                info_hash: Some(info_hash.clone()),
                selected_file_indices: None,
                torrent_base64: Some(torrent_b64.clone()),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::Unlimited,
                    ratio_limit_percent: 100,
                    time_limit_secs: 600,
                }),
                sequential: false,
                preview_token: None,
            }),
            false,
        ))
        .await
        .expect("add seeder torrent");

    wait_for_summary(&seeder, seeder_added.id, Duration::from_secs(15), "seeder ready", |s| {
        s.state == DownloadState::Completed && s.torrent.as_ref().is_some_and(|t| t.seeding)
    })
    .await;
    let seeder_port = seeder
        .torrent_listen_port_async()
        .await
        .expect("seeder listen port");
    tracker_peer_port.store(seeder_port, Ordering::Release);

    let leecher_save_dir = tmp.path().join("leecher_dl");
    let leecher_cfg = EngineConfig::new(
        tmp.path().join("leecher_data").join("leecher.db"),
        leecher_save_dir.clone(),
    );
    let leecher = DownloadEngine::new(leecher_cfg).expect("start leecher engine");
    configure_isolated_torrent_engine(
        &leecher,
        None,
        SeedingPolicy {
            mode: SeedingMode::StopAt100,
            ratio_limit_percent: 100,
            time_limit_secs: 0,
        },
    )
    .await;

    let preview = leecher
        .preview_torrent_async(
            None,
            Some(torrent_b64.clone()),
            HashMap::new(),
            Vec::new(),
            None,
        )
        .await
        .expect("preview local .torrent");
    assert_eq!(preview.info_hash, info_hash);
    assert_eq!(preview.name, "sample_pack");
    assert_eq!(preview.files.len(), 3);
    assert_eq!(preview.total_bytes, (64 + 64 + 32) * 1024);

    let alpha_idx = preview
        .files
        .iter()
        .find(|f| f.path == "alpha.bin")
        .expect("alpha in preview")
        .index;
    let beta_idx = preview
        .files
        .iter()
        .find(|f| f.path == "beta.bin")
        .expect("beta in preview")
        .index;
    let gamma_idx = preview
        .files
        .iter()
        .find(|f| f.path == "gamma.bin")
        .expect("gamma in preview")
        .index;

    let leecher_added = leecher
        .add_download_async(make_add_params(
            format!("magnet:?xt=urn:btih:{info_hash}"),
            Some(&leecher_save_dir),
            "main",
            Some(TorrentSelection {
                info_hash: Some(info_hash.clone()),
                selected_file_indices: Some(vec![alpha_idx, gamma_idx]),
                torrent_base64: Some(torrent_b64),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::StopAt100,
                    ratio_limit_percent: 100,
                    time_limit_secs: 0,
                }),
                sequential: false,
                preview_token: Some(preview.preview_token),
            }),
            false,
        ))
        .await
        .expect("add selective torrent download");

    let completed = wait_for_summary(
        &leecher,
        leecher_added.id,
        Duration::from_secs(20),
        "leecher completed",
        |s| s.state == DownloadState::Completed,
    )
    .await;
    assert_eq!(completed.source_kind, SourceKind::Torrent);
    assert_eq!(completed.total_bytes, Some((64 + 32) * 1024));

    let out_pack = leecher_save_dir.join("sample_pack");
    if !out_pack.join("alpha.bin").exists() {
        let top: Vec<_> = std::fs::read_dir(&leecher_save_dir)
            .map(|it| it.flatten().map(|e| e.path().display().to_string()).collect())
            .unwrap_or_default();
        let sub: Vec<_> = std::fs::read_dir(&out_pack)
            .map(|it| it.flatten().map(|e| e.path().display().to_string()).collect())
            .unwrap_or_default();
        panic!("alpha.bin missing! completed={completed:?} top={top:?} sub={sub:?}");
    }
    assert_eq!(
        sha256_file(&out_pack.join("alpha.bin")),
        expected_hashes["alpha.bin"]
    );
    assert_eq!(
        sha256_file(&out_pack.join("gamma.bin")),
        expected_hashes["gamma.bin"]
    );
    let beta_path = out_pack.join("beta.bin");
    if beta_path.exists() {
        let on_disk = std::fs::read(&beta_path).expect("read unselected beta.bin");
        assert!(
            on_disk.is_empty() || on_disk.iter().all(|&b| b == 0),
            "unselected beta.bin must not contain downloaded payload bytes (len={})",
            on_disk.len()
        );
    }

    let detail = leecher
        .inspect_download_async(leecher_added.id)
        .await
        .expect("inspect completed torrent")
        .torrent
        .expect("torrent inspector detail");
    assert_eq!(detail.info_hash, info_hash);
    assert_eq!(detail.files.len(), 3);
    assert!(detail.files[alpha_idx as usize].selected);
    assert!(!detail.files[beta_idx as usize].selected);
    assert_eq!(detail.files[beta_idx as usize].downloaded_bytes, 0);
    assert!(detail.files[gamma_idx as usize].selected);

    tracker_stop.store(true, Ordering::Release);
    tracker_handle.abort();
    leecher.shutdown_graceful().await;
    seeder.shutdown_graceful().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_restart_fastresume_completes_transfer() {
    let tmp = TempDir::new().expect("tempdir");
    let tracker_peer_port = Arc::new(AtomicU16::new(0));
    let tracker_stop = Arc::new(AtomicBool::new(false));
    let (tracker_url, tracker_handle) =
        spawn_mock_http_tracker(Arc::clone(&tracker_peer_port), Arc::clone(&tracker_stop)).await;

    let seeder_save_dir = tmp.path().join("seeder_dl");
    let payload = deterministic_bytes(71, 4 * 1024 * 1024);
    let (torrent_bytes, info_hash, expected_hashes) = create_torrent_fixture(
        &seeder_save_dir,
        "large.bin",
        &tracker_url,
        &[("large.bin", payload)],
        16_384,
    )
    .await;
    let torrent_b64 = base64::engine::general_purpose::STANDARD.encode(&torrent_bytes);

    let seeder_cfg = EngineConfig::new(
        tmp.path().join("seeder_data").join("seeder.db"),
        seeder_save_dir.clone(),
    );
    let seeder = DownloadEngine::new(seeder_cfg).expect("start seeder");
    configure_isolated_torrent_engine(
        &seeder,
        Some(96 * 1024),
        SeedingPolicy {
            mode: SeedingMode::Unlimited,
            ratio_limit_percent: 100,
            time_limit_secs: 600,
        },
    )
    .await;

    let seeder_added = seeder
        .add_download_async(make_add_params(
            format!("magnet:?xt=urn:btih:{info_hash}"),
            Some(&seeder_save_dir),
            "main",
            Some(TorrentSelection {
                info_hash: Some(info_hash.clone()),
                selected_file_indices: None,
                torrent_base64: Some(torrent_b64.clone()),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::Unlimited,
                    ratio_limit_percent: 100,
                    time_limit_secs: 600,
                }),
                sequential: false,
                preview_token: None,
            }),
            false,
        ))
        .await
        .expect("add seeder");
    wait_for_summary(&seeder, seeder_added.id, Duration::from_secs(15), "seeder ready", |s| {
        s.state == DownloadState::Completed && s.torrent.as_ref().is_some_and(|t| t.seeding)
    })
    .await;
    let seeder_port = seeder.torrent_listen_port_async().await.expect("seeder port");
    tracker_peer_port.store(seeder_port, Ordering::Release);

    let leecher_db = tmp.path().join("leecher_data").join("leecher.db");
    let leecher_save_dir = tmp.path().join("leecher_dl");
    let leecher_cfg = EngineConfig::new(leecher_db.clone(), leecher_save_dir.clone());
    let leecher = DownloadEngine::new(leecher_cfg).expect("start leecher");
    configure_isolated_torrent_engine(
        &leecher,
        None,
        SeedingPolicy {
            mode: SeedingMode::StopAt100,
            ratio_limit_percent: 100,
            time_limit_secs: 0,
        },
    )
    .await;

    let added = leecher
        .add_download_async(make_add_params(
            format!("magnet:?xt=urn:btih:{info_hash}"),
            Some(&leecher_save_dir),
            "main",
            Some(TorrentSelection {
                info_hash: Some(info_hash.clone()),
                selected_file_indices: None,
                torrent_base64: Some(torrent_b64),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::StopAt100,
                    ratio_limit_percent: 100,
                    time_limit_secs: 0,
                }),
                sequential: false,
                preview_token: None,
            }),
            false,
        ))
        .await
        .expect("add leecher");

    let mid = wait_for_summary(
        &leecher,
        added.id,
        Duration::from_secs(15),
        "partial progress before pause",
        |s| s.downloaded_bytes >= 64 * 1024 && s.state == DownloadState::Downloading,
    )
    .await;
    assert!(mid.downloaded_bytes < 4 * 1024 * 1024);

    leecher.pause(added.id).await.expect("pause mid-transfer");
    let paused = wait_for_summary(
        &leecher,
        added.id,
        Duration::from_secs(10),
        "paused state",
        |s| s.state == DownloadState::Paused,
    )
    .await;
    assert!(paused.downloaded_bytes > 0);

    leecher.shutdown_graceful().await;
    drop(leecher);

    // Uncap seeder upload so resume finishes rapidly.
    configure_isolated_torrent_engine(
        &seeder,
        None,
        SeedingPolicy {
            mode: SeedingMode::Unlimited,
            ratio_limit_percent: 100,
            time_limit_secs: 600,
        },
    )
    .await;

    let leecher2 =
        DownloadEngine::new(EngineConfig::new(leecher_db, leecher_save_dir.clone()))
            .expect("restart leecher");
    leecher2
        .resume_async(added.id, true)
        .await
        .expect("resume fastresume torrent");
    wait_for_summary(
        &leecher2,
        added.id,
        Duration::from_secs(20),
        "fastresume completed",
        |s| s.state == DownloadState::Completed,
    )
    .await;

    // Single-file torrent writes directly inside save_dir.
    assert_eq!(
        sha256_file(&leecher_save_dir.join("large.bin")),
        expected_hashes["large.bin"]
    );

    tracker_stop.store(true, Ordering::Release);
    tracker_handle.abort();
    leecher2.shutdown_graceful().await;
    seeder.shutdown_graceful().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seeding_policy_and_orthogonal_queue_concurrency() {
    let tmp = TempDir::new().expect("tempdir");
    let tracker_peer_port = Arc::new(AtomicU16::new(0));
    let tracker_stop = Arc::new(AtomicBool::new(false));
    let (tracker_url, tracker_handle) =
        spawn_mock_http_tracker(Arc::clone(&tracker_peer_port), Arc::clone(&tracker_stop)).await;

    let seeder_save_dir = tmp.path().join("seeder_dl");
    let payload = deterministic_bytes(91, 128 * 1024);
    let (torrent_bytes, info_hash, _) = create_torrent_fixture(
        &seeder_save_dir,
        "data.bin",
        &tracker_url,
        &[("data.bin", payload)],
        16_384,
    )
    .await;
    let torrent_b64 = base64::engine::general_purpose::STANDARD.encode(&torrent_bytes);

    let seeder = DownloadEngine::new(EngineConfig::new(
        tmp.path().join("seeder_data").join("seeder.db"),
        seeder_save_dir.clone(),
    ))
    .expect("start seeder");
    configure_isolated_torrent_engine(
        &seeder,
        None,
        SeedingPolicy {
            mode: SeedingMode::Unlimited,
            ratio_limit_percent: 100,
            time_limit_secs: 600,
        },
    )
    .await;
    let seeder_added = seeder
        .add_download_async(make_add_params(
            format!("magnet:?xt=urn:btih:{info_hash}"),
            Some(&seeder_save_dir),
            "main",
            Some(TorrentSelection {
                info_hash: Some(info_hash.clone()),
                selected_file_indices: None,
                torrent_base64: Some(torrent_b64.clone()),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::Unlimited,
                    ratio_limit_percent: 100,
                    time_limit_secs: 600,
                }),
                sequential: false,
                preview_token: None,
            }),
            false,
        ))
        .await
        .expect("add seeder");
    wait_for_summary(&seeder, seeder_added.id, Duration::from_secs(15), "seeder ready", |s| {
        s.state == DownloadState::Completed && s.torrent.as_ref().is_some_and(|t| t.seeding)
    })
    .await;
    tracker_peer_port.store(
        seeder.torrent_listen_port_async().await.expect("seeder port"),
        Ordering::Release,
    );

    let recorder = Arc::new(RecordingPowerExecutor::default());
    let mut cfg = EngineConfig::new(
        tmp.path().join("leecher_data").join("leecher.db"),
        tmp.path().join("leecher_dl"),
    );
    cfg.power_executor = recorder.clone();
    let leecher = DownloadEngine::new(cfg).expect("start leecher");
    configure_isolated_torrent_engine(
        &leecher,
        None,
        SeedingPolicy {
            mode: SeedingMode::SeedUntilRatio,
            ratio_limit_percent: 100,
            time_limit_secs: 600,
        },
    )
    .await;

    // Configure queue with max_concurrent=1 and PostQueueAction::ExitApp (grace=0s via mock).
    leecher
        .upsert_queue_async(QueueConfig {
            id: "seed_q".to_string(),
            name: "SeedQueue".to_string(),
            max_concurrent: 1,
            max_retries: 2,
            speed_limit_bps: None,
            schedule: ScheduleConfig::default(),
            post_action: PostQueueAction::ExitApp,
            post_action_grace_secs: 0,
            running: false,
        })
        .await
        .expect("upsert seed_q");

    // 1. Complete torrent under SeedUntilRatio(1.0x) -> actively seeding in queue `seed_q`.
    let peer1_added = leecher
        .add_download_async(make_add_params(
            format!("magnet:?xt=urn:btih:{info_hash}"),
            Some(&tmp.path().join("leecher_dl")),
            "seed_q",
            Some(TorrentSelection {
                info_hash: Some(info_hash.clone()),
                selected_file_indices: None,
                torrent_base64: Some(torrent_b64.clone()),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::SeedUntilRatio,
                    ratio_limit_percent: 100,
                    time_limit_secs: 600,
                }),
                sequential: false,
                preview_token: None,
            }),
            false,
        ))
        .await
        .expect("add peer1");

    let seeding_state = wait_for_summary(
        &leecher,
        peer1_added.id,
        Duration::from_secs(15),
        "peer1 completed and seeding",
        |s| s.state == DownloadState::Completed && s.torrent.as_ref().is_some_and(|t| t.seeding),
    )
    .await;
    assert_eq!(seeding_state.state, DownloadState::Completed);

    // 2. Enqueue an HTTP download in the SAME max_concurrent=1 queue while torrent is seeding.
    //    Seeding must NOT occupy the queue concurrency slot, and finishing the HTTP download
    //    must trigger PostQueueAction after cleanly pausing active seeders.
    let http_payload = Arc::new(deterministic_bytes(3, 16 * 1024));
    let (http_url, http_handle) = spawn_http_file_server(http_payload).await;
    let mut http_params = make_add_params(
        http_url,
        Some(&tmp.path().join("leecher_dl")),
        "seed_q",
        None,
        false,
    );
    http_params.start_mode = StartMode::Queue;
    let http_added = leecher
        .add_download_async(http_params)
        .await
        .expect("add http in same queue");
    leecher
        .start_queue("seed_q")
        .await
        .expect("start seed_q queue");
    wait_for_summary(
        &leecher,
        http_added.id,
        Duration::from_secs(10),
        "http completed despite active seeder",
        |s| s.state == DownloadState::Completed,
    )
    .await;

    // Wait briefly for PostQueueAction(grace=0) to pause active seeders & invoke mock executor.
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if !recorder.snapshot().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(recorder.snapshot(), vec![PostQueueAction::ExitApp]);

    let after_post_action = leecher
        .inspect_download_async(peer1_added.id)
        .await
        .expect("inspect after post action")
        .item;
    assert!(
        !after_post_action.torrent.as_ref().is_some_and(|t| t.seeding),
        "PostQueueAction must pause active seeders before executing system power action"
    );

    // 3. Re-enable seeding with SeedUntilRatio(1.0x) and let a second peer pull from peer1
    //    so peer1 crosses uploaded_bytes >= selected_bytes and auto-stops seeding.
    seeder.pause(seeder_added.id).await.ok();
    seeder.remove(seeder_added.id, false).await.expect("remove original seeder");
    let restarted_seeding = leecher
        .start_seeding_async(
            peer1_added.id,
            Some(SeedingPolicy {
                mode: SeedingMode::SeedUntilRatio,
                ratio_limit_percent: 100,
                time_limit_secs: 600,
            }),
        )
        .await
        .expect("restart seeding on peer1");
    assert!(restarted_seeding.torrent.as_ref().is_some_and(|t| t.seeding));

    let peer1_port = leecher
        .torrent_listen_port_async()
        .await
        .expect("peer1 listen port");
    tracker_peer_port.store(peer1_port, Ordering::Release);

    let peer2 = DownloadEngine::new(EngineConfig::new(
        tmp.path().join("peer2_data").join("peer2.db"),
        tmp.path().join("peer2_dl"),
    ))
    .expect("start peer2");
    configure_isolated_torrent_engine(
        &peer2,
        None,
        SeedingPolicy {
            mode: SeedingMode::StopAt100,
            ratio_limit_percent: 100,
            time_limit_secs: 0,
        },
    )
    .await;
    let peer2_added = peer2
        .add_download_async(make_add_params(
            format!("magnet:?xt=urn:btih:{info_hash}"),
            Some(&tmp.path().join("peer2_dl")),
            "main",
            Some(TorrentSelection {
                info_hash: Some(info_hash),
                selected_file_indices: None,
                torrent_base64: Some(torrent_b64),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::StopAt100,
                    ratio_limit_percent: 100,
                    time_limit_secs: 0,
                }),
                sequential: false,
                preview_token: None,
            }),
            false,
        ))
        .await
        .expect("add peer2");
    let peer2_done = wait_for_summary(&peer2, peer2_added.id, Duration::from_secs(15), "peer2 done", |s| {
        s.state == DownloadState::Completed
    })
    .await;
    assert!(!peer2_done.torrent.as_ref().is_some_and(|t| t.seeding));

    wait_for_summary(
        &leecher,
        peer1_added.id,
        Duration::from_secs(10),
        "peer1 auto-stops seeding at 1.0x ratio",
        |s| s.torrent.as_ref().is_some_and(|t| !t.seeding && t.uploaded_bytes >= 128 * 1024),
    )
    .await;

    http_handle.abort();
    tracker_stop.store(true, Ordering::Release);
    tracker_handle.abort();
    peer2.shutdown_graceful().await;
    leecher.shutdown_graceful().await;
    seeder.shutdown_graceful().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn path_traversal_rejection_and_incognito_ephemeral_isolation() {
    let tmp = TempDir::new().expect("tempdir");
    let tracker_peer_port = Arc::new(AtomicU16::new(0));
    let tracker_stop = Arc::new(AtomicBool::new(false));
    let (tracker_url, tracker_handle) =
        spawn_mock_http_tracker(Arc::clone(&tracker_peer_port), Arc::clone(&tracker_stop)).await;

    let engine = DownloadEngine::new(EngineConfig::new(
        tmp.path().join("zing.db"),
        tmp.path().join("downloads"),
    ))
    .expect("start engine");
    configure_isolated_torrent_engine(
        &engine,
        None,
        SeedingPolicy {
            mode: SeedingMode::StopAt100,
            ratio_limit_percent: 100,
            time_limit_secs: 0,
        },
    )
    .await;

    // 1. Path traversal `../evil.exe` & Windows reserved device `CON.txt` must be rejected.
    let traversal_bytes = build_malicious_torrent_bytes("bad_pack", &["..", "evil.exe"]);
    let traversal_b64 = base64::engine::general_purpose::STANDARD.encode(&traversal_bytes);
    let traversal_err = engine
        .preview_torrent_async(None, Some(traversal_b64.clone()), HashMap::new(), Vec::new(), None)
        .await
        .expect_err("traversal torrent preview must fail");
    assert!(
        matches!(traversal_err, CoreError::TorrentMetadata(_) | CoreError::InvalidUrl(_)),
        "unexpected error variant: {traversal_err:?}"
    );
    assert!(!tmp.path().join("evil.exe").exists());

    let reserved_bytes = build_malicious_torrent_bytes("bad_dev", &["CON.txt"]);
    let reserved_b64 = base64::engine::general_purpose::STANDARD.encode(&reserved_bytes);
    let reserved_err = engine
        .preview_torrent_async(None, Some(reserved_b64), HashMap::new(), Vec::new(), None)
        .await
        .expect_err("reserved device filename must fail");
    assert!(
        matches!(reserved_err, CoreError::TorrentMetadata(_) | CoreError::InvalidUrl(_)),
        "unexpected error variant: {reserved_err:?}"
    );

    // Also verify enqueueing a traversal torrent fails before touching disk.
    match engine
        .add_download_async(make_add_params(
            "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
            Some(&tmp.path().join("downloads")),
            "main",
            Some(TorrentSelection {
                info_hash: None,
                selected_file_indices: None,
                torrent_base64: Some(traversal_b64),
                seeding_policy: None,
                sequential: false,
                preview_token: None,
            }),
            false,
        ))
        .await
    {
        Err(err) => {
            assert!(
                matches!(err, CoreError::TorrentMetadata(_) | CoreError::InvalidUrl(_)),
                "unexpected enqueue error: {err:?}"
            );
        }
        Ok(bad_added) => {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let detail = engine
                    .inspect_download_async(bad_added.id)
                    .await
                    .expect("inspect failed bad torrent");
                if detail.item.state == DownloadState::Error {
                    break;
                }
                assert!(Instant::now() < deadline, "bad torrent stayed {:?}", detail.item.state);
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    assert!(!tmp.path().join("evil.exe").exists());

    // 2. Incognito (`ephemeral_session: true`) keeps zero real infohash/magnet/meta traces on disk.
    let seeder_save = tmp.path().join("seeder_dl");
    let payload = deterministic_bytes(17, 64 * 1024);
    let (good_bytes, real_info_hash, hashes) = create_torrent_fixture(
        &seeder_save,
        "secret.bin",
        &tracker_url,
        &[("secret.bin", payload)],
        16_384,
    )
    .await;
    let good_b64 = base64::engine::general_purpose::STANDARD.encode(&good_bytes);

    let seeder = DownloadEngine::new(EngineConfig::new(
        tmp.path().join("seeder_data").join("seeder.db"),
        seeder_save.clone(),
    ))
    .expect("start seeder");
    configure_isolated_torrent_engine(
        &seeder,
        None,
        SeedingPolicy {
            mode: SeedingMode::Unlimited,
            ratio_limit_percent: 100,
            time_limit_secs: 600,
        },
    )
    .await;
    let s_added = seeder
        .add_download_async(make_add_params(
            format!("magnet:?xt=urn:btih:{real_info_hash}"),
            Some(&seeder_save),
            "main",
            Some(TorrentSelection {
                info_hash: Some(real_info_hash.clone()),
                selected_file_indices: None,
                torrent_base64: Some(good_b64.clone()),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::Unlimited,
                    ratio_limit_percent: 100,
                    time_limit_secs: 600,
                }),
                sequential: false,
                preview_token: None,
            }),
            false,
        ))
        .await
        .expect("add seeder");
    wait_for_summary(&seeder, s_added.id, Duration::from_secs(15), "seeder ready", |s| {
        s.state == DownloadState::Completed && s.torrent.as_ref().is_some_and(|t| t.seeding)
    })
    .await;
    tracker_peer_port.store(
        seeder.torrent_listen_port_async().await.expect("seeder port"),
        Ordering::Release,
    );

    let incog_added = engine
        .add_download_async(make_add_params(
            format!("magnet:?xt=urn:btih:{real_info_hash}"),
            Some(&tmp.path().join("downloads")),
            "main",
            Some(TorrentSelection {
                info_hash: Some(real_info_hash.clone()),
                selected_file_indices: None,
                torrent_base64: Some(good_b64),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::StopAt100,
                    ratio_limit_percent: 100,
                    time_limit_secs: 0,
                }),
                sequential: false,
                preview_token: None,
            }),
            true,
        ))
        .await
        .expect("add incognito torrent");

    wait_for_summary(&engine, incog_added.id, Duration::from_secs(15), "incog completed", |s| {
        s.state == DownloadState::Completed
    })
    .await;
    assert_eq!(
        sha256_file(&tmp.path().join("downloads").join("secret.bin")),
        hashes["secret.bin"]
    );

    // Zero `.torrent` metadata file written under `<data_dir>/torrent/meta/` and DB info_hash redacted.
    let meta_torrent_path = tmp
        .path()
        .join("torrent")
        .join("meta")
        .join(format!("{}.torrent", incog_added.id));
    assert!(!meta_torrent_path.exists());

    use rusqlite::OptionalExtension;
    let conn = rusqlite::Connection::open(tmp.path().join("zing.db")).expect("open sqlite");
    let stored_torrent: Option<String> = conn
        .query_row(
            "SELECT info_hash FROM torrents WHERE download_id = ?1",
            [incog_added.id.to_string()],
            |r| r.get(0),
        )
        .optional()
        .expect("query incognito torrent row");
    assert!(
        stored_torrent.is_none(),
        "ephemeral torrent must never be persisted to SQLite torrents table, got {stored_torrent:?}"
    );
    let stored_files_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM torrent_files WHERE download_id = ?1",
            [incog_added.id.to_string()],
            |r| r.get(0),
        )
        .expect("count incognito torrent_files");
    assert_eq!(stored_files_count, 0);
    let stored_dl: Option<String> = conn
        .query_row(
            "SELECT url FROM downloads WHERE id = ?1",
            [incog_added.id.to_string()],
            |r| r.get(0),
        )
        .optional()
        .expect("query incognito downloads row");
    assert!(stored_dl.is_none());

    engine.remove(incog_added.id, false).await.expect("remove incog");
    drop(conn);
    tracker_stop.store(true, Ordering::Release);
    tracker_handle.abort();
    seeder.shutdown_graceful().await;
    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn p1_5_torrent_files_progress_duplicate_guard_and_idle_preview_teardown() {
    let tmp = TempDir::new().expect("create tempdir");
    let tracker_peer_port = Arc::new(AtomicU16::new(0));
    let tracker_stop = Arc::new(AtomicBool::new(false));
    let (tracker_url, tracker_handle) =
        spawn_mock_http_tracker(Arc::clone(&tracker_peer_port), Arc::clone(&tracker_stop)).await;

    let files = [
        ("f1.bin", deterministic_bytes(0x31, 48 * 1024)),
        ("f2.bin", deterministic_bytes(0x52, 32 * 1024)),
    ];
    let (torrent_bytes, info_hash, _) = create_torrent_fixture(
        &tmp.path().join("seed_src").join("p15_pack"),
        "p15_pack",
        &tracker_url,
        &files,
        16 * 1024,
    )
    .await;
    let torrent_b64 = base64::engine::general_purpose::STANDARD.encode(&torrent_bytes);

    // Populate seeder data folder so seeder owns full payload immediately.
    let seeder_dl = tmp.path().join("seeder_dl");
    std::fs::create_dir_all(seeder_dl.join("p15_pack")).unwrap();
    for (rel, payload) in &files {
        std::fs::write(seeder_dl.join("p15_pack").join(rel), payload).unwrap();
    }
    let seeder = DownloadEngine::new(EngineConfig::new(
        tmp.path().join("seeder_data").join("seed.db"),
        seeder_dl.clone(),
    ))
    .unwrap();
    configure_isolated_torrent_engine(
        &seeder,
        None,
        SeedingPolicy {
            mode: SeedingMode::Unlimited,
            ratio_limit_percent: 100,
            time_limit_secs: 600,
        },
    )
    .await;
    let seed_added = seeder
        .add_download_async(make_add_params(
            format!("magnet:?xt=urn:btih:{info_hash}"),
            Some(&seeder_dl),
            "main",
            Some(TorrentSelection {
                info_hash: Some(info_hash.clone()),
                selected_file_indices: None,
                torrent_base64: Some(torrent_b64.clone()),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::Unlimited,
                    ratio_limit_percent: 100,
                    time_limit_secs: 600,
                }),
                sequential: false,
                preview_token: None,
            }),
            false,
        ))
        .await
        .unwrap();
    wait_for_summary(&seeder, seed_added.id, Duration::from_secs(15), "seeder ready", |s| {
        s.state == DownloadState::Completed && s.torrent.as_ref().is_some_and(|t| t.seeding)
    })
    .await;
    let seeder_port = seeder.torrent_listen_port_async().await.unwrap();
    tracker_peer_port.store(seeder_port, Ordering::Release);

    let leecher_db = tmp.path().join("leecher_data").join("leecher.db");
    let leecher_dl = tmp.path().join("leecher_dl");
    let leecher =
        DownloadEngine::new(EngineConfig::new(leecher_db.clone(), leecher_dl.clone())).unwrap();
    configure_isolated_torrent_engine(
        &leecher,
        None,
        SeedingPolicy {
            mode: SeedingMode::Unlimited,
            ratio_limit_percent: 100,
            time_limit_secs: 600,
        },
    )
    .await;

    // 1. Magnet preview spins up TorrentRuntime, then canceling/ignoring it tears down idle runtime.
    let magnet = format!(
        "magnet:?xt=urn:btih:{info_hash}&tr={}",
        urlencoding_pct_local(&tracker_url)
    );
    let preview = leecher
        .preview_torrent_async(Some(magnet.clone()), None, HashMap::new(), Vec::new(), None)
        .await
        .expect("magnet preview");
    assert_eq!(preview.info_hash, info_hash);
    assert!(leecher.is_torrent_runtime_active());
    tokio::time::sleep(Duration::from_millis(1800)).await;
    assert!(
        !leecher.is_torrent_runtime_active(),
        "idle TorrentRuntime must tear down automatically after magnet preview without add_download"
    );

    // 2. Completing a multi-file download syncs `torrent_files.downloaded_bytes` in SQLite.
    let dl1 = leecher
        .add_download_async(make_add_params(
            magnet.clone(),
            Some(&leecher_dl),
            "main",
            Some(TorrentSelection {
                info_hash: Some(info_hash.clone()),
                selected_file_indices: Some(vec![0, 1]),
                torrent_base64: Some(torrent_b64.clone()),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::Unlimited,
                    ratio_limit_percent: 100,
                    time_limit_secs: 600,
                }),
                sequential: false,
                preview_token: None,
            }),
            false,
        ))
        .await
        .unwrap();
    wait_for_summary(&leecher, dl1.id, Duration::from_secs(20), "dl1 done", |s| {
        s.state == DownloadState::Completed
    })
    .await;

    let conn = rusqlite::Connection::open(&leecher_db).unwrap();
    let mut stmt = conn
        .prepare("SELECT length_bytes, downloaded_bytes FROM torrent_files WHERE download_id = ?1 ORDER BY file_index")
        .unwrap();
    let rows: Vec<(i64, i64)> = stmt
        .query_map([dl1.id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().all(|&(len, done)| len > 0 && done == len),
        "torrent_files.downloaded_bytes must equal length_bytes after completion: {rows:?}"
    );

    // 3. Duplicate active info_hash fails cleanly WITHOUT purging the active sibling download.
    let dl2 = leecher
        .add_download_async(make_add_params(
            format!("magnet:?xt=urn:btih:{info_hash}"),
            Some(&leecher_dl),
            "main",
            Some(TorrentSelection {
                info_hash: Some(info_hash.clone()),
                selected_file_indices: Some(vec![0]),
                torrent_base64: Some(torrent_b64),
                seeding_policy: Some(SeedingPolicy {
                    mode: SeedingMode::StopAt100,
                    ratio_limit_percent: 100,
                    time_limit_secs: 0,
                }),
                sequential: false,
                preview_token: None,
            }),
            false,
        ))
        .await
        .unwrap();
    let dl2_done = wait_for_summary(&leecher, dl2.id, Duration::from_secs(10), "dl2 err", |s| {
        matches!(s.state, DownloadState::Error | DownloadState::Completed)
    })
    .await;
    assert_eq!(
        dl2_done.state,
        DownloadState::Error,
        "duplicate active info_hash must fail instead of sharing/overwriting active sibling handle"
    );
    leecher.remove(dl2.id, false).await.unwrap();
    let dl1_insp = leecher.inspect_download_async(dl1.id).await.unwrap();
    assert_eq!(dl1_insp.item.state, DownloadState::Completed);

    drop(stmt);
    drop(conn);
    tracker_stop.store(true, Ordering::Release);
    tracker_handle.abort();
    seeder.shutdown_graceful().await;
    leecher.shutdown_graceful().await;
}

fn urlencoding_pct_local(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}
