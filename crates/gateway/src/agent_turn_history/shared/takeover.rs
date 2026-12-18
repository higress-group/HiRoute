//! Latest-candidate takeover. Association proof is separate from local-hop delivery.
use super::*;
use crate::agent_turn_history::projection::AnalyzedRequest;
use crate::runtime_fingerprint::FingerprintMode;
use crate::server::core_runtime::model_ir::ModelRequestIRV1;
use serde::Deserialize;

const PROMOTION_OBSERVATION: Duration = Duration::from_millis(50);
// A submitted write can execute after its 200ms caller timed out, until the
// producer's frozen Redis deadline. v1 has no capture-age field: subtract the
// whole Redis write window, never only the foreground wait, to preserve TTL.
const CAPTURE_AGE_MARGIN: Duration = WRITE_WINDOW;

pub(super) struct PendingTakeover {
    record: Record,
    source: RecoverySource,
    main_actor: String,
    main_advanced: bool,
    original_gap_consumed: bool,
    received: Instant,
    age: Duration,
    remaining: Duration,
    _reservation: Reservation,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    workspace_id: String,
    control_epoch: String,
    key_epoch: u64,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    response_boundary: Option<crate::agent_turn_history::boundary::BoundaryEvidence>,
    tool_candidate: Option<serde_json::Value>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    schema_version: String,
    phase: String,
    identity: Identity,
    state_epoch: String,
    base_revision: u64,
    op_id: String,
    request_id: String,
    agent_turn_id: String,
    branch_id: String,
    owned_scope: OwnedScopeSnapshot,
    candidate: Candidate,
}

impl SharedHistoryLease {
    pub(super) async fn read_takeover(
        &mut self,
        execution: &ExecutionScope,
    ) -> Result<Read, RedisError> {
        let deadline = execution
            .deadline()
            .min(Instant::now() + PROMOTION_OBSERVATION);
        let bounded = ExecutionScope::new(deadline, execution.cancellation().child_token());
        let mut keys = self.keys.to_vec();
        keys.push(format!("{}:prepared", self.keys[0]));
        let mut last_main = None;
        loop {
            execution.ensure_active().map_err(|_| RedisError {
                code: RedisErrorCode::Cancelled,
                outcome: RedisOutcome::NotExecuted,
            })?;
            let started = Instant::now();
            let value = self
                .redis
                .eval(
                    &RedisScript::new(include_str!("takeover.lua")),
                    &keys,
                    &self.identity_args(),
                    "takeover-read",
                    &bounded,
                )
                .await;
            let value = match value {
                Ok(value) => {
                    drop(last_main.take());
                    value
                }
                Err(error) => {
                    let retained = last_observed_main(error, execution, deadline, last_main.take());
                    if retained.is_err() {
                        self.takeover = None;
                    }
                    return retained;
                }
            };
            let RedisValue::Array(mut values) = value else {
                return Ok(Read::Rejected);
            };
            if values.len() != 3 || bytes(&values[0]) != Some("bundle") {
                return Ok(Read::Rejected);
            }
            let raw_candidate = values.pop().expect("length checked");
            let main = Self::validated_read(
                Read::parse(values.pop().expect("length checked")).unwrap_or(Read::Rejected),
            );
            if matches!(main, Read::Rejected) {
                return Ok(main);
            }
            let missing = matches!(&raw_candidate, RedisValue::Array(values)
                if values.len()==1 && bytes(&values[0])==Some("missing"));
            self.takeover = None;
            let pending = self.decode_takeover(raw_candidate, started);
            let Some(mut pending) = pending else {
                self.takeover = None;
                self.takeover_gap = !missing;
                return Ok(without_candidate(main, missing));
            };
            pending.main_advanced = matches!(&main,Read::Loaded{revision,..}
                if pending.record.base_revision<*revision);
            let main_complete = if let Read::Loaded { payload, .. } = &main {
                pending.main_advanced
                    && self
                        .store
                        .reserve_shared_bytes(payload.len().saturating_mul(8), &self.scope)
                        .is_some_and(|_reservation| {
                            // Charge the envelope copy, plaintext and owned
                            // decode before inspecting optional main evidence.
                            self.redis
                                .decode_content(&self.keys[0], payload.clone())
                                .ok()
                                .and_then(|payload| {
                                    OwnedScopeSnapshot::decode(&payload, &self.scope).ok()
                                })
                                .is_some_and(|snapshot| {
                                    snapshot.completed_main_actor(&pending.main_actor)
                                })
                        })
            } else {
                false
            };
            let wait = pending.source == RecoverySource::ClientVerifiedPrepared
                && !main_complete
                && Instant::now()
                    .checked_add(Duration::from_millis(5))
                    .is_some_and(|next| next < deadline);
            if !wait {
                self.takeover = Some(pending);
                return Ok(main);
            }
            // A read timeout at the very end must not erase the already validated
            // candidate: take the latest complete sample within one 50ms budget.
            self.takeover = Some(pending);
            last_main = Some(main);
            if bounded
                .run(tokio::time::sleep(Duration::from_millis(5)))
                .await
                .is_err()
            {
                execution.ensure_active().map_err(|_| RedisError {
                    code: RedisErrorCode::Cancelled,
                    outcome: RedisOutcome::NotExecuted,
                })?;
                return Ok(last_main.expect("validated prior sample"));
            }
        }
    }

