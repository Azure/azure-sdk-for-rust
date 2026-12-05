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
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use super::{
    checkpoint::Progress,
    diagnostics::{ChangeFeedProcessorPhase as DiagnosticPhase, Phase},
};
use async_lock::Mutex;
use async_trait::async_trait;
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
        bootstrap::{lease_id, validate_lease, LeaseDocument},
        cancellation::RunCancellation,
        ChangeFeedLeaseStore, LeaseStoreMutation, LeaseStoreRetryDisposition,
        LeaseStoreWriteOutcome, LEASE_OPERATION_TIMEOUT,
    },
    models::ChangeFeedMode,
    CosmosError, CosmosErrorBuilder, CosmosStatus, Result,
};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
pub(super) const ACQUIRE_INTERVAL: Duration = Duration::from_secs(10);
pub(super) const EXPIRATION: time::Duration = time::Duration::seconds(90);

// ============================================================================
// Ownership manager & per-lease background task
// ============================================================================

/// Retains ownership tasks for one initialized workload, without feed processing.
///
/// Renewals run independently per lease and serialize with release. Call
/// [`stop()`](Self::stop) and await confirmed cleanup before discarding this handle.
/// Dropping it cancels local tasks but cannot confirm that stored owners were cleared.
pub struct LeaseOwnershipManager {
    leases: std::sync::Mutex<Vec<Arc<RunningLease>>>,
    stopped: AtomicBool,
    cancellation: Arc<RunCancellation>,
    store: Arc<dyn ChangeFeedLeaseStore>,
    clock: Arc<dyn Clock>,
    identity: String,
    worker: String,
    mode: ChangeFeedMode,
    deferred_interval: std::sync::Mutex<Option<Duration>>,
    next_acquire_check: std::sync::Mutex<Option<Instant>>,
}

impl LeaseOwnershipManager {
    /// Acquires available (unowned or expired) leases for a bootstrapped workload,
    /// spawning independent renewal tasks and cleaning up on startup failure.
    pub(crate) async fn start(
        store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Arc<dyn Clock>,
        identity: String,
        worker: String,
        mode: ChangeFeedMode,
        cancellation: Arc<RunCancellation>,
    ) -> Result<Self> {
        if cancellation.diagnostics().is_none() {
            let workload = identity
                .split(super::bootstrap::WORKLOAD_IDENTITY_SEPARATOR)
                .next()
                .unwrap_or(&identity);
            cancellation.initialize_diagnostics(workload, &worker);
        }
        let runtime = Self {
            leases: std::sync::Mutex::new(Vec::new()),
            stopped: AtomicBool::new(false),
            cancellation: cancellation.clone(),
            store: store.clone(),
            clock: clock.clone(),
            identity: identity.clone(),
            worker: worker.clone(),
            mode,
            deferred_interval: std::sync::Mutex::new(None),
            next_acquire_check: std::sync::Mutex::new(None),
        };
        if let Err(error) = runtime.acquire_available().await {
            return match runtime.stop().await {
                Ok(()) => Err(error),
                Err(cleanup) => {
                    if RunCancellation::is_canceled(&error) {
                        Err(
                            CosmosErrorBuilder::from_error(RunCancellation::unconfirmed(cleanup))
                                .with_context("canceled ownership startup cleanup failed")
                                .build(),
                        )
                    } else {
                        Err(CosmosErrorBuilder::from_error(error)
                            .with_context(format!(
                                "ownership startup cleanup also failed: {cleanup}"
                            ))
                            .build())
                    }
                }
            };
        }
        Ok(runtime)
    }

