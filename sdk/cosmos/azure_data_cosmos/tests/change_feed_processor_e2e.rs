// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Single-worker Change Feed Processor and Change Feed Estimator end-to-end tests.
//!
//! 1:1 ports of the single-worker scenarios from the peer .NET and Java Cosmos DB SDKs:
//! - .NET: `ChangeFeed/SmokeTests.cs`, `ChangeFeed/DynamicTests.cs`,
//!   `CFP/AllVersionsAndDeletes/BuilderTests.cs`, `ChangeFeed/EstimatorTests.cs`
//! - Java: `IncrementalChangeFeedProcessorTest.java`, `FullFidelityChangeFeedProcessorTest.java`,
//!   `CustomerWorkflowChangeFeedProcessorTest.java`
//!
//! Every applicable scenario runs across **both** lease-store backends:
//! 1. In-memory (`LeaseStoreOptions::DriverConfigured` backed by an in-memory `ChangeFeedLeaseStore`)
//! 2. Cosmos DB (`LeaseStoreOptions::CosmosDb` backed by a real `/id`-partitioned lease container)

use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroU32,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use azure_core::{http::StatusCode, time::OffsetDateTime};
use azure_data_cosmos::{
    clients::ContainerClient,
    feed::{
        ChangeFeedEstimator, ChangeFeedProcessorBuilder, ChangeFeedProcessorContext,
        ChangeFeedProcessorState,
    },
    models::ChangeFeedItem,
    options::{ChangeFeedCheckpointPolicy, ChangeFeedMode, LeaseStoreOptions, MaxItemCountHint},
    CosmosClient, CosmosError, CosmosStatus, Result,
};
use azure_data_cosmos_driver::{
    change_feed::{
        processor::{
            bootstrap::BootstrapOptions, ChangeFeedProcessingOptions,
            ChangeFeedProcessor as DriverChangeFeedProcessor, ChangeFeedStartOptions,
        },
        ChangeFeedLeaseStore, ChangeFeedLeaseStoreTarget, CosmosLeaseStore, LeaseStoreEntry,
        LeaseStoreErrorClassification, LeaseStoreMutation, LeaseStorePage,
        LeaseStoreRetryDisposition, LeaseStoreWriteOutcome,
    },
    in_memory_emulator::{
        ConsistencyLevel, InMemoryEmulatorHttpClient, VirtualAccountConfig, VirtualRegion,
    },
    models::{
        AccountReference, ChangeFeedStartFrom, ConnectionString, CosmosOperation, DatabaseReference,
    },
    options::{DriverOptions, OperationOptions},
    CosmosDriver, CosmosDriverRuntime,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

// ============================================================================
// Shared test fixture (in-memory Cosmos emulator + InMemory / CosmosDb leases)
// ============================================================================

#[derive(Clone, Copy, Debug)]
enum LeaseBackend {
    InMemory,
    CosmosContainer,
}

const BOTH_BACKENDS: [LeaseBackend; 2] = [LeaseBackend::InMemory, LeaseBackend::CosmosContainer];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct TestDoc {
    id: String,
    pk: String,
    #[serde(default)]
    value: String,
}

impl TestDoc {
    fn new(id: impl Into<String>, pk: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            pk: pk.into(),
            value: String::new(),
        }
    }
}

/// Simple thread-safe in-memory `ChangeFeedLeaseStore` for testing `DriverConfigured` storage.
struct InMemoryLeaseStore {
    records: Mutex<HashMap<String, BTreeMap<String, LeaseStoreEntry>>>,
    next_version: AtomicU64,
}

impl InMemoryLeaseStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            records: Mutex::new(HashMap::new()),
            next_version: AtomicU64::new(1),
        })
    }

    fn next_version(&self) -> String {
        self.next_version.fetch_add(1, Ordering::SeqCst).to_string()
    }
}

#[async_trait]
impl ChangeFeedLeaseStore for InMemoryLeaseStore {
    fn classify_error(&self, _: &CosmosError) -> LeaseStoreErrorClassification {
        LeaseStoreErrorClassification {
            retry_disposition: LeaseStoreRetryDisposition::NonRetriable,
            write_outcome: LeaseStoreWriteOutcome::NotApplied,
        }
    }

    async fn read(&self, namespace: &str, id: &str) -> Result<Option<LeaseStoreEntry>> {
        Ok(self
            .records
            .lock()
            .expect("in-memory lease store mutex")
            .get(namespace)
            .and_then(|ns| ns.get(id))
            .cloned())
    }

    async fn create(
        &self,
        namespace: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let mut records = self.records.lock().expect("in-memory lease store mutex");
        let ns = records.entry(namespace.to_owned()).or_default();
        if ns.contains_key(id) {
            return Ok(LeaseStoreMutation::AlreadyExists);
        }
        let version = self.next_version();
        ns.insert(
            id.to_owned(),
            LeaseStoreEntry {
                id: id.to_owned(),
                payload,
                version: version.clone(),
            },
        );
        Ok(LeaseStoreMutation::Applied(version))
    }

    async fn replace(
        &self,
        namespace: &str,
        id: &str,
        expected_version: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let mut records = self.records.lock().expect("in-memory lease store mutex");
        let Some(ns) = records.get_mut(namespace) else {
            return Ok(LeaseStoreMutation::NotFound);
        };
        let Some(entry) = ns.get_mut(id) else {
            return Ok(LeaseStoreMutation::NotFound);
        };
        if entry.version != expected_version {
            return Ok(LeaseStoreMutation::VersionMismatch);
        }
        let version = self.next_version();
        entry.payload = payload;
        entry.version = version.clone();
        Ok(LeaseStoreMutation::Applied(version))
    }

    async fn delete(
        &self,
        namespace: &str,
        id: &str,
        expected_version: &str,
    ) -> Result<LeaseStoreMutation<()>> {
        let mut records = self.records.lock().expect("in-memory lease store mutex");
        let Some(ns) = records.get_mut(namespace) else {
            return Ok(LeaseStoreMutation::NotFound);
        };
        let Some(entry) = ns.get(id) else {
            return Ok(LeaseStoreMutation::NotFound);
        };
        if entry.version != expected_version {
            return Ok(LeaseStoreMutation::VersionMismatch);
        }
        ns.remove(id);
        Ok(LeaseStoreMutation::Applied(()))
    }

