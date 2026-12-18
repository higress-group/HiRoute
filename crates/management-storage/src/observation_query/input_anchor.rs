//! A capture anchor is an occurrence witness. It carries no read authority and
//! does not extend the lifetime of either capture.
use super::*;
use hiroute_domain::{
    ContentCompleteness, ConversationContentDirectionV2, ConversationContentEnvelopeV1,
    LogicalRequestId, MessageInstanceId, ObservationInputAnchorV1, ObservationReaderContext,
    WorkspaceId,
};
use tokio_postgres::Transaction;

pub(super) fn begin(event: &ConversationContentEnvelopeV1) -> Result<Option<String>, Error> {
    if event.direction != ConversationContentDirectionV2::RequestInput {
        return Ok(None);
    }
    // JSON null distinguishes a new Begin without a witness from a pre-upgrade
    // capture. Only the latter can use retained Append evidence.
    encode(&witness(event)).map(Some)
}

pub(super) fn witness(event: &ConversationContentEnvelopeV1) -> Option<&str> {
    event
        .capture
        .as_ref()
        .and_then(|capture| capture.input_anchor_id.as_ref())
        .map(MessageInstanceId::as_str)
}

#[allow(clippy::too_many_arguments)] // Same snapshot, original epoch and retention cut as catalog.
pub(super) async fn read(
    tx: &Transaction<'_>,
    reader: &ObservationReaderContext,
    bound: Option<&WorkspaceId>,
    current: &str,
    epoch: &str,
    request: &LogicalRequestId,
    now: i64,
    cutoff: i64,
) -> Result<(Option<ObservationInputAnchorV1>, bool), Error> {
    let workspace = reader.workspace().as_str();
    let targets = tx
        .query(
            include_str!("input_anchor/target.sql"),
            &[&workspace, &epoch, &request.as_str(), &now, &cutoff],
        )
        .await
        .map_err(storage)?;
    let [target] = targets.as_slice() else {
        return Ok((None, !targets.is_empty()));
    };
    let expected: bool = target.get("expected");
    let Some(occurrence) = target.get::<_, Option<String>>("anchor") else {
        return Ok((None, expected));
    };
    if !target.get::<_, bool>("live") || MessageInstanceId::parse(occurrence.as_str()).is_err() {
        return Ok((None, true));
    }

    let session: &str = target.get("session_id");
    let started: i64 = target.get("started_at_ms");
    let parent: Option<&str> = target.get("parent_root");
    let sources = tx
        .query(
            include_str!("input_anchor/source.sql"),
            &[
                &workspace,
                &epoch,
                &occurrence,
                &now,
                &cutoff,
                &session,
                &started,
                &parent,
                &request.as_str(),
            ],
        )
        .await
        .map_err(storage)?;
    let [source] = sources.as_slice() else {
        return Ok((None, true));
    };
    if !source.get::<_, bool>("live") {
        return Ok((None, true));
    }
    let source = LogicalRequestId::parse(source.get::<_, String>("request_id"))
        .map_err(|_| Error::Corrupt)?;
    let mut partial = false;
    if &source != request {
        // The public source ID must independently resolve to this epoch. The
        // recovery path also applies later deletion barriers to archived data.
        match recovery::target(tx, bound, reader, current, &source, true).await {
            Ok(target) if target.epoch == epoch => {}
            Ok(_) | Err(Error::NotFound | Error::Unauthorized | Error::Corrupt) => {
                return Ok((None, true));
            }
            Err(error) => return Err(error),
        }
        match queries::authorize(tx, reader, epoch, source.as_str(), now).await {
            Ok(()) => {}
            Err(Error::Unauthorized) => return Ok((None, true)),
            Err(error) => return Err(error),
        }
        let state =
            content_state::catalog(tx, workspace, epoch, source.as_str(), current, now).await?;
        if matches!(
            state,
            Some(
                ContentCompleteness::Deleted
                    | ContentCompleteness::Expired
                    | ContentCompleteness::NotCaptured
            )
        ) {
            return Ok((None, true));
        }
        partial = state == Some(ContentCompleteness::Partial);
    }
    Ok((
        Some(ObservationInputAnchorV1 {
            source_request_id: source,
            message_occurrence_id: occurrence,
        }),
        partial,
    ))
}
