pub mod error;
pub mod protocol;
pub mod transport;
pub mod types;

pub use error::{ErrorCode, RpcError};
pub use protocol::{
    ClientKind, InspectedSegments, MAX_FRAME_BYTES, PROTOCOL_VERSION, ProgressDelta, ProgressTick,
    ServerEvent, TelemetryMode, WireMessage,
};
pub use transport::{
    IpcError, current_session_id, current_user_sid, default_mutex_name, default_pipe_name,
    normalize_db_path_for_pipe_hash, read_frame, write_frame,
};
#[cfg(windows)]
pub use transport::{
    PipeClient, PipePeerInfo, PipeServer, PipeServerPeerPolicy, SingleInstanceGuard,
    query_pipe_peer_info, query_pipe_server_info,
};
pub use types::{
    AddDownloadParams, AntivirusConfig, AntivirusScanOutcome, AppSettings, AuthScheme,
    BatchPreviewItem, BrowserIntegrationStatus, BrowserRegistrationStatus, BrowserTarget,
    CategoryKind, CategoryRule, ChecksumAlgo, ChecksumSpec, ConflictPolicy, CookieSpec,
    CreateScheduledDownloadParams, DomainScope, DownloadErrorInfo, DownloadInspectorDetail,
    DownloadState, DownloadSummary, Ef2Entry, ExtInterceptAction, ExtInterceptParams,
    ExtInterceptResult, ExtOpenAddDialogParams, ExtReportMediaStreamParams, FfmpegDelegationHint,
    FtpMode, GrabberAsset,
    GrabberDiscoveredLink, GrabberProject, GrabberRunReport, GrabberRunState, GrabberTemplate,
    LinkRefreshWatcherInfo, MediaAudioTrack, MediaManifestSummary, MediaPlaylistSummary,
    MediaSelection, MediaStreamKind, MediaSubtitleTrack, MediaToolKind, MediaToolSource,
    MediaToolStatusEntry, MediaToolsStatus, MediaVideoVariant, PeriodicSyncConfig, PlaylistEntry,
    PostQueueAction, ProbeResult, ProxyConfig, ProxyKind, QueueConfig, RedactedHeaders,
    ScheduleConfig, ScheduledDownload, ScheduledDownloadStatus, SeedingMode, SeedingPolicy,
    SegmentSpan, SourceKind, StartMode, SyncCheckOutcome, SyncFrequency, SyncTrackedUrl,
    ToolInstallStage, TorrentAssociationStatus, TorrentFileInfo, TorrentInspectorDetail,
    TorrentPeerInfo, TorrentPreview, TorrentSelection, TorrentSettings, TorrentSummaryMeta,
    TorrentTrackerInfo, Weekday, ZipArchivePreview, ZipEntryInfo,
    is_sensitive_header_name, redact_url_userinfo, sanitize_error_text,
};
