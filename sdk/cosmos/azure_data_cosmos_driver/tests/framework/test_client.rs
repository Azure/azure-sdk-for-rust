// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Driver test client for emulator and live E2E tests.

use azure_core::http::StatusCode;
use azure_data_cosmos_driver::error::status_codes::substatus;
#[cfg(feature = "fault_injection")]
use azure_data_cosmos_driver::fault_injection::FaultInjectionRule;
#[cfg(feature = "unstable_patch")]
use azure_data_cosmos_driver::options::PatchStrategy;
use azure_data_cosmos_driver::{
    diagnostics::{DiagnosticsContext, PipelineKind, TransportSecurity},
    driver::CosmosDriverRuntime,
    error::{status_codes, CosmosError},
    models::{
        AccountReference, ConnectionString, ContainerReference, CosmosOperation, CosmosResponse,
        DatabaseReference, ItemReference, PartitionKey, PartitionKeyValue,
    },
    options::{
        AvailabilityStrategy, ConnectionPoolOptions, DriverOptions, DriverOptionsBuilder,
        ExcludedRegions, OperationOptions, OperationOptionsBuilder, PartitionFailoverOptions,
        Region, ServerCertificateValidation,
    },
    CosmosDriver, SubStatusCode,
};
use serde::Serialize;
use std::{error::Error, future::Future, sync::Arc, time::Duration};
use tokio::sync::OnceCell;
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

use super::env::{
    get_test_mode, is_azure_pipelines, CosmosTestMode, CONNECTION_STRING_ENV_VAR,
    EMULATOR_CONNECTION_STRING, GATEWAY_V2_ENDPOINT_ENV_VAR, GATEWAY_V2_KEY_ENV_VAR,
    GATEWAY_V2_MULTI_REGION_ENDPOINT_ENV_VAR, GATEWAY_V2_MULTI_REGION_KEY_ENV_VAR,
};
use super::resource_manager::{resource_manager_from_env, ResourceManager};

#[path = "../../../test_support/metadata_setup.rs"]
mod metadata_setup;

/// Applies the runtime-level test defaults every framework-built
/// [`CosmosDriverRuntime`] shares.
///
/// The vNext matrix selects the encoding default; explicit higher-layer options still win.
fn runtime_operation_options(options: OperationOptions) -> OperationOptions {
    #[cfg(any(
        test_category = "emulator_vnext",
        test_category = "emulator_vnext_gateway_v2"
    ))]
    let options = {
        let mut options = options;
        if options.binary_encoding.is_none() {
            options.binary_encoding = Some(
                azure_data_cosmos_driver::options::BinaryEncodingOptions::new()
                    .with_enabled(cfg!(test_category = "emulator_vnext_binary")),
            );
        }
        options
    };
    options
}

/// Identifies transient errors while newly seeded resources reach regional gateways.
pub fn is_regional_readiness_error(error: &CosmosError) -> bool {
    let status = error.status();
    if status == status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE {
        return true;
    }
    match status.status_code() {
        StatusCode::Forbidden => status.sub_status() == Some(SubStatusCode::new(5302)),
        StatusCode::Unauthorized => error.to_string().contains(
            "The MAC signature found in the HTTP request is not the same as the computed signature",
        ),
        StatusCode::NotFound => {
            matches!(
                status.sub_status().map(u16::from),
                None | Some(0 | 1002 | 1013)
            )
        }
        _ => false,
    }
}

async fn wait_for_region_readiness<T, F, Fut>(
    region: &Region,
    mut probe: F,
) -> Result<T, Box<dyn Error>>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, CosmosError>>,
{
    let timeout = Duration::from_secs(30);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last_error = None;
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout_at(deadline, probe()).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(error)) if is_regional_readiness_error(&error) => {
                tracing::info!(?region, %error, "waiting for seeded data in region");
                last_error = Some(error);
            }
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => break,
        }
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + Duration::from_millis(500)).min(deadline),
        )
        .await;
    }
    Err(format!(
        "readiness of region {region:?} timed out after {timeout:?}; last error: {last_error:?}"
    )
    .into())
}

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

/// A test client that provides access to a Cosmos DB driver for testing.
pub struct DriverTestClient {
    runtime: Arc<CosmosDriverRuntime>,
    account: AccountReference,
    resource_manager: Option<ResourceManager>,
    /// Driver-level preferred regions applied to the context's drivers. Empty by
    /// default; populated by [`run_with_unique_db_and_hedging`] for the
    /// hedging path, which requires application-preferred regions to be set
    /// per Spec 0009: Cross-region hedging, §5.2.
    preferred_regions: Vec<Region>,
    /// Driver-level fault-injection rules applied to every driver created by
    /// the per-operation helpers. Empty by default; populated by the
    /// fault-injection entry points (`from_env_with_fault_injection`,
    /// `run_with_fault_injection`, etc.) so that FI rules are configured on
    /// each driver rather than on the shared runtime.
    #[cfg(feature = "fault_injection")]
    fault_injection_rules: Vec<Arc<FaultInjectionRule>>,
    /// Driver-level partition-failover / PPCB options applied to every driver
    /// created by the per-operation helpers. `None` means the driver inherits
    /// the [`PartitionFailoverOptions::default`] values; populated by the
    /// `run_with_unique_db_and_fault_injection_partition_failover_options`
    /// entry point so PPCB-tuning tests can configure thresholds and sweep
    /// intervals at the driver layer (where these knobs now live).
    partition_failover_options: Option<PartitionFailoverOptions>,
}

/// Resolved test environment containing account and connection pool configuration.
pub struct TestEnv {
    pub account: AccountReference,
    pub connection_pool: ConnectionPoolOptions,
    pub resource_manager: Option<ResourceManager>,
}

const ACCOUNT_HOST_ENV_VAR: &str = "ACCOUNT_HOST";
const AUTH_MODE_ENV_VAR: &str = "AZURE_COSMOS_AUTH_MODE";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ManagementContainerResource<'a> {
    id: &'a str,
    partition_key: ManagementPartitionKey<'a>,
}

#[derive(Serialize)]
struct ManagementPartitionKey<'a> {
    paths: &'a [&'a str],
    kind: &'a str,
    version: u8,
}

#[cfg(feature = "fault_injection")]
struct DisabledFaultInjectionRules(Vec<(Arc<FaultInjectionRule>, bool)>);

