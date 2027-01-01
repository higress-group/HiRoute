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

fn state_and_fence_sql(schema: &str) -> String {
    format!(
        "SELECT {cols}, e.recovery_ready,
                (EXISTS(SELECT 1 FROM \"{schema}\".writer_claim WHERE workspace_id=$1)
                 OR EXISTS(SELECT 1 FROM \"{schema}\".operations WHERE workspace_id=$1 AND finalization_pending))
         FROM \"{schema}\".gateway_sync_workspaces w
         LEFT JOIN \"{schema}\".gateway_control_epochs e
           ON e.workspace_id = w.workspace_id AND e.control_epoch = w.control_epoch
         WHERE w.workspace_id = $1",
        cols = state::SELECT_COLUMNS
    )
}

fn decode_fenced_state_row(
    row: &tokio_postgres::Row,
    key: &SnapshotProtectionKey,
) -> PortResult<state::State> {
    let state = state::decode_row(row, key)?;
    if field::<Option<bool>>(row, 13)? != Some(true) {
        return Err(unavailable("snapshot.recovery.not_fenced"));
    }
    if field::<bool>(row, 14)? {
        return Err(unavailable("snapshot.control_writer_pending"));
    }
    Ok(state)
}

fn make_stamp(
    state: &state::State,
    configuration: RevisionSetV1,
    publication_revision: GatewayPublicationRevision,
    publication_digest: CanonicalDigest,
) -> SnapshotStamp {
    SnapshotStamp {
        control_epoch: state.epoch.clone(),
        configuration,
        material_revision: state.material_revision,
        content_capture_enabled: state.content_capture_enabled,
        upstream_capture_enabled: state.upstream_capture_enabled,
        upstream_capture_limits: state.upstream_capture_limits,
        publication_revision,
        publication_digest,
        active_bundle_revision: state.active,
        key_epoch: state.key_epoch,
        previous_key_epoch: state.previous_key_epoch,
        previous_read_until_ms: state.previous_read_until,
    }
}

/// Fast path for SyncConfig: combines workspace state, control-plane fence,
/// and active publication metadata into one query without reading or hashing
/// `publication_bytes`.
pub(super) async fn read_stamp_and_state(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &WorkspaceId,
    key: &SnapshotProtectionKey,
    configuration_target: u64,
) -> PortResult<(SnapshotStamp, state::State)> {
    let stmt = tx
        .prepare_cached(&format!(
            "SELECT {cols}, e.recovery_ready,
                    (EXISTS(SELECT 1 FROM \"{schema}\".writer_claim WHERE workspace_id=$1)
                     OR EXISTS(SELECT 1 FROM \"{schema}\".operations WHERE workspace_id=$1 AND finalization_pending)),
                    h.active_revision::text, p.publication_revision::text, p.digest
             FROM \"{schema}\".gateway_sync_workspaces w
             LEFT JOIN \"{schema}\".gateway_control_epochs e
               ON e.workspace_id = w.workspace_id AND e.control_epoch = w.control_epoch
             LEFT JOIN \"{schema}\".publication_heads h
               ON h.workspace_id = w.workspace_id
             LEFT JOIN \"{schema}\".gateway_publications p
               ON p.workspace_id = h.workspace_id AND p.publication_revision = h.active_revision
             WHERE w.workspace_id = $1",
            cols = state::SELECT_COLUMNS
        ))
        .await
        .map_err(database)?;
    let row = tx
        .query_opt(&stmt, &[&workspace.as_str()])
        .await
        .map_err(database)?
        .ok_or_else(|| unavailable("snapshot.workspace.uninitialized"))?;
    let state = decode_fenced_state_row(&row, key)?;
    if field::<Option<String>>(&row, 15)?.is_none() {
        return Err(unavailable("snapshot.publication.no_active"));
    }
    let publication_revision = GatewayPublicationRevision::new(number(field(&row, 16)?)?)
        .map_err(|_| corrupt("snapshot.publication.revision"))?;
    let publication_digest = digest(&field::<String>(&row, 17)?)?;
    let configuration = RevisionSetV1 {
        target: configuration_target,
        dependencies: std::collections::BTreeMap::new(),
    };
    let stamp = make_stamp(
        &state,
        configuration,
        publication_revision,
        publication_digest,
    );
    Ok((stamp, state))
}

pub(super) async fn read_publication<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &WorkspaceId,
) -> PortResult<PublicationRecordV1> {
    let row = db
        .query_opt(
            &format!(
                "SELECT p.publication_revision::text,p.digest,p.publication_bytes,h.active_revision::text \
                 FROM \"{schema}\".publication_heads h \
                 LEFT JOIN \"{schema}\".gateway_publications p \
                   ON p.workspace_id=h.workspace_id AND p.publication_revision=h.active_revision \
                 WHERE h.workspace_id=$1"
            ),
            &[&workspace.as_str()],
        )
        .await
        .map_err(database)?
        .ok_or_else(|| unavailable("snapshot.publication.no_active"))?;
    if field::<Option<String>>(&row, 3)?.is_none() {
        return Err(unavailable("snapshot.publication.no_active"));
    }
    PublicationRecordV1::from_parts(
        workspace.clone(),
        GatewayPublicationRevision::new(number(field(&row, 0)?)?)
            .map_err(|_| corrupt("snapshot.publication.revision"))?,
        digest(&field::<String>(&row, 1)?)?,
        field(&row, 2)?,
    )
    .map_err(|_| corrupt("snapshot.publication.record"))
}

pub(super) async fn read<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &WorkspaceId,
    key: &SnapshotProtectionKey,
) -> PortResult<SnapshotReadContext> {
    let state_row = db
        .query_opt(&state_and_fence_sql(schema), &[&workspace.as_str()])
        .await
        .map_err(database)?
        .ok_or_else(|| unavailable("snapshot.workspace.uninitialized"))?;
    let state = decode_fenced_state_row(&state_row, key)?;
    let publication = read_publication(db, schema, workspace).await?;
    let configuration = super::super::records::revisions(db, schema, workspace.as_str()).await?;
    let stamp = make_stamp(
        &state,
        configuration,
        publication.publication_revision,
        publication.digest.clone(),
    );
    Ok(SnapshotReadContext { stamp, publication })
}

impl PgGatewaySnapshots {
    /// Fresh PG evidence is mandatory even when the caller has a cached bundle.
    pub fn current_context(&self) -> PortResult<SnapshotReadContext> {
        let schema = self.repository.schema().to_owned();
        let workspace = self.workspace().clone();
        let key = self.protection.clone();
        self.repository.run(move |pool| async move {
            let mut client = pool.get().await.map_err(acquire_error)?;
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
