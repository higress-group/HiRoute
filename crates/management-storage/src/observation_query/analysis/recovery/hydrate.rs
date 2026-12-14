//! Only the returned page hydrates its exact captured source epoch and current fences.
use super::*;
use crate::observation_query::{PgObservationStore, decode, recovery as authority, storage};
use deadpool_postgres::Transaction;
use hiroute_domain::*;
use std::collections::BTreeMap;

pub(crate) async fn contexts(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    scope: &super::super::scope::Scope,
    rows: &mut [AnalysisRequestV1],
) -> Result<(), Error> {
    let ids = rows
        .iter()
        .map(|r| r.request.request_id.clone())
        .collect::<Vec<_>>();
    let epochs = source_epochs(tx, scope, &ids).await?;
    for request in rows {
        let epoch = epochs
            .get(&request.request.request_id)
            .ok_or(Error::StalePreview)?;
        let row=tx.query_opt("SELECT safe_fact FROM observation_query_fact WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 ORDER BY id LIMIT 1",&[&reader.workspace().as_str(),&epoch,&request.request.request_id]).await.map_err(storage)?;
        request.request.routing_context = row
            .and_then(|row| decode::<ObservationSafeFactV2>(&row.get::<_, String>(0)).ok())
            .and_then(|fact| fact.routing_context)
            .filter(|value| value.valid())
            .unwrap_or_else(ObservationRoutingContextV1::unavailable);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn reasons(
    tx: &Transaction<'_>,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    scope: &super::super::scope::Scope,
    values: &mut [AnalysisTransitionV1],
    include_failure: bool,
    now: i64,
) -> Result<(), Error> {
    let ids = values
        .iter()
        .map(|row| row.request_id.clone())
        .collect::<Vec<_>>();
    let epochs = source_epochs(tx, scope, &ids).await?;
    let mut groups = BTreeMap::<String, Vec<usize>>::new();
    for (index, row) in values.iter().enumerate() {
        groups
            .entry(
                epochs
                    .get(&row.request_id)
                    .ok_or(Error::StalePreview)?
                    .clone(),
            )
            .or_default()
            .push(index);
    }
    for (epoch, indices) in groups {
        let mut selected = indices
            .iter()
            .map(|index| values[*index].clone())
            .collect::<Vec<_>>();
        super::super::reasons::hydrate(tx, reader, &epoch, &mut selected, include_failure, now)
            .await?;
        for (index, mut row) in indices.into_iter().zip(selected) {
            let request = LogicalRequestId::parse(&row.request_id).map_err(|_| Error::Corrupt)?;
            let pg: &tokio_postgres::Transaction<'_> = tx;
            let target = authority::target(
                pg,
                store.read_workspace.as_ref(),
                reader,
                &store.epoch,
                &request,
                false,
            )
            .await?;
            if target.epoch != epoch {
                return Err(Error::StalePreview);
            }
            if target.sensitive_fields_deleted {
                row.decision_failure = None;
                if let Some(reason) = &mut row.reason {
                    reason.selection = None;
                    if let Some(assessment) = &mut reason.assessment {
                        assessment.reason = None;
                    }
                }
            }
            values[index] = row;
        }
    }
    Ok(())
}

pub(crate) async fn content(
    tx: &Transaction<'_>,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    scope: &super::super::scope::Scope,
    rows: &mut [AnalysisRequestV1],
    now: i64,
) -> Result<(), Error> {
    let ids = rows
        .iter()
        .map(|row| row.request.request_id.clone())
        .collect::<Vec<_>>();
    let epochs = source_epochs(tx, scope, &ids).await?;
    let pg: &tokio_postgres::Transaction<'_> = tx;
    let mut remaining = 128 * 1024usize;
    for row in rows {
        reader.check(now, true, false)?;
        let request =
            LogicalRequestId::parse(&row.request.request_id).map_err(|_| Error::Corrupt)?;
        let target = match authority::target(
            pg,
            store.read_workspace.as_ref(),
            reader,
            &store.epoch,
            &request,
            true,
        )
        .await
        {
            Ok(target) => target,
            Err(Error::NotFound) => {
                row.content.clear();
                row.content_state = "deleted".into();
                row.content_partial = false;
                continue;
            }
            Err(error) => return Err(error),
        };
        if epochs.get(&row.request.request_id) != Some(&target.epoch) {
            return Err(Error::StalePreview);
        }
        let local_deleted:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3)",&[&reader.workspace().as_str(),&target.epoch,&row.request.request_id]).await.map_err(storage)?.get(0);
        if local_deleted {
            row.content.clear();
            row.content_state = "deleted".into();
            row.content_partial = false;
            continue;
        }
        let parts=tx.query("SELECT catalog FROM observation_query_content WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND expires_at_ms>$4 AND catalog IS NOT NULL AND catalog::jsonb->>'kind' NOT IN('provider_state','reasoning_delta','reasoning_finished') ORDER BY id LIMIT 17",&[&reader.workspace().as_str(),&target.epoch,&row.request.request_id,&now]).await.map_err(storage)?;
        row.content_partial = parts.len() > 16;
        row.content_state = if parts.is_empty() {
            "not_observed"
        } else if row.content_partial {
            "partial"
        } else {
            "complete"
        }
        .into();
        if parts.is_empty() {
            row.content_partial = true;
        }
        for part in parts.into_iter().take(16) {
            let catalog: ObservationCatalogEntryV2 = decode(&part.get::<_, String>(0))?;
            let mut item = AnalysisContentV1 {
                content_id: catalog.content_id,
                message_occurrence_id: catalog.message_occurrence_id,
                direction: catalog.direction,
                kind: catalog.kind,
                media_type: catalog.media_type,
                text: None,
                next_cursor: None,
                completeness: catalog.state,
            };
            if remaining >= 128 * 1024 && item.completeness == "complete" {
                let query = ObservationContentQueryV2 {
                    request_id: request.clone(),
                    content_id: item.content_id.clone(),
                    cursor: None,
                    anchor_offset: None,
                };
                match crate::observation_query::content::page(
                    pg,
                    reader,
                    &query,
                    &target.epoch,
                    &store.authority,
                    now,
                )
                .await
                {
                    Ok((page, _)) => {
                        let text = page
                            .chunks
                            .into_iter()
                            .map(|chunk| chunk.text)
                            .collect::<String>();
                        remaining = remaining.saturating_sub(text.len());
                        if serde_json::to_vec(&text).map_err(storage)?.len() <= 256 * 1024 {
                            item.text = Some(text);
                        } else {
                            item.completeness = "reference_only".into();
                            row.content_partial = true;
                            row.content_state = "partial".into();
                        }
                        item.next_cursor = page.next_cursor;
                        if item.next_cursor.is_some() {
                            item.completeness = "partial".into();
                            row.content_partial = true;
                            row.content_state = "partial".into();
                        }
                    }
                    Err(Error::Unavailable) => {
                        item.completeness = "unavailable".into();
                        row.content_partial = true;
                    }
                    Err(error) => return Err(error),
                }
            } else {
                row.content_partial = true;
                if item.completeness == "complete" {
                    item.completeness = "reference_only".into();
                    row.content_state = "partial".into();
                }
            }
            row.content.push(item);
        }
    }
    Ok(())
}
