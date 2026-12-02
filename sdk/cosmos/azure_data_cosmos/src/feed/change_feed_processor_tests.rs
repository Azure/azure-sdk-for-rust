// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md

use std::{
    collections::HashMap,
    future::{poll_fn, Future},
    num::{NonZeroU32, NonZeroUsize},
    pin::Pin,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    task::Poll,
    time::Duration,
};

use async_trait::async_trait;
use azure_core::{
    credentials::Secret,
    http::{headers::HeaderName, Context, Method, Request, StatusCode},
    time::OffsetDateTime,
};
use azure_data_cosmos_driver::{
    change_feed::{
        self as driver,
        initialization::{
            test_support::InitializationTestContext, WorkloadFeedMode,
            WorkloadInitializationOptions,
        },
        ChangeFeedLeaseStore, CosmosLeaseStore, LeaseStoreEntry, LeaseStoreErrorClassification,
        LeaseStoreMutation, LeaseStorePage, LeaseStoreRetryDisposition, LeaseStoreWriteOutcome,
    },
    in_memory_emulator::{
        ConsistencyLevel, InMemoryEmulatorHttpClient, ReplicationConfig, RequestObserver,
        VirtualAccountConfig, VirtualRegion, WriteMode,
    },
    models::{
        effective_partition_key::EffectivePartitionKey, partition_key_range::PartitionKeyRange,
        ConnectionString,
    },
};
use futures::{channel::oneshot, join};
use serde_json::{json, Value};

#[cfg(feature = "fault_injection")]
use crate::fault_injection::FaultInjectionRule;
use crate::{
    diagnostics::{CosmosOperationContext, DiagnosticsContext, DiagnosticsHandler},
    feed::{ChangeFeedProcessorBuilder, ChangeFeedProcessorContext},
    models::{ChangeFeedItem, TimeToLive},
    options::{ChangeFeedMode, LeaseStoreOptions, OperationOptions, Region},
    AccountReference, ContainerClient, CosmosClientBuilder, CosmosError, CosmosRuntimeBuilder,
    CosmosStatus, Result, RoutingStrategy,
};

#[cfg(feature = "fault_injection")]
mod deferred;
#[cfg(feature = "fault_injection")]
mod diagnostics;
mod initialization;
mod ownership;
#[cfg(feature = "fault_injection")]
mod processing;
#[cfg(feature = "fault_injection")]
mod shutdown;
#[cfg(feature = "fault_injection")]
mod timestamp;
#[cfg(feature = "fault_injection")]
mod topology;

type MapState = Arc<Mutex<HashMap<(String, String), LeaseStoreEntry>>>;

#[derive(Default)]
struct MapBacking {
    records: MapState,
    next_version: AtomicU64,
}

struct MapStore(Arc<MapBacking>);

impl MapStore {
    fn version(&self) -> String {
        self.0
            .next_version
            .fetch_add(1, Ordering::SeqCst)
            .to_string()
    }
}

#[async_trait]
impl ChangeFeedLeaseStore for MapStore {
    fn classify_error(&self, _: &CosmosError) -> LeaseStoreErrorClassification {
        LeaseStoreErrorClassification {
            retry_disposition: LeaseStoreRetryDisposition::NonRetryable,
            write_outcome: LeaseStoreWriteOutcome::Unknown,
        }
    }

