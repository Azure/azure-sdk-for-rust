# Single-worker CFP - Workload initialization

> **Spec status:** Draft
> **Revision:** 11
> **Implementation:** Reconciliation required
> **Last verified revision:** 8
> **Evidence:** 2026-11-25 uncommitted revision-8 reconciliation/verification with ownership revision 6: session `32129303-be82-408f-9770-5ca8f2da909c`, `files/03r6-validation-report.txt`, `files/03r6-tested-files.json`, `files/03r6-validation-summary.json`, `files/03r6-final-full-tests.log`, `files/03r6-analyzer.log`. Current HashMap/emulator/four-account scenarios, parent/linear checks, three 100,000-lease rounds, and transport faults passed after field reconciliation. Prior revision-7 verification: `files/r7-barrier-validation-report.txt`, `files/r7-barrier-tested-files.json`, `files/r7-barrier-analyzer.log` (12/12 corrected crash-setup cases); initial rerun `files/r7-live-validation-report.txt`, `files/r7-live-summary.json`, `files/r7-live-before-hashes.json`, `files/r7-live-analyzer.log` (88 passed, 8 subsequently resolved crash-setup failures; scale/faults passed). Earlier local reconciliation: `files/client-policy-validation-report.txt`, `files/client-policy-tested-files.json`, `files/client-policy-full-tests.log`, `files/client-policy-analyzer.log`; revision-5 validation `files/r5-validation-report.txt`, `files/r5-full-tests.log`, `files/r5-linear-tests.log`, `files/r5-analyzer.log`; `files/revised-final-init-tests.log`, `files/revised-full-tests.log`, `files/revised-analyzer.log` (2026-11-24) and live/scale results (2026-11-20, turns 5-6) predate this contract.
> **Date:** 2026-11-19
> **Updated:** 2026-12-02

## 1. Workload identity

Initialization prepares compatible workload records and complete lease coverage
through the provider selected according to `01a-lease-store-abstraction.md`.
It resolves source identity, which cannot happen in the I/O-free builder.
It does not acquire or renew partition leases, read change feed, or construct
a different provider.

The namespace is:

```text
workload_name|account_id|feed_database_rid|feed_container_rid
```

Use the lowercase Cosmos DB account ID from source account metadata rather than
parsing the client endpoint hostname, so global, regional, Private Link,
emulator, and custom endpoints resolve to the same account identity. Escape each
component's `%` as `%25` and `|` as `%7C` before joining.
Worker identity is excluded. Credentials and regional routing must not change identity.
Recreated source RIDs must not reuse old checkpoints.

Validate identity, exact feed mode, record tags, required fields, and links before
reuse. Reject incompatible records with identifying errors. Never rewrite them,
fill missing fields, discard progress, or fall back to another provider.
Consistency, routing, and write mode remain the supplied client's responsibility.

## 2. Initialization

The `.info` record certifies that initialization completed with compatible,
durable lease coverage. Source processing cannot begin before that record exists.
A compatible marker allows ordinary initialization to be skipped, but it does
not bypass the handoff validation described below or protect against later damage.
Optional restart verification cannot compensate for incomplete initialization.

When completion is absent, initialization proceeds in this order:

1. The initializer obtains a confirmed `.lock` claim within the bootstrap timeout
   and checks completion again.
2. While the claim is valid, it discovers current topology, reconciles existing
   leases, and creates only missing records using deterministic IDs and atomic
   create-if-absent. Independent creates run concurrently. This contract does not
   prescribe a CPU-count-based cap or require unlimited concurrency.
3. It publishes `.info` only after every required write is confirmed durable and
   the resulting logical coverage is compatible, complete, and non-overlapping.
   Publication is create-only. An existing marker must be validated, and late or
   duplicate publication must satisfy the same conditions.
4. On success or failure, it waits for issued work to settle and conditionally
   releases its confirmed claim, preserving both the primary and cleanup errors.

