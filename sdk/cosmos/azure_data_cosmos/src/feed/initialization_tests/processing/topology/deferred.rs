// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md

use super::super::shutdown::deferred::{controlled, in_lease, process, write_and_read};
use super::{
    body, entries, fixture, split, until, Arc, ChangeFeedMode, Fixture, Ordering, Result, Stage,
};
use crate::options::ChangeFeedCheckpointPolicy;
use azure_data_cosmos_driver::change_feed::ownership::test_support::settle_checkpoints;
use futures::FutureExt;
use serde_json::Value;
use std::{sync::atomic::AtomicBool, time::Duration};

#[tokio::test]
async fn deferred_canceling_a_not_applied_link_retry_wait_still_flushes_the_parent() -> Result<()> {
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
            let (fixture, store) = fixture(cosmos).await?;
            let base = azure_core::time::OffsetDateTime::now_utc();
            let (driver, clock, runtime) = controlled(&fixture, mode, base).await?;
            let driver = Arc::new(driver);
            let parent = entries(store.inner.as_ref(), &fixture.namespace)
                .await?
                .into_iter()
                .find(|entry| {
                    entry.id.starts_with("lease.")
                        && body(entry)["feed_range"]["range"]["min"] == ""
                })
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
            let durable = store
                .inner
                .read(&fixture.namespace, &parent.id)
                .await?
                .unwrap();
            let pending = in_lease(&fixture, &body(&parent), "pending-before-retry");
            process(
                write_and_read(&fixture, &driver, &pending).await?,
                mode,
                &pending,
                base + time::Duration::seconds(1),
            )
            .await?;
            settle_checkpoints(&runtime).await?;
            let release = store.hold_not_applied_link();
            split(&fixture).await?;
            let polling = driver.clone();
            let reading = tokio::spawn(async move {
                loop {
                    match polling.read_next_change_feed_batch().await {
                        Ok(batch) => {
                            if let Err(error) = batch.acknowledge(None).await {
                                return Err::<(), _>(error);
                            }
                        }
                        Err(error) => return Err(error),
                    }
                }
            });
            until(|| async { Ok(store.held.load(Ordering::SeqCst) == 1) }).await?;
            release.send(()).unwrap();
            until(|| async { Ok(clock.timers_due_in(Duration::from_millis(100)) >= 1) }).await?;
            driver.stop().await?;
            assert!(reading.await.unwrap().is_err());
            let flushed = store
                .inner
                .read(&fixture.namespace, &parent.id)
                .await?
                .unwrap();
            assert_ne!(
                body(&flushed)["continuation_token"],
                body(&durable)["continuation_token"]
            );
            assert!(body(&flushed)["pending_handoff_id"].is_null());
            assert!(body(&flushed)["owner"].is_null());
            assert!(store
                .events
                .lock()
                .unwrap()
                .iter()
                .all(|event| event.stage != Stage::Child));
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn deferred_split_settles_an_issued_checkpoint_before_journal_snapshotting() -> Result<()> {
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
            let (fixture, store) = fixture(cosmos).await?;
            let processor = fixture.processor_with_policy(
                mode,
                Duration::from_millis(10),
                ChangeFeedCheckpointPolicy::Deferred {
                    max_interval: Duration::from_nanos(1),
                },
            )?;
            processor.start().await?;
            fixture.ready().await?;
            let parent = entries(store.inner.as_ref(), &fixture.namespace)
                .await?
                .into_iter()
                .find(|entry| {
                    entry.id.starts_with("lease.")
                        && body(entry)["feed_range"]["range"]["min"] == ""
                })
                .unwrap();
            let baseline = in_lease(&fixture, &body(&parent), "baseline");
            fixture
                .source
                .create_item(&baseline.id, &baseline.id, &baseline, None)
                .await?;
            fixture.written_and_persisted(&[baseline]).await?;
            let baseline_checkpoints = store
                .checkpoints
                .lock()
                .unwrap()
                .iter()
                .filter(|event| event.id == parent.id)
                .count();
            let release = store.hold(Stage::Checkpoint, false);
            let issued = in_lease(&fixture, &body(&parent), "issued");
            fixture
                .source
                .create_item(&issued.id, &issued.id, &issued, None)
                .await?;
            until(|| async { Ok(store.held.load(Ordering::SeqCst) == 1) }).await?;
            let snapshot = body(
                &store
                    .inner
                    .read(&fixture.namespace, &parent.id)
                    .await?
                    .unwrap(),
            );
            let pending = in_lease(&fixture, &body(&parent), "pending-after-issued");
            fixture
                .source
                .create_item(&pending.id, &pending.id, &pending, None)
                .await?;
            accepted(&fixture, &processor, &pending).await?;
            let topology_seen = Arc::new(AtomicBool::new(false));
            let observed = topology_seen.clone();
            processor
                .processing_for_testing()
                .set_after_read_observer(Arc::new(move |_, _, result| {
                    if result.as_ref().is_err_and(|error| {
                        error.status().status_code() == azure_core::http::StatusCode::Gone
                    }) {
                        observed.store(true, Ordering::SeqCst);
                    }
                }));
            split(&fixture).await?;
            until(|| async { Ok(topology_seen.load(Ordering::SeqCst)) }).await?;
            assert!(store
                .events
                .lock()
                .unwrap()
                .iter()
                .all(|event| event.stage != Stage::Journal));
            release.send(()).unwrap();
            until(|| async {
                Ok(store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| event.stage == Stage::Fence))
            })
            .await?;
            let records = entries(store.inner.as_ref(), &fixture.namespace).await?;
            let journal = records
                .iter()
                .find(|entry| body(entry)["record_type"] == "handoff")
                .unwrap();
            assert_eq!(
                body(journal)["parent"]["continuation_token"],
                snapshot["continuation_token"]
            );
            assert_eq!(
                body(journal)["parent"]["processed_at"],
                snapshot["processed_at"]
            );
            until(|| async {
                Ok(fixture
                    .app
                    .delivered
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|entry| entry.current.as_ref() == Some(&pending))
                    .count()
                    >= 2)
            })
            .await?;
            processor.stop().await?;
            assert_eq!(store.checkpoints.lock().unwrap().iter().filter(|event| event.id == parent.id).count(), baseline_checkpoints + 1,
                "the issued write settles, but the handoff does not flush the newer pending parent position");
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

