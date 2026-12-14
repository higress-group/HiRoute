# Fresh enterprise deployment and acceptance reference

For the evidence schema and cross-checks, see the [cluster verification guide](enterprise-cluster-verification.zh-CN.md) (Chinese).

This is the source-bound operator/acceptance reference for a **new** HiRoute
management database and two independent Gateways. It excludes local upgrade,
standalone-file upgrade, offline import, Higress, Desktop and release packaging.
The 43-task inventory is [enterprise-acceptance-plan.json](../scripts/enterprise-acceptance-plan.json).
A two-request smoke is one entry in that inventory; it does not certify the other
fault, recovery, capacity or contract cases.

本文是全新 PG、一个企业管理端和两个独立 Gateway 的部署及验收参考，不包含
T01/T02/T96、Higress、Desktop 或发布制品验收。43 项清单区分生产操作、协议/夹具
检查和真实故障证据；两次调用的最小闭环不等于 43 项全部通过。

For executable startup steps, use [Kubernetes deployment](enterprise-kubernetes.zh-CN.md),
[Linux image preparation](enterprise-container-images.zh-CN.md) and
[WAL registration](enterprise-wal-registration.zh-CN.md).

A successful startup verifies the mounts and process configuration. To check billing,
send a model request and compare its provider receipt, original WAL identity,
PostgreSQL records and durable acknowledgement. Keep these results tied to the
tested build and deployment.

启动成功只证明挂载和进程配置符合预期。验证计费时，请发送模型请求，并按同一请求核对
供应商回执、原始 WAL 身份、PostgreSQL 记录和持久确认。结果须绑定实际构建和部署环境。

## 1. Keep the authorities separate / 分开部署权限

Use matching-source artifacts and record their hashes before installation. The
daemon-package and Gateway-package executables are both named `hirouted`; keep
separate deployment paths and manifests. Neither is a substitute for the other.
Preserve the management protection key and the separate observation cursor key,
both nonzero 32-byte binary files, across restarts. Do not print them, put them in
argv/ordinary JSON, or copy them into evidence. Provider/employee secrets and
workload SA tokens have independent authority.

同源产物分别按管理端与 Gateway 归档，禁止同名二进制互相覆盖。保护根和观测游标
密钥是两个不同的 32 字节持久 Secret；供应商密钥、员工模型凭据、管理登录凭据、
工作负载 Token 互不替代。

| Authority | Production input | Evidence, excluding secret bytes |
| --- | --- | --- |
| DBA/operator | Dedicated empty PG16 database/schema; migration and runtime identities, TLS CA and hostname | Provisioning identity and database/schema, product `probe` result, binary/source hashes |
| Migration owner | Private PG migration config | `bootstrap-control`, `bootstrap-observation` receipts |
| Management administrator | Existing Console/Local Control owner, normal source/price/Plan operations | Stable operation IDs, terminal state, source/binding/Plan revisions, price quote |
| Employee access issuer | Employee credential bound to the intended Plan/protocol and publication | Grant identity/generation and actual active publication; not the key |
| Workload/volume operator | Authentic Pod/SA/UID and owned WAL volume; original producer registration | Current accounting epoch, claim/holder/producer identity and accepted registration |
| Gateway | Read-only CA/token mounts and private WAL/Replay/Content roots | Readiness, applied publication, original producer/sequence/event IDs |

Real Kubernetes SA projection, Pod extras and PVC ownership require the deployment
owner's actual authority. A controlled TokenReview issuer or host-owned directory
is useful for bounded native acceptance, but must retain that label.

## 2. Bootstrap an empty PG and start management / 空库与管理端

