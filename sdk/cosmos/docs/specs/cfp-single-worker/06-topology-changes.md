# Single-worker CFP - Handling partition splits and partition merges

> **Spec status:** Ready
> **Revision:** 7
> **Implementation:** Reconciliation required
> **Last verified revision:** None
> **Evidence:** Session 32129303-be82-408f-9770-5ca8f2da909c; uncommitted revision-6 reconciliation in `06r6-validation-report.txt`. Local: 4,931 passed, 0 failed, 487 ignored; actual service AVAD splits: 2 passed across HashMap/Cosmos, with complete typed readback, ordered handoff and durable child progress. Independent cleanup confirmed. LV service-split coverage remains unexecuted under the approved AVAD-only scope; earlier timestamp/TTL gaps remain separate. Prior revision-5 evidence: `06r5-validation-report.txt` (4,927 local passed; 11 scoped topology passed; 5 latest live storage/reconciliation passed; actual emulator split/re-split ingestion both modes/providers).
> **Date:** 2026-11-26
> **Updated:** 2026-12-01

## 1. Logical leases and physical partitions

The driver handles runtime topology changes while the SDK continues delivering
typed callbacks. Applications do not create or delete leases. This increment uses
the existing storage, ownership, Eager processing, and cancellation contracts in
both feed modes. Deferred persistence and balancing remain separate increments.

A lease owns a logical EPK interval. Its persisted `feed_range.range` is restored
as the existing driver `FeedRange`, without a new public range type or schema.
The physical partition ID and bounds are routing information, not ownership.

An initial lease takes its bounds from a discovered partition key range. A split
may divide that interval into intersections with the physical children. A merge
instead leaves the logical interval unchanged and routes it through a possibly
larger physical partition. Neither change may expand logical coverage, combine
independent continuations, skip unprocessed changes, or invent successful
processing. Parent and child leases must never process overlapping coverage.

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

For a parent without a pending journal, the handoff proceeds in the following
order. These are protocol steps, not additional persisted phase fields.

1. Suspend normal parent reads when the topology event or planning-time fan-out
   is detected. Validate replacement topology and settle issued parent mutations.
   Capture the latest confirmed persisted document and version. A failed poll,
   unsuccessful callback, or unconfirmed candidate contributes no progress.
2. Derive the child resume state and create an immutable journal. Then
   conditionally set the parent's `pending_handoff_id` using the captured version.
   Keep snapshotting, journal creation, and linking serialized against parent
   mutations. A failed link invalidates preparation and authorizes no children.
   A confirmed link permanently disables parent polling and checkpoints.
3. Atomically create or validate every child in the manifest. Independent creates
   may overlap, but all required children and their safe resume state must be
   durable before the parent is deleted. Partial children remain for recovery
   rather than being rolled back or rewound.
4. Conditionally delete the parent using valid transition authority and its
   latest confirmed version, which renewal may have advanced. Serialize this
   mutation with all other parent writes. Confirmed deletion ends the context,
   and late results cannot revive it.
5. Establish or positively confirm a retirement fence at the exact old parent
   namespace and ID. An absent read or unknown write outcome is not retirement
   proof. The confirmation procedure is described below.
6. Only after retirement is proven and successors are validated may children be
   acquired through fresh normal contexts and begin polling. They inherit no
   parent authority and cannot overlap its retirement.

If already linked, reconcile the existing immutable journal instead of changing
the link or manifest. Keep valid parent maintenance while preparing recovery, but never
hold a worker-wide I/O lock. Delete and fence are separate operations, not a
multi-record transaction. Absence or uncertain deletion never activates children.

| Child data | Required value |
| --- | --- |
| ID and scope | The child uses the deterministic normalized-boundary ID defined by initialization and the clipped EPK `FeedRange` for its requests. |
| Tag, identity, and mode | The child is a `lease` record with the same workload, source, feed mode, and provider. |
| Continuation | The driver derives a child-scoped envelope that preserves server progress. It adapts scope metadata rather than ordering opaque tokens or blindly copying a parent-scoped envelope. |
| No saved progress | The configured start rules still apply. Absence is different from an invalid token and cannot justify discarding a valid continuation. |
| `processed_at` | The child inherits the parent's persisted value, including null. It is not replaced with topology time or treated as evidence of child processing. |
| Owner and heartbeat | Both are null because the child does not inherit parent authority. |
| Links | `created_by_handoff_id` references the journal, and `pending_handoff_id` is null. |
| Version and runtime state | The child uses its returned version and a fresh acquisition. Parent receipts, locks, callbacks, counters, and validity are not transferred. Shared cancellation still applies. |