    /// Acquires all unowned or expired leases not already actively held by this runtime.
    pub(super) async fn acquire_available(&self) -> Result<Vec<Arc<Acquisition>>> {
        let view = super::topology::list_leases(
            self.store.as_ref(),
            self.clock.as_ref(),
            &self.identity,
            self.mode,
            &self.cancellation,
            self.clock.now() + LEASE_OPERATION_TIMEOUT,
            false,
        )
        .await?;
        let mut added = Vec::new();
        let mut soonest_wait: Option<Duration> = None;
        for lease in &view.leases {
            self.cancellation.check()?;
            let owned_locally = self
                .leases
                .lock()
                .expect("ownership leases mutex")
                .iter()
                .any(|running| {
                    running.id == lease.id && running.acquisition.active.load(Ordering::SeqCst)
                });
            if owned_locally {
                continue;
            }
            let utc_now = self.clock.utc_now();
            if !is_acquirable(lease, utc_now) {
                let remaining = lease
                    .last_heartbeat_at
                    .map(|hb| {
                        let delta = hb + EXPIRATION - utc_now;
                        Duration::try_from(delta)
                            .unwrap_or(Duration::ZERO)
                            .saturating_add(Duration::from_nanos(1))
                    })
                    .unwrap_or(ACQUIRE_INTERVAL);
                soonest_wait = Some(soonest_wait.map_or(remaining, |cur| cur.min(remaining)));
                continue;
            }
            let taking_over = lease.owner.is_some();
            match Acquisition::acquire_with_cancellation(
                self.store.clone(),
                self.clock.clone(),
                &self.identity,
                &self.worker,
                self.mode,
                &lease.id,
                self.cancellation.clone(),
            )
            .await
            {
                Ok(acquisition) => {
                    self.track(acquisition.clone(), lease.id.clone());
                    added.push(acquisition);
                }
                Err(error)
                    if taking_over
                        && matches!(
                            error.status().status_code(),
                            StatusCode::Conflict | StatusCode::PreconditionFailed
                        ) =>
                {
                    // Another worker renewed or won the takeover race; re-check later.
                    soonest_wait = Some(
                        soonest_wait.map_or(ACQUIRE_INTERVAL, |cur| cur.min(ACQUIRE_INTERVAL)),
                    );
                }
                Err(error) => return Err(error),
            }
            self.cancellation.check()?;
        }
        *self
            .next_acquire_check
            .lock()
            .expect("next acquire check mutex") =
            soonest_wait.map(|wait| self.clock.now() + wait.min(ACQUIRE_INTERVAL));
        Ok(added)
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
        self.stop_from(0).await.1
    }

