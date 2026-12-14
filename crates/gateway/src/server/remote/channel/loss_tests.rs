//! Real TLS/HTTP2 client parsing over the same shared ManagementChannel.
use super::*;
use crate::server::core_runtime::observation::wal::loss::LossReportPort;

#[tokio::test]
async fn shared_loss_adapter_preserves_original_bytes_actual_reply_and_current_authority() {
    let root = CertificateAuthority::new();
    let connection = connect(
        &root.pem(),
        &root.leaf("management.ns.svc"),
        SyncConfigResponse::default(),
    )
    .await
    .unwrap();
    let directory = CredentialDirectory::new();
    directory.replace("ca.pem", &root.pem());
    directory.replace("token", b"projected-v1\n");
    let management = ManagementChannel::new(
        "https://management.ns.svc".parse().unwrap(),
        directory.0.join("ca.pem"),
        directory.0.join("token"),
        Duration::from_secs(5),
    )
    .unwrap();
    *management.inner.connection.lock().await = Some(TrustedConnection {
        ca_bundle: root.pem(),
        channel: connection.channel.clone(),
    });
    *connection.expected_token.lock().unwrap() = Some("Bearer projected-v1".into());
    let (mut client, request) = management
        .prepare(SyncConfigRequest::default())
        .await
        .unwrap();
    client.sync_config(request).await.unwrap();
    let request = ReportLossEvidenceRequest {
        instance: Some(InstanceIdentity {
            namespace: "default".into(),
            service_account: "gateway".into(),
            pod_name: "gateway-0".into(),
            pod_uid: "pod-uid".into(),
            process_epoch: "process-epoch".into(),
        }),
        workspace_id: "personal/default".into(),
        control_epoch: "original-epoch".into(),
        batch_id: "stable-loss-batch".into(),
        registration: b"original registration bytes\0\xff".to_vec(),
        declarations: vec![b"original declaration bytes\0\xff".to_vec()],
    };
    let expected = ReportLossEvidenceResponse {
        control_epoch: request.control_epoch.clone(),
        batch_id: request.batch_id.clone(),
    };
    assert!(
        management
            .report_loss_evidence(request.clone())
            .await
            .unwrap()
            == expected
    );
    directory.replace("token", b"projected-v2\n");
    *connection.expected_token.lock().unwrap() = Some("Bearer projected-v2".into());
    assert!(
        management
            .report_loss_evidence(request.clone())
            .await
            .unwrap()
            == expected
    );
    let actual = ReportLossEvidenceResponse {
        control_epoch: "actual-other-epoch".into(),
        batch_id: "actual-other-batch".into(),
    };
    *connection.loss_response.lock().unwrap() = Some(actual.clone());
    assert!(
        management
            .report_loss_evidence(request.clone())
            .await
            .unwrap()
            == actual,
        "transport observation must not normalize a mismatched response into an ACK"
    );
    *connection.loss_response.lock().unwrap() = None;
    let mut large = request.clone();
    large.registration = vec![b'x'; 64 * 1024 + 1];
    assert!(
        management
            .report_loss_evidence(large.clone())
            .await
            .unwrap()
            == expected,
        "metadata capture bounds do not reject a transport request"
    );
    assert!(
        *connection.loss_reports.lock().unwrap()
            == vec![request.clone(), request.clone(), request.clone(), large]
    );
    assert!(
        connection.reports.lock().unwrap().is_empty(),
        "loss replies create no ordinary usage receipt"
    );
    assert_eq!(connection.connections.load(Ordering::SeqCst), 1);
    assert_eq!(connection.rpcs.load(Ordering::SeqCst), 5);
    directory.replace("token", b"projected-v1");
    assert!(
        management
            .report_loss_evidence(request.clone())
            .await
            .is_err()
    );
    assert_eq!(connection.rpcs.load(Ordering::SeqCst), 6);
    assert_eq!(connection.loss_reports.lock().unwrap().len(), 4);
    directory.replace("token", b"invalid token");
    assert!(
        management
            .report_loss_evidence(request.clone())
            .await
            .is_err()
    );
    assert_eq!(connection.rpcs.load(Ordering::SeqCst), 6);
    directory.replace("token", b"projected-v2");
    directory.replace("ca.pem", b"invalid replacement CA");
    assert!(management.report_loss_evidence(request).await.is_err());
    assert!(management.inner.connection.lock().await.is_none());
    assert_eq!(connection.rpcs.load(Ordering::SeqCst), 6);
}
