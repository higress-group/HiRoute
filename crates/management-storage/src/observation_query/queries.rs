use super::*;
use hiroute_domain::*;
use tokio_postgres::Transaction;

pub(super) async fn authorize(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    request: &str,
    now: i64,
) -> Result<(), Error> {
    reader.check(now, false, false)?;
    if let Some(runs) = reader.allowed_runs() {
        let row=tx.query_opt("SELECT run_id,conflicted FROM observation_query_relation WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",&[&reader.workspace().as_str(),&epoch,&request]).await.map_err(storage)?.ok_or(Error::Unauthorized)?;
        if row.get::<_, bool>(1) || !runs.contains(&row.get::<_, String>(0)) {
            return Err(Error::Unauthorized);
        }
    }
    Ok(())
}
pub(super) mod requests;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    binding: String,
    visibility: i64,
    watermark: i64,
    last: i64,
    after_id: String,
}
impl ObservationQueryPort for PgObservationStore {
    fn session_deletion_progress(
        &self,
        principal: &ObservationPrincipalV1,
        operation_id: &str,
    ) -> Result<Option<DistributedSessionDeletionProgressV1>, Error> {
        PgObservationStore::session_deletion_progress(self, principal, operation_id)
    }
    fn observation_analysis(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationAnalysisQueryV1,
        range: Option<&AnalysisTimeRangeV1>,
        prices: Option<&AnalysisPricesV1>,
        now: i64,
    ) -> Result<ObservationAnalysisPageV1, Error> {
        self.analysis_read(r, q, range, prices, now)
    }

    fn observed_api_equivalent_value(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationValueQueryV2,
        reference: &ApiEquivalentPriceV1,
        prices: &[ApiEquivalentPriceV1],
        n: i64,
    ) -> Result<ApiEquivalentValueReportV1, Error> {
        self.api_equivalent_value(r, q, reference, prices, n)
    }
    fn observed_trust_cost(
        &self,
        r: &ObservationReaderContext,
        q: &TrustCostScopeV1,
        reference: &ApiEquivalentPriceV1,
        prices: &[ApiEquivalentPriceV1],
        n: i64,
    ) -> Result<ApiEquivalentValueReportV1, Error> {
        self.trust_cost(r, q, reference, prices, n)
    }

    fn search_observed_sessions(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationSearchQueryV2,
        n: i64,
    ) -> Result<ObservationSessionSearchPageV1, Error> {
        self.session_search(r, q, n)
    }

    fn observed_catalog(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationCatalogQueryV2,
        n: i64,
    ) -> Result<ObservationCatalogPageV2, Error> {
        self.catalog(r, q, n)
    }
    fn observed_ancestry(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationAncestryQueryV2,
        n: i64,
    ) -> Result<ObservationAncestryV2, Error> {
        self.ancestry(r, q, n)
    }
    fn search_observed_text(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationSearchQueryV2,
        n: i64,
    ) -> Result<ObservationSearchPageV2, Error> {
        self.text_search(r, q, n)
    }

