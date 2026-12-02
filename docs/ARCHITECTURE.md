# Zing — System Architecture

Zing is a Windows-native, high-throughput download manager engineered from the ground up to replace Internet Download Manager (IDM) without legacy Win32 UI stalls, end-of-download disk concatenation freezes, or brittle browser hooks.

---

## 1. Monorepo Layout & Crate/Package Boundaries

```text
F:\Zing\
├── Cargo.toml                      # Rust workspace (Edition 2024, LTO release profile)
├── pnpm-workspace.yaml             # JS/TS workspace (Desktop UI + Browser Extension + Shared Types)
├── package.json                    # Root scripts
├── crates/
│   ├── zing-ipc/                   # Wire protocol types, framing codec, Named Pipe transport + DACL
│   ├── zing-core/                  # Core engine: HTTP/FTP/HLS/DASH/BitTorrent (librqbit), dynamic splitter, SQLite WAL, scheduler, FFmpeg
│   ├── zing-cli/                   # `zing.exe` / `idmctl.exe` CLI (Named Pipe RPC client + headless daemon fallback)
│   └── zing-nmh/                   # `zing-nmh.exe` Native Messaging Host (<5ms cold start stdio <-> pipe bridge)
├── apps/
│   ├── desktop/                    # `@zing/desktop` React 19 + TypeScript + Tailwind v4 + Motion UI
│   │   └── src-tauri/              # `zing-desktop.exe` Tauri v2 host, DWM Mica, tray, embeds `zing-core`
│   └── extension/                  # `@zing/extension` MV3 (Chrome/Edge/Brave) + WebExtension (Firefox)
├── packages/
│   └── protocol/                   # `@zing/protocol` TypeScript mirror of `zing-ipc` contracts
└── docs/
    ├── ARCHITECTURE.md
    ├── PROTOCOL.md
    ├── DESIGN_SYSTEM.md
    └── FEATURE_CHECKLIST.md
```

### Dependency DAG

```mermaid
graph TD
    subgraph Rust["Rust Workspace"]
        IPC["zing-ipc<br/>(Wire Schemas + Named Pipe Codec)"]
        CORE["zing-core<br/>(Download Engine + SQLite + FFmpeg)"]
        CLI["zing-cli<br/>(zing.exe)"]
        NMH["zing-nmh<br/>(zing-nmh.exe)"]
        TAURI["zing-desktop<br/>(apps/desktop/src-tauri)"]
    end

    subgraph TS["TypeScript Workspace"]
        PROTO["@zing/protocol<br/>(Shared TS Schemas)"]
        UI["@zing/desktop<br/>(React + Tailwind + Motion)"]
        EXT["@zing/extension<br/>(MV3 / Firefox WebExtension)"]
    end

    CORE --> IPC
    CLI --> CORE
    CLI --> IPC
    NMH --> IPC
    TAURI --> CORE
    TAURI --> IPC

    UI --> PROTO
    EXT --> PROTO
    UI -. "Tauri v2 Invoke / Channel" .-> TAURI
    EXT -. "stdio (u32 LE JSON)" .-> NMH
    NMH -. "Named Pipe" .-> TAURI
    CLI -. "Named Pipe" .-> TAURI
```

### Boundary Invariants
1. **`zing-ipc` has zero engine or UI dependencies.** Keeping `zing-nmh` dependent only on `zing-ipc` + minimal `tokio` keeps `zing-nmh.exe` small (~1.5 MB stripped) with `< 5 ms` process startup when spawned by Chrome or Firefox.
2. **`zing-core` is 100% UI-agnostic.** It contains zero Tauri or WebView references so every state transition, range-splitting invariant, and failure mode is deterministically testable via `cargo test` against local mock HTTP/range servers.
3. **Single authoritative engine instance per Windows user session.** Enforced via a session-scoped Windows Named Mutex (`Local\Zing.Instance.<UserSID>`) and an ACL-locked Named Pipe (`\\.\pipe\zing-ipc-v1-<UserSID>`). Whether started from the Start Menu (`zing-desktop.exe`), CLI (`zing daemon`), or cold-woken by a browser download (`zing-nmh.exe` spawning `zing-desktop.exe --background`), exactly one engine owns the SQLite WAL database.

---

## 2. Process & Window Topology

