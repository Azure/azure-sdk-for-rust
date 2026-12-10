# Change feed processor: batch processing and public API

> **Status:** Draft
> **Scope:** Rust SDK processing and the shared cross-language driver engine
> **Crates:** `azure_data_cosmos`, `azure_data_cosmos_driver`, `azure_data_cosmos_driver_native`

## 1. Problem

The Cosmos DB Change Feed Processor provides automatic change-feed processing
for the Rust SDK and a shared Rust engine for other language SDKs.

The [public Change Feed Processor documentation](https://learn.microsoft.com/azure/cosmos-db/change-feed-processor)
describes its purpose:

> "simplify the process of reading the change feed and distribute the event processing across multiple consumers effectively."

## 2. Moving pieces

A **workload** is a set of processors reading one source container under a
shared workload name. A **worker** is one running processor instance, not
necessarily a separate process, machine, or thread.

| Component | Responsibility |
| --- | --- |
| Application | Supplies the handler that processes a batch of changes and reports success or failure. |
| SDK | Requests batches, deserializes changes, invokes the application handler, and acknowledges successful processing. |
| Driver | Initializes the workload, manages leases, reads the source change feed, balances ownership across workers, and persists checkpoints. |
| Native/FFI adapter | Exposes driver operations to other language SDKs. GoV2 is the first integration to validate. |
| Source container | Supplies change-feed data. |
| Lease container | Stores shared coordination records, range ownership, and durable resume positions. |

A **language shim** adapts the shared engine to a language's SDK types and
execution model through the native foreign-function interface (FFI).
Application handlers execute in their SDK's runtime, not in the shared driver.

**Feed processing** is the complete request, source read, handler, and
acknowledgment cycle. A **source read** is the driver operation that reads
changes from Cosmos DB. A **checkpoint** durably saves a safe resume position.

## 3. Functional requirements

- Deliver changes from each physical partition with **at-least-once delivery
  semantics**.
- Monitor **all physical partitions within the configured scope**, including
  replacement partitions after topology changes.
- Preserve existing ownership and saved progress when initializing or resuming
  a workload.
- Acknowledge only successful processing and never advance saved progress past
  unprocessed changes. Interruption can cause replay.
- Distinguish healthy idle processing from stalled operations, expose failures,
  and confirm processing activity after recovery.
- Support graceful shutdown and safe cancellation without changing replacement
  ownership or acknowledging unfinished work.

Delivery is bounded by the selected feed mode and service retention. Latest
Version does not promise every intermediate version or delete event.
At-least-once delivery permits duplicate callbacks and does not guarantee
exactly-once application effects.

## 4. Non-functional requirements

- Distribute processing load equally across cooperating workers.
- Keep the shared driver independent of language-specific application handlers.
- Allow lease renewal and balancing to continue while the SDK awaits an
  asynchronous application handler.

## 5. How does the SDK layer request for changes?

The SDK requests one batch, invokes the application handler, and acknowledges
successful processing before requesting another batch. The calls are
asynchronous; awaiting a response suspends the SDK task rather than blocking
its executor thread.

```text
Application boundary  SDK boundary                  Driver boundary
--------------------  ----------------------------  -------------------------
Application          SDK                         Driver
    |                 |                             |
    | start()         |                             |
    |---------------->| Start processor             |
    |                 |---------------------------->|
    |                 |                             | Initialize workload
    |                 |                             | Manage leases
    |                 |<----------------------------|
    |<----------------|                             |
    |                 |                             |
    |                 | Request batch               |
    |                 |---------------------------->|
    |                 |                             | Read owned range
    |                 | ChangeFeedBatch             |
    |                 |<----------------------------|
    |                 |                             |
    |                 | Deserialize                 |
    | Run handler     |                             |
    |<----------------|                             |
    | Success         |                             |
    |---------------->| batch.acknowledge()         |
    |                 |---------------------------->|
    |                 |                             | Record safe progress
    |                 |                             | Checkpoint per policy
    |                 | Acknowledgment completes    |
    |                 |<----------------------------|
    |                 |                             |
    |                 | Repeat                      |
```

- The SDK acknowledges the driver batch automatically after handler success.
  The application sees typed changes and context, not the driver batch.
  Handler failure means no acknowledgment.
- Lease renewal and balancing run independently of the SDK's batch-processing
  loop.
- **Eager** acknowledgment waits for checkpoint persistence. **Deferred**
  acknowledgment may complete with safe progress held in memory; interruption
  before persistence can cause replay.

## 6. How does the driver respond to an SDK request?

The SDK starts with an ordinary async method call:

```rust
let batch = processor.next_batch().await?;
```

`ChangeFeedProcessor::next_batch()` drives polling directly from the worker's
round-robin ready queue (`PollQueue`) without per-lease background polling
loops or a multi-channel distributor. A lightweight guard enforces at most one
active `next_batch()` call at a time, and an internal wake-up channel notifies
the waiting call whenever a lease is acquired, resumed after topology recovery,
or returned to the queue.

Each entry in `PollQueue` is a `ScheduledLease { owned_lease, poll_at }` stored
in a FIFO `VecDeque`. When `next_batch()` checks out a due lease, it wraps the
checkout in an RAII `LeasePollTurn` guard that keeps the lease out of the queue
while reading, handling, and acknowledging, and returns it to the back of the
queue on completion or drop.

<!-- cspell:ignore pollable -->

```text
SDK boundary       Driver boundary
-----------------  ------------------------------------------------------------------
SDK consumer       ChangeFeedProcessor::next_batch()            PollQueue
 |                              |                                  |
 | next_batch()                 |                                  |
 |----------------------------->|                                  |
 |                              | pop_pollable_lease()             |
 |                              |--------------------------------->|
 |                              |  skip ineligible; rotate         |
 |                              |  unready; pop first due lease    |
 |                              |<-------- OwnedLease + LeasePollTurn
 |                              |                                  |
 |                              | Plan/read source change feed     |
 |                              |  (304 handled internally:        |
 |                              |   checkpoint/defer & requeue     |
 |                              |   after idle_delay, loop again)  |
 | ChangeFeedBatch (200 OK)     |                                  |
 |<-----------------------------|                                  |
 |                              |                                  |
 | take_response() & deserialize|                                  |
 | Run application handler      |                                  |
 | batch.acknowledge(Some(now)) |                                  |
 |----------------------------->|                                  |
 |                              | Record safe progress             |
 |                              | Checkpoint per policy            |
 |                              | LeasePollTurn::complete(0) ----->| push_back(lease, now)
 |<--- Acknowledgment result ---|                                  |
```

These components have distinct roles:

- `PollQueue` holds owned leases scheduled for their next change-feed poll in
  FIFO order with a monotonic `poll_at` timestamp, plus an unbounded wake-up
  sender so `next_batch()` sleeps asynchronously when no lease is due.
- `LeasePollTurn` is an RAII checkout guard for one popped lease. While it is
  alive (across source read, callback execution, and acknowledgment), the lease
  is not in `PollQueue` and cannot be selected a second time. Completing a
  handled turn pushes the lease to the back with zero delay; dropping or
  abandoning it pushes the lease back after `idle_delay` (unless suppressed by
  topology recovery).
- `ChangeFeedProcessor::next_batch()` pops the next due eligible lease, executes
  the bounded source change-feed read (including Retry-After retries and
  topology recovery dispatch), handles `304 Not Modified` internally, and
  returns raw `200 OK` pages wrapped in `ChangeFeedBatch`. It never invokes
  application handlers.

- If no lease is due, `next_batch()` waits asynchronously until the earliest
  `poll_at` expires, a wake-up arrives (for example, a newly acquired lease or
  completed turn), or run cancellation fires. The queue stores scheduled lease
  handles, not prefetched batches.
- A `304 Not Modified` response invokes no application callback: under Eager it
  persists a changed continuation and UTC `processed_at` (skipping no-op writes
  when unchanged), and under Deferred it accepts the turn through the deferred
  persistence gate. It then requeues that lease after `idle_delay` and loops to
  select another ready lease within the same `next_batch()` call.
- A lease-local source read failure or exhausted throttle retry preserves valid
  ownership, requeues only that lease after `idle_delay`, and lets `next_batch()`
  continue rotating across ready peers.
- When a read returns `200 OK`, `next_batch()` returns a `ChangeFeedBatch` that
  owns the `LeasePollTurn`. That lease cannot be polled again until the batch is
  acknowledged or abandoned/dropped.
- On acknowledgment, the batch records safe progress, persists it as required by
  the checkpoint policy, and returns the lease to the back of `PollQueue` with
  zero delay so non-empty backlogs drain without waiting `idle_delay`.
- Lease renewal and expired-lease re-acquisition continue independently in the
  background while the SDK awaits callbacks or acknowledgments.

### 6.1 Register readiness and match an SDK request

The queue holds **owned leases scheduled for their next poll**, not SDK requests
or fetched batch data. Each worker has its own `PollQueue`; the lease store
coordinates ownership across workers. There is no separate per-lease delivery
state machine in the queue—queue presence and the `LeasePollTurn` checkout
guard enforce mutual exclusion directly:

1. When a lease is acquired (or resumes after a physical merge), the driver
   pushes it to the back of `PollQueue` with zero delay and signals wake-up.
2. The SDK calls `next_batch().await`. The driver scans `PollQueue` in FIFO
   order: any lease that is no longer eligible (ended, releasing, or suspended
   for topology recovery) is lazily discarded; any lease whose `poll_at` has not
   yet elapsed is rotated to the back while tracking the soonest wake-up time;
   the first due eligible lease is popped and wrapped in a `LeasePollTurn`.
3. If no lease is due, `next_batch()` waits asynchronously until the soonest
   `poll_at`, a wake-up notification, or run cancellation.
4. While the `LeasePollTurn` is held across source reading, SDK deserialization,
   callback execution, and acknowledgment, that lease is absent from `PollQueue`.
   On completion or drop, `LeasePollTurn` returns the lease to the back of
   `PollQueue` (with zero delay after acknowledged `200 OK` batches, or after
   `idle_delay` on `304`, empty, failed, or abandoned turns), provided the lease
   is still eligible and run cancellation has not closed admission.

### 6.2 How queue readiness relates to checkpoints

**The queue does not checkpoint progress.** It controls which lease may read
next. Batch acknowledgment and checkpoint policy determine whether progress
advances before `LeasePollTurn` returns that lease to the back of `PollQueue`.

```text
SDK boundary                        Driver boundary
----------------------------------  -----------------------------------------
SDK consumer                        PollQueue and ChangeFeedProcessor
     |                                   |
     | next_batch()                      | PollQueue: [A, B]
     |---------------------------------->| Pop A (LeasePollTurn); queue: [B]
     |                                   | Read source range for A
     | ChangeFeedBatch (A)               |
     |<----------------------------------|
     |                                   |
     | Run application handler           | A checked out (not in PollQueue)
     |                                   |
     | batch.acknowledge(Some(now))      |
     |---------------------------------->|
     |                                   | Eager: save continuation & processed_at
     |                                   | OR
     |                                   | Deferred: accept in memory; persist if
     |                                   |           persisted processed_at is null
     |                                   |           or max_interval has elapsed
     | Acknowledgment succeeds           |
     |<----------------------------------|
     |                                   | LeasePollTurn::complete(0)
     |                                   | PollQueue: [B, A]
     | next_batch()                      |
     |---------------------------------->|
```

| Outcome | Progress and queue behavior |
| --- | --- |
| Handler fails, panics, or batch is abandoned | Do not accept the batch's progress. Preserve valid ownership and let `LeasePollTurn` return the lease to the back of `PollQueue` after `idle_delay` so a later turn replays from safe saved or acknowledged progress. |
| Eager acknowledgment | Save continuation and `processed_at` durably before completing acknowledgment and returning the lease to the back of `PollQueue` with zero delay. |
| Deferred acknowledgment | Accept safe progress in memory, persist immediately if confirmed `processed_at` is null or `max_interval` has elapsed since persisted `processed_at`, and return the lease to the back of `PollQueue` with zero delay. |
| Required checkpoint fails | A confirmed `NotApplied` failure fails acknowledgment while preserving valid authority for replay after `idle_delay`. A version mismatch, `NotFound`, expiry, or `Unknown` write outcome ends the acquisition so it is not returned to `PollQueue`. |

This keeps at most one batch awaiting acknowledgment per acquisition and
prevents that acquisition from advancing past unfinished processing. It also
rotates ready leases rather than always selecting the same one. Deferred
progress may still replay after interruption: queue readiness is not proof of
durable persistence.

### 6.3 Parallel workers have independent queues

Each running worker has its own SDK consumer and driver `PollQueue`.
In this example, worker W1 owns ranges A and B; worker W2 owns C and D.
The workers can run in the same process or separate processes.

```text
SDK boundary                        Driver boundary
----------------------------------  -----------------------------------------
Worker W1                           Worker W1
  SDK consumer                      PollQueue: [A, B]
       | next_batch() -------------------> Pop A; queue becomes [B]
       | <---------------- Batch A ------- Read source for A
       | Run handler A                     A checked out via LeasePollTurn
       | Acknowledge A ------------------> Record progress; persist per policy
       | <---------- Completion ---------- A rejoins back: [B, A]
       |
       |       W1 and W2 progress concurrently
       |
Worker W2                           Worker W2
  SDK consumer                      PollQueue: [C, D]
       | next_batch() -------------------> Pop C; queue becomes [D]
       | <---------------- Batch C ------- Read source for C
       | Run handler C                     C checked out via LeasePollTurn
       | Acknowledge C ------------------> Record progress; persist per policy
       | <---------- Completion ---------- C rejoins back: [D, C]

                                    W1 lease coordination --+
                                                             |
                                    W2 lease coordination --+--> Lease container
                                                                 Shared owners
                                                                 and checkpoints
```

The queue contents are illustrative: B or D may already have been popped
before A or C rejoins. Each SDK consumer handles one batch at a time,
but a slow W1 handler does not prevent W2 from processing its own batch.
Lease renewal and balancing continue independently in both workers.

There is no shared `PollQueue` across workers. If W2 acquires A from W1, W1
ends its old acquisition when ownership loss is detected and lazily drops it
from W1's queue. W2 creates a fresh acquisition for A and pushes it onto W2's
`PollQueue`; no queue entry or in-flight batch is transferred between workers.
Old batches cannot update the replacement owner's progress. Already-issued
application effects can overlap before loss is detected and must tolerate replay.

## 7. What does the Rust SDK expose?

**Audience: application developers using `azure_data_cosmos`.** Applications
configure a processor, supply a typed handler, and call `start()` and `stop()`.
They do not request driver batches or manually acknowledge them.

| Application-visible type | What the application uses |
| --- | --- |
| `ChangeFeedProcessorBuilder<T>` | `new(...)`, the configuration setters below, and `build()`. Handler and future types are type-erased internally so neither appears on the builder or processor. |
| `ChangeFeedProcessor<T>` | `start().await`, `stop().await`, `is_started()`, `diagnostics()`, and `Drop`. |
| `ChangeFeedProcessorContext` | Owned, `Clone` handler context with `lease_token()`, read `diagnostics()`, response `headers()`, and logical `feed_range()`. |
| `ChangeFeedCheckpointPolicy` | `Eager`, `Deferred { max_interval }`, and `deferred()` for the default five-minute interval. |
| `LeaseStoreOptions` | `CosmosDb { lease_container }` for the built-in Cosmos lease container, or `DriverConfigured` for a custom driver-registered `ChangeFeedLeaseStore`. |
| `ChangeFeedEstimator` / `ChangeFeedProcessorState` | Stateless lag estimator (`current_state().await`, `estimated_lag().await`) reporting per-lease `lease_token()`, `owner()`, and `estimated_lag()`. |

The handler uses SDK-owned `ChangeFeedItem<T>` values and the builder uses
`ChangeFeedMode`. Configuration also uses container clients, `OffsetDateTime`
timestamps, durations, and `MaxItemCountHint`. These supporting types
are not additional processor lifecycle objects.

**Not application-visible:** driver `ChangeFeedBatch`, native handles, native
completion queues, and acknowledgment operations. There is no public
`BatchReceipt` type to learn or manage. The SDK performs acknowledgment after
the application handler succeeds.

The application configures five dimensions. The SDK owns its public types;
driver types do not appear in the SDK's public API.

| Dimension | SDK surface | Contract |
| --- | --- | --- |
| Source and progress persistence | Required `monitored_container` client and `LeaseStoreOptions`. | Read changes from the source; store ownership and durable continuation tokens in the lease store. `LeaseStoreOptions::CosmosDb { lease_container }` accepts a separate client/credentials and requires `/id` partitioning with no positive `defaultTtl` (disabled/absent or `-1`). `LeaseStoreOptions::DriverConfigured` uses a custom driver-configured `ChangeFeedLeaseStore`. |
| Workload and worker identity | Required `workload_name` and `worker_name`. | Workers using the same source, lease storage, and workload name cooperate. Each running worker needs a distinct non-blank name. |
| Feed mode and initial position | Required `ChangeFeedMode`; start-position setters. | Choose `LatestVersion` or `AllVersionsAndDeletes`. Saved lease progress takes precedence over initial-start settings. |
| Checkpoint policy | `ChangeFeedCheckpointPolicy::Eager` or `Deferred { max_interval }`. | Eager saves progress before acknowledgment completes. Deferred may acknowledge in memory and persist later, allowing more replay after interruption. |
| Application handler | Required async closure or function (`Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static`). | Receive typed items and batch context; return asynchronous success only after required application effects finish. The SDK acknowledges on success, not on failure. |

### 7.1 Builder and lifecycle

The builder requires the mode, monitored container, lease-store selection, both
names, and the handler. The following is an API usage excerpt, not a standalone
program:

```rust
let processor = ChangeFeedProcessorBuilder::new(
    ChangeFeedMode::LatestVersion,
    source,
    LeaseStoreOptions::CosmosDb {
        lease_container: leases,
    },
    "orders",
    "worker-01",
    |ctx, items: Vec<ChangeFeedItem<Order>>| async move {
        handle_changes(ctx, items).await
    },
)
.with_start_from_now()
.with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
    max_interval: Duration::from_secs(300),
})
.build()?;

processor.start().await?;
// The SDK runs the request, handler, and acknowledgment loop.
processor.stop().await?;
```

`build()` validates configuration without I/O. `start()` validates lease
storage, initializes or resumes the workload, and launches coordination; it does
not wait for lease acquisition or the first batch. `stop()` closes admission,
flushes eligible Deferred progress, and conditionally releases leases. It has no
implicit handler timeout. `is_started()` reports local lifecycle state, not
service health. `diagnostics()` returns an optional run-scoped failure snapshot
reader (`ChangeFeedProcessorDiagnostics`).

### 7.2 Feed mode and start position

| Setting | Meaning and restrictions |
| --- | --- |
| `ChangeFeedMode::LatestVersion` | Process the latest-version feed; not every intermediate version or delete event. |
| `ChangeFeedMode::AllVersionsAndDeletes` | Process version and delete events within the service's supported retention. |
| `with_start_from_now()` | Default for leases without saved progress. |
| `with_start_from_beginning()` | Start from the beginning; Latest Version only (rejected with `400 BadRequest` in `AllVersionsAndDeletes`). |
| `with_start_time(time)` | Start from the supplied `OffsetDateTime`; Latest Version only (rejected with `400 BadRequest` in `AllVersionsAndDeletes`). |

CFP does not expose a customer-supplied continuation token. The last
start-position setter replaces previous initial-start settings. It never
overrides saved lease progress. A valid lease with no saved continuation reuses
the configured initial start (`Now` establishes a new position, while
`Beginning` and `PointInTime` retain their configured starting points). Invalid
continuations or damaged required state produce errors rather than silently
falling back to `Now`.

### 7.3 Checkpoint policy and handler

Deferred is the default, with a five-minute interval (`Duration::from_secs(300)`)
measured from the lease's **confirmed persisted `processed_at`** timestamp. When
confirmed `processed_at` is `null`, the first acknowledged progress persists
immediately; afterward, persistence runs whenever elapsed UTC time since
persisted `processed_at` is at least `max_interval` (negative elapsed UTC clamps
to zero). Normal empty polls offer persistence opportunities once the interval
has elapsed, and graceful shutdown flushes accepted ordinary progress. The
interval must be positive and representable. Neither policy makes application
effects and checkpoints one transaction.

The handler bounds on `ChangeFeedProcessorBuilder::new` are:

```rust
F: Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static,
Fut: Future<Output = crate::Result<()>> + Send + 'static,
T: DeserializeOwned + Send + 'static,
```

`T` is the application's deserializable item type; `Fut` resolves to the SDK's
`Result<()>`. Both capturing closures and `async fn` items are supported, and
both `F` and `Fut` are type-erased internally so `ChangeFeedProcessor<T>` is
parameterized only by `T`. `ChangeFeedItem<T>` represents changes for the
selected feed mode. `ChangeFeedProcessorContext` provides `lease_token()`,
read `diagnostics()`, response `headers()`, and logical `feed_range()`. The SDK
handles deserialization and invokes handlers sequentially within one worker.

Callbacks must tolerate replay. Handler errors, deserialization errors, and
unwinding panics (both synchronous panics and panics during future polling) do
not acknowledge the batch. The SDK does not expose driver acknowledgment state
or require the application to call the driver directly.

### 7.4 Additional user options

| Option | Default | Behavior |
| --- | --- | --- |
| `with_max_item_count(hint)` | 100 | Per-source-read item-count hint, not a hard batch-size or memory limit. `ServerDecides` lets the service choose. |
| `with_feed_poll_delay(delay)` | Five seconds | Idle read delay per lease; zero disables it. Nonempty reads do not incur the delay. |
| `with_bootstrap_timeout(timeout)` | 120 seconds | Positive, representable caller wait budget for initialization. |
| `with_lease_verification_enabled_on_restart(enabled)` | False | Configuration flag for restart lease coverage verification (runtime verification remains a follow-up increment). |

Multi-worker scale bounds (`min_scale_count` / `max_scale_count`) are deferred
to the multi-worker balancing iteration and are not exposed on the single-worker
builder.

Lease ownership maintenance is driver-managed: defaults are **90-second**
ownership expiration (`last_heartbeat_at + 90s`), **10-second** heartbeat
renewal interval, **10-second** expired-lease re-acquisition scan interval (only
while unowned or expired leases remain), **30-second** unified internal
lease-operation timeout, and **6-second** per-attempt source I/O timeout. These
are not public SDK tuning setters.

## 8. What does the driver expose to SDK adapters?

**Audience: SDK and native-adapter implementers, not application developers.**
The processor and option types in this section belong to
`azure_data_cosmos_driver::change_feed::processor`, even where their names match
SDK-owned types.

The driver exposes processor lifecycle operations, a pluggable
`ChangeFeedLeaseStore` trait (`CosmosLeaseStore` or custom providers), an
acknowledgeable `ChangeFeedBatch`, `ChangeFeedEstimator`, and run-scoped
`ChangeFeedProcessorDiagnostics`. It never invokes application handlers or
exposes a separate public receipt type.

| Surface | Exposed behavior |
| --- | --- |
| `ChangeFeedStartOptions` (`BootstrapOptions` + `ChangeFeedProcessingOptions`) | Configures shared `ChangeFeedMode`, workload/worker names, bootstrap timeout, start position (`ChangeFeedStartFrom`), item-count hint, and idle delay. |
| `ChangeFeedProcessor::configure(source, container, lease_store, options)` | Validates configuration without I/O and returns a driver processor. Chain `.with_deferred_persistence(max_interval)` to enable Deferred persistence. |
| `start().await` / `stop().await` | Initializes or resumes the workload, starts lease ownership maintenance, and populates `PollQueue`; `stop().await` closes admission, flushes required Deferred progress, settles topology recovery, and conditionally releases leases. |
| `next_batch().await -> Result<ChangeFeedBatch>` | Pops the next due eligible lease from `PollQueue`, reads the source change feed (handling `304`, retries, and topology recovery internally), and returns a raw `200 OK` `ChangeFeedBatch` or a cancellation/terminal error. |
| `ChangeFeedBatch::lease_id()` / `feed_range()` / `take_response()` / `response()` | Exposes lease identity, logical `FeedRange`, and transfers or borrows the raw `CosmosResponse` (including response headers and read diagnostics). Deserialization belongs to the SDK. |
| `ChangeFeedBatch::observe_deserialization(...)` / `observe_callback(...)` | Wraps adapter deserialization and callback execution to record phase diagnostics and emit structured `cfp.*` lifecycle logs. |
| `ChangeFeedBatch::acknowledge(self, processed_at: Option<OffsetDateTime>).await` | Consumes the batch, records safe progress, persists per checkpoint policy (waiting for durability under Eager; checking the persisted-`processed_at` gate under Deferred), and returns the lease to `PollQueue` with zero delay. |
| `ChangeFeedBatch::abandon(self)` | Drops the batch without accepting progress, letting `LeasePollTurn` return the lease to `PollQueue` after `idle_delay`. |
| `cancel()` / `canceled().await` / `is_canceled()` | Signals or observes run-level cooperative cancellation (`RunCancellation`). |
| `diagnostics()` / `DiagnosticsContext::change_feed_processor_diagnostics()` | Returns an optional `ChangeFeedProcessorDiagnostics` reader whose `snapshot()` copies the run's bounded per-phase latest failure records (`ChangeFeedProcessorDiagnosticsSnapshot`); also exposed via C ABI accessors in `azure_data_cosmos_driver_native`. |
| `ChangeFeedEstimator::new(...)` | Read-only estimator exposing `current_state().await` and `estimated_lag().await`. |

The SDK adapter's loop reduces to the following illustrative control flow:

```rust
while let Ok(mut batch) = processor.next_batch().await {
    let response = batch.take_response().expect("200 OK response");
    let items = deserialize(response)?;
    if items.is_empty() {
        batch.acknowledge(None).await?;
    } else {
        handler(items).await?;
        batch.acknowledge(Some(OffsetDateTime::now_utc())).await?;
    }
}
```

Decoding produces application-owned items before the batch is consumed and
frees the raw response buffer before the callback runs. Production adapter code
also races callbacks against cancellation, catches unwind panics, and records
deserialization/callback failures via `observe_deserialization` /
`observe_callback`.

The batch owns its single-use `LeasePollTurn` and acknowledgment state
internally. There is no public receipt to extract or manage separately. Dropping
the batch without acknowledging it abandons its progress and requeues the lease
after `idle_delay`. Completion is scoped to the acquisition that delivered it;
stale batches cannot authorize writes using a replacement owner's version.

Health and persistent failures are observed through run-scoped
`ChangeFeedProcessorDiagnostics` snapshots (bounded to at most one latest
failure per lifecycle phase, accessible both on `ChangeFeedProcessor::diagnostics()`
and via `DiagnosticsContext::change_feed_processor_diagnostics()`) together with
structured `cfp.*` tracing events emitted via typed `DiagnosticEvent`.
