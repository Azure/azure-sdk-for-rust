// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/03-single-lease-ownership.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Conditional lease ownership and independent renewal, without feed processing.

use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use super::{
    checkpoint::CheckpointState,
    diagnostics::{ChangeFeedProcessorPhase as DiagnosticPhase, DiagnosticEvent, Phase},
};
use async_lock::Mutex;
use azure_core::{async_runtime::get_async_runtime, http::StatusCode};
use futures::{
    channel::oneshot,
    future::{select, AbortHandle, Abortable, BoxFuture, Either, Shared},
    stream::FuturesUnordered,
    FutureExt, StreamExt,
};
use time::OffsetDateTime;

use crate::{
    change_feed::{
        processor::{
            bootstrap::WORKLOAD_IDENTITY_SEPARATOR,
            cancellation::RunCancellation,
            errors::with_status as failure,
            lease_store::{lease_id, list_leases, validate_lease, LeaseDocument},
        },
        ChangeFeedLeaseStore, LeaseStoreMutation, LeaseStoreRetryDisposition,
        LeaseStoreWriteOutcome, LEASE_OPERATION_TIMEOUT,
    },
    clock::Clock,
    models::ChangeFeedMode,
    CosmosError, CosmosErrorBuilder, Result,
};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
pub(super) const ACQUIRE_INTERVAL: Duration = Duration::from_secs(10);
pub(super) const EXPIRATION: time::Duration = time::Duration::seconds(90);

// ============================================================================
// Ownership manager & per-lease background task
// ============================================================================

type WakeCallback = Arc<dyn Fn() + Send + Sync>;
type SharedWakeCallback = Arc<std::sync::Mutex<Option<WakeCallback>>>;

/// Shared trigger allowing an ended `OwnedLease` to re-arm periodic lease scanning.
struct AcquireScanTrigger {
    next_acquire_check: Arc<std::sync::Mutex<Option<Instant>>>,
    wake_callback: SharedWakeCallback,
    clock: Clock,
    cancellation: Arc<RunCancellation>,
}

impl AcquireScanTrigger {
    fn arm(&self) {
        if self.cancellation.is_requested() {
            return;
        }
        let target = self.clock.now() + ACQUIRE_INTERVAL;
        {
            let mut next = self
                .next_acquire_check
                .lock()
                .expect("next acquire check mutex");
            *next = Some(next.map_or(target, |existing| existing.min(target)));
        }
        if let Some(wake) = self
            .wake_callback
            .lock()
            .expect("ownership wake callback mutex")
            .as_ref()
            .cloned()
        {
            wake();
        }
    }
}

/// Outcome of one acquisition scan, preserving any leases acquired before an error.
pub(super) struct AcquireScanOutcome {
    pub(super) acquired: Vec<Arc<OwnedLease>>,
    pub(super) error: Option<CosmosError>,
}

/// Retains ownership tasks for one initialized workload, without feed processing.
///
/// Renewals run independently per lease and serialize with release. Call
/// [`stop()`](Self::stop) and await confirmed cleanup before discarding this handle.
/// Dropping it cancels local tasks but cannot confirm that stored owners were cleared.
pub struct LeaseOwnershipManager {
    lease_renewal_tasks: std::sync::Mutex<Vec<Arc<LeaseRenewalTask>>>,
    stopped: AtomicBool,
    cancellation: Arc<RunCancellation>,
    lease_store: Arc<dyn ChangeFeedLeaseStore>,
    clock: Clock,
    workload_identity: String,
    worker: String,
    change_feed_mode: ChangeFeedMode,
    deferred_interval: std::sync::Mutex<Option<Duration>>,
    next_acquire_check: Arc<std::sync::Mutex<Option<Instant>>>,
    wake_callback: SharedWakeCallback,
    acquire_scan_trigger: Arc<AcquireScanTrigger>,
}

impl LeaseOwnershipManager {
    /// Acquires available (unowned or expired) leases for a bootstrapped workload,
    /// spawning independent renewal tasks and cleaning up on startup failure.
    pub(crate) async fn start(
        lease_store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Clock,
        workload_identity: String,
        worker: String,
        change_feed_mode: ChangeFeedMode,
        cancellation: Arc<RunCancellation>,
    ) -> Result<Self> {
        if cancellation.diagnostics().is_none() {
            let workload = workload_identity
                .split(WORKLOAD_IDENTITY_SEPARATOR)
                .next()
                .unwrap_or(&workload_identity);
            cancellation.initialize_diagnostics(workload, &worker);
        }
        let next_acquire_check = Arc::new(std::sync::Mutex::new(None));
        let wake_callback = Arc::new(std::sync::Mutex::new(None));
        let acquire_scan_trigger = Arc::new(AcquireScanTrigger {
            next_acquire_check: next_acquire_check.clone(),
            wake_callback: wake_callback.clone(),
            clock: clock.clone(),
            cancellation: cancellation.clone(),
        });
        let lease_ownership_manager = Self {
            lease_renewal_tasks: std::sync::Mutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
            cancellation: cancellation.clone(),
            lease_store: lease_store.clone(),
            clock: clock.clone(),
            workload_identity: workload_identity.clone(),
            worker: worker.clone(),
            change_feed_mode,
            deferred_interval: std::sync::Mutex::new(None),
            next_acquire_check,
            wake_callback,
            acquire_scan_trigger,
        };
        if let Some(error) = lease_ownership_manager.acquire_available().await.error {
            return match lease_ownership_manager.stop().await {
                Ok(()) => Err(error),
                Err(cleanup) => {
                    if RunCancellation::is_canceled(&error) {
                        Err(
                            CosmosErrorBuilder::from_error(RunCancellation::unconfirmed(cleanup))
                                .with_context(
                                    "failed to release acquired leases while canceling startup",
                                )
                                .build(),
                        )
                    } else {
                        Err(CosmosErrorBuilder::from_error(error)
                            .with_context(format!(
                                "failed to release acquired leases after startup error: {cleanup}"
                            ))
                            .build())
                    }
                }
            };
        }
        Ok(lease_ownership_manager)
    }

