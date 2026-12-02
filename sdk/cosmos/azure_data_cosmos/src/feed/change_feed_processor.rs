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

use azure_core::{fmt::SafeDebug, http::StatusCode, time::OffsetDateTime};
use azure_data_cosmos_driver::change_feed::processing::{
    ChangeFeedDriverProcessor, ChangeFeedProcessingOptions,
};
use azure_data_cosmos_driver::change_feed::{
    cancellation::RunCancellation,
    diagnostics::{ChangeFeedProcessorDiagnostics, ChangeFeedProcessorPhase as DiagnosticPhase},
    initialization::{WorkloadFeedMode, WorkloadInitializationOptions},
    ownership::start_lease_ownership_with_cancellation,
    ChangeFeedLeaseStore as DriverLeaseStore, CosmosLeaseStore,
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

/// Holds validated change feed processor configuration.
///
/// [`start()`](Self::start) initializes storage and maintains lease ownership.
/// Both checkpoint policies process typed batches. Deferred coalesces safe progress
/// in memory until a checkpoint step is due or ordinary shutdown requires a flush.
pub struct ChangeFeedProcessor<T> {
    configuration: WorkerConfig<T>,
    worker: Mutex<Option<Arc<WorkerHandle>>>,
}

struct WorkerHandle {
    cancellation: Arc<RunCancellation>,
    state: Arc<Mutex<WorkerState>>,
    shutdown: Shared<BoxFuture<'static, crate::Result<()>>>,
    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
    processor: Arc<Mutex<Option<Arc<ChangeFeedDriverProcessor>>>>,
}
impl WorkerHandle {
    fn request_stop(&self) {
        self.cancellation.request();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if *state != WorkerState::Stopped {
            *state = WorkerState::Stopping;
        }
    }
}
impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.request_stop();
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
    /// Concurrent lifecycle transitions return status 409 rather than overlap.
    /// Dropping this wait requests cancellation. Tracked startup work settles and
    /// cleans up confirmed ownership; [`stop()`](Self::stop) observes its result.
    pub async fn start(&self) -> crate::Result<()> {
        struct Defer<F: FnOnce()>(Option<F>);
        impl<F: FnOnce()> Drop for Defer<F> {
            fn drop(&mut self) {
                if let Some(f) = self.0.take() {
                    f();
                }
            }
        }

        let (cancellation, start_receive) = {
            let mut slot = self.worker.lock().expect("processor worker mutex");
            if let Some(worker) = slot.as_ref() {
                let state = *worker.state.lock().unwrap_or_else(|e| e.into_inner());
                if state == WorkerState::Running && !worker.cancellation.is_requested() {
                    return Ok(());
                }
                if state != WorkerState::Stopped {
                    return Err(CosmosError::builder()
                        .with_status(CosmosStatus::new(StatusCode::Conflict))
                        .with_message("processor lifecycle transition is already in progress")
                        .build());
                }
            }
            let config = self.configuration.clone();
            let cancellation = Arc::new(RunCancellation::default());
            cancellation.initialize_diagnostics(&config.workload_name, &config.worker_name);
            let state = Arc::new(Mutex::new(WorkerState::Starting));
            let processor = Arc::new(Mutex::new(None));
            let (start_send, start_receive) = oneshot::channel();
            let (stop_send, stop_receive) = oneshot::channel();
            let task_cancel = cancellation.clone();
            let task_state = state.clone();
            let task_processor = processor.clone();
            let task = azure_core::async_runtime::get_async_runtime().spawn(Box::pin(async move {
                let exit_cancel = task_cancel.clone();
                let exit_state = task_state.clone();
                let _on_exit = Defer(Some(move || {
                    exit_cancel.request();
                    *exit_state.lock().unwrap_or_else(|e| e.into_inner()) = WorkerState::Stopped;
                }));
                let result = Box::pin(run_worker(
                    config,
                    task_cancel.clone(),
                    task_state.clone(),
                    task_processor,
                    start_send,
                ))
                .await;
                if let Some(reader) = task_cancel.diagnostics() {
                    reader.report_stopped(&result);
                }
                *task_state.lock().unwrap_or_else(|e| e.into_inner()) = WorkerState::Stopped;
                let _ = stop_send.send(result);
            }));
            let shutdown = async move {
                task.await.map_err(|error| {
                    invalid_configuration(format!("processor task failed: {error}"))
                })?;
                stop_receive.await.map_err(|_| {
                    invalid_configuration("shutdown task ended without a recorded outcome")
                })?
            }
            .boxed()
            .shared();
            let worker = Arc::new(WorkerHandle {
                cancellation: cancellation.clone(),
                state,
                shutdown,
                #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
                processor,
            });
            *slot = Some(worker);
            (cancellation, start_receive)
        };
        let mut cancel_if_dropped = Defer(Some(move || cancellation.request()));
        let result = start_receive
            .await
            .map_err(|_| invalid_configuration("startup task ended without a recorded outcome"))?;
        cancel_if_dropped.0 = None;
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
        let worker = self.worker.lock().expect("processor worker mutex").clone();
        let Some(worker) = worker else {
            return Ok(());
        };
        worker.request_stop();
        worker.shutdown.clone().await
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
            .and_then(|worker| worker.cancellation.diagnostics())
    }

    /// Returns whether the ownership runtime has started and not been stopped.
    ///
    /// This does not assert lease validity, service health, or feed processing.
    pub fn is_started(&self) -> bool {
        self.worker
            .lock()
            .expect("processor worker mutex")
            .as_ref()
            .is_some_and(|worker| {
                *worker.state.lock().unwrap_or_else(|e| e.into_inner()) == WorkerState::Running
                    && !worker.cancellation.is_requested()
            })
    }

    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
    pub(crate) fn processing_for_testing(&self) -> Arc<ChangeFeedDriverProcessor> {
        self.worker
            .lock()
            .expect("processor worker mutex")
            .as_ref()
            .expect("worker started")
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
        if let Some(worker) = self.worker.lock().expect("processor worker mutex").as_ref() {
            worker.request_stop();
        }
    }
}

