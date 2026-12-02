# Zing — Phased IDM Parity & Verification Checklist

This living checklist tracks every functional, UX, and performance milestone across **Phases 1–7**. Future implementation sessions MUST update checkboxes (`[ ]` -> `[x]`) **only** after automated tests and manual Windows verification pass.

**Status Legend**
- `[ ]` Not started
- `[-]` In progress
- `[x]` Implemented & verified

---

## Phase 1 — Core HTTP Engine, Persistence & CLI (`zing-ipc`, `zing-core`, `zing-cli`)

### 1.1 Protocol & Single-Instance Infrastructure (`zing-ipc`)
- [x] Length-prefixed (`u32` LE) UTF-8 JSON framing codec with `16 MiB` max-frame guard & truncated/partial frame rejection
- [x] Windows Named Pipe server & client (`\\.\pipe\zing-ipc-v1-<UserSID>`) with `PIPE_REJECT_REMOTE_CLIENTS` and per-client idle/shutdown timeouts
- [x] Fail-closed per-user Win32 DACL restricting pipe read/write strictly to current user SID + `SYSTEM`
- [x] Per-user Windows Named Mutex (`Local\Zing.Instance.<UserSID>`) preventing split-brain engine instances (with `ERROR_PIPE_BUSY` + `ERROR_FILE_NOT_FOUND` pipe retry backoff)

