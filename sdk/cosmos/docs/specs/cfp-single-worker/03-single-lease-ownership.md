# Single-worker CFP - Single lease ownership

> **Status:** Implemented (behind `unstable_change_feed_processor`)
> **Owners:** Cosmos DB Rust SDK team
> **Target crates:** `azure_data_cosmos_driver` (`change_feed::processor::ownership`), `azure_data_cosmos`
> **Updated:** 2026-12-06

## 1. Lease ownership

After workload bootstrap, the driver acquires, renews, and releases leases
through the retained provider described in `01a-lease-store-abstraction.md`.
A bootstrap lock is not ownership of a partition. Batch processing is
described in `04-single-batch-eager-processing.md`. Cross-worker load balancing
and active (non-expired) lease stealing remain out of scope; **expired-lease
takeover** is supported so a restarted or replacement worker can recover after
a hard crash.

A lease is eligible for acquisition when its `owner` is `null` **or** its
ownership has expired (`current UTC > last_heartbeat_at + 90 seconds`). Exactly
90 seconds is not expired. Active leases owned by a live worker
(`current UTC <= last_heartbeat_at + 90 seconds`) are never taken over.
Acquisition requires a confirmed conditional `replace` (`If-Match` on the
observed version) that sets `owner` to the acquiring worker and
`last_heartbeat_at` to `current UTC`, while preserving `feed_range`,
`continuation_token`, and `processed_at`. Reading a record that already
contains the worker's name is not equivalent to acquiring it.

When a worker starts while some leases are still owned and not yet expired
(for example, a replacement pod starts seconds after a hard crash), the worker
acquires any immediately eligible leases and periodically re-scans (at most
every `ACQUIRE_INTERVAL` = **10 seconds**, or sooner when the earliest known
lease expiry is due) until every lease is acquired. Once all leases are owned
by the worker, no periodic acquisition listing is issued.

## 2. Ownership transitions

The provider, workload, lease identity, EPK range, worker identity, confirmed
version, and heartbeat validity belong to one acquisition. Reusing a name or ID
never lets an old context borrow a replacement owner's authority.

Discovery uses paginated `list` and optional `read`. Driver-owned payload updates
use conditional `replace`. A successful acquisition (of either an unowned or an
expired lease) sets `owner` and UTC `last_heartbeat_at` and retains the returned
version. Renewal updates only the heartbeat and version. Release clears only the
owner and ends the local context. It preserves the last heartbeat and does not
delete saved progress.

All three mutations preserve the EPK bounds, continuation, and `processed_at`.
Expiry or ownership loss ends local use without overwriting a replacement
owner's state. When two workers race to take over the same expired lease, the
conditional `replace` permits at most one winner; the loser receives a version
mismatch and leaves the winner's record untouched.

Default heartbeat interval is **10 seconds**, ownership expiration **90 seconds**,
and expired-lease re-acquisition scan interval **10 seconds** (only while
unacquired owned leases remain). These are starting defaults, not measured
optima. The approximate number of dedicated heartbeat writes per second is the
lease count divided by ten. The stored field is `last_heartbeat_at`, not
`heartbeat_at`. Monotonic clocks schedule renewals, re-acquisition scans, and
retries, while UTC evaluates stored expiry. Only confirmed renewal extends local
validity. `processed_at` is never a liveness indicator. The 600-second bootstrap
lock has a separate purpose and lifetime.

## 3. Operation bounds and independent maintenance

The driver enforces a single unified **30-second** monotonic budget
(`LEASE_OPERATION_TIMEOUT`) across all internal lease-store coordination and
cleanup operations so that no internal step is time-unbounded (even against an
unresponsive custom `ChangeFeedLeaseStore`), while remaining generous enough for
transient Cosmos DB failovers and throttling. These budgets are internal driver
safeguards, not public configuration options or provider-client network timeouts.

