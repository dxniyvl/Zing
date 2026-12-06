use chrono::Utc;
use thiserror::Error;
use uuid::Uuid;
use zing_ipc::{
    DownloadErrorInfo, DownloadState, ErrorCode, FfmpegDelegationHint, sanitize_error_text,
};

/// Internal error type for `zing-core`.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("invalid download URL: {0}")]
    InvalidUrl(String),

    #[error("unsupported protocol '{scheme}': {message}")]
    UnsupportedProtocol {
        scheme: String,
        message: String,
        ffmpeg_hook: Option<FfmpegDelegationHint>,
    },

    #[error("download not found: {0}")]
    NotFound(Uuid),

    #[error("resource not found: {0}")]
    ResourceNotFound(String),

    #[error("insufficient disk space: required {required_bytes} bytes, available {available_bytes} bytes")]
    DiskFull {
        required_bytes: u64,
        available_bytes: u64,
    },

    #[error("invalid state transition from {from:?} to {to:?}")]
    InvalidStateTransition {
        from: DownloadState,
        to: DownloadState,
    },

    #[error("HTTP error {status}: {message}")]
    HttpStatus { status: u16, message: String },

    #[error("FTP error: {0}")]
    Ftp(String),

    #[error("proxy error: {0}")]
    Proxy(String),

    #[error("remote ZIP preview error: {0}")]
    ZipPreview(String),

    #[error("network error: {0}")]
    Network(String),

    #[error("remote file changed (expected {expected}, got {actual})")]
    RemoteFileChanged { expected: String, actual: String },

    #[error("checksum mismatch (expected {expected}, got {actual})")]
    ChecksumMismatch { expected: String, actual: String },

    #[error("file already exists at destination: {path}")]
    FileConflict { path: String },

    #[error("antivirus detected threat (exit code {exit_code}): {details}")]
    AntivirusThreat {
        exit_code: i32,
        quarantined_path: Option<String>,
        details: String,
    },

    #[error("antivirus scan failed (exit code {exit_code}): {details}")]
    AntivirusScanError { exit_code: i32, details: String },

    #[error("batch pattern error: {0}")]
    BatchPattern(String),

    #[error("[DRM Protected - Unsupported] {0}")]
    DrmProtected(String),

    #[error("ffmpeg unavailable: {0}")]
    FfmpegMissing(String),

    #[error("media manifest/stream error: {0}")]
    Media(String),

    #[error("torrent metadata error: {0}")]
    TorrentMetadata(String),

    #[error("torrent peer error: {0}")]
    TorrentPeer(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("operation cancelled")]
    Cancelled,

    #[error("internal error: {0}")]
    Internal(String),
}

impl CoreError {
    /// Returns true when the error is transient and eligible for automatic retry.
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Network(_) => true,
            Self::HttpStatus { status, .. } => {
                matches!(*status, 408 | 429 | 500 | 502 | 503 | 504)
            }
            Self::Io(err) => matches!(
                err.kind(),
                std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::UnexpectedEof
            ),
            _ => false,
        }
    }

    /// Converts this error into structured IPC `DownloadErrorInfo`.
    pub fn to_error_info(&self, attempts: u32) -> DownloadErrorInfo {
        let (code, http_status) = match self {
            Self::InvalidUrl(_) => (ErrorCode::InvalidParams, None),
            Self::UnsupportedProtocol { .. } => (ErrorCode::UnsupportedScheme, None),
            Self::NotFound(_) | Self::ResourceNotFound(_) => (ErrorCode::NotFound, None),
            Self::DiskFull { .. } => (ErrorCode::DiskFull, None),
            Self::InvalidStateTransition { .. } => (ErrorCode::InvalidStateTransition, None),
            Self::HttpStatus { status, .. } => {
                let code = match *status {
                    401 | 407 => ErrorCode::AuthRequired,
                    403 | 410 => ErrorCode::LinkExpired,
                    404 => ErrorCode::NotFound,
                    _ => ErrorCode::ProbeFailed,
                };
                (code, Some(*status))
            }
            Self::Network(_) | Self::Ftp(_) | Self::Proxy(_) | Self::ZipPreview(_) => {
                (ErrorCode::ProbeFailed, None)
            }
            Self::RemoteFileChanged { .. } => (ErrorCode::RemoteFileChanged, None),
            Self::ChecksumMismatch { .. } => (ErrorCode::ChecksumMismatch, None),
            Self::FileConflict { .. } => (ErrorCode::FileConflict, None),
            Self::AntivirusThreat { .. } => (ErrorCode::AntivirusDetected, None),
            Self::AntivirusScanError { .. } => (ErrorCode::InternalError, None),
            Self::BatchPattern(_) => (ErrorCode::InvalidParams, None),
            Self::DrmProtected(_) => (ErrorCode::DrmProtected, None),
            Self::FfmpegMissing(_) => (ErrorCode::FfmpegMissing, None),
            Self::Media(_) => (ErrorCode::ProbeFailed, None),
            Self::TorrentMetadata(_) => (ErrorCode::TorrentMetadataFailed, None),
            Self::TorrentPeer(_) => (ErrorCode::TorrentPeerError, None),
            Self::Io(err) => {
                let is_win_disk_full = matches!(err.raw_os_error(), Some(112 | 39));
                let code = match err.kind() {
                    std::io::ErrorKind::StorageFull => ErrorCode::DiskFull,
                    _ if is_win_disk_full => ErrorCode::DiskFull,
                    std::io::ErrorKind::PermissionDenied => ErrorCode::PathAccessDenied,
                    std::io::ErrorKind::NotFound => ErrorCode::NotFound,
                    _ => ErrorCode::InternalError,
                };
                (code, None)
            }
            Self::Db(_) | Self::Cancelled | Self::Internal(_) => (ErrorCode::InternalError, None),
        };

        DownloadErrorInfo {
            code,
            http_status,
            message: sanitize_error_text(&self.to_string()),
            occurred_at_ms: Utc::now().timestamp_millis(),
            attempts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    #[test]
    fn maps_io_error_kinds_to_accurate_error_codes() {
        let perm = CoreError::Io(std::io::Error::from(ErrorKind::PermissionDenied));
        assert_eq!(perm.to_error_info(0).code, ErrorCode::PathAccessDenied);

        let missing = CoreError::Io(std::io::Error::from(ErrorKind::NotFound));
        assert_eq!(missing.to_error_info(0).code, ErrorCode::NotFound);

        let full = CoreError::Io(std::io::Error::from(ErrorKind::StorageFull));
        assert_eq!(full.to_error_info(0).code, ErrorCode::DiskFull);

        let other = CoreError::Io(std::io::Error::new(ErrorKind::BrokenPipe, "pipe broken"));
        assert_eq!(other.to_error_info(0).code, ErrorCode::InternalError);
    }

    #[test]
    fn maps_remote_file_changed_and_checksum_mismatch_distinctly() {
        let changed = CoreError::RemoteFileChanged {
            expected: "ETag=\"a\"".to_string(),
            actual: "ETag=\"b\"".to_string(),
        };
        assert_eq!(changed.to_error_info(1).code, ErrorCode::RemoteFileChanged);

        let checksum = CoreError::ChecksumMismatch {
            expected: "deadbeef".to_string(),
            actual: "cafebabe".to_string(),
        };
        assert_eq!(checksum.to_error_info(1).code, ErrorCode::ChecksumMismatch);
    }
}
