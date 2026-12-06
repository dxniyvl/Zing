# Zing — IPC & Wire Protocol Specification

This document defines the exact JSON wire contracts across all three process boundaries in Zing:
1. **Desktop UI (`@zing/desktop`) <-> Engine (`zing-core` inside `zing-desktop`)**
2. **CLI (`zing.exe`) <-> Running Engine Instance**
3. **Browser Extension (`@zing/extension`) <-> Native Messaging Host (`zing-nmh.exe`) <-> Engine**

All Rust (`crates/zing-ipc`) and TypeScript (`packages/protocol`) types are 1:1 structural mirrors serialized with `serde` (`#[serde(tag = "kind", rename_all = "snake_case")]`).

---

## 1. Transport Layers & Framing

| Boundary | Transport | Framing | Max Frame | Security & Lifecycle |
| :--- | :--- | :--- | :--- | :--- |
| **UI <-> Engine** | In-process Tauri v2 IPC (`invoke` + `tauri::ipc::Channel`) | Direct structured JSON over WebView2 shared-memory postMessage | 8 MiB | Scoped by Tauri v2 capability ACLs (`main`, `basket`, `dialog-*` windows). |
| **CLI <-> Engine** | Windows Named Pipe `\\.\pipe\zing-ipc-v1-<UserSID>` | `u32` little-endian byte length + UTF-8 JSON | 16 MiB | Pipe created with `PIPE_REJECT_REMOTE_CLIENTS` and custom Win32 DACL granting `GENERIC_READ \| GENERIC_WRITE` **only** to current user SID + `SYSTEM`. |
| **Extension <-> NMH** | Standard I/O (`stdin` / `stdout`) | `u32` little-endian byte length + UTF-8 JSON (WebExtension Native Messaging spec) | 1 MiB (`NMH -> Browser`), 4 GiB (`Browser -> NMH`) | Locked to extension IDs in `HKCU\Software\Google\Chrome\NativeMessagingHosts\com.zing.nmh` (and Edge/Brave/Firefox equivalents). |
| **NMH <-> Engine** | Windows Named Pipe `\\.\pipe\zing-ipc-v1-<UserSID>` | Same `u32` LE + UTF-8 JSON envelope | 16 MiB | If pipe connect returns `ERROR_FILE_NOT_FOUND`, `zing-nmh.exe` spawns `zing-desktop.exe --background` (`DETACHED_PROCESS`) and retries backoff for up to `3000 ms`. |

### 1.1 Universal Envelope Schema

Every message across Named Pipes and Native Messaging uses a unified discriminated envelope (`protocol_version = 1`):

```json
{
  "v": 1,
  "kind": "req",
  "id": "0195f3a0-7c20-7d31-8b12-904a2b81f001",
  "client": "cli",
  "method": "download.add",
  "params": {}
}
```

```typescript
export type ClientKind = "ui_main" | "ui_basket" | "ui_dialog" | "cli" | "nmh_chrome" | "nmh_firefox";

export type WireMessage =
  | {
      v: 1;
      kind: "req";
      id: string;                 // UUIDv7 or monotonic client request ID
      client: ClientKind;
      method: RpcMethod;
      params: unknown;
    }
  | {
      v: 1;
      kind: "res";
      id: string;                 // Matches `req.id`
      ok: true;
      result: unknown;
    }
  | {
      v: 1;
      kind: "res";
      id: string;
      ok: false;
      error: RpcError;
    }
  | {
      v: 1;
      kind: "evt";
      seq: number;                // Monotonic u64 server event sequence
      topic: EventTopic;
      payload: unknown;
    };

export interface RpcError {
  code:
    | "INVALID_PARAMS"
    | "NOT_FOUND"
    | "INVALID_STATE_TRANSITION"
    | "UNSUPPORTED_SCHEME"
    | "DRM_PROTECTED"
    | "DISK_FULL"
    | "PATH_ACCESS_DENIED"
    | "PROBE_FAILED"
    | "AUTH_REQUIRED"
    | "LINK_EXPIRED"
    | "FFMPEG_MISSING"
    | "CHECKSUM_MISMATCH"
    | "REMOTE_FILE_CHANGED"
    | "ANTIVIRUS_DETECTED"
    | "FILE_CONFLICT"
    | "TORRENT_METADATA_FAILED"
    | "TORRENT_PEER_ERROR"
    | "INTERNAL_ERROR";
  message: string;
  retryable: boolean;
  details?: Record<string, unknown>;
}
```

