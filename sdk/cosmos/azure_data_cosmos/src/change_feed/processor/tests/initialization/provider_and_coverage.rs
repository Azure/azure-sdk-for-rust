// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md

use super::super::{
    assert_leases, body, cleanup, context, drive_until, driver, entries, options, ranges, Backend,
    ConsistencyLevel, CosmosError, LeaseStoreErrorClassification, Method, NonZeroU32, NonZeroUsize,
    OperationOptions, PartitionKeyRange, Result, Setup, StatusCode, WriteMode,
};
use crate::options::{ExcludedRegions, ReadConsistencyStrategy, Region};
use async_trait::async_trait;
use futures::{channel::oneshot, FutureExt};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

pub(super) struct ObservedStore {
    inner: Arc<dyn driver::ChangeFeedLeaseStore>,
    held_ids: Vec<String>,
    wait: futures::future::Shared<oneshot::Receiver<()>>,
    pub(super) entered: AtomicUsize,
    pub(super) confirmed_lease_creates: AtomicUsize,
    creates: AtomicUsize,
    duplicate_listing: bool,
}

impl ObservedStore {
    pub(super) fn new(
        inner: Arc<dyn driver::ChangeFeedLeaseStore>,
        ids: &[&str],
    ) -> (Self, oneshot::Sender<()>) {
        let (sender, receiver) = oneshot::channel();
        (
            Self {
                inner,
                held_ids: ids.iter().map(|id| (*id).into()).collect(),
                wait: receiver.shared(),
                entered: AtomicUsize::new(0),
                confirmed_lease_creates: AtomicUsize::new(0),
                creates: AtomicUsize::new(0),
                duplicate_listing: false,
            },
            sender,
        )
    }
}

#[async_trait]
impl driver::ChangeFeedLeaseStore for ObservedStore {
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification {
        self.inner.classify_error(error)
    }
    async fn read(&self, ns: &str, id: &str) -> Result<Option<driver::LeaseStoreEntry>> {
        self.inner.read(ns, id).await
    }
    async fn list(
        &self,
        ns: &str,
        token: Option<&str>,
        limit: NonZeroU32,
    ) -> Result<driver::LeaseStorePage> {
        let mut page = self.inner.list(ns, token, limit).await?;
        if self.duplicate_listing {
            if let Some(entry) = page.entries.iter().find(|entry| !entry.id.starts_with('.')) {
                assert!(page.entries.len() < limit.get() as usize);
                page.entries.push(entry.clone());
            }
        }
        Ok(page)
    }
    async fn create(
        &self,
        ns: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<driver::LeaseStoreMutation<String>> {
        if !id.starts_with('.') {
            self.creates.fetch_add(1, Ordering::SeqCst);
        }
        if self.held_ids.iter().any(|value| value == id) {
            self.entered.fetch_add(1, Ordering::SeqCst);
            self.wait
                .clone()
                .await
                .expect("test create barrier remains alive");
        }
        let result = self.inner.create(ns, id, payload).await?;
        if !id.starts_with('.') && matches!(&result, driver::LeaseStoreMutation::Applied(_)) {
            self.confirmed_lease_creates.fetch_add(1, Ordering::SeqCst);
        }
        Ok(result)
    }
    async fn replace(
        &self,
        ns: &str,
        id: &str,
        version: &str,
        payload: Vec<u8>,
    ) -> Result<driver::LeaseStoreMutation<String>> {
        self.inner.replace(ns, id, version, payload).await
    }
    async fn delete(
        &self,
        ns: &str,
        id: &str,
        version: &str,
    ) -> Result<driver::LeaseStoreMutation<()>> {
        self.inner.delete(ns, id, version).await
    }
}

fn payload(ns: &str, min: &str, max: &str) -> Value {
    json!({
        "id":format!("{min}-{max}"), "record_type":"lease", "workload_identity":ns,
        "feed_mode":"LatestVersion",
        "feed_range":{"Range":{"min":min,"max":max,"isMinInclusive":true,"isMaxInclusive":false}},
        "owner":null,"continuation_token":null,"last_heartbeat_at":null,"processed_at":null,
    })
}

async fn seed(store: &dyn driver::ChangeFeedLeaseStore, ns: &str, value: &Value) -> Result<()> {
    let id = value["id"].as_str().unwrap();
    assert!(matches!(
        store.create(ns, id, serde_json::to_vec(value)?).await?,
        driver::LeaseStoreMutation::Applied(_)
    ));
    Ok(())
}

fn parent_topology(ancestry: bool) -> Vec<PartitionKeyRange> {
    let mut topology = ranges(true);
    topology.retain(|range| matches!(range.id.as_str(), "4" | "5"));
    topology.push(PartitionKeyRange::new(
        "other".into(),
        "40".try_into().unwrap(),
        "FF".try_into().unwrap(),
    ));
    if !ancestry {
        for range in &mut topology {
            range.parents = None;
        }
    }
    topology.reverse();
    topology
}

#[tokio::test]
async fn parent_detection_without_crash_uses_boundaries_and_never_creates_children() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        for ancestry in [false, true] {
            let inner = setup.provider().await?;
            let ctx = context();
            ctx.set_ranges(parent_topology(ancestry));
            let mut parent = payload(ctx.namespace(), "", "40");
            parent["feed_range"]["Range"]["max"] = json!("40");
            seed(inner.as_ref(), ctx.namespace(), &parent).await?;
            seed(
                inner.as_ref(),
                ctx.namespace(),
                &payload(ctx.namespace(), "40", "FF"),
            )
            .await?;
            let before = entries(inner.as_ref(), ctx.namespace()).await?;
            let (mut observed, _release) = ObservedStore::new(inner.clone(), &[]);
            observed.duplicate_listing = true;
            ctx.run(&observed, &options("worker"), NonZeroUsize::new(4).unwrap())
                .await?;
            assert_eq!(observed.creates.load(Ordering::SeqCst), 0);
            let after = entries(inner.as_ref(), ctx.namespace()).await?;
            assert_eq!(
                after
                    .iter()
                    .filter(|e| !e.id.starts_with('.'))
                    .cloned()
                    .collect::<Vec<_>>(),
                before
            );
            assert!(after.iter().any(|e| e.id == ".info"));
            cleanup(inner.as_ref(), ctx.namespace()).await?;
        }
        setup.assert_no_feed_polls();
    }
    Ok(())
}

