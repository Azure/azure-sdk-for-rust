// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{CosmosDriver, OperationOverrides};
#[cfg(feature = "__internal_in_memory_emulator")]
use crate::in_memory_emulator::{
    ConsistencyLevel, ContainerConfig, InMemoryEmulatorHttpClient, VirtualAccountConfig,
    VirtualRegion,
};
use crate::{
    diagnostics::{RequestDiagnostics, RequestEventType},
    driver::{cache::AccountProperties, CosmosDriverRuntimeBuilder},
    error::status_codes,
    models::{
        AccountEndpoint, AccountReference, ContainerProperties, ContainerReference,
        CosmosOperation, CosmosResponseHeaders, CosmosStatus, FeedRange, ItemReference,
        PartitionKey, SessionToken,
    },
    options::{
        AvailabilityStrategy, ConnectionPoolOptions, DriverOptions, EndToEndOperationLatencyPolicy,
        HedgeThreshold, HedgingStrategy, OperationOptions, PartitionFailoverOptions,
        PartitionTopologyCacheMode, PlanOptions, ReadConsistencyStrategy, Region,
        ThrottlingRetryOptions,
    },
    pipeline::transport::{
        cosmos_transport_client::{HttpRequest, HttpResponse, TransportClient, TransportError},
        http_client_factory::{HttpClientConfig, HttpClientFactory},
    },
    rntbd_encoding::{
        tokens::{RntbdRequestToken, TokenValue},
        RntbdRequestFrame, RntbdResponse,
    },
};
use async_trait::async_trait;
use azure_core::http::{
    headers::{HeaderName, HeaderValue, Headers},
    StatusCode,
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};
use url::Url;
use uuid::Uuid;

const COMPOSITE_TOKEN: &str = "0:1#100#1=10,1:1#200#1=20";
const SCOPED_TOKEN: &str = "0:1#100#1=10";

fn assert_session_token_fallback(request: &RequestDiagnostics, expected: Option<&str>) {
    let details: Vec<_> = request
        .events()
        .iter()
        .filter(|event| event.event_type() == &RequestEventType::CompoundSessionTokenFallback)
        .map(|event| {
            event
                .details()
                .expect("fallback must describe the consistency outcome")
        })
        .collect();
    assert_eq!(details, expected.as_slice());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    Success,
    ExplicitSession,
    MissingItem,
    SessionUnavailable,
    OfflineTarget,
    UnrelatedRangeSplit,
    TargetRangeSplit,
    OfflineMaximum,
    NoTargetProgress,
    ExplicitSessionRetry,
    ExplicitSessionMissingProgressRetry,
    GatewaySessionThrottle { range_on_response: Option<usize> },
    GatewaySessionEarlyHedge,
    MixedSessionEarlyHedge,
    TopologyUnavailable,
    EmptyTopology,
    ActivateBeforeRetry,
    ActivateBeforeHedge,
    SplitOnWrite,
    SplitOnRead,
    SplitOnConflict,
    SplitTopologyUnavailable,
}

#[derive(Debug)]
struct Observation {
    host: String,
    thin: bool,
    session: Option<String>,
    read_consistency_strategy: Option<u8>,
    consistency_level: Option<u8>,
    gateway_read_consistency_strategy: Option<String>,
    gateway_consistency_level: Option<String>,
    range_requests_at_send: usize,
}

#[derive(Debug)]
struct ScenarioClient {
    driver: Mutex<Weak<CosmosDriver>>,
    properties: Mutex<serde_json::Value>,
    scenario: Scenario,
    requests: Mutex<Vec<Observation>>,
    range_requests: AtomicUsize,
    item_requests: AtomicUsize,
    unrelated_range_split: AtomicBool,
    topology_unavailable: AtomicBool,
    response_token: Mutex<Option<String>>,
    response_gate: Mutex<Option<futures::channel::oneshot::Receiver<()>>>,
    range_gate: Mutex<Option<futures::channel::oneshot::Receiver<()>>>,
}

fn account_properties(regions: usize, thin_east: bool, thin_west: bool) -> serde_json::Value {
    let locations = serde_json::json!([
        {"name":"East US","databaseAccountEndpoint":"https://test-east.documents.azure.com/"},
        {"name":"West US","databaseAccountEndpoint":"https://test-west.documents.azure.com/"}
    ]);
    let reads = locations.as_array().unwrap()[..regions].to_vec();
    let thin: Vec<_> = [(thin_east, "East US", "east"), (thin_west, "West US", "west")]
        .into_iter()
        .filter(|(enabled, _, _)| *enabled)
        .map(|(_, name, suffix)| serde_json::json!({
            "name": name,
            "databaseAccountEndpoint": format!("https://test-{suffix}-thin.documents.azure.com:444/")
        }))
        .collect();
    serde_json::json!({
        "_self": "", "id": "test", "_rid": "test", "media": "//media/",
        "addresses": "//addresses/", "_dbs": "//dbs/",
        "readableLocations": reads,
        "writableLocations": [locations[0].clone()],
        "thinClientReadableLocations": thin,
        "thinClientWritableLocations": [],
        "enableMultipleWriteLocations": false,
        "userConsistencyPolicy": {"defaultConsistencyLevel":"Session"},
        "queryEngineConfiguration":"{}"
    })
}

impl ScenarioClient {
    async fn publish(&self, properties: serde_json::Value) {
        *self.properties.lock().unwrap() = properties.clone();
        let properties: AccountProperties = serde_json::from_value(properties).unwrap();
        let driver = self.driver.lock().unwrap().upgrade().unwrap();
        let properties = driver
            .runtime
            .account_metadata_cache()
            .get_or_refresh_with(
                AccountEndpoint::from(driver.account()),
                |_| true,
                || async { properties },
            )
            .await
            .unwrap();
        driver
            .location_state_store
            .sync_account_properties(properties, driver.location_state_store.default_endpoint());
    }
}

#[async_trait]
impl TransportClient for ScenarioClient {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let mut headers = Headers::new();
        if request.url.path() == "/" {
            return Ok(HttpResponse {
                status: 200,
                headers,
                body: serde_json::to_vec(&*self.properties.lock().unwrap()).unwrap(),
            });
        }
        if request.url.path().ends_with("/pkranges") {
            self.range_requests.fetch_add(1, Ordering::SeqCst);
            let gate = self.range_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.await.expect("test releases topology response");
            }
            if self.scenario == Scenario::TopologyUnavailable
                || self.topology_unavailable.load(Ordering::SeqCst)
            {
                return Ok(HttpResponse {
                    status: 400,
                    headers,
                    body: br#"{"code":"BadRequest","message":"topology unavailable"}"#.to_vec(),
                });
            }
            let split = self.unrelated_range_split.load(Ordering::SeqCst)
                || self.item_requests.load(Ordering::SeqCst) > 0
                    && matches!(
                        self.scenario,
                        Scenario::SplitOnWrite
                            | Scenario::SplitOnRead
                            | Scenario::SplitOnConflict
                            | Scenario::SplitTopologyUnavailable
                    );
            if split && self.scenario == Scenario::SplitTopologyUnavailable {
                return Ok(HttpResponse {
                    status: 400,
                    headers,
                    body: br#"{"code":"BadRequest","message":"topology unavailable"}"#.to_vec(),
                });
            }
            let etag = if split { "split-ranges" } else { "ranges" };
            headers.insert("etag", etag);
            return Ok(
                if request
                    .headers
                    .get_optional_str(&"if-none-match".into())
                    .is_some_and(|value| value == etag)
                {
                    HttpResponse {
                        status: 304,
                        headers,
                        body: Vec::new(),
                    }
                } else {
                    HttpResponse {
                        status: 200,
                        headers,
                        body: if self.scenario == Scenario::TargetRangeSplit && split {
                            br#"{"PartitionKeyRanges":[{"id":"2","minInclusive":"","maxExclusive":"20","parents":["0"]},{"id":"3","minInclusive":"20","maxExclusive":"FF","parents":["0"]}],"_count":2}"#.to_vec()
                        } else if self.scenario == Scenario::OfflineMaximum {
                            br#"{"PartitionKeyRanges":[{"id":"0","minInclusive":"","maxExclusive":"80"},{"id":"3","minInclusive":"80","maxExclusive":"FF","status":"offline"}],"_count":2}"#.to_vec()
                        } else if self.scenario == Scenario::UnrelatedRangeSplit && !split {
                            br#"{"PartitionKeyRanges":[{"id":"0","minInclusive":"","maxExclusive":"20"},{"id":"1","minInclusive":"20","maxExclusive":"FF"}],"_count":2}"#.to_vec()
                        } else if self.scenario == Scenario::UnrelatedRangeSplit {
                            br#"{"PartitionKeyRanges":[{"id":"0","minInclusive":"","maxExclusive":"20"},{"id":"2","minInclusive":"20","maxExclusive":"30","parents":["1"]},{"id":"3","minInclusive":"30","maxExclusive":"FF","parents":["1"]}],"_count":3}"#.to_vec()
                        } else if matches!(
                            self.scenario,
                            Scenario::OfflineTarget | Scenario::MixedSessionEarlyHedge
                        ) {
                            br#"{"PartitionKeyRanges":[{"id":"0","minInclusive":"","maxExclusive":"80","status":"offline"},{"id":"1","minInclusive":"80","maxExclusive":"FF"}],"_count":2}"#.to_vec()
                        } else if split {
                            br#"{"PartitionKeyRanges":[{"id":"1","minInclusive":"","maxExclusive":"80","parents":["0"]},{"id":"2","minInclusive":"80","maxExclusive":"FF","parents":["0"]}],"_count":2}"#.to_vec()
                        } else if self.scenario == Scenario::EmptyTopology {
                            br#"{"PartitionKeyRanges":[],"_count":0}"#.to_vec()
                        } else if matches!(
                            self.scenario,
                            Scenario::NoTargetProgress
                                | Scenario::ExplicitSessionMissingProgressRetry
                        ) {
                            br#"{"PartitionKeyRanges":[{"id":"0","minInclusive":"","maxExclusive":"80"},{"id":"1","minInclusive":"80","maxExclusive":"C0"},{"id":"2","minInclusive":"C0","maxExclusive":"FF"}],"_count":3}"#.to_vec()
                        } else if matches!(
                            self.scenario,
                            Scenario::ExplicitSession
                                | Scenario::MissingItem
                                | Scenario::SessionUnavailable
                                | Scenario::ExplicitSessionRetry
                                | Scenario::GatewaySessionThrottle { .. }
                                | Scenario::ActivateBeforeHedge
                        ) {
                            br#"{"PartitionKeyRanges":[{"id":"0","minInclusive":"","maxExclusive":"80"},{"id":"1","minInclusive":"80","maxExclusive":"FF"}],"_count":2}"#.to_vec()
                        } else {
                            br#"{"PartitionKeyRanges":[{"id":"0","minInclusive":"","maxExclusive":"FF","parents":[]}],"_count":1}"#.to_vec()
                        },
                    }
                },
            );
        }
        if request.url.path() == "/probe" {
            return Ok(HttpResponse {
                status: 200,
                headers,
                body: Vec::new(),
            });
        }

        let host = request.url.host_str().unwrap().to_owned();
        let thin = host.contains("-thin");
        let frame = thin.then(|| RntbdRequestFrame::read(request.body.as_ref().unwrap()).unwrap());
        let session = match &frame {
            Some(frame) => frame.metadata.iter().find_map(|token| {
                if RntbdRequestToken::try_from(token.id.0) == Ok(RntbdRequestToken::SessionToken) {
                    match &token.value {
                        TokenValue::String(value) => Some(value.clone()),
                        other => panic!("unexpected session token encoding: {other:?}"),
                    }
                } else {
                    None
                }
            }),
            None => request
                .headers
                .get_optional_str(&"x-ms-session-token".into())
                .map(str::to_owned),
        };
        let byte_token = |name| {
            frame.as_ref().and_then(|frame| {
                frame.metadata.iter().find_map(|token| {
                    if RntbdRequestToken::try_from(token.id.0) == Ok(name) {
                        match &token.value {
                            TokenValue::Byte(value) => Some(*value),
                            other => panic!("unexpected consistency encoding: {other:?}"),
                        }
                    } else {
                        None
                    }
                })
            })
        };
        self.requests.lock().unwrap().push(Observation {
            host,
            thin,
            session,
            read_consistency_strategy: byte_token(RntbdRequestToken::ReadConsistencyStrategy),
            consistency_level: byte_token(RntbdRequestToken::ConsistencyLevel),
            gateway_read_consistency_strategy: request
                .headers
                .get_optional_str(&"x-ms-cosmos-read-consistency-strategy".into())
                .map(str::to_owned),
            gateway_consistency_level: request
                .headers
                .get_optional_str(&"x-ms-consistency-level".into())
                .map(str::to_owned),
            range_requests_at_send: self.range_requests.load(Ordering::SeqCst),
        });
        let attempt = self.item_requests.fetch_add(1, Ordering::SeqCst);
        let activates = matches!(
            self.scenario,
            Scenario::ActivateBeforeRetry
                | Scenario::ActivateBeforeHedge
                | Scenario::ExplicitSessionRetry
        );
        if attempt == 0 && activates {
            self.publish(account_properties(2, true, true)).await;
        }
        let split = matches!(
            self.scenario,
            Scenario::SplitOnWrite
                | Scenario::SplitOnRead
                | Scenario::SplitOnConflict
                | Scenario::SplitTopologyUnavailable
        );
        let status = if matches!(
            self.scenario,
            Scenario::GatewaySessionThrottle { .. }
                | Scenario::GatewaySessionEarlyHedge
                | Scenario::MixedSessionEarlyHedge
        ) {
            let range_on_response = match self.scenario {
                Scenario::GatewaySessionThrottle { range_on_response } => range_on_response,
                _ => Some(0),
            };
            if range_on_response == Some(attempt) {
                headers.insert("x-ms-documentdb-partitionkeyrangeid", "0");
            }
            headers.insert("x-ms-retry-after-ms", "1");
            if attempt == 0
                && matches!(
                    self.scenario,
                    Scenario::GatewaySessionEarlyHedge | Scenario::MixedSessionEarlyHedge
                )
            {
                503
            } else if attempt < 2 {
                429
            } else {
                200
            }
        } else if self.scenario == Scenario::SessionUnavailable {
            headers.insert("x-ms-substatus", "1002");
            404
        } else if self.scenario == Scenario::MissingItem {
            404
        } else if split {
            headers.insert("x-ms-documentdb-partitionkeyrangeid", "1");
            if attempt == 0 {
                if self.scenario == Scenario::SplitOnConflict {
                    409
                } else if self.scenario == Scenario::SplitOnRead {
                    200
                } else {
                    201
                }
            } else {
                200
            }
        } else if attempt == 1 && self.scenario == Scenario::ActivateBeforeHedge {
            headers.insert("x-ms-documentdb-partitionkeyrangeid", "0");
            503
        } else if attempt == 0
            && (activates || self.scenario == Scenario::ExplicitSessionMissingProgressRetry)
        {
            503
        } else {
            if attempt == 2 && self.scenario == Scenario::ActivateBeforeHedge {
                // Keep the primary pending until the hedge wins and cancels it.
                return futures::future::pending().await;
            }
            200
        };
        let body = if status == 200 {
            br#"{"id":"one","pk":"key"}"#.to_vec()
        } else {
            b"{}".to_vec()
        };
        let response_session = self
            .response_token
            .lock()
            .unwrap()
            .clone()
            .or_else(|| {
                matches!(
                    self.scenario,
                    Scenario::ExplicitSession
                        | Scenario::MissingItem
                        | Scenario::SessionUnavailable
                        | Scenario::ExplicitSessionRetry
                        | Scenario::UnrelatedRangeSplit
                        | Scenario::TargetRangeSplit
                        | Scenario::GatewaySessionThrottle { .. }
                        | Scenario::GatewaySessionEarlyHedge
                        | Scenario::MixedSessionEarlyHedge
                )
                .then(|| "0:1#900#1=90".to_owned())
            })
            .or_else(|| split.then(|| "1:1#300#1=30".into()));
        if let Some(token) = response_session.as_ref() {
            headers.insert("x-ms-session-token", token.clone());
        }
        let response_gate = self.response_gate.lock().unwrap().take();
        if let Some(gate) = response_gate {
            gate.await.expect("test releases the response");
        }
        if let Some(frame) = frame {
            let range = headers.get_optional_str(&"x-ms-documentdb-partitionkeyrangeid".into());
            let wire_token = response_session.map(|token| match token.split_once(':') {
                Some((id, value)) if Some(id) == range && !value.contains(',') => value.to_owned(),
                _ => token,
            });
            Ok(thin_response(
                if self.scenario == Scenario::SessionUnavailable {
                    status_codes::READ_SESSION_NOT_AVAILABLE
                } else {
                    CosmosStatus::new(StatusCode::from(status))
                },
                frame.activity_id,
                body,
                wire_token,
                range.map(str::to_owned),
            ))
        } else {
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        }
    }
}