#[cfg(feature = "fault_injection")]
impl DisabledFaultInjectionRules {
    fn new(rules: &[Arc<FaultInjectionRule>]) -> Self {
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

#[cfg(feature = "fault_injection")]
impl Drop for DisabledFaultInjectionRules {
    fn drop(&mut self) {
        for (rule, was_enabled) in &self.0 {
            if *was_enabled {
                rule.enable();
            }
        }
    }
}

pub async fn probe_driver_data_plane_ready(
    driver: &CosmosDriver,
    container: &ContainerReference,
    partition_key_component_count: usize,
) -> Result<(), CosmosError> {
    const MAX_ATTEMPTS: usize = 20;
    const RETRY_DELAY: Duration = Duration::from_millis(500);

    let probe_id = format!("data-plane-readiness-probe-{}", Uuid::new_v4());
    let partition_key = PartitionKey::try_from(
        (0..partition_key_component_count)
            .map(|_| PartitionKeyValue::from(probe_id.clone()))
            .collect::<Vec<_>>(),
    )?;

    for attempt in 1..=MAX_ATTEMPTS {
        let item = ItemReference::from_name(container, partition_key.clone(), probe_id.clone());
        let outcome = driver
            .execute_singleton_operation(
                CosmosOperation::delete_item(item),
                OperationOptions::default(),
            )
            .await;
        match outcome {
            Ok(response) => {
                return Err(CosmosError::builder()
                    .with_status(response.status())
                    .with_message(format!(
                        "driver data-plane readiness probe unexpectedly deleted {probe_id}"
                    ))
                    .build());
            }
            Err(error)
                if error.status().status_code() == StatusCode::NotFound
                    && error
                        .status()
                        .sub_status()
                        .is_none_or(|sub_status| sub_status.value() == 0) =>
            {
                return Ok(());
            }
            Err(error) => {
                let status = error.status();
                let retryable = (status.status_code() == StatusCode::Unauthorized
                    && status.sub_status() == Some(SubStatusCode::new(5007)))
                    || (status.status_code() == StatusCode::Forbidden
                        && status.sub_status() == Some(SubStatusCode::new(5302)))
                    || (status.status_code() == StatusCode::NotFound
                        && status.sub_status() == Some(substatus::COLLECTION_CREATE_IN_PROGRESS))
                    || (status.status_code() == StatusCode::NotFound
                        && status.sub_status() == Some(substatus::OWNER_RESOURCE_NOT_FOUND))
                    || matches!(
                        status.status_code(),
                        StatusCode::TooManyRequests
                            | StatusCode::ServiceUnavailable
                            | StatusCode::Gone
                    );
                if !retryable || attempt == MAX_ATTEMPTS {
                    return Err(error);
                }
            }
        }

        tokio::time::sleep(RETRY_DELAY).await;
    }

    unreachable!("the final probe attempt returns above")
}

pub async fn resolve_driver_container_ready(
    driver: &CosmosDriver,
    database_name: &str,
    container_name: &str,
) -> Result<ContainerReference, CosmosError> {
    const MAX_ATTEMPTS: usize = 60;
    const RETRY_DELAY: Duration = Duration::from_millis(500);

    for attempt in 1..=MAX_ATTEMPTS {
        match driver
            .resolve_container_by_name(database_name, container_name, OperationOptions::default())
            .await
        {
            Ok(container) => return Ok(container),
            Err(error)
                if error.status().status_code() == StatusCode::NotFound
                    && matches!(
                        error.status().sub_status(),
                        Some(
                            substatus::COLLECTION_CREATE_IN_PROGRESS
                                | substatus::OWNER_RESOURCE_NOT_FOUND
                        )
                    )
                    && attempt < MAX_ATTEMPTS =>
            {
                tokio::time::sleep(RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }

    unreachable!("the final container resolution attempt returns above")
}

/// Resolves the test environment from environment variables.
///
/// Returns `Ok(None)` if the environment is not configured and tests should be skipped.
pub fn resolve_test_env() -> Result<Option<TestEnv>, Box<dyn Error>> {
    let _ = tracing_subscriber::fmt::fmt()
        .with_env_filter(test_env_filter())
        .try_init();

    let test_mode = get_test_mode();
    if test_mode == CosmosTestMode::Skipped {
        return Ok(None);
    }

    // For `test_category = "gateway_v2"` and `"gateway_v2_multi_region"` builds,
    // the ARM-provisioned `AZURE_COSMOS_CONNECTION_STRING` account does NOT
    // advertise a Gateway 2.0 endpoint. Fault-injection rules scoped to
    // `TransportKind::GatewayV2` will therefore never fire against it. Use the
    // pre-provisioned Gateway 2.0 account whose credentials are surfaced in
    // `AZURE_COSMOS_GW_V2_ENDPOINT` / `AZURE_COSMOS_GW_V2_KEY` by
    // `sdk/cosmos/ci.yml`. We deliberately do NOT fall back to the standard
    // connection string here — running gateway_v2 tests against a non-Gateway-2.0
    // account would silently produce confusing failures (transport-kind-gated
    // fault rules would never match).
    #[cfg(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    ))]
    {
        return resolve_gateway_v2_env(test_mode);
    }

    #[cfg(not(any(
        test_category = "gateway_v2",
        test_category = "gateway_v2_multi_region"
    )))]
    {
        if std::env::var(AUTH_MODE_ENV_VAR).is_ok_and(|value| value.eq_ignore_ascii_case("aad")) {
            let endpoint = std::env::var(ACCOUNT_HOST_ENV_VAR)
                .ok()
                .filter(|value| !value.trim().is_empty());
            let Some(endpoint) = endpoint else {
                if test_mode == CosmosTestMode::Required || is_azure_pipelines() {
                    panic!("{ACCOUNT_HOST_ENV_VAR} is not set but AAD test mode is required");
                }
                return Ok(None);
            };
            let credential = azure_core_test::credentials::from_env(None)?;
            let account = AccountReference::with_credential(endpoint.parse()?, credential.clone());
            return Ok(Some(TestEnv {
                account,
                connection_pool: ConnectionPoolOptions::builder().build()?,
                resource_manager: Some(resource_manager_from_env(credential)?),
            }));
        }

        let connection_string = match std::env::var(CONNECTION_STRING_ENV_VAR) {
            Ok(val) if val.to_lowercase() == "emulator" => EMULATOR_CONNECTION_STRING.to_string(),
            Ok(val) => val,
            Err(_) => {
                if test_mode == CosmosTestMode::Required || is_azure_pipelines() {
                    panic!(
                        "{} is not set but test mode is required",
                        CONNECTION_STRING_ENV_VAR
                    );
                }
                return Ok(None);
            }
        };

        let conn_str: ConnectionString = connection_string.parse()?;
        let endpoint = conn_str.account_endpoint().parse()?;
        let key = conn_str.account_key().secret().to_string();
        let account = AccountReference::with_account_key(endpoint, key);

        let mut connection_pool_builder = ConnectionPoolOptions::builder();
        #[cfg(test_category = "emulator_vnext")]
        {
            connection_pool_builder = connection_pool_builder.with_gateway_v2_disabled(true);
        }
        if connection_string.eq_ignore_ascii_case(EMULATOR_CONNECTION_STRING) {
            connection_pool_builder = connection_pool_builder.with_server_certificate_validation(
                ServerCertificateValidation::RequiredUnlessEmulator,
            );
        }
        let connection_pool = connection_pool_builder.build()?;

        Ok(Some(TestEnv {
            account,
            connection_pool,
            resource_manager: None,
        }))
    }
}

/// Builds a [`TestEnv`] from the pre-provisioned Gateway 2.0 account
/// credentials.
///
/// Picks the endpoint/key pair based on the active `test_category`:
///
/// * `test_category = "gateway_v2_multi_region"` →
///   `AZURE_COSMOS_GW_V2_MULTI_REGION_ENDPOINT` /
///   `AZURE_COSMOS_GW_V2_MULTI_REGION_KEY` (a multi-region GW_V2 account).
/// * `test_category = "gateway_v2"` →
///   `AZURE_COSMOS_GW_V2_ENDPOINT` / `AZURE_COSMOS_GW_V2_KEY` (a single-region
///   GW_V2 account).
///
/// Returns `Ok(None)` when both env vars are missing or empty in local-dev
/// mode (the caller's `cfg` block returns `Ok(None)` directly). Panics on
/// Azure Pipelines or `Required` test mode when only one of the two vars is
/// set — that's a misconfigured pipeline rather than an intentional skip.
#[cfg(any(
    test_category = "gateway_v2",
    test_category = "gateway_v2_multi_region"
))]
fn resolve_gateway_v2_env(test_mode: CosmosTestMode) -> Result<Option<TestEnv>, Box<dyn Error>> {
    fn read(name: &str) -> Option<String> {
        std::env::var(name).ok().filter(|v| !v.trim().is_empty())
    }

    // Multi-region tests need a multi-region GW_V2 account; single-region
    // tests use the single-region account. Both fall back to "no GW_V2
    // env vars set" rather than crossing wires between pools.
    #[cfg(test_category = "gateway_v2_multi_region")]
    let (endpoint_var, key_var) = (
        GATEWAY_V2_MULTI_REGION_ENDPOINT_ENV_VAR,
        GATEWAY_V2_MULTI_REGION_KEY_ENV_VAR,
    );
    #[cfg(all(
        test_category = "gateway_v2",
        not(test_category = "gateway_v2_multi_region")
    ))]
    let (endpoint_var, key_var) = (GATEWAY_V2_ENDPOINT_ENV_VAR, GATEWAY_V2_KEY_ENV_VAR);

    let endpoint = read(endpoint_var);
    let key = read(key_var);

    match (endpoint, key) {
        (Some(endpoint), Some(key)) => {
            let normalized = normalize_gateway_v2_endpoint(&endpoint);
            let endpoint = normalized
                .parse()
                .map_err(|e: url::ParseError| -> Box<dyn Error> {
                    format!(
                        "{} value {:?} (normalized to {:?}) is not a valid URL: {}",
                        endpoint_var, endpoint, normalized, e,
                    )
                    .into()
                })?;
            let account = AccountReference::with_account_key(endpoint, key);
            let connection_pool = ConnectionPoolOptions::builder().build()?;
            Ok(Some(TestEnv {
                account,
                connection_pool,
                resource_manager: None,
            }))
        }
        (None, None) => {
            if test_mode == CosmosTestMode::Required || is_azure_pipelines() {
                panic!(
                    "{} / {} are not set but test_category=\"gateway_v2\" requires a \
                     pre-provisioned Gateway 2.0 account",
                    endpoint_var, key_var,
                );
            }
            Ok(None)
        }
        (endpoint, key) => panic!(
            "exactly one of {} / {} is set ({}={}, {}={}); both must be present \
             for test_category=\"gateway_v2\"",
            endpoint_var,
            key_var,
            endpoint_var,
            if endpoint.is_some() { "set" } else { "unset" },
            key_var,
            if key.is_some() { "set" } else { "unset" },
        ),
    }
}

/// Normalizes a Gateway 2.0 endpoint string so it can be parsed by `Url::parse`:
/// trims whitespace, prepends `https://` when no scheme is present, and appends a
/// trailing `/` to match Cosmos's canonical `https://<host>/` form.
#[cfg(any(
    test_category = "gateway_v2",
    test_category = "gateway_v2_multi_region"
))]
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

