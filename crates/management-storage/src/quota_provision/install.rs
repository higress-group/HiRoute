use super::{PgPool, QuotaProvisionError, companion_schema, identifier};
use crate::PgError;
use deadpool_postgres::GenericClient;

pub(crate) async fn require_schema<C: GenericClient + Sync>(
    db: &C,
    control_schema: &str,
    schema: &str,
) -> Result<(), QuotaProvisionError> {
    let row = db.query_one(
        &format!("SELECT version,control_schema FROM \"{schema}\".quota_provision_meta WHERE singleton=true"),
        &[],
    ).await.map_err(|_| QuotaProvisionError::Schema)?;
    if row
        .try_get::<_, i32>(0)
        .map_err(|_| QuotaProvisionError::Schema)?
        != 1
        || row
            .try_get::<_, String>(1)
            .map_err(|_| QuotaProvisionError::Schema)?
            != control_schema
    {
        return Err(QuotaProvisionError::Schema);
    }
    let guards = db.query_one(
        "SELECT EXISTS(SELECT 1 FROM pg_trigger t JOIN pg_class c ON c.oid=t.tgrelid JOIN pg_namespace n ON n.oid=c.relnamespace JOIN pg_proc p ON p.oid=t.tgfoid JOIN pg_namespace pn ON pn.oid=p.pronamespace WHERE n.nspname=$1 AND c.relname='quota_provision_grants' AND t.tgname='quota_provision_immutable' AND t.tgenabled='O' AND t.tgtype=27 AND NOT t.tgisinternal AND pn.nspname=$1 AND p.proname='quota_provision_immutable'), EXISTS(SELECT 1 FROM pg_proc p JOIN pg_namespace n ON n.oid=p.pronamespace WHERE n.nspname=$1 AND p.proname='quota_lock_workspace' AND p.prosecdef AND p.proconfig @> ARRAY['search_path=pg_catalog'])",
        &[&schema],
    ).await.map_err(|_| QuotaProvisionError::Schema)?;
    if !guards
        .try_get::<_, bool>(0)
        .map_err(|_| QuotaProvisionError::Schema)?
        || !guards
            .try_get::<_, bool>(1)
            .map_err(|_| QuotaProvisionError::Schema)?
    {
        return Err(QuotaProvisionError::Schema);
    }
    Ok(())
}

