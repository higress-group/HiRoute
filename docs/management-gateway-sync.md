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
authenticated workload identity and two-Gateway accounting. Fixture preparation is not
a deployer command.

[全新部署验收参考](enterprise-deployment-acceptance.md)将空库、正常作者入口、员工授权、
工作负载身份验证和双 Gateway 账务串联；测试写库不作为生产部署入口。

Management caches only successful, fully validated TokenReview identities. Each
entry is keyed by a length-framed SHA-256 digest of the opaque token, audience,
allowed namespace/ServiceAccount, bound `workspace_id`, `binding_generation`, and
declared Pod namespace, account, name and UID. Process epochs remain inputs to
the PG admission fences. A cache hit still requires the RPC deadline to be live.
Failures are never cached.

In multi-workspace deployments, Management resolves `(namespace, service_account)`
against PostgreSQL (`enterprise_workspaces` and `enterprise_workspace_workloads`,
with the startup `workspace` and default `(gateway_namespace, gateway_service_account)`
backfilled automatically). Each active `(namespace, service_account)` maps to at
most one `active` workspace. Unbinding, rebinding, or archiving increments
`binding_generation` and invalidates the local workload binding cache; because
`binding_generation` is encoded into both TokenReview `CacheKey` and Tier 2
`DirectGrantKey`, revocation takes effect immediately even when positive caching
is enabled. `SyncConfig`, `ReportUsageBatch`, `Tier2`, and `UpstreamWireCapture`
each enforce that caller requests and usage records match the bound `workspace_id`
and refuse `archived` workspaces. Background observation retention, shared
deletion, and retired quota cleanup iterate across all `active` workspaces with
per-workspace error isolation.
The fixed lifetime starts when the review begins and never slides on use;
unverified JWT claims, including `exp`, do not participate.

With the positive cache enabled, RPCs reaching the same Management authentication
boundary can join an in-flight review for the exact same cache key. Only the
caller performing the review holds a permit. Waiters keep their own deadlines
and recheck the positive cache before dispatch. A rejected review or API error
is shared only with its current waiters. Cancelling a waiter leaves the review
running. If the reviewing caller disconnects or times out, a remaining caller
can start a fresh review. No background request outlives its owner.

Each RPC still performs its own business admission. This coordination is
process-local and never combines different tokens or Pod UIDs. With
`positive_ttl_ms=0`, concurrent calls also require separate reviews.

开启正向缓存后，同一管理进程中使用相同令牌、受众、服务账号和 Pod 身份的并发请求
可以共用正在执行的 TokenReview。各请求独立计时，等待者不占用复核并发名额。
复核失败仅通知本次等待者，后续请求重新复核。发起复核的请求超时或取消后，
仍在等待的请求可以接手。关闭正向缓存时，每个请求仍单独复核。

With defaults, a previously verified token or bound Pod revoked in Kubernetes
may remain usable for at most five seconds from its last review's start. Set
`token_review_cache.positive_ttl_ms=0` when deployment policy requires a fresh
API review for every call. Cached entries have a bounded count and identity byte
size. Fresh reviews retain the existing concurrency and deadline bounds.

The management caller's own projected bearer is cached in zeroizing memory for
at most one second by default. The next expired read reopens the projected path,
so atomic token-file replacement is observed. Failed reads discard the old
value; HTTP 401/403 clears it before the next review. These are local caches and
are empty after Management restarts. They provide no configuration lease renewal
when PostgreSQL is unavailable.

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
bound into authenticated encryption. Gateway configuration snapshots remain memory-only.

### Lease-only storage and rollout

Management stores a full encrypted manifest when configuration, material, or
any non-lease field changes. For a lease-only refresh, it reconstructs the
candidate from the previous full payload and compares the entire manifest,
including upstream capture limits. When smaller, the encrypted version row
contains a versioned lease record referencing that full payload directly.
Reading a version needs at most one additional payload lookup in the same
workspace and control epoch. A missing, corrupt or mismatched base fails closed.
SyncConfig and historical Tier 2 use the same reconstruction and integrity checks.

