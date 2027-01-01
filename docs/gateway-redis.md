# Gateway Redis transport

The standalone control-plane Gateway can explicitly attach a shared TLS Redis
transport. Local adapters remain the default. Individual Store tasks own their
state machines, Lua/CAS, identity rules and degradation recovery. This reference
covers the connection boundary supplied to those adapters.

## Operator arguments

```sh
hirouted --role gateway --control-plane https://hiroute-control.example.invalid:8443 \
  --redis-url rediss://redis.example.invalid:6379/0 \
  --redis-username hiroute-gateway \
  --redis-password-file /run/secrets/redis-password \
  --redis-ca-file /run/secrets/redis-ca.pem \
  --redis-prefix 'hiroute:tenant:'
```

| Argument | Meaning |
| --- | --- |
| No `--redis-url` | Local adapters and no Redis network work |
| `--redis-url rediss://HOST[:PORT][/DB]` | TLS origin with an optional database, requires control-plane mode and the four fields below |
| `--redis-username USER` | Exact workload ACL username |
| `--redis-password-file PATH` | UTF-8 password, preserving spaces, with an optional final newline |
| `--redis-ca-file PATH` | Explicit PEM server trust bundle |
| `--redis-prefix PREFIX:` | Literal namespace required on every supplied key |
| `--redis-content-key-file PATH` | Optional AES-256-GCM key for shared AgentHistory snapshots |
| `--redis-max-in-flight N` | Positive admitted operation bound, initial default 32 |
| `--redis-connect-timeout-ms MS` | Positive connection budget, initial default 2000 |
| `--redis-operation-timeout-ms MS` | Positive command/script-recovery budget, initial default 200 |
| `--redis-probe-interval-ms MS` | Positive background probe interval, initial default 1000 |

The initial limits are T65 calibration inputs. File/fixture mode and partial
Redis argument groups fail before listener startup. URLs containing user info,
query/fragment options, an insecure scheme, or malformed database/port are rejected.
Passwords stay in their files and are absent from URLs and command arguments.
A connection reads the current password/CA files, verifies the TLS server name
from the URL and authenticates with the named ACL user through RESP3.

`GET /_hiroute/redis` provides a read-only JSON snapshot for the enterprise
listener. Its status is local, healthy or degraded, with bounded error codes and
counters. URL, username, key prefix, key/value and raw I/O errors have no fields.
The existing ready v2 response retains its exact fields and publication/expiry
criteria. Model readiness and permitted model handling continue during Redis
loss. A background connection probe updates Redis diagnostics independently.

## Model and credential cooldowns

With Redis configured, replicas serving the same workspace and control epoch
share target health by stable binding or exact credential identity, including
the credential generation. A 429 cools the target for its retry interval. When
the cooldown expires, one request acquires a probe lease for its bounded attempt.
Other requests can probe again after the lease expires. Generation checks fence
concurrent results. The cooldown and lease expire independently of session data.

During a Redis outage each replica uses its own circuit breaker. After recovery,
admission reads shared state again. A result from a disconnected local attempt
cannot publish its local generation or cooldown to Redis.

Before sending upstream, the gateway requires the exact admission generations.
After an ordinary upstream success, a switch between Redis and an unchanged
local copy of the same active generation may deliver the result. A cold local
default has no such evidence. Disabled or cooling targets, active leases, and
different shared generations still fail confirmation. Probes and all writes
always require their original generation.

## Store adapter contract

The shared implementation uses the pinned redis-rs low-level multiplexed
connection with rustls. Async operations take ExecutionScope and respect its
cancellation/deadline plus configured transport budgets. The caller polls
an admitted operation directly. If the caller drops a submitted operation,
a background task drains the reply or invalidates the connection on timeout.
Cancellation atomically closes a queued submission before returning NotExecuted,
while an already submitted command retains Unknown. Credential file reads and
network work stay on asynchronous paths.
Diagnostic reads perform no I/O. Connection creation is single-flight, and
business Store locks remain outside network awaits.

`get` returns owned optional bytes. `set` accepts relative Duration TTL and uses
positive millisecond PX expiry. Scripts use RedisScript::new/hash and return the
closed RedisValue representation. EVALSHA ARGV[1] is the caller's original op_id,
with the supplied business arguments starting at ARGV[2]. A proven NOSCRIPT miss
loads the same source and retries the exact encoded command within the original
budget. Network-uncertain writes retain Unknown and are never automatically
replayed. Lua runtime errors can follow partial mutation and also retain Unknown.
Store code resolves these outcomes through its existing operation-ID/CAS contract.

Store writers derive keys from pinned shared identity/version and check
writable_for before mutation. The transport enforces its literal prefix and the
server ACL supplies the workload key/command boundary. Relative TTL and Unix time
cross nodes, while Instant remains inside ExecutionScope. Lua may use Redis TIME.
Existing roots made before the TIME ACL grant need that owned profile updated or
a fresh fixture root. The client adds no reply-size rejection based on an internal
memory target. Store owners retain their existing state and owned-memory budgets.

## 中文操作与适配约定

