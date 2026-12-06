// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/03-single-lease-ownership.md

use super::{
    body, cleanup, context, driver, entries, options, test_error, ChangeFeedLeaseStore,
    LeaseStoreEntry, LeaseStoreErrorClassification, LeaseStoreMutation, LeaseStoreRetryDisposition,
    LeaseStoreWriteOutcome, NonZeroU32, NonZeroUsize, PartitionKeyRange, Result, Setup, StatusCode,
};
use async_trait::async_trait;
use azure_data_cosmos_driver::change_feed::processor::ownership::test_support::{
    release_lease, OwnershipTestClock,
};
use futures::{channel::oneshot, FutureExt};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use time::OffsetDateTime;

const IDS: [&str; 3] = ["-40", "40-80", "80-FF"];

async fn prepare(cosmos: bool) -> Result<(Setup, Arc<dyn ChangeFeedLeaseStore>, String)> {
    let setup = Setup::new(cosmos).await?;
    let store = setup.provider().await?;
    let ctx = context();
    ctx.set_ranges(vec![
        PartitionKeyRange::new("0".into(), "".try_into().unwrap(), "40".try_into().unwrap()),
        PartitionKeyRange::new(
            "1".into(),
            "40".try_into().unwrap(),
            "80".try_into().unwrap(),
        ),
        PartitionKeyRange::new(
            "2".into(),
            "80".try_into().unwrap(),
            "FF".try_into().unwrap(),
        ),
    ]);
    ctx.run(
        store.as_ref(),
        &options("initializer"),
        NonZeroUsize::new(3).unwrap(),
    )
    .await?;
    for id in IDS {
        let entry = store.read(ctx.namespace(), id).await?.unwrap();
        let mut value = body(&entry);
        value["continuation_token"] = json!("saved-continuation");
        value["processed_at"] = json!("2026-11-20T18:39:00Z");
        assert!(matches!(
            store
                .replace(
                    ctx.namespace(),
                    id,
                    &entry.version,
                    serde_json::to_vec(&value)?
                )
                .await?,
            LeaseStoreMutation::Applied(_)
        ));
    }
    Ok((setup, store, ctx.namespace().into()))
}

fn assert_progress(value: &Value) {
    assert_eq!(value["continuation_token"], "saved-continuation");
    assert_eq!(value["processed_at"], "2026-11-20T18:39:00Z");
    assert!(value.get("heartbeat_at").is_none());
}

#[derive(Clone)]
struct Fault {
    id: String,
    remaining: u32,
    retry: LeaseStoreRetryDisposition,
    outcome: LeaseStoreWriteOutcome,
}
#[derive(Debug)]
struct Injected(LeaseStoreErrorClassification);
impl std::fmt::Display for Injected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ownership injected failure")
    }
}
impl std::error::Error for Injected {}

#[derive(Default)]
struct Observation {
    calls: HashMap<String, u32>,
    applied: HashMap<String, u32>,
    active: HashMap<String, u32>,
    peak: HashMap<String, u32>,
    versions: HashMap<String, Vec<String>>,
    held: u32,
}

struct HeldWrite {
    id: String,
    after_calls: u32,
    wait: futures::future::Shared<oneshot::Receiver<()>>,
}

struct ObservedStore {
    inner: Arc<dyn ChangeFeedLeaseStore>,
    observation: Arc<Mutex<Observation>>,
    fault: Mutex<Option<Fault>>,
    hold: Mutex<Option<HeldWrite>>,
}
impl ObservedStore {
    fn new(inner: Arc<dyn ChangeFeedLeaseStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            observation: Arc::new(Mutex::new(Observation::default())),
            fault: Mutex::new(None),
            hold: Mutex::new(None),
        })
    }
    fn hold(&self, id: &str) -> oneshot::Sender<()> {
        self.hold_after(id, self.calls(id))
    }

    fn hold_after(&self, id: &str, calls: u32) -> oneshot::Sender<()> {
        let (send, wait) = oneshot::channel();
        *self.hold.lock().unwrap() = Some(HeldWrite {
            id: id.into(),
            after_calls: calls,
            wait: wait.shared(),
        });
        send
    }
    fn fault(
        &self,
        id: &str,
        count: u32,
        retry: LeaseStoreRetryDisposition,
        outcome: LeaseStoreWriteOutcome,
    ) {
        *self.fault.lock().unwrap() = Some(Fault {
            id: id.into(),
            remaining: count,
            retry,
            outcome,
        });
    }
    fn calls(&self, id: &str) -> u32 {
        *self.observation.lock().unwrap().calls.get(id).unwrap_or(&0)
    }
    fn applied(&self, id: &str) -> u32 {
        *self
            .observation
            .lock()
            .unwrap()
            .applied
            .get(id)
            .unwrap_or(&0)
    }
    fn held(&self) -> u32 {
        self.observation.lock().unwrap().held
    }
}

