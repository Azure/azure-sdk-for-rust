// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md

use super::super::{
    body, cleanup, driver, entries, options, ranges, test_error, InitializationTestContext,
    LeaseStoreErrorClassification, LeaseStoreRetryDisposition, LeaseStoreWriteOutcome, NonZeroU32,
    NonZeroUsize, Result, Setup,
};
use crate::{CosmosError, CosmosStatus};
use async_trait::async_trait;
use azure_core::http::StatusCode;
use std::{
    error::Error,
    fmt, io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Read,
    List,
    Create,
    Replace,
    Delete,
}

#[derive(Debug)]
struct Failure {
    classification: LeaseStoreErrorClassification,
    cause: io::Error,
}
impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.cause.fmt(formatter)
    }
}
impl Error for Failure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.cause)
    }
}

struct FaultStore {
    inner: Arc<dyn driver::ChangeFeedLeaseStore>,
    operation: Operation,
    id: String,
    remaining: AtomicUsize,
    calls: AtomicUsize,
    versions: Mutex<Vec<String>>,
    classification: LeaseStoreErrorClassification,
    commit: bool,
    delayed: bool,
    pending_write: Mutex<Option<(String, String, Vec<u8>)>>,
    corrupt_commit: bool,
    unreadable: bool,
}
impl FaultStore {
    fn new(
        inner: Arc<dyn driver::ChangeFeedLeaseStore>,
        operation: Operation,
        id: &str,
        count: usize,
        classification: LeaseStoreErrorClassification,
        commit: bool,
    ) -> Self {
        Self {
            inner,
            operation,
            id: id.into(),
            remaining: AtomicUsize::new(count),
            calls: AtomicUsize::new(0),
            versions: Mutex::new(Vec::new()),
            classification,
            commit,
            delayed: false,
            pending_write: Mutex::new(None),
            corrupt_commit: false,
            unreadable: false,
        }
    }
    fn fail(&self, operation: Operation, id: &str) -> bool {
        if operation != self.operation || id != self.id {
            return false;
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.remaining
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                remaining.checked_sub(1)
            })
            .is_ok()
    }
    fn error(&self) -> CosmosError {
        // Identical status for every classification proves the driver obeys
        // provider classification rather than deriving policy from HTTP status.
        CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::BadRequest))
            .with_message("classified provider failure")
            .with_source(Failure {
                classification: self.classification,
                cause: io::Error::other("classified provider failure"),
            })
            .build()
    }
}

#[async_trait]
impl driver::ChangeFeedLeaseStore for FaultStore {
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification {
        if let Some(failure) = error
            .source()
            .and_then(|source| source.downcast_ref::<Failure>())
        {
            return failure.classification;
        }
        self.inner.classify_error(error)
    }
    async fn read(&self, ns: &str, id: &str) -> Result<Option<driver::LeaseStoreEntry>> {
        if self.unreadable
            && self.operation == Operation::Create
            && id == self.id
            && self.remaining.load(Ordering::SeqCst) == 0
        {
            return Err(self.error());
        }
        if self.fail(Operation::Read, id) {
            return Err(self.error());
        }
        self.inner.read(ns, id).await
    }
    async fn list(
        &self,
        ns: &str,
        continuation: Option<&str>,
        limit: NonZeroU32,
    ) -> Result<driver::LeaseStorePage> {
        if self.fail(Operation::List, "") {
            return Err(self.error());
        }
        self.inner.list(ns, continuation, limit).await
    }
    async fn create(
        &self,
        ns: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<driver::LeaseStoreMutation<String>> {
        if self.fail(Operation::Create, id) {
            if self.commit {
                let payload = if self.corrupt_commit {
                    let mut value: serde_json::Value = serde_json::from_slice(&payload)?;
                    value["record_type"] = serde_json::json!("unknown");
                    serde_json::to_vec(&value)?
                } else {
                    payload
                };
                self.inner.create(ns, id, payload).await?;
            } else if self.delayed {
                *self.pending_write.lock().unwrap() = Some((ns.into(), id.into(), payload));
            }
            return Err(self.error());
        }
        self.inner.create(ns, id, payload).await
    }
    async fn replace(
        &self,
        ns: &str,
        id: &str,
        version: &str,
        payload: Vec<u8>,
    ) -> Result<driver::LeaseStoreMutation<String>> {
        if self.operation == Operation::Replace && id == self.id {
            self.versions.lock().unwrap().push(version.into());
        }
        if self.fail(Operation::Replace, id) {
            if self.commit {
                self.inner.replace(ns, id, version, payload).await?;
            }
            return Err(self.error());
        }
        self.inner.replace(ns, id, version, payload).await
    }
    async fn delete(
        &self,
        ns: &str,
        id: &str,
        version: &str,
    ) -> Result<driver::LeaseStoreMutation<()>> {
        if self.fail(Operation::Delete, id) {
            if self.commit {
                self.inner.delete(ns, id, version).await?;
            }
            return Err(self.error());
        }
        self.inner.delete(ns, id, version).await
    }
}

fn classification(
    retry: LeaseStoreRetryDisposition,
    outcome: LeaseStoreWriteOutcome,
) -> LeaseStoreErrorClassification {
    LeaseStoreErrorClassification {
        retry_disposition: retry,
        write_outcome: outcome,
    }
}

fn context(real: bool) -> InitializationTestContext {
    let workload = format!("classified-{}", uuid::Uuid::new_v4().simple());
    if real {
        InitializationTestContext::with_real_time(
            &workload,
            "example.documents.azure.com",
            "db",
            "container",
            ranges(false),
        )
    } else {
        InitializationTestContext::new(
            &workload,
            "example.documents.azure.com",
            "db",
            "container",
            ranges(false),
            azure_core::time::OffsetDateTime::UNIX_EPOCH,
        )
    }
}

#[tokio::test]
async fn classified_retries_and_exhaustion_preserve_slots_versions_and_original_deadline(
) -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        for (operation, id) in [
            (Operation::Read, ".info"),
            (Operation::List, ""),
            (Operation::Create, "lease..40"),
        ] {
            let inner = setup.provider().await?;
            let ctx = context(true);
            let store = FaultStore::new(
                inner.clone(),
                operation,
                id,
                3,
                classification(
                    LeaseStoreRetryDisposition::Retryable,
                    LeaseStoreWriteOutcome::NotApplied,
                ),
                false,
            );
            let started = Instant::now();
            ctx.run(&store, &options("worker"), NonZeroUsize::new(1).unwrap())
                .await?;
            assert!(store.calls.load(Ordering::SeqCst) >= 4);
            assert!(started.elapsed() >= Duration::from_millis(700));
            cleanup(inner.as_ref(), ctx.namespace()).await?;
        }
        let inner = setup.provider().await?;
        let ctx = context(true);
        let exhausted = FaultStore::new(
            inner.clone(),
            Operation::Create,
            "lease..40",
            usize::MAX,
            classification(
                LeaseStoreRetryDisposition::Retryable,
                LeaseStoreWriteOutcome::NotApplied,
            ),
            false,
        );
        let error = ctx
            .run(
                &exhausted,
                &options("worker"),
                NonZeroUsize::new(1).unwrap(),
            )
            .await
            .unwrap_err();
        assert_eq!(exhausted.calls.load(Ordering::SeqCst), 4);
        assert!(error.to_string().contains("classified provider failure"));
        assert!(inner.read(ctx.namespace(), ".info").await?.is_none());
        assert!(inner.read(ctx.namespace(), ".lock").await?.is_none());

