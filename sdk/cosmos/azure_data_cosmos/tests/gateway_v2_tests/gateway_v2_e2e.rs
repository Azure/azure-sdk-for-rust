// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

#![cfg(feature = "key_auth")]

use azure_core::credentials::Secret;
use azure_core::http::{Etag, StatusCode};
use azure_data_cosmos::diagnostics::{DiagnosticsContext, TransportKind};
use azure_data_cosmos::models::{
    CompositeIndex, CompositeIndexOrder, CompositeIndexProperty, ContainerProperties,
    IndexingPolicy, ItemResponse, PartitionKeyDefinition, PartitionKeyVersion,
    ThroughputProperties,
};
use azure_data_cosmos::options::{
    AvailabilityStrategy, BatchOptions, BinaryEncodingOptions, ChangeFeedOptions,
    ChangeFeedStartFrom, ConnectionPoolOptions, ContentResponseOnWrite, CreateContainerOptions,
    ExcludedRegions, ItemReadOptions, ItemWriteOptions, MaxItemCountHint, OperationOptionsBuilder,
    PartitionFailoverOptions, Precondition, QueryOptions, ReadConsistencyStrategy, Region,
};
use azure_data_cosmos::{
    clients::DatabaseClient, feed::FeedRange, AccountEndpoint, AccountReference, CosmosClient,
    CosmosRuntime, CosmosStatus, FeedScope, Query, RoutingStrategy, TransactionalBatch,
};
use azure_data_cosmos_driver::{
    error::status_codes,
    models::{AccountReference as DriverAccountReference, CosmosOperation, DatabaseReference},
    options::OperationOptions,
    CosmosDriverRuntime, DriverOptions,
};
use futures::{FutureExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet, future::Future, num::NonZeroU32, panic::AssertUnwindSafe, time::Duration,
};

fn read_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Asserts every request recorded in `diagnostics` used `expected` transport.
fn assert_transport_kind(diagnostics: &DiagnosticsContext, expected: TransportKind) {
    let requests = diagnostics.requests();
    assert!(
        !requests.is_empty(),
        "expected at least one request in diagnostics"
    );
    for r in requests.iter() {
        // The transport kind is stamped together with the contacted endpoint at
        // request-start, and the status is written onto the same record when the
        // request completes. Requiring a terminal (non-sentinel) status proves we
        // are reading a request that actually received a response over `expected`,
        // not a pre-flight stub.
        assert_ne!(
            r.status().status_code(),
            StatusCode::from(0),
            "expected a completed request, got an uncompleted record for {:?}",
            r.transport_kind()
        );
        assert_eq!(
            r.transport_kind(),
            expected,
            "expected request to {} to use {expected:?}, got {:?}",
            r.endpoint(),
            r.transport_kind()
        );
    }
}

/// Normalizes a Gateway 2.0 endpoint string so it can be parsed by
/// `AccountEndpoint::from_str` (a thin wrapper over `Url::parse`): prepends
/// `https://` and a trailing `/` when missing.
fn normalize_gateway_v2_endpoint(raw: &str) -> String {
    let trimmed = raw.trim();
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    if with_scheme.ends_with('/') {
        with_scheme
    } else {
        format!("{with_scheme}/")
    }
}

/// Returns `Some((endpoint, key))` only when both env vars are set.
///
/// Multi-region tests (`test_category = "gateway_v2_multi_region"`) read the
/// multi-region GW_V2 account; single-region tests read the single-region
/// account. The pair is gated at compile time so the test code stays
/// uniform.
fn live_credentials() -> Option<(String, String)> {
    #[cfg(test_category = "gateway_v2_multi_region")]
    let (endpoint_var, key_var) = (
        "AZURE_COSMOS_GW_V2_MULTI_REGION_ENDPOINT",
        "AZURE_COSMOS_GW_V2_MULTI_REGION_KEY",
    );
    #[cfg(not(test_category = "gateway_v2_multi_region"))]
    let (endpoint_var, key_var) = ("AZURE_COSMOS_GW_V2_ENDPOINT", "AZURE_COSMOS_GW_V2_KEY");

    Some((read_env(endpoint_var)?, read_env(key_var)?))
}

async fn create_seed_item<P, T>(
    container: &azure_data_cosmos::clients::ContainerClient,
    partition_key: P,
    item_id: &str,
    item: &T,
) -> Result<ItemResponse, Box<dyn std::error::Error>>
where
    P: Into<azure_data_cosmos::PartitionKey>,
    T: Serialize,
{
    Ok(container
        .create_item(partition_key, item_id, item, None)
        .await?)
}

/// Build a [`CosmosClient`] against the live Gateway 2.0 account.
///
/// Whether traffic actually flows over Gateway 2.0 is decided by the server
/// (account advertisement + the runtime connectivity probe), so the client
/// simply targets a Gateway 2.0 account endpoint and lets the runtime select
/// the transport.
async fn build_client(
    endpoint: &str,
    key: &str,
) -> Result<CosmosClient, Box<dyn std::error::Error>> {
    build_client_for_region(endpoint, key, Region::EAST_US).await
}

async fn build_client_with_gateway_v2_disabled(
    endpoint: &str,
    key: &str,
    gateway_v2_disabled: bool,
) -> Result<CosmosClient, Box<dyn std::error::Error>> {
    let pool = ConnectionPoolOptions::builder()
        .with_gateway_v2_disabled(gateway_v2_disabled)
        .build()?;
    let runtime = CosmosRuntime::builder()
        .with_connection_pool(pool)
        .build()
        .await?;
    let endpoint: AccountEndpoint = normalize_gateway_v2_endpoint(endpoint).parse()?;
    let account_ref =
        AccountReference::with_authentication_key(endpoint, Secret::from(key.to_string()));
    Ok(CosmosClient::builder()
        .with_runtime(runtime)
        .build(account_ref, RoutingStrategy::ProximityTo(Region::EAST_US))
        .await?)
}

/// Like [`build_client`] but pins proximity routing to `region` so reads are
/// served from that region's replica when the account advertises it. Used by
/// the multi-region usability test to prove a collection is reachable over
/// Gateway 2.0 from every advertised read region, not just the default one.
async fn build_client_for_region(
    endpoint: &str,
    key: &str,
    region: Region,
) -> Result<CosmosClient, Box<dyn std::error::Error>> {
    let endpoint: AccountEndpoint = normalize_gateway_v2_endpoint(endpoint).parse()?;
    let account_ref =
        AccountReference::with_authentication_key(endpoint, Secret::from(key.to_string()));
    let client = CosmosClient::builder()
        .build(account_ref, RoutingStrategy::ProximityTo(region))
        .await?;
    Ok(client)
}

/// Like [`build_client`] but enables Cosmos **binary JSON** encoding at the
/// client level.
///
/// With this on, each operation transcodes its item body to binary and
/// advertises `x-ms-cosmos-supported-serialization-formats`; on Gateway 2.0 that
/// header rides as the RNTBD `SupportedSerializationFormats` (`0x00C4`, `Byte`)
/// token, so these tests prove the negotiation works over the thin client.
async fn build_client_with_binary_encoding(
    endpoint: &str,
    key: &str,
) -> Result<CosmosClient, Box<dyn std::error::Error>> {
    let endpoint: AccountEndpoint = normalize_gateway_v2_endpoint(endpoint).parse()?;
    let account_ref =
        AccountReference::with_authentication_key(endpoint, Secret::from(key.to_string()));
    let client = CosmosClient::builder()
        .with_binary_encoding_options(BinaryEncodingOptions::new().with_enabled(true))
        .build(account_ref, RoutingStrategy::ProximityTo(Region::EAST_US))
        .await?;
    Ok(client)
}

/// Like [`build_client_with_binary_encoding`] but explicitly **disables** binary
/// encoding. Set explicitly because the resolved default is binary-on.
async fn build_client_with_binary_disabled(
    endpoint: &str,
    key: &str,
) -> Result<CosmosClient, Box<dyn std::error::Error>> {
    let endpoint: AccountEndpoint = normalize_gateway_v2_endpoint(endpoint).parse()?;
    let account_ref =
        AccountReference::with_authentication_key(endpoint, Secret::from(key.to_string()));
    let client = CosmosClient::builder()
        .with_binary_encoding_options(BinaryEncodingOptions::new().with_enabled(false))
        .build(account_ref, RoutingStrategy::ProximityTo(Region::EAST_US))
        .await?;
    Ok(client)
}

/// Like [`build_client`] but disables the per-partition circuit breaker (PPCB)
/// at the client level.
///
/// On a standard Session account (no `enable_per_partition_failover_behavior`
/// server property, as provisioned for these tests) this leaves both PPCB and
/// PPAF off. In that configuration the *only* reason the driver pre-resolves
/// the target partition key range id is that the client may route over Gateway
/// 2.0 — mirroring .NET's `ThinClientStoreModel::ShouldResolvePartitionKeyRange()
/// => true`. This reproduces the residual condition where a stale multi-range
/// composite session token would otherwise be sent on a single-partition
/// request and rejected by the thin-client backend with HTTP 400.
async fn build_client_ppcb_disabled(
    endpoint: &str,
    key: &str,
) -> Result<CosmosClient, Box<dyn std::error::Error>> {
    let endpoint: AccountEndpoint = normalize_gateway_v2_endpoint(endpoint).parse()?;
    let account_ref =
        AccountReference::with_authentication_key(endpoint, Secret::from(key.to_string()));
    let failover_options = PartitionFailoverOptions::builder()
        .with_circuit_breaker_enabled(false)
        .build()?;
    let client = CosmosClient::builder()
        .with_partition_failover_options(failover_options)
        .build(account_ref, RoutingStrategy::ProximityTo(Region::EAST_US))
        .await?;
    Ok(client)
}

/// Resolves a container client and proves that every readable region can serve
/// a data-plane query, retrying past the transient windows that follow a fresh
/// `create_container` on Gateway 2.0 accounts:
///
/// - `404 / 1013 CollectionCreateInProgress` while the service finishes
///   provisioning the collection, and
/// - `404 / 1003 OwnerResourceNotFound` while the metadata path's routing
///   caches catch up so the freshly-created collection becomes resolvable.
///
/// Metadata readiness (`container_client(..)` + container `read`) is followed
/// by a regional data-plane barrier. The barrier mirrors the Java test
/// infrastructure: it excludes every non-target readable region and drains an
/// empty `SELECT TOP 1` page until each regional collection-key and routing
/// cache recognizes the new container.
async fn wait_for_container_ready(
    client: &CosmosClient,
    db_client: &azure_data_cosmos::clients::DatabaseClient,
    container_name: &str,
) -> Result<azure_data_cosmos::clients::ContainerClient, Box<dyn std::error::Error>> {
    let container = wait_for_container_metadata_ready(db_client, container_name).await?;
    wait_for_container_data_plane_ready_in_regions(client, &container).await?;
    Ok(container)
}