The claim reduces duplicate work. It does not grant partition ownership or
atomically fence publication of `.info`. Claim expiry neither cancels issued
writes nor invalidates coverage that was already completed.

On authority loss or terminal failure, the initializer stops admitting creates
and accounts for outstanding work. Successful partial writes remain for the next
attempt to reconcile. Missing records require safe progress recovery or an error,
not a reset to Now. Bootstrap plans stay in memory rather than a `.plan` record.

## 3. Coverage and document uniqueness

Normalize EPK bounds, sort, reject distinct overlapping ordinary leases, and
combine only adjacent intervals. Repeated identical listings are not distinct
leases. A persisted parent covering discovered child topology is retained with
its continuation unchanged. Initialization does not create those child leases.
Match by bounds, not physical IDs or `parents` metadata.

For each discovered `[child_min, child_max)`, existing coverage contains it when
`covered_min <= child_min && child_max <= covered_max`. Create only wholly
uncovered intervals. Partial overlap fails. Persisted parent and child overlap
without a validated runtime handoff is invalid even if union coverage is complete:
report IDs, preserve records, and do not publish `.info` or guess a repair.

Use forward-only matching: each comparison advances an iterator or fails.
Let `partition_count` be the number of topology entries and `lease_count` the
number of stored leases. Matching is `O(partition_count + lease_count)` after
sorting. Total work is
`O(partition_count log partition_count + lease_count log lease_count)`,
not a repeated scan of all leases per child.

### 3.1 Atomic uniqueness

IDs are `lease.<min>.<max>` from normalized bounds. Retries reuse the namespace and ID.
Cosmos maps them to deterministic item identity and uses create, not upsert.
HashMap tests share one map and mutex keyed by `(namespace, document ID)` and hold
the lock across existence-check and insertion. Separate maps or processes cannot
coordinate this way. Unique IDs prevent duplicate records, not overlapping coverage.

### 3.2 Handoff-aware startup

Before normal acquisition, validate an ID-indexed graph under
`06-topology-changes.md`, even with `.info` present and restart verification off.
Runtime handoff state without compatible `.info` is invalid.

If a parent is linked to an immutable journal, it remains suspended while the
driver validates the frozen parent snapshot and complete ordered child manifest.
Matching child records may coexist in storage but remain blocked. The parent
interval contributes coverage only once.

Coverage transfers to the children, or valid descendants, only after positive
conditional confirmation of the retirement fence and validation of the successors.
Journals and fences are never acquired as leases. Validation checks the journal
and child IDs, intervals, incoming and outgoing links, frozen parent data, and
lineage. It preserves progressed children and follows retired children through
their fences and journals.

An unreferenced preparation journal grants no authority, coverage, or right to
create children. Missing links, cycles, gaps, conflicting manifests, and unrelated
overlap fail validation. A potentially progressed child must never be recreated
from its original seed.

Partial or stale listings and absent reads are not retirement proof. Recovery
of a validated pending handoff follows `06-topology-changes.md`, including its conditional fencing and positive
confirmation before normal conditional acquisition. This exception is not generic
takeover or permission to accept arbitrary overlap. Runtime journals are not
bootstrap `.plan` records.

## 4. Stored records

All coordination records use one schema with a required `record_type`.
There is no format-version field or alternate execution path. Every record
carries `id`, `record_type`, `workload_identity`, and `feed_mode`.
Use identical snake_case names in Rust and JSON without casing-only Serde renames.
The provider handles physical mapping and returns its opaque version separately.

| Type / ID | Additional fields and meaning |
| --- | --- |
| `info` / `.info` | The record certifies successful initialization. It has no incomplete state or persisted partition plan. |
| `initialization_claim` / `.lock` | The record contains `worker_name` and UTC `expires_at`, set to current UTC plus **600 seconds** on creation or takeover. The claim is not renewed. Takeover of an expired claim uses its observed version, and release is conditional. Native TTL is optional cleanup. |
| `lease` / deterministic bounds ID | The record contains EPK `feed_range.range.min` and `max`, owner, continuation, heartbeat, processing time, and the nullable handoff links shown below. |
| `handoff` / journal ID | This immutable runtime successor manifest is defined in `06-topology-changes.md`. |
| `retirement_fence` / old parent ID | This retained non-lease record is defined in `06-topology-changes.md`. |

