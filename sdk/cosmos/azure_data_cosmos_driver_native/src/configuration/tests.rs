// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{
    cosmos_driver_options_build_v3, cosmos_runtime_build_v2, record, runtime_builder,
    CosmosDriverOptionsConfigV3, CosmosDuration, CosmosOptionalU64, CosmosRuntimeOptionsV2,
    INVALID,
};
use crate::{
    account_ref::{cosmos_account_ref_free, cosmos_account_ref_with_master_key, AccountRefHandle},
    driver_options::{cosmos_driver_options_free, DriverOptionsHandle},
    error::{
        cosmos_error_free, CosmosError, CosmosErrorCode, CosmosStatusCode, COSMOS_STATUS_SUCCESS,
    },
    fault_injection::{
        cosmos_fault_injection_condition_default, cosmos_fault_injection_result_default,
        cosmos_fault_injection_rule_default,
    },
    op_request::cosmos_operation_options_default,
    runtime::{cosmos_runtime_free, RuntimeContext},
    string::view,
};
use async_trait::async_trait;
use azure_core::http::headers::{Headers, USER_AGENT};
use azure_data_cosmos_driver::{
    models::{CosmosOperation, ItemReference, PartitionKey},
    options::{
        AvailabilityStrategy, DiagnosticsVerbosity, OperationOptions, PartitionTopologyCacheMode,
    },
    test::{
        ConnectionPoolOptions, HttpClientConfig, HttpClientFactory, HttpRequest, HttpResponse,
        TransportClient, TransportError,
    },
};
use std::{
    ptr::{self, NonNull},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

fn runtime_options() -> CosmosRuntimeOptionsV2 {
    // SAFETY: all fields have valid zero representations.
    let mut options: CosmosRuntimeOptionsV2 = unsafe { std::mem::zeroed() };
    options.struct_size_bytes = std::mem::size_of::<CosmosRuntimeOptionsV2>() as u32;
    options.abi_version = 1;
    options
}

fn client_options() -> CosmosDriverOptionsConfigV3 {
    // SAFETY: all fields have valid zero representations.
    let mut options: CosmosDriverOptionsConfigV3 = unsafe { std::mem::zeroed() };
    options.struct_size_bytes = std::mem::size_of::<CosmosDriverOptionsConfigV3>() as u32;
    options.abi_version = 1;
    options
}

fn duration(seconds: u64, nanoseconds: u32) -> CosmosDuration {
    CosmosDuration {
        is_set: 1,
        seconds,
        nanoseconds,
    }
}

fn integer(value: u64) -> CosmosOptionalU64 {
    CosmosOptionalU64 { is_set: 1, value }
}

#[test]
fn runtime_build_inside_tokio_returns_error() {
    const CHILD: &str = "COSMOS_NATIVE_NESTED_RUNTIME_TEST";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "configuration::tests::runtime_build_inside_tokio_returns_error",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let options: CosmosRuntimeOptionsV2 = runtime_options();
        for build in 0..2 {
            let mut out = ptr::null_mut();
            let mut error = ptr::null_mut();
            let status = if build == 0 {
                crate::runtime_builder::cosmos_runtime_build(ptr::null(), &mut out, &mut error)
            } else {
                cosmos_runtime_build_v2(&options, &mut out, &mut error)
            };
            assert_eq!(
                status,
                CosmosErrorCode::CosmosErrorCodeRuntimeBuildFailed.as_status_code()
            );
            assert!(out.is_null());
            assert!(!error.is_null());
            // SAFETY: the error is a live owned output from the failed build.
            assert_eq!(unsafe { (*error).status }, status);
            cosmos_error_free(error);
        }
    });
}

#[test]
fn runtime_record_validates_version_size_and_extensions() {
    #[repr(C)]
    struct Extended {
        options: CosmosRuntimeOptionsV2,
        extension: u64,
    }

    let mut extended = Extended {
        options: runtime_options(),
        extension: 0,
    };
    extended.options.struct_size_bytes = std::mem::size_of::<Extended>() as u32;
    // SAFETY: all pointers reference live, aligned, initialized records.
    unsafe {
        assert!(record(&extended.options).is_ok());
        extended.extension = 1;
        assert!(record(&extended.options).is_err());
        extended.extension = 0;
        extended.options.abi_version = 2;
        assert!(record(&extended.options).is_err());
        extended.options.abi_version = 1;
        extended.options.struct_size_bytes =
            std::mem::size_of::<CosmosRuntimeOptionsV2>() as u32 - 1;
        assert!(record(&extended.options).is_err());
        assert!(record::<CosmosRuntimeOptionsV2>(ptr::null()).is_err());
    }
}

