# Management RPC listener

The management process can expose T05's `hiroute.control.v1.GatewayControl` by
calling `hiroute_management_rpc::serve`. This library owns TLS and workload
authentication for every unary method. The process owns binding its configured
address, health/lifecycle, diagnostics and the business handlers.

## Process integration

1. Mount the server certificate chain (leaf first) and matching private key
   together as `tls.crt` and `tls.key` in one read-only Kubernetes projected
   volume. Pass the volume directory to `ProjectedTls::load` and provide a
   nonblocking diagnostic callback. Surface `ReloadRejected` and
   `CertificateExpired` as operator alerts. The Gateway must validate the
   management Service DNS name against its trusted CA.
2. Construct `KubeTokenReviewer` with the kube-apiserver HTTPS origin, the
   cluster CA PEM bytes and the **management** SA token file. This credential
   authenticates the TokenReview POST and must have RBAC permission to
   `create` `tokenreviews.authentication.k8s.io`. The client reopens the
   credential file on each review.
3. Construct `AuthBoundary` with the exact allowed Gateway namespace and SA,
   the configured short TokenReview timeout and concurrency limit. A clone
   shares the same permits and exposes `in_flight()` for diagnostics.
4. Implement `ManagementHandlers` using the existing configuration and
   accounting owners. Each method receives a reviewed `WorkloadIdentity`
   alongside the protobuf body. Use that identity to key Pod state.
   `process_epoch` and workspace remain business inputs. Call
   `serve(listener, tls, reload_interval, auth, handlers, shutdown).await`
   with a bound Tokio TCP listener and a shutdown future. Startup errors must
   reach the process supervisor.