async fn wait_for_container_metadata_ready(
    db_client: &azure_data_cosmos::clients::DatabaseClient,
    container_name: &str,
) -> Result<azure_data_cosmos::clients::ContainerClient, Box<dyn std::error::Error>> {
    const MAX_ATTEMPTS: u32 = 120;
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

    // A freshly-created collection is still "becoming ready" when the service
    // reports `404 / 1013 CollectionCreateInProgress` (create not finished) or
    // the metadata path reports `404 / 1003 OwnerResourceNotFound` (routing
    // caches not yet propagated). Both are transient; anything else is fatal.
    fn is_transient_not_ready(status: &azure_data_cosmos::CosmosStatus) -> bool {
        status.status_code() == StatusCode::NotFound
            && matches!(
                status.sub_status(),
                Some(
                    azure_data_cosmos_driver::error::status_codes::substatus::COLLECTION_CREATE_IN_PROGRESS
                        | azure_data_cosmos_driver::error::status_codes::substatus::OWNER_RESOURCE_NOT_FOUND
                )
            )
    }

    async fn probe_ready(
        db_client: &azure_data_cosmos::clients::DatabaseClient,
        container_name: &str,
    ) -> azure_data_cosmos::Result<azure_data_cosmos::clients::ContainerClient> {
        let container_client = db_client.container_client(container_name, None).await?;
        container_client.read(None).await?;
        Ok(container_client)
    }

    for attempt in 0..MAX_ATTEMPTS {
        let last_err: Box<dyn std::error::Error> =
            match probe_ready(db_client, container_name).await {
                Ok(container_client) => return Ok(container_client),
                Err(e) if is_transient_not_ready(&e.status()) => Box::new(e),
                Err(e) => return Err(Box::new(e)),
            };

        if attempt + 1 == MAX_ATTEMPTS {
            return Err(format!(
                "container '{container_name}' did not become ready after {MAX_ATTEMPTS} polls (last error: {last_err})"
            )
            .into());
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    unreachable!("loop above always returns on the final iteration");
}

fn is_retryable_data_plane_readiness_failure(status: &CosmosStatus, message: &str) -> bool {
    match status.status_code() {
        StatusCode::Unauthorized => message.contains("MAC signature"),
        StatusCode::RequestTimeout
        | StatusCode::TooManyRequests
        | StatusCode::InternalServerError
        | StatusCode::ServiceUnavailable
        | StatusCode::Gone => true,
        StatusCode::NotFound => matches!(
            status.sub_status().map(|sub_status| sub_status.value()),
            None | Some(0 | 1003 | 1013 | 1024)
        ),
        StatusCode::BadRequest => {
            status.sub_status().map(|sub_status| sub_status.value()) == Some(13002)
                || message.contains("collection rid")
                || message.contains("collection resource id")
        }
        _ => false,
    }
}

async fn probe_container_data_plane(
    container: &azure_data_cosmos::clients::ContainerClient,
    options: QueryOptions,
) -> azure_data_cosmos::Result<()> {
    let mut pages = container
        .query_items::<serde_json::Value>(
            Query::from("SELECT TOP 1 c.id FROM c"),
            FeedScope::full_container(),
            Some(options),
        )
        .await?
        .into_pages();
    if let Some(page) = pages.next().await {
        page?;
    }
    Ok(())
}

/// Proves that a newly-created container is usable through every readable
/// regional data-plane endpoint before returning it to a test.
async fn wait_for_container_data_plane_ready_in_regions(
    client: &CosmosClient,
    container: &azure_data_cosmos::clients::ContainerClient,
) -> Result<(), Box<dyn std::error::Error>> {
    const READINESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);
    const ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
    const MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(5);
    const REQUIRED_CONSECUTIVE_SUCCESSES: u32 = 2;

    let (_, readable_regions) = client
        .cached_account_regions_for_testing()
        .await
        .ok_or("initialized Gateway 2.0 client must cache account topology")?;
    if readable_regions.is_empty() {
        return Err("Gateway 2.0 account must expose at least one readable region".into());
    }

    for target_region in &readable_regions {
        let deadline = tokio::time::Instant::now() + READINESS_TIMEOUT;
        let excluded_regions = readable_regions
            .iter()
            .filter(|region| *region != target_region)
            .cloned()
            .collect::<ExcludedRegions>();
        let operation = OperationOptionsBuilder::new()
            .with_excluded_regions(excluded_regions)
            .build();
        let options = QueryOptions::default().with_operation_options(operation);
        let mut backoff = std::time::Duration::from_millis(100);
        let mut attempt = 1_u32;
        let mut consecutive_successes = 0_u32;

        loop {
            let attempt_deadline = deadline.min(tokio::time::Instant::now() + ATTEMPT_TIMEOUT);
            match tokio::time::timeout_at(
                attempt_deadline,
                probe_container_data_plane(container, options.clone()),
            )
            .await
            {
                Ok(Ok(())) => {
                    consecutive_successes += 1;
                    if consecutive_successes >= REQUIRED_CONSECUTIVE_SUCCESSES {
                        break;
                    }
                    backoff = std::time::Duration::from_millis(100);
                }
                Ok(Err(error))
                    if is_retryable_data_plane_readiness_failure(
                        &error.status(),
                        &error.to_string(),
                    ) && tokio::time::Instant::now() < deadline =>
                {
                    consecutive_successes = 0;
                    eprintln!(
                        "container data-plane readiness probe for region '{}' failed on attempt {attempt}; retrying after {backoff:?}: {error}",
                        target_region.as_str()
                    );
                }
                Ok(Err(error)) => {
                    return Err(format!(
                        "container data-plane readiness probe for region '{}' failed: {error}",
                        target_region.as_str()
                    )
                    .into());
                }
                Err(_) if tokio::time::Instant::now() < deadline => {
                    consecutive_successes = 0;
                    eprintln!(
                        "container data-plane readiness probe for region '{}' timed out on attempt {attempt}; retrying after {backoff:?}",
                        target_region.as_str()
                    );
                }
                Err(_) => {
                    return Err(format!(
                        "container data-plane readiness probe for region '{}' exceeded {READINESS_TIMEOUT:?}",
                        target_region.as_str()
                    )
                    .into());
                }
            }

            tokio::time::sleep_until(deadline.min(tokio::time::Instant::now() + backoff)).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
            attempt += 1;
        }
    }
    Ok(())
}

/// Retries `run` past the residual `404 / 1003 OwnerResourceNotFound` window
/// that a query can still observe while resolving partition-key-range routing.
/// `run` must be safe to call repeatedly from scratch (e.g. a read-only query
/// drain).
async fn retry_query_owner_not_found<T, F, Fut>(mut run: F) -> Result<T, Box<dyn std::error::Error>>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, Box<dyn std::error::Error>>>,
{
    const MAX_ATTEMPTS: u32 = 10;
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

    fn is_owner_resource_not_found(e: &(dyn std::error::Error + 'static)) -> bool {
        e.downcast_ref::<azure_data_cosmos::CosmosError>()
            .is_some_and(|ce| {
                ce.status().status_code() == StatusCode::NotFound
                    && ce.status().sub_status() == Some(azure_data_cosmos_driver::error::status_codes::substatus::OWNER_RESOURCE_NOT_FOUND)
            })
    }

    for attempt in 0..MAX_ATTEMPTS {
        match run().await {
            Ok(value) => return Ok(value),
            Err(e) if attempt + 1 < MAX_ATTEMPTS && is_owner_resource_not_found(e.as_ref()) => {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("loop above always returns on the final iteration");
}

#[test]
fn data_plane_readiness_retries_only_propagation_unauthorized() {
    let unauthorized = CosmosStatus::new(StatusCode::Unauthorized);
    assert!(is_retryable_data_plane_readiness_failure(
        &unauthorized,
        "The MAC signature found in the HTTP request is not the same as the computed signature"
    ));
    assert!(!is_retryable_data_plane_readiness_failure(
        &unauthorized,
        "The input authorization token can't serve the request"
    ));
}

/// Provisions a fresh database + container scoped to the test invocation and
/// returns the database name (so the caller can drop it) and a container
/// client to drive operations against.
async fn provision_database_and_container(
    client: &CosmosClient,
) -> Result<(String, azure_data_cosmos::clients::ContainerClient), Box<dyn std::error::Error>> {
    let unique = azure_core::Uuid::new_v4();
    let db_name = format!("gw_v2-test-db-{unique}");
    let container_name = format!("gw_v2-test-container-{unique}");

    if let Err(error) = client.create_database(&db_name, None).await {
        if error.status().status_code() != StatusCode::Conflict {
            return Err(error.into());
        }
    }
    let db_client = client.database_client(&db_name);

    let pk_def: PartitionKeyDefinition = "/pk".into();
    let properties = ContainerProperties::new(container_name.clone(), pk_def);
    if let Err(error) = db_client.create_container(properties, None).await {
        if error.status().status_code() != StatusCode::Conflict {
            return Err(error.into());
        }
    }
    let container_client = wait_for_container_ready(client, &db_client, &container_name).await?;

    let body = container_client.read(None).await?.into_body().single()?;
    let raw: serde_json::Value = serde_json::from_slice(&body)?;
    assert_eq!(
        raw["partitionKey"]["version"], 2,
        "the service must return an explicit version for a V2 container"
    );
    let properties: ContainerProperties = serde_json::from_slice(&body)?;
    assert_eq!(
        properties.partition_key.version(),
        PartitionKeyVersion::V2,
        "an explicit V2 service response must deserialize as V2"
    );

    Ok((db_name, container_client))
}

/// Like [`provision_database_and_container`] but provisions a legacy
/// **partition key version 1** container by intentionally omitting `version`;
/// the service interprets a version-less create payload as V1.
///
/// V1 containers are the ones that exposed the version-default bug: on read-back
/// the service omits the `version` field for legacy V1 containers, and Gateway
/// 2.0 computes the effective partition key client-side, so a V1 container
/// mis-detected as V2 produced a V2 EPK the proxy could not route.
async fn provision_v1_container(
    client: &CosmosClient,
    endpoint: &str,
    key: &str,
    db_name: &str,
) -> Result<azure_data_cosmos::clients::ContainerClient, Box<dyn std::error::Error>> {
    let unique = azure_core::Uuid::new_v4();
    let container_name = format!("gw_v2-test-v1-container-{unique}");
    let db_client = client.database_client(db_name);

    let account = DriverAccountReference::with_account_key(
        normalize_gateway_v2_endpoint(endpoint).parse::<url::Url>()?,
        key.to_string(),
    );
    let runtime = CosmosDriverRuntime::builder().build().await?;
    let driver = runtime
        .create_driver(DriverOptions::builder(account.clone()).build())
        .await?;
    let database = DatabaseReference::from_name(account, db_name.to_string());
    let body =
        format!(r#"{{"id":"{container_name}","partitionKey":{{"paths":["/pk"],"kind":"Hash"}}}}"#);
    let response = driver
        .execute_singleton_operation(
            CosmosOperation::create_container(database).with_body(body.into_bytes()),
            OperationOptions::default(),
        )
        .await?;
    if !response.status().is_success() {
        return Err(format!(
            "failed to create version-less V1 container: {}",
            response.status()
        )
        .into());
    }
    let container_client = wait_for_container_ready(client, &db_client, &container_name).await?;

    let body = container_client.read(None).await?.into_body().single()?;
    let raw: serde_json::Value = serde_json::from_slice(&body)?;
    assert!(
        raw["partitionKey"].get("version").is_none(),
        "the service must omit partitionKey.version when reading a V1 container"
    );
    let properties: ContainerProperties = serde_json::from_slice(&body)?;
    assert_eq!(
        properties.partition_key.version(),
        PartitionKeyVersion::V1,
        "a version-less service response must deserialize as V1"
    );

    Ok(container_client)
}

async fn drop_database(client: &CosmosClient, db_name: &str) {
    let db_client = client.database_client(db_name);
    let _ = db_client.delete(None).await;
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Clone)]
struct GwV2TestItem {
    id: String,
    pk: String,
    /// Serialized as `sortValue`: `value` is a reserved word in Cosmos SQL, so
    /// `ORDER BY c.value` fails query-plan generation with `400`/`13013`.
    #[serde(rename = "sortValue")]
    value: i64,
    label: String,
}

/// A rich, deeply-nested reddit-style document spanning every JSON value shape
/// the binary encoder must round-trip: nested objects, arrays of objects and
/// scalars, empty arrays, signed / unsigned / floating-point numbers, booleans,
/// explicit `null`s (via `None`), and multi-byte Unicode.
///
/// Floating-point fields use exactly-representable values so bit-exact
/// `PartialEq` is not at the mercy of decimal rounding.
#[derive(Debug, Deserialize, Serialize, PartialEq, Clone)]
struct RichBinaryDoc {
    id: String,
    pk: String,
    title: String,
    score: i64,
    #[serde(rename = "upvoteRatio")]
    upvote_ratio: f64,
    #[serde(rename = "createdUtc")]
    created_utc: u64,
    #[serde(rename = "over18")]
    over_18: bool,
    edited: bool,
    /// Serializes to an explicit JSON `null` when absent.
    #[serde(rename = "removedBy")]
    removed_by: Option<String>,
    tags: Vec<String>,
    scores: Vec<i64>,
    author: RichAuthor,
    comments: Vec<RichComment>,
    media: Option<RichMedia>,
    #[serde(rename = "emptyList")]
    empty_list: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Clone)]
struct RichAuthor {
    name: String,
    karma: i64,
    verified: bool,
    #[serde(rename = "flairText")]
    flair_text: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Clone)]
struct RichComment {
    id: String,
    body: String,
    score: i64,
    replies: Vec<RichComment>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Clone)]
struct RichMedia {
    kind: String,
    width: u32,
    height: u32,
    #[serde(rename = "durationSeconds")]
    duration_seconds: f64,
}

/// Builds one realistic, nested [`RichBinaryDoc`] for the given id/partition.
fn sample_rich_document(id: &str, pk: &str) -> RichBinaryDoc {
    RichBinaryDoc {
        id: id.to_string(),
        pk: pk.to_string(),
        title: "café ☃ — Rust ⇄ Cosmos binary JSON round-trip 🎉".into(),
        score: 15234,
        upvote_ratio: 0.875,
        created_utc: 1_700_000_000,
        over_18: false,
        edited: true,
        removed_by: None,
        tags: vec!["rust".into(), "cosmos".into(), "binary".into()],
        scores: vec![-3, 0, 7, 42, 1024],
        author: RichAuthor {
            name: "u/binaryフレンド".into(),
            karma: 98765,
            verified: true,
            flair_text: Some("SDK maintainer".into()),
        },
        comments: vec![
            RichComment {
                id: "c1".into(),
                body: "first! नमस्ते".into(),
                score: 12,
                replies: vec![RichComment {
                    id: "c1.1".into(),
                    body: "nested reply".into(),
                    score: -1,
                    replies: vec![],
                }],
            },
            RichComment {
                id: "c2".into(),
                body: "no replies here".into(),
                score: 0,
                replies: vec![],
            },
        ],
        media: Some(RichMedia {
            kind: "video".into(),
            width: 1920,
            height: 1080,
            duration_seconds: 30.5,
        }),
        empty_list: vec![],
    }
}

/// Point-reads `item_id` (partition `pk`) through a client whose proximity
/// routing is pinned to `region`, retrying past the brief cross-region
/// replication / `404 NotFound` window that can follow a write on a
/// multi-region account. Asserts the read is served over Gateway 2.0 and
/// returns the matching item unchanged.
async fn assert_item_readable_from_region(
    endpoint: &str,
    key: &str,
    region: Region,
    db_name: &str,
    container_name: &str,
    expected: &GwV2TestItem,
) -> Result<(), Box<dyn std::error::Error>> {
    const MAX_ATTEMPTS: u32 = 40;
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

    let client = build_client_for_region(endpoint, key, region.clone()).await?;
    let db_client = client.database_client(db_name);

    for attempt in 0..MAX_ATTEMPTS {
        let container = match db_client.container_client(container_name, None).await {
            Ok(container) => container,
            Err(e)
                if (read_replication_pending(e.status())
                    || (e.status().status_code() == StatusCode::BadRequest
                        && e.status()
                            .sub_status()
                            .is_some_and(|sub_status| sub_status.value() == 13002)))
                    && attempt + 1 < MAX_ATTEMPTS =>
            {
                tokio::time::sleep(POLL_INTERVAL).await;
                continue;
            }
            Err(e) => {
                return Err(
                    format!("container resolution from region {region:?} failed: {e}").into(),
                );
            }
        };

        match container.read_item(&expected.pk, &expected.id, None).await {
            Ok(read_resp) => {
                assert_transport_kind(&read_resp.diagnostics(), TransportKind::GatewayV2);
                let read_item: GwV2TestItem = read_resp.into_model()?;
                assert_eq!(
                    &read_item, expected,
                    "item read from region {region:?} must match what was written",
                );
                return Ok(());
            }
            Err(e)
                if (read_replication_pending(e.status())
                    || (e.status().status_code() == StatusCode::BadRequest
                        && e.status()
                            .sub_status()
                            .is_some_and(|sub_status| sub_status.value() == 13002)))
                    && attempt + 1 < MAX_ATTEMPTS =>
            {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            Err(e) => {
                return Err(format!("point read from region {region:?} failed: {e}").into());
            }
        }
    }
    unreachable!("loop above always returns on the final iteration");
}

/// Drives a point CRUD round-trip (create → read → replace → delete) against
/// the live Gateway 2.0 account.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_point_crud_round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_container(&client).await?;

    let pk_value = format!("pk-{}", azure_core::Uuid::new_v4());
    let item_id = format!("item-{}", azure_core::Uuid::new_v4());
    let mut item = GwV2TestItem {
        id: item_id.clone(),
        pk: pk_value.clone(),
        value: 1,
        label: "initial".into(),
    };

    let create_resp = create_seed_item(&container, &pk_value, &item_id, &item).await?;
    assert_transport_kind(&create_resp.diagnostics(), TransportKind::GatewayV2);
    assert!(!create_resp.diagnostics().activity_id().as_str().is_empty());
    assert!(create_resp.diagnostics().duration() > std::time::Duration::ZERO);

    let read_resp = container.read_item(&pk_value, &item_id, None).await?;
    assert_transport_kind(&read_resp.diagnostics(), TransportKind::GatewayV2);
    assert!(!read_resp.diagnostics().activity_id().as_str().is_empty());
    let read_item: GwV2TestItem = read_resp.into_model()?;
    assert_eq!(read_item, item);

    item.value = 2;
    item.label = "updated".into();
    let replace_resp = container
        .replace_item(&pk_value, &item_id, &item, None)
        .await?;
    assert_transport_kind(&replace_resp.diagnostics(), TransportKind::GatewayV2);
    assert!(!replace_resp.diagnostics().activity_id().as_str().is_empty());

    let delete_resp = container.delete_item(&pk_value, &item_id, None).await?;
    assert_transport_kind(&delete_resp.diagnostics(), TransportKind::GatewayV2);
    assert!(!delete_resp.diagnostics().activity_id().as_str().is_empty());

    drop_database(&client, &db_name).await;
    Ok(())
}

/// Verifies incremental change feed carries `A-IM` through RNTBD and executes
/// on Gateway V2. AllVersionsAndDeletes remains covered by its Gateway V1
/// eligibility test because that mode is not supported by Gateway V2.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_incremental_change_feed() -> Result<(), Box<dyn std::error::Error>> {
    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_container(&client).await?;
    let result = AssertUnwindSafe(async {
        let pk = format!("pk-{}", azure_core::Uuid::new_v4());
        let item = GwV2TestItem {
            id: format!("item-{}", azure_core::Uuid::new_v4()),
            pk: pk.clone(),
            value: 1,
            label: "change-feed".into(),
        };
        create_seed_item(&container, &pk, &item.id, &item).await?;

        let page = retry_query_owner_not_found(|| async {
            let mut pages = container
                .query_change_feed::<GwV2TestItem>(
                    FeedScope::partition(pk.clone()),
                    ChangeFeedStartFrom::Beginning,
                    None,
                )
                .await?;
            Ok(pages
                .next()
                .await
                .expect("incremental change feed must return a page")?)
        })
        .await?;
        assert_transport_kind(&page.diagnostics(), TransportKind::GatewayV2);
        assert!(
            page.items()
                .iter()
                .any(|change| change.current() == Some(&item)),
            "incremental change feed must contain the created item"
        );
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .catch_unwind()
    .await;

    drop_database(&client, &db_name).await;
    match result {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Verifies prefix fan-out and checkpoint/resume over actual Gateway V2 requests.
///
/// Set `AZURE_COSMOS_GW_V2_ENDPOINT`, `AZURE_COSMOS_GW_V2_KEY`,
/// `AZURE_COSMOS_GW_V2_PREFIX_DATABASE`,
/// `AZURE_COSMOS_GW_V2_PREFIX_CONTAINER`, and `AZURE_COSMOS_GW_V2_PREFIX_TENANT`.
/// The existing MultiHash container must use `/tenant`, `/user`, `/device`, with
/// the selected tenant overlapping at least two physical ranges and no concurrent
/// writes to that tenant. Multiple physical ranges alone are insufficient.
/// The test reuses the existing topology without changing throughput or triggering
/// a split. See `sdk/cosmos/eng/pipelines/README.md` for fixture setup and execution.
#[tokio::test]
#[cfg_attr(
    not(test_category = "gateway_v2_prefix"),
    ignore = "requires test_category 'gateway_v2_prefix' and an existing multi-range prefix fixture"
)]
async fn gateway_v2_prefix_change_feed_across_physical_ranges(
) -> Result<(), Box<dyn std::error::Error>> {
    use azure_data_cosmos::feed::{ContinuationToken, FeedRange};

    #[derive(Debug, Serialize, Deserialize)]
    struct PrefixItem {
        id: String,
        tenant: String,
        user: String,
        device: String,
    }

    impl PrefixItem {
        fn partition_key(&self) -> azure_data_cosmos::PartitionKey {
            (&self.tenant, &self.user, &self.device).into()
        }
    }

    let (endpoint, key) = live_credentials().ok_or("Gateway V2 credentials are required")?;
    let database = read_env("AZURE_COSMOS_GW_V2_PREFIX_DATABASE")
        .ok_or("AZURE_COSMOS_GW_V2_PREFIX_DATABASE is required")?;
    let container_name = read_env("AZURE_COSMOS_GW_V2_PREFIX_CONTAINER")
        .ok_or("AZURE_COSMOS_GW_V2_PREFIX_CONTAINER is required")?;
    let tenant = read_env("AZURE_COSMOS_GW_V2_PREFIX_TENANT")
        .ok_or("AZURE_COSMOS_GW_V2_PREFIX_TENANT is required")?;
    let client = build_client(&endpoint, &key).await?;
    let container = client
        .database_client(database)
        .container_client(container_name, None)
        .await?;
    let body = container.read(None).await?.into_body().single()?;
    let properties: ContainerProperties = serde_json::from_slice(&body)?;
    if properties.partition_key != PartitionKeyDefinition::from(("/tenant", "/user", "/device")) {
        return Err("prefix fixture must use MultiHash V2 paths /tenant, /user, /device".into());
    }
    let prefix = FeedRange::for_partition(tenant.clone().into(), &properties.partition_key);
    let ranges: Vec<_> = container
        .read_feed_ranges(None)
        .await?
        .into_iter()
        .filter(|range| range.overlaps(&prefix))
        .collect();
    if ranges.len() < 2 {
        return Err(format!(
            "prefix fixture must overlap at least two physical ranges; found {}",
            ranges.len()
        )
        .into());
    }

    let run = azure_core::Uuid::new_v4();
    let mut items = Vec::new();
    let mut seeded_ranges = BTreeSet::new();
    for candidate in 0..1024 {
        let item = PrefixItem {
            id: format!("prefix-{run}-{candidate}"),
            tenant: tenant.clone(),
            user: format!("user-{candidate}"),
            device: "change-feed".into(),
        };
        let point = FeedRange::for_partition(item.partition_key(), &properties.partition_key);
        let index = ranges
            .iter()
            .position(|range| {
                range.min_inclusive() <= point.min_inclusive()
                    && point.min_inclusive() < range.max_exclusive()
            })
            .ok_or("full key did not map to an overlapping physical range")?;
        if seeded_ranges.insert(index) {
            items.push(item);
        }
        if items.len() == 2 {
            break;
        }
    }
    if items.len() != 2 {
        return Err("1024 candidate keys did not span two physical ranges; choose a tenant whose prefix spans physical ranges".into());
    }
    items.push(PrefixItem {
        id: format!("outside-{run}"),
        tenant: format!("outside-{run}"),
        user: "outside".into(),
        device: "change-feed".into(),
    });
    let scope = FeedScope::partition(tenant);
    let options = ChangeFeedOptions::default()
        .with_max_item_count(MaxItemCountHint::Limit(NonZeroU32::new(1).unwrap()));
    let mut created = Vec::new();
    let result = AssertUnwindSafe(tokio::time::timeout(
        std::time::Duration::from_secs(180),
        async {
            let mut pages = container
                .query_change_feed::<PrefixItem>(
                    scope.clone(),
                    ChangeFeedStartFrom::Now,
                    Some(options.clone()),
                )
                .await?;
            // Pin every leaf before seeding so earlier fixture history is excluded.
            for _ in 0..ranges.len() {
                let page = pages.next().await.ok_or("prefix change feed ended")??;
                assert_transport_kind(&page.diagnostics(), TransportKind::GatewayV2);
                if !page.items().is_empty() {
                    return Err("prefix fixture received concurrent writes before seeding".into());
                }
            }
            let mut token = pages.to_continuation_token()?;
            drop(pages);
            for (index, item) in items.iter().enumerate() {
                create_seed_item(&container, item.partition_key(), &item.id, item).await?;
                created.push(index);
            }
            let expected: BTreeSet<_> = items[..2].iter().map(|item| item.id.clone()).collect();
            let mut received = BTreeSet::new();
            let mut idle = 0;
            for _ in 0..(ranges.len() * 2 + 100) {
                let mut pages = container
                    .query_change_feed::<PrefixItem>(
                        scope.clone(),
                        ChangeFeedStartFrom::Beginning,
                        Some(options.clone().with_continuation_token(
                            ContinuationToken::from_string(token.as_str().to_owned()),
                        )),
                    )
                    .await?;
                let page = pages.next().await.ok_or("prefix change feed ended")??;
                assert_transport_kind(&page.diagnostics(), TransportKind::GatewayV2);
                token = pages.to_continuation_token()?;
                if page.items().is_empty() {
                    idle += 1;
                } else {
                    idle = 0;
                    for change in page.items() {
                        let item = change.current().ok_or("create has no current item")?;
                        if !expected.contains(&item.id) {
                            return Err(format!(
                                "prefix feed returned unexpected item {}",
                                item.id
                            )
                            .into());
                        }
                        if !received.insert(item.id.clone()) {
                            return Err(format!("prefix feed replayed item {}", item.id).into());
                        }
                    }
                }
                if idle >= ranges.len() * 2 {
                    if received != expected {
                        return Err(format!(
                            "prefix feed expected {expected:?}, received {received:?}"
                        )
                        .into());
                    }
                    return Ok::<_, Box<dyn std::error::Error>>(());
                }
            }
            Err("prefix feed did not reach a bounded idle state".into())
        },
    ))
    .catch_unwind()
    .await;

    let mut cleanup_errors = Vec::new();
    for index in created {
        let item = &items[index];
        if let Err(error) = container
            .delete_item(item.partition_key(), &item.id, None)
            .await
        {
            eprintln!("prefix fixture item cleanup failed: {error}");
            cleanup_errors.push(error.to_string());
        }
    }
    let outcome = match result {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(error)) => Err(error.into()),
        Err(panic) => std::panic::resume_unwind(panic),
    };
    if !cleanup_errors.is_empty() {
        return Err(format!(
            "prefix test outcome: {outcome:?}; cleanup errors: {cleanup_errors:?}"
        )
        .into());
    }
    outcome
}

/// Point CRUD round-trip (create → read → replace → read → delete) over Gateway
/// 2.0 with **binary encoding enabled**.
///
/// End-to-end proof of the fix: the client advertises
/// `x-ms-cosmos-supported-serialization-formats`, Gateway 2.0 forwards it as the
/// RNTBD `SupportedSerializationFormats` (`0x00C4`, `Byte`) token, and the
/// service replies in binary. Each read decoding back to what was written shows
/// both the binary request and response legs survive the thin-client hop.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_binary_encoding_point_crud_round_trip(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client_with_binary_encoding(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_container(&client).await?;

    let pk_value = format!("pk-{}", azure_core::Uuid::new_v4());
    let item_id = format!("item-{}", azure_core::Uuid::new_v4());
    let mut item = GwV2TestItem {
        id: item_id.clone(),
        pk: pk_value.clone(),
        value: 1,
        label: "initial".into(),
    };

    let create_resp = create_seed_item(&container, &pk_value, &item_id, &item).await?;
    assert_transport_kind(&create_resp.diagnostics(), TransportKind::GatewayV2);

    let read_resp = container.read_item(&pk_value, &item_id, None).await?;
    assert_transport_kind(&read_resp.diagnostics(), TransportKind::GatewayV2);
    let read_item: GwV2TestItem = read_resp.into_model()?;
    assert_eq!(
        read_item, item,
        "a binary-negotiated read over Gateway 2.0 must decode back to the written item",
    );

    item.value = 2;
    item.label = "updated".into();
    let replace_resp = container
        .replace_item(&pk_value, &item_id, &item, None)
        .await?;
    assert_transport_kind(&replace_resp.diagnostics(), TransportKind::GatewayV2);

    // Read again to prove the replaced (binary-encoded) body round-trips too.
    let reread_resp = container.read_item(&pk_value, &item_id, None).await?;
    assert_transport_kind(&reread_resp.diagnostics(), TransportKind::GatewayV2);
    let reread_item: GwV2TestItem = reread_resp.into_model()?;
    assert_eq!(
        reread_item, item,
        "the replaced item must decode back unchanged under binary encoding",
    );

    let delete_resp = container.delete_item(&pk_value, &item_id, None).await?;
    assert_transport_kind(&delete_resp.diagnostics(), TransportKind::GatewayV2);

    drop_database(&client, &db_name).await;
    Ok(())
}

/// A `SELECT *` query over Gateway 2.0 with **binary encoding enabled** must
/// return every seeded item, decoded correctly.
///
/// Queries advertise a `JsonText,CosmosBinary` accept-list, so the feed returns
/// binary. Exercises the query leg: the same `0x00C4` token rides the request
/// and the binary feed decodes item-by-item back to the typed model.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_binary_encoding_query_round_trip() -> Result<(), Box<dyn std::error::Error>>
{
    use std::collections::HashSet;

    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client_with_binary_encoding(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_container(&client).await?;

    // A single logical partition keeps the query deterministic.
    let pk_value = format!("pk-{}", azure_core::Uuid::new_v4());
    let total_items: usize = 8;
    let mut expected_ids: HashSet<String> = HashSet::new();
    for i in 0..total_items {
        let id = format!("bin-q-item-{i:02}");
        let item = GwV2TestItem {
            id: id.clone(),
            pk: pk_value.clone(),
            value: i as i64,
            label: format!("row-{i}"),
        };
        create_seed_item(&container, &pk_value, &id, &item).await?;
        expected_ids.insert(id);
    }

    let seen_ids = retry_query_owner_not_found(|| async {
        let query = Query::from("SELECT * FROM c");
        let mut pages = container
            .query_items::<GwV2TestItem>(query, FeedScope::partition(pk_value.clone()), None)
            .await?
            .into_pages();

        let mut seen_ids: HashSet<String> = HashSet::new();
        while let Some(page) = pages.next().await {
            let page = page?;
            assert!(
                !page.diagnostics().activity_id().as_str().is_empty(),
                "every binary-negotiated Gateway 2.0 query page must surface an activity-id",
            );
            for item in page.items() {
                assert!(
                    seen_ids.insert(item.id.clone()),
                    "binary query returned item {} twice",
                    item.id,
                );
                // Each item's label must match its value, proving a correct decode.
                assert_eq!(
                    item.label,
                    format!("row-{}", item.value),
                    "binary-decoded item {} has mismatched fields",
                    item.id,
                );
            }
        }
        Ok(seen_ids)
    })
    .await?;

    assert_eq!(
        seen_ids, expected_ids,
        "a binary-negotiated query over Gateway 2.0 must return every seeded item exactly once",
    );

    drop_database(&client, &db_name).await;
    Ok(())
}

/// Writes a **rich, deeply-nested** document (see [`RichBinaryDoc`]) over
/// Gateway 2.0 with binary encoding enabled, then reads it back and asserts it
/// is byte-for-byte equal.
///
/// Where the point-CRUD test proves negotiation survives the hop, this proves
/// the binary **codec** preserves the full JSON type spectrum across a real
/// encode → thin-client wire → decode round-trip against a live account.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_binary_encoding_rich_document_round_trip(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client_with_binary_encoding(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_container(&client).await?;

    let pk_value = format!("pk-{}", azure_core::Uuid::new_v4());
    let item_id = format!("rich-{}", azure_core::Uuid::new_v4());
    let doc = sample_rich_document(&item_id, &pk_value);

    let create_resp = create_seed_item(&container, &pk_value, &item_id, &doc).await?;
    assert_transport_kind(&create_resp.diagnostics(), TransportKind::GatewayV2);

    // Read back and require an exact match.
    let read_resp = container.read_item(&pk_value, &item_id, None).await?;
    assert_transport_kind(&read_resp.diagnostics(), TransportKind::GatewayV2);
    let read_doc: RichBinaryDoc = read_resp.into_model()?;
    assert_eq!(
        read_doc, doc,
        "the rich nested document must survive the binary encode/decode round-trip \
         over Gateway 2.0 unchanged",
    );

    // Read untyped too, to catch fields the typed struct might silently drop.
    let raw_resp = container.read_item(&pk_value, &item_id, None).await?;
    let raw: serde_json::Value = raw_resp.into_model()?;
    assert_eq!(
        raw["comments"][0]["replies"][0]["id"], "c1.1",
        "a deeply-nested field must decode from the binary body intact",
    );
    assert!(
        raw.get("removedBy").is_some_and(|v| v.is_null()),
        "an explicit null must round-trip through binary as JSON null, got {:?}",
        raw.get("removedBy"),
    );
    assert_eq!(
        raw["emptyList"],
        serde_json::json!([]),
        "an empty array must round-trip through binary as an empty JSON array",
    );

    drop_database(&client, &db_name).await;
    Ok(())
}

/// Proves the response is **actually received in Cosmos binary** on the wire,
/// not merely that data round-trips.
///
/// A round-trip alone can't tell binary from text (the driver decodes either),
/// so we read the *raw* body and check its first byte: binary starts with the
/// `0x80` preamble, text JSON with `{`. Both reads hit the same item over
/// Gateway 2.0, so the only variable is negotiation.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_binary_encoding_wire_format_differential(
) -> Result<(), Box<dyn std::error::Error>> {
    // Cosmos binary JSON payloads begin with this preamble byte.
    const COSMOS_BINARY_PREAMBLE: u8 = 0x80;

    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    // Provision inline so both clients can address the same container by name.
    let binary_client = build_client_with_binary_encoding(&endpoint, &key).await?;
    let unique = azure_core::Uuid::new_v4();
    let db_name = format!("gw_v2-test-db-{unique}");
    let container_name = format!("gw_v2-test-container-{unique}");

    if let Err(error) = binary_client.create_database(&db_name, None).await {
        if error.status().status_code() != StatusCode::Conflict {
            return Err(error.into());
        }
    }
    let db_client = binary_client.database_client(&db_name);
    let pk_def: PartitionKeyDefinition = "/pk".into();
    let properties = ContainerProperties::new(container_name.clone(), pk_def);
    if let Err(error) = db_client.create_container(properties, None).await {
        if error.status().status_code() != StatusCode::Conflict {
            return Err(error.into());
        }
    }
    let binary_container =
        wait_for_container_ready(&binary_client, &db_client, &container_name).await?;

    let pk_value = format!("pk-{}", azure_core::Uuid::new_v4());
    let item_id = format!("wire-{}", azure_core::Uuid::new_v4());
    let item = GwV2TestItem {
        id: item_id.clone(),
        pk: pk_value.clone(),
        value: 42,
        label: "wire".into(),
    };
    create_seed_item(&binary_container, &pk_value, &item_id, &item).await?;

    // Binary path: raw body must carry the 0x80 preamble and still decode.
    let binary_read = binary_container
        .read_item(&pk_value, &item_id, None)
        .await?;
    assert_transport_kind(&binary_read.diagnostics(), TransportKind::GatewayV2);
    let binary_body = binary_read.into_body().single()?;
    assert_eq!(
        binary_body.first(),
        Some(&COSMOS_BINARY_PREAMBLE),
        "a binary-negotiated Gateway 2.0 read must return a Cosmos binary body (0x80 preamble), got first byte {:?}",
        binary_body.first(),
    );
    let decoded: GwV2TestItem = binary_container
        .read_item(&pk_value, &item_id, None)
        .await?
        .into_model()?;
    assert_eq!(
        decoded, item,
        "the binary body must decode back to the written item",
    );

    // Text path: binary explicitly disabled must yield text JSON for the same
    // item over the same transport.
    let text_client = build_client_with_binary_disabled(&endpoint, &key).await?;
    let text_container = text_client
        .database_client(&db_name)
        .container_client(&container_name, None)
        .await?;
    let text_read = text_container.read_item(&pk_value, &item_id, None).await?;
    assert_transport_kind(&text_read.diagnostics(), TransportKind::GatewayV2);
    let text_body = text_read.into_body().single()?;
    assert_ne!(
        text_body.first(),
        Some(&COSMOS_BINARY_PREAMBLE),
        "a text-negotiated read must NOT return a Cosmos binary body",
    );
    let text_item: GwV2TestItem = serde_json::from_slice(&text_body)?;
    assert_eq!(
        text_item, item,
        "the text body must parse as JSON back to the written item",
    );

    drop_database(&binary_client, &db_name).await;
    Ok(())
}

