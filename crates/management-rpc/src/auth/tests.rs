use super::*;
use tokio::sync::oneshot;
use tonic::Code;

#[test]
fn bearer_metadata_requires_one_nonempty_credential() {
    let mut metadata = MetadataMap::new();
    assert!(bearer(&metadata).is_err());
    for malformed in [
        "Bearer",
        "Basic abc",
        "Bearer ",
        "Bearer  token",
        "Bearer a,b",
    ] {
        metadata.insert("authorization", malformed.parse().unwrap());
        assert_eq!(bearer(&metadata).unwrap_err().code(), Code::Unauthenticated);
    }
    metadata.insert("authorization", "Bearer valid".parse().unwrap());
    assert_eq!(bearer(&metadata).unwrap(), "valid");
    metadata.append("authorization", "Bearer another".parse().unwrap());
    assert!(bearer(&metadata).is_err());
}

#[test]
fn deadline_includes_elapsed_time_since_headers() {
    let mut request = Request::new(());
    let start = Instant::now();
    request
        .extensions_mut()
        .insert(Arrival(start - Duration::from_secs(2)));
    request.set_timeout(Duration::from_secs(3));
    assert_eq!(
        review_deadline(&request, Duration::from_secs(5)).unwrap(),
        start + Duration::from_secs(1)
    );
    request.set_timeout(Duration::from_secs(20));
    let configured = Duration::from_millis(10);
    let deadline = review_deadline(&request, configured).unwrap();
    assert!(deadline >= start + configured && deadline <= Instant::now() + configured);
    request
        .metadata_mut()
        .append("grpc-timeout", "10m".parse().unwrap());
    assert!(inbound_timeout(request.metadata()).is_err());
}

#[test]
fn grpc_timeout_accepts_only_the_wire_units_and_digit_count() {
    let mut metadata = MetadataMap::new();
    for (wire, nanos) in [
        ("1H", 3_600_000_000_000),
        ("2M", 120_000_000_000),
        ("3S", 3_000_000_000),
        ("4m", 4_000_000),
        ("5u", 5_000),
        ("6n", 6),
    ] {
        metadata.insert("grpc-timeout", wire.parse().unwrap());
        assert_eq!(
            inbound_timeout(&metadata).unwrap(),
            Some(Duration::from_nanos(nanos))
        );
    }
    for wire in ["", "1", "100000000S", "1d", "+1m", "1.1S"] {
        metadata.insert("grpc-timeout", wire.parse().unwrap());
        assert_eq!(
            inbound_timeout(&metadata).unwrap_err().code(),
            Code::InvalidArgument
        );
    }
}

#[tokio::test]
async fn dropping_a_pending_review_releases_slot_and_discards_late_result() {
    let permits = Semaphore::new(1);
    let deadline = Instant::now() + Duration::from_secs(10);
    let (reply, response) = oneshot::channel::<()>();
    {
        let mut pending = Box::pin(bounded_review(&permits, deadline, async {
            response.await.unwrap();
            Ok(())
        }));
        assert!(futures::poll!(&mut pending).is_pending());
        assert_eq!(permits.available_permits(), 0);
    }
    assert!(reply.send(()).is_err());
    assert_eq!(permits.available_permits(), 1);
    assert!(
        bounded_review(&permits, deadline, async { Ok(()) })
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn review_queued_past_deadline_never_sends_to_apiserver() {
    let permits = Semaphore::new(1);
    let busy = permits.acquire().await.unwrap();
    let deadline = Instant::now() + Duration::from_millis(5);
    let result = bounded_review::<()>(&permits, deadline, async {
        panic!("expired queued review was polled");
    })
    .await;
    assert_eq!(result.unwrap_err().code(), Code::DeadlineExceeded);
    drop(busy);
    assert_eq!(permits.available_permits(), 1);
}
