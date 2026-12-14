use super::*;

// JSON shape from the Gateway CompletedCapture/CapturedBody serializer in
// 6025bf30f. Include arbitrary binary bytes, a truncated but complete upload,
// and an incomplete response with no HTTP status.
const LEGACY: &[u8] = br#"{
    "schema_version":"hiroute.upstream-wire-capture/v1",
    "request_id":"legacy-request","attempt_ordinal":7,
    "upstream_protocol":"responses","profile_digest":"profile-legacy","streaming":true,
    "request":{"bytes":[0,255,128,13,10],"observed_bytes":200,"complete":true,"truncated":true},
    "response":{"bytes":[195,40],"observed_bytes":2,"complete":false,"truncated":false},
    "response_status":null
}"#;

#[test]
fn legacy_and_binary_preserve_the_api_payload_and_original_digest_binding() {
    let digest = CanonicalDigest::of_bytes(LEGACY);
    let expected: serde_json::Value = serde_json::from_slice(LEGACY).unwrap();
    let capture: Capture = serde_json::from_slice(LEGACY).unwrap();
    assert_eq!(
        read(LEGACY, digest.as_str(), "legacy-request", 7).unwrap(),
        expected
    );
    let encoded = encode(capture, LEGACY.len(), digest.as_str()).unwrap();
    assert_eq!(encoded[FAMILY.len()], LEGACY_VERSION);
    assert_eq!(
        read(&encoded, digest.as_str(), "legacy-request", 7).unwrap(),
        expected
    );
    assert_eq!(
        &encoded[FAMILY.len() + 1..FAMILY.len() + 5],
        &(LEGACY.len() as u32).to_le_bytes()
    );
    for body in [LEGACY, encoded.as_slice()] {
        assert!(matches!(
            read(body, "wrong", "legacy-request", 7),
            Err(Error::Corrupt)
        ));
    }
    assert!(matches!(
        read(&encoded, digest.as_str(), "legacy-request", 6),
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        read(&encoded, digest.as_str(), "other-request", 7),
        Err(Error::Corrupt)
    ));
}

#[test]
fn stores_full_size_legacy_bodies_and_preserves_an_omitted_status() {
    let mut expected: serde_json::Value = serde_json::from_slice(LEGACY).unwrap();
    expected.as_object_mut().unwrap().remove("response_status");
    let data: Vec<u8> = (0..=255).cycle().take(LEGACY_BODY_BYTES).collect();
    expected["request"]["bytes"] = serde_json::to_value(&data).unwrap();
    expected["request"]["observed_bytes"] = (LEGACY_BODY_BYTES as u64 + 200).into();
    expected["response"]["bytes"] = serde_json::to_value(&data).unwrap();
    expected["response"]["observed_bytes"] = (LEGACY_BODY_BYTES as u64).into();
    let upload = serde_json::to_vec(&expected).unwrap();
    let digest = CanonicalDigest::of_bytes(&upload);
    let capture = Capture::from_upload(&upload).unwrap();
    let encoded = encode(capture, upload.len(), digest.as_str()).unwrap();
    assert!(encoded.len() < data.len());
    assert_eq!(encoded[FAMILY.len()], LEGACY_VERSION);
    assert_eq!(
        read(&encoded, digest.as_str(), "legacy-request", 7).unwrap(),
        expected
    );
}

#[test]
fn rejects_bad_versions_lengths_frames_and_overexpansion() {
    let digest = CanonicalDigest::of_bytes(LEGACY);
    let encode_fixture = || {
        encode(
            serde_json::from_slice(LEGACY).unwrap(),
            LEGACY.len(),
            digest.as_str(),
        )
        .unwrap()
    };
    let reject = |body: &[u8]| {
        assert!(matches!(
            read(body, digest.as_str(), "legacy-request", 7),
            Err(Error::Corrupt)
        ));
    };
    let mut body = encode_fixture();
    body[FAMILY.len()] = EXTENDED_VERSION + 1;
    reject(&body);
    body = encode_fixture();
    body.pop();
    reject(&body);
    reject(&vec![b' '; MAX_PAYLOAD_BYTES + 1]);
    let body = encode_fixture();
    let mut header = body[..HEADER_LEN].to_vec();
    let frame = &body[HEADER_LEN + HASH_LEN..];
    let rebuild = |mut header: Vec<u8>, frame: &[u8]| {
        let digest = checksum(&header, frame, digest.as_str());
        header.extend_from_slice(&digest);
        header.extend_from_slice(frame);
        header
    };
    let mut concatenated = frame.to_vec();
    concatenated.extend_from_slice(frame);
    reject(&rebuild(header.clone(), &concatenated));
    let expanded = zstd::bulk::compress(&vec![0; MAX_PAYLOAD_BYTES], 1).unwrap();
    reject(&rebuild(header.clone(), &expanded));
    header[HEADER_LEN - 4..].copy_from_slice(&((MAX_BODY_BYTES + 1) as u32).to_le_bytes());
    reject(&rebuild(header, frame));
}

#[test]
fn accepts_full_size_high_entropy_bodies_without_json_array_storage() {
    let mut state = 0x7ec3_ba1f_u32;
    let mut body = || {
        (0..MAX_BODY_BYTES)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect::<Vec<_>>()
    };
    // Above the legacy limit the Gateway uses the compact upload. JSON byte
    // arrays would exceed the transport bound before reaching the encoder.
    use hiroute_control_protocol::{
        tier2::v1::{CompactWireBodyV1, CompactWireCaptureV1},
        upstream_capture::encode_compact_upload,
    };
    let request = body();
    let response = body();
    let upload = encode_compact_upload(CompactWireCaptureV1 {
        request_id: "legacy-request".into(),
        attempt_ordinal: 7,
        upstream_protocol: "responses".into(),
        profile_digest: "profile-legacy".into(),
        streaming: true,
        request: Some(CompactWireBodyV1 {
            bytes: request.clone(),
            observed_bytes: MAX_BODY_BYTES as u64 + 1,
            complete: true,
            truncated: true,
        }),
        response: Some(CompactWireBodyV1 {
            bytes: response.clone(),
            observed_bytes: MAX_BODY_BYTES as u64,
            complete: false,
            truncated: false,
        }),
        response_status: None,
    });
    assert!(upload.len() <= MAX_PAYLOAD_BYTES);
    let capture = Capture::from_upload(&upload).unwrap();
    capture.validate().unwrap();
    assert!(
        capture
            .require_limits(UpstreamCaptureLimits::default())
            .is_err()
    );
    let digest = CanonicalDigest::of_bytes(&upload);
    let encoded = encode(capture, upload.len(), digest.as_str()).unwrap();
    assert!(encoded.len() < MAX_BODY_BYTES * 2 + MAX_METADATA_BYTES);
    assert_eq!(encoded[FAMILY.len()], EXTENDED_VERSION);
    let stored = read_capture(&encoded, digest.as_str(), "legacy-request", 7).unwrap();
    assert!(stored.request.bytes == request && stored.response.bytes == response);
    assert!(stored.request.complete && stored.request.truncated);
    assert!(!stored.response.complete && !stored.response.truncated);
    assert_eq!(stored.request.observed_bytes, MAX_BODY_BYTES as u64 + 1);
    assert_eq!(stored.response.observed_bytes, MAX_BODY_BYTES as u64);
    assert!(matches!(
        stored.response_status,
        super::super::ResponseStatus::Present(None)
    ));
    eprintln!(
        "high-entropy fixture stored_bytes={} retained_raw_bytes={} upload_compact_bytes={}",
        encoded.len(),
        2 * MAX_BODY_BYTES,
        upload.len(),
    );
}
