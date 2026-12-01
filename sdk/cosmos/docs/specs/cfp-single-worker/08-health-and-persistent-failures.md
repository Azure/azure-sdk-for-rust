# Single-worker CFP - Health and persistent failures

> **Spec status:** Draft
> **Revision:** 11
> **Implementation:** Verified
> **Last verified revision:** 11
> **Evidence:** Session 32129303-be82-408f-9770-5ca8f2da909c; explicitly authorized uncommitted revision-11 implementation and scoped verification in `08r11-validation-report.txt`. Local all-feature suites: 5,173 passed, 0 failed, 492 ignored; 14 new focused functions and a compiled C ABI consumer cover retention, run association, privacy, copying, and native buffer/lifetime rules. Scoped build, strict Clippy, docs, API and analyzer checks passed. Native coverage is diagnostic-boundary only, not a native/Go processor or host integration; live-service coverage is unexecuted. Earlier timestamp/TTL gaps remain separate. Prior evidence: None.
> **Date:** 2026-12-01
> **Updated:** 2026-12-01

## 1. What customers need to explain

Diagnostics must help answer two questions: why changes appeared to be skipped,
and why the processor stopped making progress.

Explaining an apparent omission requires the starting or resumed position, the
source-read outcome, SDK handling, acknowledged and persisted progress, and the
position used after restart or split. These facts help distinguish intentional
start and feed-mode behavior from failed processing or incorrect advancement.
Proving that a particular change was omitted still requires independent write
or application evidence, accounting for LatestVersion coalescing and feed retention.

Explaining a stuck processor requires knowing which phase last failed and what
the processor did about it. However, an operation can remain pending without
failing. Start and completion logs, identified by worker, lease, phase, and time,
help distinguish
idle reads, callbacks, retries, ownership loss, checkpoint waits, and topology work.
Neither an empty poll nor an old `processed_at` proves a fault.

The design retains at most one latest failure for each lifecycle phase of a
worker run, and uses application logs for history. It limits the number of
retained failure records, not their byte size. A snapshot is not a timeline or
global health verdict. It cannot retrieve failures that have been overwritten.
This feature observes the existing processor contracts without changing their
policies, and remains within the CFP feature gate. It adds no internal history
queue, flight recorder, diagnostic database, timer, or automatic health action.

The application's change-processing callback reads the latest snapshot through
the diagnostics supplied with its batch. An existing request-diagnostics callback
can also use that facility, but is not required for batch access. Neither callback
consumes a stream of lifecycle events, and reading does not clear anything.
Independent access remains available when no batch or request is completing.

Customers identify the relevant processing through three dimensions:

- `workload_name` is the configured workload name.
- `worker_name` is the configured name of the worker reporting the observation.
- `lease_token` is the logical lease identifier exposed by
  `ChangeFeedProcessorContext::lease_token()`, when the observation concerns a lease.

The lease token is not a change feed continuation, provider version, or credential.
This feature does not introduce additional identifiers solely for diagnostics.
Identifiers already needed internally for ownership or topology recovery remain
unchanged, but are not part of this customer-facing output.

## 2. Recording the latest failure

An internal driver operation records the latest failure for a phase rather
than invoking a customer callback. The retention key is the worker run and
lifecycle phase, not the lease or failure occurrence. A newer failure replaces
the previous record for that phase, even when it concerns a different lease.
The proposed phase owners are:

- Driver: initialization, acquisition, renewal, source read, acknowledgment,
  checkpoint, topology recovery, release, shutdown.
- The SDK or host adapter records deserialization and application callback failures.

Each phase has one owning layer. Combining the driver and adapter views does
not create multiple retained failures for the same phase. The representation
need not be a fixed-size array, but it must not accumulate a failure history
or a separate set of phase records for each lease.

The SDK or host adapter records only failures it observes itself. Driver delivery
does not prove that a callback began or succeeded. The SDK combines the driver
and adapter records for the same worker run without exposing their storage
layers or claiming one globally atomic capture.

Before any failure, a phase has an explicitly empty slot. This does not mean
the phase is healthy. A new failure replaces the whole record, even when it
concerns a different lease. It records when the failure was observed and a useful
error message. The message explains consequential behavior, such as scheduling
a retry, abandoning a turn, ending lease processing, or leaving cleanup unconfirmed.

