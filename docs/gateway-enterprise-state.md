# Enterprise Gateway state contract

This is contract 2 (T06) of the confirmed enterprise platform design. The shared
`hiroute-control-protocol` schema owns SyncConfig and ReportUsageBatch; this
document owns Gateway persistence and shared-state boundaries. It does not change
standalone file mode or the daemon's default Local stores.

## Tier 1 WAL

| Boundary | Contract |
|---|---|
| Streams | Existing `execution_fact`, `run_relation`, `native_continuation` byte-bounded nonblocking producer queues. Content/lifecycle/OTel are excluded. |
| Identity | Preserve producer ID/epoch, stream ID, sequence, event/request IDs and the exact existing envelope bytes. Capture the request's complete BundleVersion before enqueueing; never attach the installer's current head later. |
| Local acceptance | A queue admission is volatile. A local sink ACK requires immutable segment bytes and their directory entry to pass the existing platform durable barriers. It is not a PostgreSQL ACK. |
| Storage | Explicit enterprise WAL directory on an exclusive retained PVC, separate from Replay/Content emptyDir. Private files, one kernel-held writer lock, checksummed immutable segments. No configuration, credentials, tokens, HMAC key, prompts or response bodies are configuration-recovery inputs. |
| Recovery | Reopen the same directory under its exclusive lock; verify segment digest and schema before yielding original records. Never regenerate event IDs/epochs/sequences. A new process registers fresh producer identities before traffic and remains configuration-empty until a full authenticated sync. |
| Tail uncertainty | Durable startup registration names each producer epoch. An unsealed producer may have an unknowable volatile tail after SIGKILL, even when its last segment is intact. Do not claim its last durable sequence is its last executed request. |
| Exact loss | Existing producer gap records name discarded sequence ranges (queue capacity, sink failure). A failed/unconfirmed local write is not proof that no bytes reached disk: recovered data with the same identity takes precedence over an overlapping loss declaration. Never count the same event twice. |
| Corruption | Preserve bad/unknown files; do not initialize over them or skip a committed corrupt segment. Unpublished `.hiroute-write-*.tmp` files are not acknowledged segments and imply possible tail uncertainty. |
| Watermarks | Track durable records and declared holes separately. ReportUsageBatch may acknowledge only a contiguous PG-committed prefix, never an unseen hole. T14 owns ACK application and physical reclamation; T13 never deletes unacknowledged segments. |
| Epoch restore | Records retain their original control_epoch; recovery under a new control_epoch isolates old backlog. They are not relabeled or automatically mixed into the restored database. |

A producer-wide gap can span requests or epochs. Its queue control record has no
request snapshot to invent: preserve the original loss declaration without assigning
the current bundle. T14 must isolate an epoch-ambiguous declaration until it can
prove its reporting lineage; it cannot relabel an old or unknown range as current.

Per-batch immutable segments reuse the current producer batch limits (32 records /
256 KiB, retaining the legal single-large-record exception). Disk work happens in
the existing sink workers. Foreground model processing never waits for WAL I/O.
Startup examines directory/append metadata without decoding historical payloads.
Recovery/reporting validates each bounded segment before use and refuses corrupt
material; historical accumulation or corruption is not configuration authority.
### Graceful Gateway termination

Send SIGTERM to the standalone production Gateway on Unix or Ctrl-C on Windows.
Authenticated embedded Gateways enter the same drain through their managed shutdown
handle. Readiness returns HTTP 503 with `status: not_ready`. New model requests
receive HTTP 503 with `GATEWAY_DRAINING`, including requests on existing connections.
Already admitted requests keep their normal transport and deadlines through their
terminal writes and observation enqueue. The listener broadcasts shutdown after
these requests finish and the following two stages return.

1. `drain_execution_facts` gives the three Tier 1 queues one shared five-second
   window to reach their sink ACK or declared-loss frontier. Stderr records
   `drain_execution_facts=flushed` on completion. An incomplete local fence
   produces an incomplete receipt and a nonzero standalone exit.
2. The existing WAL reporter attempts one final pass under its confirmed generation.
   It runs concurrently with optional Tier 2 delivery for up to five seconds.
   The exit receipt reports the WAL disposition and Tier 2 completion separately.
   Management unavailability allows a normal exit after a successful local fence.
   `wal=retained` means the reporter could not confirm an empty backlog. The next
   owner can reopen unacknowledged records with their original IDs.

For Helm, allow time for the longest admitted stream, both windows and listener
shutdown within the Pod termination grace period. A forced kill retains the WAL's
existing volatile-tail uncertainty. Configure three disjoint private paths:

| Owner | Setting | Example mount and owned path |
|---|---|---|
| Tier 1 writer and reporter | `--wal-directory` | Retained PVC at `/var/lib/hiroute/wal`, private child `records` |
| Request Replay | `HIROUTE_REPLAY_ROOT` | Replay emptyDir at `/var/run/hiroute-replay`, private child `requests` |
| Optional Tier 2 Content sender | `Tier2SenderOptions.content_directory` | Content emptyDir at `/run/hiroute-content`, private child `spill` |

Startup checks for identical or nested roots, including resolved directory aliases,
before Content orphan removal. Helm controls volume type and retention. Process
termination runs each owner's existing cleanup and preserves the WAL claim.

The background reporter takes one open WAL, the current process identity, an
authenticated ReportUsageBatch port and a watch of the confirmed workspace and
control epoch. Standalone authenticated management starts one reporter on the
same WAL used by the observation queues. SyncConfig and ReportUsageBatch reuse
the workload channel, projected credentials and installer-generated process identity.
A cold process waits for the first successfully installed scope. A rejected
bundle or another revision within that scope leaves delivery active. A scope
change cancels an outstanding RPC and rechecks the original request versions.
Records from other scopes and producer gap declarations stay on the volume.

