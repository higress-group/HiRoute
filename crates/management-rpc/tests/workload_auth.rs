//! Real TLS, certificate issuance and current PostgreSQL node authorization.
#![cfg(unix)]
mod support;

use hiroute_control_protocol::v1::{
    EnrollNodeRequest, RenewNodeRequest, SyncConfigRequest,
    gateway_control_client::GatewayControlClient, node_enrollment_client::NodeEnrollmentClient,
};
use hiroute_domain::WorkspaceId;
use rcgen::KeyPair;
use std::time::{SystemTime, UNIX_EPOCH};
use support::{Harness, call, csr, fixture_pool, node_id, signed_node};
use tonic::{Code, Request, transport::Identity};

fn workspace() -> String {
    format!(
        "auth-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
async fn both_tls_rpcs_require_registered_certificate_and_reject_forged_identity() {
    let pool = fixture_pool().await;
    let ws = workspace();
    let mut h = Harness::start(pool, &ws).await;
    let (stranger_ca, stranger_ca_key) = support::authority();
    let stranger_key = KeyPair::generate().unwrap();
    let stranger_id = node_id(&stranger_key);
    let stranger_cert = signed_node(
        &stranger_key,
        &stranger_ca,
        &stranger_ca_key,
        &stranger_id,
        300,
    );
    let unregistered_key = KeyPair::generate().unwrap();
    let unregistered_id = node_id(&unregistered_key);
    let unregistered_cert = signed_node(
        &unregistered_key,
        &h.node_ca,
        &h.node_ca_key,
        &unregistered_id,
        300,
    );
    let forged_cert = signed_node(
        &unregistered_key,
        &h.node_ca,
        &h.node_ca_key,
        &h.node_id,
        300,
    );
    let expired_cert = signed_node(&h.node_key, &h.node_ca, &h.node_ca_key, &h.node_id, -1);
    for report in [false, true] {
        let baseline = h.effects.snapshot();
        let mut anonymous = GatewayControlClient::new(h.channel(None).await.unwrap());
        assert_eq!(
            call(&mut anonymous, report, Some(h.instance()), &ws)
                .await
                .err()
                .expect("request must be rejected")
                .code(),
            Code::Unauthenticated
        );
        let mut bearer_request = Request::new(SyncConfigRequest {
            instance: Some(h.instance()),
            workspace_id: ws.clone(),
            ..Default::default()
        });
        bearer_request.metadata_mut().insert(
            "authorization",
            "Bearer synthetic-unused-token".parse().unwrap(),
        );
        assert_eq!(
            anonymous
                .sync_config(bearer_request)
                .await
                .err()
                .expect("request must be rejected")
                .code(),
            Code::Unauthenticated
        );
        let mut claimed = h.instance();
        claimed.node_id = "f".repeat(64);
        assert_eq!(
            call(&mut h.client, report, Some(claimed), &ws)
                .await
                .err()
                .expect("request must be rejected")
                .code(),
            Code::PermissionDenied
        );
        assert_eq!(
            call(&mut h.client, report, None, &ws)
                .await
                .err()
                .expect("request must be rejected")
                .code(),
            Code::PermissionDenied
        );
        let mut invalid_process = h.instance();
        invalid_process.process_epoch = "bad process".into();
        assert_eq!(
            call(&mut h.client, report, Some(invalid_process), &ws)
                .await
                .err()
                .expect("request must be rejected")
                .code(),
            Code::PermissionDenied
        );
        for (certificate, key, expected) in [
            (
                &unregistered_cert,
                &unregistered_key,
                Code::PermissionDenied,
            ),
            (&forged_cert, &unregistered_key, Code::Unauthenticated),
        ] {
            let channel = h
                .channel(Some(Identity::from_pem(certificate, key.serialize_pem())))
                .await
                .unwrap();
            assert_eq!(
                call(
                    &mut GatewayControlClient::new(channel),
                    report,
                    Some(h.instance()),
                    &ws
                )
                .await
                .err()
                .expect("request must be rejected")
                .code(),
                expected
            );
        }
        for (certificate, key) in [
            (&stranger_cert, &stranger_key),
            (&expired_cert, &h.node_key),
        ] {
            if let Ok(channel) = h
                .channel(Some(Identity::from_pem(certificate, key.serialize_pem())))
                .await
            {
                assert!(
                    call(
                        &mut GatewayControlClient::new(channel),
                        report,
                        Some(h.instance()),
                        &ws
                    )
                    .await
                    .is_err()
                );
            }
        }
        assert_eq!(h.effects.snapshot(), baseline);
        let instance = h.instance();
        call(&mut h.client, report, Some(instance), &ws)
            .await
            .unwrap();
        assert_eq!(
            h.effects.snapshot().instance_updates,
            baseline.instance_updates + 1
        );
        assert_eq!(h.auth.in_flight(), 0);
    }
    let baseline = h.effects.snapshot();
    let mut request = Request::new(SyncConfigRequest {
        instance: Some(h.instance()),
        workspace_id: ws.clone(),
        ..Default::default()
    });
    request
        .metadata_mut()
        .insert("grpc-timeout", "invalid".parse().unwrap());
    assert_eq!(
        h.client
            .sync_config(request)
            .await
            .err()
            .expect("request must be rejected")
            .code(),
        Code::InvalidArgument
    );
    assert_eq!(h.effects.snapshot(), baseline);
    h.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
async fn enrollment_replay_capacity_renewal_and_revocation_on_open_connection() {
    let pool = fixture_pool().await;
    let ws = workspace();
    let mut h = Harness::start(pool, &ws).await;
    let workspace = WorkspaceId::parse(ws.clone()).unwrap();
    let (grant, secret) = h.directory.create_join_token(&workspace, 60, 1).unwrap();
    let key = KeyPair::generate().unwrap();
    assert_eq!(
        h.enroll(&secret, &key, "foreign")
            .await
            .err()
            .expect("request must be rejected")
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(
        h.enroll("invalid-secret-with-valid-length", &key, &ws)
            .await
            .err()
            .expect("request must be rejected")
            .code(),
        Code::PermissionDenied
    );
    let mut enrollment = NodeEnrollmentClient::new(h.channel(None).await.unwrap());
    assert_eq!(
        enrollment
            .enroll(EnrollNodeRequest {
                join_token: secret.clone(),
                csr_der: vec![1, 2, 3],
                expected_workspace: ws.clone()
            })
            .await
            .err()
            .expect("request must be rejected")
            .code(),
        Code::InvalidArgument
    );
    let reply = h.enroll(&secret, &key, &ws).await.unwrap();
    let replay = h.enroll(&secret, &key, &ws).await.unwrap();
    assert_eq!(reply.node_id, replay.node_id);
    assert_eq!(reply.node_id, node_id(&key));
    assert_eq!(reply.workspace_id, ws);
    assert_eq!(
        h.enroll(&secret, &KeyPair::generate().unwrap(), &ws)
            .await
            .err()
            .expect("request must be rejected")
            .code(),
        Code::PermissionDenied
    );
    let entry = h
        .directory
        .list_cluster_overview()
        .unwrap()
        .into_iter()
        .find(|entry| entry.workspace_id == ws)
        .unwrap();
    assert_eq!(
        entry
            .grants
            .iter()
            .find(|g| g.grant_id == grant.grant_id)
            .unwrap()
            .used_nodes,
        1
    );
    let channel = h
        .channel(Some(Identity::from_pem(
            &reply.certificate_pem,
            key.serialize_pem(),
        )))
        .await
        .unwrap();
    let mut client = GatewayControlClient::new(channel.clone());
    let instance = hiroute_control_protocol::v1::InstanceIdentity {
        node_id: reply.node_id.clone(),
        process_epoch: "new-node-process".into(),
    };
    call(&mut client, false, Some(instance.clone()), &ws)
        .await
        .unwrap();
    let renewed = NodeEnrollmentClient::new(channel.clone())
        .renew(RenewNodeRequest { csr_der: csr(&key) })
        .await
        .unwrap()
        .into_inner();
    assert_eq!(renewed.node_id, reply.node_id);
    assert!(renewed.certificate_pem != reply.certificate_pem);
    assert!(
        renewed.expires_at_ms
            > SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
    );
    assert_eq!(
        NodeEnrollmentClient::new(channel.clone())
            .renew(RenewNodeRequest {
                csr_der: csr(&KeyPair::generate().unwrap())
            })
            .await
            .err()
            .expect("request must be rejected")
            .code(),
        Code::PermissionDenied
    );
    let renewed_channel = h
        .channel(Some(Identity::from_pem(
            &renewed.certificate_pem,
            key.serialize_pem(),
        )))
        .await
        .unwrap();
    call(
        &mut GatewayControlClient::new(renewed_channel),
        true,
        Some(instance.clone()),
        &ws,
    )
    .await
    .unwrap();
    h.directory
        .revoke_join_token(&workspace, &grant.grant_id)
        .unwrap();
    call(&mut client, false, Some(instance.clone()), &ws)
        .await
        .unwrap();
    assert_eq!(
        h.enroll(&secret, &key, &ws)
            .await
            .err()
            .expect("request must be rejected")
            .code(),
        Code::PermissionDenied
    );
    let baseline = h.effects.snapshot();
    h.directory.revoke_node(&workspace, &reply.node_id).unwrap();
    for report in [false, true] {
        let denial = call(&mut client, report, Some(instance.clone()), &ws)
            .await
            .expect_err("revoked identity must be rejected on the existing channel");
        assert_eq!(denial.code(), Code::PermissionDenied);
        assert_eq!(denial.metadata().get("hiroute-node-revoked").unwrap(), "1");
    }
    assert_eq!(
        NodeEnrollmentClient::new(channel.clone())
            .renew(RenewNodeRequest { csr_der: csr(&key) })
            .await
            .err()
            .expect("request must be rejected")
            .code(),
        Code::PermissionDenied
    );
    let (_, replacement) = h.directory.create_join_token(&workspace, 60, 1).unwrap();
    assert_eq!(
        h.enroll(&replacement, &key, &ws)
            .await
            .err()
            .expect("request must be rejected")
            .code(),
        Code::PermissionDenied
    );
    assert_eq!(h.effects.snapshot(), baseline);
    let original = h.instance();
    call(&mut h.client, false, Some(original), &ws)
        .await
        .unwrap();
    h.directory.archive_workspace(&workspace, 10).unwrap();
    let original = h.instance();
    assert_eq!(
        call(&mut h.client, false, Some(original), &ws)
            .await
            .err()
            .expect("request must be rejected")
            .code(),
        Code::PermissionDenied
    );
    drop(channel);
    h.finish().await;
}