fn thin_response(
    status: CosmosStatus,
    activity_id: Uuid,
    body: Vec<u8>,
    session_token: Option<String>,
    partition_key_range_id: Option<String>,
) -> HttpResponse {
    let response = RntbdResponse {
        status,
        activity_id,
        body,
        continuation_token: None,
        etag: None,
        retry_after_ms: None,
        last_state_change_date_time: None,
        storage_max_resource_quota: None,
        storage_resource_quota_usage: None,
        schema_version: None,
        lsn: None,
        item_count: None,
        request_charge: None,
        backend_request_duration_ms: None,
        owner_full_name: None,
        owner_id: None,
        quorum_acked_lsn: None,
        current_write_quorum: None,
        current_replica_set_size: None,
        partition_key_range_id,
        xp_role: None,
        number_of_read_regions: None,
        item_lsn: None,
        global_committed_lsn: None,
        local_lsn: None,
        quorum_acked_local_lsn: None,
        item_local_lsn: None,
        transport_request_id: None,
        session_token,
        query_metrics: None,
        index_utilization: None,
        query_execution_info: None,
        pending_pk_delete: None,
        physical_partition_id: None,
        conflict_resolved_timestamp: None,
    };
    let mut body = Vec::new();
    response.write(&mut body).unwrap();
    HttpResponse {
        status: 200,
        headers: Headers::new(),
        body,
    }
}

#[derive(Debug)]
struct ScenarioFactory(Arc<ScenarioClient>);

impl HttpClientFactory for ScenarioFactory {
    fn build(
        &self,
        _: &ConnectionPoolOptions,
        _: HttpClientConfig,
    ) -> crate::error::Result<Arc<dyn TransportClient>> {
        Ok(self.0.clone())
    }
}

async fn setup(
    properties: serde_json::Value,
    scenario: Scenario,
) -> (Arc<CosmosDriver>, Arc<ScenarioClient>, CosmosOperation) {
    setup_with_topology_mode(properties, scenario, PartitionTopologyCacheMode::Lazy).await
}

async fn setup_with_topology_mode(
    properties: serde_json::Value,
    scenario: Scenario,
    topology_mode: PartitionTopologyCacheMode,
) -> (Arc<CosmosDriver>, Arc<ScenarioClient>, CosmosOperation) {
    let token = if matches!(
        scenario,
        Scenario::SplitOnWrite
            | Scenario::SplitOnRead
            | Scenario::SplitOnConflict
            | Scenario::SplitTopologyUnavailable
    ) {
        "0:1#100#1=10"
    } else {
        COMPOSITE_TOKEN
    };
    setup_with_session_token(properties, scenario, topology_mode, Some(token)).await
}

async fn setup_with_session_token(
    properties: serde_json::Value,
    scenario: Scenario,
    topology_mode: PartitionTopologyCacheMode,
    token: Option<&str>,
) -> (Arc<CosmosDriver>, Arc<ScenarioClient>, CosmosOperation) {
    let client = Arc::new(ScenarioClient {
        driver: Mutex::new(Weak::new()),
        properties: Mutex::new(properties.clone()),
        scenario,
        requests: Mutex::new(Vec::new()),
        range_requests: AtomicUsize::new(0),
        item_requests: AtomicUsize::new(0),
        unrelated_range_split: AtomicBool::new(false),
        topology_unavailable: AtomicBool::new(false),
        response_token: Mutex::new(None),
        response_gate: Mutex::new(None),
        range_gate: Mutex::new(None),
    });
    let runtime = CosmosDriverRuntimeBuilder::new()
        .with_http_client_factory(Arc::new(ScenarioFactory(client.clone())))
        .with_connection_pool(
            ConnectionPoolOptions::builder()
                .with_is_http2_allowed(true)
                .with_gateway_v2_disabled(false)
                .build()
                .unwrap(),
        )
        .build()
        .await
        .unwrap();
    let account = AccountReference::with_account_key(
        Url::parse("https://test.documents.azure.com/").unwrap(),
        "dGVzdA==",
    );
    let driver = CosmosDriver::new(
        runtime,
        DriverOptions::builder(account.clone())
            .with_preferred_regions(vec![Region::new("East US"), Region::new("West US")])
            .with_partition_failover_options(
                PartitionFailoverOptions::builder()
                    .with_partition_topology_cache_mode(topology_mode)
                    .with_circuit_breaker_enabled(false)
                    .build()
                    .unwrap(),
            )
            .build(),
    )
    .unwrap();
    *client.driver.lock().unwrap() = Arc::downgrade(&driver);
    client.publish(properties).await;
    driver.initialized.store(true, Ordering::Release);
    let properties = ContainerProperties {
        id: "items".into(),
        partition_key: serde_json::from_str(r#"{"paths":["/pk"],"version":2}"#).unwrap(),
        vector_embedding_policy: None,
        system_properties: Default::default(),
    };
    let container = ContainerReference::new(
        account,
        "db",
        "-NY+AA==",
        "items",
        "-NY+AJoR+cc=",
        &properties,
    );
    driver
        .runtime
        .container_cache()
        .put(container.clone())
        .await;
    let operation = CosmosOperation::read_item(ItemReference::from_name(
        &container,
        PartitionKey::from("key"),
        "one".to_owned(),
    ));
    if let Some(token) = token {
        driver.session_manager.capture_session_token(
            &operation,
            &CosmosResponseHeaders {
                session_token: Some(SessionToken::new(token.to_owned())),
                ..Default::default()
            },
        );
    }
    (driver, client, operation)
}

fn options(hedging: bool) -> OperationOptions {
    OperationOptions {
        hedging_enabled: Some(hedging),
        max_failover_retry_count: Some(6),
        availability_strategy: Some(AvailabilityStrategy::Hedging(HedgingStrategy::new(
            HedgeThreshold::new(Duration::from_millis(1)).unwrap(),
        ))),
        ..Default::default()
    }
}

fn hold_topology_response(client: &ScenarioClient) -> futures::channel::oneshot::Sender<()> {
    let (release, gate) = futures::channel::oneshot::channel();
    *client.range_gate.lock().unwrap() = Some(gate);
    release
}

/// Releases a held background refresh and waits until the cache publishes its result.
async fn finish_background_refresh(
    driver: &CosmosDriver,
    container: &ContainerReference,
    release: futures::channel::oneshot::Sender<()>,
) {
    let refresh = driver
        .pk_range_cache
        .pending_fill(container)
        .expect("stale topology starts a background refresh");
    let _ = release.send(());
    tokio::time::timeout(Duration::from_secs(2), refresh)
        .await
        .expect("background refresh completes once released");
}

#[tokio::test]
async fn stale_topology_gateway_first_send_preserves_target_progress() {
    let (driver, client, read) = setup(
        account_properties(1, false, false),
        Scenario::UnrelatedRangeSplit,
    )
    .await;
    driver
        .resolve_all_partition_key_ranges(read.container().unwrap(), true)
        .await
        .unwrap()
        .unwrap();
    let fetches = client.range_requests.load(Ordering::SeqCst);
    assert!(fetches > 0);
    client.unrelated_range_split.store(true, Ordering::SeqCst);
    let release = hold_topology_response(&client);
    let read = read.with_session_token("2:1#7,0:1#99");
    let mut request_options = options(false);
    request_options.session_capturing_disabled = Some(true);
    request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
    let response = driver
        .execute_singleton_operation(read.clone(), request_options)
        .await
        .unwrap();
    assert_eq!(
        response
            .headers()
            .session_token
            .as_ref()
            .map(SessionToken::as_str),
        Some("0:1#900#1=90")
    );

    assert_eq!(response.status(), StatusCode::Ok);
    {
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].thin);
        assert_eq!(requests[0].session.as_deref(), Some("0:1#99"));
        // The held background refresh may have started, but cannot finish before the send.
        assert!(requests[0].range_requests_at_send <= fetches + 1);
        assert_eq!(
            requests[0].gateway_read_consistency_strategy.as_deref(),
            Some("Session")
        );
        assert_session_token_fallback(&response.diagnostics().requests()[0], None);
    }
    finish_background_refresh(&driver, read.container().unwrap(), release).await;
    assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 2);
    assert_eq!(
        driver
            .session_manager
            .resolve_session_token(&read, None, None)
            .unwrap()
            .as_str(),
        COMPOSITE_TOKEN
    );
}

