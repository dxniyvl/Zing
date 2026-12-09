/**
 * @zing/protocol — 1:1 TypeScript mirror of `crates/zing-ipc` contracts (`docs/PROTOCOL.md`).
 */

export type ErrorCode =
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

export interface RpcError {
  code: ErrorCode;
  message: string;
  retryable: boolean;
  details?: Record<string, unknown> | null;
}

export type DownloadState =
  | "queued"
  | "probing"
  | "downloading"
  | "paused"
  | "error"
  | "merging"
  | "scanning"
  | "completed";

export type CategoryKind =
  | "compressed"
  | "documents"
  | "music"
  | "programs"
  | "video"
  | "general";

export type SourceKind = "http" | "ftp" | "hls" | "dash" | "batch" | "yt_dlp" | "torrent";

export type ProxyKind = "system" | "none" | "http" | "https" | "socks4" | "socks5";

export interface ProxyConfig {
  kind: ProxyKind;
  host: string;
  port: number;
  username?: string | null;
  password?: string | null;
  /** Set by `settings.get` / `settings.update` when a password is stored in DPAPI while `password` is redacted to `null`. */
  has_password?: boolean;
  no_proxy: string[];
  fallback_proxies?: ProxyConfig[];
  fallback_to_direct?: boolean;
}

export type FtpMode = "passive" | "active";

export type ConflictPolicy = "auto_rename" | "overwrite" | "prompt" | "resume_existing";

export type StartMode = "now" | "queue" | "paused";

export type ChecksumAlgo = "sha256" | "md5";

export interface ChecksumSpec {
  algo: ChecksumAlgo;
  hex: string;
}

export interface DownloadErrorInfo {
  code: ErrorCode;
  http_status: number | null;
  message: string;
  occurred_at_ms: number;
  attempts: number;
}

export interface CookieSpec {
  name: string;
  value: string;
  domain: string;
  path: string;
  secure: boolean;
  http_only: boolean;
  host_only?: boolean;
  expires_at_ms?: number | null;
}

export interface MediaSelection {
  stream_key: string;
  video_variant_id?: string | null;
  audio_track_id?: string | null;
  subtitle_track_ids?: string[];
  container?: string;
  clip_start_secs?: number | null;
  clip_end_secs?: number | null;
  force_keyframes_at_cuts?: boolean | null;
}

export type SeedingMode = "stop_at100" | "seed_until_ratio" | "seed_until_time" | "unlimited";

export interface SeedingPolicy {
  mode: SeedingMode;
  ratio_limit_percent: number;
  time_limit_secs: number;
}

export interface TorrentSettings {
  default_seeding_policy: SeedingPolicy;
  global_upload_limit_bps: number | null;
  listen_port: number | null;
  enable_dht: boolean;
  enable_pex: boolean;
  enable_upnp: boolean;
  max_peers_per_torrent: number;
  clipboard_capture_magnets: boolean;
  sequential_default: boolean;
}

export interface TorrentFileInfo {
  index: number;
  path: string;
  size_bytes: number;
  downloaded_bytes: number;
  selected: boolean;
  priority: number;
}

export interface TorrentPreview {
  info_hash: string;
  name: string;
  total_bytes: number;
  selected_bytes: number;
  piece_length: number;
  piece_count: number;
  private_torrent: boolean;
  trackers: string[];
  files: TorrentFileInfo[];
  disk_free_bytes?: number | null;
  duplicate_of_id?: string | null;
  preview_token: string;
}

export interface TorrentSelection {
  info_hash?: string | null;
  selected_file_indices?: number[] | null;
  torrent_base64?: string | null;
  seeding_policy?: SeedingPolicy | null;
  sequential: boolean;
  preview_token?: string | null;
}

export interface TorrentSummaryMeta {
  info_hash: string;
  seeding: boolean;
  uploaded_bytes: number;
  upload_bps: number;
  ratio_percent: number;
  peers: number;
  seeds: number;
  piece_count: number;
  pieces_completed: number;
  seeding_policy: SeedingPolicy;
  private_torrent: boolean;
}

export interface TorrentPeerInfo {
  addr: string;
  client?: string | null;
  dl_bps: number;
  up_bps: number;
  progress_percent: number;
  flags: string;
}

export interface TorrentTrackerInfo {
  url: string;
  status: string;
  peers?: number | null;
  seeds?: number | null;
  next_announce_secs?: number | null;
  last_error?: string | null;
}

