//! Exact admitted source rows. Lease coordinates never replace source epochs.
use super::*;
use crate::observation_query::{
    PgObservationStore,
    recovery::{ListParameters, ListScope},
};
use crate::observation_query::{decode, storage};
use deadpool_postgres::Transaction;
use hiroute_domain::*;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) struct EpochMember {
    pub epoch: String,
    pub member: super::super::scope::Member,
}

pub(crate) struct Population {
    pub epochs: Vec<String>,
    pub visibility: Vec<i64>,
    pub watermark: i64,
    pub native: Vec<NativeLease>,
    pub members: Vec<EpochMember>,
}

pub(crate) async fn capture(
    tx: &Transaction<'_>,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
) -> Result<ListScope, Error> {
    let pg: &tokio_postgres::Transaction<'_> = tx;
    ListScope::capture(pg, store.read_workspace.as_ref(), reader, &store.epoch).await
}

pub(crate) async fn authorize(
    tx: &Transaction<'_>,
    scope: &super::super::scope::Scope,
) -> Result<ListScope, Error> {
    let workspace = WorkspaceId::parse(&scope.workspace).map_err(|_| Error::Corrupt)?;
    let pg: &tokio_postgres::Transaction<'_> = tx;
    let admitted = ListScope::capture_workspace(
        pg,
        scope.recovery.as_ref().map(|_| &workspace),
        &workspace,
        &scope.epoch,
    )
    .await?;
    if admitted.epochs != epochs(scope) {
        return Err(Error::StalePreview);
    }
    Ok(admitted)
}

pub(crate) fn epochs(scope: &super::super::scope::Scope) -> Vec<String> {
    scope
        .recovery
        .as_ref()
        .map_or_else(|| vec![scope.epoch.clone()], |v| v.epochs.clone())
}

pub(crate) async fn sources(
    tx: &Transaction<'_>,
    scope: &super::super::scope::Scope,
) -> Result<String, Error> {
    let admitted = authorize(tx, scope).await?;
    let pg: &tokio_postgres::Transaction<'_> = tx;
    let population = admitted
        .population(
            pg,
            scope.range.effective_from_ms,
            scope.range.effective_to_ms,
            scope.source_watermark,
            None,
            ListParameters {
                epochs: "$10",
                from: "$4",
                to: "$5",
                watermark: "$9",
            },
        )
        .await?;
    Ok(format!(
        "{} {} analysis_sources AS (SELECT r.request_id,r.session_id,r.started_at_ms,r.control_epoch AS source_epoch FROM {} r JOIN analysis_members m ON m.workspace=r.workspace AND m.control_epoch=$2 AND m.scope_id=$3 AND m.source_epoch=r.control_epoch AND m.session_id=r.session_id JOIN observation_query_legacy_session se ON se.workspace=r.workspace AND se.control_epoch=r.control_epoch AND se.session_id=r.session_id WHERE r.workspace=$1 AND {} AND r.started_at_ms>=$4 AND r.started_at_ms<$5 AND ($6::text IS NULL OR r.plan_id=$6) AND ($7::text IS NULL OR se.agent_id=$7) AND ($8::text IS NULL OR r.request_id=$8) AND r.id<=$9) ",
        population.prefix,
        include_str!("members.sql"),
        population.requests,
        population.scope
    ))
}

pub(crate) fn anchor(workspace: &str, epoch: &str, id: &str) -> Result<String, Error> {
    Ok(format!(
        "analysis-epoch-{}",
        super::super::scope::digest(&("pg-analysis-epoch-group/v1", workspace, epoch, id))?
            .trim_start_matches("sha256:")
    ))
}

