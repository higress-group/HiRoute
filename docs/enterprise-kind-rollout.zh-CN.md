# 既有 kind 集群的 HiRoute 镜像升级

此流程面向 [仓库的 local-kind 配置](../deploy/kubernetes/local-kind/wal-registration.json)，
使用前按实际部署修改示例配置，并将 `scripts/enterprise_kind_rollout.py` 的 `SOURCE` 占位值
替换为经独立核对的当前完整源码提交。管理端和两台 Gateway 必须均来自该提交。
候选是前台指定的最终集成提交。保留原 PG Observation v2、静态 WAL v1、原有全部历史授权、
新 TLS、两台 Gateway 的 UID 和 PVC/PV、原管理状态卷、启动参数、权限与入口。管理 Deployment
沿用一个副本和 Recreate 策略，每次管理镜像或 WAL 接收器刷新会产生新管理 Pod UID。
Gateway StatefulSet 保持 OnDelete，通过更新现存 Pod 的容器镜像替换进程。

在授权维护窗口采用单一操作者。暂停其他写入部署配置的自动化，并保留可工作的对端 Gateway。
先核对现有入口、流量归属、流式请求排空、当前备份及恢复演练。当前端口转发只到一个 Pod 时，
必须按真实入口核对可达与排空，不能用两个 Ready Pod 推断客户端流量自动切换。
权限、Redis 加密、WAL v2、证书轮换、数据库迁移和跨主机接管各有独立维护窗口。
本流程保留现有 RBAC、Secret 和配置，不直接执行镜像导入、Pod 删除、PVC 重建、迁移或端口转发变更。

## 1. 固定旧镜像、候选和加载范围

使用 Python 3.12+、现有 Docker context、kind、kubectl，以及现场批准的 kubeconfig 和权限。
准备 [镜像交付](enterprise-container-images.zh-CN.md)，在构建机完成镜像预检和离线入口验证。
`images.json` 顶层为 `management` 和 `gateway`，各自提供 `image`、`id`、`commit`、`arch` 和
`binary_sha256`。工具比对 Docker 及每个 kind 节点的不可变镜像 ID，并在替换后核对正在运行的
`/proc/1/exe`。当 Docker 返回 OCI 索引而 CRI 返回平台配置摘要时，工具通过节点上的 ctr 只读核对索引、唯一 Linux 目标平台清单及配置的摘要链。缺失或不匹配时停止。
将 `KIND_CLUSTER_NAME` 设为已核对的现有 kind 集群名。保留两份旧镜像的可用标签和 ID，加载目标镜像到同一 Docker daemon 上现有的所有 kind 节点。
保留 `IfNotPresent` 或 `Never`。整个窗口内保持标签和节点镜像缓存固定。

通用镜像默认使用 UID/GID 10001。若原部署使用 UID 0，应先核对运行身份。直接交付只适用于
OCI 入口、默认进程身份、参数、工作目录、环境等运行设置与旧镜像一致的情况。
现场应优先核对实际生效的配置。若通用镜像改变这些设置，用已核对的旧镜像作为运行基础，
将 已合格的候选同角色产物封装为独立的本地部署镜像。继承旧镜像入口和权限，保留 候选的可读静态资源。
当没有旧镜像或可信包装器，或运行体兼容性无法证明时，暂停升级。

封装前由前台在同一 Docker context 核对四个本地标签及其不可变 ID。分别准备角色对应的
`OLD_IMAGE`、`OLD_ID`、`CONTENT_IMAGE`、`CONTENT_ID` 和一个由本轮独占的 `DEPLOY_IMAGE` 标签。
`CONTENT_IMAGE` 和 `CONTENT_ID` 来自 候选镜像清单的同角色行，`SOURCE_SHA` 为最终完整提交。
以下构建片段使用能从当前 daemon 解析本地标签的 Docker builder。操作只涉及镜像层，
构建和复核均不挂载生产卷。

