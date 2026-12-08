// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Eager and Deferred checkpoint persistence over confirmed lease acquisitions.

use std::{
    future::Future,
    sync::Arc,
    time::{Duration, Instant},
};

use azure_core::http::StatusCode;
use futures::{
    channel::oneshot,
    future::{select, AbortHandle, Abortable, BoxFuture, Either, Shared},
};
use time::OffsetDateTime;

use crate::{
    change_feed::{
        processor::{
            cancellation::RunCancellation,
            diagnostics::{ChangeFeedProcessorPhase as DiagnosticPhase, DiagnosticEvent, Phase},
            errors::with_status as failure,
            lease_store::LeaseDocument,
            ownership::{
                applied, bounded, spawn_shared_task, MutationGuard, OwnedLease, OwnedLeaseState,
                EXPIRATION,
            },
        },
        LeaseStoreMutation, LeaseStoreRetryDisposition, LeaseStoreWriteOutcome,
        LEASE_OPERATION_TIMEOUT,
    },
    models::FeedRange,
    CosmosError, Result,
};

enum CheckpointObservation {
    NotIssued,
    NotApplied,
    Unconfirmed,
    Confirmed,
}

/// Atomically cloned `(continuation, processed_at, sequence)` tuple representing the latest
/// acknowledged progress, so Deferred background writes can mark only their cloned sequence
/// durable even if newer batches advance in-memory progress mid-flight.
#[derive(Clone)]
struct AcknowledgedProgress {
    continuation: Option<String>,
    processed_at: Option<OffsetDateTime>,
    sequence: u64,
}

/// Per-lease synchronous checkpoint bookkeeping and Deferred persistence state.
pub(super) struct CheckpointState {
    pub(super) interval: Option<Duration>,
    pub(super) expires: OffsetDateTime,
    pub(super) draining: bool,
    pub(super) feed_range: FeedRange,
    pub(super) in_flight_task: Option<Shared<BoxFuture<'static, Result<()>>>>,
    acknowledged_progress: AcknowledgedProgress,
    durable_sequence: u64,
    running: bool,
    error: Option<CosmosError>,
}

impl CheckpointState {
    /// Initializes checkpoint state from a confirmed lease acquisition.
    pub(super) fn new(lease: &LeaseDocument) -> Self {
        Self {
            interval: None,
            expires: lease.last_heartbeat_at.expect("confirmed heartbeat") + EXPIRATION,
            draining: false,
            feed_range: lease.feed_range.clone(),
            in_flight_task: None,
            acknowledged_progress: AcknowledgedProgress {
                continuation: lease.continuation_token.clone(),
                processed_at: lease.processed_at,
                sequence: 0,
            },
            durable_sequence: 0,
            running: false,
            error: None,
        }
    }

    /// Updates in-memory progress after a confirmed Eager checkpoint write.
    fn confirm_eager(&mut self, lease: &LeaseDocument) {
        self.acknowledged_progress.continuation = lease.continuation_token.clone();
        self.acknowledged_progress.processed_at = lease.processed_at;
    }
}

/// Persists or acknowledges processed progress according to the lease's checkpoint policy.
pub(super) async fn checkpoint(
    owned_lease: &Arc<OwnedLease>,
    continuation: &str,
    processed_at: Option<OffsetDateTime>,
) -> Result<()> {
    if owned_lease.is_deferred() {
        return owned_lease.acknowledge_deferred(continuation, processed_at);
    }
    owned_lease.cancellation.check()?;
    let control = Arc::new(std::sync::Mutex::new(AcknowledgmentState {
        issued: false,
        abandoned: false,
    }));
    let (abort, registration) = AbortHandle::new_pair();
    let mut wait = AcknowledgmentWait {
        owned_lease: owned_lease.clone(),
        control: control.clone(),
        abort,
        completed: false,
    };
    let continuation = continuation.to_owned();
    let owned = owned_lease.clone();
    let completion = spawn_shared_task("checkpoint", async move {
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
            if !owned.has_authority() {
                *owned
                    .termination
                    .lock()
                    .expect("acquisition termination mutex") = Some(error.clone());
            }
        }
        result
    });
    owned_lease
        .checkpoint_state
        .lock()
        .expect("checkpoint_state mutex")
        .in_flight_task = Some(completion.clone());
    let result = completion.await;
    wait.completed = true;
    owned_lease
        .checkpoint_state
        .lock()
        .expect("checkpoint_state mutex")
        .in_flight_task = None;
    result
}