    async fn list(
        &self,
        namespace: &str,
        continuation: Option<&str>,
        max_items: NonZeroU32,
    ) -> Result<LeaseStorePage> {
        let records = self.records.lock().expect("in-memory lease store mutex");
        let Some(ns) = records.get(namespace) else {
            return Ok(LeaseStorePage {
                entries: Vec::new(),
                continuation: None,
            });
        };
        let offset = continuation
            .map(|token| token.parse::<usize>().expect("valid offset token"))
            .unwrap_or(0);
        let limit = max_items.get() as usize;
        let all: Vec<_> = ns.values().cloned().collect();
        let end = (offset + limit).min(all.len());
        let entries = if offset < all.len() {
            all[offset..end].to_vec()
        } else {
            Vec::new()
        };
        let next = (end < all.len()).then(|| end.to_string());
        Ok(LeaseStorePage {
            entries,
            continuation: next,
        })
    }
}

static CONTAINER_SEQ: AtomicU64 = AtomicU64::new(1);
static SHARED_LIVE_CONTAINERS: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();

struct E2eFixture {
    driver: Arc<CosmosDriver>,
    db_name: String,
    monitored_name: String,
    leases_name: String,
    dedicated: bool,
    run_id: u64,
    monitored: ContainerClient,
    lease_container: Option<ContainerClient>,
    in_memory_store: Option<Arc<InMemoryLeaseStore>>,
}

impl E2eFixture {
    fn is_live() -> bool {
        std::env::var("AZURE_COSMOS_CFP_LIVE").as_deref() == Ok("1")
    }

    async fn new(backend: LeaseBackend) -> Result<Self> {
        if Self::is_live() {
            return Self::new_live(backend, false).await;
        }
        Self::new_in_memory(backend).await
    }

    /// Creates a fixture with its own dedicated containers (used by tests that delete a
    /// container or depend on an empty container history).
    async fn new_dedicated(backend: LeaseBackend) -> Result<Self> {
        if Self::is_live() {
            return Self::new_live(backend, true).await;
        }
        Self::new_in_memory(backend).await
    }

    async fn new_in_memory(backend: LeaseBackend) -> Result<Self> {
        let run_id = CONTAINER_SEQ.fetch_add(1, Ordering::SeqCst);
        let endpoint = "https://cfp-e2e.documents.azure.com";
        let config =
            VirtualAccountConfig::new(vec![VirtualRegion::new("East US", endpoint.parse()?)])?
                .with_account_id("cfp-e2e")
                .with_consistency(ConsistencyLevel::Strong);
        let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
        let store = emulator.store();
        let db_name = "cfp-db".to_owned();
        let monitored_name = "monitored".to_owned();
        let leases_name = "leases".to_owned();
        store.create_database(&db_name);
        store.create_container(
            &db_name,
            &monitored_name,
            serde_json::from_value(json!({
                "paths": ["/pk"],
                "kind": "Hash",
                "version": 2
            }))?,
        );
        if matches!(backend, LeaseBackend::CosmosContainer) {
            store.create_container(
                &db_name,
                &leases_name,
                serde_json::from_value(json!({
                    "paths": ["/id"],
                    "kind": "Hash",
                    "version": 2
                }))?,
            );
        }

        let in_memory_store = match backend {
            LeaseBackend::InMemory => Some(InMemoryLeaseStore::new()),
            LeaseBackend::CosmosContainer => None,
        };
        let mut options = DriverOptions::builder(AccountReference::with_account_key(
            endpoint.parse()?,
            "dGVzdGtleQ==",
        ));
        if let Some(provider) = &in_memory_store {
            options = options.with_change_feed_lease_store(provider.clone());
        }
        let driver = emulator
            .runtime_builder()
            .build()
            .await?
            .create_driver(options.build())
            .await?;
        let client = CosmosClient::from(driver.clone());
        let database = client.database_client(&db_name);
        let monitored = database.container_client(&monitored_name, None).await?;
        let lease_container = match backend {
            LeaseBackend::CosmosContainer => {
                Some(database.container_client(&leases_name, None).await?)
            }
            LeaseBackend::InMemory => None,
        };

        Ok(Self {
            driver,
            db_name,
            monitored_name,
            leases_name,
            dedicated: false,
            run_id,
            monitored,
            lease_container,
            in_memory_store,
        })
    }

