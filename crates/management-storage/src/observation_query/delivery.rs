//! New committed execution deliveries have a persisted order. A producer's
//! sequence proves its own historical order; it never proves another stream's.
use super::*;
use hiroute_domain::*;
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Transaction;

fn segment(f: &ExecutionFactEnvelopeV1) -> Option<&str> {
    match &f.fact {
        ExecutionFactV1::AgentTurnFinished { segment_id, .. }
        | ExecutionFactV1::BranchAssessmentRecorded { segment_id, .. } => Some(segment_id),
        ExecutionFactV1::StageAssessmentRecorded(a) => Some(&a.segment_id),
        ExecutionFactV1::RouteDecision(d) => d
            .complexity
            .as_ref()
            .and_then(|c| c.competence_trigger.as_ref())
            .map(|t| t.segment_id.as_str()),
        _ => None,
    }
}
pub(super) async fn order(
    tx: &Transaction<'_>,
    ws: &str,
    epoch: &str,
    facts: &mut Vec<ExecutionFactEnvelopeV1>,
    strict: bool,
) -> Result<(), Error> {
    if facts.is_empty() {
        return Ok(());
    }
    let producers = facts
        .iter()
        .map(|f| f.producer.stream.producer_epoch.as_str())
        .collect::<Vec<_>>();
    let sequences = facts
        .iter()
        .map(|f| f.sequence.to_string())
        .collect::<Vec<_>>();
    let rows=tx.query("SELECT d.position FROM unnest($3::text[],$4::text[]) WITH ORDINALITY k(producer,sequence,n) LEFT JOIN observation_query_execution_delivery d ON d.workspace=$1 AND d.control_epoch=$2 AND d.producer_epoch=k.producer AND d.sequence=k.sequence::numeric ORDER BY k.n",&[&ws,&epoch,&producers,&sequences]).await.map_err(storage)?;
    let positions = rows
        .into_iter()
        .map(|r| r.try_get::<_, Option<i64>>(0).map_err(storage))
        .collect::<Result<Vec<_>, _>>()?;
    if positions.len() != facts.len() {
        return Err(Error::Corrupt);
    }
    if positions.iter().all(Option::is_some) {
        let mut ordered = facts.drain(..).zip(positions).collect::<Vec<_>>();
        ordered.sort_by_key(|(_, position)| *position);
        facts.extend(ordered.into_iter().map(|(fact, _)| fact));
        return Ok(());
    }
    let mut dependencies: BTreeMap<String, (BTreeSet<String>, bool)> = BTreeMap::new();
    let mut streams = BTreeSet::new();
    for (f, position) in facts.iter().zip(&positions) {
        let producer = CanonicalDigest::of(&f.producer.stream)
            .map_err(storage)?
            .to_string();
        streams.insert(producer.clone());
        let group = segment(f)
            .map(|s| format!("stage:{s}"))
            .unwrap_or_else(|| format!("request:{}", f.correlation.request_id));
        let entry = dependencies.entry(group).or_default();
        entry.0.insert(producer);
        entry.1 |= position.is_none();
    }
    if strict && streams.len() > 1
        || dependencies
            .values()
            .any(|(producers, missing)| *missing && producers.len() > 1)
    {
        return Err(Error::Unavailable);
    }
    // Independent stages commute. Only each producer's proven sequence is
    // used when a historical stream predates the delivery ledger.
    facts.sort_by(|a, b| {
        a.producer
            .stream
            .producer_epoch
            .as_str()
            .cmp(b.producer.stream.producer_epoch.as_str())
            .then(a.sequence.cmp(&b.sequence))
    });
    Ok(())
}
