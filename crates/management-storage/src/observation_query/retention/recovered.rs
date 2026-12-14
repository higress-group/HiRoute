//! One current deletion may erase the checkpoint epochs authorized for reads.
//! Journals and shared cleanup stay exclusively in the current accounting epoch.
use super::*;

#[derive(Eq, PartialEq, serde::Serialize)]
pub(super) struct Counts {
    pub requests: u64,
    pub content: u64,
    pub rollups: u64,
}

pub(super) async fn scope(
    tx: &Transaction<'_>,
    bound: Option<&WorkspaceId>,
    workspace: &WorkspaceId,
    current: &str,
) -> Result<Vec<String>, Error> {
    match bound {
        Some(bound) if bound != workspace => Err(Error::Unauthorized),
        Some(_) => super::super::recovery::epochs(tx, workspace, current).await,
        None => Ok(vec![current.to_owned()]),
    }
}

pub(super) async fn counts(
    tx: &Transaction<'_>,
    spec: &SessionDeletionSpecV1,
    epochs: &[String],
) -> Result<Counts, Error> {
    let parameters: &[&(dyn tokio_postgres::types::ToSql + Sync)] = &[
        &spec.workspace_id.as_str(),
        &epochs,
        &spec.session_id.as_str(),
    ];
    let requests: i64 = tx
        .query_one(
            "SELECT count(*) FROM observation_query_request \
             WHERE workspace=$1 AND control_epoch=ANY($2::text[]) AND session_id=$3",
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
         WHERE r.workspace=$1 AND r.control_epoch=ANY($2::text[]) AND r.session_id=$3",
            parameters,
        )
        .await
        .map_err(storage)?
        .try_get(0)
        .map_err(storage)?;
    let rollups: i64 = tx
        .query_one(
            "SELECT count(*) FROM observation_query_archive \
             WHERE workspace=$1 AND control_epoch=ANY($2::text[]) AND session_id=$3",
            parameters,
        )
        .await
        .map_err(storage)?
        .try_get(0)
        .map_err(storage)?;
    let mut rollups = u64::try_from(rollups).map_err(storage)?;
    for epoch in epochs {
        rollups = rollups
            .checked_add(
                u64::try_from(
                    super::super::legacy_rollup::count_session(
                        tx,
                        spec.workspace_id.as_str(),
                        epoch,
                        spec.session_id.as_str(),
                    )
                    .await?,
                )
                .map_err(storage)?,
            )
            .ok_or(Error::Corrupt)?;
    }
    if requests == 0 && rollups == 0 {
        let exists: bool = tx
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM observation_query_legacy_session \
             WHERE workspace=$1 AND control_epoch=ANY($2::text[]) AND session_id=$3)",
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
        rollups,
    })
}

pub(super) async fn revision(
    tx: &Transaction<'_>,
    workspace: &WorkspaceId,
    current: &str,
) -> Result<u64, Error> {
    let revision = tx
        .query_opt(
            "SELECT revision FROM observation_query_meta WHERE workspace=$1 AND control_epoch=$2",
            &[&workspace.as_str(), &current],
        )
        .await
        .map_err(storage)?
        .map(|row| row.try_get::<_, i64>(0).map_err(storage))
        .transpose()?
        .unwrap_or(0);
    u64::try_from(revision).map_err(storage)
}

pub(super) fn digest(
    current: &str,
    epochs: &[String],
    spec: &SessionDeletionSpecV1,
    revision: u64,
    through: i64,
    counts: &Counts,
) -> Result<CanonicalDigest, Error> {
    if epochs.len() == 1 {
        return CanonicalDigest::of(&(
            "pg-observation-retention/v1",
            current,
            spec,
            revision,
            through,
        ))
        .map_err(storage);
    }
    CanonicalDigest::of(&(
        "pg-observation-retention/v1",
        current,
        epochs,
        spec,
        revision,
        through,
        counts,
    ))
    .map_err(storage)
}

pub(in super::super) async fn admit(
    tx: &Transaction<'_>,
    current: &str,
    bound: Option<&WorkspaceId>,
    preview: &SessionDeletionPreviewV2,
) -> Result<Vec<String>, Error> {
    let spec = &preview.session.spec;
    let epochs = scope(tx, bound, &spec.workspace_id, current).await?;
    let observed = Counts {
        requests: preview.session.requests,
        content: preview.session.content_instances,
        rollups: preview.session.rollup_contributions,
    };
    let expected = digest(
        current,
        &epochs,
        spec,
        preview.session.store_revision,
        preview.through_ms,
        &observed,
    )?;
    if expected != preview.change_digest
        || preview.session.change_digest != preview.change_digest
        || (epochs.len() > 1
            && (preview.session.turns != 0
                || preview.session.receipts != 0
                || preview.session.value_entries != observed.requests
                || preview.session.tombstones != 0))
    {
        return Err(Error::StalePreview);
    }
    // Every caller uses the persisted lineage order. Current is always last.
    // These locks serialize erasure against readers' ordinary visibility fences
    // and prevent a historical maintenance pass from racing the accepted counts.
    for epoch in &epochs {
        ingest::lock(tx, spec.workspace_id.as_str(), epoch)
            .await
            .map_err(storage)?;
    }
    Ok(epochs)
}

pub(in super::super) async fn verify_snapshot(
    tx: &Transaction<'_>,
    current: &str,
    epochs: &[String],
    preview: &SessionDeletionPreviewV2,
) -> Result<(), Error> {
    let spec = &preview.session.spec;
    if revision(tx, &spec.workspace_id, current).await? != preview.session.store_revision {
        return Err(Error::RevisionConflict);
    }
    if epochs.len() > 1 {
        let observed = counts(tx, spec, epochs).await?;
        if digest(
            current,
            epochs,
            spec,
            preview.session.store_revision,
            preview.through_ms,
            &observed,
        )? != preview.change_digest
        {
            return Err(Error::RevisionConflict);
        }
    }
    Ok(())
}

pub(in super::super) async fn erase(
    tx: &Transaction<'_>,
    current: &str,
    epochs: &[String],
    spec: &SessionDeletionSpecV1,
    through: i64,
    now: i64,
) -> Result<SessionDeletionOutcomeV2, Error> {
    let mut current_outcome = None;
    for epoch in epochs {
        let outcome = super::erase_session_in(tx, spec, epoch, through, now).await?;
        if epoch == current {
            current_outcome = Some(outcome);
        }
    }
    current_outcome.ok_or(Error::Corrupt)
}
