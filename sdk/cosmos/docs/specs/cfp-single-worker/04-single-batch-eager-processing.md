# Single-worker CFP - Change feed batch processing (Eager)

> **Spec status:** Draft
> **Revision:** 19
> **Implementation:** Reconciliation required
> **Last verified revision:** None
> **Evidence:** 2026-11-26 uncommitted revision-15 reconciliation, session `32129303-be82-408f-9770-5ca8f2da909c`: `files/04r15-validation-report.txt`, `files/04r15-validation-summary.json`, `files/04r15-tested-files.json`, `files/04r15-full-tests.log`, `files/04r15-analyzer.log`. AVAD-enabled live source: history passed with both lease providers; TTL failed with both at unchanged 90-second observation (1 passed, 1 failed, 0 ignored). Persisted TTL/logical expiration and continuing empty source polls are recorded; source tombstone delivery remains unresolved. Local suites: 4,898 passed, 482 ignored. Historical revision-14 evidence retained: `files/04r14-validation-report.txt`, `files/04r14-validation-summary.json`, `files/04r14-tested-files.json`, `files/04r14-stable-full-tests.log`, `files/04r14-stable-analyzer.log` (four-account live 34 passed, 2 failed, 8 ignored); `files/avad-validation-report.txt`, `files/avad-history-ttl-tests.log`, `files/avad-tested-files.json`, `files/avad-analyzer.log` (0 passed, 2 failed under R14 array expectation and TTL deadline). Retained-image/live multi-physical and other required gaps remain; revision 15 is not verified.
> **Date:** 2026-11-25
> **Updated:** 2026-12-02

## 1. Processing a batch

The driver reads source pages and persists progress through the selected lease
store. The SDK deserializes those pages and invokes the application's handler.
This increment explicitly selects Eager persistence without changing the default
policy. Deferred persistence, shutdown, topology recovery, balancing, and parallel
callbacks are separate increments.

Only a valid normal acquisition may read or checkpoint source data. Every batch
belongs to that acquisition, not merely its lease ID. A stale batch cannot use
a replacement owner's authority. Suspended parents, blocked children, recovery-only
contexts, journals, and fences remain ineligible under the ownership and topology
contracts in `03-single-lease-ownership.md` and `06-topology-changes.md`.

For a nonempty page, the entire callback must succeed before acknowledgment.
Eager acknowledgment completes only after the continuation and the callback's
UTC completion time, `processed_at`, are persisted together. No later page may
advance past unsuccessful processing.

An empty page (either `304 Not Modified` or a `200 OK` response containing zero
documents) is still a successful source response. It invokes no callback.
Whenever a response advances `continuation_token`, it also updates
`processed_at` with UTC time; an unchanged empty continuation updates neither
field. The driver handles `304 Not Modified` internally without returning a
batch to the SDK; `200 OK` responses bubble up unparsed to the SDK, which
gracefully handles an empty decoded list. A heartbeat advances neither field.
Application effects and checkpoint writes are not transactional, so recovery
may replay work. Exactly-once application effects are not promised.

## 2. One SDK request, one page

The SDK retains the driver processor and keeps one batch request outstanding.
The illustrative call is `driver_processor.read_next_change_feed_batch().await`.
After handling or abandoning its result, the SDK requests another batch.
Lease-local errors are reported without terminating that loop.

Constructing the future does not register demand, enqueue a command, switch
threads, or write a request document. Its first execution registers one in-memory
demand. Repeated polls continue that demand rather than registering another.
When an acquisition is eligible, the driver reserves its read and captures its
scope and saved progress. It releases the mutation lock before source planning
and I/O.

