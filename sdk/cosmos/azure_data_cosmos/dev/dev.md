### Running Live Tests for Azure Data Cosmos

1. Create an account (and optionally a database). When using the emulator, the test framework automatically creates a default database (`emulator-test-db`) if one does not already exist. For cloud accounts you can create a database using:
   - [Azure Portal](https://portal.azure.com)
   - [Azure CLI](https://learn.microsoft.com/cli/azure)
   - [Azure ARM](https://learn.microsoft.com/azure/cosmos-db/quick-create-template)
1. Optionally set the `DATABASE_NAME` environment variable to the name of the database to use. If not set, it defaults to `emulator-test-db`.
1. Set the `RUSTFLAGS` environment variable to `"--cfg=test_category=\"emulator\" --cfg=test_category=\"multi_write\""`. Without this, the tests will still compile but will be **ignored at runtime**.
1. Set the `RUST_TEST_THREADS` environment variable to `1` to ensure tests run serially.
1. Set the `AZURE_COSMOS_CONNECTION_STRING` environment variable to your Cosmos DB connection string.
1. Set the `ACCOUNT_HOST` environment variable to your Cosmos DB account host.
1. Run the tests using the following command using the specific `nightly` toolchain from [eng/scripts/Language-Settings.ps1](https://github.com/Azure/azure-sdk-for-rust/blob/main/eng/scripts/Language-Settings.ps1) e.g., `nightly-2026-04-14`:

   ```bash
   cargo +nightly-2026-04-14 test --lib --bins --tests --examples --package azure_data_cosmos --all-features --no-fail-fast -- --format json -Z unstable-options --nocapture
   ```

### Change feed workload initialization

The shared initialization scenarios use a HashMap and a Strong, single-write,
two-region in-process Cosmos emulator by default. To run the Cosmos-provider
side against a real account:

1. Securely set `AZURE_COSMOS_CONNECTION_STRING` for an authorized test account.
2. Create a uniquely named `cfp-init-live-*` database with `source` and `leases`
   containers partitioned by `/id`. Set the lease container's default TTL to `-1`.
   Set `DATABASE_NAME` to this test-owned database.
3. Run only the initialization scenarios:

   ```powershell
   $env:AZURE_COSMOS_CFP_LIVE = '1'
   cargo test -p azure_data_cosmos --all-features --lib feed::initialization_tests -- --nocapture --test-threads=1
   ```

Custom providers implement `azure_data_cosmos_driver::change_feed::ChangeFeedLeaseStore`
and its synchronous `classify_error` hook. Configure the instance with
`DriverOptionsBuilder::with_change_feed_lease_store`, wrap that same driver with
`CosmosClient::from`, and select `LeaseStoreOptions::DriverConfigured` in the
processor builder. Without a configured provider, `build()` fails locally.
Cosmos-container selection uses the driver's built-in provider; there is no
SDK-owned storage trait, translating adapter, registry, or fallback.

The tests retain the same scripted topology, controlled clock, conditional-write
races, and fault barriers. Only provider setup changes. Each scenario uses a
unique namespace. The provider inherits configured routing and consistency without
region pinning. The in-process observer verifies reads use the preferred West US
region and writes use the account's East US write region.
The output reports the account's actual consistency, write mode, and regions.
Successful driver-provider requests no longer pass through SDK diagnostics
handlers; live per-request routing observation needs a driver transport hook.

The Cosmos provider uses the supplied storage client's behavior for consistency,
regional routing, and account write mode. It adds no Strong/LatestCommitted
prerequisite, region pin, or account rejection based on those settings.
Create-only operations and ETag conditions preserve backend outcomes, and
operational failures retain their classification and diagnostic sources.
An applied write is not a guarantee of immediate visibility to another client;
a missing read or listing does not prove that a write cannot exist or later
complete. Initialization still fails when required records cannot be validated,
within the original deadline, without switching providers or overwriting progress.
The local configuration tests cover supplied Session/Strong/Eventual settings,
single/multi-write modes, explicit read strategies and region exclusions, plus
runtime setting changes. They compare provider requests with ordinary requests
on the same supplied client; they do not prove all real-service configurations.

New records use a required `record_type` discriminator and null `owner`,
`last_heartbeat_at`, `processed_at`, and `continuation_token` fields. Existing numeric
and `schema_version` formats are rejected without migration. Initial leases also
require nullable `created_by_handoff_id` and `pending_handoff_id` references.
CFP exposes Now/timestamp starts only;
saved continuations remain internal resume state. Revision-five parent-detection
tests reject persisted overlaps and exercise boundary matching without ancestry
hints. Metadata-only driver tests count the real forward-only matching comparisons
at multiple sizes, requiring at most `P + L` comparisons after sorting.

The tests delete their coordination records. The caller must delete only the
temporary database they created, including after a failed run, and clear
`AZURE_COSMOS_CFP_LIVE` afterward. No throughput change, account failover, or
physical partition split is performed by these tests. The split-recovery input
is scripted; this is real-provider storage validation, not a live split test.

#### Initialization scale and transport faults

The shared suite also runs a transport fault matrix for finite and persistent
429s, connection failures, and 503s, plus a response lost after a service-side
commit. Rules use the existing SDK fault injector below the retry pipeline.
They target lease creates, not claim creation or unrelated application requests.
Persistent errors must fail without publishing completion; retrying with a fresh
provider must preserve any confirmed or ambiguously committed leases.

Initialization counts provider calls separately from lower-level network retries.
Retryable reads/listings and writes classified `NotApplied` allow three retries
after the initial call, with 100/200/400 ms backoff within the original deadline.
Conditional versions and create slots are retained. Unknown claim acquisition or
release fails without automatic mutation retry. Unknown lease/completion creates
read and validate persisted state; absence or unreadable state is not success.

The explicitly ignored scale test requires the live setup above and a separately
approved throughput budget. Use a temporary 10,000 RU/s shared database for the
100,000-lease run:

```powershell
cargo test -p azure_data_cosmos --all-features --lib live_100000_lease_initialization_timing -- --ignored --nocapture --test-threads=1
```

It measures three fresh 100,000-lease workloads using real clocks and the
driver's bounded parallel-create scheduling (currently 16 slots). The attempt budget is
15 minutes, but the fixed 600-second claim is not extended. Each successful
round verifies the exact durable lease inventory and reports full bootstrap
time, the confirmed-create window/rate, verification time, and completed-workload
reuse time. Later rounds reuse the client connection pools but start with new
namespaces. A smaller ignored `live_1000_lease_initialization_pilot` test can
check readiness first.

Historical results using pinned Session-account routing do not validate the current
provider or format. These are developer-machine test measurements, not service performance
guarantees. They use the active Cargo test profile and scripted source topology.
Scale documents remain until the caller deletes the dedicated temporary
database, including after failure; the test does not delete unrelated workloads.

#### Ownership-only lifecycle

The unstable processor's `start()` initializes workload storage, conditionally
acquires unowned leases, and starts their independent renewals. With the default
Deferred policy, this remains ownership-only. Selecting Eager also starts typed
batch processing and conditional durable checkpoints. `stop()` settles
in-flight ownership mutations before conditionally clearing owners; `is_started()`
reports the local lifecycle, not service health. The independent ownership tests
do not poll changes or invoke handlers. No takeover or balancing runs.

Each acquisition serializes its mutations through its own state. Renewals default
to 10 seconds and expire strictly after 90 seconds from the confirmed UTC heartbeat.
Monotonic timers drive scheduling and retry waits. Ownership operations allow six
provider calls at most, with 100/200/400/800/1600 ms retry delays; only retryable
reads/listings and retryable known-not-applied writes qualify. Internal operation
and release-cleanup budgets are 30 and 5 seconds, also bounded by confirmed
ownership validity. Unknown outcomes end local use without adopting a read-back
version or clearing a replacement owner.

Ownership tests reuse the shared HashMap/emulator/authorized-account fixture:

```powershell
cargo test -p azure_data_cosmos --all-features --lib feed::initialization_tests::ownership -- --nocapture --test-threads=1
```

Periodic observations run the real driver scheduler and report persisted
heartbeats and opaque versions over several renewal periods, including a held
lease while other leases keep renewing. Provider barriers and in-flight counters
separately verify concurrency and serialization. Lease fields require
`last_heartbeat_at`; legacy `heartbeat_at` and mixed-field records fail without
migration. An unowned lease may retain a historical heartbeat. Acquisition,
renewal, and release preserve continuation, processing time, and range boundaries.
Stop and await the runtime before deleting test-owned records or databases.

#### Eager batch processing

Select `ChangeFeedCheckpointPolicy::Eager` explicitly; the Deferred default is
unchanged and deferred persistence is not implemented. The SDK requests one page
at a time through the driver, deserializes complete `ChangeFeedItem<T>` envelopes,
and awaits the callback before acknowledgment. AVAD metadata and previous images
are retained as supplied by the source. Empty pages checkpoint continuation only.

The driver rotates eligible acquisitions, retaining at most one read/batch per
lease. Failed polls, callback errors/panics, abandoned batches, and confirmed
not-applied checkpoint failures preserve safe ownership and retry from durable
progress on later turns. Unknown checkpoint outcomes and ownership loss end the
acquisition. Heartbeats continue independently and checkpoints use the latest
confirmed version under the same per-acquisition serialization.

Source transport attempts default to six seconds each, excluding planning,
metadata, retry delay, callback, and checkpoint work. The CFP allows five retries
after an initial source call only for 429/5xx with a positive Retry-After, without
resetting the logical poll's count. Source-driver retries run first. Permanent
payload errors can recur on later turns; no failed item is silently skipped.

Run the scoped processing tests with:

```powershell
cargo test -p azure_data_cosmos --all-features --lib feed::initialization_tests::processing -- --nocapture
```

The in-process emulator provides current-document ingestion, not complete AVAD
version/delete/TTL/pre-image history, and ignores timestamp filtering. Those
acceptance checks require a capable real backend; compiled/ignored cases are not
passed coverage. AVAD also requires account enablement in addition to continuous
backup. Do not enable it or change shared account settings without authorization.

#### Shutdown and restart

Each processor run shares one cancellation signal. Accepted stop requests close
normal-work admission and wake reads, callback/lock waits, and retry/idle delays.
Issued mutations settle under their existing budgets; shutdown does not extend
release deadlines or force a final checkpoint. Independent leases clean up
concurrently, using only confirmed acquisition versions.

Dropping a pending startup wait requests cancellation while retaining startup
cleanup. Dropping a stop wait does not discard cleanup; repeated/concurrent stop
calls observe its recorded result. Batch destructors abandon local reservations
without issuing I/O. Dropping an issued acknowledgment retains tracked settlement
and fences unconfirmed acquisition authority rather than assuming rollback.

Restart uses actual saved continuation when present. A valid lease without
saved progress reapplies its configured start, including a fresh Now position.
Invalid saved state fails instead of falling back. Already-owned leases still
require the existing ownership policy; matching the worker name is not takeover.

Run the shutdown acceptance matrix with:

```powershell
cargo test -p azure_data_cosmos --all-features --lib feed::initialization_tests::processing::shutdown -- --nocapture
```

These tests use both feed modes and lease providers, real ingestion/readback,
and barriers before/after backend application. A capable AVAD account is needed
for real-service AVAD runs. Use a separate temporary shared-throughput database
per test function to remain within its container limit, and verify deletion
after every run. Successful shutdown validation does not resolve earlier TTL
delivery or other unexecuted Eager coverage.

#### Split handoff and merge remapping

CFP-originated topology events reach the driver recovery path; ordinary pull
readers keep their existing recovery behavior. A split suspends parent polling,
creates an immutable journal, conditionally links the frozen parent progress,
creates or validates every child, deletes the parent conditionally, and confirms
a non-lease retirement fence at that same ID before fresh child acquisitions.
Absence alone is never retirement proof. Journals and fences are retained.

Startup validates the handoff graph even when `.info` skips bootstrap.
Only a linked parent permits handoff-only conditional fencing of a crashed
owner; that context cannot poll or checkpoint. Unrelated overlap, missing
successors after retirement, and invalid links fail closed. Progressed descendants
retain their checkpoints. Physical merges preserve logical lease ranges and
independent continuations instead of consolidating progress.

Recovery stages have 30-second budgets, shared across a child set, and at most
six provider calls per logical I/O operation. Cancellation preserves issued
outcomes and recoverable partial records without forcing retirement or activation.
Provider versions must not repeat across identical writes or deleted incarnations.

Run the scoped topology cases with:

```powershell
cargo test -p azure_data_cosmos --all-features --lib feed::initialization_tests::processing::topology -- --nocapture
```

Actual in-process source splits exercise typed ingestion and durable handoff.
This emulator does not provide full AVAD LSN/crts history; those metadata
assertions require a capable live source. Scripted handoff records against a
live lease provider validate storage/reconciliation, not an actual service split.
Do not increase provisioned throughput or modify shared accounts to force a
live split without an approved resource budget.

For service CFP coverage, the `split` test target reuses the existing throughput
update/topology-polling helper and `TestRunContext` resource lifecycle. The source
starts at 1,000 dedicated RU/s; the lease container has 400 dedicated RU/s.
An approved split target must exceed the observed physical partition count
times 10,000 RU/s. A 13,000 RU/s target is sufficient only for one initial
partition; an insufficient target fails before the update rather than claiming
a split.

After obtaining explicit throughput and duration approval, securely configure the
authorized account connection and run only the four CFP service-split cases:

```powershell
$env:AZURE_COSMOS_TEST_MODE = 'required'
$env:COSMOS_CFP_SPLIT_APPROVED_TARGET_RU = '13000' # Approved target; one initial partition only.
$env:COSMOS_CFP_SPLIT_APPROVED_SECONDS = '2400' # Approved per-scenario execution budget.
cargo test -p azure_data_cosmos --all-features --test split cfp_service_split_ -- --ignored --nocapture --test-threads=1
```

For an AVAD-only approved run, select `cfp_service_split_avad_` instead; this
executes two lease-provider cases, not the LV service coverage.

For Deferred, select `cfp_service_split_deferred_avad_` under a separate approved
run budget. These cases use a one-day interval to retain unsaved parent progress,
verify persisted-only split inheritance, and verify durable child progress after
the ordinary stop flush. The `cfp_service_split_deferred_latest_` cases require
their own feed-mode authorization. Local Deferred clock/barrier tests run under
the `deferred_` unit-test selector without live resource configuration.

Processor diagnostics are available with `unstable_change_feed_processor`.
Read `processor.diagnostics()` without waiting for a batch, or obtain the same
run-bound reader from `context.diagnostics().change_feed_processor_diagnostics()`
inside the processing callback. Explicit `snapshot()` calls return the latest
sanitized failure per phase, not a history or health verdict. Enable `cfp.*`
tracing events at trace verbosity for phase starts, completions, checkpoint
decisions, and acknowledgment; retry messages are debug and recoverable failures
are warnings. Reading snapshots does not emit another occurrence-time failure.

The native crate's opt-in `unstable_change_feed_processor` feature exposes only
the diagnostic copy boundary, not a native processor. Define
`COSMOS_FEATURE_CHANGE_FEED_PROCESSOR` when consuming its generated C header.
Obtain an owned reader before freeing borrowed completion diagnostics. The
snapshot and caller-buffer APIs preserve full UTF-8 lengths and return 413 with
required sizes rather than truncate. Hosts must combine driver slots with their
own callback and decoding records and use host-configured tracing for history.
Rust-side ABI tests do not establish native/Go processor integration.

These are opt-in tests, not automatic live operations. The split observation
is bounded to 15 minutes, including the throughput update. The producer and
processor remain running across the topology change; post-split writes exercise
every child. Logs include confirmed writes, handoff order, callback request
timings, AVAD metadata, durable child progress, replay, and the unique database
name. Timeout, unsupported AVAD, missing configuration, or absent handoff evidence
fails the scenario instead of returning a passing result. Cleanup uses the
existing lifecycle and a separate absence read; also independently verify the
logged database names through management-plane inventory after an authorized run.
Reducing throughput alone is not cleanup.

### Common Issues

Using Windows, you might run into OpenSSL errors like:

```text
error: failed to run custom build command for `openssl-sys v0.9.x`
  Could not find directory of OpenSSL installation, and this `-sys` crate cannot
  proceed without this knowledge.
```

Ensure you have a proper installation of OpenSSL and that the relevant environment variables are set:

| Variable | Example Value |
| --- | --- |
| `OPENSSL_DIR` | `C:\Program Files\OpenSSL-Win64` |
| `OPENSSL_LIB_DIR` | `C:\Program Files\OpenSSL-Win64\lib` |
| `OPENSSL_INCLUDE_DIR` | `C:\Program Files\OpenSSL-Win64\include` |

### Useful Commands

- `cargo fmt --all`: Format the code according to Rust's standard formatting guidelines.
- `cargo clippy --workspace --all-features --all-targets --keep-going --no-deps`: Run Clippy to catch common mistakes and improve code quality.
