// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// cspell:ignore: TEAMPROJECTID

use super::{resource_manager_from_env, ResourceManager, ResourceManagerError, ResourceThroughput};
use azure_core::{http::StatusCode, Uuid};
use azure_data_cosmos::{
    clients::{ContainerClient, DatabaseClient},
    fault_injection::FaultInjectionRule,
    feed::FeedScope,
    models::{ItemResponse, PartitionKeyValue, ThroughputProperties},
    options::{
        BinaryEncodingOptions, ChangeFeedStartFrom, ConnectionPoolOptions, CreateContainerOptions,
        ItemReadOptions, ItemWriteOptions, Region, ServerCertificateValidation,
    },
    CosmosClient, CosmosError, CosmosRuntime, CosmosStatus, PartitionKey, Query, RoutingStrategy,
    SubStatusCode,
};
use azure_data_cosmos_driver::{error::status_codes, models::ConnectionString};
use futures::{StreamExt, TryStreamExt};
use std::error::Error;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;
use std::{str::FromStr, sync::OnceLock};
use tracing_subscriber::EnvFilter;

fn test_env_filter() -> EnvFilter {
    match std::env::var("RUST_LOG") {
        Ok(value) if value.trim().eq_ignore_ascii_case("trace") => EnvFilter::new("debug"),
        _ => EnvFilter::builder()
            // Tests with intentional failures cause noise, so silence them
            // unless the user explicitly configures logging.
            .with_default_directive("off".parse().unwrap())
            .from_env_lossy(),
    }
}

/// Represents a Cosmos DB client connected to a test account.
pub struct TestClient {
    cosmos_client: Option<CosmosClient>,
}

#[derive(Default)]
pub struct TestClientOptions {
    pub allow_invalid_certificates: bool,
}

pub const CONNECTION_STRING_ENV_VAR: &str = "AZURE_COSMOS_CONNECTION_STRING";
pub const ACCOUNT_HOST_ENV_VAR: &str = "ACCOUNT_HOST";
pub const ALLOW_INVALID_CERTS_ENV_VAR: &str = "AZURE_COSMOS_ALLOW_INVALID_CERT";
pub const TEST_MODE_ENV_VAR: &str = "AZURE_COSMOS_TEST_MODE";
pub const AUTH_MODE_ENV_VAR: &str = "AZURE_COSMOS_AUTH_MODE";
pub const EMULATOR_CONNECTION_STRING: &str = "AccountEndpoint=https://127.0.0.1:8081;AccountKey=C2y6yDjf5/R+ob0N8A7Cgv30VRDJIWEHLM+4QDU5DE2nQ9nDuVTqobD4b8mGGyPMbIZnqyMsEcaGQy67XIw/Jw==;";
pub const HUB_REGION: Region = Region::EAST_US_2;
pub const SATELLITE_REGION: Region = Region::WEST_US_3;
pub const DATABASE_NAME_ENV_VAR: &str = "DATABASE_NAME";
pub const EMULATOR_HOST: &str = "127.0.0.1";
type BoxError = Box<dyn Error>;
type ContainerFuture<'a> =
    Pin<Box<dyn Future<Output = Result<ContainerClient, BoxError>> + Send + 'a>>;
/// Asserts that the operation contacted `expected_region` at least once and
/// that more than one request was tracked (i.e. some form of retry or
/// failover happened). Does **not** require the *final* request to land on
/// `expected_region` — the driver may probe an alternate region and
/// successfully retry on the original. Used for failover scenarios where
/// either landing is valid.
pub fn assert_region_contacted_with_retry(
    diagnostics: &azure_data_cosmos::diagnostics::DiagnosticsContext,
    expected_region: &Region,
) {
    assert!(
        diagnostics.request_count() > 1,
        "expected multiple requests indicating retry/failover, got {} (regions contacted: {:?})",
        diagnostics.request_count(),
        diagnostics.regions_contacted()
    );
    assert!(
        diagnostics.regions_contacted().contains(expected_region),
        "expected at least one tracked request on region {:?}, but only contacted {:?}",
        expected_region,
        diagnostics.regions_contacted()
    );
}

/// Asserts that local retry was attempted on `expected_region` before any
/// cross-region failover: at least one tracked request must have landed on
/// the expected region. Used to validate scenarios where a transient fault
/// is exercised via local retry; this does **not** require the operation to
/// stay on `expected_region` (the driver may still fail over to an alternate
/// region after exhausting its local retry budget).
pub fn assert_local_retry_attempted_on_region(
    diagnostics: &azure_data_cosmos::diagnostics::DiagnosticsContext,
    expected_region: &Region,
) {
    let requests = diagnostics.requests();
    let on_region = requests
        .iter()
        .filter(|r| r.region() == Some(expected_region))
        .count();
    assert!(
        on_region >= 1,
        "expected at least one tracked request on region {:?}, but none did (regions contacted: {:?})",
        expected_region,
        diagnostics.regions_contacted()
    );
}

/// Asserts an operation never contacted `excluded_region`, even while other regions fail.
pub fn assert_region_not_contacted(
    diagnostics: &azure_data_cosmos::diagnostics::DiagnosticsContext,
    excluded_region: &Region,
) {
    let requests = diagnostics.requests();
    let on_region = requests
        .iter()
        .filter(|r| r.region() == Some(excluded_region))
        .count();
    assert_eq!(
        on_region, 0,
        "expected zero tracked requests on excluded region {:?}, but {} of {} requests landed there (regions contacted: {:?})",
        excluded_region,
        on_region,
        diagnostics.request_count(),
        diagnostics.regions_contacted()
    );
}

/// Default timeout for tests (80 seconds).
pub const DEFAULT_TEST_TIMEOUT: Duration = Duration::from_secs(80);
/// Default timeout for live AAD tests with control-plane resource lifecycle.
const DEFAULT_RESOURCE_TEST_TIMEOUT: Duration = Duration::from_secs(180);
const CONTAINER_READINESS_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(5);
const CONTAINER_READINESS_RETRY_DELAY: Duration = Duration::from_secs(1);
const CHANGE_FEED_READINESS_RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
const SETUP_DNS_TIMEOUT: Duration = Duration::from_secs(30);
const SETUP_DNS_RETRY_DELAY: Duration = Duration::from_secs(1);
const FAULT_CLIENT_INITIALIZATION_TIMEOUT: Duration = Duration::from_secs(90);
const FAULT_INJECTION_READINESS_MAX_ATTEMPTS: usize = 20;
#[cfg(test_category = "multi_write")]
const SATELLITE_READINESS_MAX_ATTEMPTS: usize = 8;
#[cfg(test_category = "multi_write")]
const SATELLITE_READINESS_INITIAL_BACKOFF: Duration = Duration::from_millis(500);
#[cfg(test_category = "multi_write")]
const SATELLITE_READINESS_MAX_BACKOFF: Duration = Duration::from_secs(5);
/// Wall-clock budget shared by both satellite readiness phases.
///
/// Readiness runs inside the selected per-test timeout, so letting each phase
/// spend its full ladder independently could consume the whole budget and report
/// a generic test timeout instead of the readiness error explaining it.
#[cfg(test_category = "multi_write")]
const SATELLITE_READINESS_BUDGET: Duration = Duration::from_secs(45);

fn resolve_test_timeout(configured: Option<Duration>, uses_resource_manager: bool) -> Duration {
    configured.unwrap_or(if uses_resource_manager {
        DEFAULT_RESOURCE_TEST_TIMEOUT
    } else {
        DEFAULT_TEST_TIMEOUT
    })
}

fn setup_dns_failure(error: &CosmosError) -> bool {
    if error.status() == status_codes::TRANSPORT_DNS_FAILED {
        return true;
    }
    if error.status() != status_codes::TRANSPORT_CONNECTION_FAILED
        && error.status() != status_codes::TRANSPORT_GENERATED_503
    {
        return false;
    }

    let mut source = error.source();
    for _ in 0..64 {
        let Some(cause) = source else {
            break;
        };
        if cause
            .downcast_ref::<CosmosError>()
            .is_some_and(|error| error.status() == status_codes::TRANSPORT_DNS_FAILED)
        {
            return true;
        }
        // std's resolver has no distinct ErrorKind; match its I/O source, not arbitrary messages.
        if cause.downcast_ref::<std::io::Error>().is_some_and(|error| {
            error
                .to_string()
                .starts_with("failed to lookup address information:")
        }) {
            return true;
        }
        source = cause.source();
    }
    false
}

fn setup_connectivity_failure(error: &CosmosError) -> bool {
    setup_dns_failure(error) || error.status() == status_codes::TRANSPORT_CONNECTION_FAILED
}

/// Retries resource setup/cleanup for 30 seconds after the first DNS failure, preserving the error.
/// Never use this to replay a test body or an assertion.
async fn retry_setup_dns<T, F, Fut>(phase: &str, mut operation: F) -> azure_data_cosmos::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = azure_data_cosmos::Result<T>>,
{
    let mut error = match operation().await {
        Ok(value) => return Ok(value),
        Err(error) => error,
    };
    let deadline = tokio::time::Instant::now() + SETUP_DNS_TIMEOUT;
    while setup_dns_failure(&error) {
        eprintln!("waiting for DNS during {phase}: {error}");
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + SETUP_DNS_RETRY_DELAY).min(deadline),
        )
        .await;
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        match tokio::time::timeout_at(deadline, operation()).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(next_error)) => error = next_error,
            Err(_) => break,
        }
    }
    Err(error)
}

/// Retries unrelated connectivity failures while constructing a fault client.
///
/// A configured rule may intentionally target account discovery. Once any rule
/// records a hit, its error is part of the test contract and must not be retried.
/// Client construction performs read-only account discovery; this helper never
/// replays the test body or resource mutations.
async fn retry_fault_client_initialization<T, F, Fut, H>(
    mut operation: F,
    fault_hit_count: H,
) -> azure_data_cosmos::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = azure_data_cosmos::Result<T>>,
    H: Fn() -> u64,
{
    let initial_fault_hits = fault_hit_count();
    let deadline = tokio::time::Instant::now() + FAULT_CLIENT_INITIALIZATION_TIMEOUT;
    let mut error = match tokio::time::timeout_at(deadline, operation()).await {
        Ok(Ok(value)) => return Ok(value),
        Ok(Err(error)) => error,
        Err(_) => {
            return Err(CosmosError::builder()
                .with_status(status_codes::TRANSPORT_CONNECTION_FAILED)
                .with_message("fault client initialization timed out")
                .build())
        }
    };
    while setup_connectivity_failure(&error) && fault_hit_count() == initial_fault_hits {
        eprintln!("waiting for connectivity during fault client initialization: {error}");
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + SETUP_DNS_RETRY_DELAY).min(deadline),
        )
        .await;
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        match tokio::time::timeout_at(deadline, operation()).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(next_error)) => error = next_error,
            Err(_) => break,
        }
    }
    Err(error)
}

fn combine_test_and_cleanup_results(
    test: Result<(), Box<dyn Error>>,
    cleanup: Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    match (test, cleanup) {
        (Err(error), cleanup) => {
            if let Err(cleanup_error) = cleanup {
                eprintln!("Test cleanup also failed: {cleanup_error}");
            }
            Err(error)
        }
        (Ok(()), cleanup) => cleanup,
    }
}

async fn retry_container_readiness<T, E, F, Fut, TimeoutError, ShouldRetry>(
    region: &str,
    attempt_timeout: Duration,
    retry_delay: Duration,
    max_attempts: Option<usize>,
    timeout_error: TimeoutError,
    should_retry: ShouldRetry,
    mut probe: F,
) -> Result<T, E>
where
    E: std::fmt::Display,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
    TimeoutError: Fn(&str, usize) -> E,
    ShouldRetry: Fn(&E) -> bool,
{
    let mut attempts = 0;
    let mut last_error = None;
    loop {
        attempts += 1;
        match tokio::time::timeout(attempt_timeout, probe()).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) => {
                if !should_retry(&error) {
                    return Err(error);
                }
                if max_attempts.is_some_and(|limit| attempts >= limit) {
                    return Err(error);
                }
                println!("waiting for container to be ready in {region}: {error}");
                last_error = Some(error);
            }
            Err(_) => {
                if max_attempts.is_some_and(|limit| attempts >= limit) {
                    return Err(last_error.unwrap_or_else(|| timeout_error(region, attempts)));
                }
                println!("container readiness probe timed out in {region}");
            }
        }
        tokio::time::sleep(retry_delay).await;
    }
}

fn collection_create_in_progress(error: &CosmosError) -> bool {
    error.status().status_code() == StatusCode::NotFound
        && error.status().sub_status() == Some(azure_data_cosmos_driver::error::status_codes::substatus::COLLECTION_CREATE_IN_PROGRESS)
}

fn owner_resource_not_found(error: &CosmosError) -> bool {
    error.status().status_code() == StatusCode::NotFound
        && error.status().sub_status()
            == Some(
                azure_data_cosmos_driver::error::status_codes::substatus::OWNER_RESOURCE_NOT_FOUND,
            )
}

pub(crate) fn aad_token_invalid_issuer(error: &CosmosError) -> bool {
    error.status().status_code() == StatusCode::Unauthorized
        && error.status().sub_status() == Some(SubStatusCode::new(5007))
}

/// 403/5302, returned while a just-created container is not yet addressable by
/// name in a satellite region's data path.
///
/// RBAC resolves `dbs/<db>/colls/<coll>` to a RID before authorizing a data
/// request, and authorizes metadata (5301) and name-based data (5302) through
/// separate paths — so a container read succeeding in a region does not mean an
/// item request there is authorized yet. Key auth bypasses RBAC entirely, so
/// this is only expected under AAD.
pub(crate) fn rbac_name_based_data_not_ready(error: &CosmosError) -> bool {
    error.status().status_code() == StatusCode::Forbidden
        && error.status().sub_status() == Some(SubStatusCode::new(5302))
}

fn transient_satellite_readiness_error(error: &CosmosError, auth_mode: AuthMode) -> bool {
    collection_create_in_progress(error)
        || owner_resource_not_found(error)
        || (auth_mode == AuthMode::Aad
            && (aad_token_invalid_issuer(error) || rbac_name_based_data_not_ready(error)))
}

