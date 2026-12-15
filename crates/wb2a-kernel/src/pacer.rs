//! Concurrency limiter and request-spacing pacer with RAII permit drop guards.

use parking_lot::Mutex;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

const DEFAULT_MODEL_BUCKET: &str = "__global__";
const MAX_TRACKED_BUCKETS: usize = 64;

#[derive(Debug, Clone, Serialize)]
pub struct PacerMetrics {
    pub current_concurrency: usize,
    pub active_requests: usize,
    pub queued_requests: usize,
    pub waiting_requests: usize,
    pub total_requests: u64,
    pub total_success: u64,
    pub total_errors: u64,
    pub max_concurrency: usize,
}

#[derive(Debug)]
struct PacerInner {
    sem: Arc<Semaphore>,
    max_concurrency: usize,
    active: AtomicUsize,
    waiting: AtomicUsize,
    total_requests: AtomicU64,
    total_success: AtomicU64,
    total_errors: AtomicU64,
    spacing: Mutex<SpacingState>,
}

#[derive(Debug)]
struct SpacingState {
    min_interval: Duration,
    by_model: bool,
    last_dispatch: HashMap<String, Instant>,
}

impl SpacingState {
    fn reserve_wait(&mut self, key: &str) -> Option<Instant> {
        if self.min_interval.is_zero() {
            return None;
        }
        let now = Instant::now();
        let next_allowed = match self.last_dispatch.get(key) {
            Some(&prev) => prev + self.min_interval,
            None => now,
        };
        let target = if next_allowed > now { next_allowed } else { now };
        if !self.last_dispatch.contains_key(key) && self.last_dispatch.len() >= MAX_TRACKED_BUCKETS
        {
            if let Some(oldest_key) = self
                .last_dispatch
                .iter()
                .min_by_key(|(_, ts)| *ts)
                .map(|(k, _)| k.clone())
            {
                self.last_dispatch.remove(&oldest_key);
            }
        }
        self.last_dispatch.insert(key.to_owned(), target);
        (target > now).then_some(target)
    }
}

struct WaitingGuard<'a> {
    counter: &'a AtomicUsize,
    active: bool,
}

impl<'a> WaitingGuard<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        Self {
            counter,
            active: true,
        }
    }

    fn finish(mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
        self.active = false;
    }
}

impl Drop for WaitingGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.counter.fetch_sub(1, Ordering::Relaxed);
            self.active = false;
        }
    }
}

pub struct RequestPacer {
    inner: Arc<PacerInner>,
}

impl RequestPacer {
    pub fn new(max_concurrency: usize, min_interval_ms: f64, by_model: bool) -> Self {
        let cap = max_concurrency.max(1);
        let interval = duration_from_ms(min_interval_ms);
        Self {
            inner: Arc::new(PacerInner {
                sem: Arc::new(Semaphore::new(cap)),
                max_concurrency: cap,
                active: AtomicUsize::new(0),
                waiting: AtomicUsize::new(0),
                total_requests: AtomicU64::new(0),
                total_success: AtomicU64::new(0),
                total_errors: AtomicU64::new(0),
                spacing: Mutex::new(SpacingState {
                    min_interval: interval,
                    by_model,
                    last_dispatch: HashMap::new(),
                }),
            }),
        }
    }

    /// Acquire a concurrency slot and obey minimum spacing before returning a permit.
    /// Dropping the returned permit (or cancelling the future mid-wait) releases the slot cleanly.
    pub async fn acquire(&self, model: Option<&str>) -> PacerPermit {
        let wait_guard = WaitingGuard::new(&self.inner.waiting);
        let sem_permit = Arc::clone(&self.inner.sem).acquire_owned().await.ok();
        wait_guard.finish();

        self.inner.active.fetch_add(1, Ordering::Relaxed);
        self.inner.total_requests.fetch_add(1, Ordering::Relaxed);
        let permit = PacerPermit {
            inner: Arc::clone(&self.inner),
            _sem_permit: sem_permit,
            succeeded: AtomicBool::new(false),
        };

        let sleep_until = {
            let mut st = self.inner.spacing.lock();
            let bucket = if st.by_model {
                model.filter(|m| !m.is_empty()).unwrap_or(DEFAULT_MODEL_BUCKET)
            } else {
                DEFAULT_MODEL_BUCKET
            };
            st.reserve_wait(bucket)
        };
        if let Some(deadline) = sleep_until {
            tokio::time::sleep_until(deadline).await;
        }
        permit
    }