    async fn new_live(backend: LeaseBackend, dedicated: bool) -> Result<Self> {
        let conn_str = std::env::var("AZURE_COSMOS_CONNECTION_STRING").map_err(|_| {
            CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::BadRequest))
                .with_message(
                    "AZURE_COSMOS_CONNECTION_STRING must be set when AZURE_COSMOS_CFP_LIVE=1",
                )
                .build()
        })?;
        let db_name = std::env::var("AZURE_COSMOS_CFP_LIVE_DB").map_err(|_| {
            CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::BadRequest))
                .with_message("AZURE_COSMOS_CFP_LIVE_DB must be set when AZURE_COSMOS_CFP_LIVE=1")
                .build()
        })?;
        let connection: ConnectionString = conn_str.parse()?;
        let account = AccountReference::with_account_key(
            connection.account_endpoint().parse()?,
            connection.account_key().clone(),
        );
        let in_memory_store = match backend {
            LeaseBackend::InMemory => Some(InMemoryLeaseStore::new()),
            LeaseBackend::CosmosContainer => None,
        };
        let mut options = DriverOptions::builder(account.clone());
        if let Some(provider) = &in_memory_store {
            options = options.with_change_feed_lease_store(provider.clone());
        }
        let runtime = CosmosDriverRuntime::builder().build().await?;
        let driver = runtime.create_driver(options.build()).await?;

        let run_id = CONTAINER_SEQ.fetch_add(1, Ordering::SeqCst);
        let db_ref = DatabaseReference::from_name(account, db_name.clone());

        let (monitored_name, leases_name) = if dedicated {
            let monitored_name = format!("monitored-{run_id}");
            let leases_name = format!("leases-{run_id}");
            create_live_container(&driver, &db_ref, &monitored_name, "/pk").await?;
            if matches!(backend, LeaseBackend::CosmosContainer) {
                create_live_container(&driver, &db_ref, &leases_name, "/id").await?;
            }
            (monitored_name, leases_name)
        } else {
            SHARED_LIVE_CONTAINERS
                .get_or_try_init(|| async {
                    create_live_container(&driver, &db_ref, "monitored-shared", "/pk").await?;
                    create_live_container(&driver, &db_ref, "leases-shared", "/id").await?;
                    Ok::<_, CosmosError>(())
                })
                .await?;
            ("monitored-shared".to_owned(), "leases-shared".to_owned())
        };

        let client = CosmosClient::from(driver.clone());
        let database = client.database_client(&db_name);
        let monitored = database.container_client(&monitored_name, None).await?;
        let lease_container = match backend {
            LeaseBackend::CosmosContainer => {
                Some(database.container_client(&leases_name, None).await?)
            }
            LeaseBackend::InMemory => None,
        };

        Ok(Self {
            driver,
            db_name,
            monitored_name,
            leases_name,
            dedicated,
            run_id,
            monitored,
            lease_container,
            in_memory_store,
        })
    }

    /// Returns a unique workload name scoped to this fixture run so tests can safely share
    /// a single live lease container without colliding on lease namespaces.
    fn workload(&self, base: &str) -> String {
        format!("{base}-{}", self.run_id)
    }

    fn lease_store_options(&self) -> LeaseStoreOptions {
        match &self.lease_container {
            Some(container) => LeaseStoreOptions::CosmosDb {
                lease_container: container.clone(),
            },
            None => LeaseStoreOptions::DriverConfigured,
        }
    }

    async fn create_doc(&self, id: &str, pk: &str) -> Result<()> {
        let doc = TestDoc::new(id, pk);
        self.monitored
            .create_item(pk.to_owned(), id, &doc, None)
            .await?;
        Ok(())
    }

    async fn delete_container(&self, name: &str) -> Result<()> {
        let container_ref = self
            .driver
            .resolve_container(&self.db_name, name, OperationOptions::default())
            .await?;
        self.driver
            .execute_singleton_operation(
                CosmosOperation::delete_container(container_ref),
                OperationOptions::default(),
            )
            .await?;
        Ok(())
    }

    /// Best-effort cleanup of dedicated per-test containers when running live.
    async fn cleanup(&self) {
        if !Self::is_live() || !self.dedicated {
            return;
        }
        let _ = self.delete_container(&self.monitored_name).await;
        if self.lease_container.is_some() {
            let _ = self.delete_container(&self.leases_name).await;
        }
    }

    /// Waits until the processor has persisted its initial `StartFrom::Now` continuation token
    /// (observed via `ChangeFeedEstimator::current_state()` reporting lag `0` on all leases).
    async fn wait_until_primed(&self, mode: ChangeFeedMode, workload_name: &str) -> Result<()> {
        let estimator = ChangeFeedEstimator::new(
            mode,
            self.monitored.clone(),
            self.lease_store_options(),
            workload_name,
        )?;
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Ok(states) = estimator.current_state().await {
                if !states.is_empty() && states.iter().all(|s| s.estimated_lag() == 0) {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Err(CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
            .with_message("timed out waiting for processor baseline checkpoint")
            .build())
    }
}

async fn create_live_container(
    driver: &CosmosDriver,
    db_ref: &DatabaseReference,
    name: &str,
    pk_path: &str,
) -> Result<()> {
    let body = serde_json::to_vec(&json!({
        "id": name,
        "partitionKey": {
            "paths": [pk_path],
            "kind": "Hash",
            "version": 2
        }
    }))?;
    driver
        .execute_singleton_operation(
            CosmosOperation::create_container(db_ref.clone()).with_body(body),
            OperationOptions::default(),
        )
        .await?;
    Ok(())
}

async fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> Result<()> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
        .with_message("timed out waiting for change feed processor condition")
        .build())
}

// ============================================================================
// 1:1 Single-Worker ChangeFeedProcessor E2E Tests (Java & .NET ports)
// ============================================================================

/// 1:1 port of .NET `SmokeTests::WritesTriggerDelegate_WithLeaseContainer`,
/// `SmokeTests::WritesTriggerDelegate_WithInMemoryContainer`, and
/// `DynamicTests::TestWithRunningProcessor`.
///
/// Starts a processor, inserts 100 items into one logical partition, and verifies every
/// item arrives in order with populated `ChangeFeedProcessorContext` metadata.
#[tokio::test]
async fn writes_trigger_handler_in_order() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new(backend).await?;
        let workload = fixture.workload("writes-trigger-handler");
        let pk = format!("writes-{}", fixture.run_id);
        let received = Arc::new(Mutex::new(Vec::<usize>::new()));
        let received_cb = received.clone();

        let processor = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload.clone(),
            "worker-1",
            move |context: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let received_cb = received_cb.clone();
                async move {
                    assert!(
                        !context.lease_token().is_empty(),
                        "lease_token must be populated ({backend:?})"
                    );
                    assert!(
                        !context.diagnostics().to_string().is_empty(),
                        "diagnostics must be populated ({backend:?})"
                    );
                    assert!(
                        context
                            .headers()
                            .request_charge()
                            .is_some_and(|ru| ru.value() > 0.0),
                        "response headers must include positive request_charge ({backend:?})"
                    );
                    assert!(
                        context.headers().etag().is_some(),
                        "response headers must include etag ({backend:?})"
                    );
                    let range = context.feed_range();
                    assert_eq!(
                        format!("{}-{}", range.min_inclusive(), range.max_exclusive()),
                        context.lease_token(),
                        "feed_range bounds must match lease_token ({backend:?})"
                    );
                    let mut guard = received_cb.lock().expect("received mutex");
                    for item in items {
                        let doc = item.current().expect("LatestVersion item has current doc");
                        guard.push(doc.id.parse::<usize>().expect("numeric id"));
                    }
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        processor.start().await?;
        fixture
            .wait_until_primed(ChangeFeedMode::LatestVersion, &workload)
            .await?;
        for id in 0..100 {
            fixture.create_doc(&id.to_string(), &pk).await?;
        }

        wait_until(Duration::from_secs(30), || {
            received.lock().expect("received mutex").len() == 100
        })
        .await?;
        processor.stop().await?;

        let expected: Vec<usize> = (0..100).collect();
        assert_eq!(
            *received.lock().expect("received mutex"),
            expected,
            "items must arrive in write order for {backend:?}"
        );
        fixture.cleanup().await;
    }
    Ok(())
}

