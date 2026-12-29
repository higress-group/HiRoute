# Architecture and ownership

[Code map](README.md) · [Agent/Worker map](worker-context.md) ·
[Decision map](decision-foundation.md) · [Test map](testing.md)

## Web console and Windows host

`crates/daemon/src/console` owns the separate HTTP listener, origin/asset admission,
credential stores and per-client product contexts. Service startup exclusively
binds configured sockets, including the local companion in network mode; launch
minting selects live state and never enables listening. Linux installer options
and `console init` persist scope/port in the host-runtime listener store. A wildcard
bind requires a concrete advertised IP for its one-use URL. Launch codes bind that
origin and actual port; the Windows shell explicitly requests the local endpoint.
Request deadlines cover each request independently of connection age; incomplete
headers and bodies have their own bounds. Shared confirmation permits and broker
prompts release on caller cancellation, without approving or affecting another context.
The console transport reserves separate 64-connection pools for loopback and network
peers. Socket writes close after 30 seconds without byte progress; successful writes
reset that deadline, and operation/confirmation waits do not arm it.
Its private in-process Client
Core transport shares Local Control budgets, operation admission and upgrade
drain; external Local Control retains its released-command gate. The frontend
`apps/desktop/src/host` selects the Tauri, browser or Windows-shell transport and
host capabilities. Browser product requests use explicit Bearer/context headers;
native host actions stay in their host adapter.

[`apps/shell`](../../apps/shell/README.md) owns the Windows Tauri window, exact-origin
host IPC, startup/reconnect, tray/login preference and NSIS hooks. The
[Rust standalone transaction](../../crates/host-runtime/src/standalone_install)
owns architecture-matched Task installation and current-schema journal recovery; the shell's separate
inventory/finisher owns its program files and update outcome. Neither owns business
transactions or exposes Local Control to WebView.
The native [current-package repair](../../crates/host-runtime/src/standalone_install/windows/repair.rs)
matches the complete accepted package and owned Task before reapplying a prepared
core journal forward. Generic rollback refuses possible storage writes before any
manager effect. NSIS supplies the candidate to early shell recovery, preserving
the original batch instead of forcing an older-program rollback. The
[release catalog](../../apps/website/src/lib/releases.mjs) emits V3 and the registered
Windows-free V2 projection for supported macOS readers. Public Windows artifacts
are x64 NSIS installers only; headless x64/ARM64 archives stay internal. The
installer and tests invoke `__windows-install` / `__windows-uninstall`, with no
Python installer or offered SCM installation entry.

## Shared layers

