//! Request list and session timeline over one captured, deletion-fenced population.
use super::*;
use crate::observation_query::recovery::{ListParameters, ListScope};

impl PgObservationStore {
    pub(super) fn requests(
        &self,
        reader: &ObservationReaderContext,
        query: &ObservationRequestQuery,
        now: i64,
        ascending: bool,
    ) -> Result<ObservationRequestPage, Error> {
        reader.check(now, false, false)?;
        if query.from_ms < 0
            || query.from_ms >= query.to_ms
            || query.limit == 0
            || query.limit > 200
            || [
                &query.session_id,
                &query.request_id,
                &query.agent_id,
                &query.plan_id,
                &query.native_model,
                &query.outcome,
            ]
            .into_iter()
            .flatten()
            .any(|value| {
                value.is_empty() || value.len() > 256 || value.chars().any(char::is_control)
            })
        {
            return Err(Error::InvalidQuery);
        }
        let reader = reader.clone();
        let query = query.clone();
        let epoch = self.epoch.clone();
        let bound = self.read_workspace.clone();
        let authority = self.authority.clone();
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
                let scope = ListScope::capture(&*tx, bound.as_ref(), &reader, &epoch).await?;
                let visibility = scope.visibility()?;
                let mut normalized = query.clone();
                normalized.cursor = None;
                let binding = if scope.recovered() {
                    CanonicalDigest::of(&(
                        "pg-requests/recovery-v1",
                        reader.binding()?,
                        &scope.epochs,
                        &scope.visible,
                        normalized,
                        ascending,
                    ))
                } else {
                    // Preserve the released single-epoch cursor identity.
                    CanonicalDigest::of(&(reader.binding()?, &epoch, normalized, ascending))
                }
                .map_err(storage)?
                .to_string();
                let cursor = if let Some(encoded) = &query.cursor {
                    let cursor: Cursor = decode_cursor(&authority, encoded)?;
                    if cursor.binding != binding || cursor.visibility != visibility {
                        return Err(Error::StalePreview);
                    }
                    cursor
                } else {
                    Cursor {
                        binding,
                        visibility,
                        watermark: scope.watermark(&*tx).await?,
                        last: if ascending { i64::MIN } else { i64::MAX },
                        after_id: String::new(),
                    }
                };
                let from = query.from_ms.max(
                    now.saturating_sub(hiroute_observation::managed_text::RETENTION_MS)
                        .saturating_add(1),
                );
                let runs = reader
                    .allowed_runs()
                    .map(|runs| runs.iter().cloned().collect::<Vec<_>>());
                let population = scope
                    .population(
                        &*tx,
                        from,
                        query.to_ms,
                        cursor.watermark,
                        runs.as_ref(),
                        ListParameters {
                            epochs: "$2",
                            from: "$3",
                            to: "$4",
                            watermark: "$5",
                        },
                    )
                    .await?;
                let cte = native_turns::scoped_cte(
                    &population.prefix,
                    population.requests,
                    &population.scope,
                    "$3",
                    "$4",
                    "$5",
                    "$12",
                );
                let sql = cte
                    + &format!(
                        include_str!("requests.sql"),
                        requests = population.requests,
                        scope = population.scope,
                        comparison = if ascending { ">" } else { "<" },
                        order = if ascending { "ASC" } else { "DESC" }
                    );
                let rows = tx
                    .query(
                        &sql,
                        &[
                            &reader.workspace().as_str(),
                            &scope.epochs,
                            &from,
                            &query.to_ms,
                            &cursor.watermark,
                            &query.session_id,
                            &query.request_id,
                            &query.agent_id,
                            &query.plan_id,
                            &query.native_model,
                            &query.outcome,
                            &runs,
                            &query.only_model_switch,
                            &cursor.last,
                            &cursor.after_id,
                            &(i64::from(query.limit) + 1),
                        ],
                    )
                    .await
                    .map_err(storage)?;
                let more = rows.len() > usize::from(query.limit);
                let mut requests = Vec::new();
                for row in rows.into_iter().take(usize::from(query.limit)) {
                    reader.check(now, false, false)?;
                    requests.push(project(&row, reader.workspace())?);
                }
                let next_cursor = if more {
                    let last = requests.last().ok_or(Error::Corrupt)?;
                    Some(encode_cursor(
                        &authority,
                        &Cursor {
                            last: last.started_at_ms,
                            after_id: last.request_id.clone(),
                            ..cursor
                        },
                    )?)
                } else {
                    None
                };
                tx.commit().await.map_err(storage)?;
                scope.check(&**db).await?;
                reader.check(now, false, false)?;
                Ok(ObservationRequestPage {
                    requests,
                    next_cursor,
                })
            })
    }
}

pub(in crate::observation_query) fn project(
    row: &tokio_postgres::Row,
    workspace: &WorkspaceId,
) -> Result<ObservedRequestSummary, Error> {
    let mut summary: ObservedRequestSummary =
        decode(&row.try_get::<_, String>("summary").map_err(storage)?)?;
    let request: String = row.try_get("request_id").map_err(storage)?;
    if summary.request_id != request
        || summary.session_id != row.try_get::<_, String>("session_id").map_err(storage)?
        || summary.started_at_ms != row.try_get::<_, i64>("started_at_ms").map_err(storage)?
        || !summary.routing_context.valid()
    {
        return Err(Error::Corrupt);
    }
    summary.run_id = None;
    summary.parent_context_ref = None;
    summary.native_turn_id = None;
    summary.relation_conflicted = row
        .try_get::<_, Option<bool>>("conflicted")
        .map_err(storage)?
        .unwrap_or(false);
    if let Some(body) = row.try_get::<_, Option<String>>("body").map_err(storage)? {
        let link: RunObservationLink = decode(&body)?;
        if link.workspace_id != *workspace
            || link.request_id.as_str() != request
            || Some(link.run_id.as_str())
                != row
                    .try_get::<_, Option<String>>("run_id")
                    .map_err(storage)?
                    .as_deref()
        {
            return Err(Error::Corrupt);
        }
        if !summary.relation_conflicted {
            summary.run_id = Some(link.run_id);
            summary.native_turn_id = link.native_turn_id;
            summary.parent_context_ref = link.parent_context_ref;
        }
    }
    summary.between_turn_model_change = row.try_get("changed").map_err(storage)?;
    summary.previous_native_turn_id = row.try_get("previous_turn").map_err(storage)?;
    summary.previous_turn_model = row.try_get("previous_model").map_err(storage)?;
    summary.turn_final_native_model = row.try_get("final_model").map_err(storage)?;
    Ok(summary)
}
