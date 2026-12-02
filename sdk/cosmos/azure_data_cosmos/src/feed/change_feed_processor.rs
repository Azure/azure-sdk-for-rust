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
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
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
///     options::{ChangeFeedCheckpointPolicy, ChangeFeedMode},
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
///         leases,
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
    _monitored_container: ContainerClient,
    _lease_storage: LeaseStorage,
    _handler: BoxedChangeFeedHandler<T>,
    mode: ChangeFeedMode,
    workload_name: String,
    worker_name: String,
    start: ChangeFeedStartFrom,
    checkpoint_policy: ChangeFeedCheckpointPolicy,
    _max_item_count: MaxItemCountHint,
    feed_poll_delay: Duration,
    bootstrap_timeout: Duration,
    min_scale_count: u32,
    max_scale_count: u32,
    _lease_verification_enabled_on_restart: bool,
}

impl<T> ChangeFeedProcessorBuilder<T>
where
    T: DeserializeOwned + Send + 'static,
{
    /// Creates configuration with required containers, identities, mode, and handler.
    ///
    /// Containers may use different clients and credentials. Lease storage requires
    /// `/id` partitioning, default TTL `-1`, and read/write permissions. Construction
    /// performs no I/O and does not verify these service-side requirements.
    ///
    /// The handler accepts any `Fn` returning a `Future<Output = Result<()>>`
    /// (including capturing closures and `async fn` items). Return success only
    /// after required application effects finish, and tolerate replay.
    ///
    /// Workload and worker names must not be blank. Cooperating workers share a
    /// workload name; each running worker needs a distinct worker name.
    /// Validation occurs in [`build()`](Self::build).
    pub fn new<F, Fut>(
        mode: ChangeFeedMode,
        monitored_container: ContainerClient,
        lease_container: ContainerClient,
        workload_name: impl Into<String>,
        worker_name: impl Into<String>,
        handler: F,
    ) -> Self
    where
        F: Fn(ChangeFeedProcessorContext, Vec<ChangeFeedItem<T>>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = crate::Result<()>> + Send + 'static,
    {
        Self::new_with_lease_store(
            mode,
            monitored_container,
            LeaseStoreOptions::CosmosDb { lease_container },
            workload_name,
            worker_name,
            handler,
        )
    }

    /// Creates configuration selecting the built-in or driver-configured store.
    ///
    /// [`LeaseStoreOptions::DriverConfigured`] requires a provider supplied in the
    /// source driver's setup, not a trait object or callback in this builder.
    /// No Cosmos lease container is required on that path and no fallback is used.
    /// Construction and [`build()`](Self::build) perform local configuration only;
    /// they do not call the provider, authenticate, or perform storage I/O.
    ///
    /// The store is retained for the processor's lifetime and shared references
    /// remain valid when another processor is dropped. Injection does not call
    /// the provider. [`ChangeFeedProcessor::start()`] performs initialization.
    pub fn new_with_lease_store<F, Fut>(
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
        Self::with_storage(
            mode,
            monitored_container,
            storage,
            workload_name.into(),
            worker_name.into(),
            handler,
        )
    }

    fn with_storage(
        mode: ChangeFeedMode,
        monitored_container: ContainerClient,
        lease_storage: LeaseStorage,
        workload_name: String,
        worker_name: String,
        handler: BoxedChangeFeedHandler<T>,
    ) -> Self {
        Self {
            _monitored_container: monitored_container,
            _lease_storage: lease_storage,
            _handler: handler,
            mode,
            workload_name,
            worker_name,
            start: ChangeFeedStartFrom::Now,
            checkpoint_policy: ChangeFeedCheckpointPolicy::default(),
            _max_item_count: MaxItemCountHint::Limit(DEFAULT_MAX_ITEM_COUNT),
            feed_poll_delay: Duration::from_secs(5),
            bootstrap_timeout: Duration::from_secs(120),
            min_scale_count: 0,
            max_scale_count: 0,
            _lease_verification_enabled_on_restart: false,
        }
    }

    /// Selects the current position for leases without saved progress (the default).
    ///
    /// Replaces any previously selected timestamp.
    pub fn with_start_from_now(mut self) -> Self {
        self.start = ChangeFeedStartFrom::Now;
        self
    }

    /// Selects changes after `time` for leases without saved progress; Latest Version only.
    ///
    /// Replaces any previously selected initial position.
    pub fn with_start_time(mut self, time: OffsetDateTime) -> Self {
        self.start = ChangeFeedStartFrom::PointInTime(time);
        self
    }

    /// Sets checkpoint persistence policy; defaults to five-minute deferred persistence.
    pub fn with_checkpoint_policy(mut self, policy: ChangeFeedCheckpointPolicy) -> Self {
        self.checkpoint_policy = policy;
        self
    }

    /// Sets a per-source-read item-count hint; defaults to 100.
    ///
    /// This is not a hard batch-size or memory limit.
    pub fn with_max_item_count(mut self, hint: MaxItemCountHint) -> Self {
        self._max_item_count = hint;
        self
    }

    /// Sets the per-lease idle-read delay; defaults to five seconds.
    ///
    /// Zero disables the delay. Nonempty reads would not incur this delay.
    /// The duration must fit in the platform's monotonic clock.
    pub fn with_feed_poll_delay(mut self, delay: Duration) -> Self {
        self.feed_poll_delay = delay;
        self
    }

    /// Sets the initialization wait budget; defaults to 120 seconds.
    ///
    /// Must be positive and fit in the platform's monotonic clock.
    pub fn with_bootstrap_timeout(mut self, timeout: Duration) -> Self {
        self.bootstrap_timeout = timeout;
        self
    }

    /// Sets the minimum target lease count; defaults to zero.
    ///
    /// This does not guarantee available work.
    pub fn with_min_scale_count(mut self, minimum: u32) -> Self {
        self.min_scale_count = minimum;
        self
    }

    /// Sets the maximum owned lease count; zero (the default) means uncapped.
    ///
    /// A nonzero maximum must be at least the minimum target lease count.
    pub fn with_max_scale_count(mut self, maximum: u32) -> Self {
        self.max_scale_count = maximum;
        self
    }

    /// Selects whether restart would verify lease coverage; defaults to `false`.
    ///
    /// Missing coverage must not be restored without a safe resume position.
    /// Verification fails if missing coverage cannot be recovered safely.
    pub fn with_lease_verification_enabled_on_restart(mut self, enabled: bool) -> Self {
        self._lease_verification_enabled_on_restart = enabled;
        self
    }

    /// Validates configuration and returns an inactive processor without I/O.
    ///
    /// Does not inspect lease documents, permissions, container partitioning, TTL,
    /// or service retention. No processing, coordination, or persistence is started.
    ///
    /// # Errors
    ///
    /// Returns a bad-request error for blank names or disallowed
    /// All Versions and Deletes start positions, zero checkpoint/bootstrap
    /// intervals, durations outside the platform's monotonic-clock range, or
    /// a nonzero maximum lease count below the minimum.
    /// Selecting `DriverConfigured` without a configured source-driver provider fails.
    pub fn build(mut self) -> crate::Result<ChangeFeedProcessor<T>> {
        if let LeaseStorage::Custom { store } = &mut self._lease_storage {
            let (driver, _) = self._monitored_container.change_feed_source();
            *store = Some(driver.options().change_feed_lease_store().cloned()
                .ok_or_else(|| invalid_configuration("DriverConfigured requires a lease store in the source driver's configuration"))?);
        }
        validate_name(&self.workload_name, "workload_name")?;
        validate_name(&self.worker_name, "worker_name")?;
        match &self.start {
            ChangeFeedStartFrom::PointInTime(_)
                if self.mode == ChangeFeedMode::AllVersionsAndDeletes =>
            {
                return Err(invalid_configuration(
                    "AllVersionsAndDeletes supports only starting from now",
                ));
            }
            _ => {}
        }
        if let ChangeFeedCheckpointPolicy::Deferred { max_interval } = self.checkpoint_policy {
            validate_duration(max_interval, false, "checkpoint max_interval")?;
        }
        validate_duration(self.bootstrap_timeout, false, "bootstrap_timeout")?;
        validate_duration(self.feed_poll_delay, true, "feed_poll_delay")?;
        if self.max_scale_count != 0 && self.max_scale_count < self.min_scale_count {
            return Err(invalid_configuration(
                "nonzero max_scale_count must be at least min_scale_count",
            ));
        }
        Ok(ChangeFeedProcessor {
            _configuration: self,
            run: Mutex::new(None),
        })
    }
}

/// Holds validated change feed processor configuration.
///
/// [`start()`](Self::start) initializes storage and maintains lease ownership.
/// Both checkpoint policies process typed batches. Deferred coalesces safe progress
/// in memory until a checkpoint step is due or ordinary shutdown requires a flush.
pub struct ChangeFeedProcessor<T> {
    _configuration: ChangeFeedProcessorBuilder<T>,
    run: Mutex<Option<Arc<WorkerRun>>>,
}

struct WorkerRun {
    cancellation: Arc<RunCancellation>,
    started: Arc<AtomicBool>,
    settled: Arc<AtomicBool>,
    startup: Shared<BoxFuture<'static, crate::Result<()>>>,
    shutdown: Shared<BoxFuture<'static, crate::Result<()>>>,
    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
    processor: Arc<Mutex<Option<Arc<ChangeFeedDriverProcessor>>>>,
}
impl Drop for WorkerRun {
    fn drop(&mut self) {
        self.cancellation.request();
        self.started.store(false, Ordering::SeqCst);
    }
}

struct StartWait {
    cancellation: Arc<RunCancellation>,
    completed: bool,
}
impl Drop for StartWait {
    fn drop(&mut self) {
        if !self.completed {
            self.cancellation.request();
        }
    }
}

struct RunConfiguration {
    source: ContainerClient,
    storage: LeaseStorage,
    options: WorkloadInitializationOptions,
    processing: ChangeFeedProcessingOptions,
    checkpoint_policy: ChangeFeedCheckpointPolicy,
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
        let startup = {
            let mut slot = self.run.lock().expect("processor run mutex");
            if let Some(run) = slot.as_ref() {
                if run.started.load(Ordering::SeqCst) && !run.cancellation.is_requested() {
                    return Ok(());
                }
                if !run.settled.load(Ordering::SeqCst) {
                    return Err(CosmosError::builder()
                        .with_status(CosmosStatus::new(StatusCode::Conflict))
                        .with_message("processor lifecycle transition is already in progress")
                        .build());
                }
            }
            let configuration = &self._configuration;
            let mode = match configuration.mode {
                ChangeFeedMode::LatestVersion => WorkloadFeedMode::LatestVersion,
                ChangeFeedMode::AllVersionsAndDeletes => WorkloadFeedMode::AllVersionsAndDeletes,
            };
            let options = WorkloadInitializationOptions {
                workload_name: configuration.workload_name.clone(),
                worker_name: configuration.worker_name.clone(),
                feed_mode: mode,
                bootstrap_timeout: configuration.bootstrap_timeout,
                verify_lease_coverage: configuration._lease_verification_enabled_on_restart,
            };
            let configuration = RunConfiguration {
                source: configuration._monitored_container.clone(),
                storage: configuration._lease_storage.clone(),
                options,
                processing: ChangeFeedProcessingOptions {
                    start: configuration.start.clone(),
                    mode,
                    max_item_count: configuration._max_item_count,
                    idle_delay: configuration.feed_poll_delay,
                },
                checkpoint_policy: configuration.checkpoint_policy,
            };
            let handler = self._configuration._handler.clone();
            let cancellation = Arc::new(RunCancellation::default());
            cancellation.initialize_diagnostics(
                &self._configuration.workload_name,
                &self._configuration.worker_name,
            );
            let started = Arc::new(AtomicBool::new(false));
            let settled = Arc::new(AtomicBool::new(false));
            let processor = Arc::new(Mutex::new(None));
            let (start_send, start_receive) = oneshot::channel();
            let (stop_send, stop_receive) = oneshot::channel();
            let task_cancel = cancellation.clone();
            let task_started = started.clone();
            let task_settled = settled.clone();
            let task_processor = processor.clone();
            let task = azure_core::async_runtime::get_async_runtime().spawn(Box::pin(async move {
                let result = Box::pin(run_worker(
                    configuration,
                    handler,
                    task_cancel.clone(),
                    task_started.clone(),
                    task_processor,
                    start_send,
                ))
                .await;
                if let Some(reader) = task_cancel.diagnostics() {
                    reader.report_stopped(&result);
                }
                task_started.store(false, Ordering::SeqCst);
                task_settled.store(true, Ordering::SeqCst);
                let _ = stop_send.send(result);
            }));
            let startup = async move {
                start_receive.await.map_err(|_| {
                    invalid_configuration("startup task ended without a recorded outcome")
                })?
            }
            .boxed()
            .shared();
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
            let run = Arc::new(WorkerRun {
                cancellation,
                started,
                settled,
                startup,
                shutdown,
                #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
                processor,
            });
            *slot = Some(run.clone());
            run
        };
        let mut wait = StartWait {
            cancellation: startup.cancellation.clone(),
            completed: false,
        };
        let result = startup.startup.clone().await;
        wait.completed = true;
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
        let run = self.run.lock().expect("processor run mutex").clone();
        let Some(run) = run else {
            return Ok(());
        };
        run.cancellation.request();
        run.started.store(false, Ordering::SeqCst);
        run.shutdown.clone().await
    }

    /// Returns a reader for the current or most recently stopped run.
    ///
    /// Returns `None` before the first admitted start. Failed startup remains
    /// inspectable. A new start creates fresh state; previously retained readers
    /// continue to observe their original run without retaining its tasks.
    pub fn diagnostics(&self) -> Option<ChangeFeedProcessorDiagnostics> {
        self.run
            .lock()
            .expect("processor run mutex")
            .as_ref()
            .and_then(|run| run.cancellation.diagnostics())
    }

    /// Returns whether the ownership runtime has started and not been stopped.
    ///
    /// This does not assert lease validity, service health, or feed processing.
    pub fn is_started(&self) -> bool {
        self.run
            .lock()
            .expect("processor run mutex")
            .as_ref()
            .is_some_and(|run| {
                run.started.load(Ordering::SeqCst) && !run.cancellation.is_requested()
            })
    }

    #[cfg(all(test, feature = "__internal_in_memory_emulator"))]
    pub(crate) fn processing_for_testing(&self) -> Arc<ChangeFeedDriverProcessor> {
        self.run
            .lock()
            .expect("processor run mutex")
            .as_ref()
            .expect("run started")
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
        if let Some(run) = self.run.lock().expect("processor run mutex").as_ref() {
            run.cancellation.request();
            run.started.store(false, Ordering::SeqCst);
        }
    }
}