struct InFlight {
    observation: Arc<Mutex<Observation>>,
    id: String,
}
impl Drop for InFlight {
    fn drop(&mut self) {
        *self
            .observation
            .lock()
            .unwrap()
            .active
            .get_mut(&self.id)
            .unwrap() -= 1;
    }
}

#[async_trait]
impl ChangeFeedLeaseStore for ObservedStore {
    fn classify_error(&self, error: &super::CosmosError) -> LeaseStoreErrorClassification {
        let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
        while let Some(source) = cause {
            if let Some(injected) = source.downcast_ref::<Injected>() {
                return injected.0;
            }
            cause = source.source();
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
    ) -> Result<driver::LeaseStorePage> {
        self.inner.list(ns, token, limit).await
    }
    async fn create(
        &self,
        ns: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        self.inner.create(ns, id, payload).await
    }
    async fn delete(&self, ns: &str, id: &str, version: &str) -> Result<LeaseStoreMutation<()>> {
        self.inner.delete(ns, id, version).await
    }
    async fn replace(
        &self,
        ns: &str,
        id: &str,
        version: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        {
            let mut observation = self.observation.lock().unwrap();
            *observation.calls.entry(id.into()).or_default() += 1;
            observation
                .versions
                .entry(id.into())
                .or_default()
                .push(version.into());
            let active = observation.active.entry(id.into()).or_default();
            *active += 1;
            let active = *active;
            let peak = observation.peak.entry(id.into()).or_default();
            *peak = (*peak).max(active);
        }
        let _active = InFlight {
            observation: self.observation.clone(),
            id: id.into(),
        };
        let held = {
            let mut hold = self.hold.lock().unwrap();
            if hold
                .as_ref()
                .is_some_and(|held| held.id == id && self.calls(id) > held.after_calls)
            {
                hold.take()
            } else {
                None
            }
        };
        if let Some(held) = held {
            self.observation.lock().unwrap().held += 1;
            held.wait
                .await
                .map_err(|_| test_error("ownership barrier was canceled"))?;
        }
        let fault = {
            let mut fault = self.fault.lock().unwrap();
            match fault.as_mut() {
                Some(fault) if fault.id == id && fault.remaining > 0 => {
                    fault.remaining -= 1;
                    Some(fault.clone())
                }
                _ => None,
            }
        };
        if fault
            .as_ref()
            .is_none_or(|fault| fault.outcome == LeaseStoreWriteOutcome::Unknown)
        {
            let result = self.inner.replace(ns, id, version, payload).await?;
            if matches!(&result, LeaseStoreMutation::Applied(_)) {
                *self
                    .observation
                    .lock()
                    .unwrap()
                    .applied
                    .entry(id.into())
                    .or_default() += 1;
            }
            if fault.is_none() {
                return Ok(result);
            }
            assert!(
                matches!(result, LeaseStoreMutation::Applied(_)),
                "response loss requires a real applied write"
            );
        }
        let fault = fault.unwrap();
        Err(super::CosmosError::builder()
            .with_status(super::CosmosStatus::new(StatusCode::ServiceUnavailable))
            .with_source(Injected(LeaseStoreErrorClassification {
                retry_disposition: fault.retry,
                write_outcome: fault.outcome,
            }))
            .build())
    }
}

async fn wait_until(mut reached: impl FnMut() -> bool) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(90), async {
        while !reached() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| test_error("ownership test did not reach its provider barrier"))
}