Existing children must match identity, scope, and lineage without losing progressed state.
Their existence alone is not activation proof.

## 4. Durable records

Coordination records use the single tagged schema in `02-workload-initialization.md`
and the operations in `01a-lease-store-abstraction.md`. They introduce no format
version, alternate schema, migration, provider method, or transaction. All records
have `id`, `record_type`, `workload_identity`, and `feed_mode`. Links are exact same-namespace
record IDs rather than physical range IDs.

| Record | Fields and invariants |
| --- | --- |
| Handoff | The immutable journal has `record_type=handoff` and a unique `.handoff.` ID chosen before its first create and retained across retries. Its `parent` contains `id`, `feed_range`, `created_by_handoff_id`, snapshot `expected_version`, `continuation_token`, and `processed_at`. Its `start_from` stores the validated initial start for absent progress. Its `children` contains the complete ordered `{id, feed_range, continuation_token}` seeds. An existing journal is reusable only when its payload matches exactly. |
| Linked parent | `pending_handoff_id` references the journal. The ID, interval, incoming link, continuation, and processing time remain frozen to the snapshot. Only permitted handoff maintenance, fencing, or release may change owner, heartbeat, or version. The pending link cannot be cleared or replaced. |
| Child | The child permanently retains its incoming journal link. It starts with the scoped continuation seed, the parent's persisted processing time, and null owner and heartbeat. A later outgoing handoff link does not replace its incoming lineage. |
| Fence | The old parent ID holds `record_type=retirement_fence`, with `handoff_id` referencing the journal. The record has no lease owner or processable continuation. Normal acquisition, polling, renewal, and cleanup reject or ignore it. |

Children must have unique IDs and strict sub-intervals that tile the parent.
Their source and mode must be compatible, their scoped continuations valid,
and their links consistent. Overlap alone does not establish lineage.
An unlinked or unreferenced journal is inert and grants no creation authority.
No mutable phase counter is needed.

Journals and fences remain for the workload's lifetime. Ordinary stop, bootstrap,
TTL, and garbage collection must not remove them. Explicit whole-workload teardown
is separate. These runtime journals do not relax the prohibition on bootstrap
`.plan` records.

## 5. Confirmation, retries, and restart

### 5.1 Positive retirement proof

After complete successor validation, fence create `Applied` proves the parent
ID was available and is now reserved. For AlreadyExists or a previously uncertain
fence write, read the occupant. An **exact matching fence** must be conditionally
replaced with identical payload and confirmed Applied to obtain fresh proof.
A conflict or unknown result keeps children blocked. A different occupant must
never be overwritten.

The lease-store contract requires versions never to be reused at the same ID,
including identical replacement and deletion followed by recreation. Old parent
updates and deletes therefore fail against the fence, and
its permanent occupancy prevents delayed parent recreation. Cache positive
fence and coverage proof for that run. Normal polling needs no repeated confirmation.

### 5.2 Bounded stage recovery

Each recovery stage has a 30-second monotonic deadline for reads, writes, and
waits. Child creation and validation share one deadline across all children.
Each logical provider operation uses the retry limit, backoff, and error rules
in `03-single-lease-ownership.md`, but shares this stage deadline. It does not
receive a fresh ownership-operation budget for each child or call. Parent mutations
also obey ownership validity.

Recovery resumes the failed stage rather than restarting the whole handoff.
During topology refresh, parent polling stays suspended and only eligible errors
are retried. The driver cannot hide the failure by polling the old parent again.
Failed journal preparation remains inert, and children cannot be created before
link confirmation. A conflicting or unknown link requires fresh recovery, not
an edited manifest.