---

## 2. Canonical Domain Schemas

```typescript
export type DownloadState =
  | "queued"
  | "probing"
  | "downloading"
  | "paused"
  | "error"
  | "merging"
  | "scanning"
  | "completed";

export type CategoryKind = "compressed" | "documents" | "music" | "programs" | "video" | "general";

export interface DownloadSummary {
  id: string;                       // UUIDv7
  url: string;                      // Current effective download URL
  source_page_url: string | null;   // Originating tab URL (used for expired-link refresh)
  filename: string;                 // Sanitized Windows-safe filename
  save_dir: string;                 // Destination directory
  category: CategoryKind;
  queue_id: string;                 // e.g. "main", "night-queue"
  state: DownloadState;
  total_bytes: number | null;       // `null` when chunked / unknown Content-Length
  downloaded_bytes: number;
  resumable: boolean;               // True if `206 Partial Content` or HLS/DASH segmented
  max_connections: number;          // Configured cap (1..32)
  active_connections: number;       // Currently open workers
  speed_bps: number;                // Current smoothed bytes/sec (0 when inactive)
  eta_seconds: number | null;
  speed_limit_bps: number | null;   // Per-item cap
  source_kind: "http" | "ftp" | "hls" | "dash" | "yt_dlp" | "batch" | "torrent";
  etag: string | null;
  last_modified: string | null;
  expected_checksum: { algo: "sha256" | "md5"; hex: string } | null;
  error: DownloadErrorInfo | null;
  link_refresh_armed: boolean;
  created_at_ms: number;
  completed_at_ms: number | null;
  torrent?: TorrentSummaryMeta | null;
}

export interface DownloadErrorInfo {
  code: RpcError["code"];
  http_status: number | null;       // e.g. 403, 410, 429
  message: string;
  occurred_at_ms: number;
  attempts: number;
}

export interface SegmentSpan {
  index: number;                    // Stable slot index (0..31)
  start_byte: number;               // Inclusive
  end_byte: number;                 // Exclusive
  downloaded_bytes: number;
  active: boolean;
}
```

---

## 3. UI <-> Engine & CLI <-> Engine RPC Methods

In Tauri v2, UI commands invoke `rpc_call(method, params)` directly (avoiding Named Pipe loopback overhead) and subscribe to streaming events via `subscribe_telemetry(mode, channel)`. `zing.exe` sends identical `method` + `params` over the Named Pipe.

### 3.1 Lifecycle & Download Control

