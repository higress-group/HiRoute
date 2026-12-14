# Enterprise Gateway control protocol v1

The Gateway and management service share [one schema](proto/hiroute/control/v1/control.proto). The generated client and server use
`hiroute.control.v1.GatewayControl` with exactly the frozen `SyncConfig` and
`ReportUsageBatch` unary RPCs. The optional internal loss evidence service uses
[a separate schema](proto/hiroute/loss/v1/loss.proto), package `hiroute.loss.v1`
and `GatewayLossReport` service on the same authenticated management listener. This crate
contains the wire contract and interoperability samples. Business installation,
PostgreSQL commit, TokenReview and certificate lifecycle remain with their
production owners.

## Build and offline material

The crate pins tonic/tonic-prost/tonic-prost-build 0.14.9, prost 0.14.4 and
protoc-bin-vendored 3.3.0. Cargo.lock pins their transitive dependencies and source
checksums. The build script selects the vendored compiler by absolute path and
ignores any system `protoc` and `PROTOC` setting. The vendored crate includes
host binaries rather than downloading a compiler during the build. Each checkout
uses its ordinary `target/`.

Prepare the offline Cargo cache with `cargo fetch --locked`. An air-gapped build
also needs the lockfile's existing git dependencies, Rust 1.97.1 toolchain and
native build tools. Archive that prepared Cargo cache or an operator-created
Cargo vendor directory with its source checksums. A first build without that
material is expected to fail while offline.

```sh
cargo build --locked --offline -p hiroute-control-protocol --all-targets
cargo test --locked --offline -p hiroute-control-protocol --test wire_roundtrip
```

The build emits Rust client/server code and `control.bin` in Cargo OUT_DIR.
`FILE_DESCRIPTOR_SET` exposes that generated descriptor. Internal loss types
are exposed through `loss::v1` and a separate `LOSS_FILE_DESCRIPTOR_SET`; imported
instance identity is the original `v1::InstanceIdentity`. Preserve the compiler version,
SHA-256 of its binary, descriptor and generated Rust with the run evidence.
The wire messages omit derived Debug because they can contain secret values.
Do not log Protobuf payloads or serialize full configuration into evidence.

## Identity and transport

All RPCs require management Service DNS verification with TLS and an
`authorization` metadata value containing `Bearer <projected token>`. The
projected token uses a dedicated audience, `hiroute-control-v1`. The management
service invokes TokenReview for every RPC with that audience and validates
`authenticated`, the returned audience and the exact allowed namespace/SA
subject `system:serviceaccount:<namespace>:<service_account>`.

`authentication.kubernetes.io/pod-name` and
`authentication.kubernetes.io/pod-uid` extras must each contain exactly one value
matching the request's Pod name and UID. Missing extras, mismatches, invalid
issuer, expiry, audience, SA, API failure and review timeout fail closed before
contact/version state, configuration disclosure or accounting writes. A cluster
that cannot return bound Pod extras is incompatible with this enterprise mode.
TokenReview waits use the shorter of the configured review timeout and the
remaining inbound RPC deadline. Cancellation terminates the wait and releases
its concurrency permit. A late successful review performs no side effects.

`process_epoch` is a newly generated random identifier with at least 128 bits of
entropy for every process start. It scopes configuration confirmation and local
mirror ACKs together with the authenticated Pod UID. It grants no additional
identity authority. Reusing the Pod UID or attaching an old WAL volume does not
reuse configuration confirmation. Historical WAL retains its own producer epoch.

| Authenticated identity and request | Expected result |
| --- | --- |
| Allowed SA, correct audience and matching bound Pod extras | Continue to RPC validation |
| Correct SA with missing Pod extras | UNAUTHENTICATED, compatibility diagnostic |
| Correct token with a different request Pod UID/name/namespace/SA | PERMISSION_DENIED |
| Expired token, wrong audience or invalid issuer | UNAUTHENTICATED |
| Review API unreachable, deadline elapsed or caller cancelled | UNAVAILABLE, DEADLINE_EXCEEDED or CANCELLED, no side effects |
| New process epoch under the same Pod UID | New unconfirmed configuration session |

## ReportLossEvidence and producer loss

The optional `hiroute.loss.v1.GatewayLossReport/ReportLossEvidence` carries one original persisted WAL startup registration and
its gap WalRecord JSON objects. The registration includes the complete producer
and stream identities for all three Tier 1 channels. The gap retains its original
checksum-verified envelope, reason and declared sequence interval. These inputs
have producer attribution independent of request BundleVersion.