| Operation | Monotonic budget and start |
| --- | --- |
| One acquisition or ownership-discovery attempt | 30 seconds from admission, including supporting reads, validation, provider calls, and retry waits. |
| One renewal or checkpoint | 30 seconds from admission, before waiting for mutation serialization. It includes preparation, provider calls, and retry waits. Eager and Deferred use the same bound. |
| Lease release | 30 seconds from admission to the release phase (after prior in-flight work settles), including serialization, provider calls, and retry waits. The shutdown specification defines when this phase may begin. |
| Initialization-claim cleanup | 30 seconds from cleanup admission after issued bootstrap work settles (`02-workload-initialization.md`). |
| Topology recovery stage | 30 seconds per stage (`06-topology-changes.md`). |

Each logical provider I/O permits **five retries after its initial call** (six
calls maximum), with waits of **100, 200, 400, 800, and 1,600 milliseconds**.
Only retriable reads or listings, and writes classified as both `Retriable`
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
release. The 30-second release budget is per lease release, not a total-stop deadline.

A required Deferred write for a newer frozen target is a separate operation,
not a budget reset of an older write. `07-deferred-persistence.md` explains when
that write is required. Bootstrap itself uses the caller-configured
`bootstrap_timeout` (default 120 seconds) in `02-workload-initialization.md`,
while claim cleanup uses this unified 30-second budget. The six-second source
timeout applies only to change feed I/O, as described in
`04-single-batch-eager-processing.md`.

An acquisition conflict, `NotFound`, or `Unknown` result grants no authority.
A matching owner name cannot change that outcome. A renewal conflict, `NotFound`,
`Unknown`, non-retriable failure, or retry exhaustion ends local use and must be
reported without extending validity.

A release conflict or uncertain result leaves local processing stopped and
remote cleanup unconfirmed. Only retriable, known-not-applied failures may be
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
optimistic concurrency token (the provider's opaque `version`, e.g., Cosmos DB
`_etag`) under the lease's async state lock (`OwnedLeaseState`), which is held
across the remote write so concurrent tasks cannot race on a stale token.
Release closes renewal admission and settles the current mutation before
proceeding.

Each `OwnedLease` tracks its synchronous lifecycle outside the async state lock
in a single lock-free state machine (`LeaseLifecycle`) so `Drop` guards,
shutdown coordination, and ready-queue checks stay non-blocking while remote
I/O is in flight and impossible flag combinations cannot be constructed:

| Lifecycle state | Meaning and allowed transitions |
| --- | --- |
| `Active` | Confirmed ownership; eligible for polling, heartbeats, and checkpoints. Transitions to `Suspended`, `Releasing`, or `Ended`. |
| `Suspended` | Polling and non-draining Deferred checkpoints paused while resolving a `410 Gone` topology event. Returns to `Active` on physical merge, or advances to `Splitting`, `Releasing`, or `Ended`. |
| `Splitting` | Confirmed multi-child split creating children from persisted parent progress; heartbeats continue until parent deletion while polling and Deferred parent checkpoints are frozen. Advances to `Deleted`, `Releasing`, or `Ended`. |
| `Releasing` | Graceful release requested; no new polls, heartbeats, or Eager checkpoints are admitted, while confirmed authority is retained until conditional release completes (`Ended`). |
| `Deleted` | Terminal state after confirmed split parent deletion; the renewal task exits `Ok(())` without issuing a release, and cannot be overwritten by `Ended`. |
| `Ended` | Terminal state after expiry, ownership loss, unconfirmed failure, abort, or release; cannot be revived. |

## 4. Verification

Covered by `azure_data_cosmos::change_feed::processor::tests::ownership` across both HashMap
and Cosmos providers with controlled clocks and provider barriers:

- Conditional acquisition, 10s monotonic heartbeat scheduling, exact 90s UTC
  expiry boundary, release preserving historical heartbeat and progress, and
  reacquisition.
- Six-call retry limit (`100/200/400/800/1600 ms` backoff), unified 30s
  operation and post-settlement release budgets, per-lease mutation
  serialization, and peer lease isolation on renewal failure.
- Lost-response (`Unknown`) handling ensuring no unconfirmed write grants
  authority or claims release, plus multi-interval periodic renewal observation.
