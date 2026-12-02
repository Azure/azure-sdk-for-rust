// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md

use super::super::{handle, Order};
use super::{
    body, entries, fixture, until, Arc, BarrierStore, ChangeFeedDriverProcessor, ChangeFeedMode,
    ChangeFeedProcessingOptions, Fixture, NonZeroU32, Outcome, OwnershipTestClock, Phase, Result,
    WorkloadFeedMode, MODES,
};
use crate::{
    feed::ChangeFeedProcessorContext,
    models::{ChangeFeedItem, ChangeFeedOperationType},
    options::{ChangeFeedCheckpointPolicy, ChangeFeedStartFrom, MaxItemCountHint},
};
use azure_core::time::OffsetDateTime;
use azure_data_cosmos_driver::{
    change_feed::{
        ownership::{test_support::settle_checkpoints, LeaseOwnershipRuntime},
        processing::ChangeFeedBatch,
    },
    models::{FeedRange, PartitionKey},
};
use futures::channel::oneshot;
use serde_json::Value;
use std::{sync::atomic::Ordering, time::Duration};

const INTERVAL: Duration = Duration::from_secs(30);

mod faults;

fn modes() -> Vec<ChangeFeedMode> {
    if std::env::var("AZURE_COSMOS_CFP_LIVE").as_deref() == Ok("1") {
        vec![ChangeFeedMode::AllVersionsAndDeletes]
    } else {
        MODES.to_vec()
    }
}

pub(in crate::feed::initialization_tests::processing) async fn controlled(
    fixture: &Fixture,
    mode: ChangeFeedMode,
    at: OffsetDateTime,
) -> Result<(
    ChangeFeedDriverProcessor,
    Arc<OwnershipTestClock>,
    Arc<LeaseOwnershipRuntime>,
)> {
    let init = fixture.driver_processor(mode, Duration::ZERO).await?;
    init.stop().await?;
    let feed_mode = match mode {
        ChangeFeedMode::LatestVersion => WorkloadFeedMode::LatestVersion,
        ChangeFeedMode::AllVersionsAndDeletes => WorkloadFeedMode::AllVersionsAndDeletes,
    };
    let (source, container) = fixture.source.change_feed_source();
    let prime_clock = OwnershipTestClock::new(at - time::Duration::try_from(INTERVAL).unwrap());
    let prime_ownership = Arc::new(
        prime_clock
            .start_with_mode(
                fixture.store.clone(),
                &fixture.namespace,
                "worker",
                feed_mode,
            )
            .await?,
    );
    let primer = ChangeFeedDriverProcessor::new(
        source.clone(),
        container.clone(),
        prime_ownership,
        ChangeFeedProcessingOptions {
            mode: feed_mode,
            start: ChangeFeedStartFrom::Now,
            idle_delay: Duration::ZERO,
            max_item_count: MaxItemCountHint::Limit(NonZeroU32::new(1).unwrap()),
        },
    )?;
    fixture.prime_driver(&primer).await?;
    primer.stop().await?;
    let clock = OwnershipTestClock::new(at);
    let ownership = Arc::new(
        clock
            .start_with_mode(
                fixture.store.clone(),
                &fixture.namespace,
                "worker",
                feed_mode,
            )
            .await?,
    );
    let processor = ChangeFeedDriverProcessor::new(
        source,
        container,
        ownership.clone(),
        ChangeFeedProcessingOptions {
            mode: feed_mode,
            start: ChangeFeedStartFrom::Now,
            idle_delay: Duration::ZERO,
            max_item_count: MaxItemCountHint::Limit(NonZeroU32::new(1).unwrap()),
        },
    )?
    .with_deferred_persistence(INTERVAL)?;
    Ok((processor, clock, ownership))
}

pub(in crate::feed::initialization_tests::processing) fn in_lease(
    fixture: &Fixture,
    lease: &Value,
    suffix: &str,
) -> Order {
    let (_, source) = fixture.source.change_feed_source();
    let min = lease["feed_range"]["range"]["min"].as_str().unwrap();
    let max = lease["feed_range"]["range"]["max"].as_str().unwrap();
    for index in 0..10000 {
        let order = fixture.order(&format!("{suffix}-{index}"), index);
        let point = FeedRange::for_partition(
            PartitionKey::from(order.id.clone()),
            source.partition_key_definition(),
        );
        let epk = point.min_inclusive().to_string();
        if epk.as_str() >= min && epk.as_str() < max {
            return order;
        }
    }
    panic!("no key in fixture lease")
}