Concurrent updates are ordered by the store's local serialization, not by their
UTC timestamps. Readers cannot observe fields mixed from different updates.
A later success does not erase the failure or mark its acquisition recovered.
Success is recorded separately in the logs.

Ordinary cancellation does not invent an error, but unknown issued writes and
failed cleanup still count as failures. Reading the snapshot and stopping the
worker do not clear slots. Failures during stop can still update them, and the
latest records remain accessible while the run handle exists. Restart creates
fresh diagnostic state with empty slots. Previously returned copies remain
independent and are not presented as the new run's state.

Each error is recorded at its owning phase. If it propagates into shutdown,
the shutdown message explains the originating failure rather than suggesting an
unrelated root cause. Lower-level request and retry details remain in the existing
request diagnostics rather than being duplicated in every CFP failure record.

## 3. Retention and privacy

The worker retains no more failure records than it has lifecycle phases.
Repeated failures and additional leases replace existing phase records rather
than increase that count. Replacing a record releases the old record's data
unless an application still owns a previously returned snapshot.

There is no per-worker byte quota, fixed-size record requirement, or
feature-specific length cap for workload names, worker names, lease tokens, or
the error message. These values may use ordinary owned strings. Memory
usage therefore varies with the contents of the retained records. The common
workload and worker identity belongs to the run, while each lease-scoped failure
retains the lease token observed when it occurred. No growing per-lease lookup
table is required.

Each record contains its phase, failure observation time, error message, and the
affected lease token when applicable. The snapshot supplies the workload and
worker names once. Customer names and lease tokens are preserved rather than
truncated or hashed to meet a diagnostic memory target.

Privacy protections still apply. The error message is sanitized before
storage. Records must not retain exception graphs, stack traces,
DiagnosticsContext values, batch payloads, raw continuation or session tokens,
or references that keep the processor or responses alive. Allowing owned strings
does not permit credentials or item contents to enter diagnostic messages.

Recording and reading perform only local state operations. Copying a snapshot
has a cost proportional to its retained fields, including their strings, rather
than a guaranteed fixed byte cost. The implementation takes a consistent copy
and releases the state lock before formatting logs or invoking an adapter.
It performs no network I/O or customer code under that lock. A snapshot failure
cannot alter the original operation outcome or grant authority to checkpoint.

### 3.1 Exported snapshot

The driver, SDK, and host bindings expose the same logical facts. The following
field names describe the proposed export contract, not an existing API or a
specific C layout.

| Field | Meaning |
| --- | --- |
| `workload_name` | This is the configured workload name, not the composite storage namespace. It applies to every failure in the run's snapshot. |
| `worker_name` | This is the configured reporting worker name, not a process ID or an owner name read from a replacement lease. It applies to the whole snapshot. |
| `failures` | This list contains only recorded failures, with at most one entry per lifecycle phase. Empty phases are omitted rather than exported as null placeholders. |

Each populated failure slot contains these fields:

| Field | Meaning |
| --- | --- |
| `lease_token` | This is the affected logical lease's token for a lease-scoped failure. It is absent for worker-wide failures with no affected lease. It is recorded with the failure, not copied from whichever batch later reads the snapshot. |
| `phase` | This identifies the lifecycle phase in which the failure was recorded. |
| `observed_at` | This is the UTC time when the worker observed the failure, not when the application later reads the snapshot. It does not claim knowledge of the service's internal failure time. |
| `message` | This required, owned string explains the error in sanitized plain language and states any consequential processor response. The retention model imposes no message-length limit or truncation field. |

Use the available safe error detail rather than only a generic "phase failed"
message. Relevant HTTP status, substatus, or retry timing can be included in that
text when known. An uncertain checkpoint must explicitly say that whether the
write was saved is unknown. If the worker stopped processing the lease, the
message must say so. A confirmed-not-applied write must not be described as
uncertain, and messages must not invent a cause that the processor cannot establish.

The export does not duplicate this explanation in separate reason, outcome, or
disposition fields. It contains no diagnostic run, operation, cause, acquisition,
turn, handoff, or progress IDs, generation counters, origin metadata, or capture
timestamp. Existing request diagnostics continue to carry their own request details.

The snapshot contains no item bodies, partition-key values, credentials, raw
continuation or session tokens, request timeline, or exception chain. It also
does not export current acknowledged progress, current durable progress, a
per-lease inventory, active-request listings or counts, or per-phase last-start
and last-success timestamps. It does not declare that the worker is healthy.

