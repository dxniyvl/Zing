use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use zing_ipc::{
    DownloadState, InspectedSegments, ProgressDelta, ProgressTick, TelemetryMode,
};

use crate::engine::segment::SegmentPool;

const ETA_NONE_SENTINEL: u64 = u64::MAX;
const STAGE_PCT_NONE_BITS: u32 = u32::MAX;

#[inline]
fn encode_download_state(s: DownloadState) -> u8 {
    match s {
        DownloadState::Queued => 0,
        DownloadState::Probing => 1,
        DownloadState::Downloading => 2,
        DownloadState::Paused => 3,
        DownloadState::Error => 4,
        DownloadState::Merging => 5,
        DownloadState::Scanning => 6,
        DownloadState::Completed => 7,
    }
}

#[inline]
fn decode_download_state(v: u8) -> DownloadState {
    match v {
        0 => DownloadState::Queued,
        1 => DownloadState::Probing,
        2 => DownloadState::Downloading,
        3 => DownloadState::Paused,
        4 => DownloadState::Error,
        5 => DownloadState::Merging,
        6 => DownloadState::Scanning,
        _ => DownloadState::Completed,
    }
}

/// Shared lock-free telemetry counters for one active download.
#[derive(Debug)]
pub struct ActiveTelemetry {
    pub id: Uuid,
    pub total_bytes: AtomicU64,
    pub has_total: std::sync::atomic::AtomicBool,
    pub downloaded_bytes: AtomicU64,
    /// Bytes restored from local resume cache (excluded from network EWMA speed calculation).
    pub cached_bytes: AtomicU64,
    pub active_connections: AtomicU32,
    pub speed_bps: AtomicU64,
    eta_seconds_raw: AtomicU64,
    state_raw: AtomicU8,
    stage_pct_raw: AtomicU32,
    pub segment_pool: Mutex<Option<Arc<SegmentPool>>>,
}

impl ActiveTelemetry {
    pub fn new(id: Uuid, total_bytes: Option<u64>, downloaded_bytes: u64, state: DownloadState) -> Self {
        Self {
            id,
            total_bytes: AtomicU64::new(total_bytes.unwrap_or(0)),
            has_total: std::sync::atomic::AtomicBool::new(total_bytes.is_some()),
            downloaded_bytes: AtomicU64::new(downloaded_bytes),
            cached_bytes: AtomicU64::new(0),
            active_connections: AtomicU32::new(0),
            speed_bps: AtomicU64::new(0),
            eta_seconds_raw: AtomicU64::new(ETA_NONE_SENTINEL),
            state_raw: AtomicU8::new(encode_download_state(state)),
            stage_pct_raw: AtomicU32::new(STAGE_PCT_NONE_BITS),
            segment_pool: Mutex::new(None),
        }
    }

    pub fn set_total_bytes(&self, total: Option<u64>) {
        if let Some(t) = total {
            self.total_bytes.store(t, Ordering::Relaxed);
            self.has_total.store(true, Ordering::Relaxed);
        } else {
            self.has_total.store(false, Ordering::Relaxed);
        }
    }

    pub fn set_pool(&self, pool: Option<Arc<SegmentPool>>) {
        if let Ok(mut g) = self.segment_pool.lock() {
            *g = pool;
        }
    }

    pub fn set_state(&self, state: DownloadState) {
        self.state_raw
            .store(encode_download_state(state), Ordering::Relaxed);
    }

    pub fn state(&self) -> DownloadState {
        decode_download_state(self.state_raw.load(Ordering::Relaxed))
    }

    pub fn set_downloaded_bytes(&self, bytes: u64) {
        self.downloaded_bytes.store(bytes, Ordering::Relaxed);
    }

