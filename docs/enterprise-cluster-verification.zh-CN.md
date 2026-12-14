# HiRoute 集群验收工具使用指南

使用同一源码提交构建管理端和 Gateway 制品。使用
[验收入口](../scripts/enterprise_cluster_handoff.py)核对已经取得的脱敏观察证据。
脚本只读取本地 JSON 和仓库清单，可将结果写入新报告；默认写标准输出。
现场探针、受控实验和真实上游请求由各自获授权的执行者另行完成。

报告的 `observation` 对应交付环境，`real_upstream` 对应交付环境内实际到达供应商的请求，
`controlled` 对应独立部署中的故障实验。三组检查分别列出缺项或矛盾。
`handoff_evidence_matched` 表示这三组指定证据相符。原
[43 项清单](../scripts/enterprise-acceptance-plan.json)逐项保留 `not_evaluated`，
`related_checks` 供验收负责人定位关联证据。报告的匹配结果限于本页场景和所列制品，
跨物理主机、PG/Redis 主从切换、卷接管、TLS 轮换及其他清单项目需各自的执行证据。

## 冻结与执行

1. 从最终已提交的候选保留两角色构建记录，分别记录完整源码 SHA、启用功能（含目标平台）的清单、
   对应镜像 digest、镜像内 `hirouted` SHA-256。分开处理两份同名程序。
   使用实际平台的镜像身份。运行时若报告 OCI config ID，由制品管理员用清单映射到该平台的镜像 manifest digest。
   [容器镜像准备](enterprise-container-images.zh-CN.md)
2. 由主控预先选定新的 32 位小写十六进制 `run_id`（排除全零）和观测窗口。各采集端
   使用同步的 UTC 时钟。窗口最长 24 小时，验收时离结束最多 24 小时。启动观测后再收集授权场景；
   已有请求、旧提交、前一轮结果按其原始时间和版本保存。
3. 从有权读取的生产接口提取下表所列字段。字段来源的私有脱敏材料可由审核者独立核对；
   审核者须验证发布构建来源和各方材料的真实性，脚本校验材料之间的关联、时序与结果。
   以原始材料的安全摘录为单位填 `evidence_sha256`，只输入数字、固定代码、摘要和脱敏关联标识。
   内部 UID、工作区、会话、请求、供应商 HTTP 请求 ID 等用本轮私有 HMAC 密钥生成可关联的
   64 位小写十六进制标识，同一类值跨来源使用同一归一化方法。不要放入密钥、令牌、完整诊断、
   用户标识、地址、实际报文、SSE 正文、SQL `record` 或个人配置。摘要字段使用小写十六进制，
   将 SHA-256 的显示前缀 `sha256:` 去掉。记录时刻用整数 Unix 毫秒。
4. 从最终候选的仓库根目录用 Python 3 运行。证据缺失时可以先交付部分报告，保留空缺字段。

   ```sh
   python3 scripts/enterprise_cluster_handoff.py \
     --candidate "$FINAL_SHA" --run-id "$RUN_ID" \
     --evidence "$REDACTED_INPUT" --output "$NEW_REPORT"
   ```

返回码 `0` 对应本页指定证据匹配，`1` 对应输入拒绝、矛盾或写入失败，`2` 对应待验，
`3` 对应向量演示。报告包含候选 SHA、本轮 ID、输入及清单摘要、检查结论和固定原因码，
省略现场关联标识、金额和采集明细。输出文件新建为私有文件，重复路径会失败。

## 现场证据来源与通过判据