#[test]
fn exact_durations_reject_invalid_payload_and_clock_overflow() {
    for (input, expected) in [
        (CosmosDuration::default(), Ok(None)),
        (duration(0, 0), Ok(Some(Duration::ZERO))),
        (duration(1, 1), Ok(Some(Duration::new(1, 1)))),
        (duration(0, 1_000_000_000), Err(INVALID.as_status_code())),
        (duration(u64::MAX, 0), Err(INVALID.as_status_code())),
        (
            CosmosDuration {
                is_set: 0,
                seconds: 1,
                nanoseconds: 0,
            },
            Err(INVALID.as_status_code()),
        ),
        (
            CosmosDuration {
                is_set: 2,
                seconds: 0,
                nanoseconds: 0,
            },
            Err(INVALID.as_status_code()),
        ),
    ] {
        assert_eq!(input.decode(), expected);
    }
}

#[test]
fn runtime_construction_reaches_pool_diagnostics_and_exact_defaults() {
    let mut operation = cosmos_operation_options_default();
    operation.max_failover_retry_count = 7;
    let mut options: CosmosRuntimeOptionsV2 = runtime_options();
    options.workload_id = 7;
    options.correlation_id = view(b"native-flat");
    options.user_agent_suffix = view(b"native-flat");
    options.wrapping_sdk_identifier = view(b"native-flat-wrapper");
    options.cpu_refresh_interval_ms = 5_000;
    options.operation_options = &operation;
    options.max_connect_timeout = duration(4, 17);
    options.max_http2_streams_per_client = integer(17);
    options.proxy_allowed = 1;
    options.gateway_v2_disabled = 2;
    options.local_address = view(b"127.0.0.2");
    options.diagnostics_verbosity = 2;
    options.max_request_diagnostics = integer(16);
    options.max_summary_size_bytes = integer(4096);
    options.endpoint_unavailability_ttl = duration(0, 17);
    options.max_throttle_retry_wait_time = duration(0, 23);
    options.hedge_threshold = duration(0, 31);
    let mut runtime = ptr::null_mut();
    assert_eq!(
        cosmos_runtime_build_v2(&options, &mut runtime, ptr::null_mut()),
        COSMOS_STATUS_SUCCESS
    );
    let runtime_owned = RuntimeContext::inner_arc(runtime).unwrap();
    cosmos_runtime_free(runtime);
    let runtime = &runtime_owned.driver;
    assert!(runtime.workload_id().is_some());
    assert!(runtime.correlation_id().is_some());
    assert!(runtime
        .user_agent()
        .as_str()
        .contains("native-flat-wrapper"));
    assert!(runtime.user_agent().as_str().ends_with(" native-flat"));
    assert_eq!(
        runtime.connection_pool().max_connect_timeout(),
        Duration::new(4, 17)
    );
    assert_eq!(runtime.connection_pool().max_http2_streams_per_client(), 17);
    assert!(!runtime.connection_pool().proxy_allowed());
    assert_eq!(
        runtime
            .connection_pool()
            .local_address()
            .unwrap()
            .to_string(),
        "127.0.0.2"
    );
    assert_eq!(
        runtime.diagnostics_options().default_verbosity(),
        DiagnosticsVerbosity::Detailed
    );
    assert_eq!(runtime.diagnostics_options().max_request_diagnostics(), 16);
    let defaults = runtime.default_operation_options();
    assert_eq!(defaults.max_failover_retry_count, Some(7));
    assert_eq!(
        defaults.endpoint_unavailability_ttl,
        Some(Duration::from_nanos(17))
    );
    assert_eq!(
        defaults
            .throttling_retry_options
            .as_ref()
            .unwrap()
            .max_retry_wait_time,
        Some(Duration::from_nanos(23))
    );
    assert!(
        matches!(defaults.availability_strategy, Some(AvailabilityStrategy::Hedging(strategy)) if strategy.threshold().get() == Duration::from_nanos(31))
    );
}

#[test]
fn runtime_rejects_invalid_enums_and_native_bounds() {
    let mut options: CosmosRuntimeOptionsV2 = runtime_options();
    for field in [0, 1, 2, 3] {
        match field {
            0 => options.proxy_allowed = 3,
            1 => {
                options.proxy_allowed = 0;
                options.tls_backend = 99;
            }
            2 => {
                options.tls_backend = 0;
                options.max_http2_streams_per_client = integer(u64::MAX);
            }
            _ => {
                options.max_http2_streams_per_client = CosmosOptionalU64::default();
                options.max_connect_timeout = duration(0, 1);
            }
        }
        let mut runtime = ptr::null_mut();
        assert_ne!(
            cosmos_runtime_build_v2(&options, &mut runtime, ptr::null_mut()),
            COSMOS_STATUS_SUCCESS
        );
        assert!(runtime.is_null());
    }
}

