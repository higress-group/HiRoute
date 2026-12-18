# Management Gateway SyncConfig

The management-only `hirouted` can serve the existing T05 SyncConfig protocol
through T09 TLS and TokenReview. Gateway retains no PostgreSQL configuration or
driver dependency. Existing management calls omit this listener; `--role all`
and standalone Gateway file calls keep their existing entry points.

Gateway accepts up to 64 MiB of protobuf data per `GatewayControl` response.
For `SyncConfig`, this includes the full bundle and all other response fields.
Before advancing the active bundle, Management measures the protobuf target
version and full bundle including their field framing. It reserves 4 KiB for
lease renewal, deletion cursors, barriers and recovery metadata. A candidate
over this budget leaves the active bundle unchanged. This does not renew a
stale snapshot or bypass dependency checks.

Management checks the final Full or Unchanged response before committing the
session watermark. If necessary it sends a shorter contiguous deletion page
with `has_more` and advances the cursor only through the offered prefix.
If even one required barrier or the reset/recovery envelope cannot fit, the
transaction rolls back. Both size failures return `RESOURCE_EXHAUSTED` and
log `snapshot.sync.response_too_large` with the publish or reply stage.

When the gRPC message header declares a larger size, Gateway returns
`OUT_OF_RANGE` from the client call before allocating a buffer for that payload.

For Kubernetes startup commands, see the [cluster deployment guide](enterprise-kubernetes.zh-CN.md).
The [fresh-deployment acceptance reference](enterprise-deployment-acceptance.md)
connects schema bootstrap, normal source/price/Plan authoring, employee issuance,
trusted WAL registration and two-Gateway accounting. Fixture preparation is not
a deployer command.

[全新部署验收参考](enterprise-deployment-acceptance.md)将空库、正常作者入口、员工授权、
可信WAL登记和双Gateway账务串联；测试写库不作为生产部署入口。

## Deployment inputs

First use the migration identity to run the additive bootstrap:

```sh
hiroute-management-db --config /absolute/migrate.json bootstrap-gateway-sync --runtime-role hiroute_runtime
```

The runtime identity cannot create or repair the schema. Retained partial or unknown
layouts fail closed. The management deployment supplies one persistent, externally
protected, nonzero 32-byte `protection_key_file`. Losing or changing that root does
not initialize over retained ciphertext. Provider material and immutable protobuf
bundles are encrypted in PG; their exact reference/generation and workspace are
bound into authenticated encryption. No configuration snapshot is restored from WAL.

Add `--management-sync-config /absolute/sync.json` to the existing
`hirouted --role management --management-config /absolute/runtime.json --workspace WORKSPACE`
command, retaining its required storage/runtime roots and console assets. The strict
JSON object requires every field below; all filesystem paths must be absolute:

| Field | Type / authority |
| --- | --- |
| `listen` | Explicit management RPC socket address |
| `protection_key_file` | Mounted 32-byte protected root |
| `tls_directory` | T09 projected server certificate/private-key directory |
| `tls_reload_interval_ms` | Positive certificate polling interval |
| `kube_api_server` | Explicit HTTPS Kubernetes API origin |
| `kube_ca_file`, `kube_bearer_token_file` | Mounted cluster CA and management SA token |
| `gateway_namespace`, `gateway_service_account` | One allowed Gateway workload scope |
| `token_review_timeout_ms`, `token_review_concurrency` | Positive review deadline/capacity |
| `policy.manifest_ttl_ms` | Positive complete-snapshot TTL |
| `policy.credential_ttl_ms`, `policy.hmac_ttl_ms` | Positive material lease durations |
| `policy.refresh_ahead_ms` | Less than both material durations |
| `policy.issuance_skew_ms` | At most both material durations |
| `policy.deletion_page_size` | Positive deletion page capacity |