/// 1:1 port of .NET `DynamicTests::TestWithRunningProcessor_ImmediateWriteAfterStart`.
///
/// Writes 10 documents immediately after `start().await` returns with no artificial setup
/// delay and verifies all 10 are delivered in order.
#[tokio::test]
async fn immediate_writes_after_start_deliver_all_changes() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new_dedicated(backend).await?;
        let workload = fixture.workload("immediate-writes");
        let received = Arc::new(Mutex::new(Vec::<String>::new()));
        let received_cb = received.clone();
        // Anchor a start time just before `start()` so immediate writes with zero post-start
        // delay are guaranteed to fall after the processor's start boundary even over WAN RTT.
        let start_time = OffsetDateTime::now_utc() - azure_core::time::Duration::seconds(1);

        let processor = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload,
            "worker-1",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let received_cb = received_cb.clone();
                async move {
                    let mut guard = received_cb.lock().expect("received mutex");
                    for item in items {
                        guard.push(item.current().expect("current doc").id.clone());
                    }
                    Ok(())
                }
            },
        )
        .with_start_time(start_time)
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        processor.start().await?;
        // No delay after start(): immediately insert 10 documents.
        for id in 0..10 {
            fixture.create_doc(&id.to_string(), "0").await?;
        }

        wait_until(Duration::from_secs(30), || {
            received.lock().expect("received mutex").len() == 10
        })
        .await?;
        processor.stop().await?;

        let expected: Vec<String> = (0..10).map(|id| id.to_string()).collect();
        assert_eq!(
            *received.lock().expect("received mutex"),
            expected,
            "all immediate writes must deliver in order for {backend:?}"
        );
        fixture.cleanup().await;
    }
    Ok(())
}

/// 1:1 port of .NET `SmokeTests::ExceptionsRetryBatch`.
///
/// Throws an error once on the 2nd batch (`max_item_count = 1`) and verifies the processor
/// replays the failed batch without advancing past it, delivering `[0, 1, 2]` in exact order.
#[tokio::test]
async fn handler_error_retries_batch_and_preserves_order() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new(backend).await?;
        let workload = fixture.workload("retry-batch");
        let pk = format!("retry-{}", fixture.run_id);
        let received = Arc::new(Mutex::new(Vec::<usize>::new()));
        let failed_once = Arc::new(AtomicBool::new(false));
        let received_cb = received.clone();
        let failed_once_cb = failed_once.clone();

        let processor = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload.clone(),
            "worker-1",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let received_cb = received_cb.clone();
                let failed_once_cb = failed_once_cb.clone();
                async move {
                    let mut guard = received_cb.lock().expect("received mutex");
                    if guard.len() == 1 && !failed_once_cb.swap(true, Ordering::SeqCst) {
                        return Err(CosmosError::builder()
                            .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                            .with_message("injected handler failure to trigger batch retry")
                            .build());
                    }
                    for item in items {
                        guard.push(
                            item.current()
                                .expect("current doc")
                                .id
                                .parse::<usize>()
                                .expect("numeric id"),
                        );
                    }
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_max_item_count(MaxItemCountHint::Limit(NonZeroU32::new(1).unwrap()))
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        processor.start().await?;
        fixture
            .wait_until_primed(ChangeFeedMode::LatestVersion, &workload)
            .await?;
        for id in 0..3 {
            fixture.create_doc(&id.to_string(), &pk).await?;
        }

        wait_until(Duration::from_secs(30), || {
            received.lock().expect("received mutex").len() == 3
        })
        .await?;
        processor.stop().await?;

        assert!(failed_once.load(Ordering::SeqCst));
        assert_eq!(
            *received.lock().expect("received mutex"),
            vec![0, 1, 2],
            "failed batch must retry in order for {backend:?}"
        );
        fixture.cleanup().await;
    }
    Ok(())
}

/// 1:1 port of .NET `SmokeTests::NotExistentLeaseContainer`.
///
/// Verifies `start()` fails with `404 NotFound` when the configured Cosmos lease container
/// does not exist.
#[tokio::test]
async fn non_existent_lease_container_fails_start_with_not_found() -> Result<()> {
    let fixture = E2eFixture::new_dedicated(LeaseBackend::CosmosContainer).await?;
    let lease_container = fixture
        .lease_container
        .clone()
        .expect("cosmos lease container");
    // Delete the lease container after constructing its ContainerClient so `start()` encounters 404.
    fixture.delete_container(&fixture.leases_name).await?;

    let processor = ChangeFeedProcessorBuilder::new(
        ChangeFeedMode::LatestVersion,
        fixture.monitored.clone(),
        LeaseStoreOptions::CosmosDb { lease_container },
        "missing-lease-container",
        "worker-1",
        |_ctx: ChangeFeedProcessorContext, _items: Vec<ChangeFeedItem<TestDoc>>| async { Ok(()) },
    )
    .build()?;

    let error = processor
        .start()
        .await
        .expect_err("start must fail when lease container does not exist");
    assert_eq!(error.status().status_code(), StatusCode::NotFound);
    fixture.cleanup().await;
    Ok(())
}

