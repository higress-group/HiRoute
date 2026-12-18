# Management model connectivity acceptance

This is the T21 integration handoff for an enterprise management process that
owns a `ClassifierDiagnosticPort`. T07 management assembly and T57 Pod acceptance
complete the deployed path. The local component checks use a synthetic upstream.
Record those checks as component evidence until the actual management entry has
been exercised in its Pod.

## Source and deployment identity

Set `EVIDENCE` to a private acceptance directory outside tracked source and create
it with `mkdir -p "$EVIDENCE"`. Record the tested source
commit, local patch if any, build command and result, executable digest, deployed
image digest and relevant feature flags. For each management and Gateway Pod,
retain its namespace, name, UID, container, image ID, restart count and diagnostic
boot. For example, with the deployment's exact values supplied by its owner,

```sh
git rev-parse HEAD > "$EVIDENCE/source-sha.txt"
kubectl --context "$CONTEXT" -n "$NAMESPACE" get pod "$MANAGEMENT_POD" \
  -o jsonpath='{.metadata.namespace}{"\t"}{.metadata.name}{"\t"}{.metadata.uid}{"\n"}{range .status.containerStatuses[*]}{.name}{"\t"}{.imageID}{"\t"}{.restartCount}{"\n"}{end}' \
  > "$EVIDENCE/management-pod-identity.txt"
kubectl --context "$CONTEXT" -n "$NAMESPACE" get pod "$GATEWAY_POD" \
  -o jsonpath='{.metadata.namespace}{"\t"}{.metadata.name}{"\t"}{.metadata.uid}{"\n"}{range .status.containerStatuses[*]}{.name}{"\t"}{.imageID}{"\t"}{.restartCount}{"\n"}{end}' \
  > "$EVIDENCE/gateway-pod-identity.txt"
```

Match each running image ID to its build receipt. For a T21 component build,
retain the supplied source patch and SHA-256 manifest alongside the base commit. Capture deployment configuration revision and the
selected provider, model, exact saved connection revision and configuration
digest. Keep credentials in the deployment's existing protected credential path.

## Run the independent host component check

The T21 evidence package supplies `run-host.sh`, `source.sha256`,
`deleted-source.txt` and `expected-tests.txt`. Invoke the script with the checkout
path on the execution host,

```sh
"$T21_EVIDENCE/run-host.sh" "$WORKTREE"
```

The script requires the frozen base HEAD, verifies every changed source digest
and deleted path, builds the daemon library tests with `--locked`, hashes the
selected test executable and runs `classifier_diagnostic::tests` with
`--nocapture`. It checks each required case and the complete passing count, then
rechecks source identity. Each invocation creates a private `host-*` directory
containing exact commands, stdout, stderr, exit codes, test binary digest and
`receipt.json`. Synthetic outbound and per-call span/wire observations printed
by the harness remain in those logs. This component run supplies the host test
entry while Pod acceptance remains assigned to T57.

## Management and role all probes

The actual `--role management` startup derives `ManagementProbeConfig` from the
existing `--management-sync-config` protection key and policy and installs the
adapter before opening Local Control and the console. Omitting that trusted
T07 configuration keeps management diagnostics unavailable. `role all` retains
its existing in-process authority and request behavior.

For management acceptance, use an authenticated administrator and a controlled
upstream. Save a Native decision connection through the normal management
entry, read back its service ID, revision and configuration digest, and check
that saving alone produced zero upstream calls. Leave that revision unpublished.
Record the active Gateway publication revision and digest, or its absence on a
fresh deployment.

Against the management process, run

```sh
hiroute decision connections test --service "$SERVICE_ID@$SERVICE_REVISION" --output json
```

Check the actual upstream call
and the diagnostic result for the selected saved revision. Its credential and
network route must come from the trusted workspace configuration for that
connection. Check that an unauthorized caller, a missing revision, a mismatched
digest or an unavailable required credential is rejected before upstream I/O.
Keep the saved version available after a failed connectivity call.

Read back the Gateway publication after the test and compare it with the
before-test observation. On an existing deployment, also check that the Gateway
continues serving its previously published route. Only a separate authorized
publication may change that route.

Retain the existing V2/V3 business result and the corresponding
`decision_probe_end` diagnostic event. That event identifies `source` as
`management` or `role_all`, safe native `provider` and `model`, `passed` and
`service_token`. Each probe has a unique record `span_id`. Join its wire events
through their `parent_span_id` equal to that probe span. Record the caller's
diagnostic request identity, start and finish time, duration and safe failure
code alongside that evidence.

Observe the outbound request at the synthetic upstream or approved provider
telemetry and match it to the result and diagnostic event. Retain a sanitized
method/path, protocol, model and result, plus the source workload identity.
The management Pod must be the observed outbound origin for management-source acceptance. A successful
transport response from the management API still requires a successful probe
business outcome.

Under `hirouted --role=all`, the adapter executes against the daemon's active
`ProductionGatewayRuntime`. Test the same provider, model and saved configuration.
Retain its business result, the `source=role_all` receipt and the correlated
wire observations. Provider or model labels outside the diagnostic identifier
format are recovered from the saved configuration; custom extensions have no
native provider/model pair.

The existing CLI connection test can supply a role all control when supported by
the tested binary. Discover the installed command and use an actual retained
revision,

```sh
hiroute decision connections test --help
hiroute decision connections test --service "$SERVICE_ID@$SERVICE_REVISION" \
  --output json > "$EVIDENCE/role-all-result.json"
```

Read the result's business outcome and any failure code. The deployed management
command, authentication and URL depend on T07 assembly and must be taken from
that assembly's installed schema or entry documentation.