#[tokio::test]
async fn both_gateways_scope_before_validating_unrelated_values() {
    for v2 in [false, true] {
        for capturing_disabled in [false, true] {
            for original in [
                "2:1#7,0:1#99",
                "2:1#7,0 :1#99",
                "2:1#7,0: 1#99",
                "0:1#99,2:1#7",
                "1:bad,0:1#99",
                "1:1#7,1:1#8,0:1#99",
                "1:1#7#1=6#1=5,0:1#99",
                "garbage,0:1#99,",
            ] {
                for custom_header in [false, true] {
                    let (driver, client, read) = setup(
                        account_properties(1, v2, false),
                        Scenario::UnrelatedRangeSplit,
                    )
                    .await;
                    driver
                        .resolve_all_partition_key_ranges(read.container().unwrap(), false)
                        .await
                        .unwrap();
                    client.unrelated_range_split.store(true, Ordering::SeqCst);
                    let fetches = client.range_requests.load(Ordering::SeqCst);
                    // Child 2 is newer than the snapshot, so it starts a background refresh.
                    let lagging = original.contains("2:");
                    let release = hold_topology_response(&client);
                    let mut request_options = options(false);
                    request_options.session_capturing_disabled = Some(capturing_disabled);
                    request_options.read_consistency_strategy =
                        Some(ReadConsistencyStrategy::Session);
                    let read = if custom_header {
                        request_options.custom_headers = Some(
                            [(
                                HeaderName::from_static(
                                    crate::models::request_header_names::SESSION_TOKEN,
                                ),
                                HeaderValue::from(original),
                            )]
                            .into_iter()
                            .collect(),
                        );
                        read
                    } else {
                        read.with_session_token(original)
                    };
                    let response = driver
                        .execute_singleton_operation(read.clone(), request_options)
                        .await
                        .unwrap();
                    assert_eq!(
                        response
                            .headers()
                            .session_token
                            .as_ref()
                            .map(SessionToken::as_str),
                        Some("0:1#900#1=90")
                    );
                    assert_session_token_fallback(&response.diagnostics_ref().requests()[0], None);
                    if lagging {
                        finish_background_refresh(&driver, read.container().unwrap(), release)
                            .await;
                    } else {
                        assert!(driver
                            .pk_range_cache
                            .pending_fill(read.container().unwrap())
                            .is_none());
                    }
                    assert_eq!(
                        client.range_requests.load(Ordering::SeqCst),
                        fetches + if lagging { 2 } else { 0 }
                    );
                    let requests = client.requests.lock().unwrap();
                    assert_eq!(requests.len(), 1);
                    assert_eq!(requests[0].thin, v2);
                    assert_eq!(requests[0].session.as_deref(), Some("0:1#99"), "{original}");
                    assert!(requests[0].range_requests_at_send <= fetches + usize::from(lagging));
                    if v2 {
                        assert_ne!(requests[0].read_consistency_strategy, Some(0x01));
                    } else {
                        assert_eq!(
                            requests[0].gateway_read_consistency_strategy.as_deref(),
                            Some("Session")
                        );
                    }
                    assert_eq!(
                        driver
                            .session_manager
                            .resolve_session_token(&read, None, None)
                            .unwrap()
                            .as_str(),
                        if capturing_disabled {
                            COMPOSITE_TOKEN
                        } else {
                            "0:1#900#1=90,1:1#200#1=20"
                        }
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn both_gateways_refresh_only_when_target_lineage_has_no_progress() {
    for v2 in [false, true] {
        // Background refreshes do not delay the send; blocking refreshes do.
        for (token, automatic, expected, refreshes, background) in [
            ("2:1#120", false, "2:1#120", 0, false),
            ("2:1#120", true, "2:1#120", 2, false),
            ("2:1#120,3:1#8", false, "2:1#120", 2, false),
            ("0:1#30,2:1#120", false, "0:1#30", 0, true),
            ("0:1#30,2:1#120", true, "0:1#30", 0, true),
        ] {
            let (driver, client, read) = setup_with_session_token(
                account_properties(1, v2, false),
                Scenario::TargetRangeSplit,
                PartitionTopologyCacheMode::Lazy,
                Some(token),
            )
            .await;
            driver
                .resolve_all_partition_key_ranges(read.container().unwrap(), false)
                .await
                .unwrap();
            let container = read.container().unwrap().clone();
            let fetches = client.range_requests.load(Ordering::SeqCst);
            client.unrelated_range_split.store(true, Ordering::SeqCst);
            let release = background.then(|| hold_topology_response(&client));
            let mut request_options = options(false);
            request_options.session_capturing_disabled = Some(!automatic);
            request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
            let read = if automatic {
                read
            } else {
                read.with_session_token(token)
            };
            let response = driver
                .execute_singleton_operation(read, request_options)
                .await
                .unwrap();

            match release {
                Some(release) => finish_background_refresh(&driver, &container, release).await,
                None => assert!(driver.pk_range_cache.pending_fill(&container).is_none()),
            }
            assert_eq!(
                client.range_requests.load(Ordering::SeqCst),
                fetches + refreshes + if background { 2 } else { 0 }
            );
            let attempts = response.diagnostics_ref().requests();
            assert_eq!(attempts.len(), 1);
            assert_session_token_fallback(&attempts[0], None);
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].thin, v2);
            assert_eq!(requests[0].session.as_deref(), Some(expected));
            if background {
                assert!(requests[0].range_requests_at_send <= fetches + 1);
            } else {
                assert_eq!(requests[0].range_requests_at_send, fetches + refreshes);
            }
            if v2 {
                assert_ne!(requests[0].read_consistency_strategy, Some(0x01));
            } else {
                assert_eq!(
                    requests[0].gateway_read_consistency_strategy.as_deref(),
                    Some("Session")
                );
            }
        }
    }
}

#[tokio::test]
async fn unchanged_topology_refresh_scopes_or_omits_progress_on_both_gateways() {
    for v2 in [false, true] {
        for automatic in [false, true] {
            for target_progress in [false, true] {
                let token = if target_progress {
                    "0:1#99,unknown:1#7"
                } else {
                    "unknown:1#7,other:1#8"
                };
                let (driver, client, read) = setup_with_session_token(
                    account_properties(1, v2, false),
                    Scenario::Success,
                    PartitionTopologyCacheMode::Lazy,
                    Some(token),
                )
                .await;
                driver
                    .resolve_all_partition_key_ranges(read.container().unwrap(), false)
                    .await
                    .unwrap();
                let fetches = client.range_requests.load(Ordering::SeqCst);
                let read = if automatic {
                    read
                } else {
                    read.with_session_token(token)
                };
                let mut request_options = options(false);
                request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
                let container = read.container().unwrap().clone();
                for call in 1..=2 {
                    // Usable progress sends first; the unknown ID refreshes in the background.
                    let release = target_progress.then(|| hold_topology_response(&client));
                    let response = driver
                        .execute_singleton_operation(read.clone(), request_options.clone())
                        .await
                        .unwrap();
                    let fallback = !target_progress;
                    assert_session_token_fallback(
                        &response.diagnostics_ref().requests()[0],
                        fallback.then_some("session_downgraded_to_eventual"),
                    );
                    if let Some(release) = release {
                        finish_background_refresh(&driver, &container, release).await;
                    }
                    // Each call refreshes once: blocking without target progress, else in background.
                    let expected_fetches = fetches + call;
                    assert_eq!(
                        client.range_requests.load(Ordering::SeqCst),
                        expected_fetches
                    );
                    let requests = client.requests.lock().unwrap();
                    let request = requests.last().unwrap();
                    assert_eq!(request.thin, v2);
                    assert_eq!(
                        request.session.as_deref(),
                        target_progress.then_some("0:1#99")
                    );
                    if !target_progress {
                        assert_eq!(request.range_requests_at_send, expected_fetches);
                    }
                    if v2 {
                        assert_eq!(request.read_consistency_strategy, Some(0x02));
                    } else {
                        assert_eq!(
                            request.gateway_read_consistency_strategy.as_deref(),
                            Some("Session")
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn concurrent_automatic_and_explicit_requests_share_a_topology_refresh() {
    for v2 in [false, true] {
        let token = "2:1#120,3:1#8";
        let (driver, client, read) = setup_with_session_token(
            account_properties(1, v2, false),
            Scenario::TargetRangeSplit,
            PartitionTopologyCacheMode::Lazy,
            Some(token),
        )
        .await;
        driver
            .resolve_all_partition_key_ranges(read.container().unwrap(), false)
            .await
            .unwrap();
        let fetches = client.range_requests.load(Ordering::SeqCst);
        client.unrelated_range_split.store(true, Ordering::SeqCst);
        let (release, gate) = futures::channel::oneshot::channel();
        *client.range_gate.lock().unwrap() = Some(gate);
        let mut automatic =
            Box::pin(driver.execute_singleton_operation(read.clone(), options(false)));
        let mut explicit_options = options(false);
        explicit_options.session_capturing_disabled = Some(true);
        let mut explicit = Box::pin(
            driver.execute_singleton_operation(read.with_session_token(token), explicit_options),
        );
        assert!(futures::poll!(automatic.as_mut()).is_pending());
        tokio::time::timeout(Duration::from_secs(2), async {
            while client.range_requests.load(Ordering::SeqCst) == fetches {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(futures::poll!(explicit.as_mut()).is_pending());
        assert!(client.requests.lock().unwrap().is_empty());
        release.send(()).unwrap();
        let (automatic, explicit) = futures::join!(automatic, explicit);
        for response in [automatic.unwrap(), explicit.unwrap()] {
            assert_session_token_fallback(&response.diagnostics_ref().requests()[0], None);
        }
        assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 2);
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_eq!(request.thin, v2);
            assert_eq!(request.session.as_deref(), Some("2:1#120"));
        }
    }
}

#[tokio::test]
async fn failed_warm_session_refresh_uses_structured_fallback_for_all_callers() {
    for v2 in [false, true] {
        for explicit_first in [false, true] {
            let token = "unknown:1#7,other:1#8";
            let (driver, client, read) = setup_with_session_token(
                account_properties(1, v2, false),
                Scenario::Success,
                PartitionTopologyCacheMode::Lazy,
                Some(token),
            )
            .await;
            driver
                .resolve_all_partition_key_ranges(read.container().unwrap(), false)
                .await
                .unwrap();
            let previous = driver
                .pk_range_cache
                .cached_routing_map(read.container().unwrap())
                .await
                .unwrap()
                .unwrap();
            client.topology_unavailable.store(true, Ordering::SeqCst);
            let mut fetches = client.range_requests.load(Ordering::SeqCst);
            let mut request_options = options(false);
            request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
            for (call, refresh_requests) in [2, 1].into_iter().enumerate() {
                let (release, gate) = futures::channel::oneshot::channel();
                *client.range_gate.lock().unwrap() = Some(gate);
                let mut automatic = Box::pin(
                    driver.execute_singleton_operation(read.clone(), request_options.clone()),
                );
                let mut explicit = Box::pin(driver.execute_singleton_operation(
                    read.clone().with_session_token(token),
                    request_options.clone(),
                ));
                if explicit_first {
                    assert!(futures::poll!(explicit.as_mut()).is_pending());
                } else {
                    assert!(futures::poll!(automatic.as_mut()).is_pending());
                }
                tokio::time::timeout(Duration::from_secs(2), async {
                    while client.range_requests.load(Ordering::SeqCst) == fetches {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .unwrap();
                assert!(futures::poll!(automatic.as_mut()).is_pending());
                assert!(futures::poll!(explicit.as_mut()).is_pending());
                assert_eq!(client.item_requests.load(Ordering::SeqCst), call * 2);
                release.send(()).unwrap();
                let (automatic, explicit) = futures::join!(automatic, explicit);
                for response in [automatic.unwrap(), explicit.unwrap()] {
                    assert_session_token_fallback(
                        &response.diagnostics_ref().requests()[0],
                        Some("session_downgraded_to_eventual"),
                    );
                }
                fetches += refresh_requests;
                assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches);
                let retained = driver
                    .pk_range_cache
                    .cached_routing_map(read.container().unwrap())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(retained.ranges(), previous.ranges());
                assert_eq!(retained.change_feed_next_if_none_match, None);
                let requests = client.requests.lock().unwrap();
                assert_eq!(requests.len(), (call + 1) * 2);
                for request in &requests[call * 2..] {
                    assert_eq!(request.thin, v2);
                    assert_eq!(request.session, None);
                    if v2 {
                        assert_eq!(request.read_consistency_strategy, Some(0x02));
                    } else {
                        assert_eq!(
                            request.gateway_read_consistency_strategy.as_deref(),
                            Some("Session")
                        );
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn automatic_topology_failures_use_structured_fallback() {
    for v2 in [false, true] {
        for scenario in [
            Scenario::TopologyUnavailable,
            Scenario::EmptyTopology,
            Scenario::OfflineTarget,
        ] {
            let (driver, client, read) = setup(account_properties(1, v2, false), scenario).await;
            let response = driver
                .execute_singleton_operation(read, options(false))
                .await
                .unwrap();
            assert_session_token_fallback(
                &response.diagnostics_ref().requests()[0],
                Some("session_downgraded_to_eventual"),
            );
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].thin, v2);
            assert_eq!(requests[0].session, None);
            if v2 {
                assert_eq!(requests[0].read_consistency_strategy, None);
                assert_eq!(requests[0].consistency_level, Some(0x02));
            } else {
                assert_eq!(
                    requests[0].gateway_read_consistency_strategy.as_deref(),
                    None
                );
                assert_eq!(requests[0].gateway_consistency_level, None);
            }
            assert!(client.range_requests.load(Ordering::SeqCst) > 0);
        }
    }
}

#[tokio::test]
async fn batch_and_multi_write_require_bootstrap_only_for_explicit_compounds() {
    let compound = "unknown:1#20,2:1#30";
    let single = "2:1#30";
    for v2 in [false, true] {
        for (explicit, expected) in [
            (None, None),
            (Some(compound), None),
            (Some(single), Some(single)),
        ] {
            for (batch, multi_write) in [(true, false), (true, true), (false, true)] {
                let mut properties = account_properties(1, v2, false);
                properties["enableMultipleWriteLocations"] = multi_write.into();
                properties["thinClientWritableLocations"] =
                    properties["thinClientReadableLocations"].clone();
                let (driver, client, read) = setup_with_session_token(
                    properties,
                    Scenario::TopologyUnavailable,
                    PartitionTopologyCacheMode::Lazy,
                    Some(compound),
                )
                .await;
                let container = read.container().unwrap().clone();
                let operation = if batch {
                    CosmosOperation::batch(container, PartitionKey::from("key"))
                        .with_body(br#"[{"operationType":"Read","id":"one"}]"#.to_vec())
                } else {
                    CosmosOperation::create_item(ItemReference::from_name(
                        &container,
                        PartitionKey::from("key"),
                        "one",
                    ))
                    .with_body(br#"{"id":"one","pk":"key"}"#.to_vec())
                };
                let operation = if let Some(token) = explicit {
                    operation.with_session_token(token)
                } else {
                    operation
                };
                let result = driver
                    .execute_singleton_operation(operation, options(false))
                    .await;
                if explicit == Some(compound) {
                    assert_eq!(
                        result.unwrap_err().status().status_code(),
                        StatusCode::BadRequest
                    );
                    assert_eq!(client.range_requests.load(Ordering::SeqCst), 1);
                    assert_eq!(client.item_requests.load(Ordering::SeqCst), 0);
                    continue;
                }
                let response = result.unwrap();
                assert_session_token_fallback(
                    &response.diagnostics_ref().requests()[0],
                    expected.is_none().then_some("consistency_unchanged"),
                );
                assert_eq!(
                    client.range_requests.load(Ordering::SeqCst),
                    usize::from(expected.is_none())
                );
                let requests = client.requests.lock().unwrap();
                assert_eq!(requests.len(), 1);
                let request = &requests[0];
                assert_eq!(request.thin, v2);
                assert_eq!(request.session.as_deref(), expected);
                if v2 {
                    assert_eq!(request.read_consistency_strategy, None);
                    assert_eq!(request.consistency_level, Some(0x02));
                } else {
                    assert_eq!(request.gateway_read_consistency_strategy, None);
                    assert_eq!(request.gateway_consistency_level, None);
                }
            }
        }
    }
}

#[tokio::test]
async fn batch_bootstrap_ignores_read_strategy_on_cold_and_warm_maps() {
    for v2 in [false, true] {
        let mut properties = account_properties(1, v2, false);
        properties["thinClientWritableLocations"] =
            properties["thinClientReadableLocations"].clone();
        let (driver, client, read) = setup(properties, Scenario::Success).await;
        let batch =
            CosmosOperation::batch(read.container().unwrap().clone(), PartitionKey::from("key"))
                .with_body(br#"[{"operationType":"Read","id":"one"}]"#.to_vec())
                .with_session_token(COMPOSITE_TOKEN);
        let mut request_options = options(false);
        request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::GlobalStrong);
        for _ in 0..2 {
            driver
                .execute_singleton_operation(batch.clone(), request_options.clone())
                .await
                .unwrap();
        }
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].range_requests_at_send > 0);
        assert_eq!(
            requests[1].range_requests_at_send,
            requests[0].range_requests_at_send
        );
        for request in requests.iter() {
            assert_eq!(request.thin, v2);
            assert_eq!(request.session.as_deref(), Some(SCOPED_TOKEN));
            assert_eq!(request.gateway_read_consistency_strategy, None);
            assert_eq!(request.read_consistency_strategy, None);
        }
    }
}

#[tokio::test]
async fn automatic_preparation_formats_only_target_lineage_progress() {
    for v2 in [false, true] {
        for target_progress in [false, true] {
            let token = ((if target_progress { 0 } else { 1 })..128)
                .map(|id| format!("{id}:1#99"))
                .collect::<Vec<_>>()
                .join(",");
            let (driver, client, read) = setup_with_session_token(
                account_properties(1, v2, false),
                Scenario::Success,
                PartitionTopologyCacheMode::Lazy,
                Some(&token),
            )
            .await;
            driver
                .resolve_all_partition_key_ranges(read.container().unwrap(), false)
                .await
                .unwrap();
            let container = read.container().unwrap().clone();
            let fetches = client.range_requests.load(Ordering::SeqCst);
            assert_eq!(driver.session_manager.composite_token_build_count(), 0);
            // Target progress sends first; cached IDs above the map refresh in the background.
            let release = target_progress.then(|| hold_topology_response(&client));
            let response = driver
                .execute_singleton_operation(read, options(false))
                .await
                .unwrap();
            assert_eq!(driver.session_manager.composite_token_build_count(), 0);
            if let Some(release) = release {
                finish_background_refresh(&driver, &container, release).await;
            }
            assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 1);
            assert_session_token_fallback(
                &response.diagnostics_ref().requests()[0],
                (!target_progress).then_some("session_downgraded_to_eventual"),
            );
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].thin, v2);
            assert_eq!(
                requests[0].session.as_deref(),
                target_progress.then_some("0:1#99")
            );
        }
    }
}

#[tokio::test]
async fn automatic_selected_mixed_token_kinds_fall_back_without_refreshing() {
    for v2 in [false, true] {
        let (driver, client, read) = setup_with_session_token(
            account_properties(1, v2, false),
            Scenario::TargetRangeSplit,
            PartitionTopologyCacheMode::Lazy,
            Some("0:5,2:1#100"),
        )
        .await;
        client.unrelated_range_split.store(true, Ordering::SeqCst);
        driver
            .resolve_all_partition_key_ranges(read.container().unwrap(), false)
            .await
            .unwrap();
        let fetches = client.range_requests.load(Ordering::SeqCst);
        let response = driver
            .execute_singleton_operation(read, session_options(true))
            .await
            .unwrap();
        assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches);
        assert_session_token_fallback(
            &response.diagnostics_ref().requests()[0],
            Some("session_downgraded_to_eventual"),
        );
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_session_read(&requests[0], v2, None);
    }
}

#[tokio::test]
async fn session_topology_deadlines_and_cancellation_never_dispatch_a_fallback_request() {
    for v2 in [false, true] {
        for automatic in [false, true] {
            for warm in [false, true] {
                for cancel in [false, true] {
                    let token = "unknown:1#7,other:1#8";
                    let (driver, client, read) = setup_with_session_token(
                        account_properties(1, v2, false),
                        Scenario::Success,
                        PartitionTopologyCacheMode::Lazy,
                        Some(token),
                    )
                    .await;
                    let container = read.container().unwrap().clone();
                    if warm {
                        driver
                            .resolve_all_partition_key_ranges(&container, false)
                            .await
                            .unwrap();
                    }
                    let fetches = client.range_requests.load(Ordering::SeqCst);
                    let (release, gate) = futures::channel::oneshot::channel();
                    *client.range_gate.lock().unwrap() = Some(gate);
                    let mut request_options = options(false);
                    request_options.end_to_end_latency_policy =
                        Some(EndToEndOperationLatencyPolicy::new(Duration::from_secs(1)));
                    let read = if automatic {
                        read
                    } else {
                        read.with_session_token(token)
                    };
                    let mut request =
                        Box::pin(driver.execute_singleton_operation(read, request_options));
                    assert!(futures::poll!(request.as_mut()).is_pending());
                    tokio::time::timeout(Duration::from_secs(2), async {
                        while client.range_requests.load(Ordering::SeqCst) == fetches {
                            tokio::task::yield_now().await;
                        }
                    })
                    .await
                    .unwrap();
                    if cancel {
                        drop(request);
                    } else {
                        let error = tokio::time::timeout(Duration::from_secs(3), request)
                            .await
                            .unwrap()
                            .unwrap_err();
                        assert_eq!(
                            error.status().sub_status(),
                            Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT)
                        );
                    }
                    assert!(client.requests.lock().unwrap().is_empty());
                    assert_eq!(
                        driver
                            .pk_range_cache
                            .cached_routing_map(&container)
                            .await
                            .unwrap()
                            .is_some(),
                        warm
                    );
                    release.send(()).unwrap();
                    let retained = driver
                        .load_session_token_routing_map(&container, options(false), None, false)
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(!retained.ranges().is_empty());
                    assert_eq!(
                        client.range_requests.load(Ordering::SeqCst),
                        fetches + if warm { 1 } else { 2 }
                    );
                    assert!(client.requests.lock().unwrap().is_empty());
                }
            }
        }
    }
}

#[tokio::test]
async fn automatic_scoping_skips_metadata_when_inactive_or_without_cached_progress() {
    for v2 in [false, true] {
        for case in ["empty", "capture_disabled", "eventual", "write"] {
            let mut properties = account_properties(1, v2, false);
            if v2 {
                properties["thinClientWritableLocations"] =
                    properties["thinClientReadableLocations"].clone();
            }
            let (driver, client, read) = setup_with_session_token(
                properties,
                Scenario::TopologyUnavailable,
                PartitionTopologyCacheMode::Lazy,
                (case != "empty").then_some(COMPOSITE_TOKEN),
            )
            .await;
            let mut request_options = options(false);
            request_options.session_capturing_disabled = Some(case == "capture_disabled");
            if case == "eventual" {
                request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Eventual);
            }
            let operation = if case == "write" {
                CosmosOperation::create_item(ItemReference::from_name(
                    read.container().unwrap(),
                    PartitionKey::from("key"),
                    "one",
                ))
                .with_body(br#"{"id":"one","pk":"key"}"#.to_vec())
            } else {
                read
            };
            let response = driver
                .execute_singleton_operation(operation, request_options)
                .await
                .unwrap();
            assert_session_token_fallback(&response.diagnostics_ref().requests()[0], None);
            assert_eq!(client.range_requests.load(Ordering::SeqCst), 0);
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].session, None);
            assert_eq!(requests[0].thin, v2);
        }
    }
}

#[tokio::test]
async fn both_gateways_refresh_once_before_sending_or_omitting_missing_target_progress() {
    for v2 in [false, true] {
        for useful_refresh in [false, true] {
            for hedging in [false, true] {
                for strategy in [
                    ReadConsistencyStrategy::Session,
                    ReadConsistencyStrategy::Eventual,
                ] {
                    let session = strategy == ReadConsistencyStrategy::Session;
                    let (driver, client, read) =
                        setup(account_properties(2, v2, v2), Scenario::TargetRangeSplit).await;
                    driver
                        .resolve_all_partition_key_ranges(read.container().unwrap(), false)
                        .await
                        .unwrap();
                    let fetches = client.range_requests.load(Ordering::SeqCst);
                    client
                        .unrelated_range_split
                        .store(useful_refresh, Ordering::SeqCst);
                    let read = read.with_session_token("2:1#120,1:1#8");
                    let (_release, gate) = futures::channel::oneshot::channel();
                    if hedging {
                        *client.response_gate.lock().unwrap() = Some(gate);
                    }
                    let mut request_options = options(hedging);
                    request_options.session_capturing_disabled = Some(true);
                    request_options.read_consistency_strategy = Some(strategy);
                    let response = driver
                        .execute_singleton_operation(read.clone(), request_options)
                        .await
                        .unwrap();
                    // A changed map drains one 200 page plus a 304; an unchanged refresh is one 304.
                    assert_eq!(
                        client.range_requests.load(Ordering::SeqCst) - fetches,
                        if !session {
                            0
                        } else if useful_refresh {
                            2
                        } else {
                            1
                        }
                    );
                    for attempt in response.diagnostics_ref().requests().iter() {
                        assert_session_token_fallback(
                            attempt,
                            (session && !useful_refresh)
                                .then_some("session_downgraded_to_eventual"),
                        );
                    }
                    let requests = client.requests.lock().unwrap();
                    assert_eq!(requests.len(), if hedging { 2 } else { 1 });
                    for request in requests.iter() {
                        assert_eq!(request.thin, v2);
                        assert_eq!(
                            request.session.as_deref(),
                            (session && useful_refresh).then_some("2:1#120")
                        );
                        assert_eq!(
                            request.range_requests_at_send,
                            client.range_requests.load(Ordering::SeqCst)
                        );
                        let eventual = strategy == ReadConsistencyStrategy::Eventual;
                        if v2 {
                            assert_eq!(
                                request.read_consistency_strategy,
                                strategy.rntbd_wire_byte()
                            );
                        } else {
                            assert_eq!(
                                request.gateway_read_consistency_strategy.as_deref(),
                                Some(if eventual { "Eventual" } else { "Session" })
                            );
                        }
                    }
                    assert_eq!(
                        driver
                            .session_manager
                            .resolve_session_token(&read, None, None)
                            .unwrap()
                            .as_str(),
                        COMPOSITE_TOKEN
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn explicit_compound_tokens_scope_on_both_hedge_legs_independently_of_capture() {
    for mode in [
        PartitionTopologyCacheMode::Eager,
        PartitionTopologyCacheMode::Lazy,
    ] {
        for disabled in [false, true] {
            for hedging in [false, true] {
                let (driver, client, read) = setup_with_topology_mode(
                    account_properties(2, true, true),
                    Scenario::ExplicitSession,
                    mode,
                )
                .await;
                driver
                    .resolve_all_partition_key_ranges(read.container().unwrap(), true)
                    .await
                    .unwrap()
                    .unwrap();
                let fetches = client.range_requests.load(Ordering::SeqCst);
                let original = "0:1#10#1=9,1:1#20#1=19";
                let read = read.with_session_token(original);
                let (_release, gate) = futures::channel::oneshot::channel();
                if hedging {
                    *client.response_gate.lock().unwrap() = Some(gate);
                }
                let mut request_options = options(hedging);
                request_options.session_capturing_disabled = Some(disabled);
                let response = driver
                    .execute_singleton_operation(read.clone(), request_options)
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::Ok);
                assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches);
                let requests = client.requests.lock().unwrap();
                assert_eq!(requests.len(), if hedging { 2 } else { 1 });
                assert!(requests.iter().all(|request| request.thin));
                assert!(requests
                    .iter()
                    .all(|request| request.session.as_deref() == Some("0:1#10#1=9")));
                assert_eq!(
                    read.request_headers()
                        .session_token
                        .as_ref()
                        .unwrap()
                        .as_str(),
                    original
                );
                let cached = driver
                    .session_manager
                    .resolve_session_token(&read, None, None)
                    .unwrap();
                assert_eq!(
                    cached.as_str(),
                    if disabled {
                        COMPOSITE_TOKEN
                    } else {
                        "0:1#900#1=90,1:1#200#1=20"
                    }
                );
            }
        }
    }
}

#[tokio::test]
async fn explicit_compound_cold_lazy_loads_topology_before_gateway_v2_scoping() {
    for hedging in [false, true] {
        let (driver, client, read) =
            setup(account_properties(2, true, true), Scenario::ExplicitSession).await;
        let original = "0:1#10#1=9,1:1#20#1=19";
        let read = read.with_session_token(original);
        let (_release, gate) = futures::channel::oneshot::channel();
        if hedging {
            *client.response_gate.lock().unwrap() = Some(gate);
        }
        let mut request_options = options(hedging);
        request_options.session_capturing_disabled = Some(true);
        driver
            .execute_singleton_operation(read.clone(), request_options.clone())
            .await
            .unwrap();
        assert!(client.range_requests.load(Ordering::SeqCst) > 0);
        {
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), if hedging { 2 } else { 1 });
            assert!(requests.iter().all(|request| request.thin));
            assert!(requests
                .iter()
                .all(|request| request.session.as_deref() == Some("0:1#10#1=9")));
        }
        let fetches = client.range_requests.load(Ordering::SeqCst);
        assert!(fetches > 0);
        driver
            .execute_singleton_operation(read.clone(), request_options)
            .await
            .unwrap();
        assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches);
        let requests = client.requests.lock().unwrap();
        assert!(requests.last().unwrap().thin);
        assert_eq!(
            requests.last().unwrap().session.as_deref(),
            Some("0:1#10#1=9")
        );
        assert_eq!(
            driver
                .session_manager
                .resolve_session_token(&read, None, None)
                .unwrap()
                .as_str(),
            COMPOSITE_TOKEN,
        );
    }
}

#[tokio::test]
async fn custom_explicit_compound_token_is_scoped_on_gateway_v2() {
    let (driver, client, read) =
        setup(account_properties(2, true, true), Scenario::ExplicitSession).await;
    let original = "0:1#10#1=9,1:1#20#1=19";
    let mut request_options = options(false);
    request_options.custom_headers = Some(
        [(
            HeaderName::from_static(crate::models::request_header_names::SESSION_TOKEN),
            HeaderValue::from(original),
        )]
        .into_iter()
        .collect(),
    );

    driver
        .execute_singleton_operation(read, request_options)
        .await
        .unwrap();

    assert!(client.range_requests.load(Ordering::SeqCst) > 0);
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].thin);
    assert_eq!(requests[0].session.as_deref(), Some("0:1#10#1=9"));
}

#[tokio::test]
async fn only_compound_explicit_tokens_load_topology_and_scope() {
    for v2 in [false, true] {
        for (original, expected, scoped) in [
            ("0:1#10#1=9", "0:1#10#1=9", false),
            ("1:1#20#1=19", "1:1#20#1=19", false),
            ("unknown:1#20", "unknown:1#20", false),
            ("0:not-a-token", "0:not-a-token", false),
            (" 0 : 1#10#1=9 ", " 0 : 1#10#1=9 ", false),
            ("0:1#10#1=9,1:1#20#1=19", "0:1#10#1=9", true),
            ("1#120", "1#120", false),
            ("opaque", "opaque", false),
        ] {
            for warm in [false, true] {
                let (driver, client, read) =
                    setup(account_properties(1, v2, false), Scenario::ExplicitSession).await;
                if warm {
                    driver
                        .resolve_all_partition_key_ranges(read.container().unwrap(), false)
                        .await
                        .unwrap();
                }
                let fetches = client.range_requests.load(Ordering::SeqCst);
                let read = read.with_session_token(original);
                let mut request_options = options(false);
                request_options.session_capturing_disabled = Some(true);
                request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
                let response = driver
                    .execute_singleton_operation(read.clone(), request_options)
                    .await
                    .unwrap();
                let expected_fetches = fetches + if scoped && !warm { 2 } else { 0 };
                assert_eq!(
                    client.range_requests.load(Ordering::SeqCst),
                    expected_fetches
                );
                assert_session_token_fallback(&response.diagnostics_ref().requests()[0], None);
                assert_eq!(
                    driver
                        .session_manager
                        .resolve_session_token(&read, None, None)
                        .unwrap()
                        .as_str(),
                    COMPOSITE_TOKEN
                );
                let requests = client.requests.lock().unwrap();
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].thin, v2);
                assert_eq!(requests[0].session.as_deref(), Some(expected));
                assert_eq!(requests[0].range_requests_at_send, expected_fetches);
                if v2 {
                    assert_eq!(requests[0].read_consistency_strategy, Some(0x02));
                    assert_eq!(requests[0].consistency_level, None);
                } else {
                    assert_eq!(
                        requests[0].gateway_read_consistency_strategy.as_deref(),
                        Some("Session")
                    );
                    assert_eq!(requests[0].gateway_consistency_level, None);
                }
            }
        }
    }
}

#[tokio::test]
async fn inapplicable_explicit_tokens_skip_session_processing_on_both_gateways() {
    for v2 in [false, true] {
        for write in [false, true] {
            for capturing_disabled in [false, true] {
                for token in [COMPOSITE_TOKEN, SCOPED_TOKEN] {
                    let mut properties = account_properties(1, v2, false);
                    properties["thinClientWritableLocations"] =
                        properties["thinClientReadableLocations"].clone();
                    let (driver, client, read) = setup(properties, Scenario::ExplicitSession).await;
                    let operation = if write {
                        CosmosOperation::create_item(ItemReference::from_name(
                            read.container().unwrap(),
                            PartitionKey::from("key"),
                            "one",
                        ))
                        .with_body(br#"{"id":"one","pk":"key"}"#.to_vec())
                    } else {
                        read
                    }
                    .with_session_token(token);
                    let mut request_options = options(false);
                    request_options.session_capturing_disabled = Some(capturing_disabled);
                    request_options.read_consistency_strategy = Some(if write {
                        ReadConsistencyStrategy::Session
                    } else {
                        ReadConsistencyStrategy::Eventual
                    });
                    let response = driver
                        .execute_singleton_operation(operation, request_options)
                        .await
                        .unwrap();
                    assert_eq!(client.range_requests.load(Ordering::SeqCst), 0);
                    let attempts = response.diagnostics_ref().requests();
                    assert_eq!(attempts.len(), 1);
                    assert_session_token_fallback(&attempts[0], None);
                    let requests = client.requests.lock().unwrap();
                    assert_eq!(requests.len(), 1);
                    assert_eq!(requests[0].thin, v2);
                    assert_eq!(requests[0].session, None);
                }
            }
        }
    }
}

#[tokio::test]
async fn eventual_explicit_tokens_skip_session_processing_across_retries_and_hedges() {
    for v2 in [false, true] {
        for hedging in [false, true] {
            let (driver, client, read) = setup(
                account_properties(2, v2, v2),
                if hedging {
                    Scenario::ExplicitSession
                } else {
                    Scenario::ExplicitSessionRetry
                },
            )
            .await;
            let (_release, gate) = futures::channel::oneshot::channel();
            if hedging {
                *client.response_gate.lock().unwrap() = Some(gate);
            }
            let mut request_options = options(hedging);
            request_options.session_capturing_disabled = Some(true);
            request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Eventual);
            let response = driver
                .execute_singleton_operation(
                    read.with_session_token(COMPOSITE_TOKEN),
                    request_options,
                )
                .await
                .unwrap();
            assert_eq!(client.range_requests.load(Ordering::SeqCst), 0);
            let attempts = response.diagnostics_ref().requests();
            assert_eq!(attempts.len(), if hedging { 1 } else { 2 });
            for attempt in attempts.iter() {
                assert_session_token_fallback(attempt, None);
            }
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_eq!(requests[0].thin, v2);
            for request in requests.iter() {
                assert_eq!(request.session, None);
                if request.thin {
                    assert_eq!(request.read_consistency_strategy, Some(0x01));
                } else {
                    assert_eq!(
                        request.gateway_read_consistency_strategy.as_deref(),
                        Some("Eventual")
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn operation_token_wins_but_only_an_ordinary_404_advances_the_cache() {
    for v2 in [false, true] {
        for (scenario, cached) in [
            (Scenario::MissingItem, "0:1#900#1=90,1:1#200#1=20"),
            (Scenario::SessionUnavailable, COMPOSITE_TOKEN),
        ] {
            let (driver, client, read) = setup(account_properties(1, v2, false), scenario).await;
            let mut request_options = options(false);
            request_options.max_session_retry_count = Some(0);
            request_options.custom_headers = Some(
                [(
                    HeaderName::from_static(crate::models::request_header_names::SESSION_TOKEN),
                    HeaderValue::from_static("0:1#55"),
                )]
                .into_iter()
                .collect(),
            );
            let error = driver
                .execute_singleton_operation(
                    read.clone().with_session_token("0:1#10,1:1#20"),
                    request_options,
                )
                .await
                .unwrap_err();
            if scenario == Scenario::SessionUnavailable {
                assert_eq!(
                    error.status(),
                    status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE
                );
            } else {
                assert_eq!(error.status().status_code(), StatusCode::NotFound);
            }
            assert_session_token_fallback(&error.diagnostics().unwrap().requests()[0], None);
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].thin, v2);
            assert_eq!(requests[0].session.as_deref(), Some("0:1#10"));
            assert_eq!(
                driver
                    .session_manager
                    .resolve_session_token(&read, None, None)
                    .unwrap()
                    .as_str(),
                cached
            );
        }
    }
}

#[tokio::test]
async fn query_without_logical_key_scopes_progress_by_physical_target_on_both_gateways() {
    let compound = "0:1#10#1=9,3:1#20#2=19";
    for v2 in [false, true] {
        for (target, explicit, expected, refreshes) in [
            (Some("2"), Some(compound), Some("2:1#10#1=9"), 0),
            (Some("3"), Some(compound), Some("3:1#20#1=9#2=19"), 0),
            (Some("3"), None, Some("3:1#90#1=69#2=89"), 0),
            (Some("3"), Some("0:bad,3:1#20"), None, 0),
            (Some("3"), Some("2:bad,3:1#20"), Some("3:1#20"), 0),
            (Some("3"), Some("2:1#40,7:1#20"), None, 1),
            (Some("7"), Some("7:1#99,3:1#20"), None, 1),
            (None, Some(COMPOSITE_TOKEN), None, 1),
            (None, None, None, 1),
            (None, Some("3:1#20"), Some("3:1#20"), 0),
        ] {
            let (driver, client, read) = setup_with_session_token(
                account_properties(1, v2, false),
                Scenario::TargetRangeSplit,
                PartitionTopologyCacheMode::Lazy,
                Some("0:1#70#1=69,3:1#90#2=89"),
            )
            .await;
            client.unrelated_range_split.store(true, Ordering::SeqCst);
            let container = read.container().unwrap().clone();
            driver
                .resolve_all_partition_key_ranges(&container, false)
                .await
                .unwrap();
            let fetches = client.range_requests.load(Ordering::SeqCst);
            let mut query = CosmosOperation::query_items(container, Some(FeedRange::full()))
                .with_body(br#"{"query":"SELECT * FROM c"}"#.to_vec());
            assert!(query.partition_key().is_none());
            if let Some(token) = explicit {
                query = query.with_session_token(token);
            }
            let overrides = OperationOverrides {
                partition_key_range_id: target.map(str::to_owned),
                ..Default::default()
            };
            let response = driver
                .execute_operation_direct(&query, overrides, &options(false))
                .await
                .unwrap();
            assert_session_token_fallback(
                &response.diagnostics_ref().requests()[0],
                expected
                    .is_none()
                    .then_some("session_downgraded_to_eventual"),
            );
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let request = &requests[0];
            assert_eq!(request.thin, v2);
            assert_eq!(
                request.session.as_deref(),
                expected,
                "target={target:?}, explicit={explicit:?}, v2={v2}"
            );
            assert_eq!(request.range_requests_at_send, fetches + refreshes);
            if v2 {
                assert_eq!(request.consistency_level, Some(0x02));
                assert_eq!(request.read_consistency_strategy, None);
            } else {
                assert_eq!(request.gateway_consistency_level, None);
                assert_eq!(request.gateway_read_consistency_strategy, None);
            }
        }
    }
}

#[tokio::test]
async fn unscoped_query_transport_retries_keep_session_and_fallback_without_a_token() {
    let (driver, client, read) = setup(
        account_properties(1, false, false),
        Scenario::GatewaySessionThrottle {
            range_on_response: Some(0),
        },
    )
    .await;
    driver
        .resolve_all_partition_key_ranges(read.container().unwrap(), false)
        .await
        .unwrap();
    let fetches = client.range_requests.load(Ordering::SeqCst);
    let query =
        CosmosOperation::query_items(read.container().unwrap().clone(), Some(FeedRange::full()))
            .with_body(br#"{"query":"SELECT * FROM c"}"#.to_vec())
            .with_session_token(COMPOSITE_TOKEN);
    assert!(query.partition_key().is_none());
    let mut request_options = options(false);
    request_options.session_capturing_disabled = Some(true);
    request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
    request_options.throttling_retry_options = Some(ThrottlingRetryOptions {
        max_retry_count: Some(2),
        ..Default::default()
    });
    let response = driver
        .execute_operation_direct(&query, OperationOverrides::default(), &request_options)
        .await
        .unwrap();
    assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 1);
    let attempts = response.diagnostics_ref().requests();
    assert_eq!(attempts.len(), 3);
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    for (attempt, request) in attempts.iter().zip(requests.iter()) {
        assert_session_token_fallback(attempt, Some("session_downgraded_to_eventual"));
        assert_eq!(request.session, None);
        assert_eq!(
            request.gateway_read_consistency_strategy.as_deref(),
            Some("Session")
        );
        assert_eq!(request.range_requests_at_send, fetches + 1);
    }
}

#[tokio::test]
async fn gateway_compound_transport_retries_reuse_prepared_topology() {
    for (range_on_response, max_retry_count) in [
        (Some(0), 0),
        (Some(0), 1),
        (Some(0), 2),
        (Some(1), 2),
        (None, 2),
    ] {
        let (driver, client, read) = setup(
            account_properties(1, false, false),
            Scenario::GatewaySessionThrottle { range_on_response },
        )
        .await;
        let read = read.with_session_token(COMPOSITE_TOKEN);
        let mut request_options = options(false);
        request_options.session_capturing_disabled = Some(true);
        request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
        request_options.throttling_retry_options = Some(ThrottlingRetryOptions {
            max_retry_count: Some(max_retry_count),
            ..Default::default()
        });
        let result = driver
            .execute_singleton_operation(read.clone(), request_options)
            .await;
        let diagnostics = if max_retry_count == 2 {
            let response = result.unwrap();
            assert_eq!(response.status(), StatusCode::Ok);
            response.diagnostics()
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.status().status_code(), StatusCode::TooManyRequests);
            error.diagnostics().unwrap()
        };
        let attempts = diagnostics.requests();
        assert_eq!(attempts.len(), max_retry_count as usize + 1);
        assert!(client.range_requests.load(Ordering::SeqCst) > 0);
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), max_retry_count as usize + 1);
        for (attempt, request) in attempts.iter().zip(requests.iter()) {
            assert_session_token_fallback(attempt, None);
            assert_eq!(
                request.session.as_deref(),
                Some(SCOPED_TOKEN),
                "{request:?}"
            );
            assert!(!request.thin);
            assert_eq!(request.host, "test-east.documents.azure.com");
            assert_eq!(
                request.range_requests_at_send,
                requests[0].range_requests_at_send
            );
            assert_eq!(
                request.gateway_read_consistency_strategy.as_deref(),
                Some("Session")
            );
        }
        assert_eq!(
            read.request_headers()
                .session_token
                .as_ref()
                .unwrap()
                .as_str(),
            COMPOSITE_TOKEN
        );
        assert_eq!(
            driver
                .session_manager
                .resolve_session_token(&read, None, None)
                .unwrap()
                .as_str(),
            COMPOSITE_TOKEN
        );
    }
}

#[tokio::test]
async fn gateway_compound_early_hedge_reuses_prepared_topology() {
    assert_early_hedge_uses_response_range(false).await;
}

#[tokio::test]
async fn mixed_compound_early_hedge_uses_response_range() {
    assert_early_hedge_uses_response_range(true).await;
}

async fn assert_early_hedge_uses_response_range(primary_v2: bool) {
    let (driver, client, read) = setup(
        account_properties(2, primary_v2, false),
        if primary_v2 {
            Scenario::MixedSessionEarlyHedge
        } else {
            Scenario::GatewaySessionEarlyHedge
        },
    )
    .await;
    let read = read.with_session_token(COMPOSITE_TOKEN);
    let mut request_options = options(true);
    request_options.availability_strategy = Some(AvailabilityStrategy::Hedging(
        HedgingStrategy::new(HedgeThreshold::new(Duration::from_secs(30)).unwrap()),
    ));
    request_options.session_capturing_disabled = Some(true);
    request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
    request_options.throttling_retry_options = Some(ThrottlingRetryOptions {
        max_retry_count: Some(1),
        ..Default::default()
    });
    let response = driver
        .execute_singleton_operation(read.clone(), request_options)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::Ok);
    assert!(response.diagnostics_ref().hedge_diagnostics().is_some());
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].thin, primary_v2);
    if primary_v2 {
        assert_eq!(requests[0].host, "test-east-thin.documents.azure.com");
        assert_eq!(requests[0].session, None);
        assert_eq!(requests[0].read_consistency_strategy, Some(0x02));
        assert!(requests[0].range_requests_at_send > 0);
    } else {
        assert_eq!(requests[0].host, "test-east.documents.azure.com");
        assert_eq!(requests[0].session.as_deref(), Some(SCOPED_TOKEN));
        assert!(requests[0].range_requests_at_send > 0);
        assert_eq!(
            requests[0].gateway_read_consistency_strategy.as_deref(),
            Some("Session")
        );
    }
    for request in &requests[1..] {
        assert_eq!(request.host, "test-west.documents.azure.com");
        assert_eq!(
            request.session.as_deref(),
            (!primary_v2).then_some(SCOPED_TOKEN),
            "{request:?}"
        );
        assert!(!request.thin);
        assert_eq!(
            request.gateway_read_consistency_strategy.as_deref(),
            Some("Session")
        );
        assert_eq!(
            request.range_requests_at_send,
            requests[0].range_requests_at_send
        );
    }
    assert_eq!(
        client.range_requests.load(Ordering::SeqCst),
        requests[0].range_requests_at_send
    );
    assert_eq!(
        read.request_headers()
            .session_token
            .as_ref()
            .unwrap()
            .as_str(),
        COMPOSITE_TOKEN
    );
    assert_eq!(
        driver
            .session_manager
            .resolve_session_token(&read, None, None)
            .unwrap()
            .as_str(),
        COMPOSITE_TOKEN
    );
}

#[tokio::test]
async fn explicit_compound_retry_uses_original_when_transport_changes() {
    let (driver, client, read) = setup_with_topology_mode(
        account_properties(2, false, false),
        Scenario::ExplicitSessionRetry,
        PartitionTopologyCacheMode::Lazy,
    )
    .await;
    let original = "0:1#10#1=9,1:1#20#1=19";
    let read = read.with_session_token(original);
    let mut request_options = options(false);
    request_options.session_capturing_disabled = Some(true);
    driver
        .execute_singleton_operation(read.clone(), request_options)
        .await
        .unwrap();
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].thin);
    assert_eq!(requests[0].session.as_deref(), Some("0:1#10#1=9"));
    assert!(requests[1].thin);
    assert_eq!(requests[1].session.as_deref(), Some("0:1#10#1=9"));
    assert!(client.range_requests.load(Ordering::SeqCst) > 0);
    assert_eq!(
        read.request_headers()
            .session_token
            .as_ref()
            .unwrap()
            .as_str(),
        original
    );
}

#[tokio::test]
async fn explicit_compound_token_that_cannot_be_scoped_keeps_session_without_a_token() {
    for hedging in [false, true] {
        for capturing_disabled in [false, true] {
            for custom_header in [false, true] {
                let (driver, client, read) =
                    setup(account_properties(2, true, true), Scenario::ExplicitSession).await;
                let original = "unknown:1#10#1=9,1:1#20#1=19";
                let mut request_options = options(hedging);
                request_options.session_capturing_disabled = Some(capturing_disabled);
                let read = if custom_header {
                    request_options.custom_headers = Some(
                        [(
                            HeaderName::from_static(
                                crate::models::request_header_names::SESSION_TOKEN,
                            ),
                            HeaderValue::from(original),
                        )]
                        .into_iter()
                        .collect(),
                    );
                    read
                } else {
                    read.with_session_token(original)
                };
                let (_release, gate) = futures::channel::oneshot::channel();
                if hedging {
                    *client.response_gate.lock().unwrap() = Some(gate);
                }
                let response = driver
                    .execute_singleton_operation(read.clone(), request_options)
                    .await
                    .unwrap();
                let attempts = response.diagnostics_ref().requests();
                assert!(!attempts.is_empty());
                for attempt in attempts.iter() {
                    assert_session_token_fallback(attempt, Some("session_downgraded_to_eventual"));
                }
                assert!(client.range_requests.load(Ordering::SeqCst) > 0);
                let requests = client.requests.lock().unwrap();
                assert_eq!(requests.len(), if hedging { 2 } else { 1 });
                for request in requests.iter() {
                    assert!(request.thin);
                    assert_eq!(request.session, None);
                    assert_eq!(request.read_consistency_strategy, None);
                    assert_eq!(request.consistency_level, Some(0x02));
                }
                if !custom_header {
                    assert_eq!(
                        read.request_headers()
                            .session_token
                            .as_ref()
                            .unwrap()
                            .as_str(),
                        original
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn no_caller_progress_for_target_uses_the_same_fallback_on_both_gateways() {
    for v2 in [false, true] {
        for retired_parent in [false, true] {
            for token in [
                "1:1#20,2:1#30",
                "garbage,1:1#20,2:1#30",
                " 1 : 1#20 , 2 : 1#30 ",
            ] {
                let scenario = if retired_parent {
                    Scenario::UnrelatedRangeSplit
                } else {
                    Scenario::NoTargetProgress
                };
                let (driver, client, read) =
                    setup(account_properties(1, v2, false), scenario).await;
                client
                    .unrelated_range_split
                    .store(retired_parent, Ordering::SeqCst);
                driver
                    .resolve_all_partition_key_ranges(read.container().unwrap(), true)
                    .await
                    .unwrap();
                let fetches = client.range_requests.load(Ordering::SeqCst);
                let mut request_options = options(false);
                request_options.session_capturing_disabled = Some(true);
                request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
                let response = driver
                    .execute_singleton_operation(read.with_session_token(token), request_options)
                    .await
                    .unwrap();
                assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 1);
                let attempts = response.diagnostics_ref().requests();
                assert_eq!(attempts.len(), 1);
                assert_session_token_fallback(&attempts[0], Some("session_downgraded_to_eventual"));
                let requests = client.requests.lock().unwrap();
                assert_eq!(requests.len(), 1);
                assert_eq!(requests[0].thin, v2);
                assert_eq!(requests[0].session, None);
                assert_eq!(requests[0].range_requests_at_send, fetches + 1);
                if v2 {
                    assert_eq!(requests[0].read_consistency_strategy, Some(0x02));
                } else {
                    assert_eq!(
                        requests[0].gateway_read_consistency_strategy.as_deref(),
                        Some("Session")
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn unknown_caller_range_without_target_progress_refreshes_once_on_both_gateways() {
    for v2 in [false, true] {
        let (driver, client, read) =
            setup(account_properties(1, v2, false), Scenario::NoTargetProgress).await;
        driver
            .resolve_all_partition_key_ranges(read.container().unwrap(), true)
            .await
            .unwrap();
        let fetches = client.range_requests.load(Ordering::SeqCst);
        let mut request_options = options(false);
        request_options.session_capturing_disabled = Some(true);
        request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
        let response = driver
            .execute_singleton_operation(
                read.with_session_token("unknown:1#20,2:1#30"),
                request_options,
            )
            .await
            .unwrap();
        assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 1);
        let attempts = response.diagnostics_ref().requests();
        assert_eq!(attempts.len(), 1);
        assert_session_token_fallback(&attempts[0], Some("session_downgraded_to_eventual"));
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].thin, v2);
        assert_eq!(requests[0].session, None);
        assert_eq!(requests[0].range_requests_at_send, fetches + 1);
        if v2 {
            assert_eq!(requests[0].read_consistency_strategy, Some(0x02));
        } else {
            assert_eq!(
                requests[0].gateway_read_consistency_strategy.as_deref(),
                Some("Session")
            );
        }
    }
}

#[tokio::test]
async fn batch_on_untouched_range_keeps_session_after_read_on_sibling() {
    for v2 in [false, true] {
        let mut properties = account_properties(1, v2, false);
        properties["thinClientWritableLocations"] =
            properties["thinClientReadableLocations"].clone();
        let (driver, client, read) = setup_with_session_token(
            properties,
            Scenario::UnrelatedRangeSplit,
            PartitionTopologyCacheMode::Lazy,
            None,
        )
        .await;
        let container = read.container().unwrap().clone();
        driver
            .resolve_all_partition_key_ranges(&container, true)
            .await
            .unwrap();
        let mut keys = [None, None];
        for candidate in 0..100 {
            let key = format!("key-{candidate}");
            let ranges = driver
                .resolve_partition_key_ranges_for_key(
                    &container,
                    &PartitionKey::from(key.clone()),
                    false,
                )
                .await
                .unwrap()
                .unwrap();
            let index: usize = ranges[0].id.parse().unwrap();
            keys[index].get_or_insert(key);
            if keys.iter().all(Option::is_some) {
                break;
            }
        }
        let [Some(first), Some(second)] = keys else {
            panic!("test topology must resolve keys in both ranges");
        };
        let first = CosmosOperation::read_item(ItemReference::from_name(
            &container,
            PartitionKey::from(first),
            "one",
        ));
        driver
            .execute_singleton_operation(first, options(false))
            .await
            .unwrap();
        assert!(driver.session_manager.has_session_token(&read));
        let fetches = client.range_requests.load(Ordering::SeqCst);
        let batch = CosmosOperation::batch(container, PartitionKey::from(second))
            .with_body(br#"[{"operationType":"Read","id":"one"}]"#.to_vec());
        let response = driver
            .execute_singleton_operation(batch, options(false))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::Ok);
        assert_session_token_fallback(&response.diagnostics_ref().requests()[0], None);
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].thin, v2);
        assert_eq!(requests[1].session, None);
        assert_eq!(requests[1].range_requests_at_send, fetches + 1);
        if v2 {
            assert_eq!(requests[1].consistency_level, Some(0x02));
        } else {
            assert_eq!(requests[1].gateway_consistency_level, None);
            assert_eq!(requests[1].gateway_read_consistency_strategy, None);
        }
    }
}

#[cfg(feature = "__internal_in_memory_emulator")]
#[derive(Debug)]
struct GatewayEmulatorTransport {
    emulator: Arc<crate::in_memory_emulator::InMemoryEmulatorHttpClient>,
    batch_frames: Mutex<Vec<RntbdRequestFrame>>,
}

#[cfg(feature = "__internal_in_memory_emulator")]
#[async_trait]
impl TransportClient for GatewayEmulatorTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        if request.url.path()
            == crate::pipeline::transport::connectivity_probe::CONNECTIVITY_PROBE_PATH
        {
            return Ok(HttpResponse {
                status: 200,
                headers: Headers::new(),
                body: Vec::new(),
            });
        }
        let thin = request.url.host_str() == Some("east-thin.emulator.local");
        if thin {
            let frame = RntbdRequestFrame::read(request.body.as_ref().unwrap()).unwrap();
            if frame.operation_type == crate::models::OperationType::Batch {
                self.batch_frames.lock().unwrap().push(frame);
            }
        }
        let mut core = azure_core::http::Request::new(request.url.clone(), request.method);
        for (name, value) in request.headers.iter() {
            core.headers_mut().insert(name.clone(), value.clone());
        }
        if let Some(body) = &request.body {
            core.set_body(body.to_vec());
        }
        let response = if thin {
            self.emulator.execute_gateway_v2_request(&core).await
        } else {
            self.emulator.execute_request(&core).await
        }
        .map_err(|error| {
            TransportError::new(error, crate::diagnostics::RequestSentStatus::Unknown)
        })?;
        let response = response.try_into_raw_response().await.map_err(|error| {
            TransportError::new(
                crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::TRANSPORT_BODY_READ_FAILED)
                    .with_message(error.to_string())
                    .build(),
                crate::diagnostics::RequestSentStatus::Sent,
            )
        })?;
        Ok(HttpResponse {
            status: u16::from(response.status()),
            headers: response.headers().clone(),
            body: response.body().as_ref().to_vec(),
        })
    }
}

#[cfg(feature = "__internal_in_memory_emulator")]
#[derive(Debug)]
struct GatewayEmulatorFactory(Arc<GatewayEmulatorTransport>);

#[cfg(feature = "__internal_in_memory_emulator")]
impl HttpClientFactory for GatewayEmulatorFactory {
    fn build(
        &self,
        _: &ConnectionPoolOptions,
        _: HttpClientConfig,
    ) -> crate::error::Result<Arc<dyn TransportClient>> {
        Ok(self.0.clone())
    }
}

#[cfg(feature = "__internal_in_memory_emulator")]
#[tokio::test]
async fn gateway_v2_emulator_batch_on_untouched_range_keeps_session() {
    let gateway = Url::parse("https://east.emulator.local/").unwrap();
    let thin = Url::parse("https://east-thin.emulator.local/").unwrap();
    let emulator = Arc::new(InMemoryEmulatorHttpClient::new(
        VirtualAccountConfig::new(vec![
            VirtualRegion::new("East US", gateway.clone()).with_gateway_v2_url(thin)
        ])
        .unwrap()
        .with_consistency(ConsistencyLevel::Session),
    ));
    emulator.store().create_database("db");
    emulator.store().create_container_with_config(
        "db",
        "items",
        serde_json::from_value(serde_json::json!({"paths":["/pk"],"kind":"Hash","version":2}))
            .unwrap(),
        ContainerConfig::new()
            .with_partition_count(2)
            .build()
            .unwrap(),
    );
    let transport = Arc::new(GatewayEmulatorTransport {
        emulator,
        batch_frames: Mutex::new(Vec::new()),
    });
    let runtime = CosmosDriverRuntimeBuilder::new()
        .with_http_client_factory(Arc::new(GatewayEmulatorFactory(transport.clone())))
        .with_connection_pool(
            ConnectionPoolOptions::builder()
                .with_is_http2_allowed(true)
                .build()
                .unwrap(),
        )
        .build()
        .await
        .unwrap();
    let driver = runtime
        .create_driver(
            DriverOptions::builder(AccountReference::with_account_key(
                gateway,
                "ZW11bGF0b3JrZXk=",
            ))
            .build(),
        )
        .await
        .unwrap();
    let container = driver
        .resolve_container("db", "items", OperationOptions::default())
        .await
        .unwrap();
    let mut keys = std::collections::BTreeMap::new();
    for candidate in 0..100 {
        let key = format!("key-{candidate}");
        let ranges = driver
            .resolve_partition_key_ranges_for_key(
                &container,
                &PartitionKey::from(key.clone()),
                false,
            )
            .await
            .unwrap()
            .unwrap();
        keys.entry(ranges[0].id.clone()).or_insert(key);
        if keys.len() == 2 {
            break;
        }
    }
    assert_eq!(keys.len(), 2);
    let mut keys = keys.into_values();
    let first = CosmosOperation::read_item(ItemReference::from_name(
        &container,
        PartitionKey::from(keys.next().unwrap()),
        "missing",
    ));
    let error = driver
        .execute_singleton_operation(first.clone(), OperationOptions::default())
        .await
        .unwrap_err();
    assert_eq!(error.status().status_code(), StatusCode::NotFound);
    assert!(driver.session_manager.has_session_token(&first));
    let key = keys.next().unwrap();
    let batch = CosmosOperation::batch(container, PartitionKey::from(key.clone())).with_body(
        serde_json::to_vec(&serde_json::json!([
            {"operationType":"Create","resourceBody":{"id":"created","pk":key}},
            {"operationType":"Read","id":"created"}
        ]))
        .unwrap(),
    );
    let response = driver
        .execute_singleton_operation(batch, OperationOptions::default())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::Ok);
    assert_session_token_fallback(&response.diagnostics_ref().requests()[0], None);
    let frames = transport.batch_frames.lock().unwrap();
    assert_eq!(frames.len(), 1);
    assert!(!frames[0]
        .metadata
        .iter()
        .any(|token| token.id == RntbdRequestToken::SessionToken.into()));
    assert!(frames[0].metadata.iter().any(|token| {
        token.id == RntbdRequestToken::ConsistencyLevel.into() && token.as_byte() == Some(0x02)
    }));
    let results: serde_json::Value = response.into_body().into_single().unwrap();
    assert_eq!(results[0]["statusCode"], 201);
    assert_eq!(results[1]["statusCode"], 200);
}

#[tokio::test]
async fn session_topology_refresh_budget_is_shared_across_service_unavailable_retries() {
    for v2 in [false, true] {
        for automatic in [false, true] {
            let token = "unknown:1#20,2:1#30";
            let (driver, client, read) = setup_with_session_token(
                account_properties(2, v2, v2),
                Scenario::ExplicitSessionMissingProgressRetry,
                PartitionTopologyCacheMode::Lazy,
                Some(token),
            )
            .await;
            driver
                .resolve_all_partition_key_ranges(read.container().unwrap(), false)
                .await
                .unwrap();
            let fetches = client.range_requests.load(Ordering::SeqCst);
            let mut request_options = options(false);
            request_options.session_capturing_disabled = Some(!automatic);
            request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
            let read = if automatic {
                read
            } else {
                read.with_session_token(token)
            };
            let response = driver
                .execute_singleton_operation(read, request_options)
                .await
                .unwrap();

            assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 1);
            let attempts = response.diagnostics_ref().requests();
            assert_eq!(attempts.len(), 2);
            for attempt in attempts.iter() {
                assert_session_token_fallback(attempt, Some("session_downgraded_to_eventual"));
            }
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            for request in requests.iter() {
                assert_eq!(request.thin, v2);
                assert_eq!(request.session, None);
                assert_eq!(request.range_requests_at_send, fetches + 1);
            }
        }
    }
}

#[tokio::test]
async fn invalid_explicit_progress_is_omitted_when_a_retry_learns_the_target() {
    for v2 in [false, true] {
        let (driver, client, read) = setup(
            account_properties(2, v2, v2),
            Scenario::GatewaySessionEarlyHedge,
        )
        .await;
        let query = CosmosOperation::query_items(
            read.container().unwrap().clone(),
            Some(FeedRange::full()),
        )
        .with_body(br#"{"query":"SELECT * FROM c"}"#.to_vec())
        .with_session_token("0:bad,1:1#20");
        let response = driver
            .execute_operation_direct(
                &query,
                OperationOverrides::default(),
                &session_options(true),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::Ok);
        let requests = client.requests.lock().unwrap();
        let attempts = response.diagnostics_ref().requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(attempts.len(), requests.len());
        for (request, attempt) in requests.iter().zip(attempts.iter()) {
            assert_session_read(request, v2, None);
            assert_eq!(
                request.range_requests_at_send,
                requests[0].range_requests_at_send
            );
            assert_session_token_fallback(attempt, Some("session_downgraded_to_eventual"));
        }
    }
}

#[tokio::test]
async fn invalid_selected_progress_omits_the_whole_token_on_both_gateways() {
    for v2 in [false, true] {
        let mut properties = account_properties(1, v2, false);
        properties["thinClientWritableLocations"] =
            properties["thinClientReadableLocations"].clone();
        let (driver, client, read) = setup(properties, Scenario::TargetRangeSplit).await;
        client.unrelated_range_split.store(true, Ordering::SeqCst);
        let container = read.container().unwrap();
        driver
            .resolve_all_partition_key_ranges(container, false)
            .await
            .unwrap();
        let fetches = client.range_requests.load(Ordering::SeqCst);
        let batch = CosmosOperation::batch(container.clone(), PartitionKey::from("key"))
            .with_body(br#"[{"operationType":"Read","id":"one"}]"#.to_vec());
        for token in [
            "2:not-a-token,0:1#20",
            "2:1#10,0:not-a-token",
            "2:1#10,2:1#20#1=9#1=8",
            "2:1#10,0",
            "0:5,2:1#100",
            "2:1#100,2:5",
        ] {
            for (operation, detail) in [
                (&read, "session_downgraded_to_eventual"),
                (&batch, "consistency_unchanged"),
            ] {
                let before = client.item_requests.load(Ordering::SeqCst);
                let response = driver
                    .execute_singleton_operation(
                        operation.clone().with_session_token(token),
                        session_options(true),
                    )
                    .await
                    .unwrap();
                assert_eq!(client.item_requests.load(Ordering::SeqCst), before + 1);
                assert_session_token_fallback(
                    &response.diagnostics_ref().requests()[0],
                    Some(detail),
                );
                let requests = client.requests.lock().unwrap();
                let request = &requests[before];
                if operation.is_read_only() {
                    assert_session_read(request, v2, None);
                } else {
                    assert_eq!(request.thin, v2);
                    assert_eq!(request.session, None);
                    assert_eq!(request.consistency_level, v2.then_some(0x02));
                    assert_eq!(request.gateway_consistency_level, None);
                }
            }
        }
        assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches);
    }
}

#[tokio::test]
async fn single_explicit_tokens_bypass_unavailable_topology_on_both_gateways() {
    for v2 in [false, true] {
        for capturing_disabled in [false, true] {
            for custom_header in [false, true] {
                for token in [
                    "0:1#10#1=9",
                    "1:1#20#1=19",
                    "0:not-a-token",
                    "1#10#1=9",
                    "100",
                    "0:100",
                    "",
                ] {
                    let (driver, client, read) = setup(
                        account_properties(1, v2, false),
                        Scenario::TopologyUnavailable,
                    )
                    .await;
                    let mut request_options = options(false);
                    request_options.session_capturing_disabled = Some(capturing_disabled);
                    request_options.read_consistency_strategy =
                        Some(ReadConsistencyStrategy::Session);
                    let read = if custom_header {
                        request_options.custom_headers = Some(
                            [(
                                HeaderName::from_static(
                                    crate::models::request_header_names::SESSION_TOKEN,
                                ),
                                HeaderValue::from(token),
                            )]
                            .into_iter()
                            .collect(),
                        );
                        read
                    } else {
                        read.with_session_token(token)
                    };
                    let response = driver
                        .execute_singleton_operation(read, request_options)
                        .await
                        .unwrap();
                    assert_eq!(response.status(), StatusCode::Ok);
                    let attempts = response.diagnostics_ref().requests();
                    assert_eq!(attempts.len(), 1);
                    assert_session_token_fallback(&attempts[0], None);
                    assert_eq!(client.range_requests.load(Ordering::SeqCst), 0);
                    let requests = client.requests.lock().unwrap();
                    assert_eq!(requests.len(), 1);
                    let request = &requests[0];
                    assert_eq!(request.thin, v2);
                    // Gateway V2 skips empty strings when encoding the session field.
                    assert_eq!(
                        request.session.as_deref(),
                        (!v2 || !token.is_empty()).then_some(token)
                    );
                    assert_eq!(request.range_requests_at_send, 0);
                    if v2 {
                        assert_eq!(request.read_consistency_strategy, Some(0x02));
                        assert_eq!(request.consistency_level, None);
                    } else {
                        assert_eq!(
                            request.gateway_read_consistency_strategy.as_deref(),
                            Some("Session")
                        );
                        assert_eq!(request.gateway_consistency_level, None);
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn explicit_compounds_require_an_initial_map_before_dispatch_on_both_gateways() {
    for v2 in [false, true] {
        for (scenario, token) in [
            (Scenario::TopologyUnavailable, "0:1#10#1=9,1:1#20#1=19"),
            (Scenario::TopologyUnavailable, "0:1#10#1=9,"),
            (Scenario::EmptyTopology, "0:1#10#1=9,1:1#20#1=19"),
        ] {
            let (driver, client, read) = setup(account_properties(1, v2, false), scenario).await;
            let error = driver
                .execute_singleton_operation(read.with_session_token(token), options(false))
                .await
                .unwrap_err();
            assert_eq!(client.item_requests.load(Ordering::SeqCst), 0);
            let fetches = client.range_requests.load(Ordering::SeqCst);
            let diagnostics = error.diagnostics().expect("bootstrap failure diagnostics");
            assert_eq!(diagnostics.effective_status(), Some(error.status()));
            if scenario == Scenario::TopologyUnavailable {
                assert_eq!(error.status(), CosmosStatus::new(StatusCode::BadRequest));
                assert_eq!(error.response().unwrap().status(), StatusCode::BadRequest);
                assert_eq!(diagnostics.request_count(), 1);
                assert_eq!(fetches, 1);
            } else {
                assert_eq!(diagnostics.request_count(), 0);
                assert_eq!(
                    error.status(),
                    status_codes::CLIENT_TOPOLOGY_RESOLUTION_FAILED
                );
                assert!(fetches > 0);
            }
        }
    }
}

#[tokio::test]
async fn loaded_map_with_offline_target_omits_explicit_compound_on_both_gateways() {
    for v2 in [false, true] {
        let (driver, client, read) =
            setup(account_properties(1, v2, false), Scenario::OfflineTarget).await;
        let response = driver
            .execute_singleton_operation(
                read.with_session_token(COMPOSITE_TOKEN),
                session_options(false),
            )
            .await
            .unwrap();
        assert_session_token_fallback(
            &response.diagnostics_ref().requests()[0],
            Some("session_downgraded_to_eventual"),
        );
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_session_read(&requests[0], v2, None);
    }
}

#[tokio::test]
async fn failed_warm_refresh_preserves_the_map_for_a_target_learned_on_retry() {
    for v2 in [false, true] {
        let (driver, client, read) = setup(
            account_properties(2, v2, v2),
            Scenario::GatewaySessionEarlyHedge,
        )
        .await;
        let container = read.container().unwrap();
        driver
            .resolve_all_partition_key_ranges(container, false)
            .await
            .unwrap();
        let before = client.range_requests.load(Ordering::SeqCst);
        client.topology_unavailable.store(true, Ordering::SeqCst);
        let query = CosmosOperation::query_items(container.clone(), Some(FeedRange::full()))
            .with_body(br#"{"query":"SELECT * FROM c"}"#.to_vec())
            .with_session_token(COMPOSITE_TOKEN);
        let response = driver
            .execute_operation_direct(
                &query,
                OperationOverrides::default(),
                &session_options(false),
            )
            .await
            .unwrap();
        let attempts = response.diagnostics_ref().requests();
        let requests = client.requests.lock().unwrap();
        assert_eq!(attempts.len(), requests.len());
        assert_eq!(requests.len(), 3);
        assert!(requests[0].range_requests_at_send > before);
        assert_session_read(&requests[0], v2, None);
        assert_session_token_fallback(&attempts[0], Some("session_downgraded_to_eventual"));
        for (request, attempt) in requests[1..].iter().zip(&attempts[1..]) {
            assert_session_read(request, v2, Some(SCOPED_TOKEN));
            assert_session_token_fallback(attempt, None);
            assert_eq!(
                request.range_requests_at_send,
                requests[0].range_requests_at_send
            );
        }
    }
}

#[tokio::test]
async fn explicit_token_that_cannot_be_scoped_preserves_non_session_read_strategy() {
    for strategy in [
        ReadConsistencyStrategy::Eventual,
        ReadConsistencyStrategy::LatestCommitted,
    ] {
        let (driver, client, read) =
            setup(account_properties(2, true, true), Scenario::ExplicitSession).await;
        let read = read.with_session_token("unknown:1#10#1=9,1:1#20#1=19");
        let mut request_options = options(false);
        request_options.read_consistency_strategy = Some(strategy);
        let response = driver
            .execute_singleton_operation(read, request_options)
            .await
            .unwrap();
        let attempts = response.diagnostics_ref().requests();
        assert_eq!(attempts.len(), 1);
        assert_session_token_fallback(&attempts[0], None);
        assert_eq!(client.range_requests.load(Ordering::SeqCst), 0);
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].thin);
        assert_eq!(requests[0].session, None);
        assert_eq!(
            requests[0].read_consistency_strategy,
            strategy.rntbd_wire_byte()
        );
        assert_eq!(requests[0].consistency_level, None);
    }
}

#[tokio::test]
async fn token_fallback_is_per_attempt_and_preserves_caller_and_cached_progress() {
    let (driver, client, read) = setup(
        account_properties(2, true, true),
        Scenario::ExplicitSessionRetry,
    )
    .await;
    let original = "unknown:1#10#1=9,1:1#20#1=19";
    let read = read.with_session_token(original);
    let mut request_options = options(false);
    request_options.session_capturing_disabled = Some(true);
    driver
        .execute_singleton_operation(read.clone(), request_options.clone())
        .await
        .unwrap();
    {
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert!(request.thin);
            assert_eq!(request.session, None);
            assert_eq!(request.read_consistency_strategy, None);
            assert_eq!(request.consistency_level, Some(0x02));
        }
    }
    assert_eq!(
        driver
            .session_manager
            .resolve_session_token(&read, None, None)
            .unwrap()
            .as_str(),
        COMPOSITE_TOKEN,
    );
    assert_eq!(
        read.request_headers()
            .session_token
            .as_ref()
            .unwrap()
            .as_str(),
        original
    );

    client.publish(account_properties(2, false, false)).await;
    driver
        .execute_singleton_operation(read, request_options)
        .await
        .unwrap();
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(!requests[2].thin);
    // Gateway scopes against the cached topology; the unknown segment makes scoping unsafe.
    assert_eq!(requests[2].session, None);
    assert_eq!(requests[2].gateway_consistency_level, None);
    assert_eq!(requests[2].gateway_read_consistency_strategy, None);
}

#[tokio::test]
async fn session_topology_wait_respects_caller_deadline_without_canceling_initializer() {
    let (driver, client, read) =
        setup(account_properties(2, true, true), Scenario::ExplicitSession).await;
    let container = read.container().unwrap().clone();
    let (release, gate) = futures::channel::oneshot::channel();
    let gate = Mutex::new(Some(gate));
    let fetcher = driver.pk_range_page_fetcher(
        options(false),
        Some(Instant::now() + Duration::from_secs(30)),
    );
    let mut initializer = Box::pin(driver.pk_range_cache.try_lookup_result(
        &container,
        false,
        |container, continuation| {
            let gate = gate.lock().unwrap().take();
            let fetcher = &fetcher;
            async move {
                if let Some(gate) = gate {
                    gate.await.expect("test releases topology initialization");
                }
                fetcher(container, continuation).await
            }
        },
    ));
    assert!(futures::poll!(initializer.as_mut()).is_pending());
    assert!(gate.lock().unwrap().is_none());

    let error = tokio::time::timeout(
        Duration::from_secs(2),
        driver.load_session_token_routing_map(
            &container,
            options(false),
            Some(Instant::now() + Duration::from_millis(20)),
            false,
        ),
    )
    .await
    .expect("short-deadline waiter must not wait for initialization")
    .unwrap_err();
    assert_eq!(error.status().status_code(), StatusCode::RequestTimeout);
    assert_eq!(
        error.status().sub_status(),
        Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT),
    );
    assert_eq!(client.range_requests.load(Ordering::SeqCst), 0);

    release.send(()).unwrap();
    let initialized = initializer.await.unwrap().unwrap();
    assert_eq!(initialized.ranges().len(), 2);
    let completed_fetches = client.range_requests.load(Ordering::SeqCst);
    assert!(completed_fetches > 0);
    let cached = driver
        .load_session_token_routing_map(&container, options(false), None, false)
        .await
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(&initialized, &cached));
    assert_eq!(
        client.range_requests.load(Ordering::SeqCst),
        completed_fetches
    );
}

#[tokio::test]
async fn classic_session_progress_survives_an_overlapping_failed_topology_refresh() {
    let (driver, client, read) = setup_with_topology_mode(
        account_properties(1, false, false),
        Scenario::SplitOnWrite,
        PartitionTopologyCacheMode::Eager,
    )
    .await;
    let container = read.container().unwrap().clone();
    driver
        .resolve_all_partition_key_ranges(&container, false)
        .await
        .unwrap();
    let write = CosmosOperation::create_item(ItemReference::from_name(
        &container,
        PartitionKey::from("key"),
        "one",
    ))
    .with_body(br#"{"id":"one","pk":"key"}"#.to_vec());
    let (write_release, write_gate) = futures::channel::oneshot::channel();
    *client.response_gate.lock().unwrap() = Some(write_gate);
    let mut write = Box::pin(driver.execute_singleton_operation(write, options(false)));
    assert!(futures::poll!(write.as_mut()).is_pending());
    assert_eq!(client.item_requests.load(Ordering::SeqCst), 1);

    let (refresh_release, refresh_gate) = futures::channel::oneshot::channel();
    let refresh_gate = Mutex::new(Some(refresh_gate));
    let mut refresh = Box::pin(driver.pk_range_cache.try_lookup_result(
        &container,
        true,
        |_, _| {
            let gate = refresh_gate.lock().unwrap().take();
            async move {
                if let Some(gate) = gate {
                    gate.await.expect("test releases the refresh");
                }
                None::<crate::driver::cache::PkRangeFetchResult>
            }
        },
    ));
    assert!(futures::poll!(refresh.as_mut()).is_pending());
    assert!(refresh_gate.lock().unwrap().is_none());
    write_release.send(()).unwrap();
    assert!(futures::poll!(write.as_mut()).is_pending());
    refresh_release.send(()).unwrap();
    let (response, old_snapshot) = tokio::join!(write, refresh);
    assert_eq!(response.unwrap().status(), StatusCode::Created);
    let old_snapshot = old_snapshot.unwrap().unwrap();
    assert_eq!(old_snapshot.ranges()[0].id, "0");
    assert_eq!(
        driver
            .session_manager
            .resolve_session_token(&read, None, Some("1"))
            .unwrap()
            .as_str(),
        "1:1#300#1=30"
    );

    driver
        .execute_singleton_operation(read, options(false))
        .await
        .unwrap();
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].session.as_deref(), Some("0:1#100#1=10"));
}

#[tokio::test]
async fn classic_logical_reads_preserve_child_progress_after_stale_parent_routing() {
    for mode in [
        PartitionTopologyCacheMode::Eager,
        PartitionTopologyCacheMode::Lazy,
    ] {
        for hedging in [false, true] {
            for scenario in [
                Scenario::SplitOnWrite,
                Scenario::SplitOnRead,
                Scenario::SplitOnConflict,
                Scenario::SplitTopologyUnavailable,
            ] {
                let (driver, client, read) =
                    setup_with_topology_mode(account_properties(2, false, false), scenario, mode)
                        .await;
                let container = read.container().unwrap().clone();
                driver
                    .resolve_all_partition_key_ranges(&container, false)
                    .await
                    .unwrap();
                let options = options(hedging);
                let mut retained_plan = driver
                    .plan_operation(read.clone(), &options, None, &PlanOptions::default())
                    .await
                    .unwrap();
                let first = if scenario == Scenario::SplitOnRead {
                    read.clone()
                } else {
                    CosmosOperation::create_item(ItemReference::from_name(
                        &container,
                        PartitionKey::from("key"),
                        "one",
                    ))
                    .with_body(br#"{"id":"one","pk":"key"}"#.to_vec())
                };
                let result = driver
                    .execute_singleton_operation(first, options.clone())
                    .await;
                if scenario == Scenario::SplitOnConflict {
                    assert_eq!(
                        result.unwrap_err().status().status_code(),
                        StatusCode::Conflict
                    );
                } else {
                    assert_eq!(
                        result.unwrap().status(),
                        if scenario == Scenario::SplitOnRead {
                            StatusCode::Ok
                        } else {
                            StatusCode::Created
                        }
                    );
                }
                driver
                    .execute_plan(&mut retained_plan, Some(container.clone()), options.clone())
                    .await
                    .unwrap()
                    .unwrap();
                driver
                    .resolve_all_partition_key_ranges(&container, true)
                    .await
                    .unwrap();
                let range_requests = client.range_requests.load(Ordering::SeqCst);
                let response = driver
                    .execute_singleton_operation(read, options)
                    .await
                    .unwrap();
                assert_eq!(
                    response.diagnostics_ref().hedge_diagnostics().is_some(),
                    hedging
                );
                if scenario != Scenario::SplitTopologyUnavailable {
                    assert_eq!(client.range_requests.load(Ordering::SeqCst), range_requests);
                }
                let requests = client.requests.lock().unwrap();
                assert_eq!(
                    requests.len(),
                    3,
                    "{mode:?}, {scenario:?}, hedging={hedging}"
                );
                assert_eq!(
                    requests[0].session.as_deref(),
                    if scenario == Scenario::SplitOnRead {
                        Some("0:1#100#1=10")
                    } else {
                        None
                    }
                );
                let expected = if scenario == Scenario::SplitTopologyUnavailable {
                    "0:1#100#1=10"
                } else {
                    "1:1#300#1=30"
                };
                assert_eq!(requests[1].session.as_deref(), Some(expected));
                assert_eq!(requests[2].session.as_deref(), Some(expected));
                assert!(requests.iter().all(|request| !request.thin));
            }
        }
    }
}

#[tokio::test]
async fn activation_after_planning_resolves_topology_and_sends_scoped_token() {
    let (driver, client, operation) =
        setup(account_properties(1, false, false), Scenario::Success).await;
    let container = operation.container().cloned();
    let options = options(false);
    let mut plan = driver
        .plan_operation(operation, &options, None, &PlanOptions::default())
        .await
        .unwrap();
    assert_eq!(client.range_requests.load(Ordering::SeqCst), 0);
    client.publish(account_properties(2, true, true)).await;
    let response = driver
        .execute_plan(&mut plan, container, options)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::Ok);
    assert_eq!(client.range_requests.load(Ordering::SeqCst), 2);
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(requests[0].thin);
    assert_eq!(requests[0].session.as_deref(), Some(SCOPED_TOKEN));
}

#[tokio::test]
async fn activation_between_retries_preserves_established_session_on_wire() {
    let (driver, client, operation) = setup(
        account_properties(1, false, false),
        Scenario::ActivateBeforeRetry,
    )
    .await;
    let response = driver
        .execute_singleton_operation(operation, options(false))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::Ok);
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].thin);
    assert!(requests[1].thin);
    for request in requests.iter() {
        assert_eq!(request.session.as_deref(), Some(SCOPED_TOKEN));
    }
    assert_eq!(client.range_requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn activation_before_retry_hedge_preserves_session_on_both_legs() {
    let (driver, client, operation) = setup(
        account_properties(1, false, false),
        Scenario::ActivateBeforeHedge,
    )
    .await;
    let response = tokio::time::timeout(
        Duration::from_secs(5),
        driver.execute_singleton_operation(operation, options(true)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(response.status(), StatusCode::Ok);
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_ne!(
        requests[2].host, requests[3].host,
        "both hedge regions must dispatch"
    );
    assert!(requests[2].thin && requests[3].thin);
    for request in requests.iter() {
        assert_eq!(request.session.as_deref(), Some(SCOPED_TOKEN));
    }
    assert_eq!(client.range_requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn activation_before_retry_hedge_loads_topology_for_explicit_compound_tokens() {
    for (token, expected) in [
        (COMPOSITE_TOKEN, Some(SCOPED_TOKEN)),
        ("0:bad,1:1#20", None),
    ] {
        let (driver, client, operation) = setup(
            account_properties(1, false, false),
            Scenario::ActivateBeforeHedge,
        )
        .await;
        let operation = operation.with_session_token(token);
        let response = tokio::time::timeout(
            Duration::from_secs(5),
            driver.execute_singleton_operation(operation, options(true)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status(), StatusCode::Ok);
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[2].thin && requests[3].thin);
        assert_ne!(
            requests[2].host, requests[3].host,
            "both hedge regions must dispatch after retry advancement"
        );
        assert!(!requests[0].thin);
        for request in requests.iter() {
            assert_eq!(request.session.as_deref(), expected);
            assert_ne!(request.read_consistency_strategy, Some(0x01));
        }
        for attempt in response.diagnostics_ref().requests().iter() {
            assert_session_token_fallback(
                attempt,
                expected
                    .is_none()
                    .then_some("session_downgraded_to_eventual"),
            );
        }
        assert!(client.range_requests.load(Ordering::SeqCst) > 0);
    }
}

#[tokio::test]
async fn excluded_thin_region_scopes_classic_session_progress() {
    let (driver, client, operation) =
        setup(account_properties(2, false, true), Scenario::Success).await;
    let mut options = options(false);
    options.excluded_regions = Some([Region::new("West US")].into_iter().collect());
    let response = driver
        .execute_singleton_operation(operation, options)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::Ok);
    assert_eq!(client.range_requests.load(Ordering::SeqCst), 2);
    let requests = client.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].host, "test-east.documents.azure.com");
    assert!(!requests[0].thin);
    assert_eq!(requests[0].session.as_deref(), Some(SCOPED_TOKEN));
}

const PARENT_PROGRESS: &str = "0:1#14#1=8";
const SPLIT_PROGRESS: &str = "0:1#14#1=8,2:1#90#1=89";

/// Caches parent 0 as the whole topology while session progress already names child 2.
async fn setup_stale_parent_topology(
    v2: bool,
) -> (
    Arc<CosmosDriver>,
    Arc<ScenarioClient>,
    CosmosOperation,
    ContainerReference,
    usize,
) {
    let (driver, client, read) = setup_with_session_token(
        account_properties(1, v2, false),
        Scenario::TargetRangeSplit,
        PartitionTopologyCacheMode::Lazy,
        Some(SPLIT_PROGRESS),
    )
    .await;
    let container = read.container().unwrap().clone();
    driver
        .resolve_all_partition_key_ranges(&container, false)
        .await
        .unwrap();
    let fetches = client.range_requests.load(Ordering::SeqCst);
    (driver, client, read, container, fetches)
}

fn session_options(automatic: bool) -> OperationOptions {
    let mut request_options = options(false);
    request_options.session_capturing_disabled = Some(!automatic);
    request_options.read_consistency_strategy = Some(ReadConsistencyStrategy::Session);
    request_options
}

async fn cached_range_ids(driver: &CosmosDriver, container: &ContainerReference) -> Vec<String> {
    driver
        .pk_range_cache
        .cached_routing_map(container)
        .await
        .unwrap()
        .unwrap()
        .ranges()
        .iter()
        .map(|range| range.id.clone())
        .collect()
}

fn assert_session_read(request: &Observation, v2: bool, session: Option<&str>) {
    assert_eq!(request.thin, v2);
    assert_eq!(request.session.as_deref(), session);
    if v2 {
        assert_eq!(request.read_consistency_strategy, Some(0x02));
    } else {
        assert_eq!(
            request.gateway_read_consistency_strategy.as_deref(),
            Some("Session")
        );
    }
}

#[tokio::test]
async fn stale_parent_topology_sends_parent_progress_then_refreshes_in_background() {
    for v2 in [false, true] {
        for automatic in [false, true] {
            let (driver, client, read, container, fetches) = setup_stale_parent_topology(v2).await;
            client.unrelated_range_split.store(true, Ordering::SeqCst);
            let read = if automatic {
                read
            } else {
                read.with_session_token(SPLIT_PROGRESS)
            };
            let release = hold_topology_response(&client);
            let first = tokio::time::timeout(
                Duration::from_secs(2),
                driver.execute_singleton_operation(read.clone(), session_options(automatic)),
            )
            .await
            .expect("the read must not wait for the background refresh")
            .unwrap();
            assert_session_token_fallback(&first.diagnostics_ref().requests()[0], None);
            assert!(client.range_requests.load(Ordering::SeqCst) <= fetches + 1);
            finish_background_refresh(&driver, &container, release).await;
            assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 2);
            assert_eq!(cached_range_ids(&driver, &container).await, ["2", "3"]);

            let second = driver
                .execute_singleton_operation(read, session_options(automatic))
                .await
                .unwrap();
            assert_session_token_fallback(&second.diagnostics_ref().requests()[0], None);
            assert!(driver.pk_range_cache.pending_fill(&container).is_none());
            assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 2);
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert_session_read(&requests[0], v2, Some(PARENT_PROGRESS));
            // Automatic capture merged the first response into the parent's progress.
            assert_session_read(
                &requests[1],
                v2,
                Some(if automatic {
                    "2:1#900#1=90"
                } else {
                    "2:1#90#1=89"
                }),
            );
        }
    }
}

#[tokio::test]
async fn offline_maximum_refreshes_only_for_an_unknown_child() {
    const KNOWN: &str = "0:1#14#1=8,3:1#100";
    const WITH_CHILD: &str = "0:1#14#1=8,3:1#100,2:1#90#1=89";
    for v2 in [false, true] {
        for automatic in [true, false] {
            let (driver, client, read) = setup_with_session_token(
                account_properties(1, v2, false),
                Scenario::OfflineMaximum,
                PartitionTopologyCacheMode::Lazy,
                automatic.then_some(KNOWN),
            )
            .await;
            let container = read.container().unwrap().clone();
            driver
                .resolve_all_partition_key_ranges(&container, false)
                .await
                .unwrap();
            assert_eq!(cached_range_ids(&driver, &container).await, ["0", "3"]);
            let fetches = client.range_requests.load(Ordering::SeqCst);
            let release = hold_topology_response(&client);
            let known = if automatic {
                read.clone()
            } else {
                read.clone().with_session_token(KNOWN)
            };
            for _ in 0..3 {
                driver
                    .execute_singleton_operation(known.clone(), session_options(automatic))
                    .await
                    .unwrap();
                assert!(driver.pk_range_cache.pending_fill(&container).is_none());
                assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches);
            }

            let with_child = if automatic {
                driver.session_manager.capture_session_token(
                    &read,
                    &CosmosResponseHeaders {
                        session_token: Some(SessionToken::new("2:1#90#1=89")),
                        ..Default::default()
                    },
                );
                read
            } else {
                read.with_session_token(WITH_CHILD)
            };
            driver
                .execute_singleton_operation(with_child, session_options(automatic))
                .await
                .unwrap();
            finish_background_refresh(&driver, &container, release).await;
            // The incremental refresh receives a single 304 for the unchanged map.
            assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 1);
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 4);
            for request in requests.iter() {
                assert_session_read(request, v2, Some(PARENT_PROGRESS));
            }
        }
    }
}

#[tokio::test]
async fn stale_topology_detections_share_one_background_refresh() {
    for v2 in [false, true] {
        let (driver, client, read, container, fetches) = setup_stale_parent_topology(v2).await;
        let stale = driver
            .pk_range_cache
            .cached_routing_map(&container)
            .await
            .unwrap()
            .unwrap();
        client.unrelated_range_split.store(true, Ordering::SeqCst);
        let explicit = read.clone().with_session_token(SPLIT_PROGRESS);
        let release = hold_topology_response(&client);
        driver
            .execute_singleton_operation(explicit.clone(), session_options(false))
            .await
            .unwrap();
        let refresh = driver
            .pk_range_cache
            .pending_fill(&container)
            .expect("the first detection starts a refresh");
        tokio::time::timeout(Duration::from_secs(2), async {
            while client.range_requests.load(Ordering::SeqCst) == fetches {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for (read, automatic) in [(read, true), (explicit, false)] {
            driver
                .execute_singleton_operation(read, session_options(automatic))
                .await
                .unwrap();
        }
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 1);
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), refresh)
            .await
            .unwrap();
        assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 2);

        // A detection from the pre-refresh snapshot is obsolete once a newer map is published.
        assert!(
            !driver
                .start_session_topology_refresh(&container, &stale, options(false))
                .await
        );
        assert!(driver.pk_range_cache.pending_fill(&container).is_none());
        assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 2);
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for request in requests.iter() {
            assert_session_read(request, v2, Some(PARENT_PROGRESS));
        }
    }
}

#[tokio::test]
async fn failed_or_unchanged_background_refresh_keeps_progress_and_allows_retry() {
    for v2 in [false, true] {
        for failure in [false, true] {
            let (driver, client, read, container, fetches) = setup_stale_parent_topology(v2).await;
            client.topology_unavailable.store(failure, Ordering::SeqCst);
            let read = read.with_session_token(SPLIT_PROGRESS);
            let release = hold_topology_response(&client);
            let first = driver
                .execute_singleton_operation(read.clone(), session_options(false))
                .await
                .unwrap();
            assert_session_token_fallback(&first.diagnostics_ref().requests()[0], None);
            finish_background_refresh(&driver, &container, release).await;
            // A failed pinned refresh also retries cold; an unchanged one returns one 304.
            let fetches = fetches + if failure { 2 } else { 1 };
            assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches);
            assert_eq!(cached_range_ids(&driver, &container).await, ["0"]);

            client.topology_unavailable.store(false, Ordering::SeqCst);
            client.unrelated_range_split.store(true, Ordering::SeqCst);
            let release = hold_topology_response(&client);
            driver
                .execute_singleton_operation(read.clone(), session_options(false))
                .await
                .unwrap();
            finish_background_refresh(&driver, &container, release).await;
            assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 2);
            assert_eq!(cached_range_ids(&driver, &container).await, ["2", "3"]);

            driver
                .execute_singleton_operation(read, session_options(false))
                .await
                .unwrap();
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 3);
            assert_session_read(&requests[0], v2, Some(PARENT_PROGRESS));
            assert_session_read(&requests[1], v2, Some(PARENT_PROGRESS));
            assert_session_read(&requests[2], v2, Some("2:1#90#1=89"));
        }
    }
}

