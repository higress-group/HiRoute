---
name: hiroute-management
description: Manage HiRoute through the installed CLI.
metadata:
  schema: hiroute.management-skill/v1
  access: local-user
---

<!-- Managed by HiRoute standalone installer -->

# HiRoute management

## Target and contracts

Resolve target ambiguity with quickstart/help and current context/Plan IDs. Hermes needs --hermes-root
/ABS/ROOT. Saved/loaded/selected/served differ. Install via Desktop Settings → CLI or standalone.
Agent → HiRoute management enables this Skill independently of model/delegation.
Keep one daemon; use status/doctor/bounded logs. version --output json and hirouted --version identify
their own build; missing compiled SHA is unknown.

Use family/leaf --help and schema show --command-id COMMAND --include-schema, or descriptor/leaf help.
Planned handlers are unavailable. Resolve IDs/revisions/choices from current results. Use --output json for business reads/writes. Capture complete stdout JSON, separate stderr and real exit. Never merge streams or parse only line one.
Exit 2 is input error; --error-details gives hints. Accepted is pending; query success can contain a failed Operation.

## Model access

Reuse compute list sources; otherwise compute scan --request-stdin with
`{"schema":"hiroute.compute-scan-request/v2"}` and selected Hermes native_target discovers endpoints.
Use refs/revisions, stable prepare_id and installed prepare schema; preparation rereads credentials privately.
Refs/catalogs prove no save/entitlement/inference; never patch native config.

Select all selectable models unless the user requests a subset:

```sh
hiroute compute connection preview --candidate CANDIDATE_REF --candidate-revision REV --all-selectable --apply-file source.json
hiroute compute connection apply --request-file source.json
```

--model-ref selects a nonempty subset, never a future wildcard. Drift needs fresh preparation. Secrets
use protected FD/candidates (FD >= 3) or the human terminal, never argv/env/ordinary JSON/files/chat.
Release unused refs; never replay uncertain one-use subscription callbacks.

Direct is default. compute network show/resolve never probes. Preview/Apply needs current
revisions/exact retry key; changes affect new requests. Inherit uses startup env. Subscriptions differ.
Read connection test-network/decision network test help. Tests may bill; inspect check/network/failure.
Route changes stale success; proxy auth never justifies Key replacement/disablement.

## Create or edit routing

routing options --request-stdin with `{}` gives IDs/defaults. Fixed uses --mode fixed_model
--model BINDING_ID. Difficulty routing keeps the smart_saving CLI identifier:

```sh
hiroute routing preview --name 'Routing' --purpose 'Route tasks' --mode smart_saving --economy ECONOMY_BINDING --primary PRIMARY_BINDING --decision local_rules --apply-file route.json
hiroute routing apply --request-file route.json
```

Repeat group flags for order. Choose local_rules or saved --decision-service ID@REVISION explicitly;
Chat is not the decision protocol. Edit with --plan PLAN_ID and requested fields/new file; omissions
remain. Judgment threshold/floor: integer thousandths, 0..1000.

### Complete Plan recovery

Save a private complete baseline before edits; check exit/response:

```sh
(umask 077; set -C; hiroute routing show PLAN_ID --output json > /ABS/before.json)
```

Fill **CLI absolute path, Plan ID and unique absolute files** before Apply; model names cannot restore defaults:

```sh
hiroute routing preview --plan PLAN_ID --restore-from /ABS/before.json --apply-file /ABS/restore.json
hiroute routing apply --request-file /ABS/restore.json
hiroute routing show PLAN_ID --output json
```

Compare order/reasoning, classifier/judgment, context/limits, requirements, mode, delegation/work and
alias in Preview/Operation. Restore advances head; never mix edits, copy revisions or substitute refs.
Later recovery needs fresh Preview/Apply; sources/credentials/Agent facets recover separately.

### Decision-service onboarding

decision services options lists saved ID@REVISION and provider/custom choices; presets prove no availability/test. Credentials need a human handoff **outside chat**: give a fresh non-secret
candidate ref and this command for the user's terminal:

```sh
hiroute protected-input register --candidate CANDIDATE_REF --prompt --format bearer
```

Never run the prompt in Agent tools. It reads a hidden bare key and adds Bearer; receive only status/ref.
Full headers use --format raw; no auth needs --no-auth. Cancel/missing terminal saves nothing;
restart needs fresh input/ref. Desktop/protected handles replace the terminal.

Read decision services apply help. Prepare --apply-file, review and apply --request-file; inspect Operation.
Run decision services test --service ID@SAVED_REVISION. Bind that revision via routing preview --plan
PLAN_ID --decision-service ID@REVISION and Apply. Edits use --id/requested fields; omissions remain.
Endpoint changes need explicit credentials/no-auth. Keep retry files; release refs. Inspect billed
data.outcome/failure_code; probes prove no quality/native loading.

