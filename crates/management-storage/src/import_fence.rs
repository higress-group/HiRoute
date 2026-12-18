//! A staged offline capture cannot become a serving management database through
//! ordinary process startup. Schemas without an explicit import keep their path.
use crate::{PgError, PgPool};
impl PgPool {
    pub(crate) async fn require_import_cutover(&self) -> Result<(), PgError> {
        let db = self.get().await?;
        let table = format!("{}.offline_import_job", self.config.schema);
        let exists: Option<String> = db
            .query_one("SELECT to_regclass($1)::text", &[&table])
            .await
            .map_err(PgError::database)?
            .get(0);
        if exists.is_none() {
            return Ok(());
        }
        let admitted:bool=db.query_one(&format!("SELECT NOT EXISTS(SELECT 1 FROM \"{}\".offline_import_job WHERE state<>'ready')",self.config.schema),&[]).await.map_err(PgError::database)?.get(0);
        if !admitted {
            return Err(PgError::Schema);
        }
        Ok(())
    }
}
