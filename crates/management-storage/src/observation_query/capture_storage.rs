//! Management-owned limits for optional capture bytes and their retention.
use super::*;
use hiroute_domain::{ObservationCapabilityV1, ObservationPrincipalV1, ObservationReaderContext};
use serde::Serialize;
use tokio_postgres::Transaction;

mod expiry;
pub(crate) use expiry::{cleanup, pending};
pub(super) use expiry::{fork_expired, install, wire_expired};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const MIN_CAPACITY: u64 = 1024 * 1024;
const MAX_CAPACITY: u64 = 1024 * 1024 * 1024 * 1024;

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureCapacityState {
    Available,
    NearCapacity,
    Blocked,
}

#[derive(Debug, Serialize)]
pub struct CaptureStorageStatus {
    pub revision: u64,
    pub capacity_bytes: u64,
    pub retained_bytes: u64,
    pub retention_days: u32,
    pub rejected_captures: u64,
    pub last_rejected_at_ms: Option<i64>,
    pub last_rejected_bytes: Option<u64>,
    pub last_cleanup_at_ms: Option<i64>,
    pub last_cleanup_bytes: u64,
    pub capacity_state: CaptureCapacityState,
    pub cleanup_pending: bool,
}

fn decode(row: &tokio_postgres::Row) -> Result<CaptureStorageStatus, Error> {
    let capacity = u64::try_from(row.get::<_, i64>(1)).map_err(storage)?;
    let retained = u64::try_from(row.get::<_, i64>(2)).map_err(storage)?;
    let rejected = row
        .get::<_, Option<i64>>(6)
        .map(u64::try_from)
        .transpose()
        .map_err(storage)?;
    let remaining = capacity.saturating_sub(retained);
    let state = if retained >= capacity {
        CaptureCapacityState::Blocked
    } else if remaining <= capacity / 10 {
        CaptureCapacityState::NearCapacity
    } else {
        CaptureCapacityState::Available
    };
    Ok(CaptureStorageStatus {
        revision: u64::try_from(row.get::<_, i64>(0)).map_err(storage)?,
        capacity_bytes: capacity,
        retained_bytes: retained,
        retention_days: u32::try_from(row.get::<_, i32>(3)).map_err(storage)?,
        rejected_captures: u64::try_from(row.get::<_, i64>(4)).map_err(storage)?,
        last_rejected_at_ms: row.get(5),
        last_rejected_bytes: rejected,
        last_cleanup_at_ms: row.get(7),
        last_cleanup_bytes: u64::try_from(row.get::<_, i64>(8)).map_err(storage)?,
        capacity_state: state,
        cleanup_pending: false,
    })
}

const SELECT: &str = "SELECT policy_revision,capacity_bytes,retained_bytes,retention_days,rejected_captures,last_rejected_at_ms,last_rejected_bytes,last_cleanup_at_ms,last_cleanup_bytes FROM observation_tier2_usage WHERE workspace=$1 AND control_epoch=$2";

async fn ensure(tx: &Transaction<'_>, workspace: &str, epoch: &str) -> Result<(), Error> {
    tx.execute("INSERT INTO observation_tier2_usage(workspace,control_epoch) VALUES($1,$2) ON CONFLICT DO NOTHING", &[&workspace,&epoch]).await.map_err(storage)?;
    Ok(())
}

impl PgObservationStore {
    fn capture_reader(&self, reader: &ObservationReaderContext, now: i64) -> Result<(), Error> {
        reader.check(now, true, false)?;
        self.check_workspace(reader.workspace())?;
        if reader.allowed_runs().is_some() {
            return Err(Error::Unauthorized);
        }
        Ok(())
    }

    pub(super) fn capture_manager(
        &self,
        reader: &ObservationReaderContext,
        principal: &ObservationPrincipalV1,
        now: i64,
    ) -> Result<(), Error> {
        self.capture_reader(reader, now)?;
        if principal.workspace_id != *reader.workspace()
            || !principal.allows(ObservationCapabilityV1::ManageRetention)
        {
            return Err(Error::Unauthorized);
        }
        Ok(())
    }

    pub fn capture_storage_status(
        &self,
        reader: &ObservationReaderContext,
        now_ms: i64,
    ) -> Result<CaptureStorageStatus, Error> {
        self.capture_reader(reader, now_ms)?;
        let workspace = reader.workspace().to_string();
        let epoch = self.epoch.clone();
        self.bridge
            .run(read_deadline(reader), move |pool| async move {
                let mut db = pool.get_fast().await.map_err(storage)?;
                let tx = db.transaction().await.map_err(storage)?;
                ensure(&tx, &workspace, &epoch).await?;
                let mut value = decode(
                    &tx.query_one(SELECT, &[&workspace, &epoch])
                        .await
                        .map_err(storage)?,
                )?;
                value.cleanup_pending = pending(&tx, &workspace, &epoch, now_ms).await?;
                tx.commit().await.map_err(storage)?;
                Ok(value)
            })
    }

