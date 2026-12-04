//! Bound request work independently of the startup index builder.
use tokio::sync::Semaphore;

// Leave capacity for confirming payouts without occupying every request slot.
const REQUESTS_MAX: usize = 4;

#[derive(Debug)]
pub(super) struct RedemptionWork {
    pub(super) requests: Semaphore,
}

impl Default for RedemptionWork {
    fn default() -> Self {
        Self {
            requests: Semaphore::new(REQUESTS_MAX),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
