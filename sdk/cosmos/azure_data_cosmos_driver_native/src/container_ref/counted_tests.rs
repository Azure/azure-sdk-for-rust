// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{
    cosmos_container_ref_free, cosmos_driver_resolve_container_blocking, ContainerRefHandle,
};
use crate::{
    completion::{
        cosmos_completion_queue_create, cosmos_completion_queue_free,
        cosmos_completion_queue_free_completions, cosmos_completion_queue_shutdown,
        cosmos_completion_queue_state, cosmos_completion_queue_wait,
        cosmos_completion_take_container, cosmos_operation_handle_free,
        cosmos_operation_handle_state, CompletionQueue, CosmosCompletion, CosmosCompletionOutcome,
        CosmosCompletionQueueState, CosmosOperationHandleState,
    },
    configuration::{cosmos_driver_options_build, CosmosDriverOptionsConfig},
    driver::{cosmos_driver_free, DriverHandle},
    driver_options::{cosmos_driver_options_free, DriverOptionsHandle},
    error::{CosmosErrorCode, CosmosStatusCode, COSMOS_STATUS_SUCCESS},
    fault_injection::{
        cosmos_fault_injection_condition_default, cosmos_fault_injection_result_default,
        cosmos_fault_injection_rule_default, CosmosFaultInjectionOperationType,
        CosmosFaultInjectionRule,
    },
    op_request::{build_request, CosmosHeaderKv, CosmosOperationKind, CosmosOperationRequest},
    partition_key::{
        cosmos_partition_key_create, cosmos_partition_key_free, CosmosPartitionKeyComponent,
        CosmosPartitionKeyComponentKind, CosmosPartitionKeyComponentValue,
    },
    response_header::{CosmosHeaderId, CosmosValueKind},
    runtime::{cosmos_runtime_free, RuntimeContext},
    string::{view, CosmosStringView},
    submit::{
        cosmos_driver_resolve_container_submit, cosmos_submit_operation,
        cosmos_submit_singleton_operation,
    },
};
use async_trait::async_trait;
use azure_core::http::headers::Headers;
use azure_data_cosmos_driver::{
    driver::CosmosDriverRuntime,
    models::{AccountReference, PartitionKey, PartitionKeyVersion},
    options::DriverOptions,
    test::{
        ConnectionPoolOptions, HttpClientConfig, HttpClientFactory, HttpRequest, HttpResponse,
        TransportClient, TransportError,
    },
};
use std::{
    mem::MaybeUninit,
    ptr,
    sync::{Arc, Mutex},
    time::Duration,
};
use url::Url;

const DATABASE: &str = "données";
const CONTAINER: &str = "容器";
const CONTAINER_PATH: &str = "/dbs/donn%C3%A9es/colls/%E5%AE%B9%E5%99%A8";
const PARTITION_RANGES_PATH: &str = "/dbs/donn%C3%A9es/colls/%E5%AE%B9%E5%99%A8/pkranges";
const ITEM_PATH: &str = "/dbs/donn%C3%A9es/colls/%E5%AE%B9%E5%99%A8/docs/item";
const DELETE_PARTITION_PATH: &str =
    "/dbs/donn%C3%A9es/colls/%E5%AE%B9%E5%99%A8/operations/partitionkeydelete";

#[derive(Debug, Default)]
struct MetadataTransport {
    paths: Mutex<Vec<String>>,
}