    async fn read(&self, namespace: &str, id: &str) -> Result<Option<LeaseStoreEntry>> {
        Ok(self
            .0
            .records
            .lock()
            .unwrap()
            .get(&(namespace.into(), id.into()))
            .cloned())
    }
    async fn list(
        &self,
        namespace: &str,
        continuation: Option<&str>,
        limit: NonZeroU32,
    ) -> Result<LeaseStorePage> {
        let mut entries: Vec<_> = self
            .0
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|((ns, id), _)| {
                ns == namespace && continuation.is_none_or(|last| id.as_str() > last)
            })
            .map(|(_, entry)| entry.clone())
            .collect();
        entries.sort_by(|a, b| a.id.cmp(&b.id));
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
        namespace: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let mut records = self.0.records.lock().unwrap();
        let key = (namespace.into(), id.into());
        if records.contains_key(&key) {
            return Ok(LeaseStoreMutation::AlreadyExists);
        }
        let version = self.version();
        records.insert(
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
        namespace: &str,
        id: &str,
        expected_version: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let mut records = self.0.records.lock().unwrap();
        let Some(entry) = records.get_mut(&(namespace.into(), id.into())) else {
            return Ok(LeaseStoreMutation::NotFound);
        };
        if entry.version != expected_version {
            return Ok(LeaseStoreMutation::VersionMismatch);
        }
        entry.payload = payload;
        entry.version = self.version();
        Ok(LeaseStoreMutation::Applied(entry.version.clone()))
    }
    async fn delete(
        &self,
        namespace: &str,
        id: &str,
        expected_version: &str,
    ) -> Result<LeaseStoreMutation<()>> {
        let mut records = self.0.records.lock().unwrap();
        let key = (namespace.into(), id.into());
        let Some(entry) = records.get(&key) else {
            return Ok(LeaseStoreMutation::NotFound);
        };
        if entry.version != expected_version {
            return Ok(LeaseStoreMutation::VersionMismatch);
        }
        records.remove(&key);
        Ok(LeaseStoreMutation::Applied(()))
    }
}

#[derive(Default, Debug)]
struct Observer {
    polls: AtomicUsize,
    observed_polls: Mutex<Vec<String>>,
    item_requests: Mutex<Vec<ObservedRequest>>,
}

#[derive(Clone, Debug)]
struct ObservedRequest {
    method: Method,
    host: String,
    query: bool,
    read_strategy: Option<String>,
    consistency: Option<String>,
    if_match: Option<String>,
}

impl DiagnosticsHandler for Observer {
    fn handle(&self, _diagnostics: &DiagnosticsContext, context: &Context<'_>) {
        let Some(operation) = context.value::<CosmosOperationContext>() else {
            return;
        };
        if operation.operation_name() == Some("query_change_feed") {
            self.polls.fetch_add(1, Ordering::SeqCst);
        }
    }
}

impl RequestObserver for Observer {
    fn on_request(&self, request: &Request) {
        if request.url().path().ends_with("/docs")
            && request
                .headers()
                .get_optional_str(&HeaderName::from_static("a-im"))
                .is_some()
        {
            self.polls.fetch_add(1, Ordering::SeqCst);
            self.observed_polls.lock().unwrap().push(format!(
                "{:?} {} {:?}",
                request.method(),
                request.url(),
                request
                    .headers()
                    .get_optional_str(&HeaderName::from_static("a-im"))
            ));
        }
        if request.url().path().contains("/docs") {
            let header = |name| {
                request
                    .headers()
                    .get_optional_str(&HeaderName::from_static(name))
                    .map(str::to_owned)
            };
            self.item_requests.lock().unwrap().push(ObservedRequest {
                method: request.method(),
                host: request.url().host_str().unwrap().into(),
                query: header("x-ms-documentdb-isquery").is_some(),
                read_strategy: header("x-ms-cosmos-read-consistency-strategy"),
                consistency: header("x-ms-consistency-level"),
                if_match: header("if-match"),
            });
        }
    }
}

enum Backend {
    Map(Arc<MapBacking>),
    Cosmos(ContainerClient),
}

struct Setup {
    backend: Backend,
    source: ContainerClient,
    observer: Arc<Observer>,
    emulator: Option<Arc<InMemoryEmulatorHttpClient>>,
}

impl Setup {
    async fn new(cosmos: bool) -> Result<Self> {
        Self::with_faults(
            cosmos,
            #[cfg(feature = "fault_injection")]
            Vec::new(),
        )
        .await
    }

