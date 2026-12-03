// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Demand-driven, one-page turns with Eager or Deferred checkpoints.

use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use super::diagnostics::{ChangeFeedProcessorPhase as DiagnosticPhase, Phase};
use futures::{
    channel::mpsc,
    future::{select, BoxFuture, Shared},
    FutureExt, StreamExt,
};
use time::OffsetDateTime;

use crate::{
    change_feed::{
        bootstrap::WorkloadInitializationOptions,
        cancellation::RunCancellation,
        diagnostics::ChangeFeedProcessorDiagnostics,
        ownership::{
            checkpoint, start_lease_ownership_with_cancellation, Acquisition, LeaseOwnershipRuntime,
        },
        ChangeFeedLeaseStore, CosmosLeaseStore,
    },
    diagnostics::DiagnosticsContext,
    models::{
        ChangeFeedMode, ChangeFeedStartFrom, ContainerReference, ContinuationToken,
        CosmosOperation, CosmosResponse, FeedRange, MaxItemCountHint,
    },
    options::{OperationOptions, PlanOptions},
    CosmosDriver, CosmosError, CosmosStatus, Result,
};
use azure_core::http::StatusCode;
use futures::future::Either;

/// Lease storage target used by [`ChangeFeedDriverProcessor::configure`].
pub enum ChangeFeedLeaseStoreTarget {
    /// Cosmos DB lease container validated within `bootstrap_timeout` before initialization.
    Cosmos(Arc<CosmosLeaseStore>),
    /// Pre-configured custom lease-store implementation.
    Custom(Arc<dyn ChangeFeedLeaseStore>),
}

/// Startup and processing configuration for [`ChangeFeedDriverProcessor::configure`].
pub struct ChangeFeedDriverStartOptions {
    /// Workload identity, feed mode, and bootstrap settings.
    pub initialization: WorkloadInitializationOptions,
    /// One-page source polling settings.
    pub processing: ChangeFeedProcessingOptions,
}

/// Configuration for one-page source polling; it does not alter lease-store settings.
pub struct ChangeFeedProcessingOptions {
    /// Initial position used only when no durable continuation is present.
    pub start: ChangeFeedStartFrom,
    /// Service item-count hint; a call still returns only one page.
    pub max_item_count: MaxItemCountHint,
    /// Per-lease delay after empty or failed turns.
    pub idle_delay: Duration,
}

struct Ready {
    acquisition: Arc<Acquisition>,
    due: Instant,
}
struct SharedState {
    ready: Mutex<VecDeque<Ready>>,
    wake: mpsc::UnboundedSender<()>,
    cancellation: Arc<RunCancellation>,
}
impl SharedState {
    fn finish(&self, acquisition: Arc<Acquisition>, delay: Duration) {
        let _ = self.cancellation.admit(|| {
            if acquisition.active.load(Ordering::SeqCst)
                && !acquisition.releasing.load(Ordering::SeqCst)
                && !acquisition.suspended.load(Ordering::SeqCst)
            {
                let due = acquisition.clock.now() + delay;
                self.ready
                    .lock()
                    .expect("processing ready queue")
                    .push_back(Ready { acquisition, due });
            }
        });
        let _ = self.wake.unbounded_send(());
    }
}

struct Turn {
    acquisition: Arc<Acquisition>,
    shared: Arc<SharedState>,
    delay: Duration,
    finished: bool,
}
impl Turn {
    fn suppress_requeue(&mut self) {
        self.finished = true;
    }
    fn finish(&mut self, delay: Duration) {
        if !self.finished {
            self.finished = true;
            self.shared.finish(self.acquisition.clone(), delay);
        }
    }
}
impl Drop for Turn {
    fn drop(&mut self) {
        if !self.finished {
            self.acquisition.diagnostic_event("cfp.phase_completed",DiagnosticPhase::Acknowledgment,
                "Batch abandoned without accepting new progress; safe saved or acknowledged progress remains available for replay.");
        }
        self.finish(self.delay);
    }
}

