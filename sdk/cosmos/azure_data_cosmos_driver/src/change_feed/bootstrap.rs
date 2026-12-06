// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/03-single-lease-ownership.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Workload bootstrap without feed polling, ownership, or background tasks.

use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use azure_core::http::StatusCode;
use futures::{stream::FuturesUnordered, StreamExt};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    change_feed::{
        processor::{
            cancellation::RunCancellation,
            diagnostics,
            ownership::{bounded, Clock, SystemClock},
        },
        ChangeFeedLeaseStore, ChangeFeedLeaseStoreTarget, LeaseStoreEntry, LeaseStoreMutation,
        LeaseStoreRetryDisposition, LeaseStoreWriteOutcome, LEASE_OPERATION_TIMEOUT,
    },
    models::{
        effective_partition_key::EffectivePartitionKey, partition_key_range::PartitionKeyRange,
        ChangeFeedMode, ContainerReference, FeedRange,
    },
    options::OperationOptions,
    CosmosDriver, CosmosError, CosmosErrorBuilder, CosmosStatus, Result,
};

pub(crate) const WORKLOAD_IDENTITY_SEPARATOR: char = '_';
const INFO_RECORD_ID: &str = ".info";
const LOCK_RECORD_ID: &str = ".lock";
const CLAIM_DURATION: time::Duration = time::Duration::seconds(600);
const MAX_CONCURRENT_CREATES: usize = 16;

// ============================================================================
// Public API & entry points
// ============================================================================

/// Configuration passed by SDK adapters to workload bootstrap.
///
/// This driver boundary is unstable. It does not configure feed processing.
pub struct BootstrapOptions {
    /// Workload identifier, independent of the worker.
    pub workload_name: String,
    /// Bootstrapper's worker identifier.
    pub worker_name: String,
    /// Required persisted feed mode.
    pub feed_mode: ChangeFeedMode,
    /// Positive bootstrap wait budget.
    pub bootstrap_timeout: Duration,
    /// Recheck complete coverage even if a completion marker exists.
    pub verify_lease_coverage: bool,
}

/// Bootstraps compatible, durable workload coverage through the selected store.
///
/// Resolves current source identity, acquires the bootstrap lock, and creates only
/// missing unowned leases. A retained parent can cover split children. Does not
/// poll changes, acquire range ownership, or update heartbeats/checkpoints.
///
/// # Errors
///
/// Returns source/provider failures, incompatible coordination records,
/// incomplete saved coverage, timeouts, or conditional cleanup failures.
/// Dropping this future does not confirm asynchronous cleanup or roll back issued writes.
pub async fn bootstrap_workload(
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
    lease_store: Arc<dyn ChangeFeedLeaseStore>,
    options: BootstrapOptions,
) -> Result<()> {
    bootstrap_with_identity(
        driver,
        container,
        ChangeFeedLeaseStoreTarget::Custom(lease_store),
        options,
        &RunCancellation::default(),
    )
    .await
    .map(|_| ())
}

/// Resolves the monitored container (refreshing if recreated) and computes the escaped
/// workload identity string (`workload_account_dbrid_containerrid`).
pub(super) async fn resolve_workload_identity(
    driver: &CosmosDriver,
    container: &ContainerReference,
    workload_name: &str,
) -> Result<(String, ContainerReference)> {
    let container = driver
        .refresh_container_if_recreated(container, OperationOptions::default())
        .await?
        .unwrap_or_else(|| container.clone());
    let key = crate::models::AccountEndpoint::from(driver.account());
    let properties = driver
        .runtime()
        .account_metadata_cache()
        .get(&key)
        .await
        .ok_or_else(|| invalid("source account metadata is unavailable"))?;
    let account_id = properties.id.trim();
    if account_id.is_empty() {
        return Err(invalid("source account ID is unavailable"));
    }
    let workload_identity = workload_identity(
        workload_name,
        account_id,
        container.database_rid(),
        container.rid(),
    );
    Ok((workload_identity, container))
}

