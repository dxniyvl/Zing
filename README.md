# Zing

A fast, open-source Windows download manager built with Rust, Tauri v2, React 19, and SQLite WAL.

[![Latest Release][release-badge]][release-url]
[![License: MIT][license-badge]][license-url]
[![Platform: Windows 10/11 x64][platform-badge]][release-url]

[release-badge]: https://img.shields.io/github/v/release/dxniyvl/zing?style=flat-square
[release-url]: https://github.com/dxniyvl/zing/releases/latest
[license-badge]: https://img.shields.io/badge/license-MIT-blue?style=flat-square
[license-url]: LICENSE
[platform-badge]: https://img.shields.io/badge/platform-Windows%2010%2F11%20x64-0078D4?style=flat-square

---

## Screenshots

![Zing main window on Windows 11](docs/assets/hero-main-window.png)

| Multi-segment Download Inspector | Floating YouTube Video Pill | Floating Drop Basket |
| :---: | :---: | :---: |
| ![Active multi-segment inspector drawer](docs/assets/inspector-segments.png) | ![Shadow DOM floating video pill on YouTube](docs/assets/youtube-floating-pill.png) | ![Always-on-top Floating Drop Basket](docs/assets/drop-basket.png) |

---

## Key Features

- **Segmented HTTP/HTTPS/FTP Engine (`zing-core`)**: Downloads with 1 to 32 parallel connections and dynamic in-order work stealing (finished workers split the largest remaining active segment). Writes `256 KiB` slabs directly to final offsets inside NTFS sparse `.zingpart` files, so there is no end-of-download file concatenation stall and no 2x peak disk usage. Supports HTTP/HTTPS, Explicit and Implicit FTP/FTPS (`EPSV`/`PASV`/`PORT` and `REST` resume), HTTP/HTTPS/SOCKS4/SOCKS5 proxies with automatic failover and Windows system proxy auto-detection, Basic/Digest auth stored with Windows DPAPI, SHA-256/MD5 verification, and Windows Defender (`MpCmdRun.exe`) or custom antivirus scanning.
- **Crash-Safe SQLite WAL Resume**: Stores transfer state and segment byte offsets in bundled SQLite (`WAL` mode) with periodic batched checkpoints and immediate flush on pause or exit. Validates `If-Range` / `ETag` / `Last-Modified` on resume, recovers cleanly from power loss, and verifies a 64-byte canary before swapping expired links via **Refresh Download Address**.
- **Queues & Smart Scheduler**: Run multiple named queues (`Main Download Queue`, `Synchronization Queue`, and custom queues) with per-queue concurrency caps, retry limits, speed caps, daily/weekday start-stop windows, and post-queue actions (`Exit Zing`, `Sleep Windows`, `Hibernate`, `Shutdown Windows`) protected by a cancellable 30-second countdown banner.
- **Batch Wildcard Expander & `.ef2` Lists**: Expand numeric (`[001..050]`, `[01..10:2]`, `[10..01]`) and alphabetic (`[a..z]`, `[A..F:2]`) URL patterns with live preview, and import or export plain `.txt` lists and IDM-compatible `.ef2` files.
- **Remote ZIP / ZIP64 Preview**: Inspect files inside remote `.zip` and `> 4 GiB` ZIP64 archives over HTTP Range requests (`< 5%` of archive bytes fetched) and extract only the checked entries, with Zip-Slip and ZIP-bomb checks built in.
- **Site Grabber & Periodic Sync**: Multi-threaded website crawler with 5 wizard templates (*All images from website*, *All audio/video files*, *All documents/PDFs*, *Complete website for offline viewing*, *Custom rules*), `robots.txt` + `Crawl-delay` support, domain/depth/MIME/size filters, offline HTML/CSS link rewriting, and scheduled Hourly/Daily/Weekly conditional sync using `ETag` / `If-Modified-Since` / `HEAD`.
- **YouTube, HLS & DASH Video Grabber**: Native M3U8 (including AES-128 decryption) and DASH MPD parsers plus supervised `yt-dlp` integration for YouTube and 1,000+ sites, playlist selection, explicit DRM detection, and lossless `ffmpeg -c copy` remuxing or audio-only M4A/MP3 extraction. All media subprocesses run hidden (`CREATE_NO_WINDOW`) inside a Windows Job Object so no console windows flash and no orphan processes remain if Zing exits.
- **Browser Extension & Shadow DOM Video Pill**: Manifest V3 extension for Chrome/Edge/Brave and WebExtension for Firefox talking over `zing-nmh.exe` (`< 5 ms` cold start). Hands off cookies (including `HttpOnly` and Firefox Containers), keeps Incognito/Private sessions strictly in RAM, and injects a Shadow DOM **Download video** floating pill near active players.
- **IDM-Compatible CLI (`idmctl.exe` & `zing.exe`)**: Accepts classic IDM slash flags (`/d`, `/p`, `/f`, `/n`, `/q`, `/s`, `/a`) alongside modern flags (`--limit`, `--segments`, `--category`, `--proxy`, `--ftp-mode`, `--wait`) and subcommands (`list`, `pause`, `resume`, `remove`, `zip-preview`, `daemon`), handing off to the running desktop instance over a user-ACL Named Pipe or running headlessly when closed.
- **Windows 11 Mica UI, Drop Basket & Low Resource Footprint**: Frameless Tauri v2 shell using the system WebView2 runtime (no bundled Chromium copy), native Windows 11 DWM Mica + rounded corners (with Windows 10 Acrylic/Solid fallback), Dark/Light/System theme sync, custom accent hex picker, bundled `Inter Variable` + `JetBrains Mono Variable` (`tabular-nums`), virtualized list with 60-144 Hz `scaleX` progress bars, an always-on-top **Floating Drop Basket**, and adaptive telemetry that parks its timer at `0 Hz` when idle.

