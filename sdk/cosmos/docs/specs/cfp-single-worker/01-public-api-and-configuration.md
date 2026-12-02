# Single-worker CFP - Public API and configuration

> **Spec status:** Draft
> **Revision:** 9
> **Implementation:** Reconciliation required
> **Last verified revision:** None
> **Evidence:** Related implementation session `32129303-be82-408f-9770-5ca8f2da909c`, `files/revised-full-tests.log`; its 2026-11-24 local results predate the revised CFP start-option contract and do not verify this revision.
> **Date:** 2026-11-19
> **Updated:** 2026-12-02
> **Author:** Not specified
> **Scope:** `azure_data_cosmos` public API and local configuration validation

## 1. Public API

An application configures a processor, supplies an asynchronous handler, and
builds a validated processor value. Construction does not contact the service,
start background tasks, or invoke the handler. Invalid configuration produces
the SDK's standard invalid-input error rather than a panic.

This increment establishes that public contract. It does not implement a running
processor, native or Go support, balancing, or topology recovery. Those behaviors
are developed separately. The API uses SDK-owned modes, items, diagnostics,
clients, and errors. The application supplies a handler rather than requesting
driver batches or manually acknowledging receipts.

The earlier [batch-processing proposal](https://github.com/Azure/azure-sdk-for-rust/pull/5589)
provides design context. Existing scaffolding does not resolve the open API
questions below.

| Proposed type | Contract |
| --- | --- |
| `ChangeFeedProcessorBuilder<T>` | The builder requires a source, lease-store selection, workload and worker names, a feed mode, and an async handler (`F: Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static`, `Fut: Future<Output = Result<()>> + Send + 'static`). Standard construction takes source and lease containers. The handler and its future are type-erased internally so `F` and `Fut` do not appear on the builder or processor types. |
| `ChangeFeedProcessor<T>` | The processor exposes `start().await`, `stop().await`, and `is_started()`. Its configuration, boxed handler, and lifecycle representation remain private. |
| `ChangeFeedProcessorContext` | The context exposes the lease token and read diagnostics without granting ownership or checkpoint authority. |
| `ChangeFeedCheckpointPolicy` | The policy is `Eager` or `Deferred { max_interval }`. The default is Deferred with a five-minute interval. |

## 2. Configuration

| Input | Default and validation |
| --- | --- |
| Source and storage | The processor retains the supplied clients. They may use different accounts or credentials. Permissions, lease partitioning, and TTL are checked at runtime. Custom providers are supplied during driver setup. |
| Names | Workload and worker names must not be blank. Workers in a workload must have distinct names, although local validation cannot establish global uniqueness. |
| Mode | The caller explicitly selects `LatestVersion` or `AllVersionsAndDeletes`. |
| Start | The default is `Now`. Only LatestVersion permits a timestamp. CFP exposes neither Beginning nor a customer-supplied continuation. |
| Checkpoint policy | An explicit Deferred interval must be positive and representable. It is a persistence threshold based on stored `processed_at`, not a timer deadline or maximum durability lag. |
| Item count | The default hint is 100. The API reuses `MaxItemCountHint`, including `ServerDecides`. This is not a hard payload or memory limit. |
| Idle read delay | The default is five seconds. Zero disables the delay, and unrepresentable durations are rejected. |
| Bootstrap timeout | The default is 120 seconds. The value must be positive and representable. |
| Restart lease verification | The default is false. Exposing this setting does not imply that runtime verification is implemented. |
| Handler | A handler is required and accepts any `Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static` returning `Fut: Future<Output = Result<()>> + Send + 'static` (supporting both capturing closures and `async fn` items), with `T: DeserializeOwned + Send + 'static`. |

When both initial-position setters are called, the last call wins. Once saved
progress exists, its continuation takes precedence over either initial setting.
A valid lease without a continuation uses the configured start again. A new
`Now` position can exclude earlier changes, whereas a timestamp retains its
configured value. Invalid continuations and missing or damaged required state
produce errors rather than silently falling back to `Now`. These rules concern
CFP, not the separate pull API.

The lease-store specification, `01a-lease-store-abstraction.md`, defines backend
selection. `05-shutdown-and-restart.md` explains how saved state is used on restart.
`07-deferred-persistence.md` defines the persistence threshold, final flush, and
split replay exception. The builder exposes these policies without executing
them. Neither checkpoint policy makes application effects atomic with storage.

## 3. Lifecycle

`build()` implements local validation in this increment. Once runtime support
exists, `start()` will initialize or resume the workload and launch coordination.
A successful start will not promise that a lease has been acquired or that the
first batch has arrived.

`stop()` will wait for outstanding work and required cleanup. Eager may abandon
an unissued checkpoint. Deferred must flush accepted ordinary progress, subject
to its committed-split replay exception. Neither policy permits saving
unprocessed changes or introduces an implicit callback timeout.

Until those runtime behaviors exist, `start()` and `stop()` must return explicit
unsupported-operation errors, and `is_started()` must remain false. Unsupported
behavior must not be represented by `todo!()`, panics, successful no-ops,
permanently pending futures, or speculative driver stubs. The public documentation
and release notes must state the limitation.

`is_started()` describes local lifecycle state, not service health or ownership.
Dropping the processor releases ordinary local resources but cannot promise
confirmed asynchronous cleanup. The API-only increment must not invent background
tasks or cancellation machinery to simulate that cleanup.

## 4. Decisions required before API approval

Two decisions remain before the affected public APIs can be finalized (the
earlier handler-capture decision is resolved above: builders accept
`F: Fn(...) -> Fut + Send + Sync + 'static` and type-erase the handler and its
future internally so `ChangeFeedProcessor<T>` carries no `Fut` generic):

- The context's diagnostics accessor also remains undecided. Its contract must
  specify borrowed or owned access and explain whether diagnostics can survive
  callback return. Do not promise retention or fabricate diagnostics to satisfy
  tests before that lifetime contract is agreed.
- Decide whether minimum and maximum lease-count options belong in this
  single-worker API. If retained, they need defined defaults, validation, and
  observable behavior. Existing scaffolding must remain unchanged until that
  decision is made.

These are design decisions, not implementation choices delegated to an agent.
The spec remains Draft. Record each accepted decision in the contract and its
acceptance cases, and update the revision before finalizing the affected surface.
Independent local validation may proceed when explicitly authorized.

## 5. Acceptance

The acceptance checks cover these observable outcomes:

- Valid construction with either backend performs no I/O, launches no tasks,
  and invokes no handler. Both capturing closures and `async fn` items construct
  a `ChangeFeedProcessor<T>` with no `Fut` generic parameter.
- Invalid names, incompatible modes and starts, and invalid timing fail locally
  without overflow or panic. Zero idle delay remains valid.
- Both orders of the Now and timestamp setters demonstrate last-call precedence.
- Unavailable runtime operations return explicit unsupported errors, and the
  started state remains false.
- API review confirms that only Now and timestamp starts are exposed and that
  SDK callers need no driver storage types.

Follow the validation guidance in `index.md`. These checks prove local contracts,
not service behavior, and do not resolve the open API decisions.