#[async_trait]
impl TransportClient for MetadataTransport {
    async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let path = request.url.path();
        let request_number = {
            let mut paths = self.paths.lock().unwrap();
            paths.push(path.to_owned());
            paths
                .iter()
                .filter(|recorded| recorded.as_str() == path)
                .count()
        };
        let mut headers = Headers::new();
        let (status, body) = match path {
            "/" => (
                200,
                serde_json::json!({
                    "_self": "",
                    "id": "counted-strings",
                    "_rid": "counted-strings",
                    "writableLocations": [{
                        "name": "West US 2",
                        "databaseAccountEndpoint": "https://counted-strings.invalid/"
                    }],
                    "readableLocations": [{
                        "name": "West US 2",
                        "databaseAccountEndpoint": "https://counted-strings.invalid/"
                    }],
                    "enableMultipleWriteLocations": false,
                    "userConsistencyPolicy": {"defaultConsistencyLevel": "Session"}
                }),
            ),
            CONTAINER_PATH => (
                200,
                serde_json::json!({
                    "id": CONTAINER,
                    "_rid": "AQIDBAUGBwg=",
                    "partitionKey": {"paths": ["/pk"], "kind": "Hash", "version": 1}
                }),
            ),
            PARTITION_RANGES_PATH if request_number == 1 => {
                headers.insert("etag", "counted-strings-topology");
                (
                    200,
                    serde_json::json!({
                        "PartitionKeyRanges": [{
                            "id": "0",
                            "_rid": "range-0",
                            "minInclusive": "",
                            "maxExclusive": "FF"
                        }]
                    }),
                )
            }
            PARTITION_RANGES_PATH => (304, serde_json::Value::Null),
            ITEM_PATH => (200, serde_json::json!({"id": "item", "pk": "tenant"})),
            DELETE_PARTITION_PATH => {
                assert_eq!(request.method, azure_core::http::Method::Post);
                assert!(request.body.is_none());
                assert_eq!(
                    request.headers.get_optional_str(
                        &azure_core::http::headers::HeaderName::from_static(
                            "x-ms-documentdb-partitionkey"
                        )
                    ),
                    Some("[\"tenant\"]")
                );
                headers.insert("x-ms-request-charge", "1.5");
                (200, serde_json::Value::Null)
            }
            _ => panic!("unexpected downstream request: {path}"),
        };
        Ok(HttpResponse {
            status,
            headers,
            body: serde_json::to_vec(&body).unwrap(),
        })
    }
}

#[derive(Debug)]
struct MetadataFactory(Arc<MetadataTransport>);

impl HttpClientFactory for MetadataFactory {
    fn build(
        &self,
        _: &ConnectionPoolOptions,
        _: HttpClientConfig,
    ) -> azure_data_cosmos_driver::error::Result<Arc<dyn TransportClient>> {
        Ok(self.0.clone())
    }
}

struct Fixture {
    runtime: *mut RuntimeContext,
    driver: *mut DriverHandle,
    queue: *mut CompletionQueue,
    transport: Arc<MetadataTransport>,
}

impl Fixture {
    fn new() -> Self {
        let account = AccountReference::with_account_key(
            Url::parse("https://counted-strings.invalid/").unwrap(),
            "dGVzdA==",
        );
        Self::with_options(DriverOptions::builder(account).build())
    }

    fn with_options(options: DriverOptions) -> Self {
        // A current-thread runtime cannot poll submitted work until explicitly driven.
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let transport = Arc::new(MetadataTransport::default());
        let runtime = tokio
            .block_on(
                CosmosDriverRuntime::builder()
                    .with_mock_http_client_factory(Arc::new(MetadataFactory(transport.clone())))
                    .build(),
            )
            .unwrap();
        let driver = tokio.block_on(runtime.create_driver(options)).unwrap();
        let runtime = Arc::into_raw(Arc::new(RuntimeContext {
            tokio: std::mem::ManuallyDrop::new(tokio),
            driver: runtime,
        })) as *mut RuntimeContext;
        let driver = DriverHandle::from_arc_into_raw(Arc::new(DriverHandle { inner: driver }));
        let queue = cosmos_completion_queue_create(runtime, ptr::null());
        assert!(!queue.is_null());
        transport.paths.lock().unwrap().clear();
        Self {
            runtime,
            driver,
            queue,
            transport,
        }
    }
}

fn fixture_with_native_fault_rule(
    rule: &CosmosFaultInjectionRule,
) -> (
    Fixture,
    Arc<azure_data_cosmos_driver::fault_injection::FaultInjectionRule>,
) {
    let account = crate::account_ref::tests::make_master_key_handle(
        "https://counted-strings.invalid/",
        "dGVzdA==",
    );
    let mut config = CosmosDriverOptionsConfig::default();
    config.fault_injection_rules = rule;
    config.fault_injection_rules_len = 1;
    config.fault_injection_rule_stride = std::mem::size_of::<CosmosFaultInjectionRule>();
    let mut options = ptr::null_mut();
    assert_eq!(
        cosmos_driver_options_build(account, &config, &mut options, ptr::null_mut()),
        COSMOS_STATUS_SUCCESS
    );
    let options_arc = DriverOptionsHandle::inner_arc(options).unwrap();
    let tracked_rule = options_arc.inner.fault_injection_rules().unwrap()[0].clone();
    let driver_options = options_arc.inner.clone();
    drop(options_arc);
    cosmos_driver_options_free(options);
    crate::account_ref::cosmos_account_ref_free(account);
    (Fixture::with_options(driver_options), tracked_rule)
}

