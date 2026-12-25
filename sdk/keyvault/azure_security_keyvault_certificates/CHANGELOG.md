# Release History

## 1.1.0-beta.4 (Unreleased)

### Features Added

### Breaking Changes

- Requests, including paging continuations and certificate operation targets, now reject URLs whose origin differs from the configured Key Vault endpoint.

### Bugs Fixed

### Other Changes

## 1.1.0-beta.3 (2026-11-18)

### Features Added

- Added fakes support for testing.

### Other Changes

- Applied client options to bearer-token authorization so tests can opt in to authenticated HTTP connections with `ClientOptions::allow_insecure_connections`.
- Upgraded to API service version `2026-07-01-preview`.

## 1.1.0-beta.2 (2026-10-21)

### Features Added

- Upgraded to API service version `2026-03-01-preview`.

### Bugs Fixed

- Fixed challenge authentication to cache challenge scopes only after challenge resource verification succeeds, preventing
  rejected challenges from being reused by later requests.

### Other Changes

- Avoided double-deserializing pager responses by using borrowed `nextLink` parsing in Key Vault certificates list operations.

## 1.0.1 (2026-10-21)

### Bugs Fixed

- Fixed the challenge authentication policy to cache the challenge scope only after the challenge resource is verified, so that a rejected challenge is not cached and reused by subsequent requests.

## 1.1.0-beta.1 (2026-06-08)

### Features Added

- Added an experimental `PlatformManaged` property on `CertificatePolicy` for Azure Key Vault internal usage. Any calls using this property will fail and it is not recommended to be used at this point. [#4539](https://github.com/Azure/azure-sdk-for-rust/pull/4539).

### Other Changes

- Upgraded to API service version `2026-03-01-preview`.

## 1.0.0 (2026-05-12)

### Features Added

- Initial stable release.

### Breaking Changes

- Bearer token authentication now requires TLS (https).
- Renamed `CertificateClient::create_certificate()` to `begin_create_certificate()` per [guidelines](https://azure.github.io/azure-sdk/rust_introduction.html#rust-lro-prefix).
- Vault URLs must use TLS (https).

## 0.13.0 (2026-04-22)

### Other Changes

- Updated dependencies.

## 0.12.0 (2026-04-08)

### Other Changes

- Updated dependencies.

## 0.11.0 (2026-03-09)

### Breaking Changes

- Support for `wasm32-unknown-unknown` has been removed ([#3377](https://github.com/Azure/azure-sdk-for-rust/issues/3377))

## 0.10.0 (2026-02-11)

### Breaking Changes

- Changed our minimum supported Rust version (MSRV) from 1.85 to 1.88.

## 0.9.0 (2026-01-20)

### Features Added

- Added `continuation_token` to `PagerOptions` for methods that return a `Pager`.
- Added support for sovereign and private clouds. Clients now discover authentication parameters at runtime by eliciting a challenge from Key Vault by sending their first request without an access token. You may see this request and Key Vault's 401 response in logs, followed by a successful retry.

### Breaking Changes

- Removed `Pager::with_continuation_token()` for methods that return a `Pager`.

## 0.8.0 (2025-11-10)

### Breaking Changes

- `CertificateClient::create_certificate()` now returns a `Poller<CertificateOperation>`.
- `CertificateClientListCertificatePropertiesOptions::method_options` is now `PagerOptions`.
- `CertificateClientListCertificatePropertiesVersionsOptions::method_options` is now `PagerOptions`.
- `CertificateClientListDeletedCertificatePropertiesOptions::method_options` is now `PagerOptions`.
- `CertificateClientListIssuerPropertiesOptions::method_options` is now `PagerOptions`.
- Changed `PollerOptions::frequency` from `Option<Duration>` to `Duration`.
- Removed `CertificateClient::begin_create_certificate()`.
- Removed `CertificateClient::resume_create_certificate()`.
- Removed `wait()` function from `Poller<CertificateOperation>`.
- Renamed `Response<T, F>::into_body(self) -> Result<Response<T>>` to `into_model(self) -> Result<Response<T>>`. `into_body(self)` now returns a `ResponseBody`.

## 0.7.0 (2025-10-07)

### Breaking Changes

- Client methods that return a `Response<T>>` asynchronously buffer the entire model within the internal pipeline, so `into_body()` and other methods on the response are no longer async.
- Renamed `KeyType::EC` to `KeyType::Ec` to align with guidelines.
- Renamed `KeyType::RSA` to `KeyType::Rsa` to align with guidelines.

## 0.6.0 (2025-09-16)

### Features Added

- Updated to latest version of fixes for the "7.6" specification after TypeSpec migration.

### Breaking Changes

- Moved certificate version parameters to client method options.

## 0.5.0 (2025-08-05)

### Breaking Changes

- Removed the `CertificateClientExt` trait for `CertificateClient`. The `begin_create_certificate` and `resume_certificate_operation` methods are implemented for `CertificateClient` with the same method signatures.

### Other Changes

- Updated dependencies.

## 0.4.0 (2025-07-10)

### Features Added

- Added the `CertificateClientExt` trait for `CertificateClient` with `begin_create_certificate` and `resume_certificate_operation` methods that return the new `Poller<CertificateOperation>`.
  These extension methods are likely temporary until `Poller` support is added to the TypeSpec emitter and we update `CertificateClient::create_certificate` and `get_certificate_operation` to return a `Poller<CertificateOperation>`.

### Breaking Changes

- Minimum supported Rust version (MSRV) is now 1.85.

## 0.3.0 (2025-06-10)

### Features Added

- Built on Azure Key Vault service version 7.6.
- Added `preserve_cert_order` to several models to preserve the order of signing certificates when importing or merging certificates.

### Breaking Changes

- `Pager<T>` now asynchronously iterates items of type `T` instead of pages containing items of type `T`. Call `Pager::into_pages()` to get a `PageIterator` to asynchronously iterate over all pages. This affects:
  - `CertificateClient::list_deleted_certificate_properties`
  - `CertificateClient::list_certificate_properties`
  - `CertificateClient::list_certificate_properties_versions`
  - `CertificateClient::list_issuer_properties`

### Bugs Fixed

### Other Changes

## 0.2.0 (2025-05-06)

### Other Changes

- Updated dependencies.

## 0.1.0 (2025-04-09)

### Features Added

- Initial public release.
- Built on Azure Key Vault service version 7.6-preview.2.