Have the DBA provision the dedicated database and roles according to
[management-postgres.md](management-postgres.md#roles-and-schema-bootstrap).
This guide never creates a database with the runtime role. A test fixture's Unix
socket/trust setup is not the production TLS/SCRAM policy.

使用 DBA 预建的独立空库和 schema；迁移身份只负责指定 schema，运行身份不拥有
DDL/admin 权限。以下是现有正式二进制命令，不是测试 example：

```sh
hiroute-management-db --config /run/hiroute/migration.json bootstrap-control --runtime-role hiroute_runtime
hiroute-management-db --config /run/hiroute/migration.json bootstrap-observation --runtime-role hiroute_runtime
hiroute-management-db --config /run/hiroute/runtime.json probe
```

`bootstrap-observation` installs Gateway sync, Tier1, current observation and
compensation/deletion schemas through their production installers. Runtime startup
checks these schemas; it does not repair partial schemas. If budget-limited provider API Keys
are selected, additionally use the real quota-issuer/provisioner path in
[management-postgres.md](management-postgres.md#provision-a-limited-key-ledger).
Policy limits do not initialize execution balances.

Use the same service user and HOME for Console initialization and management:

```sh
hiroute console init --mode loopback --port 5838
hirouted --role management \
  --management-config /run/hiroute/runtime.json --workspace enterprise/main \
  --storage-root /var/lib/hiroute-management --runtime-root /run/hiroute-management \
  --management-console-assets /opt/hiroute/console \
  --management-sync-config /run/hiroute/sync.json \
  --management-observation-key-file /run/hiroute/observation-cursor.key
```

`sync.json` uses the complete current
[SyncConfig deployment contract](management-gateway-sync.md#deployment-inputs),
including TLS, API trust, allowed namespace/SA and explicit lease/capacity values.
Omitting `usage_authority_file` is sync-only: it cannot acknowledge accounting.
Initialize authorship before exposing model traffic; after trusted volume/producer
registration, restart with the actual authority file to attach the durable receiver.
Keep these startup stages in the evidence rather than claiming sync-only is fully
accounting-ready.

管理端 `HIROUTE_RUNTIME_DIR=/run/hiroute-management` 指向正常 CLI 的 Local Control。
初始化、作者操作与授权期间先不放行员工模型流量；接上可信 WAL 归属后再放行。
省略 `usage_authority_file` 的同步就绪不能作为账务接收就绪。

## 3. Author a Native source, price and Plan / 正常业务写入

Discover installed command schemas rather than manufacturing records:

```sh
hiroute schema show --command-id compute.connection.test --include-schema --output json
hiroute schema show --command-id compute.connection.preview --include-schema --output json
hiroute schema show --command-id prices.effective --include-schema --output json
hiroute schema show --command-id prices.override.preview --include-schema --output json
hiroute schema show --command-id routing.preview --include-schema --output json
```

The intended ordinary Native path is the protected-input file descriptor followed
by `compute connection test`, Preview and Apply. Use the exact draft, model facts,
returned candidate and current revisions from
[the Native source reference](standalone-cli.md#connect-a-native-api-model-source). Secrets do not
belong in that draft. Keep the same Apply/idempotency key after uncertain delivery;
read the original Operation until terminal. The provider owner connects these ports only when management starts with
`--management-sync-config`, using that same protection root. The sync bootstrap
installs the provider secret effect/head schema. New Native connections use explicit Direct networking. To recheck a saved
connection, select the existing source so the check and save use its ID and revision.
The [Console guide](web-console.md#saved-native-api-connections) describes the flow. This reference selects a custom ordinary
Native provider, not subscription or TokenPlan indirection. Use the deployed
candidate's production adapter and retain its actual operation and credential-effect
receipts; the manifest startup rehearsal does not requalify supplier requests.
An ordinary Registered option is usable only when server options and the actual
check admit a BuiltinNative ProviderApiKey without explicit materialisation.
TokenPlan, AgentSubscription, CPA and OAuth are not supplied here; catalog presence
is not credential authority.

正式来源写入必须走受保护 FD → 正常 test/preview/apply → 原 Operation 终态，并由
生产 secret effect 保存实际凭据；不能把 `t95_prepare_observation` 的 source/route
写库包装成管理员命令。新部署入口仅在启用同一保护根的 management sync 时接线，
此流程使用 Direct。维护已有直连接入时，从模型页选择原接入，按原修订重新检查和保存。生产source初建的
Direct网络由T07正常消费，不另造legacy route。仍须核对实际凭据指纹和generation。

```sh
exec 3</run/private/provider-key
hiroute protected-input register --candidate candidate/native/enterprise-provider --secret-fd 3 --output json
exec 3<&-
hiroute compute connection test --request-stdin --output json < native-test.json
hiroute compute connection preview --request-stdin --output json < native-save-preview.json
hiroute compute connection apply --request-stdin --output json < native-save-apply.json
```

Each JSON input comes from the installed schema and preceding actual response.
Apply carries the exact returned spec/digest/revisions and a retained unique key;
`native-save-apply.json` contains no provider secret. Do not replace missing
capability facts, source IDs or revisions with the example strings above.
After the original Operation is terminal and the source can be read back, release
the temporary protected input with
`hiroute protected-input release --candidate candidate/native/enterprise-provider --output json`.
Retain the original Operation lookup after an uncertain response.

Read the exact saved binding with `prices effective`. A manual price Preview/Apply
uses the returned `edit_context`; integer rates are currency micros per million
tokens, with distinct uncached-input/output/cache-read/cache-write buckets.
Missing prices remain unknown. See [price editing](standalone-cli.md#sessions-actual-selection-and-usage-facts).
For the first smoke, select one fixed Native Responses model, no decision model,
retry or fallback, so one accepted attempt is an explicit assertion. Publish through
the normal Plan editor or `routing preview` → `routing apply`, then read terminal
operation and active publication. Preserve the actual Plan, binding and served alias.

价格通过正常有效报价及 Preview/Apply 设置；Plan 通过正常路由作者入口发布。
首次 smoke 固定一个 Native Responses 模型，不开启决策、重试或回退。预算、授权、
Plan 和价格各有独立权限，不得仅凭 source 保存成功就推断员工可调用。

## 4. Required deployer entries / 不能绕过的部署入口

The following table identifies the production boundaries required by a deployment.
Verify each deployed candidate's executable/API and observed receipt. If an entry
is unavailable in that candidate, stop its dependent deployment step; do not
substitute fixture SQL or invented commands.

| Entry | Current production boundary | Not an acceptable substitute |
| --- | --- | --- |
| Native source credential admission | Normal protected-input + compute operation and production credential adapter | Example `put_credential`, test token literal, direct source/native-route SQL |
| Price and Plan authoring | Normal price and routing Preview/Apply + retained Operation | Inserting a compiled publication manually |
| Employee Plan access grant | Production `employee-grant` operator, using actual published Plans and exact CAS head | `t95_prepare_observation mode=grant`, Agent connect with unrelated host side effects, editing publication bytes |
| Read current accounting epoch | Production `hiroute-management-db gateway-epoch --workspace W`; no initialisation on read | Guessing epoch from config or accepting the Gateway report as authority |
| Register owned WAL holder/producer | Existing production `usage_authority_file`, read at management start; owner supplies actual mount/holder and original generated producer registration, using discovered current epoch | Granting volume authority from an untrusted announcement; copying a host test claim as PVC proof |

所选候选若缺少这些入口，应交生产 owner 解决，不能在外部驱动里自行写库、签发员工
权限或补造 epoch/水位。测试 helper 只能留在明确标记的夹具验收中。

### Publish employee access / 发布员工模型授权

After normal Plan publication, read its actual T93 publication head through the
existing CLI. Use `.data.publication.revision`, not `.data.agent_plan_revision`,
as the operator CAS baseline:

```sh
hiroute routing show ACTUAL_PLAN_ID --output json
hiroute-management-db --config /run/hiroute/runtime.json employee-grant \
  --workspace enterprise/main --grant-id employee/acceptance \
  --plan ACTUAL_PLAN_ID --protocol responses \
  --expected-publication-revision ACTUAL_PUBLICATION_REVISION \
  --expected-generation 0 --token-file /run/private/employee-model-key
```

Repeat `--plan` only for explicitly authorised published Plans (maximum32). Other
supported protocol values are `messages` and `chat-completions`; this smoke uses
Responses only. A missing absolute private `--token-file` is generated using a
CSPRNG, fsynced and retained0600; an existing file is reused exactly. Bearer bytes
are never returned on stdout. Keep this exact file, grant identity and generation
for retries; a stale CAS is a conflict, not authority to mint a different identity.

The `hiroute.employee-grant-published/v1` receipt returns workspace/grant/generation,
publication identity, model-grant digest, actual `model_aliases` and `existing`.
Use those actual aliases for Gateway requests. A publication **record** digest
hashes stored canonical bytes; the Gateway readiness/receipt digest identifies its
installed payload. These are different quantities. The smoke keeps
`publication_record_digest` separate from `gateway_payload_digest`; never copy one
into the other or fabricate a Console control BundleVersion field. Copy
`publication_digest` into the input
`publication_record_digest`, and `gateway_publication_digest` into
`gateway_payload_digest`. The latter is derived from the verified Gateway snapshot
payload, not the stored-record hash. Retain the selected candidate's actual
issuance receipt and each Gateway's installation evidence before admitting traffic.

先通过正常 `routing show` 读取 `.data.publication.revision` 作为CAS基线，不能用
Plan修订替代。员工token只由明确私有文件生成/复用；stdout只含非secret收据与实际
served aliases。T93 record hash与Gateway payload hash不同，输入分别保存，禁止重标。
按相同grant/token重试，不在不确定提交后换身份新建。

### Discover the epoch and register WAL / 读取代次并登记WAL

After the first sync-only management start has initialised the workspace, use the
runtime identity for the production read-only discovery entry:

```sh
hiroute-management-db --config /run/hiroute/runtime.json gateway-epoch --workspace enterprise/main
```

The flat response contains `workspace_id`, `control_epoch` and `recovery_ready`.
An absent workspace returns a null epoch and false readiness without creating it;
a recovery-in-progress workspace returns its current epoch with false readiness.
Do not register or admit traffic until the returned epoch is present and ready.
The command rejects migration/owner identity and checks the actual schema. Retain
the deployed candidate's actual epoch response with the WAL registration evidence.

For each Gateway, collect its original `producer-<sha256>.json` from its own WAL.
The operator independently confirms the real PVC UID (or explicitly labelled
host-owned volume), Pod/SA/UID holder and all three producer tuples. Build the
operator-owned `usage_authority_file` using the exact
[three-stream registration format](management-gateway-sync.md#discover-the-epoch-and-register-wal-ownership).
Use one mount per actual Gateway and its own producer entries; the Gateway cannot
grant this ownership to itself. Restart every affected management receiver to load
the snapshot, then obtain full sync/confirmation before opening model traffic.
A process restart adds new coordinates and preserves still-pending old producers;
PVC takeover first fences the old holder/receivers globally.

`gateway-epoch`只读，不初始化缺失工作区；返回当前代且`recovery_ready=true`后才可
登记。运维从每个Gateway自己的WAL取原始三流注册，同时独立验证实际卷和Pod持有者，
不能让Gateway自授权。接收器只在启动时读取一次归属文件，更新后须重启各接收器。
旧生产者尚有积压时保留其原坐标；接管前先围栏旧持有者与旧接收器。

### Limited-Key opening / 受限 Key 开账

The following production operator sequence provisions the execution ledger of a
budget-limited provider API Key. It is separate from employee access issuance and
does not create a Plan or source. The manifest startup rehearsal does not establish
new quota-opening or charged-request evidence:

```sh
hiroute-quota-authorize --config /run/private/quota-issuer-pg.json --workspace enterprise/main inspect --budget-id ACTUAL_BUDGET_ID
hiroute-quota-authorize --config /run/private/quota-issuer-pg.json --workspace enterprise/main issue --grant-file /run/private/approved-quota-grant.json
hiroute-quota-provision --config /run/private/quota-provision.json --workspace enterprise/main --grant-id ACTUAL_GRANT_ID --publish
```

First complete the normal administrator budget-definition operation and initialise
T07 workspace/recovery readiness. Inspect returns the exact definition, digest,
completed owner and epoch. An authorised issuer approves the **explicit** opening
amount and Redis binding in the immutable grant; the policy limit is not a balance.
The issue response contains `grant_id`, `grant_digest`, `ledger_address` and
`existing`, without credential bytes. The provisioner durably consumes the grant,
obtains the real Redis created/existing result, then publishes the matching T07
budget period and material revision. `period_published:true` means that PG metadata
step completed; a publication failure exits nonzero without a success receipt. A
receipt without `--publish` preserves the previous receipt-only behavior; neither
receipt proves a Gateway has applied the new period. Wait for the new snapshot and
actual Gateway confirmation, without inventing a restart requirement.

额度必须先有正常作者入口创建并完成的定义。签发方人工批准明确开账金额与 Redis
绑定；开通命令先保存一次性领取，再确认真实 Redis，最后发布预算周期。不能从
策略限额自动充值、换 grant 重开已消费账户，或将 receipt-only 当执行已生效。
员工模型授权仍由独立 issuer 发布，两个步骤各自保留真实收据。

## 5. Start two Gateways / 两个独立执行进程

Start Gateway A and B with distinct Pod/UID identities, owned WAL directories,
Replay roots, listen ports and original registered producer tuples. They use the
same management origin, workspace and allowed SA. In a real deployment, mount the
short-lived projected token and CA directory rather than `subPath` files.

```sh
HIROUTE_REPLAY_ROOT=/var/run/hiroute-replay-a/requests \
/opt/hiroute-gateway/hirouted --role gateway --listen 127.0.0.1:18417 \
  --control-plane https://management.example.invalid:7443 \
  --control-plane-ca-file /run/hiroute/ca.pem --control-plane-token-file /run/hiroute/gateway-token \
  --pod-namespace hiroute --pod-name gateway-a --pod-uid ACTUAL_UID_A \
  --service-account gateway --sync-workspace enterprise/main \
  --wal-directory /var/lib/hiroute-wal-a
```

Repeat for B with its actual identity and independent directories/port. Do not
invent Pod UIDs. Gateways receive no PG DSN/credentials. Before employee traffic,
require both `GET /_hiroute/ready` responses to identify the expected active
publication, plus separate actual Sync confirmation. Readiness alone is not the
confirmation RPC or a durable usage ACK. Optional Tier2 Content uses its own
512MiB directory and explicit receiving grants; never overlap WAL or Replay.

两个 Gateway 的确切 producer tuple 取自被管理方登记的原始注册，不从模型请求
自报。两实例都完整安装预期发布后，独立核对确认记录。真实 PVC、身份轮换、滚动
重启及排空仍在对应43项故障验收中，不由这两个 ready 响应推断。

## 6. External smoke and final evidence / 外部验收入口

Run [enterprise-acceptance.py](../scripts/enterprise-acceptance.py) from the
management user's environment where the ordinary CLI can reach that management
Local Control. It never starts a database/service, writes SQL, mints grants,
installs fixture observations or changes price/Plan. It issues two paid model
requests, one directly to each Gateway, after its wrong-token checks. Use an
isolated fresh workspace with no other model traffic and synchronised clocks.
The first run requires no prior persisted requests; a retry uses a new workspace,
not erasure/reset of evidence.

驱动消费部署结果而不代替部署者授权：两次真实模型调用会计入供应商用量。它通过
正常 CLI 查实际持久会话/收据/逐页事实/费用，用原 producer 与请求时间窗关联，
并检查两次读取的生效价格未变化。凭据从私有文件读，不进入 argv、输出或配置副本。
原始 CLI 收据可能含业务元数据，整个输出目录保持私有，不默认公开上传。

Copy and populate the example [input](../scripts/enterprise-acceptance.example.json)
from actual deployment receipts, then run:

```sh
python3 scripts/enterprise-acceptance.py --config /private/fresh-acceptance.json --output /private/new-evidence-directory
```

For a direct non-loopback HTTP Gateway service, set `allow_plaintext_http: true`
in that Gateway entry only when the deployment permits the existing internal HTTP
model listener. Otherwise use loopback/port-forward or an actual HTTPS endpoint
with its CA; the script never downgrades an HTTPS request. This choice does not
change the independently mandatory TLS/TokenReview management RPC boundary.

A `fresh_deployment_smoke_passed` result requires both distinct registered producers,
expected Plan/publication/binding/model, one accepted attempt per request, complete
fact pagination, foreground/recorded input-output usage agreement and known persisted
cost equal to the stable effective price calculation. Unknown usage/price/cost fails
this **complete-accounting** smoke; it is retained as a gap, never zero-filled.
The driver neither reads nor asserts a full control BundleVersion on a Console DTO,
and effective quote stability is not a fabricated per-attempt frozen-quote field.

The source SHA is an operator-supplied deployment identity, not remote executable
attestation. Retain exact artifact/source hashes and actual startup/Sync records
separately. Provider HTTP request IDs can be absent and are distinct from Responses body IDs.
The driver retains both without assuming equality, and uses the exact registered
producer and isolated request window rather than inventing an identifier join. An HTTP401 alone does not prove zero supplier calls; an independent
supplier ledger is required for that negative assertion. Persisted CLI projection
is not direct PG full-wire-byte equality. Those stronger proofs keep their own
receipts in the final 43-item inventory.

正式完成43项还须收齐同一冻结源的协议、鉴权、PG故障/恢复、Redis双副本、额度、
prepared/delivered、删除补偿、Tier2/精确丢失、容量和长SSE排空证据。
`enterprise-acceptance-plan.json` 的每项都有所需证据，初始状态均为未执行；smoke
不会把未执行项自动改成通过。真实集群投射/PVC和发布范围另行标记，禁止用本机
受控issuer/目录冒称现场集群资格。