pub(crate) async fn resolve(
    tx: &Transaction<'_>,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    admitted: &ListScope,
    q: &ObservationAnalysisQueryV1,
    range: &AnalysisTimeRangeV1,
    stable: i64,
) -> Result<super::super::scope::Population, Error> {
    let pg: &tokio_postgres::Transaction<'_> = tx;
    let watermark = admitted.watermark(pg).await?;
    let selected = admitted
        .population(
            pg,
            range.effective_from_ms,
            range.effective_to_ms,
            watermark,
            None,
            ListParameters {
                epochs: "$2",
                from: "$3",
                to: "$4",
                watermark: "$5",
            },
        )
        .await?;
    let sql = format!(
        "{} physical AS (SELECT DISTINCT r.control_epoch,r.session_id FROM {} r JOIN observation_query_legacy_session se ON se.workspace=r.workspace AND se.control_epoch=r.control_epoch AND se.session_id=r.session_id WHERE r.workspace=$1 AND {} AND r.started_at_ms>=$3 AND r.started_at_ms<$4 AND r.id<=$5 AND ($6::text IS NULL OR r.plan_id=$6) AND ($7::text IS NULL OR se.agent_id=$7) AND ($8::text IS NULL OR r.request_id=$8)) SELECT control_epoch,session_id FROM physical",
        selected.prefix, selected.requests, selected.scope
    );
    let rows = tx
        .query(
            &sql,
            &[
                &reader.workspace().as_str(),
                &admitted.epochs,
                &range.effective_from_ms,
                &range.effective_to_ms,
                &watermark,
                &q.plan_id,
                &q.agent_id,
                &q.request_id,
            ],
        )
        .await
        .map_err(crate::observation_query::storage)?;
    let mut physical = BTreeMap::<String, BTreeSet<String>>::new();
    for row in rows {
        physical.entry(row.get(0)).or_default().insert(row.get(1));
    }
    let mut members = Vec::new();
    let mut native = Vec::new();
    let mut current_r = 0;
    for epoch in &admitted.epochs {
        super::super::check_native_ready(tx, reader.workspace().as_str(), epoch).await?;
        let seeds = physical.remove(epoch).unwrap_or_default();
        let mut population =
            super::super::native::resolve(tx, reader, epoch, &seeds, stable, None, None, false)
                .await?;
        if epoch != &store.epoch {
            let ids = population
                .members
                .iter()
                .map(|m| m.id.clone())
                .collect::<Vec<_>>();
            let blocked=tx.query("SELECT DISTINCT session_id FROM observation_query_session_tombstone WHERE workspace=$1 AND control_epoch=ANY($2) AND session_id=ANY($3) AND NOT content_only AND through_ms>=$4",&[&reader.workspace().as_str(),&admitted.epochs,&ids,&stable]).await.map_err(storage)?.into_iter().map(|row|row.get::<_,String>(0)).collect::<BTreeSet<_>>();
            let cut_anchors = population
                .members
                .iter()
                .filter(|m| blocked.contains(&m.id))
                .map(|m| m.anchor.clone())
                .collect::<BTreeSet<_>>();
            population
                .members
                .retain(|m| !blocked.contains(&m.id) || seeds.contains(&m.id));
            for member in &mut population.members {
                if cut_anchors.contains(&member.anchor) {
                    member.anchor = member.id.clone();
                    member.predecessor = None;
                    member.gap = Some("predecessor_unavailable".into());
                    member.edge_versions.clear();
                }
            }
            population
                .used_roots
                .retain(|(root, _)| !cut_anchors.contains(root));
        }
        if epoch == &store.epoch {
            current_r = population.r;
        }
        native.push(NativeLease {
            epoch: epoch.clone(),
            r: population.r,
            used_edges: Vec::new(),
            used_roots: population.used_roots,
        });
        for mut member in population.members {
            if epoch != &store.epoch {
                member.anchor = anchor(reader.workspace().as_str(), epoch, &member.anchor)?;
            }
            members.push(EpochMember {
                epoch: epoch.clone(),
                member,
            });
        }
    }
    Ok(super::super::scope::Population {
        r: current_r,
        members: Vec::new(),
        used_roots: Vec::new(),
        index_partial: false,
        recovery: Some(Population {
            epochs: admitted.epochs.clone(),
            visibility: admitted.visible.clone(),
            watermark,
            native,
            members,
        }),
    })
}

pub(crate) async fn revisions(
    tx: &Transaction<'_>,
    scope: &super::super::scope::Scope,
) -> Result<Vec<i64>, Error> {
    let epochs = epochs(scope);
    tx.query("SELECT COALESCE(m.revision,0) FROM unnest($2::text[]) WITH ORDINALITY e(epoch,ord) LEFT JOIN observation_query_meta m ON m.workspace=$1 AND m.control_epoch=e.epoch ORDER BY e.ord", &[&scope.workspace,&epochs]).await.map_err(storage)?.into_iter().map(|row|row.try_get(0).map_err(storage)).collect()
}