    /// Dynamically update spacing configuration without restarting the kernel.
    pub fn sync_limits(&self, min_interval_ms: Option<f64>, by_model: Option<bool>) {
        let mut st = self.inner.spacing.lock();
        if let Some(ms) = min_interval_ms {
            st.min_interval = duration_from_ms(ms);
        }
        if let Some(flag) = by_model {
            st.by_model = flag;
        }
    }

    pub fn metrics(&self) -> PacerMetrics {
        let active = self.inner.active.load(Ordering::Relaxed);
        let waiting = self.inner.waiting.load(Ordering::Relaxed);
        PacerMetrics {
            current_concurrency: active,
            active_requests: active,
            queued_requests: waiting,
            waiting_requests: waiting,
            total_requests: self.inner.total_requests.load(Ordering::Relaxed),
            total_success: self.inner.total_success.load(Ordering::Relaxed),
            total_errors: self.inner.total_errors.load(Ordering::Relaxed),
            max_concurrency: self.inner.max_concurrency,
        }
    }
}

pub struct PacerPermit {
    inner: Arc<PacerInner>,
    _sem_permit: Option<OwnedSemaphorePermit>,
    succeeded: AtomicBool,
}

impl PacerPermit {
    pub fn mark_success(&mut self) {
        self.succeeded.store(true, Ordering::Relaxed);
    }
}

impl Drop for PacerPermit {
    fn drop(&mut self) {
        self.inner.active.fetch_sub(1, Ordering::Relaxed);
        if self.succeeded.load(Ordering::Relaxed) {
            self.inner.total_success.fetch_add(1, Ordering::Relaxed);
        } else {
            self.inner.total_errors.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn duration_from_ms(ms: f64) -> Duration {
    if !ms.is_finite() || ms <= 0.0 {
        return Duration::ZERO;
    }
    Duration::from_secs_f64(ms / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pacer_limits_concurrency_enforces_spacing_and_releases_on_drop() {
        let pacer = Arc::new(RequestPacer::new(2, 25.0, false));
        let p1 = pacer.acquire(Some("m1")).await;
        let mut p2 = pacer.acquire(Some("m1")).await;
        assert_eq!(pacer.metrics().active_requests, 2);
        assert_eq!(pacer.metrics().current_concurrency, 2);

        // Drop without mark_success -> records error and frees slot immediately
        drop(p1);
        assert_eq!(pacer.metrics().active_requests, 1);
        assert_eq!(pacer.metrics().total_errors, 1);

        p2.mark_success();
        drop(p2);
        assert_eq!(pacer.metrics().active_requests, 0);
        assert_eq!(pacer.metrics().total_success, 1);
        assert_eq!(pacer.metrics().total_requests, 2);
    }

    #[tokio::test]
    async fn pacer_enforces_min_interval_and_tracks_waiting_when_saturated() {
        let pacer = Arc::new(RequestPacer::new(1, 45.0, true));
        let mut p1 = pacer.acquire(Some("m-a")).await;
        let acquired_p1 = Instant::now();

        let pacer_bg = Arc::clone(&pacer);
        let h = tokio::spawn(async move {
            let mut p2 = pacer_bg.acquire(Some("m-a")).await;
            p2.mark_success();
        });
        tokio::task::yield_now().await;
        assert_eq!(pacer.metrics().waiting_requests, 1);

        p1.mark_success();
        drop(p1);
        h.await.unwrap();
        assert!(acquired_p1.elapsed() >= Duration::from_millis(30));
        assert_eq!(pacer.metrics().waiting_requests, 0);
        assert_eq!(pacer.metrics().total_success, 2);

        // Model bucket isolation when by_model = true vs disabled via sync_limits
        pacer.sync_limits(Some(10.0), Some(false));
        let mut p3 = pacer.acquire(Some("m-b")).await;
        p3.mark_success();
        drop(p3);
        assert_eq!(pacer.metrics().total_requests, 3);
    }
}
