// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md

//! Change feed lease storage boundary, persisted coordination records, and typed lease listing.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    sync::Arc,
    time::{Duration, Instant},
};

use async_trait::async_trait;
use azure_core::fmt::SafeDebug;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    change_feed::{
        processor::{
            cancellation::RunCancellation,
            errors::{bad_request, bad_request_with_source, conflict},
            ownership::retry,
        },
        CosmosLeaseStore,
    },
    clock::Clock,
    models::{effective_partition_key::EffectivePartitionKey, ChangeFeedMode, FeedRange},
    CosmosError, CosmosErrorBuilder, Result,
};

/// Unified monotonic timeout budget for internal CFP lease-store operations and cleanup.
///
/// Bounds every internal coordination step (acquisition, ownership discovery, renewal,
/// checkpoint, topology recovery stage, initialization-claim cleanup, and lease release)
/// so an unresponsive custom [`ChangeFeedLeaseStore`] cannot block the worker indefinitely.
pub(crate) const LEASE_OPERATION_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) const INFO_RECORD_ID: &str = ".info";
pub(crate) const LOCK_RECORD_ID: &str = ".lock";

// ============================================================================
// Public lease-store trait, records, and error classification
// ============================================================================

/// Lease storage target used by [`super::ChangeFeedProcessor::configure`] and
/// [`super::ChangeFeedEstimator::new`].
pub enum ChangeFeedLeaseStoreTarget {
    /// Cosmos DB lease container validated before use.
    Cosmos(Arc<CosmosLeaseStore>),
    /// Pre-configured custom lease-store implementation.
    Custom(Arc<dyn ChangeFeedLeaseStore>),
}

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
pub(crate) struct ConfiguredLeaseStore(pub(crate) Arc<dyn ChangeFeedLeaseStore>);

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

// ============================================================================
// Persisted coordination documents & validation
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LeaseRecordType {
    Info,
    InitializationClaim,
    Lease,
}

impl<'de> Deserialize<'de> for LeaseRecordType {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        match value.as_str() {
            Some("info") => Ok(Self::Info),
            Some("initialization_claim") => Ok(Self::InitializationClaim),
            Some("lease") => Ok(Self::Lease),
            _ => Err(serde::de::Error::custom("unknown or invalid record_type")),
        }
    }
}

/// Persisted `.info` document in the lease store certifying completed bootstrap coverage.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LeaseStoreBootstrapMarker {
    pub(crate) id: String,
    pub(crate) record_type: LeaseRecordType,
    pub(crate) workload_identity: String,
    #[serde(with = "feed_mode_serde")]
    pub(crate) feed_mode: ChangeFeedMode,
}

/// Persisted `.lock` document in the lease store serializing concurrent bootstrappers.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LeaseStoreBootstrapLock {
    pub(crate) id: String,
    pub(crate) record_type: LeaseRecordType,
    pub(crate) workload_identity: String,
    #[serde(with = "feed_mode_serde")]
    pub(crate) feed_mode: ChangeFeedMode,
    pub(crate) worker_name: String,
    #[serde(with = "time::serde::rfc3339")]
    pub(crate) expires_at: OffsetDateTime,
}

/// Persisted `<min>-<max>` document in the lease store tracking one logical EPK range.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LeaseDocument {
    pub(crate) id: String,
    pub(crate) record_type: LeaseRecordType,
    pub(crate) workload_identity: String,
    #[serde(with = "feed_mode_serde")]
    pub(crate) feed_mode: ChangeFeedMode,
    pub(crate) feed_range: FeedRange,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) owner: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) continuation_token: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(crate) last_heartbeat_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(crate) processed_at: Option<OffsetDateTime>,
}

/// Formats the deterministic `<min>-<max>` lease document ID for an EPK range.
pub(crate) fn lease_id(range: &FeedRange) -> String {
    format!("{}-{}", range.min_inclusive(), range.max_exclusive())
}

/// Validates that `range` is a non-empty half-open interval within `[MIN, MAX)`.
pub(crate) fn validate_lease_range(range: &FeedRange) -> Result<()> {
    if range.min_inclusive() >= range.max_exclusive()
        || range.max_exclusive() > &EffectivePartitionKey::MAX
    {
        return Err(bad_request("invalid coordination range boundaries"));
    }
    Ok(())
}

/// Decodes and validates a persisted lease document against expected identity and feed mode.
pub(crate) fn validate_lease(
    entry: &LeaseStoreEntry,
    workload_identity: &str,
    change_feed_mode: ChangeFeedMode,
) -> Result<LeaseDocument> {
    validate_entry(entry, &entry.id)?;
    let lease: LeaseDocument = decode(&entry.payload)?;
    if lease.record_type != LeaseRecordType::Lease {
        return Err(bad_request("incompatible record_type in range lease"));
    }
    validate_lease_range(&lease.feed_range)?;
    if lease.id != entry.id
        || lease.workload_identity != workload_identity
        || lease.feed_mode != change_feed_mode
        || lease_id(&lease.feed_range) != lease.id
        || lease
            .continuation_token
            .as_ref()
            .is_some_and(|s| s.trim().is_empty())
        || lease.owner.as_ref().is_some_and(|s| s.trim().is_empty())
        || (lease.owner.is_some() && lease.last_heartbeat_at.is_none())
    {
        return Err(bad_request("incompatible range lease fields"));
    }
    Ok(lease)
}

