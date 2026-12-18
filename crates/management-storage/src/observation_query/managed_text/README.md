# PostgreSQL managed text

`PgObservationStore` implements the current local managed-text operation surface
using the same `hiroute_observation::managed_text` inputs, references and errors.
The existing T95 driver owns its admitted PG pool, cursor authority and control
epoch; T17 serving admission and backup draining apply to these operations.
There is no SQLite or file-body fallback. Callers must derive an authorized scope
and check content permission before using the trusted internal port. A reference
is a locator and visibility witness, never an access grant.

`managed_text_put`, `append`, `finish`, `resolve` and bounded `read` preserve stable
event IDs, exact retry payloads, immutable contiguous ordinals, original deadlines
and deletion generations. Chunk bytes and state commit in a synchronous PG
transaction, so no object-write journal is needed for new PG writes. Scope locks
serialize page selection and erasure. Reads check SHA256 and bound each page to
16 chunks / 1 MiB. Expired, deleted and cross-scope references do not yield bytes.

Deletion preview/apply retains the local generation/count CAS and exact retry
receipt. PG body erasure commits with the tombstone. External native cleanup stays
pending until `managed_text_native_gc_ack_exact` verifies its scope, generation
and through time. Existing T95 retention runs bounded expiry and PG object GC;
it does not invent a native-cleanup success. These APIs are available to the
management task/native owner when it installs that consumer.

The new tables are installed and admitted through the existing observation schema
migration. Missing complete prior namespace is installable; a partial/wrong-kind
namespace is rejected. Source-only implementation adds no new transport endpoint
or independent key store.

Explicit T96 import supports pending/complete/deleted references, scope barriers,
original unfinished chunk journals and cleanup jobs with their original identities. It reads source-managed assets through the
verified manifest into actual PG chunk rows and reconciles bytes/metadata again.
Progress imports copy the committed window, segments, byte offsets, digests and
global FIFO/clock directly into the production progress tables; they do not replay
append calls. Pending native cleanup and unrelated task consumers retain their gates.
No staged source row substitutes for a serving reader or completed cleanup.

All compilation, tests and DB qualification remain deferred to the final actual
main run. `tests.rs` contains an ignored, explicitly-owned native PG parity case
covering Local/PG IDs, chunk replay/conflict, reopen/page bytes, scope rejection,
exact delete replay/native ACK and original expiry. It has not run.

## Pending chunk recovery

A Local `ready=0` chunk names an accepted digest, size and ordinal, even when its
file is absent or partial. Import retains that intent in the production pending
chunk table, separate from readable committed chunks. The original reference
remains Pending with the same committed count and retention deadline. `read`
returns only the published prefix and `finish` rejects an unpublished intent.
`managed_text_recover_pending_chunk` commits captured bytes only when their full
length and SHA256 match the original intent, then atomically publishes the chunk,
advances its original count and removes the intent. Identical retry observes the
committed chunk. Missing/partial bytes return false and remain pending; replaying
the original payload through `append` completes it, while a different payload
conflicts. No data is synthesized or given a fresh TTL. Deletion/expiry rejects
replay and removes provisional bytes through the existing GC.

Normal T95 maintenance selects a bounded set of live fully captured intents and
runs this same recovery method, so a process restart resumes proven writes without
a caller manufacturing success. Missing/partial intents remain for original
payload replay; the reference stays Pending until the producer's normal finish.

The precise insufficient-evidence case is an unpublished original digest/size
whose full bytes were never durable (or only a prefix exists). The digest cannot
reconstruct those bytes. It prevents automatic completion, not truthful import of
the Pending reference and its original replay contract. A missing or corrupt
`ready=1` live chunk remains rejected by source admission.

## Progress windows

The PG producer/reader/GC follow the Local progress types: immutable original run
creation, scope visibility, segment reset with Gap, head eviction with Evicted,
UTF-8 byte cursors, 32 KiB pages and a fresh privacy check after snapshot reads.
Writes keep the existing 1 MiB/run, 64 MiB/global and 4096-block budgets, merging
64 KiB tail blocks and preserving FIFO order. Clock-before-scope lock ordering
serializes trimming; deletion only changes its scope fence and GC later reclaims
hidden progress bytes. Existing T95 retention invokes bounded progress GC.

The new ignored cases cover Local/PG progress parity, reopen/reset/eviction/privacy,
pending missing/partial/full bytes, exact replay/conflict, and a source-API-built
nonempty progress/Pending import followed by interrupted-consumer reopen. They are
source-written only and have not run before integration.
