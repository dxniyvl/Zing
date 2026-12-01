use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use zing_ipc::SegmentSpan;

/// Minimum remaining unreserved bytes required before an active segment can be split.
pub const MIN_SPLIT_BYTES: u64 = 512 * 1024;
const ALIGN_BYTES: u64 = 4096;

#[derive(Debug, Clone, Copy)]
struct SegmentBounds {
    committed: u64,
    reserved: u64,
    end: u64,
}

/// Thread-safe state for a single contiguous byte-range segment `[start_byte, end_byte)`.
#[derive(Debug)]
pub struct ActiveSegment {
    pub index: u32,
    pub start_byte: u64,
    bounds: Mutex<SegmentBounds>,
    committed_atomic: AtomicU64,
    end_atomic: AtomicU64,
    active_atomic: AtomicBool,
    recent_bps: AtomicU64,
    last_progress_ms: AtomicU64,
    created_at: Instant,
}

impl ActiveSegment {
    pub fn new(index: u32, start_byte: u64, committed: u64, end_byte: u64) -> Self {
        Self {
            index,
            start_byte,
            bounds: Mutex::new(SegmentBounds {
                committed,
                reserved: committed,
                end: end_byte,
            }),
            committed_atomic: AtomicU64::new(committed),
            end_atomic: AtomicU64::new(end_byte),
            active_atomic: AtomicBool::new(false),
            recent_bps: AtomicU64::new(0),
            last_progress_ms: AtomicU64::new(0),
            created_at: Instant::now(),
        }
    }

