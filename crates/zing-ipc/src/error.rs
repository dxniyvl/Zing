use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Canonical RPC and download error codes aligned with `docs/PROTOCOL.md`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InvalidParams,
    NotFound,
    InvalidStateTransition,
    UnsupportedScheme,
    DrmProtected,
    DiskFull,
    PathAccessDenied,
    ProbeFailed,
    AuthRequired,
    LinkExpired,
    FfmpegMissing,
    ChecksumMismatch,
    RemoteFileChanged,
    AntivirusDetected,
    FileConflict,
    TorrentMetadataFailed,
    TorrentPeerError,
    InternalError,
}

/// Structured RPC error returned across IPC boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl RpcError {
    /// Creates a new `RpcError` without extra details.
    pub fn new(code: ErrorCode, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
            details: None,
        }
    }
}
