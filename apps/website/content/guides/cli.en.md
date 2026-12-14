# HiRoute CLI

**Every management and task operation in the HiRoute UI is also available through the CLI.** Both connect to the same HiRoute service and share configuration, tasks and execution records. Start in the UI and continue in the CLI, or inspect an Agent’s CLI changes in the UI. **For the fastest start, enable the built-in management Skill and let an Agent operate the CLI.**

<aside class="agent-guide" id="agent-cli" aria-label="Instructions for your Agent">
<div class="agent-guide-heading"><strong>Let your Agent use this guide</strong></div>

Copy these instructions into your Agent conversation and describe what you want to do. They include documentation links, built-in Skill setup and CLI pointers.

<details class="agent-guide-preview">
<summary>Preview the instructions</summary>

```text
Read the documentation below, then use the HiRoute CLI to carry out my goal for “HiRoute CLI.” Use the goal from our conversation and ask only for missing information you need.

Page documentation: https://hiroute.ai/en/docs/cli/
CLI reference: https://hiroute.ai/en/docs/cli/

Use the built-in HiRoute management Skill. If it is not enabled, guide me through “Agent → HiRoute management → Enable”: https://hiroute.ai/en/docs/#management-skill
For task delegation, use the built-in delegation Skill. If needed, guide me through “Agent → Task routing → Enable” and follow the installed Skill: https://hiroute.ai/en/docs/task-routing/#delegation-skill

Command pointers (choose only what the goal needs; prefix each with hiroute):
- Home status and setup guidance: system status · quickstart
- Models and connection settings: compute · prices · decision connections
- Check what blocks decision model removal: decision removal preview
- Smart routes: routing options / list / show / preview / apply
- Agent model routes and built-in Skills: agents connect preview / apply / status · agents restore
- Delegated tasks and history: worker plans / exec / list / status / result / continue / cancel
- Sessions, model performance and usage: sessions · observation plan-quality · observation plan-trust · value show
- Enterprise capture metadata: sessions status --tier1-loss / --tier2-coverage

The UI and CLI connect to the same HiRoute service and share configuration and execution records. Inspect and reuse existing state. Get exact parameters from the installed command’s --help and hiroute schema show --command-id COMMAND_ID --include-schema. Follow the built-in Skill for the required preview, apply and verification, then report the result.
```

</details>
</aside>

<h2 id="built-in-skills">Enable the built-in Skills in the product first</h2>

| What you want the Agent to do | Where to enable it |
| --- | --- |
| Configure models, routes and Agents; inspect execution records | “Agent → Select your usual Agent → HiRoute management → Enable” |
| Hand work to another model × harness | “Agent → Select your main Agent → Task routing → Enable”; choose when to delegate and complete the Skill check |

