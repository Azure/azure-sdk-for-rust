// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use std::{
    error::Error,
    fmt,
    num::NonZeroU32,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
    time::Duration,
};

use azure_core::http::{Method, Request, StatusCode, Url};
use azure_data_cosmos_driver::{
    diagnostics::{DiagnosticsContext, ExecutionContext, HedgeTerminalState, ThresholdBreach},
    error::{
        status_codes::{self, substatus},
        CosmosError, SubStatusCode,
    },
    fault_injection::{
        CustomResponseBuilder, FaultInjectionConditionBuilder, FaultInjectionResult,
        FaultInjectionResultBuilder, FaultInjectionRule, FaultInjectionRuleBuilder,
        FaultOperationType,
    },
    in_memory_emulator::{
        ConsistencyLevel, InMemoryEmulatorHttpClient, ReplicationConfig, RequestObserver,
        VirtualAccountConfig, VirtualRegion, WriteMode,
    },
    models::{
        AccountReference, ContainerReference, ContinuationToken, CosmosOperation, FeedRange,
        ItemReference, MaxItemCountHint, PartitionKey, SessionToken,
    },
    options::{
        AvailabilityStrategy, DiagnosticsThresholds, DriverOptions, EndToEndOperationLatencyPolicy,
        ExcludedRegions, OperationOptions, OperationOptionsBuilder, PlanOptions, QueryPlanMode,
        Region, ThrottlingRetryOptionsBuilder,
    },
    CosmosDriver, OperationPlan,
};
use tokio::time::timeout;

use super::{
    create_item_request, host_recorder::HostRecorder, page_document_values, GATEWAY_URL,
    SESSION_TOKEN,
};

mod query_retries;

const WEST_GATEWAY_URL: &str = "https://westus.emulator.local";
const DATABASE_NAME: &str = "recreation-db";
const CONTAINER_NAME: &str = "recreation-coll";
const ITEM_ID: &str = "replacement-item";
const PARTITION_KEY_VALUE: &str = "pk1";