独立 Gateway 在控制面模式下可显式配置 TLS Redis，默认使用 Local 适配器。
上面的命令可直接展示完整参数组。`--redis-url` 必须采用不含凭据的 rediss URL，
并同时提供 ACL 用户、密码文件、CA 和以冒号结尾的命名空间前缀。
文件模式、fixture 模式和不完整的 Redis 参数组在监听前报错。
密码采用 UTF-8 文件，保留空格，允许末尾一个换行。连接时重读密码及 CA，
按 URL 主机名验证证书，并通过 RESP3 认证指定 ACL 用户。

连接并发、连接超时、操作超时和探测间隔的初始值分别为 32、2000ms、200ms、1000ms，
可通过表中的参数调整，实测标定由 T65 承担。`GET /_hiroute/redis` 同步读取闭合状态、
错误码和计数，不发起网络等待，不回显地址、用户、前缀、键值或底层错误。
既有 ready v2 字段及发布有效期判据保持原口径，Redis 失联时允许的模型处理继续运行。

Store 侧接收共享 SharedRedis 句柄并异步调用 get/set/eval，传入同一 ExecutionScope。
set 的 TTL 使用相对 Duration。Lua 的 ARGV[1] 固定为原 op_id，业务参数从 ARGV[2] 起。
只有 NOSCRIPT 能触发安全的自动装载与原参数重试；网络超时、断连、调用方取消和可能
已部分修改的 Lua 错误保留 Unknown，由业务的 op_id/CAS 协议处理。
调用方取消后，已发操作继续占用受限槽位直到回复排空或超时使连接失效。
诊断、Drop 和同步预算回调均无需调用本异步客户端发起网络工作。

Store 写入使用请求固定的共享身份，并检查 writable_for。连接层验证键前缀，
服务端 ACL 保证角色分域。跨节点使用相对 TTL 和 Unix 时间，Instant 留在进程内。
业务 Lua 可以读取 Redis TIME；较早的测试夹具 ACL 需要更新或建立新根目录。
各 Store 的现有状态预算和 owned 快照继续生效，连接层不新增按内部内存目标拒绝合法回复的上限。

真实连接验证使用独立的 TLS Redis 夹具。跨副本业务接续由对应 Store 集成用例验证。
[夹具与控制入口](redis-fixture.md) · [Gateway 状态契约](gateway-enterprise-state.md)


### ContextHold route affinity

For enterprise requests with a reliable session identity, the Gateway stores the
authorized route checkpoint in a Redis hash. Successful checkpoint and delivery
mutations carry a one-hour idle lifetime. Candidate, setup and history fingerprints
are sufficient to resolve a preference against the current route configuration.
Process-local cache entries use the existing ContextHold memory budget. A Redis
outage requires proof of the immediate delivered predecessor before a cached
preference can influence the next route.
The address uses the common `SessionKeys` workspace/recovery-epoch namespace,
session index and deletion barrier; the ContextHold identity and branch suffix
isolate its checkpoints within that session.

对于具有可靠会话身份的企业请求，Gateway 将选路检查点写入 Redis 哈希。检查点及交付结果
更新成功后，空闲有效期为一小时。Gateway 使用候选、设置及历史指纹在当前授权路由中
解析粘性偏好。本机镜像使用现有 ContextHold 内存预算。Redis 断连期间，只有客户端请求
能够证明紧邻的上一条已交付回复时，本机偏好才能影响选路。
配置 Redis 后，同一工作区和控制面代次的副本共享模型绑定与凭据状态。凭据键包含
凭据代次。429 冷却到期后，一个请求取得限时探活租约，冷却和租约各按自身 TTL
到期。断连期间各副本独立熔断，恢复后从 Redis 读取代次和冷却；断连期间取得的
本地代次不能回写全局状态。


On transport loss, a peer's last observed probe lease is not inherited as local
probe ownership. A successfully acknowledged lease acquired by this Gateway is
retained locally until its own attempt feedback or bounded deadline, so a
second local request cannot duplicate the same active probe. Expiry cleanup is
incremental and bounded; no Drop path performs Redis work. Unknown acquisition
ACKs do not create owned active-probe evidence or authorize an outbound attempt.

Redis 失联时，远端读取到的其他副本租约不会成为本地探活所有权；本副本已成功确认
取得的租约仍保留到自身调用反馈或截止时间，避免同一副本对同一目标重复探活。
租约过期清理每次有界增量执行，Drop 不执行网络操作。取得租约的 ACK 不明时，
不生成本机已活跃探活的证明，也不据此允许出站。

### Limited Native Key spending

A sealed bundle may include the optional `hiroute.gateway-key-spending/v1`
component. It carries the existing `KeyBudgetDefinitionV1`, authoritative budget
and period epochs, a period end, and exact source/Key/generation bindings. It does
not carry a reusable initial balance. Execution prices use the request's existing
frozen pricing component; decision prices use its exact source/lineage and
`decision/<endpoint-protocol-model digest>` target. Missing price data retains the
existing unpriced pending behavior, never a fabricated zero charge.

