//! Commit-boundary checks against an explicitly owned PostgreSQL fixture.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;

use common::Fixture;
use hiroute_domain::{
    GatewayPublicationRevision, GatewayPublicationV1, PlanHeadV1, PlanLifecycleV1, PlanVersionV1,
    PortErrorCode, PreparePublicationOutcome, PublicationRecordV1, PublicationRepositoryPort,
    WorkspaceId,
};
use hiroute_management_storage::{PgPool, repository::PgControlRepository};
use serde_json::json;

fn record(workspace: &WorkspaceId, revision: u64) -> PublicationRecordV1 {
    let publication: GatewayPublicationV1 = serde_json::from_slice(include_bytes!(
        "../../../e2e/product/fixtures/routing/current-publication.v3.json"
    ))
    .unwrap();
    let mut publication = publication.into_current().unwrap();
    publication.workspace_id = workspace.clone();
    publication.publication_revision = GatewayPublicationRevision::new(revision).unwrap();
    publication.plan_heads = publication
        .plans
        .iter()
        .map(|plan| {
            let version =
                PlanVersionV1::from_unversioned_compiled_recovery(workspace.clone(), plan.clone())
                    .unwrap();
            PlanHeadV1 {
                head_revision: version.reference.content_revision,
                model_alias: version.compiled.model_alias().clone(),
                reference: version.reference,
                status: PlanLifecycleV1::Enabled,
            }
        })
        .collect();
    PublicationRecordV1::from_publication(workspace.clone(), &publication).unwrap()
}

fn assert_heads(
    repository: &PgControlRepository,
    workspace: &WorkspaceId,
    active: Option<&PublicationRecordV1>,
    lkg: Option<&PublicationRecordV1>,
    prepared: Option<&PublicationRecordV1>,
) {
    let loaded_active = repository.active_publication(workspace).unwrap();
    assert_eq!(loaded_active.as_ref(), active);
    if let (Some(loaded), Some(expected)) = (&loaded_active, active) {
        assert_eq!(
            loaded.gateway_snapshot().unwrap(),
            expected.gateway_snapshot().unwrap()
        );
    }
    assert_eq!(
        repository
            .last_known_good_publication(workspace)
            .unwrap()
            .as_ref(),
        lkg
    );
    assert_eq!(
        repository.prepared_publication(workspace).unwrap().as_ref(),
        prepared
    );
}

#[test]
fn publication_fault_fixture_contains_executable_plans_and_grants() {
    let workspace = common::workspace();
    let first = record(&workspace, 1);
    let second = record(&workspace, 2);
    let publication = first.verify_current().unwrap();
    assert!(!publication.plans.is_empty());
    assert!(!publication.grants.is_empty());
    assert_eq!(publication.workspace_id, workspace);
    first.gateway_snapshot().unwrap();
    second
        .verify_current()
        .unwrap()
        .validate_transition_from(&publication)
        .unwrap();
}

