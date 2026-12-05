// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md

use super::{
    ChangeFeedLeaseStore, LeaseStoreEntry, LeaseStoreErrorClassification, LeaseStoreMutation,
    LeaseStorePage, LeaseStoreRetryDisposition, LeaseStoreWriteOutcome,
};
use crate::change_feed as driver;
use crate::{CosmosError, CosmosStatus};
use async_trait::async_trait;
use azure_core::http::StatusCode;
use futures::{channel::oneshot, poll};
use std::{
    collections::VecDeque,
    error::Error,
    io,
    num::NonZeroU32,
    sync::{Arc, Mutex},
    task::Poll,
};

type WriteResult = crate::Result<LeaseStoreMutation<String>>;

#[derive(Debug)]
struct ClassifiedFailure {
    classification: LeaseStoreErrorClassification,
    cause: io::Error,
}
impl std::fmt::Display for ClassifiedFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.cause.fmt(formatter)
    }
}
impl Error for ClassifiedFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.cause)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Call {
    Read(String, String),
    List(String, Option<String>, NonZeroU32),
    Create(String, String, Vec<u8>),
    Replace(String, String, String, Vec<u8>),
    Delete(String, String, String),
}

enum Reply {
    Read(crate::Result<Option<LeaseStoreEntry>>),
    List(crate::Result<LeaseStorePage>),
    Write(WriteResult),
    Delete(crate::Result<LeaseStoreMutation<()>>),
    Delayed(oneshot::Receiver<WriteResult>),
}

struct ScriptedStore {
    script: Mutex<VecDeque<(Call, Reply)>>,
}

impl ScriptedStore {
    fn new(script: Vec<(Call, Reply)>) -> Self {
        Self {
            script: Mutex::new(script.into()),
        }
    }

    fn take(&self, call: Call) -> Reply {
        let (expected, reply) = self
            .script
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected provider call");
        assert_eq!(call, expected);
        reply
    }
}

#[async_trait]
impl ChangeFeedLeaseStore for ScriptedStore {
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification {
        if let Some(classification) = error
            .source()
            .and_then(|source| source.downcast_ref::<ClassifiedFailure>())
        {
            return classification.classification;
        }
        LeaseStoreErrorClassification {
            retry_disposition: LeaseStoreRetryDisposition::NonRetriable,
            write_outcome: LeaseStoreWriteOutcome::NotApplied,
        }
    }

    async fn read(&self, namespace: &str, id: &str) -> crate::Result<Option<LeaseStoreEntry>> {
        match self.take(Call::Read(namespace.into(), id.into())) {
            Reply::Read(result) => result,
            _ => panic!("read requires a read reply"),
        }
    }

    async fn list(
        &self,
        namespace: &str,
        continuation: Option<&str>,
        limit: NonZeroU32,
    ) -> crate::Result<LeaseStorePage> {
        match self.take(Call::List(
            namespace.into(),
            continuation.map(str::to_owned),
            limit,
        )) {
            Reply::List(result) => result,
            _ => panic!("list requires a list reply"),
        }
    }

    async fn create(&self, namespace: &str, id: &str, payload: Vec<u8>) -> WriteResult {
        match self.take(Call::Create(namespace.into(), id.into(), payload)) {
            Reply::Write(result) => result,
            _ => panic!("create requires a write reply"),
        }
    }

    async fn replace(
        &self,
        namespace: &str,
        id: &str,
        expected_version: &str,
        payload: Vec<u8>,
    ) -> WriteResult {
        match self.take(Call::Replace(
            namespace.into(),
            id.into(),
            expected_version.into(),
            payload,
        )) {
            Reply::Write(result) => result,
            Reply::Delayed(receiver) => {
                receiver.await.expect("scripted reply sender must complete")
            }
            _ => panic!("replace requires a write reply"),
        }
    }

    async fn delete(
        &self,
        namespace: &str,
        id: &str,
        expected_version: &str,
    ) -> crate::Result<LeaseStoreMutation<()>> {
        match self.take(Call::Delete(
            namespace.into(),
            id.into(),
            expected_version.into(),
        )) {
            Reply::Delete(result) => result,
            _ => panic!("delete requires a delete reply"),
        }
    }
}

fn replace_call() -> Call {
    Call::Replace(
        "namespace".into(),
        "id".into(),
        "opaque-version".into(),
        vec![0, 255, 17],
    )
}