/// Cross-partition `SELECT *` on Gateway 2.0 with binary encoding enabled.
///
/// Seeds items across many partition keys so they span multiple physical
/// partitions, then runs a binary-negotiated query and asserts every item is
/// returned once and decodes correctly. Unlike the single-partition test, this
/// exercises `SequentialDrain` reassembling binary pages across partitions.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_binary_encoding_cross_partition_query_round_trip(
) -> Result<(), Box<dyn std::error::Error>> {
    use std::collections::HashSet;

    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client_with_binary_encoding(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_multi_partition_container(&client).await?;

    // 32 distinct logical PKs spread the items across the multiple physical
    // partitions provisioned above.
    let total_items: usize = 32;
    let mut expected_ids: HashSet<String> = HashSet::new();
    for i in 0..total_items {
        let pk = format!("pk-{i:02}-{}", azure_core::Uuid::new_v4());
        let id = format!("bin-xpart-item-{i:02}");
        let item = GwV2TestItem {
            id: id.clone(),
            pk: pk.clone(),
            value: i as i64,
            label: format!("row-{i}"),
        };
        create_seed_item(&container, &pk, &id, &item).await?;
        expected_ids.insert(id);
    }

    let seen_ids = retry_query_owner_not_found(|| async {
        let query = Query::from("SELECT * FROM c");
        let mut pages = container
            .query_items::<GwV2TestItem>(query, FeedScope::full_container(), None)
            .await?
            .into_pages();

        let mut seen_ids: HashSet<String> = HashSet::new();
        while let Some(page) = pages.next().await {
            let page = page?;
            assert!(
                !page.diagnostics().activity_id().as_str().is_empty(),
                "every binary cross-partition Gateway 2.0 page must surface an activity-id",
            );
            for item in page.items() {
                assert!(
                    seen_ids.insert(item.id.clone()),
                    "binary cross-partition query returned item {} twice",
                    item.id,
                );
                assert_eq!(
                    item.label,
                    format!("row-{}", item.value),
                    "binary-decoded cross-partition item {} has mismatched fields",
                    item.id,
                );
            }
        }
        Ok(seen_ids)
    })
    .await?;

    assert_eq!(
        seen_ids, expected_ids,
        "a binary-negotiated cross-partition query over Gateway 2.0 must return every seeded item exactly once",
    );

    drop_database(&client, &db_name).await;
    Ok(())
}

/// Regression test for the partition-key version-default bug: drives a point
/// CRUD round-trip (create → read → replace → delete) against a legacy
/// **partition key version 1** container over Gateway 2.0.
///
/// Because Gateway 2.0 computes the effective partition key client-side, a V1
/// container whose read-back definition omits `version` (as the service does
/// for V1) must be treated as V1 — not V2 — or every point operation mis-routes
/// and stalls until timeout. This test would fail (timeout / 503) against the
/// buggy V2-default and passes once absent versions default to V1.
///
/// The fixed `gateway_v2` CI account is multi-write and does not route legacy
/// V1 containers, so this regression runs against the single-writer
/// `gateway_v2_multi_region` account.
#[tokio::test]
#[cfg_attr(
    not(test_category = "gateway_v2_multi_region"),
    ignore = "requires the single-writer Gateway 2.0 account (test_category = \"gateway_v2_multi_region\" + AZURE_COSMOS_GW_V2_MULTI_REGION_ENDPOINT/_KEY)"
)]
pub async fn gateway_v2_v1_container_point_crud_round_trip(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client(&endpoint, &key).await?;
    let db_name = format!("gw_v2-test-db-{}", azure_core::Uuid::new_v4());
    client.create_database(&db_name, None).await?;

    let test_result = AssertUnwindSafe(async {
        let container = provision_v1_container(&client, &endpoint, &key, &db_name).await?;
        let pk_value = format!("pk-{}", azure_core::Uuid::new_v4());
        let item_id = format!("item-{}", azure_core::Uuid::new_v4());
        let mut item = GwV2TestItem {
            id: item_id.clone(),
            pk: pk_value.clone(),
            value: 1,
            label: "initial".into(),
        };

        let create_resp = create_seed_item(&container, &pk_value, &item_id, &item).await?;
        assert_transport_kind(&create_resp.diagnostics(), TransportKind::GatewayV2);

        let read_resp = container.read_item(&pk_value, &item_id, None).await?;
        assert_transport_kind(&read_resp.diagnostics(), TransportKind::GatewayV2);
        let read_item: GwV2TestItem = read_resp.into_model()?;
        assert_eq!(read_item, item, "V1 container read must round-trip");

        item.value = 2;
        item.label = "updated".into();
        let replace_resp = container
            .replace_item(&pk_value, &item_id, &item, None)
            .await?;
        assert_transport_kind(&replace_resp.diagnostics(), TransportKind::GatewayV2);

        let reread: GwV2TestItem = container
            .read_item(&pk_value, &item_id, None)
            .await?
            .into_model()?;
        assert_eq!(reread, item, "replace must be reflected on re-read");

        let delete_resp = container.delete_item(&pk_value, &item_id, None).await?;
        assert_transport_kind(&delete_resp.diagnostics(), TransportKind::GatewayV2);

        const MAX_DELETE_POLLS: u32 = 20;
        for attempt in 0..MAX_DELETE_POLLS {
            match container.read_item(&pk_value, &item_id, None).await {
                Err(err) if err.status().status_code() == StatusCode::NotFound => return Ok(()),
                Err(err) => {
                    return Err(format!(
                        "expected NotFound after deleting V1 item, got {}",
                        err.status()
                    )
                    .into());
                }
                Ok(_) if attempt + 1 < MAX_DELETE_POLLS => {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
                Ok(_) => {
                    return Err(format!(
                        "V1 item remained readable after {MAX_DELETE_POLLS} delete polls"
                    )
                    .into());
                }
            }
        }
        unreachable!("delete polling loop always returns")
    })
    .catch_unwind()
    .await;

    drop_database(&client, &db_name).await;
    match test_result {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// Exercises a transactional batch routed through Gateway 2.0.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_transactional_batch() -> Result<(), Box<dyn std::error::Error>> {
    let (endpoint, key) = live_credentials()
        .ok_or("Gateway 2.0 batch tests require the selected category's endpoint and key")?;
    for binary in [false, true] {
        let client = tokio::time::timeout(Duration::from_secs(90), async {
            if binary {
                build_client_with_binary_encoding(&endpoint, &key).await
            } else {
                build_client_with_binary_disabled(&endpoint, &key).await
            }
        })
        .await??;
        let db_name = format!("test-db-gwv2-batch-{}", azure_core::Uuid::new_v4());
        eprintln!("Gateway batch test cleanup target: {endpoint} dbs/{db_name}, binary={binary}");
        let database = client.database_client(&db_name);
        let mut creation_confirmed = false;
        let result = AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(360), async {
            client.create_database(&db_name, None).await?;
            creation_confirmed = true;
            database
                .create_container(ContainerProperties::new("batch", "/pk".into()), None)
                .await?;
            let container = wait_for_container_ready(&client, &database, "batch").await?;
            let batch_options = BatchOptions::default().with_operation_options(
                OperationOptionsBuilder::new()
                    .with_content_response_on_write(ContentResponseOnWrite::Enabled)
                    .build(),
            );
            let mut existing = GwV2TestItem {
                id: "existing".into(),
                pk: "A".into(),
                value: 10,
                label: "original".into(),
            };
            let created = container
                .execute_transactional_batch(
                    TransactionalBatch::new("A").create_item(&existing)?,
                    Some(batch_options.clone()),
                )
                .await?;
            assert_transport_kind(&created.diagnostics(), TransportKind::GatewayV2);
            let created = created.into_model()?;
            assert_eq!(
                created
                    .results()
                    .iter()
                    .map(|r| r.status_code())
                    .collect::<Vec<_>>(),
                [201]
            );

            let read_only = container
                .execute_transactional_batch(
                    TransactionalBatch::new("A").read_item(existing.id.clone(), None),
                    Some(batch_options.clone()),
                )
                .await?;
            assert_transport_kind(&read_only.diagnostics(), TransportKind::GatewayV2);
            let read_only = read_only.into_model()?;
            assert_eq!(
                read_only
                    .results()
                    .iter()
                    .map(|r| r.status_code())
                    .collect::<Vec<_>>(),
                [200]
            );
            let read: GwV2TestItem = read_only.results()[0]
                .into_model()?
                .ok_or("batch read returned no item")?;
            assert_eq!(
                serde_json::to_value(read)?,
                serde_json::to_value(&existing)?
            );

            existing.value = 20;
            existing.label = "updated".into();
            let updated = container
                .execute_transactional_batch(
                    TransactionalBatch::new("A")
                        .upsert_item(&existing, None)?
                        .read_item(existing.id.clone(), None),
                    Some(batch_options.clone()),
                )
                .await?;
            assert_transport_kind(&updated.diagnostics(), TransportKind::GatewayV2);
            let updated = updated.into_model()?;
            assert_eq!(
                updated
                    .results()
                    .iter()
                    .map(|r| r.status_code())
                    .collect::<Vec<_>>(),
                [200, 200]
            );
            let read: GwV2TestItem = updated.results()[1]
                .into_model()?
                .ok_or("batch update/read returned no item")?;
            assert_eq!(
                serde_json::to_value(read)?,
                serde_json::to_value(&existing)?
            );

            let rolled_back = GwV2TestItem {
                id: "rolled-back".into(),
                pk: "A".into(),
                value: 30,
                label: "rollback".into(),
            };
            let failed = container
                .execute_transactional_batch(
                    TransactionalBatch::new("A")
                        .create_item(&rolled_back)?
                        .read_item("missing", None),
                    Some(batch_options.clone()),
                )
                .await?;
            assert_transport_kind(&failed.diagnostics(), TransportKind::GatewayV2);
            let failed = failed.into_model()?;
            assert_eq!(
                failed
                    .results()
                    .iter()
                    .map(|r| r.status_code())
                    .collect::<Vec<_>>(),
                [424, 404]
            );
            let missing = container
                .read_item("A", &rolled_back.id, None)
                .await
                .expect_err("failed batch must roll back its successful create");
            assert_eq!(missing.status().status_code(), StatusCode::NotFound);
            let preserved: GwV2TestItem = container
                .read_item("A", &existing.id, None)
                .await?
                .into_model()?;
            assert_eq!(
                serde_json::to_value(preserved)?,
                serde_json::to_value(existing)?
            );
            Ok::<(), Box<dyn std::error::Error>>(())
        }))
        .catch_unwind()
        .await;
        if let Err(error) = cleanup_range_test_database(&database, creation_confirmed).await {
            panic!("Batch database {db_name} cleanup failed: {error}; test result: {result:?}");
        }
        match result {
            Ok(result) => result??,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
    Ok(())
}

/// Verifies that diagnostics are populated for SDK-issued requests routed
/// through Gateway 2.0, including the `GatewayV2` transport kind.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_diagnostics_validation() -> Result<(), Box<dyn std::error::Error>> {
    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_container(&client).await?;

    let pk_value = format!("pk-{}", azure_core::Uuid::new_v4());
    let item = GwV2TestItem {
        id: "diag-item".into(),
        pk: pk_value.clone(),
        value: 99,
        label: "diag".into(),
    };
    create_seed_item(&container, &pk_value, "diag-item", &item).await?;

    let read_resp = container.read_item(&pk_value, "diag-item", None).await?;
    let diagnostics = read_resp.diagnostics();
    assert_transport_kind(&diagnostics, TransportKind::GatewayV2);
    assert!(
        !diagnostics.activity_id().as_str().is_empty(),
        "expected activity_id to be populated for a Gateway 2.0 request"
    );
    assert!(
        diagnostics.duration() > std::time::Duration::ZERO,
        "expected server_duration_ms to be populated for a Gateway 2.0 request"
    );

    drop_database(&client, &db_name).await;
    Ok(())
}

const HPK_CONTAINER: &str = "hpk-filter";

/// Creates a three-component HPK container in an isolated test database.
async fn provision_database_and_hpk_container(
    client: &CosmosClient,
    db_client: &DatabaseClient,
) -> Result<azure_data_cosmos::clients::ContainerClient, Box<dyn std::error::Error>> {
    let pk_def = PartitionKeyDefinition::from(("/tenantId", "/userId", "/sessionId"));
    let properties = ContainerProperties::new(HPK_CONTAINER, pk_def);
    db_client.create_container(properties, None).await?;
    wait_for_container_ready(client, db_client, HPK_CONTAINER).await
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq, Clone)]
struct GwV2HpkItem {
    id: String,
    #[serde(rename = "tenantId")]
    tenant_id: String,
    #[serde(rename = "userId")]
    user_id: String,
    #[serde(rename = "sessionId")]
    session_id: String,
    value: i64,
}

