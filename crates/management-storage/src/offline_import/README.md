# Explicit offline PostgreSQL import

Build `hiroute-offline-import` with the management-storage `offline-import` feature.
The normal management and Gateway startup paths do not invoke it or depend on SQLite.
Use the current PG migration identity and already bootstrapped product schemas.
Stop the local daemon, background writers and automatic restarts, and keep the
independent target management service stopped until reconciliation permits cutover.
The source reader holds its existing startup lock throughout capture and staging.

The explicit operator entry accepts `--config` and `--protection-key` (the protected
32-byte destination deployment key). `stage --source ROOT --scratch OUTSIDE_ROOT
--cutoff-ms UNIX_MS` binds the first source identity to the target. On an interrupted
retry, omit the cutoff: the command reads the committed cutoff and source ID from PG
and calls the reader's `resume`. A different source, cutoff, key or manifest is refused.
`status` prints closed operational fields only; database errors and source paths are
never rendered. Staging does not mark the target ready or start a serving writer.

The target has one import job, excluding mixing captures. A session advisory lock
excludes concurrent import processes. Each source table and each asset is one durable
transaction including its completed checkpoint. A failed or killed transaction
rolls its unit back. Lost commit replies are reconciled by byte-for-byte authenticated
replay. The importer re-reads completed units on resume, rejecting altered target
ciphertexts as well as source changes. Files stream into encrypted PG chunks; the
source verifies full length/digest before their checkpoint commits. Pending-write
and pending-GC inventory entries retain state without synthesizing missing bodies.
Rows preserve SQLite storage classes and ordinals. Live credential/grant material
is authenticated by the source and independently encrypted at the target. Raw
secret-store rows, restore materials and body bytes are encrypted at rest with
AAD binding source identity, unit, ordinal and content digest.

Preserve the source directory and its matching binary. No ordinary upgrade triggers
this import. Staging completion is separate from production mapping and business
reconciliation. After accepting new target writes, roll back through target backup
and recovery; do not replay the stale source over new target data.

Execution of compilation, tests and PG/fault qualification is reserved for the final
integrated main run. Required scenarios include source/key/cutoff mismatch, nonempty
target, competing importers, interruption during a table or file, lost commit reply,
ciphertext corruption, expired/pending body states and production-field reconciliation.

## Production projection and gate

`map --source ROOT --scratch OUTSIDE_ROOT --observation-key PRIVATE_KEY_FILE`
uses the stored capture identity. It imports control revisions, operation identities
and journal generations, immutable plan versions/heads/drafts, publication bytes
and active/LKG/prepared heads, managed sources/preferences/network/API associations,
typed source/pool/inventory and price projections, budget definitions and immutable
opening balances. It creates an isolated enterprise control epoch with readiness
false and independently rewraps live provider/grant material. Historical requests,
receipt projections, recorded settlement heads, legacy estimates, retained day
buckets, quality, native evidence and content map to production query tables.
Text content rebuilds folded chunks/offsets/grams. Source locators never become
target filesystem paths. The protected observation key must match the manifest;
use this retained authority when opening historical local-body queries.

`reconcile --source ROOT --scratch OUTSIDE_ROOT` authenticates the archive and
compares target projection fingerprints, policy summary, complete publication bytes
and heads, live credential bytes and deletion barriers. `--enable` changes epoch
readiness only when all required mappings pass. A failed gate leaves the epoch
closed. Operational output contains blocker codes, never body/credential payloads.

A source archive is not a substitute for a missing production consumer. Current
automatic cutover refuses sources with unresolved operation/grant recovery, CPA
references, external native targets, local execution budgets not yet provisioned
in their execution authority, or retained managed-text/delegation data for
which a serving adapter has not been supplied. The source and all encrypted staged
rows remain available for those owners to finish the mapping. Never bypass this
by changing the readiness column or resetting spending counters. Read the gate's
blockers before planning cutover; this implementation does not certify those
unmapped cases as completed T96 acceptance.

