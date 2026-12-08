# Single-worker CFP - Handling partition splits and partition merges

> **Status:** Implemented (behind `unstable_change_feed_processor`)
> **Owners:** Cosmos DB Rust SDK team
> **Target crates:** `azure_data_cosmos_driver` (`change_feed::processor::processor_topology`), `azure_data_cosmos`
> **Updated:** 2026-12-06

## 1. Logical leases and physical partitions

The driver handles runtime topology changes while the SDK continues delivering
typed callbacks. Applications do not create or delete leases. This increment uses
the existing storage, ownership, processing, and cancellation contracts in
both feed modes.

A lease owns a logical EPK interval stored directly as the driver's canonical
`FeedRange` JSON, without a separate CFP range type or schema.
The physical partition ID and bounds are routing information, not ownership.

An initial lease takes its bounds from a discovered partition key range. A split
may divide that interval into intersections with the physical children. A merge
instead leaves the logical interval unchanged and routes it through a possibly
larger physical partition. Neither change may expand logical coverage, combine
independent continuations, skip unprocessed changes, or invent successful
processing.

## 2. Topology signals

Preserve CFP origin through planning and execution. Ordinary pull-reader recovery
must not hide CFP topology signals by replacing request nodes and returning an
ordinary page. Planning-time fan-out likewise enters CFP recovery **before**
hidden child reads. Keep pull-reader behavior and unrelated transport retries
unchanged. No application topology callback is introduced.

For HTTP 410 with substatus 1002, the driver refreshes overlapping topology before
deciding whether the logical lease needs splitting or only remapping. Substatus
1007 also starts recovery, but does not prove that topology has converged or that
the event is a split rather than a merge. Substatus 1008 indicates migration and
requires preserving the event and refreshing mapping as needed. Migration alone
does not justify child creation.

Other status and substatus combinations retain their existing classification.
A generic 410, or the same substatus under another HTTP status, is insufficient
evidence to replace leases.

Surface the acquisition, physical range, original status and substatus, and diagnostics.
Enter recovery on the event rather than waiting for later bootstrap or application
demand. Suspend that acquisition's polling and deduplicate its recovery while
preserving valid ownership maintenance, serialized mutations, and other leases'
progress. Empty, inconsistent, or stale
topology cannot justify guessed children, deletion, or a fabricated empty page.

## 3. Splitting a logical lease

Clip refreshed ranges to `[parent_min,parent_max)`. Multiple nonempty intersections
must exactly tile it without gaps, overlap, or expansion. Do not assume two children
or rely on parent IDs. One relevant mapping is remapping, even after a physical
split outside this logical scope.

No separate handoff journal or retirement-fence documents are persisted in the
lease store. A split proceeds in three ordered steps (matching the Java and .NET
Cosmos DB SDK model):

1. **Prepare & snapshot:** Suspend normal parent reads when the topology event
   or planning-time fan-out is detected. Refresh and validate online replacement
   ranges scoped to the parent lease's overlapping `FeedRange`
   (`resolve_overlapping_partition_key_ranges`, without listing leases or letting
   unrelated splitting partitions elsewhere in the container block recovery),
   settle any already-issued parent mutations (renewals or checkpoints),
   and capture the parent's latest confirmed persisted continuation token and
   `processed_at`. A failed poll, unsuccessful callback, or unconfirmed candidate
   contributes no progress. If only one intersection covers the parent, clear
   suspension and resume normal polling (physical merge/remap).
2. **Create all child leases:** For every clipped child interval, atomically
   create an unowned `lease` record carrying the child's deterministic bounds ID,
   clipped `feed_range`, derived child-scoped continuation token, inherited
   `processed_at` (including null), and null `owner`/`last_heartbeat_at`.
   - If a child create returns `AlreadyExists` (for example, resuming after an
     interrupted split), read and validate that existing child lease (matching
     workload identity, feed mode, bounds, and valid scoped continuation)
     without overwriting or rewinding any progress it has already made.
   - If a retriable create fails with `Unknown` write outcome, read back the
     child and accept it only if present and valid; otherwise fail recovery
     without deleting the parent.
3. **Conditionally delete the parent lease:** Only after **every** child lease
   is durably confirmed, re-lock the parent's serialized mutation state and
   conditionally delete the parent lease using its latest confirmed version
   (which renewal may have advanced). Confirmed deletion (`Applied` or
   `NotFound`) marks the parent context `Deleted` (`LeaseLifecycle::Deleted`) so
   renewal and shutdown release do not touch it.
4. **Acquire new children:** Acquire newly created unowned child leases through
   fresh normal ownership acquisitions (`03-single-lease-ownership.md`) and
   enqueue them for processing.

Because the parent lease is never deleted until all children exist durably,
there is no crash point where neither parent nor children exist. Because Cosmos
DB stops serving documents on a split physical partition (`410/1002`), an
interrupted split where both the parent and some children exist cannot cause
duplicate processing from the parent, and ordering is only per physical partition.