/// Checks full-key reads, resumed prefix queries, and prefix counts over both gateways.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_hpk_full_and_partial_partition_key_round_trip(
) -> Result<(), Box<dyn std::error::Error>> {
    let (endpoint, key) = live_credentials()
        .ok_or("Gateway 2.0 HPK tests require the selected category's endpoint and key")?;
    let client =
        tokio::time::timeout(Duration::from_secs(90), build_client(&endpoint, &key)).await??;
    let db_name = format!("test-db-gwv2-hpk-{}", azure_core::Uuid::new_v4());
    eprintln!("Gateway HPK test cleanup target: {endpoint} dbs/{db_name}");
    let database = client.database_client(&db_name);
    let mut creation_confirmed = false;
    let result = AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(360), async {
        client.create_database(&db_name, None).await?;
        creation_confirmed = true;
        let container = provision_database_and_hpk_container(&client, &database).await?;
        let tenants = ["tenant-a", "tenant-b"];
        let mut written = Vec::new();
        for tenant in tenants {
            for user_idx in 0..2 {
                for session_idx in 0..2 {
                    let item = GwV2HpkItem {
                        id: format!("{tenant}-{user_idx}-{session_idx}"),
                        tenant_id: tenant.to_owned(),
                        user_id: format!("user-{user_idx}"),
                        session_id: format!("session-{session_idx}"),
                        value: i64::from(user_idx * 10 + session_idx),
                    };
                    let response = create_seed_item(
                        &container,
                        (
                            item.tenant_id.clone(),
                            item.user_id.clone(),
                            item.session_id.clone(),
                        ),
                        &item.id,
                        &item,
                    )
                    .await?;
                    let token = response
                        .headers()
                        .session_token()
                        .ok_or("seed write did not return its session token")?
                        .clone();
                    written.push((item, token));
                }
            }
        }
        let (_, regions) = client
            .cached_account_regions_for_testing()
            .await
            .ok_or("account topology must be available")?;
        assert!(!regions.is_empty());
        let classic = build_client_with_gateway_v2_disabled(&endpoint, &key, true).await?;
        for (reader, transport) in [
            (client.clone(), TransportKind::GatewayV2),
            (classic, TransportKind::Gateway),
        ] {
            let container = reader
                .database_client(&db_name)
                .container_client(HPK_CONTAINER, None)
                .await?;
            for region in &regions {
                let operation = OperationOptionsBuilder::new()
                    .with_read_consistency_strategy(ReadConsistencyStrategy::Session)
                    .with_availability_strategy(AvailabilityStrategy::Disabled)
                    .with_excluded_regions(
                        regions
                            .iter()
                            .filter(|other| *other != region)
                            .cloned()
                            .collect::<ExcludedRegions>(),
                    )
                    .build();
                for (item, token) in &written {
                    let response = container
                        .read_item(
                            (
                                item.tenant_id.clone(),
                                item.user_id.clone(),
                                item.session_id.clone(),
                            ),
                            &item.id,
                            Some(
                                ItemReadOptions::default()
                                    .with_operation_options(operation.clone())
                                    .with_session_token(token.clone()),
                            ),
                        )
                        .await?;
                    assert_transport_kind(&response.diagnostics(), transport);
                    assert!(response
                        .diagnostics()
                        .requests()
                        .iter()
                        .all(|request| request.region() == Some(region)));
                    assert_eq!(response.into_model::<GwV2HpkItem>()?, *item);
                }
                for tenant in tenants {
                    let mut expected: Vec<_> = written
                        .iter()
                        .filter(|(item, _)| item.tenant_id == tenant)
                        .map(|(item, _)| item.id.clone())
                        .collect();
                    expected.sort();
                    let mut actual = retry_query_owner_not_found(|| async {
                        let scope = FeedScope::partition(tenant.to_owned());
                        let options = QueryOptions::default()
                            .with_operation_options(operation.clone())
                            .with_max_item_count(MaxItemCountHint::Limit(
                                NonZeroU32::new(1).unwrap(),
                            ));
                        let mut pages = container
                            .query_items::<GwV2HpkItem>(
                                "SELECT * FROM c",
                                scope.clone(),
                                Some(options.clone()),
                            )
                            .await?
                            .into_pages();
                        let mut ids = Vec::new();
                        let mut page_count = 0;
                        while let Some(page) = pages.next().await {
                            let page = page?;
                            page_count += 1;
                            assert!(page_count <= 32, "HPK query did not terminate");
                            assert_transport_kind(&page.diagnostics(), transport);
                            assert!(page
                                .diagnostics()
                                .requests()
                                .iter()
                                .all(|request| request.region() == Some(region)));
                            for item in page.into_items() {
                                assert_eq!(item.tenant_id, tenant);
                                ids.push(item.id);
                            }
                            if page_count == 1 {
                                let token = pages.to_continuation_token()?;
                                pages = container
                                    .query_items::<GwV2HpkItem>(
                                        "SELECT * FROM c",
                                        scope.clone(),
                                        Some(options.clone().with_continuation_token(token)),
                                    )
                                    .await?
                                    .into_pages();
                            }
                        }
                        assert!(page_count > 1, "HPK regression must exercise pagination");
                        Ok(ids)
                    })
                    .await?;
                    actual.sort();
                    assert_eq!(actual, expected, "{region:?}/{transport:?}");
                    let mut pages = container
                        .query_items::<i64>(
                            "SELECT VALUE COUNT(1) FROM c",
                            FeedScope::partition((tenant.to_owned(), "user-0")),
                            Some(QueryOptions::default().with_operation_options(operation.clone())),
                        )
                        .await?
                        .into_pages();
                    let mut counts = Vec::new();
                    while let Some(page) = pages.next().await {
                        let page = page?;
                        assert_transport_kind(&page.diagnostics(), transport);
                        counts.extend(page.into_items());
                    }
                    assert_eq!(counts, [2], "{tenant}/{region:?}/{transport:?}");
                }
            }
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    }))
    .catch_unwind()
    .await;
    if let Err(error) = cleanup_range_test_database(&database, creation_confirmed).await {
        panic!("HPK database {db_name} cleanup failed: {error}; test result: {result:?}");
    }
    match result {
        Ok(result) => result?,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

// ----------------------------------------------------------------------------
// Cross-partition query coverage (PR #4440 Feed Operation Pipeline × Gateway 2.0)
// ----------------------------------------------------------------------------
//
// The single-partition query tests above exercise the `FeedScope::partition(...)`
// path, which targets exactly one physical partition. The new Feed Operation
// Pipeline (`azure_data_cosmos_driver::driver::dataflow`) introduced in PR
// #4440 plans cross-partition queries as a `SequentialDrain` over one leaf
// node per physical partition, with each leaf request flowing through the
// standard operation pipeline (and therefore the Gateway 2.0 transport when
// the operation is eligible — `Query` / `SqlQuery` / `QueryPlan` / `ReadFeed`
// on `Document` are all Gateway-2.0-eligible per `gateway_v2_eligibility.rs`).
//
// The tests below provision a **multi-partition** container (11 000 RU/s
// forces at least two physical partitions on a real Cosmos account) and then
// exercise the two cross-partition `FeedScope` variants:
//
// * `FeedScope::full_container()` — fans out to every physical partition.
// * `FeedScope::range(FeedRange::full())` — the same wire effect, but
//   constructed via the explicit `FeedRange` API rather than the convenience
//   helper.
//
// Together with the existing `FeedScope::partition(...)` tests these cover
// all three `FeedScope` constructors against Gateway 2.0.

/// Provisions a fresh database + container with enough throughput to be
/// split across multiple physical partitions on a real Cosmos account.
///
/// 11 000 RU/s is the minimum throughput that guarantees at least two
/// physical partitions on a standard provisioned-throughput account today
/// (the per-partition cap is 10 000 RU/s). This makes
/// `FeedScope::full_container()` fan out into more than one leaf request
/// at the driver layer, which is the behavior these tests need to
/// observe.
async fn provision_database_and_multi_partition_container(
    client: &CosmosClient,
) -> Result<(String, azure_data_cosmos::clients::ContainerClient), Box<dyn std::error::Error>> {
    let unique = azure_core::Uuid::new_v4();
    let db_name = format!("gw_v2-test-db-{unique}");
    let container_name = format!("gw_v2-test-xpart-container-{unique}");

    client.create_database(&db_name, None).await?;
    let db_client = client.database_client(&db_name);

    let pk_def: PartitionKeyDefinition = "/pk".into();
    let properties = ContainerProperties::new(container_name.clone(), pk_def);
    let create_options =
        CreateContainerOptions::default().with_throughput(ThroughputProperties::manual(11_000));
    db_client
        .create_container(properties, Some(create_options))
        .await?;
    let container_client = wait_for_container_ready(client, &db_client, &container_name).await?;

    Ok((db_name, container_client))
}

async fn drain_order_by_with_transport(
    container: &azure_data_cosmos::clients::ContainerClient,
    expected_transport: TransportKind,
) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let query = Query::from("SELECT * FROM c ORDER BY c.sortValue ASC, c.label DESC");
    let mut continuation = None;
    let mut ids = Vec::new();
    let mut requests_seen = 0_usize;
    loop {
        let mut options = QueryOptions::default()
            .with_max_item_count(MaxItemCountHint::Limit(NonZeroU32::new(1).unwrap()));
        if let Some(token) = continuation.take() {
            options = options.with_continuation_token(token);
        }
        let mut pages = container
            .query_items::<GwV2TestItem>(query.clone(), FeedScope::full_container(), Some(options))
            .await?
            .into_pages();
        let Some(page) = pages.next().await else {
            break;
        };
        let page = page?;
        if !page.diagnostics().requests().is_empty() {
            assert_transport_kind(&page.diagnostics(), expected_transport);
            requests_seen += page.diagnostics().requests().len();
        }
        ids.extend(page.into_items().into_iter().map(|item| item.id));
        let serialized = pages.to_continuation_token()?.as_str().to_owned();
        drop(pages);
        continuation = Some(azure_data_cosmos::feed::ContinuationToken::from_string(
            serialized,
        ));
    }
    assert!(
        requests_seen > 0,
        "expected at least one backend request over {expected_transport:?}"
    );
    Ok(ids)
}

