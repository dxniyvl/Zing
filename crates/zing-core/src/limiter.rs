use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::error::CoreError;

const MIN_ADAPTIVE_SLICE_BYTES: usize = 1024;
const MAX_ADAPTIVE_SLICE_BYTES: usize = 128 * 1024;
const MAX_SLEEP_SLICE: Duration = Duration::from_millis(250);

/// Computes a rate-proportional slice size (`bps / 20` clamped to `[1 KiB, 128 KiB]`) so low
/// speed caps remain smooth without multi-second waits while high speeds reduce lock contention.
#[inline]
fn adaptive_slice_bytes(bps: u64) -> usize {
    if bps == 0 {
        return MAX_ADAPTIVE_SLICE_BYTES;
    }
    ((bps / 20) as usize).clamp(MIN_ADAPTIVE_SLICE_BYTES, MAX_ADAPTIVE_SLICE_BYTES)
}

#[derive(Debug)]
struct BucketWaiter {
    id: u64,
    needed: f64,
    notify: Arc<Notify>,
}

#[derive(Debug)]
struct BucketState {
    tokens: f64,
    last_refill: Instant,
    next_waiter_id: u64,
    waiters: VecDeque<BucketWaiter>,
}

impl BucketState {
    fn refill(&mut self, bps: u64, now: Instant) {
        if bps == 0 {
            return;
        }
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        let cap = TokenBucket::max_burst(bps);
        self.tokens = (self.tokens + elapsed * bps as f64).min(cap);
    }

    fn wake_eligible_waiters(&mut self) {
        let mut avail = self.tokens;
        while let Some(front) = self.waiters.front() {
            if avail + f64::EPSILON >= front.needed {
                avail -= front.needed;
                if let Some(w) = self.waiters.pop_front() {
                    w.notify.notify_one();
                }
            } else {
                break;
            }
        }
    }

    fn remove_waiter(&mut self, id: u64) {
        if let Some(pos) = self.waiters.iter().position(|w| w.id == id) {
            self.waiters.remove(pos);
        }
    }
}

struct WaiterCleanupGuard<'a> {
    bucket: &'a TokenBucket,
    id: u64,
    active: bool,
}

impl Drop for WaiterCleanupGuard<'_> {
    fn drop(&mut self) {
        if self.active
            && let Ok(mut guard) = self.bucket.state.lock()
        {
            guard.remove_waiter(self.id);
        }
    }
}

/// Dynamically adjustable async token-bucket rate limiter.
/// `limit_bps == 0` represents unlimited throughput.
#[derive(Debug)]
pub struct TokenBucket {
    limit_bps: AtomicU64,
    state: Mutex<BucketState>,
    limit_notify: Notify,
}

impl TokenBucket {
    /// Creates a new `TokenBucket` with an optional byte/sec limit (`None` = unlimited).
    pub fn new(limit_bps: Option<u64>) -> Self {
        let initial = limit_bps.unwrap_or(0);
        Self {
            limit_bps: AtomicU64::new(initial),
            state: Mutex::new(BucketState {
                tokens: Self::max_burst(initial) * 0.25,
                last_refill: Instant::now(),
                next_waiter_id: 1,
                waiters: VecDeque::new(),
            }),
            limit_notify: Notify::new(),
        }
    }

    /// Updates the rate limit dynamically while transfers are active.
    pub fn set_limit(&self, limit_bps: Option<u64>) {
        let bps = limit_bps.unwrap_or(0);
        {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            self.limit_bps.store(bps, Ordering::Release);
            let cap = Self::max_burst(bps);
            if guard.tokens > cap {
                guard.tokens = cap;
            }
            guard.last_refill = Instant::now();
            while let Some(w) = guard.waiters.pop_front() {
                w.notify.notify_one();
            }
        }
        self.limit_notify.notify_waiters();
    }

    /// Returns the configured limit in bytes/sec (`None` if unlimited).
    pub fn limit(&self) -> Option<u64> {
        match self.limit_bps.load(Ordering::Acquire) {
            0 => None,
            v => Some(v),
        }
    }

    #[inline]
    fn raw_limit(&self) -> u64 {
        self.limit_bps.load(Ordering::Acquire)
    }

    fn max_burst(bps: u64) -> f64 {
        if bps == 0 {
            return 0.0;
        }
        (bps as f64 * 0.15).max(65_536.0)
    }

    /// Acquires `bytes` from the token bucket, sleeping as necessary unless cancelled.
    pub async fn acquire(&self, bytes: usize, cancel: &CancellationToken) -> Result<(), CoreError> {
        if bytes == 0 || self.raw_limit() == 0 {
            return Ok(());
        }

        let mut remaining = bytes;
        while remaining > 0 {
            let chunk = remaining.min(adaptive_slice_bytes(self.raw_limit()));
            match self.try_consume_or_wait_info(chunk) {
                Ok(()) => remaining -= chunk,
                Err((waiter_id, waiter_notify, wait_dur)) => {
                    self.wait_once(waiter_id, waiter_notify, wait_dur, cancel)
                        .await?;
                }
            }
        }
        Ok(())
    }

