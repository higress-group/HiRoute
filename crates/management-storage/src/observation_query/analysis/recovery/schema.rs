//! Admit either the complete prior capture shape or the complete additive shape.
use crate::PgError;
use deadpool_postgres::GenericClient;

pub(crate) async fn validate(
    db: &impl GenericClient,
    schema: &str,
    allow_prior: bool,
) -> Result<(), PgError> {
    let table = format!("{schema}.observation_analysis_epoch_member");
    let row = db.query_one("SELECT (SELECT c.relkind::text FROM pg_class c WHERE c.oid=to_regclass($1)),(SELECT data_type FROM information_schema.columns WHERE table_schema=$2 AND table_name='observation_analysis_source' AND column_name='source_epoch'),(SELECT is_nullable FROM information_schema.columns WHERE table_schema=$2 AND table_name='observation_analysis_source' AND column_name='source_epoch')", &[&table, &schema]).await.map_err(PgError::database)?;
    let kind: Option<String> = row.try_get(0).map_err(|_| PgError::Schema)?;
    let source_type: Option<String> = row.try_get(1).map_err(|_| PgError::Schema)?;
    let source_nullable: Option<String> = row.try_get(2).map_err(|_| PgError::Schema)?;
    if kind.is_none() && source_type.is_none() && allow_prior {
        return Ok(());
    }
    if kind.as_deref() != Some("r")
        || source_type.as_deref() != Some("text")
        || source_nullable.as_deref() != Some("YES")
    {
        return Err(PgError::Schema);
    }
    let columns = db.query("SELECT column_name,data_type,is_nullable FROM information_schema.columns WHERE table_schema=$1 AND table_name='observation_analysis_epoch_member' ORDER BY ordinal_position", &[&schema]).await.map_err(PgError::database)?;
    let expected = [
        "workspace",
        "control_epoch",
        "scope_id",
        "source_epoch",
        "session_id",
        "anchor_id",
        "predecessor",
        "gap",
        "edge_versions",
    ];
    if columns.len() != expected.len() {
        return Err(PgError::Schema);
    }
    for (row, name) in columns.iter().zip(expected) {
        let nullable = if matches!(name, "predecessor" | "gap") {
            "YES"
        } else {
            "NO"
        };
        if row.try_get::<_, String>(0).map_err(|_| PgError::Schema)? != name
            || row.try_get::<_, String>(1).map_err(|_| PgError::Schema)? != "text"
            || row.try_get::<_, String>(2).map_err(|_| PgError::Schema)? != nullable
        {
            return Err(PgError::Schema);
        }
    }
    let constraints = db.query_one("SELECT EXISTS(SELECT 1 FROM pg_constraint WHERE conrelid=to_regclass($1) AND contype='p' AND pg_get_constraintdef(oid)='PRIMARY KEY (workspace, control_epoch, scope_id, source_epoch, session_id)'),EXISTS(SELECT 1 FROM pg_constraint WHERE conrelid=to_regclass($1) AND contype='f' AND confrelid=to_regclass($2) AND confdeltype='c' AND conkey=ARRAY[1,2,3]::int2[] AND confkey=ARRAY[1,2,3]::int2[] AND convalidated)", &[&table, &format!("{schema}.observation_analysis_scope")]).await.map_err(PgError::database)?;
    if !constraints.get::<_, bool>(0) || !constraints.get::<_, bool>(1) {
        return Err(PgError::Schema);
    }
    Ok(())
}
