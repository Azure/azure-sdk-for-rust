# Single-worker CFP - Lease-store abstraction

> **Spec status:** Ready
> **Revision:** 6
> **Implementation:** Reconciliation required
> **Last verified revision:** 3
> **Evidence:** Uncommitted revision-3 local verification: session `32129303-be82-408f-9770-5ca8f2da909c`, `files/client-policy-validation-report.txt`, `files/client-policy-tested-files.json`, `files/client-policy-full-tests.log`, `files/client-policy-analyzer.log`. No live/native validation. Prior: 2026-11-24 local validation, `files/revised-full-tests.log` and `files/revised-analyzer.log`.
> **Date:** 2026-11-19
> **Updated:** 2026-12-02
> **Author:** Not specified
> **Scope:** Driver-owned lease-store contract shared by Rust SDK and native shim setup; no backend or FFI implementation

## 1. The storage boundary

The Rust SDK and native setup use one public, driver-owned storage trait. The
source feed remains Cosmos DB. This increment defines the extension point, not
backend implementations, credential integration, the processor runtime, FFI
layouts, packaging, or native and Go support.

Driver setup supplies an `Arc<dyn ChangeFeedLeaseStore>` without performing I/O.
The processor retains that binding for its lifetime. It cannot switch providers
while running or fall back to another store after a failure. Provider authors
depend on public driver types rather than private lease structs, and the driver
never depends on the SDK.

Native providers are composed in Rust. Trait objects do not cross the C ABI,
and this design introduces no reverse storage callbacks into a foreign language.
The supplied client retains responsibility for consistency, regional routing,
and write mode. The provider must not impose Strong or LatestCommitted consistency,
pin a region, or reject an account because of these settings. Authentication
failures remain explicit. Driver coordination cannot compensate for a provider
that violates atomicity or durability.

| Layer | Responsibility |
| --- | --- |
| SDK or shim | It selects a concrete backend and configuration without a named registry, aliases, duplicate SDK trait, or translation adapter. |
| Driver | It owns the record schema, serialization, validation, lifecycle, scheduling, retries, and read-modify-write sequencing. It invokes every storage operation. |
| Provider | It executes one logical storage operation per call, atomically where required. It owns backend I/O, credentials and their refresh, version mapping, and error classification. Payloads are opaque bytes. |

Target SDK selection contract (not an implementation claim):

```rust
pub enum LeaseStoreOptions {
    CosmosDb { lease_container: ContainerClient },
    DriverConfigured,
}

pub fn new<F, Fut>(
    mode: ChangeFeedMode,
    monitored_container: ContainerClient,
    lease_store: LeaseStoreOptions,
    workload_name: impl Into<String>,
    worker_name: impl Into<String>,
    handler: F,
) -> Self;
```

The handler uses the bounds described in `01-public-api-and-configuration.md`.
`LeaseStoreOptions::CosmosDb { lease_container }` selects the built-in Cosmos
provider, and `LeaseStoreOptions::DriverConfigured` uses the provider already
attached to the source driver. A missing binding fails locally in `build()`. No
provider callback, trait object, or provider-name lookup is accepted by the SDK
builder.

InMemory is test-only. Blob Storage is an illustrative future backend, not a
required implementation.

## 2. Provider contract

The API is owned by `azure_data_cosmos_driver::change_feed`. These declarations
describe the target contract, not implementation completion. Use the driver's `Result` and
object-safe async trait.
The classifier does not change the shared error type or infer policy from HTTP codes.

```rust
use async_trait::async_trait;
use azure_data_cosmos_driver::{CosmosError, Result};
use std::num::NonZeroU32;

pub struct LeaseStoreEntry {
    pub id: String,
    pub payload: Vec<u8>,
    pub version: String,
}
pub struct LeaseStorePage {
    pub entries: Vec<LeaseStoreEntry>,
    pub continuation: Option<String>,
}
pub enum LeaseStoreMutation<T> { Applied(T), AlreadyExists, NotFound, VersionMismatch }
pub enum LeaseStoreRetryDisposition { Retryable, NonRetryable }
pub enum LeaseStoreWriteOutcome { NotApplied, Unknown }
pub struct LeaseStoreErrorClassification {
    pub retry_disposition: LeaseStoreRetryDisposition,
    pub write_outcome: LeaseStoreWriteOutcome,
}

#[async_trait]
pub trait ChangeFeedLeaseStore: Send + Sync {
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification;
    async fn read(&self, namespace: &str, id: &str) -> Result<Option<LeaseStoreEntry>>;
    async fn list(&self, namespace: &str, continuation: Option<&str>, limit: NonZeroU32)
        -> Result<LeaseStorePage>;
    async fn create(&self, namespace: &str, id: &str, payload: Vec<u8>)
        -> Result<LeaseStoreMutation<String>>;
    async fn replace(&self, namespace: &str, id: &str, expected_version: &str,
        payload: Vec<u8>) -> Result<LeaseStoreMutation<String>>;
    async fn delete(&self, namespace: &str, id: &str, expected_version: &str)
        -> Result<LeaseStoreMutation<()>>;
}
```