fn transient_data_plane_readiness_error(error: &CosmosError) -> bool {
    collection_create_in_progress(error)
        || owner_resource_not_found(error)
        || aad_token_invalid_issuer(error)
        || rbac_name_based_data_not_ready(error)
}

fn data_plane_probe_should_retry(error: &CosmosError) -> bool {
    transient_data_plane_readiness_error(error)
        || matches!(
            error.status().status_code(),
            StatusCode::TooManyRequests | StatusCode::ServiceUnavailable | StatusCode::Gone
        )
}

/// A plain "that item does not exist" 404 — the success signal for the
/// satellite write-path probe.
///
/// Readiness 404s (`1013`, `1003`) and session 404s (`1002`) all carry a
/// sub-status, so requiring a bare one keeps them from being mistaken for a
/// ready satellite.
fn item_not_found(error: &CosmosError) -> bool {
    error.status().status_code() == StatusCode::NotFound
        && error
            .status()
            .sub_status()
            .is_none_or(|sub_status| sub_status.value() == 0)
}

/// Retry predicate for the satellite write-path probe.
///
/// The probe is a real data-plane write against a 400 RU container, so on top
/// of the readiness errors it can see throttling, a transient service error, or
/// a split. None of those say anything about readiness, and none of them should
/// fail container creation for every test in the suite.
fn satellite_probe_should_retry(error: &CosmosError, auth_mode: AuthMode) -> bool {
    transient_satellite_readiness_error(error, auth_mode)
        || matches!(
            error.status().status_code(),
            StatusCode::TooManyRequests | StatusCode::ServiceUnavailable | StatusCode::Gone
        )
}

fn container_readiness_timeout_error(region: &str, attempts: usize) -> CosmosError {
    azure_data_cosmos_driver::error::CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
        .with_message(format!(
            "container readiness probe timed out in {region} after {attempts} attempts"
        ))
        .build()
}

/// Data-plane readiness probe used after container creation on live legs.
///
/// A `container.read(...)` on both clients confirms the collection is
/// metadata-visible, but Cosmos authorizes metadata (5301) and name-based data
/// (5302) on separate RBAC paths — so the first data-plane request on a fresh
/// container can race and return `403/5302 RbacUnauthorizedNameBasedDataRequest`
/// before the name→RID mapping is cached on that client's data-plane
/// connection. Under key auth the RBAC race is invisible, but the service can
/// still return `404/1013 CollectionCreateInProgress` until the new container
/// reaches the selected data-plane region.
///
/// The probe verifies item, query, and change-feed authorization because Cosmos
/// can propagate those RBAC actions independently. It tolerates expected AAD
/// and collection metadata propagation errors while the resource registers.
pub async fn probe_data_plane_ready(
    label: &str,
    container: &ContainerClient,
    partition_key_component_count: usize,
) -> azure_data_cosmos::Result<()> {
    let partition_key_value = format!("data-plane-readiness-probe-{}", Uuid::new_v4());
    let partition_key = PartitionKey::try_from(
        (0..partition_key_component_count)
            .map(|_| PartitionKeyValue::from(partition_key_value.clone()))
            .collect::<Vec<_>>(),
    )?;
    probe_data_plane_ready_with_partition_key(label, container, partition_key).await
}

/// Probes data-plane readiness using a partition key that matches the target
/// container's partition-key definition.
pub async fn probe_data_plane_ready_with_partition_key(
    label: &str,
    container: &ContainerClient,
    partition_key: PartitionKey,
) -> azure_data_cosmos::Result<()> {
    const MAX_ATTEMPTS: usize = 120;
    const RETRY_DELAY: Duration = Duration::from_millis(500);

    let probe_id = format!("data-plane-readiness-probe-{}", Uuid::new_v4());
    for attempt in 1..=MAX_ATTEMPTS {
        let outcome = container
            .delete_item(partition_key.clone(), probe_id.as_str(), None)
            .await;

        let error = match outcome {
            Ok(_) => {
                return Err(azure_data_cosmos_driver::error::CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                    .with_message(format!(
                        "data-plane readiness probe deleted {probe_id} on {label}, which cannot exist"
                    ))
                    .build());
            }
            Err(error) => error,
        };

        if item_not_found(&error) {
            break;
        }

        let retryable = data_plane_probe_should_retry(&error);
        if !retryable || attempt == MAX_ATTEMPTS {
            return Err(error);
        }

        println!("waiting for data-plane readiness on {label}: {error}");
        tokio::time::sleep(RETRY_DELAY).await;
    }

    for attempt in 1..=MAX_ATTEMPTS {
        let outcome = async {
            container
                .query_items::<serde_json::Value>(
                    "SELECT * FROM c",
                    FeedScope::partition(partition_key.clone()),
                    None,
                )
                .await?
                .try_collect::<Vec<_>>()
                .await
        }
        .await;
        match outcome {
            Ok(_) => break,
            Err(error) if data_plane_probe_should_retry(&error) => {
                if attempt == MAX_ATTEMPTS {
                    return Err(error);
                }
                println!("waiting for query readiness on {label}: {error}");
                tokio::time::sleep(RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }

    for attempt in 1..=MAX_ATTEMPTS {
        let outcome = async {
            let mut pages = container
                .query_change_feed::<serde_json::Value>(
                    FeedScope::full_container(),
                    ChangeFeedStartFrom::Now,
                    None,
                )
                .await?;
            match tokio::time::timeout(CHANGE_FEED_READINESS_RESPONSE_TIMEOUT, pages.next()).await {
                Ok(Some(result)) => result.map(|_| ()),
                Ok(None) => Err(azure_data_cosmos_driver::error::CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                    .with_message("change-feed readiness probe returned no page")
                    .build()),
                // Empty feeds are long-polled; after item and query probes pass,
                // reaching this bound means RBAC accepted the request.
                Err(_) => Ok(()),
            }
        }
        .await;
        match outcome {
            Ok(()) => return Ok(()),
            Err(error) if data_plane_probe_should_retry(&error) => {
                if attempt == MAX_ATTEMPTS {
                    return Err(error);
                }
                println!("waiting for change-feed readiness on {label}: {error}");
                tokio::time::sleep(RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }

    unreachable!("the final change-feed readiness attempt returns above")
}

fn read_replication_pending(status: CosmosStatus) -> bool {
    status.status_code() == StatusCode::NotFound
        || status == status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE
}

/// Reads an item while retrying the transient propagation states expected on
/// newly created live resources.
pub async fn read_item_with_readiness_retry(
    container: &ContainerClient,
    partition_key: impl Into<PartitionKey>,
    item_id: &str,
    options: Option<ItemReadOptions>,
) -> azure_data_cosmos::Result<ItemResponse> {
    let partition_key = partition_key.into().to_owned();
    let item_id = item_id.to_owned();
    let mut backoff = Duration::from_millis(100);
    const MAX_BACKOFF: Duration = Duration::from_secs(10);

    loop {
        match container
            .read_item(
                partition_key.clone(),
                item_id.clone().as_str(),
                options.clone(),
            )
            .await
        {
            Ok(response) => return Ok(response),
            Err(error) if read_replication_pending(error.status()) => {
                println!(
                    "Read item failed with {:?}: {}. Retrying after {:?}...",
                    error.status().status_code(),
                    error,
                    backoff
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
            Err(error) if rbac_name_based_data_not_ready(&error) => {
                println!(
                    "Read item hit RBAC name-based data race ({:?}): {}. Retrying after {:?}...",
                    error.status().status_code(),
                    error,
                    backoff
                );
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Options for configuring test execution.
#[derive(Default)]
pub struct TestOptions {
    /// Application region for the normal (non-fault) client.
    pub client_application_region: Option<Region>,
    /// Fault injection rules for the fault injection client.
    ///
    /// Setting this to `Some(rules)` — even an empty `Vec` — provisions a
    /// dedicated fault-injection [`CosmosClient`] alongside the regular
    /// test client; the rules are forwarded to the driver runtime after
    /// transport setup (e.g., invalid-certificate acceptance) so that the
    /// driver's `FaultClient` wraps the correct inner HTTP client.
    /// `None` (the default) means no fault-injection client is created.
    pub fault_injection_rules: Option<Vec<std::sync::Arc<FaultInjectionRule>>>,
    /// Application region for the fault injection client.
    /// Used in combination with `fault_injection_rules`.
    pub fault_client_application_region: Option<Region>,
    /// Timeout for the test.
    ///
    /// If `None`, uses [`DEFAULT_TEST_TIMEOUT`], or 180 seconds for live AAD
    /// tests whose resource lifecycle uses an external control plane.
    pub timeout: Option<Duration>,
    /// Return a terminal 429 instead of replaying the test body with a new fixture.
    pub disable_throttle_replay: bool,
    /// When `true`, builds the underlying [`CosmosClient`]s with a
    /// [`CosmosRuntime`] configured for
    /// [`ServerCertificateValidation::RequiredUnlessEmulator`], so that
    /// requests against the Cosmos DB emulator (which presents a
    /// self-signed certificate) succeed without TLS validation errors.
    ///
    /// This is the signal that an emulator-only test should opt into the
    /// relaxed runtime; tests targeting live accounts must leave it
    /// `false` so that the default `ServerCertificateValidation::Required`
    /// applies.
    pub allow_invalid_certificates: bool,
    /// Binary-encoding options applied to the normal (non-fault) client.
    ///
    /// `Some(..)` configures the underlying [`CosmosClient`] via the standard
    /// [`CosmosClientBuilder::with_binary_encoding_options`] client option, so
    /// tests can enable binary encoding without mutating the process
    /// environment (`std::env::set_var` is `unsafe` and racy under the parallel
    /// harness). `None` (the default) leaves the client's own environment-based
    /// resolution in place.
    ///
    /// [`CosmosClientBuilder::with_binary_encoding_options`]: azure_data_cosmos::CosmosClientBuilder::with_binary_encoding_options
    pub binary_encoding: Option<BinaryEncodingOptions>,
    /// Whether every client created for this test must use classic Gateway.
    pub gateway_v2_disabled: bool,
}

impl TestOptions {
    /// Creates a new TestOptions with default values.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a [`TestOptions`] preconfigured for the Cosmos DB emulator:
    /// the underlying [`CosmosClient`] will be built on a [`CosmosRuntime`]
    /// that accepts the emulator's self-signed certificate
    /// (via [`ServerCertificateValidation::RequiredUnlessEmulator`]).
    pub fn for_emulator() -> Self {
        Self::default().with_allow_invalid_certificates(true)
    }

    /// Sets the application region for the normal (non-fault) client.
    pub fn with_client_application_region(mut self, region: Region) -> Self {
        self.client_application_region = Some(region);
        self
    }

    /// Sets the fault injection rules for the fault injection client.
    ///
    /// The rules will be applied after transport setup so the `FaultClient`
    /// properly wraps the configured HTTP client (e.g., one that accepts
    /// invalid certificates). Passing an empty `Vec` still provisions the
    /// fault-injection client — useful for tests that exercise the
    /// "no rules configured" path.
    pub fn with_fault_injection_rules(
        mut self,
        rules: Vec<std::sync::Arc<FaultInjectionRule>>,
    ) -> Self {
        self.fault_injection_rules = Some(rules);
        self
    }

    /// Sets the application region for the fault injection client.
    pub fn with_fault_client_application_region(mut self, region: Region) -> Self {
        self.fault_client_application_region = Some(region);
        self
    }

    /// Sets the timeout for the test.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Opts the underlying [`CosmosClient`]s into a [`CosmosRuntime`] that
    /// accepts the emulator's self-signed certificate
    /// (via [`ServerCertificateValidation::RequiredUnlessEmulator`]).
    ///
    /// Set this to `true` for emulator-only integration tests; leave it
    /// `false` (the default) for tests targeting a live Cosmos DB account.
    pub fn with_allow_invalid_certificates(mut self, allow: bool) -> Self {
        self.allow_invalid_certificates = allow;
        self
    }

    /// Configures Cosmos binary JSON encoding for the underlying clients via the
    /// standard client option, avoiding any `std::env` mutation.
    pub fn with_binary_encoding(mut self, options: BinaryEncodingOptions) -> Self {
        self.binary_encoding = Some(options);
        self
    }

    /// Forces every client created for this test to use classic Gateway.
    pub fn with_gateway_v2_disabled(mut self, disabled: bool) -> Self {
        self.gateway_v2_disabled = disabled;
        self
    }
}

fn effective_binary_encoding(
    binary_encoding: Option<BinaryEncodingOptions>,
) -> Option<BinaryEncodingOptions> {
    #[cfg(any(
        test_category = "emulator_vnext",
        test_category = "emulator_vnext_gateway_v2"
    ))]
    {
        Some(binary_encoding.unwrap_or_else(|| {
            BinaryEncodingOptions::new().with_enabled(cfg!(test_category = "emulator_vnext_binary"))
        }))
    }

    #[cfg(not(any(
        test_category = "emulator_vnext",
        test_category = "emulator_vnext_gateway_v2"
    )))]
    {
        binary_encoding
    }
}

static IS_AZURE_PIPELINES: OnceLock<bool> = OnceLock::new();

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
enum CosmosTestMode {
    /// Tests are enabled and will fail if the env vars are not set
    Required,

    /// Tests are disabled and will not attempt to run.
    Skipped,

    /// Tests can run if the env vars are set, but will not fail if they are not.
    Allowed,
}

/// Selects which credential the primary (data-plane) test client uses.
#[derive(PartialEq, Eq, Clone, Copy, Debug, Default)]
pub enum AuthMode {
    /// Authenticate every operation with the account key (default).
    #[default]
    Key,
    /// Authenticate data-plane operations with an Entra ID (AAD) token and use
    /// Azure Resource Manager for database, container, and throughput lifecycle.
    Aad,
}

impl AuthMode {
    /// Reads the auth mode from [`AUTH_MODE_ENV_VAR`].
    ///
    /// Defaults to [`AuthMode::Key`] when the variable is unset. Any value other
    /// than `key` or `aad` (case-insensitive) panics, so a misconfigured CI leg
    /// fails loudly instead of silently falling back to key auth and skipping
    /// AAD coverage.
    pub fn from_env() -> Self {
        match std::env::var(AUTH_MODE_ENV_VAR) {
            Err(_) => AuthMode::Key,
            Ok(v) => match v.to_lowercase().as_str() {
                "key" => AuthMode::Key,
                "aad" => AuthMode::Aad,
                _ => panic!(
                    "{} must be 'key' or 'aad', but was '{}'.",
                    AUTH_MODE_ENV_VAR, v
                ),
            },
        }
    }
}

pub(crate) fn partition_delete_skip_reason(
    auth: AuthMode,
    targets_emulator: bool,
) -> Option<&'static str> {
    (auth == AuthMode::Aad && !targets_emulator)
        .then_some("fresh per-run AAD accounts do not have partition-key delete enabled")
}

const DEFAULT_EMULATOR_DATABASE_NAME: &str = "emulator-test-db";

/// Resolves the connection string from the environment, handling the `"emulator"` shorthand.
pub fn resolve_connection_string() -> Option<ConnectionString> {
    configured_connection_string().ok().flatten()
}

fn configured_connection_string() -> Result<Option<ConnectionString>, BoxError> {
    let value = match std::env::var(CONNECTION_STRING_ENV_VAR) {
        Ok(value) if !value.trim().is_empty() => value,
        Ok(_) | Err(std::env::VarError::NotPresent) => return Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(format!("{CONNECTION_STRING_ENV_VAR} is not valid Unicode").into());
        }
    };
    let raw = if value == "emulator" {
        EMULATOR_CONNECTION_STRING
    } else {
        &value
    };
    Ok(Some(raw.parse()?))
}

fn get_shared_database_id() -> &'static str {
    static SHARED_DATABASE_ID: OnceLock<String> = OnceLock::new();

    let id = SHARED_DATABASE_ID.get_or_init(|| {
        std::env::var(DATABASE_NAME_ENV_VAR)
            .unwrap_or_else(|_| DEFAULT_EMULATOR_DATABASE_NAME.to_string())
    });

    id.as_str()
}

pub fn get_effective_hub_endpoint() -> String {
    let host = get_global_endpoint();

    if host == EMULATOR_HOST {
        // Return the IP address directly for emulator connections.
        return host;
    }

    // Insert the hub region after the account name, before .documents.azure.com
    // e.g., "account_name.documents.azure.com" -> "account_name-eastus2.documents.azure.com"
    let region_suffix = HUB_REGION.as_str().to_lowercase().replace(' ', "");

    if let Some(pos) = host.find(".documents.azure.com") {
        let account_name = &host[..pos];
        let result = format!("{}-{}.documents.azure.com", account_name, region_suffix);
        result
    } else {
        // Fallback: just return the host as-is if it doesn't match expected format
        host.to_string()
    }
}

pub fn get_global_endpoint() -> String {
    let account_host =
        std::env::var(ACCOUNT_HOST_ENV_VAR).unwrap_or_else(|_| EMULATOR_HOST.to_string());

    let account_endpoint = account_host.trim_end_matches('/');

    // The emulator host is just "127.0.0.1" without a scheme, so return it directly.
    if account_endpoint == EMULATOR_HOST {
        return EMULATOR_HOST.to_string();
    }

    // Parse the URL to extract the host and insert the hub region
    // Expected format: https://accountname.documents.azure.com:443
    // Target format: accountname.documents.azure.com (host only, no scheme/port)
    let url = url::Url::parse(account_endpoint).expect("Failed to parse account endpoint URL");

    let host = url
        .host_str()
        .expect("Failed to get host from account endpoint")
        .to_string();
    host
}

impl FromStr for CosmosTestMode {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "required" => Ok(CosmosTestMode::Required),
            "skipped" => Ok(CosmosTestMode::Skipped),
            "allowed" => Ok(CosmosTestMode::Allowed),
            _ => Err(()),
        }
    }
}

