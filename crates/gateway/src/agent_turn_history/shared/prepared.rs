//! Prepared candidates are generated output, never downstream delivery evidence.
use super::*;
use crate::agent_turn_history::boundary::BoundaryEvidence;
use crate::server::core_runtime::model_ir::ModelStreamEventV1;
use serde::Serialize;

const SCHEMA: &str = "hiroute.gateway.agent-history-prepared/v1";

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prepared,
}

#[derive(Serialize)]
struct PreparedRecord {
    schema_version: &'static str,
    phase: Phase,
    identity: IdentityKeyVersion,
    state_epoch: String,
    base_revision: u64,
    op_id: String,
    request_id: String,
    agent_turn_id: String,
    branch_id: String,
    owned_scope: OwnedScopeSnapshot,
    candidate: ResponseCandidate,
}

#[derive(Serialize)]
struct ResponseCandidate {
    response_boundary: Option<BoundaryEvidence>,
    // This is a prepared encoder's batch, not a DeliveredToolBatch admission.
    tool_candidate: Option<serde_json::Value>,
}

/// Keep the encoded candidate charged locally even when its Redis outcome is unknown.
/// The final main-state commit and lease drop release it without modifying its phase.
pub(super) struct LocalPrepared {
    pub(super) request_id: String,
    pub(super) op_id: String,
    pub(super) args: Vec<Vec<u8>>,
    pub(super) applied: bool,
    pub(super) _reservation: Reservation,
}

impl SharedHistoryLease {
    /// Uses the caller's one absolute preview+prepare deadline; failure only loses
    /// optional persistence. It never mutates accepted output or replays a model.
    pub(crate) async fn prepare(
        &mut self,
        ticket: &AgentTurnTicket,
        request_id: &str,
        pending: (
            Vec<ModelStreamEventV1>,
            hiroute_gateway_core::runtime::body::Reservation,
        ),
        execution: &ExecutionScope,
    ) -> bool {
        if execution.ensure_active().is_err() || !self.identity.writable_for(&self.version) {
            return false;
        }
        if let Some(prepared) = &self.prepared {
            if prepared.request_id != request_id {
                return false;
            }
            return prepared.applied || self.submit_prepared(execution).await;
        }
        if request_id.is_empty() || request_id.len() > 256 {
            return false;
        }
        let Ok(read) = self.read(execution).await else {
            return false;
        };
        let (now_ms, gap) = match read {
            Read::Missing { now_ms, gap } if self.revision == 0 => (now_ms, gap),
            Read::Loaded {
                epoch,
                revision,
                now_ms,
                gap,
                ..
            } if epoch == self.epoch && revision == self.revision => (now_ms, gap),
            _ => return false,
        };
        let Some(op_id) = nonce() else {
            return false;
        };
        let captured = Instant::now();
        let ticket = ticket.clone();
        let store = self.store.clone();
        let scope = self.scope.clone();
        let identity = self.version.clone();
        let epoch = self.epoch.clone();
        let revision = self.revision;
        let request_id = request_id.to_owned();
        let encode_op = op_id.clone();
        let encode_request = request_id.clone();
        let job = spawn_charged_encoding(pending, move |events| {
            // Reserve this Store's transient copies before freezing or encoding state.
            let mut length = JsonLength(0);
            serde_json::to_writer(&mut length, &events).ok()?;
            let scope_bytes = store
                .inner
                .lock()
                .scope_entries(&scope)
                .map(|(_, entry)| entry.accounted_bytes)
                .sum::<usize>();
            let reserve = scope_bytes
                .saturating_add(length.0)
                .saturating_add(size_of_val(events.as_slice()))
                .saturating_add(4096)
                .saturating_mul(8);
            let reservation = store.reserve_shared_bytes(reserve, &scope)?;
            // Reservation remains owned by the blocking task if its caller times out.
            let source = store
                .capture_prepared_scope(&scope, &ticket, captured)
                .ok()?;
            if !source.snapshot.matches_epoch(identity.key_epoch()) {
                return None;
            }
            let candidate = freeze_candidate(source.boundary, source.handoff.as_deref(), &events)?;
            let branch_id = source.branch_id;
            let record = PreparedRecord {
                schema_version: SCHEMA,
                phase: Phase::Prepared,
                identity,
                state_epoch: epoch,
                base_revision: revision,
                op_id: encode_op,
                request_id: encode_request,
                agent_turn_id: ticket.agent_turn_id,
                branch_id: branch_id.clone(),
                owned_scope: source.snapshot,
                candidate,
            };
            let payload = serde_json::to_vec(&record).ok()?;
            Some((payload, branch_id, reservation))
        });
        let Ok(Ok(Some((payload, branch_id, reservation)))) = execution.run(job).await else {
            return false;
        };
        if execution.ensure_active().is_err() || !self.identity.writable_for(&self.version) {
            return false;
        }
        let Ok(payload) = self
            .redis
            .encode_content(&format!("{}:prepared", self.keys[0]), payload)
        else {
            return false;
        };
        let ttl = self.store.idle_ttl.as_millis().min(3_600_000) as u64;
        let hash = digest(&payload);
        let mut args = self.identity_args();
        args.extend([
            self.epoch.as_bytes().to_vec(),
            self.revision.to_string().into_bytes(),
            branch_id.into_bytes(),
            request_id.as_bytes().to_vec(),
            payload,
            hash.into_bytes(),
            ttl.to_string().into_bytes(),
            now_ms
                .saturating_add(ttl.min(WRITE_WINDOW.as_millis() as u64))
                .to_string()
                .into_bytes(),
            gap.into_bytes(),
        ]);
        self.prepared = Some(LocalPrepared {
            request_id,
            op_id,
            args,
            applied: false,
            _reservation: reservation,
        });
        self.submit_prepared(execution).await
    }

