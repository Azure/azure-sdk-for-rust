# Release History

## 0.2.0 (Unreleased)

### Features Added

### Breaking Changes

- `KeyVaultManagedHsmsClient::get()` and `KeyVaultPrivateEndpointConnectionsClient::get()` now return result enums that distinguish HTTP 200 responses with a model from HTTP 204 responses without a body.
- Implementations of `KeyVaultServer` no longer need to implement every child server trait. Override the `as_*` accessors for the child clients used by your fake.

### Bugs Fixed

### Other Changes

## 0.1.0 (2026-11-18)

### Features Added

- Initial Azure Key Vault Resource Manager client library using service API version `2026-05-15`.