The following example shows a lease after acquisition and checkpoint persistence:

```json
{
  "id": "lease.00.80",
  "record_type": "lease",
  "workload_identity": "orders|example|db-rid|container-rid",
  "feed_mode": "LatestVersion",
  "feed_range": { "range": { "min": "00", "max": "80" } },
  "created_by_handoff_id": null,
  "pending_handoff_id": null,
  "owner": "worker-01",
  "continuation_token": "opaque-change-feed-continuation",
  "last_heartbeat_at": "2026-11-20T18:40:00Z",
  "processed_at": "2026-11-20T18:39:00Z"
}
```

EPK bounds are hexadecimal, with an inclusive minimum and exclusive maximum. Initial leases
set owner, continuation, both timestamps, and both links to null. Runtime children
inherit persisted progress and their creating link according to the topology
specification. `_etag` remains provider metadata. No field is added merely to match Java serialization.
Similar names do not permit workload state to be shared between Java and Rust.
Unlike Java's mutation timestamp, `last_heartbeat_at` denotes ownership heartbeat.

`processed_at` is successful batch callback-completion UTC, not liveness or proof
of current durability, because Deferred storage can lag. Reads, empty pages, failed
callbacks, acquisition, and heartbeat do not advance it. Preserve it on retries.
The initial position is Now (`If-None-Match: *`) or a LatestVersion timestamp,
as defined in `01-public-api-and-configuration.md`. AllVersionsAndDeletes starts
from Now. A saved continuation overrides the initial position. Initialization
never polls to establish that continuation, and a retained parent keeps its
bounds after a split.

