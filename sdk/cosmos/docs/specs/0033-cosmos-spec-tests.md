# Cosmos SDK Spec Tests

**Status:** Draft (prototype implemented)
**Date:** 2026-11-11
**Crates:** `cosspec`, `cosspec_macros`,
`azure_data_cosmos` (`__internal_transport_observer`),
`azure_data_cosmos_driver` (`__internal_transport_observer`)

## Purpose

Agents increasingly author and merge SDK changes. Review agents alone can't
guarantee that SDK behavior stays correct, so we need specifications of SDK
behavior that a person can verify by reading them. Spec tests provide them.

A spec test is a short Rust function that:

- states one SDK behavior in its doc comment;
- demonstrates that behavior using the public `azure_data_cosmos` API and a
  small, fixed set of helpers;
- does not depend on which backend runs it: the in-memory emulator, the
  hosted emulator, the vNext or legacy emulator, or a live account; and
- changes only when the SDK's behavior changes, not when its implementation
  is refactored.

The functional end-to-end suite in `specs/0028-functional-e2e-testing.md`
remains in place. Spec tests supersede it over time; nothing in the 0028
catalog or `e2e_test_cases` is retired by this design.

## Goals

- **Reviewability.** A reviewer can read a spec and its helpers and hold the
  whole thing in their head. Specs are short, and the helper vocabulary is
  bounded (see Helper budget).
- **Stability.** Specs use only public SDK APIs plus the spec DSL. Internal
  refactors land in the DSL crate or the backends, never in specs. A diff to a
  spec means a change in behavior.
- **Evidence.** Assertions use observable evidence such as returned data,
  status codes, and HTTP exchanges on the wire, not just diagnostics.
- **Composability.** Each spec runs in every *cell*. A cell is one backend
  combined with one service profile.
- **Honest coverage.** A spec declares the capabilities it needs. A backend
  that lacks a capability skips the spec visibly. A spec that uses a
  capability it didn't declare fails.

## Non-goals

- Replacing unit tests, driver integration tests, or emulator tests.
- Covering every option permutation. Specs state contracts, not parameter
  sweeps.
- Building backends other than the in-process in-memory emulator in the
  prototype.

## Anatomy of a spec

```rust
/// A continuation token taken before a partition split still resumes the query
/// after the split, with no item lost or repeated.
#[spec_test]
#[requires(SimpleSplitMerge)]
pub async fn continuation_survives_split(
    #[profile(basic_items)] container: ExclusiveContainer,
) -> SpecResult {
    let client = container.client();
    assert_feed_ranges!(container, 1);

    let mut pages = client
        .query_items::<Item>(BY_ID, FeedScope::full_container(), Some(pages_of(5)))
        .await?
        .into_pages();
    let mut items = pages.next().await.expect("a first page")?.into_items();
    let token = pages.to_continuation_token()?;
    drop(pages);

    container.simple_partition_split().await?;
    assert_feed_ranges!(container, 2);

    let options = pages_of(5).with_continuation_token(token);
    let resumed = client
        .query_items::<Item>(BY_ID, FeedScope::full_container(), Some(options))
        .await?;
    items.extend(resumed.try_collect::<Vec<_>>().await?);

    assert_eq!(items, container.dataset().all());
    Ok(())
}
```

`#[spec_test]` enforces this shape at compile time:

- The function must be `async`.
- It must have a `///` doc comment. The first paragraph is the normative
  statement of behavior.
- It must declare a return type, normally `SpecResult`. The body isn't
  rewritten; `?` works on any error that converts into `SpecError`.
- Every parameter must be an injectable type (see Dependency
  injection).
- Service-profile and capability names are checked at compile time. A typo is
  a compile error, not a silently skipped spec.

### Attributes

| Attribute | Meaning |
| --- | --- |
| `#[spec_test]` | Registers the function as a spec. Its ID is `<module>.<fn>`, for example `query.continuation_survives_split`. |
| `#[spec_test(id = "...")]` | Overrides the stable ID, so renaming the function doesn't change it. |
| `#[service_profiles(all)]`, `#[service_profiles(MultiRead, MultiWrite)]` | Selects the service profiles. The default is `all`. |
| `#[requires(SimpleSplitMerge, ...)]` | Declares the capabilities the spec needs. |
| `#[known_issue("reason")]`, `#[known_issue("reason", MultiRead)]` | Records that the SDK doesn't meet the spec yet, optionally only for some profiles. Affected trials are reported as ignored with kind `known-issue`. |
| `#[profile(basic_items)]` (parameter) | Selects the container profile for a container parameter. A bare name resolves to `cosspec::profiles::<name>`; a path is used as written. |

### Identity and naming

- Spec ID: `<module path without the crate>.<fn>`, for example
  `resilience.hedge_races_alternate_region`.
- Trial name: `spec::<module>::<fn>[<backend>.<service_profile>]`, for
  example `spec::query::continuation_survives_split[inmemory.SingleRegion]`.
  Standard `libtest` filters apply: `-- split` or `-- emulator.`.

## Architecture

```mermaid
flowchart TB
  subgraph Specs["Spec tests (what reviewers read)"]
    T["#[spec_test] fns"]
  end
  subgraph DSL["cosspec"]
    R[Registry and runner]
    DI[Injectables]
    C[Capabilities]
    POOL[Resource pool]
    PV[[Provisioner]]
    P[Profiles and test data]
    A[Assertions]
    TAP[HttpTap]
    B[[Backend]]
  end
  M[cosspec_macros]
  CFG[SpecConfig TOML]
  IM[In-memory emulator]
  EMU[Azure Cosmos DB Emulator]
  LIVE[Live accounts]
  SDK[azure_data_cosmos]
  DRV[Driver TransportObserver hook]
  T --> M --> R
  CFG --> R
  T --> DI & P & A
  DI --> C
  DI --> POOL --> PV
  DI --> B --> IM & EMU & LIVE
  DI --> SDK --> DRV
  DRV -. HTTP events .-> TAP
```

The design has five layers:

1. **Specs** use only `azure_data_cosmos` public APIs and the DSL. They never
   import the driver, the emulator, or backend internals.
2. **The DSL crate** `cosspec` (`publish = false`) holds the high-level
   specification tests for the Cosmos DB SDK. It is the only adapter between
   specs and internals. Being unpublished, it uses a short name rather than
   the `azure_data_cosmos_*` convention.
3. **The macro crate** `cosspec_macros` (`publish = false`) implements
   `#[spec_test]`.
4. **Backends** implement the `Backend` trait. Each one realizes accounts,
   provisioning, and topology or region demands in whatever way it can.
5. **The product hook** is the driver `TransportObserver` (feature
   `__internal_transport_observer`, forwarded by `azure_data_cosmos`). It is
   the only product-crate change.

### Execution model

The spec binary uses a custom harness (`harness = false`):

- `#[spec_test]` registers a `SpecDescriptor` into a `linkme` distributed
  slice.
