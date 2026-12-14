//! Seeded real-PG value-reader regression. Actual dump restore/cutover is separate.
#[allow(dead_code)]
#[path = "repository/common.rs"]
mod common;
#[path = "support/restored_value_rows.rs"]
mod rows;
use hiroute_domain::*;
use hiroute_management_storage::{
    PgPool,
    observation_query::PgObservationStore,
    snapshot::{PgGatewaySnapshots, SnapshotProtectionKey},
};
use hiroute_observation::DigestAuthority;
use std::{collections::BTreeSet, sync::Arc};
const DAY: i64 = 86_400_000;

fn reader(workspace: &WorkspaceId, now: i64) -> ObservationReaderContext {
    ObservationReaderContext::local_user(
        workspace.clone(),
        "value-recovery-reader".into(),
        1,
        now + DAY,
        false,
        false,
    )
    .unwrap()
}
fn query() -> ObservationValueQueryV2 {
    ObservationValueQueryV2 {
        from_ms: 0,
        to_ms: 3 * DAY,
        session_id: None,
        plan_id: None,
        currency: None,
    }
}
fn dollars(summary: &ObservationValueSummaryV2) -> Option<u64> {
    summary
        .amounts
        .iter()
        .find(|v| v.currency == "USD" && v.valuation_kind == "usage_estimate")
        .and_then(|v| v.known_sum_micros)
}

