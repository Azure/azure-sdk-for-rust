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
use futures::{
    future::{select, Either},
    stream::FuturesUnordered,
    StreamExt,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::{
    change_feed::{
        cancellation::RunCancellation, ChangeFeedLeaseStore, LeaseStoreEntry, LeaseStoreMutation,
        LeaseStoreRetryDisposition, LeaseStoreWriteOutcome,
    },
    models::{partition_key_range::PartitionKeyRange, ChangeFeedMode, ContainerReference},
    options::OperationOptions,
    CosmosDriver, CosmosError, CosmosErrorBuilder, CosmosStatus, Result,
};

const CLAIM_DURATION: time::Duration = time::Duration::seconds(600);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_CREATES: usize = 16;

pub(crate) mod feed_mode_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    use crate::models::ChangeFeedMode;

    pub(crate) fn serialize<S: Serializer>(
        mode: &ChangeFeedMode,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let value = match mode {
            ChangeFeedMode::LatestVersion => "LatestVersion",
            ChangeFeedMode::AllVersionsAndDeletes => "AllVersionsAndDeletes",
        };
        serializer.serialize_str(value)
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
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

/// Configuration passed by SDK adapters to workload initialization.
///
/// This driver boundary is unstable. It does not configure feed processing.
pub struct WorkloadInitializationOptions {
    /// Workload identifier, independent of the worker.
    pub workload_name: String,
    /// Initializer's worker identifier.
    pub worker_name: String,
    /// Required persisted feed mode.
    pub feed_mode: ChangeFeedMode,
    /// Positive initialization wait budget.
    pub bootstrap_timeout: Duration,
    /// Recheck complete coverage even if a completion record exists.
    pub verify_lease_coverage: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LeaseRecordType {
    Info,
    InitializationClaim,
    Lease,
    Handoff,
    RetirementFence,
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
            Some("handoff") => Ok(Self::Handoff),
            Some("retirement_fence") => Ok(Self::RetirementFence),
            _ => Err(serde::de::Error::custom("unknown or invalid record_type")),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    id: String,
    record_type: LeaseRecordType,
    workload_identity: String,
    #[serde(with = "feed_mode_serde")]
    feed_mode: ChangeFeedMode,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
    id: String,
    record_type: LeaseRecordType,
    workload_identity: String,
    #[serde(with = "feed_mode_serde")]
    feed_mode: ChangeFeedMode,
    worker_name: String,
    #[serde(with = "time::serde::rfc3339")]
    expires_at: OffsetDateTime,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Lease {
    pub(crate) id: String,
    pub(crate) record_type: LeaseRecordType,
    pub(crate) workload_identity: String,
    #[serde(with = "feed_mode_serde")]
    pub(crate) feed_mode: ChangeFeedMode,
    pub(crate) feed_range: LeaseFeedRange,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) created_by_handoff_id: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) pending_handoff_id: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) owner: Option<String>,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) continuation_token: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(crate) last_heartbeat_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(crate) processed_at: Option<OffsetDateTime>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LeaseFeedRange {
    pub(crate) range: Bounds,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Bounds {
    pub(crate) min: String,
    pub(crate) max: String,
}

impl Bounds {
    pub(crate) fn new(min: &str, max: &str) -> Result<Self> {
        let min = crate::models::EffectivePartitionKey::try_from(min)?;
        let max = crate::models::EffectivePartitionKey::try_from(max)?;
        if min >= max || max > crate::models::EffectivePartitionKey::try_from("FF")? {
            return Err(invalid("invalid coordination range boundaries"));
        }
        Ok(Self {
            min: min.to_string(),
            max: max.to_string(),
        })
    }

    pub(crate) fn id(&self) -> String {
        format!("lease.{}.{}", self.min, self.max)
    }
}

#[async_trait]
trait Environment: Send + Sync {
    fn utc_now(&self) -> OffsetDateTime;
    fn now(&self) -> Instant;
    async fn sleep(&self, duration: Duration);
    async fn ranges(&self) -> Result<Vec<PartitionKeyRange>>;
}
struct EnvironmentClock<'a>(&'a dyn Environment);
#[async_trait]
impl super::ownership::Clock for EnvironmentClock<'_> {
    fn utc_now(&self) -> OffsetDateTime {
        self.0.utc_now()
    }
    fn now(&self) -> Instant {
        self.0.now()
    }
    async fn sleep(&self, duration: Duration) {
        self.0.sleep(duration).await;
    }
}

