//! Immutable publication bytes with one workspace-locked atomic head change.
use super::{PgControlRepository, records::lock_workspace, sql::*};
use deadpool_postgres::GenericClient;
use hiroute_domain::{
    CanonicalDigest, GatewayPublicationRevision, PortErrorCode, PortResult,
    PreparePublicationOutcome, PublicationRecordV1, PublicationRepositoryPort, WorkspaceId,
};

#[derive(Default)]
struct Heads {
    active: Option<GatewayPublicationRevision>,
    prepared: Option<GatewayPublicationRevision>,
}

// PostgreSQL bigint cannot represent the full publication revision domain.
// Numeric values cross the driver as text and retain the exact u64 value.
fn parse_revision(value: String) -> PortResult<GatewayPublicationRevision> {
    value
        .parse()
        .ok()
        .and_then(|value| GatewayPublicationRevision::new(value).ok())
        .ok_or_else(|| corrupt("publication.pg.revision"))
}

async fn heads<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &WorkspaceId,
) -> PortResult<Heads> {
    let row = db
        .query_opt(
            &format!(
                "SELECT active_revision::text,prepared_revision::text
                 FROM \"{schema}\".publication_heads WHERE workspace_id=$1"
            ),
            &[&workspace.as_str()],
        )
        .await
        .map_err(database)?;
    row.map(|row| {
        Ok(Heads {
            active: field::<Option<String>>(&row, 0)?
                .map(parse_revision)
                .transpose()?,
            prepared: field::<Option<String>>(&row, 1)?
                .map(parse_revision)
                .transpose()?,
        })
    })
    .transpose()
    .map(|heads| heads.unwrap_or_default())
}

pub(super) fn decode_record(
    row: &tokio_postgres::Row,
    workspace: &WorkspaceId,
) -> PortResult<PublicationRecordV1> {
    PublicationRecordV1::from_parts(
        workspace.clone(),
        parse_revision(field(row, 0)?)?,
        digest(&field::<String>(row, 1)?)?,
        field(row, 2)?,
    )
    .map_err(|_| corrupt("publication.pg.record"))
}

pub(super) async fn exact_record<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &WorkspaceId,
    revision: GatewayPublicationRevision,
) -> PortResult<Option<(PublicationRecordV1, Option<GatewayPublicationRevision>)>> {
    let row = db
        .query_opt(
            &format!(
                "SELECT publication_revision::text,digest,publication_bytes,
                        expected_active_revision::text
                 FROM \"{schema}\".gateway_publications
                 WHERE workspace_id=$1 AND publication_revision=$2::text::numeric"
            ),
            &[&workspace.as_str(), &revision.get().to_string()],
        )
        .await
        .map_err(database)?;
    row.map(|row| {
        Ok((
            decode_record(&row, workspace)?,
            field::<Option<String>>(&row, 3)?
                .map(parse_revision)
                .transpose()?,
        ))
    })
    .transpose()
}

async fn verify_transition<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    record: &PublicationRecordV1,
    active: Option<GatewayPublicationRevision>,
) -> PortResult<()> {
    if let Some(active) = active {
        let (prior, _) = exact_record(db, schema, &record.workspace_id, active)
            .await?
            .ok_or_else(|| corrupt("publication.pg.active_missing"))?;
        record
            .verify()
            .map_err(|_| corrupt("publication.pg.record"))?
            .validate_transition_from(
                &prior
                    .verify()
                    .map_err(|_| corrupt("publication.pg.active"))?,
            )
            .map_err(|_| conflict("publication.pg.transition"))?;
    }
    Ok(())
}

impl PublicationRepositoryPort for PgControlRepository {
    fn prepare_publication(
        &self,
        record: &PublicationRecordV1,
        expected_active_revision: Option<GatewayPublicationRevision>,
    ) -> PortResult<PreparePublicationOutcome> {
        self.check_workspace(&record.workspace_id)?;
        record
            .verify()
            .map_err(|_| invalid("publication.pg.prepare_record"))?;
        let schema = self.schema().to_owned();
        let record = record.clone();
        self.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("publication.pg.acquire"))?;
            let tx = client.transaction().await.map_err(database)?;
            let outcome = prepare_in(&tx, &schema, &record, expected_active_revision).await?;
            tx.commit().await.map_err(database)?;
            Ok(outcome)
        })
    }

    fn prepared_publication(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<Option<PublicationRecordV1>> {
        self.read_publication_head(workspace, "prepared_revision")
    }

    fn active_publication(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<Option<PublicationRecordV1>> {
        self.read_publication_head(workspace, "active_revision")
    }

    fn last_known_good_publication(
        &self,
        workspace: &WorkspaceId,
    ) -> PortResult<Option<PublicationRecordV1>> {
        self.read_publication_head(workspace, "lkg_revision")
    }

    fn mark_publication_active(
        &self,
        workspace: &WorkspaceId,
        publication_revision: GatewayPublicationRevision,
        digest: &CanonicalDigest,
    ) -> PortResult<()> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        let digest = digest.clone();
        self.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("publication.pg.acquire"))?;
            let tx = client.transaction().await.map_err(database)?;
            activate_in(&tx, &schema, &workspace, publication_revision, &digest).await?;
            tx.commit().await.map_err(database)
        })
    }
}

