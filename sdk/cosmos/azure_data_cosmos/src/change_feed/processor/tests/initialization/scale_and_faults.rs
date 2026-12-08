// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md

use super::super::{
    assert_leases, cleanup, driver, entries, options, ranges, BootstrapTestContext, NonZeroU32,
    NonZeroUsize, PartitionKeyRange, Result, Setup,
};
use crate::{
    fault_injection::{
        FaultInjectionConditionBuilder, FaultInjectionErrorType, FaultInjectionResultBuilder,
        FaultInjectionRule, FaultInjectionRuleBuilder, FaultOperationType,
    },
    CosmosError,
};
use async_trait::async_trait;
use futures::{channel::oneshot, FutureExt};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

struct MeasuredStore {
    store: Arc<dyn driver::ChangeFeedLeaseStore>,
    rule: Option<Arc<FaultInjectionRule>>,
    creates: AtomicUsize,
    active: AtomicUsize,
    peak: AtomicUsize,
    created: AtomicUsize,
    creation_window: Mutex<Option<(Instant, Instant)>>,
    authority_reads: AtomicUsize,
    read_gate: Option<(usize, futures::future::Shared<oneshot::Receiver<()>>)>,
}

impl MeasuredStore {
    fn new(
        store: Arc<dyn driver::ChangeFeedLeaseStore>,
        rule: Option<Arc<FaultInjectionRule>>,
    ) -> Self {
        Self {
            store,
            rule,
            creates: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            created: AtomicUsize::new(0),
            creation_window: Mutex::new(None),
            authority_reads: AtomicUsize::new(0),
            read_gate: None,
        }
    }

    fn record_create(&self) {
        let total = self.created.fetch_add(1, Ordering::SeqCst) + 1;
        let now = Instant::now();
        let mut window = self.creation_window.lock().unwrap();
        match window.as_mut() {
            Some((_, last)) => *last = now,
            None => *window = Some((now, now)),
        }
        if total.is_multiple_of(10_000) {
            eprintln!(
                "CFP scale progress: confirmed={total}, elapsed_create_window_s={:.3}",
                window.unwrap().0.elapsed().as_secs_f64()
            );
        }
    }
}

struct ActiveCreate<'a>(&'a AtomicUsize);
impl Drop for ActiveCreate<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl driver::ChangeFeedLeaseStore for MeasuredStore {
    fn classify_error(&self, error: &CosmosError) -> driver::LeaseStoreErrorClassification {
        self.store.classify_error(error)
    }

    async fn read(&self, ns: &str, id: &str) -> Result<Option<driver::LeaseStoreEntry>> {
        let call = if id == ".lock" {
            self.authority_reads.fetch_add(1, Ordering::SeqCst) + 1
        } else {
            0
        };
        if let Some((from, gate)) = &self.read_gate {
            if call >= *from {
                gate.clone()
                    .await
                    .expect("authority read barrier sender remains alive");
            }
        }
        self.store.read(ns, id).await
    }
    async fn list(
        &self,
        ns: &str,
        continuation: Option<&str>,
        limit: NonZeroU32,
    ) -> Result<driver::LeaseStorePage> {
        self.store.list(ns, continuation, limit).await
    }
    async fn create(
        &self,
        ns: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<driver::LeaseStoreMutation<String>> {
        if id.starts_with('.') {
            return self.store.create(ns, id, payload).await;
        }
        if let Some(rule) = &self.rule {
            rule.enable();
        }
        self.creates.fetch_add(1, Ordering::SeqCst);
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        let _active = ActiveCreate(&self.active);
        self.peak.fetch_max(active, Ordering::SeqCst);
        let result = self.store.create(ns, id, payload).await;
        if matches!(result, Ok(driver::LeaseStoreMutation::Applied(_))) {
            self.record_create();
        }
        result
    }
    async fn replace(
        &self,
        ns: &str,
        id: &str,
        version: &str,
        payload: Vec<u8>,
    ) -> Result<driver::LeaseStoreMutation<String>> {
        self.store.replace(ns, id, version, payload).await
    }
    async fn delete(
        &self,
        ns: &str,
        id: &str,
        version: &str,
    ) -> Result<driver::LeaseStoreMutation<()>> {
        self.store.delete(ns, id, version).await
    }
}

#[tokio::test]
async fn authority_checks_share_create_slots_without_serial_admission_io() -> Result<()> {
    let setup = Setup::new(false).await?;
    let store = setup.provider().await?;
    let ctx = real_context(ranges(false));
    let (release, wait) = oneshot::channel();
    let mut measured = MeasuredStore::new(store.clone(), None);
    // The first lock read checks for an existing claim; the second validates
    // acquired authority before discovery. Gate each per-create check afterward.
    measured.read_gate = Some((3, wait.shared()));
    let opts = options("concurrency");
    let mut attempt = Box::pin(ctx.run(&measured, &opts, NonZeroUsize::new(2).unwrap()));
    super::drive_until(attempt.as_mut(), || {
        measured.authority_reads.load(Ordering::SeqCst) >= 4
    })
    .await?;
    assert_eq!(measured.created.load(Ordering::SeqCst), 0);
    release.send(()).unwrap();
    attempt.await?;
    assert_leases(
        &entries(store.as_ref(), ctx.namespace()).await?,
        ctx.namespace(),
    );
    cleanup(store.as_ref(), ctx.namespace()).await?;
    Ok(())
}

fn real_context(topology: Vec<PartitionKeyRange>) -> BootstrapTestContext {
    BootstrapTestContext::with_real_time(
        &format!("cfp-followup-{}", uuid::Uuid::new_v4().simple()),
        "example.documents.azure.com",
        "database-rid",
        "container-rid",
        topology,
    )
}

fn fault_rule(kind: FaultInjectionErrorType, hits: Option<u32>) -> Arc<FaultInjectionRule> {
    let result = FaultInjectionResultBuilder::new().with_error(kind).build();
    let mut builder =
        FaultInjectionRuleBuilder::new(format!("cfp-create-{kind:?}-{hits:?}"), result)
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(FaultOperationType::CreateItem)
                    .with_container_id("/colls/leases/")
                    .build(),
            );
    if let Some(hits) = hits {
        builder = builder.with_hit_limit(hits);
    }
    let rule = Arc::new(builder.build());
    rule.disable();
    rule
}