#[test]
fn client_configuration_copies_backups_preserves_identity_and_uses_native_topology() {
    let mut account = ptr::null_mut();
    assert_eq!(
        cosmos_account_ref_with_master_key(
            view(b"https://eastus.emulator.local"),
            view(b"ZW11bGF0b3Ita2V5"),
            &mut account,
            ptr::null_mut()
        ),
        COSMOS_STATUS_SUCCESS
    );
    let mut config: CosmosDriverOptionsConfigV3 = client_options();
    config.topology_cache_mode = 2;
    config.read_failure_threshold = integer(2);
    config.circuit_breaker_enabled = 1;
    let mut overrides = Vec::new();
    for suffix in [Some("client-a"), Some("client-b"), None, Some("")] {
        let endpoint_text = [
            "https://backup-one.invalid".to_string(),
            "https://backup-two.invalid".to_string(),
        ];
        let endpoints = endpoint_text.each_ref().map(|text| view(text.as_bytes()));
        config.backup_endpoints = endpoints.as_ptr();
        config.backup_endpoints_len = endpoints.len();
        config.user_agent_suffix =
            suffix.map_or(Default::default(), |suffix| view(suffix.as_bytes()));
        let mut options = ptr::null_mut();
        assert_eq!(
            cosmos_driver_options_build_v3(account, &config, &mut options, ptr::null_mut()),
            COSMOS_STATUS_SUCCESS
        );
        overrides.push(DriverOptionsHandle::inner_arc(options).unwrap());
        cosmos_driver_options_free(options);
    }
    cosmos_account_ref_free(account);
    assert_client_identity(overrides);
}

#[test]
fn client_exact_overrides_preserve_legacy_defaults_and_allow_explicit_backup_clearing() {
    let account = Box::into_raw(Box::new(crate::account_ref::AccountRefHandle {
        inner: azure_data_cosmos_driver::models::AccountReference::with_account_key(
            "https://primary.invalid".parse().unwrap(),
            "ZW11bGF0b3Ita2V5",
        )
        .with_backup_endpoints(vec!["https://backup.invalid".parse().unwrap()]),
    }));
    let mut operation = cosmos_operation_options_default();
    operation.max_failover_retry_count = 7;
    operation.max_throttle_retry_count = 19;
    let mut input: CosmosDriverOptionsConfigV3 = client_options();
    input.operation_options = &operation;
    input.hedge_threshold = duration(0, 1);
    let empty = [view(b"unused")];
    for clear in [false, true] {
        input.backup_endpoints = if clear { empty.as_ptr() } else { ptr::null() };
        let mut handle = ptr::null_mut();
        assert_eq!(
            cosmos_driver_options_build_v3(account, &input, &mut handle, ptr::null_mut()),
            COSMOS_STATUS_SUCCESS
        );
        let copied = DriverOptionsHandle::inner_arc(handle).unwrap();
        cosmos_driver_options_free(handle);
        assert_eq!(
            copied.inner.account().backup_endpoints().len(),
            usize::from(!clear)
        );
        assert_eq!(
            copied.inner.operation_options().max_failover_retry_count,
            Some(7)
        );
        assert_eq!(
            copied
                .inner
                .operation_options()
                .throttling_retry_options
                .as_ref()
                .unwrap()
                .max_retry_count,
            Some(19)
        );
        assert!(
            matches!(copied.inner.operation_options().availability_strategy,
            Some(AvailabilityStrategy::Hedging(strategy)) if strategy.threshold().get() == Duration::from_nanos(1))
        );
    }
    cosmos_account_ref_free(account);
}

#[test]
fn flat_client_copies_regions_rules_and_operation_defaults() {
    let account = Box::into_raw(Box::new(crate::account_ref::AccountRefHandle {
        inner: azure_data_cosmos_driver::models::AccountReference::with_account_key(
            "https://primary.invalid".parse().unwrap(),
            "ZW11bGF0b3Ita2V5",
        ),
    }));
    let copied = {
        let region = String::from("East US");
        let regions = [view(region.as_bytes())];
        let id = String::from("flat-client-rule");
        let condition = cosmos_fault_injection_condition_default();
        let mut result = cosmos_fault_injection_result_default();
        result.custom_status_code = 429;
        let mut rule = cosmos_fault_injection_rule_default();
        rule.id = view(id.as_bytes());
        rule.condition = &condition;
        rule.result = &result;
        let mut operation = cosmos_operation_options_default();
        operation.max_failover_retry_count = 7;
        let mut input: CosmosDriverOptionsConfigV3 = client_options();
        input.preferred_regions = regions.as_ptr();
        input.preferred_regions_len = regions.len();
        input.operation_options = &operation;
        input.fault_injection_rules = &rule;
        input.fault_injection_rules_len = 1;
        input.fault_injection_rule_stride =
            std::mem::size_of::<crate::fault_injection::CosmosFaultInjectionRule>();
        input.resource_name_validation_enabled = 1;
        let mut handle = ptr::null_mut();
        assert_eq!(
            cosmos_driver_options_build_v3(account, &input, &mut handle, ptr::null_mut()),
            COSMOS_STATUS_SUCCESS
        );
        let copied = DriverOptionsHandle::inner_arc(handle).unwrap();
        cosmos_driver_options_free(handle);
        copied
    };
    cosmos_account_ref_free(account);
    assert_eq!(copied.inner.preferred_regions()[0].as_str(), "eastus");
    assert_eq!(
        copied.inner.fault_injection_rules().unwrap()[0].id(),
        "flat-client-rule"
    );
    assert_eq!(
        copied.inner.operation_options().max_failover_retry_count,
        Some(7)
    );
    assert!(!copied.inner.resource_name_validation_enabled());
}

