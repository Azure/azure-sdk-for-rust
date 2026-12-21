// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Opt-in real-transport regression; requires a disposable, pre-provisioned container named
//! `items`, partitioned on `/pk`, with at least two physical ranges.
//! Set COSMOS_SESSION_LIVE_ENDPOINT, COSMOS_SESSION_LIVE_KEY, and COSMOS_SESSION_LIVE_DATABASE.

use super::CosmosDriver;
use crate::{
    diagnostics::TransportKind,
    driver::CosmosDriverRuntimeBuilder,
    models::{
        AccountReference, ContainerReference, CosmosOperation, CosmosResponse,
        CosmosResponseHeaders, ItemReference, PartitionKey,
    },
    options::{
        AvailabilityStrategy, ConnectionPoolOptions, ContentResponseOnWrite, DriverOptions,
        OperationOptions, PartitionFailoverOptions, PartitionTopologyCacheMode,
        ReadConsistencyStrategy,
    },
    pipeline::transport::{
        cosmos_transport_client::{HttpRequest, HttpResponse, TransportClient, TransportError},
        http_client_factory::{DefaultHttpClientFactory, HttpClientConfig, HttpClientFactory},
    },
    rntbd_encoding::{
        tokens::{RntbdRequestToken, TokenValue},
        RntbdRequestFrame,
    },
};
use async_trait::async_trait;
use std::{
    collections::BTreeMap,
    fmt,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use url::Url;

#[derive(Debug)]
struct Observation {
    transport: Option<TransportKind>,
    token_present: bool,
    range_ids: Vec<String>,
    explicit_equal: Option<bool>,
    status: Option<u16>,
}

#[derive(Default)]
struct Recorder {
    observations: Mutex<Vec<Observation>>,
    first_expected_token: Mutex<Option<String>>,
    expected_token: Mutex<Option<String>>,
    topology_requests: AtomicUsize,
}

// Never expose the explicit token, even when a test assertion fails.
impl fmt::Debug for Recorder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recorder").finish_non_exhaustive()
    }
}

#[derive(Debug)]
struct ObservingFactory {
    inner: Arc<dyn HttpClientFactory>,
    recorder: Arc<Recorder>,
}

impl HttpClientFactory for ObservingFactory {
    fn build(
        &self,
        pool: &ConnectionPoolOptions,
        config: HttpClientConfig,
    ) -> crate::error::Result<Arc<dyn TransportClient>> {
        Ok(Arc::new(ObservingClient {
            inner: self.inner.build(pool, config)?,
            transport: config.transport_kind,
            recorder: self.recorder.clone(),
        }))
    }
}

#[derive(Debug)]
struct ObservingClient {
    inner: Arc<dyn TransportClient>,
    transport: Option<TransportKind>,
    recorder: Arc<Recorder>,
}

fn range_ids(token: &str) -> Vec<String> {
    token
        .split(',')
        .map(|segment| {
            let (id, _) = segment.split_once(':').expect("range-prefixed token");
            assert!(id.bytes().all(|byte| byte.is_ascii_digit()));
            id.to_owned()
        })
        .collect()
}

#[async_trait]
impl TransportClient for ObservingClient {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        if request.url.path().ends_with("/pkranges") {
            self.recorder
                .topology_requests
                .fetch_add(1, Ordering::SeqCst);
        }
        let observation = if request.url.path().contains("/docs") {
            let frame = if self.transport == Some(TransportKind::GatewayV2) {
                Some(
                    RntbdRequestFrame::read(request.body.as_ref().expect("Gateway V2 frame"))
                        .unwrap_or_else(|_| panic!("invalid Gateway V2 request frame")),
                )
            } else {
                None
            };
            let token = match &frame {
                Some(frame) => frame.metadata.iter().find_map(|token| {
                    if RntbdRequestToken::try_from(token.id.0)
                        == Ok(RntbdRequestToken::SessionToken)
                    {
                        match &token.value {
                            TokenValue::String(value) => Some(value.as_str()),
                            _ => panic!("unexpected session token encoding"),
                        }
                    } else {
                        None
                    }
                }),
                None => request
                    .headers
                    .get_optional_str(&"x-ms-session-token".into()),
            };
            Some(Observation {
                transport: self.transport,
                token_present: token.is_some(),
                range_ids: token.map(range_ids).unwrap_or_default(),
                explicit_equal: self
                    .recorder
                    .first_expected_token
                    .lock()
                    .unwrap()
                    .take()
                    .or_else(|| self.recorder.expected_token.lock().unwrap().clone())
                    .as_ref()
                    .map(|expected| token == Some(expected.as_str())),
                status: None,
            })
        } else {
            None
        };
        let response = self.inner.send(request).await;
        if let Some(mut observation) = observation {
            observation.status = response.as_ref().ok().map(|response| response.status);
            self.recorder.observations.lock().unwrap().push(observation);
        }
        response
    }
}

