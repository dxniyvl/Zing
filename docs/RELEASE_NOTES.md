# Zing v1.2.21 (`v1.2.21`)

Comprehensive security, stability, data-integrity, and UI polish release resolving 75 audit findings across the download engine, BitTorrent, media pipeline, browser extensions, IPC/CLI, Desktop UI, and Windows packaging.

## What's New in v1.2.21

### Security, Isolation & Auto-Updater
- **Working & hardened in-app auto-updater**: Fixed GitHub Releases cross-origin `302` redirects in `fetch_checksum_manifest` and `download_and_verify_installer` with strict HTTPS GitHub asset host allowlisting, installer file-lock & SHA-256 re-verification, and optional Ed25519 `SHA256SUMS.txt.sig` verification.
- **BitTorrent SOCKS5 real-IP & DNS leak closure**: When a SOCKS5 proxy is configured, DHT, UPnP, LPD, inbound TCP listeners, and `udp://` trackers are disabled/stripped, and per-download proxy mismatches fail closed instead of falling back to direct connections.
- **End-to-end SSRF & secret hygiene**: Enforced SSRF validation across HTTP redirects, HLS/DASH manifests, AES-128 `#EXT-X-KEY` URIs, Site Grabber, and `ffprobe`; enforced owner-only DACLs and RAII zeroization on `yt-dlp` cookie temp files, `CredentialEntry`, and `PersistedDownload`; gated privileged Tauri commands to the `main` window and added protocol version checks & symmetric `bin\` peer verification on the Named Pipe IPC server.

### Stability, Crash Safety & Data Integrity
- **Panic & scheduler race fixes**: Fixed the deterministic 7-byte `ftp://` clipboard/drag-drop out-of-bounds slice panic, and fixed queue `pause`/`remove`/`move` races against `run_scheduler_loop` that could falsely trigger Shutdown/Hibernate/Sleep while flushing.
- **Sparse I/O & overwrite safety**: Cleared the NTFS sparse attribute (`clear_sparse_flag`) on single-stream HTTP, HTTP `FallbackSingleStream`, single-stream FTP, and 0-byte completions; offloaded blocking `std::fs` checks from Tokio workers; prevented `ConflictPolicy::Overwrite` from colliding with active sibling `yt-dlp`/HLS/DASH downloads; and preserved torrent resume state across queue promotion without re-running category routing.
- **Remote ZIP & filename parsing**: Replaced client-round-tripped ZIP64 `u64` byte offsets in `zip.extract` with server-cached preview tokens (`preview_token` + `entry_indices`), rejected Unicode BiDi control characters and trailing `\` directory issues in ZIP paths, and fixed RFC 5987 `filename*` apostrophe truncation and literal `%` preservation in plain `filename="..."`.

### Networking, Media & Win32 Hygiene
- **Faster CDN failover & cancellable tool installs**: Evicted cached DNS entries on retryable connect failures before backoff retries, switched `ToolsManager::install_tools` to fail-fast `try_lock()`, and propagated cancellation into ZIP extraction and tool verification subprocesses.
- **Win32 & subprocess hardening**: Standardized subprocess working directories (`temp_dir`), Job Object assignment, STA COM initialization (`StaComGuard`) around `ShellExecuteW`, `\\?\` prefix stripping & quoted `DefaultIcon` with `SHChangeNotify`, `SWP_FRAMECHANGED` on the Drop Basket, and `bInitialOwner = 0` on `CreateMutexW`.

### Browser Extension & CLI
- **Firefox `onCreated` race & timeout alignment**: Paused Firefox `downloads.onCreated` HTTP/FTP candidates during handoff with fail-open `resume()`, raised active-handoff timeouts to `15s` (exceeding `zing-nmh` `12s` cold-start), classified cold-start timeout strings cleanly as `desktop_closed`, fixed subdomain un-bypass rule removal, synced Desktop `bypass_domains`/`capture_extensions`, fixed `.link-item` popup styling, required extension icons in `build.mjs`, and added multi-label public suffix handling in `hostsShareSite`.
- **CLI edge-case hardening**: Added `u64` overflow checks on `--limit`, `allow_hyphen_values` support for `/f` filenames (e.g. `-report.pdf`), and bencode header verification for local `.torrent` detection.

### Desktop UI, i18n & Windows Packaging
- **UI & localization polish**: Fixed `ErrorBoundary` hover token (`--surface-row-hover`) and localization, added scrollable viewport bounds to `ContextMenu`, committed `InspectorDrawer` connection slider changes on release, wrapped async dialog/IPC handlers with error feedback, added an unmount cancellation guard in `handleEngineEvent`, annotated unsupported `enable_pex`/`sequential` BitTorrent controls across all 4 locales (`en`, `es`, `fr`, `ur`), and fixed MSIX `AppxManifest.xml` execution alias declarations for `zing-nmh.exe`, `zing.exe`, and `idmctl.exe`.

## Downloads

| File | For |
| :--- | :--- |
| **`Zing_1.2.21_x64-setup.exe`** | Per-user NSIS installer *(Recommended)* |
| **`Zing_1.2.21_x64_en-US.msi`** | Windows Installer (`.msi`) |
| **`Zing_1.2.21_x64.msix`** | Windows App Package (`.msix`) |
| **`Zing-v1.2.21-windows-x64-portable.zip`** | Portable ZIP (`portable.marker`) |
| **`Zing-Extension-v1.2.21-chrome.zip`** | Chrome / Edge / Brave MV3 extension |
| **`Zing-Extension-v1.2.21-firefox.xpi`** | Firefox 140+ Mozilla-signed extension |
| **`SHA256SUMS.txt`** | SHA-256 checksums |

## Windows SmartScreen & SHA-256 Verification

```powershell
Get-FileHash .\Zing_1.2.21_x64-setup.exe -Algorithm SHA256
```

Match the output against `SHA256SUMS.txt`. If Windows SmartScreen prompts on an unsigned build, click **More info** -> **Run anyway**.

---

<details>
<summary>Previous Release: Zing v1.2.20</summary>

# Zing v1.2.20 (`v1.2.20`)

Fixes downloads from open-ended HTTP `206` servers (such as SendGB), improves error reporting in the download table, and ships updated Windows packages.

## What's New in v1.2.20

- **Open-ended `206 Partial Content` support**: Fixed segmented HTTP/HTTPS downloads, pause/resume, Remote ZIP Preview & selective extraction, and HLS `#EXT-X-BYTERANGE` streams on servers that honor `Range` start offsets but stream to EOF (ignoring the requested end byte), plus automatic single-stream fallback when a fresh `206` omits `Content-Range`.
- **Scoped `yt-dlp` chunked ranges**: `--http-chunk-size 10M` is now only passed for YouTube URLs so direct HTTP video hosts aren't forced into bounded 10 MiB range requests.
- **Clearer error reporting**: Added `REMOTE_FILE_CHANGED` (separate from `CHECKSUM_MISMATCH`) and surfaced error messages inline in errored rows of the download table.