#[test]
fn unset_client_topology_preserves_native_environment_fallback() {
    const CHILD: &str = "COSMOS_NATIVE_TEST_INVALID_TOPOLOGY_ENV";
    if std::env::var_os(CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "configuration::tests::unset_client_topology_preserves_native_environment_fallback",
            ])
            .env(CHILD, "1")
            .env("AZURE_COSMOS_PPCB_READ_FAILURE_THRESHOLD", "0")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    let account = Box::into_raw(Box::new(crate::account_ref::AccountRefHandle {
        inner: azure_data_cosmos_driver::models::AccountReference::with_account_key(
            "https://primary.invalid".parse().unwrap(),
            "ZW11bGF0b3Ita2V5",
        ),
    }));
    let mut input: CosmosDriverOptionsConfigV3 = client_options();
    let mut handle = ptr::null_mut();
    assert_eq!(
        cosmos_driver_options_build_v3(account, &input, &mut handle, ptr::null_mut()),
        COSMOS_STATUS_SUCCESS
    );
    cosmos_driver_options_free(handle);
    input.topology_cache_mode = 2;
    assert_ne!(
        cosmos_driver_options_build_v3(account, &input, &mut handle, ptr::null_mut()),
        COSMOS_STATUS_SUCCESS
    );
    assert!(handle.is_null());
    cosmos_account_ref_free(account);
}

#[derive(Debug, Default)]
struct ConsumerTransport {
    bootstrap_hosts: Mutex<Vec<String>>,
    bootstrap_agents: Mutex<Vec<String>>,
    pool_builds: AtomicUsize,
    routing_reads: AtomicUsize,
    item_reads: AtomicUsize,
}

#[derive(Debug)]
struct ConsumerFactory(Arc<ConsumerTransport>);

impl HttpClientFactory for ConsumerFactory {
    fn build(
        &self,
        pool: &ConnectionPoolOptions,
        _: HttpClientConfig,
    ) -> azure_data_cosmos_driver::error::Result<Arc<dyn TransportClient>> {
        assert_eq!(pool.max_connect_timeout(), Duration::new(4, 17));
        assert!(!pool.is_http2_allowed());
        self.0.pool_builds.fetch_add(1, Ordering::SeqCst);
        Ok(self.0.clone())
    }
}

#[async_trait]
impl TransportClient for ConsumerTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let mut status = 200;
        let mut headers = Headers::new();
        let body = match request.url.path() {
            "/" => {
                let host = request.url.host_str().unwrap();
                self.bootstrap_hosts.lock().unwrap().push(host.to_owned());
                self.bootstrap_agents.lock().unwrap().push(
                    request
                        .headers
                        .get_optional_str(&USER_AGENT)
                        .unwrap()
                        .to_owned(),
                );
                if host != "backup-two.invalid" {
                    status = 400;
                    serde_json::json!({"code":"BadRequest","message":"bootstrap unavailable"})
                } else {
                    serde_json::json!({
                        "id":"consumer-fixture","_rid":"fixture","_self":"",
                        "enableMultipleWriteLocations":false,
                        "writableLocations":[{"name":"East US","databaseAccountEndpoint":"https://backup-two.invalid/"}],
                        "readableLocations":[{"name":"East US","databaseAccountEndpoint":"https://backup-two.invalid/"}],
                        "userConsistencyPolicy":{"defaultConsistencyLevel":"Session"}
                    })
                }
            }
            "/dbs/testdb/colls/testcoll" => serde_json::json!({
                "id":"testcoll","_rid":"AQIDBAUGBwg=",
                "partitionKey":{"paths":["/pk"],"kind":"Hash","version":2}
            }),
            path if path.ends_with("/pkranges") => {
                self.routing_reads.fetch_add(1, Ordering::SeqCst);
                headers.insert("etag", "\"ranges\"");
                serde_json::json!({"PartitionKeyRanges":[
                        {"id":"0","minInclusive":"","maxExclusive":"FF"}
                    ],"_count":1})
            }
            path if path.ends_with("/docs/doc") => {
                let attempt = self.item_reads.fetch_add(1, Ordering::SeqCst);
                if attempt < 18 {
                    status = 429;
                    headers.insert("x-ms-retry-after-ms", "1");
                    serde_json::json!({"code":"TooManyRequests","message":"retry fixture"})
                } else {
                    serde_json::json!({"id":"doc","pk":"key"})
                }
            }
            path => panic!("unexpected consumer request {path}"),
        };
        Ok(HttpResponse {
            status,
            headers,
            body: serde_json::to_vec(&body).unwrap(),
        })
    }
}