Management resolves every identity against the trusted original workspace,
accounting epoch and PVC assignment, and requires the authenticated caller to hold
that PVC. The request's workspace and epoch are guards against this registry.
An unresolved generation stays isolated with its original evidence. A startup
registration can yield a possible-tail alert before the first ordinary durable
record, with quantity and sequence upper bound unknown.

A matching `ReportLossEvidenceResponse` confirms evidence durability for that
batch. Retries preserve the original registration and declaration bytes. The
reply contains no ordinary record watermark. Exact loss alerts count declared
stream sequences after subtracting recovered ordinary records for the full
producer identity. The current projection retains original declarations as exact
alerts shrink or disappear.

## Optional upstream wire capture

The existing upload RPC accepts the legacy paired JSON or a compact protobuf
pair with version prefix `89 48 52 55 01`. Gateways use compact uploads when
either retained body exceeds 256 KiB. The pair carries original bytes and each
direction's observed length, EOF and truncation separately. The full payload
uses a 3 MiB bound, with a fixed 64 KiB allowance for the gRPC request envelope.
Management checks the caps in the exact retained source bundle and preserves
legacy JSON upload replay and storage decoding.

## SyncConfig and atomic material

The request identifies one workspace. `confirmed_version` is absent on every
cold start. It is populated only after this process validates and atomically
installs a complete BundleManifest in memory. `rejected_version` and its enum
carry a bounded failure reason, with no payload or credential detail. Receiving
V2, acknowledging transport delivery or writing WAL does not confirm installation.

The response's `target_version` names the committed PG active head. `full_bundle`
is required for unconfirmed processes and whenever the exact installed version
changes. Management reads all dependencies of that head coherently from PG and
its protected secret boundary. An absent configuration arm is invalid.

The manifest binds publication, prices, native routing, authorization, all
referenced credentials and HMAC to one workspace/control epoch/revision/digest.
Publication uses the existing `GatewayPublicationSnapshotV3` serializer, including
model bindings, Plan projection and grants. The pricing and network components
use the shared codecs described below and carry explicit schema versions and raw
UTF-8 JSON bytes. The complete bundle compiler checks cross-component references. Each
component hash is SHA-256 of its exact payload bytes. The manifest hash is
SHA-256 of deterministic ascending-field Protobuf encoding with
`version.bundle_sha256` cleared and manifest `validity` and `upstream_capture_limits`
absent. Credential/HMAC validity remains part of the content hash. The raw body
limits are an additive field frozen in the encrypted PostgreSQL manifest and
delivered in the full response over the authenticated channel. A policy change
advances the bundle revision. An equal revision on an upgraded Gateway preserves
its installed limits. Older Gateways can re-encode the original fields and
verify the original digest without interpreting the extension. There are no maps in this schema.
Repeated credentials are sorted by `(credential_ref, key_id, generation)` and
repeated components must never represent conflicting authorities. Unknown or
unsupported component schemas are rejected. Worker Delegation must be disabled.

A same-epoch revision may increase. An equal revision requires the same digest.
A lower revision or equal revision with different content is rejected. A new
control epoch requires a full manifest and a recovery transition whose previous
and next epochs match the installed and target epochs. The recovery ID identifies
the management service's committed backup-recovery operation. Its production
acceptance must use that operation's fencing state. A cold process still receives
a full manifest in the current epoch. Old-epoch WAL is quarantined for explicit
recovery handling.

`unchanged` requires a nonempty confirmed version for this process and exact
workspace/epoch/revision/digest equality with the active PG head. It can renew
manifest validity only after a fresh successful PG read confirms the committed
head and all dependencies. An in-memory management cache or heartbeat alone
cannot renew it. PG unavailable returns UNAVAILABLE without a renewal. It cannot
renew credential or HMAC validity. Gateway accepts expiry only if issuance is
valid, expiry is later, and the response matches the still-installed version.
A delayed Unchanged V1 cannot extend newly installed V2. Transport timeout leaves
the previous absolute expiry intact.

Gateway converts accepted absolute expiry into a monotonic local deadline using
the remaining lifetime at receipt. Clock rollback or repeated local access cannot
extend it. Expired snapshots refuse affected new admission and attempts.
Every request pins a full immutable snapshot. V1 execution after a V2 install
keeps V1 models, routing, grant authority, prices, HMAC and credentials. Before
every first outbound send, retry or fallback, check that attempt's V1 credential
expiry. An already sent stream may finish across expiry and is settled against
its actual V1 call. An attempt blocked before send adds no upstream usage/cost.

