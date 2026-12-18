//! Use the normal tombstone population, native-turn SQL and strict request
//! decoder. Evidence contains hashes/counts, never restored request content.
use super::*;
use crate::observation_query::{decode_cursor, encode, encode_cursor, native_turns, queries};
use hiroute_domain::CanonicalDigest;
use serde_json::json;
use tokio_postgres::Transaction;

pub(super) async fn read(
    tx: &Transaction<'_>,
    scope: &ListScope,
    workspace: &WorkspaceId,
    current: &str,
    authority: &DigestAuthority,
) -> Result<Value, PgError> {
    let mut authorities = Vec::new();
    for epoch in scope.epochs.iter().filter(|e| e.as_str() != current) {
        let fingerprint = authority.worker_cursor_signature(
            "postgres-observation-authority/v1",
            encode(&(workspace.as_str(), epoch))
                .map_err(|_| PgError::Schema)?
                .as_bytes(),
        );
        let stored=tx.query_opt("SELECT fingerprint FROM observation_query_authority WHERE workspace=$1 AND control_epoch=$2",&[&workspace.as_str(),&epoch])
            .await.map_err(PgError::database)?.ok_or(PgError::Authentication)?;
        if stored.get::<_, String>(0) != fingerprint {
            return Err(PgError::Authentication);
        }
        authorities.push(epoch);
    }
    let watermark = scope.watermark(tx).await.map_err(|_| PgError::Schema)?;
    let from = 0_i64;
    let to = i64::MAX;
    let population = scope
        .population(
            tx,
            from,
            to,
            watermark,
            None,
            ListParameters {
                epochs: "$2",
                from: "$3",
                to: "$4",
                watermark: "$5",
            },
        )
        .await
        .map_err(|_| PgError::Schema)?;
    let cte = native_turns::scoped_cte(
        &population.prefix,
        population.requests,
        &population.scope,
        "$3",
        "$4",
        "$5",
        "$12",
    );
    let sql = cte
        + &format!(
            include_str!("../../queries/requests.sql"),
            requests = population.requests,
            scope = population.scope,
            comparison = ">",
            order = "ASC"
        );
    let none: Option<String> = None;
    let runs: Option<Vec<String>> = None;
    let rows = tx
        .query(
            &sql,
            &[
                &workspace.as_str(),
                &scope.epochs,
                &from,
                &to,
                &watermark,
                &none,
                &none,
                &none,
                &none,
                &none,
                &none,
                &runs,
                &false,
                &i64::MIN,
                &"",
                &201_i64,
            ],
        )
        .await
        .map_err(PgError::database)?;
    let truncated = rows.len() > 200;
    let mut projected = Vec::new();
    let mut historical = 0_u64;
    for row in rows.iter().take(200) {
        let value = queries::requests::project(row, workspace).map_err(|_| PgError::Schema)?;
        let source=tx.query_one("SELECT control_epoch FROM observation_query_request WHERE workspace=$1 AND control_epoch=ANY($2::text[]) AND request_id=$3",&[&workspace.as_str(),&scope.epochs,&value.request_id])
            .await.map_err(PgError::database)?.get::<_,String>(0);
        historical += u64::from(source != current);
        projected.push(json!({"source_epoch":source,"request_id_sha256":CanonicalDigest::of_bytes(value.request_id.as_bytes()),
            "projection_sha256":CanonicalDigest::of(&value).map_err(|_|PgError::Schema)?}));
    }
    // Cursor signing/verification uses the retained authority and normal codec;
    // this proof is not accepted as an ordinary reader's pagination capability.
    let binding = json!({"workspace":workspace,"epoch":current,"read_epochs":scope.epochs,
        "visibility":scope.visible,"watermark":watermark});
    let token = encode_cursor(authority, &binding).map_err(|_| PgError::Authentication)?;
    let decoded: Value = decode_cursor(authority, &token).map_err(|_| PgError::Authentication)?;
    if decoded != binding {
        return Err(PgError::Authentication);
    }
    let mut populations = Vec::new();
    for epoch in &scope.epochs {
        let row=tx.query_one("SELECT (SELECT count(*) FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2),(SELECT count(*) FROM observation_query_tombstone WHERE workspace=$1 AND control_epoch=$2),(SELECT count(*) FROM observation_query_session_tombstone WHERE workspace=$1 AND control_epoch=$2)",&[&workspace.as_str(),&epoch])
            .await.map_err(PgError::database)?;
        populations.push(json!({"epoch":epoch,"requests":row.get::<_,i64>(0),
            "request_tombstones":row.get::<_,i64>(1),"session_tombstones":row.get::<_,i64>(2)}));
    }
    Ok(
        json!({"adapter":"PgObservationStore/recovery::ListScope/requests::project",
        "authority_epochs_verified":authorities,"cursor_signature_verified":true,
        "source_populations":populations,"projected_historical_requests":historical,
        "request_projection_sample":projected,"sample_limit":200,"sample_truncated":truncated,
        "source_watermark":watermark,"visibility":scope.visible}),
    )
}