```bash
# 每个角色各执行一次，PART 取 deployment-management 或 deployment-gateway。
(
set -eu
test "$(docker --context "$DOCKER_CONTEXT" image inspect --format '{{.Id}}' "$OLD_IMAGE")" = "$OLD_ID"
test "$(docker --context "$DOCKER_CONTEXT" image inspect --format '{{.Id}}' "$CONTENT_IMAGE")" = "$CONTENT_ID"
docker --context "$DOCKER_CONTEXT" build --pull=false --network=none \
  --build-arg ORIGINAL="$OLD_IMAGE" --build-arg CONTENT="$CONTENT_IMAGE" \
  --build-arg ORIGINAL_ID="$OLD_ID" --build-arg CONTENT_ID="$CONTENT_ID" \
  --build-arg SOURCE_SHA="$SOURCE_SHA" --target "$PART" -t "$DEPLOY_IMAGE" - <<'DOCKERFILE'
ARG ORIGINAL
ARG CONTENT
FROM ${CONTENT} AS qualified
FROM ${ORIGINAL} AS retained
ARG ORIGINAL_ID
ARG CONTENT_ID
ARG SOURCE_SHA
LABEL org.opencontainers.image.revision=$SOURCE_SHA \
      io.hiroute.rollout.original-image=$ORIGINAL_ID \
      io.hiroute.rollout.content-image=$CONTENT_ID
COPY --from=qualified /usr/local/bin/hirouted /usr/local/bin/hirouted

FROM retained AS deployment-gateway

FROM retained AS deployment-management
RUN rm -rf /opt/hiroute/console
COPY --from=qualified /opt/hiroute/console/ /opt/hiroute/console/
COPY --from=qualified /usr/local/bin/hiroute /usr/local/bin/hiroute
COPY --from=qualified /usr/local/bin/hiroute-management-db /usr/local/bin/hiroute-management-db
LABEL org.hiroute.console.revision=$SOURCE_SHA
DOCKERFILE
docker --context "$DOCKER_CONTEXT" image inspect --format '{{.Id}}' "$DEPLOY_IMAGE"
)
```

复核原标签和 候选标签仍指向构建前记录的 ID。用新部署镜像的不可变 ID 离线核对各程序 SHA-256、
架构、启动依赖、包装器、Console 完整文件清单和资源权限，结果与 候选的受信记录匹配。
若原运行基础缺少依赖或持久数据与候选不兼容，保留原镜像。将 `images.json` 复制为单独的
`deployment-images.json`，只用复核后的部署标签和 ID 更新两行的 `image`、`id`。
附加的 `--deployment-images` 接收此文件。工具要求两个有效版本的 `commit`、`arch`、`binary_sha256`
一致，并核对部署镜像上的原镜像和 候选镜像 ID 标签。保留 候选原始 `--images` 文件。
构建、复核和导入命令任一步失败即停止。

```sh
DOCKER_CONTEXT="$DOCKER_CONTEXT" kind load docker-image --name "$KIND_CLUSTER_NAME" \
  "$MANAGEMENT_DEPLOY_IMAGE" "$GATEWAY_DEPLOY_IMAGE"
```

运行工具之前，先在隔离环境验证候选管理端与旧 Gateway、旧管理端与候选 Gateway、
同版本组合和使用升级后数据回退的协议、SQL/Observation、同步、Redis、WAL 和 ACK 兼容。
覆盖已有 PG v2 schema 和现有配置，确认服务启动不会触发任何初始化或迁移。
隔离验收应使用与现场相同的启动入口、有效运行身份和投影方式。

## 2. 逐次预览与提交

从最终集成 checkout 执行。用现有私有位置下的新目录保存状态，每个集群和候选只使用一份状态目录。
`API_SERVER` 取前台独立确认的准确 HTTPS API 地址。