/// One raw `200 OK` page associated with exactly one originating acquisition and turn.
///
/// Applications receive typed changes, not this receipt. Dropping or abandoning
/// an unacknowledged batch preserves saved progress and requeues safe ownership.
pub struct ChangeFeedBatch {
    response: Option<CosmosResponse>,
    continuation: String,
    turn: Turn,
}
impl ChangeFeedBatch {
    /// Borrows the raw page and its source diagnostics if not yet taken.
    pub fn response(&self) -> Option<&CosmosResponse> {
        self.response.as_ref()
    }
    /// Takes ownership of the raw page without cloning so its payload can be freed before the callback runs.
    pub fn take_response(&mut self) -> Option<CosmosResponse> {
        self.response.take()
    }
    /// Returns the originating acquisition's lease ID for diagnostics.
    pub fn lease_id(&self) -> String {
        self.turn.acquisition.lease_id()
    }
    /// Accepts safe progress under the configured checkpoint policy.
    ///
    /// Pass `Some(processed_at)` after handling a nonempty page, or `None` when
    /// a `200 OK` page deserializes to zero items so a changed continuation
    /// advances together with current UTC `processed_at` (leaving both
    /// unchanged when the continuation did not change). Eager waits for durable
    /// persistence. Deferred accepts progress in memory and releases this
    /// payload; persistence failures are reported by processing and shutdown.
    /// An ordinary successful stop flushes pending Deferred progress.
    ///
    /// # Errors
    ///
    /// Returns storage, ownership, or uncertain-write errors; only known
    /// not-applied failures preserve eligibility for later replay.
    pub async fn acknowledge(mut self, processed_at: Option<OffsetDateTime>) -> Result<()> {
        acknowledge_turn(&self.turn.acquisition, &self.continuation, processed_at).await?;
        let delay = if processed_at.is_none() {
            self.turn.delay
        } else {
            Duration::ZERO
        };
        self.turn.finish(delay);
        Ok(())
    }
    /// Discards this unsuccessful page without checkpoint I/O.
    pub fn abandon(self) {
        drop(self);
    }
    /// Runs adapter deserialization under the run's `Deserialization` diagnostic phase.
    pub async fn observe_deserialization<T>(
        &self,
        lease_id: &str,
        future: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        match self.turn.acquisition.cancellation.diagnostics() {
            Some(reader) => {
                reader
                    .observe_adapter(DiagnosticPhase::Deserialization, lease_id, future)
                    .await
            }
            None => future.await,
        }
    }
    /// Runs the application callback under `ApplicationCallback` diagnostics and run cancellation.
    pub async fn observe_callback<T>(
        &self,
        lease_id: &str,
        future: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        let cancellation = &self.turn.acquisition.cancellation;
        let cancellable = cancellation.wait(future);
        match cancellation.diagnostics() {
            Some(reader) => {
                reader
                    .observe_adapter(DiagnosticPhase::ApplicationCallback, lease_id, cancellable)
                    .await
            }
            None => cancellable.await,
        }
    }
}

async fn acknowledge_turn(
    acquisition: &Arc<Acquisition>,
    continuation: &str,
    processed_at: Option<OffsetDateTime>,
) -> Result<()> {
    let mut diagnostic = Phase::new(
        acquisition.cancellation.diagnostics(),
        DiagnosticPhase::Acknowledgment,
        Some(acquisition.lease_id()),
    );
    let result = checkpoint(acquisition, continuation, processed_at).await;
    // Checkpoint failures belong to persistence, not to a second failure slot.
    if result.is_err() {
        if acquisition.is_deferred() {
            diagnostic.finish(
                &result,
                "Deferred acknowledgment was rejected because normal processing authority ended; this batch did not advance accepted progress.",
                false,
            );
        } else {
            diagnostic.complete(&result);
        }
        return result;
    }
    diagnostic.finish(
        &result,
        "Acknowledgment failed; progress was not accepted.",
        false,
    );
    acquisition.diagnostic_event(
        "cfp.progress_acknowledged",
        DiagnosticPhase::Acknowledgment,
        if acquisition.is_deferred() {
            "Safe progress accepted in memory under Deferred; this is not confirmation of persistence."
        } else {
            "Safe progress acknowledged after confirmed Eager persistence."
        },
    );
    Ok(())
}

type ReadDiagnosticsObserver = Arc<dyn Fn(&DiagnosticsContext) + Send + Sync>;

struct DriverStartup {
    lease_store: ChangeFeedLeaseStoreTarget,
    initialization: WorkloadInitializationOptions,
}

/// Driver-owned round-robin demand and turn tracking over retained acquisitions.
pub struct ChangeFeedDriverProcessor {
    source: Arc<CosmosDriver>,
    container: ContainerReference,
    mode: ChangeFeedMode,
    options: ChangeFeedProcessingOptions,
    deferred_interval: Option<Duration>,
    startup: Mutex<Option<DriverStartup>>,
    ownership: Mutex<Option<Arc<LeaseOwnershipRuntime>>>,
    shared: Arc<SharedState>,
    wake: futures::lock::Mutex<mpsc::UnboundedReceiver<()>>,
    demanding: AtomicBool,
    processing_started: AtomicBool,
    recoveries: Mutex<Vec<Shared<BoxFuture<'static, Result<()>>>>>,
    read_diagnostics: Option<ReadDiagnosticsObserver>,
    #[cfg(feature = "__internal_mocking")]
    before_read: Mutex<Option<ReadObserver>>,
    #[cfg(feature = "__internal_mocking")]
    after_read: Mutex<Option<PageObserver>>,
}
#[cfg(feature = "__internal_mocking")]
type ReadObserver = Arc<dyn Fn(String) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;
#[cfg(feature = "__internal_mocking")]
type PageObserver =
    Arc<dyn Fn(&str, Option<&str>, &Result<(CosmosResponse, String)>) + Send + Sync>;
