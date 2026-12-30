# Enterprise Gateway state contract

Enterprise Gateways are stateless Deployments. They obtain configuration through
TLS-authenticated SyncConfig and report usage directly to Management. PostgreSQL
is the durable authority for committed accounting, configuration and observations.
Gateway has no local accounting journal or configuration-recovery store.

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

All keys share a configured tenant prefix and Redis hash tag derived from
workspace/control_epoch. Keys contain HMAC-derived session identities, not raw
client IDs. Management and Gateway use distinct least-privilege ACLs and TLS/CA
configuration. Optional application encryption protects stage snippets; it never
changes identity, deletion or CAS semantics.

| Family | Data / lifetime | Mutation and recovery |
|---|---|---|
| `session:<session>:history:<branch>` | AgentTurnHistory, 1h idle TTL | Four-tuple CAS and write-through bounded local mirror. |
| `session:<session>:hold:<branch>` | ContextHold fingerprints/route stickiness, 1h idle TTL | Four-tuple CAS; conflicts invalidate stickiness instead of overwriting. |
| `session:<session>:reasoning:<branch>` | Reasoning source fingerprints, bounded LRU/relative TTL | Same version/deletion checks; absent origin uses existing conservative behavior. |
| `runtime:<scope>:<generation>` | Key/model cooldown and probe lease | Own cooldown/lease TTL, independent of session idle TTL. Recovery reads shared state; a local mirror never overwrites global cooldown. |
| `session:<session>:index` | Branch/key membership and HMAC transition aliases | Updated atomically with session mutations and covered by deletion scripts. |
| `session:<session>:barrier` | Deletion generation and operation ID | Establish before branch/index removal. Retain through every admissible replay horizon; retain indefinitely when safety cannot be proved. |
| `quota:<key>:<period>` | Shared limited-Key reservation/settlement | Atomic reserve → mark_sent → settle. No new reservation means no outbound attempt for that limited Key. |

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

## Prepared, delivered and deletion completion

Before a terminal downstream frame, write prepared with a short bounded deadline
(initial proposal 150–200ms, awaiting T65). Failure keeps the local mirror and lets
the original stream finish; it never replays the provider. Promote asynchronously
only after this request's transport boundary: HTTP/1.1 final zero-length chunk,
HTTP/2 terminal END_STREAM, or the entire fixed Content-Length body.

The concrete transport returns request-local write evidence. Pingora H1 waits for
its framing completion and flush. H2 queue admission is insufficient: the
connection's plaintext writer observes the complete target stream END_STREAM
frame and successful underlying flush. Other streams and later disconnects
cannot create or revoke that already completed fact. Nonstream Content-Length
is calculated from the fully materialized rewritten client bytes, not borrowed
from the provider's original body.

Promotion updates the same indexed candidate only when its original request,
state/branch/revision, operation and payload hash still match. It keeps the
payload and TTL unchanged and checks session deletion before every update.
Failed writes or flushes leave prepared without a delivery proof. The asynchronous
promotion never delays response bytes or replays the provider.

本跳完成按请求单独确认。HTTP/2 的发送队列接纳不代表写出；只有对应流的完整
END_STREAM 帧实际写入并成功 flush 后才可晋升。其他流或后续断连不能替代或撤销
已成立的事实。晋升保留候选内容和原 TTL，始终检查删除屏障，不表示员工已收到或执行工具。

Delivered proves only Gateway's completed downstream write. A takeover may use it
as a candidate predecessor; it does not prove employee receipt/tool execution.
Optional content encryption authenticates each payload against its exact Redis
address. Takeover verifies the stored-envelope hash before decoding the sibling
with its `:prepared` address, and main state with its own address. Wrong address,
key or ciphertext detaches optional history; a positive Redis refusal also clears
old offline-mirror trust. Promotion preserves the original opaque envelope.

The takeover reader atomically checks main state, the latest indexed candidate,
identity, deletion barrier, gap token and Redis time/remaining TTL.
Both phases still require the next input to identify that latest request: a
complete matching response immediately before the current input, or the strict
complete tool-result batch and original request prefix. A public ancestor,
ordinary text, ambiguous sibling, changed latest candidate or missing durable
record produces an explicit gap; the provider is never replayed.

A completed newer main-state request can supersede an older sibling candidate.
The latest CAS actor, completed request proof and independently matching current
input must agree; a revision increase alone cannot select a predecessor. Ordinary
text or an old A response cannot bypass a completed newer B request. Current
request response completeness is separate from permanently partial stage scoring:
a later complete response can establish its own edge without repairing old text.

A client-verified prepared predecessor carries separate request-local association
proof. It does not set the local-hop delivery flag or rewrite the Redis phase.
Import allocates fresh process ownership tokens and retains original turn,
branch, decision and execution identities. The pre-terminal snapshot cannot
recover missing scoring text or final provider facts; those remain partial or
unknown. Trusted Redis age, candidate remaining TTL and the producer's bounded
capture window constrain import; local access cannot renew an offline record.

接手同时核对主状态、最新候选、索引、屏障、gap 与 Redis 剩余 TTL。两种阶段都须以次轮完整响应前缀或严格工具结果独立确认最新前序。prepared 的
客户端关联证明不等于本跳写出；缺失的评分正文和最终供应商事实仍保持 partial/unknown。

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
| Prepared, delivered, interrupted terminal | Apply the three per-request transport boundaries; employee tool consumption remains separate. |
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
