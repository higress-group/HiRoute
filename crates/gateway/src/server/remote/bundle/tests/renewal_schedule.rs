use super::*;

#[test]
fn renewal_schedule_uses_earliest_manifest_credential_and_write_key_deadline() {
    for source in ["manifest", "credential", "write_hmac"] {
        let (clock, installer) = clocked();
        let mut response = fixture::full_response(1, 1_000_000, 120_000, None);
        let value = manifest(&mut response);
        let short = Some(fixture::validity(1_000_000, 12_000));
        match source {
            "manifest" => value.validity = short,
            "credential" => value.credentials[0].validity = short,
            _ => value.write_hmac_key.as_mut().unwrap().validity = short,
        }
        reseal(&mut response);
        installer.apply_verified_response(&response).unwrap();
        assert_eq!(installer.renewal_remaining(), Some(Duration::from_secs(12)));
        clock.advance(2_000);
        assert_eq!(installer.renewal_remaining(), Some(Duration::from_secs(10)));
        clock.advance(10_000);
        assert_eq!(installer.renewal_remaining(), Some(Duration::ZERO));
        if source != "credential" {
            assert!(installer.pin().is_none());
        }
    }
}

#[test]
fn unchanged_lease_cannot_postpone_required_material_renewal() {
    let (clock, installer) = clocked();
    assert_eq!(installer.renewal_remaining(), None);
    let first = fixture::full_response(1, 1_000_000, 12_000, None);
    let version = first.target_version.clone().unwrap();
    installer.apply_verified_response(&first).unwrap();
    clock.advance(2_000);
    installer
        .apply_verified_response(&v1::SyncConfigResponse {
            target_version: Some(version.clone()),
            configuration: Some(sync_config_response::Configuration::Unchanged(
                v1::UnchangedBundle {
                    version: Some(version),
                    validity: Some(fixture::validity(1_002_000, 300_000)),
                },
            )),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(installer.renewal_remaining(), Some(Duration::from_secs(10)));
}

#[test]
fn expired_previous_read_key_does_not_force_accelerated_polling() {
    let (clock, installer) = clocked();
    let mut response = fixture::full_response(1, 1_000_000, 120_000, None);
    let value = manifest(&mut response);
    value.write_hmac_key.as_mut().unwrap().key_epoch = 2;
    value.previous_read_hmac_key = Some(v1::HmacKey {
        key_epoch: 1,
        key: vec![19; 32],
        validity: Some(fixture::validity(1_000_000, 1_000)),
    });
    reseal(&mut response);
    installer.apply_verified_response(&response).unwrap();
    clock.advance(2_000);
    assert!(installer.pin().is_some());
    assert_eq!(
        installer.renewal_remaining(),
        Some(Duration::from_secs(118))
    );
}