struct AcknowledgmentState {
    issued: bool,
    abandoned: bool,
}

struct AcknowledgmentWait {
    owned_lease: Arc<OwnedLease>,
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
            self.owned_lease.end_ownership();
        } else {
            self.abort.abort();
        }
    }
}

/// Runs one Eager checkpoint write under the owned lease's state lock and 30s budget.
async fn checkpoint_inner(
    owned_lease: &OwnedLease,
    continuation: &str,
    processed_at: Option<OffsetDateTime>,
    control: &std::sync::Mutex<AcknowledgmentState>,
) -> Result<()> {
    let mut diagnostic = Phase::new(
        owned_lease.cancellation.diagnostics(),
        DiagnosticPhase::Checkpoint,
        Some(owned_lease.lease_id()),
    );
    let mut observation = CheckpointObservation::NotIssued;
    let result = diagnostic
        .scope(async {
            let deadline = owned_lease.clock.now() + LEASE_OPERATION_TIMEOUT;
            let mut state = owned_lease
                .cancellation
                .wait(bounded(&owned_lease.clock, deadline, async {
                    Ok(owned_lease.state.lock().await)
                }))
                .await?;
            if !owned_lease.can_poll() {
                return Err(failure(
                    StatusCode::Conflict,
                    "checkpoint acquisition is no longer active",
                ));
            }
            let deadline = deadline.min(owned_lease.deadline(&state, LEASE_OPERATION_TIMEOUT)?);
            let continuation_changed =
                state.lease.continuation_token.as_deref() != Some(continuation);
            if processed_at.is_none() && !continuation_changed {
                owned_lease.diagnostic_event(
                    DiagnosticEvent::CheckpointDecided,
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
                lease.processed_at = Some(owned_lease.clock.utc_now());
            }
            let payload = serde_json::to_vec(&lease)?;
            write_checkpoint(
                owned_lease,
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
    owned_lease.complete_checkpoint_diagnostics(&mut diagnostic, &result, &observation);
    result
}

struct CheckpointWrite<'a> {
    control: Option<&'a std::sync::Mutex<AcknowledgmentState>>,
    observation: &'a mut CheckpointObservation,
}

/// Conditionally replaces the lease document with updated progress, retrying only known-not-applied errors.
async fn write_checkpoint(
    owned_lease: &OwnedLease,
    state: &mut OwnedLeaseState,
    lease: LeaseDocument,
    payload: Vec<u8>,
    deadline: Instant,
    tracking: CheckpointWrite<'_>,
) -> Result<()> {
    let CheckpointWrite {
        control,
        observation,
    } = tracking;
    let deferred = control.is_none();
    let mut guard = MutationGuard::confirmed(owned_lease);
    let expires = state.lease.last_heartbeat_at.expect("confirmed heartbeat") + EXPIRATION;
    let mut issued = false;
    for attempt in 0_u32..6 {
        let draining = deferred && (issued || owned_lease.cancellation.is_requested());
        if !draining {
            owned_lease.cancellation.check()?;
        }
        if owned_lease.clock.utc_now() > expires {
            guard.confirmed = false;
            return Err(failure(
                StatusCode::Conflict,
                "checkpoint ownership expired",
            ));
        }
        if owned_lease.clock.now() >= deadline {
            return Err(failure(
                StatusCode::RequestTimeout,
                "checkpoint operation budget expired",
            ));
        }
        let operation = async {
            let mut operation = Box::pin(owned_lease.lease_store.replace(
                &owned_lease.workload_identity,
                &lease.id,
                &state.optimistic_concurrency_token,
                payload.clone(),
            ));
            let mut invoked = false;
            futures::future::poll_fn(|context| {
                if invoked {
                    return operation.as_mut().poll(context);
                }
                {
                    let mut admission = control
                        .map(|control| control.lock().expect("acknowledgment admission mutex"));
                    if let Some(admission) = admission.as_mut() {
                        if admission.abandoned {
                            return std::task::Poll::Ready(Err(RunCancellation::error()));
                        }
                        admission.issued = true;
                    }
                }
                invoked = true;
                issued = true;
                *observation = CheckpointObservation::Unconfirmed;
                guard.confirmed = false;
                operation.as_mut().poll(context)
            })
            .await
        };
        let result = if draining {
            bounded(&owned_lease.clock, deadline, operation).await
        } else {
            bounded(
                &owned_lease.clock,
                deadline,
                owned_lease.cancellation.issued(operation),
            )
            .await
        };
        let draining = deferred && (issued || owned_lease.cancellation.is_requested());
        match result {
            Ok(outcome) => {
                *observation = if matches!(&outcome, LeaseStoreMutation::Applied(_)) {
                    CheckpointObservation::Confirmed
                } else {
                    CheckpointObservation::NotApplied
                };
                let mut admission =
                    control.map(|control| control.lock().expect("acknowledgment admission mutex"));
                let optimistic_concurrency_token = applied(outcome)?;
                if !owned_lease.has_authority() || owned_lease.clock.utc_now() > expires {
                    return Err(failure(
                        StatusCode::Conflict,
                        "late checkpoint cannot revive ended acquisition",
                    ));
                }
                state.lease = lease;
                state.optimistic_concurrency_token = optimistic_concurrency_token;
                let mut checkpoint_state = owned_lease
                    .checkpoint_state
                    .lock()
                    .expect("checkpoint_state mutex");
                if checkpoint_state.interval.is_none() {
                    checkpoint_state.confirm_eager(&state.lease);
                }
                drop(checkpoint_state);
                guard.confirmed = true;
                owned_lease.diagnostic_event(
                    DiagnosticEvent::PhaseCompleted,
                    DiagnosticPhase::Checkpoint,
                    "Checkpoint persistence confirmed for the selected safe snapshot.",
                );
                if let Some(admission) = admission.as_mut() {
                    admission.issued = false;
                }
                return Ok(());
            }
            Err(error) => {
                if owned_lease.clock.now() >= deadline {
                    return Err(error);
                }
                let classification = owned_lease.lease_store.classify_error(&error);
                if classification.write_outcome == LeaseStoreWriteOutcome::Unknown {
                    return Err(error);
                }
                *observation = CheckpointObservation::NotApplied;
                // Cancellation during a known-not-applied retry wait is safe abandonment.
                guard.confirmed = true;
                if let Some(control) = control {
                    control
                        .lock()
                        .expect("acknowledgment admission mutex")
                        .issued = false;
                }
                if !draining && owned_lease.cancellation.is_requested() {
                    return Err(error);
                }
                if attempt == 5
                    || classification.retry_disposition == LeaseStoreRetryDisposition::NonRetriable
                {
                    return Err(error);
                }
                owned_lease.diagnostic_event(
                    DiagnosticEvent::RetryScheduled,
                    DiagnosticPhase::Checkpoint,
                    &format!(
                        "Confirmed-not-applied checkpoint will be retried in {} ms.",
                        100_u64 << attempt
                    ),
                );
                let wait = bounded(&owned_lease.clock, deadline, async {
                    owned_lease
                        .clock
                        .sleep(Duration::from_millis(100 << attempt))
                        .await;
                    Ok(())
                });
                let wait = if draining {
                    wait.await
                } else {
                    owned_lease.cancellation.wait(wait).await
                };
                if owned_lease.clock.utc_now() > expires {
                    guard.confirmed = false;
                }
                if let Err(wait_error) = wait {
                    if RunCancellation::is_canceled(&wait_error) {
                        return Err(wait_error);
                    }
                    // Deadline elapsed during backoff sleep (no retry was issued): return the
                    // last confirmed NotApplied error rather than an uncertain-write timeout.
                    return Err(error);
                }
            }
        }
    }
    unreachable!("bounded checkpoint attempts")
}

impl OwnedLease {
    fn complete_checkpoint_diagnostics(
        &self,
        diagnostic: &mut Phase,
        result: &Result<()>,
        observation: &CheckpointObservation,
    ) {
        let unknown = matches!(observation, CheckpointObservation::Unconfirmed);
        diagnostic.finish(
            result,
            if unknown {
                "Checkpoint failed. Whether the write was saved is unknown. This worker stopped processing the lease; release through uncertain authority is suppressed."
            } else if !self.has_authority() {
                "Checkpoint failed because confirmed ownership ended or the condition no longer matched. This worker stopped processing the lease; no stale release is permitted."
            } else if self.is_deferred() {
                "Checkpoint was not applied. The bounded persistence attempt failed; this worker stopped processing the lease. Shutdown reports the failure and attempts safe cleanup."
            } else {
                "Checkpoint was not applied. The bounded attempt ended without advancing durable progress; saved progress remains replayable."
            },
            false,
        );
        if result.is_err() && !self.has_authority() {
            self.diagnostic_event(
                DiagnosticEvent::OwnershipChanged,
                DiagnosticPhase::Checkpoint,
                "Lease processing ended; no guessed-version release is permitted.",
            );
        }
    }

    /// Enables Deferred checkpointing with the configured UTC persistence interval.
    pub(crate) fn set_deferred(&self, interval: Duration) {
        self.checkpoint_state
            .lock()
            .expect("checkpoint_state mutex")
            .interval = Some(interval);
    }

    /// Returns whether this acquisition uses the Deferred checkpoint policy.
    pub(crate) fn is_deferred(&self) -> bool {
        self.checkpoint_state
            .lock()
            .expect("checkpoint_state mutex")
            .interval
            .is_some()
    }

    /// Returns the lease's feed range and latest acknowledged continuation if still active.
    pub(crate) fn read_progress(&self) -> Result<(FeedRange, Option<String>)> {
        let checkpoint_state = self
            .checkpoint_state
            .lock()
            .expect("checkpoint_state mutex");
        self.check_checkpoint_state(&checkpoint_state)?;
        Ok((
            checkpoint_state.feed_range.clone(),
            checkpoint_state.acknowledged_progress.continuation.clone(),
        ))
    }

    fn check_checkpoint_state(&self, checkpoint_state: &CheckpointState) -> Result<()> {
        if self.clock.utc_now() > checkpoint_state.expires {
            self.end_ownership();
        }
        if !self.can_poll() {
            return Err(failure(
                StatusCode::Conflict,
                "processing acquisition has ended or expired",
            ));
        }
        if let Some(error) = &checkpoint_state.error {
            return Err(error.clone());
        }
        Ok(())
    }

    /// Records acknowledged progress in memory and spawns a background Deferred write if idle.
    fn acknowledge_deferred(
        self: &Arc<Self>,
        continuation: &str,
        processed_at: Option<OffsetDateTime>,
    ) -> Result<()> {
        self.cancellation.admit(|| {
            let mut checkpoint_state = self
                .checkpoint_state
                .lock()
                .expect("checkpoint_state mutex");
            self.check_checkpoint_state(&checkpoint_state)?;
            let continuation_changed = checkpoint_state
                .acknowledged_progress
                .continuation
                .as_deref()
                != Some(continuation);
            let processed_at = if let Some(at) = processed_at {
                Some(at)
            } else if continuation_changed {
                Some(self.clock.utc_now())
            } else {
                checkpoint_state.acknowledged_progress.processed_at
            };
            if continuation_changed
                || checkpoint_state.acknowledged_progress.processed_at != processed_at
            {
                checkpoint_state.acknowledged_progress = AcknowledgedProgress {
                    continuation: Some(continuation.to_owned()),
                    processed_at,
                    sequence: checkpoint_state
                        .acknowledged_progress
                        .sequence
                        .checked_add(1)
                        .ok_or_else(|| {
                            failure(
                                StatusCode::InternalServerError,
                                "safe progress sequence exhausted",
                            )
                        })?,
                };
            }
            if checkpoint_state.running
                || checkpoint_state.durable_sequence
                    == checkpoint_state.acknowledged_progress.sequence
            {
                return Ok(());
            }
            checkpoint_state.running = true;
            let owned = self.clone();
            checkpoint_state.in_flight_task =
                Some(spawn_shared_task("Deferred checkpoint", async move {
                    let result = owned.persist_deferred(false).await;
                    {
                        let mut checkpoint_state = owned
                            .checkpoint_state
                            .lock()
                            .expect("checkpoint_state mutex");
                        if let Err(error) = &result {
                            // Only latch terminal authority-ending errors; transient `NotApplied`
                            // failures with valid authority leave pending progress dirty so the
                            // next poll or shutdown flush retries persistence.
                            if !RunCancellation::is_canceled(error) && !owned.has_authority() {
                                checkpoint_state.error = Some(error.clone());
                            }
                        }
                        checkpoint_state.running = false;
                    }
                    result
                }));
            Ok(())
        })?
    }

    async fn persist_deferred(&self, draining: bool) -> Result<()> {
        let mut diagnostic = Phase::new(
            self.cancellation.diagnostics(),
            DiagnosticPhase::Checkpoint,
            Some(self.lease_id()),
        );
        let mut observation = CheckpointObservation::NotIssued;
        let result = diagnostic
            .scope(self.persist_deferred_inner(draining, &mut observation))
            .await;
        self.complete_checkpoint_diagnostics(&mut diagnostic, &result, &observation);
        result
    }

    async fn persist_deferred_inner(
        &self,
        draining: bool,
        observation: &mut CheckpointObservation,
    ) -> Result<()> {
        let deadline = self.clock.now() + LEASE_OPERATION_TIMEOUT;
        let lock = bounded(&self.clock, deadline, async { Ok(self.state.lock().await) });
        let mut state = if draining {
            lock.await?
        } else {
            self.cancellation.wait(lock).await?
        };
        if self.is_deleted() {
            return Ok(());
        }
        if !self.has_authority() {
            return Err(failure(
                StatusCode::Conflict,
                "checkpoint acquisition has ended",
            ));
        }
        // Once child creation starts for a split, children inherit persisted progress only.
        if self.is_splitting() {
            self.diagnostic_event(
                DiagnosticEvent::CheckpointDecided,
                DiagnosticPhase::Checkpoint,
                "Checkpoint skipped: split children inherit persisted progress only; unsaved parent acknowledgments may replay.",
            );
            return Ok(());
        }
        if !draining && self.is_suspended() {
            return Ok(());
        }
        let acknowledged_progress = {
            let checkpoint_state = self
                .checkpoint_state
                .lock()
                .expect("checkpoint_state mutex");
            if let Some(error) = &checkpoint_state.error {
                return Err(error.clone());
            }
            if checkpoint_state.durable_sequence == checkpoint_state.acknowledged_progress.sequence
            {
                drop(checkpoint_state);
                self.diagnostic_event(
                    DiagnosticEvent::CheckpointDecided,
                    DiagnosticPhase::Checkpoint,
                    "Checkpoint skipped because safe progress has not changed.",
                );
                return Ok(());
            }
            if !draining
                && state.lease.processed_at.is_some_and(|at| {
                    let elapsed = self.clock.utc_now() - at;
                    elapsed.is_negative()
                        || elapsed
                            < time::Duration::try_from(
                                checkpoint_state.interval.expect("Deferred policy"),
                            )
                            .expect("validated interval")
                })
            {
                // Emit after releasing acknowledgment bookkeeping.
                drop(checkpoint_state);
                self.diagnostic_event(
                    DiagnosticEvent::CheckpointDecided,
                    DiagnosticPhase::Checkpoint,
                    "Checkpoint persistence deferred because the UTC interval since persisted processing time has not elapsed.",
                );
                return Ok(());
            }
            checkpoint_state.acknowledged_progress.clone()
        };
        let deadline = deadline.min(self.deadline(&state, LEASE_OPERATION_TIMEOUT)?);
        self.diagnostic_event(
            DiagnosticEvent::CheckpointDecided,
            DiagnosticPhase::Checkpoint,
            if draining {
                "Checkpoint required for the frozen ordinary shutdown target, bypassing the interval."
            } else if state.lease.processed_at.is_none() {
                "Checkpoint required because persisted processing time is null."
            } else {
                "Checkpoint required because the interval since persisted processing time has elapsed."
            },
        );
        let mut lease = state.lease.clone();
        lease.continuation_token = acknowledged_progress.continuation;
        lease.processed_at = acknowledged_progress.processed_at;
        if lease.continuation_token != state.lease.continuation_token
            || lease.processed_at != state.lease.processed_at
        {
            let payload = serde_json::to_vec(&lease)?;
            write_checkpoint(
                self,
                &mut state,
                lease,
                payload,
                deadline,
                CheckpointWrite {
                    control: None,
                    observation,
                },
            )
            .await?;
        }
        self.checkpoint_state
            .lock()
            .expect("checkpoint_state mutex")
            .durable_sequence = acknowledged_progress.sequence;
        Ok(())
    }

    /// Flushes frozen Deferred progress while maintaining renewals, then releases the lease.
    pub(super) async fn finish_deferred(&self) -> Result<()> {
        self.checkpoint_state
            .lock()
            .expect("checkpoint_state mutex")
            .draining = true;
        let (send, receive) = oneshot::channel();
        let drain = async {
            let result = async {
                let in_flight_task = self
                    .checkpoint_state
                    .lock()
                    .expect("checkpoint_state mutex")
                    .in_flight_task
                    .clone();
                if let Some(task) = in_flight_task {
                    if let Err(error) = task.await {
                        if !RunCancellation::is_canceled(&error) && !self.has_authority() {
                            return Err(error);
                        }
                    }
                }
                self.persist_deferred(true).await
            }
            .await;
            self.checkpoint_state
                .lock()
                .expect("checkpoint_state mutex")
                .draining = false;
            let _ = send.send(());
            result
        };
        let (flushed, maintained) = futures::join!(drain, self.maintain_drain(receive));
        if self.is_deleted() {
            return flushed.and(maintained);
        }
        self.request_release();
        let released = if self.has_authority() {
            self.release_now().await
        } else {
            Err(failure(
                StatusCode::Conflict,
                "Deferred drain lost confirmed ownership",
            ))
        };
        self.checkpoint_state
            .lock()
            .expect("checkpoint_state mutex")
            .in_flight_task = None;
        flushed.and(maintained).and(released)
    }

    async fn maintain_drain(&self, mut done: oneshot::Receiver<()>) -> Result<()> {
        loop {
            let due = match select(Box::pin(self.state.lock()), &mut done).await {
                Either::Left((state, _)) => state.next_renewal,
                Either::Right(_) => return Ok(()),
            };
            let remaining = due.saturating_duration_since(self.clock.now());
            if !remaining.is_zero() {
                match select(Box::pin(self.clock.sleep(remaining)), &mut done).await {
                    Either::Right(_) => return Ok(()),
                    Either::Left(_) => {}
                }
            }
            match self.heartbeat_inner(true).await {
                Err(error) if RunCancellation::is_canceled(&error) => return Ok(()),
                result => result?,
            }
        }
    }
}
