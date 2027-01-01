use super::*;
use coverage::StreamKey;
use hiroute_control_protocol::v1::BundleVersion;
use prost::Message;
use record::Payload;
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::types::ToSql;

impl PgTier2Store {
    pub(super) async fn receive_inner(
        &self,
        records: &[Tier2Record],
        instance: Option<&hiroute_control_protocol::v1::InstanceIdentity>,
        grants: &[Option<Tier2HolderGrant>],
        deadline: Instant,
    ) -> Result<Vec<IngestOutcome>, Error> {
        if records.is_empty() {
            return Err(Error::InvalidQuery);
        }
        if self.managed_capture
            && (instance.is_none()
                || grants.len() != records.len()
                || grants.iter().any(Option::is_none))
        {
            return Err(Error::Unauthorized);
        }
        for record in records {
            if record.source.workspace_id != self.workspace.as_str()
                || record.source.control_epoch != self.epoch
            {
                return Err(Error::Unauthorized);
            }
        }
        // Resolve once per bundle in this operation. Hit the in-memory bundle
        // authority cache directly when warm, falling back to blocking PG decode
        // only on misses; `admit_authority` enforces live revocation under FOR SHARE.
        let mut authorities = BTreeMap::new();
        let mut missing = BTreeMap::new();
        for record in records
            .iter()
            .filter(|record| self.content_enabled && matches!(&record.payload, Payload::Content(_)))
        {
            let id = record.source.encode_to_vec();
            if authorities.contains_key(&id) || missing.contains_key(&id) {
                continue;
            }
            if let Some(cached) =
                self.snapshots
                    .cached_tier2_authority(&record.source, self.managed_capture, false)
            {
                authorities.insert(id, Ok(cached));
            } else {
                missing.insert(id, record.source.clone());
            }
        }
        if !missing.is_empty() {
            let snapshots = self.snapshots.clone();
            let managed = self.managed_capture;
            let loaded = tokio::task::spawn_blocking(move || {
                missing
                    .into_iter()
                    .map(|(id, version)| {
                        let authority =
                            snapshots.resolve_cached_tier2_authority(&version, managed, false);
                        (id, authority.map_err(storage))
                    })
                    .collect::<BTreeMap<_, _>>()
            })
            .await
            .map_err(storage)
            .inspect_err(|_| receive_failure("authority_join"))?;
            authorities.extend(loaded);
        }
        if Instant::now() >= deadline {
            return Err(Error::ReadTimeout);
        }
        let mut db = self
            .pool
            .get_fast()
            .await
            .map_err(storage)
            .inspect_err(|_| receive_failure("pool_acquire"))?;
        let tx = db
            .transaction()
            .await
            .map_err(storage)
            .inspect_err(|_| receive_failure("begin"))?;
        let mut admitted_versions = BTreeSet::new();
        for record in records {
            if admitted_versions.insert(record.source.encode_to_vec()) {
                admit_source(
                    &tx,
                    &self.pool.config.schema,
                    self.workspace.as_str(),
                    &self.epoch,
                    &record.source,
                )
                .await
                .inspect_err(|_| {
                    self.snapshots.invalidate_tier2_authority(&record.source);
                    receive_failure("admit_source");
                })?;
            }
        }
        let content_enabled = if self.managed_capture && !authorities.is_empty() {
            // admit_source holds this row through commit. Policy updates
            // lock the same row, including when switching from the default OFF.
            let schema = &self.pool.config.schema;
            let row = tx
                .query_one(
                    &format!(
                        "SELECT COALESCE(content_capture_epoch=control_epoch, false)
                          FROM \"{schema}\".gateway_sync_workspaces
                          WHERE workspace_id=$1 AND control_epoch=$2"
                    ),
                    &[&self.workspace.as_str(), &self.epoch],
                )
                .await
                .map_err(storage)?;
            row.get(0)
        } else {
            self.content_enabled
        };
        if content_enabled {
            for authority in authorities.values() {
                match authority {
                    Ok(Some(authority)) => admit_authority(
                        &tx,
                        &self.pool.config.schema,
                        self.workspace.as_str(),
                        &self.epoch,
                        authority,
                    )
                    .await
                    .inspect_err(|_| {
                        self.snapshots
                            .invalidate_tier2_authority(authority.version());
                        receive_failure("admit_authority");
                    })?,
                    Ok(None) => {}
                    Err(_) => {
                        receive_failure("authority_lookup");
                        return Err(Error::Unavailable);
                    }
                }
            }
        }
        // Match managed Tier 1 lock order: serving epoch, process session,
        // then the shared observation write fence. Never wait on a workspace
        // replacement while holding the observation row needed by Tier 1.
        if let Some(instance) = instance {
            if grants.len() != records.len() {
                return Err(Error::Unauthorized);
            }
            super::announce::require_session(
                &tx,
                &self.pool.config.schema,
                self.workspace.as_str(),
                &self.epoch,
                instance,
            )
            .await
            .inspect_err(|_| receive_failure("process_session"))?;
        }
        super::super::ingest::lock(&tx, self.workspace.as_str(), &self.epoch)
            .await
            .map_err(storage)
            .inspect_err(|_| receive_failure("write_fence"))?;
        let mut outcomes = Vec::new();
        let mut changed = false;
        let mut origin_proofs = BTreeSet::new();
        let mut verified_registrations = std::collections::HashSet::new();
        let mut verified_requests = BTreeSet::new();
        let stream_read_stmt = tx
            .prepare_cached(
                "SELECT s.contiguous::text, s.accounted::text, EXISTS(
                 SELECT 1 FROM observation_tier2_capacity_rejection
                 WHERE $3::text='conversation_content' AND workspace=$1 AND control_epoch=$2
                   AND channel=$3 AND producer_id=$4
                   AND producer_epoch=$5 AND stream_id=$6 AND sequence=$7::text::numeric
             ), r.id
             FROM observation_tier2_stream s
             LEFT JOIN observation_tier2_receipt_stream r
                USING (workspace,control_epoch,channel,producer_id,producer_epoch,stream_id)
             WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.channel=$3 AND s.producer_id=$4
               AND s.producer_epoch=$5 AND s.stream_id=$6 FOR UPDATE OF s",
            )
            .await
            .map_err(storage)
            .inspect_err(|_| receive_failure("stream_read"))?;
        for (index, record) in records.iter().enumerate() {
            if let Some(grant) = grants.get(index).and_then(Option::as_ref) {
                let instance = instance.ok_or(Error::Unauthorized)?;
                let stream = record.stream();
                if verified_registrations.insert((
                    grant.authorization_id.clone(),
                    record.channel(),
                    stream.producer_id.as_str().to_owned(),
                    stream.producer_epoch.as_str().to_owned(),
                    stream.stream_id.as_str().to_owned(),
                )) {
                    super::registration::require(
                        &tx,
                        self.workspace.as_str(),
                        &self.epoch,
                        instance,
                        grant,
                        record.channel(),
                        stream.producer_id.as_str(),
                        stream.producer_epoch.as_str(),
                        stream.stream_id.as_str(),
                    )
                    .await
                    .inspect_err(|_| receive_failure("holder_binding"))?;
                }
            }
            if Instant::now() >= deadline {
                return Err(Error::ReadTimeout);
            }
            let key = StreamKey::new(self, record);
            let sequence = record.sequence().to_string();
            let mut p = key.params().to_vec();
            p.push(&sequence);
            let row = match tx
                .query_opt(&stream_read_stmt, &p)
                .await
                .map_err(storage)
                .inspect_err(|_| receive_failure("stream_read"))?
            {
                Some(row) => row,
                None => {
                    let insert_stmt = tx
                        .prepare_cached(
                            "INSERT INTO observation_tier2_stream(workspace,control_epoch,channel,producer_id,producer_epoch,stream_id) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
                        )
                        .await
                        .map_err(storage)
                        .inspect_err(|_| receive_failure("stream_insert"))?;
                    tx.execute(&insert_stmt, &key.params())
                        .await
                        .map_err(storage)
                        .inspect_err(|_| receive_failure("stream_insert"))?;
                    tx.query_one(&stream_read_stmt, &p)
                        .await
                        .map_err(storage)
                        .inspect_err(|_| receive_failure("stream_read"))?
                }
            };
            let contiguous = numeric(&row.get::<_, String>(0))?;
            let accounted = numeric(&row.get::<_, String>(1))?;
            let capacity_rejected: bool = row.get(2);
            let receipt_stream_id: Option<i64> = row.get(3);
            let expected = accounted.saturating_add(1);
            let bundle = record.source.encode_to_vec();
            let authority = if matches!(&record.payload, Payload::Content(_)) {
                let authority = if content_enabled {
                    authorities
                        .get(&bundle)
                        .ok_or(Error::Corrupt)?
                        .as_ref()
                        .map_err(|_| Error::Unavailable)?
                        .as_deref()
                } else {
                    None
                };
                let Some(authority) = authority else {
                    outcomes.push(nack(
                        record,
                        expected,
                        false,
                        ObservationNackDetailV1::InvalidEnvelope {
                            violation: ObservationEnvelopeViolationV1::InvalidFieldValue,
                            field: Some("content_capture_disabled".into()),
                        },
                    ));
                    break;
                };
                Some(authority)
            } else {
                None
            };
            if let Some(request) = record.request_id() {
                if !verified_requests.contains(request) {
                    match super::super::fence::content_write_fenced(
                        &tx,
                        self.workspace.as_str(),
                        &self.epoch,
                        request,
                    )
                    .await
                    {
                        Ok(()) => {
                            verified_requests.insert(request.to_owned());
                        }
                        Err(Error::NotFound) => {
                            outcomes.push(nack(
                                record,
                                expected,
                                true,
                                ObservationNackDetailV1::MissingPrerequisite {
                                    prerequisite_sequence: 1,
                                    prerequisite_event_id: None,
                                },
                            ));
                            break;
                        }
                        Err(Error::StalePreview) => {
                            outcomes.push(erased(record, expected));
                            break;
                        }
                        Err(error) => {
                            receive_failure("request_fence");
                            return Err(error);
                        }
                    }
                }
                if origin_proofs.insert((request.to_owned(), bundle.clone()))
                    && !matches_committed_source(
                        &tx,
                        self.workspace.as_str(),
                        &self.epoch,
                        request,
                        &record.source,
                    )
                    .await
                    .inspect_err(|_| receive_failure("committed_origin"))?
                {
                    outcomes.push(nack(
                        record,
                        expected,
                        true,
                        ObservationNackDetailV1::MissingPrerequisite {
                            prerequisite_sequence: 1,
                            prerequisite_event_id: None,
                        },
                    ));
                    break;
                }
            }
            if let Some(row) = receipt::find(&tx, receipt_stream_id, &sequence)
                .await
                .inspect_err(|_| receive_failure("replay_lookup"))?
            {
                if row.get::<_, String>(0) != record.event_id()
                    || row.get::<_, String>(1) != record.digest.as_str()
                    || row.get::<_, Vec<u8>>(2) != bundle
                {
                    outcomes.push(nack(
                        record,
                        expected,
                        false,
                        ObservationNackDetailV1::SequenceEventConflict {
                            sequence: record.sequence(),
                            expected_event_id: row.get(0),
                            rejected_event_id: record.event_id().into(),
                        },
                    ));
                    break;
                }
                outcomes.push(IngestOutcome::Ack(receipt::replay_ack(&row, record)?));
                continue;
            }
            if let Some(existing_digest) = receipt::alias(&tx, receipt_stream_id, record.event_id())
                .await
                .inspect_err(|_| receive_failure("event_alias_lookup"))?
            {
                outcomes.push(nack(
                    record,
                    expected,
                    false,
                    ObservationNackDetailV1::ImmutableProjectionConflict {
                        projection_key: record.event_id().into(),
                        existing_digest,
                        rejected_digest: record.digest.to_string(),
                    },
                ));
                break;
            }
            if record.sequence() <= accounted {
                outcomes.push(erased(record, expected));
                break;
            }
            let loss = record.loss();
            let heartbeat = matches!(&record.payload, Payload::Gap(_));
            // A terminal decision reserves this sequence for loss accounting.
            // A heartbeat at that sequence can still advance the checkpoint.
            if capacity_rejected && !heartbeat {
                outcomes.push(nack(record, expected, false, capacity::detail()));
                break;
            }
            let last_missing = if heartbeat {
                record.sequence()
            } else {
                record.sequence().saturating_sub(1)
            };
            if last_missing >= expected
                && !loss.is_some_and(|(a, b, _)| a <= expected && b >= last_missing)
            {
                coverage::add_gap(
                    &tx,
                    &key,
                    expected,
                    last_missing,
                    false,
                    None,
                    "missing_sequence",
                )
                .await
                .inspect_err(|_| receive_failure("missing_sequence_gap"))?;
                changed = true;
                outcomes.push(nack(
                    record,
                    expected,
                    true,
                    ObservationNackDetailV1::MissingSequenceRanges {
                        ranges: vec![ObservationSequenceRangeV1 {
                            first_sequence: expected,
                            last_sequence: last_missing,
                        }],
                    },
                ));
                break;
            }
            tx.batch_execute("SAVEPOINT tier2_record")
                .await
                .map_err(storage)
                .inspect_err(|_| receive_failure("savepoint"))?;
            if let Some((a, b, reason)) = loss {
                let conflict = receipt::has_data(&tx, receipt_stream_id, a, b)
                    .await
                    .inspect_err(|_| receive_failure("loss_conflict"))?;
                if conflict {
                    outcomes.push(nack(
                        record,
                        expected,
                        false,
                        ObservationNackDetailV1::InvalidEnvelope {
                            violation: ObservationEnvelopeViolationV1::InvalidFieldValue,
                            field: Some("loss_watermark".into()),
                        },
                    ));
                    break;
                }
                coverage::add_gap(&tx, &key, a, b, true, record.session_id(), reason)
                    .await
                    .inspect_err(|_| receive_failure("declared_gap"))?;
            }
            let applied = match &record.payload {
                Payload::Content(envelope) => content::apply(
                    &tx,
                    &self.workspace,
                    &self.epoch,
                    envelope,
                    authority.ok_or(Error::Corrupt)?,
                )
                .await
                .map(Some),
                Payload::Lifecycle(envelope) => {
                    let live_stmt = tx
                        .prepare_cached(
                            "SELECT session_id,turn_id,session_scope,correlation,started_at_ms FROM observation_query_request WHERE workspace=$1 AND control_epoch=$2 AND request_id=$3",
                        )
                        .await
                        .map_err(storage)
                        .inspect_err(|_| receive_failure("lifecycle_read"))?;
                    let live = tx
                        .query_one(
                            &live_stmt,
                            &[
                                &self.workspace.as_str(),
                                &self.epoch,
                                &envelope.correlation.request_id.as_str(),
                            ],
                        )
                        .await
                        .map_err(storage)
                        .inspect_err(|_| receive_failure("lifecycle_read"))?;
                    let session_scope: SessionScopeV1 =
                        decode(&encode(&live.get::<_, String>(2))?)?;
                    let provenance: CorrelationProvenance =
                        decode(&encode(&live.get::<_, String>(3))?)?;
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .and_then(|time| i64::try_from(time.as_millis()).ok())
                        .ok_or(Error::Unavailable)?;
                    let expires = live
                        .get::<_, i64>(4)
                        .checked_add(hiroute_observation::managed_text::RETENTION_MS)
                        .ok_or(Error::Corrupt)?;
                    if live.get::<_, String>(0) != envelope.correlation.conversation_id.as_str()
                        || live.get::<_, String>(1) != envelope.correlation.turn_id.as_str()
                        || session_scope != envelope.correlation.session_scope
                        || provenance != envelope.correlation.correlation_provenance
                        || expires <= now
                    {
                        Err(content::Failure::Reject(false, invalid_scope()))
                    } else {
                        let insert_stmt = tx
                            .prepare_cached(
                                "INSERT INTO observation_tier2_lifecycle(workspace,control_epoch,request_id,producer_id,producer_epoch,stream_id,event_id,envelope) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
                            )
                            .await
                            .map_err(storage)
                            .inspect_err(|_| receive_failure("lifecycle_write"))?;
                        tx.execute(
                            &insert_stmt,
                            &[
                                &self.workspace.as_str(),
                                &self.epoch,
                                &envelope.correlation.request_id.as_str(),
                                &key.producer_id,
                                &key.producer_epoch,
                                &key.stream_id,
                                &envelope.event_id.as_str(),
                                &encode(envelope)?,
                            ],
                        )
                        .await
                        .map_err(storage)
                        .inspect_err(|_| receive_failure("lifecycle_write"))?;
                        Ok(None)
                    }
                }
                Payload::Gap(_) => Ok(None),
            };
            let acknowledgement = match applied {
                Ok(value) => {
                    tx.batch_execute("RELEASE SAVEPOINT tier2_record")
                        .await
                        .map_err(storage)
                        .inspect_err(|_| receive_failure("release_savepoint"))?;
                    value
                }
                Err(failure) => {
                    let (retryable, detail, rejected_bytes) = match failure {
                        content::Failure::Storage(error) => {
                            receive_failure(match &record.payload {
                                Payload::Content(_) => "apply_content",
                                Payload::Lifecycle(_) => "apply_lifecycle",
                                Payload::Gap(_) => "apply_gap",
                            });
                            return Err(error);
                        }
                        content::Failure::Reject(retryable, detail) => (retryable, detail, None),
                        content::Failure::RetainedCapacity { bytes } => {
                            (false, capacity::detail(), Some(bytes))
                        }
                    };
                    tx.batch_execute(
                        "ROLLBACK TO SAVEPOINT tier2_record;RELEASE SAVEPOINT tier2_record",
                    )
                    .await
                    .map_err(storage)
                    .inspect_err(|_| receive_failure("rollback_savepoint"))?;
                    if let Some(bytes) = rejected_bytes {
                        capacity::record_rejection(&tx, &key, &sequence, bytes)
                            .await
                            .inspect_err(|_| receive_failure("capacity_rejection"))?;
                    }
                    outcomes.push(nack(record, expected, retryable, detail));
                    break;
                }
            };
            coverage::fill_unknown(&tx, &key, record.sequence())
                .await
                .inspect_err(|_| receive_failure("fill_coverage"))?;
            let next_contiguous =
                if contiguous == accounted && record.sequence() == expected && !heartbeat {
                    record.sequence()
                } else {
                    contiguous
                };
            let ack = ObservationAckV2 {
                schema_version: OBSERVATION_ACK_SCHEMA_V2.into(),
                identity: identity(record),
                highest_contiguous_sequence: next_contiguous,
                highest_accounted_sequence: record.sequence(),
                content_acknowledgement: acknowledgement,
            };
            let data_record = !heartbeat;
            receipt::persist(
                &tx,
                &key,
                receipt_stream_id,
                record,
                &bundle,
                &ack,
                data_record,
            )
            .await
            .inspect_err(|_| receive_failure("persist_event"))?;
            let c = next_contiguous.to_string();
            let increment = i64::from(data_record);
            let mut params = key.params().to_vec();
            params.extend([&c as &(dyn ToSql + Sync), &sequence, &increment]);
            let checkpoint_stmt = tx
                .prepare_cached(
                    "UPDATE observation_tier2_stream SET contiguous=$7::text::numeric,accounted=$8::text::numeric,received=received+$9::bigint WHERE workspace=$1 AND control_epoch=$2 AND channel=$3 AND producer_id=$4 AND producer_epoch=$5 AND stream_id=$6",
                )
                .await
                .map_err(storage)
                .inspect_err(|_| receive_failure("checkpoint"))?;
            tx.execute(&checkpoint_stmt, &params)
                .await
                .map_err(storage)
                .inspect_err(|_| receive_failure("checkpoint"))?;
            if loss.is_some() && key.channel == "conversation_content" {
                capacity::clear_accounted(&tx, &key, &sequence)
                    .await
                    .inspect_err(|_| receive_failure("capacity_clear"))?;
            }
            changed = true;
            outcomes.push(IngestOutcome::Ack(ack));
        }
        if changed {
            let revision_stmt = tx
                .prepare_cached(
                    "UPDATE observation_query_meta SET revision=revision+1 WHERE workspace=$1 AND control_epoch=$2",
                )
                .await
                .map_err(storage)
                .inspect_err(|_| receive_failure("query_revision"))?;
            tx.execute(&revision_stmt, &[&self.workspace.as_str(), &self.epoch])
                .await
                .map_err(storage)
                .inspect_err(|_| receive_failure("query_revision"))?;
        }
        tx.commit()
            .await
            .map_err(storage)
            .inspect_err(|_| receive_failure("commit"))?;
        Ok(outcomes)
    }
}

