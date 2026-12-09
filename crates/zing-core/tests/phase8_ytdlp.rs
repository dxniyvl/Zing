use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::json;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use zing_core::ipc_server::dispatch_rpc;
use zing_core::media::{probe_with_ffprobe, resolve_ffmpeg_binary, resolve_ffprobe_binary};
use zing_core::{DownloadEngine, EngineConfig};
use zing_ipc::{
    AddDownloadParams, CategoryKind, ConflictPolicy, CookieSpec, DownloadState, ErrorCode,
    ExtReportMediaStreamParams, MediaSelection, MediaStreamKind, ProxyConfig, ProxyKind,
    ServerEvent, SourceKind, StartMode,
};

struct MockYtDlpFixture {
    _dir: TempDir,
    exe_path: PathBuf,
}

static MOCK_YTDLP: OnceLock<MockYtDlpFixture> = OnceLock::new();

/// Compiles a deterministic native `yt-dlp.exe` binary once using `rustc` so tests exercise the
/// real Windows PE validation, `CREATE_NO_WINDOW`, Windows Job Object, `--` separator, temp cookie
/// file lifecycle, structured `--progress-template` stdout streaming, and real `ffprobe`-valid
/// `.mp4` / `.m4a` outputs.
fn mock_ytdlp_fixture() -> &'static MockYtDlpFixture {
    MOCK_YTDLP.get_or_init(|| {
        let dir = TempDir::new().expect("create mock yt-dlp tempdir");
        let exe_name = if cfg!(windows) {
            "yt-dlp.exe"
        } else {
            "yt-dlp"
        };
        let exe_path = dir.path().join(exe_name);
        let src_path = dir.path().join("mock_ytdlp.rs");

        // Pre-generate real valid .mp4 and .m4a media files using host ffmpeg (if available)
        // so mock yt-dlp downloads finish in milliseconds and pass real ffprobe verification.
        let sample_mp4 = dir.path().join("fixture.mp4");
        let sample_m4a = dir.path().join("fixture.m4a");
        if let Some(ffmpeg) = resolve_ffmpeg_binary(None) {
            let s1 = Command::new(&ffmpeg)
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
                    "1",
                    "-c:v",
                    "libx264",
                    "-pix_fmt",
                    "yuv420p",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "64k",
                    "-movflags",
                    "+faststart",
                ])
                .arg(&sample_mp4)
                .output()
                .expect("ffmpeg sample mp4");
            assert!(
                s1.status.success(),
                "ffmpeg sample mp4 failed: {}",
                String::from_utf8_lossy(&s1.stderr)
            );
            let s2 = Command::new(&ffmpeg)
                .args([
                    "-y",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=523:sample_rate=44100",
                    "-t",
                    "1",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "96k",
                ])
                .arg(&sample_m4a)
                .output()
                .expect("ffmpeg sample m4a");
            assert!(
                s2.status.success(),
                "ffmpeg sample m4a failed: {}",
                String::from_utf8_lossy(&s2.stderr)
            );
        } else {
            std::fs::write(&sample_mp4, b"MOCK_MP4_PAYLOAD").unwrap();
            std::fs::write(&sample_m4a, b"MOCK_M4A_PAYLOAD").unwrap();
        }

        let mock_src = format!(
            r##"
use std::env;
use std::fs;
use std::io::{{self, Write}};
use std::path::{{Path, PathBuf}};
use std::process::Command;
use std::thread;
use std::time::Duration;

const SAMPLE_MP4: &str = r#"{mp4}"#;
const SAMPLE_M4A: &str = r#"{m4a}"#;

fn main() {{
    let args: Vec<String> = env::args().skip(1).collect();

    if args.first().map(String::as_str) == Some("--sleep-child") {{
        if let Some(dir_str) = args.get(1) {{
            let dir = PathBuf::from(dir_str);
            let _ = fs::write(dir.join("child_started.txt"), b"1");
            for _ in 0..40 {{
                thread::sleep(Duration::from_millis(50));
            }}
            let _ = fs::write(dir.join("child_exited_normally.txt"), b"1");
        }}
        return;
    }}

    if args.iter().any(|a| a == "--version") {{
        println!("2025.03.31");
        return;
    }}

    // Extract target URL strictly after mandatory `--` separator
    let sep_idx = args.iter().position(|a| a == "--");
    let Some(idx) = sep_idx else {{
        eprintln!("ERROR: missing -- separator before URL");
        std::process::exit(2);
    }};
    let url = args.get(idx + 1).cloned().unwrap_or_default();

    // Resolve `-P [home:]<scratch_dir>` (unescaping `%%` -> `%` just like real yt-dlp)
    let raw_p = args
        .iter()
        .position(|a| a == "-P")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let parsed_p_dir: Option<PathBuf> = raw_p.as_deref().map(|val| {{
        let path_part = val.strip_prefix("home:").unwrap_or(val);
        // Reject unescaped single `%` (e.g. `%(title)s` or `100%`) just like real yt-dlp template expansion
        let mut chars = path_part.chars().peekable();
        let mut unescaped = String::new();
        while let Some(c) = chars.next() {{
            if c == '%' {{
                if chars.peek() == Some(&'%') {{
                    chars.next();
                    unescaped.push('%');
                }} else {{
                    eprintln!("ERROR: unescaped '%' template token in -P path: {{val}}");
                    std::process::exit(4);
                }}
            }} else {{
                unescaped.push(c);
            }}
        }}
        PathBuf::from(unescaped)
    }});

    // If `--cookies <path>` was passed, verify the file exists and has Netscape header,
    // and record the seen cookie path into save_dir (parent of `-P` scratch_dir) when available.
    if let Some(ci) = args.iter().position(|a| a == "--cookies") {{
        if let Some(cookie_path) = args.get(ci + 1) {{
            let content = fs::read_to_string(cookie_path).unwrap_or_default();
            if !content.contains("# Netscape HTTP Cookie File") {{
                eprintln!("ERROR: invalid Netscape cookie file");
                std::process::exit(3);
            }}
            if let Some(ref p_dir) = parsed_p_dir {{
                let report_dir = p_dir.parent().unwrap_or(p_dir);
                let _ = fs::write(report_dir.join("seen_cookie_path.txt"), cookie_path);
            }}
        }}
    }}

    if url.contains("drm_stderr") {{
        eprintln!("ERROR: [youtube] This video is known to be DRM protected (Widevine)");
        std::process::exit(1);
    }}

    if url.contains("js_runtime_warn") {{
        eprintln!("WARNING: [youtube] No supported JavaScript runtime could be found; n challenge solving failed");
        eprintln!("ERROR: [youtube] Requested format is not available");
        std::process::exit(1);
    }}

    if url.contains("oversized_json") {{
        let chunk = "A".repeat(65_536);
        let stdout = io::stdout();
        let mut handle = stdout.lock();
        let _ = handle.write_all(b"{{\"blob\":\"");
        for _ in 0..600 {{
            if handle.write_all(chunk.as_bytes()).is_err() {{
                std::process::exit(0);
            }}
        }}
        let _ = handle.write_all(b"\"}}\n");
        return;
    }}

    if url.contains("missing_ffmpeg_stderr") {{
        eprintln!("ERROR: You have requested merging of multiple formats but ffmpeg is not installed. Aborting");
        std::process::exit(1);
    }}

    if url.contains("fail_download") {{
        eprintln!("ERROR: simulated extraction failure after reading cookies");
        std::process::exit(1);
    }}

    let is_flat_playlist = args.iter().any(|a| a == "--flat-playlist");
    let is_dump_json = args.iter().any(|a| a == "--dump-single-json");

    if is_dump_json && is_flat_playlist {{
        let json = r#"{{
            "title": "Rust Systems Playlist",
            "uploader": "Zing Channel",
            "entries": [
                {{"id": "vid001", "url": "https://www.youtube.com/watch?v=vid001", "title": "Episode 1: Async IO", "duration": 420.0, "uploader": "Zing Channel"}},
                {{"id": "vid002", "url": "https://www.youtube.com/watch?v=vid002", "title": "Episode 2: Zero Copy", "duration": 615.0, "uploader": "Zing Channel"}},
                {{"id": "vid003", "url": "https://www.youtube.com/watch?v=vid003", "title": "Episode 3: SQLite WAL", "duration": 510.0, "uploader": "Zing Channel"}}
            ]
        }}"#;
        println!("{{json}}");
        return;
    }}

    if is_dump_json {{
        if url.contains("drm_json") {{
            let json = r#"{{
                "id": "drm001",
                "title": "Protected Movie",
                "_has_drm": true,
                "duration": 7200.0,
                "formats": []
            }}"#;
            println!("{{json}}");
            return;
        }}
        let json = r#"{{
            "id": "dQw4w9WgXcQ",
            "title": "Zing Test 4K Showcase",
            "duration": 212.0,
            "is_live": false,
            "thumbnail": "https://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg",
            "formats": [
                {{"format_id": "136", "ext": "mp4", "width": 1280, "height": 720, "fps": 30, "vcodec": "avc1.4d401f", "acodec": "none", "tbr": 2200.0, "filesize": 55000000}},
                {{"format_id": "299", "ext": "mp4", "width": 1920, "height": 1080, "fps": 60, "vcodec": "avc1.64002a", "acodec": "none", "tbr": 5500.0, "filesize": 140000000}},
                {{"format_id": "313", "ext": "webm", "width": 3840, "height": 2160, "fps": 60, "vcodec": "vp9", "acodec": "none", "tbr": 16000.0, "filesize": 420000000}},
                {{"format_id": "140", "ext": "m4a", "vcodec": "none", "acodec": "mp4a.40.2", "abr": 128.0, "filesize": 3400000, "language": "en", "format_note": "English (original)"}},
                {{"format_id": "251", "ext": "webm", "vcodec": "none", "acodec": "opus", "abr": 160.0, "filesize": 4100000, "language": "en", "format_note": "English Opus"}}
            ],
            "subtitles": {{
                "en": [{{"ext": "vtt", "name": "English"}}],
                "es": [{{"ext": "vtt", "name": "Spanish"}}]
            }},
            "automatic_captions": {{
                "fr": [{{"ext": "vtt", "name": "French"}}]
            }}
        }}"#;
        println!("{{json}}");
        return;
    }}

    // Download mode: resolve `-P home:<scratch_dir>` (or `-o <template>` parent)
    let out_dir = parsed_p_dir
        .or_else(|| {{
            args.iter()
                .position(|a| a == "-o")
                .and_then(|i| args.get(i + 1))
                .and_then(|t| Path::new(t).parent().map(PathBuf::from))
        }})
        .expect("missing -P or -o output dir");
    let _ = fs::create_dir_all(&out_dir);

    // Mirror real yt-dlp behavior: `--print` implies `--quiet` (suppressing progress templates)
    // unless `--progress` is explicitly passed!
    let has_print = args.iter().any(|a| a == "--print");
    let has_progress = args.iter().any(|a| a == "--progress");
    let emit_progress = !has_print || has_progress;

    // Record received CLI flags and UTF-8 env vars in save_dir (parent of `.zing_<id>`),
    // strictly avoiding writes to relative working directories (P2-1).
    let log_dir = out_dir.parent().unwrap_or(&out_dir);
    if log_dir.is_absolute() {{
        let _ = fs::write(log_dir.join("received_args.txt"), args.join("\n"));
        if let Ok(mut f) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_dir.join("received_args_history.txt"))
        {{
            let _ = writeln!(f, "{{}}", args.join(" "));
        }}
        let py_utf8 = env::var("PYTHONUTF8").unwrap_or_default();
        let py_io = env::var("PYTHONIOENCODING").unwrap_or_default();
        let _ = fs::write(
            log_dir.join("received_env.txt"),
            format!("PYTHONUTF8={{py_utf8}}\nPYTHONIOENCODING={{py_io}}\n"),
        );
    }}

    if url.contains("non_utf8_stdout") {{
        let stdout = io::stdout();
        let mut handle = stdout.lock();
        let _ = handle.write_all(b"[info] non-utf8 OEM title: caf\xe9 \xff\xfe bytes\n");
        let _ = handle.flush();
    }}

    let audio_only = args.iter().any(|a| a == "-x");
    let target_ext = if audio_only {{
        args.iter()
            .position(|a| a == "--audio-format")
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
            .unwrap_or("m4a")
    }} else {{
        args.iter()
            .position(|a| a == "--merge-output-format")
            .and_then(|i| args.get(i + 1))
            .map(String::as_str)
            .unwrap_or("mp4")
    }};

    let part_file = out_dir.join(format!("media.{{target_ext}}.part"));
    let final_file = out_dir.join(format!("media.{{target_ext}}"));

    if url.contains("spawn_child") {{
        let _child = Command::new(env::current_exe().unwrap())
            .arg("--sleep-child")
            .arg(&log_dir)
            .spawn()
            .expect("spawn child process");
        for _ in 0..100 {{
            thread::sleep(Duration::from_millis(50));
        }}
    }}

    if url.contains("fail_after_part") {{
        if !part_file.exists() {{
            let _ = fs::write(&part_file, b"PARTIAL_RESUME_STATE");
            eprintln!("ERROR: transient network drop after writing partial file");
            std::process::exit(1);
        }}
        let _ = fs::write(log_dir.join("resumed_after_part.txt"), b"yes");
    }}

    // Slow mode for pause/resume test: write a `.part` marker and sleep while emitting progress
    if url.contains("multistream_prog") {{
        let events = [
            "ZING_DL|~2500|~5000|NA|1000|2",
            "ZING_DL|5000|5000|NA|1000|0",
            "ZING_DL|500|2000|NA|500|1",
            "ZING_DL|2000|2000|NA|500|0",
        ];
        for ev in events {{
            if emit_progress {{
                println!("{{ev}}");
                let _ = io::stdout().flush();
            }}
            thread::sleep(Duration::from_millis(20));
        }}
    }} else if url.contains("slow_pause") {{
        let already_resuming = part_file.exists();
        if !already_resuming {{
            let _ = fs::write(&part_file, b"PARTIAL_RESUME_STATE");
            for step in 1..=20u64 {{
                if emit_progress {{
                    println!("ZING_DL|{{}}|1000000|1000000|50000|{{}}", step * 25000, 20 - step);
                    let _ = io::stdout().flush();
                }}
                thread::sleep(Duration::from_millis(80));
            }}
        }} else {{
            if emit_progress {{
                println!("ZING_DL|750000|1000000|1000000|250000|1");
                let _ = io::stdout().flush();
            }}
            thread::sleep(Duration::from_millis(30));
            let _ = fs::remove_file(&part_file);
        }}
    }} else {{
        let src_bytes_len = fs::metadata(if audio_only {{ SAMPLE_M4A }} else {{ SAMPLE_MP4 }})
            .map(|m| m.len())
            .unwrap_or(4096);
        if emit_progress {{
            println!("ZING_DL|{{}}|{{}}|{{}}|1048576|1", src_bytes_len / 2, src_bytes_len, src_bytes_len);
            let _ = io::stdout().flush();
        }}
        thread::sleep(Duration::from_millis(25));
        if emit_progress {{
            println!("ZING_DL|{{}}|{{}}|{{}}|1048576|0", src_bytes_len, src_bytes_len, src_bytes_len);
            let _ = io::stdout().flush();
        }}
    }}

    if emit_progress {{
        println!("ZING_PP|started");
        let _ = io::stdout().flush();
    }}
    thread::sleep(Duration::from_millis(15));

    let src_sample = if audio_only {{ PathBuf::from(SAMPLE_M4A) }} else {{ PathBuf::from(SAMPLE_MP4) }};
    fs::copy(&src_sample, &final_file).expect("copy sample media to final output");

    if emit_progress {{
        println!("ZING_PP|finished");
    }}
    println!("ZING_FINAL|{{}}", final_file.display());
    let _ = io::stdout().flush();
}}
"##,
            mp4 = sample_mp4.display(),
            m4a = sample_m4a.display()
        );

        std::fs::write(&src_path, mock_src).expect("write mock_ytdlp.rs");

        let status = Command::new("rustc")
            .args(["--edition=2021", "-O"])
            .arg(&src_path)
            .arg("-o")
            .arg(&exe_path)
            .status()
            .expect("invoke rustc to build mock yt-dlp.exe");
        assert!(status.success(), "rustc failed building mock yt-dlp.exe");

        MockYtDlpFixture {
            _dir: dir,
            exe_path,
        }
    })
}