#[tokio::test]
async fn acquire_renew_release_preserve_progress_and_historical_heartbeat() -> Result<()> {
    for cosmos in [false, true] {
        let (setup, store, ns) = prepare(cosmos).await?;
        let observed = ObservedStore::new(store.clone());
        let clock = OwnershipTestClock::new(OffsetDateTime::UNIX_EPOCH);
        let before = store.read(&ns, IDS[0]).await?.unwrap();
        let acquisition = clock
            .acquire(observed.clone(), &ns, "worker", IDS[0])
            .await?;
        let acquired = store.read(&ns, IDS[0]).await?.unwrap();
        assert_ne!(acquired.version, before.version);
        assert_eq!(body(&acquired)["owner"], "worker");
        assert_eq!(body(&acquired)["last_heartbeat_at"], "1970-01-01T00:00:00Z");
        assert_eq!(body(&acquired)["feed_range"], body(&before)["feed_range"]);
        assert_progress(&body(&acquired));
        clock.adjust_utc(time::Duration::seconds(20));
        assert_eq!(acquisition.renewal_due_in().await, Duration::from_secs(10));
        clock.advance_monotonic(Duration::from_secs(10));
        assert_eq!(acquisition.renewal_due_in().await, Duration::ZERO);
        acquisition.heartbeat().await?;
        let renewed = store.read(&ns, IDS[0]).await?.unwrap();
        assert_ne!(renewed.version, acquired.version);
        assert_eq!(body(&renewed)["last_heartbeat_at"], "1970-01-01T00:00:20Z");
        acquisition.release().await?;
        let released = store.read(&ns, IDS[0]).await?.unwrap();
        assert!(body(&released)["owner"].is_null());
        assert_eq!(
            body(&released)["last_heartbeat_at"],
            body(&renewed)["last_heartbeat_at"]
        );
        assert_progress(&body(&released));
        assert_eq!(
            observed.observation.lock().unwrap().versions[IDS[0]],
            vec![before.version, acquired.version, renewed.version]
        );
        assert!(!acquisition.is_owned().await);
        let previous_release = released.clone();
        clock.advance(Duration::from_secs(100));
        let next = clock.acquire(store.clone(), &ns, "worker", IDS[0]).await?;
        assert_ne!(next.confirmed().await.1, previous_release.version);
        assert_ne!(
            body(&store.read(&ns, IDS[0]).await?.unwrap())["last_heartbeat_at"],
            body(&previous_release)["last_heartbeat_at"]
        );
        next.release().await?;
        setup.assert_no_feed_polls();
        cleanup(store.as_ref(), &ns).await?;
    }
    Ok(())
}

#[tokio::test]
async fn expiry_conflicts_missing_and_old_contexts_fail_closed() -> Result<()> {
    for cosmos in [false, true] {
        let (setup, store, ns) = prepare(cosmos).await?;
        let clock = OwnershipTestClock::new(OffsetDateTime::UNIX_EPOCH);
        let expired = clock.acquire(store.clone(), &ns, "worker", IDS[0]).await?;
        let baseline = store.read(&ns, IDS[0]).await?.unwrap();
        clock.advance(Duration::from_secs(90));
        assert!(expired.is_owned().await);
        clock.advance(Duration::from_nanos(1));
        assert!(!expired.is_owned().await);
        assert!(expired.heartbeat().await.is_err());
        assert!(expired.release().await.is_err());
        assert_eq!(store.read(&ns, IDS[0]).await?.unwrap(), baseline);
        for recreate in [false, true] {
            let id = if recreate { IDS[2] } else { IDS[1] };
            let old = clock
                .acquire(store.clone(), &ns, "reused-worker", id)
                .await?;
            let old_entry = store.read(&ns, id).await?.unwrap();
            let mut value = body(&old_entry);
            value["owner"] = json!("replacement");
            if recreate {
                assert_eq!(
                    store.delete(&ns, id, &old_entry.version).await?,
                    LeaseStoreMutation::Applied(())
                );
                assert!(matches!(
                    store.create(&ns, id, serde_json::to_vec(&value)?).await?,
                    LeaseStoreMutation::Applied(_)
                ));
            } else {
                assert!(matches!(
                    store
                        .replace(&ns, id, &old_entry.version, serde_json::to_vec(&value)?)
                        .await?,
                    LeaseStoreMutation::Applied(_)
                ));
            }
            let replacement = store.read(&ns, id).await?.unwrap();
            assert_eq!(
                old.heartbeat().await.unwrap_err().status().status_code(),
                StatusCode::PreconditionFailed
            );
            assert!(old.release().await.is_err());
            assert!(clock
                .acquire(store.clone(), &ns, "reused-worker", id)
                .await
                .is_err());
            assert_eq!(store.read(&ns, id).await?.unwrap(), replacement);
        }
        let missing_id = IDS[0];
        assert_eq!(
            store.delete(&ns, missing_id, &baseline.version).await?,
            LeaseStoreMutation::Applied(())
        );
        assert_eq!(
            clock
                .acquire(store.clone(), &ns, "worker", missing_id)
                .await
                .err()
                .unwrap()
                .status()
                .status_code(),
            StatusCode::NotFound
        );
        setup.assert_no_feed_polls();
        cleanup(store.as_ref(), &ns).await?;
    }
    Ok(())
}