### 1.2 HTTP/HTTPS Probing & Segmented Engine (`zing-core`)
- [x] `reqwest` client pool configured with `rustls-tls`, native OS roots, 30 s read timeout, HTTP/1.1 + HTTP/2 adaptive multiplexing (`Accept-Encoding: identity` for 1:1 byte-range alignment)
- [x] Smart URL probe (`HEAD` with `GET bytes=0-0` fallback for servers blocking `HEAD`) + `download.probe` RPC with `disk_free_bytes` & `duplicate_of_id`
- [x] Redirect chain follower preserving method/cookie rules and recording final effective URL
- [x] Filename resolution priority: user override -> RFC 5987 `filename*` -> RFC 6266 `filename` (respecting quoted semicolons) -> URL path basename -> fallback `download.bin` (with Windows reserved-name `CON`/`NUL` trailing-space check, `<= 200`-char extension-preserving truncation & invalid-char sanitization)
- [x] Duplicate filename conflict policies (`AutoRename` -> `file (1).ext`, `Overwrite`, `Prompt` -> `FileConflict`, `ResumeExisting`)
- [x] `.zingpart` creation with NTFS/ReFS `FSCTL_SET_SPARSE` + logical EOF pre-allocation (offloaded via `spawn_blocking`) + upfront free-disk-space preflight rejection (`CoreError::DiskFull`) + Windows `MAX_PATH` (`> 260` char `\\?\`) extended path handling
- [x] Multi-connection segmented downloader (`1..32` workers) with `256 KiB` aligned positional offset writes offloaded via `spawn_blocking` (zero post-download concatenation stall)
- [x] Graceful single-stream fallback when server omits `Accept-Ranges` or returns `200 OK` instead of `206 Partial Content`
- [x] **Dynamic In-Order Connection Splitting (Work Stealing)**: idle worker bisects slowest remaining active segment (`> 512 KiB` remaining) reusing pooled HTTP keep-alive connections
- [x] Live `max_connections` adjustment on running downloads (`download.set_connections`)

### 1.3 State Machine, Crash Recovery & Integrity
- [x] Complete 8-state lifecycle defined and verified (`Queued`, `Probing`, `Downloading`, `Paused`, `Error`, `Merging`, `Scanning`, `Completed`)
- [x] Bundled SQLite WAL store (`StateDb`) backed by a dedicated blocking writer actor thread + `SQLITE_OPEN_READ_ONLY` read pool, crash-recovery transition on startup, and single-transaction `add_batch`
- [x] Batched segment-offset checkpointing (`500 ms` configurable) + immediate flush on pause/shutdown
- [x] Resume validation via `If-Range` / `ETag` / `Last-Modified` (safe guard against silent corruption when remote file mutates)
- [x] Windows DPAPI encryption (`CryptProtectData`) for stored site/proxy credentials (`CredentialVault`), persisted per-download headers/cookies/proxy configs (with RAM-only `ephemeral_session` mode, redacted `Debug`, and stripped URL userinfo)
- [x] Hierarchical token-bucket speed limiter (`Global` + `Queue` + `Per-Download` verified & live-adjustable)
- [x] Automatic transient retry with exponential backoff (`408`, `429`, `5xx`, mid-transfer TCP drops)
- [x] Post-download `Scanning` stage (including 0-byte downloads): SHA-256 & MD5 verification, Windows Defender (`MpCmdRun.exe`, numeric version discovery) / native custom AV CLI scanning (rejecting `.bat`/`.cmd`/`cmd.exe` shell wrappers, standalone `{file}` arg validation, exit code `0` clean / `2` threat quarantine / other non-zero `ScanError` without quarantining), and atomic `.zingpart` -> final file rename (`spawn_blocking`)

### 1.4 Command-Line Interface (`zing-cli`: `zing` & `idmctl`) & RPC Surface
- [x] IDM-compatible slash flags (`/d <URL>`, `/p <local_path>`, `/f <local_filename>`, `/n` silent, `/q` quit, `/s` start main queue, `/a` add-only, value-preserving arg normalization) + `--limit`, `--segments`, `--category`, `--proxy`, `--ftp-mode`, `--wait`, `--timeout` (unlimited by default)
- [x] Single-instance mutex-first Named Pipe IPC handoff (retrying `ERROR_PIPE_BUSY` & `ERROR_FILE_NOT_FOUND` when daemon holds mutex) with safe headless SQLite execution fallback when stopped
- [x] Subcommands: `list`, `pause`, `resume`, `remove [--delete-file]`, `zip-preview`, and `daemon`
- [x] Full reconciled JSON-RPC dispatch (`system.ping`/`focus_ui`/`shutdown`, `download.probe`/`add`/`add_batch`/`list` with filter+search+cursor/`get`/`inspect`/`pause`/`resume`/`retry`/`remove`/`set_speed_limit`/`set_connections`, `queue.list`/`update`/`upsert`/`start`/`stop`/`cancel_post_action`, `telemetry.set_mode` with `Interactive60Hz`/`Balanced30Hz`/`Background15Hz`/`Basket4Hz`/`Idle0Hz` payload scoping, `settings.get`/`update`, `category.*`, `batch.expand`, `zip.preview`)

### 1.5 Extended Protocols, Auth, Proxies & Remote ZIP Preview
- [x] **FTP / FTPS** downloader supporting Explicit (`AUTH TLS`) and Implicit FTPS (`PBSZ 0` + `PROT P` + Windows native TLS roots), Passive (`EPSV`/`PASV`) and Active (`PORT`/`EPRT`), `SIZE` with `MLSD` fallback, `MDTM`, RFC 3659 `REST <offset>` resume ordered after `EPSV`/`PASV`/`PORT`, percent-decoded paths, CRLF injection rejection, timeouts/cancellation, periodic checkpoints & retries, and explicit proxy handling
- [x] Unsupported legacy protocol detection (`mms://`, `rtsp://`, `rtmp://`) returning `UnsupportedScheme` with structured `FfmpegDelegationHint`
- [x] Proxy matrix: **HTTP**, **HTTPS**, **SOCKS4** (percent-encoded userinfo & host validation), and **SOCKS5** (with RFC 1929 auth) + Windows multi-scheme system proxy auto-detection (`HKCU\...\Internet Settings` `http=...;https=...` with `<local>` bypass)
- [x] Site & Proxy Auth: **Basic** and **Digest** (RFC 2617 / RFC 7616 MD5 & SHA-256) for `401` origin and `407` proxy (`CredentialScope::Proxy`), returning clear unsupported-auth errors for NTLM/Negotiate (NTLM/Negotiate SSPI removed), + redacted-debug DPAPI `CredentialVault`
- [x] **Remote ZIP / ZIP64 Preview & Selective Extraction**: strict `206 Partial Content` + `Content-Range` guard, checked arithmetic, Zip-Slip rejection + root-confined extraction, streaming Deflate ZIP-bomb size cap, full ZIP64 large-comment tail + `0x0001` extra-field validation (`< 5%` archive bytes fetched verified) + CRC-32 check

---

## Phase 2 — Desktop GUI & Design System (`@zing/desktop`, `zing-desktop`)

### 2.1 Native Windowing, Theme & Design Tokens
- [x] Tauri v2 shell with custom frameless titlebar, native snap-layouts support, and DWM `DWMWCP_ROUND` corners
- [x] Windows 11 hardware `Mica` backdrop + automatic Windows 10 / Battery Saver solid/acrylic fallback
- [x] `Dark`, `Light`, and `System` theme switching synced atomically with Win32 `DWMWA_USE_IMMERSIVE_DARK_MODE`
- [x] Neutral Graphite Grey (`#71717A`) default accent + curated swatch picker + custom `#RRGGBB` input computing `--accent`, `--accent-soft`, `--accent-contrast`, `--accent-glow` with WCAG contrast verification
- [x] Self-hosted bundled `Inter Variable` + `JetBrains Mono Variable` (`tabular-nums`) with zero jitter under 60 Hz updates
- [x] Strict compositor-only motion (`transform`/`opacity`), shared `layoutId` pills, customizable toolbar, i18n locale packs (`en`, `es`, `fr`, `ur` with RTL), and `prefers-reduced-motion` compliance

### 2.2 Core Views, Telemetry & Workflows
- [x] Adaptive `30–60 Hz` coalesced telemetry subscription (`interactive_60hz`, `balanced_30hz`, `background_15hz`, `basket_4hz`, `idle_0hz`) with latest-wins `watch` backpressure
- [x] `requestAnimationFrame` smoothed `scaleX` row progress bars (zero React re-render per frame)
- [x] Virtualized download table supporting 10,000+ history items, multi-select (`Shift`/`Ctrl`), sorting, search (`Ctrl+F`), middle-ellipsis filenames, and spring-animated right-click context menu (including Remote ZIP Preview, Refresh Download Address, and Move to Queue)
- [x] Sidebar filtering by Status (`All`, `Unfinished`, `Finished`, `Downloading`, `Queued`, `Paused`, `Error`), Category, Grabber Projects, and Queues
- [x] **Add Download Dialog**: instant paste detection, live probe preview (exact size, resumable badge, free disk space, duplicate warning, category auto-routing, ZIP Preview shortcut), *Start Download* / *Download Later*
- [x] **Inspector Drawer**: HiDPI `<canvas>` 32-segment live map, HiDPI live speed sparkline, per-worker status grid, Speed Limiter & live `1..32` connections tab, Completion Actions tab, and redacted HTTP header & retry log
- [x] **Download Complete Dialog** (optional toggle): *Open* and *Open Folder* (`explorer.exe /select` highlighting exact file in Explorer)
- [x] System Tray icon with live tooltip, context menu (`Open Zing`, `Floating Drop Basket`, `Clipboard URL Watcher`, `Resume All`, `Pause All`, `Exit Zing`), close-to-tray instant `< 16 ms` window restore, and Launch at Windows Startup

---

## Phase 3 — Browser Extension & Native Messaging (`zing-nmh`, `@zing/extension`)

### 3.1 Native Messaging Bridge (`zing-nmh`)
- [x] Ultra-lightweight `zing-nmh.exe` + `idm-native-host.exe` (`< 5 ms` cold start) relaying `u32` LE Native Messaging stdio <-> Named Pipe with 1 MiB outbound browser limit guard
- [x] Automatic background cold-start of `zing-desktop.exe --background` (`DETACHED_PROCESS | CREATE_NO_WINDOW`) when browser triggers a download while Zing is closed
- [x] Registry manifest installer & health diagnostic panel in Settings -> General -> Browser Integration for Chrome, Edge, Brave, and Firefox (`HKCU\Software\...\NativeMessagingHosts\com.zing.nmh`)

### 3.2 Browser Capture & Auth Handoff (`@zing/extension`)
- [x] Manifest V3 extension build (`dist/chrome`) for Chromium (Chrome, Edge, Brave) + WebExtension build (`dist/firefox`) for Firefox
- [x] Automatic download interception with safe fallback (browser download cancelled **only after** `zing-nmh` ACK)
- [x] Configurable capture rules: editable intercepted extensions list, minimum file size threshold, per-domain bypass list, and hold-`Alt` / `Ctrl+Alt` / `Shift` temporary bypass modifier
- [x] Complete cookie & header handoff (`HttpOnly`, `SameSite`, Firefox Container `cookieStoreId`, `Referer`, `Origin`, `User-Agent`)
- [x] Incognito / Private Window awareness (`ephemeral_session: true` -> RAM-only credentials, omitted from persistent URL history)
- [x] Browser context menu items: *"Download with Zing"* and *"Download all links with Zing"* (plus popup Page Links scanner with category filter chips & batch send)
- [x] Cohesive Dark/Light auto-sync extension popup synced with desktop accent color, showing connection status, global & per-site capture toggles, quick URL send, active transfer count/speed, and armed Refresh Watch banner

### 3.3 Expired-Link Refresh ("Refresh Download Address")
- [x] *Refresh Download Address* action on `401`/`403`/`410` or stalled downloads arms `LinkRefreshWatcher` (`download.arm_link_refresh`) and opens `source_page_url` in the default browser
- [x] Automatic candidate matching (`ETag`, `Content-Length`, normalized origin/filename confidence scoring) via `ext.get_refresh_watchers` & `ext.intercept_download`
- [x] Mandatory **64-byte canary range verification** against existing `.zingpart` bytes before swapping URL/headers/cookies and resuming (rejects mismatched files with `CHECKSUM_MISMATCH`)

---

## Phase 4 — Media Stream Sniffer, HLS/DASH & FFmpeg Muxing

- [x] Network media sniffer in `@zing/extension` detecting `.m3u8` (HLS), `.mpd` (DASH), and direct `.mp4`/`.webm`/`.mp3` streams per tab
- [x] Subtle, shadow-DOM-isolated in-page **"Download Video with Zing"** floating badge near active `<video>` elements (dismissible per site or globally)
- [x] Native M3U8 master/media playlist parser + DASH MPD parser + `ffprobe` enrichment
- [-] Variant selector UI in *Add Media Dialog* & floating pill (floating pill & extension popup variant selector implemented; dedicated desktop *Add Media Dialog* pending)
- [x] Standard `#EXT-X-KEY:METHOD=AES-128` segment decryption support
- [x] Explicit Widevine / PlayReady / FairPlay DRM detection (`DRM_PROTECTED` badge explaining why encrypted DRM streams cannot be captured)
- [x] Concurrent multi-worker media segment fetcher with segment-level resume on interruption
- [x] Supervised `ffmpeg -c copy` lossless muxing into `.mp4` / `.mkv` inside a Windows **Job Object** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `CREATE_NO_WINDOW`) with live `Merging` percentage feedback

