<div align="center">

<img src="docs/assets/hero-banner.gif" alt="Zing — Native Windows download manager" width="100%" />

# Zing Download Manager

**A fast, modern Windows download manager built with Rust, Tauri v2, and SQLite.**

[![Latest Release][release-badge]][release-url]
[![Platform: Windows 10/11 x64][platform-badge]][release-url]
[![License: MIT][license-badge]][license-url]

[Download](#download) &nbsp;&middot;&nbsp;
[Features](#features) &nbsp;&middot;&nbsp;
[Compare](#how-zing-compares) &nbsp;&middot;&nbsp;
[UI &amp; Themes](#interface--themes) &nbsp;&middot;&nbsp;
[Media Tools](#media-tools-bundled-ffmpeg--quickjs-ng--on-demand-yt-dlp) &nbsp;&middot;&nbsp;
[Browser Extension](#browser-extension--native-messaging) &nbsp;&middot;&nbsp;
[Quick Guide](#how-to-use) &nbsp;&middot;&nbsp;
[Build from Source](#building-from-source)

<br />

### Download

<a href="https://github.com/dxniyvl/Zing/releases/latest/download/Zing_1.2.0_x64-setup.exe"><img src="https://img.shields.io/badge/Download_Installer-.exe-6366F1?style=for-the-badge&labelColor=18181B" alt="Download Zing Installer (.exe)" height="38" /></a>&nbsp;&nbsp;<a href="https://github.com/dxniyvl/Zing/releases/latest/download/Zing_1.2.0_x64_en-US.msi"><img src="https://img.shields.io/badge/Download_MSI-.msi-3F3F46?style=for-the-badge&labelColor=18181B" alt="Download Zing MSI Installer (.msi)" height="38" /></a>&nbsp;&nbsp;<a href="https://github.com/dxniyvl/Zing/releases/latest/download/Zing-v1.2.0-windows-x64-portable.zip"><img src="https://img.shields.io/badge/Download_Portable-.zip-3F3F46?style=for-the-badge&labelColor=18181B" alt="Download Zing Portable (.zip)" height="38" /></a>

<br />

<sub>Windows 10 / 11 (64-bit) &nbsp;&middot;&nbsp; Browser extensions and <code>SHA256SUMS.txt</code> are on the <a href="https://github.com/dxniyvl/Zing/releases/latest">Latest Release</a> page.</sub>

</div>

---

## Features

- **Tiny ~60–70 MB full disk footprint:** Cross-compiled and stripped **FFmpeg** down from ~200 MB to **~4.8 MB** (while retaining lossless muxing, MP3/M4A extraction, and subtitle embedding) and paired it with **QuickJS-NG** — keeping the entire installed package including `yt-dlp` and the video grabber around **60–70 MB** on disk.
- **Faster file downloads:** Splits downloads into up to 32 parallel connections so large files finish faster.
- **Pause and resume anytime:** Pick up right where you left off after a pause, restart, or expired link.
- **Integrated BitTorrent & Magnet support:** Download `.torrent` files and `magnet:` links natively with selective file picking, DHT/PEX/UPnP, sequential download, per-torrent/global upload caps, configurable seeding policies, and optional Windows `.torrent` / `magnet:` associations.
- **Download YouTube and web videos:** Save 4K videos, playlists, subtitles, or MP3/M4A audio straight from your browser.
- **Automatic browser capture:** Catches downloads from Chrome, Edge, Brave, and Firefox with private-window support.
- **Preview remote ZIP files:** Look inside a ZIP before downloading and pull out only the files you need.
- **Smart queues and scheduler:** Queue downloads for off-peak hours and sleep, hibernate, or shut down your PC when finished.
- **Batch downloads and site grabber:** Download numbered link series, mirror websites offline, and keep tracked files updated.
- **Floating Drop Basket and CLI:** Drag links onto a small floating pill or automate downloads from the command line.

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
</div>

---

## How Zing Compares

| | **Zing** | **IDM** | **FDM** | **JDownloader 2** |
| :--- | :---: | :---: | :---: | :---: |
| **Free & Open Source** | Yes (MIT) | Paid (Closed) | Free (Closed) | Free (Adware installer) |
| **Scalable Windows UI** | Native Mica/Acrylic (Win11), Solid (Win10), 80%–150% UI Scale | Legacy Win32 | Modern (Qt) | Legacy Java Swing |
| **Multi-Threaded Engine** | Up to 32 (zero-merge) | Up to 32 | Yes | Yes |
| **BitTorrent & Magnet** | Built-in (`librqbit`, DHT/PEX, selective files) | No | Yes | No |
| **Browser Extension & Video Pill** | Chrome, Edge, Brave, Firefox | Yes | Yes | LinkGrabber / MyJD |
| **YouTube / HLS / DASH** | Built-in (`yt-dlp` + FFmpeg) | Built-in | Limited / Add-on | Built-in |
| **Remote ZIP Preview** | Yes (HTTP Range) | Yes | No | No |
| **Site Grabber & CLI** | Built-in + IDM CLI | Built-in + CLI | No | Link crawler |
| **Lightweight Stack** | Rust + System WebView2 | Native C++ | C++ / Qt | Heavy Java JVM |

---

## Interface & Themes

Switch between **Dark**, **Light**, and **Follow System** modes, pick native Windows 11 **Mica**, **Acrylic**, or **Solid (Fast)** materials (automatically falling back to crisp **Solid** on Windows 10), tune **Interface Scale (`80%–150%`)** cleanly via native WebView2 zoom in **Settings -> Appearance**, and customize accents with curated swatches or any custom hex color.

<div align="center">
  <img src="docs/assets/showcase-themes.gif" alt="Zing Dark Mica, Light Mica, window materials, and custom accent swatches" width="100%" />
  <br />
  <sub><b>Dark &amp; Light Mica Themes</b> with native DWM materials and custom accent swatches</sub>
</div>

---

## Installation (Windows 10/11 x64)

Grab the latest build from the **[GitHub Releases page][release-url]**. Every desktop package includes `zing-desktop.exe`, CLI tools (`zing.exe`, `idmctl.exe`), the Native Messaging Host (`zing-nmh.exe`, `idm-native-host.exe`), and the Chrome/Firefox extensions.

| Package | File | Best For | Notes |
| :--- | :--- | :--- | :--- |
| **NSIS Setup** *(Recommended)* | `Zing_1.2.0_x64-setup.exe` | Most users | Fast per-user install (no admin prompt), Start Menu shortcut, clean uninstaller. |
| **MSI Installer** | `Zing_1.2.0_x64_en-US.msi` | Enterprise / silent installs | Standard Windows Installer package with Add/Remove Programs support. |
| **Portable ZIP** | `Zing-v1.2.0-windows-x64-portable.zip` | USB / zero-install use | Extract and run `zing-desktop.exe`. Ships with `portable.marker` so `state.db`, credentials, and logs stay in `.\data\`. |

> [!NOTE]
> **Windows SmartScreen & Checksum Verification**
> Zing is an unsigned open-source indie release, so Windows SmartScreen may show a "Windows protected your PC" prompt on first launch. Verify your file against `SHA256SUMS.txt` from the release page in PowerShell:
> ```powershell
> Get-FileHash .\Zing_1.2.0_x64-setup.exe -Algorithm SHA256
> ```
> After confirming the hash matches, click **More info** -> **Run anyway**.

---

## Media Tools (Bundled FFmpeg & QuickJS-NG + On-Demand `yt-dlp`)

Zing ships ready for HLS/DASH remuxing and YouTube JavaScript challenge solving out of the box, while keeping `yt-dlp` updated independently on demand:

- **Bundled in Installer & Portable ZIP (`<install_dir>\tools\`):**
  - Stripped LGPL **FFmpeg 9.1** (~4.8 MB on disk, trimmed down from ~200 MB upstream builds: `tools\ffmpeg.exe`, `ffprobe.exe`, LGPL `*.dll`, `COPYING.LGPLv2.1`, `COPYING`, `NOTICE.txt`) for lossless HLS/DASH muxing, audio extraction, MP3 splitting, subtitle embedding, and probing
  - **QuickJS-NG** (`tools\qjs.exe`, ~1.8 MB) passed via `--js-runtimes quickjs:<path>` for fast, lightweight YouTube challenge solving
- **Downloaded on Demand (`%LOCALAPPDATA%\Zing\bin\`):**
  - On first launch, if `yt-dlp.exe` (~23 MB) is not yet installed, Zing shows a compact banner with **Install Missing** and **Later**. One click locks the official release tag, verifies `SHA2-256SUMS`, smoke-tests, and installs `yt-dlp.exe` atomically — keeping the entire setup including `yt-dlp` and stripped FFmpeg around **60–70 MB** total on disk.
- **Updates & Overrides:** Open **Settings -> General -> Media Tools** to inspect versions and sources (`Custom`, `Managed`, `Bundled`, `System PATH`), update tools via `MEDIA_TOOLS_SHA256SUMS.txt` / `SHA2-256SUMS`, or set custom paths.
- **Lookup Order:**
  - `ffmpeg` / `ffprobe` / `qjs.exe`: Custom Path Override -> `%LOCALAPPDATA%\Zing\bin\` (Managed) -> `<install_dir>\tools\` (Bundled) -> System `PATH`
  - `yt-dlp.exe`: Custom Path Override -> `%LOCALAPPDATA%\Zing\bin\` (Managed) -> System `PATH` (e.g., `winget install yt-dlp.yt-dlp`)

---

## Browser Extension & Native Messaging

Extension packages are included both on the [Releases page][release-url] (`Zing-Extension-v1.2.0-chrome.zip`, `Zing-Extension-v1.2.0-firefox.xpi`) and inside the `extension\` folder of your Zing install or portable directory.

### 1. Load the Extension

- **Chrome / Edge / Brave (Manifest V3):**
  1. Extract `Zing-Extension-v1.2.0-chrome.zip` to a permanent folder (or use `extension\chrome` inside your Zing folder).
  2. Open `chrome://extensions` (or `edge://extensions` / `brave://extensions`) and enable **Developer mode**.
  3. Click **Load unpacked** and select the folder containing `manifest.json`.
  4. The manifest embeds a fixed public key, so Chromium browsers automatically assign the canonical ID `flenmfgcogbmkpkofogapodpcohdbjhf`.

- **Firefox (140+):**
  - **Signed `.xpi` (permanent):** Open `about:addons`, click the gear icon -> **Install Add-on From File...**, and select `Zing-Extension-v1.2.0-firefox.xpi` (or `extension\zing-extension-firefox.xpi`).
  - **Unsigned testing (temporary):** Open `about:debugging#/runtime/this-firefox`, click **Load Temporary Add-on...**, and pick `extension\firefox\manifest.json`.

### 2. Connect Native Messaging in Zing

1. Open Zing and click **Settings** in the toolbar.
2. Go to **General -> Browser Integration (Native Messaging)** and click **Install**.
3. Zing writes the manifests and per-user `HKCU` registry entries (`com.zing.nmh`) for Chrome, Edge, Brave, and Firefox and shows green checkmarks for each browser.
4. Click the Zing icon in your browser toolbar. The status dot turns **green** and shows `Connected · v1.2.0` (or `Connected · N active`), synced to your desktop theme and accent color.

<details>
  <summary>Troubleshooting: Extension shows "Desktop offline (install host)"</summary>
  <br />
  <ul>
    <li>Make sure Zing is running and <code>zing-nmh.exe</code> is present next to <code>zing-desktop.exe</code> or in <code>bin\zing-nmh.exe</code>.</li>
    <li>On Chrome/Edge/Brave, check the 32-character Extension ID on <code>chrome://extensions</code>. If it differs from <code>flenmfgcogbmkpkofogapodpcohdbjhf</code>, paste your ID into <b>Chromium Extension IDs (optional, comma-separated)</b> under <b>Settings -&gt; General -&gt; Browser Integration (Native Messaging)</b>, click <b>Install</b> again, and reload the extension.</li>
  </ul>
</details>

---

## How to Use

| Feature | How to Access |
| :--- | :--- |
| **Browser Capture & Video Pill** | Click any download link to hand it off automatically (use the popup to toggle **Capture Downloads**, **Capture on this site**, **Floating Video Pill**, **Intercepted Extensions**, **Hold to Bypass**, or **Scan Page Links**). On video pages, click the in-page **Download video** pill to pick a quality or **Audio Only (M4A / MP3)**. Right-click menus: **Download with Zing** and **Download all links with Zing**. |
| **Add URL & Playlists** | Click **Add URL** (`Ctrl+N`) and paste any direct file, `.m3u8`/`.mpd`, or YouTube video/playlist URL to pick **Format / Container**, **Video Quality**, **Audio Track**, **Embed Subtitles**, or playlist items, then click **Start Download** or **Download Later**. |
| **Torrents & Magnets** | Drag or open a `.torrent` file or `magnet:` URI to preview files, select individual entries, pick seeding policies (`1.0x` ratio, timed, unlimited, or stop on finish), and inspect live piece maps, peers, trackers, and limits. |
| **Refresh Expired Links** | Right-click a `401`/`403`/`410` download -> **Refresh Download Address** -> **Arm Browser Refresh** (or paste a fresh URL and click **Update & Resume**). |
| **Floating Drop Basket** | Toggle from the titlebar **Toggle Floating Drop Basket** icon, **Settings -> General -> Show Floating Drop Basket**, or the System Tray. Drag URLs, `.txt`, or `.ef2` files onto it; double-click to open Zing; right-click for **Open Zing**, **Paste URL**, **Pause All**, or **Hide Basket**. |
| **Queues & Scheduler** | Click **Scheduler** (or `+` next to **Queues** in the sidebar) to set **Max Concurrent**, **Max Retries**, **Queue Speed Cap (KB/s)**, **Enable Scheduled Window** (**Daily Start** / **Daily Stop** / **Active Days**), and **On Queue Complete** actions. |
| **Batch Wildcards & `.ef2`** | Click **Batch** to expand patterns like `img_[001..050].jpg`, `[01..10:2]`, or `[a..z]` via **Expand Preview**, or use **Import .txt / .ef2** and **Export .ef2**. |
| **Remote ZIP Preview** | Paste a `.zip` URL into **Add URL** and click **Preview ZIP Contents**, or right-click a ZIP download -> **ZIP Preview** -> **Extract Selected**. |
| **Site Grabber & Periodic Sync** | Click **Grabber** to run the 4-step **Site Grabber Wizard** (5 templates including offline HTML/CSS link rewriting). Use **Periodic URL Sync** (or right-click any download -> **Track for Periodic Sync**) for Hourly/Daily/Weekly `ETag` checks. |
| **Inspector & Shortcuts** | Double-click a row or press `Space` to open the **Segments**, **Speed Limiter**, **Completion Actions**, and **Headers & Log** tabs. Shortcuts: `Ctrl+N` Add, `Ctrl+F` Search, `Ctrl+A` Select All, `Space` Inspect, `Delete` Remove, `Escape` Close. |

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
| `/d <URL>`, `--url <URL>` | Download URL |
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

## Under the Hood

<table>
  <tr>
    <td width="50%" valign="top">
      <b>Zero-Freeze Segmented Engine</b><br />
      Up to 32 parallel HTTP/HTTPS/FTP connections with dynamic work-stealing and direct offset writes into sparse <code>.zingpart</code> files. No end-of-download merge stalls.
    </td>
    <td width="50%" valign="top">
      <b>Crash-Safe Resume &amp; Link Refresh</b><br />
      Progress checkpoints to SQLite WAL every second. Expired <code>401</code>/<code>403</code>/<code>410</code> links recover safely using a 64-byte canary integrity check.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <b>YouTube, HLS &amp; DASH Video Grabber</b><br />
      Pick 4K/1080p60 video, playlists, subtitles, or M4A/MP3 audio from the floating in-page pill or <b>Add URL</b>, backed by <code>yt-dlp</code> and lossless <code>ffmpeg</code> muxing.
    </td>
    <td width="50%" valign="top">
      <b>Instant Browser Integration</b><br />
      Chrome, Edge, Brave, and Firefox extensions hand off cookies and headers over a <code>&lt; 5 ms</code> native host, keeping Incognito sessions strictly in RAM.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <b>Remote ZIP / ZIP64 Preview</b><br />
      Inspect files inside remote <code>.zip</code> archives over HTTP Range requests (<code>&lt; 5%</code> fetched) and extract only the entries you check.
    </td>
    <td width="50%" valign="top">
      <b>Queues, Scheduler &amp; Power Actions</b><br />
      Run custom queues on daily or weekday windows with speed caps and automatic sleep, hibernate, or shutdown (with a cancellable 30s countdown).
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <b>Batch Wildcards, .ef2 &amp; Site Grabber</b><br />
      Expand <code>[001..050]</code> and <code>[a..z]</code> templates, import/export IDM <code>.ef2</code> lists, mirror sites offline, and run Hourly/Daily/Weekly <code>ETag</code> syncs.
    </td>
    <td width="50%" valign="top">
      <b>Integrated BitTorrent &amp; Magnet Engine</b><br />
      Statically linked <code>librqbit</code> (<code>rust-tls</code>) engine with lazy startup, selective file downloads, DHT/PEX/UPnP, sequential streaming, fastresume, and RAM-only incognito isolation.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <b>Scalable Windows UI + IDM CLI</b><br />
      System WebView2 with <code>80%–150%</code> UI scaling, Win11 Mica/Acrylic &amp; Win10 Solid fallback, Floating Drop Basket, and full <code>idmctl</code> <code>/d /p /f /n /q /s /a</code> CLI flags.
    </td>
    <td width="50%" valign="top">
      <b>Private Incognito &amp; DPAPI Vault</b><br />
      Incognito browser transfers stay strictly in RAM (zero SQLite/torrent fastresume leaks), while site/proxy credentials and cookies are encrypted at rest via Windows DPAPI.
    </td>
  </tr>
</table>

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

Deep-dive docs: [Architecture](docs/ARCHITECTURE.md) &middot; [IPC Protocol](docs/PROTOCOL.md) &middot; [Design System](docs/DESIGN_SYSTEM.md) &middot; [Feature Checklist](docs/FEATURE_CHECKLIST.md)

---

## License & Third-Party Notices

Licensed under the [MIT License](LICENSE).

This software uses code of FFmpeg licensed under the LGPLv2.1, and its source can be downloaded from the [Zing Releases page][release-url] (`ffmpeg-9.1.tar.xz` and `lame-3.100.tar.gz`) or upstream ([ffmpeg-9.1.tar.xz](https://ffmpeg.org/releases/ffmpeg-9.1.tar.xz) / [ffmpeg.org](https://ffmpeg.org)).

Zing bundles or downloads the following third-party components under their respective licenses:
- **FFmpeg 9.1 (stripped shared build)** (GNU LGPL v2.1+): Built strictly without `--enable-gpl` / `--enable-nonfree` (with LGPL `libmp3lame` for MP3 extraction). Matching FFmpeg and LAME source tarballs, build manifests, `COPYING.LGPLv2.1`, `COPYING`, `NOTICE.txt`, and `MEDIA_TOOLS_SHA256SUMS.txt` are published on the [Zing Releases page][release-url] ([ffmpeg.org](https://ffmpeg.org)).
- **QuickJS-NG (`qjs.exe`)** (MIT License): [github.com/quickjs-ng/quickjs](https://github.com/quickjs-ng/quickjs)
- **yt-dlp** (The Unlicense, downloaded on demand by the user into `%LOCALAPPDATA%\Zing\bin\`): [github.com/yt-dlp/yt-dlp](https://github.com/yt-dlp/yt-dlp)

[release-badge]: https://img.shields.io/github/v/release/dxniyvl/Zing?style=for-the-badge&color=6366F1&labelColor=18181B
[release-url]: https://github.com/dxniyvl/Zing/releases/latest
[platform-badge]: https://img.shields.io/badge/Windows%2010%2F11-x64-0078D4?style=for-the-badge&labelColor=18181B
[license-badge]: https://img.shields.io/badge/License-MIT-22C55E?style=for-the-badge&labelColor=18181B
[license-url]: LICENSE
