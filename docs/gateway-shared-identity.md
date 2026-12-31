# Shared Gateway identity and key epochs (T24)

Direct prerequisites are T08 (complete pinned memory snapshots) and T06
([state contract](gateway-enterprise-state.md)).

## Identity authority

Enterprise mode reuses the existing native header and body parsers. A reliable
Agent identity produces the same observation session, context-hold, routing-history,
reasoning and history-root addresses on independently started Gateways with the
same snapshot. The address namespace binds workspace, control_epoch and key_epoch;
current grant/route authority remains part of the existing scope derivation.
Existing branch allocation and continuity proofs remain with the one history
state machine. Known branches inherit the shared root; T25 supplies authoritative
shared branch allocation/CAS rather than adding another branch state machine here.

For the Sessions view, a request without a native identity can fall back to the
scoped HMAC of the complete first user message. The input must be identifiable
as user text and eligible for the existing digest. The workspace, authority,
grant, route, served model and protocol scope the grouping. Requests with the
same eligible opening text can appear in one inferred conversation, including
across replicas using the same correlation key. Different conversations that
share a grant and opening text can also group together. Conflicting identities
or unsuitable input keep separate request-scoped observations.

Long opening text stored in Replay is read in bounded chunks for the same full-content
HMAC used by inline text. The existing fingerprint work budget also applies to this
optional inference. Unreadable or over-budget input keeps request-scoped observations.

Each call retains its own request ID, execution facts and billable usage.
Shared context, reasoning, history recovery and native continuation still require
their existing independent identity proofs. Existing observations retain their IDs.

`ContextHoldStore::digest_key_for_request` selects the pinned shared material in
enterprise mode. History capture and Responses reasoning use that same selection.
History scope/anchor hashing also uses the pinned generation instead of a second
process-local nonce. No current-head credential, price or key is borrowed by an
older in-flight request.

## Current write and previous read

`SessionIdentityKeys` exposes ordered derived addresses: current first, then at
most one still-valid previous read-only generation. It contains derived identifiers
and validity handles, not raw HMAC material. Cached previous addresses expire on
their original monotonic deadline; manifest renewal cannot extend that deadline.

`SharedStateIdentityKey::writable_for` requires a current writable address, matching
workspace/control/key epoch and a still-valid key. A previous read candidate can
never be promoted into a writer by the lookup path. Old-generation addresses also
occupy a distinct namespace, including when key material happens to be identical
across an epoch increment. Known same-epoch material cannot be rebound through the
previous-key field. Control-plane recovery isolates the namespace by control_epoch.

Adapters must apply the current-generation write check together with existing
authorization, state_epoch/branch/revision CAS and deletion barriers. The identity
check is not a substitute for any of those checks. A stale replica does not gain
permission to write the new generation's address by retaining its old snapshot.

This phase supplies the key/epoch boundary used by T25–T28. Those tasks own actual
Redis reads/writes, previous-address lookup and migration of Store state, and the
same-session A→B continuation acceptance. A derived read candidate alone does not
claim that shared history or a response was recovered. T23 supplies the real async
Redis client, TLS/ACL and script-failure behavior.

## Evidence boundary