---

## Phase 5 — Queues, Scheduler, Categories & Batch Power Tools

- [x] Built-in + user-defined **Categories** (`Compressed`, `Documents`, `Music`, `Programs`, `Video`, custom) with extension + MIME + domain/URL wildcard rules, priority override, dedicated save folders, and persisted explicit `--category` override preservation
- [-] Multiple named **Queues** (`Main Download Queue`, `Synchronization Queue`, custom queues) persisted in SQLite (UI drag-and-drop reordering pending)
- [x] Per-queue concurrency limit (`max_concurrent` enforced), per-queue retry budget, and queue-specific speed cap
- [x] **Scheduler**: local wall-clock (`chrono::Local`) evaluation with DST gap/ambiguity safety, one-shot `start_at_ms` auto-disarm, recurring weekdays (`start_at_ms && recurring_days`), daily start/stop windows (including overnight wrap-around), manual `stop_queue` active-window suppression, and periodic SQLite-backed background tick surviving restarts
- [x] **Post-Queue Completion Actions**: Exit Zing, Disable Network Adapter, direct Win32 `SetSuspendState(0,0,0)` Sleep, Hibernate, or Shutdown Windows (offloaded via `spawn_blocking`, generation-tracked cancel tokens, suppressed on all-failed runs) with cancellable `30 s` grace timer (`PostQueueActionPending` event + live UI countdown banner verified)
- [x] **Batch Wildcard Downloader**: numeric (`[001..050]`, `[01..10:2]` zero-padded + stepped + descending) and alphabetic (`[a..z]`, `[A..F:2]`) pattern expander with preview list & desktop modal
- [x] **Clipboard Monitor**: optional deduplicated background URL watcher (`GetClipboardSequenceNumber()` zero-idle-overhead change check + ring-buffer deduplication)
- [x] Import / Export support for plain `.txt` URL lists and IDM `.ef2` format (preserving `referer`, `cookie`, `User-Agent`, `description`, `filename`, `savedir`, and credentials)