    /// Acquires all unowned or expired leases not already actively held by this manager.
    ///
    /// Always returns any leases confirmed before an error so callers can enqueue them
    /// for polling without stranding active heartbeats.
    pub(super) async fn acquire_available(&self) -> AcquireScanOutcome {
        let all_lease_documents = match list_leases(
            self.lease_store.as_ref(),
            &self.clock,
            &self.workload_identity,
            self.change_feed_mode,
            &self.cancellation,
            self.clock.now() + LEASE_OPERATION_TIMEOUT,
        )
        .await
        {
            Ok(documents) => documents,
            Err(error) => {
                if !RunCancellation::is_canceled(&error) {
                    self.defer_acquire_check();
                }
                return AcquireScanOutcome {
                    acquired: Vec::new(),
                    error: Some(error),
                };
            }
        };

        let mut newly_owned_leases = Vec::new();
        let mut next_scan_delay: Option<Duration> = None;
        let mut scan_error: Option<CosmosError> = None;

        for lease_document in &all_lease_documents {
            if let Err(error) = self.cancellation.check() {
                scan_error = Some(error);
                break;
            }
            if self.is_actively_owned(&lease_document.id) {
                continue;
            }

            let utc_now = self.clock.utc_now();
            if !is_acquirable(lease_document, utc_now) {
                // Held by another active worker; re-scan once this lease could expire.
                let expiry_wait = time_until_lease_expires(lease_document, utc_now);
                next_scan_delay = Some(next_scan_delay.map_or(expiry_wait, |d| d.min(expiry_wait)));
                continue;
            }

            match OwnedLease::acquire_with_cancellation(
                self.lease_store.clone(),
                self.clock.clone(),
                &self.workload_identity,
                &self.worker,
                self.change_feed_mode,
                &lease_document.id,
                self.cancellation.clone(),
            )
            .await
            {
                Ok(owned_lease) => {
                    self.spawn_lease_renewal(owned_lease.clone(), lease_document.id.clone());
                    newly_owned_leases.push(owned_lease);
                }
                Err(error)
                    if self.cancellation.check().is_ok() && is_takeover_contention(&error) =>
                {
                    // Another worker claimed or renewed this lease concurrently; re-scan later.
                    next_scan_delay =
                        Some(next_scan_delay.map_or(ACQUIRE_INTERVAL, |d| d.min(ACQUIRE_INTERVAL)));
                }
                Err(error) => {
                    scan_error = Some(error);
                    break;
                }
            }
            if let Err(error) = self.cancellation.check() {
                scan_error = Some(error);
                break;
            }
        }

        // Schedule the next scan if unacquired leases remain or a non-cancel error interrupted the scan.
        let effective_delay = if scan_error
            .as_ref()
            .is_some_and(|err| !RunCancellation::is_canceled(err))
        {
            Some(ACQUIRE_INTERVAL)
        } else {
            next_scan_delay.map(|delay| delay.min(ACQUIRE_INTERVAL))
        };
        *self
            .next_acquire_check
            .lock()
            .expect("next acquire check mutex") =
            effective_delay.map(|delay| self.clock.now() + delay);

        AcquireScanOutcome {
            acquired: newly_owned_leases,
            error: scan_error,
        }
    }

    /// Flushes required Deferred progress, then stops renewal and releases leases.
    ///
    /// Deferred draining retains necessary ownership maintenance and the bounded
    /// checkpoint retry policy. Each release receives the 30-second lease-operation budget
    /// after prior in-flight work settles. Independent acquisitions drain and release concurrently.
    ///
    /// # Errors
    ///
    /// Returns checkpoint, renewal, expiry, conditional-release, timeout, or unconfirmed
    /// cleanup failures. Repeated calls retain the same confirmed outcome.
    pub async fn stop(&self) -> Result<()> {
        self.stopped.store(true, Ordering::SeqCst);
        self.cancellation.request();
        let mut settled_count = 0;
        let mut stop_error = None;
        loop {
            let tasks = {
                let guard = self
                    .lease_renewal_tasks
                    .lock()
                    .expect("ownership lease_renewal_tasks mutex");
                if settled_count >= guard.len() {
                    break;
                }
                let slice = guard[settled_count..].to_vec();
                settled_count = guard.len();
                slice
            };
            for task in &tasks {
                if !task.owned_lease.is_deferred() {
                    task.owned_lease.request_release();
                }
            }
            let mut pending: FuturesUnordered<_> = tasks
                .iter()
                .map(|task| {
                    let completion = task.completion.clone();
                    let id = task.id.clone();
                    async move { (id, completion.await) }
                })
                .collect();
            while let Some((id, result)) = pending.next().await {
                if let Err(error) = result {
                    stop_error = Some(match stop_error {
                        None => error,
                        Some(primary) => CosmosErrorBuilder::from_error(primary)
                            .with_context(format!("lease {id} also failed: {error}"))
                            .build(),
                    });
                }
            }
        }
        stop_error.map_or(Ok(()), |error| Err(RunCancellation::unconfirmed(error)))
    }

    /// Returns whether this ownership manager has not been stopped.
    ///
    /// This is a local lifecycle flag, not a lease-validity or service-health claim.
    pub fn is_running(&self) -> bool {
        !self.stopped.load(Ordering::SeqCst) && !self.cancellation.is_requested()
    }

    /// Returns the shared signal for this run without creating independent cancellation state.
    pub fn cancellation(&self) -> Arc<RunCancellation> {
        self.cancellation.clone()
    }

    /// Returns the workload's configured change feed mode.
    pub(super) fn change_feed_mode(&self) -> ChangeFeedMode {
        self.change_feed_mode
    }

    /// Returns the clock used by this ownership manager.
    pub(super) fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Returns snapshots of all currently tracked owned leases.
    pub(super) fn owned_leases(&self) -> Vec<Arc<OwnedLease>> {
        self.lease_renewal_tasks
            .lock()
            .expect("ownership lease_renewal_tasks mutex")
            .iter()
            .map(|task| task.owned_lease.clone())
            .collect()
    }

    /// Applies the Deferred checkpoint interval to existing and future owned leases.
    pub(super) fn set_deferred(&self, interval: Duration) {
        *self
            .deferred_interval
            .lock()
            .expect("checkpoint policy mutex") = Some(interval);
        for owned_lease in self.owned_leases() {
            owned_lease.set_deferred(interval);
        }
    }

    /// Returns when this manager should next scan for newly unowned or expired leases, if any.
    pub(super) fn next_acquire_check(&self) -> Option<Instant> {
        *self
            .next_acquire_check
            .lock()
            .expect("next acquire check mutex")
    }