    async fn submit_prepared(&mut self, execution: &ExecutionScope) -> bool {
        if !self.identity.writable_for(&self.version) {
            return false;
        }
        let Some(prepared) = self.prepared.as_ref() else {
            return false;
        };
        let mut keys = self.keys.to_vec();
        keys.push(format!("{}:prepared", self.keys[0]));
        let script = RedisScript::new(include_str!("prepared.lua"));
        let result = self
            .redis
            .eval(&script, &keys, &prepared.args, &prepared.op_id, execution)
            .await;
        let result = match result {
            Err(error)
                if error.outcome == RedisOutcome::Unknown
                    && execution.ensure_active().is_ok()
                    && self.identity.writable_for(&self.version) =>
            {
                self.redis
                    .eval(&script, &keys, &prepared.args, &prepared.op_id, execution)
                    .await
            }
            result => result,
        };
        let applied = matches!(result, Ok(RedisValue::Array(ref values))
            if values.len() == 3 && bytes(&values[0]) == Some("prepared")
                && bytes(&values[1]) == Some(self.epoch.as_str())
                && bytes(&values[2]).and_then(|n| n.parse::<u64>().ok()) == Some(self.revision));
        if applied && let Some(prepared) = self.prepared.as_mut() {
            prepared.applied = true;
        }
        applied
    }
}

type EncodedPrepared = (Vec<u8>, String, Reservation);

/// The preview charge must travel with its events, including while this job is
/// queued and after a deadline drops its join handle. A caller's stack cannot own it.
fn spawn_charged_encoding(
    pending: (
        Vec<ModelStreamEventV1>,
        hiroute_gateway_core::runtime::body::Reservation,
    ),
    encode: impl FnOnce(Vec<ModelStreamEventV1>) -> Option<EncodedPrepared> + Send + 'static,
) -> tokio::task::JoinHandle<Option<EncodedPrepared>> {
    tokio::task::spawn_blocking(move || {
        let (events, _preview_charge) = pending;
        encode(events)
    })
}

fn freeze_candidate(
    boundary: Option<crate::agent_turn_history::boundary::BoundaryCapture>,
    handoff: Option<&ToolDeliveryHandoff>,
    events: &[ModelStreamEventV1],
) -> Option<ResponseCandidate> {
    let response_boundary = boundary.and_then(|mut boundary| {
        for event in events {
            boundary.accept(&event.event);
        }
        boundary.evidence()
    });
    let tool_candidate = handoff
        .and_then(ToolDeliveryHandoff::prepared_batch)
        .map(serde_json::to_value)
        .transpose()
        .ok()?;
    Some(ResponseCandidate {
        response_boundary,
        tool_candidate,
    })
}

struct JsonLength(usize);
impl std::io::Write for JsonLength {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .ok_or_else(|| std::io::Error::other("prepared size overflow"))?;
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
#[path = "prepared_tests.rs"]
mod tests;

#[cfg(test)]
#[test]
fn queued_prepared_encoding_retains_preview_charge_after_deadline() {
    use hiroute_gateway_core::runtime::body::{BudgetTree, MemoryRole};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    let budget = BudgetTree::new(100_000, 100_000)
        .unwrap()
        .stream(100_000)
        .unwrap();
    let charge = budget.reserve(MemoryRole::OutputQueue, 20_000).unwrap();
    let (release, blocked) = std::sync::mpsc::channel();
    let (started, entered) = std::sync::mpsc::channel();
    let blocker = runtime.spawn_blocking(move || {
        started.send(()).unwrap();
        blocked.recv().unwrap();
    });
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    let (finished, done) = std::sync::mpsc::channel();
    runtime.block_on(async {
        let events = vec![ModelStreamEventV1::new(
            0,
            crate::server::core_runtime::model_ir::ModelEvent::TextDelta {
                index: 0,
                text: "queued terminal".into(),
            },
        )];
        let job = spawn_charged_encoding((events, charge), move |events| {
            assert_eq!(events.len(), 1);
            finished.send(()).unwrap();
            None
        });
        let scope = ExecutionScope::new(
            Instant::now() + Duration::from_millis(20),
            tokio_util::sync::CancellationToken::new(),
        );
        assert!(scope.run(job).await.is_err());
        assert_eq!(
            budget.snapshot().unwrap().live,
            20_000,
            "a detached queued encoder still owns the unprocessed preview"
        );
    });
    release.send(()).unwrap();
    done.recv_timeout(Duration::from_secs(2)).unwrap();
    runtime.block_on(blocker).unwrap();
    runtime.shutdown_timeout(Duration::from_secs(2));
    assert_eq!(budget.snapshot().unwrap().live, 0);
}