| Vector | Expected response or state |
| --- | --- |
| First process contact, no confirmation | Full active V1, remain NotReady until installation |
| Same process confirms V1, PG active V1 | Unchanged V1 may carry a fresh manifest validity |
| Same process confirms V1, PG active V2 | Full V2, no V2 confirmation before installation |
| V2 missing a referenced credential or hash mismatch | Reject V2, retain valid V1 and report bounded reason |
| Timeout or PG unavailable | No TTL extension, serve only within existing valid bounds |
| Same Pod UID, new process epoch, old WAL volume | Full snapshot required, NotReady while unavailable |
| Confirmed V2 receives same-epoch V1 | Reject rollback and retain V2 |
| Full restored epoch with valid recovery fence | Install full current epoch, isolate old WAL |
| V1 Unchanged arrives after V2 installation | Reject response as stale, retain V2 expiry |

## Deletion pages and ACKs

Deletion sequences and cursors are scoped to control epoch and workspace. A
request's `deletion_cursor` is the last received cursor. `cleared_through` advances
only after the corresponding local mirrors are actually cleared. The server
tracks that ACK per authenticated Pod UID/process epoch. Contact timeout alone
does not prove mirror deletion. Local access cannot extend the absolute mirror
expiry established by the last trusted sync.

A page's `after` must match the requested cursor, barriers must be ordered with
no omitted sequence in that workspace, and `next` must cover exactly that page.
`has_more` asks the client to fetch the next page before Redis access or mirror
rehydration. On epoch mismatch or a cursor older than retained history,
`reset_required` requires clearing all local mirrors, recording the new epoch's
full alignment and only then acknowledging the reset cursor. Duplicated pages
and ACKs are idempotent. Missing pages must never advance `cleared_through`.

```mermaid
stateDiagram-v2
  [*] --> Unknown
  Unknown --> Aligning: Full cursor or reset received
  Aligning --> Aligning: Ordered page cleared and ACKed
  Aligning --> Current: Last page cleared and ACKed
  Current --> Aligning: New barriers
  Current --> Unknown: Sync lost and mirror expiry reached
  Current --> Aligning: Cursor too old or control epoch changed
```

The PG deletion transaction commits the tombstone, local content cleanup and
compensation outbox together. Redis failure permits the management result
“local deletion committed, shared cleanup pending”. Shared deletion completes
only after Redis barriers and key cleanup succeed. All-replica completion also
requires each relevant mirror to be cleared, destroyed or actually expired.
Restoring a backup uses its tombstones and outbox under a new control epoch.

## ReportUsageBatch and durable ACK

The Gateway owns WAL durability and producer loss reporting. The deployment operator establishes exclusive volume ownership. A local fsync alone never authorizes reclamation of unacknowledged records.

Only durable WAL records enter a batch. Preserve producer epoch, stream,
sequence, event ID, request ID and original bundle version. The three Tier 1
streams are execution_fact, run_relation and native_continuation. Reuse their
existing envelope schemas. Snapshot materials, credentials and HMAC keys never
enter the WAL or report payload.

PG deduplicates by `(control_epoch, producer_epoch, stream, sequence)` and checks
event ID and envelope hash equality. Replaying identical facts is idempotent.
Conflicting content for an existing identity is rejected with DATA_LOSS and
no duplicate accounting. A batch's PG transaction includes observations,
relations, billing deduplication and its durable high watermarks. Commit failure,
timeout before commit or PG outage returns no durable ACK. Lost replies after
commit allow identical retransmission. The response echoes batch ID and control
epoch. Only a matching durable contiguous watermark advances WAL reclamation.
An unknown hole is never implicitly acknowledged. Precisely known loss requires
the production stream's explicit admitted loss declaration.

The management service verifies the caller's ownership of the reporting producer
and WAL lineage before accepting historical records from a replacement Pod.
A new process may resend old producer epochs after authorized PVC takeover.
`request.control_epoch` and every record's bundle epoch must match the current
accepted accounting epoch. Old-epoch reports after PG recovery return
FAILED_PRECONDITION and are retained in the recovery quarantine, without ACK.
The normal RPC does not silently migrate them into the restored ledger.