## Compare an exact Gateway Pod and Higress

Use a test grant authorized for the chosen ingress protocol and published model
alias. Prepare one minimal nonstreaming request and a private curl header file
containing the issued HiRoute authorization header. The JSON below uses the Chat
Completions ingress. Use the route's supported native ingress if it differs.

```sh
umask 077
jq -n --arg model "$MODEL_ALIAS" \
  '{model:$model,messages:[{role:"user",content:"Reply with OK."}],stream:false}' \
  > "$EVIDENCE/request.json"
```

In a separate terminal, forward the exact Pod. Set `GATEWAY_PORT` from that Pod's
configured listener and select an unused `LOCAL_PORT`.

```sh
kubectl --context "$CONTEXT" -n "$NAMESPACE" port-forward \
  "pod/$GATEWAY_POD" "$LOCAL_PORT:$GATEWAY_PORT" --address 127.0.0.1
```

Send one request through that forward. Retain the HTTP status, headers, body and
UTC time window in private evidence. Supply `GATEWAY_AUTH_HEADERS` as the path to
the private header file.

```sh
date -u +'%Y-%m-%dT%H:%M:%SZ' > "$EVIDENCE/direct-start.txt"
curl --silent --show-error --max-time 120 \
  --header @"$GATEWAY_AUTH_HEADERS" --header 'Content-Type: application/json' \
  --data-binary @"$EVIDENCE/request.json" \
  --dump-header "$EVIDENCE/direct-headers.txt" \
  --output "$EVIDENCE/direct-body.json" --write-out '%{http_code}\n' \
  "http://127.0.0.1:$LOCAL_PORT/v1/chat/completions" \
  > "$EVIDENCE/direct-status.txt"
date -u +'%Y-%m-%dT%H:%M:%SZ' > "$EVIDENCE/direct-end.txt"
```

Send the identical JSON and grant through the deployment's Higress route.
`HIGRESS_BASE_URL` is its HTTPS origin including any configured path prefix,
without a trailing slash. Apply the deployment's existing additional ingress
authentication if required.

```sh
date -u +'%Y-%m-%dT%H:%M:%SZ' > "$EVIDENCE/higress-start.txt"
curl --silent --show-error --max-time 120 \
  --header @"$GATEWAY_AUTH_HEADERS" --header 'Content-Type: application/json' \
  --data-binary @"$EVIDENCE/request.json" \
  --dump-header "$EVIDENCE/higress-headers.txt" \
  --output "$EVIDENCE/higress-body.json" --write-out '%{http_code}\n' \
  "$HIGRESS_BASE_URL/v1/chat/completions" \
  > "$EVIDENCE/higress-status.txt"
date -u +'%Y-%m-%dT%H:%M:%SZ' > "$EVIDENCE/higress-end.txt"
```

Request-body equivalence applies to these two Gateway ingress cases. The
management classifier probe uses its decision protocol and its own synthetic
request. The direct Gateway request is pinned to the selected Pod. Resolve the Higress request's
actual upstream Pod from ingress access telemetry and the Gateway observation
producer, then capture that Pod's UID, image ID and diagnostic boot as well.
Keep the forward terminal's process for the duration of its request and stop it
when that case is collected.

## Match actual execution by request identity

Use Gateway execution/lifecycle observations from the configured observation
sink. Each accepted request has `correlation.request_id`; retain its
`producer.producer_id`, `producer.producer_epoch` and `producer.stream_id` with
the Pod identity. Match selection, attempt start and terminal result for that
request. Include every attempt and any fallback. Inspect the actual selected
provider/native model and terminal business result.

For a JSONL export of lifecycle and execution envelopes, select the two observed
Gateway IDs. Attach the Pod UID associated with each producer from the deployment.

```sh
jq -c --arg direct "$DIRECT_GATEWAY_ID" --arg ingress "$HIGRESS_GATEWAY_ID" '
  select(.correlation.request_id == $direct or .correlation.request_id == $ingress)
  | {request_id: .correlation.request_id, producer, sequence, kind: .fact.kind}
' "$FACTS_JSONL" > "$EVIDENCE/gateway-execution.jsonl"
```

For Debug diagnostic evidence, match `request_token` across `request_begin`,
`upstream_wire` and `request_end`, and join attempts through `attempt_token` and
`attempt_index`. The provider response's `upstream_request_token` is a protected
correlation value. See [the diagnostic guide](diagnostic-troubleshooting.md).
Preserve the mapping between private request IDs and their sanitized diagnostic
evidence within the acceptance receipt.

A client-supplied `x-request-id` has no established Gateway correlation contract
in this checkout. Capture any Higress access ID alongside the observed Gateway
request ID. If ingress telemetry or the observation sink cannot establish that
mapping, report replica attribution as pending. Time proximity alone leaves
attribution unresolved when concurrent requests exist. Record missing or dropped
observations and incomplete terminal results explicitly.

## Handoff record and dependency closure

The evidence index must identify each tested source and its exact provider/model,
configuration revision/digest, request ID, executing process or Pod, outbound
observation and business outcome. Include the management, role all, exact Gateway
Pod and Higress cases, with fixture and deployed results labelled by execution
conditions. Preserve safe failures as well as successes.

T07 must provide the management host assembly, enterprise configuration and
credential adapter, caller authentication and actual entry. T57 must exercise
that entry in a management Pod, verify its outbound origin, run the exact-Pod and
Higress cases, and close request-to-replica attribution. Cluster policy, provider
access and observation-sink availability are deployment prerequisites. This
handoff's local component checks cover the independently testable adapter and
protocol behavior. Attach the deployed receipts when those dependencies arrive.