fn resolve_item_request(
    fixture: &Fixture,
) -> (
    CosmosOperationRequest,
    *mut ContainerRefHandle,
    *mut crate::partition_key::PartitionKeyHandle,
) {
    let mut container = ptr::null_mut();
    assert_eq!(
        cosmos_driver_resolve_container_blocking(
            fixture.runtime,
            fixture.driver,
            view(DATABASE.as_bytes()),
            view(CONTAINER.as_bytes()),
            &mut container,
            ptr::null_mut(),
        ),
        COSMOS_STATUS_SUCCESS
    );
    let component = CosmosPartitionKeyComponent {
        kind: CosmosPartitionKeyComponentKind::STRING.0,
        value: CosmosPartitionKeyComponentValue {
            string_value: view(b"tenant"),
        },
    };
    let mut key = ptr::null_mut();
    assert_eq!(
        cosmos_partition_key_create(&component, 1, &mut key),
        COSMOS_STATUS_SUCCESS
    );
    // SAFETY: zero is the documented unset state for every pointer/integer field.
    let mut request: CosmosOperationRequest = unsafe { std::mem::zeroed() };
    request.kind = CosmosOperationKind::CosmosOperationKindReadItem as i32;
    request.container = container;
    request.item_id = view(b"item");
    request.partition_key = key;
    request.max_item_count = -1;
    (request, container, key)
}

fn submit_and_complete(fixture: &Fixture, request: &CosmosOperationRequest) -> CosmosCompletion {
    let mut pre_error = COSMOS_STATUS_SUCCESS;
    let operation = cosmos_submit_singleton_operation(
        fixture.driver,
        request,
        fixture.queue,
        73,
        &mut pre_error,
    );
    assert!(!operation.is_null());
    assert_eq!(pre_error, COSMOS_STATUS_SUCCESS);
    let completion = fixture.completion();
    cosmos_operation_handle_free(operation);
    completion
}

#[test]
fn delete_by_partition_key_uses_existing_submission_and_completion() {
    let fixture = Fixture::new();
    let (mut request, container, key) = resolve_item_request(&fixture);
    request.kind = CosmosOperationKind::CosmosOperationKindDeleteByPartitionKey as i32;
    request.item_id = CosmosStringView::default();
    let component = CosmosPartitionKeyComponent {
        kind: CosmosPartitionKeyComponentKind::STRING.0,
        value: CosmosPartitionKeyComponentValue {
            string_value: view(b"tenant"),
        },
    };
    for inline in [false, true] {
        if inline {
            request.partition_key = ptr::null();
            request.partition_key_components = &component;
            request.partition_key_len = 1;
        }
        let mut completion = submit_and_complete(&fixture, &request);
        assert_eq!(
            completion.outcome,
            CosmosCompletionOutcome::CosmosCompletionOutcomeOk
        );
        assert_eq!(completion.http_status_code, 200);
        assert!(completion.headers_len > 0);
        cosmos_completion_queue_free_completions(&mut completion, 1);
    }
    request.partition_key_components = ptr::null();
    request.partition_key_len = 0;
    // SAFETY: all non-null request fields are borrowed live handles.
    assert!(matches!(
        unsafe { build_request(&request) },
        Err(CosmosErrorCode::CosmosErrorCodeInvalidArgument)
    ));
    request.partition_key = key;
    request.container = ptr::null();
    // SAFETY: the partition key handle remains live and the container is null.
    assert!(matches!(
        unsafe { build_request(&request) },
        Err(CosmosErrorCode::CosmosErrorCodeInvalidArgument)
    ));
    cosmos_partition_key_free(key);
    cosmos_container_ref_free(container);
}

