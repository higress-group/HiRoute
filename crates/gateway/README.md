# Gateway request and decision boundaries

The production listener is composed in [server.rs](src/server.rs).
[publication/compiler.rs](src/publication/compiler.rs) turns one accepted
publication into immutable request authority. Read
[core_runtime.rs](src/core_runtime.rs) for the real request path: authenticate and
bind authority, prepare the canonical request and Replay, obtain a request-owned
branch decision, plan and freeze candidates, then admit execution into
`hiroute-gateway-core`. The core owns attempts, response commit, cancellation and
resource cleanup; the Gateway does not run a second execution loop.
Model TCP/TLS connection establishment has a separate process-owned budget: 10 seconds
by default. Set `HIROUTE_MODEL_CONNECT_TIMEOUT_MS` in the daemon's launch environment
to an integer from 1 through 60000 milliseconds, then restart the service. The first
publication freezes this setting for that process; invalid values refuse publication.
Changing a CLI shell's environment does not configure an already running service.
The budget applies per address, including proxy connection establishment, and is
clamped by the remaining attempt/logical-request deadline. DNS resolution precedes
this phase under the logical request scope. Classifier timeouts and model request-write,
first-byte and stream-idle limits retain their independent policies. Publication and
persisted Plan bytes do not acquire an environment-dependent field.

[Compiled candidate facts](src/publication/candidate.rs) retain typed profiles
and their existing digests per execution. Requests still acquire current core
configuration and compare its exact bytes/generation before consuming those
facts. Planner reuses a digest only when every corresponding immutable field
matches; its ordinary untrusted-input entry retains complete digest validation.
[Prepared execution facts](src/publication/execution.rs) also retain the existing
sealed envelope, exact lease target and their canonical digests. A bounded
request-local handoff can reuse them only for the same binding and exact sealed
byte allocation. Copied or changed envelopes retain full validation; request
reasoning derives a separately checked profile. The current attempt still checks
its target, profile identity, protocol, credentials and operational authority.
Live credential/grant checks stay at their existing request/attempt boundaries.

The [model selector](src/dispatch/selector.rs) and
[structural scanner](src/content_ref/ingress/scanner.rs) skip ordinary string runs
while preserving scalar escape, control and boundary transitions. Small
memory-backed ingress and nested arguments feed the existing serde parser from a
temporary, budgeted slice; disk-backed and pressured inputs retain the bounded reader.
[Runtime fingerprints](src/runtime_fingerprint.rs) reuse complete normalized
content within one request. MD5 here is an ephemeral equality check with framed
domains; authorization, native proofs and persisted observation HMACs retain
their cryptographic algorithms. [Prepared input](src/composition/prepared.rs)
may retain bounded candidate templates until the selected attempt uses them;
current authority/profile checks still run, and cleanup rebuilds the template.
Template serialization borrows the existing JSON tree while expanding its wire
markers. Replay serializes each canonical range under its existing memory gate
and derives range lengths from the same checked stream counters.
Native image data URIs retain their media-type prefix and expand the backed
Base64 suffix directly. They must not back an already compacted URI a second
time or forward an internal reference in place of the image payload.
The [ingress occurrence proof](src/content_ref/native_literals.rs) isolates
client literals after identity decoding; an equal locator is not proof of origin.
[Literal JSON backing](src/content_ref/literal_json.rs) streams already backed
descendants without a second full subtree. Final wire producers distinguish
literal identities and mixed string pieces from content references; raw JSON
replacements require a registered range containing one complete JSON value.
The Replay-backed Core session forwards its already charged reader chunks directly,
respecting smaller caller bounds without reserving the opaque network-codec maximum
or copying each chunk again. Range/EOF verification and final-owner cleanup remain
with the same Replay reader.

The [product daemon](../daemon/src/role_all.rs) defaults Replay to `replay/`
beside its `storage/` directory. It is outside storage upgrade snapshots.
`HIROUTE_REPLAY_ROOT` in the daemon launch environment still overrides the default.
If the open root was removed, the [Replay manager](src/replay.rs) securely reopens
or recreates it before admitting new request backing. Each request keeps its own
directory handles until the last reader releases them. Root preparation uses the
existing orphan TTL to reclaim expired request directories it can safely remove.
Unrecognized or inaccessible entries do not block request backing.

Production ingress moves its native tree into the canonical request; context
identity keeps only the original `metadata` and `client_metadata` roots so
externalizing native content cannot change Claude/Codex identity enrichment.

## Enterprise Tier 2 conversation capture

The Tier 2 sender requires authenticated control-plane sync, an exclusive Tier 1
WAL, `--tier2-content-directory`, and `--tier2-timeout-ms`. With those settings
alone, the sender announces lifecycle. The existing `--tier2-capture-content`
option explicitly selects legacy capture. Use `--tier2-managed-content` instead
to provision and announce both streams from startup, including while capture
policy is OFF. These options are mutually exclusive.

Managed capture samples the request's validated, pinned bundle once when
observation starts. It requires an explicit ON value, a valid snapshot for the
request workspace, and an installed stream pair in the snapshot's workspace and
control epoch. The resulting bit gates request and response content and is
recorded in the terminal Tier 1 fact. Policy changes take effect through bundle
sync without restarting Gateway. In-flight requests keep their sampled bit.
Stream registration and retries operate independently of body capture. Management
still authenticates the sender, authorizes stream registration, and separately
checks content delivery. See [management sync](../../docs/management-gateway-sync.md)
for the transport and storage boundaries.

[Optional content encoding](src/observation/content_work.rs) uses one ordered,
bounded worker per observation channel set. After existing continuity admission,
its immutable source retains only selected semantic messages and charged Replay
backing. Setup/tool-definition snapshots and opaque provider state are excluded. It does not
retain the raw ingress body. Request capture closes before response capture so
their transcript roots remain related. Accepted-output history and usage update
at delivery; neither waits for content encoding or SQLite. Capacity or capture
failure reports a gap and stops dependent capture for that request. The final
Replay owner releases files and reservations on all paths.
Product composition gives Content a 128 MiB queue allowance, independent of
32 MiB canonical capture and the other five channels' unchanged 16 MiB allowances.
Explicit-capacity test/library constructors keep their caller-provided ceilings.
Queue admission counts retained sources, record metadata and resident encoded
payloads; active source/cursor ownership is charged separately before traversal.
A single Content thread cooperatively resumes per-request serial futures. A
borrowed JSON cursor preserves canonical key order, Replay provenance, escaping,
chunk boundaries and HMAC bytes without copying the semantic tree. The borrowed
foreground fallback runs that same traversal synchronously and never waits for
background credit, encoded-overflow IO or SQLite; include its full local
encoding/Replay-read cost in performance measurements.

Content prefers RAM. Above its 96 MiB high watermark it can retain already encoded
records in private segmented temporary backing; below 64 MiB it resumes RAM after
outstanding spilled ownership drains. That overflow has independent 512 MiB
unreclaimed-disk admission, held-handle range verification and consumed-segment
cleanup. It retains no raw ingress owner and never acknowledges durability.
The existing Replay threshold/TTL, final file barriers, transaction commit,
per-record ACK/NACK and exact loss-prefix behavior are unchanged.

Queue credit and encoder/drain workspaces are independent. Before a sequence is
allocated, publication acquires its metadata slot and encoding workspace. A
reserved progress record can advance even when queued sources occupy all ordinary
data credit; durable delivery needs no second queue admission. Background waits
are reactive suspension, not a one-second loss deadline or polling. Normal
cancellation fences accepted canonical data without competing for a payload slot.
Fixed channel slots retain pointers; source, scratch, temporary disk and actual
process RSS are separate measurements. Accounting targets do not reject a legal
model request, and a healthy HTTP finish alone never proves capture completeness.

Ordinary Responses, Chat Completions, Messages and model-catalog clients may carry
their HiRoute connection token as `Authorization: Bearer <token>`. The current
publication still verifies the issued grant, protocol and aliases. Retained
`X-HiRoute-Token` clients keep explicit-header precedence, including when native
SDKs also send Authorization; an invalid explicit token never falls back to it.
Messages SDKs may send the same issued model-grant token through a single
`x-api-key` when both higher-priority carriers are absent. This carrier still uses
current grant/protocol/alias verification; arbitrary provider keys grant no access.
Qoder's dedicated entry and delegated run authority keep their existing rules.
Upstream authorization is rebuilt from the selected provider lease. The
[listener scenario](../../tools/e2e-harness/tests/p0_gateway_runtime/bearer_auth.rs)
covers admission, rejection, token rotation and outbound isolation.

[Client recovery classification](src/runtime/driver/client_recovery.rs) keeps
closed HTTP 400 causes after bounded candidate relay is exhausted. It returns
static text for [context overflow](../../tools/e2e-harness/tests/p0_gateway_runtime/context_overflow.rs)
and for [native Messages role rejection](../../tools/e2e-harness/tests/p0_gateway_runtime/messages_system_role.rs)
so the client can compact or retry its history. Provider text and request IDs
remain private, and later failures supersede an earlier recovery cause.

Branch candidates may use distinct execution keys for different reasoning settings
on the same model. Publication freezes `source_binding_id` for their current Native
credential membership checks; execution keys continue to own selection and runtime
state. Ordinary candidates retain their existing stable key. Older aggregate
projections are authenticated before Application rebuilds this binding from Plans.

The standalone `hirouted` entry can attach the same typed diagnostics using
`--diagnostics-root <private-root>` and an optional temporary
`--diagnostic-level-override`. These diagnostics do not enable session content
capture or execution-fact storage. At Info, failed attempts retain the safe
actual model and reasoning controls, HTTP protocol/status and body commit state.

Local execution errors also emit `request_execution_failure` at Warn, including
failures before `attempt_begin`. The original typed Core error is classified before
transport conversion. The same request token relates the error to request shape,
attempt/response admission and the last refused memory reservation's role, requested
bytes and stream/worker/process limits. This snapshot survives owner cleanup;
an optional-work refusal alone is not proof of the terminal failure's cause.
These records contain no raw errors, conversation content or credentials.
`attempt_preparation_failure` retains the same evidence when provider request
materialization fails and the Core handles it with a local reply or candidate
advance. Its presence alone does not establish the final request outcome.