The source pipeline reads one page per turn without prefetching or combining
pages to satisfy an item-count hint. The lease provider does not fetch source
data. Before accepting or delivering a response, the driver revalidates the
originating acquisition and notifies any registered read-diagnostics observer.
For HTTP `304 Not Modified`, the driver does not return a `ChangeFeedBatch` to
the SDK: under Eager it conditionally persists the changed continuation and UTC
`processed_at` (skipping no-op writes when unchanged); under Deferred it accepts
the turn through the deferred persistence gate, updating `processed_at` only
when the continuation changed. It then requeues that lease after `idle_delay`
and continues selecting eligible leases. For HTTP `200 OK`, the driver returns
the raw page, diagnostics, and candidate continuation once without parsing the
JSON body.

That lease remains unavailable until the batch and checkpoint obligations are
resolved. A candidate continuation is not durable progress. Canceling demand
removes the pending request without acknowledging it or proving that remote
I/O stopped. The abandonment rules below govern reservation cleanup.

Reads resume from saved continuation when present, otherwise from the configured
Now or timestamp start. A failed turn never replaces valid saved progress with
a fresh Now. Initial-position rules are defined in
`01-public-api-and-configuration.md`.

### 2.1 Rotation and timing

The driver's round-robin scheduler selects leases with valid, non-releasing authority,
handoff eligibility, no outstanding read, batch, or checkpoint, and elapsed idle delay.
There is at most one ready entry per acquisition. Completed or safely abandoned
turns return behind ready peers. If three leases remain eligible, the scheduler
visits all three before returning to the first. This guarantees opportunities, not equal item counts,
request charges, or processing time.

Empty and safely failed turns delay **that lease** by the configured idle delay
(default five seconds), not the worker. Zero delay still yields between failures.
With none eligible, wait asynchronously for readiness, a delay deadline, an
ownership change, failure, or stop. A slow read, callback, or checkpoint still
delays the next SDK turn.
Round-robin adds no prefetch or parallel callbacks. Heartbeats stay independent.

Default **six seconds per source change feed I/O attempt**, monotonic from issue
to response. Every retry gets its own six seconds. Selection, poll delay, planning,
metadata, backoff, callbacks, checkpoints, and the overall SDK wait are excluded.
Late responses from timed-out attempts are discarded. A timeout is not proof of remote cancellation or
ownership loss.

### 2.2 Source retries