async fn run_fault_case(kind: FaultInjectionErrorType, hits: Option<u32>) -> Result<()> {
    let rule = fault_rule(kind, hits);
    let setup = Setup::with_faults(true, vec![rule.clone()]).await?;
    let store = setup.provider().await?;
    let measured = MeasuredStore::new(store.clone(), Some(rule.clone()));
    let ctx = real_context(ranges(false));
    let mut opts = options("fault-A");
    opts.bootstrap_timeout = if hits.is_some() {
        Duration::from_secs(30)
    } else {
        Duration::from_secs(3)
    };
    let limit = NonZeroUsize::new(2).unwrap();
    let started = Instant::now();
    let result = ctx.run(&measured, &opts, limit).await;
    rule.disable();
    assert_eq!(result.is_ok(), hits.is_some(), "finite faults must recover within the attempt; persistent faults must surface an error: {kind:?}");
    assert!(
        rule.hit_count() > 0,
        "configured transport fault must actually fire: {kind:?}"
    );
    assert!(measured.peak.load(Ordering::SeqCst) <= limit.get());
    assert_eq!(measured.active.load(Ordering::SeqCst), 0);
    if hits.is_none() {
        assert!(
            result.is_err(),
            "persistent faults must not report initialization success"
        );
        assert!(store.read(ctx.namespace(), ".info").await?.is_none());
    }
    if let Err(error) = &result {
        eprintln!(
            "CFP fault surfaced: kind={kind:?}, persistent={}, status={:?}",
            hits.is_none(),
            error.status()
        );
        assert!(store.read(ctx.namespace(), ".info").await?.is_none());
        assert!(store.read(ctx.namespace(), ".lock").await?.is_none());
        let retained = entries(store.as_ref(), ctx.namespace()).await?;
        // A fresh provider must reconcile durable writes, including ambiguous commits.
        let fresh = setup.provider().await?;
        ctx.run(fresh.as_ref(), &options("fault-B"), limit).await?;
        let recovered = entries(fresh.as_ref(), ctx.namespace()).await?;
        for lease in retained.iter().filter(|entry| !entry.id.starts_with('.')) {
            assert_eq!(
                recovered.iter().find(|entry| entry.id == lease.id),
                Some(lease)
            );
        }
    }
    if let Some(hits) = hits {
        assert_eq!(rule.hit_count(), hits);
    }
    assert_leases(
        &entries(store.as_ref(), ctx.namespace()).await?,
        ctx.namespace(),
    );
    setup.assert_no_feed_polls();
    eprintln!("CFP fault result: kind={kind:?}, requested_hits={hits:?}, applied_hits={}, first_attempt_ok={}, creates={}, peak={}, elapsed_s={:.3}",
        rule.hit_count(), result.is_ok(), measured.creates.load(Ordering::SeqCst),
        measured.peak.load(Ordering::SeqCst), started.elapsed().as_secs_f64());
    cleanup(store.as_ref(), ctx.namespace()).await?;
    Ok(())
}

#[tokio::test]
async fn transport_fault_matrix_preserves_initialization_and_recovery() -> Result<()> {
    for kind in [
        FaultInjectionErrorType::TooManyRequests,
        FaultInjectionErrorType::ConnectionError,
        FaultInjectionErrorType::ServiceUnavailable,
    ] {
        run_fault_case(kind, Some(2)).await?;
        run_fault_case(kind, None).await?;
    }
    run_fault_case(
        FaultInjectionErrorType::ResponseTimeoutAfterService,
        Some(1),
    )
    .await?;
    Ok(())
}