fn is_azure_pipelines() -> bool {
    *IS_AZURE_PIPELINES.get_or_init(|| std::env::var("SYSTEM_TEAMPROJECTID").is_ok())
}

impl TestClient {
    pub async fn from_env(
        application_region: Option<Region>,
        allow_invalid_certificates: bool,
        binary_encoding: Option<BinaryEncodingOptions>,
        gateway_v2_disabled: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::from_env_inner(
            application_region,
            Vec::new(),
            None,
            allow_invalid_certificates,
            binary_encoding,
            gateway_v2_disabled,
        )
        .await
    }

    pub async fn from_env_with_fault_rules(
        fault_rules: Vec<std::sync::Arc<FaultInjectionRule>>,
        application_region: Option<Region>,
        allow_invalid_certificates: bool,
        binary_encoding: Option<BinaryEncodingOptions>,
        gateway_v2_disabled: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::from_env_inner(
            None,
            fault_rules,
            application_region,
            allow_invalid_certificates,
            binary_encoding,
            gateway_v2_disabled,
        )
        .await
    }

    /// Creates a new [`TestClient`] from local environment variables.
    ///
    /// If the environment variables are not set, this client will contain no underlying [`CosmosClient`].
    /// Calling `run` on such a client will skip running the closure (thus skipping the test), except when
    /// running on Azure Pipelines, when it will panic instead.
    async fn from_env_inner(
        application_region: Option<Region>,
        fault_rules: Vec<std::sync::Arc<FaultInjectionRule>>,
        fault_client_application_region: Option<Region>,
        allow_invalid_certificates: bool,
        binary_encoding: Option<BinaryEncodingOptions>,
        gateway_v2_disabled: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let Ok(env_var) = std::env::var(CONNECTION_STRING_ENV_VAR) else {
            // No connection string provided, so we'll skip tests that require it.
            return Ok(Self {
                cosmos_client: None,
            });
        };

        let binary_encoding = effective_binary_encoding(binary_encoding);

        match env_var.as_ref() {
            "emulator" => {
                if fault_client_application_region.is_some() {
                    eprintln!(
                        "warning: fault_client_application_region is ignored for emulator connections; \
                         the emulator always uses its own transport with invalid-cert acceptance"
                    );
                }
                // Ignore that the test mode says playback, if the user explicitly asked for emulator, we use it.
                Self::from_connection_string(
                    EMULATOR_CONNECTION_STRING,
                    application_region,
                    true,
                    fault_rules,
                    None,
                    binary_encoding,
                    gateway_v2_disabled,
                )
                .await
            }
            _ => {
                Self::from_connection_string(
                    &env_var,
                    application_region,
                    allow_invalid_certificates,
                    fault_rules,
                    fault_client_application_region,
                    binary_encoding,
                    gateway_v2_disabled,
                )
                .await
            }
        }
    }

    async fn from_connection_string(
        connection_string: &str,
        application_region: Option<Region>,
        mut allow_invalid_certificates: bool,
        fault_rules: Vec<std::sync::Arc<FaultInjectionRule>>,
        fault_client_application_region: Option<Region>,
        binary_encoding: Option<BinaryEncodingOptions>,
        gateway_v2_disabled: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let gateway_v2_disabled = gateway_v2_disabled || cfg!(test_category = "emulator_vnext");
        let connection_string: ConnectionString = connection_string.parse()?;

        if let Ok(val) = std::env::var(ALLOW_INVALID_CERTS_ENV_VAR) {
            if let Ok(parsed) = val.parse::<bool>() {
                if parsed {
                    // Override to allow invalid certificates
                    allow_invalid_certificates = true;
                }
            }
        }

        let credential = connection_string.account_key().clone();

        // Determine the region selection strategy
        let region = application_region
            .or(fault_client_application_region)
            .unwrap_or(HUB_REGION);
        let strategy = RoutingStrategy::ProximityTo(region);

        let runtime = if allow_invalid_certificates || gateway_v2_disabled {
            let mut connection_pool =
                ConnectionPoolOptions::builder().with_gateway_v2_disabled(gateway_v2_disabled);
            if allow_invalid_certificates {
                connection_pool = connection_pool.with_server_certificate_validation(
                    ServerCertificateValidation::RequiredUnlessEmulator,
                );
            }
            Some(
                CosmosRuntime::builder()
                    .with_connection_pool(connection_pool.build()?)
                    .build()
                    .await?,
            )
        } else {
            None
        };

        let endpoint: azure_data_cosmos::AccountEndpoint =
            connection_string.account_endpoint().parse()?;
        let build = || async {
            let mut builder = CosmosClient::builder();
            if let Some(runtime) = &runtime {
                builder = builder.with_runtime(runtime.clone());
            }
            if !fault_rules.is_empty() {
                builder = builder.with_fault_injection_rules(fault_rules.clone())?;
            }
            if let Some(options) = &binary_encoding {
                builder = builder.with_binary_encoding_options(options.clone());
            }
            builder
                .build(
                    azure_data_cosmos::AccountReference::with_authentication_key(
                        endpoint.clone(),
                        credential.clone(),
                    ),
                    strategy.clone(),
                )
                .await
        };
        let cosmos_client = if fault_rules.is_empty() {
            retry_setup_dns("key client initialization", build).await
        } else {
            retry_fault_client_initialization(build, || {
                fault_rules
                    .iter()
                    .map(|rule| u64::from(rule.hit_count()))
                    .sum()
            })
            .await
        }?;

        Ok(TestClient {
            cosmos_client: Some(cosmos_client),
        })
    }

    /// Runs a test function with a new [`TestClient`], ensuring proper setup and cleanup of the database.
    pub async fn run<F>(test: F) -> Result<(), Box<dyn std::error::Error>>
    where
        F: AsyncFnMut(&TestRunContext) -> Result<(), Box<dyn std::error::Error>>,
    {
        Self::run_with_options(test, TestOptions::new()).await
    }

    /// Runs a test function with a new [`TestClient`] and custom test options.
    ///
    /// This method supports:
    /// - Timeouts (defaults to 180 seconds for control-plane live AAD tests and
    ///   [`DEFAULT_TEST_TIMEOUT`] otherwise)
    /// - Custom CosmosClient options for the normal client
    /// - Preferred regions for the fault injection client
    /// - Bounded DNS recovery during non-fault client initialization and database setup
    ///
    /// The test function receives a [`TestRunContext`] which provides access to both:
    /// - A normal client via `client()` and `shared_db_client()`
    /// - A fault injection client via `fault_client()` and `fault_db_client()` (if fault injection was configured)
    pub async fn run_with_options<F>(
        mut test: F,
        options: TestOptions,
    ) -> Result<(), Box<dyn std::error::Error>>
    where
        F: AsyncFnMut(&TestRunContext) -> Result<(), Box<dyn std::error::Error>>,
    {
        let test_mode = if let Ok(s) = std::env::var(TEST_MODE_ENV_VAR) {
            CosmosTestMode::from_str(&s).map_err(|_| {
                format!(
                    "Invalid value for {}: {}. Expected 'required', 'skipped', or 'allowed'.",
                    TEST_MODE_ENV_VAR, s
                )
            })?
        } else {
            CosmosTestMode::Allowed
        };

        if test_mode == CosmosTestMode::Skipped {
            println!(
                "Skipping Cosmos DB tests because {} is set to 'skipped'.",
                TEST_MODE_ENV_VAR
            );
            return Ok(());
        }

        // Initialize tracing subscriber for logging, if not already initialized.
        // The error is ignored because it only happens if the subscriber is already initialized.
        _ = tracing_subscriber::fmt()
            .with_env_filter(test_env_filter())
            .try_init();

        // Decide whether a fault-injection client is needed, and with which rules.
        // Rules should be passed in for emulator tests to ensure the FaultClient
        // wraps the HTTP client with invalid cert acceptance,
        // which is required for emulator connectivity.
        // An explicitly-set empty Vec still provisions the fault client (some
        // tests exercise the "no rules configured" path); `None` means
        // `with_fault_injection_rules` was never called.
        let fault_rules = match (
            options.fault_injection_rules,
            options.fault_client_application_region.is_some(),
        ) {
            (Some(rules), _) => Some(rules),
            (None, true) => Some(Vec::new()),
            (None, false) => None,
        };

        let auth_mode = AuthMode::from_env();
        let primary_client = match auth_mode {
            AuthMode::Aad => {
                let region = options
                    .client_application_region
                    .clone()
                    .unwrap_or(HUB_REGION);
                Some(
                    build_aad_client_from_env(
                        region,
                        Vec::new(),
                        options.binary_encoding.clone(),
                        options.gateway_v2_disabled,
                    )
                    .await?
                    .0,
                )
            }
            AuthMode::Key => {
                Self::from_env(
                    options.client_application_region.clone(),
                    options.allow_invalid_certificates,
                    options.binary_encoding.clone(),
                    options.gateway_v2_disabled,
                )
                .await?
                .cosmos_client
            }
        };

        if let Some(primary_client) = primary_client {
            let fault_injection_rules = fault_rules.clone().unwrap_or_default();
            // The fault client must authenticate the same way as the primary client.
            // Building it from the connection string unconditionally left the
            // `aad_auth` legs running every fault-injection test under key auth, and
            // pointed two differently-credentialed clients at the same account.
            let fault_cosmos_client = match fault_rules {
                None => None,
                Some(rules) => match auth_mode {
                    AuthMode::Aad => {
                        let region = options
                            .fault_client_application_region
                            .clone()
                            .unwrap_or(HUB_REGION);
                        Some(
                            build_aad_client_from_env(
                                region,
                                rules,
                                options.binary_encoding.clone(),
                                options.gateway_v2_disabled,
                            )
                            .await?
                            .0,
                        )
                    }
                    AuthMode::Key => {
                        Self::from_env_with_fault_rules(
                            rules,
                            options.fault_client_application_region.clone(),
                            options.allow_invalid_certificates,
                            options.binary_encoding.clone(),
                            options.gateway_v2_disabled,
                        )
                        .await?
                        .cosmos_client
                    }
                },
            };

            let resource_manager = if auth_mode == AuthMode::Aad && !targets_emulator() {
                Some(resource_manager_from_env(
                    azure_core_test::credentials::from_env(None)?,
                )?)
            } else {
                None
            };
            let run = TestRunContext::new(
                primary_client,
                fault_cosmos_client,
                resource_manager,
                fault_injection_rules,
                options.gateway_v2_disabled,
            );

            // Resource lifecycle operations can include service-side provisioning
            // and transient retries before the data-plane test starts.
            let timeout = resolve_test_timeout(options.timeout, run.resource_manager().is_some());

            let result = tokio::time::timeout(timeout, async {
                let mut backoff = Duration::from_millis(500);
                const MAX_BACKOFF: Duration = Duration::from_secs(30);

                loop {
                    let test_result = Box::pin(test(&run)).await;

                    if let Err(e) = &test_result {
                        println!("CosmosError running test: {}", e);
                        // Check if the error is a 429
                        let is_429 = e.to_string().contains("TooManyRequests")
                            || e.to_string().contains("Too Many Requests");

                        if is_429 && !options.disable_throttle_replay {
                            println!(
                                "Test got 429 (Too Many Requests). Retrying after {:?}...",
                                backoff
                            );
                            tokio::time::sleep(backoff).await;
                            backoff = (backoff * 2).min(MAX_BACKOFF);
                            continue;
                        }
                    }

                    break test_result;
                }
            })
            .await;

            // Always cleanup, even if test timed out
            let cleanup_result = run.cleanup().await;

            let test_result = match result {
                Ok(test_result) => {
                    if let Err(e) = &test_result {
                        if e.downcast_ref::<super::InconclusiveError>().is_some() {
                            // Make it clear to the reader that the failure is an inconclusive one
                            eprintln!(concat!("This test returned an inconclusive result. ",
                                "This does NOT indicate a failure, but rather that the test was unable to complete successfully ",
                                "due to an external factor (e.g. a split not completing in time). ",
                                "Inconclusive results do not need to block PRs unless the PR is specifically touching code related to this test."));
                        }
                    }
                    test_result
                }
                Err(_) => Err(format!("Test timed out after {} seconds", timeout.as_secs()).into()),
            };
            combine_test_and_cleanup_results(test_result, cleanup_result)
        } else if test_mode == CosmosTestMode::Required {
            panic!(
                "Cosmos Test Mode is 'required' but no account endpoint was provided in {} or {}.",
                CONNECTION_STRING_ENV_VAR, ACCOUNT_HOST_ENV_VAR
            );
        } else {
            eprintln!(
                "Skipping emulator/live tests because no account endpoint was provided in {} or {}.",
                CONNECTION_STRING_ENV_VAR, ACCOUNT_HOST_ENV_VAR
            );
            Ok(())
        }
    }