struct Demand<'a>(&'a AtomicBool);
impl Drop for Demand<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}
impl ChangeFeedDriverProcessor {
    /// Configures a self-contained driver processor without issuing I/O.
    ///
    /// Call [`start()`](Self::start) to validate lease storage and start lease ownership.
    /// [`diagnostics()`](Self::diagnostics), [`cancel()`](Self::cancel), and
    /// [`stop()`](Self::stop) are valid immediately, including while startup is in flight.
    ///
    /// # Errors
    ///
    /// Returns status 400 for invalid polling, start-position, or bootstrap-timeout options.
    pub fn configure(
        source: Arc<CosmosDriver>,
        container: ContainerReference,
        lease_store: ChangeFeedLeaseStoreTarget,
        options: ChangeFeedDriverStartOptions,
    ) -> Result<Self> {
        let mode = options.initialization.feed_mode;
        validate_processing_options(mode, &options.processing)?;
        let timeout = options.initialization.bootstrap_timeout;
        if timeout.is_zero()
            || Instant::now().checked_add(timeout).is_none()
            || time::Duration::try_from(timeout).is_err()
        {
            return Err(error(
                StatusCode::BadRequest,
                "invalid bootstrap timeout configuration",
            ));
        }
        let cancellation = Arc::new(RunCancellation::default());
        cancellation.initialize_diagnostics(
            &options.initialization.workload_name,
            &options.initialization.worker_name,
        );
        let (send, receive) = mpsc::unbounded();
        Ok(Self {
            source,
            container,
            mode,
            options: options.processing,
            deferred_interval: None,
            startup: Mutex::new(Some(DriverStartup {
                lease_store,
                initialization: options.initialization,
            })),
            ownership: Mutex::new(None),
            shared: Arc::new(SharedState {
                ready: Mutex::new(VecDeque::new()),
                wake: send,
                cancellation,
            }),
            wake: futures::lock::Mutex::new(receive),
            demanding: AtomicBool::new(false),
            processing_started: AtomicBool::new(false),
            recoveries: Mutex::new(Vec::new()),
            read_diagnostics: None,
            #[cfg(feature = "__internal_mocking")]
            before_read: Mutex::new(None),
            #[cfg(feature = "__internal_mocking")]
            after_read: Mutex::new(None),
        })
    }

    /// Retains initialized ownership and the existing source driver without I/O.
    pub fn new(
        source: Arc<CosmosDriver>,
        container: ContainerReference,
        ownership: Arc<LeaseOwnershipRuntime>,
        options: ChangeFeedProcessingOptions,
    ) -> Result<Self> {
        if !ownership.is_running() {
            return Err(error(
                StatusCode::BadRequest,
                "invalid processing ownership, idle delay, or start configuration",
            ));
        }
        let mode = ownership.mode();
        validate_processing_options(mode, &options)?;
        let (send, receive) = mpsc::unbounded();
        let cancellation = ownership.cancellation();
        let ready = ownership
            .acquisitions()
            .into_iter()
            .map(|acquisition| Ready {
                due: acquisition.clock.now(),
                acquisition,
            })
            .collect();
        Ok(Self {
            source,
            container,
            mode,
            options,
            deferred_interval: None,
            startup: Mutex::new(None),
            ownership: Mutex::new(Some(ownership)),
            shared: Arc::new(SharedState {
                ready: Mutex::new(ready),
                wake: send,
                cancellation,
            }),
            wake: futures::lock::Mutex::new(receive),
            demanding: AtomicBool::new(false),
            processing_started: AtomicBool::new(false),
            recoveries: Mutex::new(Vec::new()),
            read_diagnostics: None,
            #[cfg(feature = "__internal_mocking")]
            before_read: Mutex::new(None),
            #[cfg(feature = "__internal_mocking")]
            after_read: Mutex::new(None),
        })
    }

