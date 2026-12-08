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

use super::diagnostics::{ChangeFeedProcessorPhase as DiagnosticPhase, DiagnosticEvent, Phase};
use futures::{
    channel::mpsc,
    future::{select, BoxFuture, Shared},
    StreamExt,
};
use time::OffsetDateTime;

use crate::{
    change_feed::{
        processor::{
            bootstrap::{
                bootstrap_with_identity, validate_options as validate_bootstrap_options,
                BootstrapOptions,
            },
            cancellation::RunCancellation,
            checkpoint::checkpoint,
            diagnostics::ChangeFeedProcessorDiagnostics,
            errors::with_status as error,
            ownership::{spawn_shared_task, LeaseOwnershipManager, OwnedLease},
            processor_topology,
        },
        ChangeFeedLeaseStoreTarget,
    },
    clock::Clock,
    diagnostics::DiagnosticsContext,
    models::{
        ChangeFeedMode, ChangeFeedStartFrom, ContainerReference, ContinuationToken,
        CosmosOperation, CosmosResponse, FeedRange, MaxItemCountHint,
    },
    options::{OperationOptions, PlanOptions},
    CosmosDriver, CosmosError, Result,
};
use azure_core::http::StatusCode;

// ============================================================================
// Public configuration & options
// ============================================================================

/// Startup and processing configuration for [`ChangeFeedProcessor::configure`].
pub struct ChangeFeedStartOptions {
    /// Workload identity, feed mode, and bootstrap settings.
    pub bootstrap: BootstrapOptions,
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

// ============================================================================
// Poll queue & lease turn scheduling
// ============================================================================

/// One owned lease waiting in [`PollQueue`] until `poll_at` arrives.
struct ScheduledLease {
    owned_lease: Arc<OwnedLease>,
    poll_at: Instant,
}

/// Result of attempting to pop a ready lease from [`PollQueue`].
enum NextPollLease {
    /// A pollable lease is due right now.
    Ready(Arc<OwnedLease>),
    /// No lease is due yet; carries the delay until the soonest queued lease (if any).
    Waiting(Option<Duration>),
}

/// Round-robin queue of owned leases waiting for their next change feed poll turn.
struct PollQueue {
    scheduled_leases: Mutex<VecDeque<ScheduledLease>>,
    wake_sender: Mutex<mpsc::Sender<()>>,
    cancellation: Arc<RunCancellation>,
}

impl PollQueue {
    /// Signals any waiting consumer without growing unboundedly under sustained load.
    fn wake(&self) {
        let _ = self
            .wake_sender
            .lock()
            .expect("poll_queue wake_sender mutex")
            .try_send(());
    }

    /// Pushes a pollable lease to be polled after `delay` and wakes any waiting consumer.
    fn push_pollable_lease(&self, owned_lease: Arc<OwnedLease>, delay: Duration) {
        let _ = self.cancellation.admit(|| {
            if owned_lease.can_poll() {
                let poll_at = owned_lease.clock.now() + delay;
                self.scheduled_leases
                    .lock()
                    .expect("poll_queue scheduled_leases mutex")
                    .push_back(ScheduledLease {
                        owned_lease,
                        poll_at,
                    });
            }
        });
        self.wake();
    }