export interface TorrentInspectorDetail {
  info_hash: string;
  magnet_uri?: string | null;
  piece_count: number;
  piece_length: number;
  piece_states?: number[];
  files: TorrentFileInfo[];
  peers: TorrentPeerInfo[];
  trackers: TorrentTrackerInfo[];
  dht_enabled: boolean;
  pex_enabled: boolean;
  uploaded_bytes: number;
  upload_bps: number;
  seeding: boolean;
  seeding_policy: SeedingPolicy;
  sequential: boolean;
  logs: string[];
}

export interface TorrentAssociationStatus {
  is_portable: boolean;
  torrent_registered: boolean;
  magnet_registered: boolean;
  registered_command?: string | null;
  current_exe: string;
}

export interface AddDownloadParams {
  url: string;
  source_page_url?: string | null;
  filename_override?: string | null;
  save_dir_override?: string | null;
  category_override?: CategoryKind | null;
  queue_id?: string;
  start_mode?: StartMode;
  max_connections?: number | null;
  speed_limit_bps?: number | null;
  headers?: Record<string, string>;
  cookies?: CookieSpec[];
  expected_checksum?: ChecksumSpec | null;
  proxy?: ProxyConfig | null;
  ftp_mode?: FtpMode;
  conflict_policy?: ConflictPolicy;
  ephemeral_session?: boolean;
  media_selection?: MediaSelection | null;
  torrent_selection?: TorrentSelection | null;
  session_token?: string | null;
}

export interface DownloadSummary {
  id: string;
  url: string;
  source_page_url: string | null;
  filename: string;
  save_dir: string;
  category: CategoryKind;
  queue_id: string;
  state: DownloadState;
  total_bytes: number | null;
  downloaded_bytes: number;
  resumable: boolean;
  max_connections: number;
  active_connections: number;
  speed_bps: number;
  eta_seconds: number | null;
  speed_limit_bps: number | null;
  source_kind: SourceKind;
  etag: string | null;
  last_modified: string | null;
  expected_checksum: ChecksumSpec | null;
  error: DownloadErrorInfo | null;
  link_refresh_armed: boolean;
  created_at_ms: number;
  completed_at_ms: number | null;
  ephemeral_session?: boolean;
  torrent?: TorrentSummaryMeta | null;
}

export interface SegmentSpan {
  index: number;
  start_byte: number;
  end_byte: number;
  downloaded_bytes: number;
  active: boolean;
}

export interface ProbeResult {
  final_url: string;
  filename: string;
  total_bytes: number | null;
  resumable: boolean;
  etag: string | null;
  last_modified: string | null;
  content_type: string | null;
  category: CategoryKind;
  disk_free_bytes: number | null;
  duplicate_of_id: string | null;
}

export interface DownloadInspectorDetail {
  item: DownloadSummary;
  segments: SegmentSpan[];
  request_headers: Record<string, string>;
  retry_log: string[];
  mux_log: string[];
  torrent?: TorrentInspectorDetail | null;
}

export interface ZipEntryInfo {
  index: number;
  name: string;
  is_dir: boolean;
  compression_method: number;
  compressed_size: number;
  uncompressed_size: number;
  crc32: number;
  modified_timestamp_ms: number | null;
  local_header_offset: number;
}

export interface ZipArchivePreview {
  url: string;
  total_archive_bytes: number;
  bytes_fetched: number;
  is_zip64: boolean;
  comment: string;
  entries: ZipEntryInfo[];
  preview_token?: string | null;
}

export interface CategoryRule {
  id: string;
  name: string;
  kind: CategoryKind;
  save_dir: string;
  extensions: string[];
  mime_patterns: string[];
  domain_patterns: string[];
  priority: number;
  builtin: boolean;
}

export type Weekday = "mon" | "tue" | "wed" | "thu" | "fri" | "sat" | "sun";

export interface ScheduleConfig {
  enabled: boolean;
  start_at_ms: number | null;
  recurring_days: Weekday[];
  daily_start_hhmm: [number, number] | null;
  daily_stop_hhmm: [number, number] | null;
}

export type PostQueueAction =
  | { action: "none" }
  | { action: "exit_app" }
  | { action: "sleep" }
  | { action: "hibernate" }
  | { action: "shutdown" }
  | { action: "disable_network_adapter"; adapter_name: string };

