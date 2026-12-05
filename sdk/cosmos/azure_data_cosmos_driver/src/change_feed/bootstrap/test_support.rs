// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md

//! Internal cross-crate test controls; not a processor or storage emulator.

use std::{num::NonZeroUsize, sync::Mutex};

use futures::channel::oneshot;

use super::{
    invalid, validate_options, workload_identity, BootstrapOptions, Bootstrapper,
    ChangeFeedLeaseStore, Clock, Duration, Environment, Instant, OffsetDateTime, PartitionKeyRange,
    Result,
};

/// Shared manual UTC/monotonic clock and scripted topology discovery.
pub struct BootstrapTestContext {
    workload_identity: String,
    state: Mutex<State>,
}

struct State {
    utc: OffsetDateTime,
    instant: Instant,
    ranges: Vec<PartitionKeyRange>,
    discovery_fails: bool,
    sleepers: Vec<(Instant, oneshot::Sender<()>)>,
    real_time: bool,
}

impl BootstrapTestContext {
    /// Creates controls for one namespace without performing source or storage I/O.
    pub fn new(
        workload: &str,
        account_id: &str,
        database: &str,
        container: &str,
        ranges: Vec<PartitionKeyRange>,
        utc: OffsetDateTime,
    ) -> Self {
        Self {
            workload_identity: workload_identity(workload, account_id, database, container),
            state: Mutex::new(State {
                utc,
                instant: Instant::now(),
                ranges,
                discovery_fails: false,
                sleepers: Vec::new(),
                real_time: false,
            }),
        }
    }

    /// Creates a scripted-topology context using real UTC, monotonic time, and timers.
    ///
    /// Use for scale and transport-retry measurements so claim expiry and caller
    /// deadlines cannot be bypassed by a stationary test clock.
    pub fn with_real_time(
        workload: &str,
        account_id: &str,
        database: &str,
        container: &str,
        ranges: Vec<PartitionKeyRange>,
    ) -> Self {
        let context = Self::new(
            workload,
            account_id,
            database,
            container,
            ranges,
            OffsetDateTime::now_utc(),
        );
        context.state.lock().unwrap().real_time = true;
        context
    }

    /// Returns the namespace constructed by the production identity encoder.
    pub fn namespace(&self) -> &str {
        &self.workload_identity
    }

    /// Advances time and wakes elapsed timers.
    pub fn advance(&self, duration: Duration) {
        let mut state = self.state.lock().unwrap();
        assert!(!state.real_time, "cannot advance real initialization time");
        state.utc += time::Duration::try_from(duration).unwrap();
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

    /// Changes only discovery inputs, not initialization logic.
    pub fn set_ranges(&self, ranges: Vec<PartitionKeyRange>) {
        self.state.lock().unwrap().ranges = ranges;
    }

    /// Selects an explicit discovery failure.
    pub fn fail_discovery(&self, value: bool) {
        self.state.lock().unwrap().discovery_fails = value;
    }

    /// Returns whether initialization is sleeping before retrying a held claim.
    pub fn is_waiting_for_claim(&self) -> bool {
        let state = self.state.lock().unwrap();
        state.sleepers.iter().any(|(deadline, sender)| {
            !sender.is_canceled()
                && deadline.saturating_duration_since(state.instant) <= Duration::from_millis(100)
        })
    }

    /// Executes the real bootstrapper with a test-only create-concurrency limit.
    pub async fn run(
        &self,
        lease_store: &dyn ChangeFeedLeaseStore,
        options: &BootstrapOptions,
        limit: NonZeroUsize,
    ) -> Result<()> {
        self.run_with_cancellation(
            lease_store,
            options,
            limit,
            &super::RunCancellation::default(),
        )
        .await
    }
    /// Runs the actual bootstrapper with run-scoped cancellation.
    pub async fn run_with_cancellation(
        &self,
        lease_store: &dyn ChangeFeedLeaseStore,
        options: &BootstrapOptions,
        limit: NonZeroUsize,
        cancellation: &super::RunCancellation,
    ) -> Result<()> {
        validate_options(options)?;
        let deadline = self
            .now()
            .checked_add(options.bootstrap_timeout)
            .ok_or_else(|| invalid("bootstrap deadline overflow"))?;
        Bootstrapper {
            lease_store,
            environment: self,
            options,
            workload_identity: self.workload_identity.clone(),
            deadline,
            limit: limit.get(),
            cancellation,
        }
        .run()
        .await
    }
}

#[async_trait::async_trait]
impl Clock for BootstrapTestContext {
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
            azure_core::sleep(
                time::Duration::try_from(duration).expect("bounded initialization timer"),
            )
            .await;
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

#[async_trait::async_trait]
impl Environment for BootstrapTestContext {
    async fn ranges(&self) -> Result<Vec<PartitionKeyRange>> {
        let state = self.state.lock().unwrap();
        if state.discovery_fails {
            return Err(invalid("scripted topology discovery failure"));
        }
        Ok(state.ranges.clone())
    }
}
