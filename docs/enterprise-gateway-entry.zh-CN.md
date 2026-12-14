# HiRoute 双副本 Gateway 入口与 kind 恢复

## 入口与探针

集群内使用 [Gateway 清单](../deploy/kubernetes/gateway.yaml) 的
`hiroute-gateway.hiroute-system.svc:8317`。ClusterIP 按连接选择 Ready 端点，
客户端的 HTTP keep-alive 可以继续使用原连接。需要在终止或就绪变化后换副本时，
后续新请求应使用新连接。StatefulSet 继续通过 `hiroute-gateway-headless` 保持
Pod DNS 和 WAL 身份。排查时仍可按 Pod 名分别执行回环转发。
`kubectl port-forward service/…` 会选定一台 Pod 后持续转发给它。

Gateway 保留 `/_hiroute/ready` 和至少一台 Ready 的 PDB。首次拿到有效发布前、
发布过期或进入应用排空后，会停止相应的新流量准入。Redis 故障时依照应用的额度、
共享状态和故障降级策略处理。启动与存活探针都检查本进程 TCP 监听器，
分别给初始监听约 5 分钟和运行中连续约 1 分钟的失败窗口。
[Management 清单](../deploy/kubernetes/management.yaml) 的 7443 是 TLS gRPC，
启动、存活和现有就绪探针均检查 TCP 监听器。业务验证另查证书、发布、同步及持久 ACK。
监听器启动后，PG/Redis 的短暂异常不参与存活重启判定。监听前的启动错误仍由原进程处理，
连续无法监听会耗尽启动探针预算。Management 使用单副本 Recreate 和独占状态卷，
维护窗口由操作者安排。