There is deliberately no snapshot-wide lease token. Different phase slots can
contain failures from different leases. The workload and worker names apply to
the snapshot, and each populated slot supplies its own lease token when applicable.

A successful customer snapshot includes the driver and adapter records needed
for that worker. If a required part cannot be read, return an error rather than
a partial result or a successful empty list. An empty `failures` list means no
failures have been recorded, not that every operation is healthy.

### 3.2 What an exported snapshot looks like

The following complete JSON example contains one retained checkpoint failure.
Application processing succeeded before that checkpoint attempt. An independent
inspection or a later batch callback can read this record after the write timed
out. It is not a prediction made before the checkpoint's outcome was observed.

```json
{
  "workload_name": "orders",
  "worker_name": "orders-worker-01",
  "failures": [
    {
      "lease_token": "lease.00.80",
      "phase": "checkpoint",
      "observed_at": "2026-12-01T16:47:30Z",
      "message": "Checkpoint write timed out. Whether it was saved is unknown. This worker stopped processing the lease."
    }
  ]
}
```

This rendering does not select a C layout or a built-in JSON serialization API.
An application exporter can render the typed snapshot this way without exporting
the source request, batch contents, or exception chain.

Reading the same record again does not mean another failure occurred.
`observed_at` remains the time of the failure rather than the time of each read.
Comparing records can suppress repeated presentation, but cannot recover overwritten
failures or provide an exact failure count. Occurrence-time logs supply history.

## 4. Reading diagnostics through the SDK and FFI

### 4.1 The processing callback uses its batch diagnostics

The primary integration point is the diagnostics already delivered with each
batch to the application's change-processing callback. In the Rust SDK,
`ChangeFeedProcessorContext::diagnostics()` currently returns `DiagnosticsContext`
for the source read. The native wrapper calls its request-diagnostics handle
`CosmosDiagnostics`. This design adds access to run-bound processor diagnostics
through those surfaces rather than requiring a separately registered observer.

The batch diagnostics expose two distinct kinds of information:

1. The source-read diagnostics describe that batch's request, including its
   latency, retries, request charge, and response. Reading processor state must
   not change these facts or add later callback and checkpoint work to that
   request's timeline.
2. The associated processor reader returns a copied latest failure snapshot
   when requested. It is not a snapshot frozen when the request started or when
   the batch was delivered.

Every batch delivered to the processing callback carries the association with
its originating run. A shared client must not select a global or arbitrary
processor, and restarting must not redirect an older batch's reader to the new
run. Unrelated requests have no CFP association even when they use the same client.

The proposed accessor spelling is
`batch_diagnostics.change_feed_processor_diagnostics()`, returning an optional
reader. The optional shape supports non-CFP diagnostics, but a delivered CFP
batch must have a reader. Its absence is an integration error, not evidence that
the processor has no failures.

The proposed SDK names are `ChangeFeedProcessorDiagnostics` for the reader and
`ChangeFeedProcessorDiagnosticsSnapshot` for its owned result. The reader's
`snapshot()` returns the SDK's `Result<ChangeFeedProcessorDiagnosticsSnapshot>`.
It copies the currently retained records, with no network I/O, source reads, lease
mutation, or wait for processor shutdown. It takes only the diagnostic-store
locks, never a lease mutation lock. A copy failure is an error, not an empty
snapshot presented as success. The snapshot describes the worker run and may
contain a failure from another lease or an earlier batch. The failure's lease
token and observation time provide that context. The reader's association with
its original run is maintained internally rather than exported as another ID.

When the processing callback begins, its own execution has not completed.
Its batch has not yet been acknowledged, and its checkpoint has not been
persisted. The snapshot cannot report those future outcomes. A later read through the same reader can observe
newly recorded failures, but an already returned snapshot remains unchanged.

The following helper illustrates how an application can inspect diagnostics
inside its existing processing callback. It reports diagnostic read failures
without treating them as failures of application item processing. After this
helper returns, the application processes its items as usual. The helper does
not acknowledge the batch or mark the callback complete.

The reader accessor and snapshot methods are proposed API spellings, not existing
methods. `DiagnosticsContext` is currently re-exported from the driver, so final
API placement must preserve that boundary without introducing a driver dependency
on SDK types or replacing the existing diagnostics return type. The current
batch context is in `azure_data_cosmos/src/feed/change_feed_processor.rs`, and
the re-export is in `azure_data_cosmos/src/diagnostics/mod.rs`.