```bash
umask 077
mkdir -m 700 "$ROLLOUT_STATE"
roll() {
  python3 scripts/enterprise_kind_rollout.py \
    --revision "$SOURCE_SHA" --images "$IMAGE_OUTPUT/images.json" \
    --deployment-images "$DEPLOYMENT_IMAGES" \
    --kubeconfig "$KUBE_CONFIG" --context "$KUBE_CONTEXT" --namespace "$NAMESPACE" \
    --api-server "$API_SERVER" --docker-context "$DOCKER_CONTEXT" --state-dir "$ROLLOUT_STATE" "$@"
}
roll > "$ROLLOUT_STATE/review.json"
```

直接使用 候选镜像时，从上述函数去掉 `--deployment-images` 一行。
默认预览只查询 API、Docker 和 Pod 内的只读探针，不创建状态文件、不拉镜像、不写集群。
工具核对 kubeconfig 指定集群、现有 namespace、Docker kind 节点、镜像标签与 ID、控制器、
原 PVC/PV 独占绑定、WAL holder、配置投影和运行中的 binary、PID 1、写入目录、Gateway Ready/Redis。
`phase` 给出当前一步，`action` 和 `review` 绑定精确现场，`checks` 是本步需要前台核实的证据名。
进程、授权、配置、卷和镜像漂移会阻断继续。正常更换期间等控制器、投影和探针收敛，再重跑预览。

| 证据名 | 通过判据 |
| --- | --- |
| `qualified-images-and-mixed-versions` | 候选内容、实际加载镜像及旧镜像的摘要吻合，两种混合版本和原卷回退已在隔离环境验证。 |
| `pg-observation-v2` | 从授权的只读连接核对当前 schema 中 `observation_tier2_version` 的唯一版本为 2，已知 PG 观测历史可查，控制代和保留边界一致。 |
| `tls-and-private-entries` | 管理 RPC、PG 和 Redis 继续通过各自的 CA 和名称校验。用原有私有客户端入口验证 Console 登录、首页引用资源和有权限的模型目录。记录 TLS 指纹和入口归属，保留既有转发的监听和目标策略。进入受控排空时，也要确认探测用私有路径仍有效。 |
| `sync-and-redis` | 两台 Gateway 的当前认证会话对应原 Pod UID 和本次运行实例。PG 里的 offered 与 confirmed 的版本及摘要全相同，无当前拒绝或 reset。每台私有探针就绪、发布版本符合预期且 Redis healthy。 |
| `current-durable-ack` | 两台各有本次进程的授权受控请求。确认实际请求与账务同 ID，PG 已提交连续序号覆盖收据，Gateway 同 producer 的本地持久确认覆盖该收据。托管 Tier 2 适用时，核对同一 holder 和本次请求的已收包。 |
| `peer-durable-ack`、`new-writer-ingress-held` | 新进程已启动但接收器还未加载新增静态授权。维持新进程业务入口摘除，确认未动的对端仍同步并取得持久 ACK。重载后补验新进程 ACK，才可继续下一台。 |
| `drained-maintenance-window`、`drain-pod-and-confirm-peer` | 记录目标停止接收新请求及存量请求/流结束的依据，实测另一台可服务。镜像替换仍使用 Kubernetes 的现有容器终止约定。 |
| `management-recreate-window` | 当次管理重建已排期，受控业务可承受短时不可用。旧管理进程退出后，由原 Deployment 接管原状态卷。 |
| `failed-replacement-and-healthy-peer`、`pg-and-tls-recovery-preconditions` | 明确失败目标及入口仍摘除，确认未动资源和可用对端。核对旧镜像仍可用、PG v2 与当前 WAL 和 TLS 可被旧版本继续读取，记录实际降级影响。 |
| `retained-data-and-original-ingress` | 原 PVC/PV、原有全部历史授权、授权增量、历史账务、已发布路由和额度边界均保留。核对原非公开入口、中转归属及双副本的独立请求/收据。 |