    pub async fn run_with_unique_db<F>(
        mut test: F,
        options: Option<TestOptions>,
    ) -> Result<(), Box<dyn std::error::Error>>
    where
        F: AsyncFnMut(&TestRunContext, &DatabaseClient) -> Result<(), Box<dyn std::error::Error>>,
    {
        Self::run_with_options(
            async |run_context| {
                let db_client = run_context.create_db().await?;
                Box::pin(test(run_context, &db_client)).await
            },
            options.unwrap_or_default(),
        )
        .await
    }

    pub async fn run_with_shared_db<F>(
        mut test: F,
        options: Option<TestOptions>,
    ) -> Result<(), Box<dyn std::error::Error>>
    where
        F: AsyncFnMut(&TestRunContext, &DatabaseClient) -> Result<(), Box<dyn std::error::Error>>,
    {
        Self::run_with_options(
            async |run_context| {
                let db_id = get_shared_database_id();
                run_context.create_database(db_id).await?;
                let db_client = run_context.shared_db_client();
                retry_setup_dns("shared database readiness", || db_client.read(None)).await?;
                Box::pin(test(run_context, &db_client)).await
            },
            options.unwrap_or_default(),
        )
        .await
    }
}

/// Context for a test run, providing access to both normal and fault injection clients.
///
/// The normal client is always available via `client()` and `shared_db_client()`.
/// The fault injection client is available via `fault_client()` and `fault_db_client()`
/// if `TestOptions::with_fault_injection_rules()` was called
/// or if `TestOptions::with_fault_client_application_region()` was called.
pub struct TestRunContext {
    run_id: String,
    /// The normal (non-fault) Cosmos client.
    client: CosmosClient,
    /// The fault injection Cosmos client (if configured).
    fault_client: Option<CosmosClient>,
    /// The resource manager used for control-plane lifecycle in live AAD mode.
    resource_manager: Option<ResourceManager>,
    fault_injection_rules: Vec<std::sync::Arc<FaultInjectionRule>>,
    gateway_v2_disabled: bool,
}

struct DisabledFaultInjectionRules(Vec<(std::sync::Arc<FaultInjectionRule>, bool)>);

impl DisabledFaultInjectionRules {
    fn new(rules: &[std::sync::Arc<FaultInjectionRule>]) -> Self {
        let states = rules
            .iter()
            .map(|rule| {
                let enabled = rule.is_enabled();
                rule.disable();
                (rule.clone(), enabled)
            })
            .collect();
        Self(states)
    }
}

impl Drop for DisabledFaultInjectionRules {
    fn drop(&mut self) {
        for (rule, was_enabled) in &self.0 {
            if *was_enabled {
                rule.enable();
            }
        }
    }
}

impl TestRunContext {
    pub fn new(
        client: CosmosClient,
        fault_client: Option<CosmosClient>,
        resource_manager: Option<ResourceManager>,
        fault_injection_rules: Vec<std::sync::Arc<FaultInjectionRule>>,
        gateway_v2_disabled: bool,
    ) -> Self {
        let run_id = azure_core::Uuid::new_v4().simple().to_string();
        Self {
            run_id,
            client,
            fault_client,
            resource_manager,
            fault_injection_rules,
            gateway_v2_disabled,
        }
    }

    /// Generates a unique database ID including the [`TestRunContext::run_id`].
    ///
    /// This database will be automatically deleted when [`TestRunContext::cleanup`] is called (which will happen automatically if [`TestClient::run`] is used).
    pub fn db_name(&self) -> String {
        format!("auto-test-{}", self.run_id)
    }

    /// Gets the underlying normal (non-fault) [`CosmosClient`].
    pub fn client(&self) -> &CosmosClient {
        &self.client
    }

    /// Gets the control-plane implementation used for live AAD resource management.
    pub fn resource_manager(&self) -> Option<&dyn super::CosmosResourceManager> {
        self.resource_manager.as_deref()
    }

    pub async fn read_container_throughput(
        &self,
        db_client: &DatabaseClient,
        container_id: &str,
    ) -> Result<Option<ThroughputProperties>, Box<dyn std::error::Error>> {
        if let Some(resource_manager) = self.resource_manager() {
            return Ok(Some(from_resource_throughput(
                resource_manager
                    .read_container_throughput(database_name(db_client)?, container_id)
                    .await?,
            )?));
        }
        Ok(db_client
            .container_client(container_id, None)
            .await?
            .read_throughput(None)
            .await?)
    }

    pub async fn read_database_throughput(
        &self,
        db_client: &DatabaseClient,
    ) -> Result<Option<ThroughputProperties>, Box<dyn std::error::Error>> {
        if let Some(resource_manager) = self.resource_manager() {
            return Ok(resource_manager
                .read_database_throughput(database_name(db_client)?)
                .await?
                .map(from_resource_throughput)
                .transpose()?);
        }
        Ok(db_client.read_throughput(None).await?)
    }

    pub async fn replace_container_throughput(
        &self,
        db_client: &DatabaseClient,
        container_id: &str,
        throughput: ThroughputProperties,
    ) -> Result<ThroughputProperties, Box<dyn std::error::Error>> {
        if let Some(resource_manager) = self.resource_manager() {
            return Ok(from_resource_throughput(
                resource_manager
                    .replace_container_throughput(
                        database_name(db_client)?,
                        container_id,
                        to_resource_throughput(&throughput)?,
                    )
                    .await?,
            )?);
        }
        Ok(db_client
            .container_client(container_id, None)
            .await?
            .begin_replace_throughput(throughput, None)
            .await?
            .await?
            .into_model()?)
    }

    /// Creates a client with an independent runtime using the configured authentication mode.
    ///
    /// Use this when a test must mutate service state without advancing the
    /// primary client's metadata caches.
    pub async fn fresh_management_client(&self) -> Result<CosmosClient, BoxError> {
        Self::create_client_with_preferred_region(HUB_REGION, self.gateway_v2_disabled).await
    }

    /// Recreates a container without refreshing the primary client's metadata caches.
    pub async fn recreate_container_without_cache_refresh(
        &self,
        db_client: &DatabaseClient,
        properties: azure_data_cosmos::models::ContainerProperties,
        throughput: Option<ThroughputProperties>,
    ) -> Result<ContainerClient, BoxError> {
        let database_name = database_name(db_client)?;
        if let Some(resource_manager) = self.resource_manager() {
            resource_manager
                .delete_container(database_name, properties.id.as_ref())
                .await?;
            let resource = to_management_container_resource(&properties)?;
            resource_manager
                .create_or_update_container(
                    database_name,
                    properties.id.as_ref(),
                    &resource,
                    throughput
                        .as_ref()
                        .map(to_resource_throughput)
                        .transpose()?,
                )
                .await?;
        } else {
            let management = self.fresh_management_client().await?;
            let management_db = management.database_client(database_name);
            management_db
                .container_client(properties.id.as_ref(), None)
                .await?
                .delete(None)
                .await?;
            let options = throughput
                .map(|throughput| CreateContainerOptions::default().with_throughput(throughput));
            management_db
                .create_container(properties.clone(), options)
                .await?;
        }

        let readiness = self.fresh_management_client().await?;
        let readiness_db = readiness.database_client(database_name);
        Ok(Self::wait_for_container_ready(&readiness_db, properties.id.as_ref()).await?)
    }

    /// Gets the fault injection [`CosmosClient`], if configured.
    ///
    /// Returns `Some(&CosmosClient)` if `TestOptions::with_fault_injection_rules()` or
    /// if `TestOptions::with_fault_client_application_region()` was called,
    /// otherwise returns `None`.
    pub fn fault_client(&self) -> Option<&CosmosClient> {
        self.fault_client.as_ref()
    }

    /// Gets the shared database client using the normal (non-fault) client.
    pub fn shared_db_client(&self) -> DatabaseClient {
        self.client().database_client(get_shared_database_id())
    }

    /// Gets the shared database client using the fault injection client.
    ///
    /// Returns `Some(DatabaseClient)` if `TestOptions::with_fault_injection_rules()` or
    /// if `TestOptions::with_fault_client_application_region()` was called,
    /// otherwise returns `None`.
    pub fn fault_db_client(&self) -> Option<DatabaseClient> {
        self.fault_client()
            .map(|c| c.database_client(get_shared_database_id()))
    }

