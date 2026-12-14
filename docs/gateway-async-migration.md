# Gateway asynchronous state migration (T71)

Prerequisite T06 is [contract 2](gateway-enterprise-state.md). T24 independently
requires T08/T06. T23 requires both this spike and the T70 real Redis fixture.
This spike changes no production port, default Local store, pricing or budget
policy. Its [test-only prototype](../crates/gateway/src/ports/async_migration_tests.rs)
uses the real RuntimeStateStore port and controlled loopback TCP ACK delays; its
quota ledger is a lifecycle fixture, not Redis or a second billing implementation.

## Findings and migration owners

| Boundary / current callers | Current ownership | Required migration |
|---|---|---|
| `ports::RuntimeStateStore` → `composition::RuntimeStateStore` bridge | Both ports already async. `InMemoryRuntimeStateStore` owns a short parking_lot lock. `observation/ports.rs` observes calls; `runtime/driver/materialization.rs` and `core_runtime/classification.rs` supply the request scope. `test_control/runtime_state.rs` wraps failures. | T23/T28 can await the backend without holding a local entry lock. Keep generation CAS and probe-lease atomicity, ExecutionScope cancellation/deadline and post-reconnect remote authority. |
| `daemon/gateway_ports/runtime_state.rs` → ComputeRuntimeStateStoreV1 | Current adapter translates local monotonic time to the persistent runtime clock and owns backend synchronization. | Preserve Local behavior. Redis cooldown/probe TTL is separate from session idle TTL; never write a stale local cooldown over newer shared state. |
| ContextHold preparation, admission and delivered-attempt completion | [Shared request coordination](../crates/gateway/src/context_hold/shared_runtime.rs) reads the Redis checkpoint before local admission. The Local path and Responses reasoning scope derivation remain synchronous. | Local admission and budget checks finish before Redis CAS. A ticket identifies the checkpoint and completed preference version. Redis PTTL becomes a remaining duration on the local monotonic clock. Delivered-attempt publication from the synchronous selection callback uses bounded asynchronous work. |
| `AgentTurnHistoryStore::{scope_key,begin_with_admission,abort,...}` | `agent_turn_history/store.rs` and its opening/retry/output/branches/evaluation leaves own the single history state machine. `core_runtime.rs`, `core_runtime/decision_history.rs`, classification request/history modules, `runtime/driver/selection.rs`, adapters/continuation and observations consume it. SnapshotPin and AgentTurnRequestGuard Drop perform local unpin/abort/notification. | T25 keeps owned snapshots/version fences across await. Convert idle Instant to relative TTL/Unix time at the adapter. Snapshot pins, local credits and abort signals remain local; explicit async completion/reconciliation owns remote state. |
| `ReasoningStore`, `ReasoningOrigin`, `ReasoningDelivery` | `responses_reasoning.rs` and `responses_reasoning/store.rs` own asynchronous source lookup/publication and the bounded local mirror. The synchronous projection consumers are inventoried below. ReasoningDelivery Drop removes local pending evidence and wakes waiters. | T27 awaits remote reads before projection and publication after confirmed delivery. Capture identity validity across the await and recheck at projection/cache reuse. Failed/cancelled delivery creates no shared source proof. Drop performs local cleanup. |
| KeySpendAuthorityV1 / credential lease | Domain port is synchronous. `ports/credential.rs::{spending_currency,reserve_spending,KeySpendGuard}` fronts it; `daemon/gateway_ports/credential.rs` injects `daemon/control/runtime/key_spending.rs`, which locks the local stores and commits through local-storage. | T29 needs explicit async currency/reserve/mark_sent/settle. Preserve the existing trusted price/bounds and usage arithmetic. Caller-allocated idempotent reservation identity must survive cancelled reserve replies; a late request must not reopen a settled reservation. |
| Execution quota call | `runtime/driver/materialization.rs` calls `runtime/driver/key_spending::reserve`; `runtime/driver/response.rs` calls its settle. | Both admission and completion must await outside routing/store locks. Keep original request-scoped prices and credentials; unavailable shared reserve blocks only the affected limited Key before outbound. |
| Classification quota call | `core_runtime/classification.rs` calls `classification/spending::{reserve,unsent,response}`; classifier and execution share KeySpendGuard. | Migrate both callers together. A budget outage cannot be routed around via another key. Known Unsent remains Unsent on retry; real sent/no-usage remains Unknown. |
| Exact outbound boundary | `gateway-core/.../attempt/transport.rs::RequestSendCommit` and `exchange/io.rs` currently call synchronous prepare after connection, between two pure guards. KeySpendGuard implements it. | T29 must add an explicit await-capable admission boundary and recheck pinned authority after it, before begin_write. Do not put network I/O in RequestSendGuard or block a Tokio worker inside the old callback. |