/// Executes the same resumable cross-partition ORDER BY through Gateway 1.x
/// and Gateway 2.0 against the same container.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn order_by_continuation_matches_gateway_v1_and_v2(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };
    let gateway_v2 = build_client_with_gateway_v2_disabled(&endpoint, &key, false).await?;
    let gateway_v1 = build_client_with_gateway_v2_disabled(&endpoint, &key, true).await?;

    let unique = azure_core::Uuid::new_v4();
    let db_name = format!("gw_v2-orderby-db-{unique}");
    let container_name = format!("gw_v2-orderby-container-{unique}");
    gateway_v2.create_database(&db_name, None).await?;
    let result = AssertUnwindSafe(async {
        let database = gateway_v2.database_client(&db_name);
        let composite_index = CompositeIndex::default()
            .with_property(CompositeIndexProperty::new(
                "/sortValue",
                CompositeIndexOrder::Ascending,
            ))
            .with_property(CompositeIndexProperty::new(
                "/label",
                CompositeIndexOrder::Descending,
            ));
        let mut indexing_policy = IndexingPolicy::default().with_composite_index(composite_index);
        indexing_policy.automatic = true;
        let properties =
            ContainerProperties::new(container_name.clone(), PartitionKeyDefinition::from("/pk"))
                .with_indexing_policy(indexing_policy);
        database
            .create_container(
                properties,
                Some(
                    CreateContainerOptions::default()
                        .with_throughput(ThroughputProperties::manual(11_000)),
                ),
            )
            .await?;
        let v2_container =
            wait_for_container_ready(&gateway_v2, &database, &container_name).await?;

        for index in 0..20 {
            let item = GwV2TestItem {
                id: format!("orderby-{index:02}"),
                pk: format!("pk-{index:02}"),
                value: (index / 4) as i64,
                label: format!("label-{}", index % 4),
            };
            let response = create_seed_item(&v2_container, &item.pk, &item.id, &item).await?;
            assert_transport_kind(&response.diagnostics(), TransportKind::GatewayV2);
        }

        let v1_container = gateway_v1
            .database_client(&db_name)
            .container_client(&container_name, None)
            .await?;
        let v2_ids = retry_query_owner_not_found(|| {
            drain_order_by_with_transport(&v2_container, TransportKind::GatewayV2)
        })
        .await?;
        let v1_ids = retry_query_owner_not_found(|| {
            drain_order_by_with_transport(&v1_container, TransportKind::Gateway)
        })
        .await?;
        assert_eq!(v1_ids, v2_ids);
        assert_eq!(v1_ids.len(), 20);
        Ok::<(), Box<dyn std::error::Error>>(())
    })
    .catch_unwind()
    .await;

    let cleanup = gateway_v2.database_client(&db_name).delete(None).await;
    match result {
        Ok(result) => {
            cleanup?;
            result
        }
        Err(panic_payload) => {
            if let Err(cleanup_error) = cleanup {
                panic!("Gateway parity test panicked and database cleanup failed: {cleanup_error}");
            }
            std::panic::resume_unwind(panic_payload);
        }
    }
}

