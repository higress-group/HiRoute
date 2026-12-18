# Isolated management PostgreSQL recovery drill

Run the drill on a Unix host with Python 3, OpenSSL and the PostgreSQL 16.16
tool directory used by the [management fixture](management-postgres.md#isolated-local-verification).
Each invocation provisions its own short-lived server under a new private directory
in `/tmp`. The command accepts no existing fixture, database address, service name
or credentials. Keep the results and the stopped fixture private. `fixture-root.txt`
identifies the owned data directory and logs for that invocation.

## Back up, fail a migration and restore

Run from the repository root. Set `PG_BIN` to the absolute tool directory and
`RUN` to a new results path whose parent exists.

```sh
python3 -B scripts/test-management-pg-recovery.py -v
python3 -B scripts/management-pg-recovery.py demo --pg-bin-dir "$PG_BIN" --output "$RUN"
```

The source uses the current repository, publication and Tier 1 table definitions.
It includes a compensated operation and committed-prefix coordinates in three
streams. Synthetic instance, ledger, body and tombstone data live in `t17_demo`.
The ledger contains two USD entries totalling 1,000,000 micros. The Tier 1
rows exercise preservation of record bytes and coordinates. Their payloads are
test vectors and do not exercise the management receiver or valuation API.

1. Admit a last transaction, close new ordinary connections with a database
   connection limit of zero, and observe that the open session prevents backup.
   Let it commit and disconnect. Require that its final write is visible, that
   no other client or prepared transaction remains and that the fixture operator
   is the only login superuser. Only the drill controls that operator.
2. Record the source cluster/database identities, schema markers, table counts,
   sorted row digests, definitions, grants, sequences, domain versions, ledger
   totals and per-workspace/epoch/producer/stream ACK watermarks. Run a complete
   custom-format `pg_dump`, read its table of contents and recheck the cut.
   The held admission fence keeps these reads aligned with the dump snapshot.
3. Inject an error after transactional DDL and a version update. Require rollback
   of both, a refused writer connection and zero returned watermarks.
4. Verify the manifest and archive SHA-256, create a fresh database with closed
   admission, restore in one transaction and compare the full inventory. The
   source remains fenced through the last comparison. The sole `receipt.json`
   is published after the owned PostgreSQL process stops. An interrupted or
   failed attempt has no passing receipt. Retry with a fresh output path.

Keep `manifest.sha256` from the successful cut separately from the backup.
The archive contains database data and executable SQL. Replay only a trusted cut.
A standalone schema rollback exercise restores the same verified bytes into
another newly provisioned cluster:

```sh
python3 -B scripts/management-pg-recovery.py restore \
  --pg-bin-dir "$PG_BIN" --packet "$RUN/backup" \
  --manifest-sha256 "$(cat "$RUN/manifest.sha256")" --output "$REPLAY"
```

## Rehearse the retained application

For an application rollback, retain the pre-migration `hirouted` binary, its
independently recorded SHA-256 and its matching console directory. Supply that
pair **before the backup** and again on replay. For example, set `APP_RUN` and
`APP_REPLAY` to two new results paths:

```sh
python3 -B scripts/management-pg-recovery.py demo \
  --pg-bin-dir "$PG_BIN" --output "$APP_RUN" \
  --hirouted "$OLD_HIROUTED" --hirouted-sha256 "$OLD_SHA256" --console-assets "$OLD_CONSOLE"
python3 -B scripts/management-pg-recovery.py restore \
  --pg-bin-dir "$PG_BIN" --output "$APP_REPLAY" --packet "$APP_RUN/backup" \
  --manifest-sha256 "$(cat "$APP_RUN/manifest.sha256")" \
  --hirouted "$OLD_HIROUTED" --hirouted-sha256 "$OLD_SHA256" --console-assets "$OLD_CONSOLE"
```

The manifest binds both binary and asset digests. Only after the schema and data
comparison succeeds does the drill admit the isolated runtime role on the
restored database. It starts the old management process with fresh storage and
HOME, observes successful startup, reads `GetSystemStatus` through Local Control
and requires the last committed workspace revision (31) from
`enterprise/t17-rollback` before a clean shutdown. Recovering a deployment also requires the matching
workspace publication files, credentials and configuration. A database-only
run records `application: unexercised`.

## Production integration prerequisites

The backup executor is limited to its owned cluster. A production caller needs
the following evidence at the cut and through any decision to resume service.

| Boundary | Required integration evidence |
| --- | --- |
| Writer fence | One durable generation closes admission on every management replica, including restarted replicas, for configuration, publication, instances, accounting/body, tombstones, compensation and background writers. Reconcile unknown commit outcomes, close pools, and drain prepared and in-flight transactions. The fixture's connection limit relies on sole operator ownership. |
| T12 ACK delivery | Await `UsageReceiver::fence()` on every receiver generation. Also drain responses admitted before the cut, including committed responses still in transport. Exercise new and replayed requests via the authenticated RPC after backup and after failure. Require no ACK response and unchanged durable coordinates. |
| T16 migration and rollback range | Hold the coordinator's migration exclusion on its owning connection across the handoff. Tie its lifetime, fenced generation, database identity and checkpoint to the migration and recovery decision. Revalidate after an owner disconnect or restart. The independent T16 delivery's `check-rollback --target-version 1` admits only v1. This base uses control repository v2 with publication tables. Resolve that range with the schema owner before a production rollback. |
| Restoration and reopening | Restore into an isolated target, compare the actual instance/body/tombstone owners and production billing projection, retain the failed database, and check the old binary's admitted schema range. Reconcile local workspace material, producer lineage, epochs, ACKs and writer ownership before promoting a restored generation. A comparison mismatch keeps service fenced. |

## 中文操作说明

`demo` 新建专属临时 PG，在最后一笔事务提交并断连后备份，随后注入迁移错误，检查
版本回滚和写入拒绝，再在隔离库核对表计数、内容摘要、版本、账务及三条流的 ACK
水位。`restore` 使用独立保管的清单摘要，在新建集群重放同一备份。两条命令都不接收
现有库地址。应用演练需要在备份和重放时提供同一旧程序、已知 SHA-256 和控制台资源。
回执中保留应用就绪结果和退出状态，未传程序时只验数据库。

生产接入仍需全副本停写并排尽 ACK 发送、对齐 T16 的回滚范围与当前 v2 schema，
以及使用真实领域数据和旧工作区材料复验。集成前，回执的适用范围限于隔离库。

## Promote a restored management epoch

Use `scripts/management-epoch-recovery.py` with an independently pinned T17
packet containing the actual management workspace, initialized Gateway sync
schema and Tier 1 tables. The isolated demo above has no initialized Gateway
epoch. The coordinator shares T17's archive verifier and inventory format.
It requires PostgreSQL 16.16 or a later 16.x patch with one login superuser per
cluster. Use two trusted libpq service profiles for the current database and a
separately provisioned, empty target created from template0. The current
implementation handles one serving Gateway workspace per database.

The deployment owner closes ordinary admission on both databases (connection
limit zero), stops all writers and drains outstanding responses. Keep the
source and target under the operator's exclusive control through cutover.
The coordinator checks physical identities, sessions and prepared transactions
and holds the T16 migration lock on each selected connection. Set `RECOVERY_ID`
to a fresh UUID and retain it for retries. Supply the epoch currently served
by the source, which may differ from the epoch in the backup.

```sh
epoch_args=(--pg-bin-dir "$PG_BIN" --source-service "$SOURCE_SERVICE"
  --target-service "$TARGET_SERVICE" --schema "$SCHEMA" --workspace "$WORKSPACE"
  --old-control-epoch "$SERVING_EPOCH" --recovery-id "$RECOVERY_ID"
  --packet "$PACKET" --manifest-sha256 "$PIN")
python3 -B scripts/management-epoch-recovery.py prepare "${epoch_args[@]}" > prepared.json
```

The source records its final watermarks, withdraws its epoch and binds the
recovery to the target. On the retained target connection one transaction
restores the checked archive, compares its inventory and stages a fresh epoch
with `recovery_ready=false`. It clears the active bundle pointer. The plan
contains the selected checkpoint's watermarks, source quarantine watermarks,
target identity, epoch-scoped deletion barriers, budget periods and T34
pending work. A retry with the same inputs returns the committed plan. A
failed target transaction leaves the source fenced and can be retried.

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

### Rebuild the Redis quota namespace

`scripts/management-redis-recovery.py` supplies the actual
`redis_namespace_rebuilt` owner effect. Capture financial state with `capture
--phase checkpoint` while the real T17 freeze and T16 operator session hold the
source closed. After `prepare` and the real old-writer/response drain, use
`capture --phase withdrawn --prepared prepared.json --drain-receipt
old_writers_and_responses_drained.json`. Rebuild from this latest withdrawn
capture; post-checkpoint spending and Unknown occupancy must survive recovery.
The module's `capture` and `rebuild` functions also accept existing
`OperatorDatabase` objects to reuse a retained exclusive backend.

Each capture/rebuild command takes `--pg-bin-dir`, `--source-service`, `--schema`,
`--workspace`, `--old-control-epoch`, `--source-redis` and a new private `--output`
directory. The Redis JSON config contains `endpoint` (`rediss://`, without inline
credentials), `prefix`, `username`, absolute `password_file`, `ca_file`,
`redis_cli` and its `redis_cli_sha256`. Optional positive
`connection_timeout_ms` and `operation_timeout_ms` bound individual commands.
Config files, plan, captures, drain receipt and password must be private files.
The password is passed through `REDISCLI_AUTH`; raw command replies and timestamped
command/hash records stay under the private output directory.

```sh
python3 scripts/management-redis-recovery.py rebuild \
  --pg-bin-dir "$PG_BIN" --source-service "$SOURCE_SERVICE" \
  --target-service "$TARGET_SERVICE" --schema "$SCHEMA" --workspace "$WORKSPACE" \
  --old-control-epoch "$OLD_EPOCH" --source-redis "$SOURCE_REDIS_CONFIG" \
  --target-redis "$TARGET_REDIS_CONFIG" --prepared "$PREPARED" \
  --withdrawn-snapshot "$WITHDRAWN_CAPTURE" --drain-receipt "$DRAIN_RECEIPT" \
  --output "$NEW_PRIVATE_REDIS_RESULTS"
```

The adapter verifies the source's completed budget owner, original claimed issuer
grant, policy/period and actual Redis conservation and indexes. It preserves exact
grant authority, spent amounts, all reservations (including Sent/Unknown),
reconciliation flags and absence of TTLs. Only account addresses and index member
references change for the new epoch. A different checkpoint policy/period,
target conflict or source drift refuses completion; policy limits
never supply an opening balance. It validates every account before writes, checks
exact readback and rechecks source/target before publishing the receipt. An
interrupted attempt can retry exact matching state only while the target has
never been ready. The adapter makes no PG business/readiness writes.

T07 selects the highest `budget_epoch` for each budget with a current definition.
Only that period is restored to the new epoch's `quota:` address. Earlier periods,
including expired periods or a removed budget's final period, retain their entire
ledger and Sent/Unknown evidence under `recovery:financial:`. These archives have
no Gateway admission address. Their original definition comes from the original
claimed grant's completed V6 Operation, rather than today's policy. No old amount
is transferred to the current period. Every original expiry is unchanged;
an expired current period still fails the ordinary T07/Gateway admission checks.

For a previously restored source, supply each prior original owner file with
repeated `--previous-owner-receipt` options. The module API takes their original
file bytes in `prior_receipts`. The source PG's durable ready record must pin
each exact file SHA-256 and prepared-plan binding. The original grant address
then follows the proven source/target account mappings; the last mapping also
requires its real no-TTL Redis marker. This permits repeated recovery and proven
endpoint/prefix relocation without modifying the immutable grant. A missing,
changed or unready receipt, broken chain or missing marker refuses capture before
any rebuild write. Retain these original files with the deployment's recovery
evidence; a reserialized JSON copy does not match its recorded file digest.
When an older checkpoint omits intermediate recovery journals, a ready-pinned
later owner file retains the exact ancestor hashes in each account's
`prior_owner_chain`; those original ancestor files remain required to prove the
complete address path.

Run this owner before other owners populate the new session/runtime realms: those
realms must be empty, and no old cache is copied. T34's numeric floors, pending
jobs and replica-clearance obligations still require their separate owners.
Place the resulting `redis_namespace_rebuilt.json` beside the other receipts and
include its exact file digest in `owners.json`.

中文操作要点：在真实 T17 冻结时保留 Redis 金融快照；撤销旧代次并真实排尽写入和响应后，
再次捕获最新资产。恢复使用撤销时的余额、累计花费、Sent/Unknown 占用和原始已认领授权，
不得用策略上限开账或回滚到检查点余额。新代次仅重新寻址账本与索引，不复制旧会话缓存。
策略或期间不同、目标曾就绪、账本冲突、源变化均拒绝成功回执。完成全部 owner 链后，
仍由既有 `ready` 协调器检查和开放服务；空命名空间不代表 T34 已完成。
仅当前最高预算代次进入新 `quota:` 地址；旧期间整账本保留在 `recovery:financial:`，
不得把过期余额挪到新期间。再次恢复或更换 Redis 坐标时，提供前次 owner 原始文件，
由源 PG ready 中锁定的文件摘要与真实 Redis marker 证明原授权到当前地址的映射链。
缺少证明即拒绝，不改原始授权，也不重设其余额或截止时间。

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

```sh
python3 -B scripts/management-epoch-recovery.py ready "${epoch_args[@]}" \
  --owner-receipts "$RECEIPTS/owners.json" \
  --target-redis /run/operator/target-redis.json > sync-ready.json
```

The first `ready` call reads the target Redis namespace using the same private
operator configuration as the rebuild. While the target PG lock and never-ready
fence are held, it compares the current period set, exact financial key/value
snapshots, persistent recovery markers and empty session/runtime namespaces with
the owner receipt. The receipt must bind the prepared epoch inputs, checkpoint,
recovery ID, source-state digest and target Redis identity. Missing or changed
Redis state rejects readiness and leaves admission closed. Financial balances and
reservation closure are also checked against the restored PG claimed grant,
including `available + occupied + spent = opening_micros`; a rewritten receipt
cannot authorize new credit. A successful `ready`
retry with the same receipts replays the committed result without comparing Redis
with its pre-service balances, because valid requests may have changed them.

After `sync_ready`, the deployment owner opens admission on the target alone,
binds management to it with matching protection keys and new-epoch WAL
registrations, and redirects Gateway traffic. A warm Gateway receives a full
bundle, predecessor transition and mirror reset. Reporting resumes per
authenticated process after confirmed sync. The receiver holds the PG admission
lock through the existing durable commit. Retain both generation receipts and
watermarks with the actual Gateway/WAL and supplier evidence.

中文操作要点：使用实际业务库的完整 T17 包、独立清单摘要、现役代次和空的隔离目标库。
先排尽旧连接及发送中的 ACK，再执行 `prepare` 并保管计划。Redis、补偿和观察查询
分别依据该计划确认新命名空间、备份待办和历史可见性。用这些回执执行 `ready`。
只将新管理进程接到恢复库，保留旧库围栏。供应商凭据的实际效力由供应商侧核验。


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
PG checkouts, including direct usage, loss and body metadata paths. The foreground
then pauses Console/LocalControl admission, stops maintenance, gracefully joins
the real TLS RPC server and its already admitted responses, closes the console,
waits for admitted in-process and socket calls, drains repository queued/active
jobs, and closes pools. Only that successful lifetime completion writes its boot
as drained. Lost connections, process absence, timeout and Drop never write a
successful drain record. A failed/startup-or-crashed boot remains an explicit
blocker; do not delete its row or infer a destruction receipt from elapsed time.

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
success and failure.

```sh
python3 scripts/management-backup-cut.py cut \
  --pg-bin-dir "$PG_BIN" --service MANAGEMENT_OPERATOR_SERVICE \
  --schema hiroute --workspace WORKSPACE --freeze-id OPERATOR_FREEZE_ID \
  --output NEW_PRIVATE_OUTPUT
```

The packet stays `hiroute.isolated-pg-backup/v1`, with the original archive SHA,
complete table/schema/sequence inventory and actual production version/ACK
coordinates. It does not require or seed `t17_demo`. The old demo-only offline
comparison retains its original fixture input contract; production comparison uses
T18's existing full-inventory checkpoint reader, without inventing demo versions
or charges. Keep `manifest.sha256`
independently. `production-drain.json` is a separate source-cut evidence sidecar;
it is not itself a T18 restore-owner receipt. The existing T18 coordinator,
checkpoint validation, owner receipts and isolated source/target protocol remain
unchanged. Optional `--hirouted`, `--hirouted-sha256`, `--console-assets` retain
the original manifest's application pairing, without claiming a native rehearsal.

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
arguments and must match that complete live source exactly. A failure before any
trusted cut witness remains frozen for authoritative operator recovery; neither
missing files nor a timeout authorizes guessing the original state.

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
leaves the cut blocked; no successful backup/drain receipt is published. Selection
of old processes that were authoritatively destroyed remains a deployment-owner
proof, not an expiry policy added by this tool.

中文要点：真实管理进程在任何启动写入／监听前登记 boot，所有服务副本共享持久
冻结门。冻结后等待真实 RPC 已接纳响应完成、控制台与 LocalControl 调用、后台任务、
仓储队列及未知提交结束；只有这些步骤成功才登记排尽。PG 无连接、Pod 不见、超时
或退役都不能代替这条证明。运维连接随后持同一 T16 独占锁完成原格式 dump 与完整
比对，失败保持冻结。解除须匹配 freeze ID，不能覆盖 T18 未 Ready 的代次；恢复后
仅显式解除目标库并重启，不自动放开原源库或重用旧服务池。

This implementation and its prepared offline/real-PG regressions await actual-main
compilation and full multi-replica native qualification. In particular, hold an
actual post-COMMIT response in transport during freeze and require that no cut is
sealed while it can still be emitted. Exercise direct/background writers, unknown
commit results, crashed boots, restart rejection and T18 source/target release
without treating the isolated component drill as production completion.
