# 本地 kind 启用 Gateway Redis 内容加密

本手册的示例目标为 `kind-hiroute-example` 的 `hiroute-system` namespace、`enterprise/main`
工作区及现有两副本 `OnDelete` Gateway。新集群按[企业 Kubernetes 启动手册](enterprise-kubernetes.zh-CN.md)
部署。切换复用 Gateway 的 `--redis-content-key-file`，为共享 AgentHistory 主记录和 prepared
记录启用 AES-256-GCM。Redis 密码、CA、管理端根密钥、会话 HMAC、账本及额度沿用原配置。

使用前按受信部署清单修改[示例配置](../deploy/kubernetes/local-kind/wal-registration.json)中的
context、namespace、workspace 和最少生产者数量，并让下面的环境变量与配置一致。

## 先判断是否可以接续

Gateway 按配置读取一种格式。开启加密后，现有明文主记录无法导入，明文 prepared 或 delivered
候选也会失去接续能力。关闭加密后，AES-GCM 记录同样无法导入。加密记录绑定精确 Redis 地址，
涉及不同主记录、prepared 地址或密钥的替换均无法读取。Redis 健康与 Gateway Ready 只证明
连接或启动成功。历史可读性需要跨副本的业务验证。

本工具支持**无存量正文的切换**。仓库现有 Gateway 能读取和写入原生加密格式，但没有对
存量明文执行原位重写的运维接口。切换的前置评估覆盖所用 Redis DB 和整个配置前缀内的
AgentHistory 主记录及 prepared 记录，包含旧控制代。工具保留原记录、过期时间、索引和 gap
标记。它对 Redis 只执行认证、选库、角色检查、`SCAN` 与 `PTTL`，只报告计数和最长剩余
有效期，单位毫秒。评估期间正在写入的缓存可能变化，最终以围栏内的重新评估为准。

- `main` 或 `prepared` 大于零时，继续沿用当前模式，保持原客户端的接续能力。
  若当前是明文且历史仍需接续，暂停本次切换，保留原密钥配置及原卷。由历史所有者决定
  是否需要另行交付并验证能保留原地址、历史、交付证据和 TTL 的原位转换。
- 只有历史所有者确认现存历史已无接续需求，才可选择等待其按原 TTL 自然过期。
  等待可能造成旧客户端丧失原有的上下文或接续证据，由历史所有者确定能否接受。
  `no_expiry` 大于零或 `unexpected` 大于零时交由历史所有者核实，继续使用原模式。
- 启用前的最终评估要求 `main`、`prepared`、`unexpected` 均为零。已存在的 `gap`
  和索引仍保留。零计数只表示评估时该地址范围没有存量正文。工具无跳过此检查的参数。

## 固定目标、保管密钥并预览