    /// Defers the next expired-lease scan by `ACQUIRE_INTERVAL` after a transient scan failure.
    pub(super) fn defer_acquire_check(&self) {
        *self
            .next_acquire_check
            .lock()
            .expect("next acquire check mutex") = Some(self.clock.now() + ACQUIRE_INTERVAL);
    }

    /// Registers a wake callback invoked when an ended lease re-arms periodic acquisition.
    pub(super) fn set_wake_callback(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        *self
            .wake_callback
            .lock()
            .expect("ownership wake callback mutex") = Some(wake);
    }

    /// Returns whether this manager currently holds an active ownership task for `lease_id`.
    fn is_actively_owned(&self, lease_id: &str) -> bool {
        self.lease_renewal_tasks
            .lock()
            .expect("ownership lease_renewal_tasks mutex")
            .iter()
            .any(|task| task.id == lease_id && task.owned_lease.has_authority())
    }

    /// Registers an owned lease and spawns its independent renewal task.
    fn spawn_lease_renewal(&self, owned_lease: Arc<OwnedLease>, id: String) {
        owned_lease.set_acquire_scan_trigger(self.acquire_scan_trigger.clone());
        owned_lease.diagnostic_event(
            DiagnosticEvent::OwnershipChanged,
            DiagnosticPhase::Acquisition,
            "Lease acquisition confirmed; normal processing is eligible.",
        );
        if let Some(interval) = *self
            .deferred_interval
            .lock()
            .expect("checkpoint policy mutex")
        {
            owned_lease.set_deferred(interval);
        }
        let mut tasks = self
            .lease_renewal_tasks
            .lock()
            .expect("ownership lease_renewal_tasks mutex");
        // Replace any previously ended renewal task for this lease ID once re-acquired.
        tasks.retain(|task| task.id != id || task.owned_lease.has_authority());
        tasks.push(Arc::new(LeaseRenewalTask::spawn(owned_lease, id)));
    }
}

/// Handle to one lease's background renewal and release task.
struct LeaseRenewalTask {
    id: String,
    owned_lease: Arc<OwnedLease>,
    // Retained so the channel stays open in production builds; only triggered in
    // `__internal_mocking` tests to release a single lease independently.
    #[cfg_attr(not(feature = "__internal_mocking"), allow(dead_code))]
    stop_sender: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    abort_handle: AbortHandle,
    completion: Shared<BoxFuture<'static, Result<()>>>,
}

impl LeaseRenewalTask {
    /// Spawns the background renewal/release loop for `owned_lease`.
    ///
    /// Keeps an `abort_handle` so `Drop` cancels the loop if the manager is dropped without
    /// calling `stop()`, and a test-only `stop_sender` for single-lease release tests.
    fn spawn(owned_lease: Arc<OwnedLease>, id: String) -> Self {
        let (stop_signal_sender, stop_signal_receiver) = oneshot::channel();
        let (abort_handle, abort_registration) = AbortHandle::new_pair();
        let lease_for_task = owned_lease.clone();
        let completion = spawn_shared_task("ownership", async move {
            // Guarantees ownership ends even if the renewal loop panics or aborts.
            let active_guard = MutationGuard::new(&lease_for_task);
            let run_outcome =
                Abortable::new(lease_for_task.run(stop_signal_receiver), abort_registration).await;
            drop(active_guard);

            run_outcome.unwrap_or_else(|_| {
                Err(failure(
                    StatusCode::RequestTimeout,
                    "ownership task canceled; cleanup is unconfirmed",
                ))
            })
        });

        Self {
            id,
            owned_lease,
            stop_sender: std::sync::Mutex::new(Some(stop_signal_sender)),
            abort_handle,
            completion,
        }
    }

    /// Requests release of this single lease in ownership tests.
    #[cfg(feature = "__internal_mocking")]
    fn request_stop(&self) {
        self.owned_lease.request_release();
        if let Some(stop_sender) = self
            .stop_sender
            .lock()
            .expect("ownership stop mutex")
            .take()
        {
            let _ = stop_sender.send(());
        }
    }
}

impl Drop for LeaseRenewalTask {
    fn drop(&mut self) {
        self.owned_lease.end_ownership();
        self.abort_handle.abort();
    }
}

// ============================================================================
// Single owned lease state machine
// ============================================================================

/// Explicit lifecycle state of an [`OwnedLease`], stored in a single lock-free `AtomicU8`.
///
/// Kept outside `OwnedLease::state` (whose async mutex is held across network I/O) so `Drop`
/// guards, shutdown, and ready-queue checks stay synchronous and non-blocking, while preventing
/// impossible flag combinations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum LeaseLifecycle {
    /// Confirmed ownership; eligible for polling, heartbeats, and checkpoints.
    Active = 0,
    /// Paused while resolving a `410 Gone` topology event. A physical merge returns to
    /// `Active`; a confirmed multi-child split advances to `Splitting`.
    Suspended = 1,
    /// Confirmed split is creating child leases from persisted parent progress;
    /// heartbeats continue until parent deletion, while polling and Deferred parent
    /// checkpoints are frozen.
    Splitting = 2,
    /// Graceful release requested; no new polls, heartbeats, or Eager checkpoints are
    /// admitted, while confirmed authority is retained until conditional release finishes.
    Releasing = 3,
    /// Parent lease was deleted after a split; the renewal task exits `Ok(())` without release.
    Deleted = 4,
    /// Ownership ended (expired, lost, failed, aborted, or released).
    Ended = 5,
}

impl LeaseLifecycle {
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Active,
            1 => Self::Suspended,
            2 => Self::Splitting,
            3 => Self::Releasing,
            4 => Self::Deleted,
            _ => Self::Ended,
        }
    }
}

/// Serialized lease document, optimistic concurrency token, and next renewal deadline.
pub(super) struct OwnedLeaseState {
    pub(super) lease: LeaseDocument,
    pub(super) optimistic_concurrency_token: String,
    pub(super) next_renewal: Instant,
}