/// 1:1 port of Java `CustomerWorkflowChangeFeedProcessorTest::latestVersionProcessorRestartResumesFromLeasesWorkflow`.
///
/// Runs processor 1 to consume initial writes, stops it, writes a new item, then starts
/// processor 2 with the same workload name and verifies only the post-stop write is delivered
/// (no replay of already-checkpointed items).
#[tokio::test]
async fn restart_with_same_workload_name_resumes_without_replay() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new(backend).await?;
        let workload = fixture.workload("resume-workflow");
        let pk = format!("resume-{}", fixture.run_id);
        let wave1 = Arc::new(Mutex::new(Vec::<String>::new()));
        let wave1_cb = wave1.clone();

        let processor1 = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload.clone(),
            "worker-1",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let wave1_cb = wave1_cb.clone();
                async move {
                    let mut guard = wave1_cb.lock().expect("wave1 mutex");
                    for item in items {
                        guard.push(item.current().expect("current doc").id.clone());
                    }
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        processor1.start().await?;
        fixture
            .wait_until_primed(ChangeFeedMode::LatestVersion, &workload)
            .await?;
        fixture.create_doc("cfp-initial-1", &pk).await?;
        fixture.create_doc("cfp-initial-2", &pk).await?;
        wait_until(Duration::from_secs(30), || {
            wave1.lock().expect("wave1 mutex").len() == 2
        })
        .await?;
        processor1.stop().await?;
        assert!(!processor1.is_started());

        // Write a new document while stopped, then start a second processor with the same workload.
        fixture.create_doc("cfp-restart", &pk).await?;

        let wave2 = Arc::new(Mutex::new(Vec::<String>::new()));
        let wave2_cb = wave2.clone();
        let processor2 = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload,
            "worker-2",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let wave2_cb = wave2_cb.clone();
                async move {
                    let mut guard = wave2_cb.lock().expect("wave2 mutex");
                    for item in items {
                        guard.push(item.current().expect("current doc").id.clone());
                    }
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        processor2.start().await?;
        wait_until(Duration::from_secs(10), || {
            !wave2.lock().expect("wave2 mutex").is_empty()
        })
        .await?;
        processor2.stop().await?;

        assert_eq!(
            *wave2.lock().expect("wave2 mutex"),
            vec!["cfp-restart".to_owned()],
            "restarted processor must resume without replaying wave 1 for {backend:?}"
        );
        fixture.cleanup().await;
    }
    Ok(())
}

/// 1:1 port of Java `CustomerWorkflowChangeFeedProcessorTest::latestVersionProcessorWithNewLeasePrefixReprocessesFromBeginningWorkflow`
/// (adapted to Rust CFP's `StartFrom::Now` contract: distinct workload names maintain fully
/// independent lease namespaces inside the same shared lease store).
#[tokio::test]
async fn different_workload_names_isolate_leases_in_shared_lease_store() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new(backend).await?;
        let workload_a = fixture.workload("workload-alpha");
        let workload_b = fixture.workload("workload-beta");
        let pk = format!("iso-{}", fixture.run_id);
        let seen_a = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_b = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_a_cb = seen_a.clone();
        let seen_b_cb = seen_b.clone();

        let processor_a = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload_a.clone(),
            "worker-a",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let seen_a_cb = seen_a_cb.clone();
                async move {
                    let mut guard = seen_a_cb.lock().expect("seen_a mutex");
                    for item in items {
                        guard.push(item.current().expect("current doc").id.clone());
                    }
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        let processor_b = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload_b.clone(),
            "worker-b",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let seen_b_cb = seen_b_cb.clone();
                async move {
                    let mut guard = seen_b_cb.lock().expect("seen_b mutex");
                    for item in items {
                        guard.push(item.current().expect("current doc").id.clone());
                    }
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        processor_a.start().await?;
        processor_b.start().await?;
        fixture
            .wait_until_primed(ChangeFeedMode::LatestVersion, &workload_a)
            .await?;
        fixture
            .wait_until_primed(ChangeFeedMode::LatestVersion, &workload_b)
            .await?;

        fixture.create_doc("doc-1", &pk).await?;
        fixture.create_doc("doc-2", &pk).await?;

        wait_until(Duration::from_secs(30), || {
            seen_a.lock().expect("seen_a mutex").len() == 2
                && seen_b.lock().expect("seen_b mutex").len() == 2
        })
        .await?;

        processor_a.stop().await?;
        processor_b.stop().await?;

        let expected = vec!["doc-1".to_owned(), "doc-2".to_owned()];
        assert_eq!(*seen_a.lock().expect("seen_a mutex"), expected);
        assert_eq!(*seen_b.lock().expect("seen_b mutex"), expected);
        fixture.cleanup().await;
    }
    Ok(())
}

/// 1:1 port of Java `IncrementalChangeFeedProcessorTest::readFeedDocuments_pollDelay`.
///
/// Configures `max_item_count = 1` with a long `feed_poll_delay` (10s) and verifies that
/// consecutive non-empty pages drain immediately without sleeping `feed_poll_delay` in between.
#[tokio::test]
async fn backlog_drains_without_waiting_poll_delay_between_nonempty_pages() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new(backend).await?;
        let workload = fixture.workload("poll-delay-drain");
        let pk = format!("delay-{}", fixture.run_id);
        let poll_delay = Duration::from_secs(10);

        // Prime a baseline checkpoint first so all 3 backlog docs sit waiting together.
        let primer_seen = Arc::new(AtomicBool::new(false));
        let primer_seen_cb = primer_seen.clone();
        let primer = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload.clone(),
            "primer",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let primer_seen_cb = primer_seen_cb.clone();
                async move {
                    if !items.is_empty() {
                        primer_seen_cb.store(true, Ordering::SeqCst);
                    }
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(20))
        .build()?;
        primer.start().await?;
        fixture
            .wait_until_primed(ChangeFeedMode::LatestVersion, &workload)
            .await?;
        fixture.create_doc("seed", &pk).await?;
        wait_until(Duration::from_secs(30), || {
            primer_seen.load(Ordering::SeqCst)
        })
        .await?;
        primer.stop().await?;

        // Write 3 backlog items while stopped so restarting with max_item_count=1 requires 3 pages.
        for id in 0..3 {
            fixture.create_doc(&format!("backlog-{id}"), &pk).await?;
        }

        let invoke_times = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let invoke_times_cb = invoke_times.clone();
        let processor = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload,
            "worker-1",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let invoke_times_cb = invoke_times_cb.clone();
                async move {
                    if !items.is_empty() {
                        invoke_times_cb
                            .lock()
                            .expect("invoke_times mutex")
                            .push(Instant::now());
                    }
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_max_item_count(MaxItemCountHint::Limit(NonZeroU32::new(1).unwrap()))
        .with_feed_poll_delay(poll_delay)
        .build()?;

        processor.start().await?;
        wait_until(Duration::from_secs(5), || {
            invoke_times.lock().expect("invoke_times mutex").len() == 3
        })
        .await?;
        processor.stop().await?;

        {
            let times = invoke_times.lock().expect("invoke_times mutex");
            assert_eq!(times.len(), 3);
            for pair in times.windows(2) {
                let gap = pair[1].saturating_duration_since(pair[0]);
                assert!(
                    gap < poll_delay,
                    "non-empty pages must not wait feed_poll_delay ({poll_delay:?}), got {gap:?} ({backend:?})"
                );
            }
        }
        fixture.cleanup().await;
    }
    Ok(())
}

