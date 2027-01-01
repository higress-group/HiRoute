# Fresh enterprise deployment and acceptance reference

This is the source-bound operator reference for a **new** HiRoute management
PostgreSQL database and two independent Gateways. Run the smoke against the
same candidate and deployment that the evidence identifies.

本文是全新 PG、一个企业管理端和两个独立 Gateway 的部署及验收参考。核验结果须绑定
实际候选版本及部署环境。

For executable startup steps, use [Kubernetes deployment](enterprise-kubernetes.zh-CN.md),
[Linux image preparation](enterprise-container-images.zh-CN.md) and
[Direct delivery contract](gateway-enterprise-state.md).

A successful startup verifies the mounts and process configuration. To check billing,
send a model request and compare its provider receipt, original request/event identity,
PostgreSQL records and durable acknowledgement. Keep these results tied to the
tested build and deployment.

启动成功只证明挂载和进程配置符合预期。验证计费时，请发送模型请求，并按同一请求核对
供应商回执、原始请求／事件身份、PostgreSQL 记录和持久确认。结果须绑定实际构建和部署环境。

## 1. Keep the authorities separate / 分开部署权限

Use matching-source artifacts and record their hashes before installation. The
daemon-package and Gateway-package executables are both named `hirouted`; keep
separate deployment paths and manifests. Neither is a substitute for the other.
Preserve the management protection key and the separate observation cursor key,
both nonzero 32-byte binary files, across restarts. Do not print them, put them in
argv/ordinary JSON, or copy them into evidence. Provider/employee secrets, node enrollment credentials and the dedicated node CA
private key have independent authority.

同源产物分别按管理端与 Gateway 归档，禁止同名二进制互相覆盖。保护根和观测游标
密钥是两个不同的 32 字节持久 Secret；供应商密钥、员工模型凭据、管理登录凭据、
节点接入令牌与节点签发 CA 私钥互不替代。

| Authority | Production input | Evidence, excluding secret bytes |
| --- | --- | --- |
| DBA/operator | Dedicated empty PG16 database/schema; migration and runtime identities, TLS CA and hostname | Provisioning identity and database/schema, product `probe` result, binary/source hashes |
| Migration owner | Private PG migration config | `bootstrap-control`, `bootstrap-observation` receipts |
| Management administrator | Existing Console/Local Control owner, normal source/price/Plan operations | Stable operation IDs, terminal state, source/binding/Plan revisions, price quote |
| Employee access issuer | Employee credential bound to the intended Plan/protocol and publication | Grant identity/generation and actual active publication; not the key |
| Node enrollment operator | Workspace-scoped join credential reusable until disabled or gateway archival | Grant ID, enabled state, registered node ID and workspace; exclude the token |
| Management certificate issuer | Dedicated node CA certificate and private key, available only to Management | CA fingerprint, validity, key usage and issuer configuration; exclude the private key |
| Gateway | Trusted Management server CA, per-node client certificate/private key, private Replay/Content roots | Registered node/workspace/process, readiness, applied publication, original producer/event IDs |

The same enrollment protocol applies to native Linux processes, Docker and
Kubernetes. Node and workspace authority comes from the server-registered identity.
Pod names, hostnames and runtime accounts describe deployment placement and do not
grant HiRoute access. Historical SA/TokenReview results must remain labeled with
the retired source revision; they do not qualify this identity path.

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
including server TLS, a dedicated node-signing CA, protected snapshot material and
explicit lease/capacity values. Enrollment uses server-authenticated TLS on the
same port; business RPCs require a verified node client certificate. The listener
always includes the Direct usage receiver. Admission checks the registered node,
workspace, authorization state and PG-confirmed process. No accounting-volume
configuration is required. Initialize authorship and employee
authorization, then confirm both Gateways before exposing model traffic.

管理端 `HIROUTE_RUNTIME_DIR=/run/hiroute-management` 指向正常 CLI 的 Local Control。
用量接收器随 SyncConfig 启动；模型流量开放前，先完成正常作者操作、员工授权及两个
Gateway 的完整配置确认。用量 ACK 表示对应 PostgreSQL 事务已提交。

### Native node enrollment and dedicated CA

Linux processes can use the same production protocol without Kubernetes. Prepare
the runtime PG configuration, Management server certificate and private key, its
trusted server CA, snapshot protection key and separate observation cursor key
through the existing deployment inputs. Run database bootstrap first. Provision the
Management state directory for its service user before the following commands.
The examples use OpenSSL 3 or newer and contain paths and public names only.

以下是可复用的独立节点 CA 示例。以管理服务用户运行，目录只由该用户管理。证书必须含 `CA:TRUE` 和 `keyCertSign`，公钥须匹配 PEM 私钥；管理端启动会校验这些条件和有效期。示例中的 CA 只用于 HiRoute 节点客户端证书。每次重启保留原有 CA，命令在任一文件已存在时停止，避免覆盖既有信任根。