| Vector | Expected result |
| --- | --- |
| Fresh durable batch, PG commit succeeds | Matching persistent watermark returned |
| Commit succeeds but reply is lost | Identical retry returns the same committed prefix, one charge |
| PG commit fails or is cancelled before commit | No ACK, retain WAL |
| Same record identity with different event/hash | DATA_LOSS, no new accounting |
| Sequence 3 received while sequence 2 is unknown | ACK cannot pass the hole |
| New Pod owns prior PVC and resends old producer epoch | Validate ownership, then idempotent current-epoch ingest |
| Prior control epoch after backup recovery | FAILED_PRECONDITION, WAL remains quarantined |

## Certificate signing and rotation contract

The enterprise Chart precreates fixed-name namespaced Secrets. An initialization
Job signs the management server leaf with the actual Service DNS SANs and writes
the designated leaf Secret. A CronJob renews it before expiry. Its dedicated SA
can read/update only named signing Secrets. The management SA alone can create
cluster-scoped TokenReview requests. Gateway and signing SAs have no TokenReview
permission. The signing CA private key is mounted only into signing tasks.
Management mounts the server leaf/private key, Gateway the public CA bundle and
short-lived projected token. Use directory mounts so atomic projected updates
remain observable.

Management validates a candidate chain, SANs, expiry and matching private key
before atomically replacing the active TLS material. New connections then use
the new leaf. Bad material raises diagnostics while a still-valid old leaf
continues. Expired material refuses new trusted handshakes. Gateway rereads the
Token for each RPC and watches whole CA bundle replacement. Trust updates create
a new TLS connection. Root rotation publishes both CAs, verifies serving replicas
loaded them, switches leafs, rebuilds connections, then removes the old root.
Offline replicas regain valid trust before syncing again.

The signing image, immutable digest, executable version, CA/leaf formats,
Service DNS SAN input, validity/renewal settings and generated Secret names
belong in the offline installation manifest. Never archive private CA keys,
tokens or unredacted snapshots as validation evidence. Deployment tests must provide
real handshake, TokenReview, renewal and cluster projection evidence.

## Pricing and native network component codecs

The shared [snapshots module](src/snapshots.rs) owns both JSON payload formats.
`SnapshotComponent.schema_version` and the payload's `schema_version` must both
match the supported version. SHA-256 covers the exact UTF-8 payload bytes.
Import checks the digest before JSON parsing and rejects unknown JSON fields.
Errors contain bounded codes, without payload or proxy values. These codecs
perform no filesystem access, environment reads, database calls or publication.

`hiroute.gateway.pricing-snapshot/v1` contains `workspace_id`, the existing
`PriceGenerationRefV1` and ordered `PriceIndexEntryV1` entries.
`PricingSnapshotV1::from_snapshot` exports a validated production PriceSnapshot.
`encode` orders targets deterministically. `decode` requires the expected bundle
workspace, rejects cross-workspace entries and rebuilds the index with
`PriceSnapshot::build`. The resulting generation must equal every field of the
supplied generation, including configuration revision, catalog references and
canonical digest. Duplicate targets, invalid rates/overrides/references and
mutated price facts therefore use the existing business validation boundary.
The returned PriceSnapshot retains production schedule, override, quote and
unknown-price behavior. Configuration revision zero is invalid in this format.

`hiroute.gateway.native-network-snapshot/v1` contains `workspace_id` and
`sources`. Each source contains a `NativeSourceNetworkRecordV1` named `network`
and its exact `binding_ids`. Source records retain their existing schema, source
ID, lineage digest, network revision and normalized Direct/Inherit/Manual policy.
Import uses `NativeNetworkRegistryEntryV1::from_projection` and the production
registry's `initialize` to reject invalid identifiers/digests/policies, duplicate
sources and any duplicate binding within or across sources. Encoding orders
sources by ID and sorts binding IDs. Empty components explicitly represent an
empty index/registry. The complete BundleManifest compiler must still reject a
missing source, binding, credential or price dependency referenced by publication.
The network component records source lineage, while pricing retains its existing
source identity digest. These distinct existing identities must be checked
against the management compiler's supplying source facts.

`NativeNetworkComponentV1::decode` takes an explicit captured
`Result<NativeProxyEnvironmentV1, NativeNetworkErrorV1>`. Inherit retains its
existing Gateway-host environment semantics. The codec never captures the
management host's environment or reads a caller shell. Export refuses a registry
with fenced/unavailable sources so a failed source activation cannot be turned
into a healthy remote projection. The captured environment and its credentials
are absent from the serialized component.

The synthetic [business samples](samples/snapshots/) are produced by
`examples/generate_snapshot_samples.rs` through these encoders. They include a
known catalog price with unknown cache rates and Direct, Manual and Inherit
routes. They contain no production credentials. Regenerate with the command
below, then rerun it and require zero source diff.

