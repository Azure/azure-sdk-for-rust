# Release History

## 1.2.0-beta.2 (Unreleased)

### Features Added

### Breaking Changes

### Bugs Fixed

### Other Changes

## 1.2.0-beta.1 (Unreleased)

### Features Added

### Breaking Changes

### Bugs Fixed

### Other Changes

## 1.1.0 (2026-12-03)

### Other Changes

- Aligned the crate version with the Cosmos DB driver and client; no public API changes. ([#5696](https://github.com/Azure/azure-sdk-for-rust/pull/5696))

## 1.1.0-beta.2 (2026-11-03)

### Other Changes

- Version aligned with the Cosmos DB driver; no public API changes. ([#5555](https://github.com/Azure/azure-sdk-for-rust/pull/5555))

## 1.1.0-beta.1 (2026-10-22)

### Other Changes

- Version aligned with the Cosmos DB SDK and driver; no public API changes. ([#5509](https://github.com/Azure/azure-sdk-for-rust/pull/5509))

## 1.0.0 (2026-10-08)

### Features Added

- Added `#[option(skip)]` for internal optional state excluded from configuration views and builder setters. ([#5366](https://github.com/Azure/azure-sdk-for-rust/pull/5366))

## 1.0.0-beta.1 (2026-09-28)

### Breaking Changes

- `CosmosOptions` now propagates field-level `#[cfg]` attributes to generated builders, views, defaults, and environment-variable APIs. ([#5346](https://github.com/Azure/azure-sdk-for-rust/pull/5346))

## 0.2.0 (2026-06-19)

### Features Added

- Added an `overridable` field-level flag (`#[option(env = "...", overridable)]`) that recognizes a `{ENV}_OVERRIDE` kill-switch environment variable, generates `from_env_override()`/`from_env_override_vars()` parsing, and adds a top-priority `env_override` layer to the generated View (constructed via `new_with_override`). ([#4562](https://github.com/Azure/azure-sdk-for-rust/pull/4562))
- Added an `#[options(env_only)]` struct-level mode to `CosmosOptions` that generates only the `from_env()`/`from_env_vars()` constructors (no View, Builder, or `Default`), allowing an existing builder-style type to double as its own environment-variable source. ([#4562](https://github.com/Azure/azure-sdk-for-rust/pull/4562))
- Added a `parser` field-level attribute (`#[option(env = "...", parser = path::to::fn)]`) to `CosmosOptions` that parses an environment variable with a custom `fn(&str) -> Option<T>` instead of `FromStr`, supporting field types without a suitable `FromStr` (such as a `Duration` read from a millisecond count). A `None` result is logged and ignored, matching the lenient built-in parsers. ([#4562](https://github.com/Azure/azure-sdk-for-rust/pull/4562))

## 0.1.0 (2026-04-09)

### Features Added

- Initial release of `azure_data_cosmos_macros` (procedural macros for the Cosmos DB SDK hierarchical configuration model). ([#3868](https://github.com/Azure/azure-sdk-for-rust/pull/3868))
