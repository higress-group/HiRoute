use super::*;
use hiroute_control_protocol::snapshots::{
    KEY_SPENDING_SNAPSHOT_SCHEMA_V1, KeySpendingBindingV1, KeySpendingBudgetV1,
    KeySpendingSnapshotV1,
};
use hiroute_domain::{KeyBudgetDefinitionV1, KeyBudgetPolicyV1};

fn limited_response(expires_at_unix_ms: u64) -> v1::SyncConfigResponse {
    let mut response = fixture::full_response(1, 1_000_000, 600_000, None);
    manifest(&mut response).key_spending = Some(
        KeySpendingSnapshotV1 {
            schema_version: KEY_SPENDING_SNAPSHOT_SCHEMA_V1.into(),
            budgets: vec![KeySpendingBudgetV1 {
                definition: KeyBudgetDefinitionV1 {
                    budget_id: "budget/primary".into(),
                    revision: 1,
                    display_name: "Primary allowance".into(),
                    policy: KeyBudgetPolicyV1 {
                        currency: "USD".into(),
                        amount_micros: 100,
                        renewal: None,
                    },
                },
                budget_epoch: 1,
                period_id: "period/original".into(),
                expires_at_unix_ms,
            }],
            bindings: vec![KeySpendingBindingV1 {
                key_id: "key-primary-a".into(),
                generation: 1,
                source_id: "source-primary".into(),
                budget_id: "budget/primary".into(),
            }],
        }
        .encode()
        .unwrap(),
    );
    reseal(&mut response);
    response
}

#[tokio::test]
async fn expired_period_installs_and_renews_without_disabling_unlimited_keys() {
    use hiroute_gateway_core::runtime::attempt::RequestSendGuard;

    // Cover both an expired period on receipt and one that expires after install.
    for expiry in [999_999, 1_000_001] {
        let (clock, installer) = clocked();
        let response = limited_response(expiry);
        let version = response.target_version.clone().unwrap();
        installer.apply_verified_response(&response).unwrap();
        let installed = installer.pin().unwrap();
        let snapshot = installed.request_snapshot.as_ref().unwrap();
        assert_eq!(
            primary_lease(snapshot, 1)
                .await
                .unwrap()
                .spending_currency()
                .unwrap()
                .as_deref(),
            Some("USD")
        );
        clock.advance(180_001);
        assert!(installer.pin().is_none(), "manifest validity still expires");
        installer
            .apply_verified_response(&v1::SyncConfigResponse {
                target_version: Some(version.clone()),
                configuration: Some(sync_config_response::Configuration::Unchanged(
                    v1::UnchangedBundle {
                        version: Some(version),
                        validity: Some(fixture::validity(clock.sample().unix_ms, 180_000)),
                    },
                )),
                ..Default::default()
            })
            .unwrap();
        let renewed = installer.pin().unwrap();
        let current = renewed.request_snapshot.as_ref().unwrap();
        assert!(current.check().is_ok());
        assert!(Arc::ptr_eq(&snapshot.credentials, &current.credentials));
        let primary = primary_lease(current, 1).await.unwrap();
        assert!(primary.send_guard().unwrap().check().is_ok());
        let scope = crate::ports::ExecutionScope::new(
            Instant::now() + Duration::from_secs(1),
            tokio_util::sync::CancellationToken::new(),
        );
        // An expired limited key retains its authority instead of silently
        // becoming unlimited, even when Redis has not been configured.
        assert!(primary.reserve_spending(None, &scope).await.is_err());
        let unlimited = primary_lease_with_reference(current, 1, "credential/primary-b")
            .await
            .unwrap();
        assert_eq!(unlimited.spending_currency().unwrap(), None);
        assert!(
            unlimited
                .reserve_spending(None, &scope)
                .await
                .unwrap()
                .is_none()
        );
        let authority = GatewayRequestAuthority::new(installer.clone());
        assert!(
            authority
                .begin(
                    IngressProtocol::Responses,
                    Some("Bearer enterprise-client-v1")
                )
                .is_ok()
        );
    }
}

#[test]
fn malformed_period_still_rejects_the_entire_incoming_bundle() {
    let (_, installer) = clocked();
    installer
        .apply_verified_response(&fixture::full_response(1, 1_000_000, 600_000, None))
        .unwrap();
    let before = installer.pin().unwrap();
    let mut response = limited_response(0);
    manifest(&mut response)
        .version
        .as_mut()
        .unwrap()
        .bundle_revision = 2;
    reseal(&mut response);
    assert_eq!(
        installer.apply_verified_response(&response).err(),
        Some(BundleError::Dependencies)
    );
    assert!(Arc::ptr_eq(&before, &installer.pin().unwrap()));
}