The search inventory accompanying phase evidence includes every current type/ref,
Instant and Drop occurrence in these owners, including test counterparts. Generic
`read_exact` also names replay/file operations; it is not a Redis caller by itself.

## Responses source consumption (T27)

`core_runtime.rs` awaits `ResponsesReasoningReplay::prepare` after releasing the
routing view and before planner-input construction. It derives the existing local
scope and the T24 current/previous read addresses, hashes bounded exact `rs_` and
ciphertext pairs, then awaits source lookup within the request deadline and a
150 ms state-I/O budget. Matching local pending deliveries have a separate 250 ms
bounded wait. No local store guard survives either await.

The remaining request consumers synchronously use the prepared source evidence.

| Consumer | Use and validity boundary |
|---|---|
| `composition/ports.rs::build_planner_input` | Projects candidate facts and retains the native request template during planner-input construction. |
| `core_runtime.rs` first-candidate cleanup comparison | Compares normal and cleaned templates using the prepared source projection. |
| `runtime/driver/materialization.rs` | Reuses a retained template or projects a retry from the immutable request. Template reuse and fresh projection recheck captured identity validity. |
| `adapters/request/{template,native}.rs` | Consume the request-local projection to preserve same-source reasoning, remove confirmed foreign opaque state/reference IDs, and apply the existing stateless portable-summary behavior. |
| `adapters/response/native_passthrough.rs` and `adapters/continuation.rs` | Capture bounded response fingerprints and transfer completed delivery proof through request-local state. They perform local work. |

`ReplayBodySession::write_response_body` registers the delivery locally and
records a short-lived prepared marker for the exact fingerprints before writing
the terminal frame. A reader on another instance that sees this marker waits up to
50 ms for promotion within its state-I/O budget. The marker supplies no source.
After the terminal write succeeds, `ReasoningDelivery::confirm` publishes the
source under the captured revision. Preparation and promotion each have a 150 ms
state-I/O budget. A failed or cancelled write
drops its proof and wakes matching local waiters. Publication failures retain
bounded, expiring local evidence for the existing conservative fallback.

Redis stores only scoped digests, source fingerprints, version/deletion metadata
and bounded indexes. Successful state activity refreshes its one-hour idle TTL.
The local mirror also has absolute expiration, so repeated fallback reads cannot
extend remote evidence indefinitely. A missing, expired or evicted source uses
the existing unknown-source projection. Previous-generation identities remain
read-only and cease supplying evidence when their validity expires.

## Cancellation and completion ownership

| Point | Explicit disposition / recovery |
|---|---|
| Reserve request sent, reply cancelled | No provider request is possible before admission completes. Keep its client-assigned reservation locator; explicitly reconcile Unsent. Backend closure/idempotency must prevent a late reserve from recreating it. |
| mark_sent request sent, reply cancelled | The durable intent may have committed. Keep conservative Unknown occupancy unless the transport subsequently supplies a proven Unsent fence. A timeout is not proof of no write. |
| Request completed without usage | Unknown remains occupied even after process/lease expiration. Do not fabricate zero cost. |
| Proven Unsent settlement reply cancelled | Preserve the original Unsent proof and exact idempotent operation for reconciliation. Do not replace it with Unknown or apply it twice. |
| Guard Drop | Local bookkeeping plus bounded try_send only. No network, task spawn or wait. A full local cleanup queue cannot release remote quota; it leaves conservative occupancy and a diagnostic obligation. |
| Process dies / reconciliation queue loses its volatile tail | The prototype does not solve durable compensation. T29 must recover outstanding reservations from durable authority/reconciliation state; a bounded best-effort queue alone is not a production guarantee. |