#[test]
fn native_fault_rule_publishes_429_body_and_typed_headers() {
    let id = b"ffi-429";
    let body = br#"{"code":"TooManyRequests","message":"native injected"}"#;
    let header_names = [
        b"x-ms-request-charge".as_slice(),
        b"x-ms-activity-id".as_slice(),
        b"x-ms-session-token".as_slice(),
    ];
    let header_values = [
        b"4.25".as_slice(),
        b"fault-activity".as_slice(),
        b"0:-1#7".as_slice(),
    ];
    let headers = [
        CosmosHeaderKv {
            name: view(header_names[0]),
            value: view(header_values[0]),
        },
        CosmosHeaderKv {
            name: view(header_names[1]),
            value: view(header_values[1]),
        },
        CosmosHeaderKv {
            name: view(header_names[2]),
            value: view(header_values[2]),
        },
    ];
    let mut condition = cosmos_fault_injection_condition_default();
    condition.operation_type =
        CosmosFaultInjectionOperationType::CosmosFaultInjectionOperationTypeReadItem as i32;
    let mut result = cosmos_fault_injection_result_default();
    result.custom_status_code = 429;
    result.custom_sub_status = 3200;
    result.retry_after_ms = 0;
    result.custom_headers = headers.as_ptr();
    result.custom_headers_len = headers.len();
    result.body = body.as_ptr();
    result.body_len = body.len();
    let mut rule = cosmos_fault_injection_rule_default();
    rule.id = view(id);
    rule.condition = &condition;
    rule.result = &result;
    rule.hit_limit = 100;
    let (fixture, tracked_rule) = fixture_with_native_fault_rule(&rule);
    let (request, container, key) = resolve_item_request(&fixture);
    let mut completion = submit_and_complete(&fixture, &request);

    assert_eq!(
        completion.outcome,
        CosmosCompletionOutcome::CosmosCompletionOutcomeError
    );
    assert_eq!(completion.http_status_code, 429);
    assert_eq!(
        completion.status,
        CosmosStatusCode::from_status(
            azure_data_cosmos_driver::error::CosmosStatus::new(
                azure_core::http::StatusCode::TooManyRequests
            )
            .with_sub_status(3200)
        )
    );
    assert_eq!(completion.is_from_wire, 1);
    assert!(!completion.message.is_null());
    // SAFETY: completion body and headers remain borrowed until it is freed.
    assert_eq!(
        unsafe { std::slice::from_raw_parts(completion.body, completion.body_len) },
        body
    );
    // SAFETY: completion owns exactly headers_len initialized entries.
    let published =
        unsafe { std::slice::from_raw_parts(completion.headers, completion.headers_len) };
    let sub_status = published
        .iter()
        .find(|h| h.id == CosmosHeaderId::CosmosHeaderIdSubStatus)
        .unwrap();
    assert_eq!(sub_status.value.kind, CosmosValueKind::I64.0);
    // SAFETY: the tag above selects the signed-integer union field.
    assert_eq!(unsafe { sub_status.value.payload.i64_value }, 3200);
    let retry_after = published
        .iter()
        .find(|h| h.id == CosmosHeaderId::CosmosHeaderIdRetryAfterMs)
        .unwrap();
    assert_eq!(retry_after.value.kind, CosmosValueKind::U64.0);
    // SAFETY: the tag above selects the unsigned-integer union field.
    assert_eq!(unsafe { retry_after.value.payload.u64_value }, 0);
    let charge = published
        .iter()
        .find(|h| h.id == CosmosHeaderId::CosmosHeaderIdRequestCharge)
        .unwrap();
    assert_eq!(charge.value.kind, CosmosValueKind::F64.0);
    // SAFETY: the tag above selects the floating-point union field.
    assert_eq!(unsafe { charge.value.payload.f64_value }, 4.25);
    assert!(tracked_rule.hit_count() > 0);
    assert!(tracked_rule.hit_count() <= 100);

    cosmos_completion_queue_free_completions(&mut completion, 1);
    cosmos_partition_key_free(key);
    cosmos_container_ref_free(container);
}

