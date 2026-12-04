# Cosmos live-test fixed accounts

This directory implements fixed, self-owned Cosmos DB accounts for the
`Cosmos_live_test` CI leg.

## Why

`Cosmos_live_test` previously deployed a fresh Cosmos account per CI run (via
`sdk/cosmos/test-resources.bicep`) into whatever Azure tenant the
`azure-sdk-tests-cosmos` service connection happened to be federated to. That
tenant is ephemeral and rotates periodically; rotating it requires recreating
the ADO service connection, which is an administrative action outside of what
a pipeline change can do on its own.

Since these are key-based tests (they don't need Entra ID / AAD), they don't
need to run against that tenant at all. Instead, `Cosmos_live_test` now runs
against a small set of **fixed accounts** that live permanently in a
separate, self-owned subscription/resource group (`sdk-ci`) that the SDK team
controls directly. Because that subscription never expires or rotates, the
account endpoints and keys - stored once in an ADO secret - keep working
indefinitely, with no per-run Azure authentication and no service-connection
dependency at all for this leg.

`Cosmos_live_test_aad` and `Cosmos_live_federated_aad` are intentionally not
fixed-account jobs. They deploy fresh accounts through `test-resources.bicep`,
set `disableLocalAuth`, and use the federated pipeline identity for both Cosmos
data-plane RBAC and ARM resource management. Thin-client/GatewayV2 legs retain
their existing configuration.

## How it fits together

1. `live-test-accounts.schema.json` defines
   the shape of a single JSON blob describing every fixed account
   (endpoint, key, consistency, region info, etc.), keyed by a logical
   **account selector**.
2. `live-test-accounts.sample.json` is a
   placeholder-filled example matching the current
   `sdk/cosmos/live-platform-matrix.json` selectors, used by the local
   resolver tests.
3. `account-provisioning/` contains the one-time /
   per-rotation script (`New-CosmosLiveTestAccounts.ps1`) that creates the
   accounts in the `sdk-ci` resource group and prints the JSON to store in
   the ADO secret. See its README for the full runbook.
4. That JSON is stored as the `rust-ci` **Key Vault secret**, which is linked
   (read-through) into the `Test Secrets for Cosmos Live Tests - user
   administered` ADO variable group (already wired into `sdk/cosmos/ci.yml`).
   Because the variable group is a KV-backed mapping, rotation happens on the
   Key Vault secret itself - editing the variable-group value in ADO has no
   effect.
5. `resolve-cosmos-test-account.ps1` is a
   cross-platform (pwsh) script that, given a selector and the JSON secret,
   resolves and exports (via Azure DevOps `##vso[task.setvariable]` logging
   commands):
   - `AZURE_COSMOS_CONNECTION_STRING` (secret - masked in logs)
   - `AZURE_COSMOS_SECONDARY_KEY` (secret, only if the account defines one)
   - `ACCOUNT_HOST`, `DATABASE_NAME`, `AZURE_COSMOS_DEFAULT_CONSISTENCY`, `COSMOS_RUSTFLAGS`
   - `AZURE_COSMOS_E2E_BACKEND`, `AZURE_COSMOS_ACCOUNT_WRITE_MODE`, `AZURE_COSMOS_ACCOUNT_MULTI_REGION`, `AZURE_COSMOS_ACCOUNT_REGIONS`, and `AZURE_COSMOS_ACCOUNT_FULL_FIDELITY_CHANGE_FEED`

   The first group matches the environment variables that
   `sdk/cosmos/test-resources.bicep` used to produce as ARM deployment
   outputs. The second group lets catalog-driven E2E setup validate that a
   selected fixed account satisfies its profile before any required scenario
   starts. The Rust client also compares the live account-properties response
   with the selected profile, so stale secret metadata cannot mask consistency,
   write-mode, or topology drift.
6. `resolve-test-account-steps.yml` is a
   reusable ADO step template that invokes the resolver script with the
   current job's `$(AccountSelector)` matrix variable.
7. `sdk/cosmos/live-platform-matrix.json` adds an `AccountSelector` string
   next to each leg's existing `ArmTemplateParameters` (left in place for
   documentation/reference, but no longer used to deploy anything for this
   leg).
