//! One closed-target operator lifecycle for restored production owners. Each
//! consumer uses the real reduced runtime role in the same read-only transaction.
use crate::{PgError, PgPool, PgSession, migration::MIGRATION_LOCK};
use hiroute_domain::CanonicalDigest;
use hiroute_domain::WorkspaceId;
use hiroute_observation::DigestAuthority;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryQualification {
    pub prepared: Value,
    pub plan_sha256: String,
    pub runtime_role: String,
}

#[derive(Serialize)]
pub struct RecoveryOwnerReceipt {
    pub owner: &'static str,
    pub complete: bool,
    pub workspace: String,
    pub next_epoch: String,
    pub plan_sha256: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub read_epochs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epoch_inputs_sha256: Option<String>,
    pub evidence: Value,
}

pub(crate) fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, PgError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or(PgError::Configuration)
}

// Matches transition.encoded(): sorted keys, compact separators, ensure_ascii.
// Plans contain integral counters; refusing floating point prevents alternate
// numeric encodings from acquiring the identity of a protected recovery plan.
pub(crate) fn plan_digest(value: &Value) -> Result<String, PgError> {
    fn integers(value: &Value) -> bool {
        match value {
            Value::Number(n) => n.is_i64() || n.is_u64(),
            Value::Array(v) => v.iter().all(integers),
            Value::Object(v) => v.values().all(integers),
            _ => true,
        }
    }
    if !integers(value) {
        return Err(PgError::Configuration);
    }
    let mut canonical = value.clone();
    canonical.sort_all_objects();
    let encoded = serde_json::to_string(&canonical).map_err(|_| PgError::Configuration)?;
    let mut ascii = String::with_capacity(encoded.len());
    use std::fmt::Write;
    for character in encoded.chars() {
        if character >= '\u{7f}' {
            for unit in character.encode_utf16(&mut [0; 2]) {
                write!(&mut ascii, "\\u{unit:04x}").map_err(|_| PgError::Configuration)?;
            }
        } else {
            ascii.push(character);
        }
    }
    Ok(CanonicalDigest::of_bytes(ascii.as_bytes()).as_str()[7..].to_owned())
}

async fn closed(db: &tokio_postgres::Client, username: &str) -> Result<Value, PgError> {
    db.batch_execute("SELECT pg_stat_clear_snapshot()")
        .await
        .map_err(PgError::database)?;
    let row = db.query_one("SELECT current_database(),d.oid::text,(pg_control_system()).system_identifier::text,d.datconnlimit,pg_backend_pid(),(SELECT count(*) FROM pg_stat_activity WHERE datid=d.oid AND pid<>pg_backend_pid() AND backend_type<>'autovacuum worker'),(SELECT count(*) FROM pg_prepared_xacts WHERE database=current_database()),(SELECT array_agg(rolname::text ORDER BY rolname) FROM pg_roles WHERE rolcanlogin AND rolsuper) FROM pg_database d WHERE d.datname=current_database()", &[])
        .await.map_err(PgError::database)?;
    if row.get::<_, i32>(3) != 0
        || row.get::<_, i64>(5) != 0
        || row.get::<_, i64>(6) != 0
        || row.get::<_, Vec<String>>(7) != [username.to_owned()]
    {
        return Err(PgError::Permission);
    }
    Ok(
        json!({"database":row.get::<_,String>(0),"database_oid":row.get::<_,String>(1),
        "system_identifier":row.get::<_,String>(2),"backend_pid":row.get::<_,i32>(4),
        "connection_limit":0,"other_sessions":0,"prepared_transactions":0}),
    )
}

impl PgPool {
    /// Operator-only, on the exact prepared physical target. The one borrowed
    /// connection is always detached and its connection task aborted on exit,
    /// including failure/cancellation. This does not observe server PID exit.
    /// Ordinary readers still call `epochs`, including its readiness gate.
    pub async fn qualify_observation_recovery(
        &self,
        input: &RecoveryQualification,
        authority: &DigestAuthority,
    ) -> Result<RecoveryOwnerReceipt, PgError> {
        self.qualify_recovery_owner(input, Owner::Observation(authority))
            .await
    }

    /// Qualify the installed checkpoint compensation obligations without ACKs,
    /// allocation, ordinary admission or a different operator lifecycle.
    pub async fn qualify_compensation_recovery(
        &self,
        input: &RecoveryQualification,
    ) -> Result<RecoveryOwnerReceipt, PgError> {
        self.qualify_recovery_owner(input, Owner::Obligations).await
    }

