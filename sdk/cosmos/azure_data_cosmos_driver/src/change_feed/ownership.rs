// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/03-single-lease-ownership.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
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

use super::diagnostics::{ChangeFeedProcessorPhase as DiagnosticPhase, Phase};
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
        bootstrap::{
            initialize_with_identity, validate_completion, validate_lease, Lease,
            WorkloadInitializationOptions,
        },
        cancellation::RunCancellation,
        ChangeFeedLeaseStore, LeaseStoreMutation, LeaseStoreRetryDisposition,
        LeaseStoreWriteOutcome,
    },
    models::{ChangeFeedMode, ContainerReference},
    CosmosDriver, CosmosError, CosmosErrorBuilder, CosmosStatus, Result,
};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
pub(super) const EXPIRATION: time::Duration = time::Duration::seconds(90);
pub(super) const OPERATION_TIMEOUT: Duration = Duration::from_secs(30);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

mod persistence;

#[async_trait]
pub(crate) trait Clock: Send + Sync {
    fn utc_now(&self) -> OffsetDateTime;
    fn now(&self) -> Instant;
    async fn sleep(&self, duration: Duration);
}

struct SystemClock;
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

fn failure(status: StatusCode, message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(status))
        .with_message(message.into())
        .build()
}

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
                    || classification.retry_disposition == LeaseStoreRetryDisposition::NonRetryable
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

pub(super) struct State {
    pub(super) lease: Lease,
    pub(super) version: String,
    next_renewal: Instant,
}

pub(crate) struct Acquisition {
    pub(super) store: Arc<dyn ChangeFeedLeaseStore>,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) identity: String,
    pub(super) state: Mutex<State>,
    pub(super) active: AtomicBool,
    pub(super) releasing: AtomicBool,
    pub(super) suspended: AtomicBool,
    pub(super) retired: AtomicBool,
    pub(super) initial_start: Option<crate::models::ChangeFeedStartFrom>,
    pub(super) cancellation: Arc<RunCancellation>,
    release_deadline: std::sync::Mutex<Option<Instant>>,
    termination: std::sync::Mutex<Option<CosmosError>>,
    checkpoints:
        std::sync::Mutex<std::collections::HashMap<u64, Shared<BoxFuture<'static, Result<()>>>>>,
    next_checkpoint: AtomicU64,
    progress: std::sync::Mutex<persistence::Progress>,
}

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

impl Acquisition {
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

    #[cfg(feature = "__internal_mocking")]
    async fn acquire_with_cancellation(
        store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Arc<dyn Clock>,
        identity: &str,
        worker: &str,
        mode: ChangeFeedMode,
        id: &str,
        cancellation: Arc<RunCancellation>,
    ) -> Result<Arc<Self>> {
        Self::acquire_from_target(
            store,
            clock,
            identity,
            worker,
            mode,
            (id, None),
            cancellation,
        )
        .await
    }