/// Cross-partition `SELECT *` over `FeedScope::full_container()` on Gateway
/// 2.0. Inserts items across many distinct logical partition keys so they
/// land on multiple physical partitions, then asserts that the fanned-out
/// query returns every item exactly once.
///
/// This is the headline regression test for PR #4440 (Feed Operation
/// Pipeline) running on the Gateway 2.0 transport: each leaf request the
/// `SequentialDrain` issues is a `Query`/`Document` operation, which
/// `gateway_v2_eligibility::is_operation_supported_by_gateway_v2` reports as
/// eligible, so all N leaf requests must route through Gateway 2.0 and
/// their pages must reassemble into the full result set with no
/// duplicates and no drops across partition boundaries.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_cross_partition_query_full_container(
) -> Result<(), Box<dyn std::error::Error>> {
    use std::collections::HashSet;

    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_multi_partition_container(&client).await?;

    // 32 distinct logical PKs gives the partition router meaningful spread
    // across the multiple physical partitions provisioned above.
    let total_items: usize = 32;
    let mut expected_ids: HashSet<String> = HashSet::new();
    for i in 0..total_items {
        let pk = format!("pk-{i:02}-{}", azure_core::Uuid::new_v4());
        let id = format!("xpart-item-{i:02}");
        let item = GwV2TestItem {
            id: id.clone(),
            pk: pk.clone(),
            value: i as i64,
            label: format!("row-{i}"),
        };
        create_seed_item(&container, &pk, &id, &item).await?;
        expected_ids.insert(id);
    }

    let (pages_seen, seen_ids) = retry_query_owner_not_found(|| async {
        let query = Query::from("SELECT * FROM c");
        let mut pages = container
            .query_items::<GwV2TestItem>(query, FeedScope::full_container(), None)
            .await?
            .into_pages();

        let mut pages_seen = 0_usize;
        let mut seen_ids: HashSet<String> = HashSet::new();
        while let Some(page) = pages.next().await {
            let page = page?;
            pages_seen += 1;
            assert!(
                !page.diagnostics().activity_id().as_str().is_empty(),
                "every cross-partition Gateway 2.0 page must surface an activity-id",
            );
            for item in page.items() {
                assert!(
                    seen_ids.insert(item.id.clone()),
                    "item {} returned twice — sequential drain over physical \
                     partitions must not duplicate items across partition boundaries",
                    item.id,
                );
            }
        }
        Ok((pages_seen, seen_ids))
    })
    .await?;

    assert!(
        pages_seen >= 1,
        "expected at least one page from the cross-partition fanout",
    );
    assert_eq!(
        seen_ids, expected_ids,
        "cross-partition query must return every inserted item exactly once",
    );

    drop_database(&client, &db_name).await;
    Ok(())
}

