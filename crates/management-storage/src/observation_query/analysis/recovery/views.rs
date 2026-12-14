//! Source-epoch view rows joined to current-epoch retained membership.
use super::*;
use crate::observation_query::{recovery::ListParameters, storage};
use deadpool_postgres::Transaction;
use hiroute_domain::*;

pub(crate) async fn conversations(
    tx: &Transaction<'_>,
    scope: &super::super::scope::Scope,
    q: &ObservationAnalysisQueryV1,
) -> Result<Vec<AnalysisConversationV1>, Error> {
    let (prefix, requests, predicate) = request_population(
        tx,
        scope,
        scope.range.effective_from_ms,
        scope.range.effective_to_ms,
        ListParameters {
            epochs: "$12",
            from: "$4",
            to: "$5",
            watermark: "$6",
        },
    )
    .await?;
    let sql = format!(
        "{} {} selected AS (SELECT m.anchor_id,min(r.started_at_ms) AS first_ms,max(r.started_at_ms) AS last_ms,count(*) AS requests,count(DISTINCT m.session_id) AS members,bool_or(m.gap IS NOT NULL) AS partial FROM {} r JOIN observation_query_legacy_session se ON se.workspace=r.workspace AND se.control_epoch=r.control_epoch AND se.session_id=r.session_id JOIN analysis_members m ON m.workspace=r.workspace AND m.control_epoch=$2 AND m.scope_id=$3 AND m.source_epoch=r.control_epoch AND m.session_id=r.session_id WHERE r.workspace=$1 AND {} AND r.started_at_ms>=$4 AND r.started_at_ms<$5 AND r.id<=$6 AND ($7::text IS NULL OR r.plan_id=$7) AND ($8::text IS NULL OR se.agent_id=$8) AND ($9::text IS NULL OR r.request_id=$9) AND ($10::text IS NULL OR m.anchor_id=$10 OR m.anchor_id=(SELECT sibling.anchor_id FROM analysis_members sibling WHERE sibling.session_id=$10)) AND ($11::text IS NULL OR r.request_id=$11) GROUP BY m.anchor_id) SELECT * FROM selected ORDER BY last_ms DESC,anchor_id",
        prefix,
        member_prefix(),
        requests,
        predicate
    );
    let epochs = epochs(scope);
    let rows = tx
        .query(
            &sql,
            &[
                &scope.workspace,
                &scope.epoch,
                &scope.id,
                &scope.range.effective_from_ms,
                &scope.range.effective_to_ms,
                &scope.source_watermark,
                &scope.plan,
                &scope.agent,
                &scope.initial_request,
                &q.session_id,
                &q.request_id,
                &epochs,
            ],
        )
        .await
        .map_err(storage)?;
    rows.into_iter()
        .map(|row| {
            Ok(AnalysisConversationV1 {
                analysis_session_id: row.get(0),
                members: Vec::new(),
                member_count: u64::try_from(row.get::<_, i64>(4)).map_err(storage)?,
                members_partial: false,
                first_at_ms: row.get(1),
                last_at_ms: row.get(2),
                request_count: u64::try_from(row.get::<_, i64>(3)).map_err(storage)?,
                lineage_partial: row.get(5),
            })
        })
        .collect()
}

pub(crate) async fn group_members(
    tx: &Transaction<'_>,
    scope: &super::super::scope::Scope,
    q: &ObservationAnalysisQueryV1,
    groups: &mut [AnalysisConversationV1],
) -> Result<(), Error> {
    let (prefix, requests, predicate) = request_population(
        tx,
        scope,
        scope.range.effective_from_ms,
        scope.range.effective_to_ms,
        ListParameters {
            epochs: "$13",
            from: "$5",
            to: "$6",
            watermark: "$7",
        },
    )
    .await?;
    let sql = format!(
        "{} {} selected AS (SELECT m.session_id,m.predecessor,m.gap FROM analysis_members m WHERE m.workspace=$1 AND m.control_epoch=$2 AND m.scope_id=$3 AND m.anchor_id=$4 AND EXISTS(SELECT 1 FROM {} r JOIN observation_query_legacy_session se ON se.workspace=r.workspace AND se.control_epoch=r.control_epoch AND se.session_id=r.session_id WHERE r.workspace=m.workspace AND r.control_epoch=m.source_epoch AND r.session_id=m.session_id AND {} AND r.started_at_ms>=$5 AND r.started_at_ms<$6 AND r.id<=$7 AND ($8::text IS NULL OR r.plan_id=$8) AND ($9::text IS NULL OR se.agent_id=$9) AND ($10::text IS NULL OR r.request_id=$10) AND ($11::text IS NULL OR r.request_id=$11)) ORDER BY m.source_epoch,m.session_id LIMIT $12) SELECT * FROM selected",
        prefix,
        member_prefix(),
        requests,
        predicate
    );
    let epochs = epochs(scope);
    let mut remaining = 512usize;
    for group in groups {
        let limit = remaining.min(usize::try_from(group.member_count).map_err(storage)?);
        let rows = tx
            .query(
                &sql,
                &[
                    &scope.workspace,
                    &scope.epoch,
                    &scope.id,
                    &group.analysis_session_id,
                    &scope.range.effective_from_ms,
                    &scope.range.effective_to_ms,
                    &scope.source_watermark,
                    &scope.plan,
                    &scope.agent,
                    &scope.initial_request,
                    &q.request_id,
                    &(limit as i64),
                    &epochs,
                ],
            )
            .await
            .map_err(storage)?;
        group.members = rows
            .into_iter()
            .map(|row| AnalysisMemberV1 {
                session_id: row.get(0),
                predecessor_session_id: row.get(1),
                gap_before: row.get(2),
            })
            .collect();
        remaining -= group.members.len();
        group.members_partial = (group.members.len() as u64) < group.member_count;
    }
    Ok(())
}

pub(crate) async fn transitions(
    tx: &Transaction<'_>,
    scope: &super::super::scope::Scope,
    numeric: Vec<super::super::numeric::AnalysisNumericRow>,
) -> Result<Vec<AnalysisTransitionV1>, Error> {
    let mut partitions = std::collections::BTreeMap::<String, Vec<_>>::new();
    for row in numeric {
        if row.source_epoch.is_empty() {
            return Err(Error::Corrupt);
        }
        partitions
            .entry(row.source_epoch.clone())
            .or_default()
            .push(row);
    }
    let mut result = Vec::new();
    for rows in partitions.into_values() {
        let rows = super::super::views::rows(tx, scope, rows).await?;
        result.extend(hiroute_observation::query_v2::project_analysis_transitions(
            &rows,
        ));
    }
    result.sort_by(|a, b| {
        a.at_ms
            .cmp(&b.at_ms)
            .then_with(|| a.request_id.cmp(&b.request_id))
    });
    Ok(result)
}
