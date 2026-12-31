# 用 Helm 安装全新 HiRoute 集群

本 Chart 安装 1 个管理端和 2 个独立 Gateway。选择随包 PostgreSQL 或外接 PostgreSQL，两种模式都使用 TLS、独立迁移/运行身份及外接 TLS Redis。Gateway 始终通过 Direct 向管理端投递用量，使用普通 Deployment 和有界内存队列。先引导数据库、启动管理端并发布 Plan，再验收 Gateway。适用于全新工作区，已有数据库接管、Higress 和证书签发由各自的交付流程负责。

## 环境与输入

- 自动安装入口使用 Python 3.10+、Helm 3.16+、Kubernetes 1.32+ 和支持同版本 API 的 kubectl。使用专用 namespace，每个 namespace 安装一个 release。部署身份需要创建 namespace 内对象及只允许 Management SA 执行 TokenReview 的 ClusterRole 和绑定。Gateway 仅获得显式投射的 Pod 绑定 Token。
- 按[镜像准备与核验](enterprise-container-images.zh-CN.md)提供同一候选提交的 Management、CLI、数据库工具、Console 和 Gateway。默认以 UID/GID 10001 运行 HiRoute 工作负载。确认该用户可读 Console 首页和所有静态资源，且层内包含清单使用的命令。用实际 registry digest 或已经核验并载入各节点的标签。可在 values 设置 `imagePullSecrets` 名称及镜像拉取策略。
- 两个可调度 worker 用于验收双副本分布，调度器优先将 Gateway 分散到不同节点，部署后核对实际节点。PG 与 Management 使用支持 `ReadWriteOnce` 和 `fsGroup` 的独立专用卷。Gateway 的 replay 和 Content 使用相互隔离且有界的 `emptyDir`，不创建 Gateway PVC。
- 随包示例使用仓库[锁定的 PostgreSQL 16.16 镜像](../contracts/management-postgres.v1.json)，平台为 Linux ARM64、发行版为 Alpine，设置 `postgresql.bundled.distribution: alpine`，PostgreSQL UID/GID 为 `70:70`。使用经核验的官方 Debian PostgreSQL 16.16 或更高 16.x 补丁镜像 digest 时，明确改为 `distribution: debian`，对应 `999:999`。Chart 不猜测镜像发行版；初始化容器在访问 TLS 材料和原数据目录前校验实际发行版、镜像内 postgres 账户及进程 UID/GID，任一不符就停止。镜像 digest、发行版与账户检查和实际初始化、重启验证都须通过。随包 PG 为单实例，跨节点存储恢复、备份与高可用需运维验收。
- 外接 PG 先由 DBA 创建专库、schema、迁移身份和运行身份，授予[限定权限](management-postgres.md#roles-and-schema-bootstrap)，启用 PostgreSQL 16.16+ 的 16.x 版本及 TLS。填写证书可验证的 hostname 和 port。Bootstrap 只安装 HiRoute schema，数据库、角色和外接存储由 DBA 管理。
- 两台 Gateway 使用相同的外接 Redis TLS 地址、专用 ACL 用户和独占键前缀。启用会话内容加密时，两台还须使用同一把独立密钥。确认 Redis 的[持久性、ACL 和额度命令](gateway-redis.md)。有限额 Key 仍须先由[独立签发及 provisioner 流程](management-postgres.md#provision-a-limited-key-ledger)在目标前缀建立真实额度账户。缺失、错误账户或 Redis 不确定时沿用现有拒绝与对账契约。

在目标 namespace 预置下列对象。values 只记录对象名、非机密角色名、地址和容量。使用组织的 Secret 管理渠道，从文件导入所需键，避免让凭据进入 Helm release 历史、命令输出或验收日志。

| values 字段 | 已有对象中的键 |
| --- | --- |
| `postgresql.migrationSecret`、`postgresql.runtimeSecret` | 两个 Secret，各自提供 `password`。使用独立的 UTF-8 高熵密码，可带一个 LF 或 CRLF。随包 PG 仅在首次建库时设置账户密码 |
| `postgresql.caConfigMap` | `ca.pem`，来自对应 PG 的 CA |
| `postgresql.bundled.tlsSecret` | 随包模式的 `tls.crt` 和 `tls.key`，证书 SAN 包含 `hiroute-postgres.<namespace>.svc` |
| `management.tlsSecret` | `tls.crt` 和 `tls.key`，证书 SAN 包含 `management.<namespace>.svc` |
| `management.caConfigMap` | 管理端就绪探针和 Gateway 使用的 RPC CA，从 management 阶段起提供 `ca.pem` |
| `management.rootsSecret` | 两份独立的非零 32 字节原始二进制密钥 `protection.key`、`cursor.key` |
| `redis.existingSecret` | Gateway 始终需要的 Redis 连接凭据，含 `password` 和 `ca.pem` |
| `redis.contentEncryption.existingSecret` | 仅在启用会话内容加密时需要。单独的 Secret，键为 `content.key`，用 64 个十六进制字符编码 32 字节密钥 |

Management 只挂载 PG 运行身份。迁移 Job 在引导后通过运行身份执行 probe。随包 PG 初始化容器以选定发行版的 PostgreSQL UID/GID 使用已有密码文件设置两种角色，通过私有 Unix socket 使用本地 peer 管理身份。在线 PG 的 HBA 将数据库与角色作为双引号字面标识符，仅允许专库的两个应用角色通过 TLS/SCRAM 登录。即使专库命名为 `all`，也不会扩展为所有数据库。Gateway 的容器既无 PG 配置也无 PG 密钥。

以[随包 PG](../deploy/helm/hiroute/examples/bundled.yaml)或[外接 PG](../deploy/helm/hiroute/examples/external.yaml)之一为基础，加上[工作负载示例](../deploy/helm/hiroute/examples/workloads.yaml)和实际镜像、Secret 引用、endpoint 的部署 values。禁止同时填写两种 PG 配置。初次分配卷时设置 `postgresql.bundled.storage` 和 `management.storage` 的 `size` 及可选 `storageClassName`；外接 PG 的持久化由 DBA 管理。各服务的 `resources` 可按容量调整。Gateway 的 Replay 和 Content 临时目录各有 512 MiB 独立上限。已创建的持久卷由支持扩容的存储方逐卷扩容并核对绑定，不能通过更换 claim 名称代替数据迁移。

## 运行身份与 Redis 内容加密

从 Chart 0.2.0 起，两个开关彼此独立。可将以下默认配置写入后文的 `SITE_VALUES`，也可以直接省略。

```yaml
securityContext:
  runAsNonRoot: true

redis:
  contentEncryption:
    enabled: false
    existingSecret: ""
```

- `securityContext.runAsNonRoot: true` 将初始化 Job、Management 和 Gateway 固定为 UID/GID 10001。
  设为 `false` 时允许使用镜像默认用户，不强制切换到 root。两种模式均保留 `fsGroup: 10001`、只读根文件系统、禁止提权、移除全部 capabilities 和默认 seccomp 策略。随包 PostgreSQL 继续按镜像发行版使用自身的非 root 账户。
- `redis.contentEncryption.enabled: false` 时，Gateway 不挂载内容密钥，也不传入 `--redis-content-key-file`。Redis 连接始终使用 `rediss://`、密码和 CA。
- 若希望对共享 AgentHistory 的主记录与 prepared 内容使用 AES-256-GCM，将上面的 `enabled` 改成 `true`，并将 `existingSecret` 设为已有独立 Secret 的名称，例如 `hiroute-redis-content-key`。两台 Gateway 会只读挂载同一份密钥。此开关不改变会话采集、上游报文采集或 PostgreSQL 存储策略。

**已有数据的环境**先检查 Management 卷属主、共享 Redis 缓存与密钥。改变 UID 可能使管理卷不可读，变更加密模式或密钥会使旧缓存无法复用。在维护窗口先排空请求，按实际部署约束更新身份与密钥，并确认全部 Gateway 使用相同配置后再开放流量。Gateway 使用滚动更新，新模板在替换 Pod 后生效。

## Management 的 Redis 共享删除消费者

会话删除包含 PostgreSQL 本地擦除、Redis 共享清理和各 Gateway 副本清除三个阶段。默认没有配置 Management 的 Redis 删除身份，原来的本地擦除继续可用，共享清理保持待办。Helm 安装提示与 Management Pod 的 `hiroute.io/shared-deletion: not-configured` 注解会指出这个状态。没有配置消费者不能作为完整删除成功的证据。

为启用共享清理，请 Redis 管理员创建专用账户 `hiroute-management-session` 和独立密码。该账户只允许访问与 Gateway 相同租户前缀下的 `session:*` 键，允许连接所需的 `HELLO`、`SELECT`、`CLIENT SETINFO`，以及现有失效脚本需要的 `EVALSHA`、`SCRIPT LOAD`、`TYPE`、`GET`、`SMEMBERS`、`SET`、`DEL`。禁止授予 `runtime:*`、`quota:*`、其他租户、整库清空或 Redis 管理权限。不要复用 Gateway 的用户名、密码或 Secret，也不要通过扩大 Gateway 权限代替管理端身份。服务端 ACL 是实际权限边界，Chart 只能核对引用是否分离。

通过原有 Secret 管理渠道把账户密码与 Redis CA 放入独立文件，再创建仅含 `password`、`ca.pem` 的 Secret。用户名作为非机密配置写入 values。

```sh
: "${INPUTS:?}" "${KUBE_CONTEXT:?}" "${NS:?}"
kubectl --context "$KUBE_CONTEXT" -n "$NS" create secret generic hiroute-redis-deletion \
  --from-file="password=$INPUTS/redis-deletion.password" \
  --from-file="ca.pem=$INPUTS/redis-ca.pem"
```

将以下内容合入原有的完整 site values，保留原 Redis URL、前缀和 Gateway 凭据。

```yaml
redis:
  url: rediss://redis.example.internal:6379/0
  prefix: "hiroute:enterprise:main:"
  username: hiroute-gateway
  existingSecret: hiroute-redis-gateway
  deletion:
    username: hiroute-management-session
    existingSecret: hiroute-redis-deletion
```

Chart 生成 `deletion_redis` 并沿用同一 URL 和 prefix，Management 以只读方式挂载 `/run/redis-deletion`，文件权限为 0440。Gateway、bootstrap 和 PostgreSQL 不挂载这份凭据。配置不完整、复用 Gateway 用户名或共享凭据 Secret 时渲染失败。连接／操作超时使用 2000／5000 ms，并发上限 8。管理端重新启动后从持久待办继续处理。已有环境应在保留数据和原有配置的前提下更新同版本 release，按照本页升级顺序滚动应用，不能用初装命令覆盖现场。

启用后的 Pod 注解为 `configured`，它只证明部署配置已接通。实际验收仍需发起授权删除，核对 `distributed_cleanup.shared_cleanup_complete` 的真实 Redis 回执和 `replica_cleanup_pending`，最终以 `all_cleanup_complete` 为准。Redis 不可达或 ACL 不足时保持待办并查日志，不得记成已清理。完整提交与重放边界见[会话删除协议](management-session-deletion.md)。

## 一、安装并初始化

在仓库根目录执行[新装脚本](../scripts/enterprise_helm_install.py)。使用一个预先准备好的专用 namespace，release 固定为 `hiroute`。将工作区 `workspace`、两份镜像引用和环境差异写入 `SITE_VALUES`。工作区默认为 `enterprise/main`。用 `PG_VALUES` 选择随包或外接 PG。下例按顺序合并三个文件，已合并成一份完整配置时只需一次 `-f`。

```sh
set -eu
umask 077
: "${KUBE_CONTEXT:?}" "${NS:?}" "${PG_VALUES:?}" "${SITE_VALUES:?}"
CHART=deploy/helm/hiroute
RELEASE=hiroute
k() { kubectl --context "$KUBE_CONTEXT" -n "$NS" "$@"; }
h() { helm --kube-context "$KUBE_CONTEXT" --namespace "$NS" "$@"; }
deploy_hiroute() { python3 scripts/enterprise_helm_install.py --context "$KUBE_CONTEXT" -n "$NS" "$@"; }
deploy_hiroute install -f "$PG_VALUES" -f "$CHART/examples/workloads.yaml" -f "$SITE_VALUES"
```

`install` 先离线渲染完整配置，检查最终服务所需的字段，不创建资源。随后安装数据库阶段并等待就绪，外接 PG 需由 DBA 事先准备好。引导 Job 依次执行 `bootstrap-control`、`bootstrap-observation` 和运行身份 `probe`。Helm 等待 Job 成功后才启动 Management。Job 名为 `hiroute-bootstrap-r<修订号>`，成功后下一次升级移除 Job 及其临时配置。默认执行时限为 600 秒。

每个阶段失败都会停止后续操作。已创建的 release 和卷保留现场。用 `h history "$RELEASE"`、`k get jobs` 和 `k get pods` 定位失败阶段。不要重复安装或删卷重试。首次引导失败且已确认可以重试时，修复原因后按下方维护步骤重跑数据库引导。仅由一个执行者推进同一 release。后两步复用此次安装保存的 values，必须使用同一 Chart 版本。

## 二、发布模型和授权

Management 的 Console 只在 Pod loopback 上监听。通过 [Console 转发、首次发布与员工授权](enterprise-kubernetes.zh-CN.md#首次启动顺序)操作，或使用同一容器内的 `hiroute` 与 `hiroute-management-db`。容器名为 `management`，CLI 工作目录为 `/state/project`，数据库运行配置为 `/run/pg-config/runtime.json`。真实打开 Console、验证登录和静态资源、保存 Native 来源与价格、发布 Plan，并为两次验收请求签发最小权限员工授权。管理端镜像需提供 OpenSSL 3 的 `s_client`。启动与存活探针在回环地址完成 TLS 握手，就绪探针另用管理 RPC CA 校验证书及服务名。TokenReview 和发布在下一阶段验证。

Management 内置 TokenReview 正向缓存 5 秒，最多 1024 个身份，管理端投射令牌读取间隔 1 秒。拒绝和失败不缓存。PG 连接池获取超时固定为 1 秒，连接超时 2 秒。`postgresql.statementTimeoutMs` 仍可按数据库负载调整，默认 10000 毫秒。

## 三、启动 Gateway 并验证 Direct 用量

保持客户端业务入口关闭，只允许受信运维逐 Pod 验收。`gateway` 阶段的 `hiroute-gateway` ClusterIP 使用关闭状态的流量 selector，此时没有匹配的 Pod。Gateway 是普通 Deployment，默认两个副本，使用滚动更新；可通过 `gateway.replicas` 调整副本数。

```sh
deploy_hiroute gateway
k get pods -l app.kubernetes.io/name=hiroute-gateway -o wide
```

核对两个实际 Ready Pod 及其节点分布。分别对这两个 Pod 端口转发并发送受控授权模型请求，按同一 request ID 核对实际发布 digest、上游结果和管理端 PostgreSQL 事实、计费及回执。验收会产生真实供应商费用；缺少价格时保留未知费用。HTTP 成功、TCP 探针和 Ready 状态均不能代替这些记录。管理端同时启用 managed Tier 2 接收，正文采集仍由工作区策略决定，新工作区默认为 OFF。

Gateway 自动异步上报用量，内存队列上限固定为 32 MiB、4096 批，无需在部署配置中设置。进程崩溃、缓冲耗尽以及关闭期间管理端不可达都可能丢失待投递用量。已经提交到 PG 的记录保持持久化和幂等语义；进程内队列不能提供跨进程重放保证。

只有逐 Pod 的模型调用和账务验收通过后才能运行 `serve --accepted`。该参数是操作人对验收结果的确认。脚本会复核 release、两个 Deployment 的就绪状态和关闭中的 Service，但无法代替业务验收。该阶段在 Pod 模板上设置 `hiroute.io/traffic: accepted`，Deployment 滚动替换后由 Service 自动选择 Ready Pod，后续正常替换也会继承该标签，无需手工修改 Pod。

```sh
deploy_hiroute serve --accepted
k get endpointslices -l kubernetes.io/service-name=hiroute-gateway -o wide
```

确认客户端 ClusterIP 指向预期 Ready 副本后开放外部入口。Service selector 只控制普通入口，集群访问策略还需限制绕过入口的 Pod 直连。

### 继续已经写入的阶段

阶段命令报错后，先保持外部入口关闭。用 `h history "$RELEASE"` 确认目标修订号和状态，`h get values "$RELEASE" --revision <修订号> --all` 核对 phase、Management 暂停状态和 bootstrap 开关，再检查 Deployment、Service selector 及 EndpointSlice。仅由一个执行者操作该 release。继续时使用匹配的 Chart 版本和原候选镜像。阶段命令需要读取目标 namespace 的 Job、Deployment、ReplicaSet、Pod、Service 和 EndpointSlice。

- 最新修订为 `deployed` 且已处在命令的目标阶段时，重跑原命令即可。脚本以只读方式复核 release、bootstrap、Deployment rollout 和 Service。`gateway` 要求 selector 关闭且无 endpoint，`serve --accepted` 要求 selector 已开且所有配置的 Gateway 副本均有 Ready endpoint。
- 最新修订为 `failed` 且已记录目标阶段时，先排除故障，再显式执行 `deploy_hiroute gateway --recover` 或 `deploy_hiroute serve --accepted --recover`。脚本以该失败修订的有效 values 重试同一阶段。恢复 `gateway` 时，保留入口关闭，允许补建尚未创建的 Gateway 资源。恢复 `serving` 时，selector 已切换的 Service 允许等待部分完成的 rollout。如果 selector 仍关闭，则先通过完整 rollout 和无 endpoint 检查。
- 每次运行 `serve` 都需要操作人用 `--accepted` 确认该候选已经通过逐 Pod 请求和 PG 回执验收。已经切换到 `serving` 也不能代替这项确认。如果验收未知或失效，维持外部停流。由运维明确恢复到关闭阶段并重新验收后，再运行开流命令。

如果最新修订未记录目标阶段、处于 pending、Chart 版本不匹配、存在未完成的引导，或者实时资源与该阶段的入口条件不符，先核实集群现场及 Helm 历史。旧阶段仍是 `deployed` 时，排除故障后使用原推进命令。跨版本操作使用完整核对后的 values，并按下节升级流程单独处理。

### Gateway 资源

常规单工作区配置只需镜像、拉取策略、副本数和资源。此例沿用默认资源，可省略除镜像之外的字段。

```yaml
gateway:
  image: registry.example.com/hiroute/gateway:qualified
  imagePullPolicy: IfNotPresent
  replicas: 2
  resources:
    requests: {cpu: 100m, memory: 128Mi}
    limits: {cpu: "2", memory: 1Gi}
```

### 多业务网关与多 Workspace 编排

在「集群管理」中选择工作区，进入「模型」配置该网关使用的上游模型和端点。节点实例页会显示是否已配置网关测试端点。未配置时仍可测试上游接入，「模型映射」中不会显示网关测试按钮。总览按最近 60 秒联系的节点计数，滚动更新期间可能短暂包含旧 Pod，开流前仍需核对 Kubernetes 就绪状态。

创建工作区时可一并绑定服务账号。绑定冲突会回滚创建，解决冲突后可以用原 ID 重试。解绑前先停止新流量并排空请求。在确认期间如账号已重新绑定，控制台会保留新绑定并提示重新核对。

同一套 Management 和 PostgreSQL 可以通过顶层列表 `gateways` 管理多个相互隔离的业务网关（1 个业务网关 = 1 个 `Workspace` = 1 组独立的 `ServiceAccount`、`Service`、`Deployment` 和 `PodDisruptionBudget`，命名为 `hiroute-gateway-<name>`）。`gateways` 为空或省略时保持原有单 `hiroute-gateway` 渲染不变。

```yaml
workspace: enterprise/main
postgresql:
  poolMaxSize: 16
gateways:
  - name: main
    workspace: enterprise/main
    replicas: 2
    redis:
      username: hiroute-gw-main
      existingSecret: hiroute-redis-main
  - name: support
    workspace: enterprise/support
    replicas: 2
    traffic: closed # 新接入网关可在 phase=serving 下独立保持闭流验收，通过后移除此项或改为 accepted
    redis:
      username: hiroute-gw-support
      existingSecret: hiroute-redis-support
```

- **统一 Redis 根前缀与分域 ACL**：所有网关共用顶层 `redis.prefix`（如 `hiroute:enterprise:main:`），由 `workspace_id` 派生键域配合各网关独立的 `redis.username` / `redis.existingSecret` 实现隔离，确保 Management 的共享删除与过期额度清理覆盖全部活跃 Workspace。
- **动态工作负载绑定**：Chart 为每个条目创建独立 ServiceAccount（默认 `hiroute-gateway-<name>`，也可通过 `serviceAccount` 指定），并将与顶层 `workspace` 匹配的条目写入 `sync.json` 的 `gateway_service_account` 供启动自动回填。新增的非默认 Workspace 需在 Console「集群管理」中创建并绑定对应的 `(namespace, service_account)`。
- **在线网关测试与监控**：Chart 自动在 `sync.json` 生成 `test_gateway_origins`（`workspace -> http://hiroute-gateway-<name>.<namespace>.svc:8317`，设 `testGatewayOrigin: ""` 可显式关闭），并为 Pod 打上 `hiroute.io/gateway: <name>` 标签，Prometheus 发现规则自动将其附加为 `gateway` 标签。
- **安全约束**：渲染时强制校验 `name`、`workspace` 与 `serviceAccount` 唯一、禁止在 `phase=gateway` 下将单组 `traffic` 设为 `accepted`，并禁止复用 PG、Management 或删除凭据 Secret。网关不能使用管理端的 `hiroute-management` ServiceAccount。新增业务网关与扩缩容由 Helm 编排。下线某一组时，先将该项设为 `traffic: closed` 并单独升级，验证该 Service 已无 endpoint，确认在途请求和待投递用量已排空后再从列表移除该项、等待旧 Pod 退出，最后在 Console 解绑 SA 并归档 Workspace。列表为空会恢复单网关部署，不能用清空列表表示全部网关停机。

`serve --accepted` 会逐组核对 release 中的 Workspace、ServiceAccount、镜像、副本数和 selector，并验证每个 Ready Pod 的 ReplicaSet 属于该 Deployment。Service 开流后的 Ready endpoint UID 必须与这些 Pod 完全一致，数量相同但指向另一组节点也不能通过。`traffic: closed` 的网关继续保持无 endpoint，脚本按网关名称分别报告开流与闭流状态。若核验失败，先修正实际资源与保存的 values，再按当前阶段重试。

认证控制面模式在启动时用 Rust `available_parallelism()` 读取进程可用并行度，考虑操作系统可见的 CPU 限制，最多 255 个 HTTP 监听线程。探测失败回退到 2。CPU request 不是线程数。未设置 CPU limit 时可能使用节点可见并行度。资源变化后重启进程重新计算。

### 用量指标与 Prometheus 采集

认证控制面模式下，每个 Gateway Pod 自动在 `0.0.0.0:9317` 提供 `GET /metrics`。该端口名为 `usage-metrics`，业务 Service 只开放 8317。指标端口无需认证，部署前应通过有效的网络策略限制访问来源，只允许可信采集端连接。即使未启用下方的采集配置，也要保护 9317。按 Pod 发现时保留 `namespace`、`pod`、`pod_uid` 和 `instance` 标签。

观察 `hiroute_usage_queue_batches`、`hiroute_usage_queue_bytes`、`hiroute_usage_oldest_batch_age_seconds`、`hiroute_usage_retries_total`、`hiroute_usage_rejected_total`、`hiroute_usage_producer_dropped_total`、`hiroute_usage_dropped_total` 和 `hiroute_usage_last_ack_timestamp_seconds`。这些指标与同 ID 的 PG 记录共同用于确认投递情况，不能将空队列单独解释为没有丢失。

可选的顶层 `monitoring` 默认关闭。启用后，Chart 在 `gateway` 和 `serving` 阶段生成 `hiroute-usage-monitor` ConfigMap 和限当前 namespace 的 Pod 发现权限，供已有 Prometheus 使用。这个开关只控制采集配置和授权，用量上报及指标监听始终运行。

```yaml
monitoring:
  enabled: true
  serviceAccount: prometheus
  namespace: monitoring
```

**从旧版配置迁移到 Chart 0.3.0**　将原 `gateway.directUsage.monitoring` 的三个值移到顶层 `monitoring`。删除整个 `gateway.directUsage`，包括 `metricsPort`、`maxBufferBytes` 和 `maxBufferBatches`。原来未配置采集时可省略顶层 `monitoring`。旧分组会被 schema 拒绝。升级时传入完整的更新后 values 文件，避免 `--reuse-values` 带回旧字段。同步更新镜像和清单，调整写死端口的采集任务及网络策略。使用具名端口发现的任务可在滚动期间跟随每个 Pod 的实际端口。回滚时一并恢复匹配的旧版配置及镜像。

将 ConfigMap 的 `prometheus.yaml` 中的 `scrape_configs` 合并到采集端的现有配置，并加载 `rules.yaml`。同 namespace 的独立采集端也可以把 ConfigMap 挂到 `/etc/hiroute-usage`，使用 `--config.file=/etc/hiroute-usage/prometheus.yaml`。跨 namespace 的采集端需要通过原有配置管理流程复制这两份配置，不能跨 namespace 直接挂载 ConfigMap。Chart 不安装采集进程，也不修改已有 Prometheus／Alertmanager。配置完成后检查 `/targets` 中每个 Gateway 对应的 target 均为 UP，规则页已加载五条告警，并验证告警渠道能实际送达。

| 告警 | 判据 | 处理方向 |
| --- | --- | --- |
| `HiRouteUsageProducerDropped` | 过去 5 分钟生产者队列出现新丢失 | 按通道检查执行、关联或原生续接的生产者队列，结合供应商记录核对缺口 |
| `HiRouteUsageDropped` | 过去 5 分钟 Direct 队列丢弃记录增加 | 查积压、内存上限和退出记录，按上游凭证对账 |
| `HiRouteUsageRejected` | 过去 5 分钟接收拒绝增加 | 查工作区、进程／配置确认及管理端日志 |
| `HiRouteUsageBacklog` | 最旧记录超过 30 秒且队列非空，持续 2 分钟 | 查 Management／PG，替换 Pod 前先排空 |
| `HiRouteUsageScrapeUnavailable` | 抓取失败、指标缺失或发现不到 target，持续 2 分钟 | 查监听、发现权限、网络和采集进程 |

阈值是初始运维值，可在采集端按上报延迟目标调整。采集间隔为 15 秒。两个采样点之间进程丢失的尾部及首次采样之前的 counter 增量无法由这些规则完整计数。采集端自身故障需要外围健康监控。更新配置后用 `promtool check config`、`promtool check rules` 校验，并运行 [规则场景](../deploy/helm/hiroute/tests/usage-rules.test.yaml)。场景引用同目录的 `rules.yaml`，应将实际渲染的文件与场景复制到一个独立验证目录再执行 `promtool test rules usage-rules.test.yaml`；场景默认 namespace 为 `hiroute-system`。

## 升级、回滚与凭据轮换

**从旧预览版升级**时，先备份并验证数据库恢复能力。先更新 Gateway，再更新 Management。新版 Gateway 能读取旧版已排序的决策 Key 列表，旧版 Gateway 可能拒绝按管理员顺序下发的新列表。仅租约变化时，新管理端会将加密的租约信息与对应的完整快照关联。历史完整快照保持原样。写入这种记录后，不能只回退到不认识该格式的管理端镜像。备份必须包含完整版本和所有被引用的材料，详见[快照存储与升级](management-gateway-sync.md#lease-only-storage-and-rollout)。

**从 Chart 0.3.x 迁移到 0.4.0** 时先检查自定义值。移除 `gateway.listenerWorkerThreads`、`gateway.replaySizeLimit`、`gateway.contentSizeLimit`、`management.tokenReviewCache`、`postgresql.acquireTimeoutMs`、`postgresql.connectTimeoutMs` 和 `bootstrap.runId`。旧字段会被 schema 拒绝。旧环境如果关闭了认证缓存或自定义过容量，请先评估新默认值。跨版本升级请传入核对后的完整 values 和明确的阶段，不要复用包含旧字段的 values。此次配置精简本身不需要迁移 PG 表。

新装脚本自动管理阶段。直接使用 Helm 时，初装默认只准备数据库，升级须保留或明确传入 `phase`，以免意外撤下在用的服务。维护可使用 `phase=database|management|gateway|serving`、`bootstrap.enabled` 和 `bootstrap.activeDeadlineSeconds`。只有数据库阶段或暂停的 Management 可以引导。首次安装不能直接开流。下例仅用于首次数据库阶段失败后的重试。确认 Chart 版本匹配、新装使用的 values 已核对，且没有运行中的 Management、Gateway 或上一个引导任务。用完整的原新装 values 显式重试，以免 Helm 从前一个成功修订合并配置。

```sh
h upgrade "$RELEASE" "$CHART" -f "$PG_VALUES" -f "$CHART/examples/workloads.yaml" -f "$SITE_VALUES" \
  --set phase=database,bootstrap.enabled=true --wait --wait-for-jobs --timeout 15m
h upgrade "$RELEASE" "$CHART" -f "$PG_VALUES" -f "$CHART/examples/workloads.yaml" -f "$SITE_VALUES" \
  --set phase=management,bootstrap.enabled=false --wait --timeout 15m
```

已有工作区升级时按下列顺序操作。多 Workspace 版本对已有数据库先执行完整的暂停迁移流程，不能只替换 Management 镜像后直接开流。准备一份 `UPGRADE_VALUES` 文件，逐项保留已部署的数据库地址、database/schema、角色、Secret/CA 引用、工作区、网关列表、副本数、资源、Redis 前缀、内容密钥和卷引用，并填入本次匹配的镜像。移除旧 schema 不接受的字段。需要在最终阶段恢复开流的条目应省略显式 `traffic: accepted`，由阶段决定入口状态，原本需要闭流的条目保留 `traffic: closed`。此完整配置替代新装示例文件，避免从示例或 Chart 默认值覆盖现有设置。

1. 保存匹配的旧镜像 digest、部署 values、PG 备份和 Management 持久卷信息。先关闭外部入口及其他业务入流，保留当前 Pod。排空在途请求和 Direct 队列并核对 PG 回执，然后单独升级到 `phase=gateway`，保持 Management 运行和 bootstrap 关闭。核对 ClusterIP 的关闭 selector 和空 EndpointSlice，确认 Gateway 无剩余业务请求或待投递用量。Management 不可达时，以实际回执为准。
2. 确认关流和排空后，用一次独立 Helm upgrade 设置 `phase=gateway,management.paused=true,management.gatewayDrained=true,bootstrap.enabled=false`。这个确认仅用于本次维护。Chart 在暂停期间将 Management 和全部 Gateway Deployment 的目标副本数设为零，保留 Service、持久卷和配置中的单组或各组 `replicas`。等待旧 Gateway、Management Pod 和数据库会话全部退出。
3. 用新候选 Management 镜像和同样的暂停参数执行下一次 upgrade，改为 `bootstrap.enabled=true` 并使用 `--wait --wait-for-jobs`。按迁移时长设置 `bootstrap.activeDeadlineSeconds`，Helm 的 `--timeout` 应留出更长时间供资源更新和等待。Management 和全部 Gateway Deployment 在引导期间均无需 Ready Pod，Job 即使超过 300 秒的 Gateway 快照租约也可完成。以当前修订号的 Job Complete 和运行身份 probe 为迁移关卡。失败后保持停流和暂停，确认失败原因及 Job、数据库会话状态后再决定重试。
4. 以 `phase=gateway,management.paused=false,management.gatewayDrained=false,bootstrap.enabled=false` 恢复 Management 和配置中的 Gateway 副本数。Gateway 等 Management 发出有效租约后恢复 Ready。核对配置、TLS、发布和用量接收，必要时在关闭阶段滚动更新 Gateway。重验每个副本的新请求、计费及 PG 回执，通过后执行 `deploy_hiroute serve --accepted`，复核 Service 后再开放外部入口。

完成上述第 1 步的入口关闭和业务排空后，可以使用下面的维护命令。`UPGRADE_VALUES` 必须是已核对的完整配置；每次命令都覆盖当前阶段的暂停和 bootstrap 开关。第一个命令完成后先确认所有旧 Pod 和数据库写会话已退出，再执行第二个命令。

```sh
: "${UPGRADE_VALUES:?}"
h upgrade "$RELEASE" "$CHART" --reset-values -f "$UPGRADE_VALUES" \
  --set phase=gateway,management.paused=true,management.gatewayDrained=true,bootstrap.enabled=false \
  --wait --timeout 15m
# 核对旧 Management 和全部 Gateway Pod 已退出，再执行迁移。
h upgrade "$RELEASE" "$CHART" --reset-values -f "$UPGRADE_VALUES" \
  --set phase=gateway,management.paused=true,management.gatewayDrained=true,bootstrap.enabled=true \
  --wait --wait-for-jobs --timeout 15m
# 核对本修订 bootstrap Job Complete 和运行身份 probe 成功后，恢复闭流工作负载。
h upgrade "$RELEASE" "$CHART" --reset-values -f "$UPGRADE_VALUES" \
  --set phase=gateway,management.paused=false,management.gatewayDrained=false,bootstrap.enabled=false \
  --wait --timeout 15m
```

迁移 Job 使用本次 Management 镜像中的数据库工具，依次执行 `bootstrap-control --runtime-role <运行角色>`、`bootstrap-observation --runtime-role <运行角色>`，最后使用已有运行身份执行 `probe`。控制库引导负责工作区目录等控制面 schema，观测库引导负责观测 schema 和受支持的旧 Tier 2 登记兼容。已有手工兼容记录同样走此入口核验，不能以未报错的旧运行进程代替迁移结果。任一步失败都会阻止 Job 完成，维持暂停状态排查并保留数据库、卷和备份。闭流恢复后，按第 4 步验收每一组，再运行 `deploy_hiroute serve --accepted`。

回退镜像前，以运行身份执行[目标版本检查](management-postgres.md#roles-and-schema-bootstrap)，使用目标二进制的实际控制 schema 版本。Helm revision 不会回退 PG 或 Redis 数据。兼容性检查失败时维持停流，按[备份恢复手册](management-pg-recovery.md)协调恢复和重新授权。避免 Helm 自动回滚跨过迁移和开流步骤。

已保留的 PG 卷不能只修改 `distribution` 来切换 Alpine 与 Debian。改变运行 UID/GID 前，先由数据库和存储所有者完成停写、备份与恢复核验，并明确迁移卷内属主及匹配镜像。发行版或账户校验失败时保留卷，不能删库重建。

PG 密码轮换须由 DBA/受控 PG 管理身份更新真实角色，并同步更新对应 Secret，随后替换 Management 池并再次 probe。随包 PG 启动时把平台签发的证书与密钥复制到内存卷，以经校验的 PostgreSQL UID/GID、模式 0600 供 postgres 读取，换证窗口需重启 PG Pod。Management 的 RPC 证书按当前投射及热加载契约轮换，兼容旧 CA 的信任次序按平台约定执行。Redis 认证、加密材料与额度由各自生命周期管理，保留历史数据和相应密钥，禁止用替换键前缀或重置账户跳过对账。

## 卸载与留卷

先关闭入口、排空请求和待投递用量并保全证据及备份，记录 PV/PVC UID、reclaim policy、PG、Redis 和 Management 根密钥。Management 和随包 PG 新建的 PVC 带 `helm.sh/resource-policy: keep`。预置 PVC 和密钥由各自所有者管理。卸载命令为 `h uninstall "$RELEASE"`。卸载前在隔离集群核验使用的 Helm/Kubernetes 版本确实保留这些 PVC，生产卷建议使用 `Retain` PV 并保有独立已验证备份；卸载后逐个核对绑定与数据。保留 namespace 与持久卷，namespace 删除会删除其中的 PVC。

重新建 release 时，用 `management.storage.existingClaim` 和 `postgresql.bundled.storage.existingClaim` 明确引用原卷。Gateway 新 Pod 的 replay、Content 和待投递队列不会从旧 Pod 恢复；共享 Redis 及已提交 PG 记录沿用各自的数据生命周期。保留原密钥、工作区及控制代，并核对授权和发布后重新验收。

## 离线检查与新装验收

从仓库根目录，在无集群连接的环境运行以下命令，使用已有 Helm 和真实格式的非机密引用。离线回归仅渲染和读取清单，不拉取镜像。渲染通过后，还要用实际 digest、模板中的 UID/GID 和环境变量运行初始化容器，验证空卷初始建库、同卷重复引导、TLS 服务启动以及迁移/运行角色登录；故意将 `distribution` 与实际镜像设为不匹配时，应在触及 TLS 和数据目录前失败。

```sh
python3 scripts/test-enterprise-helm.py
python3 scripts/test-enterprise-helm-install.py
helm lint deploy/helm/hiroute --strict --kube-version 1.32.0 \
  -f deploy/helm/hiroute/examples/bundled.yaml
helm template hiroute deploy/helm/hiroute --namespace helm-review --kube-version 1.32.0 \
  -f deploy/helm/hiroute/examples/external.yaml
```

正式验收需绑定候选源码 SHA、镜像 digest、Kubernetes/Helm 版本及目标架构。在独立新装环境分别覆盖随包及外接模式。记录两个不同修订号的 bootstrap、非 root Console、错误 CA/同一角色等拒绝、Management/PG 持久卷与 Gateway 工作节点分布、TokenReview、gateway 阶段无客户端 endpoint、正常来源与额度、两台真实请求及对应 PG 用量与计费。另验收 Direct 队列上限、管理端短时不可达、优雅排空和进程替换后的丢失边界。随包模式另核对 PG 无明文或远程管理员访问，重启后保留数据库并探测运行身份。以升级和卸载留卷辅助验收。成功渲染不能替代这些产品证据。
