//! Internal consumer receipts for the experimental Redis billing channel.
//! Only trusted Management appenders may create the authenticated payload.
use super::ReportError;
use crate::{PgError, PgPool, observation_query::ingest};
use deadpool_postgres::Transaction;
use hiroute_control_protocol::{
    billing::{AuthenticatedBillingEvent, BillingKind},
    v1::InstanceIdentity,
};
use sha2::{Digest, Sha256};

mod projection;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BillingShadowDisposition {
    Stored,
    Duplicate,
    Quarantined,
    Erased,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct BillingShadowAttempt {
    pub attempt_id: String,
    pub request_id: String,
    pub control_epoch: String,
    pub state: String,
    /// Same frozen-price valuation used by the existing query projection.
    pub valuation: Option<hiroute_observation::valuation::AttemptValuationV2>,
}

impl PgPool {
    /// Validate the current session before a trusted mTLS ingress appends to Redis.
    /// Consumers deliberately do not repeat this check after the source has exited.
    pub async fn authorize_billing_source(
        &self,
        workspace: &str,
        control_epoch: &str,
        identity: &InstanceIdentity,
        bundle_revision: u64,
    ) -> Result<(), PgError> {
        if bundle_revision == 0 {
            return Err(PgError::Permission);
        }
        let mut db = self.get().await?;
        let tx = db.transaction().await.map_err(PgError::database)?;
        crate::node_identity::require_live_session(
            &tx,
            &self.config.schema,
            workspace,
            control_epoch,
            identity,
        )
        .await?;
        let revision = bundle_revision.to_string();
        if tx
            .query_opt(
                "SELECT 1 FROM gateway_sync_sessions s JOIN gateway_bundle_versions b
             ON b.workspace_id=s.workspace_id AND b.control_epoch=s.control_epoch
             WHERE s.workspace_id=$1 AND s.control_epoch=$2 AND s.namespace='@hiroute-node'
               AND s.service_account='mtls' AND s.pod_name=$3 AND s.pod_uid=$3
               AND s.process_epoch=$4 AND NOT s.superseded
               AND b.bundle_revision=$5::text::numeric AND s.offered_revision>=b.bundle_revision",
                &[
                    &workspace,
                    &control_epoch,
                    &identity.node_id,
                    &identity.process_epoch,
                    &revision,
                ],
            )
            .await
            .map_err(PgError::database)?
            .is_none()
        {
            return Err(PgError::Permission);
        }
        tx.commit().await.map_err(PgError::database)
    }

