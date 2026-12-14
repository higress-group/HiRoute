# Optional observation receiver

`PgTier2Store` consumes the existing strict Gateway content, lifecycle and gap
payloads. `Tier2Receiver` in management-rpc adds the fresh reviewed workload,
trusted producer assignments, bounded concurrency and one original deadline.
`ManagementHandle::tier2_receiver` supplies its already admitted repository.
The optional `hiroute.tier2.v1.GatewayTier2` service carries these calls on
management's existing TLS/TokenReview listener. Its independent descriptor and
Announce/Receive methods leave both frozen GatewayControl methods unchanged.
Management's `tier2` deployment object and Gateway's explicit Content directory
flag enable this path; absence preserves the previous startup behavior.

Each record retains its exact original `BundleVersion`. Historical verification
opens that retained encrypted bundle, checks its manifest hash and original
write-HMAC reference, and refuses another workspace, recovered epoch, missing
material or revocation. Current/maximum/previous keys are not substitutes. Old
lease expiry does not renew a lease or create execution authority. The write
transaction rechecks and holds current epoch, recovery and material witnesses.

Content begin/append/finish/abort coordinates remain immutable. The stream
sequence and chunk ordinal have separate meanings. An append can acknowledge
durable staging without acknowledging a complete blob; a verified complete blob
is explicitly listed in `acknowledged_blobs`. The receiver returns a processed
prefix ending at its first NACK only after committing that prefix. A rejected
record rolls back its staged publication and attached loss range. Identical
ACK replay returns the original feedback, subject to current erasure fences.
If a staged append reaches the retained byte limit, its exact SQL constraint
produces an existing terminal `InvalidEnvelope` NACK with field
`retained_capacity`. The prefix and rejection metrics commit together. A
stream sequence marker repeats the capacity NACK after a lost receipt even
if space has freed up. The producer's gap accounts for that sequence and
removes the marker. The queued suffix then follows normal receive rules.

Only retained committed Tier1 requests establish request, session, correlation,
attempt and original bundle attribution. Lifecycle is optional telemetry and
never creates a billing event, closes an execution request or improves an
execution fact's completeness. Unknown prerequisites remain retryable. Payload
roles/kinds mirror the existing capture producer: no system/developer/setup,
opaque provider state, raw upstream ownership or encrypted reasoning capture.
Visible reasoning remains allowed under the existing policy and does not become
assessment content. Disabling content rejects body records without recording
their bytes or declaring the policy decision to be capture loss.

PG staging keeps bounded chunks and hashes. Publication streams them to the
original historical HMAC; original IDs, media and digest remain unchanged. Live
text blocks and bounded legacy reads verify separate PG SHA256 proofs. Cursor
signatures never authenticate body bytes. Binary content remains a reference in
the V2 text view and is not converted to fabricated UTF-8. Text indexing keeps
the existing original byte offsets and cross-block overlap.

`observation_tier2_usage.retained_bytes` accounts for staged Tier 2 chunks and
retained upstream wire payloads within one workspace/control epoch. Their shared
trigger enforces the workspace's capacity (512 MiB by default) under the same
row lock that guards byte accounting.
A rejected insert and its byte charge roll back together. Deletes release the
charge, including when an existing counter is already above the ceiling. Text
publication removes its staging chunks and releases their charge. Published text
has its own retention lifecycle.
The Gateway's local spill volume has a separate quota and accounting.

Coverage reports explicitly describe the **accounted prefix**. Received records,
measured declared losses and unconfirmed missing intervals remain distinct.
Gap interval unions cannot duplicate counts or borrow another session's reason.
Declared loss intersecting an open/affected content capture remains partial after
later finish. Lifecycle gaps never alter Tier1 amounts. `Tier2TailNotice` stores
only a cause and original registered producer coordinates: no invented sequence,
count or replacement bundle. An uncertain tail keeps a ratio unavailable and
is not silently repaired by later traffic. A complete observed prefix does not
prove that an unreported volatile tail never existed.

Management Sessions reads classify each request using the optional
`content_capture_enabled` on its committed Tier 1 `RequestFinished` and
retained Tier 2 evidence. A missing policy or expected finish alone leaves
status unknown. A false policy without conflicting capture evidence means
`not_captured`. An abort, declared capture loss, missing recorded segment, or
open capture on a closed epoch or durably revoked stream means `partial`.
Expected finished directions establish `complete` when there is no
contradiction. Session deletion and expiry retain precedence. A mixture of
complete and intentionally uncaptured requests has no single known status.
Session reads resolve old stored partial projections from that same evidence.
The PG catalog publishes the request's optional `content_completeness` alongside
`roots_partial`, which also covers truncation of the returned root list.