    pub fn add_cached_bytes(&self, bytes: u64) {
        self.cached_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn set_stage_pct(&self, pct: Option<f32>) {
        let bits = match pct {
            Some(v) if v.is_finite() => v.to_bits(),
            _ => STAGE_PCT_NONE_BITS,
        };
        self.stage_pct_raw.store(bits, Ordering::Relaxed);
    }

    pub fn stage_pct(&self) -> Option<f32> {
        let bits = self.stage_pct_raw.load(Ordering::Relaxed);
        if bits == STAGE_PCT_NONE_BITS {
            None
        } else {
            Some(f32::from_bits(bits))
        }
    }

    pub fn set_eta_seconds(&self, eta: Option<u64>) {
        self.eta_seconds_raw
            .store(eta.unwrap_or(ETA_NONE_SENTINEL), Ordering::Relaxed);
    }

    pub fn eta_seconds(&self) -> Option<u64> {
        let raw = self.eta_seconds_raw.load(Ordering::Relaxed);
        if raw == ETA_NONE_SENTINEL {
            None
        } else {
            Some(raw)
        }
    }
}

struct SpeedTracker {
    prev_bytes: u64,
    prev_time: Instant,
    ewma_bps: f64,
    last_emitted_bytes: u64,
    last_emitted_conn: u32,
}

/// Coalesces atomic byte counters from all active workers at 30–60 Hz (or parks at 0 Hz when idle)
/// and publishes `ProgressTick` snapshots over a `watch` channel (latest-wins backpressure).
#[derive(Debug)]
pub struct TelemetryController {
    mode: Mutex<TelemetryMode>,
    inspected_id: Mutex<Option<Uuid>>,
    /// Wakes the telemetry loop ONLY when parked at 0 Hz idle (never breaks active cadence!).
    activity_wake: Arc<Notify>,
    /// Wakes the telemetry loop immediately when UI changes `TelemetryMode` or `inspected_id`.
    mode_wake: Arc<Notify>,
    tick_tx: watch::Sender<Option<ProgressTick>>,
}

impl TelemetryController {
    pub fn spawn(
        active_map: Arc<Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>>,
        queued_count: Arc<AtomicU32>,
        shutdown: CancellationToken,
    ) -> Arc<Self> {
        let (tick_tx, _) = watch::channel(None);
        let controller = Arc::new(Self {
            mode: Mutex::new(TelemetryMode::Balanced30Hz),
            inspected_id: Mutex::new(None),
            activity_wake: Arc::new(Notify::new()),
            mode_wake: Arc::new(Notify::new()),
            tick_tx,
        });

        let ctrl_clone = controller.clone();
        tokio::spawn(async move {
            run_telemetry_loop(ctrl_clone, active_map, queued_count, shutdown).await;
        });

        controller
    }

    pub fn set_mode(&self, mode: TelemetryMode) {
        if let Ok(mut g) = self.mode.lock() {
            *g = mode;
        }
        self.mode_wake.notify_one();
    }

    pub fn mode(&self) -> TelemetryMode {
        self.mode
            .lock()
            .map(|g| *g)
            .unwrap_or(TelemetryMode::Balanced30Hz)
    }

    pub fn set_inspected_download(&self, id: Option<Uuid>) {
        if let Ok(mut g) = self.inspected_id.lock() {
            *g = id;
        }
        self.mode_wake.notify_one();
    }

    pub fn has_inspected_download(&self) -> bool {
        self.inspected_id
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }

