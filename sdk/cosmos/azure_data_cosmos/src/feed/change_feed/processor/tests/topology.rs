// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md

use super::{
    body, entries,
    processing::{until, Fixture},
    test_error, ChangeFeedLeaseStore, ChangeFeedMode, CosmosError, LeaseStoreEntry,
    LeaseStoreErrorClassification, LeaseStoreMutation, LeaseStorePage, LeaseStoreRetryDisposition,
    LeaseStoreWriteOutcome, NonZeroU32, Result,
};
use async_trait::async_trait;
use futures::{channel::oneshot, FutureExt};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
mod deferred;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Child,
    Delete,
    Acquire,
    Checkpoint,
}

struct Gate {
    stage: Stage,
    wait: oneshot::Receiver<()>,
    unknown: bool,
}

#[derive(Clone)]
struct Event {
    stage: Stage,
    id: String,
    payload: Value,
}

struct Observed {
    inner: Arc<dyn ChangeFeedLeaseStore>,
    events: Mutex<Vec<Event>>,
    checkpoints: Mutex<Vec<Event>>,
    gate: Mutex<Option<Gate>>,
    held: AtomicU32,
    lost: AtomicU32,
    info_created: AtomicBool,
    child_ids: Mutex<BTreeSet<String>>,
}

impl Observed {
    fn new(inner: Arc<dyn ChangeFeedLeaseStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            events: Mutex::new(Vec::new()),
            checkpoints: Mutex::new(Vec::new()),
            gate: Mutex::new(None),
            held: AtomicU32::new(0),
            lost: AtomicU32::new(0),
            info_created: AtomicBool::new(false),
            child_ids: Mutex::new(BTreeSet::new()),
        })
    }

    fn hold(&self, stage: Stage, unknown: bool) -> oneshot::Sender<()> {
        let (send, wait) = oneshot::channel();
        *self.gate.lock().unwrap() = Some(Gate {
            stage,
            wait,
            unknown,
        });
        send
    }

    async fn applied<T>(
        &self,
        stage: Stage,
        id: &str,
        payload: Value,
        result: LeaseStoreMutation<T>,
    ) -> Result<LeaseStoreMutation<T>> {
        if !matches!(result, LeaseStoreMutation::Applied(_)) {
            return Ok(result);
        }
        let event = Event {
            stage,
            id: id.into(),
            payload,
        };
        if stage == Stage::Checkpoint {
            self.checkpoints.lock().unwrap().push(event);
        } else {
            self.events.lock().unwrap().push(event);
        }
        let gate = {
            let mut gate = self.gate.lock().unwrap();
            if gate.as_ref().is_some_and(|gate| gate.stage == stage) {
                gate.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            self.held.fetch_add(1, Ordering::SeqCst);
            gate.wait
                .await
                .map_err(|_| test_error("topology barrier canceled"))?;
            if gate.unknown {
                self.lost.fetch_add(1, Ordering::SeqCst);
                return Err(CosmosError::builder()
                    .with_status(azure_data_cosmos_driver::CosmosStatus::new(
                        azure_core::http::StatusCode::ServiceUnavailable,
                    ))
                    .with_source(ResponseLost)
                    .build());
            }
        }
        Ok(result)
    }
}

#[derive(Debug)]
struct ResponseLost;
impl std::fmt::Display for ResponseLost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("topology mutation applied but response lost")
    }
}
impl std::error::Error for ResponseLost {}

#[async_trait]
impl ChangeFeedLeaseStore for Observed {
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification {
        let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
        while let Some(error) = cause {
            if error.is::<ResponseLost>() {
                return LeaseStoreErrorClassification {
                    retry_disposition: LeaseStoreRetryDisposition::Retriable,
                    write_outcome: LeaseStoreWriteOutcome::Unknown,
                };
            }
            cause = error.source();
        }
        self.inner.classify_error(error)
    }

    async fn read(&self, ns: &str, id: &str) -> Result<Option<LeaseStoreEntry>> {
        self.inner.read(ns, id).await
    }

    async fn list(
        &self,
        ns: &str,
        token: Option<&str>,
        limit: NonZeroU32,
    ) -> Result<LeaseStorePage> {
        self.inner.list(ns, token, limit).await
    }