The prototype tests actual pending TCP I/O on a current-thread Tokio runtime.
Another task performs CAS on the same Local store before the remote ACK is
released, and stale CAS is then rejected. Other cases cancel read, reserve,
mark_sent and settle; they verify that Drop makes zero additional authority calls,
retains proof/locator, and does not reopen closed quota when cleanup is delayed.

## T23–T29 scope review

- T23: connection reuse, TLS/ACL, bounded concurrency, timeout/cancellation and
  EVALSHA/NOSCRIPT remain real-client work. Loopback delay success is not Redis
  acceptance; use T70's independently verified server/CA/ACL fixture.
- T24: shared HMAC identity/epoch fencing is independently implementable now.
  Existing local random digest/scope keys must remain only the Local default.
- T25/T26: borrowed commit guards and coordinated admission require owned CAS
  descriptors before network I/O; replacing a mutex with an async mutex is
  insufficient. Preserve history/transport proofs and local byte budgets.
- T27: pending reasoning proof and Drop cannot silently become remote writes.
- T28: the public async seam already exists; translate monotonic deadlines and
  keep shared cooldown authority on reconnect.
- T29: synchronous domain/transport callbacks, both execution/classifier callers,
  lost admission replies and durable cancellation recovery are the material work.
  The old synchronous implementation must never be installed as a Redis client.

These are implementation/test obligations, not a new five-person schedule or a
single-Mac completion estimate. Phase measurements report observed loopback task
progress only; whole-request latency, Redis RTT counts and sizing remain T65 work.

## Persisted evidence prerequisite

`runtime_fingerprint::RuntimeHash` is explicitly a process-local MD5 equality
carrier. Existing response boundaries, tool invocation proofs and some input
anchor leaves contain it. T25 must not serialize those carriers into Redis or
rehash MD5 as if that created a strong proof. A shared-mode strong, versioned
fingerprint must be captured from canonical input/output/tool bytes at their
original production points, while retaining the Local fast path. Its algorithm,
source/key epoch, continuity and expiry must remain explicit. In-progress hashers
are never a persistence payload. The T25 state codec is not enabled until this
boundary is implemented and verified.

### T27 confirmed mirror installation

Responses reasoning sources enter a shared mirror after a confirmed Redis CAS
outcome or authenticated exact-fingerprint read. The Redis script merges source
conflicts; the mirror installs that answer without re-merging a stale local guess.
A confirmed missing fingerprint removes the cached entry and revokes previously
retained projection proof, including subsequent offline lookups. A prepared marker
carries no source authority. Missing read lineage cannot create an empty-epoch
prepared mutation. Delayed read/ACK installation cannot replace a newer mirror
observation or a higher revision in the same epoch.

Outage fallback still uses only exact fingerprints in the existing bounded mirror
until their original trusted absolute expiry; local reads cannot extend it. A
stale CAS or deletion rejection clears that scope and denies the request's old
mutation context. Safe reconnect reads and uncertain writes remain distinct:
reconnecting a transport does not confirm a read that failed, and a test must
observe both writers' matching versions and the winning committed value before
claiming to exercise a stale CAS. No failed mutation is automatically replayed.

## Shared Key spending

`ports::AsyncKeySpendAuthority` adapts the existing synchronous domain authority
only for explicit Local use. Enterprise credentials capture a configured Redis
account reference from the same sealed bundle as their generation. Execution
materialization and decision admission await reserve; the exchange's
`RequestSendCommit::prepare` is async and persists send intent before its final
pinned-authority check. Provider final-fact completion is async so Usage/Unsent
settlement has an explicit bounded cleanup scope independent of client cancellation.
No observation sink or optional receipt writer owns accounting.

Guard Drop performs no authority I/O or task spawn. Its prestarted bounded owner
keeps the exact pending disposition, with Unsent taking precedence over Unknown.
Remote durable unsent leases recover a crashed admission; sent/unknown records
remain occupied without TTL and are available for management reconciliation.
The Local adapter retains the existing domain and pricing behavior.
