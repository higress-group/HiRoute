# 用 Helm 安装全新 HiRoute 集群

本 Chart 安装 1 个管理端和 2 个独立 Gateway。选择随包 PostgreSQL 或外接 PostgreSQL，两种模式都使用 TLS、独立迁移/运行身份及外接 TLS Redis。先引导数据库、启动管理端并发布 Plan，再启动 Gateway。两台 Gateway 的真实请求、计费收据及持久 WAL ACK 均通过验收后，才开启客户端 Service。适用于全新工作区，已有数据库接管、Higress 和证书签发由各自的交付流程负责。

## 环境与输入

- 使用 Helm 3.16+、Kubernetes 1.32+ 和支持同版本 API 的 kubectl。使用专用 namespace，每个 namespace 安装一个 release。工作负载和 ServiceAccount 名称与 [WAL 工具](enterprise-wal-registration.zh-CN.md)一致。部署身份需要创建 namespace 内对象及只允许 Management SA 执行 TokenReview 的 ClusterRole 和绑定。Gateway 仅获得显式投射的 Pod 绑定 Token。
- 按[镜像准备与核验](enterprise-container-images.zh-CN.md)提供同一候选提交的 Management、CLI、数据库工具、Console 和 Gateway。默认以 UID/GID 10001 运行 HiRoute 工作负载。确认该用户可读 Console 首页和所有静态资源，且层内包含清单使用的命令。用实际 registry digest 或已经核验并载入各节点的标签。可在 values 设置 `imagePullSecrets` 名称及镜像拉取策略。
- 两个可调度 worker 用于验收双副本分布，调度器优先将 Gateway 分散到不同节点，部署后核对实际节点。准备支持 `ReadWriteOnce` 和 `fsGroup` 的 CSI StorageClass，确认匹配应用 UID/GID。PG 与 Management 使用独占的专用卷。每个 Gateway ordinal 使用自己的 WAL PVC。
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
| `management.caConfigMap` | Gateway 信任的管理 RPC CA，键为 `ca.pem` |
| `management.rootsSecret` | 两份独立的非零 32 字节原始二进制密钥 `protection.key`、`cursor.key` |
| `redis.existingSecret` | Gateway 始终需要的 Redis 连接凭据，含 `password` 和 `ca.pem` |
| `redis.contentEncryption.existingSecret` | 仅在启用会话内容加密时需要。单独的 Secret，键为 `content.key`，用 64 个十六进制字符编码 32 字节密钥 |

Management 只挂载 PG 运行身份。迁移 Job 在引导后通过运行身份执行 probe。随包 PG 初始化容器以选定发行版的 PostgreSQL UID/GID 使用已有密码文件设置两种角色，通过私有 Unix socket 使用本地 peer 管理身份。在线 PG 的 HBA 将数据库与角色作为双引号字面标识符，仅允许专库的两个应用角色通过 TLS/SCRAM 登录。即使专库命名为 `all`，也不会扩展为所有数据库。Gateway 的容器既无 PG 配置也无 PG 密钥。

以[随包 PG](../deploy/helm/hiroute/examples/bundled.yaml)或[外接 PG](../deploy/helm/hiroute/examples/external.yaml)之一为基础，加上[工作负载示例](../deploy/helm/hiroute/examples/workloads.yaml)和实际镜像、Secret 引用、endpoint 的部署 values。禁止同时填写两种 PG 配置。初次分配卷时设置 `postgresql.bundled.storage`、`management.storage`、`gateway.wal` 的 `size` 和可选 `storageClassName`，留空时选默认类。各服务的 `resources` 以及 Gateway 的 `replaySizeLimit`、`contentSizeLimit` 可按容量调整。已创建的 StatefulSet claim template 不可直接通过 Helm 改大小或存储类。后续扩容由支持扩容的存储方逐卷执行，并核对保留卷的绑定。重建 StatefulSet 涉及 WAL 接管，不能把修改 values 当成接管操作。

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

**从 0.1.x 升级**时保留原来的 values。非空的旧字段 `redis.contentKeySecret` 仍表示启用加密，即使新开关取默认值 `false`。新旧 Secret 名不一致时渲染失败。迁移到新写法时，先显式设置 `enabled: true` 和原有密钥的 Secret 名，同时从所有合并的 values 中移除旧字段，使用 `--reuse-values` 时显式清空旧字段。若要关闭加密，须确认旧字段也已清空。不要用新示例覆盖部署现场的旧密钥引用。