/// 1:1 port of .NET `AllVersionsAndDeletes/BuilderTests::TestAllVersionsAndDeletesProcessor_ColdStart_DoesNotFail`
/// (regression for #5846) and Java `FullFidelityChangeFeedProcessorTest::fullFidelityChangeFeedProcessorStartFromNow`.
///
/// Verifies an `AllVersionsAndDeletes` processor started cold (empty lease store, no
/// `with_start_time`) delivers an inserted document without error.
#[tokio::test]
async fn avad_cold_start_delivers_inserted_document() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new(backend).await?;
        let workload = fixture.workload("avad-cold-start");
        let pk = format!("avad-{}", fixture.run_id);
        let delivered = Arc::new(Mutex::new(Vec::<String>::new()));
        let delivered_cb = delivered.clone();

        let processor = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::AllVersionsAndDeletes,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload.clone(),
            "worker-1",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let delivered_cb = delivered_cb.clone();
                async move {
                    let mut guard = delivered_cb.lock().expect("delivered mutex");
                    for item in items {
                        if let Some(doc) = item.current() {
                            guard.push(doc.id.clone());
                        }
                    }
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        processor.start().await?;
        fixture
            .wait_until_primed(ChangeFeedMode::AllVersionsAndDeletes, &workload)
            .await?;
        fixture.create_doc("avad-1", &pk).await?;

        wait_until(Duration::from_secs(30), || {
            delivered.lock().expect("delivered mutex").len() == 1
        })
        .await?;
        processor.stop().await?;

        assert_eq!(
            *delivered.lock().expect("delivered mutex"),
            vec!["avad-1".to_owned()],
            "AVAD cold start must deliver inserted doc for {backend:?}"
        );
        fixture.cleanup().await;
    }
    Ok(())
}

/// 1:1 port of .NET `AllVersionsAndDeletes/BuilderTests::WhenLatestVersionSwitchToAllVersionsAndDeletesExpectsAexceptionTestAsync`
/// and `WhenAllVersionsAndDeletesSwitchToLatestVersionExpectsAexceptionTestAsync` (and Java
/// `FullFidelityChangeFeedProcessorTest` mode-switch checks).
///
/// Verifies switching `ChangeFeedMode` on an existing workload fails closed during `start()`.
#[tokio::test]
async fn mode_switch_on_same_workload_fails_closed() -> Result<()> {
    for backend in BOTH_BACKENDS {
        for (initial_mode, switched_mode) in [
            (
                ChangeFeedMode::LatestVersion,
                ChangeFeedMode::AllVersionsAndDeletes,
            ),
            (
                ChangeFeedMode::AllVersionsAndDeletes,
                ChangeFeedMode::LatestVersion,
            ),
        ] {
            let fixture = E2eFixture::new(backend).await?;
            let workload = fixture.workload("mode-switch-workload");
            let first = ChangeFeedProcessorBuilder::new(
                initial_mode,
                fixture.monitored.clone(),
                fixture.lease_store_options(),
                workload.clone(),
                "worker-1",
                |_ctx: ChangeFeedProcessorContext, _items: Vec<ChangeFeedItem<TestDoc>>| async {
                    Ok(())
                },
            )
            .build()?;
            first.start().await?;
            first.stop().await?;

            let switched = ChangeFeedProcessorBuilder::new(
                switched_mode,
                fixture.monitored.clone(),
                fixture.lease_store_options(),
                workload,
                "worker-2",
                |_ctx: ChangeFeedProcessorContext, _items: Vec<ChangeFeedItem<TestDoc>>| async {
                    Ok(())
                },
            )
            .build()?;

            let error = switched.start().await.expect_err(&format!(
                "switching {initial_mode:?} -> {switched_mode:?} must fail closed ({backend:?})"
            ));
            assert!(
                matches!(
                    error.status().status_code(),
                    StatusCode::BadRequest | StatusCode::Conflict
                ),
                "unexpected status for mode switch: {error}"
            );
            fixture.cleanup().await;
        }
    }
    Ok(())
}

// ============================================================================
// 1:1 ChangeFeedEstimator E2E Tests (.NET `EstimatorTests.cs` ports)
// ============================================================================

/// 1:1 port of .NET `EstimatorTests::WhenNoLeasesExist_Pull`.
///
/// Before any processor initializes leases for a workload, `current_state()` returns an
/// empty list and `estimated_lag()` returns `0`.
#[tokio::test]
async fn estimator_when_no_leases_exist_returns_empty_and_zero_lag() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new(backend).await?;
        let workload = fixture.workload("uninitialized-workload");
        let estimator = ChangeFeedEstimator::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload,
        )?;

        let state: Vec<ChangeFeedProcessorState> = estimator.current_state().await?;
        assert!(
            state.is_empty(),
            "expected no lease state before bootstrap ({backend:?})"
        );
        assert_eq!(estimator.estimated_lag().await?, 0);
        fixture.cleanup().await;
    }
    Ok(())
}

/// 1:1 port of .NET `EstimatorTests::StartAsync_ShouldThrowIfContainerDoesNotExist`.
///
/// Verifies `ChangeFeedEstimator::current_state()` returns `404 NotFound` when the
/// monitored container does not exist.
#[tokio::test]
async fn estimator_fails_with_not_found_for_nonexistent_monitored_container() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new_dedicated(backend).await?;
        let workload = fixture.workload("missing-monitored");
        let estimator = ChangeFeedEstimator::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload,
        )?;

        fixture.delete_container(&fixture.monitored_name).await?;

        let error = estimator
            .current_state()
            .await
            .expect_err("estimator must fail when monitored container is missing");
        assert_eq!(
            error.status().status_code(),
            StatusCode::NotFound,
            "expected 404 NotFound for {backend:?}"
        );
        fixture.cleanup().await;
    }
    Ok(())
}