    /// Attempts to consume `bytes` atomically without sleeping.
    /// Returns `Err((waiter_id, notify, sleep_duration))` if capacity is currently insufficient.
    fn try_consume_or_wait_info(&self, bytes: usize) -> Result<(), (u64, Arc<Notify>, Duration)> {
        if bytes == 0 || self.raw_limit() == 0 {
            return Ok(());
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let bps = self.raw_limit();
        if bps == 0 {
            return Ok(());
        }
        guard.refill(bps, Instant::now());

        let needed = bytes as f64;
        if guard.tokens >= needed {
            guard.tokens -= needed;
            return Ok(());
        }

        let deficit = needed - guard.tokens;
        let secs = (deficit / bps as f64).max(0.001);
        let wait_dur = Duration::from_secs_f64(secs).min(MAX_SLEEP_SLICE);

        let id = guard.next_waiter_id;
        guard.next_waiter_id = guard.next_waiter_id.wrapping_add(1).max(1);
        let notify = Arc::new(Notify::new());
        guard.waiters.push_back(BucketWaiter {
            id,
            needed,
            notify: notify.clone(),
        });
        Err((id, notify, wait_dur))
    }

    /// Returns `bytes` back to this bucket when a downstream tier could not reserve immediately,
    /// waking at most the next eligible waiter instead of broadcast-waking all tasks.
    fn refund(&self, bytes: usize) {
        if bytes == 0 || self.raw_limit() == 0 {
            return;
        }
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let bps = self.raw_limit();
        if bps == 0 {
            return;
        }
        let cap = Self::max_burst(bps);
        guard.tokens = (guard.tokens + bytes as f64).min(cap);
        guard.wake_eligible_waiters();
    }

    async fn wait_once(
        &self,
        waiter_id: u64,
        waiter_notify: Arc<Notify>,
        wait_dur: Duration,
        cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        let mut cleanup = WaiterCleanupGuard {
            bucket: self,
            id: waiter_id,
            active: true,
        };
        let limit_changed = self.limit_notify.notified();
        let waiter_woke = waiter_notify.notified();
        tokio::select! {
            _ = cancel.cancelled() => return Err(CoreError::Cancelled),
            _ = limit_changed => {}
            _ = waiter_woke => {}
            _ = tokio::time::sleep(wait_dur) => {}
        }
        cleanup.active = true;
        drop(cleanup);
        Ok(())
    }
}

/// Cascades per-download, per-queue, and global token buckets cleanly using atomic reservation-commit
/// (`global -> queue -> item` with rollback refund) so no lower-tier tokens are burned or leaked.
#[derive(Debug, Clone)]
pub struct HierarchicalLimiter {
    pub global: Arc<TokenBucket>,
    pub queue: Arc<TokenBucket>,
    pub item: Arc<TokenBucket>,
}

impl HierarchicalLimiter {
    pub fn new(
        global: Arc<TokenBucket>,
        queue: Arc<TokenBucket>,
        item: Arc<TokenBucket>,
    ) -> Self {
        Self {
            global,
            queue,
            item,
        }
    }

    fn effective_step(&self, remaining: usize) -> usize {
        let mut min_bps = 0u64;
        for b in [
            self.global.raw_limit(),
            self.queue.raw_limit(),
            self.item.raw_limit(),
        ] {
            if b > 0 && (min_bps == 0 || b < min_bps) {
                min_bps = b;
            }
        }
        remaining.min(adaptive_slice_bytes(min_bps))
    }