Worker Task/Run records are stored in the source Runtime database. Capture
inventory and the cutover gate check that actual owner, including terminal
records. The current enterprise composition does not install `DelegationTaskPort`
and management PostgreSQL has no Task/Run history adapter. Existing Worker
list/status/result/progress reads authorize the original task/run workspace
through the Local adapter and managed-text visibility authority. Consequently,
`Succeeded` plus cleanup `Complete` cannot, by itself, establish a readable
enterprise history or transferred Continue/native-cleanup rights. Those rows
remain encrypted in the original Runtime archive and cutover stays blocked until
an actual read consumer preserves the original identity, admission sequence,
content visibility and body/result references. Unfinished execution, continuation
release and native-root ownership additionally need their actual execution or
cleanup owner. Import does not rewrite terminal state, clear pending or map a
host path into a new execution authority.

Committed local capacity retirement is supported through its original request
tombstone, missing live request membership, known producer cleanup phase and exact
session/workspace. Mapping transfers the pending request/blob obligations into
destination maintenance queues and retains their source identity. Reconciliation
checks those actual barriers and queue inputs; completed tails additionally require
that the corresponding orphan projections are gone. Runtime roles may advance
only cleanup progress, rather than inventing or rewriting the imported scope.

The ordinary PG retention pass consumes bounded batches under the ingestion lock.
It never selects capacity victims or repeats monetary archiving. It preserves
neutral retention's aggregates and stronger existing deletion flags, removes only
the retired request's destination rows, and rechecks blob references before removing
orphan body projections. Shared live bodies and other workspaces remain intact.
The original Local directory, its filesystem GC and encrypted import archive remain
preserved; no target receipt claims to have reclaimed source files or SQLite pages.
Unknown source stages, missing barriers or conflicting live membership refuse the
transfer. This continuation does not enable a new enterprise capacity threshold.
If phase-zero chunk unlink committed at the filesystem before its SQLite batch
did, the reader may retain that missing chunk as pending GC only with the exact
capacity/request tombstone and absent live membership. It does not recreate the
chunk; a missing unretired chunk or contradictory later phase still refuses capture.

The target also holds T16's existing migration lock for its physical session,
excluding schema/backup coordinators that honor that lock. Ordinary repository and
observation startup and the runtime PG probe reject a non-ready import job. An
operator must still stop existing serving processes before capture; readiness is
not a mechanism for remotely stopping a previously running management service.

Only on the final integrated main, include `--features offline-import` in the
management-storage all-targets test/build lane and separately select the ignored
`offline_import::tests::interrupted_units_resume_without_duplicate_rows_and_tampering_blocks_replay`
case with an explicitly owned native PG fixture. No executable validation has run
on these source commits. Empty-source success cannot establish populated T96
business parity; the pending blocker cases require populated product captures.

The runtime reads imported binary bodies through a separate local-history proof:
it checks a whole-body SHA256 and the original observation HMAC. Imported bodies
never acquire a fabricated Gateway bundle lease. Recorded valuation heads retain
source input/settled revisions and pending state; archived day buckets retain
scope, unknown/overflow and cache denominator evidence. Once ready is committed,
this importer refuses to stage/map/reconcile that target again: subsequent writes
belong to normal serving/backup recovery, not the stopped-source replay path.
An attempted `reconcile --enable` with reported blockers exits nonzero.

Staging ACLs revoke bootstrap's inherited runtime DML grants on job, unit, item,
mapping, fact-stream and opening-account records. Serving principals receive only
SELECT on the job fence; body/legacy-value serving tables retain their normal
production grants. Import/recovery archives stay under the migration owner.

Before sealing readiness, reconciliation reconstructs every operation through the
production journal reader and loads each managed source through the production
configuration reader. Typed Native sources without a target route, pending asset
writes, and ambiguous old deletion receipt scopes are blockers. Imported body
mapping also binds `observation_query_authority`; supply the same protected
observation key as the management cursor key when starting the target. A different
key is rejected by the normal production authority admission.