---

## Installation (Windows 10/11 x64)

Download the latest release from the [Releases page][release-url]. Every package includes `zing-desktop.exe`, CLI tools (`zing.exe`, `idmctl.exe`), the Native Messaging Host (`zing-nmh.exe`, `idm-native-host.exe`), and the Chrome/Firefox browser extension files.

| Download | File | Best For | Notes |
| :--- | :--- | :--- | :--- |
| **NSIS Setup (Recommended)** | `Zing_1.0.0_x64-setup.exe` | Most desktop users | Fast per-user installer (no admin prompt required), Start Menu shortcut, clean uninstaller. |
| **MSI Installer** | `Zing_1.0.0_x64_en-US.msi` | Enterprise / silent installs | Standard Windows Installer package (`.msi`) with Add/Remove Programs integration. |
| **Portable ZIP** | `Zing-v1.0.0-windows-x64-portable.zip` | USB drives / no-install use | Extract anywhere and run `zing-desktop.exe`. Ships with `portable.marker` so `state.db`, credentials, and logs stay in `.\data\` instead of `%LOCALAPPDATA%\Zing`. |

### Windows SmartScreen & Checksum Verification

Zing is an independent open-source release and is not signed with a paid Authenticode certificate yet, so Windows Defender SmartScreen may show a "Windows protected your PC" prompt on first run.

1. Verify your download against `SHA256SUMS.txt` from the release page in PowerShell:
   ```powershell
   Get-FileHash .\Zing_1.0.0_x64-setup.exe -Algorithm SHA256
   ```
2. Compare the printed hash with the matching entry in `SHA256SUMS.txt`.
3. On the SmartScreen dialog, click **More info**, then click **Run anyway**.

---

## First-Run Media Tools Setup (`yt-dlp`, LGPL `ffmpeg`, `deno`)

Zing does not bundle `yt-dlp.exe`, `ffmpeg.exe`, or `deno.exe` inside its installer or portable ZIP. Instead, it installs official upstream Windows x64 binaries on demand with SHA-256 verification.

- **First-Launch Banner**: On first launch, if any of the three tools are missing, Zing shows a non-blocking top banner listing the missing tools with **Install Missing** and **Later** buttons. Clicking **Install Missing** downloads, verifies SHA-256 checksums, smoke-tests, and atomically installs them into `%LOCALAPPDATA%\Zing\bin\`:
  - `%LOCALAPPDATA%\Zing\bin\yt-dlp.exe` (from `yt-dlp/yt-dlp`)
  - `%LOCALAPPDATA%\Zing\bin\ffmpeg\ffmpeg.exe` + `ffprobe.exe` + LGPL `*.dll` (from `FFmpeg-Builds/FFmpeg-Builds` LGPL shared)
  - `%LOCALAPPDATA%\Zing\bin\deno.exe` (from `denoland/deno`, passed via `--js-runtimes` for YouTube JS challenge solving)
- **Managing & Updating Later**: Open **Settings -> General -> Media Tools** to check installed versions, see whether each tool comes from `Managed`, `Custom`, or `System PATH`, or click **Install Missing** / **Update All** (or per-tool **Install** / **Update**).
- **Manual `PATH` or Custom Overrides**: Zing checks tools in this order:
  1. **Custom Paths (Optional Overrides)** in **Settings -> General -> Media Tools** (`yt-dlp Executable Path`, `FFmpeg Executable Path`, `Deno Path`)
  2. Managed folder (`%LOCALAPPDATA%\Zing\bin\`)
  3. System `PATH` (for example, if you install them yourself via `winget install yt-dlp.yt-dlp Gyan.FFmpeg.Shared DenoLand.Deno`)

---

## Browser Extension & Native Messaging Setup

Extension files are included inside the release assets (`Zing-Extension-v1.0.0-chrome.zip` and `Zing-Extension-v1.0.0-firefox.xpi`) and inside the `extension\` folder of your Zing install or portable directory.

### Step 1: Install the Extension in Your Browser

#### Chrome / Edge / Brave (Manifest V3)
1. Extract `Zing-Extension-v1.0.0-chrome.zip` to a permanent folder (or locate the `extension\chrome` folder inside your Zing install or portable folder).
2. Open `chrome://extensions` (or `edge://extensions` / `brave://extensions`).
3. Turn on **Developer mode** in the top corner.
4. Click **Load unpacked** and select the extracted folder containing `manifest.json`.
5. The manifest embeds a fixed public key so Chrome, Edge, and Brave automatically assign the canonical Extension ID `flenmfgcogbmkpkofogapodpcohdbjhf`.

