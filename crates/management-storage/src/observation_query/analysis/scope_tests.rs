//! Lease/CAS storage vectors use original acknowledged Gateway input. They do not
//! replace the six-view public port oracle owned by the read integrator.
use super::super::{lifecycle, prices};
use super::*;
use crate::{PgConfig, PgPool};
use hiroute_control_protocol::v1::{
    BundleVersion, ReportUsageBatchRequest, UsageRecord, UsageStream,
};
use hiroute_integrations::gateway::project_execution_payload;
use hiroute_observation::{
    DigestAuthority, LocalObservationStore,
    writer::{IngestOutcome, ObservationCommitPort},
};
use serde_json::Value;
use std::sync::Arc;

#[derive(Deserialize)]
struct Captured {
    epoch: String,
    sequence: u64,
    id: String,
    request: String,
    version: Version,
    schema: String,
    digest: Vec<u8>,
    body: Vec<u8>,
}
#[derive(Deserialize)]
struct Version {
    workspace_id: String,
    bundle_revision: u64,
    bundle_sha256: Vec<u8>,
}
fn config(role: &str) -> PgConfig {
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("HIROUTE_PG_FIXTURE_MANIFEST").unwrap()).unwrap(),
    )
    .unwrap();
    assert!(
        std::path::Path::new(manifest["root"].as_str().unwrap())
            .join(".hiroute-management-pg-fixture")
            .is_file()
    );
    serde_json::from_slice(&std::fs::read(manifest["configs"][role].as_str().unwrap()).unwrap())
        .unwrap()
}
struct Fixture {
    pool: PgPool,
    store: PgObservationStore,
    local: LocalObservationStore,
    _directory: tempfile::TempDir,
    epoch: String,
    now: i64,
    range: AnalysisTimeRangeV1,
    reader: ObservationReaderContext,
    capture: AnalysisPricesV1,
}
impl Fixture {
    async fn open() -> Self {
        let migrate = PgPool::open(config("migrate")).await.unwrap();
        migrate.bootstrap("hiroute_runtime").await.unwrap();
        migrate.install_tier1_schema().await.unwrap();
        migrate.install_observation_query_schema().await.unwrap();
        let pool = PgPool::open(config("runtime")).await.unwrap();
        let epoch = format!(
            "analysis-lease-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let captured: Vec<Captured> = serde_json::from_slice(
            &std::fs::read(std::env::var("HIROUTE_WAL_CAPTURE").unwrap()).unwrap(),
        )
        .unwrap();
        let records = captured
            .into_iter()
            .map(|r| UsageRecord {
                producer_epoch: r.epoch,
                sequence: r.sequence,
                event_id: r.id,
                request_id: r.request,
                stream: UsageStream::ExecutionFact as i32,
                bundle_version: Some(BundleVersion {
                    workspace_id: r.version.workspace_id,
                    control_epoch: epoch.clone(),
                    bundle_revision: r.version.bundle_revision,
                    bundle_sha256: r.version.bundle_sha256,
                }),
                envelope_schema: r.schema,
                envelope_sha256: r.digest,
                envelope: r.body,
            })
            .collect::<Vec<_>>();
        let committed = pool
            .commit_tier1_batch(
                WorkspaceId::DEFAULT,
                &epoch,
                &ReportUsageBatchRequest {
                    instance: None,
                    control_epoch: epoch.clone(),
                    batch_id: "analysis-lease-fixture".into(),
                    records: records.clone(),
                },
            )
            .await
            .unwrap();
        let authority = DigestAuthority::new([71; 32]);
        let directory = tempfile::tempdir().unwrap();
        let local = LocalObservationStore::open(directory.path().join("oracle"), authority.clone())
            .unwrap();
        let mut first = i64::MAX;
        let mut last = 0;
        let mut prices = std::collections::BTreeMap::new();
        let mut count = 0;
        for record in &records {
            if !committed.committed.iter().any(|w| {
                w.producer_epoch == record.producer_epoch
                    && w.stream == record.stream
                    && record.sequence <= w.through_sequence
            }) {
                continue;
            }
            let fact = project_execution_payload(&record.envelope).unwrap();
            let at = fact.occurred_at_ms().unwrap();
            first = first.min(at);
            last = last.max(at);
            assert!(matches!(
                local.ingest_fact(&fact, &[]).unwrap(),
                IngestOutcome::Ack(_)
            ));
            count += 1;
            if let ExecutionFactV1::AttemptStarted {
                stable_binding_id, ..
            } = &fact.fact
                && let Some(mut quote) = fact.pricing.as_ref().and_then(|p| p.quote.clone())
            {
                quote.valuation_kind = PriceValuationKindV1::ApiEquivalent;
                quote.exact_target.valuation_kind = PriceValuationKindV1::ApiEquivalent;
                quote.quote_digest = quote.computed_digest().unwrap();
                prices
                    .entry(stable_binding_id.clone())
                    .or_insert(ApiEquivalentPriceV1 {
                        binding_id: stable_binding_id.clone(),
                        execution_model_configuration_id: None,
                        quote,
                    });
            }
        }
        assert_eq!(count, 48);
        while local.settle_pending_valuations(200).unwrap() > 0 {}
        let now = last + 1;
        let reader = ObservationReaderContext::local_user(
            WorkspaceId::default(),
            "analysis-lease-reader".into(),
            1,
            now + 2 * LIFETIME_MS,
            true,
            true,
        )
        .unwrap();
        let store = PgObservationStore::open(config("runtime"), epoch.clone(), Arc::new(authority))
            .unwrap();
        let prices = prices.into_values().collect::<Vec<_>>();
        assert!(!prices.is_empty());
        let capture = AnalysisPricesV1 {
            generation_ref: serde_json::to_string(&prices[0].quote.generation_ref).unwrap(),
            evaluated_at_ms: now,
            reference_binding_id: Some(prices[0].binding_id.clone()),
            prices,
        };
        Self {
            pool,
            store,
            local,
            _directory: directory,
            epoch,
            now,
            range: AnalysisTimeRangeV1 {
                requested_from_ms: first,
                requested_to_ms: now,
                effective_from_ms: first,
                effective_to_ms: now,
                from_utc_offset_seconds: 0,
                to_utc_offset_seconds: 0,
                clipped_for_retention: false,
            },
            reader,
            capture,
        }
    }
    fn query(&self) -> ObservationAnalysisQueryV1 {
        let mut q = ObservationAnalysisQueryV1::new(AnalysisViewV1::Conversations);
        q.plan_id = Some("legacy/enterprise-smoke".into());
        q.currency = Some(self.capture.prices[0].quote.currency.clone());
        q
    }
    async fn native_free_population(&self, tx: &Transaction<'_>) -> Population {
        let rows=tx.query("SELECT DISTINCT session_id FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 ORDER BY session_id",&[&WorkspaceId::DEFAULT,&self.epoch]).await.unwrap();
        // This original ordinary capture has no native continuation stream, so R=0
        // and self-anchored physical membership are the actual resolved facts.
        Population {
            r: 0,
            members: rows
                .iter()
                .map(|r| {
                    let id: String = r.get(0);
                    Member {
                        id: id.clone(),
                        anchor: id,
                        predecessor: None,
                        gap: None,
                        edge_versions: vec![],
                    }
                })
                .collect(),
            used_roots: vec![],
            index_partial: false,
            recovery: None,
        }
    }
    async fn create(
        &self,
        tx: &Transaction<'_>,
        q: &ObservationAnalysisQueryV1,
        now: i64,
    ) -> Scope {
        create(
            tx,
            &self.store,
            &self.reader,
            q,
            self.range.clone(),
            self.native_free_population(tx).await,
            now,
        )
        .await
        .unwrap()
    }
}