async fn run_worker<T>(
    configuration: RunConfiguration,
    handler: BoxedChangeFeedHandler<T>,
    cancellation: Arc<RunCancellation>,
    started: Arc<AtomicBool>,
    processor_slot: Arc<Mutex<Option<Arc<ChangeFeedDriverProcessor>>>>,
    startup: oneshot::Sender<crate::Result<()>>,
) -> crate::Result<()>
where
    T: DeserializeOwned + Send + 'static,
{
    let mut options = configuration.options;
    let initialize = Box::pin(cancellation.observe_lifecycle(
        DiagnosticPhase::Initialization,
        async {
            cancellation.check()?;
            let deadline = Instant::now()
                .checked_add(options.bootstrap_timeout)
                .ok_or_else(|| invalid_configuration("bootstrap deadline overflow"))?;
            let store: Arc<dyn DriverLeaseStore> = match configuration.storage {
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
            let (driver, container) = configuration.source.change_feed_source();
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
    let processor = {
        let configured = ChangeFeedDriverProcessor::new(
            driver,
            container,
            ownership.clone(),
            configuration.processing,
        )
        .and_then(|processor| match configuration.checkpoint_policy {
            ChangeFeedCheckpointPolicy::Eager => Ok(processor),
            ChangeFeedCheckpointPolicy::Deferred { max_interval } => {
                processor.with_deferred_persistence(max_interval)
            }
        })
        .map(
            |processor| match configuration.source.cfp_read_diagnostics_observer() {
                Some(observer) => processor.with_read_diagnostics_observer(observer),
                None => processor,
            },
        );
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
        started.store(true, Ordering::SeqCst);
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
            process_batches(processor, handler, &cancellation).await;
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
