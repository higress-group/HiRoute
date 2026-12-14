# Value reads after a management epoch recovery

The PostgreSQL value reader uses the current serving workspace's verified
`observation_recovery_lineage.read_epochs`. It reads the checkpoint epochs without
writing them; ordinary new ingestion stays in the serving epoch. An ordinary
single-epoch component store keeps its original scope. Missing readiness,
operator lineage or reader workspace authority does not become an empty success.

[The value entry](../crates/management-storage/src/observation_query/value.rs)
captures one shared `recovery::ListScope`, per-epoch visibility vector and global
request watermark inside a read-only repeatable-read transaction. Both the report
summary and each UTC day use that same capture. The shared list population rejects
one logical request ID present in two admitted accounting epochs instead of
charging it twice. After commit, the reader rechecks the admitted epoch list and
visibility vector, then the reader's existing cancellation, expiry and deadline.

The [amount/usage aggregate](../crates/management-storage/src/observation_query/value/aggregate.rs)
retains the existing request-pinned amounts, currency and valuation-kind buckets,
reported-only usage, weighted input-cache ratio, missing contributions and overflow
behavior. Historical prices are not recomputed with the current publication.
Equal amounts or equal session IDs are not duplicate-fact evidence: distinct
requests in the same session across epochs still contribute independently.

Time bounds remain `[from_ms, to_ms)`. Session- or allowed-run-scoped queries use
only authorized retained detail, preserve the detail retention cutoff, and never
read global archive buckets to fill a missing session/run. Global value queries
can read the existing daily archives. Only a complete UTC day contributes an
archive amount; an intersecting partial day sets the existing archive-boundary
partial flag. Currency and Plan filtering retain their existing meanings.
Archive queries batch the admitted epochs rather than issuing one query per epoch.

The [retained-value reader](../crates/management-storage/src/observation_query/value/archived.rs)
applies the current deletion policy to checkpoint values:

- Content-only deletion keeps numerical values.
- Full deletion hides session/run detail. With `delete_rollups=false`, global
  complete-day value remains available under the existing archive policy. A
  historical request that cannot be rewritten into an archive is projected as
  that retained daily value during the read; its original row stays unchanged.
- `delete_rollups=true` removes the affected retained global contribution,
  including typed archive rows from historical admitted epochs. A current
  session deletion cannot expose an old copy merely because the old epoch is
  read-only.

Existing single-epoch legacy import accounting remains unchanged. For admitted
historical legacy contributions with a session identity, the reader recomputes
the original legacy bucket semantics after applying deletion fences. An optional
legacy natural-retention contribution can instead use an opaque HMAC of its
request as the session key, with no reverse session map. If such a contribution
falls in the selected range/Plan/currency and an admitted delete-rollups fence
makes its session membership unverifiable, the report fails closed as unavailable.
It does not guess which charge to retain, restore deleted values, or write a new
mapping into an old epoch. This is a bounded unsupported combination, not a new
legacy import or migration task.

The prepared native component regression is
[`observation_value_recovery`](../crates/management-storage/tests/observation_value_recovery.rs).
It uses an explicitly seeded owned PostgreSQL fixture and the formal
`PgObservationStore` reader. It covers old/current/archive amounts (37+23+13),
weighted usage/cache, UTC days and half-open bounds, currency and run authority,
expired detail, duplicate-ID refusal, content-only/full deletion, retained versus
deleted rollups and unchanged original checkpoint rows. The fixture annotations
and evidence identify this as a seeded reader component; it does not establish
actual dump restoration, epoch promotion, owner readiness or whole T18 acceptance.

After integration, the validation owner runs this ignored native case against a
new explicit owned fixture; it is not run by an ordinary zero-case test selection:

```sh
cargo test --locked -p hiroute-management-storage \
  --test observation_value_recovery \
  restored_value_reads_combine_epochs_without_duplicate_billing_or_erasure_revival \
  -- --ignored --exact --nocapture
```

The existing aggregate regressions now live under
`observation_query::value::aggregate::tests`; their arithmetic behavior and vectors
are unchanged. Build and native execution belong to the unified integration gate.