## Downloads

| File | For |
| :--- | :--- |
| **`Zing_1.2.20_x64-setup.exe`** | Per-user NSIS installer *(Recommended)* |
| **`Zing_1.2.20_x64_en-US.msi`** | Windows Installer (`.msi`) |
| **`Zing_1.2.20_x64.msix`** | Windows App Package (`.msix`) |
| **`Zing-v1.2.20-windows-x64-portable.zip`** | Portable ZIP (`portable.marker`) |
| **`Zing-Extension-v1.2.20-chrome.zip`** | Chrome / Edge / Brave MV3 extension |
| **`Zing-Extension-v1.2.20-firefox.xpi`** | Firefox 140+ signed extension *(v1.2.12 signed XPI)* |
| **`SHA256SUMS.txt`** | SHA-256 checksums |

</details>

---

<details>
<summary>Previous Release: Zing v1.2.12</summary>

# Zing v1.2.12 (`v1.2.12`)

Partial video/clip downloads with exact timestamps, upgraded LGPL **FFmpeg 9.1** (Schannel HTTPS + MediaFoundation + `libvpx` + `dav1d`), stabilized estimated sizes, and reliable Windows startup to system tray for **Zing** (Windows 10/11 x64).

## What's New in v1.2.12

### Partial Video & Clip Downloads
- **Browser pill & Add URL trimming**: Added a **Trim / Download Clip…** button in the browser extension's floating video pill and toolbar popup for all supported non-live `yt-dlp` sites, plus Start/End time controls with exact keyframe cuts (`--force-keyframes-at-cuts` ON by default) in **Download File Info**.
- **Live clip progress & stabilized `~` size**: Enabled live `ffmpeg` clip stats (`%`, speed, ETA, and determinate progress bar) and added EWMA + bucketed size stabilization so estimated totals (e.g. `~140 MB`) stay steady during downloads.

