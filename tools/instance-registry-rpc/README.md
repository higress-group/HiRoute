# Instance registry verification

`adapter.rs` binds the authenticated `WorkloadIdentity` to the `SyncConfigRequest`
and the repository workspace. The instance fence, session confirmation and deletion
progress belong to the same workspace-locked PostgreSQL transaction. A delayed
confirmation for an older revision cannot refresh current-process progress or
contact time. `ReportUsageBatch` does not refresh instance contact time.

`hiroute-management-rpc` registers the identity adapter and authenticated registry
tests, and the `instance-registry-replay` example, directly in its Cargo manifest.
`run.py` uses the integrated source at the current clean, committed branch HEAD.
It records the full revision and source hashes, runs the Python verifier and
registered identity tests, and builds the replay example through the configured
validation runner. Each managed checkout uses its own default `target/`.

```sh
python3 tools/instance-registry-rpc/run.py \
  --build-root "$PRIVATE_EVIDENCE/instance-registry"
```

The evidence directory must be new and outside the source checkout. Files are
created privately. `--prepare-only` records source identity and commands without
compiling or connecting to any service. Running without `--scenario` executes only
component checks and builds the replay executable. This helper requires a local
backend configuration. For a remote backend, use the recorded managed commands on
that host and retain the artifact and source identity there. The helper prints the
retained build run ID. After saving its evidence, release it with the validation
runner's `finish` command as described in [local validation](../../docs/local-rust-validation.md).

The replay binary connects to an existing TLS `GatewayControl` service and queries
the actual PostgreSQL registry using a runtime PG configuration. Supply a scenario
JSON through `--scenario PATH`. All paths in the scenario are absolute.
`scenario.template.json` contains the complete required sequence, including the
intermediate A V1 confirmation and V2 offer. Copy it into private host evidence and
replace the endpoint, paths, Pod names/UIDs, workspace and actual V1/V2 revisions.

```json
{
  "endpoint": "https://management.example.test:9443",
  "ca_file": "/host/evidence/management-ca.pem",
  "pg_config": "/host/evidence/runtime.json",
  "workspace": "workspace-a",
  "contact_window_ms": 300000,
  "steps": [
    {
      "name": "a-first-contact",
      "request_file": "/host/evidence/a-first.pb",
      "bearer_token_file": "/host/secrets/a.token",
      "expected_code": "Ok",
      "expected_rows": [
        {"pod_name": "gateway-a", "pod_uid": "uid-a", "status": "unconfirmed"}
      ]
    }
  ]
}
```

`request_file` contains a `SyncConfigRequest` protobuf. For confirmation cases,
capture the request produced after a real Gateway's complete validated installation.
The client sends those bytes with the corresponding Pod's projected token. Keep
tokens and captured requests in private evidence because requests contain instance
identity. The client emits only identity, RPC code, target epoch/revision and queried
rows. It never writes full response manifests or bearer credentials.

Every step requires `expected_rows`, an array with exact row count and order.
Object fields select the facts to assert. Empty arrays assert an empty list. Omit
RPC fields for a query-only step. `wait_ms` waits before a step, allowing a fixed
contact window to elapse. The emitted server timestamps support comparison of
contact/confirmation invariants across the saved trajectory. `same_rows_as` names
an earlier step whose complete rows must be identical, suitable for rejected
requests and delayed retired-UID requests. `preserve_progress_from` names an earlier
step whose instance identities, confirmation, contact time and deletion progress
must remain identical while the projected target/status may change, suitable for
the contact-window query.

The host acceptance sequence should capture A/B first contact and V1 confirmation,
publish V2 through the management service's active publication entry, send A's V2
confirmation,
query A/B with target V2 and confirmed V2/V1, let B exceed the configured window,
replace B with an authenticated new UID, then replay old B's delayed request. Assert
the new B remains unconfirmed with exactly its first-contact timestamp. C receives
no SyncConfig and stays absent. Include an invalid token and cross-workspace request
and assert the saved registry rows retain their exact prior values. Repeat the read
after management restart to verify persistence.

