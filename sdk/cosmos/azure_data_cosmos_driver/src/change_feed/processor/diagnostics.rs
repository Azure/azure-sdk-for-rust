// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Run-bound latest failures and occurrence-time logging.

use super::{cancellation::RunCancellation, errors::internal as copy_error};
use crate::{CosmosError, Result};
use azure_core::fmt::SafeDebug;
use std::{
    cell::RefCell,
    future::Future,
    sync::{Arc, Mutex},
};
use time::OffsetDateTime;

/// Typed lifecycle log events emitted by the change feed processor.
///
/// Each variant maps to a static `tracing` event name (`cfp.*`) and fixed severity
/// level so subscribers can filter metadata consistently without dynamic strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiagnosticEvent {
    RunCreated,
    StartPositionSelected,
    OwnershipChanged,
    TopologyDecision,
    StopRequested,
    RunStopped,
    PhaseStarted,
    PhaseCompleted,
    ProgressAcknowledged,
    CheckpointDecided,
    RetryScheduled,
}

/// Lifecycle phase that owns a processor failure.
///
/// Numeric codes are stable across the native snapshot boundary. Unknown codes
/// must be rejected rather than converted to an enum by unchecked casting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
#[repr(u32)]
pub enum ChangeFeedProcessorPhase {
    /// Workload initialization.
    Initialization = 1,
    /// Conditional lease acquisition.
    Acquisition = 2,
    /// Ownership maintenance.
    Renewal = 3,
    /// Source page planning and reading.
    SourceRead = 4,
    /// Typed page decoding.
    Deserialization = 5,
    /// Application processing.
    ApplicationCallback = 6,
    /// Acceptance of safely processed progress.
    Acknowledgment = 7,
    /// Conditional checkpoint persistence.
    Checkpoint = 8,
    /// Partition handoff or remapping.
    TopologyRecovery = 9,
    /// Conditional owner release.
    Release = 10,
    /// Worker shutdown.
    Shutdown = 11,
}
impl ChangeFeedProcessorPhase {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Initialization => "initialization",
            Self::Acquisition => "acquisition",
            Self::Renewal => "renewal",
            Self::SourceRead => "source_read",
            Self::Deserialization => "deserialization",
            Self::ApplicationCallback => "application_callback",
            Self::Acknowledgment => "acknowledgment",
            Self::Checkpoint => "checkpoint",
            Self::TopologyRecovery => "topology_recovery",
            Self::Release => "release",
            Self::Shutdown => "shutdown",
        }
    }
}
impl TryFrom<u32> for ChangeFeedProcessorPhase {
    type Error = CosmosError;
    fn try_from(value: u32) -> Result<Self> {
        match value {
            1 => Ok(Self::Initialization),
            2 => Ok(Self::Acquisition),
            3 => Ok(Self::Renewal),
            4 => Ok(Self::SourceRead),
            5 => Ok(Self::Deserialization),
            6 => Ok(Self::ApplicationCallback),
            7 => Ok(Self::Acknowledgment),
            8 => Ok(Self::Checkpoint),
            9 => Ok(Self::TopologyRecovery),
            10 => Ok(Self::Release),
            11 => Ok(Self::Shutdown),
            _ => Err(copy_error("unknown processor diagnostic phase")),
        }
    }
}