    pub fn notify_activity(&self) {
        self.activity_wake.notify_one();
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<ProgressTick>> {
        self.tick_tx.subscribe()
    }
}

async fn run_telemetry_loop(
    ctrl: Arc<TelemetryController>,
    active_map: Arc<Mutex<HashMap<Uuid, Arc<ActiveTelemetry>>>>,
    queued_count: Arc<AtomicU32>,
    shutdown: CancellationToken,
) {
    let mut trackers: HashMap<Uuid, SpeedTracker> = HashMap::new();

    loop {
        if shutdown.is_cancelled() {
            break;
        }

        let mode = ctrl.mode();
        let interval_ms = mode.interval_ms();

        let entries: Vec<Arc<ActiveTelemetry>> = active_map
            .lock()
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default();

        if interval_ms.is_none() || entries.is_empty() {
            trackers.clear();
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = ctrl.activity_wake.notified() => continue,
                _ = ctrl.mode_wake.notified() => continue,
            }
        }

        let include_segments = matches!(
            mode,
            TelemetryMode::Interactive60Hz | TelemetryMode::Balanced30Hz
        );
        let include_row_deltas = !matches!(mode, TelemetryMode::Basket4Hz);
        let is_basket = matches!(mode, TelemetryMode::Basket4Hz);

        let now = Instant::now();
        let inspected = if include_segments {
            ctrl.inspected_id.lock().ok().and_then(|g| *g)
        } else {
            None
        };
        let mut deltas = Vec::new();
        let mut global_bps = 0u64;
        let mut inspected_segments = None;
        let mut basket_dl_sum = 0u64;
        let mut basket_total_sum = 0u64;

        // Prune completed entries from speed trackers.
        trackers.retain(|id, _| entries.iter().any(|e| e.id == *id));

        for entry in &entries {
            let dl_bytes = if let Some(pool) = entry.segment_pool.lock().ok().and_then(|g| g.clone()) {
                let sum = pool.total_downloaded_bytes();
                entry.downloaded_bytes.store(sum, Ordering::Relaxed);
                entry
                    .active_connections
                    .store(pool.active_connection_count(), Ordering::Relaxed);
                if include_segments && inspected == Some(entry.id) {
                    let spans = pool
                        .snapshot_spans()
                        .into_iter()
                        .map(|s| [s.start_byte, s.end_byte, s.downloaded_bytes, u64::from(s.active)])
                        .collect();
                    inspected_segments = Some(InspectedSegments {
                        id: entry.id,
                        spans,
                    });
                }
                sum
            } else {
                entry.downloaded_bytes.load(Ordering::Relaxed)
            };

            let total_bytes = if entry.has_total.load(Ordering::Relaxed) {
                Some(entry.total_bytes.load(Ordering::Relaxed))
            } else {
                None
            };
            let conn = entry.active_connections.load(Ordering::Relaxed);
            let stage_pct = entry.stage_pct();

            if let Some(tot) = total_bytes
                && tot > 0
            {
                basket_dl_sum = basket_dl_sum.saturating_add(dl_bytes.min(tot));
                basket_total_sum = basket_total_sum.saturating_add(tot);
            }

            let net_bytes = dl_bytes.saturating_sub(entry.cached_bytes.load(Ordering::Relaxed));
            let tracker = trackers.entry(entry.id).or_insert_with(|| SpeedTracker {
                prev_bytes: net_bytes,
                prev_time: now,
                ewma_bps: 0.0,
                last_emitted_bytes: u64::MAX,
                last_emitted_conn: u32::MAX,
            });

            let dt = now.duration_since(tracker.prev_time).as_secs_f64();
            if dt >= 0.01 {
                let inst_bps = net_bytes.saturating_sub(tracker.prev_bytes) as f64 / dt;
                // Exponential smoothing (~250 ms time constant)
                let alpha = 1.0 - (-dt / 0.25).exp();
                tracker.ewma_bps = tracker.ewma_bps * (1.0 - alpha) + inst_bps * alpha;
                tracker.prev_bytes = net_bytes;
                tracker.prev_time = now;
            }

            let bps = tracker.ewma_bps.round().max(0.0) as u64;
            global_bps = global_bps.saturating_add(bps);

            let eta_s = match (total_bytes, bps) {
                (Some(tot), s) if s > 0 && tot >= dl_bytes => Some((tot - dl_bytes) / s),
                _ => None,
            };

            // Always update live per-item speed/ETA counters so `get_download()` / `list_downloads()` stay fresh.
            entry.speed_bps.store(bps, Ordering::Relaxed);
            entry.set_eta_seconds(eta_s);

            if include_row_deltas
                && (tracker.last_emitted_bytes != dl_bytes
                    || tracker.last_emitted_conn != conn
                    || stage_pct.is_some()
                    || bps > 0)
            {
                tracker.last_emitted_bytes = dl_bytes;
                tracker.last_emitted_conn = conn;
                deltas.push(ProgressDelta {
                    id: entry.id,
                    dl_bytes,
                    total_bytes,
                    bps,
                    eta_s,
                    conn,
                    stage_pct,
                });
            }
        }

        let overall_ratio = if is_basket {
            let ratio = if basket_total_sum > 0 {
                (basket_dl_sum as f64 / basket_total_sum as f64).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            Some(ratio)
        } else {
            None
        };

        let tick = ProgressTick {
            tick_ms: Utc::now().timestamp_millis(),
            global_bps,
            active_count: entries.len() as u32,
            queued_count: queued_count.load(Ordering::Relaxed),
            overall_ratio,
            items: if include_row_deltas {
                deltas
            } else {
                Vec::new()
            },
            inspected_segments: if include_segments {
                inspected_segments
            } else {
                None
            },
        };
        let _ = ctrl.tick_tx.send(Some(tick));

        let sleep_dur = Duration::from_millis(interval_ms.unwrap_or(33));
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = ctrl.mode_wake.notified() => {}
            _ = tokio::time::sleep(sleep_dur) => {}
        }
    }
}