### Upgraded Bundled LGPL FFmpeg 9.1
- **Self-contained clip support**: Built bundled LGPL **FFmpeg 9.1** with Windows Schannel (`https`), MediaFoundation (`h264_mf` / `hevc_mf`), `libvpx` (`vp8` / `vp9`), and `dav1d` (`av1`) so partial clips work out of the box without installing external FFmpeg, with automatic fallback to capable `PATH`/managed FFmpeg builds.

### Windows Startup Fix
- **Silent system-tray autostart**: Fixed "Launch Zing on Windows startup" to write a properly quoted `"<exe>" --background` entry in `HKCU\...\Run\Zing`, detect and clear Windows `StartupApproved\Run` disabled state, and self-heal on boot.

---

## Which File Should I Download?

| File | Recommended For | Notes |
| :--- | :--- | :--- |
| **`Zing_1.2.12_x64-setup.exe`** | **Most users (Recommended)** | Per-user NSIS installer. No admin prompt needed; includes Start Menu shortcut, uninstaller, and bundled `tools\` FFmpeg + QuickJS-NG. |
| **`Zing_1.2.12_x64_en-US.msi`** | **Enterprise / silent installs** | Standard Windows Installer (`.msi`) package with bundled `tools\` FFmpeg + QuickJS-NG. |
| **`Zing-v1.2.12-windows-x64-portable.zip`** | **Portable / USB usage** | Unzip and run `zing-desktop.exe`. Includes `tools\` FFmpeg + QuickJS-NG and `portable.marker` (`.\data\`). |
| **`Zing-Extension-v1.2.12-chrome.zip`** | Chrome / Edge / Brave | Standalone unpacked MV3 extension archive (also included inside all desktop packages under `extension\chrome`). |
| **`Zing-Extension-v1.2.12-firefox.xpi`** | Firefox 140+ | Standalone Firefox WebExtension package (also included inside all desktop packages under `extension\`). |
| **`SHA256SUMS.txt`** | Checksum verification | SHA-256 hashes for the installer, portable, and extension release assets. |

---

## Windows SmartScreen & SHA-256 Verification

```powershell
Get-FileHash .\Zing_1.2.12_x64-setup.exe -Algorithm SHA256
```

Match the output against `SHA256SUMS.txt`. If Windows SmartScreen prompts on an unsigned build, click **More info** -> **Run anyway**.

</details>

---

<details>
<summary>Previous Release: Zing v1.2.11</summary>

# Zing v1.2.11 (`v1.2.11`)

Instagram Reels/Posts/Stories capture & caption-based naming, major binary size, RAM, and disk footprint reductions, and crisp solid-surface UI overlays for **Zing** (Windows 10/11 x64).

## What's New in v1.2.11

### Instagram Video & Reel Downloading
- **Native `yt-dlp` routing & chunk filtering**: Recognizes and canonicalizes Instagram `/reel/`, `/reels/`, `/p/`, `/tv/`, and `/stories/` URLs in the browser extension, desktop **Add URL**, and `zing-core`, while dropping Meta/Instagram `bytestart`/`byteend` MSE chunks when an extractor stream is resolved.
- **SPA & feed/Reels scroll tracking**: Tracks Navigation API and scroll transitions on Instagram to resolve the active visible Reel/Post permalink and caption, with `cdninstagram.com` / `fbcdn.net` cookie fallback.
- **Clean caption-based naming**: Derives legible filenames from post descriptions (stripping URLs, UI chrome, and trailing hashtag clusters within safe Windows filename limits), falling back cleanly to `<uploader> - <shortcode>`.

### Binary Size, RAM & Disk Footprint Optimizations
- **54%+ smaller companion binaries & slimmed packages**: Removed the duplicate `idm-native-host.exe` binary (auto-repairing legacy NMH manifests to `zing-nmh.exe`), converted `idmctl.exe` (`~209 KB`) into a lightweight forwarder and `zing.exe` (`~1.4 MB`) into a thin `zing-ipc` client, tuned workspace release optimization (`opt-level = "s"`, shrinking `zing-desktop.exe` from ~20.7 MB to ~14.5 MB), stripped bundled variable fonts to 3 `.woff2` subsets (~129 KB saved), and removed duplicate extension archives inside desktop bundles.
- **Idle memory reclaim & disk hygiene**: Added idle cache eviction (`yt-dlp` info, HTTP, and Site Grabber clients), `PRAGMA mmap_size = 0`, `mi_collect(true)` heap trimming, SQLite `auto_vacuum = INCREMENTAL` (schema v4) with immediate completed-segment cleanup, `crash.log` rotation (`> 1 MiB`), and startup cleanup for orphaned `.zing_<uuid>` temp directories.
- **Tighter streaming, torrent, grabber & extension bounds**: Capped `PreviewCache` at `64 MiB` with race-safe ephemeral magnet session teardown, reduced HLS/DASH buffer limits (`48 MiB`) with bounded `JoinSet` concurrency and selective DASH representation expansion, slimmed `TorrentInspectorDetail.piece_states` + `broadcast::channel(128)` lag resync, capped Site Grabber HTML parse size (`2 MiB`) with `discovered_links` pruning, and narrowed extension `onBeforeSendHeaders` listeners.

### UI Polish
- **Consistent solid menus & dialogs**: Menus, `ZingSelect` dropdowns, popovers, toasts, and modal dialogs now always render on crisp solid Dark/Light surfaces regardless of whether the main window uses **Mica**, **Acrylic**, or **Solid**, eliminating background row bleed-through and keeping nested ContextMenu submenus sharp.

---

## Which File Should I Download?

| File | Recommended For | Notes |
| :--- | :--- | :--- |
| **`Zing_1.2.11_x64-setup.exe`** | **Most users (Recommended)** | Per-user NSIS installer. No admin prompt needed; includes Start Menu shortcut, uninstaller, and bundled `tools\` FFmpeg + QuickJS-NG. |
| **`Zing_1.2.11_x64_en-US.msi`** | **Enterprise / silent installs** | Standard Windows Installer (`.msi`) package with bundled `tools\` FFmpeg + QuickJS-NG. |
| **`Zing-v1.2.11-windows-x64-portable.zip`** | **Portable / USB usage** | Unzip and run `zing-desktop.exe`. Includes `tools\` FFmpeg + QuickJS-NG and `portable.marker` (`.\data\`). |
| **`Zing-Extension-v1.2.11-chrome.zip`** | Chrome / Edge / Brave | Standalone unpacked MV3 extension archive (also included inside all desktop packages under `extension\chrome`). |
| **`Zing-Extension-v1.2.11-firefox.xpi`** | Firefox 140+ | Standalone Firefox WebExtension package (also included inside all desktop packages under `extension\`). |
| **`SHA256SUMS.txt`** | Checksum verification | SHA-256 hashes for the installer, portable, and extension release assets. |

---

## Windows SmartScreen & SHA-256 Verification

```powershell
Get-FileHash .\Zing_1.2.11_x64-setup.exe -Algorithm SHA256
```

Match the output against `SHA256SUMS.txt`. If Windows SmartScreen prompts on an unsigned build, click **More info** -> **Run anyway**.

</details>

---

<details>
<summary>Previous Release: Zing v1.2.0</summary>

# Zing v1.2.0 (`v1.2.0`)

Integrated **BitTorrent & Magnet** downloading, **Scalable UI (`80%–150%`)**, **Windows 10 Solid theme fallback**, and comprehensive security, concurrency, privacy, and reliability upgrades for **Zing** (Windows 10/11 x64).

## What's New in v1.2.0

### Integrated BitTorrent & Magnet Support (`librqbit` v9.1)
- **Native `.torrent` & `magnet:` transfers**: Lazy-initialized statically linked `librqbit` engine (`rust-tls`, zero OpenSSL/GPL runtime dependencies), supporting selective file picking, DHT/PEX/UPnP, sequential download order, pause/resume with fastresume, configurable upload rate limits, and seeding policies (`stop_at100`, `seed_until_ratio`, `seed_until_time`, `unlimited`).
- **Desktop & Browser Integration**: Interactive `TorrentPreviewModal`, 4-tab `InspectorDrawer` (**Pieces** map, **Files**, **Peers & Trackers**, **Limits & Seeding**), **Settings -> Torrents**, opt-in per-user `.torrent` and `magnet:` Windows associations with clean uninstaller restoration, Clipboard/Drop Basket magnet capture, and browser extension `.torrent`/`magnet:` interception with `isTrusted` click protection.

### Scalable UI & Windows 10 Appearance Improvements
- **Scalable UI (`80%–150%`)**: Added an **Interface Scale** slider (`Settings -> Appearance`) backed by crisp native WebView2 zoom (`getCurrentWebview().setZoom(...)`), requestAnimationFrame preview updates, persistent `ui_scale_percent`, and quick `Reset (100%)`.
- **Windows 10 Solid Theme Fallback**: Automatically activates the crisp **Solid** theme fallback on Windows 10 (`build < 22000`) and greys out/disables Windows 11-only **Mica** and **Acrylic** controls in **Settings** and the appearance popover.

### Hardening & Reliability Fixes
- **Strict Ephemeral / Incognito Isolation**: `ephemeral_session: true` transfers (HTTP, HLS/DASH, magnet previews, and torrents) remain strictly in memory with zero SQLite, `.bitv`/fastresume, or event-bus URL/filename leaks.
- **Multi-Track Media & IPC Stability**: Retained `.merged_idx` markers cleanly until post-mux scratch cleanup on multi-track HLS/DASH resume, fixed cold-start boot event ordering, hardened Named Pipe concurrency and fast-fail health probes, and added non-intrusive error toasts for failed desktop RPC actions.
- **Sync Auth/Proxy, CLI & Browser NMH Fixes**: Routed periodic URL sync freshness checks through `send_http_with_auth` with proxy & DPAPI vault credentials; added headless standalone `--limit` persistence, DB-scoped derived `--pipe` names, Windows Known Folder Downloads resolution, and per-browser Chromium NMH manifest isolation.

---

## Which File Should I Download?

| File | Recommended For | Notes |
| :--- | :--- | :--- |
| **`Zing_1.2.0_x64-setup.exe`** | **Most users (Recommended)** | Per-user NSIS installer. No admin prompt needed; includes Start Menu shortcut, uninstaller, and bundled `tools\` FFmpeg + QuickJS-NG. |
| **`Zing_1.2.0_x64_en-US.msi`** | **Enterprise / silent installs** | Standard Windows Installer (`.msi`) package with bundled `tools\` FFmpeg + QuickJS-NG. |
| **`Zing-v1.2.0-windows-x64-portable.zip`** | **Portable / USB usage** | Unzip and run `zing-desktop.exe`. Includes `tools\` FFmpeg + QuickJS-NG and `portable.marker` (`.\data\`). |
| **`Zing-Extension-v1.2.0-chrome.zip`** | Chrome / Edge / Brave | Standalone unpacked MV3 extension archive (also included inside all desktop packages under `extension\`). |
| **`Zing-Extension-v1.2.0-firefox.xpi`** | Firefox 140+ | Standalone Firefox WebExtension package (also included inside all desktop packages under `extension\`). |
| **`SHA256SUMS.txt`** | Checksum verification | SHA-256 hashes for the installer, portable, and extension release assets. |

---

## Windows SmartScreen & SHA-256 Verification

```powershell
Get-FileHash .\Zing_1.2.0_x64-setup.exe -Algorithm SHA256
```

Match the output against `SHA256SUMS.txt`. If Windows SmartScreen prompts on an unsigned build, click **More info** -> **Run anyway**.

</details>

---

<details>
<summary>Previous Release: Zing v1.1.0</summary>

# Zing v1.1.0

Bundled stripped LGPL **FFmpeg 9.1** and **QuickJS-NG (`qjs.exe`)**, smaller on-demand media setup (`yt-dlp` only ~23 MB), and reliability updates for **Zing** (Windows 10/11 x64).

## What's New in v1.1.0

### Bundled Stripped LGPL FFmpeg & QuickJS-NG Runtime
- **Ready out of the box**: Both Windows installers (NSIS `.exe` / WiX `.msi`) and the Portable `.zip` bundle Zing's stripped LGPL **FFmpeg 9.1** (`tools\ffmpeg.exe`, `tools\ffprobe.exe`, LGPL `*.dll`, `COPYING.LGPLv2.1`, `COPYING`, `NOTICE.txt`) and **QuickJS-NG** (`tools\qjs.exe`) staged from `apps\desktop\src-tauri\resources\tools\`.
- **On-demand `yt-dlp` (~23 MB)**: First launch only prompts to download **`yt-dlp.exe`** (~23 MB, SHA-256 verified against `SHA2-256SUMS`), instead of pulling Deno + full upstream FFmpeg builds (~100 MB).
- **`Bundled` tool source & cleanup**: `tools.status` resolves tools in `custom > managed > bundled > path` order (checking `<resource_dir>\tools\` and `<exe_dir>\tools\`), while `yt-dlp` stays `custom > managed > path`; legacy `AppSettings.deno_path` deserializes cleanly, and installing or updating QuickJS removes any leftover `%LOCALAPPDATA%\Zing\bin\deno.exe`.
- **Reproducible media tool builds & source compliance**: `.github/workflows/build-media-tools-v1.1.yml` produces `zing-ffmpeg-win64-lgpl.zip`, `qjs.exe`, `MEDIA_TOOLS_SHA256SUMS.txt`, and publishes matching FFmpeg/LAME source tarballs on `https://github.com/dxniyvl/Zing/releases`.