    fn observed_maintenance_status(
        &self,
        reader: &ObservationReaderContext,
        now: i64,
    ) -> Result<ObservationMaintenanceStatusV2, Error> {
        reader.check(now, false, false)?;
        if reader.allowed_runs().is_some() {
            return Err(Error::Unauthorized);
        }
        Ok(ObservationMaintenanceStatusV2 {
            running: self
                .maintenance_running
                .load(std::sync::atomic::Ordering::Acquire),
            index_running: false,
            error_count: self
                .maintenance_errors
                .load(std::sync::atomic::Ordering::Relaxed),
        })
    }
    fn list_observed_requests(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationRequestQuery,
        n: i64,
    ) -> Result<ObservationRequestPage, Error> {
        self.requests(r, q, n, false)
    }
    fn observed_timeline(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationRequestQuery,
        n: i64,
    ) -> Result<ObservationRequestPage, Error> {
        if q.session_id.is_none() {
            return Err(Error::InvalidQuery);
        }
        self.requests(r, q, n, true)
    }
    fn observed_sessions(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationRequestQuery,
        n: i64,
    ) -> Result<ObservationSessionPageV2, Error> {
        self.sessions(r, q, n)
    }
    fn observed_valuation(
        &self,
        r: &ObservationReaderContext,
        request: &LogicalRequestId,
        n: i64,
    ) -> Result<ObservationValuationSummaryV2, Error> {
        r.check(n, false, false)?;
        let r = r.clone();
        let request = request.clone();
        let current = self.epoch.clone();
        let bound = self.read_workspace.clone();
        self.bridge.run(read_deadline(&r), move |pool| async move {
            let mut db = pool.get().await.map_err(storage)?;
            let tx = db.build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true).start().await.map_err(storage)?;
            let target = recovery::target(&tx, bound.as_ref(), &r, &current, &request, false).await?;
            authorize(&tx, &r, &target.epoch, request.as_str(), n).await?;
            let row = tx.query_opt(
                "SELECT valuation FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
                &[&r.workspace().as_str(), &target.epoch, &request.as_str()],
            ).await.map_err(storage)?.ok_or(Error::NotFound)?;
            let value = decode(&row.get::<_, String>(0))?;
            tx.commit().await.map_err(storage)?;
            recovery::check(&db, r.workspace(), &current, &target).await?;
            Ok(value)
        })
    }
    fn observed_facts(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationFactsQueryV2,
        n: i64,
    ) -> Result<ObservationFactsPageV2, Error> {
        r.check(n, false, false)?;
        if q.limit == 0 || q.limit > 200 {
            return Err(Error::InvalidQuery);
        }
        let r = r.clone();
        let q = q.clone();
        let current = self.epoch.clone();
        let bound = self.read_workspace.clone();
        let authority = self.authority.clone();
        self.bridge.run(read_deadline(&r), move |pool| async move {
            let mut db = pool.get().await.map_err(storage)?;
            let tx = db.build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true).start().await.map_err(storage)?;
            let target = recovery::target(&tx, bound.as_ref(), &r, &current, &q.request_id, false).await?;
            let epoch = &target.epoch;
            authorize(&tx, &r, epoch, q.request_id.as_str(), n).await?;
            let exists: bool = tx.query_one(
                "SELECT EXISTS(SELECT 1 FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)",
                &[&r.workspace().as_str(), &epoch, &q.request_id.as_str()],
            ).await.map_err(storage)?.get(0);
            if !exists {
                return Err(Error::Unavailable);
            }
            let identity = (r.binding()?, epoch, &q.request_id, q.limit, q.include_routing_observations);
            let binding = match (q.include_failure_evidence, target.current_visibility) {
                (true, Some(visibility)) => CanonicalDigest::of(&(identity, true, &current, visibility)),
                (true, None) => CanonicalDigest::of(&(identity, true)),
                (false, Some(visibility)) => CanonicalDigest::of(&(identity, &current, visibility)),
                (false, None) => CanonicalDigest::of(&identity),
            }.map_err(storage)?.to_string();
            let visibility: i64 = tx.query_one(
                "SELECT visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
                &[&r.workspace().as_str(), &epoch],
            ).await.map_err(storage)?.try_get(0).map_err(storage)?;
            let mut cursor = if let Some(encoded) = &q.cursor {
                let cursor: Cursor = decode_cursor(&authority, encoded)?;
                if cursor.binding != binding || cursor.visibility != visibility {
                    return Err(Error::StalePreview);
                }
                cursor
            } else {
                Cursor {
                    binding, visibility, after_id: String::new(), last: 0,
                    watermark: tx.query_one(
                        "SELECT COALESCE(MAX(id),0) FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
                        &[&r.workspace().as_str(), &epoch, &q.request_id.as_str()],
                    ).await.map_err(storage)?.get(0),
                }
            };
            let rows = tx.query(
                "SELECT id,safe_fact FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND id>$4 AND id<=$5 ORDER BY id LIMIT $6",
                &[&r.workspace().as_str(), &epoch, &q.request_id.as_str(), &cursor.last, &cursor.watermark, &(i64::from(q.limit)+1)],
            ).await.map_err(storage)?;
            let more = rows.len() > usize::from(q.limit);
            let mut facts = Vec::new();
            for row in rows.into_iter().take(usize::from(q.limit)) {
                cursor.last = row.get(0);
                let mut fact: ObservationSafeFactV2 = decode(&row.get::<_, String>(1))?;
                fact.routing_context = None;
                fact.pre_applicability_schema_digest = None;
                if target.sensitive_fields_deleted {
                    fact.sensitive_fields_deleted = true;
                }
                if !q.include_routing_observations {
                    fact.routing_observation = None;
                    fact.decision_protocol = None;
                }
                if !q.include_failure_evidence {
                    fact.omit_failure_evidence();
                }
                facts.push(fact);
            }
            tx.commit().await.map_err(storage)?;
            check_visibility(&db, r.workspace().as_str(), epoch, visibility).await?;
            recovery::check(&db, r.workspace(), &current, &target).await?;
            Ok(ObservationFactsPageV2 {
                facts,
                next_cursor: more.then(|| encode_cursor(&authority, &cursor)).transpose()?,
                projection_partial: false,
            })
        })
    }
    fn observed_content_page(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationContentQueryV2,
        n: i64,
    ) -> Result<ObservationContentPageV2, Error> {
        r.check(n, true, false)?;
        let r = r.clone();
        let q = q.clone();
        let current = self.epoch.clone();
        let bound = self.read_workspace.clone();
        let authority = self.authority.clone();
        self.bridge.run(read_deadline(&r), move |pool| async move {
            let mut db = pool.get().await.map_err(storage)?;
            let tx = db
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(storage)?;
            let target =
                recovery::target(&tx, bound.as_ref(), &r, &current, &q.request_id, true).await?;
            let epoch = &target.epoch;
            let (page, visibility) = content::page(&tx, &r, &q, epoch, &authority, n).await?;
            tx.commit().await.map_err(storage)?;
            check_visibility(&db, r.workspace().as_str(), epoch, visibility).await?;
            recovery::check(&db, r.workspace(), &current, &target).await?;
            Ok(page)
        })
    }
    fn preview_session_deletion_v2(
        &self,
        p: &ObservationPrincipalV1,
        s: &SessionDeletionSpecV1,
        t: i64,
    ) -> Result<SessionDeletionPreviewV2, Error> {
        self.preview_deletion(p, s, t)
    }
    fn apply_session_deletion_v2(
        &self,
        p: &ObservationPrincipalV1,
        v: &SessionDeletionPreviewV2,
        a: &CanonicalDigest,
        n: i64,
    ) -> Result<SessionDeletionOutcomeV2, Error> {
        self.apply_deletion(p, v, a, n)
    }
    fn list_sessions(
        &self,
        w: &WorkspaceId,
        q: &SessionListQueryV1,
    ) -> Result<SessionListV1, Error> {
        self.legacy_sessions(w, q)
    }
    fn get_session(
        &self,
        w: &WorkspaceId,
        id: &SessionId,
        mode: ContentMode,
    ) -> Result<SessionDetailV1, Error> {
        self.legacy_session(w, id, mode)
    }
    fn get_receipt(&self, w: &WorkspaceId, id: &ReceiptId) -> Result<RoutingReceiptV1, Error> {
        self.legacy_receipt(w, id)
    }
    fn get_value(&self, _: &WorkspaceId, _: &ValueQueryV1) -> Result<ValueViewV1, Error> {
        Err(Error::Unavailable)
    }
    fn tier1_loss_alerts(
        &self,
        workspace: &WorkspaceId,
        query: &Tier1LossQueryV1,
    ) -> Result<Tier1LossPageV1, Error> {
        self.loss_page(workspace, query)
    }
    fn tier2_coverage(
        &self,
        reader: &ObservationReaderContext,
        query: &Tier2CoverageQueryV1,
        now_ms: i64,
    ) -> Result<Tier2CoverageReportV1, Error> {
        PgObservationStore::tier2_coverage(self, reader, query.limit, now_ms)
    }
    fn get_status(&self, workspace: &WorkspaceId) -> Result<ObservationStatusV1, Error> {
        self.status(workspace)
    }
    fn observed_value_report(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationValueQueryV2,
        g: ValueGroupByV1,
        n: i64,
    ) -> Result<ObservationValueReportV2, Error> {
        self.value_report(r, q, g, n)
    }
    fn observed_value_totals(
        &self,
        r: &ObservationReaderContext,
        q: &ObservationValueQueryV2,
        n: i64,
    ) -> Result<ObservationValueSummaryV2, Error> {
        Ok(self.value_report(r, q, ValueGroupByV1::None, n)?.summary)
    }
    fn observed_plan_quality_samples(
        &self,
        r: &ObservationReaderContext,
        q: &PlanQualitySamplesQuery,
        n: i64,
    ) -> Result<PlanQualitySamplesPage, Error> {
        self.quality_samples(r, q, n)
    }
    fn observed_trust_generation(
        &self,
        r: &ObservationReaderContext,
        n: i64,
    ) -> Result<(u64, u64), Error> {
        r.check(n, false, false)?;
        let r = r.clone();
        let epoch = self.epoch.clone();
        self.bridge.run(read_deadline(&r),move|pool|async move{let db=pool.get().await.map_err(storage)?;let row=db.query_opt("SELECT quality_revision,visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",&[&r.workspace().as_str(),&epoch]).await.map_err(storage)?;row.map(|row|Ok((u64::try_from(row.try_get::<_,i64>(0).map_err(storage)?).map_err(storage)?,u64::try_from(row.try_get::<_,i64>(1).map_err(storage)?).map_err(storage)?))).unwrap_or(Ok((0,0)))})
    }
    fn observed_routing_timeline(
        &self,
        r: &ObservationReaderContext,
        q: &RoutingTimelineQueryV1,
        n: i64,
    ) -> Result<RoutingTimelinePageV1, Error> {
        self.routing_timeline(r, q, n)
    }
    fn observed_trust_population(
        &self,
        r: &ObservationReaderContext,
        q: &TrustPopulationQueryV1,
        n: i64,
    ) -> Result<TrustPopulationV1, Error> {
        self.trust_population(r, q, n, false)
    }
    fn observed_trust_suggestion_population(
        &self,
        r: &ObservationReaderContext,
        q: &TrustPopulationQueryV1,
        n: i64,
    ) -> Result<TrustPopulationV1, Error> {
        self.trust_population(r, q, n, true)
    }
}