/// Confirmed ownership handle for one logical partition lease.
pub(crate) struct OwnedLease {
    pub(super) lease_store: Arc<dyn ChangeFeedLeaseStore>,
    pub(super) clock: Clock,
    pub(super) workload_identity: String,
    pub(super) state: Mutex<OwnedLeaseState>,
    lifecycle: AtomicU8,
    split_started: AtomicBool,
    pub(super) cancellation: Arc<RunCancellation>,
    pub(super) termination: std::sync::Mutex<Option<CosmosError>>,
    pub(super) checkpoint_state: std::sync::Mutex<CheckpointState>,
    acquire_scan_trigger: std::sync::Mutex<Option<Arc<AcquireScanTrigger>>>,
}

/// Drop guard that ends ownership if an in-flight mutation is not confirmed.
pub(super) struct MutationGuard<'a> {
    owned_lease: &'a OwnedLease,
    pub(super) confirmed: bool,
}

impl<'a> MutationGuard<'a> {
    /// Creates an unconfirmed guard that will end ownership on drop unless `confirmed` is set.
    pub(super) fn new(owned_lease: &'a OwnedLease) -> Self {
        Self {
            owned_lease,
            confirmed: false,
        }
    }

    /// Creates an initially confirmed guard (used when a write is not yet issued).
    pub(super) fn confirmed(owned_lease: &'a OwnedLease) -> Self {
        Self {
            owned_lease,
            confirmed: true,
        }
    }
}

impl Drop for MutationGuard<'_> {
    fn drop(&mut self) {
        if !self.confirmed {
            self.owned_lease.end_ownership();
        }
    }
}

/// Returns whether a lease is eligible for acquisition (unowned or strictly past `EXPIRATION`).
fn is_acquirable(lease_document: &LeaseDocument, utc_now: OffsetDateTime) -> bool {
    match lease_document.owner {
        None => true,
        Some(_) => lease_document.last_heartbeat_at.is_some_and(|heartbeat| {
            heartbeat
                .checked_add(EXPIRATION)
                .is_some_and(|expires| utc_now > expires)
        }),
    }
}

/// Returns how long until an actively owned lease becomes eligible for takeover, plus 1ns so
/// the next scan observes `utc_now > last_heartbeat_at + EXPIRATION`.
fn time_until_lease_expires(lease_document: &LeaseDocument, utc_now: OffsetDateTime) -> Duration {
    lease_document
        .last_heartbeat_at
        .and_then(|last_heartbeat_at| last_heartbeat_at.checked_add(EXPIRATION))
        .map(|expires| {
            let until_expiry = expires - utc_now;
            Duration::try_from(until_expiry)
                .unwrap_or(Duration::ZERO)
                .saturating_add(Duration::from_nanos(1))
        })
        .unwrap_or(ACQUIRE_INTERVAL)
}

#[derive(Debug)]
struct AcquisitionContention;

impl std::fmt::Display for AcquisitionContention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("lease is currently owned and not expired; active takeover is unavailable")
    }
}

impl std::error::Error for AcquisitionContention {}

