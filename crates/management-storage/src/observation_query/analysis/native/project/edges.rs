use super::*;
use hiroute_domain::{NativeCurrentStateV1, NativeSessionStateV1};

pub(super) async fn put(
    tx: &deadpool_postgres::Transaction<'_>,
    epoch: &str,
    event: &NativeContinuationEvidenceV1,
    parent: &str,
    child: &str,
    mut active: bool,
    stamp: &NativeProofObservationV1,
) -> Result<(), Error> {
    let workspace = event.workspace_id.as_str();
    let prev_stmt = tx
        .prepare_cached(
            "SELECT e.active,coalesce(s.body,json_build_object('observer_id',e.observer_id,'sequence',e.sequence::numeric,'observed_at_ms',e.observed_ms,'age_ms',0)::text) FROM observation_query_native_edge e LEFT JOIN observation_query_native_stamp s USING(workspace,control_epoch,parent_id,child_id) WHERE e.workspace=$1 AND e.control_epoch=$2 AND e.parent_id=$3 AND e.child_id=$4 ORDER BY e.revision DESC LIMIT 1",
        )
        .await?;
    let previous = tx
        .query_opt(&prev_stmt, &[&workspace, &epoch, &parent, &child])
        .await?;
    if let Some(row) = previous {
        let was_active: bool = row.get(0);
        let old: NativeProofObservationV1 = decode(&row.get::<_, String>(1))?;
        match order(stamp, &old) {
            Some(Ordering::Less | Ordering::Equal) => return Ok(()),
            None => {
                if !was_active {
                    return Ok(());
                }
                active = false;
            }
            Some(Ordering::Greater) => {}
        }
        if was_active == active {
            return save_stamp(tx, workspace, epoch, parent, child, stamp).await;
        }
    }
    let revision = advance(tx, workspace, epoch).await?;
    let proof = CanonicalDigest::of(&(&stamp.observer_id, stamp.sequence, stamp.observed_at_ms))
        .map_err(|_| Error::DataLoss)?
        .to_string();
    let insert_stmt = tx
        .prepare_cached(
            "INSERT INTO observation_query_native_edge(workspace,control_epoch,revision,parent_id,child_id,active,observer_id,sequence,observed_ms,ingress_ms,request_id,proof_id) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12)",
        )
        .await?;
    tx.execute(
        &insert_stmt,
        &[
            &workspace,
            &epoch,
            &revision,
            &parent,
            &child,
            &active,
            &stamp.observer_id,
            &stamp.sequence.to_string(),
            &stamp.observed_at_ms,
            &event.ingress_at_ms,
            &event.request_id,
            &proof,
        ],
    )
    .await?;
    save_stamp(tx, workspace, epoch, parent, child, stamp).await
}

async fn save_stamp(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    parent: &str,
    child: &str,
    stamp: &NativeProofObservationV1,
) -> Result<(), Error> {
    let body = encode(stamp)?;
    let stmt = tx
        .prepare_cached(
            "INSERT INTO observation_query_native_stamp(workspace,control_epoch,parent_id,child_id,body) VALUES($1,$2,$3,$4,$5) ON CONFLICT(workspace,control_epoch,parent_id,child_id) DO UPDATE SET body=excluded.body",
        )
        .await?;
    tx.execute(&stmt, &[&workspace, &epoch, &parent, &child, &body])
        .await?;
    Ok(())
}

pub(super) async fn incident(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    session: &str,
    outgoing: bool,
) -> Result<Vec<(String, String)>, Error> {
    let stmt = tx
        .prepare_cached(
            "SELECT e.parent_id,e.child_id FROM observation_query_native_edge e WHERE e.workspace=$1 AND e.control_epoch=$2 AND (e.parent_id=$3 OR (NOT $4 AND e.child_id=$3)) AND e.active AND NOT EXISTS(SELECT 1 FROM observation_query_native_edge n WHERE n.workspace=e.workspace AND n.control_epoch=e.control_epoch AND n.parent_id=e.parent_id AND n.child_id=e.child_id AND n.revision>e.revision) ORDER BY e.parent_id,e.child_id",
        )
        .await?;
    Ok(tx
        .query(&stmt, &[&workspace, &epoch, &session, &outgoing])
        .await?
        .into_iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect())
}

pub(super) async fn current_state(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    event: &NativeContinuationEvidenceV1,
    state: &NativeCurrentStateV1,
) -> Result<(), Error> {
    let select_stmt = tx
        .prepare_cached(
            "SELECT body FROM observation_query_native_state WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",
        )
        .await?;
    if let Some(row) = tx
        .query_opt(
            &select_stmt,
            &[&workspace, &epoch, &event.current_session_id],
        )
        .await?
    {
        let old: NativeProofObservationV1 = decode(&row.get::<_, String>(0))?;
        if order(&state.observation, &old) != Some(Ordering::Greater) {
            return Ok(());
        }
    }
    let name = match state.value {
        NativeSessionStateV1::Open => "open",
        NativeSessionStateV1::CompressionClosed => "compression_closed",
        NativeSessionStateV1::OtherClosed => "other_closed",
    };
    let body = encode(&state.observation)?;
    let upsert_stmt = tx
        .prepare_cached(
            "INSERT INTO observation_query_native_state(workspace,control_epoch,session_id,state,body) VALUES($1,$2,$3,$4,$5) ON CONFLICT(workspace,control_epoch,session_id) DO UPDATE SET state=excluded.state,body=excluded.body",
        )
        .await?;
    tx.execute(
        &upsert_stmt,
        &[&workspace, &epoch, &event.current_session_id, &name, &body],
    )
    .await?;
    if state.value != NativeSessionStateV1::CompressionClosed {
        for (parent, child) in
            incident(tx, workspace, epoch, &event.current_session_id, true).await?
        {
            put(tx, epoch, event, &parent, &child, false, &state.observation).await?;
        }
    }
    Ok(())
}

pub(super) async fn state_allows(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    parent: &str,
    stamp: &NativeProofObservationV1,
) -> Result<bool, Error> {
    let stmt = tx
        .prepare_cached(
            "SELECT state,body FROM observation_query_native_state WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3",
        )
        .await?;
    let Some(row) = tx.query_opt(&stmt, &[&workspace, &epoch, &parent]).await? else {
        return Ok(true);
    };
    if row.get::<_, String>(0) == "compression_closed" {
        return Ok(true);
    }
    let old: NativeProofObservationV1 = decode(&row.get::<_, String>(1))?;
    Ok(order(stamp, &old) == Some(Ordering::Greater))
}