/// Validates lease storage (for Cosmos), resolves source identity, runs bootstrap under `cancellation`,
/// and returns the validated lease store and workload identity.
pub(crate) async fn bootstrap_with_identity(
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
    lease_store_target: ChangeFeedLeaseStoreTarget,
    options: BootstrapOptions,
    cancellation: &RunCancellation,
) -> Result<(Arc<dyn ChangeFeedLeaseStore>, String)> {
    cancellation.initialize_diagnostics(&options.workload_name, &options.worker_name);
    validate_options(&options)?;
    let deadline = Instant::now()
        .checked_add(options.bootstrap_timeout)
        .ok_or_else(|| invalid("bootstrap timeout is not representable"))?;
    let lease_store: Arc<dyn ChangeFeedLeaseStore> = match lease_store_target {
        ChangeFeedLeaseStoreTarget::Cosmos(cosmos_lease_store) => {
            cancellation
                .wait(bounded(
                    &SystemClock,
                    deadline,
                    cosmos_lease_store.validate(),
                ))
                .await?;
            cosmos_lease_store
        }
        ChangeFeedLeaseStoreTarget::Custom(lease_store) => lease_store,
    };
    let (workload_identity, container) = cancellation
        .wait(bounded(
            &SystemClock,
            deadline,
            resolve_workload_identity(&driver, &container, &options.workload_name),
        ))
        .await?;
    let environment = SourceEnvironment { driver, container };
    Bootstrapper {
        lease_store: lease_store.as_ref(),
        environment: &environment,
        options: &options,
        workload_identity: workload_identity.clone(),
        deadline,
        limit: MAX_CONCURRENT_CREATES,
        cancellation,
    }
    .run()
    .await?;
    Ok((lease_store, workload_identity))
}

/// Encodes the escaped `_`-joined workload namespace (`workload_account_dbrid_containerrid`).
fn workload_identity(workload: &str, account_id: &str, database: &str, container: &str) -> String {
    [
        workload,
        &account_id.to_ascii_lowercase(),
        database,
        container,
    ]
    .map(|value| value.replace('%', "%25").replace('_', "%5F"))
    .join("_")
}

/// Validates non-blank identity names and a positive, representable bootstrap timeout.
pub(crate) fn validate_options(options: &BootstrapOptions) -> Result<()> {
    if options.workload_name.trim().is_empty() || options.worker_name.trim().is_empty() {
        return Err(invalid("workload and worker names must not be blank"));
    }
    if options.bootstrap_timeout.is_zero()
        || time::Duration::try_from(options.bootstrap_timeout).is_err()
        || Instant::now()
            .checked_add(options.bootstrap_timeout)
            .is_none()
    {
        return Err(invalid(
            "bootstrap timeout must be positive and representable",
        ));
    }
    Ok(())
}

// ============================================================================
// Bootstrap orchestrator
// ============================================================================

/// Controls cancellation, mutation classification, and lock verification inside [`Bootstrapper::retry`].
enum RetryMode<'a> {
    Read,
    Write,
    GuardedLeaseCreate {
        lock_version: &'a str,
        admission_open: &'a AtomicBool,
    },
    LockCleanup,
}

impl RetryMode<'_> {
    fn is_mutation(&self) -> bool {
        !matches!(self, Self::Read)
    }

    fn is_cleanup(&self) -> bool {
        matches!(self, Self::LockCleanup)
    }
}

struct Bootstrapper<'a> {
    lease_store: &'a dyn ChangeFeedLeaseStore,
    environment: &'a dyn Environment,
    options: &'a BootstrapOptions,
    workload_identity: String,
    deadline: Instant,
    limit: usize,
    cancellation: &'a RunCancellation,
}