The client sends its own projected **Gateway** SA token in each RPC's
`authorization: Bearer …` metadata. The dedicated audience is
`hiroute-control-v1`. Kubernetes authenticates the issuer, signature, expiry
and bound object on every TokenReview. Every RPC requires a matching returned
audience, exact SA subject and singleton Pod name and UID extras that agree
with the declared instance. Review failures return a gRPC error before the
business handler can read configuration, update an instance or post usage.
See the [wire and status contract](../control-protocol/README.md#identity-and-transport).

T03's real `ManagementHandle::start_rpc` attaches this transport to the management
process. It owns the dedicated runtime, rejects duplicate/after-stop attachments,
and cancels and joins RPC work when management stops. Supply this method a bound
standard TCP listener, validated TLS and authentication inputs, and the actual
T07/T12 `ManagementHandlers`; it installs no successful placeholder business
handler. Existing management and role-all CLI calls retain their behavior. CLI
composition of the final business handlers remains with the enterprise assembly.

The review budget includes waiting for a permit, reading the management token,
HTTPS, and reading the response. It uses the shorter of the configured timeout
and the inbound deadline remaining after decoding. An h2 stream reset drops the
review future and releases its permit. The API server can finish processing an
already submitted review independently. Only the waiting RPC can use its result.

The certificate watcher resolves the projection's `..data` generation and
validates the key and certificate before publishing the pair. A failed update
keeps the last usable pair. A new handshake checks certificate validity even
between polls. The listener disables session resumption so fresh connections
observe rotation and expiry. Existing connections continue per-RPC authentication.

## Offline acceptance

On Linux or macOS with a populated workspace Cargo cache, run from the checkout:

```sh
./crates/management-rpc/verify.sh
```

The entry records the checkout revision and source hashes, runs the library
checks, the TCP/TLS rotation scenario and both generated RPCs over TLS. Socket
checks need loopback bind permission. The review peer is a controlled HTTPS
substitute. The business handlers record dispatches so denial, timeout,
cancellation and delayed grants can be checked against handler side effects.
Output contains scenario labels, timing, in-flight counts and handshake facts.
T03 integration must repeat these checks against its frozen process and storage
owners. T50 supplies actual cluster-issued tokens, TokenReview status, projection
rotation and RBAC evidence.

The ignored daemon target `management_rpc::real_management_process_auth_rotation_and_shutdown`
starts the actual T03 management core in a separate process with private HOME and
an explicitly owned PostgreSQL fixture. Its RPC handlers are observable test-only
fixtures, not T07 bundle installation or T12 durable accounting. It checks both
methods' rejected identities, timeout/deadline/cancellation, live projected TLS
rotation/expiry, single-owner attachment and shutdown with an in-flight review.
It independently queries PG business rows before/after the denial scenario.
Run with `HIROUTE_PG_FIXTURE_MANIFEST` naming a fresh exclusive fixture and select
the exact ignored case; the subprocess-helper test is not a standalone scenario.
## ReportUsageBatch receiver

Construct `usage::UsageAuthority` for one management workspace and its active
accounting epoch. Supply the current exclusive holder of each retained claim
(PVC UID plus the reviewed namespace, service account, Pod name and Pod UID)
and its original T13 producer registrations (channel, producer ID, producer
epoch and stream ID). The management owner must verify the attachment and the
registrations against that particular volume. TokenReview attests the Pod;
its response contains neither PVC attachments nor producer registrations.
Unknown assignments fail closed. A replacement process may report a historical
producer only while its Pod holds the associated claim.

At management startup or after fencing, call
`usage::UsageAuthority::from_management_registrations(workspace_id, control_epoch, mounts, bindings)`.
Take the active workspace and epoch from recovery state for the selected PG pool.
Supply two sets of management records from the same current assignment snapshot:

- Each `usage::registration::WalMount` identifies the verified WAL PVC by UID
  and its current exclusive holder by full `WorkloadIdentity`.
- Each `usage::registration::ProducerBinding` carries the volume UID of record
  and one original `usage::WalProducer`. Retain the producer and stream identity
  when a new Pod takes over that volume.

Each input carries its registered workspace and control epoch. Keep those stored
values when reading the records. Supply only bindings for the mounts being
activated. A binding without an exact scoped mount, a repeated mount for a PVC,
or ambiguous stream/producer coordinates abort construction of the authority.
A mount with no bindings grants no producer access. The caller owns the provenance
and freshness of this snapshot, including Kubernetes mount verification and
validation of producer registrations against the mounted volume. A report,
SyncConfig, or a Gateway-writable sidecar alone cannot supply either input.

Pass this authority and the matching T94 runtime pool to `UsageReceiver::new`.
Pass `receiver.clone().with_sync_config(sync_handler)` to `serve`, keeping the
receiver handle for fencing. The management process supplies its SyncConfig
implementation. Both handlers receive the Pod identity after TokenReview. Management must obtain the active
epoch and the assignments independently of the caller. Keep the receiver
within the lifecycle of that fenced accounting generation.

Before reassignment or database restore, call `fence().await` on each serving
receiver, quiesce the previous writers across replicas and resolve in-flight PG
sessions before enabling the replacement. The local fence waits for admitted
handler futures, then permanently closes their generation. A cancelled RPC
can have an uncertain commit outcome. Recovery must fence database access by
the old writers, including any disconnected sessions. Install a fresh receiver
with the verified assignments and, after restore, the new epoch and pool.

Admission verifies the batch and every request-pinned bundle against the
workspace and accounting epoch. A prior epoch returns `FAILED_PRECONDITION`;
its original backlog stays on the retained WAL for explicit recovery. Sender
reclamation requires a matching successful response. T94 validates the full
envelopes, commits the original records and contiguous watermarks together,
and produces the only successful response. Storage failure returns
`UNAVAILABLE` and conflicting replay returns `DATA_LOSS`. Retrying identical
records after an uncertain commit uses the original coordinates and bytes.

The dedicated [PG scenario](tests/usage_postgres.rs) covers commit failure,
response loss, retry, database restart, billing and the two timeline streams.
See the [storage transaction](../management-storage/src/tier1/mod.rs) and the
[protocol](../control-protocol/README.md#reportusagebatch-and-durable-ack).

## ReportLossEvidence receiver

The frozen T05 `GatewayControl` still has exactly two methods. The optional
`hiroute.loss.v1.GatewayLossReport` service is registered by
`serve_with_internal(..., InternalServices { loss: Some(owner), ..Default::default() }, ...)` on the same
TLS listener. Existing `serve` and `ManagementHandle::start_rpc` callers keep the
original two-method service only, with no loss route or evidence side effects.
The owner implements the separate `loss::LossHandlers` interface; production uses
the same `UsageReceiver` clone and its shared admission fence. Each request carries one original durable T13 startup registration and its
original gap WalRecord JSON bytes. The receiver resolves all three registered
identities against the management-owned snapshot and requires one common PVC UID
and matching holder, workspace and original accounting epoch. A startup registration
can establish possible-tail alerts before any ordinary record exists. The request's
current scope serves as a guard against the registry. Unknown generations, mismatched
coordinates and mixed-PVC registrations return `FAILED_PRECONDITION` and retain the
original evidence for explicit recovery.

The production loss transaction also holds the existing durable management recovery
epoch/session admission through COMMIT. A withdrawn local authority, unready or
changed accounting generation, or unconfirmed restored process cannot receive a
successful evidence receipt. This does not create a new epoch or ACK authority.
The Gateway constructs its internal loss client from `ManagementChannel::prepare_rpc`,
reusing the same reopened projected CA/token files, connection and request timeout.

The durable loss store validates each declaration and commits registration and raw
declarations together before returning the batch identity. Exact alerts subtract
ordinary records already committed for the same full producer identity. Read the
current scoped snapshot through `PgPool::tier1_loss_alerts`; replace displayed alerts
by ownership scope and identity so recovered records retract resolved exact gaps.
Possible-tail alerts carry no inferred quantity or sequence upper bound. The reply
confirms evidence persistence and contains no ordinary usage watermark.

For local acceptance, a Unix debug Gateway built with `e2e-test-control` can
observe the actual client call using the existing
`HIROUTE_E2E_OBSERVATION_CAPTURE=1` and private absolute
`HIROUTE_OBSERVATION_DIRECTORY`. `loss-rpc-client.jsonl` joins each call's
`operation_started`, `dispatched` and `response_received` rows by `rpc_id`.
The last stage records the actual tonic-decoded response's epoch and batch ID;
it does not replace them with expected values. Request metadata contains only
bounded identities and original registration/declaration lengths and SHA-256
hashes. No registration/declaration JSON, model content, credential or HMAC is
written. Capture bounds skip observation only and never reject the RPC.

`prepare_error`, a closed-code `rpc_error`, or `dropped_unconfirmed` cannot
establish a parsed reply. A matching parsed reply must still be correlated with
the original batch, current authority, receiver persistence and public loss
effects; observation does not prove the reporter accepted it or permit ordinary
WAL reclamation. Metadata write errors leave the RPC result unchanged, so absent
or incomplete metadata remains an acceptance evidence gap. Keep this private
observation directory outside an intentionally exhausted WAL filesystem.


The separately optional `InternalServices::tier2` carries existing content,
lifecycle and gap envelopes through `tier2::wire::service`. It shares fresh
TokenReview, TLS rotation, arrival deadlines and shutdown, and does not extend
`ManagementHandlers` or frozen `GatewayControl`. Production sender wiring and
explicit volume/holder grants are documented in
[management synchronization](../../docs/management-gateway-sync.md#optional-tier-2-telemetry).
