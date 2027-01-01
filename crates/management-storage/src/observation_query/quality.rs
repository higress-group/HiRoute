//! Stage evidence is replayed from authorized committed facts, never reclassified.
use super::*;
use hiroute_domain::*;
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Stage {
    pub(super) sample: PlanQualitySample,
    pub(super) history: Option<HistoryMembershipV1>,
    pub(super) assessed_history: Option<HistoryMembershipV1>,
    pub(super) original_assessment_partial: bool,
    assessment_order: Option<(u64, u64, u64)>,
    last_sequence: u64,
}
impl Stage {
    fn reliable(&self) -> Option<f64> {
        self.sample
            .assessment
            .as_ref()
            .filter(|v| !v.partial)
            .map(|v| v.score)
    }
    fn identity(&self) -> PlanQualityExecutionIdentity {
        let s = &self.sample;
        PlanQualityExecutionIdentity {
            group: s.branch_execution.as_ref().map(|v| v.group),
            candidate_index: s.branch_execution.as_ref().map(|v| v.candidate_index),
            plan_revision: s.plan_revision,
            selected_branch_id: s
                .executed_branch_id
                .is_none()
                .then(|| s.selected_branch_id.clone()),
            executed_branch_id: s.executed_branch_id.clone(),
            model_configuration_id: s.model_configuration_id.clone(),
            profile_digest: s.profile_digest.clone(),
            attribution: s.attribution,
        }
    }
}
fn time(v: u64) -> Result<i64, Error> {
    i64::try_from(v).map_err(|_| Error::Corrupt)
}
pub(super) fn merge_history(
    old: &mut Option<HistoryMembershipV1>,
    next: &HistoryMembershipV1,
) -> Result<(), Error> {
    next.validate().map_err(|_| Error::Corrupt)?;
    let Some(previous) = old else {
        *old = Some(next.clone());
        return Ok(());
    };
    if previous.branch_id != next.branch_id {
        return Err(Error::Corrupt);
    }
    if previous.revision > next.revision {
        return Ok(());
    }
    let mut result = next.clone();
    result.source_unverified |= previous.source_unverified;
    result.association_unverified |= previous.association_unverified;
    result.capture_partial |= previous.capture_partial;
    result.clipped |= previous.clipped;
    let mut bytes = 2 + result
        .request_ids
        .iter()
        .map(|v| history_request_id_bytes(v))
        .sum::<usize>();
    let mut ids = result.request_ids.iter().cloned().collect::<BTreeSet<_>>();
    for id in &previous.request_ids {
        if ids.contains(id) {
            continue;
        }
        let cost = history_request_id_bytes(id);
        if bytes + cost <= MAX_HISTORY_MEMBERSHIP_BYTES {
            ids.insert(id.clone());
            result.request_ids.push(id.clone());
            bytes += cost;
        } else {
            result.clipped = true;
        }
    }
    *old = Some(result);
    Ok(())
}
fn stages(
    facts: &[ExecutionFactEnvelopeV1],
    reader: &ObservationReaderContext,
    now: i64,
) -> Result<BTreeMap<String, Stage>, Error> {
    let mut stages: BTreeMap<String, Stage> = BTreeMap::new();
    // Executions establish immutable stage identity before assessment-only envelopes.
    for envelope in facts {
        reader.check(now, false, false)?;
        let ExecutionFactV1::AgentTurnFinished {
            history_membership,
            branch_execution,
            agent_turn_id,
            segment_id,
            ordinal,
            plan_id,
            plan_revision,
            selected_branch_id,
            executed_branch_id,
            model_configuration_id,
            profile_digest,
            attribution,
            started_at_ms,
            finished_at_ms,
            history_partial,
            first_request_id,
            last_request_id,
            ..
        } = &envelope.fact
        else {
            continue;
        };
        let sample = PlanQualitySample {
            selection: None,
            branch_execution: branch_execution.clone(),
            upgrade: None,
            segment_id: segment_id.clone(),
            session_id: envelope.correlation.conversation_id.to_string(),
            plan_id: plan_id.as_str().to_owned(),
            plan_revision: *plan_revision,
            selected_branch_id: selected_branch_id.clone(),
            executed_branch_id: executed_branch_id.clone(),
            model_configuration_id: model_configuration_id.clone(),
            profile_digest: profile_digest.as_ref().map(|v| v.as_str().to_owned()),
            native_model: None,
            reasoning_profile_id: None,
            attribution: *attribution,
            first_turn_id: agent_turn_id.clone(),
            first_turn_ordinal: *ordinal,
            last_observed_turn_id: agent_turn_id.clone(),
            last_observed_turn_ordinal: *ordinal,
            first_at_ms: time(*started_at_ms)?,
            last_at_ms: time(*finished_at_ms)?,
            history_partial: *history_partial,
            first_request_id: first_request_id.as_ref().map(ToString::to_string),
            last_request_id: last_request_id.as_ref().map(ToString::to_string),
            execution_evidence_available: false,
            task_id: None,
            run_id: None,
            assessment: None,
        };
        let stage = stages.entry(segment_id.clone()).or_insert_with(|| Stage {
            sample: sample.clone(),
            history: None,
            assessed_history: None,
            assessment_order: None,
            original_assessment_partial: false,
            last_sequence: envelope.sequence,
        });
        let old = &mut stage.sample;
        if old.session_id != sample.session_id
            || old.plan_id != sample.plan_id
            || old.plan_revision != sample.plan_revision
            || old.selected_branch_id != sample.selected_branch_id
            || old.executed_branch_id != sample.executed_branch_id
            || old.model_configuration_id != sample.model_configuration_id
            || old.profile_digest != sample.profile_digest
            || old.attribution != sample.attribution
            || old
                .branch_execution
                .as_ref()
                .zip(sample.branch_execution.as_ref())
                .is_some_and(|(a, b)| a != b)
            || (old.first_turn_ordinal == *ordinal && old.first_turn_id != *agent_turn_id)
            || (old.last_observed_turn_ordinal == *ordinal
                && old.last_observed_turn_id != *agent_turn_id)
        {
            return Err(Error::Corrupt);
        }
        if *ordinal < old.first_turn_ordinal {
            old.first_turn_id = agent_turn_id.clone();
            old.first_turn_ordinal = *ordinal;
            old.first_request_id = sample.first_request_id;
        }
        old.first_at_ms = old.first_at_ms.min(sample.first_at_ms);
        if (*ordinal, envelope.sequence) > (old.last_observed_turn_ordinal, stage.last_sequence) {
            old.last_observed_turn_id = agent_turn_id.clone();
            old.last_observed_turn_ordinal = *ordinal;
            old.last_request_id = sample.last_request_id;
            stage.last_sequence = envelope.sequence;
        }
        old.last_at_ms = old.last_at_ms.max(sample.last_at_ms);
        old.history_partial |= *history_partial;
        if old.branch_execution.is_none() {
            old.branch_execution = branch_execution.clone();
        }
        if let Some(history) = history_membership {
            merge_history(&mut stage.history, history)?;
        }
    }
    for envelope in facts {
        reader.check(now, false, false)?;
        if let Some(a) = envelope.fact.assessment_record() {
            let Some(stage) = stages.get_mut(a.segment_id) else {
                continue;
            };
            if stage.sample.session_id != envelope.correlation.conversation_id.as_str()
                || stage.sample.plan_id != a.plan_id.as_str()
                || stage.sample.plan_revision != a.plan_revision
                || stage.sample.model_configuration_id.as_deref() != a.model_configuration_id
                || stage.sample.profile_digest.as_deref() != a.profile_digest.map(|v| v.as_str())
                || (a.stage_scope.is_some()
                    && stage.sample.attribution != AgentTurnAttributionV1::Mixed)
            {
                return Err(Error::Corrupt);
            }
            let order = (
                a.target_through_ordinal,
                a.assessed_at_ms,
                envelope.sequence,
            );
            if stage.assessment_order.is_none_or(|old| order > old) {
                stage.assessment_order = Some(order);
                stage.original_assessment_partial = a.partial;
                stage.assessed_history = a.history_membership.cloned();
                stage.sample.assessment = Some(PlanQualityAssessment {
                    event_id: envelope.event_id.to_string(),
                    trigger_request_id: a.trigger_request_id.to_string(),
                    assessed_at_ms: time(a.assessed_at_ms)?,
                    target_from_turn_id: a.target_from_turn_id.to_string(),
                    target_through_turn_id: a.target_through_turn_id.to_string(),
                    target_from_ordinal: a.target_from_ordinal,
                    target_through_ordinal: a.target_through_ordinal,
                    score: a.score,
                    partial: a.partial,
                    reason: a.reason.map(ToString::to_string),
                    evidence_available: false,
                });
            }
        }
        if let ExecutionFactV1::RouteDecision(decision) = &envelope.fact
            && let Some(upgrade) = decision
                .complexity
                .as_ref()
                .and_then(|v| v.competence_trigger.as_ref())
            && let Some(stage) = stages.get_mut(&upgrade.segment_id)
            && stage.sample.upgrade.is_none()
        {
            stage.sample.upgrade = Some(PlanQualityUpgrade {
                decision: upgrade.clone(),
                trigger_request_id: envelope.correlation.request_id.to_string(),
            });
        }
    }
    for stage in stages.values_mut() {
        let covered = stage.history.as_ref().is_none_or(|h| {
            !h.clipped
                && !h.capture_partial
                && stage.assessed_history.as_ref().is_none_or(|a| {
                    let assessed: BTreeSet<&str> =
                        a.request_ids.iter().map(String::as_str).collect();
                    h.request_ids
                        .iter()
                        .all(|id| assessed.contains(id.as_str()))
                })
        });
        if let Some(a) = &mut stage.sample.assessment {
            a.partial |= !covered;
        }
    }
    Ok(stages)
}
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    binding: String,
    generation: i64,
    visibility: i64,
    last_at: i64,
    last_segment: String,
}
fn identifier(s: &str) -> bool {
    !s.is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
}
fn validate(q: &PlanQualitySamplesQuery) -> Result<(), Error> {
    let execution_invalid = q.execution.as_ref().is_some_and(|e| {
        e.plan_revision == 0
            || i64::try_from(e.plan_revision).is_err()
            || e.executed_branch_id.is_some() == e.selected_branch_id.is_some()
            || [
                &e.selected_branch_id,
                &e.executed_branch_id,
                &e.model_configuration_id,
                &e.profile_digest,
            ]
            .into_iter()
            .flatten()
            .any(|v| !identifier(v))
            || q.plan_revision.is_some_and(|v| v != e.plan_revision)
    });
    let trust_invalid = q.trust_row.as_ref().is_some_and(|r| {
        !identifier(&r.branch_id)
            || [
                &r.model_configuration_id,
                &r.reasoning_profile_id,
                &r.executor,
            ]
            .into_iter()
            .flatten()
            .any(|v| !identifier(v))
    });
    if execution_invalid
        || trust_invalid
        || q.plan_id.is_none() && q.session_id.is_none()
        || q.limit == 0
        || q.limit > 200
        || q.segment_ids.len() > 200
        || q.segment_ids.iter().any(|v| !identifier(v))
        || [
            &q.plan_id,
            &q.session_id,
            &q.segment_id,
            &q.model_configuration_id,
            &q.executor,
        ]
        .into_iter()
        .flatten()
        .any(|v| !identifier(v))
        || q.plan_revision
            .is_some_and(|v| v == 0 || i64::try_from(v).is_err())
        || q.unrated_only
            && (q.score_gt.is_some() || q.score_lt.is_some() || q.competence.is_some())
        || q.from_ms.is_some_and(|v| v < 0)
        || q.to_ms.is_some_and(|v| v < 0)
        || q.from_ms.zip(q.to_ms).is_some_and(|(a, b)| a >= b)
        || [q.score_gt, q.score_lt]
            .into_iter()
            .flatten()
            .any(|v| !v.is_finite() || !(0.0..=1.0).contains(&v))
        || q.score_gt.zip(q.score_lt).is_some_and(|(a, b)| a >= b)
    {
        return Err(Error::InvalidQuery);
    }
    Ok(())
}
fn detail(stage: &Stage, q: &PlanQualitySamplesQuery, executor: Option<&str>) -> bool {
    let s = &stage.sample;
    let score = stage.reliable();
    if q.segment_id.as_ref().is_some_and(|v| v != &s.segment_id)
        || q.model_configuration_id
            .as_ref()
            .is_some_and(|v| Some(v) != s.model_configuration_id.as_ref())
        || q.execution_group
            .is_some_and(|v| Some(v) != s.branch_execution.as_ref().map(|e| e.group))
        || q.selection_reason
            .is_some_and(|v| Some(v) != s.selection.as_ref().map(|d| d.selection_reason))
        || !q.segment_ids.is_empty() && !q.segment_ids.contains(&s.segment_id)
        || q.executor.as_deref().is_some_and(|v| Some(v) != executor)
        || q.unrated_only && score.is_some()
        || q.score_gt
            .is_some_and(|v| score.is_none_or(|score| score <= v))
        || q.score_lt
            .is_some_and(|v| score.is_none_or(|score| score >= v))
        || q.execution.as_ref().is_some_and(|v| v != &stage.identity())
    {
        return false;
    }
    if let Some(filter) = q.competence {
        let Some((score, floor)) = score.zip(
            s.branch_execution
                .as_ref()
                .and_then(|v| v.policy.floor_millis)
                .map(|v| f64::from(v) / 1000.0),
        ) else {
            return false;
        };
        if (filter == PlanCompetenceFilter::BelowFloor) != (score < floor) {
            return false;
        }
    }
    if let Some(row) = &q.trust_row
        && (s
            .executed_branch_id
            .as_ref()
            .unwrap_or(&s.selected_branch_id)
            != &row.branch_id
            || s.branch_execution.as_ref().map(|e| e.group) != row.group
            || s.model_configuration_id != row.model_configuration_id
            || s.reasoning_profile_id != row.reasoning_profile_id
            || s.attribution != row.attribution
            || row.group_by_executor && executor != row.executor.as_deref())
    {
        return false;
    }
    true
}
fn summary(stages: &[&Stage], available: Vec<u64>) -> Result<PlanQualitySummary, Error> {
    type Group = (
        PlanQualityModelSummary,
        f64,
        u64,
        BTreeSet<String>,
        BTreeSet<String>,
    );
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    let mut sessions = BTreeSet::new();
    for stage in stages {
        let s = &stage.sample;
        sessions.insert(s.session_id.clone());
        let identity = stage.identity();
        let key = encode(&identity)?;
        let (model, sum, count, names, profiles) = groups.entry(key).or_insert_with(|| {
            (
                PlanQualityModelSummary {
                    branch_policy: s.branch_execution.as_ref().map(|v| v.policy.clone()),
                    execution: identity,
                    native_model: s.native_model.clone(),
                    reasoning_profile_id: s.reasoning_profile_id.clone(),
                    scored_stage_count: 0,
                    unrated_stage_count: 0,
                    average_score: None,
                },
                0.0,
                0,
                BTreeSet::new(),
                BTreeSet::new(),
            )
        });
        if let Some(name) = &s.native_model {
            names.insert(name.clone());
        }
        if let Some(profile) = &s.reasoning_profile_id {
            profiles.insert(profile.clone());
        }
        if let Some(score) = stage.reliable() {
            model.scored_stage_count += 1;
            if s.attribution == AgentTurnAttributionV1::Single {
                *sum += score;
                *count += 1;
            }
        } else {
            model.unrated_stage_count += 1;
        }
    }
    if groups.len() > 1000 {
        return Err(Error::Unavailable);
    }
    let mut models = groups
        .into_values()
        .map(|(mut model, sum, count, names, profiles)| {
            model.native_model = if names.len() == 1 {
                names.into_iter().next()
            } else {
                None
            };
            model.reasoning_profile_id = if profiles.len() == 1 {
                profiles.into_iter().next()
            } else {
                None
            };
            model.average_score = (count > 0).then(|| sum / count as f64);
            model
        })
        .collect::<Vec<_>>();
    models.sort_by(|a, b| {
        b.execution
            .plan_revision
            .cmp(&a.execution.plan_revision)
            .then_with(|| {
                a.execution
                    .executed_branch_id
                    .cmp(&b.execution.executed_branch_id)
            })
            .then_with(|| {
                a.execution
                    .model_configuration_id
                    .cmp(&b.execution.model_configuration_id)
            })
            .then_with(|| a.execution.profile_digest.cmp(&b.execution.profile_digest))
            .then_with(|| {
                encode(&a.execution)
                    .unwrap_or_default()
                    .cmp(&encode(&b.execution).unwrap_or_default())
            })
    });
    Ok(PlanQualitySummary {
        scored_stage_count: models.iter().map(|v| v.scored_stage_count).sum(),
        unrated_stage_count: models.iter().map(|v| v.unrated_stage_count).sum(),
        session_count: sessions.len() as u64,
        models,
        available_revisions: available,
    })
}
/// Shared stage population read; the caller owns snapshot, authorization and deadline.
pub(super) async fn load(
    tx: &deadpool_postgres::Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    q: &PlanQualitySamplesQuery,
    now: i64,
) -> Result<(BTreeMap<String, Stage>, BTreeMap<String, String>), Error> {
    let runs = reader
        .allowed_runs()
        .map(|v| v.iter().cloned().collect::<Vec<_>>());
    // Authorize the immutable stage owner first, including roots with no quality payload.
    let owners=tx.query("SELECT o.segment_id,o.first_request_id FROM observation_query_quality_owner o LEFT JOIN observation_query_relation l ON l.workspace=o.workspace AND l.control_epoch=o.control_epoch AND l.request_id=o.first_request_id WHERE o.workspace=$1 AND o.control_epoch=$2 AND ($3::text IS NULL OR o.plan_id=$3) AND ($4::text IS NULL OR o.session_id=$4) AND ($5::text[] IS NULL OR (NOT l.conflicted AND l.run_id=ANY($5))) AND ($6::text IS NULL OR o.segment_id=$6) AND ($7::text[] IS NULL OR o.segment_id=ANY($7)) ORDER BY o.segment_id",&[&reader.workspace().as_str(),&epoch,&q.plan_id,&q.session_id,&runs,&q.segment_id,&(!q.segment_ids.is_empty()).then(||q.segment_ids.clone())]).await.map_err(storage)?;
    let roots = owners
        .iter()
        .filter_map(|r| r.get::<_, Option<String>>(1))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let authorized = owners
        .into_iter()
        .map(|r| r.get::<_, String>(0))
        .collect::<BTreeSet<_>>();
    let authorized_ids = authorized.iter().cloned().collect::<Vec<_>>();
    // Keep serialized histories as JSON text; rebuilding large nested JSONB
    // aggregates can exhaust the statement budget for a valid selected stage.
    let rows=tx.query("SELECT COALESCE((SELECT json_agg(f) FROM json_array_elements(r.quality::json) f WHERE f->'fact'->>'segment_id'=ANY($3::text[]) OR f->'fact'->>'kind' IN ('route_decision','candidate_decision')),'[]'::json)::text,r.request_id,r.session_id FROM observation_query_request r JOIN (SELECT DISTINCT request_id FROM observation_query_quality_member WHERE workspace=$1 AND control_epoch=$2 AND segment_id=ANY($3::text[]) UNION SELECT unnest($4::text[])) m USING(request_id) WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.quality IS NOT NULL ORDER BY r.id",&[&reader.workspace().as_str(),&epoch,&authorized_ids,&roots]).await.map_err(storage)?;
    let mut facts = Vec::new();
    for row in rows {
        let items: Vec<ExecutionFactEnvelopeV1> =
            decode(&row.try_get::<_, String>(0).map_err(storage)?)?;
        for fact in items {
            reader.check(now, false, false)?;
            fact.validate().map_err(|_| Error::Corrupt)?;
            if fact.correlation.workspace_id != *reader.workspace()
                || fact.correlation.request_id.as_str() != row.get::<_, String>(1)
                || fact.correlation.conversation_id.as_str() != row.get::<_, String>(2)
            {
                return Err(Error::Corrupt);
            }
            facts.push(fact);
        }
    }
    // Request row IDs do not carry the source stream's causal sequence.
    super::delivery::order(tx, reader.workspace().as_str(), epoch, &mut facts, false).await?;
    let mut stages = stages(&facts, reader, now)?;
    stages.retain(|id, _| authorized.contains(id));
    let ids = stages
        .values()
        .flat_map(|s| {
            [
                s.sample.first_request_id.clone(),
                s.sample.last_request_id.clone(),
                s.sample
                    .assessment
                    .as_ref()
                    .map(|a| a.trigger_request_id.clone()),
            ]
        })
        .flatten()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let rows=tx.query("SELECT r.request_id,r.session_id,r.native_model,r.agent_id,l.body,l.conflicted FROM observation_query_request r LEFT JOIN observation_query_relation l USING(workspace,control_epoch,request_id) WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=ANY($3::text[])",&[&reader.workspace().as_str(),&epoch,&ids]).await.map_err(storage)?;
    let mut requests = BTreeMap::new();
    for row in rows {
        let id: String = row.get(0);
        let link = if row.get::<_, Option<bool>>(5) == Some(false) {
            row.get::<_, Option<String>>(4)
                .map(|s| decode::<RunObservationLink>(&s))
                .transpose()?
        } else {
            None
        };
        requests.insert(
            id,
            (
                row.get::<_, String>(1),
                row.get::<_, Option<String>>(2),
                row.get::<_, String>(3),
                link,
            ),
        );
    }
    let deleted=tx.query("SELECT request_id,content_only FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3::text[])",&[&reader.workspace().as_str(),&epoch,&ids]).await.map_err(storage)?;
    let tombstones = deleted
        .into_iter()
        .map(|r| (r.get::<_, String>(0), r.get::<_, bool>(1)))
        .collect::<BTreeMap<_, _>>();
    stages.retain(|_, stage| {
        stage
            .sample
            .last_request_id
            .as_ref()
            .is_none_or(|id| requests.contains_key(id) || tombstones.get(id) != Some(&false))
    });
    let content_deleted = tombstones
        .into_iter()
        .filter_map(|(id, content_only)| content_only.then_some(id))
        .collect::<BTreeSet<_>>();
    let mut executors = BTreeMap::new();
    let mut request_facts: BTreeMap<&str, Vec<&ExecutionFactEnvelopeV1>> = BTreeMap::new();
    for e in &facts {
        request_facts
            .entry(e.correlation.request_id.as_str())
            .or_default()
            .push(e);
    }

    for stage in stages.values_mut() {
        reader.check(now, false, false)?;
        let s = &mut stage.sample;
        let first = s.first_request_id.as_ref().and_then(|id| requests.get(id));
        let last = s.last_request_id.as_ref().and_then(|id| requests.get(id));
        s.execution_evidence_available =
            first.is_some_and(|v| v.0 == s.session_id) && last.is_some_and(|v| v.0 == s.session_id);
        s.native_model = last
            .and_then(|v| v.1.clone())
            .or_else(|| first.and_then(|v| v.1.clone()));
        if let Some((_, _, agent, link)) = first {
            if let Some(link) = link {
                s.task_id = Some(link.task_id.clone());
                s.run_id = Some(link.run_id.clone());
                executors.insert(s.segment_id.clone(), link.harness_id.clone());
            } else if !agent.is_empty() {
                executors.insert(s.segment_id.clone(), agent.clone());
            }
        }
        if let Some(a) = &mut s.assessment {
            let present = requests
                .get(&a.trigger_request_id)
                .is_some_and(|v| v.0 == s.session_id);
            a.evidence_available = present && !content_deleted.contains(&a.trigger_request_id);
            if !present {
                s.assessment = None;
            }
        }
        for e in [s.first_request_id.as_deref(), s.last_request_id.as_deref()]
            .into_iter()
            .flatten()
            .flat_map(|id| request_facts.get(id).into_iter().flatten())
        {
            let request = e.correlation.request_id.as_str();
            if s.first_request_id.as_deref() == Some(request)
                && let ExecutionFactV1::RouteDecision(d) = &e.fact
            {
                s.selection = d.complexity.clone();
            }
            if (s.first_request_id.as_deref() == Some(request)
                || s.last_request_id.as_deref() == Some(request))
                && let ExecutionFactV1::CandidateDecision(d) = &e.fact
                && s.model_configuration_id.as_deref() == Some(&d.model_configuration_id)
                && s.profile_digest.as_deref() == Some(d.profile_digest.as_str())
            {
                s.reasoning_profile_id = d.reasoning_profile_id.clone();
            }
        }
    }
    Ok((stages, executors))
}
impl PgObservationStore {
    pub(super) fn quality_samples(
        &self,
        reader: &ObservationReaderContext,
        q: &PlanQualitySamplesQuery,
        now: i64,
    ) -> Result<PlanQualitySamplesPage, Error> {
        reader.check(now, false, false)?;
        validate(q)?;
        let retained = now
            .saturating_sub(hiroute_observation::managed_text::RETENTION_MS)
            .saturating_add(1)
            .max(0);
        let from = q.from_ms.unwrap_or(retained).max(retained);
        let to = q.to_ms.unwrap_or_else(|| now.saturating_add(1));
        if from >= to {
            return Err(Error::InvalidQuery);
        }
        let reader = reader
            .clone()
            .with_query_deadline(read_deadline(reader).ok_or(Error::ReadTimeout)?);
        let q = q.clone();
        let epoch = self.epoch.clone();
        let authority = self.authority.clone();
        self.bridge.run(read_deadline(&reader),move|pool|async move{
            let mut db=pool.get_fast().await.map_err(storage)?;let tx=db.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(storage)?;
            let generations=tx.query_opt("SELECT quality_revision,visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",&[&reader.workspace().as_str(),&epoch]).await.map_err(storage)?;let (generation,visibility)=generations.map_or((0,0),|r|(r.get::<_,i64>(0),r.get::<_,i64>(1)));
            let mut normalized=q.clone();normalized.cursor=None;let binding=CanonicalDigest::of(&(reader.binding()?,&epoch,normalized)).map_err(storage)?.to_string();
            let cursor=if let Some(c)=&q.cursor{let c:Cursor=decode_cursor(&authority,c)?;if c.binding!=binding||c.generation!=generation||c.visibility!=visibility{return Err(Error::StalePreview)}c}else{Cursor{binding,generation,visibility,last_at:i64::MAX,last_segment:String::new()}};
            let runs=reader.allowed_runs().map(|v|v.iter().cloned().collect::<Vec<_>>());
            let mut population_query=q.clone();population_query.segment_id=None;population_query.segment_ids.clear();
            let (stages,executors)=load(&tx,&reader,&epoch,&population_query,now).await?;
            let scoped=stages.values().filter(|s|s.sample.last_at_ms>=from&&s.sample.last_at_ms<to).collect::<Vec<_>>();
            let available=scoped.iter().map(|s|s.sample.plan_revision).collect::<BTreeSet<_>>().into_iter().rev().collect();let population=scoped.iter().copied().filter(|s|q.plan_revision.is_none_or(|v|v==s.sample.plan_revision)).collect::<Vec<_>>();let summary=summary(&population,available)?;
            let mut selected=population.into_iter().filter(|s|detail(s,&q,executors.get(&s.sample.segment_id).map(String::as_str))&&(s.sample.last_at_ms<cursor.last_at||(s.sample.last_at_ms==cursor.last_at&&s.sample.segment_id>cursor.last_segment))).collect::<Vec<_>>();selected.sort_by(|a,b|b.sample.last_at_ms.cmp(&a.sample.last_at_ms).then_with(||a.sample.segment_id.cmp(&b.sample.segment_id)));let more=selected.len()>usize::from(q.limit);selected.truncate(usize::from(q.limit));
            let next_cursor=if more{let last=selected.last().ok_or(Error::Corrupt)?;Some(encode_cursor(&authority,&Cursor{last_at:last.sample.last_at_ms,last_segment:last.sample.segment_id.clone(),..cursor})?)}else{None};
            let mut samples=selected.into_iter().map(|s|s.sample.clone()).collect::<Vec<_>>();if !q.include_routing_observations{for s in &mut samples{if let Some(selection)=&mut s.selection{selection.routing_observation=None;selection.decision_protocol=None;}}}
            let routing_observations=if q.include_routing_observations {
                let rows=tx.query("SELECT f.safe_fact FROM observation_query_fact f JOIN observation_query_request r USING(workspace,control_epoch,request_id) LEFT JOIN observation_query_relation l USING(workspace,control_epoch,request_id) CROSS JOIN LATERAL (SELECT f.safe_fact::jsonb AS j) x WHERE f.workspace=$1 AND f.control_epoch=$2 AND x.j->>'event_kind'='route_decision' AND COALESCE((x.j->>'occurred_at_ms')::bigint,r.started_at_ms)>=$3 AND COALESCE((x.j->>'occurred_at_ms')::bigint,r.started_at_ms)<$4 AND ($5::text IS NULL OR r.session_id=$5) AND ($6::text IS NULL OR COALESCE(x.j#>>'{routing_observation,plan_id}',x.j#>>'{routing_context,plan_id}')=$6 OR COALESCE(x.j#>>'{routing_observation,plan_id}',x.j#>>'{routing_context,plan_id}') IS NULL) AND ($7::bigint IS NULL OR COALESCE(x.j#>>'{routing_observation,plan_revision}',x.j#>>'{routing_context,plan_revision}')::bigint=$7 OR COALESCE(x.j#>>'{routing_observation,plan_revision}',x.j#>>'{routing_context,plan_revision}') IS NULL) AND ($8::text[] IS NULL OR (NOT l.conflicted AND l.run_id=ANY($8))) ORDER BY f.request_id,f.id LIMIT 10001",&[&reader.workspace().as_str(),&epoch,&from,&to,&q.session_id,&q.plan_id,&q.plan_revision.map(i64::try_from).transpose().map_err(storage)?,&runs]).await.map_err(storage)?;
                let mut safe=Vec::with_capacity(rows.len());for row in rows{reader.check(now,false,false)?;safe.push(decode::<ObservationSafeFactV2>(&row.try_get::<_,String>(0).map_err(storage)?)?);}
                Some(hiroute_observation::query_v2::summarize_projected_routing_observations(&safe,&q,from,to)?)
            }else{None};
            tx.commit().await.map_err(storage)?;
            let current=db.query_opt("SELECT quality_revision,visibility FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",&[&reader.workspace().as_str(),&epoch]).await.map_err(storage)?.map_or((0,0),|r|(r.get::<_,i64>(0),r.get::<_,i64>(1)));
            if current.1!=visibility||(q.cursor.is_some()&&current.0!=generation){return Err(Error::StalePreview)}reader.check(now,false,false)?;
            Ok(PlanQualitySamplesPage{samples,summary,next_cursor,routing_observations})
        })
    }
}