    /// Validates lease storage, bootstraps workload leases, and starts lease ownership.
    ///
    /// # Errors
    ///
    /// Returns validation, timeout, initialization, acquisition, or cancellation errors.
    pub async fn start(&self) -> Result<()> {
        let Some(startup) = self.startup.lock().expect("driver startup mutex").take() else {
            if self.ownership().is_some() {
                return Ok(());
            }
            return Err(error(
                StatusCode::InternalServerError,
                "change feed driver processor cannot be started again",
            ));
        };
        let cancellation = self.shared.cancellation.clone();
        let mut options = startup.initialization;
        let ownership = Box::pin(
            cancellation.observe_lifecycle(DiagnosticPhase::Initialization, async {
                cancellation.check()?;
                let deadline = Instant::now()
                    .checked_add(options.bootstrap_timeout)
                    .ok_or_else(|| error(StatusCode::BadRequest, "bootstrap deadline overflow"))?;
                let store: Arc<dyn ChangeFeedLeaseStore> = match startup.lease_store {
                    ChangeFeedLeaseStoreTarget::Cosmos(store) => {
                        let timer = azure_core::sleep(
                            azure_core::time::Duration::try_from(options.bootstrap_timeout)
                                .map_err(|err| {
                                    error(
                                        StatusCode::BadRequest,
                                        &format!("invalid bootstrap timer: {err}"),
                                    )
                                })?,
                        );
                        cancellation
                            .wait(async {
                                match select(Box::pin(store.validate()), Box::pin(timer)).await {
                                    Either::Left((result, _)) => result,
                                    Either::Right(_) => Err(error(
                                        StatusCode::RequestTimeout,
                                        "timed out validating the lease container within bootstrap_timeout",
                                    )),
                                }
                            })
                            .await?;
                        store
                    }
                    ChangeFeedLeaseStoreTarget::Custom(store) => store,
                };
                options.bootstrap_timeout = deadline
                    .checked_duration_since(Instant::now())
                    .filter(|duration| !duration.is_zero())
                    .ok_or_else(|| {
                        error(
                            StatusCode::RequestTimeout,
                            "change feed processor initialization timed out within bootstrap_timeout",
                        )
                    })?;
                let ownership = Arc::new(
                    start_lease_ownership_with_cancellation(
                        self.source.clone(),
                        self.container.clone(),
                        store,
                        options,
                        cancellation.clone(),
                    )
                    .await?,
                );
                Ok::<_, CosmosError>(ownership)
            }),
        )
        .await?;
        if let Some(max_interval) = self.deferred_interval {
            ownership.set_deferred(max_interval);
        }
        let ready: Vec<Ready> = ownership
            .acquisitions()
            .into_iter()
            .map(|acquisition| Ready {
                due: acquisition.clock.now(),
                acquisition,
            })
            .collect();
        *self.ownership.lock().expect("driver ownership mutex") = Some(ownership);
        self.shared
            .ready
            .lock()
            .expect("processing ready queue")
            .extend(ready);
        let _ = self.shared.wake.unbounded_send(());
        Ok(())
    }

    fn ownership(&self) -> Option<Arc<LeaseOwnershipRuntime>> {
        self.ownership
            .lock()
            .expect("driver ownership mutex")
            .clone()
    }

    /// Returns the diagnostics reader for this processor run, if initialized.
    pub fn diagnostics(&self) -> Option<ChangeFeedProcessorDiagnostics> {
        self.shared.cancellation.diagnostics()
    }

    /// Requests cancellation for this processor run (including in-flight startup or callbacks).
    pub fn cancel(&self) {
        self.shared.cancellation.request();
    }

    /// Returns whether cancellation has been requested for this processor run.
    pub fn is_canceled(&self) -> bool {
        self.shared.cancellation.is_requested()
    }

    /// Completes once cancellation is requested for this processor run.
    pub async fn canceled(&self) {
        self.shared.cancellation.requested().await;
    }

    /// Returns whether `error` represents cancellation of a run operation.
    pub fn is_canceled_error(error: &CosmosError) -> bool {
        RunCancellation::is_canceled(error)
    }

    /// Atomically runs `on_running` if cancellation has not yet been requested.
    ///
    /// # Errors
    ///
    /// Returns a cancellation error if the run was canceled before admission.
    pub fn admit_running(&self, on_running: impl FnOnce()) -> Result<()> {
        self.shared.cancellation.admit(on_running)
    }

    /// Records the terminal shutdown outcome in this run's diagnostics.
    pub fn report_stopped(&self, result: &Result<()>) {
        if let Some(reader) = self.shared.cancellation.diagnostics() {
            reader.report_stopped(result);
        }
    }

    /// Registers a synchronous observer invoked when a source page read completes.
    #[doc(hidden)]
    pub fn with_read_diagnostics_observer(
        mut self,
        observer: Arc<dyn Fn(&DiagnosticsContext) + Send + Sync>,
    ) -> Self {
        self.read_diagnostics = Some(observer);
        self
    }

