//! Current CLI details retain the original epoch for every turn member and message.
use super::*;
use std::collections::BTreeSet;

pub(super) async fn receipt_row(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epochs: &[String],
    id: &ReceiptId,
) -> Result<tokio_postgres::Row, Error> {
    let mut rows = tx.query(
        "SELECT r.request_id,r.receipt,r.timeline_facts,
         EXISTS(SELECT 1 FROM observation_query_request other
                WHERE other.workspace=r.workspace AND other.control_epoch=ANY($2)
                  AND other.request_id=r.request_id AND other.control_epoch<>r.control_epoch),
         EXISTS(SELECT 1 FROM observation_query_tombstone t
                WHERE t.workspace=r.workspace AND t.control_epoch=ANY($2) AND t.request_id=r.request_id
                UNION ALL SELECT 1 FROM observation_query_session_tombstone t
                WHERE t.workspace=r.workspace AND t.control_epoch=ANY($2)
                  AND t.session_id=r.session_id AND t.through_ms>=r.started_at_ms)
         FROM observation_query_request r
         WHERE r.workspace=$1 AND r.control_epoch=ANY($2) AND r.receipt_id=$3 LIMIT 2",
        &[&workspace.as_str(), &epochs, &id.as_str()],
    ).await.map_err(storage)?;
    if rows.len() > 1 || rows.iter().any(|row| row.get::<_, bool>(3)) {
        return Err(Error::Corrupt);
    }
    let row = rows.pop().ok_or(Error::NotFound)?;
    if row.try_get::<_, bool>(4).map_err(storage)?
        || row
            .try_get::<_, Option<String>>(1)
            .map_err(storage)?
            .is_none()
    {
        return Err(Error::NotFound);
    }
    Ok(row)
}

pub(super) async fn read(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epochs: &[String],
    current: &str,
    id: &SessionId,
    mode: ContentMode,
    authority: &hiroute_observation::DigestAuthority,
) -> Result<SessionDetailV1, Error> {
    let rows = tx
        .query(
            &format!(
                include_str!("details.sql"),
                request_state = content_state::read_sql("r", "r.control_epoch<>$4", NOW_SQL),
            ),
            &[&workspace.as_str(), &epochs, &id.as_str(), &current],
        )
        .await
        .map_err(storage)?;
    if rows.len() > MAX {
        return Err(Error::InvalidQuery);
    }
    let mut seen = BTreeSet::new();
    let mut receipt_times = BTreeMap::new();
    let mut grouped = BTreeMap::<String, TurnDetailV1>::new();
    let mut content_requests = BTreeMap::<(String, String), Vec<String>>::new();
    let mut aggregate: Option<SessionSummaryV1> = None;
    let mut identities = MAX;
    for row in rows {
        if row.try_get::<_, bool>("ambiguous").map_err(storage)? {
            return Err(Error::Corrupt);
        }
        let deleted: Option<bool> = row.try_get("deleted").map_err(storage)?;
        if deleted == Some(false) {
            continue;
        }
        let request: String = row.try_get("request_id").map_err(storage)?;
        if !seen.insert(request.clone()) {
            return Err(Error::Corrupt);
        }
        identities = identities.checked_sub(1).ok_or(Error::InvalidQuery)?;
        let epoch: String = row.try_get("control_epoch").map_err(storage)?;
        let turn: String = row.try_get("turn_id").map_err(storage)?;
        let at: i64 = row.try_get("started_at_ms").map_err(storage)?;
        let models: i64 = row.try_get("models").map_err(storage)?;
        let content = parsed(&row.try_get::<_, String>("content_state").map_err(storage)?)?;
        let updated: i64 = row.try_get("session_updated").map_err(storage)?;
        let item = SessionSummaryV1 {
            session_id: id.clone(),
            agent_id: row.try_get("agent_id").map_err(storage)?,
            correlation_provenance: parsed(
                &row.try_get::<_, String>("correlation").map_err(storage)?,
            )?,
            started_at_ms: row.try_get("session_started").map_err(storage)?,
            updated_at_ms: updated,
            retention_deadline_ms: updated
                .checked_add(hiroute_observation::managed_text::RETENTION_MS)
                .ok_or(Error::Corrupt)?,
            turn_count: 0,
            request_count: 1,
            model_switch: (models > 0).then_some(models > 1),
            facts_completeness: parsed(
                &row.try_get::<_, String>("facts_completeness")
                    .map_err(storage)?,
            )?,
            content_completeness: content,
            completeness_scope: ObservationCompletenessScope::GatewayVisible,
            tombstone_reason: if deleted == Some(true) {
                Some(TombstoneReason::UserDeleted)
            } else {
                row.try_get::<_, Option<String>>("tombstone_reason")
                    .map_err(storage)?
                    .as_deref()
                    .map(parsed)
                    .transpose()?
            },
        };
        if let Some(summary) = &mut aggregate {
            merge(summary, item)?;
        } else {
            aggregate = Some(item);
        }
        let detail = grouped.entry(turn.clone()).or_insert(TurnDetailV1 {
            turn_id: TurnId::parse(&turn).map_err(storage)?,
            started_at_ms: at,
            request_ids: vec![],
            receipt_ids: vec![],
            messages: vec![],
        });
        detail.started_at_ms = detail.started_at_ms.min(at);
        detail
            .request_ids
            .push(LogicalRequestId::parse(&request).map_err(storage)?);
        if let Some(receipt) = row
            .try_get::<_, Option<String>>("receipt_id")
            .map_err(storage)?
        {
            // Content deletion invalidates the original receipt's sensitive reasons.
            if deleted.is_none() {
                identities = identities.checked_sub(1).ok_or(Error::InvalidQuery)?;
                let finished = row
                    .try_get::<_, Option<i64>>("finished_at_ms")
                    .map_err(storage)?
                    .ok_or(Error::Corrupt)?;
                if receipt_times.insert(receipt.clone(), finished).is_some() {
                    return Err(Error::Corrupt);
                }
                detail
                    .receipt_ids
                    .push(ReceiptId::parse(receipt).map_err(storage)?);
            }
        }
        if deleted.is_none() && mode != ContentMode::None {
            content_requests
                .entry((turn, epoch))
                .or_default()
                .push(request);
        }
    }
    let mut summary = match aggregate {
        Some(summary) => summary,
        // Preserve a current deletion/expiry summary, never resurrect an old one.
        None => super::summary(tx, workspace, current, id).await?,
    };
    summary.turn_count = grouped.len() as u64;
    let mut remaining = 128 * 1024;
    for ((turn, epoch), requests) in content_requests {
        grouped
            .get_mut(&turn)
            .ok_or(Error::Corrupt)?
            .messages
            .extend(
                messages(
                    tx,
                    workspace,
                    &epoch,
                    &requests,
                    mode,
                    authority,
                    &mut remaining,
                )
                .await?,
            );
    }
    let mut turns = grouped.into_values().collect::<Vec<_>>();
    for turn in &mut turns {
        turn.receipt_ids.sort_by(|a, b| {
            receipt_times
                .get(a.as_str())
                .cmp(&receipt_times.get(b.as_str()))
                .then_with(|| a.as_str().cmp(b.as_str()))
        });
        turn.messages.sort_by(|a, b| {
            a.message_ordinal
                .cmp(&b.message_ordinal)
                .then(a.part_ordinal.cmp(&b.part_ordinal))
                .then_with(|| a.content_id.as_str().cmp(b.content_id.as_str()))
        });
    }
    turns.sort_by(|a, b| {
        a.started_at_ms
            .cmp(&b.started_at_ms)
            .then_with(|| a.turn_id.as_str().cmp(b.turn_id.as_str()))
    });
    Ok(SessionDetailV1 {
        summary,
        turns,
        content_access: if mode == ContentMode::None {
            ContentAccess::NotRequested
        } else {
            ContentAccess::Authorized
        },
    })
}