    /// An Ok result means PG committed either the event or its explicit disposition.
    /// The consumer may ACK then. Quarantine never retains arbitrary untrusted bytes.
    pub async fn commit_billing_shadow(
        &self,
        workspace: &str,
        stream_id: &str,
        payload: &[u8],
    ) -> Result<BillingShadowDisposition, ReportError> {
        if workspace.is_empty() || workspace.len() > 256 || stream_id.len() > 128 {
            return Err(ReportError::InvalidRecord);
        }
        let digest = Sha256::digest(payload).to_vec();
        let mut db = self.get().await?;
        let tx = db.transaction().await?;
        tx.batch_execute("SET LOCAL synchronous_commit=on").await?;
        let source = AuthenticatedBillingEvent::decode(payload);
        let Some(source) = source.filter(|s| s.workspace_id == workspace) else {
            quarantine(&tx, workspace, stream_id, &digest, "invalid_or_wrong_scope").await?;
            tx.commit().await?;
            return Ok(BillingShadowDisposition::Quarantined);
        };
        let pricing_scope_valid = source.event.pricing.as_ref().is_none_or(|p| {
            [&p.quote, &p.reference_quote]
                .into_iter()
                .flatten()
                .all(|q| q.exact_target.workspace_id.as_str() == workspace)
        });
        if !pricing_scope_valid {
            quarantine(&tx, workspace, stream_id, &digest, "price_scope_conflict").await?;
            tx.commit().await?;
            return Ok(BillingShadowDisposition::Quarantined);
        }
        let epoch = source.control_epoch.as_str();
        // Same fence as Direct ingestion and erasure, independent of source liveness.
        tx.query_one(
            "SELECT pg_advisory_xact_lock_shared(hashtextextended(jsonb_build_array(
                 'hiroute.observation_query.fence',$1::text,$2::text)::text,0))",
            &[&workspace, &epoch],
        )
        .await?;
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended(jsonb_build_array(
                 'hiroute.billing.shadow',$1::text,$2::text,$3::text)::text,0))",
            &[&workspace, &epoch, &source.event.attempt_id],
        )
        .await?;
        let query_enabled = ingest::enabled(&tx, &self.config.schema).await?;
        if query_enabled && erased(&tx, &source).await? {
            scrub_request(&tx, workspace, epoch, &source.event.request_id).await?;
            tx.commit().await?;
            return Ok(BillingShadowDisposition::Erased);
        }
        // Canonical serialization prevents whitespace and field order from creating conflicts.
        let canonical = serde_json::to_vec(&source).map_err(|_| ReportError::InvalidRecord)?;
        let digest = Sha256::digest(&canonical).to_vec();
        let kind = kind(&source.event.kind);
        let rows = tx
            .query(
                "SELECT kind,digest,payload FROM billing_shadow_receipt
             WHERE workspace=$1 AND control_epoch=$2 AND attempt_id=$3 ORDER BY kind",
                &[&workspace, &epoch, &source.event.attempt_id],
            )
            .await?;
        if rows.iter().any(|r| r.get::<_, &[u8]>(2).is_empty()) {
            // A retired attempt remains retired even if its old request tombstone
            // is unavailable or an attacker changes the request ID on a replay.
            tx.commit().await?;
            return Ok(BillingShadowDisposition::Erased);
        }
        for row in &rows {
            let prior_kind: &str = row.get(0);
            let prior_digest: &[u8] = row.get(1);
            if prior_kind == kind {
                let result = if prior_digest == digest {
                    BillingShadowDisposition::Duplicate
                } else {
                    quarantine(&tx, workspace, stream_id, &digest, "event_content_conflict")
                        .await?;
                    BillingShadowDisposition::Quarantined
                };
                tx.commit().await?;
                return Ok(result);
            }
            let Some(prior) = AuthenticatedBillingEvent::decode(row.get(2)) else {
                return Err(ReportError::DataLoss);
            };
            if !projection::same_attempt(&prior, &source)
                || (prior_kind == "unsent" && kind == "usage")
                || (prior_kind == "usage" && kind == "unsent")
            {
                quarantine(
                    &tx,
                    workspace,
                    stream_id,
                    &digest,
                    "attempt_content_conflict",
                )
                .await?;
                tx.commit().await?;
                return Ok(BillingShadowDisposition::Quarantined);
            }
        }
        tx.execute(
            "INSERT INTO billing_shadow_receipt
             (workspace,control_epoch,attempt_id,kind,request_id,digest,payload,stream_id,session_id,occurred_at_ms)
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
            &[
                &workspace,
                &epoch,
                &source.event.attempt_id,
                &kind,
                &source.event.request_id,
                &digest,
                &canonical,
                &stream_id,
                &source.event.session_id,
                &source.event.occurred_at_ms,
            ],
        )
        .await?;
        let mut events = rows
            .iter()
            .map(|r| AuthenticatedBillingEvent::decode(r.get(2)).ok_or(ReportError::DataLoss))
            .collect::<Result<Vec<_>, _>>()?;
        events.push(source);
        projection::refresh(&tx, &events).await?;
        tx.commit().await?;
        Ok(BillingShadowDisposition::Stored)
    }

    /// Bounded reconciliation queue, including orphaned intents and unpaired results.
    /// The caller chooses a cutoff after the request completion and delivery window.
    pub async fn billing_shadow_pending(
        &self,
        workspace: &str,
        changed_before_ms: i64,
        limit: u32,
    ) -> Result<Vec<BillingShadowAttempt>, ReportError> {
        if limit == 0 || limit > 1000 {
            return Err(ReportError::InvalidRecord);
        }
        let db = self.get().await?;
        let limit = i64::from(limit);
        db.query(
            "SELECT attempt_id,request_id,control_epoch,state,valuation FROM billing_shadow_attempt
             WHERE workspace=$1 AND state NOT IN ('valued','unsent')
               AND updated_at<=to_timestamp($2::bigint::double precision/1000)
             ORDER BY updated_at,control_epoch,attempt_id LIMIT $3",
            &[&workspace, &changed_before_ms, &limit],
        )
        .await?
        .into_iter()
        .map(|r| {
            Ok(BillingShadowAttempt {
                attempt_id: r.get(0),
                request_id: r.get(1),
                control_epoch: r.get(2),
                state: r.get(3),
                valuation: r
                    .get::<_, Option<String>>(4)
                    .map(|s| serde_json::from_str(&s).map_err(|_| ReportError::DataLoss))
                    .transpose()?,
            })
        })
        .collect()
    }

    /// Shadow results never change tier1_request_billing, quotas or financial totals.
    pub async fn billing_shadow_attempts(
        &self,
        workspace: &str,
        control_epoch: &str,
        request_id: &str,
    ) -> Result<Vec<BillingShadowAttempt>, ReportError> {
        let db = self.get().await?;
        db.query(
            "SELECT attempt_id,request_id,state,valuation FROM billing_shadow_attempt
             WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 ORDER BY attempt_id",
            &[&workspace, &control_epoch, &request_id],
        )
        .await?
        .into_iter()
        .map(|r| {
            Ok(BillingShadowAttempt {
                attempt_id: r.get(0),
                request_id: r.get(1),
                control_epoch: control_epoch.into(),
                state: r.get(2),
                valuation: r
                    .get::<_, Option<String>>(3)
                    .map(|s| serde_json::from_str(&s).map_err(|_| ReportError::DataLoss))
                    .transpose()?,
            })
        })
        .collect()
    }
}