Execution-budget openings have an explicit [T29 authority consumer](../../../../docs/management-budget-import.md).
The source/account stays blocked until its actual Redis opening is verified; policy
limits never replace source balances, and a consumed grant never recreates a missing ledger.

Known remaining production-owner work includes external native cleanup,
recovery of pending native/secret Operations and unpublished grants, target CPA
and native binding verification.
The importer retains their authenticated rows/material and refuses readiness for
these scopes. These are implementation gaps, not passed acceptance cases. They
must be resolved before claiming full T96 completion; changing a blocker flag or
setting `recovery_ready` directly is not a resolution.

## ManagedText production consumer

The management observation schema now includes the PG ManagedText tables and the
same local-contract read/write operations on `PgObservationStore`; see
[`observation_query/managed_text`](../observation_query/managed_text/README.md).
`map` imports pending/complete/deleted references, original scope visibility/deadline,
SHA256-authenticated committed body chunks, unfinished chunk intents and exact cleanup
jobs into those tables. Nonempty progress windows retain their original segment,
head/end offsets, UTF-8 block bytes/digests, FIFO sequence and allocation clock.
Reconciliation compares reference metadata, scope barriers and source/PG bytes.
The production PG ManagedText/progress readers consume these actual tables. A
pending chunk with no full durable payload stays unreadable and cannot be finished;
its original payload may replay safely, or fully captured verified bytes may be
recovered without changing the reference, deadline or already committed prefix.
Native cleanup and unrelated unfinished-work gates remain in force.

### Native cleanup is a separate completed-work proof

`managed_text_native_cleanup_pending` means at least one imported production
managed-text deletion job still has its original `native_gc_pending` flag. PG
chunk/object GC completing does not clear this native-root obligation. The
existing enterprise maintenance entry in
`control/enterprise_observation/postgres.rs` runs PG retention and distributed
deletion; it does not own a Local Worker runtime, native root or native-cleanup
admission context.

The actual Local consumer in `control/runtime/delegation_maintenance.rs` requires
the exact root generation/use revision, matching ended run uses and stop evidence,
complete body/reference hiding, and a durable cleanup claim under the existing
admission/finalization guards. It either verifies/removes its owned filesystem
root through `delegation/native_cleanup.rs`, or completes a durable `NoNative`
root without filesystem work. It records `Removed` before acknowledging the exact
workspace/task/run, visibility generation and through-cutoff job. A missing root
explicitly leaves the job pending; it is not proof of `NoNative`. A retained
`Removed` root still requires its original claim/job or the consumer's complete
hidden-scope proof.

`PgObservationStore::managed_text_native_gc_ack_exact` preserves the exact job
coordinates but supplies none of that native ownership or deletion proof itself.
Enterprise has no `DelegationRuntimePort`/native-root adapter to feed the Local
consumer. Automatically calling ACK from PG retention, interpreting absent rows
as no native files, or borrowing the current management host's paths would falsely
close the source obligation. Such captures therefore remain blocked within this
design. No native file is opened or removed to investigate that refusal, and this gate
does not authorize a new cross-host native executor.
A full supported import must still satisfy every other T96 owner gate.

## Explicit target Native routes

For older typed Native sources that have no portable target route, use
`bind-native --source ROOT --scratch OUTSIDE_ROOT --bindings PRIVATE_JSON` after
mapping. This is a trusted offline migration-owner operation, not a general
request payload. The file schema is `hiroute.offline-native-bindings/v1` and binds
the manifest `source_id`. Each `routes` element contains `workspace`, the exact
`expected_source_digest` from the admitted typed source, and a domain
`NativeSourceNetworkRecordV1` under `route`. Initial route revision must be 1.
The route must match that source's ID and lineage; Direct or normalized Manual
policy is explicit. Inherit is refused because this input carries no target
inherited-environment proof. There are no success/verified flags.

