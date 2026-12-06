# Single-worker CFP - Public API and configuration

> **Status:** Implemented (behind `unstable_change_feed_processor`)
> **Owners:** Cosmos DB Rust SDK team
> **Target crates:** `azure_data_cosmos`
> **Updated:** 2026-12-06

## 1. Public API

An application configures a processor, supplies an asynchronous handler, and
builds a validated processor value. Construction does not contact the service,
start background tasks, or invoke the handler. Invalid configuration produces
the SDK's standard invalid-input error (`400 BadRequest`) rather than a panic.

The API uses SDK-owned modes, items, diagnostics, clients, and errors. The
application supplies a handler rather than requesting driver batches or manually
acknowledging receipts. The earlier
[batch-processing proposal](https://github.com/Azure/azure-sdk-for-rust/pull/5589)
provides design context.

| Public type | Contract |
| --- | --- |
| `ChangeFeedProcessorBuilder<T>` | Single `new(...)` constructor taking `mode: ChangeFeedMode`, `monitored_container: ContainerClient`, `lease_store: LeaseStoreOptions`, `workload_name`, `worker_name`, and an async handler (`F: Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static`, `Fut: Future<Output = Result<()>> + Send + 'static`). Both `F` and `Fut` are type-erased internally so neither appears on the builder or processor types. |
| `ChangeFeedProcessor<T>` | Exposes `start().await`, `stop().await`, `is_started()`, `diagnostics()`, and `Drop`. Configuration, boxed handler, and lifecycle state remain private. |
| `ChangeFeedProcessorContext` | Owned, `Clone` callback context exposing `lease_token(&self) -> &str` and `diagnostics(&self) -> &DiagnosticsContext` (backed by `Arc<DiagnosticsContext>`, so callers may retain diagnostics past callback return by cloning or moving the context). Grants no ownership or checkpoint authority. |
| `ChangeFeedCheckpointPolicy` | `#[non_exhaustive]` enum: `Eager` or `Deferred { max_interval }`. Defaults to `Deferred` with a five-minute interval (`ChangeFeedCheckpointPolicy::deferred()`). |
| `LeaseStoreOptions` | `#[non_exhaustive]`, `Clone`, `SafeDebug` enum: `CosmosDb { lease_container }` or `DriverConfigured`. |
| `ChangeFeedEstimator` | Stateless read-only lag estimator constructed with `new(change_feed_mode, monitored_container, lease_store, workload_name)`. Exposes `current_state().await -> Result<Vec<ChangeFeedProcessorState>>` and `estimated_lag().await -> Result<u64>` without mutating leases or claiming ownership. |
| `ChangeFeedProcessorState` | Per-lease lag snapshot returned by `ChangeFeedEstimator::current_state()` exposing `lease_token(&self) -> &str`, `owner(&self) -> Option<&str>`, and `estimated_lag(&self) -> u64`. |

## 2. Configuration

| Input | Default and validation |
| --- | --- |
| Source and storage | The processor retains the supplied clients. They may use different accounts or credentials. Permissions, lease partitioning, and TTL are checked at runtime. Custom providers are supplied during driver setup. |
| Names | Workload and worker names must not be blank. Workers in a workload must have distinct names, although local validation cannot establish global uniqueness. |
| Mode | The caller explicitly selects `LatestVersion` or `AllVersionsAndDeletes`. |
| Start | The default is `Now`. Only LatestVersion permits `Beginning` or a timestamp. CFP does not expose a customer-supplied continuation. |
| Checkpoint policy | An explicit Deferred interval must be positive and representable. It is a persistence threshold based on stored `processed_at`, not a timer deadline or maximum durability lag. |
| Item count | The default hint is 100. The API reuses `MaxItemCountHint`, including `ServerDecides`. This is not a hard payload or memory limit. |
| Idle read delay | The default is five seconds. Zero disables the delay, and unrepresentable durations are rejected. |
| Bootstrap timeout | The default is 120 seconds. The value must be positive and representable. |
| Restart lease verification | The default is false. Exposing this setting does not imply that runtime verification is implemented. |
| Handler | A handler is required and accepts any `Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static` returning `Fut: Future<Output = Result<()>> + Send + 'static` (supporting both capturing closures and `async fn` items), with `T: DeserializeOwned + Send + 'static`. |

When multiple initial-position setters are called, the last call wins. Once saved
progress exists, its continuation takes precedence over any initial setting.
A valid lease without a continuation uses the configured start again. A new
`Now` position can exclude earlier changes, whereas `Beginning` and a timestamp
retain their configured starting point. Invalid continuations and missing or
damaged required state produce errors rather than silently falling back to `Now`.
These rules concern CFP, not the separate pull API.

The lease-store specification, `01a-lease-store-abstraction.md`, defines backend
selection. `05-shutdown-and-restart.md` explains how saved state is used on restart.
`07-deferred-persistence.md` defines the persistence threshold, final flush, and
split replay exception. The builder exposes these policies without executing
them. Neither checkpoint policy makes application effects atomic with storage.

## 3. Lifecycle

`build()` performs local validation with no I/O or spawned tasks.

`start()` validates lease storage, initializes or resumes the workload, launches
ownership maintenance, and starts the single-worker processing loop. Calling
`start()` while already running is a no-op; overlapping start/stop transitions
return `500 InternalServerError`. Dropping `start().await` mid-startup requests
cancellation while background cleanup settles. A successful `start()` does not
promise that a lease has been acquired or that the first batch has arrived.

`stop()` closes admission, cancels pending reads and callbacks, flushes
accepted ordinary Deferred progress (subject to the split replay boundary),
settles topology recovery, and releases leases. Calling `stop()` before `start()`
is a no-op; concurrent and repeated `stop()` calls observe the same outcome.

`is_started()` reports local lifecycle state, not service health or lease
validity. `diagnostics()` returns a reader for the current or most recently
stopped run (`None` before the first start). Dropping the processor requests
cancellation but cannot promise confirmed asynchronous cleanup.

## 4. Verification

Covered by `azure_data_cosmos::change_feed::processor::tests::builder`,
`azure_data_cosmos::change_feed::processor::tests::processing::capturing_closure_handler_receives_typed_batches_without_globals`,
`azure_data_cosmos_driver::change_feed::processor::tests::estimator`,
`tests/change_feed_lease_store.rs`, and `tests/change_feed_processor_e2e.rs`:

- Valid construction with either `LeaseStoreOptions` variant performs no I/O,
  launches no tasks, and invokes no handler; both capturing closures and
  `async fn` items produce `ChangeFeedProcessor<T>` with no `Fut` parameter.
- Blank names, incompatible `AllVersionsAndDeletes` + `Beginning`/timestamp starts, and
  zero/unrepresentable durations fail locally with `400 BadRequest`; zero idle
  delay is valid.
- Calling `with_start_from_beginning`, `with_start_from_now`, and `with_start_time` in any order follows
  last-call precedence.
- `ChangeFeedEstimator` reports per-lease `ChangeFeedProcessorState` and aggregate
  `estimated_lag()` across `LatestVersion` and `AllVersionsAndDeletes` without
  mutating leases.
- Public API review (`azure_data_cosmos/api.md`) confirms `Beginning`, `Now`, and
  timestamp starts are exposed (`Beginning` and timestamp for `LatestVersion` only),
  `min_scale_count`/`max_scale_count` are deferred to multi-worker balancing, and
  SDK callers need no driver storage types.