async fn client(
    account: AccountReference,
    mode: PartitionTopologyCacheMode,
    gateway_v2_disabled: bool,
) -> (Arc<CosmosDriver>, Arc<Recorder>) {
    let recorder = Arc::new(Recorder::default());
    let runtime = CosmosDriverRuntimeBuilder::new()
        .with_mock_http_client_factory(Arc::new(ObservingFactory {
            inner: Arc::new(DefaultHttpClientFactory::new()),
            recorder: recorder.clone(),
        }))
        .with_connection_pool(
            ConnectionPoolOptions::builder()
                .with_gateway_v2_disabled(gateway_v2_disabled)
                .build()
                .unwrap(),
        )
        .build()
        .await
        .unwrap_or_else(|_| panic!("live runtime initialization failed"));
    let driver = runtime
        .create_driver(
            DriverOptions::builder(account)
                .with_operation_options(OperationOptions {
                    read_consistency_strategy: Some(ReadConsistencyStrategy::Session),
                    session_capturing_disabled: Some(false),
                    availability_strategy: Some(AvailabilityStrategy::Disabled),
                    ..Default::default()
                })
                .with_partition_failover_options(
                    PartitionFailoverOptions::builder()
                        .with_partition_topology_cache_mode(mode)
                        .with_circuit_breaker_enabled(false)
                        .build()
                        .unwrap(),
                )
                .build(),
        )
        .await
        .unwrap_or_else(|_| panic!("live driver initialization failed"));
    (driver, recorder)
}

async fn execute(
    driver: &CosmosDriver,
    operation: CosmosOperation,
    options: OperationOptions,
) -> CosmosResponse {
    driver
        .execute_operation(operation, options)
        .await
        .unwrap_or_else(|error| panic!("live operation failed: status={:?}", error.status()))
        .expect("live operation must return a response")
}

fn item(container: &ContainerReference, key: &str, label: &str) -> ItemReference {
    ItemReference::from_name(
        container,
        PartitionKey::from(key.to_owned()),
        format!("{label}-{key}"),
    )
}

async fn seed(
    driver: &CosmosDriver,
    container: &ContainerReference,
    keys: &BTreeMap<String, String>,
    label: &str,
    disabled: bool,
) {
    for key in keys.values() {
        for version in [1, 2] {
            let response = execute(
                driver,
                CosmosOperation::upsert_item(item(container, key, label)).with_body(
                    serde_json::to_vec(&serde_json::json!({
                        "id": format!("{label}-{key}"), "pk": key, "version": version
                    }))
                    .unwrap(),
                ),
                OperationOptions {
                    session_capturing_disabled: Some(disabled),
                    content_response_on_write: Some(ContentResponseOnWrite::Enabled),
                    ..Default::default()
                },
            )
            .await;
            let body: serde_json::Value = response.into_body().into_single().unwrap();
            assert_eq!(body["version"], version);
        }
    }
}

fn check_observations(
    recorder: &Recorder,
    scenario: &str,
    expected_ids: &[String],
    explicit: bool,
) {
    check_transport_observations(
        recorder,
        scenario,
        expected_ids,
        explicit,
        TransportKind::Gateway,
    );
}