#[tokio::test]
async fn background_refresh_outlives_read_deadline_and_cancellation() {
    for cancel in [false, true] {
        let (driver, client, read, container, _) = setup_stale_parent_topology(false).await;
        client.unrelated_range_split.store(true, Ordering::SeqCst);
        let read = read.with_session_token(SPLIT_PROGRESS);
        let mut request_options = session_options(false);
        request_options.end_to_end_latency_policy = Some(EndToEndOperationLatencyPolicy::new(
            Duration::from_millis(100),
        ));
        let release = hold_topology_response(&client);
        if cancel {
            let (_hold_response, response_gate) = futures::channel::oneshot::channel();
            *client.response_gate.lock().unwrap() = Some(response_gate);
            let mut pending_read =
                Box::pin(driver.execute_singleton_operation(read.clone(), request_options));
            tokio::time::timeout(Duration::from_secs(2), async {
                while client.requests.lock().unwrap().is_empty() {
                    assert!(futures::poll!(pending_read.as_mut()).is_pending());
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            drop(pending_read);
        } else {
            let response = driver
                .execute_singleton_operation(read.clone(), request_options)
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::Ok);
        }
        let refresh = driver
            .pk_range_cache
            .pending_fill(&container)
            .expect("stale topology starts a background refresh");
        tokio::time::sleep(Duration::from_millis(200)).await;
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), refresh)
            .await
            .unwrap();
        assert_eq!(cached_range_ids(&driver, &container).await, ["2", "3"]);

        driver
            .execute_singleton_operation(read, session_options(false))
            .await
            .unwrap();
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].session.as_deref(), Some(PARENT_PROGRESS));
        assert_eq!(requests[1].session.as_deref(), Some("2:1#90#1=89"));
    }
}