fn kind(kind: &BillingKind) -> &'static str {
    match kind {
        BillingKind::Intent => "intent",
        BillingKind::Usage(_) => "usage",
        BillingKind::Unsent => "unsent",
        BillingKind::Unknown => "unknown",
    }
}

async fn quarantine(
    tx: &Transaction<'_>,
    workspace: &str,
    stream: &str,
    digest: &[u8],
    reason: &str,
) -> Result<(), ReportError> {
    tx.execute(
        "INSERT INTO billing_shadow_quarantine(workspace,stream_id,digest,reason)
         VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING",
        &[&workspace, &stream, &digest, &reason],
    )
    .await?;
    Ok(())
}

async fn erased(
    tx: &Transaction<'_>,
    source: &AuthenticatedBillingEvent,
) -> Result<bool, ReportError> {
    let e = &source.event;
    Ok(tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM observation_query_tombstone
         WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3 AND NOT content_only)
         OR EXISTS(SELECT 1 FROM observation_query_session_tombstone
         WHERE workspace=$1 AND control_epoch=$2 AND session_id=$4
           AND through_ms >= $5 AND NOT content_only)",
            &[
                &source.workspace_id,
                &source.control_epoch,
                &e.request_id,
                &e.session_id,
                &e.occurred_at_ms,
            ],
        )
        .await?
        .get(0))
}

/// Called under the existing exclusive deletion fence. Digests suppress old replay,
/// while request-bearing payloads and projected amounts are removed together.
pub(crate) async fn scrub_request(
    tx: &tokio_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    request: &str,
) -> Result<(), tokio_postgres::Error> {
    if tx
        .query_one("SELECT to_regclass('billing_shadow_receipt')::text", &[])
        .await?
        .get::<_, Option<String>>(0)
        .is_none()
    {
        return Ok(());
    }
    tx.execute(
        "UPDATE billing_shadow_receipt SET payload=''::bytea
         WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
        &[&ws, &epoch, &request],
    )
    .await?;
    tx.execute(
        "DELETE FROM billing_shadow_attempt WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
        &[&ws,&epoch,&request],
    ).await?;
    Ok(())
}

/// Erase shadow-only requests that never reached the ordinary observation index.
pub(crate) async fn scrub_session(
    tx: &tokio_postgres::Transaction<'_>,
    ws: &str,
    epoch: &str,
    session: &str,
    through: i64,
) -> Result<(), tokio_postgres::Error> {
    if tx
        .query_one("SELECT to_regclass('billing_shadow_receipt')::text", &[])
        .await?
        .get::<_, Option<String>>(0)
        .is_none()
    {
        return Ok(());
    }
    // Keep session erasure bounded in database round trips even after long sessions.
    // If an intent predates the cutoff, scrub later results for that request too.
    tx.execute(
        "WITH affected AS MATERIALIZED (
             SELECT DISTINCT request_id FROM billing_shadow_receipt
              WHERE workspace=$1 AND control_epoch=$2 AND session_id=$3 AND occurred_at_ms<=$4
         ), cleared AS (
             UPDATE billing_shadow_receipt SET payload=''::bytea
              WHERE workspace=$1 AND control_epoch=$2 AND request_id IN (SELECT request_id FROM affected)
         )
         DELETE FROM billing_shadow_attempt
          WHERE workspace=$1 AND control_epoch=$2 AND request_id IN (SELECT request_id FROM affected)",
        &[&ws, &epoch, &session, &through],
    ).await?;
    Ok(())
}