8. `eng/pipelines/templates/jobs/live.tests.yml` gained a
   `DisableAzureResourceCreation` parameter that skips
   `build-test-resource-config.yml`/`deploy-test-resources.yml` (no ARM
   deployment, no tenant/service-connection auth at all) and a
   `PreTestRunSteps` hook that runs in their place.
   `eng/pipelines/templates/stages/archetype-sdk-client.yml` gained a
   `FixedAccountMatrixConfigs` parameter (a second, independent
   `LiveTestMatrixConfigs`-like list) so this only applies to the matrix
   configs that opt in. Federated AAD jobs keep deploying real ARM resources.
9. `sdk/cosmos/ci.yml` wires `Cosmos_live_test` through
   `FixedAccountMatrixConfigs` with `PreTestRunSteps` pointing at
   `resolve-test-account-steps.yml`, while the AAD matrices remain on
   `LiveTestMatrixConfigs`.

## Dedicated cosspec jobs

Only `sdk/cosmos/ci.yml` adds the dedicated cosspec matrices to the existing
`MatrixConfigs` and `FixedAccountMatrixConfigs` lists. The shared stage and job
templates are unchanged, as are existing matrix membership and account setup.
The new rows set `COSSPEC_BACKEND`; existing rows do not run cosspec.
The standard `Test` jobs identify these scenarios with `cosspec_*` matrix names.

All three matrices live under `sdk/cosmos/cosspec/pipelines/`:

| Matrix | Job | Agent | Configuration |
| --- | --- | --- | --- |
| `inmemory-matrix.json` | `cosspec - inmemory` | Ubuntu, stable Rust | Default in-memory backend, all service profiles |
| `emulator-matrix.json` | `cosspec - emulator` | Windows, stable Rust | `configs/emulator-only.toml`, public emulator only |
| `live-basic-operations-matrix.json` | `cosspec - live - basic operations` | Ubuntu, stable Rust | `configs/live-job.toml`, catalog `session-singlewrite`, `SingleRegion`, Session, key auth |

The first two jobs run in the Build stage. The live job shares the legacy
live-stage policy: the internal Public stage runs when `RunLiveTests` is true,
the run is scheduled, or the build definition name ends with `- weekly`.

The existing matrix generator creates standard package-test jobs. On the new
offline rows, Cosmos package setup invokes
`Invoke-CosmosSpecTests.ps1 -Backend <backend>` once per job. On the new live row,
the fixed-account pre-test step invokes it instead of the legacy account
resolver, in the task that receives the secret catalog. Standard SDK package
checks still run on these rows, but account-backed legacy tests stay disabled.
The launcher itself does not enumerate legacy targets or read E2E scenario
catalogs. It runs all cosspec unit and documentation tests.
In-memory and public-emulator specs are unfiltered. The live matrix sets
`COSSPEC_TEST_GROUPS` to `framework,items,query,resilience`; the launcher
passes one `--group` per comma-separated name. These are all current groups,
not a per-test allowlist. New groups must be added to this live matrix;
new specs in selected groups are included automatically.
The launcher propagates failure to its own job. Every CI backend keeps its
results in `target/cosspec-results/<run-id>`, with pruning disabled.
`Invoke-CosmosTestCleanup.ps1` publishes the runs before its cosspec early
return. The launcher also publishes from `finally`, including after spec
failures, because failed setup can prevent package cleanup from running.
Each run gets a unique `cosspec-results-<job>-<attempt>-<run-id>` artifact;
the shared publisher avoids duplicate uploads across packages and tasks.

Windows setup reuses the existing public-emulator discovery and installation
helpers, checks startup and HTTP readiness, and stops only an emulator started
by that job, including after failure. The emulator-only configuration prevents
another in-memory run in the Windows job.

The fixed-account pre-test task receives
`COSMOS_TEST_ACCOUNTS_JSON: $(rust-ci)` and dispatches to cosspec only on the new
live row; existing rows keep using the legacy resolver. The secret is not forwarded to offline
jobs, written to configuration, or passed as a command argument. Rust selects
the logical account and verifies observed topology/consistency. No service
connection, ARM deployment, or PowerShell account resolver is needed for this
key-authenticated job.

Each selected backend runs every compatible registered spec in its selected
groups (all groups when none are specified). Config files accept a top-level
`groups = ["items", "query"]`; repeated `--group` options replace it, and
`--all` removes the group filter. Current-job live
mode rejects profile/name/skip/ignored filters and fails if no specs are runnable.
The current basic-operations live account has six runnable prototype specs.
Unsupported capabilities and known issues remain visible rather than being
silently removed. Multi-region, Entra, Gateway V2, and live split/merge scenarios
need future dedicated jobs; they are not added to legacy workers. Scenario
migration and that broader live qualification remain separate work.