/// 1:1 port of .NET `EstimatorTests::WhenLeasesHaveContinuationTokenNullReturnSentinel_Pull`.
///
/// When leases exist in the lease store with `continuation_token: None` (uncheckpointed
/// leases on a fresh deployment), each lease reports sentinel lag `1` so autoscalers wake up.
#[tokio::test]
async fn estimator_uncheckpointed_leases_return_sentinel_lag_of_one() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new(backend).await?;
        let workload = fixture.workload("uncheckpointed-sentinel");

        // Bootstrap and release leases via the driver processor without calling `next_batch()`
        // so persisted leases keep `continuation_token == None`.
        let monitored_ref = fixture
            .driver
            .resolve_container(
                &fixture.db_name,
                &fixture.monitored_name,
                OperationOptions::default(),
            )
            .await?;
        let lease_target = match backend {
            LeaseBackend::CosmosContainer => {
                let lease_ref = fixture
                    .driver
                    .resolve_container(
                        &fixture.db_name,
                        &fixture.leases_name,
                        OperationOptions::default(),
                    )
                    .await?;
                ChangeFeedLeaseStoreTarget::Cosmos(Arc::new(CosmosLeaseStore::new(
                    fixture.driver.clone(),
                    lease_ref,
                )))
            }
            LeaseBackend::InMemory => ChangeFeedLeaseStoreTarget::Custom(
                fixture
                    .in_memory_store
                    .clone()
                    .expect("in-memory lease store"),
            ),
        };
        let driver_processor = DriverChangeFeedProcessor::configure(
            fixture.driver.clone(),
            monitored_ref,
            lease_target,
            ChangeFeedStartOptions {
                bootstrap: BootstrapOptions {
                    workload_name: workload.clone(),
                    worker_name: "bootstrapper".into(),
                    feed_mode: azure_data_cosmos_driver::models::ChangeFeedMode::LatestVersion,
                    bootstrap_timeout: Duration::from_secs(30),
                    verify_lease_coverage: false,
                },
                processing: ChangeFeedProcessingOptions {
                    start: ChangeFeedStartFrom::Now,
                    max_item_count: MaxItemCountHint::Limit(NonZeroU32::new(100).unwrap()),
                    idle_delay: Duration::from_secs(5),
                },
            },
        )?;
        driver_processor.start().await?;
        driver_processor.stop().await?;

        let estimator = ChangeFeedEstimator::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload,
        )?;

        let states = estimator.current_state().await?;
        assert!(
            !states.is_empty(),
            "bootstrapped workload must have leases ({backend:?})"
        );
        assert!(
            states.iter().all(|state| state.estimated_lag() == 1),
            "every uncheckpointed lease must report sentinel lag 1 ({backend:?}): {states:?}"
        );
        assert_eq!(estimator.estimated_lag().await?, states.len() as u64);
        fixture.cleanup().await;
    }
    Ok(())
}

/// 1:1 port of .NET `EstimatorTests::CountPendingDocuments_Pull`.
///
/// Processes 10 documents and checkpoints, verifies lag drops to `0`, inserts 10 more
/// documents while the processor is stopped, verifies `estimated_lag() == 10`, then restarts
/// the processor to drain them and verifies lag returns to `0`.
#[tokio::test]
async fn estimator_counts_pending_documents_after_checkpoint() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new(backend).await?;
        let workload = fixture.workload("count-pending");
        let pk = format!("est-{}", fixture.run_id);
        let wave1_count = Arc::new(AtomicU64::new(0));
        let wave1_cb = wave1_count.clone();

        let processor = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload.clone(),
            "worker-1",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let wave1_cb = wave1_cb.clone();
                async move {
                    wave1_cb.fetch_add(items.len() as u64, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        processor.start().await?;
        fixture
            .wait_until_primed(ChangeFeedMode::LatestVersion, &workload)
            .await?;
        for id in 0..10 {
            fixture.create_doc(&id.to_string(), &pk).await?;
        }
        wait_until(Duration::from_secs(30), || {
            wave1_count.load(Ordering::SeqCst) == 10
        })
        .await?;
        processor.stop().await?;

        let estimator = ChangeFeedEstimator::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload.clone(),
        )?;

        // Caught up after processing wave 1.
        assert_eq!(
            estimator.estimated_lag().await?,
            0,
            "lag must be 0 when caught up ({backend:?})"
        );

        // Insert 10 more documents while stopped.
        for id in 10..20 {
            fixture.create_doc(&id.to_string(), &pk).await?;
        }

        let states = estimator.current_state().await?;
        assert!(!states.is_empty());
        assert!(
            states.iter().all(|s| !s.lease_token().is_empty()),
            "every state entry must include its lease token"
        );
        let pending_lag = estimator.estimated_lag().await?;
        if E2eFixture::is_live() {
            // On live multi-write / continuous-backup Cosmos DB accounts, LSN is a partition
            // log counter that may include internal system/replication ticks alongside the 10
            // user writes, so `estimated_lag` is a lower-bounded estimate (>= 10).
            assert!(
                pending_lag >= 10,
                "live estimator must report at least 10 pending changes, got {pending_lag} ({backend:?})"
            );
        } else {
            assert_eq!(
                pending_lag, 10,
                "estimator must report exactly 10 pending documents ({backend:?})"
            );
        }

        // Restart processor, drain the 10 pending docs, and verify lag returns to 0.
        let wave2_count = Arc::new(AtomicU64::new(0));
        let wave2_cb = wave2_count.clone();
        let restarted = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload,
            "worker-2",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let wave2_cb = wave2_cb.clone();
                async move {
                    wave2_cb.fetch_add(items.len() as u64, Ordering::SeqCst);
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;
        restarted.start().await?;
        wait_until(Duration::from_secs(30), || {
            wave2_count.load(Ordering::SeqCst) == 10
        })
        .await?;
        restarted.stop().await?;

        assert_eq!(
            estimator.estimated_lag().await?,
            0,
            "lag must return to 0 after draining wave 2 ({backend:?})"
        );
        fixture.cleanup().await;
    }
    Ok(())
}

