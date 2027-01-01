//! Real authenticated shadow append, Redis persistence and Management PG consumption.
use super::*;
use hiroute_control_protocol::{
    billing::{BillingEvent, BillingKind, CallKind},
    v1::{AppendBillingEventRequest, BundleVersion, InstanceIdentity},
};
use hiroute_domain::KeySpendUsageV1;

const REQUEST: &str = "node-enrollment-billing-request";
const ATTEMPT: &str = "node-enrollment-billing-attempt";

pub(super) async fn exercise(
    node: &ManagementChannel,
    pool: &PgPool,
    instance: &InstanceIdentity,
    version: &BundleVersion,
) -> AppendBillingEventRequest {
    let event = BillingEvent {
        request_id: REQUEST.into(),
        attempt_id: ATTEMPT.into(),
        session_id: None,
        occurred_at_ms: 1,
        model: "synthetic-model".into(),
        provider_id: "synthetic-provider".into(),
        provider_request_id: None,
        usage_complete: false,
        key_id: None,
        reservation_id: None,
        pricing: None,
        call: CallKind::Model,
        kind: BillingKind::Intent,
    };
    let mut request = AppendBillingEventRequest {
        instance: Some(instance.clone()),
        bundle_version: Some(version.clone()),
        event: event.encode().unwrap(),
    };
    let intent_id = append(node, request.clone()).await;
    let mut result = event;
    result.kind = BillingKind::Usage(KeySpendUsageV1 {
        input_tokens: Some(17),
        output_tokens: Some(5),
        ..Default::default()
    });
    result.usage_complete = true;
    request.event = result.encode().unwrap();
    let result_id = append(node, request.clone()).await;
    let duplicate_id = append(node, request.clone()).await;
    assert_ne!(intent_id, result_id);
    assert_ne!(result_id, duplicate_id);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let rows = pool
            .billing_shadow_attempts(&version.workspace_id, &version.control_epoch, REQUEST)
            .await
            .unwrap();
        if rows.len() == 1 && rows[0].state == "usage_unvalued" {
            assert_eq!(rows[0].attempt_id, ATTEMPT);
            assert!(rows[0].valuation.is_none());
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "billing consumer failed to pair intent and result"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let db = pool.get().await.unwrap();
    let receipt_count: i64 = db.query_one(
        "SELECT COUNT(*) FROM billing_shadow_receipt WHERE workspace=$1 AND control_epoch=$2 AND attempt_id=$3",
        &[&version.workspace_id, &version.control_epoch, &ATTEMPT],
    ).await.unwrap().get(0);
    assert_eq!(
        receipt_count, 2,
        "retries must retain one receipt per event kind"
    );
    assert!(
        pool.tier1_request_records(&version.workspace_id, &version.control_epoch, REQUEST)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        pool.tier1_request_billing(&version.workspace_id, &version.control_epoch, REQUEST)
            .await
            .unwrap()
            .is_empty()
    );
    request
}

async fn append(node: &ManagementChannel, request: AppendBillingEventRequest) -> String {
    node.append_billing_event(request).await.unwrap()
}

pub(super) async fn assert_revoked(node: &ManagementChannel, request: AppendBillingEventRequest) {
    let status = node
        .append_billing_event(request)
        .await
        .map(|_| ())
        .expect_err("revoked node appended new billing event");
    assert_eq!(status.code(), tonic::Code::PermissionDenied);
    assert_eq!(status.metadata().get("hiroute-node-revoked").unwrap(), "1");
}