#[test]
fn native_fault_rule_operation_condition_and_hit_limit_apply_once() {
    let id = b"ffi-once";
    let body = br#"{"message":"once"}"#;
    let mut condition = cosmos_fault_injection_condition_default();
    condition.operation_type =
        CosmosFaultInjectionOperationType::CosmosFaultInjectionOperationTypeReadItem as i32;
    let mut result = cosmos_fault_injection_result_default();
    result.custom_status_code = 418;
    result.body = body.as_ptr();
    result.body_len = body.len();
    let mut rule = cosmos_fault_injection_rule_default();
    rule.id = view(id);
    rule.condition = &condition;
    rule.result = &result;
    rule.hit_limit = 1;
    let (fixture, tracked_rule) = fixture_with_native_fault_rule(&rule);
    let (request, container, key) = resolve_item_request(&fixture);

    let mut first = submit_and_complete(&fixture, &request);
    assert_eq!(
        first.outcome,
        CosmosCompletionOutcome::CosmosCompletionOutcomeError
    );
    assert_eq!(first.http_status_code, 418);
    cosmos_completion_queue_free_completions(&mut first, 1);
    assert_eq!(tracked_rule.hit_count(), 1);

    let mut second = submit_and_complete(&fixture, &request);
    assert_eq!(
        second.outcome,
        CosmosCompletionOutcome::CosmosCompletionOutcomeOk
    );
    assert_eq!(second.http_status_code, 200);
    cosmos_completion_queue_free_completions(&mut second, 1);
    assert_eq!(tracked_rule.hit_count(), 1);

    cosmos_partition_key_free(key);
    cosmos_container_ref_free(container);
}

impl Fixture {
    fn completion(&self) -> CosmosCompletion {
        let runtime = RuntimeContext::inner_arc(self.runtime).unwrap();
        runtime.tokio.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let mut slot = MaybeUninit::<CosmosCompletion>::uninit();
                    if cosmos_completion_queue_wait(self.queue, slot.as_mut_ptr(), 1, 0) == 1 {
                        // SAFETY: the queue wrote exactly one initialized completion.
                        return unsafe { slot.assume_init() };
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("resolution must deliver a completion")
        })
    }

    fn assert_empty_queue(&self) {
        let mut slot = MaybeUninit::<CosmosCompletion>::uninit();
        assert_eq!(
            cosmos_completion_queue_wait(self.queue, slot.as_mut_ptr(), 1, 0),
            0
        );
        cosmos_completion_queue_shutdown(self.queue);
        assert_eq!(
            cosmos_completion_queue_state(self.queue),
            CosmosCompletionQueueState::CosmosCompletionQueueStateDrained
        );
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        cosmos_completion_queue_free(self.queue);
        cosmos_driver_free(self.driver);
        cosmos_runtime_free(self.runtime);
    }
}

#[test]
fn public_resolution_rejects_malformed_counted_identifiers_without_io() {
    let fixture = Fixture::new();
    let cases = [
        (
            view(b"name\0suffix"),
            CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
        ),
        (
            view(b"name\0\xff"),
            CosmosErrorCode::CosmosErrorCodeInvalidUtf8,
        ),
        (
            CosmosStringView {
                data: ptr::null(),
                len: 1,
            },
            CosmosErrorCode::CosmosErrorCodeInvalidArgument,
        ),
    ];
    for (malformed, error) in cases {
        for (database, container) in [
            (malformed, view(CONTAINER.as_bytes())),
            (view(DATABASE.as_bytes()), malformed),
        ] {
            let mut out = ptr::null_mut();
            let mut rich_error = ptr::null_mut();
            assert_eq!(
                cosmos_driver_resolve_container_blocking(
                    fixture.runtime,
                    fixture.driver,
                    database,
                    container,
                    &mut out,
                    &mut rich_error,
                ),
                error.as_status_code()
            );
            assert!(out.is_null());
            assert!(rich_error.is_null());
            let mut pre_error = COSMOS_STATUS_SUCCESS;
            let operation = cosmos_driver_resolve_container_submit(
                fixture.driver,
                database,
                container,
                fixture.queue,
                42,
                &mut pre_error,
            );
            assert!(operation.is_null());
            assert_eq!(pre_error, error.as_status_code());
            assert!(fixture.transport.paths.lock().unwrap().is_empty());
        }
    }
    fixture.assert_empty_queue();
}