Management owns period renewal and account provisioning from its durable budget
ledger. The shared protocol's `ledger_address` and `ledger_policy_digest` are the
single address and policy calculation. Before publishing a reference, management
must atomically provision `PREFIXquota:ADDRESS` with `policy`, `available`,
`occupied` and `spent`, preserving all prior reservation/debt state. Provisioning
must not overwrite an existing account or reset it from a bundle. The Gateway
fails limited-Key admission when this account is absent or mismatched; it never
switches to Local on Redis loss. Ordinary unbudgeted Keys continue to serve.
The [one-shot management provisioner](management-postgres.md#provision-a-limited-key-ledger)
can create or verify that account. The publisher owns the separate decision to install a reference.

Reserve atomically subtracts the conservative bound from availability and records
a caller-allocated locator, exact frozen estimate, hashed Key/generation, and an
unsent lease. The durable reservation also carries its Gateway request ID, even
when optional observation sinks are disabled, so management can correlate Unknown
occupancy with the original request independently of a live process. A bounded pass recovers expired unsent leases. The outbound exchange
awaits durable `mark_sent` after connection and rechecks its pinned send guard
before exposing any request bytes. A lost acknowledgement cannot authorize send.
A sent or Unknown reservation has no expiry and is not returned to availability
by process death or a lease timeout. Actual complete usage can settle it later;
exact duplicates are idempotent and conflicting terminal settlements are rejected.
Proven Unsent may close admission before a delayed reserve reaches Redis, so that
late reserve cannot recreate the reservation. Period renewal cannot discard
unresolved occupancy; management owns reconciliation and eventual retired-period
record retention. The pending index reaps at most 32 unsent leases per admission;
it never scans unrelated sessions or completed history.

[Retired-period pruning](management-postgres.md#prune-retired-key-reservations)
uses the existing reservation index separately from request processing. It
removes only settled or released records closed for at least seven days after
checking that the period has expired. Expired periods cannot admit a replayed
reserve. Once the original receipt is pruned, a repeated charge cannot be
confirmed as a duplicate and is refused. No financial key receives a TTL.

The Gateway port explicitly awaits reserve, send intent and settlement. Guard Drop
only enqueues a bounded local cleanup descriptor and preserves exact Usage/Unsent
proof when an acknowledgement is interrupted. Queue loss/fullness never releases
remote quota: durable reserved/sent/unknown records remain inspectable by locator.
Explicit Local mode adapts the existing Local accounting authority; no synchronous
port is installed as a Redis client. Redis needs scoped `ZADD`, `ZREM` and
`ZRANGEBYSCORE` permissions in addition to the existing hash/set/Lua commands.

The optional protobuf field leaves absent-component bytes and existing bundle
hashes unchanged. An older enterprise decoder that omits the new field computes a
different manifest digest and rejects a limited-Key bundle; it cannot silently
ignore its limits. This is an unreleased enterprise cache/accounting boundary,
not a migration of released Local SQLite budget data.

## Shared session invalidation

The [enterprise session deletion consumer](management-session-deletion.md) uses
the dedicated Management Redis account. It takes workspace, control epoch and
session ID from the authorized deletion record and retries the same operation ID.

During HMAC overlap a Gateway request links the observed identities before using
shared state. Invalidation from either linked ID fences every linked namespace,
then removes the indexed branches, helper keys and transition links atomically.
If the previous HMAC expired before a request could link the two IDs, management must invalidate each retained ID separately. Each fence persists across retries and late writes. The JSON receipt reports the
shared deletion generation, affected HMAC generations and number of keys removed
by this call. A retry may remove zero keys. Durable deletion and offline replica
acknowledgments are tracked separately by management.

Shared AgentHistory allows up to 4 KiB of UTF-8 per visible text part or tool name
and 64 KiB in total per scope snapshot. Truncation marks the history partial.
For application encryption, mount the same 32-byte key, encoded as 64 hex digits
with an optional trailing newline, on every Gateway replica and pass
`--redis-content-key-file PATH`. Each shared history payload is bound to
its Redis address. Changing the key or enabling encryption on an existing
plaintext cache makes earlier payloads unavailable for history reuse. Existing
data follows its usual expiry or explicit deletion.

管理服务使用专用 Redis 账户，从已授权删除记录中读取工作区、控制面代次与
观测会话 ID。重试沿用同一操作 ID。双代 HMAC 过渡期间，请求在访问共享状态前关联
新旧身份。通过任一已关联的 ID 执行失效，都会先为关联代次设置持久屏障，再清理三个
Store 的分支、辅助键和过渡索引。若旧密钥过期前没有请求建立关联，管理服务需分别失效已保留的各代观测 ID。回执只确认本次 Redis 操作，持久删除及离线副本
清理由管理服务分别记录。

共享历史中的单段可见文字或工具名称最多保留 4 KiB，每个快照合计最多 64 KiB，
截断后标记为部分历史。启用应用层加密时，各 Gateway 副本通过
`--redis-content-key-file` 读取相同的 64 位十六进制密钥，可带一个末尾换行。
共享历史快照绑定其 Redis 地址。启用或更换密钥后，旧内容可能
无法接续，仍可按原有效期过期或显式清理。
