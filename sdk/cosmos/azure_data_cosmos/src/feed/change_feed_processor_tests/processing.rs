// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md

use super::{
    body, cleanup, entries, required_env, test_error, Backend, ChangeFeedLeaseStore,
    ChangeFeedMode, ChangeFeedProcessorBuilder, ChangeFeedProcessorContext, CosmosError,
    LeaseStoreEntry, LeaseStoreErrorClassification, LeaseStoreMutation, LeaseStorePage,
    LeaseStoreRetryDisposition, LeaseStoreWriteOutcome, NonZeroU32, Result, Setup,
};
use crate::{
    feed::ChangeFeedProcessor,
    models::{ChangeFeedItem, ChangeFeedMetadata, ChangeFeedOperationType},
    options::{ChangeFeedCheckpointPolicy, OperationOptions},
    ContainerClient, CosmosClient,
};
use async_trait::async_trait;
use futures::{channel::oneshot, future::BoxFuture, Future, FutureExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};

#[tokio::test]
async fn source_poll_has_six_invocations_with_full_delays_not_a_six_second_total_budget(
) -> Result<()> {
    for mode in [
        ChangeFeedMode::LatestVersion,
        ChangeFeedMode::AllVersionsAndDeletes,
    ] {
        let rule = source_fault(5, 1400);
        let fixture = Fixture::new(false, vec![rule.clone()]).await?;
        let driver = fixture.driver_processor(mode, Duration::ZERO).await?;
        fixture.prime_driver(&driver).await?;
        for index in 0..20 {
            let order = fixture.order(&format!("six-{index}"), 1);
            fixture
                .source
                .create_item(&order.id, &order.id, &order, None)
                .await?;
        }
        let calls = Arc::new(AtomicU32::new(0));
        let count = calls.clone();
        driver.set_before_read_observer(Arc::new(move |_| {
            count.fetch_add(1, Ordering::SeqCst);
            async {}.boxed()
        }));
        rule.enable();
        let started = std::time::Instant::now();
        let result = driver.next_batch().await;
        rule.disable();
        let result: Result<()> = async {
            let batch = result?;
            assert_eq!(rule.hit_count(), 5);
            assert_eq!(calls.load(Ordering::SeqCst), 6);
            assert!(started.elapsed() >= Duration::from_secs(7));
            batch
                .acknowledge(Some(azure_core::time::OffsetDateTime::now_utc()))
                .await?;
            Ok(())
        }
        .await;
        let stopped = driver.stop().await;
        result?;
        stopped?;
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn source_io_times_out_at_six_seconds_without_ending_safe_ownership() -> Result<()> {
    use crate::fault_injection::{
        CustomResponseBuilder, FaultInjectionConditionBuilder, FaultInjectionResultBuilder,
        FaultInjectionRuleBuilder, FaultOperationType,
    };
    for cosmos in [false, true] {
        let rule = Arc::new(
            FaultInjectionRuleBuilder::new(
                "late-source".to_owned(),
                FaultInjectionResultBuilder::new()
                    .with_custom_response(
                        CustomResponseBuilder::new(azure_core::http::StatusCode::NotModified)
                            .build(),
                    )
                    .with_delay(Duration::from_secs(9))
                    .build(),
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
        let driver = fixture
            .driver_processor(ChangeFeedMode::LatestVersion, Duration::ZERO)
            .await?;
        let before = entries(fixture.store.as_ref(), &fixture.namespace).await?;
        rule.enable();
        let started = std::time::Instant::now();
        let result = driver.next_batch().await;
        rule.disable();
        let validation: Result<()> = async {
            let error = result.err().expect("late source must time out");
            assert!(error.status().is_timeout(), "{error}");
            assert!(started.elapsed() >= Duration::from_secs(6));
            assert!(started.elapsed() < Duration::from_secs(8));
            let after=entries(fixture.store.as_ref(), &fixture.namespace).await?;
            for entry in before.iter().filter(|entry|!entry.id.starts_with('.')) {
                let saved=after.iter().find(|saved|saved.id==entry.id).expect("lease retained after source timeout");
                for field in ["owner","feed_range","continuation_token","processed_at"] {
                    assert_eq!(body(saved)[field],body(entry)[field],"source timeout cannot change safe progress; heartbeat maintenance remains independent");
                }
            }
            assert_eq!(rule.hit_count(), 1);
            fixture.prime_driver(&driver).await?;
            Ok(())
        }
        .await;
        let stopped = driver.stop().await;
        validation?;
        stopped?;
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn empty_200_page_bubbles_to_sdk_without_handler_and_invalid_json_fails_deserialization(
) -> Result<()> {
    use crate::fault_injection::{
        CustomResponseBuilder, FaultInjectionConditionBuilder, FaultInjectionResultBuilder,
        FaultInjectionRuleBuilder, FaultOperationType,
    };
    let empty_200 = Arc::new(
        FaultInjectionRuleBuilder::new(
            "empty-200".to_owned(),
            FaultInjectionResultBuilder::new()
                .with_custom_response(
                    CustomResponseBuilder::new(azure_core::http::StatusCode::Ok)
                        .with_header("etag", "\"empty-200-etag\"")
                        .with_body(br#"{"_rid":"test","Documents":[],"_count":0}"#.to_vec())
                        .build(),
                )
                .build(),
        )
        .with_condition(
            FaultInjectionConditionBuilder::new()
                .with_operation_type(FaultOperationType::ChangeFeedItem)
                .build(),
        )
        .with_hit_limit(1)
        .build(),
    );
    empty_200.disable();
    let fixture = Fixture::new(false, vec![empty_200.clone()]).await?;
    let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
    processor.start().await?;
    fixture.ready().await?;
    let before = entries(fixture.store.as_ref(), &fixture.namespace).await?;
    empty_200.enable();
    until(|| async {
        let current = entries(fixture.store.as_ref(), &fixture.namespace).await?;
        Ok(empty_200.hit_count() == 1
            && current.iter().any(|entry| {
                !entry.id.starts_with('.')
                    && before
                        .iter()
                        .find(|prior| prior.id == entry.id)
                        .is_some_and(|prior| {
                            body(entry)["continuation_token"] != body(prior)["continuation_token"]
                        })
            }))
    })
    .await?;
    empty_200.disable();
    assert_eq!(
        fixture.app.entered.load(Ordering::SeqCst),
        0,
        "empty 200 OK must not invoke the application handler"
    );
    let after = entries(fixture.store.as_ref(), &fixture.namespace).await?;
    let mut updated = 0;
    for entry in after.iter().filter(|entry| !entry.id.starts_with('.')) {
        let prior = before.iter().find(|prior| prior.id == entry.id).unwrap();
        if body(entry)["continuation_token"] != body(prior)["continuation_token"] {
            assert!(
                body(entry)["processed_at"].is_string(),
                "empty 200 OK advancing continuation must also set processed_at"
            );
            assert_ne!(
                body(entry)["processed_at"],
                body(prior)["processed_at"],
                "empty 200 OK advancing continuation must advance processed_at"
            );
            updated += 1;
        } else {
            assert_eq!(body(entry)["processed_at"], body(prior)["processed_at"]);
        }
    }
    assert_eq!(updated, 1);
    processor.stop().await?;
    fixture.cleanup().await?;

    let invalid_json = Arc::new(
        FaultInjectionRuleBuilder::new(
            "invalid-200-json".to_owned(),
            FaultInjectionResultBuilder::new()
                .with_custom_response(
                    CustomResponseBuilder::new(azure_core::http::StatusCode::Ok)
                        .with_header("etag", "\"bad-json-etag\"")
                        .with_body(b"not-valid-json".to_vec())
                        .build(),
                )
                .build(),
        )
        .with_condition(
            FaultInjectionConditionBuilder::new()
                .with_operation_type(FaultOperationType::ChangeFeedItem)
                .build(),
        )
        .with_hit_limit(1)
        .build(),
    );
    invalid_json.disable();
    let fixture = Fixture::new(false, vec![invalid_json.clone()]).await?;
    let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
    processor.start().await?;
    fixture.ready().await?;
    let reader = processor.diagnostics().unwrap();
    invalid_json.enable();
    until(|| async {
        Ok(reader
            .snapshot()?
            .failures()
            .iter()
            .any(|f| f.phase() == crate::diagnostics::ChangeFeedProcessorPhase::Deserialization))
    })
    .await?;
    invalid_json.disable();
    let snapshot = reader.snapshot()?;
    assert!(
        snapshot
            .failures()
            .iter()
            .all(|f| f.phase() != crate::diagnostics::ChangeFeedProcessorPhase::SourceRead),
        "driver must not parse 200 OK JSON or fail in SourceRead"
    );
    assert_eq!(fixture.app.entered.load(Ordering::SeqCst), 0);
    processor.stop().await?;
    fixture.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn eager_checkpoint_retries_persistence_without_repeating_callback_or_timestamp() -> Result<()>
{
    for cosmos in [false, true] {
        let wrapper = Arc::new(Mutex::new(None));
        let capture = wrapper.clone();
        let fixture = Fixture::with_store(cosmos, Vec::new(), move |inner| {
            let store = CheckpointStore::new(inner, false);
            *capture.lock().unwrap() = Some(store.clone());
            store
        })
        .await?;
        let store = wrapper.lock().unwrap().clone().unwrap();
        let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
        processor.start().await?;
        let result: Result<()> = async {
            fixture.ready().await?;
            store.replacements.store(0, Ordering::SeqCst);
            store.attempts.lock().unwrap().clear();
            store.fault_count.store(5, Ordering::SeqCst);
            store.retriable.store(true, Ordering::SeqCst);
            let order = fixture.order("retry", 1);
            fixture
                .source
                .create_item(&order.id, &order.id, &order, None)
                .await?;
            until(|| async { Ok(store.replacements.load(Ordering::SeqCst) >= 6) }).await?;
            fixture.written_and_persisted(&[order]).await?;
            assert_eq!(fixture.app.entered.load(Ordering::SeqCst), 1);
            let attempts = store.attempts.lock().unwrap().clone();
            assert_eq!(attempts.len(), 6);
            assert!(attempts.iter().all(|attempt| attempt == &attempts[0]));
            Ok(())
        }
        .await;
        let stopped = processor.stop().await;
        result?;
        stopped?;
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn canceling_sdk_callback_abandons_progress_but_releases_safe_ownership() -> Result<()> {
    for cosmos in [false, true] {
        let fixture = Fixture::new(cosmos, Vec::new()).await?;
        let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
        processor.start().await?;
        fixture.ready().await?;
        let (sender, receiver) = oneshot::channel();
        *fixture.app.pause.lock().unwrap() = Some(receiver);
        let order = fixture.order("cancel", 1);
        fixture
            .source
            .create_item(&order.id, &order.id, &order, None)
            .await?;
        until(|| async { Ok(fixture.app.entered.load(Ordering::SeqCst) == 1) }).await?;
        let before = entries(fixture.store.as_ref(), &fixture.namespace).await?;
        processor.stop().await?;
        drop(sender);
        let after = entries(fixture.store.as_ref(), &fixture.namespace).await?;
        for entry in after.iter().filter(|entry| !entry.id.starts_with('.')) {
            let old = before.iter().find(|old| old.id == entry.id).unwrap();
            assert_eq!(
                body(entry)["continuation_token"],
                body(old)["continuation_token"]
            );
            assert_eq!(body(entry)["processed_at"], body(old)["processed_at"]);
            assert!(body(entry)["owner"].is_null());
        }
        assert!(fixture.app.delivered.lock().unwrap().is_empty());
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn incompatible_ingested_item_retains_a_progress_while_b_delivers() -> Result<()> {
    for cosmos in [false, true] {
        let fixture = Fixture::new(cosmos, Vec::new()).await?;
        let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
        processor.start().await?;
        let result: Result<()> = async {
            fixture.ready().await?;
            let records = entries(fixture.store.as_ref(), &fixture.namespace).await?;
            let a = records
                .iter()
                .find(|entry| !entry.id.starts_with('.'))
                .unwrap();
            let value = body(a);
            let min: azure_data_cosmos_driver::models::EffectivePartitionKey = value["feed_range"]
                ["Range"]["min"]
                .as_str()
                .unwrap()
                .try_into()?;
            let max: azure_data_cosmos_driver::models::EffectivePartitionKey = value["feed_range"]
                ["Range"]["max"]
                .as_str()
                .unwrap()
                .try_into()?;
            let (_, reference) = fixture.source.change_feed_source();
            let mut bad = None;
            let mut good = None;
            for index in 0..200 {
                let order = fixture.order(&index.to_string(), 1);
                let range = azure_data_cosmos_driver::models::FeedRange::for_partition(
                    crate::models::PartitionKey::from(order.id.clone()),
                    reference.partition_key_definition(),
                );
                if range.min_inclusive() >= &min && range.min_inclusive() < &max {
                    bad.get_or_insert(order);
                } else {
                    good.get_or_insert(order);
                }
                if bad.is_some() && good.is_some() {
                    break;
                }
            }
            let bad = bad.expect("A key");
            let good = good.expect("B key");
            let reads = Arc::new(AtomicU32::new(0));
            let count = reads.clone();
            let a_id = a.id.clone();
            processor
                .processing_for_testing()
                .set_before_read_observer(Arc::new(move |id| {
                    if id == a_id {
                        count.fetch_add(1, Ordering::SeqCst);
                    }
                    async {}.boxed()
                }));
            let mut payload = serde_json::to_value(&bad)?;
            payload["revision"] = json!("not a numeric revision");
            fixture
                .source
                .create_item(&bad.id, &bad.id, payload, None)
                .await?;
            fixture
                .source
                .create_item(&good.id, &good.id, &good, None)
                .await?;
            fixture
                .written_and_persisted(std::slice::from_ref(&good))
                .await?;
            until(|| async { Ok(reads.load(Ordering::SeqCst) >= 2) }).await?;
            let current = fixture
                .store
                .read(&fixture.namespace, &a.id)
                .await?
                .unwrap();
            assert_eq!(body(&current)["owner"], "worker");
            assert_eq!(
                body(&current)["continuation_token"],
                body(a)["continuation_token"]
            );
            assert_eq!(body(&current)["processed_at"], body(a)["processed_at"]);
            assert!(fixture
                .app
                .delivered
                .lock()
                .unwrap()
                .iter()
                .all(|entry| entry.current.as_ref() == Some(&good)));
            Ok(())
        }
        .await;
        let stopped = processor.stop().await;
        result?;
        stopped?;
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn checkpoint_retry_wait_deadline_preserves_known_safe_ownership() -> Result<()> {
    for cosmos in [false, true] {
        let wrapper = Arc::new(Mutex::new(None));
        let capture = wrapper.clone();
        let fixture = Fixture::with_store(cosmos, Vec::new(), move |inner| {
            let store = CheckpointStore::new(inner, false);
            *capture.lock().unwrap() = Some(store.clone());
            store
        })
        .await?;
        let store = wrapper.lock().unwrap().clone().unwrap();
        let (source, container) = fixture.source.change_feed_source();
        let ranges = source
            .resolve_all_partition_key_ranges(&container, true)
            .await?
            .unwrap();
        let account_id = container
            .account()
            .endpoint()
            .host_str()
            .unwrap()
            .split('.')
            .next()
            .unwrap();
        let context = super::BootstrapTestContext::new(
            &fixture.run,
            account_id,
            container.database_rid(),
            container.rid(),
            ranges,
            azure_core::time::OffsetDateTime::UNIX_EPOCH,
        );
        let options = super::driver::bootstrap::BootstrapOptions {
            workload_name: fixture.run.clone(),
            worker_name: "worker".into(),
            feed_mode: ChangeFeedMode::LatestVersion,
            bootstrap_timeout: Duration::from_secs(120),
            verify_lease_coverage: false,
        };
        context
            .run(
                fixture.store.as_ref(),
                &options,
                std::num::NonZeroUsize::new(2).unwrap(),
            )
            .await?;
        let clock = super::driver::ownership::test_support::OwnershipTestClock::new(
            azure_core::time::OffsetDateTime::UNIX_EPOCH,
        );
        let runtime = Arc::new(
            clock
                .start(fixture.store.clone(), &fixture.namespace, "worker")
                .await?,
        );
        let driver = super::driver::processing::ChangeFeedDriverProcessor::new(
            source,
            container,
            runtime,
            super::driver::processing::ChangeFeedProcessingOptions {
                start: crate::options::ChangeFeedStartFrom::Now,
                idle_delay: Duration::ZERO,
                max_item_count: crate::options::MaxItemCountHint::Limit(
                    NonZeroU32::new(100).unwrap(),
                ),
            },
        )?;
        fixture.prime_driver(&driver).await?;
        store.replacements.store(0, Ordering::SeqCst);
        for index in 0..20 {
            let order = fixture.order(&index.to_string(), 1);
            fixture
                .source
                .create_item(&order.id, &order.id, &order, None)
                .await?;
        }
        let batch = driver.next_batch().await?;
        let id = batch.lease_id();
        let before = fixture.store.read(&fixture.namespace, &id).await?.unwrap();
        store.fault_count.store(6, Ordering::SeqCst);
        store.retriable.store(true, Ordering::SeqCst);
        let mut acknowledgment =
            Box::pin(batch.acknowledge(Some(azure_core::time::OffsetDateTime::now_utc())));
        assert!(futures::poll!(acknowledgment.as_mut()).is_pending());
        until(|| async { Ok(store.replacements.load(Ordering::SeqCst) == 1) }).await?;
        clock.advance(Duration::from_secs(31));
        assert!(
            tokio::time::timeout(Duration::from_secs(10), acknowledgment)
                .await
                .map_err(|_| test_error("checkpoint deadline did not settle"))?
                .is_err()
        );
        let after = fixture.store.read(&fixture.namespace, &id).await?.unwrap();
        assert_eq!(body(&after)["owner"], "worker");
        assert_eq!(
            body(&after)["continuation_token"],
            body(&before)["continuation_token"]
        );
        assert_eq!(body(&after)["processed_at"], body(&before)["processed_at"]);
        assert_eq!(store.replacements.load(Ordering::SeqCst), 1);
        tokio::time::timeout(Duration::from_secs(10), driver.stop())
            .await
            .map_err(|_| test_error("manual-clock ownership cleanup did not settle"))??;
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn first_and_resumed_empty_pages_issue_only_one_source_page_in_both_modes() -> Result<()> {
    for mode in [
        ChangeFeedMode::LatestVersion,
        ChangeFeedMode::AllVersionsAndDeletes,
    ] {
        for cosmos in [false, true] {
            let fixture = Fixture::new(cosmos, Vec::new()).await?;
            let driver = fixture.driver_processor(mode, Duration::ZERO).await?;
            let leases = entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .iter()
                .filter(|entry| !entry.id.starts_with('.'))
                .count();
            let before_polls = fixture.setup.observer.polls.load(Ordering::SeqCst);
            fixture.prime_driver(&driver).await?;
            assert_eq!(
                fixture.setup.observer.polls.load(Ordering::SeqCst),
                before_polls + leases,
                "initial Now 304 must issue one source poll per lease without priming/prefetch or bubbling up"
            );
            let after_initial = entries(fixture.store.as_ref(), &fixture.namespace).await?;
            for entry in after_initial.iter().filter(|e| !e.id.starts_with('.')) {
                assert!(body(entry)["continuation_token"].is_string());
                assert!(
                    body(entry)["processed_at"].is_string(),
                    "initial Now 304 advancing continuation must also set processed_at"
                );
            }
            let before_resumed = fixture.setup.observer.polls.load(Ordering::SeqCst);
            Fixture::drive_not_modified_polls(&driver, leases as u32).await?;
            assert_eq!(
                fixture.setup.observer.polls.load(Ordering::SeqCst),
                before_resumed + leases,
                "resumed 304 must issue one source poll per lease"
            );
            let after_resumed = entries(fixture.store.as_ref(), &fixture.namespace).await?;
            assert_eq!(
                after_resumed, after_initial,
                "unchanged Eager 304 must skip no-op lease writes"
            );
            driver.stop().await?;
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn stop_settles_issued_eager_checkpoint_before_conditional_release() -> Result<()> {
    for cosmos in [false, true] {
        let wrapper = Arc::new(Mutex::new(None));
        let capture = wrapper.clone();
        let fixture = Fixture::with_store(cosmos, Vec::new(), move |inner| {
            let store = CheckpointStore::new(inner, false);
            *capture.lock().unwrap() = Some(store.clone());
            store
        })
        .await?;
        let store = wrapper.lock().unwrap().clone().unwrap();
        let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
        processor.start().await?;
        fixture.ready().await?;
        let (release, wait) = oneshot::channel();
        *store.hold.lock().unwrap() = Some(wait);
        let order = fixture.order("stop-checkpoint", 1);
        fixture
            .source
            .create_item(&order.id, &order.id, &order, None)
            .await?;
        until(|| async { Ok(store.entered.load(Ordering::SeqCst) == 1) }).await?;
        let mut stopped = Box::pin(processor.stop());
        assert!(futures::poll!(stopped.as_mut()).is_pending());
        release.send(()).unwrap();
        stopped.await?;
        let delivered = fixture.app.delivered.lock().unwrap().clone();
        assert_eq!(delivered.len(), 1);
        let lease = fixture
            .store
            .read(&fixture.namespace, &delivered[0].lease)
            .await?
            .unwrap();
        assert!(body(&lease)["owner"].is_null());
        assert!(body(&lease)["processed_at"].is_string());
        assert!(body(&lease)["continuation_token"].is_string());
        fixture.cleanup().await?;
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(super) struct Order {
    #[serde(default)]
    pub(super) id: String,
    #[serde(default)]
    pub(super) pk: Option<String>,
    #[serde(default)]
    pub(super) run: Option<String>,
    #[serde(default)]
    pub(super) revision: Option<u32>,
    #[serde(default)]
    pub(super) description: Option<String>,
}
#[derive(Clone)]
pub(super) struct Delivered {
    pub(super) current: Option<Order>,
    pub(super) previous: Option<Order>,
    pub(super) metadata: Option<ChangeFeedMetadata>,
    pub(super) lease: String,
    pub(super) completed_at: azure_core::time::OffsetDateTime,
}
#[derive(Default)]
pub(super) struct Application {
    pub(super) callback_request: Mutex<Option<ContainerClient>>,
    pub(super) inspect_diagnostics: std::sync::atomic::AtomicBool,
    pub(super) diagnostics: Mutex<Vec<super::diagnostics::ObservedBatch>>,
    pub(super) delivered: Mutex<Vec<Delivered>>,
    pub(super) pause: Mutex<Option<oneshot::Receiver<()>>>,
    pub(super) entered: AtomicU32,
    pub(super) errors: AtomicU32,
    pub(super) panic_once: AtomicU32,
    pub(super) dropped_payloads: AtomicU32,
    pub(super) cancel_after_success: Mutex<
        Option<Arc<azure_data_cosmos_driver::change_feed::processing::ChangeFeedDriverProcessor>>,
    >,
}
type Applications = Mutex<HashMap<String, Arc<Application>>>;
pub(super) static APPLICATIONS: OnceLock<Applications> = OnceLock::new();

pub(super) fn handle(
    context: ChangeFeedProcessorContext,
    items: Vec<ChangeFeedItem<Order>>,
) -> BoxFuture<'static, Result<()>> {
    async move {
        let id = items
            .first()
            .and_then(|item| {
                item.current()
                    .filter(|order| !order.id.is_empty())
                    .map(|order| order.id.as_str())
                    .or_else(|| item.metadata().and_then(ChangeFeedMetadata::id))
            })
            .expect("ingested identity");
        let run = id.split_once('-').expect("test ID").0;
        let app = APPLICATIONS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .get(run)
            .expect("registered application")
            .clone();
        app.entered.fetch_add(1, Ordering::SeqCst);
        if app.inspect_diagnostics.load(Ordering::SeqCst) {
            let diagnostics = context.diagnostics();
            let reader = diagnostics
                .change_feed_processor_diagnostics()
                .expect("delivered CFP batch association");
            let snapshot = reader.snapshot()?;
            let json = diagnostics
                .to_json_string(Some(
                    azure_data_cosmos_driver::options::DiagnosticsVerbosity::Detailed,
                ))
                .to_owned();
            app.diagnostics
                .lock()
                .unwrap()
                .push(super::diagnostics::ObservedBatch {
                    reader,
                    snapshot,
                    request: Arc::new(diagnostics.clone()),
                    json,
                    lease: context.lease_token().to_owned(),
                });
        }
        let callback_request = app.callback_request.lock().unwrap().take();
        if let Some(client) = callback_request {
            client.read_item(id.to_owned(), id, None).await?;
        }
        let pause = app.pause.lock().unwrap().take();
        if let Some(pause) = pause {
            pause
                .await
                .map_err(|_| test_error("callback barrier canceled"))?;
        }
        if app
            .errors
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
        {
            return Err(test_error("injected application failure"));
        }
        assert!(
            app.panic_once
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| remaining
                    .checked_sub(1))
                .is_err(),
            "injected application panic"
        );
        let completed_at = azure_core::time::OffsetDateTime::now_utc();
        app.delivered
            .lock()
            .unwrap()
            .extend(items.into_iter().map(|item| Delivered {
                current: item.current().cloned(),
                previous: item.previous().cloned(),
                metadata: item.metadata().cloned(),
                lease: context.lease_token().to_owned(),
                completed_at,
            }));
        if let Some(processor) = app.cancel_after_success.lock().unwrap().take() {
            processor.stop_processing();
        }
        Ok(())
    }
    .boxed()
}
pub(super) type Processor = ChangeFeedProcessor<Order>;

pub(super) struct Fixture {
    pub(super) setup: Setup,
    pub(super) source: ContainerClient,
    pub(super) store: Arc<dyn ChangeFeedLeaseStore>,
    pub(super) app: Arc<Application>,
    pub(super) run: String,
    pub(super) namespace: String,
    pub(super) source_driver: Arc<azure_data_cosmos_driver::CosmosDriver>,
}
impl Fixture {
    pub(super) async fn new(
        cosmos: bool,
        rules: Vec<Arc<crate::fault_injection::FaultInjectionRule>>,
    ) -> Result<Self> {
        Self::with_store(cosmos, rules, |store| store).await
    }

    pub(super) async fn with_store(
        cosmos: bool,
        rules: Vec<Arc<crate::fault_injection::FaultInjectionRule>>,
        wrap: impl FnOnce(Arc<dyn ChangeFeedLeaseStore>) -> Arc<dyn ChangeFeedLeaseStore>,
    ) -> Result<Self> {
        Self::with_store_and_handler(cosmos, rules, wrap, None).await
    }

    pub(super) async fn with_store_and_handler(
        cosmos: bool,
        rules: Vec<Arc<crate::fault_injection::FaultInjectionRule>>,
        wrap: impl FnOnce(Arc<dyn ChangeFeedLeaseStore>) -> Arc<dyn ChangeFeedLeaseStore>,
        handler: Option<Arc<dyn crate::diagnostics::DiagnosticsHandler>>,
    ) -> Result<Self> {
        let _ = tracing_subscriber::fmt()
            .with_env_filter("error")
            .with_test_writer()
            .try_init();
        let live = std::env::var("AZURE_COSMOS_CFP_LIVE").as_deref() == Ok("1");
        let isolate_retries = !rules.is_empty();
        let mut setup = Setup::with_faults(cosmos || live, rules).await?;
        if live && !cosmos {
            setup.backend = Backend::Map(Arc::new(super::MapBacking::default()));
        }
        let store = wrap(setup.provider().await?);
        let run = uuid::Uuid::new_v4().simple().to_string();
        let source_name = format!("source-{run}");
        let (old, _) = setup.source.change_feed_source();
        let mut operation = OperationOptions::default();
        if live {
            operation.binary_encoding = Some(
                azure_data_cosmos_driver::options::BinaryEncodingOptions::new().with_enabled(false),
            );
        }
        if isolate_retries {
            operation.max_failover_retry_count = Some(0);
            operation.max_session_retry_count = Some(0);
            operation.throttling_retry_options = Some(
                azure_data_cosmos_driver::options::ThrottlingRetryOptionsBuilder::new()
                    .with_max_retry_count(0)
                    .build(),
            );
        }
        let mut options =
            azure_data_cosmos_driver::options::DriverOptions::builder(old.account().clone())
                .with_operation_options(operation)
                .with_change_feed_lease_store(store.clone());
        if let Some(rules) = old.options().fault_injection_rules() {
            options = options.with_fault_injection_rules(rules.to_vec())?;
        }
        let driver = old
            .runtime_for_testing()
            .create_driver(options.build())
            .await?;
        let mut client = CosmosClient::from(driver);
        if let Some(handler) = handler {
            client.context.diagnostics_handlers = client
                .context
                .diagnostics_handlers
                .clone()
                .with_handler(handler);
        }
        assert_eq!(
            client.context.binary_encoding.enabled, !live,
            "source encoding must match its explicit fixture configuration"
        );
        let database_name = if live {
            required_env("DATABASE_NAME")?
        } else {
            "cfp-init".into()
        };
        let database = client.database_client(&database_name);
        if let Some(emulator) = &setup.emulator {
            emulator.store().create_container_with_config(
                "cfp-init",
                &source_name,
                serde_json::from_value(json!({"paths":["/id"],"kind":"Hash","version":2}))?,
                azure_data_cosmos_driver::in_memory_emulator::ContainerConfig::new()
                    .with_partition_count(2)
                    .build()?,
            );
        } else {
            database
                .create_container(
                    crate::models::ContainerProperties::new(
                        source_name.clone(),
                        serde_json::from_value(json!({"paths":["/id"],"kind":"Hash","version":2}))?,
                    ),
                    None,
                )
                .await?;
        }
        let source = database.container_client(&source_name, None).await?;
        let (source_driver, reference) = source.change_feed_source();
        let account_id = reference
            .account()
            .endpoint()
            .host_str()
            .unwrap()
            .split('.')
            .next()
            .unwrap()
            .to_ascii_lowercase();
        let namespace = format!(
            "{run}_{account_id}_{}_{}",
            reference.database_rid(),
            reference.rid()
        );
        let app = Arc::new(Application::default());
        APPLICATIONS
            .get_or_init(Default::default)
            .lock()
            .unwrap()
            .insert(run.clone(), app.clone());
        Ok(Self {
            setup,
            source,
            store,
            app,
            run,
            namespace,
            source_driver,
        })
    }
    pub(super) fn order(&self, suffix: &str, revision: u32) -> Order {
        let id = format!("{}-{suffix}", self.run);
        Order {
            id: id.clone(),
            pk: Some(id),
            run: Some(self.run.clone()),
            revision: Some(revision),
            description: Some(format!("order version {revision}")),
        }
    }
    pub(super) fn processor(&self, mode: ChangeFeedMode) -> Result<Processor> {
        self.processor_with_delay(mode, Duration::from_millis(30))
    }
    pub(super) fn processor_with_delay(
        &self,
        mode: ChangeFeedMode,
        delay: Duration,
    ) -> Result<Processor> {
        self.processor_with_policy(mode, delay, ChangeFeedCheckpointPolicy::Eager)
    }
    pub(super) fn processor_with_policy(
        &self,
        mode: ChangeFeedMode,
        delay: Duration,
        policy: ChangeFeedCheckpointPolicy,
    ) -> Result<Processor> {
        self.processor_with_worker(mode, "worker", delay, policy)
    }
    pub(super) fn processor_with_worker(
        &self,
        mode: ChangeFeedMode,
        worker: &str,
        delay: Duration,
        policy: ChangeFeedCheckpointPolicy,
    ) -> Result<Processor> {
        let mut builder = ChangeFeedProcessorBuilder::new(
            mode,
            self.source.clone(),
            crate::options::LeaseStoreOptions::DriverConfigured,
            &self.run,
            worker,
            handle,
        );
        builder = builder
            .with_checkpoint_policy(policy)
            .with_feed_poll_delay(delay);
        builder.build()
    }
}

pub(super) struct CheckpointStore {
    pub(super) inner: Arc<dyn ChangeFeedLeaseStore>,
    pub(super) hold: Mutex<Option<oneshot::Receiver<()>>>,
    pub(super) entered: AtomicU32,
    pub(super) fault_count: AtomicU32,
    pub(super) unknown: bool,
    pub(super) replacements: AtomicU32,
    pub(super) retriable: std::sync::atomic::AtomicBool,
    pub(super) attempts: Mutex<Vec<(String, String)>>,
    pub(super) acquisitions: Mutex<HashMap<String, u32>>,
}
impl CheckpointStore {
    pub(super) fn new(inner: Arc<dyn ChangeFeedLeaseStore>, unknown: bool) -> Arc<Self> {
        Arc::new(Self {
            inner,
            hold: Mutex::new(None),
            entered: AtomicU32::new(0),
            fault_count: AtomicU32::new(0),
            unknown,
            replacements: AtomicU32::new(0),
            retriable: std::sync::atomic::AtomicBool::new(false),
            attempts: Mutex::new(Vec::new()),
            acquisitions: Mutex::new(HashMap::new()),
        })
    }
}
#[derive(Debug)]
struct CheckpointFailure(LeaseStoreErrorClassification);
impl std::fmt::Display for CheckpointFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("injected checkpoint failure")
    }
}
impl std::error::Error for CheckpointFailure {}
#[async_trait]
impl ChangeFeedLeaseStore for CheckpointStore {
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification {
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
        while let Some(cause) = source {
            if let Some(failure) = cause.downcast_ref::<CheckpointFailure>() {
                return failure.0;
            }
            source = cause.source();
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
        let value: Value = serde_json::from_slice(&payload)?;
        let previous = self.inner.read(ns, id).await?.expect("existing lease");
        if value["owner"].is_string() && body(&previous)["owner"].is_null() {
            *self
                .acquisitions
                .lock()
                .unwrap()
                .entry(id.to_owned())
                .or_default() += 1;
        }
        let checkpoint = value["owner"].is_string()
            && value["continuation_token"] != body(&previous)["continuation_token"];
        if checkpoint
            && value["processed_at"].is_string()
            && value["processed_at"] != body(&previous)["processed_at"]
        {
            self.replacements.fetch_add(1, Ordering::SeqCst);
            self.attempts.lock().unwrap().push((
                version.to_owned(),
                value["processed_at"].as_str().unwrap().to_owned(),
            ));
            let hold = self.hold.lock().unwrap().take();
            if let Some(hold) = hold {
                self.entered.fetch_add(1, Ordering::SeqCst);
                hold.await
                    .map_err(|_| test_error("checkpoint barrier canceled"))?;
            }
            if self
                .fault_count
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                    count.checked_sub(1)
                })
                .is_ok()
            {
                let outcome = if self.unknown {
                    assert!(matches!(
                        self.inner.replace(ns, id, version, payload).await?,
                        LeaseStoreMutation::Applied(_)
                    ));
                    LeaseStoreWriteOutcome::Unknown
                } else {
                    LeaseStoreWriteOutcome::NotApplied
                };
                return Err(CosmosError::builder()
                    .with_status(super::CosmosStatus::new(
                        azure_core::http::StatusCode::ServiceUnavailable,
                    ))
                    .with_source(CheckpointFailure(LeaseStoreErrorClassification {
                        retry_disposition: if self.retriable.load(Ordering::SeqCst) {
                            LeaseStoreRetryDisposition::Retriable
                        } else {
                            LeaseStoreRetryDisposition::NonRetriable
                        },
                        write_outcome: outcome,
                    }))
                    .build());
            }
        }
        self.inner.replace(ns, id, version, payload).await
    }
}

#[tokio::test]
async fn sdk_callback_then_checkpoint_barrier_blocks_the_next_page_and_preserves_heartbeat(
) -> Result<()> {
    for cosmos in [false, true] {
        let wrapper = Arc::new(Mutex::new(None));
        let capture = wrapper.clone();
        let fixture = Fixture::with_store(cosmos, Vec::new(), move |store| {
            let store = CheckpointStore::new(store, false);
            *capture.lock().unwrap() = Some(store.clone());
            store
        })
        .await?;
        let store = wrapper.lock().unwrap().clone().unwrap();
        let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
        processor.start().await?;
        let result: Result<()> = async {
            fixture.ready().await?;
            store.replacements.store(0, Ordering::SeqCst);
            let (release_callback, hold_callback) = oneshot::channel();
            *fixture.app.pause.lock().unwrap() = Some(hold_callback);
            let order = fixture.order("barrier", 1);
            fixture
                .source
                .create_item(&order.id, &order.id, &order, None)
                .await?;
            until(|| async { Ok(fixture.app.entered.load(Ordering::SeqCst) == 1) }).await?;
            assert_eq!(store.replacements.load(Ordering::SeqCst), 0);
            let before = entries(store.as_ref(), &fixture.namespace).await?;
            // A provider checkpoint is held after the real callback finishes.
            let (release_checkpoint, hold_checkpoint) = oneshot::channel();
            *store.hold.lock().unwrap() = Some(hold_checkpoint);
            until(|| async {
                let current = entries(store.as_ref(), &fixture.namespace).await?;
                Ok(current
                    .iter()
                    .filter(|entry| !entry.id.starts_with('.'))
                    .all(|entry| {
                        let old = before.iter().find(|old| old.id == entry.id).unwrap();
                        body(entry)["last_heartbeat_at"] != body(old)["last_heartbeat_at"]
                    }))
            })
            .await?;
            release_callback.send(()).unwrap();
            until(|| async { Ok(store.entered.load(Ordering::SeqCst) == 1) }).await?;
            let reads = Arc::new(AtomicU32::new(0));
            let count = reads.clone();
            processor
                .processing_for_testing()
                .set_before_read_observer(Arc::new(move |_| {
                    count.fetch_add(1, Ordering::SeqCst);
                    async {}.boxed()
                }));
            let next = fixture.order("barrier", 2);
            fixture
                .source
                .replace_item(&next.id, &next.id, &next, None)
                .await?;
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(
                reads.load(Ordering::SeqCst),
                0,
                "no prefetch while checkpoint is held"
            );
            assert_eq!(fixture.app.entered.load(Ordering::SeqCst), 1);
            release_checkpoint.send(()).unwrap();
            fixture.written_and_persisted(&[order, next]).await?;
            Ok(())
        }
        .await;
        let stopped = processor.stop().await;
        result?;
        stopped?;
        fixture.cleanup().await?;
    }
    Ok(())
}

pub(super) fn source_fault(
    hits: u32,
    delay: u64,
) -> Arc<crate::fault_injection::FaultInjectionRule> {
    use crate::fault_injection::{
        CustomResponseBuilder, FaultInjectionConditionBuilder, FaultInjectionResultBuilder,
        FaultInjectionRuleBuilder, FaultOperationType,
    };
    let response = CustomResponseBuilder::new(azure_core::http::StatusCode::TooManyRequests)
        .with_header("x-ms-retry-after-ms", delay.to_string())
        .with_body(b"{\"message\":\"poll injected 429\"}".to_vec())
        .build();
    let rule = Arc::new(
        FaultInjectionRuleBuilder::new(
            format!("source-{}", uuid::Uuid::new_v4()),
            FaultInjectionResultBuilder::new()
                .with_custom_response(response)
                .build(),
        )
        .with_condition(
            FaultInjectionConditionBuilder::new()
                .with_operation_type(FaultOperationType::ChangeFeedItem)
                .with_container_id("/colls/source-")
                .build(),
        )
        .with_hit_limit(hits)
        .build(),
    );
    rule.disable();
    rule
}

#[tokio::test]
async fn exhausted_a_poll_moves_behind_b_and_resumes_saved_progress_without_reacquisition(
) -> Result<()> {
    for mode in [
        ChangeFeedMode::LatestVersion,
        ChangeFeedMode::AllVersionsAndDeletes,
    ] {
        for cosmos in [false, true] {
            let rule = source_fault(6, 20);
            let second_rule = source_fault(6, 20);
            let wrapper = Arc::new(Mutex::new(None));
            let capture = wrapper.clone();
            let fixture = Fixture::with_store(
                cosmos,
                vec![rule.clone(), second_rule.clone()],
                move |inner| {
                    let store = CheckpointStore::new(inner, false);
                    *capture.lock().unwrap() = Some(store.clone());
                    store
                },
            )
            .await?;
            let store = wrapper.lock().unwrap().clone().unwrap();
            let processor = fixture.processor_with_delay(mode, Duration::from_secs(12))?;
            processor.start().await?;
            let result: Result<()> = async {
                fixture.ready().await?;
                let leases: Vec<_> = entries(fixture.store.as_ref(), &fixture.namespace)
                    .await?
                    .into_iter()
                    .filter(|entry| !entry.id.starts_with('.'))
                    .collect();
                assert!(leases.len() >= 2, "A/B require distinct partition leases");
                let a = leases[0].id.clone();
                let (release, wait) = oneshot::channel();
                let wait = wait.shared();
                let entered = Arc::new(AtomicU32::new(0));
                let count = entered.clone();
                let a_id = a.clone();
                let fault = rule.clone();
                let calls = Arc::new(Mutex::new(Vec::<String>::new()));
                let observed = calls.clone();
                processor
                    .processing_for_testing()
                    .set_before_read_observer(Arc::new(move |id| {
                        observed.lock().unwrap().push(id.clone());
                        let first = id == a_id
                            && count.fetch_add(u32::from(id == a_id), Ordering::SeqCst) == 0;
                        let wait = wait.clone();
                        let fault = fault.clone();
                        async move {
                            if first {
                                wait.await.unwrap();
                                fault.enable();
                            }
                        }
                        .boxed()
                    }));
                until(|| async { Ok(entered.load(Ordering::SeqCst) > 0) }).await?;
                let (_, source) = fixture.source.change_feed_source();
                let definition = source.partition_key_definition();
                let bounds = &body(&leases[0])["feed_range"]["Range"];
                let mut a_order = None;
                let mut b_order = None;
                for index in 0..200 {
                    let order = fixture.order(&index.to_string(), 1);
                    let key = crate::models::PartitionKey::from(order.id.clone());
                    let key_range =
                        azure_data_cosmos_driver::models::FeedRange::for_partition(key, definition);
                    let epk = key_range.min_inclusive();
                    let a_min: azure_data_cosmos_driver::models::EffectivePartitionKey =
                        bounds["min"].as_str().unwrap().try_into()?;
                    let a_max: azure_data_cosmos_driver::models::EffectivePartitionKey =
                        bounds["max"].as_str().unwrap().try_into()?;
                    if epk >= &a_min && epk < &a_max {
                        a_order.get_or_insert(order);
                    } else {
                        b_order.get_or_insert(order);
                    }
                    if a_order.is_some() && b_order.is_some() {
                        break;
                    }
                }
                let a_order = a_order.expect("key routed to A");
                let b_order = b_order.expect("key routed to B");
                fixture
                    .source
                    .create_item(&a_order.id, &a_order.id, &a_order, None)
                    .await?;
                fixture
                    .source
                    .create_item(&b_order.id, &b_order.id, &b_order, None)
                    .await?;
                release.send(()).unwrap();
                fixture
                    .written_and_persisted(std::slice::from_ref(&b_order))
                    .await?;
                assert!(!fixture
                    .app
                    .delivered
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| event.current.as_ref() == Some(&a_order)));
                let failed = fixture.store.read(&fixture.namespace, &a).await?.unwrap();
                assert_eq!(
                    body(&failed)["continuation_token"],
                    body(&leases[0])["continuation_token"]
                );
                let renewal_baseline = entries(fixture.store.as_ref(), &fixture.namespace).await?;
                until(|| async {
                    let records = entries(fixture.store.as_ref(), &fixture.namespace).await?;
                    Ok(records
                        .iter()
                        .filter(|entry| !entry.id.starts_with('.'))
                        .all(|entry| {
                            let old = renewal_baseline
                                .iter()
                                .find(|old| old.id == entry.id)
                                .unwrap();
                            body(entry)["last_heartbeat_at"] != body(old)["last_heartbeat_at"]
                        }))
                })
                .await?;
                fixture
                    .written_and_persisted(&[a_order.clone(), b_order.clone()])
                    .await?;
                assert_eq!(rule.hit_count(), 6);
                let calls = calls.lock().unwrap().clone();
                let first_a = calls.iter().position(|id| id == &a).unwrap();
                assert!(
                    calls[first_a..first_a + 6].iter().all(|id| id == &a),
                    "six A poll invocations: {calls:?}"
                );
                assert_ne!(
                    calls[first_a + 6],
                    a,
                    "SDK's next request must serve B, not retry A forever"
                );
                let delivered = fixture.app.delivered.lock().unwrap().clone();
                let b = delivered
                    .iter()
                    .position(|event| event.current.as_ref() == Some(&b_order))
                    .unwrap();
                let a_event = delivered
                    .iter()
                    .position(|event| event.current.as_ref() == Some(&a_order))
                    .unwrap();
                assert!(b < a_event, "B must deliver before A's later turn");
                let current = fixture.store.read(&fixture.namespace, &a).await?.unwrap();
                assert_eq!(body(&current)["owner"], "worker");
                assert_eq!(store.acquisitions.lock().unwrap()[&a], 1);
                let (release, wait) = oneshot::channel();
                let wait = wait.shared();
                let entered = Arc::new(AtomicU32::new(0));
                let count = entered.clone();
                let a_id = a.clone();
                let fault = second_rule.clone();
                processor
                    .processing_for_testing()
                    .set_before_read_observer(Arc::new(move |id| {
                        let first = id == a_id
                            && count.fetch_add(u32::from(id == a_id), Ordering::SeqCst) == 0;
                        let wait = wait.clone();
                        let fault = fault.clone();
                        async move {
                            if first {
                                wait.await.unwrap();
                                fault.enable();
                            }
                        }
                        .boxed()
                    }));
                until(|| async { Ok(entered.load(Ordering::SeqCst) > 0) }).await?;
                let mut a_next = a_order.clone();
                a_next.revision = Some(2);
                a_next.description = Some("second A wave".into());
                let mut b_next = b_order.clone();
                b_next.revision = Some(2);
                b_next.description = Some("second B wave".into());
                fixture
                    .source
                    .replace_item(&a_next.id, &a_next.id, &a_next, None)
                    .await?;
                fixture
                    .source
                    .replace_item(&b_next.id, &b_next.id, &b_next, None)
                    .await?;
                release.send(()).unwrap();
                fixture
                    .written_and_persisted(std::slice::from_ref(&b_next))
                    .await?;
                assert!(!fixture
                    .app
                    .delivered
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|event| event.current.as_ref() == Some(&a_next)));
                fixture.written_and_persisted(&[a_next, b_next]).await?;
                assert_eq!(second_rule.hit_count(), 6);
                assert_eq!(store.acquisitions.lock().unwrap()[&a], 1);
                Ok(())
            }
            .await;
            rule.disable();
            second_rule.disable();
            let stopped = processor.stop().await;
            result?;
            stopped?;
            fixture.cleanup().await?;
        }
    }
    Ok(())
}
impl Fixture {
    pub(super) async fn drive_not_modified_polls(
        driver: &azure_data_cosmos_driver::change_feed::processing::ChangeFeedDriverProcessor,
        polls: u32,
    ) -> Result<()> {
        let seen = Arc::new(AtomicU32::new(0));
        let counter = seen.clone();
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let done = Arc::new(Mutex::new(Some(done_tx)));
        driver.set_before_read_observer(Arc::new(move |_| {
            let count = counter.fetch_add(1, Ordering::SeqCst) + 1;
            let done = done.clone();
            async move {
                if count > polls {
                    if let Some(tx) = done.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    futures::future::pending::<()>().await;
                }
            }
            .boxed()
        }));
        let result = match futures::future::select(Box::pin(driver.next_batch()), done_rx).await {
            futures::future::Either::Right((Ok(()), _)) => Ok(()),
            futures::future::Either::Right((Err(_), _)) => {
                Err(test_error("poll barrier closed unexpectedly"))
            }
            futures::future::Either::Left((Err(error), _)) => Err(error),
            futures::future::Either::Left((Ok(_), _)) => {
                Err(test_error("unexpected 200 OK batch during 304 poll loop"))
            }
        };
        driver.set_before_read_observer(Arc::new(|_| async {}.boxed()));
        result
    }

    pub(super) async fn prime_driver(
        &self,
        driver: &azure_data_cosmos_driver::change_feed::processing::ChangeFeedDriverProcessor,
    ) -> Result<()> {
        let (_, source) = self.source.change_feed_source();
        let leases = self
            .source_driver
            .resolve_all_partition_key_ranges(&source, true)
            .await?
            .unwrap()
            .len();
        Self::drive_not_modified_polls(driver, leases as u32).await?;
        self.ready().await
    }

    pub(super) async fn ready(&self) -> Result<()> {
        let (_, source) = self.source.change_feed_source();
        let ranges = self
            .source_driver
            .resolve_all_partition_key_ranges(&source, true)
            .await?
            .unwrap();
        until(|| async {
            let leases = entries(self.store.as_ref(), &self.namespace).await?;
            Ok(leases
                .iter()
                .filter(|entry| {
                    !entry.id.starts_with('.') && body(entry)["continuation_token"].is_string()
                })
                .count()
                == ranges.len())
        })
        .await
    }
    pub(super) async fn written_and_persisted(&self, expected: &[Order]) -> Result<()> {
        let result = until(|| async {
            let delivered = self.app.delivered.lock().unwrap().clone();
            let received = expected.iter().all(|expected| {
                delivered
                    .iter()
                    .any(|entry| entry.current.as_ref() == Some(expected))
            });
            let records = entries(self.store.as_ref(), &self.namespace).await?;
            let persisted = delivered
                .iter()
                .filter(|entry| {
                    entry
                        .current
                        .as_ref()
                        .is_some_and(|value| expected.contains(value))
                })
                .all(|entry| {
                    records.iter().any(|record| {
                        record.id == entry.lease
                            && body(record)["processed_at"].as_str().is_some_and(|value| {
                                azure_core::time::OffsetDateTime::parse(
                                    value,
                                    &time::format_description::well_known::Rfc3339,
                                )
                                .is_ok_and(|timestamp| timestamp >= entry.completed_at)
                            })
                    })
                });
            Ok(received && persisted)
        })
        .await;
        if result.is_err() {
            let delivered = self.app.delivered.lock().unwrap().clone();
            eprintln!(
                "Readback deadline: expected={expected:?}, received={:?}",
                delivered
                    .iter()
                    .map(|event| (&event.current, &event.lease, event.completed_at))
                    .collect::<Vec<_>>()
            );
            for entry in entries(self.store.as_ref(), &self.namespace).await? {
                eprintln!("Readback stored state: id={}, owner={}, processed_at={}, continuation_present={}",entry.id,body(&entry)["owner"],body(&entry)["processed_at"],body(&entry)["continuation_token"].is_string());
            }
        }
        result
    }
    pub(super) async fn cleanup(&self) -> Result<()> {
        cleanup(self.store.as_ref(), &self.namespace).await?;
        APPLICATIONS
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .remove(&self.run);
        if self.setup.emulator.is_none() {
            eprintln!("Test-owned source container remains for management-plane database cleanup: source-{}",self.run);
        }
        Ok(())
    }

    pub(super) async fn driver_processor(
        &self,
        mode: ChangeFeedMode,
        idle_delay: Duration,
    ) -> Result<azure_data_cosmos_driver::change_feed::processing::ChangeFeedDriverProcessor> {
        let (driver, container) = self.source.change_feed_source();
        let processor =
            azure_data_cosmos_driver::change_feed::processing::ChangeFeedDriverProcessor::configure(
                driver,
                container,
                azure_data_cosmos_driver::change_feed::processing::ChangeFeedLeaseStoreTarget::Custom(
                    self.store.clone(),
                ),
                azure_data_cosmos_driver::change_feed::processing::ChangeFeedDriverStartOptions {
                    bootstrap: super::driver::bootstrap::BootstrapOptions {
                        workload_name: self.run.clone(),
                        worker_name: "worker".into(),
                        feed_mode: mode,
                        bootstrap_timeout: Duration::from_secs(120),
                        verify_lease_coverage: false,
                    },
                    processing:
                        azure_data_cosmos_driver::change_feed::processing::ChangeFeedProcessingOptions {
                            start: crate::options::ChangeFeedStartFrom::Now,
                            max_item_count: crate::options::MaxItemCountHint::Limit(
                                NonZeroU32::new(100).unwrap(),
                            ),
                            idle_delay,
                        },
                },
            )?;
        processor.start().await?;
        Ok(processor)
    }
}

pub(super) async fn until<F, Fut>(mut condition: F) -> Result<()>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool>>,
{
    tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            if condition().await? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| test_error("processing observation deadline expired"))?
}

fn expected_partition_metadata(source: &ContainerClient, written: &Order) -> Result<Value> {
    let (_, reference) = source.change_feed_source();
    let item = serde_json::to_value(written)?;
    let mut expected = serde_json::Map::new();
    for path in reference.partition_key_definition().paths() {
        let value = item
            .pointer(path)
            .ok_or_else(|| test_error("written item is missing its partition-key value"))?;
        let name = path
            .strip_prefix('/')
            .ok_or_else(|| test_error("invalid fixture partition-key path"))?;
        expected.insert(name.to_owned(), value.clone());
    }
    if expected.is_empty() {
        return Err(test_error("fixture partition-key definition has no paths"));
    }
    Ok(Value::Object(expected))
}

#[tokio::test]
async fn sdk_eager_two_wave_ingestion_reads_back_written_documents() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("error")
        .with_test_writer()
        .try_init();
    for cosmos in [false, true] {
        eprintln!("CFP ingestion preparing: cosmos={cosmos}");
        let fixture = Fixture::new(cosmos, Vec::new()).await?;
        let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
        eprintln!("CFP ingestion starting: cosmos={cosmos}");
        tokio::time::timeout(Duration::from_secs(30), processor.start())
            .await
            .map_err(|_| test_error("processor start deadline"))??;
        let run: Result<()> = async {
            eprintln!("CFP ingestion waiting for saved Now positions: cosmos={cosmos}");
            fixture.ready().await?;
            eprintln!("CFP ingestion primed: cosmos={cosmos}");
            assert_eq!(fixture.app.entered.load(Ordering::SeqCst), 0);
            let first: Vec<_> = (0..4)
                .map(|index| fixture.order(&index.to_string(), 1))
                .collect();
            for order in &first {
                fixture
                    .source
                    .create_item(&order.id, &order.id, order, None)
                    .await?;
            }

            fixture.written_and_persisted(&first).await?;
            let second: Vec<_> = (0..4)
                .map(|index| fixture.order(&index.to_string(), 2))
                .collect();
            for order in &second {
                fixture
                    .source
                    .replace_item(&order.id, &order.id, order, None)
                    .await?;
            }
            fixture.written_and_persisted(&second).await?;
            let delivered = fixture.app.delivered.lock().unwrap().clone();
            assert!(delivered.iter().all(|entry| entry.previous.is_none()));
            assert!(delivered.iter().all(|entry| entry
                .metadata
                .as_ref()
                .is_none_or(|metadata| metadata.operation_type().is_none())));
            assert!(fixture.app.entered.load(Ordering::SeqCst) >= 2);
            Ok(())
        }
        .await;
        eprintln!("CFP typed ingestion result: cosmos={cosmos}, result={run:?}");
        let stopped = tokio::time::timeout(Duration::from_secs(30), processor.stop())
            .await
            .map_err(|_| test_error("processor stop deadline"))?;
        run?;
        stopped?;
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn capturing_closure_handler_receives_typed_batches_without_globals() -> Result<()> {
    let fixture = Fixture::new(false, Vec::new()).await?;
    let delivered = Arc::new(Mutex::new(Vec::<Order>::new()));
    let sink = delivered.clone();
    let processor: ChangeFeedProcessor<Order> = ChangeFeedProcessorBuilder::new(
        ChangeFeedMode::LatestVersion,
        fixture.source.clone(),
        crate::options::LeaseStoreOptions::DriverConfigured,
        &fixture.run,
        "worker",
        move |_context: ChangeFeedProcessorContext, changes: Vec<ChangeFeedItem<Order>>| {
            let sink = sink.clone();
            async move {
                sink.lock()
                    .unwrap()
                    .extend(changes.iter().filter_map(|item| item.current().cloned()));
                Ok(())
            }
        },
    )
    .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(20))
    .build()?;
    processor.start().await?;
    fixture.ready().await?;
    let order = fixture.order("captured", 1);
    fixture
        .source
        .create_item(&order.id, &order.id, &order, None)
        .await?;
    until(|| async { Ok(delivered.lock().unwrap().contains(&order)) }).await?;
    processor.stop().await?;
    fixture.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn sdk_callback_errors_and_panics_replay_without_advancing_failed_progress() -> Result<()> {
    for cosmos in [false, true] {
        for panic in [false, true] {
            let fixture = Fixture::new(cosmos, Vec::new()).await?;
            if panic {
                fixture.app.panic_once.store(1, Ordering::SeqCst);
            } else {
                fixture.app.errors.store(1, Ordering::SeqCst);
            }
            let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
            processor.start().await?;
            let result: Result<()> = async {
                fixture.ready().await?;
                let order = fixture.order("failure", 1);
                fixture
                    .source
                    .create_item(&order.id, &order.id, &order, None)
                    .await?;
                fixture.written_and_persisted(&[order]).await?;
                assert!(
                    fixture.app.entered.load(Ordering::SeqCst) >= 2,
                    "failure must replay on a later turn"
                );
                assert_eq!(fixture.app.delivered.lock().unwrap().len(), 1);
                Ok(())
            }
            .await;
            let stopped = processor.stop().await;
            result?;
            stopped?;
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "timestamp filtering requires real Cosmos; current emulator ignores If-Modified-Since"]
async fn sdk_timestamp_start_delivers_only_eligible_written_items() -> Result<()> {
    if std::env::var("AZURE_COSMOS_CFP_LIVE").as_deref() != Ok("1") {
        return Err(test_error(
            "timestamp start assertions require a capable real source backend",
        ));
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter("error,cosmos_cfp_timestamp=debug")
        .with_test_writer()
        .try_init();
    for cosmos in [false, true] {
        let fixture = Fixture::new(cosmos, Vec::new()).await?;
        let old = fixture.order("old", 1);
        fixture
            .source
            .create_item(&old.id, &old.id, &old, None)
            .await?;
        let boundary = (azure_core::time::OffsetDateTime::now_utc() + time::Duration::seconds(2))
            .replace_nanosecond(0)
            .unwrap();
        let remaining = boundary - azure_core::time::OffsetDateTime::now_utc();
        // The wire start has one-second precision; keep eligible writes beyond that boundary.
        tokio::time::sleep(
            Duration::try_from(remaining.max(time::Duration::ZERO)).unwrap()
                + Duration::from_secs(3),
        )
        .await;
        let new = fixture.order("new", 2);
        fixture
            .source
            .create_item(&new.id, &new.id, &new, None)
            .await?;
        for order in [&old, &new] {
            let written: Value = fixture
                .source
                .read_item(&order.id, &order.id, None)
                .await?
                .into_model()?;
            eprintln!("Timestamp fixture evidence: cosmos_lease_store={cosmos}, boundary={boundary}, boundary_epoch={}, local_now={}, id={}, service_ts={}, body={written}",
                boundary.unix_timestamp(), azure_core::time::OffsetDateTime::now_utc(), order.id, written["_ts"]);
        }
        let processor = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.source.clone(),
            crate::options::LeaseStoreOptions::DriverConfigured,
            &fixture.run,
            "worker",
            handle,
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_start_time(boundary)
        .with_feed_poll_delay(Duration::from_millis(30))
        .build()?;
        processor.start().await?;
        let result = fixture
            .written_and_persisted(std::slice::from_ref(&new))
            .await;
        let stopped = processor.stop().await;
        result?;
        stopped?;
        assert!(fixture
            .app
            .delivered
            .lock()
            .unwrap()
            .iter()
            .all(|entry| entry.current.as_ref() == Some(&new)));
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn abandoned_batches_and_read_cancellation_requeue_once_without_checkpoint() -> Result<()> {
    for mode in [
        ChangeFeedMode::LatestVersion,
        ChangeFeedMode::AllVersionsAndDeletes,
    ] {
        for cosmos in [false, true] {
            let fixture = Fixture::new(cosmos, Vec::new()).await?;
            let driver = fixture.driver_processor(mode, Duration::ZERO).await?;
            let result: Result<()> = async {
                fixture.prime_driver(&driver).await?;
                for index in 0..20 {
                    let order = fixture.order(&format!("abandon-{index}"), 1);
                    fixture
                        .source
                        .create_item(&order.id, &order.id, &order, None)
                        .await?;
                }
                let before = entries(fixture.store.as_ref(), &fixture.namespace).await?;
                let (release, hold) = oneshot::channel::<()>();
                let hold = hold.shared();
                let seen = Arc::new(AtomicU32::new(0));
                let observation = seen.clone();
                let selected = Arc::new(Mutex::new(None));
                let capture = selected.clone();
                driver.set_before_read_observer(Arc::new(move |id| {
                    let hold = hold.clone();
                    let first = observation.fetch_add(1, Ordering::SeqCst) == 0;
                    if first {
                        *capture.lock().unwrap() = Some(id);
                    }
                    async move {
                        if first {
                            hold.await.unwrap();
                        }
                    }
                    .boxed()
                }));
                let mut read = Box::pin(driver.next_batch());
                futures::future::poll_fn(|cx| match read.as_mut().poll(cx) {
                    std::task::Poll::Pending if seen.load(Ordering::SeqCst) > 0 => {
                        std::task::Poll::Ready(())
                    }
                    std::task::Poll::Pending => std::task::Poll::Pending,
                    std::task::Poll::Ready(_) => panic!("read must stay held"),
                })
                .await;
                drop(read);
                drop(release);
                let canceled = selected.lock().unwrap().clone().unwrap();
                let next = driver.next_batch().await?;
                assert_ne!(next.lease_id(), canceled);
                next.abandon();
                assert_eq!(
                    entries(fixture.store.as_ref(), &fixture.namespace).await?,
                    before
                );
                let again = driver.next_batch().await?;
                assert_eq!(again.lease_id(), canceled);
                drop(again);
                assert_eq!(
                    entries(fixture.store.as_ref(), &fixture.namespace).await?,
                    before
                );
                Ok(())
            }
            .await;
            let stopped = driver.stop().await;
            result?;
            stopped?;
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn checkpoint_known_failure_replays_but_post_commit_unknown_ends_acquisition() -> Result<()> {
    for cosmos in [false, true] {
        for unknown in [false, true] {
            let wrapper = Arc::new(Mutex::new(None));
            let capture = wrapper.clone();
            let fixture = Fixture::with_store(cosmos, Vec::new(), move |inner| {
                let store = CheckpointStore::new(inner, unknown);
                *capture.lock().unwrap() = Some(store.clone());
                store
            })
            .await?;
            let store = wrapper.lock().unwrap().clone().unwrap();
            let driver = fixture
                .driver_processor(ChangeFeedMode::LatestVersion, Duration::ZERO)
                .await?;
            let result: Result<()> = async {
                fixture.prime_driver(&driver).await?;
                let orders: Vec<_> = (0..20).map(|i| fixture.order(&i.to_string(), 1)).collect();
                for order in &orders {
                    fixture
                        .source
                        .create_item(&order.id, &order.id, order, None)
                        .await?;
                }
                let batch = driver.next_batch().await?;
                let id = batch.lease_id();
                let before = fixture.store.read(&fixture.namespace, &id).await?.unwrap();
                store.fault_count.store(1, Ordering::SeqCst);
                assert!(batch
                    .acknowledge(Some(azure_core::time::OffsetDateTime::now_utc()))
                    .await
                    .is_err());
                let after = fixture.store.read(&fixture.namespace, &id).await?.unwrap();
                if unknown {
                    assert_ne!(before.version, after.version);
                } else {
                    assert_eq!(before, after);
                }
                let b = driver.next_batch().await?;
                assert_ne!(b.lease_id(), id);
                b.acknowledge(Some(azure_core::time::OffsetDateTime::now_utc()))
                    .await?;
                if !unknown {
                    let replay = driver.next_batch().await?;
                    assert_eq!(replay.lease_id(), id);
                    replay
                        .acknowledge(Some(azure_core::time::OffsetDateTime::now_utc()))
                        .await?;
                }
                Ok(())
            }
            .await;
            let stopped = driver.stop().await;
            result?;
            if unknown {
                assert!(stopped.is_err());
            } else {
                stopped?;
            }
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires AVAD-enabled real Cosmos account; emulator has no version/delete/TTL history"]
async fn sdk_avad_history_and_metadata_are_service_derived() -> Result<()> {
    if std::env::var("AZURE_COSMOS_CFP_LIVE").as_deref() != Ok("1") {
        return Err(test_error(
            "AVAD history requires authorized capable real account",
        ));
    }
    let mut failure = None;
    for cosmos in [false, true] {
        eprintln!("AVAD history configuration: cosmos_lease_store={cosmos}, retained_images=not_configured, explicit_delete_ttl=absent_or_false, partition_key_contract=property_object, timestamp_tolerance_seconds=2");
        let fixture = Fixture::new(cosmos, Vec::new()).await?;
        let processor = fixture.processor(ChangeFeedMode::AllVersionsAndDeletes)?;
        processor.start().await?;
        let result: Result<()> = async {
            fixture.ready().await?;
            let start = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            let order = fixture.order("avad", 1);
            let (release, hold) = oneshot::channel();
            *fixture.app.pause.lock().unwrap() = Some(hold);
            fixture
                .source
                .create_item(&order.id, &order.id, &order, None)
                .await?;
            until(|| async { Ok(fixture.app.entered.load(Ordering::SeqCst) == 1) }).await?;
            let mut versions = vec![order.clone()];
            for revision in [2, 3] {
                let order = fixture.order("avad", revision);
                fixture
                    .source
                    .replace_item(&order.id, &order.id, &order, None)
                    .await?;
                versions.push(order);
            }
            fixture
                .source
                .delete_item(&order.id, &order.id, None)
                .await?;
            release.send(()).unwrap();
            until(|| async { Ok(fixture.app.delivered.lock().unwrap().len() >= 4) }).await?;
            let delivered = fixture.app.delivered.lock().unwrap().clone();
            assert_eq!(delivered.len(), 4);
            until(|| async {
                let records = entries(fixture.store.as_ref(), &fixture.namespace).await?;
                Ok(delivered.iter().all(|event| {
                    records.iter().any(|record| {
                        record.id == event.lease
                            && body(record)["processed_at"].as_str().is_some_and(|value| {
                                azure_core::time::OffsetDateTime::parse(
                                    value,
                                    &time::format_description::well_known::Rfc3339,
                                )
                                .is_ok_and(|timestamp| timestamp >= event.completed_at)
                            })
                    })
                }))
            })
            .await?;
            let mut previous_lsn = None;
            for (index, event) in delivered.iter().enumerate() {
                let metadata = event.metadata.as_ref().expect("AVAD requires metadata");
                eprintln!("AVAD event: cosmos_lease_store={cosmos}, index={index}, current={:?}, previous={:?}, operation={:?}, lsn={:?}, crts={:?}, previous_image_lsn={:?}, ttl_expired={:?}, id={:?}, partition_key={:?}",
                    event.current, event.previous, metadata.operation_type(), metadata.lsn(),
                    metadata.conflict_resolution_timestamp(), metadata.previous_image_lsn(),
                    metadata.time_to_live_expired(), metadata.id(), metadata.partition_key());
                assert!(event.previous.is_none(), "default fixture must work without retained images");
                let operation = if index == 0 {
                    ChangeFeedOperationType::Create
                } else if index == 3 {
                    ChangeFeedOperationType::Delete
                } else {
                    ChangeFeedOperationType::Replace
                };
                assert_eq!(metadata.operation_type(), Some(operation));
                let lsn = metadata.lsn().expect("AVAD LSN");
                if index == 0 {
                    assert!(metadata.previous_image_lsn().is_none(), "create has no preceding image");
                }
                if let Some(previous) = previous_lsn {
                    assert!(lsn > previous);
                    assert_eq!(metadata.previous_image_lsn(), Some(previous));
                }
                previous_lsn = Some(lsn);
                let timestamp = metadata
                    .conflict_resolution_timestamp()
                    .expect("AVAD service timestamp");
                assert!(timestamp >= start.saturating_sub(Duration::from_secs(2)));
                assert!(
                    timestamp
                        <= std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            + Duration::from_secs(2)
                );
                assert_ne!(
                    metadata.time_to_live_expired(),
                    Some(true),
                    "explicit deletion is not TTL"
                );
                if index < 3 {
                    assert_eq!(event.current.as_ref(), Some(&versions[index]));
                } else {
                    assert_eq!(metadata.id(), Some(order.id.as_str()));
                    assert!(event.current.as_ref().is_none_or(|current| {
                        (current.id.is_empty() || current.id == order.id)
                            && current.revision.is_none()
                            && current.description.is_none()
                    }), "delete image must be absent or minimal");
                }
            }
            let second = fixture.order("second-wave", 4);
            fixture.source.create_item(&second.id, &second.id, &second, None).await?;
            fixture.written_and_persisted(std::slice::from_ref(&second)).await?;
            let events = fixture.app.delivered.lock().unwrap().clone();
            assert_eq!(events.len(), 5);
            let event = &events[4];
            assert_eq!(event.current.as_ref(), Some(&second));
            let metadata = event.metadata.as_ref().expect("second wave AVAD metadata");
            assert_eq!(metadata.operation_type(), Some(ChangeFeedOperationType::Create));
            assert!(metadata.lsn().is_some());
            assert!(metadata.conflict_resolution_timestamp().is_some());
            eprintln!("AVAD history and durable two-wave readback passed: cosmos_lease_store={cosmos}, events=5, no_pre_images=true");
            let actual = delivered[3].metadata.as_ref().unwrap().partition_key();
            let expected = expected_partition_metadata(&fixture.source, &order)?;
            if actual != Some(&expected) {
                return Err(test_error(&format!(
                    "Spec 04 partition-key metadata contract failed: cosmos_lease_store={cosmos}, expected={expected}, actual={actual:?}"
                )));
            }
            Ok(())
        }
        .await;
        let stopped = processor.stop().await;
        stopped?;
        fixture.cleanup().await?;
        if let Err(error) = result {
            eprintln!("AVAD history acceptance failed: {error}");
            failure = Some(match failure {
                None => error,
                Some(primary) => azure_data_cosmos_driver::CosmosErrorBuilder::from_error(primary)
                    .with_context(format!(
                        "second lease-provider acceptance also failed: {error}"
                    ))
                    .build(),
            });
        }
    }
    failure.map_or(Ok(()), Err)
}

#[derive(Default, Debug)]
struct TtlPollEvidence {
    polls: u32,
    empty: u32,
    changes: u32,
    errors: u32,
    last: String,
}

fn observe_ttl_polls(processor: &Processor) -> Arc<Mutex<TtlPollEvidence>> {
    let evidence = Arc::new(Mutex::new(TtlPollEvidence::default()));
    let observed = evidence.clone();
    processor.processing_for_testing().set_after_read_observer(Arc::new(move |id, saved, result| {
        let mut evidence = observed.lock().unwrap();
        evidence.polls += 1;
        match result {
            Ok((response, candidate)) => {
                if response.status().status_code() == azure_core::http::StatusCode::NotModified {
                    evidence.empty += 1;
                } else {
                    evidence.changes += 1;
                }
                evidence.last = format!("lease={id}, status={}, saved={saved:?}, candidate={candidate}, etag={:?}, source_regions={:?}",
                    response.status(), response.headers().etag, response.diagnostics().regions_contacted());
            }
            Err(error) => {
                evidence.errors += 1;
                evidence.last = format!("lease={id}, saved={saved:?}, error={error}");
            }
        }
    }));
    evidence
}

#[tokio::test]
#[ignore = "requires AVAD-enabled real Cosmos account and service TTL expiration"]
async fn sdk_avad_ttl_ingestion_observes_service_expiration_and_durable_progress() -> Result<()> {
    if std::env::var("AZURE_COSMOS_CFP_LIVE").as_deref() != Ok("1") {
        return Err(test_error(
            "AVAD TTL requires authorized capable real account",
        ));
    }
    let mut failure = None;
    for cosmos in [false, true] {
        eprintln!("AVAD TTL configuration: cosmos_lease_store={cosmos}, default_ttl_seconds=10, observation_deadline_seconds=90, retained_images=not_configured, delete_ttl_expired=required_true, partition_key_contract=property_object, timestamp_tolerance_seconds=2");
        let fixture = Fixture::new(cosmos, Vec::new()).await?;
        let properties = fixture
            .source
            .read(None)
            .await?
            .into_model()?
            .with_default_ttl(crate::models::TimeToLive::Seconds(10));
        fixture.source.replace(properties, None).await?;
        let persisted = fixture.source.read(None).await?.into_model()?;
        eprintln!(
            "AVAD TTL persisted source configuration: cosmos_lease_store={cosmos}, properties={}",
            serde_json::to_string(&persisted)?
        );
        assert_eq!(
            persisted.default_ttl,
            crate::models::TimeToLive::Seconds(10)
        );
        let processor = fixture.processor(ChangeFeedMode::AllVersionsAndDeletes)?;
        processor.start().await?;
        let polls = observe_ttl_polls(&processor);
        let result: Result<()> = async {
            fixture.ready().await?;
            let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
            let order = fixture.order("ttl", 1);
            fixture.source.create_item(&order.id, &order.id, &order, None).await?;
            let written: Value = fixture.source.read_item(&order.id, &order.id, None).await?.into_model()?;
            let modified = written["_ts"].as_i64().ok_or_else(|| test_error("service item timestamp is missing"))?;
            eprintln!("AVAD TTL written source item: cosmos_lease_store={cosmos}, id={}, body={written}, expected_expiration_epoch={}", order.id, modified + 10);
            assert!(written.get("ttl").is_none(), "the fixture must use its container TTL, not override expiration");
            fixture.written_and_persisted(std::slice::from_ref(&order)).await?;
            let observation = std::time::Instant::now();
            let diagnostic_due = Mutex::new(observation);
            let absent = std::sync::atomic::AtomicBool::new(false);
            let deletion = until(|| async {
                let probe = {
                    let mut due = diagnostic_due.lock().unwrap();
                    if std::time::Instant::now() >= *due {
                        *due = std::time::Instant::now() + Duration::from_secs(5);
                        true
                    } else { false }
                };
                if probe {
                    match fixture.source.read_item(&order.id, &order.id, None).await {
                        Ok(response) => {
                            let item: Value = response.into_model()?;
                            eprintln!("AVAD TTL expiration observation: cosmos_lease_store={cosmos}, elapsed_s={:.3}, point_read=present, _ts={}, ttl={}", observation.elapsed().as_secs_f64(), item["_ts"], item["ttl"]);
                        }
                        Err(error) if error.status().status_code() == azure_core::http::StatusCode::NotFound
                            && error.status().sub_status().is_none_or(|status| u16::from(status) == 0) => {
                            absent.store(true, Ordering::SeqCst);
                            eprintln!("AVAD TTL expiration observation: cosmos_lease_store={cosmos}, elapsed_s={:.3}, point_read=not_found, status={}", observation.elapsed().as_secs_f64(), error.status());
                        }
                        Err(error) => return Err(error),
                    }
                    eprintln!("AVAD TTL source-poll observation: cosmos_lease_store={cosmos}, evidence={:?}", polls.lock().unwrap());
                    for entry in entries(fixture.store.as_ref(), &fixture.namespace).await?.into_iter().filter(|entry| !entry.id.starts_with('.')) {
                        eprintln!("AVAD TTL saved-progress observation: cosmos_lease_store={cosmos}, id={}, record={}", entry.id, body(&entry));
                    }
                }
                Ok(fixture.app.delivered.lock().unwrap().len() >= 2)
            }).await;
            eprintln!("AVAD TTL observation ended: cosmos_lease_store={cosmos}, result={deletion:?}, point_read_absence_observed={}, polls={:?}", absent.load(Ordering::SeqCst), polls.lock().unwrap());
            deletion?;
            let events = fixture.app.delivered.lock().unwrap().clone();
            assert_eq!(events.len(), 2);
            assert_eq!(events[0].current.as_ref(), Some(&order));
            let create = events[0].metadata.as_ref().expect("TTL create requires AVAD metadata");
            let delete = events[1].metadata.as_ref().expect("TTL delete requires AVAD metadata");
            assert_eq!(create.operation_type(), Some(ChangeFeedOperationType::Create));
            assert_eq!(delete.operation_type(), Some(ChangeFeedOperationType::Delete));
            let create_lsn = create.lsn().expect("TTL create LSN");
            let delete_lsn = delete.lsn().expect("TTL delete LSN");
            assert!(delete_lsn > create_lsn);
            assert_eq!(delete.previous_image_lsn(), Some(create_lsn));
            assert_eq!(delete.time_to_live_expired(), Some(true));
            assert_ne!(create.time_to_live_expired(), Some(true));
            assert_eq!(delete.id(), Some(order.id.as_str()));
            assert!(events.iter().all(|event| event.previous.is_none()));
            assert!(events[1].current.as_ref().is_none_or(|current| {
                (current.id.is_empty() || current.id == order.id)
                    && current.revision.is_none()
                    && current.description.is_none()
            }));
            for event in &events {
                let metadata = event.metadata.as_ref().unwrap();
                let timestamp = metadata.conflict_resolution_timestamp().expect("TTL AVAD service timestamp");
                assert!(timestamp >= started.saturating_sub(Duration::from_secs(2)));
                assert!(timestamp <= std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap() + Duration::from_secs(2));
                eprintln!("AVAD TTL event: cosmos_lease_store={cosmos}, current={:?}, previous={:?}, operation={:?}, lsn={:?}, crts={timestamp:?}, previous_image_lsn={:?}, ttl_expired={:?}, id={:?}, partition_key={:?}",
                    event.current, event.previous, metadata.operation_type(), metadata.lsn(),
                    metadata.previous_image_lsn(), metadata.time_to_live_expired(), metadata.id(), metadata.partition_key());
            }
            until(|| async {
                let lease = fixture.store.read(&fixture.namespace, &events[1].lease).await?
                    .expect("persisted TTL lease");
                Ok(body(&lease)["continuation_token"].is_string()
                    && body(&lease)["processed_at"].as_str().is_some_and(|value| {
                        azure_core::time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
                            .is_ok_and(|timestamp| timestamp >= events[1].completed_at)
                    }))
            }).await?;
            eprintln!("AVAD service TTL and durable progress passed: cosmos_lease_store={cosmos}, events=2");
            let expected = expected_partition_metadata(&fixture.source, &order)?;
            if delete.partition_key() != Some(&expected) {
                return Err(test_error(&format!(
                    "Spec 04 TTL partition-key metadata contract failed: cosmos_lease_store={cosmos}, expected={expected}, actual={:?}",
                    delete.partition_key()
                )));
            }
            Ok(())
        }.await;
        let stopped = processor.stop().await;
        stopped?;
        fixture.cleanup().await?;
        if let Err(error) = result {
            eprintln!("AVAD TTL acceptance failed: {error}");
            failure = Some(match failure {
                None => error,
                Some(primary) => azure_data_cosmos_driver::CosmosErrorBuilder::from_error(primary)
                    .with_context(format!(
                        "second lease-provider TTL acceptance also failed: {error}"
                    ))
                    .build(),
            });
        }
    }
    failure.map_or(Ok(()), Err)
}

#[tokio::test]
async fn crashed_worker_lease_is_taken_over_by_replacement_processor_after_expiry() -> Result<()> {
    for cosmos in [false, true] {
        let fixture = Fixture::new(cosmos, Vec::new()).await?;
        let first = fixture.processor(ChangeFeedMode::LatestVersion)?;
        first.start().await?;
        fixture.ready().await?;

        // Ingest and checkpoint baseline items across partitions under the first worker.
        let baseline: Vec<_> = (0..6)
            .map(|index| fixture.order(&format!("pre-crash-{index}"), index))
            .collect();
        for item in &baseline {
            fixture
                .source
                .create_item(&item.id, &item.id, item, None)
                .await?;
        }
        fixture.written_and_persisted(&baseline).await?;
        first.stop().await?;

        // Simulate a hard crash by marking all leases owned by "crashed-worker":
        // lease 0 is already expired (>90s old); lease 1 expires ~400ms after replacement starts.
        let leases: Vec<_> = entries(fixture.store.as_ref(), &fixture.namespace)
            .await?
            .into_iter()
            .filter(|entry| !entry.id.starts_with('.'))
            .collect();
        assert!(
            leases.len() >= 2,
            "fixture should have at least two partitions"
        );
        let now = azure_core::time::OffsetDateTime::now_utc();
        for (index, lease) in leases.iter().enumerate() {
            let mut value = body(lease);
            value["owner"] = json!("crashed-worker");
            let hb = if index == 0 {
                now - time::Duration::seconds(95)
            } else {
                now - time::Duration::milliseconds(89_600)
            };
            value["last_heartbeat_at"] = json!(hb
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap());
            assert!(matches!(
                fixture
                    .store
                    .replace(
                        &fixture.namespace,
                        &lease.id,
                        &lease.version,
                        serde_json::to_vec(&value)?,
                    )
                    .await?,
                LeaseStoreMutation::Applied(_)
            ));
        }
        fixture.app.delivered.lock().unwrap().clear();

        // Start a replacement processor with a different worker name; it must take over
        // lease 0 immediately and lease 1 automatically once its expiry elapses.
        let replacement = fixture.processor_with_worker(
            ChangeFeedMode::LatestVersion,
            "replacement-worker",
            Duration::from_millis(10),
            ChangeFeedCheckpointPolicy::Eager,
        )?;
        replacement.start().await?;
        until(|| async {
            let current = entries(fixture.store.as_ref(), &fixture.namespace).await?;
            let owned = current
                .iter()
                .filter(|entry| !entry.id.starts_with('.'))
                .all(|entry| body(entry)["owner"] == "replacement-worker");
            Ok(owned)
        })
        .await?;

        // New items across all partitions are delivered without replaying baseline items.
        let after: Vec<_> = (0..6)
            .map(|index| fixture.order(&format!("post-crash-{index}"), 100 + index))
            .collect();
        for item in &after {
            fixture
                .source
                .create_item(&item.id, &item.id, item, None)
                .await?;
        }
        fixture.written_and_persisted(&after).await?;
        let delivered_ids: Vec<String> = fixture
            .app
            .delivered
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| event.current.as_ref().map(|order| order.id.clone()))
            .collect();
        for item in &baseline {
            assert!(
                !delivered_ids.contains(&item.id),
                "pre-crash checkpointed item {} must not replay after takeover",
                item.id
            );
        }

        replacement.stop().await?;
        fixture.cleanup().await?;
    }
    Ok(())
}