#[test]
fn public_async_resolution_owns_identifiers_before_scheduling() {
    let fixture = Fixture::new();
    let mut database = DATABASE.as_bytes().to_vec();
    let mut container = CONTAINER.as_bytes().to_vec();
    let mut error = COSMOS_STATUS_SUCCESS;
    let operation = cosmos_driver_resolve_container_submit(
        fixture.driver,
        view(&database),
        view(&container),
        fixture.queue,
        42,
        &mut error,
    );
    assert!(!operation.is_null());
    assert_eq!(error, COSMOS_STATUS_SUCCESS);
    database.fill(b'x');
    container.fill(b'y');
    drop(database);
    drop(container);
    assert!(fixture.transport.paths.lock().unwrap().is_empty());
    assert_eq!(
        cosmos_operation_handle_state(operation),
        CosmosOperationHandleState::CosmosOperationHandleStateInFlight
    );

    let mut completion = fixture.completion();
    assert_eq!(
        completion.outcome,
        CosmosCompletionOutcome::CosmosCompletionOutcomeOk
    );
    assert_eq!(completion.status, COSMOS_STATUS_SUCCESS);
    assert_eq!(completion.user_data, 42);
    assert_eq!(
        *fixture.transport.paths.lock().unwrap(),
        vec![
            CONTAINER_PATH.to_owned(),
            PARTITION_RANGES_PATH.to_owned(),
            PARTITION_RANGES_PATH.to_owned(),
        ]
    );
    assert_eq!(
        cosmos_operation_handle_state(operation),
        CosmosOperationHandleState::CosmosOperationHandleStateCompleted
    );
    let resolved = cosmos_completion_take_container(&mut completion);
    assert!(!resolved.is_null());
    assert!(cosmos_completion_take_container(&mut completion).is_null());
    cosmos_completion_queue_free_completions(&mut completion, 1);
    let reference = ContainerRefHandle::from_ptr(resolved).unwrap();
    assert_eq!(reference.inner.database_name(), Some(DATABASE));
    assert_eq!(reference.inner.name(), CONTAINER);
    cosmos_container_ref_free(resolved);
    cosmos_operation_handle_free(operation);
    fixture.assert_empty_queue();
}

#[test]
fn native_v1_request_preserves_nul_and_protocol_epk() {
    let fixture = Fixture::new();
    let mut container = ptr::null_mut();
    assert_eq!(
        cosmos_driver_resolve_container_blocking(
            fixture.runtime,
            fixture.driver,
            view(DATABASE.as_bytes()),
            view(CONTAINER.as_bytes()),
            &mut container,
            ptr::null_mut(),
        ),
        COSMOS_STATUS_SUCCESS
    );
    assert_eq!(
        ContainerRefHandle::from_ptr(container)
            .unwrap()
            .inner
            .partition_key_definition()
            .version(),
        PartitionKeyVersion::V1
    );
    let text = format!("tenant\0{}é", "a".repeat(92));
    let component = CosmosPartitionKeyComponent {
        kind: CosmosPartitionKeyComponentKind::STRING.0,
        value: CosmosPartitionKeyComponentValue {
            string_value: view(text.as_bytes()),
        },
    };
    let mut key = ptr::null_mut();
    let mut error = cosmos_partition_key_create(&component, 1, &mut key);
    assert!(!key.is_null());
    assert_eq!(error, COSMOS_STATUS_SUCCESS);
    // SAFETY: this C request contains only integers and pointers; all-zero is valid.
    let mut request: CosmosOperationRequest = unsafe { std::mem::zeroed() };
    request.kind = CosmosOperationKind::CosmosOperationKindReadItem as i32;
    request.container = container;
    request.item_id = view(b"item");
    request.partition_key = key;
    request.max_item_count = -1;
    cosmos_completion_queue_shutdown(fixture.queue);
    for inline in [false, true] {
        if inline {
            request.partition_key_components = &component;
            request.partition_key_len = 1;
        }
        // SAFETY: all handles and counted buffers remain live throughout construction.
        let built = unsafe { build_request(&request) }.unwrap();
        assert_eq!(
            built.operation.partition_key(),
            Some(&PartitionKey::from(text.clone()))
        );
        let target = built.operation.target().unwrap();
        assert_eq!(
            target.min_inclusive().to_hex(),
            "05C1C7CDE1BBB00875666F626F75016262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262626262C4AA"
        );
        assert_eq!(
            target.min_inclusive().to_hex(),
            target.max_exclusive().to_hex()
        );
        for submit in [cosmos_submit_operation, cosmos_submit_singleton_operation] {
            let operation = submit(fixture.driver, &request, fixture.queue, 0, &mut error);
            assert!(operation.is_null());
            assert_eq!(
                error,
                CosmosErrorCode::CosmosErrorCodeQueueShutdown.as_status_code()
            );
        }
    }
    cosmos_partition_key_free(key);
    cosmos_container_ref_free(container);
    fixture.assert_empty_queue();
}
