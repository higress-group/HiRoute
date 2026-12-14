use super::*;

fn stamp(observer: &str, sequence: u64, at: i64) -> NativeProofObservationV1 {
    NativeProofObservationV1 {
        observer_id: observer.into(),
        sequence,
        observed_at_ms: at,
        age_ms: 0,
    }
}

#[test]
fn observer_local_sequence_wins_over_wall_clock() {
    assert_eq!(
        order(&stamp("a", 2, 1), &stamp("a", 1, 100)),
        Some(Ordering::Greater)
    );
    assert_eq!(
        order(&stamp("a", 1, 100), &stamp("a", 2, 1)),
        Some(Ordering::Less)
    );
}

#[test]
fn separate_observers_use_observation_time_and_quarantine_ties() {
    assert_eq!(
        order(&stamp("a", 1, 101), &stamp("b", u64::MAX, 100)),
        Some(Ordering::Greater)
    );
    assert_eq!(order(&stamp("a", u64::MAX, 100), &stamp("b", 1, 100)), None);
}

#[test]
fn cached_delivery_age_cannot_renew_proof() {
    let first = stamp("a", 1, 10);
    let mut cached = first.clone();
    cached.age_ms = 3_600_000;
    assert_eq!(order(&cached, &first), Some(Ordering::Equal));
}
