use super::*;
use tonic::Code;

#[test]
fn deadline_includes_elapsed_time_since_headers() {
    let mut request = Request::new(());
    let start = Instant::now();
    request
        .extensions_mut()
        .insert(Arrival(start - Duration::from_secs(2)));
    request.set_timeout(Duration::from_secs(3));
    assert_eq!(
        rpc_deadline(&request, Duration::from_secs(5)).unwrap(),
        start + Duration::from_secs(1)
    );
    request.set_timeout(Duration::from_secs(20));
    let configured = Duration::from_millis(10);
    let deadline = rpc_deadline(&request, configured).unwrap();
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

#[test]
fn node_and_process_identity_must_match_the_authenticated_certificate() {
    let identity = NodeIdentity {
        node_id: "a".repeat(64),
        workspace_id: "ws".into(),
        node_generation: 1,
    };
    let mut instance = InstanceIdentity {
        node_id: identity.node_id.clone(),
        process_epoch: "process-1".into(),
    };
    assert!(identity.matches_instance(&instance, ProcessEpochValidation::Portable));
    instance.node_id = "b".repeat(64);
    assert!(!identity.matches_instance(&instance, ProcessEpochValidation::Portable));
    instance.node_id = identity.node_id.clone();
    instance.process_epoch = "bad epoch".into();
    assert!(!identity.matches_instance(&instance, ProcessEpochValidation::Portable));
    assert!(identity.matches_instance(&instance, ProcessEpochValidation::Bounded));
    instance.process_epoch.clear();
    assert!(!identity.matches_instance(&instance, ProcessEpochValidation::Bounded));
}

#[test]
fn bearer_and_identity_metadata_cannot_replace_a_verified_tls_certificate() {
    let mut request = Request::new(());
    request
        .metadata_mut()
        .insert("authorization", "Bearer valid-join-token".parse().unwrap());
    request.metadata_mut().insert(
        "node-id",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            .parse()
            .unwrap(),
    );
    assert_eq!(
        peer_certificate(&request).unwrap_err().code(),
        Code::Unauthenticated
    );
}