#[tokio::test]
async fn six_call_retry_limit_unknown_writes_and_failed_release() -> Result<()> {
    for cosmos in [false, true] {
        let (setup, store, ns) = prepare(cosmos).await?;
        let observed = ObservedStore::new(store.clone());
        let clock = OwnershipTestClock::real_time();
        observed.fault(
            IDS[0],
            5,
            LeaseStoreRetryDisposition::Retriable,
            LeaseStoreWriteOutcome::NotApplied,
        );
        let acquisition = clock
            .acquire(observed.clone(), &ns, "worker", IDS[0])
            .await?;
        assert_eq!(observed.calls(IDS[0]), 6);
        let versions = observed.observation.lock().unwrap().versions[IDS[0]].clone();
        assert!(versions.iter().all(|version| version == &versions[0]));
        let confirmed = acquisition.confirmed().await;
        observed.fault(
            IDS[0],
            6,
            LeaseStoreRetryDisposition::Retriable,
            LeaseStoreWriteOutcome::NotApplied,
        );
        assert!(acquisition.heartbeat().await.is_err());
        assert_eq!(observed.calls(IDS[0]), 12);
        assert_eq!(acquisition.confirmed().await, confirmed);
        assert!(!acquisition.is_owned().await);
        assert!(acquisition.release().await.is_err());
        observed.fault(
            IDS[1],
            1,
            LeaseStoreRetryDisposition::Retriable,
            LeaseStoreWriteOutcome::Unknown,
        );
        assert!(clock
            .acquire(observed.clone(), &ns, "worker", IDS[1])
            .await
            .is_err());
        assert_eq!(observed.calls(IDS[1]), 1);
        assert_eq!(
            body(&store.read(&ns, IDS[1]).await?.unwrap())["owner"],
            "worker"
        );
        assert!(clock
            .acquire(observed.clone(), &ns, "worker", IDS[1])
            .await
            .is_err());
        assert_eq!(observed.calls(IDS[1]), 1);
        let release = clock
            .acquire(observed.clone(), &ns, "worker", IDS[2])
            .await?;
        let previous = release.confirmed().await;
        observed.fault(
            IDS[2],
            1,
            LeaseStoreRetryDisposition::Retriable,
            LeaseStoreWriteOutcome::Unknown,
        );
        assert!(release.release().await.is_err());
        assert!(!release.is_owned().await);
        assert_eq!(release.confirmed().await, previous);
        assert!(body(&store.read(&ns, IDS[2]).await?.unwrap())["owner"].is_null());
        assert!(release.heartbeat().await.is_err());
        setup.assert_no_feed_polls();
        cleanup(store.as_ref(), &ns).await?;
    }
    Ok(())
}

#[tokio::test]
async fn acquisition_permits_a_single_conditional_winner() -> Result<()> {
    for cosmos in [false, true] {
        let (setup, store, ns) = prepare(cosmos).await?;
        let clock = OwnershipTestClock::real_time();
        let (a, b) = futures::join!(
            clock.acquire(store.clone(), &ns, "worker-A", IDS[0]),
            clock.acquire(store.clone(), &ns, "worker-B", IDS[0])
        );
        assert_ne!(a.is_ok(), b.is_ok(), "at most one acquisition may succeed");
        let winner = match (a, b) {
            (Ok(winner), Err(_)) | (Err(_), Ok(winner)) => winner,
            _ => panic!("exactly one confirmed acquisition required"),
        };
        winner.release().await?;
        cleanup(store.as_ref(), &ns).await?;
        setup.assert_no_feed_polls();
    }
    Ok(())
}

