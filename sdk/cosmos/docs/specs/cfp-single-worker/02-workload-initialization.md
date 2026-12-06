# Single-worker CFP - Workload initialization

> **Status:** Implemented (behind `unstable_change_feed_processor`)
> **Owners:** Cosmos DB Rust SDK team
> **Target crates:** `azure_data_cosmos_driver` (`change_feed::processor::bootstrap`), `azure_data_cosmos`
> **Updated:** 2026-12-06

## 1. Workload identity

Initialization prepares compatible workload records and complete lease coverage
through the provider selected according to `01a-lease-store-abstraction.md`.
It resolves source identity, which cannot happen in the I/O-free builder.
It does not acquire or renew partition leases, read change feed, or construct
a different provider.

The namespace is:

```text
workload_name_account_id_feed_database_rid_feed_container_rid
```

Use the lowercase Cosmos DB account ID from source account metadata rather than
parsing the client endpoint hostname, so global, regional, Private Link,
emulator, and custom endpoints resolve to the same account identity. Escape each
component's `%` as `%25` and `_` as `%5F` before joining with `_` (aligned with
Java and .NET prefix separation).
Worker identity is excluded. Credentials and regional routing must not change identity.
Recreated source RIDs must not reuse old checkpoints.

Validate identity, exact feed mode, record tags, required fields, and links before
reuse. Reject incompatible records with identifying errors. Never rewrite them,
fill missing fields, discard progress, or fall back to another provider.
Consistency, routing, and write mode remain the supplied client's responsibility.

## 2. Initialization

The `.info` record certifies that initialization completed with compatible,
durable lease coverage. Source processing cannot begin before that record exists.
A compatible marker allows ordinary initialization to be skipped, but does not
protect against incompatible records or later damage.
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
uncovered intervals. Partial overlap fails. Before `.info` exists, persisted
parent and child overlap is invalid even if union coverage is complete:
report IDs, preserve records, and do not publish `.info` or guess a repair.

Use forward-only matching: each comparison advances an iterator or fails.
Let `partition_count` be the number of topology entries and `lease_count` the
number of stored leases. Matching is `O(partition_count + lease_count)` after
sorting. Total work is
`O(partition_count log partition_count + lease_count log lease_count)`,
not a repeated scan of all leases per child.

### 3.1 Atomic uniqueness

IDs are `<min>-<max>` from normalized EPK bounds (for example `-FF`, `00-80`),
matching Java and .NET's EPK `LeaseToken` separator and remaining disjoint from
`.info` and `.lock`. Retries reuse the namespace and ID.
Cosmos maps them to deterministic item identity and uses create, not upsert.
HashMap tests share one map and mutex keyed by `(namespace, document ID)` and hold
the lock across existence-check and insertion. Separate maps or processes cannot
coordinate this way. Unique IDs prevent duplicate records, not overlapping coverage.

### 3.2 Interrupted split recovery on restart

Runtime splits follow the 3-step protocol in `06-topology-changes.md` (create
children, then conditionally delete the parent) without persisting separate
journal or retirement-fence documents. If a worker stops or crashes between
creating some children and deleting the parent, the parent lease remains in
storage with its persisted continuation. On restart, normal lease acquisition
loads all valid `lease` records; when the retained parent polls Cosmos DB, the
split response (`410/1002`) idempotently validates existing children without
rewinding their progress, creates any missing children, and deletes the parent.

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
| `lease` / deterministic bounds ID | The record contains the driver's canonical `FeedRange` JSON (`feed_range.Range.{min, max, isMinInclusive, isMaxInclusive}`), owner, continuation, heartbeat, and processing time. |

The following example shows a lease after acquisition and checkpoint persistence:

```json
{
  "id": "00-80",
  "record_type": "lease",
  "workload_identity": "orders_example_db-rid_container-rid",
  "feed_mode": "LatestVersion",
  "feed_range": {
    "Range": {
      "min": "00",
      "max": "80",
      "isMinInclusive": true,
      "isMaxInclusive": false
    }
  },
  "owner": "worker-01",
  "continuation_token": "opaque-change-feed-continuation",
  "last_heartbeat_at": "2026-11-20T18:40:00Z",
  "processed_at": "2026-11-20T18:39:00Z"
}
```