Run the integrated management service and a controlled
HTTPS TokenReview fixture returning the specified bound A, old-B and new-B identities.
The old-B response must still authenticate after replacement so the late request
reaches the persistent UID fence. Keep the business handler and PG repository real.
For a cluster run, an expired/deleted old Pod token may fail authentication earlier
and does not establish that the persistent UID fence rejected the request.

The host publication controller waits until PostgreSQL shows both A and B confirmed
at V1, then publishes the real complete V2 bundle through the management service.
The `a_v2_offer` step
uses `wait_for_target_revision` to wait up to `publication_timeout_ms` for that committed
target before sending A's V1 confirmation and receiving its V2 offer. It fails on
timeout. Provide `a-v2-confirmed.pb` only from the corresponding real Gateway's
validated installation. The template's `late_confirmation_rejected` replays A's old
V1 request after A confirmed V2 and asserts the complete PG view is unchanged.
After the contact window elapses, `b_unknown` sends A's V2 request again so the
query shows fresh A beside stale B. The business verifier compares B's saved
identity, confirmation, deletion progress and contact time with the V2 staggered
snapshot. The later template rows keep A contacted.

The runner retains partial `state-trajectory.ndjson` and `replay-errors.log` on RPC
or assertion failure. Each run uses a new evidence directory and writes
`acceptance.json` only after all business assertions pass.

The list reader needs PostgreSQL SELECT on `gateway_sync_workspaces` and
`gateway_sync_sessions`. The handler needs the existing session write privileges
for fencing and progress. Kubernetes authorization requires the service account's
TokenReview create permission. Instance queries use PG and require no Kubernetes Pod list permission.
Use the PG component acceptance entry for the exact grant audit.

The replay entry requires a running integrated management service with authenticated
sync, its transactional instance fence and real complete bundle publication.
Adapter tests establish request binding. Real-service
business acceptance is established only by a successful host replay with captured
Gateway confirmations and retained PG trajectory.

The replay runner grants an acceptance verdict only after `verify.py` checks
the ordered steps `a_first_contact`, `b_first_contact`, `v1_confirmed`,
`v2_staggered`, `late_confirmation_rejected`, `b_unknown`, `b_replaced`, `old_uid_rejected`,
`invalid_auth_rejected` and `cross_workspace_rejected`. Intermediate steps may
capture both real V1 confirmations or publication transitions. Required steps
assert A/B membership, advancing target, staggered confirmations, expiry retaining
the exact previous B identity/progress/time, new-UID unconfirmed state, submitted
installed A/B revision confirmations, and exact state preservation across rejected
calls. Query-only component use of the
binary does not produce this full acceptance receipt.

The additional ignored `authenticated_registry` target exercises the production
HTTPS TokenReview and TLS RPC boundary, identity adapter and real PG
registry with A/B Pod identities, new/retired UIDs, delayed acknowledgements and
separate deletion progress. The HTTPS peer is controlled; no Kubernetes Pod list
call exists. Its session writer supplies explicit committed publication inputs.
It does not implement bundle offers, installation or the full sync acknowledgement
business rules, and must be reported as authenticated registry component evidence. The test saves
`authenticated-state-trace.json` in `HIROUTE_T19_EVIDENCE` and requires the same
exclusive PG/schema environment as the PG component target.

The authenticated registry test is ignored by default because it connects to a
real PostgreSQL fixture. Compile it through the configured validation runner at an
exact committed revision, then run the compiler-identified test binary against a
fresh dedicated fixture with `--ignored --exact
 authenticated_uid_replacement_late_ack_and_deletion_progress_are_isolated`.
Preserve the binary hash and test log with that source SHA. This component test
does not produce the full-service `acceptance.json` receipt.

```sh
python3 scripts/validation.py backend run --ref "$CANDIDATE_REF" --sha "$CANDIDATE_SHA" --keep \
  --plan instance-registry --phase focused --cargo-only -- \
  cargo test --locked --offline -p hiroute-management-rpc \
  --test authenticated_registry --test identity_adapter --no-run --message-format=json
```
