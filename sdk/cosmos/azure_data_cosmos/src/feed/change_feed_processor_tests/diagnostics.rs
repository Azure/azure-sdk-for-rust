// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

// cspell:ignore misassociated

use super::{
    body, entries,
    processing::{handle, source_fault, until, CheckpointStore, Fixture},
    test_error, Arc, ChangeFeedMode, Mutex, Result,
};
use crate::diagnostics::{
    ChangeFeedProcessorDiagnostics, ChangeFeedProcessorPhase as P, DiagnosticsContext,
    DiagnosticsHandler,
};
use azure_core::http::Context;
use futures::channel::oneshot;
use std::{
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

#[derive(Clone)]
pub(super) struct ObservedBatch {
    pub(super) reader: ChangeFeedProcessorDiagnostics,
    pub(super) snapshot: crate::diagnostics::ChangeFeedProcessorDiagnosticsSnapshot,
    pub(super) request: Arc<DiagnosticsContext>,
    pub(super) json: String,
    pub(super) lease: String,
}

#[derive(Default)]
struct Handler {
    associated: Mutex<Vec<ChangeFeedProcessorDiagnostics>>,
    unrelated: AtomicU32,
    point_reads: AtomicU32,
    misassociated_point_reads: AtomicU32,
}
impl DiagnosticsHandler for Handler {
    fn handle(&self, diagnostics: &DiagnosticsContext, context: &Context<'_>) {
        if context
            .value::<crate::diagnostics::CosmosOperationContext>()
            .and_then(|op| op.operation_name())
            == Some("read_item")
        {
            self.point_reads.fetch_add(1, Ordering::SeqCst);
            if diagnostics.change_feed_processor_diagnostics().is_some() {
                self.misassociated_point_reads
                    .fetch_add(1, Ordering::SeqCst);
            }
        }
        if let Some(reader) = diagnostics.change_feed_processor_diagnostics() {
            reader.snapshot().unwrap();
            self.associated.lock().unwrap().push(reader);
        } else {
            self.unrelated.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[tokio::test]
async fn run_diagnostics_real_batches_keep_old_views_and_request_facts_without_an_observer(
) -> Result<()> {
    for cosmos in [false, true] {
        for mode in [
            ChangeFeedMode::LatestVersion,
            ChangeFeedMode::AllVersionsAndDeletes,
        ] {
            let fixture = Fixture::new(cosmos, Vec::new()).await?;
            fixture
                .app
                .inspect_diagnostics
                .store(true, Ordering::SeqCst);
            let processor = fixture.processor(mode)?;
            assert!(processor.diagnostics().is_none());
            processor.start().await?;
            fixture.ready().await?;
            let first = fixture.order("first", 1);
            let (send, wait) = oneshot::channel();
            *fixture.app.pause.lock().unwrap() = Some(wait);
            fixture.app.errors.store(1, Ordering::SeqCst);
            fixture
                .source
                .create_item(&first.id, &first.id, &first, None)
                .await?;
            until(|| async { Ok(!fixture.app.diagnostics.lock().unwrap().is_empty()) }).await?;
            let ObservedBatch {
                reader,
                snapshot: before,
                request,
                json,
                ..
            } = fixture.app.diagnostics.lock().unwrap()[0].clone();
            assert_eq!(before.workload_name(), fixture.run);
            assert_eq!(before.worker_name(), "worker");
            assert!(
                before.failures().is_empty(),
                "current pending callback is not a failure"
            );
            assert!(
                tokio::time::timeout(Duration::from_secs(1), async { reader.snapshot() })
                    .await
                    .unwrap()?
                    .failures()
                    .is_empty()
            );
            send.send(()).unwrap();
            until(|| async {
                Ok(reader
                    .snapshot()?
                    .failures()
                    .iter()
                    .any(|f| f.phase() == P::ApplicationCallback))
            })
            .await?;
            fixture.written_and_persisted(&[first]).await?;
            let failure = reader
                .snapshot()?
                .failures()
                .iter()
                .find(|f| f.phase() == P::ApplicationCallback)
                .unwrap()
                .clone();
            assert!(failure.message().contains("not acknowledged"));
            assert!(!failure.message().contains("injected application"));
            assert!(before.failures().is_empty());
            let peer = entries(fixture.store.as_ref(), &fixture.namespace)
                .await?
                .into_iter()
                .find(|entry| {
                    entry.id.starts_with("lease.")
                        && Some(entry.id.as_str()) != failure.lease_token()
                })
                .unwrap();
            let peer_item = super::deferred::in_lease(&fixture, &body(&peer), "peer");
            fixture
                .source
                .create_item(&peer_item.id, &peer_item.id, &peer_item, None)
                .await?;
            until(|| async {
                Ok(fixture.app.diagnostics.lock().unwrap().iter().any(|entry| {
                    entry.lease == peer.id
                        && entry.snapshot.failures().iter().any(|f| {
                            f.phase() == P::ApplicationCallback
                                && f.lease_token() == failure.lease_token()
                        })
                }))
            })
            .await?;
            fixture.written_and_persisted(&[peer_item]).await?;
            assert_eq!(
                request.to_json_string(Some(
                    azure_data_cosmos_driver::options::DiagnosticsVerbosity::Detailed
                )),
                json
            );
            let image = reader.snapshot()?;
            assert_eq!(image, reader.snapshot()?);
            processor.stop().await?;
            assert_eq!(processor.diagnostics().unwrap().snapshot()?, image);
            processor.start().await?;
            let new = processor.diagnostics().unwrap();
            assert!(new.snapshot()?.failures().is_empty());
            assert_eq!(
                reader.snapshot()?,
                image,
                "restart must not redirect an old reader"
            );
            processor.stop().await?;
            drop(processor);
            assert_eq!(reader.snapshot()?, image);
            fixture.cleanup().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn run_diagnostics_decoding_failures_are_visible_without_synthetic_callbacks() -> Result<()> {
    for cosmos in [false, true] {
        let fixture = Fixture::new(cosmos, Vec::new()).await?;
        let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
        processor.start().await?;
        fixture.ready().await?;
        let item = fixture.order("bad-type", 1);
        fixture.source.create_item(&item.id,&item.id,&serde_json::json!({"id":item.id,"revision":"not-a-number","private":"payload-secret"}),None).await?;
        let reader = processor.diagnostics().unwrap();
        until(|| async {
            Ok(reader
                .snapshot()?
                .failures()
                .iter()
                .any(|f| f.phase() == P::Deserialization))
        })
        .await?;
        assert_eq!(fixture.app.entered.load(Ordering::SeqCst), 0);
        let snapshot = reader.snapshot()?;
        assert!(snapshot
            .failures()
            .iter()
            .find(|f| f.phase() == P::Deserialization)
            .unwrap()
            .message()
            .contains("without acknowledgment"));
        assert!(snapshot
            .failures()
            .iter()
            .all(|f| !f.message().contains("payload-secret")));
        processor.stop().await?;
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn run_diagnostics_source_failure_and_checkpoint_uncertainty_remain_distinct() -> Result<()> {
    for cosmos in [false, true] {
        let rule = source_fault(6, 1);
        let capture = Arc::new(Mutex::new(None));
        let output = capture.clone();
        let fixture = Fixture::with_store(cosmos, vec![rule.clone()], move |inner| {
            let store = CheckpointStore::new(inner, true);
            *output.lock().unwrap() = Some(store.clone());
            store
        })
        .await?;
        let store = capture.lock().unwrap().take().unwrap();
        let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
        processor.start().await?;
        fixture.ready().await?;
        let reader = processor.diagnostics().unwrap();
        rule.enable();
        until(|| async {
            Ok(reader
                .snapshot()?
                .failures()
                .iter()
                .any(|f| f.phase() == P::SourceRead))
        })
        .await?;
        rule.disable();
        let source = reader
            .snapshot()?
            .failures()
            .iter()
            .find(|f| f.phase() == P::SourceRead)
            .unwrap()
            .clone();
        assert!(source.message().contains("no callback"));
        store.fault_count.store(1, Ordering::SeqCst);
        let order = fixture.order("uncertain", 1);
        fixture
            .source
            .create_item(&order.id, &order.id, &order, None)
            .await?;
        until(|| async {
            Ok(reader
                .snapshot()?
                .failures()
                .iter()
                .any(|f| f.phase() == P::Checkpoint))
        })
        .await?;
        let saved = reader.snapshot()?;
        let checkpoint = saved
            .failures()
            .iter()
            .find(|f| f.phase() == P::Checkpoint)
            .unwrap();
        assert!(checkpoint.message().contains("unknown"));
        assert!(checkpoint.message().contains("stopped processing"));
        assert!(checkpoint.message().contains("suppressed"));
        let id = checkpoint.lease_token().unwrap();
        let before = fixture.store.read(&fixture.namespace, id).await?.unwrap();
        assert!(
            body(&before)["processed_at"].is_string(),
            "write actually applied"
        );
        assert!(processor.stop().await.is_err());
        assert_eq!(
            fixture.store.read(&fixture.namespace, id).await?.unwrap(),
            before,
            "uncertain authority cannot release"
        );
        let final_state = reader.snapshot()?;
        assert_eq!(
            final_state
                .failures()
                .iter()
                .find(|f| f.phase() == P::SourceRead),
            Some(&source)
        );
        assert!(final_state
            .failures()
            .iter()
            .any(|f| f.phase() == P::Shutdown));
        fixture.cleanup().await?;
    }
    Ok(())
}

#[tokio::test]
async fn run_diagnostics_request_handlers_are_optional_non_destructive_and_shared_client_scoped(
) -> Result<()> {
    let handler = Arc::new(Handler::default());
    let fixture =
        Fixture::with_store_and_handler(false, Vec::new(), |store| store, Some(handler.clone()))
            .await?;
    let a = fixture.processor(ChangeFeedMode::LatestVersion)?;
    a.start().await?;
    fixture.ready().await?;
    until(|| async { Ok(!handler.associated.lock().unwrap().is_empty()) }).await?;
    let first = handler.associated.lock().unwrap()[0].clone();
    assert_eq!(first.snapshot()?.workload_name(), fixture.run);
    let unrelated = handler.unrelated.load(Ordering::SeqCst);
    *fixture.app.callback_request.lock().unwrap() = Some(fixture.source.clone());
    let order = fixture.order("ordinary-write", 1);
    fixture
        .source
        .create_item(&order.id, &order.id, &order, None)
        .await?;
    assert!(handler.unrelated.load(Ordering::SeqCst) > unrelated);
    fixture.written_and_persisted(&[order]).await?;
    assert_eq!(
        handler.point_reads.load(Ordering::SeqCst),
        1,
        "application I/O ran inside the processing callback"
    );
    assert_eq!(
        handler.misassociated_point_reads.load(Ordering::SeqCst),
        0,
        "application requests must not inherit the source poll's run association"
    );
    a.stop().await?;
    // Same source/client, distinct workload/run reader.
    let b = crate::feed::ChangeFeedProcessorBuilder::new(
        ChangeFeedMode::LatestVersion,
        fixture.source.clone(),
        crate::options::LeaseStoreOptions::DriverConfigured,
        "second-workload",
        "second-worker",
        handle,
    )
    .with_checkpoint_policy(crate::options::ChangeFeedCheckpointPolicy::Eager)
    .with_feed_poll_delay(Duration::from_millis(10))
    .build()?;
    b.start().await?;
    until(|| async {
        Ok(handler
            .associated
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.snapshot().unwrap().workload_name() == "second-workload"))
    })
    .await?;
    assert_eq!(first.snapshot()?.workload_name(), fixture.run);
    assert_eq!(
        b.diagnostics().unwrap().snapshot()?.worker_name(),
        "second-worker"
    );
    b.stop().await?;
    let all = entries(fixture.store.as_ref(), &fixture.namespace).await?;
    assert!(all
        .iter()
        .filter(|e| e.id.starts_with("lease."))
        .all(|e| body(e)["owner"].is_null()));
    fixture.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn run_diagnostics_failed_initialization_and_empty_polls_remain_independently_readable(
) -> Result<()> {
    let fixture = Fixture::new(false, Vec::new()).await?;
    let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
    processor.start().await?;
    fixture.ready().await?;
    assert_eq!(fixture.app.entered.load(Ordering::SeqCst), 0);
    assert!(processor
        .diagnostics()
        .unwrap()
        .snapshot()?
        .failures()
        .is_empty());
    processor.stop().await?;
    let marker = fixture
        .store
        .read(&fixture.namespace, ".info")
        .await?
        .unwrap();
    let mut invalid = body(&marker);
    invalid["feed_mode"] = serde_json::json!("invalid");
    fixture
        .store
        .replace(
            &fixture.namespace,
            ".info",
            &marker.version,
            serde_json::to_vec(&invalid)?,
        )
        .await?;
    assert!(processor.start().await.is_err());
    let reader = processor
        .diagnostics()
        .ok_or_else(|| test_error("failed startup lost its run reader"))?;
    let snapshot = reader.snapshot()?;
    let failure = snapshot
        .failures()
        .iter()
        .find(|f| f.phase() == P::Initialization)
        .unwrap();
    assert!(failure.lease_token().is_none());
    assert!(failure.message().contains("startup did not complete"));
    let _ = processor.stop().await;
    assert_eq!(fixture.app.entered.load(Ordering::SeqCst), 0);
    fixture.cleanup().await?;
    Ok(())
}

#[tokio::test]
async fn diagnostics_observer_panic_settles_run_and_permits_restart() -> Result<()> {
    struct PanicOnce(Mutex<Option<oneshot::Sender<()>>>);
    impl DiagnosticsHandler for PanicOnce {
        fn handle(&self, diagnostics: &DiagnosticsContext, _: &Context<'_>) {
            if diagnostics.change_feed_processor_diagnostics().is_some() {
                if let Some(signal) = self.0.lock().unwrap().take() {
                    let _ = signal.send(());
                    panic!("injected diagnostics observer panic");
                }
            }
        }
    }
    let (signal, observed) = oneshot::channel();
    let fixture = Fixture::with_store_and_handler(
        false,
        Vec::new(),
        |store| store,
        Some(Arc::new(PanicOnce(Mutex::new(Some(signal))))),
    )
    .await?;
    let processor = fixture.processor(ChangeFeedMode::LatestVersion)?;
    processor.start().await?;
    tokio::time::timeout(Duration::from_secs(10), observed)
        .await
        .expect("observer invoked")
        .expect("observer signal");
    let stopped = tokio::time::timeout(Duration::from_secs(10), processor.stop())
        .await
        .expect("stop settles after panic");
    assert!(stopped.is_err(), "panicking observer must surface on stop");
    assert!(!processor.is_started());
    let restarted = tokio::time::timeout(Duration::from_secs(10), processor.start())
        .await
        .expect("restart settles after panicked run");
    assert!(
        !restarted
            .as_ref()
            .is_err_and(|e| e.status().status_code() == azure_core::http::StatusCode::Conflict),
        "panicked run must settle to Stopped rather than returning 409: {restarted:?}"
    );
    if restarted.is_ok() {
        processor.stop().await?;
    }
    fixture.cleanup().await?;
    Ok(())
}
