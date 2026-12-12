// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Shared test helpers for the in-memory emulator integration tests.

pub mod account_metadata_refresh;
pub mod aggregate;
pub mod batch;
pub mod binary_response_format;
#[cfg(feature = "fault_injection")]
pub mod container_recreation;
pub mod control_plane;
pub mod distinct;
#[cfg(feature = "unstable_dtx")]
pub mod distributed_transaction;
pub mod dynamic_topology;
#[cfg(feature = "fault_injection")]
pub mod endpoint_probe_failback;
pub mod error_cases;
pub mod error_diagnostics;
pub mod excluded_regions_fallback;
#[cfg(feature = "fault_injection")]
pub mod hedging;
#[cfg(feature = "fault_injection")]
pub mod hedging_dynamic_suppression;
pub mod host_recorder;
pub mod local_query_planning;
pub mod metadata_hedging;
#[cfg(feature = "fault_injection")]
pub mod metadata_hedging_stress;
pub mod multi_region;
pub mod offers;
pub mod order_by;
pub mod partition_key_range_cache_lifecycle;
pub mod partition_topology_cache;
pub mod patch_default;
#[cfg(feature = "fault_injection")]
#[cfg(feature = "unstable_patch")]
pub mod patch_retry_faults;
#[cfg(feature = "unstable_patch")]
pub mod patch_strategy;
#[cfg(feature = "unstable_patch")]
pub mod patch_verification_routing;
pub mod point_operations;
pub mod ppaf_dynamic_enablement;
pub mod query;
#[cfg(feature = "__internal_mocking")]
mod query_leaf_hedging;
pub mod read_feed;
pub mod region_online_offline;
#[cfg(feature = "fault_injection")]
pub mod regional_gateway_unreachable;
pub mod skip_take;
pub mod split_merge;
pub mod throttling;
#[cfg(feature = "fault_injection")]
pub mod topology_refresh_on_substatus;
pub mod topology_sdk_behavior;

use azure_core::http::{
    headers::{HeaderName, HeaderValue, Headers},
    AsyncRawResponse, Method, Request, StatusCode, Url,
};
use azure_data_cosmos_driver::in_memory_emulator::{
    ConsistencyLevel, InMemoryEmulatorHttpClient, ReplicationConfig, VirtualAccountConfig,
    VirtualRegion, WriteMode,
};
use std::sync::Arc;

/// Default gateway URL for single-region tests.
pub const GATEWAY_URL: &str = "https://eastus.emulator.local";

/// Creates a single-region emulator with a pre-provisioned database and container.
pub async fn setup_single_region() -> TestContext {
    let config = VirtualAccountConfig::new(vec![VirtualRegion::new(
        "East US",
        Url::parse(GATEWAY_URL).unwrap(),
    )])
    .unwrap()
    .with_consistency(ConsistencyLevel::Session);

    let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
    let store = emulator.store();

    store.create_database("testdb");
    store.create_container(
        "testdb",
        "testcoll",
        serde_json::from_value(serde_json::json!({
            "paths": ["/pk"],
            "kind": "Hash",
            "version": 2
        }))
        .unwrap(),
    );

    TestContext {
        emulator,
        gateway_url: GATEWAY_URL.to_string(),
    }
}

/// Creates a multi-region emulator.
pub async fn setup_multi_region(write_mode: WriteMode) -> MultiRegionTestContext {
    let east_url = "https://eastus.emulator.local";
    let west_url = "https://westus.emulator.local";

    let config = VirtualAccountConfig::new(vec![
        VirtualRegion::new("East US", Url::parse(east_url).unwrap()),
        VirtualRegion::new("West US", Url::parse(west_url).unwrap()),
    ])
    .unwrap()
    .with_write_mode(write_mode)
    .with_consistency(ConsistencyLevel::Session)
    .with_replication_config(ReplicationConfig::immediate());

    let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
    let store = emulator.store();

    store.create_database("testdb");
    store.create_container(
        "testdb",
        "testcoll",
        serde_json::from_value(serde_json::json!({
            "paths": ["/pk"],
            "kind": "Hash",
            "version": 2
        }))
        .unwrap(),
    );

    MultiRegionTestContext {
        emulator,
        east_url: east_url.to_string(),
        west_url: west_url.to_string(),
    }
}

/// Test context for single-region tests.
pub struct TestContext {
    pub emulator: Arc<InMemoryEmulatorHttpClient>,
    pub gateway_url: String,
}

/// Test context for multi-region tests.
pub struct MultiRegionTestContext {
    pub emulator: Arc<InMemoryEmulatorHttpClient>,
    pub east_url: String,
    pub west_url: String,
}