#[derive(Debug, Default)]
struct BootstrapTransport {
    user_agents: Mutex<Vec<String>>,
}

#[derive(Debug)]
struct BootstrapFactory(Arc<BootstrapTransport>);

impl HttpClientFactory for BootstrapFactory {
    fn build(
        &self,
        _: &ConnectionPoolOptions,
        _: HttpClientConfig,
    ) -> azure_data_cosmos_driver::error::Result<Arc<dyn TransportClient>> {
        Ok(self.0.clone())
    }
}

#[async_trait]
impl TransportClient for BootstrapTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let mut agents = self.user_agents.lock().unwrap();
        agents.push(
            request
                .headers
                .get_optional_str(&USER_AGENT)
                .unwrap()
                .to_owned(),
        );
        if agents.len() == 1 {
            let mut headers = Headers::new();
            headers.insert("x-ms-retry-after-ms", "1");
            return Ok(HttpResponse {
                status: 429,
                headers,
                body: b"{}".to_vec(),
            });
        }
        Ok(HttpResponse {
            status: 200,
            headers: Headers::new(),
            body: serde_json::to_vec(&serde_json::json!({
                "id":"bootstrap-fixture","_rid":"fixture","_self":"",
                "enableMultipleWriteLocations":false,
                "writableLocations":[{"name":"East US","databaseAccountEndpoint":"https://primary.invalid/"}],
                "readableLocations":[{"name":"East US","databaseAccountEndpoint":"https://primary.invalid/"}],
                "userConsistencyPolicy":{"defaultConsistencyLevel":"Session"}
            }))
            .unwrap(),
        })
    }
}

#[tokio::test]
async fn client_identity_and_retry_wait_apply_to_bootstrap() {
    for (http2, suffix, wait, succeeds, expected_suffix) in [
        (1, None, None, true, Some("runtime-tag")),
        (
            1,
            Some(&b"client-tag"[..]),
            Some(duration(0, 0)),
            false,
            Some("client-tag"),
        ),
        (
            1,
            Some(&b"client-tag"[..]),
            Some(duration(0, 20_000_000)),
            true,
            Some("client-tag"),
        ),
        (1, Some(&b""[..]), Some(duration(0, 20_000_000)), true, None),
        (
            2,
            Some(&b"client-tag"[..]),
            Some(duration(0, 0)),
            false,
            Some("client-tag"),
        ),
        (
            2,
            Some(&b"client-tag"[..]),
            Some(duration(0, 20_000_000)),
            true,
            Some("client-tag"),
        ),
    ] {
        let transport = Arc::new(BootstrapTransport::default());
        let mut runtime_options: CosmosRuntimeOptionsV2 = runtime_options();
        runtime_options.user_agent_suffix = view(b"runtime-tag");
        runtime_options.is_http2_allowed = http2;
        runtime_options.max_throttle_retry_wait_time = duration(1, 0);
        // SAFETY: the runtime options and their borrowed string remain live during decoding.
        let runtime = unsafe { runtime_builder(&runtime_options) }
            .unwrap()
            .with_mock_http_client_factory(Arc::new(BootstrapFactory(transport.clone())))
            .build()
            .await
            .unwrap();
        let mut account = ptr::null_mut();
        assert_eq!(
            cosmos_account_ref_with_master_key(
                view(b"https://primary.invalid"),
                view(b"ZW11bGF0b3Ita2V5"),
                &mut account,
                ptr::null_mut(),
            ),
            COSMOS_STATUS_SUCCESS
        );
        let mut input: CosmosDriverOptionsConfigV3 = client_options();
        if let Some(suffix) = suffix {
            input.user_agent_suffix = view(suffix);
        }
        if let Some(wait) = wait {
            input.max_throttle_retry_wait_time = wait;
        }
        let mut client = ptr::null_mut();
        assert_eq!(
            cosmos_driver_options_build_v3(account, &input, &mut client, ptr::null_mut()),
            COSMOS_STATUS_SUCCESS
        );
        let options = DriverOptionsHandle::inner_arc(client).unwrap();
        cosmos_driver_options_free(client);
        cosmos_account_ref_free(account);

        assert_eq!(
            runtime.create_driver(options.inner.clone()).await.is_ok(),
            succeeds
        );
        let agents = transport.user_agents.lock().unwrap();
        assert_eq!(agents.len(), if succeeds { 2 } else { 1 });
        for agent in agents.iter() {
            assert_eq!(
                agent.contains("runtime-tag"),
                expected_suffix == Some("runtime-tag")
            );
            assert_eq!(
                agent.contains("client-tag"),
                expected_suffix == Some("client-tag")
            );
        }
    }
}

