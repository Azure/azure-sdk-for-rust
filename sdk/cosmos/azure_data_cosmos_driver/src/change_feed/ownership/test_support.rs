// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/03-single-lease-ownership.md

//! Clock controls and access to the real ownership lifecycle for cross-crate tests.

use std::sync::Mutex;

use super::{
    Arc, ChangeFeedLeaseStore, ChangeFeedMode, Clock, Duration, Instant, LeaseOwnershipManager,
    OffsetDateTime, OwnedLease, Result, LEASE_OPERATION_TIMEOUT,
};
use futures::channel::oneshot;

/// UTC and monotonic controls; advancing either clock does not advance the other.
pub struct OwnershipTestClock {
    state: Mutex<State>,
}

struct State {
    utc: OffsetDateTime,
    instant: Instant,
    sleepers: Vec<(Instant, oneshot::Sender<()>)>,
    real_time: bool,
}

impl OwnershipTestClock {
    /// Creates a manually controlled clock.
    pub fn new(utc: OffsetDateTime) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                utc,
                instant: Instant::now(),
                sleepers: Vec::new(),
                real_time: false,
            }),
        })
    }

    /// Uses real UTC and monotonic time without replacing the scheduler.
    pub fn real_time() -> Arc<Self> {
        let clock = Self::new(OffsetDateTime::now_utc());
        clock.state.lock().unwrap().real_time = true;
        clock
    }

    /// Advances both manual clocks and wakes elapsed monotonic timers.
    pub fn advance(&self, duration: Duration) {
        self.adjust_utc(time::Duration::try_from(duration).unwrap());
        self.advance_monotonic(duration);
    }

    /// Adjusts UTC only, for expiration and scheduling tests.
    pub fn adjust_utc(&self, duration: time::Duration) {
        let mut state = self.state.lock().unwrap();
        assert!(!state.real_time);
        state.utc += duration;
    }

    /// Advances monotonic time only.
    pub fn advance_monotonic(&self, duration: Duration) {
        let mut state = self.state.lock().unwrap();
        assert!(!state.real_time);
        state.instant += duration;
        let now = state.instant;
        let sleepers = std::mem::take(&mut state.sleepers);
        for (deadline, sender) in sleepers {
            if deadline <= now {
                let _ = sender.send(());
            } else if !sender.is_canceled() {
                state.sleepers.push((deadline, sender));
            }
        }
    }

    /// Counts registered, live timers due after the specified monotonic interval.
    pub fn timers_due_in(&self, duration: Duration) -> usize {
        let state = self.state.lock().unwrap();
        state
            .sleepers
            .iter()
            .filter(|(deadline, sender)| {
                !sender.is_canceled() && *deadline == state.instant + duration
            })
            .count()
    }

    /// Starts the real per-acquisition scheduler against an initialized workload.
    pub async fn start(
        self: &Arc<Self>,
        lease_store: Arc<dyn ChangeFeedLeaseStore>,
        workload_identity: &str,
        worker: &str,
    ) -> Result<LeaseOwnershipManager> {
        self.start_with_mode(
            lease_store,
            workload_identity,
            worker,
            ChangeFeedMode::LatestVersion,
        )
        .await
    }

    /// Starts the real ownership manager for either feed mode using this controlled clock.
    pub async fn start_with_mode(
        self: &Arc<Self>,
        lease_store: Arc<dyn ChangeFeedLeaseStore>,
        workload_identity: &str,
        worker: &str,
        change_feed_mode: ChangeFeedMode,
    ) -> Result<LeaseOwnershipManager> {
        LeaseOwnershipManager::start(
            lease_store,
            self.clone(),
            workload_identity.into(),
            worker.into(),
            change_feed_mode,
            Arc::default(),
        )
        .await
    }

    /// Acquires one existing unowned lease through the real conditional lifecycle.
    pub async fn acquire(
        self: &Arc<Self>,
        lease_store: Arc<dyn ChangeFeedLeaseStore>,
        workload_identity: &str,
        worker: &str,
        id: &str,
    ) -> Result<TestOwnedLease> {
        Ok(TestOwnedLease {
            inner: OwnedLease::acquire(
                lease_store,
                self.clone(),
                workload_identity,
                worker,
                ChangeFeedMode::LatestVersion,
                id,
            )
            .await?,
        })
    }
}