    async fn with_faults(
        cosmos: bool,
        #[cfg(feature = "fault_injection")] rules: Vec<Arc<FaultInjectionRule>>,
    ) -> Result<Self> {
        Self::configured(
            cosmos,
            ConsistencyLevel::Strong,
            WriteMode::Single,
            OperationOptions::default(),
            #[cfg(feature = "fault_injection")]
            rules,
        )
        .await
    }

    async fn configured(
        cosmos: bool,
        consistency: ConsistencyLevel,
        write_mode: WriteMode,
        operation: OperationOptions,
        #[cfg(feature = "fault_injection")] rules: Vec<Arc<FaultInjectionRule>>,
    ) -> Result<Self> {
        match std::env::var("AZURE_COSMOS_CFP_LIVE").as_deref() {
            Ok("1") if cosmos => {
                return Self::live(
                    #[cfg(feature = "fault_injection")]
                    rules,
                )
                .await
            }
            Ok("1" | "0") | Err(std::env::VarError::NotPresent) => {}
            _ => return Err(test_error("AZURE_COSMOS_CFP_LIVE must be 0 or 1")),
        }
        let endpoint = "https://emulator-account.documents.azure.com";
        let config = VirtualAccountConfig::new(vec![
            VirtualRegion::new("East US", endpoint.parse()?),
            VirtualRegion::new(
                "West US",
                "https://emulator-account-westus.documents.azure.com".parse()?,
            ),
        ])?
        .with_consistency(consistency)
        .with_replication_config(ReplicationConfig::immediate())
        .with_write_mode(write_mode);
        let observer = Arc::new(Observer::default());
        let emulator = Arc::new(
            InMemoryEmulatorHttpClient::new(config).with_request_observer(observer.clone()),
        );
        emulator.store().create_database("cfp-init");
        for name in ["source", "leases"] {
            emulator.store().create_container(
                "cfp-init",
                name,
                serde_json::from_value(json!({"paths":["/id"],"kind":"Hash","version":2}))?,
            );
        }
        #[cfg(feature = "fault_injection")]
        let runtime_builder = emulator.runtime_builder_with_fault_rules(rules);
        #[cfg(not(feature = "fault_injection"))]
        let runtime_builder = emulator.runtime_builder();
        let client = CosmosClientBuilder::new()
            .with_runtime(CosmosRuntimeBuilder::from(runtime_builder).build().await?)
            .with_default_operation_options(operation)
            .build(
                AccountReference::with_authentication_key(
                    endpoint.parse()?,
                    Secret::new("dGVzdGtleQ=="),
                ),
                RoutingStrategy::ProximityTo(Region::WEST_US),
            )
            .await?;
        let database = client.database_client("cfp-init");
        let source = database.container_client("source", None).await?;
        let leases = database.container_client("leases", None).await?;
        let properties = leases
            .read(None)
            .await?
            .into_model()?
            .with_default_ttl(TimeToLive::NoDefault);
        leases.replace(properties, None).await?;
        Ok(Self {
            backend: if cosmos {
                Backend::Cosmos(leases)
            } else {
                Backend::Map(Arc::new(MapBacking::default()))
            },
            source,
            observer,
            emulator: Some(emulator),
        })
    }

