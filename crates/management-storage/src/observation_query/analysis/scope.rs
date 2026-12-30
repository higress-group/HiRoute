//! One durable admitted population; relation and numeric authorities remain separate.
use super::super::{PgObservationStore, decode, decode_cursor, encode, encode_cursor, storage};
use deadpool_postgres::Transaction;
use hiroute_domain::{ObservationQueryError as Error, *};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

pub(super) const LIFETIME_MS: i64 = 3_600_000;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Member {
    pub id: String,
    pub anchor: String,
    pub predecessor: Option<String>,
    pub gap: Option<String>,
    pub edge_versions: Vec<u64>,
}
/// Native resolver output, never client-deserialized authority.
pub(crate) struct Population {
    pub r: u64,
    pub members: Vec<Member>,
    pub used_roots: Vec<(String, String)>,
    pub index_partial: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scope {
    pub id: String,
    pub binding: String,
    pub workspace: String,
    pub epoch: String,
    pub generation: u64,
    pub created_ms: i64,
    pub expires_ms: i64,
    pub range: AnalysisTimeRangeV1,
    pub r: u64,
    pub e: Option<u64>,
    pub p: Option<String>,
    pub basis: Option<AnalysisCostBasisV1>,
    pub currency: Option<String>,
    pub valuation_kind: Option<PriceValuationKindV1>,
    pub reference: Option<String>,
    pub plan: Option<String>,
    pub agent: Option<String>,
    pub initial_session: Option<String>,
    pub initial_request: Option<String>,
    pub keyword_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyword_visibility: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyword_expires_ms: Option<i64>,
    pub used_edges: Vec<u64>,
    pub used_roots: Vec<(String, String)>,
    pub source_count: u64,
    pub source_digest: String,
    pub source_watermark: i64,
    pub source_revision: Option<i64>,
    pub index_partial: bool,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Token {
    schema: String,
    scope: String,
    binding: String,
    epoch: String,
    page: Option<Page>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    query_digest: String,
    offset: u64,
}

pub(crate) fn digest(value: &impl Serialize) -> Result<String, Error> {
    CanonicalDigest::of(value)
        .map(|v| v.to_string())
        .map_err(|_| Error::InvalidQuery)
}
pub(crate) fn token(store: &PgObservationStore, scope: &Scope) -> Result<String, Error> {
    encode_cursor(
        &store.authority,
        &Token {
            schema: "pg-analysis-scope/v1".into(),
            scope: scope.id.clone(),
            binding: scope.binding.clone(),
            epoch: scope.epoch.clone(),
            page: None,
        },
    )
}
pub(crate) fn page_digest(q: &ObservationAnalysisQueryV1, scope: &Scope) -> Result<String, Error> {
    let mut q = q.clone();
    q.cursor = None;
    q.analysis_scope = None;
    q.time = Default::default();
    q.plan_id = q.plan_id.or_else(|| scope.plan.clone());
    q.agent_id = q.agent_id.or_else(|| scope.agent.clone());
    q.basis = q.basis.or(scope.basis);
    q.currency = q.currency.or_else(|| scope.currency.clone());
    q.valuation_kind = q.valuation_kind.or(scope.valuation_kind);
    q.reference_binding_id = q.reference_binding_id.or_else(|| scope.reference.clone());
    q.group_by = Some(q.group_by.unwrap_or_default());
    digest(&q)
}
pub(crate) fn next(
    store: &PgObservationStore,
    scope: &Scope,
    q: &ObservationAnalysisQueryV1,
    offset: u64,
) -> Result<String, Error> {
    encode_cursor(
        &store.authority,
        &Token {
            schema: "pg-analysis-scope/v1".into(),
            scope: scope.id.clone(),
            binding: scope.binding.clone(),
            epoch: scope.epoch.clone(),
            page: Some(Page {
                query_digest: page_digest(q, scope)?,
                offset,
            }),
        },
    )
}
pub(crate) fn pin_numeric(scope: &mut Scope, revision: u64) -> u64 {
    *scope.e.get_or_insert(revision)
}
pub(crate) async fn lock(tx: &Transaction<'_>, workspace: &str, epoch: &str) -> Result<(), Error> {
    super::super::ingest::lock(tx, workspace, epoch)
        .await
        .map_err(storage)
}

const SOURCES: &str = "SELECT r.request_id,r.session_id,r.started_at_ms FROM observation_query_request r JOIN observation_analysis_member m ON m.workspace=r.workspace AND m.control_epoch=r.control_epoch AND m.session_id=r.session_id AND m.scope_id=$3 JOIN observation_query_legacy_session s ON s.workspace=r.workspace AND s.control_epoch=r.control_epoch AND s.session_id=r.session_id WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.started_at_ms>=$4 AND r.started_at_ms<$5 AND ($6::text IS NULL OR r.plan_id=$6) AND ($7::text IS NULL OR s.agent_id=$7) AND ($8::text IS NULL OR r.request_id=$8) AND r.id<=$9 ORDER BY r.request_id";
async fn population(tx: &Transaction<'_>, scope: &Scope) -> Result<(u64, String), Error> {
    let rows = tx
        .query(
            SOURCES,
            &[
                &scope.workspace,
                &scope.epoch,
                &scope.id,
                &scope.range.effective_from_ms,
                &scope.range.effective_to_ms,
                &scope.plan,
                &scope.agent,
                &scope.initial_request,
                &scope.source_watermark,
            ],
        )
        .await
        .map_err(storage)?;
    hash_population_rows(rows).await
}

async fn hash_population_rows(rows: Vec<tokio_postgres::Row>) -> Result<(u64, String), Error> {
    let mut hash = Sha256::new();
    let count = u64::try_from(rows.len()).map_err(storage)?;
    for (index, row) in rows.into_iter().enumerate() {
        // Let the management actor enforce its original absolute deadline even
        // while a valid large scope hashes already-fetched thin source rows.
        if index.is_multiple_of(512) {
            tokio::task::yield_now().await;
        }
        for column in [0, 1] {
            let text: String = row.try_get(column).map_err(storage)?;
            hash.update((text.len() as u64).to_be_bytes());
            hash.update(text.as_bytes());
        }
        hash.update(row.try_get::<_, i64>(2).map_err(storage)?.to_be_bytes());
    }
    Ok((count, format!("{:x}", hash.finalize())))
}
async fn revision(tx: &Transaction<'_>, scope: &Scope) -> Result<i64, Error> {
    let row = tx
        .query_opt(
            "SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
            &[&scope.workspace, &scope.epoch],
        )
        .await
        .map_err(storage)?
        .ok_or(Error::Corrupt)?;
    row.try_get(0).map_err(storage)
}

/// Source validity only; the orchestrator also checks native used-edge/root leases.
pub(crate) async fn check_live(tx: &Transaction<'_>, scope: &Scope, now: i64) -> Result<(), Error> {
    if scope.keyword_digest.is_some() {
        // Old leases did not capture body visibility; their keyword membership
        // cannot be established after an erasure or a time-only expiry.
        if scope.keyword_expires_ms.is_none_or(|expiry| now >= expiry) {
            return Err(Error::StalePreview);
        }
        if scope.keyword_visibility
            != Some(super::super::visibility(tx, &scope.workspace, &scope.epoch).await?)
        {
            return Err(Error::StalePreview);
        }
    }
    if scope.source_revision == Some(revision(tx, scope).await?) {
        return Ok(());
    }
    if population(tx, scope).await? != (scope.source_count, scope.source_digest.clone()) {
        return Err(Error::StalePreview);
    }
    Ok(())
}
pub(crate) async fn members(tx: &Transaction<'_>, scope: &Scope) -> Result<Vec<Member>, Error> {
    let rows=tx.query("SELECT session_id,anchor_id,predecessor,gap,edge_versions FROM observation_analysis_member WHERE workspace=$1 AND control_epoch=$2 AND scope_id=$3 ORDER BY session_id",&[&scope.workspace,&scope.epoch,&scope.id]).await.map_err(storage)?;
    rows.into_iter()
        .map(|r| {
            Ok(Member {
                id: r.try_get(0).map_err(storage)?,
                anchor: r.try_get(1).map_err(storage)?,
                predecessor: r.try_get(2).map_err(storage)?,
                gap: r.try_get(3).map_err(storage)?,
                edge_versions: decode(&r.try_get::<_, String>(4).map_err(storage)?)?,
            })
        })
        .collect()
}
pub(crate) async fn save(tx: &Transaction<'_>, scope: &mut Scope) -> Result<(), Error> {
    let expected = i64::try_from(scope.generation).map_err(|_| Error::Corrupt)?;
    let mut saved = scope.clone();
    saved.generation = scope.generation.checked_add(1).ok_or(Error::Corrupt)?;
    let e = scope.e.map(|v| v.to_string());
    let updated=tx.execute("UPDATE observation_analysis_scope SET body=$4,generation=$5,numeric_revision=$6::text::numeric,price_id=$7 WHERE workspace=$1 AND control_epoch=$2 AND id=$3 AND generation=$8",&[&scope.workspace,&scope.epoch,&scope.id,&encode(&saved)?,&i64::try_from(saved.generation).map_err(|_|Error::Corrupt)?,&e,&scope.p,&expected]).await.map_err(storage)?;
    if updated != 1 {
        return Err(Error::RevisionConflict);
    }
    scope.generation = saved.generation;
    Ok(())
}
async fn keyword_matches(
    tx: &Transaction<'_>,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    q: &ObservationAnalysisQueryV1,
    range: &AnalysisTimeRangeV1,
    now: i64,
) -> Result<(BTreeSet<String>, bool, Option<i64>), Error> {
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
    let deadline = super::super::capture_storage::content_deadline_sql("r", "c");
    let visible = super::super::capture_storage::visible_content_sql("r", "c", "$9");
    let rows=tx.query(&format!("SELECT r.session_id,MIN({deadline})::bigint FROM observation_query_content_chunk b JOIN observation_query_content c USING(workspace,control_epoch,request_id,content_id) JOIN observation_query_request r USING(workspace,control_epoch,request_id) JOIN observation_query_legacy_session s ON s.workspace=r.workspace AND s.control_epoch=r.control_epoch AND s.session_id=r.session_id WHERE b.workspace=$1 AND b.control_epoch=$2 AND b.grams @> $3::text[] AND strpos(b.folded,$4)>0 AND r.started_at_ms>=$5 AND r.started_at_ms<$6 AND ($7::text IS NULL OR s.agent_id=$7) AND ($8::text IS NULL OR r.plan_id=$8) AND {visible} AND c.catalog IS NOT NULL AND c.catalog::jsonb->>'state'='complete' AND c.catalog::jsonb->>'kind' NOT IN ('provider_state','reasoning_delta','reasoning_finished') GROUP BY r.session_id"),&[&reader.workspace().as_str(),&store.epoch,&grams,&needle,&range.effective_from_ms,&range.effective_to_ms,&q.agent_id,&q.plan_id,&now]).await.map_err(storage)?;
    let mut matching = BTreeSet::new();
    let mut expires = None;
    for row in rows {
        reader.check(now, false, true)?;
        matching.insert(row.try_get::<_, String>(0).map_err(storage)?);
        let expiry: i64 = row.try_get(1).map_err(storage)?;
        expires = Some(expires.map_or(expiry, |current: i64| current.min(expiry)));
    }
    let visible = super::super::capture_storage::visible_content_sql("r", "c", "$7");
    let partial:Option<i64>=tx.query_one(&format!("SELECT MIN({deadline})::bigint FROM observation_query_content c JOIN observation_query_request r USING(workspace,control_epoch,request_id) JOIN observation_query_legacy_session s ON s.workspace=r.workspace AND s.control_epoch=r.control_epoch AND s.session_id=r.session_id WHERE c.workspace=$1 AND c.control_epoch=$2 AND r.started_at_ms>=$3 AND r.started_at_ms<$4 AND ($5::text IS NULL OR s.agent_id=$5) AND ($6::text IS NULL OR r.plan_id=$6) AND {visible} AND (c.catalog IS NULL OR(c.catalog::jsonb->>'state'='complete' AND c.catalog::jsonb->>'kind' NOT IN ('provider_state','reasoning_delta','reasoning_finished') AND (c.page::jsonb->>'original_byte_count')::numeric>0 AND NOT EXISTS(SELECT 1 FROM observation_query_content_chunk b WHERE b.workspace=c.workspace AND b.control_epoch=c.control_epoch AND b.request_id=c.request_id AND b.content_id=c.content_id)))"),&[&reader.workspace().as_str(),&store.epoch,&range.effective_from_ms,&range.effective_to_ms,&q.agent_id,&q.plan_id,&now]).await.map_err(storage)?.try_get(0).map_err(storage)?;
    if let Some(expiry) = partial {
        expires = Some(expires.map_or(expiry, |current| current.min(expiry)));
    }
    Ok((matching, partial.is_some(), expires))
}
#[allow(clippy::too_many_arguments)] // Keep admitted range, native population and reader authority explicit.
pub(crate) async fn create(
    tx: &Transaction<'_>,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    q: &ObservationAnalysisQueryV1,
    mut range: AnalysisTimeRangeV1,
    population_input: Population,
    now: i64,
) -> Result<Scope, Error> {
    reader.check(now, q.view.content(), q.query.is_some())?;
    if reader.allowed_runs().is_some() {
        return Err(Error::Unauthorized);
    }
    let expiry = now.checked_add(LIFETIME_MS).ok_or(Error::InvalidQuery)?;
    range.effective_from_ms = range.requested_from_ms.max(
        expiry
            .saturating_sub(hiroute_observation::managed_text::RETENTION_MS)
            .saturating_add(1),
    );
    range.clipped_for_retention = range.effective_from_ms != range.requested_from_ms;
    if range.effective_from_ms >= range.effective_to_ms {
        range.effective_from_ms = range.effective_to_ms;
        range.clipped_for_retention = true;
    }
    let nonce:i64=tx.query_one("INSERT INTO observation_analysis_scope_clock(workspace,control_epoch,scope_sequence) VALUES($1,$2,1) ON CONFLICT(workspace,control_epoch) DO UPDATE SET scope_sequence=observation_analysis_scope_clock.scope_sequence+1 RETURNING scope_sequence",&[&reader.workspace().as_str(),&store.epoch]).await.map_err(storage)?.try_get(0).map_err(storage)?;
    let binding = reader.analysis_scope_binding()?;
    let r = population_input.r;
    let id = digest(&(
        "pg-analysis-scope/v1",
        &store.epoch,
        &binding,
        now,
        &range,
        r,
        q,
        nonce,
    ))?;
    let watermark = tx.query_one("SELECT COALESCE(MAX(id),0) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2", &[&reader.workspace().as_str(), &store.epoch]).await.map_err(storage)?.try_get::<_, i64>(0).map_err(storage)?;
    let mut selected = population_input.members;
    let selected_anchor = q
        .session_id
        .as_ref()
        .map(|requested| {
            let anchors = selected
                .iter()
                .filter(|m| &m.id == requested || &m.anchor == requested)
                .map(|m| m.anchor.clone())
                .collect::<BTreeSet<_>>();
            if anchors.len() != 1 {
                return Err(Error::InvalidQuery);
            }
            anchors.into_iter().next().ok_or(Error::InvalidQuery)
        })
        .transpose()?;
    let mut index_partial = population_input.index_partial;
    let mut keyword_expires_ms = None;
    if q.query.is_some() {
        let (matching, partial, expires) =
            keyword_matches(tx, store, reader, q, &range, now).await?;
        let anchors = selected
            .iter()
            .filter(|m| matching.contains(&m.id))
            .map(|m| m.anchor.clone())
            .collect::<BTreeSet<_>>();
        selected.retain(|m| anchors.contains(&m.anchor));
        index_partial |= partial;
        keyword_expires_ms = Some(expires.unwrap_or(expiry).min(expiry));
    }
    if let Some(anchor) = selected_anchor {
        selected.retain(|m| m.anchor == anchor);
    }
    let mut identities = BTreeSet::new();
    let mut edges = BTreeSet::<u64>::new();
    let mut anchors = BTreeSet::new();
    for member in &selected {
        SessionId::parse(&member.id).map_err(|_| Error::Corrupt)?;
        SessionId::parse(&member.anchor).map_err(|_| Error::Corrupt)?;
        if !identities.insert(member.id.as_str()) {
            return Err(Error::Corrupt);
        }
        anchors.insert(member.anchor.clone());
        edges.extend(member.edge_versions.iter().copied());
    }
    let used_roots = population_input
        .used_roots
        .into_iter()
        .filter(|(root, _)| anchors.contains(root))
        .collect::<Vec<_>>();
    let mut scope = Scope {
        id,
        binding,
        workspace: reader.workspace().to_string(),
        epoch: store.epoch.clone(),
        generation: 0,
        created_ms: now,
        expires_ms: expiry,
        range,
        r,
        e: None,
        p: None,
        basis: q.basis,
        currency: q.currency.clone(),
        valuation_kind: q.valuation_kind,
        reference: q.reference_binding_id.clone(),
        plan: q.plan_id.clone(),
        agent: q.agent_id.clone(),
        initial_session: q.session_id.clone(),
        initial_request: q.request_id.clone(),
        keyword_digest: q
            .query
            .as_ref()
            .map(|text| digest(&hiroute_observation::text_index::fold(text.trim()).0))
            .transpose()?,
        keyword_visibility: if q.query.is_some() {
            Some(super::super::visibility(tx, reader.workspace().as_str(), &store.epoch).await?)
        } else {
            None
        },
        keyword_expires_ms,
        used_edges: edges.into_iter().collect(),
        used_roots,
        source_count: 0,
        source_digest: String::new(),
        source_watermark: watermark,
        source_revision: None,
        index_partial,
    };
    tx.execute("INSERT INTO observation_analysis_scope(workspace,control_epoch,id,body,generation,created_ms,expires_ms) VALUES($1,$2,$3,$4,0,$5,$6)",&[&scope.workspace,&scope.epoch,&scope.id,&encode(&scope)?,&now,&expiry]).await.map_err(storage)?;
    for chunk in selected.chunks(256) {
        reader.check(now, q.view.content(), q.query.is_some())?;
        let mut session_ids = Vec::with_capacity(chunk.len());
        let mut anchor_ids = Vec::with_capacity(chunk.len());
        let mut predecessors = Vec::with_capacity(chunk.len());
        let mut gaps = Vec::with_capacity(chunk.len());
        let mut edge_versions = Vec::with_capacity(chunk.len());
        for member in chunk {
            session_ids.push(member.id.as_str());
            anchor_ids.push(member.anchor.as_str());
            predecessors.push(member.predecessor.as_deref());
            gaps.push(member.gap.as_deref());
            edge_versions.push(encode(&member.edge_versions)?);
        }
        tx.execute(
            "INSERT INTO observation_analysis_member(workspace,control_epoch,scope_id,session_id,anchor_id,predecessor,gap,edge_versions)
             SELECT $1,$2,$3,m.session_id,m.anchor_id,m.predecessor,m.gap,m.edge_versions
             FROM unnest($4::text[],$5::text[],$6::text[],$7::text[],$8::text[])
                  AS m(session_id,anchor_id,predecessor,gap,edge_versions)",
            &[
                &scope.workspace,
                &scope.epoch,
                &scope.id,
                &session_ids,
                &anchor_ids,
                &predecessors,
                &gaps,
                &edge_versions,
            ],
        )
        .await
        .map_err(storage)?;
    }
    let inserted_rows = tx
        .query(
            &format!(
                "WITH inserted AS (
                     INSERT INTO observation_analysis_source(workspace,control_epoch,scope_id,request_id,session_id,started_at_ms)
                     SELECT $1,$2,$3,request_id,session_id,started_at_ms FROM ({SOURCES}) selected
                     RETURNING request_id,session_id,started_at_ms
                 )
                 SELECT request_id,session_id,started_at_ms FROM inserted ORDER BY request_id"
            ),
            &[
                &scope.workspace,
                &scope.epoch,
                &scope.id,
                &scope.range.effective_from_ms,
                &scope.range.effective_to_ms,
                &scope.plan,
                &scope.agent,
                &scope.initial_request,
                &scope.source_watermark,
            ],
        )
        .await
        .map_err(storage)?;
    (scope.source_count, scope.source_digest) = hash_population_rows(inserted_rows).await?;
    scope.source_revision = Some(revision(tx, &scope).await?);
    // The initial row exists only inside this transaction, so it cannot race another scope editor.
    tx.execute("UPDATE observation_analysis_scope SET body=$4 WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&scope.workspace,&scope.epoch,&scope.id,&encode(&scope)?]).await.map_err(storage)?;
    Ok(scope)
}

pub(crate) async fn load(
    tx: &Transaction<'_>,
    store: &PgObservationStore,
    reader: &ObservationReaderContext,
    q: &ObservationAnalysisQueryV1,
    now: i64,
) -> Result<(Scope, u64), Error> {
    reader.check(now, q.view.content(), q.query.is_some())?;
    if reader.allowed_runs().is_some() {
        return Err(Error::Unauthorized);
    }
    let encoded = q
        .cursor
        .as_ref()
        .or(q.analysis_scope.as_ref())
        .ok_or(Error::InvalidQuery)?;
    let token: Token = decode_cursor(&store.authority, encoded)?;
    if q.cursor.is_some() != token.page.is_some() {
        return Err(Error::InvalidQuery);
    }
    if let Some(encoded) = &q.analysis_scope {
        let initial: Token = decode_cursor(&store.authority, encoded)?;
        if initial.schema != token.schema
            || initial.scope != token.scope
            || initial.binding != token.binding
            || initial.epoch != token.epoch
            || initial.page.is_some()
        {
            return Err(Error::InvalidQuery);
        }
    }
    if token.schema != "pg-analysis-scope/v1"
        || token.epoch != store.epoch
        || token.binding != reader.analysis_scope_binding()?
    {
        return Err(Error::StalePreview);
    }
    let row=tx.query_opt("SELECT body,generation,created_ms,expires_ms,numeric_revision::text,price_id FROM observation_analysis_scope WHERE workspace=$1 AND control_epoch=$2 AND id=$3",&[&reader.workspace().as_str(),&store.epoch,&token.scope]).await.map_err(storage)?.ok_or(Error::StalePreview)?;
    let mut scope: Scope = decode(&row.try_get::<_, String>(0).map_err(storage)?)?;
    let e = row
        .try_get::<_, Option<String>>(4)
        .map_err(storage)?
        .map(|v| v.parse::<u64>().map_err(|_| Error::Corrupt))
        .transpose()?;
    if scope.id != token.scope
        || scope.workspace != reader.workspace().as_str()
        || scope.epoch != store.epoch
        || scope.generation
            != u64::try_from(row.try_get::<_, i64>(1).map_err(storage)?)
                .map_err(|_| Error::Corrupt)?
        || scope.created_ms != row.try_get::<_, i64>(2).map_err(storage)?
        || scope.expires_ms != row.try_get::<_, i64>(3).map_err(storage)?
        || scope.e != e
        || scope.p != row.try_get::<_, Option<String>>(5).map_err(storage)?
    {
        return Err(Error::Corrupt);
    }
    if scope.expires_ms <= now || scope.binding != token.binding {
        return Err(Error::StalePreview);
    }

    if !q.time.is_empty()
        || q.plan_id
            .as_ref()
            .is_some_and(|p| Some(p) != scope.plan.as_ref())
        || q.agent_id
            .as_ref()
            .is_some_and(|p| Some(p) != scope.agent.as_ref())
        || q.basis
            .is_some_and(|b| scope.basis.is_some_and(|old| b != old))
        || q.currency
            .as_ref()
            .is_some_and(|v| scope.currency.as_ref().is_some_and(|old| v != old))
        || q.valuation_kind
            .is_some_and(|v| scope.valuation_kind.is_some_and(|old| v != old))
        || q.reference_binding_id
            .as_ref()
            .is_some_and(|v| scope.reference.as_ref().is_some_and(|old| v != old))
    {
        return Err(Error::InvalidQuery);
    }
    if let Some(keyword) = &q.query
        && Some(digest(
            &hiroute_observation::text_index::fold(keyword.trim()).0,
        )?) != scope.keyword_digest
    {
        return Err(Error::InvalidQuery);
    }
    if let Some(initial) = &scope.initial_session
        && let Some(requested) = &q.session_id
    {
        let allowed:bool=tx.query_one("SELECT EXISTS(SELECT 1 FROM observation_analysis_member a JOIN observation_analysis_member b ON b.workspace=a.workspace AND b.control_epoch=a.control_epoch AND b.scope_id=a.scope_id AND b.anchor_id=a.anchor_id WHERE a.workspace=$1 AND a.control_epoch=$2 AND a.scope_id=$3 AND a.session_id=$4 AND (b.session_id=$5 OR b.anchor_id=$5))",&[&scope.workspace,&scope.epoch,&scope.id,&initial,&requested]).await.map_err(storage)?.try_get(0).map_err(storage)?;
        if !allowed {
            return Err(Error::InvalidQuery);
        }
    }
    if q.request_id
        .as_ref()
        .is_some_and(|id| scope.initial_request.as_ref().is_some_and(|old| id != old))
    {
        return Err(Error::InvalidQuery);
    }
    let offset = if let Some(page) = token.page {
        if page.query_digest != page_digest(q, &scope)? {
            return Err(Error::InvalidQuery);
        }
        page.offset
    } else {
        0
    };
    check_live(tx, &scope, now).await?;
    scope.source_revision = Some(revision(tx, &scope).await?);
    Ok((scope, offset))
}

#[cfg(test)]
#[path = "scope_tests.rs"]
mod tests;
