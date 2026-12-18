//! Explicit maintenance for one retained capture. Startup never rewrites history.
use super::*;
use hiroute_domain::{LogicalRequestId, ObservationPrincipalV1, ObservationReaderContext};

impl PgObservationStore {
    /// Convert one current-epoch legacy capture under the content write fence.
    /// Returns true only when a smaller representation committed. A missing or
    /// expired capture, an already compact capture, or no savings is a no-op.
    pub fn compact_upstream_wire_capture(
        &self,
        reader: &ObservationReaderContext,
        principal: &ObservationPrincipalV1,
        request_id: &LogicalRequestId,
        attempt_ordinal: u32,
        now_ms: i64,
    ) -> Result<bool, Error> {
        self.capture_manager(reader, principal, now_ms)?;
        let workspace = reader.workspace().to_string();
        let epoch = self.epoch.clone();
        let request = request_id.to_string();
        let ordinal = i64::from(attempt_ordinal);
        self.bridge.run(read_deadline(reader), move |pool| async move {
            let mut db = pool.get().await.map_err(storage)?;
            let tx = db.transaction().await.map_err(storage)?;
            tx.batch_execute("SET LOCAL synchronous_commit=on").await.map_err(storage)?;
            match fence::content_write(&tx, &workspace, &epoch, &request).await {
                Ok(()) => {}
                Err(Error::NotFound | Error::StalePreview) => return Ok(false),
                Err(error) => return Err(error),
            }
            let cutoff = capture_storage::cutoff(&tx, &workspace, &epoch, now_ms).await?;
            let row = tx.query_opt(
                "SELECT c.body,c.digest FROM observation_upstream_wire c
                 JOIN observation_query_request r USING(workspace,control_epoch,request_id)
                 WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.request_id=$3 AND c.attempt_ordinal=$4
                   AND c.expires_at_ms>$5 AND r.started_at_ms>$6 FOR UPDATE OF c",
                &[&workspace, &epoch, &request, &ordinal, &now_ms, &cutoff],
            ).await.map_err(storage)?;
            let Some(row) = row else { return Ok(false) };
            let body: Vec<u8> = row.get(0);
            let digest: String = row.get(1);
            if codec::is_binary(&body) {
                // Treat an unknown version or corrupt frame as an error.
                let capture = codec::decode(&body, &digest)?;
                codec::require_identity(&capture, &request, attempt_ordinal)?;
                return Ok(false);
            }
            let capture = codec::legacy(&body, &digest)?;
            codec::require_identity(&capture, &request, attempt_ordinal)?;
            let old_len = body.len();
            let encoded = tokio::task::spawn_blocking(move || codec::encode(capture, old_len, &digest))
                .await.map_err(storage)??;
            if encoded.len() >= old_len {
                return Ok(false);
            }
            let saved = (old_len - encoded.len()) as i64;
            let updated = tx.execute(
                "UPDATE observation_upstream_wire SET body=$5
                 WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND attempt_ordinal=$4",
                &[&workspace, &epoch, &request, &ordinal, &encoded],
            ).await.map_err(storage)?;
            if updated != 1 {
                return Err(Error::Corrupt);
            }
            // Existing INSERT/DELETE triggers charge the body length. This is
            // the sole body UPDATE path, so release the difference explicitly
            // in the same transaction, including when already over capacity.
            let changed = tx.execute(
                "UPDATE observation_tier2_usage SET retained_bytes=retained_bytes-$3
                 WHERE workspace=$1 AND control_epoch=$2 AND retained_bytes >= $3",
                &[&workspace, &epoch, &saved],
            ).await.map_err(storage)?;
            if changed != 1 {
                return Err(Error::Corrupt);
            }
            tx.commit().await.map_err(storage)?;
            Ok(true)
        })
    }
}