Verify classifier/group/model/publication/reasoning and request outcomes. Swaps prove no complex-branch
coverage; empty keywords keep built-in rules. Report misses/cancellation/timeouts; transport failure is not delivery.

## Connect or restore Agent facets

Ensure independent caller continuity before restore/reconnect/grant edits; processes may retain old grants.
Unknown dependencies stay pending.

For unknown Codex/Claude Skill loading run agents check AGENT_ID --scope collaboration, then fresh
Preview. This native/local check makes no upstream call; failed prerequisites remain.

agents connect preview --context CONTEXT_ID --apply-file PATH takes requested facets: --plan PLAN_ID,
--management enable, --collaboration explicit|delegate_by_default. Omissions remain; management-only
needs no Plan/plugin. Delegation requires user intent/collaboration policy.

Keep model plugins on upgrades. Refresh with access_token=keep; reload/start native as needed.
Preserve other facets. Hermes needs exact root/protocol and Responses reasoning;
>=0.21.7 is recommended for replay, compatible older versions allowed. No unsolicited upgrade/patch/
thinking disable. Codex needs exact root/profile/native model. Preserve Claude presets. Qoder/Pi/DSH
entries claim no global default.

Check blockers/native prerequisites, Operation and:

```sh
hiroute agents connect status --effective --context CONTEXT_ID --plan PLAN_ID
```

Session selection can override config; no global IM switch is proved. Match target/request/publication/
model/outcome. Without loading/model-call consent verification stays pending.

Restore owned facets using retained refs; preserve foreign edits and caller continuity:

```sh
hiroute agents restore preview --context CONTEXT_ID --facet management_skill --apply-file restore.json
hiroute agents restore apply --request-file restore.json
```

Repeat --facet for model/collaboration. Fill root/selection flags; give native follow-up and inspect
conflicts. Backups prove no restoration/reload.

## Inspect enterprise loss alerts

Use `hiroute sessions status --tier1-loss --output json` and `sessions status --help`.
Page to END with `sessions status --request-file PATH` and
`{"view":"tier1_loss_alerts","after":<data.next>}`. Append partial details by offset, count each stream once,
restart stale cursors and replace alerts per identity on refresh. Retain workspace/control epoch, PVC,
producer identity, declarations and durable watermarks. Recovery can shrink exact ranges. `possible_tail`
has unknown count/bound. Reconcile requests, usage and fees against independent supplier evidence.

## Review competence and routing suggestions

Resolve authorized Plan/context:

```sh
hiroute observation plan-trust suggestions --output json
hiroute observation plan-trust --plan-id PLAN_ID --revision active --group-by model --output json
```

For selected Plans show revision, branch/model/reasoning, interval/cohort, scored/executed/session
counts and competence/coverage/protections. Distinguish partial/unscored/awaiting/unavailable; null is
not zero. Acceptance/no retry/low cost proves no competence; sparse scores justify no confidence.

Use branches.suggestion rules/counts, full active-revision evidence and post-announcement upward cohort;
windowed/latest samples are insufficient. Announcements prove no execution. Step up lowers threshold/
more Regular; step down raises it/more conservative. Replay estimates allocation without calls or new
Regular competence; keep backend policy.

Report pending/per-Plan failures using bounded reads below; never claim healthy emptiness.

### Ongoing follow-up

For requested monitoring verify scheduler/job, cadence/timezone and destination; default daily. Load
this Skill, absolute CLI/target/context/Plan IDs and fresh reports. Compare revision/model/reasoning/
cohort. Honor regular reports; otherwise notify changes/read gaps only. Unverified schedules need manual
reads. Keep notes elsewhere. Monitoring grants no edit authority.

## Analyze history and savings

Same-OS-user content/search needs no GUI ticket. --agent selects sealed collaboration; model keys grant
no management access. Check supplied grants. Start a scope:

```sh
hiroute value show --view summary --period 7d
hiroute value show --group-by session --order-by cost-desc --period 7d
hiroute sessions list --view switches --period 7d
hiroute sessions list --view conversations --period 7d --query TEXT
```

Disclose requested/effective bounds, timezone and clipping; civil days are service-local. Keep
analysis_scope for related/narrower reads without new time selectors. Search starts with --query TEXT;
changing keywords needs a new scope. Page unchanged view/filters/limit to END, not a presumed total:

```sh
hiroute sessions show SESSION_ID --view routing --analysis-scope TOKEN
hiroute sessions show SESSION_ID --view conversation --analysis-scope TOKEN
```