Each version keeps its own digest, permissions, credential deadlines and material
references. Existing full rows remain readable and unchanged. The optimization
reduces repeated payload bytes. Version metadata and references still grow, and
capture retention does not authorize deleting bundle history. Include all rows
in backups. Gateway still receives full bundles or unchanged confirmations over
the existing protocol.

Upgrade Gateway readers before Management so shared decision sources can use
the configured order of enabled Keys. Use matching Management binaries for
serving, maintenance and recovery. Earlier preview binaries cannot read compact
lease records. Prepare and verify a backup before upgrading. After the first
compact write, rolling back the Management image alone is unsafe.

### Management listener configuration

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
| `gateway_namespace`, `gateway_service_account` | Default Gateway workload scope auto-registered for the startup workspace |
| `test_gateway_origins` | Optional map of `{workspace_id: origin}` used by Console online Gateway route tests |
| `token_review_timeout_ms`, `token_review_concurrency` | Positive review deadline/capacity |
| `token_review_cache.positive_ttl_ms` | API-verified positive identity lifetime, 0–60000 ms, default 15000; zero disables decision reuse |
| `token_review_cache.capacity` | Positive identity entries, 1–65536, default 1024 |
| `token_review_cache.bearer_refresh_ms` | Management projected-token read interval, 0–60000 ms, default 30000; zero reopens for every review |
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

Lease and capacity values are explicit deployment inputs. The management listener
always includes the Direct ReportUsageBatch receiver alongside SyncConfig.
Authenticated workload identity and the confirmed live process in PostgreSQL
supply admission; no operator-owned producer or volume registration is required.
Each accepted usage batch is acknowledged only after its PG transaction commits.
See the [management receiver contract](../crates/management-rpc/README.md).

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