fn merge(summary: &mut SessionSummaryV1, item: SessionSummaryV1) -> Result<(), Error> {
    if summary.agent_id != item.agent_id {
        summary.agent_id.clear();
    }
    if summary.correlation_provenance != item.correlation_provenance {
        summary.correlation_provenance = CorrelationProvenance::Unproven;
    }
    summary.started_at_ms = summary.started_at_ms.min(item.started_at_ms);
    summary.updated_at_ms = summary.updated_at_ms.max(item.updated_at_ms);
    summary.retention_deadline_ms = summary
        .retention_deadline_ms
        .max(item.retention_deadline_ms);
    summary.request_count = summary
        .request_count
        .checked_add(item.request_count)
        .ok_or(Error::Corrupt)?;
    summary.model_switch = match (summary.model_switch, item.model_switch) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(false) || b.unwrap_or(false)),
    };
    summary.facts_completeness = if [summary.facts_completeness, item.facts_completeness]
        .contains(&FactsCompleteness::Partial)
    {
        FactsCompleteness::Partial
    } else if [summary.facts_completeness, item.facts_completeness]
        .contains(&FactsCompleteness::Unknown)
    {
        FactsCompleteness::Unknown
    } else {
        FactsCompleteness::Complete
    };
    let states = [summary.content_completeness, item.content_completeness];
    // Keep the same mixed-session semantics as content_state::SESSION_SQL.
    summary.content_completeness = if states[0] == states[1] {
        states[0]
    } else if states.contains(&ContentCompleteness::Deleted) {
        ContentCompleteness::Deleted
    } else if states.contains(&ContentCompleteness::Expired)
        || states.contains(&ContentCompleteness::Partial)
    {
        ContentCompleteness::Partial
    } else {
        ContentCompleteness::Unknown
    };
    summary.tombstone_reason = match (summary.tombstone_reason, item.tombstone_reason) {
        (Some(TombstoneReason::UserDeleted), _) | (_, Some(TombstoneReason::UserDeleted)) => {
            Some(TombstoneReason::UserDeleted)
        }
        (a, b) => a.or(b),
    };
    Ok(())
}