    /// Stops and settles tracked leases starting at `settled_count`, returning the new watermark.
    pub(super) async fn stop_from(&self, mut settled_count: usize) -> (usize, Result<()>) {
        self.stopped.store(true, Ordering::SeqCst);
        self.cancellation.request();
        let mut stop_error = None;
        loop {
            let leases = {
                let guard = self.leases.lock().expect("ownership leases mutex");
                if settled_count >= guard.len() {
                    break;
                }
                let slice = guard[settled_count..].to_vec();
                settled_count = guard.len();
                slice
            };
            for lease in &leases {
                if !lease.acquisition.is_deferred() {
                    lease.acquisition.request_release();
                }
            }
            let mut pending: FuturesUnordered<_> = leases
                .iter()
                .map(|lease| {
                    let completion = lease.completion.clone();
                    let id = lease.id.clone();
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
        let outcome = stop_error.map_or(Ok(()), |error| Err(RunCancellation::unconfirmed(error)));
        (settled_count, outcome)
    }

    /// Returns whether this ownership runtime has not been stopped.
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
    pub(super) fn mode(&self) -> ChangeFeedMode {
        self.mode
    }

    /// Returns the clock used by this ownership runtime.
    pub(super) fn clock(&self) -> &dyn Clock {
        self.clock.as_ref()
    }

    /// Returns snapshots of all currently tracked lease acquisitions.
    pub(super) fn acquisitions(&self) -> Vec<Arc<Acquisition>> {
        self.leases
            .lock()
            .expect("ownership leases mutex")
            .iter()
            .map(|lease| lease.acquisition.clone())
            .collect()
    }

    /// Applies the Deferred checkpoint interval to existing and future acquisitions.
    pub(super) fn set_deferred(&self, interval: Duration) {
        *self
            .deferred_interval
            .lock()
            .expect("checkpoint policy mutex") = Some(interval);
        for acquisition in self.acquisitions() {
            acquisition.set_deferred(interval);
        }
    }

    /// Returns when the runtime should next scan for newly unowned or expired leases, if any.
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

    /// Registers an acquired lease and spawns its independent renewal task.
    fn track(&self, acquisition: Arc<Acquisition>, id: String) {
        acquisition.diagnostic_event(
            "cfp.ownership_changed",
            DiagnosticPhase::Acquisition,
            "Lease acquisition confirmed; normal processing is eligible.",
        );
        if let Some(interval) = *self
            .deferred_interval
            .lock()
            .expect("checkpoint policy mutex")
        {
            acquisition.set_deferred(interval);
        }
        self.leases
            .lock()
            .expect("ownership leases mutex")
            .push(Arc::new(RunningLease::start(acquisition, id)));
    }
}

/// Handle to one lease's background renewal and release task.
struct RunningLease {
    id: String,
    acquisition: Arc<Acquisition>,
    // Retain the individual release sender; channel closure must not request release.
    _stop: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    abort: AbortHandle,
    completion: Shared<BoxFuture<'static, Result<()>>>,
}

impl RunningLease {
    /// Spawns the background renewal/release loop for `acquisition`.
    fn start(acquisition: Arc<Acquisition>, id: String) -> Self {
        let (stop, request) = oneshot::channel();
        let (finished, result) = oneshot::channel();
        let (abort, registration) = AbortHandle::new_pair();
        let running = acquisition.clone();
        let task = get_async_runtime().spawn(Box::pin(async move {
            let _task_end = MutationGuard {
                active: &running.active,
                confirmed: false,
            };
            let outcome = Abortable::new(running.run(request), registration).await;
            running.active.store(false, Ordering::SeqCst);
            let outcome = outcome.unwrap_or_else(|_| {
                Err(failure(
                    StatusCode::RequestTimeout,
                    "ownership task canceled; cleanup is unconfirmed",
                ))
            });
            let _ = finished.send(outcome);
        }));
        let completion = async move {
            task.await.map_err(|error| {
                failure(
                    StatusCode::InternalServerError,
                    format!("ownership task failed: {error}"),
                )
            })?;
            result.await.map_err(|error| {
                failure(
                    StatusCode::InternalServerError,
                    format!("ownership completion unavailable: {error}"),
                )
            })?
        }
        .boxed()
        .shared();
        Self {
            id,
            acquisition,
            _stop: std::sync::Mutex::new(Some(stop)),
            abort,
            completion,
        }
    }

    /// Requests release of this single lease in ownership tests.
    #[cfg(feature = "__internal_mocking")]
    fn request_stop(&self) {
        self.acquisition.request_release();
        if let Some(stop) = self._stop.lock().expect("ownership stop mutex").take() {
            let _ = stop.send(());
        }
    }
}

impl Drop for RunningLease {
    fn drop(&mut self) {
        self.acquisition.active.store(false, Ordering::SeqCst);
        self.abort.abort();
    }
}

// ============================================================================
// Single-lease acquisition state machine
// ============================================================================

/// Serialized lease document, ETag version, and next renewal deadline.
pub(super) struct State {
    pub(super) lease: LeaseDocument,
    pub(super) version: String,
    pub(super) next_renewal: Instant,
}

/// Confirmed ownership handle for one logical partition lease.
pub(crate) struct Acquisition {
    pub(super) store: Arc<dyn ChangeFeedLeaseStore>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) identity: String,
    pub(super) state: Mutex<State>,
    pub(super) active: AtomicBool,
    pub(super) releasing: AtomicBool,
    pub(super) suspended: AtomicBool,
    pub(super) splitting: AtomicBool,
    pub(super) retired: AtomicBool,
    pub(super) cancellation: Arc<RunCancellation>,
    pub(super) termination: std::sync::Mutex<Option<CosmosError>>,
    pub(super) checkpoints:
        std::sync::Mutex<std::collections::HashMap<u64, Shared<BoxFuture<'static, Result<()>>>>>,
    pub(super) next_checkpoint: AtomicU64,
    pub(super) progress: std::sync::Mutex<Progress>,
}

/// Drop guard that marks an acquisition inactive if an in-flight mutation is not confirmed.
pub(super) struct MutationGuard<'a> {
    pub(super) active: &'a AtomicBool,
    pub(super) confirmed: bool,
}

impl Drop for MutationGuard<'_> {
    fn drop(&mut self) {
        if !self.confirmed {
            self.active.store(false, Ordering::SeqCst);
        }
    }
}

