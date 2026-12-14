use super::*;

#[tokio::test]
async fn rejected_recovery_does_not_clear_or_ack_new_epoch() {
    let (mut client, mirrors) = client();
    let mut generations = client.report_generation.subscribe();
    assert!(generations.borrow().is_none());
    client
        .accept_response(response(1, page(None, 0, false)))
        .await
        .unwrap();
    assert_eq!(
        generations
            .borrow_and_update()
            .as_ref()
            .unwrap()
            .control_epoch,
        "enterprise-control-a"
    );
    client
        .accept_response(response(2, page(Some(0), 0, false)))
        .await
        .unwrap();
    assert!(
        !generations.has_changed().unwrap(),
        "bundle revision must not cancel a report"
    );
    let mut restored = response(2, page(Some(0), 0, false));
    restored.target_version.as_mut().unwrap().control_epoch = "restored".into();
    if let Some(hiroute_control_protocol::v1::sync_config_response::Configuration::FullBundle(
        bundle,
    )) = &mut restored.configuration
    {
        bundle.version.as_mut().unwrap().control_epoch = "restored".into();
        fixture::seal(bundle);
        restored.target_version = bundle.version.clone();
    }
    let page = restored.deletions.as_mut().unwrap();
    page.reset_required = true;
    page.next = Some(DeletionCursor {
        control_epoch: "restored".into(),
        sequence: 25,
    });
    let mut authorized = restored.clone();
    authorized.recovery = Some(hiroute_control_protocol::v1::RecoveryTransition {
        previous_control_epoch: "enterprise-control-a".into(),
        next_control_epoch: "restored".into(),
        recovery_id: "committed-recovery".into(),
    });
    assert!(matches!(
        client.accept_response(restored).await,
        Err(SyncConfigError::Bundle(BundleError::Rollback))
    ));
    assert!(client.request().deletion_cursor == Some(cursor(0)));
    assert!(client.request().cleared_through == Some(cursor(0)));
    assert!(mirrors.operations.lock().unwrap().is_empty());
    assert!(
        !generations.has_changed().unwrap(),
        "rejected recovery must retain its original scope"
    );
    client.accept_response(authorized).await.unwrap();
    let scope = generations.borrow_and_update().clone().unwrap();
    assert_eq!(scope.control_epoch, "restored");
    assert_eq!(scope.workspace_id, WorkspaceId::DEFAULT);
    let request = client.request();
    assert_eq!(request.confirmed_version.unwrap().control_epoch, "restored");
    assert!(
        request.cleared_through
            == Some(DeletionCursor {
                control_epoch: "restored".into(),
                sequence: 25
            })
    );
    assert_eq!(mirrors.operations.lock().unwrap().len(), 1);
    assert!(mirrors.aligned.load(Ordering::SeqCst));
}
