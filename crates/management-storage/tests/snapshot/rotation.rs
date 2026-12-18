use super::*;

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_hmac_rotation_keeps_durable_generations_and_previous_read_window() {
    let pg = Fixture::load_native();
    pg.bootstrap();
    pg.runtime().block_on(async {
        PgPool::open(pg.config("migrate"))
            .await
            .unwrap()
            .bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
    });
    let workspace = common::workspace();
    let repository = pg.repository(workspace.clone());
    let protection =
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![61; 32]).unwrap()).unwrap();
    let store = PgGatewaySnapshots::open(repository.clone(), protection.clone()).unwrap();
    let epoch = store.initialize_workspace().unwrap();
    let first = store.hmac_material(1).unwrap();
    let active = publication(&workspace, 1);
    repository.prepare_publication(&active, None).unwrap();
    repository
        .mark_publication_active(&workspace, active.publication_revision, &active.digest)
        .unwrap();
    assert_eq!(store.rotate_hmac(1, 1000, 5000).unwrap(), 2);
    let context = store.current_context().unwrap();
    assert_eq!(context.stamp.key_epoch, 2);
    assert_eq!(context.stamp.previous_key_epoch, Some(1));
    assert_eq!(context.stamp.previous_read_until_ms, Some(5000));
    assert_ne!(store.hmac_material(2).unwrap().expose(), first.expose());
    assert_eq!(store.hmac_material(1).unwrap().expose(), first.expose());
    assert_eq!(
        store.rotate_hmac(1, 1000, 6000).unwrap_err().code,
        PortErrorCode::Conflict
    );
    assert_eq!(
        store.rotate_hmac(2, 2000, 6000).unwrap_err().code,
        PortErrorCode::Conflict
    );
    assert_eq!(
        store.rotate_hmac(2, 5000, 5000).unwrap_err().code,
        PortErrorCode::InvalidData
    );
    pg.control("restart");
    let reopened = PgGatewaySnapshots::open(pg.repository(workspace), protection).unwrap();
    assert_eq!(reopened.initialize_workspace().unwrap(), epoch);
    assert_eq!(reopened.hmac_material(1).unwrap().expose(), first.expose());
    assert_eq!(reopened.rotate_hmac(2, 5000, 9000).unwrap(), 3);
    let context = reopened.current_context().unwrap();
    assert_eq!(context.stamp.previous_key_epoch, Some(2));
    assert_eq!(context.stamp.key_epoch, 3);
    pg.evidence("t07-hmac-rotation",&json!({"status":"passed","stable_control_epoch":epoch,"generations":[1,2,3],"early_third_generation":"refused","stale_epoch":"refused","restart":"retained"}));
}