#[tokio::test]
async fn non_retriable_unknown_renewal_deadlines_and_cancellation_never_extend_validity(
) -> Result<()> {
    for cosmos in [false, true] {
        let (setup, store, ns) = prepare(cosmos).await?;
        for (index, outcome) in [
            LeaseStoreWriteOutcome::NotApplied,
            LeaseStoreWriteOutcome::Unknown,
        ]
        .into_iter()
        .enumerate()
        {
            let clock = OwnershipTestClock::new(OffsetDateTime::UNIX_EPOCH);
            let observed = ObservedStore::new(store.clone());
            let acquisition = clock
                .acquire(observed.clone(), &ns, "worker", IDS[index])
                .await?;
            let before = acquisition.confirmed().await;
            clock.advance(Duration::from_secs(10));
            observed.fault(
                IDS[index],
                1,
                LeaseStoreRetryDisposition::NonRetriable,
                outcome,
            );
            assert!(acquisition.heartbeat().await.is_err());
            assert_eq!(observed.calls(IDS[index]), 2);
            assert_eq!(acquisition.confirmed().await, before);
            assert!(!acquisition.is_owned().await);
            assert!(acquisition.release().await.is_err());
            assert_eq!(observed.calls(IDS[index]), 2);
        }
        let clock = OwnershipTestClock::new(OffsetDateTime::UNIX_EPOCH);
        let observed = ObservedStore::new(store.clone());
        let acquisition = clock
            .acquire(observed.clone(), &ns, "worker", IDS[2])
            .await?;
        let confirmed = acquisition.confirmed().await;
        let release = observed.hold(IDS[2]);
        let mut pending = Box::pin(acquisition.heartbeat());
        super::drive_until(pending.as_mut(), || observed.held() == 1).await?;
        clock.advance(Duration::from_secs(30));
        assert_eq!(
            pending.await.unwrap_err().status().status_code(),
            StatusCode::RequestTimeout
        );
        assert!(!acquisition.is_owned().await);
        assert_eq!(acquisition.confirmed().await, confirmed);
        assert!(acquisition.release().await.is_err());
        assert_eq!(observed.calls(IDS[2]), 2);
        drop(release);
        cleanup(store.as_ref(), &ns).await?;
        setup.assert_no_feed_polls();
    }
    Ok(())
}

#[tokio::test]
async fn retry_waits_remain_serialized_and_ownership_deadline_stops_early() -> Result<()> {
    for cosmos in [false, true] {
        let (setup, store, ns) = prepare(cosmos).await?;
        let clock = OwnershipTestClock::new(OffsetDateTime::UNIX_EPOCH);
        let observed = ObservedStore::new(store.clone());
        let acquisition = clock
            .acquire(observed.clone(), &ns, "worker", IDS[0])
            .await?;
        let baseline = acquisition.confirmed().await;
        clock.advance(Duration::from_secs(89));
        observed.fault(
            IDS[0],
            6,
            LeaseStoreRetryDisposition::Retriable,
            LeaseStoreWriteOutcome::NotApplied,
        );
        let mut renewal = Box::pin(acquisition.heartbeat());
        super::drive_until(renewal.as_mut(), || observed.calls(IDS[0]) == 2).await?;
        let mut releasing = Box::pin(acquisition.release());
        assert!(futures::poll!(releasing.as_mut()).is_pending());
        assert_eq!(
            observed.calls(IDS[0]),
            2,
            "release cannot enter during retry backoff"
        );
        clock.advance(Duration::from_secs(2));
        assert!(renewal.await.is_err());
        assert!(releasing.await.is_err());
        assert_eq!(
            observed.calls(IDS[0]),
            2,
            "ownership deadline prevents a second retry"
        );
        assert_eq!(acquisition.confirmed().await, baseline);
        assert!(!acquisition.is_owned().await);
        assert_eq!(observed.observation.lock().unwrap().peak[IDS[0]], 1);
        cleanup(store.as_ref(), &ns).await?;
        setup.assert_no_feed_polls();
    }
    Ok(())
}

#[tokio::test]
async fn release_retries_only_known_not_applied_writes_with_retained_version() -> Result<()> {
    for cosmos in [false, true] {
        let (setup, store, ns) = prepare(cosmos).await?;
        let clock = OwnershipTestClock::new(OffsetDateTime::UNIX_EPOCH);
        let observed = ObservedStore::new(store.clone());
        let acquisition = clock
            .acquire(observed.clone(), &ns, "worker", IDS[0])
            .await?;
        let before = acquisition.confirmed().await;
        observed.fault(
            IDS[0],
            5,
            LeaseStoreRetryDisposition::Retriable,
            LeaseStoreWriteOutcome::NotApplied,
        );
        let mut release = Box::pin(acquisition.release());
        for attempt in 0..5 {
            super::drive_until(release.as_mut(), || observed.calls(IDS[0]) == attempt + 2).await?;
            clock.advance(Duration::from_millis(100 << attempt));
        }
        release.await?;
        assert_eq!(
            observed.calls(IDS[0]),
            7,
            "one acquisition and six release calls"
        );
        let versions = observed.observation.lock().unwrap().versions[IDS[0]].clone();
        assert!(versions[1..].iter().all(|version| version == &before.1));
        let entry = store.read(&ns, IDS[0]).await?.unwrap();
        assert!(body(&entry)["owner"].is_null());
        assert_eq!(body(&entry)["last_heartbeat_at"], "1970-01-01T00:00:00Z");
        assert_progress(&body(&entry));
        assert!(!acquisition.is_owned().await);
        cleanup(store.as_ref(), &ns).await?;
        setup.assert_no_feed_polls();
    }
    Ok(())
}

