//! Durable owners are reconciled explicitly; a clock deadline never removes a hold by itself.
use super::*;
use deadpool_postgres::GenericClient;
use std::collections::BTreeSet;

async fn ready<C: GenericClient + Sync>(
    db: &C,
    schema: &str,
    workspace: &WorkspaceId,
) -> PortResult<()> {
    let row = db
        .query_opt(
            &format!("SELECT ready FROM \"{schema}\".plan_version_recovery WHERE workspace_id=$1"),
            &[&workspace.as_str()],
        )
        .await
        .map_err(database)?;
    if row.as_ref().map(|row| field::<bool>(row, 0)).transpose()? != Some(true) {
        return Err(conflict("plans.pg.recovery_required"));
    }
    Ok(())
}
async fn retain(
    db: &Transaction<'_>,
    schema: &str,
    reservation: &VersionReservationV1,
    confirmed: bool,
) -> PortResult<()> {
    reservation
        .owner
        .validate()
        .map_err(|_| invalid("plans.pg.owner"))?;
    if reservation.expires_at_unix <= 0 {
        return Err(invalid("plans.pg.expires"));
    }
    let r = &reservation.reference;
    plans::version(db, schema, r, true).await?;
    let key = encode(&reservation.owner)?;
    let row = db.query_opt(&format!("SELECT plan_id,content_revision,content_digest FROM \"{schema}\".plan_version_holds WHERE workspace_id=$1 AND owner_key=$2"), &[&r.workspace_id.as_str(),&key]).await.map_err(database)?;
    if let Some(row) = row
        && (field::<String>(&row, 0)? != r.plan_id.as_str()
            || unsigned(field(&row, 1)?)? != r.content_revision
            || field::<String>(&row, 2)? != r.content_digest.as_str())
    {
        return Err(conflict("plans.pg.owner_reference"));
    }
    db.execute(&format!("INSERT INTO \"{schema}\".plan_version_holds(workspace_id,owner_key,plan_id,content_revision,content_digest,expires_at,confirmed_owner) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(workspace_id,owner_key) DO UPDATE SET expires_at=greatest(plan_version_holds.expires_at,excluded.expires_at),confirmed_owner=plan_version_holds.confirmed_owner OR excluded.confirmed_owner"), &[&r.workspace_id.as_str(),&key,&r.plan_id.as_str(),&revision(r.content_revision)?,&r.content_digest.as_str(),&reservation.expires_at_unix,&confirmed]).await.map_err(database)?;
    Ok(())
}
impl PgControlRepository {
    pub fn reconcile_plan_versions(
        &self,
        workspace: &WorkspaceId,
        owners: &[VersionReservationV1],
        now: i64,
    ) -> PortResult<()> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        let owners = owners.to_vec();
        self.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_|unavailable("plans.pg.acquire"))?;
            let tx = client.transaction().await.map_err(database)?;
            crate::repository::records::lock_workspace(&tx,&schema,workspace.as_str()).await?;
            // The barrier row serializes reconciliation and acquisition across actors.
            tx.execute(&format!("INSERT INTO \"{schema}\".plan_version_recovery(workspace_id,ready) VALUES($1,false) ON CONFLICT(workspace_id) DO UPDATE SET ready=false"), &[&workspace.as_str()]).await.map_err(database)?;
            tx.batch_execute("SAVEPOINT validate_plan_owners").await.map_err(database)?;
            let result = async {
            let mut keys = BTreeSet::new();
            for owner in &owners {
                if owner.reference.workspace_id != workspace || !keys.insert(encode(&owner.owner)?) { return Err(invalid("plans.pg.owners")); }
                retain(&tx,&schema,owner,true).await?;
            }
            let rows = tx.query(&format!("SELECT owner_key,expires_at,confirmed_owner FROM \"{schema}\".plan_version_holds WHERE workspace_id=$1"), &[&workspace.as_str()]).await.map_err(database)?;
            let mut expired_keys = Vec::new();
            for row in rows {
                let key: String = field(&row, 0)?;
                if !keys.contains(&key)
                    && (field::<bool>(&row, 2)? || field::<i64>(&row, 1)? <= now)
                {
                    expired_keys.push(key);
                }
            }
            if !expired_keys.is_empty() {
                tx.execute(
                    &format!(
                        "DELETE FROM \"{schema}\".plan_version_holds WHERE workspace_id=$1 AND owner_key=ANY($2::text[])"
                    ),
                    &[&workspace.as_str(), &expired_keys],
                )
                .await
                .map_err(database)?;
            }
            Ok::<_,PortError>(())
            }.await;
            if result.is_err() {
                // Preserve the closed barrier while reverting every partial owner change.
                tx.batch_execute("ROLLBACK TO SAVEPOINT validate_plan_owners").await.map_err(database)?;
            } else {
                tx.execute(&format!("UPDATE \"{schema}\".plan_version_recovery SET ready=true WHERE workspace_id=$1"), &[&workspace.as_str()]).await.map_err(database)?;
            }
            tx.commit().await.map_err(database)?;
            result
        })
    }
    pub fn acquire_exact_plan_version(
        &self,
        reservation: &VersionReservationV1,
    ) -> PortResult<PlanVersionV1> {
        self.check_workspace(&reservation.reference.workspace_id)?;
        let schema = self.schema().to_owned();
        let reservation = reservation.clone();
        self.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_|unavailable("plans.pg.acquire"))?;
            let tx = client.transaction().await.map_err(database)?;
            crate::repository::records::lock_workspace(&tx,&schema,reservation.reference.workspace_id.as_str()).await?;
            tx.query_opt(&format!("SELECT ready FROM \"{schema}\".plan_version_recovery WHERE workspace_id=$1 FOR UPDATE"), &[&reservation.reference.workspace_id.as_str()]).await.map_err(database)?;
            ready(&tx,&schema,&reservation.reference.workspace_id).await?;
            let value = plans::version(&tx,&schema,&reservation.reference,true).await?;
            retain(&tx,&schema,&reservation,false).await?;
            tx.commit().await.map_err(database)?; Ok(value)
        })
    }
    pub fn release_plan_version(
        &self,
        workspace: &WorkspaceId,
        owner: &VersionOwnerRefV1,
    ) -> PortResult<()> {
        self.check_workspace(workspace)?;
        owner.validate().map_err(|_| invalid("plans.pg.owner"))?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        let owner = owner.clone();
        self.run(move |pool| async move { let client = pool.get().await.map_err(|_|unavailable("plans.pg.acquire"))?; client.execute(&format!("DELETE FROM \"{schema}\".plan_version_holds WHERE workspace_id=$1 AND owner_key=$2"), &[&workspace.as_str(),&encode(&owner)?]).await.map_err(database)?; Ok(()) })
    }
    pub fn plan_has_retained_versions(
        &self,
        workspace: &WorkspaceId,
        plan: &AgentPlanId,
    ) -> PortResult<bool> {
        self.check_workspace(workspace)?;
        let schema = self.schema().to_owned();
        let workspace = workspace.clone();
        let plan = plan.clone();
        self.run(move |pool| async move {
            let mut client = pool.get().await.map_err(|_|unavailable("plans.pg.acquire"))?;
            let tx = client.build_transaction().isolation_level(tokio_postgres::IsolationLevel::RepeatableRead).read_only(true).start().await.map_err(database)?;
            ready(&tx,&schema,&workspace).await?;
            let row = tx.query_one(&format!("SELECT EXISTS(SELECT 1 FROM \"{schema}\".plan_version_holds WHERE workspace_id=$1 AND plan_id=$2) OR EXISTS(SELECT 1 FROM \"{schema}\".plan_versions WHERE workspace_id=$1 AND plan_id=$2 AND state='prepared')"), &[&workspace.as_str(),&plan.as_str()]).await.map_err(database)?;
            let value = field(&row,0)?; tx.commit().await.map_err(database)?; Ok(value)
        })
    }
}