Request cost: value show --group-by request/--session; conversation --request reads one request.
Keep --analysis-scope across requests/compaction/follow-ups. Traffic/settlement/prices cannot change
pinned results; never silently refresh or compare cross-scope totals. Expiry/withdrawal/deletion or
authority changes need a fresh initial query; give its command.

Explain recorded model/reasoning/publication/decisions. Stages/key relay/fallback are not turn switches.
between_turn needs adjacent completed user turns; continuation_boundary can be mid-turn compression.
turn_context_reset/pending/unknown proves no adjacency. Missing lineage separates members; text proves
no link. Count requests/attempts once. For reference_only/partial use content_id/request_id, sessions.show
schema and V2 catalog/content pages with minimal excerpts. Exclude provider private state. sessions receipt
is immutable; plan-quality samples explain stages. Keep legacy list --include-unlinked --query and
show --content messages-and-tools. No database joins.

Show progress/coverage/stall for pending/index_unavailable. For timeout/reader_busy use bounded
error.observation_read/retry_after_ms retries, then disclose failure; narrow where allowed.
Missing/deleted/expired capture proves no routing error. Compare task/answer/tools with
classifier/group/probability/threshold/competence/reasoning before changes.

Rankings need no reference. Choose one currency/recorded valuation kind or --basis api-equivalent for
current prices. Summary defaults to that estimate and an unambiguous primary model; resolve returned
choices with real binding IDs. Separate currencies, valuation kinds and historical/current prices.
Unknown is not free/zero. Disclose highest-known-only rankings, missing coverage, signed paired savings
and unmeasured decision overhead. Use no percentage for zero denominators. Coding Plan API-equivalent
estimates prove neither cash savings nor quality.

Missing prices: prices effective needs Binding/currency/valuation_kind=api_equivalent. Use edit_context,
prices override preview and exact Apply/Operation with supported per-million-token rates. Never invent
prices/FX/usage. Keep complete before.setting and restore Preview/Apply; follow_catalog removes overrides.
Equal cache-creation/input rates retain measurement gaps. Re-estimation changes no entitlement/history.
Distinguish free/subscription/paid/unknown.

## Exact submission and scope

--apply-file creates private exact requests/keys without secrets/capabilities. Review effects; submit
submission.arguments and retain file/operation_lookup. Use the OS socket; never mint grants. Resolve
uncertainty with operations find/get or the **identical file/key**. Confirmed unaccepted stale input needs
fresh Preview. Reuse completed IDs. Honor scope/cancellation/quotas; keep authorization/notes outside
this Skill. Quickstart/status never call models.

## Worker and collaboration

worker exec needs no collaboration Skill; standing policy requires user intent.
Enable via routing preview --plan ID --delegation enable --worker-harness codex_cli --worker-protocol
responses --apply-file FILE, then routing apply --request-file FILE. New Plans need routing choices.

Harness/protocol required; absent work returns choices. Omit both to retain work.
--delegation disable retains work, stops delegation. Preview never publishes.

worker dependencies discover --harness codex_cli; worker dependencies select --request-stdin.
Use found tuples: expected_selection_revision = selection_revisions[].revision, not a CLI/package version.
Discovery installs nothing. exec: absolute cwd, text, stable key. Read executors/plans.
exec/continue: approve-all, no permission options. Keep submission/run IDs.
status is immediate. Run wait to completion in background with exit notification.
--wait-timeout SECONDS: 1 to 30 seconds total, including result reads.
--after-revision N observes once (default 30s). Timeout/interrupt leaves work running.
Replay identical request/key if uncertain; cancel only on request.

Policy: agents collaboration configure AGENT_ID --trigger explicit --preview; save without --preview,
with --idempotency-key KEY. explicit requires a request; delegate-by-default allows suitable scoped tasks.
hiroute-collaboration is independent of models/management. Read agents collaboration status AGENT_ID.
Remove via facet Restore; reload Skills in a fresh session. Never delegate recursively or for coordination/
status/result summaries.

## Listener and service changes

Publish Plans/settings via CLI/Operation; verify completion/effective readback. They apply live.
Handle native Agent selection/reload separately.

Read gateway show before set; acknowledge remote/wildcard risk. gateway set/recover owns listener restart;
recover restores the safe listener. Applied/ready proves no firewall/TLS.

Plan/settings/listener changes need no manual restart. For binary/environment restarts ensure independent
operator continuation if caller model access uses HiRoute. Model verification requires service status
local_control_ready=true, system status daemon=role_all/gateway=ready and gateway show ready=true.
Manager active/exit zero or sleep is insufficient; start is not autostart.