```rust
use azure_data_cosmos::feed::ChangeFeedProcessorContext;

fn report_processor_failures(context: &ChangeFeedProcessorContext) {
    let batch_diagnostics = context.diagnostics();
    let Some(processor) = batch_diagnostics.change_feed_processor_diagnostics() else {
        tracing::error!("CFP batch diagnostics did not provide a processor reader");
        return;
    };
    let snapshot = match processor.snapshot() {
        Ok(snapshot) => snapshot,
        Err(error) => {
            tracing::error!(
                "Could not copy the CFP failure snapshot ({:?}).",
                error.kind()
            );
            return;
        }
    };

    for failure in snapshot.failures() {
        tracing::info!(
            workload_name = snapshot.workload_name(),
            worker_name = snapshot.worker_name(),
            lease_token = failure.lease_token(),
            phase = ?failure.phase(),
            observed_at = ?failure.observed_at(),
            "{}",
            failure.message()
        );
    }
}
```

`failures()` visits recorded failures only. This application helper reports
retained state at informational severity rather than pretending that each read
is a new failure. It can repeat an older record. The application decides when to
inspect or export the snapshot, and may compare record values to avoid repeated
presentation. It cannot infer an exact error count from these reads.

The logger uses the failure's lease token, not the current batch context's token.
The optional value is omitted when the failure is worker-wide. Otherwise, a
snapshot read during processing of one lease could incorrectly label an earlier
failure from another lease.

Serializing request diagnostics must not silently read live processor state or
rewrite the request's history. An exporter that wants both explicitly reads a
snapshot and emits it as processor state identified by workload and worker,
separate from the batch's request diagnostics.

An application may instead copy selected fields to its own telemetry exporter,
write them to its logs, or return them from a health-inspection endpoint. Network
export should happen outside the diagnostic read through application-owned
facilities with explicit capacity and overflow handling. Diagnostic export must
not introduce an implicit requirement to delay batch processing. This design adds no
exporter, unbounded queue, or automatic network destination to the driver.

### 4.2 Reading when no batch is delivered

The proposed `processor.diagnostics()` accessor returns an optional reader for
the current run, or the most recent run after it has stopped. It returns None
before the first run is admitted. A run creates its diagnostic state before
initialization, so failed startup remains inspectable.

An application can retain that reader and invoke `snapshot()` from its own timer,
administrative endpoint, or existing application callback. Independent access is
necessary because the processing callback does not cover every diagnostic case:

- Empty source pages do not invoke the application processing callback.
- A source-read or deserialization failure can prevent delivery of a batch.
- A callback that remains pending can prevent delivery of the next batch.
- Initialization can fail before any batch exists.

Do not manufacture empty processing callbacks, bypass deserialization, or change
delivery behavior just to expose diagnostics. The SDK does not start a polling
timer on the application's behalf.

The returned snapshot reflects recorded failures at copy time. It does not
force unfinished work to report an outcome. In particular, a request's diagnostics
callback may run before the higher CFP layer classifies that request's result.
That later phase failure appears only in a subsequent snapshot. Individual
records are copied consistently, but combining the driver and adapter views
does not claim one globally atomic capture.

Readers are cloneable and retain only the run identity and latest phase records, not the processor, its tasks,
responses, or leases. Owned snapshots remain valid after the reader or processor
is disposed. Reading never clears failures, acknowledges a batch, releases a
lease, or changes stop behavior. Retained readers for old runs remain old-run
views. Applications control the lifetime of those readers and returned snapshots.
The worker does not keep a history of returned copies on their behalf.

### 4.3 The request-diagnostics callback is another consumer

An application may also read processor state from the `DiagnosticsContext`
received by an existing `DiagnosticsHandler`. It uses the same optional
diagnostics accessor when that operation has a CFP association. This is an
additional consumer, not a prerequisite for access from the processing callback,
and does not require a separate CFP reader stored only in `Context`.

Registration remains through `CosmosClientBuilder::with_diagnostics_handler`.
Existing callbacks retain their completion timing, registration order, and panic
behavior. They run synchronously on the operation-completion path and must remain
cheap and non-blocking. A slow handler can delay that operation, and a panicking
handler can propagate out of it. Snapshot access adds no callback invocation for
every failure, heartbeat, or phase transition.

When source and Cosmos lease clients are separate, configure each client whose
completed requests should invoke that handler. A custom store that does not use
Cosmos request diagnostics does not acquire a request callback through this feature.
The existing callback contract is in `azure_data_cosmos/src/diagnostics/handler.rs`.

