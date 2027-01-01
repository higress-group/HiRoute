//! Host-run storage regression with independent owned-fixture migration.
//! All synthetic native inputs and source rows roll back together.
use super::*;
use crate::{PgConfig, PgPool};
use deadpool_postgres::Transaction;
use hiroute_domain::{
    AnalysisTimeRangeV1, NATIVE_CONTINUATION_SCHEMA_V1, NativeContinuationEvidenceV1,
    NativeInvalidEdgesV1, NativeProofObservationV1, ObservationQueryError,
    ObservationReaderContext, WorkspaceId,
};
use std::collections::BTreeSet;

async fn fixture() -> PgPool {
    let manifest: serde_json::Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    assert!(
        std::path::Path::new(manifest["root"].as_str().unwrap())
            .join(".hiroute-management-pg-fixture")
            .is_file()
    );
    let config = |role: &str| {
        serde_json::from_slice::<PgConfig>(
            &std::fs::read(manifest["configs"][role].as_str().unwrap()).unwrap(),
        )
        .unwrap()
    };
    let migrate = PgPool::open(config("migrate")).await.unwrap();
    migrate.bootstrap("hiroute_runtime").await.unwrap();
    migrate.install_tier1_schema().await.unwrap();
    migrate.install_observation_query_schema().await.unwrap();
    PgPool::open(config("runtime")).await.unwrap()
}

fn ids(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).into()).collect()
}

fn reader_context(workspace: &str, now: i64) -> ObservationReaderContext {
    ObservationReaderContext::local_user(
        WorkspaceId::parse(workspace).unwrap(),
        "native-pg-regression".into(),
        1,
        now + 10_000_000,
        false,
        false,
    )
    .unwrap()
}

async fn source(tx: &Transaction<'_>, workspace: &str, epoch: &str, session: &str) {
    let request = format!("native-{session}");
    tx.execute(
        "INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary) VALUES($1,$2,$3,$4,'native-turn','complete',10000,10000,'{}')",
        &[&workspace, &epoch, &request, &session],
    ).await.unwrap();
}

fn event(workspace: &str, sessions: &[&str], sequence: u64) -> NativeContinuationEvidenceV1 {
    let current = *sessions.last().unwrap();
    NativeContinuationEvidenceV1 {
        schema_version: NATIVE_CONTINUATION_SCHEMA_V1.into(),
        workspace_id: workspace.into(),
        request_id: format!("native-{current}"),
        current_session_id: current.into(),
        ids: sessions.iter().map(|session| (*session).into()).collect(),
        complete: true,
        proof_observation: Some(NativeProofObservationV1 {
            observer_id: "native-pg-observer".into(),
            sequence,
            observed_at_ms: 20_000 + sequence as i64,
            age_ms: 0,
        }),
        current_state: None,
        invalid_edges: None,
        ingress_at_ms: 30_000 + sequence as i64,
        producer_id: "native-pg-producer".into(),
        producer_epoch: "native-pg-producer-epoch".into(),
        stream_id: "native-pg-stream".into(),
        sequence,
        event_id: format!("native-pg-event-{sequence}"),
    }
}