pub(crate) async fn members(
    tx: &Transaction<'_>,
    scope: &super::super::scope::Scope,
) -> Result<Vec<EpochMember>, Error> {
    let rows=tx.query(&format!("WITH {} selected AS (SELECT source_epoch,session_id,anchor_id,predecessor,gap,edge_versions FROM analysis_members) SELECT * FROM selected ORDER BY source_epoch,session_id",include_str!("members.sql")),&[&scope.workspace,&scope.epoch,&scope.id]).await.map_err(storage)?;
    rows.into_iter()
        .map(|row| {
            Ok(EpochMember {
                epoch: row.try_get(0).map_err(storage)?,
                member: super::super::scope::Member {
                    id: row.try_get(1).map_err(storage)?,
                    anchor: row.try_get(2).map_err(storage)?,
                    predecessor: row.try_get(3).map_err(storage)?,
                    gap: row.try_get(4).map_err(storage)?,
                    edge_versions: decode(&row.try_get::<_, String>(5).map_err(storage)?)?,
                },
            })
        })
        .collect()
}

pub(crate) async fn selector(
    tx: &Transaction<'_>,
    scope: &super::super::scope::Scope,
    id: &str,
) -> Result<Option<String>, Error> {
    let rows=tx.query(&format!("WITH {} selected AS (SELECT DISTINCT anchor_id FROM analysis_members WHERE session_id=$4 OR anchor_id=$4 LIMIT 2) SELECT anchor_id FROM selected",include_str!("members.sql")),&[&scope.workspace,&scope.epoch,&scope.id,&id]).await.map_err(storage)?;
    if rows.len() > 1 {
        return Err(Error::InvalidQuery);
    }
    Ok(rows.first().map(|row| row.get(0)))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn keyword_matches(
    tx: &Transaction<'_>,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    q: &ObservationAnalysisQueryV1,
    range: &AnalysisTimeRangeV1,
    population: &Population,
    now: i64,
) -> Result<(BTreeSet<(String, String)>, bool), Error> {
    let keyword = q.query.as_ref().ok_or(Error::InvalidQuery)?;
    if keyword.trim().is_empty()
        || keyword.chars().count() > 256
        || q.view != AnalysisViewV1::Conversations
    {
        return Err(Error::InvalidQuery);
    }
    let needle = hiroute_observation::text_index::fold(keyword.trim()).0;
    let size = needle.chars().count().min(3);
    let grams = hiroute_observation::text_index::literal_search_grams(&needle, size..=size)
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let admitted = capture(tx, store, reader).await?;
    if admitted.epochs != population.epochs {
        return Err(Error::StalePreview);
    }
    let pg: &tokio_postgres::Transaction<'_> = tx;
    let requests = admitted
        .population(
            pg,
            range.effective_from_ms,
            range.effective_to_ms,
            population.watermark,
            None,
            ListParameters {
                epochs: "$2",
                from: "$3",
                to: "$4",
                watermark: "$5",
            },
        )
        .await?;
    let prefix = format!(
        "{} matching_requests AS (SELECT r.*, $9::text[] AS analysis_grams,$10::text AS analysis_needle FROM {} r JOIN observation_query_legacy_session se ON se.workspace=r.workspace AND se.control_epoch=r.control_epoch AND se.session_id=r.session_id WHERE r.workspace=$1 AND {} AND r.started_at_ms>=$3 AND r.started_at_ms<$4 AND r.id<=$5 AND ($6::text IS NULL OR se.agent_id=$6) AND ($7::text IS NULL OR r.plan_id=$7) AND NOT COALESCE({},FALSE)) ",
        requests.prefix, requests.requests, requests.scope, requests.content_deleted
    );
    let rows=tx.query(&(prefix.clone()+"SELECT DISTINCT r.control_epoch,r.session_id FROM matching_requests r JOIN observation_query_content c USING(workspace,control_epoch,request_id) JOIN observation_query_content_chunk b USING(workspace,control_epoch,request_id,content_id) WHERE b.grams @> r.analysis_grams AND strpos(b.folded,r.analysis_needle)>0 AND c.expires_at_ms>$8 AND c.catalog IS NOT NULL AND c.catalog::jsonb->>'state'='complete' AND c.catalog::jsonb->>'kind' NOT IN ('provider_state','reasoning_delta','reasoning_finished')"),
        &[&reader.workspace().as_str(),&admitted.epochs,&range.effective_from_ms,&range.effective_to_ms,&population.watermark,&q.agent_id,&q.plan_id,&now,&grams,&needle]).await.map_err(storage)?;
    let mut matching = BTreeSet::new();
    for row in rows {
        reader.check(now, false, true)?;
        matching.insert((row.get(0), row.get(1)));
    }
    let partial:bool=tx.query_one(&(prefix+"SELECT EXISTS(SELECT 1 FROM matching_requests r JOIN observation_query_content c USING(workspace,control_epoch,request_id) WHERE c.expires_at_ms>$8 AND (c.catalog IS NULL OR(c.catalog::jsonb->>'state'='complete' AND c.catalog::jsonb->>'kind' NOT IN ('provider_state','reasoning_delta','reasoning_finished') AND (c.page::jsonb->>'original_byte_count')::numeric>0 AND NOT EXISTS(SELECT 1 FROM observation_query_content_chunk b WHERE b.workspace=c.workspace AND b.control_epoch=c.control_epoch AND b.request_id=c.request_id AND b.content_id=c.content_id))))"),
        &[&reader.workspace().as_str(),&admitted.epochs,&range.effective_from_ms,&range.effective_to_ms,&population.watermark,&q.agent_id,&q.plan_id,&now,&grams,&needle]).await.map_err(storage)?.get(0);
    Ok((matching, partial))
}

pub(crate) async fn request_population(
    tx: &Transaction<'_>,
    scope: &super::super::scope::Scope,
    from: i64,
    to: i64,
    parameters: ListParameters<'_>,
) -> Result<(String, &'static str, String), Error> {
    let admitted = authorize(tx, scope).await?;
    let pg: &tokio_postgres::Transaction<'_> = tx;
    let population = admitted
        .population(pg, from, to, scope.source_watermark, None, parameters)
        .await?;
    Ok((population.prefix, population.requests, population.scope))
}

pub(crate) fn member_prefix() -> &'static str {
    include_str!("members.sql")
}