Balance reads use `HELLO`, `SELECT`, `CLIENT SETINFO`, `HMGET`, `PTTL` and `TIME`, with
key access restricted to the provisioned quota key family (`<prefix>quota:*`).
The reader needs no `EVALSHA`, `SCRIPT LOAD`, write commands or monitoring `PING`.
Mount its credentials only into Management. Balance queries never write Redis.
When configured, this same connection is also used by the
[retired reservation timer](management-postgres.md#prune-retired-key-reservations).
The timer cannot delete records under a read-only ACL. A denied sweep is
reported and retried without altering the ACL or the balance query contract.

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
与 prefix 必须和签发授权、provision 配置完全一致。余额查询仅需上述连接及只读命令，
键范围限制到 `<prefix>quota:*`，不能复用 Gateway、provisioner 或删除凭据。安装
companion 后重跑带显式 `--runtime-role` 的正式 `bootstrap-gateway-sync` 命令授予最少列。
内置额度清理复用此连接，只读账号无法删除记录，权限不足时延后重试。
省略配置时不启动清理，也不影响原 SyncConfig 启动。选中预算后无法核验真实余额或完整历史时返回
`Unavailable`，不返回推测的零余额。

## Discover the current epoch

After bootstrap and management startup, query the committed workspace generation
using the runtime identity on the management host:

```sh
hiroute-management-db --config /absolute/runtime.json gateway-epoch --workspace WORKSPACE
```

The read-only response contains `workspace_id`, `control_epoch` and
`recovery_ready`. A missing workspace returns a null epoch and false readiness
without creating it. A recovery-in-progress workspace stays fenced. This command
rejects migration/owner identities and requires the runtime role's schema access
and SELECT permission on the Gateway sync tables. It needs no protection key.
Wait for a non-null, ready epoch and confirmed full configuration on both
Gateways before opening model traffic. Process restarts and Pod replacement need
fresh authenticated SyncConfig, with no producer-registration step.

中文要点：`gateway-epoch` 只读，不创建工作区或解除恢复围栏。确认当前代已就绪，
两个 Gateway 均安装并确认完整配置后再开放流量。新 Pod／进程通过原 TLS 和
TokenReview 身份重新同步，无需登记卷或生产者。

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
The same `sync_reply` READ COMMITTED transaction takes a shared workspace row
lock (`FOR SHARE`). Distinct Gateway Pods can synchronize concurrently while
publication, configuration and epoch writers keep their exclusive `FOR UPDATE`
workspace fence. A Pod-name transaction advisory lock serializes contact,
confirmation and process replacement, including the first session insert.
The transaction fences replaced identities and delayed confirmations, and commits the accepted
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

A new process always receives Full, including when its Pod UID matches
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

新进程必须先取得完整有效快照，即使 Pod UID 不变。PG 断连、依赖缺失、
凭据撤销或传输语义不一致均不能生成新可用清单。删除游标按 control_epoch 单调分页，
只接受已下发且完成本地清理的 ACK；过旧或无法证明的游标返回整镜像重置。
预算这里只发布真实账本已经供应的周期、代次和定义引用，不用配置金额充值或重置。

真实 PG 仓储向量位于 `crates/management-storage/tests/snapshot.rs`，真实管理进程
V1/V2 组装向量位于 `crates/daemon/src/management/sync_tests.rs`。用例需要显式独占
`HIROUTE_PG_FIXTURE_MANIFEST`，执行遵循项目验证脚本与提交绑定。内部适配断言不替代
T10/T15 凭据经 TLS 同步、真实上游和账务对账；T09 的受控 TokenReview 不替代真实集群
身份、证书轮换及 Higress xDS 验收。用量 ACK 只表示对应 PostgreSQL 事务已经提交。

Session erasure and optional management `deletion_redis` use the [single PG transaction and independent cleanup phases](management-session-deletion.md). A replica timeout is not a clear ACK.

会话删除与可选管理 `deletion_redis` 配置见[删除补偿指南](management-session-deletion.md)；副本超时不等于已清理。

## Optional Tier 2 telemetry

GatewayControl still exposes exactly `SyncConfig` and `ReportUsageBatch`.
Optional content/lifecycle delivery uses the independent internal
`hiroute.tier2.v1.GatewayTier2` service on that same TLS port. Its projected token,
Service DNS/CA rotation, bounded-freshness Pod-bound TokenReview, inbound deadline and process
shutdown are shared with the existing listener. No second plaintext port or
administrator/employee permission flow is introduced.

To enable it, add an explicit `tier2` object to the management sync deployment:

```json
{
  "managed_capture": true,
  "max_batch_records": 128,
  "max_batch_bytes": 4194304,
  "max_in_flight": 4,
  "timeout_ms": 5000
}
```

These limits are deployment inputs, not calibrated production defaults. Omit
`tier2` to leave its service unregistered. The receiver derives stream bindings
from the authenticated Pod and confirmed process in the same PG transaction;
there is no holder, claim or producer-registration input. A replacement process
must first complete authenticated configuration sync.

Gateway enables its sender with `--tier2-managed-content`,
`--tier2-content-directory /run/hiroute-content` and
`--tier2-timeout-ms 5000`. Use an exclusive 512 MiB emptyDir separate from Replay.
Lifecycle delivery is enabled; conversation bodies additionally require the
workspace capture policy, which defaults off and is distributed through SyncConfig.
Gateway reduces its per-lane batch size when Management rejects a record or byte
budget, down to one record; the budget must fit an individual record.

Retries retain original bytes, stream IDs and BundleVersion. Historical HMAC
checks and deletion barriers remain in force. An unavailable volatile tail stays
unknown without an invented loss count. Disabling capture neither persists bodies
nor rewrites historical capture status.

管理端显式配置 `tier2.managed_capture: true` 后，发送端通过已验证的 Pod 与当前进程
自动绑定，不依赖卷、holder 或生产者登记文件。Gateway 配置独立 Content 临时目录和
超时；正文采集由默认关闭的工作区策略控制。重启或替换需要先完成完整配置同步。
正文状态依据请求发生时的采集策略和留存证据；后续启停不会改写历史状态。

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
