use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::error::CoreError;

const MAX_SLICE_BYTES: usize = 32 * 1024;
const MAX_SLEEP_SLICE: Duration = Duration::from_millis(250);

#[derive(Debug)]
struct BucketState {
    tokens: f64,
    last_refill: Instant,
}

/// Dynamically adjustable async token-bucket rate limiter.
/// `limit_bps == 0` represents unlimited throughput.
#[derive(Debug)]
pub struct TokenBucket {
    limit_bps: AtomicU64,
    state: Mutex<BucketState>,
    notify: Notify,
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
            }),
            notify: Notify::new(),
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
        }
        self.notify.notify_waiters();
    }

    /// Returns the configured limit in bytes/sec (`None` if unlimited).
    pub fn limit(&self) -> Option<u64> {
        match self.limit_bps.load(Ordering::Acquire) {
            0 => None,
            v => Some(v),
        }
    }

    fn max_burst(bps: u64) -> f64 {
        if bps == 0 {
            return 0.0;
        }
        (bps as f64 * 0.15).max(65_536.0)
    }

    /// Acquires `bytes` from the token bucket, sleeping as necessary unless cancelled.
    pub async fn acquire(&self, bytes: usize, cancel: &CancellationToken) -> Result<(), CoreError> {
        if bytes == 0 || self.limit_bps.load(Ordering::Acquire) == 0 {
            return Ok(());
        }

        let mut remaining = bytes;
        while remaining > 0 {
            let chunk = remaining.min(MAX_SLICE_BYTES);
            self.acquire_slice(chunk, cancel).await?;
            remaining -= chunk;
        }
        Ok(())
    }

    async fn acquire_slice(&self, bytes: usize, cancel: &CancellationToken) -> Result<(), CoreError> {
        loop {
            if self.limit_bps.load(Ordering::Acquire) == 0 {
                return Ok(());
            }

            let notified = self.notify.notified();
            tokio::pin!(notified);

            let wait_dur = {
                let mut guard = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // Re-read limit inside lock so `set_limit` is totally ordered with `enable()`.
                let bps = self.limit_bps.load(Ordering::Acquire);
                if bps == 0 {
                    return Ok(());
                }

                let now = Instant::now();
                let elapsed = now.duration_since(guard.last_refill).as_secs_f64();
                guard.last_refill = now;

                let cap = Self::max_burst(bps);
                guard.tokens = (guard.tokens + elapsed * bps as f64).min(cap);

                let needed = bytes as f64;
                if guard.tokens >= needed {
                    guard.tokens -= needed;
                    return Ok(());
                }

                // Register waiter BEFORE releasing `state` so `set_limit` cannot miss our wakeup.
                notified.as_mut().enable();

                let deficit = needed - guard.tokens;
                let secs = (deficit / bps as f64).max(0.001);
                Duration::from_secs_f64(secs).min(MAX_SLEEP_SLICE)
            };

            tokio::select! {
                _ = cancel.cancelled() => return Err(CoreError::Cancelled),
                _ = notified => continue,
                _ = tokio::time::sleep(wait_dur) => continue,
            }
        }
    }
}

/// Cascades per-download, per-queue, and global token buckets cleanly.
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

    /// Acquires `bytes` against per-item, per-queue, and global caps without holding locks across sleeps.
    pub async fn acquire(&self, bytes: usize, cancel: &CancellationToken) -> Result<(), CoreError> {
        let mut remaining = bytes;
        while remaining > 0 {
            let step = remaining.min(MAX_SLICE_BYTES);
            self.item.acquire(step, cancel).await?;
            self.queue.acquire(step, cancel).await?;
            self.global.acquire(step, cancel).await?;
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
}