    fn decode_takeover(&self, value: RedisValue, started: Instant) -> Option<PendingTakeover> {
        let RedisValue::Array(mut values) = value else {
            return None;
        };
        if values.len() != 14 || bytes(&values[0]) != Some("candidate") {
            return None;
        }
        let number = |index: usize| bytes(&values[index])?.parse::<u64>().ok();
        let now = number(9)?;
        let written = number(10)?;
        let ttl = number(11)?;
        if written > now || ttl == 0 || ttl > 3_600_000 {
            return None;
        }
        let source = match bytes(&values[3])? {
            "delivered" => RecoverySource::DeliveredHop,
            "prepared" => RecoverySource::ClientVerifiedPrepared,
            _ => return None,
        };
        let epoch = bytes(&values[4])?.to_owned();
        let revision = number(5)?;
        let branch = bytes(&values[6])?.to_owned();
        let request = bytes(&values[7])?.to_owned();
        let op = bytes(&values[8])?.to_owned();
        let hash = bytes(&values[2])?.to_owned();
        let main_actor = bytes(&values[12])?.to_owned();
        let original_gap_consumed = match bytes(&values[13])? {
            "matched" => true,
            "obsolete" => false,
            _ => return None,
        };
        if main_actor.len() > 256 {
            return None;
        }
        let RedisValue::Bytes(payload) = values.swap_remove(1) else {
            return None;
        };
        if digest(&payload) != hash {
            return None;
        }
        let reservation = self
            .store
            .reserve_shared_bytes(payload.len().saturating_mul(8), &self.scope)?;
        // Integrity binds the stored envelope; authenticated content binds the
        // exact sibling address, never the main-state address or another session.
        let payload = self
            .redis
            .decode_content(&format!("{}:prepared", self.keys[0]), payload)
            .ok()?;
        let record: Record = serde_json::from_slice(&payload).ok()?;
        if !record_matches(
            &record,
            &self.scope,
            &self.version,
            &epoch,
            revision,
            &branch,
            &request,
            &op,
        ) {
            return None;
        }
        record.owned_scope.validate().ok()?;
        Some(PendingTakeover {
            record,
            source,
            main_actor,
            main_advanced: false,
            original_gap_consumed,
            received: Instant::now(),
            age: Duration::from_millis(now - written)
                .saturating_add(started.elapsed())
                .saturating_add(CAPTURE_AGE_MARGIN),
            remaining: Duration::from_millis(ttl).saturating_sub(started.elapsed()),
            _reservation: reservation,
        })
    }