```sh
cargo run --locked --offline -p hiroute-control-protocol \
  --example generate_snapshot_samples -- crates/control-protocol/samples/snapshots
cargo test --locked --offline -p hiroute-control-protocol --test snapshot_codecs
```

The existing four RPC wire samples keep their deliberately unsupported business
payloads. The business samples above separately establish normal component
encoding and validation. Full atomic installation and request-level cross-version
consistency are responsibilities of the Gateway runtime.

## SharedDecision source credential membership

`BundleManifest.decision_source_credentials` is field 10 in the same shared
Protobuf schema. Each `DecisionSourceCredentials` entry contains `source_id`,
canonical `source_lineage_digest` and strictly sorted, unique `credential_refs`.
A source ID occurs at most once. Producers order source entries by source ID.
The field participates in the existing complete manifest content digest.

A SharedDecision classifier already publishes a validated
`DecisionCredentialBindingV1` containing source/lineage, service/revision, model,
endpoint, wire protocol and derived destination/consumer identity. Its credentials
come only from the explicitly matching source and lineage entry. Every reference
names supplied CredentialLease material with Authorization/Bearer semantics.
Repeated key IDs inside one source pool are invalid, including IDs repeated across
references or generations, because DecisionCredentialAdmission keys must identify
one exact admitted generation. Source sharing never derives authority from a
credential name or an execution candidate's unrelated credential list.

The shared `snapshots::decision_source_credentials` helper validates the published
binding, source uniqueness, canonical lineage digests, strict reference order,
material presence, Bearer shape and pool key uniqueness. It returns references to
only the selected pool's supplied leases and emits a bounded error without secret
values. Bundle installation also verifies that the native-network source record
has the same lineage and that all lease validity windows are usable. Missing
source declarations, changed lineages, absent materials and ambiguous keys reject
the candidate snapshot. File and role-all adapters keep their existing in-process
source authorization.

## Existing workspace HMAC material

HiRoute's observation and native continuity interfaces use `[u8; 32]`. Both write
and previous-read HmacKey values therefore carry exactly 32 bytes. An all-zero
key or zero key_epoch is invalid. `snapshots::HMAC_KEY_BYTES` and
`validate_hmac_key_material` expose that shared material contract. The installer
still owns validity and key-epoch transition checks. Production material comes
from a cryptographically secure random source. The wire sample uses a clearly
synthetic 32-byte value and declares one source credential pool for interoperability.

## Optional internal Tier 2 service

`hiroute.tier2.v1.GatewayTier2` is compiled from its own proto and descriptor.
It adds `Announce` and `Receive` on the same management TLS/TokenReview listener
only under explicit Tier 2 deployment configuration. `GatewayControl` retains
exactly its two existing methods and its descriptor is unchanged.

The carrier preserves exact existing content v3, lifecycle v2 and gap v1 bytes
plus each record's original full `BundleVersion`. Feedback carries existing
AckV2/NackV1 JSON as a committed processed prefix, with no accounting watermark.
Announcements identify a stream pair within an explicit management holder grant
or an exact static tuple assignment, plus possible unknown volatile evidence.
A holder grant must join trusted WAL volume ownership; its first process/tuple
binding commits with the live Gateway session check. Changes require revocation and
a new authorization ID. Announcements never declare measured loss counts or
create execution authority. Every call uses the same projected token, fresh bound-Pod review,
arrival deadline and rotating TLS connection as control RPCs. A missing optional
service is unimplemented, never a fallback into the usage/accounting service.

## Managed content capture

`BundleManifest.managed_content_capture_enabled` is optional bool field 12.
An unset field retains the pre-extension manifest encoding and digest. Explicit
true enables policy authority for the validated bundle. False and absent grant
no authority. Field presence and value participate in the manifest digest. A
pre-extension receiver discards the field and rejects such a bundle because
its computed digest differs. Upgrade Gateway before authorizing managed capture.

`BundleManifest.managed_upstream_capture_enabled` is independent optional bool
field 13. Only explicit true grants continuous raw upstream-body capture. Absent
and false grant no authority, regardless of the content capture policy. The field
participates in the same manifest digest, and omission preserves older encoding.
Requests pin this authority with their installed bundle; validity-only renewals
preserve it. Management stores the toggle separately with revision CAS and binds
an enable to its current control epoch, so restored epochs begin disabled.
