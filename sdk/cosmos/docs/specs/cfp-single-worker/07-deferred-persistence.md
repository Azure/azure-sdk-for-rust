# Single-worker CFP - Deferred persistence

> **Status:** Implemented (behind `unstable_change_feed_processor`)
> **Owners:** Cosmos DB Rust SDK team
> **Target crates:** `azure_data_cosmos_driver` (`change_feed::ownership::persistence`), `azure_data_cosmos`
> **Updated:** 2026-12-03

## 1. What Deferred acknowledgment means

Deferred persistence allows the driver to accept successfully processed progress
in memory before writing it to the lease store. It coalesces checkpoint writes,
not acquisition, heartbeat, release, initialization, or topology-coordination
writes. It applies to both feed modes and preserves the ownership and typed
processing rules used by Eager. The configured interval defaults to five minutes
and must be positive and representable.

Acknowledgment is not a durability guarantee under this policy. A nonempty batch
can be acknowledged only after the entire callback succeeds. When an empty page
advances the continuation, it also updates `processed_at` with UTC time; an
unchanged empty continuation advances neither field. Failed batches advance
neither and cannot be skipped. Application effects remain separate from
checkpoint storage.

Each acquisition distinguishes three forms of progress. Acknowledged progress
is the latest safe continuation and successful callback-completion time accepted
in memory. Durable progress is the continuation and `processed_at` last confirmed
in storage. An in-flight checkpoint holds an immutable snapshot of the
acknowledged progress it is writing.

Once a batch is accepted, its payload and processing turn are released, and
the next read uses acknowledged progress. The driver does not retain a queue
of completed payloads or introduce parallel callbacks. Local sequence labels may
distinguish snapshots, but opaque continuation strings and provider versions
cannot be ordered.

Pending progress remains separate from the confirmed lease document. Heartbeats
and other ordinary mutations must neither persist pending progress accidentally
nor overwrite a confirmed checkpoint.

## 2. When progress is persisted

After each safely handled page, including an empty page, the checkpoint step
decides whether to write. It applies these conditions in order:

1. If no safe progress has changed, it performs no write, even when the interval
   has elapsed.
2. If ordinary shutdown requires a final flush, it writes the frozen safe target
   without waiting for the interval.
3. If the confirmed persisted `processed_at` is null, it writes the safe snapshot
   immediately.
4. Otherwise, it writes when the elapsed UTC time since persisted `processed_at`
   is at least `max_interval`. Negative elapsed time is treated as zero.
5. If none of these conditions requires persistence, acknowledged progress
   remains pending in memory.

The comparison uses persisted callback-completion time, not pending progress
or write-completion time. The driver keeps no separate last-checkpoint timestamp
and introduces no dedicated timer, task, or heartbeat-triggered flush.
`max_interval` is a threshold, not a strict deadline or maximum durability lag.
Without checkpoint-step execution there is no timer guarantee. Normal empty polls
offer opportunities.

An empty page whose continuation did not change preserves latest safe processing
time, potentially including earlier acknowledged nonempty work, while still
giving pending dirty progress an opportunity to persist once `max_interval` has
elapsed. An empty page whose continuation changed updates `processed_at` with
UTC time. Unchanged progress never needs a write. Negative UTC elapsed clamps to
zero. Clock movement affects the decision, while operation and retry budgets
remain monotonic. Gate skips are not failures or durable completion.

## 3. Acknowledgments during persistence

The driver uses the conditional replacement described in
`04-single-batch-eager-processing.md`. It writes the continuation and processing
timestamp together using the latest confirmed document and version, while
preserving owner, heartbeat, and scope.

Lease mutations remain serialized, but acknowledgment bookkeeping must not hold
its lock across storage I/O. Safe acknowledgments may advance while a checkpoint
snapshot is being written.

For example, suppose a checkpoint write starts and the processor acknowledges
newer progress before its response arrives. The in-flight write still contains
the older snapshot, and no overlapping lease write is admitted. When that write
succeeds, only the captured progress becomes durable. The newer acknowledged
progress must remain pending rather than being cleared or reported as persisted.
The driver distinguishes these snapshots by processing order, not by comparing
continuation-token strings.

The conditional-write outcomes are defined in `04-single-batch-eager-processing.md`.
Exact deadlines, retry limits, and backoff are defined in
`03-single-lease-ownership.md`. Deferred changes what acknowledgment means, not
the rules for confirming writes or maintaining authority. Preserve the selected
snapshot, version, and timestamp across
retries. Do not rerun callbacks or create a fresh retry budget by checking the
interval again. Restart reads actual stored state rather than transferring an
unconfirmed candidate as authority.

## 4. Flushing on ordinary shutdown

The shared shutdown behavior is defined in `05-shutdown-and-restart.md`.
Deferred adds a required final flush for ordinary processing acquisitions.
The split exception is described in the next section.

When stop is accepted, normal reads, callbacks, processing turns, and acquisition
admission close. Acknowledgment is ordered against that closure. Progress accepted
before it becomes part of the frozen safe target, while a later acknowledgment
is rejected. Incomplete, failed, and not-yet-acknowledged callbacks add no progress.