    /// Pops the first pollable lease whose `poll_at` has elapsed, discarding non-pollable entries.
    ///
    /// Inspects each currently queued lease at most once in FIFO order:
    /// 1. Lazily drops leases that can no longer poll (ended, releasing, or suspended).
    /// 2. Returns `NextPollLease::Ready` immediately for the first lease whose `poll_at <= now`.
    /// 3. Rotates unready leases to the back so an idle lease never blocks a ready peer behind it,
    ///    tracking the smallest remaining delay so the caller sleeps until the earliest wake-up.
    fn pop_pollable_lease(&self) -> Result<NextPollLease> {
        self.cancellation.admit(|| {
            let mut scheduled_leases = self
                .scheduled_leases
                .lock()
                .expect("poll_queue scheduled_leases mutex");
            let mut soonest_delay: Option<Duration> = None;

            for _ in 0..scheduled_leases.len() {
                let scheduled_lease = scheduled_leases.pop_front().expect("scheduled lease entry");
                if !scheduled_lease.owned_lease.can_poll() {
                    // Lazy eviction: do not re-push ended, releasing, or suspended leases.
                    continue;
                }
                let delay_until_due = scheduled_lease
                    .poll_at
                    .saturating_duration_since(scheduled_lease.owned_lease.clock.now());
                if delay_until_due.is_zero() {
                    return NextPollLease::Ready(scheduled_lease.owned_lease);
                }
                // Not due yet: record earliest wake-up and rotate behind peer leases.
                soonest_delay =
                    Some(soonest_delay.map_or(delay_until_due, |d| d.min(delay_until_due)));
                scheduled_leases.push_back(scheduled_lease);
            }

            NextPollLease::Waiting(soonest_delay)
        })
    }
}

/// RAII checkout guard for one lease popped from [`PollQueue`].
///
/// Re-enqueues the lease on [`complete`](Self::complete) or automatically on [`Drop`]
/// (unless suppressed after topology recovery), ensuring a checked-out lease is never lost.
struct LeasePollTurn {
    owned_lease: Arc<OwnedLease>,
    poll_queue: Arc<PollQueue>,
    idle_delay: Duration,
    completed: bool,
}

impl LeasePollTurn {
    /// Marks this turn handled without re-enqueuing (used when topology recovery re-enqueues).
    fn suppress_requeue(&mut self) {
        self.completed = true;
    }

    /// Completes this turn and pushes the lease back onto [`PollQueue`] after `delay`.
    fn complete(&mut self, delay: Duration) {
        if !self.completed {
            self.completed = true;
            self.poll_queue
                .push_pollable_lease(self.owned_lease.clone(), delay);
        }
    }
}

impl Drop for LeasePollTurn {
    fn drop(&mut self) {
        if !self.completed {
            self.owned_lease.diagnostic_event(
                DiagnosticEvent::PhaseCompleted,
                DiagnosticPhase::Acknowledgment,
                "Batch abandoned without accepting new progress; safe saved or acknowledged progress remains available for replay.",
            );
        }
        self.complete(self.idle_delay);
    }
}

/// RAII guard enforcing at most one in-flight [`ChangeFeedProcessor::next_batch`] call.
struct NextBatchGuard<'a>(&'a AtomicBool);

impl Drop for NextBatchGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

// ============================================================================
// Processor lifecycle & queue scheduling
// ============================================================================

type ReadDiagnosticsObserver = Arc<dyn Fn(&DiagnosticsContext) + Send + Sync>;

struct DriverStartup {
    lease_store: ChangeFeedLeaseStoreTarget,
    bootstrap: BootstrapOptions,
}

/// Outcome of polling one lease from the source container.
enum PollOutcome {
    Batch(Box<ChangeFeedBatch>),
    NotModified {
        diagnostics: Arc<DiagnosticsContext>,
        continuation: String,
        saved: Option<String>,
        lease_poll_turn: LeasePollTurn,
    },
}

/// Driver-owned round-robin demand and turn tracking over retained owned leases.
pub struct ChangeFeedProcessor {
    source: Arc<CosmosDriver>,
    container: Mutex<ContainerReference>,
    change_feed_mode: ChangeFeedMode,
    options: ChangeFeedProcessingOptions,
    deferred_interval: Option<Duration>,
    startup: Mutex<Option<DriverStartup>>,
    lease_ownership_manager: Mutex<Option<Arc<LeaseOwnershipManager>>>,
    poll_queue: Arc<PollQueue>,
    // Wakes `wait_for_next_lease` early when leases are pushed or stop is requested.
    wake_receiver: futures::lock::Mutex<mpsc::Receiver<()>>,
    // Enforces single-flight `next_batch(&self)` at runtime (guarded by `NextBatchGuard`).
    next_batch_in_flight: AtomicBool,
    // One-way latch preventing `with_deferred_persistence` from switching policies mid-run.
    processing_started: AtomicBool,
    recoveries: Mutex<Vec<Shared<BoxFuture<'static, Result<()>>>>>,
    read_diagnostics: Option<ReadDiagnosticsObserver>,
    #[cfg(feature = "__internal_mocking")]
    before_read: Mutex<Option<ReadObserver>>,
    #[cfg(feature = "__internal_mocking")]
    after_read: Mutex<Option<PageObserver>>,
}