#[test]
#[ignore = "requires fresh owned PostgreSQL16 fixture; seeded recovery-value component"]
fn restored_value_reads_combine_epochs_without_duplicate_billing_or_erasure_revival() {
    let fixture = common::Fixture::load_native();
    fixture.bootstrap();
    fixture.runtime().block_on(async {
        let pool = PgPool::open(fixture.config("migrate")).await.unwrap();
        pool.bootstrap_gateway_sync("hiroute_runtime")
            .await
            .unwrap();
        pool.install_tier1_schema().await.unwrap();
        pool.install_observation_query_schema().await.unwrap();
    });
    let workspace = common::workspace();
    let snapshots = PgGatewaySnapshots::open(
        fixture.repository(workspace.clone()),
        SnapshotProtectionKey::new(ProtectedSecret::new(vec![49; 32]).unwrap()).unwrap(),
    )
    .unwrap();
    let old = snapshots.initialize_workspace().unwrap();
    let current = format!("{old}-value-recovered");
    rows::lineage(&fixture, &workspace, &old, &current);
    rows::request(
        &fixture,
        &workspace,
        &old,
        "old-value",
        "old-session",
        2 * DAY + 100,
        37,
        10,
        5,
        "run-old",
    );
    rows::request(
        &fixture,
        &workspace,
        &current,
        "new-value",
        "new-session",
        2 * DAY + 200,
        23,
        20,
        10,
        "run-new",
    );
    rows::request(
        &fixture,
        &workspace,
        &old,
        "at-upper-bound",
        "upper-session",
        3 * DAY,
        101,
        4,
        1,
        "run-upper",
    );
    rows::archived(&fixture, &workspace, &old, "old-session", 0, 13);
    let original_old_rows = rows::fingerprint(&fixture, &workspace, &old);
    let authority = Arc::new(DigestAuthority::new([83; 32]));
    let mut store =
        PgObservationStore::open(fixture.config("runtime"), current.clone(), authority).unwrap();
    store.bind_recovery_reads(&workspace).unwrap();
    let now = 3 * DAY;
    let admitted = reader(&workspace, now);
    let report = store
        .observed_value_report(&admitted, &query(), ValueGroupByV1::Day, now)
        .unwrap();
    assert_eq!(dollars(&report.summary), Some(73));
    assert_eq!(
        report.days.iter().map(dollars).collect::<Vec<_>>(),
        vec![Some(13), None, Some(60)]
    );
    assert_eq!(report.day_timezone.as_deref(), Some("UTC"));
    assert_eq!(report.summary.usage[0].known_sum, Some(30));
    assert_eq!(
        report.summary.input_cache_hit.ratio_basis_points,
        Some(5000)
    );
    assert!(!report.summary.archive_boundary_partial);
    let scoped = ObservationReaderContext::run_scoped(
        workspace.clone(),
        "only-old-run".into(),
        1,
        now + DAY,
        BTreeSet::from(["run-old".into()]),
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        dollars(&store.observed_value_totals(&scoped, &query(), now).unwrap()),
        Some(37)
    );
    let late = now + hiroute_observation::managed_text::RETENTION_MS + 1;
    let expired_detail = ObservationReaderContext::run_scoped(
        workspace.clone(),
        "expired-old-run".into(),
        1,
        late + DAY,
        BTreeSet::from(["run-old".into()]),
        false,
        false,
    )
    .unwrap();
    let expired_detail = store
        .observed_value_totals(&expired_detail, &query(), late)
        .unwrap();
    assert_eq!(dollars(&expired_detail), None);
    assert!(expired_detail.retention_boundary_partial);
    let empty = ObservationValueQueryV2 {
        from_ms: DAY,
        to_ms: DAY,
        ..query()
    };
    let empty = store
        .observed_value_report(&admitted, &empty, ValueGroupByV1::Day, now)
        .unwrap();
    assert!(empty.summary.amounts.is_empty() && empty.days.is_empty());
    let other = reader(&WorkspaceId::parse("another/workspace").unwrap(), now);
    assert!(matches!(
        store.observed_value_totals(&other, &query(), now),
        Err(ObservationQueryError::Unauthorized)
    ));
    let partial = ObservationValueQueryV2 {
        to_ms: DAY / 2,
        ..query()
    };
    let partial = store
        .observed_value_totals(&admitted, &partial, now)
        .unwrap();
    assert_eq!(dollars(&partial), None);
    assert!(partial.archive_boundary_partial);
    let filtered = ObservationValueQueryV2 {
        currency: Some("EUR".into()),
        ..query()
    };
    assert!(
        store
            .observed_value_totals(&admitted, &filtered, now)
            .unwrap()
            .amounts
            .is_empty()
    );

    // Same logical request in two admitted epochs is corrupt, even if values differ.
    rows::request(
        &fixture,
        &workspace,
        &current,
        "old-value",
        "duplicate-session",
        2 * DAY + 300,
        999,
        9,
        0,
        "run-copy",
    );
    assert!(matches!(
        store.observed_value_totals(&admitted, &query(), now),
        Err(ObservationQueryError::Corrupt)
    ));
    rows::remove_duplicate(&fixture, &workspace, &current, "old-value");

    rows::tombstone(
        &fixture,
        &workspace,
        &current,
        "old-session",
        true,
        false,
        now,
    );
    assert_eq!(
        dollars(
            &store
                .observed_value_totals(&admitted, &query(), now)
                .unwrap()
        ),
        Some(73),
        "content-only deletion does not erase amounts"
    );
    let old_session = ObservationValueQueryV2 {
        session_id: Some("old-session".into()),
        ..query()
    };
    assert_eq!(
        dollars(
            &store
                .observed_value_totals(&admitted, &old_session, now)
                .unwrap()
        ),
        Some(37)
    );

    rows::tombstone(
        &fixture,
        &workspace,
        &current,
        "old-session",
        false,
        false,
        now,
    );
    assert_eq!(
        dollars(
            &store
                .observed_value_totals(&admitted, &old_session, now)
                .unwrap()
        ),
        None,
        "full deletion never restores session-scoped checkpoint detail"
    );
    assert_eq!(
        dollars(&store.observed_value_totals(&scoped, &query(), now).unwrap()),
        None,
        "run scope cannot read retained global rollups"
    );
    assert_eq!(
        dollars(
            &store
                .observed_value_totals(&admitted, &query(), now)
                .unwrap()
        ),
        Some(73),
        "global full-day values retain the existing keep-rollups policy without rewriting old rows"
    );
    let partial_deleted = ObservationValueQueryV2 {
        from_ms: 2 * DAY,
        to_ms: 2 * DAY + 1000,
        ..query()
    };
    let partial_deleted = store
        .observed_value_totals(&admitted, &partial_deleted, now)
        .unwrap();
    assert_eq!(dollars(&partial_deleted), Some(23));
    assert!(partial_deleted.archive_boundary_partial);
    rows::tombstone(
        &fixture,
        &workspace,
        &current,
        "old-session",
        false,
        true,
        now,
    );
    assert_eq!(
        dollars(
            &store
                .observed_value_totals(&admitted, &query(), now)
                .unwrap()
        ),
        Some(23),
        "current delete-rollups fence hides both historical archived and retained values"
    );
    assert_eq!(
        rows::fingerprint(&fixture, &workspace, &old),
        original_old_rows,
        "all original checkpoint request and archive rows remain byte-for-byte unchanged"
    );
    fixture.operator_sql(&format!("UPDATE hiroute.gateway_control_epochs SET recovery_ready=false WHERE workspace_id={} AND control_epoch={}", rows::literal(workspace.as_str()), rows::literal(&current)));
    assert!(matches!(
        store.observed_value_totals(&admitted, &query(), now),
        Err(ObservationQueryError::Unavailable)
    ));
    fixture.evidence("observation-value-recovery-component.json", &serde_json::json!({
        "scope":"explicitly seeded native PostgreSQL reader component, not actual archive promotion",
        "old_epoch":old,"current_epoch":current,"total_known_USD_micros_before_delete":73,
        "historical_known_USD_micros":37,"current_known_USD_micros":23,"historical_archive_USD_micros":13,
        "duplicate_ids_refused":true,"half_open_range_and_UTC_day":true,"run_scope_not_archived":true,
        "content_only_keeps_amounts":true,"full_delete_keeps_only_global_daily_rollups":true,
        "delete_rollups_hides_historical_contributions":true,"historical_rows_unchanged":true,
    }));
}