fn check_transport_observations(
    recorder: &Recorder,
    scenario: &str,
    expected_ids: &[String],
    explicit: bool,
    transport: TransportKind,
) {
    let observations = std::mem::take(&mut *recorder.observations.lock().unwrap());
    assert!(!observations.is_empty(), "no outgoing data-plane request");
    for observation in observations {
        println!("scenario={scenario} {observation:?}");
        assert_eq!(observation.transport, Some(transport));
        assert_eq!(observation.status, Some(200));
        assert_eq!(observation.token_present, !expected_ids.is_empty());
        let mut actual = observation.range_ids;
        actual.sort();
        let mut expected = expected_ids.to_vec();
        expected.sort();
        assert_eq!(actual, expected, "outgoing session range IDs: {scenario}");
        if explicit {
            assert!(observation.explicit_equal == Some(true));
        }
    }
}

async fn read(driver: &CosmosDriver, operation: CosmosOperation, options: OperationOptions) {
    let response = execute(driver, operation, options).await;
    let body: serde_json::Value = response.into_body().into_single().unwrap();
    assert_eq!(body["version"], 2, "read-your-writes version");
}

async fn keys_for_all_ranges(
    driver: &CosmosDriver,
    container: &ContainerReference,
) -> BTreeMap<String, String> {
    let ranges = driver
        .resolve_all_partition_key_ranges(container, true)
        .await
        .unwrap()
        .expect("live topology unavailable");
    println!("physical_range_count={}", ranges.len());
    assert!(
        (2..=8).contains(&ranges.len()),
        "requires 2 to 8 real ranges"
    );
    let mut keys = BTreeMap::new();
    for index in 0..256 {
        let key = format!("scope-{index}");
        let resolved = driver
            .resolve_partition_key_ranges_for_key(
                container,
                &PartitionKey::from(key.clone()),
                false,
            )
            .await
            .unwrap()
            .expect("key routing unavailable");
        assert_eq!(resolved.len(), 1);
        keys.entry(resolved[0].id.clone()).or_insert(key);
        if keys.len() == ranges.len() {
            break;
        }
    }
    assert_eq!(
        keys.len(),
        ranges.len(),
        "bounded key search must cover all ranges"
    );
    keys
}

