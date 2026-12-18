# ADR-0017 - Native ABI evolution

**Status:** Approved (approval takes effect when this PR is merged)
**Date:** 2026-12-09

## Context

ADR-0005 (`adrs/0005-flat-native-abi-data-model.md`) requires ABI evolution
to preserve record-layout and discriminant compatibility. The native driver
has published pre-1.0 releases, but its release policy permits breaking ABI
changes in a pre-1.0 minor release. Hosts need a reliable version boundary to
avoid using incompatible layouts.

## Decision

This ADR supersedes only ADR-0005's ABI evolution consequence. Its flat-data
and ownership model remains in effect.

Before `1.0.0`, a native minor release may break published record layouts,
discriminants, symbols, signatures, or ownership contracts. Patch releases
must preserve the ABI. Document each host-visible break in the changelog.

Hosts must verify the exact native version selected by their bindings before
calling layout-sensitive entry points. Dynamically loading hosts check
`cosmos_version()` before initialization; bundled or statically linked hosts
validate the selected release during the build.

From `1.0.0`, releases preserve ABI compatibility within a major version:
minor releases are additive and patches preserve the ABI. Breaking changes
require a major release.

## Alternatives considered

- **Retain versioned `_v2` and `_v3` records.** Rejected as a general
  requirement before 1.0 because maintaining parallel layouts and exports
  adds permanent complexity when a minor release can mark the break.
- **Require `struct_size` or version headers on records.** Rejected as a
  general requirement before 1.0 because they add per-record evolution
  machinery rather than using the native release boundary.

## Consequences

Hosts must update and validate their bindings when adopting an incompatible
pre-1.0 minor release. The native version, generated header, and changelog
must identify the same release. The flat-data model and its ownership
requirements continue to apply.

## Authoritative references

- Flat native ABI data model (`adrs/0005-flat-native-abi-data-model.md`)
- Native wrapper specification (`specs/0019-native-wrapper.md`)
- Native versioning policy (`sdk/cosmos/azure_data_cosmos_driver_native/docs/NATIVE_VERSIONING_AND_RELEASES.md`)