/// Cross-partition `SELECT *` over `FeedScope::range(FeedRange::full())` on
/// Gateway 2.0. Exercises the explicit `FeedRange` constructor on the
/// `FeedScope` enum (as opposed to the `full_container()` convenience) so
/// we know both constructors plan to the same SequentialDrain shape and
/// produce equivalent results against the Gateway 2.0 transport.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_cross_partition_query_via_feed_range_full(
) -> Result<(), Box<dyn std::error::Error>> {
    use azure_data_cosmos::feed::FeedRange;
    use std::collections::HashSet;

    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_multi_partition_container(&client).await?;

    let total_items: usize = 16;
    let mut expected_ids: HashSet<String> = HashSet::new();
    for i in 0..total_items {
        let pk = format!("pk-{i:02}-{}", azure_core::Uuid::new_v4());
        let id = format!("xpart-range-{i:02}");
        let item = GwV2TestItem {
            id: id.clone(),
            pk: pk.clone(),
            value: i as i64,
            label: format!("row-{i}"),
        };
        create_seed_item(&container, &pk, &id, &item).await?;
        expected_ids.insert(id);
    }

    let seen_ids: HashSet<String> = retry_query_owner_not_found(|| async {
        let query = Query::from("SELECT * FROM c");
        let mut pages = container
            .query_items::<GwV2TestItem>(query, FeedScope::range(FeedRange::full()), None)
            .await?
            .into_pages();

        let mut seen_ids: HashSet<String> = HashSet::new();
        while let Some(page) = pages.next().await {
            let page = page?;
            assert!(!page.diagnostics().activity_id().as_str().is_empty());
            for item in page.items() {
                assert!(
                    seen_ids.insert(item.id.clone()),
                    "item {} returned twice via FeedRange::full() — explicit \
                     feed-range fanout must not duplicate items",
                    item.id,
                );
            }
        }
        Ok(seen_ids)
    })
    .await?;
    assert_eq!(
        seen_ids, expected_ids,
        "FeedScope::range(FeedRange::full()) on Gateway 2.0 must yield \
         the same complete result set as FeedScope::full_container()",
    );

    drop_database(&client, &db_name).await;
    Ok(())
}

async fn query_range_ids(
    container: &azure_data_cosmos::clients::ContainerClient,
    scope: FeedScope,
) -> Result<(Vec<String>, usize), Box<dyn std::error::Error>> {
    let options = QueryOptions::default()
        .with_max_item_count(MaxItemCountHint::Limit(NonZeroU32::new(2).unwrap()));
    let mut pages = container
        .query_items::<serde_json::Value>(Query::from("SELECT * FROM c"), scope, Some(options))
        .await?
        .into_pages();
    let mut ids = Vec::new();
    let mut page_count = 0;
    while let Some(page) = pages.next().await {
        let page = page?;
        page_count += 1;
        assert!(page_count <= 32, "range query did not terminate");
        assert_transport_kind(&page.diagnostics(), TransportKind::GatewayV2);
        for item in page.items() {
            ids.push(
                item["id"]
                    .as_str()
                    .ok_or("query item is missing id")?
                    .to_owned(),
            );
        }
    }
    ids.sort();
    Ok((ids, page_count))
}

async fn reconcile_range_test_database<F, Fut>(
    creation_confirmed: bool,
    mut delete_and_check: F,
) -> Result<(), Box<dyn std::error::Error>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<bool, Box<dyn std::error::Error>>>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let absent = delete_and_check().await?;
        if creation_confirmed && absent {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(if creation_confirmed {
                "database remained visible after cleanup reconciliation"
            } else {
                "database creation outcome is unknown; bounded cleanup cannot exclude late creation, \
                 so orphan cleanup is required"
            }.into());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

async fn cleanup_range_test_database(
    database: &DatabaseClient,
    creation_confirmed: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    tokio::time::timeout(
        Duration::from_secs(90),
        reconcile_range_test_database(creation_confirmed, || async {
            match database.delete(None).await {
                Ok(_) => {}
                Err(error) if error.status().status_code() == StatusCode::NotFound => {}
                Err(error) => return Err(Box::<dyn std::error::Error>::from(error)),
            }
            match database.read(None).await {
                Err(error) if error.status().status_code() == StatusCode::NotFound => Ok(true),
                Err(error) => Err(Box::<dyn std::error::Error>::from(error)),
                Ok(_) => Ok(false),
            }
        }),
    )
    .await?
}

#[tokio::test(start_paused = true)]
async fn range_cleanup_reconciles_late_creation_after_initial_absence() {
    let mut calls = 0;
    let mut deletions = 0;
    let mut database_exists = false;
    let started = tokio::time::Instant::now();
    let error = reconcile_range_test_database(false, || {
        calls += 1;
        if calls == 3 {
            database_exists = true;
        }
        if database_exists {
            deletions += 1;
            database_exists = false;
        }
        std::future::ready(Ok(!database_exists))
    })
    .await
    .unwrap_err();
    assert_eq!(calls, 11);
    assert_eq!(deletions, 1);
    assert_eq!(started.elapsed(), Duration::from_secs(20));
    assert!(error.to_string().contains("creation outcome is unknown"));
}

#[tokio::test(start_paused = true)]
async fn range_cleanup_accepts_absence_after_confirmed_creation() {
    let mut calls = 0;
    reconcile_range_test_database(true, || {
        calls += 1;
        std::future::ready(Ok(true))
    })
    .await
    .unwrap();
    assert_eq!(calls, 1);
}

#[tokio::test(start_paused = true)]
async fn range_cleanup_retries_while_database_remains_visible() {
    let mut calls = 0;
    reconcile_range_test_database(true, || {
        calls += 1;
        std::future::ready(Ok(calls == 3))
    })
    .await
    .unwrap();
    assert_eq!(calls, 3);
}

#[tokio::test]
async fn range_cleanup_surfaces_probe_errors() {
    let error = reconcile_range_test_database(true, || {
        std::future::ready(Err("cleanup probe failed".into()))
    })
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "cleanup probe failed");
}

async fn query_range_filtering_live(open_minimum: bool) -> Result<(), Box<dyn std::error::Error>> {
    let (endpoint, key) = live_credentials()
        .ok_or("Gateway 2.0 range tests require the selected CI category's endpoint and key")?;
    let client =
        tokio::time::timeout(Duration::from_secs(90), build_client(&endpoint, &key)).await??;
    let db_name = format!("test-db-gwv2-range-{}", azure_core::Uuid::new_v4());
    eprintln!("Gateway 2.0 range-test cleanup target: {endpoint} dbs/{db_name}");
    let db = client.database_client(&db_name);
    let mut creation_confirmed = false;
    let result = AssertUnwindSafe(tokio::time::timeout(Duration::from_secs(240), async {
        client.create_database(&db_name, None).await?;
        creation_confirmed = true;
        db.create_container(
            ContainerProperties::new("range-filter", PartitionKeyDefinition::from("/pk")),
            None,
        )
        .await?;
        let container = wait_for_container_ready(&client, &db, "range-filter").await?;
        let properties = container.read(None).await?.into_body().single()?;
        let properties: ContainerProperties = serde_json::from_slice(&properties)?;
        assert_eq!(properties.partition_key.version(), PartitionKeyVersion::V2);
        let physical = container.read_feed_ranges(None).await?;
        let first = physical
            .iter()
            .min_by_key(|range| range.min_inclusive())
            .ok_or("container has no physical ranges")?;
        assert_eq!(first.min_inclusive().to_hex(), "");

        // Pick keys in one actual physical range so routing cannot hide a missing filter.
        let mut rows = Vec::new();
        for index in 0..256 {
            let pk = format!("range-pk-{index:03}");
            let logical = FeedRange::for_partition(pk.clone().into(), &properties.partition_key);
            let epk = logical.min_inclusive();
            if epk >= first.min_inclusive() && epk < first.max_exclusive() {
                rows.push((epk.clone(), format!("range-doc-{index:03}"), pk));
                if rows.len() == 8 {
                    break;
                }
            }
        }
        assert_eq!(
            rows.len(),
            8,
            "could not find enough keys in the first physical partition"
        );
        rows.sort();
        for (_, id, pk) in &rows {
            let item = serde_json::json!({"id":id, "pk":pk});
            create_seed_item(&container, pk, id, &item).await?;
        }
        let mut expected_all: Vec<_> = rows.iter().map(|(_, id, _)| id.clone()).collect();
        expected_all.sort();
        let (all, _) = retry_query_owner_not_found(|| {
            query_range_ids(&container, FeedScope::full_container())
        })
        .await?;
        assert_eq!(all, expected_all, "full-container control");
        let (lower_index, upper_index) = if open_minimum { (0, 4) } else { (2, 6) };
        let lower = if open_minimum {
            first.min_inclusive().clone()
        } else {
            rows[lower_index].0.clone()
        };
        let range = FeedRange::new(lower, rows[upper_index].0.clone())?;
        let mut expected: Vec<_> = rows[lower_index..upper_index]
            .iter()
            .map(|(_, id, _)| id.clone())
            .collect();
        expected.sort();
        let (actual, pages) = retry_query_owner_not_found(|| {
            query_range_ids(&container, FeedScope::range(range.clone()))
        })
        .await?;
        assert_eq!(
            actual, expected,
            "range {range:?}, open_minimum={open_minimum}"
        );
        assert!(
            pages > 1,
            "the regression must exercise continuation pagination"
        );
        let (logical, _) = retry_query_owner_not_found(|| {
            query_range_ids(
                &container,
                FeedScope::partition(rows[lower_index].2.clone()),
            )
        })
        .await?;
        assert_eq!(
            logical,
            vec![rows[lower_index].1.clone()],
            "logical-partition control"
        );
        Ok::<(), Box<dyn std::error::Error>>(())
    }))
    .catch_unwind()
    .await;

    if let Err(error) = cleanup_range_test_database(&db, creation_confirmed).await {
        panic!("range test database {db_name} cleanup failed: {error}; test result: {result:?}");
    }
    match result {
        Ok(result) => result?,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires a Gateway 2.0 live CI category and its endpoint/key"
)]
async fn gateway_v2_query_filters_strict_epk_subrange() -> Result<(), Box<dyn std::error::Error>> {
    query_range_filtering_live(false).await
}

#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires a Gateway 2.0 live CI category and its endpoint/key"
)]
async fn gateway_v2_query_filters_open_minimum_epk_subrange(
) -> Result<(), Box<dyn std::error::Error>> {
    query_range_filtering_live(true).await
}

