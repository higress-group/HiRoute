//! Native projection mutations share the caller's workspace/epoch lock and transaction.
mod edges;
mod retention;

use crate::tier1::ReportError as Error;
use hiroute_domain::{CanonicalDigest, NativeContinuationEvidenceV1, NativeProofObservationV1};
use std::{cmp::Ordering, collections::BTreeSet};
use tokio_postgres::Transaction;

pub(super) use retention::retained;

fn order(a: &NativeProofObservationV1, b: &NativeProofObservationV1) -> Option<Ordering> {
    if a.observer_id == b.observer_id {
        Some(a.sequence.cmp(&b.sequence))
    } else {
        match a.observed_at_ms.cmp(&b.observed_at_ms) {
            Ordering::Equal => None,
            result => Some(result),
        }
    }
}

fn encode<T: serde::Serialize>(value: &T) -> Result<String, Error> {
    serde_json::to_string(value).map_err(|_| Error::DataLoss)
}

fn decode<T: serde::de::DeserializeOwned>(body: &str) -> Result<T, Error> {
    serde_json::from_str(body).map_err(|_| Error::DataLoss)
}

async fn advance(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
) -> Result<i64, Error> {
    let stmt = tx
        .prepare_cached(
            "UPDATE observation_query_meta SET relation_revision=relation_revision+1 WHERE workspace=$1 AND control_epoch=$2 RETURNING relation_revision",
        )
        .await?;
    Ok(tx.query_one(&stmt, &[&workspace, &epoch]).await?.get(0))
}

async fn current_revision(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
) -> Result<i64, Error> {
    let stmt = tx
        .prepare_cached(
            "SELECT relation_revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
        )
        .await?;
    Ok(tx.query_one(&stmt, &[&workspace, &epoch]).await?.get(0))
}

/// Project one validated committed carrier. The caller serializes all mutation
/// and deletion with observation_query::ingest::lock before calling this entry.
pub(crate) async fn project(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    input: &NativeContinuationEvidenceV1,
) -> Result<(), Error> {
    if input.workspace_id != workspace {
        return Err(Error::WrongScope);
    }
    hiroute_observation::writer::validate_native_continuation(input)
        .map_err(|_| Error::InvalidRecord)?;
    let cut_stmt = tx
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM observation_query_native_cut WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND through_ms>=$4)",
        )
        .await?;
    let deleted: bool = tx
        .query_one(
            &cut_stmt,
            &[
                &workspace,
                &epoch,
                &input.current_session_id,
                &input.ingress_at_ms,
            ],
        )
        .await?
        .get(0);
    if deleted {
        return Ok(());
    }
    retention::record_origin(tx, workspace, epoch, input).await?;
    let Some(mut event) = retained(tx, workspace, epoch, input).await? else {
        return Ok(());
    };
    // Preserve the strict retained v1 body while storing creation separately.
    if let Some(state) = &mut event.current_state {
        state.started_at_ms = None;
    }
    let body = encode(&event)?;
    let event_stmt = tx
        .prepare_cached(
            "SELECT body FROM observation_query_native_event WHERE workspace=$1 AND control_epoch=$2 AND event_id=$3",
        )
        .await?;
    if let Some(row) = tx
        .query_opt(&event_stmt, &[&workspace, &epoch, &event.event_id])
        .await?
    {
        return if row.get::<_, String>(0) == body {
            Ok(())
        } else {
            Err(Error::DataLoss)
        };
    }
    if let Some(state) = &event.current_state {
        edges::current_state(tx, workspace, epoch, &event, state).await?;
    }
    if let Some(negative) = &event.invalid_edges {
        for [parent, child] in &negative.edges {
            edges::put(
                tx,
                epoch,
                &event,
                parent,
                child,
                false,
                &negative.observation,
            )
            .await?;
        }
    }
    let revision = current_revision(tx, workspace, epoch).await?;
    let presence_stmt = tx
        .prepare_cached(
            "INSERT INTO observation_query_native_presence(workspace,control_epoch,session_id,revision)
             SELECT $1,$2,id,$4 FROM unnest($3::text[]) AS ids(id) ON CONFLICT DO NOTHING",
        )
        .await?;
    tx.execute(&presence_stmt, &[&workspace, &epoch, &event.ids, &revision])
        .await?;
    if event.complete
        && let Some(stamp) = &event.proof_observation
    {
        let proof =
            CanonicalDigest::of(&(&stamp.observer_id, stamp.sequence, stamp.observed_at_ms))
                .map_err(|_| Error::DataLoss)?
                .to_string();
        let root_stmt = tx
            .prepare_cached(
                "INSERT INTO observation_query_native_root(workspace,control_epoch,session_id,proof_id,request_id,observed_ms,revision)
                 VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
            )
            .await?;
        tx.execute(
            &root_stmt,
            &[
                &workspace,
                &epoch,
                &event.ids[0],
                &proof,
                &event.request_id,
                &stamp.observed_at_ms,
                &revision,
            ],
        )
        .await?;
    }
    if let Some(stamp) = &event.proof_observation {
        for pair in event.ids.windows(2) {
            let (parent, child) = (&pair[0], &pair[1]);
            if !edges::state_allows(tx, workspace, epoch, parent, stamp).await? {
                continue;
            }
            let mut competitors = edges::incident(tx, workspace, epoch, parent, true).await?;
            competitors.extend(
                edges::incident(tx, workspace, epoch, child, false)
                    .await?
                    .into_iter()
                    .filter(|(p, c)| c == child && p != parent),
            );
            competitors.retain(|(p, c)| p != parent || c != child);
            let active = competitors.is_empty();
            for (p, c) in competitors {
                edges::put(tx, epoch, &event, &p, &c, false, stamp).await?;
            }
            edges::put(tx, epoch, &event, parent, child, active, stamp).await?;
        }
    }
    store_event(tx, workspace, epoch, &event, &body).await
}

pub(in crate::observation_query) async fn store_event(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    event: &NativeContinuationEvidenceV1,
    body: &str,
) -> Result<(), Error> {
    let mut members = event.ids.iter().cloned().collect::<BTreeSet<_>>();
    if let Some(negative) = &event.invalid_edges {
        for pair in &negative.edges {
            members.extend(pair.iter().cloned());
        }
    }
    let members = members.into_iter().collect::<Vec<_>>();
    tx.execute(
        "INSERT INTO observation_query_native_event(workspace,control_epoch,event_id,body) VALUES($1,$2,$3,$4)
         ON CONFLICT(workspace,control_epoch,event_id) DO UPDATE SET body=excluded.body",
        &[&workspace, &epoch, &event.event_id, &body],
    ).await?;
    tx.execute("DELETE FROM observation_query_native_event_member WHERE workspace=$1 AND control_epoch=$2 AND event_id=$3",
        &[&workspace, &epoch, &event.event_id]).await?;
    tx.execute(
        "INSERT INTO observation_query_native_event_member(workspace,control_epoch,event_id,session_id)
         SELECT $1,$2,$3,id FROM unnest($4::text[]) AS members(id)",
        &[&workspace, &epoch, &event.event_id, &members],
    ).await?;
    Ok(())
}

#[cfg(test)]
#[path = "project/tests.rs"]
mod tests;