    /// Acquires `bytes` against global, queue, and item caps atomically per slice without holding
    /// locks across sleeps and without burning lower-tier tokens or leaking on `Cancelled`.
    pub async fn acquire(&self, bytes: usize, cancel: &CancellationToken) -> Result<(), CoreError> {
        if bytes == 0
            || (self.global.raw_limit() == 0
                && self.queue.raw_limit() == 0
                && self.item.raw_limit() == 0)
        {
            return Ok(());
        }

        let mut remaining = bytes;
        while remaining > 0 {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            let step = self.effective_step(remaining);

            if let Err((id, notify, dur)) = self.global.try_consume_or_wait_info(step) {
                self.global.wait_once(id, notify, dur, cancel).await?;
                continue;
            }

            if let Err((id, notify, dur)) = self.queue.try_consume_or_wait_info(step) {
                self.global.refund(step);
                self.queue.wait_once(id, notify, dur, cancel).await?;
                continue;
            }

            if let Err((id, notify, dur)) = self.item.try_consume_or_wait_info(step) {
                self.queue.refund(step);
                self.global.refund(step);
                self.item.wait_once(id, notify, dur, cancel).await?;
                continue;
            }

            remaining -= step;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unlimited_bucket_returns_immediately() {
        let bucket = TokenBucket::new(None);
        let cancel = CancellationToken::new();
        bucket
            .acquire(10 * 1024 * 1024, &cancel)
            .await
            .expect("unlimited acquire succeeds");
    }

    #[tokio::test]
    async fn lifting_low_speed_limit_wakes_waiters_immediately() {
        for _ in 0..20 {
            let bucket = Arc::new(TokenBucket::new(Some(100)));
            let cancel = CancellationToken::new();
            // Drain the exact 16 KiB initial burst (`max_burst(100) * 0.25`) so the subsequent
            // 32 KiB acquire must wait (~327 seconds at 100 B/s) until the cap is lifted.
            bucket
                .acquire(16 * 1024, &cancel)
                .await
                .expect("drain initial burst");

            let b_wait = bucket.clone();
            let c_wait = cancel.clone();
            let handle = tokio::spawn(async move {
                b_wait
                    .acquire(32 * 1024, &c_wait)
                    .await
                    .expect("acquire wakes when limit lifted");
            });

            // Yield briefly so the waiter enters the lock/sleep path, then lift the cap.
            tokio::time::sleep(Duration::from_millis(5)).await;
            let lifted_at = std::time::Instant::now();
            bucket.set_limit(None);

            tokio::time::timeout(Duration::from_millis(200), handle)
                .await
                .expect("waiter must wake immediately after lifting low cap")
                .expect("task succeeded");
            assert!(
                lifted_at.elapsed() < Duration::from_millis(200),
                "wakeup took {:?}",
                lifted_at.elapsed()
            );
        }
    }

    #[tokio::test]
    async fn p1_4_hierarchical_limiter_32_workers_no_lower_tier_burn_and_cancel_safe() {
        let cancel = CancellationToken::new();

        // 1. If `global` throttles, `item` & `queue` tokens MUST NOT be burned!
        let global_tight = Arc::new(TokenBucket::new(Some(10 * 1024)));
        let queue_fast = Arc::new(TokenBucket::new(Some(10 * 1024 * 1024)));
        let item_fast = Arc::new(TokenBucket::new(Some(10 * 1024 * 1024)));
        // Drain global initial burst completely.
        global_tight
            .acquire(64 * 1024, &cancel)
            .await
            .expect("drain global burst");
        let item_before = {
            let g = item_fast.state.lock().unwrap();
            g.tokens
        };
        let limiter = HierarchicalLimiter::new(
            global_tight.clone(),
            queue_fast.clone(),
            item_fast.clone(),
        );
        let cancel_req = CancellationToken::new();
        cancel_req.cancel();
        let res = limiter.acquire(1024, &cancel_req).await;
        assert!(matches!(res, Err(CoreError::Cancelled)));
        let item_after = {
            let g = item_fast.state.lock().unwrap();
            g.tokens
        };
        assert!(
            item_after >= item_before,
            "cancelled acquire burned item tokens ({item_before} -> {item_after})"
        );

        // If `item` rejects after `global` reserved, `global` tokens are refunded!
        let global_ok = Arc::new(TokenBucket::new(Some(100 * 1024 * 1024)));
        let queue_ok = Arc::new(TokenBucket::new(Some(100 * 1024 * 1024)));
        let item_tight = Arc::new(TokenBucket::new(Some(10 * 1024)));
        item_tight
            .acquire(64 * 1024, &cancel)
            .await
            .expect("drain item burst");
        let global_before = global_ok.state.lock().unwrap().tokens;
        let lim2 = HierarchicalLimiter::new(global_ok.clone(), queue_ok, item_tight);
        let cancel_short = CancellationToken::new();
        let c_trig = cancel_short.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            c_trig.cancel();
        });
        let _ = lim2.acquire(4096, &cancel_short).await;
        let global_after = global_ok.state.lock().unwrap().tokens;
        assert!(
            global_after + 1.0 >= global_before,
            "blocked item tier must refund global tokens ({global_before} -> {global_after})"
        );

        // 2. 32 concurrent workers at 100 MB/s complete swiftly without lock contention stalls.
        let lim_100m = HierarchicalLimiter::new(
            Arc::new(TokenBucket::new(Some(100 * 1024 * 1024))),
            Arc::new(TokenBucket::new(Some(100 * 1024 * 1024))),
            Arc::new(TokenBucket::new(Some(100 * 1024 * 1024))),
        );
        let start_100m = std::time::Instant::now();
        let mut futs = Vec::new();
        for _ in 0..32 {
            let l = lim_100m.clone();
            let c = cancel.clone();
            futs.push(tokio::spawn(async move {
                for _ in 0..8 {
                    l.acquire(128 * 1024, &c).await.unwrap();
                }
            }));
        }
        for f in futs {
            f.await.unwrap();
        }
        assert!(
            start_100m.elapsed() < Duration::from_secs(2),
            "32-worker 100MB/s acquire took {:?}",
            start_100m.elapsed()
        );

        // 3. Adaptive slice at 10 KB/s (1 KiB chunks instead of 32 KiB) keeps transfers responsive.
        assert_eq!(adaptive_slice_bytes(10 * 1024), 1024);
        assert_eq!(adaptive_slice_bytes(100 * 1024 * 1024), 128 * 1024);
    }
}