impl ChangeFeedProcessor {
    // --- Lifecycle: configure, new, start, stop ---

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
        options: ChangeFeedStartOptions,
    ) -> Result<Self> {
        let change_feed_mode = options.bootstrap.feed_mode;
        validate_bootstrap_options(&options.bootstrap)?;
        validate_processing_options(change_feed_mode, &options.processing)?;
        let cancellation = Arc::new(RunCancellation::default());
        cancellation.initialize_diagnostics(
            &options.bootstrap.workload_name,
            &options.bootstrap.worker_name,
        );
        let (wake_sender, wake_receiver) = mpsc::channel(1);
        Ok(Self {
            source,
            container: Mutex::new(container),
            change_feed_mode,
            options: options.processing,
            deferred_interval: None,
            startup: Mutex::new(Some(DriverStartup {
                lease_store,
                bootstrap: options.bootstrap,
            })),
            lease_ownership_manager: Mutex::new(None),
            poll_queue: Arc::new(PollQueue {
                scheduled_leases: Mutex::new(VecDeque::new()),
                wake_sender: Mutex::new(wake_sender),
                cancellation,
            }),
            wake_receiver: futures::lock::Mutex::new(wake_receiver),
            next_batch_in_flight: AtomicBool::new(false),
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
        lease_ownership_manager: Arc<LeaseOwnershipManager>,
        options: ChangeFeedProcessingOptions,
    ) -> Result<Self> {
        if !lease_ownership_manager.is_running() {
            return Err(error(
                StatusCode::BadRequest,
                "invalid processing ownership, idle delay, or start configuration",
            ));
        }
        let change_feed_mode = lease_ownership_manager.change_feed_mode();
        validate_processing_options(change_feed_mode, &options)?;
        let (wake_sender, wake_receiver) = mpsc::channel(1);
        let cancellation = lease_ownership_manager.cancellation();
        let owned_leases = lease_ownership_manager.owned_leases();
        let poll_queue = Arc::new(PollQueue {
            scheduled_leases: Mutex::new(VecDeque::new()),
            wake_sender: Mutex::new(wake_sender),
            cancellation,
        });
        let queue_for_wake = poll_queue.clone();
        lease_ownership_manager.set_wake_callback(Arc::new(move || queue_for_wake.wake()));
        for owned_lease in owned_leases {
            poll_queue.push_pollable_lease(owned_lease, Duration::ZERO);
        }
        Ok(Self {
            source,
            container: Mutex::new(container),
            change_feed_mode,
            options,
            deferred_interval: None,
            startup: Mutex::new(None),
            lease_ownership_manager: Mutex::new(Some(lease_ownership_manager)),
            poll_queue,
            wake_receiver: futures::lock::Mutex::new(wake_receiver),
            next_batch_in_flight: AtomicBool::new(false),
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
            if self.lease_ownership_manager().is_some() {
                return Ok(());
            }
            return Err(error(
                StatusCode::InternalServerError,
                "change feed driver processor cannot be started again",
            ));
        };
        let cancellation = self.poll_queue.cancellation.clone();
        let options = startup.bootstrap;
        let lease_ownership_manager = Box::pin(cancellation.observe_lifecycle(
            DiagnosticPhase::Initialization,
            async {
                cancellation.check()?;
                let worker = options.worker_name.clone();
                let change_feed_mode = options.feed_mode;
                let (lease_store, workload_identity, resolved_container) = bootstrap_with_identity(
                    self.source.clone(),
                    self.resolved_container(),
                    startup.lease_store,
                    options,
                    &cancellation,
                )
                .await?;
                *self.container.lock().expect("driver container mutex") = resolved_container;
                let lease_ownership_manager = Arc::new(
                    LeaseOwnershipManager::start(
                        lease_store,
                        Clock::default(),
                        workload_identity,
                        worker,
                        change_feed_mode,
                        cancellation.clone(),
                    )
                    .await?,
                );
                Ok::<_, CosmosError>(lease_ownership_manager)
            },
        ))
        .await?;
        if let Some(max_interval) = self.deferred_interval {
            lease_ownership_manager.set_deferred(max_interval);
        }
        let queue_for_wake = self.poll_queue.clone();
        lease_ownership_manager.set_wake_callback(Arc::new(move || queue_for_wake.wake()));
        let owned_leases = lease_ownership_manager.owned_leases();
        *self
            .lease_ownership_manager
            .lock()
            .expect("driver ownership mutex") = Some(lease_ownership_manager);
        for owned_lease in owned_leases {
            self.poll_queue
                .push_pollable_lease(owned_lease, Duration::ZERO);
        }
        Ok(())
    }

    /// Settles topology recovery and releases retained ownership after stopping processing.
    ///
    /// # Errors
    ///
    /// Returns ownership cleanup or topology recovery failures.
    pub async fn stop(&self) -> Result<()> {
        self.stop_processing();
        let Some(lease_ownership_manager) = self.lease_ownership_manager() else {
            return self.settle_recoveries().await;
        };
        let (_, recovery) =
            futures::join!(lease_ownership_manager.stop(), self.settle_recoveries(),);
        // Re-run stop() to also release any child leases acquired by split recovery during join.
        // Already-settled leases return their cached Shared completion result immediately.
        let cleanup = lease_ownership_manager.stop().await;
        combine_stop_errors(cleanup, recovery, "topology recovery also failed")
    }

    /// Prevents new turns and wakes pending eligibility waits.
    pub fn stop_processing(&self) {
        self.poll_queue.cancellation.request();
        self.poll_queue.wake();
    }

    /// Reports processor-wide stop, not a lease-local failure.
    pub fn is_processing_stopped(&self) -> bool {
        self.poll_queue.cancellation.is_requested()
    }

    /// Awaits all spawned topology recovery tasks (including any added while settling).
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

    // --- Queue polling & expired-lease acquisition ---

    /// Waits until a pollable lease is due in [`PollQueue`], periodically scanning for newly
    /// expired leases while unacquired leases remain.
    async fn wait_for_next_lease(&self) -> Result<Arc<OwnedLease>> {
        let mut wake_receiver = self
            .poll_queue
            .cancellation
            .wait(async { Ok(self.wake_receiver.lock().await) })
            .await?;
        loop {
            if self.poll_queue.cancellation.is_requested() {
                return Err(error(
                    StatusCode::Conflict,
                    "change feed processing is stopped",
                ));
            }
            let acquire_wait = self.scan_for_expired_leases().await?;
            let lease_wait = match self.poll_queue.pop_pollable_lease()? {
                NextPollLease::Ready(owned_lease) => return Ok(owned_lease),
                NextPollLease::Waiting(wait) => wait,
            };
            let sleep_duration = match (lease_wait, acquire_wait) {
                (Some(a), Some(b)) => a.min(b),
                (Some(delay), None) | (None, Some(delay)) => delay,
                (None, None) => Duration::from_secs(1),
            };
            // Eligibility wait is outside the source I/O timeout.
            let clock = self
                .lease_ownership_manager()
                .map(|manager| manager.clock().clone())
                .unwrap_or_default();
            let timer = clock.sleep(sleep_duration);
            self.poll_queue
                .cancellation
                .wait(async {
                    let _ = select(Box::pin(wake_receiver.next()), Box::pin(timer)).await;
                    Ok(())
                })
                .await?;
        }
    }

    /// Runs a due expired-lease acquisition scan and returns the remaining wait until the next scan.
    async fn scan_for_expired_leases(&self) -> Result<Option<Duration>> {
        let Some(lease_ownership_manager) = self.lease_ownership_manager() else {
            return Ok(None);
        };
        let Some(due) = lease_ownership_manager.next_acquire_check() else {
            return Ok(None);
        };
        let now = lease_ownership_manager.clock().now();
        if due <= now {
            let outcome = lease_ownership_manager.acquire_available().await;
            for owned_lease in outcome.acquired {
                self.poll_queue
                    .push_pollable_lease(owned_lease, Duration::ZERO);
            }
            if let Some(err) = outcome.error {
                if RunCancellation::is_canceled(&err) {
                    return Err(err);
                }
            }
        }
        Ok(lease_ownership_manager
            .next_acquire_check()
            .map(|next_due| {
                next_due.saturating_duration_since(lease_ownership_manager.clock().now())
            }))
    }

    // --- Change feed calls & topology recovery ---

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
        self.poll_queue
            .cancellation
            .admit(|| {
                self.processing_started.store(true, Ordering::SeqCst);
                self.next_batch_in_flight.compare_exchange(
                    false,
                    true,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                )
            })?
            .map_err(|_| {
                error(
                    StatusCode::Conflict,
                    "a next_batch call is already in flight",
                )
            })?;
        let _next_batch_guard = NextBatchGuard(&self.next_batch_in_flight);
        'next_batch: loop {
            if self.options.idle_delay.is_zero() {
                azure_core::async_runtime::get_async_runtime()
                    .yield_now()
                    .await;
            }
            let owned_lease = self.wait_for_next_lease().await?;
            let lease_poll_turn = LeasePollTurn {
                owned_lease: owned_lease.clone(),
                poll_queue: self.poll_queue.clone(),
                idle_delay: self.options.idle_delay,
                completed: false,
            };
            let mut diagnostic = Phase::new(
                self.poll_queue.cancellation.diagnostics(),
                DiagnosticPhase::SourceRead,
                Some(owned_lease.lease_id()),
            );
            let mut topology = false;
            let mut error_diagnostics: Option<Arc<DiagnosticsContext>> = None;
            let result = diagnostic
                .scope(self.poll_lease_with_retries(
                    &owned_lease,
                    lease_poll_turn,
                    &mut topology,
                    &mut error_diagnostics,
                ))
                .await;
            if topology {
                diagnostic.complete(&result);
            } else {
                diagnostic.finish(
                    &result,
                    if owned_lease.has_authority() {
                        "Source read failed; no callback or progress advancement occurred. Valid ownership retries on a later turn behind ready peers."
                    } else {
                        "Source reading stopped because the acquisition ended or expired. No callback or progress advancement occurred; this acquisition cannot resume processing."
                    },
                    false,
                );
                if result.is_err() && !owned_lease.has_authority() {
                    owned_lease.diagnostic_event(
                        DiagnosticEvent::OwnershipChanged,
                        DiagnosticPhase::SourceRead,
                        "Ownership ended or expired; source processing and stale release are suppressed.",
                    );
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
                    mut lease_poll_turn,
                }) => {
                    self.notify_read_diagnostics(&diagnostics);
                    if owned_lease.is_deferred() || saved.as_deref() != Some(continuation.as_str())
                    {
                        acknowledge_turn(&owned_lease, &continuation, None).await?;
                    }
                    lease_poll_turn.complete(self.options.idle_delay);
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

    /// Builds a change feed operation for `owned_lease` and executes up to 6 `Retry-After` attempts.
    async fn poll_lease_with_retries(
        &self,
        owned_lease: &Arc<OwnedLease>,
        mut lease_poll_turn: LeasePollTurn,
        topology: &mut bool,
        error_diagnostics: &mut Option<Arc<DiagnosticsContext>>,
    ) -> Result<PollOutcome> {
        let (range, saved) = owned_lease.read_progress()?;
        let start = self.options.start.clone();
        owned_lease.diagnostic_event(
            DiagnosticEvent::StartPositionSelected,
            DiagnosticPhase::SourceRead,
            if saved.is_some() {
                "Resuming acknowledged progress, initialized from the saved checkpoint for this acquisition."
            } else {
                match &start {
                    ChangeFeedStartFrom::PointInTime(at) => {
                        // The timestamp is an explicit customer start, not an opaque token.
                        if let Some(reader) = self.poll_queue.cancellation.diagnostics() {
                            reader.event(
                                DiagnosticEvent::StartPositionSelected,
                                Some(DiagnosticPhase::SourceRead),
                                Some(&owned_lease.lease_id()),
                                &format!(
                                    "Starting from configured timestamp {at} because no saved continuation exists."
                                ),
                            );
                        }
                        "A configured timestamp was selected."
                    }
                    ChangeFeedStartFrom::Beginning => {
                        "Starting from the beginning because this lease has no saved continuation."
                    }
                    _ => "Starting from Now because this lease has no saved continuation; earlier changes may be excluded.",
                }
            },
        );
        let container = self.resolved_container();
        let mut operation = match self.change_feed_mode {
            ChangeFeedMode::LatestVersion => CosmosOperation::change_feed(container, Some(range)),
            ChangeFeedMode::AllVersionsAndDeletes => {
                CosmosOperation::change_feed_all_versions_and_deletes(container, Some(range))
            }
        }
        .with_change_feed_start(start)
        .with_max_item_count(self.options.max_item_count);
        operation.change_feed_processing = true;

        for attempt in 0_u32..6 {
            if self.poll_queue.cancellation.is_requested() || !owned_lease.can_poll() {
                return Err(error(
                    StatusCode::Conflict,
                    "processing acquisition has ended",
                ));
            }
            #[cfg(feature = "__internal_mocking")]
            {
                let observer = self.before_read.lock().expect("read observer").clone();
                if let Some(observer) = observer {
                    let id = owned_lease.lease_id();
                    self.poll_queue
                        .cancellation
                        .wait(async {
                            observer(id).await;
                            Ok(())
                        })
                        .await?;
                }
            }
            owned_lease.read_progress()?;
            let result = self.read_single_page(&operation, saved.as_deref()).await;
            #[cfg(feature = "__internal_mocking")]
            {
                let observer = self.after_read.lock().expect("page observer").clone();
                if let Some(observer) = observer {
                    let id = owned_lease.lease_id();
                    observer(&id, saved.as_deref(), &result);
                }
            }
            match result {
                Ok((response, continuation)) => {
                    owned_lease.read_progress()?;
                    if !owned_lease.can_poll() || self.poll_queue.cancellation.is_requested() {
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
                            lease_poll_turn,
                        });
                    }
                    return Ok(PollOutcome::Batch(Box::new(ChangeFeedBatch {
                        response: Some(response),
                        continuation,
                        lease_poll_turn,
                    })));
                }
                Err(error) => {
                    if processor_topology::is_partition_split_or_merge(&error) {
                        *topology = true;
                        *error_diagnostics = error.diagnostics();
                        return self
                            .handle_partition_split_or_merge(
                                owned_lease,
                                error,
                                &mut lease_poll_turn,
                            )
                            .await;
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
                        let id = owned_lease.lease_id();
                        return Err(crate::CosmosErrorBuilder::from_error(error)
                            .with_context(format!(
                                "change feed source poll: lease={id}, workload={}, mode={:?}",
                                owned_lease.workload_identity, self.change_feed_mode
                            ))
                            .build());
                    }
                    let delay_ms = delay.expect("positive retry delay");
                    owned_lease.diagnostic_event(
                        DiagnosticEvent::RetryScheduled,
                        DiagnosticPhase::SourceRead,
                        &format!("Source read will be retried in {delay_ms} ms."),
                    );
                    self.poll_queue
                        .cancellation
                        .wait(async {
                            owned_lease
                                .clock
                                .sleep(Duration::from_millis(delay_ms))
                                .await;
                            Ok(())
                        })
                        .await?;
                }
            }
        }
        unreachable!("bounded poll attempts")
    }

    /// Executes one planned source change feed page read under run cancellation.
    async fn read_single_page(
        &self,
        operation: &CosmosOperation,
        saved_continuation: Option<&str>,
    ) -> Result<(CosmosResponse, String)> {
        let token =
            saved_continuation.map(|value| ContinuationToken::from_string(value.to_owned()));
        let options = OperationOptions::default();
        let mut plan = self
            .poll_queue
            .cancellation
            .wait(self.source.plan_operation(
                operation.clone(),
                &options,
                token.as_ref(),
                &PlanOptions::default(),
            ))
            .await?;
        let response = self
            .poll_queue
            .cancellation
            .wait(
                self.source
                    .execute_plan(&mut plan, Some(self.resolved_container()), options),
            )
            .await?
            .ok_or_else(|| {
                error(
                    StatusCode::InternalServerError,
                    "change feed pipeline unexpectedly drained",
                )
            })?;
        let continuation = plan.to_continuation_token()?.as_str().to_owned();
        Ok((response, continuation))
    }

    /// Suspends `owned_lease`, runs split/merge recovery, and enqueues surviving or child leases.
    async fn handle_partition_split_or_merge(
        &self,
        owned_lease: &Arc<OwnedLease>,
        topology_error: CosmosError,
        lease_poll_turn: &mut LeasePollTurn,
    ) -> Result<PollOutcome> {
        owned_lease.suspend();
        let source = self.source.clone();
        let container = self.resolved_container();
        let recovered_lease = owned_lease.clone();
        let Some(lease_ownership_manager) = self.lease_ownership_manager() else {
            return Err(error(
                StatusCode::InternalServerError,
                "change feed ownership manager is not active",
            ));
        };
        let poll_queue = self.poll_queue.clone();
        let idle_delay = self.options.idle_delay;
        let retry_delay = idle_delay.max(Duration::from_millis(100));
        let completion = spawn_shared_task("topology", async move {
            recovered_lease.diagnostic_event(
                DiagnosticEvent::TopologyDecision,
                DiagnosticPhase::TopologyRecovery,
                "Source topology changed. Parent polling is suspended while resolving replacement ranges.",
            );
            if let Err(recovery_error) =
                processor_topology::recover_split_or_merge(&source, &container, &recovered_lease)
                    .await
            {
                if !recovered_lease.is_deleted()
                    && recovered_lease.has_authority()
                    && !poll_queue.cancellation.is_requested()
                {
                    recovered_lease.resume_after_recovery_failure();
                    poll_queue.push_pollable_lease(recovered_lease.clone(), retry_delay);
                }
                return Err(recovery_error);
            }
            if !recovered_lease.is_deleted() {
                poll_queue.push_pollable_lease(recovered_lease.clone(), idle_delay);
            } else {
                let outcome = lease_ownership_manager.acquire_available().await;
                for child in outcome.acquired {
                    poll_queue.push_pollable_lease(child, Duration::ZERO);
                }
                if let Some(error) = outcome.error {
                    return Err(error);
                }
            }
            Ok(())
        });
        {
            let mut recoveries = self.recoveries.lock().expect("recovery tasks mutex");
            recoveries.retain(|task| task.peek().is_none());
            recoveries.push(completion.clone());
        }
        let result = completion.await;
        lease_poll_turn.suppress_requeue();
        if let Err(recovery) = result {
            return Err(crate::CosmosErrorBuilder::from_error(recovery)
                .with_context(format!(
                    "topology recovery failed; original event: {topology_error}"
                ))
                .build());
        }
        Err(topology_error)
    }

    // --- Configuration, diagnostics, cancellation & test hooks ---

    fn resolved_container(&self) -> ContainerReference {
        self.container
            .lock()
            .expect("driver container mutex")
            .clone()
    }

    fn lease_ownership_manager(&self) -> Option<Arc<LeaseOwnershipManager>> {
        self.lease_ownership_manager
            .lock()
            .expect("driver ownership mutex")
            .clone()
    }

    /// Returns the diagnostics reader for this processor run, if initialized.
    pub fn diagnostics(&self) -> Option<ChangeFeedProcessorDiagnostics> {
        self.poll_queue.cancellation.diagnostics()
    }

    /// Requests cancellation for this processor run (including in-flight startup or callbacks).
    pub fn cancel(&self) {
        self.poll_queue.cancellation.request();
    }

    /// Returns whether cancellation has been requested for this processor run.
    pub fn is_canceled(&self) -> bool {
        self.poll_queue.cancellation.is_requested()
    }

    /// Completes once cancellation is requested for this processor run.
    pub async fn canceled(&self) {
        self.poll_queue.cancellation.requested().await;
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
        self.poll_queue.cancellation.admit(on_running)
    }

    /// Records the terminal shutdown outcome in this run's diagnostics.
    pub fn report_stopped(&self, result: &Result<()>) {
        if let Some(reader) = self.poll_queue.cancellation.diagnostics() {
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
        if let Some(lease_ownership_manager) = self.lease_ownership_manager() {
            lease_ownership_manager.set_deferred(max_interval);
        }
        Ok(self)
    }
}

impl Drop for ChangeFeedProcessor {
    fn drop(&mut self) {
        self.stop_processing();
    }
}

// ============================================================================
// Returned batch receipt & acknowledgment
// ============================================================================

/// One raw `200 OK` page associated with exactly one originating acquisition and turn.
///
/// Applications receive typed changes, not this receipt. Dropping or abandoning
/// an unacknowledged batch preserves saved progress and requeues safe ownership.
pub struct ChangeFeedBatch {
    response: Option<CosmosResponse>,
    continuation: String,
    lease_poll_turn: LeasePollTurn,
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

    /// Returns the originating owned lease's ID for diagnostics.
    pub fn lease_id(&self) -> String {
        self.lease_poll_turn.owned_lease.lease_id()
    }

    /// Returns the logical [`FeedRange`] of the lease associated with this batch.
    pub fn feed_range(&self) -> FeedRange {
        self.lease_poll_turn.owned_lease.feed_range()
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
        acknowledge_turn(
            &self.lease_poll_turn.owned_lease,
            &self.continuation,
            processed_at,
        )
        .await?;
        let delay = if processed_at.is_none() {
            self.lease_poll_turn.idle_delay
        } else {
            Duration::ZERO
        };
        self.lease_poll_turn.complete(delay);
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
        match self.lease_poll_turn.owned_lease.cancellation.diagnostics() {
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
        let cancellation = &self.lease_poll_turn.owned_lease.cancellation;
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

/// Persists or records acknowledged turn progress with `Acknowledgment` phase diagnostics.
async fn acknowledge_turn(
    owned_lease: &Arc<OwnedLease>,
    continuation: &str,
    processed_at: Option<OffsetDateTime>,
) -> Result<()> {
    let mut diagnostic = Phase::new(
        owned_lease.cancellation.diagnostics(),
        DiagnosticPhase::Acknowledgment,
        Some(owned_lease.lease_id()),
    );
    let result = checkpoint(owned_lease, continuation, processed_at).await;
    // Checkpoint failures belong to persistence, not to a second failure slot.
    if result.is_err() {
        if owned_lease.is_deferred() {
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
    owned_lease.diagnostic_event(
        DiagnosticEvent::ProgressAcknowledged,
        DiagnosticPhase::Acknowledgment,
        if owned_lease.is_deferred() {
            "Safe progress accepted in memory under Deferred; this is not confirmation of persistence."
        } else {
            "Safe progress acknowledged after confirmed Eager persistence."
        },
    );
    Ok(())
}

// ============================================================================
// Validation & error helpers
// ============================================================================

/// Combines primary and secondary shutdown errors without discarding the primary cause.
fn combine_stop_errors(primary: Result<()>, secondary: Result<()>, label: &str) -> Result<()> {
    match (primary, secondary) {
        (Ok(()), value) | (value, Ok(())) => value,
        (Err(primary), Err(secondary)) => Err(crate::CosmosErrorBuilder::from_error(primary)
            .with_context(format!("{label}: {secondary}"))
            .build()),
    }
}

/// Validates idle delay and start-position compatibility with `change_feed_mode`.
fn validate_processing_options(
    change_feed_mode: ChangeFeedMode,
    options: &ChangeFeedProcessingOptions,
) -> Result<()> {
    if Instant::now().checked_add(options.idle_delay).is_none()
        || time::Duration::try_from(options.idle_delay).is_err()
        || (change_feed_mode == ChangeFeedMode::AllVersionsAndDeletes
            && !matches!(options.start, ChangeFeedStartFrom::Now))
    {
        return Err(error(
            StatusCode::BadRequest,
            "invalid processing ownership, idle delay, or start configuration",
        ));
    }
    Ok(())
}

// ============================================================================
// Test-only instrumentation hooks (`__internal_mocking`)
// ============================================================================

#[cfg(feature = "__internal_mocking")]
type ReadObserver = Arc<dyn Fn(String) -> futures::future::BoxFuture<'static, ()> + Send + Sync>;

#[cfg(feature = "__internal_mocking")]
type PageObserver =
    Arc<dyn Fn(&str, Option<&str>, &Result<(CosmosResponse, String)>) + Send + Sync>;

#[cfg(feature = "__internal_mocking")]
impl ChangeFeedProcessor {
    /// Installs test instrumentation before each logical page-read invocation.
    #[doc(hidden)]
    pub fn set_before_read_observer(&self, observer: ReadObserver) {
        *self.before_read.lock().expect("read observer") = Some(observer);
    }

    /// Observes test source outcomes and saved/candidate progress without modifying them.
    #[doc(hidden)]
    pub fn set_after_read_observer(&self, observer: PageObserver) {
        *self.after_read.lock().expect("page observer") = Some(observer);
    }
}