impl DriverTestClient {
    /// Creates a new test client from environment variables.
    ///
    /// Uses `ACCOUNT_HOST` plus the standard test token credential when
    /// `AZURE_COSMOS_AUTH_MODE=aad`; otherwise resolves the emulator or live
    /// account from `AZURE_COSMOS_CONNECTION_STRING`.
    ///
    /// Returns `None` if:
    /// - The environment variable is not set and test mode is not "required"
    /// - The test mode is "skipped"
    pub async fn from_env() -> Result<Option<Self>, Box<dyn Error>> {
        let Some(env) = resolve_test_env()? else {
            return Ok(None);
        };

        let runtime = CosmosDriverRuntime::builder()
            .with_connection_pool(env.connection_pool)
            .with_default_operation_options(runtime_operation_options(OperationOptions::default()))
            .build()
            .await?;

        Ok(Some(Self {
            runtime,
            account: env.account,
            resource_manager: env.resource_manager,
            preferred_regions: Vec::new(),
            #[cfg(feature = "fault_injection")]
            fault_injection_rules: Vec::new(),
            partition_failover_options: None,
        }))
    }

    /// Creates a new test client from environment variables with fault injection rules.
    ///
    /// Behaves like [`from_env`](Self::from_env) but configures the per-operation
    /// drivers with fault injection rules that will intercept matching operations.
    #[cfg(feature = "fault_injection")]
    pub async fn from_env_with_fault_injection(
        rules: Vec<Arc<FaultInjectionRule>>,
    ) -> Result<Option<Self>, Box<dyn Error>> {
        let Some(env) = resolve_test_env()? else {
            return Ok(None);
        };

        let runtime = CosmosDriverRuntime::builder()
            .with_connection_pool(env.connection_pool)
            .with_default_operation_options(runtime_operation_options(OperationOptions::default()))
            .build()
            .await?;

        Ok(Some(Self {
            runtime,
            account: env.account,
            resource_manager: env.resource_manager,
            preferred_regions: Vec::new(),
            fault_injection_rules: rules,
            partition_failover_options: None,
        }))
    }

    /// Runs a test with access to a driver and run context.
    ///
    /// The test will be skipped if the environment is not configured.
    pub async fn run<F, Fut>(f: F) -> Result<(), Box<dyn Error>>
    where
        F: FnOnce(DriverTestRunContext) -> Fut,
        Fut: Future<Output = Result<(), Box<dyn Error>>>,
    {
        let Some(client) = Self::from_env().await? else {
            println!("Skipping test: Cosmos DB environment not configured");
            return Ok(());
        };

        let run_context = DriverTestRunContext::new(client);
        f(run_context).await
    }

    /// Runs a test with fault injection rules and access to a driver and run context.
    ///
    /// The test will be skipped if the environment is not configured.
    #[cfg(feature = "fault_injection")]
    pub async fn run_with_fault_injection<F, Fut>(
        rules: Vec<Arc<FaultInjectionRule>>,
        f: F,
    ) -> Result<(), Box<dyn Error>>
    where
        F: FnOnce(DriverTestRunContext) -> Fut,
        Fut: Future<Output = Result<(), Box<dyn Error>>>,
    {
        let Some(client) = Self::from_env_with_fault_injection(rules).await? else {
            println!("Skipping test: Cosmos DB environment not configured");
            return Ok(());
        };

        let run_context = DriverTestRunContext::new(client);
        f(run_context).await
    }

    /// Runs a test with fault injection rules and a unique database that will be cleaned up
    /// after the test.
    #[cfg(feature = "fault_injection")]
    pub async fn run_with_unique_db_and_fault_injection<F, Fut>(
        rules: Vec<Arc<FaultInjectionRule>>,
        f: F,
    ) -> Result<(), Box<dyn Error>>
    where
        F: FnOnce(DriverTestRunContext, DatabaseReference) -> Fut,
        Fut: Future<Output = Result<(), Box<dyn Error>>>,
    {
        Self::run_with_fault_injection(rules, async |context| {
            let db_name = context.unique_database_name();
            let db_ref = context.create_database(&db_name).await?;

            let result = f(context.clone(), db_ref.clone()).await;

            // Cleanup (best effort)
            let _ = context.delete_database(&db_ref).await;

            result
        })
        .await
    }

    /// Like [`run_with_unique_db_and_fault_injection`](Self::run_with_unique_db_and_fault_injection)
    /// but also applies the given [`OperationOptions`] to the driver runtime.
    #[cfg(feature = "fault_injection")]
    pub async fn run_with_unique_db_and_fault_injection_options<F, Fut>(
        rules: Vec<Arc<FaultInjectionRule>>,
        operation_options: OperationOptions,
        f: F,
    ) -> Result<(), Box<dyn Error>>
    where
        F: FnOnce(DriverTestRunContext, DatabaseReference) -> Fut,
        Fut: Future<Output = Result<(), Box<dyn Error>>>,
    {
        let Some(env) = resolve_test_env()? else {
            println!("Skipping test: Cosmos DB environment not configured");
            return Ok(());
        };

        let runtime = CosmosDriverRuntime::builder()
            .with_connection_pool(env.connection_pool)
            .with_default_operation_options(runtime_operation_options(operation_options))
            .build()
            .await?;

        let client = Self {
            runtime,
            account: env.account,
            resource_manager: env.resource_manager,
            preferred_regions: Vec::new(),
            fault_injection_rules: rules,
            partition_failover_options: None,
        };
        let context = DriverTestRunContext::new(client);

        let db_name = context.unique_database_name();
        let db_ref = context.create_database(&db_name).await?;

        let result = f(context.clone(), db_ref.clone()).await;

        // Cleanup (best effort)
        let _ = context.delete_database(&db_ref).await;

        result
    }

    /// Like [`run_with_unique_db_and_fault_injection`](Self::run_with_unique_db_and_fault_injection)
    /// but additionally applies the given [`PartitionFailoverOptions`] to
    /// every driver created by the per-operation helpers.
    ///
    /// These are driver-level (not runtime-level) options: PPCB enable,
    /// failure thresholds, partition-unavailability duration and failback
    /// sweep interval, etc. Tests use this entry point to tune the PPCB
    /// fast/loose so the harness does not have to wait the 300s production
    /// failback default.
    #[cfg(feature = "fault_injection")]
    pub async fn run_with_unique_db_and_fault_injection_partition_failover_options<F, Fut>(
        rules: Vec<Arc<FaultInjectionRule>>,
        partition_failover_options: PartitionFailoverOptions,
        f: F,
    ) -> Result<(), Box<dyn Error>>
    where
        F: FnOnce(DriverTestRunContext, DatabaseReference) -> Fut,
        Fut: Future<Output = Result<(), Box<dyn Error>>>,
    {
        let Some(env) = resolve_test_env()? else {
            println!("Skipping test: Cosmos DB environment not configured");
            return Ok(());
        };

        let runtime = CosmosDriverRuntime::builder()
            .with_connection_pool(env.connection_pool)
            .with_default_operation_options(runtime_operation_options(OperationOptions::default()))
            .build()
            .await?;

        let client = Self {
            runtime,
            account: env.account,
            resource_manager: env.resource_manager,
            preferred_regions: Vec::new(),
            fault_injection_rules: rules,
            partition_failover_options: Some(partition_failover_options),
        };
        let context = DriverTestRunContext::new(client);

        let db_name = context.unique_database_name();
        let db_ref = context.create_database(&db_name).await?;

        let result = f(context.clone(), db_ref.clone()).await;

        // Cleanup (best effort)
        let _ = context.delete_database(&db_ref).await;

        result
    }

    /// Like [`run_with_unique_db_and_fault_injection_options`](Self::run_with_unique_db_and_fault_injection_options)
    /// but additionally pre-configures driver-level `preferred_regions`,
    /// which is required for cross-region hedging eligibility per Spec 0009:
    /// Cross-region hedging, §5.2 (the §5.1 `should_hedge()` short-circuits
    /// when no application-preferred regions are configured).
    ///
    /// The `preferred_regions` are stored on the client and applied to every
    /// driver created by the per-operation helpers (`read_item`,
    /// `create_item_with_pk`, …) via their internal
    /// [`DriverOptions`].
    #[cfg(feature = "fault_injection")]
    pub async fn run_with_unique_db_and_hedging<F, Fut>(
        rules: Vec<Arc<FaultInjectionRule>>,
        operation_options: OperationOptions,
        preferred_regions: Vec<Region>,
        f: F,
    ) -> Result<(), Box<dyn Error>>
    where
        F: FnOnce(DriverTestRunContext, DatabaseReference) -> Fut,
        Fut: Future<Output = Result<(), Box<dyn Error>>>,
    {
        let Some(env) = resolve_test_env()? else {
            println!("Skipping test: Cosmos DB environment not configured");
            return Ok(());
        };

        let runtime = CosmosDriverRuntime::builder()
            .with_connection_pool(env.connection_pool)
            .with_default_operation_options(runtime_operation_options(operation_options))
            .build()
            .await?;

        let client = Self {
            runtime,
            account: env.account,
            resource_manager: env.resource_manager,
            preferred_regions,
            fault_injection_rules: rules,
            partition_failover_options: None,
        };
        let context = DriverTestRunContext::new(client);

        let db_name = context.unique_database_name();
        let db_ref = context.create_database(&db_name).await?;

        let result = f(context.clone(), db_ref.clone()).await;

        // Cleanup (best effort)
        let _ = context.delete_database(&db_ref).await;

        result
    }

