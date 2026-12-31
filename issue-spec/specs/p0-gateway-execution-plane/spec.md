# Gateway execution plane

## Purpose

The execution plane authenticates published model routes, projects native protocols,
runs bounded candidate/credential relay through Gateway Core, and reports independent
telemetry, execution facts, and captured content.

## Requirements

### Requirement: Model connection establishment has an independent finite budget

Model connection establishment SHALL use a finite process-owned transport budget independently of decision-service policy. Its default SHALL allow ten seconds. An operator MAY select 1–60000 milliseconds through `HIROUTE_MODEL_CONNECT_TIMEOUT_MS` in the daemon launch environment; the value is captured once before serving published model traffic and requires restart to change. Invalid, zero, overflowing or non-integer input SHALL refuse publication without logging its raw value. Each address connection, including proxy/TLS establishment, SHALL remain bounded by both that budget and the remaining attempt/logical-request deadline. DNS resolution retains its separate logical request scope. This setting SHALL NOT change sealed Plan/publication input bytes, classifier deadlines, request-write, first-byte or stream-idle policies.

#### Scenario: A healthy TLS route requires more than two seconds

- **WHEN** a model route completes TLS establishment after two seconds but within its configured connection and logical-request budgets
- **THEN** the first request after publication can complete normally through the production transport; a shorter explicit connection budget or logical deadline still terminates the attempt before semantic request commitment.


### Requirement: The data plane consumes six explicit ports

Gateway MUST be able to run without Application, business SQLite, or local Agent
configuration. Its execution inputs/outputs are RuntimePublicationFeed,
CredentialResolver, RuntimeStateStore, LifecycleTelemetrySink, ExecutionFactSink,
and ConversationContentSink. Boundary DTOs have schema/digest and serializable
identity; unsupported versions/malformed closure fail before upstream effects.
Real control-plane publication/import/Agent configuration remains a separate product
path and cannot be inferred from a standalone execution-plane fixture.

### Requirement: Current grants and exact plan versions are pinned separately

Authenticate before model resolution. Alias dispatch, `/v1/models`, and catalog
instruction overlays MUST agree within one authorized GatewayPublicationRevision
containing exact AgentPlanRevision and route handles. Plan-native reasoning wins over
caller effort. Unknown/unauthorized names do not fall back to an Agent default.
Fixed bindings and protocol-carrier rules follow [request routing](../request-routing/spec.md).

Connector-owned publications retain stable source/CPA binding and selected models,
not CPA token generation as an enduring grant key. Every Attempt resolves a current
capability with current auth, stable account, and latest successfully pinned account
directory. Disabled/deleted/mismatched/excluded sources fail before connect with
permitted relay or failure; unobserved upstream permission changes may still reach
provider and receive its final rejection. A later revoke never automatically replays
an already sent Attempt or expands source membership.

Immutable policy/profile and sealed execution facts MAY be validated and retained
by their owning compiled execution. Consumption SHALL still match the current
config generation and exact bytes, binding, effective request profile and target.
A bounded request-local handoff may reuse the same sealed allocation; copied or
changed envelopes SHALL use full validation. Request-specific reasoning receives
its own existing digest and validation. Reuse SHALL NOT pin unrelated candidate
generations, cache secrets or bypass current credential/grant/attempt authority.
Resource refusal SHALL retain the ordinary validated path and existing limits;
this adds no public or persisted format.

### Requirement: Cross-protocol projection preserves declared semantics

Responses, Messages, and Chat requests parse once into bounded ModelRequestIR,
requirements, and client response contract. All nine protocol pairs have their own
expressibility contract. Native same-protocol response uses its own output path;
other responses use bounded canonical response conversion. Request/response tools,
vision, ordering, streaming, usage, errors, refusal, and terminal status cannot be
silently dropped, textified, or guessed when required for the selected path.
Candidate-local preflight excludes only an unrepresentable path with zero upstream
calls, using explicit reasons rather than losing all legal candidates.

Cross-protocol instructions/message boundaries preserve actual order, including
Messages mixed text/tool-call/tool-result blocks and multiple results in one user
message. Chat tool messages and interleaved text/images remain in source order.
Messages instructions carried inside the conversation stay at their original
positions on native replay, with their content blocks and cache controls. A
representable cross-protocol path carries them at the corresponding history position.
Messages `tool_result.is_error` stays failure content; ordinary cache hints may be
omitted only under their documented non-execution-hint projection. Model-generated
native argument strings and IDs follow their payload contract, not an arbitrary
local byte limit. Output cap, native reasoning, structured-format/options mapping,
and Fixed-versus-Plan ownership follow [request routing](../request-routing/spec.md).

### Requirement: Namespace/custom tool mapping is exact and reversible

Responses function/custom namespaces retain group names/optional descriptions,
child declarations, top-level tools/additional_tools order, strict/schema,
required choice, parallel behavior, and supported controls.
`additional_tools` accepts an optional nonempty, control-free item ID (or null)
and an optional `developer` role. Omission retains the released declaration shape.
These fields do not give the declaration a message position or a tool-call ID.
Same-protocol native Responses candidates preserve the original item unless their
endpoint dialect requires top-level tools. The registered Codex subscription
endpoint and standard Responses JSON adapter lift only leading declarations
into top-level `tools`. Append those declarations after existing top-level
tools in input order. Preserve repetitions, namespaces, native field values,
schema types, and call/result history. The upstream interprets repeated
definitions and named choices on both same-protocol paths. A candidate that
would lift a declaration following history or discard unknown declaration-envelope
fields is excluded; a native-item path retains those fields. An incompatible schema
excludes the adapter that requires its schema dialect and leaves native replay
available. Positioned declarations with item metadata also exclude cross-protocol
mappings. Legacy metadata-free declarations remain available to those mappings.

