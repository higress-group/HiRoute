//! Rebuild alerts on the read path from retained declarations and relevant ordinary rows.
use hiroute_control_protocol::v1::{UsageRecord, UsageStream};
use hiroute_integrations::gateway::project_execution_payload;
use prost::Message;
use sha2::{Digest, Sha256};
use tokio_postgres::{IsolationLevel, Transaction};

use super::{
    Alert, EvidenceScope, Identity, LossReceiver, LossSnapshot, StorageLossError, StreamSnapshot,
    stream_number, wal,
};
use crate::{PgPool, observation_projection::validate_record};

impl PgPool {
    /// Rebuild current alerts from retained evidence and ordinary durable records.
    /// A repeatable-read snapshot also covers every returned ordinary watermark.
    pub async fn tier1_loss_alerts(
        &self,
        workspace: &str,
        control_epoch: &str,
        after_registration: Option<i64>,
        limit: i64,
    ) -> Result<Vec<LossSnapshot>, StorageLossError> {
        if workspace.trim().is_empty()
            || control_epoch.trim().is_empty()
            || after_registration.is_some_and(|id| id < 0)
        {
            return Err(StorageLossError::WrongScope);
        }
        let mut db = self.get().await?;
        let tx = db
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;
        let mut snapshots = Vec::new();
        for row in tx.query(
            "SELECT id,claim_uid,registration FROM tier1_loss_cohort WHERE workspace=$1 AND control_epoch=$2 AND id>$3 ORDER BY id LIMIT $4",
            &[&workspace,&control_epoch,&after_registration.unwrap_or(0),&limit.clamp(1,101)],
        ).await? {
            let registration: Vec<u8> = row.get(2);
            let mut identities = wal::registration(&registration)?.to_vec();
            identities.sort();
            let scope = EvidenceScope {
                workspace: workspace.to_owned(),
                control_epoch: control_epoch.to_owned(),
                claim_uid: row.get(1),
                identities,
            };
            snapshots.push(snapshot(&tx, row.get(0), scope, registration).await?);
        }
        tx.commit().await?;
        Ok(snapshots)
    }
}

async fn snapshot(
    tx: &Transaction<'_>,
    cohort: i64,
    scope: EvidenceScope,
    registration: Vec<u8>,
) -> Result<LossSnapshot, StorageLossError> {
    let mut receiver = LossReceiver::default();
    receiver.register(&registration)?;
    let mut declaration_records = Vec::new();
    for row in tx.query(
        "SELECT record FROM tier1_loss_declaration WHERE cohort_id=$1 ORDER BY channel,event_id",
        &[&cohort],
    ).await? {
        let bytes: Vec<u8> = row.get(0);
        receiver.declare(&bytes)?;
        declaration_records.push(bytes);
    }
    let mut streams = Vec::new();
    for identity in &scope.identities {
        let owner = tx.query_one(
            "SELECT cohort_id,producer_id,stream_id FROM tier1_loss_identity WHERE workspace=$1 AND control_epoch=$2 AND channel=$3 AND producer_epoch=$4",
            &[&scope.workspace,&scope.control_epoch,&identity.channel,&identity.producer_epoch],
        ).await?;
        if owner.get::<_, i64>(0) != cohort
            || owner.get::<_, String>(1) != identity.producer_id
            || owner.get::<_, String>(2) != identity.stream_id
        {
            return Err(StorageLossError::Conflict);
        }
        let head = tx.query_opt(
            "SELECT id,through_sequence::text FROM tier1_stream WHERE workspace=$1 AND control_epoch=$2 AND producer_epoch=$3 AND stream=$4",
            &[&scope.workspace,&scope.control_epoch,&identity.producer_epoch,&stream_number(&identity.channel)?],
        ).await?;
        let through_sequence = match head {
            Some(head) => {
                let stream_id: i64 = head.get(0);
                observe_recovered(tx, &scope, identity, stream_id, &mut receiver).await?;
                Some(
                    head.get::<_, String>(1)
                        .parse()
                        .map_err(|_| StorageLossError::Conflict)?,
                )
            }
            None => None,
        };
        let projection = receiver.projection(identity)?;
        streams.push(StreamSnapshot {
            identity: identity.clone(),
            declarations: projection.declarations.into_iter().cloned().collect(),
            alerts: projection.alerts,
            through_sequence,
        });
    }
    Ok(LossSnapshot {
        registration_id: cohort,
        scope,
        registration,
        declaration_records,
        streams,
    })
}