#[tokio::test]
async fn independent_heartbeats_and_release_serialize_per_acquisition() -> Result<()> {
    for cosmos in [false, true] {
        let (setup, store, ns) = prepare(cosmos).await?;
        let observed = ObservedStore::new(store.clone());
        let clock = OwnershipTestClock::new(OffsetDateTime::UNIX_EPOCH);
        let runtime = clock.start(observed.clone(), &ns, "worker").await?;
        let release = observed.hold(IDS[0]);
        wait_until(|| clock.timers_due_in(Duration::from_secs(10)) == 3).await?;
        clock.advance(Duration::from_secs(10));
        wait_until(|| {
            observed.held() == 1
                && observed.applied(IDS[1]) == 2
                && observed.applied(IDS[2]) == 2
                && clock.timers_due_in(Duration::from_secs(10)) == 2
        })
        .await?;
        let a = store.read(&ns, IDS[0]).await?.unwrap();
        clock.advance(Duration::from_secs(10));
        wait_until(|| {
            observed.applied(IDS[1]) == 3
                && observed.applied(IDS[2]) == 3
                && clock.timers_due_in(Duration::from_secs(10)) == 2
        })
        .await?;
        let mut stopping_a = Box::pin(release_lease(&runtime, IDS[0]));
        assert!(futures::poll!(stopping_a.as_mut()).is_pending());
        assert_eq!(observed.calls(IDS[0]), 2);
        release.send(()).unwrap();
        stopping_a.await?;
        assert_eq!(observed.calls(IDS[0]), 3);
        let a_released = store.read(&ns, IDS[0]).await?.unwrap();
        assert!(body(&a_released)["owner"].is_null());
        assert_ne!(a_released.version, a.version);
        let versions = observed.observation.lock().unwrap().versions[IDS[0]].clone();
        assert_ne!(
            versions[2], versions[1],
            "release must use heartbeat's confirmed new version"
        );
        clock.advance(Duration::from_secs(10));
        wait_until(|| observed.applied(IDS[1]) == 4 && observed.applied(IDS[2]) == 4).await?;
        assert_eq!(observed.calls(IDS[0]), 3);
        runtime.stop().await?;
        for id in IDS {
            assert_eq!(observed.observation.lock().unwrap().peak[id], 1);
            assert_eq!(observed.observation.lock().unwrap().active[id], 0);
            assert_progress(&body(&store.read(&ns, id).await?.unwrap()));
        }
        setup.assert_no_feed_polls();
        cleanup(store.as_ref(), &ns).await?;
    }
    Ok(())
}

#[tokio::test]
async fn release_requested_at_renewal_deadline_does_not_admit_another_heartbeat() -> Result<()> {
    for cosmos in [false, true] {
        let (setup, store, ns) = prepare(cosmos).await?;
        let observed = ObservedStore::new(store.clone());
        let clock = OwnershipTestClock::new(OffsetDateTime::UNIX_EPOCH);
        let runtime = clock.start(observed.clone(), &ns, "worker").await?;
        wait_until(|| clock.timers_due_in(Duration::from_secs(10)) == 3).await?;
        clock.advance(Duration::from_secs(10));
        runtime.stop().await?;
        for id in IDS {
            assert_eq!(
                observed.calls(id),
                2,
                "only acquisition and release may occur"
            );
            assert_eq!(
                body(&store.read(&ns, id).await?.unwrap())["last_heartbeat_at"],
                "1970-01-01T00:00:00Z"
            );
        }
        cleanup(store.as_ref(), &ns).await?;
        setup.assert_no_feed_polls();
    }
    Ok(())
}

