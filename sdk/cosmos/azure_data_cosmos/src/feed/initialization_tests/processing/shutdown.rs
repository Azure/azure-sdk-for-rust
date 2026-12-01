// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md

use super::{
    body, entries, test_error, until, ChangeFeedLeaseStore, ChangeFeedMode, CosmosError, Fixture,
    LeaseStoreEntry, LeaseStoreErrorClassification, LeaseStoreMutation, LeaseStorePage,
    LeaseStoreRetryDisposition, LeaseStoreWriteOutcome, NonZeroU32, Result,
};
use async_trait::async_trait;
use azure_data_cosmos_driver::change_feed::{
    initialization::WorkloadFeedMode,
    ownership::test_support::OwnershipTestClock,
    processing::{ChangeFeedDriverProcessor, ChangeFeedProcessingOptions},
};
use azure_data_cosmos_driver::CosmosStatus;
use futures::channel::oneshot;
use futures::FutureExt;
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[tokio::test]
async fn cancellation_before_dispatch_and_after_success_never_checkpoints_the_turn() -> Result<()> {
    for cosmos in [false, true] {
        for mode in MODES {
            for after_success in [false, true] {
                let (fixture, store) = fixture(cosmos).await?;
                let processor = fixture.processor(mode)?;
                processor.start().await?;
                fixture.ready().await?;
                let baseline = fixture.order("baseline", 1);
                fixture
                    .source
                    .create_item(&baseline.id, &baseline.id, &baseline, None)
                    .await?;
                fixture.written_and_persisted(&[baseline]).await?;
                let count = store.count(Phase::Checkpoint);
                let driver = processor.processing_for_testing();
                let (complete, callback_wait) = oneshot::channel::<()>();
                let (send, wait) = oneshot::channel::<()>();
                let wait = wait.shared();
                let reads = Arc::new(std::sync::atomic::AtomicU32::new(0));
                if after_success {
                    *fixture.app.cancel_after_success.lock().unwrap() = Some(driver.clone());
                    *fixture.app.pause.lock().unwrap() = Some(callback_wait);
                } else {
                    let count = reads.clone();
                    driver.set_before_read_observer(Arc::new(move |_| {
                        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let wait = wait.clone();
                        async move {
                            let _ = wait.await;
                        }
                        .boxed()
                    }));
                    until(|| async { Ok(reads.load(std::sync::atomic::Ordering::SeqCst) == 1) })
                        .await?;
                }
                let entered = fixture
                    .app
                    .entered
                    .load(std::sync::atomic::Ordering::SeqCst);
                let order = fixture.order("unissued-turn", 1);
                fixture
                    .source
                    .create_item(&order.id, &order.id, &order, None)
                    .await?;
                if after_success {
                    until(|| async {
                        Ok(fixture
                            .app
                            .entered
                            .load(std::sync::atomic::Ordering::SeqCst)
                            > entered)
                    })
                    .await?;
                }
                let before = entries(fixture.store.as_ref(), &fixture.namespace).await?;
                assert_eq!(
                    store.count(Phase::Checkpoint),
                    count,
                    "incomplete processing must not issue a checkpoint"
                );
                if after_success {
                    complete.send(()).unwrap();
                    until(|| async { Ok(driver.is_processing_stopped()) }).await?;
                }
                processor.stop().await?;
                drop(send);
                assert_eq!(store.count(Phase::Checkpoint), count);
                if !after_success {
                    assert_eq!(
                        fixture
                            .app
                            .entered
                            .load(std::sync::atomic::Ordering::SeqCst),
                        entered
                    );
                    for _ in 0..3 {
                        assert!(driver.read_next_change_feed_batch().await.is_err());
                    }
                    assert_eq!(reads.load(std::sync::atomic::Ordering::SeqCst), 1);
                }
                for saved in entries(fixture.store.as_ref(), &fixture.namespace)
                    .await?
                    .iter()
                    .filter(|entry| entry.id.starts_with("lease."))
                {
                    let old = before.iter().find(|entry| entry.id == saved.id).unwrap();
                    assert_eq!(
                        body(saved)["continuation_token"],
                        body(old)["continuation_token"]
                    );
                    assert_eq!(body(saved)["processed_at"], body(old)["processed_at"]);
                }
                let delivered = fixture.app.delivered.lock().unwrap().len();
                processor.start().await?;
                until(|| async { Ok(fixture.app.delivered.lock().unwrap().len() > delivered) })
                    .await?;
                fixture.written_and_persisted(&[order]).await?;
                processor.stop().await?;
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn empty_checkpoint_cancellation_preserves_processing_time_and_issued_outcomes() -> Result<()>
{
    for cosmos in [false, true] {
        for mode in MODES {
            for outcome in [Outcome::Confirm, Outcome::NotApplied, Outcome::Unknown] {
                let (fixture, store) = fixture(cosmos).await?;
                let driver = fixture
                    .driver_processor(mode, std::time::Duration::ZERO)
                    .await?;
                let batch = driver.read_next_change_feed_batch().await?;
                assert!(batch.is_empty());
                let release = store.hold(
                    Phase::EmptyCheckpoint,
                    !matches!(outcome, Outcome::NotApplied),
                    outcome,
                );
                let mut acknowledgment = Box::pin(batch.acknowledge(None));
                assert!(futures::poll!(acknowledgment.as_mut()).is_pending());
                store.held().await?;
                let id = store.held_call().id;
                let mut stopped = Box::pin(driver.stop());
                assert!(futures::poll!(stopped.as_mut()).is_pending());
                release.send(()).unwrap();
                let acknowledged = acknowledgment.await;
                assert_eq!(acknowledged.is_ok(), matches!(outcome, Outcome::Confirm));
                assert_eq!(stopped.await.is_err(), matches!(outcome, Outcome::Unknown));
                let saved = fixture.store.read(&fixture.namespace, &id).await?.unwrap();
                assert!(body(&saved)["processed_at"].is_null());
                assert_eq!(
                    body(&saved)["continuation_token"].is_string(),
                    !matches!(outcome, Outcome::NotApplied)
                );
                assert_eq!(store.count(Phase::EmptyCheckpoint), 1);
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn dropping_an_issued_acknowledgment_keeps_settlement_tracked_without_rollback() -> Result<()>
{
    for cosmos in [false, true] {
        for mode in MODES {
            let (fixture, store) = fixture(cosmos).await?;
            let driver = fixture
                .driver_processor(mode, std::time::Duration::ZERO)
                .await?;
            let leases = entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .iter()
                .filter(|entry| entry.id.starts_with("lease."))
                .count();
            for _ in 0..leases {
                driver
                    .read_next_change_feed_batch()
                    .await?
                    .acknowledge(None)
                    .await?;
            }
            let order = fixture.order("ack-drop", 1);
            fixture
                .source
                .create_item(&order.id, &order.id, &order, None)
                .await?;
            let mut batch = None;
            for _ in 0..leases {
                let next = driver.read_next_change_feed_batch().await?;
                if next.is_empty() {
                    next.acknowledge(None).await?;
                } else {
                    batch = Some(next);
                    break;
                }
            }
            let batch = batch.expect("written page");
            let release = store.hold(Phase::Checkpoint, true, Outcome::Confirm);
            let mut acknowledgment =
                Box::pin(batch.acknowledge(Some(azure_core::time::OffsetDateTime::now_utc())));
            assert!(futures::poll!(acknowledgment.as_mut()).is_pending());
            store.held().await?;
            let call = store.held_call();
            let saved = store
                .inner
                .read(&fixture.namespace, &call.id)
                .await?
                .unwrap();
            assert_eq!(
                body(&saved)["continuation_token"],
                call.value["continuation_token"]
            );
            drop(acknowledgment);
            let mut stopped = Box::pin(driver.stop());
            assert!(futures::poll!(stopped.as_mut()).is_pending());
            release.send(()).unwrap();
            assert!(
                stopped.await.is_err(),
                "abandonment is not confirmation of an issued write"
            );
            assert!(store
                .observations
                .lock()
                .unwrap()
                .active
                .values()
                .all(|count| *count == 0));
            let after = store
                .inner
                .read(&fixture.namespace, &call.id)
                .await?
                .unwrap();
            assert_eq!(
                after, saved,
                "no rollback, refreshed-version retry, or stale release"
            );
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn canceled_acquisition_and_claim_response_loss_do_not_grant_cleanup_authority() -> Result<()>
{
    for cosmos in [false, true] {
        for mode in MODES {
            for phase in [Phase::Claim, Phase::Acquire] {
                let (fixture, store) = fixture(cosmos).await?;
                let release = store.hold(phase, true, Outcome::Unknown);
                let processor = fixture.processor(mode)?;
                let mut start = Box::pin(processor.start());
                assert!(futures::poll!(start.as_mut()).is_pending());
                store.held().await?;
                let call = store.held_call();
                let saved = store
                    .inner
                    .read(&fixture.namespace, &call.id)
                    .await?
                    .unwrap();
                let mut stop = Box::pin(processor.stop());
                assert!(futures::poll!(stop.as_mut()).is_pending());
                drop(stop);
                drop(start);
                release.send(()).unwrap();
                assert!(processor.stop().await.is_err());
                assert_eq!(
                    store
                        .inner
                        .read(&fixture.namespace, &call.id)
                        .await?
                        .unwrap(),
                    saved
                );
                assert_eq!(store.count(phase), 1);
                assert!(!processor.is_started());
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn renewal_cancellation_and_checkpoint_lock_abandonment_preserve_serialization() -> Result<()>
{
    for cosmos in [false, true] {
        for mode in MODES {
            for unknown in [false, true] {
                let (fixture, store) = fixture(cosmos).await?;
                let first = fixture
                    .driver_processor(mode, std::time::Duration::ZERO)
                    .await?;
                let leases = entries(fixture.store.as_ref(), &fixture.namespace)
                    .await?
                    .iter()
                    .filter(|entry| entry.id.starts_with("lease."))
                    .count();
                for _ in 0..leases {
                    first
                        .read_next_change_feed_batch()
                        .await?
                        .acknowledge(None)
                        .await?;
                }
                first.stop().await?;
                let clock = OwnershipTestClock::new(azure_core::time::OffsetDateTime::now_utc());
                let feed_mode = match mode {
                    ChangeFeedMode::LatestVersion => WorkloadFeedMode::LatestVersion,
                    ChangeFeedMode::AllVersionsAndDeletes => {
                        WorkloadFeedMode::AllVersionsAndDeletes
                    }
                };
                let runtime = Arc::new(
                    clock
                        .start_with_mode(
                            fixture.store.clone(),
                            &fixture.namespace,
                            "worker",
                            feed_mode,
                        )
                        .await?,
                );
                let (source, container) = fixture.source.change_feed_source();
                let driver = ChangeFeedDriverProcessor::new(
                    source,
                    container,
                    runtime.clone(),
                    ChangeFeedProcessingOptions {
                        mode: feed_mode,
                        start: crate::options::ChangeFeedStartFrom::Now,
                        idle_delay: std::time::Duration::ZERO,
                        max_item_count: crate::options::MaxItemCountHint::Limit(
                            NonZeroU32::new(100).unwrap(),
                        ),
                    },
                )?;
                let order = fixture.order("renew-lock", 1);
                fixture
                    .source
                    .create_item(&order.id, &order.id, &order, None)
                    .await?;
                let mut batch = None;
                for _ in 0..leases {
                    let next = driver.read_next_change_feed_batch().await?;
                    if next.is_empty() {
                        next.acknowledge(None).await?;
                    } else {
                        batch = Some(next);
                        break;
                    }
                }
                let batch = batch.expect("written nonempty page");
                let original = entries(fixture.store.as_ref(), &fixture.namespace).await?;
                let id = batch.lease_id().await;
                let release = store.hold_for(
                    Phase::Renew,
                    &id,
                    if unknown {
                        Outcome::Unknown
                    } else {
                        Outcome::Confirm
                    },
                );
                // Ensure all renewal timers registered before advancing their shared clock.
                until(|| async {
                    Ok(clock.timers_due_in(std::time::Duration::from_secs(10)) == leases)
                })
                .await?;
                clock.advance(std::time::Duration::from_secs(10));
                store.held().await?;
                let call = store.held_call();
                let mut acknowledgment =
                    Box::pin(batch.acknowledge(Some(azure_core::time::OffsetDateTime::now_utc())));
                assert!(futures::poll!(acknowledgment.as_mut()).is_pending());
                let mut stop = Box::pin(driver.stop());
                assert!(futures::poll!(stop.as_mut()).is_pending());
                if leases > 1 {
                    until(|| async {
                        Ok(entries(fixture.store.as_ref(), &fixture.namespace)
                            .await?
                            .iter()
                            .filter(|entry| entry.id.starts_with("lease.") && entry.id != call.id)
                            .all(|entry| body(entry)["owner"].is_null()))
                    })
                    .await?;
                }
                assert!(acknowledgment.await.is_err());
                release.send(()).unwrap();
                assert_eq!(stop.await.is_err(), unknown);
                let after = entries(fixture.store.as_ref(), &fixture.namespace).await?;
                for saved in after.iter().filter(|entry| entry.id.starts_with("lease.")) {
                    let before = original.iter().find(|entry| entry.id == saved.id).unwrap();
                    assert_eq!(
                        body(saved)["continuation_token"],
                        body(before)["continuation_token"]
                    );
                    assert_eq!(body(saved)["processed_at"], body(before)["processed_at"]);
                }
                assert_eq!(
                    store.count(Phase::Checkpoint),
                    0,
                    "canceled lock waiter must not invoke checkpoint"
                );
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn source_io_and_retry_wait_cancellation_discard_turns_and_resume_saved_progress(
) -> Result<()> {
    use crate::fault_injection::{
        CustomResponseBuilder, FaultInjectionConditionBuilder, FaultInjectionResultBuilder,
        FaultInjectionRuleBuilder, FaultOperationType,
    };
    for cosmos in [false, true] {
        for mode in MODES {
            for io_delay in [false, true] {
                let response = if io_delay {
                    CustomResponseBuilder::new(azure_core::http::StatusCode::NotModified).build()
                } else {
                    CustomResponseBuilder::new(azure_core::http::StatusCode::TooManyRequests)
                        .with_header("x-ms-retry-after-ms", "9000")
                        .with_body(b"{\"message\":\"shutdown retry barrier\"}".to_vec())
                        .build()
                };
                let result = FaultInjectionResultBuilder::new().with_custom_response(response);
                let result = if io_delay {
                    result.with_delay(std::time::Duration::from_secs(9))
                } else {
                    result
                };
                let rule = Arc::new(
                    FaultInjectionRuleBuilder::new(
                        format!("shutdown-{}", uuid::Uuid::new_v4()),
                        result.build(),
                    )
                    .with_condition(
                        FaultInjectionConditionBuilder::new()
                            .with_operation_type(FaultOperationType::ChangeFeedItem)
                            .build(),
                    )
                    .with_hit_limit(1)
                    .build(),
                );
                rule.disable();
                let fixture = Fixture::new(cosmos, vec![rule.clone()]).await?;
                let processor = fixture.processor_with_delay(mode, std::time::Duration::ZERO)?;
                processor.start().await?;
                fixture.ready().await?;
                rule.enable();
                until(|| async { Ok(rule.hit_count() == 1) }).await?;
                let before = entries(fixture.store.as_ref(), &fixture.namespace).await?;
                let order = fixture.order("canceled-source", 1);
                fixture
                    .source
                    .create_item(&order.id, &order.id, &order, None)
                    .await?;
                processor.stop().await?;
                rule.disable();
                assert_eq!(
                    rule.hit_count(),
                    1,
                    "cancellation must not admit another retry"
                );
                assert_eq!(
                    fixture
                        .app
                        .entered
                        .load(std::sync::atomic::Ordering::SeqCst),
                    0
                );
                for saved in entries(fixture.store.as_ref(), &fixture.namespace)
                    .await?
                    .iter()
                    .filter(|entry| entry.id.starts_with("lease."))
                {
                    let old = before.iter().find(|entry| entry.id == saved.id).unwrap();
                    assert_eq!(
                        body(saved)["continuation_token"],
                        body(old)["continuation_token"]
                    );
                    assert_eq!(body(saved)["processed_at"], body(old)["processed_at"]);
                    assert!(body(saved)["owner"].is_null());
                }
                processor.start().await?;
                fixture.written_and_persisted(&[order]).await?;
                processor.stop().await?;
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn canceled_initializer_cleanup_is_admitted_even_when_its_deadline_equals_bootstrap(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in MODES {
            let setup = super::super::Setup::new(cosmos).await?;
            let store = BarrierStore::new(setup.provider().await?);
            let context = super::super::context();
            let mut options = super::super::options("initializer");
            options.bootstrap_timeout = std::time::Duration::from_secs(5);
            options.feed_mode = match mode {
                ChangeFeedMode::LatestVersion => WorkloadFeedMode::LatestVersion,
                ChangeFeedMode::AllVersionsAndDeletes => WorkloadFeedMode::AllVersionsAndDeletes,
            };
            let cancellation =
                azure_data_cosmos_driver::change_feed::cancellation::RunCancellation::default();
            let release = store.hold(Phase::Claim, true, Outcome::Confirm);
            let mut initialize = Box::pin(context.run_with_cancellation(
                store.as_ref(),
                &options,
                std::num::NonZeroUsize::new(1).unwrap(),
                &cancellation,
            ));
            super::super::drive_until(initialize.as_mut(), || {
                store.observations.lock().unwrap().held == 1
            })
            .await?;
            cancellation.request();
            release.send(()).unwrap();
            assert!(initialize.await.is_err());
            assert!(store.read(context.namespace(), ".lock").await?.is_none());
            assert!(store.read(context.namespace(), ".info").await?.is_none());
            super::super::cleanup(store.as_ref(), context.namespace()).await?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Phase {
    Claim,
    InitialLease,
    Completion,
    Acquire,
    Renew,
    Checkpoint,
    EmptyCheckpoint,
    Release,
}
#[derive(Clone, Copy)]
enum Outcome {
    Confirm,
    NotApplied,
    Unknown,
}
struct Barrier {
    phase: Phase,
    target: Option<String>,
    canceled_response: bool,
    after_application: bool,
    outcome: Outcome,
    wait: oneshot::Receiver<()>,
}
#[derive(Clone)]
struct Call {
    phase: Phase,
    id: String,
    version: String,
    value: Value,
    previous: Option<LeaseStoreEntry>,
}
#[derive(Default)]
struct Observations {
    calls: Vec<Call>,
    held: usize,
    held_call: Option<Call>,
    active: HashMap<String, usize>,
    peak: HashMap<String, usize>,
}
struct BarrierStore {
    inner: Arc<dyn ChangeFeedLeaseStore>,
    barrier: Mutex<Option<Barrier>>,
    observations: Arc<Mutex<Observations>>,
}
impl BarrierStore {
    fn new(inner: Arc<dyn ChangeFeedLeaseStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            barrier: Mutex::new(None),
            observations: Arc::default(),
        })
    }
    fn hold(&self, phase: Phase, after_application: bool, outcome: Outcome) -> oneshot::Sender<()> {
        let (send, wait) = oneshot::channel();
        assert!(self
            .barrier
            .lock()
            .unwrap()
            .replace(Barrier {
                phase,
                target: None,
                canceled_response: false,
                after_application,
                outcome,
                wait
            })
            .is_none());
        send
    }
    fn count(&self, phase: Phase) -> usize {
        self.observations
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|call| call.phase == phase)
            .count()
    }
    fn hold_for(&self, phase: Phase, id: &str, outcome: Outcome) -> oneshot::Sender<()> {
        let send = self.hold(phase, true, outcome);
        self.barrier.lock().unwrap().as_mut().unwrap().target = Some(id.to_owned());
        send
    }

    fn canceled_unknown(&self, phase: Phase) -> oneshot::Sender<()> {
        let send = self.hold(phase, true, Outcome::Unknown);
        self.barrier
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .canceled_response = true;
        send
    }

    fn held_call(&self) -> Call {
        self.observations
            .lock()
            .unwrap()
            .held_call
            .as_ref()
            .unwrap()
            .clone()
    }
    async fn held(&self) -> Result<()> {
        until(|| async { Ok(self.observations.lock().unwrap().held == 1) }).await
    }
    async fn mutation(
        &self,
        phase: Phase,
        id: &str,
        version: &str,
        value: Value,
        previous: Option<LeaseStoreEntry>,
        operation: impl std::future::Future<Output = Result<LeaseStoreMutation<String>>> + Send,
    ) -> Result<LeaseStoreMutation<String>> {
        let call = Call {
            phase,
            id: id.into(),
            version: version.into(),
            value,
            previous,
        };
        {
            let mut observations = self.observations.lock().unwrap();
            observations.calls.push(call.clone());
            let active = observations.active.entry(id.into()).or_default();
            *active += 1;
            let active = *active;
            let peak = observations.peak.entry(id.into()).or_default();
            *peak = (*peak).max(active);
            assert_eq!(*peak, 1, "same-lease mutations overlap");
        }
        let _active = Active {
            observations: self.observations.clone(),
            id: id.into(),
        };
        let barrier = {
            let mut barrier = self.barrier.lock().unwrap();
            if barrier.as_ref().is_some_and(|barrier| {
                barrier.phase == phase && barrier.target.as_ref().is_none_or(|target| target == id)
            }) {
                barrier.take()
            } else {
                None
            }
        };
        let Some(barrier) = barrier else {
            return operation.await;
        };
        let applied = if barrier.after_application {
            let applied = operation.await?;
            assert!(matches!(applied, LeaseStoreMutation::Applied(_)));
            Some(applied)
        } else {
            None
        };
        {
            let mut observations = self.observations.lock().unwrap();
            observations.held += 1;
            observations.held_call = Some(call);
        }
        barrier
            .wait
            .await
            .map_err(|_| test_error("shutdown write barrier dropped"))?;
        match barrier.outcome {
            Outcome::Confirm => match applied {
                Some(applied) => Ok(applied),
                None => unreachable!("confirm barriers apply before response"),
            },
            Outcome::NotApplied | Outcome::Unknown => {
                assert_eq!(
                    barrier.after_application,
                    matches!(barrier.outcome, Outcome::Unknown)
                );
                if barrier.canceled_response {
                    let error =
                        azure_data_cosmos_driver::change_feed::cancellation::RunCancellation::error(
                        );
                    return Err(azure_data_cosmos_driver::CosmosErrorBuilder::from_error(
                        error.clone(),
                    )
                    .with_source(CancellationFailure(error))
                    .build());
                }
                Err(CosmosError::builder()
                    .with_status(CosmosStatus::new(
                        azure_core::http::StatusCode::ServiceUnavailable,
                    ))
                    .with_source(Failure(LeaseStoreErrorClassification {
                        retry_disposition: LeaseStoreRetryDisposition::Retryable,
                        write_outcome: if barrier.after_application {
                            LeaseStoreWriteOutcome::Unknown
                        } else {
                            LeaseStoreWriteOutcome::NotApplied
                        },
                    }))
                    .build())
            }
        }
    }
}
struct Active {
    observations: Arc<Mutex<Observations>>,
    id: String,
}
impl Drop for Active {
    fn drop(&mut self) {
        *self
            .observations
            .lock()
            .unwrap()
            .active
            .get_mut(&self.id)
            .unwrap() -= 1;
    }
}
#[derive(Debug)]
struct Failure(LeaseStoreErrorClassification);
impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("shutdown provider failure")
    }
}
impl std::error::Error for Failure {}

#[derive(Debug)]
struct CancellationFailure(CosmosError);
impl std::fmt::Display for CancellationFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("applied provider mutation canceled before confirmation")
    }
}
impl std::error::Error for CancellationFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}
#[async_trait]
impl ChangeFeedLeaseStore for BarrierStore {
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification {
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
        while let Some(cause) = source {
            if cause.is::<CancellationFailure>() {
                return LeaseStoreErrorClassification {
                    retry_disposition: LeaseStoreRetryDisposition::Retryable,
                    write_outcome: LeaseStoreWriteOutcome::Unknown,
                };
            }
            if let Some(failure) = cause.downcast_ref::<Failure>() {
                return failure.0;
            }
            source = cause.source();
        }
        self.inner.classify_error(error)
    }
    async fn read(&self, namespace: &str, id: &str) -> Result<Option<LeaseStoreEntry>> {
        self.inner.read(namespace, id).await
    }
    async fn list(
        &self,
        namespace: &str,
        token: Option<&str>,
        limit: NonZeroU32,
    ) -> Result<LeaseStorePage> {
        self.inner.list(namespace, token, limit).await
    }
    async fn create(
        &self,
        namespace: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let phase = match id {
            ".lock" => Phase::Claim,
            ".info" => Phase::Completion,
            _ => Phase::InitialLease,
        };
        self.mutation(
            phase,
            id,
            "",
            serde_json::from_slice(&payload)?,
            None,
            self.inner.create(namespace, id, payload),
        )
        .await
    }
    async fn replace(
        &self,
        namespace: &str,
        id: &str,
        version: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let value: Value = serde_json::from_slice(&payload)?;
        let old = self.inner.read(namespace, id).await?.expect("lease exists");
        let phase = if value["owner"].is_null() {
            Phase::Release
        } else if body(&old)["owner"].is_null() {
            Phase::Acquire
        } else if value["continuation_token"] != body(&old)["continuation_token"] {
            if value["processed_at"] != body(&old)["processed_at"] {
                Phase::Checkpoint
            } else {
                Phase::EmptyCheckpoint
            }
        } else {
            Phase::Renew
        };
        self.mutation(
            phase,
            id,
            version,
            value,
            Some(old),
            self.inner.replace(namespace, id, version, payload),
        )
        .await
    }
    async fn delete(
        &self,
        namespace: &str,
        id: &str,
        version: &str,
    ) -> Result<LeaseStoreMutation<()>> {
        self.inner.delete(namespace, id, version).await
    }
}

async fn fixture(cosmos: bool) -> Result<(Fixture, Arc<BarrierStore>)> {
    let capture = Arc::new(Mutex::new(None));
    let output = capture.clone();
    let fixture = Fixture::with_store(cosmos, Vec::new(), move |inner| {
        let store = BarrierStore::new(inner);
        *output.lock().unwrap() = Some(store.clone());
        store
    })
    .await?;
    let store = capture.lock().unwrap().take().unwrap();
    Ok((fixture, store))
}
const MODES: [ChangeFeedMode; 2] = [
    ChangeFeedMode::LatestVersion,
    ChangeFeedMode::AllVersionsAndDeletes,
];

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
pub(super) mod deferred;

#[tokio::test]
async fn dropped_release_waits_share_confirmation_or_uncertainty_without_duplicate_cleanup(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in MODES {
            for outcome in [Outcome::Confirm, Outcome::NotApplied, Outcome::Unknown] {
                let (fixture, store) = fixture(cosmos).await?;
                let processor = fixture.processor(mode)?;
                processor.start().await?;
                fixture.ready().await?;
                let baseline = fixture.order("baseline", 1);
                fixture
                    .source
                    .create_item(&baseline.id, &baseline.id, &baseline, None)
                    .await?;
                fixture.written_and_persisted(&[baseline]).await?;
                let before = entries(fixture.store.as_ref(), &fixture.namespace).await?;
                let release = store.hold(
                    Phase::Release,
                    !matches!(outcome, Outcome::NotApplied),
                    outcome,
                );
                let mut stop = Box::pin(processor.stop());
                assert!(futures::poll!(stop.as_mut()).is_pending());
                store.held().await?;
                let call = store.held_call();
                drop(stop);
                let mut again = Box::pin(processor.stop());
                assert!(
                    futures::poll!(again.as_mut()).is_pending(),
                    "remote application alone cannot confirm cleanup"
                );
                release.send(()).unwrap();
                assert_eq!(again.await.is_err(), matches!(outcome, Outcome::Unknown));
                let releases = store.count(Phase::Release);
                assert_eq!(
                    processor.stop().await.is_err(),
                    matches!(outcome, Outcome::Unknown)
                );
                assert_eq!(store.count(Phase::Release), releases);
                let calls = store.observations.lock().unwrap().calls.clone();
                let same_lease: Vec<_> = calls
                    .iter()
                    .filter(|entry| entry.phase == Phase::Release && entry.id == call.id)
                    .collect();
                assert_eq!(
                    same_lease.len(),
                    if matches!(outcome, Outcome::NotApplied) {
                        2
                    } else {
                        1
                    }
                );
                assert!(
                    same_lease.iter().all(|entry| entry.version == call.version),
                    "cleanup retries retain confirmed authority"
                );
                for saved in entries(fixture.store.as_ref(), &fixture.namespace)
                    .await?
                    .iter()
                    .filter(|entry| entry.id.starts_with("lease."))
                {
                    let old = before.iter().find(|entry| entry.id == saved.id).unwrap();
                    assert!(body(saved)["owner"].is_null());
                    let release = calls
                        .iter()
                        .find(|entry| entry.phase == Phase::Release && entry.id == saved.id)
                        .unwrap();
                    let confirmed = release
                        .previous
                        .as_ref()
                        .expect("state before conditional release");
                    assert_eq!(confirmed.version, release.version);
                    assert_eq!(
                        release.value["continuation_token"],
                        body(confirmed)["continuation_token"]
                    );
                    assert_eq!(
                        body(saved)["continuation_token"],
                        release.value["continuation_token"]
                    );
                    assert_eq!(body(saved)["processed_at"], body(old)["processed_at"]);
                }
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn stopping_after_callback_failure_or_panic_restarts_from_baseline_without_a_checkpoint(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in MODES {
            for panic in [false, true] {
                let (fixture, store) = fixture(cosmos).await?;
                let processor = fixture.processor(mode)?;
                processor.start().await?;
                fixture.ready().await?;
                let baseline = fixture.order("baseline", 1);
                fixture
                    .source
                    .create_item(&baseline.id, &baseline.id, &baseline, None)
                    .await?;
                fixture.written_and_persisted(&[baseline]).await?;
                let checkpoints = store.count(Phase::Checkpoint);
                let entered = fixture
                    .app
                    .entered
                    .load(std::sync::atomic::Ordering::SeqCst);
                let driver = processor.processing_for_testing();
                let (complete, wait) = oneshot::channel();
                *fixture.app.pause.lock().unwrap() = Some(wait);
                let weak = Arc::downgrade(&driver);
                let app = fixture.app.clone();
                driver.set_before_read_observer(Arc::new(move |_| {
                    let app = app.clone();
                    let weak = weak.clone();
                    async move {
                        if app.entered.load(std::sync::atomic::Ordering::SeqCst) > entered {
                            weak.upgrade()
                                .expect("originating run retained")
                                .stop_processing();
                        }
                    }
                    .boxed()
                }));
                if panic {
                    fixture
                        .app
                        .panic_once
                        .store(1, std::sync::atomic::Ordering::SeqCst);
                } else {
                    fixture
                        .app
                        .errors
                        .store(1, std::sync::atomic::Ordering::SeqCst);
                }
                let order = fixture.order("failed-replay", 1);
                fixture
                    .source
                    .create_item(&order.id, &order.id, &order, None)
                    .await?;
                until(|| async {
                    Ok(fixture
                        .app
                        .entered
                        .load(std::sync::atomic::Ordering::SeqCst)
                        > entered)
                })
                .await?;
                let before = entries(fixture.store.as_ref(), &fixture.namespace).await?;
                assert_eq!(store.count(Phase::Checkpoint), checkpoints);
                complete.send(()).unwrap();
                until(|| async { Ok(driver.is_processing_stopped()) }).await?;
                processor.stop().await?;
                assert_eq!(store.count(Phase::Checkpoint), checkpoints);
                assert_eq!(fixture.app.delivered.lock().unwrap().len(), 1);
                for saved in entries(fixture.store.as_ref(), &fixture.namespace)
                    .await?
                    .iter()
                    .filter(|entry| entry.id.starts_with("lease."))
                {
                    let old = before.iter().find(|entry| entry.id == saved.id).unwrap();
                    assert_eq!(
                        body(saved)["continuation_token"],
                        body(old)["continuation_token"]
                    );
                    assert_eq!(body(saved)["processed_at"], body(old)["processed_at"]);
                }
                processor.start().await?;
                fixture.written_and_persisted(&[order]).await?;
                processor.stop().await?;
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn applied_provider_cancellation_is_unknown_not_successful_startup_or_cleanup() -> Result<()>
{
    for cosmos in [false, true] {
        for mode in MODES {
            for phase in [
                Phase::Claim,
                Phase::InitialLease,
                Phase::Completion,
                Phase::Acquire,
            ] {
                let (fixture, store) = fixture(cosmos).await?;
                let release = store.canceled_unknown(phase);
                let processor = fixture.processor(mode)?;
                let mut start = Box::pin(processor.start());
                assert!(futures::poll!(start.as_mut()).is_pending());
                store.held().await?;
                let id = store.held_call().id;
                let saved = store.inner.read(&fixture.namespace, &id).await?.unwrap();
                let mut stop = Box::pin(processor.stop());
                assert!(futures::poll!(stop.as_mut()).is_pending());
                drop(start);
                drop(stop);
                release.send(()).unwrap();
                let result = processor.stop().await;
                assert!(
                    result.is_err(),
                    "an issued unknown cancellation cannot report successful cleanup"
                );
                assert!(!azure_data_cosmos_driver::change_feed::cancellation::RunCancellation::is_canceled(&result.unwrap_err()));
                assert_eq!(
                    store.inner.read(&fixture.namespace, &id).await?.unwrap(),
                    saved
                );
                assert!(!processor.is_started());
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn startup_cancellation_retains_applied_documents_and_cleans_only_confirmed_claims(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in MODES {
            for phase in [
                Phase::Claim,
                Phase::InitialLease,
                Phase::Completion,
                Phase::Acquire,
            ] {
                let (fixture, store) = fixture(cosmos).await?;
                let release = store.hold(phase, true, Outcome::Confirm);
                let processor = fixture.processor(mode)?;
                let mut start = Box::pin(processor.start());
                assert!(futures::poll!(start.as_mut()).is_pending());
                store.held().await?;
                let applied = entries(store.inner.as_ref(), &fixture.namespace).await?;
                let mut stop = Box::pin(processor.stop());
                assert!(futures::poll!(stop.as_mut()).is_pending());
                assert!(!processor.is_started());
                drop(start);
                drop(stop);
                release.send(()).unwrap();
                processor.stop().await?;
                processor.stop().await?;
                let after = entries(store.inner.as_ref(), &fixture.namespace).await?;
                assert!(!after.iter().any(|entry| entry.id == ".lock"));
                for old in applied
                    .iter()
                    .filter(|entry| entry.id.starts_with("lease."))
                {
                    let saved = after.iter().find(|saved| saved.id == old.id).unwrap();
                    assert_eq!(
                        body(old)["continuation_token"],
                        body(saved)["continuation_token"]
                    );
                    assert_eq!(body(old)["processed_at"], body(saved)["processed_at"]);
                    assert!(body(saved)["owner"].is_null());
                }
                if phase == Phase::InitialLease {
                    assert!(!after.iter().any(|entry| entry.id == ".info"));
                }
                let acquisition_calls = store.count(Phase::Acquire);
                if phase != Phase::Acquire {
                    assert_eq!(acquisition_calls, 0);
                }
                processor.start().await?;
                fixture.ready().await?;
                let order = fixture.order("startup-restart", 1);
                fixture
                    .source
                    .create_item(&order.id, &order.id, &order, None)
                    .await?;
                fixture.written_and_persisted(&[order]).await?;
                processor.stop().await?;
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn callback_cancellation_replays_saved_progress_after_dropped_stop_wait() -> Result<()> {
    for cosmos in [false, true] {
        for mode in MODES {
            let (fixture, store) = fixture(cosmos).await?;
            let processor = fixture.processor(mode)?;
            processor.start().await?;
            fixture.ready().await?;
            let baseline = fixture.order("baseline", 1);
            fixture
                .source
                .create_item(&baseline.id, &baseline.id, &baseline, None)
                .await?;
            fixture.written_and_persisted(&[baseline]).await?;
            let checkpoint_calls = store.count(Phase::Checkpoint);
            let (send, wait) = oneshot::channel();
            *fixture.app.pause.lock().unwrap() = Some(wait);
            let order = fixture.order("callback-replay", 1);
            let entered = fixture
                .app
                .entered
                .load(std::sync::atomic::Ordering::SeqCst);
            fixture
                .source
                .create_item(&order.id, &order.id, &order, None)
                .await?;
            until(|| async {
                Ok(fixture
                    .app
                    .entered
                    .load(std::sync::atomic::Ordering::SeqCst)
                    > entered)
            })
            .await?;
            let before = entries(fixture.store.as_ref(), &fixture.namespace).await?;
            assert_eq!(
                store.count(Phase::Checkpoint),
                checkpoint_calls,
                "a held callback must not issue a checkpoint"
            );
            let mut stop = Box::pin(processor.stop());
            assert!(futures::poll!(stop.as_mut()).is_pending());
            drop(stop);
            processor.stop().await?;
            drop(send);
            assert_eq!(store.count(Phase::Checkpoint), checkpoint_calls);
            for saved in entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .iter()
                .filter(|entry| entry.id.starts_with("lease."))
            {
                let old = before.iter().find(|old| old.id == saved.id).unwrap();
                assert_eq!(
                    body(saved)["continuation_token"],
                    body(old)["continuation_token"]
                );
                assert_eq!(body(saved)["processed_at"], body(old)["processed_at"]);
                assert!(body(saved)["owner"].is_null());
            }
            processor.start().await?;
            fixture.written_and_persisted(&[order]).await?;
            processor.stop().await?;
            let releases = store.count(Phase::Release);
            let (a, b) = futures::join!(processor.stop(), processor.stop());
            a?;
            b?;
            assert_eq!(store.count(Phase::Release), releases);
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn checkpoint_cancellation_settles_actual_application_and_releases_other_leases_independently(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in MODES {
            for outcome in [Outcome::Confirm, Outcome::NotApplied, Outcome::Unknown] {
                let (fixture, store) = fixture(cosmos).await?;
                let processor = fixture.processor(mode)?;
                processor.start().await?;
                fixture.ready().await?;
                let baseline = fixture.order("baseline", 1);
                fixture
                    .source
                    .create_item(&baseline.id, &baseline.id, &baseline, None)
                    .await?;
                fixture.written_and_persisted(&[baseline]).await?;
                let before = entries(fixture.store.as_ref(), &fixture.namespace).await?;
                let count = store.count(Phase::Checkpoint);
                let release = store.hold(
                    Phase::Checkpoint,
                    !matches!(outcome, Outcome::NotApplied),
                    outcome,
                );
                let order = fixture.order("issued-checkpoint", 1);
                fixture
                    .source
                    .create_item(&order.id, &order.id, &order, None)
                    .await?;
                store.held().await?;
                let call = store.held_call();
                let remote = fixture
                    .store
                    .read(&fixture.namespace, &call.id)
                    .await?
                    .unwrap();
                let baseline_lease = call
                    .previous
                    .as_ref()
                    .expect("confirmed state before checkpoint invocation");
                assert_eq!(
                    baseline_lease.version, call.version,
                    "the baseline must match the conditional checkpoint input"
                );
                assert_eq!(
                    body(&remote)["continuation_token"]
                        != body(baseline_lease)["continuation_token"],
                    !matches!(outcome, Outcome::NotApplied)
                );
                let mut stop = Box::pin(processor.stop());
                assert!(futures::poll!(stop.as_mut()).is_pending());
                drop(stop);
                if before
                    .iter()
                    .filter(|entry| entry.id.starts_with("lease."))
                    .count()
                    > 1
                {
                    until(|| async {
                        Ok(entries(fixture.store.as_ref(), &fixture.namespace)
                            .await?
                            .iter()
                            .filter(|entry| entry.id.starts_with("lease.") && entry.id != call.id)
                            .all(|entry| body(entry)["owner"].is_null()))
                    })
                    .await?;
                } else {
                    eprintln!("Single physical source lease: independent cleanup is covered by the multi-lease ownership scenarios");
                }
                assert!(
                    fixture
                        .store
                        .read(&fixture.namespace, &call.id)
                        .await?
                        .unwrap()
                        .version
                        != ""
                );
                release.send(()).unwrap();
                let result = processor.stop().await;
                assert_eq!(
                    result.is_err(),
                    matches!(outcome, Outcome::Unknown),
                    "{result:?}"
                );
                assert_eq!(store.count(Phase::Checkpoint), count + 1);
                let saved = fixture
                    .store
                    .read(&fixture.namespace, &call.id)
                    .await?
                    .unwrap();
                if matches!(outcome, Outcome::Unknown) {
                    assert!(body(&saved)["owner"].is_string());
                    assert_ne!(
                        body(&saved)["continuation_token"],
                        body(baseline_lease)["continuation_token"]
                    );
                    assert!(store
                        .observations
                        .lock()
                        .unwrap()
                        .calls
                        .iter()
                        .all(|entry| entry.phase != Phase::Release || entry.id != call.id));
                    let acquisitions = store
                        .observations
                        .lock()
                        .unwrap()
                        .calls
                        .iter()
                        .filter(|entry| entry.phase == Phase::Acquire && entry.id == call.id)
                        .count();
                    processor.start().await?;
                    assert_eq!(
                        store
                            .observations
                            .lock()
                            .unwrap()
                            .calls
                            .iter()
                            .filter(|entry| entry.phase == Phase::Acquire && entry.id == call.id)
                            .count(),
                        acquisitions,
                        "matching worker name cannot adopt uncertain acquisition"
                    );
                    processor.stop().await?;
                    // The fixture administrator conditionally relinquishes its test-owned lease.
                    let mut value = body(&saved);
                    value["owner"] = Value::Null;
                    assert!(matches!(
                        store
                            .inner
                            .replace(
                                &fixture.namespace,
                                &call.id,
                                &saved.version,
                                serde_json::to_vec(&value)?
                            )
                            .await?,
                        LeaseStoreMutation::Applied(_)
                    ));
                } else {
                    assert!(body(&saved)["owner"].is_null());
                    let releases = store.observations.lock().unwrap().calls.clone();
                    let release = releases
                        .iter()
                        .find(|entry| entry.phase == Phase::Release && entry.id == call.id)
                        .unwrap();
                    assert_eq!(
                        release.value["continuation_token"],
                        body(&saved)["continuation_token"]
                    );
                    let expected = if matches!(outcome, Outcome::Confirm) {
                        &remote.version
                    } else {
                        &call.version
                    };
                    assert_eq!(&release.version, expected);
                }
                let delivered = fixture.app.delivered.lock().unwrap().len();
                processor.start().await?;
                if matches!(outcome, Outcome::NotApplied) {
                    until(|| async { Ok(fixture.app.delivered.lock().unwrap().len() > delivered) })
                        .await?;
                }
                let next = fixture.order("after-restart", 1);
                fixture
                    .source
                    .create_item(&next.id, &next.id, &next, None)
                    .await?;
                fixture.written_and_persisted(&[next]).await?;
                processor.stop().await?;
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn restart_without_saved_progress_establishes_fresh_now_but_invalid_tokens_never_fall_back(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in MODES {
            let (fixture, store) = fixture(cosmos).await?;
            let driver = fixture
                .driver_processor(mode, std::time::Duration::ZERO)
                .await?;
            // Obtain an initial position, but abandon it before checkpoint invocation.
            let initial = driver.read_next_change_feed_batch().await?;
            assert!(initial.is_empty());
            driver.stop_processing();
            drop(initial);
            driver.stop().await?;
            for entry in entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .iter()
                .filter(|entry| entry.id.starts_with("lease."))
            {
                assert!(body(entry)["continuation_token"].is_null());
            }
            let old = fixture.order("before-fresh-now", 1);
            fixture
                .source
                .create_item(&old.id, &old.id, &old, None)
                .await?;
            let next_run = fixture
                .driver_processor(mode, std::time::Duration::ZERO)
                .await?;
            let leases = entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .iter()
                .filter(|entry| entry.id.starts_with("lease."))
                .count();
            for _ in 0..leases {
                let page = next_run.read_next_change_feed_batch().await?;
                assert!(
                    page.is_empty(),
                    "fresh Now must not reconstruct abandoned position"
                );
                page.acknowledge(None).await?;
            }
            next_run.stop().await?;
            let between = fixture.order("between-saved-runs", 1);
            fixture
                .source
                .create_item(&between.id, &between.id, &between, None)
                .await?;
            let processor = fixture.processor(mode)?;
            processor.start().await?;
            fixture.written_and_persisted(&[between]).await?;
            assert!(fixture
                .app
                .delivered
                .lock()
                .unwrap()
                .iter()
                .all(|entry| entry.current.as_ref() != Some(&old)));
            processor.stop().await?;
            for entry in entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .iter()
                .filter(|entry| entry.id.starts_with("lease."))
            {
                let mut value = body(entry);
                value["continuation_token"] = Value::String("invalid-saved-token".into());
                store
                    .inner
                    .replace(
                        &fixture.namespace,
                        &entry.id,
                        &entry.version,
                        serde_json::to_vec(&value)?,
                    )
                    .await?;
            }
            let invalid = fixture
                .driver_processor(mode, std::time::Duration::ZERO)
                .await?;
            assert!(invalid.read_next_change_feed_batch().await.is_err());
            invalid.stop().await?;
            fixture.cleanup().await?;
        }
    }
    Ok(())
}
