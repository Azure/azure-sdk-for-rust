// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md

use super::super::processing::{CheckpointStore, Order, APPLICATIONS};
use super::{
    body, controlled, entries, fixture, in_lease, modes, process, saved, settle_checkpoints, until,
    write_and_read, Arc, Duration, Fixture, OffsetDateTime, Ordering, Outcome, Phase, Result,
};
use crate::{
    feed::{ChangeFeedProcessorBuilder, ChangeFeedProcessorContext},
    models::ChangeFeedItem,
    options::{ChangeFeedCheckpointPolicy, LeaseStoreOptions},
};
use futures::{channel::oneshot, future::BoxFuture, FutureExt};
use std::sync::Mutex;

#[derive(serde::Deserialize)]
struct Droppable {
    #[serde(flatten)]
    order: Order,
}
impl Drop for Droppable {
    fn drop(&mut self) {
        let run = self.order.run.as_ref().unwrap();
        let apps = APPLICATIONS.get().unwrap().lock().unwrap();
        apps[run].dropped_payloads.fetch_add(1, Ordering::SeqCst);
    }
}
fn drop_payload(
    _context: ChangeFeedProcessorContext,
    changes: Vec<ChangeFeedItem<Droppable>>,
) -> BoxFuture<'static, Result<()>> {
    async move {
        drop(changes);
        Ok(())
    }
    .boxed()
}

