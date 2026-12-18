# 在 Kubernetes 启动 HiRoute 集群

本页用原生 Kubernetes 清单从空工作区启动 **1 个管理端和 2 个 Gateway**，连接已有 PostgreSQL 和 Redis。Gateway 通过 gRPC/TLS 主动同步配置，并通过 Redis 共享跨副本状态。部署使用 `kubectl`，启动后即可在集群内或通过端口转发访问，Higress 可后续接入。

已有 kind 集群可参考[本机启动命令](#本机-kind-启动命令)，其他已有部署见[查看运行状态](#查看运行状态)。首次部署依次执行下面各节；集群对象、容器命令、参数、挂载和端口均在[部署清单](../deploy/kubernetes/)里。

## 准备环境

在有支持 `wait --for=create` 的 `kubectl`、Bash、OpenSSL 和 Python 3 的终端，从**包含本页和部署清单的提交**运行。准备以下输入：

- 一个可用的 Kubernetes 集群和默认动态 StorageClass，支持 `ReadWriteOnce` 及 `fsGroup: 10001` 卷权限设置。示例给管理状态和每个 Gateway WAL 各申请 1 GiB。若没有默认类，在管理 PVC 和 Gateway 的 `volumeClaimTemplates` 填入实际 `storageClassName`。双副本验收需要两个可调度 worker，并核对实际分布。
- 可从集群访问的 PostgreSQL 16（16.16 或已支持的更高补丁版本），启用 TLS。示例数据库为 `hiroute_enterprise`，schema 为 `hiroute`，迁移身份为 `hiroute_migration`，运行身份为 `hiroute_runtime`。DBA 先创建专库、schema 和角色，按 [PG 权限说明](management-postgres.md#roles-and-schema-bootstrap)授予权限。
- 可从两个 Gateway 访问的 TLS Redis、独立的 Gateway ACL 用户及专用键前缀。示例使用 DB 0、用户 `hiroute-gateway` 和前缀 `hiroute:enterprise:main:`。按部署实际调整，两个副本使用同一组设置。[Redis 接入契约](gateway-redis.md)
- Linux 管理镜像和 Gateway 镜像，架构匹配节点。管理镜像提供 `/usr/local/bin/hirouted`（来自 `hiroute-daemon`）、`hiroute`、`hiroute-management-db` 和 `/opt/hiroute/console`；Gateway 镜像里的同名程序来自 `hiroute-gateway`。使用可拉取的内部镜像，或先把本地镜像加载到 kind 的所有节点。[构建、核验与加载命令](enterprise-container-images.zh-CN.md)
- 平台证书服务提供管理端服务证书链和配套私钥，SAN 包含 `management.hiroute-system.svc`。准备管理 RPC、PG、Redis 各自使用的 CA 信任包。证书服务签发并续期，将配套的证书链和私钥更新到 Secret。管理端热加载投射的证书对，Gateway 按 CA 和服务名验证。[TLS 挂载契约](management-gateway-sync.md#deployment-inputs)

以下命令用于**首次安装**，namespace 为 `hiroute-system`，工作区为 `enterprise/main`。修改 namespace 时同步更新各资源的 namespace、集群级 RBAC 名称与绑定、服务 DNS、TokenReview 允许范围和证书 SAN；修改工作区时要同步修改管理端和 Gateway 参数。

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
| `rpc-ca.pem`、`tls.crt`、`tls.key` | 平台证书服务。Gateway 挂载 CA，管理端挂载服务证书链与叶证书私钥 |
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
k create secret generic hiroute-redis-gateway \
  --from-file="password=$INPUTS/redis-gateway.password" --from-file="ca.pem=$INPUTS/redis-ca.pem"
k create secret generic hiroute-redis-content-key --from-file="content.key=$INPUTS/redis-content.key"
```

Gateway 将独立的 `hiroute-redis-content-key` Secret 挂载到 `/var/run/hiroute/redis-content`，
通过 `--redis-content-key-file /var/run/hiroute/redis-content/content.key` 默认启用共享历史加密。
两个副本必须使用同一密钥。已有明文缓存启用加密或更换密钥时，旧历史将无法复用，仍按原有效期过期或显式删除；
升级前按[Redis 内容加密契约](gateway-redis.md)安排接续与密钥保管。

若证书服务已在该 namespace 维护名为 `hiroute-management-tls` 的 Secret，直接使用它。若由平台交付文件，则首次导入：

```bash
k create secret tls hiroute-management-tls --cert="$INPUTS/tls.crt" --key="$INPUTS/tls.key"
```

## 首次启动顺序

先将清单复制到独立部署目录，并替换为实际镜像和服务端点。下面固定使用前述数据库、schema、角色和 Redis ACL 示例值；使用其他名称时，同时修改部署副本中的 JSON、Job 参数和 Redis ConfigMap。

```bash
export MANAGEMENT_IMAGE='registry.example.com/hiroute/management:替换为已构建版本'
export GATEWAY_IMAGE='registry.example.com/hiroute/gateway:替换为已构建版本'
export PG_HOST='替换为PG证书覆盖的DNS名称'
export REDIS_HOST='替换为Redis证书覆盖的DNS名称'
export MANIFEST_DIR="$(mktemp -d "${TMPDIR:-/tmp}/hiroute-deploy.XXXXXX")"
for file in bootstrap management gateway; do
  sed -e "s|example.invalid/hiroute/management:REPLACE_WITH_MATCHING_BUILD|$MANAGEMENT_IMAGE|g" \
      -e "s|example.invalid/hiroute/gateway:REPLACE_WITH_MATCHING_BUILD|$GATEWAY_IMAGE|g" \
      -e "s|postgres.example.internal|$PG_HOST|g" \
      -e "s|redis.example.internal|$REDIS_HOST|g" \
      "deploy/kubernetes/$file.yaml" > "$MANIFEST_DIR/$file.yaml"
done

k apply -f "$MANIFEST_DIR/bootstrap.yaml"
k wait --for=condition=complete job/hiroute-management-bootstrap --timeout=5m
k logs -l job-name=hiroute-management-bootstrap --prefix=true --tail=-1
k apply -f "$MANIFEST_DIR/management.yaml"
k rollout status deployment/hiroute-management --timeout=3m
```

初始化 Job 依次执行 `bootstrap-control`、`bootstrap-observation` 和运行角色的 `probe`。
`bootstrap-observation` 包含 Gateway Sync schema 初始化，为默认关闭的采集策略准备字段。
升级已有数据库时，在旧管理端停机后，用匹配的新构建和现有迁移角色完成同一 schema
准备，再启动新管理端。已有恢复操作须在 schema 升级前完成。
Job 使用 `backoffLimit: 3`，完成或最终失败后 300 秒由 TTL 控制器清理，先保存日志和结果。
同名已完成 Job 再次 apply 不会重新执行，且 Pod 模板不可变。升级需要重跑时，先确认该 Job 已终止，
保存结果后删除该 Job，再应用更新后的 bootstrap 清单并等待成功；运行中的 Job 应先等待终止。
TTL 清理后重新 apply 会创建新 Job，重复执行相同 schema 的 bootstrap 使用已有数据库状态，仍须核对最终 `probe`。
管理容器首次运行 `hiroute console init --mode loopback --port 5838`，随后以前台进程 `hirouted --role management` 启动。完整命令见 [bootstrap.yaml](../deploy/kubernetes/bootstrap.yaml) 和 [management.yaml](../deploy/kubernetes/management.yaml)。

三个工作负载均使用 UID/GID `10001:10001`、`fsGroup: 10001`、RuntimeDefault seccomp、只读根文件系统，
禁用权限提升并移除全部 Linux capabilities。`/tmp` 使用单独的可写 `emptyDir`，Secret 和 Gateway 投射身份卷的模式为 `0440`。
管理进程在 `/state` 下创建并保护自己的私有子目录，PVC 挂载根由存储驱动通过 fsGroup 提供组写权限。
管理状态与 WAL PVC 使用 `fsGroupChangePolicy: OnRootMismatch`，卷根权限满足要求时，kubelet 跳过递归改权限，
使应用创建的私有文件在重挂载后保持原模式。若由 CSI 驱动直接设置挂载组，请核对该驱动在重挂载时保留私有权限。
从旧的 root 部署升级时，先停止相关进程，由存储管理员将现有管理状态和 WAL 应用文件的 UID/GID 迁移为
`10001:10001`，保留私有目录 `0700` 和私有文件 `0600`。确认卷根为组 `10001`、具备组读写执行及 setgid
（例如 `2770`），再核对应用目录可读写。fsGroup 不会替应用迁移旧文件的所有者。

管理端和 Gateway 的 CPU 上限均为 2 核、内存上限均为 1 GiB。Gateway 的内存上限为内部缓冲留出余量，
仍须按实际并发与请求大小核验容量。管理端 readiness 目前使用 7443 端口的 TCP 连接，
生产管理 RPC 仅提供 TLS gRPC 服务，未注册专用非 TLS HTTP 或 gRPC health 服务；TCP 成功只说明监听端口可连接，
业务就绪仍须通过发布版本、Gateway 同步和持久 ACK 验证。
Gateway readiness 使用 `/_hiroute/ready`，liveness 使用 TCP 监听端口，避免外部 Redis 或配置快照失效引起反复重启。
Gateway `preStop` 先等待 10 秒供 kube-proxy/Ingress 端点摘除，再由 SIGTERM 进入 `GATEWAY_DRAINING`；
该等待计入 130 秒终止宽限期，为 SIGTERM 后保留原先的 120 秒预算。
该预算需要覆盖最长已接收请求、两个各 5 秒的本地/上报窗口和监听器关闭，长流部署应据实际请求时限增大宽限期。`PodDisruptionBudget` 要求至少一个可用 Gateway，节点维护前应核对其状态，
Pod 接管继续遵守 WAL holder 流程。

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

然后启动 Gateway。每个 Pod 通过 downward API 取得自己的 Pod UID，通过投射的短期 ServiceAccount Token 连接管理服务。两个副本各自挂载 WAL PVC，配置快照驻内存。完整参数见 [gateway.yaml](../deploy/kubernetes/gateway.yaml)。

```bash
k apply -f "$MANIFEST_DIR/gateway.yaml"
for pod in hiroute-gateway-0 hiroute-gateway-1; do
  k wait --for=create "pod/$pod" --timeout=2m
  k wait --for=condition=Ready "pod/$pod" --timeout=5m
done
k get pods -l app.kubernetes.io/name=hiroute-gateway -o wide
k get pvc
```

Gateway 清单使用匹配构建的 `--tier2-managed-content`、`--tier2-content-directory`
和 `--tier2-timeout-ms`，只在独立 content `emptyDir` 上准备发送端。新工作区的正文采集
默认为 OFF，首次部署无需变更工作区采集策略。现有 StatefulSet 的容器参数变更需要替换
Pod。先封闭业务入口及直连调用，停止旧接收器并确认其数据库会话已退出，确认旧 WAL
写入者终止且原 PVC 已无挂载者，再接纳保留 PVC 上的新 Pod UID 和新 producer 登记。
保留旧 producer 历史并核验后再恢复流量。

**开放业务流量前还有一步。** 此时管理端处于 sync-only 阶段。按[首次 WAL 登记指南](enterprise-wal-registration.zh-CN.md)采集两个真实 Pod/PVC 和各自的三流 producer，挂载 `usage_authority_file` 并重启管理端，核对两个 Gateway 的实际发布版本，再分别直连两台 Gateway 发受控验收请求，并核对对应的持久 ACK 和计费收据。将启用上报后的配置与挂载保存在实际部署源中。以后重启时使用这份最终配置。需要无人值守登记时按 [自动登记与热刷新](enterprise-wal-registration.zh-CN.md#4-启用自动登记与热刷新) 配置受信执行器。

使用受限供应商 Key 时，另需准备独立的额度签发工具并完成[预算开账](management-postgres.md#provision-a-limited-key-ledger)，并为企业预算查询挂载独立的[只读 Redis 账户](management-gateway-sync.md#deployment-inputs)。这些操作与签发员工凭据各自独立。

## 查看运行状态

已有部署在一个终端中指定目标 kubeconfig、`KUBE_CONTEXT`、`NS`，再执行以下命令。首次安装可沿用前面设置的值。

```bash
: "${KUBE_CONTEXT:?请指定已部署集群的 context}" "${NS:?请指定现有 namespace}"
k() { kubectl --context "$KUBE_CONTEXT" -n "$NS" "$@"; }
k get deployments,statefulsets,pods,pvc -o wide
for pod in hiroute-gateway-0 hiroute-gateway-1; do
  k exec "$pod" -c gateway -- curl -fsS http://127.0.0.1:8317/_hiroute/ready
  k exec "$pod" -c gateway -- curl -fsS http://127.0.0.1:8317/_hiroute/redis
done
```

预期管理端 `1/1`、Gateway `2/2`，两个 readiness 响应均为 HTTP 200，发布版本与摘要与管理员实际发布相符，Redis 状态为 `healthy`。新进程取得首份有效快照前返回 503。若长时间没有就绪，先查 `k logs job/hiroute-management-bootstrap`、`k logs deployment/hiroute-management -c management` 和 `k logs hiroute-gateway-0 -c gateway`，对照 PG 证书名、RPC CA、SA/audience、Plan 发布和 PVC 绑定状态。

需要从本机访问模型接口时，可转发 Gateway Service：

```bash
k port-forward service/hiroute-gateway 18317:8317
```

转发后在另一个终端用获授权的员工凭据访问 `http://127.0.0.1:18317/v1/models`。要验证 A→B 接续时，分别转发两个具体 Pod，明确每个请求的目的副本。

## 已有集群的日常启动与重启

在现有 namespace 中先查询工作负载。管理端重启使用当前 Deployment 配置，其 PVC、Secret 和 WAL 授权应持续保留：

```bash
k rollout restart deployment/hiroute-management
k rollout status deployment/hiroute-management --timeout=3m
```

Gateway StatefulSet 使用 `OnDelete`。更换 Pod 会更换 UID，需要按 [WAL holder 接管流程](enterprise-wal-registration.zh-CN.md)围栏旧实例并更新授权；直接缩放副本或重建 namespace 会影响接管和计费。

### 本机 kind 启动命令

以下命令用于已经创建的本机 kind 集群。将变量设为该环境实际使用的 Colima profile、
kubeconfig、context、namespace 和 Docker context。若使用其他容器运行时，按其流程恢复原集群。

```bash
: "${COLIMA_PROFILE:?指定原 Colima profile}" "${KUBECONFIG:?指定原 kubeconfig}"
: "${KUBE_CONTEXT:?指定原 context}" "${NS:?指定原 namespace}"
colima start "$COLIMA_PROFILE" --activate=false --ssh-config=false
kubectl --context "$KUBE_CONTEXT" -n "$NS" get nodes
kubectl --context "$KUBE_CONTEXT" -n "$NS" get deploy,sts,pods,pvc -o wide
for pod in hiroute-gateway-0 hiroute-gateway-1; do
  kubectl --context "$KUBE_CONTEXT" -n "$NS" exec "$pod" -c gateway -- \
    curl -fsS http://127.0.0.1:8317/_hiroute/ready
done
```

从本机访问 Gateway 时，在另一终端使用相同的 kubeconfig、context 和 namespace，保持以下转发运行。
模型接口位于 `http://127.0.0.1:18317/v1`，使用实际员工凭据。

```bash
kubectl --kubeconfig "$KUBECONFIG" --context "$KUBE_CONTEXT" -n "$NS" \
  port-forward pod/hiroute-gateway-0 18317:8317
```

如果 VM 已启动而 API 仍未就绪，用 `docker --context "$DOCKER_CONTEXT" ps -a` 核对原 kind 节点。
仅在已确认的原节点容器存在且停止时启动这些容器，再核对两个 Gateway 的快照和 WAL 登记。
节点本地卷的跨节点迁移取决于实际 StorageClass。

若 VM 重启导致 Gateway 进程重建，恢复模型流量前按[重启与接管](enterprise-wal-registration.zh-CN.md#5-接管撤销与异常恢复)核对新 producer 和实际 holder，并保留旧 WAL。