/// An owned, sanitized observation of one phase failure.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
pub struct ChangeFeedProcessorFailure {
    lease_token: Option<String>,
    phase: ChangeFeedProcessorPhase,
    observed_at: OffsetDateTime,
    message: String,
}
impl ChangeFeedProcessorFailure {
    /// Returns the affected logical lease, or `None` for worker-wide failures.
    pub fn lease_token(&self) -> Option<&str> {
        self.lease_token.as_deref()
    }
    /// Returns the phase that observed this failure.
    pub fn phase(&self) -> ChangeFeedProcessorPhase {
        self.phase
    }
    /// Returns the original UTC failure-observation time.
    pub fn observed_at(&self) -> OffsetDateTime {
        self.observed_at
    }
    /// Returns safe error details and the consequential processor response.
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// An independent copy of the latest recorded failure in each populated phase.
///
/// An empty list means no recorded failures, not that the worker is healthy.
/// A later success does not erase an earlier failure.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
pub struct ChangeFeedProcessorDiagnosticsSnapshot {
    workload_name: String,
    worker_name: String,
    failures: Vec<ChangeFeedProcessorFailure>,
}
impl ChangeFeedProcessorDiagnosticsSnapshot {
    /// Returns the configured workload name, not the storage namespace.
    pub fn workload_name(&self) -> &str {
        &self.workload_name
    }
    /// Returns the configured reporting worker name.
    pub fn worker_name(&self) -> &str {
        &self.worker_name
    }
    /// Returns populated phase records only, in phase-code order.
    pub fn failures(&self) -> &[ChangeFeedProcessorFailure] {
        &self.failures
    }
}

pub(super) struct Store {
    workload_name: String,
    worker_name: String,
    pub(super) failures:
        Mutex<std::collections::BTreeMap<ChangeFeedProcessorPhase, ChangeFeedProcessorFailure>>,
}

/// Cloneable reader for the latest failures of one processor run.
///
/// Retains only identity and phase records, never tasks, leases, request
/// diagnostics, or batch payloads. Old readers remain associated with their
/// original run after restart. Reads perform no I/O and do not clear failures.
#[derive(Clone)]
pub struct ChangeFeedProcessorDiagnostics(pub(super) Arc<Store>);
impl std::fmt::Debug for ChangeFeedProcessorDiagnostics {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChangeFeedProcessorDiagnostics")
            .finish_non_exhaustive()
    }
}

impl ChangeFeedProcessorDiagnostics {
    pub(crate) fn new(workload_name: String, worker_name: String) -> Self {
        let reader = Self(Arc::new(Store {
            workload_name,
            worker_name,
            failures: Mutex::default(),
        }));
        reader.event(
            DiagnosticEvent::RunCreated,
            None,
            None,
            "Change feed processor run created.",
        );
        reader
    }

    /// Copies all required phase records without reading live processor resources.
    ///
    /// # Errors
    ///
    /// Returns an error if diagnostic state cannot be copied consistently.
    /// Never substitutes a successful empty or partial snapshot for a read failure.
    pub fn snapshot(&self) -> Result<ChangeFeedProcessorDiagnosticsSnapshot> {
        let failures = self
            .0
            .failures
            .lock()
            .map_err(|_| copy_error("processor diagnostic state is unavailable"))?;
        Ok(ChangeFeedProcessorDiagnosticsSnapshot {
            workload_name: self.0.workload_name.clone(),
            worker_name: self.0.worker_name.clone(),
            failures: failures.values().cloned().collect(),
        })
    }

    /// Copies driver-owned slots for a host that owns its adapter failures.
    ///
    /// # Errors
    ///
    /// Returns the same required-store errors as [`snapshot()`](Self::snapshot).
    #[doc(hidden)]
    pub fn driver_snapshot(&self) -> Result<ChangeFeedProcessorDiagnosticsSnapshot> {
        let mut snapshot = self.snapshot()?;
        snapshot.failures.retain(|failure| {
            !matches!(
                failure.phase,
                ChangeFeedProcessorPhase::Deserialization
                    | ChangeFeedProcessorPhase::ApplicationCallback
            )
        });
        Ok(snapshot)
    }

