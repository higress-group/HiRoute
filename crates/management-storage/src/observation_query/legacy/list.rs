//! Current V1 CLI listing shares restored identities without opening a detail body.
use super::*;

pub(super) async fn read(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epochs: &[String],
    current: &str,
    q: &SessionListQueryV1,
) -> Result<SessionListV1, Error> {
    let rows = tx
        .query(
            "SELECT s.session_id,max(s.updated_at_ms) FROM unnest($2::text[]) epoch
         CROSS JOIN LATERAL (
             SELECT session_id,updated_at_ms FROM observation_query_legacy_session
             WHERE workspace=$1 AND control_epoch=epoch
               AND ($3::bigint IS NULL OR updated_at_ms>=$3)
               AND ($4::bigint IS NULL OR updated_at_ms<=$4)
               AND ($5::text IS NULL OR $5='' OR agent_id=$5)
             ORDER BY updated_at_ms DESC,session_id LIMIT 201
         ) s GROUP BY s.session_id ORDER BY max(s.updated_at_ms) DESC,s.session_id LIMIT 201",
            &[
                &workspace.as_str(),
                &epochs,
                &q.from_ms,
                &q.to_ms,
                &q.agent_id,
            ],
        )
        .await
        .map_err(storage)?;
    if rows.len() > MAX {
        return Err(Error::InvalidQuery);
    }
    let mut sessions = Vec::new();
    let mut search_count = 0usize;
    let mut search_bytes = 0usize;
    for row in rows {
        let id =
            SessionId::parse(row.try_get::<_, String>(0).map_err(storage)?).map_err(storage)?;
        let item = match summary(tx, workspace, epochs, current, &id).await {
            Ok(item) => item,
            Err(Error::NotFound) => continue,
            Err(error) => return Err(error),
        };
        if q.from_ms.is_some_and(|from| item.updated_at_ms < from)
            || q.to_ms.is_some_and(|to| item.updated_at_ms > to)
            || q.agent_id
                .as_ref()
                .is_some_and(|agent| *agent != item.agent_id)
            || !q.include_unlinked && item.correlation_provenance == CorrelationProvenance::Unproven
            || match q.model_switch {
                ModelSwitchFilter::Any => false,
                ModelSwitchFilter::Only => item.model_switch != Some(true),
                ModelSwitchFilter::Exclude => item.model_switch != Some(false),
            }
        {
            continue;
        }
        if let Some(needle) = q
            .query
            .as_ref()
            .map(|text| text.trim().to_lowercase())
            .filter(|text| !text.is_empty())
        {
            let chunks = tx.query(
                &format!("SELECT k.folded FROM observation_query_content_chunk k
                 JOIN observation_query_content c USING(workspace,control_epoch,request_id,content_id)
                 JOIN observation_query_request r USING(workspace,control_epoch,request_id)
                 WHERE r.workspace=$1 AND r.control_epoch=ANY($2) AND r.session_id=$3
                   AND c.catalog IS NOT NULL AND c.catalog::jsonb->>'state'='complete'
                   AND c.expires_at_ms>{NOW_SQL} AND r.started_at_ms>{cutoff}
                   AND NOT EXISTS(SELECT 1 FROM observation_query_tombstone t
                       WHERE t.workspace=r.workspace AND t.control_epoch=ANY($2) AND t.request_id=r.request_id
                       UNION ALL SELECT 1 FROM observation_query_session_tombstone t
                       WHERE t.workspace=r.workspace AND t.control_epoch=ANY($2)
                         AND t.session_id=r.session_id AND t.through_ms>=r.started_at_ms)
                 ORDER BY c.id,k.ordinal LIMIT 201",
                 cutoff = content_state::cutoff_sql("r", NOW_SQL),
                ),
                &[&workspace.as_str(), &epochs, &id.as_str()],
            ).await.map_err(storage)?;
            let mut found = false;
            for chunk in chunks {
                search_count += 1;
                let text: String = chunk.try_get(0).map_err(storage)?;
                search_bytes = search_bytes
                    .checked_add(text.len())
                    .ok_or(Error::InvalidQuery)?;
                if search_count > 200 || search_bytes > 8 * 1024 * 1024 {
                    return Err(Error::InvalidQuery);
                }
                if text.contains(&needle) {
                    found = true;
                    break;
                }
            }
            if !found {
                continue;
            }
        }
        sessions.push(item);
    }
    sessions.sort_by(|a, b| {
        b.updated_at_ms
            .cmp(&a.updated_at_ms)
            .then_with(|| a.session_id.as_str().cmp(b.session_id.as_str()))
    });
    Ok(SessionListV1 { sessions })
}

async fn summary(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &WorkspaceId,
    epochs: &[String],
    current: &str,
    id: &SessionId,
) -> Result<SessionSummaryV1, Error> {
    let row = tx
        .query_one(
            &format!(
                include_str!("summary.sql"),
                request_state = content_state::read_sql("r", "r.control_epoch<>$4", NOW_SQL),
                session_state = content_state::SESSION_SQL,
            ),
            &[&workspace.as_str(), &epochs, &id.as_str(), &current],
        )
        .await
        .map_err(storage)?;
    if row.try_get::<_, bool>("ambiguous").map_err(storage)? {
        return Err(Error::Corrupt);
    }
    let count: i64 = row.try_get("requests").map_err(storage)?;
    if count == 0 {
        return super::summary(tx, workspace, current, id).await;
    }
    let updated: i64 = row.try_get("updated").map_err(storage)?;
    Ok(SessionSummaryV1 {
        session_id: id.clone(),
        agent_id: row.try_get("agent").map_err(storage)?,
        correlation_provenance: parsed(&row.try_get::<_, String>("correlation").map_err(storage)?)?,
        started_at_ms: row.try_get("started").map_err(storage)?,
        updated_at_ms: updated,
        retention_deadline_ms: updated
            .checked_add(hiroute_observation::managed_text::RETENTION_MS)
            .ok_or(Error::Corrupt)?,
        turn_count: u64::try_from(row.try_get::<_, i64>("turns").map_err(storage)?)
            .map_err(storage)?,
        request_count: u64::try_from(count).map_err(storage)?,
        model_switch: row.try_get("model_switch").map_err(storage)?,
        facts_completeness: parsed(&row.try_get::<_, String>("facts").map_err(storage)?)?,
        content_completeness: parsed(&row.try_get::<_, String>("content").map_err(storage)?)?,
        completeness_scope: ObservationCompletenessScope::GatewayVisible,
        tombstone_reason: row
            .try_get::<_, Option<String>>("tombstone")
            .map_err(storage)?
            .as_deref()
            .map(parsed)
            .transpose()?,
    })
}