---

## Phase 6 — Floating Drop Basket, Site Grabber, Auth/Proxy & OS Security

- [x] **Floating Drop Basket** (`148×50 px` borderless `alwaysOnTop` `WS_EX_TOOLWINDOW` pill): drag-and-drop URLs/HTML links/`.txt`/`.ef2` files, `springDrop` hover/drag liquid pulse, live aggregate speed readout + GPU `scaleX` progress hairline, right-click quick actions, multi-monitor work-area bounds clamping
- [x] **Site Grabber (Spider)**: polite multi-threaded recursive crawler + 4-step Wizard (`All images`, `All audio/video`, `All documents/PDFs`, `Offline website mirror`, `Custom rules`), `robots.txt` + `Crawl-delay`, domain/subdomain/external-depth limits, MIME/extension/size filters, offline HTML/CSS relative link rewriting, and saved Grabber Projects in the sidebar
- [x] **Periodic Synchronization**: Hourly / Daily / Weekly scheduled sync for Grabber Projects and individual tracked URLs using `If-None-Match` (`ETag`) / `If-Modified-Since` / `HEAD` conditional checks (`304 Not Modified` skip verified)
- [-] **Site Login Vault**: per-domain HTTP Basic / Digest site & proxy credentials stored via Windows DPAPI (NTLM/Negotiate removed; engine vault verified; UI settings view pending)
- [x] **Proxy Manager**: Windows System Proxy auto-detection + HTTP / HTTPS / SOCKS4 / SOCKS5 proxy forwarding + automatic backup proxy failover (`fallback_proxies` / `fallback_to_direct`) + Settings UI editor verified
- [-] **Windows Security Integration**: Windows Defender (`MpCmdRun.exe`) / custom AV subprocess scanning + `.zingquarantine` isolation verified during `Scanning` state (Mark-of-the-Web `Zone.Identifier` ADS pending)

