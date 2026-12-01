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

mod classified_failures;
#[cfg(feature = "fault_injection")]
mod followups;
mod ownership;
#[cfg(feature = "fault_injection")]
mod processing;
mod revision_five;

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

#[tokio::test]
async fn shared_hashmap_and_cosmos_happy_path_publish_only_after_durable_coverage() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let ns = ctx.namespace();
        provider_races(store.as_ref(), ns).await?;
        let (barrier, release) = BarrierStore::new(store.clone(), "lease.C0.FF");
        let opts = options("A");
        let mut attempt = Box::pin(ctx.run(&barrier, &opts, NonZeroUsize::new(4).unwrap()));
        drive_until(attempt.as_mut(), || {
            barrier.entered.load(Ordering::SeqCst) == 1
        })
        .await?;
        assert_eq!(barrier.entered.load(Ordering::SeqCst), 1);
        assert!(store.read(ns, ".info").await?.is_none());
        let lock = store.read(ns, ".lock").await?.unwrap();
        assert_eq!(body(&lock)["expires_at"], "1970-01-01T00:10:00Z");
        release.send(()).unwrap();
        attempt.await?;
        assert_leases(&entries(store.as_ref(), ns).await?, ns);
        setup.assert_no_feed_polls();
        cleanup(store.as_ref(), ns).await?;
    }
    Ok(())
}

async fn crash_and_resume(split: bool, cosmos: bool) -> Result<()> {
    let setup = Setup::new(cosmos).await?;
    let store = setup.provider().await?;
    let ctx = context();
    let ns = ctx.namespace();
    provider_races(store.as_ref(), ns).await?;
    let (barrier, _never_release) =
        revision_five::ObservedStore::new(store.clone(), &["lease.80.C0", "lease.C0.FF"]);
    let opts = options("A");
    let mut first = Box::pin(ctx.run(&barrier, &opts, NonZeroUsize::new(4).unwrap()));
    drive_until(first.as_mut(), || {
        barrier.entered.load(Ordering::SeqCst) == 2
            && barrier.confirmed_lease_creates.load(Ordering::SeqCst) == 2
    })
    .await?;
    assert_eq!(barrier.entered.load(Ordering::SeqCst), 2);
    assert_eq!(barrier.confirmed_lease_creates.load(Ordering::SeqCst), 2);
    drop(first);
    drop(barrier);
    let retained = entries(store.as_ref(), ns).await?;
    assert_eq!(
        retained
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>(),
        vec![".lock", "lease..40", "lease.40.80"]
    );
    let fresh = setup.provider().await?;
    let mut contender = options("B");
    contender.bootstrap_timeout = Duration::from_secs(1);
    let mut waiting = Box::pin(ctx.run(fresh.as_ref(), &contender, NonZeroUsize::new(1).unwrap()));
    drive_until(waiting.as_mut(), || ctx.is_waiting_for_claim()).await?;
    ctx.advance(Duration::from_secs(1));
    assert_eq!(
        waiting.await.unwrap_err().status().status_code(),
        StatusCode::RequestTimeout
    );
    assert_eq!(entries(store.as_ref(), ns).await?, retained);
    ctx.advance(Duration::from_secs(600));
    if split {
        ctx.set_ranges(ranges(true));
    }
    ctx.run(fresh.as_ref(), &options("B"), NonZeroUsize::new(1).unwrap())
        .await?;
    let records = entries(fresh.as_ref(), ns).await?;
    assert_leases(&records, ns);
    for previous in retained
        .iter()
        .filter(|entry| entry.id.starts_with("lease."))
    {
        assert_eq!(
            records.iter().find(|entry| entry.id == previous.id),
            Some(previous)
        );
    }
    setup.assert_no_feed_polls();
    cleanup(fresh.as_ref(), ns).await?;
    Ok(())
}