Chat mapping constructs one request-owned bidirectional table. Flat names remain
flat. Namespace children use `namespace__local`, with global uniqueness and ASCII
`[A-Za-z0-9_-]` length 1–64.
Reverse lookup uses that table, never parsing the delimiter. A tool adapter
that maps declarations to one target identity can collapse exact repetitions.
Conflicting definitions, ambiguous named choices, and collisions between distinct
identities exclude the affected mapping. Chat also excludes invalid or overlong
target names. Nested namespaces are unsupported.

Chat prefixes each child's description with the labeled namespace description.
Freeform custom without format may use only an exact closed input-string wrapper
with no invented strict value, unpacked precisely on return. Nonempty grammar/format
or inexact wrapper cannot map. Messages has no namespace/custom support. Native
requests do not acquire this target-specific name constraint or conversion proof.
Tool choice none/auto/required_any/required_named stays distinct; named choice retains
function/custom kind and name. Gateway typed input rejects missing/unknown kinds.
Ordinary extension fields remain native-only under the request-routing contract.
Product canonical Function omits default tool_kind while Custom writes
custom, preserving released Function fact/receipt digests without loosening input.

### Requirement: Historical tools and reasoning do not require delivery registries

Ordinary native tool IDs retain exact values and call/result pairing through process
restart, memory expiry, and candidate changes. Conversion changes an ID only for a
proven target format and rejects collisions. Past delivery/memory membership/current
candidate cannot grant or deny future request authority. Current grant/route/credential
checks are independent. Output delivery counters reflect actual accepted frames only.

Codex's additional goal context is a native Responses `function_call_output` with
`name=goal_objective`, `namespace=agent`, string `output`, and no `call_id` field.
It is retained as an unmodeled, non-executable native history item. It SHALL NOT
create a canonical ToolResult, tool identity, user input, execution authority,
semantic-prefix evidence or cleanup permission. Same-protocol forwarding retains
the original item; Chat and Messages conversion requires an explicit equivalent
and is currently excluded. The real `create_goal` call/result keeps its own ID.
Every other executable tool result still requires its protocol's nonempty call ID;
an absent, null or invalid identity cannot be repaired or attached to another call.

Ingress records a request-local marker for this fully recognized goal context.
Tool-result suffix matching may skip that marked non-executable item before or
after real tool results. The marker supplies no call or result evidence. Handoff
still requires the original request prefix, a unique predecessor in the same
Plan and compatible native turn, and a complete one-to-one match between the
delivered call IDs and real result IDs. Replayed calls must retain their identity
and arguments. Unknown context fields or unfinished context status cannot select
this exception. Native replay and history fingerprints retain the original item.

