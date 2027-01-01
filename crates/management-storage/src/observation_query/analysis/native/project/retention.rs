use super::*;
use std::collections::BTreeMap;

pub(super) async fn record_origin(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    event: &NativeContinuationEvidenceV1,
) -> Result<(), Error> {
    let Some(state) = &event.current_state else {
        return Ok(());
    };
    let Some(started) = state.started_at_ms else {
        return Ok(());
    };
    let sample = &state.observation;
    let at_ingress = sample.observed_at_ms.saturating_add(sample.age_ms as i64);
    if started < 0
        || started > sample.observed_at_ms
        || sample.age_ms > 1000
        || at_ingress.abs_diff(event.ingress_at_ms) > 1000
    {
        return Ok(());
    }
    let not_before = started.saturating_sub(1000);
    tx.execute(
        "INSERT INTO observation_query_native_origin(workspace,control_epoch,session_id,not_before_ms) SELECT $1,$2,$3,$4 WHERE NOT EXISTS(SELECT 1 FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND started_at_ms<$4) ON CONFLICT DO NOTHING",
        &[&workspace, &epoch, &event.current_session_id, &not_before],
    ).await?;
    Ok(())
}

pub(in crate::observation_query) async fn edge_retained(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    parent: &str,
    child: &str,
    proof_at_ms: i64,
) -> Result<bool, Error> {
    let proof_before = proof_at_ms.saturating_sub(1000);
    Ok(tx.query_one(
        "SELECT NOT EXISTS(SELECT 1 FROM observation_query_native_cut c WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.session_id IN($3,$4) AND NOT EXISTS(SELECT 1 FROM observation_query_native_origin o WHERE o.workspace=c.workspace AND o.control_epoch=c.control_epoch AND o.session_id=$4 AND o.not_before_ms>c.through_ms AND o.not_before_ms<=$5 AND NOT EXISTS(SELECT 1 FROM observation_query_request r WHERE r.workspace=o.workspace AND r.control_epoch=o.control_epoch AND r.session_id=o.session_id AND r.started_at_ms<o.not_before_ms)))",
        &[&workspace, &epoch, &parent, &child, &proof_before],
    ).await?.get(0))
}

/// Redaction and ingress share the same retained suffix calculation. Full cuts
/// remain authoritative even while unrelated old receipt pages are being replayed.
pub(in crate::observation_query) async fn retained(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    input: &NativeContinuationEvidenceV1,
) -> Result<Option<NativeContinuationEvidenceV1>, Error> {
    let mut event = input.clone();
    let mut ids = event.ids.clone();
    if let Some(negative) = &event.invalid_edges {
        for pair in &negative.edges {
            ids.extend(pair.iter().cloned());
        }
    }
    let cuts = tx.query(
        "SELECT session_id,through_ms FROM observation_query_native_cut WHERE workspace=$1 AND control_epoch=$2 AND session_id=ANY($3)",
        &[&workspace, &epoch, &ids],
    ).await?.into_iter().map(|r| (r.get::<_, String>(0), r.get::<_, i64>(1))).collect::<BTreeMap<_, _>>();
    if cuts
        .get(&event.current_session_id)
        .is_some_and(|through| event.ingress_at_ms <= *through)
    {
        return Ok(None);
    }
    let mut start = 0;
    let proof_at = event
        .proof_observation
        .as_ref()
        .map_or(-1, |s| s.observed_at_ms);
    for (index, pair) in event.ids.windows(2).enumerate() {
        if (cuts.contains_key(&pair[0]) || cuts.contains_key(&pair[1]))
            && !edge_retained(tx, workspace, epoch, &pair[0], &pair[1], proof_at).await?
        {
            start = index + 1;
        }
    }
    if start > 0 || cuts.contains_key(&event.ids[0]) {
        event.ids = event.ids[start..].to_vec();
        event.complete = false;
    }
    if let Some(negative) = &mut event.invalid_edges {
        let mut kept = Vec::new();
        for [parent, child] in &negative.edges {
            if (!cuts.contains_key(parent) && !cuts.contains_key(child))
                || edge_retained(
                    tx,
                    workspace,
                    epoch,
                    parent,
                    child,
                    negative.observation.observed_at_ms,
                )
                .await?
            {
                kept.push([parent.clone(), child.clone()]);
            }
        }
        negative.edges = kept;
        if negative.edges.is_empty() {
            event.invalid_edges = None;
        }
    }
    Ok(Some(event))
}
