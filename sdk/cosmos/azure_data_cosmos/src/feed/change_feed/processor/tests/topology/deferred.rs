// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md

use super::{body, entries, fixture, split, until, ChangeFeedMode, Fixture, Result, Stage};
use crate::{
    feed::change_feed::processor::tests::deferred::in_lease, options::ChangeFeedCheckpointPolicy,
};
use futures::FutureExt;
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

#[tokio::test]
async fn deferred_split_settles_an_issued_checkpoint_before_child_creation() -> Result<()> {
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
                    !entry.id.starts_with('.') && body(entry)["feed_range"]["Range"]["min"] == ""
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
                .all(|event| event.stage != Stage::Child));
            release.send(()).unwrap();
            until(|| async {
                Ok(store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| event.stage == Stage::Delete))
            })
            .await?;
            let child_events: Vec<_> = store
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| event.stage == Stage::Child)
                .cloned()
                .collect();
            assert_eq!(child_events.len(), 2);
            for child in &child_events {
                assert_eq!(child.payload["processed_at"], snapshot["processed_at"]);
            }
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
            assert_eq!(
                store
                    .checkpoints
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| event.id == parent.id)
                    .count(),
                baseline_checkpoints + 1,
                "the issued write settles, but the split does not flush the newer pending parent position"
            );
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

async fn accepted(
    fixture: &Fixture,
    processor: &super::super::processing::Processor,
    expected: &super::super::processing::Order,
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
async fn deferred_split_inherits_only_persisted_progress_and_resumes_after_cancellation(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
            for cancel_during_child in [false, true] {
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
                        !entry.id.starts_with('.')
                            && body(entry)["feed_range"]["Range"]["min"] == ""
                    })
                    .unwrap();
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
                let release = store.hold(Stage::Child, false);
                split(&fixture).await?;
                until(|| async { Ok(store.held.load(Ordering::SeqCst) == 1) }).await?;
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
                let created_children: Vec<_> = store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| event.stage == Stage::Child)
                    .cloned()
                    .collect();
                assert!(!created_children.is_empty());
                for child in &created_children {
                    assert_eq!(
                        child.payload["processed_at"],
                        body(&durable)["processed_at"]
                    );
                    assert!(child.payload["owner"].is_null());
                }
                if cancel_during_child {
                    let mut stop = Box::pin(processor.stop());
                    assert!(futures::poll!(stop.as_mut()).is_pending());
                    release.send(()).unwrap();
                    stop.await?;
                    // Parent was not flushed once child creation began; restart finishes the split.
                    let parent_after = store
                        .inner
                        .read(&fixture.namespace, &parent.id)
                        .await?
                        .unwrap();
                    assert_eq!(
                        body(&parent_after)["continuation_token"],
                        body(&durable)["continuation_token"]
                    );
                    assert_eq!(
                        body(&parent_after)["processed_at"],
                        body(&durable)["processed_at"]
                    );
                    processor.start().await?;
                } else {
                    release.send(()).unwrap();
                }
                until(|| async {
                    let records = entries(store.inner.as_ref(), &fixture.namespace).await?;
                    Ok(!records.iter().any(|entry| entry.id == parent.id)
                        && records
                            .iter()
                            .filter(|entry| body(entry)["record_type"] == "lease")
                            .count()
                            == 3)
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
                let active: Vec<_> = entries(store.inner.as_ref(), &fixture.namespace)
                    .await?
                    .into_iter()
                    .filter(|entry| body(entry)["record_type"] == "lease")
                    .collect();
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
                assert!(
                    replay >= 1,
                    "unsaved immutable parent item must replay through children"
                );
                if mode == ChangeFeedMode::AllVersionsAndDeletes {
                    for delivery in deliveries.iter().filter(|entry| entry.current.is_some()) {
                        let metadata = delivery.metadata.as_ref().unwrap();
                        assert_eq!(
                            metadata.operation_type(),
                            Some(crate::models::ChangeFeedOperationType::Create)
                        );
                        assert!(metadata.conflict_resolution_timestamp().is_some());
                        assert!(metadata.previous_image_lsn().is_none());
                        assert_ne!(metadata.time_to_live_expired(), Some(true));
                    }
                }
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}