```sh
set -eu
umask 077
NODE_CA_DIR=/var/lib/hiroute-management/node-ca
install -d -m 0700 "$NODE_CA_DIR"
test ! -e "$NODE_CA_DIR/ca.key"
test ! -e "$NODE_CA_DIR/ca.pem"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -noenc \
  -keyout "$NODE_CA_DIR/ca.key" -out "$NODE_CA_DIR/ca.pem" \
  -days 3650 -subj '/CN=HiRoute Node Enrollment CA' \
  -addext 'basicConstraints=critical,CA:TRUE,pathlen:0' \
  -addext 'keyUsage=critical,keyCertSign,cRLSign' \
  -addext 'subjectKeyIdentifier=hash'
chmod 0600 "$NODE_CA_DIR/ca.key" "$NODE_CA_DIR/ca.pem"
openssl verify -CAfile "$NODE_CA_DIR/ca.pem" "$NODE_CA_DIR/ca.pem"
openssl x509 -in "$NODE_CA_DIR/ca.pem" -noout -dates -ext basicConstraints,keyUsage
```

`ca.key` is the online node-signing key. Grant read access only to the Management
service user or its dedicated read-only container mount, and keep an independently
protected backup with the matching CA certificate. Keep the CA directory out of
images, source control, logs and node provisioning packages. Gateways receive the
Management **server** CA certificate and their own issued identity, never this
signing private key. Preserve and audit the node registry and revocation state with
PostgreSQL backups. Replacing the node CA changes trust and requires a planned
transition; changing files alone does not reauthorize old or revoked nodes.

节点 CA 的私钥和证书属于管理端恢复材料，不能将 `ca.key` 交给节点，也不能把它当服务端叶证书私钥复用。Management 的 TLS 目录另存平台签发的 `tls.crt`、`tls.key`，证书 SAN 覆盖节点实际连接的 Management DNS 名称。当前 `node_ca_cert_file` 接受一张 CA 证书，勿将多份不匹配证书拼成该文件。

Prepare a private `/run/hiroute/sync.json` with the following current deployment
configuration. The referenced PG configuration, TLS pair and two binary root keys
must already exist with the documented ownership. These sample paths match the
native startup command below.

```json
{
  "listen": "0.0.0.0:7443",
  "protection_key_file": "/run/hiroute/protection.key",
  "tls_directory": "/run/hiroute/tls",
  "tls_reload_interval_ms": 1000,
  "node_ca_cert_file": "/var/lib/hiroute-management/node-ca/ca.pem",
  "node_ca_key_file": "/var/lib/hiroute-management/node-ca/ca.key",
  "policy": {
    "manifest_ttl_ms": 300000,
    "credential_ttl_ms": 600000,
    "hmac_ttl_ms": 600000,
    "refresh_ahead_ms": 30000,
    "issuance_skew_ms": 0,
    "deletion_page_size": 128
  }
}
```

Start Management as the same service user and HOME used for Console initialization.
Keep it running in its terminal or normal service supervisor. Server TLS registration
and client-certificate business RPCs share port 7443.

```sh
export HIROUTE_RUNTIME_DIR=/run/hiroute-management
hiroute console init --mode loopback --port 5838
/opt/hiroute-management/hirouted --role management \
  --management-config /run/hiroute/runtime.json --workspace enterprise/main \
  --storage-root /var/lib/hiroute-management/state --runtime-root "$HIROUTE_RUNTIME_DIR" \
  --management-console-assets /opt/hiroute/console \
  --management-sync-config /run/hiroute/sync.json \
  --management-observation-key-file /run/hiroute/observation-cursor.key
```

Open Console through the normal `hiroute console open` flow in the Management user’s
Local Control context. Configure and publish the gateway's models and Plan, then
create a scoped join credential in its node access page. Save the one-time displayed
credential to the intended node's private `join.token` file through the approved
secret-delivery channel. The join credential is separate from the employee model
access key. The same enabled credential may register multiple replicas and remains
reusable for later restarts or scaling until it is manually disabled or the gateway
is archived. Each node still generates and keeps its own private key.

固定节点首次启动可同时传入 `--join-token-file` 和专属 `--node-identity-dir`，见下文双节点命令。目录中的私钥和证书须由该节点进程独占，重启时保留目录；凭有效已保存身份重连时沿用原节点身份。第二个进程不能共用该目录或复制其中身份冒充第一台节点。证书到期或节点被撤销时业务调用及续期停止，需要管理员重新授权接入，不能通过保留旧接入令牌绕过撤销。普通证书续期仍使用当前有效节点身份。管理员明确批准重新接入时，先停止旧进程并保全旧身份目录，核对撤销记录，再使用已启用的接入令牌并选择新的独占身份目录生成新节点密钥；不要把清除目录作为自动恢复动作。

Disable or revoke a join grant to stop new enrollment from that credential. Revoke
an enrolled node to deny its business RPCs and renewal, including an already open
connection. Archiving a gateway also disables its node access. For a planned removal,
close ingress and drain requests and usage before revocation. Offline nodes may keep
a previously installed snapshot until its lease expires, so inspect ingress and
provider authority separately when immediate traffic removal is required.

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
| Enroll and authenticate a node | Scoped join credential, independently generated node key, issued client certificate, current PG authorization and confirmed process | Reusing another node's private key, a Kubernetes token or fixture identity; treating readiness as a usage acknowledgement |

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