        let ctx = context(false);
        let store = FaultStore::new(
            inner.clone(),
            Operation::Create,
            "lease..40",
            usize::MAX,
            classification(
                LeaseStoreRetryDisposition::Retryable,
                LeaseStoreWriteOutcome::NotApplied,
            ),
            false,
        );
        let mut opts = options("worker");
        opts.bootstrap_timeout = Duration::from_millis(150);
        let mut run = Box::pin(ctx.run(&store, &opts, NonZeroUsize::new(1).unwrap()));
        super::drive_until(run.as_mut(), || store.calls.load(Ordering::SeqCst) == 1).await?;
        ctx.advance(Duration::from_millis(100));
        super::drive_until(run.as_mut(), || store.calls.load(Ordering::SeqCst) == 2).await?;
        ctx.advance(Duration::from_millis(50));
        assert_eq!(
            run.await.unwrap_err().status().status_code(),
            StatusCode::RequestTimeout
        );
        assert_eq!(store.calls.load(Ordering::SeqCst), 2);
        assert!(inner.read(ctx.namespace(), ".info").await?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn unknown_claim_acquisition_never_grants_or_releases_unconfirmed_authority() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        for operation in [Operation::Create, Operation::Replace] {
            let inner = setup.provider().await?;
            let ctx = context(true);
            if operation == Operation::Replace {
                inner.create(ctx.namespace(), ".lock", serde_json::to_vec(&serde_json::json!({
                    "id":".lock","record_type":"initialization_claim","workload_identity":ctx.namespace(),"feed_mode":"LatestVersion",
                    "worker_name":"previous","expires_at":"1970-01-01T00:10:00Z"
                }))?).await?;
            }
            let store = FaultStore::new(
                inner.clone(),
                operation,
                ".lock",
                1,
                classification(
                    LeaseStoreRetryDisposition::Retryable,
                    LeaseStoreWriteOutcome::Unknown,
                ),
                true,
            );
            assert!(ctx
                .run(&store, &options("worker"), NonZeroUsize::new(1).unwrap())
                .await
                .is_err());
            assert_eq!(store.calls.load(Ordering::SeqCst), 1);
            let records = entries(inner.as_ref(), ctx.namespace()).await?;
            assert_eq!(records.len(), 1);
            assert_eq!(body(&records[0])["worker_name"], "worker");
            cleanup(inner.as_ref(), ctx.namespace()).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn unknown_lease_and_completion_create_reconcile_without_repeating_writes() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        for id in ["lease..40", ".info"] {
            let inner = setup.provider().await?;
            let ctx = context(true);
            let store = FaultStore::new(
                inner.clone(),
                Operation::Create,
                id,
                1,
                classification(
                    LeaseStoreRetryDisposition::Retryable,
                    LeaseStoreWriteOutcome::Unknown,
                ),
                true,
            );
            ctx.run(&store, &options("worker"), NonZeroUsize::new(1).unwrap())
                .await?;
            assert_eq!(store.calls.load(Ordering::SeqCst), 1);
            super::super::assert_leases(
                &entries(inner.as_ref(), ctx.namespace()).await?,
                ctx.namespace(),
            );
            cleanup(inner.as_ref(), ctx.namespace()).await?;

            let ctx = context(true);
            let mut delayed = FaultStore::new(
                inner.clone(),
                Operation::Create,
                id,
                1,
                classification(
                    LeaseStoreRetryDisposition::Retryable,
                    LeaseStoreWriteOutcome::Unknown,
                ),
                false,
            );
            delayed.delayed = true;
            assert!(ctx
                .run(&delayed, &options("worker"), NonZeroUsize::new(1).unwrap())
                .await
                .is_err());
            assert_eq!(delayed.calls.load(Ordering::SeqCst), 1);
            assert!(inner.read(ctx.namespace(), ".info").await?.is_none());
            let (ns, id, payload) = delayed.pending_write.lock().unwrap().take().unwrap();
            inner.create(&ns, &id, payload).await?;
            let retained = entries(inner.as_ref(), ctx.namespace()).await?;
            ctx.run(
                inner.as_ref(),
                &options("next"),
                NonZeroUsize::new(1).unwrap(),
            )
            .await?;
            let final_entries = entries(inner.as_ref(), ctx.namespace()).await?;
            for record in retained {
                assert_eq!(
                    final_entries.iter().find(|e| e.id == record.id),
                    Some(&record)
                );
            }
            cleanup(inner.as_ref(), ctx.namespace()).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn non_retryable_unknown_and_unknown_cleanup_surface_without_mutation_retries() -> Result<()>
{
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        for (operation, id) in [
            (Operation::Create, "lease..40"),
            (Operation::Delete, ".lock"),
        ] {
            let inner = setup.provider().await?;
            let ctx = context(true);
            let store = FaultStore::new(
                inner.clone(),
                operation,
                id,
                1,
                classification(
                    if operation == Operation::Delete {
                        LeaseStoreRetryDisposition::Retryable
                    } else {
                        LeaseStoreRetryDisposition::NonRetryable
                    },
                    LeaseStoreWriteOutcome::Unknown,
                ),
                true,
            );
            let error = ctx
                .run(&store, &options("worker"), NonZeroUsize::new(1).unwrap())
                .await
                .unwrap_err();
            assert!(error.to_string().contains("classified provider failure"));
            assert_eq!(store.calls.load(Ordering::SeqCst), 1);
            if operation == Operation::Create {
                assert!(inner.read(ctx.namespace(), ".info").await?.is_none());
            }

            cleanup(inner.as_ref(), ctx.namespace()).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn conditional_retries_keep_the_observed_version() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let inner = setup.provider().await?;
        let ctx = context(true);
        let created=inner.create(ctx.namespace(),".lock",serde_json::to_vec(&serde_json::json!({
            "id":".lock","record_type":"initialization_claim","workload_identity":ctx.namespace(),"feed_mode":"LatestVersion",
            "worker_name":"previous","expires_at":"1970-01-01T00:10:00Z"
        }))?).await?;
        let driver::LeaseStoreMutation::Applied(version) = created else {
            return Err(test_error("claim setup failed"));
        };
        let store = FaultStore::new(
            inner.clone(),
            Operation::Replace,
            ".lock",
            3,
            classification(
                LeaseStoreRetryDisposition::Retryable,
                LeaseStoreWriteOutcome::NotApplied,
            ),
            false,
        );
        ctx.run(&store, &options("worker"), NonZeroUsize::new(1).unwrap())
            .await?;
        assert_eq!(*store.versions.lock().unwrap(), vec![version; 4]);
        cleanup(inner.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn unknown_creation_does_not_accept_incompatible_or_unreadable_readback() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        for id in ["lease..40", ".info"] {
            for unreadable in [false, true] {
                let inner = setup.provider().await?;
                let ctx = context(true);
                let mut store = FaultStore::new(
                    inner.clone(),
                    Operation::Create,
                    id,
                    1,
                    classification(
                        LeaseStoreRetryDisposition::Retryable,
                        LeaseStoreWriteOutcome::Unknown,
                    ),
                    true,
                );
                store.unreadable = unreadable;
                store.corrupt_commit = !unreadable;
                assert!(ctx
                    .run(&store, &options("worker"), NonZeroUsize::new(1).unwrap())
                    .await
                    .is_err());
                assert_eq!(store.calls.load(Ordering::SeqCst), 1);
                let saved = inner.read(ctx.namespace(), id).await?.unwrap();
                if !unreadable {
                    assert_eq!(body(&saved)["record_type"], "unknown");
                }
                cleanup(inner.as_ref(), ctx.namespace()).await?;
            }
        }
    }
    Ok(())
}
