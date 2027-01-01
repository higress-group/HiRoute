# Enterprise Gateway state contract

Enterprise Gateways are stateless Deployments. They obtain configuration through
TLS-authenticated SyncConfig and report usage directly to Management. PostgreSQL
is the durable authority for committed accounting, configuration and observations.
Gateway has no local accounting journal or configuration-recovery store.

## Cluster architecture

A client sends model traffic to the Gateway Service on port 8317. Each Gateway
calls the provider directly. It initiates TLS RPCs to Management on port 7443
and uses Redis for cross-replica state. Only Management and its database tools
need PostgreSQL access. The [Helm chart](../deploy/helm/hiroute/) defaults to
two Gateway replicas and one Management replica. Replicating the Gateway does
not provide failover for Management, Redis or PostgreSQL.

| Boundary | What to verify |
| --- | --- |
| Configuration | Match the current Pod UID and process epoch to a recent sync. Compare the control epoch, offered and confirmed bundle revisions and digests. A prior process can still have a historical row. |
| Dispatch | Pin routing, credentials and prices at admission. If a new version arrives mid-stream, validate every subsequent send against the original snapshot. Never borrow credentials from a newer version. |
| Continuation | Route consecutive turns to different replicas. Verify both a proven predecessor and a gap when the input cannot establish continuity. A completed provider call must not be replayed to fill a history gap. |
| Accounting | Match independent provider attempts to request IDs, event IDs, receipts and valuation. A missing price is unknown. Queue depth alone cannot establish billing completeness. |
| Capacity | Measure HTTP success and latency separately from committed receipts per second, backlog at the end of the load window and time to drain. Record resource limits, request shape and image digests. |

The [control protocol](../crates/control-protocol/README.md) separates
configuration sync and usage delivery from optional content and wire capture.
The [sync contract](management-gateway-sync.md) describes workload identity,
lease renewal and the 64 MiB response limit. An unchanged response still
requires fresh database authority. A live Gateway can serve eligible requests
within its existing validity window during an outage. A new process must
obtain and validate a full snapshot before serving.