`hiroute sessions status --tier2-coverage` requests this frozen report through
the existing authenticated management status operation. Its strict optional
query carries only the report view and a stream limit from 1 through 200; the
management authority supplies the workspace and the PG adapter checks its
current, recovery-ready control epoch in the same read-only snapshot. Run-scoped
readers cannot obtain workspace coverage. The ordinary status and Tier 1 loss
views keep their existing request and response shapes. This read never binds a
new cursor authority or initializes a workspace.

The query schema installer adds this complete namespace under the existing T16
session migration owner. It admits the complete T95 source layout when no T35
namespace exists; partial retained T35 layouts are preserved and refused. All
state belongs in the same management PG backup, without temporary SQLite or
body files. Request deletion cascades staged state; the T34 transaction also
calls `purge_request` for content-only erasure. The existing original-request
retention deadline never moves to a retry's receipt time. Permanent request and
content tombstones plus session time barriers reject late publication.
The installer adds the nullable policy projection and the Tier2 capacity
rejection table through `bootstrap-observation`. That command also replaces
the shared byte-accounting trigger function. Run it with the migration role
before starting Management from this revision, including when upgrading a
restored copy, so the transaction capacity check is installed with the application.

The Gateway reuses its rotating projected CA/token and existing shared connection.
It binds the original pinned bundle before enqueueing, rather than substituting
its later active head. No Tier2 input enters Tier1 WAL, usage or accounting ACKs.