impl Bootstrapper<'_> {
    // --- Lifecycle ---

    /// Runs bootstrap end to end: check `.info`, acquire `.lock`, bootstrap leases, and release `.lock`.
    async fn run(&self) -> Result<()> {
        if self.is_bootstrapped().await? && !self.options.verify_lease_coverage {
            return Ok(());
        }
        let lock_version = self.acquire_lock().await?;
        let result = self.bootstrap_leases(&lock_version).await;
        let cleanup = self.release_lock(&lock_version).await;
        combine_bootstrap_and_cleanup(result, cleanup)
    }

    /// Returns `true` if a valid `.info` completion marker already exists in the lease store.
    async fn is_bootstrapped(&self) -> Result<bool> {
        if let Some(entry) = self.read(INFO_RECORD_ID).await? {
            validate_marker(&entry, &self.workload_identity, self.options.feed_mode)?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Acquires or takes over an expired `.lock` document, waiting while an active lock is held.
    async fn acquire_lock(&self) -> Result<String> {
        loop {
            let existing = self.read(LOCK_RECORD_ID).await?;
            if let Some(entry) = &existing {
                let lock = validate_lock(entry, &self.workload_identity, self.options.feed_mode)?;
                if lock.expires_at > self.environment.utc_now() {
                    self.bounded_wait(async {
                        self.environment.sleep(Duration::from_millis(100)).await;
                        Ok(())
                    })
                    .await?;
                    continue;
                }
            }
            let lock = LeaseStoreBootstrapLock {
                id: LOCK_RECORD_ID.into(),
                record_type: LeaseRecordType::InitializationClaim,
                workload_identity: self.workload_identity.clone(),
                feed_mode: self.options.feed_mode,
                worker_name: self.options.worker_name.clone(),
                expires_at: self
                    .environment
                    .utc_now()
                    .checked_add(CLAIM_DURATION)
                    .ok_or_else(|| invalid("initialization claim expiry overflow"))?,
            };
            let payload = encode(&lock)?;
            let replacing = existing.is_some();
            let outcome = if let Some(entry) = existing {
                self.retry(self.deadline, RetryMode::Write, || {
                    self.lease_store.replace(
                        &self.workload_identity,
                        LOCK_RECORD_ID,
                        &entry.version,
                        payload.clone(),
                    )
                })
                .await?
            } else {
                self.retry(self.deadline, RetryMode::Write, || {
                    self.lease_store.create(
                        &self.workload_identity,
                        LOCK_RECORD_ID,
                        payload.clone(),
                    )
                })
                .await?
            };
            match outcome {
                LeaseStoreMutation::Applied(version) if !version.is_empty() => return Ok(version),
                LeaseStoreMutation::AlreadyExists if !replacing => {
                    self.bounded_wait(async {
                        self.environment.sleep(Duration::from_millis(100)).await;
                        Ok(())
                    })
                    .await?;
                }
                LeaseStoreMutation::NotFound | LeaseStoreMutation::VersionMismatch if replacing => {
                    self.bounded_wait(async {
                        self.environment.sleep(Duration::from_millis(100)).await;
                        Ok(())
                    })
                    .await?;
                }
                LeaseStoreMutation::Applied(_) => {
                    return Err(invalid("provider returned a blank claim version"))
                }
                _ => {
                    return Err(invalid(
                        "provider returned an invalid initialization claim mutation outcome",
                    ))
                }
            }
        }
    }

    /// Discovers uncovered ranges, creates missing leases, and publishes the `.info` marker.
    async fn bootstrap_leases(&self, lock_version: &str) -> Result<()> {
        let Some(missing) = self.discover_missing_ranges(lock_version).await? else {
            return Ok(());
        };
        self.create_missing_leases(missing, lock_version).await?;
        self.publish_bootstrap_marker().await
    }

    /// Conditionally deletes `.lock` using our observed version within the 30s cleanup budget.
    async fn release_lock(&self, lock_version: &str) -> Result<()> {
        // Expiry does not authorize deleting a replacement bootstrapper's lock.
        let cleanup_deadline = self
            .environment
            .now()
            .checked_add(LEASE_OPERATION_TIMEOUT)
            .ok_or_else(|| invalid("cleanup deadline overflow"))?;
        self.retry(cleanup_deadline, RetryMode::LockCleanup, || {
            self.lease_store
                .delete(&self.workload_identity, LOCK_RECORD_ID, lock_version)
        })
        .await
        .and_then(|outcome| match outcome {
            LeaseStoreMutation::Applied(())
            | LeaseStoreMutation::NotFound
            | LeaseStoreMutation::VersionMismatch => Ok(()),
            LeaseStoreMutation::AlreadyExists => {
                Err(invalid("invalid initialization claim release outcome"))
            }
        })
    }

    // --- Bootstrap phases ---

    /// Compares source partition ranges against persisted leases and returns uncovered intervals.
    async fn discover_missing_ranges(&self, lock_version: &str) -> Result<Option<Vec<FeedRange>>> {
        self.cancellation.check()?;
        let completed = self.is_bootstrapped().await?;
        if completed && !self.options.verify_lease_coverage {
            return Ok(None);
        }
        self.verify_lock(lock_version).await?;
        let topology = self.bounded_wait(self.environment.ranges()).await?;
        let discovered = topology
            .iter()
            .map(|r| {
                let range = FeedRange::try_from(r)?;
                validate_lease_range(&range)?;
                Ok(range)
            })
            .collect::<Result<Vec<_>>>()?;
        let leases = self.list_leases().await?;
        self.cancellation.check()?;
        let coverage = lease_coverage(&leases, self.cancellation).await?;
        self.cancellation.check()?;
        let missing = match_ranges(discovered, &coverage, || {}, self.cancellation).await?;
        self.cancellation.check()?;
        if !missing.is_empty()
            && (completed
                || leases.iter().any(|lease| {
                    lease.owner.is_some()
                        || lease.continuation_token.is_some()
                        || lease.processed_at.is_some()
                }))
        {
            return Err(invalid(
                "missing lease coverage cannot be recovered from surviving progress",
            ));
        }
        Ok(Some(missing))
    }

    /// Creates missing lease documents with bounded concurrency, halting admission on first error.
    async fn create_missing_leases(
        &self,
        missing: Vec<FeedRange>,
        lock_version: &str,
    ) -> Result<()> {
        let admission_open = AtomicBool::new(true);
        let mut pending = FuturesUnordered::new();
        let mut plan = missing.into_iter();
        let mut failure = None;
        let mut exhausted = false;
        loop {
            while failure.is_none() && !exhausted && pending.len() < self.limit {
                match plan.next() {
                    None => exhausted = true,
                    Some(range) => {
                        pending.push(self.create_lease(range, lock_version, &admission_open));
                    }
                }
            }
            match pending.next().await {
                Some(Err(error)) if failure.is_none() => {
                    admission_open.store(false, Ordering::SeqCst);
                    failure = Some(error);
                }
                Some(Err(error)) => {
                    let _ = error;
                }
                Some(_) => {}
                None => break,
            }
        }
        if let Some(error) = failure {
            return Err(error);
        }
        Ok(())
    }

    /// Atomically creates one unowned lease document, verifying read-back on conflict or uncertain write.
    async fn create_lease(
        &self,
        feed_range: FeedRange,
        lock_version: &str,
        admission_open: &AtomicBool,
    ) -> Result<()> {
        let lease = LeaseDocument {
            id: lease_id(&feed_range),
            record_type: LeaseRecordType::Lease,
            workload_identity: self.workload_identity.clone(),
            feed_mode: self.options.feed_mode,
            feed_range,
            owner: None,
            continuation_token: None,
            last_heartbeat_at: None,
            processed_at: None,
        };
        let payload = encode(&lease)?;
        match self
            .retry(
                self.deadline,
                RetryMode::GuardedLeaseCreate {
                    lock_version,
                    admission_open,
                },
                || {
                    self.lease_store
                        .create(&self.workload_identity, &lease.id, payload.clone())
                },
            )
            .await
        {
            Ok(LeaseStoreMutation::Applied(_)) => Ok(()),
            Ok(LeaseStoreMutation::AlreadyExists) => {
                let entry = self
                    .read(&lease.id)
                    .await?
                    .ok_or_else(|| invalid("lease create conflict without a readable lease"))?;
                validate_lease(&entry, &self.workload_identity, self.options.feed_mode)?;
                Ok(())
            }
            Ok(_) => Err(invalid("invalid lease create outcome")),
            Err(error) if self.can_read_back_uncertain_create(&error) => {
                let result = self.read(&lease.id).await;
                if result.as_ref().is_err_and(RunCancellation::is_canceled) {
                    return Err(error);
                }
                let Some(entry) = result? else {
                    return Err(error);
                };
                validate_lease(&entry, &self.workload_identity, self.options.feed_mode)?;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Re-verifies full `[MIN, MAX)` lease coverage and durably creates the `.info` marker.
    async fn publish_bootstrap_marker(&self) -> Result<()> {
        let final_leases = self.list_leases().await?;
        let final_coverage = lease_coverage(&final_leases, self.cancellation).await?;
        if final_coverage != vec![FeedRange::full()] {
            return Err(invalid(
                "initialization did not establish complete durable lease coverage",
            ));
        }
        let payload = encode(&self.bootstrap_marker())?;
        match self
            .retry(self.deadline, RetryMode::Write, || {
                self.lease_store
                    .create(&self.workload_identity, INFO_RECORD_ID, payload.clone())
            })
            .await
        {
            Ok(LeaseStoreMutation::Applied(_)) => Ok(()),
            Ok(LeaseStoreMutation::AlreadyExists) => {
                if self.is_bootstrapped().await? {
                    Ok(())
                } else {
                    Err(invalid(
                        "completion marker conflict without a readable marker",
                    ))
                }
            }
            Ok(_) => Err(invalid("invalid completion marker create outcome")),
            Err(error) if self.can_read_back_uncertain_create(&error) => {
                let result = self.is_bootstrapped().await;
                if result.as_ref().is_err_and(RunCancellation::is_canceled) {
                    return Err(error);
                }
                if result? {
                    Ok(())
                } else {
                    Err(error)
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Re-reads `.lock` and fails if our lock version was lost, replaced, or expired.
    async fn verify_lock(&self, lock_version: &str) -> Result<()> {
        let entry = self
            .read(LOCK_RECORD_ID)
            .await?
            .ok_or_else(|| invalid("initialization claim was lost"))?;
        let lock = validate_lock(&entry, &self.workload_identity, self.options.feed_mode)?;
        if entry.version != lock_version
            || lock.worker_name != self.options.worker_name
            || lock.expires_at <= self.environment.utc_now()
        {
            return Err(invalid("initialization claim expired or was replaced"));
        }
        Ok(())
    }

    /// Lists and validates all existing lease documents in this workload's namespace.
    async fn list_leases(&self) -> Result<Vec<LeaseDocument>> {
        self.bounded_wait(super::topology::list_leases(
            self.lease_store,
            self.environment,
            &self.workload_identity,
            self.options.feed_mode,
            self.cancellation,
            self.deadline,
        ))
        .await
    }

    // --- Store & retry helpers ---

    /// Reads one coordination record in this workload's namespace with retry.
    async fn read(&self, id: &str) -> Result<Option<LeaseStoreEntry>> {
        self.retry(self.deadline, RetryMode::Read, || {
            self.lease_store.read(&self.workload_identity, id)
        })
        .await
    }

    /// Executes a lease-store operation with bounded exponential backoff according to `retry_mode`.
    async fn retry<T, F, Fut>(
        &self,
        deadline: Instant,
        retry_mode: RetryMode<'_>,
        mut operation: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let cleanup = retry_mode.is_cleanup();
        let mutation = retry_mode.is_mutation();
        let mut attempt = 0;
        loop {
            if !cleanup {
                self.cancellation.check()?;
            }
            if let RetryMode::GuardedLeaseCreate {
                lock_version,
                admission_open,
            } = retry_mode
            {
                if !admission_open.load(Ordering::SeqCst) {
                    return Err(invalid("initialization stopped admitting lease creates"));
                }
                Box::pin(self.verify_lock(lock_version)).await?;
                if !admission_open.load(Ordering::SeqCst) {
                    return Err(invalid("initialization stopped admitting lease creates"));
                }
            }
            let invoked = AtomicBool::new(false);
            let call = async {
                if cleanup {
                    bounded(self.environment, deadline, operation()).await
                } else if mutation {
                    let future = operation();
                    bounded(
                        self.environment,
                        deadline,
                        self.cancellation.issued(async {
                            invoked.store(true, Ordering::SeqCst);
                            future.await
                        }),
                    )
                    .await
                } else {
                    self.cancellation
                        .wait(bounded(self.environment, deadline, operation()))
                        .await
                }
            }
            .await;
            match call {
                Ok(value) => return Ok(value),
                Err(mut error) => {
                    let classification = self.lease_store.classify_error(&error);
                    if cleanup
                        || (mutation
                            && invoked.load(Ordering::SeqCst)
                            && classification.write_outcome == LeaseStoreWriteOutcome::Unknown)
                    {
                        error = RunCancellation::unconfirmed(error);
                    }
                    if attempt == 5
                        || classification.retry_disposition
                            == LeaseStoreRetryDisposition::NonRetriable
                        || (mutation
                            && classification.write_outcome == LeaseStoreWriteOutcome::Unknown)
                        || self.environment.now() >= deadline
                        || (!cleanup && self.cancellation.is_requested())
                    {
                        return Err(error);
                    }
                    diagnostics::retry_scheduled(Duration::from_millis(100 << attempt));
                    let wait = bounded(self.environment, deadline, async {
                        self.environment
                            .sleep(Duration::from_millis(100 << attempt))
                            .await;
                        Ok(())
                    });
                    if cleanup {
                        wait.await?;
                    } else {
                        self.cancellation.wait(wait).await?;
                    }
                    attempt += 1;
                }
            }
        }
    }

    /// Runs `future` bounded by both `self.deadline` and run cancellation.
    async fn bounded_wait<F: Future<Output = Result<T>>, T>(&self, future: F) -> Result<T> {
        self.cancellation
            .wait(bounded(self.environment, self.deadline, future))
            .await
    }

    /// Returns whether an uncertain `create` error is eligible for read-back verification.
    fn can_read_back_uncertain_create(&self, error: &CosmosError) -> bool {
        let classification = self.lease_store.classify_error(error);
        classification.retry_disposition == LeaseStoreRetryDisposition::Retriable
            && classification.write_outcome == LeaseStoreWriteOutcome::Unknown
            && self.environment.now() < self.deadline
            && !self.cancellation.is_requested()
    }

    /// Builds the `.info` completion marker document for this workload and feed mode.
    fn bootstrap_marker(&self) -> LeaseStoreBootstrapMarker {
        LeaseStoreBootstrapMarker {
            id: INFO_RECORD_ID.into(),
            record_type: LeaseRecordType::Info,
            workload_identity: self.workload_identity.clone(),
            feed_mode: self.options.feed_mode,
        }
    }
}

/// Merges bootstrap and `.lock` cleanup results, preserving both errors when both fail.
fn combine_bootstrap_and_cleanup(result: Result<()>, cleanup: Result<()>) -> Result<()> {
    match (result, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
        (Err(error), Err(cleanup)) => {
            if RunCancellation::is_canceled(&error) {
                Err(
                    CosmosErrorBuilder::from_error(RunCancellation::unconfirmed(cleanup))
                        .with_context("failed to release bootstrap lock while canceling bootstrap")
                        .build(),
                )
            } else {
                Err(CosmosErrorBuilder::from_error(error)
                    .with_context(format!(
                        "failed to release bootstrap lock after bootstrap error: {cleanup}"
                    ))
                    .build())
            }
        }
    }
}

// ============================================================================
// Persisted lease-store documents & validation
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
struct LeaseStoreBootstrapMarker {
    id: String,
    record_type: LeaseRecordType,
    workload_identity: String,
    #[serde(with = "feed_mode_serde")]
    feed_mode: ChangeFeedMode,
}

/// Persisted `.lock` document in the lease store serializing concurrent bootstrappers.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LeaseStoreBootstrapLock {
    id: String,
    record_type: LeaseRecordType,
    workload_identity: String,
    #[serde(with = "feed_mode_serde")]
    feed_mode: ChangeFeedMode,
    worker_name: String,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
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
        return Err(invalid("invalid coordination range boundaries"));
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
        return Err(invalid("incompatible record_type in range lease"));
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
        return Err(invalid("incompatible range lease fields"));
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
        return Err(invalid("incompatible record_type in workload completion"));
    }
    if marker.id != INFO_RECORD_ID
        || marker.workload_identity != workload_identity
        || marker.feed_mode != change_feed_mode
    {
        return Err(invalid("incompatible workload completion"));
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
        return Err(invalid(&format!(
            "record ID mismatch: expected {LOCK_RECORD_ID}, got {}",
            lock.id
        )));
    }
    if lock.record_type != LeaseRecordType::InitializationClaim {
        return Err(invalid(&format!("incompatible record_type in {}", lock.id)));
    }
    if lock.workload_identity != workload_identity {
        return Err(invalid(&format!(
            "workload identity mismatch in {}",
            lock.id
        )));
    }
    if lock.feed_mode != change_feed_mode {
        return Err(invalid(&format!("feed mode mismatch in {}", lock.id)));
    }
    if lock.worker_name.trim().is_empty() {
        return Err(invalid("blank initialization claim worker"));
    }
    Ok(lock)
}

/// Verifies that a returned store entry has the expected ID and a non-empty version.
fn validate_entry(entry: &LeaseStoreEntry, expected_id: &str) -> Result<()> {
    if entry.id != expected_id || entry.version.is_empty() {
        return Err(invalid(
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
pub(super) fn required_nullable<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

// ============================================================================
// Range coverage & linear matching
// ============================================================================

/// Sorts leases, rejects overlapping ranges, and merges adjacent ranges into maximal intervals.
async fn lease_coverage(
    leases: &[LeaseDocument],
    cancellation: &RunCancellation,
) -> Result<Vec<FeedRange>> {
    let sorted = sorted_cooperatively(
        leases
            .iter()
            .enumerate()
            .map(|(index, lease)| {
                (
                    lease.feed_range.min_inclusive().clone(),
                    lease.feed_range.max_exclusive().clone(),
                    index,
                )
            })
            .collect(),
        cancellation,
    )
    .await?;
    let mut result: Vec<FeedRange> = Vec::new();
    let mut previous: Option<&LeaseDocument> = None;
    for (position, (min, max, index)) in sorted.into_iter().enumerate() {
        if position % 1024 == 0 {
            azure_core::async_runtime::get_async_runtime()
                .yield_now()
                .await;
            cancellation.check()?;
        }
        let lease = &leases[index];
        if let Some(previous) = previous {
            if &min < previous.feed_range.max_exclusive() {
                return Err(invalid(&format!(
                    "overlapping persisted leases: {} and {}",
                    previous.id, lease.id
                )));
            }
        }
        if let Some(last) = result.last_mut() {
            if &min == last.max_exclusive() {
                *last = FeedRange::new(last.min_inclusive().clone(), max)?;
                previous = Some(lease);
                continue;
            }
        }
        result.push(FeedRange::new(min, max)?);
        previous = Some(lease);
    }
    Ok(result)
}

/// Linearly matches discovered partition ranges against merged lease coverage and returns gaps.
async fn match_ranges(
    discovered: Vec<FeedRange>,
    coverage: &[FeedRange],
    mut compared: impl FnMut(),
    cancellation: &RunCancellation,
) -> Result<Vec<FeedRange>> {
    let sorted = sorted_cooperatively(
        discovered
            .into_iter()
            .map(|range| (range.min_inclusive().clone(), range.max_exclusive().clone()))
            .collect(),
        cancellation,
    )
    .await?;
    let mut discovered = Vec::with_capacity(sorted.len());
    for (min, max) in sorted {
        discovered.push(FeedRange::new(min, max)?);
    }
    let mut cursor = &EffectivePartitionKey::MIN;
    for (index, range) in discovered.iter().enumerate() {
        if index % 1024 == 0 {
            azure_core::async_runtime::get_async_runtime()
                .yield_now()
                .await;
            cancellation.check()?;
        }
        if range.min_inclusive() != cursor {
            return Err(invalid("source topology has gaps or overlapping ranges"));
        }
        cursor = range.max_exclusive();
    }
    if cursor != &EffectivePartitionKey::MAX {
        return Err(invalid(
            "source topology does not cover the logical key space",
        ));
    }
    let mut stored = coverage.iter();
    let mut current = stored.next();
    let mut missing = Vec::new();
    let mut comparisons = 0;
    for range in discovered {
        let mut covered = false;
        while let Some(existing) = current {
            compared();
            comparisons += 1;
            if comparisons % 1024 == 0 {
                azure_core::async_runtime::get_async_runtime()
                    .yield_now()
                    .await;
                cancellation.check()?;
            }
            if existing.max_exclusive() <= range.min_inclusive() {
                current = stored.next();
                continue;
            }
            if existing.min_inclusive() >= range.max_exclusive() {
                break;
            }
            if range.is_subset_of(existing) {
                covered = true;
                break;
            }
            return Err(invalid(&format!(
                "partial overlap for discovered interval [{}, {})",
                range.min_inclusive(),
                range.max_exclusive()
            )));
        }
        if !covered {
            missing.push(range);
        }
    }
    Ok(missing)
}

/// Sorts large collections in 1024-item chunks while cooperatively yielding and checking cancellation.
async fn sorted_cooperatively<T: Ord>(
    values: Vec<T>,
    cancellation: &RunCancellation,
) -> Result<Vec<T>> {
    let count = values.len();
    let mut values = values.into_iter();
    let mut chunks = Vec::new();
    let mut heap = std::collections::BinaryHeap::new();
    loop {
        cancellation.check()?;
        let mut chunk: Vec<_> = values.by_ref().take(1024).collect();
        if chunk.is_empty() {
            break;
        }
        chunk.sort();
        let mut chunk = chunk.into_iter();
        heap.push(std::cmp::Reverse((
            chunk.next().expect("nonempty sort chunk"),
            chunks.len(),
        )));
        chunks.push(chunk);
        azure_core::async_runtime::get_async_runtime()
            .yield_now()
            .await;
    }
    let mut sorted = Vec::with_capacity(count);
    while let Some(std::cmp::Reverse((value, index))) = heap.pop() {
        sorted.push(value);
        if let Some(next) = chunks[index].next() {
            heap.push(std::cmp::Reverse((next, index)));
        }
        if sorted.len() % 1024 == 0 {
            azure_core::async_runtime::get_async_runtime()
                .yield_now()
                .await;
            cancellation.check()?;
        }
    }
    cancellation.check()?;
    Ok(sorted)
}

// ============================================================================
// Environment seam & low-level helpers
// ============================================================================

/// Clock and partition-range discovery seam enabling deterministic bootstrap tests.
#[async_trait]
trait Environment: Clock {
    /// Returns the source container's current physical partition key ranges.
    async fn ranges(&self) -> Result<Vec<PartitionKeyRange>>;
}

struct SourceEnvironment {
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
}

#[async_trait]
impl Clock for SourceEnvironment {
    fn utc_now(&self) -> OffsetDateTime {
        SystemClock.utc_now()
    }
    fn now(&self) -> Instant {
        SystemClock.now()
    }
    async fn sleep(&self, duration: Duration) {
        SystemClock.sleep(duration).await;
    }
}

#[async_trait]
impl Environment for SourceEnvironment {
    async fn ranges(&self) -> Result<Vec<PartitionKeyRange>> {
        self.driver
            .resolve_all_partition_key_ranges(&self.container, true)
            .await?
            .ok_or_else(|| invalid("source partition discovery failed"))
    }
}

/// Builds a `400 BadRequest` error for invalid bootstrap options or coordination records.
fn invalid(message: &str) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::BadRequest))
        .with_message(message.to_owned())
        .build()
}

/// Builds a `400 BadRequest` error preserving an underlying serialization/parsing cause.
fn invalid_source(
    message: &str,
    error: impl std::error::Error + Send + Sync + 'static,
) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::BadRequest))
        .with_message(message.to_owned())
        .with_source(error)
        .build()
}

/// Serializes a coordination record to JSON bytes.
fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(value)
        .map_err(|error| invalid_source("could not encode coordination record", error))
}

/// Deserializes a coordination record from JSON bytes.
fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes)
        .map_err(|error| invalid_source(&format!("invalid coordination record: {error}"), error))
}

/// Parses and validates a half-open EPK range for unit tests.
#[cfg(test)]
pub(crate) fn lease_range(min: &str, max: &str) -> Result<FeedRange> {
    let range = FeedRange::new(
        EffectivePartitionKey::try_from(min)?,
        EffectivePartitionKey::try_from(max)?,
    )?;
    validate_lease_range(&range)?;
    Ok(range)
}

#[cfg(feature = "__internal_mocking")]
#[doc(hidden)]
pub mod test_support;

#[cfg(test)]
mod tests;
