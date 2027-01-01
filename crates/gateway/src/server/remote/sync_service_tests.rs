use super::sync_delay;
use std::time::Duration;

fn seconds(value: u64) -> Duration {
    Duration::from_secs(value)
}

#[test]
fn sync_period_includes_previous_rpc_time() {
    assert_eq!(
        sync_delay(
            seconds(5),
            seconds(2),
            Some(seconds(100)),
            seconds(10),
            true
        ),
        seconds(3)
    );
}

#[test]
fn material_deadline_reserves_preparation_and_rpc_budget() {
    assert_eq!(
        sync_delay(seconds(5), seconds(1), Some(seconds(12)), seconds(10), true),
        seconds(2)
    );
    // An unchanged response inside the budget prompts another bounded attempt.
    assert_eq!(
        sync_delay(seconds(5), seconds(1), Some(seconds(9)), seconds(10), true),
        seconds(1)
    );
}

#[test]
fn slow_sync_and_short_intervals_cannot_spin() {
    assert_eq!(
        sync_delay(seconds(5), seconds(8), Some(seconds(9)), seconds(10), true),
        seconds(1)
    );
    let short = Duration::from_millis(100);
    assert_eq!(
        sync_delay(short, seconds(1), Some(seconds(1)), seconds(10), true),
        short
    );
}

#[test]
fn failures_and_expired_material_use_normal_retry_delay() {
    for remaining in [None, Some(Duration::ZERO), Some(seconds(1))] {
        assert_eq!(
            sync_delay(seconds(5), seconds(2), remaining, seconds(10), false),
            seconds(5)
        );
    }
    assert_eq!(
        sync_delay(
            seconds(5),
            seconds(2),
            Some(Duration::ZERO),
            seconds(10),
            true
        ),
        seconds(5)
    );
}

#[test]
fn a_poll_just_outside_refresh_window_retries_before_material_expires() {
    // Management checked with 5.1 seconds remaining and did not refresh. The
    // completed response consumed 250 ms of that lifetime.
    let lifetime = Duration::from_millis(4_850);
    let delay = sync_delay(
        seconds(5),
        Duration::from_millis(250),
        Some(lifetime),
        seconds(10),
        true,
    );
    assert_eq!(delay, seconds(1));
    // The next call now falls inside Management's 5-second refresh window and
    // can spend another 350 ms publishing and installing without an expiry gap.
    assert!(lifetime - delay < seconds(5));
    assert!(delay + Duration::from_millis(350) < lifetime);
}