    pub fn set_capture_storage_policy(
        &self,
        reader: &ObservationReaderContext,
        principal: &ObservationPrincipalV1,
        expected_revision: u64,
        capacity_bytes: u64,
        retention_days: u32,
        now_ms: i64,
    ) -> Result<CaptureStorageStatus, Error> {
        self.capture_manager(reader, principal, now_ms)?;
        if !(MIN_CAPACITY..=MAX_CAPACITY).contains(&capacity_bytes)
            || !(1..=7).contains(&retention_days)
        {
            return Err(Error::InvalidQuery);
        }
        let workspace = reader.workspace().to_string();
        let epoch = self.epoch.clone();
        self.bridge.run(read_deadline(reader), move |pool| async move {
            let mut db = pool.get().await.map_err(storage)?;
            let tx = db.transaction().await.map_err(storage)?;
            ingest::lock(&tx, &workspace, &epoch).await.map_err(storage)?;
            ensure(&tx, &workspace, &epoch).await?;
            let current = decode(&tx.query_one(&format!("{SELECT} FOR UPDATE"), &[&workspace,&epoch]).await.map_err(storage)?)?;
            let unchanged = current.capacity_bytes == capacity_bytes && current.retention_days == retention_days;
            if expected_revision != current.revision && !(unchanged && expected_revision.checked_add(1) == Some(current.revision)) {
                return Err(Error::RevisionConflict);
            }
            if !unchanged {
                tx.execute("UPDATE observation_tier2_usage SET capacity_bytes=$3,retention_days=$4,expired_before_ms=GREATEST(expired_before_ms,$5::bigint-retention_days::bigint*86400000,$5::bigint-($4::integer)::bigint*86400000),policy_revision=policy_revision+1 WHERE workspace=$1 AND control_epoch=$2", &[&workspace,&epoch,&(capacity_bytes as i64),&(retention_days as i32),&now_ms]).await.map_err(storage)?;
            }
            tx.execute("UPDATE observation_query_meta SET revision=revision+1,visibility=visibility+1 WHERE workspace=$1 AND control_epoch=$2", &[&workspace,&epoch]).await.map_err(storage)?;
            let mut result = decode(&tx.query_one(SELECT, &[&workspace,&epoch]).await.map_err(storage)?)?;
            result.cleanup_pending = pending(&tx, &workspace, &epoch, now_ms).await?;
            tx.commit().await.map_err(storage)?;
            Ok(result)
        })
    }

    pub fn cleanup_capture_storage(
        &self,
        reader: &ObservationReaderContext,
        principal: &ObservationPrincipalV1,
        expected_revision: u64,
        now_ms: i64,
    ) -> Result<CaptureStorageStatus, Error> {
        self.capture_manager(reader, principal, now_ms)?;
        let workspace = reader.workspace().to_string();
        let epoch = self.epoch.clone();
        self.bridge
            .run(read_deadline(reader), move |pool| async move {
                let mut db = pool.get_fast().await.map_err(storage)?;
                let tx = db.transaction().await.map_err(storage)?;
                ingest::lock(&tx, &workspace, &epoch)
                    .await
                    .map_err(storage)?;
                ensure(&tx, &workspace, &epoch).await?;
                let current = decode(
                    &tx.query_one(SELECT, &[&workspace, &epoch])
                        .await
                        .map_err(storage)?,
                )?;
                if current.revision != expected_revision {
                    return Err(Error::RevisionConflict);
                }
                cleanup(&tx, &workspace, &epoch, now_ms, true).await?;
                let mut result = decode(
                    &tx.query_one(SELECT, &[&workspace, &epoch])
                        .await
                        .map_err(storage)?,
                )?;
                result.cleanup_pending = pending(&tx, &workspace, &epoch, now_ms).await?;
                tx.commit().await.map_err(storage)?;
                Ok(result)
            })
    }
}

/// Called after the failed upload transaction has dropped, so rejection evidence
/// survives its rollback. Contains counts and lengths only, never request bodies.
pub(super) async fn rejected(pool: &PgPool, workspace: &str, epoch: &str, bytes: u64) {
    let Ok(bytes) = i64::try_from(bytes) else {
        return;
    };
    let Some(now) = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|v| i64::try_from(v.as_millis()).ok())
    else {
        return;
    };
    let write = async {
        let db = pool.get_fast().await.map_err(storage)?;
        db.execute("INSERT INTO observation_tier2_usage(workspace,control_epoch,rejected_captures,last_rejected_at_ms,last_rejected_bytes) VALUES($1,$2,1,$3,$4) ON CONFLICT(workspace,control_epoch) DO UPDATE SET rejected_captures=observation_tier2_usage.rejected_captures+1,last_rejected_at_ms=$3,last_rejected_bytes=$4", &[&workspace,&epoch,&now,&bytes]).await.map_err(storage)?;
        Ok::<_, Error>(())
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(1), write).await;
}