    async fn qualify_recovery_owner(
        &self,
        input: &RecoveryQualification,
        owner: Owner<'_>,
    ) -> Result<RecoveryOwnerReceipt, PgError> {
        if self.config.pool_max_size != 1
            || !crate::config::identifier(&input.runtime_role)
            || input.runtime_role == self.config.username
            || input.prepared["phase"] != "prepared"
        {
            return Err(PgError::Configuration);
        }
        let plan = &input.prepared["plan"];
        if plan_digest(plan)? != input.plan_sha256
            || input.prepared["plan_sha256"].as_str() != Some(input.plan_sha256.as_str())
            || field(plan, "schema")? != self.config.schema
        {
            return Err(PgError::Configuration);
        }
        let mut retained = Detached(Some(self.raw_get().await?));
        let db = retained.0.as_mut().ok_or(PgError::Connection)?;
        let identity = closed(db, &self.config.username).await?;
        for key in ["database", "database_oid", "system_identifier"] {
            if identity[key] != plan["target"][key] {
                return Err(PgError::Authentication);
            }
        }
        let locked: bool = db
            .query_one("SELECT pg_try_advisory_lock($1)", &[&MIGRATION_LOCK])
            .await
            .map_err(PgError::database)?
            .get(0);
        if !locked {
            return Err(PgError::Permission);
        }
        let tx = db
            .build_transaction()
            .isolation_level(tokio_postgres::IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(PgError::database)?;
        let recovery = field(plan, "recovery_id")?;
        let journal = tx.query_opt("SELECT receipt::text,readiness IS NULL FROM hiroute_recovery.transitions WHERE side='target' AND recovery_id=$1::text::uuid", &[&recovery])
            .await.map_err(PgError::database)?.ok_or(PgError::Schema)?;
        let actual: Value =
            serde_json::from_str(&journal.get::<_, String>(0)).map_err(|_| PgError::Schema)?;
        if actual != *plan || !journal.get::<_, bool>(1) {
            return Err(PgError::Schema);
        }
        let work =
            WorkspaceId::parse(field(plan, "workspace")?).map_err(|_| PgError::Configuration)?;
        let epoch = field(plan, "next_epoch")?;
        tx.batch_execute(&format!(
            "SET LOCAL search_path=\"{}\",pg_catalog; SET LOCAL ROLE \"{}\"",
            self.config.schema, input.runtime_role
        ))
        .await
        .map_err(PgError::database)?;
        self.check_runtime_role(&tx).await?;
        let context = tx
            .query_one(
                "SELECT current_user::text,current_setting('transaction_read_only')='on'",
                &[],
            )
            .await
            .map_err(PgError::database)?;
        let runtime_role: String = context.get(0);
        let read_only: bool = context.get(1);
        if runtime_role != input.runtime_role || !read_only {
            return Err(PgError::Permission);
        }
        let pg: &tokio_postgres::Transaction<'_> = &tx;
        let state = pg.query_one("SELECT e.recovery_id,e.recovery_ready,w.active_bundle_revision::text FROM gateway_sync_workspaces w JOIN gateway_control_epochs e USING(workspace_id,control_epoch) WHERE w.workspace_id=$1 AND w.control_epoch=$2", &[&work.as_str(),&epoch])
            .await.map_err(PgError::database)?;
        if state.get::<_, Option<String>>(0).as_deref() != Some(recovery)
            || state.get::<_, bool>(1)
            || state.get::<_, Option<String>>(2).is_some()
        {
            return Err(PgError::Schema);
        }
        let (owner_name, read_epochs, epoch_inputs_sha256, proof) = match owner {
            Owner::Observation(authority) => {
                if plan["observation_queries"] != true {
                    return Err(PgError::Schema);
                }
                let (epochs, proof) = crate::observation_query::qualify_recovery_binding(
                    &tx,
                    &self.config.schema,
                    plan,
                    &work,
                    epoch,
                    authority,
                )
                .await?;
                ("observation_read_lineage_bound", epochs, None, proof)
            }
            Owner::Obligations => {
                if plan["epoch_inputs"]["compensation"]["status"] != "staged" {
                    return Err(PgError::Schema);
                }
                let proof =
                    crate::compensation::recovery::qualify_restored_obligations(&tx, plan).await?;
                (
                    "backup_obligations_installed",
                    Vec::new(),
                    Some(plan_digest(&plan["epoch_inputs"])?),
                    proof,
                )
            }
        };
        if proof["normal_admission_refused"] != true {
            return Err(PgError::Permission);
        }
        tx.rollback().await.map_err(PgError::database)?;
        let after = closed(db, &self.config.username).await?;
        if after != identity {
            return Err(PgError::Authentication);
        }
        Ok(RecoveryOwnerReceipt {
            owner: owner_name,
            complete: true,
            workspace: work.to_string(),
            next_epoch: epoch.into(),
            plan_sha256: input.plan_sha256.clone(),
            read_epochs,
            epoch_inputs_sha256,
            evidence: json!({"physical_target":identity,"runtime_role":runtime_role,
                "read_only":read_only,"rollback":true,
                "session_detach_requested":true,"server_backend_exit_verified":false,
                "write_epoch":epoch,"consumer":proof}),
        })
    }
}

enum Owner<'a> {
    Observation(&'a DigestAuthority),
    Obligations,
}

struct Detached(Option<PgSession>);
impl Drop for Detached {
    fn drop(&mut self) {
        if let Some(db) = self.0.take() {
            drop(PgSession::take(db));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn canonical_plan_pin_matches_operator_unicode_and_rejects_float_aliases() {
        let value = json!({"z":"\u{7f}é🦀","a":[true,null,17]});
        assert_eq!(
            plan_digest(&value).unwrap(),
            CanonicalDigest::of_bytes(br#"{"a":[true,null,17],"z":"\u007f\u00e9\ud83e\udd80"}"#)
                .as_str()[7..]
        );
        assert!(plan_digest(&json!({"a":1.0})).is_err());
    }
}