    /// Creates a new, empty, database for this test run with default throughput options.
    pub async fn create_db(&self) -> azure_data_cosmos::Result<DatabaseClient> {
        let db_name = self.db_name();
        if let Some(resource_manager) = self.resource_manager() {
            resource_manager
                .delete_database(&db_name)
                .await
                .map_err(resource_manager_error)?;
            resource_manager
                .create_database(&db_name)
                .await
                .map_err(resource_manager_error)?;
        } else {
            match retry_setup_dns("test database creation", || {
                self.client().create_database(&db_name, None)
            })
            .await
            {
                Ok(_) => {}
                Err(error) if error.status().status_code() == StatusCode::Conflict => {
                    let db_client = self.client().database_client(&db_name);
                    retry_setup_dns("test database reset", || db_client.delete(None)).await?;
                    retry_setup_dns("test database recreation", || {
                        self.client().create_database(&db_name, None)
                    })
                    .await?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(self.client().database_client(db_name))
    }

    pub async fn create_database(&self, database_name: &str) -> azure_data_cosmos::Result<()> {
        if let Some(resource_manager) = self.resource_manager() {
            resource_manager
                .create_database(database_name)
                .await
                .map_err(resource_manager_error)?;
        } else {
            match retry_setup_dns("test database creation", || {
                self.client().create_database(database_name, None)
            })
            .await
            {
                Ok(_) => {}
                Err(error) if error.status().status_code() == StatusCode::Conflict => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub async fn delete_database(&self, database_name: &str) -> azure_data_cosmos::Result<()> {
        if let Some(resource_manager) = self.resource_manager() {
            resource_manager
                .delete_database(database_name)
                .await
                .map_err(resource_manager_error)?;
        } else {
            let database = self.client().database_client(database_name);
            retry_setup_dns("test database deletion", || async {
                match database.delete(None).await {
                    Ok(_) => Ok(()),
                    Err(error) if error.status().status_code() == StatusCode::NotFound => Ok(()),
                    Err(error) => Err(error),
                }
            })
            .await?;
        }
        Ok(())
    }

    /// Reads an item with backoff on not-found and wrapped session-unavailable errors.
    /// This is useful for tests where eventual consistency may cause transient read failures.
    pub async fn read_item(
        &self,
        container: &ContainerClient,
        partition_key: impl Into<PartitionKey>,
        item_id: &str,
        options: Option<ItemReadOptions>,
    ) -> azure_data_cosmos::Result<ItemResponse> {
        read_item_with_readiness_retry(container, partition_key, item_id, options).await
    }

    /// Queries items with backoff on not-found and wrapped session-unavailable errors.
    /// This is useful for tests where eventual consistency may cause transient query failures.
    pub async fn query_items<T>(
        &self,
        container: &ContainerClient,
        query: impl Into<Query>,
        partition_key: impl Into<PartitionKey>,
    ) -> azure_data_cosmos::Result<Vec<T>>
    where
        T: serde::de::DeserializeOwned + std::marker::Send + 'static,
    {
        let query = query.into();
        let partition_key = partition_key.into().to_owned();
        let mut backoff = Duration::from_millis(100);
        const MAX_BACKOFF: Duration = Duration::from_secs(10);

        loop {
            match container
                .query_items::<T>(
                    query.clone(),
                    FeedScope::partition(partition_key.clone()),
                    None,
                )
                .await
            {
                Ok(pager) => match pager.try_collect::<Vec<T>>().await {
                    Ok(items) => return Ok(items),
                    Err(e) if read_replication_pending(e.status()) => {
                        println!(
                            "Query items failed with {:?}: {}. Retrying after {:?}...",
                            e.status().status_code(),
                            e,
                            backoff
                        );
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                    }
                    Err(e) => return Err(e),
                },
                Err(e) if read_replication_pending(e.status()) => {
                    println!(
                        "Query items failed with {:?}: {}. Retrying after {:?}...",
                        e.status().status_code(),
                        e,
                        backoff
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Creates a test container with backoff on 429 and bounded DNS recovery during setup.
    pub async fn create_container(
        &self,
        db_client: &DatabaseClient,
        properties: azure_data_cosmos::models::ContainerProperties,
        throughput: Option<ThroughputProperties>,
    ) -> azure_data_cosmos::Result<ContainerClient> {
        if let Some(resource_manager) = self.resource_manager() {
            let partition_key_component_count = properties.partition_key.paths().len();
            let database_name = database_name(db_client)?;
            resource_manager
                .delete_container(database_name, properties.id.as_ref())
                .await
                .map_err(resource_manager_error)?;
            let resource = to_management_container_resource(&properties)?;
            resource_manager
                .create_or_update_container(
                    database_name,
                    properties.id.as_ref(),
                    &resource,
                    throughput
                        .as_ref()
                        .map(to_resource_throughput)
                        .transpose()?,
                )
                .await
                .map_err(resource_manager_error)?;
            let container =
                Self::wait_for_container_ready(db_client, properties.id.as_ref()).await?;
            probe_data_plane_ready(
                "TestRunContext::create_container",
                &container,
                partition_key_component_count,
            )
            .await?;
            return Ok(container);
        }

        let options = throughput
            .map(|throughput| CreateContainerOptions::default().with_throughput(throughput));
        let mut backoff = Duration::from_millis(100);
        const MAX_BACKOFF: Duration = Duration::from_secs(10);

        loop {
            match retry_setup_dns("test container creation", || {
                db_client.create_container(properties.clone(), options.clone())
            })
            .await
            {
                Ok(response) => {
                    let created = response.into_model()?;
                    return Self::wait_for_container_ready(db_client, created.id.as_ref()).await;
                }
                Err(e) if e.status().status_code() == StatusCode::TooManyRequests => {
                    println!(
                        "Create container got 429 (Too Many Requests). Retrying after {:?}...",
                        backoff
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(e) if e.status().status_code() == StatusCode::Conflict => {
                    // Container already exists, delete and recreate it, then return a client
                    let container_client = retry_setup_dns("test container resolution", || {
                        db_client.container_client(properties.id.as_ref(), None)
                    })
                    .await?;
                    retry_setup_dns("test container reset", || container_client.delete(None))
                        .await?;

                    // recreate
                    let response = retry_setup_dns("test container recreation", || {
                        db_client.create_container(properties.clone(), options.clone())
                    })
                    .await?;
                    let created = response.into_model()?;
                    return Self::wait_for_container_ready(db_client, created.id.as_ref()).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub async fn replace_container(
        &self,
        db_client: &DatabaseClient,
        properties: azure_data_cosmos::models::ContainerProperties,
    ) -> azure_data_cosmos::Result<ContainerClient> {
        if let Some(resource_manager) = self.resource_manager() {
            let resource = to_management_container_resource(&properties)?;
            resource_manager
                .create_or_update_container(
                    database_name(db_client)?,
                    properties.id.as_ref(),
                    &resource,
                    None,
                )
                .await
                .map_err(resource_manager_error)?;
        } else {
            db_client
                .container_client(properties.id.as_ref(), None)
                .await?
                .replace(properties.clone(), None)
                .await?;
        }
        Self::wait_for_container_ready(db_client, properties.id.as_ref()).await
    }

    pub async fn delete_container(
        &self,
        db_client: &DatabaseClient,
        container_id: &str,
    ) -> azure_data_cosmos::Result<()> {
        if let Some(resource_manager) = self.resource_manager() {
            resource_manager
                .delete_container(database_name(db_client)?, container_id)
                .await
                .map_err(resource_manager_error)?;
        } else {
            db_client
                .container_client(container_id, None)
                .await?
                .delete(None)
                .await?;
        }
        Ok(())
    }

    /// Waits until a newly created container is usable through the current
    /// test client's metadata and data-plane paths.
    ///
    /// Cosmos can return `404/1013 CollectionCreateInProgress` after a create
    /// request succeeds. That status and DNS failures are retried;
    /// authorization and other service errors fail immediately.
    pub(crate) async fn wait_for_container_ready(
        db_client: &DatabaseClient,
        container_id: &str,
    ) -> azure_data_cosmos::Result<ContainerClient> {
        Self::retry_container_metadata_read(container_id, || async {
            let container_client = db_client.container_client(container_id, None).await?;
            container_client.read(None).await?;
            Ok(container_client)
        })
        .await
    }

    pub(crate) async fn retry_container_metadata_read<T, Fut>(
        container_id: &str,
        mut read: impl FnMut() -> Fut,
    ) -> azure_data_cosmos::Result<T>
    where
        Fut: Future<Output = azure_data_cosmos::Result<T>>,
    {
        const MAX_ATTEMPTS: u32 = 60;
        const POLL_INTERVAL: Duration = Duration::from_millis(500);

        for attempt in 0..MAX_ATTEMPTS {
            let error = match retry_setup_dns("test container readiness", &mut read).await {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };

            let is_propagating =
                collection_create_in_progress(&error) || owner_resource_not_found(&error);
            if !is_propagating || attempt + 1 == MAX_ATTEMPTS {
                return Err(error);
            }

            println!(
                "waiting for container '{container_id}' to finish creation \
                 ({}/{MAX_ATTEMPTS})",
                attempt + 1
            );
            tokio::time::sleep(POLL_INTERVAL).await;
        }

        unreachable!("the final attempt returns above")
    }

    /// Creates a container and waits until both the normal and fault-injection
    /// clients can read it in their configured region.
    pub fn create_container_for_fault_injection<'a>(
        &'a self,
        db_client: &'a DatabaseClient,
        properties: azure_data_cosmos::models::ContainerProperties,
        throughput: ThroughputProperties,
    ) -> ContainerFuture<'a> {
        let fault_client = self
            .fault_client
            .clone()
            .expect("fault-injection client must be configured");

        Box::pin(async move {
            let container_id = properties.id.clone();
            let partition_key_component_count = properties.partition_key.paths().len();
            self.create_container(db_client, properties, Some(throughput))
                .await?;

            let original_db_client = db_client;
            let original_container_id = container_id.clone();
            let original_readiness = retry_container_readiness(
                "original client",
                CONTAINER_READINESS_ATTEMPT_TIMEOUT,
                CONTAINER_READINESS_RETRY_DELAY,
                Some(FAULT_INJECTION_READINESS_MAX_ATTEMPTS),
                container_readiness_timeout_error,
                collection_create_in_progress,
                move || {
                    let db_client = original_db_client;
                    let container_id = original_container_id.clone();
                    async move {
                        let container = db_client.container_client(&*container_id, None).await?;
                        container.read(None).await?;
                        Ok::<_, azure_data_cosmos::CosmosError>(container)
                    }
                },
            );

            let fault_db_id = db_client.id().to_owned();
            let fault_container_id = container_id;
            let fault_readiness = retry_container_readiness(
                "fault-injection client",
                CONTAINER_READINESS_ATTEMPT_TIMEOUT,
                CONTAINER_READINESS_RETRY_DELAY,
                Some(FAULT_INJECTION_READINESS_MAX_ATTEMPTS),
                container_readiness_timeout_error,
                collection_create_in_progress,
                move || {
                    let fault_client = fault_client.clone();
                    let db_id = fault_db_id.clone();
                    let container_id = fault_container_id.clone();
                    async move {
                        let container = fault_client
                            .database_client(&db_id)
                            .container_client(&*container_id, None)
                            .await?;
                        container.read(None).await?;
                        Ok::<_, azure_data_cosmos::CosmosError>(container)
                    }
                },
            );

            let (container, fault_container) =
                tokio::try_join!(original_readiness, fault_readiness)?;

            if AuthMode::from_env() == AuthMode::Aad {
                let _disabled_rules = DisabledFaultInjectionRules::new(&self.fault_injection_rules);
                probe_data_plane_ready(
                    "fault-injection client",
                    &fault_container,
                    partition_key_component_count,
                )
                .await?;
            }

            Ok(container)
        })
    }

    /// Creates a container with specified throughput and waits for it to be fully created.
    ///
    /// This method:
    /// 1. Creates the container with the specified properties and throughput
    /// 2. Creates two clients with preferred regions (hub and satellite)
    /// 3. Polls until both clients can successfully read the container
    /// 4. In live multi-write tests, polls until the primary data-plane client
    ///    can read the container from the satellite
    /// 5. Returns a [`ContainerClient`] for the created container
    ///
    /// This is useful for tests that need to ensure the container is fully available
    /// in multiple regions before performing operations on it.
    pub fn create_container_with_throughput<'a>(
        &'a self,
        db_client: &'a DatabaseClient,
        properties: azure_data_cosmos::models::ContainerProperties,
        throughput: ThroughputProperties,
    ) -> ContainerFuture<'a> {
        Box::pin(async move {
            let container_id = properties.id.clone();
            self.create_container(db_client, properties, Some(throughput))
                .await?;

            // Create two clients with different preferred regions to ensure container is available in both
            let hub_client =
                Self::create_client_with_preferred_region(HUB_REGION, self.gateway_v2_disabled)
                    .await?;
            let satellite_client = Self::create_client_with_preferred_region(
                SATELLITE_REGION,
                self.gateway_v2_disabled,
            )
            .await?;

            let container_id = container_id.to_string();

            let db_id = db_client.id().to_owned();

            let hub_probe_client = hub_client.clone();
            let hub_db_id = db_id.clone();
            let hub_container_id = container_id.clone();
            retry_container_readiness(
                HUB_REGION.as_str(),
                CONTAINER_READINESS_ATTEMPT_TIMEOUT,
                CONTAINER_READINESS_RETRY_DELAY,
                None,
                container_readiness_timeout_error,
                |_| true,
                move || {
                    let client = hub_probe_client.clone();
                    let db_id = hub_db_id.clone();
                    let container_id = hub_container_id.clone();
                    async move {
                        let container = client
                            .database_client(&db_id)
                            .container_client(&*container_id, None)
                            .await?;
                        container.read(None).await?;
                        Ok::<_, azure_data_cosmos::CosmosError>(container)
                    }
                },
            )
            .await?;

            let satellite_probe_client = satellite_client.clone();
            let satellite_db_id = db_id.clone();
            let satellite_container_id = container_id.clone();
            retry_container_readiness(
                SATELLITE_REGION.as_str(),
                CONTAINER_READINESS_ATTEMPT_TIMEOUT,
                CONTAINER_READINESS_RETRY_DELAY,
                None,
                container_readiness_timeout_error,
                |_| true,
                move || {
                    let client = satellite_probe_client.clone();
                    let db_id = satellite_db_id.clone();
                    let container_id = satellite_container_id.clone();
                    async move {
                        let container = client
                            .database_client(&db_id)
                            .container_client(&*container_id, None)
                            .await?;
                        container.read(None).await?;
                        Ok::<_, azure_data_cosmos::CosmosError>(container)
                    }
                },
            )
            .await?;

            let original_db_client = db_client;
            let original_container_id = container_id.clone();
            let container = retry_container_readiness(
                "original client",
                CONTAINER_READINESS_ATTEMPT_TIMEOUT,
                CONTAINER_READINESS_RETRY_DELAY,
                Some(30),
                container_readiness_timeout_error,
                |_| true,
                move || {
                    let db_client = original_db_client;
                    let container_id = original_container_id.clone();
                    async move {
                        let container = db_client.container_client(&*container_id, None).await?;
                        container.read(None).await?;
                        Ok::<_, azure_data_cosmos::CosmosError>(container)
                    }
                },
            )
            .await?;

            #[cfg(test_category = "multi_write")]
            self.wait_for_satellite_data_plane_readiness(&db_id, &container_id)
                .await?;

            Ok(container)
        })
    }

    #[cfg(test_category = "multi_write")]
    async fn wait_for_satellite_data_plane_readiness(
        &self,
        db_id: &azure_data_cosmos::ResourceIdentity,
        container_id: &str,
    ) -> azure_data_cosmos::Result<()> {
        if targets_emulator() {
            return Ok(());
        }

        let auth_mode = AuthMode::from_env();
        let probe_client = self.client();
        let mut operation = azure_data_cosmos::options::OperationOptions::default();
        operation.excluded_regions =
            Some(azure_data_cosmos::options::ExcludedRegions::from_iter([
                HUB_REGION,
            ]));
        let options = azure_data_cosmos::options::ReadContainerOptions::default()
            .with_operation_options(operation.clone());
        let mut backoff = SATELLITE_READINESS_INITIAL_BACKOFF;
        let readiness_deadline = tokio::time::Instant::now() + SATELLITE_READINESS_BUDGET;

        for attempt in 1..=SATELLITE_READINESS_MAX_ATTEMPTS {
            if tokio::time::Instant::now() >= readiness_deadline {
                return Err(container_readiness_timeout_error(
                    SATELLITE_REGION.as_str(),
                    attempt,
                ));
            }

            let probe = async {
                let container = probe_client
                    .database_client(db_id.clone())
                    .container_client(container_id, None)
                    .await?;
                container.read(Some(options.clone())).await
            };

            match tokio::time::timeout(CONTAINER_READINESS_ATTEMPT_TIMEOUT, probe).await {
                Ok(Ok(response)) => {
                    let diagnostics = response.diagnostics();
                    let regions = diagnostics.regions_contacted();
                    if !regions.contains(&SATELLITE_REGION) || regions.contains(&HUB_REGION) {
                        return Err(azure_data_cosmos_driver::error::CosmosError::builder()
                            .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                            .with_message(format!(
                                "satellite data-plane readiness probe must contact {SATELLITE_REGION} without contacting {HUB_REGION}; contacted {regions:?}"
                            ))
                            .build()
                            .into());
                    }
                    break;
                }
                Ok(Err(error)) if transient_satellite_readiness_error(&error, auth_mode) => {
                    if attempt == SATELLITE_READINESS_MAX_ATTEMPTS {
                        return Err(error);
                    }

                    println!("waiting for container to be ready in {SATELLITE_REGION}: {error}");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(SATELLITE_READINESS_MAX_BACKOFF);
                }
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    if attempt < SATELLITE_READINESS_MAX_ATTEMPTS {
                        println!("container readiness probe timed out in {SATELLITE_REGION}");
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(SATELLITE_READINESS_MAX_BACKOFF);
                        continue;
                    }
                    return Err(container_readiness_timeout_error(
                        SATELLITE_REGION.as_str(),
                        attempt,
                    ));
                }
            }
        }

        // Phase 1 only proves the collection's *metadata* reached the satellite.
        // RBAC authorizes metadata (5301) and name-based data (5302) on separate
        // paths, and a point read can be served by any replica while a write must
        // reach the primary — so neither proves the failover write these tests
        // perform is authorized here yet. Probe the write path itself with a
        // delete of an id that cannot exist: it mutates nothing, is covered by
        // the same `items/*` grant as the upsert, and answers a bare 404 once the
        // name resolves in this region.
        let probe_id = format!("satellite-readiness-probe-{}", Uuid::new_v4());
        let probe_options = ItemWriteOptions::default().with_operation_options(operation);
        backoff = SATELLITE_READINESS_INITIAL_BACKOFF;

        for attempt in 1..=SATELLITE_READINESS_MAX_ATTEMPTS {
            if tokio::time::Instant::now() >= readiness_deadline {
                return Err(container_readiness_timeout_error(
                    SATELLITE_REGION.as_str(),
                    attempt,
                ));
            }

            let probe = async {
                let container = probe_client
                    .database_client(db_id.clone())
                    .container_client(container_id, None)
                    .await?;
                container
                    .delete_item(
                        PartitionKey::from(probe_id.clone()),
                        probe_id.as_str(),
                        Some(probe_options.clone()),
                    )
                    .await
            };

            let error = match tokio::time::timeout(CONTAINER_READINESS_ATTEMPT_TIMEOUT, probe).await
            {
                Ok(Ok(_)) => {
                    return Err(azure_data_cosmos_driver::error::CosmosError::builder()
                        .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                        .with_message(format!(
                            "satellite readiness probe deleted {probe_id}, which cannot exist"
                        ))
                        .build()
                        .into())
                }
                Ok(Err(error)) => error,
                Err(_) => {
                    if attempt == SATELLITE_READINESS_MAX_ATTEMPTS {
                        return Err(container_readiness_timeout_error(
                            SATELLITE_REGION.as_str(),
                            attempt,
                        ));
                    }

                    println!("write-path readiness probe timed out in {SATELLITE_REGION}");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(SATELLITE_READINESS_MAX_BACKOFF);
                    continue;
                }
            };

            if item_not_found(&error) {
                // Same routing guarantee phase 1 asserts: a probe that fell back
                // to the hub would prove nothing about the satellite.
                if let Some(diagnostics) = error.diagnostics() {
                    let regions = diagnostics.regions_contacted();
                    if !regions.contains(&SATELLITE_REGION) || regions.contains(&HUB_REGION) {
                        return Err(azure_data_cosmos_driver::error::CosmosError::builder()
                            .with_status(CosmosStatus::new(StatusCode::InternalServerError))
                            .with_message(format!(
                                "satellite write-path readiness probe must contact {SATELLITE_REGION} without contacting {HUB_REGION}; contacted {regions:?}"
                            ))
                            .build()
                            .into());
                    }
                }

                return Ok(());
            }

            if !satellite_probe_should_retry(&error, auth_mode)
                || attempt == SATELLITE_READINESS_MAX_ATTEMPTS
            {
                return Err(error);
            }

            println!("waiting for the write path to be ready in {SATELLITE_REGION}: {error}");
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(SATELLITE_READINESS_MAX_BACKOFF);
        }

        unreachable!("satellite readiness attempts are non-zero")
    }

    /// Creates a CosmosClient with a specific preferred region.
    async fn create_client_with_preferred_region(
        region: Region,
        gateway_v2_disabled: bool,
    ) -> Result<CosmosClient, BoxError> {
        let gateway_v2_disabled = gateway_v2_disabled || cfg!(test_category = "emulator_vnext");
        if AuthMode::from_env() == AuthMode::Aad {
            return Ok(
                build_aad_client_from_env(region, Vec::new(), None, gateway_v2_disabled)
                    .await?
                    .0,
            );
        }

        let env_var = std::env::var(CONNECTION_STRING_ENV_VAR)
            .unwrap_or_else(|_| EMULATOR_CONNECTION_STRING.to_string());

        let connection_string = if env_var == "emulator" {
            EMULATOR_CONNECTION_STRING
        } else {
            &env_var
        };

        let parsed: ConnectionString = connection_string.parse()?;

        let endpoint: azure_data_cosmos::AccountEndpoint = parsed.account_endpoint().parse()?;
        let runtime = CosmosRuntime::builder()
            .with_connection_pool(
                ConnectionPoolOptions::builder()
                    .with_gateway_v2_disabled(gateway_v2_disabled)
                    .with_server_certificate_validation(
                        ServerCertificateValidation::RequiredUnlessEmulator,
                    )
                    .build()?,
            )
            .build()
            .await?;

        Ok(
            retry_setup_dns("management client initialization", || async {
                let mut builder = CosmosClient::builder().with_runtime(runtime.clone());
                if let Some(options) = effective_binary_encoding(None) {
                    builder = builder.with_binary_encoding_options(options);
                }
                builder
                    .build(
                        azure_data_cosmos::AccountReference::with_authentication_key(
                            endpoint.clone(),
                            parsed.account_key().clone(),
                        ),
                        RoutingStrategy::ProximityTo(region.clone()),
                    )
                    .await
            })
            .await?,
        )
    }

    /// Builds a [`CosmosClient`] authenticated with an Entra ID (AAD) token
    /// credential, targeting the configured account endpoint.
    ///
    /// This is the entry point for AAD integration tests. The returned client
    /// performs data-plane operations under AAD; live resource lifecycle uses
    /// the implementation exposed by [`TestRunContext::resource_manager`].
    ///
    /// See [`build_aad_client_from_env`] for credential-selection details.
    pub async fn aad_client(
        &self,
    ) -> Result<(CosmosClient, Option<super::CredentialRecorder>), Box<dyn std::error::Error>> {
        build_aad_client_from_env(HUB_REGION, Vec::new(), None, self.gateway_v2_disabled).await
    }

    /// Cleans up test resources.
    ///
    /// This should be called at the end of a test run to delete any databases created during the test.
    /// If using [`TestClient::run`], this runs automatically with bounded DNS recovery.
    pub async fn cleanup(&self) -> Result<(), Box<dyn std::error::Error>> {
        if self.resource_manager().is_some() {
            self.delete_database(&self.db_name()).await?;
            return Ok(());
        }

        let query = Query::from(format!(
            "SELECT * FROM root r WHERE r.id LIKE 'auto-test-{}'",
            self.run_id
        ));
        let ids = retry_setup_dns("cleanup database enumeration", || async {
            let mut pager = self.client().query_databases(query.clone(), None).await?;
            let mut ids = Vec::new();
            while let Some(db) = pager.try_next().await? {
                if let Some(id) = db.id {
                    ids.push(id);
                }
            }
            Ok(ids)
        })
        .await?;

        // Now that we have a list of databases created by this test, we delete them.
        // We COULD choose not to delete them and instead validate that they were deleted, but this is what I've gone with for now.
        for id in ids {
            println!("Deleting left-over database: {}", id);
            let database = self.client().database_client(&id);
            retry_setup_dns("cleanup database deletion", || async {
                match database.delete(None).await {
                    Ok(_) => Ok(()),
                    Err(error) if error.status().status_code() == StatusCode::NotFound => Ok(()),
                    Err(error) => Err(error),
                }
            })
            .await?;
        }
        Ok(())
    }
}

fn database_name(db_client: &DatabaseClient) -> azure_data_cosmos::Result<&str> {
    db_client.name().ok_or_else(|| {
        azure_data_cosmos_driver::error::CosmosError::builder()
            .with_status(status_codes::CLIENT_INVALID_RESOURCE_ID)
            .with_message("test resource management requires a name-addressed database")
            .build()
    })
}

fn to_management_container_resource(
    properties: &azure_data_cosmos::models::ContainerProperties,
) -> azure_data_cosmos::Result<serde_json::Value> {
    const READ_ONLY_FIELDS: &[&str] = &[
        "_rid",
        "_self",
        "_etag",
        "_ts",
        "_docs",
        "_sprocs",
        "_triggers",
        "_udfs",
        "_conflicts",
    ];

    let mut resource = serde_json::to_value(properties).map_err(|error| {
        azure_data_cosmos_driver::error::CosmosError::builder()
            .with_status(status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
            .with_message("failed to serialize Cosmos container properties for ARM")
            .with_source(error)
            .build()
    })?;
    let resource = resource.as_object_mut().ok_or_else(|| {
        azure_data_cosmos_driver::error::CosmosError::builder()
            .with_status(status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
            .with_message("serialized Cosmos container properties were not an object")
            .build()
    })?;
    for field in READ_ONLY_FIELDS {
        resource.remove(*field);
    }
    Ok(serde_json::Value::Object(resource.clone()))
}

fn to_resource_throughput(
    throughput: &ThroughputProperties,
) -> azure_data_cosmos::Result<ResourceThroughput> {
    match throughput.autoscale_maximum() {
        Some(maximum) => Ok(ResourceThroughput::Autoscale {
            maximum,
            current: throughput.throughput(),
            increment_percent: throughput.autoscale_increment(),
        }),
        None => throughput
            .throughput()
            .map(ResourceThroughput::Manual)
            .ok_or_else(|| {
                azure_data_cosmos_driver::error::CosmosError::builder()
                    .with_status(status_codes::CLIENT_INVALID_RESOURCE_ID)
                    .with_message("throughput must specify either manual or autoscale RU/s")
                    .build()
            }),
    }
}

fn from_resource_throughput(
    throughput: ResourceThroughput,
) -> azure_data_cosmos::Result<ThroughputProperties> {
    match throughput {
        ResourceThroughput::Manual(value) => Ok(ThroughputProperties::manual(value)),
        ResourceThroughput::Autoscale {
            maximum,
            current,
            increment_percent,
        } => serde_json::from_value(serde_json::json!({
            "resource": "",
            "content": {
                "offerThroughput": current,
                "offerAutopilotSettings": {
                    "maxThroughput": maximum,
                    "autoUpgradePolicy": increment_percent.map(|increment_percent| serde_json::json!({
                        "throughputPolicy": {
                            "incrementPercent": increment_percent
                        }
                    }))
                }
            },
            "id": "",
            "offerResourceId": "",
            "offerType": "",
            "offerVersion": "V2"
        }))
        .map_err(|error| {
            azure_data_cosmos_driver::error::CosmosError::builder()
                .with_status(status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
                .with_message("failed to convert ARM throughput response")
                .with_source(error)
                .build()
        }),
    }
}

fn resource_manager_error(error: ResourceManagerError) -> CosmosError {
    azure_data_cosmos_driver::error::CosmosError::builder()
        .with_status(status_codes::TRANSPORT_GENERATED_503)
        .with_message("Cosmos test resource management failed")
        .with_source(error)
        .build()
}

fn configured_endpoint(
    auth: AuthMode,
    connection: Option<&ConnectionString>,
) -> Result<Option<url::Url>, BoxError> {
    let account_host = match auth {
        AuthMode::Aad => std::env::var(ACCOUNT_HOST_ENV_VAR)
            .ok()
            .filter(|s| !s.trim().is_empty()),
        AuthMode::Key => None,
    };
    let Some(value) = account_host
        .as_deref()
        .or_else(|| connection.map(ConnectionString::account_endpoint))
    else {
        return Ok(None);
    };
    let url = url::Url::parse(value)?;
    if url.host_str().is_none() || !matches!(url.scheme(), "http" | "https") {
        return Err("Cosmos test account endpoint must be an HTTP(S) URL with a host".into());
    }
    if !is_emulator_endpoint(&url) {
        if url.scheme() != "https" {
            return Err("live Cosmos test accounts require HTTPS".into());
        }
        if auth == AuthMode::Aad
            && std::env::var(CONNECTION_STRING_ENV_VAR).as_deref() == Ok("emulator")
        {
            return Err(
                format!("emulator shorthand conflicts with live {ACCOUNT_HOST_ENV_VAR}").into(),
            );
        }
    }
    Ok(Some(url))
}

fn is_emulator_endpoint(endpoint: &url::Url) -> bool {
    let host = endpoint
        .host_str()
        .expect("Cosmos test endpoint must have a host");
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
        || std::env::var("AZURE_COSMOS_EMULATOR_HOST")
            .is_ok_and(|value| host.eq_ignore_ascii_case(&value))
}

/// Returns `true` when the configured target is the Cosmos DB emulator rather
/// than a live Azure Cosmos DB account.
///
/// Checks the effective endpoint for the selected auth mode, including custom emulator hosts.
/// Defaults to `true` when no endpoint is configured, leaving missing-account handling to the harness.
pub fn targets_emulator() -> bool {
    let connection = configured_connection_string().expect("invalid Cosmos test connection string");
    configured_endpoint(AuthMode::from_env(), connection.as_ref())
        .expect("invalid Cosmos test account endpoint")
        .as_ref()
        .is_none_or(is_emulator_endpoint)
}

/// Builds a [`CosmosClient`] authenticated with an Entra ID (AAD) token
/// credential, reading the target account from `ACCOUNT_HOST` for live tests
/// and `AZURE_COSMOS_CONNECTION_STRING` for the emulator.
///
/// Credential selection is based on the target host:
/// - **Emulator** (loopback or `AZURE_COSMOS_EMULATOR_HOST`): uses [`CosmosEmulatorCredential`],
///   which mints the emulator's fake JWT signed with the account's master key,
///   and enables invalid-certificate acceptance. A [`CredentialRecorder`] is
///   returned so tests can assert the AAD path (not key auth) was exercised.
/// - **Live account**: uses `azure_core_test::credentials::from_env`, which
///   resolves to `AzurePipelinesCredential` in CI (matching the principal the
///   bicep grants the data-plane RBAC role to) and `DeveloperToolsCredential`
///   locally. No recorder is returned in this case.
///
/// `fault_rules` may be empty; pass rules to build the fault-injection variant
/// of the client so AAD legs exercise fault injection under AAD rather than key auth.
pub async fn build_aad_client_from_env(
    region: Region,
    fault_rules: Vec<std::sync::Arc<FaultInjectionRule>>,
    binary_encoding: Option<BinaryEncodingOptions>,
    gateway_v2_disabled: bool,
) -> Result<(CosmosClient, Option<super::CredentialRecorder>), Box<dyn std::error::Error>> {
    use super::CosmosEmulatorCredential;

    let gateway_v2_disabled = gateway_v2_disabled || cfg!(test_category = "emulator_vnext");
    let parsed = configured_connection_string()?;
    let url = configured_endpoint(AuthMode::Aad, parsed.as_ref())?.ok_or_else(|| {
        format!("{ACCOUNT_HOST_ENV_VAR} or {CONNECTION_STRING_ENV_VAR} must be set for AAD Cosmos tests")
    })?;
    let is_emulator = is_emulator_endpoint(&url);
    let endpoint = azure_data_cosmos::AccountEndpoint::from(url);

    let binary_encoding = effective_binary_encoding(binary_encoding);
    let strategy = RoutingStrategy::ProximityTo(region);

    let runtime = if is_emulator || gateway_v2_disabled {
        let mut connection_pool =
            ConnectionPoolOptions::builder().with_gateway_v2_disabled(gateway_v2_disabled);
        if is_emulator {
            connection_pool = connection_pool.with_server_certificate_validation(
                ServerCertificateValidation::RequiredUnlessEmulator,
            );
        }
        Some(
            CosmosRuntime::builder()
                .with_connection_pool(connection_pool.build()?)
                .build()
                .await?,
        )
    } else {
        None
    };

    let (credential, recorder): (
        std::sync::Arc<dyn azure_core::credentials::TokenCredential>,
        Option<super::CredentialRecorder>,
    ) = if is_emulator {
        // Sign the fake JWT with the same master key the emulator validates against.
        let master_key = parsed
            .as_ref()
            .ok_or("emulator AAD authentication requires a connection string")?
            .account_key()
            .secret()
            .to_string();
        let credential = std::sync::Arc::new(CosmosEmulatorCredential::with_master_key(master_key));
        let recorder = credential.recorder();
        (credential, Some(recorder))
    } else {
        (azure_core_test::credentials::from_env(None)?, None)
    };

    let build = || async {
        let mut builder = CosmosClient::builder();
        if let Some(options) = &binary_encoding {
            builder = builder.with_binary_encoding_options(options.clone());
        }
        if let Some(runtime) = &runtime {
            builder = builder.with_runtime(runtime.clone());
        }
        if !fault_rules.is_empty() {
            builder = builder.with_fault_injection_rules(fault_rules.clone())?;
        }
        let account = azure_data_cosmos::AccountReference::with_credential(
            endpoint.clone(),
            credential.clone(),
        );
        builder.build(account, strategy.clone()).await
    };
    let client = if fault_rules.is_empty() {
        retry_setup_dns("AAD client initialization", build).await
    } else {
        retry_fault_client_initialization(build, || {
            fault_rules
                .iter()
                .map(|rule| u64::from(rule.hit_count()))
                .sum()
        })
        .await
    }?;
    Ok((client, recorder))
}

#[cfg(test)]
mod tests {
    use super::{
        aad_token_invalid_issuer, combine_test_and_cleanup_results, data_plane_probe_should_retry,
        effective_binary_encoding, from_resource_throughput, item_not_found,
        partition_delete_skip_reason, rbac_name_based_data_not_ready, read_replication_pending,
        resolve_test_timeout, retry_container_readiness, retry_fault_client_initialization,
        retry_setup_dns, satellite_probe_should_retry, setup_dns_failure,
        to_management_container_resource, transient_satellite_readiness_error, AuthMode,
        BinaryEncodingOptions, ResourceThroughput, DEFAULT_RESOURCE_TEST_TIMEOUT,
        DEFAULT_TEST_TIMEOUT, FAULT_CLIENT_INITIALIZATION_TIMEOUT, SETUP_DNS_TIMEOUT,
    };
    use azure_core::http::StatusCode;
    use azure_data_cosmos::{
        models::ContainerProperties, CosmosError, CosmosStatus, SubStatusCode,
    };
    use azure_data_cosmos_driver::error::status_codes;
    use std::{
        cell::Cell,
        error::Error,
        future::pending,
        io,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
        time::Duration,
    };
    #[test]
    fn resource_lifecycle_uses_longer_default_timeout() {
        assert_eq!(resolve_test_timeout(None, false), DEFAULT_TEST_TIMEOUT);
        assert_eq!(
            resolve_test_timeout(None, true),
            DEFAULT_RESOURCE_TEST_TIMEOUT
        );

        let configured = Duration::from_secs(42);
        assert_eq!(resolve_test_timeout(Some(configured), false), configured);
        assert_eq!(resolve_test_timeout(Some(configured), true), configured);
    }

    #[test]
    fn partition_delete_skips_only_aad_live_targets() {
        assert!(partition_delete_skip_reason(AuthMode::Aad, false).is_some());
        for (auth, emulator) in [
            (AuthMode::Aad, true),
            (AuthMode::Key, false),
            (AuthMode::Key, true),
        ] {
            assert_eq!(partition_delete_skip_reason(auth, emulator), None);
        }
    }

    #[test]
    fn autoscale_throughput_preserves_service_values() {
        let throughput = from_resource_throughput(ResourceThroughput::Autoscale {
            maximum: 5000,
            current: Some(500),
            increment_percent: Some(42),
        })
        .unwrap();

        assert_eq!(throughput.throughput(), Some(500));
        assert_eq!(throughput.autoscale_maximum(), Some(5000));
        assert_eq!(throughput.autoscale_increment(), Some(42));
    }

    #[test]
    fn arm_container_resource_omits_service_metadata() {
        let properties: ContainerProperties = serde_json::from_value(serde_json::json!({
            "id": "container",
            "partitionKey": {"paths": ["/pk"], "kind": "Hash", "version": 2},
            "_rid": "rid",
            "_docs": "docs/",
            "geospatialConfig": {"type": "Geography"},
            "clientEncryptionPolicy": {"policyFormatVersion": 2}
        }))
        .unwrap();

        let resource = to_management_container_resource(&properties).unwrap();

        assert_eq!(resource["id"], "container");
        assert_eq!(resource["partitionKey"]["paths"][0], "/pk");
        assert!(resource.get("_rid").is_none());
        assert!(resource.get("_docs").is_none());
        assert_eq!(resource["geospatialConfig"]["type"], "Geography");
        assert_eq!(resource["clientEncryptionPolicy"]["policyFormatVersion"], 2);
    }

    #[test]
    fn cleanup_preserves_test_failure_and_fails_otherwise_successful_tests() {
        for (test_fails, cleanup_fails) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let test = if test_fails {
                Err("original test failure".into())
            } else {
                Ok(())
            };
            let cleanup = if cleanup_fails {
                Err("cleanup failure".into())
            } else {
                Ok(())
            };
            let result = combine_test_and_cleanup_results(test, cleanup);
            if test_fails {
                assert_eq!(result.unwrap_err().to_string(), "original test failure");
            } else if cleanup_fails {
                assert_eq!(result.unwrap_err().to_string(), "cleanup failure");
            } else {
                result.unwrap();
            }
        }
    }

    #[cfg(feature = "__internal_in_memory_emulator")]
    mod resource_dns {
        use super::super::TestRunContext;
        use azure_core::{credentials::Secret, http::StatusCode};
        use azure_data_cosmos::{
            fault_injection::{
                CustomResponseBuilder, FaultInjectionResultBuilder, FaultInjectionRuleBuilder,
            },
            models::ContainerProperties,
            options::Region,
            AccountReference, CosmosClient, CosmosRuntimeBuilder, RoutingStrategy,
        };
        use azure_data_cosmos_driver::{
            error::status_codes,
            in_memory_emulator::{InMemoryEmulatorHttpClient, VirtualAccountConfig, VirtualRegion},
        };
        use std::{sync::Arc, time::Duration};

        #[tokio::test(start_paused = true)]
        async fn container_setup_and_cleanup_recover_from_dns() {
            let rule = Arc::new(
                FaultInjectionRuleBuilder::new(
                    "resource-dns",
                    FaultInjectionResultBuilder::new()
                        .with_custom_response(
                            CustomResponseBuilder::new(StatusCode::ServiceUnavailable)
                                .with_sub_status(
                                    status_codes::substatus::TRANSPORT_DNS_FAILED.value(),
                                )
                                .build(),
                        )
                        .build(),
                )
                .build(),
            );
            rule.disable();
            let endpoint = "https://eastus.emulator.local";
            let emulator = Arc::new(InMemoryEmulatorHttpClient::new(
                VirtualAccountConfig::new(vec![VirtualRegion::new(
                    "East US",
                    endpoint.parse().unwrap(),
                )])
                .unwrap(),
            ));
            let client = CosmosClient::builder()
                .with_runtime(
                    CosmosRuntimeBuilder::from(
                        emulator.runtime_builder_with_fault_rules(vec![rule.clone()]),
                    )
                    .build()
                    .await
                    .unwrap(),
                )
                .build(
                    AccountReference::with_authentication_key(
                        endpoint.parse().unwrap(),
                        Secret::new("dGVzdGtleQ=="),
                    ),
                    RoutingStrategy::ProximityTo(Region::EAST_US),
                )
                .await
                .unwrap();
            let run = TestRunContext::new(client, None, None, Vec::new(), false);
            let database = run.create_db().await.unwrap();

            for cleanup in [false, true] {
                let hits = rule.hit_count();
                rule.enable();
                let recover = rule.clone();
                let recovery = tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    recover.disable();
                });
                let start = tokio::time::Instant::now();
                if cleanup {
                    run.cleanup().await.unwrap();
                } else {
                    let container = run
                        .create_container(
                            &database,
                            ContainerProperties::new("container", "/pk".into()),
                            None,
                        )
                        .await
                        .unwrap();
                    assert_eq!(container.read(None).await.unwrap().status(), StatusCode::Ok);
                }
                recovery.await.unwrap();
                assert!(rule.hit_count() > hits);
                assert!(start.elapsed() >= Duration::from_secs(2));
            }
            assert_eq!(
                database
                    .read(None)
                    .await
                    .unwrap_err()
                    .status()
                    .status_code(),
                StatusCode::NotFound,
            );
        }
    }

    fn dns_error() -> CosmosError {
        CosmosError::builder()
            .with_status(status_codes::TRANSPORT_CONNECTION_FAILED)
            .with_source(io::Error::other(
                "failed to lookup address information: nodename nor servname provided, or not known",
            ))
            .build()
    }

    fn connection_error() -> CosmosError {
        CosmosError::builder()
            .with_status(status_codes::TRANSPORT_CONNECTION_FAILED)
            .build()
    }

    struct UnavailableDns;

    impl reqwest::dns::Resolve for UnavailableDns {
        fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            Box::pin(async {
                Err(io::Error::other(
                    "failed to lookup address information: nodename nor servname provided, or not known",
                )
                .into())
            })
        }
    }

    #[tokio::test]
    async fn setup_dns_classification_recognizes_reqwest_source_chain() {
        let error = reqwest::Client::builder()
            .no_proxy()
            .dns_resolver(Arc::new(UnavailableDns))
            .build()
            .unwrap()
            .get("http://setup-dns.invalid")
            .send()
            .await
            .unwrap_err();
        assert!(error.is_connect());
        let error = CosmosError::builder()
            .with_status(status_codes::TRANSPORT_CONNECTION_FAILED)
            .with_source(error)
            .build();
        assert!(setup_dns_failure(&error));
    }

    #[test]
    fn setup_dns_classification_requires_resolver_evidence() {
        assert!(setup_dns_failure(&dns_error()));
        assert!(setup_dns_failure(
            &CosmosError::builder()
                .with_status(status_codes::TRANSPORT_GENERATED_503)
                .with_source(dns_error())
                .build()
        ));
        assert!(setup_dns_failure(
            &CosmosError::builder()
                .with_status(status_codes::TRANSPORT_DNS_FAILED)
                .build()
        ));

        for status in [
            CosmosStatus::new(StatusCode::Forbidden),
            CosmosStatus::new(StatusCode::Unauthorized),
            CosmosStatus::new(StatusCode::ServiceUnavailable),
            status_codes::TRANSPORT_CONNECTION_FAILED,
            status_codes::TRANSPORT_GENERATED_503,
        ] {
            assert!(!setup_dns_failure(
                &CosmosError::builder()
                    .with_status(status)
                    .with_message("dns error: failed to lookup address information: spoofed")
                    .with_source(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"))
                    .build()
            ));
        }
        assert!(!setup_dns_failure(
            &CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::Forbidden))
                .with_source(dns_error())
                .build()
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn setup_dns_recovery_returns_value_after_transient_failure() {
        let attempts = Cell::new(0);
        let start = tokio::time::Instant::now();
        let value = retry_setup_dns("test", || async {
            attempts.set(attempts.get() + 1);
            if attempts.get() < 3 {
                Err(dns_error())
            } else {
                Ok(42)
            }
        })
        .await
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(attempts.get(), 3);
        assert_eq!(start.elapsed(), Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn setup_dns_recovery_leaves_initial_operation_timeout_unchanged() {
        let start = tokio::time::Instant::now();
        retry_setup_dns("test", || async {
            tokio::time::sleep(SETUP_DNS_TIMEOUT * 2).await;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(start.elapsed(), SETUP_DNS_TIMEOUT * 2);
    }

    #[tokio::test(start_paused = true)]
    async fn setup_dns_recovery_preserves_persistent_failure() {
        let attempts = Cell::new(0);
        let start = tokio::time::Instant::now();
        let error = retry_setup_dns::<(), _, _>("test", || async {
            attempts.set(attempts.get() + 1);
            Err(dns_error())
        })
        .await
        .unwrap_err();
        assert_eq!(start.elapsed(), SETUP_DNS_TIMEOUT);
        assert_eq!(attempts.get(), 30);
        assert_eq!(error.status(), status_codes::TRANSPORT_CONNECTION_FAILED);
        assert!(error.source().unwrap().is::<io::Error>());
    }

    #[tokio::test(start_paused = true)]
    async fn setup_dns_recovery_does_not_retry_other_failures() {
        for status in [
            CosmosStatus::new(StatusCode::Forbidden).with_sub_status(5302),
            CosmosStatus::new(StatusCode::Unauthorized),
            CosmosStatus::new(StatusCode::BadRequest),
            CosmosStatus::new(StatusCode::ServiceUnavailable),
            status_codes::TRANSPORT_CONNECTION_FAILED,
            status_codes::TRANSPORT_GENERATED_503,
        ] {
            let attempts = Cell::new(0);
            let start = tokio::time::Instant::now();
            let error = retry_setup_dns::<(), _, _>("test", || async {
                attempts.set(attempts.get() + 1);
                Err(CosmosError::builder().with_status(status).build())
            })
            .await
            .unwrap_err();
            assert_eq!(error.status(), status);
            assert_eq!(attempts.get(), 1);
            assert_eq!(start.elapsed(), Duration::ZERO);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn setup_dns_recovery_stops_on_non_dns_error() {
        let attempts = Cell::new(0);
        let error = retry_setup_dns::<(), _, _>("test", || async {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                Err(dns_error())
            } else {
                Err(CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::Forbidden))
                    .build())
            }
        })
        .await
        .unwrap_err();
        assert_eq!(error.status().status_code(), StatusCode::Forbidden);
        assert_eq!(attempts.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn setup_dns_recovery_bounds_hanging_retry() {
        let attempts = Cell::new(0);
        let start = tokio::time::Instant::now();
        let error = retry_setup_dns::<(), _, _>("test", || async {
            attempts.set(attempts.get() + 1);
            if attempts.get() == 1 {
                Err(dns_error())
            } else {
                pending().await
            }
        })
        .await
        .unwrap_err();
        assert_eq!(start.elapsed(), SETUP_DNS_TIMEOUT);
        assert_eq!(attempts.get(), 2);
        assert!(setup_dns_failure(&error));
    }

    #[tokio::test(start_paused = true)]
    async fn fault_client_initialization_recovers_from_unrelated_connection_failure() {
        let attempts = Cell::new(0);
        let start = tokio::time::Instant::now();
        let value = retry_fault_client_initialization(
            || async {
                attempts.set(attempts.get() + 1);
                if attempts.get() < 3 {
                    Err(connection_error())
                } else {
                    Ok(42)
                }
            },
            || 0,
        )
        .await
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(attempts.get(), 3);
        assert_eq!(start.elapsed(), Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn fault_client_initialization_does_not_retry_injected_failure() {
        let attempts = Cell::new(0);
        let fault_hits = Cell::new(0u64);
        let error = retry_fault_client_initialization::<(), _, _, _>(
            || async {
                attempts.set(attempts.get() + 1);
                fault_hits.set(fault_hits.get() + 1);
                Err(connection_error())
            },
            || fault_hits.get(),
        )
        .await
        .unwrap_err();
        assert_eq!(error.status(), status_codes::TRANSPORT_CONNECTION_FAILED);
        assert_eq!(attempts.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn fault_client_initialization_does_not_retry_service_failure() {
        let attempts = Cell::new(0);
        let error = retry_fault_client_initialization::<(), _, _, _>(
            || async {
                attempts.set(attempts.get() + 1);
                Err(CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::ServiceUnavailable))
                    .build())
            },
            || 0,
        )
        .await
        .unwrap_err();
        assert_eq!(error.status().status_code(), StatusCode::ServiceUnavailable);
        assert_eq!(attempts.get(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn fault_client_initialization_bounds_hanging_retry() {
        let attempts = Cell::new(0);
        let start = tokio::time::Instant::now();
        let error = retry_fault_client_initialization::<(), _, _, _>(
            || async {
                attempts.set(attempts.get() + 1);
                if attempts.get() == 1 {
                    Err(connection_error())
                } else {
                    pending().await
                }
            },
            || 0,
        )
        .await
        .unwrap_err();
        assert_eq!(error.status(), status_codes::TRANSPORT_CONNECTION_FAILED);
        assert_eq!(attempts.get(), 2);
        assert_eq!(start.elapsed(), FAULT_CLIENT_INITIALIZATION_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn fault_client_initialization_bounds_hanging_initial_attempt() {
        let attempts = Cell::new(0);
        let start = tokio::time::Instant::now();
        let error = retry_fault_client_initialization::<(), _, _, _>(
            || async {
                attempts.set(attempts.get() + 1);
                pending().await
            },
            || 0,
        )
        .await
        .unwrap_err();
        assert_eq!(error.status(), status_codes::TRANSPORT_CONNECTION_FAILED);
        assert_eq!(
            error.to_string(),
            "503/20010: fault client initialization timed out"
        );
        assert_eq!(attempts.get(), 1);
        assert_eq!(start.elapsed(), FAULT_CLIENT_INITIALIZATION_TIMEOUT);
    }

    #[test]
    #[cfg(any(
        test_category = "emulator_vnext",
        test_category = "emulator_vnext_gateway_v2"
    ))]
    fn vnext_encoding_default_preserves_explicit_overrides() {
        let selected = cfg!(test_category = "emulator_vnext_binary");
        assert_eq!(effective_binary_encoding(None).unwrap().enabled, selected);
        assert_eq!(
            effective_binary_encoding(Some(BinaryEncodingOptions::new().with_enabled(!selected)))
                .unwrap()
                .enabled,
            !selected
        );
    }

    fn error_with_status(status: StatusCode, sub_status: SubStatusCode) -> CosmosError {
        azure_data_cosmos_driver::error::CosmosError::builder()
            .with_status(CosmosStatus::new(status).with_sub_status(sub_status.value()))
            .with_message("test error")
            .build()
    }

    #[test]
    fn aad_invalid_issuer_requires_401_5007() {
        assert!(aad_token_invalid_issuer(&error_with_status(
            StatusCode::Unauthorized,
            SubStatusCode::new(5007),
        )));
        assert!(!aad_token_invalid_issuer(&error_with_status(
            StatusCode::Unauthorized,
            azure_data_cosmos_driver::error::status_codes::substatus::AAD_TOKEN_EXPIRED,
        )));
        assert!(!aad_token_invalid_issuer(&error_with_status(
            StatusCode::NotFound,
            SubStatusCode::new(5007),
        )));
    }

    /// 5302 is the *name-based data* RBAC failure. 5301 (metadata) must not be
    /// treated as transient: metadata is what the container-read probe already
    /// covers, so tolerating it would hide a genuine permission problem.
    #[test]
    fn rbac_not_ready_requires_403_5302() {
        assert!(rbac_name_based_data_not_ready(&error_with_status(
            StatusCode::Forbidden,
            SubStatusCode::new(5302),
        )));
        assert!(!rbac_name_based_data_not_ready(&error_with_status(
            StatusCode::Forbidden,
            SubStatusCode::new(5301),
        )));
        assert!(!rbac_name_based_data_not_ready(&error_with_status(
            StatusCode::Unauthorized,
            SubStatusCode::new(5302),
        )));
    }

    #[test]
    fn data_plane_readiness_retries_aad_propagation_without_global_auth_mode() {
        assert!(data_plane_probe_should_retry(&error_with_status(
            StatusCode::Unauthorized,
            SubStatusCode::new(5007),
        )));
        assert!(data_plane_probe_should_retry(&error_with_status(
            StatusCode::Forbidden,
            SubStatusCode::new(5302),
        )));
        assert!(data_plane_probe_should_retry(&error_with_status(
            StatusCode::ServiceUnavailable,
            SubStatusCode::new(0),
        )));
        assert!(!data_plane_probe_should_retry(&error_with_status(
            StatusCode::Forbidden,
            SubStatusCode::new(5301),
        )));
    }

    #[test]
    fn satellite_readiness_retries_only_expected_transient_errors() {
        let create_in_progress = error_with_status(
            StatusCode::NotFound,
            azure_data_cosmos_driver::error::status_codes::substatus::COLLECTION_CREATE_IN_PROGRESS,
        );
        let owner_not_found = error_with_status(
            StatusCode::NotFound,
            azure_data_cosmos_driver::error::status_codes::substatus::OWNER_RESOURCE_NOT_FOUND,
        );
        let aad_invalid_issuer =
            error_with_status(StatusCode::Unauthorized, SubStatusCode::new(5007));
        let rbac_not_ready = error_with_status(StatusCode::Forbidden, SubStatusCode::new(5302));
        let read_session_not_available = error_with_status(
            StatusCode::NotFound,
            azure_data_cosmos_driver::error::status_codes::substatus::READ_SESSION_NOT_AVAILABLE,
        );

        for auth_mode in [AuthMode::Key, AuthMode::Aad] {
            assert!(transient_satellite_readiness_error(
                &create_in_progress,
                auth_mode
            ));
            assert!(transient_satellite_readiness_error(
                &owner_not_found,
                auth_mode
            ));
            assert!(!transient_satellite_readiness_error(
                &read_session_not_available,
                auth_mode
            ));
        }

        assert!(transient_satellite_readiness_error(
            &aad_invalid_issuer,
            AuthMode::Aad
        ));
        assert!(!transient_satellite_readiness_error(
            &aad_invalid_issuer,
            AuthMode::Key
        ));

        // Key auth never consults RBAC, so a 403/5302 there is a real failure
        // rather than propagation lag.
        assert!(transient_satellite_readiness_error(
            &rbac_not_ready,
            AuthMode::Aad
        ));
        assert!(!transient_satellite_readiness_error(
            &rbac_not_ready,
            AuthMode::Key
        ));
    }

    /// The success signal must be a *bare* 404. `404/1002` in particular is
    /// asserted above to be non-transient, so if it were read as "ready" the
    /// probe would pass on a satellite that cannot serve the session yet.
    #[test]
    fn item_not_found_requires_a_bare_404() {
        assert!(item_not_found(&error_with_status(
            StatusCode::NotFound,
            SubStatusCode::new(0),
        )));
        assert!(!item_not_found(&error_with_status(
            StatusCode::NotFound,
            azure_data_cosmos_driver::error::status_codes::substatus::READ_SESSION_NOT_AVAILABLE,
        )));
        assert!(!item_not_found(&error_with_status(
            StatusCode::NotFound,
            azure_data_cosmos_driver::error::status_codes::substatus::COLLECTION_CREATE_IN_PROGRESS,
        )));
        assert!(!item_not_found(&error_with_status(
            StatusCode::Forbidden,
            SubStatusCode::new(0),
        )));
        assert!(!item_not_found(
            &CosmosError::builder()
                .with_status(status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE)
                .build()
        ));
    }

    #[test]
    fn read_replication_pending_recognizes_only_the_session_wrapper() {
        for status in [
            CosmosStatus::new(StatusCode::NotFound),
            status_codes::READ_SESSION_NOT_AVAILABLE,
            status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE,
        ] {
            assert!(read_replication_pending(status), "{status}");
        }
        for status in [
            CosmosStatus::new(StatusCode::ServiceUnavailable),
            status_codes::TRANSPORT_IO_FAILED,
            status_codes::CLIENT_WRITE_FORBIDDEN,
            status_codes::CLIENT_DATABASE_ACCOUNT_NOT_FOUND,
            CosmosStatus::new(StatusCode::Forbidden),
        ] {
            assert!(!read_replication_pending(status), "{status}");
        }
    }

    /// The probe issues a real write, so load-shedding responses must not fail
    /// container creation for the whole suite.
    #[test]
    fn probe_retries_load_shedding_on_top_of_readiness_errors() {
        for status in [
            StatusCode::TooManyRequests,
            StatusCode::ServiceUnavailable,
            StatusCode::Gone,
        ] {
            assert!(
                satellite_probe_should_retry(
                    &error_with_status(status, SubStatusCode::new(0)),
                    AuthMode::Key
                ),
                "{status:?} says nothing about readiness and must be retried"
            );
        }

        assert!(satellite_probe_should_retry(
            &error_with_status(
                StatusCode::NotFound,
                azure_data_cosmos_driver::error::status_codes::substatus::COLLECTION_CREATE_IN_PROGRESS
            ),
            AuthMode::Key
        ));
        assert!(!satellite_probe_should_retry(
            &error_with_status(StatusCode::BadRequest, SubStatusCode::new(0)),
            AuthMode::Key
        ));
    }

    #[tokio::test]
    async fn container_readiness_retries_timeout_and_error() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();

        let result = retry_container_readiness(
            "test-region",
            Duration::from_millis(10),
            Duration::ZERO,
            None,
            |_, _| "timed out",
            |_| true,
            move || {
                let count = count.clone();
                async move {
                    match count.fetch_add(1, Ordering::SeqCst) {
                        0 => pending::<Result<usize, &'static str>>().await,
                        1 => Err("not ready"),
                        _ => Ok(42),
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(result, 42);
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn container_readiness_returns_last_error_after_attempt_limit() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();

        let error = retry_container_readiness(
            "test-region",
            Duration::from_millis(10),
            Duration::ZERO,
            Some(2),
            |_, _| "timed out",
            |_| true,
            move || {
                let count = count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>("permanent failure")
                }
            },
        )
        .await
        .unwrap_err();

        assert_eq!(error, "permanent failure");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn container_readiness_bounds_timeout_only_failures() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let count = attempts.clone();

        let error = retry_container_readiness(
            "test-region",
            Duration::from_millis(10),
            Duration::ZERO,
            Some(2),
            |_, attempts| match attempts {
                2 => "timed out after two attempts",
                _ => unreachable!(),
            },
            |_| true,
            move || {
                let count = count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    pending::<Result<(), &'static str>>().await
                }
            },
        )
        .await
        .unwrap_err();

        assert_eq!(error, "timed out after two attempts");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }
}
