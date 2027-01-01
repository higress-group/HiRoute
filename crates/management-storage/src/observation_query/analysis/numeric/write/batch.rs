//! Small ordered groups keep source extraction bounded without limiting a valid
//! request. An unusually large source is processed alone, as in the scalar path.
use super::*;

const MAX_ROWS: usize = 16;
const SOURCE_BYTES: i64 = 256 * 1024;

pub(super) fn group_len(keys: &[(String, i64)]) -> usize {
    let mut bytes = 0_i64;
    let mut count = 0;
    for (_, size) in keys.iter().take(MAX_ROWS) {
        if count > 0 && bytes.saturating_add(*size) > SOURCE_BYTES {
            break;
        }
        bytes = bytes.saturating_add(*size);
        count += 1;
    }
    count
}

pub(super) async fn apply(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    keys: &[(String, i64)],
    revision: &mut Option<i64>,
) -> Result<(), Error> {
    let ids = keys.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>();
    let source_sql = format!(
        "SELECT r.request_id,r.session_id,r.turn_id,r.started_at_ms,r.finished_at_ms,
                r.plan_id,s.agent_id,r.traffic_kind,r.accepted_ordinal,r.native_model,
                r.valuation,r.billing,{MODEL_FACTS},t.state,r.outcome,r.receipt_id,v.body
         FROM unnest($3::text[]) WITH ORDINALITY AS k(request_id,n)
         JOIN observation_query_request r ON r.workspace=$1 AND r.control_epoch=$2 AND r.request_id=k.request_id
         JOIN observation_query_legacy_session s
           ON (s.workspace,s.control_epoch,s.session_id)=(r.workspace,r.control_epoch,r.session_id)
         LEFT JOIN observation_query_turn_member t
           ON (t.workspace,t.control_epoch,t.request_id)=(r.workspace,r.control_epoch,r.request_id)
         LEFT JOIN observation_query_numeric_version v
           ON (v.workspace,v.control_epoch,v.request_id)=(r.workspace,r.control_epoch,r.request_id)
             AND v.superseded_at IS NULL
         ORDER BY k.n"
    );
    let rows = tx
        .query(
            &tx.prepare_cached(&source_sql).await.map_err(storage)?,
            &[&workspace, &epoch, &ids],
        )
        .await
        .map_err(storage)?;
    // Preserve the scalar query_one failure contract for a missing source.
    // Do not acknowledge the work or turn an unconfirmed commit into DataLoss.
    if rows.len() != ids.len() {
        return Err(Error::Unavailable);
    }
    let mut changed = Vec::new();
    let mut bodies = Vec::new();
    let mut metadata_rows = Vec::new();
    for (id, row) in ids.iter().zip(rows) {
        if row.try_get::<_, &str>(0).map_err(storage)? != *id {
            return Err(Error::Corrupt);
        }
        let input = project(workspace, &row)?;
        let body = encode(&input)?;
        if row.try_get::<_, Option<&str>>(16).map_err(storage)? == Some(body.as_str()) {
            continue;
        }
        changed.push(*id);
        bodies.push(body);
        metadata_rows.push(encode(&metadata(input))?);
    }
    if !changed.is_empty() {
        let e = if let Some(e) = *revision {
            e
        } else {
            let e = tx
                .query_one(
                    &tx.prepare_cached(
                        "UPDATE observation_query_meta SET numeric_revision=numeric_revision+1
                 WHERE workspace=$1 AND control_epoch=$2 RETURNING numeric_revision",
                    )
                    .await
                    .map_err(storage)?,
                    &[&workspace, &epoch],
                )
                .await
                .map_err(storage)?
                .try_get(0)
                .map_err(storage)?;
            *revision = Some(e);
            e
        };
        // Keep these statements sequential. The current-version unique index
        // must see every old interval closed before its replacement is inserted.
        tx.execute(
            &tx.prepare_cached(
                "UPDATE observation_query_numeric_version SET superseded_at=$4
            WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3::text[])
              AND superseded_at IS NULL",
            )
            .await
            .map_err(storage)?,
            &[&workspace, &epoch, &changed, &e],
        )
        .await
        .map_err(storage)?;
        tx.execute(&tx.prepare_cached("INSERT INTO observation_query_numeric_version
            (workspace,control_epoch,request_id,e,projected_ms,body,metadata)
            SELECT $1,$2,id,$4,(floor(extract(epoch FROM clock_timestamp())*1000)::bigint),body,metadata
            FROM unnest($3::text[],$5::text[],$6::text[]) WITH ORDINALITY AS v(id,body,metadata,n)
            ORDER BY n").await.map_err(storage)?, &[&workspace,&epoch,&changed,&e,&bodies,&metadata_rows]).await.map_err(storage)?;
    }
    tx.execute(
        &tx.prepare_cached(
            "DELETE FROM observation_query_numeric_dirty
        WHERE workspace=$1 AND control_epoch=$2 AND request_id=ANY($3::text[])",
        )
        .await
        .map_err(storage)?,
        &[&workspace, &epoch, &ids],
    )
    .await
    .map_err(storage)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_are_bounded_and_large_valid_sources_advance_alone() {
        let keys = (0..40).map(|id| (id.to_string(), 1)).collect::<Vec<_>>();
        assert_eq!(group_len(&keys), MAX_ROWS);
        let keys = vec![
            ("a".into(), SOURCE_BYTES / 2),
            ("b".into(), SOURCE_BYTES / 2),
            ("c".into(), 1),
        ];
        assert_eq!(group_len(&keys), 2);
        let keys = vec![("large".into(), i64::MAX), ("small".into(), 1)];
        assert_eq!(group_len(&keys), 1);
        assert_eq!(group_len(&[]), 0);
    }
}
