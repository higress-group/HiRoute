# Enterprise session deletion and compensation

The PostgreSQL management observation adapter connects the existing authorized
session deletion to the T34 outbox, T33 shared-state barrier and T07 clear ACKs.
Local `--role all` and original SQLite deletion keep their existing path and omit
`distributed_cleanup` from the released V2 response shape.

## Startup and schema

Before enabling the management observation adapter, the migration owner runs the
current `hiroute-management-db --config /absolute/migrate.json bootstrap-observation
--runtime-role hiroute_runtime`. This provisions the existing control/snapshot,
Tier 1, observation and compensation layouts. Runtime cannot create/repair the
compensation schema. Partial/unknown component tables are preserved and rejected.

With `--management-observation-key-file` and `--management-sync-config` configured,
the management store uses T07's persisted workspace/control epoch and requires its
`recovery_ready` serving fence. A recovery cannot retag an old outbox job as current.

Optional `deletion_redis` in the existing sync deployment file enables the consumer:

```json
{
  "deletion_redis": {
    "url": "rediss://redis.internal:6379/0",
    "username": "hiroute-management-session",
    "password_file": "/absolute/management-redis-password",
    "ca_file": "/absolute/redis-ca.pem",
    "prefix": "hiroute:",
    "connection_timeout_ms": 2000,
    "operation_timeout_ms": 5000,
    "max_in_flight": 8
  }
}
```

The example durations/capacity are explicit operator inputs, not calibrated production
recommendations. This is a fragment of the complete sync JSON. Its management ACL
must differ from Gateway credentials and allow only the session/index/barrier script
operations. It has no quota or whole-database clearing authority. Use the same Redis
endpoint/CA/tenant prefix as the Gateways. Shared payload decryption keys are unnecessary
for the existing invalidation script. Relative secret paths and credential-bearing URLs
are rejected by the existing Redis configuration boundary.

Without a configured management Redis consumer, PG local erasure and clear obligations
remain durable; a shared phase is not silently declared complete. Adding/restarting the
correct consumer resumes the outbox. This does not change the original local deployment.

## Commit and replay

The original protected management Apply authorization and accepted preview remain
required on every attempt. The accepted preview's exact digest supplies a stable
operation ID. Under one outer synchronous PG transaction the implementation locks the
existing control workspace row, compensation head and observation meta row, then:

1. Rechecks the original preview/revision, or finds the exact prior local outcome.
2. Runs the original T95 body/fact erasure, rollup policy and tombstone writes on that
   same transaction. No nested delete commit can precede the outbox.
3. Stores the stable compensation operation and all known potentially affected processes
   in that epoch, including disconnected and superseded rows. Missing membership queries
   fail, rather than becoming an empty affected set.
4. Adds the barrier to the existing T07 deletion cursor. Its session generation exceeds
   both prior T07 barriers and prior component operations. There is no second wire cursor.
5. Commits before reporting local success. A reply/commit ambiguity retries the same
   accepted operation; it cannot erase twice or allocate another cursor.

A known historical local-only outcome may receive a new, atomic shared outbox/barrier
under its exact original digest, without repeating erasure. Bare prototype component
rows with missing local job/barrier/tombstone closure are not adopted by guessing.
Backwards/inconsistent heads fail closed. Retained rows are not wiped to make them valid.

## Independent completion phases

The optional `distributed_cleanup` response includes operation/control epoch, the actual
page sequence and session generation, `local_committed`, `shared_cleanup_complete`,
`replica_cleanup_pending` and `all_cleanup_complete`. The last flag requires both a real
successful Redis receipt and zero remaining replica obligations. It is separate from
existing native-object/blob GC flags.

Each sweep freezes the highest committed outbox sequence on its first page.
Each maintenance pass reads one bounded page. Reaching that sequence, an empty
page or a restart returns the cursor to zero. Newer work cannot keep a failed
older job out of the next sweep indefinitely. Redis runs after the PG commit using the retained scoped observation
session ID consumed by T33; the native Gateway publisher and shared SessionKeys derive
that identity through the same production function. Raw native IDs are never hashed or
normalized into another target. Unsupported/nonmatching targets stay pending. Only an
actual successful T33 `SessionInvalidation.deletion_generation` is committed as shared
completion; timeout/unknown results retry the original idempotent operation.