### Discover the epoch / 读取当前代次

After management initializes the workspace, use the runtime identity for the
production read-only discovery entry:

```sh
hiroute-management-db --config /run/hiroute/runtime.json gateway-epoch --workspace enterprise/main
```

The response contains `workspace_id`, `control_epoch` and `recovery_ready`.
An absent workspace returns a null epoch and false readiness without creating it.
Wait for a present, ready epoch before admitting traffic. Retain that response and
the registered node/process Sync confirmation. Discovering an accounting epoch
does not enroll a node or establish authority to write usage.

`gateway-epoch` 只读，不初始化工作区或解除恢复围栏。当前代已就绪且两个 Gateway
确认完整配置后才开放流量；固定节点凭有效的已保存节点身份重新同步，无状态新进程先完成注册。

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

Start Gateway A and B with independent node identity directories and Replay roots.
Use a separate host/network namespace or separate listening addresses for the two
processes. The private metrics listener uses port 9317 on the same address as the
model listener, so changing only the model port on one address does not isolate it.
Issue a join credential for the intended workspace before the first start. The same
enabled credential can enroll this workspace's replicas, including later replacements
and scaling, until manually disabled or the gateway is archived. Each replica still
generates its own node key. The two fixed-host examples below use distinct loopback
addresses, identities and join files.

```sh
# Run as node A's service user after provisioning its private directories and inputs.
HIROUTE_REPLAY_ROOT=/var/lib/hiroute-gateway-a/replay/requests \
/opt/hiroute-gateway/hirouted --role gateway --listen 127.0.0.2:18417 \
  --control-plane https://management.example.invalid:7443 \
  --control-plane-ca-file /run/hiroute-gateway-a/management-ca.pem \
  --join-token-file /run/hiroute-gateway-a/join.token \
  --node-identity-dir /var/lib/hiroute-gateway-a/identity \
  --sync-workspace enterprise/main

# Run B in its own process/service context with separate private files.
HIROUTE_REPLAY_ROOT=/var/lib/hiroute-gateway-b/replay/requests \
/opt/hiroute-gateway/hirouted --role gateway --listen 127.0.0.3:18418 \
  --control-plane https://management.example.invalid:7443 \
  --control-plane-ca-file /run/hiroute-gateway-b/management-ca.pem \
  --join-token-file /run/hiroute-gateway-b/join.token \
  --node-identity-dir /var/lib/hiroute-gateway-b/identity \
  --sync-workspace enterprise/main
```

The examples show the identity and listener inputs. Add the deployment's Redis TLS
connection and per-node Content settings when those features are required, following
[shared-state inputs](management-gateway-sync.md#deployment-inputs). Gateways receive
no PostgreSQL credentials, node CA private key or shared node private key.

Before employee traffic, require each `GET /_hiroute/ready` response to contain its
own nonempty `node_id`, the expected `workspace_id`, status `ready` and an installed
`publication_revision`. Separately check the corresponding Management configuration
acknowledgement and digest. Readiness proves local installation and usable node
credentials, while a durable usage ACK proves a committed usage transaction.
Optional Tier 2 Content uses its own 512 MiB directory and must not overlap Replay.

两个 Gateway 各自登记节点身份，每次启动产生新的进程代次。两实例完整安装预期发布后，独立核对管理端确认记录、跨工作区拒绝和实际请求事实。Direct 32 MiB／4096 批次缓冲在积压、强杀和替换时可能丢失未确认数据；滚动重启和排空证据须覆盖投递结果与丢弃指标。

## 6. External smoke and final evidence / 外部验收入口

Use a fresh workspace with synchronized clocks and no unrelated model traffic.
Record the candidate source SHA and hashes of the Management and Gateway
artifacts. Keep the deployment evidence in a private directory.

1. Record the two Gateway process identities, expected Plan, active publication,
   binding, model and effective price. Confirm both processes have synced.
2. Send one authorized model request directly to each Gateway. Use loopback,
   port-forwarding or the deployment’s HTTPS endpoint. Record each response,
   provider receipt, request time window and execution producer.
3. Use the ordinary Management CLI from the management user's Local Control
   environment to read persisted session and request facts, including every page.
   Match each request by its observed producer and time window and check that it
   has one accepted attempt. Correlate provider input and output usage with Tier 1
   facts, the durable usage ACK and the cost at the stable effective price.
   Retain unknown usage, price or cost as an evidence gap.

Provider HTTP request IDs and Responses body IDs have separate meanings. Verify
any claim of zero or exactly one upstream call against independent provider
records. Keep direct PostgreSQL checks, recovery, Redis, replica deletion and
long-stream drain results with the same candidate's deployment evidence.

使用无其他模型流量的新工作区，记录候选版本、产物摘要、两台 Gateway 的实际身份和
同步结果。向两台 Gateway 分别发送一次授权模型请求。用 Management 的正常 CLI 逐页
核对持久化事实、实际 producer、供应商用量、Direct ACK 与按生效价格计算的费用。
缺少证据时记录缺口，并将凭据与业务回执保存在私有位置。
