// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md

use super::{cosmos_query_split::force_split_and_wait_with_target, framework};
use async_trait::async_trait;
use azure_core::http::StatusCode;
use azure_data_cosmos::{
    feed::{ChangeFeedProcessorBuilder, ChangeFeedProcessorContext},
    models::{
        ChangeFeedItem, ChangeFeedMetadata, ChangeFeedOperationType, ContainerProperties,
        ThroughputProperties, TimeToLive,
    },
    options::{
        BinaryEncodingOptions, ChangeFeedCheckpointPolicy, ChangeFeedMode, ReadFeedRangesOptions,
    },
    ContainerClient, CosmosClient, CosmosError, CosmosStatus, Result,
};
use azure_data_cosmos_driver::{
    change_feed::{
        ChangeFeedLeaseStore, CosmosLeaseStore, LeaseStoreEntry, LeaseStoreErrorClassification,
        LeaseStoreMutation, LeaseStorePage, LeaseStoreRetryDisposition, LeaseStoreWriteOutcome,
    },
    driver::CosmosDriverRuntime,
    models::{AccountReference, FeedRange, PartitionKey},
    options::{DriverOptions, OperationOptions},
};
use futures::{future::BoxFuture, FutureExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    error::Error,
    future::Future,
    num::NonZeroU32,
    panic::AssertUnwindSafe,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use time::OffsetDateTime;

type TestResult = std::result::Result<(), Box<dyn Error>>;
static SERIAL: async_lock::Mutex<()> = async_lock::Mutex::new(());
static RUNS: OnceLock<Mutex<BTreeMap<String, Arc<Run>>>> = OnceLock::new();

fn failure(message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::Conflict))
        .with_message(message.into())
        .build()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Item {
    id: String,
    pk: String,
    run: String,
    sequence: u32,
    payload: String,
}
#[derive(Clone)]
struct Written {
    item: Item,
    phase: u32,
    started: OffsetDateTime,
    confirmed: OffsetDateTime,
}
#[derive(Clone)]
struct Delivered {
    item: Item,
    lease: String,
    metadata: Option<ChangeFeedMetadata>,
    finished: OffsetDateTime,
    requests_started: Vec<Instant>,
    previous_absent: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Journal,
    Link,
    Child,
    Delete,
    Fence,
    Acquire,
    Checkpoint,
    Other,
}
#[derive(Clone, Debug)]
struct Event {
    action: Action,
    confirmed: bool,
    id: String,
    payload: Value,
    version: String,
    at: Instant,
}
struct Run {
    id: String,
    mode: ChangeFeedMode,
    deferred: bool,
    phase: AtomicU32,
    sequence: AtomicU32,
    stopped: AtomicBool,
    planned: Mutex<Vec<Item>>,
    written: Mutex<Vec<Written>>,
    delivered: Mutex<Vec<Delivered>>,
    errors: Mutex<Vec<String>>,
    events: Mutex<Vec<Event>>,
}
impl Run {
    fn new(mode: ChangeFeedMode, deferred: bool) -> Arc<Self> {
        Arc::new(Self {
            id: uuid::Uuid::new_v4().simple().to_string(),
            mode,
            deferred,
            phase: AtomicU32::new(0),
            sequence: AtomicU32::new(0),
            stopped: AtomicBool::new(false),
            planned: Mutex::new(Vec::new()),
            written: Mutex::new(Vec::new()),
            delivered: Mutex::new(Vec::new()),
            errors: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
        })
    }
    fn next_item(&self) -> Item {
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst);
        let id = format!("{}-{sequence}", self.id);
        Item {
            id: id.clone(),
            pk: id,
            run: self.id.clone(),
            sequence,
            payload: format!("immutable-order-{sequence}"),
        }
    }
    fn check(&self) -> Result<()> {
        let errors = self.errors.lock().unwrap();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(failure(errors.join("; ")))
        }
    }
    fn event(&self, action: Action, confirmed: bool, id: &str, payload: &Value, version: &str) {
        let event = Event {
            action,
            confirmed,
            id: id.into(),
            payload: payload.clone(),
            version: version.into(),
            at: Instant::now(),
        };
        if action != Action::Other && action != Action::Checkpoint {
            println!("CFP split storage: action={action:?}, confirmed={confirmed}, id={id}, version={version}, payload={payload}");
        }
        self.events.lock().unwrap().push(event);
    }
}

fn handle(
    context: ChangeFeedProcessorContext,
    items: Vec<ChangeFeedItem<Item>>,
) -> BoxFuture<'static, Result<()>> {
    async move {
        let id = items
            .first()
            .and_then(ChangeFeedItem::current)
            .ok_or_else(|| failure("immutable-create callback lacks current item"))?
            .run
            .clone();
        let run = RUNS
            .get()
            .and_then(|runs| runs.lock().unwrap().get(&id).cloned())
            .ok_or_else(|| failure("callback belongs to an unknown service-split run"))?;
        let finished = OffsetDateTime::now_utc();
        let requests_started = context
            .diagnostics()
            .requests()
            .iter()
            .map(|request| request.started_at())
            .collect::<Vec<_>>();
        let mut delivered = run.delivered.lock().unwrap();
        for item in items {
            let current = item
                .current()
                .ok_or_else(|| failure("unexpected delete in immutable-create scenario"))?
                .clone();
            if current.run != run.id {
                return Err(failure("cross-workload callback"));
            }
            println!(
                "CFP split callback: id={}, lease={}, metadata={:?}",
                current.id,
                context.lease_token(),
                item.metadata()
            );
            delivered.push(Delivered {
                item: current,
                lease: context.lease_token().into(),
                metadata: item.metadata().cloned(),
                finished,
                requests_started: requests_started.clone(),
                previous_absent: item.previous().is_none(),
            });
        }
        Ok(())
    }
    .boxed()
}