| Child data | Required value |
| --- | --- |
| ID and scope | The child uses the deterministic normalized-boundary ID defined by bootstrap and the clipped EPK `FeedRange` for its requests. |
| Tag, identity, and mode | The child is a `lease` record with the same workload, source, feed mode, and provider. |
| Continuation | The driver derives a child-scoped envelope that preserves server progress. It adapts scope metadata rather than ordering opaque tokens or blindly copying a parent-scoped envelope. |
| No saved progress | The configured start rules still apply. Absence is different from an invalid token and cannot justify discarding a valid continuation. |
| `processed_at` | The child inherits the parent's persisted value, including null. It is not replaced with topology time or treated as evidence of child processing. |
| Owner and heartbeat | Both are null because the child does not inherit parent authority. |
| Version and runtime state | The child uses its returned version and a fresh acquisition. Parent receipts, locks, callbacks, counters, and validity are not transferred. Shared cancellation still applies. |

## 4. Durable records

Splits persist only standard `lease` records using the single tagged schema in
`02-workload-initialization.md` and the operations in
`01a-lease-store-abstraction.md`. No `.handoff.*` journals, `retirement_fence`
tombstones, or extra link fields are written to the lease store; the lease
container stays `O(active partitions)`.

## 5. Retries, restart, and cancellation

### 5.1 Bounded stage recovery

Each recovery stage (topology refresh, child creation/validation across all
children, and parent deletion) uses a 30-second monotonic deadline and the retry
limit, backoff, and error-classification rules in `03-single-lease-ownership.md`.
Parent mutations also obey ownership validity.

- If child creation fails partially, already-created children remain in storage
  (never rolled back) and the parent lease is **not** deleted.
- Parent deletion may be retried only when the failure is classified as
  `NotApplied` and ownership validity remains. A conflict or `Unknown` deletion
  outcome ends the parent context without blindly re-reading and deleting again.
- Once child creation and parent deletion succeed, child acquisition follows
  `03-single-lease-ownership.md`. Failure to acquire a child never recreates the
  parent or discards child progress.

### 5.2 Interrupted splits on restart

If a worker crashes or stops after creating one or more children but before
deleting the parent:

- Startup validates `.info` and loads all valid `lease` records without walking
  a persisted split graph.
- Unowned children are acquired and processed normally.
- When the retained parent lease is acquired and polled, Cosmos DB returns
  `410/1002`, which re-runs the idempotent 3-step split: existing children
  return `AlreadyExists` and are validated without rewinding progress, any
  missing children are created from the parent's saved continuation, and the
  parent is conditionally deleted.
- If parent deletion had already applied before a lost response, the parent is
  absent on restart and all children are already present and acquired normally.

### 5.3 Cancellation

Cancellation follows `05-shutdown-and-restart.md`. It prevents new recovery
work, settles issued writes under their original budgets, and preserves both
confirmed records and uncertainty. If cancellation fires after child creation
has started, Deferred shutdown does not flush superseded unsaved parent progress
(children inherit only persisted progress), while still safely releasing the
parent lease if it has not been deleted.

## 6. Merging and remapping physical partitions

After a physical merge, each lease retains its logical EPK interval, continuation,
and valid authority. Only physical routing changes. For example, leases covering
`["","40")` and `["40","80")` retain their different saved positions when both
map to physical interval `["","80")`. Requests must not widen to the whole
merged partition, and the driver must not consolidate checkpoints or delete a
lease solely because of the merge. The logical lease count need not decrease.

Precedents: Java
[split](https://github.com/Azure/azure-sdk-for-java/blob/ea391ae3501579368690064209e5c0dd904c0e95/sdk/cosmos/azure-cosmos/src/main/java/com/azure/cosmos/implementation/changefeed/epkversion/feedRangeGoneHandler/FeedRangeGoneSplitHandler.java),
[merge](https://github.com/Azure/azure-sdk-for-java/blob/ea391ae3501579368690064209e5c0dd904c0e95/sdk/cosmos/azure-cosmos/src/main/java/com/azure/cosmos/implementation/changefeed/epkversion/feedRangeGoneHandler/FeedRangeGoneMergeHandler.java),
and [.NET EPK synchronizer](https://github.com/Azure/azure-cosmos-dotnet-v3/blob/a31010044dedd847b82bd24618b2f144b0172daf/Microsoft.Azure.Cosmos/src/ChangeFeedProcessor/Bootstrapping/PartitionSynchronizerCore.cs).

## 7. Verification

Covered by `azure_data_cosmos_driver::change_feed::processor::tests::processor_topology`,
`azure_data_cosmos::change_feed::processor::tests::topology` (local emulator +
both feed modes and lease providers), and
`tests/split_tests/cosmos_change_feed_processor_split.rs` (unit oracle +
authorized live service splits):

- Scoped overlapping range refresh verifying that an unrelated `Splitting`
  partition elsewhere in the container does not block an online parent's
  recovery (`unrelated_splitting_range_does_not_block_online_parent_recovery`).

- Continuous ingestion across live splits and re-splits verifying clipped child
  coverage, inherited progress, child creation before conditional parent
  deletion, zero residual journal/fence records, and complete typed readback.
- One parent splitting directly to three physical intersections without hidden
  pull-reader fan-out reads.
- Response loss and cancellation during child creation, parent deletion, and
  child acquisition, plus interrupted partial-split recovery preserving
  already-progressed children.
- Physical merges retaining independent logical leases and continuations,
  followed by a subsequent split across those logical bounds.
- Missing `.info` and unknown `record_type` values failing closed without
  mutating storage.

Live service split execution uses `force_split_and_wait` in
`tests/split_tests/cosmos_query_split.rs` (see `sdk/cosmos/azure_data_cosmos/dev/dev.md`
for required environment variables and cleanup rules).