async fn accepted(
    fixture: &Fixture,
    processor: &super::super::Processor,
    expected: &super::super::Order,
) -> Result<()> {
    let seen = Arc::new(AtomicBool::new(false));
    let capture = seen.clone();
    let app = fixture.app.clone();
    let expected = expected.clone();
    processor
        .processing_for_testing()
        .set_before_read_observer(Arc::new(move |_| {
            if app
                .delivered
                .lock()
                .unwrap()
                .iter()
                .any(|entry| entry.current.as_ref() == Some(&expected))
            {
                capture.store(true, Ordering::SeqCst);
            }
            async {}.boxed()
        }));
    until(|| async { Ok(seen.load(Ordering::SeqCst)) }).await
}

#[tokio::test]
async fn deferred_split_inherits_only_persisted_progress_and_obeys_the_link_cancellation_boundary(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
            // None continues through the actual split; the others stop at existing handoff barriers.
            for boundary in [
                None,
                Some((Stage::Journal, false)),
                Some((Stage::Link, false)),
                Some((Stage::Link, true)),
                Some((Stage::Child, false)),
            ] {
                let (fixture, store) = fixture(cosmos).await?;
                let processor = fixture.processor_with_policy(
                    mode,
                    Duration::from_millis(10),
                    ChangeFeedCheckpointPolicy::deferred(),
                )?;
                processor.start().await?;
                fixture.ready().await?;
                let parent = entries(store.inner.as_ref(), &fixture.namespace)
                    .await?
                    .into_iter()
                    .find(|entry| {
                        entry.id.starts_with("lease.")
                            && body(entry)["feed_range"]["range"]["min"] == ""
                    })
                    .unwrap();
                let baseline = in_lease(&fixture, &body(&parent), "durable");
                fixture
                    .source
                    .create_item(&baseline.id, &baseline.id, &baseline, None)
                    .await?;
                fixture.written_and_persisted(&[baseline]).await?;
                let durable = store
                    .inner
                    .read(&fixture.namespace, &parent.id)
                    .await?
                    .unwrap();
                let pending = in_lease(&fixture, &body(&parent), "pending");
                fixture
                    .source
                    .create_item(&pending.id, &pending.id, &pending, None)
                    .await?;
                accepted(&fixture, &processor, &pending).await?;
                assert_eq!(
                    body(
                        &store
                            .inner
                            .read(&fixture.namespace, &parent.id)
                            .await?
                            .unwrap()
                    )["continuation_token"],
                    body(&durable)["continuation_token"]
                );
                let checkpoints = store
                    .checkpoints
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| event.stage == Stage::Checkpoint && event.id == parent.id)
                    .count();
                let release = match boundary {
                    Some((Stage::Link, false)) => store.hold_not_applied_link(),
                    Some((stage, unknown)) => store.hold(stage, unknown),
                    None => store.hold(Stage::Child, false),
                };
                split(&fixture).await?;
                until(|| async { Ok(store.held.load(Ordering::SeqCst) == 1) }).await?;
                let records = entries(store.inner.as_ref(), &fixture.namespace).await?;
                let journal = records
                    .iter()
                    .find(|entry| body(entry)["record_type"] == "handoff")
                    .unwrap();
                let manifest = body(journal);
                assert_eq!(
                    manifest["parent"]["continuation_token"],
                    body(&durable)["continuation_token"]
                );
                assert_eq!(
                    manifest["parent"]["processed_at"],
                    body(&durable)["processed_at"]
                );
                assert_eq!(
                    store
                        .checkpoints
                        .lock()
                        .unwrap()
                        .iter()
                        .filter(|event| event.stage == Stage::Checkpoint && event.id == parent.id)
                        .count(),
                    checkpoints,
                    "no split-triggered parent flush"
                );
                for child in records
                    .iter()
                    .filter(|entry| body(entry)["created_by_handoff_id"] == journal.id)
                {
                    let value = body(child);
                    let seed = manifest["children"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|seed| seed["id"] == child.id)
                        .unwrap();
                    assert_eq!(value["continuation_token"], seed["continuation_token"]);
                    assert_eq!(value["processed_at"], body(&durable)["processed_at"]);
                    assert!(value["owner"].is_null());
                }
                assert!(store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|event| event.stage != Stage::Acquire));
                if boundary.is_some() {
                    let mut stop = Box::pin(processor.stop());
                    assert!(futures::poll!(stop.as_mut()).is_pending());
                    release.send(()).unwrap();
                    let stopped = stop.await;
                    assert_eq!(stopped.is_err(), boundary == Some((Stage::Link, true)));
                    let parent = store
                        .inner
                        .read(&fixture.namespace, &parent.id)
                        .await?
                        .unwrap();
                    let linked = body(&parent)["pending_handoff_id"].is_string();
                    assert_eq!(
                        linked,
                        matches!(
                            boundary,
                            Some((Stage::Child, _)) | Some((Stage::Link, true))
                        )
                    );
                    if linked {
                        assert_eq!(
                            body(&parent)["continuation_token"],
                            body(&durable)["continuation_token"]
                        );
                        assert_eq!(
                            body(&parent)["processed_at"],
                            body(&durable)["processed_at"]
                        );
                    } else {
                        assert_ne!(
                            body(&parent)["continuation_token"],
                            body(&durable)["continuation_token"],
                            "before a committed link, stop must flush pending progress"
                        );
                    }
                    processor.start().await?;
                } else {
                    release.send(()).unwrap();
                }
                until(|| async {
                    let records = entries(store.inner.as_ref(), &fixture.namespace).await?;
                    Ok(
                        if boundary == Some((Stage::Journal, false))
                            || boundary == Some((Stage::Link, false))
                        {
                            records.iter().any(|entry| {
                                entry.id == parent.id
                                    && body(entry)["pending_handoff_id"].is_null()
                                    && body(entry)["owner"].is_string()
                            })
                        } else {
                            records
                                .iter()
                                .any(|entry| body(entry)["record_type"] == "retirement_fence")
                        },
                    )
                })
                .await?;
                until(|| async {
                    Ok(fixture
                        .app
                        .delivered
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|entry| entry.current.as_ref() == Some(&pending)))
                })
                .await?;
                let active = entries(store.inner.as_ref(), &fixture.namespace)
                    .await?
                    .into_iter()
                    .filter(|entry| {
                        body(entry)["record_type"] == "lease"
                            && body(entry)["pending_handoff_id"].is_null()
                    })
                    .collect::<Vec<_>>();
                let mut expected = Vec::new();
                for leaf in active {
                    let item =
                        in_lease(&fixture, &body(&leaf), &format!("post-{}", expected.len()));
                    fixture
                        .source
                        .create_item(&item.id, &item.id, &item, None)
                        .await?;
                    accepted(&fixture, &processor, &item).await?;
                    expected.push(item);
                }
                processor.stop().await?;
                fixture.written_and_persisted(&expected).await?;
                let deliveries = fixture.app.delivered.lock().unwrap().clone();
                let replay = deliveries
                    .iter()
                    .filter(|entry| entry.current.as_ref() == Some(&pending))
                    .count()
                    - 1;
                eprintln!("Deferred split: cosmos={cosmos},mode={mode:?},boundary={boundary:?},pending_replays={replay}");
                if boundary.is_none()
                    || matches!(
                        boundary,
                        Some((Stage::Child, _)) | Some((Stage::Link, true))
                    )
                {
                    assert!(
                        replay >= 1,
                        "unsaved immutable parent item must replay through children"
                    );
                }
                if mode == ChangeFeedMode::AllVersionsAndDeletes {
                    for delivery in deliveries.iter().filter(|entry| entry.current.is_some()) {
                        let metadata = delivery.metadata.as_ref().unwrap();
                        assert_eq!(
                            metadata.operation_type(),
                            Some(crate::models::ChangeFeedOperationType::Create)
                        );
                        assert!(
                            metadata.lsn().is_none(),
                            "local create-only metadata contract"
                        );
                        let timestamp = metadata
                            .conflict_resolution_timestamp()
                            .expect("local _ts-derived timestamp")
                            .as_secs();
                        assert!(
                            i128::from(timestamp)
                                >= i128::from(delivery.completed_at.unix_timestamp()) - 30
                        );
                        assert!(
                            i128::from(timestamp)
                                <= i128::from(delivery.completed_at.unix_timestamp()) + 2
                        );
                    }
                }
                let records = entries(store.inner.as_ref(), &fixture.namespace).await?;
                assert!(records
                    .iter()
                    .filter(|entry| body(entry)["record_type"] == "lease")
                    .all(|entry| body(entry)["owner"] == Value::Null));
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}
