// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md

//! Internal cross-crate test controls; not a processor or storage emulator.

use std::{num::NonZeroUsize, sync::Mutex};

use time::OffsetDateTime;

use super::{
    invalid, validate_options, workload_identity, BootstrapOptions, Bootstrapper,
    ChangeFeedLeaseStore, Clock, Duration, Environment, PartitionKeyRange, Result,
};

/// Shared manual UTC/monotonic clock and scripted topology discovery.
pub struct BootstrapTestContext {
    workload_identity: String,
    clock: Clock,
    state: Mutex<State>,
}

struct State {
    ranges: Vec<PartitionKeyRange>,
    discovery_fails: bool,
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
            clock: Clock::new_test_at(utc),
            state: Mutex::new(State {
                ranges,
                discovery_fails: false,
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
        Self {
            workload_identity: workload_identity(workload, account_id, database, container),
            clock: Clock::default(),
            state: Mutex::new(State {
                ranges,
                discovery_fails: false,
            }),
        }
    }

    /// Returns the namespace constructed by the production identity encoder.
    pub fn namespace(&self) -> &str {
        &self.workload_identity
    }

    /// Advances time and wakes elapsed timers.
    pub fn advance(&self, duration: Duration) {
        self.clock.advance(duration);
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
        self.clock.has_timer_within(Duration::from_millis(100))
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
            .clock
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
impl Environment for BootstrapTestContext {
    fn clock(&self) -> &Clock {
        &self.clock
    }

    async fn ranges(&self) -> Result<Vec<PartitionKeyRange>> {
        let state = self.state.lock().unwrap();
        if state.discovery_fails {
            return Err(invalid("scripted topology discovery failure"));
        }
        Ok(state.ranges.clone())
    }
}