    /// Records an SDK or host-adapter phase without retaining the supplied error.
    ///
    /// This integration boundary accepts only deserialization and application
    /// callback phases. Error text and sources are excluded; numeric status and
    /// phase-specific consequences form the sanitized message.
    ///
    /// # Errors
    ///
    /// Returns an error for a driver-owned phase or unavailable diagnostic state.
    #[doc(hidden)]
    pub fn record_adapter_failure(
        &self,
        phase: ChangeFeedProcessorPhase,
        lease: &str,
        error: &CosmosError,
    ) -> Result<()> {
        let consequence = match phase {
            ChangeFeedProcessorPhase::Deserialization => "Typed decoding failed. The batch was abandoned without acknowledgment.",
            ChangeFeedProcessorPhase::ApplicationCallback => "The application handler failed or panicked. The batch was not acknowledged; application effects may replay.",
            _ => return Err(copy_error("adapter cannot record a driver-owned phase")),
        };
        self.failure(phase, Some(lease), error, consequence, false)
    }

    /// Runs an adapter-owned phase with occurrence-time start and completion logs.
    ///
    /// # Errors
    ///
    /// Returns the original phase error or an invalid adapter-phase error.
    /// Diagnostic recording failure does not replace the operation's outcome.
    #[doc(hidden)]
    pub async fn observe_adapter<T>(
        &self,
        phase: ChangeFeedProcessorPhase,
        lease: &str,
        operation: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let consequence = match phase {
            ChangeFeedProcessorPhase::Deserialization => "Typed decoding failed. The batch was abandoned without acknowledgment.",
            ChangeFeedProcessorPhase::ApplicationCallback => "The application handler failed or panicked. The batch was not acknowledged; application effects may replay.",
            _ => return Err(copy_error("adapter cannot record a driver-owned phase")),
        };
        let mut observation = Phase::new(Some(self.clone()), phase, Some(lease.to_owned()));
        let result = operation.await;
        observation.finish(&result, consequence, false);
        result
    }

    pub(crate) fn failure(
        &self,
        phase: ChangeFeedProcessorPhase,
        lease: Option<&str>,
        error: &CosmosError,
        consequence: &str,
        terminal: bool,
    ) -> Result<()> {
        if RunCancellation::is_canceled(error) {
            return Ok(());
        }
        // Never format arbitrary provider/application errors: their text can contain
        // item data, credentials, or raw tokens. Status and retry delay are safe.
        let status = error.status();
        let retry = error.response().and_then(|r| r.headers().retry_after_ms);
        let message = format!(
            "{consequence} HTTP status {}; substatus {:?}; retry delay {:?} ms.",
            u16::from(status.status_code()),
            status.sub_status().map(u16::from),
            retry
        );
        let record = ChangeFeedProcessorFailure {
            lease_token: lease.map(str::to_owned),
            phase,
            observed_at: OffsetDateTime::now_utc(),
            message,
        };
        {
            self.0
                .failures
                .lock()
                .map_err(|_| copy_error("processor diagnostic state is unavailable"))?
                .insert(phase, record.clone());
        }
        {
            if terminal {
                tracing::error!(name: "cfp.failure", workload_name=%self.0.workload_name, worker_name=%self.0.worker_name,
                    lease_token=lease, phase=phase.name(), observed_at=%record.observed_at, "{}", record.message);
            } else {
                tracing::warn!(name: "cfp.failure", workload_name=%self.0.workload_name, worker_name=%self.0.worker_name,
                    lease_token=lease, phase=phase.name(), observed_at=%record.observed_at, "{}", record.message);
            }
        }
        Ok(())
    }

