//! Read-time source-matched comparison; frozen settlement and receipts are never rewritten.
use super::*;
use hiroute_domain::*;
use hiroute_observation::{
    query_v2::{
        ApiComparisonAccumulator, ApiComparisonInputV1, ApiComparisonPricingV1,
        ProjectedComparison, comparison_report,
    },
    valuation::RawUsage,
};
use std::collections::BTreeMap;

fn identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}
fn prices_valid(
    reader: &ObservationReaderContext,
    currency: &str,
    reference: &ApiEquivalentPriceV1,
    prices: &[ApiEquivalentPriceV1],
) -> Result<(), Error> {
    if prices.len() > 4096 {
        return Err(Error::InvalidQuery);
    }
    for price in prices.iter().chain(std::iter::once(reference)) {
        if price.quote.currency != currency
            || price.quote.valuation_kind != PriceValuationKindV1::ApiEquivalent
            || price.quote.exact_target.workspace_id != *reader.workspace()
            || price.quote.verify_digest().is_err()
        {
            return Err(Error::InvalidQuery);
        }
    }
    Ok(())
}
struct Request {
    id: String,
    session: String,
    updated: i64,
    valuation: ObservationValuationSummaryV2,
    billing: Vec<crate::tier1::BilledAttempt>,
    quality: Vec<ExecutionFactEnvelopeV1>,
    traffic: String,
    content_deleted: bool,
}
async fn selected(
    tx: &deadpool_postgres::Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    q: &ObservationValueQueryV2,
    from: i64,
    now: i64,
) -> Result<Vec<Request>, Error> {
    let rows=tx.query("SELECT r.request_id,r.session_id,(SELECT activity.updated_at_ms FROM observation_query_legacy_session activity WHERE activity.workspace=r.workspace AND activity.control_epoch=r.control_epoch AND activity.session_id=r.session_id),r.valuation,r.billing,r.quality,r.traffic_kind,EXISTS(SELECT 1 FROM observation_query_tombstone tomb WHERE tomb.workspace=r.workspace AND tomb.control_epoch=r.control_epoch AND tomb.request_id=r.request_id) FROM observation_query_request r WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.started_at_ms>=$3 AND r.started_at_ms<$4 AND ($5::text IS NULL OR r.session_id=$5) AND ($6::text IS NULL OR r.plan_id=$6) ORDER BY r.request_id",&[&reader.workspace().as_str(),&epoch,&from,&q.to_ms,&q.session_id,&q.plan_id]).await.map_err(storage)?;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        reader.check(now, false, false)?;
        let id: String = row.try_get(0).map_err(storage)?;
        let valuation: ObservationValuationSummaryV2 =
            decode(&row.try_get::<_, String>(3).map_err(storage)?)?;
        if valuation.request_id.as_str() != id
            || valuation.schema != "hiroute.observation.valuation-summary/v2"
        {
            return Err(Error::Corrupt);
        }
        let quality = row
            .try_get::<_, Option<String>>(5)
            .map_err(storage)?
            .map(|v| decode(&v))
            .transpose()?
            .unwrap_or_default();
        result.push(Request {
            id,
            session: row.try_get(1).map_err(storage)?,
            updated: row.try_get(2).map_err(storage)?,
            valuation,
            billing: decode(&row.try_get::<_, String>(4).map_err(storage)?)?,
            quality,
            traffic: row.try_get(6).map_err(storage)?,
            content_deleted: row.try_get(7).map_err(storage)?,
        });
    }
    Ok(result)
}
fn add(
    accumulator: &mut ApiComparisonAccumulator<'_>,
    request: &Request,
    accepted: Option<u64>,
) -> Result<(), Error> {
    if request.billing.is_empty() {
        return accumulator.add(ApiComparisonInputV1 {
            request_id: request.id.clone(),
            anchor_id: request.session.clone(),
            terminal: request.valuation.terminal_observed,
            partial: request.valuation.facts_partial,
            accepted_ordinal: accepted,
            traffic: request.traffic.clone(),
            ordinal: None,
            pricing: None,
            usage: RawUsage::default(),
        });
    }
    for attempt in &request.billing {
        let usage = &attempt.usage;
        accumulator.add(ApiComparisonInputV1 {
            request_id: request.id.clone(),
            anchor_id: request.session.clone(),
            terminal: request.valuation.terminal_observed,
            partial: request.valuation.facts_partial,
            accepted_ordinal: accepted,
            traffic: request.traffic.clone(),
            ordinal: Some(u64::from(attempt.ordinal)),
            pricing: attempt
                .pricing
                .as_ref()
                .and_then(ApiComparisonPricingV1::from_execution),
            usage: RawUsage {
                input: usage.input,
                output: usage.output,
                read: usage.cache_read,
                write: usage.cache_write,
                reasoning: usage.reasoning,
            },
        })?;
    }
    Ok(())
}
async fn memberships(
    tx: &deadpool_postgres::Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    requests: &[Request],
) -> Result<BTreeMap<String, hiroute_observation::query_v2::ProjectedTurnMember>, Error> {
    let ids = requests.iter().map(|r| r.id.clone()).collect::<Vec<_>>();
    let rows=tx.query("SELECT request_id,state FROM observation_query_turn_member WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3::text[])",&[&reader.workspace().as_str(),&epoch,&ids]).await.map_err(storage)?;
    rows.iter()
        .map(|r| {
            Ok((
                r.try_get(0).map_err(storage)?,
                decode(&r.try_get::<_, String>(1).map_err(storage)?)?,
            ))
        })
        .collect()
}
struct CostStage {
    revision: u64,
    branch: String,
    group: Option<ExecutionGroupV1>,
}
async fn stage_identities(
    tx: &deadpool_postgres::Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    plan: &str,
    segments: &[String],
    now: i64,
) -> Result<BTreeMap<String, CostStage>, Error> {
    let rows=tx.query("SELECT segment_id,execution_witness,session_id FROM observation_query_quality_owner WHERE workspace=$1 AND control_epoch=$2 AND plan_id=$3 AND segment_id=ANY($4::text[])",&[&reader.workspace().as_str(),&epoch,&plan,&segments]).await.map_err(storage)?;
    let mut result = BTreeMap::new();
    for row in rows {
        reader.check(now, false, false)?;
        let id: String = row.try_get(0).map_err(storage)?;
        let envelope: ExecutionFactEnvelopeV1 =
            decode(&row.try_get::<_, String>(1).map_err(storage)?)?;
        envelope
            .validate_persisted_contract()
            .map_err(|_| Error::Corrupt)?;
        if envelope.correlation.workspace_id != *reader.workspace()
            || envelope.correlation.conversation_id.as_str() != row.get::<_, String>(2)
        {
            return Err(Error::Corrupt);
        }
        let ExecutionFactV1::AgentTurnFinished {
            segment_id,
            plan_id,
            plan_revision,
            selected_branch_id,
            executed_branch_id,
            branch_execution,
            ..
        } = envelope.fact
        else {
            return Err(Error::Corrupt);
        };
        if segment_id != id || plan_id.as_str() != plan {
            return Err(Error::Corrupt);
        }
        result.insert(
            id,
            CostStage {
                revision: plan_revision,
                branch: executed_branch_id.unwrap_or(selected_branch_id),
                group: branch_execution.map(|b| b.group),
            },
        );
    }
    Ok(result)
}
async fn accepted(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
    ids: &[String],
) -> Result<BTreeMap<String, Option<u64>>, Error> {
    let rows=tx.query("SELECT request_id,accepted_ordinal FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3::text[])",&[&workspace.as_str(),&epoch,&ids]).await.map_err(storage)?;
    rows.iter()
        .map(|r| {
            let n: Option<i32> = r.try_get(1).map_err(storage)?;
            Ok((
                r.try_get(0).map_err(storage)?,
                n.map(u64::try_from).transpose().map_err(storage)?,
            ))
        })
        .collect()
}
async fn visibility(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
) -> Result<i64, Error> {
    Ok(tx
        .query_opt(
            "SELECT visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
            &[&workspace.as_str(), &epoch],
        )
        .await
        .map_err(storage)?
        .map_or(0, |r| r.get(0)))
}
async fn same_visibility(
    db: &crate::PgSession,
    workspace: &WorkspaceId,
    epoch: &str,
    before: i64,
) -> Result<(), Error> {
    let current = db
        .query_opt(
            "SELECT visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
            &[&workspace.as_str(), &epoch],
        )
        .await
        .map_err(storage)?
        .map_or(0, |r| r.get::<_, i64>(0));
    if before != current {
        return Err(Error::StalePreview);
    }
    Ok(())
}
impl PgObservationStore {
    pub(super) fn api_equivalent_value(
        &self,
        reader: &ObservationReaderContext,
        q: &ObservationValueQueryV2,
        reference: &ApiEquivalentPriceV1,
        prices: &[ApiEquivalentPriceV1],
        now: i64,
    ) -> Result<ApiEquivalentValueReportV1, Error> {
        reader.check(now, false, false)?;
        if reader.allowed_runs().is_some() {
            return Err(Error::Unauthorized);
        }
        if q.from_ms < 0
            || q.from_ms >= q.to_ms
            || q.to_ms > now
            || [&q.session_id, &q.plan_id, &q.currency]
                .into_iter()
                .flatten()
                .any(|v| !identifier(v))
        {
            return Err(Error::InvalidQuery);
        }
        let currency = q.currency.as_deref().ok_or(Error::InvalidQuery)?;
        prices_valid(reader, currency, reference, prices)?;
        let reader = reader
            .clone()
            .with_query_deadline(read_deadline(reader).ok_or(Error::ReadTimeout)?);
        let q = q.clone();
        let reference = reference.clone();
        let prices = prices.to_vec();
        let epoch = self.epoch.clone();
        let retained = now
            .saturating_sub(hiroute_observation::managed_text::RETENTION_MS)
            .saturating_add(1);
        self.bridge
            .run(read_deadline(&reader), move |pool| async move {
                let mut db = pool.get().await.map_err(storage)?;
                let tx = db
                    .build_transaction()
                    .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                    .read_only(true)
                    .start()
                    .await
                    .map_err(storage)?;
                let before = visibility(&tx, reader.workspace(), &epoch).await?;
                let requests =
                    selected(&tx, &reader, &epoch, &q, q.from_ms.max(retained), now).await?;
                let ids = requests.iter().map(|r| r.id.clone()).collect::<Vec<_>>();
                let accepted = accepted(&tx, reader.workspace(), &epoch, &ids).await?;
                let mut accumulator = ApiComparisonAccumulator::new(
                    &prices,
                    Some(&reference),
                    q.currency.as_deref().ok_or(Error::InvalidQuery)?,
                );
                for request in &requests {
                    reader.check(now, false, false)?;
                    add(
                        &mut accumulator,
                        request,
                        accepted.get(&request.id).copied().flatten(),
                    )
                    .map_err(|_| Error::InvalidQuery)?;
                }
                let comparison = accumulator.finish();
                tx.commit().await.map_err(storage)?;
                same_visibility(&db, reader.workspace(), &epoch, before).await?;
                reader.check(now, false, false)?;
                Ok(comparison_report(
                    &q, &reference, &prices, now, retained, comparison,
                ))
            })
    }
    pub(super) fn trust_cost(
        &self,
        reader: &ObservationReaderContext,
        scope: &TrustCostScopeV1,
        reference: &ApiEquivalentPriceV1,
        prices: &[ApiEquivalentPriceV1],
        now: i64,
    ) -> Result<ApiEquivalentValueReportV1, Error> {
        reader.check(now, false, false)?;
        if reader.allowed_runs().is_some() {
            return Err(Error::Unauthorized);
        }
        if !identifier(&scope.plan_id)
            || !identifier(&scope.currency)
            || scope.branch_id.as_ref().is_some_and(|v| !identifier(v))
            || scope.revision == Some(0)
            || scope.from_ms < 0
            || scope.from_ms >= scope.to_ms
            || scope.to_ms > now.saturating_add(1)
        {
            return Err(Error::InvalidQuery);
        }
        prices_valid(reader, &scope.currency, reference, prices)?;
        let reader = reader
            .clone()
            .with_query_deadline(read_deadline(reader).ok_or(Error::ReadTimeout)?);
        let scope = scope.clone();
        let reference = reference.clone();
        let prices = prices.to_vec();
        let epoch = self.epoch.clone();
        let retained = now
            .saturating_sub(hiroute_observation::managed_text::RETENTION_MS)
            .saturating_add(1);
        self.bridge.run(read_deadline(&reader),move|pool|async move{
            let mut db=pool.get().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;let before=visibility(&tx,reader.workspace(),&epoch).await?;
            let q=ObservationValueQueryV2{from_ms:scope.from_ms,to_ms:scope.to_ms,session_id:None,plan_id:Some(scope.plan_id.clone()),currency:Some(scope.currency.clone())};let requests=selected(&tx,&reader,&epoch,&q,scope.from_ms.max(retained),now).await?;let ids=requests.iter().map(|r|r.id.clone()).collect::<Vec<_>>();let accepted=accepted(&tx,reader.workspace(),&epoch,&ids).await?;
            let memberships=memberships(&tx,&reader,&epoch,&requests).await?;
            let segments=memberships.values().filter_map(|m|m.segment_id.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>();
            let stages=stage_identities(&tx,&reader,&epoch,&scope.plan_id,&segments,now).await?;
            let mut accumulator=ApiComparisonAccumulator::new(&prices,Some(&reference),&scope.currency);let mut gaps=0u64;let mut purpose_probes=0usize;let mut purpose_bytes=1024*1024usize;
            for request in &requests{reader.check(now,false,false)?;if request.traffic!="normal"{continue}
                let membership=memberships.get(&request.id);let conflict=membership.is_some_and(|m|m.membership_conflict);let first=membership.and_then(|m|m.segment_id.as_ref()).and_then(|id|stages.get(id));
                let outside=!conflict&&first.is_some_and(|stage|{scope.revision.is_some_and(|v|v!=stage.revision)||scope.branch_id.as_ref().is_some_and(|v|v!=&stage.branch)||stage.group.is_some_and(|v|v!=scope.group)});if outside{continue}
                let matched=!conflict&&first.is_some_and(|stage|stage.group==Some(scope.group));
                if !matched{
                    let mut auxiliary=false;
                    if membership.and_then(|m|m.segment_id.as_ref()).is_none()&&!conflict&&!request.content_deleted&&purpose_probes<128{let routes=request.quality.iter().filter(|f|matches!(f.fact,ExecutionFactV1::RouteDecision(_))).collect::<Vec<_>>();if routes.len()==1{purpose_probes+=1;let envelope=routes[0];let bytes=encode(envelope)?.len();if bytes<=65536&&bytes<=purpose_bytes{purpose_bytes-=bytes;auxiliary=envelope.correlation.workspace_id==*reader.workspace()&&envelope.correlation.conversation_id.as_str()==request.session&&envelope.correlation.request_id.as_str()==request.id&&envelope.validate_persisted_contract().is_ok()&&matches!(&envelope.fact,ExecutionFactV1::RouteDecision(route) if route.native_auxiliary);}}}
                    if auxiliary{continue}
                    if membership.and_then(|m|m.segment_id.as_ref()).is_none()&&request.updated>now.saturating_sub(5*60*1000){return Err(Error::Unavailable)}gaps=gaps.checked_add(1).ok_or(Error::Unavailable)?;continue
                }
                add(&mut accumulator,request,accepted.get(&request.id).copied().flatten())?;
            }
            let mut comparison:ProjectedComparison=accumulator.finish();comparison.total=comparison.total.checked_add(gaps).ok_or(Error::Unavailable)?;comparison.excluded=comparison.excluded.checked_add(gaps).ok_or(Error::Unavailable)?;if gaps!=0{comparison.routed_full=None;comparison.reference_bounds=None;}
            tx.commit().await.map_err(storage)?;same_visibility(&db,reader.workspace(),&epoch,before).await?;reader.check(now,false,false)?;
            let mut report=comparison_report(&q,&reference,&prices,now,retained,comparison);report.disclosure.push_str(" Trial scope conservatively includes unresolved normal requests in the Plan/time window without assigning a revision or execution group. Excluded stage-identity gaps are included in the missing count and prevent full coverage and a full-scope difference.");Ok(report)
        })
    }
}