#[tokio::test]
async fn response_capture_keeps_cold_maps_lazy_and_respects_capture_disable() {
    for v2 in [false, true] {
        for capture in [false, true] {
            let (driver, client, read) = setup_with_session_token(
                account_properties(1, v2, false),
                Scenario::TargetRangeSplit,
                PartitionTopologyCacheMode::Lazy,
                None,
            )
            .await;
            let container = read.container().unwrap();
            if !capture {
                driver
                    .resolve_all_partition_key_ranges(container, false)
                    .await
                    .unwrap();
            }
            *client.response_token.lock().unwrap() = Some("2:1#1000".into());
            let before = client.range_requests.load(Ordering::SeqCst);
            driver
                .execute_singleton_operation(read.clone(), session_options(capture))
                .await
                .unwrap();
            assert_eq!(
                driver
                    .session_manager
                    .resolve_session_token(&read, None, Some("2"))
                    .is_some(),
                capture
            );
            assert_eq!(client.range_requests.load(Ordering::SeqCst), before);
            assert_eq!(
                driver
                    .pk_range_cache
                    .cached_routing_map(container)
                    .await
                    .unwrap()
                    .is_none(),
                capture
            );
        }
    }
}

#[tokio::test]
async fn split_away_parent_progress_keeps_session_with_fallback() {
    for v2 in [false, true] {
        let (driver, client, read) = setup_with_session_token(
            account_properties(1, v2, false),
            Scenario::UnrelatedRangeSplit,
            PartitionTopologyCacheMode::Lazy,
            Some("1:1#20"),
        )
        .await;
        client.unrelated_range_split.store(true, Ordering::SeqCst);
        let container = read.container().unwrap().clone();
        driver
            .resolve_all_partition_key_ranges(&container, false)
            .await
            .unwrap();
        let fetches = client.range_requests.load(Ordering::SeqCst);
        let response = driver
            .execute_singleton_operation(read, session_options(true))
            .await
            .unwrap();
        // The untouched-target refresh runs once; a retired ancestor remains ambiguous.
        assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches + 1);
        assert!(driver.pk_range_cache.pending_fill(&container).is_none());
        assert_session_token_fallback(
            &response.diagnostics_ref().requests()[0],
            Some("session_downgraded_to_eventual"),
        );
        let requests = client.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_session_read(&requests[0], v2, None);
    }
}

#[tokio::test]
async fn passthrough_and_ineligible_session_reads_never_start_background_refresh() {
    for v2 in [false, true] {
        for (explicit, strategy, expected) in [
            (
                Some("2:1#90#1=89"),
                ReadConsistencyStrategy::Session,
                Some("2:1#90#1=89"),
            ),
            (
                Some(SPLIT_PROGRESS),
                ReadConsistencyStrategy::Eventual,
                None,
            ),
            (None, ReadConsistencyStrategy::Eventual, None),
        ] {
            let (driver, client, read, container, fetches) = setup_stale_parent_topology(v2).await;
            client.unrelated_range_split.store(true, Ordering::SeqCst);
            let mut request_options = session_options(explicit.is_none());
            request_options.read_consistency_strategy = Some(strategy);
            let read = match explicit {
                Some(token) => read.with_session_token(token),
                None => read,
            };
            driver
                .execute_singleton_operation(read, request_options)
                .await
                .unwrap();
            assert!(driver.pk_range_cache.pending_fill(&container).is_none());
            assert_eq!(client.range_requests.load(Ordering::SeqCst), fetches);
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].thin, v2);
            assert_eq!(requests[0].session.as_deref(), expected);
        }
    }
}
