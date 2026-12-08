# Single-worker CFP - Lease-store abstraction

> **Status:** Implemented (behind `unstable_change_feed_processor`)
> **Owners:** Cosmos DB Rust SDK team
> **Target crates:** `azure_data_cosmos_driver`, `azure_data_cosmos`
> **Updated:** 2026-12-06

## 1. The storage boundary

The Rust SDK and native setup use one public, driver-owned storage trait. The
source feed remains Cosmos DB.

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
| SDK or shim | Selects a concrete backend and configuration without a named registry, aliases, duplicate SDK trait, or translation adapter. |
| Driver | Owns the record schema, serialization, validation, lifecycle, scheduling, retries, and read-modify-write sequencing. Invokes every storage operation. |
| Provider | Executes one logical storage operation per call, atomically where required. Owns backend I/O, credentials and their refresh, version mapping, and error classification. Payloads are opaque bytes. |

SDK selection API:

```rust
#[derive(Clone, SafeDebug)]
#[non_exhaustive]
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

## 2. Provider contract

The API is owned by `azure_data_cosmos_driver::change_feed` and uses the
driver's `Result` and object-safe async trait. The classifier does not change
the shared error type or infer policy from HTTP codes.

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
pub enum LeaseStoreRetryDisposition { Retriable, NonRetriable }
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
| `Retriable` | Repeating the operation may succeed. The driver decides whether a retry is safe and within its budget. |
| `NonRetriable` | The unchanged operation must not be automatically repeated. |
| `NotApplied` | The failed mutation is known not to have committed. Read and list errors use this outcome. |
| `Unknown` | The mutation may have committed. This proves neither success nor rollback. A timeout or cancellation without a provider result is also uncertain. |

Retry disposition and write outcome are independent. Conditional outcomes are not
generic retriable errors. An owner name or version read afterward cannot confirm uncertain
ownership. The initialization, ownership, processing, shutdown, topology, and
Deferred specifications define recovery for their respective operations.

- The version comparison and mutation must be atomic. A read followed by an
  unconditional write does not satisfy this contract.
- Never reuse a version for the same namespace and ID across mutations, identical
  replacements, deletion, or recreation. Tokens need not be ordered or globally
  unique.
- Never refresh a failed condition and overwrite. Driver mutations serialize
  within an acquisition, while different leases may overlap. Only confirmed success
  advances its version. Listing grants no ownership.
- Providers and their clients remain alive until in-flight work settles. Stopping
  one processor must not close clients still used elsewhere.
  Async methods must not block driver threads. Cancellation, concurrency, and
  execution bounds must be documented.

## 4. Built-in Cosmos DB provider (`CosmosLeaseStore`)

`CosmosLeaseStore` (`azure_data_cosmos_driver::change_feed::CosmosLeaseStore`,
implemented in `change_feed::processor::cosmos_lease_store`)
implements `ChangeFeedLeaseStore` on top of a Cosmos DB container using single
driver operations, with no internal CFP retry or ownership logic.

### 4.1 Physical document format and validation

Each opaque payload is stored as a `/id`-partitioned JSON envelope:

```json
{
  "id": "cfp.<base64url(namespace)>.<base64url(record_id)>",
  "namespace": "<workload_identity>",
  "record_id": ".info | .lock | 00-80",
  "payload": "<base64url(bytes)>"
}
```

- Physical item IDs use URL-safe unpadded base64 so arbitrary `workload_name`
  characters cannot violate Cosmos DB item ID rules, and enforce the 1,023-byte
  Cosmos item ID limit.
- `validate()` reads the lease container metadata and requires `/id`
  partitioning and no positive `defaultTtl` (accepting TTL disabled — absent or
  `null` — as well as `defaultTtl == -1`, while rejecting positive `defaultTtl`
  values that would expire lease documents). It does not override client
  consistency, regional routing, or write-mode settings. Lease documents never
  set a per-item `ttl` property; `.lock` expiry is enforced in software via
  `expires_at`.

### 4.2 I/O and OCC mapping

| Trait method | Cosmos DB operation | OCC / conditional mapping |
| --- | --- | --- |
| `read` | Point read (`read_item`) by physical `id` / PK | `200` returns response `ETag` as `version`; `404` (substatus `0` or absent) returns `Ok(None)`; other `404` substatuses (e.g., `404/1003` container gone) stay `Err`. |
| `list` | Single-page cross-partition query `SELECT * FROM c WHERE c.namespace = @namespace` (`MaxItemCountHint::Limit(limit)`) | Reads `_etag` from each document and returns `plan.to_continuation_token()`. |
| `create` | Atomic `create_item` (never upsert) | `2xx` → `Applied(etag)`; `409 Conflict` → `AlreadyExists`. |
| `replace` | `replace_item` with `Precondition::IfMatch(expected_version)` | `2xx` → `Applied(etag)`; `412` → `VersionMismatch`; `404` (substatus `0`/absent) → `NotFound`. |
| `delete` | `delete_item` with `Precondition::IfMatch(expected_version)` | `2xx` → `Applied(())`; `412` → `VersionMismatch`; `404` (substatus `0`/absent) → `NotFound`. |

### 4.3 Error classification

Every error returned by `CosmosLeaseStore` is wrapped with a private
`ProviderFailure` in `CosmosError`'s `Error::source()` chain. `classify_error`
walks the `source()` chain to extract the classification statelessly (defaulting
to `NonRetriable` + `Unknown` if untagged). Transient failures are first subject
to `CosmosDriver`'s own transport/operation pipeline before surfacing here.

| Axis | `CosmosLeaseStore` rule |
| --- | --- |
| `Retriable` | HTTP `408`, `429`, `500`, `502`, `503`, `504` (excluding local request/response serialization errors). |
| `NonRetriable` | All other errors (`400`, `401`, `403`, `404/1003`, `413`, serialization/decoding errors, etc.). |
| `NotApplied` | Any `read` or `list` error, or a mutation error whose diagnostics contain at least one request attempt and every attempt either never reached the wire (`RequestSentStatus::NotSent`) or returned `429 TooManyRequests`. |
| `Unknown` | Any other failed mutation (including `408`, `500`, `502`, `503`, `504`, post-send transport drops, or missing diagnostics). |

## 5. Verification

Covered by `azure_data_cosmos_driver::change_feed::processor::tests::lease_store`,
`azure_data_cosmos/tests/change_feed_lease_store.rs`, and
`azure_data_cosmos::change_feed::processor::tests::initialization::provider_and_coverage`:

- External custom trait implementation, driver-only composition, SDK backend
  selection, missing-binding `build()` errors, overlapping error classification,
  and delayed-call provider lifetime.
- Competing create/replace winners, stale delete rejection, deletion followed by
  recreation with fresh versions, namespace isolation, pagination, durable
  reopen, and applied-but-response-lost writes across both HashMap and Cosmos
  providers without client-policy overrides.
