# Single-worker CFP - Single lease ownership

> **Spec status:** Ready
> **Revision:** 10
> **Implementation:** Reconciliation required
> **Last verified revision:** 6
> **Evidence:** 2026-11-25 uncommitted revision-6 verification: session `32129303-be82-408f-9770-5ca8f2da909c`, `files/03r6-validation-report.txt`, `files/03r6-tested-files.json`, `files/03r6-validation-summary.json`, `files/03r6-final-full-tests.log`, `files/03r6-analyzer.log`. HashMap/emulator and four real-account configurations passed concurrency/serialization and periodic persisted-renewal checks; all test-owned databases deleted.
> **Date:** 2026-11-24
> **Updated:** 2026-12-01

## 1. Lease ownership

After workload initialization, the driver acquires, renews, and releases leases
through the retained provider described in `01a-lease-store-abstraction.md`.
An initialization claim is not ownership of a partition. Batch processing is
described in `04-single-batch-eager-processing.md`. Balancing and generic takeover
remain out of scope, apart from the narrowly defined handoff recovery below.

A lease is unowned when its owner is null. Its historical heartbeat and progress
do not grant authority. Acquisition requires a confirmed conditional write that
sets the owner and heartbeat and returns a version. Reading a record that already
contains the worker's name is not equivalent to acquiring it.

Ownership expires when `current UTC > last_heartbeat_at + 90 seconds`. Exactly
90 seconds is not expired. Expiry neither clears the stored owner nor transfers
authority to another worker.

Topology handoffs impose additional restrictions. A parent with a valid
`pending_handoff_id` cannot be acquired for normal processing or polled, and
cannot accept checkpoints. It permits only handoff preparation, renewal, retirement, and safe
release. A child remains blocked until its creating handoff has confirmed
retirement and complete successor coverage. A null child owner is not enough.
A retirement fence is not a lease and cannot be acquired, polled, renewed, or
deleted through ordinary cleanup.

These descriptions do not add schema fields. The handoff graph must be validated
before acquisition even when `.info` skips ordinary bootstrap. The rules are
defined in `02-workload-initialization.md` and `06-topology-changes.md`. Positive
eligibility proof may be cached for the run, so normal source polls need no
additional provider call. Normal mutations preserve both handoff links.

## 2. Ownership transitions

The provider, workload, lease identity, EPK range, worker identity, confirmed
version, and heartbeat validity belong to one acquisition. Reusing a name or ID
never lets an old context borrow a replacement owner's authority.

Discovery uses paginated `list` and optional `read`. Driver-owned payload updates
use conditional `replace`. A successful acquisition sets owner and UTC
`last_heartbeat_at` and retains the returned version. Renewal updates only the
heartbeat and version. Release clears only the owner and ends the local context.
It preserves the last heartbeat and does not delete saved progress.

All three mutations preserve the EPK bounds, continuation, `processed_at`, and
handoff links. Expiry or ownership loss ends local use without overwriting a
replacement owner's state.

Default heartbeat interval is **10 seconds**, ownership expiration **90 seconds**.
These are starting defaults, not measured optima. The approximate number of
dedicated heartbeat writes per second is the lease count divided by ten.
The stored field is `last_heartbeat_at`,
not `heartbeat_at`. Monotonic clocks schedule renewals and retries, while UTC
evaluates stored expiry. Only
confirmed renewal extends local validity. `processed_at` is never a liveness
indicator. The 600-second initialization claim has a separate purpose and lifetime.

## 3. Operation bounds and independent maintenance

The following driver budgets also apply to Eager processing, shutdown, and
Deferred persistence. They are not new public configuration options or
provider-client network timeouts.

| Operation | Monotonic budget and start |
| --- | --- |
| One acquisition or ownership-discovery attempt | The budget is 30 seconds from admission and includes supporting reads, validation, provider calls, and retry waits. |
| One renewal or checkpoint | The budget is 30 seconds from admission, before waiting for mutation serialization. It includes preparation, provider calls, and retry waits. Eager and Deferred use the same bound. |
| Lease release | The budget is 5 seconds from admission to the release phase. It includes serialization, provider calls, and retry waits. The shutdown specification defines when this phase may begin. |

Each logical provider I/O permits **five retries after its initial call** (six
calls maximum), with waits of **100, 200, 400, 800, and 1,600 milliseconds**.
Only retryable reads or listings, and writes classified as both `Retryable`
and `NotApplied`, may be retried. The payload and expected version remain unchanged.
Supporting calls share the enclosing operation's
deadline, not a fresh 30 seconds each. Provider-client retries consume that
deadline but do not reset this counter.

Success must be observed before the deadline. At or after it, report timeout
and admit no new provider call or retry. A late result cannot revive ended authority.
Expiry, ownership loss, or cancellation can end work earlier. An issued write
without confirmed outcome is uncertain. A timeout before invocation is not an
issued write. Neither retry, heartbeat, nor stop extends an admitted operation's
deadline. Settle older issued work under its remaining budget before admitting
release. The five seconds is not a total-stop deadline.