    fn notify_read_diagnostics(&self, diagnostics: &DiagnosticsContext) {
        if let Some(observer) = &self.read_diagnostics {
            observer(diagnostics);
        }
    }

    /// Selects Deferred persistence before beginning page processing.
    ///
    /// The checkpoint step compares UTC against confirmed persisted `processed_at`.
    /// This interval is not a timer or a maximum durability-lag guarantee.
    /// A null timestamp makes the next changed safe checkpoint eligible immediately.
    ///
    /// # Errors
    ///
    /// Returns status 400 for zero or unrepresentable intervals, or status 409
    /// if a page demand has already started.
    pub fn with_deferred_persistence(mut self, max_interval: Duration) -> Result<Self> {
        if self.processing_started.load(Ordering::SeqCst) {
            return Err(error(
                StatusCode::Conflict,
                "checkpoint policy cannot change after processing starts",
            ));
        }
        if max_interval.is_zero()
            || Instant::now().checked_add(max_interval).is_none()
            || time::Duration::try_from(max_interval).is_err()
        {
            return Err(error(
                StatusCode::BadRequest,
                "invalid Deferred checkpoint interval",
            ));
        }
        self.deferred_interval = Some(max_interval);
        if let Some(ownership) = self.ownership() {
            ownership.set_deferred(max_interval);
        }
        Ok(self)
    }