    async fn live(
        #[cfg(feature = "fault_injection")] rules: Vec<Arc<FaultInjectionRule>>,
    ) -> Result<Self> {
        let connection: ConnectionString =
            required_env("AZURE_COSMOS_CONNECTION_STRING")?.parse()?;
        let endpoint: crate::AccountEndpoint = connection.account_endpoint().parse()?;
        if endpoint.url().scheme() != "https"
            || !endpoint
                .url()
                .host_str()
                .is_some_and(|host| host.ends_with(".documents.azure.com"))
        {
            return Err(test_error(
                "live initialization requires an Azure Cosmos DB account endpoint",
            ));
        }
        let database = required_env("DATABASE_NAME")?;
        if !database.starts_with("cfp-init-live-") {
            return Err(test_error(
                "live initialization requires a test-owned cfp-init-live-* database",
            ));
        }
        let observer = Arc::new(Observer::default());
        let builder = CosmosClientBuilder::new().with_diagnostics_handler(observer.clone());
        #[cfg(feature = "fault_injection")]
        let builder = builder.with_fault_injection_rules(rules)?;
        let client = builder
            .build(
                AccountReference::with_authentication_key(
                    endpoint,
                    connection.account_key().clone(),
                ),
                RoutingStrategy::ProximityTo(Region::WEST_US_3),
            )
            .await?;
        let (consistency, multi_write, writable, readable) = client
            .cached_account_configuration_for_testing()
            .await
            .ok_or_else(|| test_error("live account configuration was not resolved"))?;
        eprintln!("CFP live account: consistency={consistency}, multi_write={multi_write}, writable={writable:?}, readable={readable:?}");
        let database = client.database_client(database);
        let source = database.container_client("source", None).await?;
        let leases = database.container_client("leases", None).await?;
        Ok(Self {
            backend: Backend::Cosmos(leases),
            source,
            observer,
            emulator: None,
        })
    }

    async fn provider(&self) -> Result<Arc<dyn driver::ChangeFeedLeaseStore>> {
        let provider: Arc<dyn ChangeFeedLeaseStore> = match &self.backend {
            Backend::Map(state) => Arc::new(MapStore(state.clone())),
            Backend::Cosmos(client) => {
                let (driver, container) = client.change_feed_source();
                let provider = CosmosLeaseStore::new(driver, container);
                provider.validate().await?;
                Arc::new(provider)
            }
        };
        Ok(provider)
    }

    fn assert_no_feed_polls(&self) {
        assert_eq!(
            self.observer.polls.load(Ordering::SeqCst),
            0,
            "{:?}",
            self.observer.observed_polls.lock().unwrap()
        );
    }
}

fn ranges(split: bool) -> Vec<PartitionKeyRange> {
    let rows = if split {
        vec![
            ("4", "", "20", Some("0")),
            ("5", "20", "40", Some("0")),
            ("1", "40", "80", None),
            ("2", "80", "C0", None),
            ("3", "C0", "FF", None),
        ]
    } else {
        vec![
            ("0", "", "40", None),
            ("1", "40", "80", None),
            ("2", "80", "C0", None),
            ("3", "C0", "FF", None),
        ]
    };
    rows.into_iter()
        .map(|(id, min, max, parent)| {
            let mut range = PartitionKeyRange::new(
                id.into(),
                EffectivePartitionKey::try_from(min).unwrap(),
                EffectivePartitionKey::try_from(max).unwrap(),
            );
            range.parents = parent.map(|id| vec![id.into()]);
            range
        })
        .collect()
}

fn context() -> InitializationTestContext {
    let workload = format!("orders-{}", uuid::Uuid::new_v4().simple());
    InitializationTestContext::new(
        &workload,
        "EXAMPLE.documents.azure.com",
        "database-rid",
        "container-rid",
        ranges(false),
        OffsetDateTime::UNIX_EPOCH,
    )
}

fn required_env(name: &str) -> Result<String> {
    std::env::var(name).map_err(|error| {
        CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::BadRequest))
            .with_message(format!("missing or invalid {name}"))
            .with_source(error)
            .build()
    })
}

fn test_error(message: &str) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::BadRequest))
        .with_message(message.to_owned())
        .build()
}

async fn drive_until<F: Future<Output = Result<()>>>(
    mut future: Pin<&mut F>,
    reached: impl Fn() -> bool,
) -> Result<()> {
    tokio::time::timeout(
        Duration::from_secs(90),
        poll_fn(|context| match future.as_mut().poll(context) {
            Poll::Ready(result) => Poll::Ready(result.and_then(|()| {
                Err(test_error(
                    "initialization completed before the test barrier",
                ))
            })),
            Poll::Pending if reached() => Poll::Ready(Ok(())),
            Poll::Pending => Poll::Pending,
        }),
    )
    .await
    .map_err(|error| {
        CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
            .with_message("initialization did not reach its test barrier")
            .with_source(error)
            .build()
    })?
}