/// Returns whether a lease is eligible for acquisition (unowned or strictly past `EXPIRATION`).
fn is_acquirable(lease: &LeaseDocument, utc_now: OffsetDateTime) -> bool {
    match lease.owner {
        None => true,
        Some(_) => lease
            .last_heartbeat_at
            .is_some_and(|heartbeat| utc_now > heartbeat + EXPIRATION),
    }
}

impl Acquisition {
    // --- Acquisition ---

    /// Acquires one lease without run-level cancellation for unit tests.
    #[cfg(feature = "__internal_mocking")]
    async fn acquire(
        store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Arc<dyn Clock>,
        identity: &str,
        worker: &str,
        mode: ChangeFeedMode,
        id: &str,
    ) -> Result<Arc<Self>> {
        Self::acquire_with_cancellation(store, clock, identity, worker, mode, id, Arc::default())
            .await
    }

    /// Conditionally acquires an unowned or expired lease and confirms its initial heartbeat.
    async fn acquire_with_cancellation(
        store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Arc<dyn Clock>,
        identity: &str,
        worker: &str,
        mode: ChangeFeedMode,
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
                    store.as_ref(),
                    clock.as_ref(),
                    deadline,
                    false,
                    None,
                    Some(&cancellation),
                    || store.read(identity, id),
                )
                .await?
                .ok_or_else(|| {
                    failure(
                        StatusCode::NotFound,
                        "lease acquisition requires an existing lease",
                    )
                })?;
                let mut lease = validate_lease(&entry, identity, mode)?;
                if !is_acquirable(&lease, clock.utc_now()) {
                    return Err(failure(
                        StatusCode::Conflict,
                        "lease is currently owned and not expired; active takeover is unavailable",
                    ));
                }
                lease.owner = Some(worker.to_owned());
                lease.last_heartbeat_at = Some(clock.utc_now());
                let payload = serde_json::to_vec(&lease)?;
                let version = applied(
                    retry(
                        store.as_ref(),
                        clock.as_ref(),
                        deadline,
                        true,
                        Some(lease.last_heartbeat_at.expect("acquisition heartbeat") + EXPIRATION),
                        Some(&cancellation),
                        || store.replace(identity, id, &entry.version, payload.clone()),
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
                    store,
                    clock,
                    identity,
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

    /// Constructs a confirmed `Acquisition` with its initial renewal schedule and progress state.
    fn confirmed(
        store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Arc<dyn Clock>,
        identity: &str,
        lease: LeaseDocument,
        version: String,
        cancellation: Arc<RunCancellation>,
    ) -> Arc<Self> {
        let next_renewal = clock.now() + HEARTBEAT_INTERVAL;
        let progress = Progress::new(&lease);
        Arc::new(Self {
            store,
            clock,
            identity: identity.to_owned(),
            state: Mutex::new(State {
                lease,
                version,
                next_renewal,
            }),
            active: AtomicBool::new(true),
            releasing: AtomicBool::new(false),
            suspended: AtomicBool::new(false),
            splitting: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            cancellation,
            termination: std::sync::Mutex::new(None),
            checkpoints: std::sync::Mutex::new(std::collections::HashMap::new()),
            next_checkpoint: AtomicU64::new(0),
            progress: std::sync::Mutex::new(progress),
        })
    }

    // --- Renewal loop & heartbeats ---

    /// Drives periodic heartbeats until retired, canceled, or released.
    async fn run(&self, mut stop: oneshot::Receiver<()>) -> Result<()> {
        loop {
            if self.retired.load(Ordering::SeqCst) {
                return Ok(());
            }
            if self.cancellation.is_requested() {
                return self.finish_run().await;
            }
            if self.releasing.load(Ordering::SeqCst) {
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
            if self.retired.load(Ordering::SeqCst) {
                return Ok(());
            }
            let signal = async {
                let _ = select(Box::pin(self.cancellation.requested()), &mut stop).await;
            };
            match select(heartbeat, Box::pin(signal)).await {
                Either::Left((result, _)) => {
                    if self.cancellation.is_requested()
                        && self.active.load(Ordering::SeqCst)
                        && result.as_ref().is_err_and(RunCancellation::is_canceled)
                    {
                        return self.finish_run().await;
                    }
                    if self.releasing.load(Ordering::SeqCst) && self.active.load(Ordering::SeqCst) {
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
                                if RunCancellation::is_canceled(&error)
                                    && self.active.load(Ordering::SeqCst) => {}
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
        if result.is_err() && !self.active.load(Ordering::SeqCst) {
            self.diagnostic_event(
                "cfp.ownership_changed",
                DiagnosticPhase::Renewal,
                "Ownership ended after renewal failure; no refreshed-version release is authorized.",
            );
        }
        result
    }

    /// Conditionally replaces the lease with a fresh UTC `last_heartbeat_at` under `state` lock.
    async fn heartbeat_mutation(&self, draining: bool) -> Result<()> {
        let operation_deadline = self.clock.now() + LEASE_OPERATION_TIMEOUT;
        let lock = bounded(self.clock.as_ref(), operation_deadline, async {
            Ok(self.state.lock().await)
        });
        let mut state = if draining {
            lock.await?
        } else {
            self.cancellation.wait(lock).await?
        };
        if draining && !self.progress.lock().expect("safe progress mutex").draining {
            return Err(RunCancellation::error());
        }
        if !self.active.load(Ordering::SeqCst) || self.releasing.load(Ordering::SeqCst) {
            return Err(failure(
                StatusCode::Conflict,
                "lease acquisition has ended or is releasing",
            ));
        }
        let mut guard = MutationGuard {
            active: &self.active,
            confirmed: false,
        };
        let deadline = operation_deadline.min(self.deadline(&state, LEASE_OPERATION_TIMEOUT)?);
        let mut lease = state.lease.clone();
        lease.last_heartbeat_at = Some(self.clock.utc_now());
        let payload = serde_json::to_vec(&lease)?;
        let issued = AtomicBool::new(false);
        let result = retry(
            self.store.as_ref(),
            self.clock.as_ref(),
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
                self.store
                    .replace(&self.identity, &lease.id, &state.version, payload.clone())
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
        let version = applied(result)?;
        if !self.active.load(Ordering::SeqCst) {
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
        state.version = version;
        state.next_renewal = self.clock.now() + HEARTBEAT_INTERVAL;
        self.progress.lock().expect("safe progress mutex").expires =
            state.lease.last_heartbeat_at.expect("confirmed heartbeat") + EXPIRATION;
        guard.confirmed = true;
        Ok(())
    }

    /// Computes a monotonic operation deadline capped by `EXPIRATION`, failing if already expired.
    pub(super) fn deadline(&self, state: &State, budget: Duration) -> Result<Instant> {
        let expires = state
            .lease
            .last_heartbeat_at
            .expect("confirmed ownership heartbeat")
            + EXPIRATION;
        let remaining = expires - self.clock.utc_now();
        if remaining.is_negative() {
            self.active.store(false, Ordering::SeqCst);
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
        if self.retired.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self.is_deferred() {
            return self.finish_deferred().await;
        }
        self.request_release();
        let checkpoints: Vec<_> = self
            .checkpoints
            .lock()
            .expect("checkpoint tasks mutex")
            .values()
            .cloned()
            .collect();
        let mut checkpoint_error = None;
        for checkpoint in checkpoints {
            if let Err(error) = checkpoint.await {
                if !RunCancellation::is_canceled(&error) {
                    checkpoint_error.get_or_insert(error);
                }
            }
        }
        self.checkpoints
            .lock()
            .expect("checkpoint tasks mutex")
            .clear();
        if !self.active.load(Ordering::SeqCst) {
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
        let mut guard = MutationGuard {
            active: &self.active,
            confirmed: false,
        };
        let state = bounded(
            self.clock.as_ref(),
            self.clock.now() + LEASE_OPERATION_TIMEOUT,
            async { Ok(self.state.lock().await) },
        )
        .await?;
        drop(state);
        guard.confirmed = true;
        self.release_now().await
    }

    /// Marks this acquisition as releasing so no new turns or renewals are admitted.
    pub(super) fn request_release(&self) {
        self.releasing.store(true, Ordering::SeqCst);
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
                "cfp.ownership_changed",
                DiagnosticPhase::Release,
                "Conditional lease release confirmed.",
            );
        }
        result
    }

    /// Clears `owner` conditionally via `replace`, preserving progress and last heartbeat.
    async fn release_mutation(&self, deadline: Instant) -> Result<()> {
        self.releasing.store(true, Ordering::SeqCst);
        let _guard = MutationGuard {
            active: &self.active,
            confirmed: false,
        };
        let mut state = bounded(self.clock.as_ref(), deadline, async {
            Ok(self.state.lock().await)
        })
        .await?;
        if !self.active.load(Ordering::SeqCst) {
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
        let version = applied(
            retry(
                self.store.as_ref(),
                self.clock.as_ref(),
                deadline,
                true,
                Some(state.lease.last_heartbeat_at.expect("confirmed heartbeat") + EXPIRATION),
                None,
                || {
                    self.store
                        .replace(&self.identity, &lease.id, &state.version, payload.clone())
                },
            )
            .await?,
        )?;
        state.lease = lease;
        state.version = version;
        Ok(())
    }

    // --- Accessors ---

    /// Emits a structured diagnostic event tagged with this acquisition's lease ID.
    pub(crate) fn diagnostic_event(
        &self,
        event: &'static str,
        phase: DiagnosticPhase,
        message: &str,
    ) {
        if let Some(reader) = self.cancellation.diagnostics() {
            reader.event(event, Some(phase), Some(&self.lease_id()), message);
        }
    }

    /// Returns this acquisition's deterministic `<min>-<max>` lease token.
    pub(crate) fn lease_id(&self) -> String {
        lease_id(
            &self
                .progress
                .lock()
                .expect("safe progress mutex")
                .feed_range,
        )
    }
}

// ============================================================================
// Shared clock, retry, and mutation helpers
// ============================================================================

/// Monotonic and UTC clock abstraction shared across bootstrap, ownership, checkpoint, and topology.
#[async_trait]
pub(crate) trait Clock: Send + Sync {
    fn utc_now(&self) -> OffsetDateTime;
    fn now(&self) -> Instant;
    async fn sleep(&self, duration: Duration);
}

/// Production [`Clock`] backed by system time and `azure_core::sleep`.
pub(crate) struct SystemClock;

#[async_trait]
impl Clock for SystemClock {
    fn utc_now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc()
    }
    fn now(&self) -> Instant {
        Instant::now()
    }
    async fn sleep(&self, duration: Duration) {
        azure_core::sleep(time::Duration::try_from(duration).expect("bounded ownership timer"))
            .await;
    }
}

/// Runs `future` bounded by a monotonic `deadline` on `clock`.
pub(super) async fn bounded<T>(
    clock: &dyn Clock,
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
pub(super) async fn retry<T, F, Fut>(
    store: &dyn ChangeFeedLeaseStore,
    clock: &dyn Clock,
    deadline: Instant,
    mutation: bool,
    expires: Option<OffsetDateTime>,
    cancellation: Option<&RunCancellation>,
    operation: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    retry_limited(
        store,
        clock,
        (deadline, 6),
        mutation,
        expires,
        cancellation,
        operation,
    )
    .await
}

/// Retries a lease-store operation up to `budget.1` attempts within `budget.0` and optional expiry.
pub(super) async fn retry_limited<T, F, Fut>(
    store: &dyn ChangeFeedLeaseStore,
    clock: &dyn Clock,
    budget: (Instant, u32),
    mutation: bool,
    expires: Option<OffsetDateTime>,
    cancellation: Option<&RunCancellation>,
    mut operation: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let (deadline, attempts) = budget;
    for attempt in 0..attempts {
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
                let classification = store.classify_error(&error);
                if mutation
                    && (cancellation.is_none()
                        || (invoked.load(Ordering::SeqCst)
                            && classification.write_outcome == LeaseStoreWriteOutcome::Unknown))
                {
                    error = RunCancellation::unconfirmed(error);
                }
                if attempt + 1 == attempts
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
                match cancellation {
                    Some(cancellation) => cancellation.wait(wait).await?,
                    None => wait.await?,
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

/// Builds a `CosmosError` with the given HTTP status code and message.
pub(super) fn failure(status: StatusCode, message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(status))
        .with_message(message.into())
        .build()
}

#[cfg(feature = "__internal_mocking")]
#[doc(hidden)]
pub mod test_support;