### 2.1 Desktop Host (`zing-desktop.exe`)
- Embeds `zing-core::EngineHandle` inside its Tokio multi-thread runtime and binds the Named Pipe RPC server on startup.
- Hosts a shared WebView2 environment (`EBWebView`) across lightweight windows:
  - **`main` (`Main Window`)**: Primary download table, category sidebar, inspector drawer, queue manager, settings. Created on launch (unless `--background` autostart) and **hidden rather than destroyed** on close-to-tray for instant `< 16 ms` restore, with progress stream throttled while hidden.
  - **`basket` (`Floating Drop Basket`)**: Optional `120×44 px` borderless `alwaysOnTop` pill (`WS_EX_TOOLWINDOW` so it omits an Alt+Tab entry), accepting URL/HTML/text drag-and-drop and displaying live aggregate speed + mini liquid fill bar.
  - **Transient Dialog Windows (`add-download`, `complete-prompt`, `link-refresh`)**: Pre-configured borderless DWM-rounded modal/utility windows when triggered from browser capture while the main window is hidden in the tray.

### 2.2 Subprocess Supervision (`ffmpeg.exe` / `ffprobe.exe`)
- Discovered via user-configured path -> bundled `bin/ffmpeg.exe` -> `PATH` lookup; version and codec capabilities cached at engine startup.
- Every spawned `ffmpeg` / `ffprobe` process is assigned to a Windows **Job Object** configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and spawned with `CREATE_NO_WINDOW` (`0x08000000`). If Zing crashes or is killed in Task Manager, Windows immediately reaps any child `ffmpeg` processes—zero orphan background encoders or console flashes.

---

## 3. Data Flow & Segmented Storage Architecture

### 3.1 Direct HTTP/HTTPS Download Pipeline (Zero-Concatenation Offset Writes)
Legacy IDM writes each connection to a separate temporary file and concatenates them on completion—causing multi-second disk stalls and 2× peak disk space on multi-gigabyte files. Zing eliminates this for seekable HTTP downloads:

1. **Probe (`HEAD` / `GET bytes=0-0`)**: Resolves redirect chain, detects `Accept-Ranges: bytes` / `206 Partial Content`, extracts `Content-Length`, `ETag`, `Last-Modified`, `Content-Disposition` RFC 5987/6266 filename, and MIME category.
2. **File Pre-allocation**: Creates `<filename>.zingpart` in the target folder (avoiding cross-volume copy on completion), sets `FSCTL_SET_SPARSE` on NTFS/ReFS when supported, and sets logical file length via `SetFileInformationByHandle(FileEndOfFileInfo)` to verify free space upfront.
3. **Dynamic In-Order Connection Splitting (Work Stealing)**:
   - Starts with `N` initial segments (default `8`, configurable `1..32`, adaptive ramp-up so tiny `< 2 MiB` files use 1 connection).
   - Whenever any segment worker finishes, the **Task Supervisor** scans active segments for the one with the **largest `remaining_bytes`**. If `remaining_bytes >= MIN_SPLIT_BYTES` (`1 MiB`), it atomically bisects the donor segment at its midpoint (`new_start = midpoint`), updates the donor's upper bound (`donor.end_exclusive = midpoint` enforced in user-space before the next write, then closes/drains cleanly), and opens a new `Range: bytes=midpoint-(end-1)` request on the pooled HTTP/1.1 or HTTP/2 client.
   - Prevents tail-latency stragglers from slow TCP sockets without wasting connections on tiny fragments.
4. **Aligned Offset Disk Writer**:
   - Each segment worker buffers network chunks in a reusable `256 KiB` slab (`bytes::BytesMut`) before issuing positional writes (`FileExt::seek_write` / Windows overlapped `WriteFile` with explicit `OVERLAPPED` offset) directly into `<filename>.zingpart`.
   - Zero mutex contention across segment writers; sequential contiguous writes per segment minimize SSD write amplification.
5. **Finalization**: Flushes file buffers (`FlushFileBuffers`), optionally computes SHA-256/MD5 checksum during `Scanning`, triggers Windows `IAttachmentExecute` / Mark-of-the-Web + Microsoft Defender scan hook, and atomically renames `<filename>.zingpart` -> `<filename>`.

### 3.2 HLS / DASH Media Pipeline
1. Browser extension intercepts `.m3u8` / `.mpd` manifest URLs + request headers/cookies and forwards a capture notice to `zing-core`.
2. `zing-core` fetches and parses master/media playlists (native M3U8/MPD parser + `ffprobe` metadata enrichment), enumerating video representations, isolated audio renditions, subtitles, AES-128 segment encryption keys, and Widevine/PlayReady DRM markers (DRM streams are explicitly flagged `drm_protected = true` and rejected cleanly in the UI).
3. Selected video + audio segment queues download concurrently into a scratch directory (`<target>/.zing_<uuid>/seg_00001.ts`), decrypting AES-128-CBC segments in memory when `#EXT-X-KEY:METHOD=AES-128` is present.
4. State transitions to `Merging`, invoking `ffmpeg -hide_banner -nostdin -y -progress pipe:1 ... -c copy <filename>.zingpart` to losslessly remux streams into `.mp4` or `.mkv` while streaming live mux progress (`out_time_us`) to the UI.

