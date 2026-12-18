//! Migration ownership lasts from preflight through commit on one physical backend.
use crate::{BootstrapReceipt, PgError, PgPool, PgSession, repository::schema};
use deadpool_postgres::Transaction;

// "HiRoute" in a bigint. Advisory locks already have a database namespace.
pub(crate) const MIGRATION_LOCK: i64 = 0x48_69_52_6f_75_74_65;
pub(crate) const CURRENT_CONTROL_VERSION: i32 = 3;

#[derive(Debug, Eq, PartialEq, serde::Serialize)]
pub struct RollbackRange {
    pub installed_version: i32,
    pub minimum_version: i32,
    pub maximum_version: i32,
}

impl RollbackRange {
    pub(crate) fn for_control_version(version: i32) -> Result<Self, PgError> {
        match version {
            1..=3 => Ok(Self {
                installed_version: version,
                minimum_version: version,
                maximum_version: version,
            }),
            _ => Err(PgError::Schema),
        }
    }

    fn admit(self, target: i32) -> Result<Self, PgError> {
        if (self.minimum_version..=self.maximum_version).contains(&target) {
            Ok(self)
        } else {
            Err(PgError::Schema)
        }
    }
}

/// Keep the checkout charged to the pool while it is in use. On every exit,
/// detach and close it, so a cancelled lock request can never reach a later borrower.
pub(crate) struct MigrationSession(Option<PgSession>);

impl Drop for MigrationSession {
    fn drop(&mut self) {
        if let Some(session) = self.0.take() {
            drop(PgSession::take(session));
        }
    }
}

impl MigrationSession {
    pub(crate) async fn begin(&mut self, schema: &str) -> Result<Transaction<'_>, PgError> {
        let session = self.0.as_mut().expect("session retained until drop");
        let tx = session.transaction().await.map_err(PgError::database)?;
        tx.query_one("SELECT pg_advisory_lock($1)", &[&MIGRATION_LOCK])
            .await
            .map_err(PgError::database)?;
        // Jobs built before T16 take one of these narrower transaction locks.
        // Take them in fixed order before inspecting their respective schemas.
        for namespace in ["hiroute-management-bootstrap", "hiroute-control-repository"] {
            tx.query_one(
                "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
                &[&format!("{namespace}:{schema}")],
            )
            .await
            .map_err(PgError::database)?;
        }
        Ok(tx)
    }
}

impl PgPool {
    pub(crate) async fn migration_session(&self) -> Result<MigrationSession, PgError> {
        if self
            .backup_admission
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(PgError::Permission);
        }
        Ok(MigrationSession(Some(self.raw_get().await?)))
    }

    pub async fn bootstrap(&self, runtime_role: &str) -> Result<BootstrapReceipt, PgError> {
        self.migrate(runtime_role, false).await?;
        Ok(BootstrapReceipt {
            schema: self.config.schema.clone(),
            version: 1,
            runtime_role: runtime_role.to_owned(),
        })
    }

    pub async fn bootstrap_control_repository(&self, runtime_role: &str) -> Result<(), PgError> {
        self.migrate(runtime_role, true).await
    }

    async fn migrate(&self, runtime_role: &str, install_control: bool) -> Result<(), PgError> {
        if !crate::config::identifier(runtime_role) || runtime_role == self.config.username {
            return Err(PgError::Configuration);
        }
        let schema = &self.config.schema;
        let mut session = self.migration_session().await?;
        let tx = session.begin(schema).await?;
        let installed = schema::installed(&tx, schema).await?;
        let foundation_exists = foundation_installed(&tx, schema).await?;
        if installed.is_some() && !foundation_exists {
            return Err(PgError::Schema);
        }
        self.install_foundation(&tx, runtime_role).await?;
        require_foundation(&tx, schema).await?;
        if install_control {
            self.install_control(&tx, runtime_role).await?;
            schema::installed(&tx, schema)
                .await?
                .ok_or(PgError::Schema)?
                .admit(CURRENT_CONTROL_VERSION)?;
        }
        tx.commit().await.map_err(PgError::database)
    }

    pub(crate) async fn check_migration_prerequisites(
        &self,
        tx: &Transaction<'_>,
    ) -> Result<(), PgError> {
        require_foundation(tx, &self.config.schema).await?;
        schema::installed(tx, &self.config.schema).await?;
        Ok(())
    }

    /// Check a target binary's control schema version before startup or rollback.
    pub async fn check_rollback(&self, target_version: i32) -> Result<RollbackRange, PgError> {
        self.runtime_schema()
            .await?
            .ok_or(PgError::Schema)?
            .admit(target_version)
    }

    /// Foundation-only installations can be probed before control is provisioned.
    /// Hold the shared lock until both the foundation and control checks finish.
    pub(crate) async fn runtime_schema(&self) -> Result<Option<RollbackRange>, PgError> {
        let mut session = self.get().await?;
        let tx = session
            .build_transaction()
            .read_only(true)
            .start()
            .await
            .map_err(PgError::database)?;
        tx.query_one(
            "SELECT pg_advisory_xact_lock_shared($1)",
            &[&MIGRATION_LOCK],
        )
        .await
        .map_err(PgError::database)?;
        self.check_runtime_role(&tx).await?;
        require_foundation(&tx, &self.config.schema).await?;
        let range = schema::installed(&tx, &self.config.schema).await?;
        tx.commit().await.map_err(PgError::database)?;
        Ok(range)
    }
}

async fn require_foundation(client: &Transaction<'_>, schema: &str) -> Result<(), PgError> {
    if foundation_installed(client, schema).await? {
        Ok(())
    } else {
        Err(PgError::Schema)
    }
}

async fn foundation_installed(client: &Transaction<'_>, schema: &str) -> Result<bool, PgError> {
    let relation = client
        .query_opt(
            "SELECT c.relkind = 'r' FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = $1 AND c.relname = 'management_bootstrap'",
            &[&schema],
        )
        .await
        .map_err(PgError::database)?;
    let Some(row) = relation else {
        return Ok(false);
    };
    if !row.get::<_, bool>(0) || marker_version(client, schema, "management_bootstrap").await? != 1
    {
        return Err(PgError::Schema);
    }
    Ok(true)
}

pub(crate) async fn marker_version(
    client: &Transaction<'_>,
    schema: &str,
    table: &'static str,
) -> Result<i32, PgError> {
    let rows = client
        .query(
            &format!("SELECT singleton, version FROM \"{schema}\".{table} LIMIT 2"),
            &[],
        )
        .await
        .map_err(PgError::database)?;
    match rows.as_slice() {
        [row] if row.try_get::<_, bool>(0).map_err(|_| PgError::Schema)? => {
            row.try_get(1).map_err(|_| PgError::Schema)
        }
        _ => Err(PgError::Schema),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_requires_the_installed_control_version() {
        for version in [1, 2, 3] {
            let range = RollbackRange::for_control_version(version).unwrap();
            assert!(range.admit(version).is_ok());
            assert_eq!(
                RollbackRange::for_control_version(version)
                    .unwrap()
                    .admit(if version == 3 { 2 } else { 3 }),
                Err(PgError::Schema)
            );
        }
        for version in [i32::MIN, 0, 4, i32::MAX] {
            assert_eq!(
                RollbackRange::for_control_version(version),
                Err(PgError::Schema)
            );
        }
    }
}