#[tokio::test]
async fn configured_consumers_bootstrap_in_order_load_lazy_and_retain_diagnostics() {
    let mut legacy_operation = cosmos_operation_options_default();
    legacy_operation.binary_encoding_enabled = 1;
    legacy_operation.max_throttle_retry_count = 30;
    let mut runtime_options: CosmosRuntimeOptionsV2 = runtime_options();
    runtime_options.is_http2_allowed = 1;
    runtime_options.max_connect_timeout = duration(4, 17);
    runtime_options.diagnostics_verbosity = 2;
    runtime_options.max_request_diagnostics = integer(16);
    runtime_options.operation_options = &legacy_operation;
    runtime_options.max_throttle_retry_wait_time = duration(1, 17);
    runtime_options.endpoint_unavailability_ttl = duration(0, 23);
    let transport = Arc::new(ConsumerTransport::default());
    // SAFETY: all borrowed payloads remain readable throughout decoding.
    let runtime = unsafe { runtime_builder(&runtime_options) }
        .unwrap()
        .with_mock_http_client_factory(Arc::new(ConsumerFactory(transport.clone())))
        .build()
        .await
        .unwrap();
    let mut account = ptr::null_mut();
    assert_eq!(
        cosmos_account_ref_with_master_key(
            view(b"https://primary.invalid"),
            view(b"ZW11bGF0b3Ita2V5"),
            &mut account,
            ptr::null_mut()
        ),
        COSMOS_STATUS_SUCCESS
    );
    let endpoints = [
        view(b"https://backup-one.invalid"),
        view(b"https://backup-two.invalid"),
    ];
    let mut input: CosmosDriverOptionsConfigV3 = client_options();
    input.backup_endpoints = endpoints.as_ptr();
    input.backup_endpoints_len = endpoints.len();
    input.user_agent_suffix = view(b"backup-client");
    input.topology_cache_mode = 2;
    let mut client = ptr::null_mut();
    assert_eq!(
        cosmos_driver_options_build_v3(account, &input, &mut client, ptr::null_mut()),
        COSMOS_STATUS_SUCCESS
    );
    let options = DriverOptionsHandle::inner_arc(client).unwrap();
    cosmos_driver_options_free(client);
    cosmos_account_ref_free(account);
    let driver = runtime
        .create_driver(options.inner.clone())
        .await
        .unwrap_or_else(|error| {
            panic!(
                "{error}; bootstrap calls: {:?}",
                transport.bootstrap_hosts.lock().unwrap()
            )
        });
    let hosts = transport.bootstrap_hosts.lock().unwrap().clone();
    assert_eq!(
        &hosts[..3],
        [
            "primary.invalid",
            "backup-one.invalid",
            "backup-two.invalid"
        ]
    );
    assert!(transport
        .bootstrap_agents
        .lock()
        .unwrap()
        .iter()
        .take(3)
        .all(|agent| agent.contains("backup-client")));
    assert!(transport.pool_builds.load(Ordering::SeqCst) > 0);
    let defaults = OperationOptions::default();
    let effective = driver.operation_options_view(&defaults);
    assert_eq!(
        effective.endpoint_unavailability_ttl(),
        Some(&Duration::from_nanos(23))
    );
    let container = driver
        .resolve_container("testdb", "testcoll", defaults.clone())
        .await
        .unwrap();
    assert_eq!(transport.routing_reads.load(Ordering::SeqCst), 0);
    let response = driver
        .execute_singleton_operation(
            CosmosOperation::read_item(ItemReference::from_name(
                &container,
                PartitionKey::from("key"),
                "doc",
            )),
            defaults,
        )
        .await
        .unwrap();
    assert_eq!(transport.item_reads.load(Ordering::SeqCst), 19);
    let diagnostics = response.diagnostics();
    assert!(diagnostics.request_count() >= 19);
    assert!(diagnostics.retained_request_count() <= 16);
    assert!(diagnostics.retained_request_count() < diagnostics.request_count());
    assert_eq!(
        diagnostics.to_json_string(None),
        diagnostics.to_json_string(Some(DiagnosticsVerbosity::Detailed))
    );
    assert_ne!(
        diagnostics.to_json_string(None),
        diagnostics.to_json_string(Some(DiagnosticsVerbosity::Summary))
    );
    // Both budgets also permit the driver's single forced-final retry.
    for (nanoseconds, attempts) in [(999_999, 2), (1_000_001, 3)] {
        transport.item_reads.store(0, Ordering::SeqCst);
        let overrides = super::operation_options(
            OperationOptions::default(),
            CosmosDuration::default(),
            duration(0, nanoseconds),
            CosmosDuration::default(),
        )
        .unwrap();
        let error = driver
            .execute_singleton_operation(
                CosmosOperation::read_item(ItemReference::from_name(
                    &container,
                    PartitionKey::from("key"),
                    "doc",
                )),
                overrides,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.status().status_code(),
            azure_core::http::StatusCode::TooManyRequests
        );
        assert_eq!(transport.item_reads.load(Ordering::SeqCst), attempts);
    }
}
fn assert_client_identity(overrides: Vec<Arc<DriverOptionsHandle>>) {
    assert_eq!(
        overrides[0]
            .inner
            .account()
            .backup_endpoints()
            .iter()
            .map(|url| url.host_str().unwrap())
            .collect::<Vec<_>>(),
        ["backup-one.invalid", "backup-two.invalid"]
    );
    assert_eq!(
        overrides[3].inner.user_agent_suffix().map(|s| s.as_str()),
        Some("")
    );
    assert_eq!(
        overrides[0]
            .inner
            .partition_failover_options()
            .partition_topology_cache_mode(),
        PartitionTopologyCacheMode::Lazy
    );
    let tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tokio.block_on(async {
        let emulator = std::sync::Arc::new(
            azure_data_cosmos_driver::in_memory_emulator::InMemoryEmulatorHttpClient::new(
                azure_data_cosmos_driver::in_memory_emulator::VirtualAccountConfig::new(vec![
                    azure_data_cosmos_driver::in_memory_emulator::VirtualRegion::new(
                        "East US",
                        "https://eastus.emulator.local".parse().unwrap(),
                    ),
                ])
                .unwrap(),
            ),
        );
        let runtime = emulator
            .runtime_builder()
            .with_user_agent_suffix(
                azure_data_cosmos_driver::options::UserAgentSuffix::try_new("runtime").unwrap(),
            )
            .build()
            .await
            .unwrap();
        let original_identity = runtime.user_agent().as_str().to_string();
        let mut identities = Vec::new();
        for options in overrides {
            let driver = runtime.create_driver(options.inner.clone()).await.unwrap();
            identities.push(driver.user_agent().as_str().to_string());
        }
        assert!(identities[0].contains("client-a") && !identities[0].contains("client-b"));
        assert!(identities[1].contains("client-b") && !identities[1].contains("client-a"));
        assert!(identities[2].ends_with(" runtime"));
        assert!(!identities[2].contains("client-a") && !identities[2].contains("client-b"));
        // Explicit empty overrides, rather than inherits, the runtime suffix.
        assert!(!identities[3].contains("runtime") && !identities[3].contains("client-"));
        assert_eq!(runtime.user_agent().as_str(), original_identity);
    });
}