### 3.3 BitTorrent Engine (`librqbit` v9.1, Static `rust-tls`)
- **Zero Idle Overhead**: `TorrentRuntime` lazily boots the `librqbit::Session` on the first `torrent.*` / torrent download call—HTTP/FTP/video workflows never spawn DHT sockets, UPnP discovery, or fastresume scans.
- **Unified Crypto & License Hygiene**: Statically compiles `librqbit` v9.1 (Apache-2.0, documented in root `NOTICE.txt`) with `default-features = false, features = ["rust-tls"]` so all HTTP/FTPS/BitTorrent TLS shares `rustls` (`ring` `CryptoProvider`) with zero OpenSSL/GPL runtime dependencies and zero embedded `librqbit` HTTP/WebUI/Prometheus listeners.
- **Path & Portable Isolation**: Enforces single-torrent path confinement (rejecting `..`, rooted paths, and Windows device names `CON`/`NUL`/etc.) and stores session metadata/fastresume inside `<data_dir>/torrent/` (`.\data\torrent\` in Portable Mode).
- **Seeding Policies & Incognito**: Supports configurable `SeedingPolicy` (`stop_at100`, `seed_until_ratio` default `1.00x`, `seed_until_time`, `unlimited`) orthogonal to queue concurrency slots, plus `ephemeral_session: true` mode redacting infohash/magnet/file metadata in `state.db` (`downloads.url = "ephemeral://redacted"`, `torrents.info_hash = "ephemeral"`).

---

## 4. Download State Machine

Every download item in `zing-core` occupies exactly one of **8 canonical states**:

```mermaid
stateDiagram-v2
    [*] --> Queued : add_download (deferred / queue full)
    [*] --> Probing : add_download (start immediately)

    Queued --> Probing : scheduler slot acquired / start_now
    Queued --> Paused : user pause

    Probing --> Downloading : probe OK (200 / 206)
    Probing --> Paused : user pause
    Probing --> Error : DNS / TLS / HTTP 4xx-5xx / disk full

    Downloading --> Paused : user pause / schedule window end / app shutdown
    Downloading --> Error : retries exhausted / HTTP 401-403-410 / I/O error
    Downloading --> Merging : all segments received (HLS/DASH mux or stream finalize)
    Downloading --> Scanning : all bytes written (direct HTTP, AV/hash enabled)
    Downloading --> Completed : all bytes written (direct HTTP, AV/hash disabled)

    Paused --> Queued : user resume (respect queue concurrency)
    Paused --> Probing : user force-start (no prior metadata)
    Paused --> Downloading : user force-start (valid resume metadata + ETag/Range)

    Error --> Queued : user retry / auto-retry timer
    Error --> Probing : link refreshed (new URL + headers verified)
    Error --> Paused : user dismisses error to paused

    Merging --> Scanning : ffmpeg exit 0 (AV/hash enabled)
    Merging --> Completed : ffmpeg exit 0 (AV/hash disabled)
    Merging --> Error : ffmpeg non-zero exit / disk full

    Scanning --> Completed : hash match + AV clean + atomic rename OK
    Scanning --> Error : checksum mismatch / malware quarantined / rename collision
```

### State Definitions & Persistence Invariants

| State | Meaning | Active Tasks | Crash / Cold-Boot Recovery Rule |
| :--- | :--- | :--- | :--- |
| **`Queued`** | Waiting in a named queue (`Main`, `Scheduled`, or custom) for an active concurrency slot or time window. | None | Remains `Queued`; queue scheduler evaluates on startup. |
| **`Probing`** | Resolving redirects, checking `Accept-Ranges`, parsing `.m3u8`/`.mpd`, and pre-allocating `.zingpart`. | 1 probe task | Reverts to `Queued` (if auto-resume enabled) or `Paused`. |
| **`Downloading`** | Actively transferring bytes across `1..32` segment workers or media segment fetchers. | Supervisor + `1..32` workers | Transitions to `Paused` (or `Queued` if `resume_on_startup = true`), rolling back each segment's `downloaded_offset` to its last SQLite checkpoint. |
| **`Paused`** | User-paused or schedule-suspended. Partial `.zingpart` and exact segment byte ranges retained on disk. | None | Remains `Paused`. On resume, validates `If-Range` / `ETag`; falls back to byte-0 restart only with explicit user confirmation if server rejects `206`. |
| **`Error`** | Halted due to unrecoverable HTTP status (`401`/`403`/`410` expired link), exhausted network retries, disk full, or mux/hash failure. Carries structured `ErrorInfo`. | Optional `LinkRefreshWatcher` | Remains `Error` with full diagnostic code and recovery action (`Retry`, `Refresh Link`, `Change Path`). |
| **`Merging`** | Losslessly muxing HLS/DASH elementary streams via `ffmpeg -c copy` or finalizing non-seekable chunks. | 1 supervised `ffmpeg` child | Reverts to `Downloading` (re-verifies scratch segments and restarts deterministic `ffmpeg` mux). |
| **`Scanning`** | Computing optional SHA-256/MD5 digest, applying Mark-of-the-Web (`Zone.Identifier`), running Windows `IAttachmentExecute` AV scan, and performing atomic rename. | 1 blocking-pool verifier | Re-runs `Scanning` against completed `.zingpart` before exposing final file. |
| **`Completed`** | Final target file verified and renamed in destination directory. Scratch files purged. | None | Terminal state (unless user triggers `Redownload`). |

---

## 5. Persistence & Crash Safety (SQLite WAL)

- **Location**: `%LOCALAPPDATA%\Zing\state.db` (`rusqlite` with `bundled` SQLite 3.x).
- **Pragmas**:
  - `PRAGMA journal_mode = WAL;`
  - `PRAGMA synchronous = NORMAL;`
  - `PRAGMA foreign_keys = ON;`
  - `PRAGMA busy_timeout = 5000;`
- **Dedicated DB Actor**: A single bounded MPSC channel feeds a dedicated blocking thread owning the write `rusqlite::Connection`, while read queries execute over a small read-only connection pool (`SQLITE_OPEN_READ_ONLY`). Async Tokio worker threads never block on SQLite locks.
- **Checkpoint Cadence**:
  - State transitions (`Queued -> Probing -> Downloading`, etc.) commit immediately.
  - Segment byte offsets (`segments.committed_offset`) flush in a single batched transaction every **`1000 ms`** and immediately after every flushed `256 KiB` disk slab on pause/shutdown. Worst-case re-download after a hard power loss is bounded to `< 1 second` of in-flight buffers per active download.
- **Credential Protection at Rest**: Captured `Cookie`, `Authorization`, and proxy credentials stored in SQLite are encrypted using Windows **DPAPI** (`CryptProtectData` scoped to `CRYPTPROTECT_UI_FORBIDDEN` current user) so plaintext session cookies are never exposed on disk.

---

## 6. Concurrency, Rate Limiting & UI Telemetry Budget

### 6.1 Actor & Task Hierarchy
- **`EngineCoordinator` (1 task)**: Owns global active map, queue scheduler, armed `LinkRefreshWatcher` registry, and global speed token bucket.
- **`QueueScheduler` (1 task)**: Enforces per-queue `max_concurrent_downloads` (default `4`), per-host connection caps (preventing HTTP `429` bans), cron/time windows, post-queue actions (sleep/shutdown/exit), and retry backoff timers.
- **`DownloadSupervisor` (1 task per active download)**: Owns segment map, spawns/cancels `SegmentWorker` tasks via `tokio_util::task::TaskTracker` + `CancellationToken`, runs dynamic work-stealing checks every `250 ms`, and drives `Merging` / `Scanning`.
- **`SegmentWorker` (`1..32` tasks per active download)**: Streams `reqwest::Response::bytes_stream()`, acquires tokens from the hierarchical limiter, writes `256 KiB` slabs, and updates `AtomicU64` counters with `Ordering::Relaxed`.

### 6.2 Hierarchical Token-Bucket Speed Limiter
Three lock-free atomic token buckets evaluated in cascade (`min(global_limit, queue_limit, item_limit)`), replenished every `25 ms` (`40 Hz` refill quanta) to avoid TCP burstiness and micro-stalls on high-bandwidth (`1–10 Gbps`) links.

### 6.3 Zero-Lock Telemetry Aggregation
Segment workers **never** emit IPC events directly. They only increment cache-line-padded `AtomicU64` byte counters. A single `TelemetryAggregator` task samples active downloads at **30 Hz** (or **60 Hz** while the Main Window has foreground focus; **4 Hz** when only the Drop Basket is visible; **0 Hz** timer-parked when zero tasks are `Probing`/`Downloading`/`Merging`/`Scanning`), computes EWMA + 1-second sliding-window speeds, and pushes a single coalesced `evt.progress_tick` frame over IPC.
