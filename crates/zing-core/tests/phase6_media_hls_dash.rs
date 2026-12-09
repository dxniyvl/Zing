use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use zing_core::media::{probe_with_ffprobe, resolve_ffmpeg_binary, resolve_ffprobe_binary};
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{
    AddDownloadParams, DownloadState, ErrorCode, ExtReportMediaStreamParams, MediaSelection,
    MediaStreamKind, StartMode,
};

struct StaticMediaServer {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl StaticMediaServer {
    async fn start(routes: HashMap<String, (String, Vec<u8>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind media fixture server");
        let addr = listener.local_addr().expect("local addr");
        let routes = Arc::new(routes);
        let (tx, mut rx) = oneshot::channel();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut rx => break,
                    accept_res = listener.accept() => {
                        let Ok((mut stream, _)) = accept_res else { break; };
                        let routes = routes.clone();
                        tokio::spawn(async move {
                            let (read_half, mut write_half) = stream.split();
                            let mut reader = BufReader::new(read_half);
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let path = req_line.split_whitespace().nth(1).unwrap_or("/").to_string();
                            loop {
                                let mut hdr = String::new();
                                if reader.read_line(&mut hdr).await.unwrap_or(0) == 0 || hdr.trim().is_empty() {
                                    break;
                                }
                            }
                            if let Some((ct, body)) = routes.get(&path) {
                                let header = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = write_half.write_all(header.as_bytes()).await;
                                let _ = write_half.write_all(body).await;
                            } else {
                                let _ = write_half.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                            }
                            let _ = write_half.flush().await;
                        });
                    }
                }
            }
        });

        Self {
            addr,
            shutdown_tx: Some(tx),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

impl Drop for StaticMediaServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

fn generate_hls_and_dash_fixtures(dir: &Path, ffmpeg_bin: &Path) -> HashMap<String, (String, Vec<u8>)> {
    let mut routes = HashMap::new();

    // 1. Generate a 2-second test MP4 source with video + audio
    let src_mp4 = dir.join("source.mp4");
    let status = Command::new(ffmpeg_bin)
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x180:rate=25",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-g",
            "25",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
        ])
        .arg(&src_mp4)
        .status()
        .expect("run ffmpeg source gen");
    assert!(status.success(), "ffmpeg source generation failed");

    // 2. Generate AES-128 encrypted HLS playlist + segments
    let hls_dir = dir.join("hls");
    std::fs::create_dir_all(&hls_dir).unwrap();
    let key_bytes: [u8; 16] = [
        0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf, 0x4f,
        0x3c,
    ];
    let key_path = hls_dir.join("enc.key");
    std::fs::write(&key_path, key_bytes).unwrap();
    let keyinfo_path = hls_dir.join("enc.keyinfo");
    std::fs::write(
        &keyinfo_path,
        format!(
            "/hls/key.bin\n{}\n000102030405060708090a0b0c0d0e0f\n",
            key_path.display()
        ),
    )
    .unwrap();

    let hls_high_m3u8 = hls_dir.join("high.m3u8");
    let status = Command::new(ffmpeg_bin)
        .arg("-y")
        .arg("-i")
        .arg(&src_mp4)
        .args([
            "-c",
            "copy",
            "-hls_time",
            "1",
            "-hls_playlist_type",
            "vod",
            "-hls_key_info_file",
        ])
        .arg(&keyinfo_path)
        .arg("-hls_segment_filename")
        .arg(hls_dir.join("seg_%03d.ts"))
        .arg(&hls_high_m3u8)
        .status()
        .expect("run ffmpeg hls gen");
    assert!(status.success(), "ffmpeg HLS AES-128 generation failed");

    let hls_low_m3u8 = hls_dir.join("low.m3u8");
    let status_low = Command::new(ffmpeg_bin)
        .arg("-y")
        .arg("-i")
        .arg(&src_mp4)
        .args([
            "-vf",
            "scale=160:90",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "48k",
            "-hls_time",
            "1",
            "-hls_playlist_type",
            "vod",
            "-hls_segment_filename",
        ])
        .arg(hls_dir.join("low_seg_%03d.ts"))
        .arg(&hls_low_m3u8)
        .status()
        .expect("run ffmpeg hls low gen");
    assert!(status_low.success(), "ffmpeg HLS low variant generation failed");

    let master_m3u8 = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=320x180,CODECS=\"avc1.640015,mp4a.40.2\"
/hls/high.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=160x90,CODECS=\"avc1.640015,mp4a.40.2\"
/hls/low.m3u8
";
    routes.insert(
        "/hls/master.m3u8".to_string(),
        ("application/vnd.apple.mpegurl".to_string(), master_m3u8.as_bytes().to_vec()),
    );
    routes.insert(
        "/hls/key.bin".to_string(),
        ("application/octet-stream".to_string(), key_bytes.to_vec()),
    );
    for entry in std::fs::read_dir(&hls_dir).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        if name.ends_with(".m3u8") {
            let content = std::fs::read_to_string(&p).unwrap();
            let rewritten = if name == "low.m3u8" {
                content.replace("low_seg_", "/hls/low_seg_")
            } else {
                content.replace("seg_", "/hls/seg_")
            };
            routes.insert(
                format!("/hls/{name}"),
                ("application/vnd.apple.mpegurl".to_string(), rewritten.into_bytes()),
            );
        } else if name.ends_with(".ts") {
            routes.insert(
                format!("/hls/{name}"),
                ("video/mp2t".to_string(), std::fs::read(&p).unwrap()),
            );
        }
    }

    // 3. Generate MPEG-DASH MPD + fMP4 video/audio segments
    let dash_dir = dir.join("dash");
    std::fs::create_dir_all(&dash_dir).unwrap();
    let dash_mpd = dash_dir.join("manifest.mpd");
    let status = Command::new(ffmpeg_bin)
        .current_dir(&dash_dir)
        .arg("-y")
        .arg("-i")
        .arg(&src_mp4)
        .args([
            "-map",
            "0:v:0",
            "-map",
            "0:a:0",
            "-c",
            "copy",
            "-seg_duration",
            "1",
            "-use_template",
            "1",
            "-use_timeline",
            "1",
            "-f",
            "dash",
            "manifest.mpd",
        ])
        .status()
        .expect("run ffmpeg dash gen");
    assert!(status.success(), "ffmpeg DASH generation failed");

    for entry in std::fs::read_dir(&dash_dir).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().into_owned();
        let ct = if name.ends_with(".mpd") {
            "application/dash+xml"
        } else {
            "video/iso.segment"
        };
        routes.insert(format!("/dash/{name}"), (ct.to_string(), std::fs::read(&p).unwrap()));
    }
    let _ = dash_mpd;

    // 4. DRM-protected fixtures (for negative tests)
    let drm_m3u8 = "\
#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://drm.example.com/key1\",KEYFORMAT=\"com.apple.streamingkeydelivery\"
#EXTINF:4.0,
/hls/seg_000.ts
#EXT-X-ENDLIST
";
    routes.insert(
        "/drm/stream.m3u8".to_string(),
        ("application/vnd.apple.mpegurl".to_string(), drm_m3u8.as_bytes().to_vec()),
    );

    let drm_mpd = r#"<?xml version="1.0" encoding="utf-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed" value="Widevine"/>
      <Representation id="1" bandwidth="1500000" width="1280" height="720" codecs="avc1.64001f">
        <BaseURL>/dash/init-stream0.m4s</BaseURL>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
    routes.insert(
        "/drm/manifest.mpd".to_string(),
        ("application/dash+xml".to_string(), drm_mpd.as_bytes().to_vec()),
    );

    routes
}

fn test_engine(tmp: &TempDir) -> DownloadEngine {
    let db_path = tmp.path().join("state.db");
    let save_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&save_dir).unwrap();
    let cfg = EngineConfig::new(db_path, save_dir);
    DownloadEngine::new(cfg).expect("start engine")
}