**已有数据的环境**先检查卷属主、缓存与密钥。改变 UID 可能使原 WAL 或管理卷不可读，变更加密模式或密钥会使旧缓存无法复用。使用 `OnDelete` 的 Gateway 不会因修改 values 自动替换已有 Pod。应按[权限迁移](enterprise-kind-permissions.zh-CN.md)和[Redis 内容切换](enterprise-kind-redis-content.zh-CN.md)中的约束分开安排维护，确认两副本使用同一模式后再开放流量。本文的开关仅适用于 Helm，独立 YAML 清单继续保留原配置。

## 一、先安装数据库，再运行引导 Job

明确设置 `KUBE_CONTEXT`、`NS`、`PG_VALUES`、`SITE_VALUES` 和 `WORKSPACE`。先通过平台创建目标 namespace 和上述对象。下例从仓库根目录执行。部署 values 中保存工作区及两种实际镜像，默认 `phase: database`、`management.walAuthority: sync-only`，且 `bootstrap.runId` 为空。整个过程由一个 Helm 部署执行器操作，保留每次的非机密 values 与 revision。

```sh
set -eu
umask 077
: "${KUBE_CONTEXT:?}" "${NS:?}" "${WORKSPACE:?}" "${PG_VALUES:?}" "${SITE_VALUES:?}"
export KUBE_CONTEXT NS WORKSPACE
CHART=deploy/helm/hiroute
RELEASE=hiroute
k() { kubectl --context "$KUBE_CONTEXT" -n "$NS" "$@"; }
h() { helm --kube-context "$KUBE_CONTEXT" --namespace "$NS" "$@"; }
with_values() { "$@" -f "$PG_VALUES" -f "$CHART/examples/workloads.yaml" -f "$SITE_VALUES" --set-string "workspace=$WORKSPACE"; }
apply_phase() { with_values h upgrade "$RELEASE" "$CHART" "$@"; }

with_values h install "$RELEASE" "$CHART" --set phase=database
# 随包模式才执行这一条。应等待初始建库及主 PG 监听就绪。
k rollout status deployment/hiroute-postgres --timeout=5m

apply_phase --set phase=database --set-string bootstrap.runId=first
k wait --for=condition=complete job/hiroute-bootstrap-first --timeout=10m
```

外接模式首阶段只有连接配置。运行 Job 前确认目标库及 TLS 已就绪。Job 依次运行 `bootstrap-control`、`bootstrap-observation` 和运行身份 `probe`。保留 Job 状态与脱敏结果后再进入下一阶段。修复可重试错误后，用全新 `bootstrap.runId` 重跑相同引导。Job 有重试上限与截止时间。已成功的事务可重复执行，失败或不兼容标记需诊断。随包 PG 的初始化在同一卷的私有临时目录完成后才发布正式数据目录。若已有目录与建库标记不匹配，停止并保留原卷供检查。

## 二、启动管理端并发布

```sh
apply_phase --set phase=management,management.walAuthority=sync-only --set-string bootstrap.runId=""
k rollout status deployment/hiroute-management --timeout=5m
```