---

## Phase 7 — Performance Hardening, Accessibility, Packaging & Release

- [x] High-concurrency stress & fluidity verification: 120 queued/active downloads in Rust (`zing-core`) with zero SQLite WAL lock errors and bounded 30 Hz telemetry cadence (no IPC flooding) + 150 active downloads @ 60 Hz TypeScript UI fluidity test (`TelemetryStore` + virtualized rows + GPU `scaleX` smoothing)
- [x] Edge-case & corruption hardening: `> 4 GiB` 64-bit segment offsets & ZIP64 remote preview, Unicode/CJK/Arabic/Emoji + BiDi RLO sanitization + Windows `MAX_PATH` (`> 260` char `\\?\`) handling, automatic corrupt/truncated `.zingpart` & invalid segment metadata recovery on resume, proxy failover, Win11 Mica/Acrylic + Win10 forced Solid theme fallback (disabling Win11-only materials on Win10), and `80%–150%` Interface Scale slider via native WebView2 zoom
- [-] Full keyboard accessibility (`Ctrl+N` Add, `Ctrl+F` Search, `Ctrl+A` Select All, `Delete` Remove, `Space` Inspect, arrow-key table navigation, dialog/grid ARIA roles implemented; full screen-reader manual NVDA/Narrator audit pending)
- [-] NSIS (`.exe`) & WiX (`.msi`) Windows x64 bundler configuration + `scripts/package-windows.ps1` bundling `zing-desktop.exe`, `zing.exe`, `idmctl.exe`, `zing-nmh.exe`, `idm-native-host.exe`, and Chrome/Firefox extension assets + `README.md` (manual execution of NSIS/WiX installer `.exe`/`.msi` on clean Windows VM pending)
- [-] Portable `.zip` mode (`portable.marker` storing `state.db` in `.\data\` alongside executable implemented & unit-tested; signed Tauri v2 auto-updater key provisioning pending release signing)

---

## Phase 8 — `yt-dlp` Extractor Integration (YouTube & 1,000+ Custom-MSE Sites)

- [x] Protocol, settings & hardened binary supervision: `AppSettings.ytdlp_path` / `ytdlp_enabled`, `SourceKind::YtDlp`, `MediaStreamKind::Extractor`, `system.ping` `ytdlp_available` + `ytdlp_version`, strict shell-wrapper & non-`yt-dlp` binary rejection, `--version` verification on `settings.update`, `CREATE_NO_WINDOW` + Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`), and mandatory `--` argument-injection separator
- [x] Metadata extraction, playlist expansion, DRM guard & secure cookie handling: `media.probe_manifest` (`--dump-single-json --no-playlist`) sorting video/audio/subtitle tracks + thumbnail, `media.probe_playlist` (`--flat-playlist --dump-single-json`) for selective batch enqueue, DRM detection (`drm_protected = true` / `ErrorCode::DrmProtected`), RAII temp Netscape cookie zero-overwrite & deletion on success/error/cancel, and Incognito `ephemeral_session` privacy
- [x] Engine download & supervisor integration: `SourceKind::YtDlp` auto-routing for extractor URLs (keeping HTTP/HLS/DASH native), `ConflictPolicy` enforcement, category auto-routing (`Video` / `Music`), hierarchical `--limit-rate`, `--proxy`, `--ffmpeg-location`, `--merge-output-format mp4|mkv`, audio-only `-x --audio-format mp3|m4a`, `--write-subs --embed-subs`, structured `--newline --progress-template` telemetry (`DownloadState::Merging` + checkpoints), `.part` pause/resume, and `.zing_<id>` cleanup on completion and `download.remove`
- [x] Browser extension (`@zing/extension`) SPA watch-page detection (`yt-navigate-finish`, `popstate`, title observer), `googlevideo.com/videoplayback` MSE chunk filtering, Floating Video Pill & popup displaying `4K`/`1440p`/`1080p60`/`720p` + `Audio Only (M4A/MP3)` with `tabular-nums` sizes
- [x] Desktop UI (`@zing/desktop`) `yt-dlp` executable path, detected version badge, and enable toggle in `SettingsModal.tsx` + variant/audio/subtitle/container picker and playlist checklist in `AddDownloadModal.tsx` (all 4 locales in parity)
- [x] **Managed Media Tools Installer & Updater (`tools_manager.rs`, `tools.*` RPCs, `@zing/desktop`)**: strict `custom > managed (%LOCALAPPDATA%\Zing\bin\) > bundled (<resource_dir>\tools\ > <exe_dir>\tools\) > PATH` resolution for stripped LGPL `ffmpeg` (`tools\ffmpeg.exe` + `ffprobe.exe` + `*.dll`) and QuickJS-NG (`tools\qjs.exe`), plus `custom > managed > PATH` for on-demand `yt-dlp`; explicit `--js-runtimes quickjs:<path>` & `--ffmpeg-location <dir>` forwarding; `system.ping` `quickjs_available`/`quickjs_version`; `302` `releases/latest` tag locking for `yt-dlp` and exact-filename `MEDIA_TOOLS_SHA256SUMS.txt` verification for `qjs.exe` / `zing-ffmpeg-win64-lgpl.zip`; Zip-Slip-safe filtered archive extraction (64 MiB cap); Job Object smoke tests; atomic file/dir swaps with active-media guard, legacy `deno.exe` cleanup & `manifest.json` persistence; async-mutex install serialization & `tools.cancel` staging cleanup; First-Run Missing-Tools banner & Settings -> Media Tools management UI (verified via `tools_manager.rs` mock-HTTP integration suite)
- [-] Live YouTube end-to-end download & Floating Pill browser test on Windows (deterministic mock `yt-dlp.exe` + `ffprobe` integration suite passing; gated `ZING_LIVE_YTDLP_TEST=1` smoke test and live Chrome/Edge/Firefox YouTube watch-page verification pending manual run with host `yt-dlp.exe`)

