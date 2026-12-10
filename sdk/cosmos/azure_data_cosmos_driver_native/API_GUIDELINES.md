<!--
Copyright (c) Microsoft Corporation. All rights reserved.
Licensed under the MIT License.
-->

# Native Cosmos public API guidelines

These guidelines apply to new and changed public APIs of the native Cosmos
driver. They supplement the Cosmos instructions and the authoritative
[native wrapper specification][native-spec], [async invocation specification][async-spec],
and [flat ABI decision][flat-abi]. Where they conflict, follow the applicable
parent instructions and decisions.

## ABI and ownership

- Use flat C-compatible records, scalars, and pointer/length arrays for data;
  reserve opaque handles for live state or values that cannot safely round-trip
  as bytes. Validate and copy borrowed input before returning. Document output
  ownership, borrowed field lifetimes, and the matching free operation.
- Avoid per-field or per-element FFI calls when a complete Rust-owned result
  can cross the boundary as one unit. Hosts copy the result and free its owner.
  Async submission and completion still follow the existing queue contract.
- Preserve existing layouts, discriminants, and ownership contracts as required
  by the [ABI evolution decision][abi-evolution]. Assess and document compatibility before
  changing a published interface; a pre-adoption decision for a particular
  change is not a general exemption from future compatibility requirements.
- Use the shared packed status/substatus taxonomy and retain available rich
  errors and diagnostics. Do not let a panic unwind across the C boundary.

## API shape and options

- Prefer operation-specific inputs and avoid convenience exports that merely
  duplicate another configuration path. Put settings on the appropriate
  options type and use explicit enums when optional values would be ambiguous.
- Prefer zero-initialized configuration and NULL for inherited driver defaults
  when the record supports it; avoid constructors that only supply defaults.
  Document exceptions and preserve the distinction between unset and explicit
  zero or false. Some existing operation options require their default helper
  for negative sentinel values.
- Use one canonical representation for each setting and preserve applicable
  operation, account, runtime, and environment precedence. Exact operation
  durations belong on `cosmos_operation_options_t`, including when runtime or
  client defaults reference that record. Do not introduce a one-off timeout
  without a coherent policy for the related operations.
- Align wrapper concepts with the driver without duplicating equivalent
  semantics. This does not authorize exposing driver models from the supported
  Rust SDK; those boundaries normally require separate models and adapters.
  [Layering decision][layering].

## Maintenance

- Keep substatus constants in numeric order and update the changelog accurately
  when public behavior changes.
- Keep implementation modules focused and avoid unnecessary duplication between
  feature-gated paths.

[native-spec]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0019-native-wrapper.md
[async-spec]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0020-native-async-invocation.md
[flat-abi]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/adrs/0005-flat-native-abi-data-model.md
[abi-evolution]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/adrs/0017-native-abi-evolution.md
[layering]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/adrs/0002-schema-agnostic-driver-boundary.md