#### Firefox (Firefox 140+)
- **Signed `.xpi` (recommended, persists across restarts):**
  1. Open `about:addons` in Firefox.
  2. Click the gear icon in the top right and choose **Install Add-on From File...**.
  3. Select `Zing-Extension-v1.0.0-firefox.xpi` (or `extension\zing-extension-firefox.xpi` inside your Zing folder) and confirm the installation prompt.
- **Unsigned testing (temporary load):**
  1. Open `about:debugging#/runtime/this-firefox`.
  2. Click **Load Temporary Add-on...** and select `manifest.json` inside `extension\firefox` (or `apps/extension/dist/firefox/manifest.json` when building from source).
  3. Temporary add-ons are removed when Firefox closes.

### Step 2: Register the Native Messaging Host in Zing

1. Open Zing and click **Settings** in the toolbar.
2. Go to the **General** tab and scroll to **Browser Integration (Native Messaging)**.
3. Click **Install**. Zing writes the Native Messaging manifest files and per-user `HKCU` registry keys (`com.zing.nmh`) for Chrome, Edge, Brave, and Firefox pointing to `zing-nmh.exe`. Green checkmarks appear next to each browser once registered.
4. Click the Zing icon in your browser toolbar. The status indicator dot should turn **green** and display `Connected · v1.0.0` (or `Connected · N active`), matching your desktop theme and accent color.

#### If the Extension Shows "Desktop offline (install host)"
- Confirm Zing is running (or that `zing-nmh.exe` exists next to `zing-desktop.exe` or in `bin\zing-nmh.exe`).
- On Chrome/Edge/Brave, open `chrome://extensions` and check the 32-character Extension ID shown under **Zing Download Manager**. If it does not match `flenmfgcogbmkpkofogapodpcohdbjhf` (for example, if you repacked the extension without the manifest `"key"`), copy your ID, paste it into **Chromium Extension IDs (optional, comma-separated)** under **Settings -> General -> Browser Integration (Native Messaging)**, click **Install** again, and reload the extension.

---

## How to Use