/// A capture remains visible only under its original source epoch's current
/// policy and erasure fences, even while physical cleanup is still pending.
/// Callers supply fixed SQL aliases/parameters, never user-provided fragments.
pub(super) fn visible_content_sql(request: &str, content: &str, now: &str) -> String {
    let cutoff = super::content_state::cutoff_sql(request, now);
    format!(
        "{content}.expires_at_ms>{now} AND {request}.started_at_ms>{cutoff} \
         AND NOT EXISTS(\
         SELECT 1 FROM observation_query_tombstone t WHERE (t.workspace,t.control_epoch,t.request_id)=\
         ({request}.workspace,{request}.control_epoch,{request}.request_id)) AND NOT EXISTS(\
         SELECT 1 FROM observation_query_content_tombstone t WHERE (t.workspace,t.control_epoch,t.request_id,t.content_id)=\
         ({content}.workspace,{content}.control_epoch,{content}.request_id,{content}.content_id))"
    )
}

/// A keyword scope cannot outlive the admitted text that selected its members.
/// Numeric arithmetic avoids overflowing a legal original request timestamp.
pub(super) fn content_deadline_sql(request: &str, content: &str) -> String {
    format!(
        "LEAST({content}.expires_at_ms::numeric,{request}.started_at_ms::numeric+\
         COALESCE((SELECT u.retention_days FROM observation_tier2_usage u \
         WHERE u.workspace={request}.workspace AND u.control_epoch={request}.control_epoch),7)::numeric*86400000)"
    )
}

pub(super) async fn cutoff(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    now: i64,
) -> Result<i64, Error> {
    let row = tx.query_opt("SELECT retention_days,expired_before_ms FROM observation_tier2_usage WHERE workspace=$1 AND control_epoch=$2", &[&workspace,&epoch]).await.map_err(storage)?;
    Ok(match row {
        Some(row) => now
            .saturating_sub(i64::from(row.get::<_, i32>(0)) * DAY_MS)
            .max(row.get(1)),
        None => now.saturating_sub(7 * DAY_MS),
    })
}

pub(super) async fn retention_and_cutoff(
    tx: &deadpool_postgres::Transaction<'_>,
    workspace: &str,
    epoch: &str,
    now: i64,
) -> Result<(i64, i64), Error> {
    let stmt = tx
        .prepare_cached(
            "SELECT retention_days,expired_before_ms FROM observation_tier2_usage WHERE workspace=$1 AND control_epoch=$2",
        )
        .await
        .map_err(storage)?;
    let row = tx
        .query_opt(&stmt, &[&workspace, &epoch])
        .await
        .map_err(storage)?;
    Ok(match row {
        Some(row) => {
            let retention = i64::from(row.get::<_, i32>(0)) * DAY_MS;
            let cutoff = now.saturating_sub(retention).max(row.get(1));
            (retention, cutoff)
        }
        None => {
            let retention = 7 * DAY_MS;
            (retention, now.saturating_sub(retention))
        }
    })
}

pub(super) async fn validate_schema(
    client: &impl deadpool_postgres::GenericClient,
    schema: &str,
    allow_absent: bool,
) -> Result<(), PgError> {
    expiry::validate_schema(client, schema, allow_absent).await?;
    let columns = [
        "policy_revision",
        "capacity_bytes",
        "retention_days",
        "rejected_captures",
        "last_rejected_at_ms",
        "last_rejected_bytes",
        "last_cleanup_at_ms",
        "last_cleanup_bytes",
        "expired_before_ms",
    ];
    let count: i64 = client.query_one("SELECT count(*) FROM information_schema.columns WHERE table_schema=$1 AND table_name='observation_tier2_usage' AND column_name=ANY($2)", &[&schema,&columns.as_slice()]).await.map_err(PgError::database)?.get(0);
    if allow_absent && count == 0 {
        return Ok(());
    }
    if count != columns.len() as i64 {
        return Err(PgError::Schema);
    }
    let typed: i64 = client.query_one("SELECT count(*) FROM information_schema.columns WHERE table_schema=$1 AND table_name='observation_tier2_usage' AND column_name=ANY($2) AND data_type=CASE WHEN column_name='retention_days' THEN 'integer' ELSE 'bigint' END AND is_nullable=CASE WHEN column_name IN ('last_rejected_at_ms','last_rejected_bytes','last_cleanup_at_ms') THEN 'YES' ELSE 'NO' END", &[&schema,&columns.as_slice()]).await.map_err(PgError::database)?.get(0);
    if typed == columns.len() as i64 {
        Ok(())
    } else {
        Err(PgError::Schema)
    }
}