#[async_trait::async_trait]
impl Clock for OwnershipTestClock {
    fn utc_now(&self) -> OffsetDateTime {
        let state = self.state.lock().unwrap();
        if state.real_time {
            OffsetDateTime::now_utc()
        } else {
            state.utc
        }
    }
    fn now(&self) -> Instant {
        let state = self.state.lock().unwrap();
        if state.real_time {
            Instant::now()
        } else {
            state.instant
        }
    }
    async fn sleep(&self, duration: Duration) {
        if self.state.lock().unwrap().real_time {
            azure_core::sleep(time::Duration::try_from(duration).unwrap()).await;
            return;
        }
        let (sender, receiver) = oneshot::channel();
        {
            let mut state = self.state.lock().unwrap();
            let deadline = state.instant + duration;
            state.sleepers.push((deadline, sender));
        }
        let _ = receiver.await;
    }
}

/// Test access to a real owned lease, without a replacement lifecycle.
pub struct TestOwnedLease {
    inner: Arc<OwnedLease>,
}
impl TestOwnedLease {
    /// Runs one serialized renewal.
    pub async fn heartbeat(&self) -> Result<()> {
        self.inner.heartbeat().await
    }
    /// Runs conditional release within its lease-operation cleanup budget.
    pub async fn release(&self) -> Result<()> {
        self.inner
            .release(self.inner.clock.now() + LEASE_OPERATION_TIMEOUT)
            .await
    }
    /// Returns locally confirmed heartbeat and optimistic concurrency token.
    pub async fn confirmed(&self) -> (OffsetDateTime, String) {
        let state = self.inner.state.lock().await;
        (
            state.lease.last_heartbeat_at.unwrap(),
            state.optimistic_concurrency_token.clone(),
        )
    }
    /// Checks local use and expiration without mutating persisted storage.
    pub async fn is_owned(&self) -> bool {
        if !self.inner.can_mutate() {
            return false;
        }
        let state = self.inner.state.lock().await;
        self.inner.has_authority() && self.inner.deadline(&state, LEASE_OPERATION_TIMEOUT).is_ok()
    }
    /// Returns remaining monotonic time to the next scheduled renewal.
    pub async fn renewal_due_in(&self) -> Duration {
        self.inner
            .state
            .lock()
            .await
            .next_renewal
            .saturating_duration_since(self.inner.clock.now())
    }
}

/// Requests one lease's release while other scheduled acquisitions keep running.
pub async fn release_lease(
    lease_ownership_manager: &LeaseOwnershipManager,
    id: &str,
) -> Result<()> {
    let lease_renewal_task = lease_ownership_manager
        .lease_renewal_tasks
        .lock()
        .expect("ownership lease_renewal_tasks mutex")
        .iter()
        .find(|task| task.id == id)
        .cloned()
        .ok_or_else(|| super::failure(super::StatusCode::NotFound, "owned lease not found"))?;
    lease_renewal_task.request_stop();
    lease_renewal_task.completion.clone().await
}

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
/// Waits for currently tracked checkpoints without scheduling or changing progress.
pub async fn settle_checkpoints(lease_ownership_manager: &LeaseOwnershipManager) -> Result<()> {
    for owned_lease in lease_ownership_manager.owned_leases() {
        let task = owned_lease
            .checkpoint_state
            .lock()
            .unwrap()
            .in_flight_task
            .clone();
        if let Some(task) = task {
            task.await?;
        }
    }
    Ok(())
}

/// Derives a child checkpoint with the same driver-owned scope validation used by handoff.
///
/// # Errors
///
/// Returns malformed, mode/source-mismatched, or incompatible range checkpoint errors.
pub fn child_continuation(
    saved: &str,
    source_rid: &str,
    full_fidelity: bool,
    parent: &crate::models::FeedRange,
    child: &crate::models::FeedRange,
) -> Result<String> {
    Ok(
        crate::models::ContinuationToken::from_string(saved.to_owned())
            .for_cfp_range(source_rid, full_fidelity, parent, child)?
            .as_str()
            .to_owned(),
    )
}