### Catching Browser Downloads & Video Streams
- **Automatic Interception**: Click any matching download link in your browser and Zing intercepts it with full cookies and headers. In the extension popup, toggle **Capture Downloads**, **Capture on this site**, or **Floating Video Pill**, customize **Intercepted Extensions** (click **Save**), or change **Hold to Bypass** (`Alt Key`, `Ctrl + Alt`, `Shift Key`, or `Disabled`) to let the browser handle a single download natively.
- **Context Menu & Page Link Scanner**: Right-click any link or page to use **Download with Zing** or **Download all links with Zing**, or open the extension popup and click **Scan Page Links** -> **Download Selected**.
- **YouTube, HLS & DASH Videos**: Open a video page and click the floating **Download video** pill near the player to pick a quality (`4K`, `1440p`, `1080p60`, `720p`, etc.) or **Audio Only (M4A)** / **Audio Only (MP3)**. You can also paste any video, manifest (`.m3u8` / `.mpd`), or playlist URL directly into **Add URL** (`Ctrl+N`) in Zing to pick **Format / Container**, **Video Quality**, **Audio Track**, **Embed Subtitles**, or specific playlist items.
- **Expired Links (`401`/`403`/`410`)**: Right-click the failed download, click **Refresh Download Address**, and choose **Arm Browser Refresh** (or paste a fresh link and click **Update & Resume**). Zing checks a 64-byte canary against your partial file before resuming.

### Floating Drop Basket
- Toggle the always-on-top **Floating Drop Basket** from the titlebar Picture-in-Picture button (**Toggle Floating Drop Basket**), **Settings -> General -> Show Floating Drop Basket**, or the System Tray menu (**Floating Drop Basket**).
- Drag links, selected URLs, `.txt`, or `.ef2` files directly onto the pill. Double-click the pill to bring up the main window, or right-click it for **Open Zing**, **Paste URL**, **Pause All**, and **Hide Basket**.

### Queues & Smart Scheduler
- Click **Scheduler** in the toolbar (or `+` next to **Queues** in the sidebar) to open **Queues & Smart Scheduler**.
- Configure **Max Concurrent**, **Max Retries**, **Queue Speed Cap (KB/s)**, **Enable Scheduled Window** (**Daily Start**, **Daily Stop**, **Active Days**), and **On Queue Complete** (`Do Nothing`, `Exit Zing`, `Sleep Windows`, `Hibernate`, `Shutdown Windows`).

### Batch Wildcard Downloads & `.ef2`
- Click **Batch** in the toolbar to open **Batch Wildcard Builder & Import/Export**.
- Enter a template such as `https://example.com/img_[001..050].jpg`, `https://example.com/part_[01..10:2].zip`, or `https://example.com/set_[a..z].png`, click **Expand Preview**, pick a target queue, and click **Add N Downloads**.
- Use **Import .txt / .ef2** and **Export .ef2** to move lists between IDM and Zing.

### Remote ZIP Preview
- Paste a `.zip` URL into **Add URL** (`Ctrl+N`) and click **Preview ZIP Contents**, or right-click an existing ZIP entry in the list and select **ZIP Preview**.
- Filter entries, check the files you want, and click **Extract Selected** to download only those entries via HTTP Range requests.

### Site Grabber & Periodic Sync
- Click **Grabber** in the toolbar (or select **Grabber Projects** in the sidebar) to launch the 4-step **Site Grabber Wizard** (*Target & Template*, *Scope & Politeness*, *File Filters*, *Periodic Sync*).
- Use the **Periodic URL Sync** tab (or right-click any download -> **Track for Periodic Sync**) to check individual URLs Hourly, Daily, or Weekly using conditional `ETag` and `If-Modified-Since` requests.

### Inspector Drawer & Keyboard Shortcuts
- Double-click a download or press `Space` (or right-click -> **Properties / Inspector**) to inspect live segments (**Segments**), adjust per-download speed and live 1-32 **Max Segment Workers** (**Speed Limiter**), change queue completion actions (**Completion Actions**), or check redacted request headers and retries (**Headers & Log**).
- Shortcuts: `Ctrl+N` (Add URL), `Ctrl+F` (Search), `Ctrl+A` (Select All), `Space` (Toggle Inspector), `Delete` (Remove selected), `Escape` (Close modal/drawer).

### CLI (`idmctl.exe` & `zing.exe`)
Both `idmctl.exe` and `zing.exe` live in the `bin\` folder of your Zing install or portable directory and support identical arguments:

```powershell
# Classic IDM slash flags (case-insensitive)
idmctl /d "https://example.com/archive.zip" /p "D:\Downloads" /f "archive.zip" /n /s

# Modern flags: speed limit, segment count, category, proxy, and wait
idmctl --url "https://example.com/ubuntu.iso" --path "D:\ISOs" --segments 16 --limit 10M --category programs --wait

# Inspect a remote ZIP/ZIP64 archive from the terminal
idmctl zip-preview "https://example.com/release-bundle.zip"