Management 的 Console 只在 Pod loopback 上监听。通过 [Console 转发、首次发布与员工授权](enterprise-kubernetes.zh-CN.md#首次启动顺序)操作，或使用同一容器内的 `hiroute` 与 `hiroute-management-db`。容器名为 `management`，CLI 工作目录为 `/state/project`，数据库运行配置为 `/run/pg-config/runtime.json`。真实打开 Console、验证登录和静态资源、保存 Native 来源与价格、发布 Plan，并为两次验收请求签发最小权限员工授权。TCP 探针只检查监听，实际 TLS、TokenReview 及发布在下一阶段验证。

## 三、启动两个 Gateway，安装 WAL 权限并核对 ACK

保持上游和集群内客户端业务入口关闭，限制对 Pod 和 headless DNS 的访问，只允许受信运维执行点对点验收。Gateway 的 `hiroute-gateway` Service 此时没有匹配的 Pod。headless Service `hiroute-gateway-headless` 提供 StatefulSet 稳定身份，业务入口使用 8317 端口的独立 ClusterIP。

```sh
apply_phase --set phase=gateway,management.walAuthority=sync-only --set-string bootstrap.runId=""
for pod in hiroute-gateway-0 hiroute-gateway-1; do
  k wait --for=create "pod/$pod" --timeout=2m
  k wait --for=condition=Ready "pod/$pod" --timeout=5m
done

export WAL_EVIDENCE="$(mktemp -d "${TMPDIR:-/tmp}/hiroute-helm-wal.XXXXXX")"
python3 scripts/enterprise-wal-registration.py capture
python3 scripts/enterprise-wal-registration.py prepare
k create configmap hiroute-wal-authority --from-file="wal-authority.json=$WAL_EVIDENCE/wal-authority.json"
apply_phase --set phase=gateway,management.walAuthority=static
k rollout status deployment/hiroute-management --timeout=5m
```

先核实两个 PVC 的可信独占归属、Pod UID 和所有原始 producer，再执行 `capture` 与 `prepare`。证据应得出两个 mount 和六个 producer。Chart 用 Helm 管理 Management 配置和只读挂载，`prepare` 用于重查来源，生成的原生清单 patch 留作证据。权威 ConfigMap 由受信运维方用 `create` 安装，已存在时先核对和保留历史。禁止 Gateway 写入权限。静态权限打开 managed Tier 2 接收能力，正文采集仍由工作区策略决定，新工作区默认为 OFF。

确认新管理 Pod 的 WAL 权限投射和同步配置已生效。按[真实请求与持久计费确认](enterprise-wal-registration.zh-CN.md#3-真实请求与持久计费确认)分别向两个 Pod 端口转发并进行授权请求，核对 TLS 与 Pod TokenReview、实际发布 digest、对应请求的 PG 收据及事实、费用和 Gateway 累计 ACK 水位。验收产生真实供应商费用。价格缺失时记录未知费用。HTTP 成功和就绪探针均不构成计费证据。

首次验收使用 `verify` 核对原来的两个进程。通过后，在受信终端用当前 Pod resourceVersion 限定流量标签更新。若 Pod 被替换、容器重启、PVC 变化或控制代变化，停止开流，保留 WAL 并按现有流程重新验收。给 Pod 打标签的权限属于受信运维身份。

```sh
python3 scripts/enterprise-wal-registration.py verify
for pod in hiroute-gateway-0 hiroute-gateway-1; do
  rv="$(k get pod "$pod" -o json | python3 -c '
import json, os, pathlib, sys
pod = json.load(sys.stdin)
metadata = pod["metadata"]
container, = (c for c in pod["status"]["containerStatuses"] if c["name"] == "gateway")
origins = pathlib.Path(os.environ["WAL_EVIDENCE"], "origins.json")
origin, = (item for item in json.loads(origins.read_text()) if item["pod_name"] == metadata["name"])
assert not metadata.get("deletionTimestamp") and container["ready"]
assert origin["process"] == [metadata["uid"], container["containerID"], container["restartCount"]]
print(metadata["resourceVersion"])
')"
  k label pod "$pod" hiroute.io/traffic=accepted --resource-version="$rv"
done

apply_phase --set phase=serving,management.walAuthority=static
k get endpointslices -l kubernetes.io/service-name=hiroute-gateway -o wide
```

核对客户端 ClusterIP 只有已验收并处于 Ready 的两个 Pod endpoint 后，再开放客户端入口。将验收阶段配置记入实际部署源。新替换的 Pod 没有流量标签。同 Pod 容器重启会保留 Pod 标签，运维须按实际进程/producer 监控 restart、授权和持久 ACK，异常时应关闭 Service 流量并重新验收。Chart 通过 Service selector 控制正常入口，集群访问策略还需阻止绕过入口的直连。

需要持续跟踪同 Pod 重启时，按[受信执行器流程](enterprise-wal-registration.zh-CN.md#4-启用自动登记与热刷新)把外部权威 ConfigMap 转为 v2。在关闭流量的窗口内以 `phase=gateway,management.walAuthority=reload` 启用热刷新，保留 `/state/runtime/wal-authority-checkpoint.json` 所在卷。仅受信执行器可以运行 registrar `watch`。v2 权威发布、热刷新、替换 holder 的围栏与接管以及恢复后的持久 ACK 都应验收。更换 Pod 前保留旧进程、PVC/PV、控制代和必要的独立接管证明。

### 可选的 WAL 用量指标

`gateway.wal.metricsPort` 默认值为 `0`，不会创建监听。启用前先核实网络策略实际生效，
只允许可信采集端连接。设置为 `9090` 时，Gateway 通过独立的 `0.0.0.0:9090`
提供无认证的 `GET /metrics`。可选择 1024–65535 中除业务端口 8317 外的端口。
Chart 只声明名为 `wal-metrics` 的容器端口，两个 Service 的端口均不变。
使用 PodMonitor 按 Pod 采集，保留实例标签。已有 OnDelete Pod 不会自动套用模板，
更换 Pod 前需按下文执行卷归属交接。

同时观察 `hiroute_wal_metrics_ready`、待确认数量及最老段年龄。
[指标定义](../crates/gateway/README.md#optional-wal-delivery-metrics)说明部分确认、积压和进程重启的计数方式。

### 可选的集群内 WAL 登记器

`walRegistrar.enabled` 默认为 `false`。仅在 `gateway` 或 `serving` 阶段、Management 正常运行且
`management.walAuthority=reload` 时启用。先按上节完成 v2 初始化和接收端验收。登记器只处理
原 Pod UID 和原 PVC 内的进程重启，不初始化权限、不接管新 Pod，也不替代持久 ACK 验收。

使用经过审核的 Linux 镜像，包含 Python 3.11+、与集群版本兼容的 kubectl 和同一提交的
`scripts/enterprise-wal-registration.py`。例如，从仓库根目录用下列 Dockerfile 构建。
两个基础镜像均由运维方指定完整摘要，kubectl 镜像须在 `/usr/local/bin/kubectl` 提供可独立执行的二进制。
将成品推送到部署方镜像仓库，使用成品的 `@sha256` 引用。

```dockerfile
ARG KUBECTL_IMAGE
ARG PYTHON_IMAGE
FROM ${KUBECTL_IMAGE} AS client
FROM ${PYTHON_IMAGE}
COPY --from=client /usr/local/bin/kubectl /usr/local/bin/kubectl
COPY --chmod=0444 scripts/enterprise-wal-registration.py /opt/hiroute/enterprise-wal-registration.py
USER 10001:10001
```

在关闭业务流量的窗口内，确认唯一的 Management Pod 就绪，将下列命令取得的名称和 UID
与可信部署记录逐项核对。在 `SITE_VALUES` 中保存经核对的值，后续升级继续使用。

```sh
k get pods -l app.kubernetes.io/name=hiroute-management
k get configmap hiroute-wal-authority -o jsonpath='{.metadata.uid}{"\n"}'
k get statefulset hiroute-gateway -o jsonpath='{.metadata.uid}{"\n"}'
k get deployment hiroute-management -o jsonpath='{.metadata.uid}{"\n"}'
```

```yaml
walRegistrar:
  enabled: true
  apply: false
  image: ""                     # 填入成品镜像摘要引用
  managementPod: ""             # 唯一的 Management Pod 全名
  authorityUID: ""              # ConfigMap UID
  gatewayStatefulSetUID: ""
  managementDeploymentUID: ""
  intervalSeconds: 30
```

```sh
apply_phase --set phase=gateway,management.walAuthority=reload
k logs deployment/hiroute-wal-registrar --tail=10
```

预览模式不授予 ConfigMap 写权限。`unchanged` 表示本次核验通过且不需更新，`preview`
表示存在待登记项。核对进程、卷、原登记和控制代，停掉原外部登记写入者，再将
`walRegistrar.apply` 改为 `true` 并重新执行上面的升级命令。等待 `published` 后的
`unchanged` 和登记器就绪，再分别核对两个 Gateway 的真实请求与持久 ACK 后开流。
没有进程变化时不会发布新修订。`blocked` 或就绪失败时核对 Management Pod 名、对象 UID、
当前投影、检查点与权限，保留原 WAL。更换 Management Pod 后须复核并更新 `managementPod`。
更换 Gateway Pod 必须先停用登记器并按[接管流程](enterprise-wal-registration.zh-CN.md#5-接管撤销与异常恢复)
核验围栏与独占转移。暂停管理端或回退部署阶段前设置 `walRegistrar.enabled=false`。

独立 ServiceAccount 使用 Pod 投射的短期令牌。Role 可列出本命名空间 Pod 来检查卷独占性，
可在两个指定 Gateway 和指定 Management Pod 执行命令。即使是预览，`pods/exec` 也允许在这些
Pod 中执行任意命令，必须像保护部署执行器一样保护该镜像、工作负载和账号。写入模式仅额外授予
对 `hiroute-wal-authority` 的 `patch`。不要将该身份共享给 Gateway 或其他业务容器。

## 升级、回滚与凭据轮换

1. 保存匹配的旧镜像 digest、部署 values、PG 备份、Management/PVC 与 WAL 证据。先停止外部入流并切回 `phase=gateway`，保留当前 WAL 模式。确认客户端 Service 无 endpoint，排空在途请求和接收，停掉并行部署/登记写入者。撤回旧 Pod 的流量标签。
2. 需要迁移时，**先**用一次独立 Helm upgrade 设置 `phase=gateway,management.paused=true`，且保持 `bootstrap.runId` 为空。等旧 Management Pod 和它的数据库会话全部退出，再发起另一轮 upgrade，使用新候选的 Management 镜像及全新的 `bootstrap.runId`。等该 Job Complete 并复核运行身份 probe。保留 Gateway StatefulSet 与原 WAL 卷，此时用 Job 状态作迁移关卡。
3. 清空 runId 并恢复 Management，核对配置、TLS、发布和 WAL 权限。Gateway 使用 `OnDelete`，新模板在 Pod 替换后才生效。执行已批准的逐台替换和[围栏/接管流程](enterprise-wal-registration.zh-CN.md)，保留旧 producer 及累计确认；未经授权的替换保持关闭。重验新请求、真实计费与持久 ACK，对新验收进程标记 Pod，再切回 `serving`。仅修改流量阶段时保留已核对其余配置。
4. 回退镜像前，以运行身份执行[目标版本检查](management-postgres.md#roles-and-schema-bootstrap)，使用目标二进制的实际控制 schema 版本。Helm revision 不会回退 PG、Redis 或 WAL 数据。兼容性检查失败时维持停流，按[备份恢复手册](management-pg-recovery.md)协调恢复和重新授权。避免 Helm 自动回滚跨过迁移、WAL 接管和开流步骤。

已保留的 PG 卷不能只修改 `distribution` 来切换 Alpine 与 Debian。改变运行 UID/GID 前，先由数据库和存储所有者完成停写、备份与恢复核验，并明确迁移卷内属主及匹配镜像。发行版或账户校验失败时保留卷，不能删库重建。

PG 密码轮换须由 DBA/受控 PG 管理身份更新真实角色，并同步更新对应 Secret，随后替换 Management 池并再次 probe。随包 PG 启动时把平台签发的证书与密钥复制到内存卷，以经校验的 PostgreSQL UID/GID、模式 0600 供 postgres 读取，换证窗口需重启 PG Pod。Management 的 RPC 证书按当前投射及热加载契约轮换，兼容旧 CA 的信任次序按平台约定执行。Redis 认证、加密材料与额度由各自生命周期管理，保留历史数据和相应密钥，禁止用替换键前缀或重置账户跳过对账。

## 卸载与留卷

先关闭入口、排空并保全证据和备份，记录 PV/PVC UID、reclaim policy、PG、Redis、Management 根密钥和 WAL 权威。Management 和随包 PG 新建的 PVC 带 `helm.sh/resource-policy: keep`；Gateway StatefulSet 的 claim 保留策略在删除及缩容时均为 Retain。预置 PVC 和密钥由各自所有者管理。卸载命令为 `h uninstall "$RELEASE"`。卸载前在隔离集群核验使用的 Helm/Kubernetes 版本确实保留这些 PVC，生产卷建议使用 `Retain` PV 并保有独立已验证的备份。卸载后逐个核对绑定与数据。保留 namespace、PVC 和外部 WAL ConfigMap，namespace 删除会删除其中的 PVC。

重新建 release 时用 `management.storage.existingClaim` 和 `postgresql.bundled.storage.existingClaim` 明确引用原卷。Gateway 会按原 ordinal 名称找到原 claim，新的 Pod UID 必须走受信接管及 ACK 流程。已留卷部署需按原控制代和授权恢复，不能重新执行面向全新卷的 capture/init 流程，不能把保留卷复制给另一套运行中的写入者。

## 离线检查与新装验收

从仓库根目录，在无集群连接的环境运行以下命令，使用已有 Helm 和真实格式的非机密引用。离线回归仅渲染和读取清单，不拉取镜像。渲染通过后，还要用实际 digest、模板中的 UID/GID 和环境变量运行初始化容器，验证空卷初始建库、同卷重复引导、TLS 服务启动以及迁移/运行角色登录；故意将 `distribution` 与实际镜像设为不匹配时，应在触及 TLS 和数据目录前失败。

```sh
python3 scripts/test-enterprise-helm.py
helm lint deploy/helm/hiroute --strict --kube-version 1.32.0 \
  -f deploy/helm/hiroute/examples/bundled.yaml
helm template hiroute deploy/helm/hiroute --namespace helm-review --kube-version 1.32.0 \
  -f deploy/helm/hiroute/examples/external.yaml
```

正式验收需绑定候选源码 SHA、镜像 digest、Kubernetes/Helm 版本及目标架构。在独立新装环境分别覆盖随包及外接模式。记录两次不同 runId 的 bootstrap、非 root Console、错误 CA/同一角色等拒绝、两个 PVC 与工作节点分布、TokenReview、无标签或无 ACK 时无客户端 endpoint、正常来源与额度、两台真实请求和持久 ACK。随包模式另核对 PG 无明文或远程管理员访问，重启后保留数据库并探测运行身份。以升级和卸载留卷辅助验收。成功渲染不能替代这些产品证据。