### 4.4 Native and host extraction

The native adapter makes the same run association available through the
`CosmosDiagnostics` accompanying a delivered change feed batch. Its pull operation
copies the driver-owned portion of that run's snapshot. It exports codes, scalar
values, presence flags, and text with explicit lengths for the same minimal fields. Rust
references, trait objects, futures, containers, and exception graphs never cross
the ABI.

A host processing callback requests the copy through the batch diagnostics, then
combines it with that host's own deserialization and callback records for the same
run before presenting the customer snapshot. The
driver does not call arbitrary foreign application code from its runtime threads
and does not introduce a CFP event queue. A host may also request the same copy
independently when no completion is arriving.

The copied snapshot must survive release of the originating completion. Existing native
request diagnostics are borrowed from a completion until that completion is
freed, and the new association does not extend that pointer's lifetime. Before
freeing the completion, the host must copy the snapshot or obtain a separately
owned run reader through the processor-level API. Retaining a borrowed pointer
does not satisfy this requirement. The native accessor must make ownership,
buffer lengths, and handle lifetimes explicit while preserving this copy contract.
A missing run, insufficient capacity, and an export error
must be distinguishable from a successful snapshot with an empty failure list.
Unknown codes must be handled without invalid enum construction.
Buffer-capacity checks prevent invalid writes and do not impose a processor
memory quota. If caller-provided storage is too small, report the required size
rather than truncate strings or return a partial snapshot as success.

This specifies the diagnostic boundary without authorizing a full native or Go
processor implementation. ABI-only checks must report missing processor or host
integration rather than claim end-to-end coverage.

## 5. Logs are the historical record

Logs are emitted when an event occurs, not when someone later reads a snapshot.
They identify the workload, worker, affected lease when applicable, lifecycle
phase, time, and useful message. Otherwise an overwritten failure could disappear
without ever reaching the application's historical record.

### 5.1 Event names and contents

The following is the proposed log contract, not existing output. The logger
supplies the timestamp, severity, and event name. The CFP adds workload name,
worker name, the affected lease token when applicable, the phase when applicable,
and one message. Failure logs preserve the failure observation time. If the
logging sink assigns a different emission timestamp, include `observed_at`
rather than losing when the failure was observed.

Worker-wide records, such as run creation, do not invent a lease token or use
sentinels such as "all" or an empty string. Parent recovery records identify the
parent lease, while a child's acquisition and processing records identify that
child. Identity values are structured fields that the formatter escapes correctly,
not text interpolated into the message.

The message carries the useful explanation instead of a generic "phase failed"
line followed by a second error-message field. The examples below illustrate
its content. They do not require a separate property for every fact in the text.

| Event | Message content |
| --- | --- |
| `cfp.run_created` | State that a run was created, without claiming initialization succeeded. Configured mode or policy may be named when useful. |
| `cfp.start_position_selected` | Explain whether the read starts from Now, a configured timestamp, saved progress, or an inherited checkpoint, and why. Include the selected timestamp when relevant, never a raw continuation. |
| `cfp.phase_started` | Name the phase that started, such as "Application callback started." This does not create an active-request inventory. |
| `cfp.phase_completed` | State the observed success, failure, or ordinary cancellation. For checkpoint success, say that persistence was confirmed. An empty source result is not a failure. |
| `cfp.failure` | Log the sanitized message stored in the phase's latest failure record. It explains the error, any uncertainty, and consequential processor response without a second generic message. |
| `cfp.retry_scheduled` | Explain what will be retried and after how long, such as "Source read will be retried in 500 ms." |
| `cfp.progress_acknowledged` | Distinguish acceptance in memory under Deferred from acknowledgment after confirmed persistence under Eager. |
| `cfp.checkpoint_decided` | Explain whether a write is required or skipped and the actual policy reason, such as "Checkpoint persistence was deferred because the interval has not elapsed." |
| `cfp.ownership_changed` | State acquisition, ownership loss, expiry, or confirmed release for the identified lease. A release request is not a confirmed release. |
| `cfp.topology_decision` | Explain the recovery stage and why processing is blocked or can resume. State that children inherit persisted parent progress when applicable. Do not describe remapping as combined logical progress. |
| `cfp.stop_requested` | State that normal processing admission has closed for shutdown. |
| `cfp.run_stopped` | State whether shutdown succeeded or failed, including unconfirmed persistence or cleanup. Local task completion alone is not successful shutdown. |