The original T07 protocol checks the reviewed process identity, issued prefix and
sticky reset before passing its **accepted** cleared watermark into the compensation
update in that same transaction. A duplicate cannot clear another UID/process, and a
new process in the same Pod cannot acknowledge an old process's mirror. A whole-mirror
reset ACK can cover compacted pages only after the original clear callback completed.
The consumer and query ports do not use last-contact/heartbeat timeouts to retire rows.

`ObservationQueryPort::session_deletion_progress` and the PG store's management read
return current status under the same retention capability. The dedicated public
progress operation and three-column UI remain T75 integration; replaying Apply returns
current progress with its original local result.

## Replay/retention boundaries

The Tier 1 projection, Tier 2 writer and deletion share the original observation meta
row lock. Request/session tombstones stop late usage/body resurrection. The shared
`content_write` transaction fence checks the known request and its session-through
barrier; per-content expiry fences remain additional checks in the owning writers.
T35's real staging/capture purge hook runs before public content deletion in this
same transaction, including content-only deletion. Chunk cascades and retained-byte
accounting roll back with the original deletion if outbox persistence fails.

No automatic destruction/absolute-expiry evidence source has been invented here.
An old process whose destruction or actual mirror expiry is unproven stays pending,
even if superseded, offline or past a registry timeout. Trusted platform/recovery
clearance and absolute mirror expiry must be connected by their owners. Backups must
include the full schema's compensation and progress rows. Recovery must fence old
consumers and supply the new serving epoch. T18's verified restore transaction also
installs `deletion_recovery_frontier` and `deletion_recovery_generation_floor`, bound
to the checkpoint inventory digest, checkpoint epoch, new epoch and recovery ID.
These tables grant the service SELECT only; runtime neither reads the private
recovery journal nor writes recovery proofs. Completed jobs may remain historical
while their per-session generation floors survive, including another restore.

Before any new distributed deletion or replay, the allocator requires the current
recovered epoch's exact read-only binding, checks the component head against both
its restored head and current jobs, then chooses a generation above the current
session barriers/jobs and its checkpoint floor. Missing proofs, accidental runtime
DML permission, an inconsistent head or exhausted signed generation fail closed
before local erasure. Runtime uses a session-keyed lookup, not a scan of unrelated
historical rows. Backup-contained pending-job re-admission and original local
commit/tombstone closure use the operator-owned `deletion_recovery_job_witness`
table. The same verified prepare transaction binds each pending job's immutable
identity to the exact original local outcome and session tombstone hashes. A second
restore follows only the checkpoint's already bound predecessor witness; unrelated
historical rows cannot supply authority. Missing local witnesses abort prepare.

Runtime progress, shared invalidation confirmation and the real accepted-clear ACK
require the current barrier and either direct local closure or that checkpoint
witness. Original outcomes stay in their original epoch. The verified tombstone
policy/through fence is also projected into the new epoch before readiness so late
usage/body writes remain fenced; this is not a repeated erasure or a completion proof.
Old Redis receipts and replica clear acknowledgements are never promoted. A failed
or changed witness stays pending instead of becoming a successful clear.

## 实现交接范围

管理侧删除、原墓碑、补偿与 T07 统一删除水位使用同一 PG 顶层事务。PG 未确认提交不返回
本地成功；同一授权预览摘要的重试返回原操作、原代次和当前清理状态。Redis 由独立管理 ACL
在提交后执行，只有真实回执确认共享阶段；Sync 只按原有认证、已下发前缀和 reset 验证后的
实际清除水位核销对应 UID/process，离线与 superseded 义务保留。

`distributed_cleanup` 单列本地、共享、副本及全部完成，不借用原本 native/object GC 标志。
原本地模式省略新字段，保留 v0.6.5 形状。没有配置 Redis 消费者不等于共享清理成功；有效
消费者启动后从持久待办继续。没有可信销毁/实际绝对过期证明时不按心跳超时核销。

本轮按用户要求仅实现、源审、提交和本地合流；测试代码可以准备，但未运行构建、测试、
Clippy、数据库/Redis 演练或真实集群验收。T75 外部进度接口/界面、可信销毁/绝对失效取证、
T18 恢复后待办重新准入属于明确后续边界。
