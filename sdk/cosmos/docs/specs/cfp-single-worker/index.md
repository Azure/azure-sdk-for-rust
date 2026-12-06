# Single-worker CFP implementation specs

> **Status:** Implemented (behind `unstable_change_feed_processor`)
> **Owners:** Cosmos DB Rust SDK team
> **Target crates:** `azure_data_cosmos`, `azure_data_cosmos_driver`, `azure_data_cosmos_driver_native`
> **Updated:** 2026-12-06

These specifications describe the single-worker Cosmos DB Change Feed Processor
(CFP) where one worker processes all leases for a workload (including crash
recovery via expired-lease takeover), along with lag estimation via
`ChangeFeedEstimator`. Cross-worker balancing, active lease stealing, and
native/Go processor bindings remain deferred to later iterations.

## Architecture overview

```text
Application (async Fn closure / async fn)
  │  ChangeFeedProcessorBuilder<T> -> ChangeFeedProcessor<T>
  │  ChangeFeedEstimator -> Vec<ChangeFeedProcessorState> / u64
  ▼
azure_data_cosmos::feed  (src/change_feed/processor/)
  │  typed Vec<ChangeFeedItem<T>> deserialization, panic-safe callback dispatch,
  │  lifecycle state (Starting / Running / Stopping / Stopped), lag estimation
  ▼
azure_data_cosmos_driver::change_feed::processor
  │  ChangeFeedProcessor: configure() -> start() -> next_batch() / acknowledge() -> stop()
  │  ChangeFeedEstimator: new() -> current_state() / estimated_lag()
  ├── lease_store        (ChangeFeedLeaseStore trait, CosmosLeaseStore, record schemas & validation)
  ├── bootstrap          (workload identity, .lock claim, lease coverage, .info marker)
  ├── ownership          (conditional acquire, expired takeover, 10s heartbeat, 90s expiry, release)
  ├── checkpoint         (Eager & Deferred checkpoint persistence, coalesced progress, shutdown flush)
  ├── processor_topology (410/1002 & 410/1007 3-step splits scoped to parent FeedRange; merges)
  ├── cancellation       (cooperative run cancellation & ordered mutation admission)
  ├── diagnostics        (per-phase latest failure snapshot + typed DiagnosticEvent tracing)
  └── errors             (centralized CFP CosmosError builders)
  ▼
ChangeFeedLeaseStore  (CosmosLeaseStore or custom driver-configured provider)
```

## Coordination records and timeouts

All coordination records share one namespace
(`workload_name_account_id_feed_database_rid_feed_container_rid`) and one
tagged JSON schema with `record_type`:

| `record_type` | Document ID | Purpose |
| --- | --- | --- |
| `info` | `.info` | Certifies completed bootstrap coverage for the workload and feed mode. |
| `initialization_claim` | `.lock` | Short-lived bootstrap lock (`600s` TTL) preventing concurrent initializers. |
| `lease` | `<min>-<max>` | Active logical EPK range lease storing owner, heartbeat, continuation, and `processed_at`. |

| Timeout / interval | Value | Scope |
| --- | --- | --- |
| `bootstrap_timeout` | `120s` (default, configurable) | End-to-end bootstrap (validation, claim wait, discovery, creates, `.info`). |
| `CLAIM_DURATION` | `600s` | UTC expiry of `.lock` during bootstrap. |
| `HEARTBEAT_INTERVAL` | `10s` | Monotonic per-lease renewal interval. |
| `ACQUIRE_INTERVAL` | `10s` | Max monotonic re-scan interval while unacquired owned leases remain (capped by earliest known expiry). |
| `EXPIRATION` | `90s` | UTC ownership validity window (`last_heartbeat_at + 90s`). |
| `LEASE_OPERATION_TIMEOUT` | `30s` | Unified monotonic bound for all internal lease-store operations & cleanup (acquire, renew, checkpoint, release, `.lock` cleanup, topology stages). |
| `SOURCE_IO_TIMEOUT` | `6s` | Monotonic per-attempt bound for source change feed I/O. |
| `feed_poll_delay` | `5s` (default, configurable) | Per-lease idle delay after empty (`304`/empty `200`) or failed turns. |
| Deferred `max_interval` | `300s` (default, configurable) | UTC elapsed threshold since persisted `processed_at` for Deferred checkpoints. |

