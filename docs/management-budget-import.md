# Import frozen execution-budget openings

This is the explicit T96 stopped-source path, separate from normal management
startup and renewal. Keep source writers/restarts and destination serving writers
stopped through capture, mapping, quota opening and final reconciliation.

Build the operator entry from the eventual qualified candidate:

```sh
cargo build --locked -p hiroute-daemon --features offline-import --bin hiroute-quota-import
```

Use the existing offline importer to stage/map the authenticated source first.
Install T29's companion schema using the migration owner and separate issuer and
normal provisioner identities:

```sh
hiroute-management-db --config /private/target-migration.json bootstrap-quota-provision \
  --provisioner-role quota_provisioner --authorizer-role quota_issuer
```

The trusted issuer inserts an immutable `QuotaProvisionGrant` using T29's existing
grant schema and canonical-digest/address rules. For migration, additionally bind
`import.source_id`, `import.manifest_digest`, `import.source_budget_epoch` and
`import.source_renewal_index` to the frozen source manifest. The target workspace,
definition digest/completed owner, control epoch, explicit nonzero target budget
epoch, period ID, expiry, Redis endpoint/DB and prefix all come from that grant.
The source's epoch may be zero; a different target epoch must be explicitly
authorized. Normal `hiroute-quota-provision` refuses import grants.

Amounts are not CLI inputs. SQLite `balance_micros` includes reservations, so the
importer derives `available = balance - reserved`, `occupied = reserved`, keeps
`spent_micros` and preserves lifetime spending/renewal index. The issuer's
`opening_micros` must equal source `balance + spent`; it is an invariant, not an
instruction to use policy limits. For example, balance 970, reserved 200 and spent
30 become available 770, occupied 200 and spent 30, with opening 1000 even if the
configured limit is 5000. Zero and supported negative availability remain valid.
Values outside T29's existing representable execution range refuse migration.

Every unresolved source `reserved`/`sent`/`pending` record is retained as a
management-only `import-hold` with original ID, epoch, state and amount, conservatively
`unknown` without a TTL or unsent reaper. Current-source-epoch amounts must sum to
the frozen reserved counter. Earlier-epoch holds stay preserved but do not debit
the current period, matching local reset semantics. The importer does not invent
usage or replay historical charges into accounting. Source reservation/charge rows
remain in the authenticated encrypted PG archive. Later adjudication is
management-owned; Gateway retries cannot release imported holds.

Use a private configuration file containing `postgres` (the same offline migration
identity) and `redis` with `endpoint`, `username`, absolute `password_file`/`ca_file`,
`prefix`, `connection_timeout_ms` and `operation_timeout_ms`. The management Redis
identity needs target account/index keys and `:import-hold:*` through the existing
TLS/config boundary. It is not borrowed from Gateway credentials.

```sh
hiroute-quota-import --config /private/quota-import.json \
  --protection-key /private/target-key --source /private/stopped-source \
  --scratch /private/import-scratch --workspace default --grant-id frozen-budget-1
```

The importer holds T16/import locks, authenticates frozen staging and authority,
and commits the one-way PG claim before Redis. One atomic Lua invocation creates
the exact opening and all holds, or verifies existing immutable opening state. A
private source/account receipt prevents a second grant, prefix, endpoint or period
from reopening that source account. No existing ledger is overwritten.

Only a successful Redis result records verification and the matching production
budget period. Final `hiroute-offline-import reconcile --enable ...` checks every
source budget's receipt, opening digest, current definition, issuer claim, address,
period/epoch and unexpired authority; missing/unverified budgets retain
`execution_budget_opening_not_provisioned`. Other T96 blockers still apply.
Before promotion, retain receipts and keep Redis under the same deployment
ownership; an independent destructive reset invalidates that operational cut.
Gateway admission remains fail-closed if its ledger later disappears.

A Redis timeout or lost PG claim reply does not authorize new credit. A retry can
only verify an existing account. If the claim committed but Redis was never created,
or the ledger/index/holds were lost or altered, preserve source, claim and evidence
for explicit owner reconciliation; never delete a claim or reissue it under another
locator. If Redis succeeded but the final PG reply was lost, the same grant may
verify the exact account and finish its pending receipt. Once import is ready, the
offline consumer refuses to reopen it.

## 中文操作边界

先冻结本地源和目标写者，再用同一捕获身份完成 stage/map。额度管理方使用既有 T29 独立
签发身份，把源 manifest、源 epoch/renewal index 与目标 budget/period/epoch、Redis 目标
显式绑定到一次性 PG grant。命令不接收金额、重置或“已成功”开关。

迁入可用额为 `balance-reserved`，占额、已花费、历史花费和续期位置保留；未决记录保留
原状态与 epoch，并以不自动过期的未知占额保存。旧周期记录不再扣新周期余额，不生成新用量。
实际 Redis 成功后才记录核验和生产周期；缺少回执继续阻止切换。已领取但账本缺失时只允许
明确的管理对账，不能换前缀或重新签发来补钱。该入口不提供未知占额的自动释放机制。

This implementation iteration executed no build, test, diagnostic or Redis/PG drill.
Final-main qualification must include populated captures, Unknown holds, old periods,
duplicate/concurrent attempts, lost replies, missing/corrupt accounts/indexes and
actual Gateway spending against the migrated ledger.