The command calls the same production Native-route transaction as
`PgGatewaySnapshots::put_native_route`, verifies the source digest and protection
binding, writes the real `gateway_native_routes` row/material revision, and
commits its source/epoch-bound receipt atomically. `native_route` and the existing
production sync assembler consume this row. Reconciliation rechecks the actual
record/digest rather than treating the receipt as authority. Identical retries
are safe; a different source, lineage, route or target epoch is rejected.

This closes only portable typed-provider routing. External native Agent files,
restore-key-bound artifacts, and CPA transport credentials retain their separate
closed gates. The enterprise sync assembler currently refuses non-BuiltinNative
connector runtimes; resolving a CPA token alone cannot make that runtime available.

## Original terminal-tail recovery

`recover-terminal --source ROOT --scratch OUTSIDE_ROOT --operation-id ORIGINAL_ID`
accepts only an original source pending ID that is already `succeeded` or
`rolled_back` with `finalization_pending=1`. It reconstructs the admitted journal,
checks original generation/currentness and the sealed target operations snapshot,
and calls the same transaction helper used by the production
`complete_operation_finalization` port. It changes only that original journal's
finalization flag. IDs, operation state, generation, idempotency keys and effects
are retained. A source/epoch/journal-bound receipt and the precise post-change
projection seal commit in the same transaction; lost replies are safe to retry.

This narrow lane rejects any plan with external, secret, runtime, Agent-grant,
plan-content or draft effects, any non-Control effect receipt, a source writer
claim, or a target prepared publication. It does not recreate a command or
re-execute completed effects. Reconciliation requires the actual original journal
and completed flag to still match the receipt; other pending IDs remain blocked.

## Inputs still required for unsupported recovery

- CPA: the actual supported enterprise CPA execution/credential consumer, its
  verified managed binary and target bridge/account/prefix pin, authenticated
  downstream capability tied to the original credential/destination, and
  read-back of that exact binding. The existing enterprise assembler explicitly
  rejects non-BuiltinNative runtimes. A copied OAuth token, arbitrary URL, or a
  Boolean resolution receipt cannot replace that consumer.
- External native Agent artifacts: an explicitly authorized target native root
  and its actual file ownership/restoration consumer, the retained source restore
  key/material bindings and operation-owned marker closure, and verified target
  before/after fingerprints. A portable provider network route does not authorize
  modifying an Agent installation or its external files.
- In-flight secret/runtime Operations: original source-key-bound encrypted effect
  material and its protected recovery authority, the matching target SecretStore/
  RuntimeState production adapter and exact original-effect observation/CAS.
  EnterpriseMutation currently returns unavailable for those ports. They must not
  be treated as new writes under a fresh operation ID.
- Unpublished grants: the original operation-owned grant generation/material,
  matching publication proof and an actual publication/finalization consumer that
  atomically publishes the intended head and binds it to the grant. Live-grant
  encryption in staging/PG does not itself publish authority.

Those gates remain closed. No operator `verified` field or manual SQL checkpoint
change is an accepted input. No source deletion, provider call, external target
write or service restart is part of these source-only implementation commits.

Final integrated-main qualification must cover private Native mapping input
mismatch/normalization, true production route readback, transaction interruption,
original terminal-tail retry without generation/idempotency/effect changes,
projection tampering, and rejection of every unsupported effect category. No
compilation, tests or database execution have run on this branch.

Active grant reconciliation now opens each imported grant through the same
protected PG material reader and compares the exact source material, generation,
scope and SHA256, rejecting added live grant rows. The trusted management
`published_agent_grant_material` consumer additionally requires an exact active
publication grant/model binding in the same PG snapshot. It refuses staged or
unpublished grants and never gives material authority merely because encryption
succeeded. Unpublished-grant recovery remains closed until its original operation
and publication consumer can perform the actual publication.

## Configured provider fingerprints after rewrapping

