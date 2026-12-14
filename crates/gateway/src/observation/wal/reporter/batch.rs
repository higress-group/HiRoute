//! Bind the wire receipt to the submitted rows before changing any checkpoint.
use super::super::model::digest;
use super::*;
use hiroute_control_protocol::v1::{BundleVersion, UsageRecord, UsageStream};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(super) struct Submission {
    batch_id: String,
    // The protocol addresses producer epochs and streams. Keep original WAL
    // offsets alongside their sequences so no cumulative ACK touches unsent rows.
    rows: BTreeMap<(String, i32), Vec<(usize, u64)>>,
}

pub(super) fn prepare(
    path: &Path,
    segment: &PendingSegment,
    instance: &InstanceIdentity,
    scope: &ReportGeneration,
) -> Result<Option<(ReportUsageBatchRequest, Submission)>, WalError> {
    let mut records = Vec::new();
    let mut rows = BTreeMap::<_, Vec<_>>::new();
    let mut mask = 0u32;
    for (index, row) in segment.records.iter().enumerate() {
        if segment.acknowledged.contains(&index) || row.gap {
            continue;
        }
        let Some(version) = &row.bundle_version else {
            continue;
        };
        if version.workspace_id != scope.workspace_id
            || version.control_epoch != scope.control_epoch
        {
            continue;
        }
        let stream = match row.identity.channel.as_str() {
            "execution_fact" => UsageStream::ExecutionFact,
            "run_relation" => UsageStream::RunRelation,
            "native_continuation" => UsageStream::NativeContinuation,
            _ => return Err(invalid()),
        } as i32;
        let envelope = row.envelope()?;
        records.push(UsageRecord {
            producer_epoch: row.identity.producer_epoch.clone(),
            stream,
            sequence: row.sequence,
            event_id: row.event_id.clone(),
            request_id: row.request_id.clone().ok_or_else(invalid)?,
            bundle_version: Some(BundleVersion {
                workspace_id: version.workspace_id.clone(),
                control_epoch: version.control_epoch.clone(),
                bundle_revision: version.bundle_revision,
                bundle_sha256: version.bundle_sha256.clone(),
            }),
            envelope_schema: row.envelope_schema.clone(),
            envelope_sha256: Sha256::digest(&envelope).to_vec(),
            envelope,
        });
        rows.entry((row.identity.producer_epoch.clone(), stream))
            .or_default()
            .push((index, row.sequence));
        mask |= 1 << index;
    }
    if records.is_empty() {
        return Ok(None);
    }
    // A validated segment name commits to all original fields and their order.
    // The mask distinguishes a partial retry, including mixed-generation segments.
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(invalid)?;
    let batch_id = digest(format!("{name}/{mask:08x}").as_bytes());
    let request = ReportUsageBatchRequest {
        instance: Some(instance.clone()),
        control_epoch: scope.control_epoch.clone(),
        batch_id: batch_id.clone(),
        records,
    };
    Ok(Some((request, Submission { batch_id, rows })))
}

impl Submission {
    pub(super) fn acknowledge(
        self,
        wal: &Tier1Wal,
        segment: &PendingSegment,
        scope: &ReportGeneration,
        receipt: ReportUsageBatchResponse,
    ) -> Result<usize, WalError> {
        if receipt.control_epoch != scope.control_epoch || receipt.batch_id != self.batch_id {
            return Ok(0);
        }
        let mut prefixes = BTreeMap::new();
        let mut acknowledged = BTreeSet::new();
        for mark in receipt.committed {
            let stream = (mark.producer_epoch, mark.stream);
            let Some(rows) = self.rows.get(&stream) else {
                return Ok(0);
            };
            let through = mark.through_sequence;
            if prefixes.insert(stream.clone(), through).is_some() {
                return Ok(0);
            }
            // The receiver may already have committed a higher batch. Admit an
            // ahead-of-batch prefix only with prior durable evidence for this scope.
            if rows.iter().all(|(_, sequence)| *sequence < through)
                && through
                    > wal.confirmed_prefix(
                        &scope.workspace_id,
                        &scope.control_epoch,
                        &stream.0,
                        stream.1,
                    )?
            {
                return Ok(0);
            }
            acknowledged.extend(
                rows.iter()
                    .filter(|(_, sequence)| *sequence <= through)
                    .map(|(index, _)| *index),
            );
        }
        if acknowledged.is_empty() {
            return Ok(0);
        }
        for ((producer, stream), through) in prefixes {
            wal.record_confirmed_prefix(
                &scope.workspace_id,
                &scope.control_epoch,
                &producer,
                stream,
                through,
            )?;
        }
        wal.acknowledge_segment(segment, &acknowledged)?;
        Ok(acknowledged.len())
    }
}