fn stale_response(status: StatusCode, sub_status: SubStatusCode) -> FaultInjectionResult {
    let response = CustomResponseBuilder::new(status)
        .with_sub_status(sub_status.value())
        .with_body(br#"{"code":"Injected","message":"container metadata is stale"}"#.to_vec())
        .build();
    FaultInjectionResultBuilder::new()
        .with_custom_response(response)
        .build()
}

fn response_rule(
    id: &'static str,
    status: StatusCode,
    sub_status: SubStatusCode,
    hit_limit: u32,
) -> Arc<FaultInjectionRule> {
    let condition = FaultInjectionConditionBuilder::new()
        .with_operation_type(FaultOperationType::ReadItem)
        .build();
    let rule = Arc::new(
        FaultInjectionRuleBuilder::new(id, stale_response(status, sub_status))
            .with_condition(condition)
            .with_hit_limit(hit_limit)
            .build(),
    );
    rule.disable();
    rule
}

async fn setup(
    rule: Arc<FaultInjectionRule>,
) -> (
    Arc<InMemoryEmulatorHttpClient>,
    Arc<CosmosDriver>,
    azure_data_cosmos_driver::models::ContainerReference,
) {
    setup_with_observer(rule, None).await
}

async fn setup_with_observer(
    rule: Arc<FaultInjectionRule>,
    observer: Option<Arc<dyn RequestObserver>>,
) -> (
    Arc<InMemoryEmulatorHttpClient>,
    Arc<CosmosDriver>,
    azure_data_cosmos_driver::models::ContainerReference,
) {
    let config = VirtualAccountConfig::new(vec![VirtualRegion::new(
        "East US",
        Url::parse(GATEWAY_URL).unwrap(),
    )])
    .unwrap()
    .with_consistency(ConsistencyLevel::Session);
    setup_with_config(vec![rule], observer, config, None).await
}

async fn setup_with_config(
    rules: Vec<Arc<FaultInjectionRule>>,
    observer: Option<Arc<dyn RequestObserver>>,
    config: VirtualAccountConfig,
    preferred_regions: Option<Vec<Region>>,
) -> (
    Arc<InMemoryEmulatorHttpClient>,
    Arc<CosmosDriver>,
    azure_data_cosmos_driver::models::ContainerReference,
) {
    let emulator = InMemoryEmulatorHttpClient::new(config);
    let emulator = Arc::new(match observer {
        Some(observer) => emulator.with_request_observer(observer),
        None => emulator,
    });
    let store = emulator.store();
    store.create_database(DATABASE_NAME);
    store.create_container(
        DATABASE_NAME,
        CONTAINER_NAME,
        serde_json::from_value(serde_json::json!({
            "paths": ["/pk"],
            "kind": "Hash",
            "version": 2
        }))
        .unwrap(),
    );
    let runtime = emulator
        .runtime_builder_with_fault_rules(rules)
        .build()
        .await
        .unwrap();
    let account =
        AccountReference::with_account_key(Url::parse(GATEWAY_URL).unwrap(), "ZW11bGF0b3Ita2V5");
    let mut driver_options = DriverOptions::builder(account);
    if let Some(preferred_regions) = preferred_regions {
        driver_options = driver_options.with_preferred_regions(preferred_regions);
    }
    let driver = runtime.create_driver(driver_options.build()).await.unwrap();
    let old_container = driver
        .resolve_container(DATABASE_NAME, CONTAINER_NAME, OperationOptions::default())
        .await
        .unwrap();
    (emulator, driver, old_container)
}

struct EnableRuleAfterContainerRefresh {
    armed: AtomicBool,
    rule: Arc<FaultInjectionRule>,
}

impl fmt::Debug for EnableRuleAfterContainerRefresh {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EnableRuleAfterContainerRefresh")
            .field("armed", &self.armed.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl RequestObserver for EnableRuleAfterContainerRefresh {
    fn on_request(&self, request: &Request) {
        if self.armed.load(Ordering::SeqCst) && is_container_get(request) {
            self.rule.enable();
        }
    }
}

fn is_container_get(request: &Request) -> bool {
    request.method() == Method::Get
        && request.url().path() == format!("/dbs/{DATABASE_NAME}/colls/{CONTAINER_NAME}")
}

async fn recreate_and_seed(emulator: &InMemoryEmulatorHttpClient) {
    let container_url = Url::parse(&format!(
        "{GATEWAY_URL}/dbs/{DATABASE_NAME}/colls/{CONTAINER_NAME}"
    ))
    .unwrap();
    let response = emulator
        .execute_request(&Request::new(container_url, Method::Delete))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NoContent);

    emulator.store().create_container(
        DATABASE_NAME,
        CONTAINER_NAME,
        serde_json::from_value(serde_json::json!({
            "paths": ["/pk"],
            "kind": "Hash",
            "version": 2
        }))
        .unwrap(),
    );

    seed_at(emulator, GATEWAY_URL, ITEM_ID).await;
}

async fn seed_at(emulator: &InMemoryEmulatorHttpClient, gateway_url: &str, id: &str) {
    seed_in_partition(emulator, gateway_url, id, PARTITION_KEY_VALUE).await;
}

async fn seed_in_partition(
    emulator: &InMemoryEmulatorHttpClient,
    gateway_url: &str,
    id: &str,
    partition_key: &str,
) -> SessionToken {
    let request = create_item_request(
        gateway_url,
        DATABASE_NAME,
        CONTAINER_NAME,
        &serde_json::json!({"id": id, "pk": partition_key, "value": 1}),
        &serde_json::to_string(&[partition_key]).unwrap(),
        false,
    );
    let response = emulator.execute_request(&request).await.unwrap();
    assert_eq!(response.status(), StatusCode::Created);
    SessionToken::new(
        response
            .headers()
            .get_str(&SESSION_TOKEN)
            .unwrap()
            .to_owned(),
    )
}

async fn verify_recovery(rule: Arc<FaultInjectionRule>, expected_fault_count: u32) {
    let (emulator, driver, old_container) = setup(rule.clone()).await;
    recreate_and_seed(&emulator).await;
    rule.enable();

    let response = driver
        .execute_singleton_operation(
            CosmosOperation::read_item(ItemReference::from_name(
                &old_container,
                PartitionKey::from(PARTITION_KEY_VALUE),
                ITEM_ID.to_owned(),
            )),
            OperationOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::Ok);
    assert_eq!(rule.hit_count(), expected_fault_count);
    assert_eq!(
        response.diagnostics().request_count(),
        expected_fault_count as usize + 1
    );
}

#[tokio::test]
async fn name_cache_stale_410_1000_refreshes_and_retries_once() {
    let rule = response_rule(
        "recreation-410-1000",
        StatusCode::Gone,
        substatus::NAME_CACHE_STALE,
        1,
    );
    verify_recovery(rule, 1).await;
}

#[tokio::test]
async fn exhausted_read_session_404_1002_refreshes_and_retries_once() {
    let rule = response_rule(
        "recreation-404-1002",
        StatusCode::NotFound,
        substatus::READ_SESSION_NOT_AVAILABLE,
        3,
    );
    verify_recovery(rule, 3).await;
}

#[tokio::test]
async fn repeated_recreation_signal_does_not_receive_a_second_recovery_budget() {
    let rule = response_rule(
        "recreation-410-1000-after-refresh",
        StatusCode::Gone,
        substatus::NAME_CACHE_STALE,
        u32::MAX,
    );
    let observer = Arc::new(EnableRuleAfterContainerRefresh {
        armed: AtomicBool::new(false),
        rule: Arc::clone(&rule),
    });
    let (emulator, driver, old_container) =
        setup_with_observer(rule.clone(), Some(observer.clone())).await;
    recreate_and_seed(&emulator).await;
    observer.armed.store(true, Ordering::SeqCst);

    let error = driver
        .execute_singleton_operation(
            CosmosOperation::read_item(ItemReference::from_name(
                &old_container,
                PartitionKey::from(PARTITION_KEY_VALUE),
                ITEM_ID.to_owned(),
            )),
            OperationOptions::default(),
        )
        .await
        .unwrap_err();

    assert_eq!(error.status().status_code(), StatusCode::Gone);
    assert_eq!(
        error.status().sub_status().map(|value| value.into()),
        Some(1000)
    );
    // Eager topology priming completes before the replacement request. The
    // replacement and its ordinary 410 routing retries consume four hits. Any
    // additional hit means the plan coordinator incorrectly opened another
    // recreation recovery after that sequence terminated.
    assert_eq!(rule.hit_count(), 4);
}

#[tokio::test]
async fn recreation_refresh_honors_excluded_regions() {
    let recreation_response = CustomResponseBuilder::new(StatusCode::Gone)
        .with_sub_status(1000)
        .with_body(br#"{"code":"Injected","message":"container metadata is stale"}"#.to_vec())
        .build();
    let recreation_rule = Arc::new(
        FaultInjectionRuleBuilder::new(
            "recreation-options-excluded-region",
            FaultInjectionResultBuilder::new()
                .with_custom_response(recreation_response)
                .build(),
        )
        .with_condition(
            FaultInjectionConditionBuilder::new()
                .with_operation_type(FaultOperationType::ReadItem)
                .with_region(Region::WEST_US)
                .build(),
        )
        .with_hit_limit(1)
        .build(),
    );
    recreation_rule.disable();
    let metadata_rule = Arc::new(
        FaultInjectionRuleBuilder::new(
            "recreation-metadata-excluded-region",
            FaultInjectionResultBuilder::new()
                .with_delay(Duration::from_millis(1))
                .build(),
        )
        .with_condition(
            FaultInjectionConditionBuilder::new()
                .with_operation_type(FaultOperationType::MetadataReadContainer)
                .with_region(Region::EAST_US)
                .build(),
        )
        .build(),
    );
    metadata_rule.disable();
    let west_metadata_rule = Arc::new(
        FaultInjectionRuleBuilder::new(
            "recreation-metadata-included-region",
            FaultInjectionResultBuilder::new()
                .with_delay(Duration::from_millis(1))
                .build(),
        )
        .with_condition(
            FaultInjectionConditionBuilder::new()
                .with_operation_type(FaultOperationType::MetadataReadContainer)
                .with_region(Region::WEST_US)
                .build(),
        )
        .build(),
    );
    west_metadata_rule.disable();
    let config = VirtualAccountConfig::new(vec![
        VirtualRegion::new("East US", Url::parse(GATEWAY_URL).unwrap()),
        VirtualRegion::new("West US", Url::parse(WEST_GATEWAY_URL).unwrap()),
    ])
    .unwrap()
    .with_consistency(ConsistencyLevel::Session);
    let (emulator, driver, old_container) = setup_with_config(
        vec![
            recreation_rule.clone(),
            metadata_rule.clone(),
            west_metadata_rule.clone(),
        ],
        None,
        config,
        Some(vec![Region::EAST_US, Region::WEST_US]),
    )
    .await;
    recreate_and_seed(&emulator).await;
    emulator
        .store()
        .set_write_mode(azure_data_cosmos_driver::in_memory_emulator::WriteMode::Multi);
    seed_at(&emulator, WEST_GATEWAY_URL, ITEM_ID).await;
    emulator
        .store()
        .set_write_mode(azure_data_cosmos_driver::in_memory_emulator::WriteMode::Single);
    recreation_rule.enable();
    metadata_rule.enable();
    west_metadata_rule.enable();

    let mut options = OperationOptions::default();
    options.excluded_regions = Some(ExcludedRegions::from_iter([Region::EAST_US]));
    let response = driver
        .execute_singleton_operation(
            CosmosOperation::read_item(ItemReference::from_name(
                &old_container,
                PartitionKey::from(PARTITION_KEY_VALUE),
                ITEM_ID.to_owned(),
            )),
            options,
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::Ok);
    assert_eq!(recreation_rule.hit_count(), 1);
    assert_eq!(west_metadata_rule.hit_count(), 1);
    assert_eq!(
        metadata_rule.hit_count(),
        0,
        "the container refresh must not use an excluded region"
    );
}

fn delayed_container_get(delay: Duration) -> Arc<FaultInjectionRule> {
    let rule = Arc::new(
        FaultInjectionRuleBuilder::new(
            "recreation-metadata-deadline",
            FaultInjectionResultBuilder::new().with_delay(delay).build(),
        )
        .with_condition(
            FaultInjectionConditionBuilder::new()
                .with_operation_type(FaultOperationType::MetadataReadContainer)
                .build(),
        )
        .build(),
    );
    rule.disable();
    rule
}

#[tokio::test]
async fn recreation_refresh_shares_original_deadline() {
    let recreation_response = CustomResponseBuilder::new(StatusCode::Gone)
        .with_sub_status(1000)
        .with_body(br#"{"code":"Injected","message":"container metadata is stale"}"#.to_vec())
        .build();
    let recreation_rule = Arc::new(
        FaultInjectionRuleBuilder::new(
            "recreation-options-deadline",
            FaultInjectionResultBuilder::new()
                .with_custom_response(recreation_response)
                .with_delay(Duration::from_millis(600))
                .build(),
        )
        .with_condition(
            FaultInjectionConditionBuilder::new()
                .with_operation_type(FaultOperationType::ReadItem)
                .build(),
        )
        .with_hit_limit(1)
        .build(),
    );
    recreation_rule.disable();
    let metadata_rule = delayed_container_get(Duration::from_millis(600));
    let config = VirtualAccountConfig::new(vec![VirtualRegion::new(
        "East US",
        Url::parse(GATEWAY_URL).unwrap(),
    )])
    .unwrap()
    .with_consistency(ConsistencyLevel::Session);
    let (emulator, driver, old_container) = setup_with_config(
        vec![recreation_rule.clone(), metadata_rule.clone()],
        None,
        config,
        None,
    )
    .await;
    recreate_and_seed(&emulator).await;
    recreation_rule.enable();
    metadata_rule.enable();

    let mut options = OperationOptions::default();
    options.end_to_end_latency_policy =
        Some(EndToEndOperationLatencyPolicy::new(Duration::from_secs(1)));
    let result = driver
        .execute_singleton_operation(
            CosmosOperation::read_item(ItemReference::from_name(
                &old_container,
                PartitionKey::from(PARTITION_KEY_VALUE),
                ITEM_ID.to_owned(),
            )),
            options,
        )
        .await;

    assert_eq!(recreation_rule.hit_count(), 1);
    assert_eq!(metadata_rule.hit_count(), 1);
    let error = result.unwrap_err();
    assert_eq!(error.status().status_code(), StatusCode::RequestTimeout);
    assert_eq!(
        error.status().sub_status(),
        Some(azure_data_cosmos_driver::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT)
    );
}

#[derive(Debug)]
struct StaleQueryFault {
    rule: Arc<FaultInjectionRule>,
    container_gets: AtomicU32,
    requests: HostRecorder,
    query_sessions: std::sync::Mutex<Vec<Option<String>>>,
}

impl StaleQueryFault {
    fn arm(&self) {
        self.container_gets.store(0, Ordering::SeqCst);
        self.requests.clear();
        self.query_sessions.lock().unwrap().clear();
        self.rule.enable();
    }
}

impl RequestObserver for StaleQueryFault {
    fn on_request(&self, request: &Request) {
        self.requests.on_request(request);
        if request
            .headers()
            .get_optional_str(&azure_core::http::headers::HeaderName::from_static(
                "x-ms-documentdb-isquery",
            ))
            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
        {
            self.query_sessions.lock().unwrap().push(
                request
                    .headers()
                    .get_optional_str(&SESSION_TOKEN)
                    .map(str::to_owned),
            );
        }
        if is_container_get(request) {
            self.container_gets.fetch_add(1, Ordering::SeqCst);
            // An ordinary retry cannot clear the stale response; only a name lookup can.
            self.rule.disable();
        }
    }
}

struct HedgedQuery {
    emulator: Arc<InMemoryEmulatorHttpClient>,
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
    fault: Arc<StaleQueryFault>,
}

impl HedgedQuery {
    async fn new(status: StatusCode, sub_status: SubStatusCode, region: Option<Region>) -> Self {
        Self::with_rules(status, sub_status, region, Vec::new()).await
    }

    async fn with_rules(
        status: StatusCode,
        sub_status: SubStatusCode,
        region: Option<Region>,
        rules: Vec<Arc<FaultInjectionRule>>,
    ) -> Self {
        let rule =
            FaultInjectionRuleBuilder::new("stale-query-page", stale_response(status, sub_status));
        Self::with_query_fault(rule, region, rules).await
    }

    async fn with_query_fault(
        rule: FaultInjectionRuleBuilder,
        region: Option<Region>,
        rules: Vec<Arc<FaultInjectionRule>>,
    ) -> Self {
        Self::with_routing(rule, region, rules, WriteMode::Single, &[]).await
    }

    async fn with_routing(
        rule: FaultInjectionRuleBuilder,
        region: Option<Region>,
        mut rules: Vec<Arc<FaultInjectionRule>>,
        writes: WriteMode,
        extra_regions: &[Region],
    ) -> Self {
        let mut condition = FaultInjectionConditionBuilder::new()
            .with_operation_type(FaultOperationType::QueryItem);
        if let Some(region) = region {
            condition = condition.with_region(region);
        }
        let rule = Arc::new(rule.with_condition(condition.build()).build());
        rule.disable();
        let fault = Arc::new(StaleQueryFault {
            rule: rule.clone(),
            container_gets: AtomicU32::new(0),
            requests: HostRecorder::default(),
            query_sessions: Default::default(),
        });
        let mut regions = vec![
            VirtualRegion::new("East US", Url::parse(GATEWAY_URL).unwrap()),
            VirtualRegion::new("West US", Url::parse(WEST_GATEWAY_URL).unwrap()),
        ];
        let mut preferred = vec![Region::EAST_US, Region::WEST_US];
        for region in extra_regions {
            regions.push(VirtualRegion::new(
                region.display_name(),
                Url::parse(&format!("https://{}.emulator.local", region.as_str())).unwrap(),
            ));
            preferred.push(region.clone());
        }
        let config = VirtualAccountConfig::new(regions)
            .unwrap()
            .with_write_mode(writes)
            .with_consistency(ConsistencyLevel::Session)
            .with_replication_config(ReplicationConfig::immediate());
        rules.push(rule);
        let (emulator, driver, container) =
            setup_with_config(rules, Some(fault.clone()), config, Some(preferred)).await;
        Self {
            emulator,
            driver,
            container,
            fault,
        }
    }

    fn query(&self) -> CosmosOperation {
        CosmosOperation::query_items(self.container.clone(), Some(FeedRange::full()))
            .with_body(br#"{"query":"SELECT * FROM c","parameters":[]}"#.to_vec())
    }

    async fn plan(
        &self,
        query: CosmosOperation,
        options: &OperationOptions,
        continuation: Option<&ContinuationToken>,
    ) -> OperationPlan {
        self.driver
            .plan_operation(query, options, continuation, &PlanOptions::default())
            .await
            .unwrap()
    }

    async fn assert_seeded_pages(
        &self,
        mut plan: OperationPlan,
        options: &OperationOptions,
        expected_id: &str,
    ) -> Vec<Arc<DiagnosticsContext>> {
        let mut diagnostics = Vec::new();
        let mut ids = Vec::new();
        while let Some(page) = self
            .driver
            .execute_plan(&mut plan, None, options.clone())
            .await
            .unwrap()
        {
            assert!(
                page.headers().partition_key_range_id.is_some(),
                "expected a physical query page"
            );
            diagnostics.push(page.diagnostics());
            for doc in page_document_values(page) {
                ids.push(doc["id"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(ids, [expected_id]);
        diagnostics
    }

    fn assert_session_failures(&self, page: &DiagnosticsContext, hedged: bool, retries: usize) {
        let requests = page.requests();
        let failures: Vec<_> = requests
            .iter()
            .filter(|r| r.status() == &status_codes::READ_SESSION_NOT_AVAILABLE)
            .map(|r| (r.execution_context(), r.region()))
            .collect();
        assert_eq!(failures.len(), self.fault.rule.hit_count() as usize);
        assert_eq!(failures.len(), 1 + usize::from(hedged) + retries);
        assert!(failures.contains(&(ExecutionContext::Initial, Some(&Region::EAST_US))));
        if hedged {
            assert!(failures.contains(&(ExecutionContext::Hedging, Some(&Region::WEST_US))));
        }
        assert_eq!(
            failures
                .iter()
                .filter(|(context, _)| *context == ExecutionContext::OperationRetry)
                .count(),
            retries
        );
    }

    async fn reject_after_recreation(
        &self,
        mut plan: OperationPlan,
        options: OperationOptions,
    ) -> CosmosError {
        recreate_and_seed(&self.emulator).await;
        self.fault.arm();
        let error = self
            .driver
            .execute_plan(&mut plan, None, options)
            .await
            .expect_err("a generation-bound plan must not return a replacement page");
        assert_eq!(self.fault.container_gets.load(Ordering::SeqCst), 0);
        assert_eq!(self.fault.requests.document_query_count(), 0);
        error
    }
}

fn one_failover_retry() -> OperationOptions {
    OperationOptionsBuilder::new()
        .with_max_failover_retry_count(1)
        .build()
}

fn query_fault(response: CustomResponseBuilder) -> FaultInjectionRuleBuilder {
    FaultInjectionRuleBuilder::new(
        "query-retry",
        FaultInjectionResultBuilder::new()
            .with_custom_response(response.build())
            .build(),
    )
}

#[tokio::test(start_paused = true)]
async fn hedged_query_returns_wire_throttle_after_both_local_budgets_are_exhausted() {
    const BODY: &[u8] = br#"{"code":"TooManyRequests","message":"slow down"}"#;
    for (local_retries, failovers) in [(0, 1), (1, 3)] {
        let rule = query_fault(
            CustomResponseBuilder::new(StatusCode::TooManyRequests)
                .with_header("x-ms-retry-after-ms", "25")
                .with_body(BODY),
        );
        let fixture = HedgedQuery::with_query_fault(rule, None, Vec::new()).await;
        let options = OperationOptionsBuilder::new()
            .with_max_failover_retry_count(failovers)
            .with_throttling_retry_options(
                ThrottlingRetryOptionsBuilder::new()
                    .with_max_retry_count(local_retries)
                    .build(),
            )
            .build();
        let mut plan = fixture.plan(fixture.query(), &options, None).await;
        fixture.fault.arm();
        let error = fixture
            .driver
            .execute_plan(&mut plan, None, options)
            .await
            .unwrap_err();

        assert_eq!(error.status().status_code(), StatusCode::TooManyRequests);
        assert!(error.is_from_wire());
        let response = error.response().unwrap();
        assert_eq!(response.headers().retry_after_ms, Some(25));
        assert_eq!(response.body().clone().single().unwrap().as_ref(), BODY);
        let diagnostics = error.diagnostics().unwrap();
        assert_eq!(diagnostics.status(), Some(&error.status()));
        assert!(diagnostics.hedging_started());
        assert!(matches!(
            diagnostics.hedge_diagnostics().unwrap().terminal_state(),
            HedgeTerminalState::BothTransient {
                deadline_elapsed: false,
                ..
            }
        ));
        assert_eq!(fixture.fault.rule.hit_count(), 2 * (1 + local_retries));
        for region in [Region::EAST_US, Region::WEST_US] {
            assert_eq!(
                diagnostics
                    .requests()
                    .iter()
                    .filter(|r| r.region() == Some(&region) && r.status().is_throttled())
                    .count(),
                (1 + local_retries) as usize
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn hedged_query_capacity_throttles_still_allow_failover() {
    let rule = query_fault(
        CustomResponseBuilder::new(StatusCode::TooManyRequests)
            .with_sub_status(substatus::SYSTEM_RESOURCE_UNAVAILABLE.value()),
    )
    .with_hit_limit(2);
    let fixture = HedgedQuery::with_query_fault(rule, None, Vec::new()).await;
    let options = OperationOptionsBuilder::new()
        .with_max_failover_retry_count(2)
        .with_throttling_retry_options(
            ThrottlingRetryOptionsBuilder::new()
                .with_max_retry_count(0)
                .build(),
        )
        .build();
    let mut plan = fixture.plan(fixture.query(), &options, None).await;
    fixture.fault.arm();
    let page = fixture
        .driver
        .execute_plan(&mut plan, None, options)
        .await
        .unwrap()
        .unwrap();
    let diagnostics = page.diagnostics();
    assert!(diagnostics.hedging_started());
    let attempts = diagnostics.requests();
    assert_eq!(attempts.len(), 3);
    for attempt in &attempts[..2] {
        assert!(attempt.status().is_throttled());
        assert_eq!(
            attempt.status().sub_status(),
            Some(substatus::SYSTEM_RESOURCE_UNAVAILABLE)
        );
    }
    assert_eq!(
        attempts[2].execution_context(),
        ExecutionContext::RegionFailover
    );
    assert!(attempts[2].status().is_success());
}

#[tokio::test(start_paused = true)]
async fn hedged_query_healthy_alternate_beats_ordinary_throttle_or_retry_with() {
    for status in [StatusCode::TooManyRequests, StatusCode::from(449u16)] {
        let rule = query_fault(CustomResponseBuilder::new(status));
        let fixture = HedgedQuery::with_query_fault(rule, Some(Region::EAST_US), Vec::new()).await;
        let options = OperationOptionsBuilder::new()
            .with_throttling_retry_options(
                ThrottlingRetryOptionsBuilder::new()
                    .with_max_retry_count(0)
                    .build(),
            )
            .build();
        let mut plan = fixture.plan(fixture.query(), &options, None).await;
        fixture.fault.arm();
        let page = fixture
            .driver
            .execute_plan(&mut plan, None, options)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(page.serving_region(), Some(Region::WEST_US));
        assert_eq!(page.diagnostics().request_count(), 2);
        assert_eq!(fixture.fault.rule.hit_count(), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn hedged_query_retry_with_backs_off_and_retries_only_in_the_primary() {
    for faults in [2, 3] {
        let rule = query_fault(CustomResponseBuilder::new(StatusCode::from(449u16)))
            .with_hit_limit(faults);
        let fixture = HedgedQuery::with_query_fault(rule, None, Vec::new()).await;
        let options = one_failover_retry();
        let mut plan = fixture.plan(fixture.query(), &options, None).await;
        fixture.fault.arm();
        let started = tokio::time::Instant::now();
        let page = fixture
            .driver
            .execute_plan(&mut plan, None, options)
            .await
            .unwrap()
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(if faults == 2 { 10 } else { 30 }));
        let diagnostics = page.diagnostics();
        assert!(diagnostics.hedging_started());
        let attempts = diagnostics.requests();
        assert_eq!(attempts.len(), faults as usize + 1);
        assert!(attempts[..faults as usize]
            .iter()
            .all(|r| r.status().is_retry_with()));
        assert!(attempts.last().unwrap().status().is_success());
        assert_eq!(attempts[0].region(), Some(&Region::EAST_US));
        assert_eq!(attempts[1].region(), Some(&Region::WEST_US));
        assert_eq!(attempts[1].execution_context(), ExecutionContext::Hedging);
        for retry in &attempts[2..] {
            assert_eq!(retry.region(), Some(&Region::EAST_US));
            assert_eq!(retry.execution_context(), ExecutionContext::OperationRetry);
        }
    }
}

#[tokio::test]
async fn hedged_query_retry_with_stops_at_the_page_deadline() {
    let rule = query_fault(CustomResponseBuilder::new(StatusCode::from(449u16)));
    let fixture = HedgedQuery::with_query_fault(rule, None, Vec::new()).await;
    let mut options = one_failover_retry();
    let mut plan = fixture.plan(fixture.query(), &options, None).await;
    fixture.fault.arm();
    options.end_to_end_latency_policy = Some(Duration::from_secs(1).into());
    let error = timeout(
        Duration::from_secs(3),
        fixture.driver.execute_plan(&mut plan, None, options),
    )
    .await
    .expect("the page deadline must stop retry-with backoff")
    .unwrap_err();
    assert_eq!(error.status().status_code(), StatusCode::RequestTimeout);
    assert_eq!(
        error.status().sub_status(),
        Some(substatus::CLIENT_OPERATION_TIMEOUT)
    );
    assert!(error.diagnostics().unwrap().hedging_started());
    assert!(fixture.fault.rule.hit_count() > 2);
}

#[tokio::test(start_paused = true)]
async fn hedged_query_preserves_retry_with_when_its_wait_budget_runs_out() {
    let rule = query_fault(CustomResponseBuilder::new(StatusCode::from(449u16)));
    let fixture = HedgedQuery::with_query_fault(rule, None, Vec::new()).await;
    let options = one_failover_retry();
    let mut plan = fixture.plan(fixture.query(), &options, None).await;
    fixture.fault.arm();
    let started = tokio::time::Instant::now();
    let error = timeout(
        Duration::from_secs(31),
        fixture.driver.execute_plan(&mut plan, None, options),
    )
    .await
    .expect("the retry-with budget must stop the wait")
    .unwrap_err();
    assert!(error.status().is_retry_with());
    assert!(error.is_from_wire());
    assert!(started.elapsed() >= Duration::from_secs(29));
    let diagnostics = error.diagnostics().unwrap();
    assert_eq!(
        diagnostics.request_count(),
        fixture.fault.rule.hit_count() as usize
    );
    assert_eq!(
        diagnostics
            .requests()
            .iter()
            .filter(|r| r.region() == Some(&Region::WEST_US))
            .count(),
        1
    );
}

async fn assert_hedged_query_recovers(
    status: StatusCode,
    sub_status: SubStatusCode,
    options: OperationOptions,
    stale_regions: &[Region],
) {
    let fixture = HedgedQuery::new(status, sub_status, None).await;
    let plan = fixture.plan(fixture.query(), &options, None).await;
    recreate_and_seed(&fixture.emulator).await;
    fixture.fault.arm();

    let pages = fixture.assert_seeded_pages(plan, &options, ITEM_ID).await;
    assert_eq!(fixture.fault.container_gets.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.fault.rule.hit_count() as usize, stale_regions.len());
    let first = &pages[0];
    assert!(first.hedge_diagnostics().is_some());
    assert_eq!(first.hedging_started(), stale_regions.len() > 1);
    let attempts = first.requests();
    let faulted_regions: Vec<_> = attempts
        .iter()
        .filter(|attempt| {
            attempt.status().status_code() == status
                && attempt.status().sub_status() == Some(sub_status)
        })
        .map(|attempt| attempt.region().expect("regional query attempt"))
        .collect();
    assert_eq!(faulted_regions.len(), stale_regions.len());
    for region in stale_regions {
        assert!(
            faulted_regions.contains(&region),
            "missing stale leg in {region}"
        );
    }
}

#[tokio::test]
async fn fast_hedged_query_rid_mismatch_rebuilds_the_first_page_once() {
    assert_hedged_query_recovers(
        StatusCode::BadRequest,
        substatus::COLLECTION_RID_MISMATCH,
        OperationOptions::default(),
        &[Region::EAST_US],
    )
    .await;
}

#[tokio::test]
async fn two_stale_name_hedge_legs_rebuild_the_first_page_once() {
    assert_hedged_query_recovers(
        StatusCode::Gone,
        substatus::NAME_CACHE_STALE,
        one_failover_retry(),
        &[Region::EAST_US, Region::WEST_US],
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn direct_refresh_waiter_times_out_without_cancelling_the_owner() {
    let metadata = delayed_container_get(Duration::from_secs(4));
    let (_, driver, container) = setup(metadata.clone()).await;
    metadata.enable();

    let owner = driver.refresh_container_if_recreated(&container, OperationOptions::default());
    tokio::pin!(owner);
    assert!(timeout(Duration::from_millis(500), &mut owner)
        .await
        .is_err());
    assert_eq!(metadata.hit_count(), 1);

    let options = OperationOptionsBuilder::new()
        .with_end_to_end_latency_policy(Duration::from_secs(1).into())
        .build();
    let waiter = driver.refresh_container_if_recreated(&container, options);
    let error = timeout(Duration::from_millis(1100), waiter)
        .await
        .expect("the waiter must use its own timeout")
        .unwrap_err();
    assert_eq!(error.status().status_code(), StatusCode::RequestTimeout);
    assert_eq!(
        error.status().sub_status(),
        Some(substatus::CLIENT_OPERATION_TIMEOUT)
    );
    assert!(futures::poll!(&mut owner).is_pending());
    assert!(owner.await.unwrap().is_none());
    assert_eq!(metadata.hit_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn first_hedged_page_times_out_waiting_for_another_callers_refresh() {
    for budget in [1, 2] {
        let metadata = delayed_container_get(Duration::from_secs(4));
        let fixture = HedgedQuery::with_rules(
            StatusCode::Gone,
            substatus::NAME_CACHE_STALE,
            None,
            vec![metadata.clone()],
        )
        .await;
        let options = OperationOptionsBuilder::new()
            .with_max_failover_retry_count(budget)
            .build();
        let diagnostics = assert_shared_refresh_timeout(&fixture, &metadata, options, 2).await;
        assert_eq!(fixture.fault.rule.hit_count(), 2);
        assert!(diagnostics
            .requests()
            .iter()
            .all(|r| r.status() == &status_codes::NAME_CACHE_STALE));
    }
}

#[tokio::test(start_paused = true)]
async fn sequential_retry_after_hedge_respects_waiters_refresh_deadline() {
    // Only the sequential request sees the stale name; the first two must enter failover.
    let outage = Arc::new(
        query_fault(CustomResponseBuilder::new(StatusCode::ServiceUnavailable))
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(FaultOperationType::QueryItem)
                    .build(),
            )
            .with_hit_limit(2)
            .build(),
    );
    let metadata = delayed_container_get(Duration::from_secs(4));
    let fixture = HedgedQuery::with_rules(
        StatusCode::Gone,
        substatus::NAME_CACHE_STALE,
        None,
        vec![metadata.clone(), outage.clone()],
    )
    .await;
    let options = OperationOptionsBuilder::new()
        .with_max_failover_retry_count(2)
        .build();
    let diagnostics = assert_shared_refresh_timeout(&fixture, &metadata, options, 3).await;
    assert_eq!(outage.hit_count(), 2);
    assert_eq!(fixture.fault.rule.hit_count(), 1);
    let attempts = diagnostics.requests();
    assert_eq!(
        attempts[2].execution_context(),
        ExecutionContext::RegionFailover
    );
    assert_eq!(attempts[2].status(), &status_codes::NAME_CACHE_STALE);
}

async fn assert_shared_refresh_timeout(
    fixture: &HedgedQuery,
    metadata: &FaultInjectionRule,
    mut options: OperationOptions,
    expected_attempts: usize,
) -> Arc<DiagnosticsContext> {
    let mut plan = fixture.plan(fixture.query(), &options, None).await;
    fixture.fault.arm();
    metadata.enable();

    // Both callers observed the same RID. Only the owner's metadata GET is delayed.
    let owner_options = OperationOptionsBuilder::new()
        .with_availability_strategy(AvailabilityStrategy::Disabled)
        .with_end_to_end_latency_policy(Duration::from_secs(10).into())
        .build();
    let owner = fixture
        .driver
        .refresh_container_if_recreated(&fixture.container, owner_options);
    tokio::pin!(owner);
    while metadata.hit_count() == 0 {
        tokio::select! {
            result = &mut owner => panic!("refresh finished before the delayed GET: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(1)) => {}
        }
    }

    options.end_to_end_latency_policy = Some(Duration::from_secs(1).into());
    let waiter = fixture.driver.execute_plan(&mut plan, None, options);
    tokio::pin!(waiter);
    let half_budget = Duration::from_millis(500);
    let page_started = std::time::Instant::now();
    assert!(timeout(half_budget, &mut waiter).await.is_err());

    // Both query legs finished. Let a measurable part of just the shared wait elapse
    // on the diagnostics clock; keep the deadline and the owner's longer GET virtual.
    tokio::time::resume();
    let waiting = std::time::Instant::now();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let observed_wait = waiting.elapsed();
    tokio::time::pause();

    let error = timeout(Duration::from_millis(600), waiter)
        .await
        .expect("the query must finish without waiting for the owner's GET")
        .unwrap_err();
    let page_elapsed = page_started.elapsed();
    assert!(futures::poll!(&mut owner).is_pending());
    assert_eq!(error.status().status_code(), StatusCode::RequestTimeout);
    assert_eq!(
        error.status().sub_status(),
        Some(substatus::CLIENT_OPERATION_TIMEOUT)
    );
    let diagnostics = error.diagnostics().expect("timed-out page diagnostics");
    assert_eq!(diagnostics.status(), Some(&error.status()));
    let reported = diagnostics.duration();
    assert!(
        (observed_wait..=page_elapsed).contains(&reported),
        "reported {reported:?}, spent at least {observed_wait:?} waiting in a {page_elapsed:?} page"
    );
    let thresholds =
        DiagnosticsThresholds::default().with_non_point_operation_latency(observed_wait / 2);
    assert_eq!(
        diagnostics.threshold_breach_for(&thresholds, None),
        Some(ThresholdBreach::NonPointLatency)
    );
    assert!(diagnostics.hedging_started());
    let attempts = diagnostics.requests();
    assert_eq!(attempts.len(), expected_attempts);
    assert_eq!(diagnostics.request_count(), expected_attempts);
    assert_eq!(diagnostics.total_request_charge().value(), 0.0);
    assert_eq!(attempts[0].region(), Some(&Region::EAST_US));
    assert_eq!(attempts[1].region(), Some(&Region::WEST_US));

    assert!(owner.await.unwrap().is_none(), "the RID is unchanged");
    assert_eq!(metadata.hit_count(), 1);
    assert_eq!(fixture.fault.container_gets.load(Ordering::SeqCst), 1);
    diagnostics
}

#[tokio::test]
async fn first_query_page_exhausts_session_retries_before_refreshing_by_name() {
    // The single-write default allows two sequential retries. The alternate is
    // an extra request in the initial race, not a second session retry.
    for (hedged, budget, retries) in [(false, None, 2), (true, None, 2), (true, Some(0), 0)] {
        let fixture = HedgedQuery::new(
            StatusCode::NotFound,
            substatus::READ_SESSION_NOT_AVAILABLE,
            None,
        )
        .await;
        let mut options = one_failover_retry();
        options.max_session_retry_count = budget;
        if !hedged {
            options.availability_strategy = Some(AvailabilityStrategy::Disabled);
        }
        let plan = fixture.plan(fixture.query(), &options, None).await;
        recreate_and_seed(&fixture.emulator).await;
        fixture.fault.arm();

        // Only a named container GET disarms this fault, so every failed
        // attempt on the first page necessarily preceded the refresh.
        let pages = fixture.assert_seeded_pages(plan, &options, ITEM_ID).await;
        fixture.assert_session_failures(&pages[0], hedged, retries);
        assert_eq!(fixture.fault.container_gets.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn hedged_query_session_retry_can_return_the_original_row_without_refresh() {
    const ORIGINAL_ID: &str = "original-item";
    // Both legs and the first sequential retry see lag; the next retry succeeds.
    let rule = FaultInjectionRuleBuilder::new(
        "temporary-session-lag",
        stale_response(StatusCode::NotFound, substatus::READ_SESSION_NOT_AVAILABLE),
    )
    .with_hit_limit(3);
    let fixture = HedgedQuery::with_query_fault(rule, None, Vec::new()).await;
    seed_at(&fixture.emulator, GATEWAY_URL, ORIGINAL_ID).await;
    let options = one_failover_retry();
    let plan = fixture.plan(fixture.query(), &options, None).await;
    fixture.fault.arm();

    let pages = fixture
        .assert_seeded_pages(plan, &options, ORIGINAL_ID)
        .await;
    let first = &pages[0];
    fixture.assert_session_failures(first, true, 1);
    assert!(first.requests().iter().any(|r| {
        r.execution_context() == ExecutionContext::OperationRetry && r.status().is_success()
    }));
    assert_eq!(fixture.fault.container_gets.load(Ordering::SeqCst), 0);
}

async fn assert_healthy_query_partner_wins(status: StatusCode, sub_status: SubStatusCode) {
    const HEALTHY_ID: &str = "original-item";
    let fixture = HedgedQuery::new(status, sub_status, Some(Region::EAST_US)).await;
    seed_at(&fixture.emulator, GATEWAY_URL, HEALTHY_ID).await;
    let options = OperationOptions::default();
    // Gateway-only planning makes an otherwise invisible rebuild observable.
    let planning = PlanOptions::default().with_query_plan_mode(QueryPlanMode::GatewayOnly);
    let plan = fixture
        .driver
        .plan_operation(fixture.query(), &options, None, &planning)
        .await
        .unwrap();
    assert_eq!(fixture.fault.requests.query_plan_count(), 1);
    fixture.fault.arm();

    let pages = fixture
        .assert_seeded_pages(plan, &options, HEALTHY_ID)
        .await;
    assert_eq!(fixture.fault.container_gets.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.fault.requests.query_plan_count(), 0);
    assert_eq!(fixture.fault.rule.hit_count() as usize, pages.len());
    for page in pages {
        assert_eq!(page.request_count(), 2);
        assert!(page.requests().iter().any(|r| {
            r.region() == Some(&Region::EAST_US)
                && r.status().status_code() == status
                && r.status().sub_status() == Some(sub_status)
        }));
        let hedge = page
            .hedge_diagnostics()
            .expect("query page should race two regions");
        assert_eq!(hedge.terminal_state(), HedgeTerminalState::AlternateWon);
        assert_eq!(hedge.response_region(), Some(&Region::WEST_US));
    }
}

#[tokio::test]
async fn stale_name_on_primary_yields_to_healthy_query_partner_without_refresh() {
    assert_healthy_query_partner_wins(StatusCode::Gone, substatus::NAME_CACHE_STALE).await;
}

#[tokio::test]
async fn lagging_primary_yields_to_healthy_query_partner_without_refresh() {
    assert_healthy_query_partner_wins(StatusCode::NotFound, substatus::READ_SESSION_NOT_AVAILABLE)
        .await;
}

#[tokio::test]
async fn fresh_hedged_query_with_explicit_session_token_cannot_replan() {
    let fixture = HedgedQuery::new(
        StatusCode::BadRequest,
        substatus::COLLECTION_RID_MISMATCH,
        None,
    )
    .await;
    let options = OperationOptions::default();
    let plan = generation_bound_plan(&fixture, &options, PlanGuard::ExplicitSessionToken).await;
    let error = fixture.reject_after_recreation(plan, options).await;
    assert_eq!(error.status().status_code(), StatusCode::BadRequest);
    assert_eq!(
        error.status().sub_status(),
        Some(substatus::COLLECTION_RID_MISMATCH)
    );
    assert!(error.diagnostics().unwrap().hedge_diagnostics().is_some());
    assert_eq!(fixture.fault.rule.hit_count(), 1);
}

enum PlanGuard {
    ExplicitSessionToken,
    Progressed,
    Resumed,
}

async fn generation_bound_plan(
    fixture: &HedgedQuery,
    options: &OperationOptions,
    guard: PlanGuard,
) -> OperationPlan {
    if matches!(guard, PlanGuard::ExplicitSessionToken) {
        // Progress for the first query range avoids a topology refresh before the injected fault.
        let token =
            seed_in_partition(&fixture.emulator, GATEWAY_URL, "old-session", "seed-0").await;
        assert!(
            token.as_str().starts_with("0:"),
            "expected a range-0 session token, got {token:?}"
        );
        return fixture
            .plan(fixture.query().with_session_token(token), options, None)
            .await;
    }
    for id in ["old-a", "old-b"] {
        seed_at(&fixture.emulator, GATEWAY_URL, id).await;
    }
    let query = fixture
        .query()
        .with_max_item_count(MaxItemCountHint::Limit(NonZeroU32::MIN));
    let mut plan = fixture.plan(query.clone(), options, None).await;
    // Both rows share a partition. Stop on its first row, not on an empty range page.
    loop {
        let page = fixture
            .driver
            .execute_plan(&mut plan, None, options.clone())
            .await
            .unwrap()
            .expect("old rows remain");
        let more_in_range = page.headers().continuation.is_some();
        let docs = page_document_values(page);
        if !docs.is_empty() {
            assert_eq!(docs.len(), 1);
            assert!(matches!(docs[0]["id"].as_str(), Some("old-a" | "old-b")));
            assert!(more_in_range, "expected a live continuation for this range");
            break;
        }
    }
    if matches!(guard, PlanGuard::Resumed) {
        let token = plan.to_continuation_token().unwrap();
        plan = fixture.plan(query, options, Some(&token)).await;
    }
    plan
}

async fn assert_paged_query_stays_pinned(guard: PlanGuard) {
    let fixture = HedgedQuery::new(StatusCode::Gone, substatus::NAME_CACHE_STALE, None).await;
    let options = one_failover_retry();
    let plan = generation_bound_plan(&fixture, &options, guard).await;
    let error = fixture.reject_after_recreation(plan, options).await;
    assert_eq!(error.status(), status_codes::NAME_CACHE_STALE);
    assert!(error.diagnostics().unwrap().hedging_started());
    assert_eq!(fixture.fault.rule.hit_count(), 2);
}

#[tokio::test]
async fn resumed_hedged_query_cannot_replan_on_its_first_execution() {
    assert_paged_query_stays_pinned(PlanGuard::Resumed).await;
}

#[tokio::test]
async fn hedged_query_cannot_replan_after_returning_a_page() {
    assert_paged_query_stays_pinned(PlanGuard::Progressed).await;
}

#[tokio::test]
async fn exhausted_session_errors_cannot_restart_a_generation_bound_hedged_query() {
    for guard in [
        PlanGuard::ExplicitSessionToken,
        PlanGuard::Progressed,
        PlanGuard::Resumed,
    ] {
        let fixture = HedgedQuery::new(
            StatusCode::NotFound,
            substatus::READ_SESSION_NOT_AVAILABLE,
            None,
        )
        .await;
        let mut options = one_failover_retry();
        options.max_session_retry_count = Some(0);
        let plan = generation_bound_plan(&fixture, &options, guard).await;
        let error = fixture.reject_after_recreation(plan, options).await;

        assert_eq!(
            error.status(),
            status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE
        );
        let source = error
            .source()
            .unwrap()
            .downcast_ref::<CosmosError>()
            .unwrap();
        assert_eq!(source.status(), status_codes::READ_SESSION_NOT_AVAILABLE);
        assert!(source.is_from_wire());
        fixture.assert_session_failures(&error.diagnostics().unwrap(), true, 0);
    }
}