A provider reference's `owner_scope` names its original secret authority (for
example `source/<source-id>`); it does not select the destination workspace.
Mapping and reconciliation derive the consuming workspaces from verified managed
configuration, resolved typed pools, decision Header Secrets, non-historical
publication references and strictly decoded pending original secret/pool plans.
Each material row and fingerprint binding uses that workspace's control epoch and
AEAD identity while preserving the complete original credential reference. A Key
referenced in several workspaces is copied only into those explicitly proven
consumers. Missing scope closure, conflicting reference metadata or an added
material/binding outside that closure refuses import/cutover. A Header Secret
retains the production reader's original workspace-owner restriction. Existing
workspace heads and equal secret bytes cannot create a new consumer.

A local credential fingerprint is keyed by the source SecretStore authority.
Rewrapping under a different destination protection key produces a different
material fingerprint. Rewriting source/Plan/publication bytes would change their
frozen identities. Import therefore records an exact owner-only binding from the
authenticated source reference/fingerprint to the independently authenticated PG
material fingerprint, scoped by source ID, workspace, original generation and new
control epoch. The source reader authenticates the live secret before this binding
is minted; destination bytes and keyed fingerprint are verified again at cutover.

The production sync assembler uses `configured_credential_material`: ordinary
credentials still require a direct configured fingerprint match; imported ones
require the ready import's exact binding plus the active epoch, complete reference
scope and target AEAD integrity in one snapshot. The returned material keeps its
destination fingerprint. No source master key is retained by the serving process,
no configured digest is rewritten, and no lease, destination or generation is
broadened. Runtime roles can read the binding but cannot add/change it. Revocation,
wrong reference/generation, altered material, wrong epoch and missing binding are
rejected. This is the supported ordinary native-provider import path, independent
of the still-unavailable CPA runtime or external native Agent authority.

Authorized T18 backup restoration creates a new serving epoch while retaining
frozen configuration and protected material. Imported configured fingerprints can
carry forward only through that existing `gateway_control_epochs` recovery
lineage: the current epoch must be recovery-ready, and each hop to the import's
origin must carry the recovery ID/previous-epoch relation. Unrelated/reset epochs
are refused. The binding still requires the exact reference and independently
authenticated target fingerprint; no new source-key compatibility format is used.

## Retained legacy rollups

The production `map` command now calls `map_legacy_rollups` after control mapping
and before body sealing. It retains each source session/bucket contribution and
its five token totals, six nullable financial fields, price reference sets and
facts completeness. Per-bucket recomputation must exactly match the source
`daily_value_rollups`; missing contributions or contradictory totals leave
`legacy_rollup_mapping_incomplete` and never permit cutover. Null is not replaced
by zero, and no synthetic request, attempt or price record is produced.

The independent checkpoint can finish an older mapped-but-not-ready target. It
verifies existing sealed witnesses before controlled changes, compares the old
anonymous legacy aggregate to the authenticated source, removes that duplicate
amount and updates only the affected projection witnesses. Replaying the same
checkpoint checks exact source/target bodies and counts without overwriting them.
As with all other import paths, a ready target cannot replay stopped-source data.

Serving value queries consume the recomputed daily legacy estimate, with the
existing full-day/global scope boundary. Retention archives complete live legacy
ledger metadata before the same transaction deletes the request FK. Natural
retention uses the existing authority-derived opaque archive identity; explicit
session deletion preserves or deletes its known contribution according to
`delete_rollups`. Remaining contributions are recomputed, so deleting an unknown
contributor can correctly restore a known total and its exact references. Content
only deletion follows the existing rollup policy and cannot invent missing detail.

No build, test or PostgreSQL execution was performed for this source-only slice.
The added reducer cases cover unknown-contribution removal, signed savings scan
order and overflow refusal. Final integrated qualification still needs populated
source captures, repeated mapping/sealing and target tampering, retained/deleted
session variants, request expiry, opaque retention identity, reopen and exact
whole-day query parity. These cases do not waive any other T96 recovery or native
binding gate.

## Current Local control storage envelopes