fn receive_failure(stage: &'static str) {
    eprintln!("management Tier2 storage: stage={stage}");
}

pub(crate) async fn admit_authority(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    epoch: &str,
    authority: &Tier2ContentAuthority,
) -> Result<(), Error> {
    let v = authority.version();
    // Bundle rows/references are immutable to runtime. Lock only the serving
    // epoch and revocable material; a bundle row lock would require UPDATE.
    let stmt = tx
        .prepare_cached(&format!(
            "SELECT w.control_epoch,e.recovery_ready,m.revoked,m.fingerprint FROM \"{schema}\".gateway_sync_workspaces w JOIN \"{schema}\".gateway_control_epochs e ON e.workspace_id=w.workspace_id AND e.control_epoch=w.control_epoch JOIN \"{schema}\".gateway_bundle_versions b ON b.workspace_id=w.workspace_id AND b.control_epoch=w.control_epoch JOIN \"{schema}\".gateway_bundle_materials r ON r.workspace_id=b.workspace_id AND r.control_epoch=b.control_epoch AND r.bundle_revision=b.bundle_revision JOIN \"{schema}\".gateway_protected_materials m ON m.workspace_id=r.workspace_id AND m.kind=r.kind AND m.material_id=r.material_id AND m.generation=r.generation WHERE w.workspace_id=$1 AND b.control_epoch=$2 AND b.bundle_revision=$3::text::numeric AND b.bundle_sha256=$4 AND r.kind='hmac' AND r.material_id='workspace-hmac' AND r.generation=$5::text::numeric FOR SHARE OF w,e,m"
        ))
        .await
        .map_err(storage)?;
    let row = tx
        .query_opt(
            &stmt,
            &[
                &workspace,
                &epoch,
                &v.bundle_revision.to_string(),
                &v.bundle_sha256,
                &authority.key_epoch().to_string(),
            ],
        )
        .await
        .map_err(storage)?
        .ok_or(Error::Unavailable)?;
    if row.get::<_, String>(0) != epoch
        || !row.get::<_, bool>(1)
        || row.get::<_, bool>(2)
        || row.get::<_, String>(3) != authority.material_fingerprint().as_str()
    {
        return Err(Error::Unauthorized);
    }
    Ok(())
}
pub(in crate::observation_query) async fn admit_source(
    tx: &deadpool_postgres::Transaction<'_>,
    schema: &str,
    workspace: &str,
    epoch: &str,
    version: &BundleVersion,
) -> Result<(), Error> {
    // Exact bundle identity is read-only; w/e locks fence epoch replacement.
    let stmt = tx
        .prepare_cached(&format!(
            "SELECT w.control_epoch,e.recovery_ready FROM \"{schema}\".gateway_sync_workspaces w JOIN \"{schema}\".gateway_control_epochs e ON e.workspace_id=w.workspace_id AND e.control_epoch=w.control_epoch JOIN \"{schema}\".gateway_bundle_versions b ON b.workspace_id=w.workspace_id AND b.control_epoch=w.control_epoch WHERE w.workspace_id=$1 AND b.control_epoch=$2 AND b.bundle_revision=$3::text::numeric AND b.bundle_sha256=$4 FOR SHARE OF w,e"
        ))
        .await
        .map_err(storage)?;
    let row = tx
        .query_opt(
            &stmt,
            &[
                &workspace,
                &epoch,
                &version.bundle_revision.to_string(),
                &version.bundle_sha256,
            ],
        )
        .await
        .map_err(storage)?
        .ok_or(Error::Unavailable)?;
    if row.get::<_, String>(0) != epoch || !row.get::<_, bool>(1) {
        return Err(Error::Unauthorized);
    }
    Ok(())
}
fn invalid_scope() -> ObservationNackDetailV1 {
    ObservationNackDetailV1::InvalidEnvelope {
        violation: ObservationEnvelopeViolationV1::InvalidFieldValue,
        field: Some("request_scope".into()),
    }
}