fn options(worker: &str) -> WorkloadInitializationOptions {
    WorkloadInitializationOptions {
        workload_name: "orders".into(),
        worker_name: worker.into(),
        feed_mode: WorkloadFeedMode::LatestVersion,
        bootstrap_timeout: Duration::from_secs(120),
        verify_lease_coverage: false,
    }
}

struct BarrierStore {
    store: Arc<dyn driver::ChangeFeedLeaseStore>,
    held_id: String,
    wait: Mutex<Option<oneshot::Receiver<()>>>,
    entered: AtomicUsize,
    fail_id: Option<String>,
    hold_release: bool,
    fail_release: bool,
}

impl BarrierStore {
    fn new(
        store: Arc<dyn driver::ChangeFeedLeaseStore>,
        held_id: &str,
    ) -> (Self, oneshot::Sender<()>) {
        let (sender, receiver) = oneshot::channel();
        (
            Self {
                store,
                held_id: held_id.into(),
                wait: Mutex::new(Some(receiver)),
                entered: AtomicUsize::new(0),
                fail_id: None,
                hold_release: false,
                fail_release: false,
            },
            sender,
        )
    }
}

#[async_trait]
impl driver::ChangeFeedLeaseStore for BarrierStore {
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification {
        self.store.classify_error(error)
    }

    async fn read(&self, ns: &str, id: &str) -> Result<Option<driver::LeaseStoreEntry>> {
        self.store.read(ns, id).await
    }
    async fn list(
        &self,
        ns: &str,
        token: Option<&str>,
        limit: NonZeroU32,
    ) -> Result<driver::LeaseStorePage> {
        self.store.list(ns, token, limit).await
    }
    async fn create(
        &self,
        ns: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<driver::LeaseStoreMutation<String>> {
        if self.fail_id.as_deref() == Some(id) {
            return Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
                .with_message("injected storage failure")
                .build());
        }
        if id == self.held_id {
            let wait = self.wait.lock().unwrap().take();
            if let Some(wait) = wait {
                self.entered.fetch_add(1, Ordering::SeqCst);
                wait.await.map_err(|error| {
                    CosmosError::builder()
                        .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
                        .with_message("test barrier canceled")
                        .with_source(error)
                        .build()
                })?;
            }
        }
        self.store.create(ns, id, payload).await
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
        if id == ".lock" && self.fail_release {
            return Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
                .with_message("injected claim release failure")
                .build());
        }
        if id == ".lock" && self.hold_release {
            let wait = self.wait.lock().unwrap().take();
            if let Some(wait) = wait {
                self.entered.fetch_add(1, Ordering::SeqCst);
                wait.await.expect("release barrier sender remains alive");
            }
        }
        self.store.delete(ns, id, version).await
    }
}

async fn entries(
    store: &dyn driver::ChangeFeedLeaseStore,
    ns: &str,
) -> Result<Vec<driver::LeaseStoreEntry>> {
    let mut result = Vec::new();
    let mut token = None;
    for _ in 0..100 {
        let page = store
            .list(ns, token.as_deref(), NonZeroU32::new(2).unwrap())
            .await?;
        result.extend(page.entries);
        token = page.continuation;
        if token.is_none() {
            result.sort_by(|a, b| a.id.cmp(&b.id));
            return Ok(result);
        }
    }
    panic!("provider pagination did not end");
}

fn body(entry: &driver::LeaseStoreEntry) -> Value {
    serde_json::from_slice(&entry.payload).unwrap()
}

