use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hiroute_control_protocol::v1::Validity;

use super::BundleError;

#[derive(Clone, Copy)]
pub struct ClockSample {
    pub unix_ms: u64,
    pub monotonic: Instant,
}

pub trait BundleClock: Send + Sync {
    fn sample(&self) -> ClockSample;

    fn monotonic(&self) -> Instant {
        self.sample().monotonic
    }
}

pub struct SystemBundleClock;

impl BundleClock for SystemBundleClock {
    fn sample(&self) -> ClockSample {
        ClockSample {
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|duration| u64::try_from(duration.as_millis()).ok())
                .unwrap_or(0),
            monotonic: Instant::now(),
        }
    }

    fn monotonic(&self) -> Instant {
        Instant::now()
    }
}

pub(super) struct ReceiptClock {
    source: Arc<dyn BundleClock>,
    anchor: Mutex<ClockSample>,
}

impl ReceiptClock {
    pub(super) fn new(source: Arc<dyn BundleClock>) -> Self {
        Self {
            anchor: Mutex::new(source.sample()),
            source,
        }
    }

    pub(super) fn source(&self) -> Arc<dyn BundleClock> {
        Arc::clone(&self.source)
    }

    pub(super) fn sample(&self) -> ClockSample {
        let now = self.source.sample();
        let mut anchor = self
            .anchor
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let elapsed = now.monotonic.saturating_duration_since(anchor.monotonic);
        let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        // A wall-clock rollback never grants additional lifetime at a later receipt.
        let projected_ms = anchor.unix_ms.saturating_add(elapsed_ms);
        if now.unix_ms > projected_ms {
            *anchor = now;
            return now;
        }
        // Retain fractional elapsed time across rapid receipts on the same axis.
        ClockSample {
            unix_ms: projected_ms,
            monotonic: anchor.monotonic + Duration::from_millis(elapsed_ms),
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ValidityWindow {
    pub(super) issued_at_ms: u64,
    pub(super) expires_at_ms: u64,
    pub(super) deadline: Instant,
}

impl ValidityWindow {
    pub(super) fn at(value: Option<&Validity>, now: ClockSample) -> Result<Self, BundleError> {
        let value = value.ok_or(BundleError::Incomplete)?;
        if value.issued_at_unix_ms > now.unix_ms
            || value.expires_at_unix_ms <= now.unix_ms
            || value.expires_at_unix_ms <= value.issued_at_unix_ms
        {
            return Err(BundleError::Expired);
        }
        let deadline = now
            .monotonic
            .checked_add(Duration::from_millis(
                value.expires_at_unix_ms - now.unix_ms,
            ))
            .ok_or(BundleError::Expired)?;
        Ok(Self {
            issued_at_ms: value.issued_at_unix_ms,
            expires_at_ms: value.expires_at_unix_ms,
            deadline,
        })
    }

    pub(super) fn is_valid(self, clock: &dyn BundleClock) -> bool {
        clock.monotonic() < self.deadline
    }
}