#[tokio::test]
async fn hls_multivariant_aes128_and_dash_mux_pass_ffprobe() {
    let ffmpeg_bin = resolve_ffmpeg_binary(None).expect("ffmpeg must be available on PATH");
    let ffprobe_bin = resolve_ffprobe_binary(None).expect("ffprobe must be available on PATH");

    let tmp = TempDir::new().unwrap();
    let fixtures_dir = tmp.path().join("fixtures");
    std::fs::create_dir_all(&fixtures_dir).unwrap();
    let routes = generate_hls_and_dash_fixtures(&fixtures_dir, &ffmpeg_bin);
    let server = StaticMediaServer::start(routes).await;

    let engine = test_engine(&tmp);
    assert!(engine.ffmpeg_available());

    // 1. Report HLS master playlist via ext.report_media_stream
    let hls_url = server.url("/hls/master.m3u8");
    let hls_summary = engine
        .report_media_stream_async(ExtReportMediaStreamParams {
            tab_id: 7,
            tab_url: Some("https://video.example.com/watch/1".to_string()),
            page_title: Some("AES128 Test Video".to_string()),
            manifest_url: hls_url.clone(),
            stream_type: MediaStreamKind::Hls,
            mime_type: Some("application/vnd.apple.mpegurl".to_string()),
            content_length: None,
            headers: HashMap::new(),
            cookies: Vec::new(),
            ephemeral_session: false,
        })
        .await
        .expect("probe HLS master");

    assert_eq!(hls_summary.stream_type, MediaStreamKind::Hls);
    assert!(!hls_summary.drm_protected);
    assert!(hls_summary.aes_128_encrypted);
    assert_eq!(hls_summary.video_variants.len(), 2);
    assert_eq!(hls_summary.video_variants[0].height, 180);

    // Download & mux top HLS variant
    let mut hls_add = AddDownloadParams::new(hls_url);
    hls_add.filename_override = Some("hls_out.mp4".to_string());
    hls_add.start_mode = StartMode::Now;
    hls_add.media_selection = Some(MediaSelection {
        stream_key: hls_summary.stream_key.clone(),
        video_variant_id: Some(hls_summary.video_variants[0].variant_id.clone()),
        audio_track_id: None,
        subtitle_track_ids: Vec::new(),
        container: "mp4".to_string(),
        ..Default::default()
    });
    let hls_item = engine.add_download_async(hls_add).await.expect("add HLS");
    let hls_done = engine
        .wait_for_terminal(hls_item.id, Duration::from_secs(30))
        .await
        .expect("HLS terminal");
    assert_eq!(
        hls_done.state,
        DownloadState::Completed,
        "HLS download failed: {:?}",
        hls_done.error
    );
    let hls_out_path = PathBuf::from(&hls_done.save_dir).join(&hls_done.filename);
    let hls_probe = probe_with_ffprobe(&ffprobe_bin, hls_out_path.to_str().unwrap())
        .await
        .expect("ffprobe HLS output");
    assert!(hls_probe.has_video, "HLS mp4 missing video stream");
    assert!(hls_probe.has_audio, "HLS mp4 missing audio stream");
    let hls_dur = hls_probe.duration_seconds.unwrap_or(0.0);
    assert!(
        (1.5..=2.5).contains(&hls_dur),
        "unexpected HLS duration: {hls_dur}"
    );

    // 2. Probe & download MPEG-DASH manifest with separate video + audio representations
    let dash_url = server.url("/dash/manifest.mpd");
    let dash_summary = engine
        .probe_media_manifest_async(
            &dash_url,
            Some(MediaStreamKind::Dash),
            Some("DASH Test Video"),
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect("probe DASH");
    assert_eq!(dash_summary.stream_type, MediaStreamKind::Dash);
    assert!(!dash_summary.drm_protected);
    assert!(!dash_summary.video_variants.is_empty());
    assert!(!dash_summary.audio_tracks.is_empty());

    let mut dash_add = AddDownloadParams::new(dash_url);
    dash_add.filename_override = Some("dash_out.mp4".to_string());
    dash_add.start_mode = StartMode::Now;
    dash_add.media_selection = Some(MediaSelection {
        stream_key: dash_summary.stream_key.clone(),
        video_variant_id: Some(dash_summary.video_variants[0].variant_id.clone()),
        audio_track_id: Some(dash_summary.audio_tracks[0].track_id.clone()),
        subtitle_track_ids: Vec::new(),
        container: "mp4".to_string(),
        ..Default::default()
    });
    let dash_item = engine.add_download_async(dash_add).await.expect("add DASH");
    let dash_done = engine
        .wait_for_terminal(dash_item.id, Duration::from_secs(30))
        .await
        .expect("DASH terminal");
    assert_eq!(
        dash_done.state,
        DownloadState::Completed,
        "DASH download failed: {:?}",
        dash_done.error
    );
    let dash_out_path = PathBuf::from(&dash_done.save_dir).join(&dash_done.filename);
    let dash_probe = probe_with_ffprobe(&ffprobe_bin, dash_out_path.to_str().unwrap())
        .await
        .expect("ffprobe DASH output");
    assert!(dash_probe.has_video, "DASH mp4 missing video stream");
    assert!(dash_probe.has_audio, "DASH mp4 missing audio stream");
    let dash_dur = dash_probe.duration_seconds.unwrap_or(0.0);
    assert!(
        (1.5..=2.5).contains(&dash_dur),
        "unexpected DASH duration: {dash_dur}"
    );

    // 3. Verify DRM-protected HLS and DASH manifests are flagged and rejected cleanly
    let drm_hls_summary = engine
        .probe_media_manifest_async(
            &server.url("/drm/stream.m3u8"),
            Some(MediaStreamKind::Hls),
            None,
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect("probe DRM HLS");
    assert!(drm_hls_summary.drm_protected);

    let drm_dash_summary = engine
        .probe_media_manifest_async(
            &server.url("/drm/manifest.mpd"),
            Some(MediaStreamKind::Dash),
            None,
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect("probe DRM DASH");
    assert!(drm_dash_summary.drm_protected);
    assert_eq!(drm_dash_summary.drm_system.as_deref(), Some("Widevine"));

    let mut drm_add = AddDownloadParams::new(server.url("/drm/manifest.mpd"));
    drm_add.start_mode = StartMode::Now;
    let drm_item = engine.add_download_async(drm_add).await.expect("add DRM");
    let drm_done = engine
        .wait_for_terminal(drm_item.id, Duration::from_secs(15))
        .await
        .expect("DRM terminal");
    assert_eq!(drm_done.state, DownloadState::Error);
    assert_eq!(
        drm_done.error.as_ref().map(|e| e.code),
        Some(ErrorCode::DrmProtected)
    );
}

async fn start_recording_server(
    routes: HashMap<String, (String, Vec<u8>)>,
) -> (
    SocketAddr,
    Arc<std::sync::Mutex<Vec<(String, HashMap<String, String>)>>>,
    oneshot::Sender<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let routes = Arc::new(routes);
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded_clone = recorded.clone();
    let (tx, mut rx) = oneshot::channel();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accept_res = listener.accept() => {
                    let Ok((mut stream, _)) = accept_res else { break; };
                    let routes = routes.clone();
                    let recorded = recorded_clone.clone();
                    tokio::spawn(async move {
                        let (read_half, mut write_half) = stream.split();
                        let mut reader = BufReader::new(read_half);
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let path = req_line.split_whitespace().nth(1).unwrap_or("/").to_string();
                        let mut hdrs = HashMap::new();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':') {
                                hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                            }
                        }
                        recorded.lock().unwrap().push((path.clone(), hdrs));
                        if let Some((ct, body)) = routes.get(&path) {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = write_half.write_all(header.as_bytes()).await;
                            let _ = write_half.write_all(body).await;
                        } else {
                            let _ = write_half.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                        }
                        let _ = write_half.flush().await;
                    });
                }
            }
        }
    });

    (addr, recorded, tx)
}