fn scope(
    population: &super::super::scope::Population,
    reader: &ObservationReaderContext,
    epoch: &str,
    now: i64,
) -> super::super::scope::Scope {
    super::super::scope::Scope {
        id: "native-pg-proof-scope".into(),
        binding: reader.analysis_scope_binding().unwrap(),
        workspace: reader.workspace().to_string(),
        epoch: epoch.into(),
        generation: 0,
        created_ms: now,
        expires_ms: now + 3_600_000,
        range: AnalysisTimeRangeV1 {
            requested_from_ms: 0,
            requested_to_ms: now + 1,
            effective_from_ms: 0,
            effective_to_ms: now + 1,
            from_utc_offset_seconds: 0,
            to_utc_offset_seconds: 0,
            clipped_for_retention: false,
        },
        r: population.r,
        e: None,
        p: None,
        basis: None,
        currency: None,
        valuation_kind: None,
        reference: None,
        plan: None,
        agent: None,
        initial_session: None,
        initial_request: None,
        keyword_digest: None,
        keyword_visibility: None,
        keyword_expires_ms: None,
        used_edges: population
            .members
            .iter()
            .flat_map(|member| member.edge_versions.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        used_roots: population.used_roots.clone(),
        source_count: 0,
        source_digest: String::new(),
        source_watermark: 0,
        source_revision: None,
        index_partial: population.index_partial,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires an owned isolated PG16.16 fixture"]
async fn native_pg_projection_scope_proofs_and_delete_fences() {
    let pool = fixture().await;
    let epoch = format!(
        "native-analysis-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let other_epoch = format!("{epoch}-other");
    let workspace = WorkspaceId::DEFAULT;
    let other_workspace = "native/other";
    let now = 40_000;
    let reader = reader_context(workspace, now);
    let mut db = pool.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    crate::observation_query::ingest::lock(&tx, workspace, &epoch)
        .await
        .unwrap();
    for session in ["a", "b", "c", "d", "x", "y"] {
        source(&tx, workspace, &epoch, session).await;
    }
    let chain = event(workspace, &["a", "b", "c"], 1);
    project(&tx, workspace, &epoch, &chain).await.unwrap();
    // Exact replay changes neither R nor retained proof identity.
    let initial = resolve(&tx, &reader, &epoch, &ids(&["c"]), 0, None, None, false)
        .await
        .unwrap();
    project(&tx, workspace, &epoch, &chain).await.unwrap();
    let repeated = resolve(&tx, &reader, &epoch, &ids(&["c"]), 0, None, None, false)
        .await
        .unwrap();
    assert_eq!(initial.r, 2, "only the two edge transitions advance R");
    assert_eq!(initial.r, repeated.r);
    assert_eq!(initial.used_roots, repeated.used_roots);
    assert_eq!(initial.members.len(), 3);
    assert!(
        initial
            .members
            .iter()
            .all(|member| member.anchor == "a" && member.gap.is_none())
    );
    assert_eq!(initial.used_roots.len(), 1);
    assert_eq!(initial.used_roots[0].0, "a");
    let pinned = scope(&initial, &reader, &epoch, now);
    assert_eq!(pinned.used_edges.len(), 2);
    check_live(&tx, &pinned, now).await.unwrap();

    let mut unknown = event(workspace, &["d"], 2);
    unknown.complete = false;
    unknown.proof_observation = None;
    project(&tx, workspace, &epoch, &unknown).await.unwrap();
    let d = resolve(&tx, &reader, &epoch, &ids(&["d"]), 0, None, None, false)
        .await
        .unwrap();
    assert_eq!(d.members[0].gap.as_deref(), Some("predecessor_unknown"));
    assert!(d.used_roots.is_empty());
    let filtered = resolve(
        &tx,
        &reader,
        &epoch,
        &ids(&["a", "b", "c", "d"]),
        0,
        Some("c"),
        Some(&ids(&["b"])),
        true,
    )
    .await
    .unwrap();
    assert_eq!(filtered.members.len(), 3);
    assert!(filtered.members.iter().all(|member| member.anchor == "a"));
    assert!(filtered.index_partial);
    assert!(
        resolve(
            &tx,
            &reader,
            &epoch,
            &ids(&["a", "b", "c", "d"]),
            0,
            None,
            Some(&BTreeSet::new()),
            false,
        )
        .await
        .unwrap()
        .members
        .is_empty()
    );
    assert!(matches!(
        resolve(
            &tx,
            &reader,
            &epoch,
            &ids(&["a"]),
            0,
            Some("absent"),
            None,
            false,
        )
        .await,
        Err(ObservationQueryError::InvalidQuery)
    ));
    let restricted = ObservationReaderContext::run_scoped(
        WorkspaceId::default(),
        "native-restricted".into(),
        1,
        now + 1000,
        ids(&["allowed-run"]),
        false,
        false,
    )
    .unwrap();
    assert!(matches!(
        resolve(&tx, &restricted, &epoch, &ids(&["c"]), 0, None, None, false,).await,
        Err(ObservationQueryError::Unauthorized)
    ));

    let unrelated = event(workspace, &["x", "y"], 3);
    project(&tx, workspace, &epoch, &unrelated).await.unwrap();
    check_live(&tx, &pinned, now).await.unwrap();
    assert!(matches!(
        check_live(&tx, &pinned, pinned.expires_ms).await,
        Err(ObservationQueryError::StalePreview)
    ));
    let mut revoke = event(workspace, &["d"], 4);
    revoke.complete = false;
    revoke.invalid_edges = Some(NativeInvalidEdgesV1 {
        edges: vec![["b".into(), "c".into()]],
        observation: revoke.proof_observation.clone().unwrap(),
    });
    project(&tx, workspace, &epoch, &revoke).await.unwrap();
    assert!(matches!(
        check_live(&tx, &pinned, now).await,
        Err(ObservationQueryError::StalePreview)
    ));
    let mut renewed = event(workspace, &["b", "c"], 5);
    renewed.complete = false;
    project(&tx, workspace, &epoch, &renewed).await.unwrap();
    assert!(matches!(
        check_live(&tx, &pinned, now).await,
        Err(ObservationQueryError::StalePreview)
    ));
    let current = resolve(&tx, &reader, &epoch, &ids(&["c"]), 0, None, None, false)
        .await
        .unwrap();
    assert_eq!(current.members.len(), 3);
    let current_scope = scope(&current, &reader, &epoch, now);
    check_live(&tx, &current_scope, now).await.unwrap();

    // A root row alone loses authority when its originating request expires.
    project(&tx, workspace, &epoch, &event(workspace, &["d"], 6))
        .await
        .unwrap();
    let rooted = resolve(&tx, &reader, &epoch, &ids(&["d"]), 0, None, None, false)
        .await
        .unwrap();
    assert!(rooted.members[0].gap.is_none());
    let rooted_scope = scope(&rooted, &reader, &epoch, now);
    check_live(&tx, &rooted_scope, now).await.unwrap();
    tx.execute("DELETE FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id='native-d'", &[&workspace, &epoch]).await.unwrap();
    assert!(matches!(
        check_live(&tx, &rooted_scope, now).await,
        Err(ObservationQueryError::StalePreview)
    ));

    // Epoch and workspace readers see their own physical member, without the
    // other namespace's edges or native presence.
    for (isolated_workspace, isolated_epoch) in [
        (workspace, other_epoch.as_str()),
        (other_workspace, epoch.as_str()),
    ] {
        crate::observation_query::ingest::lock(&tx, isolated_workspace, isolated_epoch)
            .await
            .unwrap();
        source(&tx, isolated_workspace, isolated_epoch, "c").await;
        let isolated_reader = reader_context(isolated_workspace, now);
        let isolated = resolve(
            &tx,
            &isolated_reader,
            isolated_epoch,
            &ids(&["c"]),
            0,
            None,
            None,
            false,
        )
        .await
        .unwrap();
        assert_eq!(isolated.members.len(), 1);
        assert_eq!(isolated.members[0].anchor, "c");
        assert!(isolated.members[0].gap.is_none());
        assert!(isolated.used_roots.is_empty());
    }

    // A content-only barrier has retained pre-barrier source requests.
    tx.execute("INSERT INTO observation_query_session_tombstone(workspace,control_epoch,session_id,content_only,delete_rollups,deleted_at_ms,through_ms)
                VALUES($1,$2,'b',true,false,$3,$3)", &[&workspace,&epoch,&now]).await.unwrap();
    check_live(&tx, &current_scope, now).await.unwrap();

    full_delete(&tx, workspace, &epoch, "b", now).await.unwrap();
    tx.execute("DELETE FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND session_id='b'", &[&workspace, &epoch]).await.unwrap();
    assert!(matches!(
        check_live(&tx, &current_scope, now).await,
        Err(ObservationQueryError::StalePreview)
    ));
    project(&tx, workspace, &epoch, &chain).await.unwrap();
    let retained = resolve(&tx, &reader, &epoch, &ids(&["c"]), 0, None, None, false)
        .await
        .unwrap();
    assert_eq!(retained.members.len(), 1);
    assert_eq!(retained.members[0].id, "c");
    assert_eq!(
        retained.members[0].gap.as_deref(),
        Some("predecessor_unknown")
    );
    assert!(retained.used_roots.is_empty());
    let dangling: i64 = tx.query_one(
        "SELECT count(*) FROM observation_query_native_edge WHERE workspace=$1 AND control_epoch=$2 AND (parent_id='b' OR child_id='b')",
        &[&workspace, &epoch],
    ).await.unwrap().get(0);
    assert_eq!(dangling, 0);

    // A new own-row origin permits a new suffix across the full cut. A
    // subsequent older source row contradicts that origin even for a pinned R.
    tx.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary)
        VALUES($1,$2,'new-b','b','turn','complete',42500,42500,'{}'),
              ($1,$2,'native-z','z','turn','complete',42500,42500,'{}')", &[&workspace,&epoch]).await.unwrap();
    let mut fresh = event(workspace, &["a", "b", "z"], 7);
    fresh.ingress_at_ms = 45_500;
    fresh.proof_observation.as_mut().unwrap().observed_at_ms = 45_500;
    fresh.current_state = Some(hiroute_domain::NativeCurrentStateV1 {
        value: hiroute_domain::NativeSessionStateV1::Open,
        observation: fresh.proof_observation.clone().unwrap(),
        started_at_ms: Some(42_000),
    });
    project(&tx, workspace, &epoch, &fresh).await.unwrap();
    let suffix = resolve(&tx, &reader, &epoch, &ids(&["z"]), 0, None, None, false)
        .await
        .unwrap();
    assert_eq!(suffix.members.len(), 2);
    assert!(suffix.members.iter().all(|member| member.anchor == "b"));
    let lease = scope(&suffix, &reader, &epoch, fresh.ingress_at_ms);
    assert_eq!(lease.used_edges.len(), 1);
    check_live(&tx, &lease, fresh.ingress_at_ms).await.unwrap();
    tx.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary)
        VALUES($1,$2,'late-old-z','z','turn','complete',10000,10000,'{}')", &[&workspace,&epoch]).await.unwrap();
    assert!(matches!(
        check_live(&tx, &lease, fresh.ingress_at_ms).await,
        Err(ObservationQueryError::StalePreview)
    ));

    // Reuse following neutral expiry cannot restore the original parent.
    tx.execute("DELETE FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND session_id='x'", &[&workspace,&epoch]).await.unwrap();
    expire_session(&tx, workspace, &epoch, "x", now)
        .await
        .unwrap();
    tx.execute("INSERT INTO observation_query_request(workspace,control_epoch,request_id,session_id,turn_id,facts_completeness,started_at_ms,updated_at_ms,summary)
        VALUES($1,$2,'new-x','x','turn','complete',42500,42500,'{}')", &[&workspace,&epoch]).await.unwrap();
    let expired = resolve(&tx, &reader, &epoch, &ids(&["y"]), 0, None, None, false)
        .await
        .unwrap();
    assert_eq!(expired.members.len(), 1);
    assert_eq!(
        expired.members[0].gap.as_deref(),
        Some("predecessor_unavailable")
    );
    tx.rollback().await.unwrap();
}