Shutdown first settles any older checkpoint. If the frozen target is still not
durable and authority remains valid, it writes the remaining progress regardless
of interval or clock movement. In the example above, confirming the older
checkpoint alone does not persist the newer accepted target.

The acquisition and necessary renewal remain alive while draining, with renewal
serialized against checkpoint writes. The driver must not mark the acquisition
as releasing before the flush settles or use renewal to revive expired authority.
Once the target is durable, or if there was no unsaved target, it stops renewal,
settles any remaining ownership mutation, and conditionally releases the latest
confirmed state.

No pending target means normal release without an extra write. Independent leases
drain concurrently. Use the checkpoint budget from `03-single-lease-ownership.md`
starting at admission of each write, including serialization. The in-flight
checkpoint keeps its original deadline. A required write for newer accepted
progress receives its own operation budget only after the older write settles.
It cannot serve as a retry of an exhausted operation. Release receives its separate budget when admitted
after the drain and maintenance have settled. These are phase bounds rather
than a total-stop deadline, and cancellation resets none of them.

Successful stop requires confirmation of every required target and release.
A terminal or exhausted flush failure remains an error even if still-valid
ownership can be released safely. Other safe cleanup continues. An unknown write
invalidates authority and
forbids a guessed-version release. Failed or uncertain persistence may cause replay
but must not be reported as success.
Processor-owned drain survives a dropped caller wait. Repeated and concurrent
stop calls share its completion. Drop requests cancellation but does not issue destructor I/O
or guarantee async persistence.

## 5. Progress inherited during a split

Deferred uses the 3-step split protocol in `06-topology-changes.md` without adding
a checkpoint stage. Parent polling pauses and any already-issued checkpoint
settles before the driver snapshots the confirmed persisted continuation and
`processed_at`.

Children receive scoped continuations and the matching persisted timestamp,
including null, as part of their existing create operation. The driver does not
flush additional parent progress for the split or write a later checkpoint to
stamp that progress onto children. No target fields or separate journal/fence
records are introduced.

Suppose the parent has persisted a checkpoint and then acknowledged additional
progress only in memory. Children inherit the persisted checkpoint, so the newer
acknowledged changes may replay. The driver cannot pair the persisted continuation
with a newer processing timestamp. Once child creation begins, the parent's
unsaved pending memory is abandoned for replay rather than flushed.

Fresh child acquisitions follow ordinary Deferred persistence. Existing progressed
children must not be rewound. If no saved continuation exists, the normal
initial-position and restart rules still apply. A fresh Now position does not
guarantee replay of earlier changes.

If cancellation fires before child creation starts, stop prevents child creation
and the still-valid parent performs its ordinary final flush. Once child creation
has started, stop does not flush superseded unsaved parent progress, while still
safely releasing the parent lease if it has not yet been deleted.

Successful stop does not promise persistence of superseded parent acknowledgments.
Unknown operations and failed cleanup remain errors. Normally acquired children's new
acknowledgments retain their own ordinary stop-flush guarantee.

## 6. Verification

Covered by `feed::change_feed_processor_tests::deferred` (including `faults`)
and `feed::change_feed_processor_tests::topology::deferred` across both feed
modes and both providers:

- Null baseline immediate persistence, elapsed UTC gate based on confirmed
  persisted `processed_at`, empty-page advancement when continuation changes,
  and coalescing newer acknowledgments while an older checkpoint is in flight
  without retaining completed payloads.
- Ordinary stop flushing only accepted progress while retaining ownership
  maintenance during drain, retrying only `NotApplied` writes, and never
  releasing uncertain authority.
- Splits settling already-issued checkpoints before child creation and
  inheriting only persisted progress without flushing newer unsaved parent
  acknowledgments.

Add known-not-applied failures, retry exhaustion, applied writes with lost
responses, and ownership loss to the existing fixtures. Attempts must remain
bounded, stop must not report false success or use a stale release, and other
leases must still receive safe cleanup.

Combine a held checkpoint write with newer accepted progress during stop and
require that newer progress to become durable. An acknowledgment racing cancellation is either accepted and covered by the
flush or rejected. Dropped and concurrent stop waits must not duplicate writes.
Controlled time must show that the held write retains its deadline, a required
write for newer progress receives only its own operation budget, and release timing begins after drain and
maintenance settlement. Failure cannot repeatedly reset a budget.

Cancel before, during, and after parent linking. Require the ordinary flush before
an unissued link, the persisted-progress rule after a confirmed link, and proper
fencing or errors for unknown outcomes. An issued parent checkpoint must settle
before snapshotting. Reuse partial, nested, and progressed-child recovery cases.

Finally, exercise the real interval decision with controlled UTC. A null baseline
is immediately eligible. A time just before the interval is not eligible, while
the exact boundary is. Backward UTC must not underflow and cannot suppress a
required shutdown flush. Empty pages with changed continuations follow the same
rule without inventing timestamps, and unchanged progress never causes a write.
Keep Eager regression tests and follow the reporting and resource-authorization
guidance in `index.md`.