#[tokio::test]
async fn deferred_completed_payloads_are_disposed_while_persistence_is_pending() -> Result<()> {
    for cosmos in [false, true] {
        for mode in modes() {
            let capture = Arc::new(Mutex::new(None));
            let output = capture.clone();
            let fixture = Fixture::with_store(cosmos, Vec::new(), move |inner| {
                let store = CheckpointStore::new(inner, false);
                *output.lock().unwrap() = Some(store.clone());
                store
            })
            .await?;
            let store = capture.lock().unwrap().take().unwrap();
            let processor = ChangeFeedProcessorBuilder::new(
                mode,
                fixture.source.clone(),
                LeaseStoreOptions::DriverConfigured,
                &fixture.run,
                "worker",
                drop_payload,
            )
            .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Deferred {
                max_interval: Duration::from_nanos(1),
            })
            .with_feed_poll_delay(Duration::from_millis(10))
            .build()?;
            processor.start().await?;
            fixture.ready().await?;
            let parent = entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .into_iter()
                .find(|entry| !entry.id.starts_with('.'))
                .unwrap();
            let (release, wait) = oneshot::channel();
            *store.hold.lock().unwrap() = Some(wait);
            let first = in_lease(&fixture, &body(&parent), "first");
            fixture
                .source
                .create_item(&first.id, &first.id, &first, None)
                .await?;
            until(|| async { Ok(store.entered.load(Ordering::SeqCst) == 1) }).await?;
            assert_eq!(fixture.app.dropped_payloads.load(Ordering::SeqCst), 1);
            let second = in_lease(&fixture, &body(&parent), "second");
            fixture
                .source
                .create_item(&second.id, &second.id, &second, None)
                .await?;
            until(|| async { Ok(fixture.app.dropped_payloads.load(Ordering::SeqCst) == 2) })
                .await?;
            let mut stop = Box::pin(processor.stop());
            assert!(futures::poll!(stop.as_mut()).is_pending());
            release.send(()).unwrap();
            stop.await?;
            assert_eq!(fixture.app.dropped_payloads.load(Ordering::SeqCst), 2);
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn deferred_acknowledgment_admission_is_ordered_with_cancellation() -> Result<()> {
    for cosmos in [false, true] {
        for mode in modes() {
            for cancellation_first in [false, true] {
                let (fixture, store) = fixture(cosmos).await?;
                let base = OffsetDateTime::now_utc();
                let (driver, _clock, runtime) = controlled(&fixture, mode, base).await?;
                let parent = entries(fixture.store.as_ref(), &fixture.namespace)
                    .await?
                    .into_iter()
                    .find(|entry| !entry.id.starts_with('.'))
                    .unwrap();
                let baseline = in_lease(&fixture, &body(&parent), "baseline");
                process(
                    write_and_read(&fixture, &driver, &baseline).await?,
                    mode,
                    &baseline,
                    base,
                )
                .await?;
                settle_checkpoints(&runtime).await?;
                let durable = saved(&fixture, &parent.id).await?;
                let count = store.count(Phase::Checkpoint);
                let item = in_lease(&fixture, &body(&parent), "race");
                let batch = write_and_read(&fixture, &driver, &item).await?;
                let acknowledgment = batch.acknowledge(Some(base + time::Duration::seconds(1)));
                if cancellation_first {
                    driver.stop_processing();
                    assert!(acknowledgment.await.is_err());
                } else {
                    acknowledgment.await?;
                    driver.stop_processing();
                }
                driver.stop().await?;
                assert_eq!(
                    store.count(Phase::Checkpoint),
                    count + usize::from(!cancellation_first)
                );
                assert_eq!(
                    saved(&fixture, &parent.id).await?["continuation_token"]
                        == durable["continuation_token"],
                    cancellation_first
                );
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn deferred_stop_retries_only_known_not_applied_and_never_releases_uncertain_authority(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in modes() {
            for case in ["retry", "exhaustion", "unknown", "conflict"] {
                let capture = Arc::new(Mutex::new(None));
                let output = capture.clone();
                let fixture = Fixture::with_store(cosmos, Vec::new(), move |inner| {
                    let store = CheckpointStore::new(inner, case == "unknown");
                    *output.lock().unwrap() = Some(store.clone());
                    store
                })
                .await?;
                let store = capture.lock().unwrap().take().unwrap();
                let base = OffsetDateTime::now_utc();
                let (driver, clock, runtime) = controlled(&fixture, mode, base).await?;
                let parent = entries(fixture.store.as_ref(), &fixture.namespace)
                    .await?
                    .into_iter()
                    .find(|entry| !entry.id.starts_with('.'))
                    .unwrap();
                let c1 = in_lease(&fixture, &body(&parent), "durable");
                process(
                    write_and_read(&fixture, &driver, &c1).await?,
                    mode,
                    &c1,
                    base,
                )
                .await?;
                settle_checkpoints(&runtime).await?;
                let durable = saved(&fixture, &parent.id).await?;
                let c2 = in_lease(&fixture, &body(&parent), "pending");
                process(
                    write_and_read(&fixture, &driver, &c2).await?,
                    mode,
                    &c2,
                    base + time::Duration::seconds(1),
                )
                .await?;
                settle_checkpoints(&runtime).await?;
                store.attempts.lock().unwrap().clear();
                store.replacements.store(0, Ordering::SeqCst);
                store.retriable.store(true, Ordering::SeqCst);
                let failures = match case {
                    "retry" => 5,
                    "exhaustion" => 6,
                    "unknown" => 1,
                    _ => 0,
                };
                store.fault_count.store(failures, Ordering::SeqCst);
                if case == "conflict" {
                    let current = store
                        .inner
                        .read(&fixture.namespace, &parent.id)
                        .await?
                        .unwrap();
                    let mut replacement = body(&current);
                    replacement["owner"] = serde_json::json!("replacement-worker");
                    store
                        .inner
                        .replace(
                            &fixture.namespace,
                            &parent.id,
                            &current.version,
                            serde_json::to_vec(&replacement)?,
                        )
                        .await?;
                }
                let mut stopped = Box::pin(driver.stop());
                assert!(futures::poll!(stopped.as_mut()).is_pending());
                if case == "retry" || case == "exhaustion" {
                    for attempt in 0..5 {
                        let delay = Duration::from_millis(100 << attempt);
                        until(|| async { Ok(clock.timers_due_in(delay) >= 1) }).await?;
                        clock.advance_monotonic(delay);
                    }
                }
                assert_eq!(stopped.await.is_ok(), case == "retry");
                let attempts = store.attempts.lock().unwrap().clone();
                assert_eq!(
                    attempts.len(),
                    if case == "retry" || case == "exhaustion" {
                        6
                    } else {
                        1
                    }
                );
                assert!(
                    attempts.iter().all(|attempt| attempt == &attempts[0]),
                    "retries retain version and processing timestamp"
                );
                let records = entries(store.inner.as_ref(), &fixture.namespace).await?;
                let target = records.iter().find(|entry| entry.id == parent.id).unwrap();
                assert_eq!(
                    body(target)["owner"].is_null(),
                    case == "retry" || case == "exhaustion"
                );
                if case == "exhaustion" || case == "conflict" {
                    assert_eq!(
                        body(target)["continuation_token"],
                        durable["continuation_token"]
                    );
                } else {
                    assert_ne!(
                        body(target)["continuation_token"],
                        durable["continuation_token"]
                    );
                }
                assert!(
                    records
                        .iter()
                        .filter(|entry| !entry.id.starts_with('.') && entry.id != parent.id)
                        .all(|entry| body(entry)["owner"].is_null()),
                    "other leases clean up independently"
                );
                assert_eq!(driver.stop().await.is_ok(), case == "retry");
                assert_eq!(
                    store.attempts.lock().unwrap().len(),
                    attempts.len(),
                    "repeated stop must not reset an exhausted checkpoint budget"
                );
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn deferred_drain_waits_for_confirmed_renewal_and_preserves_its_version() -> Result<()> {
    for cosmos in [false, true] {
        for mode in modes() {
            let (fixture, store) = fixture(cosmos).await?;
            let base = OffsetDateTime::now_utc();
            let (driver, clock, runtime) = controlled(&fixture, mode, base).await?;
            let parent = entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .into_iter()
                .find(|entry| !entry.id.starts_with('.'))
                .unwrap();
            let baseline = in_lease(&fixture, &body(&parent), "durable");
            process(
                write_and_read(&fixture, &driver, &baseline).await?,
                mode,
                &baseline,
                base,
            )
            .await?;
            settle_checkpoints(&runtime).await?;
            let leases = entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .iter()
                .filter(|entry| !entry.id.starts_with('.'))
                .count();
            until(|| async { Ok(clock.timers_due_in(Duration::from_secs(10)) == leases) }).await?;
            let release = store.hold_for(Phase::Renew, &parent.id, Outcome::Confirm);
            clock.advance(Duration::from_secs(10));
            store.held().await?;
            let renewal = store.held_call();
            let pending = in_lease(&fixture, &body(&parent), "ack-during-renewal");
            process(
                write_and_read(&fixture, &driver, &pending).await?,
                mode,
                &pending,
                base + time::Duration::seconds(1),
            )
            .await?;
            let mut stopped = Box::pin(driver.stop());
            assert!(futures::poll!(stopped.as_mut()).is_pending());
            until(|| async {
                Ok(entries(fixture.store.as_ref(), &fixture.namespace)
                    .await?
                    .iter()
                    .filter(|entry| !entry.id.starts_with('.') && entry.id != parent.id)
                    .all(|entry| body(entry)["owner"].is_null()))
            })
            .await?;
            release.send(()).unwrap();
            stopped.await?;
            {
                let calls = store.observations.lock().unwrap();
                let flushed = calls
                    .calls
                    .iter()
                    .rev()
                    .find(|call| call.id == parent.id && call.phase == Phase::Checkpoint)
                    .unwrap();
                assert_ne!(flushed.version, renewal.version);
                assert_eq!(
                    flushed.value["last_heartbeat_at"],
                    renewal.value["last_heartbeat_at"]
                );
                assert!(calls.peak.values().all(|peak| *peak == 1));
            }
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn deferred_transient_not_applied_does_not_poison_lease_and_recovers() -> Result<()> {
    let capture = Arc::new(Mutex::new(None));
    let output = capture.clone();
    let fixture = Fixture::with_store(false, Vec::new(), move |inner| {
        let store = CheckpointStore::new(inner, false);
        *output.lock().unwrap() = Some(store.clone());
        store
    })
    .await?;
    let store = capture.lock().unwrap().take().unwrap();
    let base = OffsetDateTime::now_utc();
    let mode = crate::options::ChangeFeedMode::LatestVersion;
    let (driver, clock, runtime) = controlled(&fixture, mode, base).await?;
    let lease = entries(fixture.store.as_ref(), &fixture.namespace)
        .await?
        .into_iter()
        .find(|entry| !entry.id.starts_with('.'))
        .unwrap();
    let bounds = body(&lease);

    // First item establishes a durable baseline checkpoint.
    let c1 = in_lease(&fixture, &bounds, "baseline");
    process(
        write_and_read(&fixture, &driver, &c1).await?,
        mode,
        &c1,
        base,
    )
    .await?;
    settle_checkpoints(&runtime).await?;
    let baseline = saved(&fixture, &lease.id).await?;

    // Advance past the Deferred interval and force a transient NotApplied failure (6 retries).
    clock.adjust_utc(time::Duration::seconds(31));
    store.retriable.store(true, Ordering::SeqCst);
    store.fault_count.store(6, Ordering::SeqCst);
    let c2 = in_lease(&fixture, &bounds, "transient-fail");
    process(
        write_and_read(&fixture, &driver, &c2).await?,
        mode,
        &c2,
        base + time::Duration::seconds(1),
    )
    .await?;
    for attempt in 0..5 {
        let delay = Duration::from_millis(100 << attempt);
        until(|| async { Ok(clock.timers_due_in(delay) >= 1) }).await?;
        clock.advance_monotonic(delay);
    }
    assert!(
        settle_checkpoints(&runtime).await.is_err(),
        "exhausted transient Deferred write should report its failure from the background task"
    );
    assert_eq!(
        saved(&fixture, &lease.id).await?["continuation_token"],
        baseline["continuation_token"]
    );

    // Fault clears: the lease must NOT be permanently poisoned — the next batch must process
    // and persist cleanly, and stop must flush cleanly.
    store.fault_count.store(0, Ordering::SeqCst);
    let c3 = in_lease(&fixture, &bounds, "recovered");
    process(
        write_and_read(&fixture, &driver, &c3).await?,
        mode,
        &c3,
        base + time::Duration::seconds(2),
    )
    .await?;
    settle_checkpoints(&runtime).await?;
    assert_ne!(
        saved(&fixture, &lease.id).await?["continuation_token"],
        baseline["continuation_token"]
    );

    driver.stop().await?;
    fixture.cleanup().await?;
    Ok(())
}