## Specification index

1. [`01-public-api-and-configuration.md`](./01-public-api-and-configuration.md) — SDK builder, processor lifecycle, estimator, context, and local validation.
2. [`01a-lease-store-abstraction.md`](./01a-lease-store-abstraction.md) — Driver-owned `ChangeFeedLeaseStore` trait and error classification.
3. [`02-workload-initialization.md`](./02-workload-initialization.md) — Workload identity, bootstrap locking, coverage matching, and coordination schema.
4. [`03-single-lease-ownership.md`](./03-single-lease-ownership.md) — Acquisition, heartbeats, release, unified 30s operation bounds, and retries.
5. [`04-single-batch-eager-processing.md`](./04-single-batch-eager-processing.md) — Round-robin polling, `304`/`200` handling, typed callbacks, and Eager checkpoints.
6. [`05-shutdown-and-restart.md`](./05-shutdown-and-restart.md) — Cancellation admission, cleanup ordering, lifecycle transitions, and restart.
7. [`06-topology-changes.md`](./06-topology-changes.md) — Partition splits (create children then delete parent) and physical merges.
8. [`07-deferred-persistence.md`](./07-deferred-persistence.md) — Persisted-`processed_at` checkpoint gate, coalesced progress, and shutdown flush.
9. [`08-health-and-persistent-failures.md`](./08-health-and-persistent-failures.md) — Per-phase latest failure snapshots (SDK + C ABI) and structured logs.

## Contract authority

Each topic has one authoritative definition below. Specifications define
observable contracts, schemas, ordering, and bounds; internal module layout and
helper types remain implementation choices.

| Rule | Authoritative definition |
| --- | --- |
| Public configuration, defaults, estimator, and context contract | `01-public-api-and-configuration.md` |
| Provider interface, conditional outcomes, and version guarantees | `01a-lease-store-abstraction.md`, sections 2-3 |
| Bootstrap, identity, record tags, and initial coverage | `02-workload-initialization.md`, sections 1-5 |
| Acquisition authority, unified 30s lease-operation bounds, retries, release | `03-single-lease-ownership.md`, sections 2-3 |
| Source reads and retries, `304`/`200` handling, typed dispatch, Eager checkpoints | `04-single-batch-eager-processing.md`, sections 2-4 |
| Cancellation admission, stop settlement, cleanup ordering, restart | `05-shutdown-and-restart.md`, sections 1-9 |
| 3-step split protocol, physical merges, stage deadlines | `06-topology-changes.md`, sections 1-6 |
| Deferred gate, progress snapshots, final flush, split replay boundary | `07-deferred-persistence.md`, sections 1-5 |
| Failure snapshots, customer dimensions, C ABI boundary, logging | `08-health-and-persistent-failures.md` |

## Verification

See `sdk/cosmos/azure_data_cosmos/dev/dev.md` for local, emulator, and live test
commands. Key suites:

- Driver unit tests: `cargo test --locked --all-features -p azure_data_cosmos_driver --lib -- change_feed`
- SDK builder & white-box CFP scenarios: `cargo test --locked --all-features -p azure_data_cosmos --lib -- change_feed::processor::tests`
- SDK public-API E2E suite (processor + estimator, emulator or live): `cargo test --locked --all-features -p azure_data_cosmos --test change_feed_processor_e2e`
- Custom lease-store integration tests: `cargo test --locked --all-features -p azure_data_cosmos --test change_feed_lease_store`
- Live split verification (requires explicit live authorization): `sdk/cosmos/azure_data_cosmos/tests/split_tests/cosmos_change_feed_processor_split.rs`