# Manage existing downloads or run headless daemon
idmctl list
idmctl pause <DOWNLOAD_UUID>
idmctl resume <DOWNLOAD_UUID>
idmctl remove <DOWNLOAD_UUID> --delete-file
idmctl daemon
```

| Flag / Subcommand | Description |
| :--- | :--- |
| `/d <URL>`, `--url <URL>` | Download URL |
| `/p <DIR>`, `--path <DIR>` | Destination folder |
| `/f <NAME>`, `--filename <NAME>` | Destination filename |
| `/n`, `--silent` | Silent mode |
| `/q`, `--quit` | Quit after finishing download(s) |
| `/s`, `--start-queue` | Start the main queue |
| `/a`, `--add-only` | Add to queue without starting immediately |
| `--limit <RATE>` | Speed cap (`512K`, `2M`, `1.5MB`, `off`) |
| `-c`, `--segments <1-32>` | Parallel segment count |
| `--category <CAT>` | Category (`compressed`, `documents`, `music`, `programs`, `video`, `general`) |
| `--proxy <PROXY>` | Proxy (`http://...`, `https://...`, `socks4://...`, `socks5://...`, `system`, `none`) |
| `--ftp-mode <MODE>` | FTP data mode (`passive` or `active`, default `passive`) |
| `--wait`, `--timeout <SECS>` | Wait for completion (with optional timeout in seconds) |
| `--pipe <NAME>`, `--db <PATH>` | Override Named Pipe name or headless SQLite database path |
| `list`, `pause`, `resume`, `remove [--delete-file]`, `zip-preview`, `daemon` | Management and utility subcommands |

---

## Building from Source & Running Tests

### Prerequisites
- **Windows 10 (build 19041+) or Windows 11** with WebView2 Runtime
- **Rust `1.88+`** (Edition 2024) with the Windows MSVC toolchain (`rustup`)
- **Node.js `22+`** and **pnpm `10+`** (or `npm`)

### Setup & Development

```powershell
# Install JS/TS workspace dependencies
pnpm install

# Launch the desktop app in Tauri dev mode
pnpm dev:desktop

# Build Chrome and Firefox browser extensions (output in apps/extension/dist/)
pnpm build:extension
```

### Tests & Production Builds

```powershell
# 1. Run the full Rust workspace test suite (zing-ipc, zing-core, zing-cli, zing-nmh, zing-desktop)
cargo test

# 2. Run the TypeScript test suite (@zing/desktop + @zing/extension)
pnpm test

# 3. Typecheck and build all TypeScript bundles (@zing/protocol, @zing/desktop, @zing/extension)
pnpm build

# 4. Build Windows NSIS (.exe), WiX (.msi), Portable (.zip), and extension packages
pnpm package:windows

# Or build only the Portable (.zip) package
pnpm package:portable
```

Build outputs:
- **NSIS Setup**: `target\release\bundle\nsis\Zing_1.0.0_x64-setup.exe`
- **MSI Installer**: `target\release\bundle\msi\Zing_1.0.0_x64_en-US.msi`
- **Portable ZIP & Extensions**: `dist\Zing-v1.0.0-windows-x64-portable.zip`, `dist\Zing-Extension-v1.0.0-chrome.zip`, `dist\Zing-Extension-v1.0.0-firefox.xpi`

For architecture and protocol details, see [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/PROTOCOL.md](docs/PROTOCOL.md), [docs/DESIGN_SYSTEM.md](docs/DESIGN_SYSTEM.md), and [docs/FEATURE_CHECKLIST.md](docs/FEATURE_CHECKLIST.md).

---

## License & Third-Party Notices

Zing is released under the [MIT License](LICENSE).

Optional media tools downloaded on demand by the user into `%LOCALAPPDATA%\Zing\bin\` are not bundled in Zing releases and remain governed by their upstream licenses:
- **yt-dlp**: The Unlicense ([github.com/yt-dlp/yt-dlp](https://github.com/yt-dlp/yt-dlp))
- **FFmpeg (LGPL shared build)**: GNU LGPL v2.1+ ([github.com/FFmpeg-Builds/FFmpeg-Builds](https://github.com/FFmpeg-Builds/FFmpeg-Builds), [ffmpeg.org](https://ffmpeg.org))
- **Deno**: MIT License ([github.com/denoland/deno](https://github.com/denoland/deno))