async fn matches_committed_source(
    tx: &Transaction<'_>,
    workspace: &str,
    epoch: &str,
    request: &str,
    version: &BundleVersion,
) -> Result<bool, Error> {
    // A production request pins one source bundle. Its committed origin is the
    // narrow locator; later history/assessment growth is not a source lookup.
    let row=tx.query_opt("SELECT e.record FROM tier1_event e JOIN tier1_stream s ON s.id=e.stream_id WHERE s.workspace=$1 AND s.control_epoch=$2 AND s.stream=1 AND e.request_id=$3 AND e.sequence<=s.through_sequence AND octet_length(e.record)>0 ORDER BY e.stream_id,e.sequence LIMIT 1",&[&workspace,&epoch,&request]).await.map_err(storage)?;
    let Some(row) = row else { return Ok(false) };
    let bytes: Vec<u8> = row.get(0);
    let record = hiroute_control_protocol::v1::UsageRecord::decode(bytes.as_slice())
        .map_err(|_| Error::Corrupt)?;
    Ok(record
        .bundle_version
        .as_ref()
        .is_some_and(|source| hiroute_control_protocol::bundles::same_version(source, version)))
}

fn erased(record: &Tier2Record, expected: u64) -> IngestOutcome {
    nack(
        record,
        expected,
        false,
        ObservationNackDetailV1::ImmutableProjectionConflict {
            projection_key: record.request_id().unwrap_or("accounted_sequence").into(),
            existing_digest: "retired_or_accounted".into(),
            rejected_digest: record.digest.to_string(),
        },
    )
}