Once enabled, tell the Agent your goal. The Skills shipped with HiRoute provide the management and delegation workflows. Management, task routing and model routing can be enabled independently. See the illustrated steps for [management](/en/docs/#management-skill) and [task routing](/en/docs/task-routing/#delegation-skill).

Each guide offers copyable Agent instructions with documentation links and CLI pointers: [Quickstart](/en/docs/#agent-cli), [Connect models](/en/docs/models/#agent-cli), [Try a new model](/en/docs/model-trial/#agent-cli), [Model routing](/en/docs/model-routing/#agent-cli) and [Agent routing](/en/docs/task-routing/#agent-cli).

## Install and inspect the CLI

- macOS Desktop: open Settings → CLI → Terminal entry and select Install.
- Windows Desktop: the current-user installer includes the CLI and offers to add its entry to PATH. See [Windows installation](/en/docs/install-windows/), then open a new terminal.
- Linux: follow [Linux Web UI and CLI installation](/en/docs/install-linux/) to use the website's one-line installer, then start the service explicitly.

If the entry directory is not on PATH, add this line to your shell configuration and open a new terminal:

```sh
export PATH="$HOME/.local/bin:$PATH"
```

Inspect the entry and released commands:

```sh
hiroute --help
hiroute schema list --output json
hiroute schema show --command-id worker.exec --output json
```

The CLI entry and local-service availability are separate states. If a command reports that the service is unavailable, Desktop users should open the app. Standalone users should run `hiroute service status`, then `hiroute service start` when needed. The CLI never starts the service or replays a failed request automatically.

## CLI Quickstart: connect, inspect, and adjust

The same path works from a terminal or any Agent with the HiRoute management Skill. The caller can manage a different Agent; its own model need not use HiRoute. Model routing, management and task delegation remain independent.

```sh
hiroute quickstart
hiroute quickstart --context CONTEXT_ID --plan PLAN_ID
```

Quickstart is read-only: it shows the current service, exact targets, reusable sources/Plans, missing choices and next commands. It does not start a service, import credentials, save changes, restart an Agent or call a model. For a specific Hermes configuration, add `--hermes-root /ABSOLUTE/EFFECTIVE/ROOT`. Preserve a missing selected root; do not silently substitute another profile.

1. Reuse a saved source from `compute list`, or scan a connection point and explicitly prepare its credentials with `compute connection prepare`. Use `compute scan --request-stdin` with `{"schema":"hiroute.compute-scan-request/v2"}`; add the selected typed `native_target` for Hermes. The returned candidate contains its exact reference/revision and selectable models.
2. Preview the selected models, then save the generated request:

   ```sh
   hiroute compute connection preview --candidate CANDIDATE_REF --candidate-revision REV --all-selectable --apply-file source-apply.json
   hiroute compute connection apply --request-file source-apply.json
   ```

   Use repeated `--model-ref REF` for a subset. `--all-selectable` freezes concrete current refs; zero selectable models blocks saving. Preparation, save, provider checks and real native requests are different effects.
3. Select returned binding IDs with `routing options --request-stdin` and `{}`. Create a fixed route with `--mode fixed_model --model BINDING_ID`, or go directly to difficulty routing:

   ```sh
   hiroute routing preview --name 'Daily development' --purpose 'Routine and complex development' --mode smart_saving --economy ECONOMY_BINDING --primary PRIMARY_BINDING --decision local_rules --apply-file route-apply.json
   hiroute routing apply --request-file route-apply.json
   ```

   Replace all example IDs with current returned IDs. Repeat group flags for explicit order. Choose `--decision local_rules` or `--decision-service ID@REVISION` explicitly; an ordinary Chat model is not a decision-service connection. Shared backend defaults fill the editor. To change one choice, use `routing preview --plan PLAN_ID` with only that change and a new Apply file; other saved settings are preserved.
4. Run `agents connect preview --context CONTEXT_ID --plan PLAN_ID` with the native choices from `--help`, and add `--apply-file connect-apply.json`. Hermes requires an explicit protocol; Codex requires native-model/default choices; Claude requires selected presets; Qoder/Pi/DSH add entries without claiming a global default. `--management enable` and `--collaboration explicit|delegate_by_default` configure independent Skills; neither needs caller model routing. Review the result, then run `agents connect apply --request-file connect-apply.json`.
5. Inspect the Operation and `agents connect status --effective --context CONTEXT_ID --plan PLAN_ID`. Follow the returned native activation/selection guidance. Saved files do not prove loading, and a provider check does not prove the Agent used the route. Without consent for a model call, verification remains pending. A matching request identifies its route, actual model, outcome and reported usage only for that request/session. Unknown price is not zero cost.

Apply files are new private files, never overwritten, and contain exact requests and stable keys. Keep `submission.operation_lookup` for `operations find`, or replay the identical Apply file after uncertain delivery. Do not reconstruct a new request/key to retry accepted work. Rerun Quickstart to reuse completed steps. To restore only one capability, use `agents restore preview --context CONTEXT_ID --facet management_skill --apply-file restore-apply.json`, then `agents restore apply --request-file restore-apply.json`; `model` and `collaboration` select the other facets. Restore preserves unrelated data and may leave native loading/selection to the user.

Use family/leaf help for branches and `schema show --command-id routing.preview --include-schema` for complete installed definitions. The unflagged schema command remains a descriptor. JSON input and convenience flags are alternatives; `--apply-file` may accompany either supported Preview form. Desktop resident-service prerequisites must be completed through Desktop, not a fabricated CLI declaration.

Business output is one complete JSON document on stdout. Capture stderr separately and save the real exit code; an accepted Operation is not completed work. In a terminal tool that merges streams:

```sh
(
  hiroute quickstart > quickstart.stdout.json 2> quickstart.stderr.txt
  hiroute_exit=$?
  printf '%s\n' "$hiroute_exit" > quickstart.exit.txt
  exit "$hiroute_exit"
)
```

Read the whole JSON file, diagnostics and saved code separately. Never parse only the first line or use a later shell command's status. Exit 2 is invalid input; `--error-details` adds bounded field diagnostics. Keep personal notes outside the managed Skill file.

### Connect a decision service from the CLI

Run `hiroute decision connections options` before creating a connection to see installed presets and
saved connections. Reuse an explicitly selected saved `ID@REVISION`; a saved record is not a
connectivity test. Installed presets include Bailian Token Plan/workspace, OpenAI, OpenRouter and
TypeSafe, plus compatible connections and custom extensions. They describe integration defaults, not
current provider availability, account entitlement or price. Workspace/compatible entries require the
endpoint/model shown in their options; a compatible connection also needs an explicit
`--wire-protocol system_one|openai_decisions`. Ordinary Chat execution models are not decision
services. Local rules remain an explicit alternative.

A new connection with `--provider bailian-workspace` defaults to `decision-model`. Supply the full
Beijing or Singapore workspace URL ending in `/compatible-mode/v1/systemone` for the automatic
268,288-token window. Select `--model decision-model-preview` for the 65,536-token preview.
Token Plan uses the preview by default.

If you already connected the provider's API, reuse its keys instead of entering a credential again.
Find the connection with `decision sources list` and add `--source SOURCE_ID` when creating the
decision connection. Key or network changes in that API connection apply to later calls without
republishing:

```sh
hiroute decision sources list --output json
hiroute decision connections apply --id routing-decision --name 'Routing decision' --provider openai --source SOURCE_ID --apply-file decision-connection-apply.json
hiroute decision connections apply --request-file decision-connection-apply.json
hiroute decision connections test --service routing-decision@SAVED_REVISION
```

The context window follows the model metadata automatically; use `--context-window-tokens N` to set a
custom request window when needed.

Without a reusable API connection, a credential is a human step outside chat. In your own terminal on the HiRoute host (for example
an SSH session), run the following with a fresh non-secret candidate reference:

```sh
hiroute protected-input register --candidate CANDIDATE_REF --prompt --format bearer
```

Paste only the API key into the hidden prompt. HiRoute adds `Bearer` and returns registration
status. Never give a key to an Agent through chat or a terminal tool, arguments, environment or
ordinary JSON/files. Use `--format raw` for a custom full header value. Cancellation or no controlling
terminal saves no service. Tell the managing Agent only whether registration succeeded, then
continue with the same reference. Desktop's existing password field is also supported.

```sh
hiroute decision connections apply --id daily-decision --name 'Daily decisions' --provider typesafe --candidate CANDIDATE_REF --apply-file decision-apply.json
hiroute decision connections apply --request-file decision-apply.json
hiroute decision connections test --service daily-decision@SAVED_REVISION
hiroute routing preview --plan PLAN_ID --decision-service daily-decision@SAVED_REVISION --apply-file decision-route-apply.json
hiroute routing apply --request-file decision-route-apply.json
```

Choose the actual preset; provide `--endpoint` and `--model` where required. A custom connection
uses `--provider custom --endpoint URL` with a protected candidate and optional `--header NAME`,
or explicit `--no-auth`. New connections require an exact ID and name; edits use `--id` and preserve
omitted fields. Endpoint changes require new credential input or explicit custom no-auth. Review
each Preview and inspect its Operation; use the returned saved revision, not the placeholder.
The exact private Apply file and lookup identity support identical retry. Keep completed source/Plan
steps and release unused candidate references.

The explicit synthetic test may incur provider charges. Inspect `data.outcome` and `failure_code`:
a successful CLI query can report a failed connection test. Passing proves that probe, not semantic
quality, actual execution-model access or native loading. After publishing, verify the actual decision
source, execution group, model and outcome in matching requests. Manual model substitution does not
prove a complex decision. Empty custom keywords do not disable built-in local rules; report unmatched
natural tasks honestly. Include cancelled and transport-failed requests in results.

Before restoring or reconnecting the managing caller's own model route, establish independent native
access or an external operator handoff. A successful restore can revoke the grant still held by a
running process. Restored files do not prove reload; arrange continuation before that effect.

## Two command contracts

Discover Host management commands through root and family help:

```sh
hiroute --help
hiroute service --help
hiroute gateway --help
hiroute protected-input --help
```

Discover Application / Local Control commands through the Released schema and complete leaf help:

```sh
hiroute schema list --output json
hiroute schema show --command-id routing.apply --include-schema --output json
hiroute routing apply --help
```

Do not expect `schema list` to contain Host commands, and do not infer fields for the installed version from a website snippet.

## Manage models, routes, and Agents

The CLI supports the complete headless loop:

- Discover and inspect model sources with `compute scan/list/show`; check and save connections with `compute connection options/test/preview/apply/authorize`.
- Inspect candidate model capabilities with `models show`.
- Manage saved decision model or custom extension revisions with `decision connections options/list/apply/test`, and list reusable API connections with `decision sources list`. The original `decision services list/apply/test` remains available.
- Create, update, and publish smart routes with `routing options/list/show/preview/apply`.
- Discover local Agents with `agents scan/list/check`; connect with `agents connect preview/apply/status` and recover with `agents restore preview/apply`.
- If a write response is lost or uncertain, query the operation in its original idempotency domain with `operations find/get`.

Configuration writes preview first, then apply with the complete request, preview digest, exact revisions, and idempotency key. Models, routes, and Agents use their own `preview/apply` commands. Decision connections use the same `apply` command for both preview and save. Pass passwords and API keys through `protected-input`, never through ordinary JSON, arguments, or logs. Obtain exact fields from the matching `schema show`, `options`, and leaf `--help`.

## Manage decision connections

Before removing a decision model, inspect its saved revision with `decision connections list` and check active references with `decision removal preview`. Follow the installed schema and leaf help. Update any routes or drafts shown as blockers, then preview the removal again before applying it. Existing history remains available for review. The [CLI reference](https://github.com/higress-group/HiRoute/blob/main/docs/standalone-cli.md) describes the preview and apply requests.

Desktop manages these connections under Models → Decision models. In the CLI, `decision connections list/apply/test` manages decision connections, including reused API connections, protocols and context windows; see Connect a decision service from the CLI above. The original `decision services` commands keep their original request format, and existing connections and published snapshots stay readable. Built-in decision models and custom extensions are independent of general models that execute tasks. The `decision services` request format works as follows:

```sh
hiroute decision services list --output json
hiroute schema show --command-id decision.services.apply --output json
hiroute decision services apply --help
hiroute decision services apply --request-stdin --output json < decision-preview-request.json
hiroute decision services apply --request-stdin --output json < decision-apply-request.json
hiroute decision services test --request-stdin --output json < decision-test-request.json
```

There is no separate `decision services preview` command. The first `apply` accepts `{schema_version, spec}` and only previews. To save, send the same `schema_version`, returned `data.normalized_spec`, `accept_digest` from `data.change_digest`, exact `data.expected_revisions`, and a stable idempotency key. `spec.desired_state` contains the connection ID, `expected_revision`, complete `service`, and a protected `input_slot` when supplying a new credential. `service: null` deletes an unreferenced connection.

The list returns each connection's latest revision. A route selects a complete saved revision, checked by ID, revision, and content; historical revisions remain publishable. Difficulty routing uses editor `smart.classifier` and `smart.judgment`. Custom branches uses `branch_routing.classifier`, plan `branch_routing.judgment`, and each branch's regular `candidates`, `primary_candidates` (an empty array when no primary group is configured), and optional complete `judgment` override. An omitted override follows the plan; copying the whole set makes it independent, and clearing it restores defaults.

Saving r2 does not change a route pinned to r1. Select the new revision and publish through `routing preview/apply`. A test request uses `hiroute.classifier-decision-test/v1` with `classifier: {kind: "decision_service", service: <complete saved revision>}`. It sends fixed synthetic input to that exact connection revision, reads no real conversation, and produces no quality sample. Check `data.outcome` and `data.failure_code`; command success alone does not mean the test passed.

Custom extensions implement the [Custom extension API](/en/docs/decision-api/). See [Connect decision models](/en/docs/decision-extensions/) for built-in provider configuration and interface mapping. The optional [self-hosted Jev reference extension](/en/docs/jev-decider/) provides deployment examples. See [Use smart model routing](/en/docs/model-routing/) for the Desktop configuration steps.

## Inspect sessions and runtime performance

```sh
hiroute sessions list --include-unlinked --limit 50 --output json
hiroute sessions show <SESSION_ID> --output json
hiroute sessions receipt <RECEIPT_ID> --output json
hiroute sessions status --output json
hiroute sessions status --tier1-loss --output json
hiroute sessions status --tier2-coverage --output json
hiroute value show --routing <PLAN_ID> --session <SESSION_ID> --output json
hiroute observation plan-quality samples --plan-id <PLAN_ID> --output json
hiroute observation plan-quality samples --session-id <SESSION_ID> --limit 50 --output json
```

Session queries return facts and a timeline by default, not conversation bodies. A receipt reports the actual route, model, and upstream-reported tokens. When no trustworthy price evidence exists, monetary value remains unknown instead of being fabricated as zero.

Enterprise management exposes retained Tier 1 loss alerts with `sessions status --tier1-loss`. Each stream identifies its original producer epoch and PVC and includes its durable watermark, declarations and current alerts. An `exact` alert gives missing stream sequence ranges and their total count. A `possible_tail` alert records an uncertain tail with an unknown count and upper bound. Recovered ordinary records can shrink or clear exact alerts while the original declarations remain available for audit. Supplier usage and fees need independent upstream evidence.

When `data.next` is present, save `{"view":"tier1_loss_alerts","after":<data.next>}` as `tier1-loss-page.json` and run `hiroute sessions status --request-file tier1-loss-page.json --output json` to continue. Read every page and retain its `control_epoch`. A stream with `detail` continues across pages. Append its declarations and ranges at the returned offsets. Its `exact.count` is the total for the stream and can repeat on later pages. Restart the read if the producer's alert projection or accounting epoch changes during that continuation. The same request can be supplied with `--request-stdin`. `hiroute schema show --command-id sessions.status --include-schema --output json` describes the status views.

Enterprise management's `sessions status --tier2-coverage` reads Tier 2
`accounted_prefix` coverage metadata for the service's current workspace and
accounting epoch. It returns the frozen `hiroute.observation.tier2-coverage/v1`
report directly, without conversation bodies. Received records and explicitly
declared losses are separate counts; unknown gaps or an uncertain tail keep
`coverage_ratio` null. These counts do not measure supplier tokens or fees.
The ordinary Local adapter reports this management-only view as unavailable.

The flag uses the default limit of 100 streams. To request 1–200 streams, save
`{"view":"tier2_coverage","limit":200}` as `tier2-coverage.json` and run
`hiroute sessions status --request-file tier2-coverage.json --output json`;
`--request-stdin` accepts the same strict request. No `--limit` human option,
workspace, epoch, time or cursor override is accepted. `truncated` and
`gaps_truncated` indicate bounded output; the report has no continuation cursor.
Select one status view or one JSON input source per command. The default
`sessions status` summary and Tier 1 continuation remain unchanged.

`observation plan-quality samples` requires at least a plan or session scope and returns the stage facts used by runtime performance. `branch_execution` records the actual task branch, model group, candidate position, and judgment policy at execution. The turn's selection reason and later stage assessment are stored separately. Use `--competence below-floor|meets-floor` to compare with the saved competence floor, or `--unrated` for missing or partial scores; unrated is not zero. Use the returned cursor for more pages. This query calls no model and returns no protected conversation bodies.

## Discover executors and plans

```sh
hiroute worker executors
hiroute worker plans
```

`worker executors` lists execution agents and their availability on this device. `worker plans` lists every published plan that allows task delegation on this service. Choose an agent that passes dependency checks and use the returned plan ID, not its display name.

## Start a task

```sh
hiroute worker exec \
  --plan <PLAN_ID> \
  --cwd /absolute/path/to/project \
  --title "Investigate failing tests" \
  --submission-key my-check-001 \
  -- "Find the cause, propose the smallest fix, and run the relevant checks"
```

Supply exactly one input source: text after `--`, a `--file`, or standard input. `--cwd` is converted to an absolute path, but it is not directory authorization or a concurrency lock.

After submission, `exec` waits up to 30 seconds for the task's next progress, then returns the current state; if the task has already succeeded, the result is included. Set this wait to 1–30 seconds with `--wait-timeout`, or return right after submission with `--no-wait`. `--run-timeout` limits the task's own run time, from 1 to 86400 seconds, with a default of 3600. Delegated tasks run with the `approve-all` permission policy, without per-tool approval.

`--submission-key` is a caller-selected idempotency key. If a connection or process interruption leaves acceptance uncertain, keep the same key and query it. Do not generate a new key and retry blindly:

```sh
hiroute worker status --submission my-check-001 --operation start
```

## Read progress and results

Use the run ID returned at admission:

```sh
hiroute worker status --run <RUN_ID>
hiroute worker wait --run <RUN_ID>
hiroute worker result --run <RUN_ID>
```

`status` returns immediately. `wait` blocks until the run finishes and includes saved result text on success when available. An Agent can run it in a background terminal that notifies on exit.

`--wait-timeout SECONDS` sets a total budget of 1 to 30 seconds, including result retrieval. If the budget expires while the run is still pending, `wait` returns the latest observed state. If success is already known, it returns that state even when the result text is unavailable or the budget expires while fetching it. Use `--after-revision N` for one progress observation, with a 30-second default. Timing out or interrupting `wait` leaves the task running.

`result` supports offset and maximum-byte options for paging through a large result.

## Continue or cancel

Continuation requires both the task ID and its exact latest run ID:

```sh
hiroute worker continue \
  --task <TASK_ID> \
  --expected-latest-run <RUN_ID> \
  --submission-key my-check-002 \
  -- "Finish the fix based on the test result"
```

Cancel one exact run:

```sh
hiroute worker cancel --run <RUN_ID> --reason user-requested
```

Cancellation does not undo files or external effects already produced.

## Machine-readable output

Management business commands default to JSON and accept JSON output. Worker commands support their documented `text|json|quiet` modes and normally default to text; use `--output json` for automation. Check each installed leaf help for its actual modes. `schema show --include-schema` adds full definitions for supported management commands; the unflagged form is a descriptor.

CLI and daemon accept only the currently Released business commands and continue to reject Planned commands. Automation should discover the runtime schema instead of hard-coding the command count or unreleased capabilities.

## Recover the complete Plan configuration

Before modifying an existing Plan, retain its complete successful read in a fresh private file:

```sh
(umask 077; set -C; hiroute routing show PLAN_ID --output json > /ABS/plan-before.json)
```

Check the actual exit code and whole response. Before applying a change, provide the user with
recovery commands populated with the installed CLI's absolute path, real Plan ID and unique absolute
files. The commands remain usable from an independent terminal if the managing Agent cannot continue:

```sh
hiroute routing preview --plan PLAN_ID --restore-from /ABS/plan-before.json --apply-file /ABS/restore-apply.json
hiroute routing apply --request-file /ABS/restore-apply.json
hiroute routing show PLAN_ID --output json
```

The first command only previews: it reads the saved public response, uses the current head revision
and existing complete editor projection, and prepares the normal exact Apply file. Do not combine
`--restore-from` with individual edit flags or typed request input. Invalid, unsuccessful or
different-target responses are rejected. Missing dependencies and revision conflicts stay explicit.
After uncertain delivery, inspect/replay the same Apply; a certainly stale request needs a fresh
Preview and new file. Never bypass revision checks.

Compare every restored `data.desired` field, including candidate order/reasoning, decision service and
judgment, context/limits, requirements, mode/delegation/work, plus the alias. Revision/publication
numbers advance. Replacing a candidate can select role defaults; choosing its old model again does
not restore custom reasoning. Sources, credentials and native Agent facets retain their own recovery
owners: a saved Plan response is not a whole-installation backup.

For native settings provide the matching concrete `agents restore preview --context ... --facet ...
--apply-file ...` and `agents restore apply --request-file ...` commands, with actual native-root or
selection flags and the owned restore reference. Arrange independent access before a restore/reconnect
can revoke the caller's grant. Native loading/selection remains a separate reported action.

## Analyze historical conversations and estimated API savings

For a task-oriented walkthrough with copyable Agent instructions, see [Review model routing and tune decision prompts and trust](/en/docs/optimize-model-routing/).

The installed CLI uses the authenticated same-OS-user Local Control socket. Explicit content and search reads do not need a separate Desktop-created read grant. A supplied grant is still validated; a model Gateway key grants no management access. Start with:

```sh
hiroute sessions list --include-unlinked --limit 50 --output json
hiroute sessions show SESSION_ID --content messages-and-tools --output json
hiroute sessions receipt RECEIPT_ID --output json
hiroute observation plan-quality samples --plan-id PLAN_ID --output json
```

Use returned IDs. For bounded request details, `schema show --command-id sessions.show --include-schema` describes the existing V2 timeline, catalog, ancestry and content queries. `sessions list --request-file QUERY_JSON` supports V2 search/session_search; `sessions receipt --request-file QUERY_JSON` supports request facts. Follow `next_cursor` with the same time/filter scope. Correlate task text and tool/answer history with decision source, simple probability/threshold, selected group, competence assessment, actual model/reasoning and publication. Missing capture, expired data and pending indexes are coverage gaps. Review proposed policy changes and retain the complete recovery commands above before applying them.

Coding Plan/subscription payments are separate from API-equivalent value. Choose an actual reference Binding, normally the Plan primary model, and a currency:

```sh
hiroute value show --routing PLAN_ID --period 7d --basis api-equivalent --reference-binding PRIMARY_BINDING --currency CNY --output json
```

This opt-in view values recorded usage with **current source-specific API-equivalent prices**, including observed retry attempts. It reports the reference and price provenance, evaluation time, routed/reference estimates and signed estimated savings. It does not rewrite frozen historical receipts or establish equal output/quality, a subscription bill or cash savings. Partial/unknown totals stay null; paired subtotals explicitly count their complete comparable requests. Negative savings remain negative. Retention and unpriced/missing usage reduce coverage; narrow a large interval if the bounded query is unavailable. Day grouping is unavailable in this view. Ordinary `value show` retains its historical meaning.

For missing rates, read the installed `prices.effective` and `prices.override.preview` schemas. Query the exact Binding locator with currency and `valuation_kind: "api_equivalent"`; copy the returned `edit_context` revisions into a price Preview. Manual `rates` use integer currency micros per million tokens, with separate input/output/cache rates. Use verified prices or ask for these non-secret values; do not invent them. Apply the exact returned spec/digest/revisions with one retained key. Before changing a price, retain its prior setting and give fully populated price-restore Preview/Apply commands; `follow_catalog` restores catalog lookup when no manual override existed. API-equivalent prices can be set for subscriptions without changing their entitlement or ordinary billing class. Free, subscription, paid and unknown remain distinct.

When cache creation is charged at the ordinary input rate, set its reference rate equal to input. The amount then does not depend on an unreported input/creation split; HiRoute can combine equal-rate calculation buckets without filling or rewriting recorded usage. Different rates still require the missing count.

Custom extensions return category and group directly. Their route editor hides HiRoute thresholds and rubrics while retaining parked edits; optional scores are observation-only.