export interface QueueConfig {
  id: string;
  name: string;
  max_concurrent: number;
  max_retries: number;
  speed_limit_bps: number | null;
  schedule: ScheduleConfig;
  post_action: PostQueueAction;
  post_action_grace_secs: number;
  running: boolean;
}

export type ScheduledDownloadStatus = "pending" | "triggered" | "failed";

export interface ScheduledDownload {
  id: string;
  queue_id: string;
  url: string;
  scheduled_at_ms: number;
  speed_limit_bps?: number | null;
  status: ScheduledDownloadStatus;
  download_id?: string | null;
  error_message?: string | null;
  created_at_ms: number;
  triggered_at_ms?: number | null;
}

export interface CreateScheduledDownloadParams {
  queue_id: string;
  url: string;
  scheduled_at_ms: number;
  speed_limit_bps?: number | null;
}

export interface BatchPreviewItem {
  url: string;
  suggested_filename: string;
}

export interface Ef2Entry {
  url: string;
  referer?: string | null;
  cookies?: string | null;
  user_agent?: string | null;
  description?: string | null;
  filename?: string | null;
  save_dir?: string | null;
  username?: string | null;
  password?: string | null;
}

export interface AntivirusConfig {
  enabled: boolean;
  executable_path: string | null;
  args_template: string[];
  quarantine_on_detect: boolean;
  timeout_secs: number;
}

export type ThemeMode = "system" | "dark" | "light";
export type BackdropMode = "auto" | "mica" | "acrylic" | "solid";
export type ReducedMotionMode = "system" | "always" | "never";

export interface AppSettings {
  theme: ThemeMode | string;
  accent_hex: string;
  locale: string;
  backdrop_mode: BackdropMode | string;
  reduced_motion: ReducedMotionMode | string;
  ui_scale_percent?: number;
  default_save_dir: string;
  default_connections: number;
  global_speed_limit_bps: number | null;
  auto_route_categories: boolean;
  default_proxy: ProxyConfig | null;
  antivirus: AntivirusConfig;
  capture_extensions: string[];
  bypass_domains: string[];
  clipboard_watcher: boolean;
  show_drop_basket: boolean;
  show_complete_dialog: boolean;
  close_to_tray: boolean;
  launch_on_startup: boolean;
  toolbar_items: string[];
  ffmpeg_path?: string | null;
  ytdlp_path?: string | null;
  quickjs_path?: string | null;
  ytdlp_enabled?: boolean;
  torrent: TorrentSettings;
}

export type TelemetryMode =
  | "interactive_60hz"
  | "balanced_30hz"
  | "background_15hz"
  | "basket_4hz"
  | "idle_0hz";

export interface ProgressDelta {
  id: string;
  dl_bytes: number;
  total_bytes: number | null;
  bps: number;
  eta_s: number | null;
  conn: number;
  stage_pct: number | null;
  total_estimated?: boolean;
  up_bps?: number;
  peers?: number;
  seeds?: number;
  seeding?: boolean;
  uploaded_bytes?: number;
}

export interface InspectedSegments {
  id: string;
  /** Compact 4-tuple `[start_byte, end_byte, downloaded_bytes, active_flag]` */
  spans: Array<[number, number, number, number]>;
}

export interface ProgressTick {
  tick_ms: number;
  global_bps: number;
  active_count: number;
  queued_count: number;
  overall_ratio?: number | null;
  items?: ProgressDelta[];
  inspected_segments?: InspectedSegments | null;
}

export type ServerEvent =
  | { topic: "evt.item_added"; payload: { item: DownloadSummary } }
  | {
      topic: "evt.state_changed";
      payload: { id: string; prev_state: DownloadState; item: DownloadSummary };
    }
  | { topic: "evt.item_removed"; payload: { ids: string[] } }
  | { topic: "evt.queue_updated"; payload: { queue: QueueConfig } }
  | { topic: "evt.scheduled_downloads_updated"; payload: { queue_id: string } }
  | {
      topic: "evt.post_queue_action_pending";
      payload: { queue_id: string; action: PostQueueAction; grace_secs: number };
    }
  | { topic: "evt.focus_ui"; payload: { window: "main" | "basket" | string } }
  | { topic: "evt.media_detected"; payload: { tab_id: number; summary: MediaManifestSummary } }
  | { topic: "evt.grabber_updated"; payload: { project: GrabberProject } }
  | { topic: "evt.sync_updated"; payload: { item: SyncTrackedUrl } }
  | { topic: "evt.tools_install_progress"; payload: ToolsInstallProgressEvent }
  | {
      topic: "evt.torrent_prompt_requested";
      payload: { input: string; source: string; ephemeral_session: boolean };
    }
  | {
      topic: "evt.add_download_prompt_requested";
      payload: AddDownloadPromptPayload;
    }
  | { topic: "evt.progress_tick"; payload: ProgressTick };