// Reuse the response-builder header constants from the emulator itself so
// tests cannot drift from production strings.
pub use azure_data_cosmos_driver::in_memory_emulator::test_headers::{
    ACTIVITY_ID, ETAG, ITEM_LSN, LSN, REQUEST_CHARGE, SESSION_TOKEN, SUBSTATUS,
};

// Request-side headers are only set by tests, so they live here.
pub static PARTITION_KEY: HeaderName = HeaderName::from_static("x-ms-documentdb-partitionkey");
pub static IS_UPSERT: HeaderName = HeaderName::from_static("x-ms-documentdb-is-upsert");
pub static CONTENT_RESPONSE: HeaderName =
    HeaderName::from_static("x-ms-cosmos-populate-content-response-on-write");
pub static IF_MATCH: HeaderName = HeaderName::from_static("if-match");
pub static IF_NONE_MATCH: HeaderName = HeaderName::from_static("if-none-match");
/// The client's response-format negotiation header. When it contains a
/// `CosmosBinary` token the emulator replies with a binary body; otherwise it
/// replies with text.
pub static SUPPORTED_SERIALIZATION_FORMATS: HeaderName =
    HeaderName::from_static("x-ms-cosmos-supported-serialization-formats");

pub fn delete_by_partition_key_request(gateway_url: &str, pk: &str) -> Request {
    let mut request = Request::new(
        Url::parse(&format!(
            "{gateway_url}/dbs/testdb/colls/testcoll/operations/partitionkeydelete"
        ))
        .unwrap(),
        Method::Post,
    );
    request.insert_header(PARTITION_KEY.clone(), pk.to_owned());
    request
}

/// Helper to create a POST request to create a document.
pub fn create_item_request(
    gateway_url: &str,
    db: &str,
    coll: &str,
    body: &serde_json::Value,
    pk: &str,
    content_response: bool,
) -> Request {
    let url = format!("{}/dbs/{}/colls/{}/docs", gateway_url, db, coll);
    let mut req = Request::new(Url::parse(&url).unwrap(), Method::Post);
    let body_bytes = serde_json::to_vec(body).unwrap();
    req.set_body(body_bytes);
    req.headers_mut()
        .insert(PARTITION_KEY.clone(), HeaderValue::from(pk.to_string()));
    if content_response {
        req.headers_mut()
            .insert(CONTENT_RESPONSE.clone(), HeaderValue::from_static("True"));
    } else {
        req.headers_mut()
            .insert(CONTENT_RESPONSE.clone(), HeaderValue::from_static("False"));
    }
    req
}

/// Helper to create a GET request to read a document.
pub fn read_item_request(
    gateway_url: &str,
    db: &str,
    coll: &str,
    doc_id: &str,
    pk: &str,
) -> Request {
    let url = format!("{}/dbs/{}/colls/{}/docs/{}", gateway_url, db, coll, doc_id);
    let mut req = Request::new(Url::parse(&url).unwrap(), Method::Get);
    req.headers_mut()
        .insert(PARTITION_KEY.clone(), HeaderValue::from(pk.to_string()));
    req
}

/// Helper to create a PUT request to replace a document.
#[allow(clippy::too_many_arguments)]
pub fn replace_item_request(
    gateway_url: &str,
    db: &str,
    coll: &str,
    doc_id: &str,
    body: &serde_json::Value,
    pk: &str,
    if_match: Option<&str>,
    content_response: bool,
) -> Request {
    let url = format!("{}/dbs/{}/colls/{}/docs/{}", gateway_url, db, coll, doc_id);
    let mut req = Request::new(Url::parse(&url).unwrap(), Method::Put);
    let body_bytes = serde_json::to_vec(body).unwrap();
    req.set_body(body_bytes);
    req.headers_mut()
        .insert(PARTITION_KEY.clone(), HeaderValue::from(pk.to_string()));
    if let Some(etag) = if_match {
        req.headers_mut()
            .insert(IF_MATCH.clone(), HeaderValue::from(etag.to_string()));
    }
    if content_response {
        req.headers_mut()
            .insert(CONTENT_RESPONSE.clone(), HeaderValue::from_static("True"));
    } else {
        req.headers_mut()
            .insert(CONTENT_RESPONSE.clone(), HeaderValue::from_static("False"));
    }
    req
}

