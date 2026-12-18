# 全新企业部署：登记 WAL 并启用持久计费

本节承接[企业 Kubernetes 部署](enterprise-kubernetes.zh-CN.md)，适用于**新工作区、
全新专用 WAL PVC、两个 Gateway 均未重启的首次登记**。先完成正常来源、价格、Plan
和员工授权，登记完成前不要放行员工模型流量。管理端初次省略 `usage_authority_file`
只提供同步；同步就绪、模型 HTTP 200 都不代表用量已持久计费。

已有授权、多个原注册文件或卷曾被使用时，保留证据并使用后面的自动登记或接管流程。
审查已有本地 kind 部署时，使用[分阶段 v2 迁移手册](enterprise-wal-local-kind.zh-CN.md)。
格式与权限契约见 [Management Gateway SyncConfig](management-gateway-sync.md#discover-the-epoch-and-register-wal-ownership)。
本节命令不重置 PG、发布态或 Gateway WAL。

## 1. 采集真实控制代、Pod/PVC 和三个原注册

在仓库根目录运行，需要 Python 3、`kubectl`，容器需有 `find`、`cat`。运维身份需能
读取工作负载/PVC、exec，以及更新目标 ConfigMap/Deployment；不需要导出 Secret。
沿用主指南已显式选择的 `KUBE_CONTEXT`、`NS` 和 `WORKSPACE`；缺失时停止，不能回退到
kubectl 当前默认 context。更换 namespace/workspace 时，先同步
修改部署清单的 namespace、服务 DNS、`gateway_namespace` 和两端 workspace 参数。

```sh
: "${KUBE_CONTEXT:?先按主指南显式设置目标集群 KUBE_CONTEXT}"
: "${NS:?先按主指南设置 NS}"
: "${WORKSPACE:?先按主指南设置 WORKSPACE}"
export KUBE_CONTEXT NS WORKSPACE
umask 077
export WAL_EVIDENCE="$(mktemp -d "${TMPDIR:-/tmp}/hiroute-wal-first.XXXXXX")"
kubectl --context "$KUBE_CONTEXT" -n "$NS" get pods,pvc -o wide
python3 scripts/enterprise-wal-registration.py capture
```

首次部署的三个子命令只查询、exec 和生成本地文件。自动登记和撤销另有写入选项。
[辅助脚本](../scripts/enterprise-wal-registration.py)

| 命令 | 结果 |
| --- | --- |
| `capture` | 运行 `hiroute-management-db --config /run/pg-config/runtime.json gateway-epoch --workspace "$WORKSPACE"`，要求已提交控制代且 `recovery_ready: true`；保存控制器、Pod/PVC、原始注册 bytes/hash；生成 `wal-authority.json` |
| `prepare` | 复核控制代、Gateway Pod UID/容器实例/PVC UID 未变；读取当前 ConfigMap/Deployment，生成尚需应用且有并发保护的 patch 文件 |
| `verify` | 读取两台 Gateway 的持久 `confirmed-prefix-*.json`，验证 schema、坐标、文件名和 checksum |

`WAL_EVIDENCE` 必须是当前有效用户所有的现有目录（如 `0700`），禁止符号链接及组/其他用户访问。
脚本在同一目录内将临时文件同步到磁盘后原子替换目标。采集和准备均要求查询控制代前后，
Management Pod 未进入删除流程、容器仍为 Ready，且 Pod UID、容器 ID 与重启次数一致。

采集对齐[部署清单](../deploy/kubernetes/gateway.yaml)：StatefulSet `hiroute-gateway`、
容器 `gateway`、SA `hiroute-gateway`、Pod `hiroute-gateway-{0,1}`；各自的
`wal-hiroute-gateway-{0,1}` PVC 具有不同不可变 UID。卷 `wal` 挂载
`/var/lib/hiroute/wal`，`--wal-directory` 是 `/var/lib/hiroute/wal/records`。
每个进程的一份 `producer-<sha256>.json` 含 `execution_fact`、`run_relation`、
`native_continuation` 三个原始 identity。采集要求容器已 Ready、没有中途重启，
并拒绝其他可见非终态 Pod 引用同一 PVC。

运维方仍须通过可信部署/存储视图确认这是新专用卷、没有控制器外旧写入者。
TokenReview、PVC 名称和 `ReadWriteOnce` 本身不能证明独占归属。原注册仅证明
producer 坐标，不能让 Gateway 自行授予 PVC 权限。

预期输出为 **2 mounts、6 producers**。完整生成文件的结构如下，缩略示例不能直接安装：

```json
{
  "schema": "hiroute.management-wal-registrations/v1",
  "workspace_id": "enterprise/main",
  "control_epoch": "PG 已提交控制代",
  "mounts": [{
    "volume": {"workspace_id":"enterprise/main","control_epoch":"同一控制代","claim_uid":"真实 PVC UID"},
    "holder": {"namespace":"hiroute-system","service_account":"hiroute-gateway","pod_name":"hiroute-gateway-0","pod_uid":"真实 Pod UID"}
  }],
  "producers": [{
    "volume": {"workspace_id":"enterprise/main","control_epoch":"同一控制代","claim_uid":"同一 PVC UID"},
    "producer": {"producer_epoch":"原始值","stream":"execution_fact","producer_id":"原始值","stream_id":"原始值"}
  }]
}
```

原文件的 `channel` 转成授权文件的 `stream`；其他 producer 坐标保持原值。
`possible_tail_gap: true` 表示没有完整易失尾部封口，不能推断确定丢失条数。
若采集失败，不清理原卷；换一个新的私有证据目录重查，保留失败目录。

## 2. 安装管理端专属授权并重启接收器

授权文件能授予计费接收权限，应只由可信管理部署者更新。Gateway SA 不能写该
ConfigMap 或修改管理 Deployment，Gateway 容器不挂载此文件。
以下使用 `create`，同名已存在即失败，避免覆盖历史 holder/producers。

```sh
python3 scripts/enterprise-wal-registration.py prepare
kubectl --context "$KUBE_CONTEXT" -n "$NS" create configmap hiroute-wal-authority \
  --from-file="wal-authority.json=$WAL_EVIDENCE/wal-authority.json"
kubectl --context "$KUBE_CONTEXT" -n "$NS" patch deployment hiroute-management \
  --type=strategic --patch-file "$WAL_EVIDENCE/management-mount.patch.json"
kubectl --context "$KUBE_CONTEXT" -n "$NS" rollout status deployment/hiroute-management --timeout=180s
```

执行每条命令后检查成功，再执行下一条；失败不能跳过检查强行覆盖。安装步骤使用的两个 patch：

- 为管理容器 `management` 增加 `wal-authority` 卷及 `/run/authority` 只读挂载，
  来源为 `hiroute-wal-authority`、模式 `0444`；保留原 `config`、PG、根密钥及 `/state`。
  Deployment resourceVersion 也参与并发检查。
- 对 `hiroute-management-config` 的 `sync.json` 做 resourceVersion 和原值 `test`，
  生成的补丁新增 `usage_authority_file: "/run/authority/wal-authority.json"`；保留其他键、
  `budget_redis`、TLS、策略及已有配置。

Deployment 状态更新也会改变 resourceVersion；并发冲突时保留证据，重跑 `prepare`，
检查新补丁后重试尚未成功的 patch，**不要移除版本检查，也不要重跑已成功的 create**。
`prepare` 读取当前资源版本并保留其他配置。旧补丁改名留存。如果挂载已完成且在线授权与
本地文件一致，`prepare` 只生成新的同步配置 patch。若已存在不同授权或 holder 改变，
脚本拒绝继续首次安装。同步配置已修改时，先核对实际配置，再继续下方的重启和核对。

[管理清单](../deploy/kubernetes/management.yaml)采用单副本 `Recreate`。挂载先完成一轮
更新，确保后续启动均有授权文件。同步配置更新后，等 kubelet 把新配置投影到现有管理
Pod，再显式重启 Management，使接收器在启动时加载授权。两次更新均会短暂中断同步，
Gateway 保留 WAL 并重试。整个过程保持 Gateway 运行。将相同字段和挂载纳入实际
GitOps/部署源，防止下次部署撤销授权。

使用支持 managed Tier 2 的管理镜像时，基于首次登记工具生成的同步补丁增加
`tier2`。最终部署源的 `sync.json` 保留原字段，并包含以下两个成员。

```json
{
  "usage_authority_file": "/run/authority/wal-authority.json",
  "tier2": {
    "managed_capture": true,
    "max_batch_records": 128,
    "max_batch_bytes": 4194304,
    "max_in_flight": 8,
    "timeout_ms": 3000
  }
}
```

生成并应用管理端最终配置。保留原补丁的两个并发检查。若集群已安装账务授权，
从当前 ConfigMap 读取 resourceVersion 和原有 `sync.json` 作为两个 `test` 的值，再仅
更新 `tier2`。

```sh
python3 - <<'PYTHON'
import json
import os
from pathlib import Path

evidence = Path(os.environ["WAL_EVIDENCE"])
patch = json.loads((evidence / "sync.patch.json").read_text())
edit, = [op for op in patch if op["op"] == "replace" and op["path"] == "/data/sync.json"]
sync = json.loads(edit["value"])
assert sync["usage_authority_file"] == "/run/authority/wal-authority.json"
assert sync.get("tier2") is None
sync["tier2"] = dict(managed_capture=True, max_batch_records=128, max_batch_bytes=4194304,
                     max_in_flight=8, timeout_ms=3000)
edit["value"] = json.dumps(sync, indent=2) + "\n"
(evidence / "sync.managed.patch.json").write_text(json.dumps(patch, indent=2) + "\n")
PYTHON
kubectl --context "$KUBE_CONTEXT" -n "$NS" patch configmap hiroute-management-config \
  --type=json --patch-file "$WAL_EVIDENCE/sync.managed.patch.json"
```

保留同一只读 WAL 授权挂载，managed 模式由可信 WAL mount 建立持有者范围。首次
sync-only 启动省略上述两个成员。这里配置的是接收能力，正文采集由工作区策略授权，
新工作区默认 OFF。核对 Pod 实际挂载的完整 `sync.json` 包含上述两个成员，再执行
重启，之后核对启动配置和 Gateway 确认状态。

若下方检查尚未匹配，等待 ConfigMap 投影更新后重试，成功后再执行重启。

```sh
kubectl --context "$KUBE_CONTEXT" -n "$NS" exec deployment/hiroute-management -c management -- \
  cat /run/config/sync.json | python3 -c '
import json, sys
sync = json.load(sys.stdin)
assert sync["usage_authority_file"] == "/run/authority/wal-authority.json"
assert sync["tier2"]["managed_capture"] is True'
kubectl --context "$KUBE_CONTEXT" -n "$NS" rollout restart deployment/hiroute-management
kubectl --context "$KUBE_CONTEXT" -n "$NS" rollout status deployment/hiroute-management --timeout=180s
```

核对新管理 Pod 的挂载内容：

```sh
export MANAGEMENT_POD="$(kubectl --context "$KUBE_CONTEXT" -n "$NS" get pods \
  -l app.kubernetes.io/name=hiroute-management -o jsonpath='{.items[0].metadata.name}')"
kubectl --context "$KUBE_CONTEXT" -n "$NS" exec "$MANAGEMENT_POD" -c management -- \
  cat /run/authority/wal-authority.json > "$WAL_EVIDENCE/authority.mounted.json"
cmp "$WAL_EVIDENCE/wal-authority.json" "$WAL_EVIDENCE/authority.mounted.json"
kubectl --context "$KUBE_CONTEXT" -n "$NS" exec "$MANAGEMENT_POD" -c management -- \
  cat /run/config/sync.json > "$WAL_EVIDENCE/sync.mounted.json"
python3 -c 'import json,os,pathlib; p=pathlib.Path(os.environ["WAL_EVIDENCE"]); sync=json.loads((p/"sync.mounted.json").read_text()); assert sync["usage_authority_file"]=="/run/authority/wal-authority.json"; assert sync["tier2"]["managed_capture"] is True'
```

首次登记使用 v1 格式，监听器在启动时解析。核对 ConfigMap 投影后，还需确认监听器已加载。
保留成功 rollout、新管理 Pod UID，并核对两个 Gateway 的 Pod UID、容器 ID 和原注册
仍与 `origins.json` 一致。多管理副本不能直接套用此单副本流程，必须协调全部接收器。

## 3. 真实请求与持久计费确认

按[主部署指南](enterprise-kubernetes.zh-CN.md)用正常员工授权，分别向两台 Gateway
直连发一条真实模型请求；这会产生供应商费用。使用已生效价格、固定 Native 模型，
保存实际 request/receipt ID，并通过管理 CLI 查到持久 receipt、逐页 facts 和费用。
需要自动核对两端 producer、价格与用量时，可使用已有
[外部双 Gateway 验收驱动](enterprise-deployment-acceptance.md#6-external-smoke-and-final-evidence--外部验收入口)。

```sh
python3 scripts/enterprise-wal-registration.py verify
# 将真实验收回执 ID 赋给 RECEIPT_ID，不能使用示例或上一轮 ID。
: "${RECEIPT_ID:?先设置本次真实验收回执 ID}"
kubectl --context "$KUBE_CONTEXT" -n "$NS" exec "$MANAGEMENT_POD" -c management -- \
  sh -ec 'cd /state/project && exec /usr/local/bin/hiroute sessions receipt "$1" --output json' \
  sh "$RECEIPT_ID" > "$WAL_EVIDENCE/receipt.json"
```

`verify` 要求每台本次 `execution_fact` producer 均有正数累计前缀，并将确认原 bytes
与摘要保存到私有证据目录；未产生事实的另外两类流不要求凭空出现确认。
还须核对验收请求所有事实的 sequence 均不超过该 producer 的 `through`，
以及正常 CLI 的币种、冻结价格、输入/输出/cache 用量和费用一致。

没有确认时保留 WAL，等待重试并诊断权限、控制代、PG；不能手写确认文件、删除 segment，
也不能把丢失证据 ACK 当成用量 ACK。正数持久前缀证明 Gateway 已落盘经核验的累计 ACK；
完整业务成功还需要实际请求与持久 receipt/facts/value 关联。证据包含业务元数据，
保持私有，不默认公开上传。

## 4. 启用自动登记与热刷新

适用于上文的单副本 `Recreate` Management 和双副本 Gateway StatefulSet。沿用已经
信任的部署执行器身份，允许读取 Pod、PVC、StatefulSet 和 Deployment，在指定容器
执行登记检查，以及更新既有 `hiroute-wal-authority` ConfigMap。让受信部署执行器
运行自动登记，将 ConfigMap 内容交给同一写入者。GitOps 应保留对象和挂载的管理，
并让登记执行器管理 `data.wal-authority.json`，避免回写过期内容。Gateway 继续使用
原 Pod 绑定 Token，Management 继续使用原 TokenReview 权限。

1. 先按首次流程安装 v1 权限并核对持久 ACK。使用匹配的 Management 和 Gateway
   构建。Gateway 清单指定 `HIROUTE_WAL_REGISTRATION_FILE`，进程在成功安装
   同步代后写入当前注册文件的定位信息。部署工具通过容器 PID 1 的启动时钟和
   Linux boot ID 复核其来源，并读取和校验该进程的三流原文件。对既有
   `OnDelete` StatefulSet，新增环境变量需逐台替换 Pod 并使用下节的接管证明。
2. 从原来的受信运维环境准备私有 `WAL_EVIDENCE`，保持原 ConfigMap 整卷只读
   投影到 `/run/authority`，保留 Management 的 `/state` PVC。先预览，再用
   以下命令将 v1 历史升级为 v2 的第 1 版。修改现有部署源 `sync.json`，加入
   `usage_authority_reload`。核对新配置的实际投影，然后重启单副本 Management
   使 v2 接收配置生效。切换期间暂停业务流量直至新接收器及持久 ACK 已核对。
3. 在现有运维主机或受信部署执行器上配置常驻任务执行 `watch`，使用其现有
   Kubernetes 上下文和权限。若不存在具备权限的执行器，保留手工登记流程。
   建议运维监控任务退出、持续 `blocked` 和长期无法取得持久确认。

```sh
python3 scripts/enterprise-wal-registration.py reconcile --initialize
python3 scripts/enterprise-wal-registration.py reconcile --initialize --apply
```

```json
{
  "usage_authority_file": "/run/authority/wal-authority.json",
  "usage_authority_reload": {
    "interval_ms": 1000,
    "checkpoint_file": "/state/runtime/wal-authority-checkpoint.json"
  }
}
```

```sh
python3 scripts/enterprise-wal-registration.py watch --interval-seconds 30 --apply
```

同 Pod 重启后，`watch` 会在当前 PVC UID 和 holder 均匹配时自动登记当前三流
producer。它保持原绑定并用 ConfigMap UID、resourceVersion 和原数据做原子
比较后写入。每轮需核实全部活跃卷，任何检查失败则整轮重查。未给 `--apply`
时可预览变更。管理端还要等当前会话经 SyncConfig 确认，才能提交持久计费或
Tier 1 loss evidence。历史 WAL 由新进程使用原 producer 坐标补传。

## 5. 接管、撤销与异常恢复

**更换 Pod UID。** 由部署及存储所有者先围栏旧写入者、完成存储独占转移并留下
证据。确认 Management 仍为唯一接收器，且账号、Pod 名和 PVC UID 与原绑定一致。
把下方证明从受信运维流程交给执行器，保存为执行器所有且权限为 `0600` 的文件。
替换示例的所有身份及引用，`volume`、`previous_holder`、`replacement_holder`
须使用当前真实完整值。每次接管一个 Pod。迁移中第一台 Pod 如尚停留在 v1，
可对同一命令加 `--initialize` 以同时保留全部 v1 历史。若仍使用 v1 静态接收器，
先围栏每个旧接收器并等在途提交结束，再由运维更新原 v1 归属、重启接收器。

```json
{
  "schema": "hiroute.wal-takeover-proof/v1",
  "kube_context": "actual-operator-context",
  "statefulset_uid": "actual-controller-uid",
  "volume": {"workspace_id": "enterprise/main", "control_epoch": "committed-epoch", "claim_uid": "retained-pvc-uid"},
  "previous_holder": {"namespace": "hiroute-system", "service_account": "hiroute-gateway", "pod_name": "hiroute-gateway-0", "pod_uid": "previous-uid"},
  "replacement_holder": {"namespace": "hiroute-system", "service_account": "hiroute-gateway", "pod_name": "hiroute-gateway-0", "pod_uid": "replacement-uid"},
  "previous_holder_fenced": true,
  "exclusive_attachment_confirmed": true,
  "evidence_reference": "private storage and deployment handover record"
}
```

```sh
python3 scripts/enterprise-wal-registration.py reconcile --takeover-file "$TAKEOVER_PROOF" --apply
```

证明由部署及存储所有者签发，由受信执行器校验。Pod 消失、同名 PVC 或 `ReadWriteOnce` 均不足以
确定接管。若启用了 managed Tier 2，Pod UID 变化后还需按已部署的流程重启管理端
接收器以加载 Tier 2 的新 holder。业务恢复前分别核对 usage 的持久 ACK 和适用的
Tier 2 收包。

**撤销。** 可以撤下整个卷或一个 producer；历史坐标和撤销记录随 v2 版本保留。
暂停相关流量，按下列命令选择一个目标。等待管理端记录对应版本已应用，届时
之前准入的事务已排空。撤销为该控制代的单向变更，误撤时由管理和存储所有者
确定恢复方式。单独运行的 Tier 2 授权遵循其现有运维流程。

```sh
python3 scripts/enterprise-wal-registration.py revoke --claim-uid "$CLAIM_UID" --apply
python3 scripts/enterprise-wal-registration.py revoke --producer "$STREAM" "$PRODUCER_EPOCH" --apply
```

**核对与修复。** `watch` 会记录预览、更新、无变化与失败。对照 Management
日志的 `WAL authority applied revision=`、`WAL authority fenced`、
`WAL report refused` 和实际持久前缀。拒绝日志按接收端每 60 秒最多打印一次。
`rpc=ReportLossEvidence` 的 `registration_sha256` 对应原始登记文件名中摘要的前 12 个十六进制字符。
`rpc=ReportUsageBatch` 的 `first_producer_epoch_sha256` 取首条记录生产代的 SHA-256 前 12 位，
只用于定位批次，实际被拒的记录可能位于批次内其他位置。缺少相应输入时省略摘要。
可通过现有只读 exec 定期查看 WAL 目录
下最老的 `segment-*.wal` 文件年龄。该年龄也包括尚未回收的已确认 segment，
需要结合真实 `confirmed-prefix-*.json` 与相应计费回执判断。Gateway Ready
仅表示配置就绪，持久确认证据见第 3 节。

若 ConfigMap 更新冲突，重新读取当前版本、挂载及会话后重试，保留原
resourceVersion 检查。投影缺失、解析失败、同号内容不同、旧版或旧控制代会
关闭 usage/loss 接收。核对 kubelet 实际投影和生效版本，从最后一次受信状态
提交更高版本，保留所有历史与撤销记录。检查点保存在 Management 状态卷；
重启应保留该文件、PG、根密钥和完整同步配置。控制代发生恢复切换时使用
[正式恢复流程](management-pg-recovery.md#promote-a-restored-management-epoch)，
为新代单独指定检查点并归档旧代证据，保留旧 WAL 原控制代和原注册。

若某进程在一次登记轮询前已经退出，后来进程的当前定位信息可能已覆盖该进程。
仍在授权中的同卷历史可照常补传。未登记且无法复核来源的原文件保持隔离，保留
WAL 和运维证据，交部署所有者确认原工作区、控制代、进程及卷。跨卷冲突或
不明持有者也保持拒绝。持续增长且 ConfigMap 接近容量上限时，暂停新增登记并
交部署所有者处理，保留历史和检查点。

离线回归入口为 `python3 scripts/test-enterprise-wal-registration.py`。完整验收还
需要在独立集群确认两台 Gateway 重启后的持久 ACK、原卷补传、接管拒绝与接管
放行，以及接收器运行期间的撤销。