async fn scenarios(account: AccountReference, database: &str) {
    let (eager, eager_recorder) =
        client(account.clone(), PartitionTopologyCacheMode::Eager, true).await;
    let container = eager
        .resolve_container(database, "items", OperationOptions::default())
        .await
        .unwrap_or_else(|_| panic!("live container unavailable"));
    let keys = keys_for_all_ranges(&eager, &container).await;
    seed(&eager, &container, &keys, "eager", false).await;
    eager_recorder.observations.lock().unwrap().clear();
    for (range, key) in &keys {
        read(
            &eager,
            CosmosOperation::read_item(item(&container, key, "eager")),
            OperationOptions::default(),
        )
        .await;
        check_observations(
            &eager_recorder,
            "eager-scoped",
            std::slice::from_ref(range),
            false,
        );
    }

    let (lazy, lazy_recorder) =
        client(account.clone(), PartitionTopologyCacheMode::Lazy, true).await;
    let lazy_container = lazy
        .resolve_container(database, "items", OperationOptions::default())
        .await
        .unwrap_or_else(|_| panic!("live lazy container unavailable"));
    // Seeding through the reader would warm its topology on multi-write accounts.
    let (first_range, first_key) = keys.first_key_value().unwrap();
    let operation = CosmosOperation::read_item(item(&lazy_container, first_key, "eager"));
    let progress = eager
        .session_manager
        .resolve_session_token(&operation, None, None)
        .expect("writer accumulated session progress");
    lazy.session_manager.capture_session_token(
        &operation,
        &CosmosResponseHeaders {
            session_token: Some(progress),
            ..Default::default()
        },
    );
    assert_eq!(lazy_recorder.topology_requests.load(Ordering::SeqCst), 0);
    lazy_recorder.observations.lock().unwrap().clear();
    read(&lazy, operation.clone(), OperationOptions::default()).await;
    check_observations(
        &lazy_recorder,
        "lazy-cold-scoped",
        std::slice::from_ref(first_range),
        false,
    );
    let fetches = lazy_recorder.topology_requests.load(Ordering::SeqCst);
    assert!(fetches > 0);
    for (range, key) in &keys {
        read(
            &lazy,
            CosmosOperation::read_item(item(&lazy_container, key, "eager")),
            OperationOptions::default(),
        )
        .await;
        check_observations(
            &lazy_recorder,
            "lazy-warm-scoped",
            std::slice::from_ref(range),
            false,
        );
    }
    assert_eq!(
        lazy_recorder.topology_requests.load(Ordering::SeqCst),
        fetches
    );
    let explicit = lazy
        .session_manager
        .resolve_session_token(&operation, None, None)
        .expect("real response tokens must be cached");
    assert_eq!(range_ids(explicit.as_str()).len(), keys.len());
    // With topology cached, Gateway scopes the explicit token to the target range.
    let scoped = explicit
        .as_str()
        .split(',')
        .find(|segment| {
            segment
                .split_once(':')
                .is_some_and(|(id, _)| id == first_range)
        })
        .expect("explicit token covers the target range");
    *lazy_recorder.expected_token.lock().unwrap() = Some(scoped.to_owned());
    for disabled in [false, true] {
        read(
            &lazy,
            operation.clone().with_session_token(explicit.clone()),
            OperationOptions {
                session_capturing_disabled: Some(disabled),
                ..Default::default()
            },
        )
        .await;
        check_observations(
            &lazy_recorder,
            if disabled {
                "explicit-disabled"
            } else {
                "explicit-enabled"
            },
            std::slice::from_ref(first_range),
            true,
        );
    }
    *lazy_recorder.expected_token.lock().unwrap() = None;
    read(
        &lazy,
        operation.clone(),
        OperationOptions {
            read_consistency_strategy: Some(ReadConsistencyStrategy::Eventual),
            ..Default::default()
        },
    )
    .await;
    check_observations(&lazy_recorder, "eventual-no-automatic-token", &[], false);
    read(
        &lazy,
        operation,
        OperationOptions {
            session_capturing_disabled: Some(true),
            ..Default::default()
        },
    )
    .await;
    check_observations(&lazy_recorder, "disabled-with-cached-state", &[], false);

    let (disabled, recorder) = client(account, PartitionTopologyCacheMode::Eager, true).await;
    let disabled_container = disabled
        .resolve_container(database, "items", OperationOptions::default())
        .await
        .unwrap_or_else(|_| panic!("live disabled container unavailable"));
    seed(&disabled, &disabled_container, &keys, "disabled", true).await;
    let operation = CosmosOperation::read_item(item(&disabled_container, first_key, "disabled"));
    assert!(disabled
        .session_manager
        .resolve_session_token(&operation, None, None)
        .is_none());
    recorder.observations.lock().unwrap().clear();
    read(
        &disabled,
        operation.clone(),
        OperationOptions {
            session_capturing_disabled: Some(true),
            ..Default::default()
        },
    )
    .await;
    check_observations(&recorder, "disabled-no-token-no-capture", &[], false);
    assert!(disabled
        .session_manager
        .resolve_session_token(&operation, None, None)
        .is_none());
    read(&disabled, operation.clone(), OperationOptions::default()).await;
    check_observations(&recorder, "reenabled-first-read-no-token", &[], false);
    assert!(disabled
        .session_manager
        .resolve_session_token(&operation, None, None)
        .is_some());
    println!("all_classic_gateway_session_scenarios_passed=true");
}

fn live_configuration() -> (AccountReference, String) {
    let endpoint = std::env::var("COSMOS_SESSION_LIVE_ENDPOINT").expect("live endpoint required");
    let key = std::env::var("COSMOS_SESSION_LIVE_KEY").expect("live key required");
    let database = std::env::var("COSMOS_SESSION_LIVE_DATABASE").expect("live database required");
    assert!(database.starts_with("test-db-session-scope-"));
    let endpoint = Url::parse(&endpoint).expect("valid endpoint required");
    let account = AccountReference::with_account_key(endpoint, key);
    (account, database)
}

#[tokio::test]
#[ignore = "requires explicitly provisioned live Cosmos DB resources and credentials"]
async fn classic_gateway_session_scope_live() {
    let (account, database) = live_configuration();
    tokio::time::timeout(Duration::from_secs(180), scenarios(account, &database))
        .await
        .expect("bounded live regression timed out");
}