The original T24 implementation left the ordinary Gateway CLI configuration-empty
until the authenticated client was wired. Current remote deployments enroll each
node with a scoped join credential, then use its client certificate for configuration
and usage RPCs. The registered node, workspace and process epoch identify that
control-plane connection. The Agent/session identities described here remain the
request-level continuity boundary. See [node enrollment](enterprise-deployment-acceptance.md#native-node-enrollment-and-dedicated-ca)
for the current startup path. Explicit `e2e-test-control` builds can emit redacted identity
receipts with `HIROUTE_E2E_ENTERPRISE_IDENTITY_RECEIPTS=1`. Receipts contain derived
IDs, key epochs and read/write status only. They are a local acceptance seam,
not a supported administration API, configuration cache or secret export.

Unit and two-real-Gateway acceptance cover header-only/body-only identity,
independent instances, absent identity, key-only rollover, previous-key expiry,
read ordering, stale write rejection and forbidden same-epoch key rebinding.
Disk/log scans exclude snapshots and raw key material. Redis Store continuation,
node enrollment, certificate rotation and revocation, deployment drain and PG
billing keep their own gates. Earlier TokenReview/SA acceptance records describe
the retired deployment identity and do not establish current node-certificate
acceptance.

## Canonical shared fingerprints (T25 primitive)

`runtime_fingerprint::FingerprintMode` selects the existing Local MD5 fast path
or pinned-generation HMAC-SHA256 before canonical inputs are read. History setup,
strict/semantic history, branch anchors, accepted response boundaries and completed
native tool batches all use the selected mode. Shared mode reads and verifies the
original Replay bytes; it neither reads nor hashes an MD5 cache entry. Local
instance nonces do not enter shared history hashes. JSON is canonically ordered,
including typed tool arguments; raw JSON-only contextual anchors cannot become
shared recovery proof. Evidence budgets remain optional: losing proof cannot stop
otherwise valid forwarding or manufacture a truncated proof.

Shared proof carries `algorithm=hmac-sha256`, `input_version=1` and `key_epoch`.
Boundary/tool comparisons require equal stamps. Their serializers reject Local
proof, and readers reject absent/unknown stamps or unsupported input versions.
The shared Store envelope additionally owns workspace/control epoch, source
revision, state/branch/revision CAS and deletion fencing. A digest stamp alone
cannot authorize a read, continuation, migration or write. Existing prepared vs
confirmed downstream tool-delivery semantics stay intact.

The Store/core integration must select the request-pinned current generation for
new proof. A still-valid previous read generation can recompute proof from the
original continued input; previous hashes are never rehashed into current proof.
Expired read material, missing originals and contextual/unsupported evidence lose
continuity and require gap/reset. This primitive does not extend HMAC deadlines or
activate Redis recovery by itself; the T25 Store owner owns those checks and the
two-Gateway A→B acceptance.

## Shared Agent history Store

When a remote Gateway has `shared_redis`, optional decision history imports an
owned, versioned scope snapshot before local admission and writes that same state
machine's result after downstream completion. Local remains the default. The
snapshot preserves business IDs, decisions, executions, segments and typed
checkpoints; locks, pins, pending ownership tokens, active hashers and monotonic
clocks never cross Redis. Imported ownership tokens are freshly allocated.
Unconfirmed requests import as partial with no accepted response/tool proof.

Each atomic write binds state epoch, business branch ID, base revision, operation
ID and payload hash. Recent identical operations reconcile without another update
or TTL renewal. Conflicts and operations outside the bounded window disclose a gap;
they never retry inference or overwrite another replica's history. A frozen write
deadline cannot outlive its TTL, so expired original creation operations cannot
recreate their old epoch. Session index and deletion barriers fence reads and writes.
An indexed per-state gap token fences concurrent skipped requests against frozen
snapshots. A successful write consumes only the token it captured; later gaps
reject the stale operation and remain visible to the next replica.

Only current pinned-generation evidence is writable. Previous-generation state is
left intact; without a verified migration, a current request needs a fresh anchor
and cannot silently resign prior proof. This initial coordinator does not migrate
previous-generation snapshots. Its state is an unreleased rebuildable runtime
cache; released Local calls and persistent configuration formats are unchanged.

The process retains only the existing budgeted local Store as its content mirror.
A fixed, charged coordination table bounds metadata; collisions and concurrent
same-scope activity skip optional history. No memory lock spans network I/O.
On Redis timeout/unavailability, a mirror can be read only before its original
trusted server TTL expires and when the continued request proves the full accepted
response or delivered tool batch. Missing/mismatched mirrors, positive corruption,
identity rejection and deletion results produce a gap while forwarding continues.
Offline access never renews the trusted mirror deadline.
Owned import/export and JSON encoding also reserve temporary Store budget; losing
that optional reservation discloses a history gap without rejecting forwarding.

## Prepared terminal output

Shared Agent history writes an indexed `:prepared` sibling before the first bytes
of an encoder-certified terminal batch. One absolute 200ms deadline covers the
bounded canonical worker preview, blocking snapshot/encoding work and Redis write.
The preview leaves accepted offsets, usage and delivery observations untouched.
The record explicitly carries `phase=prepared`, original business IDs, the owned
scope and separate strong response/tool candidates. The existing unconfirmed
snapshot still imports as a gap; the new sibling grants no delivered authority.

An unavailable Redis or exhausted optional reservation releases the original
output at the deadline without repeating inference. Encoded local candidate bytes
remain charged until the request lease completes; the existing Store continues
capturing genuinely accepted response bytes. The final state write preserves the
prepared sibling's phase. Request-level delivered promotion and takeover consume
their own later contracts; this step does not infer client receipt or tool use.

共享历史在编码器确认的终态批次首字节写出前保存带会话索引的 `prepared` 候选。
规范化预览、快照编码与 Redis 写入共用 200ms 绝对时限；失败后放行原响应，
保留预算内本机状态，不重放供应商请求。`prepared` 只表示生成结果已准备，
不表示本跳或客户端已接收；已接受字节与后续交付晋升仍由各自边界确认。
