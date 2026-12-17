# 本地 kind 从静态 WAL 迁移到自动登记

本手册对应 [本地部署示例配置](../deploy/kubernetes/local-kind/wal-registration.json) 中的
`kind-hiroute-example`、`hiroute-system` 和 `enterprise/main`。使用前按受信部署清单修改配置中的
context、namespace、workspace 和 `minimum_initial_producers`，并将下面的环境变量改为同一组值。
示例中的最少生产者数量仅为占位值，必须取自待保留的原始授权清单。适用于已运行的单副本
`Recreate` Management、双副本 `OnDelete` Gateway、原 WAL PVC 和静态 v1 授权。
本地 Management 使用标签 `app=hiroute-management`、运行配置 `/run/config/runtime.json`
及挂载到 `/run/authority` 的 `authority` 卷。预检和常驻登记使用同一份本地配置。
新集群按 [WAL 登记指南](enterprise-wal-registration.zh-CN.md) 初始化。

## 1. 固定受信执行器和目标

在运维主机上的持久 checkout 中运行。采用已有的 Kubernetes 运维身份，
允许读取目标 Deployment、ReplicaSet、StatefulSet、Pod、PVC 和 ConfigMap，
在目标容器执行检查，更新两个指定 ConfigMap 和对应的 Deployment、StatefulSet。
接管预览还需要读取原 PVC 对应的 PV，核对 PV UID 及 `claimRef`。
Gateway 沿用原 Pod 绑定 Token，Management 沿用原 TokenReview。
由同一运维所有者协调本流程与部署自动化，避免并行改写授权、管理同步配置或替换 Pod。
执行器无需导出 Secret。证据目录持久保留，权限为 `0700`，由执行器所有。

```sh
export KUBE_CONTEXT=kind-hiroute-example
export NS=hiroute-system
export WORKSPACE=enterprise/main
umask 077
export WAL_EVIDENCE="$HOME/.local/state/hiroute/kind-wal-registration"
mkdir -m 700 -p "$WAL_EVIDENCE"

k() { kubectl --context "$KUBE_CONTEXT" -n "$NS" "$@"; }
wal() { python3 scripts/enterprise-wal-registration.py kind "$@"; }

wal preflight
wal preflight --apply
wal gateway-template
wal gateway-template --apply
```

`preflight` 核对已提交且就绪的控制代、整卷挂载、Management 状态 PVC、两个原 WAL PVC
与当前 holder，要求至少保留配置中 `minimum_initial_producers` 指定的生产者数。首次 `--apply` 只在本机固定身份和
原始绑定。模板阶段仅加入
`HIROUTE_WAL_REGISTRATION_FILE=/var/lib/hiroute/wal/current-producer.json`，
保留实际镜像、参数、权限、策略及卷。CAS 检查对象 UID 和 resourceVersion。
`OnDelete` 不会因模板变化删除现有 Pod。部署源已有同一 Gateway 环境变量，
将该值合入实际本地部署源，避免管理器将其回写掉。

已启用 v2 的集群在换镜像前和每台网关更新后运行只读的 `wal preflight`。它核对接收端检查点、
模板指针、运行进程和当前三流授权。`producers` 统计 v2 登记总数，含已撤销项。
`static_binding_mismatches` 统计 v1 中在 v2 缺失或坐标不一致的绑定。非零时核对原始升级记录、
控制代、卷和撤销记录，不能只凭静态文件补登。

若出现 `image_pointer_pods`，这些 Pod 未在容器的 `env` 中显式声明指针，预检已从 PID 1
核对其实际值。同 Pod 换镜像时，先确认候选镜像或环境来源仍提供相同指针。
预检无法验证尚未运行的候选镜像，也不会放宽接管等操作对显式环境变量的要求。

## 2. 保持静态接收，逐台接管原卷

先处理 `hiroute-gateway-0`。预留每次 Management `Recreate` 的窗口，暂停受影响的流量和部署写入，
确认另一台健康。升级镜像时先由部署所有者把匹配的 Gateway 镜像放入 `OnDelete` 模板。
在旧进程仍可检查时生成并保存现场身份记录。首轮原 Gateway 可能尚无当前注册指针，
此时仍可从实际容器读取 PID 1 的启动时钟和 boot ID。