A required Deferred write for a newer frozen target is a separate operation,
not a budget reset of an older write. `07-deferred-persistence.md` explains when
that write is required. Bootstrap and initialization-claim cleanup use the
budgets in `02-workload-initialization.md`. Topology recovery uses the stage
budget in `06-topology-changes.md`. The six-second source timeout applies only
to change feed I/O, as described in `04-single-batch-eager-processing.md`.

An acquisition conflict, `NotFound`, or `Unknown` result grants no authority.
A matching owner name cannot change that outcome. A renewal conflict, `NotFound`,
`Unknown`, non-retryable failure, or retry exhaustion ends local use and must be
reported without extending validity.

A release conflict or uncertain result leaves local processing stopped and
remote cleanup unconfirmed. Only retryable, known-not-applied failures may be
retried within the release budget.

Cancellation or timeout without a result is uncertain. An ended context cannot adopt
a read-back version or resume work. The stored owner may remain and a write may commit.
The five-retry precedent comes from
[Java](https://github.com/Azure/azure-sdk-for-java/blob/e3d46ee89df351b0f2ff40a1c954262101d5ad3d/sdk/cosmos/azure-cosmos/src/main/java/com/azure/cosmos/implementation/changefeed/epkversion/DocumentServiceLeaseUpdaterImpl.java#L34)
and [.NET](https://github.com/Azure/azure-cosmos-dotnet-v3/blob/5f1207b1b4d110c08e0c765394b6d7e76d3a1b3a/Microsoft.Azure.Cosmos/src/ChangeFeedProcessor/LeaseManagement/DocumentServiceLeaseUpdaterCosmos.cs#L20).
Their refreshed-version conflict recovery is not adopted.

One lease's pending renewal cannot block due renewals, timers, release, or stop
for other leases. Maintenance must not introduce a round barrier, untracked
writes, a worker-wide I/O lock, a dedicated OS thread per lease, or a public
concurrency option. The existing asynchronous runtime may use multiple executor
threads. No particular single-task or FuturesUnordered design is required.

Within one acquisition, heartbeat, checkpoint, and release mutations never
overlap, including their retry waits. Each mutation prepares its payload and
version when it starts. Release closes renewal admission and settles the current
mutation before proceeding.

## 4. Handoff-only restart authority

A fresh recovery attempt may conditionally fence a **validated linked parent**
under `06-topology-changes.md`, even if it still names the former owner. Preserve
frozen continuation, `processed_at`, EPK interval, and both links. Set the recovering
owner and new heartbeat using the observed version. Only confirmed `Applied` grants
a new handoff-only context and invalidates the former version.

It may renew, finish children, retire, or safely release. It may not poll, invoke
callbacks, checkpoint, clear the link, change the manifest, or take over an
ordinary unlinked lease. A conflict or unknown result ends the attempt. A fresh bounded
reconciliation must establish new authority. If the parent is gone, use the
fence recovery described in `06-topology-changes.md`. Children still require
normal acquisition. The lease-store version guarantees ensure that stale parent
writes fail against the fence.

## 5. Acceptance

Run the real lifecycle through HashMap and Cosmos providers with controlled
time and provider-boundary barriers. Source delivery is tested in
`04-single-batch-eager-processing.md`.

- Exercise acquisition, renewal, release, and reacquisition using successive
  confirmed versions. Verify that protected fields survive each mutation and
  that an old heartbeat does not prevent reacquisition of an unowned lease.
- With controlled time, make renewal due at 10 seconds. Only confirmed success
  extends validity. Ownership is valid at exactly 90 seconds and expired
  afterward, while UTC adjustments do not drive monotonic renewal scheduling.
- Return five retryable failures followed by success and require six calls.
  Six failures must not produce a seventh. Verify the five retry waits and
  earlier termination on deadline, conflict, uncertainty, or non-retryable failure.
- Show that serialization and supporting reads consume the same 30-second
  operation budget. Release receives five seconds after prior work settles,
  including its lock and retry waits. Stop neither shortens nor resets an issued
  operation, and an unconfirmed timeout cannot claim release.
- Lose acquisition, renewal, and release responses after storage application.
  No unknown result grants authority or implies success. Delayed mutations from
  a deleted acquisition must fail against a recreated record.
- Verify that journals, fences, suspended parents, and blocked children cannot
  acquire for polling. Handoff-only recovery rejects an unlinked parent and
  permits neither source reads nor checkpoints. Response loss requires a new
  confirmed conditional write, not reuse of the old context.
- Hold one lease's first renewal within its budget while two peer leases each
  renew twice. Separately fail that renewal and verify that the peers continue.
  The affected lease's release waits behind its renewal, uses the returned
  version only after success, and never overlaps it.
  At most one mutation is in flight for each lease.
- Independently observe persisted leases over several heartbeat intervals.
  Record observation start and end, ID, owner, EPK bounds, heartbeat, version,
  continuation, and `processed_at`. Each continuously owned lease must show at
  least two heartbeat and version changes while protected fields remain unchanged.
  Both peer leases must advance while the first lease's renewal is held.

Observations are not atomic snapshots or proof of concurrent execution. Retain
barriers and counters. Do not require every sample to change or all leases to advance
together. Failed reads are not successful samples. Stop and await the worker before cleanup, and
distinguish pre-write failure from response loss after actual application.
Use `index.md` validation and coverage-reporting rules.