#[tokio::test]
async fn shared_hashmap_and_cosmos_recover_partial_initialization_with_fresh_provider() -> Result<()>
{
    for cosmos in [false, true] {
        crash_and_resume(false, cosmos).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_hashmap_and_cosmos_retain_split_parent_without_creating_children() -> Result<()> {
    for cosmos in [false, true] {
        crash_and_resume(true, cosmos).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_providers_fail_closed_for_incompatible_records_and_missing_completed_coverage(
) -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let ns = ctx.namespace();
        ctx.run(store.as_ref(), &options("A"), NonZeroUsize::new(2).unwrap())
            .await?;
        let before = entries(store.as_ref(), ns).await?;
        let mut mismatch = options("B");
        mismatch.feed_mode = WorkloadFeedMode::AllVersionsAndDeletes;
        assert!(ctx
            .run(store.as_ref(), &mismatch, NonZeroUsize::new(1).unwrap())
            .await
            .is_err());
        assert_eq!(entries(store.as_ref(), ns).await?, before);
        let missing = store.read(ns, "lease..40").await?.unwrap();
        store.delete(ns, &missing.id, &missing.version).await?;
        let mut verify = options("B");
        verify.verify_lease_coverage = true;
        assert!(ctx
            .run(store.as_ref(), &verify, NonZeroUsize::new(1).unwrap())
            .await
            .is_err());
        assert!(store.read(ns, &missing.id).await?.is_none());
        for field in ["record_type", "workload_identity", "feed_mode"] {
            cleanup(store.as_ref(), ns).await?;
            let mut value = body(&missing);
            value[field] = match field {
                "record_type" => json!("unknown"),
                "workload_identity" => json!("another-source"),
                _ => json!("AllVersionsAndDeletes"),
            };
            store
                .create(ns, &missing.id, serde_json::to_vec(&value)?)
                .await?;
            let before = store.read(ns, &missing.id).await?.unwrap();
            assert!(ctx
                .run(store.as_ref(), &options("B"), NonZeroUsize::new(1).unwrap())
                .await
                .is_err());
            assert!(store.read(ns, ".info").await?.is_none());
            assert_eq!(store.read(ns, &missing.id).await?, Some(before));
        }
        cleanup(store.as_ref(), ns).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_providers_preserve_replacement_claim_and_stop_new_creates() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let ns = ctx.namespace();
        let (barrier, release) = BarrierStore::new(store.clone(), "lease.40.80");
        let opts = options("A");
        let mut attempt = Box::pin(ctx.run(&barrier, &opts, NonZeroUsize::new(1).unwrap()));
        drive_until(attempt.as_mut(), || {
            barrier.entered.load(Ordering::SeqCst) == 1
        })
        .await?;
        let lock = store.read(ns, ".lock").await?.unwrap();
        let mut replacement = body(&lock);
        replacement["worker_name"] = json!("replacement");
        store
            .replace(
                ns,
                ".lock",
                &lock.version,
                serde_json::to_vec(&replacement)?,
            )
            .await?;
        let replacement = store.read(ns, ".lock").await?.unwrap();
        release.send(()).unwrap();
        assert!(attempt.await.is_err());
        assert_eq!(store.read(ns, ".lock").await?, Some(replacement));
        assert!(store.read(ns, "lease.80.C0").await?.is_none());
        assert!(store.read(ns, ".info").await?.is_none());
        cleanup(store.as_ref(), ns).await?;
    }
    Ok(())
}

#[tokio::test]
async fn source_discovery_failure_and_store_failure_do_not_publish_completion() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        ctx.fail_discovery(true);
        assert!(ctx
            .run(store.as_ref(), &options("A"), NonZeroUsize::new(1).unwrap())
            .await
            .is_err());
        assert!(entries(store.as_ref(), ctx.namespace()).await?.is_empty());
        ctx.fail_discovery(false);
        let (mut failed, _) = BarrierStore::new(store.clone(), "never");
        failed.fail_id = Some("lease.80.C0".into());
        let error = ctx
            .run(&failed, &options("A"), NonZeroUsize::new(1).unwrap())
            .await
            .unwrap_err();
        assert_eq!(error.status().status_code(), StatusCode::ServiceUnavailable);
        assert!(store.read(ctx.namespace(), ".info").await?.is_none());
        assert!(store.read(ctx.namespace(), ".lock").await?.is_none());
        ctx.run(store.as_ref(), &options("B"), NonZeroUsize::new(1).unwrap())
            .await?;
        assert_leases(
            &entries(store.as_ref(), ctx.namespace()).await?,
            ctx.namespace(),
        );
        cleanup(store.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_providers_stop_after_claim_expiry_and_account_for_issued_write() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let (barrier, release) = BarrierStore::new(store.clone(), "lease.40.80");
        let mut opts = options("A");
        opts.bootstrap_timeout = Duration::from_secs(1000);
        let mut attempt = Box::pin(ctx.run(&barrier, &opts, NonZeroUsize::new(1).unwrap()));
        drive_until(attempt.as_mut(), || {
            barrier.entered.load(Ordering::SeqCst) == 1
        })
        .await?;
        assert_eq!(barrier.entered.load(Ordering::SeqCst), 1);
        ctx.advance(Duration::from_secs(601));
        release.send(()).unwrap();
        assert!(attempt.await.is_err());
        let records = entries(store.as_ref(), ctx.namespace()).await?;
        assert_eq!(
            records
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec!["lease..40", "lease.40.80"]
        );
        cleanup(store.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_providers_recover_after_all_leases_but_before_completion_publication() -> Result<()>
{
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let (barrier, _never_release) = BarrierStore::new(store.clone(), ".info");
        let opts = options("A");
        let mut attempt = Box::pin(ctx.run(&barrier, &opts, NonZeroUsize::new(1).unwrap()));
        drive_until(attempt.as_mut(), || {
            barrier.entered.load(Ordering::SeqCst) == 1
        })
        .await?;
        assert_eq!(barrier.entered.load(Ordering::SeqCst), 1);
        drop(attempt);
        let before = entries(store.as_ref(), ctx.namespace()).await?;
        assert_eq!(before.len(), 5);
        assert!(!before.iter().any(|entry| entry.id == ".info"));
        ctx.advance(Duration::from_secs(601));
        let fresh = setup.provider().await?;
        ctx.run(fresh.as_ref(), &options("B"), NonZeroUsize::new(1).unwrap())
            .await?;
        let after = entries(fresh.as_ref(), ctx.namespace()).await?;
        assert_leases(&after, ctx.namespace());
        for lease in before.iter().filter(|entry| entry.id.starts_with("lease.")) {
            assert_eq!(after.iter().find(|entry| entry.id == lease.id), Some(lease));
        }
        cleanup(fresh.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn children_without_a_persisted_parent_receive_their_own_coverage() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        ctx.set_ranges(ranges(true));
        ctx.run(store.as_ref(), &options("A"), NonZeroUsize::new(1).unwrap())
            .await?;
        let records = entries(store.as_ref(), ctx.namespace()).await?;
        assert_eq!(
            records
                .iter()
                .filter(|entry| entry.id.starts_with("lease."))
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "lease..20",
                "lease.20.40",
                "lease.40.80",
                "lease.80.C0",
                "lease.C0.FF"
            ]
        );
        assert!(store.read(ctx.namespace(), ".info").await?.is_some());
        cleanup(store.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_providers_bound_cleanup_and_report_primary_and_cleanup_errors() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        let (mut delayed, _release) = BarrierStore::new(store.clone(), "never");
        delayed.hold_release = true;
        let opts = options("A");
        let mut attempt = Box::pin(ctx.run(&delayed, &opts, NonZeroUsize::new(1).unwrap()));
        drive_until(attempt.as_mut(), || {
            delayed.entered.load(Ordering::SeqCst) == 1
        })
        .await?;
        assert_eq!(delayed.entered.load(Ordering::SeqCst), 1);
        assert!(store.read(ctx.namespace(), ".info").await?.is_some());
        ctx.advance(Duration::from_secs(5));
        assert_eq!(
            attempt.await.unwrap_err().status().status_code(),
            StatusCode::RequestTimeout
        );
        assert!(store.read(ctx.namespace(), ".lock").await?.is_some());
        cleanup(store.as_ref(), ctx.namespace()).await?;
        let (mut failed, _) = BarrierStore::new(store.clone(), "never");
        failed.fail_id = Some("lease.80.C0".into());
        failed.fail_release = true;
        let error = ctx
            .run(&failed, &options("B"), NonZeroUsize::new(1).unwrap())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("injected storage failure"));
        assert!(error.to_string().contains("injected claim release failure"));
        assert!(store.read(ctx.namespace(), ".info").await?.is_none());
        cleanup(store.as_ref(), ctx.namespace()).await?;
    }
    Ok(())
}

#[tokio::test]
async fn shared_providers_reject_unknown_completion_and_claim_schemas_without_mutation(
) -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let store = setup.provider().await?;
        let ctx = context();
        for id in [".info", ".lock"] {
            let mut record = json!({
                "id": id, "schema_version": 2, "workload_identity": ctx.namespace(), "feed_mode": "LatestVersion",
            });
            if id == ".lock" {
                record["worker_name"] = json!("A");
                record["expires_at"] = json!("1970-01-01T00:10:00Z");
            }
            store
                .create(ctx.namespace(), id, serde_json::to_vec(&record)?)
                .await?;
            let before = entries(store.as_ref(), ctx.namespace()).await?;
            assert!(ctx
                .run(store.as_ref(), &options("B"), NonZeroUsize::new(1).unwrap())
                .await
                .is_err());
            assert_eq!(entries(store.as_ref(), ctx.namespace()).await?, before);
            cleanup(store.as_ref(), ctx.namespace()).await?;
        }
    }
    Ok(())
}

async fn handler(_: ChangeFeedProcessorContext, _: Vec<ChangeFeedItem<Value>>) -> Result<()> {
    panic!("initialization must not invoke handlers")
}

#[tokio::test]
async fn sdk_start_bootstraps_then_runs_ownership_without_feed_processing() -> Result<()> {
    for cosmos in [false, true] {
        let setup = Setup::new(cosmos).await?;
        let workload = format!("sdk-workload-{}", uuid::Uuid::new_v4().simple());
        let processor = match &setup.backend {
            Backend::Cosmos(leases) => ChangeFeedProcessorBuilder::new(
                ChangeFeedMode::LatestVersion,
                setup.source.clone(),
                leases.clone(),
                workload.clone(),
                "worker",
                handler,
            ),
            Backend::Map(backing) => {
                let (old_driver, _) = setup.source.change_feed_source();
                let provider: Arc<dyn driver::ChangeFeedLeaseStore> =
                    Arc::new(MapStore(backing.clone()));
                let config = azure_data_cosmos_driver::options::DriverOptions::builder(
                    old_driver.account().clone(),
                )
                .with_change_feed_lease_store(provider.clone())
                .build();
                let runtime = setup
                    .emulator
                    .as_ref()
                    .expect("map fixture uses a local source")
                    .runtime_builder()
                    .build()
                    .await?;
                let driver = runtime.create_driver(config).await?;
                assert!(Arc::ptr_eq(
                    driver.options().change_feed_lease_store().unwrap(),
                    &provider
                ));
                let sdk = crate::CosmosClient::from(driver.clone());
                assert!(Arc::ptr_eq(&sdk.context.driver, &driver));
                let source = sdk
                    .database_client("cfp-init")
                    .container_client("source", None)
                    .await?;
                ChangeFeedProcessorBuilder::new_with_lease_store(
                    ChangeFeedMode::LatestVersion,
                    source,
                    LeaseStoreOptions::DriverConfigured,
                    workload.clone(),
                    "worker",
                    handler,
                )
            }
        }
        .with_lease_verification_enabled_on_restart(true)
        .build()?;
        for _ in 0..2 {
            processor.start().await?;
            assert!(processor.is_started());
        }
        let (_, source_ref) = setup.source.change_feed_source();
        let ctx = InitializationTestContext::new(
            &workload,
            source_ref.account().endpoint().host_str().unwrap(),
            source_ref.database_rid(),
            source_ref.rid(),
            ranges(false),
            OffsetDateTime::UNIX_EPOCH,
        );
        let store = setup.provider().await?;
        let persisted = entries(store.as_ref(), ctx.namespace()).await?;
        assert!(persisted.iter().any(|entry| entry.id == ".info"));
        assert!(!persisted.iter().any(|entry| entry.id == ".lock"));
        for lease in persisted
            .iter()
            .filter(|entry| entry.id.starts_with("lease."))
        {
            assert_eq!(body(lease)["owner"], "worker");
            assert!(body(lease)["last_heartbeat_at"].is_string());
        }
        processor.stop().await?;
        assert!(!processor.is_started());
        processor.start().await?;
        processor.stop().await?;
        for lease in entries(store.as_ref(), ctx.namespace())
            .await?
            .iter()
            .filter(|entry| entry.id.starts_with("lease."))
        {
            assert!(body(lease)["owner"].is_null());
        }
        cleanup(store.as_ref(), ctx.namespace()).await?;
        setup.assert_no_feed_polls();
    }
    Ok(())
}
