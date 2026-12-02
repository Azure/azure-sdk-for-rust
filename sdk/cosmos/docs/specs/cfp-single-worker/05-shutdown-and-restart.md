# Single-worker CFP - Shutdown and restart

> **Spec status:** Ready
> **Revision:** 12
> **Implementation:** Reconciliation required
> **Last verified revision:** None
> **Evidence:** Session 32129303-be82-408f-9770-5ca8f2da909c; uncommitted implementation and validation in `05r4-validation-report.txt`. Local: 4,915 passed, 0 failed, 482 ignored; latest selected live: 26 passed, 1 failed. Required timestamp-start coverage remains unresolved; Spec 04 gaps remain visible. Follow-up `timestamp-validation-report.txt` confirms the requested time and an initial raw empty 304 continuation, with no lost SDK callback; its `_ts` eligibility inference is qualified. `timestamp-same-source-report.txt` records actual `crts`/LSN controls and failing CFP/later fresh pull on the same source; cause unresolved. Initial lifecycle evidence was None.
> **Date:** 2026-11-26
> **Updated:** 2026-12-02

## 1. What stopping a worker means

Stopping closes admission for normal work and waits for issued operations and
required cleanup to settle. It does not roll back application effects or remote
writes. This specification describes cancellation by worker activity so that
each operation has a clear owner during shutdown.

Work is ordered against cancellation when it executes, not when its future is
constructed. It either begins before stop is accepted or is prevented from
starting. After stop, the worker admits no normal reads, callbacks, acquisitions,
renewals, checkpoints, retries, or return to the ready queue. Safe cleanup and
the maintenance needed for a required Deferred flush are exceptions, not a way
to reopen normal processing.

An unissued operation, an issued operation with a pending outcome, and a confirmed
operation require different treatment. Cancellation cannot turn an uncertain
write into a known failure. Confirmed document and version updates must finish
consistently before another mutation uses them. Issued work retains the deadlines
defined in `02-workload-initialization.md`, `03-single-lease-ownership.md`, and
`06-topology-changes.md`. Stop does not reset them or substitute the source-read
timeout. Permitted cleanup and drain retries remain bounded.

The SDK and driver share one cancellation signal and an awaitable notification
per run. A waiter must not miss cancellation racing with its registration.
Restart creates fresh state. Cancellation, local settlement, valid ownership,
and confirmed remote cleanup remain separate facts.

Eager may abandon a checkpoint that has not been issued. Deferred must flush
accepted ordinary progress, subject to the split exception in
`07-deferred-persistence.md`. Neither policy waits for unfinished callbacks to
finish processing, introduces an implicit callback timeout, or adds a public
forced-stop mode. Generic takeover remains out of scope.

All tasks and resources stay tracked until their users settle and they can be
disposed of once. Shutdown must not detach writes, block destructors on I/O,
hold a worker-wide I/O lock, close shared clients, or revive stale acquisitions.

## 2. Initialization

The initializer performs its own cleanup. Shutdown does not add another worker
or a database sweep. Cancel this processor's validation, identity, topology, and
storage waits without canceling shared credential or cache work. Stop reading
further pages. An incomplete listing proves neither absence nor complete coverage.

Local validation, sorting, and payload preparation stop at cooperative boundaries
without exposing partial shared state. Long synchronous work must allow such
boundaries. An unissued claim write is prevented from starting. An issued claim
write must settle, and only its confirmed owned version authorizes cleanup.
A matching owner read afterward cannot supply that authority.

Close admission for parallel lease creates and account for every issued outcome.
Keep applied lease records. Do not publish `.info` from partial coverage or begin
publication after cancellation. A valid marker whose write was already issued
may commit and must remain for restart.

After issued initialization writes settle, conditionally delete only this run's
confirmed `.lock`. Retain both primary and cleanup errors. Do not adopt a newer
version or repeat cleanup that already completed. Partial leases and valid
completion records are preserved rather than rolled back.

## 3. Lease acquisition

Cancellation stops discovery, pending waits, and acquisition writes that have
not begun. Issued writes must settle. A confirmed, still-valid acquisition is
tracked only for release, not for new polls or renewals.
`NotApplied` grants no ownership. A conflict, expiry, or unknown result grants no usable
authority and is reported. Canceled startup must retain every partially acquired
lease and pending outcome, not stop at the first failure or publish running state.

## 4. Lease renewal

Keep necessary renewal alive while Deferred drains. Do not mark the acquisition
as releasing yet.
Otherwise cancel timers, lock waiters, and unissued work without canceling the
current lock holder. Settle issued renewal before same-lease cleanup:

If renewal is Applied, retain the new document and version consistently so that
safe release can use them. A confirmed `NotApplied` result follows the
ended-acquisition policy in `03-single-lease-ownership.md` and does not extend the
heartbeat. A conflict, expiry, or unknown result ends local use and prevents
release through uncertain authority.