These logs use customer identity, phase, and time for investigation. They do not
add unique per-operation correlation IDs or promise an exact request trace.
Detailed activity IDs, retries, and request timelines remain in the existing
request diagnostics. Relevant status, substatus, and retry delay may appear in
the error text, but are not duplicated as mandatory CFP properties.

Ordinary cancellation is not a fabricated failure. Process termination can
prevent a terminal record from being emitted. Raw credentials, item contents,
continuation tokens, and session tokens remain excluded. This feature does not
automatically add metric labels or introduce a metrics exporter.

### 5.2 Severity and interpretation

Run creation, start-position selection, stop requests, successful stop, ownership
changes, and topology decisions use informational severity. Phase starts and
completions, progress acknowledgments, and checkpoint decisions use trace
severity. A failed phase still has a trace-level completion record, while its
failure is reported separately through `cfp.failure`.

Retry scheduling uses debug severity. Recoverable `cfp.failure` records use
warning severity. Failures that terminate startup or shutdown, or leave cleanup
unconfirmed, use error severity, as does an unsuccessful `cfp.run_stopped`.
A normal empty source page is not a warning.

With the required verbosity enabled and records retained, an application can:

1. Follow a read through deserialization and callback completion, acknowledgment,
   and confirmed persistence to explain what happened to a batch.
2. Follow phase messages for the identified worker and lease to investigate
   where processing stopped making progress, without requiring new operation IDs.
3. Follow restart and handoff decisions to distinguish use of saved progress,
   a fresh Now start, and replay from a parent's persisted checkpoint.

Snapshot export serves a different purpose. A callback can report the latest
known failures without collecting request objects, but it cannot reconstruct
these sequences from overwritten phase slots or prove that a retained failure
is still active.

UTC identifies when each observation was made, while any elapsed duration in a
message uses a monotonic clock. Acknowledgment is not durability.

Reuse configured logging facilities. High-frequency successful decisions belong
at diagnostic verbosity rather than warning or error severity. Customer sinks
own retention and filtering, and sampled logs are not a complete audit history.
The driver must not add a private collector, unbounded buffer, network export,
or customer callback under lease locks. Disabled or failed logging leaves snapshots
and processing intact. Process termination or incomplete logging makes a missing
terminal record inconclusive.

Native logs must reach host-configured logging for history. Snapshot polling is
not a substitute, and the driver must not invoke arbitrary foreign application
code from its runtime threads to deliver them.

### 5.3 What application logs look like

The following examples use an illustrative text formatter. The SDK supplies the
event name, message, severity, and structured fields. The application's logging
sink chooses timestamp placement, whitespace, and whether to render text or JSON.
The line wrapping below is for readability. These are proposed examples, not
logs from an executed test.

An application callback begins and then returns an error:

```text
2026-12-01T16:45:02.095Z TRACE cfp.phase_started
  message="Application callback started."
  workload_name=orders worker_name=orders-worker-01 lease_token=lease.00.80
  phase=application_callback

2026-12-01T16:45:02.120Z WARN cfp.failure
  message="The application handler returned an error. The batch was not acknowledged."
  workload_name=orders worker_name=orders-worker-01 lease_token=lease.00.80
  phase=application_callback

2026-12-01T16:45:02.120Z TRACE cfp.phase_completed
  message="Application callback completed with an error."
  workload_name=orders worker_name=orders-worker-01 lease_token=lease.00.80
  phase=application_callback
```

The failure message explains that this batch was not acknowledged. It does not
claim that the callback had no application side effects. Reading a snapshot
later would return this message with its original observation time, not create
another runtime failure.

A restart that has no saved continuation explains its initial-position choice:

```text
2026-12-01T16:45:59.900Z INFO cfp.run_created
  message="Change feed processor run created."
  workload_name=orders worker_name=orders-worker-01

2026-12-01T16:46:00.000Z INFO cfp.start_position_selected
  message="Starting from Now because this lease has no saved continuation."
  workload_name=orders worker_name=orders-worker-01 lease_token=lease.00.80
  phase=source_read
```

This explains why the processor may not deliver changes written before the new
Now position. It is not a successful checkpoint or evidence that those changes
were processed. The run-wide creation record has no lease token, while the
position-selection record identifies the lease whose read is about to begin.