Native Responses history preserves message.phase, supported turn metadata, reasoning
fields/summary, nonempty encrypted_content, and legitimate completed item states;
no process-local reasoning-owner registration is required. For the registered
Codex subscription endpoint only, outbound replay omits the redundant output-only
`completed` or explicit-null status from reasoning items because that endpoint rejects
the field. A null status conveys no completion evidence. Missing status remains
missing, and unfinished or unknown statuses are not normalized into completed history.
The original request, reasoning content/ciphertext, item IDs, message phases and
other item statuses remain unchanged; public Responses endpoints keep native fields.
An assistant message's phase on `response.output_item.added` is provisional
metadata, not item identity. The corresponding `response.output_item.done` may
correct, add or clear it without changing accepted item identity, text, refusal
or tool content. Canonical completion and same-protocol rendering SHALL retain
the actual completed phase, including its absence, without rewriting accepted
start events. Once item completion seals that phase, a later response snapshot
may omit the optional field but SHALL NOT contradict an explicitly supplied
completed value. Invalid phase types, empty/control values, changed identities
and conflicting content remain failures; unknown nonempty phases stay native
metadata and do not become portable or classification evidence by guessing.
Released canonical completion events without final-phase metadata retain their
original start-phase meaning and bytes. A newly observed final commentary phase
SHALL NOT authorize live projection to a client lacking that phase's semantics.
Final text annotations may append to the exact accepted annotation prefix before
text completion; they SHALL NOT remove, replace or reorder an accepted citation,
or extend an already sealed text item. This does not make unknown annotation
types portable or change accepted text/identity validation.
For native Responses streams, `response.output_item.done` supplies the reasoning
item the client can replay. A successful `response.completed` may repeat that
reasoning item with different nonempty ciphertext or a different valid summary.
HiRoute SHALL use the completed item's earlier snapshot for completion evidence
and capture when its identity, remaining fields and preceding stream evidence
agree. Summary differences SHALL produce a count-only diagnostic. Both frames
remain on the native wire. Item ID and type, missing or malformed ciphertext
shapes, and tool identity and arguments retain strict reconciliation.
For an explicitly selected standard Responses JSON target, absent, explicit-null and
empty-string reasoning `encrypted_content` SHALL remain distinct non-opaque native
shapes. Projection SHALL consume the ingress-typed state of retained canonical messages,
excluding an authorized reasoning-cleanup prefix and the source-evidenced items
specified by the [routing contract](../request-routing/spec.md#requirement-judgment-is-frozen-before-the-pure-planner).
Nonempty strings, including
whitespace and Replay-backed ciphertext, remain opaque and SHALL exclude that target;
legacy canonical encrypted provider state without a reasoning sidecar remains opaque.
Native input-array shifts or field presence SHALL NOT reclassify those facts. Summary,
content, item identity/status and tool order/call IDs remain intact. Null or omission
does not establish completion, trusted origin or assessment evidence. Malformed carriers
remain ingress errors; unknown native fields retain their existing admission boundary.
An opaque-state projection gap SHALL exclude only that candidate, allowing an authorized
native-compatible candidate to execute. With no compatible candidate, the request reports
the existing no-eligible-candidate result without forwarding ciphertext or trimming history.
Valid function-call replay declaring nonempty `encrypted_function_args` uses the same
closed candidate-local portability reason for a standard Responses JSON target. A native
compatible candidate retains the complete declaration and arguments. Malformed encoding
stays an ingress error; a standard source returning encrypted arguments remains invalid.
Responses items synthesized from other protocols MUST have response-scoped identities
that agree across incremental, buffered and terminal projections. Native item IDs
remain exact; block indexes alone MUST NOT become cross-response identities. Function-call-output
completed/incomplete/in_progress/absent maps to completed/failed/unknown/unknown for
judgment history, never by inspecting output text. Other supported history items
accept only their legal lifecycle values. Empty native generated-call names use the
narrow native-only exception in the request contract; declarations remain strict.

Completed historical Responses assistant `commentary` messages (including an omitted
status where the protocol permits it) MAY project to ordered Chat assistant content.
This projection preserves the body, order and tool call/result identities, and declares
loss of the structured phase label. It SHALL NOT rewrite commentary as `final_answer`,
add invented prose, or replace original phase/item identity/status in native replay,
captured input, accepted execution history or assessment. Adjacent tool calls retain
their existing Chat grouping; intervening user content and tool results are never
globally reordered. Same-protocol Responses replay remains exact. Unknown phases,
unfinished items, unknown control extensions and Messages targets retain their strict
conversion boundaries. Historical projection support SHALL NOT authorize live
commentary rendering to a client without its native phase/termination semantics.

Preflight and materialization SHALL consume the same adapter result. Declared phase
loss emits a closed, payload-free `request_projection` diagnostic only after actual
candidate materialization, without claiming upstream execution or altering reasoning
cleanup counts. Candidate rejection retains its existing public exclusion code and
may report the first closed cause and zero-based canonical message coordinate; an
unknown affected-item count stays unknown. These diagnostics are not history or
quality facts.

Known Responses `agent_message` history preserves its author, recipient, ordered
plaintext/encrypted content and native metadata on same-protocol requests. Its peer
role has no declared portable mapping: cross-protocol candidates are excluded.
Known visible messages may support observed-input classification and actual
execution history, with explicit missing-origin evidence and no provider-cache
prefix claim. The copied ancestor User is observed request content, not proof of
the current peer task; its association accuracy remains a disclosed limitation.
Origin uncertainty alone SHALL NOT permanently disable subsequent classification,
capture or cross-turn evaluation. Peer text is never fabricated as a human User
or accepted assistant output; encryption is not reinterpreted as reasoning state.
Malformed or unknown content variants retain their protocol errors.

Thinking signature/redacted/encrypted values are payload, not interchangeable
credentials. Same-protocol preserves raw values, empty versus absent, legal JSON
encoding, and ordering. Cross-protocol can omit structurally unexpressible reasoning,
never masquerade signature as encrypted_content. Implemented legal plaintext mappings
remain; omission emits safe WARN only when it actually changes projection. Preflight
and unchanged projection emit none, and ordinary omission creates no cleanup retry
or persistent watermark.

Responses `response.metadata` carrying the recognized
`metadata.openai_chatgpt_moderation_metadata` notification is non-content sideband.
Its response ID must match the already started response, its sequence number must
be a nonnegative integer, and its known prompt/generation/tool-call/tool-response
members must be objects. Their contents remain opaque. Native forwarding preserves
the original notification, while canonical capture adds no output, tool action,
model identity, terminal or safety decision from it. It may occur before content,
between content events or after the terminal without altering actual execution.
Unknown envelope/metadata variants, safety buffering and verification are not
covered by this admission. Missing terminals, errors and refusals retain their
existing meaning; ignored notification content cannot manufacture successful capture.

Declared reasoning omission covers recognized native structures, not unknown
continuation semantics. Responses reasoning history recognizes its existing item
metadata and encrypted-content carrier, plus ordered `summary_text`/`text` and
`reasoning_text`/`text` parts in `summary` and `content`. Unknown item/part fields,
unknown text variants or non-text carriers keep their original same-protocol
payload but make cross-protocol projection explicitly unavailable. They cannot
authorize provider-prefix reuse or cleanup. This shape decision precedes Replay
externalization; moving bytes out of line does not change the result. Known
encrypted, signed, unsigned and redacted reasoning keeps its existing mapping and
actual-projection WARN contract.

### Requirement: Decision history has one bounded process-local owner

The history owner resolves bounded predecessor evidence and admits independent
request captures under the current authorized native scope, following the
[concurrent execution contract](../decision-services/spec.md#requirement-concurrent-executions-own-independent-history-and-assessment-snapshots).
ContextHold is a subordinate branch-scoped cache for stronger candidate preference;
successful hold admission is not required for capture or evaluation. Before pure
Planner, smart-saving/custom judgment inherits a valid decision only with sufficient
continuity, or starts a fresh routing decision. New usable input rejudges; a tool
continuation with a valid continuous decision can inherit it. Instruction/tool/state
changes may invalidate preference without changing that decision's category/group.
Unrelated publication does not invalidate exact route/authority continuity; every
request still uses current authorization. Equal input or native request IDs alone
cannot establish predecessor identity or deduplicate executions.

Routing continuity keeps a separate streaming digest that masks only text within
same-position System/Developer messages. Roles, names, content-part counts,
non-text parts, other messages and the measured search/annotation/reasoning
sidecars remain exact. Changed native
instruction text may preserve captured semantic history, but strict byte-prefix
and instruction digests still govern preference, commit and reasoning-cleanup
eligibility. Added/removed instructions or rewritten user/model/tool content do
not gain continuity from this exception.
Strict execution fingerprints always measure the original canonical request,
including native user-message partitioning. A borrowed routing-only view may
supply the semantic digest at identical message positions; its normalized batches
cannot authorize provider affinity or reasoning-cleanup reuse.

Runtime equality fingerprints use complete normalized content, with distinct
domains and explicit lengths, types, roles, order and part boundaries. They MAY
reuse a bounded, charged request-local content fingerprint; changing supplied
content must change its evidence even when length, prefix and suffix match.
The process-local MD5 equality representation is shared by incoming and accepted
output evidence and is independent of transport fragmentation and Replay backing.
It is not authentication or persisted observation integrity. Cache pressure uses
the existing bounded uncached/unknown behavior without rejecting model delivery.
The later branch-scoped check MAY reuse a complete measurement and its single
prefix checkpoint from the same immutable request and runtime key. Reuse SHALL
require the exact requested prefix position; a different request, semantic view,
key or position retains the original complete scan. Choosing a likely checkpoint
position is an optimization only and cannot establish continuity. No retained
per-message digest index or cross-request prefix trust is introduced.

The history store defaults to 500,000,000 bytes and one-hour idle TTL, retaining
bounded independent captures, branch heads and immutable assessment membership.
It does not read Observation disk/SQLite to reconstruct routing history. Concurrent
requests in one session receive independent guards; completion can update only the
owned execution and eligible branch. A late completion cannot change an assessment
snapshot already sent for judgment. LRU/TTL/restart yields explicit missing history
without blocking subsequent independent classification, capture and evaluation.

History is optional routing context, not model-request admission. A same-scope
request already in flight SHALL NOT serialize or displace another request. Without
a unique strong predecessor, an admitted request may evaluate a retained completed
stage as explicitly uncertain context; that target is not a proven parent. Known
missing execution remains partial, while source or association uncertainty alone
does not make a complete target partial. Transient contention of the accepted-history
metadata mutex SHALL NOT discard admission or assessment. Only bounded in-memory
state transitions synchronize; incoming request projection, Replay reads and
transcript fingerprinting run outside that mutex, and no external request or
streaming lifetime holds it. Routine idle expiry visits at most 32 indexed entries
plus the current scope's at most 32 branch heads per admission. Current-scope TTL
remains exact; pending requests and pinned snapshots cannot expire. Optional
affinity lookup and decision publication may still miss or defer under contention.
A genuinely exhausted history store loses only
unavailable history/assessment and decision inheritance; a usable current input
still classifies independently. Only unavailable classification, including a request
without usable current input, uses the existing temporary decision fallback.
ContextHold scans SHALL NOT advance shared checkpoints before history admission;
rejected side-path admission cannot invalidate the live request's completion or
tool continuation. A stale/failed optional decision write relinquishes its history
and hold write authority while retaining the request's validated routing decision.
Such failures SHALL NOT become `SESSION_TURN_CONFLICT`, `TURN_CONTEXT_UNAVAILABLE`,
or history-capacity HTTP errors. Optional judgment projection/transport resource
failure uses the published decision fallback. Current authorization, canonical
request/Replay integrity, source cancellation/deadline, and execution eligibility
remain mandatory. Observation/capture failure cannot replace, truncate, retry, or
delay delivery of the accepted model response; any lost history remains partial.

Native envelope roles alone do not prove human input. DSH may append runtime context
using the user role. Its bounded native event mapping can describe the current
event using the [optional input-window contract](../agent-connections/spec.md#requirement-optional-native-routing-evidence-separates-purpose-input-and-history).
Gateway validates final wire positions and their complete bounded digest scope
before selecting that event. The proof does not require complete old history,
demote unlisted Users to System, identify a logical task, or authorize execution
ancestry. Provider execution and Observation retain the original request. Missing,
invalid or unsupported proof, or insufficient optional projection capacity, keeps
the complete observed current User batch and explicit uncertainty; it SHALL NOT
globally disable classification, capture or evaluation. Known auxiliary purpose
survives an optional mapping failure. A known continuation without usable current
input may temporarily fall back, but later same-session usable input SHALL recover.

A later proven native request may reveal user turns that bypassed optional capture.
It may retain already accepted visible history, but SHALL mark the gap partial and
discard the previous assessment segment instead of inventing missed executions.

#### Scenario: Native auxiliary request overlaps the main tool turn

- **WHEN** two authorized requests share one native session identity while the first model response is still in flight
- **THEN** the second is classified and executed independently without modifying the first history checkpoint, and both can deliver their complete responses.
- **AND** the first request's subsequent valid tool continuation can retain its decision.

#### Scenario: Optional state or observation is unavailable

- **WHEN** bounded history cannot admit a request, a history write is stale, or observation/capture is full, slow, failing or panicking
- **THEN** the authorized model request still completes through normal routing, optional writes cannot overwrite another request, and unavailable context is disclosed without inventing an assessment target.
- **AND** an unauthorized request still cannot invoke the classifier or model.

Decision preparation, narrow header Secret lease, Replay/history, DNS/connect/write/
read share the earlier of classifier timeout and source absolute deadline/cancel.
One call supplies selection/optional prior-stage assessment under
[decision policy](../decision-services/spec.md). Observation persistence cannot
change the frozen decision. Planner is deterministic from materialized facts and
hard cost/protocol/source gates; no database/network/Secret/history/global mutation
or runtime score/price ranking is allowed.

### Requirement: Additional reasoning cleanup is one narrowly authorized retry

Only when the same-scope last complete successful candidate A exists, history prefix
is discontinuous, and frozen first choice B differs from A may B's explicit reasoning-
history rejection authorize one precommit omit_reasoning retry. It removes recognized
reasoning from the current original canonical prefix while preserving text/tools/
results/IDs. No changed projection or remaining budget means no send. The whole
request has one extra cleanup opportunity, sharing original deadline/max_attempts;
subsequent candidates cannot inherit it. Other errors use ordinary pre-body relay.
Continuous follow-up switch, tools, instruction-only change, no prior success, or
selection of A cannot create this extra privilege.

After complete cleanup success, existing success CAS stores the original prefix
length. Later same Binding/profile continuous history cleans only that prefix,
retaining new state and never enlarging the watermark. Tool/instruction changes may
invalidate strong preference without deleting a valid watermark. Failure/cancel/
partial/stale completion cannot commit it. Discontinuity/scope/profile/candidate
change, restart, or eviction removes it without a durable recovery registry.
Responses conversation handles remain separately unsupported; reasoning payload
cannot prove a stored handle's owner.

### Requirement: Health transitions and relay remain exact CAS operations

After frozen candidate ordering, RuntimeStateStore checks exact Binding/credential
health and lease. Key order is fill-first; Key failure relays before another model.
Credential 401/403 disables the exact credential, quota 429 cools its exact Key,
including the existing Binding fallback when no credential exists. These authority
failures remain shared across requests. Recognized overload/5xx/timeout/disconnect
are soft Binding failures. The default runtime kernel records their shared health;
all production Gateway model execution (authenticated Agent model grants and
verified delegated Workers) keeps that feedback within the current request. Their
Binding health keys do not include a grant/run dimension. A grant also carries
native auxiliary calls without portable purpose/session markers, so this policy
does not guess Main/Aux/Unknown from a UA, payload or Agent-specific header. Real
main calls, verified Worker calls and ordinary API calls using the grant also lose
cross-request soft-failure suppression and may try an unavailable source more
often. Frozen candidate order, key relay, Attempt limits, original
failure responses and classification remain unchanged within each request.
Ambiguous errors do not invent isolation. Attempt/deadline/cancel budgets never
reset on relay, and committed output cannot be replayed.

For shared Binding transient feedback without trusted waiting guidance, backoff
steps are 2, 4, 8, 16, 30 seconds, saturating at step five. Trusted Retry-After/reset is used
as given beyond the local cap and resets step zero. Recognized overload without
hint defaults to 15 seconds/reset zero; credential quota defaults to 60 seconds,
auth disables it, both with step zero. Successful recovery probe resets Binding
step. Health/generation/step/lease update in the same CAS; acquisition/cancel cannot
drop step and a stale CAS cannot repeatedly increment one observed failure.
Current RuntimeState requires the step field without an alternate old-state reader.
For an active Binding, request-local soft feedback does not change shared
health/generation/backoff and cannot invalidate a concurrently executing main permit.
If the failed Attempt owns an expired Binding or credential cooldown's probe, it
releases only that exact generation's lease with CAS while preserving the preceding
health/expiry/backoff step; it neither
confirms recovery nor creates a new cooldown. A stale release cannot affect a newer
probe, and required store operations still fail closed.
Pure temporary pre-Attempt exhaustion exposes accurate retry time under the
[request contract](../request-routing/spec.md); store failure never means healthy.

A sealed Connector's HTTP 400 with exact `context_length_exceeded` code retains
a closed client-recoverable cause. Messages also recognizes only
`invalid_request_error` with the complete `prompt is too long: <input> tokens >
<maximum> maximum` form, where both counts are unsigned decimal integers and
input exceeds a positive maximum. Generic 400/413, arbitrary message substrings,
unsealed profiles and stream errors do not establish this cause. Normal frozen
candidate relay runs first. If the last attempted response has this cause and
no further attempt is available before the original deadline, return HTTP 400
with `error.type=invalid_request_error`, `error.code=context_length_exceeded` and
the static message `Input exceeds the context window.` Provider text and token
counts never pass through. A later transport, preparation or response failure
supersedes this cause. The cause neither quarantines a binding nor rotates a key;
it does not reset budgets, bypass cancellation or perform Gateway compaction.

For a native Messages request that sent an inline system message, a sealed
Connector's HTTP 400 explicitly rejecting the `system` role retains a closed
client-recoverable cause. If this is the final failure after ordinary candidate
relay and before the original deadline, return a Messages HTTP 400 with
`error.type=invalid_request_error` and a fixed message naming the unsupported
`system` input message role so the native client can retry with a compatible
history. Do not copy provider
text or identifiers. A later failure supersedes the cause. The Gateway does not
move or rewrite the instructions to perform this retry.

A proven native output-token truncation before downstream body commit retains a
closed output-budget cause: Responses `incomplete_details.reason` is exactly
`max_output_tokens`, Messages `stop_reason` is exactly `max_tokens`, or Chat
`finish_reason` is exactly `length`. Other incomplete, refusal, filtered,
unknown or internally inconsistent terminal outcomes do not use this cause.
Normal frozen candidate relay runs first. If this is the final failure after
ordinary candidate relay and before the original deadline, return HTTP 400 with
`error.type=invalid_request_error`, `error.code=output_token_budget_exceeded`
and a fixed message directing the caller to increase the output token budget or
reduce reasoning effort. Provider text, token counts and partial output never
pass through. A later failure supersedes the cause, and the cause neither
quarantines a binding nor rotates a key.

When native `response_failed` or `response_incomplete` arrives after output has
been delivered and downstream transport completes, the Attempt retains its
`accepted` transport identity and accepted ordinal. Its provider failure class
and terminal model event remain recorded, while the Request and history stage
are `failed`. Receipt validation must accept this combination without inventing
successful task completion or discarding the actual execution. A rejected
pre-delivery attempt still cannot become an accepted ordinal.

#### Scenario: Native context recovery survives exhausted relay

- **WHEN** a native client's input receives a recognized context-overflow 400
  and no frozen candidate can be attempted within the remaining attempt budget
- **THEN** the sanitized 400 retains the closed context-overflow code so the
  client can apply its own compaction/retry policy
- **AND** an available next candidate may still answer successfully first;
  unrelated client errors and later failures never inherit the overflow cause

#### Scenario: Native output-budget recovery survives exhausted relay

- **WHEN** a native response proves output-token truncation before downstream
  body commit and no frozen candidate can be attempted within the remaining
  attempt budget
- **THEN** the sanitized 400 retains the closed output-budget code and static
  recovery guidance without exposing provider text, token counts or partial
  output
- **AND** an available next candidate may still answer successfully first;
  refusal, content-filter, unknown or internally inconsistent incomplete
  outcomes never inherit the output-budget cause

#### Scenario: Auxiliary failure cannot suppress an independent main call

- **WHEN** an authenticated Agent model grant's unmarked title request receives a
  soft 503 from a source, even with trusted Retry-After
- **THEN** its original normalized failure returns to that caller, while one
  immediately following main HTTP request can reach the same source without client
  retry or waiting for shared cooldown; an already in-flight main can still commit
- **AND** credential authentication/quota failures retain exact shared authority
  transitions; verified Worker model execution uses the same isolation, while the
  default kernel/provider retains its shared Binding backoff contract

### Requirement: Replay externalizes large content without a second body owner

Request-local ReplayStore is the raw/semantic backing for later Attempts. Current
production threshold is 1 MiB; explicit environment configuration may override it.
Authenticated ingress writes into that same raw owner before model selection. The
top-level model locator advances once through incoming bytes with bounded token and
nesting state; field order and unrelated content size do not require an in-memory
prefix. Authentication precedes body retention; alias authorization remains early,
and the existing selector deadline, full canonical validation, original frame/total
limits and declared-length checks still apply. Rejection, disconnect and timeout
release the partially written owner.

This is an allocation/spill choice, not a protocol message-size cap. Above threshold,
private newly created plaintext spill is bounded by request/daemon resource ownership
and read sequentially through pinned handles. System-temp aliases are canonicalized;
explicit/replay leaf symlinks remain rejected, and ordinary OS-access policy is not
an owner/mode repair operation.

Spill belongs only to the live request and its existing readers. Sealing SHALL
finish all writes and validate the pinned handle and exact length before publishing
ranges; it SHALL NOT synchronously force these temporary bytes to durable storage.
Restart removes orphaned spill instead of resuming an in-flight request. This
temporary-file boundary does not relax durable observation acknowledgements,
publication, installation or recovery barriers.

A Replay-backed session SHALL transfer bounded charged chunks directly from its
existing reader. It SHALL NOT reserve an opaque network-codec maximum or copy an
already charged chunk merely to re-enter the Core request path. The caller's chunk
bound, actual allocation credit, verified range/EOF checks and last-reader cleanup
remain authoritative. Ordinary network readers retain their opaque-codec allowance.

#### Scenario: Retained request state leaves credit for a bounded Replay read

- **WHEN** legitimate request state leaves enough credit for a bounded Replay read but less than the opaque network reader's maximum allowance
- **THEN** memory- and disk-backed bodies continue byte-for-byte without a false budget refusal, and the returned backing retains its charge until consumed.
- **AND** smaller caller chunk bounds, invalid zero bounds, real allocation refusal and complete cleanup remain enforced.

Replay cannot encrypt/authenticate/hash/fingerprint the entire raw body, pre-scan it
again before provider solely for integrity, or seal-copy a second full representation.
Existing syntax/depth/structure checks remain. ContentRef contains request-local
locator/length, not a digest. Reads reject range violations, early EOF, or whole
backing length mismatch; equal-length same-OS-user modification is not a cryptographic
integrity guarantee. Runtime history may fingerprint relevant externalized fields
through the existing reader and reuse their complete request-local equality digest;
failed reads create no hold. Registered sealed ranges retain their request-local
identity; this cache does not add a raw-body fingerprint or persistent cache.

For memory-backed ingress of at most 1 MiB, parsing MAY borrow a contiguous slice
or gather one temporary, fully budget-charged slice using the same syntax and
protocol decoder. It SHALL leave conservative capacity for semantic backing and
fall back to the bounded reader when optional scratch cannot be admitted. This
scratch is released before subsequent request preparation; it is not another
sealed body owner, a cache, a size limit, or permission to gather large disk input.
Nested native JSON arguments MAY reuse this same optional small-memory path,
retaining the existing Value-compatible syntax, number and terminal checks.
Failure to admit optional scratch SHALL retain the bounded Reader path.

Semantic JSON ranges have one canonical writer: object keys are ordered
recursively, while values and array order remain significant. Canonical provenance
belongs to the exact registered request-owned range; a locator, containing range,
raw stream or adjacent range cannot grant it. Native argument strings retained
without normalization under memory pressure remain forwardable, but cannot prove
canonical tool-output equivalence or provider affinity. Branch lookup may compare
their exact raw bytes under a distinct domain and disclose a contextual relation,
so an old uncertain prefix does not prevent later normal tool stages and their
cross-turn assessment from recovering. This does not rewrite or interpret opaque
strings, change ContentRef serialization, or allocate a second body representation.

Large strings, including images/tool arguments/reasoning/signatures/metadata/formats,
externalize without truncation. An inline threshold, queue size, chunk size, or
retained allocation threshold cannot act as a hidden field/message/protocol cap.
Actual memory/disk/depth, target-specific name/shape, identity, and semantic bounds
still apply. Control objects needed by reasoning/output handling remain structurally
readable after externalization. Termination/cancel/deadline/orphan maintenance removes
owned spill, and IR/wire/scratch/config leases release at their last consumer under
[Core ownership](../gateway-core-foundation/spec.md).

Optional asynchronous content capture MAY retain a charged, immutable snapshot
of only its canonical fields and a read-only view of registered semantic Replay
streams. The view SHALL exclude raw ingress, preserve range/provenance checks and
keep backing/metadata charged until the last consumer. Request-directory cleanup
belongs to the final owning view; cancellation and failed queue admission release
their ownership. This is not a second raw-body owner or a persistent body cache.

### Requirement: Replay references preserve literal input and wire authority

Client strings and JSON objects SHALL remain literal data even when they match an
internal reference, reserved envelope, or a locator already present in the same
request. Only occurrences with trusted ingress or wire-producer provenance may
be interpreted as references. This provenance SHALL survive an owned native tree
or an equivalent clone, without changing the identities read by protocol decoding
and context selection. Overwritten input nodes SHALL lose their generated proof.

Native and converted requests SHALL preserve tool names, namespaces, call/result
bindings, metadata, cache keys and configured control values. Literal text SHALL
NOT acquire authority to replace configured models or output limits. Mixed literal
and referenced string fragments SHALL retain both meanings through the final wire
serializer. A direct non-Replay projection and the sequential projection SHALL
produce equivalent JSON values.

Raw JSON replacement SHALL use an exact registered content range representing one
complete JSON value; raw ingress or a whole-pool aggregate SHALL NOT grant this
permission. Valid native argument bytes retained without canonicalization SHALL
remain usable. Preserving a literal envelope with already backed descendants SHALL
stream those proven descendants, without materializing another complete subtree.

Compacting an image URI SHALL preserve its media prefix, exact payload and image
detail while releasing the original large string allocation. Only the compact
structure and its charged Replay backing may remain for later attempts.

#### Scenario: Client metadata resembles a registered reference

- **WHEN** metadata or a tool identity equals another field's locator, contains a locator-shaped data URI, or uses a reserved JSON envelope shape
- **THEN** its original JSON value reaches the provider unchanged, while the genuine content occurrence expands normally.
- **AND** neither a fragment nor an aggregate can inject a second model or output-control field.

#### Scenario: Native identities and mixed descriptions remain literal

- **WHEN** native or converted requests contain reference-shaped names, call IDs, cache keys, or namespace names alongside backed descriptions
- **THEN** identities and bindings retain their original values and only the proven description ranges expand.
- **AND** direct and sequential wire encoders preserve equivalent JSON values without exposing their temporary envelopes.

#### Scenario: Nested literal envelopes and owned images remain bounded

- **WHEN** a reserved literal shape contains several backed strings or an owned native request contains a large image URI
- **THEN** the provider receives the exact original values and the live request retains no complete copy of the backed payload solely because its compact string kept the old capacity.
- **AND** literal preservation streams nested backing and retains normal cancellation and final-owner cleanup.

### Requirement: Native response output and evidence extraction are independent

Actual selected same-protocol Attempt MUST use native output, not reconstruct it
from ModelResponseIR/EventIR. Preserve legal native SSE event/data order, extensions,
JSON values, snapshots, final markers, signature/state, usage, and refusal. Only
explicit owned model/ID paths may be rewritten; unknown same-named nested keys are
not recursively patched. Equal transport chunking/JSON whitespace is not required.
Same-protocol response passthrough does not loosen request/auth admission.

Incremental text/reasoning/tool/control/unknown events are forwarded before terminal
classification, complete arguments, IR capture, or storage. Bounded framing/projection/
backpressure is allowed; retaining a whole stream as retry prefix is not. Mandatory
owned identity/pairing/lifecycle/framing/resource contradictions fail at actual commit
state. Unsupported side-channel parsing/queue/storage degrades evidence to unknown/
incomplete/dropped without blocking native output. Missing usage is never zero.
Non-owned semantic/terminal disagreement preserves legal output where safe but cannot
prove complete success or update ContextHold.

### Requirement: Terminal evidence cannot be replaced by HTTP success or EOF

Native normal/refusal/truncation/tool/error/unknown outcomes retain their protocol
meaning. HTTP 200, any text, or connection EOF is insufficient proof. Delta/completed
item/terminal consistency is checked for owned identities; extra Chat choices,
duplicate ambiguous stop, or unexplained snapshot disagreements produce conservative
unknown rather than invented single-choice/tool success. Responses reasoning-text
may be proven against matching final summary only when item/position/all delta/done
text agree and content is absent/null; explicit content/conflict/missing summary
cannot be hidden by that rule.

Complete native item comparisons MUST ignore JSON object member order recursively,
including when a consumer enables order-preserving JSON parsing. They still compare
all values, unknown members and array order. Pure SSE comments carry no model
description: they preserve a proven terminal outcome, including failed/incomplete
outcomes, before or after the optional final marker. A partially received tail may
delay delivery until framed, but cannot invalidate completion merely by spanning
transport chunks. A pure comment tail at EOF preserves those results even without
a final line ending or empty separator; comments alone never prove model completion.
An actual conflicting or unknown control description remains
distinct from a comment and cannot certify success.

One optional `[DONE]` after the unique Responses terminal is retained and authenticated
once. When terminal verification needs EOF, buffer terminal/tail boundedly and deliver
it with downstream EOS only after verification, preventing normal client exit from
becoming false cancellation. Earlier increments remain prompt. Cross-protocol Chat/
Messages complete terminal converts to Responses completed; length/refusal-related
incomplete states keep response.incomplete/details. A proven converted terminator is
delivered with downstream EOS without waiting for connection-tail cleanup; malformed
same-chunk tail and known prior usage retain their actual evidence.

Known incomplete nonstream termination before body may relay under the same bounded
failure policy, keeping first-attempt usage and not exposing partial JSON. Unknown
completion evidence is not itself an explicit failure. Successful upstream headers
cannot alone close pre-body relay. Any first body write closes transparent retry.
After proven delivered terminal, pure tail/disconnect/cleanup failure remains separate
from business success and cannot replay; unsafe connections close, and hold additionally
requires clean cleanup. Cancel before delivered terminal records RequestFinished
cancelled with postcommit_cancelled Attempt and actual usage, not generic transport
failure or success.

### Requirement: Three observation channels have independent completeness

Lifecycle is zero-body telemetry; Fact carries route/candidate/Attempt/usage/cache/
price/failure/commit; Content streams begin/append/finish/abort for visible canonical
request and complete downstream-accepted response/tool units. Fact and Content have
independent identity, producer epoch, sequence, ACK/NACK, and loss/gap watermark.
Any sink failure leaves model response semantics unchanged and cannot cause another
channel to claim complete evidence. Content append requires actual downstream
acceptance; a coalesced chunk partially delivered captures only its accepted units.

A successful zero-byte end_stream is a real ResponseFrameAccepted with zero count
and valid identity, not a sequence gap. Operational acceptance, model semantics,
usage, and request outcome remain distinct. Known converted nonstream usage is
published from completion before termination independently of capture scheduling;
nonstream capture does not duplicate it. Default OTel is zero-body small attributes/
references; explicit content policy is separate and secrets are never exportable.
Each valid RequestFinished closes its [immutable request receipt](../session-history/spec.md)
without waiting for AgentTurnFinished.

Content encoding MAY run on a shared bounded worker before the existing storage
producers. Queue admission accounts for snapshot/view allocation and the resident
shared semantic backing retained by that job. Disk payload length is not RAM.
Original shared backing reservations remain alive until their last consumer;
observation MUST NOT reserve the same backing again from forwarding memory.
Queued jobs and encoded records share the Content channel's byte ceiling. Its
single active encoding source was admitted under that same ceiling, so active
source plus queued work/records remain bounded by twice the existing ceiling.
Releasing a source's queue credit for encoded output does not admit another
active encoder or an unbounded allocation. If this retention cannot be
reserved, request capture uses its original synchronous path without introducing
a capture gap solely for that optimization. The optional encoder SHALL reserve
record capacity before assigning its sequence; waiting for capacity with an earlier
sequence must not prevent the ordered sink from acknowledging later ready records.
Request content closes before response content begins, preserving the
request transcript root as the response parent. Accepted runtime history and
usage keep their actual delivery boundary and do not wait for content encoding
or SQLite. Queue/worker failure records bounded loss and explicit partial content;
it never fabricates complete roots, blocks delivery or causes a model retry.

### Requirement: Listening configuration cannot expose local management

CLI/Linux and Desktop/macOS share persisted Gateway bind IP/port and explicit restart.
Default is loopback; a user may choose a local interface or 0.0.0.0. Automatic first
port selection persists, and a fixed port failure cannot silently choose another.
Desired config, actual listener, readiness, and Agent connection address are separate.
Binding wildcard is not a usable client destination. Address changes retain data/
route identity but require explicit stale-client reconfiguration; existing files
are not silently rewritten. Remote model ingress retains auth; Local Control,
protected grants, and CPA management stay local.

### Requirement: Readiness identity is supplied only by a trusted launcher

hirouted starts directly without reading/hashing current_exe to invent readiness
identity. An external launcher MAY provide already verified exact
`sha256:<64 lowercase hex>`; process validates format and publishes unchanged.
Absent identity is null, not an extra launcher requirement. Invalid format fails
before listener/readiness. Names alone cannot equate builds or product roles.

### Requirement: Authentication recovery is distinct from business relay

CPA-managed one business Attempt may contain active refresh and at most one same-
account/same-model 401 auth retry before downstream commitment, under original
deadline/cancel/scope. NativeBorrowed supplies no refresh token; HiRoute cannot add
another refresh retry or interpret this as permission to replay a revoked Attempt.
Inference HTTP subrequests and business Attempt are separately observable; OAuth
exchange is not model tokens and a 401 cannot invent usage.

### Requirement: Execution-plane claims require real listener and resource evidence

Typed E2E corpus, request/SSE goldens, native semantic ledger, fault injection, and
sensitive-data checks MUST exercise real ingress/auth/planner/adapter/Core/sinks via
shared Responses, Messages, and Chat emulators. Fixtures/internal seams/expected-red
can prove contracts but cannot claim real native client/control-plane completion.
Protocol acceptance includes nine pairs, arbitrary fragmentation, tools/vision/
reasoning/terminal errors, Key relay, cancellation, and sink degradation. Removing
an essential step or replacing real evidence with a fixture must break its assertion.

Release/optimized replay comparisons record exact baseline/candidate, payload,
spill threshold, iterations/environment/raw results. Readiness is checked while
three provider-backpressured Replay readers are independently confirmed active;
RSS sampling starts before requests and includes a sample before releasing the
provider body barrier. Timing outside that interval cannot prove concurrency memory/
responsiveness. These records establish only the measured revision/platform, not a
blanket unmeasured performance/native/Windows result.

## Implementation references

- [Gateway production guide](../../../crates/gateway/README.md),
  [publication compiler](../../../crates/gateway/src/publication/compiler.rs), and
  [credential/preparation failures](../../../crates/gateway/src/runtime/driver/selection/preparation.rs).
- [Replay implementation/default regression](../../../crates/gateway/src/replay/tests.rs) and
  [native response evidence](../../../crates/gateway/src/adapters/response/native_passthrough_evidence.rs).
- [Sequential encoding byte-equivalence and fixed-input benchmark](../../../crates/gateway/src/adapters/tests/local_work.rs)
  cover chunk boundaries, escaped/Unicode content, memory and disk backing, and bounded parser rejection.
- [Real runtime listener corpus](../../../tools/e2e-harness/tests/p0_gateway_runtime.rs),
  [protocol corpus](../../../tools/e2e-harness/tests/p0_gateway_protocol/production_matrix.rs), and
  [strict product fact projection](../../../crates/integrations/src/gateway/tests.rs).

### Requirement: Memory optimization preserves admitted model-request service

Memory optimization SHALL preserve serviceability before reducing residency and
local processing overhead. A legitimate model request MUST NOT fail solely
because an internal stream, worker or process accounting target is exceeded.
Production model-proxy counters retain ownership, peaks and exact release, with
accounting-only admission rather than hard quota rejection. Explicit bounded
Core-library consumers keep their selected enforcement contract. Arithmetic,
identity, protocol and actual allocation or I/O failures remain real failures.

Large payloads continue through the existing Replay spill and sequential reader.
Transport read/write quanta MUST remain bounded independently of accounting
targets. Optional observation work retains its own bounded channel admission and
cannot displace required forwarding memory. Existing timeout/retry, content
identity, historical reads, attribution and recovery contracts remain unchanged.

### Requirement: Replay scratch recovers from directory removal

The product daemon SHALL default Replay scratch to a private directory beside
the instance storage root. An explicit `HIROUTE_REPLAY_ROOT` SHALL take
precedence. Replay scratch is request-owned and outside storage upgrade
snapshots. The last owner releases each request directory. Opening a Replay root
reclaims safely removable expired scratch according to the configured orphan
TTL. An unrelated or unsafe entry MUST NOT prevent opening a validated root.

After the Replay directory is removed during operation, the daemon SHALL recover
its root before admitting new Replay backing. Recovery MUST verify the path
without following a substituted link. Requests already holding Replay backing
keep their original handles. A recovery or backing I/O failure remains scoped
to the affected request.