async fn observe_recovered(
    tx: &Transaction<'_>,
    scope: &EvidenceScope,
    identity: &Identity,
    stream_id: i64,
    receiver: &mut LossReceiver,
) -> Result<(), StorageLossError> {
    let declared = receiver.projection(identity)?;
    if declared.declarations.is_empty() {
        return Ok(());
    }
    let ids: Vec<_> = declared
        .declarations
        .iter()
        .map(|d| d.event_id.as_str())
        .collect();
    let collision: bool = tx.query_one(
        "SELECT EXISTS(SELECT 1 FROM tier1_event WHERE stream_id=$1 AND event_id=ANY($2::text[]))",
        &[&stream_id, &ids],
    ).await?.get(0);
    if collision {
        return Err(StorageLossError::Conflict);
    }

    // The original receiver has already merged overlapping intervals. Read each
    // matching ordinary row once, regardless of how many heartbeats cover it.
    let Some(Alert::Exact { ranges, .. }) = declared
        .alerts
        .into_iter()
        .find(|a| matches!(a, Alert::Exact { .. }))
    else {
        return Ok(());
    };
    let (first, last): (Vec<_>, Vec<_>) = ranges
        .into_iter()
        .map(|(first, last)| (first.to_string(), last.to_string()))
        .unzip();
    // A retirement digest supports replay equality, but cannot revalidate the
    // original producer identity. Keep that coordinate in the declared loss.
    let sql = "SELECT e.sequence::text,e.event_id,e.record
         FROM unnest($2::text[],$3::text[]) AS r(lo,hi) JOIN tier1_event e
         ON e.stream_id=$1 AND e.sequence BETWEEN r.lo::numeric AND r.hi::numeric
         WHERE octet_length(e.record)>0";
    for row in tx.query(sql, &[&stream_id, &first, &last]).await? {
        let sequence = row
            .get::<_, &str>(0)
            .parse()
            .map_err(|_| StorageLossError::Conflict)?;
        let event_id: &str = row.get(1);
        let bytes: &[u8] = row.get(2);
        validate_ordinary(scope, identity, sequence, event_id, bytes)?;
        let digest = format!("{:x}", Sha256::digest(bytes));
        receiver.observe_durable(identity, sequence, event_id, &digest)?;
    }
    Ok(())
}

fn validate_ordinary(
    scope: &EvidenceScope,
    identity: &Identity,
    sequence: u64,
    event_id: &str,
    bytes: &[u8],
) -> Result<(), StorageLossError> {
    let record = UsageRecord::decode(bytes).map_err(|_| StorageLossError::Conflict)?;
    let bundle = record
        .bundle_version
        .as_ref()
        .ok_or(StorageLossError::Conflict)?;
    if bundle.workspace_id != scope.workspace
        || bundle.control_epoch != scope.control_epoch
        || record.producer_epoch != identity.producer_epoch
        || record.stream != stream_number(&identity.channel)?
        || record.sequence != sequence
        || record.event_id != event_id
        || Sha256::digest(&record.envelope)[..] != record.envelope_sha256
        || validate_record(&record).is_err()
    {
        return Err(StorageLossError::Conflict);
    }
    let matches_identity = match UsageStream::try_from(record.stream) {
        Ok(UsageStream::ExecutionFact) => {
            let fact = project_execution_payload(&record.envelope)
                .map_err(|_| StorageLossError::Conflict)?;
            fact.producer.stream.producer_id.as_str() == identity.producer_id
                && fact.producer.stream.stream_id.as_str() == identity.stream_id
        }
        Ok(UsageStream::NativeContinuation) => {
            let fact: hiroute_domain::NativeContinuationEvidenceV1 =
                serde_json::from_slice(&record.envelope).map_err(|_| StorageLossError::Conflict)?;
            fact.producer_id == identity.producer_id && fact.stream_id == identity.stream_id
        }
        // Run links carry their epoch only. The persisted unique assignment resolves it.
        Ok(UsageStream::RunRelation) => true,
        _ => false,
    };
    if matches_identity {
        Ok(())
    } else {
        Err(StorageLossError::Conflict)
    }
}

#[cfg(test)]
mod tests;