EPK bounds are hexadecimal, with an inclusive minimum and exclusive maximum. Initial leases
set owner, continuation, and both timestamps to null. Runtime children
inherit persisted progress according to `06-topology-changes.md`. `_etag` remains
provider metadata. No field is added merely to match Java serialization.
Similar names do not permit workload state to be shared between Java and Rust.
Unlike Java's mutation timestamp, `last_heartbeat_at` denotes ownership heartbeat.

`processed_at` is successful batch callback-completion UTC, not liveness or proof
of current durability, because Deferred storage can lag. Reads, empty pages, failed
callbacks, acquisition, and heartbeat do not advance it. Preserve it on retries.
The initial position is Now (`If-None-Match: *`), Beginning (LatestVersion only),
or a LatestVersion timestamp, as defined in `01-public-api-and-configuration.md`.
AllVersionsAndDeletes starts from Now. A saved continuation overrides the initial
position. Initialization never polls to establish that continuation, and a
retained parent keeps its bounds after a split.

Naming precedents:
[Java EPK serializer](https://github.com/Azure/azure-sdk-for-java/blob/e3d46ee89df351b0f2ff40a1c954262101d5ad3d/sdk/cosmos/azure-cosmos/src/main/java/com/azure/cosmos/implementation/changefeed/epkversion/ServiceItemLeaseV1.java#L336)
and [feed-range serializer](https://github.com/Azure/azure-sdk-for-java/blob/e3d46ee89df351b0f2ff40a1c954262101d5ad3d/sdk/cosmos/azure-cosmos/src/main/java/com/azure/cosmos/implementation/feedranges/FeedRangeInternalSerializer.java#L23).

## 5. Failure handling

Bootstrap has one monotonic deadline from initialization admission, using the
configured timeout, which defaults to 120 seconds. Identity resolution, claim waits,
discovery, creates, publication, and their retries consume it. Individual calls
do not receive a new bootstrap budget. The 600-second UTC claim lifetime is
authority, not an extension of that wait.

Claim cleanup is a separate phase after issued initialization work settles,
using the unified **30-second** internal lease-operation budget (defined in
`03-single-lease-ownership.md`) from cleanup admission, including provider calls
and retry waits. It can run after bootstrap failure or timeout so an unresponsive
provider cannot hang cleanup indefinitely while still allowing transient Cosmos
failovers or throttling to complete. Starting cleanup does not renew bootstrap or
permit further initialization writes. No total-stop deadline is implied.

Use the lease-store error classification rather than guesses based on backend
status. Retry eligible reads and listings and retriable `NotApplied` writes within
the original bootstrap deadline.
Conditional writes retain the expected version, and creates still need a valid claim.
Use the six-call limit and backoff in `03-single-lease-ownership.md` for each
logical provider I/O, including claim cleanup; bootstrap itself uses the
configured `bootstrap_timeout`, while claim cleanup shares the unified 30-second
internal lease-operation budget.
`NonRetriable` ends the attempt even when the outcome is uncertain. Conditional outcomes use
compatibility and claim rules, not a generic retry loop.

When a retriable mutation has an unknown outcome, recovery depends on what it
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

## 6. Verification

Covered by `azure_data_cosmos_driver::change_feed::processor::tests::bootstrap` and
`azure_data_cosmos::change_feed::processor::tests::initialization` (including
`classified_failures`, `provider_and_coverage`, and `scale_and_faults`):

- Account-ID case-insensitivity, `%`/`_` escaping, recreated RID isolation, and
  linear forward-only range matching (`O(discovered + stored)` comparisons).
- Partial initialization recovery (both before `.info` and with split parents
  covering children), rejection of overlapping pre-`.info` leases and unknown or
  legacy record formats without mutation.
- Competing claim/create winners, claim expiry and replacement takeover,
  readback reconciliation of `Unknown` lease/completion creates, bounded 30s
  claim cleanup after `bootstrap_timeout`, and transport fault recovery.
- Optional live scale tests (`live_1000_lease_initialization_pilot`,
  `live_100000_lease_initialization_timing`, `#[ignore]` by default).