pub(in crate::feed::initialization_tests::processing) async fn write_and_read(
    fixture: &Fixture,
    driver: &ChangeFeedDriverProcessor,
    expected: &Order,
) -> Result<ChangeFeedBatch> {
    fixture
        .source
        .create_item(&expected.id, &expected.id, expected, None)
        .await?;
    tokio::time::timeout(
        Duration::from_secs(20),
        driver.read_next_change_feed_batch(),
    )
    .await
    .map_err(|_| super::test_error("Deferred read deadline"))?
}

pub(in crate::feed::initialization_tests::processing) async fn process(
    batch: ChangeFeedBatch,
    mode: ChangeFeedMode,
    expected: &Order,
    at: OffsetDateTime,
) -> Result<()> {
    let response =
        crate::driver_bridge::driver_response_to_cosmos_response(batch.response().clone());
    let diagnostics = response.diagnostics();
    let changes = crate::feed::change_feed_iterator::deserialize_change_feed_items::<
        ChangeFeedItem<Order>,
    >(response)?;
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].current(), Some(expected));
    if mode == ChangeFeedMode::AllVersionsAndDeletes {
        let metadata = changes[0].metadata().expect("AVAD metadata");
        assert_eq!(
            metadata.operation_type(),
            Some(ChangeFeedOperationType::Create)
        );
        // The local create-only backend supplies _ts-derived crts, but no LSN.
        let live = std::env::var("AZURE_COSMOS_CFP_LIVE").as_deref() == Ok("1");
        assert_eq!(metadata.lsn().is_some(), live);
        let timestamp = metadata
            .conflict_resolution_timestamp()
            .expect("create timestamp");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        assert!(timestamp >= now.saturating_sub(Duration::from_secs(30)));
        assert!(timestamp <= now + Duration::from_secs(2));
        assert!(metadata.previous_image_lsn().is_none());
        assert_ne!(metadata.time_to_live_expired(), Some(true));
        assert!(changes[0].previous().is_none());
    }
    let context = ChangeFeedProcessorContext::for_testing(batch.lease_id().await, diagnostics);
    handle(context, changes).await?;
    batch.acknowledge(Some(at)).await
}

fn checkpoints(store: &BarrierStore, id: &str) -> usize {
    store
        .observations
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|call| {
            call.id == id && matches!(call.phase, Phase::Checkpoint | Phase::EmptyCheckpoint)
        })
        .count()
}

async fn saved(fixture: &Fixture, id: &str) -> Result<Value> {
    Ok(body(
        &fixture.store.read(&fixture.namespace, id).await?.unwrap(),
    ))
}