After partial child creation, validate existing children and retry missing
creates without rewinding progress, duplicating the set, or deleting the parent
early. Parent deletion may be retried only when it is known not to have applied
and authority remains valid. A conflict or unknown result does not permit reading
a new version and deleting again.

Fence recovery uses the exact ID and payload confirmation procedure above, never
absence alone. Once retirement is confirmed, child acquisition follows
`03-single-lease-ownership.md`. Its failure cannot recreate the parent, repeat
completed retirement, or discard child progress.

Resume incomplete stages without resetting budgets. Report the stage, error,
and durable state on terminal failure or exhaustion while other leases may continue. Only an
explicit restart begins fresh bounded reconciliation. Child polling is a new
operation, not another retry of the failed parent page read.

### 5.3 Startup reconciliation

Run before acquisition even when `.info` skips ordinary bootstrap and restart
verification is false. Index IDs and track visited journals.

Reconciliation handles the retained state as follows:

- An unreferenced journal is inert preparation and contributes no authority or
  coverage.
- If a matching linked parent remains, recovery first establishes fresh
  handoff-only authority using a confirmed conditional replacement. That write
  preserves frozen data and links while setting the recovering owner and
  heartbeat. Recovery can then validate or finish children and retire the parent.
- If parent deletion applied but its response was lost, the old context ends.
  A fresh attempt validates the journal and successors and atomically creates
  the same-ID fence. It neither relies on an absent read nor blindly retries the
  old deletion.
- If the fence already exists or its response was lost, recovery validates the
  exact fence and complete successor coverage and conditionally confirms the
  fence before children acquire.
- If a parent or another record occupies the fence ID, children remain blocked.
  Only a matching linked parent can receive fresh handoff-only fencing. An
  unrelated occupant is never overwritten.
- Missing or incompatible journals or successors after retirement, invalid links,
  gaps, cycles, and unrelated overlap fail with identifying diagnostics. Recovery
  cannot guess progress, reactivate the parent, or recreate a possibly progressed
  child from its seed.

Handoff-only authority may fence a suspended parent that still names a former
owner, but it never permits source reads, callbacks, checkpoints, or generic
takeover. Reading state back does not revive an old context. A progressed child
is validated by its stable identity, scope, link, and continuation scope, not
equality with the original seed.

For a retired child, follow its fence and outgoing journal, verify the journal's
parent interval and incoming link, and validate complete descendant coverage.
Preserve progress at the leaves and never recreate intermediate leases.
Only validated lineage permits physical parent and child overlap. Pending children
and inert journals add no independent active coverage. Stale or partial reads remain
missing evidence, not successful validation.

### 5.4 Cancellation

Cancellation follows `05-shutdown-and-restart.md`. It prevents new recovery
work, settles issued writes under their original budgets, and preserves both
confirmed records and uncertainty. Only safe owner cleanup that preserves frozen
data remains permitted. Stop cannot force another stage, activate children,
or delete journals, fences, or partial children. Restart reconciles retained state.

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
They may activate children before parent deletion. Rust intentionally requires
confirmed retirement. These are design precedents, not Rust implementation proof.

## 7. Acceptance

Use existing topology and fault controls with both lease providers and feed modes.
Verify that requests preserve the lease's EPK scope through remapping. HTTP 410
with substatus 1002 or 1007 must reach CFP before hidden reads. Migration and
unresolved metadata must not invent children, and ordinary pull-reader recovery
must remain unchanged.

Test a split into two children and into more than two children. Verify clipped
coverage, inherited progress, and fresh authority. Hold child creation, parent
deletion, and fence confirmation in turn to prove that no dependent stage or
activation begins early. Inject failures before writes and response loss after
each stage. Retries must stay bounded to the failed step without resetting
budgets, duplicating records, or allowing overlapping active coverage. Failed
child acquisition must not recreate the parent.

Also exercise stale and absent reads, partial listings, delayed old parent
mutations, handoff-only fencing versus attempted unlinked takeover, invalid links,
cycles, inert journals, progressed children, and nested descendants. Race renewal,
ownership loss, and stop with recovery. Finally, merge physical partitions and
split them again across retained logical boundaries.

