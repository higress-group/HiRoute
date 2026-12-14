# 本地 kind 现有卷迁移到非 root

本手册的示例目标为 `kind-hiroute-example` 的 `hiroute-system` namespace、`enterprise/main`
工作区和原有的单副本 Recreate Management、双副本 OnDelete Gateway。目标是让主进程使用
UID/GID `10001:10001`、`runAsNonRoot`、只读根文件系统、`RuntimeDefault` seccomp，
禁止提权并移除所有 Linux capabilities。首次部署用[仓库清单](enterprise-kubernetes.zh-CN.md)。

使用前按受信部署清单修改[示例配置](../deploy/kubernetes/local-kind/wal-registration.json)中的
context、namespace、workspace 和最少生产者数量，并让下面的环境变量与配置一致。

工具按 live template 生成 JSON Patch，使用对象 UID 与 resourceVersion 防止覆盖并发变更。
保留原镜像及启动设置、ServiceAccount、同步和 Redis 配置、Secret、TLS、原 WAL 和
`/state` PVC，保留现有可写挂载。缺少 `/tmp` 时添加独立的 64 MiB `emptyDir`。
Gateway 模板在迁移窗口携带 `hiroute.io/volume-permissions` 调度门，单个替换 Pod
要等它的原卷验证完成才调度。逐台完成接收端重载、持久 ACK、历史补传与适用的 Tier 2 核对后，
才能放行下一台。`finish` 移除模板上的门，保留已运行 Pod。

## 1. 锁定目标与维护窗口