---

## Which File Should I Download?

| File | Recommended For | Notes |
| :--- | :--- | :--- |
| **`Zing_1.1.0_x64-setup.exe`** | **Most users (Recommended)** | Per-user NSIS installer. No admin prompt needed; includes Start Menu shortcut, uninstaller, and bundled `tools\` FFmpeg + QuickJS-NG. |
| **`Zing_1.1.0_x64_en-US.msi`** | **Enterprise / silent installs** | Standard Windows Installer (`.msi`) package with bundled `tools\` FFmpeg + QuickJS-NG. |
| **`Zing-v1.1.0-windows-x64-portable.zip`** | **Portable / USB usage** | Unzip and run `zing-desktop.exe`. Includes `tools\` FFmpeg + QuickJS-NG and `portable.marker` (`.\data\`). |
| **`Zing-Extension-v1.1.0-chrome.zip`** | Chrome / Edge / Brave | Standalone unpacked MV3 extension archive (also included inside all desktop packages under `extension\`). |
| **`Zing-Extension-v1.1.0-firefox.xpi`** | Firefox 140+ | Standalone Firefox WebExtension package (also included inside all desktop packages under `extension\`). |
| **`zing-ffmpeg-win64-lgpl.zip`** / **`qjs.exe`** / **`MEDIA_TOOLS_SHA256SUMS.txt`** | Standalone / managed media tools | Prebuilt stripped LGPL FFmpeg 9.1 + QuickJS-NG binaries, checksums, and matching FFmpeg/LAME source tarballs for LGPL v2.1 compliance. |
| **`SHA256SUMS.txt`** | Checksum verification | SHA-256 hashes for the installer, portable, and extension release assets. |

---

## Windows SmartScreen & SHA-256 Verification

Zing is an unsigned open-source indie build, so Windows SmartScreen may warn on first launch. To verify your file before running it:

```powershell
Get-FileHash .\Zing_1.1.0_x64-setup.exe -Algorithm SHA256
```

Match the output against `SHA256SUMS.txt`. If SmartScreen appears, click **More info** -> **Run anyway**.

---

## Browser Extension & Media Tools Setup

- **Browser Extension**: Load the Chrome/Edge/Brave or Firefox extension, then open Zing -> **Settings** -> **General** -> **Browser Integration (Native Messaging)** and click **Install**. Full step-by-step instructions are in the [README Browser Extension Setup section](../README.md#browser-extension--native-messaging).
- **YouTube / HLS / DASH Support**: Stripped LGPL **FFmpeg 9.1** and **QuickJS-NG** (`qjs.exe`) come bundled. On first launch, click **Install Missing** on the top banner (or open **Settings -> General -> Media Tools**) to download SHA-256-verified **`yt-dlp.exe`** (~23 MB).

---

## License & Third-Party Attribution

This software uses code of FFmpeg licensed under the LGPLv2.1, and its source can be downloaded from the [Zing v1.1.0 Release assets](https://github.com/dxniyvl/Zing/releases/tag/v1.1.0) (`ffmpeg-9.1.tar.xz` and `lame-3.100.tar.gz`) or upstream ([ffmpeg-9.1.tar.xz](https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz) / [ffmpeg.org](https://ffmpeg.org)).

- **Zing**: [MIT License](../LICENSE)
- **FFmpeg 9.1 (stripped shared build + LGPL `libmp3lame`)**: Licensed under **GNU LGPL v2.1+** — matching source tarballs (`ffmpeg-9.1.tar.xz`, `lame-3.100.tar.gz`), `COPYING.LGPLv2.1`, `COPYING`, `NOTICE.txt`, and `MEDIA_TOOLS_SHA256SUMS.txt` are published alongside this release at [github.com/dxniyvl/Zing/releases/tag/v1.1.0](https://github.com/dxniyvl/Zing/releases/tag/v1.1.0).
- **QuickJS-NG (`qjs.exe`)**: Licensed under the **MIT License** ([github.com/quickjs-ng/quickjs](https://github.com/quickjs-ng/quickjs)).
- **yt-dlp** (downloaded on demand): Released into the public domain (**The Unlicense**).

</details>

---

<details>
<summary>Previous Release: Zing v1.0.1</summary>

# Zing v1.0.1

Auto-update support, major memory and resource optimizations, security hardening, and reliability fixes for **Zing** (Windows 10/11 x64).

## What's New in v1.0.1

### Built-in Auto-Update
- **Lightweight one-time launch check**: Checks `github.com/dxniyvl/Zing` once per launch via redirect inspection (no GitHub REST API rate limits, zero background polling, cached across close-to-tray reopen cycles).
- **Non-intrusive update banner & Settings check**: Displays a compact banner with **Update Now**, **Release Notes**, and **Later**, plus a manual **Check for Updates** control in **Settings → About**.
- **SHA-256 verified upgrades**: Streams `Zing_*_x64-setup.exe`, verifies its SHA-256 digest against `SHA256SUMS.txt`, launches the NSIS installer, and exits gracefully (portable builds open the GitHub Release page directly).

### Memory & Resource Optimization
- **Close-to-tray WebView2 reclaim & deferred `--background` launch**: Closing to tray destroys the main WebView2 renderer while keeping the Rust engine and tray icon alive (preserving UI state and queuing dropped/clipboard actions for reopen); `--background` autostart launches with zero WebView2 renderers until opened.
- **Lightweight vanilla Drop Basket**: Rebuilt the floating Drop Basket in vanilla TypeScript/CSS (~8.2 KB JS, no React/Motion) and lazily creates/destroys its WebView2 window only while enabled.
- **WebView2 hardening & minimize suspension**: Unified browser flags across windows, hardened WebView2 settings (DevTools disabled in release, autofill/SmartScreen/background networking off), and wired `ICoreWebView2_19` Low-Memory mode plus `TrySuspend`/`Resume` when minimized.
- **Visibility-gated pull telemetry & animation gating**: Replaced high-frequency push `Channel::send` telemetry with visibility-gated pull polling (10–16.7 Hz visible, 4 Hz Drop Basket, 0 Hz idle/hidden) while preserving 60–144 fps `rAF` smoothing, pruned completed items from the telemetry store, hoisted shimmer canvas gradients, and paused CSS/canvas animations while hidden.
- **Rust engine bounds**: Bounded Tokio worker/blocking thread pools, right-sized SQLite page caches with idle `PRAGMA shrink_memory` trimming, tuned HTTP/2 initial windows and LRU-4 HTTP client caches, switched `yt-dlp` manifest parsing to typed deserialization, and capped HLS/DASH init map buffers at 16 MiB.

## What's Fixed in v1.0.1

### Security & Privacy
- **Strict IPC & Native Messaging allowlists**: Separated in-process desktop UI RPCs from Named Pipe / browser extension (`zing-nmh.exe`) RPCs, hardcoded client identities in `zing-nmh`, blocked `Overwrite` and arbitrary `save_dir_override` from external clients, and redacted proxy passwords from `settings.get`.
- **Confinement & path hardening**: Enforced canonicalized `scratch_dir` confinement with per-run nonce tags on `yt-dlp` output handoff, strict `StateDb` ID resolution for `open_downloaded_file` / `reveal_in_explorer` (with Win32 `SHOpenFolderAndSelectItems` and UNC rejection), and Rust-owned file dialogs for batch import/export.
- **Network & SSRF protection**: Added DNS-aware SSRF guards (blocking loopback, RFC 1918, link-local, and CGNAT) across Site Grabber, HLS/DASH manifests, and redirects; enforced HTTPS-only host-pinned downloads for managed media tools; stripped sensitive headers across cross-origin redirects; and pinned FTP `PASV`/`Active` data channels to the control peer IP.
- **Browser extension hardening**: Switched the floating media pill to a closed Shadow DOM with `ev.isTrusted` checks, scoped `runtime.onMessage` handlers, enabled Chromium `incognito: "split"`, failed closed on Incognito cookie lookup, filtered non-HTTP(S)/FTP schemes in context menus, and added `pageshow` bfcache recovery.
- **Secret & credential hygiene**: Encrypted fallback proxies with DPAPI, zeroized transient secret buffers and `zing-nmh` frame buffers, moved authenticated `yt-dlp` proxies out of process argv, redacted `Referer` queries/userinfo in the Inspector, and added startup cleanup for stale temp cookie files.

### Core Engine, Media & Reliability
- **Transfer & resume integrity**: Hardened 64-byte canary verification across mirror changes, prevented bandwidth drain when servers ignore `Range` end bounds, fixed `max_connections` live-reduction races, prevented zero-byte chunks from resetting retries, and added ±20% jitter to retry backoff.
- **HLS, DASH, Remote ZIP & Site Grabber bounds**: Added global segment caps and checked arithmetic in DASH/HLS parsers, ZIP-bomb size/ratio caps and dangling symlink/reserved-name checks in Remote ZIP Preview, and default per-file/total crawl caps in Site Grabber.
- **Power & scheduler safety**: Ensured post-queue Sleep/Hibernate/Shutdown actions never fire after manual pauses, qualified `shutdown.exe` / `netsh.exe` via `%SystemRoot%\System32\`, and synchronized active task queue moves.
- **Named Pipe & CLI resilience**: Replaced upfront 16 MiB frame allocation with incremental reading, added transient `accept()` recovery, fixed `zing --help` / `--version` exit codes and non-zero exit on failed downloads, and enforced a single combined `--timeout` deadline for `/d` + `/s`.

### Desktop UI & Windows Packaging
- **UI fixes**: Fixed progress bar registration after probing, guarded global hotkeys inside modals/buttons, sorted Speed/ETA columns using live telemetry, reverted accent preview on Settings Cancel without clobbering external edits on Save, added Escape dismissal on ContextMenu, and capped dropped `.txt`/`.ef2` file sizes.
- **Installer & uninstaller polish**: Added NSIS uninstaller hooks to stop `zing-nmh.exe` and clean Native Messaging registry entries, plus cross-manifest version parity and stray-DLL checks in `package-windows.ps1`.

---

## Which File Should I Download?

| File | Recommended For | Notes |
| :--- | :--- | :--- |
| **`Zing_1.0.1_x64-setup.exe`** | **Most users (Recommended)** | Per-user NSIS installer. No admin prompt needed; includes Start Menu shortcut and uninstaller. |
| **`Zing_1.0.1_x64_en-US.msi`** | **Enterprise / silent installs** | Standard Windows Installer (`.msi`) package. |
| **`Zing-v1.0.1-windows-x64-portable.zip`** | **Portable / USB usage** | Unzip and run `zing-desktop.exe`. Stores `state.db`, credentials, and logs in `.\data\` via `portable.marker`. |
| **`Zing-Extension-v1.0.1-chrome.zip`** | Chrome / Edge / Brave | Standalone unpacked MV3 extension archive (also included inside all desktop packages under `extension\`). |
| **`Zing-Extension-v1.0.1-firefox.xpi`** | Firefox 140+ | Standalone Firefox WebExtension package (also included inside all desktop packages under `extension\`). |
| **`SHA256SUMS.txt`** | Checksum verification | SHA-256 hashes for every release asset above. |

---

## Windows SmartScreen & SHA-256 Verification

Zing is an unsigned open-source indie build, so Windows SmartScreen may warn on first launch. To verify your file before running it:

```powershell
Get-FileHash .\Zing_1.0.1_x64-setup.exe -Algorithm SHA256
```

Match the output against `SHA256SUMS.txt`. If SmartScreen appears, click **More info** -> **Run anyway**.

---

## Browser Extension & Media Tools Setup

- **Browser Extension**: Load the Chrome/Edge/Brave or Firefox extension, then open Zing -> **Settings** -> **General** -> **Browser Integration (Native Messaging)** and click **Install**. Full step-by-step instructions (including troubleshooting Extension ID mismatches) are in the [README Browser Extension Setup section](../README.md#browser-extension--native-messaging).
- **YouTube / HLS / DASH Support**: On first launch, click **Install Missing** on the top banner (or open **Settings -> General -> Media Tools**) to download SHA-256-verified `yt-dlp`, LGPL `ffmpeg`, and `deno` automatically.

</details>