Ordinary batches can prepare independent requests concurrently. The
[PostgreSQL transaction](management-postgres.md#tier-1-observation-batches)
orders publication of shared projections before commit. Adding Gateway replicas
can therefore increase model concurrency without increasing receipt throughput.

## Direct Tier 1 delivery

The existing `execution_fact`, `run_relation` and `native_continuation` producers
each have a 512 KiB local queue that feeds the nonblocking in-memory Direct
delivery buffer. Each record retains its original producer, event, request and
sequence coordinates and the complete BundleVersion pinned for its request.
Content, lifecycle and raw upstream bodies use separate optional senders.

The buffer retains at most **32 MiB** of accounted memory and **4096 batches**.
Accounting includes queued and in-flight records and their retained allocations;
these limits do not describe whole-process RSS. Producers never wait for network
or disk delivery. Capacity pressure evicts the oldest available batch; an
in-flight batch remains immutable. An individually oversized record is dropped
without displacing the healthy backlog. Dropped observations do not reject or
replay a valid model request.

A batch is sealed before its first send and keeps its content-addressed batch ID
and original bytes on retry. Management verifies the workload, current process,
control epoch and confirmed configuration, then commits records and idempotency
checks in PostgreSQL before acknowledging. A lost response can be retried without
double billing. An acknowledgement proves the receiver transaction committed;
it does not make the remaining Gateway memory durable.

A prolonged Management/PG outage can exhaust the buffer. A crash, forced kill or
Pod replacement loses unacknowledged memory. There is no restart replay or exact
count for an unobserved crash tail. Use provider evidence when reconciling a gap;
do not infer zero usage or a complete bill from an empty queue.

## Shadow billing

Direct remains the sole source for existing reports. The optional shadow path
records a second, independent sample for selected workspaces. It cannot spend,
release or replenish quota, start a second inference, change live financial
totals or repair historical losses. No local recovery files are created.

The Gateway records intent before a model or classifier send, including calls
without a budget. Completion records known usage, partial usage, an unknown
outcome or evidence that nothing was sent. A missing receipt must never be
interpreted as zero. The shadow transport waits at most 500 ms per event.
This can affect request deadlines. An unconfirmed shadow write alone does not
reject the request. A crash before delivery may still lose that event.

Management authorizes the live node, process, workspace, control epoch and
offered bundle revision. It protects the stamped event with the Management
protection key and binds it to the stream key. Only Management needs access to
the stream. The write path waits for XADD responses before issuing WAITAOF on
the same physical connection. Each confirmed batch requires AOF persistence on
the primary and at least one replica. Failover to a different replica can still
lose data. The supplied pricing must be compared with the original bundle
before any future promotion to authoritative billing.

Each workspace has a billing-v1 consumer group starting at 0-0. A worker reads
new entries and claims abandoned ones after 60 seconds. It checks the protected
source without requiring the historical process to return. PostgreSQL records
the authenticated attempt and phase with a unique key and a payload digest.
Duplicates are harmless. Conflicts go into quarantine. Both phases must agree
before valuation. The request and session erasure fences apply to replay.
Content-only erasure keeps permitted accounting. Full erasure clears the
evidence payload and valuation while retaining replay markers.

The shadow-only cleanup script checks ACLs, then acknowledges and deletes just
the pending entry with a committed PG disposition. There is one consumer group.
Never attach another group, truncate the stream by age, reset its cursor or
enable eviction. Unread and pending entries are needed for recovery. If decryption
fails, the event stays pending. Restore the matching protection key and inspect
the consumer logs before resuming. A lost pending entry is a data integrity incident.

Run the observation bootstrap with the migration role before enabling this
feature. Use a bounded trial, monitor memory, replication, AOF health, oldest
pending age, unread backlog and PG shadow growth. Shadow rows require explicit
retention planning. Quiesce traffic and verify all entries have been processed
before removing the workspace from the allowlist, changing stream credentials
or rotating protection keys. Backups of PG alone cannot restore in-flight events.
Use [the deployment guide](enterprise-helm.zh-CN.md) for the allowlist and comparison queries.

## Graceful Gateway termination

Gateway closes new request admission before listener shutdown. Readiness returns
HTTP 503 with `status: not_ready`, and new model requests receive `GATEWAY_DRAINING`.
Already accepted requests have up to 90 seconds to finish.
It then drains the three local producer queues under a shared 5-second deadline
and gives Direct delivery a final 5-second reporting window while its authenticated
transport remains available. Tier 2 drains independently in that reporting window.
At expiry, remaining Direct records are discarded and counted as dropped. The exit
receipt distinguishes completed delivery from an incomplete/discarded backlog.

The Kubernetes manifests allow 130 seconds, including a 10-second `preStop` wait
for endpoint removal. Increasing Pod grace alone does not change the application's
90-second request window. Keep the process as PID 1 or use `exec` so it receives
SIGTERM. A PodDisruptionBudget preserves an available replica during voluntary
eviction; it does not make pending observations durable.

## Private delivery metrics

The authenticated Gateway automatically serves `GET /metrics` on port 9317
on the same bind address as its model listener. A loopback bind stays local.
In Kubernetes, allow only trusted scrapers to reach this unauthenticated Pod
port. Reserve it before rollout. A port conflict fails startup. File mode
does not open the listener. The 32 MiB and 4096-batch limits are built in.
The listener is separate from the model listener and exposes only delivery
counters/gauges, without request identities, credentials or body content:

| Metric | Meaning |
| --- | --- |
| `hiroute_usage_queue_batches` | Pending batches, including staged ingress |
| `hiroute_usage_queue_bytes` | Accounted retained buffer memory |
| `hiroute_usage_oldest_batch_age_seconds` | Age of the oldest retained observation |
| `hiroute_usage_retries_total` | Retryable delivery attempts |
| `hiroute_usage_rejected_total` | Rejected observations or reports |
| `hiroute_usage_dropped_total{unit="records"}` | Records discarded by the Direct buffer |
| `hiroute_usage_dropped_total{unit="batches"}` | Batches discarded by the Direct buffer |
| `hiroute_usage_producer_dropped_total{channel="…"}` | Known record losses before Direct admission, counted by the local producer |
| `hiroute_usage_last_ack_timestamp_seconds` | Last Management acknowledgement of a Direct batch |

The producer counter exposes three series per process, labeled `execution_fact`,
`run_relation` and `native_continuation`. Records dropped by a producer are
counted at the point of loss, including records discarded when settling a
compacted range. Acknowledging a gap settles the producer's missing sequence
range. Direct reports carry only data records. Repeated or overlapping gap
declarations leave the record counter unchanged. Scraping reads in-memory
counters without filesystem work. Alert on sustained backlog growth, old
pending data, rejected delivery and increases in either drop counter.
Readiness and Redis health are separate from accounting delivery progress.

The optional top-level Helm `monitoring` configuration creates a
namespace-scoped Pod-discovery Role/RoleBinding and a ConfigMap for an existing
Prometheus collector. It discovers the named `usage-metrics` container port on
each running Gateway and retains Pod UID and instance labels. The model Service
never exposes the metrics port. The [monitoring template](../deploy/helm/hiroute/templates/usage-monitoring.yaml)
contains the discovery configuration and rules without requiring a monitoring CRD, and can also be rendered for plain `kubectl apply` via `helm template`.
Setting `monitoring.enabled` to false omits discovery resources without changing
the listener or reporting. Load the configuration and rules into Prometheus.
Connect Alertmanager separately to deliver notifications.

`HiRouteUsageProducerDropped` alerts on a five-minute increase for any producer
channel even if Direct delivery is healthy. `HiRouteUsageDropped` continues to
track Direct buffer discards. The other rules alert on receiver rejections, a
nonempty backlog older than 30 seconds for two minutes, and unavailable or
missing scrape targets. Counter resets do not count as new losses. A process
lost between scrapes can still have an unobserved tail. An external monitor must
detect collector failure.
The [rule scenarios](../deploy/helm/hiroute/tests/usage-rules.test.yaml) cover idle
queues, backlog duration, producer loss with healthy Direct delivery, Direct
discards, rejections, counter reset and missing targets.

## Configuration and optional capture

Each new Gateway process starts without configuration and must install a full,
valid authenticated snapshot before readiness. Configuration and credentials are
never restored from historical accounting. Snapshot expiry prevents new sends
according to the existing request boundary; requests already sent retain their
original accounting identities.

Replay and optional Content use separate temporary roots. Replay contains
request-local execution state. Managed Tier 2 Content uses an exclusive 512 MiB
`emptyDir` and bounded queues; it is not an accounting backup. Management enables
its receiver with `tier2.managed_capture: true`; Gateway uses
`--tier2-managed-content`, `--tier2-content-directory` and `--tier2-timeout-ms`.
The workspace content policy defaults off and reaches Gateway through SyncConfig.
Authenticated Pod/process identity supplies Tier 2 bindings automatically.
Disabling capture does not rewrite historical capture status. Raw upstream capture
has its own policy, retention and bounded sender.

## Optional Tier 2 observation

The enterprise launcher accepts a `Tier2ReportPort` and an explicit Content
capture setting. Lifecycle and conversation Content each use their existing
ordered, byte-bounded producer. Its worker holds queue credit through receipt.
The HTTP request path performs no management RPC. Disabling Content suppresses
request and response capture and closes the Content send path. Enabling it uses
the existing semantic capture projection, which excludes opaque provider state.

A verified workspace/control epoch opens two fresh streams at sequence 1. The
sender announces their identities with the installer's Pod and process identity.
Later revisions in that scope keep the same streams. A request carries its own
frozen bundle through queueing and overflow. A lost reply retries the identical
envelope. A confirmed retryable rejection gives the prerequisite time to arrive.
The worker reports terminal loss with an ordered gap heartbeat.

Lifecycle drains the available backlog in batches of up to 128 records under
the existing 256 KiB batch accounting limit. It sends a single larger record
when needed and adapts to smaller receiver limits. Sending stays ordered by stream
and frozen source. Content keeps its own lane and queue. The lifecycle queue
reserves one eighth of its existing byte budget for request and attempt
boundaries, first accepted frames and zero-byte terminal frames. Under sustained
pressure, later nonempty frames can hit their byte ceiling before these
boundaries do. The reserved capacity can also fill when the receiver is slow.

Enterprise lifecycle merges only adjacent missing sequences. Loss metadata is
bounded by the number of queue reservations plus a tail range and the current
heartbeat. A merged range across request revisions keeps the source of its final
missing sequence. Content retains its bounded range compaction, which can discard
intervening queued records.

The Gateway logs a sampled `gateway Tier2 lifecycle queue` summary when loss
or NACK counts change. Embedders can read the current stream via
`Tier2SenderMonitor::lifecycle_queue`. Compare `data_dropped` (actual local data
record drops), `publish_dropped` (the subset refused before delivery) and
`frame_pressure_dropped` (the subset refused at the frame byte ceiling) with
`settled_gap_ranges` and `settled_gap_sequences` (ranges and their cumulative
width settled by the local worker). Local settlement can include fenced
retirement. Counters reset with each lifecycle stream.

Mount a dedicated disk-backed Kubernetes volume with `emptyDir.sizeLimit: 512Mi`
and point `Tier2SenderOptions.content_directory` at a private child on that mount.
For example, mount the volume at `/run/hiroute-content` and use
`/run/hiroute-content/spill` as the owned directory. Keep Replay on its
own mount. All Content stream
generations share one 512 MiB file quota. The sender monitor exposes queue high
water, current and peak reserved disk bytes, retained file bytes and cleanup
failures. Tier 2 receipts do not acknowledge Direct usage batches.

Replacement starts new producers. Recognized prior-process Content scratch is
discarded under the exclusive lock. An empty or replaced volume also admits
an unknown tail. Management can associate the new announcement with the prior
process, but discarded file bytes give no exact count of missing sequences.
Known loss comes from producer declarations. The authenticated transport and
management coverage query must preserve this distinction.

The Gateway embedding entry is `standalone_control_plane_with_tier2`. The
standalone binary needs the management transport binding to select this entry.
The frozen control protocol's SyncConfig and ReportUsageBatch continue to
serve configuration and Tier 1.

### Per-request Content policy evidence

The authenticated enterprise Gateway freezes its effective Content capture
policy when the request enters observation. The terminal Tier 1
`execution_fact` carries `fact.content_capture_enabled`. `true` requires both
the configured capture option and a matching installed Tier 2 scope for the
request's frozen workspace and control epoch. A disabled option, missing
Tier 2 sender, or unavailable matching scope yields `false`. Scope changes
during the request leave its recorded decision intact. The field records
policy. Capture coverage, delivery, and retention still require their own
evidence. Released senders and local `--role all` omit the field. An absent
field means the request has no recorded policy. Lifecycle, Content envelopes,
and OTel carry no copy of this field.

Use matching Management and Gateway writers/readers. Retain the original
fact and digest on retry. A committed PG acknowledgement does not restore a
Gateway process's volatile queue after a crash.

## Redis key and mutation boundaries

The configured prefix is omitted below. Session state starts with
`session:<realm>:<session-id>:`. The [key builder](../crates/gateway/src/shared_state/mod.rs)
derives the realm from workspace and control epoch. Each observation session ID
has its own index and deletion barrier. During HMAC rotation, verified aliases
link the old and new identities so deletion can fence both. Family addresses
include a digest derived with the selected identity key.

| Key family | Stored data | Lifetime and handling |
| --- | --- | --- |
| [`hold:<digest>:<branch>`](../crates/gateway/src/context_hold/mirror.rs) | Message count, instruction and history digests, preference fingerprint, native checkpoint, response evidence and revision metadata | Default idle lifetime of one hour. A conflict prevents stale affinity from overriding a newer decision. |
| [`ah:<digest>`](../crates/gateway/src/agent_turn_history/store/shared_codec.rs) and `:gap` | Owned turn and branch snapshots, decisions, execution evidence, bounded visible text and tool names, and a gap marker | Default idle lifetime of one hour. Visible parts are limited to 4 KiB each and 64 KiB per scope. Treat snapshots as sensitive even when optional Tier 2 capture is off. |
| [`reasoning:<digest>`](../crates/gateway/src/responses_reasoning/store.rs) | Fingerprints, source identity and protocol flag, or an ambiguous-source marker. The `:lru`, `:expiry` and `:operations` sorted sets track eviction and retries. | Bounded source evidence with a one-hour idle lifetime. An unknown origin cannot establish continuity. |
| [`index`, `aliases`, `barrier`](../crates/gateway/src/shared_state/namespace.lua) | Session members, linked identities during key rotation and a deletion generation | Fence linked identities before clearing indexed state. The barrier has no automatic expiry. |
| [`runtime:<namespace>:<target>`](../crates/gateway/src/runtime_state/redis.rs) | A binding or credential generation's health, generation and backoff step in `:state`, with separate `:cooldown` and `:lease` keys | Cooldown and lease keys expire independently. The state generation can outlive them. |
| [`quota:<ledger-address>`](../crates/gateway/src/key_spending/redis.rs) | Policy and grant digests, opening, available, occupied and spent amounts, reconciliation flag, per-request `:reservation:<id>` hashes, `:pending` and `:reservations` indexes | Recover expired unsent reservations. Preserve unresolved sent or unknown outcomes. [Pruning](management-postgres.md#prune-retired-key-reservations) requires both an expired period and seven days in a settled or released state. |

The last two families use independent addresses outside the session prefix.
Session deletion cannot release a spending reservation. TLS protects transport.
[Optional content encryption](gateway-redis.md#shared-session-invalidation)
binds an Agent history payload to its Redis address. A hashed address alone
does not encrypt its contents. Redis does not hold pending Direct batches,
the authoritative configuration or the committed Tier 1 ledger.

Each session CAS supplies `(state_epoch, branch_id, base_revision, op_id)`.
Creation allocates a fresh unique state_epoch. In one Lua execution, check deletion
generation and state/branch/base revision, then apply the mutation, advance revision,
refresh the permitted TTL/index and record the committed op_id/result. An op_id in
the recent window returns its original outcome without reapplying effects. A
conflict or retry outside that window rejects writeback and marks gap; it never
guesses whether the operation succeeded. Window N and connection/operation timeout
values remain T65 calibration inputs, not unmeasured product guarantees.

Redis loss preserves allowed service on healthy nodes. A local mirror is usable
only when the next client input independently proves continuity to its latest
version. Public/common prefixes do not prove the latest version. Otherwise mark
gap and continue permitted single-node processing without replaying upstream work.
Explicit Local mode differs from losing Redis while using a limited shared Key;
the latter cannot bypass reserve by switching to Local. Redis failover is excluded.

## Session continuity and deletion completion

The [Gateway request lifecycle](../crates/gateway/src/core_runtime.rs) records
completion of the final downstream body write and confirms the tool handoff
only after the write succeeds. That observation cannot prove client receipt
or tool execution. An interrupted write cannot supply this evidence.

The [shared history coordinator](../crates/gateway/src/agent_turn_history/shared.rs)
commits the captured history at request completion. It checks ownership,
the current branch and revision, identity validity and deletion fences.
The commit has a 500 ms budget. A failed commit marks a local gap and attempts
to record the gap in Redis. The Gateway never repeats inference to repair history.

A replica loading the next turn reads the current shared snapshot directly.
It checks identity and remaining TTL and needs independent evidence in the
new input to continue the prior turn. A common prefix alone is insufficient.
If the next request arrives before the prior update is visible, the reader
cannot assume the missing update was delivered. There is no separate prepared
record or promotion poll. [Responses reasoning](../crates/gateway/src/responses_reasoning/store.rs)
uses its own source evidence and direct Redis reads and writes.

Deletion has three separate completion points: PG transaction commits existing
tombstones/body deletion/compensation; Redis barrier plus indexed branch cleanup
commits; all affected local mirrors are acknowledged cleared, destroyed, or
actually expired. A heartbeat timeout alone is not mirror deletion. Disconnected
mirrors use an absolute expiry from their last trusted synchronization; local
reads cannot extend it. Reconnect applies deletion pages before Redis access or
writeback; an expired cursor clears all mirrors. PG unavailability cannot return
local deletion success. Restored PG uses a new epoch and isolates later old-epoch usage,
Redis and compensation work.

## Required vectors

| Vector | Expected outcome |
| --- | --- |
| New process, including same Pod UID | Empty configuration and NotReady until authenticated full sync; unacknowledged prior-process memory is lost. |
| PG ACK lost after commit | Same process retransmits identical batch/event IDs; one committed event and fee. |
| Direct buffer capacity exhausted | Oldest available batch is dropped and counted; model foreground remains nonblocking. |
| SIGKILL / OOM | Unacknowledged memory may be lost; unobserved tails stay unknown and require supplier reconciliation. |
| Graceful shutdown | Close admission, drain accepted requests and local queues, then bounded reporting; count remaining dropped data. |
| Session expired, then old CAS | New state_epoch; reject old mutation/gap. |
| Lost CAS reply, op_id inside / outside N | Return original outcome / reject ambiguous late write with gap. |
| A mirror v1, B committed v2, then Redis loss | Common prefix cannot authorize v1 continuation or overwrite; gap if latest state cannot be proved. |
| Interrupted final write or failed history commit | Never infer client receipt. Require independent evidence for continuation and expose a gap if continuity cannot be established. |
| Limited Key, upstream sent but usage missing | Keep Unknown settlement; no fabricated zero or reusable unreserved quota. |
| Late CAS or usage after deletion | Barrier/tombstone wins; no resurrection. |
| Disconnected mirror during deletion | Report PG/Redis completion separately; retain mirror obligation until actual clear/destruction/expiry. |
| Restore old PG with delayed old-epoch usage/compensation | New control_epoch isolates old work; restore only checkpoint-consistent data/barriers. |

Vectors require revision-bound evidence through their owning production paths.
Unit or fixture success does not establish cross-replica or real-service acceptance.

## Upgrading an existing deployment

Deploy matching Management, Gateway and manifests together. Old accounting-volume,
producer-registration, authority-file, registrar, usage-mode and Direct-enablement
settings are no longer accepted. Drain pending usage with its matching prior
binary before replacing it, and retain original volumes and evidence according
to the operator's retention policy. The new process never replays those volumes.
Keep PostgreSQL backup/recovery and SQLite WAL/SHM procedures for their own stores.

See [management SyncConfig](management-gateway-sync.md),
[Kubernetes deployment](enterprise-kubernetes.zh-CN.md),
[Helm deployment](enterprise-helm.zh-CN.md) and
[acceptance](enterprise-deployment-acceptance.md).