#[test]
#[ignore = "requires an exclusive owned PostgreSQL fixture"]
fn real_pg_publication_commit_failure_preserves_heads_and_immutable_bytes() {
    let fixture = Fixture::load_native();
    fixture.bootstrap();
    let workspace = common::workspace();
    let repository = fixture.repository(workspace.clone());
    let reader = fixture.repository(workspace.clone());
    let first = record(&workspace, 1);
    let second = record(&workspace, 2);
    let third = record(&workspace, u64::MAX);
    for (value, expected) in [(&first, None), (&second, Some(first.publication_revision))] {
        assert_eq!(
            repository.prepare_publication(value, expected).unwrap(),
            PreparePublicationOutcome::Created
        );
        repository
            .mark_publication_active(&workspace, value.publication_revision, &value.digest)
            .unwrap();
    }
    repository
        .prepare_publication(&third, Some(second.publication_revision))
        .unwrap();
    assert_heads(
        &reader,
        &workspace,
        Some(&second),
        Some(&first),
        Some(&third),
    );
    let foreign_workspace = common::workspace();
    assert_eq!(
        reader
            .active_publication(&foreign_workspace)
            .unwrap_err()
            .code,
        PortErrorCode::PermissionDenied
    );
    assert!(
        reader
            .for_workspace(foreign_workspace)
            .active_publication(&workspace)
            .is_err()
    );

    // A deferred constraint trigger runs at COMMIT, after all head updates. It
    // injects a real server transaction abort without a product-side fault hook.
    fixture.operator_sql("CREATE FUNCTION hiroute.t93_abort_publication_commit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'owned publication commit abort'; END $$; CREATE CONSTRAINT TRIGGER t93_abort_publication_commit AFTER UPDATE ON hiroute.publication_heads DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION hiroute.t93_abort_publication_commit();");
    let failed =
        repository.mark_publication_active(&workspace, third.publication_revision, &third.digest);
    fixture.operator_sql("DROP TRIGGER t93_abort_publication_commit ON hiroute.publication_heads; DROP FUNCTION hiroute.t93_abort_publication_commit();");
    assert_eq!(failed.unwrap_err().code, PortErrorCode::Unavailable);
    assert_heads(
        &reader,
        &workspace,
        Some(&second),
        Some(&first),
        Some(&third),
    );
    drop(repository);
    let reopened = fixture.repository(workspace.clone());
    assert_heads(
        &reopened,
        &workspace,
        Some(&second),
        Some(&first),
        Some(&third),
    );
    assert_eq!(
        reopened
            .prepare_publication(&third, Some(second.publication_revision))
            .unwrap(),
        PreparePublicationOutcome::ExistingSame
    );

    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("runtime")).await.unwrap();
        let client = pool.get().await.unwrap();
        for sql in [
            "UPDATE hiroute.gateway_publications SET publication_bytes=publication_bytes",
            "DELETE FROM hiroute.gateway_publications WHERE false",
        ] {
            assert_eq!(
                client
                    .batch_execute(sql)
                    .await
                    .unwrap_err()
                    .code()
                    .unwrap()
                    .code(),
                "42501"
            );
        }
    });
    assert_heads(
        &reader,
        &workspace,
        Some(&second),
        Some(&first),
        Some(&third),
    );

    // A fresh read must authenticate persisted bytes even after a prior read of
    // the same active revision. Only the owned fixture operator can alter them.
    fixture.operator_sql(&format!("UPDATE hiroute.gateway_publications SET publication_bytes=publication_bytes || decode('20','hex') WHERE workspace_id='{}' AND publication_revision=2", workspace.as_str()));
    let corrupt = reader.active_publication(&workspace);
    fixture.operator_sql(&format!("UPDATE hiroute.gateway_publications SET publication_bytes=substring(publication_bytes FROM 1 FOR octet_length(publication_bytes)-1) WHERE workspace_id='{}' AND publication_revision=2", workspace.as_str()));
    assert_eq!(corrupt.unwrap_err().code, PortErrorCode::Corrupt);
    assert_heads(
        &reader,
        &workspace,
        Some(&second),
        Some(&first),
        Some(&third),
    );

    reopened
        .mark_publication_active(&workspace, third.publication_revision, &third.digest)
        .unwrap();
    assert_heads(&reader, &workspace, Some(&third), Some(&second), None);
    drop(reopened);
    let final_reader = fixture.repository(workspace.clone());
    assert_heads(&final_reader, &workspace, Some(&third), Some(&second), None);
    fixture.evidence("publication-commit-failure-receipt.json", &json!({
        "workspace": workspace,
        "verdict": "pass",
        "proof_level": "repository-port",
        "heads": {
            "active": {"revision": third.publication_revision, "digest": third.digest},
            "last_known_good": {"revision": second.publication_revision, "digest": second.digest},
            "prepared": null
        },
        "assertions": [
            "deferred server constraint trigger aborts the activation commit",
            "failed commit preserves exact active, last-known-good and prepared records through independent read and reopen",
            "runtime role cannot update or delete immutable publication bytes",
            "fresh active read rejects operator-tampered persisted bytes after a successful prior read",
            "foreign workspace cannot read the committed publication",
            "retry after rollback commits the maximum u64 publication revision and previous recoverable head atomically"
        ],
        "observations": [
            "fault injected at PostgreSQL COMMIT by an owned fixture deferred constraint trigger",
            "production routing fixture exercises nonempty Plans, grants, exact canonical bytes and Gateway snapshot projection",
            "repository reopen exercised; process termination and SyncConfig remain separate host acceptance"
        ]
    }));
}