| 检查 | 观察位置与判据 |
| --- | --- |
| 实际运行制品和双副本 | 从工作负载实际 Pod UID、容器 imageID、挂载 PVC UID 和进程身份取样。由平台管理员独立读取在运行的可执行文件 SHA-256，例如 Linux 的 `/proc/<实际 PID>/exe`。分别与构建记录比较两角色制品。A、B 需不同 Pod、进程和 WAL 卷。不同本地端口、同一 Pod 的两个转发和仅有 OCI 标签不足以关联实例。 |
| 就绪、Redis、配置 | 对已核对的 A、B 分别读取 `GET /_hiroute/ready` 与 `GET /_hiroute/redis`，记录 HTTP 状态及实际 Pod/进程对应关系。若就绪带 `executable_sha256`，也与独立测量比对。取预期 Gateway publication revision/digest，并从管理 PG `gateway_sync_sessions` 的当前行采集已确认的 BundleVersion、控制代、Pod UID、进程代及最后联系时间。发布 revision/digest 与 BundleVersion 分别匹配。Redis 需为 `healthy`，Sync 无拒绝。目录 GET 只可用作展示。 |
| 两次实际流式调用、用量和独立计数 | 授权执行者选有可核实价格的普通 Native Responses 目标和真实上游，用同一专用会话强制先到 A、再到 B。每次记录客户端 POST 计数、SSE 最终事件 `response.completed`、响应内 `status=completed`、令牌计数和准确时段。记录真实供应商审计的每个到达 POST，包括同 ID 重复项。供应方计数要覆盖独占窗口、迟到尝试与已发成功和失败请求，使用其 HTTP 请求 ID 同 PG `attempt_finished.provider_request_id` 关联。Gateway 尝试、HTTP 响应体 ID、聚合账单和客户端返回 200 各自只有局部证明力。 |
| PG 同一逻辑请求、已知账务和持久 ACK | 从受信 WAL 登记和 `hiroute sessions status --tier1-loss` 取得当前身份和卷，分页核对 `sessions show/receipt` 的实际 Plan、绑定、发布、会话、usage 和终态。用独立 PG 只读快照核对 `tier1_event JOIN tier1_stream ON tier1_event.stream_id=tier1_stream.id` 中实际 workspace/control epoch、request ID、event ID、producer epoch、stream=1 和 sequence，须存在唯一对应终态。PG 连续前缀覆盖该记录。再取同卷的原生持久 `confirmed-prefix-*.json`，在采集端按现有结构验证校验和与原 scope。Gateway 前缀覆盖该记录且不超过随后读到的 PG 连续前缀。Tier 2 accounted、loss 声明、旧卷 ACK 和 PG 水位均有不同含义。 |
| 价格与同 ID 计费 | 向现有 `prices effective` 的 Binding locator 读请求前后价格、代、币种及待生效状态。用现有 PG 账务投影读同一请求的唯一已计价 attempt 与冻结 quote/usage，核对稳定代、实际四桶单价和持久金额。前后报价可对照 [既有 smoke](../scripts/enterprise-acceptance.py)；本工具复用其包含式输入、互斥缓存桶与货币 micros 算式。此入口覆盖已知 provider completion 用量、输入含互斥缓存、输出含 reasoning 的场景。价格、用量或冻结账务无法核实就保留空缺。合法的已知零费用可以匹配实际请求；故障向量需要正金额以观察重复计账。金额来自 HiRoute 持久估值，供应商商业账单另行核对。 |
| 强制 A→B 的精确前缀 | 采用实际启用共享历史的 Plan。客户端用专用测试内容保存 A 完整前序与 B 实际提交的规范化前缀 HMAC 和对应长度；同时在 B 当前进程的生产诊断核对关联到第二请求的 `reasoning_cleanup` / `successful_prefix_reuse` 及 `cleaned_prefix_len`。使用可观察到该事件的合规目标与前缀。B 需与 A 共享同一会话，且 PG/上游已分别绑定两次请求。只有同会话、相同公开前缀、Redis 健康或缺少这条诊断时，该检查保留待验。 |
| 正式入口摘除及无重复 POST | 平台负责人在单独批准的窗口操作正式入口。捕获同一路由的实际可选后端从 A+B 变为 B，待摘除生效后由合法客户端经该入口发一次新的 SSE 请求。观察覆盖入口与两个后端的访问计数，也独立确认供应商仅收到这次请求。新请求须由 B 接收并通过同样的持久账务检查。单 Pod 转发、路由配置写成功或只看 B 的片段日志不能证明摘除后的行为。 |
| 提交后丢 ACK 和重启重放 | 仅使用与最终候选制品相符的隔离部署，采用受控上游和经授权的故障实验。捕获 WAL 原请求/事件坐标、PG 已提交且成功响应未送达 Gateway 的先后、故障后旧进程仍未持久确认的前缀。更换进程后读同一 WAL 卷，确认旧 producer 的持久前缀推进到原终态，PG 原请求/事件/attempt 与单份正金额保持一致，故障到重放后取样之间上游无新 POST。若只能看到发生过重启，或只有不同构建的观察钩子，保留待验。 |