#[tokio::test]
async fn uncertain_heartbeat_ends_only_its_acquisition_and_release_is_not_claimed() -> Result<()> {
    for cosmos in [false, true] {
        let (setup, store, ns) = prepare(cosmos).await?;
        let observed = ObservedStore::new(store.clone());
        let clock = OwnershipTestClock::new(OffsetDateTime::UNIX_EPOCH);
        let runtime = clock.start(observed.clone(), &ns, "worker").await?;
        let release = observed.hold(IDS[0]);
        observed.fault(
            IDS[0],
            1,
            LeaseStoreRetryDisposition::Retriable,
            LeaseStoreWriteOutcome::Unknown,
        );
        wait_until(|| clock.timers_due_in(Duration::from_secs(10)) == 3).await?;
        clock.advance(Duration::from_secs(10));
        wait_until(|| {
            observed.held() == 1
                && observed.applied(IDS[1]) == 2
                && clock.timers_due_in(Duration::from_secs(10)) == 2
        })
        .await?;
        let mut stopped = Box::pin(release_lease(&runtime, IDS[0]));
        assert!(futures::poll!(stopped.as_mut()).is_pending());
        release.send(()).unwrap();
        assert!(stopped.await.is_err());
        assert_eq!(
            observed.calls(IDS[0]),
            2,
            "uncertain heartbeat must not be followed by release"
        );
        clock.advance(Duration::from_secs(10));
        wait_until(|| observed.applied(IDS[1]) == 3 && observed.applied(IDS[2]) == 3).await?;
        assert!(runtime.stop().await.is_err());
        assert_eq!(
            body(&store.read(&ns, IDS[0]).await?.unwrap())["owner"],
            "worker"
        );
        for id in &IDS[1..] {
            assert!(body(&store.read(&ns, id).await?.unwrap())["owner"].is_null());
        }
        setup.assert_no_feed_polls();
        cleanup(store.as_ref(), &ns).await?;
    }
    Ok(())
}