Kubernetes 终止 Gateway 时，10 秒 `preStop` 计入 130 秒宽限期，为 EndpointSlice
传播留出时间。SIGTERM 到达真正的 Gateway 进程后，它关闭请求准入，给已接收的请求
最多 90 秒完成，然后执行本地持久化与上报排空。后两项各有 5 秒预算。
过长的 SSE、强杀、VM 断开或 API 转发链路断开可能截断流。加大 Pod 的宽限期
只能给容器留更多终止时间，90 秒应用请求排空窗口由当前构建决定。
PDB 约束使用 Eviction API 的自愿驱逐。OnDelete 替换、缩容和直接删 Pod
仍需由运维守住两台 Ready、WAL 排空、旧 holder 围栏及原卷接管条件。
参考 [WAL 登记与接管](enterprise-wal-registration.zh-CN.md#5-接管撤销与异常恢复)。

## 模型请求的等待期限

本机入口分别控制后端响应头等待和响应正文的空闲等待。启动参数
`--backend-first-byte-seconds` 与 `--backend-stream-idle-seconds` 默认都是 660 秒，
比 Gateway 默认 600 秒的首字节和流空闲期限多留 60 秒。两项只限制相应阶段的
单次无进展等待，不限制整条持续有输出的流的总时长。后端响应头完成后才切换到
正文空闲期限，GET、POST 和固定副本诊断入口使用同一配置。

部署前核对 Plan 的尝试总期限、首字节和流空闲期限，以及客户端或原私有入口的等待策略。
若 Plan 允许更长的无输出等待，显式提高上述两项，让 Gateway 能先完成自己的期限判断。
参数允许大于 0、至多 86400 的有限秒数。比如首字节需要 12 分钟、流空闲需要 30 分钟时，
在 `serve` 后传 `--backend-first-byte-seconds 780 --backend-stream-idle-seconds 1860`。
这些等待值不会延长凭据或快照的有效期。独立 readiness 探测仍使用 1 秒等待，
本机后端 TCP 建连等待仍为 2 秒；客户端上传、请求头和向客户端写出的空闲期限保持 180 秒。

首字节等待到期会返回 502。响应头已交付后空闲到期会关闭连接，保留流未完整结束的事实。
两种情况都不重放已发出的 POST。应用停机排空仍受独立的 `--drain-seconds` 约束。

## 旧现场预览

本机 kind 方案使用已有的 Python 3.9+ 与 kubectl，通过两个独立的 Pod 转发建立
后端连接。前台入口按 HTTP 请求轮换，EndpointSlice Ready、非 terminating、
Pod UID 和实际 `/_hiroute/ready` 共同决定参加分流的副本。已开始的 SSE
持续使用原连接。后端尚未收到任何请求字节时，只有本机 TCP 建连失败才可换另一台。
一旦开始转发，即使未收到响应头也保留失败给客户端判断；运营端须先核对已发生的
调用和账务，再决定如何处置。应用和客户端本身配置的重试策略由各自的所有者核对。

先选定实际环境。下面的 HEADLESS_SERVICE 取现场 headless 服务的真实名字，
它在旧 kind 中可以与参考清单的名字不同。新安装也可指定同一 StatefulSet 的
ClusterIP Service 作为 EndpointSlice 发现源。工具核对 Service 所拥有的
EndpointSlice 和两个固定 Pod ordinal。它需要 Service 和指定 Pod 的 `get`、
EndpointSlice 的 `list` 和指定 Pod 的 `pods/portforward` 权限。
查看预览只需 Service 的 `get` 和 EndpointSlice 的 `list`。

```bash
# 将示例 context 和 namespace 改为实际部署目标。
export KUBE_CONTEXT=kind-hiroute-example NS=hiroute-system
export ENTRY_SERVICE=HEADLESS_SERVICE
entry() {
  python3 scripts/enterprise_kind_entry.py \
    --context "$KUBE_CONTEXT" --namespace "$NS" --service "$ENTRY_SERVICE" "$@"
}
entry preview
```

kubectl 使用操作者当前授权的 kubeconfig，也可以在子命令之前传 `--kubeconfig`。
`preview` 只查询 Service 和 EndpointSlice。不监听测试端口、不启动转发，
也不读 Secret、命令行参数和卷。结果包括已发现的 A/B 和一个 **待审** Gateway PDB。
实际转发连通性需要启动入口后验证。若要在旧现场采用 PDB，先核对
`gateway_pdb.spec.selector.matchLabels` 精确覆盖这两个 Gateway、无其它应用或
已有重叠 PDB，再由运维单独应用这一份对象。旧 headless Service 的名字和
`spec.serviceName` 保留。禁止用整份参考清单覆盖现有模板。

在旧现场增补探针时，从参考清单取相应容器的探针字段，先确认实际监听端口、
现有 readiness、PID 1 能传递 SIGTERM、`/bin/sleep` 可执行及原终止宽限期。
在实际部署源中做字段级修改。现场 WAL、非 root、Redis 加密工具可能锁定
Pod 模板摘要，故应先结束当前迁移或按其流程重新采集和审阅基线。Management
探针变更会触发 Recreate。Gateway OnDelete 的运行中 Pod 要到受控替换才获得新探针。
仅启用本机入口不需要修改这两份运行中模板。

## 并行启用、摘除与恢复

先占用确认空闲的回环候选端口，保留既有 18317。建议以私有目录保管可选转发表。
先写临时文件再原子移动。合法内容为 `both`、`a`、`b`、`none`。
文件缺失、权限错误、无法取得新鲜的端点信息或没有可用副本时，新请求以
503 失败。首次启动前转发表若无效，入口拒绝启动。文件选择只限制入口路由；
即使强制 A/B，也需要该副本当前可用。

```bash
umask 077
ENTRY_STATE=$(mktemp -d)
export ENTRY_POOL="$ENTRY_STATE/pool"
pool() { printf '%s\n' "$1" > "$ENTRY_POOL.next" && mv "$ENTRY_POOL.next" "$ENTRY_POOL"; }
pool both
entry serve --port 18318 --port-a 18417 --port-b 18418 --pool-file "$ENTRY_POOL"
```

保持上述前台进程。在另一终端用 [探测工具](../scripts/test-enterprise-kind-entry.py)
发无凭据的 readiness 请求，使用轮换响应中的 `X-Hiroute-Entry-Backend` 验证目的端。
该头由本机入口设置。它适合作为转发观察，实际调用归属以已登记的 Pod producer
与管理端收据为准。

```bash
python3 scripts/test-enterprise-kind-entry.py --probe 18318 --expect ab
python3 scripts/test-enterprise-kind-entry.py --probe 18318 --host ::1 --expect ab
python3 scripts/test-enterprise-kind-entry.py --probe 18417 --expect a
python3 scripts/test-enterprise-kind-entry.py --probe 18418 --expect b
```

共享端口默认同时绑定 `127.0.0.1` 和 `::1`，固定副本诊断端口只绑定 IPv4 回环。
若主机没有 IPv6 回环，使用 `--ipv4-only`，并在验收中注明该限制。
任何监听冲突都会阻止入口启动。等待前台报告 `entry eligible: a,b` 后开始双副本探测。
在另一终端设置同一个 `ENTRY_POOL` 并定义同一个 `pool` 函数，然后执行：

```bash
pool b
# 等待 entry eligible: b
python3 scripts/test-enterprise-kind-entry.py --probe 18417 --expect closed
python3 scripts/test-enterprise-kind-entry.py --probe 18318 --expect b
pool both
# 等待 entry eligible: a,b，再验收共享端口
python3 scripts/test-enterprise-kind-entry.py --probe 18318 --expect ab
```

同样在 **已授权的隔离验证窗口** 中做一次真实 EndpointSlice 摘除。
保持 `pool both`，先在 A 开始一个受控 SSE，再由负责 WAL 的运维按既定流程
让 A 进入终止窗口。核对 A 的 EndpointSlice 不再 Ready 或已 terminating，
共享入口的新请求全到 B，原先已开始的 SSE 在 A 收到终态。完成原卷及 producer
核验后才允许恢复 A 参与分流。若测试时 A 已恢复 Ready、没有可证明的摘除窗口，
或无法满足 WAL 接管条件，这一项保留待验。入口发现使用周期性读和直接探测，
状态变化需要传播时间，最后一次新鲜端点快照最多使用 8 秒。

### 本机 18317 与 Tailnet 切回

先记录旧 18317 的启动方式及 Tailnet 路由，暂停客户端自动重试与新付费请求，
等旧连接结束，由原所有者停止原转发。保留原进程配置。验证成功的候选参数
改为 `--port 18317`，在候选旧进程退出后启动。核对 `127.0.0.1`、
`::1`、A/B、错误凭据拒绝和现有 Tailnet 路由，再恢复客户端。默认无任何 LAN
或 Tailnet 监听、路由修改。既有私有 Tailscale Serve 若已经指向回环的
18317，可沿用原 TLS、访问控制和入口地址。必须从获授权的另一 Tailnet 主机
再核对可达性，并确认未授权路径和 LAN 不可达。若旧环境直接绑定 Tailscale IP，
要先由其所有者确认等效的私有 Serve HTTPS 映射与访问规则，再验收远程入口；
在该前置未满足时保留原远程入口安排，暂停端口切换。禁止开放 Funnel、通配监听
或用明文 LAN 端口代替原安全边界。管理 Console 的 5838、管理 gRPC TLS
和 Redis TLS 由原部署继续管理。

回滚时先暂停新调用，给双副本入口发 SIGTERM 或在其前台按 Ctrl-C。
入口先关闭监听和新请求准入，默认给已接收的连接 130 秒，再结束自身管理的转发。
主机崩溃或强杀时，原入口所有者须检查并清理遗留的专用转发。
释放原端口后，按原授权方式恢复旧命令，或以同一上下文执行：

```bash
entry legacy --backend a --port 18317
# 另一终端，按本机与原私有入口分别验证
python3 scripts/test-enterprise-kind-entry.py --probe 18317 --expect legacy
python3 scripts/test-enterprise-kind-entry.py --probe 18317 --host ::1 --expect legacy
```

`legacy` 检查当前 Ready 端点与 Pod UID 后，前台转发到指定单 Pod。
原 A 未通过 readiness、UID 核对或 WAL 核对时暂停恢复。若选择 B，则重新记录
恢复目标。恢复旧入口是单副本操作；核对端口和模型目录后再开放调用。
入口工具不会停掉外部进程或修改集群对象。

## 验证调用、SSE 与计费

在已授权的隔离主机运行本地回归。其中可控上游在发响应前记录每次到达和模拟计费，
可以重复验证 A/B、SSE 在摘除后结束、响应丢失和截断时 POST 只到达一次。
真实帐务仍取实际生产查询和上游证据。

```bash
python3 scripts/test-enterprise-kind-entry.py
```

真实计费验收使用 [独立的正常业务验收](enterprise-deployment-acceptance.md#6-external-smoke-and-final-evidence--外部验收入口)。
准备其输入文件，把 A/B 的 `origin` 指向上述 18417、18418，并填写实际登记的
execution producer、Plan、模型与生效价格等字段。验收脚本从私有文件读取真实员工
凭据，发两次付费请求，各经过一个指定副本。填入最终候选 SHA，使用无其它流量的
新工作区进行核验：

```bash
python3 scripts/enterprise-acceptance.py --config "$PRIVATE_ACCEPTANCE_INPUT" \
  --output "$PRIVATE_NEW_EVIDENCE_DIR"
```

要求两条不同请求分别只有一个最终 attempt 和一组 provider completion usage，
完整 Tier 1 事实与持久化费用按生效价格一致。另从受控上游的独立到达记录核对
两个请求各到达一次，并从 PG 持久记录及各 producer ACK 水位核对原三流。
未知价格或缺少真实上游次数属于证据缺口。

在实际长 SSE 摘除场景，用经批准的慢响应上游和合成输入，使首个 SSE 数据与终态之间
留有摘除和探测窗口，且终态在 Gateway 90 秒请求排空预算内。预先在私有目录准备仅含
员工认证头的 curl 配置，以及实际模型构建的合成 Responses JSON（`stream: true`）。
先选择测试 A 的诊断端口，在 SSE 开始后按上节摘除 A，并在共享入口用新的合成请求检查 B。
以下命令可分别在两个终端运行，证据目录须是私有的：

```bash
umask 077
curl -q --config "$PRIVATE_AUTH_CONFIG" --noproxy '*' --retry 0 --max-time 120 \
  --fail-with-body --no-buffer --header 'Content-Type: application/json' \
  --data-binary "@$PRIVATE_SYNTHETIC_REQUEST" --dump-header "$PRIVATE_RUN/A.headers" \
  --output "$PRIVATE_RUN/A.sse" http://127.0.0.1:18417/v1/responses

# A 摘除后，从共享端口发一条有不同合成标记的请求
curl -q --config "$PRIVATE_AUTH_CONFIG" --noproxy '*' --retry 0 --max-time 120 \
  --fail-with-body --no-buffer --header 'Content-Type: application/json' \
  --data-binary "@$PRIVATE_SYNTHETIC_REQUEST_B" --dump-header "$PRIVATE_RUN/B.headers" \
  --output "$PRIVATE_RUN/B.sse" http://127.0.0.1:18318/v1/responses
```

核对两次 SSE 各有一个成功的 `response.completed`，记录各自首段、摘除与终态时间，
以及 A/B 响应头。用各请求的隔离时间窗、合成标记和 producer 将真实上游调用、
持久 attempt、用量、费用及 ACK 对应起来。缺终态、少一台、重复调用或重复费用即失败。
遇到响应不明确时记录为待对账，禁止自动重发 POST。证据只对外流转脱敏的标识、
计数和结论。

本工具适用 kind 本机 HTTP/1.1 模型 API。流式请求和响应支持 chunked，入口关闭每个
已处理的客户端 HTTP 连接；WebSocket、CONNECT、HTTP/2 和请求 trailers 不在此入口的
支持范围内。宿主机或 kind/API 转发链路中断可以同时影响两个副本的本机入口。
