# Management PostgreSQL backup and recovery

Use the [production freeze and cut](#production-management-freeze-and-cut) to
make a complete management backup after all replicas have drained. Store the
backup privately and retain its manifest SHA-256 independently. For rollback,
retain the matching management binary, console assets, workspace publication
files, credentials and configuration. Check that the binary admits the restored
schema before starting it on an isolated target.

## Promote a restored management epoch

Keep the current source and isolated target closed to ordinary admission. Drain
all writers and outstanding responses before acquiring the T16 exclusive
migration lock on each retained operator connection. Verify the checkpoint's
archive and inventory against the independent pin and check the exact physical
identities of both databases.

Target qualification takes a protected recovery plan produced by the recovery
owner. The plan binds the source's revoked serving epoch, its final ACK
watermarks, the restored checkpoint, target identity and new control epoch.
The prepared target remains closed with `recovery_ready=false` until the recovery
owner has verified the new namespace, deletion and observation state and all
required owner receipts. Use the backup tool's [production commands](#production-management-freeze-and-cut)
to capture the source drain receipt and to release a verified ready target.

### Owner handoff during closed admission

Pass the protected `prepared.json` to the deployment owners. Each owner writes
a JSON file named after its key in the following table, suffixed with `.json`.
Every file contains `owner`, `workspace`, `next_epoch`, `plan_sha256` and
`complete: true`, plus the owner's evidence. The deployment operator controls
these files like the independently retained backup pin. Digests bind the exact
artifacts to the submitted release decision.

| Receipt key | Evidence |
| --- | --- |
| `old_writers_and_responses_drained` | Fleet generation retired, including admitted network responses and background writers. Supply `old_epoch` and `isolated_watermarks_sha256` from the source cut. |
| `redis_namespace_rebuilt` | Redis owners provisioned the plan's workspace and new epoch from the checkpoint, including any budget ledgers. Old clients and cache writes remain scoped to the previous namespace. |
| `backup_obligations_installed` | Required when T34 is installed in the checkpoint. T34 consumers loaded the plan's already staged jobs, outstanding replica obligations and per-session generation floors. Supply `epoch_inputs_sha256`. A completed checkpoint job stays historical. Future allocation must respect the checkpoint floors even where no pending job remains. |
| `observation_read_lineage_bound` | Required when the backup contains the PG observation query schema. Supply the plan's `read_epochs` in order. The read adapter must expose historical checkpoint facts, body and tombstone state alongside current data. The write scope is exclusively `next_epoch`. |

When the checkpoint includes observation queries, the same verified prepare
transaction installs `observation_recovery_lineage` in the management schema.
Its ordered read epochs are bound to the new epoch, recovery ID, checkpoint epoch
and exact checkpoint inventory hash. Runtime receives SELECT through the existing
sync-marker reader grant; table mutation remains operator-owned. Repeated restore
requires the checkpoint's existing lineage witness to match its prepared journal.

Management startup validates that witness before admitting recovered observation
reads. Exact request facts, valuation, content catalog, ancestry and body reads
resolve the request within the bound epochs. Ambiguous request IDs are rejected.
Current and inherited deletion tombstones still apply to historical requests;
content-only deletion preserves sanitized facts and valuation. Query cursors retain
the selected original epoch. The current visibility is rechecked before returning
historical data. Before recording `observation_read_lineage_bound`, the
observation owner verifies that the deployed adapter binds the prepared target's
ordered `read_epochs`, retains the original deletion fences and restricts writes
to `next_epoch`. This binding proof is obtained in the closed operator context;
ordinary management/API admission remains closed until every required owner
receipt is present. Six-view queries, cross-epoch deletion and new-request
accounting are deployment acceptance after the normal recovery release. A plan
or lineage metadata digest alone does not prove that the adapter is bound.

The observation owner uses the deployable management database tool on the
prepared physical target, with the existing TLS/password-file `PgConfig`
contract. Select the operator identity and `pool_max_size: 1` in that protected
configuration; the ordinary runtime configuration is not an operator identity.
The plan must be a private absolute file. The original 32-byte management
observation key uses the existing absolute mounted-key contract, including
projected Secret symlinks; the tool borrows its resolved regular file without
changing its permissions. Keep the target at connection limit zero and stop
other operator sessions before invoking the command:

```sh
hiroute-management-db --config /protected/target-operator.json qualify-recovery-reads \
  --prepared-plan /protected/prepared.json --plan-sha256 PLAN_SHA256 \
  --runtime-role hiroute_runtime \
  --observation-key-file /protected/original-observation-key \
  --owner-receipt /protected/observation_read_lineage_bound.json
```

This command checks the target's actual database/system identity, prepared
operator journal and independently pinned canonical plan. It retains the T16 lock
on one physical backend, starts a read-only transaction and changes to the
existing runtime role. It invokes the production lineage binding, deletion-fenced
population, native-turn query and strict request projection. It also checks the
historical cursor authorities against the original key. The proof records source
population/tombstone counts and hashes of at most 200 projected requests, with an
explicit truncation marker; no restored content is emitted. An empty checkpoint
is reported as empty, and an ambiguous request ID is refused.

Ordinary reads must still refuse the unready target in that same role. The tool
explicitly rolls back and verifies the original closed physical context. It
then detaches its connection and requests connection-task termination before
durably creating the new owner artifact; it does not claim an observed server
backend exit. Before consuming the artifact, the deployment owner independently
checks zero other target sessions and reacquires the T16 lock. The normal release
coordinator's drain check remains required. The tool never installs an
authority, creates a listener, changes readiness, clears the backup freeze or adds
runtime privileges. An existing output path is refused. This artifact qualifies
binding, while the full deployment queries and accounting cases still require
normal recovery release. The release coordinator separately rechecks the full
prepared inventory and every owner receipt before admitting the target.

The T34 owner uses `qualify-recovery-obligations` with the same protected
operator config, prepared plan pin, runtime role and new owner-file arguments;
this command does not take an observation key. It invokes the production
compensation recovery consumers inside the same closed-target lifecycle:

```sh
hiroute-management-db --config /protected/target-operator.json qualify-recovery-obligations \
  --prepared-plan /protected/prepared.json --plan-sha256 PLAN_SHA256 \
  --runtime-role hiroute_runtime \
  --owner-receipt /protected/backup_obligations_installed.json
```

The T34 consumer verifies the staged checkpoint frontier, pending jobs, outstanding
replica obligations and session generation floors through the production readers.
The receipt binds the canonical `epoch_inputs_sha256`; it neither creates a job nor
sends a cleanup/replica ACK. A checkpoint with no pending job still requires its
real frontier and generation floors to match. Independent target drain/lock
verification and every other owner receipt remain required before release.

An authorized session deletion previews counts across that bound read lineage.
Its accepted digest includes the ordered epochs and aggregate counts. Apply locks
the lineage metadata in its persisted order, rechecks the preview and erases the
selected session through the original epoch coordinates. Erased wire bytes retain
their original digest and durable stream watermarks. Each affected epoch receives
the session tombstone and a new visibility revision. The original deletion journal,
shared compensation operation and Gateway deletion sequence belong to the current
epoch. Repeating the same accepted preview returns that existing current operation.
Fact reporting continues to require current accounting epoch authority.

Automatic observation retention validates the same current witness before its
ordinary write pass. A further bounded pass selects up to 64 expired request
details and 64 expired content parts across all bound historical epochs. It keeps
historical accounting archives and original retired wire digests, advances both
the affected historical visibility and current visibility, and preserves the
original durable stream watermarks. A repeated pass resumes remaining work.
Expired details in epochs outside the trusted lineage retain their own ownership.
ManagedText reference/native cleanup continues through its separate owner.


The prepared plan and generation floors are durable in the target's private
`hiroute_recovery.transitions` journal. Owners can mount the exported plan as
protected deployment input. Between prepare and ready, PG business state stays
frozen. Owner preparation takes place in the deployment and Redis. On ready,
the coordinator rechecks the prepared PG inventory. Plan field hashes use
SHA-256 over sorted-key compact JSON as in `transition.digest`.

### Redis quota evidence

The Redis owner records the financial state after old writers and responses have
drained. The restored namespace must preserve the exact claimed grants, spent
amounts, unresolved reservations and expiry boundaries. Use the live drained
state to account for spending after the checkpoint. Match the source and target
policy and period and verify that expired periods cannot supply credit to the
current period. Keep old session and runtime cache entries scoped to the old
epoch. The owner receipt binds the exact prepared plan and the rebuilt namespace.

### Complete the remaining owner handoff

For T34, the same verified prepare transaction additionally materializes the
checkpoint's component head and per-session generation floors in management-schema
`deletion_recovery_frontier` / `deletion_recovery_generation_floor`. Their source
checkpoint/inventory digest, recovery ID and new epoch are bound together. The
service gets SELECT from the existing read-only sync-marker grants; inherited
table DML is explicitly revoked. The deletion allocator requires this binding
and uses a session-keyed lookup. Completed checkpoint jobs need not become new
pending jobs merely to preserve their generation; a later restore also carries
forward the bound prior floors. Missing or writable proofs block new deletes.

The verified prepare transaction also installs read-only
`deletion_recovery_job_witness` rows for every staged pending job. These bind the
original local epoch and hashes of the immutable job, exact local outcome and
sufficient session tombstone. Repeated recovery follows only an existing bound
checkpoint witness. Missing/mutated local closure refuses prepare or runtime
completion; no historical outcome is relabeled into a new epoch. Verified pending
session tombstones are projected to the new write epoch before readiness, retaining
their strongest policy/through fence. Shared cleanup and per-process clearance
still require new actual receipts and accepted current-epoch ACKs.

Place `owners.json` beside these files. Set `format` to
`hiroute.restore-owners/v1`, copy `plan_sha256` from the prepared output,
and add an object for each required receipt key containing `complete: true`
and `evidence_sha256` over the exact sibling file bytes.

Before opening admission, verify durable readiness against the exact prepared
plan and owner receipts. Check the unchanged prepared PostgreSQL inventory,
target Redis identity, financial values and new session/runtime namespaces.
Financial balances and reservation closure must match the restored claimed grant,
including `available + occupied + spent = opening_micros` before serving begins.
Failed checks keep target admission closed.

After `sync_ready`, the deployment owner opens admission on the target alone,
binds management to it with matching protection keys and authenticated new-epoch process
confirmation, and redirects Gateway traffic. A warm Gateway receives a full
bundle, predecessor transition and mirror reset. Reporting resumes per
authenticated process after confirmed sync. The receiver holds the PG admission
lock through the existing durable commit. Retain both generation receipts and
watermarks with the actual Gateway and supplier evidence.

中文操作要点：使用实际业务库的完整备份、独立保管的清单摘要和隔离目标库。
先排尽旧连接及发送中的 ACK，再由恢复负责人核对受保护的计划、Redis 命名空间、
补偿待办、观测历史和各方回执。目标就绪证据通过后才解除目标库冻结并重启管理端，
源库保持冻结。

## Production management freeze and cut

`scripts/management-backup-cut.py` is the controlled operator entry for the real
management lifetime. Install its two gate tables through the existing T16
migration identity before starting the new management version. Existing unsupported
partial gate shapes are preserved and refused. Current freeze and epoch-recovery
admission require control schema3, including saved decision revisions, heads and
source-effect receipts in the complete backup inventory. Upgrade a complete v1/v2
installation with `bootstrap-control` before starting the current process. Gate
installation does not retrofit runtime participation into an older running program.
The entry retains T18's one-serving-workspace, dedicated-management-schema and
sole controlled operator model; it refuses another management schema rather than
assuming its fleet drained. Every serving replica must run the participating entry; an unknown or legacy
fleet cannot be certified merely because PostgreSQL reports no connections.

The enterprise process registers a fresh durable boot before startup mutation or
listeners and holds T16's existing shared session lock. All shared serving-pool
backends also hold that lock until closure. The lifetime lease uses one dedicated
TLS session per process, leaving the configured request-pool capacity usable even
at pool size one. A persistent freeze closes subsequent
PG checkouts, including direct usage and body metadata paths. The foreground
then pauses Console/LocalControl admission, stops maintenance, gracefully joins
the real TLS RPC server and its already admitted responses, closes the console,
waits for admitted in-process and socket calls, drains repository queued/active
jobs, and closes pools. Only that successful lifetime completion writes its boot
as drained. If ordinary startup fails after registration, the startup owner stops
any services it opened and uses the same drain before returning the error. A lost
connection, process crash or unconfirmed drain leaves the boot pending for diagnosis.

Before persisting a new freeze, the operator checks for pending boots that have
lost the original T16 backend. The diagnostic lists those boot IDs and leaves
database admission as it was. An absent or reused PID can identify an unavailable
coordinator while the boot remains unconfirmed. The new runtime and operator
serialize registration with this check. Upgrade all Management replicas before
relying on that serialization. The freeze and connection limit zero commit
together. A crash after that commit can still leave a pending boot and a frozen
source.

The operator requires all boot records drained, obtains the same T16 exclusive
lock on its retained physical backend, then rechecks the registry. Backend locks
also cover a COMMIT whose client result was unknown; pool closure alone is not a
commit receipt. After exclusive ownership, a synchronous same-value gate commit
flushes prior WAL before taking the cut. Registration, drain and freeze/release
state likewise force synchronous commit instead of relying on a server default. It keeps exclusive ownership through the complete original
inventory, `pg_dump`, post-cut comparison and manifest seal. Database connection
limit zero, prepared-transaction and sole-operator checks remain additional
checks, never a replacement for the production writer/response gate.

Select a protected libpq service for the actual operator, a fresh output whose
parent exists, and a new explicit freeze ID. No local socket or unauthenticated
HTTP operation can invoke this control path. The source stays frozen after both
success and failures after the freeze commits.

```sh
python3 scripts/management-backup-cut.py cut \
  --pg-bin-dir "$PG_BIN" --service MANAGEMENT_OPERATOR_SERVICE \
  --schema hiroute --workspace WORKSPACE --freeze-id OPERATOR_FREEZE_ID \
  --output NEW_PRIVATE_OUTPUT
```

The packet stays `hiroute.isolated-pg-backup/v1`, with the original archive SHA,
complete table/schema/sequence inventory and actual production version/ACK
coordinates. Keep `manifest.sha256` independently. Save `production-drain.json`
with the source cut evidence. For a recovery owner receipt, use the protected
prepared plan with the `owner-receipt` command below. Optional `--hirouted`,
`--hirouted-sha256` and `--console-assets` bind the retained binary and console
assets to the manifest.

A normal backup can reopen only after the exact freeze owner explicitly releases
it; the command rechecks all boot drain and the T16 lock. It refuses any current
T18 epoch with `recovery_ready=false`, so neither a revoked source nor an unready
restored target is reopened by this path. Once T18's existing ready protocol has
passed, the deployment owner can explicitly release the selected target's retained
freeze and restart management against that target; the source stays frozen.

```sh
python3 scripts/management-backup-cut.py release \
  --pg-bin-dir "$PG_BIN" --service MANAGEMENT_OPERATOR_SERVICE \
  --schema hiroute --workspace WORKSPACE --freeze-id OPERATOR_FREEZE_ID \
  --packet SELECTED_PRIVATE_OUTPUT/backup --manifest-sha256 "$BACKUP_PIN"
```

After actual drain, the operator also writes `cut-checkpoint.json` and its
independent `cut-checkpoint.sha256` before starting pg_dump. If dump/sealing fails,
explicit release can use `--checkpoint`/`--checkpoint-sha256` instead of packet
arguments and must match that complete live source exactly. For an enrolled fleet
that eventually completes normal drain, the same freeze ID can also be retried
with a fresh output directory. For a failed cut with no usable witness, see
[cancel a failed cut](#cancel-a-failed-cut-with-owner-evidence).

Normal release additionally compares the complete original pinned cut. A failed or
partial migration cannot reopen merely because its connections disappeared. For a
restored target, replace the packet arguments with `--prepared-plan prepared.json`;
release verifies its exact physical target and the existing T18 durable ready
witness rather than guessing readiness from the presence of restored rows.

After T18 `prepare` has actually revoked the source and exported its protected
plan, the same source operator can create the existing owner receipt from live
evidence. This command requires the plan's exact physical source identity, revoked
old epoch, unchanged isolated watermarks, all production boots drained and held T16
exclusion. It writes the original `old_writers_and_responses_drained` fields; it
never chooses a recovery epoch or sets T18 Ready itself.

```sh
python3 scripts/management-backup-cut.py owner-receipt \
  --pg-bin-dir "$PG_BIN" --service SOURCE_OPERATOR_SERVICE \
  --schema hiroute --workspace WORKSPACE --freeze-id OPERATOR_FREEZE_ID \
  --prepared-plan prepared.json \
  --output RECEIPTS/old_writers_and_responses_drained.json
```

Resume restores the recorded connection limit but does not revive an old runtime
or pool. Restart is explicit. An unavailable boot or non-draining network response
leaves the cut blocked and preserves its pending records.

中文要点：真实管理进程在任何启动写入／监听前登记 boot，所有服务副本共享持久
冻结门。普通启动失败也须停掉已启动的服务并排尽仓储工作，才可登记该 boot 排尽。
切备份前先查缺失原始 T16 后端的未排尽 boot，发现即报告 boot ID，保持原入场状态。
冻结与连接上限归零在同一事务提交。冻结后的 RPC、控制台、LocalControl、后台任务、
仓储队列均由进程收尾，运维连接再凭同一 T16 独占锁确认后端已退出，并完成 dump 与比对。
崩溃或排空证据缺失继续保留 pending 状态。常规解除仍须核对原 cut 与 T18 代次，再显式重启。

### Cancel a failed cut with owner evidence

This procedure restores the saved connection limit and allows a fresh Management
start on the original, ready source epoch. A T18 revoked source or recovery target
uses the existing recovery protocol. An open gate refused by preflight needs no
cancellation. Preserve its pending rows and resolve their history with the owners
before attempting another backup.

1. Keep the source frozen with connection limit zero. Have the deployment owner
   stop admission and automatic restart for the entire Management fleet. Verify
   the exact process/container generations and their admitted responses and
   background writers have conclusively terminated. Account for any direct
   writers as well. Keep the deployment fence in place until cancellation returns.
2. Inspect the actual frozen source with the same operator service and freeze ID.
   Inspection requires the same-backend T16 exclusive lock, zero other sessions
   and prepared transactions, and the sole operator. It flushes WAL and records the
   physical database, epoch, gate, pending boots and complete live inventory in a
   private file for review.

   ```sh
   python3 scripts/management-backup-cut.py inspect-failed-cut \
     --pg-bin-dir "$PG_BIN" --service MANAGEMENT_OPERATOR_SERVICE \
     --schema hiroute --workspace WORKSPACE --freeze-id OPERATOR_FREEZE_ID \
     --output NEW_PRIVATE_SNAPSHOT.json
   ```

3. Have the deployment and data owners review that exact snapshot. Retain the
   deployment termination record covering every pending boot. Reconcile ambiguous
   commits and responses against authoritative operation outcomes, durable ACK
   prefixes and the expected source data/schema before authorizing restart. The
   snapshot by itself records only the frozen database's observed state. If a boot
   cannot be accounted for, a migration is incomplete, or a committed outcome
   remains unknown, preserve the freeze and escalate to the deployment and data
   owners with the incident evidence.
4. Retain a protected owner evidence JSON file with `format` set to
   `hiroute.management-failed-cut-owner/v1`, `checkpoint_sha256` set to the exact
   reviewed inspection file's SHA-256, `fleet_termination_evidence` referencing the
   authoritative termination record, and `source_integrity_evidence` referencing
   the reviewed source reconciliation and release decision. Retain the owner
   evidence SHA-256 independently under operator control. Cancellation verifies
   those file bindings and rechecks the source under T16. The owners establish the
   truth of the deployment and reconciliation records.

   ```sh
   python3 scripts/management-backup-cut.py cancel-failed-cut \
     --pg-bin-dir "$PG_BIN" --service MANAGEMENT_OPERATOR_SERVICE \
     --schema hiroute --workspace WORKSPACE --freeze-id OPERATOR_FREEZE_ID \
     --checkpoint PRIVATE_SNAPSHOT.json --owner-evidence PRIVATE_OWNER_EVIDENCE.json \
     --owner-evidence-sha256 "$OWNER_EVIDENCE_PIN"
   ```

5. After confirmed cancellation, explicitly restart the corrected Management
   fleet. If the operator connection was lost during cancellation, inspect the
   live gate and connection limit before restarting. Keep both evidence files.
   Cancellation retains every participant row and issues no backup packet,
   production drain receipt or T18 owner receipt. Pending historical boots
   still block future cuts. Preserve them for owner-led recovery of the backup
   path with verified deployment and data history.

中文操作要点：仅可撤销原始 Ready 源库的冻结。先维持限额零并停掉全体写入者、响应和
自动重启。用 `inspect-failed-cut` 保留精确源库快照，由部署和数据所有者核对每个 pending
boot 的真实进程退出、未知提交、ACK 前缀和源库状态。将快照 SHA-256 与两份权威证据的
引用写入受保护的所有者文件，独立保留该文件的 SHA-256。`cancel-failed-cut` 在 T16 独占
下重核快照后恢复原限额。证据不足须继续冻结。撤销后显式重启服务，保留所有 boot 记录，
未排尽的历史 boot 仍会阻止后续备份。

This implementation and its prepared offline/real-PG regressions await actual-main
compilation and full multi-replica native qualification. In particular, hold an
actual post-COMMIT response in transport during freeze and require that no cut is
sealed while it can still be emitted. Exercise direct/background writers, unknown
commit results, crashed boots, restart rejection and T18 source/target release
without treating the isolated component drill as production completion.