For a callback that remains pending, the relevant record can instead be:

```text
2026-12-01T16:46:05.000Z TRACE cfp.phase_started
  message="Application callback started."
  workload_name=orders worker_name=orders-worker-01 lease_token=lease.00.80
  phase=application_callback
```

If the retained logs show this callback start with no later completion, failure,
or cancellation for the worker and lease, the callback is a useful investigation
point. These minimal records are not a unique per-operation trace.
There is no fabricated "stuck" error or new failure-slot entry merely because
the operation is pending. Filtered or lost logs make a missing terminal record
inconclusive.

In a separate scenario, application processing succeeds but the checkpoint's
outcome is unknown. Its failure record is different from a callback failure:

```text
2026-12-01T16:47:30Z WARN cfp.failure
  message="Checkpoint write timed out. Whether it was saved is unknown. This worker stopped processing the lease."
  workload_name=orders worker_name=orders-worker-01 lease_token=lease.00.80
  phase=checkpoint
```

This is the failure shown in the JSON snapshot above. The message preserves the
uncertainty without adding an outcome field. It explains why lease processing
stopped and why a later guessed-version release or checkpoint-success record
would be incorrect.

### 5.4 Illustrative checkpoint continuation

This example shows what a continuation stored by a checkpoint can look like.
It is documentation only. It adds no continuation field to logs or snapshots
and introduces no option to log real tokens.

The current driver produces a string with the `c2.` encoding prefix followed by
base64url-encoded JSON without padding. This is the driver's existing token
envelope, not a new coordination-record schema or an example label. A synthetic
LatestVersion continuation for the example lease is:

```text
c2.eyJvcCI6IkNoYW5nZUZlZWQiLCJyaWQiOiJleGFtcGxlLWNvbnRhaW5lci1yaWQiLCJyb290Ijp7ImtpbmQiOiJ1bm9yZGVyZWRfbWVyZ2UiLCJhY3RpdmVfdG9rZW5zIjpbeyJtaW5fZXBrIjoiMDAiLCJtYXhfZXBrIjoiODAiLCJzZXJ2ZXJfY29udGludWF0aW9uIjoiZXhhbXBsZS1zZXJ2aWNlLWNvbnRpbnVhdGlvbiJ9XSwic3RhcnRfZnJvbSI6eyJraW5kIjoibm93In0sIm5leHRfcG9sbF9taW5fZXBrIjoiMDAifX0
```

Decoding that example reveals the following state:

```json
{
  "op": "ChangeFeed",
  "rid": "example-container-rid",
  "root": {
    "kind": "unordered_merge",
    "active_tokens": [
      {
        "min_epk": "00",
        "max_epk": "80",
        "server_continuation": "example-service-continuation"
      }
    ],
    "start_from": {
      "kind": "now"
    },
    "next_poll_min_epk": "00"
  }
}
```

The container RID binds the token to its source. Each active entry preserves
server progress for an EPK interval. The original start position applies to
ranges without saved progress, and the next-poll boundary restores polling
rotation. The server continuation remains opaque. For AllVersionsAndDeletes,
the current encoder also records the full-fidelity marker `cfm: true`.

The example follows `ContinuationToken::encode` in
`azure_data_cosmos_driver/src/models/continuation_token.rs` and the node-state
serialization in `azure_data_cosmos_driver/src/driver/dataflow/snapshot.rs`.
Its container RID and service continuation are deliberately synthetic, so it
cannot resume a real feed.

A checkpoint saves the complete encoded string as `continuation_token`, not
just the inner service value. It is considered durable only after the conditional
write is confirmed. Applications must not construct, modify, or compare these
opaque strings to infer progress. Base64 encoding is not encryption. Actual
continuations remain excluded from ordinary logs and the exported failure snapshot.

## 6. Acceptance

Reuse real failure fixtures and a test log sink. Assert the event names, customer
dimensions, phases, observation times, and useful error messages above. Unknown
checkpoint outcomes and consequential processor actions must remain explicit in
the message. Do not compare the
application formatter's whitespace or timestamp prefix, or require arbitrary
backend exception text. Retain the checkpoint and ownership regression tests.

- Fail a callback and a source read separately. The correct layer and phase must
  record each failure. Logs must distinguish delivery, callback failure,
  abandonment, and the absence of a successful checkpoint.
- Apply a checkpoint and lose its response. The snapshot and logs must preserve
  uncertainty, explain authority invalidation and suppressed release, and never
  report false checkpoint success.