#[tokio::test]
async fn deferred_processes_now_and_preserves_newer_acknowledgment_during_an_older_write(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in modes() {
            for stop_inflight in [false, true] {
                let (fixture, store) = fixture(cosmos).await?;
                let base = OffsetDateTime::now_utc();
                let (driver, clock, runtime) = controlled(&fixture, mode, base).await?;
                let lease = entries(fixture.store.as_ref(), &fixture.namespace)
                    .await?
                    .into_iter()
                    .find(|entry| entry.id.starts_with("lease."))
                    .unwrap();
                let id = lease.id;
                let bounds = body(&fixture.store.read(&fixture.namespace, &id).await?.unwrap());
                let c1 = in_lease(&fixture, &bounds, "c1");
                let batch = write_and_read(&fixture, &driver, &c1).await?;
                process(batch, mode, &c1, base).await?;
                settle_checkpoints(&runtime).await?;
                let initial = saved(&fixture, &id).await?;
                let count = checkpoints(&store, &id);
                for index in 2..=3 {
                    let item = in_lease(&fixture, &bounds, &format!("c{index}"));
                    let batch = write_and_read(&fixture, &driver, &item).await?;
                    process(batch, mode, &item, base + time::Duration::seconds(index)).await?;
                    settle_checkpoints(&runtime).await?;
                }
                assert_eq!(checkpoints(&store, &id), count);
                assert_eq!(
                    saved(&fixture, &id).await?["continuation_token"],
                    initial["continuation_token"]
                );
                let leases = entries(fixture.store.as_ref(), &fixture.namespace)
                    .await?
                    .iter()
                    .filter(|entry| entry.id.starts_with("lease."))
                    .count();
                until(|| async { Ok(clock.timers_due_in(Duration::from_secs(10)) == leases) })
                    .await?;
                clock.advance(Duration::from_secs(10));
                until(|| async { Ok(store.count(Phase::Renew) >= leases) }).await?;
                let heartbeat = saved(&fixture, &id).await?;
                assert_eq!(heartbeat["processed_at"], initial["processed_at"]);
                assert_eq!(
                    heartbeat["continuation_token"],
                    initial["continuation_token"]
                );
                clock.adjust_utc(time::Duration::seconds(20));
                let release = store.hold_for(Phase::Checkpoint, &id, Outcome::Confirm);
                let c4 = in_lease(&fixture, &bounds, "c4");
                process(
                    write_and_read(&fixture, &driver, &c4).await?,
                    mode,
                    &c4,
                    base + time::Duration::seconds(4),
                )
                .await?;
                store.held().await?;
                let c4_call = store.held_call();
                let c5 = in_lease(&fixture, &bounds, "c5");
                // This must not wait on the C4 provider response or retain C4's payload.
                tokio::time::timeout(Duration::from_secs(5), async {
                    process(
                        write_and_read(&fixture, &driver, &c5).await?,
                        mode,
                        &c5,
                        base + time::Duration::seconds(5),
                    )
                    .await
                })
                .await
                .expect("new progress must be accepted during checkpoint I/O")?;
                assert_eq!(checkpoints(&store, &id), count + 1);
                let mut stop = if stop_inflight {
                    Some(Box::pin(driver.stop()))
                } else {
                    None
                };
                if let Some(stop) = stop.as_mut() {
                    assert!(futures::poll!(stop.as_mut()).is_pending());
                }
                release.send(()).unwrap();
                if let Some(stop) = stop {
                    stop.await?;
                    assert_eq!(
                        checkpoints(&store, &id),
                        count + 2,
                        "C4 completion cannot satisfy the newer accepted C5 stop target"
                    );
                    assert_ne!(
                        saved(&fixture, &id).await?["continuation_token"],
                        c4_call.value["continuation_token"]
                    );
                    fixture.cleanup().await?;
                    continue;
                }
                settle_checkpoints(&runtime).await?;
                let durable = saved(&fixture, &id).await?;
                assert_eq!(
                    durable["continuation_token"],
                    c4_call.value["continuation_token"]
                );
                assert_eq!(durable["processed_at"], c4_call.value["processed_at"]);
                assert_eq!(durable["last_heartbeat_at"], heartbeat["last_heartbeat_at"]);
                clock.adjust_utc(time::Duration::seconds(4));
                let c6 = in_lease(&fixture, &bounds, "c6");
                process(
                    write_and_read(&fixture, &driver, &c6).await?,
                    mode,
                    &c6,
                    base + time::Duration::seconds(6),
                )
                .await?;
                settle_checkpoints(&runtime).await?;
                assert_eq!(
                    checkpoints(&store, &id),
                    count + 2,
                    "gate uses persisted C4 completion, not write-confirmation time or pending C5"
                );
                driver.stop().await?;
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn deferred_stop_flushes_only_accepted_progress_and_tracks_dropped_stop_waits() -> Result<()>
{
    for cosmos in [false, true] {
        for mode in modes() {
            let (fixture, store) = fixture(cosmos).await?;
            let processor = fixture.processor_with_policy(
                mode,
                Duration::from_millis(10),
                ChangeFeedCheckpointPolicy::deferred(),
            )?;
            processor.start().await?;
            fixture.ready().await?;
            let lease = entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .into_iter()
                .find(|entry| {
                    entry.id.starts_with("lease.") && body(entry)["processed_at"].is_string()
                })
                .unwrap();
            let accepted = in_lease(&fixture, &body(&lease), "accepted");
            fixture
                .source
                .create_item(&accepted.id, &accepted.id, &accepted, None)
                .await?;
            until(|| async {
                Ok(fixture
                    .app
                    .delivered
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|entry| entry.current.as_ref() == Some(&accepted)))
            })
            .await?;
            let (send, wait) = oneshot::channel();
            *fixture.app.pause.lock().unwrap() = Some(wait);
            let unfinished = in_lease(&fixture, &body(&lease), "unfinished");
            let entered = fixture.app.entered.load(Ordering::SeqCst);
            fixture
                .source
                .create_item(&unfinished.id, &unfinished.id, &unfinished, None)
                .await?;
            until(|| async { Ok(fixture.app.entered.load(Ordering::SeqCst) > entered) }).await?;
            let release = store.hold_for(Phase::Checkpoint, &lease.id, Outcome::Confirm);
            let mut stop = Box::pin(processor.stop());
            assert!(futures::poll!(stop.as_mut()).is_pending());
            store.held().await?;
            assert!(store
                .observations
                .lock()
                .unwrap()
                .calls
                .iter()
                .all(|call| call.phase != Phase::Release || call.id != lease.id));
            let call = store.held_call();
            assert_ne!(
                call.value["continuation_token"],
                body(&lease)["continuation_token"]
            );
            drop(stop);
            release.send(()).unwrap();
            processor.stop().await?;
            drop(send);
            let stored = saved(&fixture, &lease.id).await?;
            assert_eq!(
                stored["continuation_token"],
                call.value["continuation_token"]
            );
            assert_eq!(stored["processed_at"], call.value["processed_at"]);
            assert!(stored["owner"].is_null());
            let releases = store.count(Phase::Release);
            processor.stop().await?;
            assert_eq!(store.count(Phase::Release), releases);
            drop(processor);
            let restarted = fixture.processor(mode)?;
            restarted.start().await?;
            fixture.written_and_persisted(&[unfinished]).await?;
            restarted.stop().await?;
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn deferred_checkpoint_gate_uses_null_utc_boundaries_empty_pages_and_changed_progress(
) -> Result<()> {
    for cosmos in [false, true] {
        let (fixture, store) = fixture(cosmos).await?;
        let null = fixture
            .driver_processor(ChangeFeedMode::LatestVersion, Duration::ZERO)
            .await?
            .with_deferred_persistence(INTERVAL)?;
        Fixture::drive_not_modified_polls(&null, 1).await?;
        until(|| async {
            Ok(entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .iter()
                .any(|entry| {
                    entry.id.starts_with("lease.") && body(entry)["continuation_token"].is_string()
                }))
        })
        .await?;
        let null_id = entries(fixture.store.as_ref(), &fixture.namespace)
            .await?
            .into_iter()
            .find(|entry| {
                entry.id.starts_with("lease.") && body(entry)["continuation_token"].is_string()
            })
            .unwrap()
            .id;
        null.stop().await?;
        let empty = saved(&fixture, &null_id).await?;
        assert!(empty["continuation_token"].is_string());
        assert!(empty["processed_at"].is_string());
        assert_eq!(
            store.count(Phase::Checkpoint),
            1,
            "changed empty progress with null baseline is immediately eligible and sets processed_at"
        );
        let base = OffsetDateTime::now_utc();
        let mode = ChangeFeedMode::LatestVersion;
        let (driver, clock, runtime) = controlled(&fixture, mode, base).await?;
        let lease = entries(fixture.store.as_ref(), &fixture.namespace)
            .await?
            .into_iter()
            .find(|entry| entry.id.starts_with("lease."))
            .unwrap();
        let bounds = body(&lease);
        let item = in_lease(&fixture, &bounds, "null-baseline");
        process(
            write_and_read(&fixture, &driver, &item).await?,
            mode,
            &item,
            base,
        )
        .await?;
        settle_checkpoints(&runtime).await?;
        let initial_count = checkpoints(&store, &lease.id);
        let mut previous = 0;
        for (elapsed, due) in [(-1, false), (29, false)] {
            clock.adjust_utc(time::Duration::seconds(elapsed - previous));
            previous = elapsed;
            let item = in_lease(&fixture, &bounds, &format!("at-{elapsed}"));
            // The empty page must carry the pending callback timestamp, not its own time.
            process(
                write_and_read(&fixture, &driver, &item).await?,
                mode,
                &item,
                base + time::Duration::seconds(i64::from(elapsed > 0)),
            )
            .await?;
            settle_checkpoints(&runtime).await?;
            assert_eq!(
                checkpoints(&store, &lease.id),
                initial_count + usize::from(due)
            );
        }
        clock.adjust_utc(time::Duration::seconds(1));
        Fixture::drive_not_modified_polls(&driver, 4).await?;
        settle_checkpoints(&runtime).await?;
        assert_eq!(
            checkpoints(&store, &lease.id),
            initial_count + 1,
            "empty page at the boundary persists pending safe progress"
        );
        let count = checkpoints(&store, &lease.id);
        clock.adjust_utc(time::Duration::seconds(1));
        Fixture::drive_not_modified_polls(&driver, 4).await?;
        settle_checkpoints(&runtime).await?;
        assert_eq!(
            checkpoints(&store, &lease.id),
            count,
            "unchanged safe progress never writes even when due"
        );
        assert_eq!(
            saved(&fixture, &lease.id).await?["processed_at"],
            serde_json::to_value(
                (base + time::Duration::seconds(1))
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap()
            )?
        );
        clock.adjust_utc(time::Duration::seconds(-60));
        let pending = in_lease(&fixture, &bounds, "backwards-stop");
        process(
            write_and_read(&fixture, &driver, &pending).await?,
            mode,
            &pending,
            base,
        )
        .await?;
        settle_checkpoints(&runtime).await?;
        assert_eq!(checkpoints(&store, &lease.id), count);
        driver.stop().await?;
        assert_eq!(
            checkpoints(&store, &lease.id),
            count + 1,
            "stop bypasses a backwards UTC gate"
        );
        fixture.cleanup().await?;
    }
    Ok(())
}