#[tokio::test]
async fn injected_provider_preserves_replace_outcomes_and_error_diagnostics() -> crate::Result<()> {
    let diagnostics = Arc::new(crate::diagnostics::DiagnosticsContext::for_testing(
        crate::ActivityId::new_uuid(),
    ));
    let error = CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::Forbidden))
        .with_message("provider access denied")
        .with_diagnostics(diagnostics.clone())
        .with_source(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "credential expired",
        ))
        .build();
    let provider = Arc::new(ScriptedStore::new(vec![
        (
            replace_call(),
            Reply::Write(Ok(LeaseStoreMutation::Applied("next/version".into()))),
        ),
        (
            replace_call(),
            Reply::Write(Ok(LeaseStoreMutation::VersionMismatch)),
        ),
        (
            replace_call(),
            Reply::Write(Ok(LeaseStoreMutation::NotFound)),
        ),
        (replace_call(), Reply::Write(Err(error))),
    ]));
    let options =
        crate::options::DriverOptions::builder(crate::models::AccountReference::with_account_key(
            "https://test.documents.azure.com".parse()?,
            "dGVzdA==",
        ))
        .with_change_feed_lease_store(provider.clone())
        .build();
    let driver_store = options.change_feed_lease_store().unwrap().clone();
    assert_eq!(provider.script.lock().unwrap().len(), 4);
    for expected in [
        driver::LeaseStoreMutation::Applied("next/version".into()),
        driver::LeaseStoreMutation::VersionMismatch,
        driver::LeaseStoreMutation::NotFound,
    ] {
        assert_eq!(
            driver_store
                .replace("namespace", "id", "opaque-version", vec![0, 255, 17])
                .await?,
            expected
        );
    }

    let error = driver_store
        .replace("namespace", "id", "opaque-version", vec![0, 255, 17])
        .await
        .unwrap_err();
    assert_eq!(error.status().status_code(), StatusCode::Forbidden);
    assert!(error.to_string().contains("provider access denied"));
    assert!(Arc::ptr_eq(&error.diagnostics().unwrap(), &diagnostics));
    let source = error.source().unwrap().downcast_ref::<io::Error>().unwrap();
    assert_eq!(source.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(source.to_string(), "credential expired");
    assert!(provider.script.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn classifications_remain_independent_for_overlapping_failures() -> crate::Result<()> {
    for retry_disposition in [
        LeaseStoreRetryDisposition::Retriable,
        LeaseStoreRetryDisposition::NonRetriable,
    ] {
        for write_outcome in [
            LeaseStoreWriteOutcome::NotApplied,
            LeaseStoreWriteOutcome::Unknown,
        ] {
            let classification = LeaseStoreErrorClassification {
                retry_disposition,
                write_outcome,
            };
            let other = LeaseStoreErrorClassification {
                retry_disposition: if retry_disposition == LeaseStoreRetryDisposition::Retriable {
                    LeaseStoreRetryDisposition::NonRetriable
                } else {
                    LeaseStoreRetryDisposition::Retriable
                },
                write_outcome: if write_outcome == LeaseStoreWriteOutcome::NotApplied {
                    LeaseStoreWriteOutcome::Unknown
                } else {
                    LeaseStoreWriteOutcome::NotApplied
                },
            };
            let make_error = |classification| {
                CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
                    .with_source(ClassifiedFailure {
                        classification,
                        cause: io::Error::other("provider diagnostic cause"),
                    })
                    .build()
            };
            let (release, wait) = oneshot::channel();
            let provider = ScriptedStore::new(vec![
                (replace_call(), Reply::Delayed(wait)),
                (replace_call(), Reply::Write(Err(make_error(other)))),
            ]);
            let mut first =
                Box::pin(provider.replace("namespace", "id", "opaque-version", vec![0, 255, 17]));
            assert!(futures::poll!(first.as_mut()).is_pending());
            let second = provider
                .replace("namespace", "id", "opaque-version", vec![0, 255, 17])
                .await
                .unwrap_err();
            release.send(Err(make_error(classification))).unwrap();
            let first = first.await.unwrap_err();
            assert_eq!(provider.classify_error(&first), classification);
            assert_eq!(provider.classify_error(&second), other);
            let diagnostic = first
                .source()
                .unwrap()
                .source()
                .unwrap()
                .downcast_ref::<io::Error>()
                .unwrap();
            assert_eq!(diagnostic.to_string(), "provider diagnostic cause");
            assert!(provider.script.lock().unwrap().is_empty());
        }
    }
    Ok(())
}
#[tokio::test]
async fn driver_only_store_preserves_reads_pages_and_conditional_operations() -> crate::Result<()> {
    let entry = LeaseStoreEntry {
        id: "lease".into(),
        payload: vec![0, 255],
        version: "v/one".into(),
    };
    let limit = NonZeroU32::new(1).unwrap();
    let provider = Arc::new(ScriptedStore::new(vec![
        (
            Call::Read("ns".into(), "lease".into()),
            Reply::Read(Ok(Some(entry.clone()))),
        ),
        (
            Call::Read("ns".into(), "absent".into()),
            Reply::Read(Ok(None)),
        ),
        (
            Call::List("ns".into(), None, limit),
            Reply::List(Ok(LeaseStorePage {
                entries: vec![],
                continuation: Some("opaque/page".into()),
            })),
        ),
        (
            Call::List("ns".into(), Some("opaque/page".into()), limit),
            Reply::List(Ok(LeaseStorePage {
                entries: vec![entry],
                continuation: None,
            })),
        ),
        (
            Call::Create("ns".into(), "lease".into(), vec![1]),
            Reply::Write(Ok(LeaseStoreMutation::Applied("new".into()))),
        ),
        (
            Call::Create("ns".into(), "lease".into(), vec![1]),
            Reply::Write(Ok(LeaseStoreMutation::AlreadyExists)),
        ),
        (
            Call::Delete("ns".into(), "lease".into(), "version".into()),
            Reply::Delete(Ok(LeaseStoreMutation::Applied(()))),
        ),
        (
            Call::Delete("ns".into(), "lease".into(), "version".into()),
            Reply::Delete(Ok(LeaseStoreMutation::NotFound)),
        ),
        (
            Call::Delete("ns".into(), "lease".into(), "version".into()),
            Reply::Delete(Ok(LeaseStoreMutation::VersionMismatch)),
        ),
    ]));
    let store: Arc<dyn ChangeFeedLeaseStore> = provider.clone();
    let expected = driver::LeaseStoreEntry {
        id: "lease".into(),
        payload: vec![0, 255],
        version: "v/one".into(),
    };
    assert_eq!(store.read("ns", "lease").await?, Some(expected.clone()));
    assert_eq!(store.read("ns", "absent").await?, None);
    assert_eq!(
        store.list("ns", None, limit).await?,
        driver::LeaseStorePage {
            entries: vec![],
            continuation: Some("opaque/page".into()),
        }
    );
    assert_eq!(
        store.list("ns", Some("opaque/page"), limit).await?,
        driver::LeaseStorePage {
            entries: vec![expected],
            continuation: None,
        }
    );
    assert_eq!(
        store.create("ns", "lease", vec![1]).await?,
        driver::LeaseStoreMutation::Applied("new".into())
    );
    assert_eq!(
        store.create("ns", "lease", vec![1]).await?,
        driver::LeaseStoreMutation::AlreadyExists
    );
    for expected in [
        driver::LeaseStoreMutation::Applied(()),
        driver::LeaseStoreMutation::NotFound,
        driver::LeaseStoreMutation::VersionMismatch,
    ] {
        assert_eq!(store.delete("ns", "lease", "version").await?, expected);
    }
    assert!(provider.script.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn delayed_driver_call_retains_provider_and_allows_overlapping_calls() -> crate::Result<()> {
    let (release, wait) = oneshot::channel();
    let provider = Arc::new(ScriptedStore::new(vec![
        (replace_call(), Reply::Delayed(wait)),
        (
            Call::Read("ns".into(), "absent".into()),
            Reply::Read(Ok(None)),
        ),
    ]));
    let weak = Arc::downgrade(&provider);
    let store: Arc<dyn ChangeFeedLeaseStore> = provider.clone();
    let concurrent = store.clone();
    let mut call = Box::pin(async move {
        store
            .replace("namespace", "id", "opaque-version", vec![0, 255, 17])
            .await
    });
    assert!(matches!(poll!(call.as_mut()), Poll::Pending));
    assert_eq!(concurrent.read("ns", "absent").await?, None);
    drop(concurrent);
    drop(provider);
    assert!(weak.upgrade().is_some());
    release
        .send(Ok(LeaseStoreMutation::Applied("durable-version".into())))
        .unwrap();
    assert_eq!(
        call.await?,
        driver::LeaseStoreMutation::Applied("durable-version".into())
    );
    assert!(weak.upgrade().is_none());
    Ok(())
}

#[tokio::test]
async fn dropping_a_provider_wait_releases_local_state_without_background_cleanup(
) -> crate::Result<()> {
    let (_release, wait) = oneshot::channel();
    let provider = Arc::new(ScriptedStore::new(vec![(
        replace_call(),
        Reply::Delayed(wait),
    )]));
    let weak = Arc::downgrade(&provider);
    let store: Arc<dyn ChangeFeedLeaseStore> = provider.clone();
    let mut call = Box::pin(async move {
        store
            .replace("namespace", "id", "opaque-version", vec![0, 255, 17])
            .await
    });
    assert!(matches!(poll!(call.as_mut()), Poll::Pending));
    drop(provider);
    assert!(weak.upgrade().is_some());
    drop(call);
    assert!(weak.upgrade().is_none());
    Ok(())
}