- `cosspec::main()` reads the run configuration (see
  [Run configuration](#run-configuration)). For each enabled backend, in a
  fixed order, it adds one trial per spec and service profile that the
  backend runs and the spec selects.
- One process can run several backends. Trials run in parallel on a shared
  multi-threaded Tokio runtime.
- `libtest-mimic` parses the command line and applies libtest's filters. The
  default output is a tree grouped by backend, then spec, then service
  profile, with a two-space indent per level. Statuses (`ok`, `FAILED`,
  `ignored`, `skipped`) line up in one column, sized from every trial's label
  before any trial runs. A spec's group prints once all
  its trials and every earlier group finish, so the order is stable. The
  failures section and the `test result:` line match libtest's. `--list`,
  `--format json`, `--format terse`, and `--quiet` fall back to
  `libtest-mimic`'s own output, so IDEs and test runners keep working.
- Each trial:
  1. obtains the pooled cell;
  2. builds a `SpecContext`;
  3. injects parameters;
  4. runs the body, catching panics;
  5. always runs teardown; and
  6. writes its result file (see [Spec results](#spec-results)).

### Where specs live

Specs live in `sdk/cosmos/cosspec/tests/spec/`, not in
`azure_data_cosmos/tests`. The DSL crate depends on `azure_data_cosmos`. If
`azure_data_cosmos` took the DSL crate as a dev-dependency, Cargo would build
two instances of `azure_data_cosmos` in its test binaries, and their types
would not interoperate. Keeping specs next to the DSL avoids that cycle.

## Dependency injection

A parameter's type determines what the spec receives.

| Type | Lifetime and isolation | Surface |
| --- | --- | --- |
| `SharedContainer` | Pooled container in the cell database. Created and seeded once per run and reused by every spec. Requires `#[profile]`. | `client()`, `client_with_faults(..)`, `dataset()`, `query_all(..)`. Read-only. |
| `ExclusiveContainer` | New container in the pooled cell database. Deleted after the spec. | `client()`, `client_with_faults(..)`, `dataset()`, `query_all(..)`, `split()`, `feed_range_count()` |
| `ExclusiveDatabase` | New database. Deleted (wiped) after the spec. | `client()`, `create_container(profile)` |
| `ExclusiveAccount` | Dedicated account with a new database. Implies `AccountIsolation`. | `client()`, `regions()`, `create_container(profile)`, `take_region_offline(alias)`, `bring_region_online(alias)` |
| `HttpTap` | One per spec. Every client the framework builds for the spec reports to it. | `records()`, `operation(..)`, `clear()` |

Every spec gets its **own clients**, built on the pooled account. As a result,
the spec's `HttpTap` and faults see only that spec's traffic, even when the
container is shared.

The framework also builds per-spec **harness clients** for work it does on
the spec's behalf: creating and seeding exclusive resources, reading feed
ranges, and teardown. Their requests go to the spec's result file but not to
its `HttpTap`, so harness traffic never shows up in a spec's assertions.

### Shared-container protection

Writes to a `SharedContainer` would corrupt other specs. The framework uses
two layers of protection:

1. The shared container's clients carry fault rules that reject every write
   operation with a synthetic 403 Forbidden before it leaves the process.
2. At teardown, the runner fails any spec whose `HttpTap` shows a write to a
   shared container.

### Faults

Client-side faults use the SDK's fault-injection rules. Faults are fixed when
a client is built, so specs request a separate faulted client:

```rust
let slow_primary = faults::delay(Op::ReadItem, Duration::from_secs(2)).in_region(RegionAlias::PrimaryReadWrite);
let client = container.client_with_faults([slow_primary]).await?;
```

`faults::delay`, `faults::error`, and `faults::throttle` build a `Fault`.
`.in_region(alias)` and `.times(n)` refine it. Server-side faults are a
future `Backend` demand.

## Capabilities

A capability is something a cell can do. A spec declares the capabilities it
needs with `#[requires(..)]`. The declaration has two effects:

- **Filtering.** Before a trial runs, the runner compares the spec's declared
  capabilities with the cell's. If any are missing, the trial is reported as
  ignored with kind `skip`. With `AZURE_COSMOS_SPEC_STRICT=1`, a skip becomes
  a failure, so CI cells that must run everything can't silently skip.
- **Enforcement.** Each demand method calls `SpecContext::demand`. A demand
  for a capability the spec didn't declare fails with `InvalidConfiguration`.
  This is a bug in the spec, not a skip: a spec can never silently depend on
  a capability it doesn't declare. The framework self-test
  `framework.undeclared_capability_is_rejected` covers this.

| Capability | Meaning | Gates |
| --- | --- | --- |
| `TopologyControl` | Physical partitions can be split and merged arbitrarily, by EPK range. | `ExclusiveContainer::split` |
| `SimpleSplitMerge` | A one-partition container can split into two, and a two-partition container can merge into one. | `ExclusiveContainer::simple_partition_split` and `simple_partition_merge` |
| `RegionControl` | Regions can be taken offline and brought back. | `ExclusiveAccount::take_region_offline` and `bring_region_online` |
| `MultiRegion` | The account has two or more regions. | Multi-region routing and hedging specs |
| `MultiWrite` | The account accepts writes in more than one region. | Multi-write specs |
| `AccountIsolation` | The backend can create dedicated accounts. | `ExclusiveAccount` |

`SimpleSplitMerge` is deliberately narrow. A backend without arbitrary
`TopologyControl` can still provide it; a live backend could split by raising
throughput and merge with the partition merge API. Prefer it over
`TopologyControl` whenever a one-to-two split or two-to-one merge is enough, so
the spec can run on more backends. Every backend with `TopologyControl` gets it
through the `ViaTopology` adapter.

Planned capabilities include `replication_control` (pause and resume
replication), `write_failover`, and `server_faults`. A cost class (`cheap`,
`slow`, `expensive`) per capability is also planned, so cells can filter with
a maximum cost. A live split is `expensive` because it means raising
throughput and polling.

## Profiles and test data

### Service profiles

A service profile describes the shape of an account. It does **not** set a
consistency level: a spec that cares about consistency sets it on its client
or request.

| Profile | Regions, in preference order | Contributes |
| --- | --- | --- |
| `SingleRegion` | `PrimaryReadWrite` | — |
| `MultiRead` | `PrimaryReadWrite`, `SecondaryReadOnly` | `MultiRegion` |
| `MultiWrite` | `PrimaryReadWrite`, `SecondaryReadWrite` | `MultiRegion`, `MultiWrite` |

#### Region aliases

Specs name regions only by `RegionAlias`, never by real region name, because
live accounts are deployed wherever there's capacity or developers are close.
Each backend account resolves aliases to real regions with a `RegionMap`:

- The in-memory emulator uses fixed virtual regions (East US and West US).
- The Azure Cosmos DB Emulator maps `PrimaryReadWrite` to the region it
  reports (South Central US).
- Live accounts discover ordered regions from the service and validate them
  against their catalog/deployment metadata and exact profile. Explicit
  environment-backed profiles can supply a `regions` map.

Faults, `ExclusiveAccount::take_region_offline`, and `assert_http_regions!`
take aliases. `HttpTap` stamps every record with its `region_alias`, and
result files include it. Each resource's `regions()` lists the aliases in
preference order, so a spec that runs on both multi-region profiles names the
second region `regions()[1]`. An alias the profile lacks fails the trial as
an invalid configuration.

Because capability filtering removes cells that don't fit, combining `all`
with `#[requires(MultiRegion)]` is idiomatic.

### Container profiles

A `ContainerProfile` is declarative: a name, a partition key path, a number
of physical partitions, and a dataset. Whether a container is shared or
exclusive is decided by the *parameter type*, not by the profile, so the same
profile can back both.

| Profile | Partition key | Physical partitions | Dataset |
| --- | --- | --- | --- |
| `empty` (the default) | `/pk` | 1 | none |
| `basic_items` | `/pk` | 1 | `testdata::items::basic_items()` |

### Datasets

Datasets are deterministic and live in `testdata`. Specs compare results
against datasets, not inline literals. `Item { id, pk, value }` is the shared
model and implements `Ord`. A `Dataset` provides `all()` (sorted by ID),
`take(n)`, and `get(id)`.

## Resource pooling and lifecycle

```text
Account (pooled per cell)
├── spec-<UUIDv7>                  cell database, pooled for the run
│   ├── spec-<UUIDv7>              SharedContainer: created and seeded once
│   └── spec-<UUIDv7>              ExclusiveContainer: deleted after the spec
└── spec-<UUIDv7>                  ExclusiveDatabase: deleted after the spec
Dedicated account (in-memory only)
└── spec-<UUIDv7>                  ExclusiveAccount database
```

- **Naming.** Every database and container the framework creates is named
  `spec-<UUIDv7>`. A UUIDv7 starts with its creation time in milliseconds, so
  any tool can read a leftover resource's age from its name. That makes
  cleanup straightforward in durable environments such as pre-configured
  live accounts. The result file maps each name to its role.

- **Pooling.** A run-owned `Pool` holds one cell per backend and service profile.
  Each cell is initialized lazily through a `OnceCell`. Concurrent trials in
  the same run share creation of the account, cell database, and shared
  containers. Separate runs share only the account.
- **Cleanup.**
  - Exclusive resources are deleted when their spec ends, even if the spec
    panicked.
  - Cell databases are deleted when the run ends.
  - `--no-cleanup` turns all of this off, and the sweep below, so every
    resource survives for inspection. The run prints the kept cell databases
    when it ends, and result files record `"cleanup": false`.
- **Sweep.** Before creating a cell database, every backend automatically
  deletes only recognized `spec-<UUIDv7>` databases older than 24 hours.
  This is recovery for interrupted runs or failed self-cleaning; younger and
  unrelated databases are untouched. Pooled cleanup failures fail the run
  and appear in additive manifest metadata.

## Provisioning

Backends provision resources through a `Provisioner` trait: create and delete
databases and containers, and list databases for the sweep. Every method
takes the client to provision through. For a spec's resources, that's a
harness client, so provisioning requests appear in the spec's result file.

- **Key authentication.** `ControlPlaneProvisioner` uses the SDK `control_plane` APIs with
  key authentication. It treats 409 Conflict on create and 404 Not Found on
  delete as success. It sets throughput only when a profile asks for more
  than one physical partition. The in-memory backend overrides container
  creation so it can pin the exact partition count.
- **Entra authentication.** The live backend adapts the existing typed
  `ResourceManager` helper in `azure_data_cosmos_test`. It uses Azure CLI REST
  with developer or pipeline federation credentials and preserves existing
  operation polling. No process-global environment mutation selects accounts.
- **Readiness.** Live fixtures wait for data-plane visibility and seeded data
  in every promised region. Clean clients constrain routing, disable hedging,
  and verify target-region transport evidence. Setup polling is bounded;
  unrelated failures propagate and entire specs are never replayed.

  Data-plane clients would use Entra ID credentials in that mode. Specs are
  unaffected.

## Backends

```rust
trait Backend: Send + Sync {
    fn name(&self) -> &str;
    fn kind(&self) -> &'static str;
    fn profiles(&self) -> Vec<ServiceProfile>;
    fn capabilities(&self, profile: ServiceProfile) -> Vec<Capability>;
    async fn open_account(&self, profile: ServiceProfile) -> SpecResult<Arc<dyn BackendAccount>>;
}

trait BackendAccount: Send + Sync {
    fn profile(&self) -> ServiceProfile;
    fn endpoint(&self) -> String;
    async fn client(&self, options: ClientOptions) -> SpecResult<CosmosClient>;
    fn provisioner(&self) -> &dyn Provisioner;
    fn topology(&self) -> Option<&dyn TopologyControl>;
    fn simple_split_merge(&self) -> Option<Box<dyn SimpleSplitMerge + '_>>;
    fn regions(&self) -> Option<&dyn RegionControl>;
}

trait TopologyControl: Send + Sync {
    async fn partitions(&self, database: &str, container: &str) -> SpecResult<Vec<FeedRange>>;
    async fn split(&self, database: &str, container: &str, partition: &FeedRange,
        at: Option<EffectivePartitionKey>) -> SpecResult;
    async fn merge(&self, database: &str, container: &str, left: &FeedRange,
        right: &FeedRange) -> SpecResult;
    async fn split_all(&self, database: &str, container: &str) -> SpecResult; // provided
}

trait SimpleSplitMerge: Send + Sync {
    async fn simple_partition_split(&self, database: &str, container: &str) -> SpecResult;
    async fn simple_partition_merge(&self, database: &str, container: &str) -> SpecResult;
}
```

A backend must advertise only capabilities it can honor. If a demand fails
for an advertised capability, that is a backend bug and is reported as a
failure. `TopologyControl` identifies physical partitions by their EPK ranges
as `FeedRange`s, so a spec-level operation never depends on a backend's
partition IDs. `simple_split_merge()` defaults to `ViaTopology`, which builds
both operations on `TopologyControl`.

| Backend | Profiles | Capabilities beyond the profile's | Accounts |
| --- | --- | --- | --- |
| In-memory emulator (`inmemory`) | All | `TopologyControl`, `SimpleSplitMerge`, `RegionControl`, `AccountIsolation` | A new in-process emulator per cell and per `ExclusiveAccount` |
| Azure Cosmos DB Emulator (`emulator`) | `SingleRegion` only | None | An already running emulator, Windows or Linux |
| Live (`live`) | Configured profiles or the current CI cell | Verified `SimpleSplitMerge` where supported | Existing catalog/deployment/Gateway V2 accounts |
| Hosted in-memory emulator | Planned | Same as in-memory | A new hosted instance |

- **Emulator.** The emulator is a single region, so configuring any other
  profile is a configuration error. It needs no configuration: it uses
  `https://localhost:8081/` and the emulator's well-known key, and accepts the
  emulator's self-signed certificate. `endpoint` can point elsewhere, for
  example at a container.
- **Live.** The run never creates or deletes accounts, only databases and
  containers in them. Each account must match its profile: one region per
  region alias, in order, with the profile's write regions. Catalog selectors
  are the normal local configuration; existing account tooling owns deployment
  and rotation rather than a separate cosspec fleet. Shared accounts do not provide
  `TopologyControl`, `RegionControl`, or `AccountIsolation`. The verified
  federated merge account provides `SimpleSplitMerge` using dedicated
  throughput and preview ARM partition merge, with exact one-to-two-to-one
  topology checks.
- **Authentication.** Live keys come only from environment references or the
  secret account catalog. Rust retrieves the catalog from Key Vault locally
  using the published secrets client; fixed CI jobs inject it directly.
  Entra uses developer-tool credentials locally and Azure Pipelines federation
  in CI, with Resource Manager provisioning. Inline keys are rejected.

### Run configuration

`--config <path>` names a TOML file that deserializes into
`cosspec::config::SpecConfig`. Without it, the run uses
`SpecConfig::default()`: every service profile on the in-memory emulator.
Unknown keys, unknown backends, unknown profiles, and profiles a backend
can't provide are rejected when the file is read, before any trial runs.
Disabled backends are validated too.

The optional top-level `groups` array selects test groups by the part of each
spec ID before its first `.`. Matching is exact; `items` does not select
`items_extra`. Omitted or empty means no group filter. Repeated
`--group <name>` arguments replace the configured list; `--all` replaces it
with no filter. `--all` and `--group` cannot be combined. Libtest filters
apply within the selected groups, including for `--list`.

The backends are well known, so each has a fixed table under `[backends]`:

- `backends.<backend>.enabled` turns the backend on or off. Only `inmemory`
  is on by default, so a file enables the others explicitly and can turn
  `inmemory` off.
- `backends.<backend>.profiles.<Profile>` holds that profile's settings on
  that backend. Each profile table also takes `enabled` (default `true`).
- `inmemory` runs every profile unless a profile table disables it.
  `emulator` runs `SingleRegion`; any other profile table is an error. `live`
  runs only profiles with an account table, unless `current_job = true`
  selects the single profile declared by its CI cell.

```toml
[backends.inmemory.profiles.MultiRead]
enabled = false                             # every other profile still runs

[backends.emulator]
enabled = true                              # SingleRegion only
# endpoint = "https://localhost:8081/"

[backends.live]
enabled = true

[backends.live.profiles.SingleRegion]
selector = "session-singlewrite"

[backends.live.profiles.MultiWrite]
selector = "session-multiwrite"
```

Enabled backends run in a fixed order: `inmemory`, `emulator`, then `live`.
The backend key appears in trial names and result files. `cosspec/configs/`
has example files.

Only `sdk/cosmos/ci.yml` enables dedicated cosspec jobs: Ubuntu in-memory
across all profiles, Windows public emulator on `SingleRegion`, and Ubuntu
live basic operations on the existing Session `session-singlewrite` catalog
account. Their matrices live in `cosspec/pipelines/`. The first two run in
Build; live shares the existing internal live-stage policy: `RunLiveTests`,
scheduled runs, or build definition names ending with `- weekly`.
The jobs run all unit and documentation tests. In-memory and emulator specs
are unfiltered. The live matrix's comma-separated `COSSPEC_TEST_GROUPS`
selects `framework,items,query,resilience`, covering every current group.
The launcher translates these into repeated `--group` arguments; it does not
enumerate individual tests. Capability and known-issue handling is unchanged.
The new matrices use the existing build and fixed-account matrix-config lists
without shared-template extensions. `COSSPEC_BACKEND` gates offline invocation
once from Cosmos package setup, or live invocation from the secret-scoped
fixed-account pre-test step. The new jobs also run standard SDK package checks,
with account-backed legacy tests disabled. The launcher does not enumerate
legacy targets or E2E catalogs. Each failure
affects its dedicated job, not execution of legacy workers.
See `eng/pipelines/README.md` for job wiring and `cosspec/README.md` for
runtime references and local setup.

## HTTP evidence: `HttpTap`

Diagnostics describe what the SDK *believes* happened. Some contracts need
proof from the wire. For example, hedged requests must actually overlap.

### Driver hook

`azure_data_cosmos_driver::transport_observer::TransportObserver` (feature
`__internal_transport_observer`) lives beside the transport pipeline in
`src/pipeline/transport/observer.rs`:

- `on_start(&HttpExchange)` reports the sequence number, a monotonic start
  `Instant`, method, URL, activity ID, and request body. It also reports the
  logical request: operation, operation and resource type, transport mode,
  execution context, region, effective partition key, consistency level,
  read consistency strategy, and headers.
- `on_complete(&HttpExchange, &HttpOutcome)` reports a monotonic end
  `Instant`, the outcome (a response with status and sub-status, a transport
  error, or cancellation), and the response body when a response arrived.

The observer wraps the transport's HTTP client factory **outside** fault
injection but below transport sharding, so it sees every wire request.
Injected delays therefore count as wire time, and injected responses are
visible as such. Cancellation is detected when the request future is
dropped, which is how hedging abandons the losing leg.

Gateway 2.0 moves most headers into the RNTBD payload. So the transport
pipeline stores a snapshot of the logical request on each `HttpRequest`, in a
feature-gated field, and the observer reads the logical data from it. It
also decodes Gateway 2.0 responses before reporting status and body.
Requests sent outside the transport pipeline, such as account-metadata
refreshes, carry no logical data. `CosmosClientBuilder::with_transport_observer`
exists only when the feature is on.

### `http_tap` module

`cosspec::http_tap` depends only on the driver hook types and
`std`, so it can later become its own crate. `HttpTap` records every exchange
as an `HttpRecord`. Records support interval math (`overlaps`, `duration`)
and outcome checks (`status`, `was_cancelled`). `labeled_observer(label)`
stamps records with a label so one tap can tell clients apart, and
`fan_out(..)` lets one client report to several taps.

### Future proxy tier

An HTTP and TCP proxy between the SDK and the backend would provide
evidence that is independent of the SDK. That would allow cross-language
specs, live-network fault injection, and Direct-mode TCP once it exists. The
proxy would implement the same record model, so `assert_http_*` macros keep
their meaning. Nothing is built yet.

## Assertions

| Assertion | Purpose |
| --- | --- |
| `assert_eq!` on datasets and models | Exact contents and order |
| `assert_items_unordered!(actual, expected)` | Set equality where order isn't part of the contract |
| `assert_feed_ranges!(container, n)` | Partition topology, read with a new client |
| `assert_status!(result, status[, sub_status])` | Error contract |
| `assert_http_count!(tap, op, n)` | Number of HTTP requests for an operation, including retries |
| `assert_http_regions!(tap, op, [aliases])` | Region alias of each HTTP request, in order |
| `assert_http_overlap!(a, b)` | Two exchanges were in flight at the same time |

## Helper budget

Every item a spec can use is listed in this document:

- the attributes;
- the injectables and their methods;
- the `faults` builders;
- the profiles and datasets; and
- the assertions.

Adding a helper requires updating this document in the same pull request.
The DSL then stays small enough for a reviewer to know all of it. Prefer
plain SDK calls in the body over a new helper, and add a helper only when it
removes setup noise that obscures the behavior under test.

## Spec results

Every executed trial writes one JSON file,
`<spec-id>[<backend>.<profile>].json`, so a
person or a tool can see what happened without rerunning the spec. Results
go to the directory passed with `--results-dir <dir>`, or by default to
`<target>/cosspec-results/<run-id>/`, where the run ID is a UUIDv7. Pass a
unique directory per run to keep runs apart. Trials that are skipped or
ignored don't run, so they don't write a file.

After a run writes to the default location, it prunes
`<target>/cosspec-results/` to the 10 newest run directories, so results
don't pile up. Only directories named by a UUIDv7 are counted or deleted, and
UUIDv7s sort by creation time. `--no-prune` skips pruning. A custom
`--results-dir` is never pruned, because its siblings aren't the framework's.

The format is versioned. This is version `1`. Adding fields doesn't change
the version. Removing, renaming, or changing the meaning of a field does.

| Field | Contents |
| --- | --- |
| `version` | Format version, `1` |
| `id`, `test_name`, `summary`, `source` | Spec identity, the doc-comment summary, and `file:line` |
| `service_profile`, `backend`, `backend_kind`, `requires`, `known_issue` | How the trial was composed. `backend` is the configured name; `backend_kind` is `inmemory`, `emulator`, or `live` |
| `cleanup` | `false` when the run used `--no-cleanup`, so the trial's resources still exist |
| `started_at`, `duration_ms` | Wall-clock start (RFC 3339) and duration |
| `status` | `passed` or `failed` |
| `error` | The spec body's error, if it returned one |
| `teardown_error` | A cleanup failure, reported separately from the body |
| `panic` | Message, location, and backtrace if the body panicked |
| `resources` | Each account, database, and container the spec used: `kind`, `origin` (`created` or `pooled`), `name`, and where known `database`, `profile`, and `parameter` |
| `phases` | Named spans of the trial, each with `start_ms` and `end_ms` from the trial start: `pool` (waiting for the pooled account and database), `body` (the spec itself), and `teardown` |
| `http` | Every HTTP exchange of the spec's clients (`label: "spec"`) and of its harness clients (`label: "harness"`), in start order: method, URL, operation, `region`, `region_alias`, activity ID, `start_ms` from the trial start, `duration_ms`, `outcome`, `request_body`, and `response_body` |
| `logs` | Every `tracing` event the trial emitted, untruncated, in order: `t_ms` from the trial start, `level`, `target`, `message`, `fields`, and where known `span` (an index into `spans`), `activity_id`, `file`, and `line` |
| `spans` | Every `tracing` span opened in the trial: `id`, `parent`, `name`, `target`, `level`, `fields`, `start_ms`, and `end_ms` (`null` if still open) |

The recording isn't affected by `HttpTap::clear()`. Traffic to set up pooled
resources is shared by many specs, so it isn't attributed to any one of them.
Trials start together and wait on the same pool setup, so a spec's first
request can come hundreds of milliseconds after the trial start; the `pool`
phase shows that wait.
Each body has its full `length` in bytes and keeps at most the first 4 KiB
(`cosspec::results::BODY_LIMIT`); `truncated` says whether bytes were cut.
UTF-8 bodies, such as JSON, appear as `text`. Binary bodies, such as Cosmos DB
binary encoding, appear as `base64`. A body field is `null` when the request
had no body or no response arrived. Headers aren't recorded yet; adding them
later is an additive change.

Logs are captured per trial by a `tracing` layer
(`cosspec::trace_capture`). Each trial runs inside a `cosspec.trial` span,
and an event belongs to the trial whose span encloses it, so trials running
in parallel don't mix their logs. SDK background tasks keep the span of the
code that spawned them. Pooled setup runs outside every trial. Its events,
end-of-run cleanup, and events from a trial's span after the trial finished
go to `run-logs.json` in the run directory (`{ "version": 1, "logs": [..] }`,
with `t_ms` from the run start and late events tagged with `trial`). The
filter is `debug` for the SDK and cosspec crates and `warn` otherwise;
`RUST_LOG` replaces it.

### Run manifest

Each run directory also holds `manifest.json`, so tools can list a run's
trials without parsing file names or opening every result. The harness
writes it before the first trial, rewrites it after each trial (write to a
temporary file, then rename), and finishes it when the run ends. A reader can
open a run that is still going. `--list` doesn't write a manifest.

The manifest has its own version, also `1`, and follows the same additive
rule as result files.

| Field | Contents |
| --- | --- |
| `version`, `kind` | Manifest version, `1`, and `"cosspec-run"`, which identifies the file |
| `run_id` | The run directory's name |
| `started_at`, `finished_at` | RFC 3339 times; `finished_at` is `null` while the run is going |
| `status` | `running`, or `completed` once every trial has finished. A run that stays `running` was interrupted |
| `args` | The harness's command-line arguments |
| `cleanup`, `result_version` | Whether resources were deleted, and the result file version |
| `backends` | Each backend that ran: `name`, `kind`, and its `profiles` |
| `totals` | Trial counts by status |
| `log_filter`, `run_logs` | The `tracing` filter logs were captured with, and the run-level log file (`run-logs.json`); both `null` if capture couldn't be installed |
| `checks` | Reserved for checks that aren't trials; always empty |
| `trials` | Every selected trial, in run order |

Each trial has `test_name`, `spec_id`, `summary`, `source`, `backend`,
`backend_kind`, `service_profile`, `requires`, `status`, `reason`,
`duration_ms`, `error`, and `result_file`. `status` is `pending` until the
trial finishes, then `passed` or `failed`. When the run completes, trials that
never ran become `skipped` (missing capabilities), `ignored` (known issues), or
`not_run`. `reason` holds the skip reason or known-issue text. `result_file` is
the result file's name within the run directory, or `null` when the trial
wrote none. Filtered-out trials aren't listed.

A separate browser app, `cosspec-viewer`, shows runs, trials, and each
trial's requests on a timeline. It opens a run directory or a directory of
runs, using `manifest.json` to find runs.

## Known issues

`#[known_issue]` keeps a spec that the SDK fails today visible without
blocking CI. The prototype found two problems. One is still open, and
two specs are marked for it:

- `resilience.write_fails_over_when_write_region_offline` (`MultiRead`
  only): after the single write region goes offline, the account promotes the
  next region to accept writes, but the SDK keeps sending the write to the
  offline region and surfaces 503. It marks the endpoint unavailable but
  doesn't refresh the account to learn the new write region. The fix belongs
  in the driver's retry policy.
- `resilience.read_fails_over_when_region_offline` (`MultiRead` only): the
  read itself fails over and passes. The spec fails because its teardown
  deletes the database, which is a write and hits the issue above. It's
  marked so it doesn't block CI and should clear with the same fix.

`query.continuation_survives_split` exposed a fidelity bug in the in-memory
emulator, not in the SDK. The emulator's ORDER BY continuations were row
offsets. After a split, the driver forwards the parent's continuation to each
child range, as the Cosmos contract allows. Each child then skipped its own
first N rows, which dropped a page. The emulator now issues position-based
ORDER BY continuations (sort keys, then `_rid`), so the spec passes.

Run them with
`cargo test -p cosspec --test spec -- --include-ignored`.
Remove the attribute in the change that fixes the behavior.

## Running

```sh
cargo test -p cosspec --test spec
cargo test -p cosspec --test spec -- --config ./configs/emulator.toml
```

Relative `--config` paths are resolved from the `cosspec` directory, because
Cargo runs tests from the package root.

| Variable | Effect |
| --- | --- |
| `AZURE_COSMOS_SPEC_PROFILES` | Comma-separated service profiles to run, on every backend |
| `AZURE_COSMOS_SPEC_STRICT` | `1` turns capability skips into failures |

Pass `-- --results-dir <dir>` to choose where result files go. See
[Spec results](#spec-results). Runs that use the default location prune it
to the 10 newest run directories; pass `-- --no-prune` to keep them all.
Pass `-- --no-cleanup` to keep every database and container the run creates.

## Migration from 0028

1. New behavioral coverage is written as spec tests.
2. Existing 0028 scenarios are ported one area at a time. A port is complete
   when the spec states the same behavior and runs in the same cells.
3. Once spec tests cover an area, its 0028 scenarios and
   `e2e_test_cases` can be retired in a separate, reviewed change.

The prototype ports the core of three 0028 scenarios: query pagination resume,
cross-region hedging, and the in-memory partition split test. It also adds
CRUD, throttling, region-failover, and framework self-tests.

## Live-test migration plan

The objective is to let the live backend host every public SDK behavior
currently checked against real accounts, without coupling its scheduling to
legacy tests. Infrastructure readiness is not scenario parity. This change
adds no specs, deletes no legacy tests, and leaves prototype spec bodies and
assertions unchanged. Other workstreams own the scenario migrations below.

### Foundation and evidence boundaries

The prototype foundation implements reference-only account configuration,
catalog retrieval from the environment or Key Vault, pipeline/developer
credentials, observed account preflight, Resource Manager provisioning,
regional fixture readiness, bounded split/merge, owned-resource cleanup, and
independent invocation in dedicated cosspec CI jobs. Public Key Vault access
uses the registry crate, not the repository's local Key Vault crate.

The initial live CI job covers only Session key-authenticated basic operations
on `SingleRegion`. References to other existing account cells in the inventory
below identify the account shapes needed for future dedicated cosspec scenarios,
not work added to the legacy live passes. Do not retire a legacy scenario until
its replacement has equivalent coverage in the dedicated jobs.

The existing prototype can express CRUD, point reads, query continuation,
throttling, cross-region hedging, and simple partition split/merge. Its
framework checks additionally verify undeclared-capability and shared-write
rejection. Real-outage and arbitrary-topology specs remain unsupported on
shared live accounts. Their in-memory results do not prove live coverage.

Offline checks establish compilation and harness behavior, not service
compatibility. Until account-backed runs supply evidence, catalog retrieval
through Key Vault, Entra-only provisioning, Gateway V2 fixture contracts,
regional readiness, and exact live split/merge remain unvalidated against
Azure. Missing references are setup failures, not successful skipped runs.

### Legacy functionality inventory and proposed destinations

Paths below are relative to `sdk/cosmos`. They identify the existing scenario
sources to inventory during each migration, not code to import into specs.
Unqualified `tests/` paths refer to `azure_data_cosmos`; driver suites are
identified explicitly.
Proposed spec families are destinations, not tests added by this change.
Unless stated otherwise, use the existing topology profiles and basic
capabilities; add narrowly scoped fixture properties only alongside the first
spec that needs them.

| Existing functionality and inventory | Proposed cosspec coverage | Rust setup or backend work still needed | Required cells and acceptance evidence |
| --- | --- | --- | --- |
| Database/container lifecycle, replacement, recreation, RID addressing, offers, and throughput: `azure_data_cosmos/tests/emulator_tests/cosmos_databases.rs`, `cosmos_containers.rs`, `cosmos_container_recreation.rs`, `cosmos_rid_addressing.rs`, `cosmos_offers.rs`; `tests/e2e_test_cases/management_resource_lifecycle.rs` | `resources.*` for create/read/replace/delete, recreation identity, and manual/autoscale contracts | Extend `ContainerProfile` only for needed policies; adapt the existing manager's throughput read/replace methods; keep key data-plane and Entra ARM lifecycle paths separate | Key and local-auth-disabled Entra cells; verify resource properties and lifecycle outcomes, including cleanup after partial setup |
| Item lifecycle, conflict/not-found, ETags, response content, scalar/numeric/UTF-8 keys: `tests/emulator_tests/cosmos_items.rs`, `cosmos_partition_key_types.rs`, `cosmos_response_metadata.rs`; item and numeric-key modules in `tests/e2e_test_cases` | Extend `items.*` beyond the existing CRUD/point-read prototypes, preserving status, body, ETag, and partition-key assertions | Reuse exclusive fixtures; add deterministic datasets for each key/body shape; no new account capability | Every compatible consistency/auth cell; compare exact public responses, stored state, and transport requests |
| Patch and transactional batch: `tests/emulator_tests/cosmos_patch.rs`, `cosmos_batch.rs`; `tests/e2e_test_cases/item_patch_state.rs`, `transactional_batch_atomicity.rs` | `patch.*` and `batch.*`, including atomic rollback, conditional failures, and retry-observable behavior | Add only needed item/batch datasets; do not mistake implementation-specific PATCH Read+Replace traffic for logical retries | Existing key/Entra cells; verify final state, per-operation statuses, and public wire-level evidence |
| HPK and quoted partition-key paths: `tests/emulator_tests/cosmos_hpk.rs`; `tests/e2e_test_cases/item_hierarchical_partition_key.rs`, `quoted_partition_key_paths.rs` | `partition_keys.*` for complete/prefix keys, routing, and invalid inputs | Let container profiles carry actual SDK partition-key definitions instead of only a single path; seed keys spanning relevant ranges | Ordinary cells for single-range contracts; dedicated multi-range fixtures only where a scenario requires them |
| General queries, parameters, aggregates, errors, feed ranges, and continuation: `tests/emulator_tests/cosmos_query.rs`, `cosmos_query_features.rs`, `cosmos_feed_ranges.rs`; query modules in `tests/e2e_test_cases` | Extend `query.*` with exact membership/order, no loss/duplication, error contracts, and checkpoint/resume | Reuse query APIs and datasets; add scoped query options rather than a second query DSL | All compatible cells; retain assertions for result order, page boundaries, continuation validity, and routing |
| DISTINCT, ORDER BY, JOIN, mixed types, and global skip/take windows: `tests/live_tests/cosmos_query.rs`, `binary_order_by.rs`; driver DISTINCT/skip-take/streaming-order catalogs | `query.distinct_*`, `query.order_by_*`, and `query.skip_take_*` public behavior families | Reuse catalog datasets where appropriate without importing driver harnesses; express supported plan/encoding choices through public options | Text/binary and relevant range shapes; prove exact global results and continuation semantics, not just successful query completion |
| Vector, full-text, ranked/hybrid search: `tests/emulator_tests/cosmos_vector_query.rs`; ranked-search cases in `tests/live_tests/cosmos_query.rs` | `search.*` for ranking, filtering, policy validation, and paged results | Add the specific vector/full-text/index policies and deterministic search datasets; validate account feature prerequisites when required | Only positively qualified accounts; verify ranking and payloads against the existing expectations; missing required setup fails |
| Incremental/full-fidelity change feed, starts, idle checkpoints, HPK prefixes, and resumes: `tests/emulator_tests/cosmos_change_feed.rs`, `tests/live_tests/cosmos_change_feed.rs`; change-feed E2E modules | `change_feed.*`, preserving start mode, checkpoint precedence, ordering, resume, and deletes | Add feed-mode/container-policy fixture settings and narrowly scoped propagation/age barriers; preserve fail-closed full-fidelity metadata | Compatible key cells, plus explicitly qualified full-fidelity accounts; validate exact changes/checkpoints across page and process-reader recreation boundaries |
| Query/feed/session survival across service split: every module in `tests/split_tests` except the merge module | Extend existing split prototype into query snapshot, DISTINCT, ORDER BY, skip/take, feed, and session families | Reuse throughput/topology polling; add a separate split-only capability only when migrating a scenario to the fixed split account | Fixed split account for split-only contracts; verified merge cell for combined `SimpleSplitMerge`; preserve exact range and checkpoint assertions |
| Partition merge: `tests/split_tests/cosmos_partition_merge.rs` | Extend existing merge prototype with routing, queries, and point-in-time feed continuity | Reuse the preview ARM merge path and dedicated-throughput adapter; add only scenario-specific fixture metadata | Existing federated merge account; prove exactly two starting ranges and one final range, with preserved data/continuation behavior |
| Regional routing, retry eligibility, throttling, write timeout ambiguity, and exclusions: `tests/multi_write_tests`; SDK fault-injection modules; driver multi-write/multi-region failover cases | `resilience.*` and `routing.*` public contracts, retaining operation-specific retry/no-retry distinctions | Reuse client fault injection and transport observation; add specific public client/operation options where needed; never replay the whole spec | Existing `MultiRead`/`MultiWrite` cells; assert contacted regions, attempt order/count, terminal response, and final item state |
| Hedging, deadlines, failback, and topology refresh on service substatus: driver `tests/multi_region_tests`, `hub_region_caching.rs`; resilience E2E modules | `resilience.hedge_*`, deadline/failback, and publicly observable refresh/recovery families | Reuse regional readiness and clean clients; add fault sequences and bounded scenario synchronization without hidden spec retries | Existing multi-region cells; prove overlapping or suppressed requests, cancellation/deadline behavior, and recovery through `HttpTap` |
| Account consistency and explicit sessions: E2E consistency modules; `tests/split_tests/cosmos_session_split.rs`; live-capable session comparisons | `consistency.*` for account defaults, request overrides, token scope, and feed/session semantics | Treat consistency as validated account metadata, not a topology profile; add only session-specific fixture/options helpers | Existing Eventual/Session/Strong cells; qualify live comparison cases by actual supported account behavior, not emulator-only deterministic replication controls |
| Entra, key variants, and local-auth-disabled behavior: `tests/emulator_tests/cosmos_aad.rs`; fixed catalog secondary-key metadata; existing AAD matrices | `authentication.*` public data-access and management contracts | Add per-spec credential selection only when migrating a variant; retain keys as secrets in memory; no `listKeys` or key fallback for Entra | Existing federated cells and explicitly selected fixed key variants; prove successful access with the intended auth path and expected rejections |
| Binary encoding and Gateway V2: `tests/binary_encoding_tests`, `binary_roundtrip_fuzzer.rs`, `tests/gateway_v2_tests/gateway_v2_e2e.rs`; driver Gateway V2 pipeline tests | `encoding.*` and `transport.*` deterministic normative cases; retain fuzzing as a complementary tool | Extend public encoding overrides/evidence as needed; borrow exact external HPK prefix-feed fixtures through environment references, never delete them | Existing binary and both Gateway V2 cells; verify actual negotiated transport/encoding and wide-number fidelity, not client configuration alone |
| Backup endpoints, bootstrap, proxies, telemetry/handlers, and response/error diagnostics: SDK emulator modules and E2E bootstrap/diagnostic modules | `bootstrap.*`, `telemetry.*`, and public response/error contracts | Add public option/handler injection only where required; isolate proxy setup in backend infrastructure if Rust cannot own it | Suitable existing cells; assert public outcomes and HTTP evidence; diagnostic assertions may supplement but never replace that evidence |
| Partition-key delete: `tests/live_tests/cosmos_items.rs` | `items.delete_partition_*` with acceptance, readiness, and unknown-outcome contracts | Add an observed prerequisite and fixture-age/readiness contract alongside the migration; do not blanket-sleep every container or replay ambiguous deletes | Explicitly enabled fixed account only; preserve five-minute readiness and bounded feature-disabled retry semantics from the existing case |
| DTX local live comparisons: `tests/in_memory_emulator_tests/dtx_live_comparison.rs` | Future public DTX behavior specs once an eligible live account exists | External provisioning/allowlisting must first supply a front door serving `/operations/dtc`; then add reference-based selection and required fixtures | No existing CI cell claims this coverage; require a real eligible account and explicit parity evidence before scheduling |
| Real region outages, replication pause, arbitrary split points, and account mutation in topology E2E/parity cases | Keep deterministic emulator specs; plan live-specific coverage only where the service can satisfy the same contract | A separate dedicated-account/control-plane design is required; shared accounts must not advertise `RegionControl`, arbitrary `TopologyControl`, or `AccountIsolation` | Explicitly unsupported on current shared live accounts; never weaken assertions or substitute client-side errors for an actual outage |
| Driver-only cache, planner, codec, and internal-state assertions across driver integration suites | Retain internal checks in their current crates; migrate only separately identified public behavior | No driver-harness imports or SDK-internal assertions in normative spec bodies; retain codec fuzz/scenario catalogs where they test implementation internals | Record these as intentionally retained, not silently counted as migrated or as live-backend capability gaps |

### Setup ownership and scripts that remain

Rust under `cosspec/src/backend` owns account references, secret retrieval,
credential selection, metadata validation, lifecycle adaptation, readiness,
and supported split/merge orchestration. Future fixture extensions belong
there or in existing fixture/profile modules, not inside individual specs.
Continue using the unpublished `azure_data_cosmos_test` manager rather than
creating another ARM implementation.

The following script responsibilities remain deliberately outside Rust:

- Existing Bicep/resource deployment and account rotation create or qualify
  accounts and assign permissions. They are not invoked by cosspec.
- `eng/pipelines/account-provisioning` maintains fixed accounts and the shared
  Key Vault catalog. Existing deployment/rotation credentials remain separate
  from fixed key-authenticated test workers.
- `eng/pipelines/resolve-cosmos-test-account.ps1` remains for legacy consumers.
  Remove it only after its final legacy consumer is retired; cosspec does not
  call it or depend on its synthesized connection string.
- `eng/scripts/Invoke-CosmosSpecTests.ps1` remains thin backend-selection,
  exit-status, and artifact glue. The matrices under `cosspec/pipelines`
  select dedicated rows in the existing package-test jobs. Matrix-gated Cosmos
  setup hooks launch offline specs once; fixed-account pre-test setup launches
  live specs without depending on the legacy test inventory. Windows
  installation, startup/readiness, and guarded emulator shutdown remain
  PowerShell using existing emulator tooling.
- Azure CLI remains the transport used by the shared Resource Manager helper.
  Replacing it is a separate engineering choice, not a prerequisite for
  scenario migration.

No script writes secrets into TOML, generated configuration, command arguments,
or artifacts. Fixed workers consume the secret catalog in their test
environment; local Rust reads its Key Vault reference. Federated workers use
their deployment identity and never silently substitute an available key.

### Phased milestones and acceptance

| Milestone | Work and dependencies | Exit criteria |
| --- | --- | --- |
| Foundation | The prototype infrastructure described above; retain every existing test and legacy matrix cell; add three independent cosspec scenarios | Offline build/tests/lints/docs pass; configs reject inline keys; malformed sources fail without payload disclosure; legacy matrices retain original axes and selection; dedicated matrices select only their intended OS/backend |
| Live qualification | First qualify basic operations using catalog/Key Vault access; then add dedicated scenarios for required auth, transport, consistency, and topology coverage | Basic-operations job executes its six eligible SingleRegion prototype trials; later scenarios prove all 16 baseline trials across three Session profiles, both split/merge trials in a verified merge cell, ARM provisioning without keys, and actual Gateway V2 traffic before claiming that broader parity |
| Lifecycle and item parity | Depends on live qualification; begin with resource, item, patch, batch, and HPK rows | Each migrated legacy case maps to explicit specs, equivalent assertions/datasets, and the same compatible account cells; partial failure and cleanup paths are evidenced |
| Query and feed parity | Depends on required lifecycle/profile extensions; can proceed independently from resilience migrations | General, ranked, DISTINCT/order/skip-take, and feed contracts retain exact result/checkpoint behavior; split/merge cases preserve topology and continuation evidence |
| Auth, transport, and resilience parity | Depends on qualified dedicated auth/topology scenarios and required public option hooks | Retry/no-retry, hedging/deadline, consistency/session, Entra/key, and binary/Gateway V2 contracts have transport-backed evidence in every required dedicated scenario |
| Qualified preview scenarios | Depends on explicit external account features and the earlier fixture work | Full-fidelity and partition-key-delete prerequisites fail closed; borrowed fixtures remain unchanged outside owned data; DTX and real-outage coverage are not claimed without their separate prerequisites |
| Retirement by area | Depends on the relevant parity milestone, reviewed case mappings, dedicated scenario scheduling, and live manifests | Separate reviewed changes may remove superseded legacy cases only after equivalent dedicated coverage exists; removing them cannot remove cosspec invocation or reduce required account-cell coverage |

Each migration PR should include a small case ledger: legacy target/case,
destination spec IDs, preserved assertions, dataset/fixture requirements,
required profile/capabilities/consistency/auth/transport, retained internal-only
checks, and manifest evidence. Inventory the actual per-case cfg gates and
feature requirements; an integration target named `emulator` is not proof
that all its cases are emulator-only. Conversely, an in-memory comparison
module is not proof that its optional live path runs in CI.

For CI acceptance, inspect the three dedicated scenarios and their generated
workers. In-memory runs every profile only on Ubuntu; the public emulator runs
only on Windows, with no additional in-memory trials. Live basic operations
runs only on Ubuntu in internal CI and only against its assigned Session
`SingleRegion` binding, with six runnable prototype trials. Verify that
`RunLiveTests=true`, scheduled runs, and weekly builds each enable the live
cosspec job independently. An ordinary run with the flag false must omit it.
Other services and all legacy workers must not invoke cosspec.
Future registered specs enter compatible dedicated scenarios automatically
when their group is selected. New groups enter the unfiltered in-memory and
emulator runs automatically and require updating the live matrix.
Preserve visible capability skips and known issues; do not globally enable
strict capability mode to conceal unsupported shared-account controls.
A configured live cell executing zero eligible specs fails.

Capture a separate manifest/artifact per worker and attempt, including after
spec failures. CI keeps every run in `target/cosspec-results/<run-id>` without
pruning. Cosmos package cleanup and the launcher failure path publish each run
once, including partial results, with job/attempt/run-specific artifact names.
Require no secrets in configuration, commands, manifests, or
logs, no unexpected backend/profile selection, and correct cleanup or explicit
`--no-cleanup`. A cosspec failure must fail its own job without preventing
unrelated legacy jobs. Verify the launcher does not inspect legacy targets or
E2E scenario catalogs. Live setup and cleanup failures are failed validation,
not scenario parity. The planning milestone can be complete while account-backed
qualification remains blocked by missing access; broader auth/topology coverage
requires additional dedicated jobs before the corresponding legacy retirement.

## Open questions

- Should strict mode be a single environment variable or a per-cell allow
  list of capabilities that may be skipped?
- Should a live `SharedContainer` be reused across runs, identified by a
  dataset fingerprint, to save seeding time?
- Should write failover and replication pause be backend demands or
  account-level operations?
- Should spec IDs be frozen in a lock file so that renames require explicit
  acknowledgement?
- How should compile-fail tests for `#[spec_test]` diagnostics be added
  without a new `trybuild` dependency?

## Related documents

- Functional E2E testing: `specs/0028-functional-e2e-testing.md`
- In-memory emulator: `specs/0021-in-memory-emulator.md`
- Hosted emulator: `specs/0027-hosted-emulator.md`
- Fault injection: `specs/0024-fault-injection.md`
- Cross-region hedging: `specs/0009-cross-region-hedging.md`
- Feed operations and dataflow: `specs/0012-feed-operations-and-dataflow.md`