    pub(crate) fn prepare_takeover_input(
        &self,
        request: &ModelRequestIRV1,
        replay: &ReplayStore,
        retry_setup: Option<[u8; 32]>,
        mode: &FingerprintMode,
    ) -> Result<AnalyzedRequest, AgentTurnHistoryError> {
        if let Some(pending) = &self.takeover {
            let mut heads = pending
                .record
                .owned_scope
                .recovery_heads(
                    &pending.record.branch_id,
                    &pending.record.agent_turn_id,
                    pending.record.candidate.tool_candidate.is_some(),
                )
                .ok_or(AgentTurnHistoryError::Integrity)?;
            if pending.main_advanced {
                heads.extend(self.store.scoped_request_heads(&self.scope));
            }
            heads.sort_unstable();
            heads.dedup();
            self.store
                .prepare_scoped_request_with_heads(request, replay, retry_setup, mode, heads)
        } else {
            let mut analyzed = self.store.prepare_scoped_request_with_mode(
                &self.scope,
                request,
                replay,
                retry_setup,
                mode,
            )?;
            if self.revision == 0 && has_prior_input(request) {
                analyzed.mark_prior_history_missing();
                self.store.note_capture_gap(&self.scope);
            }
            Ok(analyzed)
        }
    }

    /// Only an immediate, uniquely identifying client edge can qualify the latest
    /// prepared or delivered candidate. The caller then uses the existing begin.
    pub(crate) fn resolve_predecessor(
        &mut self,
        analyzed: &mut AnalyzedRequest,
        inputs: &TurnDecisionInputs,
    ) -> Result<(), AgentTurnHistoryError> {
        let Some(pending) = self.takeover.take() else {
            // Origin evidence is selected by decision_history after initial
            // analysis. Missing shared state plus an unsigned single input
            // cannot establish that this is a session's genuine first root.
            disclose_unverified_missing_state(&self.store, &self.scope, self.revision, analyzed);
            return Ok(());
        };
        let record = pending.record;
        if pending.main_advanced {
            match self.store.candidate_main_source(
                &self.scope,
                &pending.main_actor,
                &record.branch_id,
                &record.agent_turn_id,
                &record.request_id,
                record.base_revision,
                self.revision,
                pending.original_gap_consumed,
                analyzed,
                inputs,
            ) {
                MainRecoveryDecision::UseMain => return Ok(()),
                MainRecoveryDecision::RecoverOriginal => {}
                MainRecoveryDecision::Reject => {
                    self.store.note_capture_gap(&self.scope);
                    analyzed.mark_prior_history_missing();
                    return Err(AgentTurnHistoryError::TurnContextUnavailable);
                }
            }
        }
        let proof = RecoveredPredecessor {
            source: pending.source,
            boundary: record.candidate.response_boundary,
            tools: record
                .candidate
                .tool_candidate
                .map(serde_json::from_value::<DeliveredToolBatch>)
                .transpose()
                .map_err(|_| AgentTurnHistoryError::TurnContextUnavailable)?
                .map(Arc::new),
        };
        let stamp = analyzed.fingerprint_mode.stamp();
        let valid = proof
            .boundary
            .is_none_or(|boundary| boundary.stamp == stamp)
            && proof
                .tools
                .as_ref()
                .is_none_or(|tools| tools.fingerprint_stamp() == stamp)
            && record.owned_scope.verify_recovery(
                &record.branch_id,
                &record.agent_turn_id,
                &proof,
                analyzed,
                inputs,
            )
            && !self.store.recovery_ambiguous(
                &self.scope,
                &record.branch_id,
                &record.agent_turn_id,
                &record.request_id,
                analyzed,
                inputs,
            );
        let elapsed = pending.age.saturating_add(pending.received.elapsed());
        let remaining = pending.remaining.saturating_sub(pending.received.elapsed());
        if !valid || remaining.is_zero() {
            self.store.note_capture_gap(&self.scope);
            analyzed.mark_prior_history_missing();
            return Err(AgentTurnHistoryError::TurnContextUnavailable);
        }
        // A completed main state with this request's delivery proof is already
        // better than its pre-terminal candidate. Incomplete main is recoverable.
        let complete = self.store.has_completed_recovery_request(
            &self.scope,
            &record.branch_id,
            &record.agent_turn_id,
            &record.request_id,
        );
        if complete && self.revision != 0 {
            return Ok(());
        }
        let proof = record
            .owned_scope
            .normalize_recovery_proof(&record.branch_id, &record.agent_turn_id, proof, analyzed)
            .ok_or(AgentTurnHistoryError::TurnContextUnavailable)?;
        self.store.install_recovered_scope(
            record.owned_scope,
            &record.branch_id,
            &record.agent_turn_id,
            proof,
            elapsed,
            remaining,
            Instant::now(),
        )?;
        if self.revision == 0 {
            self.epoch = record.state_epoch;
        }
        self.trusted_until = Some(Instant::now() + remaining);
        self.remember(Instant::now() + remaining);
        Ok(())
    }
}