#[tokio::test]
async fn security_cross_origin_manifest_strips_auth_and_cookie_headers() {
    // Foreign origin B hosting variant playlist
    let mut routes_b = HashMap::new();
    routes_b.insert(
        "/foreign/media.m3u8".to_string(),
        (
            "application/vnd.apple.mpegurl".to_string(),
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n/foreign/seg.ts\n#EXT-X-ENDLIST\n"
                .to_vec(),
        ),
    );
    let (addr_b, recorded_b, _tx_b) = start_recording_server(routes_b).await;

    // Trusted origin A hosting master playlist pointing to origin B
    let master = format!(
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=640x360\nhttp://{addr_b}/foreign/media.m3u8\n"
    );
    let mut routes_a = HashMap::new();
    routes_a.insert(
        "/master.m3u8".to_string(),
        ("application/vnd.apple.mpegurl".to_string(), master.into_bytes()),
    );
    let (addr_a, recorded_a, _tx_a) = start_recording_server(routes_a).await;

    let tmp = TempDir::new().unwrap();
    let engine = test_engine(&tmp);

    let mut headers = HashMap::new();
    headers.insert("Authorization".to_string(), "Bearer super-secret-token".to_string());
    headers.insert("Cookie".to_string(), "session=origin_a_only".to_string());
    headers.insert("Proxy-Authorization".to_string(), "Basic c2VjcmV0".to_string());
    headers.insert("Referer".to_string(), format!("http://{addr_a}/watch"));

    let cookies = vec![zing_ipc::CookieSpec {
        name: "host_only_cookie".to_string(),
        value: "secret_val".to_string(),
        domain: String::new(),
        path: "/".to_string(),
        secure: false,
        http_only: true,
        host_only: false,
        expires_at_ms: None,
    }];

    let _summary = engine
        .probe_media_manifest_async(
            &format!("http://{addr_a}/master.m3u8"),
            Some(MediaStreamKind::Hls),
            Some("Cross Origin Test"),
            &headers,
            &cookies,
            None,
        )
        .await
        .expect("probe cross-origin master");

    let reqs_a = recorded_a.lock().unwrap();
    assert_eq!(reqs_a.len(), 1);
    assert_eq!(
        reqs_a[0].1.get("authorization").map(String::as_str),
        Some("Bearer super-secret-token")
    );
    assert_eq!(
        reqs_a[0].1.get("cookie").map(String::as_str),
        Some("session=origin_a_only")
    );

    let reqs_b = recorded_b.lock().unwrap();
    assert_eq!(reqs_b.len(), 1);
    assert!(
        !reqs_b[0].1.contains_key("authorization"),
        "Authorization header leaked to foreign origin!"
    );
    assert!(
        !reqs_b[0].1.contains_key("cookie"),
        "Cookie header leaked to foreign origin!"
    );
    assert!(
        !reqs_b[0].1.contains_key("proxy-authorization"),
        "Proxy-Authorization header leaked to foreign origin!"
    );
}

#[tokio::test]
async fn security_ffmpeg_path_rejects_shell_wrappers_and_non_ffmpeg_binaries() {
    let tmp = TempDir::new().unwrap();
    let engine = test_engine(&tmp);

    for bad in [
        r"C:\evil\ffmpeg.bat",
        r"C:\evil\ffmpeg.cmd",
        r"C:\evil\ffmpeg.ps1",
        r"C:\Windows\System32\cmd.exe",
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
        r"C:\Windows\System32\calc.exe",
        r"C:\Windows\notepad.exe",
    ] {
        let res = engine
            .update_settings_async(serde_json::json!({ "ffmpeg_path": bad }))
            .await;
        assert!(res.is_err(), "expected ffmpeg_path '{bad}' to be rejected");
    }

    // Also reject a non-ffmpeg executable renamed to ffmpeg.exe
    let fake_ffmpeg = tmp.path().join("ffmpeg.exe");
    std::fs::copy(std::env::current_exe().unwrap(), &fake_ffmpeg).unwrap();
    let fake_res = engine
        .update_settings_async(serde_json::json!({
            "ffmpeg_path": fake_ffmpeg.to_string_lossy().to_string()
        }))
        .await;
    assert!(
        fake_res.is_err(),
        "expected non-ffmpeg binary renamed to ffmpeg.exe to fail -version verification"
    );

    // Real ffmpeg.exe must pass cleanly
    let real_ffmpeg = resolve_ffmpeg_binary(None).expect("ffmpeg on PATH");
    let ok_res = engine
        .update_settings_async(serde_json::json!({
            "ffmpeg_path": real_ffmpeg.to_string_lossy().to_string()
        }))
        .await;
    assert!(ok_res.is_ok(), "real ffmpeg.exe should be accepted: {:?}", ok_res);
}

#[tokio::test]
async fn security_manifest_size_cap_rejects_oversized_payload() {
    let big_body = vec![b'A'; 4096];
    let mut routes = HashMap::new();
    routes.insert(
        "/huge.m3u8".to_string(),
        ("application/vnd.apple.mpegurl".to_string(), big_body),
    );
    let server = StaticMediaServer::start(routes).await;

    let tmp = TempDir::new().unwrap();
    let engine = test_engine(&tmp);
    let client = reqwest::Client::new();
    let url = server.url("/huge.m3u8");
    let origin = zing_core::media::parse_http_url(&url).unwrap();
    let db_path = tmp.path().join("vault_test.db");
    let db = zing_core::storage::db::StateDb::open(&db_path).unwrap();
    let vault = db.vault().unwrap();

    let err = zing_core::media::fetch_text_with_limit(
        &client,
        &url,
        &origin,
        None,
        &HashMap::new(),
        &[],
        &vault,
        1024,
    )
    .await
    .expect_err("oversized manifest must be rejected");
    assert!(
        err.to_string().contains("exceeds maximum allowed"),
        "unexpected error: {err}"
    );
    drop(engine);
}

