//! A scope captures native membership and exact proof versions in its creation
//! transaction. A later read checks those leases against current evidence.
mod deletion;
mod graph;
mod project;
mod sql;

use super::scope::{Member, Population, Scope};
use crate::observation_query::storage;
use deadpool_postgres::Transaction;
use hiroute_domain::{ObservationQueryError as Error, ObservationReaderContext};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) use deletion::{expire_session, full_delete};
pub(crate) use project::project;

#[allow(clippy::too_many_arguments)] // Scope selection shares the caller's filtered physical population.
pub(crate) async fn resolve(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    epoch: &str,
    physical: &BTreeSet<String>,
    stable_from_ms: i64,
    session: Option<&str>,
    matching: Option<&BTreeSet<String>>,
    index_partial: bool,
) -> Result<Population, Error> {
    if reader.allowed_runs().is_some() {
        return Err(Error::Unauthorized);
    }
    let workspace = reader.workspace().as_str();
    let row = tx.query_opt(
        "SELECT relation_revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
        &[&workspace, &epoch],
    ).await.map_err(storage)?;
    let revision = row.map_or(0, |r| r.get::<_, i64>(0));
    let r = u64::try_from(revision).map_err(|_| Error::Corrupt)?;
    let seeds = physical.iter().collect::<Vec<_>>();
    let mut ids = physical.clone();
    let mut edges = Vec::new();
    for row in tx
        .query(
            sql::edges().as_str(),
            &[&workspace, &epoch, &revision, &stable_from_ms, &seeds],
        )
        .await
        .map_err(storage)?
    {
        let parent = row.get::<_, String>("parent_id");
        let child = row.get::<_, String>("child_id");
        ids.insert(parent.clone());
        ids.insert(child.clone());
        edges.push(graph::Edge {
            revision: u64::try_from(row.get::<_, i64>("revision")).map_err(|_| Error::Corrupt)?,
            parent,
            child,
            usable: row.get("usable"),
        });
    }
    let ids = ids.into_iter().collect::<Vec<_>>();
    let roots = tx
        .query(
            sql::ROOTS,
            &[&workspace, &epoch, &revision, &stable_from_ms, &ids],
        )
        .await
        .map_err(storage)?
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect::<BTreeMap<String, Option<String>>>();
    let (mut members, mut used_roots) = graph::resolve(physical, edges, &roots);
    let anchor = session
        .map(|id| {
            members
                .iter()
                .find(|m| m.id == id || m.anchor == id)
                .map(|m| m.anchor.clone())
                .ok_or(Error::InvalidQuery)
        })
        .transpose()?;
    let matching_anchors = matching.map(|ids| {
        members
            .iter()
            .filter(|m| ids.contains(&m.id))
            .map(|m| m.anchor.clone())
            .collect::<BTreeSet<_>>()
    });
    let selected = |id: &str| {
        anchor.as_deref().is_none_or(|a| a == id)
            && matching_anchors.as_ref().is_none_or(|a| a.contains(id))
    };
    members.retain(|m| selected(&m.anchor));
    used_roots.retain(|(root, _)| selected(root));
    Ok(Population {
        r,
        members,
        used_roots,
        index_partial,
        recovery: None,
    })
}

pub(crate) async fn check_live(tx: &Transaction<'_>, scope: &Scope, now: i64) -> Result<(), Error> {
    if let Some(capture) = &scope.recovery {
        for lease in &capture.native {
            super::check_native_ready(tx, &scope.workspace, &lease.epoch).await?;
            let mut partition = scope.clone();
            partition.epoch = lease.epoch.clone();
            partition.recovery = None;
            partition.r = lease.r;
            partition.used_edges = lease.used_edges.clone();
            partition.used_roots = lease.used_roots.clone();
            if lease.epoch != scope.epoch
                && (!lease.used_edges.is_empty() || !lease.used_roots.is_empty())
            {
                let edges = lease
                    .used_edges
                    .iter()
                    .map(|value| i64::try_from(*value).map_err(|_| Error::Corrupt))
                    .collect::<Result<Vec<_>, _>>()?;
                let roots = lease
                    .used_roots
                    .iter()
                    .map(|(root, _)| root.clone())
                    .collect::<Vec<_>>();
                let cut:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_query_session_tombstone t WHERE t.workspace=$1 AND t.control_epoch=ANY($2) AND NOT t.content_only AND t.through_ms>=$6 AND (t.session_id=ANY($5) OR EXISTS(SELECT 1 FROM observation_query_native_edge e WHERE e.workspace=$1 AND e.control_epoch=$3 AND e.revision=ANY($4) AND t.session_id IN(e.parent_id,e.child_id))))",&[&scope.workspace,&capture.epochs,&lease.epoch,&edges,&roots,&scope.expires_ms.saturating_sub(hiroute_observation::managed_text::RETENTION_MS).saturating_add(1)]).await.map_err(storage)?.get(0);
                if cut {
                    return Err(Error::StalePreview);
                }
            }
            check_single(tx, &partition, now).await?;
        }
        return Ok(());
    }
    check_single(tx, scope, now).await
}

async fn check_single(tx: &Transaction<'_>, scope: &Scope, now: i64) -> Result<(), Error> {
    if scope.expires_ms <= now {
        return Err(Error::StalePreview);
    }
    let stable_from_ms = scope
        .expires_ms
        .saturating_sub(hiroute_observation::managed_text::RETENTION_MS)
        .saturating_add(1);
    if !scope.used_edges.is_empty() {
        let revisions = scope
            .used_edges
            .iter()
            .map(|v| i64::try_from(*v))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| Error::Corrupt)?;
        let valid: bool = tx
            .query_one(
                sql::live_edges().as_str(),
                &[&scope.workspace, &scope.epoch, &revisions, &stable_from_ms],
            )
            .await
            .map_err(storage)?
            .get(0);
        if !valid {
            return Err(Error::StalePreview);
        }
    }
    if !scope.used_roots.is_empty() {
        let (roots, proofs): (Vec<_>, Vec<_>) = scope
            .used_roots
            .iter()
            .map(|(root, proof)| (root.as_str(), proof.as_str()))
            .unzip();
        let valid: bool = tx
            .query_one(
                sql::LIVE_ROOTS,
                &[
                    &scope.workspace,
                    &scope.epoch,
                    &roots,
                    &proofs,
                    &stable_from_ms,
                ],
            )
            .await
            .map_err(storage)?
            .get(0);
        if !valid {
            return Err(Error::StalePreview);
        }
    }
    Ok(())
}

#[cfg(test)]
mod pg_tests;