    /// Runs a test with a unique database that will be cleaned up after the test.
    pub async fn run_with_unique_db<F, Fut>(f: F) -> Result<(), Box<dyn Error>>
    where
        F: FnOnce(DriverTestRunContext, DatabaseReference) -> Fut,
        Fut: Future<Output = Result<(), Box<dyn Error>>>,
    {
        Self::run(async |context| {
            let db_name = context.unique_database_name();
            let db_ref = context.create_database(&db_name).await?;

            // Run the test
            let result = f(context.clone(), db_ref.clone()).await;

            // Cleanup (best effort)
            let _ = context.delete_database(&db_ref).await;

            result
        })
        .await
    }

    /// Runs a test with runtime operation options and a unique database.
    pub async fn run_with_unique_db_options<F, Fut>(
        operation_options: OperationOptions,
        f: F,
    ) -> Result<(), Box<dyn Error>>
    where
        F: FnOnce(DriverTestRunContext, DatabaseReference) -> Fut,
        Fut: Future<Output = Result<(), Box<dyn Error>>>,
    {
        let Some(env) = resolve_test_env()? else {
            println!("Skipping test: Cosmos DB environment not configured");
            return Ok(());
        };

        let runtime = CosmosDriverRuntime::builder()
            .with_connection_pool(env.connection_pool)
            .with_default_operation_options(runtime_operation_options(operation_options))
            .build()
            .await?;

        let client = Self {
            runtime,
            account: env.account,
            resource_manager: env.resource_manager,
            preferred_regions: Vec::new(),
            #[cfg(feature = "fault_injection")]
            fault_injection_rules: Vec::new(),
            partition_failover_options: None,
        };
        let context = DriverTestRunContext::new(client);
        let db_name = context.unique_database_name();
        let db_ref = context.create_database(&db_name).await?;

        let result = f(context.clone(), db_ref.clone()).await;

        // Cleanup (best effort)
        let _ = context.delete_database(&db_ref).await;

        result
    }
}

/// Context for a test run, providing helpers for driver operations.
#[derive(Clone)]
pub struct DriverTestRunContext {
    client: Arc<DriverTestClient>,
    driver: Arc<OnceCell<Arc<CosmosDriver>>>,
    run_id: String,
}

impl DriverTestRunContext {
    fn new(client: DriverTestClient) -> Self {
        Self {
            client: Arc::new(client),
            driver: Arc::new(OnceCell::new()),
            // v7 (not v4) so a cleanup sweep can decode the creation time straight from the
            // name; kept un-truncated (unlike unique_container_name) because v7's timestamp
            // occupies the leading hex digits - truncating there would drop all randomness
            // and risk collisions between runs started in the same time bucket.
            run_id: Uuid::now_v7().simple().to_string(),
        }
    }

    /// Returns the underlying driver runtime.
    ///
    /// Useful for assertions that need to inspect runtime-level resolved
    /// configuration that is populated once at build time, such as the
    /// `{ENV}_OVERRIDE` kill-switch layer exposed via
    /// [`CosmosDriverRuntime::env_override_operation_options`].
    pub fn runtime(&self) -> &Arc<CosmosDriverRuntime> {
        &self.client.runtime
    }

    /// Generates a unique database name for this test run.
    pub fn unique_database_name(&self) -> String {
        format!("test-db-{}", self.run_id)
    }

    /// Generates a unique container name for this test run.
    pub fn unique_container_name(&self) -> String {
        let uuid_str = Uuid::new_v4().to_string();
        format!("test-container-{}", &uuid_str[..8])
    }

    /// Builds the [`DriverOptions`] used by the shared driver in
    /// this context. Carries the client's account, any `preferred_regions`
    /// configured by the hedging entry point, and any fault-injection rules
    /// configured by the FI entry points, so that every driver created by
    /// these helpers inherits them.
    ///
    /// Public so tests that drive the plan/execute API directly (paged
    /// queries, change feed) can build a driver carrying the same
    /// region and fault-injection configuration as the helpers.
    pub fn driver_options(&self) -> Result<DriverOptions, Box<dyn Error>> {
        Ok(self.driver_options_builder()?.build())
    }

    /// Returns the same settings before build so a test can attach a transport observer.
    pub fn driver_options_builder(&self) -> Result<DriverOptionsBuilder, Box<dyn Error>> {
        let mut builder = DriverOptions::builder(self.client.account.clone());
        if !self.client.preferred_regions.is_empty() {
            builder = builder.with_preferred_regions(self.client.preferred_regions.clone());
        }
        if let Some(pfo) = &self.client.partition_failover_options {
            builder = builder.with_partition_failover_options(pfo.clone());
        }
        #[cfg(feature = "fault_injection")]
        if !self.client.fault_injection_rules.is_empty() {
            builder =
                builder.with_fault_injection_rules(self.client.fault_injection_rules.clone())?;
        }
        Ok(builder)
    }

    async fn driver(&self) -> Result<Arc<CosmosDriver>, Box<dyn Error>> {
        let driver = self
            .driver
            .get_or_try_init(|| async {
                self.client
                    .runtime
                    .create_driver(self.driver_options()?)
                    .await
                    .map_err(Box::<dyn Error>::from)
            })
            .await?;
        Ok(Arc::clone(driver))
    }