#[tokio::test]
#[ignore = "requires explicitly provisioned thin-client Cosmos DB resources and credentials"]
async fn gateway_v2_explicit_session_scope_live() {
    let (account, database) = live_configuration();
    tokio::time::timeout(Duration::from_secs(180), async {
        let (writer, _) = client(account.clone(), PartitionTopologyCacheMode::Eager, true).await;
        let container = writer
            .resolve_container(&database, "items", OperationOptions::default())
            .await
            .expect("live container available");
        let keys = keys_for_all_ranges(&writer, &container).await;
        seed(&writer, &container, &keys, "explicit-native", false).await;
        let first_key = keys.values().next().unwrap();
        let operation = CosmosOperation::read_item(item(&container, first_key, "explicit-native"));
        let original = writer
            .session_manager
            .resolve_session_token(&operation, None, None)
            .expect("writer accumulated a real compound token");
        assert_eq!(range_ids(original.as_str()).len(), keys.len());
        for disabled in [false, true] {
            let (reader, recorder) =
                client(account.clone(), PartitionTopologyCacheMode::Lazy, false).await;
            let container = reader
                .resolve_container(&database, "items", OperationOptions::default())
                .await
                .expect("reader resolves existing container");
            let options = OperationOptions {
                session_capturing_disabled: Some(disabled),
                ..Default::default()
            };
            assert_eq!(recorder.topology_requests.load(Ordering::SeqCst), 0);
            for (id, key) in &keys {
                let fetches = recorder.topology_requests.load(Ordering::SeqCst);
                let expected = original
                    .as_str()
                    .split(',')
                    .find(|segment| {
                        segment
                            .split_once(':')
                            .is_some_and(|(range, _)| range == id)
                    })
                    .expect("writer token covers each target");
                *recorder.expected_token.lock().unwrap() = Some(expected.to_owned());
                let operation =
                    CosmosOperation::read_item(item(&container, key, "explicit-native"))
                        .with_session_token(original.clone());
                read(&reader, operation.clone(), options.clone()).await;
                check_transport_observations(
                    &recorder,
                    if disabled {
                        "explicit-native-capture-disabled"
                    } else {
                        "explicit-native"
                    },
                    std::slice::from_ref(id),
                    true,
                    TransportKind::GatewayV2,
                );
                let after = recorder.topology_requests.load(Ordering::SeqCst);
                if key == first_key {
                    assert!(after > 0);
                } else {
                    assert_eq!(after, fetches);
                }
                if disabled {
                    assert!(!reader.session_manager.has_session_token(&operation));
                }
            }
        }
    })
    .await
    .expect("bounded explicit-token regression timed out");
}

#[cfg(feature = "fault_injection")]
mod split_retry {
    use super::{
        client, execute, item, keys_for_all_ranges, AvailabilityStrategy, CosmosDriver,
        CosmosDriverRuntimeBuilder, CosmosOperation, CosmosResponse, DriverOptions,
        ObservingFactory, OperationOptions, PartitionTopologyCacheMode, ReadConsistencyStrategy,
        Recorder, TransportKind,
    };
    use crate::{
        diagnostics::ExecutionContext,
        driver::cosmos_driver::lazy_topology_tests::thin_response,
        fault_injection::{
            CustomResponseBuilder, FaultInjectingHttpClientFactory, FaultInjectionConditionBuilder,
            FaultInjectionEvaluation, FaultInjectionResultBuilder, FaultInjectionRule,
            FaultInjectionRuleBuilder, FaultOperationType,
        },
        models::{vector_session_token::VectorSessionToken, CosmosStatus},
    };
    use azure_core::http::StatusCode;
    use futures::FutureExt;
    use std::{panic::AssertUnwindSafe, sync::Arc, time::Duration};
    use tokio::time::timeout;
    use uuid::Uuid;

