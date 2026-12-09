---
applyTo: "sdk/cosmos/azure_data_cosmos_driver_native/**/*.*"
---

# Native Cosmos driver instructions

- Prefer zero-initialized options and NULL for driver defaults over constructors. [#5663](https://github.com/Azure/azure-sdk-for-rust/pull/5663#discussion_r4684748087)
- For pre-adoption runtime/client configuration, use one API per operation without versioned variants or size/version headers; make breaking changes instead. Preserve explicit optional values and unrelated ABI records.
- Keep exact operation durations on `cosmos_operation_options_t`; configure runtime and client defaults through `operation_options`.
- Keep FFI calls per operation constant, ideally one; return complete Rust-owned lists for hosts to copy and free. [#5662](https://github.com/Azure/azure-sdk-for-rust/pull/5662#discussion_r4684704189)
- Avoid shortcut functions that duplicate existing options; use operation-specific inputs. [#5181](https://github.com/Azure/azure-sdk-for-rust/pull/5181#discussion_r3936651466), [#5663](https://github.com/Azure/azure-sdk-for-rust/pull/5663#discussion_r4684763294)
- Re-export equivalent driver types; avoid one-off timeouts without a broader policy. [#5385](https://github.com/Azure/azure-sdk-for-rust/pull/5385#discussion_r4474156258), [#5385](https://github.com/Azure/azure-sdk-for-rust/pull/5385#discussion_r4474111837)
- Put options on the appropriate type and prefer explicit enums over vague optional values. [#5301](https://github.com/Azure/azure-sdk-for-rust/pull/5301#discussion_r4019313661), [#5301](https://github.com/Azure/azure-sdk-for-rust/pull/5301#discussion_r4019990412)
- Keep substatus constants in numeric order. [#5392](https://github.com/Azure/azure-sdk-for-rust/pull/5392#discussion_r4161078902)
- Keep modules focused and reduce duplicated feature-gated logic. [#5181](https://github.com/Azure/azure-sdk-for-rust/pull/5181#discussion_r3936678308), [#5181](https://github.com/Azure/azure-sdk-for-rust/pull/5181#discussion_r3936752535)
- Keep the changelog accurate and follow the Cosmos changelog instructions.
- Follow `sdk/cosmos/docs/adrs/0005-flat-native-abi-data-model.md` and `sdk/cosmos/docs/specs/0019-native-wrapper.md`.