#[tokio::test]
async fn security_manifest_schemes_and_ephemeral_incognito_privacy() {
    // 1. HLS and DASH parsers reject file:// and ftp:// sub-URLs
    let bad_hls = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nfile:///C:/Windows/win.ini\n#EXT-X-ENDLIST\n";
    let err_hls = zing_core::media::hls::parse_media_playlist("http://127.0.0.1/pl.m3u8", bad_hls)
        .expect_err("file:// segment must be rejected in HLS");
    assert!(err_hls.to_string().contains("unsupported scheme"));

    let bad_dash = r#"<MPD type="static" mediaPresentationDuration="PT2S"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><Representation id="1" bandwidth="1000"><BaseURL>ftp://evil.example/seg.m4s</BaseURL></Representation></AdaptationSet></Period></MPD>"#;
    let err_dash = zing_core::media::dash::parse_mpd("http://127.0.0.1/m.mpd", bad_dash)
        .expect_err("ftp:// BaseURL must be rejected in DASH");
    assert!(err_dash.to_string().contains("unsupported scheme"));

    // 2. Incognito ephemeral_session suppresses evt.media_detected broadcast & userinfo is redacted
    let mut routes = HashMap::new();
    routes.insert(
        "/secret.m3u8".to_string(),
        (
            "application/vnd.apple.mpegurl".to_string(),
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n/seg.ts\n#EXT-X-ENDLIST\n".to_vec(),
        ),
    );
    let server = StaticMediaServer::start(routes).await;
    let tmp = TempDir::new().unwrap();
    let engine = test_engine(&tmp);
    let mut rx = engine.subscribe_events();

    let url_with_creds = format!("http://alice:supersecret@{}/secret.m3u8", server.addr);

    // Ephemeral / Incognito call: returns summary to caller, emits NO global event
    let eph_summary = engine
        .report_media_stream_async(ExtReportMediaStreamParams {
            tab_id: 99,
            tab_url: Some("https://private.example/watch".to_string()),
            page_title: Some("Private Incognito Video".to_string()),
            manifest_url: url_with_creds.clone(),
            stream_type: MediaStreamKind::Hls,
            mime_type: None,
            content_length: None,
            headers: HashMap::new(),
            cookies: Vec::new(),
            ephemeral_session: true,
        })
        .await
        .expect("ephemeral report");
    assert!(
        !eph_summary.manifest_url.contains("supersecret"),
        "userinfo leaked into summary.manifest_url: {}",
        eph_summary.manifest_url
    );
    assert!(
        rx.try_recv().is_err(),
        "ephemeral_session must NOT broadcast evt.media_detected!"
    );

    // Non-ephemeral call: emits evt.media_detected with userinfo redacted
    let normal_summary = engine
        .report_media_stream_async(ExtReportMediaStreamParams {
            tab_id: 100,
            tab_url: Some("https://public.example/watch".to_string()),
            page_title: Some("Public Video".to_string()),
            manifest_url: url_with_creds,
            stream_type: MediaStreamKind::Hls,
            mime_type: None,
            content_length: None,
            headers: HashMap::new(),
            cookies: Vec::new(),
            ephemeral_session: false,
        })
        .await
        .expect("normal report");
    assert!(!normal_summary.manifest_url.contains("supersecret"));
    match rx.try_recv().expect("expected evt.media_detected") {
        zing_ipc::ServerEvent::MediaDetected { tab_id, summary } => {
            assert_eq!(tab_id, 100);
            assert!(!summary.manifest_url.contains("supersecret"));
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn engine_conflict_policy_audio_only_extensionless_dash_and_scratch_cleanup() {
    let ffmpeg_bin = resolve_ffmpeg_binary(None).expect("ffmpeg on PATH");
    let ffprobe_bin = resolve_ffprobe_binary(None).expect("ffprobe on PATH");

    let tmp = TempDir::new().unwrap();
    let fixtures_dir = tmp.path().join("fixtures");
    std::fs::create_dir_all(&fixtures_dir).unwrap();
    let mut routes = generate_hls_and_dash_fixtures(&fixtures_dir, &ffmpeg_bin);

    // Add an extensionless DASH manifest route (rewriting relative URLs to `/dash/...`)
    let raw_mpd = String::from_utf8(routes.get("/dash/manifest.mpd").unwrap().1.clone()).unwrap();
    let extless_mpd = raw_mpd.replace("<Period", "<BaseURL>/dash/</BaseURL><Period");
    routes.insert(
        "/api/play?id=42".to_string(),
        ("application/dash+xml".to_string(), extless_mpd.into_bytes()),
    );

    let server = StaticMediaServer::start(routes).await;
    let engine = test_engine(&tmp);
    let save_dir = tmp.path().join("downloads");

    // 1. ConflictPolicy::AutoRename preserves existing file & renames HLS output
    let existing_path = save_dir.join("existing.mp4");
    std::fs::write(&existing_path, b"DO_NOT_OVERWRITE").unwrap();

    let mut add_rename = AddDownloadParams::new(server.url("/hls/master.m3u8"));
    add_rename.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    add_rename.filename_override = Some("existing.mp4".to_string());
    add_rename.conflict_policy = zing_ipc::ConflictPolicy::AutoRename;
    add_rename.start_mode = StartMode::Now;
    let item_rename = engine.add_download_async(add_rename).await.unwrap();
    let done_rename = engine
        .wait_for_terminal(item_rename.id, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(done_rename.state, DownloadState::Completed, "{:?}", done_rename.error);
    assert_eq!(done_rename.filename, "existing (1).mp4");
    assert_eq!(std::fs::read(&existing_path).unwrap(), b"DO_NOT_OVERWRITE");

    // 2. ConflictPolicy::Prompt rejects overwriting existing file with FileConflict
    let mut add_prompt = AddDownloadParams::new(server.url("/hls/master.m3u8"));
    add_prompt.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    add_prompt.filename_override = Some("existing.mp4".to_string());
    add_prompt.conflict_policy = zing_ipc::ConflictPolicy::Prompt;
    add_prompt.start_mode = StartMode::Now;
    let item_prompt = engine.add_download_async(add_prompt).await.unwrap();
    let done_prompt = engine
        .wait_for_terminal(item_prompt.id, Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(done_prompt.state, DownloadState::Error);
    assert_eq!(
        done_prompt.error.as_ref().map(|e| e.code),
        Some(ErrorCode::FileConflict)
    );
    assert_eq!(std::fs::read(&existing_path).unwrap(), b"DO_NOT_OVERWRITE");

    // 3. "Audio Only" on a muxed HLS master playlist (no separate #EXT-X-MEDIA audio track)
    let mut add_audio = AddDownloadParams::new(server.url("/hls/master.m3u8"));
    add_audio.filename_override = Some("muxed_audio_only.m4a".to_string());
    add_audio.start_mode = StartMode::Now;
    add_audio.media_selection = Some(MediaSelection {
        stream_key: "audio_only_test".to_string(),
        video_variant_id: None,
        audio_track_id: None,
        subtitle_track_ids: Vec::new(),
        container: "m4a".to_string(),
        ..Default::default()
    });
    let item_audio = engine.add_download_async(add_audio).await.unwrap();
    let done_audio = engine
        .wait_for_terminal(item_audio.id, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(done_audio.state, DownloadState::Completed, "{:?}", done_audio.error);
    let audio_out = PathBuf::from(&done_audio.save_dir).join(&done_audio.filename);
    let audio_probe = probe_with_ffprobe(&ffprobe_bin, audio_out.to_str().unwrap())
        .await
        .expect("ffprobe audio-only m4a");
    assert!(audio_probe.has_audio, "audio-only m4a missing audio stream");
    assert!(!audio_probe.has_video, "audio-only m4a should not contain video");

    // 4. Extensionless DASH URL with `media_selection` sniffs <MPD> instead of failing as HLS
    let mut add_extless = AddDownloadParams::new(server.url("/api/play?id=42"));
    add_extless.filename_override = Some("extless_dash.mp4".to_string());
    add_extless.start_mode = StartMode::Now;
    add_extless.media_selection = Some(MediaSelection {
        stream_key: "extless_dash".to_string(),
        video_variant_id: None,
        audio_track_id: None,
        subtitle_track_ids: Vec::new(),
        container: "mp4".to_string(),
        ..Default::default()
    });
    let item_extless = engine.add_download_async(add_extless).await.unwrap();
    let done_extless = engine
        .wait_for_terminal(item_extless.id, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(done_extless.state, DownloadState::Completed, "{:?}", done_extless.error);
    assert_eq!(done_extless.source_kind, zing_ipc::SourceKind::Dash);
    let extless_out = PathBuf::from(&done_extless.save_dir).join(&done_extless.filename);
    let extless_probe = probe_with_ffprobe(&ffprobe_bin, extless_out.to_str().unwrap())
        .await
        .expect("ffprobe extensionless DASH");
    assert!(extless_probe.has_video && extless_probe.has_audio);

    // 5. `DownloadEngine::remove` deletes `.zing_<id>` scratch directory even when `delete_files == false`
    let mut add_paused = AddDownloadParams::new(server.url("/hls/master.m3u8"));
    add_paused.start_mode = StartMode::Paused;
    let item_paused = engine.add_download_async(add_paused).await.unwrap();
    let scratch_dir = PathBuf::from(&item_paused.save_dir).join(format!(".zing_{}", item_paused.id));
    std::fs::create_dir_all(&scratch_dir).unwrap();
    std::fs::write(scratch_dir.join("video_seg_000000.bin"), b"partial_segment").unwrap();
    assert!(scratch_dir.exists());
    engine.remove(item_paused.id, false).await.unwrap();
    assert!(!scratch_dir.exists(), "remove() must purge .zing_<id> scratch dir");
}

#[tokio::test]
async fn engine_hls_proxy_407_authentication_succeeds() {
    let mut routes = HashMap::new();
    routes.insert(
        "/hls/simple.m3u8".to_string(),
        (
            "application/vnd.apple.mpegurl".to_string(),
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n/hls/seg_0.ts\n#EXT-X-ENDLIST\n"
                .to_vec(),
        ),
    );
    let origin = StaticMediaServer::start(routes).await;

    // Local HTTP proxy requiring Basic `proxyuser:proxypass` (`cHJveHl1c2VyOnByb3h5cGFzcw==`)
    let expected_auth = "Basic cHJveHl1c2VyOnByb3h5cGFzcw==";
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let origin_addr = origin.addr;
    let (tx, mut rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accept_res = proxy_listener.accept() => {
                    let Ok((mut stream, _)) = accept_res else { break; };
                    tokio::spawn(async move {
                        let (r, mut w) = stream.split();
                        let mut reader = BufReader::new(r);
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let target_raw = req_line.split_whitespace().nth(1).unwrap_or("/");
                        let path = url::Url::parse(target_raw)
                            .map(|u| u.path().to_string())
                            .unwrap_or_else(|_| target_raw.to_string());
                        let mut proxy_auth = None;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() {
                                break;
                            }
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("proxy-authorization")
                            {
                                proxy_auth = Some(v.trim().to_string());
                            }
                        }
                        if proxy_auth.as_deref() != Some(expected_auth) {
                            let _ = w.write_all(
                                b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"ZingProxy\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            ).await;
                            let _ = w.flush().await;
                            return;
                        }
                        // Forward request to origin server
                        if let Ok(mut upstream) = tokio::net::TcpStream::connect(origin_addr).await {
                            let fwd = format!("GET {path} HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n");
                            let _ = upstream.write_all(fwd.as_bytes()).await;
                            let _ = tokio::io::copy(&mut upstream, &mut w).await;
                        }
                    });
                }
            }
        }
    });

    let tmp = TempDir::new().unwrap();
    let engine = test_engine(&tmp);
    let proxy_cfg = zing_ipc::ProxyConfig {
        kind: zing_ipc::ProxyKind::Http,
        host: "127.0.0.1".to_string(),
        port: proxy_addr.port(),
        username: Some("proxyuser".to_string()),
        password: Some("proxypass".to_string()),
        no_proxy: Vec::new(),
        fallback_proxies: Vec::new(),
        fallback_to_direct: false,
    };

    let summary = engine
        .probe_media_manifest_async(
            &origin.url("/hls/simple.m3u8"),
            Some(MediaStreamKind::Hls),
            Some("Proxied HLS"),
            &HashMap::new(),
            &[],
            Some(&proxy_cfg),
        )
        .await
        .expect("HLS probe through 407 authenticated proxy should succeed");
    assert_eq!(summary.stream_type, MediaStreamKind::Hls);
    assert_eq!(summary.duration_seconds, Some(2.0));
    let _ = tx.send(());
}

#[tokio::test]
async fn dash_timeline_r_neg1_template_inheritance_and_escapes() {
    let mpd = r#"<?xml version="1.0" encoding="utf-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init_$RepresentationID$.m4s">
        <SegmentTimeline>
          <S t="0" d="2000" r="-1"/>
        </SegmentTimeline>
      </SegmentTemplate>
      <Representation id="v720" bandwidth="2500000" width="1280" height="720" codecs="avc1.64001f">
        <SegmentTemplate media="seg_$RepresentationID$_$Time%06d$_$$tag.m4s"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let parsed = zing_core::media::dash::parse_mpd("http://127.0.0.1/vod/manifest.mpd", mpd)
        .expect("parse DASH MPD");
    assert_eq!(parsed.video_variants.len(), 1);
    let rep = &parsed.video_variants[0].1;
    assert_eq!(
        rep.init_url.as_deref(),
        Some("http://127.0.0.1/vod/init_v720.m4s")
    );
    assert_eq!(rep.segments.len(), 5, "r=-1 over 10s with d=2s should yield 5 segments");
    assert_eq!(
        rep.segments[0].url,
        "http://127.0.0.1/vod/seg_v720_000000_$tag.m4s"
    );
    assert_eq!(
        rep.segments[4].url,
        "http://127.0.0.1/vod/seg_v720_008000_$tag.m4s"
    );
}

#[tokio::test]
async fn hls_strict_iv_empty_playlist_opus_m4a_and_subtitles() {
    let ffmpeg_bin = resolve_ffmpeg_binary(None).expect("ffmpeg on PATH");
    let ffprobe_bin = resolve_ffprobe_binary(None).expect("ffprobe on PATH");

    // 1. Strict HLS IV validation rejects malformed hex and >32 hex digits
    let bad_iv_hex = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://127.0.0.1/k\",IV=0xZZZZ\n#EXTINF:2.0,\nhttp://127.0.0.1/s.ts\n";
    assert!(
        zing_core::media::hls::parse_media_playlist("http://127.0.0.1/pl.m3u8", bad_iv_hex).is_err()
    );
    let bad_iv_len = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"http://127.0.0.1/k\",IV=0x0102030405060708090a0b0c0d0e0f1011\n#EXTINF:2.0,\nhttp://127.0.0.1/s.ts\n";
    assert!(
        zing_core::media::hls::parse_media_playlist("http://127.0.0.1/pl.m3u8", bad_iv_len).is_err()
    );

    // 2. Opus-in-m4a falls back to AAC transcoding cleanly
    let tmp = TempDir::new().unwrap();
    let opus_webm = tmp.path().join("opus_src.webm");
    let status = Command::new(&ffmpeg_bin)
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1",
            "-c:a",
            "libopus",
            "-b:a",
            "64k",
        ])
        .arg(&opus_webm)
        .status()
        .expect("gen opus webm");
    assert!(status.success(), "failed generating opus webm fixture");

    let m4a_out = tmp.path().join("opus_to_m4a.m4a");
    zing_core::media::ffmpeg::mux_media_streams(
        zing_core::media::ffmpeg::MuxRequest {
            ffmpeg_bin: &ffmpeg_bin,
            video_input: None,
            audio_input: Some(&opus_webm),
            subtitle_inputs: &[],
            output_path: &m4a_out,
            container: "m4a",
            expected_duration_secs: Some(1.0),
        },
        tokio_util::sync::CancellationToken::new(),
        |_| {},
    )
    .await
    .expect("Opus -> M4A fallback transcode should succeed");
    let m4a_probe = probe_with_ffprobe(&ffprobe_bin, m4a_out.to_str().unwrap())
        .await
        .expect("ffprobe m4a");
    assert!(m4a_probe.has_audio && !m4a_probe.has_video);

    // 3. HLS subtitle download + muxing & empty playlist early failure
    let fixtures_dir = tmp.path().join("fixtures");
    std::fs::create_dir_all(&fixtures_dir).unwrap();
    let mut routes = generate_hls_and_dash_fixtures(&fixtures_dir, &ffmpeg_bin);

    let sub_vtt_0 = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n00:00:00.000 --> 00:00:01.000\nHello from segment 1\n";
    let sub_vtt_1 = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n00:00:01.000 --> 00:00:02.000\nAnd segment 2\n";
    let sub_m3u8 = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:1
#EXTINF:1.0,
/hls/sub_0.vtt
#EXTINF:1.0,
/hls/sub_1.vtt
#EXT-X-ENDLIST
";
    routes.insert(
        "/hls/sub_0.vtt".to_string(),
        ("text/vtt".to_string(), sub_vtt_0.as_bytes().to_vec()),
    );
    routes.insert(
        "/hls/sub_1.vtt".to_string(),
        ("text/vtt".to_string(), sub_vtt_1.as_bytes().to_vec()),
    );
    routes.insert(
        "/hls/sub_en.m3u8".to_string(),
        ("application/vnd.apple.mpegurl".to_string(), sub_m3u8.as_bytes().to_vec()),
    );
    let master_with_subs = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"subs\",NAME=\"English\",LANGUAGE=\"en\",URI=\"/hls/sub_en.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=320x180,SUBTITLES=\"subs\"
/hls/high.m3u8
";
    routes.insert(
        "/hls/master_subs.m3u8".to_string(),
        ("application/vnd.apple.mpegurl".to_string(), master_with_subs.as_bytes().to_vec()),
    );
    routes.insert(
        "/hls/empty.m3u8".to_string(),
        ("application/vnd.apple.mpegurl".to_string(), b"#EXTM3U\n#EXT-X-ENDLIST\n".to_vec()),
    );

    let server = StaticMediaServer::start(routes).await;
    let engine = test_engine(&tmp);

    // Empty playlist must fail early with clear error
    let mut add_empty = AddDownloadParams::new(server.url("/hls/empty.m3u8"));
    add_empty.start_mode = StartMode::Now;
    let item_empty = engine.add_download_async(add_empty).await.unwrap();
    let done_empty = engine
        .wait_for_terminal(item_empty.id, Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(done_empty.state, DownloadState::Error);
    assert!(
        done_empty
            .error
            .as_ref()
            .is_some_and(|e| e.message.contains("zero segments")),
        "unexpected error: {:?}",
        done_empty.error
    );

    // Subtitle muxing into MP4
    let sub_summary = engine
        .probe_media_manifest_async(
            &server.url("/hls/master_subs.m3u8"),
            Some(MediaStreamKind::Hls),
            Some("Subtitled Stream"),
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect("probe subtitled master");
    assert_eq!(sub_summary.subtitle_tracks.len(), 1);

    let mut add_sub = AddDownloadParams::new(server.url("/hls/master_subs.m3u8"));
    add_sub.filename_override = Some("with_subs.mp4".to_string());
    add_sub.start_mode = StartMode::Now;
    add_sub.media_selection = Some(MediaSelection {
        stream_key: sub_summary.stream_key,
        video_variant_id: Some(sub_summary.video_variants[0].variant_id.clone()),
        audio_track_id: None,
        subtitle_track_ids: vec![sub_summary.subtitle_tracks[0].track_id.clone()],
        container: "mp4".to_string(),
        ..Default::default()
    });
    let item_sub = engine.add_download_async(add_sub).await.unwrap();
    let done_sub = engine
        .wait_for_terminal(item_sub.id, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(done_sub.state, DownloadState::Completed, "{:?}", done_sub.error);

    let sub_out = PathBuf::from(&done_sub.save_dir).join(&done_sub.filename);
    let raw_probe = Command::new(&ffprobe_bin)
        .args(["-v", "quiet", "-print_format", "json", "-show_streams"])
        .arg(&sub_out)
        .output()
        .expect("ffprobe streams");
    let parsed_probe: serde_json::Value = serde_json::from_slice(&raw_probe.stdout).unwrap();
    let has_sub = parsed_probe["streams"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["codec_type"] == "subtitle");
    assert!(has_sub, "expected muxed subtitle stream in MP4: {parsed_probe}");
}

#[tokio::test]
async fn live_hls_and_dynamic_dash_streams_fail_cleanly_instead_of_completing_as_stubs() {
    let mut routes: HashMap<String, (String, Vec<u8>)> = HashMap::new();
    // Live HLS playlist (no #EXT-X-ENDLIST)
    routes.insert(
        "/live.m3u8".to_string(),
        (
            "application/vnd.apple.mpegurl".to_string(),
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:100\n#EXTINF:2.0,\n/seg100.ts\n"
                .to_vec(),
        ),
    );
    routes.insert(
        "/seg100.ts".to_string(),
        ("video/mp2t".to_string(), vec![0x47; 188]),
    );
    // Live dynamic DASH manifest
    routes.insert(
        "/live.mpd".to_string(),
        (
            "application/dash+xml".to_string(),
            br#"<?xml version="1.0"?>
<MPD type="dynamic">
  <Period>
    <AdaptationSet contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1" duration="2" startNumber="1" media="chunk_$Number$.m4s"/>
      <Representation id="v1" bandwidth="1000000" width="640" height="360" codecs="avc1.4d401e"/>
    </AdaptationSet>
  </Period>
</MPD>"#
                .to_vec(),
        ),
    );

    let server = StaticMediaServer::start(routes).await;
    let tmp = TempDir::new().unwrap();
    let engine = test_engine(&tmp);

    let mut add_hls = AddDownloadParams::new(server.url("/live.m3u8"));
    add_hls.filename_override = Some("live_hls.mp4".to_string());
    add_hls.start_mode = StartMode::Now;
    let hls_item = engine.add_download_async(add_hls).await.unwrap();
    let hls_done = engine
        .wait_for_terminal(hls_item.id, Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(hls_done.state, DownloadState::Error);
    assert!(
        hls_done
            .error
            .as_ref()
            .is_some_and(|e| e.message.to_ascii_lowercase().contains("live")),
        "expected clear live-stream error, got: {:?}",
        hls_done.error
    );

    let mut add_dash = AddDownloadParams::new(server.url("/live.mpd"));
    add_dash.filename_override = Some("live_dash.mp4".to_string());
    add_dash.start_mode = StartMode::Now;
    let dash_item = engine.add_download_async(add_dash).await.unwrap();
    let dash_done = engine
        .wait_for_terminal(dash_item.id, Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(dash_done.state, DownloadState::Error);
    assert!(
        dash_done
            .error
            .as_ref()
            .is_some_and(|e| e.message.to_ascii_lowercase().contains("live")),
        "expected clear live-stream error, got: {:?}",
        dash_done.error
    );
}

#[tokio::test]
async fn hls_pause_and_resume_under_prompt_policy_does_not_self_conflict() {
    let Some(ffmpeg_bin) = resolve_ffmpeg_binary(None) else {
        eprintln!("SKIP: ffmpeg not found on PATH");
        return;
    };
    let tmp = TempDir::new().unwrap();
    let fixtures_dir = tmp.path().join("fixtures");
    std::fs::create_dir_all(&fixtures_dir).unwrap();
    let hls_routes = generate_hls_and_dash_fixtures(&fixtures_dir, &ffmpeg_bin);
    let server = StaticMediaServer::start(hls_routes).await;
    let engine = test_engine(&tmp);

    // Start paused, simulate claimed `.zingpart` + `.zing_<id>` at 0 bytes (pause before first checkpoint),
    // then resume under `ConflictPolicy::Prompt` -> must succeed as `prompt_resume.mp4` without FileConflict!
    let mut add = AddDownloadParams::new(server.url("/hls/master.m3u8"));
    add.filename_override = Some("prompt_resume.mp4".to_string());
    add.conflict_policy = zing_ipc::ConflictPolicy::Prompt;
    add.start_mode = StartMode::Paused;
    let item = engine.add_download_async(add).await.unwrap();

    let save_dir = PathBuf::from(&item.save_dir);
    std::fs::create_dir_all(&save_dir).unwrap();
    let part_file = save_dir.join("prompt_resume.mp4.zingpart");
    std::fs::write(&part_file, b"").unwrap();
    std::fs::create_dir_all(save_dir.join(format!(".zing_{}", item.id))).unwrap();

    engine.resume_async(item.id, true).await.unwrap();
    let done = engine
        .wait_for_terminal(item.id, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(done.state, DownloadState::Completed, "err={:?}", done.error);
    assert_eq!(done.filename, "prompt_resume.mp4");
    assert!(save_dir.join("prompt_resume.mp4").is_file());
}

#[tokio::test]
async fn p1_hls_byterange_200_guard_discontinuity_concat_and_ttml_merge() {
    let Some(ffmpeg_bin) = resolve_ffmpeg_binary(None) else {
        eprintln!("SKIP: ffmpeg not found on PATH");
        return;
    };
    let ffprobe_bin = resolve_ffprobe_binary(None).expect("ffprobe alongside ffmpeg");
    let tmp = TempDir::new().unwrap();
    let fixtures_dir = tmp.path().join("fixtures");
    std::fs::create_dir_all(&fixtures_dir).unwrap();

    // 1. Test `merge_ttml_segments` + `merge_vtt_segments` helpers directly
    let ttml0 = fixtures_dir.join("t0.ttml");
    let ttml1 = fixtures_dir.join("t1.ttml");
    let ttml_out = fixtures_dir.join("merged.ttml");
    std::fs::write(
        &ttml0,
        r#"<?xml version="1.0"?><tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="0s" end="1s">One</p></div></body></tt>"#,
    )
    .unwrap();
    std::fs::write(
        &ttml1,
        r#"<?xml version="1.0"?><tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="1s" end="2s">Two</p></div></body></tt>"#,
    )
    .unwrap();
    zing_core::media::downloader::merge_ttml_segments(&[ttml0, ttml1], &ttml_out).unwrap();
    let merged_ttml = std::fs::read_to_string(&ttml_out).unwrap();
    assert_eq!(merged_ttml.matches("<tt ").count(), 1, "{merged_ttml}");
    assert_eq!(merged_ttml.matches("</body>").count(), 1, "{merged_ttml}");
    assert!(merged_ttml.contains("One") && merged_ttml.contains("Two"));

    // 2. Test HLS BYTERANGE server returning `200 OK` instead of `206` fails cleanly instead of duplicating
    let mut routes = generate_hls_and_dash_fixtures(&fixtures_dir, &ffmpeg_bin);
    routes.insert(
        "/hls/byterange_bad.m3u8".to_string(),
        (
            "application/vnd.apple.mpegurl".to_string(),
            b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BYTERANGE:100@0\n/hls/seg_000.ts\n#EXT-X-BYTERANGE:100@100\n/hls/seg_000.ts\n#EXT-X-ENDLIST\n".to_vec(),
        ),
    );

    // 3. Test #EXT-X-DISCONTINUITY stitching segments from two different resolution playlists cleanly via FFmpeg concat
    let discont_m3u8 = "\
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXTINF:1.0,
/hls/low_seg_000.ts
#EXT-X-DISCONTINUITY
#EXTINF:1.0,
/hls/seg_000.ts
#EXT-X-ENDLIST
";
    routes.insert(
        "/hls/discont.m3u8".to_string(),
        ("application/vnd.apple.mpegurl".to_string(), discont_m3u8.as_bytes().to_vec()),
    );

    let server = StaticMediaServer::start(routes).await;
    let engine = test_engine(&tmp);

    // BYTERANGE with StaticMediaServer (returns 200 OK instead of 206) MUST fail rather than duplicating!
    let mut br_add = AddDownloadParams::new(server.url("/hls/byterange_bad.m3u8"));
    br_add.filename_override = Some("bad_br.mp4".to_string());
    br_add.start_mode = StartMode::Now;
    let br_item = engine.add_download_async(br_add).await.unwrap();
    let br_done = engine
        .wait_for_terminal(br_item.id, Duration::from_secs(15))
        .await
        .unwrap();
    assert_eq!(br_done.state, DownloadState::Error);
    assert!(
        br_done
            .error
            .as_ref()
            .is_some_and(|e| e.message.contains("206 Partial Content")),
        "expected 206 enforcement error, got: {:?}",
        br_done.error
    );

    // #EXT-X-DISCONTINUITY concat demuxer remux passes ffprobe
    let mut disc_add = AddDownloadParams::new(server.url("/hls/discont.m3u8"));
    disc_add.filename_override = Some("discont_out.mp4".to_string());
    disc_add.start_mode = StartMode::Now;
    let disc_item = engine.add_download_async(disc_add).await.unwrap();
    let disc_done = engine
        .wait_for_terminal(disc_item.id, Duration::from_secs(25))
        .await
        .unwrap();
    assert_eq!(disc_done.state, DownloadState::Completed, "err={:?}", disc_done.error);
    let out_file = PathBuf::from(&disc_done.save_dir).join(&disc_done.filename);
    let p = probe_with_ffprobe(&ffprobe_bin, out_file.to_str().unwrap())
        .await
        .expect("ffprobe discontinuity mp4");
    assert!(p.has_video && p.has_audio);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p2_hls_drm_cleanup_clearkey_and_proxy_failover() {
    let ffmpeg_bin = resolve_ffmpeg_binary(None).expect("ffmpeg on PATH");
    let ffprobe_bin = resolve_ffprobe_binary(None).expect("ffprobe on PATH");
    let tmp = TempDir::new().unwrap();
    let fixtures_dir = tmp.path().join("fixtures");
    std::fs::create_dir_all(&fixtures_dir).unwrap();
    let mut routes = generate_hls_and_dash_fixtures(&fixtures_dir, &ffmpeg_bin);

    // Empty HLS playlist and ClearKey MPD for `.zing_<id>` cleanup verification
    routes.insert(
        "/hls/empty.m3u8".to_string(),
        (
            "application/vnd.apple.mpegurl".to_string(),
            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-ENDLIST\n".to_vec(),
        ),
    );
    routes.insert(
        "/dash/clearkey.mpd".to_string(),
        (
            "application/dash+xml".to_string(),
            br#"<?xml version="1.0"?><MPD type="static" mediaPresentationDuration="PT4S"><Period><AdaptationSet contentType="video" mimeType="video/mp4"><ContentProtection schemeIdUri="urn:uuid:e2719d58-a985-b3c9-781a-b030af78d30e" value="ClearKey"/><Representation id="v1" bandwidth="1000000" width="640" height="360" codecs="avc1.4d401e"><SegmentTemplate duration="2" startNumber="1" media="/dash/v_$Number$.m4s"/></Representation></AdaptationSet></Period></MPD>"#.to_vec(),
        ),
    );

    let server = StaticMediaServer::start(routes).await;
    let engine = test_engine(&tmp);

    // 1. ClearKey DASH fails with DrmProtected and cleans up `.zing_<id>`
    let mut ck_add = AddDownloadParams::new(server.url("/dash/clearkey.mpd"));
    ck_add.filename_override = Some("ck.mp4".to_string());
    ck_add.start_mode = StartMode::Now;
    let ck_item = engine.add_download_async(ck_add).await.unwrap();
    let ck_done = engine.wait_for_terminal(ck_item.id, Duration::from_secs(10)).await.unwrap();
    assert_eq!(ck_done.state, DownloadState::Error);
    assert_eq!(ck_done.error.as_ref().map(|e| e.code), Some(ErrorCode::DrmProtected));
    assert!(
        !PathBuf::from(&ck_done.save_dir).join(format!(".zing_{}", ck_item.id)).exists(),
        "DRM error must clean up .zing_<id> scratch dir"
    );

    // 2. Empty HLS playlist fails cleanly and cleans up `.zing_<id>`
    let mut empty_add = AddDownloadParams::new(server.url("/hls/empty.m3u8"));
    empty_add.filename_override = Some("empty.mp4".to_string());
    empty_add.start_mode = StartMode::Now;
    let empty_item = engine.add_download_async(empty_add).await.unwrap();
    let empty_done = engine.wait_for_terminal(empty_item.id, Duration::from_secs(10)).await.unwrap();
    assert_eq!(empty_done.state, DownloadState::Error);
    assert!(
        !PathBuf::from(&empty_done.save_dir).join(format!(".zing_{}", empty_item.id)).exists(),
        "Empty playlist error must clean up .zing_<id> scratch dir"
    );

    // 3. HLS download with dead primary proxy + `fallback_to_direct: true` and uppercase `"M4A"`
    //    succeeds via proxy failover + case-insensitive audio-only container detection!
    let dead_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead_listener.local_addr().unwrap().port();
    drop(dead_listener);

    let mut failover_add = AddDownloadParams::new(server.url("/hls/master.m3u8"));
    failover_add.filename_override = Some("failover_audio.m4a".to_string());
    failover_add.start_mode = StartMode::Now;
    failover_add.proxy = Some(zing_ipc::ProxyConfig {
        kind: zing_ipc::ProxyKind::Http,
        host: "127.0.0.1".to_string(),
        port: dead_port,
        username: None,
        password: None,
        no_proxy: vec![],
        fallback_proxies: vec![],
        fallback_to_direct: true,
    });
    failover_add.media_selection = Some(MediaSelection {
        stream_key: "hls_failover".to_string(),
        video_variant_id: None,
        audio_track_id: None,
        subtitle_track_ids: vec![],
        container: "M4A".to_string(),
        ..Default::default()
    });
    let fo_item = engine.add_download_async(failover_add).await.unwrap();
    let fo_done = engine.wait_for_terminal(fo_item.id, Duration::from_secs(20)).await.unwrap();
    assert_eq!(fo_done.state, DownloadState::Completed, "err={:?}", fo_done.error);
    let out_m4a = PathBuf::from(&fo_done.save_dir).join(&fo_done.filename);
    let probed = probe_with_ffprobe(&ffprobe_bin, out_m4a.to_str().unwrap())
        .await
        .expect("ffprobe m4a");
    assert!(!probed.has_video && probed.has_audio, "probed={probed:?}");
}

#[tokio::test]
async fn p0_4_cross_origin_302_strips_api_key_and_empty_domain_cookies() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    // Destination server B records every header sent after 302 redirect from origin A.
    let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    let recorded_b = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded_b_srv = Arc::clone(&recorded_b);
    let srv_b = tokio::spawn(async move {
        let (stream, _) = listener_b.accept().await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        recorded_b_srv.lock().unwrap().push(headers);
        let _ = w
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\nok!!",
            )
            .await;
    });

    // Origin A issues 302 Found -> Origin B
    let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = listener_a.local_addr().unwrap();
    let recorded_a = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let recorded_a_srv = Arc::clone(&recorded_a);
    let srv_a = tokio::spawn(async move {
        let (stream, _) = listener_a.accept().await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut reader = BufReader::new(r);
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        recorded_a_srv.lock().unwrap().push(headers);
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{addr_b}/target.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = w.write_all(resp.as_bytes()).await;
    });

    let tmp = TempDir::new().unwrap();
    let engine = test_engine(&tmp);
    let mut headers = HashMap::new();
    headers.insert("Authorization".to_string(), "Bearer orig-a-token".to_string());
    headers.insert("X-API-Key".to_string(), "api-key-a-only".to_string());
    let cookies = vec![zing_ipc::CookieSpec {
        name: "host_only".to_string(),
        value: "empty_domain_secret".to_string(),
        domain: String::new(),
        path: "/".to_string(),
        secure: false,
        http_only: true,
        host_only: false,
        expires_at_ms: None,
    }];

    let _probe = engine
        .probe_download(
            &format!("http://{addr_a}/start.bin"),
            &headers,
            &cookies,
            None,
            zing_ipc::FtpMode::Passive,
        )
        .await
        .expect("probe 302 cross-origin");

    let _ = srv_a.await;
    let _ = srv_b.await;

    let req_a = recorded_a.lock().unwrap()[0].to_ascii_lowercase();
    assert!(req_a.contains("x-api-key: api-key-a-only"), "origin A must get X-API-Key: {req_a}");
    assert!(req_a.contains("empty_domain_secret"), "origin A must get host-only cookie: {req_a}");

    let req_b = recorded_b.lock().unwrap()[0].to_ascii_lowercase();
    assert!(!req_b.contains("orig-a-token"), "Authorization leaked across 302 redirect: {req_b}");
    assert!(!req_b.contains("api-key-a-only"), "X-API-Key leaked across 302 redirect: {req_b}");
    assert!(
        !req_b.contains("empty_domain_secret"),
        "empty-domain host-only cookie leaked across 302 redirect: {req_b}"
    );

    engine.shutdown_graceful().await;
}

#[tokio::test]
async fn p1_1_multitrack_hls_resume_skips_completed_video_track() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let fail_audio = Arc::new(AtomicBool::new(true));
    let video_seg_reqs = Arc::new(AtomicUsize::new(0));
    let audio_seg_reqs = Arc::new(AtomicUsize::new(0));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let fail_audio_srv = Arc::clone(&fail_audio);
    let video_reqs_srv = Arc::clone(&video_seg_reqs);
    let audio_reqs_srv = Arc::clone(&audio_seg_reqs);

    let srv = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let fa = Arc::clone(&fail_audio_srv);
            let vr = Arc::clone(&video_reqs_srv);
            let ar = Arc::clone(&audio_reqs_srv);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut reader = BufReader::new(r);
                let mut req_line = String::new();
                if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                    return;
                }
                let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let (status, ct, body): (&str, &str, Vec<u8>) = match path {
                    "/master.m3u8" => (
                        "200 OK",
                        "application/vnd.apple.mpegurl",
                        b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"/audio.m3u8\"\n#EXT-X-STREAM-INF:BANDWIDTH=800000,AUDIO=\"aud\"\n/video.m3u8\n".to_vec(),
                    ),
                    "/video.m3u8" => (
                        "200 OK",
                        "application/vnd.apple.mpegurl",
                        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n/video/seg0.ts\n#EXTINF:2.0,\n/video/seg1.ts\n#EXT-X-ENDLIST\n".to_vec(),
                    ),
                    "/audio.m3u8" => (
                        "200 OK",
                        "application/vnd.apple.mpegurl",
                        b"#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n/audio/seg0.aac\n#EXT-X-ENDLIST\n".to_vec(),
                    ),
                    "/video/seg0.ts" | "/video/seg1.ts" => {
                        vr.fetch_add(1, Ordering::SeqCst);
                        ("200 OK", "video/mp2t", vec![0x47u8; 188 * 4])
                    }
                    "/audio/seg0.aac" => {
                        ar.fetch_add(1, Ordering::SeqCst);
                        if fa.load(Ordering::Acquire) {
                            // Let video track finish and flush `.merged_idx` before audio fails.
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            ("404 Not Found", "text/plain", b"audio missing".to_vec())
                        } else {
                            ("200 OK", "audio/aac", vec![0xFFu8, 0xF1, 0x50, 0x80, 0x01, 0x1F, 0xFC])
                        }
                    }
                    _ => ("404 Not Found", "text/plain", Vec::new()),
                };
                let hdr = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = w.write_all(hdr.as_bytes()).await;
                let _ = w.write_all(&body).await;
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let engine = test_engine(&tmp);
    let mut add = AddDownloadParams::new(format!("http://{addr}/master.m3u8"));
    add.filename_override = Some("multitrack_resume.mp4".to_string());
    add.start_mode = StartMode::Now;
    add.media_selection = Some(MediaSelection {
        stream_key: "hls_multitrack".to_string(),
        video_variant_id: None,
        audio_track_id: None,
        subtitle_track_ids: vec![],
        container: "mp4".to_string(),
        ..Default::default()
    });

    let item = engine.add_download_async(add).await.unwrap();
    let first_done = engine
        .wait_for_terminal(item.id, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(first_done.state, DownloadState::Error);
    assert_eq!(video_seg_reqs.load(Ordering::SeqCst), 2);
    assert!(audio_seg_reqs.load(Ordering::SeqCst) >= 1);

    let scratch_dir = PathBuf::from(&first_done.save_dir).join(format!(".zing_{}", item.id));
    assert!(scratch_dir.join("video.bin").exists());
    assert!(scratch_dir.join("video.bin.merged_idx").exists());

    // Reset counters, heal audio endpoint, and resume: video track MUST issue 0 HTTP requests!
    video_seg_reqs.store(0, Ordering::SeqCst);
    audio_seg_reqs.store(0, Ordering::SeqCst);
    fail_audio.store(false, Ordering::Release);

    engine.resume(item.id).unwrap();
    let _second_done = engine
        .wait_for_terminal(item.id, Duration::from_secs(10))
        .await
        .unwrap();

    assert_eq!(
        video_seg_reqs.load(Ordering::SeqCst),
        0,
        "completed video track must issue 0 HTTP requests on resume"
    );
    assert!(
        audio_seg_reqs.load(Ordering::SeqCst) >= 1,
        "failed audio track must be fetched on resume"
    );

    srv.abort();
    engine.shutdown_graceful().await;
}