async fn run_worker<T>(
    config: WorkerConfig<T>,
    cancellation: Arc<RunCancellation>,
    state: Arc<Mutex<WorkerState>>,
    processor_slot: Arc<Mutex<Option<Arc<ChangeFeedDriverProcessor>>>>,
    startup: oneshot::Sender<crate::Result<()>>,
) -> crate::Result<()>
where
    T: DeserializeOwned + Send + 'static,
{
    let mode = match config.mode {
        ChangeFeedMode::LatestVersion => WorkloadFeedMode::LatestVersion,
        ChangeFeedMode::AllVersionsAndDeletes => WorkloadFeedMode::AllVersionsAndDeletes,
    };
    let mut options = WorkloadInitializationOptions {
        workload_name: config.workload_name,
        worker_name: config.worker_name,
        feed_mode: mode,
        bootstrap_timeout: config.bootstrap_timeout,
        verify_lease_coverage: config.lease_verification_enabled_on_restart,
    };
    let initialize = Box::pin(cancellation.observe_lifecycle(
        DiagnosticPhase::Initialization,
        async {
            cancellation.check()?;
            let deadline = Instant::now()
                .checked_add(options.bootstrap_timeout)
                .ok_or_else(|| invalid_configuration("bootstrap deadline overflow"))?;
            let store: Arc<dyn DriverLeaseStore> = match config.lease_storage {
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
                                Either::Right(_) => Err(CosmosError::builder()
                                    .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
                                    .with_message("lease-store setup validation timed out")
                                    .build()),
                            }
                        })
                        .await?;
                    store
                }
                LeaseStorage::Custom { store } => store.ok_or_else(|| {
                    invalid_configuration("missing validated driver lease-store binding")
                })?,
            };
            options.bootstrap_timeout = deadline
                .checked_duration_since(Instant::now())
                .filter(|duration| !duration.is_zero())
                .ok_or_else(|| invalid_configuration("initialization budget expired"))?;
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
            Ok::<_, CosmosError>((driver, container, ownership))
        },
    ))
    .await;
    let (driver, container, ownership) = match initialize {
        Ok(result) => result,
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
    let processing = ChangeFeedProcessingOptions {
        start: config.start,
        mode,
        max_item_count: config.max_item_count,
        idle_delay: config.feed_poll_delay,
    };
    let processor = {
        let configured =
            ChangeFeedDriverProcessor::new(driver, container, ownership.clone(), processing)
                .and_then(|processor| match config.checkpoint_policy {
                    ChangeFeedCheckpointPolicy::Eager => Ok(processor),
                    ChangeFeedCheckpointPolicy::Deferred { max_interval } => {
                        processor.with_deferred_persistence(max_interval)
                    }
                })
                .map(|processor| {
                    match config.monitored_container.cfp_read_diagnostics_observer() {
                        Some(observer) => processor.with_read_diagnostics_observer(observer),
                        None => processor,
                    }
                });
        match configured {
            Ok(processor) => Some(Arc::new(processor)),
            Err(error) => {
                let _ = startup.send(Err(error.clone()));
                let cleanup = ownership.stop().await;
                return cleanup.and(Err(error));
            }
        }
    };
    *processor_slot.lock().expect("processor publication mutex") = processor.clone();
    let recovery_processor = processor.clone();
    let mut startup = Some(startup);
    let admission = cancellation.admit(|| {
        *state.lock().unwrap_or_else(|e| e.into_inner()) = WorkerState::Running;
        let _ = startup.take().expect("startup sender").send(Ok(()));
    });
    if let Err(error) = admission {
        let _ = startup
            .take()
            .expect("unpublished startup sender")
            .send(Err(error));
    }
    let process = async {
        if let Some(processor) = processor {
            process_batches(processor, config.handler, &cancellation).await;
        } else {
            cancellation.requested().await;
        }
    };
    let result = match select(Box::pin(process), Box::pin(cancellation.requested())).await {
        Either::Left(_) => ownership.stop().await,
        Either::Right((_, processing)) => {
            let (_, cleanup) = futures::future::join(processing, ownership.stop()).await;
            cleanup
        }
    };
    let recovery = match recovery_processor {
        Some(processor) => processor.settle_recovery().await,
        None => Ok(()),
    };
    let late_cleanup = ownership.stop().await;
    let result = match (result, late_cleanup) {
        (Ok(()), value) | (value, Ok(())) => value,
        (Err(primary), Err(cleanup)) => Err(
            azure_data_cosmos_driver::CosmosErrorBuilder::from_error(primary)
                .with_context(format!("late acquisition cleanup also failed: {cleanup}"))
                .build(),
        ),
    };
    match (result, recovery) {
        (Ok(()), value) | (value, Ok(())) => value,
        (Err(primary), Err(recovery)) => Err(
            azure_data_cosmos_driver::CosmosErrorBuilder::from_error(primary)
                .with_context(format!("topology recovery also failed: {recovery}"))
                .build(),
        ),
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
                            Err(invalid_configuration(format!("callback panic: {message}")))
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

#[cfg(all(test, feature = "__internal_in_memory_emulator"))]
mod tests;