#[tokio::test]
#[ignore = "requires an exclusive owned PostgreSQL fixture and original Gateway WAL capture"]
async fn real_pg_scope_population_cas_cursor_epoch_expiry_and_local_oracle() {
    let f = Fixture::open().await;
    let q = f.query();
    let local = f
        .local
        .observed_analysis(&f.reader, &q, Some(&f.range), None, f.now)
        .unwrap();
    let mut db = f.pool.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    let mut scope = f.create(&tx, &q, f.now).await;
    assert_eq!(
        scope.source_count,
        local
            .conversations
            .iter()
            .map(|c| c.request_count)
            .sum::<u64>()
    );
    assert_eq!(scope.source_count, 3);
    let members = members(&tx, &scope).await.unwrap();
    let local_members = local
        .conversations
        .iter()
        .flat_map(|c| c.members.iter().map(|m| m.session_id.clone()))
        .collect::<BTreeSet<_>>();
    assert_eq!(
        members
            .iter()
            .map(|m| m.id.clone())
            .collect::<BTreeSet<_>>(),
        local_members
    );
    prices::capture(&tx, &mut scope, &f.capture).await.unwrap();
    // Controlled E identifiers exercise lease assignment only; the integrated
    // numeric owner separately proves the monetary input versions at those leases.
    assert_eq!(pin_numeric(&mut scope, 17), 17);
    assert_eq!(pin_numeric(&mut scope, 99), 17);
    save(&tx, &mut scope).await.unwrap();
    let initial = token(&f.store, &scope).unwrap();
    let page = next(&f.store, &scope, &q, 1).unwrap();
    let expiry = scope.expires_ms;
    tx.commit().await.unwrap();
    let reopened = PgObservationStore::open(
        config("runtime"),
        f.epoch.clone(),
        Arc::new(DigestAuthority::new([71; 32])),
    )
    .unwrap();
    let tx = db.transaction().await.unwrap();
    let follow = ObservationAnalysisQueryV1 {
        analysis_scope: Some(initial.clone()),
        cursor: Some(page.clone()),
        ..q.clone()
    };
    let (mut loaded, offset) = load(&tx, &reopened, &f.reader, &follow, f.now + 1)
        .await
        .unwrap();
    assert_eq!(offset, 1);
    assert_eq!(loaded.expires_ms, expiry);
    assert_eq!(loaded.e, Some(17));
    assert_eq!(
        prices::load(&tx, &loaded)
            .await
            .unwrap()
            .unwrap()
            .generation_ref,
        f.capture.generation_ref
    );
    let mut stale = loaded.clone();
    loaded.currency = Some("USD".into());
    save(&tx, &mut loaded).await.unwrap();
    stale.currency = Some("CNY".into());
    assert_eq!(
        save(&tx, &mut stale).await.unwrap_err(),
        Error::RevisionConflict
    );
    tx.commit().await.unwrap();
    let tx = db.transaction().await.unwrap();
    let wrong = ObservationAnalysisQueryV1 {
        limit: q.limit + 1,
        ..follow.clone()
    };
    assert_eq!(
        load(&tx, &reopened, &f.reader, &wrong, f.now + 2)
            .await
            .err()
            .unwrap(),
        Error::InvalidQuery
    );
    let wrong = ObservationAnalysisQueryV1 {
        plan_id: Some("another-plan".into()),
        analysis_scope: Some(initial.clone()),
        ..q.clone()
    };
    assert_eq!(
        load(&tx, &reopened, &f.reader, &wrong, f.now + 2)
            .await
            .err()
            .unwrap(),
        Error::InvalidQuery
    );
    let other = ObservationReaderContext::local_user(
        WorkspaceId::default(),
        "different-reader".into(),
        1,
        f.now + 2 * LIFETIME_MS,
        true,
        true,
    )
    .unwrap();
    assert_eq!(
        load(&tx, &reopened, &other, &follow, f.now + 2)
            .await
            .err()
            .unwrap(),
        Error::StalePreview
    );
    let foreign_epoch = PgObservationStore::open(
        config("runtime"),
        format!("other-{}", f.epoch),
        Arc::new(DigestAuthority::new([71; 32])),
    )
    .unwrap();
    assert_eq!(
        load(&tx, &foreign_epoch, &f.reader, &follow, f.now + 2)
            .await
            .err()
            .unwrap(),
        Error::StalePreview
    );
    assert_eq!(
        load(&tx, &reopened, &f.reader, &follow, expiry)
            .await
            .err()
            .unwrap(),
        Error::StalePreview
    );
    tx.commit().await.unwrap();
    let tx = db.transaction().await.unwrap();
    // A controlled attribution change exercises the same durable notification
    // as an authenticated session owner update; original source facts stay intact.
    lock(&tx, WorkspaceId::DEFAULT, &f.epoch).await.unwrap();
    tx.execute("UPDATE observation_query_legacy_session SET agent_id='scope-agent' WHERE workspace=$1 AND control_epoch=$2",&[&WorkspaceId::DEFAULT,&f.epoch]).await.unwrap();
    let agent_query = ObservationAnalysisQueryV1 {
        agent_id: Some("scope-agent".into()),
        ..q.clone()
    };
    let agent_scope = f.create(&tx, &agent_query, f.now + 2).await;
    assert_eq!(agent_scope.source_count, 3);
    let old_revision = agent_scope.source_revision;
    tx.execute("UPDATE observation_query_legacy_session SET agent_id='another-agent' WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",&[&WorkspaceId::DEFAULT,&f.epoch,&members[0].id]).await.unwrap();
    assert_ne!(
        Some(revision(&tx, &agent_scope).await.unwrap()),
        old_revision
    );
    assert_eq!(
        check_live(&tx, &agent_scope).await.unwrap_err(),
        Error::StalePreview,
        "cached source revisions cannot hide changed Agent attribution"
    );
    tx.commit().await.unwrap();
    let before = f
        .store
        .preview_session_deletion_v2(
            &ObservationPrincipalV1::local_user(WorkspaceId::default()),
            &SessionDeletionSpecV1 {
                workspace_id: WorkspaceId::default(),
                session_id: SessionId::parse(members[0].id.clone()).unwrap(),
                data_class: DeletionDataClass::FactsAndContent,
                delete_rollups: false,
            },
            f.now + 3,
        )
        .unwrap();
    f.store
        .apply_session_deletion_v2(
            &ObservationPrincipalV1::local_user(WorkspaceId::default()),
            &before,
            &before.change_digest,
            f.now + 4,
        )
        .unwrap();
    let tx = db.transaction().await.unwrap();
    assert_eq!(
        load(&tx, &reopened, &f.reader, &follow, f.now + 5)
            .await
            .err()
            .unwrap(),
        Error::StalePreview
    );
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires an exclusive owned PostgreSQL fixture and original Gateway WAL capture"]
async fn real_pg_price_dedup_fixed_scope_lease_and_bounded_reclamation() {
    let f = Fixture::open().await;
    let q = f.query();
    let mut db = f.pool.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    let mut first = f.create(&tx, &q, f.now).await;
    prices::capture(&tx, &mut first, &f.capture).await.unwrap();
    pin_numeric(&mut first, 11);
    save(&tx, &mut first).await.unwrap();
    let first_id = first.p.clone().unwrap();
    let mut price_query = q.clone();
    price_query.view = AnalysisViewV1::SavingsSummary;
    price_query.basis = Some(AnalysisCostBasisV1::ApiEquivalent);
    price_query.reference_binding_id = f.capture.reference_binding_id.clone();
    let local_first = f
        .local
        .observed_analysis(
            &f.reader,
            &price_query,
            Some(&f.range),
            Some(&f.capture),
            f.now,
        )
        .unwrap();
    assert!(local_first.price_capture_ref.is_some());
    let mut later = f.create(&tx, &q, f.now + 100).await;
    let mut equivalent = f.capture.clone();
    equivalent.evaluated_at_ms += 100;
    equivalent.prices.reverse();
    for p in &mut equivalent.prices {
        p.quote.attempt_execution_at += 100;
        p.quote.quote_digest = p.quote.computed_digest().unwrap();
    }
    prices::capture(&tx, &mut later, &equivalent).await.unwrap();
    let local_later = f
        .local
        .observed_analysis(
            &f.reader,
            &price_query,
            Some(&f.range),
            Some(&equivalent),
            f.now + 100,
        )
        .unwrap();
    assert_eq!(
        local_later.price_capture_ref, local_first.price_capture_ref,
        "the Local oracle deduplicates the same normalized current-price vector"
    );
    pin_numeric(&mut later, 23);
    save(&tx, &mut later).await.unwrap();
    assert_eq!(later.p.as_ref(), Some(&first_id));
    let persisted = prices::load(&tx, &later).await.unwrap().unwrap();
    assert_eq!(
        persisted.evaluated_at_ms, f.capture.evaluated_at_ms,
        "semantic reuse retains the first captured vector body"
    );
    let original_body = encode(&persisted).unwrap();
    let mut corrupted = persisted.clone();
    corrupted.prices[0].quote.quote_digest = CanonicalDigest::of_bytes(b"corrupt-stored-quote");
    let corrupt_body = encode(&corrupted).unwrap();
    tx.execute("UPDATE observation_analysis_price SET body=$4,bytes=$5 WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&WorkspaceId::DEFAULT,&f.epoch,&first_id,&corrupt_body,&i64::try_from(corrupt_body.len()).unwrap()]).await.unwrap();
    assert_eq!(
        prices::load(&tx, &later).await.unwrap_err(),
        Error::Corrupt,
        "corrupt persisted quotes are storage failures rather than caller invalid arguments"
    );
    tx.execute("UPDATE observation_analysis_price SET body=$4,bytes=$5 WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&WorkspaceId::DEFAULT,&f.epoch,&first_id,&original_body,&i64::try_from(original_body.len()).unwrap()]).await.unwrap();

    let mut changed = f.capture.clone();
    changed.generation_ref.push_str("-new-control-capture");
    prices::capture(&tx, &mut first, &changed).await.unwrap();
    let local_follow = ObservationAnalysisQueryV1 {
        analysis_scope: local_first.analysis_scope.clone(),
        ..price_query
    };
    let local_reused = f
        .local
        .observed_analysis(&f.reader, &local_follow, None, Some(&changed), f.now + 101)
        .unwrap();
    assert_eq!(
        local_reused.price_capture_ref, local_first.price_capture_ref,
        "an existing Local scope also ignores a newer control capture"
    );
    assert_eq!(
        local_reused.expires_at_ms, local_first.expires_at_ms,
        "pages do not renew Local scope leases"
    );
    assert_eq!(
        first.p.as_ref(),
        Some(&first_id),
        "a page never replaces its captured P"
    );
    let cleanup = lifecycle::expire(&tx, WorkspaceId::DEFAULT, &f.epoch, first.expires_ms)
        .await
        .unwrap();
    assert_eq!(cleanup.scopes, 1);
    assert_eq!(cleanup.prices, 0);
    assert_eq!(cleanup.minimum_live_numeric, Some(23));
    assert!(prices::load(&tx, &later).await.unwrap().is_some());
    tx.commit().await.unwrap();
    let tx = db.transaction().await.unwrap();
    let cleanup = lifecycle::expire(&tx, WorkspaceId::DEFAULT, &f.epoch, later.expires_ms)
        .await
        .unwrap();
    assert_eq!(cleanup.scopes, 1);
    assert_eq!(cleanup.prices, 1);
    assert_eq!(cleanup.minimum_live_numeric, None);
    assert_eq!(tx.query_one("SELECT COUNT(*) FROM observation_analysis_member WHERE workspace=$1 AND control_epoch=$2",&[&WorkspaceId::DEFAULT,&f.epoch]).await.unwrap().get::<_,i64>(0),0);
    assert_eq!(tx.query_one("SELECT COUNT(*) FROM observation_analysis_source WHERE workspace=$1 AND control_epoch=$2",&[&WorkspaceId::DEFAULT,&f.epoch]).await.unwrap().get::<_,i64>(0),0);
    tx.commit().await.unwrap();
    let tx = db.transaction().await.unwrap();
    for _ in 0..10 {
        f.create(&tx, &q, f.now).await;
    }
    let cleanup = lifecycle::expire(&tx, WorkspaceId::DEFAULT, &f.epoch, f.now + LIFETIME_MS)
        .await
        .unwrap();
    assert_eq!(cleanup.scopes, 8);
    let cleanup = lifecycle::expire(&tx, WorkspaceId::DEFAULT, &f.epoch, f.now + LIFETIME_MS)
        .await
        .unwrap();
    assert_eq!(cleanup.scopes, 2);
    tx.commit().await.unwrap();
}

#[tokio::test]
#[ignore = "requires an exclusive owned PostgreSQL fixture and original Gateway WAL capture"]
async fn real_pg_price_quota_admits_one_concurrent_final_slot_without_repricing_scopes() {
    let f = Fixture::open().await;
    let q = f.query();
    let mut db = f.pool.get().await.unwrap();
    let tx = db.transaction().await.unwrap();
    // Only the admitted control generation marker varies in this quota vector;
    // every source quote and token rate remains the actually captured evidence.
    for index in 0..63 {
        let mut scope = f.create(&tx, &q, f.now).await;
        let mut capture = f.capture.clone();
        capture.generation_ref = format!("{}:quota-{index}", capture.generation_ref);
        prices::capture(&tx, &mut scope, &capture).await.unwrap();
        save(&tx, &mut scope).await.unwrap();
    }
    tx.commit().await.unwrap();
    drop(db);
    let attempt = |suffix: &'static str| {
        let f = &f;
        let q = &q;
        async move {
            let mut db = f.pool.get().await.unwrap();
            let tx = db.transaction().await.unwrap();
            let mut scope = f.create(&tx, q, f.now).await;
            let mut capture = f.capture.clone();
            capture.generation_ref = format!("{}:{suffix}", capture.generation_ref);
            let result = prices::capture(&tx, &mut scope, &capture).await;
            match result {
                Ok(()) => {
                    save(&tx, &mut scope).await.unwrap();
                    tx.commit().await.unwrap();
                    Ok(())
                }
                Err(error) => {
                    tx.rollback().await.unwrap();
                    Err(error)
                }
            }
        }
    };
    let (left, right) = tokio::join!(attempt("left"), attempt("right"));
    assert_eq!([&left, &right].into_iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        [left, right]
            .into_iter()
            .filter(|r| matches!(r, Err(Error::ReaderBusy)))
            .count(),
        1
    );
    let db = f.pool.get().await.unwrap();
    assert_eq!(db.query_one("SELECT COUNT(*) FROM observation_analysis_price WHERE workspace=$1 AND control_epoch=$2",&[&WorkspaceId::DEFAULT,&f.epoch]).await.unwrap().get::<_,i64>(0),64);
}