| Method | Params | Result | Notes |
| :--- | :--- | :--- | :--- |
| `system.ping` | `{}` | `{ version, pid, uptime_ms, ffmpeg_available, ytdlp_available, ytdlp_version, quickjs_available, quickjs_version }` | Health + handshake check for CLI, UI Settings, and NMH. |
| `tools.status` | `{}` | `MediaToolsStatus` | Returns resolved installation status, source (`"custom" \| "managed" \| "bundled" \| "path" \| "missing"`), path, version, and managed manifest timestamps for `ytdlp`, `ffmpeg`, and `quickjs`. |
| `tools.install` | `{ tools: ("ytdlp" \| "ffmpeg" \| "quickjs")[] }` | `MediaToolsStatus` | Serialized behind an async mutex; downloads & SHA-256-verifies `yt-dlp.exe` (official `SHA2-256SUMS` with `302` tag lock) and stripped LGPL `ffmpeg` / `qjs.exe` (`MEDIA_TOOLS_SHA256SUMS.txt`) in staging, smoke-tests binaries, atomically swaps into `%LOCALAPPDATA%\Zing\bin\`, and streams `evt.tools_install_progress`. |
| `tools.cancel` | `{}` | `{ cancelled: boolean }` | Cancels an in-flight managed media tools install and cleans up staging directories. |
| `system.focus_ui` | `{ window?: "main" \| "basket" }` | `{ ok: true }` | Emits `evt.focus_ui` to restore/foreground hidden tray window on duplicate launch (default `"main"`). |
| `system.open_torrent_inputs` | `{ inputs: string[] }` | `{ ok: true }` | Routes forwarded CLI `.torrent` paths and `magnet:` URIs to open *Add Torrent* previews in the running UI instance. |
| `torrent.preview` | `{ input?: string \| null, torrent_base64?: string \| null }` | `TorrentPreview` | Lazily initializes `TorrentRuntime`, inspects `.torrent`/magnet metadata, files, disk free space, and duplicate infohash status. |
| `torrent.set_file_selection` | `{ id: string, selected_indices: number[] }` | `DownloadSummary` | Updates selected file bitmask for an active/paused multi-file torrent. |
| `torrent.start_seeding` / `torrent.stop_seeding` | `{ id: string, seeding_policy?: SeedingPolicy }` / `{ id: string }` | `DownloadSummary` | Manually starts (optionally applying updated `SeedingPolicy`) or stops post-completion seeding. |
| `system.shutdown` | `{ graceful_timeout_ms?: number }` | `{ ok: true }` | Checkpoints SQLite WAL, pauses active transfers cleanly, exits. |
| `download.probe` | `{ url, headers?, cookies?, proxy?, ftp_mode? }` | `ProbeResult` | Non-committal metadata inspection for the *Add Download* dialog (`final_url`, `filename`, `total_bytes`, `resumable`, `etag`, `last_modified`, `content_type`, `category`, `disk_free_bytes`, `duplicate_of_id`). |
| `download.add` | `AddDownloadParams` | `{ item: DownloadSummary }` | Enqueues or immediately starts download (`start_mode: "now" \| "queue" \| "paused"`). |
| `download.add_batch` | `{ items: AddDownloadParams[], queue_id?, naming_pattern? }` | `{ added_ids: string[], items: DownloadSummary[] }` | Atomic SQLite-transactional batch insert for wildcard sequences (`img_[001-100].png`) or clipboard multi-links. |
| `download.list` | `{ filter_state?, category?, queue_id?, search?, cursor?, limit? }` | `{ items: DownloadSummary[], next_cursor: string \| null }` | Hydrates UI table snapshot with live telemetry overlaid (`speed_bps`, `eta_seconds`). |
| `download.get` | `{ id: string }` | `{ item: DownloadSummary }` | Fetches a single download summary with live telemetry overlaid. |
| `download.inspect` | `{ id: string }` | `DownloadInspectorDetail` | Full segment map, redacted HTTP request header log, retry log, mux log. |
| `download.pause` | `{ ids: string[] }` | `{ updated: string[] }` | Cancels workers, flushes slabs, checkpoints WAL. |
| `download.resume` | `{ ids: string[], force?: boolean }` | `{ updated: string[] }` | `force: true` (default) bypasses queue concurrency limits; `force: false` re-enqueues cleanly. |
| `download.retry` | `{ ids: string[] }` | `{ updated: string[] }` | Restarts `error` items cleanly. |
| `download.pause_all` | `{}` | `{ updated: string[] }` | Pauses every active transfer cleanly (Toolbar Stop All / Tray Pause All). |
| `download.resume_all` | `{}` | `{ updated: string[] }` | Resumes all paused/errored/queued transfers. |
| `download.move_to_queue` | `{ ids: string[], queue_id: string }` | `{ items: DownloadSummary[] }` | Reassigns downloads to a different named queue and emits `evt.state_changed`. |
| `download.arm_link_refresh` | `{ id: string }` | `{ watcher: LinkRefreshWatcherInfo }` | Registers a 10-minute `LinkRefreshWatcher`, persists `link_refresh_armed = true`, and emits `evt.state_changed`. |
| `download.refresh_address` | `{ id: string, new_url?: string, headers?, cookies?, resume?: boolean }` | `{ item: DownloadSummary }` | Arms link refresh (when `new_url` omitted) or validates 64-byte canary against `.zingpart`, swaps URL/headers/cookies, and resumes cleanly. |
| `ext.intercept_download` | `ExtInterceptParams` | `ExtInterceptResult` | Evaluates armed `LinkRefreshWatcher`s first (`matched_refresh`), respects `bypass_domains` (`ignore`), or captures download with cookies/headers (`take_over`). |
| `ext.get_refresh_watchers` | `{}` | `{ watchers: LinkRefreshWatcherInfo[] }` | Returns active non-expired link-refresh watchers to the browser extension. |
| `ext.get_status` | `{}` | `ExtStatusResult` | Returns connection state, desktop theme/accent sync, live active transfer count/speed, capture rules, and active refresh watchers. |
| `ext.report_media_stream` | `ExtReportMediaStreamParams` | `MediaManifestSummary` | Probes an HLS, DASH, progressive, or `extractor` (`yt-dlp`) watch URL and broadcasts `evt.media_detected` (suppressed when `ephemeral_session == true`). |
| `media.probe_manifest` | `{ url, stream_type?, title?, headers?, cookies?, proxy? }` | `MediaManifestSummary` | Inspects HLS, DASH, or `yt-dlp` extractor page URLs into sorted quality variants, audio tracks, subtitles, thumbnail, and DRM status. |
| `media.probe_playlist` | `{ url, headers?, cookies?, proxy? }` | `MediaPlaylistSummary` | Expands a YouTube / SoundCloud playlist or channel via `yt-dlp --flat-playlist --dump-single-json` for selective batch enqueuing. |
| `download.remove` | `{ ids: string[], delete_files?: boolean }` | `{ removed: string[] }` | Cancels active handles, decrements `queued_count`, purges `.zingpart` (and final file only if `delete_files == true`). |
| `download.set_speed_limit` | `{ id?: string, bps: number \| null }` | `{ ok: true }` | `id` omitted sets global speed limit; `id` present sets per-item cap. |
| `download.set_connections` | `{ id: string, max_connections: number }` | `{ ok: true }` | Live-adjusts worker cap (`1..32`) in SQLite and running supervisor without pausing. |
| `telemetry.set_mode` | `{ mode: TelemetryMode, inspected_id?: string \| null }` | `{ ok: true, mode: TelemetryMode }` | Switches adaptive progress cadence & optionally updates the inspected item ID. |
| `queue.list` | `{}` | `{ queues: QueueConfig[] }` | Lists all persisted named queues (`main`, `sync`, custom). |
| `queue.update` (alias `queue.upsert`) | `QueueConfig` | `{ queue: QueueConfig, ok: true }` | Creates or updates a queue's concurrency, retries, speed cap, schedule, and post-queue action. |
| `queue.delete` | `{ id: string }` | `{ ok: true }` | Deletes a custom user queue (built-in `main`/`sync` protected). |
| `queue.start` | `{ queue_id?: string }` | `{ queue: QueueConfig, started_ids: string[] }` | Starts a queue (default `"main"`), promoting up to `max_concurrent` items. |
| `queue.stop` | `{ queue_id?: string }` | `{ queue: QueueConfig \| null, ok: true }` | Stops a queue, suppresses schedule auto-restart for the active window instance, and pauses active items. |
| `queue.cancel_post_action` | `{ queue_id?: string }` | `{ cancelled: boolean }` | Cancels a pending post-queue power action grace timer. |
| `settings.get` / `settings.update` | `{}` / `Partial<AppSettings>` | `AppSettings` | Persists and live-applies theme, accent hex, locale, backdrop, reduced motion, toolbar layout, default connections/save dir, capture rules, proxy, antivirus, and global speed limit. |
| `category.list` / `category.upsert` / `category.delete` | `{}` / `CategoryRule` / `{ id: string }` | `{ categories: CategoryRule[] }` / `{ ok: true }` | Manages built-in and custom category auto-routing rules. |
| `batch.expand` | `{ pattern: string }` | `{ items: BatchPreviewItem[] }` | Expands wildcard batch URL patterns (`[001..050]`, `[a..z]`). |
| `batch.parse_ef2` / `batch.format_ef2` | `{ content: string }` / `{ entries: Ef2Entry[] }` | `{ entries: Ef2Entry[] }` / `{ content: string }` | Imports/exports IDM-compatible `.ef2` batch lists. |
| `zip.preview` | `{ url: string }` | `ZipArchivePreview` | Inspects remote `.zip` / ZIP64 central directory via HTTP Range requests. |
| `zip.extract` | `{ url: string, entries: ZipEntryInfo[], dest_dir: string }` | `{ extracted_paths: string[] }` | Selectively downloads and extracts checked entries from a remote `.zip` without downloading the full archive. |
| `grabber.list` / `grabber.upsert` / `grabber.delete` | `{}` / `GrabberProject` / `{ id: string }` | `{ projects: GrabberProject[] }` / `{ project: GrabberProject }` / `{ ok: true }` | Persists and manages saved Site Grabber wizard projects visible in the sidebar. |
| `grabber.assets` | `{ project_id: string }` | `{ assets: GrabberAsset[] }` | Lists discovered/mirrored assets and conditional sync metadata (`ETag`/`Last-Modified`) for a project. |
| `grabber.run` / `grabber.cancel` | `{ id: string, wait?: boolean }` / `{ id: string }` | `GrabberRunReport` or `{ project, started: true }` / `{ cancelled: boolean }` | Starts or cancels a polite concurrent website crawl + offline HTML/CSS link rewriting pass. |
| `sync.list` / `sync.upsert` / `sync.delete` / `sync.run_now` | `{}` / `SyncTrackedUrl` / `{ id: string }` / `{ id: string }` | `{ items: SyncTrackedUrl[] }` / `{ item }` / `{ ok: true }` / `SyncCheckOutcome` | Manages individual URLs tracked on Hourly/Daily/Weekly periodic schedules using `If-None-Match` / `If-Modified-Since` / `HEAD`. |

### 3.2 `AddDownloadParams`

```json
{
  "url": "https://cdn.example.com/releases/studio-setup-x64.exe?sig=9a8f...",
  "source_page_url": "https://example.com/downloads",
  "filename_override": null,
  "save_dir_override": null,
  "category_override": null,
  "queue_id": "main",
  "start_mode": "now",
  "max_connections": 8,
  "speed_limit_bps": null,
  "headers": {
    "Referer": "https://example.com/downloads",
    "User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) ..."
  },
  "cookies": [
    {
      "name": "session_id",
      "value": "eyJhbGciOi...",
      "domain": ".example.com",
      "path": "/",
      "secure": true,
      "http_only": true,
      "expires_at_ms": 1796012000000
    }
  ],
  "expected_checksum": {
    "algo": "sha256",
    "hex": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
  },
  "proxy": null,
  "ftp_mode": "passive",
  "conflict_policy": "auto_rename",
  "ephemeral_session": false,
  "media_selection": null,
  "torrent_selection": null
}
```

---

## 4. Browser Extension <-> Native Messaging Host <-> Engine

### 4.1 Cookie, Header & Auth Handoff
Modern downloads frequently fail in external managers if cookies (`HttpOnly`, `SameSite=Lax/Strict`, CHIPS partitioned cookies, or Firefox Multi-Account Container cookies), `Referer`, or `User-Agent` diverge from the browser tab that authorized the URL.

When intercepting a download (`chrome.downloads.onDeterminingFilename` or `webRequest`), catching `.torrent` downloads (`application/x-bittorrent` or `.torrent` extension) / `magnet:` link clicks, or when the user selects *"Download with Zing"* from the context menu:
1. Extension pauses/cancels the built-in browser download **only after** `zing-nmh` confirms receipt (`ack: true`)—if `zing-nmh` is unreachable or user opted out (e.g. `Alt` bypass key held, `captureTorrents: false`, or `captureMagnets: false`), the browser continues natively with zero lost downloads/magnet clicks.
2. For `.torrent` files and `magnet:` links, the extension requests `"ui_behavior": "prompt_dialog"`, causing `zing-core` to emit `evt.torrent_prompt_requested` + `evt.focus_ui` so `TorrentPreviewModal` opens cleanly.
3. Extension queries `cookies.getAll({ url, storeId, partitionKey })` using the originating tab's `cookieStoreId` (preserving Incognito/Private or Firefox Container isolation).
4. If `incognito == true` on the originating tab, the extension sets `"ephemeral_session": true`: `zing-core` holds cookies/headers **strictly in RAM** (never written to SQLite, even DPAPI-encrypted), redacts URLs (`"ephemeral://redacted"`) and infohashes (`"ephemeral"`), omits `source_page_url`, and writes zero `.torrent`/fastresume metadata to disk.

```json
{
  "v": 1,
  "kind": "req",
  "id": "ext-0195f3a4-1102-7c99-a001-33c2910042ef",
  "client": "nmh_chrome",
  "method": "ext.intercept_download",
  "params": {
    "url": "https://storage.example.org/private/archive.7z?token=exp123",
    "final_url": "https://edge-14.cdn.example.org/obj/archive.7z?sig=abc",
    "method": "GET",
    "tab_url": "https://example.org/account/backups",
    "tab_title": "Account Backups — Example",
    "referrer": "https://example.org/account/backups",
    "mime_type": "application/x-7z-compressed",
    "suggested_filename": "archive.7z",
    "content_length": 4831838208,
    "user_agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/136.0.0.0",
    "request_headers": {
      "Accept": "*/*",
      "Accept-Language": "en-US,en;q=0.9"
    },
    "cookies": [
      { "name": "cf_clearance", "value": "...", "domain": ".example.org", "path": "/", "secure": true, "http_only": true }
    ],
    "ephemeral_session": false,
    "ui_behavior": "prompt_dialog"
  }
}
```

Response to extension (`< 15 ms` round-trip; engine shows prompt asynchronously):
```json
{
  "v": 1,
  "kind": "res",
  "id": "ext-0195f3a4-1102-7c99-a001-33c2910042ef",
  "ok": true,
  "result": {
    "action": "take_over",
    "download_id": "0195f3a4-1110-7b00-9f12-001122334455"
  }
}
```
(`action` is `"take_over"` or `"ignore"` when URL matches user's bypass domain/extension rules.)

---

### 4.2 Expired-Link Refresh Matching ("Refresh Download Address")

Signed CDN links (S3 presigned URLs, Cloudflare R2, Google Drive, file-host tokens) expire with `HTTP 401`, `403`, or `410` if a large download stays paused overnight. Zing implements deterministic, corruption-proof link refresh:

```mermaid
sequenceDiagram
    participant UI as Zing UI
    participant Core as zing-core
    participant Browser as Browser + @zing/extension
    participant CDN as Remote Server

    UI->>Core: download.arm_link_refresh({ id })
    Core->>Core: Register LinkRefreshWatcher (ttl = 10 min)
    Core->>Browser: Open `source_page_url` (or notify extension via NMH push)
    Core-->>UI: evt.state_changed (link_refresh_armed = true)
    Note over Browser: User clicks download button on source page
    Browser->>Core: ext.intercept_download (fresh URL + fresh cookies)
    Core->>Core: Score candidate against armed watchers
    Core->>CDN: Probe + Canary Range `bytes=0-63` (if downloaded_bytes >= 64)
    CDN-->>Core: 206 Partial Content (64 bytes + Content-Range + ETag)
    Core->>Core: Verify 64-byte canary == first 64 bytes of `.zingpart`
    Core->>Core: Swap URL + cookies/headers, resume from committed segment offsets
    Core-->>Browser: { action: "matched_refresh", download_id: id }
    Core-->>UI: evt.state_changed (state = "downloading")
