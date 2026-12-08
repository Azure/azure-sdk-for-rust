# Single-worker CFP - Change feed batch processing (Eager)

> **Status:** Implemented (behind `unstable_change_feed_processor`)
> **Owners:** Cosmos DB Rust SDK team
> **Target crates:** `azure_data_cosmos_driver` (`change_feed::processor::{processing, checkpoint}`), `azure_data_cosmos`
> **Updated:** 2026-12-06

## 1. Processing a batch

The driver reads source pages and persists progress through the selected lease
store. The SDK deserializes those pages and invokes the application's handler.

Only a valid active acquisition may read or checkpoint source data. Every batch
belongs to that acquisition, not merely its lease ID. A stale batch cannot use
a replacement owner's authority. Leases suspended for topology recovery remain
outside normal rotation until recovery resolves under
`06-topology-changes.md`.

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
The illustrative call is `driver_processor.next_batch().await`.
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
Now, Beginning, or timestamp start. A failed turn never replaces valid saved
progress with a fresh Now. Initial-position rules are defined in
`01-public-api-and-configuration.md`.

### 2.1 Rotation and timing

The driver's round-robin scheduler selects leases with valid, non-releasing,
non-suspended authority, no outstanding read, batch, or checkpoint, and elapsed
idle delay.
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

The SDK takes ownership of the raw response through `take_response()` (avoiding
header cloning and freeing the raw JSON buffer before the callback runs), captures
its diagnostics and `ResponseHeaders`, reads the lease's `FeedRange` via
`batch.feed_range()`, and deserializes `Vec<ChangeFeedItem<T>>` once without
losing `current()`, `previous()`, or `metadata()`. `lease_id()` and
`feed_range()` are synchronous. If a `200 OK` page deserializes to zero items,
the SDK skips invoking the application handler and acknowledges the batch with
`processed_at = None`. For a nonempty page, it invokes and awaits the handler
with `ChangeFeedProcessorContext` (`lease_token()`, `diagnostics()`, `headers()`,
and `feed_range()`). Neither decoding nor the callback holds a lease mutation
lock.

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
callback timestamp for nonempty processing). Owner, heartbeat, bounds,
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
- Leases suspended for topology recovery remain outside normal rotation even
  when a batch is disposed.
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

## 5. AVAD metadata contract

For `AllVersionsAndDeletes`, `ChangeFeedMetadata` accessors must match the
service payload:

| Accessor | Contract |
| --- | --- |
| `operation_type()` | Matches `Create`, `Replace`, or `Delete` (never absent or `Unknown` for those operations). |
| `lsn()` | Every event has an LSN; successive versions of the same item have increasing LSNs (no cross-partition ordering). |
| `conflict_resolution_timestamp()` | Typed epoch duration from service metadata (independent of callback `processed_at`). |
| `previous_image_lsn()` | Links replacements/deletes to the preceding version even when no pre-image is returned. |
| `time_to_live_expired()` | `Some(true)` for TTL-triggered deletes; absent or `Some(false)` for explicit deletes. |
| `id()`, `partition_key()` | Matches the written delete identity even without a document body; preserves the service object shape (e.g., `{"id":"item-id"}`, matching [.NET ChangeFeedMetadata.PartitionKey](https://learn.microsoft.com/dotnet/api/microsoft.azure.cosmos.changefeedmetadata.partitionkey?view=azure-dotnet-preview)). |

## 6. Verification

Covered by `azure_data_cosmos::change_feed::processor::tests::processing` and
`tests/change_feed_processor_e2e.rs` across both feed modes and both HashMap
and Cosmos lease providers:

- End-to-end multi-wave ingestion, capturing-closure handlers, and
  callback-then-checkpoint barriers with independent heartbeats.
- Driver-internal `304 Not Modified` handling (advancing `processed_at` when
  continuation changes, skipping no-op writes when unchanged, still invoking
  read diagnostics observers) and SDK handling of empty `200 OK` pages and
  malformed JSON deserialization errors.
- Six-second per-attempt source I/O timeout, 6-invocation Retry-After budget
  (only on 429/5xx with positive delay), and single-lease fault isolation while
  peer leases continue progressing.
- Callback error/panic replay without advancing progress, `NotApplied`
  checkpoint retry preserving timestamp, and `Unknown` checkpoint invalidating
  the acquisition.
