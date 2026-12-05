use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::error::RpcError;
use crate::types::{
    DownloadState, DownloadSummary, GrabberProject, MediaManifestSummary, MediaToolKind,
    PostQueueAction, QueueConfig, SyncTrackedUrl, ToolInstallStage,
};

/// Wire protocol major version.
pub const PROTOCOL_VERSION: u8 = 1;

/// Maximum length-prefixed JSON frame size across Named Pipes (16 MiB).
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Originating client type on IPC connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    UiMain,
    UiBasket,
    UiDialog,
    Cli,
    NmhChrome,
    NmhFirefox,
}

/// Unified discriminated JSON-RPC/event envelope (`docs/PROTOCOL.md` §1.1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireMessage {
    Req {
        v: u8,
        id: String,
        client: ClientKind,
        method: String,
        #[serde(default)]
        params: Value,
    },
    Res {
        v: u8,
        id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<RpcError>,
    },
    Evt {
        v: u8,
        seq: u64,
        #[serde(flatten)]
        event: Box<ServerEvent>,
    },
}

impl WireMessage {
    pub fn request(
        client: ClientKind,
        method: impl Into<String>,
        params: Value,
    ) -> (String, Self) {
        let id = Uuid::now_v7().to_string();
        let msg = Self::Req {
            v: PROTOCOL_VERSION,
            id: id.clone(),
            client,
            method: method.into(),
            params,
        };
        (id, msg)
    }

    pub fn ok_response(id: String, result: Value) -> Self {
        Self::Res {
            v: PROTOCOL_VERSION,
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    pub fn err_response(id: String, error: RpcError) -> Self {
        Self::Res {
            v: PROTOCOL_VERSION,
            id,
            ok: false,
            result: None,
            error: Some(error),
        }
    }
}

/// Adaptive UI telemetry cadence modes (`docs/PROTOCOL.md` §5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum TelemetryMode {
    #[serde(rename = "interactive_60hz")]
    Interactive60Hz,
    #[default]
    #[serde(rename = "balanced_30hz")]
    Balanced30Hz,
    #[serde(rename = "background_15hz")]
    Background15Hz,
    #[serde(rename = "basket_4hz")]
    Basket4Hz,
    #[serde(rename = "idle_0hz")]
    Idle0Hz,
}

impl TelemetryMode {
    /// Returns the sampling interval in milliseconds, or `None` when parked at 0 Hz.
    pub fn interval_ms(self) -> Option<u64> {
        match self {
            Self::Interactive60Hz => Some(16),
            Self::Balanced30Hz => Some(33),
            Self::Background15Hz => Some(66),
            Self::Basket4Hz => Some(250),
            Self::Idle0Hz => None,
        }
    }
}

/// Compact per-download progress delta emitted inside `ProgressTick`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressDelta {
    pub id: Uuid,
    pub dl_bytes: u64,
    pub total_bytes: Option<u64>,
    pub bps: u64,
    pub eta_s: Option<u64>,
    pub conn: u32,
    pub stage_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_estimated: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub up_bps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peers: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeds: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seeding: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uploaded_bytes: Option<u64>,
}

/// Compact 4-tuple segment state `[start_byte, end_byte, downloaded_bytes, active_flag]`
/// emitted only for the currently inspected download.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectedSegments {
    pub id: Uuid,
    pub spans: Vec<[u64; 4]>,
}

/// Coalesced progress frame sampled at 30–60 Hz (or lower based on visibility).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProgressTick {
    pub tick_ms: i64,
    pub global_bps: u64,
    pub active_count: u32,
    pub queued_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overall_ratio: Option<f32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ProgressDelta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inspected_segments: Option<InspectedSegments>,
}

/// Discrete lifecycle and coalesced telemetry events emitted by the engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "topic", content = "payload")]
pub enum ServerEvent {
    #[serde(rename = "evt.item_added")]
    ItemAdded { item: DownloadSummary },
    #[serde(rename = "evt.state_changed")]
    StateChanged {
        id: Uuid,
        prev_state: DownloadState,
        item: DownloadSummary,
    },
    #[serde(rename = "evt.item_removed")]
    ItemRemoved { ids: Vec<Uuid> },
    #[serde(rename = "evt.queue_updated")]
    QueueUpdated { queue: QueueConfig },
    #[serde(rename = "evt.scheduled_downloads_updated")]
    ScheduledDownloadsUpdated { queue_id: String },
    #[serde(rename = "evt.post_queue_action_pending")]
    PostQueueActionPending {
        queue_id: String,
        action: PostQueueAction,
        grace_secs: u32,
    },
    #[serde(rename = "evt.focus_ui")]
    FocusUi { window: String },
    #[serde(rename = "evt.media_detected")]
    MediaDetected {
        tab_id: i64,
        summary: MediaManifestSummary,
    },
    #[serde(rename = "evt.grabber_updated")]
    GrabberUpdated { project: GrabberProject },
    #[serde(rename = "evt.sync_updated")]
    SyncUpdated { item: SyncTrackedUrl },
    #[serde(rename = "evt.tools_install_progress")]
    ToolsInstallProgress {
        tool: MediaToolKind,
        stage: ToolInstallStage,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    #[serde(rename = "evt.torrent_prompt_requested")]
    TorrentPromptRequested {
        input: String,
        source: String,
        ephemeral_session: bool,
    },
    #[serde(rename = "evt.add_download_prompt_requested")]
    AddDownloadPromptRequested {
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_page_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        manifest: Option<MediaManifestSummary>,
        #[serde(default)]
        focus_trim: bool,
        #[serde(default)]
        ephemeral_session: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_token: Option<String>,
    },
    #[serde(rename = "evt.progress_tick")]
    ProgressTick(ProgressTick),
}
