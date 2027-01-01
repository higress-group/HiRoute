# Management PostgreSQL foundation (T91)

For a fresh cluster, start with [Kubernetes deployment](enterprise-kubernetes.zh-CN.md),
[matching Linux images](enterprise-container-images.zh-CN.md) and
[Direct delivery](gateway-enterprise-state.md). The separate
[operator and 43-task acceptance reference](enterprise-deployment-acceptance.md)
defines the qualification scope. The manifest startup rehearsal covers deployment,
new Plan publication and Direct usage configuration; it sent no inference and makes no new billing claim.

全新集群从[部署指南](enterprise-kubernetes.zh-CN.md)、[镜像准备](enterprise-container-images.zh-CN.md)
和 [Direct 用量投递](gateway-enterprise-state.md)开始；完整操作与 43 项验收入口见
[验收参考](enterprise-deployment-acceptance.md)。本次清单首启演练覆盖部署、新 Plan 发布和 Direct 用量
配置，未发送推理请求，不新增真实费用或持久计费资格结论；历史证据保留原有候选与范围。

Enterprise management owns the PostgreSQL driver, connection information and
Secrets. Gateway has no PostgreSQL dependency, DSN, password or database socket.
Local `--role all`, standalone file Gateway and their SQLite stores are unchanged.
The [enterprise management entry](standalone-cli.md#enterprise-management-process) opens a workspace-bound configuration repository. Before its first start, use the migration identity to install the control schema:

```sh
hiroute-management-db --config /absolute/path/migrate.json bootstrap-control --runtime-role hiroute_runtime
```

Start the daemon with the runtime identity and retain its ownership lock and console credentials across restarts. The terminal management writer commits publication records and active/LKG heads in PostgreSQL; local experimental publication files are preserved but do not supply current authority. Optional [Gateway SyncConfig](management-gateway-sync.md) requires the additive `bootstrap-gateway-sync` schema and an explicit deployment configuration.

## Version and connection boundary

[Locked inputs](../contracts/management-postgres.v1.json) qualify PostgreSQL 16.16
with `tokio-postgres=0.7.19`, `deadpool-postgres=0.15.0` and
`tokio-postgres-rustls=0.14.0`. The initial supported server range is PostgreSQL
16, patch 16.16 or later; another major requires explicit qualification. The
immutable selected image is recorded by digest and architecture. Native arm64
macOS server qualification and the image's executable identity are separate;
the full container lifecycle remains a separate acceptance scope. The
[Kubernetes guide](enterprise-kubernetes.zh-CN.md) covers the Helm deployment.

The management-only crate defaults to eight connections. The 1000 ms checkout
deadline covers waiting, recycling and establishing a connection together. It
can expire before the separate 2000 ms connect limit. Fast recycling checks
whether the connection is closed without issuing a verification query.
The client uses rustls with the ring provider and checks the host and explicit CA.

### Inspecting connection acquisition

With an authenticated Management owner session and client context, POST
`{}` to `/api/console/v1/workspace/gateway-instances/pool`. This reads the
local process's shared pool without waiting for a connection or issuing SQL.
Values reset when the pool is replaced. Use the same replica for comparisons.

- `max_size`, `size`, `available` and `waiting` are approximate point-in-time
  gauges. Eight open sessions may all be idle.
- `completed`, `failures` and `timeouts` count completed checkouts, failed
  checkouts and acquisition timeouts. The first count includes the other two.
  Cancelled futures do not count. `elapsed_us` is cumulative and `max_elapsed_us`
  is the largest duration. Both include backup admission when applicable.
- `last_failure` is null until the first failure. It reports the Unix timestamp
  in milliseconds, phase, static error category, duration and pool gauges.
  A `deadline` means the overall budget expired. Only the driver's explicit
  timeouts identify `wait`, `create` or `recycle`. The sample follows failure,
  so the waiting count can already have fallen. Backup checks after checkout
  are outside the acquisition deadline.

Snapshot failures log a static reason such as `snapshot.pg.acquire.timeout`
or `snapshot.pg.acquire.permission`. The Gateway still receives Unavailable.
An acquisition failure alone does not authorize retrying a partially completed
publication or renewing a lease from cached data.

Example config (no inline password/DSN):

```json
{
  "host": "postgres.management.svc",
  "port": 5432,
  "database": "hiroute_enterprise",
  "username": "hiroute_runtime",
  "schema": "hiroute",
  "password_file": "/run/management-pg/password",
  "ca_file": "/run/management-pg/ca.pem",
  "pool_max_size": 8,
  "acquire_timeout_ms": 1000,
  "connect_timeout_ms": 2000,
  "statement_timeout_ms": 10000
}
```

Host, database, username and schema are explicit; Unix sockets, DSNs, unsafe
identifiers and zero budgets are rejected. Mounted files must be regular. Atomic
projected Secret symlinks are resolved into a held no-follow file without chmod
or adoption. Password bytes preserve spaces and allow one terminal newline. CA
and password are read when constructing a replacement pool; rotation replaces the
pool/restarts its management owner, rather than silently changing an old pool's
identity. Mount these inputs only into management and controlled database Jobs.
The pool stores no configuration snapshot, ciphertext or provider credentials.

`PgError` and the diagnostic command emit closed codes. They do not format driver
error chains or connection configuration. Pool/Config debug does not expose
secrets or DSNs. A failed connection is never proof that an SQL mutation did not
commit; T92/T94 retain transaction/operation-ID and ACK authority.

## Roles and schema bootstrap

The operator provisions a dedicated database and schema. For an external PG,
management never creates/deletes the operator's database or changes other schemas.
Use separate roles:

| Identity | Grants |
| --- | --- |
| Operator | Controlled database/role/schema provisioning, backup and recovery; not injected into management runtime. |
| Migration | LOGIN, schema ownership; no superuser, database/role creation, replication, bypass-RLS or role memberships. CONNECT to the dedicated database. |
| Runtime | LOGIN and CONNECT, schema USAGE and application DML/sequence use; no schema CREATE, database CREATE/TEMP, administrative flags or role memberships. |

Revoke PUBLIC CONNECT/TEMP/CREATE on the dedicated database as appropriate; grant
CONNECT directly to both roles. Revoke PUBLIC schema privileges and ensure runtime
cannot create in `public`. Give the migration role ownership only of the designated
application schema; do not grant database CREATE. Passwords are supplied through
protected provisioning inputs, never process argv or checked-in SQL.

Build and run the controlled migration entry with its separate config:

```sh
cargo build --locked --offline -p hiroute-management-storage --bin hiroute-management-db
hiroute-management-db --config /run/management-pg/migration.json bootstrap --runtime-role hiroute_runtime
hiroute-management-db --config /run/management-pg/runtime.json probe
```

All management schema writers take the same database-wide advisory lock on a
dedicated physical connection. The connection executes the DDL and commit, then
closes. Competing jobs wait up to their configured statement timeout. PostgreSQL
releases the lock on disconnect and rolls back an open transaction. After an
interrupted commit, inspect the installed schema before retrying the idempotent
bootstrap.

`bootstrap` checks schema ownership, creates the foundation marker, sets future
table/sequence grants and limits the marker to runtime SELECT. `bootstrap-control`
commits this foundation and the control schema in one transaction. Both accept
an existing foundation v1 marker and complete control v1 or v2 installations.
A partial control table set or an incompatible marker stops
the migration. The Tier 1 installer also takes the database migration lock.

Use the runtime identity to check a target binary's **control schema version**
before rolling back the management deployment:

```sh
hiroute-management-db --config /run/management-pg/runtime.json check-rollback --target-version 3
```

The command reads the installed markers and reports the inclusive range of
compatible target schema versions. Control v3 supports [3, 3]. A complete v1 or v2
installation requires `bootstrap-control` before a v3 process starts. An unsupported
target produces a nonzero exit and the closed error `schema`. This check performs
no downgrade DDL. Management startup requires the complete control schema and
checks its own target under the same shared lock before opening its endpoints.
The foundation `probe` also accepts a foundation-only installation and checks
the control schema when present.

Runtime readiness rejects admin/owner capabilities, role memberships, missing
schema/usage or incompatible markers. Real PG enforces the DDL denial itself;
readiness checks do not replace database grants. A pool limit is per management
process: choose replica count and PG server connection budget together.

## Isolated local verification

`scripts/management-pg-fixture.py` requires an empty or explicitly owned root and
pinned PostgreSQL 16.16 binaries. It starts an independent loopback TLS server with
SCRAM host authentication. Its private Unix socket is operator-only fixture
control and uses local trust; it is not the production connection policy.

```sh
python3 scripts/management-pg-fixture.py --root /absolute/evidence/pg --pg-bin-dir /absolute/postgresql-16.16/bin prepare
HIROUTE_PG_FIXTURE_MANIFEST=/absolute/evidence/pg/manifest.json \
HIROUTE_PG_EVIDENCE=/absolute/evidence/results \
python3 scripts/validation.py backend run --ref refs/heads/TASK_BRANCH --wait-for-lock \
  --plan T91-management-pg --phase focused -- \
  cargo test --locked --offline -p hiroute-management-storage --all-targets -- --include-ignored --test-threads=1
python3 scripts/management-pg-fixture.py --root /absolute/evidence/pg stop
```

The real-server vectors cover TLS CA and hostname failures, plaintext refusal,
bootstrap repeat/rollback, runtime DML vs DDL/TEMP/admin denial, wrong identity,
secret failure, one-connection acquisition timeout, stalled TLS cancellation,
server statement timeout, role escalation refusal and reconnect after an actual
server restart with committed data intact. The fixture refuses a foreign/reused
PID and never removes a database or data directory. Preserve raw receipts before
owner-led cleanup. Server installation, tool/source/image hashes and offline
input receipts belong to the task evidence.

For the pre-migration backup, failed DDL and isolated database/application rollback drill, follow [management PostgreSQL recovery](management-pg-recovery.md).

## 中文操作边界

PG 连接、驱动与 Secret 仅属于企业管理服务及受控数据库作业。Gateway 不接收 PG
DSN，也不直连数据库；原一体化和文件模式继续使用原本的本地存储。

当前固定 PostgreSQL 16.16、驱动与 TLS 适配版本，支持范围和不可变镜像摘要见锁定
输入。管理连接池默认上限 8、获取超时 1000ms、建连上限 2000ms；获取总期限同时约束
排队、回收及建连。TLS 强制校验 CA 和主机名，不自动退回明文。密码和 CA 通过文件
挂载，只在新建池时读取；更新身份或 CA 时替换管理池/重启其所有者。

由数据库管理员预建独立库和指定 schema，迁移角色仅拥有该 schema，运行角色只有
CONNECT、USAGE、业务 DML 和必要 sequence 权限，不能创建 schema/库/角色/TEMP 表，
也不能修改引导版本标记。管理运行身份不能继承其他角色。引导事务可重复执行，
遇到错误 schema 版本回滚并拒绝就绪；不会创建或删除外接现场数据库。

所有迁移入口在同一条专用连接上取得数据库级锁、执行 DDL 并提交。竞争进程按
`statement_timeout_ms` 等待。连接中断后 PostgreSQL 释放锁，并回滚尚未提交的事务。
`bootstrap-control` 在一个事务中安装基础标记和控制表。回退管理二进制前，用运行身份执行
`check-rollback --target-version 2`，参数是目标程序的控制 schema 版本。当前 v2
接受闭区间 [2, 2]。完整的 v1 控制库须先执行 bootstrap-control 升级。此命令只读；管理进程启动也会检查两个版本标记和完整控制表集。

上面的 bootstrap 命令使用迁移身份，probe 使用运行身份。日志只输出闭合错误码，
不打印 DSN、密码或驱动错误链。真实 PG 用例必须指定独立夹具清单，不能访问环境中
随意发现的数据库。测试中的私有 Unix socket/trust 仅用于该夹具管理员控制，管理
客户端仍通过 TCP、TLS 和 SCRAM 验证。业务配置仓储、发布、持久账务 ACK、Helm 和
真实管理进程装配分别由后续任务验收，不能用连接成功代替产品链路成功。

## Publish an employee model grant on a new cluster

After the normal management workflow has committed a routable Plan, a trusted
deployment operator can publish its employee bearer without a fixture program or
direct SQL. The command requires the existing management PostgreSQL runtime
identity; an employee bearer has no management or database authority.

Read the actual publication CAS baseline through the existing Plan query:

```sh
hiroute routing show PLAN_ID --output json
```

Use `.data.publication.revision` as `PUBLICATION_REVISION`, not
`.data.agent_plan_revision`. Then run the installed production operator entry:

```sh
hiroute-management-db --config /absolute/runtime.json employee-grant \
  --workspace enterprise/example \
  --grant-id employee/alice \
  --plan PLAN_ID \
  --protocol responses \
  --expected-publication-revision PUBLICATION_REVISION \
  --expected-generation 0 \
  --token-file /private/employee-alice.token
```

`--plan` may be repeated for up to 32 exact published Plans. Supported protocols
are `responses`, `messages` and `chat-completions`; the selected Plan must support
that protocol. An employee Chat Completions token serves `POST /v1/chat/completions`
on the selected aliases without granting native Hermes privileges. Use a separate
employee ID and private token file for each protocol so existing Responses users keep
their access. Upgrade management and its database CLI together before issuing Chat
grants. A management build without employee Chat support cannot load a publication
containing those grants. The Gateway still receives ordinary Plan routes.

The employee ID after `employee/` uses 1–128 ASCII letters, digits,
`-`, `_` or `.`. This namespace cannot overwrite a native AgentConnection grant.
No all-published, fixed-model, Worker or native-installation authority is inferred.

The token file must be an absolute private regular file with one link. If absent,
the command generates a 256-bit CSPRNG bearer, creates the private file without
replacement, and syncs both bytes and directory entry before publishing authority.
If present, it reuses the exact 43–128 byte safe token; it does not trim a newline,
overwrite, chmod or adopt a link/insecure file. Bearer bytes never enter command
arguments, output, diagnostics or PG publication records. Only their irreversible
verifier is published. A failed issuance can leave an unpublished private file;
retain it and retry the identical command rather than replacing it after an
uncertain response.
Shorter prefixes are refused so a concurrent reader cannot publish a partially
written generated token. Unix reuse checks private mode and syncs the held file;
Windows uses its private identity handle boundary. The directory entry is synced
before publication on creation and replay.

New grants use expected generation zero. Rotation uses the last issued generation,
a fresh token-file path and a freshly observed publication revision. The transaction
rejects an attempted new generation with unchanged bearer and scope; reusing the
already-issued file cannot be reported as token rotation. The transaction
checks current Control Plan heads, pending writer/finalization/publication ownership,
the exact expected generation and publication, then shares the normal immutable
prepare/active/LKG CAS. Insertion and activation commit together; a failure exposes
neither a partial grant nor a stranded prepared publication. An identical committed
retry returns `existing: true` without advancing either revision or generation.
That receipt names the actual active record in the same transaction; an unrelated
publication may have advanced the workspace after the original issuance, but the
grant must still match the exact original verifier, generation and Plan routes.

The success receipt schema is `hiroute.employee-grant-published/v1`:

| Field | Meaning |
| --- | --- |
| `workspace_id`, `grant_id`, `generation` | Exact active employee authority |
| `publication_revision`, `publication_digest` | T93 immutable record revision/hash |
| `gateway_publication_digest` | G0 projection payload identity used by Gateway readiness and request trust |
| `model_grant_digest`, `model_aliases` | Derived scope digest and actual served aliases |
| `existing` | Exact request already active; no new publication was written |

The record hash and Gateway payload identity name different bytes and must not be
interchanged. Publication success proves the PG head, not immediate installation
on every Gateway. The normal management SyncConfig assembler detects that head and
publishes a complete bundle; wait for each serving Gateway's actual readiness to
match `gateway_publication_digest` before using the supplied token file and one of
`model_aliases`. Existing bounded snapshot TTL and revocation behavior still apply.
This path provisions a fresh cluster; it performs no Local data import or recovery.

## Tier 1 observation batches

Management bootstrap installs the Tier 1 schema using the migration identity.
The receiver validates the authenticated node certificate and its live process.
`commit_direct_tier1_batch` holds the PG process-session fence through the commit,
so a replaced process cannot resume reporting under its retired epoch. Direct delivery uses content-addressed immutable
batches; each original UsageRecord retains its producer epoch, sequence, event ID
and request-pinned BundleVersion.

With query projection enabled, ordinary Direct batches (up to 32 records)
hold a shared deletion fence on the workspace and control epoch. Writers acquire
transaction-scoped request and event locks in sorted order before stream locks.
Independent producers prepare request history, safe facts, billing, receipts and
request-specific indexes concurrently inside their transactions. The writer takes
`FOR NO KEY UPDATE` before assigning request IDs or running request-row triggers.
This keeps pagination watermarks in commit order and prevents numeric queue locks
from preceding the shared projection lock. The writer retains that lock for all
remaining request, session, quality-owner, turn, native and numeric updates.

Prepared requests flush after 32 rows or roughly 4 MiB of serialized projections.
A large request can flush alone. Every flush stays in the original transaction,
so a later failure rolls back earlier groups and a successful batch publishes one
query revision. Numeric reconciliation keeps its FIFO target and advances at most
one numeric revision across the source groups in that pass. Erasure and maintenance retain `FOR UPDATE`.
Larger reports take the exclusive path to bound advisory lock use. These are
internal lock modes. The tables, payload format and ACK boundary are unchanged.

Within a stream, the writer groups up to 32 events per SQL operation. It
checks event identities in bulk and verifies skipped inserts against the exact
record or its retained digest. If a session deletion covers an incoming event,
the writer checks execution facts in order so a late event can retire earlier
records in that transaction. Projections reuse existing safe facts and fill gaps
from raw history after checking session deletions. Billing still uses the full
retained history.

A PG transaction commits every received record, including records after a missing
sequence, and projects them without waiting for an unavailable prefix. Scoped event
IDs and stored payload digests make identical retries idempotent; conflicting
coordinates or bytes abort the transaction. A successful response matches the
batch ID and submitted stream records. Its `through_sequence` represents the
committed records covered by that receipt, not proof that every earlier sequence
arrived. Gateway removes only the acknowledged immutable batch.

`tier1_request_billing` reads committed request-scoped records or the retained
billing projection after content-only erasure. Both paths use the frozen quote
and actual reported usage. Missing supplier usage remains unknown. Capacity
eviction, prolonged outage or Gateway crash can lose unacknowledged data.
Private Direct queue/retry/drop metrics and
independent supplier evidence support reconciliation. There is no separate
producer-registration, volume authority or loss-evidence receiver.

## Enterprise configuration repository (T92)

`repository::PgControlRepository` binds one workspace to the T91 pool and implements
`ControlRepositoryPort`, `ComputeManagementRepositoryPort` and the existing typed
source/pool control seams. It also implements the new narrow
`PlanManagementReadPort` and `SourcePriceReadPort`; the SQLite adapter forwards
those same traits to its unchanged owning methods. Pure default-preference
transition logic is shared in the domain crate, rather than duplicated in PG.

Prepare the configuration schema with the controlled migration identity:

```sh
hiroute-management-db --config /run/management-pg/migration.json bootstrap-control --runtime-role hiroute_runtime
```

This transaction installs `control_repository_meta(version=3)` and the complete
expected table set. It upgrades complete control v1/v2 installations under the
same migration lock and transaction. Schema3 adds immutable saved decision-service
revisions, live/deleted heads and source-effect receipts. During that upgrade,
authenticated active publications seed their exact decision records; prepared or
last-known-good-only records do not authorize a saved connection. Conflicting
retained records stop the transaction. Current saves use the admitted Control
journal and become visible only on terminal success, independently of Gateway
publication. Deletion removes saved revisions and retains a tombstone; old
publication bytes cannot restore that identity through a read.

The installer refuses an unknown version or partial existing
schema instead of silently creating over retained journal/configuration state.
The runtime identity cannot update that marker. The operator provisions the database,
roles and schema. The migration coordinator owns the installation transaction.

The synchronous domain ports run on a management-owned async runtime. A bounded
queue admits at most 64 waiting jobs and at most the configured pool count of
active jobs. One call deadline includes queueing; an already expired queued job
cannot start a mutation. A timed-out or disconnected COMMIT is an unknown result,
not permission to replay it. Stable domain operation IDs reconcile later reads.
Calling these ports from a management runtime does not invoke nested `block_on`
on that caller. No model request or Gateway task contacts PostgreSQL.

Admission consumes the exact protected Apply capability and claims the workspace
writer in the same PG transaction as the new immutable operation input. Principal,
workspace, accepted digest, expected target/dependency revisions, expiry/revocation
and one-shot use are checked again at consumption. Identical idempotency replay
returns the same operation before re-consuming its capability; conflicting content
or stale revisions cannot overwrite it. The local-UID-only admission shortcut is
not an enterprise administrator authorization surface.

Journal saves compare the current generation and immutable plan/request identity.
Control effects preserve their before value/digest/owner and remain staged until
activation. Native source/credential-reference records, network policy, model
defaults, API links and budget configuration share source CAS and effect ownership.
Registered source/binding/inventory/pool projections use the same domain validators
and exact revision/digest expectations as the local adapter. Successful activation
updates configuration, target head and the effect together. Compensation requires
current ownership and advances the workspace revision while restoring prior data.
A failed statement/transaction does not expose a partial source or new head.

Plan drafts and immutable versions keep their domain contracts. New prepared
versions protect references but are not published content. Successful terminal
journal commit publishes the exact version/head or applies the draft CAS in the
same transaction; a failed draft/head check rolls the whole terminal commit back.
Disabled current heads remain references; unheld published history alone does not
permanently block source removal. Exact durable holds remain protective until
owner reconciliation, even after a wall-clock deadline. Reconciliation uses the
workspace lock before its recovery row and preserves a closed barrier if validation
fails. Protected reference selection joins the indexed prepared/current/held set
rather than decoding unrelated immutable history. Preserve the existing management
admission guard across lifecycle checks and the operation itself; read/retention
ports do not independently grant execution authority.

Prices retain exact source identity, binding/source revisions, canonical override
digest, integer units and existing FollowCatalog semantics. Both stage and activate
validate the current source/binding. Missing sources remain NotFound; stale identity
or revisions remain Conflict. A rollback cannot overwrite a newer owner.

Budget storage here is configuration only: existing `KeyBudgetDefinitionV1`, Key
bindings and the operation's policy witness. It never creates, resets or rewinds
an execution account's balance, occupied amount, spent amount, `budget_epoch` or
period. T29's management provisioning/publication adapter must obtain those from
the authoritative execution ledger. Definition `policy.amount_micros` is not a
balance reset value for an existing account.

### Provision a limited Key ledger

Build the management commands from the same revision. A database migration owner
first installs the current control repository and T07 Gateway sync schema, then
the companion grant store in its separate schema. Use two distinct restricted
PostgreSQL identities for issuer and provisioner; neither is the ordinary runtime
identity. A repeated companion install requires the same pair and preserves grants
and their consumed markers. For older receipt-only installations, install T07 then
repeat this explicit bootstrap before using the fresh issuer/publication path.

```sh
cargo build --locked -p hiroute-management-storage --bin hiroute-management-db \
  -p hiroute-daemon --bin hiroute-quota-authorize --bin hiroute-quota-provision
hiroute-management-db --config /run/hiroute/migration.json bootstrap-quota-provision \
  --provisioner-role hiroute_quota_worker --authorizer-role hiroute_quota_issuer
hiroute-management-db --config /run/hiroute/migration.json bootstrap-gateway-sync \
  --runtime-role hiroute_runtime
hiroute-quota-authorize --config /run/hiroute/quota-issuer.json \
  --workspace enterprise/example inspect --budget-id budget/example
# The financial owner approves a complete, explicit grant in opening.json.
hiroute-quota-authorize --config /run/hiroute/quota-issuer.json \
  --workspace enterprise/example issue --grant-file /run/hiroute/opening.json
hiroute-quota-provision --config /run/hiroute/quota.json \
  --workspace enterprise/example --grant-id opening-2026-12 --publish
```

After installing the companion, rerun `bootstrap-gateway-sync` with the migration
identity and explicit `--runtime-role`, even if Gateway sync was installed earlier.
This grants the management runtime companion-schema USAGE and SELECT only on
`grant_id`, `workspace_id`, `redis_target`, `redis_prefix`, `ledger_address`,
`grant_json`, `grant_digest` and `claimed` in `quota_provision_grants`.
It grants no issuer/provisioner membership, grant issuance, claim mutation or
financial function execution. The runtime role must differ from both financial
roles. Do not replace these grants with table-wide DML or either financial identity.

For a saved enterprise Native source, use `hiroute compute budgets preview` with its
current model selection and Key ID. Apply the returned spec, digest and revisions
through `hiroute compute connection apply` and wait for the Operation to succeed.
Leave `initial_remaining_micros` unset. The issuer supplies the actual opening
balance in the next step.

企业管理端给已保存的 Native Key 配置额度策略时，先用 `compute budgets preview`
预览，再通过 `compute connection apply` 提交。沿用当前模型选择和 Key ID，
省略 `initial_remaining_micros`。执行账户的期初金额由独立签发人显式授权。

1. **Definition and issuer witness.** Finish the ordinary budget definition and
   Key binding Operation first; initialize the T07 workspace and complete required
   recovery. `inspect` requires the separately installed issuer identity and returns
   `workspace_id`, `control_epoch`, the full current `definition`, its canonical
   `definition_digest` and completed `definition_owner_operation_id`. It returns no
   credentials or opening balance. Its `--config` file is an existing `PgConfig`
   JSON object using issuer credentials, with the usual password/CA file mounts.
2. **Explicit financial authorization.** The issuer approves a complete
   [QuotaProvisionGrant](../crates/management-storage/src/quota_provision.rs) JSON
   object with `grant_id`, the inspected workspace/control epoch, `budget_id`,
   definition digest and owner Operation, explicit `period_id`, increasing
   `budget_epoch`, `expires_at_unix_ms`, `opening_micros`, exact `redis_target`
   endpoint including database and `redis_prefix`. Omit `import` for a fresh
   deployment. `opening_micros` is required even for zero and is independent of
   `definition.policy.amount_micros`. Store input files privately. `issue` validates
   the current definition/owner/epoch under the workspace lock, inserts the
   immutable authorization and prints `grant_id`, `grant_digest`, `ledger_address`
   and `existing`. A matching retry returns `existing:true` without changing the
   consumed marker. A different grant cannot reopen the same ledger address.
   Calendar rules and published snapshots do not issue credit. The issuer owns
   balance provenance and resolution of any previous spending/Unknown occupancy;
   this fresh command does not read or transfer a prior deployment's balances.
3. **One-shot Redis opening and period publication.** The provision config has a
   `postgres` object in the existing management runtime format using provisioner
   credentials, and a `redis` object containing `endpoint`, `username`, absolute
   `password_file`/`ca_file` paths and `prefix`. It validates the live definition
   and completed owner, durably consumes the grant in PostgreSQL, then performs
   the real Redis opening or read-only verification. Only after Redis acknowledges
   `created` or `existing`, `--publish` derives period metadata from that immutable
   claimed grant, rechecks current epoch, definition, completed owner and recovery,
   and writes T07's existing `gateway_budget_periods` plus `material_revision`.
   It accepts no caller balance, period or success flag at this step. The success
   receipt has the existing `outcome`, `ledger_address`, `ledger_policy_digest`
   and `grant_digest` plus `period_published:true`. Omitting `--publish` preserves
   the receipt-only command and output; it does not publish a period.

The provisioner's Redis identity needs RESP3/TLS setup, `EVALSHA`, `SCRIPT LOAD`,
`TIME`, `TYPE`, `PTTL`, `HGET` and `HSET` on its quota key family. It is a trusted
workload: this credential can write those hashes directly, and its narrowly
privileged period completion is not a cryptographic Redis attestation. Mount
neither issuer credentials nor Gateway snapshot protection keys in it. The issuer
cannot consume grants or publish periods; the provisioner cannot issue grants.

A period receipt is not a Gateway readiness ACK. The existing T07 publisher sees
the material revision, assembles the limited-Key period reference and distributes
its next snapshot. Wait for that snapshot's Gateway ACK and the normal Plan and
employee authorization publication before declaring the Key usable. No daemon
restart is required for this metadata refresh. Gateway admission still validates
the actual matching Redis account and fails closed on a missing/mismatched ledger.
If Redis succeeded but period publication failed or its COMMIT acknowledgement was
lost, retain the grant and any earlier receipt and retry the same grant after recovery. An unchanged
period retry does not advance material revision again. Never reset `claimed`,
overwrite the account or issue an alternative grant to resolve an uncertain result.
The prepared [fresh-host regression](../scripts/test-quota-fresh-host.py) exercises
the real issuer and provision commands against isolated synthetic PG/Redis setup;
it does not establish the full provider/Plan/employee deployment journey.

Concurrent calls can observe a committed claim while its first Redis write is
still in flight. A retry with the same grant verifies the ledger without writing
to it. If the creator stops in that interval, the submit outcome is uncertain,
or Redis loses the account, the consumed grant cannot recreate it. Previously
operator-created accounts without matching issuance metadata require reconciliation.
Preserve the grant store and Redis account, reservations, indexes and tombstones
together through backup, restore and failover. Fence writers and reconcile their
history before resuming after a rollback of either store. A new endpoint, prefix,
control epoch or period requires the issuer to resolve any prior spending or Unknown
occupancy. The command performs a single operation and schedules no renewal.

管理端使用独立 PG 签发角色持久化周期、epoch、截止时间及有来源的期初余额；
执行角色只读取 T92 定义和已完成的 Operation，在 PG 消费一次授权后才写 Redis。
按同一授权重试只核验既有账本。无法确认首次写入、账本丢失或旧账本缺少签发凭据时，
由额度所有者核对已消费金额及 Unknown 占额。部署方负责隔离签发、执行及 Gateway 凭据，
`--publish` 在 Redis 真正成功后登记现有 T07 周期元数据；等待新快照和 Gateway ACK，
再确认正常 Plan 与员工授权已经发布。旧的不带该参数调用仍只输出开账回执。
此命令不会按策略金额补款或自动续期。

### Prune retired Key reservations

Management schedules cleanup when its existing [budget Redis connection](management-gateway-sync.md#optional-key-budget-reads)
is configured. Each process starts a single timer on the budget runtime. The
first pass starts after one minute. The next pass starts 24 hours after a
successful pass, or 15 minutes after a failed or partial pass. With no
`budget_redis` configuration there is no timer. The default Helm chart does
not supply this connection. No cleanup-specific Kubernetes resource is required.

The timer reuses the Management PG pool and Redis client. Read-only PG
transactions check the consumed grant, original endpoint and prefix, immutable
ledger binding, definition, operation, current ready epoch and backup admission.
The runtime cannot claim, issue or publish credit through this path. No role,
password or permission is changed. The balance reader itself remains read-only.
A Redis ACL limited to balance reads cannot perform the cleanup. A denied
operation records a failure and leaves the affected records in place. There
is no fallback to Gateway or session deletion credentials.

Each pass reads up to 32 grant IDs at a time, alternating between their ledgers.
Before each Redis page, Management checks the authority again and ends the PG
transaction. Each Redis call checks up to 32 index members. A failed grant does
not block later grants. Management reports aggregate counts for completed scans
and logs errors without grant IDs, balances or credentials. During shutdown or
backup drain it stops taking new pages and waits for an outstanding Redis call.
A restarted process scans from the beginning. Completed pages are idempotent.

For an operator-initiated pass, the existing provisioner role and CLI remain
separate from the in-process timer. Use the original quota bootstrap to install
the provisioner's epoch check. Redis pruning uses TLS, script execution,
`TIME`, `TYPE`, `PTTL`, `HGET`, `SSCAN`, `SCARD`, `SISMEMBER`, `ZSCORE`,
`SREM` and `DEL` on the configured quota key family. Keep manual writers
stopped during backup and epoch recovery.

```sh
hiroute-quota-provision --config /run/hiroute/quota-maintenance.json \
  --workspace enterprise/example --sweep-retired
```

This single pass prints `grants`, `pages`, `inspected`, `removed`, `retained`
and `failed` counts and exits nonzero on partial failure. Do not combine it
with `--publish`, `--grant-id`, `--prune-retired` or `--cursor`.

For a manual, single-grant page use the existing command.

```sh
hiroute-quota-provision --config /run/hiroute/quota-maintenance.json \
  --workspace enterprise/example --grant-id opening-2026-12 --prune-retired
```

Repeat with the returned `--cursor "$next_cursor"` until `scan_complete` is
true. Each call checks up to 32 members and returns the counts `inspected`,
`removed` and `retained`. Restart a scan from the beginning after a lost
receipt. Schedule another pass as more records age out. The command has no
resident timer and cannot be combined with `--publish`.

PostgreSQL must confirm the original grant, endpoint, prefix, current
definition and ready control epoch. Both database and Redis time must have
reached the grant expiry. Redis removes a reservation hash and its set
membership together only for `settled` or `released` records with a trusted
close time at least seven days old. Pending entries, sent or unknown outcomes,
imports and legacy tombstones without a close time remain. Balances, the
consumed grant and reconciliation flags are preserved. After removal, an old
usage retry is rejected and cannot charge again. Keep cleanup paused during
backup or epoch recovery alongside the other ledger writers.

周期过期且记录进入终态满七天后，运维任务可用 `--prune-retired` 分页清理普通授权的
已结算或已释放记录。每次最多检查 32 条，按返回的 `next_cursor` 继续至
`scan_complete`。保留待发送、已发送、结果未知以及无法证明关闭时间的记录。
Management 复用已有的 `budget_redis` 连接和 PG 运行身份。未配置该连接时不启动清理。
启动一分钟后运行首轮，成功后间隔 24 小时，失败后间隔 15 分钟重试。仅有余额读取权限时，
Redis 会拒绝删除。服务保留记录并报告失败，不会自动提权或借用其他账号。停止和备份排空时，
任务停止接收新页并等待已发送的 Redis 操作结束。手动整轮清理使用 `--sweep-retired`。

### Read enterprise Key balances

The existing `hiroute compute budgets get` command reads committed PG definitions,
Key bindings and published periods, verifies their consumed issuer grants, then
reads the matching Redis ledger through the separate optional `budget_redis`
configuration in [management SyncConfig](management-gateway-sync.md#optional-key-budget-reads).
Its request, pagination and result fields remain the existing CLI contract.
`balance_micros` includes reserved funds and may show debt;
`available_micros` excludes reservations and is clamped at zero. Current-period
`spent_micros` and `reserved_micros` come from the execution account, never from
the policy amount or an estimated usage report.

For fresh provisioning, `lifetime_spent_micros` sums the current and all verified
published historical periods in the same control epoch. Keep historical permanent
Redis ledgers and their PG grants/Operation witnesses after business expiry;
expiry stops new admissions, but does not discard settled spending. Reading never
initializes an account, renews a period, releases reservations or reconciles a ledger.

A nonempty budget query returns `Unavailable` when its reader is unconfigured,
its period is unprovisioned, recovery is incomplete, or PG/Redis authority, retained
history or accounting cannot be verified. A missing historical ledger, unknown
prior control epoch or imported balance without a verifiable lifetime baseline
also fails closed. It never substitutes a zero balance or partial lifetime total.
An empty selected budget set can still return its normal empty result without a
Redis reader. Preserve the original grant/account evidence and use the financial
owner's reconciliation/recovery procedure before retrying an unavailable read.

企业预算查询沿用 `compute budgets get` 的请求、分页和返回字段。先安装 companion，
再以迁移身份执行 `bootstrap-gateway-sync --runtime-role hiroute_runtime`，显式授予
运行身份上述八列只读权限；不得授予签发、消费授权或执行账本写权限。管理端通过独立
`budget_redis` 只读凭据核验 PG 授权与真实 Redis 账本，余额包含占额，可用额扣除占额并
最低显示为零。新部署的累计花费包含同一控制代的全部已核验历史周期，需保留旧账本、
授权和原 Operation 见证。读取不充值、不续期、不释放占额。未配置读取器、缺失或不可信
账本、恢复未完成及无法核验累计基线的旧导入均返回 `Unavailable`，不以零余额或部分
累计值代替；没有选中预算时仍可返回正常空结果。

The management daemon installs the workspace repository behind the existing console and Plan compiler. T93
owns PG publication prepare/active/LKG, adds those publication references to
configuration removal checks, and supplies explicit legacy-adoption authority.
Until that authority exists, legacy publication adoption returns Unavailable.
No adapter-only test claims those product flows or T15 are already complete.

### 配置仓储操作边界

T92 的 PG 仓储固定 workspace，复用既有 Operation、修订、幂等键、价格和模型配置
语义。同步领域端口通过专用管理线程上的异步连接池执行，排队和在途任务有界；
过期排队任务不会开始变更，提交结果不明时按原操作 ID 查询，不自动重放。
Gateway 仍没有 PG 驱动或连接信息。

`bootstrap-control` 使用迁移身份，只初始化当前指定 schema；已有版本错误或表集
不完整时拒绝覆盖。运行身份只读版本标记。Apply 能力的一次消费、workspace 写者
认领和操作输入同事务提交；journal 按原代次 CAS，配置效果先暂存后激活。事务失败
不暴露部分新源或新修订，补偿只恢复仍属于该操作的状态。

Plan 正文/头和 draft 修改在操作终态 journal 同一事务提交；disabled 当前头仍保护
依赖，历史正文仅在 prepared 或被真实 owner 持有时阻止清理。恢复验证失败保持屏障
关闭，不能用时间到期猜测 owner 已结束。价格沿用整数金额和 FollowCatalog 口径，
源不存在与修订冲突保留原错误分类。预算这里只存定义、Key 绑定和配置见证，不根据
配置额度重置已存在执行账户余额；余额、占用、花费、代次和周期由 T29 执行账本负责。

管理进程已将此仓储接入原控制台与 Plan 编译器。发布 active/LKG、完整发布引用和 legacy adoption 权限
由 T93 接通。在此之前，仓储测试通过不等于管理进程、控制台或 T15 链路已完成。

## Management observation reads and retention

`observation_query::PgObservationStore` implements the current management query
adapter. Migration installs `install_observation_query_schema` after Tier 1;
management then opens the adapter with the selected accounting epoch and its
`DigestAuthority`. Existing incompatible, unreleased prototype tables are
preserved and rejected before DDL or query admission. They are not a supported
released-data migration source. No PostgreSQL connection, Secret, local SQLite
mirror or filesystem body cache is added to Gateway.

Observation projection installation uses the T16 session migration owner for
pre-admission, DDL, post-admission and commit on one physical backend. It checks
the existing foundation/control schema and preserves incompatible projections;
it does not create a separate migration coordinator.

For an existing enterprise database, take and verify a complete pre-upgrade
backup, drain Management writers, and run the current migration command before
starting the matching Management binary:

```sh
hiroute-management-db --config /run/management-pg/migration.json bootstrap-observation --runtime-role hiroute_runtime
```

This entry installs the workspace directory, node join grants and enrolled node
records through `bootstrap-gateway-sync`, then installs the observation and deletion
layouts. Repeated execution preserves existing workspaces, grants and nodes. The
runtime role keeps SELECT, INSERT and UPDATE on those three tables and cannot
DELETE their rows. If an earlier database retains `enterprise_workspace_workloads`,
its historical ServiceAccount binding rows remain stored while the migration
revokes all runtime access to that retired table. A fresh installation does not
create it. Enrolled node certificates provide current control-plane authority.

Retained enterprise development databases can have the old required `claim_uid`
column in `observation_tier2_grant`. The observation migration preserves the column,
its constraints and all existing values. A migration-owned trigger fills this
column only when a current Direct writer omits it. Active Direct grants use their
own authorization ID, and retired Direct grants copy the original claim only from
the same workspace, epoch, channel and exact stored identity. Explicit historical claims
keep their original value. Other missing claims still fail the NOT NULL constraint.
Fresh databases have no historical column and need no trigger. The migration also
adopts the helper installed by the earlier validation-cluster upgrade. An unexpected
column type, nullability or default aborts the observation transaction and preserves
the database for diagnosis. The control, Gateway sync and observation phases retain
their existing transaction boundaries, so retrying an interrupted command is safe.
Do not remove the retained column or helper while those records or recovery copies
remain in use. Restoring an old binary requires the pre-upgrade backup and the
[documented recovery procedure](management-pg-recovery.md).

Request projections advance in the same Direct Tier 1 commit transaction for
each committed record, including sparse sequences. A missing earlier observation
does not hide later committed facts or establish an exact loss count. Rebuilding
projections reads those same committed records. After content-only erasure,
late usage for a previously recorded attempt and request completion update the
retained billing and terminal projections in the commit transaction. Original
reports stay erased and the retry digest still binds the received bytes.
The retained attempt supplies the frozen quote. Full erasure and the session
barrier for previously unseen requests still suppress late projections.
Frozen settlement, current API-equivalent comparison and routing timelines
reuse existing arithmetic and reducers.
The comparison preserves the original quote and reported token counts.

| Query boundary | Current adapter coverage |
| --- | --- |
| Request list, request timeline and grouped sessions | Workspace/epoch/run scope, half-open time bounds, signed query-bound cursors and current visibility. |
| Safe facts, routing timeline and valuation | Committed typed projections; content deletion preserves numeric evidence and redacts assessment reasons. |
| Recorded value totals/day groups | Exact checked unsigned aggregates and retained daily archives; partial archive-day boundaries are disclosed. |
| Plan-quality samples and trust populations | Stage owner authorization uses its earliest root request; continuation evidence does not grant another run access. |
| API-equivalent value and trial cost | Frozen execution usage semantics, source-matched price comparison, persistent turn membership and immutable stage witnesses. |
| Content page, catalog and ancestry | Authenticated Tier 2 storage seams; catalog coordinates and transcript links must be supplied explicitly. Missing runtime input selection/anchor proof remains partial. |
| Text and live session search | Original UTF-8 byte offsets, cross-block overlap, Unicode folding, run/query scope and current deletion visibility. Only published catalog entries enter search; provider state and reasoning content kinds are excluded. |
| Status and maintenance | Committed usage status, retained bytes and bounded retention entry. |
| Default CLI V1 session list/detail and receipt | Persisted session headers, original frozen receipts and authentic message metadata; the body budget and deletion behavior retain the Local contract. |
| Retained analysis scopes and all six views | Captured physical membership and R proofs, one pinned numeric E, one captured current-price P, exact narrowing/page binding, current source/proof/visibility checks and original query deadline. |
| Recovery-only V1 value and local capacity mutation | Unavailable; these local-store flows are not shared PostgreSQL administration. |

The Tier 2 text seam stores complete UTF-8 text only. The management-only
[receiver core](../crates/management-storage/src/observation_query/tier2/README.md)
validates existing content/lifecycle/gap envelopes and consumes fresh T09-reviewed
identity plus PG-confirmed live-process bindings. Its native composition port
shares the management repository and explicitly registers an independent internal
Tier2 service on the existing authenticated listener. It does not infer message
roles/positions from execution facts. Original bundle/HMAC proof stays separate
from cursor keys and PG chunk-integrity checks. Text chunks, folded search
blocks and catalog metadata commit durably in PostgreSQL; text expires under its
original deadline and never borrows a retry's current time. Catalog metadata is
immutable on replay. Catalog readers that request semantic metadata can follow
one input anchor to the original User occurrence. The source and continuation
must share a workspace, conversation and original control epoch. The source
must remain authorized and within its original retention period. Missing or
conflicting evidence leaves the input unavailable.

The observation migration adds the Begin anchor to the existing Tier 2 capture
row and indexes retained User occurrences. Install the additive schema before
starting the candidate management reader and receiver. Earlier captures can
resolve a source when their retained Append metadata agrees on an exact anchor
in the same input fork. Historical records without that proof stay unavailable.

Tier 2 feedback accounts only a committed processed prefix. Measured declared
loss, missing sequence and an unavailable volatile tail remain distinct; the
coverage report labels its accounted-prefix denominator. Disabled body capture
does not persist content or become a synthetic loss declaration. Ciphertext,
opaque provider state and setup remain excluded by the existing capture policy.
Retained staged bodies, projections, gaps and feedback live in the same PG
backup; content-only erasure purges uncompleted staging in its original deletion
transaction. Sender/emptyDir lifecycle and public transport configuration retain
their separate owners.

Tier 2 receipt schema version 2 uses a coordinated Management upgrade and bounded
background compaction. The receiver retains original feedback and replay evidence
across conversion. The operations guide gives the migration order and database
queries for backlog and physical allocation. [PostgreSQL Tier 2 receipt storage](../crates/management-storage/src/observation_query/tier2/README.md#postgresql-tier-2-receipt-storage)

The scheduled worker checks for work before taking the exclusive deletion
fence. If writers hold the fence, the worker yields and retries. After 60 seconds
of continuous contention it queues a blocking pass to prevent starvation.
Explicit deletion still waits for the fence. The worker rechecks eligibility
inside the locked transaction before making changes.

Each maintenance pass retires up to 64 expired request details and processes
capture expiry for up to 64 requests in the current epoch. The recovery sweep
uses a separate detail budget and rotates capture cleanup across authorized
historical epochs. Full-detail expiry archives numeric contribution before erasure;
explicit deletion can remove those rollups even after the last request is gone.
Permanent request/content fences and session time barriers and retained report digests prevent old
usage/body retries from reviving erased data. The transaction commits with
`synchronous_commit=on`. Shared Gateway/Redis instance cleanup and compensation
remain separate orchestration responsibilities.

Real-server query tests are
`observation_query_postgres`, `observation_query_value_quality`,
`observation_query_legacy` and `observation_query_analysis`. These require
an exclusive fixture manifest and retained authentic Gateway usage input through
`HIROUTE_PG_FIXTURE_MANIFEST` and `HIROUTE_USAGE_CAPTURE`; ignored tests without
those inputs do not establish query acceptance. SQLite is an independent test
oracle only. PostgreSQL aggregates support the full checked `u64` domain; the
older SQLite `SUM` has an `i64` boundary, so numerical-domain equivalence must not
be inferred beyond the compared range. A task-branch result still requires final
integrated-candidate and management-process qualification before product handoff.

管理端观测查询公开实际提交的事实，不等待缺失的早期序号；稀疏数据不表示完整历史。
正文和目录通过认证后的 Tier 2 入口写入 PG；缺少输入边界证明时继续返回部分状态，
不创建本地正文缓存。保留期清理先归档金额，再删除明细。仅删除正文后，已有尝试的迟到用量按保留的冻结报价结算，请求终态也可更新，原始记录继续擦除。
完整删除和会话时间栅栏仍阻止迟到批次恢复已删事实或建立此前未见的旧请求。默认 CLI 的 session 列表、详情及 receipt 使用持久会话头、冻结 receipt 和真实消息元数据。
Tier 2 收据版本 2 需要协调升级同一数据库上的 Management 实例。后台分批压缩同时保留原始反馈和重放证据。
迁移次序、积压查询和磁盘统计见 [PostgreSQL Tier 2 收据操作说明](../crates/management-storage/src/observation_query/tier2/README.md#postgresql-tier-2-receipt-storage)。

启用语义元数据的目录读请求可用输入锚点单跳读取原始用户消息。来源必须属于同一工作区、会话及原控制代，并仍在授权和原保留期内。
升级时先安装管理端观测迁移。旧记录仅在同一输入分支仍保留一致的锚点证据时可恢复引用。
保留分析会话固定成员及 R/E/P，六类视图复用原观测计算。旧版金额恢复与本地容量修改仍返回不可用，
不能视为完整管理产品链路已验收；最终集成候选和真实管理进程仍需独立验收。


### Retained analysis and ordered native history

A retained analysis scope has a fixed one-hour lease. Creation resolves member
sessions and exact native proof versions R, then records the selected source
population under its source-row watermark. Followups narrow that population;
new traffic and new native edges do not regroup it. Source erasure, changed
attribution or withdrawal of a used proof invalidates it. The lower time bound
is clipped against the **scope expiry** retention boundary, so an old request
cannot naturally expire halfway through an otherwise live scope.

The first ready monetary read pins E to immutable numeric inputs. Later usage or
settlement creates a later version and cannot change the existing scope's cost.
Current-price comparison captures one P vector with its original evaluation time;
a later request cannot reprice it. A shared semantic price vector can extend its
storage lease for another scope. The limits remain 4096 prices per capture and
64 active vectors/16 MiB per workspace and epoch, with an explicit busy response.
Recorded values, currencies and valuation kinds retain their existing meaning;
missing components never become free amounts.

Numeric reconciliation uses a durable queue target and actual database processing
times. Waiting work has real selected-source counts; unobserved start/progress
times are zero, rather than the scope creation or enqueue time. Maintenance
reconciles at most 200 items, retires at most eight scope and eight eligible price
leases per namespace, and releases only superseded E intervals no live scope
needs. A bounded sweep also expires derived leases in up to eight old accounting
epochs. It preserves raw source evidence and the latest numeric version of each
live request. The management owner must schedule the bounded maintenance entry;
a process-local running flag is not a cluster-wide worker lease.

Newly committed execution/native deliveries record their processing order and
digest in the same durable transaction as projection and ACK. A source stream's
sequence proves that stream's order, not the historical order of other streams.
T94 journal rows and watermarks cannot reconstruct every cross-stream release
history. First installation preserves an unprojected native journal as unready
for analysis; it does not make an empty population look successful. Historical
repair requires a matching trusted checkpoint or authoritative release/lifecycle
log. Request IDs, surrogate stream IDs, timestamps and storage row order are not
substitutes. Reopen preserves the existing projections, receipts and deletion
cuts together; it does not replay the history in a new guessed order.

完整保留分析固定一小时租约；时间下限按租约到期时的保留边界裁剪。首次数值就绪时固定
E，当前价格只捕获一次 P；后来的用量、结算或价格变化不会改写旧会话。数字任务进展来自
真实队列目标和处理时点，未知时点明确为零。维护有界清理已过期租约与不再使用的数值版本，
并覆盖旧 accounting epoch 的过期派生租约，不删除唯一原始证据。历史多流用量缺少原始释放
次序时保持未就绪，不按时间戳、请求编号或物理行序猜测历史。

### Management observation configuration

The native `hirouted --role management` entry accepts the optional
`--management-observation-key-file /absolute/observation-cursor.key` only for the
management role. It requires the existing `--management-sync-config` deployment;
that configuration's `protection_key_file` authenticates the persisted T07
workspace. The query adapter resolves `control_epoch` from that same PG state and
shares the admitted repository pool with the usage receiver. It does not accept
a supplied epoch, a second DSN, a Gateway HMAC generation or an auto-generated key.

The cursor file is an independently mounted, nonzero **32-byte binary secret**,
with no newline or encoding wrapper. Every management query replica for one
workspace/epoch must receive the same bytes and retain them across restart.
Projected mount symlinks are resolved into one held regular file for the read.
Absent, short, long, zero-filled or nonregular mounts are refused. PG stores only
a domain-separated cursor-authority proof, not the key; a later different key for
the same workspace/epoch is refused before the query/control listeners start.
Restore the matching mount to resume service. This entry does not rotate a live
cursor identity or replace retained PG data to adopt an unexpected key.

The migration owner must install Tier 1 and `install_observation_query_schema`
before enabling this entry. Runtime never creates or patches tables. The native
handle owns one bounded retention/numeric-maintenance loop, with error backoff;
shutdown stops and joins it before releasing the repository runtime. Each pass
keeps the existing 64-request/64-body and 200-numeric-item limits. Requests do not
wait for a whole maintenance sweep. Separate management processes retain separate
local ownership/runtime directories and the existing mutation-writer contract.

管理端使用独立挂载的非零 32 字节二进制游标密钥；同工作区、同 epoch 的副本与重启须
使用同键。epoch 来自 T07 的 PG 持久状态，保护根来自原 SyncConfig 配置；不复用
Gateway HMAC，也不允许手填 epoch。PG 只保存分域校验凭据，错误密钥或挂载在监听
启动前拒绝；恢复正确挂载后可重开，不清空或重建数据来适配错误密钥。迁移身份预装
schema，运行身份只做查询和有界后台保留清理。定时维护先检查是否有待处理工作，
遇到上报写入占用删除围栏时先让步，持续争用满 60 秒后排队执行。显式删除仍等待围栏。
退出时先停止维护，再释放数据库运行时。


## Gateway instance registry

A Gateway first appears after a successful SyncConfig transaction. The
[Gateway cluster page](web-console.md#gateway-cluster) reads the active bundle
and up to 100 recent, non-superseded sessions in a single workspace-scoped
query. It compares control epoch, revision and digest. Only the latest rejection
reported for the current target takes precedence over confirmation. The 60-second
contact indicator is independent of configuration state and uses the database clock.

T09 authenticates the caller. The production `PgGatewaySnapshots::sync_reply`
explicitly opens READ COMMITTED, takes the existing workspace row lock, then applies
the instance fence before reading and
writing session progress. It uses returned PG server milliseconds only for
`last_contact_at_ms`; manifest/material validity retains the existing service clock. A new UID under the same
namespace and Pod name, or a new process within the current UID, retires the previous
session. Keep retired identity rows as durable fences. A failed sync rolls back the
replacement along with T07's other changes. All sync writers must use this hook.
T07 still validates offers/digests, recovery transitions, issued deletion prefixes
and sticky reset completion before committing. Its accepted confirmation, retirement
fence, contact time and deletion progress share the same transaction. Superseded
rows remain present; retirement alone is not evidence that a deletion obligation
was completed or that a process was destroyed.
The list requires SELECT on `gateway_sync_workspaces`, `gateway_sync_sessions`
and `gateway_bundle_versions`. It needs no Kubernetes Pod permissions.

The [snapshot session tests](../crates/management-storage/tests/snapshot/instance_registry.rs)
exercise session retirement, replacement rollback, confirmation and rejection against PostgreSQL.

### Gateway 实例查询

管理端按工作区查询最近联系的 100 个未被替代的实例。实例首次成功同步后出现。
目标版本、确认版本和拒绝版本按控制代次、修订号和摘要比较。超过 60 秒没有同步的
实例标记为联系超时，保留最后确认的配置。同名新 Pod 或同 UID
的新进程从未确认状态开始；已替换的 UID 或进程不能刷新联系时间。围栏和 T07 的
会话写入在真实 `sync_reply` 的同一个 READ COMMITTED 工作区事务提交；联系时间
仅取 PG 服务端毫秒，清单和凭据的有效期仍使用原服务时钟。保留已退役身份记录
以隔离迟到请求；退役不表示删除义务已完成或进程已销毁。原已下发前缀和 sticky
reset 清理校验继续约束删除 ACK，失败时一起回滚。查询只读 PG。


## Gateway join credentials

Before starting the new Management listener, drain older writers, back up
PostgreSQL and run `bootstrap-gateway-sync` (also included in
`bootstrap-observation`) using the migration identity. Use matching Console and
Management versions. The listener rejects the old limited grant schema.

For the layout at `228c54025`, the migration locks the grants table and samples
one PostgreSQL timestamp. It marks already expired and exhausted grants disabled,
preserves manual revocations and removes the three obsolete limit columns in the
same transaction. A partial legacy layout is rejected. Existing enabled
credentials retain their IDs and hashes and can register new nodes without a
deadline or cumulative limit. Existing node identities and certificate renewal
are independent of registration grant status. Repeating the migration does
not reset grant state. Restore an old binary with its matching pre-upgrade
backup only after reconciling subsequent revocations.
