use super::*;
use hiroute_control_protocol::upstream_capture::UpstreamCaptureLimits;

use crate::server::core_runtime::observation::upstream_capture::UpstreamCaptureQueue;

#[test]
fn upstream_capture_authority_is_independent_and_pinned_across_renewals() {
    let (_, installer) = clocked();
    let (queue, _worker) = UpstreamCaptureQueue::new();
    let installer = Arc::into_inner(installer)
        .unwrap()
        .with_upstream_capture(Some(queue));
    let mut first = fixture::full_response(1, 1_000_000, 600_000, None);
    manifest(&mut first).managed_content_capture_enabled = Some(true);
    reseal(&mut first);
    installer.apply_verified_response(&first).unwrap();
    let before = installer.pin().unwrap();
    let old = before.request_snapshot.as_ref().unwrap();
    assert!(old.managed_content_capture_enabled);
    assert!(!old.managed_upstream_capture_enabled);
    assert!(old.upstream_capture_sender.is_none());
    let disabled = installer.upstream_capture_resources().unwrap();
    assert_eq!(disabled.admission_slot_dropped, 0);
    assert_eq!(disabled.admission_byte_dropped, 0);
    assert_eq!(disabled.queue_dropped, 0);
    assert_eq!(
        old.upstream_capture_limits,
        UpstreamCaptureLimits::default()
    );

    let mut enabled = fixture::full_response(2, 1_000_000, 600_000, None);
    manifest(&mut enabled).managed_upstream_capture_enabled = Some(true);
    let limits = UpstreamCaptureLimits::new(512, 1024).unwrap();
    manifest(&mut enabled).upstream_capture_limits = limits.to_wire();
    reseal(&mut enabled);
    installer.apply_verified_response(&enabled).unwrap();
    let pinned = installer.pin().unwrap();
    let enabled_context = pinned.request_snapshot.as_ref().unwrap();
    assert!(enabled_context.managed_upstream_capture_enabled);
    assert!(enabled_context.upstream_capture_sender.is_some());
    assert_eq!(enabled_context.upstream_capture_limits, limits);
    assert!(!enabled_context.managed_content_capture_enabled);
    assert!(!old.managed_upstream_capture_enabled);

    let version = enabled.target_version.clone().unwrap();
    installer
        .apply_verified_response(&v1::SyncConfigResponse {
            target_version: Some(version.clone()),
            configuration: Some(sync_config_response::Configuration::Unchanged(
                v1::UnchangedBundle {
                    version: Some(version),
                    validity: Some(fixture::validity(1_000_000, 180_000)),
                },
            )),
            ..Default::default()
        })
        .unwrap();
    let renewed = installer.pin().unwrap();
    let renewed_context = renewed.request_snapshot.as_ref().unwrap();
    assert!(renewed_context.managed_upstream_capture_enabled);
    assert!(!renewed_context.managed_content_capture_enabled);
    assert_eq!(renewed_context.upstream_capture_limits, limits);

    let mut changed_without_new_revision = enabled.clone();
    manifest(&mut changed_without_new_revision).upstream_capture_limits = None;
    assert_eq!(
        installer
            .apply_verified_response(&changed_without_new_revision)
            .err(),
        Some(BundleError::Rollback),
    );

    installer
        .apply_verified_response(&fixture::full_response(3, 1_000_000, 600_000, None))
        .unwrap();
    let next = installer.pin().unwrap();
    assert!(
        !next
            .request_snapshot
            .as_ref()
            .unwrap()
            .managed_upstream_capture_enabled
    );
    assert!(enabled_context.managed_upstream_capture_enabled);
    assert!(renewed_context.managed_upstream_capture_enabled);
    assert_eq!(enabled_context.upstream_capture_limits, limits);
    assert_eq!(renewed_context.upstream_capture_limits, limits);
}

#[test]
fn upstream_policy_tampering_without_resealing_rejects_the_bundle() {
    let (_, installer) = clocked();
    let mut response = fixture::full_response(1, 1_000_000, 600_000, None);
    manifest(&mut response).managed_upstream_capture_enabled = Some(true);
    assert!(matches!(
        installer.apply_verified_response(&response),
        Err(BundleError::DigestMismatch)
    ));
    assert!(installer.pin().is_none());
}

#[test]
fn upstream_limits_outside_the_supported_range_do_not_install() {
    let (_, installer) = clocked();
    let mut response = fixture::full_response(1, 1_000_000, 600_000, None);
    manifest(&mut response).upstream_capture_limits = Some(v1::UpstreamCaptureLimitsV1 {
        request_kib: 1025,
        response_kib: 512,
    });
    assert_eq!(
        installer.apply_verified_response(&response).err(),
        Some(BundleError::UnsupportedSchema)
    );
    assert!(installer.pin().is_none());
}