    /// Requests the next `200 OK` page from an eligible acquisition.
    ///
    /// HTTP `304 Not Modified` responses are handled internally: a changed
    /// continuation updates `processed_at` with UTC time, an unchanged
    /// continuation leaves both fields unchanged (while still allowing pending
    /// Deferred progress to flush when due), the lease is requeued after
    /// `idle_delay`, and polling continues until a `200 OK` page, error, or
    /// cancellation occurs.
    ///
    /// # Errors
    ///
    /// Returns the selected lease's source/ownership error without secretly
    /// reading another lease. A later call selects peers before safe failed turns.
    /// Cancellation discards its local future and reservation without checkpoint writes.
    pub async fn next_batch(&self) -> Result<ChangeFeedBatch> {
        enum PollOutcome {
            Batch(Box<ChangeFeedBatch>),
            NotModified {
                diagnostics: Arc<DiagnosticsContext>,
                continuation: String,
                saved: Option<String>,
                turn: Turn,
            },
        }

        self.shared
            .cancellation
            .admit(|| {
                self.processing_started.store(true, Ordering::SeqCst);
                self.demanding
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            })?
            .map_err(|_| {
                error(
                    StatusCode::Conflict,
                    "a next-batch demand is already outstanding",
                )
            })?;
        let _demand = Demand(&self.demanding);
        'next_batch: loop {
            if self.options.idle_delay.is_zero() {
                azure_core::async_runtime::get_async_runtime()
                    .yield_now()
                    .await;
            }
            let mut receiver = self
                .shared
                .cancellation
                .wait(async { Ok(self.wake.lock().await) })
                .await?;
            let acquisition = loop {
                if self.shared.cancellation.is_requested() {
                    return Err(error(
                        StatusCode::Conflict,
                        "change feed processing is stopped",
                    ));
                }
                let (selected, wait) = self.shared.cancellation.admit(|| {
                    let mut ready = self.shared.ready.lock().expect("processing ready queue");
                    let mut selected = None;
                    let mut wait = None;
                    for _ in 0..ready.len() {
                        let item = ready.pop_front().expect("ready entry");
                        if !item.acquisition.active.load(Ordering::SeqCst)
                            || item.acquisition.releasing.load(Ordering::SeqCst)
                            || item.acquisition.suspended.load(Ordering::SeqCst)
                        {
                            continue;
                        }
                        let remaining = item
                            .due
                            .saturating_duration_since(item.acquisition.clock.now());
                        if remaining.is_zero() {
                            selected = Some(item.acquisition);
                            break;
                        }
                        wait = Some(wait.map_or(remaining, |prior: Duration| prior.min(remaining)));
                        ready.push_back(item);
                    }
                    (selected, wait)
                })?;
                if let Some(acquisition) = selected {
                    break acquisition;
                }
                // This is eligibility waiting, outside the source I/O timeout.
                let timer = azure_core::sleep(
                    time::Duration::try_from(wait.unwrap_or(Duration::from_secs(1)))
                        .expect("bounded idle delay"),
                );
                self.shared
                    .cancellation
                    .wait(async {
                        let _ = select(Box::pin(receiver.next()), Box::pin(timer)).await;
                        Ok(())
                    })
                    .await?;
            };
            drop(receiver);
            let mut turn = Turn {
                acquisition: acquisition.clone(),
                shared: self.shared.clone(),
                delay: self.options.idle_delay,
                finished: false,
            };
            let mut diagnostic = Phase::new(
                self.shared.cancellation.diagnostics(),
                DiagnosticPhase::SourceRead,
                Some(acquisition.lease_id()),
            );
            let mut topology = false;
            let mut error_diagnostics: Option<Arc<DiagnosticsContext>> = None;
            let result: Result<PollOutcome> = diagnostic.scope(async {
            let (range, saved) = acquisition.read_progress()?;
            let start = acquisition.initial_start.clone().unwrap_or_else(||self.options.start.clone());
            acquisition.diagnostic_event("cfp.start_position_selected",DiagnosticPhase::SourceRead,
                if saved.is_some() {
                    if acquisition.initial_start.is_some() {"Resuming acknowledged or persisted progress within an inherited child scope."}
                    else {"Resuming acknowledged progress, initialized from the saved checkpoint for this acquisition."}
                } else {
                    match &start {
                        ChangeFeedStartFrom::PointInTime(at) => {
                            // The timestamp is an explicit customer start, not an opaque token.
                            if let Some(reader)=self.shared.cancellation.diagnostics() {
                                reader.event("cfp.start_position_selected",Some(DiagnosticPhase::SourceRead),Some(&acquisition.lease_id()),
                                    &format!("Starting from configured timestamp {at} because no saved continuation exists."));
                            }
                            "A configured timestamp was selected."
                        }
                        _ => "Starting from Now because this lease has no saved continuation; earlier changes may be excluded.",
                    }
                });
            let range = FeedRange::new(
                range.min.as_str().try_into()?,
                range.max.as_str().try_into()?,
            )?;
            let mut operation = match self.mode {
                ChangeFeedMode::LatestVersion => {
                    CosmosOperation::change_feed(self.container.clone(), Some(range))
                }
                ChangeFeedMode::AllVersionsAndDeletes => {
                    CosmosOperation::change_feed_all_versions_and_deletes(
                        self.container.clone(),
                        Some(range),
                    )
                }
            }
            .with_change_feed_start(
                acquisition
                    .initial_start
                    .clone()
                    .unwrap_or_else(|| self.options.start.clone()),
            )
            .with_max_item_count(self.options.max_item_count);
            operation.change_feed_processing = true;
            for attempt in 0_u32..6 {
                if self.shared.cancellation.is_requested()
                    || !acquisition.active.load(Ordering::SeqCst)
                    || acquisition.releasing.load(Ordering::SeqCst)
                    || acquisition.suspended.load(Ordering::SeqCst)
                {
                    return Err(error(
                        StatusCode::Conflict,
                        "processing acquisition has ended",
                    ));
                }
                #[cfg(feature = "__internal_mocking")]
                {
                    let observer = self.before_read.lock().expect("read observer").clone();
                    if let Some(observer) = observer {
                        let id = acquisition.lease_id();
                        self.shared
                            .cancellation
                            .wait(async {
                                observer(id).await;
                                Ok(())
                            })
                            .await?;
                    }
                }
                acquisition.read_progress()?;
                let token = saved
                    .as_ref()
                    .map(|value| ContinuationToken::from_string(value.clone()));
                let options = OperationOptions::default();
                let result: Result<(CosmosResponse, String)> = self
                    .processing_wait(async {
                        let mut plan = self
                            .shared
                            .cancellation
                            .wait(self.source.plan_operation(
                                operation.clone(),
                                &options,
                                token.as_ref(),
                                &PlanOptions::default(),
                            ))
                            .await?;
                        let response = self
                            .shared
                            .cancellation
                            .wait(self.source.execute_plan(
                                &mut plan,
                                Some(self.container.clone()),
                                options,
                            ))
                            .await?
                            .ok_or_else(|| {
                                error(
                                    StatusCode::InternalServerError,
                                    "change feed pipeline unexpectedly drained",
                                )
                            })?;
                        let continuation = plan.to_continuation_token()?.as_str().to_owned();
                        Ok((response, continuation))
                    })
                    .await;
                #[cfg(feature = "__internal_mocking")]
                {
                    let observer = self.after_read.lock().expect("page observer").clone();
                    if let Some(observer) = observer {
                        let id = acquisition.lease_id();
                        observer(&id, saved.as_deref(), &result);
                    }
                }
                match result {
                    Ok((response, continuation)) => {
                        acquisition.read_progress()?;
                        if !acquisition.active.load(Ordering::SeqCst)
                            || acquisition.releasing.load(Ordering::SeqCst)
                            || acquisition.suspended.load(Ordering::SeqCst)
                            || self.shared.cancellation.is_requested()
                        {
                            return Err(error(
                                StatusCode::Conflict,
                                "response belongs to ended acquisition",
                            ));
                        }
                        if response.status().status_code() == StatusCode::NotModified {
                            return Ok(PollOutcome::NotModified {
                                diagnostics: response.diagnostics(),
                                continuation,
                                saved,
                                turn,
                            });
                        }
                        return Ok(PollOutcome::Batch(Box::new(ChangeFeedBatch {
                            response: Some(response),
                            continuation,
                            turn,
                        })));
                    }
                    Err(error) => {
                        if super::topology::is_topology_event(&error) {
                            topology = true;
                            error_diagnostics = error.diagnostics();
                            acquisition.suspended.store(true, Ordering::SeqCst);
                            let source = self.source.clone();
                            let container = self.container.clone();
                            let acquired = acquisition.clone();
                            let start = acquisition
                                .initial_start
                                .clone()
                                .unwrap_or_else(|| self.options.start.clone());
                            let Some(runtime) = self.ownership() else {
                                return Err(self::error(
                                    StatusCode::InternalServerError,
                                    "change feed ownership runtime is not active",
                                ));
                            };
                            let shared = self.shared.clone();
                            let event = error.clone();
                            let reported = event.clone();
                            let (send, receive) = futures::channel::oneshot::channel();
                            let task = azure_core::async_runtime::get_async_runtime().spawn(Box::pin(async move {
                                acquired.diagnostic_event("cfp.topology_decision",DiagnosticPhase::TopologyRecovery,"Source topology changed. Parent polling is suspended until recovery confirms successor eligibility.");
                                let result = async {
                                    super::topology::recover(&source, &container, &acquired, start).await?;
                                    if acquired.active.load(Ordering::SeqCst) && !acquired.suspended.load(Ordering::SeqCst) {
                                        shared.finish(acquired.clone(), Duration::ZERO);
                                    } else {
                                       let before = runtime.acquisitions();
                                       let result = runtime.reconcile_handoffs().await;
                                       for child in runtime.acquisitions() {
                                           if !before.iter().any(|old| Arc::ptr_eq(old,&child)) {
                                               shared.finish(child, Duration::ZERO);
                                           }
                                        }
                                       result?;
                                    }
                                    Ok(())
                                }.await;
                                let _ = send.send(result);
                            }));
                            let completion = async move {
                                task.await.map_err(|error| {
                                    super::topology::failure(format!("topology task failed: {error}"))
                                })?;
                                receive.await.map_err(|_| {
                                    super::topology::failure("topology task outcome unavailable")
                                })?
                            }
                            .boxed()
                            .shared();
                            self.recoveries
                                .lock()
                                .expect("recovery tasks mutex")
                                .push(completion.clone());
                            let result = completion.await;
                            turn.suppress_requeue();
                            if let Err(recovery) = result {
                                return Err(crate::CosmosErrorBuilder::from_error(recovery)
                                    .with_context(format!(
                                        "topology recovery failed; original event: {reported}"
                                    ))
                                    .build());
                            }
                            return Err(reported);
                        }
                        let status = u16::from(error.status().status_code());
                        let delay = error
                            .response()
                            .and_then(|response| response.headers().retry_after_ms)
                            .filter(|delay| *delay > 0);
                        if attempt == 5
                            || !(status == 429 || (500..600).contains(&status))
                            || delay.is_none()
                        {
                            let id = acquisition.lease_id();
                            return Err(crate::CosmosErrorBuilder::from_error(error)
                                .with_context(format!(
                                    "change feed source poll: lease={id}, workload={}, mode={:?}",
                                    acquisition.identity, self.mode
                                ))
                                .build());
                        }
                        acquisition.diagnostic_event("cfp.retry_scheduled",DiagnosticPhase::SourceRead,
                            &format!("Source read will be retried in {} ms.",delay.expect("positive retry delay")));
                        self.processing_wait(async {
                            acquisition
                                .clock
                                .sleep(Duration::from_millis(delay.expect("positive retry delay")))
                                .await;
                            Ok(())
                        })
                        .await?;
                    }
                }
            }
            unreachable!("bounded poll attempts")
            }).await;
            if topology {
                diagnostic.complete(&result);
            } else {
                diagnostic.finish(&result,if acquisition.active.load(Ordering::SeqCst) {
                    "Source read failed; no callback or progress advancement occurred. Valid ownership retries on a later turn behind ready peers."
                } else {
                    "Source reading stopped because the acquisition ended or expired. No callback or progress advancement occurred; this acquisition cannot resume processing."
                },false);
                if result.is_err() && !acquisition.active.load(Ordering::SeqCst) {
                    acquisition.diagnostic_event("cfp.ownership_changed",DiagnosticPhase::SourceRead,"Ownership ended or expired; source processing and stale release are suppressed.");
                }
            }
            match result {
                Ok(PollOutcome::Batch(batch)) => {
                    if let Some(response) = batch.response() {
                        self.notify_read_diagnostics(&response.diagnostics());
                    }
                    return Ok(*batch);
                }
                Ok(PollOutcome::NotModified {
                    diagnostics,
                    continuation,
                    saved,
                    mut turn,
                }) => {
                    self.notify_read_diagnostics(&diagnostics);
                    if acquisition.is_deferred() || saved.as_deref() != Some(continuation.as_str())
                    {
                        acknowledge_turn(&acquisition, &continuation, None).await?;
                    }
                    turn.finish(self.options.idle_delay);
                    continue 'next_batch;
                }
                Err(error) => {
                    if let Some(diagnostics) = error_diagnostics.or_else(|| error.diagnostics()) {
                        self.notify_read_diagnostics(&diagnostics);
                    }
                    return Err(error);
                }
            }
        }
    }

    /// Prevents new turns and wakes pending eligibility waits.
    pub fn stop_processing(&self) {
        self.shared.cancellation.request();
        let _ = self.shared.wake.unbounded_send(());
    }
    /// Reports processor-wide stop, not a lease-local failure.
    pub fn is_processing_stopped(&self) -> bool {
        self.shared.cancellation.is_requested()
    }

    async fn processing_wait<T>(
        &self,
        future: impl std::future::Future<Output = Result<T>>,
    ) -> Result<T> {
        self.shared.cancellation.wait(future).await
    }
    /// Installs test instrumentation before each logical page-read invocation.
    #[cfg(feature = "__internal_mocking")]
    #[doc(hidden)]
    pub fn set_before_read_observer(&self, observer: ReadObserver) {
        *self.before_read.lock().expect("read observer") = Some(observer);
    }
    /// Observes test source outcomes and saved/candidate progress without modifying them.
    #[cfg(feature = "__internal_mocking")]
    #[doc(hidden)]
    pub fn set_after_read_observer(&self, observer: PageObserver) {
        *self.after_read.lock().expect("page observer") = Some(observer);
    }
    /// Settles topology recovery and releases retained ownership after stopping processing.
    ///
    /// # Errors
    ///
    /// Returns ownership cleanup or topology recovery failures.
    pub async fn stop(&self) -> Result<()> {
        self.stop_processing();
        let Some(ownership) = self.ownership() else {
            return self.settle_recoveries().await;
        };
        let ((settled_leases, cleanup), recovery) =
            futures::join!(ownership.stop_from(0), self.settle_recoveries());
        // Release any child leases registered by split recovery after the initial ownership pass.
        let (_, late_cleanup) = ownership.stop_from(settled_leases).await;
        let cleanup = combine_stop_errors(
            cleanup,
            late_cleanup,
            "late acquisition cleanup also failed",
        );
        combine_stop_errors(cleanup, recovery, "topology recovery also failed")
    }

    async fn settle_recoveries(&self) -> Result<()> {
        let mut failure = None;
        let mut settled_count = 0;
        loop {
            let tasks = {
                let guard = self.recoveries.lock().expect("recovery tasks mutex");
                if settled_count >= guard.len() {
                    break;
                }
                let slice = guard[settled_count..].to_vec();
                settled_count = guard.len();
                slice
            };
            for task in tasks {
                if let Err(error) = task.await {
                    if !RunCancellation::is_canceled(&error) {
                        failure.get_or_insert(error);
                    }
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }
}
impl Drop for ChangeFeedDriverProcessor {
    fn drop(&mut self) {
        self.stop_processing();
    }
}
fn combine_stop_errors(primary: Result<()>, secondary: Result<()>, label: &str) -> Result<()> {
    match (primary, secondary) {
        (Ok(()), value) | (value, Ok(())) => value,
        (Err(primary), Err(secondary)) => Err(crate::CosmosErrorBuilder::from_error(primary)
            .with_context(format!("{label}: {secondary}"))
            .build()),
    }
}
fn validate_processing_options(
    mode: ChangeFeedMode,
    options: &ChangeFeedProcessingOptions,
) -> Result<()> {
    if Instant::now().checked_add(options.idle_delay).is_none()
        || time::Duration::try_from(options.idle_delay).is_err()
        || matches!(options.start, ChangeFeedStartFrom::Beginning)
        || (mode == ChangeFeedMode::AllVersionsAndDeletes
            && matches!(options.start, ChangeFeedStartFrom::PointInTime(_)))
    {
        return Err(error(
            StatusCode::BadRequest,
            "invalid processing ownership, idle delay, or start configuration",
        ));
    }
    Ok(())
}

fn error(status: StatusCode, message: &str) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(status))
        .with_message(message.to_owned())
        .build()
}