For operational lifecycle telemetry, [accepted response capture](src/observation/content.rs)
reports transport writes only after they succeed, including an empty end-stream write.
[Product lifecycle validation](../domain/src/observation/lifecycle.rs) preserves its actual
zero byte count and frame identity; the [bounded receiver](../observation/src/writer/lifecycle.rs)
ACKs it in sequence before RequestFinished. These transport events describe delivery;
semantic output, usage and the business receipt retain their own facts.
An accepted Attempt means its output was delivered. A later native model failure
or truncation retains that identity and its failed model event; the Request and
history stage remain failed, allowing the receipt to preserve actual execution.

The registered Codex subscription request dialect omits redundant completed or
explicit-null reasoning-item status that its input parser rejects; null conveys
no completion proof. Public Responses paths keep the field, and unfinished states
are never normalized into completed history. [Native request projection](src/adapters/request/native.rs) applies
this normalization per candidate without changing the original request, reasoning
payload or other item metadata. Cross-protocol Responses output uses one shared,
response-scoped synthetic item identity across incremental and buffered renderers;
provider-native item IDs stay exact. The [request regression](src/adapters/tests/codex_replay.rs)
and [response lifecycle scenarios](src/adapters/response/client_stream_tests.rs)
cover endpoint isolation, replay and identity consistency.
The [native tool projection](src/adapters/request/native.rs) also lifts leading
Responses Lite `additional_tools` declarations into top-level `tools` for the
registered Codex subscription and standard Responses JSON candidates. It appends
the original declarations after existing top-level tools, including repeated
names and Replay-backed schemas. Other native Responses candidates retain the
envelope and its position. An in-history declaration excludes candidates that
would move it before earlier messages. The [cross-protocol tool adapter](src/adapters/tool_projection.rs)
checks for ambiguous definitions when it maps declarations to a target name.
[The standard Responses JSON dialect](src/adapters/responses_dialect.rs) is an explicit
request/attempt adapter contract. New registered Token Plan sources select it through
their exact Responses endpoint, including the ordinary source-local `UserDeclared`
model path. The endpoint registry does not imply executable catalog model qualification;
the [save/reopen regression](../daemon/src/control/runtime/model_connections/registered_token_plan_tests.rs)
uses the real registered check and durable source transaction without inventing catalog capabilities.
Native Codex subscriptions and old saved sources keep
their original dialect. It consumes boolean `encrypted` annotations only at JSON Schema
nodes, retains the complete tool declarations, and projects all-plaintext `agent_message`
content into assistant blocks carrying the original author/recipient and ordered text.
The [schema-position owner](src/adapters/schema_encoding.rs) is shared with
[ingress compaction](src/content_ref/ingress/schema.rs): schema nodes retain their protocol structure
for encoding negotiation and shape validation, while large descriptions, defaults and examples
remain Replay content. Business keys with the same names are not annotations. The canonical
IR and all request templates collect nested content references; the request memory budget
still charges retained nodes, keys and strings, including schema containers named `type` or
`role`; only string tags use the inline identity path. The shared
[template JSON value locator](src/adapters/request/template_json.rs) excludes literal object
keys from reference substitution without changing serde's wire bytes. Retained structure and
Replay-backed data keep equivalent output; value-reference counts and encoding validation
remain strict.
Peer author/recipient/item identities stay budgeted inline, and peer body text remains independently backed. Reserved Replay-marker
literals in those identities are preserved on native passthrough but rejected by this
metadata-text projection, which cannot embed a backed identity safely.
[Production-path Replay controls](src/adapters/responses_dialect_replay_tests.rs) compare
scan/parse/compact/IR/template output with inline bytes across native Responses, standard
Responses and portable Chat/Messages tools, including large data and budget refusal.
Original ingress history/source evidence is untouched. Cipher/mixed peer content and
historical function calls explicitly declaring encrypted paths cannot cross this boundary.
Such a function-call replay uses the same closed candidate-local portability failure;
malformed declarations remain ingress errors and encrypted source responses remain strict.
For reasoning history, [native request projection](src/adapters/request/native.rs)
uses the retained canonical encrypted state classified by ingress. Missing, null and
empty-string carriers keep their original shape; nonempty or Replay-backed opaque state
excludes the standard target, including legacy provider state without a sidecar.
For correlated native Responses routes, the [source evidence owner](src/responses_reasoning.rs)
remembers bounded ID and ciphertext fingerprints from accepted deliveries. Candidate
preflight and final wire materialization omit opaque items proven to come from another
configured destination and remove only the ID from foreign plaintext reasoning. The
store retains no response bytes. On a correlated mixed-source Plan with explicit
`store:false`, the OpenAI platform Responses candidate also receives recognized
plaintext summaries without untracked `rs_` references. This supports older history
after restart and leaves opaque or unsupported items to native replay. These
projections create no retry or ContextHold watermark.
The [two-way listener scenario](../../tools/e2e-harness/tests/p0_gateway_runtime/responses_reasoning_switch.rs)
checks foreign omission, same-source tool continuation and unrelated sessions.
Authorized prefix cleanup uses original canonical positions and excludes tool declarations.
The [reasoning regressions](src/adapters/responses_dialect_reasoning_tests.rs) and
[Replay checks](src/adapters/responses_dialect_reasoning_replay_tests.rs) cover these
boundaries without rewriting original history. The [preflight owner](src/composition/ports.rs)
records this closed portability failure per candidate so a compatible native member can
still execute; [listener controls](../../tools/e2e-harness/tests/p0_gateway_runtime/codex_nullable_reasoning.rs)
also cover the standard-only no-candidate result and subsequent tool-stage assessment.
Standard Responses function-call replay may omit vendor encoding metadata even when
schema annotations negotiated the response extension. Codex 0.147's
[custom-provider request builder](https://github.com/openai/codex/blob/rust-v0.147.0/codex-rs/core/src/client.rs#L837)
intentionally removes this optional field from its outgoing history. That omission
does not rewrite the native record or supply trusted origin evidence. A fresh native session, or native compaction which actually removes unsupported
items, is required before choosing the new source for such a conversation; no history is
rewritten and compaction itself may require a call through the old source.

The selected translator declares `encrypted_function_args: []` only when this actual
request negotiated the encoding extension. Chat/Message JSON tool producers use the same
request-bound result when mapped to Responses. Ordinary Responses clients receive no new
encoding field, so dropping unknown extensions cannot create an artificial history break.
The prepared request passes the same projection to the successful attempt, native/JSON
renderers and observation tracker; retry and fallback attempts derive their own result. Native Responses preserves missing, empty and nonempty declarations; malformed
or contradictory declarations fail without a successful terminal claim. Input replay and
accepted-boundary digests retain those distinctions. Nonempty encoding remains native-only
and its exact replay is contextual; it grants neither cross-protocol/cleanup permission nor
candidate affinity. [Encoding tests](src/adapters/responses_dialect_tests.rs)
cover the full Codex V2 declaration shape, complete SSE lifecycle, buffered JSON, peer
Replay, producer-specific conversions and negative cases. [Stored choices](../domain/src/routing/stored.rs)
persist the standard dialect across restart; old missing choices are never upgraded.
These deterministic checks do not establish real model child-task execution or scoring.

Request history and response rendering share the
[phase representation rule](src/adapters/mod.rs): `final_answer` maps to the ordinary
assistant channel on Chat and Messages; other named phases require Responses.
Native Responses keeps the original phases. The
[history projection cases](src/adapters/tests/message_phase.rs) cover this boundary.

Messages thinking computation is projected in
[request/native.rs](src/adapters/request/native.rs); request-local `thinking.display`
is resolved by [ingress.rs](src/adapters/ingress.rs) before Replay externalization.
[Native response projection](src/adapters/response/native_passthrough.rs) preserves
signatures and usage while enforcing omitted text. Cross-protocol Messages
renderers omit foreign reasoning without inventing signatures. The
[production protocol matrix](../../tools/e2e-harness/tests/p0_gateway_protocol/production_matrix.rs)
covers the listener boundary, including tool continuation.

Authenticated request intake uses the same request-owned [Replay backing](src/replay.rs)
before and after alias selection. The [model locator](src/dispatch/selector.rs)
retains only bounded lexical state and the alias; canonical JSON/protocol validation
still runs before Provider admission. [Real listener regressions](../../tools/e2e-harness/tests/p0_gateway_replay/ingress.rs)
cover large model-last bodies across all ingress protocols and partial-owner cleanup.

Responses-to-Chat tool projection retains a namespace description as a labeled
prefix on each child description. The existing reversible names continue to bind
declarations, forced choices, historical calls and returned tool identities.
Replay-backed descriptions remain compact during candidate sizing; sequential
delivery expands them once per child and charges the full repeated wire length.
[Listener regressions](../../tools/e2e-harness/tests/p0_gateway_protocol/responses_chat_tools.rs)
cover described namespaces, tool continuation and unsupported-tool fallback.

Native Responses, Chat Completions and Messages retain ordinary extension fields
on recognized tool declarations and tool-call/result history. Their typed view
marks unknown semantics native-only, so prefix cleanup and cross-protocol
conversion cannot drop them. Provider feature metadata does not veto native
delivery. Tool-kind, execution-carrier and gateway-authority checks remain at
their owning boundaries. [Adapter cases](src/adapters/tests/native_tool_extensions.rs)
cover all three protocols, model changes and capability metadata.
Unknown `additional_tools` envelope controls remain on their native item;
endpoints requiring a top-level lift are excluded when it would discard them.

The typed Responses search adapter reads and renders `find_in_page`, including
completed actions without a URL. It reads the released `find` spelling for
compatibility. Native replay retains the incoming action and fields.
Unknown search actions, additional history fields and unfinished search states
retain their native item with unmodeled history. Ordinary `web_search` controls
also remain intact and visible to network authorization. The upstream validates
these native payloads; semantic comparison, prefix cleanup and cross-protocol
conversion require modeled data. The [adapter regressions](src/adapters/tests/native_search.rs)
and [listener cases](../../tools/e2e-harness/tests/p0_gateway_runtime/responses_options.rs)
cover native delivery and upstream errors.

For client-executed Responses tool discovery the gateway forwards the declaration,
call ID, object arguments and discovered tools in their original positions.
A complete result can continue the same routing turn. Native endpoints are
selected from the model binding's configured targets. When a Chat or Messages
conversion cannot represent discovery or another Responses-only field, its
candidate receipt identifies the field. A route exhausted by these exclusions
returns `400 CLIENT_PROTOCOL_UNREPRESENTABLE` with the first known field and
upstream protocol in `detail`. [Discovery round-trip tests](src/adapters/tests/client_tool_search.rs).

Same-protocol Responses forwarding preserves provider tool names and namespaces
even when they disagree across snapshots of the same call. The call ID and
native carrier (function, custom or provider-run web search) must remain stable.
Conflicting metadata makes completion unknown; canonical capture remains strict
and the affected history stays partial. The projector neither buffers the whole
response nor replaces an already delivered instruction with the final snapshot.
This keeps delivery available without claiming the upstream semantics are valid.
The [native tool conflict scenario](../../tools/e2e-harness/tests/p0_gateway_runtime/native_tool_conflict.rs)
checks unmodified delivery, partial history and recovery of later complete work.
Cross-protocol conversion and Messages/Chat identity checks retain their existing
rules. A client that cannot consume a contradictory native stream may still fail.
Native Chat argument deltas retain empty, null or absent tool IDs on the wire.
The bound index supplies identity for validation only; repeating the full ID in
each delta would make Chat clients concatenate it. The [Chat delta regression](src/adapters/response/chat_tool_delta_tests.rs)
checks client-side accumulation against canonical capture and tool-result replay.

[Historical request projection](src/adapters/request/history.rs) separates completed
Responses commentary replay to Chat from the live response renderer's phase rules.
The adapter returns candidate-local phase loss; actual materialization and rejected
candidate diagnostics use the closed `request_projection` event without rewriting
native history or assessment facts. The [mixed-protocol return scenario](../../tools/e2e-harness/tests/p0_gateway_runtime/decision_branches/responses_chat_history.rs)
checks that a later Regular Chat execution remains possible after Primary Responses
commentary, tools and a final answer.

Response-side [moderation notifications](src/adapters/response/responses_sideband.rs)
are validated separately from model output. The known `response.metadata` moderation
shape keeps its exact native wire and does not add canonical content or change a
terminal, refusal or error. Unknown variants, including safety-control siblings,
remain unsupported; [stream regressions](src/adapters/response/moderation_metadata_tests.rs)
cover fragmentation, lifecycle placement, tool completion and negative controls.

Responses reasoning history is admitted by
[the ingress shape owner](src/adapters/responses_options.rs) before Replay
externalization. Known summary/content text and encrypted state keep their declared
protocol mappings and actual-projection WARN accounting. Unknown item/part fields
or plaintext variants remain intact for native forwarding, exclude cross-protocol
candidates and cannot authorize provider-prefix affinity or cleanup. The
[reasoning-extension regressions](src/adapters/tests/reasoning_extensions.rs)
check inline/Replay equivalence and known signed/redacted/encrypted controls.

## Native session correlation

The `native_routing_evidence` debug event records the bounded inbound adapter
header's presence, a local HMAC token, the actual V2 consumer verdict and applied
history hints. The projection verdict comes from the actual input consumer and
distinguishes applied/rejected message windows from correlation-only hints.
An accepted envelope does not by itself prove that its window was adopted.
It retains no raw headers, native IDs or credentials. A present header without
a consumer verdict does not prove that the adapter was accepted.
The event shares the model request token with execution diagnostics; internal
headers remain removed upstream. Disabled or saturated diagnostics cannot change
routing or capture. See the [identity diagnostic boundary](src/context_hold/identity/diagnostic.rs).

[context_hold/identity.rs](src/context_hold/identity.rs) resolves native identity
before request content is externalized. Routing purpose and validated lineage
select history branches; observations retain the native physical identity.
Verified Worker tasks take precedence. Ordinary clients supply these native fields:

| Client | Accepted native identity |
| --- | --- |
| Claude Code | Coherent `X-Claude-Code-Session-Id` / Messages JSON session inside `metadata.user_id`; optional actual `X-Claude-Code-Agent-Id` separates native agents |
| Codex | `thread-id` / `session-id`, with matching Responses `client_metadata` dimensions |
| Qoder | `session-id`, retaining its existing generic session namespace |
| Pi | pi-ai session headers scoped by `pi (...)` User-Agent |
| DeepSeek Harness | `x-deepseek-harness-session-id`; pi-ai session headers scoped by `deepseek-harness/<version>` User-Agent |
| OpenCode | `x-opencode-session-id`, including custom providers and all three supported ingress protocols |

OpenCode's [released request producer](https://github.com/anomalyco/opencode/blob/733b2c627e5aec39cb33cc22373bdce33053ef2c/packages/opencode/src/session/llm/request.ts)
sends the actual session in `x-opencode-session-id`. Its
[current cache affinity](https://github.com/anomalyco/opencode/blob/d21b0790a6c146815f28fea604e41e922f009590/packages/core/src/session/affinity.ts)
can share a parent or fork source, so `x-opencode-session`, `x-session-affinity`
and `X-Session-Id` are not OpenCode identity aliases and need not match that ID.
Parent, project and request headers also do not identify the current session.
This input support does not add OpenCode managed configuration or Worker launch.

For pi-ai, Responses sends its native `sessionId` as `x-client-request-id` and
optionally `session_id`; OpenRouter compatibility uses `x-session-id`. Messages
can send `x-session-affinity` or `x-session-id` when native affinity is enabled.
See the pinned [Responses transport](https://github.com/earendil-works/pi/blob/e6b9a6af5d45fd191f8e90b56176a0c41aab3199/packages/ai/src/api/openai-responses.ts)
and [DSH adapter](https://github.com/deepseek-ai/deepseek-harness/blob/d743267388641bc76f17c45ce8b4c231aed1d32c/packages/llm/llm-pi-ai/src/adapter.ts).
Branding limits interpretation of these fields; it is not authentication.
Generic request IDs, prompt cache keys and other clients' affinity headers cannot
establish a native session. A client that sends no native identity, including
DSH's current standard pi-ai Messages configuration or disabled pi-ai caching,
retains the existing conservative first-user inference or request scope.

Recognized IDs must be nonempty, at most 128 bytes, and free of control characters.
Duplicates, invalid values, conflicting dimensions or competing vendor families
stay request-scoped. Coherent generic Codex dimensions retain their historical
namespace, including Pi's Codex transport. Claude header and metadata share the
existing Claude namespace. Session storage uses the producer's scoped HMAC;
raw IDs are not persisted and existing observations are not rewritten.
Chat user messages may also carry a client `message_id` annotation: a nonempty,
ASCII graphic string of at most 128 bytes. The adapter retains it in the native
payload and excludes it from normalized history. It supplies no session identity
or model-state authority. Opaque values, other roles and unknown semantic fields
retain the conservative history boundary.

[Claude identity](src/context_hold/identity/claude.rs) retains the released session
namespace, requires header/metadata agreement and rejects duplicate metadata
session claims. Its actual agent ID is a separate scope dimension; missing agent
identity is never replaced with an invented main or child.
[p0_gateway_native_sessions.rs](../../tools/e2e-harness/tests/p0_gateway_native_sessions.rs)
covers the real listener and observation boundary across Responses and Messages,
plus OpenCode's native identity across Chat Completions and shared cache affinity.

[decision_history.rs](src/core_runtime/decision_history.rs) derives optional capture
scope from authorization independently of ContextHold. One native session can have
multiple concurrent executions. [Branch resolution](src/agent_turn_history/store/branches.rs)
combines the typed request prefix with captured accepted response boundaries;
identical text, native request IDs and completion order do not establish parentage.
The response comparison ignores zero-byte text placeholders added to a tool-only
response by a native client, after checking any Replay reference. Whitespace and
other actual content remain significant; original requests and capture are preserved.
Semantic JSON uses one [canonical Replay producer](src/replay.rs). Only an exact
registered range with that provenance can prove canonical tool-output equivalence;
raw argument strings retained under memory pressure remain forwardable. Branch
lookup can bind such an old prefix by distinct raw-byte evidence, with contextual
association and no provider affinity, so later normal tool stages still recover.
The [JSON boundary regressions](src/agent_turn_history/boundary/json_reference_tests.rs)
and [capacity recovery cases](src/agent_turn_history/boundary/json_reference_budget_tests.rs)
cover both protocol decoding and the actual shared allocation refusal.
The `e2e-test-control` feature enables the JSON map-order feature used by the
shipped daemon through ACP, including separately built listener processes.
Outer test-runner flags alone do not establish a child executable's feature graph;
the prepared SUT recipe binds its manifest and source revision. Default-feature
library checks separately cover the standalone Gateway's JSON representation.
Bounded Responses reasoning summaries and encrypted content are compared with
the actual accepted reasoning events, including empty-summary placeholders.
The [boundary owner](src/agent_turn_history/boundary.rs) also computes one bounded
plaintext function-encoding proof from the already measured tool digests. It permits
missing versus explicit-empty encoding only as contextual association, binding the
whole ordered reasoning/text/tool boundary and canonical arguments. Original full and
visible digests stay unchanged; opaque state, changed content and ambiguous concurrent
predecessors do not gain an edge. [Encoding boundary cases](src/agent_turn_history/boundary/function_encoding_compat_tests.rs)
cover both directions and production Replay; the listener tool-stage case checks two
actual members followed by a new input's assessment. No request or execution fact is rewritten.
Encrypted content is compared only by its exact bounded digest after Replay
integrity verification. It is never decrypted or projected into assessment;
equality provides contextual continuity without provider affinity. Changed or
uncaptured ciphertext, changed summaries and unsupported native fields lose the
edge. [Encrypted continuation cases](src/agent_turn_history/boundary/encrypted_tests.rs)
include a failed tool result followed by recovery in the same execution stage.
Known native maintenance calls retain
their receipts and costs but carry an explicit optional auxiliary marker so the
timeline does not manufacture pending user turns. Older unmarked facts remain
visible under their original conservative interpretation.
Each admission owns a unique ticket and frozen assessment snapshot. ContextHold
commits are branch-scoped; optional cache misses cannot discard execution capture.
Transient history-metadata contention waits for the in-memory checkpoint/admission
transition rather than dropping that request's assessment. No request, external
call or streaming lifetime holds the mutex. Incoming projection and transcript
measurement run outside it. [Idle maintenance](src/agent_turn_history/store/maintenance.rs)
visits at most 32 indexed entries plus the current scope's 32 heads; current-scope
TTL remains exact and protects pending requests and pinned snapshots. The
[contention and expiry regressions](src/agent_turn_history/admission_contention_tests.rs)
cover both admission entrances, unrelated growth and eventual reclamation.
Freezing request membership does not prove that the stage ended. The store keeps
capture coverage, actual provider outcomes and stage-closure proof independently.
A known successful tool response can leave its stage open; an unknown provider
outcome cannot be repaired by a later activation or final answer. A proven new
activation or terminal can close a known stage, while association loss leaves
evaluation partial. A later independently complete stage recovers normally.
[Opening evidence](src/agent_turn_history/store/opening.rs)
compares the old request and actual current input separately. Reused branches
also require an appended current input to prove a new activation; a changed native
identifier alone leaves an exact tool continuation in its existing stage. Conversely,
a repeated identifier cannot suppress a witnessed new current input. Explicit
continuation metadata makes that input unavailable before boundary selection. Missing response
completion does not prove a rewritten request. New-message evidence cannot reuse
the old execution or repair its partial score; missing comparison remains unknown.
[Closure regressions](src/agent_turn_history/stage_closure_tests.rs) check both
directions and preserve previously frozen snapshots.
Request JSON observation uses the same Replay-aware canonical serialization as
comparison, with bounded chunks and integrity checks instead of retaining internal
locators. [Observation regressions](src/observation/content/request_json_replay_tests.rs)
cover nested strings, tool JSON, literal-marker isolation and missing backing.
Content-part owners compute message/content identities once and pass them to their
chunks; the capture lifetime owns its fixed fork identity. Digest algorithms,
transcript ordering and body-integrity algorithms remain unchanged. The matched private content port
is v3; semantic response segments preserve status/annotations and conflicting final
versions without keeping every protocol delta. Queue pressure never falls back to
synchronous full-history traversal; an admitted part finishes before optional capture
aborts. First-seen context and current-input anchors do not become scoring authority.
An exact carried request prefix may keep its original archive input identity across
an independent routing stage when the input position and retained source agree
uniquely. This does not reuse the old decision or assert an accepted response edge.
The reader still checks capture completeness, authorization, deletion and expiry;
missing source content stays partial. [Source regressions](src/agent_turn_history/input_anchor_tests.rs)
and the [real-process reader/reopen case](../daemon/tests/support/observation_native_retry_product.py)
keep archive identity independent of execution identity.

Chat reasoning and visible text are independent replay fields. The accepted boundary
can compare one exact reasoning block separately from the existing ordered visible
text/tool proof, retaining contextual association without provider-state affinity.
Hermes observed batches also retain a source-uncertain latest-wire-input excerpt;
explicit continuations and invalid native input declarations do not select an ancestor.
The [long Chat listener](../../tools/e2e-harness/tests/p0_gateway_runtime/hermes_long_chat.rs)
and shared daemon source regression cover spill, tool continuation, scoring and retained input references.
Response ciphertext remains excluded from retained observation content.
The response tracker retains accepted lifecycle evidence separately from that
presentation policy. Converted responses use the protocol renderer's omission
rules: upstream-only content cannot become an accepted client boundary, while
deferred events are bound to the later accepted wire unit. Buffered conversion rejects a failure that would discard previously
decoded content; it cannot certify that content as delivered.
Native passthrough keeps the evidence of its actual accepted bytes.
An admitted request keeps its capture ticket if publishing its frozen decision
temporarily lacks history resources. The [request guard](src/core_runtime/decision_history/deferred_decision.rs)
retries that publication once after downstream delivery, under the same store
budget and ticket checks. This loses optional provider affinity while the result
is pending. A final capacity failure leaves a gap; it cannot turn already delivered
output into a model error. Initial capture admission remains bounded and may fail
independently, so this does not promise lossless capture under every resource fault.
Same-scope actual completed stages remain contextual candidates with disclosed
association uncertainty when no unique predecessor is established. Unknown association
never grants provider-prefix affinity. Unsupported response shapes may lose an exact
edge while retaining capture and evaluation. Matching complete text is represented by explicit
`hiroute.semantic-terminal/v1` metadata (`text_source=accepted_segments`, with no
`event.text`), never an empty canonical final answer. Full transport acceptance and
the actual Attempt remain required; semantic segments do not require a single
transport frame ID.

The store retains a 500 MB total budget and a one-hour idle lifetime, with 32 live
requests/heads per scope. Each scope retains up to 5,000,000 bytes of scoring
history across branches. Idle completed history is retired before optional active
capture is clipped. The shared budget also charges continuation state and pinned
snapshots, including snapshots whose live history has been retired. A full budget or optional capture fault records a recoverable gap and
cannot replace delivered model output. Scope-hash gap stripes are fixed at 256;
collisions disclose extra uncertainty rather than false complete capture. Authorization,
Replay integrity, provider failures and source cancellation retain their own behavior.
Core preserves request cancellation as a typed transport result even before an
upstream attempt starts. Product observation records that request as cancelled and
its admitted stage as interrupted; complete request capture can remain complete.
Ordinary preparation failures remain failed. Neither a final cancelled token nor
error text replaces the actual termination cause, and late cancellation cannot
rewrite completed delivery.
The [ingress coverage map](src/model_ir/native_history.rs), shared by all three
protocols, to keep conversion eligibility separate from execution association.
An unmodeled prior item binds its complete native content into the original
request prefix. Later fully modeled accepted text/tool output can continue its
actual stage with contextual association; unknown replayed output cannot.
Position metadata is ephemeral and cannot authorize provider affinity or cleanup.
The [cross-protocol coverage cases](src/agent_turn_history/boundary/coverage_tests.rs)
and [retained-peer stages](src/core_runtime/decision_history/retained_peer_tests.rs)
exercise fresh recovery without removing old input.
Codex also appends a `function_call_output` named `agent.goal_objective` without
`call_id` as additional context. [Ingress](src/adapters/responses_ingress.rs)
preserves that exact form as unmodeled native context; it adds no ToolResult or
user intent. Native Responses replay retains the original item, while Chat and
Messages candidates are excluded without an equivalent mapping. Ordinary tool
results retain strict call identity. Ingress marks fully recognized goal context
for the [tool-result suffix matcher](src/agent_turn_history/tool_continuation.rs),
which can skip it before or after genuine results when finding a unique delivered
tool predecessor. The real call/result set, arguments, request prefix, Plan and
native turn still establish the handoff. Extra context fields and unfinished
context stay outside that exception. [Handoff cases](src/agent_turn_history/goal_context_tests.rs),
[adapter cases](src/adapters/tests/goal_context.rs)
and [listener cases](../../tools/e2e-harness/tests/p0_gateway_runtime/codex_goal_context.rs)
cover goal continuation, large Replay-backed text and protocol fallback.

Native Codex peer `agent_message` items use the
[Responses ingress](src/adapters/responses_ingress.rs) native-only path: same-protocol
forwarding preserves author/recipient, text and ciphertext. Cross-protocol conversion
and provider-prefix affinity remain unavailable. The
[Codex current-input codec](src/core_runtime/native_routing_view/codex.rs) selects
the latest plaintext peer batch at its canonical event position, including when no
wire User exists, without changing original roles or history. A later User event
supersedes old peer context. Classification and capture disclose source uncertainty;
mixed plaintext/ciphertext stays opaque and cannot recover encrypted intent from
a wrapper or ancestor User. The
[native protocol regressions](src/adapters/tests/native_responses.rs) cover forwarding
without fabricating a user role for peer content.
[Codex metadata admission](src/context_hold/routing/codex.rs) checks coherent native
channels before purpose, accepts memory without thread/turn IDs, and detaches only
known memory/prewarm/compaction calls. Unknown kinds remain observed. Positive
session/thread contradictions discard association; malformed optional enrichment
alone does not erase independently valid identity. Parent/fork references remain
separate from the current thread's scope.
[Claude native routing](src/context_hold/routing/claude.rs) recognizes only its
supported `auxiliary` and `compaction` request classes before optional identity and
prompt enrichment. Unknown classes stay observed and routable. A prompt ID enables
a routing activation without proving human origin, a clean input instance or prior
task completion; the complete native User batch remains visible with uncertainty.
The observed Claude Code 2.1.287 runtime sends messages queued during an active
tool call as native System context with the same prompt ID. Those bytes still
reach the upstream, but the observed-User classifier and assessment context can
miss their intent. This is a current producer capability limit: no English
wrapper is extracted or promoted into a new User. A later actual User activation
in that same live session restores classification, capture and exact-target
evaluation. Other Claude versions need their own producer evidence.
[Native routing admission](src/context_hold/routing.rs) separates usable input from
source proof. Known auxiliary purposes remain detached. Missing or unsupported
metadata instead uses an observed-input lane, with
`unverified_request_user_origin` in both current classifier input and captured
history. Complete accepted output stays eligible for cross-turn evaluation. This
covers Claude main/subagent/workflow, Hermes, Qoder and cold compressed Codex;
unknown provenance cannot permanently pin an Agent to Primary. Qoder's shared
main/child identity remains an accepted association limit. Hermes compression roots
still require complete native lineage and fresh current-state evidence.
That lineage is validated independently of the optional routing-context envelope.
A missing, malformed or unsupported envelope preserves an independently valid
compression root while leaving task/input origin unverified; it cannot move the
captured request to a different scope merely because the adapter recovers.
Conflicting native identities, invalid lineage and known auxiliary purposes keep
their existing isolation. The [Hermes listener cases](../../tools/e2e-harness/tests/p0_gateway_runtime/hermes_identity.rs)
verify exact assessment membership across context failure and recovery.
The [continuity guard](src/context_hold/continuity.rs) retains saved native tasks for
known continuations without granting provider/KV affinity. A known summary with no
captured original input uses the temporary unavailable-input route; subsequent real
new A and B must restore classification, capture and evaluation in the same session.
Gateway restart never imports claimed prior client execution as captured history.
Partial old stages remain partial; a fully captured independent new input can start
a complete stage even on the same model. Retries cannot repair missing execution.
The [current input view](src/core_runtime/native_routing_view.rs) uses a validated
final-wire v2 event window, or the complete latest observed User envelope. It keeps
all original message roles and content. Legacy DSH v1 proofs can select their last
validated input batch without demoting other Users; Hermes clean-text v1 hints are
non-authoritative and cannot reposition input. Source, association and capture
uncertainty are disclosed separately using existing decision content markers.
Known summary input is never recorded as an executed original user task. Its actual
accepted output can still be captured with unavailable-input evidence. New real A/B
must restore ordinary classification, history and evaluation after compaction,
optional faults or Gateway restart. Logical task completion is separate from
response delivery. These boundaries preserve availability without claiming scoring
accuracy for ambiguous callbacks or Qoder's shared main/child identity.
[Native listener cases](../../tools/e2e-harness/tests/p0_gateway_runtime/native_history.rs)
cover these boundaries; the managed producer hooks live in `assets/agents/`.
[history_bypass.rs](../../tools/e2e-harness/tests/p0_gateway_runtime/history_bypass.rs)
covers same-identity overlap across the supported native identity families, main
tool continuation, capacity exhaustion and observation faults through the listener.

## Decision operation

[core_runtime/classification.rs](src/core_runtime/classification.rs) owns the
local, built-in System One and custom REST classifier operation. Its clock starts before history
preparation in `core_runtime.rs`; preparation, Secret resolution, DNS, connection,
write and read share the bounded operation. The earlier source deadline and
source cancellation remain authoritative. A classifier failure can use the
published failure policy only while the source request remains active: heuristic rules for smart saving, or the configured default for custom branches.

[classification/protocol.rs](src/core_runtime/classification/protocol.rs)
serializes the five-field Decision API request from Replay-backed current input
and sealed execution history. It validates the returned branch against the
publication's allowed set and handles an optional prior-segment assessment
separately. It does not choose model candidates.

`TargetResolver` in
[runtime/driver/materialization.rs](src/runtime/driver/materialization.rs)
owns only DNS and the optional controlled dial mapping. `ProductionProvider`
captures it at construction; the classifier creates its own resolver at the same
point where it previously created a full business-model provider. The resolver
uses the caller's `ExecutionScope`, keeps the existing error categories, and
does not read credentials or runtime-state stores. E2E configuration remains
captured at construction, not reloaded on each resolution.

[core_runtime/credentials.rs](src/core_runtime/credentials.rs) binds current managed Native
Key IDs/order once at request admission. The control authority verifies the saved source,
model and target; exact attempt leases still enforce current generation and revocation.
Only the request-owned attempt view changes, leaving shared publication content immutable.
[publication/lease_target.rs](src/publication/lease_target.rs) derives the same selected
protocol target for admission and materialization; neither caller may substitute a destination.

[planner.rs](src/planner.rs) validates the selected category and chooses eligible
groups/candidates under the frozen policy. Availability relay may move execution
from regular to primary within that category. History and assessment retain the
selection and actual execution separately; neither is inferred from model names.

## Extension ownership

The existing [official Jev service](../../decision-extensions/extensions/jev-decider/README.md#code-and-responsibility-map)
separates deterministic request/answer logic from its Python HTTP lifecycle.
General inference, purpose policy, provider transport and execution authorization
have different owners: a model/tool selection purpose defines its question and
allowed IDs; a provider handles its wire protocol and credentials; only the
calling product authorizes actual execution. The current smart-saving policy is
not a universal inference or tool-routing contract.

The current compiler freezes category IDs and conditions, the default category,
regular/primary candidates, and effective degree and competence standards. The
[System One codec](src/core_runtime/classification/system_one.rs) owns the built-in
Choice/Score questions; it shares transport with the custom REST codec.
[Group policy](src/core_runtime/classification/group_policy.rs) decides each new
user turn from the current degree probability and a fresh, applicable preceding-stage
assessment. It keeps no persistent upgrade cursor. Tool continuations inherit the
same-turn decision while its history and authority remain valid. The existing
history store owns stage identity; there is no second session or execution loop. See the shared
[decision map](../../docs/code-map/decision-foundation.md) for service persistence,
provider references, observation and the future tool-selection boundary.

## Standalone configuration sources

Build this entry with `cargo build --locked -p hiroute-gateway --bin hirouted`.
The Gateway package and the product daemon both produce a binary named
`hirouted`, so identify the package when preparing a deployment. This entry
accepts `--role gateway` and defaults to `--listen 127.0.0.1:8317`.
[main.rs](src/main.rs) selects one configuration source before starting the
listener and prints `gateway configuration source: files`, `fixture` or
`control-plane` to stderr.

| Arguments | Source and startup behavior |
| --- | --- |
| No source arguments | Files. Open the default `hiroute-gateway-lkg.json` in the working directory through the existing publication installer. A missing LKG retains the existing unavailable-publication behavior. |
| `--lkg PATH` | Files. Use the explicit LKG path. |
| `--publication PATH`, optionally with `--credentials PATH` and `--lkg PATH` | Files. Apply the sealed publication through the existing installer and use the selected LKG. Credentials retain their existing exact-key authority. |
| `--credentials PATH` without `--publication` | Files. Use the selected/default LKG and the explicit credential authority. |
| `--planner PATH` with file-mode arguments | Files. Retain the retired sidecar's startup rejection through `FilePlannerInputAuthority::open`, including when the file exists. Executable Planner facts come from the sealed publication. |
| `--fixture PATH`, optionally with `--lkg PATH` | Fixture. The existing Oracle fixture selects its own inputs and ignores the LKG argument. `--publication`, `--credentials` and `--planner` conflict with `--fixture`. |
| Complete `--redis-url` / ACL / password-file / CA / prefix group with `--control-plane` | Attach the bounded asynchronous Redis transport. Local remains the default. See the [transport contract](../../docs/gateway-redis.md). |
| `--wal-directory ABSOLUTE_PATH` with `--control-plane` | Persist only Tier 1 execution/timeline records in a private exclusive directory. This does not cache configuration; file/fixture modes reject this argument. |
| `--control-plane https://HOST[:PORT]` | Control plane. Use the remote assembly boundary. The implicit default LKG does not select or load a file source. |
| `--control-plane` combined with `--fixture`, `--publication`, `--credentials`, `--planner` or explicit `--lkg` | Reject the conflicting arguments before assembly or listener startup. An explicit `--lkg hiroute-gateway-lkg.json` also conflicts. |

`--control-plane` accepts an HTTPS gRPC origin. A root trailing slash and an
explicit port, including `443`, are accepted. User information, a non-root path,
a query and a fragment are rejected before listener startup.

```sh
hirouted --role gateway --listen 127.0.0.1:18317 \
  --publication "$PUBLICATION_FILE" --credentials "$CREDENTIALS_FILE" \
  --lkg "$LKG_FILE"

hirouted --role gateway --listen 127.0.0.1:18317 \
  --control-plane https://hiroute-control.hiroute.svc:8443 \
  --wal-directory /var/lib/hiroute/wal \
  --control-plane-ca-file /var/run/hiroute/control/ca.pem \
  --control-plane-token-file /var/run/hiroute/control/token \
  --pod-namespace "$POD_NAMESPACE" --service-account "$SERVICE_ACCOUNT" \
  --pod-name "$POD_NAME" --pod-uid "$POD_UID"
```

Mount the exclusive retained WAL at the canonical path passed to `--wal-directory`.
Mount the projected **directory** at `/var/run/hiroute/control` (omit `subPath`).
Project the public CA bundle as `ca.pem` and a short-lived ServiceAccount token with
audience `hiroute-control-v1` as `token`. Populate the four identity arguments
from the Pod fields `metadata.namespace`, `spec.serviceAccountName`,
`metadata.name` and `metadata.uid`. Use the management Service DNS name in its
certificate SAN. The client syncs at startup, then every 5 seconds by default.
Use `--sync-interval-ms` to change the delay and `--sync-workspace` to select a
workspace (default `personal/default`). Supplying only the origin preserves the
cold, unconfigured remote listener. For example, the following Pod spec fragment
projects both credentials at the paths used above.

```yaml
volumes:
  - name: control-identity
    projected:
      sources:
        - secret:
            name: hiroute-control-trust
            items:
              - key: ca.pem
                path: ca.pem
        - serviceAccountToken:
            audience: hiroute-control-v1
            expirationSeconds: 3600
            path: token
containers:
  - name: gateway
    volumeMounts:
      - name: control-identity
        mountPath: /var/run/hiroute/control
        readOnly: true
```

Every call reopens both projected paths. Token rotation takes effect on the
next call over the shared HTTP/2 connection. Changing any byte in the CA bundle
retires that connection and requires a new TLS handshake. During root rotation,
publish both roots first, switch the server leaf and verify a fresh connection,
then remove the retired root.

The remote adapter starts with an empty in-memory `BundleInstaller`.
`GET /_hiroute/ready` returns HTTP 503 with `status=not_ready` until a complete,
valid bundle has been installed. Every process creates a fresh `process_epoch`.
Configuration, credentials and HMAC keys stay in memory. File mode continues to
own its durable LKG through `GatewayPublicationInstaller`.

[`BundleInstaller`](src/server/remote/bundle.rs) consumes the shared
[`SyncConfigResponse`](../control-protocol/README.md). It verifies the manifest
and component hashes, existing publication schema, complete price generation,
native binding membership, exact credentials, SharedDecision source lineage and
HMAC material. Worker Delegation is disabled. A rejected V2 leaves the valid V1
root active. `confirmed_version()` changes only after the atomic root switch.
The next authenticated request reports the installed version and any bounded
rejection. Deletion pages are processed in order. A reset clears the local
mirrors before the client acknowledges its watermark. While shared session state
is unaligned, new model requests use request-local history. This Gateway clears
the three session caches conservatively and waits for requests using them to
drain before ACK. Configuration polling continues during that wait.

The WAL reporter and configuration client share the same [`ManagementChannel`](src/server/remote/channel.rs).
Each RPC calls `prepare` to read the projected CA and token. A token rotation
reuses the live connection. A CA change retires it before the next RPC.

`GatewayLauncher::from_control_plane` accepts injected `ProductionPorts` from
`BundleInstaller::production_ports()`. `RuntimePublicationFeed::pin()` captures
one immutable generation before body reads. That request carries its matching
network, credentials, price index and HMAC through authorization, classification
and every model attempt. Prices use the shared
[request-price adapter](src/observation/pricing/snapshot.rs), also re-exported by
the daemon. Renewal changes only the manifest lifetime. Credential and HMAC
expiry remain fixed, and monotonic deadlines prevent clock rollback from
extending them. Lower same-epoch versions and mismatched recovery transitions
are rejected.

Every first send, retry and fallback checks its pinned snapshot and credential
again at the core request-head write boundary, after budget preparation and
connection waits. The guard performs memory-only checks. A blocked write retains
a clear upstream fence and zero semantic upstream calls. An already sent stream
continues through expiry and retains its original generation's pricing.
Key-budget intent uses a separate `RequestSendCommit` after connecting, followed
by another pure guard check. A denied send reconciles its reservation as Unsent
and leaves supplier AttemptStarted, usage and price records absent.

The explicit `e2e-test-control` build can attach the existing sealed nonce
endpoint to remote mode. Its enterprise command carries the same Protobuf
response as base64 and offers a controlled bundle clock for expiry scenarios.
It installs through the memory path and emits only bounded version metadata.
The [synthetic producer](examples/enterprise_memory_fixture.rs) supports real
Gateway process acceptance. The [sync process scenario](tests/sync_config_process.rs)
exercises connection reuse and rotation against a controlled management peer.
The integrated management process supplies TokenReview and PG-backed renewal.

### 独立 Gateway 配置来源

使用 `cargo build --locked -p hiroute-gateway --bin hirouted` 构建此入口。
Gateway 包与产品 daemon 都生成名为 `hirouted` 的二进制，部署时须核对构建包。
此入口接受 `--role gateway`，监听默认值为 `127.0.0.1:8317`。
`main.rs` 在监听前选定配置来源，并向 stderr 输出
`gateway configuration source: files`、`fixture` 或 `control-plane`。

| 参数组合 | 配置来源与启动行为 |
| --- | --- |
| 省略来源参数 | 文件源。现有发布安装器打开工作目录内默认的 `hiroute-gateway-lkg.json`，缺少 LKG 时沿用发布不可用语义。 |
| `--lkg PATH` | 文件源，使用显式指定的 LKG。 |
| `--publication PATH`，可带 `--credentials PATH` 和 `--lkg PATH` | 文件源。现有安装器应用密封发布并使用选定的 LKG，凭据沿用现有精确键授权。 |
| 单独使用 `--credentials PATH` | 文件源，组合选定或默认 LKG 与显式凭据授权。 |
| `--planner PATH` 与文件源参数组合 | 文件源。保留 `FilePlannerInputAuthority::open` 对已退役 sidecar 的启动拒绝，包括文件存在时。可执行 Planner 事实来自密封发布。 |
| `--fixture PATH`，可带 `--lkg PATH` | Fixture 源，沿用 Oracle fixture 输入并忽略 LKG 参数。`--publication`、`--credentials`、`--planner` 与 `--fixture` 冲突。 |
| 完整 `--redis-url` / ACL 用户 / 密码文件 / CA / 前缀参数组与 `--control-plane` | 装配有界异步 Redis 连接，默认仍使用 Local。详见[连接约定](../../docs/gateway-redis.md)。 |
| `--wal-directory ABSOLUTE_PATH` 与 `--control-plane` | 在私有独占目录持久化 Tier 1 执行和时间线事实，不缓存配置；文件和 fixture 模式拒绝该参数。 |
| `--control-plane https://HOST[:PORT]` | 控制面源，走远程装配边界。隐式默认 LKG 不参与来源选择或文件加载。 |
| `--control-plane` 与 `--fixture`、`--publication`、`--credentials`、`--planner` 或显式 `--lkg` 组合 | 在装配和监听前报参数冲突。显式传入 `--lkg hiroute-gateway-lkg.json` 同样冲突。 |

`--control-plane` 接受 HTTPS gRPC origin，允许末尾根路径 `/` 和显式端口，
包括 `443`。用户信息、非根路径、query 和 fragment 在监听前被拒绝。
上例中的 `--wal-directory` 是独占持久卷的规范绝对路径。管理 Service 的 DNS 名须包含在证书 SAN 内。将公开 CA 信任束（`ca.pem`）
和 audience 为 `hiroute-control-v1` 的短期 ServiceAccount Token（`token`）投射到
`/var/run/hiroute/control`，挂载整个目录，省略 `subPath`。通过 Downward API
从 `metadata.namespace`、`spec.serviceAccountName`、`metadata.name` 和 `metadata.uid`
提供对应参数。上面的 Pod 配置片段展示了信任束和 Token 的整卷挂载方式。启动时立即同步，随后默认每 5 秒同步一次。`--sync-interval-ms` 可调整间隔，
`--sync-workspace` 可选择 workspace，默认为 `personal/default`。仅提供 origin 会保留冷启动监听行为。

每次 RPC 都重新打开 CA 与 Token 路径。Token 轮换后，下次请求在共用 HTTP/2 连接上使用新 Token。
整份 CA 信任束内容变化即淘汰连接并重新握手。换根时先发布双根，再更换服务端叶证书并验证新握手，
最后移除旧根。

远程适配器从空的内存 `BundleInstaller` 启动。取得完整有效快照前，
`GET /_hiroute/ready` 返回 HTTP 503，`status=not_ready`。
每次进程启动都产生新的 `process_epoch`。配置、凭据与 HMAC 密钥仅保存在内存，
文件模式继续由 `GatewayPublicationInstaller` 管理持久 LKG。

`server/remote/bundle.rs` 直接消费共享 `SyncConfigResponse`，校验清单及各组件摘要、
既有 publication 格式、完整价格代次、原生路由成员、精确凭据、SharedDecision 来源 lineage
和 HMAC 材料。Worker Delegation 关闭。损坏 V2 保留仍有效的 V1，
`confirmed_version()` 只在原子切换完成后更新。认证传输负责删除/重置回调，并在实际清理后
确认删除游标。后续请求回报已安装版本和有界拒绝原因。游标过旧时，先清除本地镜像再确认重置水位。对齐期间，新模型请求使用请求本地历史。此实现会等待使用既有镜像的
请求结束，清空三类会话缓存后再 ACK，等待期间继续同步配置。WAL 上报与配置同步共享
`ManagementChannel`，每个 RPC 通过 `prepare` 重读投射的 CA 和 Token。
Token 轮换复用连接，CA 变化会先淘汰旧连接。

`GatewayLauncher::from_control_plane` 可注入 `BundleInstaller::production_ports()`。
`RuntimePublicationFeed::pin()` 在读取请求正文前固定一个完整代次，并将配套的网络、凭据、
价格与 HMAC 贯穿授权、分类及全部模型尝试。daemon 与企业模式共用
`observation/pricing/snapshot.rs` 的报价适配器。同版本续期只改变清单期限，
凭据和 HMAC 的到期点保持固定，单调时钟期限防止本机时钟回退续长旧快照。
同代低版本及不匹配的恢复换代被拒绝。

每次首次发送、同供应商重试及跨供应商回退，都在预算准备和连接等待之后、
核心请求头写入之前再次检查固定版本的快照与凭据。该 guard 只检查内存状态。
被拦尝试保持上游 fence 为 Clear，语义上游调用数为零。已发出的流跨期后继续完成，
按其原代次的价格结算。
Key 预算通过独立 `RequestSendCommit` 在连接完成后准备发送意图，并再次执行纯 guard。
拒绝发送后按 Unsent 撤销预留，供应商 AttemptStarted、用量和价格记录保持为空。

显式 `e2e-test-control` 构建可将现有受 nonce 保护的端点装配到远程模式。
企业命令以 base64 携带同一 Protobuf 响应，并提供可控快照时钟，用于真实 Gateway 进程验收。
它走内存安装路径，只输出受限的版本元数据。`examples/enterprise_memory_fixture.rs`
生成合成协议输入。[同步进程用例](tests/sync_config_process.rs) 在可监听主机上验证共用连接和凭据轮换；
TokenReview 和基于 PG 的续期需要接入真实管理进程复验。

## Representative capability tests

| User capability or invariant | Existing entry |
| --- | --- |
| Built-in decisions assess the previous actual stage, protect the primary group when needed and decide again on each new user turn | [decision_branches.rs](../../tools/e2e-harness/tests/p0_gateway_runtime/decision_branches.rs) covers both presets and observation |
| One decision selects the actual business model across supported ingress protocols | `real_listener_rest_classifier_*` in [p0_gateway_runtime.rs](../../tools/e2e-harness/tests/p0_gateway_runtime.rs) |
| Classifier timeout may fall back; source deadline or disconnect must not start a model | The three timeout/deadline/disconnect cases in the same target |
| Decision diagnostics use the production transport/parser without running a business model | `classifier_diagnostic_uses_the_production_transport_and_exact_protocol` in [classification.rs](src/core_runtime/classification.rs) |
| Accepted execution history survives client rewrite/compaction with observation disabled | [accepted_history.rs](../../tools/e2e-harness/tests/p0_gateway_runtime/accepted_history.rs) |
| Tool continuation survives restart with authentication | [continuation.rs](../../tools/e2e-harness/tests/p0_gateway_protocol/continuation.rs) |
| Claude direct tool callers preserve native history and portable call/result pairing | `messages_direct_tool_caller_preserves_native_history_and_portable_tool_pairing` in [adapter tests](src/adapters/tests.rs); ingress rejects programmatic execution authority |
| Live publication cutover pins each request and preserves the last good version | [p0_gateway_request_authority.rs](../../tools/e2e-harness/tests/p0_gateway_request_authority.rs) |

Use the repository [test planner](../../scripts/test-plan.py) and
[configured validation runner](../../scripts/validation.py). An isolated Jev or
diagnostic success does not establish product routing success. Source-text
assertions and private helper names are not substitutes for these behaviors.

## Native controls and completed responses

[Message phase reconciliation](src/adapters/response/message_phase.rs) separates
provisional added-item metadata from authoritative item completion. Text/refusal
completion carries an optional final-phase envelope: missing preserves released
event semantics, while a present empty value clears the provisional phase.
[Client completion](src/adapters/response/client_message_phase.rs) uses the same
value for done-item rendering and retains cross-protocol capability checks.
Identity, accepted-content prefixes and sealed terminal metadata still reconcile
strictly. The [phase regressions](src/adapters/response/message_phase_tests.rs)
cover correction, late/missing metadata, native preservation and conflicting data.

[Reasoning serialization](src/adapters/request/reasoning.rs) owns protocol-level
switch semantics and normalizes supported released projections without rewriting
frozen publication identities. The daemon produces current profiles; explicit
effort, manual budget and adaptive controls remain distinct. Shared Pingora
transport assigns HTTP/2 authority once for model and classifier calls.

[Response classification](src/runtime/driver/response.rs) classifies upstream
failures for bounded relay within the frozen plan before the first downstream body.
Streaming headers alone leave relay open; a later failed model terminal stays a failure in attempt,
request and Agent turn observations even when its native bytes were delivered.
The decision diagnostic uses closed error codes; provider text is not a public
error message or a substitute for evidence of credential failure.

[Runtime health](src/runtime/state.rs) keeps the kernel's default shared Binding
backoff. The production Gateway explicitly selects request-local soft Binding
feedback for authenticated Agent model grants and verified Workers sharing the
same target keys, including unmarked native auxiliary requests. A transient
failure still relays and returns its original
normalized error within that request, but cannot cool the next independent main
call or invalidate its in-flight permit. An owned expired probe releases neutrally
with exact-generation CAS. Credential authentication/quota state remains shared.
Main calls, Worker calls and ordinary API calls using that grant consequently may retry an
unavailable source more often across requests. The [owning contract](../../issue-spec/specs/p0-gateway-execution-plane/spec.md)
and [listener regression](../../tools/e2e-harness/tests/p0_gateway_runtime/auxiliary_failure_isolation.rs)
cover both immediate recovery and concurrent main completion.

## Response failure evidence

The [Pingora response adapter](../gateway-core/src/transport/pingora/server.rs)
selects chunked framing for an unknown-length HTTP/1.1 body, including when the
client requests connection close. A post-commit deadline or failure closes the
incomplete entity; only an actual end-stream write emits its final chunk. This
lets native SDKs detect truncation instead of accepting ordinary close-delimited
EOF. Known lengths, body-forbidden responses, HTTP/1.0 and HTTP/2 retain their
protocol boundaries. Model-terminal proof and partial history remain independent
of HTTP entity completion. The [socket regressions](../gateway-core/tests/gateway_lifecycle/downstream_completion.rs)
and [full listener cases](../../tools/e2e-harness/tests/p0_gateway_commit_boundary.rs)
cover completion, deadline and disconnect delivery without another attempt.

### Execution facts at shutdown

Role-all shutdown stops Control/Worker/request producers before waiting for the
execution-fact sink's admitted sequence prefix. Its ACK frontier advances only
after per-record feedback or an acknowledged declared-loss watermark. The wait
uses the remaining component-join deadline and does not require a free event-queue
slot. A missed deadline remains a shutdown error; an enqueued or dequeued record
alone is not proof of persistence.

This barrier belongs to shutdown, separate from optional Content capture. Active
request publishing remains nonblocking, and existing NACK/loss semantics cannot
be interpreted as complete receipts. Receipt envelopes, stored representations and
reopen readers retain their current contracts.

## Candidate preparation errors

A published plan freezes candidate selection, while the exact credential authority
still checks current source and Key permission before decryption. A managed source
or Key denial retains its closed cause through the daemon adapter; an empty lease
means only that the exact credential is exhausted. Neither outcome starts an upstream
attempt or broadens the frozen fallback policy.

Temporary CPA runtime unavailability excludes only that subscription candidate and
allows the next saved candidate to run, including after a cold service start.
Rejected CPA capabilities and unavailable shared native credential authority retain
their fail-closed behavior. Skipped preparation creates no upstream attempt.

When preparation terminates with no upstream attempt, the core asks the existing
decision-session local-reply port for the product response. HiRoute returns HTTP 502
with `Content-Type: application/json`, `schema_version: hiroute.gateway.error/v1`,
and these closed fields:

| Preparation evidence | `code` | `phase` |
| --- | --- | --- |
| Every rejected candidate has a managed source disabled | `SOURCE_DISABLED` | `credential_lease` |
| Every rejected candidate has a managed Key disabled | `CREDENTIAL_DISABLED` | `credential_lease` |
| Every exact credential lease is exhausted | `CREDENTIAL_UNAVAILABLE` | `credential_lease` |
| Other or mixed preparation failures | `CANDIDATE_PREPARATION_FAILED` | `candidate_preparation` |

These replies have no `Retry-After`. Pure cooldown/probe exhaustion retains its
existing HTTP 503 runtime-state response and bounded retry hint. A failure after a
formal upstream attempt keeps the existing attempt response; this port cannot rewrite
committed bytes. No provider text, credential identity or authorization material is
included in these local replies.

Request-level `credential_lease` execution facts retain the denial as `source_disabled`
or `credential_disabled`; exhausted and authority errors remain distinct. Their
existing envelope is unchanged; the Domain ingestion enum accepts these two new values
alongside the original leased, exhausted and authority-error outcomes. With observation enabled and a
healthy sink, the request finishes as failed with zero started/finished attempts,
no accepted attempt and no fabricated usage, and can produce a zero-attempt receipt.
Follow the [live source/Key regression](../daemon/tests/support/model_connections_product.py)
for disable, restart, independent-source isolation and re-enable evidence.

`runtime/driver/response_diagnostics.rs` owns the closed, payload-free failure
classification; `adapters/response/decoder.rs` reports SSE event ordinal and
received-byte upper bound without per-token logs. An observation-side decoder
failure adds an optional `capture` context to the same diagnostic: actual protocol
pair and the last Responses event's closed kind, indexes and array counts. The
capture worker records only its first failure against the ordinal frozen at
materialization, with no IDs, body text, hashes or dynamic error strings. This
diagnostic preserves the original capture abort and cannot certify completion.
Native delivery separately emits `native_completion_unknown` when its terminal
proof is incomplete. The protocol projector retains only the first closed reason,
frame ordinal and event shape; the driver attributes it to the actual attempt.
This diagnostic carries no content or native identities and cannot change the
provider result, optional capture or downstream output. Native snapshot equality
uses canonical JSON values independent of object key order. When a successful
Responses terminal repeats verified reasoning with a different nonempty cipher or
summary, the earlier `response.output_item.done` supplies the replay evidence.
`native_reasoning_summary_drift` records how many summaries differed. IDs, other
fields and tool arguments still have to agree. Native wire retains both snapshots.
Pure SSE comments retain the model's terminal state across transport fragmentation.
The shared SSE framer also preserves a comment-only EOF tail without a final
separator; unfinished data/control fields still fail strict EOF, and a comment
does not supply missing model-terminal evidence.
See [transport and value regressions](src/adapters/response/native_transport_tests.rs).
Unix Debug-only
`runtime/stream_capture.rs` can capture an explicitly enabled private session;
its `stream_replay` example restores the actual attempt profile and tool mapping.
This is offline decoder evidence, not proof of network timing or task completion.
After successful provider materialization, private capture registers its existing
weak handle once a pending attempt is staged, including explicitly unauthenticated
profiles whose staging occurs after materialization rather than a credential read.
Private capture binds that request-owned weak handle at formal attempt promotion,
after validating the pending binding and credential. A prebody failure closes
body capture and seals the file before `stopped`; later promotion may replace
the sample atomically with an identical content prefix, one typed correlation
record and a new durable seal. A private temporary copy is synced before rename,
so termination always leaves either complete version; temporary bytes count toward
the session quota. If that quota cannot hold both copies, the original survives. It
rechecks the private directory, file identity/permissions/owner, expiry and
original file/session/record budgets. Content capture never reopens, and the
weak handle cannot retain a writer or bind another request or attempt.

The helper requires Unix Python with non-reaping `os.waitid`/`os.WNOWAIT`
(Linux, or Python 3.13+ on macOS). It checks support before creating a session.
From a clean checkout of the exact candidate, wrap the managed Debug daemon and
its isolated settings arguments with:

```sh
python3 scripts/private-stream-capture.py run \
  --root /absolute/new-private-session --source-sha FULL_CANDIDATE_SHA \
  --client isolated-client-version --seconds 300 --attempts 3 \
  -- /absolute/managed-debug-hirouted ISOLATED_DAEMON_ARGUMENTS
```

The helper issues no requests. Disable client retries, use a separate API-key
context, and stop on the first failure. Each private file is limited to 8 MiB,
the session to 32 MiB and four underlying attempts, and capture expires within
one hour. Credentials in transport headers are excluded. Never commit or upload
the files. Run the same candidate's Debug `stream_replay` executable with the
private `attempt-N.capture` path to check original, one-byte and 4096-byte chunks;
it prints only safe results. Incomplete or unsealed samples are rejected.
Replay supports successful cross-protocol decoder paths, skips informational
HTTP heads, and rejects native projector or non-success paths as
`unsupported_capture_path` without a decoder verdict.
A separate, bounded retention owner stops the isolated candidate's entire process
group, including descendants after the leader exits, and reaps the leader. It
deletes the raw session within 24 hours, even after the CLI returns. Its PID is printed;
SIGTERM also stops the candidate and deletes the session immediately. Keep the
owner running until deletion. Host shutdown or SIGKILL of that owner cannot run
cleanup; after recovery, delete the exact expired session with
`python3 scripts/private-stream-capture.py cleanup /absolute/new-private-session`.
Kernel locks release on candidate crashes, so stale lock files do not prevent
recovery cleanup. No shared scheduler or daily daemon is modified.

Known incomplete nonstream JSON responses follow the same prebody relay boundary
as streaming failures, for both native and converted protocols. Reported usage
survives fallback; partial response content is not delivered. Attempt/deadline
limits and fixed-source authority still apply, and unknown completion remains
separate from an explicit failure.

Successful converted nonstream responses retain their reported usage in the
provider completion facts before releasing the decoded response. Completion
publishes that usage before request termination, so its receipt does not depend
on canonical capture scheduling. Nonstream capture still records delivered
content but leaves usage to provider completion; converted streaming capture
continues publishing accepted usage events. Missing usage remains unknown.

### Current-pool admission failures

Current-pool admission checks the frozen model and target before reporting a managed
source denial. It keeps the request's members and order fixed, excludes denied sources
and records a request-level permission fact without a leased Key or generation. A
successful membership read does not create a lease fact.

If admission excludes every candidate, HTTP 502 uses `hiroute.gateway.error/v1`:

| Current-pool evidence | `code` | `phase` |
| --- | --- | --- |
| Every source is disabled | `SOURCE_DISABLED` | `credential_lease` |
| Every managed pool is empty/unavailable | `CREDENTIAL_UNAVAILABLE` | `credential_lease` |
| Mixed causes | `CANDIDATE_PREPARATION_FAILED` | `candidate_preparation` |

Admission exclusions also join the existing request-local preparation summary when
another candidate remains. Mixed permanent failures do not become a pure cooling
response, and an actual upstream attempt retains its existing response. These errors
contain no credentials or provider text and have no `Retry-After`.

## Bounded local text processing

The ingress serde reader uses an accounted 8 KiB buffer to amortize Replay reads;
syntax/end validation and the Replay terminal checks remain authoritative. The
sequential request encoder copies unchanged text runs and raw JSON in bulk from
its existing bounded content buffer, retaining scalar escaping only at special
bytes. It still respects write quantum, exact declared length and release rules.
[Boundary tests and the opt-in release benchmark](src/adapters/tests/local_work.rs)
exercise the same parser/encoder with memory and disk backing. Benchmark timings
cover those local operations; actual request summaries also include history,
observation capture and scheduling, and are not CPU-time measurements.
Canonical JSON range construction coalesces the existing serializer's small writes
through a fixed 8 KiB stack buffer. It seals a range only after a successful final
flush; partial writes, interruptions and errors retain the existing Replay failure
semantics. It adds no heap admission, retained body or alternative serializer.
Request-local spill seals completed writes with the existing handle/length checks,
without a durable flush. Independent readers retain their pinned handles; restart
cleans orphaned spill rather than recovering in-flight requests. Observation storage
and recoverable publication keep their own durability barriers.

## Native source network routes

[Native API network settings](../../docs/native-api-proxy.md) are source-owned and
independent of frozen Plan content. HTTP-head admission pins the immutable registry
once for classification, candidate execution and fallback. Shared decisions resolve
against their exact authorized decision URL; independent/custom services retain
their transport. The [route materializer](src/runtime/driver/network.rs) resolves
only the selected next hop before the [Pingora adapter](../gateway-core/src/transport/pingora/proxy.rs)
composes proxy TLS, CONNECT and original-upstream TLS through public session APIs.
Provider credentials never enter CONNECT or Proxy-Authorization. Separate pool
identity/generation prevents an older admitted request from replacing current-route
connections. Streaming, duplex writes, cancellation and response commitment retain
their existing attempt owners. Real proxy/listener scenarios live in daemon
`native_network_product.py` and `native_network_decision_product.py`; the transport's
`proxy_loopback` tests cover independent TLS peers and HTTP/2 tunnels.

### Enterprise shared identity

Reliable enterprise header/body identities now use the pinned shared HMAC for
context, reasoning and history scopes. Missing reliable identity stays local to
the instance/request. Current-write and previous-read addresses retain explicit
workspace/control/key epochs and original expiry. See [shared identity](../../docs/gateway-shared-identity.md)
for the T24 boundary and later Redis Store obligations. Local/file mode keeps
its existing identity defaults.

### Enterprise Tier 1 WAL

The explicit `--wal-directory /absolute/private/wal` option connects only the
existing execution_fact, run_relation and native_continuation queues to the
[durable adapter](src/observation/wal.rs). Its request-version sidecar is captured
before enqueueing and does not change existing business envelopes. Foreground
requests keep nonblocking admission even if disk writes fail; existing gap records
identify discarded producer sequences. Local fsync ACKs release queue memory. WAL reclamation requires a matching durable PostgreSQL ACK.

Recovery readers verify checksums and preserve original identities. Startup
registers new producer epochs and possible volatile-tail gaps without decoding
historical payloads. It remains configuration-empty
and NotReady until a full valid sync. A single kernel-held writer lock protects
the WAL directory. When active sync is configured, the [background reporter](src/observation/wal/reporter.rs)
uses the same authenticated management channel, process identity and installed
workspace/control epoch as configuration sync. Each report reopens the projected
credentials. Send SIGTERM on Unix or Ctrl-C on Windows to drain a standalone
production Gateway. Readiness and new model requests return 503 while admitted
streams finish. Stderr records the local Tier 1 flush and the final reporting
outcome. With management offline, reopen the retained WAL on the next start.
Use disjoint private roots for `--wal-directory`, `HIROUTE_REPLAY_ROOT` and the
optional Tier 2 Content mount. See [termination and volume ownership](../../docs/gateway-enterprise-state.md#graceful-gateway-termination).
The [sender probe](examples/t14_wal_sender_probe.rs) and [PG receiver probe](../management-storage/examples/t14_wal_receiver_probe.rs)
exercise the storage algorithm with a test-only framed loopback codec, independently of the production authenticated channel.
Recovered records beyond an unresolved sequence hole remain in WAL even when PG stores them.
See [contract 2](../../docs/gateway-enterprise-state.md)
for PVC, shared-state, ACK, tail uncertainty and deletion rules.

#### Optional WAL delivery metrics

In authenticated control-plane mode with a retained WAL, add
`--wal-metrics-listen 127.0.0.1:9090` to serve Prometheus text at `GET /metrics`
on a dedicated listener. It is disabled by default. The listener has no TLS or
authentication. Restrict access before binding a Pod address. The model port
and its readiness response are independent of delivery health.

| Metric | Meaning |
| --- | --- |
| `hiroute_wal_metrics_ready` | 1 when the inventory is available. Pending gauges are omitted during recovery, after an inventory error or when a snapshot cannot be taken. |
| `hiroute_wal_pending_records` | Usage records without a validated, durably recorded remote ACK. Retained gap evidence uses a separate protocol and is excluded. |
| `hiroute_wal_pending_segments` | Segments containing at least one such record. |
| `hiroute_wal_pending_bytes` | Full encoded size of those segments. A partial ACK does not shrink the file. This excludes sidecars and filesystem overhead. |
| `hiroute_wal_oldest_pending_seconds` | Age of the oldest pending segment, using its modification time during recovery. Zero when caught up. |
| `hiroute_wal_report_failures_total` | Failed usage RPC attempts, including retries. The fixed reasons are `timeout` for the reporter deadline and `unavailable` for other RPC failures. |
| `hiroute_wal_last_ack_timestamp_seconds` | Unix time of the last advancing durable ACK in this process. Zero until the first advance. |

The Gateway rebuilds pending gauges from verified segments and their per-record
ACKs in the background, then updates them on durable writes and acknowledgements.
Scrapes read only cached metadata. Failure counters and the last ACK time reset
on restart. Evaluate pending age alongside backlog and collector readiness.
An idle Gateway can have an old ACK without any pending work.

### 企业共享身份

企业模式复用既有可靠头/正文标识解析，以请求固定的共享 HMAC 生成上下文、推理及历史
作用域。缺少可靠标识时，观测可按同一授权和路由下首条完整用户文本的 HMAC 推断会话；共享执行状态仍按请求隔离，每次调用独立记录和计费。当前写与前代只读地址保留 workspace/control/key
代次及原始期限。[共享身份说明](../../docs/gateway-shared-identity.md)区分 T24 身份边界
与后续 Redis Store 接续验收；文件/Local 模式的既有身份默认行为不变。

### 企业 Tier 1 WAL

显式传入 `--wal-directory /absolute/private/wal`，将现有 execution_fact、
run_relation、native_continuation 三条队列接入[持久化适配器](src/observation/wal.rs)。
请求固定版本在入队前附为独立元数据，既有业务 envelope 不变。磁盘写入失败时，
前台请求仍以非阻塞方式入队；既有 gap 记录声明被丢弃的生产者序号。
本地 fsync ACK 释放队列内存。WAL 清理需要与发送批次匹配的 PG 持久 ACK。

恢复读取时校验段摘要并保留原标识。启动时不解码历史载荷，注册新的 producer epoch，
声明旧生产者可能存在未知的内存尾部缺口。配置仍为空，取得完整有效同步前保持 NotReady。
WAL 目录通过内核锁只允许一个写入者，与 Replay/Content 临时盘隔离。
启用主动同步后，[后台上报器](src/observation/wal/reporter.rs)复用配置同步的认证通道和进程身份，
按已安装的工作区与控制代次发送。每次上报重新读取投射凭据。独立生产 Gateway 在 Unix 收到 SIGTERM、在 Windows 收到 Ctrl-C 后开始排空。
就绪探针和新模型请求返回 503，已接收的流继续到终态。stderr 依次记录 Tier 1 本地刷新和最终上报结果。
管理服务离线时，后继进程可重开保留的 WAL。为 `--wal-directory`、`HIROUTE_REPLAY_ROOT`
与可选 Tier 2 Content 分别配置独立私有目录。见[排空时序及挂载归属](../../docs/gateway-enterprise-state.md#graceful-gateway-termination)。
[发送探针](examples/t14_wal_sender_probe.rs)与[PG 接收探针](../management-storage/examples/t14_wal_receiver_probe.rs)
使用独立的测试分帧端口验证存储算法，不代替生产认证通道。未获连续确认的空洞后记录即使已存 PG，也继续保留。
PVC、共享状态、ACK、未知尾部和删除规则由
[契约 2](../../docs/gateway-enterprise-state.md)统一定义。

启用认证控制面与持久 WAL 后，可通过 `--wal-metrics-listen 127.0.0.1:9090` 开启独立的
`GET /metrics`，默认关闭。端口没有认证或 TLS，绑定 Pod 地址前须限制访问来源。
[指标说明](#optional-wal-delivery-metrics)列出统计口径。只统计需要用量确认的记录，
排除独立保留的缺口证据。部分确认后仍按整段字节数计算。后台从磁盘重建，抓取只读内存。
恢复中或快照不可用时，`hiroute_wal_metrics_ready` 为 0，积压指标暂不输出。
上报失败次数和最后确认时间随进程重启清零。空闲时仅凭上次确认时间不能判定积压。