## 5. Change feed polling

Wake and exit pending demand and readiness waits without a fabricated empty page.
Finish or undo reservations exactly once. Cancel lock waits or finish consistent
local snapshots. Cancel this processor's planning, metadata, or source wait and
account for its task. Late responses cannot dispatch callbacks or checkpoint. Shared
clients and cache operations remain available.

Cancel retry waits, idle delays, and failed-turn delays, including zero delay. Stop does not take
the lease-local retry path used during normal batch processing.

## 6. Callback and batch processing

The SDK discards a decoded result or abandons a delivered batch if cancellation
prevents callback admission. Successful decoding alone is not processing success.
If cancellation wins while the callback is pending, the SDK stops polling it
cooperatively. Synchronous callback invocation must still be accounted for and
cannot be forcibly interrupted. Errors and unwind panics never authorize a
checkpoint, and process-aborting panics are outside recovery.

Application I/O and independently spawned work may survive cancellation.
Shutdown cannot claim that those effects were rolled back or completed, and
replay may repeat them. If callback success races with stop, Eager may abandon
an unissued candidate. Deferred orders acknowledgment against admission closure:
progress accepted before closure belongs to the final flush target, while a later
acknowledgment is rejected and abandoned. A dropped future never implies success.

Disposal acts exactly once against the originating run, acquisition, and turn.
It cannot return work to the ready queue during shutdown or mutate a replacement
owner's acquisition.

Use RAII abandonment for unfinished batches and their owning futures, so correctness
does not depend on every exit explicitly calling abandon. Destructors do local cleanup
only, not checkpoint or release I/O. Issued writes still follow the checkpoint
settlement rules below.

## 7. Checkpoint persistence

For **Eager**, never checkpoint unsuccessful nonempty work. Cancel unissued
payload preparation and lock waits and discard candidates without canceling another lock holder.
Release uses only confirmed stored progress.

When an issued checkpoint is Applied, update the continuation, document, and
version consistently without an intervening asynchronous gap before cleanup can
use them. Release preserves that confirmed state.

If the write is confirmed `NotApplied`, or is waiting to retry after such a
failure, abandon the candidate and issue no further normal checkpoint retry.
Release is permitted only while authority remains valid.

A conflict, expiry, unknown outcome, or timeout without confirmation ends the
acquisition. It cannot produce a successful acknowledgment, a retry with a
refreshed version, or a guessed-version release. Late results cannot revive it.

Empty-page writes obey the same boundary, updating `processed_at` when the
continuation advances and preserving it when unchanged.
Resource disposal is not proof of remote rollback.

### 7.1 Deferred final flush

`07-deferred-persistence.md` defines which accepted progress must be flushed,
how renewal continues while that flush is pending, and when release can begin.
It also explains the committed-parent split exception and its acceptance cases.
Required Deferred work is an exception to normal-work cancellation, not a second
shutdown policy.

## 8. Release and cleanup

Shutdown reuses ownership release and initializer claim cleanup rather than a
housekeeping subsystem. For each resource, it first closes normal admission,
then settles the issued mutation and any required drain or reported failure,
and finally performs safe conditional cleanup. Independent leases and claims
clean up concurrently rather than waiting at a worker-wide barrier.

Lease release then uses the budget and mutation contract in
`03-single-lease-ownership.md`. Initialization-claim release uses
`02-workload-initialization.md`.
Do not charge prior checkpoint settlement or drain to a not-yet-admitted release or
restart an already-admitted release budget. Unknown means locally stopped,
remotely unconfirmed. Keep original plus cleanup errors and attempt other safe
cleanup. Repeated stop waits share outcomes rather than issue duplicate writes.

Join tracked tasks and dispose of resources after settlement. A finished task,
closed channel, or completed wait does not prove remote release.

### 8.1 Topology handoff

Stop admits no new journal creation, parent linking, recovery fencing, child creation, parent deletion,
fence confirmation, or activation. Issued writes settle within the stage budgets
defined in `06-topology-changes.md`.
Retain journals, fences, partial children, and frozen links and progress. Safe owner
release is allowed, but never clear a link, force a next stage, or checkpoint a
suspended parent. Applied parent deletion does not authorize a new fence after stop.
Restart reconciles preserved state. Neither rollback nor ordinary cleanup may
delete these records.

For Deferred, apply the parent-link decision table in
`07-deferred-persistence.md`. Do not infer a handoff flush from ordinary
stop. Incomplete safely retained handoff is not rollback failure, but unknown
writes and failed cleanup remain errors.

## 9. Lifecycle and restart

Lifecycle calls follow these rules:

- Canceling startup or requesting stop during startup closes admission and keeps
  partial initialization and acquisitions tracked through cleanup. The worker
  must not publish a running state.
- A concurrent start, or a start while stopping, returns the repository-standard
  lifecycle conflict.
- Starting an already-running worker and stopping one that never started are
  idempotent.