/// Read-your-writes across multiple physical partitions on Gateway 2.0 with the
/// per-partition circuit breaker (PPCB) disabled.
///
/// Regression guard for the composite-session-token 400. On the thin-client
/// (RNTBD-over-HTTP/2) path the backend rejects a multi-range composite session
/// token (`pk0:vec0,pk1:vec1`) on a request that targets a single partition with
/// `400 "Session token specified is invalid."`. Direct-mode semantics require
/// sending only the target partition's single-range segment.
///
/// The client is built with PPCB disabled (see [`build_client_ppcb_disabled`]),
/// which on these Session accounts also leaves PPAF off. In that configuration
/// the driver must *still* resolve the target partition key range id purely
/// because it may route over Gateway 2.0 — the exact residual gap this test
/// pins. The load-bearing steps:
///   1. Write 16 items across 16 distinct logical partition keys, so session
///      tokens for multiple physical partition ranges accumulate in the cache.
///   2. Point-read every item (read-your-writes). Each read targets one
///      partition; before the fix, the accumulated multi-range composite token
///      would be sent and rejected with 400. After the fix the token is scoped
///      to the read's own range, so every read returns the just-written item.
///   3. Run a `FeedRange::full()` cross-partition query and assert the complete
///      result set, exercising the per-leaf scoped-token path as well.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_session_read_your_writes_ppcb_disabled(
) -> Result<(), Box<dyn std::error::Error>> {
    use azure_data_cosmos::feed::FeedRange;
    use std::collections::HashSet;

    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client_ppcb_disabled(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_multi_partition_container(&client).await?;

    let total_items: usize = 16;
    let mut written: Vec<(String, String)> = Vec::with_capacity(total_items);
    let mut expected_ids: HashSet<String> = HashSet::new();
    for i in 0..total_items {
        let pk = format!("pk-{i:02}-{}", azure_core::Uuid::new_v4());
        let id = format!("ryw-item-{i:02}");
        let item = GwV2TestItem {
            id: id.clone(),
            pk: pk.clone(),
            value: i as i64,
            label: format!("row-{i}"),
        };
        let create_resp = create_seed_item(&container, &pk, &id, &item).await?;
        assert_transport_kind(&create_resp.diagnostics(), TransportKind::GatewayV2);
        written.push((pk, id.clone()));
        expected_ids.insert(id);
    }

    // Read-your-writes: each point read targets a single partition. With
    // multiple ranges cached, a composite session token would be rejected with
    // 400; the scoped single-range token must instead return the written item.
    for (i, (pk, id)) in written.iter().enumerate() {
        let read_resp = container.read_item(pk, id, None).await?;
        assert_transport_kind(&read_resp.diagnostics(), TransportKind::GatewayV2);
        let read_item: GwV2TestItem = read_resp.into_model()?;
        assert_eq!(
            read_item.id, *id,
            "read-your-writes must return the item just written to partition {i}",
        );
        assert_eq!(read_item.value, i as i64);
    }

    // Cross-partition query over the accumulated multi-range session state must
    // also succeed and return the complete set (per-leaf scoped tokens).
    let query = Query::from("SELECT * FROM c");
    let mut pages = container
        .query_items::<GwV2TestItem>(query, FeedScope::range(FeedRange::full()), None)
        .await?
        .into_pages();

    let mut seen_ids: HashSet<String> = HashSet::new();
    while let Some(page) = pages.next().await {
        let page = page?;
        assert_transport_kind(&page.diagnostics(), TransportKind::GatewayV2);
        for item in page.items() {
            seen_ids.insert(item.id.clone());
        }
    }
    assert_eq!(
        seen_ids, expected_ids,
        "cross-partition query with PPCB disabled must return every written item",
    );

    drop_database(&client, &db_name).await;
    Ok(())
}
// ----------------------------------------------------------------------------
//
// The three tests below close a live-coverage gap: the Gateway 2.0 wrap path
// emits the `PageSize` (0x0004), `Match` (0x0008), and `ReadConsistencyStrategy`
// (0x00FE) RNTBD tokens, but until now those were only asserted at unit level
// in `pipeline::transport::gateway_v2::tests` — which proves *we emit id X*, not that the
// real thin-client proxy accepts id X. A wrong-on-the-wire id (the class of
// bug that hid behind the RCS `0x00F0` → `0x00FE` correction) passes every
// unit test yet would be caught here, because each test asserts a server-side
// behavior that only materializes when the token is both correctly encoded and
// honored by the gateway.

/// Validates the Gateway 2.0 `PageSize` RNTBD token (0x0004) end-to-end.
///
/// Inserts 10 items under a **single logical partition key** (so they all land
/// on one physical partition and page boundaries are deterministic) and runs a
/// `SELECT *` with `max_item_count(3)`. The query must paginate into multiple
/// pages of at most three items each. The `pages_seen >= 2` assertion is the
/// load-bearing one: without the PageSize token on the wire the gateway would
/// return all 10 items in a single page, so a dropped or mis-encoded token id
/// surfaces here as one oversized page.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_query_honors_max_item_count_page_size(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_container(&client).await?;

    // One logical PK keeps every item on a single physical partition; the
    // single-leaf drain then surfaces one SDK page per server response, which
    // makes the page-size assertions below exact rather than probabilistic.
    let pk_value = format!("pk-{}", azure_core::Uuid::new_v4());
    let total_items: usize = 10;
    for i in 0..total_items {
        let id = format!("page-item-{i:02}");
        let item = GwV2TestItem {
            id: id.clone(),
            pk: pk_value.clone(),
            value: i as i64,
            label: format!("row-{i}"),
        };
        create_seed_item(&container, &pk_value, &id, &item).await?;
    }

    let page_size = NonZeroU32::new(3).expect("3 is non-zero");
    let (pages_seen, total_seen, page_lens) = retry_query_owner_not_found(|| {
        let pk_value = pk_value.clone();
        async {
            let options =
                QueryOptions::default().with_max_item_count(MaxItemCountHint::Limit(page_size));
            let mut pages = container
                .query_items::<GwV2TestItem>(
                    Query::from("SELECT * FROM c"),
                    FeedScope::partition(pk_value),
                    Some(options),
                )
                .await?
                .into_pages();

            let mut pages_seen = 0_usize;
            let mut total_seen = 0_usize;
            let mut page_lens: Vec<usize> = Vec::new();
            while let Some(page) = pages.next().await {
                let page = page?;
                pages_seen += 1;
                assert_transport_kind(&page.diagnostics(), TransportKind::GatewayV2);
                let len = page.items().len();
                page_lens.push(len);
                total_seen += len;
                assert!(
                    len <= 3,
                    "page {pages_seen} returned {len} items, exceeding the requested \
                     max_item_count of 3 — the PageSize token was not honored",
                );
            }
            Ok((pages_seen, total_seen, page_lens))
        }
    })
    .await?;

    assert_eq!(
        total_seen, total_items,
        "every inserted item must be returned across the paged result \
         (page lengths: {page_lens:?})",
    );
    assert!(
        pages_seen >= 2,
        "max_item_count(3) over {total_items} items must paginate into \
         multiple pages; got {pages_seen} page(s) with lengths {page_lens:?} \
         — the PageSize token (0x0004) was not emitted/honored on the \
         Gateway 2.0 wire",
    );

    drop_database(&client, &db_name).await;
    Ok(())
}

/// Validates the Gateway 2.0 `Match` RNTBD token (0x0008) end-to-end via
/// optimistic concurrency.
///
/// A replace guarded by the item's **current** ETag must succeed and roll the
/// ETag forward; a replace guarded by the now-**stale** ETag must fail with
/// `412 PreconditionFailed`. The 412 is the load-bearing assertion: if the
/// Match token were dropped or mis-encoded on the wire the gateway would
/// ignore the precondition and the stale-ETag replace would succeed (200)
/// instead of being rejected.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_if_match_precondition_round_trip() -> Result<(), Box<dyn std::error::Error>>
{
    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_container(&client).await?;

    let pk_value = format!("pk-{}", azure_core::Uuid::new_v4());
    let item_id = format!("item-{}", azure_core::Uuid::new_v4());
    let mut item = GwV2TestItem {
        id: item_id.clone(),
        pk: pk_value.clone(),
        value: 1,
        label: "initial".into(),
    };

    let create_resp = create_seed_item(&container, &pk_value, &item_id, &item).await?;
    assert_transport_kind(&create_resp.diagnostics(), TransportKind::GatewayV2);
    let etag_v1: Etag = create_resp
        .headers()
        .etag()
        .expect("create response must surface an ETag")
        .clone();

    // Replace guarded by the CURRENT etag → must succeed and roll the ETag.
    item.value = 2;
    item.label = "updated".into();
    let replace_resp = container
        .replace_item(
            &pk_value,
            &item_id,
            &item,
            Some(
                ItemWriteOptions::default()
                    .with_precondition(Precondition::IfMatch(etag_v1.clone())),
            ),
        )
        .await?;
    assert_transport_kind(&replace_resp.diagnostics(), TransportKind::GatewayV2);
    let etag_v2: Etag = replace_resp
        .headers()
        .etag()
        .expect("replace response must surface an ETag")
        .clone();
    assert_ne!(
        etag_v1.to_string(),
        etag_v2.to_string(),
        "a successful If-Match replace must roll the ETag forward",
    );

    // Replace guarded by the now-STALE v1 etag → must be rejected with 412.
    item.value = 3;
    item.label = "stale-attempt".into();
    let stale = container
        .replace_item(
            &pk_value,
            &item_id,
            &item,
            Some(
                ItemWriteOptions::default()
                    .with_precondition(Precondition::IfMatch(etag_v1.clone())),
            ),
        )
        .await;
    assert_eq!(
        StatusCode::PreconditionFailed,
        stale
            .expect_err("a stale If-Match must be rejected by the server")
            .status()
            .status_code(),
        "stale If-Match must return 412 PreconditionFailed; a 200 means the \
         Match token was not honored on the Gateway 2.0 wire",
    );

    drop_database(&client, &db_name).await;
    Ok(())
}

/// Exercises a non-default [`ReadConsistencyStrategy`] end-to-end on Gateway
/// 2.0.
///
/// A point read issued with `LatestCommitted` must be accepted by the
/// thin-client proxy and return the item over the Gateway 2.0 transport.
/// `LatestCommitted` upgrades the read to a quorum read on Session/Eventual
/// accounts (both live GW_V2 accounts qualify) **without changing the returned
/// payload**, so the assertion is necessarily about wire acceptance + transport
/// rather than an observable payload difference: it proves the proxy does not
/// reject the RCS RNTBD token. The exact token id (`0x00FE`) is pinned by the
/// unit test `wrap_emits_read_consistency_strategy_token_and_drops_consistency_level`
/// in `pipeline::transport::gateway_v2`; this test guards the wire-acceptance half that a
/// unit test cannot reach.
///
/// `LatestCommitted` is a quorum read that is **not** session-effective (it does
/// not carry the session token), so it offers no read-your-writes guarantee —
/// matching .NET/Java, where it deliberately bypasses the session lane. On the
/// multi-writer live accounts an immediate read can land on a replica that has
/// not yet converged on the just-written item and legitimately return `404`, so
/// the read is polled past that brief visibility window before asserting.
#[tokio::test]
#[cfg_attr(
    not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )),
    ignore = "requires test_category 'gateway_v2' and AZURE_COSMOS_GW_V2_ENDPOINT/_KEY"
)]
pub async fn gateway_v2_read_with_non_default_consistency_strategy(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    let client = build_client(&endpoint, &key).await?;
    let (db_name, container) = provision_database_and_container(&client).await?;

    let pk_value = format!("pk-{}", azure_core::Uuid::new_v4());
    let item_id = format!("item-{}", azure_core::Uuid::new_v4());
    let item = GwV2TestItem {
        id: item_id.clone(),
        pk: pk_value.clone(),
        value: 42,
        label: "rcs".into(),
    };
    create_seed_item(&container, &pk_value, &item_id, &item).await?;

    const MAX_ATTEMPTS: u32 = 40;
    const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

    for attempt in 0..MAX_ATTEMPTS {
        let read_options = ItemReadOptions::default().with_operation_options(
            OperationOptionsBuilder::new()
                .with_read_consistency_strategy(ReadConsistencyStrategy::LatestCommitted)
                .build(),
        );
        match container
            .read_item(&pk_value, &item_id, Some(read_options))
            .await
        {
            Ok(read_resp) => {
                assert_transport_kind(&read_resp.diagnostics(), TransportKind::GatewayV2);
                assert!(!read_resp.diagnostics().activity_id().as_str().is_empty());
                let read_item: GwV2TestItem = read_resp.into_model()?;
                assert_eq!(
                    read_item, item,
                    "a LatestCommitted read must return the item unchanged",
                );
                drop_database(&client, &db_name).await;
                return Ok(());
            }
            Err(e) if read_replication_pending(e.status()) && attempt + 1 < MAX_ATTEMPTS => {
                tokio::time::sleep(POLL_INTERVAL).await;
            }
            Err(e) => {
                return Err(format!("LatestCommitted read failed: {e}").into());
            }
        }
    }
    unreachable!("loop above always returns on the final iteration");
}

fn read_replication_pending(status: CosmosStatus) -> bool {
    status.status_code() == StatusCode::NotFound
        || status == status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE
}

#[test]
fn regional_readiness_recognizes_wrapped_session_unavailability() {
    assert!(read_replication_pending(CosmosStatus::new(
        StatusCode::NotFound
    )));
    assert!(read_replication_pending(
        status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE
    ));
    for status in [
        CosmosStatus::new(StatusCode::ServiceUnavailable),
        status_codes::TRANSPORT_IO_FAILED,
        status_codes::CLIENT_WRITE_FORBIDDEN,
        status_codes::CLIENT_DATABASE_ACCOUNT_NOT_FOUND,
    ] {
        assert!(!read_replication_pending(status), "{status}");
    }
}

/// Proves a freshly-provisioned collection is point-readable over Gateway 2.0
/// from *every* read region the multi-region account advertises, not just the
/// region proximity routing happens to pick by default. This hardens the
/// readiness guarantee from [`wait_for_container_ready`]: a collection that
/// resolves in one region must be usable in all of them. Ignored for
/// single-region runs, where there is only one region to read from.
#[tokio::test]
#[cfg_attr(
    not(test_category = "gateway_v2_multi_region"),
    ignore = "requires the multi-region Gateway 2.0 account (test_category = \"gateway_v2_multi_region\" + AZURE_COSMOS_GW_V2_MULTI_REGION_ENDPOINT/_KEY)"
)]
pub async fn gateway_v2_point_read_usable_from_every_region(
) -> Result<(), Box<dyn std::error::Error>> {
    let Some((endpoint, key)) = live_credentials() else {
        return Ok(());
    };

    // Read regions advertised by the multi-region GW_V2 accounts
    // (`thin-client-multi-writer-ci` / `thin-client-mr-eventual-ci`).
    const REGIONS: [Region; 2] = [Region::CENTRAL_US, Region::EAST_US_2];

    let client = build_client(&endpoint, &key).await?;

    // Provision inline (rather than via `provision_database_and_container`) so
    // the per-region clients can re-resolve the same container by name.
    let unique = azure_core::Uuid::new_v4();
    let db_name = format!("gw_v2-test-db-{unique}");
    let container_name = format!("gw_v2-test-container-{unique}");
    client.create_database(&db_name, None).await?;
    let db_client = client.database_client(&db_name);
    let pk_def: PartitionKeyDefinition = "/pk".into();
    let properties = ContainerProperties::new(container_name.clone(), pk_def);
    db_client.create_container(properties, None).await?;
    let container = wait_for_container_ready(&client, &db_client, &container_name).await?;

    let pk_value = format!("pk-{}", azure_core::Uuid::new_v4());
    let item_id = format!("item-{}", azure_core::Uuid::new_v4());
    let item = GwV2TestItem {
        id: item_id.clone(),
        pk: pk_value.clone(),
        value: 7,
        label: "multi-region".into(),
    };
    let create_resp = create_seed_item(&container, &pk_value, &item_id, &item).await?;
    assert_transport_kind(&create_resp.diagnostics(), TransportKind::GatewayV2);

    for region in REGIONS {
        assert_item_readable_from_region(&endpoint, &key, region, &db_name, &container_name, &item)
            .await?;
    }

    drop_database(&client, &db_name).await;
    Ok(())
}