Production holder grants are explicitly management-owned: allowed channels and
an immutable authorization ID join an existing trusted WAL volume/holder. The
first announcement binds each channel to one current T12 process and exact stream
in the same transaction as its live-session check. Sends hold that session,
registration and grant through commit. The sender cannot grant itself a volume,
channel, workspace or Pod identity. In static mode, replacing a process or tuple
requires revoking the authorization ID and supplying a new grant. Revocation is durable
across replicas/reopen, including replicas holding an old file. Omission from a
file is not global revocation. Exact static tuple assignments remain supported
and grant no dynamic registration. See the bilingual
[deployment guide](../../../../../docs/management-gateway-sync.md#optional-tier-2-telemetry).

Managed Tier2 derives the holder and its channels from the existing trusted WAL
mount snapshot when `tier2.managed_capture` is true. Both channels can announce
at startup. Within one accounting epoch, a replacement process must pass fresh
TokenReview and match the current T12 process session before it can bind a new
tuple. Replaced bindings remain reserved in PG with uncertain-tail coverage.
Replace trusted WAL mounts through the existing WAL ownership workflow and
refresh the management replicas that read that snapshot.

For managed content writes, the transaction holds the live policy row through
commit and uses the exact retained bundle of the request. Both the current PG
switch and the bundle permission must authorize capture. Refused content receives
a terminal NACK and can be accounted through the sender's gap path. An ambiguous
database failure yields no receipt. Lifecycle and gap records keep their own
admission path. Disabling capture leaves previously committed observations under
their existing deletion and retention policy.

## PostgreSQL Tier 2 receipt storage

The Tier 2 schema version 2 stores each new committed event as a receipt. It
shares the original workspace, control epoch, channel and producer tuple through
one stream key, stores the SHA-256 in 32 bytes, and retains the event ID, unsigned
sequence, exact source bundle, original contiguous watermark and optional
content acknowledgement. The receipt sequence supplies the original accounted
watermark. The data-record flag distinguishes received events from gap
heartbeats when a later loss declaration overlaps old sequences.

Take a complete management PostgreSQL backup and stop the Management processes
sharing that schema before running `bootstrap-observation` with the migration
role. Start those processes on the new revision together. Version 1 receivers
only read the legacy table. The migration rejects legacy inserts and updates,
including writes from a stale process. For binary rollback use the complete
pre-upgrade backup with its matching binary. Apply the same schema upgrade to
version 1 restores before qualifying or starting the new Management processes.

The existing retention worker converts up to 128 receipts from one stream in the
current epoch and up to 128 from one rotating, authorized historical epoch per
pass. A first pass may allocate the stream key. Subsequent batches seek from a
durable cursor. Copy, legacy deletion and cursor advancement commit together.
Content admission, erasure barriers and replay checks still apply. Full request
retirement already cascades to `observation_tier2_lifecycle` through its request
foreign key. Content-only erasure retains its existing lifecycle behavior.

Use the PostgreSQL catalog and per-epoch progress row to monitor physical size and
conversion backlog. Replace `hiroute` with the configured schema. The first query
reports relation-wide heap, TOAST and index allocation, plus estimated live and
dead rows. The live-row estimate for `observation_tier2_event` is the total
legacy backlog across all scopes. The second query uses the progress primary
key. `moved` counts committed copies and `drained` means the cursor reached the
end of that epoch. A missing progress row means the pass has yet to report
progress. Epochs outside authorized recovery lineage retain their original rows.

```sql
SELECT relname, pg_table_size(relid) AS table_bytes,
       pg_indexes_size(relid) AS index_bytes, pg_total_relation_size(relid) AS total_bytes,
       n_live_tup, n_dead_tup, last_autovacuum, last_autoanalyze
FROM pg_stat_user_tables
WHERE schemaname = 'hiroute' AND relname IN (
  'observation_tier2_event', 'observation_tier2_receipt',
  'observation_tier2_receipt_stream', 'observation_tier2_lifecycle'
);

SELECT moved, drained
FROM hiroute.observation_tier2_receipt_compaction
WHERE workspace = :workspace AND control_epoch = :control_epoch;
```

Track the legacy table, compact receipts and lifecycle separately from the
staging/wire byte quota. Compaction makes dead pages eligible for PostgreSQL
vacuum and reuse. Physical volume recovery depends on vacuum and index layout.
Size the volume for the migration overlap and retained replay identities.
Compaction keeps one proof per accepted sequence, including for a lost ACK
that arrives long after the original request. A finite receipt retention limit
would need an authenticated producer replay closure contract.

The existing retention error counter and `management Tier2 receipt compaction`
log report unexpected errors. A failed transaction leaves its cursor and legacy
rows available for retry. The worker yields when a database lock wait reaches
25 ms. Investigate persistent errors with the recorded SQLSTATE and progress
row. Use the existing backup and database maintenance procedures for bloat.

## Management capture storage policy

`PgObservationStore::capture_storage_status` exposes the shared staging/wire byte
counter. Owner mutations additionally require `ManageRetention`. The capacity
(default 512 MiB, configurable from 1 MiB through 1 TiB) lives on the same row as
`retained_bytes`; the accounting trigger locks that row before admitting either
staged chunks or upstream captures. Lowering capacity preserves existing data
and prevents further additions until sufficient bytes are reclaimed. Tier2
staging counts the rejected sequence once and records the decoded chunk
length in the receive transaction after rolling back that record. Raw
upstream uploads record rejections in their own bounded transaction after
the upload transaction rolls back.

New upstream-wire rows store a versioned zstd envelope with raw request and
response bytes and small JSON metadata. Reads reconstruct the same authenticated
JSON response. Legacy rows are still charged for their stored JSON. The counter
uses `octet_length(body)`, including the new envelope, before PostgreSQL
TOAST or other physical storage overhead. Raw retained lengths come from the
decoded byte sequences. Observed lengths include bytes beyond a truncated
prefix. The envelope records the original upload JSON length and binds to the
unchanged upload digest used for replay. Exact JSON whitespace and escaping
are transport details. Gateway capture and delivery keep the existing protocol.

`PgObservationStore::compact_upstream_wire_capture` is an explicit maintenance
entry for one current-epoch request and attempt, using owner retention authority
and the existing content fence. It preserves the row identity and expiry, and
writes a smaller body and the counter delta in one transaction. A retry after a
timeout can safely find the completed row. Startup does no conversion. Old
management binaries require the matching pre-change backup to read after compact
rows are written. Upgrade all management readers of the shared store before
enabling the new writer.

The configurable capture retention is 1–7 days from the original request start.
Policy changes advance a monotonic expiry watermark, so shortening and later
lengthening retention cannot reveal content that already expired. Content,
catalog, ancestry, raw-wire and text-search reads honor that watermark before
physical cleanup. Maintenance and the owner cleanup command share a 64-request
pass under the observation write lock. It expires individual attempts, forks
and content IDs and keeps their replay markers. Only explicit deletion or
full request retirement uses the request tombstone. Late Tier 1 usage can still
settle after capture expiry. Recovery maintenance rotates through one authorized
historical epoch per pass and invalidates current read cursors in the same transaction.
Run `bootstrap-observation` before starting the upgraded management service to
install capture expiry markers and the Tier 2 capacity rejection table.
`cleanup_pending` reports whether further expired captured requests remain.
This byte counter covers staged Tier2 chunks and upstream wire payloads; published
managed-text storage retains its existing accounting and garbage collection.