可用已有 PG 最小读取身份核对 [实例会话](management-postgres.md#gateway-instance-registry) 中的
`gateway_sync_sessions`，按原 workspace、当前控制代及 `NOT superseded` 过滤。
`hiroute sessions receipt RECEIPT_ID --output json` 返回 Management 中的已提交收据。
比对 `tier1_stream` 的同身份水位和原卷 `records/confirmed-prefix-*.json`。
核对 producer epoch、stream、控制代、卷绑定以及检查点校验和。
[WAL 指南](enterprise-wal-registration.zh-CN.md)和 [Tier 1 事务语义](management-postgres.md#tier-1-observation-batches)
列出判据。新请求须使用前台已授权的来源与测试身份。报告保留脱敏的请求与收据坐标，不记录凭据或原始对话。
工具验证确认文件与当前预览相绑定，真实的 TLS、流量、同步确认和持久回执由执行者查证。

执行者为预览中的每项检查保留本轮脱敏证据，例如在 `evidence` 子目录保存
`pg-observation-v2.json`，其它名称按 `checks` 指定。完成相应核验后，从实际文件生成确认索引。

```sh
python3 - "$ROLLOUT_STATE" <<'PY'
from hashlib import sha256
import json
from pathlib import Path
import sys

root = Path(sys.argv[1])
review = json.loads((root / 'review.json').read_text())
checks = {name: sha256((root / 'evidence' / (name + '.json')).read_bytes()).hexdigest()
          for name in review['checks']}
(root / 'confirmation.json').write_text(json.dumps({'review': review['review'], 'checks': checks}))
PY
REVIEW="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["review"])' "$ROLLOUT_STATE/review.json")"
roll --apply "$REVIEW" --evidence "$ROLLOUT_STATE/confirmation.json"
```

首次确认 `baseline` 只写本地检查点。随后每次确认最多执行一个带 UID、resourceVersion 和原值条件
的 JSON Patch。顺序是管理镜像、Gateway 0 原 Pod 镜像、追加该进程的三流静态登记、刷新管理接收器、
验证新进程 ACK，再对 Gateway 1 重复。两台通过后才同步更新 OnDelete 模板。
`finish` 确认后预览应显示 `complete`。如果证据或现场变化，重新预览并取得本步实际证据。
归档状态和每一步证据时使用前台的私有保存位置。

## 3. 中断和回退

使用同一 state-dir、镜像输入与上下文重新预览。检查点在发送 Kubernetes CAS 前写入预期结果。
API 超时或连接中断时，检查实际结果并复审。若补丁已落地则只在恢复条件满足后推进；
若仍处于原值则前台可重新确认该步。管理切换期间会短暂停售管理请求。
遇到 EPERM、Forbidden、镜像或现场漂移、PVC/PV 或 WAL 不匹配、投影/挂载不可达时，
保留证据和正常对端。修复现有授权或交由现场所有者处置。不要重建资源或用另一接口绕行。

已核实旧程序能读当前 PG v2、现有状态和升级期间的新 WAL 时，在同一维护窗口执行
`roll --mode rollback` 预览。所有实际确认沿用该模式和本步的 `review`。通常先逐台恢复原 Gateway
镜像，再恢复原管理镜像和 OnDelete 模板。若 Kubernetes 显示检查点中刚替换的目标尚未就绪，可优先回退该目标，
期间保持该入口摘除且复核健康对端。回退仍须在原 Gateway Pod 上完成，保留升级期间的全部有效登记。
恢复进程新增的登记按同样的追加与接收器刷新顺序处理。回退后的 `finish` 也要求新请求、
持久 ACK、历史数据和原入口的证据。回退进行中的状态目录继续用于回退；重新升级前新建检查点。

如果原 holder、原卷、当前控制代或已提交授权无法确认，工具停止。原镜像也无法启动或回退兼容性
缺失时，保持当前状态和可用对端，交由存储和部署所有者按既有恢复流程核对。
旧备份只作为经批准的独立恢复依据。镜像回退保留当前数据和全部有效授权。