The current Local producer stores control values under the exact
`hiroute.control-desired/v1` `{schema,value}` envelope, while the business digest
identifies `value`. PG control/effect readers consume the plain business value.
Import verifies that original digest before projecting the value for current,
staged and before-state JSON; it keeps the original source rows unchanged in the
encrypted archive. The operation input, effect digest, revisions and ownership
are not rewritten. Unknown envelope members or mismatched digests are refused.
Budget ownership uses the same verified business value, preserving its original
operation witness. This normalization is required before resuming an unfinished
operation through the production PG control/effect reader.

## Resume already committed source Control activation

`resume-control --source ROOT --scratch OUTSIDE_ROOT --operation-id ORIGINAL_ID`
handles an original `activating` managed-source operation whose earlier stages are
Applied, whose Activate stage is Started/Applied, and whose actual Control effect
already committed under that same source writer. It strictly reconstructs the
original payload-backed journal, verifies both its source before digest and current
PG journal, all admitted control projection seals, the activated/noncompensated
source effect, exact effect receipt, desired business input, current source owner
and source/default/network/link state. It then uses the production terminal-save
and finalization transactions to finish that original journal. It never stages or
reapplies the business effect, changes its revision, or runs a fresh command.

The original operation ID, acceptance/idempotency scope, request and expected
revision inputs remain fixed. One atomic target generation records the completed
Activate receipt and Succeeded state, releases only its original writer, and stores
a source/epoch-bound before/after receipt with the exact post-recovery seal. A lost
reply/reopen retries by verifying the actual original completed journal and effect;
it does not advance again. Cutover consumes this proof, not a `verified` flag.

This lane refuses absent/uncommitted effects, changed ownership, earlier unfinished
stages, RollingBack/NeedsAttention, prepared publication owners and all secret,
Agent-grant, runtime, external/native-file, typed-source/pool, worker-selection,
price, budget-effect and plan-content/draft authority. Those require their matching
production stage consumers and retained original authority; none are silently
skipped. Existing delegation, quota, grant and external binding gates still apply.
All implementation and source-written scenarios remain unexecuted until the final
unified test run required by the current user instruction.

`resume-control` also resumes earlier **pure managed-source Control** stages when
the original sealed plan already contains all authority and no Secret, Runtime,
Agent-grant, external, typed-source/pool, worker, price, budget or Plan mutation
stage is required. It uses the same production PG `stage_in`/`activate_in` as live
management, preserving the original acceptance/ID and checking the unchanged
before-state and expected revision. A captured staged effect is reconstructed into
the PG typed companion through that production stage; an already committed effect
is observed instead of executed again. Missing recorded effects, changed before
state, compensated effects, rollback/attention and unrelated staged ownership are
refused. The empty stages are acknowledged according to the original journal,
then the actual terminal transaction writes one atomic recovery generation.

For a newly accepted workspace, Local `read_revisions` has a zero default before
any head row is persisted. Import may materialize only that physical zero PG head
to satisfy journal foreign keys, after proving all original operations expected
zero, no current workspace value exists and no effect committed/depended on a
nonzero baseline. It never resets or discards a workspace with revision history.

Control projection seals are checked before recovery and updated only for the
production effects of that original sealed plan, under the exclusive import lock
and same transaction as the before/after recovery witness. Source raw rows stay
unchanged. Added source-written cases cover Accepted/no-effect, staged-not-active
and activated-before-final-journal crash windows, with original ID/idempotency,
revision/effect-once and reopen assertions. They have not run.

The same original-Control lane supports current draft save/discard plans whose
full draft and revision CAS are already frozen in the accepted journal and that
have no publication or legacy-adoption authority stage. It shares the normal PG
draft finish/CAS writer and reads back the actual draft through its production
reader before recovery/cutover accepts completion. A draft remains unexecutable;
this does not activate a routing Plan or issue model credentials. Stale/newer
revision, missing current fields, Plan-content publication and legacy adoption
remain refused. Source-written cases exercise a first accepted draft and a
control-activated draft awaiting its original terminal transaction, then reopen
without accepting or applying the request again. These cases remain unexecuted.