The loss reporter sends startup registrations and producer heartbeats over the
authenticated `ReportLossEvidence` RPC. Management checks the complete original
producer coordinates against its independently registered accounting epoch and
PVC holder. A scope mismatch leaves the evidence pending. If the WAL cannot
persist a heartbeat, the running Gateway can submit that exact declaration from
memory. Until a local write or management commit succeeds, a process loss can
destroy that copy. The evidence receipt acknowledges only the declaration.
The management status reader reconciles declared ranges with committed ordinary
sequences under the same identity. [Management loss receiver](../crates/management-rpc/README.md#reportlossevidence-receiver)

Each request carries eligible, unacknowledged records from one verified segment.
The segment digest and submitted offsets give an identical retry its original
batch ID. The sender checks the receipt's epoch, batch ID and each producer/stream
before applying any part. A cumulative prefix above the submitted stream maximum
requires a previously confirmed durable prefix in that same accounting scope.
Sparse or partial receipts leave the remaining records available for subsequent
passes, including when another segment fills a hole.

Confirmed stream prefixes and per-segment acknowledged offsets are private,
checksummed checkpoints. A matching RPC receipt covers only submitted offsets.
A partial checkpoint leaves the immutable segment intact. After every offset is
confirmed, the reporter removes the segment and then its checkpoint with a
directory barrier between the removals. Reopening a T13 volume begins with all
original records pending unless a validated segment checkpoint exists.

The StatefulSet uses a stable `<claim>-<statefulset>-<ordinal>` claim name and
`whenScaled: Retain`. One live process or recovery Job owns a claim at a time.
Scale-down leaves its unacknowledged WAL assigned to that ordinal; scale-up or an
explicit recovery Job takes the same lock and reports the original producers.
Operators remove a retained orphan only after its durable ACK obligations are
resolved. A lock is not a distributed storage fencing guarantee: the cluster must
prevent concurrent attachment/writers, and PVC takeover is validated in T52/T54.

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
own mount and the Tier 1 WAL on the retained claim. All Content stream
generations share one 512 MiB file quota. The sender monitor exposes queue high
water, current and peak reserved disk bytes, retained file bytes and cleanup
failures. Tier 2 feedback has no authority over WAL files or checkpoints.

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

Upgrade every Management Tier 1 receiver and reader before rolling any
Gateway writer that emits this field. The updated reader accepts the prior
execution digest and keeps its projected identity for facts without evidence.
Evidence-bearing terminals have an updated digest within the same envelope
version. Released strict readers reject them, including when the value is
`false`. Keep a compatible Gateway image for replay of WALs containing these
records and a compatible Management image for retained Tier 1 data. The sender
preserves original bytes and waits for a durable ACK. The RPC has no distinct
unsupported-schema outcome for an automatic downgrade.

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
identity, deletion barrier, gap token and Redis time/remaining TTL. For prepared,
it observes promotion for at most 50ms within the original request deadline.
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

接手同时核对主状态、最新候选、索引、屏障、gap 与 Redis 剩余 TTL；prepared 最多观察
50ms 晋升。两种阶段都须以次轮完整响应前缀或严格工具结果独立确认最新前序。prepared 的
客户端关联证明不等于本跳写出；缺失的评分正文和最终供应商事实仍保持 partial/unknown。

Deletion has three separate completion points: PG transaction commits existing
tombstones/body deletion/compensation; Redis barrier plus indexed branch cleanup
commits; all affected local mirrors are acknowledged cleared, destroyed, or
actually expired. A heartbeat timeout alone is not mirror deletion. Disconnected
mirrors use an absolute expiry from their last trusted synchronization; local
reads cannot extend it. Reconnect applies deletion pages before Redis access or
writeback; an expired cursor clears all mirrors. PG unavailability cannot return
local deletion success. Restored PG uses a new epoch and isolates later old-WAL,
Redis and compensation work.

## Required vectors

| Vector | Expected outcome |
|---|---|
| Same claim, new process / same Pod UID | Original durable records replay exactly; new producer epochs; empty configuration and NotReady. |
| PG ACK lost after commit | Retransmit identical IDs; one committed event/fee; retain WAL until confirmed prefix. |
| Disk writes blocked / queue full | Model foreground finishes; declared discarded sequences are exact; no invented supplier usage. |
| SIGKILL before first event fsync | Registered epoch has possible unknown tail; external supplier evidence is required for per-request reconciliation. |
| Session expired, then old CAS | New state_epoch; reject old mutation/gap. |
| Lost CAS reply, op_id inside / outside N | Return original outcome / reject ambiguous late write with gap. |
| A mirror v1, B committed v2, then Redis loss | Common prefix cannot authorize v1 continuation or overwrite; gap if latest state cannot be proved. |
| Prepared, delivered, interrupted terminal | Apply the three per-request transport boundaries; employee tool consumption remains separate. |
| Limited Key, upstream sent but usage missing | Keep Unknown settlement; no fabricated zero or reusable unreserved quota. |
| Late CAS or WAL after deletion | Barrier/tombstone wins; no resurrection. |
| Disconnected mirror during deletion | Report PG/Redis completion separately; retain mirror obligation until actual clear/destruction/expiry. |
| Restore old PG with delayed old WAL/compensation | New control_epoch isolates old work; restore only checkpoint-consistent data/barriers. |

Redis/PG/cluster rows are contract vectors until their owning implementation tasks
provide real-service evidence. T13 provides local-volume WAL/restart evidence;
it does not establish cross-replica continuation or persistent PG billing.