[安装 CLI 的查询接口](standalone-cli.md#sessions-actual-selection-and-usage-facts) ·
[PG 查询和估值来源](management-postgres.md#tier-1-observation-batches) ·
[执行器持久 ACK 结构](../crates/gateway/src/observation/wal/storage/prefix.rs) ·
[共享历史接续条件](gateway-enterprise-state.md)

既有 `enterprise-acceptance.py` 的正常 smoke 会发送非流式请求并生成私有材料，始终作为独立操作。
可沿用其有效价格与分页事实查询，以及用受信 producer 和隔离时间窗定位逻辑请求的方法。
先在现场核对客户端与 PG 的关联，再将 PG 逻辑会话 ID 放到该请求的 `session`；客户端会话头
与 PG 会话 ID 是两个定位字段。同一请求要有自己的 SSE、供应商、PG 和 ACK 观察。
以只读复核开始时，先填制品、Pod、就绪与同步字段；生产环境有缺项时仍可演示这部分检查。

## 脱敏输入

下面是输入形状。缺少某项时省略字段或置为 `null`，完整示例可由离线向量生成。
精确匹配字段由实际来源独立填入，特别是时间、运行身份、请求 ID 和前缀。只用有明确支持的
实际读取来确认否定条件；采样、日志丢失、范围不完整和权限不足保留为空缺。

| JSON 位置 | 所需字段 |
| --- | --- |
| 根对象 | `schema=hiroute.enterprise-cluster-handoff-input/v1`、`purpose=deployment`、`source_sha`、`run_id`、`window.{start_ms,end_ms}`、构建材料的 `evidence_sha256`。 |
| `build.management`、`build.gateway` | `source_sha`、`features_sha256`、`image_digest`、`executable_sha256`、`evidence_sha256`。运行实例从各自对应制品比较。 |
| `observation` | `deployment,workspace,control_epoch,publication_revision,publication_digest,bundle_revision,bundle_digest`，另有 `management` 和固定 A/B 的 `gateways`。每份运行记录填 `pod,process,image_digest,executable_sha256,at_ms,evidence_sha256`，Gateway 加 `claim`。 |
| A/B 下的 `ready`、`redis`、`sync`、`registration` | 每份都带 `pod,process,at_ms,evidence_sha256`。`ready` 记录探针 schema、`http_status,status,publication_revision,publication_digest` 及可选 launcher hash；`redis` 记录探针 schema、`http_status,status`。`sync` 加 `workspace,control_epoch,confirmed_revision,confirmed_digest,no_rejection`，`at_ms` 取对应行的最后联系时间。`registration` 加同一账务 scope 与 `claim,producer_epoch,stream=1`。 |
| `real_upstream` | 同交付观察的 `deployment,workspace,control_epoch` 及 `plan,binding`；`price.before/after`、`requests.first/next`、`upstream`。报价填 `workspace,control_epoch,binding,generation,currency,unit,pending_activation,rates,at_ms,evidence_sha256`，`generation` 为规范化的价格代摘要。`rates` 保留 `input_uncached,output,cache_read,cache_write` 的 `state` 与已知值 `micros_per_million_tokens`。 |
| 请求及 `pg` | 请求含 `pod,process,request_id,session,started_ms,at_ms,evidence_sha256,via,http_status,protocol,terminal_event,response_status,terminal_count,client_posts,input_tokens,output_tokens`，`at_ms` 取 SSE 终态。`via` 为 `direct` 或 `multi_replica_ingress`，`protocol=responses_sse`。`pg` 含 workspace/control epoch、终态坐标、`attempt_id,fact_rows,fact_kind,outcome,facts_completeness,attempts_started,billed_attempts,coverage,currency,amount_micros,through_sequence,at_ms,evidence_sha256`。真实请求另外填 PG 确认的 `started_ms,provider_request,plan,binding,session,publication_revision,publication_digest,input_tokens,output_tokens,cache_read_tokens,cache_write_tokens,usage_source,input_usage,output_usage,price_generation,rates`。终态坐标为 `request_id,event_id,producer_epoch,stream,sequence`。 |
| 持久 `checkpoint` | 填 `workspace,control_epoch,pod,process,claim,producer_epoch,stream,at_ms,evidence_sha256,state`。存在时填 `state=present`、原 `schema_version`、`checksum_valid` 和 `through_sequence`（源文件的 `through`）。故障前快照允许填独立确认的 `state=verified_absent,through_sequence=0`。 |
| 独立审计 `upstream` | `source=provider_audit`、`complete`、`from_ms,to_ms,at_ms,evidence_sha256,posts`。每次供应商到达一项 `provider_request,at_ms`，窗口覆盖对应请求，从起始到 PG 取样并排尽迟到尝试。 |
| `real_upstream.continuation` | workspace/control epoch、B 的 Pod/进程、`predecessor_request,request_id,predecessor_prefix,matched_prefix,shared_plan_enabled,proof=latest_predecessor_exact_prefix,diagnostic_reason=successful_prefix_reuse,cleaned_prefix_len,expected_prefix_len,at_ms,evidence_sha256`。时间来自 B 的实际诊断。 |
| `real_upstream.ingress` | 同部署及账务 scope，`kind=multi_replica_ingress`、`route`、`before/after` 的 `route,ready_targets,at_ms,evidence_sha256`。另填 `request` 与覆盖该请求的 `upstream`。 `access` 用 `source=ingress_and_backend_access`、相同 route、独立计数窗口、`frontend_posts`，以及两后端合计的每一项 `posts.{pod,request_id,at_ms}`。 |
| `controlled` | 独立 `deployment,workspace,control_epoch,kind=isolated_ack_loss`，部署和控制代都与交付环境不同。填 `management,before,after` 的运行记录，后两者要共享 PVC 且进程代不同。`wal_record` 含原终态坐标、scope、原 pod/process/claim、时间和证据摘要；`fault` 含同坐标、scope、原 pod/process、已观察的 `kind=committed_response_dropped,committed_ms,at_ms,evidence_sha256`。 `pg_before/pg_after` 按 PG 终态与账务共同字段填写，首次提交已在丢 ACK 前读到。 `checkpoint_before/checkpoint_after` 填两份对应卷与进程的观察。 `upstream` 的 `source=controlled_upstream_receiver`，范围从丢 ACK 到重放后 PG 取样，`posts=[]` 需由独立完整计数证明。 |

## 离线演示及主控验证

以下命令只使用本地合成向量。保留全零演示 ID 和 `purpose=fixture`，输出状态及返回码应为
`fixture_only`、`3`。独立回归包含只读观察、缺证据、错配、旧时间、未知费用及重复 POST 负例。

```sh
python3 scripts/test-enterprise-cluster-handoff.py
umask 077
DEMO_DIR="$(mktemp -d)"
python3 scripts/test-enterprise-cluster-handoff.py --demo > "$DEMO_DIR/input.json"
python3 scripts/enterprise_cluster_handoff.py \
  --candidate aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
  --run-id 00000000000000000000000000000000 \
  --evidence "$DEMO_DIR/input.json" --output "$DEMO_DIR/report.json"
```

在缺新真实请求的现场，只给观察组相符的结论，返回码应为 `2`。此前演示中同一物理机的
双工作节点、固定转发到单 Pod 及旧请求记录，适合按各自范围展示。签收采用最终候选的新取证，
由主控安排制品、部署与故障窗口。回滚本工具时从操作入口撤下脚本即可，保留此前脱敏报告。