impl PgControlRepository {
    fn read_publication_head(
        &self,
        workspace: &WorkspaceId,
        column: &'static str,
    ) -> PortResult<Option<PublicationRecordV1>> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        self.run(move |pool| async move {
            let client = pool.get().await.map_err(|_| unavailable("publication.pg.acquire"))?;
            // One statement binds membership and exact bytes to one PG snapshot.
            // The LEFT JOIN exposes a damaged head instead of hiding it as absent.
            let row = client.query_opt(
                &format!(
                    "SELECT p.publication_revision::text,p.digest,p.publication_bytes,h.{column}::text
                     FROM \"{schema}\".publication_heads h
                     LEFT JOIN \"{schema}\".gateway_publications p
                       ON p.workspace_id=h.workspace_id AND p.publication_revision=h.{column}
                     WHERE h.workspace_id=$1"
                ),
                &[&workspace.as_str()],
            ).await.map_err(database)?;
            let Some(row) = row else { return Ok(None); };
            if field::<Option<String>>(&row, 3)?.is_none() {
                return Ok(None);
            }
            decode_record(&row, &workspace).map(Some)
        })
    }
}

pub(super) async fn active_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
) -> PortResult<Option<PublicationRecordV1>> {
    let Some(active) = heads(tx, schema, workspace).await?.active else {
        return Ok(None);
    };
    exact_record(tx, schema, workspace, active)
        .await?
        .map(|(record, _)| record)
        .ok_or_else(|| corrupt("publication.pg.active_missing"))
        .map(Some)
}

/// Trusted publication consumers share the original immutable insertion and
/// head CAS. The caller owns commit so a grant and activation can be atomic.
pub(super) async fn prepare_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    record: &PublicationRecordV1,
    expected_active_revision: Option<GatewayPublicationRevision>,
) -> PortResult<PreparePublicationOutcome> {
    record
        .verify()
        .map_err(|_| invalid("publication.pg.prepare_record"))?;
    lock_workspace(tx, schema, record.workspace_id.as_str()).await?;
    let current = heads(tx, schema, &record.workspace_id).await?;
    if let Some((existing, _)) = exact_record(
        tx,
        schema,
        &record.workspace_id,
        record.publication_revision,
    )
    .await?
    {
        if existing == *record
            && (current.prepared == Some(record.publication_revision)
                || current.active == Some(record.publication_revision))
        {
            return Ok(PreparePublicationOutcome::ExistingSame);
        }
        return Err(conflict("publication.pg.revision_identity"));
    }
    if current.active != expected_active_revision
        || current
            .active
            .is_some_and(|active| active >= record.publication_revision)
    {
        return Err(conflict("publication.pg.expected_active"));
    }
    if current.prepared.is_some() {
        return Err(conflict("publication.pg.pending"));
    }
    verify_transition(tx, schema, record, current.active).await?;
    let revision = record.publication_revision.get().to_string();
    let expected = expected_active_revision.map(|revision| revision.get().to_string());
    tx.execute(&format!("INSERT INTO \"{schema}\".gateway_publications(workspace_id,publication_revision,digest,publication_bytes,expected_active_revision) VALUES($1,$2::text::numeric,$3,$4,$5::text::numeric)"), &[&record.workspace_id.as_str(), &revision, &record.digest.as_str(), &record.bytes.as_slice(), &expected]).await.map_err(database)?;
    tx.execute(&format!("INSERT INTO \"{schema}\".publication_heads(workspace_id,prepared_revision) VALUES($1,$2::text::numeric) ON CONFLICT(workspace_id) DO UPDATE SET prepared_revision=excluded.prepared_revision,updated_at=clock_timestamp()"), &[&record.workspace_id.as_str(), &revision]).await.map_err(database)?;
    Ok(PreparePublicationOutcome::Created)
}

pub(super) async fn activate_in(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    revision: GatewayPublicationRevision,
    expected_digest: &CanonicalDigest,
) -> PortResult<()> {
    lock_workspace(tx, schema, workspace.as_str()).await?;
    let current = heads(tx, schema, workspace).await?;
    let (record, expected) = exact_record(tx, schema, workspace, revision)
        .await?
        .ok_or_else(|| error(PortErrorCode::NotFound, "publication.pg.missing"))?;
    if record.digest != *expected_digest {
        return Err(conflict("publication.pg.activation_digest"));
    }
    if current.active == Some(revision) {
        return Ok(());
    }
    if current.prepared != Some(revision) || current.active != expected {
        return Err(conflict("publication.pg.activation_expected"));
    }
    verify_transition(tx, schema, &record, current.active).await?;
    let changed = tx.execute(&format!("UPDATE \"{schema}\".publication_heads SET lkg_revision=active_revision,active_revision=$2::text::numeric,prepared_revision=NULL,updated_at=clock_timestamp() WHERE workspace_id=$1 AND prepared_revision=$2::text::numeric AND active_revision IS NOT DISTINCT FROM $3::text::numeric"), &[&workspace.as_str(), &revision.get().to_string(), &expected.map(|value| value.get().to_string())]).await.map_err(database)?;
    if changed != 1 {
        return Err(conflict("publication.pg.activation_cas"));
    }
    Ok(())
}
