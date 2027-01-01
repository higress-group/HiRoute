# 在 Kubernetes 启动 HiRoute 集群

本页通过 [Helm Chart](../deploy/helm/hiroute/)（使用 `helm template` 渲染原生 Kubernetes 清单，或直接见 [Helm 部署指南](enterprise-helm.zh-CN.md)）从空工作区启动 **1 个管理端和 2 个 Gateway**，连接已有 PostgreSQL 和 Redis。Gateway 通过 gRPC/TLS 主动同步配置，并通过 Redis 共享跨副本状态。部署使用 `kubectl`，启动后即可在集群内或通过端口转发访问，Higress 可后续接入。

已有 kind 集群可参考[本机启动命令](#本机-kind-启动命令)，其他已有部署见[查看运行状态](#查看运行状态)。首次部署依次执行下面各节；集群对象、容器命令、参数、挂载和端口均由 [Helm Chart 模板](../deploy/helm/hiroute/templates/) 唯一定义。

## 集群架构与数据流

**扩容 Gateway 可以增加同时处理模型请求的能力。能否及时入账，还取决于 Management 和 PostgreSQL。**
默认拓扑是一个 Management、两个 Gateway。模型请求直接经过 Gateway 到达供应商，配置同步与用量上报分别通过管理端的 gRPC 接口完成。

```mermaid
flowchart LR
    client["模型客户端"] --> svc["Gateway Service · 8317"]
    svc --> a["Gateway A"]
    svc --> b["Gateway B"]
    a & b --> provider["模型供应商"]
    a & b <-->|"会话、冷却、额度"| redis[("TLS Redis")]
    a & b -->|"节点注册 / mTLS · 7443"| mgr["Management"]
    admin["管理员"] -->|"Console / CLI"| mgr
    mgr --> pg[("PostgreSQL")]
    mgr -.->|"按配置执行共享删除、额度维护"| redis
    collector["可选 Prometheus"] -.->|"逐 Pod 抓取 9317"| a & b
```

| 组件 | 负责什么 | 重启或中断的影响 |
| --- | --- | --- |
| Gateway | 鉴权、路由、协议转换、流式响应、用量入队 | 新进程须重新获取完整快照。临时卷仅承载临时工作数据，不能恢复待上报用量。 |
| Management | 发布配置、验证工作负载、接收观测、提供管理查询 | 默认单副本，更新使用 Recreate。中断期间配置不能续约，用量可能积压。 |
| PostgreSQL | 保存配置版本、同步确认、用量事实、账务和查询投影 | 提交后才有持久回执。数据库不可用时，Gateway 可在原快照剩余有效期内继续处理符合条件的请求。 |
| Redis | 跨副本协调上下文、Agent 历史、推理来源、冷却探测和受限 Key 的预占 | 不能证明连续性时标记缺口。无法预占额度的受限 Key 停止新调用。 |

Gateway 不持有 PG 凭据，也不需要独立 PVC。Helm 支持随包或外接 PG，Redis 由部署方提供。
两个 Gateway 副本不能保证管理端、PG 或 Redis 自动故障转移。验收时还要核对实际节点分布。

### 配置更新期间的请求

1. **同步。** Gateway 用限定工作区的接入令牌注册，独立生成节点私钥并取得客户端证书；之后通过 mTLS 同步配置。Management 核对节点归属、授权代次、撤销状态和进程代次，Pod 信息不参与授权。正常同步周期默认为 5 秒，包含同步耗时。Chart 配置的提前刷新窗口为 30 秒。
   未变更的快照也要读取 PG 当前状态，
   只有已验证的版本、元数据和有效期均匹配才可复用校验结果。发布端为 64 MiB 的响应上限预留元数据空间。
2. **执行。** 请求在 A 上准入时固定 V1 的路由、模型、凭据和价格。发布 V2 后，已发出的 V1 流可以完成。
   若还要重试或换供应商，每次发送都用 V1 重新校验；不能借用 V2 的新凭据。
3. **返回。** 普通调用已经成功时，若 Redis 短暂断连或恢复，只有能证明健康共享版本与未修改的本地副本对应，
   才能跨这次切换确认结果。冷启动默认值不能提供证明。版本变化、禁用、冷却及探测租约仍严格检查。
   看到 503 不能推断供应商没有执行；重发模型请求前先核对调用和用量。
4. **接续。** 下一轮到达 B 时，B 核对共享身份、历史版本、删除屏障和本轮输入。
   若 A 尚未写入可验证的历史，B 不能凭相似前缀接续，也不会为了补历史而重放上游请求。

### Redis 故障与额度维护

Redis 中的上下文、Agent 历史和推理来源用于接续请求，模型与凭据的冷却状态决定目标能否使用。
受限 Key 还要按额度周期预占。发送结果不确定时保留占额并等待对账，不按零费用释放。

Management 配置 `budget_redis` 后才启动[过期额度清理](management-postgres.md#prune-retired-key-reservations)。
默认 Chart 不提供该连接。`redis.deletion` 只配置共享会话删除，不能代替预算连接。
清理要求周期已过期且记录处于 settled 或 released 满 7 天，未解决的 sent、unknown 继续保留。
成功后 24 小时再次执行，失败或部分完成后 15 分钟重试。部署时需另外验证实际 Redis 权限。

### 如何判断请求是否已入账

企业 Gateway 只走 Direct。三类事件先进入各自的有界队列，再进入进程内投递缓冲。
投递缓冲的内存记账上限为每进程 32 MiB，最多保留 4,096 批，单批最多 32 条或 256 KiB。容量耗尽可能丢弃并计数。
进程没有本地用量 WAL，崩溃时无法准确统计尚未被观测的尾部损失。

Management 在同一 PG 事务内校验身份、写入事件并更新投影。不同请求可以并行准备，公共投影仍按顺序发布。
事务提交后丢失 ACK，原进程可以用相同批次和事件 ID 重试；这不会再次调用供应商。
可选的会话正文和上游报文采集另走独立接口，两者默认关闭。

| 需要确认的事实 | 验收方法 |
| --- | --- |
| 流量能否切换 | 分别核对 Pod UID、就绪状态和 Service 的 EndpointSlice，再确认各活跃进程近期上报的目标版本、确认版本和摘要。旧实例记录不能计为在线副本。 |
| 会话能否跨副本 | 明确指定 A 处理首轮、B 处理次轮，分别测试可验证前序和证据缺失两种情况。 |
| 是否完整入账 | 对齐供应商调用、请求 ID、事件 ID、PG 回执、Token 和价格。未知价格单列，不能按零费用计算。 |
| 能否持续跟上 | 同时记录 HTTP 成功率与 P95、每秒新增回执、停压时积压和补齐时间，并观察每个副本的重试、拒收、丢弃。队列归零不能证明没有丢账。 |
| 删除是否完成 | 分开核对 PG 擦除、Redis 屏障与共享清理、各副本本地镜像的清除或实际过期。仅失联不能证明已清除。 |

详见[同步与身份](management-gateway-sync.md)、[共享状态](gateway-redis.md)、
[用量交付](gateway-enterprise-state.md)、[PG 事务](management-postgres.md#tier-1-observation-batches)和[会话删除](management-session-deletion.md)。

## 准备环境

在有 Helm、支持 `wait --for=create` 的 `kubectl`、Bash、OpenSSL 和 Python 3 的终端，从**包含本页和部署清单的提交**运行。准备以下输入：

- 一个可用的 Kubernetes 集群和默认动态 StorageClass，支持 `ReadWriteOnce` 及 `fsGroup: 10001` 卷权限设置。示例仅为管理状态申请 1 GiB PVC；Gateway 使用无状态 Deployment，不申请持久卷。若没有默认类，在管理 PVC 填入实际 `storageClassName`。双副本验收需要两个可调度 worker，并核对实际分布。
- 可从集群访问的 PostgreSQL 16（16.16 或已支持的更高补丁版本），启用 TLS。示例数据库为 `hiroute_enterprise`，schema 为 `hiroute`，迁移身份为 `hiroute_migration`，运行身份为 `hiroute_runtime`。DBA 先创建专库、schema 和角色，按 [PG 权限说明](management-postgres.md#roles-and-schema-bootstrap)授予权限。
- 可从两个 Gateway 访问的 TLS Redis、独立的 Gateway ACL 用户及专用键前缀。示例使用 DB 0、用户 `hiroute-gateway` 和前缀 `hiroute:enterprise:main:`。按部署实际调整，两个副本使用同一组设置。[Redis 接入契约](gateway-redis.md)
- Linux 管理镜像和 Gateway 镜像，架构匹配节点。管理镜像提供 `/usr/local/bin/hirouted`（来自 `hiroute-daemon`）、`hiroute`、`hiroute-management-db` 和 `/opt/hiroute/console`；Gateway 镜像里的同名程序来自 `hiroute-gateway`。使用可拉取的内部镜像，或先把本地镜像加载到 kind 的所有节点。[构建、核验与加载命令](enterprise-container-images.zh-CN.md)
- 平台证书服务提供管理端服务证书链和配套私钥，SAN 包含 `management.hiroute-system.svc`。准备管理 RPC、PG、Redis 各自使用的 CA 信任包。证书服务签发并续期，将配套的证书链和私钥更新到 Secret。管理端热加载投射的证书对，Gateway 按 CA 和服务名验证。[TLS 挂载契约](management-gateway-sync.md#deployment-inputs)

以下命令用于**首次安装**，namespace 为 `hiroute-system`，工作区为 `enterprise/main`。修改 namespace 时同步更新各资源的 namespace、服务 DNS 和证书 SAN；修改工作区时要同步修改管理端和 Gateway 参数。

```bash
set -euo pipefail
umask 077
kubectl config get-contexts
export KUBE_CONTEXT='替换为目标集群context'
export NS=hiroute-system WORKSPACE=enterprise/main
k() { kubectl --context "$KUBE_CONTEXT" -n "$NS" "$@"; }
kubectl --context "$KUBE_CONTEXT" get nodes
kubectl --context "$KUBE_CONTEXT" get storageclass
kubectl --context "$KUBE_CONTEXT" create namespace "$NS"
```

## 创建配置和挂载材料

从平台获取下表的输入，放在集群管理员的私有目录。密码和二进制密钥使用文件传递。

| 本地文件 | 来源与用途 |
| --- | --- |
| `pg-ca.pem`、`pg-migration.password`、`pg-runtime.password` | PG 管理员。迁移密码仅供初始化 Job 使用 |
| `rpc-ca.pem`、`tls.crt`、`tls.key` | 平台证书服务。Gateway 挂载服务端 CA，管理端挂载服务证书链与叶证书私钥 |
| `node-ca.pem`、`node-ca.key` | 独立节点签发 CA，证书具有 CA 约束及 `keyCertSign`，只挂载给 Management；[准备示例](enterprise-deployment-acceptance.md#native-node-enrollment-and-dedicated-ca) |
| `gateway-join.token` | Management 就绪后从该网关的「接入管理」签发，可长期复用直到手动禁用或网关归档；只作为该网关的注册凭据 |
| `redis-ca.pem`、`redis-gateway.password` | Redis 管理员。Gateway 验证 Redis 主机名并使用指定 ACL 用户 |
| `protection.key`、`cursor.key` | 两份独立、非零的 32 字节原始二进制密钥；分别保护管理端材料和观测游标，随管理备份保管 |
| `redis-content.key` | 独立的 32 字节 AES-256-GCM 密钥，编码为 64 个十六进制字符，可带一个末尾换行；所有 Gateway 使用相同文件，保护 Redis 共享 AgentHistory 内容 |

先将 INPUTS 设为私有目录。以下命令仅在两个密钥文件都不存在时生成新密钥。若已有其中一份，先核对另一份的保管位置。

```bash
export INPUTS=/absolute/path/to/private/hiroute-inputs
test -d "$INPUTS"
test ! -e "$INPUTS/protection.key" && test ! -e "$INPUTS/cursor.key" && (
  umask 077
  openssl rand -out "$INPUTS/protection.key" 32
  openssl rand -out "$INPUTS/cursor.key" 32
)
```

单独生成 Redis Content 密钥，仅在该文件不存在时运行，并通过组织的密钥保管渠道备份：

```bash
test ! -e "$INPUTS/redis-content.key" && (
  umask 077
  openssl rand -hex 32 > "$INPUTS/redis-content.key"
)
```

```bash
k create configmap hiroute-pg-ca --from-file="ca.pem=$INPUTS/pg-ca.pem"
k create configmap hiroute-management-ca --from-file="ca.pem=$INPUTS/rpc-ca.pem"
k create secret generic hiroute-pg-migration --from-file="password=$INPUTS/pg-migration.password"
k create secret generic hiroute-pg-runtime --from-file="password=$INPUTS/pg-runtime.password"
k create secret generic hiroute-management-roots \
  --from-file="protection.key=$INPUTS/protection.key" --from-file="cursor.key=$INPUTS/cursor.key"
k create secret generic hiroute-node-ca \
  --from-file="ca.pem=$INPUTS/node-ca.pem" --from-file="ca.key=$INPUTS/node-ca.key"
k create secret generic hiroute-redis-gateway \
  --from-file="password=$INPUTS/redis-gateway.password" --from-file="ca.pem=$INPUTS/redis-ca.pem"
k create secret generic hiroute-redis-content-key --from-file="content.key=$INPUTS/redis-content.key"
```

Chart 默认关闭共享历史内容加密。本例显式启用后，Gateway 将独立的 `hiroute-redis-content-key` Secret 挂载到 `/var/run/hiroute/redis-content`，
通过 `--redis-content-key-file /var/run/hiroute/redis-content/content.key` 读取共享历史密钥。
两个副本必须使用同一密钥。已有明文缓存启用加密或更换密钥时，旧历史将无法复用，仍按原有效期过期或显式删除；
升级前按[Redis 内容加密契约](gateway-redis.md)安排接续与密钥保管。

若证书服务已在该 namespace 维护名为 `hiroute-management-tls` 的 Secret，直接使用它。若由平台交付文件，则首次导入：

```bash
k create secret tls hiroute-management-tls --cert="$INPUTS/tls.crt" --key="$INPUTS/tls.key"
```

## 首次启动顺序

先通过 `helm template` 将 [Helm Chart](../deploy/helm/hiroute/) 渲染到独立部署目录。以下示例适用于由 `kubectl apply` 管理的全新环境。需要 Helm 管理 release 时，请使用 [Helm 分阶段安装](enterprise-helm.zh-CN.md#一安装并初始化)，不要交叉使用两套命令。

```bash
export MANAGEMENT_IMAGE='registry.example.com/hiroute/management:替换为已构建版本'
export GATEWAY_IMAGE='registry.example.com/hiroute/gateway:替换为已构建版本'
export PG_HOST='替换为PG证书覆盖的DNS名称'
export REDIS_HOST='替换为Redis证书覆盖的DNS名称'
export MANIFEST_DIR="$(mktemp -d "${TMPDIR:-/tmp}/hiroute-deploy.XXXXXX")"
COMMON_ARGS=(
  -n "$NS"
  -f deploy/helm/hiroute/examples/external.yaml
  -f deploy/helm/hiroute/examples/workloads.yaml
  --set-string "workspace=$WORKSPACE"
  --set-string "management.image=$MANAGEMENT_IMAGE"
  --set-string "gateway.image=$GATEWAY_IMAGE"
  --set-string "postgresql.external.host=$PG_HOST"
  --set-string "redis.url=rediss://$REDIS_HOST:6379/0"
  --set redis.contentEncryption.enabled=true
  --set-string redis.contentEncryption.existingSecret=hiroute-redis-content-key
)
helm template hiroute deploy/helm/hiroute "${COMMON_ARGS[@]}" --set phase=database,bootstrap.enabled=true > "$MANIFEST_DIR/bootstrap.yaml"
helm template hiroute deploy/helm/hiroute "${COMMON_ARGS[@]}" --set phase=management > "$MANIFEST_DIR/management.yaml"
helm template hiroute deploy/helm/hiroute "${COMMON_ARGS[@]}" --set phase=gateway > "$MANIFEST_DIR/gateway.yaml"

k apply -f "$MANIFEST_DIR/bootstrap.yaml"
k wait --for=condition=complete job/hiroute-bootstrap-r1 --timeout=5m
k logs -l job-name=hiroute-bootstrap-r1 --prefix=true --tail=-1
k apply -f "$MANIFEST_DIR/management.yaml"
k rollout status deployment/hiroute-management --timeout=3m
```

初始化 Job 依次执行 `bootstrap-control`、`bootstrap-observation` 和运行角色的 `probe`。
`bootstrap-observation` 包含 Gateway Sync schema 初始化，为默认关闭的采集策略准备字段。
Job 使用 `backoffLimit: 3`。保存日志与结果，同名已完成 Job 再次 apply 不会重新执行。
本例不处理存量库升级。先在独立副本验证兼容性和恢复路径，再按[升级说明](enterprise-helm.zh-CN.md#升级回滚与凭据轮换)安排维护。
管理容器首次运行 `hiroute console init --mode loopback --port 5838`，随后以前台进程 `hirouted --role management` 启动。完整命令见 [bootstrap.yaml](../deploy/helm/hiroute/templates/bootstrap.yaml) 和 [management.yaml](../deploy/helm/hiroute/templates/management.yaml)。

三个工作负载均使用 UID/GID `10001:10001`、`fsGroup: 10001`、RuntimeDefault seccomp、只读根文件系统，
禁用权限提升并移除全部 Linux capabilities。`/tmp` 使用单独的可写 `emptyDir`，Secret 文件的模式为 `0440`。Management 与 Gateway 均关闭 API 令牌自动挂载，不创建节点认证用的 ServiceAccount 或 TokenReview 权限。
管理进程在 `/state` 下创建并保护自己的私有子目录，PVC 挂载根由存储驱动通过 fsGroup 提供组写权限。
管理状态 PVC 使用 `fsGroupChangePolicy: OnRootMismatch`，卷根权限满足要求时，kubelet 跳过递归改权限，
使应用创建的私有文件在重挂载后保持原模式。若由 CSI 驱动直接设置挂载组，请核对该驱动在重挂载时保留私有权限。
从旧的 root 部署升级时，先停止相关进程，由存储管理员将现有管理状态应用文件的 UID/GID 迁移为
`10001:10001`，保留私有目录 `0700` 和私有文件 `0600`。确认卷根为组 `10001`、具备组读写执行及 setgid
（例如 `2770`），再核对应用目录可读写。fsGroup 不会替应用迁移旧文件的所有者。

管理端和 Gateway 的 CPU 上限均为 2 核、内存上限均为 1 GiB。Gateway 的内存上限为内部缓冲留出余量，
仍须按实际并发与请求大小核验容量。管理端使用 OpenSSL 3 在回环地址 7443 完成 TLS 握手并声明 h2。
就绪探针另用 `/run/ca/ca.pem` 校验 `management.<namespace>.svc`，不依赖 Service 已有就绪端点。
证书校验失败会摘除端点，存活探针不因证书过期而重启进程。
管理 RPC 未注册额外的 HTTP 或 gRPC health 服务。
业务就绪仍须通过发布版本、Gateway 同步和持久 ACK 验证。
Gateway readiness 使用 `/_hiroute/ready`，liveness 使用 TCP 监听端口，避免外部 Redis 或配置快照失效引起反复重启。
Gateway `preStop` 先等待 10 秒供 kube-proxy/Ingress 端点摘除，再由 SIGTERM 进入 `GATEWAY_DRAINING`；
该等待计入 130 秒终止宽限期，为 SIGTERM 后保留原先的 120 秒预算。
该预算需要覆盖最长已接收请求、两个各 5 秒的本地队列/上报窗口和监听器关闭，长流部署应据实际请求时限增大宽限期。`PodDisruptionBudget` 要求至少一个可用 Gateway，节点维护前应核对其状态，
更新 Gateway 前核对 Direct 队列和丢弃指标；进程替换不能恢复未确认的内存用量。

管理端可接收连接后，先在 Console 中保存 Native 模型来源、设置价格、发布 Plan，再通过 `hiroute-management-db employee-grant` 签发员工模型访问凭据。操作与所需输入见[来源、价格和 Plan](enterprise-deployment-acceptance.md#3-author-a-native-source-price-and-plan--正常业务写入)及[员工授权](enterprise-deployment-acceptance.md#publish-employee-access--发布员工模型授权)。CLI 操作在管理 Pod 的同一 HOME 和 Local Control 环境中执行；示例配置使用 `/run/pg-config/runtime.json`。首次操作可在两个终端分别运行：

```bash
# 终端一：保持转发
k port-forward deployment/hiroute-management 5838:5838
```

```bash
# 终端二：选择相同的 KUBE_CONTEXT/NS；仅在操作者的私有终端打开一次性链接
kubectl --context "$KUBE_CONTEXT" -n "$NS" exec deployment/hiroute-management -c management -- \
  sh -ec 'cd /state/project && exec /usr/local/bin/hiroute console open --loopback-only'
```

发布后，在定义了 `k` 的终端签发首个员工授权。将 `PLAN_ID` 换成实际的 Plan ID。下面读取当前发布版本作为并发检查条件，授权仅适用于该 Plan 的 Responses 协议。

```bash
export PLAN_ID='替换为已发布的Plan ID'
PUB_REV=$(k exec deployment/hiroute-management -c management -- sh -ec \
  'cd /state/project && exec /usr/local/bin/hiroute routing show "$1" --output json' sh "$PLAN_ID" | \
  python3 -c 'import json,sys; revision=json.load(sys.stdin)["data"]["publication"]["revision"]; assert type(revision) is int; print(revision)')
k exec deployment/hiroute-management -c management -- sh -ec \
  'umask 077; mkdir -p /state/private; exec /usr/local/bin/hiroute-management-db --config /run/pg-config/runtime.json employee-grant "$@"' sh \
  --workspace "$WORKSPACE" --plan "$PLAN_ID" --protocol responses \
  --expected-publication-revision "$PUB_REV" --expected-generation 0 \
  --grant-id employee/cluster-first --token-file /state/private/employee-cluster-first.key
```

收据列出获授权的模型别名。员工密钥保存在管理卷的私有文件中，通过组织的凭据交付渠道提供给获授权调用者。首次签发结果不确定时，保留同一文件、授权 ID 及原版本参数再核对结果。

在该网关的「接入管理」签发限定该工作区的接入令牌，通过私有文件保存为 `$INPUTS/gateway-join.token`。同一份已启用的令牌可供该组副本长期复用，直到手动禁用或网关归档。先创建 Secret，再以 `gateway` 阶段启动 Gateway。此时 Service 选择器保持关闭，先确认没有业务端点。每个新 Pod 独立生成私钥并用挂载的 `--join-token-file` 注册；`--sync-workspace` 只校验返回归属。两个副本使用 Deployment，配置快照和待投递用量驻内存。完整参数见 [gateway.yaml](../deploy/helm/hiroute/templates/gateway.yaml)。

```bash
k create secret generic hiroute-gateway-enrollment --from-file="join.token=$INPUTS/gateway-join.token"
k apply -f "$MANIFEST_DIR/gateway.yaml"
k rollout status deployment/hiroute-gateway --timeout=5m
k get pods -l app.kubernetes.io/name=hiroute-gateway -o wide
k get endpointslices -l kubernetes.io/service-name=hiroute-gateway -o wide
k get pvc
```

Gateway 清单使用匹配构建的 `--tier2-managed-content`、`--tier2-content-directory`
和 `--tier2-timeout-ms`，在独立 Content `emptyDir` 上准备发送端。新工作区正文采集
默认为 OFF，首次部署无需变更工作区采集策略。管理端通过已验证的节点证书、工作区归属与进程代次派生
用量与可选采集准入，不需要卷登记、额外授权文件或重启接收器。

开放业务前，核对两个 Gateway 的实际发布版本和管理端确认记录，再分别直连两台
发受控验收请求，核对对应的 PostgreSQL 事实、用量及计费收据。Direct 缓冲上限为
32 MiB／4096 批次，故障积压、强杀或替换可能丢失未确认数据；监控私有投递指标，
并按[状态契约](gateway-enterprise-state.md)安排排空与对账。

使用受限供应商 Key 时，另需准备独立的额度签发工具并完成[预算开账](management-postgres.md#provision-a-limited-key-ledger)，并为企业预算查询挂载独立的[只读 Redis 账户](management-gateway-sync.md#deployment-inputs)。这些操作与签发员工凭据各自独立。

确认所有副本均已验收后，再在同一终端渲染并应用 `serving` 阶段。
`--is-upgrade` 仅告诉 Helm 按升级阶段渲染，不能验证前面的检查是否通过。
核对 EndpointSlice 中就绪的 Pod UID 与已验收的副本一致，再开放外部入口。

```bash
helm template hiroute deploy/helm/hiroute "${COMMON_ARGS[@]}" --is-upgrade \
  --set phase=serving > "$MANIFEST_DIR/serving.yaml"
k apply -f "$MANIFEST_DIR/serving.yaml"
k get endpointslices -l kubernetes.io/service-name=hiroute-gateway -o wide
```

## 接通 Redis 共享删除

默认 `management.yaml` 保持既有的本地擦除行为，Management Pod 注解为 `hiroute.io/shared-deletion: not-configured`。共享清理仍处于待办状态。完整删除还需要 Management 的独立 Redis 消费者，不能用本地擦除成功或 Gateway 的清除 ACK 代替 Redis 回执。

请 Redis 管理员按 [Management 删除身份](enterprise-helm.zh-CN.md#management-的-redis-共享删除消费者)准备只覆盖当前租户 `session:*` 的专用 ACL 用户和独立密码。共享删除消费者不需要解密 Gateway 历史内容的密钥，其专用账户也不应获得 `quota:*`、`runtime:*` 或整库管理权限。

```bash
k create secret generic hiroute-redis-deletion \
  --from-file="password=$INPUTS/redis-deletion.password" \
  --from-file="ca.pem=$INPUTS/redis-ca.pem"
```

在 `helm template`（或 `helm upgrade`）参数中启用 `redis.deletion.username` 和 `redis.deletion.existingSecret` 重新渲染 Management 阶段并应用。示例用户名为 `hiroute-management-session`，Secret 为 `hiroute-redis-deletion`。密码和 CA 只从 Secret 挂载，不能加入 ConfigMap 或版本库。

```bash
helm template hiroute deploy/helm/hiroute "${COMMON_ARGS[@]}" \
  --set phase=management \
  --set redis.deletion.username=hiroute-management-session \
  --set redis.deletion.existingSecret=hiroute-redis-deletion \
  > "$MANIFEST_DIR/management-with-deletion.yaml"
k apply -f "$MANIFEST_DIR/management-with-deletion.yaml"
k rollout status deployment/hiroute-management --timeout=3m
```

不要再应用未启用 `redis.deletion` 的清单，以免卸下消费者。配置更新后按既有更新流程重启 Management，并从实际挂载的 `/run/config/sync.json` 核对非机密 URL、prefix、username 和文件路径。`hiroute.io/shared-deletion: configured` 只表明部署已配置，真实完成状态仍以授权删除返回的 `distributed_cleanup` 各阶段及管理端待办为准。Redis 中断／权限不足时保留待办，正确消费者恢复后继续。详见[会话删除协议](management-session-deletion.md)。

## Direct 投递监控

Gateway 随认证控制面自动启用用量上报，队列固定为 32 MiB、4096 批。每个 Pod 通过 `usage-metrics` 端口 9317 提供 `GET /metrics`，业务 Service 仅开放 8317。指标端口无需认证，先限制可信采集端的访问范围，再部署 Pod。勿将 9317 发布到外部入口。

升级时将 Gateway 镜像和 [Gateway 模板](../deploy/helm/hiroute/templates/gateway.yaml) 一起更新。移除旧的 `--usage-metrics-listen`、`--usage-buffer-max-bytes`、`--usage-buffer-max-batches` 及其参数值，残留参数将导致启动失败。旧采集任务如指定了其他端口，应改用具名端口发现或切换到 9317。

[用量监控模板](../deploy/helm/hiroute/templates/usage-monitoring.yaml)提供 Pod 发现 RBAC、Prometheus 配置和五条告警。按实际部署通过 `--set monitoring.enabled=true,monitoring.namespace=monitoring,monitoring.serviceAccount=prometheus` 渲染（或使用 Helm 部署）。该清单不启动 Prometheus，已有采集端需要导入配置并加载规则。加载及验证方法见 [Helm 的用量指标与 Prometheus 采集](enterprise-helm.zh-CN.md#用量指标与-prometheus-采集)。

```bash
helm template hiroute deploy/helm/hiroute "${COMMON_ARGS[@]}" \
  --is-upgrade --set phase=serving,monitoring.enabled=true,monitoring.namespace=monitoring,monitoring.serviceAccount=prometheus \
  -s templates/usage-monitoring.yaml > "$MANIFEST_DIR/usage-monitoring.yaml"
k apply -f "$MANIFEST_DIR/usage-monitoring.yaml"
```

在采集端 `/targets` 确认每个 Gateway 都有独立 UP target，并在告警页面确认丢弃、拒绝、积压和采集不可达规则已加载。Gateway Ready 只证明模型服务的配置就绪，不能证明用量队列已排空或指标已被采集。

## 查看运行状态

已有部署在一个终端中指定目标 kubeconfig、`KUBE_CONTEXT`、`NS`，再执行以下命令。首次安装可沿用前面设置的值。

```bash
: "${KUBE_CONTEXT:?请指定已部署集群的 context}" "${NS:?请指定现有 namespace}"
k() { kubectl --context "$KUBE_CONTEXT" -n "$NS" "$@"; }
k get deployments,statefulsets,pods,pvc -o wide
for pod in $(k get pods -l app.kubernetes.io/name=hiroute-gateway -o jsonpath='{.items[*].metadata.name}'); do
  k exec "$pod" -c gateway -- curl -fsS http://127.0.0.1:8317/_hiroute/ready
  k exec "$pod" -c gateway -- curl -fsS http://127.0.0.1:8317/_hiroute/redis
done
```

预期管理端 `1/1`、Gateway `2/2`，两个 readiness 响应均为 HTTP 200，发布版本与摘要与管理员实际发布相符，Redis 状态为 `healthy`。新进程取得首份有效快照前返回 503。若长时间没有就绪，先查 `k get jobs` 和对应的引导日志（本例为 `k logs job/hiroute-bootstrap-r1`）、`k logs deployment/hiroute-management -c management` 和 `k logs deployment/hiroute-gateway -c gateway`，对照 PG 证书名、RPC 服务端 CA、节点签发 CA、接入令牌是否已禁用、工作区是否已归档、节点撤销状态、Plan 发布和当前节点／进程身份。

需要从本机访问模型接口时，可转发 Gateway Service：

```bash
k port-forward service/hiroute-gateway 18317:8317
```

转发后在另一个终端用获授权的员工凭据访问 `http://127.0.0.1:18317/v1/models`。要验证 A→B 接续时，分别转发两个具体 Pod，明确每个请求的目的副本。

## 已有集群的日常启动与重启

在现有 namespace 中先查询工作负载。管理端重启使用当前 Deployment 配置，其 PVC 和 Secret 应持续保留：

```bash
k rollout restart deployment/hiroute-management
k rollout status deployment/hiroute-management --timeout=3m
```

Gateway 使用 Deployment 滚动更新。先确认另一副本可用及待投递缓冲已排空，再更新匹配镜像并等待 rollout 完成。终止过程会拒绝新请求、排尽已接收请求并在有限窗口内提交用量；超时尾部会丢弃并计数。滚动前确认接入 Secret 中的令牌已启用且工作区未归档。新 Pod 使用接入令牌注册，凭各自客户端证书安装完整配置后才就绪。只更新同名 Secret 不主动重建 Pod；轮换及按组重建见 [接入令牌与轮换](enterprise-helm.zh-CN.md#接入令牌与轮换)。

### 本机 kind 启动命令

以下命令用于已经创建的本机 kind 集群。将变量设为该环境实际使用的 Colima profile、
kubeconfig、context、namespace 和 Docker context。若使用其他容器运行时，按其流程恢复原集群。

```bash
: "${COLIMA_PROFILE:?指定原 Colima profile}" "${KUBECONFIG:?指定原 kubeconfig}"
: "${KUBE_CONTEXT:?指定原 context}" "${NS:?指定原 namespace}"
colima start "$COLIMA_PROFILE" --activate=false --ssh-config=false
kubectl --context "$KUBE_CONTEXT" -n "$NS" get nodes
kubectl --context "$KUBE_CONTEXT" -n "$NS" get deploy,sts,pods,pvc -o wide
for pod in $(kubectl --context "$KUBE_CONTEXT" -n "$NS" get pods -l app.kubernetes.io/name=hiroute-gateway -o jsonpath='{.items[*].metadata.name}'); do
  kubectl --context "$KUBE_CONTEXT" -n "$NS" exec "$pod" -c gateway -- \
    curl -fsS http://127.0.0.1:8317/_hiroute/ready
done
```

从本机访问 Gateway 时，在另一终端使用相同的 kubeconfig、context 和 namespace，保持以下转发运行。
模型接口位于 `http://127.0.0.1:18317/v1`，使用实际员工凭据。

```bash
kubectl --kubeconfig "$KUBECONFIG" --context "$KUBE_CONTEXT" -n "$NS" \
  port-forward service/hiroute-gateway 18317:8317
```

如果 VM 已启动而 API 仍未就绪，用 `docker --context "$DOCKER_CONTEXT" ps -a` 核对原 kind 节点。
仅在已确认的原节点容器存在且停止时启动这些容器，再核对两个 Gateway 的快照与投递指标。
节点本地卷的跨节点迁移取决于实际 StorageClass。

若 VM 重启导致 Gateway 进程重建，先核对接入令牌启用状态、工作区状态、节点身份、完整配置同步与实际 Pod／进程代次。未确认的内存用量不能恢复；按供应商与 PostgreSQL 证据对账。