```sh
POD=hiroute-gateway-0
wal takeover-before --pod "$POD"
wal takeover-before --pod "$POD" --record
: "${BEFORE_FILE:?填写 WAL_EVIDENCE 下输出的 before_file 的完整路径}"
```

部署、接收端和存储所有者执行现场交接，分别保存下列原始记录。记录需包含可信来源、
观察时间和相关身份，由受信运维渠道交付。清理敏感字段后再计算摘要。

| 交付文件 | 现场判据 |
| --- | --- |
| `old-writer-fence.record` | 对照已保存的旧 Pod UID、container ID、PID 1 时钟、boot ID 和节点，确认旧进程确实退出，并由运行时或基础设施围栏阻止同一旧实例恢复写入。节点失联时需要部署所有者的实质围栏。 |
| `receiver-and-writer-drain.record` | 从旧 Gateway 留存请求排空、本地 Tier 1 刷盘及最终 `wal` 状态，区分已持久 ACK、留在原卷的积压和不确定尾部。接收端所有者确认停止准入旧写入者，并且已准入上报及事务全部结束，标明适用的 Tier 2 排空。普通 Management `Recreate` 退出信号本身只能触发关闭，接收端在途事务需有独立证据。 |
| `exclusive-volume-transfer.record` | 存储所有者用实际后端挂载和写入者记录核实旧实例已释放原卷，新实例是原 PVC/PV 的唯一写入者，关联两端节点、容器、PVC UID、PV UID 及后端卷身份。kind 的本地卷可能没有 CSI `VolumeAttachment`，应由能检查实际节点与挂载的所有者出具记录。 |

现场所有者封闭准入、按正常宽限期替换原 ordinal，并保留原 StatefulSet 和 PVC。发起替换时，
通过 Kubernetes 删除请求的 `preconditions.uid` 绑定已采集的旧 Pod UID。保存旧进程退出及新挂载
记录后等待新 Pod 就绪。`Pod Ready`、Pod 消失、同名 PVC、`ReadWriteOnce` 和 Gateway 自报字段只作辅助核对。
一旦缺少真实围栏、事务排空或独占转移记录，暂停接管并保留原卷。常规 kind 预检无法产生这些记录。

```sh
# 先确认控制器已创建替代 Pod，再执行等待。
k wait --for=condition=Ready "pod/$POD" --timeout=180s
wal takeover-preview --before-file "$BEFORE_FILE"
```

受信签发方以交接前记录和预览 `subject` 查阅三份原件，核对时间顺序、旧实例已被隔离且仍受围栏、
新实例实际持有原卷。确认后将以下批准文件和三个 `.record` 文件放在同一个私有目录，通过独立的受信
运维渠道告知批准文件的 SHA-256。执行器使用该渠道给出的摘要。预览只输出观测身份，签发和来源认证由
运维完成；核对脚本用 SHA-256 把本地批准文件和各原件绑定到这次现场审核。

| 批准文件字段 | 值 |
| --- | --- |
| `schema` | `hiroute.kind-wal-takeover-approval/v1` |
| `subject` | `takeover-preview` 输出的 `subject` 对象，保留完整值。包含旧记录摘要、原卷、替代者及 Management 容器身份、PID 1、原注册文件名中的 SHA-256 和三流坐标。旧记录用其摘要绑定工作区、控制代、StatefulSet UID、旧 Pod 和 PVC/PV。 |
| `issued_at`、`expires_at` | 实际签发与到期的 UTC Unix 整秒。有效期最多 900 秒。 |
| `records` | 以 `old-writer-fence`、`receiver-and-writer-drain`、`exclusive-volume-transfer` 为键，以对应 `.record` 文件原 bytes 的小写 SHA-256 为值。 |

