<!--
Copyright (c) Microsoft Corporation. All rights reserved.
Licensed under the MIT License.
-->
<!-- cSpell:ignore syso -->

# Go native driver build pipeline

This folder contains the scripts and Azure DevOps pipeline definition that build
the Cosmos Rust native driver for Go. The output is a static Rust library named
`libazurecosmosdriver.a`, together with the C header and release evidence needed
to review where the library came from.

The production pipeline extends the repository's official 1ES wrapper and is
registered for manual internal runs rather than automatic CI. A successful
manual annotated native-package tag build can open a draft pull request in
`Azure/azure-cosmos-driver`.

Production jobs install the centrally pinned Microsoft Rust toolchain from
`eng/templates/ms-rust-toolchain.toml` through the internal `RustInstaller@1`
feed. The native build invokes Cargo and rustc with the explicit pinned
toolchain selector, compares its sysroot and version identities with the
compiler and Cargo binaries under the `RUST_BIN_PATH` reported by
`RustInstaller@1`, and rejects an upstream compiler, a different or unpinned
channel, and targets that `msrustup` cannot install. Each matrix job validates
its target against the centralized list and passes only that target to
`RustInstaller@1`; it does not attempt to install targets assigned to other
operating systems.

## Configured release matrix

The Microsoft Rust policy applies to the five targets that the `ms-prod-1.95`
channel can build today. Windows AMD64 (GNU) is deferred and is not part of
the active release matrix (see [Deferred targets](#deferred-targets)).

| OS and architecture | Rust target | Observed `ms-prod-1.95` status |
| --- | --- | --- |
| Linux AMD64 (glibc) | `x86_64-unknown-linux-gnu` | Available: installation reached build validation |
| Linux ARM64 (glibc) | `aarch64-unknown-linux-gnu` | Available: installation reached build validation |
| Linux AMD64 (musl) | `x86_64-unknown-linux-musl` | Available: installation reached build validation |
| Linux ARM64 (musl) | `aarch64-unknown-linux-musl` | Available: installation reached build validation |
| macOS ARM64 | `aarch64-apple-darwin` | Available: installation reached build validation |

These observations come from internal pipeline runs with RustInstaller 1.0.92
and Microsoft Rust package `1.95.0-ms-20260618.5`. The five available targets
still require a fresh end-to-end run after the toolchain identity fixes in this
pull request.

### Deferred targets

| OS and architecture | Rust target | Reason deferred |
| --- | --- | --- |
| Windows AMD64 (GNU) | `x86_64-pc-windows-gnu` | Unavailable: the `ms-prod` feed does not publish `rust.std` for the GNU/MinGW Windows target, so `RustInstaller@1` fails before the build script runs |

Windows AMD64 GNU is the target the downstream Go cgo consumer requires (cgo
uses the GCC/MinGW toolchain on Windows and links the static `.a` produced here).
Because the `ms-prod` channel is MSVC-only today, this target is temporarily
removed from `build-matrix.json` and `eng/templates/ms-rust-toolchain.toml`
rather than left in place to fail closed on every release. The deferred target
object is preserved under `_windows_deferred_comment` in `build-matrix.json` so
it can be restored verbatim once a path is agreed. Restoring it requires one of:

1. Microsoft Rust publishing `rust.std` for `x86_64-pc-windows-gnu`.
2. An explicitly approved Windows-only upstream `rustup` exception.
3. Moving the Windows target to MSVC and absorbing the additional
   DLL/runtime-loading complexity in the downstream Go layer.

Windows ARM64 MSVC (`aarch64-pc-windows-msvc`) is separate work tracked by
[#5235](https://github.com/Azure/azure-sdk-for-rust/issues/5235). It does not
replace or establish support for Windows AMD64 GNU. Intel macOS and dynamic
libraries for .NET, Java, and Python remain outside the release matrix.

## Files

| File | Purpose |
| ---- | ------- |
| `build-matrix.json` | Lists supported Rust targets and their Go module paths. |
| `../../../../eng/templates/ms-rust-toolchain.toml` | Pins the Microsoft Rust release channel and required Rust targets. |
| `../../../../eng/pipelines/templates/steps/use-ms-rust.yml` | Provides the opt-in internal Microsoft Rust installer path without changing ordinary Rust jobs. |
| `New-NativeJobMatrix.ps1` | Converts the canonical target list into the standard Azure Pipelines matrix-generator format. |
| `Build-NativeMatrix.ps1` | Verifies Microsoft Rust, builds each static library, and writes schema 4 release metadata. |
| `Test-NativeLink.ps1` | Cross-links a minimal Go/cgo program against each target archive before publication. |
| `New-NativeDriverSbom.ps1` | Writes an SPDX 2.3 inventory of Cargo runtime candidates and identified Rust toolchain components, cross-checked against the target archive. |
| `Test-NativeRelease.ps1` | Validates version agreement, the annotated source tag, and pre-1.0 patch FFI compatibility. |
| `New-GoModules.ps1` | Creates the `Azure/azure-cosmos-driver` directory layout, Go module files, cgo linker files, headers, and static libraries. |
| `Test-GoModuleConsumer.ps1` | Builds direct and vendored Go consumers that call `cosmos_version()` from a generated host module. |
| `Prepare-GoDriverPullRequest.ps1` | Verifies the artifact, synchronizes the downstream generated roots, validates the Go modules, and stages the changes. |
| `tests/New-GoModules.Tests.ps1` | Verifies that Go module generation rejects mixed, mislabeled, or modified target artifacts. |
| `tests/New-NativeDriverSbom.Tests.ps1` | Verifies component SBOM contents and rejection of archives that disagree with the Cargo graph or build metadata. |
| `tests/Prepare-GoDriverPullRequest.Tests.ps1` | Verifies that downstream synchronization removes retired generated files without modifying hand-maintained files. |
| `tests/Test-GoModuleConsumer.Tests.ps1` | Verifies direct and vendored consumer command flow and symbol-call source generation. |
| `tests/Test-NativeLink.Tests.ps1` | Verifies target metadata checks and Go link-smoke command wiring. |
| `tests/Test-NativeRelease.Tests.ps1` | Verifies version, tag, source-commit, and patch FFI release gates. |
| `Invoke-LocalSupplyChain.ps1` | Runs a local end-to-end integration test without publishing anything. |
| `native-driver.yml` | Defines the official 1ES build, Go module artifact, and downstream draft pull request. |
| `native-driver-build-job.yml` | Runs one generated target row with the appropriate pool, image, Rust setup, and linker. |
| `../docs/NATIVE_SUPPLY_CHAIN.md` | Explains how the artifacts are built and verified. |
| `../docs/NATIVE_VERSIONING_AND_RELEASES.md` | Defines native SemVer, FFI compatibility, release identity, and host-SDK propagation. |
| `../docs/RELEASE_GUIDE.md` | Provides the operator runbook for tagging and publishing a native release. |

## Production flow

```text
Annotated azure_data_cosmos_driver_native@X.Y.Z source tag
    |
    v
Validate version, changelog, source commit, and pre-1.0 patch FFI
    |
    v
Generate jobs from build-matrix.json using the shared matrix infrastructure
    |
    v
Build one static library for each supported target
    |
    v
Publish each target through the official 1ES template with its standard SBOM
    |
    v
Generate and test the Go modules
    |
    v
Build direct and vendored Linux AMD64 consumers
    |
    v
Publish the azure-cosmos-driver-modules pipeline artifact
    |
    v
Verify the downloaded artifact and generated paths
    |
    v
Open a draft pull request in Azure/azure-cosmos-driver
    |
    v
GitHub code-owner review and approval
```

The official 1ES template is the governed build and provenance boundary. The
pipeline uses the repository's standard `1ES.PublishPipelineArtifact@1` wrapper
with SBOM generation enabled rather than implementing a second, pipeline-local
signature verifier.

Each target artifact includes schema 4 metadata with the selected toolchain
manager, pinned Microsoft Rust channel, exact RustInstaller package, manager and
Cargo versions, invoked and installer compiler paths, selected sysroot,
complete `rustc -Vv` output and compiler commit, target triple, and linker
command, resolved path, and version output. `New-GoModules.ps1` rejects missing
or mixed toolchain identities before writing `provenance.json`. The
link smoke test remains toolchain-neutral so third-party builds can validate
compatible artifacts; the Microsoft Rust policy applies only at the governed
production build and publication boundaries.

The native-driver pipeline is not part of the automatic pull-request pipeline.
Authorized reviewers can use `/azp run` on a pull request to validate it. Final
publication requires a separate manual run of the registered pipeline using the
immutable native release tag as the source ref. See the
[release guide](https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/azure_data_cosmos_driver_native/docs/RELEASE_GUIDE.md).

The publication stage runs only after a successful manual build of an
`azure_data_cosmos_driver_native@X.Y.Z` tag. Before building, the pipeline
requires Cargo, header, changelog, tag, and source commit identity to agree. A
pre-`1.0.0` patch release also requires the C header to match the prior release,
apart from its version macro.

The publication stage mints a short-lived Azure SDK Automation GitHub App
token, clones the downstream repository, verifies `SHA256SUMS`, excludes the
1ES `_manifest` evidence directory from payload validation, then exports only
the required signed evidence bundle: `manifest.spdx.json`,
`manifest.spdx.json.sha256`, `manifest.spdx.cose`, `manifest.cat`, `bsi.json`,
and `bsi.cose`. The downloaded pipeline artifact may contain verbose 1ES and
ESRP diagnostic logs, but the downstream staging script never copies them into
the checkout. The script rejects files outside the managed roots, runs Go
validation for each module definition and the Linux AMD64 module, and opens a
draft pull request. The target repository's branch rules require review and
code-owner approval before merge.

Internal non-PR builds use `New-GoModules.ps1 -IncludeTargetSbom`. This
requires all three documents per target. The two 1ES manifests are copied
unchanged so their hashes match the combined SBOM's external references.
`New-NativeDriverSbom.ps1` generates the third document before target
publication from the locked normal Cargo dependency graph (excluding proc
macros) and archive evidence. Missing license declarations fail generation.
`licenseConcluded` remains `NOASSERTION`: neither license clearance nor exact
linker retention can be inferred from the graph.

`-NoticeRoot` optionally supplies `<module_path>/NOTICE.txt` for every selected
module. It is not enabled by the pipeline. Either switch selects provenance
schema 3, which binds each evidence file by SHA-256. With neither switch the
exporter retains schema 2.

Each generated module has a flat native layout:

```text
<goos>/<goarch>[-musl]/
├── go.mod
├── link_<goos>_<goarch>.go
├── azurecosmosdriver.h
├── sbom.spdx.json                 (with -IncludeTargetSbom, 1ES SPDX 2.2)
├── sbom.spdx3.json                (with -IncludeTargetSbom, 1ES SPDX 3.0)
├── libazurecosmosdriver.spdx.json (with -IncludeTargetSbom, component SPDX 2.3)
├── NOTICE.txt                     (with -NoticeRoot)
└── libazurecosmosdriver.a
```

The cgo linker directive uses `-L${SRCDIR} -lazurecosmosdriver`. Keeping the
archive at the module root ensures `go mod vendor` copies it into the vendored
package. The pipeline builds both a normal local-replace consumer and a
`-mod=vendor` consumer that calls `cosmos_version()`, proving the real archive
is present and its symbol resolves in both layouts. The generator emits neither
a `.syso` copy nor a duplicate `native/` directory.

## Local integration test

Run the complete local test (defaults to the `linux-amd64-glibc` target):

```powershell
$installerPackageVersion = '<exact RUST-INSTALLER Actual value>'
$installerBinPath = '<RUST_BIN_PATH reported by RustInstaller@1>'
./Invoke-LocalSupplyChain.ps1 `
    -InstallerPackageVersion $installerPackageVersion `
    -InstallerBinPath $installerBinPath
```

The local machine must already have access to the internal Microsoft Rust feed,
and the pinned channel installed through `msrustup`. Build commands select that
channel explicitly; there is no fallback to an upstream Rust installation.

The script:

1. Builds the native libraries.
2. Applies a disposable self-signed certificate when the target emits a Windows
   DLL. Windows AMD64 is deferred, so this step is skipped for the active
   targets.
3. Generates and validates a local SPDX inventory.
4. Writes SHA256 checksums.
5. Generates the Go module and builds direct and vendored consumers.
6. Clones `Azure/azure-cosmos-driver`.
7. Creates a local branch, commit, and pull-request preview.

It never pushes the branch or opens a remote pull request. Local signatures and
SPDX files demonstrate the mechanics only; they are not Microsoft release
evidence.

The generated files are placed under:

```text
pipeline/artifacts/local-rehearsal/<timestamp>/
├── native/<target-id>/{_manifest,signing,audit,validation}/
├── azure-cosmos-driver-output/
├── azure-cosmos-driver-pr/{_manifest,linux,darwin}/
└── LOCAL_PR_PREVIEW.md
```

`pipeline/artifacts/` and `pipeline/generated/` are ignored by Git. Local test
results are not committed to the repository.

Individual steps can also be run separately:

```powershell
$installerPackageVersion = '<exact RUST-INSTALLER Actual value>'
$installerBinPath = '<RUST_BIN_PATH reported by RustInstaller@1>'

# Build one target.
./Build-NativeMatrix.ps1 `
    -TargetId linux-amd64-glibc `
    -CCompiler gcc `
    -InstallerPackageVersion $installerPackageVersion `
    -InstallerBinPath $installerBinPath

# Inspect metadata without producing native libraries.
./Build-NativeMatrix.ps1 `
    -InstallerPackageVersion $installerPackageVersion `
    -InstallerBinPath $installerBinPath `
    -SkipBuild

# Generate Go modules from previously built artifacts.
./New-GoModules.ps1
```

## Linux glibc and musl

The glibc and musl builds use separate Go module paths:

- glibc: `linux/amd64` and `linux/arm64`
- musl: `linux/amd64-musl` and `linux/arm64-musl`

Each module stores its library and header at the module root. The consuming Go
package selects the appropriate driver module, so users do not need a custom
musl build tag.

## Work still required before release

- Confirm with the central security owners that the official 1ES template is the
  approved trust boundary for these static libraries.
- Run the registered pipeline manually in the internal project and confirm that
  the five available targets complete their build and link-smoke tests after the
  toolchain identity fixes.
- Decide the Windows AMD64 GNU path before re-adding that deferred target,
  either by publishing `x86_64-pc-windows-gnu` in the pinned Microsoft Rust
  channel or by ratifying an alternate toolchain. Upstream Rust fallback is not
  permitted. See the "Deferred targets" section for the restore options.
- Confirm that the Azure SDK Automation GitHub App installation includes the
  private `Azure/azure-cosmos-driver` repository and that this pipeline may use
  the `AzureSDKEngKeyVault Secrets` service connection.
