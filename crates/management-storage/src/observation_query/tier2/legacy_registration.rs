//! Retained pre-Direct grant rows keep their original claim identities. Only the
//! migration owner adapts new Direct writes to that optional historical column.
use crate::PgError;
use deadpool_postgres::Transaction;

pub(super) async fn install(tx: &Transaction<'_>, schema: &str) -> Result<(), PgError> {
    let column = tx
        .query_opt(
            "SELECT data_type='text' AND is_nullable='NO' AND column_default IS NULL
             FROM information_schema.columns WHERE table_schema=$1
             AND table_name='observation_tier2_grant' AND column_name='claim_uid'",
            &[&schema],
        )
        .await
        .map_err(PgError::database)?;
    let Some(column) = column else {
        return Ok(());
    };
    if !column.try_get::<_, bool>(0).map_err(|_| PgError::Schema)? {
        return Err(PgError::Schema);
    }
    tx.batch_execute(
        &include_str!("legacy-registration.sql").replace("{schema}", &format!("\"{schema}\"")),
    )
    .await
    .map_err(PgError::database)
}