| Operation | Result and storage effect |
| --- | --- |
| `read` | A found record returns its payload and version from the same state. A read that reports absence returns `None`. An error is never absence, and absence does not exclude a pending write. |
| `list` | The page contains at most `limit` entries, each with a consistent payload and version. Input None starts listing and output None ends it. An empty page with a continuation is not the end. No snapshot or latest cross-client view is promised. |
| `create` | Atomic creation returns `Applied(new_version)` when the record was absent. Otherwise it returns `AlreadyExists` without changing the existing contents. |
| `replace` | A matching version permits atomic replacement and returns `Applied(new_version)`. An absent record returns `NotFound`, and a different version returns `VersionMismatch`. Neither failed condition mutates storage. |
| `delete` | A matching version permits atomic deletion and returns `Applied(())`. An absent record returns `NotFound`, and a different version returns `VersionMismatch`. Neither failed condition mutates storage. |

Only the listed outcomes are valid. `Applied` confirms durability, but it does
not promise immediate visibility to every client. Errors retain the classification
described below.

The namespace isolates workloads. Versions and paging tokens are opaque,
unordered values that the driver passes unchanged. The driver neither parses
them nor configures a backend version-property name. Results own their data, and
work that outlives a call must own its inputs. The interface provides neither
cross-record transactions nor automatic TTL.

## 3. Errors, concurrency, and lifetime

`classify_error` is synchronous and performs no I/O. It classifies the supplied
error and its source rather than mutable "last failure" state, because calls can
overlap. Original diagnostics must remain available.

| Classification | Meaning |
| --- | --- |
| `Retryable` | Repeating the operation may succeed. The driver decides whether a retry is safe and within its budget. |
| `NonRetryable` | The unchanged operation must not be automatically repeated. |
| `NotApplied` | The failed mutation is known not to have committed. Read and list errors use this outcome. |
| `Unknown` | The mutation may have committed. This proves neither success nor rollback. A timeout or cancellation without a provider result is also uncertain. |

Retry disposition and write outcome are independent. Conditional outcomes are not
generic retryable errors. An owner name or version read afterward cannot confirm uncertain
ownership. The initialization, ownership, processing, shutdown, topology, and
Deferred specifications define recovery for their respective operations.

- The version comparison and mutation must be atomic. A read followed by an
  unconditional write does not satisfy this contract.
- Never reuse a version for the same namespace and ID across mutations, identical
  replacements, deletion, or recreation. Old parent writes must fail against a
  same-ID retirement fence. Tokens need not be ordered or globally unique.
- Never refresh a failed condition and overwrite. Driver mutations serialize
  within an acquisition, while different leases may overlap. Only confirmed success
  advances its version. Listing grants no ownership.
- Providers and their clients remain alive until in-flight work settles. Stopping
  one processor must not close clients still used elsewhere.
  Async methods must not block driver threads. Cancellation, concurrency, and
  execution bounds must be documented.
- The journals and retirement fences in `06-topology-changes.md` use the same
  opaque operations. They remain until explicit whole-workload teardown and
  cannot expire or be deleted during ordinary cleanup.

## 4. Acceptance and API review

Use a customer-style scripted provider to verify external trait implementation,
driver-only composition, SDK backend selection, missing-binding errors, unchanged
arguments and outcomes, overlapping error classification, and delayed-call lifetime.
Construction must cause no I/O. No fallback, duplicate interface, or public SDK
driver-storage input is required. Review interface docs for concurrency,
cancellation, conditional results, pagination, and lifetime.
The handler-capture and diagnostics-lifetime questions remain open in
`01-public-api-and-configuration.md`. This provider contract does not resolve them.

Backend conformance additionally requires competing create and replace winners,
stale delete, deletion followed by recreation, identical fence replacement with fresh versions,
namespace isolation, pagination, durable reopen, and applied-but-response-lost
writes. Pause old parent replace and delete calls, recreate that ID as a fence, then
prove both old calls fail without changing it. Verify no lease-specific client
policy overrides. Use the shared HashMap and Cosmos scenarios in
`02-workload-initialization.md` and the validation guidance in `index.md`.
Scripted results do not prove backend atomicity, durability, or authentication.
Native composition still requires separate end-to-end validation.