    pub(crate) fn event(
        &self,
        event: DiagnosticEvent,
        phase: Option<ChangeFeedProcessorPhase>,
        lease: Option<&str>,
        message: &str,
    ) {
        // Event names are static call sites so subscribers can filter metadata.
        let phase = phase.map(ChangeFeedProcessorPhase::name);
        macro_rules! emit_info {
            ($name:literal) => {
                tracing::info!(
                    name: $name,
                    workload_name = %self.0.workload_name,
                    worker_name = %self.0.worker_name,
                    lease_token = lease,
                    phase,
                    "{message}"
                )
            };
        }
        macro_rules! emit_trace {
            ($name:literal) => {
                tracing::trace!(
                    name: $name,
                    workload_name = %self.0.workload_name,
                    worker_name = %self.0.worker_name,
                    lease_token = lease,
                    phase,
                    "{message}"
                )
            };
        }
        match event {
            DiagnosticEvent::RunCreated => emit_info!("cfp.run_created"),
            DiagnosticEvent::StartPositionSelected => emit_info!("cfp.start_position_selected"),
            DiagnosticEvent::OwnershipChanged => emit_info!("cfp.ownership_changed"),
            DiagnosticEvent::TopologyDecision => emit_info!("cfp.topology_decision"),
            DiagnosticEvent::StopRequested => emit_info!("cfp.stop_requested"),
            DiagnosticEvent::RunStopped => emit_info!("cfp.run_stopped"),
            DiagnosticEvent::PhaseStarted => emit_trace!("cfp.phase_started"),
            DiagnosticEvent::PhaseCompleted => emit_trace!("cfp.phase_completed"),
            DiagnosticEvent::ProgressAcknowledged => emit_trace!("cfp.progress_acknowledged"),
            DiagnosticEvent::CheckpointDecided => emit_trace!("cfp.checkpoint_decided"),
            DiagnosticEvent::RetryScheduled => tracing::debug!(
                name: "cfp.retry_scheduled",
                workload_name = %self.0.workload_name,
                worker_name = %self.0.worker_name,
                lease_token = lease,
                phase,
                "{message}"
            ),
        }
    }

    /// Reports processor-owned shutdown completion, preserving originating failures.
    #[doc(hidden)]
    pub fn report_stopped(&self, result: &Result<()>) {
        if let Err(error) = result {
            if self.failure(ChangeFeedProcessorPhase::Shutdown,None,error,
                "Shutdown observed an originating phase or cleanup failure; consult its retained failure for confirmed versus unknown outcomes. Successful shutdown is not established.",true).is_err() {
                tracing::error!(
                    workload_name = %self.0.workload_name,
                    worker_name = %self.0.worker_name,
                    lease_token = Option::<&str>::None,
                    phase = ChangeFeedProcessorPhase::Shutdown.name(),
                    "processor shutdown diagnostics could not be recorded"
                );
            }
        }
        self.event(
            DiagnosticEvent::PhaseCompleted,
            Some(ChangeFeedProcessorPhase::Shutdown),
            None,
            if result.is_ok() {
                "Shutdown completed successfully."
            } else {
                "Shutdown completed with an originating phase or cleanup failure."
            },
        );
        if result.is_ok() {
            self.event(
                DiagnosticEvent::RunStopped,
                Some(ChangeFeedProcessorPhase::Shutdown),
                None,
                "Shutdown succeeded; required persistence and cleanup were confirmed.",
            );
        } else {
            tracing::error!(
                name: "cfp.run_stopped",
                workload_name = %self.0.workload_name,
                worker_name = %self.0.worker_name,
                lease_token = Option::<&str>::None,
                phase = ChangeFeedProcessorPhase::Shutdown.name(),
                "Shutdown failed; consult the originating phase failure for persistence and cleanup outcomes."
            );
        }
    }

    #[cfg(test)]
    pub(super) async fn scope<T>(&self, future: impl Future<Output = T>) -> T {
        let inherited = ASSOCIATION
            .with(|current| current.borrow().clone())
            .filter(|context| Arc::ptr_eq(&context.reader.0, &self.0));
        let context = inherited.unwrap_or_else(|| Association {
            reader: self.clone(),
            phase: None,
            lease: None,
        });
        scoped(context, future).await
    }
}

#[derive(Clone)]
struct Association {
    reader: ChangeFeedProcessorDiagnostics,
    phase: Option<ChangeFeedProcessorPhase>,
    lease: Option<String>,
}