    async fn create(
        &self,
        ns: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let value: Value = serde_json::from_slice(&payload)?;
        let is_child = self.info_created.load(Ordering::SeqCst)
            && value["record_type"].as_str() == Some("lease");
        let result = self.inner.create(ns, id, payload).await?;
        if id == ".info" && matches!(result, LeaseStoreMutation::Applied(_)) {
            self.info_created.store(true, Ordering::SeqCst);
        }
        if is_child {
            if matches!(result, LeaseStoreMutation::Applied(_)) {
                self.child_ids.lock().unwrap().insert(id.to_owned());
            }
            self.applied(Stage::Child, id, value, result).await
        } else {
            Ok(result)
        }
    }

    async fn replace(
        &self,
        ns: &str,
        id: &str,
        version: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let value: Value = serde_json::from_slice(&payload)?;
        let before = self.inner.read(ns, id).await?.unwrap();
        let is_child = self.child_ids.lock().unwrap().contains(id);
        let stage = if is_child && value["owner"].is_string() && body(&before)["owner"].is_null() {
            Some(Stage::Acquire)
        } else if value["owner"].is_string()
            && value["owner"] == body(&before)["owner"]
            && (value["continuation_token"] != body(&before)["continuation_token"]
                || value["processed_at"] != body(&before)["processed_at"])
        {
            Some(Stage::Checkpoint)
        } else {
            None
        };
        let result = self.inner.replace(ns, id, version, payload).await?;
        match stage {
            Some(stage) => self.applied(stage, id, value, result).await,
            None => Ok(result),
        }
    }

    async fn delete(&self, ns: &str, id: &str, version: &str) -> Result<LeaseStoreMutation<()>> {
        let result = self.inner.delete(ns, id, version).await?;
        if !id.starts_with('.') {
            self.applied(Stage::Delete, id, Value::Null, result).await
        } else {
            Ok(result)
        }
    }
}

async fn fixture(cosmos: bool) -> Result<(Fixture, Arc<Observed>)> {
    let output = Arc::new(Mutex::new(None));
    let capture = output.clone();
    let fixture = Fixture::with_store(cosmos, Vec::new(), move |inner| {
        let store = Observed::new(inner);
        *capture.lock().unwrap() = Some(store.clone());
        store
    })
    .await?;
    let store = output.lock().unwrap().take().unwrap();
    Ok((fixture, store))
}

