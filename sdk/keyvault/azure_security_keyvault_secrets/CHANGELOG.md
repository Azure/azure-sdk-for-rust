# Release History

## 1.1.0-beta.3 (Unreleased)

### Features Added

### Breaking Changes

- Requests, including resumed paging, now reject URLs whose origin differs from the configured Key Vault or Managed HSM endpoint.

### Bugs Fixed

### Other Changes

## 1.1.0-beta.2 (2026-11-18)

### Features Added

- Added optional `test` and `unstable_fake` features with experimental `clients::fake::SecretServer` and `SecretClient::with_fake()` APIs to build credential-free tests using the existing client.

### Other Changes

- Applied client options to bearer-token authorization so tests can opt in to authenticated HTTP connections with `ClientOptions::allow_insecure_connections`.
- Upgraded to API service version `2026-07-01-preview`.

## 1.1.0-beta.1 (2026-10-21)

### Features Added

- Upgraded to API service version `2026-03-01-preview`.

### Bugs Fixed

- Fixed challenge authentication to cache challenge scopes only after challenge resource verification succeeds, preventing
  rejected challenges from being reused by later requests.

### Other Changes

- Avoided double-deserializing pager responses by using borrowed `nextLink` parsing in Key Vault secrets list operations.

## 1.0.1 (2026-10-21)

### Bugs Fixed

- Fixed the challenge authentication policy to cache the challenge scope only after the challenge resource is verified, so that a rejected challenge is not cached and reused by subsequent requests.

## 1.0.0 (2026-05-12)

### Features Added

- Initial stable release.

### Breaking Changes

- Vault URLs must use TLS (https).

## 0.14.0 (2026-04-22)

### Other Changes

- Updated dependencies.

## 0.13.0 (2026-04-08)

### Other Changes

- Updated dependencies.

## 0.12.0 (2026-03-09)

### Breaking Changes

- Support for `wasm32-unknown-unknown` has been removed ([#3377](https://github.com/Azure/azure-sdk-for-rust/issues/3377))

## 0.11.0 (2026-02-11)

### Breaking Changes

- Changed our minimum supported Rust version (MSRV) from 1.85 to 1.88.

## 0.10.0 (2026-01-20)

### Features Added

- Added `continuation_token` to `PagerOptions` for methods that return a `Pager`.
- Added support for sovereign and private clouds. Clients now discover authentication parameters at runtime by eliciting a challenge from Key Vault by sending their first request without an access token. You may see this request and Key Vault's 401 response in logs, followed by a successful retry.

### Breaking Changes

- Removed `Pager::with_continuation_token()` for methods that return a `Pager`.

## 0.9.0 (2025-11-10)

### Breaking Changes

- `SecretClientListDeletedSecretPropertiesOptions::method_options` is now `PagerOptions`.
- `SecretClientListSecretPropertiesOptions::method_options` is now `PagerOptions`.
- `SecretClientListSecretPropertiesVersionsOptions::method_options` is now `PagerOptions`.
- Renamed `Response<T, F>::into_body(self) -> Result<Response<T>>` to `into_model(self) -> Result<Response<T>>`. `into_body(self)` now returns a `ResponseBody`.

## 0.8.0 (2025-10-07)

### Breaking Changes

- Client methods that return a `Response<T>>` asynchronously buffer the entire model within the internal pipeline, so `into_body()` and other methods on the response are no longer async.

## 0.7.0 (2025-09-16)

### Features Added

- Updated to latest version of fixes for the "7.6" specification after TypeSpec migration.

### Breaking Changes

- Moved secret version parameters to client method options.

## 0.6.0 (2025-08-05)

### Other Changes

- Updated dependencies.

## 0.5.0 (2025-07-10)

### Breaking Changes

- Minimum supported Rust version (MSRV) is now 1.85.

## 0.4.0 (2025-06-10)

### Features Added

- Built on Azure Key Vault service version 7.6.

### Breaking Changes

- `Pager<T>` now asynchronously iterates items of type `T` instead of pages containing items of type `T`. Call `Pager::into_pages()` to get a `PageIterator` to asynchronously iterate over all pages. This affects:
  - `SecretClient::list_deleted_secret_properties`
  - `SecretClient::list_secret_properties`
  - `SecretClient::list_secret_properties_versions`

### Bugs Fixed

### Other Changes

## 0.3.0 (2025-05-06)

## Other Changes

- Updated dependencies.

## 0.2.0 (2025-04-09)

### Breaking Changes

- Changed model fields defined as an `Option<HashMap<K, V>>` to just a `HashMap<K, V>`.
- Changed model fields defined as an `Option<Vec<T>>` to just a `Vec<T>`.
- Renamed `DeletedSecretBundle` to `DeleteSecret`.
- Renamed `DeletedSecretItem` to `DeletedSecretProperties`.
- Renamed `SecretBundle` to `Secret`.
- Renamed `SecretBundleBackup` to `SecretBackup`.
- Renamed `SecretClient::get_secrets` to `list_secret_properties`.
- Renamed `SecretItem` to `SecretProperties`.
- Renamed all parameter types to match the *{Verb}{Noun}* format of the client methods that use them e.g., `set_secret` uses `SetSecretParameters`.

### Bugs Fixed

- `ResourceExt` canonicalizes URL path segments ([#2177](https://github.com/Azure/azure-sdk-for-rust/issues/2177))

## 0.1.0 (2025-02-18)

### Features Added

- Initial public release.
- Built on Azure Key Vault service version 7.6-preview.2.