struct SourceEnvironment {
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
}

#[async_trait]
impl Environment for SourceEnvironment {
    fn utc_now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
    fn now(&self) -> Instant {
        Instant::now()
    }
    async fn sleep(&self, duration: Duration) {
        azure_core::sleep(time::Duration::try_from(duration).expect("bounded timer duration"))
            .await;
    }
    async fn ranges(&self) -> Result<Vec<PartitionKeyRange>> {
        self.driver
            .resolve_all_partition_key_ranges(&self.container, true)
            .await?
            .ok_or_else(|| invalid("source partition discovery failed"))
    }
}

/// Initializes compatible, durable workload coverage through the selected store.
///
/// Resolves current source identity, claims initialization, and creates only
/// missing unowned leases. A retained parent can cover split children. Does not
/// poll changes, acquire range ownership, or update heartbeats/checkpoints.
///
/// # Errors
///
/// Returns source/provider failures, incompatible coordination records,
/// incomplete saved coverage, timeouts, or conditional cleanup failures.
/// Dropping this future does not confirm asynchronous cleanup or roll back issued writes.
pub async fn initialize_workload(
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
    store: Arc<dyn ChangeFeedLeaseStore>,
    options: WorkloadInitializationOptions,
) -> Result<()> {
    initialize_with_identity(
        driver,
        container,
        store,
        options,
        &RunCancellation::default(),
    )
    .await
    .map(|_| ())
}

pub(crate) async fn initialize_with_identity(
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
    store: Arc<dyn ChangeFeedLeaseStore>,
    options: WorkloadInitializationOptions,
    cancellation: &RunCancellation,
) -> Result<String> {
    cancellation.initialize_diagnostics(&options.workload_name, &options.worker_name);
    validate_options(&options)?;
    let deadline = Instant::now()
        .checked_add(options.bootstrap_timeout)
        .ok_or_else(|| invalid("bootstrap timeout is not representable"))?;
    let resolve = async {
        let container = driver
            .refresh_container_if_recreated(&container, OperationOptions::default())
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
        let identity = workload_identity(
            &options.workload_name,
            account_id,
            container.database_rid(),
            container.rid(),
        );
        Ok((identity, container))
    };
    let (identity, container) = cancellation
        .wait(bounded(
            &SourceEnvironment {
                driver: driver.clone(),
                container: container.clone(),
            },
            deadline,
            resolve,
        ))
        .await?;
    let environment = SourceEnvironment { driver, container };
    Initializer {
        store: store.as_ref(),
        environment: &environment,
        options: &options,
        identity: identity.clone(),
        deadline,
        limit: MAX_CONCURRENT_CREATES,
        cancellation,
    }
    .run()
    .await?;
    Ok(identity)
}

fn workload_identity(workload: &str, account_id: &str, database: &str, container: &str) -> String {
    [
        workload,
        &account_id.to_ascii_lowercase(),
        database,
        container,
    ]
    .map(|value| value.replace('%', "%25").replace('|', "%7C"))
    .join("|")
}

fn validate_options(options: &WorkloadInitializationOptions) -> Result<()> {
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

struct Initializer<'a> {
    store: &'a dyn ChangeFeedLeaseStore,
    environment: &'a dyn Environment,
    options: &'a WorkloadInitializationOptions,
    identity: String,
    deadline: Instant,
    limit: usize,
    cancellation: &'a RunCancellation,
}