For local catalog retrieval, configuration, cleanup, and supported capabilities,
see the [cosspec guide](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/cosspec/README.md#reuse-existing-live-accounts).
Runs delete their own exclusive resources after each spec and pooled databases
at the end, even after spec failures. Every backend sweeps only recognized
`spec-<UUIDv7>` databases older than 24 hours before opening a cell, recovering
leftovers from interrupted runs or failed cleanup. Younger and unrelated
databases are untouched. `--no-cleanup` disables both kinds of cleanup.

## Local testing

Run the resolver's local test suite (no ADO, no Azure access required):

```powershell
pwsh sdk/cosmos/eng/pipelines/resolve-cosmos-test-account.tests.ps1
```

You can also invoke the resolver directly against the sample JSON. Dot-source
it (note the leading `.` followed by a space) so the resolved variables land
directly in your current shell instead of just being printed:

```powershell
$env:COSMOS_ACCOUNTS_LOCAL = 'true'
$env:COSMOS_ACCOUNT_SELECTOR = 'session-singlewrite'
$env:COSMOS_TEST_ACCOUNTS_JSON = Get-Content -Raw sdk/cosmos/eng/pipelines/live-test-accounts.sample.json
. ./sdk/cosmos/eng/pipelines/resolve-cosmos-test-account.ps1
```

### Live-only query tests

The SDK's `live` test target shares the integration-test framework but keeps
live-only DISTINCT coverage separate from emulator-compatible query tests.
It requires the `key_auth`, `control_plane`, and `fault_injection` features
and is ignored by default.

To run it locally, set `AZURE_COSMOS_CONNECTION_STRING` to a real account's
connection string, then run from the repository root:

```powershell
$env:AZURE_COSMOS_TEST_MODE = 'required'
$env:RUSTFLAGS = '--cfg=test_category="live"'
cargo test -p azure_data_cosmos --all-features --test live live_distinct_admission_and_per_query_options
```

The test creates and cleans up a unique database, so the account key must
permit database and container management. Explicit selection (including
`--ignored`) fails on missing/invalid connection strings, local emulator
endpoints, or `AZURE_COSMOS_TEST_MODE=skipped`; it never reports a skipped
live scenario as a pass.

The fixed-account resolver appends `test_category="live"` alongside each
account's existing category. Test setup propagates these flags before its
preconfigured-connection early return, so `Cosmos_live_test` runs this target
without changing the existing suites. Ordinary emulator, vnext, in-memory,
and codec-fuzz jobs do not use that resolver and do not enable the live gate.
Legacy ARM/AAD jobs retain their existing categories.

### Partition-key delete tests

Both `begin_delete_by_partition_key` tests skip non-emulator targets when
`AZURE_COSMOS_AUTH_MODE=aad`: the fresh accounts provisioned for AAD tests
do not enable partition-key delete. The emulator-category test still runs
against emulators with either auth mode, without an opt-in or readiness wait.
It skips all live targets, even if they opt in.

On fixed key-auth accounts, the dedicated live test checks the connection
string, target, and test mode, then skips unless
`AZURE_COSMOS_ACCOUNT_PARTITION_KEY_DELETE` is exactly `true`. Set it only
after the service enables partition-key delete; the advertised
`DeleteAllItemsByPartitionKey` capability alone is not sufficient.
Even on an enabled account, a new container may not be ready. The
test waits until the container is five minutes old, then retries only the
specific feature-disabled HTTP 400 on that same container, at 30-second
intervals. If it is still not ready at age 12 minutes, the test fails. A
timed-out request is not replayed because it might already have succeeded.

## vNext emulator conformance

`Cosmos_vnext_emulator` is a blocking, Build-only Linux matrix:
`AZURE_COSMOS_VNEXT_GATEWAY` (`v1`/`v2`) ×
`AZURE_COSMOS_VNEXT_ENCODING` (`text`/`binary`).
Tests assert actual transport and encoding, not just successful operations.
The separate in-memory parity suite uses Gateway V1 for its external baseline
in all cells; the `vnext` target verifies the selected transport.

Docker is required. Start in a fresh shell without cloud credentials,
`ACCOUNT_HOST`, non-key `AZURE_COSMOS_AUTH_MODE`, `CARGO_ENCODED_RUSTFLAGS`, or
existing test-category `RUSTFLAGS`. The helper configures local HTTPS and
emulator-only certificate handling. Run from the repository root in PowerShell 7:

```powershell
. ./sdk/cosmos/eng/scripts/CosmosVNext.ps1
try {
    Start-CosmosVNext -Gateway v1 -Encoding binary
    cargo test -p azure_data_cosmos --all-features --test vnext -- --test-threads=1
    if ($LASTEXITCODE) { throw "vNext conformance failed: $LASTEXITCODE" }
}
finally {
    Complete-CosmosVNext
}
```

Change the gateway and encoding arguments for another cell, using a fresh
shell each time. Finalize in the same PowerShell process as setup.
CI starts the emulator per crate; the crate cleanup hook collects logs and
removes it. Build or test failures can exit before that hook runs.
Setup and cleanup reject unowned containers.

For V1 regression coverage, also run the `emulator` target for
`azure_data_cosmos` and `azure_data_cosmos_driver` before finalization.

## Gateway V2 multi-range prefix change feed

The `gateway_v2_prefix_change_feed_across_physical_ranges` test exercises
hierarchical-prefix fan-out and checkpoint/resume on an **existing** topology.
It does not change throughput, seed a large dataset, or trigger a partition
split. Split-during-read recovery remains covered by the separate `split` suite.

Use an existing Gateway V2 container with MultiHash V2 partition key paths
`/tenant`, `/user`, `/device`. The selected tenant prefix must overlap at least
two physical ranges; a container having multiple ranges is not sufficient.
The test checks the actual range map and dynamically chooses two complete keys
for that tenant on distinct ranges. Missing configuration or an unsuitable
fixture fails explicitly.

Set `AZURE_COSMOS_GW_V2_ENDPOINT` and `AZURE_COSMOS_GW_V2_KEY` securely, then run
from the repository root:

```powershell
$env:AZURE_COSMOS_GW_V2_PREFIX_DATABASE = '<existing-database>'
$env:AZURE_COSMOS_GW_V2_PREFIX_CONTAINER = '<existing-container>'
$env:AZURE_COSMOS_GW_V2_PREFIX_TENANT = '<tenant-spanning-physical-ranges>'
$env:RUSTFLAGS = '--cfg=test_category="gateway_v2_prefix"'
cargo test -p azure_data_cosmos --all-features --test gateway_v2 gateway_v2_prefix_change_feed_across_physical_ranges
```

This explicit category enables the test without `--ignored`. Ordinary builds
and the general Gateway V2 categories leave it ignored because credentials
alone do not establish the required fixture. Automated execution still needs
the fixture variables and category configured in the live-test job.

Run serially for each selected tenant: no other writer or concurrent test may
use that prefix. The test starts from Now, pins every leaf before writing,
and creates two in-prefix items and an outside-prefix sentinel. It recreates
the reader from a serialized checkpoint after every page, checks exact
membership and no duplicates, verifies actual Gateway V2 transport, and deletes
only its own three items. It does not delete the fixture database or container.

For one-time fixture preparation, a live experiment reproduced a suitable
topology by creating a one-range container at 1,000 RU/s, inserting 1,024 small
items with tenant `prefix-control`, user `user-{i % 256}`, and device
`device-{i % 1024}` for `i = 0..1023`, then raising throughput to 13,000 RU/s.
Each item had a unique ID and 4,096 characters of padding excluded from
indexing, totaling about 4 MB. A boundary inside that tenant appeared after
approximately 5.5-6 minutes. Split timing and placement are not guaranteed:
always verify the actual prefix overlap before retaining a reusable fixture.
Provisioning is separate from routine test execution; scale down or delete
temporary fixtures when they are no longer needed.

## Adding or rotating an account

See `account-provisioning/README.md`.

## What this does *not* solve

This mechanism only covers **key-based** tests. The fixed-account job generator
explicitly sets `UseFederatedAuth: false`, so it cannot run the AAD integration,
binary round-trip, or partition-merge legs. Those jobs require a real Entra ID
identity and remain on the per-run ARM path through the
`azure-sdk-tests-cosmos` service connection. Partition merge additionally
requires a preview-enabled account and an ARM token for the merge operation,
which is why it is not assigned to a fixed account.