fn invalid_argument() -> CosmosStatusCode {
    CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code()
}

#[test]
fn client_build_reports_driver_error_and_clears_error_output() {
    let account = Box::into_raw(Box::new(AccountRefHandle {
        inner: azure_data_cosmos_driver::models::AccountReference::with_account_key(
            "https://primary.invalid".parse().unwrap(),
            "ZW11bGF0b3Ita2V5",
        ),
    }));
    let mut input = client_options();
    let mut out = ptr::null_mut();
    let mut error: *mut CosmosError = NonNull::dangling().as_ptr();
    assert_eq!(
        cosmos_driver_options_build_v3(account, &input, &mut out, &mut error),
        COSMOS_STATUS_SUCCESS
    );
    assert!(error.is_null());
    cosmos_driver_options_free(out);

    input.read_failure_threshold = integer(0);
    let status = cosmos_driver_options_build_v3(account, &input, &mut out, &mut error);
    assert_ne!(status, COSMOS_STATUS_SUCCESS);
    assert!(out.is_null());
    assert!(!error.is_null());
    // SAFETY: the error is a live owned output from the failed build.
    assert_eq!(unsafe { (*error).status }, status);
    cosmos_error_free(error);

    input.abi_version = 2;
    error = NonNull::dangling().as_ptr();
    assert_eq!(
        cosmos_driver_options_build_v3(account, &input, &mut out, &mut error),
        INVALID.as_status_code()
    );
    assert!(error.is_null());
    cosmos_account_ref_free(account);
}