| Responsibility | Production owner | Boundary |
| --- | --- | --- |
| Business types and invariants | [Domain](../../crates/domain/src) | Typed intent, identity, immutable plans and operation checkpoints |
| Local control contract | [Application API](../../crates/application-api/src), [client-core](../../crates/client-core/src) | Shared requests/responses for CLI and Desktop; generated schemas come from typed producers |
| Business workflows | [Application](../../crates/application/src) | Planning and authorization through ports; external effects are supplied by the daemon |
| Composition and process lifecycle | [Daemon control](../../crates/daemon/src/control/runtime), [delegation](../../crates/daemon/src/delegation) | Concrete adapters, accepted operations, Worker execution and recovery |
| Operating-system primitives | [Platform](../../crates/platform/README.md) | Cross-platform private filesystem creation/reads and owned cleanup; native handles, ACLs, file identity and local byte streams. Business authority and lifecycle remain with callers |
| Durable state and external effects | [Local Storage](../../crates/local-storage/src), [Integrations](../../crates/integrations/src) | Store current state; read or conditionally change external Agent configuration through its native leaf |
| Enterprise management publications | [PG repository](../../crates/management-storage/src/repository/publication.rs), [migration and recovery](../management-postgres.md#prepare-and-activate-an-enterprise-publication), [concurrent publication scenarios](../../crates/management-storage/tests/publication_repository.rs) | T92 workspace transactions serialize prepare and activation. The committed active head supplies the publication input for T05. |
| Publish an employee model grant | [Operator CLI](../../crates/management-storage/src/employee_grant_cli.rs), [issuer](../../crates/management-storage/src/repository/employee_grant.rs), [employee Plan and Chat scope](../../crates/domain/src/agents/model_grant.rs), [deployment instructions](../management-postgres.md#publish-an-employee-model-grant-on-a-new-cluster) | Private bearer input and exact published Plan scope feed the same atomic publication CAS; [issuance/replay/failure vectors](../../crates/management-storage/src/repository/employee_grant_tests.rs) retain record and Gateway payload identities separately. |
| Enterprise Gateway RPC and components | [Shared schema and business codecs](../../crates/control-protocol/README.md), [immutable price snapshot](../../crates/domain/src/compute/price_snapshot.rs), [native route projection](../../crates/domain/src/compute/network/runtime.rs) | One schema serves both RPC peers. Component import rebuilds existing business snapshots and verifies workspace, complete price generation, lineage and binding membership before bundle installation |
| Enterprise Gateway memory installation | [Bundle installer](../../crates/gateway/src/server/remote/bundle.rs), [request context](../../crates/gateway/src/server/remote/bundle/context.rs), [outbound guard](../../crates/gateway-core/src/runtime/attempt/exchange/io.rs) | One installed root binds authorization, routing, prices, credentials and HMAC; requests retain their generation and every new outbound write checks its captured validity |
| Enterprise Gateway usage delivery | [Direct buffer](../../crates/gateway/src/observation/direct_usage.rs), [queue version sidecar](../../crates/gateway/src/observation/producer/bounded.rs), [state contract](../gateway-enterprise-state.md) | Three Tier 1 queues feed bounded volatile batches; immutable retry identities prevent duplicate committed billing, while crash or capacity loss remains possible |
| Enterprise shared identity | [Key generations](../../crates/gateway/src/server/remote/bundle/identity.rs), [context scope](../../crates/gateway/src/context_hold/mod.rs), [history scope](../../crates/gateway/src/core_runtime/decision_history.rs) | Reliable native IDs use pinned shared HMAC; workspace/control/key epoch addresses expose current writes and bounded previous reads. Missing reliable IDs stay instance/request scoped; Store persistence is a separate owner |
| ContextHold shared storage | [Gateway request and completion coordination](../../crates/gateway/src/context_hold/shared_runtime.rs), [Redis CAS](../../crates/gateway/src/context_hold/shared.rs), [bounded local mirror](../../crates/gateway/src/context_hold/mirror.rs) | A pinned session and authorized route identify a checkpoint. The planner revalidates candidate and profile, while the mirror tracks the last trusted Redis lifetime. |
| Limited Native Key spending | [Async admission and cleanup](../../crates/gateway/src/ports/spending.rs), [shared atomic ledger](../../crates/gateway/src/key_spending), [sealed budget component](../../crates/control-protocol/src/snapshots/key_spending.rs) | Management provisions the durable account; execution and decision callers await reserve/send intent/settlement. Missing Redis never grants Local budget authority, and sent/Unknown occupancy has no expiry. |
| Enterprise shared Redis transport | [Client and closed diagnostics](../../crates/gateway/src/shared_redis/mod.rs), [operator/API contract](../gateway-redis.md) | Explicit opt-in, TLS/ACL and bounded async I/O, independent model readiness. Store owners supply business state and Lua/CAS |
| Request execution | [Gateway](../../crates/gateway/README.md), [gateway-core](../../crates/gateway-core/src) | Resolve native credential carriers against published authority, plan attempts, adapt protocols and enforce execution budgets; [listener regressions](../../tools/e2e-harness/tests/p0_gateway_runtime/bearer_auth.rs) cover precedence and revocation |
| Preserve provider tool extensions | [Shared ingress](../../crates/gateway/src/adapters/ingress.rs), [native projection](../../crates/gateway/src/adapters/request/native.rs), [tool-declaration lifting](../../crates/gateway/src/adapters/request/tools.rs) | [All-protocol adapter cases](../../crates/gateway/src/adapters/tests/native_tool_extensions.rs), [lossless declaration cases](../../crates/gateway/src/adapters/tests/codex_replay.rs) and [upstream outcome checks](../../tools/e2e-harness/tests/p0_gateway_runtime/responses_options.rs) cover native fields, unknown history, model changes and provider validation |
| Gateway Tier 2 managed conversation capture | [Launcher and sender](../../crates/gateway/src/server/remote/tier2_service.rs), [request admission and terminal evidence](../../crates/gateway/src/observation.rs), [Gateway options](../../crates/gateway/README.md#enterprise-tier-2-conversation-capture) | [Pinned policy and delivery evidence](../../crates/gateway/src/observation/direct_usage/tests.rs), [OFF startup and announcement retry](../../crates/gateway/src/server/remote/channel/tls_tests/tier2_lifecycle.rs) |
| Business evidence | [Observation](../../crates/observation/src), [authorized queries](../../crates/application/src/observation_query) | Execution facts, managed content, session queries and valuation; [diagnostics](../../crates/diagnostics/src) remain separate |
| Enterprise management process | [Explicit role entry](../../crates/daemon/src/control/management_entry.rs), [management lifecycle](../../crates/daemon/src/management.rs), [enterprise runtime](../../crates/daemon/src/control/enterprise.rs), [shared console](../../crates/daemon/src/console/server.rs) | Reuses released Local Control commands, console authentication and Plan editing with workspace PostgreSQL storage. Local publication/credentials have separate file ownership. Observation adapters are injected by the deployment; the current default reports unavailable. [Argument isolation](../../crates/daemon/tests/management_arguments.rs) runs before initialization. |
| Enterprise management PostgreSQL | [Management-only storage](../../crates/management-storage/src/lib.rs), [connection and bootstrap guide](../management-postgres.md) | [Real TLS/role/pool/restart qualification](../../crates/management-storage/tests/postgres.rs); no Gateway PG dependency or DSN. Operator provisions the database/schema, migration owns DDL and runtime receives scoped DML. |
| Management backup admission | [Durable boot gate and T16 lease](../../crates/management-storage/src/backup_gate.rs), [transport/control/job drain](../../crates/daemon/src/management.rs), [operator cut and cancellation](../../scripts/management-backup-cut.py) | The operator checks abandoned boots before freezing admission. A cut requires joined transport lifetimes and actual backend drain. Owner-evidenced cancellation restores original-source admission and preserves all pending boots. T18 readiness and packet formats retain their own contracts. |
| Enterprise observation reads and retention | [Native management composition](../../crates/daemon/src/control/enterprise_observation.rs), [PG query adapter](../../crates/management-storage/src/observation_query/mod.rs), [Tier 2 receive/coverage core](../../crates/management-storage/src/observation_query/tier2/README.md), [authenticated status report dispatch](../../crates/application/src/observation_query/control.rs), [coverage and persistence guide](../management-postgres.md#management-observation-reads-and-retention) | [Real PostgreSQL/SQLite query and deletion comparison](../../crates/management-storage/tests/observation_query_postgres.rs), [value/quality/trust comparison](../../crates/management-storage/tests/observation_query_value_quality.rs), [default CLI sessions and receipts](../../crates/management-storage/tests/observation_query_legacy.rs), [read-only Tier 2 coverage and authority](../../crates/management-storage/tests/tier2_coverage.rs). Only committed prefixes enter history; optional `sessions status --tier2-coverage` reuses the frozen accounted-prefix report through management, independently of ordinary status. |
| Managed content capture policy | [Workspace PostgreSQL CAS](../../crates/management-storage/src/repository/content_capture.rs), [full snapshot assembler](../../crates/daemon/src/control/runtime/enterprise_sync/assembler.rs) | [Default-off policy and migration](../management-gateway-sync.md#managed-content-capture-policy) |
| Enterprise Gateway instance registry | [Production SyncConfig transaction](../../crates/management-storage/src/repository/snapshot/sync.rs), [workspace query and retirement fence](../../crates/management-storage/src/repository/queries/instance_registry.rs), [instance view](../../crates/domain/src/sync_instance.rs) | [Actual T07 transaction rollback/restart cases](../../crates/management-storage/tests/snapshot/instance_registry.rs) and [PG replacement and expiry](../../crates/management-storage/tests/instance_registry.rs). |
| Durable enterprise Gateway reports | [Management Tier 1 batch transaction](../../crates/management-storage/src/tier1/mod.rs), [request billing](../../crates/management-storage/src/tier1/billing.rs) and [erased-request projection](../../crates/management-storage/src/observation_query/ingest.rs) | [Replay, transaction rollback, holes and server restart](../../crates/management-storage/tests/tier1_postgres.rs) and [late settlement after content erasure](../../crates/management-storage/tests/support/capture_storage_direct.rs). The report receiver supplies verified accounting scope. |

| Enterprise management configuration | [Workspace-bound PG repository](../../crates/management-storage/src/repository/mod.rs), [Operation/effect transactions](../../crates/management-storage/src/repository/operations.rs), [Plan/price projections](../../crates/management-storage/src/repository/queries.rs) | [Real configuration/restart/concurrency cases](../../crates/management-storage/tests/repository.rs), [Plan/price/query cases](../../crates/management-storage/tests/queries.rs); narrow [Plan reads](../../crates/domain/src/agent_plan/reads.rs) and [price reads](../../crates/domain/src/compute/source_price/mod.rs) share the existing domain semantics. Management-only, no business SQLite fallback. |
| Attribute model-request latency | [Production entry and writes](../../crates/gateway/src/core_runtime/timing.rs), [exclusive request clock](../../crates/gateway-core/src/runtime/timing.rs), [async summary ownership](../../crates/gateway/src/observation/latency.rs) | [Real listener timing scenarios](../../tools/e2e-harness/tests/p0_gateway_runtime/request_timing.rs); [timing interpretation](../diagnostic-troubleshooting.md#model-request-timing-at-info) |
| Product presentation | [Desktop product shell](../../apps/desktop/src/product), [native host](../../apps/desktop/src-tauri/src), [CLI](../../crates/cli/src) | The native host projects safe DTOs; frontend state does not grant authority or establish durable success |
| Open the native Desktop window | [Launch presentation](../../apps/desktop/src-tauri/src/bridge/launch_presentation.rs), [macOS launch observer](../../crates/desktop-host-effects/src/launch_reason.rs) | Observe AppKit's completed handler registration before the launch event; retain the reason through setup without showing login/background or duplicate windows. Shared product-session reads validate client liveness/authority separately from visible confirmation. |

CLI JSON request sources (`--request-file` / `--request-stdin`) share the bounded
[strict input reader](../../crates/cli/src/request_input.rs). Command codecs retain
typed intent, selector and byte-limit ownership; see the [CLI input guide](../../crates/cli/INPUT.md)
and [production argv regressions](../../crates/cli/tests/request_input.rs).
Connection-test help and native/registered templates come from
[Application API](../../crates/application-api/src/command_schemas.rs); the
[installed-example regression](../../crates/cli/tests/connection_test_examples.rs)
executes the displayed commands with those request documents. The
[real-process recipe regression](../../crates/daemon/tests/support/connection_test_examples_product.py)
checks their current-catalog results and protected-input cleanup through CLI/daemon.

[Quickstart and Preview convenience inputs](../../crates/cli/src/quickstart.rs) compose existing
queries and transactions. They use [Application authoring options](../../crates/application/src/routing/editor_options.rs)
for both initial and reopened editors, also consumed by Desktop. Exact Apply files are ordinary
user-selected requests, not another journal or authority. [Offline schemas](../../crates/application-api/src/command_schemas.rs)
come from shared wire DTOs, including [discovery](../../crates/application-api/src/agent_discovery.rs)
and [settings Preview](../../crates/application-api/src/agent_settings_preview.rs); Application
still owns discovery/planning and the daemon supplies adapters.

CLI/Desktop → client-core → daemon control → Application → storage/native adapters
is the control path. Published plans and grants feed Gateway execution. Worker
admission freezes a plan and run authority before the native client calls Gateway.
Observation records what actually ran and supplies authorized reads and continuation.

[Agent snapshot commands](../../crates/product-session/src/commands/agent_snapshot.rs) clone only the immutable client/authority identity before slow discovery and status I/O. A final current-Session check rejects changed recovery epochs, authority, configuration revisions or publications before combining Agent facts with the catalog. Observation cursors do not invalidate this read. [Catalog, authoring-options and Observation reads](../../crates/product-session/src/commands/read_context.rs) use the same short-lock capture/final-publication fence; slow catalog/body work does not own the mutable Session.

[Agent history](../../crates/local-storage/src/control/agent_history_cache.rs) shares strictly verified compact successful-operation facts across historical model, collaboration and management views. Full journals are validated, but only consumed Agent plans, grant effects and service publication revisions remain in memory. Current-match scans release unmatched objects and can promote a new current fact without letting bulk scans evict the working set. Each scan binds selected SQL identity, generation, raw journal and indexed steps in one SQLite snapshot. Historical reads stay strict; optional attribution skips unverifiable candidates before exact current-grant checks. [Explicit native-target discovery](../../crates/local-storage/src/control/native_targets.rs) instead reads transactionally maintained current target owners, including unfinished tails, without walking unrelated history. Coverage and exact immutable inputs remain required; selected path hints never become authority. Nonterminal execution and independent recovery retain the strict journal reader. [Publication conflict reads](../../crates/local-storage/src/control/recovery_reads.rs) verify the exact current journal and recovery coverage in one snapshot, then decode only the other pending members once for both conflict guards; stale current inputs or damaged members still fail. [Completed provenance decoding](../../crates/local-storage/src/control/completed_operation_cache.rs) uses a bounded exact-journal/payload memo within the current SQLite snapshot; indexed receipt and live dependency checks remain uncached.

[Active publication reads](../../crates/local-storage/src/control/publication.rs) reuse one bounded authenticated record only after comparing the current SQL row's complete identity and bytes. The [record](../../crates/domain/src/publication/record.rs) owns its immutable Gateway projection; the [Gateway adapter](../../crates/daemon/src/gateway_ports/publication.rs) reuses its exact expected identity while checking live installation, suspension and durability on every read. Service status still reads current revisions, recovery and writer ownership for every protected client request.

[Settings publication compilation](../../crates/daemon/src/control/runtime/publication/settings_candidate.rs) shares one pure candidate between observation and staging only for the exact Operation, immutable admitted plan, intent, current base and observed grant effect. Fresh grant observation, journal ownership, compare-and-swap and installation checkpoints remain mandatory. Locally encoded markers retain the record's proof through the existing exact-byte marker memo; cold or changed markers still authenticate completely.

[Startup ownership](../../crates/local-storage/src/migrations/current_storage.rs) follows the shared lifetime of the three actual stores, including after `into_parts`. Its Unix guard explicitly unlocks after the last owner, so an incidental fork/dup descriptor cannot prolong graceful ownership; [lock regressions](../../crates/local-storage/src/migrations/startup_lock_tests.rs) retain single-writer exclusion for every store part.

[Current startup dependencies](../../crates/local-storage/src/migrations/current_storage/dependencies.rs) validate current/prepared/LKG roots, active Secret proofs and all durable recovery members; unrelated history is validated on access or explicit full audit. [Schema32 membership](../../crates/local-storage/src/migrations/current_dependencies_v32.rs) and finalization completion are updated with the journal transaction. [Payload storage](../../crates/local-storage/src/control/payloads.rs) keeps new immutable Operation input and large compensation separate from compact progress while retaining supported inline history. Plan head/version/draft completion shares the terminal journal transaction. Terminal replay reads the exact durable finalization obligation before callbacks, so a settled retry cannot repeat cleanup on a newer installation.

Legacy membership initialization authenticates each original journal before using
[exact committed Plan content](../../crates/local-storage/src/control/plans/publication.rs)
to establish local finalization completion. A successful label alone is insufficient;
missing or different heads, prepared versions, wrong version owners and rollback
retain recovery. This proof does not replace current Gateway installation or grant
validation, and does not rewrite historical journal bytes.

[Native recovery heads](../../crates/local-storage/src/control/artifact_heads.rs) bind each current workspace/target to its original successful receipt. Admission captures the precise previous owner; terminal success updates or retires it in the journal transaction. Rollback retains it. Publication budget and active Codex access checks select the current managed-configuration owners through these authenticated heads and retain immutable input, exact file/grant receipts and active Secret checks; historical Restore menus retain their separate reader. [Required file dependencies](../../crates/local-storage/src/control/artifact_dependencies.rs) authenticate only current markers/backups, current model catalogs, and unresolved work's direct restore inputs. Settled owners authenticate their immutable admission and exact file-step proof; optional attribution in another step cannot block current file admission, finish or restore. Pending operations retain whole-journal authentication. Optional historical Restore menu entries do not become startup roots; legacy marker authentication/conversion occurs on exact access or explicit full audit. Failure evidence is retained in [step results](../../crates/domain/src/operation/failure.rs) and projected by [status lookup](../../crates/local-storage/src/control/operation_status.rs).

A published connection model name changes on the same Plan through [editor confirmation](../../crates/product-session/src/session/authoring.rs) and [content preview and apply](../../crates/application/src/control_plane/plan_content.rs). The [registry](../../crates/domain/src/agent_plan/mod.rs) reserves the previous alias. The [publication](../../crates/domain/src/publication/plan_state.rs) moves matching grants and protocol selections to the new name. [PostgreSQL regression coverage](../../crates/management-storage/tests/queries.rs) checks the head and both versions.

Cold Operation reconstruction authenticates each [full-content publication effect](../../crates/domain/src/operation/routing_content.rs) at its private immutable constructor and reuses that result for registry admission and the separate Plan/control join. The [stored publication codec](../../crates/domain/src/publication/stored.rs) encodes already validated local values without repeating aggregate projection checks; public mutable inputs and every cold read still enter through full validation. The stored-input reader and journal proofs remain strict; no operation identity or mutable checkpoint is accepted from this derived proof.

`LocalControlAdapter` remains a broad assembly facade. Follow its focused runtime
module before extending it; a local feature does not require a facade-wide rewrite.

## Model sources and native configuration

The [enterprise model snapshot](../../crates/daemon/src/control/runtime/enterprise_config/provider/read.rs)
reads saved network modes from the same PostgreSQL source snapshot. Runtime health stays with
Gateway/Redis. The [Models page](../../apps/desktop/src/product/ModelManagementPage.tsx) uses
the workstation capability to separate local network tools from Direct setup in management.

The [model detail](../../apps/desktop/src/features/models/Models.tsx) passes a
binding ID to the [Direct connection editor](../../apps/desktop/src/features/model-connections/ModelConnectionForm.tsx).
The [declaration check](../../apps/desktop/src/features/model-connections/state.ts)
protects sibling facts before submitting changes. The
[management edit scenario](../../apps/desktop/tests/v3/browser/interaction-consistency-scenarios.mjs)
covers model selection, confirmation and pricing using mock IPC.

[Trial setup](../../crates/daemon/src/control/runtime/routing/trial.rs) projects safe source and health facts from the same local, catalog and CPA capture as the routing options, revalidating retained subscription admission and describing admitted retained API connections without a V2 owner. The [product-session command](../../crates/product-session/src/commands/trial_setup.rs) validates the current schema and applies the outer session/service fence. Recommendations are descriptive, and the independent management view is not mutation authority for this read. [CPA barrier scenarios](../../crates/daemon/src/control/runtime/subscriptions/login_admission_tests/trial_snapshot_tests.rs) exercise the runtime fence without live provider calls; [retained API capture](../../crates/daemon/src/control/runtime/compute_routing/tests.rs) also covers failed CPA and V2 ownership.

Custom API [target normalization](../../crates/integrations/src/model_connections/target.rs)
is pure for HTTP and HTTPS, retaining the configured hostname until bounded request
transport resolves it. Explicit LAN/remote HTTP uses the ordinary check/save flow.
The [durable target](../../crates/domain/src/compute/management/mod.rs) and
[user-configured Gateway target](../../crates/domain/src/routing/gateway_execution.rs)
admit the same explicit transports while retaining exact credential destinations
and the separate registered/managed-connector scopes.
[Control error translation](../../crates/daemon/src/control/runtime/model_connections/error.rs)
retains closed target reasons in the existing error envelope; the Desktop form owns
localized corrections and plaintext notices. The [real-process regression](../../crates/daemon/tests/support/custom_http_product.py)
covers omitted-directory save/restart/recheck and safe error propagation.

Branch execution keys distinguish reasoning selections. The derived Gateway candidate
also retains its original source binding for current credential membership and exact
leases; routing, retry and context identities continue using the execution key.

CLI secret entry uses the shared local [protected input socket](../../crates/daemon/src/control/standalone.rs)
in both standalone and Desktop-owned `role=all` processes. The [CLI input owner](../../crates/cli/src/host_commands.rs)
reads inherited descriptors; ordinary control requests never carry secret bytes.
All current hosts and the CLI resolve its logical `hiroute/input.sock` endpoint through host-runtime.
Windows maps it to a private named pipe bound to the held runtime directory and account SID;
it does not create a filesystem socket. Follow [native ownership](../../crates/platform/README.md).
The name must fit any runtime root that supports `hiroute/control.sock`, including macOS.

| User step | Owners to follow | Representative guard |
| --- | --- | --- |
| Add an API connection and choose its models | [Connection directory](../../apps/desktop/src/features/model-connections/ConnectionDirectory.tsx), [form, trial shortcut and draft ownership](../../apps/desktop/src/features/model-connections/README.md), [registered check](../../crates/daemon/src/control/runtime/model_connections/registered.rs) | The executable catalog supplies the complete directory. The explicit trial shortcut can enter one eligible product; per-product editable baselines and credentials stay in the dialog and protected input. Released public registered probes may omit the name and use the authenticated option label; the current Desktop check requires an explicit label. |
| Discover a native source without executing it | [Native model connections](../../crates/integrations/src/model_connections), [Pi reader](../../crates/integrations/src/agents/pi_sources.rs), [DSH reader](../../crates/integrations/src/agents/dsh_sources.rs), [OpenCode reader](../../crates/integrations/src/agents/opencode_sources.rs), [Hermes reader](../../crates/integrations/src/agents/hermes_sources.rs) | Shared [point grouping](../../crates/integrations/src/agents/native_points.rs) keeps scope/provider/address/protocol/authentication distinct; static scan never executes helpers |
| Display, prepare and save the selected source | [Safe shared product projection](../../crates/product-session/src/commands/model_connection_web.rs), [V2 points/catalog qualification](../../crates/daemon/src/control/runtime/model_connections/points.rs), [daemon preparation](../../crates/daemon/src/control/runtime/model_connections/pi_discovered.rs) | Exact native/catalog provenance and explicit model selection remain visible; privileged locators stay private; stale facts cannot expand an accepted selection; legacy one-model handles retain their meaning |
| Rename a connection, append models or remove saved configuration | [Shared lifecycle planner](../../crates/application/src/compute_management/mutations/lifecycle.rs), [transactional reference guards](../../crates/local-storage/src/control/compute/management/references.rs), [Desktop lifecycle dialog](../../apps/desktop/src/features/models/ConnectionLifecycleDialog.tsx) | Templates do not own credentials. Explicit append preserves saved members; enabled/disabled routes and retained recovery versions block removal. Removing the last model requires explicit connection deletion; owned secrets follow the same recoverable operation. |
| Save Key order or use current Keys with an older plan | [Single-save edits](../../apps/desktop/src/features/models/model-draft.ts), [request admission](../../crates/gateway/src/core_runtime/credentials.rs), [current pool authority](../../crates/local-storage/src/control/compute/management/runtime_pool.rs), [safe Key masks](../../crates/daemon/src/control/runtime/model_connections/key_masks.rs) | A request owns its admitted Key IDs and order; later exact leases enforce current source/Key eligibility and generation. Admission retains closed permission denials in the existing request summary. Shared Plan content stays frozen. Masks are a separate authenticated query; saved plaintext never reaches Desktop. |
| Connect a native Codex or Claude subscription | [Source discovery](../../crates/integrations/src/agents/subscription_sources.rs), [credential adapters](../../crates/cpa-bridge/src), [shared lifecycle](../../crates/daemon/src/control/runtime/subscriptions.rs), [provider runtimes](../../crates/cpa-bridge/src/runtime_set.rs) | Native clients retain refresh authority; only access leases enter isolated CPA instances. Claude Keychain interaction is limited to an explicit check; discovery reads metadata only. Codex borrowing reads file storage only and rejects a configured non-file store even if stale auth.json remains. |
| Admit a Desktop subscription artifact | [Shared build/launch manifest parser](../../apps/desktop/src-tauri/src/cpa_manifest.rs), [measured producer](../../scripts/package-desktop.py), [native locator](../../apps/desktop/src-tauri/src/development_cpa.rs) | Release rejects development-only manifests before compiling the app. Optional launch failures retain closed diagnostics, while absent provider runtimes remain runtime failures rather than authentication claims. |
| Locate a slow subscription validation condition | [Stock discovery/pin loop](../../crates/cpa-bridge/src/accounts/stock.rs), [pin facts](../../crates/diagnostics/src/event/cpa_control.rs), [CPA discovery facts](../../crates/diagnostics/src/event/cpa_model_discovery.rs), [troubleshooting](../diagnostic-troubleshooting.md) | [Condition regressions and isolated live probe](../../crates/cpa-bridge/src/accounts/stock/diagnostic_tests.rs) distinguish unmet pins; [private metadata admission](../../crates/cpa-bridge/src/accounts/stock/model_discovery.rs) observes upstream phase, reason and timing from the [pinned CPA](../../vendor/cpa/README.md), retaining the first failure without logging account identities. [Saved-source catalog recovery](../../crates/cpa-bridge/src/runtime/catalog_recovery.rs) retries confirmed transient empty directories with backoff; reads and inference remain passive. |
| Sign in independently to a Codex or Claude subscription | [Shared login control](../../crates/application/src/control_plane/subscription_login.rs), [protected lifecycle](../../crates/daemon/src/control/runtime/subscriptions/login.rs), [private sessions](../../crates/cpa-bridge/src/managed_sessions.rs), [Desktop sign-in](../../apps/desktop/src/features/subscriptions/SubscriptionSignIn.tsx) | Device scans explicitly request native-only candidates; independent logins stay in their own management entry. CPA receives browser callbacks on temporary loopback listeners; an unavailable listener uses explicit protected manual input. Login is separate from Check/Save and routing. Daemon maintenance owns pending completion/expiry, and saved revisions own runtime selection. [The pinned CPA adapter](../../vendor/cpa/README.md) owns callback admission, authorization and refresh. |
| Lease a subscription credential without blocking Gateway workers | [Async adapter](../../crates/daemon/src/gateway_ports/credential/cpa.rs), [request budget](../../crates/cpa-bridge/src/request_context.rs), [admission and observations](../../crates/cpa-bridge/src/runtime/admission.rs), [Claude identity resolution](../../crates/cpa-bridge/src/claude_profile.rs) | Bounded provider executors own compatibility I/O. Short admission updates revoke before lifecycle work; identity lookup runs outside the lifecycle owner. Cancellation and saved revisions guard later publication. Follow [concurrency regressions](../../crates/cpa-bridge/src/runtime/tests/request_io.rs) for races with disable, replacement and delayed I/O. |
| Inspect saved subscription mode and repair sign-in | [V3 query](../../crates/application/src/compute_management/query_v3.rs), [mode and repair copy](../../apps/desktop/src/features/models/subscription-copy.ts) | Mode derives from the committed source selection and survives missing credentials. Desktop consumes V3; published V2 queries retain their strict response shape. Existing release-version matching still applies; an external service without V3 requires an update. |
| Associate a Codex or Claude subscription with an API | [Inline API setup](../../apps/desktop/src/features/subscriptions/SubscriptionApiConnection.tsx), [creation/retry owner](../../apps/desktop/src/features/subscriptions/new-api.ts), [association planner](../../crates/application/src/compute_management/mutations/defaults.rs), [durable witnesses](../../crates/local-storage/src/control/compute/management/api_link.rs), [explicit sync](../../apps/desktop/src/features/subscriptions/api-sync.ts) | One primary save confirms the subscription before optional provider Key setup. Exact API-observed models reuse saved subscription membership; failures retain the subscription and retry only the API. V5 associations preserve V2/V3 proofs independently of V4 network edits. Memberships and original Operations recover pending work; official billing owns credit eligibility and routes remain user-authored. |

| Configure a Native API connection proxy | [Policy and snapshots](../../crates/domain/src/compute/network), [source transaction](../../crates/local-storage/src/control/compute/management/network.rs), [collapsed editor](../../apps/desktop/src/features/model-connections/NativeNetworkSettings.tsx), [operating guide](../native-api-proxy.md) | [Real CLI/Gateway hot changes](../../crates/daemon/tests/support/native_network_product.py) and [shared decision snapshots](../../crates/daemon/tests/support/native_network_decision_product.py) keep source scope, admitted work and original credential destinations distinct. |
| Configure a subscription connection proxy | [Device scan](../../apps/desktop/src/product/ModelManagementPage.tsx), [inline proxy editor](../../apps/desktop/src/features/SubscriptionProxySettings.tsx), [native apply](../../apps/desktop/src-tauri/src/bridge/subscription_proxy.rs) | Scan retains results while editing; cancel restores its actions, and explicit save/restart returns to a fresh scan. Settings has no proxy entry; host policy remains shared by all subscriptions. |
| Make a saved source usable by a plan | [Capability qualification](../../crates/application/src/compute_management/compilation.rs), [candidate materialization](../../crates/daemon/src/control/runtime/candidate_execution.rs), [compiler](../../crates/application/src/compiler) | Native-observed facts retain source-local authority and budgets; [unavailable candidate reasons](../../crates/daemon/src/control/runtime/routing_candidates.rs) are read-only and never execution facts. Upstream model values use the shared opaque-ID rule; internal references remain strict |
| Distinguish a missing subscription candidate from a runtime outage | [Exact candidate projection](../../crates/daemon/src/control/runtime/compute_routing.rs), [source authorization](../../crates/daemon/src/control/runtime/source_authorization.rs), [provider discovery](../../crates/cpa-bridge/src/runtime_set.rs) | Resolve the requested provider from the trusted connection option. Its discovery error remains Unavailable; a best-effort aggregate list cannot establish that a selected source is absent. |
| Configure models and collaboration independently | [Shared settings transaction](../../crates/application/src/agent_connection/settings), [typed native facts](../../crates/daemon/src/control/runtime/settings_facts), [native provider guide](../../crates/integrations/src/agents/additional_native/README.md) | Native defaults, model grants, installed Skills and conditional restore have distinct owners |
| Project native reasoning settings | [Scoped API defaults](../../crates/integrations/src/compute/defaults/native_reasoning.rs), [saved-model projection](../../crates/daemon/src/control/runtime/model_connections/defaults.rs), [wire types](../../crates/domain/src/routing/gateway_execution.rs), [daemon renderer](../../crates/daemon/src/control/runtime/candidate_protocol_profiles.rs), [Gateway reader](../../crates/gateway/src/profiles/reasoning.rs) and [wire normalization](../../crates/gateway/src/adapters/request/reasoning.rs) | Missing API controls use exact model/product/wire metadata while manual values remain authoritative; [normal save/reopen/read/options](../../crates/daemon/src/control/runtime/model_connections/api_reasoning_tests.rs) and [materializer → compiler → Gateway tests](../../crates/daemon/src/control/runtime/candidate_execution_tests.rs) cover accepted aliases |
| Negotiate standard Responses JSON tools with Codex V2 | [Bidirectional dialect owner](../../crates/gateway/src/adapters/responses_dialect.rs), [schema/Replay structure](../../crates/gateway/src/adapters/schema_encoding.rs), [encoding lifecycle](../../crates/gateway/src/adapters/response/function_encoding.rs), [stored semantic choice](../../crates/domain/src/routing/stored.rs) | An exact registered adapter selects request schema/peer projection and response encoding together; native subscription semantics and old saved sources stay distinct. [Roundtrip tests](../../crates/gateway/src/adapters/responses_dialect_tests.rs) cover JSON/SSE/Replay and negative encoding cases |

[Subscription process recovery](../../crates/cpa-bridge/src/runtime.rs) authenticates
an orphan before checking its generated proxy and Claude cloaking policy.
[Recovery regressions](../../crates/cpa-bridge/src/runtime/tests/proxy_recovery.rs)
cover replacement of a stale policy. [Stop-only recovery](../../crates/cpa-bridge/src/runtime/recovery.rs)
can retire the supported predecessor on Linux and macOS before the current CPA
accesses the saved auth directory. The [attached process handle](../../crates/cpa-bridge/src/process/attached.rs)
checks the private working directory and sends signals to a specific process generation.
The [crash and upgrade regression](../../crates/cpa-bridge/src/managed_sessions/upgrade_recovery_tests.rs)
covers retained login and model selection and rejects mismatched process identities.

On Windows, [CPA auth file I/O](../../crates/cpa-bridge/src/windows_private.rs)
admits owner-only inherited ACLs under the protected auth directory and reads
the verified handle. Control readback and borrowed access copies share that
boundary. [The pin regression](../../crates/cpa-bridge/src/accounts/stock/pin_tests.rs)
exercises a replacement during the management PATCH.

Native configuration precedence belongs to each reader. For example, Pi provider
`baseUrl` overrides inherited catalog addresses, while provider `api` defaults apply
only to explicit models; [filesystem tests](../../crates/integrations/src/agents/filesystem_tests/pi.rs)
cover that distinction. DSH module replacement and credential-store precedence
are located in the [native composition guide](../../crates/integrations/src/agents/additional_native/README.md#dsh-static-composition).
Do not move either rule into a generic provider merge.

[Model settings status](../../crates/daemon/src/control/runtime/settings_status.rs)
joins owned native configuration with the current Gateway endpoint as well as
grant/publication evidence. Its opt-in [effective-state projection](../../crates/daemon/src/control/runtime/agent_effective_state.rs)
uses existing Observation queries and authenticated receipts with the same current Plan/publication/grant identity.
It does not infer loading from saved files, persist new state, restart Agents or send inference requests.
[CLI listener status](../../crates/cli/src/host_commands.rs)
uses that read and, for unconfigured/restored targets, the
[released V1 connection join](../../crates/daemon/src/control/runtime/agent_connection_discovery.rs)
to request explicit reconfiguration; listener operation history alone
does not establish Agent convergence. Port selection belongs to the shared
[listener store](../../crates/host-runtime/src/gateway_listener.rs), including Desktop.

Follow discovery through an ordinary request using the saved source. The
[Pi](../../tools/product-e2e/tests/PI_INTEGRATION.md),
[DSH](../../tools/product-e2e/tests/DSH_INTEGRATION.md) and
[OpenCode](../../tools/product-e2e/tests/OPENCODE_INTEGRATION.md) acceptance entries cover
Scan → Prepare → Save → restart → native use, including stale-source rejection.

The shared product-session layer in `crates/product-session` owns Preview composition, confirmation permits, retry identity and protected-input lifetime. Desktop supplies its inherited-channel `HostAuthority` adapter in `apps/desktop/src-tauri/src/bootstrap/authority.rs`; native startup, updater and window authority stay with the Desktop host.
[Native recovery](../../apps/desktop/src-tauri/src/bootstrap/recovery.rs) completes
only the exact outstanding acknowledgement on the existing inherited channel,
then transfers the running child to a fresh product session. It never restarts the
daemon or pauses work. Old confirmations and authority remain invalid; malformed
or closed channels fail closed. Status separates reachability from protected authority.

## State and lifecycle boundaries

| Boundary | Invariant | Read next |
| --- | --- | --- |
| Agent settings | Configure/Edit seals service state before the file tail. Ordinary Disable conditionally restores files before withdrawing grants; conflicts preserve foreign edits and require the appropriate fresh operation or exact retry. | [Transaction](../../crates/application/src/agent_connection/settings/transaction.rs), [ordering tests](../../crates/application/src/operations/tests/settings_tail.rs) |
| Native target registration | An unused discovered target is not access authority or a global startup dependency. Actual access and accepted-operation recovery retain path identity and safe-write checks; OS I/O determines accessibility. | [Registration tests](../../crates/local-storage/src/agents/native_registration_tests.rs), [startup journey](../../crates/daemon/tests/publication_process.rs) |
| Operation journal | Domain checkpoints and stored journals agree before publication or native effects; immutable plan bytes and generation/identity guards remain authoritative. JSON member ordering is distinct from a content change. | [Checkpoint](../../crates/domain/src/operation/journal.rs), [verification](../../crates/local-storage/src/control/journal.rs), [transaction guards](../../crates/local-storage/src/control/transaction_v2_tests.rs) |
| Current Agent facts | Typed context/facet, exact grant and workspace resident locators select a current owner; independent Control/Secrets snapshots bind physical epochs before lock-free strict validation and final dependency checks. Pending and finalization retain priority. Home uses metadata hints without native or grant authority. Explicit history retains its full scope; journal execution/recovery are separate. | [Locator](../../crates/local-storage/src/control/agent_locator_lookup.rs), [frozen verification](../../crates/local-storage/src/control/agent_frozen_read.rs), [epoch fence](../../crates/local-storage/src/physical_read_stamp.rs), [projection cases](../../crates/local-storage/src/control/agent_locator_projection_tests.rs) |
| Managed credential rollback | Authenticate the exact compensated Secret before converging source references under the same writer. Forward generations and source/workspace revisions reject stale authority; the atomic receipt makes restart idempotent. | [Coordinator](../../crates/application/src/operations/compute_compensation.rs), [Secret proof](../../crates/local-storage/src/secrets/compensation.rs), [Control receipt](../../crates/local-storage/src/control/compute/management/compensation.rs) |
| Reference refresh | A checkpoint copies verified installed routing authority at the next revision through the normal publication writer. Preview pins revisions and content; disabled routes, drafts and held versions remain deletion blockers. | [Strict checkpoint](../../crates/domain/src/operation/publication_checkpoint.rs), [shared entry](../../crates/application/src/control_plane/publication_checkpoint.rs), [installed-state facts](../../crates/daemon/src/control/runtime/routing.rs) |
| Profile deletion | Untouched proof binds the current store instance and exact marker; a stage directory alone cannot prove deletion never began. | [Profile lifecycle](../../crates/daemon/src/control/runtime/settings_profile_tests.rs) |
| Worker/content lifetime | Result completion, process stop, body availability and permission to Continue are separate facts; cleanup requires exact ownership. | [Worker map](worker-context.md#state-and-lifetime), [managed-text contract](../../crates/observation/src/managed_text/README.md) |
| Recovery and compatibility | Current producers have one ingestion contract. Startup presenters prefer the current attempt's typed facts over an older writer's report; the Windows shell binds manager-start failures to a diagnostic boot/sequence watermark captured before startup. Registered legacy revoke tails retain their own ordering; frozen fixtures alone do not establish production upgrade support. | [Startup admission](../../crates/local-storage/src/migrations/startup_format.rs), [upgrade recovery action](../../crates/local-storage/src/migrations/startup_recovery.rs), [retained three-store batch recovery](../../crates/local-storage/src/migrations/upgrade_batch_recovery_tests.rs), [host failure facts](../../crates/host-runtime/src/storage_recovery.rs), [daemon failure projection](../../crates/daemon/src/control/startup_recovery.rs), [legacy-tail tests](../../crates/daemon/src/control/runtime/settings_profile_legacy_tests.rs), [compatibility registry](../../contracts/compatibility-support.v1.json) |

## Observation and conversation boundaries

Format 6 owns semantic messages/parts and shared bodies. [Input selection and response coalescing](../../crates/gateway/src/observation/content.rs) consume existing continuity evidence; [scope claims](../../crates/observation/src/content/capture.rs) prevent repeated context import. [Archive input-source selection](../../crates/gateway/src/agent_turn_history/store/branches.rs) retains one exact prefix-bound input occurrence across stage resets without granting execution continuity. [Catalog and one-hop input anchors](../../crates/observation/src/query_v2/catalog.rs) retain current authorization/expiry. [Observation reset](../../crates/observation/src/store/reset.rs) replaces known old formats without body copies and reuses bounded post-ready cleanup. Online routing, native history and frozen assessment membership remain with their existing owners.


| Concern | Owner | What callers must preserve |
| --- | --- | --- |
| Native Agent session correlation | [Gateway identity resolver](../../crates/gateway/src/context_hold/identity.rs), [native input guide](../../crates/gateway/README.md#native-session-correlation) | One identity feeds ContextHold, decision history and observation; native IDs precede content inference, malformed or conflicting claims remain request-scoped |
| Request-time Agent turn admission | [Admission contract](../../crates/domain/src/observation/agent_turn_admission.rs), [Gateway emission](../../crates/gateway/src/observation/request.rs), [contract regressions](../../crates/domain/src/observation/agent_turn_admission_tests.rs) | Admission records actual turn/branch/revision identity in the request envelope before a decision or closure. It does not prove human origin, history association, a segment, or task completion; old facts remain unrecorded |
| Configured Agent attribution | [Publication join](../../crates/daemon/src/control/runtime/grant_attribution.rs), [persistent grant/session projection](../../crates/observation/src/store/agent_attribution.rs) | New authenticated writes resolve the exact grant generation to its server-owned Agent; rotation/restoration preserve prior attribution, conflicting Agents stay unlinked, and old receipt rebuilds do not backfill identity. Startup uses [verified historical candidates](../../crates/local-storage/src/control/agent_read.rs) best-effort; missing current proof stays unlinked without blocking journal recovery, and restoration registers completed ownership. Activation stays strict |
| Named tool decision facts and request receipts | [Strict Gateway adapter](../../crates/integrations/src/gateway/mod.rs), [Product tool choice](../../crates/domain/src/observation/execution.rs), [receipt writer](../../crates/observation/src/receipt/mod.rs) | Preserve callable kind and name; Product's implicit Function encoding preserves historical digests. Each completed HTTP request closes independently of an unfinished Agent turn; [boundary regressions](../../crates/integrations/src/gateway/tests.rs) cover all tool choices |
| Lifecycle acceptance of empty response end-stream frames | [Transport acceptance capture](../../crates/gateway/src/observation/content.rs), [Product lifecycle validation](../../crates/domain/src/observation/lifecycle.rs), [bounded receiver](../../crates/observation/src/writer/lifecycle.rs) | Successful zero-byte end-stream writes are real operational events with a zero byte count; identity remains strict. [Receiver regressions](../../crates/observation/src/writer/lifecycle_tests.rs) preserve continuous ACK through RequestFinished |
| Capture completeness | [Content completeness](../../crates/observation/src/content/completeness.rs), [session query](../../crates/observation/src/query_v2/sessions.rs) | Aggregate every required request/direction; a finished stream or readable preview does not prove the session is complete |
| Content durability and backlog | [Ordered batch delivery](../../crates/gateway/src/observation/producer/bounded/delivery.rs), [transaction owner](../../crates/observation/src/store/ingest/content.rs), [file barrier](../../crates/observation/src/content/durability.rs), [real-process pressure](../../crates/daemon/tests/support/content_pressure_product.py) | Batches stay bounded and do not wait to fill. Small current-commit ACKs follow the file barrier and SQL commit; a bounded current-batch identity window resolves lost replies. Retained business facts and minimal retired business identities preserve immutability without a permanent content event/reply log |
| Deferred semantic activity | [Serial resumable capture](../../crates/gateway/src/observation/content_work.rs), [borrowed JSON cursor](../../crates/gateway/src/context_hold/replay_json.rs), [encoded queue ownership](../../crates/gateway/src/observation/producer/bounded/content.rs), [temporary overflow](../../crates/gateway/src/replay/overflow.rs) | Accepted history/usage remain at delivery. Queue, active source and encoding/drain ownership are independent; acquire publication resources before sequence assignment. Temporary writes never prove durability. Preserve canonical bytes, cancellation fences, per-record ACK/NACK and complete loss prefixes; counters and accounting ceilings do not prove RSS or complete capture |
| Preserve admitted execution facts through daemon shutdown | [Role-all join](../../crates/daemon/src/role_all.rs), [Gateway observation](../../crates/gateway/src/observation.rs), [sink-feedback frontier](../../crates/gateway/src/observation/producer/bounded/drain.rs) | [Held ACK/full queue/NACK regressions](../../crates/gateway/src/observation/producer/bounded/drain_tests.rs), [real native save/publication/restart](../../crates/daemon/tests/support/model_connections_product.py); stop request producers, then await the admitted execution prefix within the remaining join deadline without adding foreground sink waits |
| Product content-sink failure isolation | [Daemon persistence adapter](../../crates/daemon/src/gateway_ports/observation.rs), [real-process regression](../../crates/daemon/tests/support/observation_content_fault_product.py), [normal-budget pressure](../../crates/daemon/tests/support/content_pressure_product.py) | Only `integration-test-hooks` admits `HIROUTE_TEST_OBSERVATION_CONTENT_SINK=fail_once`; fail before persistence, then recover without changing output. Its Gateway test-control feature also admits `HIROUTE_TEST_OBSERVATION_CONTENT_OVERFLOW=forbid`, which fails if the default-budget pressure case attempts encoded spill. Neither hook shortcuts a successful path or changes raw Replay; ordinary builds ignore both |
| Session titles and request excerpts | [Request-purpose view](../../crates/observation/src/request_purpose.rs), [Desktop excerpt](../../apps/desktop/src/features/Sessions.tsx), [browser scenarios](../../apps/desktop/tests/v3/browser/session-window-scenarios.mjs) | Only retained affirmative auxiliary evidence excludes a session title input or its membership in a user-stage cost scope; raw request costs remain visible, and pending/unavailable content never proves cleanup |
| Read the original input for a tool continuation | [Gateway archive input identity](../../crates/gateway/src/agent_turn_history/store/branches.rs), [PostgreSQL catalog anchor](../../crates/management-storage/src/observation_query/input_anchor.rs), [Console excerpt](../../apps/desktop/src/features/Sessions.tsx) | Match the retained User occurrence in its original workspace, session and control epoch. [Tier 2 publication](../../crates/management-storage/tests/snapshot/tier2_input_anchor.rs) and [closed-epoch reads](../../crates/management-storage/tests/support/restored_input_anchor.rs) exercise scoped access, ambiguous origins and source retirement. |
| Inspect raw upstream attempts for the displayed request | [Routing selection](../../apps/desktop/src/features/RoutingTimeline.tsx), [run record request scope](../../apps/desktop/src/features/Sessions.tsx), [capture viewer](../../apps/desktop/src/features/UpstreamCaptureRecords.tsx), [owner Console read](../../crates/daemon/src/console/upstream_capture.rs) | [Session window browser scenario](../../apps/desktop/tests/v3/browser/session-window-scenarios.mjs) covers default selection, delayed and paged reads, independent expiry and exact retained downloads |
| Windows service logs | [CLI log reader](../../crates/cli/src/service/windows/logs.rs), [held diagnostic directories](../../crates/diagnostics/src/files/windows.rs) | Read only the daemon writer's current and newest rotated log through existing held directories; settings, keys, reparse points and hardlinks cannot supply log content |
| Managed Worker-body visibility | [Maintenance reader](../../crates/daemon/src/control/runtime/delegation_maintenance.rs), [reusable read-only environment](../../crates/observation/src/managed_text/storage.rs) | Reuse the connection/statement, not query results or a transaction. Every call reads current committed visibility, deletion and original TTL; release the reader lock before terminal ownership/CAS. No unrelated maintenance cadence or continuation change |
| Streaming memory | [Capture](../../crates/gateway/src/observation/provider/capture.rs), [pending delivery](../../crates/gateway/src/observation/provider/capture/tracker.rs) | Decoder, projector and delivery tracker share the stream budget; queue capacity is not capture evidence. [First-error regressions](../../crates/gateway/src/observation/provider/capture/diagnostic_tests.rs) bind closed capture diagnostics to their original attempt without retaining payloads. |
| Reported token usage | [Response driver](../../crates/gateway/src/runtime/driver/response.rs), [completion facts](../../crates/gateway/src/observation/request/completion.rs), [capture tracker](../../crates/gateway/src/observation/provider/capture/tracker.rs) | Nonstream completion retains known usage before request termination; capture records content without duplicating it. Follow the [Gateway guide](../../crates/gateway/README.md#response-failure-evidence) for streaming ownership. |
| Upstream fault attribution | [Wire projection](../../crates/gateway/src/observation/provider/wire_diagnostic.rs), [attempt association](../../crates/gateway/src/observation/request/diagnostic.rs), [decision calls](../../crates/gateway/src/core_runtime/classification/diagnostic.rs) | Actual bounded model/control fields, negotiated HTTP protocol, closed error codes, hashed request IDs and separate client headers/body commit facts must preserve the real outcome without prompts or provider error text |
| Cross-request source health | [Runtime state](../../crates/gateway/src/runtime/state.rs), [production policy](../../crates/gateway/src/runtime/driver/materialization.rs), [listener regressions](../../tools/e2e-harness/tests/p0_gateway_runtime/auxiliary_failure_isolation.rs) | Production Agent grants and verified Workers keep soft Binding failures request-local so background errors cannot suppress main calls on the same target; exact Credential/quota authority stays shared and the kernel/provider default retains shared backoff |
| Source disabled before an upstream attempt | [Exact permission gate](../../crates/local-storage/src/secrets/runtime.rs), [product preparation reply](../../crates/gateway/src/runtime/driver/selection/preparation.rs), [Gateway error guide](../../crates/gateway/README.md#candidate-preparation-errors) | Preserve the closed lease denial in the request fact and local JSON response; a frozen route does not grant current source/Key permission, and rejected preparation remains zero attempts |
| Inspect CPA authentication recovery and inference failure | [Private response metadata](../../crates/gateway/src/observation/provider/cpa_execution.rs), [pinned CPA adapter](../../vendor/cpa/README.md) | Only verified CPA targets supply bounded recovery counts and first/last transport observations. The downstream status is separate from upstream status and typed failures; commit-time snapshots cannot describe later stream failures. Missing evidence remains unknown and does not create token usage. |
| Same-user CLI analysis | [Read admission](../../crates/application/src/observation_query/control/v2.rs), [scoped analysis](../../crates/observation/src/analysis/read.rs), [CLI codec](../../crates/cli/src/observation.rs), [installed journey](../../crates/daemon/tests/support/quickstart_analysis.py) | V2 entry admission uses bounded revision/capability reads, including Plan-quality and timelines; [held-writer scenarios](../../crates/daemon/src/control/runtime_observation_admission_tests.rs) cover same-user and supplied-grant paths. Conversation, switch/reason, expense ranking and savings paths share retained scopes; deadline-aware control/price composition and indexed content reads share one absolute deadline. Text/session search and text-filtered analysis use 5 s; ordinary reads retain 1 s. Supplied grants, current deletion/visibility and legacy calls remain checked. |
| Recorded request estimates | [Immutable price snapshot](../../crates/domain/src/compute/price_snapshot.rs), [publication slot](../../crates/application/src/prices/snapshot.rs), [source/execution mapping](../../crates/daemon/src/control/runtime/prices.rs), [shared Gateway freeze](../../crates/gateway/src/observation/pricing/snapshot.rs), [daemon slot adapter](../../crates/daemon/src/gateway_ports/pricing.rs), [installed price regression](../../crates/daemon/tests/support/source_pricing_product.py) | Resolve exact source identity in one pinned generation; a configured API-equivalent estimate can fill unavailable billing prices while preserving its label, partial usage and frozen history. |
| Current API-equivalent comparison | [Analysis price capture](../../crates/application/src/observation_query/control/v2/analysis.rs), [numeric comparison](../../crates/observation/src/analysis/comparison.rs), [legacy adapter](../../crates/observation/src/analysis/legacy.rs) | Source-matched attempts and immutable scoped prices use the same per-attempt arithmetic. A full-scope routed amount can remain available without paired reference evidence; a same-usage range bounds unreported exclusive cache writes when its inputs are known. Unknown usage is never rewritten and recorded valuation remains unchanged. |
| Frozen attempt valuation and timeline | [Valuation worker](../../crates/observation/src/valuation/worker.rs), [bounded timeline read](../../crates/observation/src/query_v2/routing_timeline/read.rs) | Equal frozen rates can establish an amount without establishing individual cache tokens. New settlements preserve unknown components; retained legacy timeline records derive only from matching inputs and quotes without modifying historical settlements. |
| Native compression and actual transitions | [Hermes adapter](../../assets/agents/hermes/__init__.py), [private carrier](../../crates/domain/src/observation/native_continuation.rs), [relationship owner](../../crates/observation/src/analysis/native.rs), [transition reader](../../crates/observation/src/analysis/routing.rs) | Authenticated bounded ancestry does not change physical session identity or prove adjacent user turns. Shared member resolution and current source/deletion guards apply to content and monetary readers. |
| Analysis upgrades and deleted-history revival | [Schema/SQL triggers](../../crates/observation/src/analysis/schema.rs), [native creation proof](../../crates/observation/src/analysis/native_origin.rs), [joint deletion regression](../../crates/observation/src/store/tests/analysis_delete_tests.rs) | Core-table triggers also execute for supported released writers; replace dependent triggers/tables atomically. Full deletion cuts historical edges. Fresh native creation evidence can prove a new child after the cut; unknown origins remain gaps. Strict retained native-event bodies exclude the optional creation extension. |
| Search and gaps | [Live session search](../../crates/observation/src/query_v2/session_search.rs), [query contract](../../crates/observation/src/query_v2/README.md), [keyword lookup](../../crates/observation/src/text_index/lookup.rs), [source notifications](../../crates/observation/src/text_index/sources.rs) | Fresh authorized pages count matching sessions; source-scoped notifications avoid rescanning ready history for unrelated writes. Bounded background backfill and explicit gaps distinguish pending indexes from complete empty results. The released occurrence-search interface remains separate. |
| Ingestion sequence gaps | [Gap resolution](../../crates/observation/src/store/gap.rs), [derived index](../../crates/observation/src/store/schema.rs), [bounded lookup and reopen](../../crates/observation/src/store/tests/gap_lookup.rs) | Each event seeks within its exact stream past already-ended gaps. All overlapping ranges retain their scope and loss meaning; current-store reopen adds the index without resetting evidence. |
| Business relations and visibility | [Relation owner](../../crates/observation/src/query_v2/relation.rs), [managed content](../../crates/observation/src/managed_text/README.md) | `query_v2` also writes relations; every content read checks current authorization and visibility |
| Discover client tools in a Responses session | [Client discovery ingress](../../crates/gateway/src/adapters/responses_tool_search.rs), [delivered call and result matching](../../crates/gateway/src/agent_turn_history/tool_continuation.rs) | [Native tool discovery round trip](../../crates/gateway/src/adapters/tests/client_tool_search.rs), [same-model endpoint selection](../../crates/daemon/src/control/runtime/candidate_execution_tests/native_protocol_profiles.rs) |
| Project Responses namespaces to Chat tools | [Reversible tool projection](../../crates/gateway/src/adapters/tool_projection.rs), [Replay template](../../crates/gateway/src/adapters/request/template.rs) | [Real Chat tool roundtrip](../../tools/e2e-harness/tests/p0_gateway_protocol/responses_chat_tools.rs) preserves namespace descriptions per child, sizes repeated Replay content and restores tool identities |
| Native tool-history continuation | [Responses ingress](../../crates/gateway/src/adapters/responses_ingress.rs), [tool-result handoff](../../crates/gateway/src/agent_turn_history/tool_continuation.rs), [real continuation journey](../../tools/e2e-harness/tests/p0_gateway_protocol/continuation.rs) | Empty historical tool names and Codex additional goal context retain native bytes without granting executable identity; [goal handoff cases](../../crates/gateway/src/agent_turn_history/goal_context_tests.rs) and [listener continuation](../../tools/e2e-harness/tests/p0_gateway_runtime/codex_goal_context.rs) preserve a uniquely matched tool turn while retaining strict result identities and conversion/cleanup admission |
| Native response notifications | [Sideband admission](../../crates/gateway/src/adapters/response/responses_sideband.rs), [stream regressions](../../crates/gateway/src/adapters/response/moderation_metadata_tests.rs) | Known moderation notifications preserve native wire without adding canonical model output; unknown control variants remain unsupported |
| Native reasoning replay evidence | [Snapshot reconciliation](../../crates/gateway/src/adapters/response/native_passthrough_evidence.rs), [listener continuation](../../tools/e2e-harness/tests/p0_gateway_runtime/native_encrypted_continuation.rs) | Verified Responses item completion governs replay when the terminal repeats reasoning with different ciphertext or summary. Item and tool identity still gate completion. |
| Conflicting native tool snapshots | [Same-protocol projection](../../crates/gateway/src/adapters/response/native_passthrough.rs), [listener recovery](../../tools/e2e-harness/tests/p0_gateway_runtime/native_tool_conflict.rs) | Stable call IDs and native carriers permit faithful Responses delivery with unknown completion; strict partial capture cannot become complete, and later fully captured work can recover evaluation |
| Failed downstream streams | [HTTP response transport](../../crates/gateway-core/src/transport/pingora/server.rs), [per-stream write witness](../../crates/gateway-core/src/transport/pingora/completion_witness.rs), [socket boundaries](../../crates/gateway-core/tests/gateway_lifecycle/downstream_completion.rs) | H1 framing/flush and H2 END_STREAM/flush establish only the request's local hop. Queue admission, another stream and client reads cannot substitute for this fact; model terminals and partial history retain separate proof |
| Native reasoning-history projection | [Ingress shape owner](../../crates/gateway/src/adapters/responses_options.rs), [reasoning-extension cases](../../crates/gateway/src/adapters/tests/reasoning_extensions.rs) | Known plaintext and opaque reasoning keep declared projection/loss accounting; unknown fields remain native-only before Replay and cannot authorize prefix reuse or cleanup |
| Switch Responses reasoning sources | [Delivered reasoning evidence and stateless replay](../../crates/gateway/src/responses_reasoning.rs), [Local/Redis fingerprint store](../../crates/gateway/src/responses_reasoning/store.rs), [two-Gateway HTTP handoff](../../crates/gateway/src/shared_redis/native_tests/reasoning_journey.rs), [candidate request projection](../../crates/gateway/src/adapters/request/native.rs), [bidirectional listener regression](../../tools/e2e-harness/tests/p0_gateway_runtime/responses_reasoning_switch.rs) | A confirmed source change omits foreign ciphertext or the foreign reference ID while preserving portable history and same-source state. Codex compaction uses the same source scope without entering decision history. A stateless OpenAI candidate on a mixed-source Plan can also replay an older plaintext summary without its unresolved reference. |
| Decision and competence attribution | [Decision observation map](decision-foundation.md#observation-and-public-consumers) | Attribute scores to the stage that actually ran, with its frozen category/group/candidate and rubric |

Web and Desktop observation views use the shared bounded
[`observation reader`](../../apps/desktop/src/features/observation-client.ts).
It opts into typed failures and retries reader-busy results once, releasing its
slot during backoff. Views cancel superseded reads and fence stale results.
The option is part of the request digest; default v2 callers keep their released
error shape and canonical bytes.

The complete-source [snapshot publisher](../../crates/local-storage/src/backup/source_snapshot.rs)
uses the platform's unpublished-copy flush on macOS, followed by the existing full
directory and manifest publication barriers. It retains the complete independent
copy and verification; key/journal durability and old recovery formats are unchanged.

## Changing boundaries

Native grant admission belongs to
[`Control capability registration`](../../crates/local-storage/src/control/capability_registration.rs)
and the daemon's [protected exchange](../../crates/daemon/src/control/protected_exchange.rs).
Its launcher-only connection retains the admitted Control identity and startup owner;
unrelated Runtime/Secrets reads do not participate in grant admission.
The [Desktop channel](../../apps/desktop/src-tauri/src/bootstrap/channel.rs) distinguishes
an exact unregistered busy reply from lost framing; success still follows durable
registration, and recovery never replays the original business request. Representative
cases cover [writer admission](../../crates/local-storage/src/control/capability_registration/tests.rs)
and [native channel synchronization](../../apps/desktop/src-tauri/src/bootstrap/busy_tests.rs).

Compact Observation format admission and fresh-generation initialization belong to
[`store/upgrade`](../../crates/observation/src/store/upgrade.rs) and the
[`store` factory](../../crates/observation/src/store/mod.rs); complete original-source
preservation remains in the existing
[startup coordinator](../../crates/local-storage/src/migrations/observation_source.rs).
Core-only snapshots explicitly exclude compatible live Observation in
[`source_snapshot`](../../crates/local-storage/src/backup/source_snapshot.rs);
its format tests and [production Core upgrade regression](../../crates/daemon/src/control/runtime/history_cutover_tests.rs)
cover in-place history and attribution, recovery scope and legacy verification.
The [SQLite snapshot writer](../../crates/local-storage/src/backup/mod.rs) preserves
the original schema cookie before publishing its copy so restored locator proofs remain valid.
Archiving completed batches changes location without rehashing historical contents.
[Successful-upgrade cleanup](../../crates/local-storage/src/backup/cleanup.rs) is
armed only after role-all Control and Gateway readiness and reuses the Observation
maintenance hook. It retires owned recovery namespaces, then uses the platform
identity-bound directory cursor for bounded resumable deletion. Failed startup
retains recovery material; compatible active history is never traversed.
Recovery-package retirement also binds the running target image: macOS validates
the opened file against the [main Mach-O vnode](../../crates/platform/src/private_fs/running_image.rs)
so hot installation cannot let an old process retire its successor's recovery package.
The shared read-only preflight also reports Core recovery workspace so the existing
Unix/Windows installation handoff retains the matching old package for that boundary.
The [sealed-source publisher](../../crates/local-storage/src/backup/source_snapshot/seal.rs)
uses same-filesystem directory publication without traversing historical contents.
The optional capacity threshold uses the
[existing maintenance lifecycle](../../crates/observation/src/maintenance.rs) and
[bounded retirement owner](../../crates/observation/src/store/capacity.rs).
Exact workspace/request indexes bound payload, link and native-root cleanup even
when the selected request has no remaining rows; [request-key regressions](../../crates/observation/src/store/capacity/request_index_tests.rs)
cover unrelated history, current-store reopen and resumable committed cleanup.
Background orphan discovery uses a bounded keyset scan in
[`store/blob_gc`](../../crates/observation/src/store/blob_gc.rs); deletion authority
remains with the existing transactional reference recheck in
[`store/retention`](../../crates/observation/src/store/retention.rs).
Representative scenarios cover
[format admission](../../crates/observation/src/store/upgrade/tests.rs),
[interrupted sealing](../../crates/local-storage/src/backup/source_snapshot/seal/tests.rs),
[production startup/restart](../../crates/daemon/src/control/runtime/history_cutover_tests.rs),
and [shared survivors and rollback](../../crates/observation/src/store/capacity/tests.rs).
Operating and recovery details are in the
[Observation guide](../../crates/observation/README.md#compact-storage-and-capacity-retention).

Windows process defaults and private handle validation belong to
[native security](../../crates/platform/src/windows/security.rs), with suspended-child
initialization in the [Job launcher](../../crates/platform/src/windows/job.rs).
The [CPA private-object leaf](../../crates/cpa-bridge/src/windows_private.rs) uses those
primitives for managed files. The [borrowed native reader](../../crates/cpa-bridge/src/borrowed_native_windows.rs)
retains external file identity and permission facts through access-lease admission;
it preserves readable native ACLs instead of adopting managed-file permissions.
Follow these owners for elevated-account defaults or third-party file creation.
The [Windows Apps registration exporter](../../crates/platform/src/windows/shell_registration.rs)
admits a controlled `reg.exe` export under a held private temporary directory;
the existing child Job gives that process private user-SID defaults. Its explicit
environment binds both temporary-directory variables to the same private stage,
so standard-user export never depends on the Windows-directory scratch fallback. It
then publishes complete bytes with protected private permissions. A repeated
preparation must match the retained export; changed material is preserved and
refused. Unpublished system output never occupies a final recovery filename.
Native client gates select the installed, pinned producer through
[Windows acceptance](../../scripts/windows-headless-ci.ps1). Ordinary Agent
recipes and official Qoder account recipes have separate inventories; the latter
borrow an explicitly prepared private profile and never obtain account authority
from pull-request environment secrets.
Stopped Windows source snapshots preserve native permissions through
[streamed backup copying](../../crates/local-storage/src/backup/source_snapshot.rs)
and the [durable stage owner](../../crates/platform/src/durable.rs); the
[native descriptor owner](../../crates/platform/src/windows/file_security.rs)
restores creation-recomputed DACL control on the unpublished held stage before
exact permission verification. Native artifact
activation uses a sealed-file transition; it does not reopen read-only payloads
for data writes or clear a target's attributes before replacement.
Windows Agent configuration and restoration reads share the
[artifact snapshot reader](../../crates/local-storage/src/control/native_permissions.rs).
Its [read lease](../../crates/platform/src/windows/read_lease.rs) retains all
reparse-free ancestors and the regular file while bounded bytes, native identity
and permissions are checked. Native targets keep their existing size limits and
borrowed ACLs; private restore files additionally require their private owner.
Worker New and Continue compare ordinary and verbatim directory spellings through
the existing [native workspace identity](../../crates/daemon/src/delegation/profile/native_context.rs).
The [managed profile](../../crates/daemon/src/delegation/installation.rs) and
[retained root reader](../../crates/daemon/src/delegation/profile/materials.rs)
still require the recorded marker, volume/file identity and complete ancestry.

Keep a change with the owner that can enforce it. Extend a native leaf for a real
ecosystem difference; reuse settings, admission, lifecycle and observation owners.
Built-in decision models and custom branches are implemented in the
[decision map](decision-foundation.md); tool selection remains protocol-only.

Before extracting or consolidating code, identify the user scenario, state owner
and unique failure assertions. Keep recovery, cancellation, authorization and
foreign-file preservation tests. Assign shared contracts and generated registries
to one convergence owner. Use the [test map](testing.md) to select evidence; neither
file size nor test churn alone justifies another abstraction or a broad rewrite.

Trial cost reads use the internal admitted `TrustCostScopeV1`, joining retained analysis stage identity to Plan/revision/category/group before calling the shared per-attempt comparison engine. [Evidence-gap scenarios](../../crates/observation/src/store/tests/trust_cost_tests.rs) distinguish partial history from conflicting membership, pending projections from unresolved turns, and conservative coverage from paired subtotals. They preserve the general value query and frozen settlement contracts. The [Desktop timeline](../../apps/desktop/src/features/RoutingTimeline.tsx) reconciles absorbed provisional rows using returned request membership; [focused presentation checks](../../apps/desktop/tests/v3/visual/new-model-trial-active.mjs) cover selection, actual focus transfer without stealing focus, and partial monetary subtotals. Live timeline transition presentation adapts the same endpoint/time membership and classifier used by retained analysis; cache mutexes cover only taking and returning snapshots, never SQL or projection. [Real reader exhaustion](../../crates/daemon/src/control/runtime_timeline_retry_tests.rs) and [CLI follow](../../crates/cli/tests/routing_timeline_follow.rs) verify the structured failure boundary and retry recovery.

Desktop [cost selection](../../apps/desktop/src/features/trust/cost-presentation.ts) interprets the existing trust comparison once for the cost card and evidence tiles, while [estimate formatting](../../apps/desktop/src/features/estimate-money.ts) is shared with the timeline. These presentation owners preserve exact values, full-scope bounds and unknowns without changing the backend valuation or the separate active-revision suggestion cohort.

[Session detail](../../apps/desktop/src/features/Sessions.tsx) separately refreshes
the selected summary and visible unresolved excerpts; turn-fact digests do not
describe body availability. [Live refresh scenarios](../../apps/desktop/tests/v3/visual/session-live-refresh-active.mjs)
cover delayed content, stale responses and cleanup. Current summary visibility and
successful cleanup govern cached titles and request excerpts even when cleanup
removes every catalog row; new requests do not revive cleared request content.
[Timeline presentation scenarios](../../apps/desktop/tests/v3/visual/timeline-presentation-active.mjs)
cover exact assessment identities, transient-read recovery and fixed-label geometry.
The [transition adapter](../../crates/observation/src/query_v2/routing_timeline/transitions.rs)
coalesces only redundant intermediate comparisons proven by the same completed
turn endpoints; shared retained-analysis classification and recorded facts remain authoritative.

### Complete official data and saved default intent

The [feed service](../../crates/daemon/src/model_feed) owns complete snapshot selection,
semantic/publication floors and retrieval. [Admission](../../crates/integrations/src/model_feed)
qualifies installed execution without discarding descriptive records. The shared
[capability resolver](../../crates/integrations/src/compute/defaults.rs) joins custom/follow-metadata intent
and exact current endpoint/product facts. Its [API projection](../../crates/integrations/src/compute/defaults/api_capabilities.rs)
selects interface-specific bindings and independent input limits; [candidate consumer scenarios](../../crates/daemon/src/control/runtime/candidate_execution_tests/api_reasoning_defaults.rs)
verify saved multi-interface tool fidelity and input/output/total budgets. [Price projection](../../crates/daemon/src/control/runtime/prices/official.rs)
uses the same scope with the existing valuation engine. [Source preference persistence](../../crates/local-storage/src/control/compute/management/defaults.rs)
shares source revisions, effect activation and compensation. The [metadata query owner](../../crates/daemon/src/control/runtime/model_feed/metadata.rs)
and [removal preview](../../crates/daemon/src/control/runtime/model_feed/removal.rs) provide bounded
complete reads. The [Desktop directory](../../apps/desktop/src/features/model-feed/ModelMetadataDirectory.tsx)
keeps field inference visible and loads source/rule details against that same captured
snapshot. The [capability editor](../../apps/desktop/src/features/model-feed/ModelDefaultsEditor.tsx)
presents Custom/Follow choices, with [native fields](../../apps/desktop/src/features/model-feed/ModelCapabilityInput.tsx)
editing the custom draft before the ordinary source-default save. The [feed producer](../../tools/release-facts/src/feed.rs) checks embedded
semantic identity against HEAD and the supplied baseline before release gating.
Hosts use product-session; published execution remains in its existing owner.

The [routing input fence](../../crates/local-storage/src/control/read_stamp.rs) advances with relevant local configuration writes, including external SQLite writers. Its [schema guards](../../crates/local-storage/src/migrations/routing_read_v32.rs) exclude native read grants and cursors. Routing still revalidates the actual CPA batch and current catalog identity.

### Key spending authority

[Key allowance policy](../../crates/domain/src/compute/management/key_budget.rs)
wraps source saves without changing released source bytes. The
[indexed Control ledger](../../crates/local-storage/src/control/key_budgets.rs)
reserves before forwarding and settles captured protocol usage independently of
observation delivery. Ordinary inference leases carry that authority, so
existing published routes obey current limits. Decision calls and tests can
reuse the credential through a separate lease without inference spending
authority; retained ledger history is unchanged.
Unknown prices allow requests and retain explicitly unpriced pending records;
known allowance exhaustion still follows Key order. Saved-Key probes without a
complete quote use the same unpriced policy at the
[native check boundary](../../crates/daemon/src/control/runtime/model_connections/network_checks.rs).
The [shared form](../../apps/desktop/src/features/key-budgets/KeyBudgetEditor.tsx)
serves Key management and subscription/API setup; its
[calendar controls](../../apps/desktop/src/features/key-budgets/BudgetRenewalFields.tsx)
edit the recurring rule for the selected period while retaining untouched saved anchors.
Missing prices can be completed
in the [four-rate editor](../../apps/desktop/src/features/model-reference/PriceEditor.tsx);
Native API presentation retains editable usage contexts, including bound budget
currencies, without deriving prices from allowance amounts. See the
[credential contract](../../issue-spec/specs/credential-pools/spec.md) and
[real Gateway scenario](../../crates/daemon/tests/support/key_budget_product.py).
