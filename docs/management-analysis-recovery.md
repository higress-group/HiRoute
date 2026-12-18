# Retained analysis during epoch recovery

The serving epoch owns newly created analysis scopes and price leases. The
accounting epoch of each captured fact remains its original namespace. Recovery
must not equate these two coordinates or derive one epoch's R/E watermark from
another epoch's numeric value.

The internal additive storage foundation is:

- `observation_analysis_source.source_epoch`: nullable text. Existing single-era
  rows stay null and retain their original `control_epoch`; no backfill rewrites
  captured facts or source-row identities.
- `observation_analysis_epoch_member`: current-scope-owned membership with an
  explicit source epoch. This can retain the same physical session ID in separate
  proven namespaces without inventing a cross-epoch native continuation.
- The private scope body can carry an ordered recovery capture, original source
  revisions and per-source native/numeric pins. Absent capture data keeps the
  original single-era scope representation. Public query/journal/wire fields do
  not change.

Installation accepts either the complete prior analysis shape or the complete
new shape. A one-sided or wrong-kind addition is refused and preserved. The
normal migration-role installer applies the additive DDL transactionally; the
runtime role gains only its existing schema-default table permissions. No
serving read attempts DDL or historical projection repair.

[`observation_analysis_recovery_schema`](../crates/management-storage/tests/observation_analysis_recovery_schema.rs)
is an explicitly seeded native PostgreSQL schema regression. It prepares the
complete prior shape, preserves captured source/scope rows, repeats installation
and refuses an incomplete addition without filling it in. It is not a full
restore, epoch switch or six-view acceptance test.

The reader now uses this foundation at the formal `PgObservationStore` analysis
entry. It captures authoritative `ListScope` epochs and visibility, rejects
ambiguous logical request IDs, and retains one source-row watermark across all
facets and pages. Captured sources and metadata writes remain in the serving
scope; each source row carries its original epoch and is joined on its full
request/session/time coordinates.

Each source namespace resolves its own native R graph. Historical groups use
namespace-bound opaque analysis anchors. Equal raw session names do not prove
native continuation across a recovery boundary. If a raw selector denotes two
anchors, use the exact returned analysis anchor; the reader refuses an ambiguous
selection. The domain accepts portable physical session IDs and does not reserve
this opaque prefix: see [SessionId admission](../crates/domain/src/observation/identity.rs),
[envelope validation](../crates/domain/src/observation/execution_validation.rs)
and [committed session indexing](../crates/management-storage/src/observation_query/ingest.rs).
A legal current physical ID can therefore equal an old synthetic anchor. Before
any selector or keyword grouping, capture rejects one anchor owned by two source
epochs as corrupt; it does not silently merge them or change the single-era raw
anchor contract. Routing transitions run through the unchanged Observation reducer
separately per source epoch, so its physical-session predecessor map cannot join
unrelated namespaces. Only the resulting presentation records are interleaved.

The first ready monetary facet pins the existing immutable E of every source
namespace. The public R/E fields keep their serving-namespace coordinates; the
opaque scope binds the historical coordinate vector internally. It never adds
namespace clock values to invent a combined revision. Historical dirty sources
produce actual Pending/Stalled source counts and processing evidence; a read
does not reconcile or rewrite them. Current maintenance alone changes current
inputs. First pins acquire the source namespace locks before reading their E
heads. The outer query takes all required meta locks in the persisted trusted
lineage order, historical first and serving last, before acquiring any serving
meta lock. The E reader accepts only a non-serializable lock plan bound to that
backend/transaction; it never sorts or adds locks after holding current. This
matches cross-epoch erase admission and historical cleanup, avoiding a cycle.
The existing deferred-pin retry uses its original deadline. Live
current scopes retain their historical E intervals during derived lease GC.
Captured current-price P and the original pricing arithmetic remain unchanged.

Returned conversation content, contexts and routing reasons hydrate only their
exact captured source epoch. Current request/session tombstones still mask old
content and failure carriers; safe numerical data remains under the existing
content-only policy. A keyword scope is invalidated if deletion changes its
captured visibility vector. Full deletion changes the retained population and
invalidates the old scope instead of silently shrinking a bill. Native proof
cuts invalidate already used ancestry; a new view exposes gaps rather than
reconstructing a deleted predecessor. A token issued by a retired owner epoch
is stale in the new owner namespace. Each request rechecks current reader
capabilities and authoritative lineage without renewing scope expiry.

[`observation_analysis_recovery`](../crates/management-storage/tests/observation_analysis_recovery.rs)
is the prepared seeded native PostgreSQL six-view component. It covers
Conversations, Conversation, Routing, Switches, CostRanking and SavingsSummary;
namespace-isolated equal session names; paired current/old numeric pins; current
P reuse; old cursor refusal; run/content/search capability boundaries; duplicate
request refusal; current content/full erasure over old rows; keyword-scope
invalidation; and unchanged original request/numeric/body/reason projections.
Its recorded fixture subtotal is 90 micros; a later current-only usage settlement
creates a fresh subtotal 967 while the old E/P scope stays fixed. It uses the
normal maintenance entry to build numeric versions, not fabricated numeric
owner receipts. The fixture is explicitly seeded and does not establish a real
backup promotion or external invoice.

The coordinator runs the ignored native target against a fresh owned PG after
all reader changes are integrated, through the configured validation runner:

```sh
cargo test --locked -p hiroute-management-storage \
  --test observation_analysis_recovery \
  recovered_six_views_pin_each_source_epoch_without_crossing_deletion_or_cursor_authority \
  -- --ignored --exact --nocapture
```

Branch work performed source/format/diff checks only. Cargo, native execution and
full T18 owner/readiness acceptance remain at the coordinated integration gate.

The additional ignored unit-native vector
`analysis::recovery::locks::pg_tests::recovered_first_pin_waits_old_without_blocking_current_erase`
uses two real transactions, two nonzero current/checkpoint value contributions,
the public first-pin query and the actual current erase primitive. It pauses an
erase after its historical lock, observes the reader waiting on that backend,
and proves the next current lock remains available. A visibility change yields
a correct stale result; a fresh first pin still returns both known contributions.
NOWAIT is the test's cycle detector, not a product timeout change. This native
vector and the valid-current-ID anchor-collision vector are prepared for the
central lane, not claimed as executed in the source branch.