    fn mark_progress(&self) {
        self.last_progress_ms
            .store(self.created_at.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    pub fn set_active(&self, active: bool) {
        self.active_atomic.store(active, Ordering::Relaxed);
        if active {
            self.mark_progress();
        }
    }

    pub fn is_active(&self) -> bool {
        self.active_atomic.load(Ordering::Relaxed)
    }

    pub fn update_speed_sample(&self, bps: u64) {
        self.recent_bps.store(bps, Ordering::Relaxed);
        self.mark_progress();
    }

    pub fn current_committed(&self) -> u64 {
        self.committed_atomic.load(Ordering::Acquire)
    }

    pub fn current_end(&self) -> u64 {
        self.end_atomic.load(Ordering::Acquire)
    }

    pub fn is_complete(&self) -> bool {
        self.current_committed() >= self.current_end()
    }

    /// Returns remaining bytes to request from the remote server (`reserved..end`), or `None` if finished.
    pub fn next_request_range(&self) -> Option<(u64, u64)> {
        let mut guard = self.bounds.lock().ok()?;
        // Reset any uncommitted reservation before starting a fresh HTTP range request.
        guard.reserved = guard.committed;
        if guard.committed >= guard.end {
            return None;
        }
        Some((guard.committed, guard.end))
    }

    /// Atomically reserves up to `requested_len` bytes before writing to disk.
    /// Clamps to `end` so a concurrent work-steal split never causes overlapping writes.
    pub fn reserve_write(&self, requested_len: usize) -> Option<(u64, usize)> {
        let mut guard = self.bounds.lock().ok()?;
        if guard.reserved >= guard.end {
            return None;
        }
        let avail = (guard.end - guard.reserved) as usize;
        let allowed = requested_len.min(avail);
        if allowed == 0 {
            return None;
        }
        let offset = guard.reserved;
        guard.reserved += allowed as u64;
        Some((offset, allowed))
    }

    /// Commits `written_len` bytes after `write_all_at` succeeds.
    pub fn commit_write(&self, written_len: usize) {
        if let Ok(mut guard) = self.bounds.lock() {
            guard.committed = (guard.committed + written_len as u64).min(guard.end);
            self.committed_atomic
                .store(guard.committed, Ordering::Release);
            self.mark_progress();
        }
    }

    /// Rolls back uncommitted reserved bytes if a write or stream fails before commit.
    pub fn rollback_reserved(&self) {
        if let Ok(mut guard) = self.bounds.lock() {
            guard.reserved = guard.committed;
        }
    }

    /// Attempts to bisect this segment if more than `MIN_SPLIT_BYTES` remain unreserved.
    /// Returns `(new_start, new_end)` for the stolen upper half if successful.
    fn try_bisect(&self) -> Option<(u64, u64)> {
        let mut guard = self.bounds.lock().ok()?;
        let remaining = guard.end.saturating_sub(guard.reserved);
        if remaining <= MIN_SPLIT_BYTES {
            return None;
        }

        let raw_mid = guard.reserved + remaining / 2;
        let aligned_mid = (raw_mid / ALIGN_BYTES) * ALIGN_BYTES;
        let midpoint = if aligned_mid > guard.reserved && aligned_mid < guard.end {
            aligned_mid
        } else {
            raw_mid
        };

        if midpoint <= guard.reserved || guard.end.saturating_sub(midpoint) < 64 * 1024 {
            return None;
        }

        let old_end = guard.end;
        guard.end = midpoint;
        self.end_atomic.store(midpoint, Ordering::Release);
        Some((midpoint, old_end))
    }

    pub fn estimated_remaining_secs(&self) -> Option<(f64, u64)> {
        let guard = self.bounds.lock().ok()?;
        let remaining = guard.end.saturating_sub(guard.reserved);
        if remaining <= MIN_SPLIT_BYTES {
            return None;
        }
        let mut bps = self.recent_bps.load(Ordering::Relaxed);
        if bps == 0 {
            let elapsed = self.created_at.elapsed().as_secs_f64();
            let done = guard.committed.saturating_sub(self.start_byte);
            if elapsed > 0.05 && done > 0 {
                bps = (done as f64 / elapsed) as u64;
            }
        }
        // Treat unknown/zero-throughput active sockets as slow, and exponentially decay apparent
        // throughput when an active segment stalls for >= 2s so healthy workers steal its range.
        let now_ms = self.created_at.elapsed().as_millis() as u64;
        let last_ms = self.last_progress_ms.load(Ordering::Relaxed);
        let stalled_secs = now_ms.saturating_sub(last_ms) as f64 / 1000.0;
        let base_bps = bps.max(16 * 1024) as f64;
        let effective_bps = if self.is_active() && stalled_secs >= 2.0 {
            (base_bps / (1.0 + stalled_secs * 4.0)).max(1024.0)
        } else {
            base_bps
        };
        Some((remaining as f64 / effective_bps, remaining))
    }

    pub fn to_span(&self) -> SegmentSpan {
        let (committed, end) = match self.bounds.lock() {
            Ok(guard) => (guard.committed, guard.end),
            Err(_) => (
                self.committed_atomic.load(Ordering::Acquire),
                self.end_atomic.load(Ordering::Acquire),
            ),
        };
        SegmentSpan {
            index: self.index,
            start_byte: self.start_byte,
            end_byte: end,
            downloaded_bytes: committed.saturating_sub(self.start_byte),
            active: self.active_atomic.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug)]
struct PoolState {
    segments: Vec<Arc<ActiveSegment>>,
    unclaimed: VecDeque<Arc<ActiveSegment>>,
}

/// Validates persisted SQLite `SegmentSpan` metadata against `total_bytes` and the actual
/// on-disk `.zingpart` file length (`part_file_len`, or `None` if `.zingpart` is missing).
///
/// Rejects corrupt, overlapping, gapped, out-of-bounds, or truncated `.zingpart` state so
/// resume never produces silent zero-filled corruption.
pub fn validate_persisted_segments(
    spans: &[SegmentSpan],
    total_bytes: u64,
    part_file_len: Option<u64>,
) -> Result<(), String> {
    if total_bytes == 0 {
        return Ok(());
    }
    if spans.is_empty() {
        return Err("persisted segment table is empty for non-empty download".to_string());
    }

    let mut sorted: Vec<SegmentSpan> = spans.to_vec();
    sorted.sort_by_key(|s| (s.start_byte, s.end_byte));

    let mut cursor = 0u64;
    let mut max_committed = 0u64;
    let mut any_downloaded = false;

    for span in &sorted {
        if span.start_byte > span.end_byte {
            return Err(format!(
                "corrupt segment {}: start_byte {} > end_byte {}",
                span.index, span.start_byte, span.end_byte
            ));
        }
        if span.end_byte > total_bytes {
            return Err(format!(
                "corrupt segment {}: end_byte {} exceeds total_bytes {}",
                span.index, span.end_byte, total_bytes
            ));
        }
        if span.start_byte != cursor {
            return Err(format!(
                "non-contiguous segment coverage at byte {cursor} (got start_byte {})",
                span.start_byte
            ));
        }
        let span_len = span.end_byte - span.start_byte;
        if span.downloaded_bytes > span_len {
            return Err(format!(
                "corrupt segment {}: downloaded_bytes {} exceeds span length {}",
                span.index, span.downloaded_bytes, span_len
            ));
        }
        if span.downloaded_bytes > 0 {
            any_downloaded = true;
            let committed_end = span.start_byte.saturating_add(span.downloaded_bytes);
            if committed_end > max_committed {
                max_committed = committed_end;
            }
        }
        cursor = span.end_byte;
    }

    if cursor != total_bytes {
        return Err(format!(
            "segment coverage ends at {cursor} instead of total_bytes {total_bytes}"
        ));
    }

    if any_downloaded {
        match part_file_len {
            None => {
                return Err(format!(
                    ".zingpart file is missing despite {max_committed} committed bytes"
                ));
            }
            Some(len) if len < max_committed => {
                return Err(format!(
                    ".zingpart file truncated ({len} bytes on disk < committed offset {max_committed})"
                ));
            }
            _ => {}
        }
    }

    Ok(())
}

/// Manages all byte-range segments for a single active download and coordinates work stealing.
/// Lock ordering invariant: `state` is ALWAYS acquired before any `ActiveSegment::bounds`.
#[derive(Debug)]
pub struct SegmentPool {
    state: Mutex<PoolState>,
    next_index: AtomicU32,
}

impl SegmentPool {
    /// Initializes a fresh pool partitioned across `num_connections` segments.
    pub fn new_partitioned(total_bytes: u64, num_connections: u32) -> Self {
        let count = num_connections.clamp(1, 32) as u64;
        let mut segments = Vec::with_capacity(count as usize);

        if total_bytes == 0 || count == 1 {
            let seg = Arc::new(ActiveSegment::new(0, 0, 0, total_bytes));
            let mut unclaimed = VecDeque::new();
            if !seg.is_complete() {
                unclaimed.push_back(seg.clone());
            }
            segments.push(seg);
            return Self {
                state: Mutex::new(PoolState {
                    segments,
                    unclaimed,
                }),
                next_index: AtomicU32::new(1),
            };
        }

        let chunk = total_bytes / count;
        let mut offset = 0u64;
        let mut unclaimed = VecDeque::with_capacity(count as usize);
        for idx in 0..count {
            let end = if idx + 1 == count {
                total_bytes
            } else {
                offset + chunk
            };
            let seg = Arc::new(ActiveSegment::new(idx as u32, offset, offset, end));
            if !seg.is_complete() {
                unclaimed.push_back(seg.clone());
            }
            segments.push(seg);
            offset = end;
        }

        Self {
            state: Mutex::new(PoolState {
                segments,
                unclaimed,
            }),
            next_index: AtomicU32::new(count as u32),
        }
    }

    /// Reconstructs a `SegmentPool` from persisted SQLite `SegmentSpan` records on resume.
    pub fn from_persisted(spans: Vec<SegmentSpan>) -> Self {
        let max_next = spans.iter().map(|s| s.index + 1).max().unwrap_or(0);
        let mut unclaimed = VecDeque::new();
        let segments: Vec<Arc<ActiveSegment>> = spans
            .into_iter()
            .map(|s| {
                let committed = s.start_byte.saturating_add(s.downloaded_bytes).min(s.end_byte);
                let seg = Arc::new(ActiveSegment::new(
                    s.index,
                    s.start_byte,
                    committed,
                    s.end_byte,
                ));
                if !seg.is_complete() {
                    unclaimed.push_back(seg.clone());
                }
                seg
            })
            .collect();

        Self {
            state: Mutex::new(PoolState {
                segments,
                unclaimed,
            }),
            next_index: AtomicU32::new(max_next),
        }
    }

    /// Returns all incomplete segments currently in the pool.
    pub fn incomplete_segments(&self) -> Vec<Arc<ActiveSegment>> {
        let Ok(guard) = self.state.lock() else {
            return Vec::new();
        };
        guard
            .segments
            .iter()
            .filter(|seg| !seg.is_complete())
            .cloned()
            .collect()
    }

    /// Pops the next unclaimed incomplete segment from the shared work queue, if any.
    pub fn pop_unclaimed_segment(&self) -> Option<Arc<ActiveSegment>> {
        let mut guard = self.state.lock().ok()?;
        while let Some(seg) = guard.unclaimed.pop_front() {
            if !seg.is_complete() {
                return Some(seg);
            }
        }
        None
    }

    /// Atomically pops an unclaimed incomplete segment first, falling back to work stealing
    /// only once every unclaimed segment has been handed out.
    pub fn acquire_next_segment(&self) -> Option<Arc<ActiveSegment>> {
        let mut guard = self.state.lock().ok()?;
        while let Some(seg) = guard.unclaimed.pop_front() {
            if !seg.is_complete() {
                return Some(seg);
            }
        }
        self.try_steal_locked(&mut guard)
    }

    /// Returns a segment's uncommitted range back to the front of the unclaimed queue so a
    /// surviving worker picks it up after a worker exits (e.g. HTTP 429/503 step-down).
    pub fn requeue_segment(&self, seg: Arc<ActiveSegment>) {
        seg.rollback_reserved();
        seg.set_active(false);
        if seg.is_complete() {
            return;
        }
        if let Ok(mut guard) = self.state.lock()
            && !guard.unclaimed.iter().any(|s| s.index == seg.index)
        {
            guard.unclaimed.push_front(seg);
        }
    }

    /// Attempts to steal the upper half of the slowest remaining active segment (> 512 KiB left).
    /// Holds `self.state` across `donor.try_bisect()` and pushing the stolen twin so
    /// `snapshot_spans()` can never observe a shrunk donor without its stolen counterpart.
    pub fn try_steal_segment(&self) -> Option<Arc<ActiveSegment>> {
        let mut guard = self.state.lock().ok()?;
        self.try_steal_locked(&mut guard)
    }

    fn try_steal_locked(&self, guard: &mut PoolState) -> Option<Arc<ActiveSegment>> {
        // Pick donor with longest estimated remaining duration (tie-broken by largest remaining bytes).
        // Lock ordering: `self.state` (held) -> `ActiveSegment::bounds`.
        let mut scored: Vec<(f64, u64, usize)> = guard
            .segments
            .iter()
            .enumerate()
            .filter_map(|(i, seg)| {
                let (est_secs, rem) = seg.estimated_remaining_secs()?;
                Some((est_secs, rem, i))
            })
            .collect();

        scored.sort_by(|a, b| {
            b.0.partial_cmp(&a.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.1.cmp(&a.1))
        });

        for (_, _, idx_in_vec) in scored {
            let donor = &guard.segments[idx_in_vec];
            if let Some((new_start, new_end)) = donor.try_bisect() {
                let idx = self.next_index.fetch_add(1, Ordering::Relaxed);
                let stolen = Arc::new(ActiveSegment::new(idx, new_start, new_start, new_end));
                guard.segments.push(stolen.clone());
                return Some(stolen);
            }
        }

        None
    }

    /// Total committed bytes across all segments.
    pub fn total_downloaded_bytes(&self) -> u64 {
        let Ok(guard) = self.state.lock() else {
            return 0;
        };
        guard
            .segments
            .iter()
            .map(|s| s.current_committed().saturating_sub(s.start_byte))
            .sum()
    }

    /// Count of currently active worker segments.
    pub fn active_connection_count(&self) -> u32 {
        let Ok(guard) = self.state.lock() else {
            return 0;
        };
        guard.segments.iter().filter(|s| s.is_active()).count() as u32
    }

    /// Total number of segments created (initial + stolen).
    pub fn total_segments_count(&self) -> usize {
        self.state.lock().map(|g| g.segments.len()).unwrap_or(0)
    }

    /// Returns sorted segment spans for SQLite checkpointing and inspector telemetry.
    pub fn snapshot_spans(&self) -> Vec<SegmentSpan> {
        let Ok(guard) = self.state.lock() else {
            return Vec::new();
        };
        let mut spans: Vec<SegmentSpan> = guard.segments.iter().map(|s| s.to_span()).collect();
        spans.sort_by_key(|s| s.start_byte);
        spans
    }

    /// Returns true if every segment has committed up to its `end_byte`.
    pub fn all_complete(&self) -> bool {
        let Ok(guard) = self.state.lock() else {
            return false;
        };
        !guard.segments.is_empty() && guard.segments.iter().all(|s| s.is_complete())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_stealing_partitions_without_overlap() {
        let pool = SegmentPool::new_partitioned(8 * 1024 * 1024, 4);
        assert_eq!(pool.total_segments_count(), 4);

        let stolen = pool.try_steal_segment().expect("should steal half of a 2 MiB segment");
        assert_eq!(pool.total_segments_count(), 5);

        let spans = pool.snapshot_spans();
        let mut cursor = 0u64;
        for span in &spans {
            assert_eq!(span.start_byte, cursor);
            assert!(span.end_byte > span.start_byte);
            cursor = span.end_byte;
        }
        assert_eq!(cursor, 8 * 1024 * 1024);
        assert!(stolen.current_end() <= 8 * 1024 * 1024);
    }

    #[test]
    fn concurrent_bisect_and_snapshot_never_loses_byte_ranges() {
        let total = 64 * 1024 * 1024;
        let pool = Arc::new(SegmentPool::new_partitioned(total, 2));
        let done = Arc::new(AtomicBool::new(false));

        let stealer_pool = pool.clone();
        let stealer_done = done.clone();
        let stealer = std::thread::spawn(move || {
            while stealer_pool.try_steal_segment().is_some() {}
            stealer_done.store(true, Ordering::Release);
        });

        let mut snapshots_checked = 0usize;
        while !done.load(Ordering::Acquire) || snapshots_checked < 10 {
            let spans = pool.snapshot_spans();
            let mut cursor = 0u64;
            for span in &spans {
                assert_eq!(
                    span.start_byte, cursor,
                    "gap or overlap observed during concurrent steal: spans={spans:?}"
                );
                assert!(span.end_byte > span.start_byte);
                cursor = span.end_byte;
            }
            assert_eq!(
                cursor, total,
                "snapshot lost tail bytes during concurrent steal: spans={spans:?}"
            );
            snapshots_checked += 1;
        }

        stealer.join().expect("stealer thread finished");
        assert!(pool.total_segments_count() > 2);
    }

    #[test]
    fn requeue_segment_and_zombie_stall_decay_prioritize_stalled_donor() {
        let pool = SegmentPool::new_partitioned(8 * 1024 * 1024, 2);
        let seg0 = pool.pop_unclaimed_segment().expect("seg0");
        let seg1 = pool.pop_unclaimed_segment().expect("seg1");
        seg0.set_active(true);
        seg1.set_active(true);
        seg0.update_speed_sample(10 * 1024 * 1024);
        seg1.update_speed_sample(10 * 1024 * 1024);

        // Simulate `seg0` stalling for > 2 seconds while `seg1` stays freshly updated.
        seg0.last_progress_ms.store(0, Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(2100));
        seg1.update_speed_sample(10 * 1024 * 1024);

        let (est0, _) = seg0.estimated_remaining_secs().expect("est0");
        let (est1, _) = seg1.estimated_remaining_secs().expect("est1");
        assert!(
            est0 > est1 * 4.0,
            "stalled zombie segment should have much larger estimated remaining secs ({est0} vs {est1})"
        );

        let stolen = pool.try_steal_segment().expect("steal stalled seg0");
        assert_eq!(stolen.start_byte, 2 * 1024 * 1024);

        // Requeuing a stepped-down incomplete segment returns it to unclaimed without duplication.
        pool.requeue_segment(stolen.clone());
        pool.requeue_segment(stolen.clone());
        let reacquired = pool.pop_unclaimed_segment().expect("reacquire");
        assert_eq!(reacquired.index, stolen.index);
        assert!(pool.pop_unclaimed_segment().is_none());
    }
}