    async fn acquire_from_target(
        store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Arc<dyn Clock>,
        identity: &str,
        worker: &str,
        mode: ChangeFeedMode,
        target: (&str, Option<&super::topology::Inventory>),
        cancellation: Arc<RunCancellation>,
    ) -> Result<Arc<Self>> {
        let (id, proof) = target;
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
                let deadline = clock.now() + OPERATION_TIMEOUT;
                let info = retry(
                    store.as_ref(),
                    clock.as_ref(),
                    deadline,
                    false,
                    None,
                    Some(&cancellation),
                    || store.read(identity, ".info"),
                )
                .await?
                .ok_or_else(|| {
                    failure(
                        StatusCode::BadRequest,
                        "workload initialization is incomplete",
                    )
                })?;
                validate_completion(&info, identity, mode)?;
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
                if lease.pending_handoff_id.is_some() {
                    return Err(failure(
                        StatusCode::Conflict,
                        "suspended handoff parent cannot be acquired normally",
                    ));
                }
                let mut initial_start = None;
                if let Some(id) = &lease.created_by_handoff_id {
                    let validated;
                    let view = match proof {
                        Some(view) => view,
                        None => {
                            validated = super::topology::inventory(
                                store.as_ref(),
                                clock.as_ref(),
                                identity,
                                mode,
                                &cancellation,
                            )
                            .await?;
                            &validated
                        }
                    };
                    if !view.eligible.contains(&lease.id) {
                        return Err(failure(
                            StatusCode::Conflict,
                            "child handoff is not eligible",
                        ));
                    }
                    let journal = view
                        .journals
                        .get(id)
                        .ok_or_else(|| failure(StatusCode::Conflict, "child journal missing"))?;
                    if proof.is_none() {
                        super::topology::confirm_fence(
                            journal,
                            store.as_ref(),
                            clock.as_ref(),
                            &cancellation,
                        )
                        .await?;
                    }
                    initial_start = Some(journal.start_from.clone());
                }
                if lease.owner.is_some() {
                    return Err(failure(
                        StatusCode::Conflict,
                        "lease is not unowned; takeover is unavailable",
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
                    initial_start,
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

    fn confirmed(
        store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Arc<dyn Clock>,
        identity: &str,
        lease: Lease,
        version: String,
        cancellation: Arc<RunCancellation>,
        initial_start: Option<crate::models::ChangeFeedStartFrom>,
    ) -> Arc<Self> {
        let suspended = lease.pending_handoff_id.is_some();
        let next_renewal = clock.now() + HEARTBEAT_INTERVAL;
        let progress = persistence::Progress::new(&lease);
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
            suspended: AtomicBool::new(suspended),
            retired: AtomicBool::new(false),
            initial_start,
            cancellation,
            release_deadline: std::sync::Mutex::new(None),
            termination: std::sync::Mutex::new(None),
            checkpoints: std::sync::Mutex::new(std::collections::HashMap::new()),
            next_checkpoint: AtomicU64::new(0),
            progress: std::sync::Mutex::new(progress),
        })
    }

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

    async fn heartbeat(&self) -> Result<()> {
        self.heartbeat_inner(false).await
    }

    async fn heartbeat_inner(&self, draining: bool) -> Result<()> {
        let mut diagnostic = Phase::new(
            self.cancellation.diagnostics(),
            DiagnosticPhase::Renewal,
            Some(self.lease_id()),
        );
        let result = diagnostic.scope(self.heartbeat_mutation(draining)).await;
        diagnostic.finish(&result,"Renewal failed; ownership was not extended. Processing stops if confirmed authority has ended.",false);
        if result.is_err() && !self.active.load(Ordering::SeqCst) {
            self.diagnostic_event("cfp.ownership_changed",DiagnosticPhase::Renewal,"Ownership ended after renewal failure; no refreshed-version release is authorized.");
        }
        result
    }

    async fn heartbeat_mutation(&self, draining: bool) -> Result<()> {
        let operation_deadline = self.clock.now() + OPERATION_TIMEOUT;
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
        let deadline = operation_deadline.min(self.deadline(&state, OPERATION_TIMEOUT)?);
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

    async fn release(&self, deadline: Instant) -> Result<()> {
        let mut diagnostic = Phase::new(
            self.cancellation.diagnostics(),
            DiagnosticPhase::Release,
            Some(self.lease_id()),
        );
        let result = diagnostic.scope(self.release_mutation(deadline)).await;
        diagnostic.finish(&result,"Conditional release failed. Remote cleanup is unconfirmed; processing remains stopped.",true);
        if result.is_ok() {
            self.diagnostic_event(
                "cfp.ownership_changed",
                DiagnosticPhase::Release,
                "Conditional lease release confirmed.",
            );
        }
        result
    }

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
        let deadline = deadline.min(self.deadline(&state, CLEANUP_TIMEOUT)?);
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

    async fn run(&self, mut stop: oneshot::Receiver<()>) -> Result<()> {
        loop {
            if self.retired.load(Ordering::SeqCst) {
                return Ok(());
            }
            if self.cancellation.is_requested() {
                return self.finish_run().await;
            }
            if self.releasing.load(Ordering::SeqCst) {
                return self.release(self.cleanup_deadline()?).await;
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
                    return self.release(self.cleanup_deadline()?).await;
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
                        return self.release(self.cleanup_deadline()?).await;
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
                    let deadline = self.cleanup_deadline()?;
                    bounded(self.clock.as_ref(), deadline, heartbeat).await?;
                    return self.release(deadline).await;
                }
            }
        }
    }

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
        let mut failure = None;
        for checkpoint in checkpoints {
            if let Err(error) = checkpoint.await {
                if !RunCancellation::is_canceled(&error) {
                    failure.get_or_insert(error);
                }
            }
        }
        self.checkpoints
            .lock()
            .expect("checkpoint tasks mutex")
            .clear();
        if !self.active.load(Ordering::SeqCst) {
            return Err(failure
                .or_else(|| {
                    self.termination
                        .lock()
                        .expect("acquisition termination mutex")
                        .clone()
                })
                .unwrap_or_else(|| {
                    failure_status("checkpoint outcome or ownership is unconfirmed")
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
            self.clock.now() + OPERATION_TIMEOUT,
            async { Ok(self.state.lock().await) },
        )
        .await?;
        drop(state);
        guard.confirmed = true;
        self.release(self.cleanup_deadline()?).await
    }

    fn request_release(&self) {
        let mut deadline = self
            .release_deadline
            .lock()
            .expect("lease cleanup deadline mutex");
        deadline.get_or_insert_with(|| self.clock.now() + CLEANUP_TIMEOUT);
        self.releasing.store(true, Ordering::SeqCst);
    }

    fn cleanup_deadline(&self) -> Result<Instant> {
        self.release_deadline
            .lock()
            .expect("lease cleanup deadline mutex")
            .ok_or_else(|| {
                failure(
                    StatusCode::InternalServerError,
                    "release request has no cleanup deadline",
                )
            })
    }
}

fn applied(outcome: LeaseStoreMutation<String>) -> Result<String> {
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

struct RunningLease {
    id: String,
    acquisition: Arc<Acquisition>,
    // Retain the individual release sender; channel closure must not request release.
    _stop: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    abort: AbortHandle,
    completion: Shared<BoxFuture<'static, Result<()>>>,
}
impl RunningLease {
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

/// Retains ownership tasks for one initialized workload, without feed processing.
///
/// Renewals run independently per lease and serialize with release. Call
/// [`stop()`](Self::stop) and await confirmed cleanup before discarding this handle.
/// Dropping it cancels local tasks but cannot confirm that stored owners were cleared.
pub struct LeaseOwnershipRuntime {
    leases: std::sync::Mutex<Vec<Arc<RunningLease>>>,
    stopped: AtomicBool,
    cancellation: Arc<RunCancellation>,
    store: Arc<dyn ChangeFeedLeaseStore>,
    clock: Arc<dyn Clock>,
    identity: String,
    worker: String,
    mode: ChangeFeedMode,
    deferred_interval: std::sync::Mutex<Option<Duration>>,
}

impl LeaseOwnershipRuntime {
    /// Returns the shared signal for this run without creating independent cancellation state.
    pub fn cancellation(&self) -> Arc<RunCancellation> {
        self.cancellation.clone()
    }
    pub(super) fn mode(&self) -> ChangeFeedMode {
        self.mode
    }
    pub(super) fn acquisitions(&self) -> Vec<Arc<Acquisition>> {
        self.leases
            .lock()
            .expect("ownership leases mutex")
            .iter()
            .map(|lease| lease.acquisition.clone())
            .collect()
    }
    pub(super) fn set_deferred(&self, interval: Duration) {
        *self
            .deferred_interval
            .lock()
            .expect("checkpoint policy mutex") = Some(interval);
        for acquisition in self.acquisitions() {
            acquisition.set_deferred(interval);
        }
    }
    #[cfg(feature = "__internal_mocking")]
    async fn start(
        store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Arc<dyn Clock>,
        identity: String,
        worker: String,
        mode: ChangeFeedMode,
    ) -> Result<Self> {
        Self::start_with_cancellation(store, clock, identity, worker, mode, Arc::default()).await
    }

    async fn start_with_cancellation(
        store: Arc<dyn ChangeFeedLeaseStore>,
        clock: Arc<dyn Clock>,
        identity: String,
        worker: String,
        mode: ChangeFeedMode,
        cancellation: Arc<RunCancellation>,
    ) -> Result<Self> {
        if cancellation.diagnostics().is_none() {
            let workload = identity.split('|').next().unwrap_or(&identity);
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
        };
        let result = async {
            let deadline = clock.now() + OPERATION_TIMEOUT;
            let info = retry(
                store.as_ref(),
                clock.as_ref(),
                deadline,
                false,
                None,
                Some(&cancellation),
                || store.read(&identity, ".info"),
            )
            .await?
            .ok_or_else(|| {
                failure(
                    StatusCode::BadRequest,
                    "workload initialization is incomplete",
                )
            })?;
            validate_completion(&info, &identity, mode)?;
            runtime.reconcile_handoffs().await?;
            Ok(())
        }
        .await;
        if let Err(error) = result {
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

    /// Flushes required Deferred progress, then stops renewal and releases leases.
    ///
    /// Deferred draining retains necessary ownership maintenance and the bounded
    /// checkpoint retry policy. Each release has a five-second cleanup budget.
    /// Independent acquisitions drain and release concurrently.
    ///
    /// # Errors
    ///
    /// Returns checkpoint, renewal, expiry, conditional-release, timeout, or unconfirmed
    /// cleanup failures. Repeated calls retain the same confirmed outcome.
    pub async fn stop(&self) -> Result<()> {
        self.stop_from(0).await.1
    }

    pub(super) async fn stop_from(&self, mut settled_count: usize) -> (usize, Result<()>) {
        self.stopped.store(true, Ordering::SeqCst);
        self.cancellation.request();
        let mut failure = None;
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
                    failure = Some(match failure {
                        None => error,
                        Some(primary) => CosmosErrorBuilder::from_error(primary)
                            .with_context(format!("lease {id} also failed: {error}"))
                            .build(),
                    });
                }
            }
        }
        let outcome = failure.map_or(Ok(()), |error| Err(RunCancellation::unconfirmed(error)));
        (settled_count, outcome)
    }

    /// Returns whether this ownership runtime has not been stopped.
    ///
    /// This is a local lifecycle flag, not a lease-validity or service-health claim.
    pub fn is_running(&self) -> bool {
        !self.stopped.load(Ordering::SeqCst) && !self.cancellation.is_requested()
    }

    pub(super) async fn reconcile_handoffs(&self) -> Result<Vec<Arc<Acquisition>>> {
        let view = super::topology::inventory(
            self.store.as_ref(),
            self.clock.as_ref(),
            &self.identity,
            self.mode,
            &self.cancellation,
        )
        .await?;
        for id in &view.pending {
            let journal = &view.journals[id];
            let mut diagnostic = Phase::new(
                self.cancellation.diagnostics(),
                DiagnosticPhase::TopologyRecovery,
                Some(journal.parent.id.clone()),
            );
            let result = diagnostic
                .scope(async {
                    let parent = match view.entries.get(&journal.parent.id) {
                        Some(entry)
                            if super::topology::record_type(entry)?
                                == super::bootstrap::LeaseRecordType::Lease =>
                        {
                            let mut lease = validate_lease(entry, &self.identity, self.mode)?;
                            lease.owner = Some(self.worker.clone());
                            lease.last_heartbeat_at = Some(self.clock.utc_now());
                            let payload = serde_json::to_vec(&lease)?;
                            let version = applied(
                                retry(
                                    self.store.as_ref(),
                                    self.clock.as_ref(),
                                    self.clock.now() + OPERATION_TIMEOUT,
                                    true,
                                    Some(
                                        lease.last_heartbeat_at.expect("handoff fencing heartbeat")
                                            + EXPIRATION,
                                    ),
                                    Some(&self.cancellation),
                                    || {
                                        self.store.replace(
                                            &self.identity,
                                            &lease.id,
                                            &entry.version,
                                            payload.clone(),
                                        )
                                    },
                                )
                                .await?,
                            )?;
                            let acquired = Acquisition::confirmed(
                                self.store.clone(),
                                self.clock.clone(),
                                &self.identity,
                                lease,
                                version,
                                self.cancellation.clone(),
                                None,
                            );
                            self.track(acquired.clone(), journal.parent.id.clone());
                            Some(acquired)
                        }
                        _ => None,
                    };
                    super::topology::complete(
                        journal,
                        parent.as_ref(),
                        self.store.as_ref(),
                        self.clock.as_ref(),
                        &self.cancellation,
                    )
                    .await
                })
                .await;
            diagnostic.finish(&result,"Handoff restart recovery failed; the parent and successors remain gated until durable retirement can be confirmed.",true);
            result?;
        }
        let view = super::topology::inventory(
            self.store.as_ref(),
            self.clock.as_ref(),
            &self.identity,
            self.mode,
            &self.cancellation,
        )
        .await?;
        for journal in view.journals.values() {
            if view.entries.get(&journal.parent.id).is_some_and(|entry| {
                serde_json::from_slice::<serde_json::Value>(&entry.payload).is_ok_and(|value| {
                    value["record_type"] == "retirement_fence" && value["handoff_id"] == journal.id
                })
            }) {
                super::topology::confirm_fence(
                    journal,
                    self.store.as_ref(),
                    self.clock.as_ref(),
                    &self.cancellation,
                )
                .await?;
            }
        }
        let mut added = Vec::new();
        for id in &view.eligible {
            self.cancellation.check()?;
            if self.acquisitions().iter().any(|acquisition| {
                acquisition.active.load(Ordering::SeqCst)
                    && acquisition
                        .state
                        .try_lock()
                        .is_some_and(|state| state.lease.id == *id)
            }) {
                continue;
            }
            let entry = &view.entries[id];
            if validate_lease(entry, &self.identity, self.mode)?
                .owner
                .is_some()
            {
                continue;
            }
            let acquisition = Acquisition::acquire_from_target(
                self.store.clone(),
                self.clock.clone(),
                &self.identity,
                &self.worker,
                self.mode,
                (id, Some(&view)),
                self.cancellation.clone(),
            )
            .await?;
            self.track(acquisition.clone(), id.clone());
            added.push(acquisition);
            self.cancellation.check()?;
        }
        Ok(added)
    }
    fn track(&self, acquisition: Arc<Acquisition>, id: String) {
        acquisition.diagnostic_event(
            "cfp.ownership_changed",
            DiagnosticPhase::Acquisition,
            if acquisition.suspended.load(Ordering::SeqCst) {
                "Handoff-only authority confirmed; normal parent processing remains blocked."
            } else {
                "Lease acquisition confirmed; normal processing is eligible."
            },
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

/// Initializes storage, then acquires and maintains discovered unowned leases.
///
/// Retains the same provider for initialization and ownership. Already-owned
/// normal leases are not taken over. Interrupted linked handoffs may be
/// conditionally fenced solely for recovery. No change feed reads or handlers run.
///
/// # Errors
///
/// Returns initialization, listing, validation, or unconfirmed acquisition
/// failures. Any previously acquired leases are settled and released on failure;
/// cleanup failures are retained with the primary diagnostic cause.
pub async fn start_lease_ownership(
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
    store: Arc<dyn ChangeFeedLeaseStore>,
    options: WorkloadInitializationOptions,
) -> Result<LeaseOwnershipRuntime> {
    start_lease_ownership_with_cancellation(driver, container, store, options, Arc::default()).await
}

/// Starts ownership with the SDK run's cancellation state and tracked startup cleanup.
///
/// # Errors
///
/// Returns canceled startup, initialization/acquisition failures, or conditional cleanup failures.
pub async fn start_lease_ownership_with_cancellation(
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
    store: Arc<dyn ChangeFeedLeaseStore>,
    options: WorkloadInitializationOptions,
    cancellation: Arc<RunCancellation>,
) -> Result<LeaseOwnershipRuntime> {
    cancellation.initialize_diagnostics(&options.workload_name, &options.worker_name);
    let worker = options.worker_name.clone();
    let mode = options.feed_mode;
    let identity =
        initialize_with_identity(driver, container, store.clone(), options, &cancellation).await?;
    LeaseOwnershipRuntime::start_with_cancellation(
        store,
        Arc::new(SystemClock),
        identity,
        worker,
        mode,
        cancellation,
    )
    .await
}

#[cfg(feature = "__internal_mocking")]
#[doc(hidden)]
pub mod test_support;

pub(super) async fn checkpoint(
    acquisition: &Arc<Acquisition>,
    continuation: &str,
    processed_at: Option<OffsetDateTime>,
) -> Result<()> {
    if acquisition.is_deferred() {
        return acquisition.acknowledge_deferred(continuation, processed_at);
    }
    acquisition.cancellation.check()?;
    let control = Arc::new(std::sync::Mutex::new(AcknowledgmentState {
        issued: false,
        abandoned: false,
    }));
    let (abort, registration) = AbortHandle::new_pair();
    let mut wait = AcknowledgmentWait {
        acquisition: acquisition.clone(),
        control: control.clone(),
        abort,
        completed: false,
    };
    let continuation = continuation.to_owned();
    let owned = acquisition.clone();
    let (send, receive) = oneshot::channel();
    let id = acquisition.next_checkpoint.fetch_add(1, Ordering::SeqCst);
    let task = azure_core::async_runtime::get_async_runtime().spawn(Box::pin(async move {
        let result = match Abortable::new(
            checkpoint_inner(&owned, &continuation, processed_at, &control),
            registration,
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(RunCancellation::error()),
        };
        if let Err(error) = &result {
            if !owned.active.load(Ordering::SeqCst) {
                *owned
                    .termination
                    .lock()
                    .expect("acquisition termination mutex") = Some(error.clone());
            }
        }
        let _ = send.send(result);
    }));
    let completion = async move {
        task.await.map_err(|error| {
            failure(
                StatusCode::InternalServerError,
                &format!("checkpoint task failed: {error}"),
            )
        })?;
        receive
            .await
            .map_err(|_| failure_status("checkpoint task ended without an outcome"))?
    }
    .boxed()
    .shared();
    acquisition
        .checkpoints
        .lock()
        .expect("checkpoint tasks mutex")
        .insert(id, completion.clone());
    let result = completion.await;
    wait.completed = true;
    acquisition
        .checkpoints
        .lock()
        .expect("checkpoint tasks mutex")
        .remove(&id);
    result
}

fn failure_status(message: &str) -> CosmosError {
    failure(StatusCode::Conflict, message)
}

struct AcknowledgmentState {
    issued: bool,
    abandoned: bool,
}
struct AcknowledgmentWait {
    acquisition: Arc<Acquisition>,
    control: Arc<std::sync::Mutex<AcknowledgmentState>>,
    abort: AbortHandle,
    completed: bool,
}
impl Drop for AcknowledgmentWait {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut state = self.control.lock().expect("acknowledgment admission mutex");
        state.abandoned = true;
        if state.issued {
            self.acquisition.active.store(false, Ordering::SeqCst);
        } else {
            self.abort.abort();
        }
    }
}

async fn checkpoint_inner(
    acquisition: &Acquisition,
    continuation: &str,
    processed_at: Option<OffsetDateTime>,
    control: &std::sync::Mutex<AcknowledgmentState>,
) -> Result<()> {
    let mut diagnostic = Phase::new(
        acquisition.cancellation.diagnostics(),
        DiagnosticPhase::Checkpoint,
        Some(acquisition.lease_id()),
    );
    let mut observation = persistence::CheckpointObservation::NotIssued;
    let result = diagnostic
        .scope(async {
            let deadline = acquisition.clock.now() + OPERATION_TIMEOUT;
            let mut state = acquisition
                .cancellation
                .wait(bounded(acquisition.clock.as_ref(), deadline, async {
                    Ok(acquisition.state.lock().await)
                }))
                .await?;
            if !acquisition.active.load(Ordering::SeqCst)
                || acquisition.releasing.load(Ordering::SeqCst)
                || acquisition.suspended.load(Ordering::SeqCst)
            {
                return Err(failure(
                    StatusCode::Conflict,
                    "checkpoint acquisition is no longer active",
                ));
            }
            let deadline = deadline.min(acquisition.deadline(&state, OPERATION_TIMEOUT)?);
            let continuation_changed =
                state.lease.continuation_token.as_deref() != Some(continuation);
            if processed_at.is_none() && !continuation_changed {
                acquisition.diagnostic_event(
                    "cfp.checkpoint_decided",
                    DiagnosticPhase::Checkpoint,
                    "Checkpoint skipped because empty-page continuation has not changed.",
                );
                return Ok(());
            }
            let mut lease = state.lease.clone();
            lease.continuation_token = Some(continuation.to_owned());
            if let Some(processed_at) = processed_at {
                lease.processed_at = Some(processed_at);
            } else if continuation_changed {
                lease.processed_at = Some(acquisition.clock.utc_now());
            }
            let payload = serde_json::to_vec(&lease)?;
            write_checkpoint(
                acquisition,
                &mut state,
                lease,
                payload,
                deadline,
                CheckpointWrite {
                    control: Some(control),
                    observation: &mut observation,
                },
            )
            .await
        })
        .await;
    acquisition.complete_checkpoint_diagnostics(&mut diagnostic, &result, &observation);
    result
}

struct CheckpointWrite<'a> {
    control: Option<&'a std::sync::Mutex<AcknowledgmentState>>,
    observation: &'a mut persistence::CheckpointObservation,
}

async fn write_checkpoint(
    acquisition: &Acquisition,
    state: &mut State,
    lease: Lease,
    payload: Vec<u8>,
    deadline: Instant,
    tracking: CheckpointWrite<'_>,
) -> Result<()> {
    let CheckpointWrite {
        control,
        observation,
    } = tracking;
    let deferred = control.is_none();
    let mut guard = MutationGuard {
        active: &acquisition.active,
        confirmed: true,
    };
    let expires = state.lease.last_heartbeat_at.expect("confirmed heartbeat") + EXPIRATION;
    let mut issued = false;
    for attempt in 0_u32..6 {
        let draining = deferred && (issued || acquisition.cancellation.is_requested());
        if !draining {
            acquisition.cancellation.check()?;
        }
        if acquisition.clock.utc_now() > expires {
            guard.confirmed = false;
            return Err(failure(
                StatusCode::Conflict,
                "checkpoint ownership expired",
            ));
        }
        if acquisition.clock.now() >= deadline {
            return Err(failure(
                StatusCode::RequestTimeout,
                "checkpoint operation budget expired",
            ));
        }
        let operation = async {
            let mut operation = Box::pin(acquisition.store.replace(
                &acquisition.identity,
                &lease.id,
                &state.version,
                payload.clone(),
            ));
            let mut invoked = false;
            futures::future::poll_fn(|context| {
                if invoked {
                    return operation.as_mut().poll(context);
                }
                let mut admission =
                    control.map(|control| control.lock().expect("acknowledgment admission mutex"));
                if let Some(admission) = admission.as_mut() {
                    if admission.abandoned {
                        return std::task::Poll::Ready(Err(RunCancellation::error()));
                    }
                    admission.issued = true;
                }
                invoked = true;
                issued = true;
                *observation = persistence::CheckpointObservation::Unconfirmed;
                guard.confirmed = false;
                operation.as_mut().poll(context)
            })
            .await
        };
        let result = if draining {
            bounded(acquisition.clock.as_ref(), deadline, operation).await
        } else {
            bounded(
                acquisition.clock.as_ref(),
                deadline,
                acquisition.cancellation.issued(operation),
            )
            .await
        };
        let draining = deferred && (issued || acquisition.cancellation.is_requested());
        match result {
            Ok(outcome) => {
                *observation = if matches!(&outcome, LeaseStoreMutation::Applied(_)) {
                    persistence::CheckpointObservation::Confirmed
                } else {
                    persistence::CheckpointObservation::NotApplied
                };
                let mut admission =
                    control.map(|control| control.lock().expect("acknowledgment admission mutex"));
                let version = applied(outcome)?;
                if !acquisition.active.load(Ordering::SeqCst)
                    || acquisition.clock.utc_now() > expires
                {
                    return Err(failure(
                        StatusCode::Conflict,
                        "late checkpoint cannot revive ended acquisition",
                    ));
                }
                state.lease = lease;
                state.version = version;
                let mut progress = acquisition.progress.lock().expect("safe progress mutex");
                if progress.interval.is_none() {
                    progress.confirm_eager(&state.lease);
                }
                drop(progress);
                guard.confirmed = true;
                acquisition.diagnostic_event(
                    "cfp.phase_completed",
                    DiagnosticPhase::Checkpoint,
                    "Checkpoint persistence confirmed for the selected safe snapshot.",
                );
                if let Some(admission) = admission.as_mut() {
                    admission.issued = false;
                }
                return Ok(());
            }
            Err(error) => {
                if acquisition.clock.now() >= deadline {
                    return Err(error);
                }
                let classification = acquisition.store.classify_error(&error);
                if classification.write_outcome == LeaseStoreWriteOutcome::Unknown {
                    return Err(error);
                }
                *observation = persistence::CheckpointObservation::NotApplied;
                // Cancellation during a known-not-applied retry wait is safe abandonment.
                guard.confirmed = true;
                if let Some(control) = control {
                    control
                        .lock()
                        .expect("acknowledgment admission mutex")
                        .issued = false;
                }
                if !draining && acquisition.cancellation.is_requested() {
                    return Err(error);
                }
                if attempt == 5
                    || classification.retry_disposition == LeaseStoreRetryDisposition::NonRetryable
                {
                    return Err(error);
                }
                acquisition.diagnostic_event(
                    "cfp.retry_scheduled",
                    DiagnosticPhase::Checkpoint,
                    &format!(
                        "Confirmed-not-applied checkpoint will be retried in {} ms.",
                        100_u64 << attempt
                    ),
                );
                let wait = bounded(acquisition.clock.as_ref(), deadline, async {
                    acquisition
                        .clock
                        .sleep(Duration::from_millis(100 << attempt))
                        .await;
                    Ok(())
                });
                let wait = if draining {
                    wait.await
                } else {
                    acquisition.cancellation.wait(wait).await
                };
                if acquisition.clock.utc_now() > expires {
                    guard.confirmed = false;
                }
                wait?;
            }
        }
    }
    unreachable!("bounded checkpoint attempts")
}