Run the source driver's retry policy first. CFP then permits **five retries after
the initial page-read invocation**, following
[Java eligibility](https://github.com/Azure/azure-sdk-for-java/blob/198d0b2c3607561f66c7565e78c9f95cef4147ef/sdk/cosmos/azure-cosmos/src/main/java/com/azure/cosmos/implementation/changefeed/epkversion/PartitionProcessorImpl.java#L237).

The CFP layer retries a 429 or 5xx result only when it has a positive Retry-After
delay and retries remain. It waits for the full delay, even when that exceeds
six seconds, then retries the same acquisition, scope, and starting position.
Cancellation or invalid authority prevents the next attempt.

The sixth failure is returned without another call or final retry wait. Missing
or zero Retry-After, other errors, and surfaced timeouts are also returned without
a CFP retry. Topology errors instead enter the recovery path described in
`06-topology-changes.md`. A successful response ends poll retries: `200 OK` is
returned once, while `304 Not Modified` completes the lease's turn internally
and requeues it after `idle_delay` rather than retrying that lease in search of
items.

Count six logical source invocations, not six network requests. Lower-level
request retries and lease-store retries have independent budgets. Provider
`classify_error` does not apply to source reads. Errors neither advance progress nor silently
switch to another lease within the failed call. A later turn is a new bounded
poll, not an unlimited retry loop in this one.

## 3. Handling the response and saving progress

The driver-owned batch owns one raw `200 OK` page, diagnostics,
candidate continuation, and origin acquisition. SDK or shim code consumes it.
Applications never manage receipts or supply continuation tokens.
`ChangeFeedBatch` and the method names below illustrate an internal interface.
Ownership and completion semantics are required.

The SDK borrows the raw response and diagnostics through `response()` and
deserializes `Vec<ChangeFeedItem<T>>` once without losing `current()`,
`previous()`, or `metadata()`. If a `200 OK` page deserializes to zero items,
the SDK skips invoking the application handler and acknowledges the batch with
`processed_at = None`. For a nonempty page, it invokes and awaits the handler.
Neither decoding nor the callback holds a lease mutation lock.

After the entire callback succeeds, the SDK acknowledges the batch with its
UTC completion time. The illustrative operation
`acknowledge(self, processed_at: Option<OffsetDateTime>).await` consumes the batch
and waits for durability under Eager (or accepts progress under Deferred): `Some`
advances continuation and `processed_at` with the supplied callback timestamp,
while `None` (used for empty `200 OK` pages) advances a changed continuation
together with current UTC `processed_at` (and leaves both unchanged if the
continuation did not change).

Decode errors, callback errors, and unwind panics cause reporting and abandonment,
not checkpoint persistence. Panic handling covers both callback invocation and
polling its future, but cannot recover a process-aborting panic. Reporting retains
the original error or panic, phase, mode, and lease and acquisition identities.
The illustrative `abandon(self)` consumes the batch without checkpoint I/O.

Checkpoint persistence uses one serialized provider
`replace(namespace, lease_id, expected_version, payload)`. The originating
acquisition must still be active, unexpired, eligible for normal processing, and
responsible for this outstanding batch.

The replacement uses the latest confirmed document and version at mutation time,
including any heartbeat that completed during the callback. It must not reuse
the source-read snapshot. The continuation becomes the candidate and
`processed_at` updates whenever the continuation advances (or with the supplied
callback timestamp for nonempty processing). Owner, heartbeat, bounds, links,
and all other fields remain unchanged.

On `Applied`, the driver consistently updates its confirmed document and version,
clears the outstanding obligation, and completes Eager acknowledgment. This uses
the existing provider replace operation, not a new checkpoint method.

Use `03-single-lease-ownership.md`, section 3, for the checkpoint's exact
operation deadline, retry limit, backoff, and authority bound. The source timeout
does not apply. Preserve the same payload, version, and callback-completion timestamp
across retries without rerunning the callback. Same-lease maintenance waits.
Other leases continue.

## 4. Failure, abandonment, and disposal

The driver's response depends on the failure or cancellation boundary:

- When a source read fails or times out, decoding or the callback fails, or the
  batch is abandoned before a write, the driver preserves saved progress and valid
  ownership. It clears the matching obligation and returns the lease behind ready
  peers after its delay. Heartbeats continue.
- A terminal or exhausted checkpoint failure with confirmed `NotApplied` fails
  acknowledgment but can still permit a later replay turn if authority remains valid.
- A conflict, `NotFound`, expiry, ownership loss, or unknown checkpoint outcome
  ends the acquisition. The driver cannot adopt a version from a later read or
  return that acquisition to the ready queue.
- Suspended parents and blocked children remain outside normal rotation even
  when a batch is disposed. They must complete the topology recovery protocol.
- Canceling demand before lease selection simply removes that demand.
- After a read is reserved, its local task must be accounted for before the
  reservation is cleared or returned to the queue. Late responses are discarded,
  and other leases need not wait for that cleanup.

Drop abandoned payloads, not queues retained for replay. A later turn reads saved
progress and can repeat callback effects. Permanent payload failures cannot be
skipped. Do not release and reacquire a lease solely because processing failed.

Dropping an unfinished batch follows abandonment exactly once against its origin
run, acquisition, and turn. If a checkpoint was issued, first handle its outcome.
Resource disposal does not prove rollback. Keep cleanup tracked and never spawn
untracked writes or implicitly acknowledge. Processor-wide stop overrides requeue
and starts no new turn, as described in `05-shutdown-and-restart.md`.

## 5. End-to-end acceptance

Exercise the complete path from SDK item writes through driver reads and typed
callbacks to Eager persistence. Run it in both feed modes with both the HashMap
and Cosmos lease providers. Scripted pages,
model tests, and pull readers supplement, never replace, CFP coverage.

1. Use an isolated source and workload, a realistic application type T with ID,
   partition key, revision, and application fields, and a typed handler. Allow
   minimal delete images without weakening create and replace payload assertions.
2. Establish initial Now through an observed confirmed empty-page checkpoint
   before writes. Neither `start()` nor a sleep is a readiness barrier.
3. Use SDK create, replace, and delete operations and independently record expected
   successful history. Assert identities and complete payloads, not counts or
   expectations derived from feed responses.
4. Use at least two waves with observed callback completion and durable progress between them.
   exact page sizes are not guaranteed. Hold a post-callback checkpoint: no next
   source page until success. Independently inspect the stored continuation and timestamp.
5. Use finite deadlines and observable barriers. Empty reads invoke no handler,
   update `processed_at` when their continuation advances, and leave both fields
   unchanged when their continuation does not change.

For LatestVersion, create items and then write distinguishable replacements.
Verify the typed current documents without requiring every intermediate version,
delete tombstones, previous images, or operation types. Validate positional metadata
when supplied. Also test timestamp starts with writes on both sides of the boundary
and an explicitly stated allowance for service timestamp precision.

For AllVersionsAndDeletes (AVAD), create an item, hold its create callback, write
two replacements, and explicitly delete it. After releasing the callback, require
all intermediate versions and their correct metadata. Ordering assertions apply
to the same item and partition, not a total order across partitions.

When retained images are explicitly configured on a capable backend, each previous
image must match the preceding written version. Also test a configuration without
pre-images and deletes with absent or minimal current images. Retention alone
does not imply that pre-images are available.

For TTL, require both the create event and an actual Delete callback with
`time_to_live_expired() == Some(true)`, followed by a durable checkpoint. Record
the configured TTL and a separate finite observation deadline within retention.
A missing point read may help diagnosis but does not replace the delete event.
An observation timeout fails delivery verification without establishing its cause.

TTL and explicit-delete history are separate results. AVAD starts Now, not
Beginning or a customer continuation. Unsupported source capabilities remain
unexecuted. Synthesized metadata cannot prove service coverage.

### 5.1 AVAD metadata

Assert actual callback accessors with presence expectations declared before
the run. Missing required values fail the test rather than skip its assertions.

| Accessor | Assertion |
| --- | --- |
| `operation_type()` | The value matches the written Create, Replace, or Delete operation and is never absent or Unknown for those operations. |
| `lsn()` | Every event has an LSN. Distinct successive versions of the same item have increasing LSNs. Replays are not new mutations, and LSNs are not ordered across partitions. |
| `conflict_resolution_timestamp()` | The typed epoch duration falls within the declared service-time and precision tolerance. It is not compared with callback `processed_at`. |
| `previous_image_lsn()` | Presence and linkage match the preceding version, including a replacement linked to its create even when no pre-image is returned. |
| `time_to_live_expired()` | A TTL delete has Some(true). An explicit delete uses its separately declared absent or false representation. |
| `id()`, `partition_key()` | The metadata matches the written delete identity even without an image. Raw service JSON property names and types are preserved rather than converted to request-header arrays. |

The [documented partition-key metadata](https://learn.microsoft.com/dotnet/api/microsoft.azure.cosmos.changefeedmetadata.partitionkey?view=azure-dotnet-preview)
is an object: `/id` and `"item-id"` expect `{"id":"item-id"}`, not `["item-id"]`.
Retain raw `serde_json::Value` and build expectations from the fixture, not returned
data. Other backend shapes require independent justification, not blanket
object-or-array acceptance. LatestVersion does not inherit AVAD requirements.

## 6. Focused boundary and fault cases

Reuse the ingestion fixture and the barriers used by initialization and ownership
tests. Add the following focused cases:

- Verify `304 Not Modified` stays inside the driver without returning a batch:
  initial `Now` establishes a durable continuation and UTC `processed_at` in one
  source poll per lease, subsequent unchanged `304`s skip no-op Eager writes
  and preserve `processed_at`, and read diagnostics observers still observe `304`
  polls. Separately verify a `200 OK` response with zero documents bubbles up to
  the SDK, invokes no handler, updates continuation and `processed_at` via
  `acknowledge(None)`, and that invalid `200 OK` JSON fails in the SDK's
  `Deserialization` phase rather than `SourceRead`.
- Hold a source attempt for six seconds and reject its late response. With
  lower-level retries disabled, require the timeout to reach the SDK. Also accept
  a response before the deadline. Several valid attempts may exceed six seconds
  in total because selection, metadata, backoff, callbacks, and checkpoints are excluded.
- Return 429 and 503 with positive delays before success. Exercise five failures
  followed by sixth-call success and sixth-call failure. Missing or zero delay,
  and 403 even with a positive delay, must not retry. Honor a delay longer than six
  seconds, but prevent retry if cancellation or ownership loss occurs during it.
  A successful empty response ends retries.
- Hold the callback and then its checkpoint. The first barrier permits no write,
  and the second keeps acknowledgment and the next page pending. Renewal during
  the callback must supply the checkpoint's latest version and heartbeat.
  Empty-page persistence updates `processed_at` only when continuation advances.
- Fail decoding and callbacks, retry known-not-applied writes, lose ownership,
  inject conflicts, and lose a response after application. Verify no unsafe
  checkpoint or stale overwrite. A checkpoint retry retains its timestamp and
  does not invoke the handler again.
- Keep linked parents and blocked children ineligible through retries and
  disposal. Children begin only through fresh acquisitions after confirmed
  retirement under `06-topology-changes.md`.

### 6.1 One lease fails while its peer progresses

Acquire two leases, establish their initial positions, and ingest identifiable
data. Inject failures into one lease while leaving its peer unaffected. Retain
real scheduling, callbacks, and checkpoints in both modes and with both providers.

1. At a controlled barrier before the affected lease's turn, enable source-container
   `FaultOperationType::ChangeFeedItem` faults only. Do not affect item writes,
   metadata, storage, or heartbeats.
2. Fail all six invocations for the affected lease with 429/503 and positive delay.
   Disable lower-level request retries so `with_hit_limit(6)` precisely exhausts
   that poll's CFP budget. Otherwise count transport hits separately.
3. Observe and report the failure, then require the peer's typed callback and
   durable checkpoint before the affected lease retries. The failed poll produces
   no callback or checkpoint advancement, and the affected lease retains ownership.
   Hold the failure across renewal and independently observe both heartbeats and
   rule diagnostics proving that only the intended lease was faulted.
4. After fault exhaustion and the failed-turn delay, the affected lease resumes
   its original saved position without reacquisition and persists typed data,
   retaining AVAD assertions.
5. Repeat with a fresh initially disabled six-hit rule and more data for the peer.
   Verify that no duplicate ready entries, leaked reservations, or starvation occur.

Rules cannot select a partition key range. Controlled activation, single source
read, and finite hit count isolate the intended lease. Do not claim a container-wide rule is
lease-specific. Barriers stay outside faulted I/O and have finite deadlines.

Parameterize the affected lease with a callback error or panic, incompatible typed data, a delayed then
canceled read, dropped batch, known-not-applied checkpoint, and actual applied
checkpoint with response lost. Safe failures allow the peer to progress and the
affected lease to retry later. An uncertain write ends the affected acquisition
without using a guessed version. A pre-send timeout is not post-write
loss evidence. Finally, fail all ready leases, including with zero delay. Calls
must remain bounded, yield between turns, report failures, and stop selecting
leases after cancellation. Follow the reporting guidance in `index.md`.
