// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md

//! Change feed lease storage, workload bootstrap, processor, and estimator primitives.
//!
//! Providers can be supplied by Rust callers independently of any language SDK.
//! Trait objects must not cross a C ABI.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md
pub mod bootstrap;
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md
mod cosmos_lease_store;
pub use cosmos_lease_store::CosmosLeaseStore;
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md
pub mod estimator;
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/03-single-lease-ownership.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md
pub mod processor;
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md
pub(crate) mod topology;

use std::{num::NonZeroU32, sync::Arc, time::Duration};

use async_trait::async_trait;
use azure_core::fmt::SafeDebug;

use crate::{CosmosError, Result};

/// Lease storage target used by [`processor::ChangeFeedProcessor::configure`] and
/// [`estimator::ChangeFeedEstimator::new`].
pub enum ChangeFeedLeaseStoreTarget {
    /// Cosmos DB lease container validated before use.
    Cosmos(Arc<CosmosLeaseStore>),
    /// Pre-configured custom lease-store implementation.
    Custom(Arc<dyn ChangeFeedLeaseStore>),
}

/// Unified monotonic timeout budget for internal CFP lease-store operations and cleanup.
///
/// Bounds every internal coordination step (acquisition, ownership discovery, renewal,
/// checkpoint, topology recovery stage, initialization-claim cleanup, and lease release)
/// so an unresponsive custom [`ChangeFeedLeaseStore`] cannot block the worker indefinitely.
pub(crate) const LEASE_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether repeating a failed provider operation may succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseStoreRetryDisposition {
    /// The driver may retry if safe and within its original budget.
    Retriable,
    /// Repeating the unchanged operation is not expected to succeed.
    NonRetriable,
}

/// What the provider can establish about a failed mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaseStoreWriteOutcome {
    /// The failed mutation is known not to have committed.
    ///
    /// Read and list errors also use this outcome.
    NotApplied,
    /// The failed mutation may have committed.
    Unknown,
}

/// Independent retry and commit-state classification for a storage failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeaseStoreErrorClassification {
    /// Whether repeating the operation may succeed.
    pub retry_disposition: LeaseStoreRetryDisposition,
    /// Whether non-commit is established.
    pub write_outcome: LeaseStoreWriteOutcome,
}

#[derive(Clone)]
pub(crate) struct ConfiguredLeaseStore(pub(crate) std::sync::Arc<dyn ChangeFeedLeaseStore>);

impl std::fmt::Debug for ConfiguredLeaseStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ConfiguredLeaseStore")
            .finish_non_exhaustive()
    }
}

/// An owned coordination record and its provider-defined opaque version.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
pub struct LeaseStoreEntry {
    /// Record identifier within its namespace.
    pub id: String,
    /// Opaque coordination bytes; storage providers must not interpret them.
    pub payload: Vec<u8>,
    /// Version used for conditional writes, without parsing or ordering.
    ///
    /// A provider must never reuse a version for this namespace/ID, including
    /// across deletion/recreation and identical-payload replacements.
    pub version: String,
}

/// One namespace-scoped listing page.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
pub struct LeaseStorePage {
    /// Records returned by the provider, at most the requested limit.
    pub entries: Vec<LeaseStoreEntry>,
    /// Opaque paging position; `None` ends listing.
    ///
    /// An empty page with a continuation does not end listing.
    pub continuation: Option<String>,
}

/// Result of an atomic storage mutation, distinct from an operational error.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
pub enum LeaseStoreMutation<T> {
    /// The write is confirmed durable, with the method's resulting value.
    Applied(T),
    /// Create found an existing record and preserved it.
    AlreadyExists,
    /// Replace or delete found no record.
    NotFound,
    /// Replace or delete did not match the current version.
    VersionMismatch,
}

/// Stores opaque change feed coordination records.
///
/// Implement with `#[async_trait::async_trait]`. Methods can run concurrently
/// and must use non-blocking I/O. Providers own their clients and credentials,
/// including refresh; authentication, authorization, transport, configuration,
/// and ambiguous-write failures return [`Result::Err`] with diagnostic sources.
/// Absence and conditional outcomes must not hide operational failures.
///
/// `Applied` requires a confirmed durable write, not immediate visibility to
/// other clients. Reads and listings use the supplied client's settings, with
/// no latest cross-client view or transactional snapshot implied. Payload and
/// version must describe the same record state. Versions must reject stale writes after
/// deletion and recreation as well as after updates. Never retry a failed
/// condition using a refreshed version. Namespaces must isolate workloads.
///
/// Futures borrow their inputs; retained or detached work must own its inputs
/// and provider state. Dropping a wait does not prove a write did not commit.
/// Providers implement one logical storage operation per call. The driver owns
/// retries, deadlines, coordination serialization, and lifecycle recovery.
/// Shared providers remain alive
/// while held by callers or in-flight operations.
#[async_trait]
pub trait ChangeFeedLeaseStore: Send + Sync {
    /// Classifies a failure without I/O or changing its diagnostic cause.
    ///
    /// Use the error and its source, not shared last-failure state: concurrent
    /// calls can fail independently. Retry disposition and write outcome are
    /// independent. Use `Unknown` if non-commit cannot be established; read/list
    /// errors use `NotApplied`. Classification never grants ownership.
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification;

    /// Reads one record, returning `None` when the storage read reports no record.
    ///
    /// A missing result does not prove that another client's write cannot exist
    /// or complete later. Storage failures are errors, never absence.
    ///
    /// # Errors
    ///
    /// Returns storage failures with provider diagnostics.
    async fn read(&self, namespace: &str, id: &str) -> Result<Option<LeaseStoreEntry>>;

    /// Lists at most `limit` records in one namespace.
    ///
    /// `None` starts a listing. Paging tokens are opaque and provider-defined.
    /// Concurrent changes may yield duplicates. No transactional snapshot or
    /// latest cross-client view is implied.
    ///
    /// # Errors
    ///
    /// Returns storage or invalid paging-token errors, never a successful end
    /// of listing for a failed request.
    async fn list(
        &self,
        namespace: &str,
        continuation: Option<&str>,
        limit: NonZeroU32,
    ) -> Result<LeaseStorePage>;

    /// Atomically creates a record without overwriting existing contents.
    ///
    /// Only [`LeaseStoreMutation::Applied`] with a new version or
    /// [`LeaseStoreMutation::AlreadyExists`] is valid.
    ///
    /// # Errors
    ///
    /// Returns operational failures, including unconfirmed writes.
    async fn create(
        &self,
        namespace: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>>;

    /// Atomically replaces a record only if `expected_version` still matches.
    ///
    /// Returns [`LeaseStoreMutation::Applied`] with a new version,
    /// [`LeaseStoreMutation::NotFound`], or [`LeaseStoreMutation::VersionMismatch`].
    /// Never refresh a failed condition and overwrite a newer record.
    ///
    /// # Errors
    ///
    /// Returns operational failures, including unconfirmed writes.
    async fn replace(
        &self,
        namespace: &str,
        id: &str,
        expected_version: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>>;

    /// Atomically deletes a record only if `expected_version` still matches.
    ///
    /// Returns [`LeaseStoreMutation::Applied`] with `()`,
    /// [`LeaseStoreMutation::NotFound`], or [`LeaseStoreMutation::VersionMismatch`].
    ///
    /// # Errors
    ///
    /// Returns operational failures, including unconfirmed writes.
    async fn delete(
        &self,
        namespace: &str,
        id: &str,
        expected_version: &str,
    ) -> Result<LeaseStoreMutation<()>>;
}

#[cfg(test)]
mod tests;
