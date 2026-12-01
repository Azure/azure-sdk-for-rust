// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md

use super::{
    body, entries, test_error, until, ChangeFeedLeaseStore, ChangeFeedMode, CosmosError, Fixture,
    LeaseStoreEntry, LeaseStoreErrorClassification, LeaseStoreMutation, LeaseStorePage,
    LeaseStoreRetryDisposition, LeaseStoreWriteOutcome, NonZeroU32, Result,
};
use async_trait::async_trait;
use futures::{channel::oneshot, FutureExt};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
mod deferred;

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
                .any(|event| event.stage == Stage::Fence));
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
async fn unknown_restart_fencing_and_existing_fence_confirmation_never_grant_child_eligibility(
) -> Result<()> {
    for cosmos in [false, true] {
        for stage in [Stage::RecoveryFence, Stage::Fence] {
            let (fixture, store) = fixture(cosmos).await?;
            let (journal, parent) = seed_linked_handoff(
                &fixture,
                &store,
                ChangeFeedMode::LatestVersion,
                if stage == Stage::Fence { 2 } else { 1 },
            )
            .await?;
            if stage == Stage::Fence {
                let linked = store
                    .inner
                    .read(&fixture.namespace, &parent.id)
                    .await?
                    .unwrap();
                store
                    .inner
                    .delete(&fixture.namespace, &parent.id, &linked.version)
                    .await?;
                let payload = serde_json::to_vec(&serde_json::json!({
                    "id":parent.id,"record_type":"retirement_fence","workload_identity":fixture.namespace,
                    "feed_mode":"LatestVersion","handoff_id":journal["id"]}))?;
                store
                    .inner
                    .create(&fixture.namespace, &parent.id, payload)
                    .await?;
            }
            let release = store.hold(stage, true);
            let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
            let mut startup = Box::pin(processor.start());
            assert!(futures::poll!(startup.as_mut()).is_pending());
            until(|| async { Ok(store.held.load(Ordering::SeqCst) == 1) }).await?;
            assert!(store
                .events
                .lock()
                .unwrap()
                .iter()
                .all(|event| event.stage != Stage::Acquire && event.stage != Stage::Child));
            drop(startup);
            release.send(()).unwrap();
            assert!(
                processor.stop().await.is_err(),
                "unknown restart authority must not become successful startup/cleanup"
            );
            assert!(!processor.is_started());
            processor.start().await?;
            let order = fixture.order("confirmed-restart", 10);
            fixture
                .source
                .create_item(&order.id, &order.id, &order, None)
                .await?;
            fixture.written_and_persisted(&[order]).await?;
            processor.stop().await?;
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn one_logical_parent_hands_off_to_three_physical_intersections_without_hidden_reads(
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
                    body(entry)["feed_range"]["range"]["max"] == "20000000000000000000000000000000"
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
            let journal = records
                .iter()
                .find(|entry| body(entry)["record_type"] == "handoff")
                .unwrap();
            assert_eq!(body(journal)["children"].as_array().unwrap().len(), 3);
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
async fn inert_preparation_cannot_shadow_a_committed_handoff_after_lost_parent_deletion(
) -> Result<()> {
    for cosmos in [false, true] {
        let (fixture, store) = fixture(cosmos).await?;
        let (journal, parent) =
            seed_linked_handoff(&fixture, &store, ChangeFeedMode::LatestVersion, 2).await?;
        let mut inert = journal.clone();
        inert["id"] = serde_json::json!(".handoff.00000000000000000000000000000000");
        store
            .inner
            .create(
                &fixture.namespace,
                inert["id"].as_str().unwrap(),
                serde_json::to_vec(&inert)?,
            )
            .await?;
        let linked = store
            .inner
            .read(&fixture.namespace, &parent.id)
            .await?
            .unwrap();
        store
            .inner
            .delete(&fixture.namespace, &parent.id, &linked.version)
            .await?;
        let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
        processor.start().await?;
        let fence = store
            .inner
            .read(&fixture.namespace, &parent.id)
            .await?
            .unwrap();
        assert_eq!(body(&fence)["handoff_id"], journal["id"]);
        assert_eq!(
            body(
                &store
                    .inner
                    .read(&fixture.namespace, inert["id"].as_str().unwrap())
                    .await?
                    .unwrap()
            ),
            inert
        );
        let order = fixture.order("after-inert-journal", 1);
        fixture
            .source
            .create_item(&order.id, &order.id, &order, None)
            .await?;
        fixture.written_and_persisted(&[order]).await?;
        processor.stop().await?;
        fixture.cleanup().await?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Stage {
    Journal,
    Link,
    Child,
    Delete,
    Fence,
    Acquire,
    RecoveryFence,
    Checkpoint,
}
struct Gate {
    stage: Stage,
    wait: oneshot::Receiver<()>,
    unknown: bool,
    before_application: bool,
}
#[derive(Clone)]
struct Event {
    stage: Stage,
    id: String,
    version: String,
    payload: Value,
}
struct Observed {
    inner: Arc<dyn ChangeFeedLeaseStore>,
    events: Mutex<Vec<Event>>,
    checkpoints: Mutex<Vec<Event>>,
    gate: Mutex<Option<Gate>>,
    held: AtomicU32,
    lost: AtomicU32,
    omitted: Mutex<Vec<String>>,
    stale: Mutex<BTreeMap<String, Option<LeaseStoreEntry>>>,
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
            omitted: Mutex::new(Vec::new()),
            stale: Mutex::new(BTreeMap::new()),
        })
    }
    fn hold(&self, stage: Stage, unknown: bool) -> oneshot::Sender<()> {
        let (send, wait) = oneshot::channel();
        *self.gate.lock().unwrap() = Some(Gate {
            stage,
            wait,
            unknown,
            before_application: false,
        });
        send
    }
    fn hold_not_applied_link(&self) -> oneshot::Sender<()> {
        let send = self.hold(Stage::Link, false);
        self.gate
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .before_application = true;
        send
    }
    async fn applied<T>(
        &self,
        stage: Stage,
        id: &str,
        version: &str,
        payload: Value,
        result: LeaseStoreMutation<T>,
    ) -> Result<LeaseStoreMutation<T>> {
        if !matches!(result, LeaseStoreMutation::Applied(_)) {
            return Ok(result);
        }
        let event = Event {
            stage,
            id: id.into(),
            version: version.into(),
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
#[derive(Debug)]
struct ConfirmedNotApplied;
impl std::fmt::Display for ConfirmedNotApplied {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("parent link was not applied")
    }
}
impl std::error::Error for ConfirmedNotApplied {}
#[async_trait]
impl ChangeFeedLeaseStore for Observed {
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification {
        let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
        while let Some(error) = cause {
            if error.is::<ConfirmedNotApplied>() {
                return LeaseStoreErrorClassification {
                    retry_disposition: LeaseStoreRetryDisposition::Retryable,
                    write_outcome: LeaseStoreWriteOutcome::NotApplied,
                };
            }
            if error.is::<ResponseLost>() {
                return LeaseStoreErrorClassification {
                    retry_disposition: LeaseStoreRetryDisposition::Retryable,
                    write_outcome: LeaseStoreWriteOutcome::Unknown,
                };
            }
            cause = error.source();
        }
        self.inner.classify_error(error)
    }
    async fn read(&self, ns: &str, id: &str) -> Result<Option<LeaseStoreEntry>> {
        if let Some(value) = self.stale.lock().unwrap().get(id).cloned() {
            return Ok(value);
        }
        self.inner.read(ns, id).await
    }
    async fn list(
        &self,
        ns: &str,
        token: Option<&str>,
        limit: NonZeroU32,
    ) -> Result<LeaseStorePage> {
        let mut page = self.inner.list(ns, token, limit).await?;
        let omitted = self.omitted.lock().unwrap();
        page.entries.retain(|entry| !omitted.contains(&entry.id));
        Ok(page)
    }
    async fn create(
        &self,
        ns: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let value: Value = serde_json::from_slice(&payload)?;
        let stage = match value["record_type"].as_str() {
            Some("handoff") => Some(Stage::Journal),
            Some("retirement_fence") => Some(Stage::Fence),
            Some("lease") if value["created_by_handoff_id"].is_string() => Some(Stage::Child),
            _ => None,
        };
        let result = self.inner.create(ns, id, payload).await?;
        match stage {
            Some(stage) => self.applied(stage, id, "", value, result).await,
            None => Ok(result),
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
        let stage = if value["record_type"] == "retirement_fence" {
            Some(Stage::Fence)
        } else if value["pending_handoff_id"].is_string()
            && body(&before)["pending_handoff_id"].is_null()
        {
            Some(Stage::Link)
        } else if value["pending_handoff_id"].is_string()
            && body(&before)["pending_handoff_id"].is_string()
            && value["owner"].is_string()
            && value["owner"] != body(&before)["owner"]
        {
            Some(Stage::RecoveryFence)
        } else if value["created_by_handoff_id"].is_string()
            && value["owner"].is_string()
            && body(&before)["owner"].is_null()
        {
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
        let before_link = {
            let mut gate = self.gate.lock().unwrap();
            if stage == Some(Stage::Link)
                && gate.as_ref().is_some_and(|gate| gate.before_application)
            {
                gate.take()
            } else {
                None
            }
        };
        if let Some(gate) = before_link {
            self.held.fetch_add(1, Ordering::SeqCst);
            gate.wait
                .await
                .map_err(|_| test_error("parent link barrier canceled"))?;
            return Err(CosmosError::builder()
                .with_status(azure_data_cosmos_driver::CosmosStatus::new(
                    azure_core::http::StatusCode::ServiceUnavailable,
                ))
                .with_source(ConfirmedNotApplied)
                .build());
        }
        let result = self.inner.replace(ns, id, version, payload).await?;
        match stage {
            Some(stage) => self.applied(stage, id, version, value, result).await,
            None => Ok(result),
        }
    }
    async fn delete(&self, ns: &str, id: &str, version: &str) -> Result<LeaseStoreMutation<()>> {
        let result = self.inner.delete(ns, id, version).await?;
        if id.starts_with("lease.") {
            self.applied(Stage::Delete, id, version, Value::Null, result)
                .await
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
async fn actual_source_split_continuous_ingestion_preserves_ordered_handoff_and_child_progress(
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
            let handoff_release = store.hold(Stage::Child, false);
            let producer = async {
                until(|| async { Ok(store.held.load(Ordering::SeqCst) == 1) }).await?;
                eprintln!("Producer milestone: child preparation held; writing through unresolved handoff");
                for order in &planned {
                    fixture
                        .source
                        .create_item(&order.id, &order.id, order, None)
                        .await?;
                    tokio::task::yield_now().await;
                }
                handoff_release.send(()).expect("handoff barrier retained");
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
            let journals = entries(fixture.store.as_ref(), &fixture.namespace).await?;
            let journal = journals
                .iter()
                .find(|e| body(e)["record_type"] == "handoff")
                .expect("journal exists");
            let manifest = body(journal);
            let children = manifest["children"].as_array().unwrap();
            for child in children {
                let bounds = &child["feed_range"]["range"];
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
                    .any(|e| e.current.as_ref() == Some(&order)
                        && e.lease == child["id"].as_str().unwrap()));
            }
            let recorded = store.events.lock().unwrap().clone();
            eprintln!(
                "Topology events: {:?}",
                recorded
                    .iter()
                    .map(|event| (event.stage, &event.id, &event.version, &event.payload))
                    .collect::<Vec<_>>()
            );
            let position = |stage| recorded.iter().position(|e| e.stage == stage).unwrap();
            assert!(position(Stage::Journal) < position(Stage::Link));
            assert!(position(Stage::Link) < position(Stage::Child));
            let last_child = recorded
                .iter()
                .rposition(|e| e.stage == Stage::Child)
                .unwrap();
            assert!(last_child < position(Stage::Delete));
            assert!(position(Stage::Delete) < position(Stage::Fence));
            assert!(position(Stage::Fence) < position(Stage::Acquire));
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
            eprintln!(
                "Split readback: cosmos={cosmos},mode={mode:?},confirmed_writes={},replays={:?}",
                planned.len(),
                counts
                    .iter()
                    .filter(|(_, count)| **count > 1)
                    .collect::<Vec<_>>()
            );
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
            eprintln!("Complete split/re-split/restart readback:cosmos={cosmos},mode={mode:?},confirmed_items={},deliveries={},replays={:?}",
                all_expected.len(),final_delivery.len(),final_counts.iter().filter(|(_,count)|**count>1).collect::<Vec<_>>());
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
            for stage in [
                Stage::Journal,
                Stage::Link,
                Stage::Child,
                Stage::Delete,
                Stage::Fence,
            ] {
                let (fixture, store) = fixture(cosmos).await?;
                let processor = fixture.processor(mode)?;
                processor.start().await?;
                fixture.ready().await?;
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
                let snapshot = entries(store.inner.as_ref(), &fixture.namespace).await?;
                let acquired = store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| e.stage == Stage::Acquire)
                    .count();
                assert_eq!(
                    acquired, 0,
                    "children cannot activate before fence confirmation"
                );
                release.send(()).unwrap();
                let _ = processor.stop().await;
                assert_eq!(store.lost.load(Ordering::SeqCst), 1);
                processor.start().await?;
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
                let retired = entries(store.inner.as_ref(), &fixture.namespace).await?;
                assert!(retired
                    .iter()
                    .any(|e| body(e)["record_type"] == "retirement_fence"));
                let progressed = fixture.order("after-crash", 2);
                fixture
                    .source
                    .create_item(&progressed.id, &progressed.id, &progressed, None)
                    .await?;
                fixture.written_and_persisted(&[progressed]).await?;
                eprintln!("Crash recovered:cosmos={cosmos},mode={mode:?},stage={stage:?},retained_records={}",snapshot.len());
                processor.stop().await?;
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn conditional_tokens_never_reuse_after_parent_recreation_and_identical_fence_writes(
) -> Result<()> {
    for cosmos in [false, true] {
        let (fixture, store) = fixture(cosmos).await?;
        let ns = &fixture.namespace;
        let id = "lease..FF";
        let parent = serde_json::to_vec(&serde_json::json!({"test":"parent"}))?;
        let first = store.inner.create(ns, id, parent.clone()).await?;
        let LeaseStoreMutation::Applied(version) = first else {
            panic!("created parent")
        };
        store.inner.delete(ns, id, &version).await?;
        let payload = serde_json::to_vec(&serde_json::json!({"test":"fence"}))?;
        let LeaseStoreMutation::Applied(fence) =
            store.inner.create(ns, id, payload.clone()).await?
        else {
            panic!("created fence")
        };
        assert_ne!(version, fence);
        assert!(matches!(
            store.inner.replace(ns, id, &version, parent).await?,
            LeaseStoreMutation::VersionMismatch
        ));
        assert!(matches!(
            store.inner.delete(ns, id, &version).await?,
            LeaseStoreMutation::VersionMismatch
        ));
        let LeaseStoreMutation::Applied(next) =
            store.inner.replace(ns, id, &fence, payload).await?
        else {
            panic!("confirmed fence")
        };
        assert_ne!(next, fence);
        fixture.cleanup().await?;
    }
    Ok(())
}

async fn seed_linked_handoff(
    fixture: &Fixture,
    store: &Observed,
    mode: ChangeFeedMode,
    children: u32,
) -> Result<(Value, LeaseStoreEntry)> {
    let driver = fixture.driver_processor(mode, Duration::ZERO).await?;
    let leases = entries(store.inner.as_ref(), &fixture.namespace).await?;
    for _ in 0..leases
        .iter()
        .filter(|entry| entry.id.starts_with("lease."))
        .count()
    {
        driver
            .read_next_change_feed_batch()
            .await?
            .acknowledge(None)
            .await?;
    }
    driver.stop().await?;
    let before = entries(store.inner.as_ref(), &fixture.namespace).await?;
    let parent = before
        .into_iter()
        .find(|entry| body(entry)["record_type"] == "lease")
        .unwrap();
    let value = body(&parent);
    let bounds = &value["feed_range"]["range"];
    let min = if bounds["min"] == "" {
        0
    } else {
        u128::from_str_radix(bounds["min"].as_str().unwrap(), 16).unwrap()
    };
    let max = if bounds["max"] == "FF" {
        1_u128 << 126
    } else {
        u128::from_str_radix(bounds["max"].as_str().unwrap(), 16).unwrap()
    };
    let middle = format!("{:032X}", min + (max - min) / 2);
    let ranges = [
        (bounds["min"].as_str().unwrap(), middle.as_str()),
        (middle.as_str(), bounds["max"].as_str().unwrap()),
    ];
    let parent_range = azure_data_cosmos_driver::models::FeedRange::new(
        bounds["min"].as_str().unwrap().try_into()?,
        bounds["max"].as_str().unwrap().try_into()?,
    )?;
    let (_, source) = fixture.source.change_feed_source();
    let mut manifest = Vec::new();
    for (min, max) in ranges {
        let child =
            azure_data_cosmos_driver::models::FeedRange::new(min.try_into()?, max.try_into()?)?;
        let token =
            azure_data_cosmos_driver::change_feed::ownership::test_support::child_continuation(
                value["continuation_token"].as_str().unwrap(),
                source.rid(),
                mode == ChangeFeedMode::AllVersionsAndDeletes,
                &parent_range,
                &child,
            )?;
        manifest.push(serde_json::json!({"id":format!("lease.{min}.{max}"),"feed_range":{"range":{"min":min,"max":max}},"continuation_token":token}));
    }
    let journal = serde_json::json!({"id":format!(".handoff.{}",uuid::Uuid::new_v4()),
            "record_type":"handoff","workload_identity":fixture.namespace,"feed_mode":value["feed_mode"],
            "parent":{"id":parent.id,"feed_range":value["feed_range"],"created_by_handoff_id":value["created_by_handoff_id"],
                "expected_version":parent.version,"continuation_token":value["continuation_token"],"processed_at":value["processed_at"]},
            "start_from":serde_json::to_value(crate::options::ChangeFeedStartFrom::Now)?,"children":manifest});
    let id = journal["id"].as_str().unwrap();
    store
        .inner
        .create(&fixture.namespace, id, serde_json::to_vec(&journal)?)
        .await?;
    let mut linked = value.clone();
    linked["pending_handoff_id"] = journal["id"].clone();
    linked["owner"] = serde_json::json!("crashed-worker");
    linked["last_heartbeat_at"] = serde_json::json!(azure_core::time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap());
    store
        .inner
        .replace(
            &fixture.namespace,
            &parent.id,
            &parent.version,
            serde_json::to_vec(&linked)?,
        )
        .await?;
    for child in journal["children"]
        .as_array()
        .unwrap()
        .iter()
        .take(children as usize)
    {
        let mut value = linked.clone();
        value["id"] = child["id"].clone();
        value["feed_range"] = child["feed_range"].clone();
        value["continuation_token"] = child["continuation_token"].clone();
        value["pending_handoff_id"] = Value::Null;
        value["created_by_handoff_id"] = journal["id"].clone();
        value["owner"] = Value::Null;
        value["last_heartbeat_at"] = Value::Null;
        store
            .inner
            .create(
                &fixture.namespace,
                value["id"].as_str().unwrap(),
                serde_json::to_vec(&value)?,
            )
            .await?;
    }
    Ok((journal, parent))
}

#[tokio::test]
async fn handoff_startup_reconciles_partial_children_lost_delete_and_partial_listings() -> Result<()>
{
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
            for deleted in [false, true] {
                let (fixture, store) = fixture(cosmos).await?;
                let (journal, _) =
                    seed_linked_handoff(&fixture, &store, mode, if deleted { 2 } else { 1 })
                        .await?;
                let parent_id = journal["parent"]["id"].as_str().unwrap();
                if deleted {
                    let linked = store
                        .inner
                        .read(&fixture.namespace, parent_id)
                        .await?
                        .unwrap();
                    store
                        .inner
                        .delete(&fixture.namespace, parent_id, &linked.version)
                        .await?;
                }
                *store.omitted.lock().unwrap() = journal["children"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|child| child["id"].as_str().unwrap().to_owned())
                    .collect();
                let processor = fixture.processor(mode)?;
                processor.start().await?;
                store.omitted.lock().unwrap().clear();
                let after = store
                    .inner
                    .read(&fixture.namespace, parent_id)
                    .await?
                    .unwrap();
                assert_eq!(body(&after)["record_type"], "retirement_fence");
                assert_eq!(body(&after)["handoff_id"], journal["id"]);
                let events = store.events.lock().unwrap().clone();
                assert!(events.iter().any(|event| event.stage == Stage::Fence));
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| event.stage == Stage::Acquire)
                        .count(),
                    2
                );
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| event.stage == Stage::Child)
                        .count(),
                    if deleted { 0 } else { 1 }
                );
                let order = fixture.order("reconciled-readback", 7);
                fixture
                    .source
                    .create_item(&order.id, &order.id, &order, None)
                    .await?;
                fixture
                    .written_and_persisted(std::slice::from_ref(&order))
                    .await?;
                processor.stop().await?;
                store.omitted.lock().unwrap().clear();
                fixture.cleanup().await?;
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn absent_parent_reads_cannot_activate_children_or_overwrite_parent_and_missing_successors_fail(
) -> Result<()> {
    for cosmos in [false, true] {
        for missing in [false, true] {
            let (fixture, store) = fixture(cosmos).await?;
            let (journal, parent) = seed_linked_handoff(
                &fixture,
                &store,
                ChangeFeedMode::LatestVersion,
                if missing { 1 } else { 2 },
            )
            .await?;
            let id = &parent.id;
            if missing {
                let current = store.inner.read(&fixture.namespace, id).await?.unwrap();
                store
                    .inner
                    .delete(&fixture.namespace, id, &current.version)
                    .await?;
            } else {
                store.omitted.lock().unwrap().push(id.clone());
                store.stale.lock().unwrap().insert(id.clone(), None);
            }
            let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
            assert!(processor.start().await.is_err());
            assert_eq!(
                store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| event.stage == Stage::Acquire)
                    .count(),
                0
            );
            assert_eq!(
                store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| event.stage == Stage::Fence)
                    .count(),
                0
            );
            assert_eq!(
                store
                    .events
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|event| event.stage == Stage::Child)
                    .count(),
                0
            );
            if !missing {
                store.stale.lock().unwrap().clear();
                store.omitted.lock().unwrap().clear();
                processor.start().await?;
                processor.stop().await?;
            } else {
                assert!(store.inner.read(&fixture.namespace, id).await?.is_none());
                assert!(store
                    .inner
                    .read(
                        &fixture.namespace,
                        journal["children"][1]["id"].as_str().unwrap()
                    )
                    .await?
                    .is_none());
            }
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
                    .any(|event| event.stage == Stage::Fence))
            })
            .await?;
            let descendants = entries(store.inner.as_ref(), &fixture.namespace).await?;
            let unaffected = before
                .iter()
                .find(|entry| {
                    body(entry)["feed_range"]["range"]["max"] == "20000000000000000000000000000000"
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
async fn invalid_handoff_links_and_missing_marker_fail_without_mutation_or_child_activation(
) -> Result<()> {
    for cosmos in [false, true] {
        for invalid in ["incoming", "manifest", "marker"] {
            let (fixture, store) = fixture(cosmos).await?;
            let (journal, _) =
                seed_linked_handoff(&fixture, &store, ChangeFeedMode::LatestVersion, 2).await?;
            let id = match invalid {
                "incoming" => journal["children"][0]["id"].as_str().unwrap(),
                "marker" => ".info",
                _ => journal["id"].as_str().unwrap(),
            };
            let entry = store.inner.read(&fixture.namespace, id).await?.unwrap();
            if invalid == "marker" {
                store
                    .inner
                    .delete(&fixture.namespace, id, &entry.version)
                    .await?;
            } else {
                let mut value = body(&entry);
                if invalid == "incoming" {
                    value["created_by_handoff_id"] = serde_json::json!(".handoff.invalid");
                } else {
                    value["children"][1]["feed_range"]["range"]["min"] =
                        value["children"][0]["feed_range"]["range"]["min"].clone();
                }
                store
                    .inner
                    .replace(
                        &fixture.namespace,
                        id,
                        &entry.version,
                        serde_json::to_vec(&value)?,
                    )
                    .await?;
            }
            let before = entries(store.inner.as_ref(), &fixture.namespace).await?;
            assert!(fixture
                .processor(ChangeFeedMode::LatestVersion)?
                .start()
                .await
                .is_err());
            assert_eq!(
                before,
                entries(store.inner.as_ref(), &fixture.namespace).await?
            );
            assert!(store.events.lock().unwrap().is_empty());
            fixture.cleanup().await?;
        }
    }
    Ok(())
}
