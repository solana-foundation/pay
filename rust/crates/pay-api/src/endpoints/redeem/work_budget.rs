//! Per-replica admission and immutable legacy-history results.
//! Redis remains authoritative for every payout after the rollout boundary.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use tokio::sync::{Mutex, Semaphore};
use tokio::time::Instant;

use super::DedupScanError;

// Four in-flight payouts leave room for confirmations without allowing a
// request flood to occupy every Cloud Run request slot.
const REQUESTS_MAX: usize = 4;
// Bound a cold scan below the caller's 30-second request deadline.
const SCAN_TIMEOUT: Duration = Duration::from_secs(10);
// A failing provider or undersized page cap must not be retried per request.
const SCAN_FAILURE_BACKOFF: Duration = Duration::from_secs(30);
// Distinct valid codes also share a budget, at most one cold scan per second.
const SCAN_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug)]
pub(super) struct RedemptionWork {
    pub(super) requests: Semaphore,
    legacy: Mutex<LegacyResults>,
}

#[derive(Debug, Default)]
struct LegacyResults {
    results: HashMap<String, Option<String>>,
    next_scan: Option<Instant>,
}

impl Default for RedemptionWork {
    fn default() -> Self {
        Self {
            requests: Semaphore::new(REQUESTS_MAX),
            legacy: Mutex::new(LegacyResults::default()),
        }
    }
}

impl RedemptionWork {
    pub(super) async fn legacy_result(
        &self,
        code: &str,
        codes_max: usize,
        scan: impl Future<Output = Result<Option<String>, DedupScanError>>,
    ) -> Result<Option<String>, DedupScanError> {
        // No waiting queue: even cold scans for different codes share one slot.
        let mut legacy = self.legacy.try_lock().map_err(|_| DedupScanError::Busy)?;
        assert!(legacy.results.len() <= codes_max);
        if let Some(result) = legacy.results.get(code) {
            return Ok(result.clone());
        }
        let now = Instant::now();
        if legacy.next_scan.is_some_and(|next| now < next) {
            return Err(DedupScanError::Busy);
        }
        // Set before awaiting so cancellation also leaves a backoff.
        legacy.next_scan = Some(now + SCAN_TIMEOUT + SCAN_FAILURE_BACKOFF);
        let result = tokio::time::timeout(SCAN_TIMEOUT, scan)
            .await
            .map_err(|_| DedupScanError::Timeout)
            .and_then(std::convert::identity);
        legacy.next_scan = Some(
            Instant::now()
                + if result.is_ok() {
                    SCAN_INTERVAL
                } else {
                    SCAN_FAILURE_BACKOFF
                },
        );
        if let Ok(value) = &result {
            // Only complete scans are cached. None never bypasses the Redis claim.
            assert!(legacy.results.len() < codes_max);
            legacy.results.insert(code.to_owned(), value.clone());
        }
        result
    }

    #[cfg(test)]
    pub(super) async fn reset_cooldown(&self) {
        self.legacy.lock().await.next_scan = None;
    }
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn complete_results_avoid_repeating_upstream_work() {
        let work = RedemptionWork::default();
        for result in [None, Some("signature".to_owned())] {
            let code = if result.is_some() { "used" } else { "unused" };
            tokio::time::advance(SCAN_INTERVAL).await;
            assert_eq!(
                work.legacy_result(code, 2, ready(Ok(result.clone())))
                    .await
                    .unwrap(),
                result
            );
            // A pending future would time out if the cache did not serve this.
            assert_eq!(
                work.legacy_result(code, 2, pending()).await.unwrap(),
                result
            );
        }
        assert_eq!(work.legacy.lock().await.results.len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn distinct_codes_share_a_scan_rate_budget() {
        let work = RedemptionWork::default();
        assert!(work.legacy_result("a", 2, ready(Ok(None))).await.is_ok());
        assert!(matches!(
            work.legacy_result("b", 2, ready(Ok(None))).await,
            Err(DedupScanError::Busy)
        ));
        tokio::time::advance(SCAN_INTERVAL).await;
        assert!(work.legacy_result("b", 2, ready(Ok(None))).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_requests_poll_the_upstream_scan_only_once() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let work = RedemptionWork::default();
        let calls = AtomicU32::new(0);
        for _ in 0..100 {
            let scan = async {
                calls.fetch_add(1, Ordering::Relaxed);
                Ok(None)
            };
            assert!(work.legacy_result("a", 1, scan).await.is_ok());
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn failures_back_off_across_codes_without_caching_unused() {
        let work = RedemptionWork::default();
        assert!(matches!(
            work.legacy_result("a", 2, ready(Err(DedupScanError::PageCap)))
                .await,
            Err(DedupScanError::PageCap)
        ));
        assert!(matches!(
            work.legacy_result("b", 2, ready(Ok(None))).await,
            Err(DedupScanError::Busy)
        ));
        assert!(work.legacy.lock().await.results.is_empty());
        tokio::time::advance(SCAN_FAILURE_BACKOFF).await;
        assert_eq!(
            work.legacy_result("a", 2, ready(Ok(None))).await.unwrap(),
            None
        );
    }

    #[tokio::test(start_paused = true)]
    async fn timeouts_fail_closed_and_back_off() {
        let work = RedemptionWork::default();
        assert!(matches!(
            work.legacy_result("a", 1, pending()).await,
            Err(DedupScanError::Timeout)
        ));
        assert!(work.legacy.lock().await.results.is_empty());
        assert!(matches!(
            work.legacy_result("a", 1, ready(Ok(None))).await,
            Err(DedupScanError::Busy)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_scans_do_not_create_a_queue() {
        let work = RedemptionWork::default();
        let scan = work.legacy_result("a", 2, pending());
        tokio::pin!(scan);
        tokio::select! {
            result = &mut scan => panic!("unexpected result: {result:?}"),
            () = tokio::task::yield_now() => {}
        }
        assert!(matches!(
            work.legacy_result("b", 2, ready(Ok(None))).await,
            Err(DedupScanError::Busy)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_scan_preserves_backoff() {
        let work = RedemptionWork::default();
        {
            let scan = work.legacy_result("a", 1, pending());
            tokio::pin!(scan);
            tokio::select! {
                result = &mut scan => panic!("unexpected result: {result:?}"),
                () = tokio::task::yield_now() => {}
            }
        }
        assert!(matches!(
            work.legacy_result("a", 1, ready(Ok(None))).await,
            Err(DedupScanError::Busy)
        ));
        tokio::time::advance(SCAN_TIMEOUT + SCAN_FAILURE_BACKOFF).await;
        assert!(work.legacy_result("a", 1, ready(Ok(None))).await.is_ok());
    }

    #[test]
    fn admission_is_bounded_and_releases_capacity() {
        let work = RedemptionWork::default();
        let permits: Vec<_> = (0..REQUESTS_MAX)
            .map(|_| work.requests.try_acquire().unwrap())
            .collect();
        assert!(work.requests.try_acquire().is_err());
        drop(permits);
        assert_eq!(work.requests.available_permits(), REQUESTS_MAX);
    }
}
