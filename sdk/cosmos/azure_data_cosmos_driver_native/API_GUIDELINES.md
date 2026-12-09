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
  [Review example][review-list]
- Preserve existing layouts, discriminants, and ownership contracts as required
  by the applicable ABI decision. Assess and document compatibility before
  changing a published interface; a pre-adoption decision for a particular
  change is not a general exemption from future compatibility requirements.
- Use the shared packed status/substatus taxonomy and retain available rich
  errors and diagnostics. Do not let a panic unwind across the C boundary.

## API shape and options

- Prefer operation-specific inputs and avoid convenience exports that merely
  duplicate another configuration path. Put settings on the appropriate
  options type and use explicit enums when optional values would be ambiguous.
  [Review examples][review-shortcut], [operation scope][review-scope],
  [option placement][review-options], and [enum][review-enum]
- Prefer zero-initialized configuration and NULL for inherited driver defaults
  when the record supports it; avoid constructors that only supply defaults.
  Document exceptions and preserve the distinction between unset and explicit
  zero or false. Some existing operation options require their default helper
  for negative sentinel values. [Review example][review-defaults]
- Use one canonical representation for each setting and preserve applicable
  operation, account, runtime, and environment precedence. Exact operation
  durations belong on `cosmos_operation_options_t`, including when runtime or
  client defaults reference that record. Do not introduce a one-off timeout
  without a coherent policy for the related operations. [Review example][review-timeout]
- Align wrapper concepts with the driver without duplicating equivalent
  semantics. This does not authorize exposing driver models from the supported
  Rust SDK; those boundaries normally require separate models and adapters.
  [Review example][review-types], [layering decision][layering]
- The approved runtime and client configuration redesign in #5658 uses one
  unversioned build API and record per concept. Its published-layout breaks
  remain in conflict with the flat ABI decision and need a separate resolution.
  This redesign does not change the compatibility rules for other APIs.

## Maintenance

- Keep substatus constants in numeric order and update the changelog accurately
  when public behavior changes. [Review example][review-substatus]
- Keep implementation modules focused and avoid unnecessary duplication between
  feature-gated paths. [Review examples][review-modules] and [feature gates][review-cfg]

[native-spec]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0019-native-wrapper.md
[async-spec]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/specs/0020-native-async-invocation.md
[flat-abi]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/adrs/0005-flat-native-abi-data-model.md
[layering]: https://github.com/Azure/azure-sdk-for-rust/blob/main/sdk/cosmos/docs/adrs/0002-schema-agnostic-driver-boundary.md
[review-list]: https://github.com/Azure/azure-sdk-for-rust/pull/5662#discussion_r4684704189
[review-shortcut]: https://github.com/Azure/azure-sdk-for-rust/pull/5181#discussion_r3936651466
[review-scope]: https://github.com/Azure/azure-sdk-for-rust/pull/5663#discussion_r4684763294
[review-options]: https://github.com/Azure/azure-sdk-for-rust/pull/5301#discussion_r4019313661
[review-enum]: https://github.com/Azure/azure-sdk-for-rust/pull/5301#discussion_r4019990412
[review-defaults]: https://github.com/Azure/azure-sdk-for-rust/pull/5663#discussion_r4684748087
[review-timeout]: https://github.com/Azure/azure-sdk-for-rust/pull/5385#discussion_r4474111837
[review-types]: https://github.com/Azure/azure-sdk-for-rust/pull/5385#discussion_r4474156258
[review-substatus]: https://github.com/Azure/azure-sdk-for-rust/pull/5392#discussion_r4161078902
[review-modules]: https://github.com/Azure/azure-sdk-for-rust/pull/5181#discussion_r3936678308
[review-cfg]: https://github.com/Azure/azure-sdk-for-rust/pull/5181#discussion_r3936752535