fn observation_exhausted(error: &RedisError, original: &ExecutionScope, deadline: Instant) -> bool {
    error.code == RedisErrorCode::Timeout
        && Instant::now() >= deadline
        && original.ensure_active().is_ok()
}

fn has_prior_input(request: &ModelRequestIRV1) -> bool {
    use crate::server::core_runtime::model_ir::{ContentPart, MessageRole};
    request.messages.len() != 1
        || request.messages.iter().any(|message| {
            message.role != MessageRole::User
                || message.content.iter().any(|part| {
                    matches!(
                        part,
                        ContentPart::ToolResult { .. } | ContentPart::ToolCall { .. }
                    )
                })
        })
}

#[cfg(test)]
#[path = "takeover_tests.rs"]
mod tests;

#[allow(clippy::too_many_arguments)]
fn record_matches(
    record: &Record,
    scope: &AgentTurnHistoryKey,
    version: &IdentityKeyVersion,
    epoch: &str,
    revision: u64,
    branch: &str,
    request: &str,
    op: &str,
) -> bool {
    record.schema_version == "hiroute.gateway.agent-history-prepared/v1"
        && record.phase == "prepared"
        && record.identity.workspace_id == version.workspace_id()
        && record.identity.control_epoch == version.control_epoch()
        && record.identity.key_epoch == version.key_epoch()
        && record.state_epoch == epoch
        && record.base_revision == revision
        && record.branch_id == branch
        && record.request_id == request
        && record.op_id == op
        && &record.owned_scope.scope == scope
        && record.owned_scope.matches_epoch(version.key_epoch())
        && record
            .owned_scope
            .contains_request(branch, &record.agent_turn_id, request, false)
}

fn last_observed_main(
    error: RedisError,
    original: &ExecutionScope,
    deadline: Instant,
    sample: Option<Read>,
) -> Result<Read, RedisError> {
    if observation_exhausted(&error, original, deadline)
        && let Some(sample) = sample
    {
        Ok(sample)
    } else {
        Err(error)
    }
}

fn without_candidate(main: Read, confirmed_absent: bool) -> Read {
    // An undecidable latest record cannot authorize an older main predecessor.
    // This also conservatively detaches for superseded old sidecars until their
    // absence is positively observed; it never fabricates version uniqueness.
    if confirmed_absent {
        main
    } else {
        Read::Rejected
    }
}

fn disclose_unverified_missing_state(
    store: &AgentTurnHistoryStore,
    scope: &AgentTurnHistoryKey,
    revision: u64,
    analyzed: &mut AnalyzedRequest,
) {
    if revision == 0 && analyzed.user_origin_unverified {
        analyzed.mark_prior_history_missing();
        store.note_capture_gap(scope);
    }
}