#[tokio::test]
async fn periodic_persisted_observation_uses_real_scheduler_and_reports_each_sample() -> Result<()>
{
    for cosmos in [false, true] {
        for hold_a in [false, true] {
            let (setup, store, ns) = prepare(cosmos).await?;
            let observed = ObservedStore::new(store.clone());
            let clock = OwnershipTestClock::real_time();
            let release = hold_a.then(|| observed.hold_after(IDS[0], 1));
            let runtime = clock.start(observed.clone(), &ns, "worker").await?;
            let observations = tokio::time::timeout(Duration::from_secs(90), async {
                let mut previous: HashMap<String, LeaseStoreEntry> = HashMap::new();
                let mut advances: HashMap<String, u32> = HashMap::new();
                for sample in 0..4 {
                    if sample > 0 {
                        tokio::time::sleep(Duration::from_secs(11)).await;
                    }
                    let started = OffsetDateTime::now_utc();
                    let response = entries(store.as_ref(), &ns).await;
                    let ended = OffsetDateTime::now_utc();
                    let records = match response {
                        Ok(records) => records,
                        Err(error) => {
                            eprintln!("ownership observation failed: start={started}, end={ended}, error={error}");
                            return Err(error);
                        }
                    };
                    let leases: Vec<_> = records.into_iter().filter(|entry| !entry.id.starts_with('.')).collect();
                    if leases.iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>() != IDS {
                        eprintln!("ownership observation incomplete: start={started}, end={ended}");
                        return Err(test_error("periodic observation did not return exactly the three owned leases"));
                    }
                    for entry in leases {
                        let value: Value = serde_json::from_slice(&entry.payload)?;
                        if value["owner"] != "worker"
                            || value["continuation_token"] != "saved-continuation"
                            || value["processed_at"] != "2026-11-20T18:39:00Z"
                            || value.get("heartbeat_at").is_some()
                        {
                            return Err(test_error("periodic observation found changed ownership or saved progress"));
                        }
                        if let Some(prior_entry) = previous.get(&entry.id) {
                            let prior: Value = serde_json::from_slice(&prior_entry.payload)?;
                            if value["feed_range"] != prior["feed_range"] {
                                return Err(test_error("periodic observation found changed range boundaries"));
                            }
                            if value["last_heartbeat_at"] != prior["last_heartbeat_at"] {
                                let parse_heartbeat = |value: &Value| {
                                    OffsetDateTime::parse(
                                        value["last_heartbeat_at"].as_str().ok_or_else(|| test_error("observation heartbeat is missing"))?,
                                        &time::format_description::well_known::Rfc3339,
                                    ).map_err(|_| test_error("observation heartbeat is invalid"))
                                };
                                if parse_heartbeat(&value)? <= parse_heartbeat(&prior)? || entry.version == prior_entry.version {
                                    return Err(test_error("observed heartbeat advance requires a later timestamp and changed opaque version"));
                                }
                                *advances.entry(entry.id.clone()).or_default() += 1;
                            }
                        }
                        eprintln!("ownership observation: cosmos={cosmos}, held_a={hold_a}, sample={sample}, start={started}, end={ended}, id={}, owner={}, bounds={}, last_heartbeat_at={}, version={}, continuation_token={}, processed_at={}",
                            entry.id, value["owner"], value["feed_range"], value["last_heartbeat_at"], entry.version, value["continuation_token"], value["processed_at"]);
                        previous.insert(entry.id.clone(), entry);
                    }
                }
                for id in IDS {
                    let count = *advances.get(id).unwrap_or(&0);
                    if (hold_a && id == IDS[0] && count != 0)
                        || (!(hold_a && id == IDS[0]) && count < 2)
                    {
                        return Err(test_error("periodic observation did not establish the required persisted heartbeat advances"));
                    }
                }
                Ok(())
            }).await.map_err(|_| test_error("periodic observation deadline expired")).and_then(|result| result);
            let signal = match release {
                Some(release) => release
                    .send(())
                    .map_err(|_| test_error("held heartbeat ended before barrier release")),
                None => Ok(()),
            };
            let stopped = runtime.stop().await;
            if let Err(error) = &stopped {
                eprintln!("ownership observation shutdown failed: {error}");
            }
            observations?;
            signal?;
            stopped?;
            assert!(observed
                .observation
                .lock()
                .unwrap()
                .peak
                .values()
                .all(|peak| *peak == 1));
            setup.assert_no_feed_polls();
            cleanup(store.as_ref(), &ns).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn expired_lease_takeover_recovers_crashed_worker_and_preserves_progress() -> Result<()> {
    for cosmos in [false, true] {
        let (setup, store, ns) = prepare(cosmos).await?;
        let clock = OwnershipTestClock::new(OffsetDateTime::UNIX_EPOCH);

        // Seed saved continuation + processed_at before worker-a acquires.
        let initial = store.read(&ns, IDS[0]).await?.unwrap();
        let mut seeded = body(&initial);
        seeded["continuation_token"] = json!("saved-checkpoint");
        seeded["processed_at"] = json!("2026-11-20T18:39:00Z");
        assert!(matches!(
            store
                .replace(&ns, IDS[0], &initial.version, serde_json::to_vec(&seeded)?)
                .await?,
            LeaseStoreMutation::Applied(_)
        ));

        let crashed = clock
            .acquire(store.clone(), &ns, "worker-a", IDS[0])
            .await?;

        // At exact +90s boundary, lease is NOT expired yet: worker-b cannot take over.
        clock.advance(Duration::from_secs(90));
        assert!(crashed.is_owned().await);
        assert_eq!(
            clock
                .acquire(store.clone(), &ns, "worker-b", IDS[0])
                .await
                .err()
                .unwrap()
                .status()
                .status_code(),
            StatusCode::Conflict
        );

        // At +90s + 1ns, lease is expired: racing two replacement workers produces one winner.
        clock.advance(Duration::from_nanos(1));
        assert!(!crashed.is_owned().await);
        let (b, c) = futures::join!(
            clock.acquire(store.clone(), &ns, "worker-b", IDS[0]),
            clock.acquire(store.clone(), &ns, "worker-c", IDS[0]),
        );
        let (winner_name, winner, loser) = match (b, c) {
            (Ok(w), Err(e)) => ("worker-b", w, e),
            (Err(e), Ok(w)) => ("worker-c", w, e),
            (Ok(_), Ok(_)) => panic!("at most one worker may win expired lease takeover"),
            (Err(e1), Err(e2)) => panic!("one worker must win expired takeover: {e1}; {e2}"),
        };
        assert!(matches!(
            loser.status().status_code(),
            StatusCode::Conflict | StatusCode::PreconditionFailed
        ));

        // Winner owns the lease with a fresh heartbeat and untouched progress.
        let taken = store.read(&ns, IDS[0]).await?.unwrap();
        let doc = body(&taken);
        assert_eq!(doc["owner"], winner_name);
        assert_eq!(doc["continuation_token"], "saved-checkpoint");
        assert_eq!(doc["processed_at"], "2026-11-20T18:39:00Z");

        // Crashed worker waking up late fails closed and cannot overwrite winner.
        assert!(crashed.heartbeat().await.is_err());
        assert!(crashed.release().await.is_err());
        assert_eq!(store.read(&ns, IDS[0]).await?.unwrap(), taken);

        winner.release().await?;
        setup.assert_no_feed_polls();
        cleanup(store.as_ref(), &ns).await?;
    }
    Ok(())
}