把本次切换排在[非 root 迁移](enterprise-kind-permissions.zh-CN.md#3-gateway-逐-ordinal-迁移)
完成之后。先核对 Management 和两个 Gateway 的目标运行身份、原卷、WAL 授权与持久 ACK，
以及适用的 managed Tier 2 holder 重载证据。执行该窗口的 `perm finish` 后，确认模板和
实际 Pod 均无临时调度门，再保存本次 Redis 预检的基线。在 Redis 窗口内冻结权限迁移和
镜像替换。权限变更需另开窗口。

从可信执行主机运行，复用已授权的 kubeconfig、Redis 运维账户和私有 CA/密码文件。
账户需能读取实际 TLS 主库的 `ROLE`、目标 DB 的 `SCAN` 和 `PTTL`。根据旧 Gateway
仍在服务时的受信部署记录核对原 Redis URL、DB、前缀和工作区，保存原目标摘要。权限迁移后
两台必须仍连接该目标。若指向新主库、DB、前缀，或旧目标的连续性证据缺失，暂停切换。
工具使用 URL 中的 TLS 主机名验证证书。需要端口转发时，由运维所有者核对实际转发路径
仍通往原主库及 DB，在预览、应用及回退间保持该绑定，并在每次重连后重新核对。

准备权限为 `0600` 的运维连接 JSON。填写实际非凭据 URL 和原前缀，密码和 CA
字段仅引用既有文件，密码文件同样保持私有。直连时删除 `connect_host` 和
`connect_port` 两个可选字段。端口转发时填该受信转发的监听地址和端口。

```json
{
  "endpoint": "rediss://redis.example.invalid:6379/0",
  "prefix": "replace-with-existing-prefix:",
  "username": "existing-operator",
  "password_file": "/private/operator/redis.password",
  "ca_file": "/private/operator/redis-ca.pem",
  "connect_host": "127.0.0.1",
  "connect_port": 16379
}
```

```sh
export KUBE_CONTEXT=kind-hiroute-example NS=hiroute-system WORKSPACE=enterprise/main
: "${REDIS_ACCESS:?填写私有运维连接 JSON 的路径}"
: "${LAUNCH_REVIEW:?填写已审阅的私有启动基线 JSON 路径}"
k() { kubectl --context "$KUBE_CONTEXT" -n "$NS" "$@"; }
rc() {
  python3 scripts/enterprise_kind_redis_content.py --redis-access "$REDIS_ACCESS" \
    --launch-review "$LAUNCH_REVIEW" "$@"
}
```

启动基线由部署所有者审阅并保存在私有文件中，在整个切换期间使用同一份内容。

- 从 `perm finish` 后的原 StatefulSet 记录 `controller_uid` 和 `template_sha256`。
  摘要输入为 `.spec.template`，若 `.spec.template.spec.volumes` 为空则移除该字段。
  `target_sha256` 的输入是旧部署的 `[Redis URL, 前缀, 工作区]`。两个摘要都用
  `hashlib.sha256(json.dumps(value, sort_keys=True, separators=(",", ":")).encode()).hexdigest()`。
- 从经审阅的构建产物核对镜像引用、摘要、镜像配置的 `Entrypoint`、最终二进制路径和
  启动参数。将产物与两个节点上的实际 `containerStatuses[gateway].imageID` 绑定，
  原样记录这个带摘要的字段，包括运行时可能返回的 URI 前缀。使用本地标签时还需在替换前
  确认所有可能接管节点的缓存及拉取策略均指向同一已审阅产物。变更镜像后重新执行前置验收。
- 包装器场景保留模板的空缺 `command`，`entrypoint` 必须是
  `["/usr/local/bin/hiroute-local-launch"]`。基线中记录最终 `argv0` 的实际拼法和包装器额外
  前置或追加的 managed Tier 2 参数。若 Tier 2 参数已全部写在 Pod `args` 中，
  使用空 `tier2_args`。直接启动继续使用显式 `hirouted`，填实际的 `command` 作为
  `entrypoint`，`tier2_args` 填空数组。

```json
{
  "controller_uid": "REVIEWED_CONTROLLER_UID",
  "template_sha256": "REVIEWED_POST_PERMISSIONS_TEMPLATE_SHA256",
  "target_sha256": "REVIEWED_ORIGINAL_REDIS_TARGET_SHA256",
  "launch": {
    "image": "REVIEWED_GATEWAY_IMAGE_REFERENCE",
    "image_id": "REVIEWED_RUNTIME_IMAGE_ID_WITH_SHA256",
    "entrypoint": ["/usr/local/bin/hiroute-local-launch"],
    "executable": "/usr/local/bin/hirouted",
    "argv0": "/usr/local/bin/hirouted",
    "tier2_args": ["--tier2-content-directory", "/run/hiroute-content/spill",
                   "--tier2-timeout-ms", "5000", "--tier2-managed-content"]
  }
}
```

按实际部署填写以上值，文件权限使用 `0600`。脚本用 Pod 内的 `sh`、`readlink`、`awk`、
`id` 和 `sha256sum` 核对容器 PID 1 的可执行路径、运行 UID 和 NUL 分隔参数的摘要。
密钥和原始进程参数留在容器内。核对覆盖 Redis 参数、Pod 名称、UID、namespace、
ServiceAccount、WAL 和 managed Tier 2 参数。包装器须以 `exec` 启动 `hirouted` 并保留模板参数。
脚本支持参数中的字面值、所需 ConfigMap 值和 Pod 身份字段的 Downward API 引用。
遇到未预期的镜像入口、额外的参数变换、Pod 模板差异或缺少审阅证据时保留原模式。

```sh
rc preview
```

把预览中的两份 `wal_claim_uids` 与现有 WAL 登记证据核对。脚本采用仓库的本地
kind profile，核对两份独占 Bound PVC 和 `OnDelete` 策略。独立记录目标控制器和
原 holder。由已有的 Secret 管理渠道准备同 namespace 的不可变 Secret
`hiroute-redis-content-key`，其中唯一供 Gateway 挂载的条目是 `content.key`。
材料为独立随机的 32 字节密钥，用 64 个十六进制字符编码，可带一个末尾 LF 或 CRLF。
保管同一份密钥以供恢复。通过密钥文件导入，避免将其传入命令参数、环境变量、
配置图、日志或证据。若采用 kubectl，可由 Secret 所有者在目标名称尚不存在时执行：

```sh
: "${CONTENT_KEY_FILE:?填写受私有权限保护的现有密钥文件路径}"
k create secret generic hiroute-redis-content-key --from-file="content.key=$CONTENT_KEY_FILE"
k patch secret hiroute-redis-content-key --type=merge -p '{"immutable":true}'
```

Secret 已存在时，核对其来源、用途和不可变属性。保留原对象及原材料。工具只读取 Secret
的 UID 和不可变属性，模板挂载同一 Secret 的单个文件，投影权限使用 `0440`，由现有
非 root UID 和 Pod `fsGroup` 读取。工具拒绝不符合条件的模板，避免接管时临时提高权限。

## 在维护围栏内切换

由运维所有者同时暂停两台的业务入口，排空已接收请求、长流、prepared 写入及 WAL
在途操作。持续阻止直连 Pod、既有 port-forward、其他进程或副本向同一 Redis
范围写入历史。冻结会替换 Pod、改写 StatefulSet、切换密钥或执行 Redis 恢复的部署自动化。
`--writers-fenced` 表示运维所有者已实际完成这些步骤，脚本无法从 Kubernetes Ready 或
Redis 空扫描证明外部围栏。两个窗口中的任意一个失去围栏时，保留当前配置并重新核实。

先准备[原 WAL 卷接管流程](enterprise-wal-local-kind.zh-CN.md#2-保持静态接收逐台接管原卷)。
使用静态授权时，按该手册在旧 holder 尚在时保存预检基线并暂存登记指针。已启用 v2 时，
按同一手册的 v2 接管流程暂停 watcher 并准备受信接管证明。保留原控制器、PVC、
生产者、注册指针和回执。预览旧缓存后再进入正式围栏，避免仅为等待缓存过期而停掉业务。

```sh
rc enable
: "${ENABLE_CONFIRM:?填写本次 enable 预览返回的 confirmation}"
rc enable --apply --writers-fenced --confirm "$ENABLE_CONFIRM"
```

预览无变更。应用前重新评估 Redis，并绑定 StatefulSet UID、部署代、模板、两个进程身份、
原 PVC UID 和 Secret UID。JSON Patch 使用对象 UID 与 resourceVersion 作 CAS。
`enable` 只暂存密钥参数、独立 Secret 投影和本次记录，原有两个 Pod 仍使用旧模板。
在业务围栏内逐个替换 Pod，维持原 PVC 和正常终止宽限期。每个 ordinal 在旧 holder
离场前运行 WAL 接管预检并保存 before-file。在替换和登记时使用同一份 before-file
及独立可信的 takeover 摘要，依 WAL 手册
完成受信接管、授权加载和适用 Tier 2 holder 重新加载，再更换另一个 ordinal。
第一次替换至两个 Pod 模式一致之间保留全局业务围栏，允许原 WAL 上报和管理操作。
把仍需真实业务请求证明的持久 ACK、历史接续和 Tier 2 核对留到两个 Pod 均验证通过之后。
原轮次中的 WAL 积压可先使用既有的只读回执及持久前缀证据核查。

```sh
rc verify
rc complete
: "${COMPLETE_CONFIRM:?填写本次 complete 预览返回的 confirmation}"
rc complete --apply --writers-fenced --confirm "$COMPLETE_CONFIRM"
```

`verify` 从两台 Ready Pod 核对原镜像摘要、实际 PID 1、同一 Redis 绑定、固定的不可变
Secret UID、非 root 读权限与 Redis 健康，并复核两份原 WAL PVC。检查期间 Pod 或容器
发生变化时重新预览。执行 `complete` 前，复核两台的 WAL 证据，决定是否结束
可自动回退的窗口。`complete` 只标记切换已确认，仍要求围栏和零存量正文；此后才允许
受控的测试请求。保持普通流量围栏，先向一台发起专用会话并由另一台以同一会话接续，
然后换方向。核验完整主历史、可用的 prepared 或 delivered 证据、未新增 gap 和原卷的
同 ID 持久 ACK，并核对适用的 Tier 2。只保存聚合结果，不保存正文、原始 Redis 回复
或秘密。完成后，把同样的参数及挂载合入实际本地部署源，再恢复业务流量和部署自动化。
任何自动化覆盖模板都可能使未来 Pod 使用错误模式。

## 启用前回滚

若仍处于 `pending` 且尚未产生加密正文，保留全局业务围栏。预览和应用回滚都要通过
同样的 Redis 评估。Pod 因已知投影故障启动失败时，若原基线、模板、可确认的 Pod 身份、
WAL 和历史条件仍成立，可以在围栏内回退 pending 模板。回滚只撤下本次专属参数、
投影和标记，保留 Secret、原配置和 WAL。

```sh
rc rollback
: "${ROLLBACK_CONFIRM:?填写本次 rollback 预览返回的 confirmation}"
rc rollback --apply --writers-fenced --confirm "$ROLLBACK_CONFIRM"
```

按 WAL 指南逐个替换仍带加密挂载的 Pod，核对原 PVC UID、授权、历史生产者和持久
回执。确认两台均为明文模式且 `rc verify` 通过，再恢复流量。若模板更新超时或状态
不明，先运行 `rc preview` 查看当前模板和 Pod 模式。已变更的 Pod 仍按原卷接管处理。

已确认启用或发现活跃正文时，自动降级关闭。保持现有加密模板和原密钥，留在围栏内排查
投影、权限、Redis 连接或 WAL 接管。业务验证若已经写入了加密历史，保留这些记录，
由历史所有者决定恢复路径。禁止通过重新生成 Secret、移除密钥、改前缀或清理 Redis
来恢复可用性。这次切换仅影响现有 Gateway 后续共享正文的写入格式。Redis 的历史
持久化文件和备份沿用各自的保留策略。

旧工具签发的切换标记缺少模板和启动基线绑定。若实际环境已有这类标记，保留标记、
模板和原密钥，交由部署及历史所有者在围栏内核实当前运行模式与恢复路径。
