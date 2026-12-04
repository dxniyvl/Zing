<div align="center">

<img src="docs/assets/hero-banner.gif" alt="Zing Download Manager — Native Windows download manager" width="100%" />

# Zing Download Manager

**A fast, modern, open-source Windows download manager engineered in Rust, Tauri v2, and SQLite.**

[![Latest Release][release-badge]][release-url]
[![Windows 10/11 x64][platform-badge]][release-url]
[![License: MIT][license-badge]][license-url]

[Download](#download) &nbsp;&middot;&nbsp;
[Features](#features) &nbsp;&middot;&nbsp;
[Compare](#how-zing-compares) &nbsp;&middot;&nbsp;
[Under the Hood](#under-the-hood-backend-optimizations) &nbsp;&middot;&nbsp;
[Themes &amp; UI](#interface--themes) &nbsp;&middot;&nbsp;
[Media Tools](#media-tools-bundled-ffmpeg--quickjs-ng--on-demand-yt-dlp) &nbsp;&middot;&nbsp;
[Browser Extension](#browser-extension--native-messaging) &nbsp;&middot;&nbsp;
[Quick Guide](#how-to-use) &nbsp;&middot;&nbsp;
[Build](#building-from-source)

<br />

### Download

<a href="https://github.com/dxniyvl/Zing/releases/latest/download/Zing_1.2.11_x64-setup.exe"><img src="https://img.shields.io/badge/Download_Installer-.exe-6366F1?style=for-the-badge&labelColor=18181B" alt="Download Zing Installer (.exe)" height="38" /></a>&nbsp;&nbsp;<a href="https://github.com/dxniyvl/Zing/releases/latest/download/Zing_1.2.11_x64_en-US.msi"><img src="https://img.shields.io/badge/Download_MSI-.msi-3F3F46?style=for-the-badge&labelColor=18181B" alt="Download Zing MSI Installer (.msi)" height="38" /></a>&nbsp;&nbsp;<a href="https://github.com/dxniyvl/Zing/releases/latest/download/Zing-v1.2.11-windows-x64-portable.zip"><img src="https://img.shields.io/badge/Download_Portable-.zip-3F3F46?style=for-the-badge&labelColor=18181B" alt="Download Zing Portable (.zip)" height="38" /></a>

<br />

<sub>Windows 10 / 11 (64-bit) &nbsp;&middot;&nbsp; ~40-50 MB full disk footprint &nbsp;&middot;&nbsp; Browser extensions &amp; <code>SHA256SUMS.txt</code> on the <a href="https://github.com/dxniyvl/Zing/releases/latest">Latest Release</a> page.</sub>

</div>

---

## Features

- **Tiny ~40–50 MB full disk footprint:** Cross-compiled and stripped **FFmpeg** down from ~200 MB to **~4.8 MB** (keeping lossless muxing, MP3/M4A extraction, and subtitles) paired with **QuickJS-NG** (`~1.8 MB`) and on-demand `yt-dlp` (`~23 MB`).
- **Zero-merge 32-connection engine:** Writes directly to offsets in sparse `.zingpart` files via Windows `FILE_FLAG_OVERLAPPED` I/O and `256 KiB` write slabs—eliminating 99% merge stalls and 2&times; disk spikes.
- **Dynamic work-stealing & dual HTTP stack:** Uses dedicated HTTP/1.1 connections per segment plus a 60s DNS cache and automatically bisects stalled (`>= 2 s`) ranges on `4 KiB` boundaries so slow TCP tails never bottleneck downloads.
- **Crash-safe resume & expired-link refresh:** Checkpoints segment offsets to SQLite WAL every second, validates `If-Range` / `ETag`, and recovers expired `401`/`403`/`410` links with a mandatory 64-byte canary integrity check.
- **Integrated BitTorrent & Magnet client:** Statically linked `librqbit` v9.1 (`rust-tls`, lazy startup with zero idle overhead) with selective file picking, DHT/PEX/UPnP, sequential mode, live piece/peer inspector, seeding policies, and `.torrent`/`magnet:` associations.
- **Download YouTube, Instagram, HLS & DASH videos:** Save 4K/1080p60 streams, Instagram Reels/Posts/Stories, playlists, subtitles, or MP3/M4A audio via the in-page **Floating Video Pill** or **Add URL**, with AES-128 HLS decryption and explicit DRM detection.
- **Full FTP/FTPS & proxy failover:** Implicit/Explicit FTPS (`AUTH TLS` over `rustls`), Passive/Active modes, HTTP/HTTPS/SOCKS4/SOCKS5/System proxy support with backup proxy failover, and Basic/Digest (`MD5`/`SHA-256`) auth.
- **Automatic browser capture (`< 5 ms`):** Chrome, Edge, Brave, and Firefox extensions hand off cookies and headers over `zing-nmh.exe`, silently wake Zing in `--background` when closed, and keep Incognito sessions strictly in RAM.
- **Preview remote ZIP / ZIP64 archives:** Inspect files inside remote `.zip` archives over HTTP Range requests (`< 5%` fetched) and extract only selected entries with Zip-Slip and CRC-32 protection.
- **Smart queues, scheduler & power actions:** Run custom queues with concurrency caps, daily/overnight DST-safe windows, and automatic Exit, Sleep, Hibernate, Shutdown, or Disable Network (with a cancellable 30s countdown).
- **Batch wildcards, Site Grabber & periodic sync:** Expand `[001..050]` and `[a..z]` templates, import/export `.txt` & IDM `.ef2` lists, mirror websites offline (`robots.txt`-polite), and track URLs on Hourly/Daily/Weekly `ETag` checks.
- **Drop Basket, Clipboard Watcher, AV scan & CLI:** Always-on-top `~8.2 KB` Drop Basket, zero-idle `GetClipboardSequenceNumber()` URL watcher, DPAPI credential vault, Windows Defender/checksum verification, SHA-256 auto-updater, and full `idmctl` CLI (`/d /p /f /n /q /s /a`).

<br />

<div align="center">
  <img src="docs/assets/showcase-floating-tools.gif" alt="Floating Video Pill for YouTube and Always-on-Top Floating Drop Basket" width="100%" />
  <br />
  <sub><b>Floating Video Pill</b> for YouTube &amp; web streams &nbsp;&middot;&nbsp; <b>Floating Drop Basket</b> with live speed</sub>
</div>

<br />

### Live Multi-Segment Download Inspector

<div align="center">
  <img src="docs/assets/showcase-inspector.gif" alt="Zing live 8-segment download inspector with zero-merge I/O" width="100%" />
  <br />
  <sub><b>Live 32-Segment Inspector</b> with HiDPI canvas visualization, speed sparkline, and zero-merge overlapped I/O</sub>
</div>

<br />

### Integrated BitTorrent & Magnet Client

<div align="center">
  <img src="docs/assets/showcase-torrent.gif" alt="Zing BitTorrent file selector and live piece map inspector" width="100%" />
  <br />
  <sub><b>Selective File Picker</b>, configurable seeding rules, and live <b>Pieces / Peers / Trackers</b> inspector</sub>
</div>

<br />

### Remote ZIP64 Preview, Queues & Automation

<div align="center">
  <img src="docs/assets/showcase-power-tools.gif" alt="Zing Remote ZIP64 Preview and Queues and Smart Scheduler" width="100%" />
  <br />
  <sub><b>Remote ZIP64 Preview</b> (<code>&lt; 5%</code> fetched) &nbsp;&middot;&nbsp; <b>Queues &amp; Smart Scheduler</b> with daily windows &amp; power actions</sub>
</div>

---

## How Zing Compares

### Feature & Stack Comparison

| | **Zing** | **IDM** | **FDM** | **JDownloader 2** |
| :--- | :---: | :---: | :---: | :---: |
| **License & Cost** | **MIT (Free & Open Source)** | Paid (Closed) | Free (Closed) | Free (Adware installer) |
| **Tech Stack** | **Rust + Tauri v2 + WebView2** | Legacy Win32 C++ | C++ / Qt | Heavy Java JVM |
| **Disk Footprint (Full Media Setup)** | **~40 MB** *(incl. FFmpeg, QuickJS, yt-dlp)* | ~30 MB *(no BitTorrent)* | ~100+ MB | ~250+ MB *(JVM + plugins)* |
| **Windows UI & Scaling** | **Win11 Mica/Acrylic, Win10 Solid, 80%–150% Zoom, RTL** | Legacy Win32 | Modern Qt | Legacy Java Swing |
| **Multi-Threaded Engine** | **Up to 32 (Zero-Merge Overlapped I/O + Work Stealing)** | Up to 32 *(merges temp files)* | Yes | Yes |
| **BitTorrent & Magnet** | **Built-in (`librqbit` v9.1, DHT/PEX, Selective Files)** | No | Yes | No |
| **YouTube / HLS / DASH** | **Built-in (`yt-dlp` + QuickJS-NG + Stripped FFmpeg)** | Built-in | Limited / Add-on | Built-in |
| **Remote ZIP / ZIP64 Preview** | **Yes (HTTP Range, `< 5%` fetched)** | Yes | No | No |
| **Site Grabber & Periodic Sync** | **Built-in (Offline Mirror + `ETag` Sync)** | Built-in | No | Link crawler |
| **CLI & Automation** | **Full IDM Flags (`/d /p /f /n /q /s /a`) + Subcommands** | Basic `/d /p /f` flags | No | Headless MyJD |
| **Incognito & Secret Protection** | **RAM-Only Ephemeral Sessions + Windows DPAPI Vault** | History persisted | Basic | Plaintext config |

### Engineering Comparison: Traditional Managers vs. Zing

| Subsystem | Traditional Download Managers | How Zing Optimizes It |
| :--- | :--- | :--- |
| **File Assembly** | Writes `N` separate temp files and copies/concatenates them at 100%, freezing UI and requiring **2&times; disk space**. | Writes directly to byte offsets in one sparse `.zingpart` file using **Win32 `FILE_FLAG_OVERLAPPED` + `256 KiB` write slabs**. Completion is a single atomic rename. |
| **Slow Tail Connections** | Static byte ranges leave fast workers idle waiting for one slow TCP socket to finish the last chunk. | **Dynamic Work-Stealing Bisection** splits the slowest or stalled (`>= 2 s`) active segment (`> 512 KiB`) on `4 KiB` boundaries so fast workers finish the tail. |
| **HTTP Transport** | Single shared HTTP/2 connection (head-of-line stalling) or uncached DNS per connection. | **Dual HTTP Clients**: `http1_only` bulk client gives each worker an independent TCP pipe; HTTP/2 (`4 MiB`/`16 MiB` adaptive windows) handles probes; **60s process-wide DNS cache** eliminates repeated `getaddrinfo` stalls. |
| **UI & Progress Updates** | Pushes per-chunk UI messages or re-renders full tables on every network read. | Workers only increment `AtomicU64` counters. `TelemetryController` coalesces deltas (`0–16.7 Hz` adaptive polling) while **`requestAnimationFrame` + HiDPI `<canvas>`** animate smoothly at 60–144 fps with zero React frame re-renders. |
| **Idle & Tray Footprint** | Keeps full GUI/JVM heap resident in memory while minimized to the system tray. | Closing to tray **destroys** the main WebView2 renderer, minimizing invokes **`TrySuspend()` + Low-Memory mode**, SQLite runs **`PRAGMA shrink_memory`**, and the Drop Basket uses a **~8.2 KB** vanilla JS/CSS window destroyed when hidden. |
| **Media Runtime Size** | Bundles full ~200 MB FFmpeg builds and ~100 MB JS runtimes like Deno. | Cross-compiled **stripped LGPL FFmpeg 9.1 (~4.8 MB)** + **QuickJS-NG (`qjs.exe`, ~1.8 MB)** bundled out of the box, with on-demand SHA-256-verified `yt-dlp`. |

<br />

<div align="center">
  <img src="docs/assets/showcase-engine.gif" alt="Zing zero-merge overlapped I/O vs traditional temp-chunk merging" width="100%" />
  <br />
  <sub><b>Zero-Merge Architecture</b>: overlapped sparse writes, dynamic work-stealing, 0 Hz idle telemetry &amp; WebView2 memory reclaim</sub>
</div>

---

## Under the Hood: Backend Optimizations

<details>
<summary><b>Deep Dive: Performance, Memory, Concurrency &amp; Security Optimizations in Zing</b></summary>
<br />

1. **Zero-Lock Hot Path & `mimalloc` Memory Allocator**
   - Uses `mimalloc` (`MiMalloc`) as the process-wide Rust allocator to eliminate multi-threaded heap contention across concurrent HTTP, BitTorrent, and Tokio tasks.
   - Release builds compile with `opt-level = "s"`, `lto = "fat"`, `codegen-units = 1`, `panic = "abort"`, and stripped symbols—while `zing-nmh.exe` and `idmctl.exe` build with `opt-level = "z"` for tiny footprints and `< 5 ms` browser cold starts.
   - Tokio runtime is tuned (`worker_threads = min(4, cores)`, `max_blocking_threads = 64`, `1 MiB` thread stacks, `15 s` keep-alive) to avoid excessive thread stacks on high-core CPUs while overlapping disk I/O across concurrent 32-segment downloads.

2. **Overlapped Sparse Disk I/O & Corruption Guards**
   - Opens `.zingpart` with `FILE_FLAG_OVERLAPPED` and thread-local `OVERLAPPED` handles/events so parallel segment workers never contend on the Windows synchronous file handle lock.
   - Buffers incoming chunks in `256 KiB` slabs before writing, sets `FSCTL_SET_SPARSE` on NTFS/ReFS (with an `exFAT` `64 MiB` `set_len` guard), checks free disk space upfront, and automatically translates deep paths (`>= 240` UTF-16 code units) to `\\?\` extended paths.
   - On resume, `validate_persisted_segments` verifies contiguous, non-overlapping segment coverage against the actual `.zingpart` length on disk so truncated temp files never cause silent zero-filled corruption.

3. **Dedicated SQLite WAL Actor & Read Pool**
   - All writes serialize through a single dedicated OS thread (`zing-sqlite-writer`, bounded `256`-item semaphore) in WAL mode (`synchronous = NORMAL`, `journal_size_limit = 8 MiB`, `mmap_size = 0`, `auto_vacuum = INCREMENTAL`, `cache_size = -2000`), paired with a separate `SQLITE_OPEN_READ_ONLY` connection pool—Tokio async tasks never stall on SQLite locks.
   - Segment progress checkpoints in batched transactions every `1000 ms` (and immediately on pause/shutdown), bounding crash re-download loss to `< 1 s` while pruning WAL cleanly (`PRAGMA wal_checkpoint(TRUNCATE); PRAGMA optimize;`) on exit.

4. **Adaptive WebView2 Lifecycle & Memory Reclaim**
   - **Close-to-Tray Renderer Reclaim:** Destroys the `main` WebView2 instance while keeping `zing-core` and the tray active; `MainEventGate` buffers up to 64 clipboard, Drop Basket, and deep-link events until reopen.
   - **Minimize Suspension:** Sets `COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW` and calls `ICoreWebView2_3::TrySuspend()` so CPU drops to `0%` and Chromium trims renderer heaps.
   - **Hardened WebView2 Flags:** Disables spare renderers, autofill, password autosave, SmartScreen/background networking, component updates, and release DevTools across a single shared `EBWebView` environment.
   - **Lazy `TorrentRuntime`:** Zero DHT sockets, UPnP discovery, or fastresume scans ever start unless you open or add a `.torrent` / `magnet:`.

5. **Security, Sandboxing & Secret Hygiene**
   - **Session & IPC Isolation:** Enforces a single engine instance per Windows user via `Local\Zing.Instance.<UserSID>` and an ACL-locked Named Pipe (`PIPE_REJECT_REMOTE_CLIENTS`, User SID + `SYSTEM` DACL) that verifies peer executable paths (`GetNamedPipeClientProcessId`) and enforces strict RPC allowlists for `zing-nmh.exe`.
   - **Network & SSRF Hardening:** DNS-aware SSRF filtering blocks loopback, RFC 1918, link-local, and CGNAT IPs across Site Grabber, HLS/DASH manifests, and redirects; strips sensitive headers (`Authorization`, `Cookie`, `X-API-Key`) on cross-origin redirects; pins FTP data sockets to the control peer IP; and fails closed on non-SOCKS5 proxies for BitTorrent.
   - **DPAPI & Zeroized Secrets:** Site/proxy credentials, cookies, and fallback proxy passwords are encrypted via Windows DPAPI (`CryptProtectData`), transient secret/NMH frame buffers use `zeroize`, `yt-dlp` Netscape cookie files use RAII zero-overwrite deletion, and subprocesses (`ffmpeg`, `ffprobe`, `yt-dlp`, AV) run inside Windows **Job Objects** (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `CREATE_NO_WINDOW`) with zero orphan processes.

</details>

---

## Interface & Themes

Switch between **Dark**, **Light**, and **Follow System** modes, pick native Windows 11 **Mica**, **Acrylic**, or **Solid (Fast)** materials (automatically falling back to crisp **Solid** on Windows 10 and Battery Saver), tune **Interface Scale (`80%–150%`)** via native WebView2 zoom in **Settings -> Appearance**, customize accents with curated swatches or any hex color, and switch between **English**, **Spanish**, **French**, and **Urdu (RTL)**.

<div align="center">
  <img src="docs/assets/showcase-themes.gif" alt="Zing Dark Mica, Light Mica, window materials, and custom accent swatches" width="100%" />
  <br />
  <sub><b>Dark &amp; Light Mica Themes</b> with native DWM materials and custom accent swatches</sub>
</div>

---

## Installation (Windows 10/11 x64)

Grab the latest build from the **[GitHub Releases page][release-url]**. Every desktop package includes `zing-desktop.exe`, CLI tools (`zing.exe`, `idmctl.exe`), the Native Messaging Host (`zing-nmh.exe`), bundled `tools\` (stripped FFmpeg + QuickJS-NG), and the Chrome/Firefox extensions (`extension\`).

| Package | File | Best For | Notes |
| :--- | :--- | :--- | :--- |
| **NSIS Setup** *(Recommended)* | `Zing_1.2.11_x64-setup.exe` | Most users | Fast per-user install (no admin prompt), Start Menu shortcut, clean uninstaller, supports in-app auto-updates. |
| **MSI Installer** | `Zing_1.2.11_x64_en-US.msi` | Enterprise / silent installs | Standard Windows Installer package with Add/Remove Programs support. |
| **Portable ZIP** | `Zing-v1.2.11-windows-x64-portable.zip` | USB / zero-install use | Extract and run `zing-desktop.exe`. Ships with `portable.marker` so `state.db`, credentials, torrents, and logs stay in `.\data\`. |

> [!NOTE]
> **Windows SmartScreen & Checksum Verification**
> Zing is an unsigned open-source indie release, so Windows SmartScreen may show a "Windows protected your PC" prompt on first launch. Verify your file against `SHA256SUMS.txt` from the release page in PowerShell:
> ```powershell
> Get-FileHash .\Zing_1.2.11_x64-setup.exe -Algorithm SHA256
> ```
> After confirming the hash matches, click **More info** -> **Run anyway**.

---

## Media Tools (Bundled FFmpeg & QuickJS-NG + On-Demand `yt-dlp`)

Zing ships ready for HLS/DASH remuxing and YouTube JavaScript challenge solving out of the box, while keeping `yt-dlp` updated independently on demand:

- **Bundled in Installer & Portable ZIP (`<install_dir>\tools\`):**
  - Stripped LGPL **FFmpeg 9.1** (`~4.8 MB` on disk, trimmed down from `~200 MB` upstream builds: `tools\ffmpeg.exe`, `ffprobe.exe`, LGPL `*.dll`, `COPYING.LGPLv2.1`, `COPYING`, `NOTICE.txt`) for lossless HLS/DASH muxing, audio extraction, subtitle embedding, and probing.
  - **QuickJS-NG** (`tools\qjs.exe`, `~1.8 MB`) passed via `--js-runtimes quickjs:<path>` for fast, lightweight YouTube challenge solving.
- **Downloaded on Demand (`%LOCALAPPDATA%\Zing\bin\`):**
  - On first launch, if `yt-dlp.exe` (`~23 MB`) is not yet installed, Zing shows a compact banner with **Install Missing** and **Later**. One click locks the official release tag, verifies `SHA2-256SUMS`, smoke-tests, and installs `yt-dlp.exe` atomically—keeping the entire setup including `yt-dlp` and stripped FFmpeg around **60–70 MB** total on disk.
- **Updates & Overrides:** Open **Settings -> General -> Media Tools** to inspect versions and sources (`Custom`, `Managed`, `Bundled`, `System PATH`), update tools via `MEDIA_TOOLS_SHA256SUMS.txt` / `SHA2-256SUMS`, or set custom paths.
- **Lookup Order:**
  - `ffmpeg` / `ffprobe` / `qjs.exe`: Custom Path Override -> `%LOCALAPPDATA%\Zing\bin\` (Managed) -> `<install_dir>\tools\` (Bundled) -> System `PATH`
  - `yt-dlp.exe`: Custom Path Override -> `%LOCALAPPDATA%\Zing\bin\` (Managed) -> System `PATH` (e.g., `winget install yt-dlp.yt-dlp`)

---

## Browser Extension & Native Messaging

Extension packages are included both on the [Releases page][release-url] (`Zing-Extension-v1.2.11-chrome.zip`, `Zing-Extension-v1.2.11-firefox.xpi`) and inside the `extension\` folder of your Zing install or portable directory.

### 1. Load the Extension

- **Chrome / Edge / Brave (Manifest V3):**
  1. Extract `Zing-Extension-v1.2.11-chrome.zip` to a permanent folder (or use `extension\chrome` inside your Zing folder).
  2. Open `chrome://extensions` (or `edge://extensions` / `brave://extensions`) and enable **Developer mode**.
  3. Click **Load unpacked** and select the folder containing `manifest.json`.
  4. The manifest embeds a fixed public key, so Chromium browsers automatically assign the canonical ID `flenmfgcogbmkpkofogapodpcohdbjhf`.

- **Firefox (140+):**
  - **Signed `.xpi` (permanent):** Open `about:addons`, click the gear icon -> **Install Add-on From File...**, and select `Zing-Extension-v1.2.11-firefox.xpi` (or `extension\zing-extension-firefox.xpi`).
  - **Unsigned testing (temporary):** Extract `Zing-Extension-v1.2.11-firefox.xpi` (or `extension\zing-extension-firefox.xpi`) to a temporary folder, open `about:debugging#/runtime/this-firefox`, click **Load Temporary Add-on...**, and pick `manifest.json`.

### 2. Connect Native Messaging in Zing

1. Open Zing and click **Settings** in the toolbar.
2. Go to **General -> Browser Integration (Native Messaging)** and click **Install**.
3. Zing writes the manifests and per-user `HKCU` registry entries (`com.zing.nmh`) for Chrome, Edge, Brave, and Firefox and shows green checkmarks for each browser.
4. Click the Zing icon in your browser toolbar. The status dot turns **green** and shows `Connected · v1.2.11` (or `Connected · N active`), synced to your desktop theme and accent color.

<details>
  <summary>Troubleshooting: Extension shows "Desktop offline (install host)"</summary>
  <br />
  <ul>
    <li>Make sure Zing is installed properly and <code>zing-nmh.exe</code> is present next to <code>zing-desktop.exe</code> or in <code>bin\zing-nmh.exe</code> (when Zing is closed, <code>zing-nmh.exe</code> automatically wakes <code>zing-desktop.exe --background</code>).</li>
    <li>On Chrome/Edge/Brave, check the 32-character Extension ID on <code>chrome://extensions</code>. If it differs from <code>flenmfgcogbmkpkofogapodpcohdbjhf</code>, paste your ID into <b>Chromium Extension IDs (optional, comma-separated)</b> under <b>Settings -&gt; General -&gt; Browser Integration (Native Messaging)</b>, click <b>Install</b> again, and reload the extension.</li>
  </ul>
</details>

---

## How to Use

| Feature | How to Access |
| :--- | :--- |
| **Browser Capture & Video Pill** | Click any download link to hand it off automatically (use the popup to toggle **Capture Downloads**, **Capture on this site**, **Floating Video Pill**, **Torrents & Magnets**, **Intercepted Extensions**, **Hold to Bypass**, or **Scan Page Links**). On video pages, click the in-page **Download video** pill to pick a quality or **Audio Only (M4A / MP3)**. Right-click menus: **Download with Zing** and **Download all links with Zing**. |
| **Add URL & Playlists** | Click **Add URL** (`Ctrl+N`) and paste any direct file, `.m3u8`/`.mpd`, or YouTube video/playlist URL to pick **Format / Container**, **Video Quality**, **Audio Track**, **Embed Subtitles**, or playlist items, then click **Start Download** or **Download Later**. |
| **Torrents & Magnets** | Drag or open a `.torrent` file or `magnet:` URI to preview files, select individual entries, pick seeding policies (`1.0x` ratio, timed, unlimited, or stop on finish), and inspect live piece maps, peers, trackers, and limits. |
| **Refresh Expired Links** | Right-click a `401`/`403`/`410` download -> **Refresh Download Address** -> **Arm Browser Refresh** (or paste a fresh URL and click **Update & Resume**). |
| **Floating Drop Basket** | Toggle from the titlebar **Toggle Floating Drop Basket** icon, **Settings -> General -> Show Floating Drop Basket**, or the System Tray. Drag URLs, `.txt`, `.ef2`, or `.torrent` files onto it; double-click to open Zing; right-click for **Open Zing**, **Paste URL**, **Pause All**, or **Hide Basket**. |
| **Queues & Scheduler** | Click **Scheduler** (or `+` next to **Queues** in the sidebar) to set **Max Concurrent**, **Max Retries**, **Queue Speed Cap (KB/s)**, **Enable Scheduled Window** (**Daily Start** / **Daily Stop** / **Active Days**), and **On Queue Complete** actions. |
| **Batch Wildcards & `.ef2`** | Click **Batch** to expand patterns like `img_[001..050].jpg`, `[01..10:2]`, or `[a..z]` via **Expand Preview**, or use **Import .txt / .ef2** and **Export .ef2**. |
| **Remote ZIP Preview** | Paste a `.zip` URL into **Add URL** and click **Preview ZIP Contents**, or right-click a ZIP download -> **ZIP Preview** -> **Extract Selected**. |
| **Site Grabber & Periodic Sync** | Click **Grabber** to run the 4-step **Site Grabber Wizard** (5 templates including offline HTML/CSS link rewriting). Use **Periodic URL Sync** (or right-click any download -> **Track for Periodic Sync**) for Hourly/Daily/Weekly `ETag` checks. |
| **Inspector & Shortcuts** | Double-click a row or press `Space` to open the **Segments / Pieces**, **Speed Limiter / Files**, **Completion Actions / Peers & Trackers**, and **Headers & Log / Limits & Seeding** tabs. Shortcuts: `Ctrl+N` Add, `Ctrl+F` Search, `Ctrl+A` Select All, `Space` Inspect, `Delete` Remove, `Escape` Close. |

### Command-Line Interface (`idmctl.exe` & `zing.exe`)

Both binaries live in `bin\` and support IDM slash flags plus modern options and subcommands:

```powershell
# Classic IDM slash flags (case-insensitive)
idmctl /d "https://example.com/archive.zip" /p "D:\Downloads" /f "archive.zip" /n /s

# Modern flags: 16 segments, 10 MB/s cap, wait for completion
idmctl --url "https://example.com/ubuntu.iso" --path "D:\ISOs" --segments 16 --limit 10M --category programs --wait

# Remote ZIP preview & queue management
idmctl zip-preview "https://example.com/release-bundle.zip"
idmctl list
idmctl pause <DOWNLOAD_UUID>
idmctl resume <DOWNLOAD_UUID>
idmctl remove <DOWNLOAD_UUID> --delete-file
```

<details>
  <summary>Full CLI Flags &amp; Subcommands Reference</summary>
  <br />

| Flag / Subcommand | Description |
| :--- | :--- |
| `/d <URL>`, `--url <URL>` | Download URL (HTTP/HTTPS/FTP/FTPS, `.torrent`, `magnet:`, or media URL) |
| `/p <DIR>`, `--path <DIR>` | Destination folder |
| `/f <NAME>`, `--filename <NAME>` | Destination filename |
| `/n`, `--silent` | Silent mode |
| `/q`, `--quit` | Quit after finishing download(s) |
| `/s`, `--start-queue` | Start the main queue |
| `/a`, `--add-only` | Add to queue without starting immediately |
| `--limit <RATE>` | Speed cap (`512K`, `2M`, `1.5MB`, `off`) |
| `-c`, `--segments <1-32>` | Parallel segment count |
| `--category <CAT>` | `compressed`, `documents`, `music`, `programs`, `video`, `general` |
| `--proxy <PROXY>` | `http://`, `https://`, `socks4://`, `socks5://`, `system`, `none` |
| `--ftp-mode <MODE>` | `passive` (default) or `active` |
| `--wait`, `--timeout <SECS>` | Wait for completion (optional timeout in seconds) |
| `--pipe <NAME>`, `--db <PATH>` | Override Named Pipe name or headless SQLite database path |
| `list`, `pause`, `resume`, `remove [--delete-file]`, `zip-preview`, `daemon` | Management and utility subcommands |

</details>

---

## Building from Source

**Prerequisites:** Windows 10 (19041+) or Windows 11 with WebView2 Runtime, Rust `1.88+` (MSVC toolchain via `rustup`), Node.js `22+`, and `pnpm 10+` (or `npm`).

```powershell
# Install workspace dependencies & run desktop app in dev mode
pnpm install
pnpm dev:desktop

# Run full Rust + TypeScript test suites and production bundle build
cargo test
pnpm test
pnpm build

# Stage prebuilt QuickJS-NG & stripped LGPL FFmpeg binaries in:
#   apps\desktop\src-tauri\resources\tools\{qjs.exe,ffmpeg.exe,ffprobe.exe,*.dll,COPYING.LGPLv2.1,COPYING,NOTICE.txt}
# Obtain matching verified builds from GitHub Releases or run `.github/workflows/build-media-tools-v1.1.yml`.

# Package NSIS (.exe), WiX (.msi), Portable (.zip), and browser extensions
# (`resources/tools/` is bundled into `tools/` in both installers and the Portable ZIP)
pnpm package:windows

# Or package Portable (.zip) only
pnpm package:portable
```

Deep-dive docs: [Architecture](docs/ARCHITECTURE.md) &middot; [IPC Protocol](docs/PROTOCOL.md) &middot; [Design System](docs/DESIGN_SYSTEM.md) &middot; [Feature Checklist](docs/FEATURE_CHECKLIST.md) &middot; [Release Notes](docs/RELEASE_NOTES.md) &middot; [Privacy Policy](PRIVACY.md)

---

## License & Third-Party Notices

Licensed under the [MIT License](LICENSE).

This software uses code of FFmpeg licensed under the LGPLv2.1, and its source can be downloaded from the [Zing Releases page][release-url] (`ffmpeg-9.1.tar.xz` and `lame-3.100.tar.gz`) or upstream ([ffmpeg-9.1.tar.xz](https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz) / [ffmpeg.org](https://ffmpeg.org)).

Zing bundles or downloads the following third-party components under their respective licenses (see also [`NOTICE.txt`](NOTICE.txt)):
- **FFmpeg 9.1 (stripped shared build)** (GNU LGPL v2.1+): Built strictly without `--enable-gpl` / `--enable-nonfree` (with LGPL `libmp3lame` for MP3 extraction). Matching FFmpeg and LAME source tarballs, build manifests, `COPYING.LGPLv2.1`, `COPYING`, `NOTICE.txt`, and `MEDIA_TOOLS_SHA256SUMS.txt` are published on the [Zing Releases page][release-url] ([ffmpeg.org](https://ffmpeg.org)).
- **QuickJS-NG (`qjs.exe`)** (MIT License): [github.com/quickjs-ng/quickjs](https://github.com/quickjs-ng/quickjs)
- **librqbit (`v9.1`)** (Apache-2.0 License): Statically linked with `rust-tls` (see [`NOTICE.txt`](NOTICE.txt))
- **yt-dlp** (The Unlicense, downloaded on demand by the user into `%LOCALAPPDATA%\Zing\bin\`): [github.com/yt-dlp/yt-dlp](https://github.com/yt-dlp/yt-dlp)

[release-badge]: https://img.shields.io/github/v/release/dxniyvl/Zing?style=flat&color=6366F1&labelColor=18181B
[release-url]: https://github.com/dxniyvl/Zing/releases/latest
[platform-badge]: https://img.shields.io/badge/Win_10%2F11-x64-0078D4?style=flat&labelColor=18181B
[license-badge]: https://img.shields.io/badge/License-MIT-22C55E?style=flat&labelColor=18181B
[license-url]: LICENSE