impl PgPool {
    /// Explicit migration-owner setup. The issuer can INSERT immutable grants,
    /// while the provisioner can only consume their one-way claim marker.
    pub async fn bootstrap_quota_provision(
        &self,
        provisioner_role: &str,
        authorizer_role: &str,
    ) -> Result<(), PgError> {
        if !identifier(provisioner_role)
            || !identifier(authorizer_role)
            || provisioner_role == authorizer_role
            || provisioner_role == self.config.username
            || authorizer_role == self.config.username
        {
            return Err(PgError::Configuration);
        }
        let mut session = self.migration_session().await?;
        let tx = session.begin(&self.config.schema).await?;
        let control = &self.config.schema;
        let schema = companion_schema(control);
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            &[&schema],
        )
        .await
        .map_err(PgError::database)?;
        let owned = tx.query_one(
            "SELECT nspowner=(SELECT oid FROM pg_roles WHERE rolname=current_user) FROM pg_namespace WHERE nspname=$1",
            &[&control],
        ).await.map_err(PgError::database)?;
        if !owned.try_get::<_, bool>(0).map_err(|_| PgError::Schema)? {
            return Err(PgError::Permission);
        }
        let version = tx
            .query_one(
                &format!(
                    "SELECT version FROM \"{control}\".control_repository_meta WHERE singleton=true"
                ),
                &[],
            )
            .await
            .map_err(PgError::database)?;
        if !matches!(
            version.try_get::<_, i32>(0).map_err(|_| PgError::Schema)?,
            2 | crate::migration::CURRENT_CONTROL_VERSION
        ) {
            return Err(PgError::Schema);
        }
        for role in [provisioner_role, authorizer_role] {
            let row = tx.query_opt(
                "SELECT rolsuper OR rolcreatedb OR rolcreaterole OR rolreplication OR rolbypassrls OR EXISTS(SELECT 1 FROM pg_auth_members WHERE member=pg_roles.oid) FROM pg_roles WHERE rolname=$1",
                &[&role],
            ).await.map_err(PgError::database)?.ok_or(PgError::Configuration)?;
            if row.try_get::<_, bool>(0).map_err(|_| PgError::Permission)? {
                return Err(PgError::Permission);
            }
        }
        let existed = tx.query_opt("SELECT nspowner=(SELECT oid FROM pg_roles WHERE rolname=current_user) FROM pg_namespace WHERE nspname=$1", &[&schema])
            .await.map_err(PgError::database)?;
        if let Some(row) = existed {
            if !row.try_get::<_, bool>(0).map_err(|_| PgError::Permission)? {
                return Err(PgError::Permission);
            }
            require_schema(&tx, control, &schema)
                .await
                .map_err(|_| PgError::Schema)?;
            let roles = tx.query_one(
                &format!("SELECT provisioner_role,authorizer_role FROM \"{schema}\".quota_provision_meta WHERE singleton=true"), &[],
            ).await.map_err(PgError::database)?;
            if roles.try_get::<_, String>(0).map_err(|_| PgError::Schema)? != provisioner_role
                || roles.try_get::<_, String>(1).map_err(|_| PgError::Schema)? != authorizer_role
            {
                return Err(PgError::Permission);
            }
            let table = tx
                .query_one(
                    "SELECT to_regclass($1)::text",
                    &[&format!("{schema}.quota_provision_grants")],
                )
                .await
                .map_err(PgError::database)?;
            if table
                .try_get::<_, Option<String>>(0)
                .map_err(|_| PgError::Schema)?
                .is_none()
            {
                return Err(PgError::Schema);
            }
        } else {
            tx.batch_execute(&format!("CREATE SCHEMA \"{schema}\""))
                .await
                .map_err(PgError::database)?;
            let sql = include_str!("schema.sql")
                .replace("{schema}", &format!("\"{schema}\""))
                .replace("{control_schema}", &format!("\"{control}\""));
            tx.batch_execute(&sql).await.map_err(PgError::database)?;
            tx.execute(
                &format!("INSERT INTO \"{schema}\".quota_provision_meta(singleton,version,control_schema,provisioner_role,authorizer_role) VALUES(true,1,$1,$2,$3)"),
                &[&control, &provisioner_role, &authorizer_role],
            ).await.map_err(PgError::database)?;
        }
        tx.batch_execute(
            &include_str!("fresh_period.sql")
                .replace("{schema}", &format!("\"{schema}\""))
                .replace("{control_schema}", &format!("\"{control}\"")),
        )
        .await
        .map_err(PgError::database)?;
        tx.batch_execute(
            &include_str!("retired.sql")
                .replace("{schema}", &format!("\"{schema}\""))
                .replace("{control_schema}", &format!("\"{control}\"")),
        )
        .await
        .map_err(PgError::database)?;
        // Companion objects never inherit the control schema's broad runtime
        // DML defaults. Explicit revocation also covers prior direct grants.
        // Both financial roles call runtime_schema: read its two marker columns
        // without granting repository inputs, protected material or marker DML.
        tx.batch_execute(&format!(r#"
            REVOKE ALL ON SCHEMA "{schema}" FROM PUBLIC,"{provisioner_role}","{authorizer_role}";
            GRANT USAGE ON SCHEMA "{schema}" TO "{provisioner_role}","{authorizer_role}";
            REVOKE ALL ON ALL TABLES IN SCHEMA "{schema}" FROM PUBLIC,"{provisioner_role}","{authorizer_role}";
            REVOKE ALL ON ALL FUNCTIONS IN SCHEMA "{schema}" FROM PUBLIC,"{provisioner_role}","{authorizer_role}";
            GRANT SELECT ON "{schema}".quota_provision_meta TO "{provisioner_role}","{authorizer_role}";
            GRANT SELECT ON "{schema}".quota_provision_grants TO "{provisioner_role}","{authorizer_role}";
            GRANT UPDATE(claimed) ON "{schema}".quota_provision_grants TO "{provisioner_role}";
            GRANT INSERT(grant_id,workspace_id,redis_target,redis_prefix,ledger_address,grant_json,grant_digest)
                ON "{schema}".quota_provision_grants TO "{authorizer_role}";
            GRANT EXECUTE ON FUNCTION "{schema}".quota_lock_workspace(text) TO "{provisioner_role}","{authorizer_role}";
            GRANT EXECUTE ON FUNCTION "{schema}".quota_publish_verified_period(text,text) TO "{provisioner_role}";
            GRANT EXECUTE ON FUNCTION "{schema}".quota_retired_workspace(text,text) TO "{provisioner_role}";
            GRANT USAGE ON SCHEMA "{control}" TO "{provisioner_role}","{authorizer_role}";
            GRANT SELECT(singleton,version) ON "{control}".management_bootstrap TO "{provisioner_role}","{authorizer_role}";
            GRANT SELECT(singleton,version) ON "{control}".control_repository_meta TO "{provisioner_role}","{authorizer_role}";
            GRANT SELECT(workspace_id) ON "{control}".writer_claim TO "{provisioner_role}","{authorizer_role}";
            GRANT SELECT(workspace_id,budget_id,definition_json,definition_digest,owner_operation_id)
                ON "{control}".key_budget_definitions TO "{provisioner_role}","{authorizer_role}";
            GRANT SELECT(workspace_id,operation_id,state,finalization_pending)
                ON "{control}".operations TO "{provisioner_role}","{authorizer_role}";
        "#)).await.map_err(PgError::database)?;
        let sync_present: bool = tx
            .query_one(
                "SELECT to_regclass($1) IS NOT NULL AND to_regclass($2) IS NOT NULL",
                &[
                    &format!("{control}.gateway_sync_workspaces"),
                    &format!("{control}.gateway_control_epochs"),
                ],
            )
            .await
            .map_err(PgError::database)?
            .try_get(0)
            .map_err(|_| PgError::Schema)?;
        if sync_present {
            tx.batch_execute(&format!("GRANT SELECT(workspace_id,control_epoch) ON \"{control}\".gateway_sync_workspaces TO \"{authorizer_role}\"; GRANT SELECT(workspace_id,control_epoch,recovery_ready) ON \"{control}\".gateway_control_epochs TO \"{authorizer_role}\";")).await.map_err(PgError::database)?;
        }
        tx.commit().await.map_err(PgError::database)
    }
}