### 7.1 Continuous ingestion during an actual split

Run the real SDK and driver with Eager selected, separately for both feed modes
and both providers, against a capable
backend. A synthetic 410 alone is not this test.

1. Create an isolated source with a known parent and establish Now, baseline typed
   delivery, and durable parent progress.
2. Start bounded immutable-item producer via SDK with independent planned-write
   ledger (IDs, partition keys, sequence, payload). Every planned write must be
   confirmed. Report failures and unknown outcomes rather than omit them.
3. Trigger a source split while the producer and processor keep running. Record
   the trigger and observed replacement IDs and bounds. Continue writes through
   recovery and afterward without restarting or manually replacing leases.
4. Observe CFP recovery from a parent error or planning-time detection and record the
   latest confirmed snapshot actually inherited, which may exceed the baseline.
5. Write into every child interval and verify complete clipped coverage and scoped
   inherited state.
6. Record journal creation and parent linking before child creation, followed by
   conditional parent deletion, confirmed fencing, fresh child acquisition, and
   resumed reads. A new Now position must not replace saved progress.
7. Finish producer, await every expected typed item and a post-split durable
   checkpoint per child, then stop and await the tasks before cleanup. An inherited timestamp
   alone is not child processing evidence.

Compare identities and payloads, not only counts. Report replay without hiding
it through deduplication. Immutable creates avoid ambiguity from LatestVersion
coalescing of intermediate versions.
Retain the AVAD Create, LSN, and crts assertions from
`04-single-batch-eager-processing.md` without imposing a total order across
children. Capture events and barriers rather than only final state or fixed
sleeps. Prove writes before, during, and
after recovery. Report actual backend coverage separately. An unsupported or untriggered
split remains unexecuted or failed, not a passing fault-only substitute.

For service execution, require a physical count increase and replacement bounds
covering the selected parent. A successful throughput update alone is insufficient.
Confirm resource and duration authorization, preserve existing resources and
account settings, and stop and await both tasks before test-owned cleanup,
including on failure. Independently verify resource absence. Reducing throughput
alone is not cleanup.

## 8. Informative service-test execution recipe

This recipe explains how to execute section 7.1 with existing test infrastructure.
Its throughput and observation settings are not processor configuration, runtime
timeouts, or service guarantees. Equivalent authorized tooling must still prove
every section 7.1 assertion and satisfy `index.md` resource-safety requirements.

Reuse `force_split_and_wait` in
`azure_data_cosmos/tests/split_tests/cosmos_query_split.rs` and
`TestRunContext::replace_container_throughput`. Extract only shared test support
if needed, rather than adding a production split API or duplicating resource setup.
The existing
`azure_data_cosmos/tests/split_tests/cosmos_change_feed_split.rs` pull-reader tests
drop the reader before the split and resume it afterward. They demonstrate the
split trigger, not continuous CFP processing.

- Use a test-owned container with dedicated manual throughput. Existing tests
  start at 1,000 RU/s. Record fresh topology first, then choose an approved
  throughput target greater than the starting physical partition count multiplied
  by 10,000 RU/s. The existing 13,000 RU/s target suffices for one partition, but
  not necessarily two or more. Parameterize it with an explicit starting count
  and resource budget.
- Increase source throughput online with both tasks running, not lease throughput
  or high-throughput initial provisioning. Force-refresh `read_feed_ranges()` and
  require both a count increase and replacement bounds that tile the selected
  parent's original scope. A successful throughput update or count increase alone
  is insufficient.
- The existing helper polls every 15 seconds with a 15-minute observation budget,
  and its callers use a 40-minute timeout. These are test settings rather than
  service guarantees. Use finite authorized windows for provisioning, recovery,
  and verification. On timeout, record the trigger and last topology and report
  an inconclusive or failed execution. A 400 shared RU/s fixture does not trigger it.
- Confirm resource and duration budgets while preserving account settings and
  existing resources. Stop and await the tasks, delete only test-owned resources
  on success or failure, and independently verify their absence.

Use the validation and reporting guidance in `index.md`. No service-admin split
API is required.