---

## Phase 9 — Integrated BitTorrent Client (`librqbit` v9.1, `@zing/desktop`, `@zing/extension`)

- [x] **Protocol, SQLite v2 Schema & Validation (`zing-ipc`, `@zing/protocol`, `zing-core`)**: 1:1 Rust/TS types (`SourceKind::Torrent`, `SeedingMode`, `SeedingPolicy`, `TorrentSettings` defaulting to `SeedUntilRatio` 1.0x, `TorrentPreview`, `TorrentSelection`, `TorrentInspectorDetail`, `TorrentAssociationStatus`), SQLite `v1 -> v2` migration (`torrents`, `torrent_files` with `ON DELETE CASCADE` and duplicate infohash exclusion), and settings validation (`torrent_schema.rs`)
- [x] **Statically Linked `librqbit` v9.1 Engine (`zing-core`)**: `default-features = false, features = ["rust-tls"]` (unified `rustls`/`ring` `CryptoProvider`, zero OpenSSL/GPL deps, zero HTTP/WebUI listeners), lazy `TorrentRuntime` startup with zero idle overhead, Portable `.\data\torrent\` isolation, path-traversal/reserved-device rejection, pause/resume/fastresume, hierarchical speed limits, seeding policy enforcement, `NOTICE.txt` attribution, and loopback swarm integration tests (`torrent_engine.rs`)
- [x] **CLI, Desktop Shell & Windows Associations (`zing-cli`, `zing-desktop`)**: `zing.exe` / `idmctl.exe` `.torrent`/`magnet:` handling exiting cleanly at `Completed`, single-instance `system.open_torrent_inputs` forwarding, opt-in per-user `HKCU` `.torrent`/`magnet:` associations with Portable Mode warning & NSIS uninstaller cleanup, Drop Basket & Clipboard magnet capture (`cli_ipc_handoff.rs` & unit tests)
- [x] **Desktop React UI (`@zing/desktop`)**: `TorrentPreviewModal` (file selection, disk-space/duplicate warnings, `SeedUntilRatio` 1.0x default), `DownloadTable` live peers/upload/ratio telemetry & Start/Stop Seeding controls, adaptive 4-tab `InspectorDrawer` (`Pieces` HiDPI `<canvas>`, interactive `Files`, `Peers & Trackers`, `Limits & Seeding`), `SettingsModal` Torrents tab, and 4-locale i18n parity
- [x] **Browser Extension `.torrent` / `magnet:` Capture & NMH Isolation (`@zing/extension`, `zing-nmh`)**: default `captureTorrents: true` / `captureMagnets: true` with popup toggles, `.torrent` extension & `application/x-bittorrent` interception (`ui_behavior: "prompt_dialog"`), `magnet:` link click capture with hold-`Alt` bypass & native fallback when host unreachable, context menu magnet handoff, zero extra dependencies in `zing-nmh.exe`, and Incognito `ephemeral_session` redaction verified end-to-end (`torrent_nmh_e2e.rs`, `nmh_integration.rs`)
- [-] Manual browser & portable Windows smoke run (load `apps/extension/dist/chrome` on Chrome/Edge for live `.torrent`/`magnet:` & `Alt` bypass verification and inspect portable ZIP `.data` isolation interactively)