还在 v1 的现场先完成 [本地 WAL 手册第 1 节](enterprise-wal-local-kind.zh-CN.md#1-固定受信执行器和目标)
的 `wal preflight --apply` 和 `wal gateway-template --apply`，保留原 `WAL_EVIDENCE`。
本手册第 3 节接入本地 WAL 手册第 2 节的逐台接管，每台 Gateway 合用**一次受控 Pod 更换**。
完成两台并移除模板门后，按本地 WAL 手册第 3 节激活 v2，再迁移本手册第 2 节的 Management。
已经启用 v2 的现场先核对 `wal receiver` 通过和两个当前 holder 在已接受的 v2 授权中，
可先做 Management，再在下一次受控更换中迁移 Gateway。Management 的权限切换和
managed Tier 2 holder 重载均需安排单副本短停窗口。

权限迁移和 [Redis Content 加密迁移](enterprise-kind-redis-content.zh-CN.md) 使用两个维护窗口。
先验证两台 Gateway 和 Management 的权限迁移，并完成 Gateway `perm finish`。随后从已生效的权限模板
建立新的 Redis 加密基线。两个工具的模板摘要按各自窗口完整核对。

由同一运维所有者协调应用流量、部署、存储和 WAL 接收端。暂停自动部署及 WAL watcher，
确认操作窗口内只有该运维通道更改这些资源。保留原发布和镜像的 digest、原 PVC 与 PV UID、
受信存储映射及可恢复的备份。工具比对当前镜像引用与启动设置。对可变标签，还需在变更前核对
原节点的镜像缓存、拉取策略与重建后实际 `imageID`，确保 kubelet 仍启动同一镜像。
确认当前镜像的程序、证书、控制台及依赖可由 10001 读取，并核对实际 HOME、TMPDIR、
Replay、Content 与其他写路径由现有挂载或 `/tmp` 承载。遇到现有镜像依赖写入根文件系统
或受信文件只有 UID 0 能读时，先保留现场，按实际发布源解决兼容性再进入切换。

要求 kind 的 API 支持 Kubernetes Pod scheduling gates，并准许读取原 Deployment、
ReplicaSet、StatefulSet、Pod、PVC、PV、WAL ConfigMap 和在目标容器中执行检查。
执行器可对这些既有控制器及指定替换 Pod 做 JSON Patch，并在应用已审核的计划时对指定旧 Pod
发出带 UID 和 resourceVersion 前置条件的 Kubernetes DELETE，请求由 API 使用正常宽限期处理。
卷迁移由能在对应 Linux kind 节点上执行 Python 3 标准库脚本的存储所有者完成。支持具有
单节点 hostname affinity 的默认 local-path hostPath 或 local PV，路径末段为
`pvc-<claim UID>` 或 `pvc-<claim UID>_<namespace>_<claim name>`。其他存储后端、
额外挂载、非标数据布局或不符合 fsGroup 的旧卷需单独核对。

```sh
export KUBE_CONTEXT=kind-hiroute-example NS=hiroute-system WORKSPACE=enterprise/main
: "${WAL_EVIDENCE:?填写既有 WAL 证据目录}"
umask 077
k() { kubectl --context "$KUBE_CONTEXT" -n "$NS" "$@"; }
wal() { python3 scripts/enterprise-wal-registration.py kind "$@"; }
perm() { python3 scripts/enterprise_kind_permissions.py "$@"; }

perm baseline
# 使用刚审阅的 review 值。
perm baseline --apply "$REVIEW_SHA256"
```

基线保存原 Pod UID、归属和权限元数据、原挂载根的设备与 inode、现有模板摘要及回退所需的 securityContext。
`--apply` 接收同一动作预览返回的 `review` 字段。摘要变化时复核新计划。
kubectl 结果未知时先重读目标。Kubernetes 的更新是单资源原子操作，跨资源顺序由暂停的部署通道、
WAL 锁、Kubernetes CAS 与 `WAL_EVIDENCE` 中的私有进度记录共同约束。维护期间持久保留此目录，
同一受信执行器继续运行，并保留签发方的原件目录。
原卷所有权变更逐 inode 生效，可在原围栏内重新预览并续跑。

`perm` 的阶段批准由部署、接收端和存储所有者通过受信渠道提供。无批准参数时，`delete`、`ticket`、
`complete` 和 `rollback-pending` 输出 `subject` 供所有者复核。批准 JSON 使用
`schema: hiroute.kind-permissions-approval/v1`、完整 `subject`、UTC Unix 整秒 `issued_at` 和 `expires_at`，
以及 `records`。`records` 的键取自输出的 `required_records`，值为同一目录中对应 `<键>.record` 文件
原始字节的小写 SHA-256。单份批准的有效期最多 900 秒。原件、批准均存放为执行器所有的私有普通文件。
从独立受信渠道取得批准摘要，经 `--approval-file` 与 `--approval-sha256` 提供。
签发方应核对记录的实际来源、时间、身份和阶段，工具校验摘要、现场绑定和有效期。
WAL holder 发布另用本地 WAL 手册的 `hiroute.kind-wal-takeover-approval/v1`。

## 2. Management 停止后迁移原状态卷

先阻止 Management 的业务变更并排空在途同步和接收事务。固定原 Pod UID、
状态 PVC、原轮次的 v2 authority 检查点和受信停写记录。暂停两台 Gateway 的新业务
请求，按部署所有者的维护计划保留等待中的 WAL。

```sh
perm stage management
perm stage management --apply "$REVIEW_SHA256"
```

等旧进程退出且确认原 `/state` 卷已独占交给存储所有者。由部署与存储所有者确认
旧进程、挂载及写入均已停止，保存旧进程围栏、接收端及写入者排空和独占存储交接三份原件。
存储批准绑定零副本控制器 generation、控制代与原 PV/PVC。

```sh
perm ticket management
perm ticket management --approval-file "$STORAGE_APPROVAL" --approval-sha256 "$STORAGE_SHA256" \
  > "$WAL_EVIDENCE/permissions-ticket.json"
```

执行[节点卷迁移](#4-节点卷迁移)，取得私有 `permissions-receipt.json` 后执行以下步骤。
放行补丁一次提交目标 securityContext、可选的 `/tmp` 和 `replicas: 1`。
保持原 Deployment、挂载、配置、检查点及 spool。

```sh
perm release management --receipt "$WAL_EVIDENCE/permissions-receipt.json" --receipt-sha256 "$NODE_RECEIPT_SHA256" \
  --approval-file "$STORAGE_APPROVAL" --approval-sha256 "$STORAGE_SHA256"
perm release management --receipt "$WAL_EVIDENCE/permissions-receipt.json" --receipt-sha256 "$NODE_RECEIPT_SHA256" \
  --approval-file "$STORAGE_APPROVAL" --approval-sha256 "$STORAGE_SHA256" --apply "$REVIEW_SHA256"
k rollout status deployment/hiroute-management --timeout=180s
wal receiver
perm verify management
```

比对控制代、原 PV/PVC UID、既有发布和 Management 已加载的授权 revision。
如 v2 检查点与投影不一致，保留原卷并走 [v2 恢复流程](enterprise-wal-local-kind.zh-CN.md#5-回退与异常恢复)。

## 3. Gateway 逐 ordinal 迁移

先确认 Management 当前 WAL 接收状态，另一个 Gateway 可以承担维护期间的流量。
运行以下模板切换。应用前核对预览只包含目标安全字段、可选的 `/tmp` 和临时调度门。

```sh
perm stage gateway
perm stage gateway --apply "$REVIEW_SHA256"
```

`OnDelete` 会保留现有 Pod。等待 StatefulSet 观察到新 generation 和 updateRevision。
选定一台，在旧实例仍然存活、可读取 PID 1 和原卷时执行下列观测。每个 ordinal 分别保存自己的文件。

```sh
POD=hiroute-gateway-0
wal takeover-before --pod "$POD"
wal takeover-before --pod "$POD" --record
: "${BEFORE_FILE:?填写该台在 WAL_EVIDENCE 中输出的 before_file 完整路径}"
```

暂停该台业务准入，排空已接收的请求、Tier 1 本地写入、接收端已准入的上报事务和适用的 Tier 2。
将旧进程保持在可观测、已停写的状态。由实际部署、接收端及存储所有者审核预删除预览的
`subject`。其中包括 before 摘要、旧 Pod UID、StatefulSet UID 与 generation/revision、PVC/PV 和节点。

| 预删除原件 | 现场判据 |
| --- | --- |
| `receiver-and-writer-drain.record` | 确认维护封流和停写已生效，已接请求排空，Tier 1 已刷盘，注明旧接收路径与适用的 Tier 2。记录旧 Pod、容器、PID 1 和原卷对应的事实。 |
| `exclusive-volume-plan.record` | 确认旧实例是现有唯一写入者，实地核对原 PV/PVC、节点和后端挂载。记录正常删除后如何围栏旧 writer、由存储所有者接管，再独占移交给指定 ordinal。 |
| `historical-backlog.record` | 使用原卷上的真实未确认执行事实。记录为 JSON 对象，含 `request_id`、`producer_epoch`、`sequence` 和 `confirmed_through`。选择要与该请求最终持久回执核对的最大 execution fact sequence，要求它高于切换前同一前缀的已确认水位。 |

预删除审核可选择真实积压或已排空路径。有真实未确认事实时继续使用上表的原记录，
后续核对该请求的历史补传。已完成停写与排空、没有待补传事实时，
`historical-backlog.record` 改为下述显式已排空证据。无需为了正常维护制造积压。
受控 ACK 中断的历史重放演练留在独立故障验收环境。有积压、无法证明尾部，或缺少停写、
原生产者、管理端连续水位和独占证据时均须暂停。不能把读不到文件、空目录或零返回行当作零用量。

已排空记录沿用相同的受信批准文件、独立摘要、有效期和原件哈希校验，字段必须完整。
它的 `schema` 为 `hiroute.kind-permissions-drained/v1`，并包含以下数据。

| 字段 | 来源与核对 |
| --- | --- |
| `before_sha256` | 此台保留的 takeover-before 原件摘要 |
| `scope`、`holder`、`bound_volume`、`process` | 与同一份 before 原件逐项相等，包含原进程、控制代、PVC/PV 和节点 |
| `admission_closed`、`writers_flushed`、`receiver_drained` | 均为 true，由流量、Gateway 写入者和管理接收端所有者分别根据真实停写及排空记录审核。不能只根据目录没有 segment 推断 |
| `inventory_sha256` | 在旧进程停写和本地写入排空后，对 WAL records 目录全部文件名排序后的 JSON 数组计算 SHA-256。JSON 使用无空格分隔、UTF-8，与本工具的 encode/digest 相同。现场只允许原 producer、confirmed-prefix 和 writer.lock 文件。任何 segment、未完成写入、符号链接、目录或未知文件都阻止删除 |
| `streams` | 覆盖该原卷受信授权的每个原 producer 的全部三种流，不能遗漏、重复、使用已撤销身份或其他卷的身份。每项是下述对象 |

每个 `streams` 对象含 `producer`、`last_sequence`、`confirmed_through`、`receiver_through`
和 `prefix_sha256`。`producer` 为原授权中的完整 `stream`、`producer_epoch`、`producer_id`、
`stream_id`。`last_sequence` 是写入者在停写并排空之后独立核对的最终序号，
`receiver_through` 是接收端已提交的连续前缀，不能从本地确认文件代填。
`confirmed_through` 是原卷经校验的本地持久确认前缀。这三个值必须为相等的无符号整数。
非零项的 `prefix_sha256` 是对应原始 confirmed-prefix 文件字节的 SHA-256，工具会读取并核对
其原工作区、控制代、生产者、流、序号与内部校验和。确实从未生成事件的流必须由写入者和
接收端明确证明三值为 0，摘要为 null 且没有对应确认文件，不能用缺失文件推断零。
每份原始 producer 注册也会重新核验文件名摘要，并要求与原卷授权集合完整相等。

先让原件所有者审核这些来源，再签发原有 delete 批准。工具在预览及真正删除前都复核
现场清单和持久前缀。`--apply` 仍绑定同一预览摘要以及原 UID/resourceVersion。
停写条件、序号或任何文件变化，都应重新取得 before 和批准，禁止修改原件后继续复用旧摘要。
工具会重读旧容器、PID 1、原 PV/PVC、接收端、控制代与模板 generation，并拒绝漂移。
常规按名删除、仅核对后再按名删除或先离场后补采都会失去受信接管前提。

```sh
perm delete "$POD" --before-file "$BEFORE_FILE"
perm delete "$POD" --before-file "$BEFORE_FILE" \
  --approval-file "$DELETE_APPROVAL" --approval-sha256 "$DELETE_SHA256"
perm delete "$POD" --before-file "$BEFORE_FILE" \
  --approval-file "$DELETE_APPROVAL" --approval-sha256 "$DELETE_SHA256" --apply "$REVIEW_SHA256"
```

应用时先持久记录本轮接管，再向 API 提交同时包含 `preconditions.uid` 和
`preconditions.resourceVersion` 的正常宽限期 DELETE。等待 StatefulSet 创建同名、不同 UID 的
替换 Pod。它须为 Pending、无节点分配、无已创建的容器并携带调度门。
旧 Pod 消失、PVC 同名和 RWO 只作辅助核对。部署与存储所有者核对旧 writer 已退出且仍受围栏，
接收端所有者确认旧写入准入关闭、在途事务已完成。三方保存
`old-writer-fence.record`、`receiver-and-writer-drain.record` 和 `exclusive-volume-transfer.record`。
其中存储记录确认物理卷只交给本次维护者，从旧 Pod、原卷、节点一直关联到新 Pending UID。
以这批停写和独占原件审核 `ticket` 的存储批准。

```sh
perm ticket "$POD"
perm ticket "$POD" --approval-file "$STORAGE_APPROVAL" --approval-sha256 "$STORAGE_SHA256" \
  > "$WAL_EVIDENCE/permissions-ticket.json"
```

为该台执行[节点卷迁移](#4-节点卷迁移)。从节点所有者的受信渠道取得回执原字节的 SHA-256。
放行只移除当前待调度 Pod 自己的门，并在应用时重查相同的停写及独占批准和候选 UID。

```sh
perm release "$POD" --receipt "$WAL_EVIDENCE/permissions-receipt.json" --receipt-sha256 "$NODE_RECEIPT_SHA256" \
  --approval-file "$STORAGE_APPROVAL" --approval-sha256 "$STORAGE_SHA256"
perm release "$POD" --receipt "$WAL_EVIDENCE/permissions-receipt.json" --receipt-sha256 "$NODE_RECEIPT_SHA256" \
  --approval-file "$STORAGE_APPROVAL" --approval-sha256 "$STORAGE_SHA256" --apply "$REVIEW_SHA256"
k wait --for=condition=Ready "pod/$POD" --timeout=180s
wal takeover-preview --before-file "$BEFORE_FILE"
```

保持目标台业务封流。用[本地 WAL 手册第 2 节](enterprise-wal-local-kind.zh-CN.md#2-保持静态接收逐台接管原卷)
的三份实际原件和新 `subject`，由受信签发方审核真正的新容器、PID 1、三流注册及原卷独占移交。
WAL 批准中的独占原件须覆盖已启动的新 writer。
`perm register` 复用当前 WAL 模式对应的 `wal register-static --pod "$POD"` 或 `wal reconcile`，
使用 WAL 的 CAS 和三项接管输入。批准和摘要来自 WAL 签发方，使用当前 ordinal 已保留的原 before 文件。

```sh
perm register "$POD" --before-file "$BEFORE_FILE" --takeover-file "$TAKEOVER_APPROVAL" \
  --takeover-sha256 "$TAKEOVER_SHA256"
perm register "$POD" --before-file "$BEFORE_FILE" --takeover-file "$TAKEOVER_APPROVAL" \
  --takeover-sha256 "$TAKEOVER_SHA256" --apply "$REVIEW_SHA256"
```

等授权投影准确可见。v2 还需要等原 `/state` 的已接受检查点与投影一致。
按本地 WAL 手册重载 Management，校验同一进程真正加载 holder。静态 v1 在重载时才使用新授权。

```sh
wal restart-management
wal restart-management --apply
k rollout status deployment/hiroute-management --timeout=180s
wal receiver --pod "$POD"
perm verify "$POD"
```

通过授权的直连验证新请求实际走该台，保留真实逻辑请求 ID 与持久回执 ID。
从 Management 核对先前记录的原卷积压产生的持久回执。运行
`perm complete` 会复用 [WAL 同 ID ACK 检查](enterprise-wal-local-kind.zh-CN.md#6-请求同-id-持久-ack-与异常用例)。
积压路径同时检查当前生产者和预删除原件指定的历史请求、原 producer epoch、sequence 与持久确认前缀。
已排空路径不传 `--historical-receipt-id`，工具仍复核保留的原授权和每个旧流的确认文件，
并核对新进程真实请求的持久 ACK、接收端重载和 Tier 2。完成 subject 包含原排空证据摘要，
`historical_ack` 为 null，不会虚构历史请求。`historical-replay.record` 在此路径记录旧流前缀
未改变及原排空证据的复核结论。两种路径都不能省略新进程实际请求及其持久回执。
已排空路径可先运行 `perm complete "$POD" --request-id "$REQUEST_ID" --receipt-id "$RECEIPT_ID"`，
然后按同一方式加入 complete 批准与独立摘要。
预览输出的最后一条 `complete` 包含供审核的 `subject`。交给接收端和部署所有者核对
`historical-replay.record` 中同一历史请求实际只计一次，以及 `receiver-and-tier2.record` 中
新 holder 的接收端加载、同一逻辑请求的真实 Tier 2 lifecycle 和适用的 Content 收包。
使用独立静态 Tier 2 时，由其所有者完成原授权更新并核对。Tier 2 当前确实禁用时，记录适用策略及禁用状态。

```sh
perm complete "$POD" --request-id "$REQUEST_ID" --receipt-id "$RECEIPT_ID" \
  --historical-receipt-id "$HISTORICAL_RECEIPT_ID"
perm complete "$POD" --request-id "$REQUEST_ID" --receipt-id "$RECEIPT_ID" \
  --historical-receipt-id "$HISTORICAL_RECEIPT_ID" \
  --approval-file "$COMPLETE_APPROVAL" --approval-sha256 "$COMPLETE_SHA256"
```

完成后才解除该台业务隔离，再处理另一台。对下一台重做观测、预删除审核和完整交接，
使用它自己的文件。下一台和收尾会重核之前的已完成 Pod/进程、历史授权和批准原件。
完成批准到期时，用仍然有效的实际观测完成一次新的审核。
两个 ordinal 都通过后收尾，并把最终安全字段及必要的 `/tmp` 差异合入实际部署源。

```sh
perm finish
perm finish --apply "$REVIEW_SHA256"
```

在 v1 窗口完成两台后继续 WAL v2 激活。确认 v2 和 Management 权限迁移通过后恢复 watcher，
用 `wal health` 核对。后续 Redis 加密使用本手册第 1 节所述的新窗口和新基线。

### 断点恢复

- DELETE 响应未知时重读目标 UID 与控制器。旧 UID 仍存活时，复核原观测、流程和批准，再重做预览。
  旧进程在原 Pod 内重启时先按 WAL 手册完成相同 Pod UID 的登记与接收端重载，重新采集旧现场与批准。
  已见到同名新 Pending UID 时，从 `ticket` 继续，沿用保留下来的原 before 和预删除记录。
- 节点操作部分完成时保持停写与原存储围栏。核验实际 inode，再用有效票据重做预览及应用。
  存储批准到期时由所有者按当前 Pending UID 复核并重新签发，取得新票据和节点回执后再放行。
  如果放行 CAS 响应丢失，先复核原 Pending UID。门已移除时，同一 UID 就绪后从 WAL 发布阶段继续。
  门仍在时，取当前预览并使用有效的原卷回执重试。
- WAL CAS 响应丢失时，先检查实际 ConfigMap 当前 holder、revision 与 `wal receiver --pod "$POD"`。
  holder 已更新时，从接收端重载继续。当前 holder 的同一 Pod 又重启时，在已发布版本生效后运行
  无接管参数的 `perm register "$POD"` 预览与应用，再重载并重新核对当前进程的持久 ACK。
  发布前批准过期或候选进程变化时，重新运行 `takeover-preview`、由受信签发方重新审核后再发布。
- 旧现场缺失、PVC/PV 或控制代漂移、两台进入了非预期更换、或者原批准绑定的接收端和配置无法复原时，
  保持围栏与原始 WAL，按[本地 WAL 恢复流程](enterprise-wal-local-kind.zh-CN.md#5-回退与异常恢复)
  交由部署和存储所有者核查。

## 4. 节点卷迁移

在受信维护通道中把私有票据及同一候选的 `scripts/enterprise_kind_permissions.py`
交给原 PV 固定的 Linux 节点。默认 kind 可用现有节点容器的受控维护执行接口。
在取得停写和独占存储证据后，核对节点名、PVC/PV UID、票据 `path`、备份与实际目录绑定。
节点工具会复核该目录的设备与 inode 和原运行中 Pod 的挂载根一致。
Gateway 还会持有原 `records/writer.lock` 的独占锁，旧 writer 仍持锁时拒绝修改。
以维护身份在节点上运行下列命令。当前工作目录和票据都须处于应用 PVC 之外。
通过现有私有通道交付回执和可信字节摘要，返回集群执行器前结束节点维护操作并释放锁。
回执文件权限为 `0600`，持有者为执行器用户。使用带有效期的 schema 2 票据，
旧版引用编号票据须由当前现场重新核验后签发存储批准。

```sh
umask 077
python3 enterprise_kind_permissions.py storage --ticket permissions-ticket.json
python3 enterprise_kind_permissions.py storage --ticket permissions-ticket.json \
  --apply "$REVIEW_SHA256" > permissions-receipt.json
```

预览仅枚举 inode 和权限元数据并输出摘要与数量。限定入口为 Management 的
`home`、`runtime`、`storage`、`project` 和可选现有初始化文件，或 Gateway 的
`records`、注册指针和已知原子写暂存文件。只有该布局内的真实目录和单链接普通文件
可纳入核对。符号链接、其他属主、额外挂载、ACL、特殊文件或外来路径会阻止应用。
遇到残留 socket 或其他异形条目，由存储和应用所有者按原生命周期核实后再处理。
原 WAL 记录、ACK、prefix、writer lock、注册材料、状态和检查点保持原内容与 inode。
逐条使用已核验的文件描述符修改属主与权限，私有目录为 `0700`，文件保留原属主权限位
且移除组及其他用户权限。hostPath 挂载根为 `0700`；使用 kubelet fsGroup 的 local
挂载根为 `02770` 且组为 10001，使 `OnRootMismatch` 跳过私有子树。
遇到部分失败时保持原围栏，以同一票据重做预览并检查再应用。确认全量元数据通过后
才可放行。

## 5. 回退

保留权限基线、原镜像、所有 PV/PVC、v2 检查点、授权修订与回执。以相同的停流量、
旧进程排空、独占卷交接、节点迁移和同 ID ACK 判据执行双向维护。模板恢复到基线的
securityContext，仅移除本工具添加的 `/tmp`。节点反向迁移将应用路径交给 UID/GID
`0:0`，保留私有模式。原 PVC 根属主恢复，local PV 如原本使用受支持的 fsGroup，
其挂载根保留该组所需的模式。回退保持后来写入的记录及当前 WAL v2 接受下限。

- Management 使用 `perm stage management --rollback` 预览和应用。停止确认后，使用
  `perm ticket management --rollback` 获取反向计划和新存储批准，沿用卷迁移与放行命令。
  用 `wal receiver` 和 `perm verify management --rollback` 检查。
- Gateway 正向交接完成后，使用 `perm stage gateway --rollback` 恢复基线模板权限并保留调度门。
  逐台按第 3 节替换当前已授权的 holder，重新执行 `takeover-before`，在 `perm delete` 和 `perm ticket`
  加 `--rollback`，使用当前 WAL 模式的发布和接收端流程。逐台取得历史补传、新请求持久 ACK 和
  适用的 Tier 2 后，用 `perm verify "$POD" --rollback` 核对。两台均恢复后运行 `perm finish --rollback`
  预览并应用。若只切换过模板，两台基线 Pod 均未更换，可直接用回退模板和 `finish --rollback` 收尾。
- 若候选仍 Pending 且从未请求放行，保持原停写和围栏。运行 `perm rollback-pending "$POD"`
  取得 `restage` subject。按第 1 节以停写和独占原件取得批准，再带 `--approval-file`、`--approval-sha256`
  做预览与 `--apply`。等控制器观察到回退 generation。再次运行同一命令取得 `delete-pending` subject，
  对当前现场重新批准，预览及应用带 UID/CAS 的 Pending Pod DELETE。等待新回退 revision 的 Pending
  UID，运行 `perm rollback-pending "$POD"` 续接本地记录。保留原运行中 holder 的 before、原卷和历史积压。
  从 `perm ticket "$POD" --rollback` 继续，重新核对节点卷并完成登记、接收与 ACK。
  已经完成正向迁移的另一台随后也按本节回退。
- 候选已经请求放行时先核对当前 UID、门状态和节点。候选已启动时，保留它新增的生产者和待报事实，
  先完成真实发布及接收端校验，再用它作为旧 holder 开启反向接管。无法启动、观测或核清归属时，
  保留现场，由原部署、接收端和存储所有者按 WAL 恢复流程处理。