## Consume an original unpublished Agent grant

`recover-grants --source ROOT --scratch OUTSIDE_ROOT` consumes only a source
pending Operation's already applied Agent grant after that original registered
publication has actually become active in the target. The source journal uses
its real payload decoder/current-step checks. The secret-store observer
authenticates the immutable mutation, original effect, versions and current head.
The destination must retain the same accepted/stable input, durable Secret effect
and matching publication effect, with the Operation Activating/Succeeded. Existing
domain builders must reproduce the exact actual active publication record. The
normal protected-material reader authenticates PG grant bytes in that transaction.

Successful consumption records a private idempotent receipt. Final reconciliation
rechecks the actual closure, so a receipt flag cannot authorize a grant. Pending
reason codes are returned and the command exits nonzero when proof is missing.
`prepared_agent_grant` supplies only the original non-secret reference/effect to
an actual pending-Operation executor. It never publishes, mints or releases bearer
material. The normal `published_agent_grant_material` active-publication boundary
is unchanged. The independent pending-Operation blocker remains required.

Staged/missing/lost-ownership source effects, missing target journal records,
cancelled/non-activating Operations, missing registered publication bases and
uncommitted or changed publications remain blocked. Native/remote effect completion
requires its actual owner; copying an archive or inserting a success flag is
insufficient. This slice ran no compilation, tests or database operation.

中文：先由原 Operation 的实际恢复执行器完成已授权发布，再执行 `recover-grants`。
命令只消费原 grant/effect 与当前真实发布的闭包，不替未发布授权开通使用权。
缺少原证明时输出具体 pending 原因，仍阻止切换；原 Operation 自身的恢复义务单独保留。

## Pending recorded valuations

`map` now stages every supported source `valuation_pending_v2` member as immutable
frozen PG work, then drains it with the production valuation consumer before body
sealing. The original input revision/digest, request/session and valuation-day
metadata, pricing JSON, already accumulated reported usage and previous immutable
record remain bound to the capture. Work input is migration-owned and read-only
to serving principals; the pending acknowledgement and result are normal consumer
state. Current prices, provider calls and T14 supplier-charge/budget writes are
never used to finish these tasks.

Both Local and PG consumers call the same extracted pure request calculation.
Already-settled matching source input keeps the exact original record body. New
results replace the active estimation head and matching actual-attempt valuations;
they are not added to the old totals. The immutable result, replacement head and
pending deletion commit together under the existing namespace lock. Interrupted
mapping/draining resumes from the same work and validates sealed pre-images before
refreshing only the affected witnesses, in each committing transaction.

Reconciliation compares every source task and frozen input, source/target counts,
result identity/body, queue completion and active head. It no longer rejects an
ordinary nonempty source queue unconditionally. Missing metadata or actual attempt
identity, mismatched raw usage/pricing, malformed evidence and unsupported attempt
sets remain refused; no attempt ID, model or measured token is synthesized. An
explicit absent quote/usage can still produce a truthful Unknown result.

Normal observation maintenance consumes bounded pages. Retention and keep-rollup
session deletion also complete selected work and re-read its head before archiving
and erasing a request FK. The original valuation day is retained. Explicit deletion
of all facts and rollups may remove work through the normal request cascade; this
is an authorized erasure, not a lost task. Coordinate maintenance so valuation
consumption precedes capacity-retirement cleanup.

This slice is source-only: no build, test, Clippy or PostgreSQL operation ran.
Authored regression source distinguishes explicit Unknown from missing evidence
and preserves an already-settled record byte-for-byte. Unified main qualification
still needs priced/delta/equal-rate/unknown snapshots, previous heads, stage/drain
interruption and lost replies, duplicate acknowledgements, target tampering,
consumer ACLs, retention/deletion, numeric refresh and unchanged T14 charges.