/// 1:1 port of Java `IncrementalChangeFeedProcessorTest` with `setStartFromBeginning(true)`:
///
/// Documents written before CFP starts are delivered when `with_start_from_beginning()` is
/// configured for `LatestVersion`, and restarting the same workload resumes from the saved
/// checkpoint without replaying earlier documents.
#[tokio::test]
async fn start_from_beginning_delivers_preexisting_documents() -> Result<()> {
    for backend in [LeaseBackend::InMemory, LeaseBackend::CosmosContainer] {
        let fixture = E2eFixture::new_dedicated(backend).await?;
        let workload = fixture.workload("beginning");

        // Write 3 documents BEFORE starting the processor.
        for id in ["pre-1", "pre-2", "pre-3"] {
            fixture.create_doc(id, "p-pre").await?;
        }

        let delivered = Arc::new(Mutex::new(Vec::<String>::new()));
        let delivered_cb = delivered.clone();
        let processor = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            &workload,
            "worker-1",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let delivered_cb = delivered_cb.clone();
                async move {
                    let mut guard = delivered_cb.lock().expect("delivered mutex");
                    for item in items {
                        if let Some(doc) = item.current() {
                            guard.push(doc.id.clone());
                        }
                    }
                    Ok(())
                }
            },
        )
        .with_start_from_beginning()
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        processor.start().await?;
        wait_until(Duration::from_secs(30), || {
            delivered.lock().expect("delivered mutex").len() == 3
        })
        .await?;
        processor.stop().await?;

        assert_eq!(
            *delivered.lock().expect("delivered mutex"),
            vec!["pre-1", "pre-2", "pre-3"],
            "with_start_from_beginning must deliver pre-existing documents in order ({backend:?})"
        );

        // Restart with the same workload and `with_start_from_beginning()`: saved checkpoint
        // must take precedence so pre-existing documents are not replayed.
        let post_restart = Arc::new(Mutex::new(Vec::<String>::new()));
        let post_restart_cb = post_restart.clone();
        let restarted = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            &workload,
            "worker-2",
            move |_ctx: ChangeFeedProcessorContext, items: Vec<ChangeFeedItem<TestDoc>>| {
                let post_restart_cb = post_restart_cb.clone();
                async move {
                    let mut guard = post_restart_cb.lock().expect("post_restart mutex");
                    for item in items {
                        if let Some(doc) = item.current() {
                            guard.push(doc.id.clone());
                        }
                    }
                    Ok(())
                }
            },
        )
        .with_start_from_beginning()
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::Eager)
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        restarted.start().await?;
        fixture.create_doc("post-4", "p-pre").await?;
        wait_until(Duration::from_secs(30), || {
            post_restart
                .lock()
                .expect("post_restart mutex")
                .iter()
                .any(|id| id == "post-4")
        })
        .await?;
        restarted.stop().await?;

        assert_eq!(
            *post_restart.lock().expect("post_restart mutex"),
            vec!["post-4"],
            "saved checkpoint must take precedence over with_start_from_beginning on restart ({backend:?})"
        );

        fixture.cleanup().await;
    }
    Ok(())
}

/// Verifies the default `Deferred` checkpoint policy delivers changes, flushes pending
/// progress durably on `stop()`, and resumes without replaying already-processed documents.
#[tokio::test]
async fn deferred_policy_flushes_on_stop_and_resumes_without_replay() -> Result<()> {
    for backend in BOTH_BACKENDS {
        let fixture = E2eFixture::new(backend).await?;
        let workload = fixture.workload("deferred-flush-resume");
        let pk = format!("def-{}", fixture.run_id);
        let first_run = Arc::new(Mutex::new(Vec::<String>::new()));
        let first_cb = first_run.clone();

        let processor = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload.clone(),
            "worker-1",
            move |_ctx, items: Vec<ChangeFeedItem<TestDoc>>| {
                let first_cb = first_cb.clone();
                async move {
                    let mut guard = first_cb.lock().expect("first_run mutex");
                    for item in items {
                        if let Some(doc) = item.current() {
                            guard.push(doc.id.clone());
                        }
                    }
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::deferred())
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        processor.start().await?;
        fixture
            .wait_until_primed(ChangeFeedMode::LatestVersion, &workload)
            .await?;
        for id in ["d1", "d2", "d3"] {
            fixture.create_doc(id, &pk).await?;
        }
        wait_until(Duration::from_secs(30), || {
            first_run.lock().expect("first_run mutex").len() == 3
        })
        .await?;
        processor.stop().await?;
        assert_eq!(
            *first_run.lock().expect("first_run mutex"),
            vec!["d1", "d2", "d3"]
        );

        let second_run = Arc::new(Mutex::new(Vec::<String>::new()));
        let second_cb = second_run.clone();
        let restarted = ChangeFeedProcessorBuilder::new(
            ChangeFeedMode::LatestVersion,
            fixture.monitored.clone(),
            fixture.lease_store_options(),
            workload.clone(),
            "worker-2",
            move |_ctx, items: Vec<ChangeFeedItem<TestDoc>>| {
                let second_cb = second_cb.clone();
                async move {
                    let mut guard = second_cb.lock().expect("second_run mutex");
                    for item in items {
                        if let Some(doc) = item.current() {
                            guard.push(doc.id.clone());
                        }
                    }
                    Ok(())
                }
            },
        )
        .with_checkpoint_policy(ChangeFeedCheckpointPolicy::deferred())
        .with_feed_poll_delay(Duration::from_millis(25))
        .build()?;

        restarted.start().await?;
        fixture.create_doc("d4", &pk).await?;
        wait_until(Duration::from_secs(30), || {
            second_run
                .lock()
                .expect("second_run mutex")
                .iter()
                .any(|id| id == "d4")
        })
        .await?;
        restarted.stop().await?;

        assert_eq!(
            *second_run.lock().expect("second_run mutex"),
            vec!["d4"],
            "Deferred stop() must flush pending progress so restart does not replay ({backend:?})"
        );
        fixture.cleanup().await;
    }
    Ok(())
}