fn new_engine(dir: &Path) -> DownloadEngine {
    let mut cfg = EngineConfig::new(dir.join("state.db"), dir.join("downloads"));
    cfg.default_connections = 4;
    cfg.max_retries = 1;
    cfg.retry_base_delay_ms = 25;
    cfg.checkpoint_interval_ms = 50;
    DownloadEngine::new(cfg).expect("create engine")
}

async fn wait_for_terminal(
    engine: &DownloadEngine,
    id: uuid::Uuid,
    timeout: Duration,
) -> zing_ipc::DownloadSummary {
    let start = Instant::now();
    loop {
        let item = engine
            .get_download_async(id)
            .await
            .expect("get_download");
        if matches!(
            item.state,
            DownloadState::Completed | DownloadState::Error | DownloadState::Paused
        ) {
            return item;
        }
        assert!(
            start.elapsed() < timeout,
            "timed out waiting for download {id} (current state: {:?})",
            item.state
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rejects_shell_wrappers_validates_binary_and_guards_argument_injection() {
    let fixture = mock_ytdlp_fixture();
    let dir = TempDir::new().unwrap();
    let engine = new_engine(dir.path());
    let shutdown = CancellationToken::new();
    let started_at = Instant::now();

    // 1. Reject shell wrappers (.bat, .cmd, .ps1) and non-yt-dlp binaries on settings.update
    let bat_wrapper = dir.path().join("yt-dlp.bat");
    std::fs::write(&bat_wrapper, "@echo off\necho 2025.03.31\n").unwrap();
    let err_bat = engine
        .update_settings_async(json!({ "ytdlp_path": bat_wrapper.to_string_lossy() }))
        .await
        .expect_err("must reject .bat wrapper");
    assert!(err_bat.to_string().to_lowercase().contains("wrapper"));

    let ps1_wrapper = dir.path().join("yt-dlp.ps1");
    std::fs::write(&ps1_wrapper, "Write-Output '2025.03.31'").unwrap();
    engine
        .update_settings_async(json!({ "ytdlp_path": ps1_wrapper.to_string_lossy() }))
        .await
        .expect_err("must reject .ps1 wrapper");

    engine
        .update_settings_async(json!({ "ytdlp_path": "C:\\Windows\\System32\\cmd.exe" }))
        .await
        .expect_err("must reject cmd.exe");

    let renamed = dir.path().join("evil.exe");
    std::fs::copy(&fixture.exe_path, &renamed).unwrap();
    engine
        .update_settings_async(json!({ "ytdlp_path": renamed.to_string_lossy() }))
        .await
        .expect_err("must reject non-yt-dlp executable stem");

    // Reject relative and non-existent yt-dlp paths on settings.update (P0-5)
    engine
        .update_settings_async(json!({ "ytdlp_path": "yt-dlp.exe" }))
        .await
        .expect_err("must reject relative yt-dlp path");
    engine
        .update_settings_async(json!({
            "ytdlp_path": dir.path().join("missing").join("yt-dlp.exe").to_string_lossy()
        }))
        .await
        .expect_err("must reject non-existent yt-dlp path");

    // Reject symlink named `yt-dlp.exe` pointing to a disallowed executable (when OS grants symlink privs)
    #[cfg(windows)]
    {
        let link_path = dir.path().join("yt-dlp.exe");
        if std::os::windows::fs::symlink_file(&renamed, &link_path).is_ok() {
            engine
                .update_settings_async(json!({ "ytdlp_path": link_path.to_string_lossy() }))
                .await
                .expect_err("must reject symlink resolving to disallowed executable");
            let _ = std::fs::remove_file(&link_path);
        }
    }

    // 2. Accept valid native mock yt-dlp.exe and verify system.ping reports availability + version
    let updated = engine
        .update_settings_async(json!({
            "ytdlp_path": fixture.exe_path.to_string_lossy(),
            "ytdlp_enabled": true
        }))
        .await
        .expect("accept valid yt-dlp.exe");
    assert_eq!(
        updated.ytdlp_path.as_deref(),
        Some(fixture.exe_path.to_string_lossy().as_ref())
    );
    assert!(updated.ytdlp_enabled);

    let ping = dispatch_rpc(&engine, "system.ping", json!({}), started_at, &shutdown)
        .await
        .expect("system.ping");
    assert_eq!(ping["ytdlp_available"], json!(true));
    assert_eq!(ping["ytdlp_version"], json!("2025.03.31"));

    // 3. Reject hostile `-` prefixed URLs before spawning yt-dlp (argument injection guard)
    let err_inj = engine
        .probe_media_manifest_async(
            "--exec=calc.exe",
            Some(MediaStreamKind::Extractor),
            None,
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect_err("must reject leading-dash argument injection");
    assert_eq!(err_inj.to_error_info(0).code, ErrorCode::InvalidParams);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn extracts_sorted_manifest_playlist_drm_guard_and_incognito_privacy() {
    let fixture = mock_ytdlp_fixture();
    let dir = TempDir::new().unwrap();
    let engine = new_engine(dir.path());
    let shutdown = CancellationToken::new();
    let started_at = Instant::now();

    engine
        .update_settings_async(json!({
            "ytdlp_path": fixture.exe_path.to_string_lossy(),
            "ytdlp_enabled": true
        }))
        .await
        .unwrap();

    // 1. JSON manifest extraction -> sorted variants (4K > 1080p60 > 720p), audio, subtitles, thumbnail
    let manifest_val = dispatch_rpc(
        &engine,
        "media.probe_manifest",
        json!({ "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ" }),
        started_at,
        &shutdown,
    )
    .await
    .expect("media.probe_manifest");
    let summary: zing_ipc::MediaManifestSummary = serde_json::from_value(manifest_val).unwrap();
    assert_eq!(summary.stream_type, MediaStreamKind::Extractor);
    assert_eq!(summary.title, "Zing Test 4K Showcase");
    assert_eq!(summary.duration_seconds, Some(212.0));
    assert_eq!(
        summary.thumbnail.as_deref(),
        Some("https://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg")
    );
    assert!(!summary.drm_protected);
    assert_eq!(summary.video_variants.len(), 3);
    assert_eq!(summary.video_variants[0].height, 2160);
    assert_eq!(summary.video_variants[1].height, 1080);
    assert_eq!(summary.video_variants[1].fps, Some(60.0));
    assert_eq!(summary.video_variants[2].height, 720);
    // Audio tracks sorted descending by bitrate (160k opus > 128k aac)
    assert_eq!(summary.audio_tracks.len(), 2);
    assert_eq!(summary.audio_tracks[0].track_id, "251");
    assert_eq!(summary.audio_tracks[1].track_id, "140");
    // Manual + auto subtitles present
    assert!(summary.subtitle_tracks.iter().any(|s| s.language == "en"));
    assert!(summary.subtitle_tracks.iter().any(|s| s.language == "es"));
    assert!(summary.subtitle_tracks.iter().any(|s| s.language == "fr"));

    // 2. Playlist expansion via `media.probe_playlist`
    let playlist_val = dispatch_rpc(
        &engine,
        "media.probe_playlist",
        json!({ "url": "https://www.youtube.com/playlist?list=PLzing123" }),
        started_at,
        &shutdown,
    )
    .await
    .expect("media.probe_playlist");
    let playlist: zing_ipc::MediaPlaylistSummary = serde_json::from_value(playlist_val).unwrap();
    assert_eq!(playlist.title, "Rust Systems Playlist");
    assert_eq!(playlist.entries.len(), 3);
    assert_eq!(playlist.entries[0].id, "vid001");
    assert_eq!(playlist.entries[2].title, "Episode 3: SQLite WAL");

    // 3. DRM detection: both JSON `_has_drm: true` and stderr DRM markers return `drm_protected = true`
    //    on manifest probe, and attempting to download a DRM stream fails with `ErrorCode::DrmProtected`.
    let drm_summary = engine
        .probe_media_manifest_async(
            "https://www.youtube.com/watch?v=drm_json",
            Some(MediaStreamKind::Extractor),
            None,
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect("drm json summary");
    assert!(drm_summary.drm_protected);

    let drm_stderr_summary = engine
        .probe_media_manifest_async(
            "https://www.youtube.com/watch?v=drm_stderr",
            Some(MediaStreamKind::Extractor),
            None,
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect("drm stderr manifest summary");
    assert!(drm_stderr_summary.drm_protected);

    let mut drm_dl = AddDownloadParams::new("https://www.youtube.com/watch?v=drm_stderr");
    drm_dl.start_mode = StartMode::Now;
    let drm_item = engine.add_download_async(drm_dl).await.unwrap();
    let drm_term = wait_for_terminal(&engine, drm_item.id, Duration::from_secs(10)).await;
    assert_eq!(drm_term.state, DownloadState::Error);
    assert_eq!(
        drm_term.error.as_ref().map(|e| e.code),
        Some(ErrorCode::DrmProtected)
    );

    // 4. Incognito (`ephemeral_session: true`) suppresses global `evt.media_detected` broadcast
    let mut events_rx = engine.subscribe_events();
    let _ephem_summary = engine
        .report_media_stream_async(ExtReportMediaStreamParams {
            tab_id: 99,
            tab_url: Some("https://www.youtube.com/watch?v=secret_incog".to_string()),
            page_title: Some("Private Video".to_string()),
            manifest_url: "https://www.youtube.com/watch?v=secret_incog".to_string(),
            stream_type: MediaStreamKind::Extractor,
            mime_type: None,
            content_length: None,
            headers: HashMap::new(),
            cookies: vec![CookieSpec {
                name: "SID".to_string(),
                value: "secret_cookie_val".to_string(),
                domain: ".youtube.com".to_string(),
                path: "/".to_string(),
                secure: true,
                http_only: true,
                host_only: false,
                expires_at_ms: None,
            }],
            ephemeral_session: true,
        })
        .await
        .expect("ephemeral report_media_stream");

    let recv_res = tokio::time::timeout(Duration::from_millis(120), events_rx.recv()).await;
    assert!(
        recv_res.is_err(),
        "ephemeral_session must suppress evt.media_detected broadcast"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn end_to_end_download_progress_conflict_policy_pause_resume_and_ffprobe_validation() {
    let fixture = mock_ytdlp_fixture();
    let dir = TempDir::new().unwrap();
    let save_dir = dir.path().join("out");
    std::fs::create_dir_all(&save_dir).unwrap();
    let engine = new_engine(dir.path());

    engine
        .update_settings_async(json!({
            "ytdlp_path": fixture.exe_path.to_string_lossy(),
            "ytdlp_enabled": true,
            "auto_route_categories": false
        }))
        .await
        .unwrap();

    // 1. Download MP4 with speed cap + proxy + subtitles + progress & Merging state verification
    let mut events_rx = engine.subscribe_events();
    let mut add_mp4 = AddDownloadParams::new("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    add_mp4.filename_override = Some("showcase.mp4".to_string());
    add_mp4.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    add_mp4.start_mode = StartMode::Now;
    add_mp4.speed_limit_bps = Some(512 * 1024);
    add_mp4.proxy = Some(ProxyConfig {
        kind: ProxyKind::Socks5,
        host: "127.0.0.1".to_string(),
        port: 1080,
        username: None,
        password: None,
        no_proxy: vec![],
        fallback_proxies: vec![],
        fallback_to_direct: false,
    });
    add_mp4.media_selection = Some(MediaSelection {
        stream_key: "yt_1".to_string(),
        video_variant_id: Some("299".to_string()),
        audio_track_id: Some("140".to_string()),
        subtitle_track_ids: vec!["en".to_string()],
        container: "mp4".to_string(),
        ..Default::default()
    });
    let added = engine.add_download_async(add_mp4).await.unwrap();
    assert_eq!(added.source_kind, SourceKind::YtDlp);
    assert_eq!(added.category, CategoryKind::Video);

    let done = wait_for_terminal(&engine, added.id, Duration::from_secs(15)).await;
    assert_eq!(done.state, DownloadState::Completed, "err={:?}", done.error);

    let mut saw_merging = false;
    while let Ok(ev) = events_rx.try_recv() {
        if let ServerEvent::StateChanged { item, .. } = ev
            && item.id == added.id
            && item.state == DownloadState::Merging
        {
            saw_merging = true;
        }
    }
    assert!(saw_merging, "expected DownloadState::Merging transition during post-processing");

    // Verify flags passed to mock yt-dlp.exe & automatic scratch_dir cleanup on completion
    let scratch_dir = save_dir.join(format!(".zing_{}", added.id));
    assert!(
        !scratch_dir.exists(),
        "scratch_dir should be cleaned up automatically after successful yt-dlp download"
    );
    let args_log = std::fs::read_to_string(save_dir.join("received_args.txt")).unwrap();
    assert!(args_log.contains("--ignore-config"), "args={args_log}");
    assert!(args_log.contains("--progress\n"), "args={args_log}");
    assert!(args_log.contains("-P\nhome:"), "args={args_log}");
    assert!(args_log.contains("--limit-rate\n524288"), "args={args_log}");
    assert!(args_log.contains("--proxy\nsocks5://127.0.0.1:1080"), "args={args_log}");
    assert!(args_log.contains("--merge-output-format\nmp4"), "args={args_log}");
    assert!(args_log.contains("--embed-subs"), "args={args_log}");
    assert!(args_log.contains("--\nhttps://www.youtube.com/watch?v=dQw4w9WgXcQ"));

    // 1b. Save directory containing `%` / `%(title)s` escapes cleanly via `-P home:..%%..` (P0-4)
    let pct_save_dir = dir.path().join("100% Free %(title)s");
    std::fs::create_dir_all(&pct_save_dir).unwrap();
    let mut pct_req = AddDownloadParams::new("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    pct_req.filename_override = Some("percent_dir.mp4".to_string());
    pct_req.save_dir_override = Some(pct_save_dir.to_string_lossy().into_owned());
    pct_req.start_mode = StartMode::Now;
    let pct_item = engine.add_download_async(pct_req).await.unwrap();
    let pct_done = wait_for_terminal(&engine, pct_item.id, Duration::from_secs(15)).await;
    assert_eq!(pct_done.state, DownloadState::Completed, "err={:?}", pct_done.error);
    assert!(pct_save_dir.join("percent_dir.mp4").is_file());
    let pct_args = std::fs::read_to_string(pct_save_dir.join("received_args.txt")).unwrap();
    assert!(
        pct_args.contains("100%% Free %%(title)s"),
        "expected escaped percent in -P arg, got: {pct_args}"
    );

    let mp4_path = save_dir.join(&done.filename);
    assert!(mp4_path.is_file());
    if let Some(ffprobe) = resolve_ffprobe_binary(None) {
        let streams = probe_with_ffprobe(&ffprobe, mp4_path.to_str().unwrap())
            .await
            .expect("ffprobe mp4");
        assert!(streams.has_video && streams.has_audio, "streams={streams:?}");
    }

    // 2. ConflictPolicy: AutoRename produces `showcase (1).mp4`, Prompt fails with FileConflict
    let mut dup_rename = AddDownloadParams::new("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    dup_rename.filename_override = Some("showcase.mp4".to_string());
    dup_rename.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    dup_rename.conflict_policy = ConflictPolicy::AutoRename;
    dup_rename.start_mode = StartMode::Now;
    let renamed_added = engine.add_download_async(dup_rename).await.unwrap();
    let renamed_done = wait_for_terminal(&engine, renamed_added.id, Duration::from_secs(15)).await;
    assert_eq!(renamed_done.state, DownloadState::Completed);
    assert_eq!(renamed_done.filename, "showcase (1).mp4");
    assert!(save_dir.join("showcase (1).mp4").is_file());

    let mut dup_prompt = AddDownloadParams::new("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    dup_prompt.filename_override = Some("showcase.mp4".to_string());
    dup_prompt.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    dup_prompt.conflict_policy = ConflictPolicy::Prompt;
    dup_prompt.start_mode = StartMode::Now;
    let prompt_added = engine.add_download_async(dup_prompt).await.unwrap();
    let prompt_done = wait_for_terminal(&engine, prompt_added.id, Duration::from_secs(15)).await;
    assert_eq!(prompt_done.state, DownloadState::Error);
    assert_eq!(
        prompt_done.error.as_ref().map(|e| e.code),
        Some(ErrorCode::FileConflict)
    );

    // 3. Audio-only M4A download auto-categorizes as Music & passes ffprobe audio check
    let mut add_m4a = AddDownloadParams::new("https://youtu.be/dQw4w9WgXcQ");
    add_m4a.filename_override = Some("soundtrack.m4a".to_string());
    add_m4a.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    add_m4a.start_mode = StartMode::Now;
    add_m4a.media_selection = Some(MediaSelection {
        stream_key: "yt_audio".to_string(),
        video_variant_id: None,
        audio_track_id: Some("140".to_string()),
        subtitle_track_ids: vec![],
        container: "m4a".to_string(),
        ..Default::default()
    });
    let added_m4a = engine.add_download_async(add_m4a).await.unwrap();
    assert_eq!(added_m4a.category, CategoryKind::Music);
    let done_m4a = wait_for_terminal(&engine, added_m4a.id, Duration::from_secs(15)).await;
    assert_eq!(done_m4a.state, DownloadState::Completed, "err={:?}", done_m4a.error);
    let m4a_path = save_dir.join(&done_m4a.filename);
    assert!(m4a_path.is_file());
    if let Some(ffprobe) = resolve_ffprobe_binary(None) {
        let streams = probe_with_ffprobe(&ffprobe, m4a_path.to_str().unwrap())
            .await
            .expect("ffprobe m4a");
        assert!(!streams.has_video && streams.has_audio, "streams={streams:?}");
    }

    // 4. Pause mid-download -> `.part` retained -> Resume completes -> `remove()` cleans `.zing_<id>`
    let mut slow = AddDownloadParams::new("https://www.youtube.com/watch?v=slow_pause");
    slow.filename_override = Some("resumable.mp4".to_string());
    slow.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    slow.start_mode = StartMode::Now;
    let slow_added = engine.add_download_async(slow).await.unwrap();
    let slow_scratch = save_dir.join(format!(".zing_{}", slow_added.id));

    // Wait for mock yt-dlp to create its `.part` file inside scratch dir
    let deadline = Instant::now() + Duration::from_secs(5);
    while !slow_scratch.join("media.mp4.part").exists() {
        assert!(Instant::now() < deadline, "mock yt-dlp did not create .part in time");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    engine.pause(slow_added.id).await.unwrap();
    let paused = wait_for_terminal(&engine, slow_added.id, Duration::from_secs(5)).await;
    assert_eq!(paused.state, DownloadState::Paused);
    assert!(
        slow_scratch.join("media.mp4.part").exists(),
        ".part must persist across pause for resume"
    );

    engine.resume_async(slow_added.id, true).await.unwrap();
    let resumed_done = wait_for_terminal(&engine, slow_added.id, Duration::from_secs(15)).await;
    assert_eq!(resumed_done.state, DownloadState::Completed);
    assert_eq!(resumed_done.filename, "resumable.mp4");
    assert!(save_dir.join("resumable.mp4").is_file());

    // 5. `download.remove` on a paused download must delete `<save_dir>/.zing_<id>` scratch directory
    let mut slow_rm = AddDownloadParams::new("https://www.youtube.com/watch?v=slow_pause");
    slow_rm.filename_override = Some("to_remove.mp4".to_string());
    slow_rm.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    slow_rm.start_mode = StartMode::Now;
    let rm_added = engine.add_download_async(slow_rm).await.unwrap();
    let rm_scratch = save_dir.join(format!(".zing_{}", rm_added.id));
    let rm_deadline = Instant::now() + Duration::from_secs(5);
    while !rm_scratch.join("media.mp4.part").exists() {
        assert!(Instant::now() < rm_deadline, "mock yt-dlp did not create .part for remove test");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    engine.pause(rm_added.id).await.unwrap();
    let _ = wait_for_terminal(&engine, rm_added.id, Duration::from_secs(5)).await;
    assert!(rm_scratch.exists());
    engine.remove(rm_added.id, true).await.unwrap();
    assert!(
        !rm_scratch.exists(),
        "download.remove must delete .zing_<id> scratch directory"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn temp_netscape_cookie_file_is_always_deleted_on_success_and_failure() {
    let fixture = mock_ytdlp_fixture();
    let dir = TempDir::new().unwrap();
    let save_dir = dir.path().join("out");
    std::fs::create_dir_all(&save_dir).unwrap();
    let engine = new_engine(dir.path());

    engine
        .update_settings_async(json!({
            "ytdlp_path": fixture.exe_path.to_string_lossy(),
            "ytdlp_enabled": true,
            "auto_route_categories": false
        }))
        .await
        .unwrap();

    let cookies = vec![CookieSpec {
        name: "SAPISID".to_string(),
        value: "super_sensitive_session_token".to_string(),
        domain: ".youtube.com".to_string(),
        path: "/".to_string(),
        secure: true,
        http_only: true,
        host_only: false,
        expires_at_ms: Some(2_000_000_000_000),
    }];

    // Case A: Successful download -> cookie file was read by yt-dlp AND deleted on exit
    let mut ok_req = AddDownloadParams::new("https://www.youtube.com/watch?v=cookie_ok");
    ok_req.filename_override = Some("cookie_ok.mp4".to_string());
    ok_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    ok_req.cookies = cookies.clone();
    ok_req.ephemeral_session = true;
    ok_req.start_mode = StartMode::Now;
    let ok_item = engine.add_download_async(ok_req).await.unwrap();
    let ok_done = wait_for_terminal(&engine, ok_item.id, Duration::from_secs(15)).await;
    assert_eq!(ok_done.state, DownloadState::Completed);

    let seen_ok_cookie = PathBuf::from(
        std::fs::read_to_string(save_dir.join("seen_cookie_path.txt"))
            .expect("mock yt-dlp must have received temp cookie file")
            .trim(),
    );
    assert!(
        !seen_ok_cookie.starts_with(&save_dir),
        "temp cookie file {} must reside in private appdata temp dir, not user save_dir {}",
        seen_ok_cookie.display(),
        save_dir.display()
    );
    assert!(
        !seen_ok_cookie.exists(),
        "temp cookie file {} must be deleted after successful download",
        seen_ok_cookie.display()
    );
    let _ = std::fs::remove_file(save_dir.join("seen_cookie_path.txt"));

    // Case B: Failed download -> cookie file was read by yt-dlp AND deleted on error
    let mut fail_req = AddDownloadParams::new("https://www.youtube.com/watch?v=fail_download");
    fail_req.filename_override = Some("cookie_fail.mp4".to_string());
    fail_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    fail_req.cookies = cookies.clone();
    fail_req.start_mode = StartMode::Now;
    let fail_item = engine.add_download_async(fail_req).await.unwrap();
    let fail_done = wait_for_terminal(&engine, fail_item.id, Duration::from_secs(15)).await;
    assert_eq!(fail_done.state, DownloadState::Error);

    let seen_fail_cookie = PathBuf::from(
        std::fs::read_to_string(save_dir.join("seen_cookie_path.txt"))
            .expect("mock yt-dlp must have received temp cookie file before failing")
            .trim(),
    );
    assert!(
        !seen_fail_cookie.exists(),
        "temp cookie file {} must be deleted even after failed download",
        seen_fail_cookie.display()
    );
    let _ = std::fs::remove_file(save_dir.join("seen_cookie_path.txt"));

    // Case C: Cancelled/paused mid-download -> Job Object terminated & cookie file deleted cleanly
    let mut cancel_req = AddDownloadParams::new("https://www.youtube.com/watch?v=slow_pause");
    cancel_req.filename_override = Some("cookie_cancel.mp4".to_string());
    cancel_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    cancel_req.cookies = cookies;
    cancel_req.start_mode = StartMode::Now;
    let cancel_item = engine.add_download_async(cancel_req).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !save_dir.join("seen_cookie_path.txt").exists() {
        assert!(Instant::now() < deadline, "mock yt-dlp did not record cookie path before pause");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    engine.pause(cancel_item.id).await.unwrap();
    let cancel_done = wait_for_terminal(&engine, cancel_item.id, Duration::from_secs(5)).await;
    assert_eq!(cancel_done.state, DownloadState::Paused);

    let seen_cancel_cookie = PathBuf::from(
        std::fs::read_to_string(save_dir.join("seen_cookie_path.txt"))
            .expect("mock yt-dlp must have recorded cookie path before cancel")
            .trim(),
    );
    assert!(
        !seen_cancel_cookie.exists(),
        "temp cookie file {} must be deleted immediately after Job Object teardown on cancel",
        seen_cancel_cookie.display()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_hardening_incognito_redaction_bounded_json_js_hint_utf8_and_live_rate_restart() {
    let fixture = mock_ytdlp_fixture();
    let dir = TempDir::new().unwrap();
    let save_dir = dir.path().join("out");
    std::fs::create_dir_all(&save_dir).unwrap();
    let engine = new_engine(dir.path());

    engine
        .update_settings_async(json!({
            "ytdlp_path": fixture.exe_path.to_string_lossy(),
            "ytdlp_enabled": true,
            "auto_route_categories": false
        }))
        .await
        .unwrap();

    // P1-1: Ephemeral session passes --no-cache-dir and redacts URL & media_selection_json in SQLite
    let mut incog = AddDownloadParams::new("https://www.youtube.com/watch?v=incog_secret_vid");
    incog.filename_override = Some("private_clip.mp4".to_string());
    incog.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    incog.ephemeral_session = true;
    incog.start_mode = StartMode::Now;
    incog.media_selection = Some(MediaSelection {
        stream_key: "incog_key_123".to_string(),
        video_variant_id: Some("299".to_string()),
        audio_track_id: Some("140".to_string()),
        subtitle_track_ids: vec![],
        container: "mp4".to_string(),
        ..Default::default()
    });
    let incog_added = engine.add_download_async(incog).await.unwrap();
    let incog_done = wait_for_terminal(&engine, incog_added.id, Duration::from_secs(15)).await;
    assert_eq!(incog_done.state, DownloadState::Completed);

    let incog_args = std::fs::read_to_string(save_dir.join("received_args.txt")).unwrap();
    assert!(
        incog_args.lines().any(|l| l == "--no-cache-dir"),
        "ephemeral yt-dlp run must pass --no-cache-dir; got:\n{incog_args}"
    );
    use rusqlite::OptionalExtension;
    let raw_conn = rusqlite::Connection::open(dir.path().join("state.db")).unwrap();
    let db_row: Option<String> = raw_conn
        .query_row(
            "SELECT url FROM downloads WHERE id = ?1",
            rusqlite::params![incog_added.id.to_string()],
            |r| r.get(0),
        )
        .optional()
        .unwrap();
    assert!(
        db_row.is_none(),
        "ephemeral download must not be persisted to SQLite downloads table, got {db_row:?}"
    );

    // P1-6: PYTHONUTF8=1 / PYTHONIOENCODING=utf-8 and non-UTF-8 stdout lines do not break progress/final-path
    let mut utf8_req = AddDownloadParams::new("https://www.youtube.com/watch?v=non_utf8_stdout");
    utf8_req.filename_override = Some("non_utf8_ok.mp4".to_string());
    utf8_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    utf8_req.start_mode = StartMode::Now;
    let utf8_added = engine.add_download_async(utf8_req).await.unwrap();
    let utf8_done = wait_for_terminal(&engine, utf8_added.id, Duration::from_secs(15)).await;
    assert_eq!(utf8_done.state, DownloadState::Completed, "err={:?}", utf8_done.error);
    let env_log = std::fs::read_to_string(save_dir.join("received_env.txt")).unwrap();
    assert!(env_log.contains("PYTHONUTF8=1"), "env_log={env_log}");
    assert!(env_log.contains("PYTHONIOENCODING=utf-8"), "env_log={env_log}");

    // P1-3: JS runtime warning surfaces actionable hint in error message
    let js_err = engine
        .probe_media_manifest_async(
            "https://www.youtube.com/watch?v=js_runtime_warn",
            Some(MediaStreamKind::Extractor),
            None,
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect_err("js_runtime_warn should fail with hint");
    let js_msg = js_err.to_string();
    assert!(
        js_msg.contains("QuickJS") || js_msg.contains("Deno") || js_msg.contains("Node.js"),
        "JS runtime failure should include actionable QuickJS/Deno/Node hint, got: {js_msg}"
    );

    // P1-4: Oversized JSON stdout is bounded & rejected for both manifest and playlist probes
    let big_manifest_err = engine
        .probe_media_manifest_async(
            "https://www.youtube.com/watch?v=oversized_json",
            Some(MediaStreamKind::Extractor),
            None,
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect_err("oversized manifest JSON must be rejected");
    assert!(
        big_manifest_err.to_string().contains("exceeded"),
        "expected size cap error, got: {big_manifest_err}"
    );
    let big_playlist_err = engine
        .probe_media_playlist_async(
            "https://www.youtube.com/playlist?list=oversized_json",
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect_err("oversized playlist JSON must be rejected");
    assert!(
        big_playlist_err.to_string().contains("exceeded"),
        "expected playlist size cap error, got: {big_playlist_err}"
    );

    // P1-5: Changing speed limit mid-download restarts yt-dlp with --continue and new --limit-rate
    let _ = std::fs::remove_file(save_dir.join("received_args_history.txt"));
    let mut rate_req = AddDownloadParams::new("https://www.youtube.com/watch?v=slow_pause");
    rate_req.filename_override = Some("live_rate.mp4".to_string());
    rate_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    rate_req.start_mode = StartMode::Now;
    let rate_added = engine.add_download_async(rate_req).await.unwrap();
    let rate_scratch = save_dir.join(format!(".zing_{}", rate_added.id));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !rate_scratch.join("media.mp4.part").exists() {
        assert!(Instant::now() < deadline, "mock yt-dlp did not start in time");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    engine
        .set_download_speed_limit_async(rate_added.id, Some(256_000))
        .await
        .unwrap();
    let rate_done = wait_for_terminal(&engine, rate_added.id, Duration::from_secs(15)).await;
    assert_eq!(rate_done.state, DownloadState::Completed, "err={:?}", rate_done.error);
    let history = std::fs::read_to_string(save_dir.join("received_args_history.txt")).unwrap();
    let lines: Vec<&str> = history.lines().collect();
    assert!(
        lines.len() >= 2,
        "changing speed limit mid-download should restart yt-dlp with updated --limit-rate; history:\n{history}"
    );
    assert!(
        lines.last().unwrap().contains("--continue")
            && lines.last().unwrap().contains("--limit-rate 256000"),
        "restarted invocation must include --continue and --limit-rate 256000; history:\n{history}"
    );

    // P1-2: Async ytdlp status probe caches failing binary cleanly (never returns available=true, version=None)
    let broken_src = dir.path().join("broken_ytdlp.rs");
    let broken_exe = dir.path().join(if cfg!(windows) {
        "yt-dlp-broken.exe"
    } else {
        "yt-dlp-broken"
    });
    std::fs::write(&broken_src, "fn main() { std::process::exit(99); }").unwrap();
    let status = Command::new("rustc")
        .args(["--edition=2021"])
        .arg(&broken_src)
        .arg("-o")
        .arg(&broken_exe)
        .status()
        .unwrap();
    assert!(status.success());
    let bad_update = engine
        .update_settings_async(json!({
            "ytdlp_path": broken_exe.to_string_lossy()
        }))
        .await;
    assert!(
        bad_update.is_err(),
        "settings.update must reject a non-zero exiting yt-dlp binary"
    );

    let (avail, ver) = engine.ytdlp_status_async().await;
    assert!(avail && ver.as_deref() == Some("2025.03.31"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p1_resume_existing_retry_part_preservation_and_job_object_child_kill() {
    let fixture = mock_ytdlp_fixture();
    let dir = TempDir::new().unwrap();
    let save_dir = dir.path().join("out");
    std::fs::create_dir_all(&save_dir).unwrap();
    let engine = new_engine(dir.path());

    engine
        .update_settings_async(json!({
            "ytdlp_path": fixture.exe_path.to_string_lossy(),
            "ytdlp_enabled": true,
            "auto_route_categories": false
        }))
        .await
        .unwrap();

    // 1. P1-10: Error AFTER `.part` created in `.zing_<id>` must preserve `.zingpart` so retry() resumes
    let mut err_req = AddDownloadParams::new("https://www.youtube.com/watch?v=fail_after_part");
    err_req.filename_override = Some("retry_part.mp4".to_string());
    err_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    err_req.conflict_policy = ConflictPolicy::Prompt;
    err_req.start_mode = StartMode::Now;
    let err_added = engine.add_download_async(err_req).await.unwrap();
    let failed = wait_for_terminal(&engine, err_added.id, Duration::from_secs(15)).await;
    assert_eq!(failed.state, DownloadState::Error);

    let zingpart = save_dir.join("retry_part.mp4.zingpart");
    assert!(zingpart.exists(), "0-byte .zingpart must be preserved when .zing_<id>/*.part exists");
    engine.retry_async(err_added.id).await.unwrap();
    let retried = wait_for_terminal(&engine, err_added.id, Duration::from_secs(15)).await;
    assert_eq!(retried.state, DownloadState::Completed, "err={:?}", retried.error);
    assert!(
        save_dir.join("resumed_after_part.txt").exists(),
        "retry() must resume existing .part inside .zing_<id>"
    );

    // 2. P1-10: Re-adding a paused yt-dlp download with ConflictPolicy::ResumeExisting adopts prior .zing_<id>
    let mut pause_req = AddDownloadParams::new("https://www.youtube.com/watch?v=slow_pause");
    pause_req.filename_override = Some("adopt_me.mp4".to_string());
    pause_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    pause_req.start_mode = StartMode::Now;
    let paused_item = engine.add_download_async(pause_req).await.unwrap();
    let prior_scratch = save_dir.join(format!(".zing_{}", paused_item.id));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !prior_scratch.join("media.mp4.part").exists() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    engine.pause(paused_item.id).await.unwrap();
    let _ = wait_for_terminal(&engine, paused_item.id, Duration::from_secs(5)).await;

    let mut adopt_req = AddDownloadParams::new("https://www.youtube.com/watch?v=slow_pause");
    adopt_req.filename_override = Some("adopt_me.mp4".to_string());
    adopt_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    adopt_req.conflict_policy = ConflictPolicy::ResumeExisting;
    adopt_req.start_mode = StartMode::Now;
    let adopted_item = engine.add_download_async(adopt_req).await.unwrap();
    let adopted_done = wait_for_terminal(&engine, adopted_item.id, Duration::from_secs(15)).await;
    assert_eq!(adopted_done.state, DownloadState::Completed, "err={:?}", adopted_done.error);
    assert_eq!(adopted_done.filename, "adopt_me.mp4");
    assert!(save_dir.join("adopt_me.mp4").is_file());

    // 3. P1-10: download.remove(delete_files=false) MUST purge `.zingpart`
    let mut rm_req = AddDownloadParams::new("https://www.youtube.com/watch?v=slow_pause");
    rm_req.filename_override = Some("purge_part.mp4".to_string());
    rm_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    rm_req.start_mode = StartMode::Now;
    let rm_item = engine.add_download_async(rm_req).await.unwrap();
    let rm_part = save_dir.join("purge_part.mp4.zingpart");
    let rm_scratch = save_dir.join(format!(".zing_{}", rm_item.id));
    let dl2 = Instant::now() + Duration::from_secs(5);
    while !rm_scratch.join("media.mp4.part").exists() {
        assert!(Instant::now() < dl2);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    engine.pause(rm_item.id).await.unwrap();
    let _ = wait_for_terminal(&engine, rm_item.id, Duration::from_secs(5)).await;
    assert!(rm_part.exists());
    engine.remove(rm_item.id, false).await.unwrap();
    assert!(!rm_part.exists(), "remove(..., false) must purge .zingpart");
    assert!(!rm_scratch.exists(), "remove(..., false) must purge .zing_<id>");

    // 4. P1-2 / P1-17: Windows Job Object kills real child processes spawned by yt-dlp on cancel
    let _ = std::fs::remove_file(save_dir.join("child_started.txt"));
    let _ = std::fs::remove_file(save_dir.join("child_exited_normally.txt"));
    let mut child_req = AddDownloadParams::new("https://www.youtube.com/watch?v=spawn_child");
    child_req.filename_override = Some("child_kill.mp4".to_string());
    child_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    child_req.start_mode = StartMode::Now;
    let child_item = engine.add_download_async(child_req).await.unwrap();
    let dl3 = Instant::now() + Duration::from_secs(5);
    while !save_dir.join("child_started.txt").exists() {
        assert!(Instant::now() < dl3, "child process did not start");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    engine.pause(child_item.id).await.unwrap();
    let child_paused = wait_for_terminal(&engine, child_item.id, Duration::from_secs(5)).await;
    assert_eq!(child_paused.state, DownloadState::Paused);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        !save_dir.join("child_exited_normally.txt").exists(),
        "Job Object must terminate child processes immediately on cancel"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn p2_ytdlp_selector_allowlist_auto_subs_remux_monotonic_progress_and_ffmpeg_missing() {
    let fixture = mock_ytdlp_fixture();
    let dir = TempDir::new().unwrap();
    let save_dir = dir.path().join("out");
    std::fs::create_dir_all(&save_dir).unwrap();
    let engine = new_engine(dir.path());
    engine
        .update_settings_async(json!({
            "ytdlp_path": fixture.exe_path.to_string_lossy(),
            "ytdlp_enabled": true,
            "auto_route_categories": false
        }))
        .await
        .unwrap();

    // 1. P2-3: Probe marks automatic captions with `auto:` prefix, and downloading an (Auto)
    //    caption passes `--write-auto-subs` and `--remux-video mp4` (P2-4).
    let manifest = engine
        .probe_media_manifest_async(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            Some(MediaStreamKind::Extractor),
            None,
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect("probe manifest");
    let auto_fr = manifest
        .subtitle_tracks
        .iter()
        .find(|s| s.language == "fr")
        .expect("auto fr track");
    assert_eq!(auto_fr.track_id, "auto:fr");

    let mut auto_req = AddDownloadParams::new("https://www.youtube.com/watch?v=multistream_prog");
    auto_req.filename_override = Some("multistream_auto.mp4".to_string());
    auto_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    auto_req.start_mode = StartMode::Now;
    auto_req.media_selection = Some(MediaSelection {
        stream_key: "yt_auto".to_string(),
        video_variant_id: Some("299".to_string()),
        audio_track_id: Some("140".to_string()),
        subtitle_track_ids: vec![auto_fr.track_id.clone()],
        container: "mp4".to_string(),
        ..Default::default()
    });
    let mut events_rx = engine.subscribe_events();
    let auto_added = engine.add_download_async(auto_req).await.unwrap();
    let auto_done = wait_for_terminal(&engine, auto_added.id, Duration::from_secs(15)).await;
    assert_eq!(auto_done.state, DownloadState::Completed, "err={:?}", auto_done.error);

    let args_log = std::fs::read_to_string(save_dir.join("received_args.txt")).unwrap();
    assert!(args_log.contains("--write-auto-subs"), "args={args_log}");
    assert!(!args_log.contains("--write-subs\n"), "args={args_log}");
    assert!(args_log.contains("--sub-langs\nfr"), "args={args_log}");
    assert!(args_log.contains("--remux-video\nmp4"), "args={args_log}");

    // Verify monotonic progress telemetry never moved backwards across stream 1 (5000) -> stream 2 (500)
    let mut max_seen = 0u64;
    while let Ok(ev) = events_rx.try_recv() {
        if let ServerEvent::ProgressTick(tick) = ev {
            for p in tick.items {
                if p.id == auto_added.id {
                    assert!(
                        p.dl_bytes >= max_seen,
                        "dl_bytes regressed from {max_seen} to {}",
                        p.dl_bytes
                    );
                    max_seen = p.dl_bytes;
                }
            }
        }
    }

    // 2. P2-3: Reject malicious / filter-expression MediaSelection format IDs
    let mut bad_sel = AddDownloadParams::new("https://www.youtube.com/watch?v=dQw4w9WgXcQ");
    bad_sel.filename_override = Some("bad_sel.mp4".to_string());
    bad_sel.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    bad_sel.start_mode = StartMode::Now;
    bad_sel.media_selection = Some(MediaSelection {
        stream_key: "yt_bad".to_string(),
        video_variant_id: Some("299+140/--exec calc".to_string()),
        audio_track_id: Some("140".to_string()),
        subtitle_track_ids: vec![],
        container: "mp4".to_string(),
        ..Default::default()
    });
    let bad_added = engine.add_download_async(bad_sel).await.unwrap();
    let bad_done = wait_for_terminal(&engine, bad_added.id, Duration::from_secs(10)).await;
    assert_eq!(bad_done.state, DownloadState::Error);

    // 3. P2-4: Missing ffmpeg stderr maps to ErrorCode::FfmpegMissing
    let mut noff_req = AddDownloadParams::new("https://www.youtube.com/watch?v=missing_ffmpeg_stderr");
    noff_req.filename_override = Some("noff.mp4".to_string());
    noff_req.save_dir_override = Some(save_dir.to_string_lossy().into_owned());
    noff_req.start_mode = StartMode::Now;
    let noff_added = engine.add_download_async(noff_req).await.unwrap();
    let noff_done = wait_for_terminal(&engine, noff_added.id, Duration::from_secs(10)).await;
    assert_eq!(noff_done.state, DownloadState::Error);
    assert_eq!(
        noff_done.error.as_ref().map(|e| e.code),
        Some(ErrorCode::FfmpegMissing)
    );
}

#[tokio::test]
async fn clip_range_validation_progress_parsing_and_open_add_dialog_prompt() {
    use zing_core::ipc_server::{dispatch_pipe_rpc, is_nmh_method_allowed};
    use zing_core::media::ytdlp::{
        YtDlpProgressLine, parse_ffmpeg_clip_progress_line, validate_clip_range,
    };
    use zing_ipc::{ClientKind, ServerEvent};

    // 1. Validate clip range bounds & default exact-cut flag
    let valid_sel = MediaSelection {
        stream_key: "clip_1".to_string(),
        clip_start_secs: Some(75.0),
        clip_end_secs: Some(220.5),
        ..Default::default()
    };
    let clip = validate_clip_range(&valid_sel)
        .expect("valid range")
        .expect("some clip");
    assert_eq!(clip.to_ytdlp_section_arg(), "*75.000-220.500");
    assert!(clip.force_keyframes_at_cuts, "exact cuts must default ON");
    assert_eq!(clip.duration_secs(), Some(145.5));

    let full_sel = MediaSelection {
        stream_key: "clip_full".to_string(),
        clip_start_secs: Some(0.0),
        clip_end_secs: None,
        ..Default::default()
    };
    assert_eq!(validate_clip_range(&full_sel).expect("full range"), None);

    let inverted_sel = MediaSelection {
        stream_key: "clip_inv".to_string(),
        clip_start_secs: Some(120.0),
        clip_end_secs: Some(60.0),
        ..Default::default()
    };
    assert!(validate_clip_range(&inverted_sel).is_err());

    let nan_sel = MediaSelection {
        stream_key: "clip_nan".to_string(),
        clip_start_secs: Some(f64::NAN),
        clip_end_secs: Some(10.0),
        ..Default::default()
    };
    assert!(validate_clip_range(&nan_sel).is_err());

    // 2. Parse ffmpeg stderr clip progress line (standard, N/A early lines, and final Lsize)
    let parsed = parse_ffmpeg_clip_progress_line(
        "frame=  240 fps= 60 q=28.0 size=    4096KiB time=00:01:15.50 bitrate=3200.0kbits/s speed=2.0x",
    );
    assert_eq!(
        parsed,
        Some(YtDlpProgressLine::ClipProgress {
            out_time_secs: 75.5,
            size_bytes: Some(4096 * 1024),
            bitrate_bps: Some(400_000),
            speed_x: Some(2.0),
        })
    );
    assert_eq!(
        parse_ffmpeg_clip_progress_line(
            "frame=   12 fps=0.0 q=0.0 size=N/A time=00:00:00.50 bitrate=N/A speed=1.2x"
        ),
        Some(YtDlpProgressLine::ClipProgress {
            out_time_secs: 0.5,
            size_bytes: None,
            bitrate_bps: None,
            speed_x: Some(1.2),
        })
    );
    assert_eq!(
        parse_ffmpeg_clip_progress_line(
            "frame= 1200 fps= 60 q=-1.0 Lsize=    8192KiB time=00:00:20.00 bitrate=3355.4kbits/s speed=2.5x"
        ),
        Some(YtDlpProgressLine::ClipProgress {
            out_time_secs: 20.0,
            size_bytes: Some(8192 * 1024),
            bitrate_bps: Some(419_425),
            speed_x: Some(2.5),
        })
    );

    // 3. Verify `ext.open_add_dialog` allowlist, URL scheme enforcement, and prompt event emission
    assert!(is_nmh_method_allowed("ext.open_add_dialog"));
    let dir = TempDir::new().unwrap();
    let engine = new_engine(dir.path());
    let shutdown = tokio_util::sync::CancellationToken::new();
    let started_at = std::time::Instant::now();

    // Non-http(s) URL must be rejected
    let bad_err = dispatch_pipe_rpc(
        &engine,
        ClientKind::NmhChrome,
        "ext.open_add_dialog",
        serde_json::json!({ "url": "file:///C:/Windows/win.ini", "focus_trim": true }),
        started_at,
        &shutdown,
    )
    .await
    .expect_err("file:// must be rejected");
    assert_eq!(bad_err.code, ErrorCode::InvalidParams);

    let mut ev_rx = engine.subscribe_events();
    let ok = dispatch_pipe_rpc(
        &engine,
        ClientKind::NmhChrome,
        "ext.open_add_dialog",
        serde_json::json!({
            "url": "https://www.youtube.com/watch?v=qzK2hSTWCZU",
            "source_page_url": "https://www.youtube.com/watch?v=qzK2hSTWCZU",
            "focus_trim": true,
            "headers": { "Referer": "https://www.youtube.com/" },
            "cookies": [{ "name": "SID", "value": "secret-cookie", "domain": ".youtube.com", "path": "/", "secure": true, "http_only": true }],
            "ephemeral_session": false
        }),
        started_at,
        &shutdown,
    )
    .await
    .expect("ext.open_add_dialog succeeds");
    assert_eq!(ok["ok"], serde_json::json!(true));

    let ev = tokio::time::timeout(Duration::from_secs(2), ev_rx.recv())
        .await
        .expect("event timeout")
        .expect("event");
    match ev {
        ServerEvent::AddDownloadPromptRequested {
            url,
            focus_trim,
            session_token,
            ..
        } => {
            assert_eq!(url, "https://www.youtube.com/watch?v=qzK2hSTWCZU");
            assert!(focus_trim);
            let tok = session_token.expect("session_token must be issued for cookies/headers");
            // Raw cookie stays in Rust RAM and is peekable only in-process
            let (hdrs, cookies, _) = engine.peek_prompt_session(&tok).expect("stashed session");
            assert_eq!(hdrs.get("Referer").map(String::as_str), Some("https://www.youtube.com/"));
            assert_eq!(cookies.len(), 1);
            assert_eq!(cookies[0].value, "secret-cookie");
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 4. Verify `download.add` rejects invalid clip ranges early
    let mut bad_clip = AddDownloadParams::new("https://www.youtube.com/watch?v=qzK2hSTWCZU");
    bad_clip.media_selection = Some(inverted_sel);
    assert!(engine.add_download_async(bad_clip).await.is_err());

    engine.shutdown_graceful().await;
}

#[tokio::test]
#[ignore = "Live network smoke test; run explicitly with ZING_LIVE_YTDLP_TEST=1"]
async fn live_youtube_manifest_probe_smoke_test() {
    if std::env::var("ZING_LIVE_YTDLP_TEST").as_deref() != Ok("1") {
        return;
    }
    let dir = TempDir::new().unwrap();
    let engine = new_engine(dir.path());
    let (avail, ver) = engine.ytdlp_status();
    assert!(avail, "yt-dlp must be on PATH for live smoke test (ver={ver:?})");
    let summary = engine
        .probe_media_manifest_async(
            "https://www.youtube.com/watch?v=BaW_jenozKc",
            Some(MediaStreamKind::Extractor),
            None,
            &HashMap::new(),
            &[],
            None,
        )
        .await
        .expect("live YouTube probe");
    assert!(!summary.video_variants.is_empty());
}
