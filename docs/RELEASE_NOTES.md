# Zing v1.0.0

First public release of **Zing**, a fast Windows download manager built with Rust, Tauri v2, React 19, and SQLite WAL.

## Highlights

- **Segmented HTTP/HTTPS/FTP engine (`1` to `32` connections)** with dynamic work-stealing, direct `256 KiB` offset writes into NTFS sparse `.zingpart` files (no end-of-download concatenation freeze), and crash-safe SQLite WAL resume.
- **YouTube, HLS & DASH video grabber** with native M3U8/DASH parsing, AES-128 decryption, explicit DRM detection, playlist selection, and lossless `ffmpeg` muxing or M4A/MP3 audio extraction.
- **One-click Managed Media Tools installer** that fetches official Windows x64 builds of `yt-dlp`, LGPL `ffmpeg`, and `deno` on demand with SHA-256 verification into `%LOCALAPPDATA%\Zing\bin\`.
- **Browser extension for Chrome, Edge, Brave, and Firefox** communicating via `zing-nmh.exe` with full cookie/header handoff, Incognito RAM-only sessions, expired-link recovery (**Refresh Download Address** with 64-byte canary check), and a Shadow DOM **Download video** floating pill.
- **Power tools built in**: Multi-queue **Scheduler** with daily/weekday windows and post-queue sleep/hibernate/shutdown actions, **Batch Wildcard Builder** (`[001..050]`, `[a..z]`) + `.ef2` import/export, **Remote ZIP / ZIP64 Preview** over HTTP Range requests, **Site Grabber** with 5 crawl templates and offline HTML/CSS link rewriting, **Periodic URL Sync**, **Floating Drop Basket**, and an IDM-compatible CLI (`idmctl.exe` / `zing.exe`).
- **Native Windows 11 Mica shell** (with Windows 10 Acrylic/Solid fallback), Dark/Light/System theme sync, custom accent color picker, and 60-144 Hz `scaleX` progress bars.

---

## Which File Should I Download?

| File | Recommended For | Notes |
| :--- | :--- | :--- |
| **`Zing_1.0.0_x64-setup.exe`** | **Most users (Recommended)** | Per-user NSIS installer. No admin prompt needed; includes Start Menu shortcut and uninstaller. |
| **`Zing_1.0.0_x64_en-US.msi`** | **Enterprise / silent installs** | Standard Windows Installer (`.msi`) package. |
| **`Zing-v1.0.0-windows-x64-portable.zip`** | **Portable / USB usage** | Unzip and run `zing-desktop.exe`. Stores `state.db`, credentials, and logs in `.\data\` via `portable.marker`. |
| **`Zing-Extension-v1.0.0-chrome.zip`** | Chrome / Edge / Brave | Standalone unpacked MV3 extension archive (also included inside all desktop packages under `extension\`). |
| **`Zing-Extension-v1.0.0-firefox.xpi`** | Firefox 140+ | Standalone Firefox WebExtension package (also included inside all desktop packages under `extension\`). |
| **`SHA256SUMS.txt`** | Checksum verification | SHA-256 hashes for every release asset above. |

---

## Windows SmartScreen & SHA-256 Verification

Zing is an unsigned open-source indie build, so Windows SmartScreen may warn on first launch. To verify your file before running it:

```powershell
Get-FileHash .\Zing_1.0.0_x64-setup.exe -Algorithm SHA256
```

Match the output against `SHA256SUMS.txt`. If SmartScreen appears, click **More info** -> **Run anyway**.

---

## Browser Extension & Media Tools Setup

- **Browser Extension**: Load the Chrome/Edge/Brave or Firefox extension, then open Zing -> **Settings** -> **General** -> **Browser Integration (Native Messaging)** and click **Install**. Full step-by-step instructions (including troubleshooting Extension ID mismatches) are in the [README Browser Extension Setup section](../README.md#browser-extension--native-messaging-setup).
- **YouTube / HLS / DASH Support**: On first launch, click **Install Missing** on the top banner (or open **Settings -> General -> Media Tools**) to download SHA-256-verified `yt-dlp`, LGPL `ffmpeg`, and `deno` automatically.