export interface AddDownloadPromptPayload {
  url: string;
  source_page_url?: string | null;
  manifest?: MediaManifestSummary | null;
  focus_trim?: boolean;
  ephemeral_session?: boolean;
  session_token?: string | null;
}

export interface ExtOpenAddDialogParams {
  url: string;
  source_page_url?: string | null;
  manifest?: MediaManifestSummary | null;
  focus_trim?: boolean;
  headers?: Record<string, string>;
  cookies?: CookieSpec[];
  ephemeral_session?: boolean;
}

export type MediaToolKind = "ytdlp" | "ffmpeg" | "quickjs";
export type MediaToolSource = "custom" | "managed" | "bundled" | "path" | "missing";
export type ToolInstallStage =
  | "resolving"
  | "downloading"
  | "verifying"
  | "extracting"
  | "completed"
  | "error";

export interface MediaToolStatusEntry {
  tool: MediaToolKind;
  installed: boolean;
  source: MediaToolSource;
  path?: string | null;
  version?: string | null;
  managed_version?: string | null;
  latest_version?: string | null;
  up_to_date?: boolean | null;
  installed_at_ms?: number | null;
}

export interface MediaToolsStatus {
  managed_dir: string;
  installing: boolean;
  ytdlp: MediaToolStatusEntry;
  ffmpeg: MediaToolStatusEntry;
  quickjs: MediaToolStatusEntry;
}

export interface ToolsInstallProgressEvent {
  tool: MediaToolKind;
  stage: ToolInstallStage;
  downloaded_bytes: number;
  total_bytes?: number | null;
  error?: string | null;
}

export interface SystemPingResult {
  version: string;
  pid: number;
  uptime_ms: number;
  ffmpeg_available: boolean;
  ytdlp_available: boolean;
  ytdlp_version?: string | null;
  quickjs_available: boolean;
  quickjs_version?: string | null;
}

export interface AppearanceState {
  effective_theme: "dark" | "light";
  effective_backdrop: "mica" | "acrylic" | "solid";
  windows_build: number;
}

export interface ExtInterceptParams {
  url: string;
  final_url?: string | null;
  method?: string;
  tab_url?: string | null;
  tab_title?: string | null;
  referrer?: string | null;
  mime_type?: string | null;
  suggested_filename?: string | null;
  content_length?: number | null;
  user_agent?: string | null;
  request_headers?: Record<string, string>;
  cookies?: CookieSpec[];
  ephemeral_session?: boolean;
  ui_behavior?: "auto_start" | "prompt_dialog" | string;
}

export type ExtInterceptAction = "take_over" | "matched_refresh" | "ignore";

export interface ExtInterceptResult {
  action: ExtInterceptAction;
  download_id?: string | null;
  reason?: string | null;
}

export interface LinkRefreshWatcherInfo {
  download_id: string;
  source_page_url: string | null;
  filename: string;
  total_bytes: number | null;
  etag: string | null;
  armed_at_ms: number;
  expires_at_ms: number;
}

export type BrowserTarget = "chrome" | "edge" | "brave" | "firefox";

export interface BrowserRegistrationStatus {
  browser: BrowserTarget;
  registry_key: string;
  manifest_path: string;
  installed: boolean;
  manifest_exists: boolean;
  host_binary_exists: boolean;
  path_matches_current: boolean;
  registered_host_path?: string | null;
  issue?: string | null;
}

export interface BrowserIntegrationStatus {
  host_name: string;
  host_binary_path: string;
  browsers: BrowserRegistrationStatus[];
}

export interface ExtStatusResult {
  connected: boolean;
  version: string;
  theme: string;
  accent_hex: string;
  active_count: number;
  global_bps: number;
  capture_extensions: string[];
  bypass_domains: string[];
  refresh_watchers: LinkRefreshWatcherInfo[];
}

export type MediaStreamKind = "hls" | "dash" | "progressive" | "extractor";