/// Helper to create a DELETE request.
pub fn delete_item_request(
    gateway_url: &str,
    db: &str,
    coll: &str,
    doc_id: &str,
    pk: &str,
    if_match: Option<&str>,
) -> Request {
    let url = format!("{}/dbs/{}/colls/{}/docs/{}", gateway_url, db, coll, doc_id);
    let mut req = Request::new(Url::parse(&url).unwrap(), Method::Delete);
    req.headers_mut()
        .insert(PARTITION_KEY.clone(), HeaderValue::from(pk.to_string()));
    if let Some(etag) = if_match {
        req.headers_mut()
            .insert(IF_MATCH.clone(), HeaderValue::from(etag.to_string()));
    }
    req
}

/// Helper to create an upsert request.
pub fn upsert_item_request(
    gateway_url: &str,
    db: &str,
    coll: &str,
    body: &serde_json::Value,
    pk: &str,
    content_response: bool,
) -> Request {
    let url = format!("{}/dbs/{}/colls/{}/docs", gateway_url, db, coll);
    let mut req = Request::new(Url::parse(&url).unwrap(), Method::Post);
    let body_bytes = serde_json::to_vec(body).unwrap();
    req.set_body(body_bytes);
    req.headers_mut()
        .insert(PARTITION_KEY.clone(), HeaderValue::from(pk.to_string()));
    req.headers_mut()
        .insert(IS_UPSERT.clone(), HeaderValue::from_static("True"));
    if content_response {
        req.headers_mut()
            .insert(CONTENT_RESPONSE.clone(), HeaderValue::from_static("True"));
    } else {
        req.headers_mut()
            .insert(CONTENT_RESPONSE.clone(), HeaderValue::from_static("False"));
    }
    req
}

/// Parses a response body, accepting either text JSON or Cosmos binary JSON.
///
/// Binary encoding is enabled by default, so a body is detected by its `0x80`
/// preamble rather than assumed to be text.
pub fn parse_json_body(bytes: &[u8]) -> Option<serde_json::Value> {
    if azure_data_cosmos_driver::binary_json::is_binary(bytes) {
        azure_data_cosmos_driver::binary_json::decode(bytes).ok()
    } else {
        serde_json::from_slice(bytes).ok()
    }
}

/// Decodes a query page's documents into JSON values, accepting either a
/// pre-split `Items` body (as the cross-partition skip/take and streaming
/// ORDER BY nodes now emit) or a raw `{"Documents":[...]}` envelope in a single
/// `Bytes` payload (as a single-partition passthrough returns).
pub fn page_document_values(
    response: azure_data_cosmos_driver::models::CosmosResponse,
) -> Vec<serde_json::Value> {
    use azure_data_cosmos_driver::models::ResponseBody;
    match response.into_body() {
        ResponseBody::NoPayload => Vec::new(),
        ResponseBody::Items(items) => items
            .iter()
            .map(|b| parse_json_body(b).expect("item should parse as text or binary JSON"))
            .collect(),
        ResponseBody::Bytes(b) => {
            let value = parse_json_body(&b).expect("page should parse as text or binary JSON");
            value["Documents"].as_array().cloned().unwrap_or_default()
        }
    }
}

/// Reads the response body as JSON. Consumes the response.
pub async fn read_response_body(response: AsyncRawResponse) -> serde_json::Value {
    let raw = response.try_into_raw_response().await.unwrap();
    let body_bytes: &[u8] = raw.body().as_ref();
    if body_bytes.is_empty() {
        serde_json::Value::Null
    } else {
        parse_json_body(body_bytes).unwrap_or(serde_json::Value::Null)
    }
}

/// Fully buffers a response and returns status, headers, and body JSON.
pub async fn collect_response(
    response: AsyncRawResponse,
) -> (StatusCode, Headers, serde_json::Value) {
    let raw = response.try_into_raw_response().await.unwrap();
    let status = raw.status();
    let headers = raw.headers().clone();
    let body_bytes: &[u8] = raw.body().as_ref();
    let body = if body_bytes.is_empty() {
        serde_json::Value::Null
    } else {
        parse_json_body(body_bytes).unwrap_or(serde_json::Value::Null)
    };
    (status, headers, body)
}

/// Fully buffers a response and returns status, headers, and the **raw** body
/// bytes (undecoded), so tests can inspect the on-the-wire serialization format
/// (e.g. the `0x80` binary preamble vs text JSON).
pub async fn collect_raw_response(response: AsyncRawResponse) -> (StatusCode, Headers, Vec<u8>) {
    let raw = response.try_into_raw_response().await.unwrap();
    let status = raw.status();
    let headers = raw.headers().clone();
    let body_bytes = raw.body().as_ref().to_vec();
    (status, headers, body_bytes)
}