/// Decodes and validates a persisted `.info` bootstrap marker against identity and feed mode.
pub(crate) fn validate_marker(
    entry: &LeaseStoreEntry,
    workload_identity: &str,
    change_feed_mode: ChangeFeedMode,
) -> Result<()> {
    validate_entry(entry, INFO_RECORD_ID)?;
    let marker: LeaseStoreBootstrapMarker = decode(&entry.payload)?;
    if marker.record_type != LeaseRecordType::Info {
        return Err(bad_request(
            "incompatible record_type in workload completion",
        ));
    }
    if marker.id != INFO_RECORD_ID
        || marker.workload_identity != workload_identity
        || marker.feed_mode != change_feed_mode
    {
        return Err(bad_request("incompatible workload completion"));
    }
    Ok(())
}

/// Decodes and validates a persisted `.lock` bootstrap lock against identity and feed mode.
pub(crate) fn validate_lock(
    entry: &LeaseStoreEntry,
    workload_identity: &str,
    change_feed_mode: ChangeFeedMode,
) -> Result<LeaseStoreBootstrapLock> {
    validate_entry(entry, LOCK_RECORD_ID)?;
    let lock: LeaseStoreBootstrapLock = decode(&entry.payload)?;
    if lock.id != LOCK_RECORD_ID {
        return Err(bad_request(format!(
            "record ID mismatch: expected {LOCK_RECORD_ID}, got {}",
            lock.id
        )));
    }
    if lock.record_type != LeaseRecordType::InitializationClaim {
        return Err(bad_request(format!(
            "incompatible record_type in {}",
            lock.id
        )));
    }
    if lock.workload_identity != workload_identity {
        return Err(bad_request(format!(
            "workload identity mismatch in {}",
            lock.id
        )));
    }
    if lock.feed_mode != change_feed_mode {
        return Err(bad_request(format!("feed mode mismatch in {}", lock.id)));
    }
    if lock.worker_name.trim().is_empty() {
        return Err(bad_request("blank initialization claim worker"));
    }
    Ok(lock)
}

/// Lists and validates all coordination records in `workload_identity`, returning active leases.
pub(in crate::change_feed) async fn list_leases(
    lease_store: &dyn ChangeFeedLeaseStore,
    clock: &Clock,
    workload_identity: &str,
    change_feed_mode: ChangeFeedMode,
    cancellation: &RunCancellation,
    deadline: Instant,
) -> Result<Vec<LeaseDocument>> {
    let mut entries = BTreeMap::new();
    let mut continuation = None;
    let mut seen = BTreeSet::new();
    loop {
        let page = retry(
            lease_store,
            clock,
            deadline,
            false,
            None,
            Some(cancellation),
            || {
                lease_store.list(
                    workload_identity,
                    continuation.as_deref(),
                    NonZeroU32::new(1000).expect("nonzero page"),
                )
            },
        )
        .await?;
        for entry in page.entries {
            if entry.version.is_empty() {
                return Err(conflict("blank record version"));
            }
            entries.insert(entry.id.clone(), entry);
        }
        match page.continuation {
            None => break,
            Some(token) if token.trim().is_empty() || !seen.insert(token.clone()) => {
                return Err(conflict("invalid or looping lease listing continuation"));
            }
            Some(token) => continuation = Some(token),
        }
    }
    let mut leases = Vec::new();
    for entry in entries.values() {
        cancellation.check()?;
        match record_type(entry)? {
            LeaseRecordType::Info => validate_marker(entry, workload_identity, change_feed_mode)?,
            LeaseRecordType::InitializationClaim => {
                validate_lock(entry, workload_identity, change_feed_mode)?;
            }
            LeaseRecordType::Lease => {
                leases.push(validate_lease(entry, workload_identity, change_feed_mode)?)
            }
        }
    }
    Ok(leases)
}

fn record_type(entry: &LeaseStoreEntry) -> Result<LeaseRecordType> {
    let value: serde_json::Value = serde_json::from_slice(&entry.payload)?;
    serde_json::from_value(
        value
            .get("record_type")
            .cloned()
            .ok_or_else(|| conflict(format!("missing record_type in {}", entry.id)))?,
    )
    .map_err(|error| {
        CosmosErrorBuilder::from_error(error.into())
            .with_context(format!("invalid record_type in {}", entry.id))
            .build()
    })
}

/// Serializes a coordination record to JSON bytes.
pub(crate) fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(value)
        .map_err(|error| bad_request_with_source("could not encode coordination record", error))
}

/// Deserializes a coordination record from JSON bytes.
pub(crate) fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes).map_err(|error| {
        bad_request_with_source(format!("invalid coordination record: {error}"), error)
    })
}

fn validate_entry(entry: &LeaseStoreEntry, expected_id: &str) -> Result<()> {
    if entry.id != expected_id || entry.version.is_empty() {
        return Err(bad_request(
            "provider returned a mismatched record ID or blank version",
        ));
    }
    Ok(())
}

mod feed_mode_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::models::ChangeFeedMode;

    pub(super) fn serialize<S: Serializer>(
        change_feed_mode: &ChangeFeedMode,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let value = match change_feed_mode {
            ChangeFeedMode::LatestVersion => "LatestVersion",
            ChangeFeedMode::AllVersionsAndDeletes => "AllVersionsAndDeletes",
        };
        serializer.serialize_str(value)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<ChangeFeedMode, D::Error> {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "LatestVersion" => Ok(ChangeFeedMode::LatestVersion),
            "AllVersionsAndDeletes" => Ok(ChangeFeedMode::AllVersionsAndDeletes),
            _ => Err(serde::de::Error::custom("unknown or invalid feed_mode")),
        }
    }
}

/// Deserializes a required JSON field that may explicitly be `null` (unlike `#[serde(default)]`).
fn required_nullable<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}
