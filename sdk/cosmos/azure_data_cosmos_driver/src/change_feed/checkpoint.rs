// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Eager and Deferred checkpoint persistence over confirmed lease acquisitions.

use std::{
    future::Future,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};

use azure_core::http::StatusCode;
use futures::{
    channel::oneshot,
    future::{select, AbortHandle, Abortable, Either},
    FutureExt,
};
use time::OffsetDateTime;

use crate::{
    change_feed::{
        bootstrap::LeaseDocument,
        cancellation::RunCancellation,
        diagnostics::{ChangeFeedProcessorPhase as DiagnosticPhase, Phase},
        ownership::{applied, bounded, failure, Acquisition, MutationGuard, State, EXPIRATION},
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

#[derive(Clone)]
struct Snapshot {
    continuation: Option<String>,
    processed_at: Option<OffsetDateTime>,
    sequence: u64,
}

/// Per-acquisition progress and Deferred checkpoint state.
pub(super) struct Progress {
    pub(super) interval: Option<Duration>,
    pub(super) expires: OffsetDateTime,
    pub(super) draining: bool,
    pub(super) feed_range: FeedRange,
    acknowledged: Snapshot,
    durable_sequence: u64,
    running: bool,
    task: Option<u64>,
    error: Option<CosmosError>,
}

impl Progress {
    /// Initializes progress state from a confirmed lease acquisition.
    pub(super) fn new(lease: &LeaseDocument) -> Self {
        Self {
            interval: None,
            expires: lease.last_heartbeat_at.expect("confirmed heartbeat") + EXPIRATION,
            draining: false,
            feed_range: lease.feed_range.clone(),
            acknowledged: Snapshot {
                continuation: lease.continuation_token.clone(),
                processed_at: lease.processed_at,
                sequence: 0,
            },
            durable_sequence: 0,
            running: false,
            task: None,
            error: None,
        }
    }

    /// Updates in-memory progress after a confirmed Eager checkpoint write.
    fn confirm_eager(&mut self, lease: &LeaseDocument) {
        self.acknowledged.continuation = lease.continuation_token.clone();
        self.acknowledged.processed_at = lease.processed_at;
    }
}

/// Persists or acknowledges processed progress according to the acquisition's checkpoint policy.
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
                format!("checkpoint task failed: {error}"),
            )
        })?;
        receive.await.map_err(|_| {
            failure(
                StatusCode::Conflict,
                "checkpoint task ended without an outcome",
            )
        })?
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