- After stop is accepted, dropping the caller's wait does not discard cleanup.
  Concurrent and repeated waits observe the same completion and errors.
- Stop succeeds only when local tasks have settled and all required Deferred
  flushes and cleanup are confirmed. Abandoning an unfinished callback alone is
  not an error. A failed flush, unknown write, lost ownership, or failed release
  remains an error even when local work has stopped.

`is_started()` reports local lifecycle state. Dropping the processor requests
cancellation and invalidates local use, but neither operation proves asynchronous
cleanup or rollback.

After old local tasks settle, restart creates fresh run, cancellation, and
acquisition state.

The restart position depends on the persisted state:

- If a valid continuation exists, restart uses it regardless of the initial start
  setting. This includes a checkpoint that was applied even though its response
  was lost.
- If a valid lease has no continuation, configured Now establishes a fresh
  position and does not promise replay of changes between runs. A configured
  timestamp retains its value and remains supported only for LatestVersion.
- Invalid tokens or missing or damaged required state cause validation or
  recovery errors rather than a fallback to Now.

The ownership specification still governs owned or uncertain leases. A matching
worker name grants no authority. The only exception is fresh conditional
handoff-only recovery, which cannot poll. Topology reconciliation runs before
normal acquisition even when `.info` allows ordinary bootstrap to be skipped.

## 10. Acceptance

Cancel at each activity boundary and verify the corresponding observable result:

- Hold initialization creates until cancellation. They must settle before claim
  release, applied partial leases and valid `.info` must survive, and restart must
  reconcile them. Compare confirmed claim acquisition with response loss and
  replacement so cleanup never guesses authority.
- Cancel acquisition before invocation and after its response is held. The first
  case issues no write. Confirmed success in the second case releases without
  source reads, while a lost response is not adopted. Track every partial acquisition.
- Stop during renewal and Deferred drain. No normal renewal starts afterward,
  but required maintenance remains serialized with the flush. Expiry is never
  revived. Confirmed responses and lost responses must produce the appropriate
  release authority, and a peer lease can release while the affected renewal is held.
- Cancel source reads, idle waits, retries, and disposal, including zero delay.
  Discard late responses, clean each reservation once, and issue no next request
  or renewed budget. Old-run completion and disposal cannot affect restart.
- Cancel before callback dispatch, while it is pending, after error or panic,
  and after success but before checkpoint issuance. No unsafe checkpoint occurs.
  Eager may replay from the baseline. Deferred flushes accepted progress but
  excludes later unfinished work. Drop probes verify payload and reservation disposal.
- Apply a checkpoint and lose its response, return `NotApplied`, and race
  confirmation with local bookkeeping. Independently inspect durable state and
  reject false acknowledgment, stale release, and normal post-stop retry.
  Repeat cancellation before and after issuing an empty-page checkpoint.
- Hold, fail, or lose a release response and cancel or repeat stop waits. Other
  safe cleanup continues, and one tracked outcome produces no duplicate writes.
- Cancel at every journal, parent-link, child-create, parent-delete, and fence
  boundary. No new topology stage or child activation begins. Preserve records
  and apply the Deferred split-race and normal-child flush checks in
  `07-deferred-persistence.md`.
- Restart with saved progress and with no continuation. In both feed modes,
  distinguish writes before and after fresh Now from between-run writes covered
  by a saved continuation. Require typed readback, no old-run effects, and errors
  for invalid tokens.

Use the real SDK and driver paths and existing provider and fault barriers. Distinguish
before invocation, after backend application but before response, and after
confirmed success. Log
calls, outcomes, versions, progress, callbacks, and task settlement. A canceled
mock future alone does not prove remote write behavior.

Run checkpoint and restart ingestion in both feed modes with both providers on capable backends,
retaining the AVAD assertions from `04-single-batch-eager-processing.md`.
Saved-progress replay tests cannot substitute a new Now. Use finite deadlines
and the coverage-reporting rules in `index.md`.

## 11. Open timestamp-start validation question

Why can a fresh LatestVersion reader from the chosen start timestamp stop returning a confirmed
eligible item later in the same-source experiment?

An earlier-start control confirmed that the older item's `crts` was two seconds
before the chosen start timestamp and the newer item's `crts` was two seconds
after it. The control also confirmed their LSNs.
Initial direct pull and HashMap CFP delivered the new item. Later Cosmos CFP
and fresh direct pull returned empty source pages. This excludes callback-loss
in those observations, but does not identify a provider, session, or service cause. Initial session tokens
matched passing requests. Elapsed time, lease activity, and shared client state
were not isolated.

Compare clean-client and peer-SDK reads of identical history and the same start timestamp, and correlate initial
backend traces. Details remain in `timestamp-same-source-report.txt`. Preserve
assertions and empty-page persistence. Timestamp coverage is separate from
shutdown passes, TTL, and AVAD shape. Now resets or consistency restrictions
do not resolve it.