    fn once(
        id: &'static str,
        operation: FaultOperationType,
        response: CustomResponseBuilder,
    ) -> Arc<FaultInjectionRule> {
        Arc::new(
            FaultInjectionRuleBuilder::new(
                id,
                FaultInjectionResultBuilder::new()
                    .with_custom_response(response.build())
                    .build(),
            )
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(operation)
                    .build(),
            )
            .with_hit_limit(1)
            .build(),
        )
    }

    fn split_rules(
        transport: TransportKind,
        child: &str,
        vector: &VectorSessionToken,
        body: Vec<u8>,
    ) -> Vec<Arc<FaultInjectionRule>> {
        // Omit the ETag so verification reads the backend's range feed without a synthetic continuation.
        let page = br#"{"PartitionKeyRanges":[{"id":"0","minInclusive":"","maxExclusive":"FF"}],"_count":1}"#;
        let ranges = FaultOperationType::MetadataPartitionKeyRanges;
        let response = CustomResponseBuilder::new(StatusCode::Ok);
        let response = if transport == TransportKind::GatewayV2 {
            response.with_body(
                thin_response(
                    CosmosStatus::new(StatusCode::Ok),
                    Uuid::new_v4(),
                    body,
                    Some(vector.to_string()),
                    Some(child.to_owned()),
                    None,
                )
                .body,
            )
        } else {
            response
                .with_header("x-ms-documentdb-partitionkeyrangeid", child.to_owned())
                .with_header("x-ms-session-token", format!("{child}:{vector}"))
                .with_body(body)
        };
        vec![
            once(
                "stale-map",
                ranges,
                CustomResponseBuilder::new(StatusCode::Ok).with_body(page),
            ),
            once(
                "stale-end",
                ranges,
                CustomResponseBuilder::new(StatusCode::NotModified),
            ),
            once("unexpected-child", FaultOperationType::ReadItem, response),
        ]
    }

    fn assert_attempts(
        response: &CosmosResponse,
        recorder: &Recorder,
        transport: TransportKind,
        behind: bool,
        live: bool,
    ) {
        let attempts = response.diagnostics().requests();
        let sends = recorder.observations.lock().unwrap();
        assert_eq!(sends.len(), attempts.len());
        assert!(sends.iter().all(|s| s.transport == Some(transport)));
        assert!(sends.iter().all(|s| s.explicit_equal == Some(true)));
        assert_eq!(sends[0].range_ids, ["0"]);
        assert_eq!(attempts[0].execution_context(), ExecutionContext::Initial);
        assert_eq!(attempts[0].status().status_code(), StatusCode::Ok);
        assert!(attempts[0]
            .fault_injection_evaluations()
            .iter()
            .any(|e| e.rule_id() == "unexpected-child" && e.was_applied()));
        if !behind {
            assert_eq!(attempts.len(), 1);
            return;
        }
        assert!(attempts.len() >= 2, "missing corrective read");
        assert_eq!(
            attempts[1].execution_context(),
            ExecutionContext::OperationRetry
        );
        assert_eq!(attempts[1].endpoint(), attempts[0].endpoint());
        assert!(attempts[1].fault_injection_evaluations().iter().any(|e|
            matches!(e, FaultInjectionEvaluation::HitLimitExhausted { rule_id, .. } if rule_id == "unexpected-child")
        ));
        // Only a failed live correction can justify further service retries.
        for attempt in &attempts[1..attempts.len() - 1] {
            let status = attempt.status();
            assert!(live && (status.is_transient() || status.is_read_session_not_available()));
        }
        assert_eq!(
            attempts.last().unwrap().status().status_code(),
            StatusCode::Ok
        );
    }

    async fn exercise(writer: &CosmosDriver, database: &str, transport: TransportKind, live: bool) {
        let container = writer
            .resolve_container(database, "items", OperationOptions::default())
            .await
            .unwrap();
        let keys = keys_for_all_ranges(writer, &container).await;
        let (child, key) = keys.iter().find(|(id, _)| *id != "0").unwrap();
        let label = format!("split-{}", Uuid::new_v4());
        let target = item(&container, key, &label);
        let scenarios = async {
            let document = |version| {
                serde_json::to_vec(&serde_json::json!({
                    "id": format!("{label}-{key}"), "pk": key, "version": version
                }))
                .unwrap()
            };
            let write = |version| {
                execute(
                    writer,
                    CosmosOperation::upsert_item(target.clone()).with_body(document(version)),
                    OperationOptions::default(),
                )
            };
            let progress = |response: &CosmosResponse| {
                let token = response.headers().session_token.as_ref().unwrap();
                let (id, value) = token.as_str().split_once(':').unwrap();
                assert_eq!(id, child);
                VectorSessionToken::parse(value).expect("write returned a vector")
            };
            let prior = progress(&write(1).await);
            let current = progress(&write(2).await);
            assert!(!prior.is_as_recent_as(&current));
            let barrier = format!("{child}:{current}");
            let read = CosmosOperation::read_item(target.clone())
                .with_session_token(format!("0:{prior},{barrier}"));

            for behind in [true, false] {
                let vector = if behind { &prior } else { &current };
                let body = document(if behind { 1 } else { 2 });
                let rules = split_rules(transport, child, vector, body);
                // Wrap the injector to observe both the intercepted send and the real retry.
                let recorder = Arc::new(Recorder::default());
                *recorder.first_expected_token.lock().unwrap() = Some(format!("0:{prior}"));
                *recorder.expected_token.lock().unwrap() = Some(barrier.clone());
                let factory = FaultInjectingHttpClientFactory::new(
                    writer.runtime().http_client_factory().clone(),
                    rules.clone(),
                );
                let runtime = CosmosDriverRuntimeBuilder::new()
                    .with_connection_pool(writer.runtime().connection_pool().clone())
                    .with_mock_http_client_factory(Arc::new(ObservingFactory {
                        inner: Arc::new(factory),
                        recorder: recorder.clone(),
                    }))
                    .with_fault_injection_enabled(true)
                    .build()
                    .await
                    .unwrap();
                let reader = runtime
                    .create_driver(DriverOptions::builder(writer.account().clone()).build())
                    .await
                    .unwrap();
                let response = execute(
                    &reader,
                    read.clone(),
                    OperationOptions {
                        read_consistency_strategy: Some(ReadConsistencyStrategy::Session),
                        session_capturing_disabled: Some(true),
                        availability_strategy: Some(AvailabilityStrategy::Disabled),
                        ..Default::default()
                    },
                )
                .await;
                for rule in rules {
                    assert_eq!(rule.hit_count(), 1, "{}", rule.id());
                }
                assert_attempts(&response, &recorder, transport, behind, live);
                let body: serde_json::Value = response.into_body().into_single().unwrap();
                assert_eq!(body["version"], 2);
                assert_eq!(body["id"], format!("{label}-{key}"));
                assert!(!reader.session_manager.has_session_token(&read));
                let map = reader
                    .pk_range_cache
                    .cached_routing_map(&container)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(map.range(child).is_some());
            }
        };
        let result = AssertUnwindSafe(timeout(Duration::from_secs(180), scenarios))
            .catch_unwind()
            .await;
        let cleanup = writer.execute_singleton_operation(
            CosmosOperation::delete_item(target),
            OperationOptions::default(),
        );
        match timeout(Duration::from_secs(30), cleanup).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => eprintln!("split test cleanup failed: {:?}", error.status()),
            Err(_) => eprintln!("split test cleanup timed out"),
        }
        match result {
            Ok(result) => result.expect("bounded split retry regression timed out"),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    async fn live(transport: TransportKind) {
        let (account, database) = super::live_configuration();
        let (writer, _) = timeout(
            Duration::from_secs(90),
            client(
                account,
                PartitionTopologyCacheMode::Eager,
                transport == TransportKind::Gateway,
            ),
        )
        .await
        .expect("live writer initialization timed out");
        exercise(&writer, &database, transport, true).await;
    }

    #[tokio::test]
    #[ignore = "requires explicitly provisioned live Cosmos DB resources and credentials"]
    async fn classic_gateway_split_retry_live() {
        live(TransportKind::Gateway).await;
    }

    #[tokio::test]
    #[ignore = "requires explicitly provisioned thin-client Cosmos DB resources and credentials"]
    async fn gateway_v2_split_retry_live() {
        live(TransportKind::GatewayV2).await;
    }

    #[cfg(feature = "__internal_in_memory_emulator")]
    #[tokio::test]
    async fn split_retry_with_in_memory_gateways() {
        for transport in [TransportKind::Gateway, TransportKind::GatewayV2] {
            let (writer, _) = crate::driver::cosmos_driver::lazy_topology_tests::gateway_emulator(
                transport == TransportKind::Gateway,
            )
            .await;
            exercise(&writer, "db", transport, false).await;
        }
    }
}