async fn split(fixture: &Fixture) -> Result<()> {
    let emulator = fixture
        .setup
        .emulator
        .as_ref()
        .ok_or_else(|| test_error("actual emulator split requires local source backend"))?;
    let (_, source) = fixture.source.change_feed_source();
    let ranges = fixture
        .source_driver
        .resolve_all_partition_key_ranges(&source, true)
        .await?
        .unwrap();
    let parent = &ranges[0];
    let min: u128 = if parent.min_inclusive.to_string().is_empty() {
        0
    } else {
        u128::from_str_radix(&parent.min_inclusive.to_string(), 16).unwrap()
    };
    let max = if parent.max_exclusive == "FF" {
        1_u128 << 126
    } else {
        u128::from_str_radix(&parent.max_exclusive.to_string(), 16).unwrap()
    };
    let midpoint = format!("{:032X}", min + (max - min) / 2);
    emulator
        .store()
        .split_partition_and_wait(
            "cfp-init",
            &format!("source-{}", fixture.run),
            parent.id.parse().unwrap(),
            midpoint.as_str().try_into()?,
            Duration::ZERO,
        )
        .await?;
    let next = fixture
        .source_driver
        .resolve_all_partition_key_ranges(&source, true)
        .await?
        .unwrap();
    assert_eq!(
        next.len(),
        ranges.len() + 1,
        "actual source partition split must be observed"
    );
    eprintln!(
        "Actual emulator source split: parent={}, split_epk={midpoint}, replacements={next:?}",
        parent.id
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_after_child_acquisition_applies_settles_tracked_cleanup_before_stop(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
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
            let release = store.hold(Stage::Acquire, false);
            split(&fixture).await?;
            until(|| async { Ok(store.held.load(Ordering::SeqCst) == 1) }).await?;
            assert!(store
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.stage == Stage::Delete));
            let mut stopped = Box::pin(processor.stop());
            assert!(futures::poll!(stopped.as_mut()).is_pending());
            drop(stopped);
            release.send(()).unwrap();
            processor.stop().await?;
            let after = entries(store.inner.as_ref(), &fixture.namespace).await?;
            assert!(
                after
                    .iter()
                    .filter(|entry| body(entry)["record_type"] == "lease")
                    .all(|entry| body(entry)["owner"].is_null()),
                "stop must join acquisitions confirmed after its initial cleanup snapshot"
            );
            let acquisitions = store
                .events
                .lock()
                .unwrap()
                .iter()
                .filter(|event| event.stage == Stage::Acquire)
                .count();
            processor.stop().await?;
            assert_eq!(
                store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| event.stage == Stage::Acquire)
                    .count(),
                acquisitions
            );
            processor.start().await?;
            let next = fixture.order("after-late-acquisition", 2);
            fixture
                .source
                .create_item(&next.id, &next.id, &next, None)
                .await?;
            fixture.written_and_persisted(&[next]).await?;
            processor.stop().await?;
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn one_logical_parent_splits_to_three_physical_intersections_without_hidden_reads(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
            let (fixture, store) = fixture(cosmos).await?;
            let processor = fixture.processor(mode)?;
            processor.start().await?;
            fixture.ready().await?;
            let parent = entries(store.inner.as_ref(), &fixture.namespace)
                .await?
                .into_iter()
                .find(|entry| {
                    body(entry)["feed_range"]["Range"]["max"] == "20000000000000000000000000000000"
                })
                .unwrap();
            let (release, wait) = oneshot::channel::<()>();
            let wait = wait.shared();
            let held = Arc::new(AtomicU32::new(0));
            let observed = held.clone();
            let parent_id = parent.id.clone();
            processor
                .processing_for_testing()
                .set_before_read_observer(Arc::new(move |id| {
                    let wait = wait.clone();
                    let held = observed.clone();
                    let target = id == parent_id;
                    async move {
                        if target {
                            held.fetch_add(1, Ordering::SeqCst);
                            let _ = wait.await;
                        }
                    }
                    .boxed()
                }));
            until(|| async { Ok(held.load(Ordering::SeqCst) >= 1) }).await?;
            split(&fixture).await?;
            split(&fixture).await?;
            release.send(()).unwrap();
            until(|| async {
                Ok(store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| event.stage == Stage::Acquire)
                    .count()
                    == 3)
            })
            .await?;
            let records = entries(store.inner.as_ref(), &fixture.namespace).await?;
            assert!(
                !records.iter().any(|entry| entry.id == parent.id),
                "parent lease must be deleted once all 3 children are created"
            );
            assert!(
                records.iter().all(|entry| matches!(
                    body(entry)["record_type"].as_str(),
                    Some("info" | "lease")
                )),
                "no handoff or retirement_fence documents should be persisted"
            );
            assert_eq!(
                records
                    .iter()
                    .filter(|entry| body(entry)["record_type"] == "lease")
                    .count(),
                4
            );
            let orders: Vec<_> = (0..20)
                .map(|index| fixture.order(&format!("three-children-{index}"), index))
                .collect();
            for order in &orders {
                fixture
                    .source
                    .create_item(&order.id, &order.id, order, None)
                    .await?;
            }
            fixture.written_and_persisted(&orders).await?;
            processor.stop().await?;
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn actual_source_split_continuous_ingestion_preserves_ordered_split_and_child_progress(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
            let (fixture, store) = fixture(cosmos).await?;
            fixture
                .app
                .inspect_diagnostics
                .store(true, Ordering::SeqCst);
            let processor = fixture.processor(mode)?;
            processor.start().await?;
            fixture.ready().await?;
            let baseline = fixture.order("baseline", 1);
            fixture
                .source
                .create_item(&baseline.id, &baseline.id, &baseline, None)
                .await?;
            fixture
                .written_and_persisted(std::slice::from_ref(&baseline))
                .await?;
            let mut all_expected = vec![baseline.clone()];
            let planned: Vec<_> = (0..80)
                .map(|i| fixture.order(&format!("split-{i}"), i))
                .collect();
            let split_release = store.hold(Stage::Child, false);
            let producer = async {
                until(|| async { Ok(store.held.load(Ordering::SeqCst) == 1) }).await?;
                for order in &planned {
                    fixture
                        .source
                        .create_item(&order.id, &order.id, order, None)
                        .await?;
                    tokio::task::yield_now().await;
                }
                split_release.send(()).expect("split barrier retained");
                Ok::<_, CosmosError>(())
            };
            let (produced, changed) = futures::join!(producer, split(&fixture));
            produced?;
            changed?;
            all_expected.extend(planned.iter().cloned());
            fixture.written_and_persisted(&planned).await?;
            until(|| async {
                Ok(store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| e.stage == Stage::Acquire)
                    .count()
                    >= 2)
            })
            .await?;
            let child_ids: Vec<String> = store.child_ids.lock().unwrap().iter().cloned().collect();
            let current_records = entries(fixture.store.as_ref(), &fixture.namespace).await?;
            assert!(
                current_records
                    .iter()
                    .all(|e| matches!(body(e)["record_type"].as_str(), Some("info" | "lease"))),
                "no handoff journals or retirement fences should remain in storage"
            );
            for child_id in &child_ids {
                let child_entry = current_records
                    .iter()
                    .find(|e| e.id == *child_id)
                    .expect("child lease exists");
                let bounds = &body(child_entry)["feed_range"]["Range"];
                let mut target = None;
                for index in 0..500 {
                    let order = fixture.order(&format!("post-child-{index}"), 1000 + index);
                    let (_, source) = fixture.source.change_feed_source();
                    let key = azure_data_cosmos_driver::models::FeedRange::for_partition(
                        crate::models::PartitionKey::from(order.id.clone()),
                        source.partition_key_definition(),
                    );
                    let min: azure_data_cosmos_driver::models::EffectivePartitionKey =
                        bounds["min"].as_str().unwrap().try_into()?;
                    let max: azure_data_cosmos_driver::models::EffectivePartitionKey =
                        bounds["max"].as_str().unwrap().try_into()?;
                    if key.min_inclusive() >= &min && key.min_inclusive() < &max {
                        target = Some(order);
                        break;
                    }
                }
                let order = target.expect("item in every child interval");
                all_expected.push(order.clone());
                fixture
                    .source
                    .create_item(&order.id, &order.id, &order, None)
                    .await?;
                fixture
                    .written_and_persisted(std::slice::from_ref(&order))
                    .await?;
                assert!(fixture
                    .app
                    .delivered
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|e| e.current.as_ref() == Some(&order) && e.lease == *child_id));
            }
            let recorded = store.events.lock().unwrap().clone();
            let last_child = recorded
                .iter()
                .rposition(|e| e.stage == Stage::Child)
                .unwrap();
            let delete_pos = recorded
                .iter()
                .position(|e| e.stage == Stage::Delete)
                .unwrap();
            let acquire_pos = recorded
                .iter()
                .position(|e| e.stage == Stage::Acquire)
                .unwrap();
            assert!(last_child < delete_pos);
            assert!(delete_pos < acquire_pos);
            let delivered = fixture.app.delivered.lock().unwrap().clone();
            let mut counts = BTreeMap::new();
            for event in &delivered {
                if let Some(order) = &event.current {
                    *counts.entry(order.id.clone()).or_insert(0_u32) += 1;
                    if let Some(expected) = planned.iter().find(|expected| expected.id == order.id)
                    {
                        assert_eq!(order, expected);
                    }
                    if mode == ChangeFeedMode::AllVersionsAndDeletes {
                        let metadata = event.metadata.as_ref().expect("AVAD metadata");
                        assert_eq!(
                            metadata.operation_type(),
                            Some(crate::models::ChangeFeedOperationType::Create)
                        );
                        if fixture.setup.emulator.is_none() {
                            assert!(metadata.lsn().is_some());
                            assert!(metadata.conflict_resolution_timestamp().is_some());
                        }
                    }
                }
            }
            assert!(planned.iter().all(|order| counts.contains_key(&order.id)));
            // Trigger a second split (re-split) and verify continued delivery + restart.
            split(&fixture).await?;
            let descendants: Vec<_> = (0..20)
                .map(|index| fixture.order(&format!("descendant-{index}"), 2000 + index))
                .collect();
            for order in &descendants {
                fixture
                    .source
                    .create_item(&order.id, &order.id, order, None)
                    .await?;
            }
            all_expected.extend(descendants.iter().cloned());
            fixture.written_and_persisted(&descendants).await?;
            until(|| async {
                Ok(store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| event.stage == Stage::Delete)
                    .count()
                    >= 2)
            })
            .await?;
            processor.stop().await?;
            let saved = entries(store.inner.as_ref(), &fixture.namespace).await?;
            processor.start().await?;
            let after_restart = fixture.order("descendant-restart", 3000);
            all_expected.push(after_restart.clone());
            fixture
                .source
                .create_item(&after_restart.id, &after_restart.id, &after_restart, None)
                .await?;
            fixture
                .written_and_persisted(std::slice::from_ref(&after_restart))
                .await?;
            for old in saved.iter().filter(|entry| {
                body(entry)["record_type"] == "lease" && body(entry)["processed_at"].is_string()
            }) {
                let fresh = store
                    .inner
                    .read(&fixture.namespace, &old.id)
                    .await?
                    .unwrap();
                assert!(
                    body(&fresh)["processed_at"].is_string(),
                    "progressed leaf must not be recreated from an empty seed"
                );
            }
            processor.stop().await?;
            let final_delivery = fixture.app.delivered.lock().unwrap().clone();
            let mut final_counts = BTreeMap::new();
            for event in &final_delivery {
                let actual = event
                    .current
                    .as_ref()
                    .expect("immutable-create scenario returns current items");
                let expected = all_expected
                    .iter()
                    .find(|expected| expected.id == actual.id)
                    .expect("no unplanned delivery");
                assert_eq!(actual, expected, "replays must retain the written payload");
                *final_counts.entry(actual.id.clone()).or_insert(0_u32) += 1;
            }
            assert!(all_expected
                .iter()
                .all(|expected| final_counts.contains_key(&expected.id)));
            for observed in fixture.app.diagnostics.lock().unwrap().iter() {
                let snapshot = observed.reader.snapshot()?;
                assert_eq!(snapshot.workload_name(), fixture.run);
                assert_eq!(snapshot.worker_name(), "worker");
                assert_eq!(observed.snapshot.workload_name(), snapshot.workload_name());
                assert!(final_delivery
                    .iter()
                    .any(|entry| entry.lease == observed.lease));
            }
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn split_response_loss_and_cancellation_restart_every_durable_boundary() -> Result<()> {
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
            for stage in [Stage::Child, Stage::Delete] {
                let (fixture, store) = fixture(cosmos).await?;
                let processor = fixture.processor(mode)?;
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
                let order = fixture.order("baseline", 1);
                fixture
                    .source
                    .create_item(&order.id, &order.id, &order, None)
                    .await?;
                fixture.written_and_persisted(&[order]).await?;
                let release = store.hold(stage, true);
                split(&fixture).await?;
                until(|| async { Ok(store.held.load(Ordering::SeqCst) == 1) }).await?;
                let mut stop = Box::pin(processor.stop());
                assert!(futures::poll!(stop.as_mut()).is_pending());
                drop(stop);
                let acquired = store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| e.stage == Stage::Acquire)
                    .count();
                assert_eq!(
                    acquired, 0,
                    "children cannot activate before parent deletion completes"
                );
                release.send(()).unwrap();
                let _ = processor.stop().await;
                assert_eq!(store.lost.load(Ordering::SeqCst), 1);
                processor.start().await?;
                until(|| async {
                    let records = entries(store.inner.as_ref(), &fixture.namespace).await?;
                    Ok(!records.iter().any(|e| e.id == parent.id)
                        && records
                            .iter()
                            .filter(|e| body(e)["record_type"] == "lease")
                            .count()
                            == 3)
                })
                .await?;
                let progressed = fixture.order("after-crash", 2);
                fixture
                    .source
                    .create_item(&progressed.id, &progressed.id, &progressed, None)
                    .await?;
                fixture.written_and_persisted(&[progressed]).await?;
                processor.stop().await?;
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn interrupted_partial_split_recovers_missing_child_without_rewinding_existing_child(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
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
            processor.stop().await?;

            // Simulate a crash after creating only the first child lease (before creating the
            // second child or deleting the parent), with the first child already progressed.
            let parent = entries(store.inner.as_ref(), &fixture.namespace)
                .await?
                .into_iter()
                .find(|entry| {
                    !entry.id.starts_with('.') && body(entry)["feed_range"]["Range"]["min"] == ""
                })
                .unwrap();
            split(&fixture).await?;
            let (_, source_ref) = fixture.source.change_feed_source();
            let ranges = fixture
                .source_driver
                .resolve_all_partition_key_ranges(&source_ref, true)
                .await?
                .unwrap();
            let first_child_range = &ranges[0];
            let child_min = first_child_range.min_inclusive.to_string();
            let child_max = first_child_range.max_exclusive.to_string();
            let child_id = format!("{child_min}-{child_max}");
            let parent_body = body(&parent);
            let parent_feed_range = azure_data_cosmos_driver::models::FeedRange::new(
                parent_body["feed_range"]["Range"]["min"]
                    .as_str()
                    .unwrap()
                    .try_into()?,
                parent_body["feed_range"]["Range"]["max"]
                    .as_str()
                    .unwrap()
                    .try_into()?,
            )?;
            let child_feed_range = azure_data_cosmos_driver::models::FeedRange::new(
                child_min.as_str().try_into()?,
                child_max.as_str().try_into()?,
            )?;
            let child_token = parent_body["continuation_token"]
                .as_str()
                .map(|token| {
                    azure_data_cosmos_driver::change_feed::processor::ownership::test_support::child_continuation(
                        token,
                        source_ref.rid(),
                        mode == ChangeFeedMode::AllVersionsAndDeletes,
                        &parent_feed_range,
                        &child_feed_range,
                    )
                })
                .transpose()?;
            let progressed_at = "2026-12-01T12:34:56Z";
            let child_doc = serde_json::json!({
                "id": child_id,
                "record_type": "lease",
                "workload_identity": fixture.namespace,
                "feed_mode": parent_body["feed_mode"],
                "feed_range": { "Range": { "min": child_min, "max": child_max, "isMinInclusive": true, "isMaxInclusive": false } },
                "owner": null,
                "continuation_token": child_token,
                "last_heartbeat_at": null,
                "processed_at": progressed_at,
            });
            store
                .inner
                .create(
                    &fixture.namespace,
                    &child_id,
                    serde_json::to_vec(&child_doc)?,
                )
                .await?;

            // Restart must finish the split (create missing second child + delete parent)
            // without overwriting the existing first child's progress.
            processor.start().await?;
            until(|| async {
                let records = entries(store.inner.as_ref(), &fixture.namespace).await?;
                Ok(!records.iter().any(|e| e.id == parent.id)
                    && records
                        .iter()
                        .filter(|e| body(e)["record_type"] == "lease")
                        .count()
                        == 3)
            })
            .await?;
            let preserved = store
                .inner
                .read(&fixture.namespace, &child_id)
                .await?
                .unwrap();
            assert!(
                body(&preserved)["processed_at"].is_string(),
                "existing child lease must not be overwritten during partial split recovery"
            );
            let orders: Vec<_> = (0..10)
                .map(|i| fixture.order(&format!("partial-recovery-{i}"), 100 + i))
                .collect();
            for order in &orders {
                fixture
                    .source
                    .create_item(&order.id, &order.id, order, None)
                    .await?;
            }
            fixture.written_and_persisted(&orders).await?;
            processor.stop().await?;
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn physical_merge_retains_independent_logical_leases_and_continuations() -> Result<()> {
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
            let (fixture, store) = fixture(cosmos).await?;
            let processor = fixture.processor(mode)?;
            processor.start().await?;
            fixture.ready().await?;
            let before = entries(store.inner.as_ref(), &fixture.namespace).await?;
            let emulator = fixture
                .setup
                .emulator
                .as_ref()
                .expect("local merge backend");
            let (_, source) = fixture.source.change_feed_source();
            let ranges = fixture
                .source_driver
                .resolve_all_partition_key_ranges(&source, true)
                .await?
                .unwrap();
            let merged_id = emulator
                .store()
                .merge_partitions_and_wait(
                    "cfp-init",
                    &format!("source-{}", fixture.run),
                    ranges[0].id.parse().unwrap(),
                    ranges[1].id.parse().unwrap(),
                    Duration::ZERO,
                )
                .await?;
            let orders: Vec<_> = (0..20)
                .map(|i| fixture.order(&format!("merged-{i}"), i))
                .collect();
            for order in &orders {
                fixture
                    .source
                    .create_item(&order.id, &order.id, order, None)
                    .await?;
            }
            fixture.written_and_persisted(&orders).await?;
            let after = entries(store.inner.as_ref(), &fixture.namespace).await?;
            assert_eq!(
                before.iter().map(|e| &e.id).collect::<Vec<_>>(),
                after.iter().map(|e| &e.id).collect::<Vec<_>>()
            );
            for entry in &after {
                if body(entry)["record_type"] == "lease" {
                    let old = before.iter().find(|old| old.id == entry.id).unwrap();
                    assert_eq!(body(entry)["feed_range"], body(old)["feed_range"]);
                    assert!(body(entry)["continuation_token"].is_string());
                }
            }
            assert!(!store
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| event.stage == Stage::Delete || event.stage == Stage::Child));
            emulator
                .store()
                .split_partition_and_wait(
                    "cfp-init",
                    &format!("source-{}", fixture.run),
                    merged_id,
                    "30000000000000000000000000000000".try_into()?,
                    Duration::ZERO,
                )
                .await?;
            let subsequent: Vec<_> = (0..20)
                .map(|i| fixture.order(&format!("merge-then-split-{i}"), 100 + i))
                .collect();
            for order in &subsequent {
                fixture
                    .source
                    .create_item(&order.id, &order.id, order, None)
                    .await?;
            }
            fixture.written_and_persisted(&subsequent).await?;
            until(|| async {
                Ok(store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| event.stage == Stage::Delete))
            })
            .await?;
            let descendants = entries(store.inner.as_ref(), &fixture.namespace).await?;
            let unaffected = before
                .iter()
                .find(|entry| {
                    body(entry)["feed_range"]["Range"]["max"] == "20000000000000000000000000000000"
                })
                .unwrap();
            let retained = descendants
                .iter()
                .find(|entry| entry.id == unaffected.id)
                .unwrap();
            assert_eq!(body(retained)["feed_range"], body(unaffected)["feed_range"]);
            processor.stop().await?;
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn missing_completion_marker_and_unknown_record_type_fail_without_mutation() -> Result<()> {
    for cosmos in [false, true] {
        for case in ["missing_marker", "unknown_record_type"] {
            let (fixture, store) = fixture(cosmos).await?;
            let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
            processor.start().await?;
            fixture.ready().await?;
            processor.stop().await?;
            if case == "missing_marker" {
                let info = store
                    .inner
                    .read(&fixture.namespace, ".info")
                    .await?
                    .unwrap();
                store
                    .inner
                    .delete(&fixture.namespace, ".info", &info.version)
                    .await?;
                // Make one lease already progressed so bootstrap refuses to silently recreate `.info`.
                let lease = entries(store.inner.as_ref(), &fixture.namespace)
                    .await?
                    .into_iter()
                    .find(|e| !e.id.starts_with('.'))
                    .unwrap();
                let mut mutated = body(&lease);
                mutated["record_type"] = serde_json::json!("retirement_fence");
                store
                    .inner
                    .replace(
                        &fixture.namespace,
                        &lease.id,
                        &lease.version,
                        serde_json::to_vec(&mutated)?,
                    )
                    .await?;
            } else {
                let foreign = serde_json::json!({
                    "id": ".handoff.legacy",
                    "record_type": "handoff",
                    "workload_identity": fixture.namespace,
                    "feed_mode": "LatestVersion",
                });
                store
                    .inner
                    .create(
                        &fixture.namespace,
                        ".handoff.legacy",
                        serde_json::to_vec(&foreign)?,
                    )
                    .await?;
            }
            let before = entries(store.inner.as_ref(), &fixture.namespace).await?;
            assert!(
                fixture
                    .processor(ChangeFeedMode::LatestVersion)?
                    .start()
                    .await
                    .is_err(),
                "case {case} must fail closed"
            );
            assert_eq!(
                entries(store.inner.as_ref(), &fixture.namespace).await?,
                before
            );
            fixture.cleanup().await?;
        }
    }
    Ok(())
}