观测、批准及记录需为执行器所有的私有普通文件。`kind` 接管使用上述批准格式。通用部署工具的
`hiroute.wal-takeover-proof/v1` 流程见[通用 WAL 登记指南](enterprise-wal-registration.zh-CN.md#5-接管撤销与异常恢复)。

```sh
: "${TAKEOVER_APPROVAL:?填写已审核批准文件的路径}"
: "${TAKEOVER_SHA256:?填写受信渠道提供的该批准文件摘要}"
wal register-static --pod "$POD" --before-file "$BEFORE_FILE" \
  --takeover-file "$TAKEOVER_APPROVAL" --takeover-sha256 "$TAKEOVER_SHA256"
wal register-static --pod "$POD" --before-file "$BEFORE_FILE" \
  --takeover-file "$TAKEOVER_APPROVAL" --takeover-sha256 "$TAKEOVER_SHA256" --apply
# 等 Management 投影包含新授权后，预览并触发一轮 Recreate。
wal restart-management
wal restart-management --apply
k rollout status deployment/hiroute-management --timeout=180s
wal receiver --pod "$POD"
```

该轮次保留全部历史坐标及卷绑定，变更该卷 holder 并加入当前三流。Management 在下一次启动时加载
新静态授权和 managed Tier 2 holder。维持围栏，完成本台的持久 ACK、原卷补传和适用的 Tier 2 核对，
再对 `hiroute-gateway-1` 重复本节。若 Pod UID 未变但容器重启，用无接管参数的
`wal register-static --pod "$POD"` 预览和 `--apply`，随后完成 Management 重载。

CAS 冲突或响应丢失后，用无接管参数的 `wal register-static --pod "$POD"` 预览。如果 holder 已更新，
从 `wal restart-management` 继续。同 Pod 又重启时，先补登当前静态 producer。若工具仍报告需接管批准，
先复核实际 ConfigMap、旧围栏和原卷证据；本次签发已过期或新进程身份变化时，重新预览并由原签发方复核。
批准绑定变更前的 authority 和同步配置。两者已演进而现场又无法重采旧进程时，把断点和真实原证据交给
部署和存储所有者处理，保留现有 WAL、历史授权及状态卷。

## 3. 并排投影并启动 v2

两台原卷交接、静态 ACK 和适用 Tier 2 核对成功后继续。阶段一在现有 ConfigMap 加入
`wal-authority-v2.json`，保持原 v1 文件可用，保留历史绑定并生成两台当前会话的 revision 1。
阶段二先校验 v2 已投影且仍绑定当前进程，再变更 `sync.json` 的两个 WAL 字段。
补丁保留其余全部 JSON 字段和其他 ConfigMap 键。管理端直到新进程启动才启用 v2。

```sh
wal stage-v2
wal stage-v2 --apply
# 若投影尚未收敛，等 kubelet 完成并重试 activate。
wal activate
wal activate --apply
wal restart-management
wal restart-management --apply
k rollout status deployment/hiroute-management --timeout=180s
wal receiver
```

有效配置的 WAL 字段如下。将这两个字段合入实际部署源的完整 `sync.json`。保留
`/run/authority` 整卷只读投影与同一个 `/state` PVC。保持每个 ConfigMap 的 UID，
由受信登记执行器持有授权数据写入权，部署工具避免覆盖 `wal-authority.json` 和
`wal-authority-v2.json`。镜像和 Pod UID 更新仍走接管流程。

```json
{
  "usage_authority_file": "/run/authority/wal-authority-v2.json",
  "usage_authority_reload": {
    "interval_ms": 1000,
    "checkpoint_file": "/state/runtime/wal-authority-checkpoint.json"
  }
}
```

`wal receiver` 核对单副本 rollout、投影内容和状态 PVC 上的 v2 检查点。可用
`wal receiver --pod "$POD"` 确认所选 Gateway 当前运行身份、已登记的三流和配置中的 Tier 2 模式。
检查点先于在线权限替换持久化。结合当前 Management 日志核对 `WAL authority loaded revision=1`，
热刷新核对 `WAL authority applied revision=`。若出现 `WAL authority fenced`，先完成恢复。
首次请求 v2 重启前会重新核对两个 staged session。静态窗口内任一容器重启时，按第 5 节撤下候选，
补齐静态登记和重载后重做 staging。

启动 v2 后若要逐台更新镜像或更换 Pod，暂停受影响流量和 watcher，复用第 2 节的
`takeover-before`、现场记录、`takeover-preview` 与签发步骤。发布入口改用 `wal reconcile`。

```sh
wal reconcile --before-file "$BEFORE_FILE" \
  --takeover-file "$TAKEOVER_APPROVAL" --takeover-sha256 "$TAKEOVER_SHA256"
wal reconcile --before-file "$BEFORE_FILE" \
  --takeover-file "$TAKEOVER_APPROVAL" --takeover-sha256 "$TAKEOVER_SHA256" --apply
```

ConfigMap 已发布的 revision 先完成整卷投影和 checkpoint 收敛，再运行 `wal restart-management`
及 `--apply`。启动会从原检查点加载 usage 和 managed Tier 2 的 holder。重试前读取 `wal receiver --pod "$POD"`
与实际 ConfigMap 的 holder 和 revision。若 CAS 已提交，继续接收端重载。若新 holder 的容器又重启，
先使已发布的 holder 生效，再用无接管参数的 `wal reconcile` 预览并用 `--apply` 补登该 Pod 的当前进程。
完成新、旧 producer 的持久 ACK 及适用 Tier 2 收包后，恢复 watcher 和该台业务。若部署使用独立静态
Tier 2 授权，由 Tier 2 所有者按原流程更新并核对其授权。

## 4. 启动受信 watcher 并观察健康

先确认本地安装了 Python 3 和 kubectl，当前 `PATH` 条目均为绝对路径；如显式设置
`KUBECONFIG`，每个条目也使用绝对路径。Mac 运维用户从持久 checkout 生成并启动
launchd 用户任务。它以当前用户身份运行，登录后启动，异常退出后由 launchd 重启。
需要开机即运行的无人值守执行器可以用已有的受信进程主管常驻运行
`python3 scripts/enterprise-wal-registration.py kind watch --apply`，提供同样的环境。
每个目标只启动一个写入者。

```sh
wal watch-plist
WATCH_LABEL=io.hiroute.kind-wal-registration
launchctl bootstrap "gui/$(id -u)" "$WAL_EVIDENCE/$WATCH_LABEL.plist"
launchctl print "gui/$(id -u)/$WATCH_LABEL"
wal health
```

等到首轮完成。重复启动前用 `launchctl print` 判断任务是否已加载。健康要求 watcher
仍持有本机监督锁、最近轮次有结果、目标 ConfigMap UID 和版本匹配 Management 检查点。
`kind-watch-health.json` 记录阻塞原因和时间。仅 Deployment Ready 无法证明登记完成。
若持续阻塞，同时检查 Management revision、指针、真实确认前缀和最老 WAL segment。
停止 watcher 时执行 `launchctl bootout "gui/$(id -u)/$WATCH_LABEL"`，保留运行目录。
现有持久授权仍由已加载的 v2 receiver 使用，后续新进程需要受信登记。
watcher 适用于原 Pod UID 和原 PVC UID 内的进程变化。它遇到未知 holder 或尚未完成的接收端重载时阻塞。
维护窗口停用 watcher 后可以用 `wal reconcile` 预览、`wal reconcile --apply` 手动登记同 Pod 新进程。
每轮仍需要当前投影、检查点及接收端状态收敛。

## 5. 回退与异常恢复

**启用前回退。** 在 Management 的 v2 重启尚未请求时，运行 `wal rollback` 预览。
首次 `wal rollback --apply` 将已切换的 WAL 配置恢复至静态文件。等静态配置投影、
`wal receiver` 通过后，再次预览并应用以移除候选 v2 键。若尚未改同步配置，只需移除
候选。保留已完成的 Pod 接管、当前静态授权、已生效的模板和原 PVC。若 v2 候选在切换前
遇到同 Pod 重启，用此路径撤下旧候选，完成静态登记后重新暂存。

**启用后恢复。** 一旦请求 v2 Recreate 或观察到已接受的 v2 检查点，保留状态卷、v2 授权及 lineage。暂停受影响流量，
停止 watcher，重新读取 ConfigMap 和 Management。投影落后时先等待 kubelet 收敛。
当投影缺失、版本过旧或同号内容冲突时，用当前 Management PVC 的已接受字节恢复。
对较新的投影保留原件，由所有者依据已接受历史及所有撤销记录设计更高修订。
工具恢复的是整个原快照，CAS 对比当前值并备份被替换的投影。跨控制代按
[正式恢复流程](management-pg-recovery.md#promote-a-restored-management-epoch) 处理。

```sh
wal recover-v2
wal recover-v2 --apply
wal receiver
```

若 Management 在回退期间自行重启并已经接受 v2，静态配置仍可能留在 ConfigMap。带着已接受的
检查点运行 `recover-v2`，先恢复确切 v2 投影键，再在下一轮预览及应用恢复 live `sync.json`。
在线模式先等待投影收敛，随后 `wal restart-management` 并核对接收端。离线模式保持 Management
停止直至这两项配置均恢复，再释放维护挂载并拉起原 Deployment。

若 Management 已无法启动，先暂停自动部署和 watcher。在独立维护窗口把指定
Deployment 缩为 0 并确认停止。由存储所有者从已固定 UID 的同一状态 PVC 只读取得
准确的 `/state/runtime/wal-authority-checkpoint.json` 和可信 SHA-256，
通过私有文件交给执行器。工具复核 Deployment 已停止、PVC 与基线一致、版本范围和摘要。
检查点缺失时，由所有者核清原状态卷、检查点目录实际权限、reload lock 的进程归属、首次激活日志与
客户端已发出的上报。启动曾读到 v2 而检查点缺失、或无法证明是否曾生效时，保持停机和证据保全，
由所有者确定可恢复的可信副本或正式恢复计划。脚本要求当前控制代上从原状态卷取得的检查点；
拟发布的 revision 1 和历史 v1 文件不能充当这个证据。

```sh
k scale deployment/hiroute-management --current-replicas=1 --replicas=0
k get pods -l app=hiroute-management
: "${ACCEPTED_CHECKPOINT:?填写已核验的状态 PVC 检查点副本}"
: "${ACCEPTED_SHA256:?填写可信来源的检查点摘要}"
wal recover-v2 --accepted-file "$ACCEPTED_CHECKPOINT" --accepted-sha256 "$ACCEPTED_SHA256"
wal recover-v2 --accepted-file "$ACCEPTED_CHECKPOINT" --accepted-sha256 "$ACCEPTED_SHA256" --apply
# 存储所有者完成只读维护挂载释放后恢复原单副本。
k scale deployment/hiroute-management --current-replicas=0 --replicas=1
k rollout status deployment/hiroute-management --timeout=180s
wal receiver
```

从恢复后的 Management 核对 revision、正常 Sync 确认、持久 ACK 和适用 Tier 2 后再恢复流量。
全程保留 WAL 原记录和原确认文件。

## 6. 请求、同 ID 持久 ACK 与异常用例

从专用隔离环境进行。使用正常员工授权，参照 [双 Gateway 验收](enterprise-deployment-acceptance.md#6-external-smoke-and-final-evidence--外部验收入口)
逐台直连，通过 Management CLI 的实际 timeline/receipt 确定本次唯一的逻辑 request ID
及 receipt ID，核对回执中的实际原生产者、计价和费用。Provider 的请求头或响应 ID
与 HiRoute 逻辑 ID 独立。每个用例使用明确的请求窗口与目标 Pod，避免混入并发样本。

```sh
: "${POD:?选定本次直连的 Gateway Pod}"
: "${REQUEST_ID:?本次真实逻辑请求 ID}"
: "${RECEIPT_ID:?本次真实持久回执 ID}"
wal ack --pod "$POD" --request-id "$REQUEST_ID" --receipt-id "$RECEIPT_ID" --current
```

`ack` 校验正常 CLI 返回的同一 request/receipt ID、完整 execution facts、原生产者和当前
选定卷，并校验 Gateway 持久前缀的索引及 checksum。最大 fact sequence 必须被同一流的
累计 ACK 覆盖。成功核对记录按 request/receipt ID 单独留存。检查历史补传时用 `--historical`，
使用该原卷上在切换前已确认写入 WAL 但尚未收到管理 ACK 的已知请求，保留切换前的 producer、
待补传 sequence 和确认前缀证据。重放后核对同一持久回执、已推进的前缀与唯一计费记录。
managed Tier 2 需通过新 holder 上发起的已授权隔离请求，在 Management 核对同一逻辑请求的实际
Tier 2 lifecycle 收包及可用的持久证据。工作区启用 Content 时核对适用的收包。单独记下 Tier 1
确认、Tier 2 收包和工作区策略。刚加载的 holder 数和 Tier 1 ACK 无法证明该次 Tier 2 收包。

| 场景 | 在隔离环境执行 | 通过判据 |
| --- | --- | --- |
| 同 Pod 容器重启 | 保存旧 Pod UID、PVC UID、container ID 及 restartCount，在验证窗口通过已有受权故障注入令目标容器进程退出，保持 Pod；用 `k get pod "$POD" -o json` 和 `wal health` 核对，再直连并运行 `wal ack ... --current` | Pod UID 和 PVC UID 相同，container ID、进程 epoch 和三流 producer 更新，历史授权仍在，新 revision 已载入，准确回执被持久 ACK 覆盖 |
| 停 watcher 后的同 Pod 补传 | `launchctl bootout` 后在同 Pod 触发新进程，记录待补传请求，经 `launchctl bootstrap` 恢复后用 `wal health` 和 `wal ack --current` 验证 | 停止期间的新生产者维持待传，恢复时仍在运行的进程随后登记，原 ID 补传且只计一次 |
| 原卷历史补传 | 使用接管前登记过的 producer，按上文保留在原卷的待补传证据，然后对新 holder 运行 `wal ack --historical` | 新 holder 使用原 producer 坐标补传，前缀覆盖原 sequence，持久回执和计费只出现一次 |
| 过期、无依据或冲突 | 使用下方 Python 回归。隔离集群可运行本手册的接管预览及发布预览，使用过期批准或缺少现场记录的副本 | 拒绝过期、缺证、旧进程指针、错 holder、跨卷绑定和 CAS 冲突。失败前后权限、撤销和历史绑定相同 |
| 隔离坏投影 | 使用测试环境所有者准备的同 revision 冲突夹具，记录已接受检查点状态。观察 fenced，再用 `wal recover-v2` 预览及应用，同 ID 再核对 | fence 期间无新持久 ACK；恢复只采纳可信检查点，完整原回执最终持久且只计一次 |
| 逐台平滑接管 | 按第 2 节逐台操作；每台在恢复业务前查询该台供给的收据、已知积压和适用的 Tier 2 收包 | 保留原 PVC UID、全部原绑定及其坐标，拒绝旧 holder；原生产者补传和新生产者计费都可核验 |

```sh
python3 scripts/test-enterprise-wal-registration.py
python3 scripts/test-enterprise-wal-kind.py
```

以下命令可在隔离验证环境触发同 Pod 重启。记录执行前后的 UID、容器 ID 和 restartCount，
等待容器实际变化后再查健康。Gateway 的 PID 1 处理 SIGTERM 并按产品流程排空。

```sh
k get pod "$POD" -o jsonpath='{.metadata.uid}{" "}{.status.containerStatuses[?(@.name=="gateway")].containerID}{" "}{.status.containerStatuses[?(@.name=="gateway")].restartCount}{"\n"}'
k exec "$POD" -c gateway -- sh -ec 'test "$(cat /proc/1/comm)" = hirouted && kill -TERM 1'
# 容器 ID 变化后再读一次上面的身份命令。
k wait --for=condition=Ready "pod/$POD" --timeout=180s
wal health
```

离线用例使用合成元数据。运行证据应绑定实际候选提交、镜像和真实 Pod/PVC/进程身份。
静态授权预检覆盖初始部署与投影。真实围栏、接收端排空、独占原卷、
首次 v2 启动、Tier 2 收包和持久补传须由环境所有者完成现场验收。