```

#### Candidate Scoring & Safety Invariants
1. When an armed `LinkRefreshWatcher` exists, every incoming `ext.intercept_download` is evaluated before creating a new download:
   - **Hard requirement**: Server must advertise byte-range support (`206`) and `Content-Length` must **exactly equal** `watcher.total_bytes` (when `total_bytes` is known).
   - **Confidence score (`0..100`)**:
     - `+50`: Strong `ETag` matches previous `ETag`
     - `+30`: Normalized `source_page_url` origin + path matches `tab_url`
     - `+25`: Normalized URL path suffix or `Content-Disposition` filename matches `watcher.filename`
   - Candidate matches automatically if `score >= 50` (or prompts user confirmation in dialog if `25 <= score < 50`).
2. **64-Byte Canary Integrity Check (Mandatory)**:
   - Before writing a single new byte into `<filename>.zingpart`, `zing-core` fetches `Range: bytes=0-63` (and if `downloaded_bytes > 1 MiB`, a second 64-byte sample near the highest committed segment boundary) from the new URL and compares byte-for-byte against the existing `.zingpart` on disk.
   - If the canary mismatches, `zing-core` aborts the swap and surfaces `CHECKSUM_MISMATCH` ("Server file content changed since initial download; restart from 0% or save as new file?")—guaranteeing zero silent file corruption.

---

### 4.3 HLS / DASH & `yt-dlp` Extractor Stream Detection & Variant Selection

1. **Detection (`Extension -> Engine`)**: `@zing/extension` observes media MIME responses (`application/vnd.apple.mpegurl`, `application/x-mpegurl`, `application/dash+xml`) — ignoring `googlevideo.com/videoplayback` MSE chunks — AND watches SPA navigations (`yt-navigate-finish`, `popstate`, title mutations) on YouTube & custom-MSE watch pages, pushing `ext.report_media_stream` (`stream_type: "hls" | "dash" | "progressive" | "extractor"`) over `zing-nmh`:
   ```json
   {
     "method": "ext.report_media_stream",
     "params": {
       "tab_id": 42,
       "tab_url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
       "page_title": "4K Architecture Keynote",
       "manifest_url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
       "stream_type": "extractor",
       "headers": { "Referer": "https://www.youtube.com/watch?v=dQw4w9WgXcQ" },
       "cookies": [],
       "ephemeral_session": false
     }
   }
   ```
2. **Manifest Parsing (`Engine -> Extension / UI`)**: `zing-core` parses HLS/DASH manifests natively or invokes `yt-dlp --dump-single-json --no-playlist --no-warnings --skip-download` inside a Windows Job Object (`CREATE_NO_WINDOW`, mandatory `--` separator before URL, RAII Netscape temp cookie file) and replies with `MediaManifestSummary` so the browser's floating *"Download Video"* pill (and Zing's *Add Download* dialog) renders exact quality choices:
   ```typescript
   export interface MediaManifestSummary {
     stream_key: string;
     stream_type: "hls" | "dash" | "progressive" | "extractor";
     manifest_url: string;
     title: string;
     thumbnail?: string | null;
     duration_seconds: number | null;
     is_live: boolean;
     drm_protected: boolean;           // If true, UI disables download with [DRM Protected - Unsupported]
     drm_system: string | null;
     aes_128_encrypted: boolean;
     video_variants: Array<{
       variant_id: string;
       width: number;
       height: number;                 // e.g. 2160, 1440, 1080, 720
       fps: number | null;
       vcodec: string;                 // e.g. "av01.0.08M.08", "avc1.640028"
       acodec: string | null;          // Present if muxed; null if separate audio rendition
       bandwidth_bps: number;
       estimated_bytes: number | null;
     }>;
     audio_tracks: Array<{
       track_id: string;
       language: string;               // e.g. "en", "ja"
       label: string;
       acodec: string;                 // e.g. "mp4a.40.2", "opus"
       bandwidth_bps: number;
     }>;
     subtitle_tracks: Array<{
       track_id: string;
       language: string;
       label: string;
       format: string;                 // e.g. "vtt", "ttml", "srt"
     }>;
   }

   export interface MediaPlaylistSummary {
     url: string;
     title: string;
     uploader: string | null;
     entries: Array<{
       index: number;
       id: string;
       url: string;
       title: string;
       duration_seconds: number | null;
       thumbnail: string | null;
       uploader: string | null;
     }>;
   }
   ```
3. **Stream Selection**: Submitting `download.add` with `media_selection: { stream_key, video_variant_id, audio_track_id, subtitle_track_ids, container: "mp4" | "mkv" | "m4a" | "mp3" }` initiates concurrent HLS/DASH segment transfer + `ffmpeg -c copy` remuxing, or supervised `yt-dlp` extraction (`--limit-rate`, `--proxy`, `--ffmpeg-location`, `--merge-output-format` / `-x --audio-format`, `--write-subs --embed-subs`, live `--progress-template` telemetry).

---

## 5. Coalesced ~30–60 Hz Progress Snapshot Batching

To keep WebView2 CPU under `< 1%` and RAM flat even with 20 concurrent 32-segment downloads (`640` workers saturating a 10 Gbps link), Zing **strictly forbids** per-chunk or per-segment IPC events.

### 5.1 Adaptive Tick Cadence & Backpressure
The UI sets its subscription tier via `telemetry.set_mode`:

| Window Visibility State | Telemetry Mode | Interval | Payload Scope |
| :--- | :--- | :--- | :--- |
| Main Window visible & focused | `"interactive_60hz"` (or `"balanced_30hz"` default) | `16.6 ms` / `33.3 ms` | Active row deltas + segment spans **only** for the 1 currently inspected/expanded item |
| Main Window unfocused / occluded | `"background_15hz"` | `66.6 ms` | Active row deltas only (no per-segment arrays) |
| Minimized to Tray, Drop Basket visible | `"basket_4hz"` | `250 ms` | Aggregate `global_bps`, `active_count`, `overall_ratio` (`< 120 bytes` JSON!) |
| Minimized to Tray, Drop Basket hidden, or `active_count == 0` | `"idle_0hz"` | **Timer parked (`0 Hz`)** | Zero periodic IPC; wakes immediately on next `evt.state_changed` |

**Backpressure invariant**: Each subscriber holds a bounded `capacity = 2` ring slot. If WebView2 misses a vsync frame, `TelemetryAggregator` overwrites the unread slot in place rather than queueing frames—eliminating IPC backlog lag spikes.

### 5.2 Compact `evt.progress_tick` Wire Format

Only downloads whose bytes or speed changed since the previous `tick_seq` are included in `items`. Static strings (`url`, `filename`, `save_dir`) are **never** repeated in progress ticks.

```json
{
  "v": 1,
  "kind": "evt",
  "seq": 10482,
  "topic": "evt.progress_tick",
  "payload": {
    "tick_ms": 1796001234567,
    "global_bps": 118489088,
    "active_count": 2,
    "queued_count": 5,
    "items": [
      {
        "id": "0195f3a4-1110-7b00-9f12-001122334455",
        "dl_bytes": 2147483648,
        "total_bytes": 4831838208,
        "bps": 104857600,
        "eta_s": 25,
        "conn": 8,
        "stage_pct": null
      },
      {
        "id": "0195f3a5-8820-7a11-b104-998877665544",
        "dl_bytes": 845120000,
        "total_bytes": 845120000,
        "bps": 0,
        "eta_s": 2,
        "conn": 0,
        "stage_pct": 74.5
      }
    ],
    "inspected_segments": {
      "id": "0195f3a4-1110-7b00-9f12-001122334455",
      "spans": [
        [0, 603979776, 603979776, 0],
        [603979776, 1207959552, 312475648, 1]
      ]
    }
  }
}
```
- `overall_ratio`: Optional `0.0..1.0` aggregate progress ratio emitted **only** in `"basket_4hz"` mode (where `items` and `inspected_segments` are omitted to keep JSON `< 120 bytes`).
- `stage_pct`: `0.0..100.0` progress during `merging` (`ffmpeg` mux ratio) or `scanning` (checksum byte ratio); `null` during `downloading`.
- `up_bps`, `uploaded_bytes`, `peers`, `seeds`, `seeding`: Optional compact BitTorrent transfer/seeding metrics omitted on non-torrent items.
- `inspected_segments.spans`: Compact 4-tuple `[start_byte, end_byte, downloaded_bytes, active_flag]` emitted **only** in `"interactive_60hz"` / `"balanced_30hz"` modes for the single item currently open in the UI Inspector Drawer (`"background_15hz"` and `"basket_4hz"` omit `inspected_segments`), keeping typical 30 Hz frames under `~400 bytes`.

### 5.3 Discrete Lifecycle Events (Always Delivered Reliably)
Unlike lossy-coalesced `evt.progress_tick`, discrete state mutations are delivered reliably via an unbounded ordered event stream:
- `evt.item_added` (`{ item: DownloadSummary }`)
- `evt.state_changed` (`{ id, prev_state, item: DownloadSummary }`)
- `evt.item_removed` (`{ ids: string[] }`)
- `evt.queue_updated` (`{ queue: QueueConfig }`)
- `evt.post_queue_action_pending` (`{ queue_id: string, action: PostQueueAction, grace_secs: number }`)
- `evt.focus_ui` (`{ window: "main" | "basket" }`)
- `evt.torrent_prompt_requested` (`{ input: string, source: string, ephemeral_session: boolean }`)
- `evt.link_refresh_candidate` (`{ download_id, candidate_url, confidence_score }`)
- `evt.media_detected` (`{ tab_id, summary: MediaManifestSummary }`)
- `evt.grabber_updated` (`{ project: GrabberProject }`)
- `evt.sync_updated` (`{ item: SyncTrackedUrl }`)
- `evt.tools_install_progress` (`{ tool: "ytdlp" | "ffmpeg" | "quickjs", stage: "resolving" | "downloading" | "verifying" | "extracting" | "completed" | "error", downloaded_bytes: number, total_bytes: number | null, error?: string | null }`)