#[derive(Default)]
struct MapStore {
    entries: Mutex<BTreeMap<(String, String), LeaseStoreEntry>>,
    version: AtomicU64,
}
#[async_trait]
impl ChangeFeedLeaseStore for MapStore {
    fn classify_error(&self, _: &CosmosError) -> LeaseStoreErrorClassification {
        LeaseStoreErrorClassification {
            retry_disposition: LeaseStoreRetryDisposition::NonRetryable,
            write_outcome: LeaseStoreWriteOutcome::Unknown,
        }
    }
    async fn read(&self, ns: &str, id: &str) -> Result<Option<LeaseStoreEntry>> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .get(&(ns.into(), id.into()))
            .cloned())
    }
    async fn list(
        &self,
        ns: &str,
        token: Option<&str>,
        limit: NonZeroU32,
    ) -> Result<LeaseStorePage> {
        let mut entries = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .filter(|((namespace, id), _)| {
                namespace == ns && token.is_none_or(|token| id.as_str() > token)
            })
            .map(|(_, entry)| entry.clone())
            .take(limit.get() as usize + 1)
            .collect::<Vec<_>>();
        let more = entries.len() > limit.get() as usize;
        entries.truncate(limit.get() as usize);
        Ok(LeaseStorePage {
            continuation: if more {
                entries.last().map(|entry| entry.id.clone())
            } else {
                None
            },
            entries,
        })
    }
    async fn create(
        &self,
        ns: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let mut entries = self.entries.lock().unwrap();
        let key = (ns.into(), id.into());
        if entries.contains_key(&key) {
            return Ok(LeaseStoreMutation::AlreadyExists);
        }
        let version = self.version.fetch_add(1, Ordering::SeqCst).to_string();
        entries.insert(
            key,
            LeaseStoreEntry {
                id: id.into(),
                payload,
                version: version.clone(),
            },
        );
        Ok(LeaseStoreMutation::Applied(version))
    }
    async fn replace(
        &self,
        ns: &str,
        id: &str,
        version: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let mut entries = self.entries.lock().unwrap();
        let Some(entry) = entries.get_mut(&(ns.into(), id.into())) else {
            return Ok(LeaseStoreMutation::NotFound);
        };
        if entry.version != version {
            return Ok(LeaseStoreMutation::VersionMismatch);
        }
        entry.payload = payload;
        entry.version = self.version.fetch_add(1, Ordering::SeqCst).to_string();
        Ok(LeaseStoreMutation::Applied(entry.version.clone()))
    }
    async fn delete(&self, ns: &str, id: &str, version: &str) -> Result<LeaseStoreMutation<()>> {
        let mut entries = self.entries.lock().unwrap();
        let key = (ns.into(), id.into());
        let Some(entry) = entries.get(&key) else {
            return Ok(LeaseStoreMutation::NotFound);
        };
        if entry.version != version {
            return Ok(LeaseStoreMutation::VersionMismatch);
        }
        entries.remove(&key);
        Ok(LeaseStoreMutation::Applied(()))
    }
}

struct ObservedStore {
    inner: Arc<dyn ChangeFeedLeaseStore>,
    run: Arc<Run>,
    confirmed: Mutex<BTreeMap<String, Value>>,
}
impl ObservedStore {
    fn action(&self, id: &str, value: &Value) -> Action {
        match value["record_type"].as_str() {
            Some("handoff") => Action::Journal,
            Some("retirement_fence") => Action::Fence,
            Some("lease") => {
                let old = self.confirmed.lock().unwrap().get(id).cloned();
                if value["pending_handoff_id"].is_string()
                    && old
                        .as_ref()
                        .is_some_and(|old| old["pending_handoff_id"].is_null())
                {
                    Action::Link
                } else if old.is_none() && value["created_by_handoff_id"].is_string() {
                    Action::Child
                } else if value["created_by_handoff_id"].is_string()
                    && value["owner"].is_string()
                    && old.as_ref().is_some_and(|old| old["owner"].is_null())
                {
                    Action::Acquire
                } else if old
                    .as_ref()
                    .is_some_and(|old| value["continuation_token"] != old["continuation_token"])
                {
                    Action::Checkpoint
                } else {
                    Action::Other
                }
            }
            _ => Action::Other,
        }
    }
    fn applied(
        &self,
        action: Action,
        id: &str,
        value: &Value,
        outcome: &LeaseStoreMutation<String>,
    ) {
        if let LeaseStoreMutation::Applied(version) = outcome {
            self.confirmed
                .lock()
                .unwrap()
                .insert(id.into(), value.clone());
            self.run.event(action, true, id, value, version);
        }
    }
}
#[async_trait]
impl ChangeFeedLeaseStore for ObservedStore {
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification {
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
        let action = self.action(id, &value);
        self.run.event(action, false, id, &value, "");
        let result = self.inner.create(ns, id, payload).await?;
        self.applied(action, id, &value, &result);
        Ok(result)
    }
    async fn replace(
        &self,
        ns: &str,
        id: &str,
        version: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let value: Value = serde_json::from_slice(&payload)?;
        let action = self.action(id, &value);
        self.run.event(action, false, id, &value, version);
        let result = self.inner.replace(ns, id, version, payload).await?;
        self.applied(action, id, &value, &result);
        Ok(result)
    }
    async fn delete(&self, ns: &str, id: &str, version: &str) -> Result<LeaseStoreMutation<()>> {
        self.run
            .event(Action::Delete, false, id, &Value::Null, version);
        let result = self.inner.delete(ns, id, version).await?;
        if matches!(result, LeaseStoreMutation::Applied(())) {
            self.confirmed.lock().unwrap().remove(id);
            self.run
                .event(Action::Delete, true, id, &Value::Null, version);
        }
        Ok(result)
    }
}