/// Runs one Eager checkpoint write under the acquisition's state lock and 30s budget.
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
    let mut observation = CheckpointObservation::NotIssued;
    let result = diagnostic
        .scope(async {
            let deadline = acquisition.clock.now() + LEASE_OPERATION_TIMEOUT;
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
            let deadline = deadline.min(acquisition.deadline(&state, LEASE_OPERATION_TIMEOUT)?);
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
    observation: &'a mut CheckpointObservation,
}

/// Conditionally replaces the lease document with updated progress, retrying only known-not-applied errors.
async fn write_checkpoint(
    acquisition: &Acquisition,
    state: &mut State,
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
                *observation = CheckpointObservation::Unconfirmed;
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
                    CheckpointObservation::Confirmed
                } else {
                    CheckpointObservation::NotApplied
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
                *observation = CheckpointObservation::NotApplied;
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
                    || classification.retry_disposition == LeaseStoreRetryDisposition::NonRetriable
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

impl Acquisition {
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
            } else if !self.active.load(Ordering::SeqCst) {
                "Checkpoint failed because confirmed ownership ended or the condition no longer matched. This worker stopped processing the lease; no stale release is permitted."
            } else if self.is_deferred() {
                "Checkpoint was not applied. The bounded persistence attempt failed; this worker stopped processing the lease. Shutdown reports the failure and attempts safe cleanup."
            } else {
                "Checkpoint was not applied. The bounded attempt ended without advancing durable progress; saved progress remains replayable."
            },
            false,
        );
        if result.is_err() && !self.active.load(Ordering::SeqCst) {
            self.diagnostic_event(
                "cfp.ownership_changed",
                DiagnosticPhase::Checkpoint,
                "Lease processing ended; no guessed-version release is permitted.",
            );
        }
    }

    /// Enables Deferred checkpointing with the configured UTC persistence interval.
    pub(crate) fn set_deferred(&self, interval: Duration) {
        self.progress.lock().expect("safe progress mutex").interval = Some(interval);
    }

    /// Returns whether this acquisition uses the Deferred checkpoint policy.
    pub(crate) fn is_deferred(&self) -> bool {
        self.progress
            .lock()
            .expect("safe progress mutex")
            .interval
            .is_some()
    }

    /// Returns the lease's feed range and latest acknowledged continuation if still active.
    pub(crate) fn read_progress(&self) -> Result<(FeedRange, Option<String>)> {
        let progress = self.progress.lock().expect("safe progress mutex");
        self.check_progress(&progress)?;
        Ok((
            progress.feed_range.clone(),
            progress.acknowledged.continuation.clone(),
        ))
    }

    fn check_progress(&self, progress: &Progress) -> Result<()> {
        if self.clock.utc_now() > progress.expires {
            self.active.store(false, Ordering::SeqCst);
        }
        if !self.active.load(Ordering::SeqCst)
            || self.releasing.load(Ordering::SeqCst)
            || self.suspended.load(Ordering::SeqCst)
        {
            return Err(failure(
                StatusCode::Conflict,
                "processing acquisition has ended or expired",
            ));
        }
        if let Some(error) = &progress.error {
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
            let mut progress = self.progress.lock().expect("safe progress mutex");
            self.check_progress(&progress)?;
            let continuation_changed =
                progress.acknowledged.continuation.as_deref() != Some(continuation);
            let processed_at = if let Some(at) = processed_at {
                Some(at)
            } else if continuation_changed {
                Some(self.clock.utc_now())
            } else {
                progress.acknowledged.processed_at
            };
            if continuation_changed || progress.acknowledged.processed_at != processed_at {
                progress.acknowledged =
                    Snapshot {
                        continuation: Some(continuation.to_owned()),
                        processed_at,
                        sequence: progress.acknowledged.sequence.checked_add(1).ok_or_else(
                            || {
                                failure(
                                    StatusCode::InternalServerError,
                                    "safe progress sequence exhausted",
                                )
                            },
                        )?,
                    };
            }
            if progress.running || progress.durable_sequence == progress.acknowledged.sequence {
                return Ok(());
            }
            progress.running = true;
            let id = self.next_checkpoint.fetch_add(1, Ordering::SeqCst);
            let mut tasks = self.checkpoints.lock().expect("checkpoint tasks mutex");
            if let Some(previous) = progress.task.replace(id) {
                tasks.remove(&previous);
            }
            let owned = self.clone();
            let (send, receive) = oneshot::channel();
            let task = azure_core::async_runtime::get_async_runtime().spawn(Box::pin(async move {
                let result = owned.persist_deferred(false).await;
                {
                    let mut progress = owned.progress.lock().expect("safe progress mutex");
                    if let Err(error) = &result {
                        if !RunCancellation::is_canceled(error) {
                            progress.error = Some(error.clone());
                        }
                    }
                    progress.running = false;
                }
                let _ = send.send(result);
            }));
            tasks.insert(
                id,
                async move {
                    task.await.map_err(|error| {
                        failure(
                            StatusCode::InternalServerError,
                            format!("Deferred checkpoint task failed: {error}"),
                        )
                    })?;
                    receive.await.map_err(|_| {
                        failure(
                            StatusCode::InternalServerError,
                            "Deferred checkpoint outcome unavailable",
                        )
                    })?
                }
                .boxed()
                .shared(),
            );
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
        let lock = bounded(self.clock.as_ref(), deadline, async {
            Ok(self.state.lock().await)
        });
        let mut state = if draining {
            lock.await?
        } else {
            self.cancellation.wait(lock).await?
        };
        if self.retired.load(Ordering::SeqCst) {
            return Ok(());
        }
        if !self.active.load(Ordering::SeqCst) {
            return Err(failure(
                StatusCode::Conflict,
                "checkpoint acquisition has ended",
            ));
        }
        // Once child creation starts for a split, children inherit persisted progress only.
        if self.splitting.load(Ordering::SeqCst) {
            self.diagnostic_event(
                "cfp.checkpoint_decided",
                DiagnosticPhase::Checkpoint,
                "Checkpoint skipped: split children inherit persisted progress only; unsaved parent acknowledgments may replay.",
            );
            return Ok(());
        }
        if !draining && self.suspended.load(Ordering::SeqCst) {
            return Ok(());
        }
        let snapshot = {
            let progress = self.progress.lock().expect("safe progress mutex");
            if let Some(error) = &progress.error {
                return Err(error.clone());
            }
            if progress.durable_sequence == progress.acknowledged.sequence {
                drop(progress);
                self.diagnostic_event(
                    "cfp.checkpoint_decided",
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
                            < time::Duration::try_from(progress.interval.expect("Deferred policy"))
                                .expect("validated interval")
                })
            {
                // Emit after releasing acknowledgment bookkeeping.
                drop(progress);
                self.diagnostic_event(
                    "cfp.checkpoint_decided",
                    DiagnosticPhase::Checkpoint,
                    "Checkpoint persistence deferred because the UTC interval since persisted processing time has not elapsed.",
                );
                return Ok(());
            }
            progress.acknowledged.clone()
        };
        let deadline = deadline.min(self.deadline(&state, LEASE_OPERATION_TIMEOUT)?);
        self.diagnostic_event(
            "cfp.checkpoint_decided",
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
        lease.continuation_token = snapshot.continuation;
        lease.processed_at = snapshot.processed_at;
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
        self.progress
            .lock()
            .expect("safe progress mutex")
            .durable_sequence = snapshot.sequence;
        Ok(())
    }

    /// Flushes frozen Deferred progress while maintaining renewals, then releases the lease.
    pub(super) async fn finish_deferred(&self) -> Result<()> {
        self.progress.lock().expect("safe progress mutex").draining = true;
        let (send, receive) = oneshot::channel();
        let drain = async {
            let result = async {
                let tasks: Vec<_> = self
                    .checkpoints
                    .lock()
                    .expect("checkpoint tasks mutex")
                    .values()
                    .cloned()
                    .collect();
                for task in tasks {
                    if let Err(error) = task.await {
                        if !RunCancellation::is_canceled(&error) {
                            return Err(error);
                        }
                    }
                }
                self.persist_deferred(true).await
            }
            .await;
            self.progress.lock().expect("safe progress mutex").draining = false;
            let _ = send.send(());
            result
        };
        let (flushed, maintained) = futures::join!(drain, self.maintain_drain(receive));
        if self.retired.load(Ordering::SeqCst) {
            return flushed.and(maintained);
        }
        self.request_release();
        let released = if self.active.load(Ordering::SeqCst) {
            self.release_now().await
        } else {
            Err(failure(
                StatusCode::Conflict,
                "Deferred drain lost confirmed ownership",
            ))
        };
        self.checkpoints
            .lock()
            .expect("checkpoint tasks mutex")
            .clear();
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
