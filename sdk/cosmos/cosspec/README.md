# cosspec

`cosspec` holds the high-level specification tests for the Azure Cosmos DB
Rust SDK. Spec tests are short, backend-agnostic end-to-end tests. Each one is
a human-verifiable specification of one behavior of the SDK. This crate
contains the spec-test DSL and runner, and the specs themselves in
`tests/spec`.

This crate is test infrastructure (`publish = false`); it is not part of the
supported SDK surface. To write or review a spec, start with
[Writing and reviewing spec tests]. See [spec 0033] for the design, the full
DSL reference, and the roadmap.

## Getting started

### Prerequisites

- The Rust toolchain pinned by this repository.

No Azure resources are needed. By default, specs run against the in-process
in-memory emulator. To run them on the [Azure Cosmos DB Emulator] or on live
accounts, see [Choose backends](#choose-backends).

### Run the specs

```sh
cargo test -p cosspec --test spec
```

Standard `libtest` filters and flags apply. For example, `-- split` runs only
specs whose name contains `split`, and `-- --include-ignored` also runs
skipped specs and specs with known issues.

Select test groups with a top-level `groups` array in the config:

```toml
groups = ["items", "query"]
```

A group is the part of a spec ID before the first `.`, matched exactly.
An omitted or empty array applies no group filter. Repeat `--group` to
**replace**, not extend, the config's list; `--all` replaces it with no group
filter. `--all` and `--group` cannot be combined. Standard libtest filters
still apply within the selected groups.

```sh
cargo test -p cosspec --test spec -- --group items --group query
cargo test -p cosspec --test spec -- --config ./run.toml --all
```

Results print as a tree: backend, then spec, then service profile, with every
status in one aligned column. Each spec's
group prints once all its trials finish, so the order is stable even though
trials run in parallel. `--list`, `--format json`, `--format terse`, and
`--quiet` use the standard libtest output instead.

```text
inmemory
  query.continuation_survives_split
    SingleRegion  ok
    MultiRead     ok
emulator
  query.continuation_survives_split
    SingleRegion  skipped (emulator lacks SimpleSplitMerge)
```

| Variable | Effect |
| --- | --- |
| `AZURE_COSMOS_SPEC_PROFILES` | Comma-separated service profiles to run on every backend, such as `SingleRegion,MultiRead` |
| `AZURE_COSMOS_SPEC_STRICT` | `1` turns skips for missing capabilities into failures |

Every spec that runs writes a JSON result file. The file records whether the
spec passed, any error or panic, the resources it created or borrowed from
the pool, and every HTTP request made for it. Results go to
`target/cosspec-results/<run-id>/` unless you pass a directory:

```sh
cargo test -p cosspec --test spec -- --results-dir ./spec-results
```

Runs that use the default location keep only the 10 newest run directories
there. Pass `--no-prune` to keep them all. A `--results-dir` directory is never
pruned.

Result files also hold the `tracing` logs and spans each trial emitted. The
SDK and cosspec log at `debug` and everything else at `warn`; set `RUST_LOG`
to use a different filter. Events outside every trial, such as pooled setup
and end-of-run cleanup, go to `run-logs.json` in the run directory.

Each run directory also has a `manifest.json` that lists every trial with its
backend, service profile, status, and result file.

### Choose backends

Pass a TOML configuration file with `--config` to choose the backends and the
service profiles each one runs. Each backend has its own `[backends.<backend>]`
table with an `enabled` switch and per-profile `profiles.<Profile>` tables. Only
`inmemory` is enabled by default. Relative paths are resolved from this
directory. `configs/` has examples:

```sh
# A running Azure Cosmos DB Emulator; SingleRegion only.
cargo test -p cosspec --test spec -- --config ./configs/emulator.toml

# Live accounts, one per service profile.
cargo test -p cosspec --test spec -- --config ./configs/live.toml
```

| Backend (`[backends.<key>]`) | Profiles | Capabilities beyond the profile's |
| --- | --- | --- |
| `inmemory` (default) | All | `TopologyControl`, `SimpleSplitMerge`, `RegionControl`, `AccountIsolation` |
| `emulator` | `SingleRegion` only | None |
| `live` | Configured profiles, or the current CI account cell | `SimpleSplitMerge` only on a verified merge-enabled account with Resource Manager access |

Specs that need a capability the backend lacks are skipped. Trial names
include the backend and profile, such as `[emulator.SingleRegion]`, so
`-- emulator.` runs only the emulator's trials.

Specs never name real regions. Each service profile names its regions with
aliases: `SingleRegion` has `PrimaryReadWrite`, `MultiRead` adds
`SecondaryReadOnly`, and `MultiWrite` adds `SecondaryReadWrite`. The in-memory
emulator and the Azure Cosmos DB Emulator map them to fixed regions. Live
accounts can be in any regions. The live backend discovers their ordered
regions and validates the exact profile, write mode, and expected consistency
before running specs.

### Reuse existing live accounts

`configs/live.toml` selects the existing Session accounts by logical selector.
It contains no account names, endpoints, or secrets:

```toml
[backends.live.profiles.SingleRegion]
selector = "session-singlewrite"

[backends.live.profiles.MultiRead]
selector = "session-mr-failover"

[backends.live.profiles.MultiWrite]
selector = "session-multiwrite"
```

For local runs, sign in with a supported developer tool, such as `az login`,
and set `COSSPEC_LIVE_ACCOUNTS_SECRET_URI` to the existing catalog's HTTPS
Key Vault secret URI (`/secrets/<name>` or `/secrets/<name>/<version>`).
Your identity needs permission to read that secret. Rust retrieves it with
the registry-published `azure_security_keyvault_secrets` client; no resolver
script or local secret file is needed.

```sh
export COSSPEC_LIVE_ACCOUNTS_SECRET_URI='https://<vault>.vault.azure.net/secrets/<catalog-secret>'
cargo test -p cosspec --all-features --test spec -- \
  --config "$PWD/sdk/cosmos/cosspec/configs/live.toml"
```

An injected `COSMOS_TEST_ACCOUNTS_JSON` takes precedence over Key Vault.
A present but invalid catalog fails; it never falls back to another source.
Override the environment-variable names through `[backends.live.catalog]`
(`environment` and `key_vault_secret_uri_env`). Never put catalog payloads,
account keys, or connection strings in TOML. Inline keys are rejected.

For a separate development account, explicit profiles support `endpoint_env`,
`auth = { kind = "key", key_env = "MY_COSMOS_KEY" }`, and a `regions` map.
Entra profiles use `auth = { kind = "entra" }` and require runtime
`COSMOS_SUBSCRIPTION_ID`, `COSMOS_RESOURCE_GROUP`, and `COSMOS_ACCOUNT_NAME`
for Resource Manager provisioning. `COSMOS_LOCATION` and
`COSMOS_RESOURCE_MANAGER_URL` are optional. No keys are used as an Entra
fallback. Azure CLI must be installed for management operations.

The existing deployment tooling remains responsible for creating/rotating
accounts. cosspec does not maintain a separate account fleet.

The backend creates unique `spec-<UUIDv7>` resources, not the catalog's shared
database or external Gateway V2 containers. It waits for data-plane visibility
and seeded data in each promised region, using bounded setup polling and
harness-labeled transport evidence. Specs are never retried as a whole.
Shared accounts provide neither real region-outage control, arbitrary
topology control, nor account isolation.

Only a verified merge-enabled account with Resource Manager access provides
`SimpleSplitMerge`; the basic-operations CI account does not.
It verifies account enablement, provisions dedicated throughput, raises it to
13,000 RU/s for an exact one-to-two split, and lowers it to 4,000 RU/s before
the preview ARM merge and exact two-to-one convergence. These operations can
take substantially longer than ordinary specs and incur throughput charges.

To inspect what a run created, pass `--no-cleanup`. The run then deletes
nothing: not spec resources, not its pooled databases, and not leftovers from
earlier runs. It prints the kept pooled databases when it ends, and each result
file lists the spec's resources:

```sh
cargo test -p cosspec --test spec -- --config ./configs/emulator.toml --no-cleanup
```

Each run deletes exclusive resources after their spec and pooled databases
when the run ends, including after spec failures. Runs share accounts, not
databases or containers; shared containers are shared only within one run.
Before creating a cell database, every backend also sweeps `spec-<UUIDv7>`
databases older than 24 hours. This recovers leftovers from interrupted runs
or failed cleanup without touching younger or unrelated databases.
`--no-cleanup` skips both the startup sweep and the run's own cleanup.
Cleanup failures fail the run; pooled cleanup failures also appear
in `manifest.json` as `cleanup_error`.
Account-resolution failures also produce a manifest with `setup_error`,
without recording the secret catalog payload.

### Run in CI

Only `sdk/cosmos/ci.yml` enables these dedicated jobs. Their matrices are under
`sdk/cosmos/cosspec/pipelines/`, and all use stable Rust. The offline scenarios
use `MatrixConfigs`; live uses `FixedAccountMatrixConfigs`. No shared pipeline
template extensions are needed.
They appear as standard `Test` jobs with `cosspec_*` in the matrix leg name.

| Job | Agent | Backend and account | When |
| --- | --- | --- | --- |
| `cosspec - inmemory` | Ubuntu | In-memory, all service profiles | Normal Cosmos CI |
| `cosspec - emulator` | Windows | Public emulator, `SingleRegion` only | Normal Cosmos CI |
| `cosspec - live - basic operations` | Ubuntu | Existing `session-singlewrite` catalog account, `SingleRegion`, Session, key auth | Internal CI with `RunLiveTests=true`, a scheduled run, or a weekly build |

The launcher runs all cosspec unit tests and documentation tests. In-memory
and public-emulator specs have no group filter. The live basic-operations
matrix lists `framework,items,query,resilience` in `COSSPEC_TEST_GROUPS`, which
the launcher converts to repeated `--group` arguments. This selects every
current group without a per-test allowlist. Specs run only on the selected backend,
subject to their profile/capability declarations and known issues. The Windows
job starts the public emulator, verifies readiness, uses
`configs/emulator-only.toml`, and stops it afterwards only if that job started
it. The local `configs/emulator.toml` still enables both emulator backends.

The live job uses `configs/live-job.toml` and receives the secret catalog only
in its pre-test task. Rust resolves the logical selector without the legacy account
resolver, an Azure deployment, or a service connection. Current-job mode rejects
profile/name/skip/ignored filters, and zero runnable specs fails the run.
Unsupported capabilities remain visible skips; split/merge, multi-region,
Entra, and Gateway V2 live coverage require additional dedicated scenarios.
The [live pipeline guide] describes the CI wiring.

The cosspec live job shares the existing live-stage policy: explicit
`RunLiveTests=true`, scheduled runs, or weekly builds. The standard package-test
jobs launch cosspec only when the matrix sets `COSSPEC_BACKEND`: offline specs run
once from Cosmos package setup, while live specs run in fixed-account pre-test
setup. These new rows also run the normal SDK package checks, without legacy
account-backed tests. Existing matrix rows never invoke cosspec.
Adding a compatible registered spec automatically
includes it in the dedicated suite if its group is selected, independently
of legacy test inventory. New groups require updating the live matrix;
the other two jobs include them automatically.
A test failure fails its dedicated job without blocking unrelated legacy jobs.
CI keeps every run under `target/cosspec-results/<run-id>` without pruning.
Cosmos test cleanup and the launcher's `finally` block publish each run,
including failed or partial runs, as
`cosspec-results-<job>-<attempt>-<run-id>`. Publication is deduplicated across
package cleanups and pipeline tasks.

To run the same launcher locally, use
`pwsh sdk/cosmos/eng/scripts/Invoke-CosmosSpecTests.ps1 -Backend inmemory`
from the repository root. The emulator backend requires a running emulator;
live requires the account-source environment references described above.

## Key concepts

- **Spec**: an `async fn` marked `#[spec_test]` whose doc comment states the
  behavior and whose body demonstrates it.
- **Service profile**: an account shape (`SingleRegion`, `MultiRead`, or
  `MultiWrite`). Each spec runs once per selected profile.
- **Backend**: where specs run: the in-memory emulator, the Azure Cosmos DB
  Emulator, or live accounts. A run can use several.
- **Capability**: something a backend can do, such as `SimpleSplitMerge`. A
  spec declares the capabilities it needs with `#[requires(..)]`. Specs that
  need a missing capability are skipped. A spec that uses a capability it
  didn't declare fails.
- **Injectables**: `SharedContainer`, `ExclusiveContainer`,
  `ExclusiveDatabase`, `ExclusiveAccount`, and `HttpTap` parameters are
  provisioned by the framework and cleaned up after the spec.

## Examples

### Write a spec

```rust ignore
use cosspec::{spec_test, testdata::Item, SharedContainer, SpecResult};

/// A point read returns the stored item unchanged.
#[spec_test]
pub async fn point_read_returns_stored_item(
    #[profile(basic_items)] container: SharedContainer,
) -> SpecResult {
    let expected = container.dataset().get("item-07");

    let response = container
        .client()
        .read_item(expected.partition_key(), &expected.id, None)
        .await?;

    assert_eq!(response.into_model::<Item>()?, expected);
    Ok(())
}
```

Add the spec to a module under `tests/spec`. `#[spec_test]` registers it, so
it runs on every selected backend and service profile without further setup.

## Troubleshooting

### General

- If a spec fails with `InvalidConfiguration`, it called a method that needs a
  capability it didn't declare. Add the capability to `#[requires(..)]`.
- If a spec fails after writing to a `SharedContainer`, use an
  `ExclusiveContainer` for specs that write.
- To see why a spec failed, open its result file. `error` is the spec body's
  failure and `teardown_error` is a cleanup failure. In `http`, requests
  labeled `spec` came from the spec's clients and requests labeled `harness`
  came from the framework's setup and teardown. Each exchange includes up to
  4 KiB of its request and response bodies, as `text` or, for binary bodies,
  `base64`. `logs` holds the trial's `tracing` events; for more detail, rerun
  with `RUST_LOG`, such as `RUST_LOG=azure_data_cosmos=trace`.
- If an `emulator` trial fails with `error sending request`, check that the
  emulator is running and reachable at the configured `endpoint`.
- If live setup reports a missing reference, supply the named environment
  variable securely. Catalog-backed local runs need the Key Vault reference
  and developer sign-in; current-job mode needs its declared matrix inputs.

## Contributing

See the [CONTRIBUTING.md] for details on building, testing, and contributing to these libraries.

This project welcomes contributions and suggestions. Most contributions require you to agree to a Contributor License Agreement (CLA) declaring that you have the right to, and actually do, grant us the rights to use your contribution. For details, visit <https://opensource.microsoft.com/cla/>.

When you submit a pull request, a CLA-bot will automatically determine whether you need to provide a CLA and decorate the PR appropriately (e.g., label, comment). Simply follow the instructions provided by the bot. You will only need to do this once across all repos using our CLA.

This project has adopted the [Microsoft Open Source Code of Conduct]. For more information see the [Code of Conduct FAQ] or contact <opencode@microsoft.com> with any additional questions or comments.

<!-- LINKS -->
[CONTRIBUTING.md]: https://github.com/Azure/azure-sdk-for-rust/blob/main/CONTRIBUTING.md
[Microsoft Open Source Code of Conduct]: https://opensource.microsoft.com/codeofconduct/
[Code of Conduct FAQ]: https://opensource.microsoft.com/codeofconduct/faq/
[Azure Cosmos DB Emulator]: https://learn.microsoft.com/azure/cosmos-db/emulator
[spec 0033]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0033-cosmos-spec-tests.md
[Writing and reviewing spec tests]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/SpecTests.md
[live pipeline guide]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/eng/pipelines/README.md#dedicated-cosspec-jobs