export interface MediaVideoVariant {
  variant_id: string;
  width: number;
  height: number;
  fps?: number | null;
  vcodec: string;
  acodec?: string | null;
  bandwidth_bps: number;
  estimated_bytes?: number | null;
}

export interface MediaAudioTrack {
  track_id: string;
  language: string;
  label: string;
  acodec: string;
  bandwidth_bps: number;
}

export interface MediaSubtitleTrack {
  track_id: string;
  language: string;
  label: string;
  format: string;
}

export interface MediaManifestSummary {
  stream_key: string;
  stream_type: MediaStreamKind;
  manifest_url: string;
  title: string;
  thumbnail?: string | null;
  duration_seconds?: number | null;
  is_live: boolean;
  drm_protected: boolean;
  drm_system?: string | null;
  aes_128_encrypted: boolean;
  video_variants: MediaVideoVariant[];
  audio_tracks: MediaAudioTrack[];
  subtitle_tracks: MediaSubtitleTrack[];
}

export interface PlaylistEntry {
  index: number;
  id: string;
  url: string;
  title: string;
  duration_seconds?: number | null;
  thumbnail?: string | null;
  uploader?: string | null;
}

export interface MediaPlaylistSummary {
  url: string;
  title: string;
  uploader?: string | null;
  entries: PlaylistEntry[];
}

export interface ExtReportMediaStreamParams {
  tab_id?: number;
  tab_url?: string | null;
  page_title?: string | null;
  manifest_url: string;
  stream_type: MediaStreamKind;
  mime_type?: string | null;
  content_length?: number | null;
  headers?: Record<string, string>;
  cookies?: CookieSpec[];
  ephemeral_session?: boolean;
}

export type GrabberTemplate =
  | "all_images"
  | "all_media"
  | "all_documents"
  | "offline_mirror"
  | "custom";

export type DomainScope = "same_domain" | "allow_subdomains" | "external_limited";

export type SyncFrequency = "manual" | "hourly" | "daily" | "weekly";

export interface PeriodicSyncConfig {
  enabled: boolean;
  frequency: SyncFrequency;
  last_sync_ms?: number | null;
  next_sync_ms?: number | null;
}

export type GrabberRunState =
  | "idle"
  | "crawling"
  | "downloading"
  | "rewriting"
  | "completed"
  | "cancelled"
  | "error";

export interface GrabberProject {
  id: string;
  name: string;
  start_url: string;
  save_dir: string;
  template: GrabberTemplate;
  max_depth: number;
  domain_scope: DomainScope;
  external_max_depth: number;
  include_extensions: string[];
  exclude_extensions: string[];
  include_mime_patterns: string[];
  exclude_mime_patterns: string[];
  min_file_bytes?: number | null;
  max_file_bytes?: number | null;
  respect_robots_txt: boolean;
  concurrency: number;
  request_delay_ms: number;
  max_files: number;
  rewrite_links_offline: boolean;
  sync: PeriodicSyncConfig;
  state: GrabberRunState;
  pages_crawled: number;
  assets_matched: number;
  assets_downloaded: number;
  assets_skipped_unchanged: number;
  last_error?: string | null;
  created_at_ms: number;
  last_run_at_ms?: number | null;
}

export interface GrabberDiscoveredLink {
  url: string;
  is_embedded_asset: boolean;
}

export interface GrabberAsset {
  url: string;
  local_rel_path: string;
  content_type?: string | null;
  size_bytes?: number | null;
  depth: number;
  status: string;
  etag?: string | null;
  last_modified?: string | null;
  discovered_links?: GrabberDiscoveredLink[];
}

export interface GrabberRunReport {
  project_id: string;
  state: GrabberRunState;
  pages_crawled: number;
  assets_matched: number;
  assets_downloaded: number;
  assets_skipped_unchanged: number;
  links_rewritten: number;
  assets: GrabberAsset[];
  error?: string | null;
}

export interface SyncTrackedUrl {
  id: string;
  url: string;
  filename?: string | null;
  save_dir: string;
  queue_id: string;
  sync: PeriodicSyncConfig;
  last_etag?: string | null;
  last_modified?: string | null;
  last_content_length?: number | null;
  last_status: string;
  last_error?: string | null;
  last_download_id?: string | null;
  created_at_ms: number;
}

export interface SyncCheckOutcome {
  id: string;
  url: string;
  updated: boolean;
  status: string;
  download_id?: string | null;
  etag?: string | null;
  last_modified?: string | null;
  message?: string | null;
}