/// Returns whether an error indicates another worker renewed or claimed the lease concurrently.
fn is_takeover_contention(error: &CosmosError) -> bool {
    if RunCancellation::is_canceled(error) {
        return false;
    }
    if error.status().status_code() == StatusCode::PreconditionFailed {
        return true;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(cause) = source {
        if cause.is::<AcquisitionContention>() {
            return true;
        }
        source = cause.source();
    }
    false
}

impl OwnedLease {
    // --- Acquisition ---

    /// Acquires one lease without run-level cancellation for unit tests.
    #[cfg(feature = "__internal_mocking")]
    async fn acquire(
        lease_store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Clock,
        workload_identity: &str,
        worker: &str,
        change_feed_mode: ChangeFeedMode,
        id: &str,
    ) -> Result<Arc<Self>> {
        Self::acquire_with_cancellation(
            lease_store,
            clock,
            workload_identity,
            worker,
            change_feed_mode,
            id,
            Arc::default(),
        )
        .await
    }

    /// Conditionally acquires an unowned or expired lease and confirms its initial heartbeat.
    async fn acquire_with_cancellation(
        lease_store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Clock,
        workload_identity: &str,
        worker: &str,
        change_feed_mode: ChangeFeedMode,
        id: &str,
        cancellation: Arc<RunCancellation>,
    ) -> Result<Arc<Self>> {
        let mut diagnostic = Phase::new(
            cancellation.diagnostics(),
            DiagnosticPhase::Acquisition,
            Some(id.to_owned()),
        );
        let result = diagnostic
            .scope(async {
                if worker.trim().is_empty() {
                    return Err(failure(
                        StatusCode::BadRequest,
                        "worker name must not be blank",
                    ));
                }
                let deadline = clock.now() + LEASE_OPERATION_TIMEOUT;
                let entry = retry(
                    lease_store.as_ref(),
                    &clock,
                    deadline,
                    false,
                    None,
                    Some(&cancellation),
                    || lease_store.read(workload_identity, id),
                )
                .await?
                .ok_or_else(|| {
                    failure(
                        StatusCode::NotFound,
                        "lease acquisition requires an existing lease",
                    )
                })?;
                let mut lease = validate_lease(&entry, workload_identity, change_feed_mode)?;
                if !is_acquirable(&lease, clock.utc_now()) {
                    return Err(CosmosError::builder()
                        .with_status(crate::CosmosStatus::new(StatusCode::Conflict))
                        .with_source(AcquisitionContention)
                        .with_message(
                            "lease is currently owned and not expired; active takeover is unavailable",
                        )
                        .build());
                }
                lease.owner = Some(worker.to_owned());
                lease.last_heartbeat_at = Some(clock.utc_now());
                let payload = serde_json::to_vec(&lease)?;
                let version = applied(
                    retry(
                        lease_store.as_ref(),
                        &clock,
                        deadline,
                        true,
                        Some(lease.last_heartbeat_at.expect("acquisition heartbeat") + EXPIRATION),
                        Some(&cancellation),
                        || {
                            lease_store.replace(
                                workload_identity,
                                id,
                                &entry.version,
                                payload.clone(),
                            )
                        },
                    )
                    .await?,
                )?;
                if clock.utc_now()
                    > lease.last_heartbeat_at.expect("acquisition heartbeat") + EXPIRATION
                {
                    return Err(failure(
                        StatusCode::Conflict,
                        "acquisition expired before confirmation",
                    ));
                }
                Ok(Self::confirmed(
                    lease_store,
                    clock,
                    workload_identity,
                    lease,
                    version,
                    cancellation,
                ))
            })
            .await;
        diagnostic.finish(
            &result,
            "Lease acquisition failed. No new processing authority was granted.",
            true,
        );
        result
    }

    /// Constructs a confirmed `OwnedLease` with its initial renewal schedule and progress state.
    fn confirmed(
        lease_store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Clock,
        workload_identity: &str,
        lease: LeaseDocument,
        optimistic_concurrency_token: String,
        cancellation: Arc<RunCancellation>,
    ) -> Arc<Self> {
        let next_renewal = clock.now() + HEARTBEAT_INTERVAL;
        let checkpoint_state = CheckpointState::new(&lease);
        Arc::new(Self {
            lease_store,
            clock,
            workload_identity: workload_identity.to_owned(),
            state: Mutex::new(OwnedLeaseState {
                lease,
                optimistic_concurrency_token,
                next_renewal,
            }),
            lifecycle: AtomicU8::new(LeaseLifecycle::Active as u8),
            split_started: AtomicBool::new(false),
            cancellation,
            termination: std::sync::Mutex::new(None),
            checkpoint_state: std::sync::Mutex::new(checkpoint_state),
            acquire_scan_trigger: std::sync::Mutex::new(None),
        })
    }

    fn set_acquire_scan_trigger(&self, trigger: Arc<AcquireScanTrigger>) {
        *self
            .acquire_scan_trigger
            .lock()
            .expect("owned lease acquire_scan_trigger mutex") = Some(trigger);
    }

    // --- Lifecycle state transitions ---

    /// Returns the current synchronous lifecycle state of this lease.
    pub(super) fn lifecycle(&self) -> LeaseLifecycle {
        LeaseLifecycle::from_u8(self.lifecycle.load(Ordering::SeqCst))
    }

    /// Returns whether this lease may admit new change feed polls or Eager checkpoints.
    pub(super) fn can_poll(&self) -> bool {
        self.lifecycle() == LeaseLifecycle::Active
    }

    /// Returns whether this lease may perform heartbeat renewals or split recovery mutations.
    pub(super) fn can_mutate(&self) -> bool {
        matches!(
            self.lifecycle(),
            LeaseLifecycle::Active | LeaseLifecycle::Suspended | LeaseLifecycle::Splitting
        )
    }

    /// Returns whether this worker still holds confirmed ownership authority (including while releasing).
    pub(super) fn has_authority(&self) -> bool {
        matches!(
            self.lifecycle(),
            LeaseLifecycle::Active
                | LeaseLifecycle::Suspended
                | LeaseLifecycle::Splitting
                | LeaseLifecycle::Releasing
        )
    }

    /// Returns whether graceful release has been requested while authority is still held.
    pub(super) fn is_releasing(&self) -> bool {
        self.lifecycle() == LeaseLifecycle::Releasing
    }

    /// Returns whether polling is suspended pending topology resolution.
    pub(super) fn is_suspended(&self) -> bool {
        self.lifecycle() == LeaseLifecycle::Suspended
    }

    /// Returns whether a confirmed split has started creating child leases from persisted parent progress.
    pub(super) fn is_splitting(&self) -> bool {
        self.lifecycle() == LeaseLifecycle::Splitting || self.split_started.load(Ordering::SeqCst)
    }

    /// Returns whether this parent lease was deleted after a split.
    pub(super) fn is_deleted(&self) -> bool {
        self.lifecycle() == LeaseLifecycle::Deleted
    }

    /// Suspends polling (`Active` -> `Suspended`) while resolving a `410 Gone` topology event.
    pub(super) fn suspend(&self) {
        let _ = self.lifecycle.compare_exchange(
            LeaseLifecycle::Active as u8,
            LeaseLifecycle::Suspended as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    /// Resumes polling (`Suspended` -> `Active`) after a physical merge preserves this lease.
    pub(super) fn resume_after_merge(&self) {
        let _ = self.lifecycle.compare_exchange(
            LeaseLifecycle::Suspended as u8,
            LeaseLifecycle::Active as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    /// Resumes polling (`Suspended | Splitting` -> `Active`) after a failed topology recovery
    /// so a later poll can retry recovery without stranding this lease. Preserves `split_started`
    /// so Deferred shutdown will not flush superseded parent progress if child creation began.
    pub(super) fn resume_after_recovery_failure(&self) {
        let mut current = self.lifecycle.load(Ordering::SeqCst);
        while matches!(
            LeaseLifecycle::from_u8(current),
            LeaseLifecycle::Suspended | LeaseLifecycle::Splitting
        ) {
            match self.lifecycle.compare_exchange(
                current,
                LeaseLifecycle::Active as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// Freezes parent checkpoints (`Active | Suspended` -> `Splitting`) once child creation begins.
    pub(super) fn begin_split(&self) {
        self.split_started.store(true, Ordering::SeqCst);
        let mut current = self.lifecycle.load(Ordering::SeqCst);
        while matches!(
            LeaseLifecycle::from_u8(current),
            LeaseLifecycle::Active | LeaseLifecycle::Suspended
        ) {
            match self.lifecycle.compare_exchange(
                current,
                LeaseLifecycle::Splitting as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// Marks this lease as releasing (`Active | Suspended | Splitting` -> `Releasing`).
    pub(super) fn request_release(&self) {
        let mut current = self.lifecycle.load(Ordering::SeqCst);
        while matches!(
            LeaseLifecycle::from_u8(current),
            LeaseLifecycle::Active | LeaseLifecycle::Suspended | LeaseLifecycle::Splitting
        ) {
            match self.lifecycle.compare_exchange(
                current,
                LeaseLifecycle::Releasing as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// Marks this parent lease deleted after confirmed split deletion.
    pub(super) fn mark_deleted(&self) {
        self.lifecycle
            .store(LeaseLifecycle::Deleted as u8, Ordering::SeqCst);
    }

    /// Ends confirmed ownership (`Active | Suspended | Splitting | Releasing` -> `Ended`),
    /// preserving `Deleted` once a split parent has been deleted.
    ///
    /// When ownership ends unexpectedly mid-run (not during graceful release or shutdown),
    /// re-arms periodic lease scanning so the worker can re-acquire the lease once eligible.
    pub(super) fn end_ownership(&self) {
        let mut current = self.lifecycle.load(Ordering::SeqCst);
        let mut ended_unexpectedly = false;
        while matches!(
            LeaseLifecycle::from_u8(current),
            LeaseLifecycle::Active
                | LeaseLifecycle::Suspended
                | LeaseLifecycle::Splitting
                | LeaseLifecycle::Releasing
        ) {
            match self.lifecycle.compare_exchange(
                current,
                LeaseLifecycle::Ended as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(previous) => {
                    ended_unexpectedly =
                        LeaseLifecycle::from_u8(previous) != LeaseLifecycle::Releasing;
                    break;
                }
                Err(actual) => current = actual,
            }
        }
        if ended_unexpectedly && !self.cancellation.is_requested() {
            if let Some(trigger) = self
                .acquire_scan_trigger
                .lock()
                .expect("owned lease acquire_scan_trigger mutex")
                .as_ref()
                .cloned()
            {
                trigger.arm();
            }
        }
    }

    // --- Renewal loop & heartbeats ---

    /// Drives periodic heartbeats until deleted, canceled, or released.
    async fn run(&self, mut stop: oneshot::Receiver<()>) -> Result<()> {
        loop {
            if self.is_deleted() {
                return Ok(());
            }
            if self.cancellation.is_requested() {
                return self.finish_run().await;
            }
            if self.is_releasing() {
                return self.release_now().await;
            }
            let due = match self
                .cancellation
                .wait(async { Ok(self.state.lock().await.next_renewal) })
                .await
            {
                Ok(due) => due,
                Err(error) if RunCancellation::is_canceled(&error) => {
                    return self.finish_run().await
                }
                Err(error) => return Err(error),
            };
            let wait = self
                .clock
                .sleep(due.saturating_duration_since(self.clock.now()));
            let signal = async {
                let _ = select(Box::pin(self.cancellation.requested()), &mut stop).await;
            };
            match select(Box::pin(wait), Box::pin(signal)).await {
                Either::Right(_) => {
                    if self.cancellation.is_requested() {
                        return self.finish_run().await;
                    }
                    return self.release_now().await;
                }
                Either::Left(_) => {}
            }
            let heartbeat = Box::pin(self.heartbeat());
            if self.is_deleted() {
                return Ok(());
            }
            let signal = async {
                let _ = select(Box::pin(self.cancellation.requested()), &mut stop).await;
            };
            match select(heartbeat, Box::pin(signal)).await {
                Either::Left((result, _)) => {
                    if self.cancellation.is_requested()
                        && self.has_authority()
                        && result.as_ref().is_err_and(RunCancellation::is_canceled)
                    {
                        return self.finish_run().await;
                    }
                    if self.is_releasing() {
                        return self.release_now().await;
                    }
                    result?;
                }
                Either::Right((_, heartbeat)) => {
                    if self.cancellation.is_requested() {
                        if !self.is_deferred() {
                            self.request_release();
                        }
                        let result = heartbeat.await;
                        match result {
                            Ok(()) => {}
                            Err(error)
                                if RunCancellation::is_canceled(&error) && self.has_authority() => {
                            }
                            Err(error) => return Err(error),
                        }
                        return self.finish_run().await;
                    }
                    heartbeat.await?;
                    return self.release_now().await;
                }
            }
        }
    }

    /// Performs one ordinary heartbeat renewal.
    async fn heartbeat(&self) -> Result<()> {
        self.heartbeat_inner(false).await
    }

    /// Runs a heartbeat renewal with diagnostics (also used during Deferred shutdown drain).
    pub(super) async fn heartbeat_inner(&self, draining: bool) -> Result<()> {
        let mut diagnostic = Phase::new(
            self.cancellation.diagnostics(),
            DiagnosticPhase::Renewal,
            Some(self.lease_id()),
        );
        let result = diagnostic.scope(self.heartbeat_mutation(draining)).await;
        diagnostic.finish(
            &result,
            "Renewal failed; ownership was not extended. Processing stops if confirmed authority has ended.",
            false,
        );
        if result.is_err() && !self.has_authority() {
            self.diagnostic_event(
                DiagnosticEvent::OwnershipChanged,
                DiagnosticPhase::Renewal,
                "Ownership ended after renewal failure; no refreshed-version release is authorized.",
            );
        }
        result
    }

    /// Conditionally replaces the lease with a fresh UTC `last_heartbeat_at` under `state` lock.
    async fn heartbeat_mutation(&self, draining: bool) -> Result<()> {
        let operation_deadline = self.clock.now() + LEASE_OPERATION_TIMEOUT;
        let lock = bounded(&self.clock, operation_deadline, async {
            Ok(self.state.lock().await)
        });
        let mut state = if draining {
            lock.await?
        } else {
            self.cancellation.wait(lock).await?
        };
        if draining
            && !self
                .checkpoint_state
                .lock()
                .expect("checkpoint_state mutex")
                .draining
        {
            return Err(RunCancellation::error());
        }
        if !self.can_mutate() {
            return Err(failure(
                StatusCode::Conflict,
                "lease acquisition has ended or is releasing",
            ));
        }
        let mut guard = MutationGuard::new(self);
        let deadline = operation_deadline.min(self.deadline(&state, LEASE_OPERATION_TIMEOUT)?);
        let mut lease = state.lease.clone();
        lease.last_heartbeat_at = Some(self.clock.utc_now());
        let payload = serde_json::to_vec(&lease)?;
        let issued = AtomicBool::new(false);
        let result = retry(
            self.lease_store.as_ref(),
            &self.clock,
            deadline,
            true,
            Some(state.lease.last_heartbeat_at.expect("confirmed heartbeat") + EXPIRATION),
            if draining {
                None
            } else {
                Some(&self.cancellation)
            },
            || async {
                issued.store(true, Ordering::SeqCst);
                self.lease_store
                    .replace(
                        &self.workload_identity,
                        &lease.id,
                        &state.optimistic_concurrency_token,
                        payload.clone(),
                    )
                    .await
            },
        )
        .await;
        let result = match result {
            Err(error)
                if !issued.load(Ordering::SeqCst) && RunCancellation::is_canceled(&error) =>
            {
                guard.confirmed = true;
                return Err(error);
            }
            result => result?,
        };
        let optimistic_concurrency_token = applied(result)?;
        if !self.has_authority() {
            if let Some(error) = self
                .termination
                .lock()
                .expect("acquisition termination mutex")
                .clone()
            {
                return Err(error);
            }
            return Err(failure(
                StatusCode::Conflict,
                "late heartbeat cannot revive ended ownership",
            ));
        }
        state.lease = lease;
        state.optimistic_concurrency_token = optimistic_concurrency_token;
        state.next_renewal = self.clock.now() + HEARTBEAT_INTERVAL;
        self.checkpoint_state
            .lock()
            .expect("checkpoint_state mutex")
            .expires = state.lease.last_heartbeat_at.expect("confirmed heartbeat") + EXPIRATION;
        guard.confirmed = true;
        Ok(())
    }

    /// Computes a monotonic operation deadline capped by `EXPIRATION`, failing if already expired.
    pub(super) fn deadline(&self, state: &OwnedLeaseState, budget: Duration) -> Result<Instant> {
        let expires = state
            .lease
            .last_heartbeat_at
            .expect("confirmed ownership heartbeat")
            + EXPIRATION;
        let remaining = expires - self.clock.utc_now();
        if remaining.is_negative() {
            self.end_ownership();
            return Err(failure(StatusCode::Conflict, "lease ownership expired"));
        }
        // The persisted policy is strictly greater-than, including at the boundary.
        let remaining = Duration::try_from(remaining)
            .expect("nonnegative bounded expiration")
            .saturating_add(Duration::from_nanos(1));
        Ok(self.clock.now() + budget.min(remaining))
    }

    // --- Shutdown & conditional release ---

    /// Settles in-flight checkpoints (or drains Deferred progress) and conditionally releases ownership.
    async fn finish_run(&self) -> Result<()> {
        if self.is_deleted() {
            return Ok(());
        }
        if self.is_deferred() {
            return self.finish_deferred().await;
        }
        self.request_release();
        let in_flight_checkpoint = self
            .checkpoint_state
            .lock()
            .expect("checkpoint_state mutex")
            .in_flight_task
            .clone();
        let mut checkpoint_error = None;
        if let Some(checkpoint) = in_flight_checkpoint {
            if let Err(error) = checkpoint.await {
                if !RunCancellation::is_canceled(&error) {
                    checkpoint_error = Some(error);
                }
            }
        }
        self.checkpoint_state
            .lock()
            .expect("checkpoint_state mutex")
            .in_flight_task = None;
        if !self.has_authority() {
            return Err(checkpoint_error
                .or_else(|| {
                    self.termination
                        .lock()
                        .expect("acquisition termination mutex")
                        .clone()
                })
                .unwrap_or_else(|| {
                    failure(
                        StatusCode::Conflict,
                        "checkpoint outcome or ownership is unconfirmed",
                    )
                }));
        }
        // A checkpoint may own the lock, independently of the renewal task.
        // Account for its original settlement without extending the cleanup deadline.
        let mut guard = MutationGuard::new(self);
        let state = bounded(
            &self.clock,
            self.clock.now() + LEASE_OPERATION_TIMEOUT,
            async { Ok(self.state.lock().await) },
        )
        .await?;
        drop(state);
        guard.confirmed = true;
        self.release_now().await
    }

    /// Releases this lease using a fresh 30-second `LEASE_OPERATION_TIMEOUT` budget.
    pub(super) async fn release_now(&self) -> Result<()> {
        self.release(self.clock.now() + LEASE_OPERATION_TIMEOUT)
            .await
    }

    /// Executes conditional lease release with diagnostics reporting.
    async fn release(&self, deadline: Instant) -> Result<()> {
        let mut diagnostic = Phase::new(
            self.cancellation.diagnostics(),
            DiagnosticPhase::Release,
            Some(self.lease_id()),
        );
        let result = diagnostic.scope(self.release_mutation(deadline)).await;
        diagnostic.finish(
            &result,
            "Conditional release failed. Remote cleanup is unconfirmed; processing remains stopped.",
            true,
        );
        if result.is_ok() {
            self.diagnostic_event(
                DiagnosticEvent::OwnershipChanged,
                DiagnosticPhase::Release,
                "Conditional lease release confirmed.",
            );
        }
        result
    }

    /// Clears `owner` conditionally via `replace`, preserving progress and last heartbeat.
    async fn release_mutation(&self, deadline: Instant) -> Result<()> {
        self.request_release();
        let _guard = MutationGuard::new(self);
        let mut state =
            bounded(&self.clock, deadline, async { Ok(self.state.lock().await) }).await?;
        if !self.has_authority() {
            if let Some(error) = self
                .termination
                .lock()
                .expect("acquisition termination mutex")
                .clone()
            {
                return Err(error);
            }
            return Err(failure(
                StatusCode::Conflict,
                "cannot release an ended acquisition",
            ));
        }
        let deadline = deadline.min(self.deadline(&state, LEASE_OPERATION_TIMEOUT)?);
        let mut lease = state.lease.clone();
        lease.owner = None;
        let payload = serde_json::to_vec(&lease)?;
        let optimistic_concurrency_token = applied(
            retry(
                self.lease_store.as_ref(),
                &self.clock,
                deadline,
                true,
                Some(state.lease.last_heartbeat_at.expect("confirmed heartbeat") + EXPIRATION),
                None,
                || {
                    self.lease_store.replace(
                        &self.workload_identity,
                        &lease.id,
                        &state.optimistic_concurrency_token,
                        payload.clone(),
                    )
                },
            )
            .await?,
        )?;
        state.lease = lease;
        state.optimistic_concurrency_token = optimistic_concurrency_token;
        Ok(())
    }

    // --- Accessors ---

    /// Emits a structured diagnostic event tagged with this acquisition's lease ID.
    pub(crate) fn diagnostic_event(
        &self,
        event: DiagnosticEvent,
        phase: DiagnosticPhase,
        message: &str,
    ) {
        if let Some(reader) = self.cancellation.diagnostics() {
            reader.event(event, Some(phase), Some(&self.lease_id()), message);
        }
    }

    /// Returns this acquisition's immutable logical EPK range.
    pub(super) fn feed_range(&self) -> crate::models::FeedRange {
        self.checkpoint_state
            .lock()
            .expect("checkpoint_state mutex")
            .feed_range
            .clone()
    }

    /// Returns this acquisition's deterministic `<min>-<max>` lease token.
    pub(crate) fn lease_id(&self) -> String {
        lease_id(&self.feed_range())
    }
}

// ============================================================================
// Shared task-spawning, timeout, retry, and mutation helpers
// ============================================================================

/// Spawns a future returning `Result<()>` on `azure_core`'s `AsyncRuntime` and returns a
/// memoized (`Shared`) join future so repeated or retried awaits observe the same outcome.
///
/// `AsyncRuntime::spawn` only accepts `Future<Output = ()>`, so a one-shot channel tunnels
/// the task's `Result<()>` back to the caller:
///
/// ```text
/// Caller (Shared completion future)          Background task (AsyncRuntime::spawn -> ())
/// ┌────────────────────────────────┐        ┌───────────────────────────────────────────┐
/// │ 1. spawned_task.await  ◄───────┼─panic?─┤ future.await -> Result<()>                │
/// │ 2. result_receiver.await ◄─────┼─Result─┤ result_sender.send(result)                │
/// └────────────────────────────────┘        └───────────────────────────────────────────┘
/// ```
pub(super) fn spawn_shared_task(
    task_label: &'static str,
    future: impl Future<Output = Result<()>> + Send + 'static,
) -> Shared<BoxFuture<'static, Result<()>>> {
    let (result_sender, result_receiver) = oneshot::channel();
    let spawned_task = get_async_runtime().spawn(Box::pin(async move {
        let _ = result_sender.send(future.await);
    }));
    async move {
        spawned_task.await.map_err(|error| {
            failure(
                StatusCode::InternalServerError,
                format!("{task_label} task failed: {error}"),
            )
        })?;
        result_receiver.await.map_err(|error| {
            failure(
                StatusCode::InternalServerError,
                format!("{task_label} outcome unavailable: {error}"),
            )
        })?
    }
    .boxed()
    .shared()
}

/// Runs `future` bounded by a monotonic `deadline` on `clock`.
pub(in crate::change_feed) async fn bounded<T>(
    clock: &Clock,
    deadline: Instant,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    let remaining = deadline
        .checked_duration_since(clock.now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| {
            failure(
                StatusCode::RequestTimeout,
                "lease operation deadline expired",
            )
        })?;
    match select(Box::pin(future), Box::pin(clock.sleep(remaining))).await {
        Either::Left((result, _)) if clock.now() < deadline => result,
        Either::Left(_) => Err(failure(
            StatusCode::RequestTimeout,
            "lease operation completed after its deadline; outcome is unconfirmed",
        )),
        Either::Right(_) => Err(failure(
            StatusCode::RequestTimeout,
            "lease operation timed out; an issued write may have committed",
        )),
    }
}

/// Retries a lease-store operation up to 6 attempts with exponential backoff (100ms..1600ms).
pub(in crate::change_feed) async fn retry<T, F, Fut>(
    lease_store: &dyn ChangeFeedLeaseStore,
    clock: &Clock,
    deadline: Instant,
    mutation: bool,
    expires: Option<OffsetDateTime>,
    cancellation: Option<&RunCancellation>,
    mut operation: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    const MAX_ATTEMPTS: u32 = 6;
    for attempt in 0..MAX_ATTEMPTS {
        if let Some(cancellation) = cancellation {
            cancellation.check()?;
        }
        if clock.now() >= deadline {
            return Err(failure(
                StatusCode::RequestTimeout,
                "lease operation deadline expired before provider call",
            ));
        }
        if expires.is_some_and(|expires| clock.utc_now() > expires) {
            return Err(failure(StatusCode::Conflict, "lease ownership expired"));
        }
        let invoked = AtomicBool::new(false);
        let result = match cancellation {
            Some(cancellation) if mutation => {
                let future = operation();
                bounded(
                    clock,
                    deadline,
                    cancellation.issued(async {
                        invoked.store(true, Ordering::SeqCst);
                        future.await
                    }),
                )
                .await
            }
            Some(cancellation) => {
                cancellation
                    .wait(bounded(clock, deadline, operation()))
                    .await
            }
            None => bounded(clock, deadline, operation()).await,
        };
        match result {
            Ok(_) if expires.is_some_and(|expires| clock.utc_now() > expires) => {
                return Err(failure(
                    StatusCode::Conflict,
                    "lease ownership expired before confirmation",
                ));
            }
            Ok(value) => return Ok(value),
            Err(mut error) => {
                let classification = lease_store.classify_error(&error);
                if mutation
                    && (cancellation.is_none()
                        || (invoked.load(Ordering::SeqCst)
                            && classification.write_outcome == LeaseStoreWriteOutcome::Unknown))
                {
                    error = RunCancellation::unconfirmed(error);
                }
                if attempt + 1 == MAX_ATTEMPTS
                    || classification.retry_disposition == LeaseStoreRetryDisposition::NonRetriable
                    || (mutation && classification.write_outcome == LeaseStoreWriteOutcome::Unknown)
                    || clock.now() >= deadline
                    || cancellation.is_some_and(RunCancellation::is_requested)
                {
                    return Err(error);
                }
                super::diagnostics::retry_scheduled(Duration::from_millis(100 << attempt));
                let wait = bounded(clock, deadline, async {
                    clock.sleep(Duration::from_millis(100 << attempt)).await;
                    Ok(())
                });
                let wait_result = match cancellation {
                    Some(cancellation) => cancellation.wait(wait).await,
                    None => wait.await,
                };
                if let Err(wait_error) = wait_result {
                    if RunCancellation::is_canceled(&wait_error) {
                        return Err(wait_error);
                    }
                    // Deadline elapsed during backoff sleep (no retry was issued): return the
                    // last confirmed provider error rather than an uncertain-write timeout.
                    return Err(error);
                }
            }
        }
    }
    unreachable!("all attempts return or retry")
}

/// Extracts the new version from a conditional replace outcome or maps mismatches to errors.
pub(super) fn applied(outcome: LeaseStoreMutation<String>) -> Result<String> {
    match outcome {
        LeaseStoreMutation::Applied(version) if !version.is_empty() => Ok(version),
        LeaseStoreMutation::NotFound => Err(failure(
            StatusCode::NotFound,
            "owned lease no longer exists",
        )),
        LeaseStoreMutation::VersionMismatch => Err(failure(
            StatusCode::PreconditionFailed,
            "lease ownership version changed",
        )),
        _ => Err(failure(
            StatusCode::BadRequest,
            "invalid lease replacement outcome",
        )),
    }
}

#[cfg(feature = "__internal_mocking")]
#[doc(hidden)]
pub mod test_support;
