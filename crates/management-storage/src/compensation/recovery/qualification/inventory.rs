//! Exact prepare_epoch_inputs inventories and policy projection, all read-only.
use super::*;

pub(super) async fn verify(
    pg: &tokio_postgres::Transaction<'_>,
    inputs: &Inputs,
) -> Result<Value, PgError> {
    let mut proof = serde_json::Map::new();
    for (table, column, expected) in [
        (
            "gateway_deletion_barriers",
            "workspace_id",
            &inputs.deletion_barriers,
        ),
        (
            "gateway_budget_periods",
            "workspace_id",
            &inputs.budget_periods,
        ),
        (
            "deletion_compensation",
            "workspace",
            &inputs.compensation.jobs,
        ),
        (
            "deletion_compensation_replica",
            "workspace",
            &inputs.compensation.replicas,
        ),
    ] {
        let sql = format!(
            "SELECT count(*),encode(sha256(convert_to(coalesce(string_agg(row_hash,E'\\n' ORDER BY row_hash),''),'UTF8')),'hex') FROM (SELECT encode(sha256(convert_to(to_jsonb(t)::text,'UTF8')),'hex') AS row_hash FROM {table} t WHERE {column}=$1 AND control_epoch=$2) source_rows"
        );
        let row = pg
            .query_one(&sql, &[&inputs.workspace_id, &inputs.control_epoch])
            .await
            .map_err(PgError::database)?;
        let actual = Inventory {
            count: u64::try_from(row.get::<_, i64>(0)).map_err(|_| PgError::Schema)?,
            sha256: row.get(1),
        };
        if &actual != expected {
            return Err(PgError::Schema);
        }
        proof.insert(
            table.into(),
            serde_json::to_value(actual).map_err(|_| PgError::Schema)?,
        );
    }
    Ok(Value::Object(proof))
}

pub(super) async fn replicas(
    pg: &tokio_postgres::Transaction<'_>,
    scope: Scope<'_>,
) -> Result<Vec<Value>, PgError> {
    let rows=pg.query("SELECT operation_id,pod_uid,process_epoch,cleared_through FROM deletion_compensation_replica WHERE workspace=$1 AND control_epoch=$2 ORDER BY operation_id,pod_uid,process_epoch",&[&scope.workspace,&scope.control_epoch]).await.map_err(PgError::database)?;
    rows.into_iter().map(|row|{
        let pod:String=row.get(1);let process:String=row.get(2);
        if pod.is_empty()||process.is_empty()||row.get::<_,Option<i64>>(3).is_some(){return Err(PgError::Schema);}
        Ok(json!({"operation_id":row.get::<_,String>(0),"pod_uid":pod,"process_epoch":process,"cleared_through":null}))
    }).collect()
}

pub(super) async fn tombstone_covers(
    pg: &tokio_postgres::Transaction<'_>,
    scope: Scope<'_>,
    operation: &str,
) -> Result<bool, PgError> {
    pg.query_one("SELECT EXISTS(SELECT 1 FROM deletion_compensation c JOIN observation_query_session_tombstone t ON t.workspace=c.workspace AND t.control_epoch=c.control_epoch AND t.session_id=c.session_id AND t.through_ms>=c.through_ms AND (NOT t.content_only OR c.content_only) AND (NOT c.delete_rollups OR t.delete_rollups) WHERE c.workspace=$1 AND c.control_epoch=$2 AND c.operation_id=$3)",&[&scope.workspace,&scope.control_epoch,&operation]).await.map_err(PgError::database)?.try_get(0).map_err(PgError::database)
}