- Generate thousands of concurrent failures across many leases and workers.
  Each worker retains at most one consistent latest record for each phase.
  A newer failure for a different lease replaces that phase's older record,
  while another phase or worker remains unchanged. No per-lease history, retained
  exception graph, or batch payload accumulates. Success does not erase a failure.
- Vary the lengths of workload names, worker names, lease tokens, and sanitized
  messages. Their full values survive snapshot reads without a new diagnostic
  length limit, hashing, or truncation. Assert retained record counts rather than
  a fixed allocation size. Separately verify that credentials, item bodies, and
  raw tokens remain excluded.
- Copy snapshots through SDK and native adapters. Customer dimensions, phase,
  failure time, and complete message must agree. Validate buffer capacity,
  unknown phase-code handling, and lifetimes.
  Returned copies must outlive the worker without retaining its tasks.
- Deliver a real typed batch and obtain the proposed reader through
  `ChangeFeedProcessorContext::diagnostics()`, without registering a
  `DiagnosticsHandler`. Verify that the reader belongs to the originating run
  and that a missing association is reported rather than treated as empty state.
- Read a snapshot inside the processing callback. It must not claim that this
  callback completed or that its checkpoint succeeded. Record a later failure
  and read again: the new copy may change, but the prior copy and original
  source-read latency, charge, retry history, and response remain unchanged.
- Verify that the snapshot can contain another lease's failure without attributing
  it to the current batch. Its lease token must identify the affected lease,
  not be copied from the batch reading the snapshot.
- Verify the exact configured workload and reporting worker names on every log
  and snapshot. Lease-scoped records retain the affected lease token, while
  worker-wide records omit it. Test multiple leases, shared clients, restart,
  and parent-to-child handoff without mixing these identities.
- Register a request-diagnostics handler and use the same optional diagnostics
  accessor. Reading remains non-destructive, repeated reads may contain the same
  failure time and message, and no new observer API or callback invocation is required.
- Share a client between processors and issue unrelated requests. Each CFP
  callback must see only its originating run's reader, and unrelated callbacks
  must not receive one. Restart must not redirect a retained old-run reader.
- Run the callback before a higher-level phase records its failure. Verify that
  the callback does not invent that outcome and that an independent subsequent
  snapshot can see it. No synthetic request completion is emitted to deliver it.
- Return no reader before the first admitted run, preserve diagnostic state after
  failed initialization, and retain the stopped run until a new run is admitted.
  Read errors must not be replaced with successful empty snapshots.
- Hold a callback or storage operation pending. Its start must be observable
  before completion, without inventing a failure merely because it is pending.
  A complete captured log sequence must identify the waiting phase. An independent
  snapshot read must finish without waiting for that operation or its lease lock.
  Starting or holding the operation without a failure must not create another
  retained record or change the phase's retained failure time and message.
- Exercise an empty page, a source-read failure, a deserialization failure, and
  failed initialization. Independent access must remain available without
  invoking a synthetic processing callback or changing acknowledgment behavior.
- Free a native batch completion after obtaining an owned snapshot or independent
  reader. The owned value remains usable, while the borrowed `CosmosDiagnostics`
  pointer is no longer valid. Retaining a reader must not retain the batch payload.
- Capture the structured events above. Verify their required fields, severity,
  confirmed-versus-unknown persistence explanations, and absence of raw
  tokens or item data. The callback sample reports retained state, not a guarantee
  that every intervening failure was delivered.
- Render the application's JSON projection. It must contain only workload name,
  worker name, and a list of populated phase records. Each record contains its
  phase, observation time, message, and lease token when applicable. Empty phases
  are omitted, and no diagnostic IDs or additional metadata appear.
- Fail the copy of a required driver or adapter state. The customer snapshot must
  report the error rather than appear complete with missing records. Repeated
  successful reads preserve the original failure time and do not emit new
  runtime failure events.
- Validate the synthetic continuation's encoding against its decoded example.
  This is a documentation check, not service-resume evidence. Check that real
  continuations remain absent from the log and failure-snapshot export paths.
- Disable logs, stop, and restart. Snapshots must still work, reads must not
  affect stop, and a new run must have empty slots and a distinct identity.
  The new worker must not promise access to the old run's history.

Report local, ABI-only, host integration, ignored, and service coverage separately.
No live resources are needed solely to validate this retention model.
