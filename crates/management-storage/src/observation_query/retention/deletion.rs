//! Single-epoch deletion preview, admission, and retry handling.
use super::*;

struct Counts {
    requests: u64,
    content: u64,
    rollups: u64,
}

async fn counts(
    tx: &Transaction<'_>,
    spec: &SessionDeletionSpecV1,
    epoch: &str,
) -> Result<Counts, Error> {
    let parameters: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[
        &spec.workspace_id.as_str(),
        &epoch,
        &spec.session_id.as_str(),
    ];
    let requests: i64 = tx
        .query_one(
            "SELECT count(*) FROM observation_query_request \
             WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",
            parameters,
        )
        .await
        .map_err(storage)?
        .try_get(0)
        .map_err(storage)?;
    let content: i64 = tx
        .query_one(
            "SELECT count(*) FROM observation_query_content c \
         JOIN observation_query_request r USING(workspace,control_epoch,request_id) \
         WHERE r.workspace=$1 AND r.control_epoch=$2 AND r.session_id=$3",
            parameters,
        )
        .await
        .map_err(storage)?
        .try_get(0)
        .map_err(storage)?;
    let rollups: i64 = tx
        .query_one(
            "SELECT count(*) FROM observation_query_archive \
             WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",
            parameters,
        )
        .await
        .map_err(storage)?
        .try_get(0)
        .map_err(storage)?;
    if requests == 0 && rollups == 0 {
        let exists: bool = tx
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM observation_query_legacy_session \
             WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3)",
                parameters,
            )
            .await
            .map_err(storage)?
            .try_get(0)
            .map_err(storage)?;
        if !exists {
            return Err(Error::NotFound);
        }
    }
    Ok(Counts {
        requests: u64::try_from(requests).map_err(storage)?,
        content: u64::try_from(content).map_err(storage)?,
        rollups: u64::try_from(rollups).map_err(storage)?,
    })
}

async fn revision(
    tx: &Transaction<'_>,
    workspace: &WorkspaceId,
    epoch: &str,
) -> Result<u64, Error> {
    let revision = tx
        .query_opt(
            "SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
            &[&workspace.as_str(), &epoch],
        )
        .await
        .map_err(storage)?
        .map(|row| row.try_get::<_, i64>(0).map_err(storage))
        .transpose()?
        .unwrap_or(0);
    u64::try_from(revision).map_err(storage)
}

fn digest(
    epoch: &str,
    spec: &SessionDeletionSpecV1,
    revision: u64,
    through: i64,
) -> Result<CanonicalDigest, Error> {
    CanonicalDigest::of(&(
        "pg-observation-retention/v1",
        epoch,
        spec,
        revision,
        through,
    ))
    .map_err(storage)
}

pub(in crate::observation_query) async fn admit(
    tx: &Transaction<'_>,
    epoch: &str,
    preview: &SessionDeletionPreviewV2,
) -> Result<(), Error> {
    let spec = &preview.session.spec;
    let expected = digest(
        epoch,
        spec,
        preview.session.store_revision,
        preview.through_ms,
    )?;
    if expected != preview.change_digest || preview.session.change_digest != preview.change_digest {
        return Err(Error::StalePreview);
    }
    ingest::lock(tx, spec.workspace_id.as_str(), epoch)
        .await
        .map_err(storage)
}

pub(in crate::observation_query) async fn verify_snapshot(
    tx: &Transaction<'_>,
    epoch: &str,
    preview: &SessionDeletionPreviewV2,
) -> Result<(), Error> {
    let workspace = &preview.session.spec.workspace_id;
    if revision(tx, workspace, epoch).await? != preview.session.store_revision {
        return Err(Error::RevisionConflict);
    }
    Ok(())
}

impl PgObservationStore {
    pub(in crate::observation_query) fn preview_deletion(
        &self,
        p: &ObservationPrincipalV1,
        spec: &SessionDeletionSpecV1,
        through: i64,
    ) -> Result<SessionDeletionPreviewV2, Error> {
        authorize(p, spec)?;
        self.check_workspace(&spec.workspace_id)?;
        if through < 0 {
            return Err(Error::InvalidQuery);
        }
        let spec = spec.clone();
        let epoch = self.epoch.clone();
        self.bridge.run(None, move |pool| async move {
            let mut db = pool.get_fast().await.map_err(storage)?;
            let tx = db
                .build_transaction()
                .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
                .read_only(true)
                .start()
                .await
                .map_err(storage)?;
            let revision = revision(&tx, &spec.workspace_id, &epoch).await?;
            let counts = counts(&tx, &spec, &epoch).await?;
            let digest = digest(&epoch, &spec, revision, through)?;
            Ok(SessionDeletionPreviewV2 {
                session: SessionDeletionPreviewV1 {
                    spec,
                    store_revision: revision,
                    change_digest: digest.clone(),
                    content_instances: counts.content,
                    turns: 0,
                    requests: counts.requests,
                    receipts: 0,
                    value_entries: counts.requests,
                    rollup_contributions: counts.rollups,
                    tombstones: 0,
                },
                through_ms: through,
                managed_scopes: vec![],
                change_digest: digest,
            })
        })
    }
    pub(in crate::observation_query) fn apply_deletion(
        &self,
        p: &ObservationPrincipalV1,
        preview: &SessionDeletionPreviewV2,
        accepted: &CanonicalDigest,
        now: i64,
    ) -> Result<SessionDeletionOutcomeV2, Error> {
        let spec = &preview.session.spec;
        authorize(p, spec)?;
        self.check_workspace(&spec.workspace_id)?;
        if preview.through_ms < 0 || now < 0 {
            return Err(Error::InvalidQuery);
        }

        if !preview.managed_scopes.is_empty() || accepted != &preview.change_digest {
            return Err(Error::StalePreview);
        }
        if self.deletion_workspace.is_some() {
            return self.apply_distributed_deletion(p, preview, now);
        }
        let spec = spec.clone();
        let epoch = self.epoch.clone();
        let through = preview.through_ms;
        let change_digest = preview.change_digest.to_string();
        let preview = preview.clone();
        self.bridge.run(None,move|pool|async move{
            let mut db=pool.get().await.map_err(storage)?;let tx=db.transaction().await.map_err(storage)?;admit(&tx,&epoch,&preview).await?;
            if let Some(row)=tx.query_opt("SELECT outcome FROM observation_query_delete_job WHERE workspace=$1 AND control_epoch=$2 AND change_digest=$3",&[&spec.workspace_id.as_str(),&epoch,&change_digest]).await.map_err(storage)?{return decode(&row.get::<_,String>(0))}
            verify_snapshot(&tx,&epoch,&preview).await?;
            let outcome=erase_session_in(&tx,&spec,&epoch,through,now).await?;
            tx.execute("INSERT INTO observation_query_delete_job(workspace,control_epoch,change_digest,outcome) VALUES($1,$2,$3,$4)",&[&spec.workspace_id.as_str(),&epoch,&change_digest,&encode(&outcome)?]).await.map_err(storage)?;tx.commit().await.map_err(storage)?;
            Ok(outcome)
        })
    }
}