async fn cleanup(store: &dyn driver::ChangeFeedLeaseStore, ns: &str) -> Result<()> {
    for entry in entries(store, ns).await? {
        assert!(matches!(
            store.delete(ns, &entry.id, &entry.version).await?,
            driver::LeaseStoreMutation::Applied(())
        ));
    }
    Ok(())
}

async fn provider_races(store: &dyn driver::ChangeFeedLeaseStore, ns: &str) -> Result<()> {
    let (a, b) = join!(
        store.create(ns, "race", vec![1]),
        store.create(ns, "race", vec![2])
    );
    let outcomes = [a?, b?];
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, driver::LeaseStoreMutation::Applied(_)))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, driver::LeaseStoreMutation::AlreadyExists))
            .count(),
        1
    );
    let entry = store.read(ns, "race").await?.unwrap();
    let winning_payload = if matches!(&outcomes[0], driver::LeaseStoreMutation::Applied(_)) {
        vec![1]
    } else {
        vec![2]
    };
    assert_eq!(entry.payload, winning_payload);
    let independent = format!("{ns}-independent");
    assert!(matches!(
        store.create(&independent, "race", vec![99]).await?,
        driver::LeaseStoreMutation::Applied(_)
    ));
    assert_eq!(
        store.read(&independent, "race").await?.unwrap().payload,
        vec![99]
    );
    assert_eq!(store.read(ns, "race").await?.unwrap(), entry);
    let (a, b) = join!(
        store.replace(ns, "race", &entry.version, vec![3]),
        store.replace(ns, "race", &entry.version, vec![4])
    );
    let outcomes = [a?, b?];
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, driver::LeaseStoreMutation::Applied(_)))
            .count(),
        1
    );
    assert_eq!(
        outcomes
            .iter()
            .filter(|outcome| matches!(outcome, driver::LeaseStoreMutation::VersionMismatch))
            .count(),
        1
    );
    let current = store.read(ns, "race").await?.unwrap();
    assert!(matches!(
        store.delete(ns, "race", &current.version).await?,
        driver::LeaseStoreMutation::Applied(())
    ));
    assert!(matches!(
        store.create(ns, "race", vec![5]).await?,
        driver::LeaseStoreMutation::Applied(_)
    ));
    assert!(matches!(
        store.replace(ns, "race", &entry.version, vec![6]).await?,
        driver::LeaseStoreMutation::VersionMismatch
    ));
    assert!(matches!(
        store.delete(ns, "race", &current.version).await?,
        driver::LeaseStoreMutation::VersionMismatch
    ));
    cleanup(store, &independent).await?;
    cleanup(store, ns).await
}

fn assert_leases(records: &[driver::LeaseStoreEntry], ns: &str) {
    let leases: Vec<_> = records
        .iter()
        .filter(|entry| entry.id.starts_with("lease."))
        .collect();
    assert_eq!(
        leases
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>(),
        vec!["lease..40", "lease.40.80", "lease.80.C0", "lease.C0.FF"]
    );
    for lease in leases {
        let value = body(lease);
        assert_eq!(value["workload_identity"], ns);
        assert_eq!(value["record_type"], "lease");
        assert!(value.get("schema_version").is_none());
        assert_eq!(value["feed_mode"], "LatestVersion");
        for field in [
            "owner",
            "continuation_token",
            "last_heartbeat_at",
            "processed_at",
            "created_by_handoff_id",
            "pending_handoff_id",
        ] {
            assert_eq!(
                value.get(field),
                Some(&Value::Null),
                "required field {field}"
            );
        }
    }
    let info = records
        .iter()
        .find(|entry| entry.id == ".info")
        .expect("completion marker must exist");
    assert_eq!(
        body(info),
        json!({
            "id":".info","record_type":"info","workload_identity":ns,"feed_mode":"LatestVersion",
        })
    );
    assert!(!records
        .iter()
        .any(|entry| entry.id == ".lock" || entry.id == ".plan"));
}