async fn scoped<T>(association: Association, future: impl Future<Output = T>) -> T {
    let mut future = std::pin::pin!(future);
    futures::future::poll_fn(|cx| {
        ASSOCIATION.with(|current| {
            let previous = current.replace(Some(association.clone()));
            let _restore = Restore(previous);
            future.as_mut().poll(cx)
        })
    })
    .await
}
thread_local! {
    static ASSOCIATION: RefCell<Option<Association>> = const { RefCell::new(None) };
}
struct Restore(Option<Association>);
impl Drop for Restore {
    fn drop(&mut self) {
        ASSOCIATION.with(|current| {
            current.replace(self.0.take());
        });
    }
}
pub(crate) fn current() -> Option<ChangeFeedProcessorDiagnostics> {
    ASSOCIATION.with(|current| {
        current
            .borrow()
            .as_ref()
            .map(|context| context.reader.clone())
    })
}

pub(crate) fn retry_scheduled(delay: std::time::Duration) {
    if let Some(context) = ASSOCIATION.with(|current| current.borrow().clone()) {
        context.reader.event(
            DiagnosticEvent::RetryScheduled,
            context.phase,
            context.lease.as_deref(),
            &format!(
                "The failed operation will be retried in {} ms within its remaining budget.",
                delay.as_millis()
            ),
        );
    }
}

pub(crate) struct Phase {
    reader: Option<ChangeFeedProcessorDiagnostics>,
    phase: ChangeFeedProcessorPhase,
    lease: Option<String>,
    finished: bool,
}
impl Phase {
    pub(crate) async fn scope<T>(&self, future: impl Future<Output = T>) -> T {
        match &self.reader {
            Some(reader) => {
                scoped(
                    Association {
                        reader: reader.clone(),
                        phase: Some(self.phase),
                        lease: self.lease.clone(),
                    },
                    future,
                )
                .await
            }
            None => future.await,
        }
    }
    pub(crate) fn new(
        reader: Option<ChangeFeedProcessorDiagnostics>,
        phase: ChangeFeedProcessorPhase,
        lease: Option<String>,
    ) -> Self {
        if let Some(reader) = &reader {
            reader.event(
                DiagnosticEvent::PhaseStarted,
                Some(phase),
                lease.as_deref(),
                "Phase started.",
            );
        }
        Self {
            reader,
            phase,
            lease,
            finished: false,
        }
    }
    pub(crate) fn finish<T>(&mut self, result: &Result<T>, consequence: &str, terminal: bool) {
        if let Some(reader) = &self.reader {
            if let Err(error) = result {
                if reader
                    .failure(
                        self.phase,
                        self.lease.as_deref(),
                        error,
                        consequence,
                        terminal,
                    )
                    .is_err()
                {
                    tracing::error!(
                        workload_name = %reader.0.workload_name,
                        worker_name = %reader.0.worker_name,
                        lease_token = self.lease.as_deref(),
                        phase = self.phase.name(),
                        "processor diagnostic failure could not be recorded"
                    );
                }
            }
        }
        self.complete(result);
    }

    pub(crate) fn complete<T>(&mut self, result: &Result<T>) {
        self.finished = true;
        if let Some(reader) = &self.reader {
            reader.event(
                DiagnosticEvent::PhaseCompleted,
                Some(self.phase),
                self.lease.as_deref(),
                if result.is_ok() {
                    "Phase completed successfully."
                } else if result.as_ref().is_err_and(RunCancellation::is_canceled) {
                    "Phase canceled."
                } else {
                    "Phase completed with an error."
                },
            );
        }
    }
}
impl Drop for Phase {
    fn drop(&mut self) {
        if !self.finished {
            if let Some(reader) = &self.reader {
                reader.event(
                    DiagnosticEvent::PhaseCompleted,
                    Some(self.phase),
                    self.lease.as_deref(),
                    "Phase canceled before an outcome was observed.",
                );
            }
        }
    }
}