    fn is_transport_generated_503(error: &(dyn Error + 'static)) -> bool {
        let mut current = Some(error);
        while let Some(err) = current {
            if let Some(cosmos) = err.downcast_ref::<CosmosError>() {
                return cosmos.status().is_transport_generated_503();
            }
            current = err.source();
        }
        false
    }

    /// Retries setup/seed operations that fail with a synthetic transport-generated
    /// 503. Emulator and live-test accounts can briefly publish regional
    /// endpoints before DNS is ready, which makes otherwise unrelated tests flaky
    /// while they seed data. This helper is intentionally opt-in so tests that
    /// assert operation failures do not mask the failure being exercised.
    pub async fn retry_transient_transport<T, F, Fut>(
        &self,
        operation: &str,
        mut f: F,
    ) -> Result<T, Box<dyn Error>>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, Box<dyn Error>>>,
    {
        const MAX_ATTEMPTS: u32 = 12;

        let mut delay = Duration::from_millis(250);
        let mut last_error = None;
        for attempt in 1..=MAX_ATTEMPTS {
            match f().await {
                Ok(result) => return Ok(result),
                Err(error)
                    if Self::is_transport_generated_503(error.as_ref())
                        && attempt < MAX_ATTEMPTS =>
                {
                    last_error = Some(error.to_string());
                    eprintln!(
                        "transient transport failure during {operation}; retrying attempt {attempt}/{MAX_ATTEMPTS} after {delay:?}: {}",
                        last_error.as_deref().unwrap_or("<unknown>")
                    );
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
                Err(error) => return Err(error),
            }
        }
        Err(format!(
            "{operation} failed after transient transport retries: {}",
            last_error.unwrap_or_else(|| "<no error captured>".into())
        )
        .into())
    }

    /// Creates a database using the driver.
    ///
    /// Tolerates a 409 Conflict from the create itself: `create_database` is
    /// not idempotent, but a client-side timeout (surfaced as a synthetic
    /// `TransportGenerated503`) doesn't mean the server never processed the
    /// request — the driver's own region-failover retry can legitimately
    /// observe the database already exists. Treating that as success avoids
    /// spurious test failures from slow/flaky network conditions.
    pub async fn create_database(
        &self,
        db_name: &str,
    ) -> Result<DatabaseReference, Box<dyn Error>> {
        if let Some(resource_manager) = &self.client.resource_manager {
            resource_manager.create_database(db_name).await?;
            return Ok(DatabaseReference::from_name(
                self.client.account.clone(),
                db_name.to_string(),
            ));
        }

        self.create_database_with_options(db_name, metadata_setup::options())
            .await
    }

    /// Executes the driver database-create operation directly.
    ///
    /// Resource setup uses the configured control-plane implementation in AAD
    /// mode; tests that explicitly validate the driver's database-create path
    /// use this method instead.
    pub async fn create_database_data_plane(
        &self,
        db_name: &str,
    ) -> Result<DatabaseReference, Box<dyn Error>> {
        self.create_database_with_options(db_name, OperationOptions::default())
            .await
    }

    async fn create_database_with_options(
        &self,
        db_name: &str,
        options: OperationOptions,
    ) -> Result<DatabaseReference, Box<dyn Error>> {
        let driver = self.driver().await?;

        let body = format!(r#"{{"id": "{}"}}"#, db_name);
        let operation = CosmosOperation::create_database(self.client.account.clone())
            .with_body(body.into_bytes());

        let result = driver.execute_singleton_operation(operation, options).await;
        let result = match result {
            Err(error) if error.status().status_code() == StatusCode::Conflict => {
                return Ok(DatabaseReference::from_name(
                    self.client.account.clone(),
                    db_name.to_string(),
                ));
            }
            other => other?,
        };

        // Check for success status (201 Created)
        let diagnostics = result.diagnostics();
        let status = diagnostics.status();
        if !status.map(|s| s.is_success()).unwrap_or(false) {
            return Err(format!("Failed to create database, status: {:?}", status).into());
        }

        Ok(DatabaseReference::from_name(
            self.client.account.clone(),
            db_name.to_string(),
        ))
    }

    /// Deletes a database using the driver.
    pub async fn delete_database(
        &self,
        database: &DatabaseReference,
    ) -> Result<(), Box<dyn Error>> {
        if let Some(resource_manager) = &self.client.resource_manager {
            let database_name = database
                .name()
                .ok_or("resource management requires a name-addressed database")?;
            resource_manager.delete_database(database_name).await?;
            return Ok(());
        }

        let driver = self.driver().await?;

        let operation = CosmosOperation::delete_database(database.clone());

        let result = driver
            .execute_singleton_operation(operation, OperationOptions::default())
            .await?;

        // Check for success status (204 No Content)
        let diagnostics = result.diagnostics();
        let status = diagnostics.status();
        if !status.map(|s| s.is_success()).unwrap_or(false) {
            return Err(format!("Failed to delete database, status: {:?}", status).into());
        }

        Ok(())
    }

    /// Creates a container using the driver.
    pub async fn create_container(
        &self,
        database: &DatabaseReference,
        container_name: &str,
        partition_key_path: &str,
    ) -> Result<ContainerReference, Box<dyn Error>> {
        self.create_container_with_pk_paths(database, container_name, &[partition_key_path])
            .await
    }

    /// Creates a container with one or more partition-key paths.
    ///
    /// Pass a single-element slice for a flat partition key (sets `kind`
    /// to `Hash`), or multiple paths for a hierarchical partition key
    /// (sets `kind` to `MultiHash`). Mirrors the `paths` array in the
    /// [PartitionKey definition][pk-spec], with the `kind` derived from
    /// the number of paths.
    ///
    /// [pk-spec]: https://learn.microsoft.com/en-us/rest/api/cosmos-db/create-a-collection
    pub async fn create_container_with_pk_paths(
        &self,
        database: &DatabaseReference,
        container_name: &str,
        partition_key_paths: &[&str],
    ) -> Result<ContainerReference, Box<dyn Error>> {
        assert!(
            !partition_key_paths.is_empty(),
            "container requires at least one partition-key path"
        );
        let driver = self.driver().await?;

        let paths_json = partition_key_paths
            .iter()
            .map(|p| format!("\"{}\"", p))
            .collect::<Vec<_>>()
            .join(",");
        let kind = if partition_key_paths.len() == 1 {
            "Hash"
        } else {
            "MultiHash"
        };
        let externally_managed = self.client.resource_manager.is_some();
        let mut ambiguous_create_error = None;
        if let Some(resource_manager) = &self.client.resource_manager {
            let database_name = database
                .name()
                .ok_or("resource management requires a name-addressed database")?;
            let resource = ManagementContainerResource {
                id: container_name,
                partition_key: ManagementPartitionKey {
                    paths: partition_key_paths,
                    kind,
                    version: 2,
                },
            };
            resource_manager
                .create_or_update_container(
                    database_name,
                    container_name,
                    &serde_json::to_value(resource)?,
                    None,
                )
                .await?;
        } else {
            let body = format!(
                r#"{{"id": "{}", "partitionKey": {{"paths": [{}], "kind": "{}", "version": 2}}}}"#,
                container_name, paths_json, kind
            );
            let operation =
                CosmosOperation::create_container(database.clone()).with_body(body.into_bytes());

            let create_result = self
                .retry_transient_transport("create container", || {
                    let operation = operation.clone();
                    let driver = driver.clone();
                    async move {
                        driver
                            .execute_singleton_operation(operation, metadata_setup::options())
                            .await
                            .map_err(Into::into)
                    }
                })
                .await;
            // Tolerate a 409 Conflict from the create itself: a client-side
            // timeout (surfaced as a synthetic `TransportGenerated503`) doesn't
            // mean the server never processed the request — the driver's own
            // region-failover retry can legitimately observe the container
            // already exists. Fall through to the resolve-retry loop below
            // exactly as a successful create would, since that's what actually
            // produces the `ContainerReference` this method returns.
            ambiguous_create_error = match create_result {
                Err(error)
                    if error.downcast_ref::<CosmosError>().is_some_and(|error| {
                        error.status().status_code() == StatusCode::Conflict
                    }) =>
                {
                    None
                }
                Err(error) if Self::is_transport_generated_503(error.as_ref()) => Some(error),
                other => {
                    let result = other?;
                    // Check for success status (201 Created)
                    let diagnostics = result.diagnostics();
                    let status = diagnostics.status();
                    if !status.map(|s| s.is_success()).unwrap_or(false) {
                        return Err(
                            format!("Failed to create container, status: {:?}", status).into()
                        );
                    }
                    None
                }
            };
        }
        let db_name = database
            .name()
            .ok_or_else(|| "database reference must be name-based".to_string())?;
        // After a successful container CREATE the just-created collection
        // can be briefly unreadable on individual regional gateways with
        // 404/1013 (`CollectionCreateInProgress`) — the create returns
        // 201 from the write region before all regional gateways finish
        // propagating the new collection metadata. Retry with backoff
        // while that race settles. This is a no-op on accounts where the
        // resolve already succeeds on the first call (notably the
        // emulator and most production single-region accounts).
        let mut delay_ms = 500u64;
        let mut last_err_msg: Option<String> = None;
        for _ in 0..12 {
            match driver
                .resolve_container_by_name(db_name, container_name, metadata_setup::options())
                .await
            {
                Ok(container) => {
                    if externally_managed {
                        #[cfg(feature = "fault_injection")]
                        let _disabled_rules =
                            DisabledFaultInjectionRules::new(&self.client.fault_injection_rules);
                        probe_driver_data_plane_ready(
                            &driver,
                            &container,
                            partition_key_paths.len(),
                        )
                        .await?;
                    }
                    return Ok(container);
                }
                Err(e) => {
                    // Match on the typed status/sub-status (404/1013) rather
                    // than substring-scanning the error message.
                    let status = e.status();
                    let create_in_progress = status.status_code() == StatusCode::NotFound
                        && status.sub_status() == Some(substatus::COLLECTION_CREATE_IN_PROGRESS);
                    let owner_not_found = status.status_code() == StatusCode::NotFound
                        && status.sub_status() == Some(substatus::OWNER_RESOURCE_NOT_FOUND);
                    let ambiguous_not_found = ambiguous_create_error.is_some()
                        && status.status_code() == StatusCode::NotFound;
                    if create_in_progress || owner_not_found || ambiguous_not_found {
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                        delay_ms = (delay_ms * 2).min(5000);
                        last_err_msg = Some(format!("{e}"));
                        continue;
                    }
                    if let Some(error) = ambiguous_create_error.take() {
                        return Err(error);
                    }
                    return Err(e.into());
                }
            }
        }
        if let Some(error) = ambiguous_create_error.take() {
            return Err(error);
        }
        Err(format!(
            "resolve_container_by_name failed after 12 retries: {}",
            last_err_msg.unwrap_or_else(|| "<no error captured>".into())
        )
        .into())
    }

    /// Creates an item using the driver.
    ///
    /// The `item_id` is used to build the [`ItemReference`]. For `Create`
    /// operations the item ID is part of the body JSON, not the URL path
    /// (Cosmos POSTs to the collection feed), so the value of `item_id`
    /// here is used only for PK-range routing and does not need to match the
    /// body's `"id"` field exactly.
    pub async fn create_item(
        &self,
        container: &ContainerReference,
        item_id: &str,
        partition_key: impl Into<PartitionKey>,
        body: &[u8],
    ) -> Result<CosmosResponse, Box<dyn Error>> {
        self.create_item_with_operation_options(
            container,
            item_id,
            partition_key,
            body,
            OperationOptions::default(),
        )
        .await
    }

    /// Creates an item with explicit operation-level options, which override
    /// the runtime defaults applied by [`runtime_operation_options`].
    pub async fn create_item_with_operation_options(
        &self,
        container: &ContainerReference,
        item_id: &str,
        partition_key: impl Into<PartitionKey>,
        body: &[u8],
        options: OperationOptions,
    ) -> Result<CosmosResponse, Box<dyn Error>> {
        let driver = self.driver().await?;

        let pk = partition_key.into();
        let item_ref = ItemReference::from_name(container, pk, item_id.to_owned());
        let operation = CosmosOperation::create_item(item_ref).with_body(body.to_vec());

        let result = driver
            .execute_singleton_operation(operation, options)
            .await?;

        Ok(result)
    }

    /// Creates an item as setup data, retrying transient transport-generated
    /// 503s that can occur while emulator/live-test regional DNS converges.
    pub async fn create_seed_item(
        &self,
        container: &ContainerReference,
        item_id: &str,
        partition_key: impl Into<PartitionKey>,
        body: &[u8],
    ) -> Result<CosmosResponse, Box<dyn Error>> {
        let partition_key = partition_key.into();
        self.retry_transient_transport("seed create item", || {
            self.create_item(container, item_id, partition_key.clone(), body)
        })
        .await
    }

    /// Creates an item by partition key only (item id is embedded in `body`).
    ///
    /// Convenience overload for tests that include the item id inside the JSON
    /// body and do not want to pass it separately. Uses `"_"` as the routing
    /// item-id placeholder, which is acceptable because `Create` operations
    /// route to the collection feed URL and do not include the item id in the
    /// path.
    pub async fn create_item_with_pk(
        &self,
        container: &ContainerReference,
        partition_key: impl Into<PartitionKey>,
        body: &[u8],
    ) -> Result<CosmosResponse, Box<dyn Error>> {
        self.create_item(container, "_", partition_key, body).await
    }

    /// Creates an item as setup data by partition key only, retrying transient
    /// transport-generated 503s. See [`create_seed_item`](Self::create_seed_item).
    pub async fn create_seed_item_with_pk(
        &self,
        container: &ContainerReference,
        partition_key: impl Into<PartitionKey>,
        body: &[u8],
    ) -> Result<CosmosResponse, Box<dyn Error>> {
        let partition_key = partition_key.into();
        self.create_seed_item(container, "_", partition_key, body)
            .await
    }

    /// Reads an item using the driver.
    pub async fn read_item(
        &self,
        container: &ContainerReference,
        item_id: &str,
        partition_key: impl Into<PartitionKey>,
    ) -> Result<CosmosResponse, Box<dyn Error>> {
        self.read_item_with_options(
            container,
            item_id,
            partition_key,
            OperationOptions::default(),
        )
        .await
    }

    /// Waits for seeded data in each region without hedging or injected faults.
    pub async fn wait_for_item_in_regions(
        &self,
        container: &ContainerReference,
        item_id: &str,
        partition_key: impl Into<PartitionKey>,
        regions: &[Region],
    ) -> Result<(), Box<dyn Error>> {
        if regions.is_empty() {
            return Err("regional readiness requires at least one region".into());
        }
        // Use a clean driver so readiness cannot consume faults or trip the tested circuit breaker.
        let driver = self
            .client
            .runtime
            .create_driver(
                DriverOptions::builder(self.client.account.clone())
                    .with_preferred_regions(regions.to_vec())
                    .build(),
            )
            .await?;
        let item = ItemReference::from_name(container, partition_key.into(), item_id.to_owned());
        for region in regions {
            let excluded: ExcludedRegions =
                regions.iter().filter(|r| *r != region).cloned().collect();
            let options = OperationOptionsBuilder::new()
                .with_excluded_regions(excluded)
                .with_hedging_enabled(false)
                .with_availability_strategy(AvailabilityStrategy::Disabled)
                .with_max_session_retry_count(0)
                .build();
            // Fresh regional caches can report a signature mismatch before container metadata arrives.
            let response = wait_for_region_readiness(region, || {
                driver.execute_singleton_operation(
                    CosmosOperation::read_item(item.clone()),
                    options.clone(),
                )
            })
            .await?;
            assert_eq!(
                response.diagnostics().regions_contacted(),
                vec![region.clone()],
                "readiness must succeed in the requested region, not through fallback",
            );
        }
        Ok(())
    }

    /// Reads an item with options scoped to the read, not driver initialization.
    pub async fn read_item_with_options(
        &self,
        container: &ContainerReference,
        item_id: &str,
        partition_key: impl Into<PartitionKey>,
        options: OperationOptions,
    ) -> Result<CosmosResponse, Box<dyn Error>> {
        let driver = self.driver().await?;

        let pk = partition_key.into();
        let item_ref = ItemReference::from_name(container, pk, item_id.to_owned());
        let operation = CosmosOperation::read_item(item_ref);

        let result = driver
            .execute_singleton_operation(operation, options)
            .await?;

        Ok(result)
    }

    /// Patches an item using the driver's `OperationType::Patch` RMW loop.
    ///
    /// Mirrors [`read_item`](Self::read_item)'s shape but builds the
    /// [`CosmosOperation::patch_item`] body from a
    /// [`PatchInstructions`](azure_data_cosmos_driver::models::PatchInstructions). The
    /// returned [`CosmosResponse`] is the synthetic response produced by the
    /// patch handler — its body is the locally-merged post-image and its
    /// status/diagnostics are inherited from the underlying conditional
    /// `Replace`.
    ///
    /// If `max_attempts` is `None`, the handler uses
    /// `DEFAULT_PATCH_MAX_ATTEMPTS` (5).
    #[cfg(feature = "unstable_patch")]
    pub async fn patch_item(
        &self,
        container: &ContainerReference,
        item_id: &str,
        partition_key: impl Into<PartitionKey>,
        patch: &azure_data_cosmos_driver::models::PatchInstructions,
        max_attempts: Option<std::num::NonZeroU8>,
    ) -> Result<CosmosResponse, Box<dyn Error>> {
        let driver = self.driver().await?;

        let pk = partition_key.into();
        let item_ref = ItemReference::from_name(container, pk, item_id.to_owned());
        let body = serde_json::to_vec(patch)?;
        let mut operation = CosmosOperation::patch_item(item_ref).with_body(body);
        if let Some(n) = max_attempts {
            operation = operation.with_patch_max_attempts(n);
        }

        let options = OperationOptionsBuilder::new()
            .with_patch_strategy(PatchStrategy::ClientSide)
            .build();
        let result = driver
            .execute_operation(operation, options)
            .await?
            .expect("PATCH operation must return a response");

        Ok(result)
    }

    /// Resolves all partition key ranges for a container, optionally forcing
    /// a refresh of the cached routing map. Exposes the driver's internal
    /// `resolve_all_partition_key_ranges` for tests that need to exercise the
    /// pkrange-cache refresh path directly.
    pub async fn resolve_all_partition_key_ranges(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
    ) -> Result<
        Option<Vec<azure_data_cosmos_driver::models::partition_key_range::PartitionKeyRange>>,
        Box<dyn Error>,
    > {
        let driver = self.driver().await?;
        Ok(driver
            .resolve_all_partition_key_ranges(container, force_refresh)
            .await?)
    }

    /// Creates a driver with cache state independent of the shared operation helpers.
    #[cfg(feature = "__internal_testing")]
    pub async fn create_persistent_driver(&self) -> Result<Arc<CosmosDriver>, Box<dyn Error>> {
        Ok(self
            .client
            .runtime
            .create_driver(self.driver_options()?)
            .await?)
    }

    /// Reads an item on a caller-provided persistent driver so the driver's
    /// in-memory cache state persists across reads. Mirrors
    /// [`read_item`](Self::read_item) but reuses the given driver instead of
    /// using the context's shared driver.
    #[cfg(feature = "__internal_testing")]
    pub async fn read_item_on(
        &self,
        driver: &Arc<CosmosDriver>,
        container: &ContainerReference,
        item_id: &str,
        partition_key: impl Into<PartitionKey>,
    ) -> Result<CosmosResponse, Box<dyn Error>> {
        let pk = partition_key.into();
        let item_ref = ItemReference::from_name(container, pk, item_id.to_owned());
        let operation = CosmosOperation::read_item(item_ref);
        let result = driver
            .execute_singleton_operation(operation, OperationOptions::default())
            .await?;
        Ok(result)
    }

    /// Returns a snapshot of the per-partition hub-region cache for the given
    /// persistent driver.
    #[cfg(feature = "__internal_testing")]
    pub fn hub_region_cache_snapshot(&self, driver: &Arc<CosmosDriver>) -> Vec<(String, String)> {
        driver.__test_only_hub_region_cache_snapshot()
    }

    /// Forces `per_partition_automatic_failover_enabled = true` on the given
    /// driver's in-memory partition state. Required for live tests that
    /// exercise the hub-region caching path when the test account does not
    /// advertise the PPAF account property
    /// (`enable_per_partition_failover_behavior`). Without this override, the
    /// hub-region latch in `build_session_retry_state` never arms and the
    /// cache stays empty regardless of the wire flow.
    #[cfg(feature = "__internal_testing")]
    pub fn force_ppaf_enabled(&self, driver: &Arc<CosmosDriver>) {
        driver.__test_only_force_ppaf_enabled();
    }

    /// Validates diagnostics for a successful data plane operation.
    pub fn validate_data_plane_diagnostics(
        &self,
        diagnostics: &DiagnosticsContext,
        expected_status: u16,
    ) {
        // Check status code
        let status = diagnostics.status();
        assert!(status.is_some(), "Diagnostics should have a status code");
        assert_eq!(
            u16::from(status.unwrap().status_code()),
            expected_status,
            "Status code should match expected"
        );

        // Check activity ID
        assert!(
            !diagnostics.activity_id().as_str().is_empty(),
            "Activity ID should not be empty"
        );

        // Check duration
        assert!(
            !diagnostics.duration().is_zero(),
            "Duration should be non-zero"
        );

        // Check requests
        let requests = diagnostics.requests();
        assert!(!requests.is_empty(), "Should have at least one request");

        // Check first request has correct pipeline type
        let first_request = &requests[0];
        assert_eq!(
            first_request.pipeline_type(),
            PipelineKind::DataPlane,
            "Should use data plane pipeline for item operations"
        );

        // Check transport security for emulator. The legacy emulator and the
        // vnext emulator in HTTPS mode use a self-signed cert and surface as
        // `EmulatorWithInsecureCertificates`. The vnext emulator in HTTP mode
        // has no TLS at all and is classified as `Secure` today (the enum
        // predates plain-HTTP emulator support — tracked separately).
        if first_request.endpoint().contains("localhost")
            || first_request.endpoint().contains("127.0.0.1")
        {
            let expected = if first_request.endpoint().starts_with("https://") {
                TransportSecurity::EmulatorWithInsecureCertificates
            } else {
                TransportSecurity::Secure
            };
            assert_eq!(
                first_request.transport_security(),
                expected,
                "Unexpected transport security for emulator endpoint {}",
                first_request.endpoint()
            );
        }

        // Check request charge is non-negative
        assert!(
            first_request.request_charge().value() >= 0.0,
            "Request charge should be non-negative"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::{
        is_regional_readiness_error, runtime_operation_options, status_codes,
        wait_for_region_readiness,
    };
    #[cfg(any(
        feature = "__internal_mocking",
        all(feature = "fault_injection", feature = "__internal_in_memory_emulator")
    ))]
    use super::{DriverTestClient, DriverTestRunContext};
    #[cfg(feature = "__internal_mocking")]
    use async_trait::async_trait;
    use azure_core::http::StatusCode;
    #[cfg(any(
        feature = "__internal_mocking",
        all(feature = "fault_injection", feature = "__internal_in_memory_emulator")
    ))]
    use azure_core::http::Url;
    #[cfg(feature = "__internal_mocking")]
    use azure_core::http::{headers::Headers, Method};
    #[cfg(any(
        feature = "__internal_mocking",
        all(feature = "fault_injection", feature = "__internal_in_memory_emulator")
    ))]
    use azure_data_cosmos_driver::models::AccountReference;
    use azure_data_cosmos_driver::{
        error::{CosmosError, CosmosStatus},
        options::{BinaryEncodingOptions, OperationOptions, Region},
    };
    #[cfg(feature = "__internal_mocking")]
    use azure_data_cosmos_driver::{
        options::ConnectionPoolOptions,
        test::{
            HttpClientConfig, HttpClientFactory, HttpRequest, HttpResponse, TransportClient,
            TransportError,
        },
        CosmosDriverRuntime,
    };
    #[cfg(feature = "__internal_mocking")]
    use std::sync::atomic::{AtomicU32, Ordering};
    #[cfg(any(
        feature = "__internal_mocking",
        all(feature = "fault_injection", feature = "__internal_in_memory_emulator")
    ))]
    use std::sync::Arc;
    use std::{future::pending, time::Duration};

    #[cfg(all(feature = "fault_injection", feature = "__internal_in_memory_emulator"))]
    use azure_data_cosmos_driver::{
        fault_injection::{
            CustomResponseBuilder, FaultInjectionConditionBuilder, FaultInjectionErrorType,
            FaultInjectionResultBuilder, FaultInjectionRuleBuilder, FaultOperationType,
        },
        in_memory_emulator::{
            ConsistencyLevel, InMemoryEmulatorHttpClient, ReplicationConfig, VirtualAccountConfig,
            VirtualRegion, WriteMode,
        },
    };

    #[cfg(feature = "__internal_mocking")]
    #[derive(Debug, Default)]
    struct AccountTransport {
        requests: Arc<AtomicU32>,
    }

    #[cfg(feature = "__internal_mocking")]
    impl HttpClientFactory for AccountTransport {
        fn build(
            &self,
            _pool: &ConnectionPoolOptions,
            _config: HttpClientConfig,
        ) -> azure_data_cosmos_driver::Result<Arc<dyn TransportClient>> {
            Ok(Arc::new(Self {
                requests: Arc::clone(&self.requests),
            }))
        }
    }

    #[cfg(feature = "__internal_mocking")]
    #[async_trait]
    impl TransportClient for AccountTransport {
        async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            assert_eq!(request.method, Method::Get);
            self.requests.fetch_add(1, Ordering::SeqCst);
            Ok(HttpResponse {
                status: 200,
                headers: Headers::new(),
                body: serde_json::to_vec(&serde_json::json!({
                    "_self": "/", "_dbs": "//dbs/", "_rid": "AAAAAA==", "id": "context",
                    "writableLocations": [{
                        "name": "West US 2", "databaseAccountEndpoint": "https://context-westus2.documents.azure.com/"
                    }],
                    "readableLocations": [{
                        "name": "West US 2", "databaseAccountEndpoint": "https://context-westus2.documents.azure.com/"
                    }],
                    "enableMultipleWriteLocations": false,
                    "userConsistencyPolicy": {"defaultConsistencyLevel": "Session"},
                    "userReplicationPolicy": {"minReplicaSetSize": 3, "maxReplicasetSize": 4},
                    "systemReplicationPolicy": {"minReplicaSetSize": 3, "maxReplicasetSize": 4},
                    "readPolicy": {"primaryReadCoefficient": 1, "secondaryReadCoefficient": 1},
                    "queryEngineConfiguration": "{}"
                })).unwrap(),
            })
        }
    }

    #[cfg(feature = "__internal_mocking")]
    #[tokio::test]
    async fn context_clones_share_driver_initialization() {
        let transport = Arc::new(AccountTransport::default());
        let runtime = CosmosDriverRuntime::builder()
            .with_mock_http_client_factory(transport.clone())
            .build()
            .await
            .unwrap();
        let context = DriverTestRunContext::new(DriverTestClient {
            runtime,
            account: AccountReference::with_account_key(
                Url::parse("https://context.documents.azure.com/").unwrap(),
                "a2V5",
            ),
            resource_manager: None,
            preferred_regions: Vec::new(),
            #[cfg(feature = "fault_injection")]
            fault_injection_rules: Vec::new(),
            partition_failover_options: None,
        });
        let other = context.clone();
        let (first, second) = tokio::join!(context.driver(), other.driver());
        let first = first.unwrap();
        assert!(Arc::ptr_eq(&first, &second.unwrap()));
        let requests = transport.requests.load(Ordering::SeqCst);
        assert!(
            requests > 0,
            "initialization must actually retrieve metadata"
        );
        assert!(Arc::ptr_eq(&first, &context.driver().await.unwrap()));
        assert_eq!(transport.requests.load(Ordering::SeqCst), requests);
    }

    fn readiness_error(status: StatusCode, message: &'static str) -> CosmosError {
        CosmosError::builder()
            .with_status(CosmosStatus::new(status))
            .with_message(message)
            .build()
    }

    #[test]
    fn regional_readiness_only_retries_propagation_errors() {
        assert!(is_regional_readiness_error(&readiness_error(
            StatusCode::Unauthorized,
            "The MAC signature found in the HTTP request is not the same as the computed signature",
        )));
        for sub_status in [0, 1002, 1013] {
            let error = CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::NotFound).with_sub_status(sub_status))
                .build();
            assert!(is_regional_readiness_error(&error));
        }
        assert!(is_regional_readiness_error(
            &CosmosError::builder()
                .with_status(status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE)
                .build(),
        ));
        assert!(!is_regional_readiness_error(
            &CosmosError::builder()
                .with_status(
                    CosmosStatus::new(StatusCode::ServiceUnavailable).with_sub_status(20011)
                )
                .build(),
        ));
        for status in [
            StatusCode::Unauthorized,
            StatusCode::Forbidden,
            StatusCode::BadRequest,
            StatusCode::ServiceUnavailable,
        ] {
            assert!(!is_regional_readiness_error(&readiness_error(
                status,
                "unrelated failure",
            )));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn regional_readiness_waits_for_replication() {
        let start = tokio::time::Instant::now();
        let mut attempts = 0;
        let value = wait_for_region_readiness(&Region::WEST_US_3, || {
            attempts += 1;
            let result = if attempts < 3 {
                Err(readiness_error(StatusCode::NotFound, "not replicated"))
            } else {
                Ok(42)
            };
            async move { result }
        })
        .await
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(attempts, 3);
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn regional_readiness_retries_wrapped_session_lag() {
        let start = tokio::time::Instant::now();
        let mut attempts = 0;
        wait_for_region_readiness(&Region::WEST_US_3, || {
            attempts += 1;
            let result = if attempts == 1 {
                Err(CosmosError::builder()
                    .with_status(status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE)
                    .build())
            } else {
                Ok(())
            };
            async move { result }
        })
        .await
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(start.elapsed(), Duration::from_millis(500));
    }

    #[tokio::test(start_paused = true)]
    async fn regional_readiness_waits_for_read_permission_propagation() {
        let start = tokio::time::Instant::now();
        let mut attempts = 0;
        wait_for_region_readiness(&Region::EAST_US_2, || {
            attempts += 1;
            let result = if attempts == 1 {
                Err(CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::Forbidden).with_sub_status(5302))
                    .with_message("items/read permission has not propagated")
                    .build())
            } else {
                Ok(())
            };
            async move { result }
        })
        .await
        .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(start.elapsed(), Duration::from_millis(500));
    }

    #[tokio::test(start_paused = true)]
    #[cfg(all(feature = "fault_injection", feature = "__internal_in_memory_emulator"))]
    async fn fixture_container_resolution_bounds_throttling_and_preserves_errors() {
        for (status, limit, expected_hits, recovers) in [
            (StatusCode::TooManyRequests, 10, 10, true),
            (StatusCode::TooManyRequests, 20, 19, false),
            (StatusCode::BadRequest, 20, 1, false),
        ] {
            let hub = Url::parse("https://eastus.emulator.local").unwrap();
            let config =
                VirtualAccountConfig::new(vec![VirtualRegion::new("East US", hub.clone())])
                    .unwrap();
            let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
            let mut response = CustomResponseBuilder::new(status);
            if status == StatusCode::TooManyRequests {
                response = response
                    .with_sub_status(3200)
                    .with_header("x-ms-retry-after-ms", "4000");
            }
            let rule = Arc::new(
                FaultInjectionRuleBuilder::new(
                    "fixture-metadata",
                    FaultInjectionResultBuilder::new()
                        .with_custom_response(response.build())
                        .build(),
                )
                .with_condition(
                    FaultInjectionConditionBuilder::new()
                        .with_operation_type(FaultOperationType::MetadataReadContainer)
                        .build(),
                )
                .with_hit_limit(limit)
                .build(),
            );
            let runtime = emulator
                .runtime_builder_with_fault_rules(vec![rule.clone()])
                .build()
                .await
                .unwrap();
            let context = DriverTestRunContext::new(DriverTestClient {
                runtime,
                account: AccountReference::with_account_key(hub, "ZW11bGF0b3Ita2V5"),
                resource_manager: None,
                preferred_regions: vec![Region::EAST_US],
                fault_injection_rules: Vec::new(),
                partition_failover_options: None,
            });
            let database = context.create_database("fixture").await.unwrap();
            let result = context.create_container(&database, "items", "/pk").await;
            assert_eq!(rule.hit_count(), expected_hits);
            if recovers {
                result.unwrap();
            } else {
                let error = result.unwrap_err().downcast::<CosmosError>().unwrap();
                assert_eq!(error.status().status_code(), status);
            }
        }
    }

    #[tokio::test]
    #[cfg(all(feature = "fault_injection", feature = "__internal_in_memory_emulator"))]
    async fn regional_readiness_session_lag_does_not_fall_back_to_hub() {
        let hub = Url::parse("https://eastus.emulator.local").unwrap();
        let config = VirtualAccountConfig::new(vec![
            VirtualRegion::new("East US", hub.clone()),
            VirtualRegion::new(
                "West US",
                Url::parse("https://westus.emulator.local").unwrap(),
            ),
        ])
        .unwrap()
        .with_write_mode(WriteMode::Single)
        .with_consistency(ConsistencyLevel::Session)
        .with_replication_config(ReplicationConfig::immediate());
        let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
        let satellite_lag = Arc::new(
            FaultInjectionRuleBuilder::new(
                "satellite-session-lag",
                FaultInjectionResultBuilder::new()
                    .with_error(FaultInjectionErrorType::ReadSessionNotAvailable)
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
        let hub_reads = Arc::new(
            FaultInjectionRuleBuilder::new(
                "count-hub-reads",
                FaultInjectionResultBuilder::new()
                    .with_delay(Duration::ZERO)
                    .build(),
            )
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(FaultOperationType::ReadItem)
                    .with_region(Region::EAST_US)
                    .build(),
            )
            .build(),
        );
        let runtime = emulator
            .runtime_builder_with_fault_rules(vec![
                Arc::clone(&satellite_lag),
                Arc::clone(&hub_reads),
            ])
            .build()
            .await
            .unwrap();
        let context = DriverTestRunContext::new(DriverTestClient {
            runtime,
            account: AccountReference::with_account_key(hub, "ZW11bGF0b3Ita2V5"),
            resource_manager: None,
            preferred_regions: vec![Region::EAST_US, Region::WEST_US],
            fault_injection_rules: Vec::new(),
            partition_failover_options: None,
        });
        let database = context.create_database("readiness").await.unwrap();
        let container = context
            .create_container(&database, "items", "/pk")
            .await
            .unwrap();
        context
            .create_item_with_pk(&container, "pk1", br#"{"id":"seed","pk":"pk1"}"#)
            .await
            .unwrap();

        context
            .wait_for_item_in_regions(
                &container,
                "seed",
                "pk1",
                &[Region::WEST_US, Region::EAST_US],
            )
            .await
            .unwrap();
        assert_eq!(satellite_lag.hit_count(), 1);
        assert_eq!(
            hub_reads.hit_count(),
            1,
            "only the explicit hub probe may read the hub"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn regional_readiness_preserves_unrelated_errors() {
        let start = tokio::time::Instant::now();
        let error = wait_for_region_readiness::<(), _, _>(&Region::WEST_US_3, || async {
            Err(readiness_error(
                StatusCode::Unauthorized,
                "invalid credentials",
            ))
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("invalid credentials"));
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn regional_readiness_bounds_repeated_failures() {
        let start = tokio::time::Instant::now();
        let error = wait_for_region_readiness::<(), _, _>(&Region::WEST_US_3, || async {
            Err(readiness_error(StatusCode::NotFound, "not replicated"))
        })
        .await
        .unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_secs(30));
        assert!(error.to_string().contains("not replicated"));
        assert!(error.to_string().contains("westus3"));
    }

    #[tokio::test(start_paused = true)]
    async fn regional_readiness_reports_missing_read_permission_after_deadline() {
        let start = tokio::time::Instant::now();
        let error = wait_for_region_readiness::<(), _, _>(&Region::EAST_US_2, || async {
            Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::Forbidden).with_sub_status(5302))
                .with_message("items/read permission is missing")
                .build())
        })
        .await
        .unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_secs(30));
        assert!(error
            .to_string()
            .contains("items/read permission is missing"));
        assert!(error.to_string().contains("5302"));
    }

    #[tokio::test(start_paused = true)]
    async fn regional_readiness_bounds_a_hung_request() {
        let start = tokio::time::Instant::now();
        let error =
            wait_for_region_readiness(&Region::WEST_US_3, || pending::<Result<(), CosmosError>>())
                .await
                .unwrap_err();
        assert_eq!(start.elapsed(), Duration::from_secs(30));
        assert!(error.to_string().contains("timed out"));
    }

    #[test]
    #[cfg(any(
        test_category = "emulator_vnext",
        test_category = "emulator_vnext_gateway_v2"
    ))]
    fn vnext_encoding_default_preserves_explicit_overrides() {
        let selected = cfg!(test_category = "emulator_vnext_binary");
        let defaulted = runtime_operation_options(OperationOptions::default());
        assert_eq!(defaulted.binary_encoding.unwrap().enabled, selected);

        let mut explicit = OperationOptions::default();
        explicit.binary_encoding = Some(BinaryEncodingOptions::new().with_enabled(!selected));
        assert_eq!(
            runtime_operation_options(explicit)
                .binary_encoding
                .unwrap()
                .enabled,
            !selected
        );
    }

    #[test]
    #[cfg(not(any(
        test_category = "emulator_vnext",
        test_category = "emulator_vnext_gateway_v2"
    )))]
    fn binary_encoding_is_untouched_outside_vnext() {
        assert!(runtime_operation_options(OperationOptions::default())
            .binary_encoding
            .is_none());
    }
}