The platform certificate service owns issuance and renewal of management RPC
certificates and keeps the CA signing key. Mount its serving certificate chain
and matching private key into `tls_directory` as `tls.crt` and `tls.key`.
Management reloads the projected pair. Gateways verify the management service
name and certificate chain using the platform-provided CA bundle.

管理 RPC 的 TLS 证书由平台的专用证书服务签发和续期，CA 签名私钥由该服务保管。
部署时将服务端证书链和配套私钥挂载到 `tls_directory`，由 HiRoute 管理端热加载；
Gateway 使用平台提供的 CA 信任包校验服务名和证书链。

These values have no implicit production defaults. T65 owns deployment calibration.
With `usage_authority_file` configured, `ManagementHandle::start_gateway_sync`
composes the frozen SyncConfig/ReportUsageBatch service and a separate optional
internal `hiroute.loss.v1.GatewayLossReport` service with the same
reviewed workload identity. The file supplies the original producer/PVC
bindings for the active accounting epoch. Omitting the file selects SyncConfig
alone. Each receiving path confirms its own durable PG transaction. See the
[management receiver contract](../crates/management-rpc/README.md#reportlossevidence-receiver).

## Optional Key budget reads

To read enterprise balances through the existing `hiroute compute budgets get`,
add a separate `budget_redis` object to this same `--management-sync-config` file:

```json
{
  "budget_redis": {
    "url": "rediss://redis.gateway.svc:6379/0",
    "username": "hiroute-budget-reader",
    "password_file": "/run/hiroute/budget-reader/password",
    "ca_file": "/run/hiroute/budget-reader/ca.pem",
    "prefix": "hiroute:",
    "connection_timeout_ms": 2000,
    "operation_timeout_ms": 200,
    "max_in_flight": 4
  }
}
```

This fragment extends the required deployment object above. All eight fields are
explicit; secret paths are absolute and timeouts/concurrency must be positive.
Use TLS and a distinct Redis ACL identity. Its `url`, including database, and
`prefix` must exactly match the issuer grant's `redis_target`/`redis_prefix` and
the provisioner's `redis.endpoint`/`redis.prefix`. The reader does not discover
another endpoint or fall back to a Gateway, provisioner or deletion credential.

Allow only `HELLO`, `SELECT`, `CLIENT SETINFO`, `HMGET`, `PTTL` and `TIME`, with
key access restricted to the provisioned quota key family (`<prefix>quota:*`).
The reader needs no `EVALSHA`, `SCRIPT LOAD`, write commands or monitoring `PING`.
Mount its credentials only into management. It never creates missing accounts,
renews periods, releases reservations or writes Redis.

Install the financial companion first, then rerun the actual production command
`bootstrap-gateway-sync --runtime-role hiroute_runtime` with the migration config
to grant the runtime only its required companion columns. See the
[PG provisioning and read boundary](management-postgres.md#read-enterprise-key-balances).
Omitting `budget_redis` preserves startup and existing SyncConfig behavior, but a
query selecting configured budgets returns `Unavailable`. Missing, expired,
incorrectly bound or unreconciled current ledgers and unverifiable historical
spending also return `Unavailable`; no synthetic zero balance is returned.

企业额度查询在同一 `--management-sync-config` 文件中可选配置 `budget_redis`，
八个字段均须显式提供，使用绝对 Secret 路径、TLS、正数超时及并发上限。地址（含库号）
与 prefix 必须和签发授权、provision 配置完全一致。独立 ACL 仅允许上述连接及只读命令，
键范围限制到 `<prefix>quota:*`，不能复用 Gateway、provisioner 或删除凭据。安装
companion 后重跑带显式 `--runtime-role` 的正式 `bootstrap-gateway-sync` 命令授予最少列。
省略配置不影响原 SyncConfig 启动；选中预算后无法核验真实余额或完整历史时返回
`Unavailable`，不返回推测的零余额。

## Discover the epoch and register WAL ownership

After bootstrap, start the management process with its SyncConfig deployment and
omit `usage_authority_file` for the first startup. SyncConfig initializes the
durable workspace generation. Query it using the management runtime PG config
on the management host:

```sh
hiroute-management-db --config /absolute/runtime.json gateway-epoch --workspace WORKSPACE
```

The output is `{"workspace_id":"WORKSPACE","control_epoch":"COMMITTED_EPOCH","recovery_ready":true}`.
This command uses a read-only transaction and rejects a migration/owner identity.
It requires the normal runtime role's schema access and SELECT access to
`gateway_sync_meta`, `gateway_sync_workspaces` and `gateway_control_epochs`. It does not need the
snapshot protection key. A workspace with no initialized epoch returns
`{"workspace_id":"WORKSPACE","control_epoch":null,"recovery_ready":false}`
and creates nothing. Missing schema, permission or connection failures exit
nonzero with the existing closed error codes. A committed epoch whose
`recovery_ready` is false remains fenced until the recovery owner completes its
normal recovery procedure.

Start each Gateway with its actual dedicated `--wal-directory`. It durably writes
`producer-<sha256>.json` before recording facts. A trusted operator reads the
`identities` from these registration records on that exact mounted volume and
independently verifies the immutable PVC UID and current Pod identity through the
deployment controller/Kubernetes API. Producer coordinates describe WAL origin.
The management holder identity comes from the trusted deployment view. Review of
a Gateway token alone does not establish a PVC assignment.

Install a management-owned file at an absolute path. The following object shows
one volume and the three producer streams. Replace every example coordinate with
the verified current epoch, actual volume, holder and exact producer coordinates:

```json
{
  "schema": "hiroute.management-wal-registrations/v1",
  "workspace_id": "WORKSPACE",
  "control_epoch": "COMMITTED_EPOCH",
  "mounts": [{
    "volume": {"workspace_id":"WORKSPACE","control_epoch":"COMMITTED_EPOCH","claim_uid":"PVC_UID"},
    "holder": {"namespace":"gateway-system","service_account":"gateway","pod_name":"gateway-0","pod_uid":"POD_UID"}
  }],
  "producers": [
    {"volume":{"workspace_id":"WORKSPACE","control_epoch":"COMMITTED_EPOCH","claim_uid":"PVC_UID"},"producer":{"producer_epoch":"EXECUTION_EPOCH","stream":"execution_fact","producer_id":"EXECUTION_PRODUCER","stream_id":"EXECUTION_STREAM"}},
    {"volume":{"workspace_id":"WORKSPACE","control_epoch":"COMMITTED_EPOCH","claim_uid":"PVC_UID"},"producer":{"producer_epoch":"RELATION_EPOCH","stream":"run_relation","producer_id":"RELATION_PRODUCER","stream_id":"RELATION_STREAM"}},
    {"volume":{"workspace_id":"WORKSPACE","control_epoch":"COMMITTED_EPOCH","claim_uid":"PVC_UID"},"producer":{"producer_epoch":"NATIVE_EPOCH","stream":"native_continuation","producer_id":"NATIVE_PRODUCER","stream_id":"NATIVE_STREAM"}}
  ]
}
```

For two Gateways, assign their actual PVCs and Pod UIDs separately. Keep
`usage_authority_file` writable only by the trusted deployment owner and projected
read-only into management. The v1 file is read at listener startup. Kubernetes
installations can enable revisioned v2 refresh and run a registrar under their
existing deployment identity. The registrar verifies the current StatefulSet Pod,
container process, attached PVC UID, committed epoch and content-addressed
producer file before a compare-and-swap update. A different Pod UID additionally
requires scoped evidence from the storage and deployment owners. See the
[enablement, takeover and recovery runbook](enterprise-wal-registration.zh-CN.md#4-启用自动登记与热刷新).

A v2 snapshot retains v1 registrations as its `registrations` member. It adds
a positive `revision`, one `sessions` entry of `claim_uid` and `process_epoch`
per volume, and a `revoked_producers` array keyed by `stream` and
`producer_epoch`. An explicit null process epoch retires a claim. Original
producer bindings and revocations are retained across revisions. A management
receiver checkpoints the accepted revision on its private state PVC and switches
the usage and loss authority atomically after admitted commits drain. An unreadable,
invalid, stale or contradictory projection fences those receivers. For v2, each
commit also requires a freshly reviewed workload and the exact active, confirmed
PG session in the current accounting epoch. Pending reports keep their original
coordinates while the current authorized process replays them. Accounting epoch
changes follow [management epoch recovery](management-pg-recovery.md#promote-a-restored-management-epoch).

首次部署先用 Sync-only 管理进程建立持久 epoch，再以 runtime 身份执行
`gateway-epoch --workspace WORKSPACE` 查询。命令使用只读事务，未初始化返回
`control_epoch: null`、`recovery_ready: false`，不会创建工作区或解除恢复围栏。
查询结果中的 epoch 来自 PG 已提交工作区，PG 连接资料仅留在管理端。

运维方从独占 WAL 卷读取原始注册，通过受信部署视图核实 PVC UID、当前 Pod/SA
及进程会话。v1 启动时读取。启用 v2 后，现有部署身份可自动追加同 Pod 重启的三流
坐标并保留历史；Pod UID 变化仍需要部署及存储所有者提供接管证据。管理端保存
已接受版本，通过共享提交围栏原子切换 usage/loss 授权；无效、回退或缺失投影拒绝
接收。v2 的每次提交都绑定 TokenReview 核验的 Pod、该卷授权的进程及 PG 已确认
的当前会话。操作步骤见 [WAL 登记指南](enterprise-wal-registration.zh-CN.md#4-启用自动登记与热刷新)。

## Publication and failure behavior

The existing management Plan writer commits publication authority to T93 PG
prepare/active/LKG, after terminal operation success. A pending finalization fences
both new writers and SyncConfig. Process-local preparation is recoverable from the
immutable operation journal; a failed preterminal attempt does not consume a PG
publication revision. Old experimental publication files are preserved as evidence
and never read as current authority.

The assembler captures only referenced source metadata, original stable bindings,
prices, explicit native routes and credential generations. It reuses the production
compiler, source price index, T05 codecs and in-memory Gateway validator. Missing
source/route/material, stale transport, wrong lineage, inconsistent fingerprint or
incompatible header mappings refuse the new bundle. A source revision caused only
by credentials does not rewrite an already published execution model identity.
Key-budget periods must be explicitly provisioned by the management ledger owner;
policy amounts never initialize or reset balances. A provisioned period stays in
the snapshot after expiry with its original deadline and Key bindings. Expiry
blocks new reservations and sends for those Keys. Other Keys can continue to
serve, and previously sent attempts can settle against their original period.

Each publication CAS binds all components to one bundle revision. SyncConfig reads
fresh committed PG authority even for Unchanged. PG failure cannot renew TTL.
The same `sync_reply` READ COMMITTED transaction takes the workspace row lock,
fences replaced identities and delayed confirmations, and commits the accepted
confirmation, deletion progress and PG-selected `last_contact_at_ms` together. A
subsequent sync validation failure rolls back retirement and contact as well.
Manifest/material lease calculations retain their existing service clock. Retired
session rows remain available for delayed-request fences and deletion obligations;
retirement does not prove a process has been destroyed.

When a workspace has an active control writer or awaits finalization, SyncConfig
can retry the complete check up to five times within the same RPC. Retry delays
total at most 2.5 seconds. No retry starts after the three-second scheduling
window. Each attempt reads PostgreSQL again. A successful retry logs
`outcome=writer_recovered`. A persistent writer still returns `Unavailable`
without renewing the lease. Database failures and conflicts do not enter this retry path.

When two workers publish the same new configuration or refresh the same leases,
the worker that loses the CAS can read the committed successor once. It adopts that successor
only if the control epoch, inputs and payload apart from lease timestamps still
agree and the credential and HMAC leases are live and satisfy the refresh check. The normal
SyncConfig transaction then selects the response and renewal. During triage,
look for `stage=publish outcome=publication_reused` on publication or
`stage=publish outcome=refresh_reused` on lease refresh. The static `stage`, `code` and
`reason` fields in management logs distinguish changes to publication inputs, competing
revisions or payloads, deletion cursors, identity and recovery failures.
Gateway RPCs retain their existing status codes and generic messages.

A new process always receives Full, including when its Pod UID and WAL volume match
the previous process. Deletion pages are ordered within control_epoch; ACKs cannot
advance beyond an offered prefix, old epochs cannot clear new state, and an old or
unproven cursor requires a complete mirror reset. Rejected versions retain bounded
reason/version evidence, without copying credential bytes into diagnostics.

`PgGatewaySnapshots::rotate_hmac` persists a new random epoch under a CAS and retains
the explicitly bounded previous-read generation. It refuses another rotation while
that previous-read window is active. Process restarts preserve epoch and key bytes.
Trusted provider input uses the same store's `credential_fingerprint` before writing
source metadata and `put_credential` for the exact protected generation. This port
does not claim that enterprise administrator credential-input UI is implemented.

## 验收与证据边界

管理端的完整快照从 PG 已提交 active 发布头和配套依赖生成，复用现有 Plan 编译、
价格计算与 Gateway 内存安装器。`--management-sync-config` 显式开启 TLS + TokenReview
监听；省略时沿用旧管理端入口。所有 TTL、提前刷新和并发参数由部署方明确提供，
没有暗含的生产默认值。外部保护根固定为非零 32 字节；换根不能覆盖旧密文。

真实 `sync_reply` 在同一个 READ COMMITTED 工作区事务中完成替换围栏、确认、
删除进度和 PG 服务端联系时间；后续同步校验失败时整体回滚。清单／凭据租约
仍使用原服务时钟。已退役会话继续保留供迟到请求围栏和删除义务使用，不能把
退役视为已销毁证明。

工作区有写操作或尚未完成最终确认时，SyncConfig 可在同一次 RPC 内重新检查，最多重试五次。
计划等待时间合计不超过 2.5 秒，三秒后不再安排重试。每次都重新读取 PostgreSQL。
重试成功时记录 `outcome=writer_recovered`。持续占用仍返回 `Unavailable`，不会续租。
数据库故障和版本冲突不触发此重试。

两个请求并发发布同一配置或刷新同一租约时，未能提交的管理端进程最多从 PostgreSQL 重读一次已提交的直接后继版本。
仅当控制 epoch、依赖及去除租约时间的载荷一致，凭据和 HMAC 租约仍有效且无需再次刷新时，才采用该后继。
SyncConfig 仍由原事务选择响应和续租。首次或变更发布复用成功时，管理端记录
`stage=publish outcome=publication_reused`，租约刷新复用成功时记录
`stage=publish outcome=refresh_reused`。可按静态 `stage`、`code`、`reason` 区分发布输入变化、
版本或载荷冲突、删除游标、身份和恢复围栏。RPC 保持现有状态码和通用消息。

新进程必须先取得完整有效快照，即使 Pod UID、WAL 卷不变。PG 断连、依赖缺失、
凭据撤销或传输语义不一致均不能生成新可用清单。删除游标按 control_epoch 单调分页，
只接受已下发且完成本地清理的 ACK；过旧或无法证明的游标返回整镜像重置。
预算这里只发布真实账本已经供应的周期、代次和定义引用，不用配置金额充值或重置。

真实 PG 仓储向量位于 `crates/management-storage/tests/snapshot.rs`，真实管理进程
V1/V2 组装向量位于 `crates/daemon/src/management/sync_tests.rs`。用例需要显式独占
`HIROUTE_PG_FIXTURE_MANIFEST`，执行遵循项目验证脚本与提交绑定。内部适配断言不替代
T10/T15 凭据经 TLS 同步、真实上游和账务对账；T09 的受控 TokenReview 不替代真实集群
身份、证书/PVC 接管及 Higress xDS 验收。Sync-only 启动不伪造上报持久 ACK。

Session erasure and optional management `deletion_redis` use the [single PG transaction and independent cleanup phases](management-session-deletion.md). A replica timeout is not a clear ACK.

会话删除与可选管理 `deletion_redis` 配置见[删除补偿指南](management-session-deletion.md)；副本超时不等于已清理。

The internal loss route is present only when `usage_authority_file` supplies the
real trusted receiver. Sync-only and existing `start_rpc`/`serve` calls preserve
T05's two methods and leave the additional service unregistered. Loss evidence
uses the same TLS/token review and durable recovery admission as the ordinary
receiver; its response contains only evidence scope/batch identity and never a
usage watermark. Gateway loss retries do not reclaim ordinary WAL segments.

损失证据通过同一 TLS listener 的独立内部服务上报，不修改冻结 T05 的两个 RPC。
仅在管理侧配置可信 WAL 归属并装配真实接收器时注册；原 Sync-only／serve／start_rpc
入口保持旧服务。证据事务复用当前控制代及恢复进程准入围栏，回执不授予计费水位
或普通 WAL 回收权限。Gateway 仍复用原投射 CA／Token 和共享连接，不复制认证栈。

## Optional Tier 2 telemetry

GatewayControl still exposes exactly `SyncConfig` and `ReportUsageBatch`.
Optional content/lifecycle delivery uses the independent internal
`hiroute.tier2.v1.GatewayTier2` service on that same TLS port. Its projected token,
Service DNS/CA rotation, fresh Pod-bound TokenReview, inbound deadline and process
shutdown are shared with the existing listener. No second plaintext port or
administrator/employee permission flow is introduced.

To enable it, add an explicit `tier2` object to the management sync deployment:

```json
{
  "authority_file": "/run/hiroute/tier2-authority.json",
  "capture_content": false,
  "max_batch_records": 128,
  "max_batch_bytes": 4194304,
  "max_in_flight": 4,
  "timeout_ms": 5000
}
```

These sample limits are deployment inputs, not calibrated production defaults.
Gateway reduces its per-lane batch size when Management rejects a record or
byte budget, down to one record for older deployments with smaller limits.
The byte budget must still accommodate an individual record.
Omit the object to leave the Tier 2 service unregistered. The authority file is
operator-owned, never writable by a Gateway. For process-generated streams use:

```json
{
  "schema": "hiroute.management-tier2-registrations/v2",
  "workspace_id": "personal/default",
  "control_epoch": "the-current-management-epoch",
  "holders": [{
    "authorization_id": "gateway-0-start-001",
    "claim_uid": "the-registered-wal-pvc-uid",
    "holder": {
      "namespace": "hiroute",
      "service_account": "gateway",
      "pod_name": "gateway-0",
      "pod_uid": "the-current-pod-uid"
    },
    "channels": ["lifecycle"]
  }],
  "producers": [],
  "revoked_authorization_ids": []
}
```

The holder and claim must match the already configured `usage_authority_file`.
Both receivers consume one parsed operator snapshot, so an atomic file replacement
cannot split their mount view. The first announcement fixes each permitted channel
to the current live T12 process and exact stream in the same PG transaction.
A process restart or replacement does not inherit this binding. Stop/fence old
writers, list the prior ID in `revoked_authorization_ids`, remove its active grant
and supply a distinct ID for the new holder/process. Restart management with the
updated operator configuration. Revoked IDs cannot be restored, old replicas
cannot use them, and omission alone does not revoke another replica's policy.
PG backups include grants, bindings and revocations with content/checkpoints.

The existing exact-tuple mode remains available with
`hiroute.management-tier2-registrations/v1` and `producers` entries containing
`channel`, `producer_id`, `producer_epoch`, `stream_id` and `holder`. It creates no
dynamic grant. V2 may also carry these exact assignments. Keep all replicas on
the intended static policy when withdrawing exact assignments.

Gateway enables the production sender only with explicit
`--tier2-content-directory /run/hiroute-content --tier2-timeout-ms 5000`, alongside
its existing authenticated control-plane and WAL flags. Use an exclusive 512 MiB
emptyDir separate from Tier 1 WAL and Replay. Lifecycle is enabled; permitted
conversation capture additionally requires `--tier2-capture-content` and a
management grant containing `conversation_content` with `capture_content: true`.
A lifecycle-only sender announces only lifecycle. The terminal Tier 1 execution fact records the content-capture policy pinned for the request. Receivers accept older facts that omit it. Disabling content does not
persist bodies or fabricate capture loss. Retries retain original bytes, stream
IDs and BundleVersion; historical HMAC checks and deletion barriers are unchanged.
An unavailable volatile tail stays unknown without an invented loss count.

会话正文状态取决于请求发生时的采集策略和留存证据。旧请求缺少证据时显示「采集状态未知」；后续启停采集不会改写它的历史状态。

可选 Tier 2 仍默认关闭。管理端显式配置 `tier2`，Gateway 显式配置独占 Content
目录和超时后，才在原 TLS／TokenReview 通道上装配独立内部服务；T05 两个 RPC
保持不变，也不改变管理员登录或员工权限。

V2 授权文件由管理方控制，只允许已有可信 WAL PVC 的精确 holder 和指定 channel。
首次通告与当前 T12 进程会话检查在同一 PG 事务中绑定临时 stream，不能通过通告
自授权限或跨 Pod／进程／控制代接管。进程重启后需明确撤销旧授权 ID，再配置新 ID；
省略旧项不等于全副本撤销。原 V1 精确 tuple 模式继续可用，不获得动态注册能力。

仅配置发送目录时只上报 lifecycle；正文还需 Gateway 的 `--tier2-capture-content`、
管理端 `capture_content: true` 和对应 channel 授权。Content 使用与 WAL／Replay
分离的 512 MiB emptyDir。正文禁用、原始 bundle／历史 HMAC、删除围栏、未知尾部
和账务边界保持原语义；上报失败不会转入计费 WAL，也不生成丢失条数或计费水位。

## Managed content capture policy

Run the same migration-role `bootstrap-gateway-sync` before upgrading management
against an existing SyncConfig database. It adds workspace policy columns with
capture off at revision zero. The authenticated management surface is responsible
for authorizing reads and writes before calling the workspace-bound repository.

A successful policy change advances both the policy revision and the material
revision in one transaction. The next successful SyncConfig cycle offers a new
validated full bundle. Only explicit true in field 12 authorizes managed capture.
When capture is off, management leaves the field unset for legacy manifest
compatibility. SyncConfig requires live PostgreSQL evidence to renew validity.
Any previously installed permission is bounded by Gateway snapshot validity.

An enablement is bound to its control epoch. Recovery to a new epoch and
initialization from a logical import start with capture off. When restoring an
older backup, complete checkpoint verification and the recovery transition
before applying the additive schema migration and restarting management.

管理端升级前，用迁移身份重新执行 `bootstrap-gateway-sync`。每个工作区默认关闭采集，
修订号为零。变更策略时，策略修订与快照材料修订在同一事务中递增，下一次成功同步将下发
完整快照。仅字段 12 显式为 true 时授权托管采集。PostgreSQL 不可用时，同步不能延长
快照有效期。恢复切换到新的控制纪元后，采集默认关闭。
