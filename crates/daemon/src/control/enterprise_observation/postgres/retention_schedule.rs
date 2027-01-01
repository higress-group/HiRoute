//! Yield short maintenance contention, then queue one pass to ensure progress.
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct RetentionSchedule {
    deferred_since: Option<Instant>,
}

impl RetentionSchedule {
    pub(super) fn must_wait(&self, now: Instant) -> bool {
        self.deferred_since
            .is_some_and(|since| now.saturating_duration_since(since) >= Duration::from_secs(60))
    }

    pub(super) fn observe(&mut self, busy: bool, now: Instant) {
        if busy {
            self.deferred_since.get_or_insert(now);
        } else {
            self.deferred_since = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_contention_eventually_queues_and_completion_resets() {
        let now = Instant::now();
        let mut schedule = RetentionSchedule::default();
        assert!(!schedule.must_wait(now));
        for seconds in 0..60 {
            let time = now + Duration::from_secs(seconds);
            schedule.observe(true, time);
            assert!(!schedule.must_wait(time));
        }
        assert!(schedule.must_wait(now + Duration::from_secs(60)));
        schedule.observe(false, now + Duration::from_secs(60));
        assert!(!schedule.must_wait(now + Duration::from_secs(120)));
    }
}