Naming precedents:
[Java EPK serializer](https://github.com/Azure/azure-sdk-for-java/blob/e3d46ee89df351b0f2ff40a1c954262101d5ad3d/sdk/cosmos/azure-cosmos/src/main/java/com/azure/cosmos/implementation/changefeed/epkversion/ServiceItemLeaseV1.java#L336)
and [feed-range serializer](https://github.com/Azure/azure-sdk-for-java/blob/e3d46ee89df351b0f2ff40a1c954262101d5ad3d/sdk/cosmos/azure-cosmos/src/main/java/com/azure/cosmos/implementation/feedranges/FeedRangeInternalSerializer.java#L23).

## 5. Failure handling

Bootstrap has one monotonic deadline from initialization admission, using the
configured timeout, which defaults to 120 seconds. Identity resolution, claim waits,
discovery, creates, publication, and their retries consume it. Individual calls
do not receive a new bootstrap budget. The 600-second UTC claim lifetime is
authority, not an extension of that wait.

Claim cleanup is a separate phase after issued initialization work settles:
five seconds from cleanup admission, including provider calls and retry waits.
It can run after bootstrap failure or timeout. Starting cleanup does not renew
bootstrap or permit further initialization writes. No total-stop deadline is
implied.

Use the lease-store error classification rather than guesses based on backend
status. Retry eligible reads and listings and retryable `NotApplied` writes within
the original bootstrap deadline.
Conditional writes retain the expected version, and creates still need a valid claim.
Use the six-call limit and backoff in `03-single-lease-ownership.md` for each
logical provider I/O, including
claim cleanup, but use this section's phase deadlines rather than its 30-second
ownership-operation budget.
`NonRetryable` ends the attempt even when the outcome is uncertain. Conditional outcomes use
compatibility and claim rules, not a generic retry loop.

When a retryable mutation has an unknown outcome, recovery depends on what it
was trying to write:

- An uncertain claim creation or takeover ends the attempt without authority.
  A matching owner name or a version read afterward does not authorize creates
  or cleanup.
- An uncertain lease creation may be reconciled by reading and validating
  compatible persisted coverage. If that cannot be confirmed, the attempt fails
  and preserves partial state.
- An uncertain `.info` publication requires reading and validating the marker.
  An absent, unreadable, or incompatible marker cannot establish success.
- An uncertain claim release is reported as unresolved cleanup. It does not
  authorize adoption of a replacement version, and any primary failure is retained.

Timeout without a result is uncertain and grants no extra budget. Absence does
not exclude a late commit. Never delete partial records, reset progress, switch
providers, or restart deadlines to recover.

## 6. Acceptance

Use the real initializer with scripted `PartitionKeyRange` topology, controlled
time, and atomic HashMap and Cosmos providers. This requires no public topology-
injection API. In the baseline fixture, IDs 0, 1, 2, and 3 cover `["","40")`,
`["40","80")`, `["80","C0")`, and `["C0","FF")`. Emulator variants use actual `/pkranges` from
`ContainerConfig::with_partition_count`, `split_partition`, and
`drain_pending_control_plane`, not assumed scripted bounds.

- In a successful run, verify four unowned leases with null progress, links, and
  timestamps for either supported start. The claim expires 600 seconds after
  creation, and no change feed poll occurs. Two held creates must overlap, while
  `.info` waits for every required create. Missing or unknown tags must fail.
- Interrupt the initial worker after leases 0 and 1 persist but before the other
  creates reach storage. Keep its claim, including after expiry. A replacement worker cannot take
  over early. After 600 seconds it conditionally takes over, preserves the first
  two payloads and versions, creates only leases 2 and 3, and publishes `.info`.
- Repeat that interruption with topology 0 replaced by children 4 and 5 covering
  `["","20")` and `["20","40")`. Preserve parent 0 and lease 1, and create only
  leases 2 and 3. Repeat without ancestry metadata and with missing-parent and
  partial-overlap variants.
- Without a crash, store `["","40")` and `["40","FF")` but no `.info`. Discovering
  split children must permit completion without changing those leases or creating
  children, even when `parents` metadata is absent.
- Persist a parent and some or all child records without a valid handoff.
  Initialization must report the conflicting IDs, preserve payloads and versions,
  and publish no `.info`. Complete union coverage cannot hide the overlap.
- Exercise multiple input sizes with parents, children, gaps, and unsorted input.
  Select exactly the missing intervals. The number of matching comparisons must
  not exceed the sum of the topology-entry and stored-lease counts, excluding
  sorting and I/O.
- Verify one winner for competing same-key creates and replacements, unchanged
  payloads after conflicts, namespace isolation, and rejection of stale versions
  after deletion and recreation. A fresh provider shares backing state, not the
  previous worker's local state.
- Distinguish failures before a write from lost responses after application.
  Verify the recovery rules above, including a late commit after an absent read.
  Such a read must not cause premature success or destructive cleanup.
- Verify that resolution, claim waits, and parallel creates share the bootstrap
  deadline. After issued work settles, claim cleanup has five seconds even after
  bootstrap timeout. Its failure remains visible.
- With `.info` present and restart verification disabled, keep partial linked
  children blocked. Reject damaged links, manifests, and coverage while preserving
  progressed descendants, nested handoffs, journals, and fences.

Do not fabricate storage success or bypass concurrency checks. HashMap persistence
across attempts is not process-crash durability. Use isolated namespaces and
test-owned cleanup. For authorized live validation, run the shared scenarios,
repeat creation of 100,000 leases after provider changes. Record counts, `.info`,
timing, warm behavior, and configuration. Exercise 429, 503, and connection faults,
including persistent failures and lost responses. Keep supplied-client policy unchanged.
Follow the reporting guidance in `index.md`. Prior or ignored runs do not verify
this revision.