async fn write(source: &ContainerClient, run: &Run, item: Item) -> Result<()> {
    let phase = run.phase.load(Ordering::SeqCst);
    let started = OffsetDateTime::now_utc();
    run.planned.lock().unwrap().push(item.clone());
    match tokio::time::timeout(
        Duration::from_secs(30),
        source.create_item(&item.pk, &item.id, &item, None),
    )
    .await
    {
        Ok(Ok(response)) => {
            println!(
                "CFP split write confirmed: phase={phase}, id={}, status={}",
                item.id,
                response.status()
            );
            run.written.lock().unwrap().push(Written {
                item,
                phase,
                started,
                confirmed: OffsetDateTime::now_utc(),
            });
            Ok(())
        }
        result => {
            let message = format!(
                "planned source write {} did not confirm: {result:?}",
                item.id
            );
            run.errors.lock().unwrap().push(message.clone());
            Err(failure(message))
        }
    }
}
async fn wait_until<F, Fut>(run: &Run, deadline: Instant, mut condition: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<bool>>,
{
    tokio::time::timeout_at(deadline.into(), async {
        loop {
            run.check()?;
            if condition().await? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .map_err(|_| failure("CFP service-split observation deadline expired"))?
}
fn body(entry: &LeaseStoreEntry) -> Result<Value> {
    Ok(serde_json::from_slice(&entry.payload)?)
}

fn item_in_range(
    run: &Run,
    definition: &azure_data_cosmos_driver::models::PartitionKeyDefinition,
    range: &FeedRange,
) -> Result<Item> {
    for _ in 0..100_000 {
        let candidate = run.next_item();
        let point = FeedRange::for_partition(PartitionKey::from(candidate.pk.clone()), definition);
        if point.min_inclusive() >= range.min_inclusive()
            && point.min_inclusive() < range.max_exclusive()
        {
            return Ok(candidate);
        }
    }
    Err(failure(
        "could not select an independently written key inside the required interval",
    ))
}

async fn exercise(
    context: &framework::TestRunContext,
    db: &azure_data_cosmos::DatabaseClient,
    source: &ContainerClient,
    driver: &azure_data_cosmos_driver::CosmosDriver,
    store: &ObservedStore,
    namespace: &str,
    budget: (u32, Instant),
) -> TestResult {
    let (target_ru, deadline) = budget;
    let run = &store.run;
    let reference = driver
        .resolve_container(
            db.name().ok_or("unnamed test database")?,
            "cfp-source",
            OperationOptions::default(),
        )
        .await?;
    let initial = driver
        .resolve_all_partition_key_ranges(&reference, true)
        .await?
        .ok_or("initial source topology unavailable")?;
    let initial_count = source
        .read_feed_ranges(Some(
            ReadFeedRangesOptions::default().with_force_refresh(true),
        ))
        .await?
        .len();
    assert_eq!(initial_count, initial.len());
    assert!(
        u64::from(target_ru) > u64::try_from(initial_count)? * 10_000,
        "approved target cannot expand the observed topology; request a larger budget"
    );
    println!("CFP service split initial topology: target_ru={target_ru}, count={initial_count}, ranges={initial:?}");
    wait_until(run, deadline, || async {
        let records = store.confirmed.lock().unwrap();
        Ok(records
            .values()
            .filter(|value| {
                value["record_type"] == "lease" && value["continuation_token"].is_string()
            })
            .count()
            == initial_count)
    })
    .await?;
    let mut baseline = Vec::new();
    for physical in &initial {
        let range = FeedRange::new(
            physical.min_inclusive.clone(),
            physical.max_exclusive.clone(),
        )?;
        let item = item_in_range(run, reference.partition_key_definition(), &range)?;
        write(source, run, item.clone()).await?;
        baseline.push(item);
    }
    wait_until(run, deadline, || async {
        let delivered = run.delivered.lock().unwrap().clone();
        let confirmed = store.confirmed.lock().unwrap();
        Ok(baseline.iter().all(|expected| {
            delivered.iter().any(|delivery| {
                delivery.item == *expected
                    && confirmed.get(&delivery.lease).is_some_and(|value| {
                        value["continuation_token"].is_string()
                            && (run.deferred
                                || value["processed_at"].as_str().is_some_and(|at| {
                                    OffsetDateTime::parse(
                                        at,
                                        &time::format_description::well_known::Rfc3339,
                                    )
                                    .is_ok_and(|at| at >= delivery.finished)
                                }))
                    })
            })
        }))
    })
    .await?;

    let producer = async {
        while !run.stopped.load(Ordering::SeqCst) {
            write(source, run, run.next_item()).await?;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Ok::<_, CosmosError>(())
    };
    let split_and_check = async {
        let result:TestResult=async {
            wait_until(run,deadline,||async {Ok(run.written.lock().unwrap().len()>=baseline.len()+2)}).await?;
            run.phase.store(1,Ordering::SeqCst);
            let triggered=Instant::now();
            println!("CFP service split trigger: starting_count={initial_count}, target_ru={target_ru}");
            let after_count=force_split_and_wait_with_target(context,db,source,"cfp-source",initial_count,target_ru).await?;
            let reference=driver.resolve_container(db.name().unwrap(),"cfp-source",OperationOptions::default()).await?;
            let topology=driver.resolve_all_partition_key_ranges(&reference,true).await?.ok_or("replacement topology unavailable")?;
            println!("CFP service split replacement topology: elapsed={:?}, count={after_count}, ranges={topology:?}",triggered.elapsed());
            assert!(topology.len()>initial_count);
            let parent=initial.iter().find(|old|!topology.iter().any(|new|new.id==old.id)).ok_or("no original physical parent was replaced")?;
            let parent_id=format!("lease.{}.{}",parent.min_inclusive,parent.max_exclusive);
            let mut intersections=topology.iter().filter_map(|physical| {
                let min=physical.min_inclusive.clone().max(parent.min_inclusive.clone());
                let max=physical.max_exclusive.clone().min(parent.max_exclusive.clone());
                (min<max).then_some((min,max))
            }).collect::<Vec<_>>();
            intersections.sort();
            assert!(intersections.len()>1);
            assert_eq!(intersections.first().unwrap().0,parent.min_inclusive);
            assert_eq!(intersections.last().unwrap().1,parent.max_exclusive);
            assert!(intersections.windows(2).all(|pair|pair[0].1==pair[1].0));
            run.phase.store(2,Ordering::SeqCst);
            wait_until(run,deadline,||async {
                Ok(run.events.lock().unwrap().iter().any(|event|event.action==Action::Fence&&event.confirmed&&event.id==parent_id))
            }).await?;
            let journal=run.events.lock().unwrap().iter().find(|event|
                event.action==Action::Journal&&event.confirmed&&event.payload["parent"]["id"]==parent_id)
                .ok_or("CFP did not journal the replaced source parent")?.clone();
            let children=journal.payload["children"].as_array().ok_or("missing child manifest")?.clone();
            assert_eq!(children.len(),intersections.len());
            for (child,(min,max)) in children.iter().zip(&intersections) {
                assert_eq!(child["id"],format!("lease.{min}.{max}"));
                assert_eq!(child["feed_range"]["range"]["min"],min.to_string());
                assert_eq!(child["feed_range"]["range"]["max"],max.to_string());
                let child_range=FeedRange::new(min.clone(),max.clone())?;
                let item=item_in_range(run,reference.partition_key_definition(),&child_range)?;
                write(source,run,item.clone()).await?;
                wait_until(run,deadline,||async {
                    let delivered=run.delivered.lock().unwrap().clone();
                    let Some(delivered)=delivered.iter().find(|entry|entry.item==item&&entry.lease==child["id"].as_str().unwrap()) else {return Ok(false);};
                    if run.deferred {return Ok(true);}
                    let saved=store.inner.read(namespace,&delivered.lease).await?.ok_or_else(||failure("post-split lease missing"))?;
                    let saved=body(&saved)?;
                    Ok(saved["continuation_token"].is_string() && saved["continuation_token"]!=child["continuation_token"]
                        && saved["processed_at"].as_str().is_some_and(|value|OffsetDateTime::parse(value,&time::format_description::well_known::Rfc3339)
                            .is_ok_and(|at|at>=delivered.finished)))
                }).await?;
            }
            Ok(())
        }.await;
        run.stopped.store(true, Ordering::SeqCst);
        result
    };
    let (produced, recovered) = futures::join!(producer, split_and_check);
    produced?;
    recovered?;
    wait_until(run, deadline, || async {
        let written = run.written.lock().unwrap();
        let delivered = run.delivered.lock().unwrap();
        Ok(written
            .iter()
            .all(|expected| delivered.iter().any(|actual| actual.item == expected.item)))
    })
    .await?;
    verify(run)?;
    Ok(())
}

fn verify(run: &Run) -> Result<()> {
    let planned = run.planned.lock().unwrap().clone();
    let written = run.written.lock().unwrap().clone();
    let delivered = run.delivered.lock().unwrap().clone();
    assert_eq!(
        planned.len(),
        written.len(),
        "every planned write must confirm"
    );
    for phase in 0..3 {
        assert!(
            written.iter().any(|item| item.phase == phase),
            "no confirmed writes in phase {phase}"
        );
    }
    let expected = written
        .iter()
        .map(|entry| (entry.item.id.clone(), entry))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(expected.len(), written.len());
    for item in &planned {
        assert_eq!(
            &expected
                .get(&item.id)
                .ok_or_else(|| failure("planned write did not confirm"))?
                .item,
            item
        );
    }
    let events = run.events.lock().unwrap().clone();
    let mut counts = BTreeMap::new();
    let mut positions = BTreeMap::new();
    for actual in &delivered {
        let expected = expected
            .get(&actual.item.id)
            .ok_or_else(|| failure("unplanned callback item"))?;
        assert_eq!(actual.item, expected.item);
        *counts.entry(actual.item.id.clone()).or_insert(0_u32) += 1;
        if run.mode == ChangeFeedMode::AllVersionsAndDeletes {
            let metadata = actual
                .metadata
                .as_ref()
                .ok_or_else(|| failure("AVAD Create lacks metadata"))?;
            assert_eq!(
                metadata.operation_type(),
                Some(ChangeFeedOperationType::Create)
            );
            assert!(metadata.lsn().is_some(), "AVAD Create lacks LSN");
            let crts = metadata
                .conflict_resolution_timestamp()
                .ok_or_else(|| failure("AVAD Create lacks crts"))?;
            assert!(
                crts.as_secs()
                    >= u64::try_from(expected.started.unix_timestamp().saturating_sub(2))
                        .map_err(|_| failure("invalid write clock"))?
            );
            assert!(
                actual.previous_absent,
                "no retained-image policy is configured for these creates"
            );
            let position = (metadata.lsn(), metadata.conflict_resolution_timestamp());
            if let Some(previous) = positions.insert(actual.item.id.clone(), position) {
                assert_eq!(
                    previous, position,
                    "replay metadata must identify the same immutable create"
                );
            }
            assert!(
                crts.as_secs()
                    <= u64::try_from(actual.finished.unix_timestamp().saturating_add(2))
                        .map_err(|_| failure("invalid callback clock"))?
            );
            assert!(
                actual
                    .metadata
                    .as_ref()
                    .and_then(ChangeFeedMetadata::time_to_live_expired)
                    != Some(true)
            );
        }
    }
    assert!(written
        .iter()
        .all(|entry| counts.contains_key(&entry.item.id)));
    for journal in events
        .iter()
        .filter(|event| event.action == Action::Journal && event.confirmed)
    {
        let parent = journal.payload["parent"]["id"]
            .as_str()
            .ok_or_else(|| failure("journal parent missing"))?;
        let find = |action, confirmed, id: &str| {
            events
                .iter()
                .find(|event| {
                    event.action == action && event.confirmed == confirmed && event.id == id
                })
                .ok_or_else(|| {
                    failure(format!("missing {action:?} confirmed={confirmed} for {id}"))
                })
        };
        let link = find(Action::Link, true, parent)?;
        let delete = find(Action::Delete, false, parent)?;
        let deleted = find(Action::Delete, true, parent)?;
        let fence = find(Action::Fence, true, parent)?;
        let progress = events
            .iter()
            .rev()
            .find(|event| {
                event.id == parent
                    && event.confirmed
                    && event.action == Action::Checkpoint
                    && event.at < journal.at
            })
            .ok_or_else(|| {
                failure("split parent has no confirmed saved progress before preparation")
            })?;
        assert_eq!(
            journal.payload["parent"]["continuation_token"],
            progress.payload["continuation_token"]
        );
        assert_eq!(
            journal.payload["parent"]["processed_at"],
            progress.payload["processed_at"]
        );
        if run.deferred {
            let persisted = OffsetDateTime::parse(
                progress.payload["processed_at"]
                    .as_str()
                    .ok_or_else(|| failure("Deferred baseline lacks processing timestamp"))?,
                &time::format_description::well_known::Rfc3339,
            )
            .map_err(|error| failure(format!("invalid persisted processing timestamp: {error}")))?;
            assert!(
                delivered
                    .iter()
                    .any(|entry| entry.lease == parent && entry.finished > persisted),
                "Deferred split must have acknowledged parent progress newer than its durable seed"
            );
            assert!(
                events.iter().all(|event| event.id != parent
                    || event.action != Action::Checkpoint
                    || event.at <= progress.at
                    || event.at >= delete.at),
                "handoff must not add a parent catch-up checkpoint"
            );
        }
        let authority = events
            .iter()
            .rev()
            .find(|event| {
                event.id == parent
                    && event.confirmed
                    && event.action != Action::Delete
                    && event.at < delete.at
            })
            .ok_or_else(|| failure("retirement authority was not observed"))?;
        assert_eq!(
            delete.version, authority.version,
            "delete must use the latest confirmed parent version"
        );
        assert!(
            journal.at < link.at
                && link.at < delete.at
                && delete.at <= deleted.at
                && deleted.at < fence.at
        );
        assert!(!delete.version.is_empty());
        for child in journal.payload["children"]
            .as_array()
            .ok_or_else(|| failure("manifest missing"))?
        {
            let id = child["id"]
                .as_str()
                .ok_or_else(|| failure("child id missing"))?;
            let created = find(Action::Child, true, id)?;
            assert!(link.at < created.at && created.at < delete.at);
            let acquire = find(Action::Acquire, false, id)?;
            let acquired = find(Action::Acquire, true, id)?;
            assert!(fence.at < acquire.at && acquire.at <= acquired.at);
            assert_eq!(
                created.payload["continuation_token"],
                child["continuation_token"]
            );
            assert_eq!(
                created.payload["processed_at"],
                journal.payload["parent"]["processed_at"]
            );
            assert!(
                created.payload["owner"].is_null()
                    && created.payload["last_heartbeat_at"].is_null()
            );
            assert_eq!(created.payload["created_by_handoff_id"], journal.id);
            let child_delivery = delivered
                .iter()
                .filter(|entry| entry.lease == id)
                .collect::<Vec<_>>();
            assert!(
                !child_delivery.is_empty(),
                "every child must process post-split data"
            );
            for item in child_delivery {
                assert!(!item.requests_started.is_empty());
                assert!(
                    item.requests_started
                        .iter()
                        .all(|start| *start >= acquired.at),
                    "child request began before its acquisition confirmed"
                );
            }
        }
    }
    assert!(
        events
            .iter()
            .any(|event| event.action == Action::Journal && event.confirmed),
        "no actual CFP handoff"
    );
    println!("CFP service split readback: mode={:?},planned={},confirmed={},callbacks={},replays={:?},write_confirmation_window={:?}..{:?}",
        run.mode,planned.len(),written.len(),delivered.len(),counts.iter().filter(|(_,count)|**count>1).collect::<Vec<_>>(),
        written.first().map(|entry|entry.confirmed),written.last().map(|entry|entry.confirmed));
    Ok(())
}

async fn run_case(mode: ChangeFeedMode, cosmos: bool) -> TestResult {
    run_case_with_policy(mode, cosmos, false).await
}

async fn verify_durable_children(store: &ObservedStore, namespace: &str, run: &Run) -> TestResult {
    let events = run.events.lock().unwrap().clone();
    let deliveries = run.delivered.lock().unwrap().clone();
    for journal in events
        .iter()
        .filter(|event| event.action == Action::Journal && event.confirmed)
    {
        for child in journal.payload["children"]
            .as_array()
            .ok_or("missing child manifest")?
        {
            let id = child["id"].as_str().ok_or("missing child id")?;
            let last = deliveries
                .iter()
                .filter(|entry| entry.lease == id)
                .map(|entry| entry.finished)
                .max()
                .ok_or("child never delivered")?;
            let stored = store
                .inner
                .read(namespace, id)
                .await?
                .ok_or("child checkpoint missing")?;
            let saved = body(&stored)?;
            assert_ne!(saved["continuation_token"], child["continuation_token"]);
            let processed_at = OffsetDateTime::parse(
                saved["processed_at"]
                    .as_str()
                    .ok_or("child processing timestamp missing")?,
                &time::format_description::well_known::Rfc3339,
            )?;
            assert!(processed_at >= last);
            assert!(saved["owner"].is_null());
            println!("CFP split durable child after stop: id={id},processed_at={processed_at},continuation_changed=true,owner=null");
        }
    }
    Ok(())
}

async fn run_case_with_policy(mode: ChangeFeedMode, cosmos: bool, deferred: bool) -> TestResult {
    let _serial = SERIAL.lock().await;
    let target_ru = std::env::var("COSMOS_CFP_SPLIT_APPROVED_TARGET_RU")
        .map_err(|_| "explicit source throughput approval is required")?
        .parse::<u32>()?;
    let seconds = std::env::var("COSMOS_CFP_SPLIT_APPROVED_SECONDS")
        .map_err(|_| "explicit finite scenario-duration approval is required")?
        .parse::<u64>()?;
    if seconds <= 18 * 60 || seconds > 40 * 60 {
        return Err("scenario budget must allow 15-minute split observation plus cleanup, within 40 minutes".into());
    }
    if std::env::var("AZURE_COSMOS_TEST_MODE").as_deref() != Ok("required") {
        return Err("set AZURE_COSMOS_TEST_MODE=required; skipped/missing configuration is not live split coverage".into());
    }
    if framework::targets_emulator() {
        return Err("CFP service split requires a real service backend".into());
    }
    let cleanup_probe = Arc::new(Mutex::new(None));
    let probe = cleanup_probe.clone();
    let result=framework::TestClient::run_with_options(async |context| {
        *probe.lock().unwrap()=Some((context.client().clone(),context.db_name()));
        println!("CFP service split resources: database={},source=cfp-source,dedicated_initial_ru=1000,target_ru={target_ru},budget_seconds={seconds},cosmos_provider={cosmos},mode={mode:?},deferred={deferred}",context.db_name());
        let deadline=Instant::now()+Duration::from_secs(seconds-180);
        let database=context.create_db().await?;
        let db=&database;
        let source=context.create_container(db,ContainerProperties::new("cfp-source","/id".into()),Some(ThroughputProperties::manual(1000))).await?;
        context.create_container(db,ContainerProperties::new("cfp-leases","/id".into()).with_default_ttl(TimeToLive::NoDefault),
            Some(ThroughputProperties::manual(400))).await?;
        let connection=framework::resolve_connection_string().ok_or("key-auth split comparison requires a configured connection string")?;
        let account=AccountReference::with_account_key(connection.account_endpoint().parse()?,connection.account_key().clone());
        let runtime=CosmosDriverRuntime::builder().build().await?;
        let mut options=OperationOptions::default();
        options.binary_encoding=Some(BinaryEncodingOptions::new().with_enabled(false));
        let lease_driver=runtime.create_driver(DriverOptions::builder(account.clone()).with_operation_options(options.clone()).build()).await?;
        let reference=lease_driver.resolve_container(db.name().ok_or("unnamed test database")?,"cfp-leases",OperationOptions::default()).await?;
        let inner:Arc<dyn ChangeFeedLeaseStore>=if cosmos{Arc::new(CosmosLeaseStore::new(lease_driver,reference))}else{Arc::new(MapStore::default())};
        let run=Run::new(mode,deferred);
        let store=Arc::new(ObservedStore {inner,run:run.clone(),confirmed:Mutex::new(BTreeMap::new())});
        let driver=runtime.create_driver(DriverOptions::builder(account).with_operation_options(options)
            .with_change_feed_lease_store(store.clone()).build()).await?;
        let reference=driver.resolve_container(db.name().unwrap(),"cfp-source",OperationOptions::default()).await?;
        let account_id = reference
            .account()
            .endpoint()
            .host_str()
            .ok_or("source host missing")?
            .split('.')
            .next()
            .ok_or("source account ID missing")?
            .to_ascii_lowercase();
        let namespace = format!(
            "{}|{account_id}|{}|{}",
            run.id,
            reference.database_rid(),
            reference.rid()
        );
        let client=CosmosClient::from(driver.clone());
        let monitored=client.database_client(db.name().unwrap()).container_client("cfp-source",None).await?;
        let worker = ChangeFeedProcessorBuilder::new(
            mode,
            monitored,
            azure_data_cosmos::options::LeaseStoreOptions::DriverConfigured,&run.id,"worker",handle)
            .with_checkpoint_policy(if deferred {ChangeFeedCheckpointPolicy::Deferred {max_interval:Duration::from_secs(86_400)}} else {ChangeFeedCheckpointPolicy::Eager})
            .with_feed_poll_delay(Duration::from_millis(100)).build()?;
        RUNS.get_or_init(Default::default).lock().unwrap().insert(run.id.clone(),run.clone());
        let outcome=AssertUnwindSafe(tokio::time::timeout_at(deadline.into(),async {
            worker.start().await?;
            exercise(context,db,&source,&driver,&store,&namespace,(target_ru,deadline)).await
        })).catch_unwind().await;
        run.stopped.store(true,Ordering::SeqCst);
        let stopped=tokio::time::timeout(Duration::from_secs(90),worker.stop()).await;
        RUNS.get().unwrap().lock().unwrap().remove(&run.id);
        println!("CFP service split settlement: local_started={},stop={stopped:?}",worker.is_started());
        let outcome=match outcome {
            Ok(Ok(result))=>result,
            Ok(Err(_))=>Err("service-split scenario exceeded its approved finite execution window".into()),
            Err(_)=>Err("service-split assertion panicked; preserving failure after tracked cleanup".into()),
        };
        if let Err(error)=&outcome {eprintln!("CFP service split failed: {error}");}
        match stopped {
            Ok(Ok(()))=>{
                outcome?;
                tokio::time::timeout(Duration::from_secs(30),verify_durable_children(&store,&namespace,&run)).await
                    .map_err(|_|"durable child readback deadline expired")?
            },
            other=>Err(format!("scenario={outcome:?}; shutdown={other:?}; cleanup unconfirmed").into()),
        }
    },framework::TestOptions::new().with_timeout(Duration::from_secs(seconds))
        .with_binary_encoding(BinaryEncodingOptions::new().with_enabled(false))).await;
    let probe = cleanup_probe.lock().unwrap().take();
    let cleanup = if let Some((client, name)) = probe {
        match tokio::time::timeout(
            Duration::from_secs(60),
            client.database_client(&name).read(None),
        )
        .await
        {
            Ok(Err(error))
                if error.status().status_code() == StatusCode::NotFound
                    && error
                        .status()
                        .sub_status()
                        .is_none_or(|sub| u16::from(sub) == 0) =>
            {
                println!("CFP split independent cleanup read: database={name},status=404");
                Ok(())
            }
            other => Err(format!(
                "independent absence check failed for {name}: {other:?}"
            )),
        }
    } else {
        Err(
            "test did not execute resource setup; missing configuration is not passed coverage"
                .into(),
        )
    };
    match (result, cleanup) {
        (Ok(()), Ok(())) => Ok(()),
        (result, cleanup) => {
            Err(format!("scenario={result:?}; independent_cleanup={cleanup:?}").into())
        }
    }
}

#[tokio::test]
#[ignore = "requires explicit dedicated throughput/duration approval and real Cosmos"]
async fn cfp_service_split_latest_hashmap() -> TestResult {
    run_case(ChangeFeedMode::LatestVersion, false).await
}
#[tokio::test]
#[ignore = "requires explicit dedicated throughput/duration approval and real Cosmos"]
async fn cfp_service_split_latest_cosmos() -> TestResult {
    run_case(ChangeFeedMode::LatestVersion, true).await
}
#[tokio::test]
#[ignore = "requires explicit dedicated throughput/duration approval and AVAD-enabled real Cosmos"]
async fn cfp_service_split_avad_hashmap() -> TestResult {
    run_case(ChangeFeedMode::AllVersionsAndDeletes, false).await
}
#[tokio::test]
#[ignore = "requires explicit dedicated throughput/duration approval and AVAD-enabled real Cosmos"]
async fn cfp_service_split_avad_cosmos() -> TestResult {
    run_case(ChangeFeedMode::AllVersionsAndDeletes, true).await
}

#[tokio::test]
#[ignore = "requires explicit dedicated throughput/duration approval and real Cosmos"]
async fn cfp_service_split_deferred_latest_hashmap() -> TestResult {
    run_case_with_policy(ChangeFeedMode::LatestVersion, false, true).await
}
#[tokio::test]
#[ignore = "requires explicit dedicated throughput/duration approval and real Cosmos"]
async fn cfp_service_split_deferred_latest_cosmos() -> TestResult {
    run_case_with_policy(ChangeFeedMode::LatestVersion, true, true).await
}
#[tokio::test]
#[ignore = "requires explicit dedicated throughput/duration approval and AVAD-enabled real Cosmos"]
async fn cfp_service_split_deferred_avad_hashmap() -> TestResult {
    run_case_with_policy(ChangeFeedMode::AllVersionsAndDeletes, false, true).await
}
#[tokio::test]
#[ignore = "requires explicit dedicated throughput/duration approval and AVAD-enabled real Cosmos"]
async fn cfp_service_split_deferred_avad_cosmos() -> TestResult {
    run_case_with_policy(ChangeFeedMode::AllVersionsAndDeletes, true, true).await
}

#[cfg(test)]
mod tests {
    use super::{verify, Action, Delivered, Event, Run, Written};
    use azure_data_cosmos::options::ChangeFeedMode;
    use serde_json::json;
    use std::{
        panic::AssertUnwindSafe,
        sync::Arc,
        time::{Duration, Instant},
    };
    use time::OffsetDateTime;

    fn observation() -> Arc<Run> {
        let run = Run::new(ChangeFeedMode::LatestVersion, false);
        let base = Instant::now();
        let events=vec![
            (Action::Checkpoint,true,"parent",json!({"continuation_token":"parent-progress","processed_at":null})),
            (Action::Journal,true,"journal",json!({"parent":{"id":"parent","processed_at":null,"continuation_token":"parent-progress"},
                "children":[{"id":"a","continuation_token":"seed"},{"id":"b","continuation_token":"seed"}]})),
            (Action::Link,true,"parent",json!({})),
            (Action::Child,true,"a",json!({"continuation_token":"seed","processed_at":null,"owner":null,"last_heartbeat_at":null,"created_by_handoff_id":"journal"})),
            (Action::Child,true,"b",json!({"continuation_token":"seed","processed_at":null,"owner":null,"last_heartbeat_at":null,"created_by_handoff_id":"journal"})),
            (Action::Delete,false,"parent",json!({})),
            (Action::Delete,true,"parent",json!({})),
            (Action::Fence,true,"parent",json!({})),
            (Action::Acquire,false,"a",json!({})),
            (Action::Acquire,true,"a",json!({})),
            (Action::Acquire,false,"b",json!({})),
            (Action::Acquire,true,"b",json!({})),
        ].into_iter().enumerate().map(|(index,(action,confirmed,id,payload))|
            Event {action,confirmed,id:id.into(),payload,version:"confirmed-version".into(),
                at:base+Duration::from_millis(u64::try_from(index).unwrap())}).collect();
        *run.events.lock().unwrap() = events;
        for phase in 0..3 {
            let item = run.next_item();
            run.planned.lock().unwrap().push(item.clone());
            run.written.lock().unwrap().push(Written {
                item: item.clone(),
                phase,
                started: OffsetDateTime::now_utc(),
                confirmed: OffsetDateTime::now_utc(),
            });
            run.delivered.lock().unwrap().push(Delivered {
                item,
                lease: if phase == 1 { "b" } else { "a" }.into(),
                metadata: None,
                finished: OffsetDateTime::now_utc(),
                requests_started: vec![base + Duration::from_millis(20)],
                previous_absent: true,
            });
        }
        run
    }

    fn rejected(run: &Run) -> bool {
        match std::panic::catch_unwind(AssertUnwindSafe(|| verify(run))) {
            Ok(result) => result.is_err(),
            Err(_) => true,
        }
    }

    #[test]
    fn replay_does_not_remove_items_from_the_independent_write_oracle() {
        let run = observation();
        let replay = run.delivered.lock().unwrap()[0].clone();
        run.delivered.lock().unwrap().push(replay);
        verify(&run).unwrap();
    }

    #[test]
    fn readback_rejects_missing_items_and_payload_changes() {
        let missing = observation();
        missing.delivered.lock().unwrap().pop();
        assert!(rejected(&missing));
        let changed = observation();
        changed.delivered.lock().unwrap()[0].item.payload = "wrong payload".into();
        assert!(rejected(&changed));
    }

    #[test]
    fn handoff_order_rejects_early_activation_and_unconfirmed_successors() {
        let early = observation();
        {
            let mut events = early.events.lock().unwrap();
            let acquire = events
                .iter()
                .position(|event| event.action == Action::Acquire && !event.confirmed)
                .unwrap();
            events[acquire].at = events[0].at;
        }
        assert!(rejected(&early));
        let incomplete = observation();
        {
            let mut events = incomplete.events.lock().unwrap();
            events
                .iter_mut()
                .find(|event| event.action == Action::Child && event.id == "b")
                .unwrap()
                .confirmed = false;
        }
        assert!(rejected(&incomplete));
        let premature_read = observation();
        premature_read.delivered.lock().unwrap()[0].requests_started =
            vec![Instant::now() - Duration::from_secs(1)];
        assert!(rejected(&premature_read));
    }
}
