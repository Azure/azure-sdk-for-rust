// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md

use async_trait::async_trait;
use azure_core::http::StatusCode;
use azure_data_cosmos::{
    feed::{ChangeFeedProcessorBuilder, ChangeFeedProcessorContext},
    models::ChangeFeedItem,
    options::{ChangeFeedMode, LeaseStoreOptions},
    CosmosError, CosmosStatus, Result,
};
use azure_data_cosmos_driver::change_feed::{
    ChangeFeedLeaseStore, LeaseStoreEntry, LeaseStoreErrorClassification, LeaseStoreMutation,
    LeaseStorePage, LeaseStoreRetryDisposition, LeaseStoreWriteOutcome,
};
use std::{
    error::Error,
    num::NonZeroU32,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

#[path = "change_feed_lease_store/source_fixture.rs"]
mod source_fixture;

struct ScriptedClient {
    configuration: String,
    calls: AtomicUsize,
}

struct CustomerStore {
    client: ScriptedClient,
}

impl CustomerStore {
    fn unexpected(&self, method: &str) -> CosmosError {
        self.client.calls.fetch_add(1, Ordering::SeqCst);
        CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::InternalServerError))
            .with_message(format!(
                "unexpected {method} for scripted client {}",
                self.client.configuration,
            ))
            .with_source(std::io::Error::other("customer provider diagnostic"))
            .build()
    }
}

#[async_trait]
impl ChangeFeedLeaseStore for CustomerStore {
    fn classify_error(&self, _: &CosmosError) -> LeaseStoreErrorClassification {
        LeaseStoreErrorClassification {
            retry_disposition: LeaseStoreRetryDisposition::NonRetryable,
            write_outcome: LeaseStoreWriteOutcome::NotApplied,
        }
    }

    async fn read(&self, _namespace: &str, _id: &str) -> Result<Option<LeaseStoreEntry>> {
        Err(self.unexpected("read"))
    }

    async fn list(
        &self,
        _namespace: &str,
        _continuation: Option<&str>,
        _limit: NonZeroU32,
    ) -> Result<LeaseStorePage> {
        Err(self.unexpected("list"))
    }

    async fn create(
        &self,
        _namespace: &str,
        _id: &str,
        _payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        Err(self.unexpected("create"))
    }

    async fn replace(
        &self,
        _namespace: &str,
        _id: &str,
        _expected_version: &str,
        _payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        Err(self.unexpected("replace"))
    }

    async fn delete(
        &self,
        _namespace: &str,
        _id: &str,
        _expected_version: &str,
    ) -> Result<LeaseStoreMutation<()>> {
        Err(self.unexpected("delete"))
    }
}

async fn handle_changes(
    _context: ChangeFeedProcessorContext,
    _changes: Vec<ChangeFeedItem<serde_json::Value>>,
) -> Result<()> {
    Err(CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::InternalServerError))
        .with_message("configuration must not invoke the handler")
        .build())
}

#[tokio::test]
async fn external_store_builds_without_a_lease_container_and_is_shared_until_released() -> Result<()>
{
    let store = Arc::new(CustomerStore {
        client: ScriptedClient {
            configuration: "customer-owned storage client".into(),
            calls: AtomicUsize::new(0),
        },
    });
    let source = source_fixture::source(Some(store.clone())).await?;
    let weak = Arc::downgrade(&store);
    let first = ChangeFeedProcessorBuilder::new_with_lease_store(
        ChangeFeedMode::LatestVersion,
        source.clone(),
        LeaseStoreOptions::DriverConfigured,
        "orders",
        "one",
        handle_changes,
    )
    .build()?;
    let second = ChangeFeedProcessorBuilder::new_with_lease_store(
        ChangeFeedMode::LatestVersion,
        source,
        LeaseStoreOptions::DriverConfigured,
        "orders",
        "two",
        handle_changes,
    )
    .build()?;
    assert!(!first.is_started());
    first.stop().await?;
    assert_eq!(store.client.calls.load(Ordering::SeqCst), 0);
    drop(store);
    drop(first);
    assert!(weak.upgrade().is_some());
    assert!(!second.is_started());
    drop(second);
    assert!(weak.upgrade().is_none());
    Ok(())
}

#[tokio::test]
async fn driver_configured_without_provider_fails_locally() -> Result<()> {
    let source = source_fixture::source(None).await?;
    let error = ChangeFeedProcessorBuilder::new_with_lease_store(
        ChangeFeedMode::LatestVersion,
        source,
        LeaseStoreOptions::DriverConfigured,
        "orders",
        "worker",
        handle_changes,
    )
    .build()
    .err()
    .expect("missing driver provider must be rejected");
    assert!(error.to_string().contains("DriverConfigured"));
    Ok(())
}

#[tokio::test]
async fn selected_binding_is_retained_and_never_falls_back_after_provider_failure() -> Result<()> {
    let store = Arc::new(CustomerStore {
        client: ScriptedClient {
            configuration: "driver configured".into(),
            calls: AtomicUsize::new(0),
        },
    });
    let source = source_fixture::source(Some(store.clone())).await?;
    let configured = ChangeFeedProcessorBuilder::new_with_lease_store(
        ChangeFeedMode::LatestVersion,
        source.clone(),
        LeaseStoreOptions::DriverConfigured,
        "configured",
        "worker",
        handle_changes,
    )
    .build()?;
    assert_eq!(store.client.calls.load(Ordering::SeqCst), 0);
    let error = configured.start().await.unwrap_err();
    assert!(error.to_string().contains("unexpected read"));
    assert_eq!(
        error
            .source()
            .unwrap()
            .downcast_ref::<std::io::Error>()
            .unwrap()
            .to_string(),
        "customer provider diagnostic"
    );
    assert_eq!(store.client.calls.load(Ordering::SeqCst), 1);

    let cosmos = ChangeFeedProcessorBuilder::new_with_lease_store(
        ChangeFeedMode::LatestVersion,
        source.clone(),
        LeaseStoreOptions::CosmosDb {
            lease_container: source,
        },
        "cosmos",
        "worker",
        handle_changes,
    )
    .build()?;
    assert_eq!(store.client.calls.load(Ordering::SeqCst), 1);
    let error = cosmos.start().await.unwrap_err();
    assert!(error.to_string().contains("default TTL -1"));
    assert_eq!(store.client.calls.load(Ordering::SeqCst), 1);
    Ok(())
}