pub(crate) async fn source_epochs(
    tx: &Transaction<'_>,
    scope: &super::super::scope::Scope,
    requests: &[String],
) -> Result<BTreeMap<String, String>, Error> {
    let ids = requests.iter().collect::<BTreeSet<_>>();
    let rows=tx.query("SELECT s.request_id,COALESCE(s.source_epoch,s.control_epoch),r.id FROM observation_analysis_source s LEFT JOIN observation_query_request r ON r.workspace=s.workspace AND r.control_epoch=COALESCE(s.source_epoch,s.control_epoch) AND r.request_id=s.request_id AND r.session_id=s.session_id AND r.started_at_ms=s.started_at_ms AND r.id<=$5 WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.scope_id=$3 AND s.request_id=ANY($4)",&[&scope.workspace,&scope.epoch,&scope.id,&requests,&scope.source_watermark]).await.map_err(storage)?;
    let admitted = epochs(scope);
    for row in &rows {
        if row.try_get::<_, Option<i64>>(2).map_err(storage)?.is_none()
            || !admitted.contains(&row.get::<_, String>(1))
        {
            return Err(Error::StalePreview);
        }
    }
    let result = rows
        .into_iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect::<BTreeMap<String, String>>();
    if ids.iter().any(|id| !result.contains_key(id.as_str())) {
        return Err(Error::StalePreview);
    }
    Ok(result)
}

pub(crate) fn validate_anchors(members: &[EpochMember]) -> Result<(), Error> {
    let mut owners = BTreeMap::<&str, &str>::new();
    for captured in members {
        if let Some(owner) = owners.insert(&captured.member.anchor, &captured.epoch)
            && owner != captured.epoch.as_str()
        {
            return Err(Error::Corrupt);
        }
    }
    Ok(())
}