#[tokio::test]
async fn overlapping_parent_child_documents_and_partial_coverage_fail_without_mutation(
) -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        for bounds in [
            vec![("", "40"), ("", "20")],
            vec![("", "40"), ("", "20"), ("20", "40")],
            vec![("", "30")],
        ] {
            let inner = setup.provider().await?;
            let ctx = context();
            ctx.set_ranges(parent_topology(false));
            for (min, max) in &bounds {
                seed(
                    inner.as_ref(),
                    ctx.namespace(),
                    &payload(ctx.namespace(), min, max),
                )
                .await?;
            }
            seed(
                inner.as_ref(),
                ctx.namespace(),
                &payload(ctx.namespace(), "40", "FF"),
            )
            .await?;
            let before = entries(inner.as_ref(), ctx.namespace()).await?;
            let (observed, _release) = ObservedStore::new(inner.clone(), &[]);
            let error = ctx
                .run(&observed, &options("worker"), NonZeroUsize::new(4).unwrap())
                .await
                .unwrap_err();
            if bounds.len() > 1 {
                assert!(error.to_string().contains("-40"));
                assert!(error.to_string().contains("-20"));
            } else {
                assert!(error.to_string().contains("partial overlap"));
            }
            assert_eq!(observed.creates.load(Ordering::SeqCst), 0);
            assert_eq!(entries(inner.as_ref(), ctx.namespace()).await?, before);
            cleanup(inner.as_ref(), ctx.namespace()).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn independent_lease_creates_reach_provider_before_either_completes() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let inner = setup.provider().await?;
        let ctx = context();
        let (observed, release) = ObservedStore::new(inner.clone(), &["80-C0", "C0-FF"]);
        let opts = options("worker");
        let mut attempt = Box::pin(ctx.run(&observed, &opts, NonZeroUsize::new(4).unwrap()));
        drive_until(attempt.as_mut(), || {
            observed.entered.load(Ordering::SeqCst) == 2
        })
        .await?;
        assert!(inner.read(ctx.namespace(), ".info").await?.is_none());
        let lock = inner.read(ctx.namespace(), ".lock").await?.unwrap();
        assert_eq!(body(&lock)["record_type"], "initialization_claim");
        assert_eq!(body(&lock)["expires_at"], "1970-01-01T00:10:00Z");
        release.send(()).unwrap();
        attempt.await?;
        assert_leases(
            &entries(inner.as_ref(), ctx.namespace()).await?,
            ctx.namespace(),
        );
        cleanup(inner.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn format_and_required_field_validation_rejects_legacy_unknown_missing_documents(
) -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        for id in [".info", ".lock", "-FF"] {
            for format in [Some(json!(1)), Some(json!("unknown")), None] {
                let inner = setup.provider().await?;
                let ctx = context();
                let mut value = if !id.starts_with('.') {
                    payload(ctx.namespace(), "", "FF")
                } else {
                    json!({"id":id,"record_type":if id==".info" {"info"} else {"initialization_claim"},"workload_identity":ctx.namespace(),"feed_mode":"LatestVersion"})
                };
                if id == ".lock" {
                    value["worker_name"] = json!("other");
                    value["expires_at"] = json!("1970-01-01T00:10:00Z");
                }
                match format {
                    Some(format) => value["record_type"] = format,
                    None => {
                        value.as_object_mut().unwrap().remove("record_type");
                    }
                }
                seed(inner.as_ref(), ctx.namespace(), &value).await?;
                let before = entries(inner.as_ref(), ctx.namespace()).await?;
                let error = ctx
                    .run(
                        inner.as_ref(),
                        &options("worker"),
                        NonZeroUsize::new(2).unwrap(),
                    )
                    .await
                    .unwrap_err();
                assert!(
                    error.to_string().contains("record_type")
                        || error.to_string().contains("unknown variant"),
                    "{error}"
                );
                assert_eq!(entries(inner.as_ref(), ctx.namespace()).await?, before);
                cleanup(inner.as_ref(), ctx.namespace()).await?;
            }
        }
        for field in [
            "owner",
            "last_heartbeat_at",
            "processed_at",
            "continuation_token",
        ] {
            let inner = setup.provider().await?;
            let ctx = context();
            let mut value = payload(ctx.namespace(), "", "FF");
            value.as_object_mut().unwrap().remove(field);
            seed(inner.as_ref(), ctx.namespace(), &value).await?;
            let error = ctx
                .run(
                    inner.as_ref(),
                    &options("worker"),
                    NonZeroUsize::new(2).unwrap(),
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains(field), "{error}");
            assert!(inner.read(ctx.namespace(), ".info").await?.is_none());
            cleanup(inner.as_ref(), ctx.namespace()).await?;
        }
        for both_fields in [false, true] {
            let inner = setup.provider().await?;
            let ctx = context();
            let mut value = payload(ctx.namespace(), "", "FF");
            value["heartbeat_at"] = Value::Null;
            if !both_fields {
                value.as_object_mut().unwrap().remove("last_heartbeat_at");
            }
            seed(inner.as_ref(), ctx.namespace(), &value).await?;
            assert!(ctx
                .run(
                    inner.as_ref(),
                    &options("worker"),
                    NonZeroUsize::new(2).unwrap()
                )
                .await
                .is_err());
            assert!(inner.read(ctx.namespace(), ".info").await?.is_none());
            cleanup(inner.as_ref(), ctx.namespace()).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn saved_owner_heartbeat_processing_and_continuation_remain_unchanged() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let inner = setup.provider().await?;
        let ctx = context();
        ctx.set_ranges(parent_topology(false));
        let mut parent = payload(ctx.namespace(), "", "40");
        parent["owner"] = json!("retained-worker");
        parent["last_heartbeat_at"] = json!("2026-11-20T18:40:00Z");
        parent["processed_at"] = json!("2026-11-20T18:39:00Z");
        parent["continuation_token"] = json!("opaque-saved-progress");
        seed(inner.as_ref(), ctx.namespace(), &parent).await?;
        seed(
            inner.as_ref(),
            ctx.namespace(),
            &payload(ctx.namespace(), "40", "FF"),
        )
        .await?;
        let before = entries(inner.as_ref(), ctx.namespace()).await?;
        ctx.run(
            inner.as_ref(),
            &options("new-worker"),
            NonZeroUsize::new(4).unwrap(),
        )
        .await?;
        let after = entries(inner.as_ref(), ctx.namespace()).await?;
        assert_eq!(
            after
                .iter()
                .filter(|e| !e.id.starts_with('.'))
                .cloned()
                .collect::<Vec<_>>(),
            before
        );
        cleanup(inner.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn cosmos_uses_supplied_client_settings_without_consistency_or_write_mode_prerequisites(
) -> Result<()> {
    for (consistency, mode, strategy, exclude_west) in [
        (
            ConsistencyLevel::Session,
            WriteMode::Multi,
            ReadConsistencyStrategy::Default,
            false,
        ),
        (
            ConsistencyLevel::Session,
            WriteMode::Single,
            ReadConsistencyStrategy::Default,
            false,
        ),
        (
            ConsistencyLevel::Strong,
            WriteMode::Single,
            ReadConsistencyStrategy::Eventual,
            false,
        ),
        (
            ConsistencyLevel::Eventual,
            WriteMode::Single,
            ReadConsistencyStrategy::LatestCommitted,
            false,
        ),
        (
            ConsistencyLevel::Session,
            WriteMode::Multi,
            ReadConsistencyStrategy::Session,
            true,
        ),
    ] {
        let mut operation = OperationOptions::default();
        operation.read_consistency_strategy = Some(strategy);
        if exclude_west {
            operation.excluded_regions = Some(ExcludedRegions::new().with_region(Region::WEST_US));
        }
        let setup = Setup::configured(
            true,
            consistency,
            mode,
            operation,
            #[cfg(feature = "fault_injection")]
            Vec::new(),
        )
        .await?;
        let Backend::Cosmos(client) = &setup.backend else {
            unreachable!()
        };
        // Compare with an ordinary storage request on the exact supplied client,
        // not an independently chosen lease consistency policy.
        assert_eq!(
            client
                .read_item("baseline", "baseline", None)
                .await
                .unwrap_err()
                .status()
                .status_code(),
            StatusCode::NotFound
        );
        let baseline = setup
            .observer
            .item_requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .clone();
        setup.observer.item_requests.lock().unwrap().clear();
        let provider = setup.provider().await?;
        super::provider_races(provider.as_ref(), "client-settings").await?;
        let requests = setup.observer.item_requests.lock().unwrap().clone();
        assert!(!requests.is_empty());
        let read_host = if exclude_west {
            "emulator-account.documents.azure.com"
        } else {
            "emulator-account-westus.documents.azure.com"
        };
        let write_host = if !exclude_west && mode == WriteMode::Multi {
            read_host
        } else {
            "emulator-account.documents.azure.com"
        };
        for request in &requests {
            let is_read = request.method == Method::Get || request.query;
            assert_eq!(
                request.host,
                if is_read { read_host } else { write_host },
                "{request:?}"
            );
            if is_read {
                assert_eq!(request.read_strategy, baseline.read_strategy, "{request:?}");
                assert_eq!(request.consistency, baseline.consistency, "{request:?}");
            }
            if matches!(request.method, Method::Put | Method::Delete) {
                assert!(
                    request.if_match.is_some(),
                    "conditional write lost its version: {request:?}"
                );
            }
        }
        assert!(
            requests.iter().any(|request| request.query),
            "listing must use supplied settings too"
        );
        setup.assert_no_feed_polls();
        eprintln!("client-policy conformance: consistency={consistency:?}, mode={mode:?}, strategy={strategy:?}, exclude_west={exclude_west}, requests={}", requests.len());
    }
    Ok(())
}