#[test]
fn client_build_preserves_legacy_fault_injection_error() {
    let account = Box::into_raw(Box::new(AccountRefHandle {
        inner: azure_data_cosmos_driver::models::AccountReference::with_account_key(
            "https://primary.invalid".parse().unwrap(),
            "ZW11bGF0b3Ita2V5",
        ),
    }));
    let condition = cosmos_fault_injection_condition_default();
    let mut result = cosmos_fault_injection_result_default();
    result.error_type =
        crate::fault_injection::CosmosFaultInjectionErrorType::CosmosFaultInjectionErrorTypeTimeout
            as i32;
    let mut rule = cosmos_fault_injection_rule_default();
    rule.id = view(b"duplicate");
    rule.condition = &condition;
    rule.result = &result;
    let rules = [rule, rule];
    let mut input = client_options();
    input.fault_injection_rules = rules.as_ptr();
    input.fault_injection_rules_len = rules.len();
    input.fault_injection_rule_stride =
        std::mem::size_of::<crate::fault_injection::CosmosFaultInjectionRule>();
    let mut out = ptr::null_mut();
    let mut error: *mut CosmosError = ptr::null_mut();
    let status = cosmos_driver_options_build_v3(account, &input, &mut out, &mut error);
    assert_ne!(status, COSMOS_STATUS_SUCCESS);
    assert!(out.is_null());
    assert!(!error.is_null());
    // SAFETY: the error is a live owned output from the failed build.
    assert_eq!(unsafe { (*error).status }, status);
    cosmos_error_free(error);
    cosmos_account_ref_free(account);
}

#[test]
fn client_rejections_return_exact_codes_and_null_output() {
    let account = Box::into_raw(Box::new(AccountRefHandle {
        inner: azure_data_cosmos_driver::models::AccountReference::with_account_key(
            "https://primary.invalid".parse().unwrap(),
            "ZW11bGF0b3Ita2V5",
        ),
    }));
    let bad_scheme = [view(b"ftp://backup.invalid")];
    let no_host = [view(b"https://")];
    type Edit<'a> = &'a dyn Fn(&mut CosmosDriverOptionsConfigV3);
    let cases: [(Edit, CosmosStatusCode); 6] = [
        (
            &|c| {
                c.backup_endpoints = bad_scheme.as_ptr();
                c.backup_endpoints_len = 1;
            },
            INVALID.as_status_code(),
        ),
        (
            &|c| {
                c.backup_endpoints = no_host.as_ptr();
                c.backup_endpoints_len = 1;
            },
            INVALID.as_status_code(),
        ),
        (&|c| c.backup_endpoints_len = 1, invalid_argument()),
        (
            &|c| {
                c.backup_endpoints = bad_scheme.as_ptr();
                c.backup_endpoints_len = usize::MAX;
            },
            invalid_argument(),
        ),
        (&|c| c.topology_cache_mode = 3, INVALID.as_status_code()),
        (&|c| c.circuit_breaker_enabled = 3, INVALID.as_status_code()),
    ];
    for (edit, expected) in cases {
        let mut input: CosmosDriverOptionsConfigV3 = client_options();
        edit(&mut input);
        let mut out = NonNull::dangling().as_ptr();
        assert_eq!(
            cosmos_driver_options_build_v3(account, &input, &mut out, ptr::null_mut()),
            expected
        );
        assert!(out.is_null());
    }
    let input: CosmosDriverOptionsConfigV3 = client_options();
    let mut out = NonNull::dangling().as_ptr();
    assert_eq!(
        cosmos_driver_options_build_v3(account, ptr::null(), &mut out, ptr::null_mut()),
        invalid_argument()
    );
    assert!(out.is_null());
    assert_eq!(
        cosmos_driver_options_build_v3(account, &input, ptr::null_mut(), ptr::null_mut()),
        invalid_argument()
    );
    cosmos_account_ref_free(account);
}

#[test]
fn runtime_rejections_return_exact_codes_and_null_outputs() {
    let build = |input: *const CosmosRuntimeOptionsV2| {
        let mut out: *mut RuntimeContext = NonNull::dangling().as_ptr();
        let mut error: *mut CosmosError = NonNull::dangling().as_ptr();
        let status = cosmos_runtime_build_v2(input, &mut out, &mut error);
        assert!(out.is_null() && error.is_null());
        status
    };
    for (edit, expected) in [
        (
            (|o| o.diagnostics_verbosity = 3) as fn(&mut CosmosRuntimeOptionsV2),
            INVALID.as_status_code(),
        ),
        (
            |o| o.server_certificate_validation = 3,
            INVALID.as_status_code(),
        ),
    ] {
        let mut input: CosmosRuntimeOptionsV2 = runtime_options();
        edit(&mut input);
        assert_eq!(build(&input), expected);
    }
    assert_eq!(build(ptr::null()), invalid_argument());
    let input: CosmosRuntimeOptionsV2 = runtime_options();
    assert_eq!(
        cosmos_runtime_build_v2(&input, ptr::null_mut(), ptr::null_mut()),
        invalid_argument()
    );
}
