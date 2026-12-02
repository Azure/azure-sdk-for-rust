// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01-public-api-and-configuration.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/03-single-lease-ownership.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

use std::{
    future::Future,
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use azure_core::{
    async_runtime::{get_async_runtime, SpawnedTask},
    fmt::SafeDebug,
    http::StatusCode,
    time::OffsetDateTime,
};
use azure_data_cosmos_driver::{
    change_feed::{
        cancellation::RunCancellation,
        diagnostics::{
            ChangeFeedProcessorDiagnostics, ChangeFeedProcessorPhase as DiagnosticPhase,
        },
        initialization::{WorkloadFeedMode, WorkloadInitializationOptions},
        ownership::{start_lease_ownership_with_cancellation, LeaseOwnershipRuntime},
        processing::{ChangeFeedDriverProcessor, ChangeFeedProcessingOptions},
        ChangeFeedLeaseStore as DriverLeaseStore, CosmosLeaseStore,
    },
    models::ContainerReference,
    CosmosDriver,
};
use futures::future::{select, Either};
use futures::{
    channel::oneshot,
    future::{BoxFuture, Shared},
    FutureExt,
};
use serde::de::DeserializeOwned;
use std::panic::AssertUnwindSafe;

use crate::{
    diagnostics::DiagnosticsContext,
    models::ChangeFeedItem,
    options::{
        ChangeFeedCheckpointPolicy, ChangeFeedMode, ChangeFeedStartFrom, LeaseStoreOptions,
        MaxItemCountHint,
    },
    ContainerClient, CosmosError, CosmosStatus,
};

const DEFAULT_MAX_ITEM_COUNT: NonZeroU32 = NonZeroU32::new(100).unwrap();

/// Type-erased async change feed batch handler stored by the builder and processor.
type BoxedChangeFeedHandler<T> = Arc<
    dyn Fn(
            ChangeFeedProcessorContext,
            Vec<ChangeFeedItem<T>>,
        ) -> BoxFuture<'static, crate::Result<()>>
        + Send
        + Sync
        + 'static,
>;

/// Identifies a delivered batch and its source-read diagnostics.
///
/// Contexts are supplied to the processor's change handler, not constructed by applications.
/// Clone or retain the context to keep its diagnostics alive after the handler
/// returns. [`diagnostics()`](Self::diagnostics) borrows from that owned context.
#[derive(Clone, SafeDebug)]
pub struct ChangeFeedProcessorContext {
    lease_token: String,
    diagnostics: Arc<DiagnosticsContext>,
}

impl ChangeFeedProcessorContext {
    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
    pub(crate) fn for_testing(lease_token: String, diagnostics: Arc<DiagnosticsContext>) -> Self {
        Self {
            lease_token,
            diagnostics,
        }
    }

    /// Returns the identifier of the lease associated with the batch.
    pub fn lease_token(&self) -> &str {
        &self.lease_token
    }

    /// Returns diagnostics for the source read, not application-handler execution.
    ///
    /// The associated processor reader copies the latest failures of this batch's
    /// originating run when explicitly read. It does not change the source
    /// request's timeline or predict this callback's outcome.
    pub fn diagnostics(&self) -> &DiagnosticsContext {
        &self.diagnostics
    }
}

#[derive(Clone)]
enum LeaseStorage {
    Container {
        store: Arc<CosmosLeaseStore>,
    },
    Custom {
        store: Option<Arc<dyn DriverLeaseStore>>,
    },
}

/// Configures a change feed processor without performing I/O.
///
/// Available with the `unstable_change_feed_processor` feature.
/// [`ChangeFeedProcessor::start()`] bootstraps storage and starts lease renewal;
/// [`ChangeFeedProcessor::stop()`] settles ownership operations and releases leases.
///
/// Initial-start setters replace one another; the last call wins. They apply
/// only to leases without saved progress and must never override saved progress.
/// Both policies process typed batches. Eager waits for durable checkpoints;
/// Deferred accepts safe progress in memory and flushes it on ordinary awaited stop.
///
/// # Examples
///
/// This builds configuration using already-resolved container clients. Obtaining
/// those clients can perform I/O; building the processor does not.
///
/// ```
/// use azure_data_cosmos::{
///     feed::{ChangeFeedProcessor, ChangeFeedProcessorBuilder, ChangeFeedProcessorContext},
///     models::ChangeFeedItem,
///     options::{ChangeFeedCheckpointPolicy, ChangeFeedMode, LeaseStoreOptions},
///     ContainerClient,
/// };
/// use serde::Deserialize;
///
/// #[derive(Deserialize)]
/// struct Order {
///     id: String,
/// }
///
/// async fn configure(source: ContainerClient, leases: ContainerClient)
///     -> azure_data_cosmos::Result<()>
/// {
///     let label = std::sync::Arc::new(String::from("orders"));
///     let processor: ChangeFeedProcessor<Order> = ChangeFeedProcessorBuilder::new(
///         ChangeFeedMode::LatestVersion,
///         source,
///         LeaseStoreOptions::CosmosDb {
///             lease_container: leases,
///         },
///         "orders",
///         "worker-01",
///         move |context: ChangeFeedProcessorContext, changes: Vec<ChangeFeedItem<Order>>| {
///             let label = label.clone();
///             async move {
///                 for change in changes {
///                     if let Some(order) = change.current() {
///                         println!("[{label}] {}: {}", context.lease_token(), order.id);
///                     }
///                 }
///                 Ok(())
///             }
///         },
///     )
///     .with_start_from_now()
///     .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
///     .build()?;
///
///     assert!(!processor.is_started());
///     // Eager processing may deliver changes after startup.
///     processor.start().await?;
///     processor.stop().await?;
///     Ok(())
/// }
/// ```
pub struct ChangeFeedProcessorBuilder<T> {
    config: WorkerConfig<T>,
}

impl<T> ChangeFeedProcessorBuilder<T>
where
    T: DeserializeOwned + Send + 'static,
{
    /// Creates configuration with the source container, lease-store selection,
    /// identities, mode, and handler.
    ///
    /// [`LeaseStoreOptions::CosmosDb`] uses the supplied Cosmos container (which
    /// may use a different client and credentials, and requires `/id`
    /// partitioning, default TTL `-1`, and read/write permissions).
    /// [`LeaseStoreOptions::DriverConfigured`] requires a provider supplied in
    /// the source driver's setup, with no Cosmos lease container or fallback.
    ///
    /// The handler accepts any `Fn` returning a `Future<Output = Result<()>>`
    /// (including capturing closures and `async fn` items). Return success only
    /// after required application effects finish, and tolerate replay.
    ///
    /// Workload and worker names must not be blank. Cooperating workers share a
    /// workload name; each running worker needs a distinct worker name.
    /// Construction and [`build()`](Self::build) perform local configuration
    /// only without calling the provider, authenticating, or performing I/O.
    /// [`ChangeFeedProcessor::start()`] performs initialization.
    pub fn new<F, Fut>(
        mode: ChangeFeedMode,
        monitored_container: ContainerClient,
        lease_store: LeaseStoreOptions,
        workload_name: impl Into<String>,
        worker_name: impl Into<String>,
        handler: F,
    ) -> Self
    where
        F: Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = crate::Result<()>> + Send + 'static,
    {
        let storage = match lease_store {
            LeaseStoreOptions::CosmosDb { lease_container } => {
                let (driver, container) = lease_container.change_feed_source();
                LeaseStorage::Container {
                    store: Arc::new(CosmosLeaseStore::new(driver, container)),
                }
            }
            LeaseStoreOptions::DriverConfigured => LeaseStorage::Custom { store: None },
        };
        let handler: BoxedChangeFeedHandler<T> =
            Arc::new(move |context, items| handler(context, items).boxed());
        Self {
            config: WorkerConfig {
                monitored_container,
                lease_storage: storage,
                handler,
                mode,
                workload_name: workload_name.into(),
                worker_name: worker_name.into(),
                start: ChangeFeedStartFrom::Now,
                checkpoint_policy: ChangeFeedCheckpointPolicy::default(),
                max_item_count: MaxItemCountHint::Limit(DEFAULT_MAX_ITEM_COUNT),
                feed_poll_delay: Duration::from_secs(5),
                bootstrap_timeout: Duration::from_secs(120),
                lease_verification_enabled_on_restart: false,
            },
        }
    }

    /// Selects the current position for leases without saved progress (the default).
    ///
    /// Replaces any previously selected timestamp.
    pub fn with_start_from_now(mut self) -> Self {
        self.config.start = ChangeFeedStartFrom::Now;
        self
    }

    /// Selects changes after `time` for leases without saved progress; Latest Version only.
    ///
    /// Replaces any previously selected initial position.
    pub fn with_start_time(mut self, time: OffsetDateTime) -> Self {
        self.config.start = ChangeFeedStartFrom::PointInTime(time);
        self
    }

    /// Sets checkpoint persistence policy; defaults to five-minute deferred persistence.
    pub fn with_checkpoint_policy(mut self, policy: ChangeFeedCheckpointPolicy) -> Self {
        self.config.checkpoint_policy = policy;
        self
    }

    /// Sets a per-source-read item-count hint; defaults to 100.
    ///
    /// This is not a hard batch-size or memory limit.
    pub fn with_max_item_count(mut self, hint: MaxItemCountHint) -> Self {
        self.config.max_item_count = hint;
        self
    }

    /// Sets the per-lease idle-read delay; defaults to five seconds.
    ///
    /// Zero disables the delay. Nonempty reads would not incur this delay.
    /// The duration must fit in the platform's monotonic clock.
    pub fn with_feed_poll_delay(mut self, delay: Duration) -> Self {
        self.config.feed_poll_delay = delay;
        self
    }

    /// Sets the initialization wait budget; defaults to 120 seconds.
    ///
    /// Must be positive and fit in the platform's monotonic clock.
    pub fn with_bootstrap_timeout(mut self, timeout: Duration) -> Self {
        self.config.bootstrap_timeout = timeout;
        self
    }

    /// Selects whether restart would verify lease coverage; defaults to `false`.
    ///
    /// Missing coverage must not be restored without a safe resume position.
    /// Verification fails if missing coverage cannot be recovered safely.
    pub fn with_lease_verification_enabled_on_restart(mut self, enabled: bool) -> Self {
        self.config.lease_verification_enabled_on_restart = enabled;
        self
    }

    /// Validates configuration and returns an inactive processor without I/O.
    ///
    /// Does not inspect lease documents, permissions, container partitioning, TTL,
    /// or service retention. No processing, coordination, or persistence is started.
    ///
    /// # Errors
    ///
    /// Returns a bad-request error for blank names, disallowed
    /// All Versions and Deletes start positions, zero checkpoint/bootstrap
    /// intervals, or durations outside the platform's monotonic-clock range.
    /// Selecting `DriverConfigured` without a configured source-driver provider fails.
    pub fn build(mut self) -> crate::Result<ChangeFeedProcessor<T>> {
        if let LeaseStorage::Custom { store } = &mut self.config.lease_storage {
            let (driver, _) = self.config.monitored_container.change_feed_source();
            *store = Some(driver.options().change_feed_lease_store().cloned()
                .ok_or_else(|| invalid_configuration("DriverConfigured requires a lease store in the source driver's configuration"))?);
        }
        validate_name(&self.config.workload_name, "workload_name")?;
        validate_name(&self.config.worker_name, "worker_name")?;
        match &self.config.start {
            ChangeFeedStartFrom::PointInTime(_)
                if self.config.mode == ChangeFeedMode::AllVersionsAndDeletes =>
            {
                return Err(invalid_configuration(
                    "AllVersionsAndDeletes supports only starting from now",
                ));
            }
            _ => {}
        }
        if let ChangeFeedCheckpointPolicy::Deferred { max_interval } = self.config.checkpoint_policy
        {
            validate_duration(max_interval, false, "checkpoint max_interval")?;
        }
        validate_duration(self.config.bootstrap_timeout, false, "bootstrap_timeout")?;
        validate_duration(self.config.feed_poll_delay, true, "feed_poll_delay")?;
        Ok(ChangeFeedProcessor {
            configuration: self.config,
            worker: Mutex::new(None),
        })
    }
}

/// Validated, immutable configuration retained by [`ChangeFeedProcessor`] and
/// cloned into each spawned worker run.
struct WorkerConfig<T> {
    monitored_container: ContainerClient,
    lease_storage: LeaseStorage,
    handler: BoxedChangeFeedHandler<T>,
    mode: ChangeFeedMode,
    workload_name: String,
    worker_name: String,
    start: ChangeFeedStartFrom,
    checkpoint_policy: ChangeFeedCheckpointPolicy,
    max_item_count: MaxItemCountHint,
    feed_poll_delay: Duration,
    bootstrap_timeout: Duration,
    lease_verification_enabled_on_restart: bool,
}

impl<T> Clone for WorkerConfig<T> {
    fn clone(&self) -> Self {
        Self {
            monitored_container: self.monitored_container.clone(),
            lease_storage: self.lease_storage.clone(),
            handler: self.handler.clone(),
            mode: self.mode,
            workload_name: self.workload_name.clone(),
            worker_name: self.worker_name.clone(),
            start: self.start.clone(),
            checkpoint_policy: self.checkpoint_policy,
            max_item_count: self.max_item_count,
            feed_poll_delay: self.feed_poll_delay,
            bootstrap_timeout: self.bootstrap_timeout,
            lease_verification_enabled_on_restart: self.lease_verification_enabled_on_restart,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerState {
    Starting,
    Running,
    Stopping,
    Stopped,
}

// Shared so concurrent or repeated `stop()` calls observe the same cleanup outcome.
type ShutdownFuture = Shared<BoxFuture<'static, crate::Result<()>>>;

/// Holds validated change feed processor configuration.
///
/// [`start()`](Self::start) initializes storage and maintains lease ownership.
/// Both checkpoint policies process typed batches. Deferred coalesces safe progress
/// in memory until a checkpoint step is due or ordinary shutdown requires a flush.
pub struct ChangeFeedProcessor<T> {
    configuration: WorkerConfig<T>,
    worker: Mutex<Option<(Arc<WorkerControl>, ShutdownFuture)>>,
}

/// Shared lifecycle state and cancellation handle for one `start()..stop()` execution.
struct WorkerControl {
    cancellation: Arc<RunCancellation>,
    state: Mutex<WorkerState>,
    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
    processor: Mutex<Option<Arc<ChangeFeedDriverProcessor>>>,
}
impl WorkerControl {
    fn spawn<T>(
        config: WorkerConfig<T>,
    ) -> (
        Arc<Self>,
        ShutdownFuture,
        oneshot::Receiver<crate::Result<()>>,
    )
    where
        T: DeserializeOwned + Send + 'static,
    {
        let cancellation = Arc::new(RunCancellation::default());
        cancellation.initialize_diagnostics(&config.workload_name, &config.worker_name);
        let control = Arc::new(Self {
            cancellation,
            state: Mutex::new(WorkerState::Starting),
            #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
            processor: Mutex::new(None),
        });
        let (start_send, start_receive) = oneshot::channel();
        let (stop_send, stop_receive) = oneshot::channel();
        let task_control = control.clone();
        let task = get_async_runtime().spawn(Box::pin(async move {
            // Guarantees cancellation and `Stopped` even if the task unwinds on a panic.
            let exit_guard = WorkerLifecycleGuard::mark_stopped_on_exit(task_control.clone());
            let result = Box::pin(run_worker(config, task_control.clone(), start_send)).await;
            task_control.report_stopped(&result);
            // Publish `Stopped` before waking `stop()` waiters so an immediate restart never races.
            drop(exit_guard);
            let _ = stop_send.send(result);
        }));
        let shutdown = await_worker_shutdown(task, stop_receive).boxed().shared();
        (control, shutdown, start_receive)
    }

    fn state(&self) -> WorkerState {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_running(&self) -> bool {
        self.state() == WorkerState::Running && !self.cancellation.is_requested()
    }

    fn mark_running(&self) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = WorkerState::Running;
    }

    fn request_stop(&self) {
        self.cancellation.request();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if *state != WorkerState::Stopped {
            *state = WorkerState::Stopping;
        }
    }

    fn mark_stopped(&self) {
        self.cancellation.request();
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = WorkerState::Stopped;
    }

    fn report_stopped(&self, result: &crate::Result<()>) {
        if let Some(reader) = self.cancellation.diagnostics() {
            reader.report_stopped(result);
        }
    }

    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
    fn publish_processor(&self, processor: Arc<ChangeFeedDriverProcessor>) {
        *self.processor.lock().expect("processor publication mutex") = Some(processor);
    }
}

async fn await_worker_shutdown(
    task: SpawnedTask,
    stop_receive: oneshot::Receiver<crate::Result<()>>,
) -> crate::Result<()> {
    task.await.map_err(|error| {
        internal_error(format!(
            "change feed processor worker task terminated unexpectedly: {error}"
        ))
    })?;
    stop_receive.await.map_err(|_| {
        internal_error("change feed processor worker exited without reporting a shutdown outcome")
    })?
}

/// RAII guard that cancels startup if `start().await` is dropped, or marks the
/// worker `Stopped` if the spawned worker task exits or panics.
struct WorkerLifecycleGuard {
    control: Arc<WorkerControl>,
    mark_stopped: bool,
    armed: bool,
}
impl WorkerLifecycleGuard {
    fn cancel_on_drop(control: Arc<WorkerControl>) -> Self {
        Self {
            control,
            mark_stopped: false,
            armed: true,
        }
    }
    fn mark_stopped_on_exit(control: Arc<WorkerControl>) -> Self {
        Self {
            control,
            mark_stopped: true,
            armed: true,
        }
    }
    fn disarm(&mut self) {
        self.armed = false;
    }
}
impl Drop for WorkerLifecycleGuard {
    fn drop(&mut self) {
        if self.armed {
            if self.mark_stopped {
                self.control.mark_stopped();
            } else {
                self.control.cancellation.request();
            }
        }
    }
}

impl<T> ChangeFeedProcessor<T>
where
    T: DeserializeOwned + Send + 'static,
{
    /// Initializes workload storage, maintains ownership, and processes typed batches.
    ///
    /// Resolves source identity and initializes missing unowned range leases
    /// through the selected store. Existing compatible completion records skip
    /// initialization unless restart verification is enabled. One internal task
    /// requests pages and awaits typed callbacks. Eager persists before acknowledgment;
    /// Deferred accepts safe progress in memory and checks its interval on each page.
    /// Lease-local failures are logged and retried on later turns without
    /// advancing past failed work. Unowned leases are conditionally acquired and renewed
    /// every 10 seconds; already-owned normal leases are not taken over.
    /// Interrupted linked handoffs are fenced only to finish recovery before
    /// fresh child acquisitions. Calling this
    /// method while already started is a no-op.
    ///
    /// # Errors
    ///
    /// Returns initialization, configuration, provider, or acquisition errors.
    /// Concurrent lifecycle transitions return an error rather than overlapping.
    /// Dropping this wait requests cancellation. Tracked startup work settles and
    /// cleans up confirmed ownership; [`stop()`](Self::stop) observes its result.
    pub async fn start(&self) -> crate::Result<()> {
        // Release the mutex before awaiting startup so `stop()` can observe this worker.
        let (control, startup) = {
            let mut slot = self.worker.lock().expect("processor worker mutex");
            if let Some((control, _)) = slot.as_ref() {
                if control.is_running() {
                    return Ok(());
                }
                match control.state() {
                    WorkerState::Stopped => {}
                    WorkerState::Starting => {
                        return Err(internal_error("change feed processor is already starting"));
                    }
                    WorkerState::Stopping | WorkerState::Running => {
                        return Err(internal_error(
                            "change feed processor is stopping; wait for stop() to complete before starting again",
                        ));
                    }
                }
            }
            let (control, shutdown, startup) = WorkerControl::spawn(self.configuration.clone());
            *slot = Some((control.clone(), shutdown));
            (control, startup)
        };
        // Cancel background initialization if the caller drops `start().await` early.
        let mut startup_guard = WorkerLifecycleGuard::cancel_on_drop(control);
        let result = startup.await.map_err(|_| {
            internal_error("change feed processor worker exited unexpectedly during startup")
        })?;
        startup_guard.disarm();
        result
    }

    /// Stops processing, flushes required Deferred progress, and releases leases.
    ///
    /// Deferred draining retains necessary ownership maintenance. Issued mutations
    /// retain their operation budgets; each subsequent release has a five-second budget.
    /// Committed splits inherit only saved progress, so unsaved parent progress may replay.
    /// Pending source reads and callbacks are canceled, without advancing their progress.
    /// Calling before start is a no-op.
    ///
    /// # Errors
    ///
    /// Returns Deferred flush, renewal, expiration, conditional-write, or unconfirmed-cleanup
    /// failures. Local ownership use stays stopped on failure; a stored owner
    /// may remain. Concurrent and repeated stop calls observe the same recorded outcome.
    /// Dropping this wait leaves cleanup tracked; it does not confirm cleanup.
    pub async fn stop(&self) -> crate::Result<()> {
        let Some((control, shutdown)) = self.worker.lock().expect("processor worker mutex").clone()
        else {
            return Ok(());
        };
        control.request_stop();
        // No drop guard needed: dropping `stop().await` must leave background cleanup running.
        shutdown.await
    }

    /// Returns a reader for the current or most recently stopped run.
    ///
    /// Returns `None` before the first admitted start. Failed startup remains
    /// inspectable. A new start creates fresh state; previously retained readers
    /// continue to observe their original run without retaining its tasks.
    pub fn diagnostics(&self) -> Option<ChangeFeedProcessorDiagnostics> {
        self.worker
            .lock()
            .expect("processor worker mutex")
            .as_ref()
            .and_then(|(control, _)| control.cancellation.diagnostics())
    }

    /// Returns whether the ownership runtime has started and not been stopped.
    ///
    /// This does not assert lease validity, service health, or feed processing.
    pub fn is_started(&self) -> bool {
        self.worker
            .lock()
            .expect("processor worker mutex")
            .as_ref()
            .is_some_and(|(control, _)| control.is_running())
    }

    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
    pub(crate) fn processing_for_testing(&self) -> Arc<ChangeFeedDriverProcessor> {
        self.worker
            .lock()
            .expect("processor worker mutex")
            .as_ref()
            .expect("worker started")
            .0
            .processor
            .lock()
            .expect("processing test handle")
            .as_ref()
            .expect("feed processing started")
            .clone()
    }
}

impl<T> Drop for ChangeFeedProcessor<T> {
    fn drop(&mut self) {
        if let Some((control, _)) = self.worker.lock().expect("processor worker mutex").as_ref() {
            control.request_stop();
        }
    }
}

async fn run_worker<T>(
    config: WorkerConfig<T>,
    control: Arc<WorkerControl>,
    startup: oneshot::Sender<crate::Result<()>>,
) -> crate::Result<()>
where
    T: DeserializeOwned + Send + 'static,
{
    let mode = match config.mode {
        ChangeFeedMode::LatestVersion => WorkloadFeedMode::LatestVersion,
        ChangeFeedMode::AllVersionsAndDeletes => WorkloadFeedMode::AllVersionsAndDeletes,
    };

    // 1. Validate the lease store and bootstrap/acquire lease ownership.
    let (driver, container, ownership) =
        match initialize_ownership(&config, mode, &control.cancellation).await {
            Ok(initialized) => initialized,
            Err(error) => {
                let result = if RunCancellation::is_canceled(&error) {
                    Ok(())
                } else {
                    Err(error.clone())
                };
                let _ = startup.send(Err(error));
                return result;
            }
        };

    // 2. Build the driver feed processor on top of the active ownership runtime.
    let processor = match build_driver_processor(&config, mode, driver, container, &ownership) {
        Ok(processor) => processor,
        Err(error) => {
            let _ = startup.send(Err(error.clone()));
            let cleanup = ownership.stop().await;
            return cleanup.and(Err(error));
        }
    };
    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
    control.publish_processor(processor.clone());

    // 3. Flip state to `Running` and unblock `start().await` (unless stop already raced in).
    admit_startup(&control, startup);

    // 4. Process batches until `stop()` cancels the run, then let the driver settle and release leases.
    run_until_stopped(processor, config.handler, &control.cancellation).await
}

async fn initialize_ownership<T>(
    config: &WorkerConfig<T>,
    mode: WorkloadFeedMode,
    cancellation: &Arc<RunCancellation>,
) -> crate::Result<(
    Arc<CosmosDriver>,
    ContainerReference,
    Arc<LeaseOwnershipRuntime>,
)> {
    let mut options = WorkloadInitializationOptions {
        workload_name: config.workload_name.clone(),
        worker_name: config.worker_name.clone(),
        feed_mode: mode,
        bootstrap_timeout: config.bootstrap_timeout,
        verify_lease_coverage: config.lease_verification_enabled_on_restart,
    };
    Box::pin(
        cancellation.observe_lifecycle(DiagnosticPhase::Initialization, async {
            cancellation.check()?;
            let deadline = Instant::now()
                .checked_add(options.bootstrap_timeout)
                .ok_or_else(|| invalid_configuration("bootstrap deadline overflow"))?;
            let store: Arc<dyn DriverLeaseStore> = match &config.lease_storage {
                LeaseStorage::Container { store } => {
                    let timer = azure_core::sleep(
                        azure_core::time::Duration::try_from(options.bootstrap_timeout).map_err(
                            |error| {
                                invalid_configuration(format!("invalid bootstrap timer: {error}"))
                            },
                        )?,
                    );
                    cancellation
                        .wait(async {
                            match select(Box::pin(store.validate()), Box::pin(timer)).await {
                            Either::Left((result, _)) => result,
                            Either::Right(_) => Err(request_timeout(
                                "timed out validating the lease container within bootstrap_timeout",
                            )),
                        }
                        })
                        .await?;
                    store.clone()
                }
                LeaseStorage::Custom { store } => store.clone().ok_or_else(|| {
                    invalid_configuration("missing validated driver lease-store binding")
                })?,
            };
            options.bootstrap_timeout = deadline
                .checked_duration_since(Instant::now())
                .filter(|duration| !duration.is_zero())
                .ok_or_else(|| {
                    request_timeout(
                        "change feed processor initialization timed out within bootstrap_timeout",
                    )
                })?;
            let (driver, container) = config.monitored_container.change_feed_source();
            let ownership = Arc::new(
                start_lease_ownership_with_cancellation(
                    driver.clone(),
                    container.clone(),
                    store,
                    options,
                    cancellation.clone(),
                )
                .await?,
            );
            Ok((driver, container, ownership))
        }),
    )
    .await
}

fn build_driver_processor<T>(
    config: &WorkerConfig<T>,
    mode: WorkloadFeedMode,
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
    ownership: &Arc<LeaseOwnershipRuntime>,
) -> crate::Result<Arc<ChangeFeedDriverProcessor>> {
    let processing = ChangeFeedProcessingOptions {
        start: config.start.clone(),
        mode,
        max_item_count: config.max_item_count,
        idle_delay: config.feed_poll_delay,
    };
    let processor =
        ChangeFeedDriverProcessor::new(driver, container, ownership.clone(), processing)
            .and_then(|processor| match config.checkpoint_policy {
                ChangeFeedCheckpointPolicy::Eager => Ok(processor),
                ChangeFeedCheckpointPolicy::Deferred { max_interval } => {
                    processor.with_deferred_persistence(max_interval)
                }
            })
            .map(
                |processor| match config.monitored_container.cfp_read_diagnostics_observer() {
                    Some(observer) => processor.with_read_diagnostics_observer(observer),
                    None => processor,
                },
            )?;
    Ok(Arc::new(processor))
}

fn admit_startup(control: &WorkerControl, startup: oneshot::Sender<crate::Result<()>>) {
    let mut startup = Some(startup);
    let admission = control.cancellation.admit(|| {
        control.mark_running();
        let _ = startup.take().expect("startup sender").send(Ok(()));
    });
    if let Err(error) = admission {
        let _ = startup
            .take()
            .expect("unpublished startup sender")
            .send(Err(error));
    }
}

async fn run_until_stopped<T>(
    processor: Arc<ChangeFeedDriverProcessor>,
    handler: BoxedChangeFeedHandler<T>,
    cancellation: &RunCancellation,
) -> crate::Result<()>
where
    T: DeserializeOwned + Send + 'static,
{
    let process = process_batches(processor.clone(), handler, cancellation);
    match select(Box::pin(process), Box::pin(cancellation.requested())).await {
        Either::Left(_) => processor.stop().await,
        Either::Right((_, processing)) => {
            let (_, cleanup) = futures::future::join(processing, processor.stop()).await;
            cleanup
        }
    }
}

async fn process_batches<T>(
    run: Arc<ChangeFeedDriverProcessor>,
    handler: BoxedChangeFeedHandler<T>,
    cancellation: &RunCancellation,
) where
    T: DeserializeOwned + Send + 'static,
{
    loop {
        azure_core::async_runtime::get_async_runtime()
            .yield_now()
            .await;
        if cancellation.is_requested() {
            break;
        }
        let read = run.next_batch().await;
        let batch = match read {
            Ok(batch) => batch,
            Err(error) => {
                if cancellation.is_requested() {
                    break;
                }
                let _ = error; // The driver records the owning phase and safe consequence.
                continue;
            }
        };
        if cancellation.is_requested() {
            break;
        }
        let lease = match cancellation
            .wait(async { Ok(batch.lease_id().await) })
            .await
        {
            Ok(lease) => lease,
            Err(_) => break,
        };
        let response =
            crate::driver_bridge::driver_response_to_cosmos_response(batch.response().clone());
        let diagnostics = response.diagnostics();
        let reader = diagnostics.change_feed_processor_diagnostics();
        let Some(reader) = reader else {
            tracing::error!(
                "CFP batch is missing its originating run diagnostics; batch abandoned."
            );
            continue;
        };
        let decoded =
            reader
                .observe_adapter(DiagnosticPhase::Deserialization, &lease, async {
                    crate::feed::change_feed_iterator::deserialize_change_feed_items::<
                        ChangeFeedItem<T>,
                    >(response)
                })
                .await;
        let items = match decoded {
            Ok(items) => items,
            Err(error) => {
                let _ = error;
                continue;
            }
        };
        if items.is_empty() {
            if let Err(error) = batch.acknowledge(None).await {
                let _ = error;
            }
            continue;
        }
        let context = ChangeFeedProcessorContext {
            lease_token: lease.clone(),
            diagnostics,
        };
        let callback = reader
            .observe_adapter(
                DiagnosticPhase::ApplicationCallback,
                &lease,
                cancellation.wait(async {
                    AssertUnwindSafe(async { handler(context, items).await })
                        .catch_unwind()
                        .await
                        .unwrap_or_else(|panic| {
                            let message = panic
                                .downcast_ref::<&str>()
                                .copied()
                                .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                                .unwrap_or("non-string callback panic");
                            Err(internal_error(format!(
                                "change feed handler panicked: {message}"
                            )))
                        })
                }),
            )
            .await;
        match callback {
            Ok(()) => {
                if let Err(error) = batch.acknowledge(Some(OffsetDateTime::now_utc())).await {
                    let _ = error;
                }
            }
            Err(error) => {
                if cancellation.is_requested() {
                    break;
                }
                let _ = error;
            }
        }
    }
}

fn validate_name(value: &str, name: &str) -> crate::Result<()> {
    if value.trim().is_empty() {
        return Err(invalid_configuration(format!("{name} must not be blank")));
    }
    Ok(())
}

fn validate_duration(duration: Duration, allow_zero: bool, name: &str) -> crate::Result<()> {
    if (!allow_zero && duration.is_zero())
        || Instant::now().checked_add(duration).is_none()
        || azure_core::time::Duration::try_from(duration).is_err()
    {
        return Err(invalid_configuration(format!(
            "{name} must {}fit in the platform's monotonic clock",
            if allow_zero { "" } else { "be positive and " },
        )));
    }
    Ok(())
}

fn invalid_configuration(message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::BadRequest))
        .with_message(message.into())
        .build()
}

fn internal_error(message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::InternalServerError))
        .with_message(message.into())
        .build()
}

fn request_timeout(message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
        .with_message(message.into())
        .build()
}

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
mod tests;