impl Initializer<'_> {
    async fn run(&self) -> Result<()> {
        if self.ready().await? && !self.options.verify_lease_coverage {
            return Ok(());
        }
        let version = self.claim().await?;
        let result = self.reconcile(&version).await;
        // Expiry does not authorize deleting a replacement initializer's claim.
        let cleanup_deadline = self
            .environment
            .now()
            .checked_add(CLEANUP_TIMEOUT)
            .ok_or_else(|| invalid("cleanup deadline overflow"))?;
        let cleanup = self
            .retry_with_authority(cleanup_deadline, true, None, true, || {
                self.store.delete(&self.identity, ".lock", &version)
            })
            .await
            .and_then(|outcome| match outcome {
                LeaseStoreMutation::Applied(())
                | LeaseStoreMutation::NotFound
                | LeaseStoreMutation::VersionMismatch => Ok(()),
                LeaseStoreMutation::AlreadyExists => {
                    Err(invalid("invalid initialization claim release outcome"))
                }
            });
        match (result, cleanup) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(error), Err(cleanup)) => {
                if RunCancellation::is_canceled(&error) {
                    Err(
                        CosmosErrorBuilder::from_error(RunCancellation::unconfirmed(cleanup))
                            .with_context("canceled initialization claim cleanup failed")
                            .build(),
                    )
                } else {
                    Err(CosmosErrorBuilder::from_error(error)
                        .with_context(format!(
                            "initialization claim cleanup also failed: {cleanup}"
                        ))
                        .build())
                }
            }
        }
    }

    async fn call<F: Future<Output = Result<T>>, T>(&self, future: F) -> Result<T> {
        self.cancellation
            .wait(bounded(self.environment, self.deadline, future))
            .await
    }

    async fn retry_at<T, F, Fut>(
        &self,
        deadline: Instant,
        mutation: bool,
        operation: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        self.retry_with_authority(deadline, mutation, None, false, operation)
            .await
    }

    async fn retry_with_authority<T, F, Fut>(
        &self,
        deadline: Instant,
        mutation: bool,
        authority: Option<(&str, &AtomicBool)>,
        cleanup: bool,
        mut operation: F,
    ) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T>>,
    {
        let mut attempt = 0;
        loop {
            if !cleanup {
                self.cancellation.check()?;
            }
            if let Some((version, admission_open)) = authority {
                if !admission_open.load(Ordering::SeqCst) {
                    return Err(invalid("initialization stopped admitting lease creates"));
                }
                Box::pin(self.authority(version)).await?;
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
                    let classification = self.store.classify_error(&error);
                    if cleanup
                        || (mutation
                            && invoked.load(Ordering::SeqCst)
                            && classification.write_outcome == LeaseStoreWriteOutcome::Unknown)
                    {
                        error = RunCancellation::unconfirmed(error);
                    }
                    if attempt == 3
                        || classification.retry_disposition
                            == LeaseStoreRetryDisposition::NonRetryable
                        || (mutation
                            && classification.write_outcome == LeaseStoreWriteOutcome::Unknown)
                        || self.environment.now() >= deadline
                        || (!cleanup && self.cancellation.is_requested())
                    {
                        return Err(error);
                    }
                    super::diagnostics::retry_scheduled(Duration::from_millis(100 << attempt));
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

    async fn read(&self, id: &str) -> Result<Option<LeaseStoreEntry>> {
        self.retry_at(self.deadline, false, || self.store.read(&self.identity, id))
            .await
    }

    fn can_reconcile(&self, error: &CosmosError) -> bool {
        let classification = self.store.classify_error(error);
        classification.retry_disposition == LeaseStoreRetryDisposition::Retryable
            && classification.write_outcome == LeaseStoreWriteOutcome::Unknown
            && self.environment.now() < self.deadline
            && !self.cancellation.is_requested()
    }

    async fn ready(&self) -> Result<bool> {
        if let Some(entry) = self.read(".info").await? {
            self.validate_info(&entry)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn metadata(&self, id: &str) -> Metadata {
        Metadata {
            id: id.into(),
            record_type: LeaseRecordType::Info,
            workload_identity: self.identity.clone(),
            feed_mode: self.options.feed_mode,
        }
    }

    fn compatible(
        &self,
        id: &str,
        record_type: LeaseRecordType,
        identity: &str,
        mode: ChangeFeedMode,
        expected_id: &str,
    ) -> Result<()> {
        if id != expected_id {
            return Err(invalid(&format!(
                "record ID mismatch: expected {expected_id}, got {id}"
            )));
        }
        if record_type != LeaseRecordType::InitializationClaim {
            return Err(invalid(&format!("incompatible record_type in {id}")));
        }
        if identity != self.identity {
            return Err(invalid(&format!("workload identity mismatch in {id}")));
        }
        if mode != self.options.feed_mode {
            return Err(invalid(&format!("feed mode mismatch in {id}")));
        }
        Ok(())
    }

    fn validate_info(&self, entry: &LeaseStoreEntry) -> Result<()> {
        validate_completion(entry, &self.identity, self.options.feed_mode)
    }

    fn validate_claim(&self, entry: &LeaseStoreEntry) -> Result<Claim> {
        validate_entry(entry, ".lock")?;
        let claim: Claim = decode(&entry.payload)?;
        self.compatible(
            &claim.id,
            claim.record_type,
            &claim.workload_identity,
            claim.feed_mode,
            ".lock",
        )?;
        if claim.worker_name.trim().is_empty() {
            return Err(invalid("blank initialization claim worker"));
        }
        Ok(claim)
    }

    async fn claim(&self) -> Result<String> {
        loop {
            let existing = self.read(".lock").await?;
            if let Some(entry) = &existing {
                let claim = self.validate_claim(entry)?;
                if claim.expires_at > self.environment.utc_now() {
                    self.call(async {
                        self.environment.sleep(Duration::from_millis(100)).await;
                        Ok(())
                    })
                    .await?;
                    continue;
                }
            }
            let claim = Claim {
                id: ".lock".into(),
                record_type: LeaseRecordType::InitializationClaim,
                workload_identity: self.identity.clone(),
                feed_mode: self.options.feed_mode,
                worker_name: self.options.worker_name.clone(),
                expires_at: self
                    .environment
                    .utc_now()
                    .checked_add(CLAIM_DURATION)
                    .ok_or_else(|| invalid("initialization claim expiry overflow"))?,
            };
            let payload = encode(&claim)?;
            let replacing = existing.is_some();
            let outcome = if let Some(entry) = existing {
                self.retry_at(self.deadline, true, || {
                    self.store
                        .replace(&self.identity, ".lock", &entry.version, payload.clone())
                })
                .await?
            } else {
                self.retry_at(self.deadline, true, || {
                    self.store.create(&self.identity, ".lock", payload.clone())
                })
                .await?
            };
            match outcome {
                LeaseStoreMutation::Applied(version) if !version.is_empty() => return Ok(version),
                LeaseStoreMutation::AlreadyExists if !replacing => {
                    self.call(async {
                        self.environment.sleep(Duration::from_millis(100)).await;
                        Ok(())
                    })
                    .await?;
                }
                LeaseStoreMutation::NotFound | LeaseStoreMutation::VersionMismatch if replacing => {
                    self.call(async {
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

    async fn authority(&self, version: &str) -> Result<()> {
        let entry = self
            .read(".lock")
            .await?
            .ok_or_else(|| invalid("initialization claim was lost"))?;
        let claim = self.validate_claim(&entry)?;
        if entry.version != version
            || claim.worker_name != self.options.worker_name
            || claim.expires_at <= self.environment.utc_now()
        {
            return Err(invalid("initialization claim expired or was replaced"));
        }
        Ok(())
    }

    async fn leases(&self) -> Result<Vec<Lease>> {
        let view = self
            .call(super::topology::inventory_at(
                self.store,
                &EnvironmentClock(self.environment),
                &self.identity,
                self.options.feed_mode,
                self.cancellation,
                self.deadline,
                true,
            ))
            .await?;
        Ok(view.coverage)
    }

    fn validate_lease(&self, entry: &LeaseStoreEntry) -> Result<Lease> {
        validate_lease(entry, &self.identity, self.options.feed_mode)
    }

    async fn reconcile(&self, version: &str) -> Result<()> {
        self.cancellation.check()?;
        let completed = self.ready().await?;
        if completed && !self.options.verify_lease_coverage {
            return Ok(());
        }
        self.authority(version).await?;
        let topology = self.call(self.environment.ranges()).await?;
        let discovered = topology
            .iter()
            .map(|r| Bounds::new(&r.min_inclusive.to_string(), &r.max_exclusive.to_string()))
            .collect::<Result<Vec<_>>>()?;
        let leases = self.leases().await?;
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
                        pending.push(self.create_lease(range, version, &admission_open));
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
        let final_leases = self.leases().await?;
        let final_coverage = lease_coverage(&final_leases, self.cancellation).await?;
        if final_coverage
            != vec![Bounds {
                min: String::new(),
                max: "FF".into(),
            }]
        {
            return Err(invalid(
                "initialization did not establish complete durable lease coverage",
            ));
        }
        let payload = encode(&self.metadata(".info"))?;
        match self
            .retry_at(self.deadline, true, || {
                self.store.create(&self.identity, ".info", payload.clone())
            })
            .await
        {
            Ok(LeaseStoreMutation::Applied(_)) => Ok(()),
            Ok(LeaseStoreMutation::AlreadyExists) => {
                if self.ready().await? {
                    Ok(())
                } else {
                    Err(invalid(
                        "completion marker conflict without a readable marker",
                    ))
                }
            }
            Ok(_) => Err(invalid("invalid completion marker create outcome")),
            Err(error) if self.can_reconcile(&error) => {
                let result = self.ready().await;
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

    async fn create_lease(
        &self,
        range: Bounds,
        version: &str,
        admission_open: &AtomicBool,
    ) -> Result<()> {
        let lease = Lease {
            id: range.id(),
            record_type: LeaseRecordType::Lease,
            workload_identity: self.identity.clone(),
            feed_mode: self.options.feed_mode,
            feed_range: LeaseFeedRange { range },
            owner: None,
            continuation_token: None,
            last_heartbeat_at: None,
            processed_at: None,
            created_by_handoff_id: None,
            pending_handoff_id: None,
        };
        let payload = encode(&lease)?;
        match self
            .retry_with_authority(
                self.deadline,
                true,
                Some((version, admission_open)),
                false,
                || {
                    self.store
                        .create(&self.identity, &lease.id, payload.clone())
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
                self.validate_lease(&entry)?;
                Ok(())
            }
            Ok(_) => Err(invalid("invalid lease create outcome")),
            Err(error) if self.can_reconcile(&error) => {
                let result = self.read(&lease.id).await;
                if result.as_ref().is_err_and(RunCancellation::is_canceled) {
                    return Err(error);
                }
                let Some(entry) = result? else {
                    return Err(error);
                };
                self.validate_lease(&entry)?;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

pub(crate) fn validate_lease(
    entry: &LeaseStoreEntry,
    identity: &str,
    mode: ChangeFeedMode,
) -> Result<Lease> {
    validate_entry(entry, &entry.id)?;
    let mut lease: Lease = decode(&entry.payload)?;
    if lease.record_type != LeaseRecordType::Lease {
        return Err(invalid("incompatible record_type in range lease"));
    }
    let range = Bounds::new(&lease.feed_range.range.min, &lease.feed_range.range.max)?;
    if lease.id != entry.id
        || lease.workload_identity != identity
        || lease.feed_mode != mode
        || range.id() != lease.id
        || lease
            .continuation_token
            .as_ref()
            .is_some_and(|s| s.trim().is_empty())
        || lease.owner.as_ref().is_some_and(|s| s.trim().is_empty())
        || (lease.owner.is_some() && lease.last_heartbeat_at.is_none())
    {
        return Err(invalid("incompatible range lease fields"));
    }
    lease.feed_range.range = range;
    Ok(lease)
}

pub(crate) fn validate_completion(
    entry: &LeaseStoreEntry,
    identity: &str,
    mode: ChangeFeedMode,
) -> Result<()> {
    validate_entry(entry, ".info")?;
    let metadata: Metadata = decode(&entry.payload)?;
    if metadata.record_type != LeaseRecordType::Info {
        return Err(invalid("incompatible record_type in workload completion"));
    }
    if metadata.id != ".info"
        || metadata.workload_identity != identity
        || metadata.feed_mode != mode
    {
        return Err(invalid("incompatible workload completion"));
    }
    Ok(())
}

pub(crate) fn validate_claim_record(
    entry: &LeaseStoreEntry,
    identity: &str,
    mode: ChangeFeedMode,
) -> Result<()> {
    let claim: Claim = decode(&entry.payload)?;
    if entry.version.is_empty()
        || claim.id != ".lock"
        || entry.id != claim.id
        || claim.record_type != LeaseRecordType::InitializationClaim
        || claim.workload_identity != identity
        || claim.feed_mode != mode
        || claim.worker_name.trim().is_empty()
    {
        return Err(invalid("invalid initialization claim record"));
    }
    Ok(())
}
fn validate_entry(entry: &LeaseStoreEntry, expected_id: &str) -> Result<()> {
    if entry.id != expected_id || entry.version.is_empty() {
        return Err(invalid(
            "provider returned a mismatched record ID or blank version",
        ));
    }
    Ok(())
}

async fn lease_coverage(leases: &[Lease], cancellation: &RunCancellation) -> Result<Vec<Bounds>> {
    let sorted = sorted_cooperatively(
        leases
            .iter()
            .enumerate()
            .map(|(index, lease)| (lease.feed_range.range.clone(), index))
            .collect(),
        cancellation,
    )
    .await?;
    let mut result: Vec<Bounds> = Vec::new();
    let mut previous: Option<&Lease> = None;
    for (position, (range, index)) in sorted.into_iter().enumerate() {
        if position % 1024 == 0 {
            azure_core::async_runtime::get_async_runtime()
                .yield_now()
                .await;
            cancellation.check()?;
        }
        let lease = &leases[index];
        if let Some(previous) = previous {
            if range.min < previous.feed_range.range.max {
                return Err(invalid(&format!(
                    "overlapping persisted leases: {} and {}",
                    previous.id, lease.id
                )));
            }
        }
        if let Some(last) = result.last_mut() {
            if range.min == last.max {
                last.max = range.max;
                previous = Some(lease);
                continue;
            }
        }
        result.push(range);
        previous = Some(lease);
    }
    Ok(result)
}

async fn match_ranges(
    discovered: Vec<Bounds>,
    coverage: &[Bounds],
    mut compared: impl FnMut(),
    cancellation: &RunCancellation,
) -> Result<Vec<Bounds>> {
    let discovered = sorted_cooperatively(discovered, cancellation).await?;
    let mut cursor = "";
    for (index, range) in discovered.iter().enumerate() {
        if index % 1024 == 0 {
            azure_core::async_runtime::get_async_runtime()
                .yield_now()
                .await;
            cancellation.check()?;
        }
        if range.min != cursor {
            return Err(invalid("source topology has gaps or overlapping ranges"));
        }
        cursor = &range.max;
    }
    if cursor != "FF" {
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
            if existing.max <= range.min {
                current = stored.next();
                continue;
            }
            if existing.min >= range.max {
                break;
            }
            if existing.min <= range.min && range.max <= existing.max {
                covered = true;
                break;
            }
            return Err(invalid(&format!(
                "partial overlap for discovered interval [{}, {})",
                range.min, range.max
            )));
        }
        if !covered {
            missing.push(range);
        }
    }
    Ok(missing)
}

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

pub(super) fn required_nullable<'de, D, T>(
    deserializer: D,
) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer)
}

async fn bounded<F: Future<Output = Result<T>>, T>(
    environment: &dyn Environment,
    deadline: Instant,
    future: F,
) -> Result<T> {
    let remaining = deadline
        .checked_duration_since(environment.now())
        .filter(|duration| !duration.is_zero())
        .ok_or_else(timeout)?;
    match select(Box::pin(future), Box::pin(environment.sleep(remaining))).await {
        Either::Left((result, _)) => result,
        Either::Right(_) => Err(timeout()),
    }
}

fn timeout() -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
        .with_message("workload initialization wait timed out; issued writes may have committed")
        .build()
}

fn invalid(message: &str) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::BadRequest))
        .with_message(message.to_owned())
        .build()
}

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

fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(value)
        .map_err(|error| invalid_source("could not encode coordination record", error))
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    serde_json::from_slice(bytes)
        .map_err(|error| invalid_source(&format!("invalid coordination record: {error}"), error))
}

#[cfg(feature = "__internal_mocking")]
#[doc(hidden)]
pub mod test_support;

#[cfg(test)]
mod tests;
