// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

use super::{
    bounded, failure, write_checkpoint, Acquisition, Duration, LeaseDocument, OffsetDateTime,
    Result, RunCancellation, StatusCode, EXPIRATION, LEASE_OPERATION_TIMEOUT,
};
use crate::change_feed::diagnostics::{ChangeFeedProcessorPhase as DiagnosticPhase, Phase};

pub(super) enum CheckpointObservation {
    NotIssued,
    NotApplied,
    Unconfirmed,
    Confirmed,
}
use crate::{change_feed::bootstrap::lease_id, models::FeedRange};
use futures::{
    channel::oneshot,
    future::{select, Either},
    FutureExt,
};
use std::sync::{atomic::Ordering, Arc};

#[derive(Clone)]
struct Snapshot {
    continuation: Option<String>,
    processed_at: Option<OffsetDateTime>,
    sequence: u64,
}

pub(super) struct Progress {
    pub(super) interval: Option<Duration>,
    pub(super) expires: OffsetDateTime,
    pub(super) draining: bool,
    feed_range: FeedRange,
    acknowledged: Snapshot,
    durable_sequence: u64,
    running: bool,
    task: Option<u64>,
    error: Option<crate::CosmosError>,
}

impl Progress {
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

    pub(super) fn confirm_eager(&mut self, lease: &LeaseDocument) {
        self.acknowledged.continuation = lease.continuation_token.clone();
        self.acknowledged.processed_at = lease.processed_at;
    }
}

impl Acquisition {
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

    pub(super) fn complete_checkpoint_diagnostics(
        &self,
        diagnostic: &mut Phase,
        result: &Result<()>,
        observation: &CheckpointObservation,
    ) {
        let unknown = matches!(observation, CheckpointObservation::Unconfirmed);
        diagnostic.finish(result,if unknown {
            "Checkpoint failed. Whether the write was saved is unknown. This worker stopped processing the lease; release through uncertain authority is suppressed."
        } else if !self.active.load(Ordering::SeqCst) {
            "Checkpoint failed because confirmed ownership ended or the condition no longer matched. This worker stopped processing the lease; no stale release is permitted."
        } else if self.is_deferred() {
            "Checkpoint was not applied. The bounded persistence attempt failed; this worker stopped processing the lease. Shutdown reports the failure and attempts safe cleanup."
        } else {
            "Checkpoint was not applied. The bounded attempt ended without advancing durable progress; saved progress remains replayable."
        }, false);
        if result.is_err() && !self.active.load(Ordering::SeqCst) {
            self.diagnostic_event(
                "cfp.ownership_changed",
                DiagnosticPhase::Checkpoint,
                "Lease processing ended; no guessed-version release is permitted.",
            );
        }
    }
    pub(crate) fn set_deferred(&self, interval: Duration) {
        self.progress.lock().expect("safe progress mutex").interval = Some(interval);
    }

    pub(crate) fn is_deferred(&self) -> bool {
        self.progress
            .lock()
            .expect("safe progress mutex")
            .interval
            .is_some()
    }

    pub(crate) fn lease_id(&self) -> String {
        lease_id(
            &self
                .progress
                .lock()
                .expect("safe progress mutex")
                .feed_range,
        )
    }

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

    pub(super) fn acknowledge_deferred(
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
            self.diagnostic_event("cfp.checkpoint_decided",DiagnosticPhase::Checkpoint,"Checkpoint skipped: split children inherit persisted progress only; unsaved parent acknowledgments may replay.");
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
                self.diagnostic_event("cfp.checkpoint_decided",DiagnosticPhase::Checkpoint,"Checkpoint persistence deferred because the UTC interval since persisted processing time has not elapsed.");
                return Ok(());
            }
            progress.acknowledged.clone()
        };
        let deadline = deadline.min(self.deadline(&state, LEASE_OPERATION_TIMEOUT)?);
        self.diagnostic_event("cfp.checkpoint_decided",DiagnosticPhase::Checkpoint,
            if draining {"Checkpoint required for the frozen ordinary shutdown target, bypassing the interval."}
            else if state.lease.processed_at.is_none() {"Checkpoint required because persisted processing time is null."}
            else {"Checkpoint required because the interval since persisted processing time has elapsed."});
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
                super::CheckpointWrite {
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
