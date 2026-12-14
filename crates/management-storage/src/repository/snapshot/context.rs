use super::*;
use deadpool_postgres::GenericClient;
use hiroute_domain::{
    CanonicalDigest, GatewayPublicationRevision, PublicationRecordV1, RevisionSetV1, WorkspaceId,
};

/// Non-secret optimistic read witness. Every participating writer takes the
/// workspace lock and advances configuration/material/publication identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotStamp {
    pub control_epoch: String,
    pub configuration: RevisionSetV1,
    pub material_revision: u64,
    pub content_capture_enabled: bool,
    pub upstream_capture_enabled: bool,
    pub upstream_capture_limits: hiroute_control_protocol::upstream_capture::UpstreamCaptureLimits,
    pub publication_revision: GatewayPublicationRevision,
    pub publication_digest: CanonicalDigest,
    pub active_bundle_revision: Option<u64>,
    pub key_epoch: u64,
    pub previous_key_epoch: Option<u64>,
    pub previous_read_until_ms: Option<u64>,
}

impl SnapshotStamp {
    /// Compare the complete witness except for the published bundle head.
    pub fn has_same_dependencies(&self, other: &Self) -> bool {
        *self
            == Self {
                active_bundle_revision: self.active_bundle_revision,
                ..other.clone()
            }
    }
}

pub struct SnapshotReadContext {
    pub stamp: SnapshotStamp,
    pub publication: PublicationRecordV1,
}

pub(super) async fn read<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &WorkspaceId,
    key: &SnapshotProtectionKey,
) -> PortResult<SnapshotReadContext> {
    let state = state::read(db, schema, workspace.as_str(), key)
        .await?
        .ok_or_else(|| unavailable("snapshot.workspace.uninitialized"))?;
    let ready = db.query_one(&format!("SELECT recovery_ready FROM \"{schema}\".gateway_control_epochs WHERE workspace_id=$1 AND control_epoch=$2"), &[&workspace.as_str(), &state.epoch]).await.map_err(database)?;
    if !field::<bool>(&ready, 0)? {
        return Err(unavailable("snapshot.recovery.not_fenced"));
    }
    let writer = db
        .query_one(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM \"{schema}\".writer_claim WHERE workspace_id=$1) OR EXISTS(SELECT 1 FROM \"{schema}\".operations WHERE workspace_id=$1 AND finalization_pending)"
            ),
            &[&workspace.as_str()],
        )
        .await
        .map_err(database)?;
    if field::<bool>(&writer, 0)? {
        return Err(unavailable("snapshot.control_writer_pending"));
    }
    let row=db.query_opt(&format!("SELECT p.publication_revision::text,p.digest,p.publication_bytes,h.active_revision::text FROM \"{schema}\".publication_heads h LEFT JOIN \"{schema}\".gateway_publications p ON p.workspace_id=h.workspace_id AND p.publication_revision=h.active_revision WHERE h.workspace_id=$1"),&[&workspace.as_str()]).await.map_err(database)?.ok_or_else(||unavailable("snapshot.publication.no_active"))?;
    if field::<Option<String>>(&row, 3)?.is_none() {
        return Err(unavailable("snapshot.publication.no_active"));
    }
    let publication = PublicationRecordV1::from_parts(
        workspace.clone(),
        GatewayPublicationRevision::new(number(field(&row, 0)?)?)
            .map_err(|_| corrupt("snapshot.publication.revision"))?,
        digest(&field::<String>(&row, 1)?)?,
        field(&row, 2)?,
    )
    .map_err(|_| corrupt("snapshot.publication.record"))?;
    let configuration = super::super::records::revisions(db, schema, workspace.as_str()).await?;
    Ok(SnapshotReadContext {
        stamp: SnapshotStamp {
            control_epoch: state.epoch,
            configuration,
            material_revision: state.material_revision,
            content_capture_enabled: state.content_capture_enabled,
            upstream_capture_enabled: state.upstream_capture_enabled,
            upstream_capture_limits: state.upstream_capture_limits,
            publication_revision: publication.publication_revision,
            publication_digest: publication.digest.clone(),
            active_bundle_revision: state.active,
            key_epoch: state.key_epoch,
            previous_key_epoch: state.previous_key_epoch,
            previous_read_until_ms: state.previous_read_until,
        },
        publication,
    })
}

impl PgGatewaySnapshots {
    /// Fresh PG evidence is mandatory even when the caller has a cached bundle.
    pub fn current_context(&self) -> PortResult<SnapshotReadContext> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().clone();
        let key = self.protection.clone();
        self.repository.run(move |pool| async move {
            let mut client = pool
                .get()
                .await
                .map_err(|_| unavailable("snapshot.pg.acquire"))?;
            let tx = client
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(database)?;
            let result = read(&tx, &schema, &workspace, &key).await?;
            tx.commit().await.map_err(database)?;
            Ok(result)
        })
    }
}
