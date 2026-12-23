// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Cosmos DB driver instance.

#[cfg(test)]
mod lazy_topology_tests;
#[cfg(test)]
mod pk_range_throttling_tests;
mod query_planning;
#[cfg(all(test, feature = "reqwest", feature = "__internal_mocking"))]
mod session_scope_live_tests;

use crate::{
    diagnostics::{
        DiagnosticsContextBuilder, ExecutionContext, PipelineKind, RequestSentStatus,
        TransportHttpVersion, TransportSecurity,
    },
    driver::{
        cache::{ContainerRoutingMap, PartitionKeyRangeCache, PkRangeFetchResult},
        dataflow::{
            planner, CachedTopologyProvider, DrainedLeaf, OperationPlan, PartitionRoutingRefresh,
            Pipeline, PipelineContext, PipelineNodeState, PipelineResponse, RequestExecutor,
            RequestTarget, TopologyProvider,
        },
        pipeline::{
            hedge_budget::HedgeBudget,
            operation_pipeline::{
                deadline_signal, ContainerRecreationRecoveryOutcome,
                ContainerRecreationRecoveryTracker, OperationOverrides, RegionPin,
            },
        },
        routing::{
            is_eligible_for_ppaf, is_eligible_for_ppcb, session_manager::SessionManager,
            CosmosEndpoint, LocationStateStore,
        },
    },
    models::{
        effective_partition_key::EffectivePartitionKey, AccountEndpoint, AccountReference,
        ContainerProperties, ContainerReference, ContinuationToken, CosmosOperation,
        CosmosResponseHeaders, DatabaseReference, FeedRange, PartitionKey, ResolvedToken,
        ResourceType, UserAgent, UserAgentFeatureFlags,
    },
    options::{
        ConnectionPoolOptions, DriverOptions, OperationOptions, OperationOptionsView,
        PartitionTopologyCacheMode, PlanOptions, ReadConsistencyStrategy,
        ResolvedThroughputControl, ThrottlingRetryOptions,
    },
    pipeline::transport::{
        recovery::{
            ThrottleRetryPolicy, ThrottleRetryProgress, METADATA_MAX_PER_RETRY_DELAY,
            METADATA_MAX_THROTTLE_ATTEMPTS, METADATA_MAX_THROTTLE_WAIT,
        },
        uses_dataplane_pipeline,
    },
    ActivityId, CosmosResponse, DiagnosticsContext,
};
use arc_swap::ArcSwap;
use futures::future::{select, BoxFuture, Either};
use query_planning::ResolvedQueryPlan;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use url::Url;
use uuid::Uuid;

/// Gateway 2.0 endpoint-discovery opt-in header, sent on every
/// `getDatabaseAccount` request. Aliases the canonical wire string in
/// `models::cosmos_headers`.
const GATEWAY_V2_DISCOVERY_OPT_IN: azure_core::http::headers::HeaderName =
    azure_core::http::headers::HeaderName::from_static(
        crate::models::cosmos_headers::request_header_names::USE_THINCLIENT,
    );

fn pk_range_retry_delay(attempt_count: u32, retry_after_ms: Option<u64>) -> Duration {
    ThrottleRetryPolicy::with_limits(
        METADATA_MAX_THROTTLE_ATTEMPTS,
        METADATA_MAX_THROTTLE_WAIT,
        METADATA_MAX_PER_RETRY_DELAY,
    )
    .retry_delay(attempt_count, retry_after_ms)
    .clamp(Duration::from_millis(5), METADATA_MAX_PER_RETRY_DELAY)
}

fn await_planning_or_deadline<F, T>(
    planning: F,
    deadline: Option<Instant>,
) -> impl std::future::Future<Output = Option<T>> + Send
where
    F: std::future::Future<Output = T> + Send,
    T: Send,
{
    // This must be a regular function, not an `async fn`: function arguments
    // are stored in an async state machine before its body first runs, so
    // boxing inside an async body would still retain the full size of `F`.
    let planning = Box::pin(planning);
    async move {
        let Some(deadline) = deadline else {
            return Some(planning.await);
        };
        if Instant::now() >= deadline {
            return None;
        }
        match select(planning, deadline_signal(Some(deadline))).await {
            Either::Left((result, _deadline)) => Some(result),
            Either::Right(((), _planning)) => None,
        }
    }
}

fn planning_timeout_error(
    timeout: Duration,
    mut diagnostics: DiagnosticsContextBuilder,
) -> crate::error::CosmosError {
    let status = crate::models::CosmosStatus::from_parts(
        azure_core::http::StatusCode::RequestTimeout,
        Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT),
    );
    diagnostics.set_operation_status(status.status_code(), status.sub_status());
    crate::error::CosmosError::builder()
        .with_status(status)
        .with_message(format!(
            "end-to-end operation timeout exceeded during planning ({timeout:?})"
        ))
        .with_diagnostics(Arc::new(diagnostics.complete()))
        .build()
}

#[cfg(feature = "unstable_dtx")]
const DTX_OUTER_MAX_RETRIES: u32 = 10;
// Coordinator status for a durably aborted transaction; replay needs a new token.
#[cfg(feature = "unstable_dtx")]
const DTX_ABORTED_STATUS_CODE: u16 = 452;
// Matches .NET DistributedTransactionCommitter.MaxCumulativeRetryDelay (30 s).
#[cfg(feature = "unstable_dtx")]
const DTX_OUTER_MAX_CUMULATIVE_DELAY: Duration = Duration::from_secs(30);
#[cfg(feature = "unstable_dtx")]
const DTX_OUTER_BASE_DELAY: Duration = Duration::from_secs(1);
#[cfg(feature = "unstable_dtx")]
const DTX_OUTER_MAX_EXPONENT: u32 = 5;
#[cfg(feature = "unstable_dtx")]
const DTX_OUTER_JITTER_RATIO: f64 = 0.25;
const ACCOUNT_PROPERTIES_CONNECTIVITY_MAX_RETRIES: u32 = 2;
const ACCOUNT_PROPERTIES_CONNECTIVITY_BASE_DELAY: Duration = Duration::from_millis(100);

/// Formats advertised (`x-ms-cosmos-supported-serialization-formats`) for
/// **point item ops** when binary encoding is enabled, matching .NET's point-op
/// default. A point response is a single body with no pipeline behind it, so
/// there is nothing to gain from letting the service choose text.
const BINARY_NEGOTIATION_FORMATS_POINT: &str = "CosmosBinary";

/// Formats advertised for **queries** when binary encoding is enabled, matching
/// .NET's query default.
///
/// An accept-list, not a demand: the service may answer in text, keeping .NET's
/// safety valve for query shapes that cannot produce binary. Nothing downstream
/// needs a uniform format — page decode sniffs the `0x80` preamble per page, and
/// the emitted encoding is a property of the operation
/// ([`CosmosOperation::emits_binary_payload`]), not of any absorbed page. The
/// cost is diagnosability: a text answer silently forfeits the RU saving.
///
/// [`CosmosOperation::emits_binary_payload`]: crate::models::CosmosOperation::emits_binary_payload
const BINARY_NEGOTIATION_FORMATS_QUERY: &str = "JsonText,CosmosBinary";

fn should_retry_account_properties_connectivity_error(
    error: &crate::error::CosmosError,
    retry_count: u32,
) -> bool {
    // Account discovery is an idempotent GET, even when sending the request was ambiguous.
    retry_count < ACCOUNT_PROPERTIES_CONNECTIVITY_MAX_RETRIES
        && is_account_properties_connectivity_error(error)
}

fn is_account_properties_connectivity_error(error: &crate::error::CosmosError) -> bool {
    if error.is_from_wire() {
        return false;
    }

    matches!(
        error.status().sub_status(),
        Some(crate::error::status_codes::substatus::TRANSPORT_GENERATED_503)
            | Some(crate::error::status_codes::substatus::TRANSPORT_CONNECTION_FAILED)
            | Some(crate::error::status_codes::substatus::TRANSPORT_IO_FAILED)
            | Some(crate::error::status_codes::substatus::TRANSPORT_DNS_FAILED)
            | Some(crate::error::status_codes::substatus::TRANSPORT_HTTP2_INCOMPATIBLE)
            | Some(crate::error::status_codes::substatus::TRANSPORT_BODY_READ_FAILED)
            | Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT)
    )
}

fn account_properties_connectivity_retry_delay(retry_count: u32) -> Duration {
    ACCOUNT_PROPERTIES_CONNECTIVITY_BASE_DELAY * retry_count
}

#[cfg(feature = "tokio")]
use super::routing::EndpointProbeFn;

use super::{
    cache::{parse_pk_ranges_response, AccountRegion},
    CosmosDriverRuntime,
};
use crate::{
    emulator::ensure_endpoint_scheme_allowed,
    pipeline::transport::{
        connectivity_probe::{ConnectivityProbe, Http2ConnectivityProbe},
        cosmos_headers,
        cosmos_transport_client::HttpRequest,
        http_client_factory::HttpClientConfig,
        request_signing, AuthorizationContext, CosmosTransport,
    },
};

struct DriverRequestExecutor<'a> {
    driver: &'a CosmosDriver,
    options: &'a OperationOptions,
    absolute_deadline: Option<Instant>,
    successful_requests: usize,
    container_recreation_recovery_disabled: bool,
    container_recreation_recovery_tracker: Arc<ContainerRecreationRecoveryTracker>,
}

/// Region pins for the PartitionKeyRange change feed, keyed by container.
///
/// The `/pkranges` change-feed continuation is an ETag that only the region
/// which issued it can interpret, and [`PartitionKeyRangeCache`] persists that
/// continuation in `ContainerRoutingMap::change_feed_next_if_none_match` across
/// fetch operations — well beyond the lifetime of the closure that produced it.
/// Pinning per fetcher closure would therefore leak the token into normal
/// routing on the next refresh, so the pin lives at driver scope alongside the
/// cache whose entries it protects.
///
/// Keep the cached map's pin separate from an unfinished cold drain's pin.
/// Cancellation must not orphan the last-known-good map's continuation.
type PkRangeRegionPins = Mutex<HashMap<ContainerReference, PkRangeRegionPin>>;

#[derive(Debug, Default)]
struct PkRangeRegionPin {
    cached: Option<(Weak<ContainerRoutingMap>, CosmosEndpoint)>,
    staged: Option<CosmosEndpoint>,
    generation: Arc<()>,
}

struct PkRangeDrainPin {
    endpoint: Option<CosmosEndpoint>,
    generation: Arc<()>,
}

struct PkRangeDrainPinGuard {
    pin: Arc<Mutex<Option<PkRangeDrainPin>>>,
    keep: bool,
}

impl Drop for PkRangeDrainPinGuard {
    fn drop(&mut self) {
        if !self.keep {
            self.pin
                .lock()
                .expect("pk-range drain pin mutex poisoned")
                .take();
        }
    }
}

fn request_target_overrides(
    target: RequestTarget,
    continuation: Option<String>,
) -> OperationOverrides {
    match target {
        RequestTarget::LogicalPartitionKey {
            partition_key,
            resolved_partition_key_range_id,
            resolved_partition_key_range_parents,
        } => OperationOverrides {
            partition_key: Some(partition_key),
            logical_partition_key_target: true,
            resolved_partition_key_range_id,
            resolved_partition_key_range_parents,
            continuation,
            ..Default::default()
        },
        RequestTarget::EffectivePartitionKeyRange {
            partition_key_range_id,
            partition_key_range_parents,
            range,
            partition_key_range,
        } => OperationOverrides {
            partition_key_range_id: Some(partition_key_range_id),
            resolved_partition_key_range_parents: partition_key_range_parents,
            // The leaf range already includes the logical-prefix intersection.
            feed_range: range,
            pkrange_bounds: Some(partition_key_range),
            continuation,
            ..Default::default()
        },
        RequestTarget::NonPartitioned => OperationOverrides {
            continuation,
            ..Default::default()
        },
    }
}

fn is_container_recreation_status(status: &crate::error::CosmosStatus) -> bool {
    (status.status_code() == azure_core::http::StatusCode::BadRequest
        && status.sub_status()
            == Some(crate::error::status_codes::substatus::COLLECTION_RID_MISMATCH))
        || (status.status_code() == azure_core::http::StatusCode::Gone
            && status.sub_status() == Some(crate::error::status_codes::substatus::NAME_CACHE_STALE))
        || status.is_read_session_not_available()
}

fn with_recovery_diagnostics(
    error: crate::error::CosmosError,
    prior: Option<&Arc<DiagnosticsContext>>,
) -> crate::error::CosmosError {
    let Some(prior) = prior else { return error };
    let combined = match error.diagnostics() {
        Some(current) => {
            DiagnosticsContext::aggregate_sub_operations(&[Arc::clone(prior), current])
                .expect("two diagnostic contexts are nonempty")
        }
        None => prior.clone_with_status(error.status()),
    };
    crate::error::CosmosErrorBuilder::from_error(error)
        .with_diagnostics(Arc::new(combined))
        .build()
}

fn container_refresh_timeout_error(
    prior: Option<&DiagnosticsContext>,
    wait: Duration,
) -> crate::error::CosmosError {
    let status = crate::error::CosmosStatus::from_parts(
        azure_core::http::StatusCode::RequestTimeout,
        Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT),
    );
    let mut error = crate::error::CosmosError::builder()
        .with_status(status)
        .with_message("end-to-end operation timeout exceeded while refreshing container metadata");
    if let Some(prior) = prior {
        error = error.with_diagnostics(Arc::new(prior.clone_with_status_after_wait(status, wait)));
    }
    error.build()
}

fn container_recreation_recovery_eligible(
    operation: &CosmosOperation,
    options: &OperationOptions,
) -> bool {
    if operation.is_patch_sub_operation()
        || operation.resource_type() == ResourceType::StoredProcedure
        || operation
            .container()
            .is_none_or(|container| container.is_by_rid())
        || operation.request_headers().session_token.is_some()
    {
        return false;
    }

    #[cfg(feature = "unstable_dtx")]
    if operation.resource_type() == ResourceType::DistributedTransactionBatch {
        return false;
    }

    let session_header = azure_core::http::headers::HeaderName::from_static(
        crate::models::request_header_names::SESSION_TOKEN,
    );
    !options
        .custom_headers
        .as_ref()
        .is_some_and(|headers| headers.contains_key(&session_header))
}

fn hedged_container_recreation_recovery_eligible(
    operation: &CosmosOperation,
    overrides: &OperationOverrides,
    options: &OperationOptions,
) -> bool {
    if !operation.is_trivial()
        || !container_recreation_recovery_eligible(operation, options)
        || overrides.container_recreation_recovery_disabled
        || overrides.continuation.is_some()
        || overrides.requires_plan_rebuild_after_container_recreation()
        || overrides.region_pin.is_some()
    {
        return false;
    }
    true
}

impl RequestExecutor for DriverRequestExecutor<'_> {
    fn execute_request<'a>(
        &'a mut self,
        operation: &'a CosmosOperation,
        target: RequestTarget,
        _partition_routing_refresh: PartitionRoutingRefresh,
        continuation: Option<String>,
    ) -> BoxFuture<'a, crate::error::Result<PipelineResponse>> {
        let driver = self.driver;
        let mut overrides = request_target_overrides(target, continuation);
        overrides.container_recreation_recovery_disabled =
            self.container_recreation_recovery_disabled;
        overrides.container_recreation_recovery_tracker =
            Some(Arc::clone(&self.container_recreation_recovery_tracker));

        Box::pin(async move {
            let operation = operation
                .clone()
                .with_absolute_deadline(self.absolute_deadline);
            let mut result = driver
                .execute_planned_operation_direct(&operation, overrides, self.options)
                .await;
            if operation.resolved_utf8_decoding_mode() == crate::options::Utf8DecodingMode::Lossy {
                if let Ok(response) = &mut result {
                    response.transcode_body_to_text_with_utf8_mode(
                        operation.resolved_utf8_decoding_mode(),
                    )?;
                }
            }
            if result.is_ok() {
                self.successful_requests += 1;
            }
            result.map(Into::into)
        })
    }
}

/// Newtype wrapping the endpoint probe closure so it can live in the
/// `#[derive(Debug)]` [`CosmosDriver`] struct (the `dyn Fn` itself is not
/// `Debug`). Test-only; see [`CosmosDriver::run_endpoint_probe_once_for_testing`].
#[cfg(all(
    feature = "tokio",
    any(test, feature = "__internal_in_memory_emulator")
))]
#[derive(Clone)]
struct TestEndpointProbeFn(super::routing::EndpointProbeFn);

#[cfg(all(
    feature = "tokio",
    any(test, feature = "__internal_in_memory_emulator")
))]
impl std::fmt::Debug for TestEndpointProbeFn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TestEndpointProbeFn(..)")
    }
}

#[derive(Debug)]
struct PkRangeFillOwner(Arc<PartitionKeyRangeCache>);

impl Drop for PkRangeFillOwner {
    fn drop(&mut self) {
        self.0.abort_pending_fills();
    }
}

/// Cosmos DB driver instance.
///
/// A driver represents a connection to a specific Cosmos DB account. It is
/// created via [`CosmosDriverRuntime::create_driver()`]; each call returns a
/// fresh instance — drivers built from the same runtime share runtime-owned
/// resources (bootstrap transport, metadata caches, CPU monitor, etc.) but the
/// driver lifetime is owned by the caller.
///
/// The driver handles executing operations against Cosmos DB, merging options
/// from operation, driver, and runtime levels.
#[non_exhaustive]
#[derive(Debug)]
pub struct CosmosDriver {
    self_weak: Weak<Self>,
    _pk_range_fill_owner: Option<PkRangeFillOwner>,
    /// Reference to the parent runtime.
    runtime: Arc<CosmosDriverRuntime>,
    /// Driver-level options including account reference.
    options: DriverOptions,
    /// Per-account transport (created after HTTP/2 probe during initialization).
    /// Wrapped in `Arc<ArcSwap<...>>` so the metadata refresh callback can
    /// re-probe the HTTP version and swap the transport atomically.
    /// Reads are lock-free (no cache-line contention between readers).
    transport: Arc<ArcSwap<CosmosTransport>>,
    /// Shared operation routing state for multi-region failover.
    location_state_store: Arc<LocationStateStore>,
    /// Clone of the connectivity-probe closure that the background
    /// endpoint-probe loop owns. Stored **only** for internal integration
    /// tests, which use it to drive a single probe-and-failback iteration
    /// deterministically instead of waiting for the 60-second loop interval.
    /// Production code never reads this field.
    #[cfg(all(
        feature = "tokio",
        any(test, feature = "__internal_in_memory_emulator")
    ))]
    endpoint_probe_fn: TestEndpointProbeFn,
    /// Cache for partition key range routing maps.
    /// Used to pre-resolve partition key range IDs for PPAF/PPCB
    /// before the first request attempt.
    pk_range_cache: Arc<PartitionKeyRangeCache>,
    /// Region pins protecting the change-feed continuations held by
    /// `pk_range_cache`. See [`PkRangeRegionPins`].
    pk_range_region_pins: Arc<PkRangeRegionPins>,
    /// Per-client ceiling on metadata operations making simultaneous cross-region attempts.
    /// Bounds the request amplification a hedging client can inflict on an
    /// alternate region during a brownout. See [`HedgeBudget`].
    hedge_budget: Arc<HedgeBudget>,
    /// Session token cache for session consistency.
    session_manager: Arc<SessionManager>,
    /// Set to `true` after [`initialize()`](Self::initialize) completes successfully.
    /// Operations check this flag to fail fast if the driver is used before
    /// initialization. In normal usage `create_driver` awaits `initialize()`
    /// before returning, so this guard only catches misuse.
    initialized: Arc<AtomicBool>,
    /// User-Agent string stamped on every request issued by this driver.
    ///
    /// When the driver's [`DriverOptions::user_agent_suffix()`] is `None`, this
    /// is a clone of the runtime's `Arc<UserAgent>` (cheap atomic refcount bump;
    /// drivers without an override share one `UserAgent` allocation with the
    /// runtime). When the suffix is `Some`, this is a freshly-computed
    /// `UserAgent` wrapped in its own `Arc`.
    user_agent: Arc<UserAgent>,
    /// Stable SDK-generated identifier stamped on every request from this driver.
    client_id: azure_core::http::headers::HeaderValue,
    /// HTTP client factory used by every per-account transport this driver
    /// builds.
    ///
    /// When the driver has no fault injection rules configured, this is a
    /// clone of the runtime's factory `Arc`. When the driver has fault
    /// injection rules, this is a fault-injecting wrapper around the runtime's
    /// factory; the wrapper is owned by this driver alone and never affects
    /// other drivers built from the same runtime.
    http_client_factory:
        Arc<dyn crate::pipeline::transport::http_client_factory::HttpClientFactory>,
    /// Whether this driver has fault injection rules installed.
    ///
    /// Mirrors `options.fault_injection_rules().is_some()`; cached at
    /// construction time so the data-plane hot path can stamp the diagnostics
    /// flag without re-checking the option.
    #[cfg(feature = "fault_injection")]
    fault_injection_enabled: bool,
    /// Native FFI query plan provider. Lazily loads the native library on
    /// first use; returns errors if unavailable.
    #[cfg(feature = "__internal_native_query_plan")]
    native_query_plan_provider: Arc<crate::query_plan_native::NativeQueryPlanProvider>,
}

impl CosmosDriver {
    /// Returns `true` if `error` indicates an HTTP/2 incompatibility for
    /// which falling back to HTTP/1.1 is appropriate.
    ///
    /// The Cosmos boundary mapper in [`crate::error`] walks the source chain
    /// for `h2::Error` reasons such as `HTTP_1_1_REQUIRED` / `PROTOCOL_ERROR`
    /// / `FRAME_SIZE_ERROR` and mints
    /// [`crate::error::status_codes::substatus::TRANSPORT_HTTP2_INCOMPATIBLE`] when it sees one, so
    /// pipeline-produced errors carry the sub-status directly. Raw `h2`
    /// errors that arrived through other paths are still detected via a
    /// source-chain downcast.
    #[cfg(feature = "reqwest")]
    fn has_explicit_http2_incompatibility(error: &crate::error::CosmosError) -> bool {
        if error.status().sub_status()
            == Some(crate::error::status_codes::substatus::TRANSPORT_HTTP2_INCOMPATIBLE)
        {
            return true;
        }
        let mut source = std::error::Error::source(error);
        while let Some(cause) = source {
            if let Some(h2_error) = cause.downcast_ref::<h2::Error>() {
                return matches!(
                    h2_error.reason(),
                    Some(
                        h2::Reason::HTTP_1_1_REQUIRED
                            | h2::Reason::PROTOCOL_ERROR
                            | h2::Reason::FRAME_SIZE_ERROR
                    )
                );
            }
            source = cause.source();
        }
        false
    }

    #[cfg(not(feature = "reqwest"))]
    fn has_explicit_http2_incompatibility(_error: &crate::error::CosmosError) -> bool {
        false
    }

    fn should_downgrade_http2(
        current_version: TransportHttpVersion,
        error: &crate::error::CosmosError,
        http2_allowed: bool,
    ) -> bool {
        http2_allowed
            && matches!(current_version, TransportHttpVersion::Http2)
            && Self::has_explicit_http2_incompatibility(error)
    }

    fn alternate_http_version(current_version: TransportHttpVersion) -> TransportHttpVersion {
        match current_version {
            TransportHttpVersion::Http2 => TransportHttpVersion::Http11,
            TransportHttpVersion::Http11 => TransportHttpVersion::Http2,
        }
    }

    fn build_metadata_transport_for_version(
        connection_pool: &ConnectionPoolOptions,
        http_client_factory: Arc<
            dyn crate::pipeline::transport::http_client_factory::HttpClientFactory,
        >,
        version: TransportHttpVersion,
        endpoint: &AccountEndpoint,
    ) -> crate::error::Result<(
        CosmosTransport,
        crate::pipeline::transport::adaptive_transport::AdaptiveTransport,
    )> {
        let transport =
            CosmosTransport::with_factory(connection_pool.clone(), http_client_factory, version)?;
        let metadata_transport = transport.get_metadata_transport(endpoint)?;
        Ok((transport, metadata_transport))
    }

    fn connectivity_probe_http_client_config(
        connection_pool: &ConnectionPoolOptions,
        account_endpoint: &AccountEndpoint,
    ) -> HttpClientConfig {
        let mut config = HttpClientConfig::dataplane_gateway_v2(connection_pool);
        if connection_pool
            .server_certificate_validation()
            .allows_insecure_connection(account_endpoint)
        {
            config = config.with_allow_invalid_cert();
        }
        config
    }

    async fn fetch_account_properties_with_version(
        runtime: &CosmosDriverRuntime,
        http_client_factory: &Arc<
            dyn crate::pipeline::transport::http_client_factory::HttpClientFactory,
        >,
        account: &AccountReference,
        version: TransportHttpVersion,
        client_id: &azure_core::http::headers::HeaderValue,
        fault_injection_enabled: bool,
        throttling: Option<&ThrottlingRetryOptions>,
    ) -> crate::error::Result<(super::cache::AccountProperties, CosmosTransport)> {
        let endpoint = AccountEndpoint::from(account);
        let (transport, metadata_transport) = Self::build_metadata_transport_for_version(
            runtime.connection_pool(),
            Arc::clone(http_client_factory),
            version,
            &endpoint,
        )?;
        let user_agent = Self::user_agent_header(runtime.user_agent());
        let props = Self::fetch_account_properties_with_transport(
            runtime,
            &metadata_transport,
            account,
            None,
            &user_agent,
            client_id,
            fault_injection_enabled,
            throttling,
        )
        .await?;
        Ok((props, transport))
    }

    /// Fetches account properties using the bootstrap transport, optionally with
    /// a driver-specific HTTP client factory for fault injection.
    ///
    /// This is used during initialization (before the per-account transport exists).
    /// When `override_http_client_factory` is provided (during driver initialization
    /// with fault injection), a temporary bootstrap transport is created using that
    /// factory, allowing fault injection rules to apply to the bootstrap probe.
    /// Otherwise, the runtime's shared bootstrap transport is used (no fault injection).
    async fn fetch_account_properties_with_runtime(
        runtime: &CosmosDriverRuntime,
        account: &AccountReference,
        override_http_client_factory: Option<
            &Arc<dyn crate::pipeline::transport::http_client_factory::HttpClientFactory>,
        >,
        client_id: &azure_core::http::headers::HeaderValue,
        fault_injection_enabled: bool,
        throttling: Option<&ThrottlingRetryOptions>,
    ) -> crate::error::Result<super::cache::AccountProperties> {
        let endpoint = AccountEndpoint::from(account);
        let user_agent = Self::user_agent_header(runtime.user_agent());

        let metadata_transport = if let Some(factory) = override_http_client_factory {
            // Bootstrap with driver-specific fault-injecting factory:
            // Create a temporary bootstrap transport using the provided factory
            // so fault injection rules apply to this probe.
            let temp_bootstrap = CosmosTransport::bootstrap_metadata_only(
                runtime.connection_pool().clone(),
                Arc::clone(factory),
                TransportHttpVersion::Http2,
            )?;
            temp_bootstrap.get_metadata_transport(&endpoint)?
        } else {
            // Normal bootstrap: use the runtime's shared bootstrap transport
            let transport = runtime.bootstrap_transport();
            transport.get_metadata_transport(&endpoint)?
        };

        Self::fetch_account_properties_with_transport(
            runtime,
            &metadata_transport,
            account,
            None,
            &user_agent,
            client_id,
            fault_injection_enabled,
            throttling,
        )
        .await
    }

    /// Probes the gateway's HTTP version and returns the negotiated version.
    ///
    /// Tries HTTP/2-only first. If that fails with an explicit HTTP/2
    /// incompatibility signal, falls back to HTTP/1.1 using the same
    /// emulator-aware metadata transport selection as the steady-state path.
    ///
    /// If the primary endpoint fails, tries each backup endpoint in order.
    ///
    /// Callers that need to force HTTP/1.1 can disable HTTP/2 in
    /// [`crate::options::ConnectionPoolOptionsBuilder::with_is_http2_allowed`].
    /// The returned version is used to create the per-account `CosmosTransport`.
    async fn fetch_initial_account_properties(
        runtime: &CosmosDriverRuntime,
        http_client_factory: &Arc<
            dyn crate::pipeline::transport::http_client_factory::HttpClientFactory,
        >,
        account: &AccountReference,
        client_id: &azure_core::http::headers::HeaderValue,
        fault_injection_enabled: bool,
    ) -> crate::error::Result<(TransportHttpVersion, super::cache::AccountProperties)> {
        match Self::fetch_initial_account_properties_for_endpoint(
            runtime,
            http_client_factory,
            account,
            client_id,
            fault_injection_enabled,
        )
        .await
        {
            Ok(result) => Ok(result),
            Err(primary_error) if !account.backup_endpoints().is_empty() => {
                tracing::warn!(
                    endpoint = %AccountEndpoint::from(account),
                    error = %primary_error,
                    "primary endpoint probe failed; trying backup endpoints"
                );

                for backup_url in account.backup_endpoints() {
                    let backup_account = Self::with_endpoint(account, backup_url.clone());
                    match Self::fetch_initial_account_properties_for_endpoint(
                        runtime,
                        http_client_factory,
                        &backup_account,
                        client_id,
                        fault_injection_enabled,
                    )
                    .await
                    {
                        Ok(result) => {
                            // The HTTP version is negotiated with the backup's gateway,
                            // which may differ from the primary. Any mismatch is
                            // self-correcting: handle_refresh_failure will re-probe
                            // when the primary recovers.
                            return Ok(result);
                        }
                        Err(e) => {
                            tracing::warn!(
                                backup_endpoint = %backup_url,
                                error = %e,
                                "backup endpoint probe failed; trying next"
                            );
                        }
                    }
                }

                tracing::error!(
                    endpoint = %AccountEndpoint::from(account),
                    backup_count = account.backup_endpoints().len(),
                    "all endpoints exhausted during HTTP version probe"
                );
                Err(primary_error)
            }
            Err(error) => Err(error),
        }
    }

    /// Probes the HTTP version for a single endpoint.
    async fn fetch_initial_account_properties_for_endpoint(
        runtime: &CosmosDriverRuntime,
        http_client_factory: &Arc<
            dyn crate::pipeline::transport::http_client_factory::HttpClientFactory,
        >,
        account: &AccountReference,
        client_id: &azure_core::http::headers::HeaderValue,
        fault_injection_enabled: bool,
    ) -> crate::error::Result<(TransportHttpVersion, super::cache::AccountProperties)> {
        if !runtime.connection_pool().is_http2_allowed() {
            // User explicitly disabled HTTP/2 — skip the probe.
            let (props, _) = Self::fetch_account_properties_with_version(
                runtime,
                http_client_factory,
                account,
                TransportHttpVersion::Http11,
                client_id,
                fault_injection_enabled,
                None,
            )
            .await?;
            return Ok((TransportHttpVersion::Http11, props));
        }

        // Try HTTP/2-only via the bootstrap transport (which is HTTP/2-only).
        // If fault injection is enabled, pass the driver's factory so FI rules apply to the probe.
        match Self::fetch_account_properties_with_runtime(
            runtime,
            account,
            if fault_injection_enabled {
                Some(http_client_factory)
            } else {
                None
            },
            client_id,
            fault_injection_enabled,
            None,
        )
        .await
        {
            Ok(props) => {
                tracing::trace!(
                    endpoint = %AccountEndpoint::from(account),
                    "HTTP/2 probe succeeded; using HTTP/2 transport"
                );
                Ok((TransportHttpVersion::Http2, props))
            }
            Err(error)
                if Self::should_downgrade_http2(
                    TransportHttpVersion::Http2,
                    &error,
                    runtime.connection_pool().is_http2_allowed(),
                ) =>
            {
                tracing::warn!(
                    endpoint = %AccountEndpoint::from(account),
                    error = %error,
                    "HTTP/2 probe failed with protocol incompatibility; falling back to HTTP/1.1"
                );

                let (props, _) = Self::fetch_account_properties_with_version(
                    runtime,
                    http_client_factory,
                    account,
                    TransportHttpVersion::Http11,
                    client_id,
                    fault_injection_enabled,
                    None,
                )
                .await?;
                Ok((TransportHttpVersion::Http11, props))
            }
            Err(error) => Err(error),
        }
    }

    /// Creates a temporary `AccountReference` targeting a single backup endpoint.
    ///
    /// `backup_endpoints` are intentionally omitted: this reference is used for
    /// a single-endpoint probe inside the fallback loop and must not trigger
    /// its own recursive fallback.
    fn with_endpoint(account: &AccountReference, endpoint: Url) -> AccountReference {
        AccountReference::builder(endpoint)
            .auth(account.auth().clone())
            .build()
            .expect("auth is always present when cloned from existing AccountReference")
    }

    /// Builds the shared per-request `DiagnosticsContextBuilder` envelope used by both
    /// the operation pipeline (`execute_operation_direct` Step 7) and the off-pipeline
    /// account-properties bootstrap fetch. Returns the builder plus the resolved
    /// `TransportSecurity` for the endpoint.
    fn new_diagnostics_envelope(
        runtime: &CosmosDriverRuntime,
        activity_id: crate::models::ActivityId,
        endpoint: &AccountEndpoint,
        fault_injection_enabled: bool,
    ) -> (DiagnosticsContextBuilder, TransportSecurity) {
        let mut diagnostics = DiagnosticsContextBuilder::new(
            activity_id,
            Arc::clone(runtime.diagnostics_options_arc()),
        );
        diagnostics.set_cpu_monitor(runtime.cpu_monitor().clone());
        diagnostics.set_machine_id(Arc::clone(runtime.machine_id()));
        #[cfg(feature = "fault_injection")]
        if fault_injection_enabled {
            diagnostics.set_fault_injection_enabled(true);
        }
        #[cfg(not(feature = "fault_injection"))]
        let _ = fault_injection_enabled;
        let transport_security = if runtime
            .connection_pool()
            .server_certificate_validation()
            .allows_insecure_connection(endpoint)
        {
            TransportSecurity::EmulatorWithInsecureCertificates
        } else {
            TransportSecurity::Secure
        };
        (diagnostics, transport_security)
    }

    /// Builds the diagnostics envelope surfaced when the outer planning
    /// deadline cancels nested query-plan or topology work.
    fn new_planning_diagnostics(
        &self,
        account: &AccountReference,
        operation_name: Option<&'static str>,
    ) -> DiagnosticsContextBuilder {
        let endpoint = AccountEndpoint::from(account);
        let fault_injection_enabled = {
            #[cfg(feature = "fault_injection")]
            {
                self.fault_injection_enabled
            }
            #[cfg(not(feature = "fault_injection"))]
            {
                false
            }
        };
        let (mut diagnostics, _) = Self::new_diagnostics_envelope(
            &self.runtime,
            ActivityId::new_uuid(),
            &endpoint,
            fault_injection_enabled,
        );
        if let Some(operation_name) = operation_name {
            diagnostics.set_operation_name(operation_name);
        }
        diagnostics
    }

    /// Fetches account properties using a specific adaptive transport. Off-pipeline by
    /// design (the driver / operation pipeline does not yet exist at bootstrap, nor for
    /// the 5-minute background refresh callback) but still produces a `DiagnosticsContext`
    /// matching the data-plane shape so error consumers see the same fields.
    #[expect(
        clippy::too_many_arguments,
        reason = "metadata requests carry identity, diagnostics and an optional pinned retry policy"
    )]
    async fn fetch_account_properties_with_transport(
        runtime: &CosmosDriverRuntime,
        transport: &crate::pipeline::transport::adaptive_transport::AdaptiveTransport,
        account: &AccountReference,
        region: Option<&crate::options::Region>,
        user_agent: &azure_core::http::headers::HeaderValue,
        client_id: &azure_core::http::headers::HeaderValue,
        fault_injection_enabled: bool,
        throttling: Option<&ThrottlingRetryOptions>,
    ) -> crate::error::Result<super::cache::AccountProperties> {
        let endpoint = AccountEndpoint::from(account);
        let endpoint_url = endpoint.join_path("/");
        // Diagnostics label tracks whether this is the global bootstrap probe (None)
        // or a regional-fallback refresh (Some). Without this, regional refresh
        // failures render with `region = None` and consumers lose the signal that
        // distinguishes "primary down" from "this specific region down".
        let cosmos_endpoint = match region {
            Some(region) => CosmosEndpoint::regional(region.clone(), endpoint_url.clone()),
            None => CosmosEndpoint::global(endpoint_url.clone()),
        };

        // Off-pipeline envelope: same shape as the operation pipeline's Step 7 so
        // err.diagnostics() exposes the same fields data-plane callers see.
        let (mut diagnostics, transport_security) = Self::new_diagnostics_envelope(
            runtime,
            crate::models::ActivityId::new_uuid(),
            &endpoint,
            fault_injection_enabled,
        );
        // NOTE: `transport.diagnostics_http_version()` reflects the *currently configured*
        // version on the adaptive transport. For the very first bootstrap call this is the
        // pre-negotiation policy (the HTTP/2 probe in `CosmosDriver::initialize` runs AFTER
        // this fetch in the `with_runtime` path used by `new`). Subsequent refreshes and
        // `_with_version` calls record the post-negotiation value. Probing first would
        // require a separate diagnostics envelope around the probe itself; we accept the
        // pre-negotiation label on bootstrap as the lower-risk tradeoff.
        // Bootstrap fetch runs off the normal transport pipeline, so it applies
        // both the connectivity-retry loop and the same 429 throttle-retry
        // budget the metadata pipeline uses (previously bootstrap had no 429
        // retry at all).
        let mut connectivity_retry_count = 0_u32;
        // Some(empty) pins absent fields too; only standalone bootstrap/background
        // requests may resolve the current runtime generation.
        let throttling_retry_options = throttling.cloned().unwrap_or_else(|| {
            let view = OperationOptionsView::new(
                Some(Arc::clone(runtime.env_operation_options())),
                Some(runtime.default_operation_options()),
                None,
                None,
            );
            let throttling = view.throttling_retry_options();
            ThrottlingRetryOptions {
                max_retry_count: throttling.max_retry_count().copied(),
                max_retry_wait_time: throttling.max_retry_wait_time().copied(),
            }
        });
        let max_throttle_attempts = throttling_retry_options
            .max_retry_count
            .unwrap_or(METADATA_MAX_THROTTLE_ATTEMPTS);
        let max_throttle_wait_time = throttling_retry_options
            .max_retry_wait_time
            .unwrap_or(METADATA_MAX_THROTTLE_WAIT);
        let throttle_policy = ThrottleRetryPolicy::with_limits(
            max_throttle_attempts,
            max_throttle_wait_time,
            METADATA_MAX_PER_RETRY_DELAY,
        );
        let mut throttle = ThrottleRetryProgress::default();
        let mut execution_context = ExecutionContext::Initial;
        let (response, cosmos_headers, status_code, sub_status, cosmos_status) = loop {
            let request_handle = diagnostics.start_request(
                execution_context,
                PipelineKind::Metadata,
                transport_security,
                transport.diagnostics_kind(),
                transport.diagnostics_http_version(),
                &cosmos_endpoint,
            );
            for _ in 0..connectivity_retry_count {
                diagnostics.increment_local_shard_retry_count(request_handle);
            }

            // `build_account_properties_request` applies the standard cosmos headers
            // and the `x-ms-cosmos-use-thinclient: true` discovery opt-in so the
            // server emits `thinClient*Locations` when the federation supports it.
            let mut request =
                Self::build_account_properties_request(&endpoint, user_agent, client_id);

            // Tag the request so `FaultInjectingHttpClient` can match
            // `FaultOperationType::MetadataReadDatabaseAccount` rules against the
            // bootstrap fetch. Mirrors the data-plane tag in `operation_pipeline`.
            #[cfg(feature = "fault_injection")]
            cosmos_headers::apply_fault_injection_operation_tag(
                &mut request.headers,
                crate::fault_injection::FaultOperationType::MetadataReadDatabaseAccount,
            );

            if let Err(err) = request_signing::sign_request(
                &mut request,
                account.auth(),
                &AuthorizationContext::new(
                    azure_core::http::Method::Get,
                    ResourceType::DatabaseAccount,
                    "",
                ),
            )
            .await
            {
                // Sign failure: request never went on the wire.
                let sign_status = err.status();
                diagnostics.fail_transport_request(
                    request_handle,
                    err.to_string(),
                    RequestSentStatus::NotSent,
                    sign_status,
                );
                diagnostics
                    .set_operation_status(sign_status.status_code(), sign_status.sub_status());
                return Err(crate::error::CosmosErrorBuilder::from_error(err)
                    .with_context(format!("AccountProperties sign_request for {endpoint}"))
                    .with_diagnostics(Arc::new(diagnostics.complete()))
                    .build());
            }

            let response = match transport.send(&request).await {
                Ok(r) => r,
                Err(e) => {
                    if should_retry_account_properties_connectivity_error(
                        &e.error,
                        connectivity_retry_count,
                    ) {
                        connectivity_retry_count += 1;
                        let delay =
                            account_properties_connectivity_retry_delay(connectivity_retry_count);
                        tracing::debug!(
                            endpoint = %endpoint,
                            retry_count = connectivity_retry_count,
                            ?delay,
                            error = %e.error,
                            "retrying AccountProperties fetch after connectivity failure"
                        );
                        diagnostics.fail_transport_request(
                            request_handle,
                            e.error.to_string(),
                            e.request_sent,
                            e.error.status(),
                        );
                        azure_core::sleep(
                            azure_core::time::Duration::try_from(delay)
                                .unwrap_or(azure_core::time::Duration::ZERO),
                        )
                        .await;
                        execution_context = ExecutionContext::TransportRetry;
                        continue;
                    }

                    let send_status = e.error.status();
                    diagnostics.fail_transport_request(
                        request_handle,
                        e.error.to_string(),
                        e.request_sent,
                        send_status,
                    );
                    diagnostics
                        .set_operation_status(send_status.status_code(), send_status.sub_status());
                    return Err(crate::error::CosmosErrorBuilder::from_error(e.error)
                        .with_context(format!("AccountProperties fetch from {endpoint}"))
                        .with_diagnostics(Arc::new(diagnostics.complete()))
                        .build());
                }
            };

            let cosmos_headers =
                crate::models::CosmosResponseHeaders::from_headers(&response.headers);
            let status_code = azure_core::http::StatusCode::from(response.status);
            let sub_status = cosmos_headers.substatus;
            let cosmos_status = crate::error::CosmosStatus::from_parts(status_code, sub_status);

            diagnostics.record_response(request_handle, status_code, &cosmos_headers);

            // Retry 429s using the shared metadata throttle budget before
            // surfacing the error.
            if cosmos_status.is_throttled() {
                if let Some(delay) =
                    throttle.try_retry(cosmos_headers.retry_after_ms, &throttle_policy)
                {
                    azure_core::sleep(
                        azure_core::time::Duration::try_from(delay)
                            .unwrap_or(azure_core::time::Duration::ZERO),
                    )
                    .await;
                    execution_context = ExecutionContext::OperationRetry;
                    continue;
                }
            }

            break (
                response,
                cosmos_headers,
                status_code,
                sub_status,
                cosmos_status,
            );
        };

        // Gate parsing on HTTP status. Non-2xx bodies (5xx envelopes, AAD 401/403, proxy text)
        // would otherwise serde-fail and surface as `SERIALIZATION_RESPONSE_BODY_INVALID`.
        // 3xx is treated as non-success here as a safety net: the production reqwest client
        // built by `DefaultHttpClientFactory` keeps reqwest's default `Policy::limited(10)` and
        // transparently follows 3xx redirects on the wire (see
        // `bootstrap_transport_follows_3xx_redirects_against_real_server` for the end-to-end
        // proof). A 3xx that still reaches this branch therefore means a redirect
        // the transport could not follow — hop-limit exhausted, missing/relative
        // Location, scheme downgrade blocked by reqwest, etc. — and we surface it
        // as `CosmosError` with the upstream status preserved rather than letting
        // the redirect body parse-fail.
        if !status_code.is_success() {
            diagnostics.set_operation_status(status_code, sub_status);
            let diagnostics_arc = Arc::new(diagnostics.complete());
            return Err(crate::error::CosmosError::builder()
                .with_status(cosmos_status)
                .with_response_parts(crate::models::CosmosResponsePayload::new(
                    response.body,
                    cosmos_headers,
                ))
                .with_diagnostics(diagnostics_arc)
                .with_message(format!(
                    "AccountProperties fetch from {endpoint} returned HTTP {status_code}"
                ))
                .build());
        }

        let props = match Self::parse_account_properties_payload(&response.body) {
            Ok(props) => props,
            Err(err) => {
                // Operation-status reflects the synthetic serialization failure, not
                // the wire 2xx — keeps diagnostics consistent with the data-plane
                // pipeline, where parse failures rebrand operation status.
                let parse_status = err.status();
                diagnostics
                    .set_operation_status(parse_status.status_code(), parse_status.sub_status());
                let diagnostics_arc = Arc::new(diagnostics.complete());
                return Err(crate::error::CosmosErrorBuilder::from_error(err)
                    .with_response_parts(crate::models::CosmosResponsePayload::new(
                        crate::models::ResponseBody::NoPayload,
                        cosmos_headers,
                    ))
                    .with_diagnostics(diagnostics_arc)
                    .with_context(format!("AccountProperties payload from {endpoint}"))
                    .build());
            }
        };
        tracing::info!(
            endpoint = %endpoint,
            write_region = ?props.write_region(),
            readable_locations = props.readable_locations.len(),
            writable_locations = props.writable_locations.len(),
            thin_client_readable_locations = props.thin_client_readable_locations.len(),
            thin_client_writable_locations = props.thin_client_writable_locations.len(),
            thin_client_readable_regions = ?props.gateway_v2_readable_regions(),
            thin_client_writable_regions = ?props.gateway_v2_writable_regions(),
            "AccountProperties retrieved successfully"
        );
        Ok(props)
    }

    /// Builds the unsigned `getDatabaseAccount` HTTP request.
    ///
    /// Always sets `x-ms-cosmos-use-thinclient: true` so the server emits
    /// `thinClient*Locations` whenever the federation has thin-client
    /// enabled. Without this header the server suppresses those fields and
    /// Gateway 2.0 is silently disabled.
    fn build_account_properties_request(
        endpoint: &AccountEndpoint,
        user_agent: &azure_core::http::headers::HeaderValue,
        client_id: &azure_core::http::headers::HeaderValue,
    ) -> HttpRequest {
        let mut request = HttpRequest {
            url: endpoint.join_path("/"),
            method: azure_core::http::Method::Get,
            headers: azure_core::http::headers::Headers::new(),
            body: None,
            timeout: None,
            #[cfg(feature = "fault_injection")]
            evaluation_collector: None,
            #[cfg(feature = "__internal_transport_observer")]
            observer_context: None,
        };
        cosmos_headers::apply_cosmos_headers(&mut request, user_agent, client_id);
        request.headers.insert(
            GATEWAY_V2_DISCOVERY_OPT_IN,
            azure_core::http::headers::HeaderValue::from_static("true"),
        );
        request
    }

    fn parse_account_properties_payload(
        payload: &[u8],
    ) -> crate::error::Result<super::cache::AccountProperties> {
        serde_json::from_slice(payload).map_err(|e| {
            crate::error::CosmosError::builder()
                .with_status(crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
                .with_message("failed to parse AccountProperties")
                .with_source(e)
                .build()
        })
    }

    fn user_agent_header(user_agent: &UserAgent) -> azure_core::http::headers::HeaderValue {
        azure_core::http::headers::HeaderValue::from(user_agent.as_str().to_owned())
    }

    fn endpoint_for_write_region(
        account: &AccountReference,
        write_region: Option<&AccountRegion>,
    ) -> AccountEndpoint {
        if let Some(region) = write_region {
            return region.database_account_endpoint.clone();
        }

        // Fall back to the account-level endpoint when there is no writable location.
        AccountEndpoint::from(account)
    }

    async fn fetch_account_properties(
        &self,
        account: &AccountReference,
    ) -> crate::error::Result<super::cache::AccountProperties> {
        let fault_injection_enabled = {
            #[cfg(feature = "fault_injection")]
            {
                self.fault_injection_enabled
            }
            #[cfg(not(feature = "fault_injection"))]
            {
                false
            }
        };
        Self::refresh_account_properties(
            &self.runtime,
            &self.http_client_factory,
            account,
            &self.transport,
            &self.user_agent,
            &self.client_id,
            None,
            fault_injection_enabled,
            None,
        )
        .await
    }

    /// Fetches account properties using the current per-account transport.
    ///
    /// Uses the existing transport for the refresh. If the primary endpoint
    /// fails (including HTTP version fallback), tries regional endpoints from
    /// previous account metadata as a last resort.
    ///
    /// - **HTTP/1.1 success**: opportunistically re-probes HTTP/2 and upgrades
    ///   the transport on success.
    /// - **HTTP/2 incompatibility failure**: falls back to HTTP/1.1 and swaps
    ///   the transport.
    /// - **Other transport failure with HTTP/2**: re-probes fully (may discover
    ///   the gateway now requires HTTP/1.1).
    /// - **All primary attempts fail**: tries regional endpoints from
    ///   `previous_props` (the last successfully fetched account metadata).
    ///
    /// This avoids creating transient transport infrastructure on every refresh
    /// cycle. A fresh probe only occurs when the driver is currently pinned to
    /// HTTP/1.1 or when the active transport actually fails, both of which are
    /// expected to be rare in steady-state operation.
    #[expect(
        clippy::too_many_arguments,
        reason = "metadata refresh needs its transport state plus stable request identity"
    )]
    async fn refresh_account_properties(
        runtime: &CosmosDriverRuntime,
        http_client_factory: &Arc<
            dyn crate::pipeline::transport::http_client_factory::HttpClientFactory,
        >,
        account: &AccountReference,
        transport_holder: &Arc<ArcSwap<CosmosTransport>>,
        user_agent: &Arc<UserAgent>,
        client_id: &azure_core::http::headers::HeaderValue,
        previous_props: Option<Arc<super::cache::AccountProperties>>,
        fault_injection_enabled: bool,
        throttling: Option<&ThrottlingRetryOptions>,
    ) -> crate::error::Result<super::cache::AccountProperties> {
        let current_transport = transport_holder.load_full();
        let current_version = current_transport.negotiated_version();
        let endpoint = AccountEndpoint::from(account);
        let metadata_transport = current_transport.get_metadata_transport(&endpoint)?;

        let user_agent_header = Self::user_agent_header(user_agent);
        match Self::fetch_account_properties_with_transport(
            runtime,
            &metadata_transport,
            account,
            None,
            &user_agent_header,
            client_id,
            fault_injection_enabled,
            throttling,
        )
        .await
        {
            Ok(props) => {
                Self::maybe_restore_http2_after_refresh(
                    runtime,
                    http_client_factory,
                    account,
                    transport_holder,
                    current_version,
                    &endpoint,
                    client_id,
                    fault_injection_enabled,
                    throttling,
                )
                .await;
                Ok(props)
            }
            Err(error) => {
                match Self::handle_refresh_failure(
                    runtime,
                    http_client_factory,
                    account,
                    transport_holder,
                    current_version,
                    &endpoint,
                    error,
                    client_id,
                    fault_injection_enabled,
                    throttling,
                )
                .await
                {
                    Ok(props) => Ok(props),
                    Err(primary_error) => {
                        // Primary endpoint failed — try regional endpoints from previous metadata.
                        Self::refresh_via_regional_endpoints(
                            runtime,
                            account,
                            transport_holder,
                            user_agent,
                            client_id,
                            &endpoint,
                            primary_error,
                            previous_props,
                            fault_injection_enabled,
                            throttling,
                        )
                        .await
                    }
                }
            }
        }
    }

    /// Attempts account metadata refresh via regional endpoints.
    ///
    /// Called when the primary global endpoint is unreachable. Iterates through
    /// readable regional endpoints from the previous account metadata and tries
    /// each one.
    #[allow(clippy::too_many_arguments)]
    async fn refresh_via_regional_endpoints(
        runtime: &CosmosDriverRuntime,
        account: &AccountReference,
        transport_holder: &Arc<ArcSwap<CosmosTransport>>,
        user_agent: &Arc<UserAgent>,
        client_id: &azure_core::http::headers::HeaderValue,
        primary_endpoint: &AccountEndpoint,
        primary_error: crate::error::CosmosError,
        previous_props: Option<Arc<super::cache::AccountProperties>>,
        fault_injection_enabled: bool,
        throttling: Option<&ThrottlingRetryOptions>,
    ) -> crate::error::Result<super::cache::AccountProperties> {
        let Some(cached_props) = previous_props else {
            return Err(primary_error);
        };

        // Parse regional URLs once, filtering out the primary and any invalid URLs.
        let regional_endpoints: Vec<(crate::options::Region, Url)> = cached_props
            .readable_locations
            .iter()
            .filter_map(|loc| {
                let url = loc.database_account_endpoint.url().clone();
                let ep = AccountEndpoint::from(url.clone());
                if ep == *primary_endpoint {
                    None
                } else {
                    Some((loc.name.clone(), url))
                }
            })
            .collect();

        if regional_endpoints.is_empty() {
            return Err(primary_error);
        }

        tracing::warn!(
            endpoint = %primary_endpoint,
            error = %primary_error,
            "primary endpoint refresh failed; trying regional endpoints"
        );

        for (region, regional_url) in &regional_endpoints {
            let regional_account = Self::with_endpoint(account, regional_url.clone());
            let regional_ep = AccountEndpoint::from(&regional_account);
            let current_transport = transport_holder.load_full();
            let Ok(regional_transport) = current_transport.get_metadata_transport(&regional_ep)
            else {
                continue;
            };

            let user_agent = Self::user_agent_header(user_agent);
            match Self::fetch_account_properties_with_transport(
                runtime,
                &regional_transport,
                &regional_account,
                Some(region),
                &user_agent,
                client_id,
                fault_injection_enabled,
                throttling,
            )
            .await
            {
                Ok(props) => {
                    // Regional metadata may differ slightly from the primary
                    // (e.g., location ordering). This is acceptable as a transient
                    // fallback; the next successful primary refresh will restore
                    // canonical metadata.
                    return Ok(props);
                }
                Err(e) => {
                    tracing::warn!(
                        regional_endpoint = %regional_url,
                        error = %e,
                        "regional endpoint refresh failed; trying next"
                    );
                }
            }
        }

        tracing::error!(
            endpoint = %primary_endpoint,
            regional_count = regional_endpoints.len(),
            "all endpoints exhausted during account properties refresh"
        );
        Err(primary_error)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "HTTP/2 restoration needs refresh state plus the stable client ID"
    )]
    async fn maybe_restore_http2_after_refresh(
        runtime: &CosmosDriverRuntime,
        http_client_factory: &Arc<
            dyn crate::pipeline::transport::http_client_factory::HttpClientFactory,
        >,
        account: &AccountReference,
        transport_holder: &Arc<ArcSwap<CosmosTransport>>,
        current_version: TransportHttpVersion,
        endpoint: &AccountEndpoint,
        client_id: &azure_core::http::headers::HeaderValue,
        fault_injection_enabled: bool,
        throttling: Option<&ThrottlingRetryOptions>,
    ) {
        if !matches!(current_version, TransportHttpVersion::Http11)
            || !runtime.connection_pool().is_http2_allowed()
        {
            return;
        }

        // Reprobe HTTP/2 using the fault-injecting factory if enabled
        match Self::fetch_account_properties_with_runtime(
            runtime,
            account,
            if fault_injection_enabled {
                Some(http_client_factory)
            } else {
                None
            },
            client_id,
            fault_injection_enabled,
            throttling,
        )
        .await
        {
            Ok(_) => match CosmosTransport::with_factory(
                runtime.connection_pool().clone(),
                Arc::clone(http_client_factory),
                TransportHttpVersion::Http2,
            ) {
                Ok(transport) => {
                    transport_holder.store(Arc::new(transport));
                    tracing::info!(
                        endpoint = %endpoint,
                        "Metadata refresh restored HTTP/2 transport after successful probe"
                    );
                }
                Err(error) => {
                    tracing::warn!(
                        endpoint = %endpoint,
                        %error,
                        "HTTP/2 probe succeeded after metadata refresh, but recreating the HTTP/2 transport failed"
                    );
                }
            },
            Err(error) => {
                tracing::debug!(
                    endpoint = %endpoint,
                    %error,
                    "Metadata refresh succeeded over HTTP/1.1; HTTP/2 reprobe failed, keeping HTTP/1.1 transport"
                );
            }
        }
    }

    /// Handles a metadata refresh failure by re-probing the HTTP version.
    ///
    /// If the error indicates explicit HTTP/2 incompatibility, falls back to
    /// the alternate version directly. Otherwise, performs a full version probe
    /// to determine whether the gateway's protocol support has changed.
    #[allow(clippy::too_many_arguments)]
    async fn handle_refresh_failure(
        runtime: &CosmosDriverRuntime,
        http_client_factory: &Arc<
            dyn crate::pipeline::transport::http_client_factory::HttpClientFactory,
        >,
        account: &AccountReference,
        transport_holder: &Arc<ArcSwap<CosmosTransport>>,
        current_version: TransportHttpVersion,
        endpoint: &AccountEndpoint,
        error: crate::error::CosmosError,
        client_id: &azure_core::http::headers::HeaderValue,
        fault_injection_enabled: bool,
        throttling: Option<&ThrottlingRetryOptions>,
    ) -> crate::error::Result<super::cache::AccountProperties> {
        if Self::should_downgrade_http2(
            current_version,
            &error,
            runtime.connection_pool().is_http2_allowed(),
        ) {
            // Explicit HTTP/2 incompatibility — try the alternate version.
            let fallback_version = Self::alternate_http_version(current_version);
            tracing::warn!(
                endpoint = %endpoint,
                current = ?current_version,
                fallback = ?fallback_version,
                error = %error,
                "Metadata refresh failed with protocol incompatibility; falling back to alternate HTTP version"
            );

            let (props, fallback_transport) = Self::fetch_account_properties_with_version(
                runtime,
                http_client_factory,
                account,
                fallback_version,
                client_id,
                fault_injection_enabled,
                throttling,
            )
            .await?;

            transport_holder.store(Arc::new(fallback_transport));

            return Ok(props);
        }

        // Not a protocol incompatibility — propagate the original error.
        Err(error)
    }

    async fn fetch_container_by_name(
        &self,
        db_name: &str,
        container_name: &str,
        options: OperationOptions,
        absolute_deadline: Option<Instant>,
    ) -> crate::error::Result<ContainerReference> {
        let db_ref = DatabaseReference::from_name(self.account().clone(), db_name.to_owned());
        let operation = CosmosOperation::read_container_by_name(db_ref, container_name.to_owned())
            .with_absolute_deadline(absolute_deadline);

        let container_result = self
            .execute_singleton_operation_inner(operation, options)
            .await?;
        let container_headers = container_result.headers().clone();
        let container_diagnostics = container_result.diagnostics();
        let container_props: ContainerProperties =
            container_result.into_body().into_single().map_err(|e| {
                crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
                    .with_message("failed to deserialize container response")
                    .with_response_parts(crate::models::CosmosResponsePayload::new(
                        crate::models::ResponseBody::NoPayload,
                        container_headers.clone(),
                    ))
                    .with_diagnostics(container_diagnostics.clone())
                    .with_source(e)
                    .build()
            })?;
        let container_rid = container_props
            .system_properties
            .rid
            .clone()
            .ok_or_else(|| {
                crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
                    .with_message("container response missing _rid")
                    .with_response_parts(crate::models::CosmosResponsePayload::new(
                        crate::models::ResponseBody::NoPayload,
                        container_headers.clone(),
                    ))
                    .with_diagnostics(container_diagnostics.clone())
                    .with_source(std::io::Error::other("missing _rid"))
                    .build()
            })?;

        // Derive the database RID from the container RID's encoded byte
        // layout. This avoids an extra `read_database` round-trip — the
        // first 4 decoded bytes of the container RID are the parent database RID.
        let db_rid = crate::models::resource_id::ResourceId::new(container_rid.clone())
            .database_rid()
            .ok_or_else(|| {
                crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
                    .with_message(format!(
                        "failed to extract database RID from container RID '{container_rid}'"
                    ))
                    .with_response_parts(crate::models::CosmosResponsePayload::new(
                        crate::models::ResponseBody::NoPayload,
                        container_headers,
                    ))
                    .with_diagnostics(container_diagnostics)
                    .with_source(std::io::Error::other("invalid container _rid"))
                    .build()
            })?;

        Ok(ContainerReference::new(
            self.account().clone(),
            db_name.to_owned(),
            db_rid.as_str().to_owned(),
            container_props.id.clone().into_owned(),
            container_rid,
            &container_props,
        ))
    }

    /// Fetches a container's metadata from the service addressing it purely by RID.
    ///
    /// The parent database RID is derived from the container RID's encoded byte
    /// layout (the first 4 decoded bytes), so no `read_database` round-trip is
    /// needed. The read response supplies the container's name and partition key.
    /// The resulting [`ContainerReference`] is RID-addressed (it carries no
    /// database name).
    async fn fetch_container_by_rid(
        &self,
        container_rid: &str,
        operation_options: OperationOptions,
    ) -> crate::error::Result<ContainerReference> {
        // A container RID decodes to exactly 8 bytes: the first 4 identify the
        // parent database, the next 4 the container. A shorter value (e.g. a
        // bare 4-byte database RID) or a longer one (e.g. a 16-byte document
        // RID) is not a container RID — fail fast rather than issuing a request
        // that the service would reject, or misrouting a document RID into the
        // `colls` segment.
        let decoded = crate::models::resource_id::decode_rid(container_rid).map_err(|e| {
            crate::error::CosmosError::builder()
                .with_status(crate::error::status_codes::CLIENT_INVALID_RESOURCE_ID)
                .with_message(format!("invalid container RID '{container_rid}'"))
                .with_source(e)
                .build()
        })?;
        if decoded.len() != 8 {
            return Err(crate::error::CosmosError::builder()
                .with_status(crate::error::status_codes::CLIENT_INVALID_RESOURCE_ID)
                .with_message(format!(
                    "'{container_rid}' is not a container RID (decodes to {} bytes; a container RID must be exactly 8)",
                    decoded.len()
                ))
                .with_source(std::io::Error::other("container RID has non-container byte length"))
                .build());
        }
        let db_rid = crate::models::resource_id::ResourceId::new(
            crate::models::resource_id::encode_rid(&decoded[0..4]),
        );

        let container_result = self
            .execute_singleton_operation_inner(
                CosmosOperation::read_container_by_rid(
                    self.account().clone(),
                    db_rid.as_str().to_owned(),
                    container_rid.to_owned(),
                ),
                operation_options,
            )
            .await?;
        let container_headers = container_result.headers().clone();
        let container_diagnostics = container_result.diagnostics();
        let container_props: ContainerProperties =
            container_result.into_body().into_single().map_err(|e| {
                crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
                    .with_message("failed to deserialize container response")
                    .with_response_parts(crate::models::CosmosResponsePayload::new(
                        crate::models::ResponseBody::NoPayload,
                        container_headers.clone(),
                    ))
                    .with_diagnostics(container_diagnostics.clone())
                    .with_source(e)
                    .build()
            })?;

        // Prefer the authoritative RID echoed back by the service; fall back to
        // the caller-supplied RID if the response omits it.
        let resolved_rid = container_props
            .system_properties
            .rid
            .clone()
            .unwrap_or_else(|| container_rid.to_owned());

        Ok(ContainerReference::new_by_rid(
            self.account().clone(),
            db_rid.as_str().to_owned(),
            container_props.id.clone().into_owned(),
            resolved_rid,
            &container_props,
        ))
    }

    /// Creates a new driver instance.
    ///
    /// This is internal - use [`CosmosDriverRuntime::create_driver()`] instead.
    pub(crate) fn new(
        runtime: Arc<CosmosDriverRuntime>,
        options: DriverOptions,
    ) -> crate::error::Result<Arc<Self>> {
        let account = options.account().clone();
        let account_endpoint = AccountEndpoint::from(&account);

        // Reject plaintext http:// endpoints unless they point to an emulator host.
        // Validate the primary endpoint and every backup endpoint before any I/O.
        ensure_endpoint_scheme_allowed(&account_endpoint)?;
        for backup in account.backup_endpoints() {
            ensure_endpoint_scheme_allowed(&AccountEndpoint::from(backup.clone()))?;
        }

        let default_endpoint = CosmosEndpoint::global(account.endpoint().clone());

        // Per-driver User-Agent: compute the cross-SDK feature flags advertised
        // in the header from this driver's effective client configuration —
        // HTTP/2 (runtime connection pool) and PPCB (this driver's partition
        // failover options). When the driver-level suffix override is unset and
        // the flags match the runtime's base flags (the common case), share the
        // runtime's `Arc<UserAgent>` (cheap atomic refcount bump). Otherwise
        // compute a fresh `UserAgent` owned by this driver alone.
        let feature_flags = UserAgentFeatureFlags::from_client_config(
            runtime.connection_pool().is_http2_allowed(),
            options
                .partition_failover_options()
                .circuit_breaker_enabled(),
        );
        let user_agent = match options.user_agent_suffix() {
            Some(suffix) => Arc::new(runtime.user_agent_with_suffix(suffix, feature_flags)),
            None if feature_flags == runtime.user_agent_feature_flags() => {
                Arc::clone(runtime.user_agent())
            }
            None => Arc::new(runtime.user_agent_with_feature_flags(feature_flags)),
        };
        let client_id = azure_core::http::headers::HeaderValue::from(Uuid::new_v4().to_string());

        // Per-driver HTTP client factory: wrap with fault injection if rules
        // are installed on this driver's options; otherwise share the
        // runtime's factory `Arc`. Bootstrap transport (built at runtime
        // construction time) is never wrapped, so rules targeting the
        // initial account-metadata probe only take effect on post-bootstrap
        // refreshes — matching the previous runtime-level FI semantics.
        #[cfg(feature = "fault_injection")]
        let fault_injection_enabled =
            options.fault_injection_rules().is_some() || runtime.fault_injection_enabled();
        let http_client_factory: Arc<
            dyn crate::pipeline::transport::http_client_factory::HttpClientFactory,
        > = {
            #[cfg(feature = "fault_injection")]
            {
                if let Some(rules) = options.fault_injection_rules() {
                    Arc::new(
                        crate::fault_injection::FaultInjectingHttpClientFactory::new(
                            Arc::clone(runtime.http_client_factory()),
                            rules.to_vec(),
                        ),
                    )
                } else {
                    Arc::clone(runtime.http_client_factory())
                }
            }
            #[cfg(not(feature = "fault_injection"))]
            {
                Arc::clone(runtime.http_client_factory())
            }
        };
        #[cfg(feature = "__internal_transport_observer")]
        let http_client_factory: Arc<
            dyn crate::pipeline::transport::http_client_factory::HttpClientFactory,
        > = match options.transport_observer() {
            Some(observer) => Arc::new(
                crate::pipeline::transport::observer::ObservingHttpClientFactory::new(
                    http_client_factory,
                    Arc::clone(observer),
                ),
            ),
            None => http_client_factory,
        };

        // Shared transport holder — used by both the driver and the refresh callback.
        // ArcSwap provides lock-free reads on the hot path (every operation)
        // and only incurs overhead on writes (transport swap, ~every 5 min).
        let transport: Arc<ArcSwap<CosmosTransport>> =
            Arc::new(ArcSwap::from(Arc::clone(runtime.bootstrap_transport())));

        let runtime_for_callback = Arc::clone(&runtime);
        let account_for_callback = account.clone();
        let transport_for_callback = Arc::clone(&transport);
        let user_agent_for_callback = Arc::clone(&user_agent);
        let client_id_for_callback = client_id.clone();
        let factory_for_callback = Arc::clone(&http_client_factory);
        #[cfg(feature = "fault_injection")]
        let fault_injection_for_callback = fault_injection_enabled;
        #[cfg(not(feature = "fault_injection"))]
        let fault_injection_for_callback = false;
        let refresh_callback = Arc::new(
            move |previous_props: Option<Arc<super::cache::AccountProperties>>,
                  throttling: Option<ThrottlingRetryOptions>| {
                let runtime = Arc::clone(&runtime_for_callback);
                let account = account_for_callback.clone();
                let transport_holder = Arc::clone(&transport_for_callback);
                let user_agent = Arc::clone(&user_agent_for_callback);
                let client_id = client_id_for_callback.clone();
                let factory = Arc::clone(&factory_for_callback);
                let fault_injection_enabled = fault_injection_for_callback;
                let fut: BoxFuture<'static, crate::error::Result<super::cache::AccountProperties>> =
                    Box::pin(async move {
                        CosmosDriver::refresh_account_properties(
                            &runtime,
                            &factory,
                            &account,
                            &transport_holder,
                            &user_agent,
                            &client_id,
                            previous_props,
                            fault_injection_enabled,
                            throttling.as_ref(),
                        )
                        .await
                    });
                fut
            },
        );

        // Resolve endpoint_unavailability_ttl from driver → runtime layers, then
        // fall back to env var.
        let endpoint_unavailability_ttl = options
            .operation_options()
            .endpoint_unavailability_ttl
            .or(runtime
                .default_operation_options()
                .endpoint_unavailability_ttl)
            .or(runtime.env_operation_options().endpoint_unavailability_ttl)
            .unwrap_or(Duration::from_secs(60));

        // Wire the Gateway 2.0 connectivity probe. Before routing data-plane
        // traffic to a thin-client proxy endpoint, the store issues a
        // `POST /connectivity-probe` over HTTP/2 and gates Gateway 2.0 off for
        // all regions unless every probe returns 200. The probe shares the
        // data plane's Gateway 2.0 HTTP/2 config so it negotiates the same
        // protocol the real traffic uses. Skip building it entirely when
        // Gateway 2.0 is explicitly disabled or HTTP/2 is unavailable;
        // otherwise the store still no-ops the probe when the account
        // advertises no thin-client endpoints.
        let connectivity_probe: Option<Arc<dyn ConnectivityProbe>> =
            if runtime.connection_pool().gateway_v2_disabled() {
                None
            } else {
                let probe_config = Self::connectivity_probe_http_client_config(
                    runtime.connection_pool(),
                    &account_endpoint,
                );
                let probe_client =
                    http_client_factory.build(runtime.connection_pool(), probe_config)?;
                Some(Arc::new(Http2ConnectivityProbe::new(
                    probe_client,
                    client_id.clone(),
                )))
            };

        let location_state_store = Arc::new(LocationStateStore::new(
            runtime.account_metadata_cache().clone(),
            account_endpoint,
            default_endpoint,
            refresh_callback,
            !runtime.connection_pool().gateway_v2_disabled(),
            endpoint_unavailability_ttl,
            options.partition_failover_options().clone(),
            options.preferred_regions().to_vec(),
            connectivity_probe,
        ));

        // Spawn the background failback loop for partition-level overrides.
        #[cfg(feature = "tokio")]
        location_state_store.start_failback_loop();

        // Spawn the background account-metadata refresh loop so long-running
        // workloads see periodic re-fetch of the database account properties
        // without paying the latency on the request hot path. Per-operation
        // lookups in `execute_operation` use the cheap `get_or_fetch` fast
        // path because freshness is owned by this loop.
        #[cfg(feature = "tokio")]
        location_state_store.start_account_refresh_loop(
            // Lib unit tests ignore the E2E override so job-wide env cannot perturb paused clocks.
            super::routing::background_refresh_interval(&|name| {
                if cfg!(test) {
                    None
                } else {
                    std::env::var(name).ok()
                }
            }),
        );

        // Spawn the background endpoint-probe loop. This makes account-level
        // endpoint failback probe-gated: an endpoint marked unavailable (e.g.
        // firewall-blocked) only rejoins the routing rotation after a
        // lightweight connectivity probe (a `GET /probe` request to that
        // specific endpoint) confirms it is reachable. Without this, the
        // endpoint would be failed back purely on cooldown expiry, have real
        // traffic routed to it, time out, and be re-marked unavailable — a
        // sustained low-throughput loop (issue #4597).
        #[cfg(feature = "tokio")]
        let endpoint_probe_fn: EndpointProbeFn = {
            let account_for_probe = account.clone();
            let transport_for_probe = Arc::clone(&transport);
            let user_agent_for_probe = Arc::clone(&user_agent);
            let client_id_for_probe = client_id.clone();
            Arc::new(move |url: Url| {
                let account = account_for_probe.clone();
                let transport_holder = Arc::clone(&transport_for_probe);
                let user_agent = Arc::clone(&user_agent_for_probe);
                let client_id = client_id_for_probe.clone();
                Box::pin(async move {
                    let probe_account = CosmosDriver::with_endpoint(&account, url);
                    let endpoint = AccountEndpoint::from(&probe_account);
                    let transport = transport_holder.load_full();
                    let Ok(metadata_transport) = transport.get_metadata_transport(&endpoint) else {
                        return false;
                    };
                    let user_agent = CosmosDriver::user_agent_header(&user_agent);
                    probe_endpoint_connectivity(
                        &metadata_transport,
                        &probe_account,
                        &user_agent,
                        &client_id,
                    )
                    .await
                }) as BoxFuture<'static, bool>
            }) as EndpointProbeFn
        };

        // Keep a clone for the internal test hook before the loop takes
        // ownership; integration tests live outside the crate and cannot
        // rebuild this closure themselves.
        #[cfg(all(
            feature = "tokio",
            any(test, feature = "__internal_in_memory_emulator")
        ))]
        let endpoint_probe_fn_for_tests = Arc::clone(&endpoint_probe_fn);

        #[cfg(feature = "tokio")]
        location_state_store.start_endpoint_probe_loop(endpoint_probe_fn);

        // Read the hedge ceiling once, here: it is fixed for the driver's
        // lifetime, and `options` is moved into `Self` below.
        let hedge_budget = HedgeBudget::new(options.hedging_options());
        let pk_range_cache = Arc::new(PartitionKeyRangeCache::new());

        Ok(Arc::new_cyclic(|self_weak| Self {
            self_weak: self_weak.clone(),
            _pk_range_fill_owner: Some(PkRangeFillOwner(Arc::clone(&pk_range_cache))),
            runtime,
            options,
            transport,
            location_state_store,
            #[cfg(all(
                feature = "tokio",
                any(test, feature = "__internal_in_memory_emulator")
            ))]
            endpoint_probe_fn: TestEndpointProbeFn(endpoint_probe_fn_for_tests),
            pk_range_cache,
            pk_range_region_pins: Arc::new(Mutex::new(HashMap::new())),
            hedge_budget: Arc::new(hedge_budget),
            session_manager: Arc::new(SessionManager::new()),
            initialized: Arc::new(AtomicBool::new(false)),
            user_agent,
            client_id,
            http_client_factory,
            #[cfg(feature = "fault_injection")]
            fault_injection_enabled,
            #[cfg(feature = "__internal_native_query_plan")]
            native_query_plan_provider: Arc::new(
                crate::query_plan_native::NativeQueryPlanProvider::new(),
            ),
        }))
    }

    // Share execution state, but never let a fill retain the client-lifetime owner.
    fn metadata_worker(&self) -> Self {
        Self {
            self_weak: self.self_weak.clone(),
            _pk_range_fill_owner: None,
            runtime: Arc::clone(&self.runtime),
            options: self.options.clone(),
            transport: Arc::clone(&self.transport),
            location_state_store: Arc::clone(&self.location_state_store),
            #[cfg(all(
                feature = "tokio",
                any(test, feature = "__internal_in_memory_emulator")
            ))]
            endpoint_probe_fn: TestEndpointProbeFn(Arc::clone(&self.endpoint_probe_fn.0)),
            pk_range_cache: Arc::clone(&self.pk_range_cache),
            pk_range_region_pins: Arc::clone(&self.pk_range_region_pins),
            hedge_budget: Arc::clone(&self.hedge_budget),
            session_manager: Arc::clone(&self.session_manager),
            initialized: Arc::clone(&self.initialized),
            user_agent: Arc::clone(&self.user_agent),
            client_id: self.client_id.clone(),
            http_client_factory: Arc::clone(&self.http_client_factory),
            #[cfg(feature = "fault_injection")]
            fault_injection_enabled: self.fault_injection_enabled,
            #[cfg(feature = "__internal_native_query_plan")]
            native_query_plan_provider: Arc::clone(&self.native_query_plan_provider),
        }
    }

    /// Returns the account reference.
    pub fn account(&self) -> &AccountReference {
        self.options.account()
    }

    /// **Internal test hook -- not part of the public API.**
    ///
    /// Returns cached writable and readable account regions. Integration tests
    /// use this to target individual live-account regions via
    /// `ExcludedRegions`. It does not fetch account metadata; callers should
    /// use it after the driver has been initialized.
    ///
    /// **Do not call from production code.** Available only because
    /// integration tests live outside the crate and cannot reach the account
    /// metadata cache directly. May be changed or removed at any time without
    /// a semver bump.
    #[cfg(any(
        test,
        feature = "__internal_in_memory_emulator",
        feature = "fault_injection"
    ))]
    #[doc(hidden)]
    pub async fn cached_account_regions_for_testing(
        &self,
    ) -> Option<(Vec<crate::options::Region>, Vec<crate::options::Region>)> {
        let (_, _, writable, readable) = self.cached_account_configuration_for_testing().await?;
        Some((writable, readable))
    }

    /// **Internal test hook -- not part of the public API.**
    ///
    /// Returns the account consistency, multi-write flag, and writable/readable
    /// regions observed in the account-properties response used to initialize
    /// this driver.
    #[cfg(any(
        test,
        feature = "__internal_in_memory_emulator",
        feature = "fault_injection"
    ))]
    #[doc(hidden)]
    pub async fn cached_account_configuration_for_testing(
        &self,
    ) -> Option<(
        String,
        bool,
        Vec<crate::options::Region>,
        Vec<crate::options::Region>,
    )> {
        let endpoint = AccountEndpoint::from(self.options.account());
        let props = self.runtime.account_metadata_cache().get(&endpoint).await?;
        let writable = props
            .writable_locations
            .iter()
            .map(|location| location.name.clone())
            .collect();
        let readable = props
            .readable_locations
            .iter()
            .map(|location| location.name.clone())
            .collect();
        Some((
            props
                .user_consistency_policy
                .default_consistency_level
                .to_string(),
            props.enable_multiple_write_locations,
            writable,
            readable,
        ))
    }

    /// Returns the continuous backup flag from cached account discovery, without fetching it again.
    #[cfg(feature = "__internal_in_memory_emulator")]
    #[doc(hidden)]
    pub async fn cached_continuous_backup_enabled_for_testing(&self) -> Option<bool> {
        let endpoint = AccountEndpoint::from(self.options.account());
        let props = self.runtime.account_metadata_cache().get(&endpoint).await?;
        Some(props.continuous_backup_enabled)
    }

    /// Returns the runtime.
    pub fn runtime(&self) -> &CosmosDriverRuntime {
        &self.runtime
    }

    /// Returns the driver options.
    pub fn options(&self) -> &DriverOptions {
        &self.options
    }

    /// Returns the User-Agent stamped on every request this driver issues.
    ///
    /// When the driver was constructed with no
    /// [`DriverOptions::user_agent_suffix()`] override, this returns a clone of
    /// the runtime's `Arc<UserAgent>` — drivers built from the same runtime
    /// without an override share one `UserAgent` allocation. Otherwise this
    /// returns the driver's freshly-computed `UserAgent`.
    pub fn user_agent(&self) -> &Arc<UserAgent> {
        &self.user_agent
    }

    /// Returns the per-driver HTTP client factory.
    ///
    /// Used by data-plane and refresh paths to build per-account transports.
    /// Equivalent to the runtime's factory when this driver has no fault
    /// injection rules; otherwise wraps the runtime's factory with a
    /// fault-injecting factory carrying this driver's rules.
    #[allow(dead_code)]
    pub(crate) fn http_client_factory(
        &self,
    ) -> &Arc<dyn crate::pipeline::transport::http_client_factory::HttpClientFactory> {
        &self.http_client_factory
    }

    /// Returns whether fault injection is enabled for this driver.
    #[cfg(feature = "fault_injection")]
    #[allow(dead_code)]
    pub(crate) fn fault_injection_enabled(&self) -> bool {
        self.fault_injection_enabled
    }

    /// **Internal test hook -- not part of the public API.**
    ///
    /// Returns the current value of the partition-level PPAF flag
    /// (`per_partition_automatic_failover_enabled`) from the live
    /// `PartitionEndpointState`. Used by integration tests to verify that
    /// the driver's background account-refresh loop picks up dynamic
    /// changes to `AccountProperties.enable_per_partition_failover_behavior`.
    ///
    /// **Do not call from production code.** Available only because
    /// integration tests live outside the crate and cannot reach the
    /// `pub(crate)` `LocationStateStore::snapshot` API directly. May be
    /// changed or removed at any time without a semver bump.
    #[cfg(any(test, feature = "__internal_in_memory_emulator"))]
    #[doc(hidden)]
    pub fn is_per_partition_automatic_failover_enabled_for_testing(&self) -> bool {
        self.location_state_store
            .snapshot()
            .partitions
            .per_partition_automatic_failover_enabled
    }

    /// **Internal test hook -- not part of the public API.**
    ///
    /// Returns whether any account-level endpoint whose host matches `host`
    /// currently carries an "unavailable" mark in the live routing snapshot.
    /// Matching by host (rather than full URL) keeps integration tests robust
    /// to scheme/path/trailing-slash normalization of the stored key.
    ///
    /// Used to assert probe-gated failback transitions (marked -> still marked
    /// after a failed probe -> cleared after a successful probe).
    ///
    /// **Do not call from production code.** May change or be removed at any
    /// time without a semver bump.
    #[cfg(any(test, feature = "__internal_in_memory_emulator"))]
    #[doc(hidden)]
    pub fn is_endpoint_host_marked_unavailable_for_testing(&self, host: &str) -> bool {
        self.location_state_store
            .account_snapshot()
            .unavailable_endpoints
            .keys()
            .any(|url| url.host_str() == Some(host))
    }

    /// **Internal test hook -- not part of the public API.**
    ///
    /// Marks the regional endpoint for `region` unavailable (seeds the state
    /// the probe loop later clears). Returns `false` if no endpoint for
    /// `region` exists in the current routing snapshot.
    ///
    /// **Do not call from production code.** May change or be removed at any
    /// time without a semver bump.
    #[cfg(any(test, feature = "__internal_in_memory_emulator"))]
    #[doc(hidden)]
    pub fn mark_region_endpoint_unavailable_for_testing(
        &self,
        region: &crate::options::Region,
    ) -> bool {
        self.location_state_store
            .mark_region_endpoint_unavailable_for_testing(region)
    }

    /// **Internal test hook -- not part of the public API.**
    ///
    /// Runs exactly one iteration of the account-level endpoint
    /// probe-and-failback sweep using the real connectivity-probe closure (the
    /// same one the background loop owns). Lets integration tests drive
    /// probe-gated failback deterministically instead of waiting for the
    /// 60-second background interval. Endpoints are only probed once their
    /// unavailability cooldown (`endpoint_unavailability_ttl`) has elapsed, so
    /// tests configure a short TTL via [`DriverOptions`].
    ///
    /// **Do not call from production code.** May change or be removed at any
    /// time without a semver bump.
    #[cfg(all(
        feature = "tokio",
        any(test, feature = "__internal_in_memory_emulator")
    ))]
    #[doc(hidden)]
    pub async fn run_endpoint_probe_once_for_testing(&self) {
        self.location_state_store
            .probe_and_failback_unavailable_endpoints(&self.endpoint_probe_fn.0)
            .await;
    }

    /// Returns the current per-account transport.
    ///
    /// Lock-free via ArcSwap::load_full() — returns a cloned Arc with no
    /// reader-counter contention between concurrent callers.
    fn transport(&self) -> Arc<CosmosTransport> {
        self.transport.load_full()
    }

    /// Test-only API. Returns a snapshot of the per-partition hub-region cache as
    /// `(pk_range_id, current_endpoint_url)` pairs.
    ///
    /// Reads `PartitionEndpointState::failover_overrides`, which on a
    /// PPAF-enabled single-master account doubles as the hub-region cache
    /// for reads (populated by the `hub_region_cache_populate_target`
    /// pipeline hook when a hub-region-only retry succeeds).
    #[cfg(any(test, feature = "__internal_testing"))]
    pub fn __test_only_hub_region_cache_snapshot(&self) -> Vec<(String, String)> {
        let snapshot = self.location_state_store.snapshot();
        snapshot
            .partitions
            .failover_overrides
            .iter()
            .map(|(pk_range_id, entry)| {
                (
                    pk_range_id.as_str().to_owned(),
                    entry.current_endpoint.url().to_string(),
                )
            })
            .collect()
    }

    /// Refreshes account metadata and regional routing without waiting for the
    /// regular refresh interval. This unsupported API is for testing only.
    ///
    /// # Errors
    ///
    /// Returns an error if account metadata cannot be fetched or cached.
    #[cfg(feature = "__internal_testing")]
    #[doc(hidden)]
    pub async fn __test_only_refresh_account_metadata(&self) -> crate::error::Result<()> {
        self.location_state_store
            .refresh_account_properties_inner(None)
            .await
    }

    /// Test-only API. Forces `per_partition_automatic_failover_enabled = true`
    /// on the driver's partition state.
    #[cfg(any(test, feature = "__internal_testing"))]
    pub fn __test_only_force_ppaf_enabled(&self) {
        self.location_state_store.apply_partition(|current| {
            let mut next = current.clone();
            next.per_partition_automatic_failover_enabled = true;
            crate::driver::routing::partition_endpoint_state::PartitionStateUpdate::Updated(next)
        });
    }

    /// Eagerly primes the account metadata cache and creates the per-account transport.
    ///
    /// Performs an HTTP/2 probe to detect protocol support, then creates the
    /// appropriate transport (sharded HTTP/2 or unsharded HTTP/1.1). Also caches
    /// the account properties for regional endpoint resolution.
    ///
    /// This method is called automatically by
    /// [`CosmosDriverRuntime::create_driver`](crate::CosmosDriverRuntime::create_driver).
    /// Callers may invoke it again to retry if the initial attempt failed
    /// (the result is idempotent).
    pub async fn initialize(&self) -> crate::error::Result<()> {
        self.initialize_inner()
            .await
            .map_err(crate::error::CosmosError::into_public_error)
    }

    async fn initialize_inner(&self) -> crate::error::Result<()> {
        let account = self.options.account();
        let account_endpoint = AccountEndpoint::from(account);

        // Probe HTTP version and fetch account properties in one step.
        let fault_injection_enabled = {
            #[cfg(feature = "fault_injection")]
            {
                self.fault_injection_enabled
            }
            #[cfg(not(feature = "fault_injection"))]
            {
                false
            }
        };
        let (negotiated_version, properties) = Self::fetch_initial_account_properties(
            &self.runtime,
            &self.http_client_factory,
            account,
            &self.client_id,
            fault_injection_enabled,
        )
        .await?;

        tracing::info!(
            endpoint = %account_endpoint,
            version = ?negotiated_version,
            "HTTP version negotiated for account"
        );

        // Cache the properties.
        let cached_properties = self
            .runtime
            .account_metadata_cache()
            .get_or_fetch(account_endpoint, || async { Ok(properties) })
            .await?;

        // Seed the routing snapshot with the initial account properties so
        // server-controlled flags (PPAF/PPCB) and writable-region selection
        // are correct before the first operation runs. The probe runs first so
        // the first operation routes against a probe-verified Gateway 2.0
        // snapshot rather than the optimistic snapshot derived from
        // `thinClient*Locations` alone.
        self.location_state_store
            .sync_account_properties_with_probe(
                cached_properties,
                self.location_state_store.default_endpoint(),
            )
            .await;

        // Create the per-account transport with the negotiated version.
        let new_transport = Arc::new(CosmosTransport::with_factory(
            self.runtime.connection_pool().clone(),
            Arc::clone(&self.http_client_factory),
            negotiated_version,
        )?);

        self.transport.store(new_transport);
        self.initialized.store(true, Ordering::Release);
        Ok(())
    }

    /// Eagerly primes the container metadata and, by default, partition topology caches.
    ///
    /// Resolves container properties (partition key definition, resource ID)
    /// and caches them. When partition topology mode is
    /// [`Eager`](PartitionTopologyCacheMode::Eager), this also loads the complete
    /// partition key range map.
    ///
    /// Returns an error if the container or its eagerly loaded topology cannot
    /// be resolved.
    pub async fn prime_container(
        &self,
        db_name: &str,
        container_name: &str,
    ) -> crate::error::Result<()> {
        self.resolve_container_by_name(db_name, container_name, OperationOptions::default())
            .await?;
        Ok(())
    }

    /// Constructs an [`OperationOptionsView`] for resolving options across all layers.
    ///
    /// The view resolves options in priority order (highest first):
    /// 1. Environment `{ENV}_OVERRIDE` kill switches - fleet-wide incident override
    /// 2. `OperationOptions` - operation-specific overrides
    /// 3. `DriverOptions` - driver-level defaults
    /// 4. `CosmosDriverRuntime` - global runtime defaults
    /// 5. Environment - env vars read at startup
    pub fn operation_options_view<'a>(
        &self,
        operation_options: &'a OperationOptions,
    ) -> OperationOptionsView<'a> {
        if let Some(snapshot) = operation_options.resolution_snapshot_view() {
            return snapshot;
        }
        OperationOptionsView::new_with_override(
            Some(Arc::clone(self.runtime.env_override_operation_options())),
            Some(Arc::clone(self.runtime.env_operation_options())),
            Some(self.runtime.default_operation_options()),
            Some(self.options.operation_options().clone()),
            Some(operation_options),
        )
    }

    /// Computes the layered throughput-control header values for an operation.
    pub(crate) fn effective_throughput_control(
        effective_options: &OperationOptionsView<'_>,
    ) -> ResolvedThroughputControl {
        let throughput_view = effective_options.throughput_control();
        ResolvedThroughputControl {
            throughput_bucket: throughput_view.throughput_bucket().copied(),
            priority_level: throughput_view.priority_level().copied(),
        }
    }

    /// Fetches partition key ranges from the service for the given container.
    ///
    /// Builds a GET request to `/dbs/{db_rid}/colls/{container_rid}/pkranges`
    /// using the `A-IM: Incremental feed` header for changefeed semantics.
    /// When `continuation` is provided, it is sent as the `If-None-Match` header
    /// for incremental fetches. The server may return 304 Not Modified if no
    /// new ranges exist since the last fetch.
    ///
    /// # Retry Policy
    ///
    /// Pipeline batches with bounded retry counts preserve cold-read hedging and regional
    /// failover, including 429/3092. Continuation pages stay region-pinned.
    /// An outer loop retries throttled pages with the same continuation,
    /// and activity ID, dropping batch diagnostics each time. The shared fill
    /// has no caller deadline; individual transport attempts remain bounded.
    /// Signing has no SDK timeout. Dropping the last external driver owner
    /// aborts its fills; credential preparation budgets remain deferred.
    ///
    /// Permanent errors (401 Unauthorized, 403 Forbidden, 404 NotFound) are
    /// terminal and returned to the caller.
    ///
    /// Returns `Ok(None)` if the response cannot be parsed. Pipeline errors are
    /// preserved so topology planning can surface typed failures; cache-only
    /// callers use the lossy wrapper and retain their existing fallback.
    async fn fetch_pk_ranges_from_service(
        driver: Weak<Self>,
        container: ContainerReference,
        continuation: Option<String>,
        region_pin: Option<RegionPin>,
        options: OperationOptions,
    ) -> (
        crate::error::Result<Option<PkRangeFetchResult>>,
        Option<CosmosEndpoint>,
    ) {
        let Some(driver) = driver.upgrade().map(|driver| driver.metadata_worker()) else {
            return (Err(Self::pk_range_fill_stopped()), None);
        };
        // Build the operation through the standard pipeline to get correct
        // URL construction, signing, and cross-region retry behavior.
        let mut operation = CosmosOperation::read_all_partition_key_ranges(container.clone())
            .with_activity_id(ActivityId::new_uuid());

        // Set changefeed If-None-Match precondition for continuation.
        if let Some(token) = continuation.as_deref() {
            operation = operation
                .with_precondition(crate::models::Precondition::if_none_match(token.to_owned()));
        }

        // Typed changefeed headers (`a-im: Incremental feed`, server-decides page size).
        let mut request_headers = operation.request_headers().clone();
        request_headers.incremental_feed = true;
        request_headers.max_item_count = Some(crate::models::MaxItemCountHint::ServerDecides);
        operation = operation.with_request_headers(request_headers);

        // Hedging is decided entirely by `region_pin`: absent (a cold read) the
        // request is hedge-eligible; present it is not. The pin carries that
        // suppression itself rather than going through
        // `AvailabilityStrategy::Disabled`, which the
        // `AZURE_COSMOS_HEDGING_ENABLED` env switch is allowed to override —
        // a region-affine continuation must never be raced regardless of
        // configuration. The pin's endpoint additionally routes the request back
        // to the region that served the cold page, so a failover retry cannot
        // move the chain either.
        let overrides = OperationOverrides {
            region_pin: region_pin.map(Box::new),
            independent_metadata_fill: true,
            ..Default::default()
        };

        let mut throttle_attempt_count = 0u32;
        let (result, serving_endpoint) = loop {
            let result = driver
                .execute_operation_direct(&operation, overrides.clone(), &options)
                .await;
            let serving_endpoint = result
                .as_ref()
                .ok()
                .and_then(|response| driver.response_endpoint(response));
            let Err(error) = &result else {
                break (result, serving_endpoint);
            };
            if !error.status().is_throttled() {
                break (result, serving_endpoint);
            }

            let delay = pk_range_retry_delay(
                throttle_attempt_count,
                error.response().and_then(|r| r.headers().retry_after_ms),
            );
            throttle_attempt_count = throttle_attempt_count.saturating_add(1);
            tracing::debug!(
                container = %container.name(),
                activity_id = %operation.request_headers().activity_id.as_ref().expect("page activity ID"),
                attempt = throttle_attempt_count,
                ?delay,
                "Partition key range page throttled; retrying the same page"
            );
            // Drop this batch's finalized diagnostics before waiting or retrying.
            drop(result);
            azure_core::sleep(
                azure_core::time::Duration::try_from(delay).expect("metadata delay is at most 5s"),
            )
            .await;
        };
        match result {
            Ok(response) => {
                // Capture the region that served this page before the response
                // body is consumed, so the caller can pin subsequent
                // change-feed pages to it.
                let etag = response.headers().etag.as_ref().map(|e| e.to_string());

                // 304 Not Modified is a success outcome for conditional
                // changefeed reads: the cached routing map is still current.
                if response.status().status_code() == azure_core::http::StatusCode::NotModified {
                    return (
                        Ok(Some(PkRangeFetchResult {
                            ranges: vec![],
                            continuation,
                            not_modified: true,
                        })),
                        serving_endpoint,
                    );
                }

                let body_bytes = match response.into_body().single() {
                    Ok(b) => b,
                    Err(_) => {
                        tracing::error!(
                            container = %container.name(),
                            "Partition key ranges response was a feed body, expected single payload"
                        );
                        return (Ok(None), serving_endpoint);
                    }
                };
                match parse_pk_ranges_response(&body_bytes) {
                    Ok(ranges) => (
                        Ok(Some(PkRangeFetchResult {
                            ranges,
                            continuation: etag,
                            not_modified: false,
                        })),
                        serving_endpoint,
                    ),
                    Err(error) => {
                        tracing::error!(
                            container = %container.name(),
                            %error,
                            "Failed to parse partition key ranges response body"
                        );
                        (Err(error), serving_endpoint)
                    }
                }
            }
            Err(e) => {
                // The error is already a typed Cosmos error; just consult
                // its status when classifying terminal vs. transient.
                let http_status = if e.is_from_wire() {
                    Some(e.status().status_code())
                } else {
                    None
                };
                if let Some(status) = http_status {
                    // Permanent errors (auth/config issues) are logged at error
                    // level so operators can distinguish misconfiguration from
                    // transient blips.
                    // TODO: Consider adding a negative-cache TTL to suppress
                    // repeated fetches on permanent errors (401/403/404).
                    if matches!(
                        status,
                        azure_core::http::StatusCode::Unauthorized
                            | azure_core::http::StatusCode::Forbidden
                            | azure_core::http::StatusCode::NotFound
                    ) {
                        tracing::error!(
                            container = %container.name(),
                            status = %status,
                            error = %e,
                            "Permanent error fetching partition key ranges — check account credentials and container existence"
                        );
                        return (Err(e), None);
                    }
                }

                tracing::warn!(
                    container = %container.name(),
                    error = %e,
                    "Transient error fetching partition key ranges from service after exhausting pipeline cross-region retries"
                );
                (Err(e), None)
            }
        }
    }

    /// Maps the region that produced `response` onto the account endpoint that
    /// serves it.
    ///
    /// Used to pin the pages that follow a change-feed cold read. The ETag a
    /// page returns is only meaningful to the region that issued it, so **every**
    /// successful cold page must be recorded — not just the ones an alternate
    /// region won via hedging. Recording only hedge wins would leave the common
    /// primary-answered case unpinned, and a `FailoverRetry`/`SessionRetry` on a
    /// later page would then be free to carry that region-affine ETag into a
    /// different region.
    ///
    /// `None` when the response names no serving region, or when that region is
    /// absent from the account's preferred read endpoints; the caller then falls
    /// back to a pin that carries no endpoint but still forbids hedging.
    fn response_endpoint(
        &self,
        response: &crate::models::CosmosResponse,
    ) -> Option<CosmosEndpoint> {
        let region = response.serving_region()?;
        let snapshot = self.location_state_store.snapshot();
        snapshot
            .account
            .preferred_read_endpoints
            .iter()
            .find(|ep| ep.region() == Some(&region))
            .cloned()
    }

    /// Loads session topology without masking failed refreshes with a cached map.
    ///
    /// The lookup remains bounded by the operation's absolute deadline.
    pub(crate) async fn load_session_token_routing_map(
        &self,
        container: &ContainerReference,
        operation_options: OperationOptions,
        absolute_deadline: Option<Instant>,
        force_refresh: bool,
    ) -> crate::error::Result<Option<Arc<ContainerRoutingMap>>> {
        let lookup = self.pk_range_cache.try_lookup_shared_for_session(
            container,
            force_refresh,
            self.pk_range_page_fetcher(operation_options, absolute_deadline),
            absolute_deadline,
        );
        await_planning_or_deadline(lookup, absolute_deadline)
            .await
            .ok_or_else(|| {
                crate::error::CosmosError::builder()
                    .with_status(crate::models::CosmosStatus::from_parts(
                        azure_core::http::StatusCode::RequestTimeout,
                        Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT),
                    ))
                    .with_message(
                        "end-to-end operation timeout exceeded while loading session topology",
                    )
                    .build()
            })?
    }

    /// Captures progress immediately and schedules repair only for an initialized map.
    pub(crate) async fn capture_response_session_token(
        &self,
        operation: &CosmosOperation,
        headers: &CosmosResponseHeaders,
        options: &OperationOptions,
    ) -> crate::error::Result<()> {
        let captured = self
            .session_manager
            .capture_session_token(operation, headers);
        let Some(container) = operation.container().filter(|_| !captured.is_empty()) else {
            return Ok(());
        };
        if let Some(map) = self.pk_range_cache.cached_routing_map(container).await? {
            let unknown_ranges: Vec<String> = captured
                .iter()
                .filter(|id| map.range(id).is_none() && !map.is_gone(id))
                .map(|id| (*id).to_owned())
                .collect();
            if !unknown_ranges.is_empty() {
                self.pk_range_cache
                    .schedule_refresh_if_current(
                        container,
                        &map,
                        &unknown_ranges,
                        self.pk_range_page_fetcher(options.clone(), None),
                    )
                    .await;
            }
        }
        Ok(())
    }

    /// Builds the page-fetch closure used by the partition-key-range cache.
    ///
    /// Cold reads are hedge-eligible. Continuation reads use the cached region
    /// pin, and failed pinned chains can restart cold without changing the
    /// cached map's pin. A staged pin is promoted only after a new map is
    /// published, so cancellation preserves both halves of the cached state.
    fn pk_range_page_fetcher(
        &self,
        mut options: OperationOptions,
        _absolute_deadline: Option<Instant>,
    ) -> impl Fn(
        ContainerReference,
        Option<String>,
    ) -> BoxFuture<'static, crate::error::Result<Option<PkRangeFetchResult>>>
           + Send
           + Sync
           + 'static {
        // The shared metadata read must not inherit a data request's read strategy.
        options.read_consistency_strategy = Some(ReadConsistencyStrategy::Default);
        let drain_pin = Arc::new(Mutex::new(None::<PkRangeDrainPin>));
        let driver = self.self_weak.clone();
        move |container, continuation| {
            let options = options.clone();
            let drain_pin = drain_pin.clone();
            let driver = driver.clone();
            Box::pin(async move {
                let mut guard = PkRangeDrainPinGuard {
                    pin: drain_pin.clone(),
                    keep: false,
                };
                let (region_pin, generation) = {
                    let driver = driver.upgrade().ok_or_else(Self::pk_range_fill_stopped)?;
                    let cached_map = driver.pk_range_cache.cached_routing_map(&container).await?;
                    let mut drain = drain_pin.lock().expect("pk-range drain pin mutex poisoned");
                    let mut pins = driver
                        .pk_range_region_pins
                        .lock()
                        .expect("pk-range region pin mutex poisoned");
                    let pin = pins.entry(container.clone()).or_default();
                    let drain = drain.get_or_insert_with(|| {
                        let same_map = cached_map.as_ref().is_some_and(|map| {
                            pin.cached.as_ref().is_some_and(|(cached, _)| {
                                Weak::ptr_eq(cached, &Arc::downgrade(map))
                            })
                        });
                        if !same_map {
                            pin.cached = cached_map.as_ref().and_then(|map| {
                                pin.staged
                                    .clone()
                                    .map(|endpoint| (Arc::downgrade(map), endpoint))
                            });
                        }
                        pin.generation = Arc::new(());
                        pin.staged = pin.cached.as_ref().map(|(_, endpoint)| endpoint.clone());
                        PkRangeDrainPin {
                            endpoint: pin.staged.clone(),
                            generation: pin.generation.clone(),
                        }
                    });
                    if continuation.is_none() {
                        drain.endpoint = None;
                        if Arc::ptr_eq(&pin.generation, &drain.generation) {
                            pin.staged = None;
                        }
                        (None, drain.generation.clone())
                    } else {
                        (
                            Some(RegionPin {
                                endpoint: drain.endpoint.clone(),
                            }),
                            drain.generation.clone(),
                        )
                    }
                };
                let is_cold = region_pin.is_none();

                let (result, serving_endpoint) = Box::pin(Self::fetch_pk_ranges_from_service(
                    driver.clone(),
                    container.clone(),
                    continuation,
                    region_pin,
                    options,
                ))
                .await;
                if let Some(endpoint) = serving_endpoint.filter(|_| is_cold) {
                    drain_pin
                        .lock()
                        .expect("pk-range drain pin mutex poisoned")
                        .as_mut()
                        .expect("pk-range drain pin initialized")
                        .endpoint = Some(endpoint.clone());
                    let driver = driver.upgrade().ok_or_else(Self::pk_range_fill_stopped)?;
                    let mut pins = driver
                        .pk_range_region_pins
                        .lock()
                        .expect("pk-range region pin mutex poisoned");
                    if let Some(pin) = pins.get_mut(&container) {
                        if Arc::ptr_eq(&pin.generation, &generation) {
                            pin.staged = Some(endpoint);
                        }
                    }
                }
                // Keep affinity only between successful pages of this chain.
                // A reused fetcher must rebind after completion or cancellation.
                guard.keep = matches!(&result, Ok(Some(page)) if !page.not_modified);
                result
            })
        }
    }

    fn pk_range_fill_stopped() -> crate::error::CosmosError {
        crate::error::CosmosError::builder()
            .with_status(crate::error::status_codes::CLIENT_TOPOLOGY_RESOLUTION_FAILED)
            .with_message("partition key range fill stopped because its driver was dropped")
            .build()
    }

    /// Executes a Cosmos DB operation.
    ///
    /// This method executes an operation by planning it first and then immediately
    /// executing one page. This is sufficient for operations with trivial plans,
    /// such as point operations and single-partition queries.
    /// However, if planning is complicated and multiple pages are going to be requested,
    /// in that case, the caller should use the [`plan_operation`](Self::plan_operation)
    /// method to build a [`OperationPlan`] and then call [`execute_plan`](Self::execute_plan)
    /// for each page of the plan.
    /// Retaining the [`OperationPlan`] allows the caller to resume execution from a
    /// previous page, maintaining all state, and avoiding unnecessary replanning
    /// and continuation token management.
    ///
    /// # Parameters
    ///
    /// - `operation`: The operation to execute.
    /// - `options`: Operation-specific options that override driver and runtime defaults.
    ///
    /// # Returns
    ///
    /// Returns `Ok(Some(response))` when a page of results is produced, or
    /// `Ok(None)` when the pipeline is fully drained (no more pages).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The driver has not been initialized
    /// - Planning fails (e.g. invalid operation target, backend query plan error)
    /// - The HTTP request fails
    ///
    /// # Example
    ///
    /// ```no_run
    /// use azure_data_cosmos_driver::driver::CosmosDriverRuntime;
    /// use azure_data_cosmos_driver::options::{OperationOptions, OperationOptionsBuilder, ContentResponseOnWrite};
    /// use azure_data_cosmos_driver::models::AccountReference;
    /// use url::Url;
    ///
    /// # async fn example() -> azure_data_cosmos_driver::error::Result<()> {
    /// let runtime = CosmosDriverRuntime::builder().build().await?;
    ///
    /// let account = AccountReference::with_account_key(
    ///     Url::parse("https://myaccount.documents.azure.com:443/").unwrap(),
    ///     "my-key",
    /// );
    ///
    /// let driver = runtime
    ///     .create_driver(azure_data_cosmos_driver::options::DriverOptions::builder(account).build())
    ///     .await?;
    ///
    /// // Point operation: plan and execute in one call.
    /// let options = OperationOptionsBuilder::new()
    ///     .with_content_response_on_write(ContentResponseOnWrite::Disabled)
    ///     .build();
    ///
    /// // let result = driver.execute_operation(operation, options, None).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn execute_operation(
        &self,
        operation: CosmosOperation,
        options: OperationOptions,
    ) -> crate::error::Result<Option<crate::models::CosmosResponse>> {
        self.execute_operation_inner(operation, options)
            .await
            .map_err(crate::error::CosmosError::into_public_error)
    }

    async fn execute_operation_inner(
        &self,
        operation: CosmosOperation,
        options: OperationOptions,
    ) -> crate::error::Result<Option<crate::models::CosmosResponse>> {
        // PATCH runs either as one server-side request or through the tracked
        // Read-Modify-Write loop. The client-side arm re-enters this method for
        // its helper Read/Replace operations, so boxing fixes the recursive
        // future size.
        let (operation, options) =
            if operation.operation_type() == crate::models::OperationType::Patch {
                match self.resolve_patch_execution(&operation, &options)? {
                    crate::driver::pipeline::patch_strategy::PatchExecution::ClientSide => {
                        let max_attempts = operation.patch_max_attempts();
                        let option_view = self.operation_options_view(&options);
                        let absolute_deadline = option_view
                            .end_to_end_latency_policy()
                            .map(|policy| std::time::Instant::now() + policy.timeout());
                        let suppress_response_body = matches!(
                            option_view.content_response_on_write(),
                            Some(crate::options::ContentResponseOnWrite::Disabled)
                        );
                        return Box::pin(async {
                            let mut result = crate::driver::pipeline::patch_handler::execute(
                                self,
                                operation,
                                options,
                                max_attempts,
                                absolute_deadline,
                                !suppress_response_body,
                            )
                            .await?;
                            if suppress_response_body {
                                result = result.without_body();
                            }
                            Ok(Some(result))
                        })
                        .await;
                    }
                    crate::driver::pipeline::patch_strategy::PatchExecution::ServerSide {
                        retry_safe,
                    } => {
                        let mut options = options;
                        if self
                            .operation_options_view(&options)
                            .content_response_on_write()
                            .is_none()
                        {
                            options.content_response_on_write =
                                Some(crate::options::ContentResponseOnWrite::Enabled);
                        }
                        (operation.with_patch_retry_safe(retry_safe), options)
                    }
                }
            } else {
                (operation, options)
            };

        // Resolve binary encoding through the same layered view as every other
        // option. Two independent gates apply:
        //   * request-body transcoding — only point **item** operations whose
        //     body is a document (create/read/replace/upsert on a `Document`);
        //   * response negotiation — the same point item ops **plus** query,
        //     which advertises a binary response but keeps a text request body.
        // The options are resolved whenever either gate could fire.
        let resource_type = operation.resource_type();
        let operation_type = operation.operation_type();
        let encodes_request_body = Self::binary_encodes_request_body(resource_type, operation_type);
        let negotiates_response = Self::binary_negotiates_response(resource_type, operation_type);
        let binary = if encodes_request_body || negotiates_response {
            self.operation_options_view(&options)
                .binary_encoding()
                .cloned()
                .unwrap_or_default()
        } else {
            crate::options::BinaryEncodingOptions::default()
        };
        let operation = if binary.enabled && encodes_request_body {
            Self::apply_request_binary_encoding(operation)?
        } else {
            operation
        };

        // TODO: This boxing is a temporary fix to avoid a large future.
        // We need to do some refactoring here to shrink the future size and avoid this heap allocation if possible.
        // `execute_plan` applies the text-response transcode for every plan, so
        // there is nothing further to do here.
        Box::pin(async {
            let container = operation.container().cloned();
            let mut plan = self
                .plan_operation_resolved(
                    operation,
                    &options,
                    None,
                    &PlanOptions::default(),
                    // Reuse the `binary` already resolved above so the shared
                    // `apply_response_negotiation` choke point does not re-resolve
                    // the same layered view for this operation.
                    Some(binary),
                )
                .await?;
            self.execute_plan_inner(&mut plan, container, options).await
        })
        .await
    }

    /// Parses, validates, and resolves a PATCH execution strategy before any
    /// sub-operation or wire request is dispatched.
    fn resolve_patch_execution(
        &self,
        operation: &CosmosOperation,
        options: &OperationOptions,
    ) -> crate::error::Result<crate::driver::pipeline::patch_strategy::PatchExecution> {
        use crate::driver::pipeline::patch_strategy::resolve_patch_strategy;

        let patch_request = operation
            .body()
            .and_then(|body| crate::models::parse_patch_request(body).ok());
        let instructions = patch_request.as_ref();

        if operation
            .precondition()
            .is_some_and(|condition| condition.is_if_none_match())
        {
            return Err(crate::error::CosmosError::builder()
                .with_status(crate::error::status_codes::CLIENT_BAD_REQUEST)
                .with_message("PATCH supports If-Match preconditions; If-None-Match is read-only")
                .build());
        }

        let item_ref = operation
            .partition_key()
            .cloned()
            .and_then(|partition_key| {
                operation
                    .resource_reference()
                    .try_into_item_reference(partition_key)
            })
            .ok_or_else(|| {
                crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::CLIENT_BAD_REQUEST)
                    .with_message(
                        "PATCH dispatch requires an item-level operation with a partition key",
                    )
                    .build()
            })?;

        if let Some(instructions) = instructions.as_ref() {
            if instructions.operations.is_empty() {
                return Err(crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::CLIENT_BAD_REQUEST)
                    .with_message("PATCH operation must include at least one PatchOperation")
                    .build());
            }
            crate::driver::pipeline::patch_handler::validate_partition_key_paths(
                &instructions.operations,
                &item_ref,
            )?;
        }

        #[cfg(feature = "unstable_patch")]
        let requested = self
            .operation_options_view(options)
            .patch_strategy()
            .copied()
            .unwrap_or_default();
        #[cfg(not(feature = "unstable_patch"))]
        let _ = options;
        #[cfg(not(feature = "unstable_patch"))]
        let requested = crate::options::PatchStrategy::Auto;
        if patch_request
            .as_ref()
            .and_then(|request| request.filter_predicate())
            .is_some_and(|condition| condition.trim().is_empty())
        {
            return Err(crate::driver::pipeline::patch_handler::invalid_filter_predicate_error());
        }
        let mut execution = resolve_patch_strategy(requested, instructions)?;
        if matches!(
            execution,
            crate::driver::pipeline::patch_strategy::PatchExecution::ClientSide
        ) && patch_request
            .as_ref()
            .is_some_and(|request| request.filter_predicate().is_some())
        {
            return Err(
                crate::driver::pipeline::patch_handler::unsupported_filter_predicate_error(),
            );
        }
        if patch_request
            .as_ref()
            .is_some_and(|request| request.filter_predicate().is_some())
        {
            // A committed PATCH can make its predicate false, so replay can
            // report a misleading 412 even when the instructions converge.
            if let crate::driver::pipeline::patch_strategy::PatchExecution::ServerSide {
                retry_safe,
            } = &mut execution
            {
                *retry_safe = false;
            }
        }
        tracing::debug!(
            requested_patch_strategy = requested.as_str(),
            patch_execution = execution.as_str(),
            patch_retry_safe = execution.retry_safe(),
            operation_count = instructions
                .as_ref()
                .map(|instructions| instructions.operations.len()),
            "patch strategy resolved"
        );
        Ok(execution)
    }

    /// Whether an operation's **request body** should be transcoded to Cosmos
    /// binary JSON.
    ///
    /// Honored only for point item operations: the resource must be a
    /// [`ResourceType::Document`] and the operation one of create/read/replace/
    /// upsert. Control-plane resources share those operation types but must
    /// never be binary encoded (some carry JSON bodies). Query is excluded — a
    /// query body is a `application/query+json` spec, not a document.
    fn binary_encodes_request_body(
        resource_type: crate::models::ResourceType,
        operation_type: crate::models::OperationType,
    ) -> bool {
        resource_type == crate::models::ResourceType::Document
            && operation_type.supports_binary_request_body()
    }

    /// Whether an operation may advertise a binary **response** via the
    /// `x-ms-cosmos-supported-serialization-formats` header.
    ///
    /// This is a superset of [`binary_encodes_request_body`]: the point item
    /// ops plus `Query` / `SqlQuery`. Change feed (`ReadFeed`) is excluded — the
    /// backend does not honor the negotiation header for it.
    ///
    /// [`binary_encodes_request_body`]: CosmosDriver::binary_encodes_request_body
    fn binary_negotiates_response(
        resource_type: crate::models::ResourceType,
        operation_type: crate::models::OperationType,
    ) -> bool {
        resource_type == crate::models::ResourceType::Document
            && operation_type.supports_binary_response()
    }

    /// Advertises a binary response via the
    /// `x-ms-cosmos-supported-serialization-formats` header when the operation
    /// negotiates one ([`binary_negotiates_response`]) and binary encoding is
    /// enabled. The request body is untouched — this is response negotiation
    /// only, so it is safe for query (whose text `application/query+json` body
    /// must never be transcoded).
    ///
    /// One guard: a caller-set header is never overwritten.
    ///
    /// `request_text_response` deliberately does **not** suppress negotiation.
    /// That flag describes the payload the caller wants handed back, not the
    /// encoding on the wire — the wire stays binary and
    /// [`execute_plan`](CosmosDriver::execute_plan) transcodes the response
    /// before returning it. Suppressing negotiation here would silently forfeit
    /// the bandwidth saving that is the entire point of enabling binary.
    ///
    /// [`binary_negotiates_response`]: CosmosDriver::binary_negotiates_response
    fn apply_response_negotiation(
        &self,
        operation: CosmosOperation,
        options: &OperationOptions,
        resolved_binary: Option<crate::options::BinaryEncodingOptions>,
    ) -> CosmosOperation {
        let resolved_utf8_decoding_mode = self
            .operation_options_view(options)
            .utf8_decoding_mode()
            .copied()
            .unwrap_or_default();
        let operation = operation.with_resolved_utf8_decoding_mode(resolved_utf8_decoding_mode);

        if !Self::binary_negotiates_response(operation.resource_type(), operation.operation_type())
        {
            return operation;
        }
        // Reuse a caller-resolved value when available (the `execute_operation`
        // path already resolved it for the request-body gate); otherwise resolve
        // it here — the query path reaches `plan_operation` directly without a
        // prior resolution.
        let binary = resolved_binary.unwrap_or_else(|| {
            self.operation_options_view(options)
                .binary_encoding()
                .cloned()
                .unwrap_or_default()
        });
        if !binary.enabled {
            return operation;
        }
        // Record the text hand-back BEFORE the caller-set-header guard below.
        // The two decisions are independent: the header is a *wire* choice,
        // `request_text_response` is a *payload-shape* choice. Recording it
        // after the guard would let a caller who sets the header themselves and
        // asks for text silently receive `0x80` bytes, because
        // `emits_binary_payload()` would still be true and `execute_plan` would
        // skip the transcode.
        let operation = if binary.request_text_response {
            operation.transcoding_response_to_text()
        } else {
            operation
        };
        // Never clobber a header a caller already set.
        if operation
            .request_headers()
            .supported_serialization_formats
            .is_some()
        {
            return operation;
        }
        // Queries advertise an accept-list; point ops force binary. Mirrors
        // .NET — see the two constants. `SqlQuery` is included because
        // `OperationType::supports_binary_response` admits it, so gating on
        // `Query` alone would hand a query the point-op *demand*.
        let formats = if matches!(
            operation.operation_type(),
            crate::models::OperationType::Query | crate::models::OperationType::SqlQuery
        ) {
            BINARY_NEGOTIATION_FORMATS_QUERY
        } else {
            BINARY_NEGOTIATION_FORMATS_POINT
        };
        operation.with_supported_serialization_formats(formats)
    }

    /// Transcodes an operation's **text** request body to Cosmos binary JSON.
    ///
    /// Only the request body is touched — response negotiation (the
    /// `x-ms-cosmos-supported-serialization-formats` header) is owned solely by
    /// [`apply_response_negotiation`], which every operation reaches through
    /// `plan_operation`. A body that is already binary (the SDK's typed fast
    /// path) or empty is left in place — no clone.
    ///
    /// This is schema-agnostic — it operates on the raw body bytes — so a
    /// caller that deals only in text JSON gets a binary wire without encoding
    /// anything itself.
    ///
    /// [`apply_response_negotiation`]: CosmosDriver::apply_response_negotiation
    fn apply_request_binary_encoding(
        operation: CosmosOperation,
    ) -> crate::error::Result<CosmosOperation> {
        // Transcode a non-empty *text* body to binary. A body that is already
        // binary (the SDK's typed fast path) or empty is left in place — no
        // clone — so only genuinely text bodies pay the conversion.
        let transcoded = match operation.body() {
            Some(body) if !body.is_empty() && !crate::binary_json::is_binary(body) => {
                Some(crate::binary_json::transcode_to_binary(body).map_err(|e| {
                    crate::error::CosmosError::builder()
                        .with_status(crate::error::status_codes::SERIALIZATION_REQUEST_BODY_INVALID)
                        .with_message(format!(
                            "failed to transcode text request body to Cosmos binary JSON: {e}"
                        ))
                        .with_source(e)
                        .build()
                })?)
            }
            _ => None,
        };
        Ok(match transcoded {
            Some(bytes) => operation.with_body(bytes),
            None => operation,
        })
    }

    /// Executes a singleton operation (operations which return only a single result).
    ///
    /// This is a convenience method around [`execute_operation`](CosmosDriver::execute_operation) that asserts at debug-time that the operation
    /// does not return an empty page.
    pub async fn execute_singleton_operation(
        &self,
        operation: CosmosOperation,
        options: OperationOptions,
    ) -> crate::error::Result<crate::models::CosmosResponse> {
        self.execute_singleton_operation_inner(operation, options)
            .await
            .map_err(crate::error::CosmosError::into_public_error)
    }

    pub(crate) async fn execute_singleton_operation_inner(
        &self,
        operation: CosmosOperation,
        options: OperationOptions,
    ) -> crate::error::Result<crate::models::CosmosResponse> {
        debug_assert!(
            !operation.operation_type().is_feed(),
            "execute_singleton_operation should only be used for operations that return a single result, but '{} {}' is a feed operation",
            operation.operation_type(),
            operation.resource_type()
        );
        match self.execute_operation_inner(operation, options).await {
            Ok(Some(r)) => Ok(r),
            Ok(None) => {
                if cfg!(debug_assertions) {
                    panic!("singleton operation returned an empty page")
                }
                Err(crate::error::CosmosError::builder()
                    .with_status(
                        crate::error::status_codes::CLIENT_SINGLETON_OPERATION_RETURNED_EMPTY_PAGE,
                    )
                    .with_message("internal error: singleton operation returned an empty page")
                    .build())
            }
            Err(e) => Err(e),
        }
    }

    /// Executes an unstable distributed transaction through the Gateway coordinator.
    #[cfg(feature = "unstable_dtx")]
    pub async fn execute_distributed_transaction(
        &self,
        request: crate::models::DistributedTransactionRequest,
        options: OperationOptions,
    ) -> crate::error::Result<crate::models::DistributedTransactionResponse> {
        self.execute_distributed_transaction_inner(request, options)
            .await
            .map_err(crate::error::CosmosError::into_public_error)
    }

    #[cfg(feature = "unstable_dtx")]
    async fn execute_distributed_transaction_inner(
        &self,
        mut request: crate::models::DistributedTransactionRequest,
        mut options: OperationOptions,
    ) -> crate::error::Result<crate::models::DistributedTransactionResponse> {
        if request.operations.is_empty() {
            return Err(crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(
                    azure_core::http::StatusCode::BadRequest,
                ))
                .with_message("cannot execute a distributed transaction with zero operations")
                .build());
        }
        request.validate_resource_names(self.options.resource_name_validation_enabled())?;

        let operation_count = request.operations.len();
        let is_session_consistency = {
            let effective_options = self.operation_options_view(&options);
            let session_capturing_disabled = effective_options
                .session_capturing_disabled()
                .copied()
                .unwrap_or(false);
            let read_consistency_strategy = effective_options
                .read_consistency_strategy()
                .copied()
                .unwrap_or(crate::options::ReadConsistencyStrategy::Default);
            let account_endpoint = AccountEndpoint::from(self.options.account());
            let account_properties = self
                .runtime
                .account_metadata_cache()
                .get_or_fetch(account_endpoint, || {
                    self.fetch_account_properties(self.options.account())
                })
                .await?;
            !session_capturing_disabled
                && read_consistency_strategy.is_session_effective(
                    account_properties
                        .user_consistency_policy
                        .default_consistency_level,
                )
        };
        // Under Session consistency, stamp each operation that lacks an explicit
        // token with the resolved session token *before* serialization so the
        // coordinator honors read-your-own-writes (mirrors .NET
        // ResolvePartitionLocalToken).
        if is_session_consistency {
            self.resolve_distributed_transaction_session_tokens(&mut request.operations)
                .await;
        }
        let body = request.serialize_body()?;
        let base_operation = CosmosOperation::distributed_transaction(
            self.options.account().clone(),
            request.transaction_type,
        )
        .with_body(body);
        // Only writes carry an idempotency-token dispatch history; reads never
        // send the retry headers.
        let is_write = request.transaction_type == crate::models::DistributedTransactionType::Write;
        let operation_for_token = || {
            if is_write {
                base_operation.clone().with_dtx_dispatch_tracker(Arc::new(
                    crate::models::DistributedTransactionDispatchTracker::default(),
                ))
            } else {
                base_operation.clone()
            }
        };
        let mut operation = operation_for_token();

        let token_header_name = azure_core::http::headers::HeaderName::from_static(
            crate::models::request_header_names::DTX_IDEMPOTENCY_TOKEN,
        );
        let custom_headers = options.custom_headers.get_or_insert_with(Default::default);
        custom_headers.insert(
            token_header_name.clone(),
            azure_core::http::headers::HeaderValue::from(request.idempotency_token.to_string()),
        );
        custom_headers.insert(
            azure_core::http::headers::HeaderName::from_static(
                crate::models::request_header_names::DTX_OPERATION_TYPE,
            ),
            azure_core::http::headers::HeaderValue::from(match request.transaction_type {
                crate::models::DistributedTransactionType::Write => "CommitDistributedTransaction",
                crate::models::DistributedTransactionType::Read => "Read",
            }),
        );
        custom_headers.insert(
            azure_core::http::headers::HeaderName::from_static(
                crate::models::request_header_names::DTX_RESOURCE_TYPE,
            ),
            azure_core::http::headers::HeaderValue::from_static(
                crate::models::cosmos_headers::DTX_RESOURCE_TYPE_HEADER_VALUE,
            ),
        );

        // Bound the outer retry loop by the caller's end-to-end latency budget.
        // Each iteration re-enters the pipeline with a *fresh* per-attempt
        // deadline (computed as `now + timeout` inside the pipeline), so without
        // an absolute ceiling here the caller's total timeout would not
        // constrain the retry loop — only the retry-count and cumulative-delay
        // caps would. Captured once, before the first attempt, from the same
        // `end_to_end_latency_policy` the pipeline uses.
        let outer_deadline = self
            .operation_options_view(&options)
            .end_to_end_latency_policy()
            .map(|policy| Instant::now() + policy.timeout());

        let max_retries = self
            .options
            .max_retry_attempts_on_aborted_transactions()
            .unwrap_or(DTX_OUTER_MAX_RETRIES);
        let max_cumulative_delay = self
            .options
            .max_retry_wait_time_on_aborted_transactions()
            .unwrap_or(DTX_OUTER_MAX_CUMULATIVE_DELAY);

        let mut retry_count = 0_u32;
        let mut cumulative_delay = Duration::ZERO;

        loop {
            let response = self
                .execute_singleton_operation_inner(operation.clone(), options.clone())
                .await?;
            let status = response.status();
            let headers = response.headers().clone();
            let diagnostics = response.diagnostics();
            let retry_after_ms = headers.retry_after_ms;
            let body = response.into_body().single()?;

            let response = crate::models::DistributedTransactionResponse::from_body(
                status.status_code(),
                status.sub_status(),
                body.as_ref(),
                operation_count,
                request.idempotency_token,
            )
            .with_response_headers(&headers)
            .with_diagnostics(Arc::clone(&diagnostics));

            // Capture progress and reject malformed tokens before a retry can
            // discard this response. Cache-disabled mode skips automatic capture.
            if is_session_consistency {
                self.session_manager
                    .merge_distributed_transaction_session_tokens(
                        &response,
                        &request.operations,
                        is_session_consistency,
                    )
                    .map_err(|error| {
                        let diagnostics = Arc::new(diagnostics.clone_with_status(error.status()));
                        crate::error::CosmosErrorBuilder::from_error(error)
                            .with_diagnostics(diagnostics)
                            .build()
                    })?;
            }

            let retry_delay = distributed_transaction_outer_retry_delay_with_limits(
                &response,
                retry_after_ms,
                retry_count,
                cumulative_delay,
                outer_deadline,
                max_retries,
                max_cumulative_delay,
            );
            let Some(retry_delay) = retry_delay else {
                return Ok(response);
            };

            retry_count += 1;
            cumulative_delay = cumulative_delay.saturating_add(retry_delay);

            // A 452 means the coordinator durably aborted this token, so the
            // replay needs a fresh token (and fresh dispatch history). Every
            // other retriable response replays the same token.
            if u16::from(response.status_code) == DTX_ABORTED_STATUS_CODE {
                request.idempotency_token = uuid::Uuid::new_v4();
                if let Some(headers) = options.custom_headers.as_mut() {
                    headers.insert(
                        token_header_name.clone(),
                        azure_core::http::headers::HeaderValue::from(
                            request.idempotency_token.to_string(),
                        ),
                    );
                }
                operation = operation_for_token();
            }
            azure_core::sleep(
                azure_core::time::Duration::try_from(retry_delay)
                    .unwrap_or(azure_core::time::Duration::ZERO),
            )
            .await;
        }
    }

    #[cfg(feature = "unstable_dtx")]
    async fn resolve_distributed_transaction_session_tokens(
        &self,
        operations: &mut [crate::models::DistributedTransactionOperation],
    ) {
        for operation in operations.iter_mut() {
            if operation.session_token.is_some() {
                continue;
            }

            let ranges = self
                .resolve_partition_key_ranges_for_key(
                    &operation.target.container,
                    &operation.target.partition_key,
                    false,
                )
                .await
                .ok()
                .flatten();
            let range = ranges.as_deref().and_then(|ranges| match ranges {
                [single] => Some(single),
                _ => None,
            });

            if let Some(token) = self
                .session_manager
                .resolve_distributed_transaction_session_token(operation, range)
            {
                operation.session_token = Some(token);
            }
        }
    }

    /// Executes a single page of a pre-planned operation using the given plan and options.
    ///
    /// This function mutates the plan in place to account for any changes that occur during execution
    /// (e.g. topology repairs, advancing page state, etc.).
    /// After this returns, the plan may be executed again to fetch the next page of results, if any.
    /// Once this returns `None`, there are no more pages to fetch, and the operation is complete.
    ///
    /// # Binary encoding
    ///
    /// This is the single choke point for
    /// [`BinaryEncodingOptions::request_text_response`](crate::options::BinaryEncodingOptions):
    /// every operation the driver runs — point ops, queries, and change feed
    /// alike — funnels through here, so the "binary wire, text payload" contract
    /// holds uniformly rather than per operation type. Transcoding a body that
    /// is already text is a refcount clone, so plans that never negotiated
    /// binary (change feed, or binary disabled) pay nothing.
    ///
    /// The decision comes from the **plan**, not from `options`. Binary
    /// encoding is fixed when the plan is built, so changing
    /// `request_text_response` in the `options` passed to a later page has no
    /// effect: the request header is already sent and the pipeline nodes are
    /// already built to emit one encoding. To switch, build a new plan.
    ///
    /// # Errors
    ///
    /// Once a page has advanced the plan without reaching the caller — a
    /// response body that failed standalone materialization or text conversion —
    /// the plan is spent, and every later call fails with
    /// [`SERIALIZATION_RESPONSE_BODY_INVALID`](crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID).
    /// Returning the following page instead would hand back the page *after*
    /// the one that was lost, with nothing to signal the gap.
    pub async fn execute_plan(
        &self,
        plan: &mut OperationPlan,
        container: Option<ContainerReference>,
        options: OperationOptions,
    ) -> crate::error::Result<Option<crate::models::CosmosResponse>> {
        self.execute_plan_inner(plan, container, options)
            .await
            .map_err(crate::error::CosmosError::into_public_error)
    }

    async fn execute_plan_inner(
        &self,
        plan: &mut OperationPlan,
        container: Option<ContainerReference>,
        options: OperationOptions,
    ) -> crate::error::Result<Option<crate::models::CosmosResponse>> {
        Box::pin(async move {
            if !self.initialized.load(Ordering::Acquire) {
                let endpoint = AccountEndpoint::from(self.options.account());
                return Err(crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::CLIENT_DRIVER_NOT_INITIALIZED)
                    .with_message(format!(
                        "CosmosDriver for {endpoint} has not been initialized; call initialize() or \
                         use CosmosDriverRuntime::create_driver() which initializes automatically"
                    ))
                    .build());
            }
            // A page that advanced the plan but never reached the caller makes
            // the plan unusable, not merely unable to mint a token: the next
            // page would be the one *after* the page that was lost. Refuse it
            // here so the caller cannot silently step over the gap.
            if plan.continuation_poisoned() {
                return Err(OperationPlan::poisoned_error());
            }
            tracing::debug!("plan execution started");

            let absolute_deadline = plan
                .take_initial_execution_deadline()
                .or_else(|| plan.operation.absolute_deadline())
                .or_else(|| {
                    self.operation_options_view(&options)
                        .end_to_end_latency_policy()
                        .map(|policy| Instant::now() + policy.timeout())
                });
            let recovery_allowed = !plan.is_resumed
                && !plan.has_progressed
                && !plan.container_recreation_recovery_attempted;
            let (result, successful_requests, recovery_outcome) = self
                .execute_plan_once(plan, container, &options, absolute_deadline)
                .await;
            if recovery_outcome != ContainerRecreationRecoveryOutcome::NotAttempted {
                plan.container_recreation_recovery_attempted = true;
            }
            if successful_requests > 0 || matches!(&result, Ok(Some(_))) {
                plan.has_progressed = true;
            }

            let Err(error) = result else {
                return Self::finalize_plan_response(plan, result);
            };
            if !recovery_allowed
                || successful_requests > 0
                || !is_container_recreation_status(&error.status())
            {
                return Err(error);
            }
            plan.container_recreation_recovery_attempted = true;

            let prior_diagnostics = error.diagnostics();
            let recovery_error = |err| with_recovery_diagnostics(err, prior_diagnostics.as_ref());
            let mut operation = plan.operation.as_ref().clone().with_absolute_deadline(absolute_deadline);
            let recovered = match recovery_outcome {
                ContainerRecreationRecoveryOutcome::NotAttempted if container_recreation_recovery_eligible(&operation, &options) => {
                    let wait_started = Instant::now();
                    let Some(result) = self.try_recover_recreated_container(&mut operation, &options).await
                    else {
                        return Err(container_refresh_timeout_error(
                            prior_diagnostics.as_deref(),
                            wait_started.elapsed(),
                        ));
                    };
                    result.map_err(recovery_error)?
                }
                ContainerRecreationRecoveryOutcome::PlanRebuildRequired => {
                    self.canonicalize_operation_container(&mut operation).await.map_err(recovery_error)?
                }
                ContainerRecreationRecoveryOutcome::NotAttempted | ContainerRecreationRecoveryOutcome::Attempted => false,
            };
            if !recovered {
                return Err(error);
            }

            let replacement_container = operation.container().cloned();
            let plan_options = plan.plan_options.clone();
            let persistent_deadline = plan.operation.absolute_deadline();
            *plan = self
                .plan_operation_resolved(operation, &options, None, &plan_options, None)
                .await.map_err(recovery_error)?;
            plan.reset_replan_deadlines(persistent_deadline);
            plan.container_recreation_recovery_attempted = true;
            let (retry_result, retry_successes, _) = self
                .execute_plan_once(plan, replacement_container, &options, absolute_deadline)
                .await;
            let retry_result = retry_result.map_err(recovery_error).map(|response| {
                response.map(|response| match prior_diagnostics {
                    Some(prior) => response.with_aggregated_prior_diagnostics(&[prior]),
                    None => response,
                })
            });
            if retry_successes > 0 || matches!(&retry_result, Ok(Some(_))) {
                plan.has_progressed = true;
            }
            Self::finalize_plan_response(plan, retry_result)
        })
        .await
    }

    fn finalize_plan_response(
        plan: &mut OperationPlan,
        response: crate::error::Result<Option<PipelineResponse>>,
    ) -> crate::error::Result<Option<CosmosResponse>> {
        let Some(response) = response? else {
            return Ok(None);
        };
        match response.into_response(
            plan.transcodes_response_to_text(),
            plan.operation.emits_binary_payload(),
            plan.resolved_utf8_decoding_mode(),
        ) {
            Ok(response) => Ok(Some(response)),
            Err(error) => {
                // The root already committed progress; never skip a page that
                // failed final standalone materialization or text conversion.
                plan.poison_continuation();
                Err(error)
            }
        }
    }

    async fn uses_cache_only_topology(
        &self,
        operation: &CosmosOperation,
        _options: &OperationOptions,
    ) -> bool {
        if self
            .options
            .partition_failover_options()
            .partition_topology_cache_mode()
            != PartitionTopologyCacheMode::Lazy
            || !operation.is_trivial()
        {
            return false;
        }

        let location = self.location_state_store.snapshot();
        let partitioned = operation
            .resource_type()
            .is_partitioned(operation.operation_type());
        if is_eligible_for_ppcb(
            &location.partitions,
            &location.account,
            operation.is_read_only(),
            partitioned,
        ) || is_eligible_for_ppaf(
            &location.partitions,
            &location.account,
            operation.is_read_only(),
            partitioned,
        ) {
            return false;
        }

        // Session-only topology loading belongs to the pipeline's shared refresh budget.
        true
    }

    async fn execute_plan_once(
        &self,
        plan: &mut OperationPlan,
        container: Option<ContainerReference>,
        options: &OperationOptions,
        absolute_deadline: Option<Instant>,
    ) -> (
        crate::error::Result<Option<PipelineResponse>>,
        usize,
        ContainerRecreationRecoveryOutcome,
    ) {
        let container = plan.operation.container().cloned().or(container);
        let recovery_tracker = Arc::new(ContainerRecreationRecoveryTracker::default());
        let mut executor = DriverRequestExecutor {
            driver: self,
            options,
            absolute_deadline,
            successful_requests: 0,
            container_recreation_recovery_disabled: plan.container_recreation_recovery_attempted,
            container_recreation_recovery_tracker: Arc::clone(&recovery_tracker),
        };
        let cache_only = self
            .uses_cache_only_topology(&plan.operation, options)
            .await;
        let mut topology = container.map(|container| {
            CachedTopologyProvider::new(
                &self.pk_range_cache,
                container,
                self.pk_range_page_fetcher(options.clone(), absolute_deadline),
            )
            .with_absolute_deadline(absolute_deadline)
            .with_cache_only(cache_only)
        });
        let mut context = PipelineContext::new(
            &mut executor,
            topology
                .as_mut()
                .map(|topology| topology as &mut dyn TopologyProvider),
        );
        let result = plan.pipeline.next_page(&mut context).await;
        (
            result,
            executor.successful_requests,
            recovery_tracker.outcome(),
        )
    }

    async fn execute_operation_direct(
        &self,
        operation: &CosmosOperation,
        overrides: OperationOverrides,
        options: &OperationOptions,
    ) -> crate::error::Result<CosmosResponse> {
        Box::pin(self.execute_operation_direct_inner(operation, overrides, options, true)).await
    }

    /// Executes an operation already canonicalized while its dataflow plan was
    /// built.
    ///
    /// Logical-plan topology resolution can refresh the shared container cache.
    /// Re-canonicalizing after that lookup would retarget only the operation,
    /// leaving the immutable plan built for the prior generation. Preserve the
    /// plan's coherent snapshot and let the normal recreation response rebuild
    /// or retry it instead.
    async fn execute_planned_operation_direct(
        &self,
        operation: &CosmosOperation,
        overrides: OperationOverrides,
        options: &OperationOptions,
    ) -> crate::error::Result<CosmosResponse> {
        Box::pin(self.execute_operation_direct_inner(operation, overrides, options, false)).await
    }

    async fn execute_operation_direct_inner(
        &self,
        operation: &CosmosOperation,
        mut overrides: OperationOverrides,
        options: &OperationOptions,
        canonicalize_container: bool,
    ) -> crate::error::Result<CosmosResponse> {
        let mut operation = operation.clone();
        let retargeted = if canonicalize_container {
            self.canonicalize_operation_container(&mut operation)
                .await?
        } else {
            false
        };
        if retargeted {
            let explicit_session_token = operation.request_headers().session_token.is_some()
                || options.custom_headers.as_ref().is_some_and(|headers| {
                    headers.contains_key(&azure_core::http::headers::HeaderName::from_static(
                        crate::models::request_header_names::SESSION_TOKEN,
                    ))
                });
            if explicit_session_token || overrides.continuation.is_some() {
                return Err(crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::CLIENT_BAD_REQUEST)
                    .with_message(
                        "the named container was recreated; explicit session and continuation \
                         tokens cannot be carried to the replacement container",
                    )
                    .build());
            }
            if overrides.requires_plan_rebuild_after_container_recreation()
                || overrides.region_pin.is_some()
            {
                return Err(crate::error::CosmosError::builder()
                    .with_status(
                        crate::error::CosmosStatus::new(azure_core::http::StatusCode::BadRequest)
                            .with_sub_status(
                                crate::error::status_codes::substatus::COLLECTION_RID_MISMATCH
                                    .value(),
                            ),
                    )
                    .with_message(
                        "the named container was recreated; the operation plan must be rebuilt",
                    )
                    .build());
            }
            // This metadata belongs to the prior container generation. It does
            // not affect wire routing, so clear it and continue by logical key.
            overrides.clear_resolved_partition_key_range();
        }
        overrides.session_token_routing_map = match operation.container() {
            Some(container) => match self.pk_range_cache.cached_routing_map(container).await {
                Ok(map) => map,
                Err(error) => {
                    tracing::debug!(error = %error, "session scoping has no usable topology snapshot");
                    None
                }
            },
            None => None,
        };
        tracing::debug!(
            operation_type = ?operation.operation_type(),
            resource_type = ?operation.resource_type(),
            resource_reference = ?operation.resource_reference(),
            overrides = ?overrides,
            body_length = operation.body().map(|b| b.len()),
            "executing operation");

        // Build the single OperationOptionsView for layered resolution.
        let effective_options = self.operation_options_view(options);
        if operation.absolute_deadline().is_none() && !overrides.independent_metadata_fill {
            let deadline = effective_options
                .end_to_end_latency_policy()
                .map(|policy| std::time::Instant::now() + policy.timeout());
            operation = operation.with_absolute_deadline(deadline);
        }

        // Resolve effective throughput control headers.
        let effective_throughput_control = if operation.container().is_some() {
            Some(Self::effective_throughput_control(&effective_options))
        } else {
            // Throughput control doesn't apply to operations that don't target a container.
            // But it's not an error to specify the settings, they may have been inherited from
            // a parent context. We just disregard them.
            None
        };

        // Initialize the operation activity ID.
        let activity_id = operation
            .request_headers()
            .activity_id
            .clone()
            .unwrap_or_else(ActivityId::new_uuid);

        // Get authentication, guaranteed to be present by AccountReference.
        let account = operation.resource_reference().account().clone();
        let auth = account.auth().clone();

        // Resolve account metadata and select the write-region endpoint.
        // Uses `get_or_fetch` (cheap, no staleness check) because the
        // background account-metadata refresh loop spawned in
        // `CosmosDriver::new` keeps this cache fresh on a periodic timer.
        // The lazy `refresh_if_stale` variant is intentionally NOT used here
        // — the timer owns freshness so the per-operation hot path stays
        // free of network round-trips.
        let account_endpoint = AccountEndpoint::from(&account);
        let account_properties = self
            .runtime
            .account_metadata_cache()
            .get_or_fetch(account_endpoint.clone(), || {
                self.fetch_account_properties(&account)
            })
            .await?;

        // Publish only while this operation's observed cache value is still
        // current. Holding the cache read lock across the synchronous sync
        // prevents a refresh replacement from landing between validation and
        // publication, so stale properties cannot overwrite newer account
        // kill switches or routing state.
        let account_state_synced = self
            .runtime
            .account_metadata_cache()
            .apply_if_current(&account_endpoint, &account_properties, || {
                self.location_state_store.sync_account_properties(
                    Arc::clone(&account_properties),
                    self.location_state_store.default_endpoint(),
                );
            })
            .await;
        if !account_state_synced {
            tracing::debug!(
                endpoint = %account_endpoint,
                "skipped stale cached account properties during operation routing sync"
            );
        }

        let write_region = account_properties.write_account_region();
        let endpoint = Self::endpoint_for_write_region(&account, write_region);

        // Select the adaptive transport context for the chosen pipeline.
        let transport = self.transport();
        let operation_type = operation.operation_type();
        let resource_type = operation.resource_type();
        let is_dataplane = uses_dataplane_pipeline(resource_type, operation_type);
        // Initialize diagnostics using the bootstrap fetch's shared envelope shape.
        let fault_injection_enabled = {
            #[cfg(feature = "fault_injection")]
            {
                self.fault_injection_enabled
            }
            #[cfg(not(feature = "fault_injection"))]
            {
                false
            }
        };
        let (mut diagnostics_builder, transport_security) = Self::new_diagnostics_envelope(
            &self.runtime,
            activity_id.clone(),
            &endpoint,
            fault_injection_enabled,
        );

        // Populate the canonical `db.operation.name` (e.g. `read_item`,
        // `query_items`) so the finalized diagnostics carry it in production —
        // feeding the emission layer's span/log attribute and the point-vs.-
        // non-point tail-sampling classification. `None` for operations without
        // a canonical name leaves it unset, matching prior behavior.
        if let Some(operation_name) = operation.db_operation_name() {
            diagnostics_builder.set_operation_name(operation_name);
        }

        let pipeline_type = if is_dataplane {
            PipelineKind::DataPlane
        } else {
            PipelineKind::Metadata
        };

        let user_agent =
            azure_core::http::headers::HeaderValue::from(self.user_agent.as_str().to_owned());

        // Execute via the operation pipeline.
        let result = Box::pin(
            super::pipeline::operation_pipeline::execute_operation_pipeline(
                self,
                &mut operation,
                overrides.clone(),
                &effective_options,
                options,
                options.custom_headers.as_ref(),
                self.location_state_store.as_ref(),
                &transport,
                &endpoint,
                &auth,
                &user_agent,
                &self.client_id,
                &activity_id,
                pipeline_type,
                transport_security,
                diagnostics_builder,
                &self.session_manager,
                account_properties
                    .user_consistency_policy
                    .default_consistency_level,
                effective_throughput_control,
                &self.hedge_budget,
            ),
        )
        .await;

        let Err(error) = result else {
            return result;
        };
        let hedged = error
            .diagnostics()
            .is_some_and(|diagnostics| diagnostics.hedge_diagnostics().is_some());
        let recreation_signal = is_container_recreation_status(&error.status());
        // A routed leaf cannot replay in place. Leave its tracker unchanged: the plan
        // coordinator must refresh by name unless a replacement was already verified.
        if !hedged
            || !recreation_signal
            || !hedged_container_recreation_recovery_eligible(&operation, &overrides, options)
        {
            return Err(error);
        }
        if let Some(tracker) = &overrides.container_recreation_recovery_tracker {
            tracker.mark_attempted();
        }
        let prior_diagnostics = error.diagnostics();
        let wait_started = Instant::now();
        let Some(recovered) = self
            .try_recover_recreated_container(&mut operation, options)
            .await
        else {
            return Err(container_refresh_timeout_error(
                prior_diagnostics.as_deref(),
                wait_started.elapsed(),
            ));
        };
        if !recovered? {
            return Err(error);
        }
        // Hedged recovery retries in place after retargeting the operation.
        // Drop the old generation's internal identity; logical-key routing is
        // still authoritative and response capture can learn the replacement.
        overrides.clear_resolved_partition_key_range();

        let retry_throughput_control = operation
            .container()
            .map(|_| Self::effective_throughput_control(&effective_options));
        overrides.container_recreation_recovery_disabled = true;
        let (mut retry_diagnostics, retry_transport_security) = Self::new_diagnostics_envelope(
            &self.runtime,
            activity_id.clone(),
            &endpoint,
            fault_injection_enabled,
        );
        if let Some(operation_name) = operation.db_operation_name() {
            retry_diagnostics.set_operation_name(operation_name);
        }

        let retry_result = Box::pin(
            super::pipeline::operation_pipeline::execute_operation_pipeline(
                self,
                &mut operation,
                overrides,
                &effective_options,
                options,
                options.custom_headers.as_ref(),
                self.location_state_store.as_ref(),
                &transport,
                &endpoint,
                &auth,
                &user_agent,
                &self.client_id,
                &activity_id,
                pipeline_type,
                retry_transport_security,
                retry_diagnostics,
                &self.session_manager,
                account_properties
                    .user_consistency_policy
                    .default_consistency_level,
                retry_throughput_control,
                &self.hedge_budget,
            ),
        )
        .await;

        match retry_result {
            Ok(response) => Ok(match prior_diagnostics {
                Some(prior) => response.with_aggregated_prior_diagnostics(&[prior]),
                None => response,
            }),
            Err(retry_error) => {
                let combined = match (prior_diagnostics, retry_error.diagnostics()) {
                    (Some(prior), Some(current)) => {
                        DiagnosticsContext::aggregate_sub_operations(&[prior, current])
                            .map(Arc::new)
                    }
                    (Some(prior), None) => Some(prior),
                    (None, Some(current)) => Some(current),
                    (None, None) => None,
                };
                let mut builder = crate::error::CosmosErrorBuilder::from_error(retry_error);
                if let Some(diagnostics) = combined {
                    builder = builder.with_diagnostics(diagnostics);
                }
                Err(builder.build())
            }
        }
    }

    /// `None` means this caller's deadline expired, not that the shared refresh failed.
    pub(crate) fn try_recover_recreated_container<'a>(
        &'a self,
        operation: &'a mut CosmosOperation,
        options: &'a OperationOptions,
    ) -> BoxFuture<'a, Option<crate::error::Result<bool>>> {
        let absolute_deadline = operation.absolute_deadline();
        let recovery = async move {
            let Some(previous) = operation.container().cloned() else {
                return Ok(false);
            };
            let Some(resolved) = self
                .refresh_container_if_recreated_with_deadline(
                    &previous,
                    options.clone(),
                    absolute_deadline,
                )
                .await?
            else {
                return Ok(false);
            };

            operation.retarget_container(resolved)?;
            Ok(true)
        };
        // A shared fetch may have started under another caller's longer deadline.
        Box::pin(await_planning_or_deadline(recovery, absolute_deadline))
    }

    async fn adopt_recreated_container(
        &self,
        previous: &ContainerReference,
        replacement: &ContainerReference,
    ) {
        if previous.rid() == replacement.rid() {
            return;
        }

        self.session_manager.remap_container(previous, replacement);
        self.pk_range_cache.invalidate(previous).await;
        self.pk_range_region_pins
            .lock()
            .expect("partition-key-range region-pin mutex poisoned")
            .remove(previous);
    }

    /// Refreshes a name-addressed container and returns replacement metadata when
    /// its RID changed.
    ///
    /// This is an SDK-internal cross-crate seam used by throughput offer lookup.
    #[doc(hidden)]
    pub async fn refresh_container_if_recreated(
        &self,
        previous: &ContainerReference,
        options: OperationOptions,
    ) -> crate::error::Result<Option<ContainerReference>> {
        let deadline = self
            .operation_options_view(&options)
            .end_to_end_latency_policy()
            .map(|policy| Instant::now() + policy.timeout());
        let refresh =
            self.refresh_container_if_recreated_with_deadline(previous, options, deadline);
        await_planning_or_deadline(refresh, deadline)
            .await
            .unwrap_or_else(|| Err(container_refresh_timeout_error(None, Duration::ZERO)))
            .map_err(crate::error::CosmosError::into_public_error)
    }

    async fn refresh_container_if_recreated_with_deadline(
        &self,
        previous: &ContainerReference,
        options: OperationOptions,
        absolute_deadline: Option<Instant>,
    ) -> crate::error::Result<Option<ContainerReference>> {
        let Some(database_name) = previous.database_name().map(str::to_owned) else {
            return Ok(None);
        };

        let endpoint = self.account().endpoint().as_str().to_owned();
        let container_name = previous.name().to_owned();
        let observed_rid = previous.rid().to_owned();
        let database_name_for_fetch = database_name.clone();
        let container_name_for_fetch = container_name.clone();
        let previous_for_refresh = previous.clone();
        let resolved = self
            .runtime
            .container_cache()
            .refresh_by_name_if_same(
                &endpoint,
                &database_name,
                &container_name,
                &observed_rid,
                || async move {
                    let replacement = Box::pin(self.fetch_container_by_name(
                        &database_name_for_fetch,
                        &container_name_for_fetch,
                        options,
                        absolute_deadline,
                    ))
                    .await?;
                    if replacement.rid() != previous_for_refresh.rid() {
                        self.adopt_recreated_container(&previous_for_refresh, &replacement)
                            .await;
                    }
                    Ok(replacement)
                },
            )
            .await?;

        if resolved.rid() == observed_rid {
            Ok(None)
        } else {
            self.adopt_recreated_container(previous, resolved.as_ref())
                .await;
            Ok(Some(resolved.as_ref().clone()))
        }
    }

    pub(crate) async fn canonicalize_operation_container(
        &self,
        operation: &mut CosmosOperation,
    ) -> crate::error::Result<bool> {
        let Some(current) = operation.container().cloned() else {
            return Ok(false);
        };
        let Some(database_name) = current.database_name() else {
            return Ok(false);
        };
        let endpoint = current.account().endpoint().as_str();
        let Some(cached) = self
            .runtime
            .container_cache()
            .get_by_name(endpoint, database_name, current.name())
            .await
        else {
            return Ok(false);
        };
        if cached.rid() == current.rid() {
            return Ok(false);
        }

        self.adopt_recreated_container(&current, cached.as_ref())
            .await;
        operation.retarget_container(cached.as_ref().clone())?;
        Ok(true)
    }

    /// Resolves a container by database and container name.
    ///
    /// Reads the database and container from the service to obtain their
    /// resource IDs (RIDs) and container properties. By default, it also loads
    /// the complete partition topology before returning. Set
    /// [`PartitionTopologyCacheMode::Lazy`] only as a compatibility escape
    /// hatch when container-resolution I/O cannot yet be tolerated.
    ///
    /// # Parameters
    ///
    /// - `db_name`:  Name of the database.
    /// - `container_name`: Name of the container.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use azure_data_cosmos_driver::driver::CosmosDriverRuntime;
    /// use azure_data_cosmos_driver::models::{
    ///     AccountReference, CosmosOperation, ItemReference, PartitionKey,
    /// };
    /// use azure_data_cosmos_driver::options::OperationOptions;
    /// use url::Url;
    ///
    /// # async fn example() -> azure_data_cosmos_driver::error::Result<()> {
    /// let runtime = CosmosDriverRuntime::builder().build().await?;
    /// let account = AccountReference::with_account_key(
    ///     Url::parse("https://myaccount.documents.azure.com:443/").unwrap(),
    ///     "my-key",
    /// );
    /// let driver = runtime
    ///     .create_driver(azure_data_cosmos_driver::options::DriverOptions::builder(account).build())
    ///     .await?;
    ///
    /// // Resolve the container and eagerly load its partition topology.
    /// let container = driver.resolve_container("mydb", "mycontainer", OperationOptions::default()).await?;
    ///
    /// // Use the resolved container for item operations
    /// let item = ItemReference::from_name(&container, PartitionKey::from("pk1"), "doc1");
    /// let result = driver
    ///     .execute_singleton_operation(CosmosOperation::read_item(item), OperationOptions::default())
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn resolve_container(
        &self,
        db_name: &str,
        container_name: &str,
        operation_options: OperationOptions,
    ) -> crate::error::Result<ContainerReference> {
        self.resolve_container_by_name(db_name, container_name, operation_options)
            .await
    }

    /// Resolves a container by database name and container name.
    ///
    /// Attempts to resolve from `ContainerCache` first. On cache miss, fetches
    /// metadata from the service and populates the cache. In eager topology
    /// mode, resolution also primes this driver's partition topology cache and
    /// fails if no valid routing map can be loaded.
    pub async fn resolve_container_by_name(
        &self,
        db_name: &str,
        container_name: &str,
        operation_options: OperationOptions,
    ) -> crate::error::Result<ContainerReference> {
        self.resolve_container_by_name_inner(db_name, container_name, operation_options)
            .await
            .map_err(crate::error::CosmosError::into_public_error)
    }

    async fn resolve_container_by_name_inner(
        &self,
        db_name: &str,
        container_name: &str,
        operation_options: OperationOptions,
    ) -> crate::error::Result<ContainerReference> {
        let endpoint = self.account().endpoint().as_str().to_owned();
        let db_name_owned = db_name.to_owned();
        let container_name_owned = container_name.to_owned();
        let topology_options = operation_options.clone();

        let resolved = self
            .runtime
            .container_cache()
            .get_or_fetch_by_name(&endpoint, db_name, container_name, || async move {
                self.fetch_container_by_name(
                    &db_name_owned,
                    &container_name_owned,
                    operation_options,
                    None,
                )
                    .await
                    .map_err(|err| {
                        crate::error::CosmosErrorBuilder::from_error(err)
                            .with_context(format!(
                                "resolve container by name (db='{db_name_owned}', container='{container_name_owned}')"
                            ))
                            .build()
                    })
            })
            .await?;

        let resolved = resolved.as_ref().clone();
        self.prime_partition_topology(&resolved, topology_options)
            .await?;
        Ok(resolved)
    }

    /// Resolves a container by its RID.
    ///
    /// Attempts to resolve from `ContainerCache` (by-RID index) first. On a cache
    /// miss, fetches metadata from the service addressing the container by RID and
    /// populates the cache. In eager topology mode, resolution also primes this
    /// driver's partition topology cache and fails if no valid routing map can be
    /// loaded. The returned [`ContainerReference`] is RID-addressed (it carries no
    /// database name).
    pub async fn resolve_container_by_rid(
        &self,
        container_rid: &str,
        operation_options: OperationOptions,
    ) -> crate::error::Result<ContainerReference> {
        self.resolve_container_by_rid_inner(container_rid, operation_options)
            .await
            .map_err(crate::error::CosmosError::into_public_error)
    }

    async fn resolve_container_by_rid_inner(
        &self,
        container_rid: &str,
        operation_options: OperationOptions,
    ) -> crate::error::Result<ContainerReference> {
        let endpoint = self.account().endpoint().as_str().to_owned();
        let container_rid_owned = container_rid.to_owned();
        let topology_options = operation_options.clone();

        let resolved = self
            .runtime
            .container_cache()
            .get_or_fetch_by_rid(&endpoint, container_rid, || async move {
                self.fetch_container_by_rid(&container_rid_owned, operation_options)
                    .await
                    .map_err(|err| {
                        crate::error::CosmosErrorBuilder::from_error(err)
                            .with_context(format!(
                                "resolve container by rid (container_rid='{container_rid_owned}')"
                            ))
                            .build()
                    })
            })
            .await?;

        let resolved = resolved.as_ref().clone();
        self.prime_partition_topology(&resolved, topology_options)
            .await?;
        Ok(resolved)
    }

    async fn prime_partition_topology(
        &self,
        container: &ContainerReference,
        operation_options: OperationOptions,
    ) -> crate::error::Result<()> {
        if self
            .options
            .partition_failover_options()
            .partition_topology_cache_mode()
            == PartitionTopologyCacheMode::Lazy
        {
            return Ok(());
        }

        let routing_map = self
            .lookup_partition_topology(container, false, operation_options)
            .await?;

        if routing_map.is_some() {
            return Ok(());
        }

        Err(crate::error::CosmosError::builder()
            .with_status(crate::error::status_codes::CLIENT_TOPOLOGY_RESOLUTION_FAILED)
            .with_message(format!(
                "failed to load partition topology while resolving container '{}' (RID '{}')",
                container.name(),
                container.rid()
            ))
            .build())
    }

    async fn lookup_partition_topology(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
        options: OperationOptions,
    ) -> crate::error::Result<Option<Arc<crate::driver::cache::ContainerRoutingMap>>> {
        let deadline = self
            .operation_options_view(&options)
            .end_to_end_latency_policy()
            .map(|policy| Instant::now() + policy.timeout());
        match self
            .pk_range_cache
            .try_lookup_shared(
                container,
                force_refresh,
                self.pk_range_page_fetcher(options, deadline),
                deadline,
            )
            .await
        {
            Err(error)
                if error.status().sub_status()
                    == Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT) =>
            {
                Err(error)
            }
            result => Ok(result.ok().flatten()),
        }
    }

    /// Plans the execution of a Cosmos DB operation.
    ///
    /// For trivial operations (non-query or single-partition), returns a
    /// singleton pipeline immediately. For cross-partition queries, fetches a
    /// query plan from the backend and builds a fan-out pipeline.
    ///
    /// `continuation` optionally provides resume state from a prior call. Two
    /// kinds of tokens are accepted:
    ///
    /// - SDK-issued tokens start with `cN.`, where `N` is a format version, and
    ///   can resume queries or change feeds. Treat their contents as opaque
    ///   and resume them with a compatible SDK version.
    /// - Server-issued tokens (no `cN.` prefix) are accepted only
    ///   for trivial operations; passing one to a cross-partition query
    ///   returns a `Client`-shaped error.
    ///
    /// `plan_options` shapes the plan itself — today, the maximum fan-out a
    /// *fresh* cross-partition operation may produce. A fresh plan exceeding
    /// [`PlanOptions::max_fan_out`] is rejected with
    /// [`crate::error::status_codes::CLIENT_CROSS_PARTITION_FAN_OUT_EXCEEDED`](crate::error::status_codes::CLIENT_CROSS_PARTITION_FAN_OUT_EXCEEDED).
    /// Resuming from a `continuation` skips the check — the caller already
    /// opted in when the operation was first planned.
    pub async fn plan_operation(
        &self,
        operation: CosmosOperation,
        options: &OperationOptions,
        continuation: Option<&ContinuationToken>,
        plan_options: &PlanOptions,
    ) -> crate::error::Result<OperationPlan> {
        if operation.read_many.is_some() && continuation.is_some() {
            return Err(crate::read_many::invalid(
                "read-many does not support resume",
            ));
        }
        if operation.operation_type() == crate::models::OperationType::Patch
            && !operation.patch_strategy_is_resolved()
        {
            return Err(crate::error::CosmosError::builder()
                .with_status(crate::error::status_codes::CLIENT_BAD_REQUEST)
                .with_message(
                    "PATCH operations must be executed with CosmosDriver::execute_operation so \
                     the PATCH strategy can be resolved",
                )
                .build());
        }

        // `None` resolves the binary options lazily at the negotiation choke
        // point. Boxed to keep this wrapper's future pointer-sized.
        Box::pin(self.plan_operation_resolved(operation, options, continuation, plan_options, None))
            .await
            .map_err(crate::error::CosmosError::into_public_error)
    }

    /// [`plan_operation`](Self::plan_operation) with an optional caller-resolved
    /// [`BinaryEncodingOptions`](crate::options::BinaryEncodingOptions), so
    /// `execute_operation` need not re-resolve what it already resolved for the
    /// request-body gate. `None` resolves lazily at the negotiation choke point.
    async fn plan_operation_resolved(
        &self,
        operation: CosmosOperation,
        options: &OperationOptions,
        continuation: Option<&ContinuationToken>,
        plan_options: &PlanOptions,
        resolved_binary: Option<crate::options::BinaryEncodingOptions>,
    ) -> crate::error::Result<OperationPlan> {
        // Start the end-to-end deadline before dataflow planning for both the
        // one-shot execute path and direct plan_operation callers. Query-plan
        // and partition-topology requests are part of the caller-visible
        // operation rather than a separate unbounded phase.
        let configured_timeout = self
            .operation_options_view(options)
            .end_to_end_latency_policy()
            .map(|policy| policy.timeout());
        let derived_deadline = if operation.absolute_deadline().is_none() {
            configured_timeout.map(|timeout| Instant::now() + timeout)
        } else {
            None
        };
        let effective_deadline = operation.absolute_deadline().or(derived_deadline);
        let planning_timeout = effective_deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_default();
        let planning_account =
            effective_deadline.map(|_| operation.resource_reference().account().clone());
        let planning_operation_name = operation.db_operation_name();
        let operation = operation.with_absolute_deadline(effective_deadline);

        // Reject mixed name/RID addressing and, when enabled, unsafe
        // user-defined names before any I/O work is done. This includes item
        // names on Create and Upsert even though those operations use feed
        // paths. Every executable operation passes this choke point, including
        // direct plan callers and multi-page queries.
        operation.validate_addressing(self.options.resource_name_validation_enabled())?;

        // Planning holds the whole pipeline-builder state across several await
        // points, which makes it one of the largest futures in the driver —
        // large enough to trip `clippy::large_futures` in callers. Box it once
        // here so every caller awaits a pointer-sized future instead of having
        // to pin at its own call site and rediscover this each time the state
        // grows.
        let planning = self.plan_operation_inner(
            operation,
            options,
            continuation,
            plan_options,
            resolved_binary,
        );
        let mut plan = match await_planning_or_deadline(planning, effective_deadline).await {
            Some(result) => result?,
            None => {
                return Err(planning_timeout_error(
                    planning_timeout,
                    self.new_planning_diagnostics(
                        planning_account
                            .as_ref()
                            .expect("a planning deadline always captures an account"),
                        planning_operation_name,
                    ),
                ));
            }
        };
        if let Some(deadline) = derived_deadline {
            plan.set_initial_execution_deadline(deadline);
        }
        Ok(plan)
    }

    async fn plan_operation_inner(
        &self,
        mut operation: CosmosOperation,
        options: &OperationOptions,
        continuation: Option<&ContinuationToken>,
        plan_options: &PlanOptions,
        resolved_binary: Option<crate::options::BinaryEncodingOptions>,
    ) -> crate::error::Result<OperationPlan> {
        if !self.initialized.load(Ordering::Acquire) {
            let endpoint = AccountEndpoint::from(self.options.account());
            return Err(crate::error::CosmosError::builder()
                .with_status(crate::error::status_codes::CLIENT_DRIVER_NOT_INITIALIZED)
                .with_message(format!(
                    "CosmosDriver for {endpoint} has not been initialized; call initialize() or \
                     use CosmosDriverRuntime::create_driver() which initializes automatically"
                ))
                .build());
        }

        let resolved_continuation = continuation.map(ContinuationToken::resolve).transpose()?;
        let retargeted = self
            .canonicalize_operation_container(&mut operation)
            .await?;
        if operation.is_change_feed() {
            if let (Some(key), Some(container)) = (operation.partition_key(), operation.container())
            {
                EffectivePartitionKey::compute_range(
                    key.values(),
                    container.partition_key_definition(),
                )?;
            }
        }
        let explicit_session_token = operation.request_headers().session_token.is_some()
            || options.custom_headers.as_ref().is_some_and(|headers| {
                headers.contains_key(&azure_core::http::headers::HeaderName::from_static(
                    crate::models::request_header_names::SESSION_TOKEN,
                ))
            });
        if retargeted && (explicit_session_token || resolved_continuation.is_some()) {
            if operation.is_patch_sub_operation() {
                return Err(crate::error::CosmosError::builder()
                    .with_status(
                        crate::error::CosmosStatus::new(azure_core::http::StatusCode::BadRequest)
                            .with_sub_status(
                                crate::error::status_codes::substatus::COLLECTION_RID_MISMATCH
                                    .value(),
                            ),
                    )
                    .with_message(
                        "the named container was recreated; the PATCH operation must restart",
                    )
                    .build());
            }
            return Err(crate::error::CosmosError::builder()
                .with_status(crate::error::status_codes::CLIENT_BAD_REQUEST)
                .with_message(
                    "the named container was recreated; explicit session and continuation tokens \
                     cannot be carried to the replacement container",
                )
                .build());
        }

        tracing::debug!(
            operation_type = ?operation.operation_type(),
            resource_type = ?operation.resource_type(),
            resource_reference = ?operation.resource_reference(),
            query_plan_mode = ?plan_options.query_plan_mode,
            "planning operation"
        );

        // Advertise a binary response when negotiation applies (point item ops
        // and query). This is the single choke point every operation passes
        // through — including every per-page query request — so the header is
        // owned here alone. `execute_operation` resolves the binary options once
        // and forwards them via `resolved_binary` to avoid a second resolution;
        // the query path passes `None` and resolves lazily.
        let mut operation = self.apply_response_negotiation(operation, options, resolved_binary);

        if let Some(request) = operation.read_many.clone() {
            let operation = Arc::new(operation);
            let container = operation
                .container()
                .cloned()
                .ok_or_else(|| crate::read_many::invalid("read-many requires a container"))?;
            let mut topology = CachedTopologyProvider::new(
                &self.pk_range_cache,
                container,
                self.pk_range_page_fetcher(options.clone(), operation.absolute_deadline()),
            )
            .with_absolute_deadline(operation.absolute_deadline());
            let pipeline =
                super::dataflow::read_many::build(operation.clone(), &request, &mut topology)
                    .await?;
            return planner::finalize_plan(pipeline, operation, true, plan_options);
        }

        // Resolve the continuation token (if any) into a planner-ready resume
        // state. Server-issued tokens are only valid for trivial operations.
        //
        // A fresh plan (no continuation) is subject to the max fan-out check;
        // a resume is not, because the caller already opted in to the fan-out
        // when the operation was first planned.
        let is_fresh = continuation.is_none();
        let resume_state = match resolved_continuation {
            None => None,
            Some(ResolvedToken::Client(state)) => {
                state.is_valid_for_operation(&operation)?;
                if let Some(start) = state.change_feed_start() {
                    operation = operation.with_change_feed_start(start.clone());
                }
                Some(state.into_root_node_state())
            }
            Some(ResolvedToken::ServerOpaque(server_token)) => {
                if !operation.is_trivial() {
                    return Err(crate::error::CosmosError::builder().with_status(crate::error::status_codes::CLIENT_OPAQUE_TOKEN_INVALID_FOR_CROSS_PARTITION_QUERY)
                        .with_message(
                            "an opaque server continuation token cannot be used to resume a \
                             cross-partition query; use the SDK-issued continuation token from \
                             QueryPageIterator::to_continuation_token()",
                        )
                        .build());
                }
                Some(PipelineNodeState::Request {
                    server_continuation: Some(server_token),
                })
            }
        };

        // Every leaf shares the checkpoint-restored operation. Per-range ETags
        // are applied later through OperationOverrides.
        let operation = Arc::new(operation);

        // 1. Trivial plan: anything that isn't a cross-partition query.
        //    The internal pipeline only supports projection and filtering over
        //    a sequential drain, with no support for ordering. Trivial
        //    operations (targeting a single logical partition) are sent directly
        //    to the gateway without query planning.
        if operation.is_trivial()
            && !(operation.operation_type() == crate::models::OperationType::Query
                && crate::query::uses_ranked_search(operation.body()))
        {
            let cache_only = self.uses_cache_only_topology(&operation, options).await;
            let mut topology = operation.container().cloned().map(|container| {
                CachedTopologyProvider::new(
                    &self.pk_range_cache,
                    container,
                    self.pk_range_page_fetcher(options.clone(), operation.absolute_deadline()),
                )
                .with_absolute_deadline(operation.absolute_deadline())
                .with_cache_only(cache_only)
            });
            let pipeline = planner::build_trivial_pipeline(
                operation.clone(),
                topology
                    .as_mut()
                    .map(|topology| topology as &mut dyn TopologyProvider),
                resume_state,
            )
            .await?;
            return planner::finalize_plan(pipeline, operation, is_fresh, plan_options);
        }

        // 2. Change feed: resolve the target feed range against the current
        //    topology and build an UnorderedMerge pipeline (no query plan
        //    needed). Children are polled round-robin and never evicted on
        //    304 so the stream is infinite.
        if operation.is_change_feed() {
            let cache = &self.pk_range_cache;
            let container = operation.container().ok_or_else(|| {
                crate::error::CosmosError::builder()
                    .with_status(
                        crate::error::status_codes::CLIENT_CROSS_PARTITION_QUERY_REQUIRES_CONTAINER_REF,
                    )
                    .with_message("cross-partition change feed requires a container reference")
                    .build()
            })?;
            let feed_range = operation.target().cloned().unwrap_or_else(FeedRange::full);
            let container_ref = container.clone();
            let mut topology = CachedTopologyProvider::new(
                cache,
                container_ref,
                self.pk_range_page_fetcher(options.clone(), operation.absolute_deadline()),
            )
            .with_absolute_deadline(operation.absolute_deadline());
            let pipeline = planner::build_unordered_merge(
                &feed_range,
                &mut topology,
                &operation,
                resume_state,
            )
            .await?;
            return planner::finalize_plan(pipeline, operation, is_fresh, plan_options);
        }

        // 3. Cross-partition query: obtain a query plan and build the fan-out
        //    pipeline. Try the native FFI provider first (no network call),
        //    falling back to the Gateway if unavailable.
        let container = operation.container().ok_or_else(|| {
            crate::error::CosmosError::builder()
                .with_status(
                    crate::error::status_codes::CLIENT_CROSS_PARTITION_QUERY_REQUIRES_CONTAINER_REF,
                )
                .with_message("cross-partition query requires a container reference")
                .build()
        })?;

        let cache = &self.pk_range_cache;

        // `Box::pin` keeps `plan_operation`'s future small. Inlined, it grows to
        // 17,288 bytes and trips `clippy::large_futures` at five caller sites.
        let resolved = Box::pin(query_planning::resolve_query_plan(
            self,
            container,
            &operation,
            options,
            plan_options,
        ))
        .await?;

        // A contradictory PK filter means the query provably returns nothing.
        // Build a DrainedLeaf plan directly without topology or backend I/O.
        let query_plan = match resolved {
            ResolvedQueryPlan::Empty => {
                let pipeline = Pipeline::new(Box::new(DrainedLeaf));
                return planner::finalize_plan(pipeline, operation, is_fresh, plan_options);
            }
            ResolvedQueryPlan::Plan(plan) => *plan,
        };

        planner::validate_buffered_query(&query_plan, plan_options.max_buffered_query_window)?;

        // Build the fan-out pipeline using the query plan.
        let container_ref = container.clone();
        let mut topology = CachedTopologyProvider::new(
            cache,
            container_ref,
            self.pk_range_page_fetcher(options.clone(), operation.absolute_deadline()),
        )
        .with_absolute_deadline(operation.absolute_deadline());

        if query_plan.hybrid_search_query_info.is_some() {
            let pipeline = planner::build_hybrid_search(
                &query_plan,
                &mut topology,
                &operation,
                resume_state,
                plan_options.full_text_score_scope,
                plan_options.max_buffered_query_window,
            )
            .await?;
            return planner::finalize_plan(pipeline, operation, is_fresh, plan_options);
        }

        if query_plan.query_info.as_ref().is_some_and(|info| {
            info.has_aggregates() || info.has_group_by() || info.d_count_info.is_some()
        }) {
            let pipeline = planner::build_advanced_query_pipeline_with_max_buffered_query_window(
                &query_plan,
                &mut topology,
                &operation,
                resume_state,
                plan_options.max_buffered_query_window,
            )
            .await?;
            return planner::finalize_plan(pipeline, operation, is_fresh, plan_options);
        }

        // Route streaming ORDER BY queries to the k-way merge instead of
        // the natural-order sequential drain.
        if query_plan
            .query_info
            .as_ref()
            .is_some_and(planner::is_streaming_order_by)
        {
            let pipeline = planner::build_streaming_ordered_merge(
                &query_plan,
                &mut topology,
                &operation,
                resume_state,
            )
            .await?;
            return planner::finalize_plan(pipeline, operation, is_fresh, plan_options);
        }

        if query_plan
            .query_info
            .as_ref()
            .is_some_and(planner::is_non_streaming_order_by)
        {
            let pipeline = planner::build_non_streaming_ordered_merge(
                &query_plan,
                &mut topology,
                &operation,
                resume_state,
            )
            .await?;
            return planner::finalize_plan(pipeline, operation, is_fresh, plan_options);
        }

        let pipeline =
            planner::build_sequential_drain(&query_plan, &mut topology, &operation, resume_state)
                .await?;
        planner::finalize_plan(pipeline, operation, is_fresh, plan_options)
    }

    /// Returns all partition key ranges for a container, ordered by min EPK.
    ///
    /// Uses the driver's internal `PartitionKeyRangeCache`. When `force_refresh`
    /// is `true`, the cached routing map is refreshed from the service before
    /// returning results.
    ///
    /// Returns `Ok(None)` if no routing map is available, unless a configured deadline expires.
    ///
    /// # Errors
    ///
    /// Returns `408/CLIENT_OPERATION_TIMEOUT` if a configured deadline expires during topology resolution.
    ///
    pub async fn resolve_all_partition_key_ranges(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
    ) -> crate::error::Result<Option<Vec<crate::models::partition_key_range::PartitionKeyRange>>>
    {
        let routing_map = self
            .lookup_partition_topology(container, force_refresh, OperationOptions::default())
            .await?;

        let Some(routing_map) = routing_map else {
            return Ok(None);
        };

        let ranges = routing_map.ranges();
        if ranges.is_empty() {
            // A valid container always has at least one partition key range.
            // An empty routing map indicates a service/parse failure.
            return Ok(None);
        }
        Ok(Some(ranges.to_vec()))
    }

    /// Returns the partition key ranges covering the given partition key.
    ///
    /// Handles both full keys (single range via point lookup) and prefix keys
    /// on MultiHash containers (multiple ranges via overlapping range lookup).
    ///
    /// Returns `Ok(None)` if the partition key is empty or no routing map is available,
    /// unless a configured deadline expires during topology resolution. When `force_refresh`
    /// is `true`, the cached routing map is refreshed from the service before lookup.
    ///
    /// # Errors
    ///
    /// Returns `408/CLIENT_OPERATION_TIMEOUT` if a configured deadline expires during topology resolution.
    ///
    pub async fn resolve_partition_key_ranges_for_key(
        &self,
        container: &ContainerReference,
        partition_key: &PartitionKey,
        force_refresh: bool,
    ) -> crate::error::Result<Option<Vec<crate::models::partition_key_range::PartitionKeyRange>>>
    {
        if partition_key.is_empty() {
            return Ok(None);
        }

        let pk_def = container.partition_key_definition();
        let epk_range = match EffectivePartitionKey::compute_range(partition_key.values(), pk_def) {
            Ok(range) => range,
            Err(e) => {
                tracing::warn!("EPK computation failed for partition key: {e}");
                return Ok(None);
            }
        };

        if epk_range.start == epk_range.end {
            // Full key — point lookup
            let routing_map = self
                .lookup_partition_topology(container, force_refresh, OperationOptions::default())
                .await?;
            let Some(routing_map) = routing_map else {
                return Ok(None);
            };
            if routing_map.ranges().is_empty() {
                return Ok(None);
            }
            Ok(Some(
                routing_map
                    .get_range_by_effective_partition_key(&epk_range.start)
                    .cloned()
                    .map_or_else(Vec::new, |r| vec![r]),
            ))
        } else {
            // Prefix key — overlapping range lookup
            let routing_map = self
                .lookup_partition_topology(container, force_refresh, OperationOptions::default())
                .await?;
            Ok(routing_map.map(|map| {
                map.get_overlapping_ranges(&epk_range.start..&epk_range.end)
                    .into_iter()
                    .cloned()
                    .collect()
            }))
        }
    }
}

#[cfg(all(test, feature = "unstable_dtx"))]
fn distributed_transaction_outer_retry_delay(
    response: &crate::models::DistributedTransactionResponse,
    retry_after_ms: Option<u64>,
    retry_count: u32,
    cumulative_delay: Duration,
    deadline: Option<Instant>,
) -> Option<Duration> {
    distributed_transaction_outer_retry_delay_with_limits(
        response,
        retry_after_ms,
        retry_count,
        cumulative_delay,
        deadline,
        DTX_OUTER_MAX_RETRIES,
        DTX_OUTER_MAX_CUMULATIVE_DELAY,
    )
}

#[cfg(feature = "unstable_dtx")]
fn distributed_transaction_outer_retry_delay_with_limits(
    response: &crate::models::DistributedTransactionResponse,
    retry_after_ms: Option<u64>,
    retry_count: u32,
    cumulative_delay: Duration,
    deadline: Option<Instant>,
    max_retries: u32,
    max_cumulative_delay: Duration,
) -> Option<Duration> {
    if response.is_completed_status_code() || !response.is_retriable {
        return None;
    }

    if retry_count >= max_retries {
        return None;
    }

    let computed_delay = distributed_transaction_outer_computed_delay(retry_count);
    let server_delay = retry_after_ms
        .map(Duration::from_millis)
        .unwrap_or(Duration::ZERO);
    let delay = computed_delay.max(server_delay);
    let next_cumulative = cumulative_delay.checked_add(delay)?;
    if next_cumulative > max_cumulative_delay {
        return None;
    }

    // Never sleep past the caller's end-to-end deadline: if the next attempt
    // could not start until at or after the deadline, stop and surface the
    // current response instead of retrying.
    if let Some(deadline) = deadline {
        if Instant::now() + delay >= deadline {
            return None;
        }
    }

    Some(delay)
}

#[cfg(feature = "unstable_dtx")]
fn distributed_transaction_outer_computed_delay(retry_count: u32) -> Duration {
    let exponent = retry_count.min(DTX_OUTER_MAX_EXPONENT);
    let delay_seconds = DTX_OUTER_BASE_DELAY.as_secs_f64() * 2_f64.powi(exponent as i32);
    Duration::from_secs_f64(crate::driver::jitter::with_jitter(
        delay_seconds,
        DTX_OUTER_JITTER_RATIO,
    ))
}

/// Sends a lightweight `GET /probe` connectivity check to a single endpoint
/// and reports whether the endpoint is reachable.
///
/// Account-level failback is gated on *network reachability*, not on a full
/// database-account read succeeding. Any wire response — even a non-2xx
/// envelope (401/403/429/503/5xx) — proves the endpoint accepted the
/// connection and is reachable. Only a transport error with no response
/// (firewall block, DNS failure, connection refused, or connection timeout)
/// means the endpoint is unreachable and must stay out of rotation.
///
/// Hitting the dedicated `/probe` path (rather than re-reading the database
/// account) keeps the probe off the metadata code path and minimizes the
/// load it places on the service. See issue #4597.
async fn probe_endpoint_connectivity(
    transport: &crate::pipeline::transport::adaptive_transport::AdaptiveTransport,
    account: &AccountReference,
    user_agent: &azure_core::http::headers::HeaderValue,
    client_id: &azure_core::http::headers::HeaderValue,
) -> bool {
    let endpoint = AccountEndpoint::from(account);
    let mut request = HttpRequest {
        url: endpoint.join_path("/probe"),
        method: azure_core::http::Method::Get,
        headers: azure_core::http::headers::Headers::new(),
        body: None,
        timeout: None,
        #[cfg(feature = "fault_injection")]
        evaluation_collector: None,
        #[cfg(feature = "__internal_transport_observer")]
        observer_context: None,
    };
    cosmos_headers::apply_cosmos_headers(&mut request, user_agent, client_id);

    // Any wire response (including a non-2xx envelope) proves reachability;
    // only a transport error with no response means the endpoint could not
    // be reached.
    transport.send(&request).await.is_ok()
}

#[cfg(all(
    test,
    feature = "__internal_in_memory_emulator",
    feature = "fault_injection"
))]
#[path = "request_hedge_feedback_tests.rs"]
mod request_hedge_feedback_tests;

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use azure_core::http::headers::{HeaderValue, Headers};

    use url::Url;

    use crate::{
        diagnostics::TransportKind,
        driver::CosmosDriverRuntimeBuilder,
        models::{AccountReference, CosmosResponseHeaders, ItemReference, SessionToken},
        options::{
            ContentResponseOnWrite, CorrelationId, DriverOptionsBuilder, OperationOptionsBuilder,
            PartitionFailoverOptions, PriorityLevel, ServerCertificateValidation,
            ThrottlingRetryOptionsBuilder, ThroughputControlOptions, UserAgentSuffix, WorkloadId,
        },
    };

    use super::*;
    use crate::driver::cache::AccountProperties as CachedAccountProperties;
    use crate::options::Region;
    use crate::{
        options::ConnectionPoolOptions,
        pipeline::transport::{
            cosmos_transport_client::{HttpRequest, HttpResponse, TransportClient, TransportError},
            http_client_factory::{HttpClientConfig, HttpClientFactory, HttpVersionPolicy},
        },
    };

    static TEST_CLIENT_ID: azure_core::http::headers::HeaderValue =
        azure_core::http::headers::HeaderValue::from_static("00000000-0000-4000-8000-000000000000");

    const ACCOUNT_PROPERTIES_PAYLOAD: &str = r#"{
        "_self": "",
        "id": "test",
        "_rid": "test.documents.azure.com",
        "media": "//media/",
        "addresses": "//addresses/",
        "_dbs": "//dbs/",
        "writableLocations": [
            { "name": "West US 2", "databaseAccountEndpoint": "https://test-westus2.documents.azure.com:443/" }
        ],
        "readableLocations": [
            { "name": "West US 2", "databaseAccountEndpoint": "https://test-westus2.documents.azure.com:443/" }
        ],
        "enableMultipleWriteLocations": false,
        "userReplicationPolicy": { "minReplicaSetSize": 3, "maxReplicasetSize": 4 },
        "userConsistencyPolicy": { "defaultConsistencyLevel": "Session" },
        "systemReplicationPolicy": { "minReplicaSetSize": 3, "maxReplicasetSize": 4 },
        "readPolicy": { "primaryReadCoefficient": 1, "secondaryReadCoefficient": 1 },
        "queryEngineConfiguration": "{}"
    }"#;

    fn signed_test_account(url: &str) -> AccountReference {
        AccountReference::with_account_key(Url::parse(url).unwrap(), "dGVzdA==")
    }

    #[test]
    fn throughput_control_resolves_direct_values_across_layers() {
        let runtime = Arc::new(OperationOptions {
            throughput_control: Some(ThroughputControlOptions {
                throughput_bucket: Some(7),
                priority_level: Some(PriorityLevel::Low),
            }),
            ..Default::default()
        });
        let operation = OperationOptions {
            throughput_control: Some(ThroughputControlOptions {
                throughput_bucket: Some(99),
                priority_level: None,
            }),
            ..Default::default()
        };
        let view = OperationOptionsView::new(None, Some(runtime), None, Some(&operation));

        assert_eq!(
            CosmosDriver::effective_throughput_control(&view),
            ResolvedThroughputControl {
                throughput_bucket: Some(99),
                priority_level: Some(PriorityLevel::Low),
            }
        );
    }

    #[derive(Clone, Debug)]
    enum ResponsePlan {
        Success,
        Http2Incompatible,
        ConnectionError,
        IoError(RequestSentStatus),
        /// 503 body the gateway returns under load (Cosmos-flavored JSON, no `_self`).
        /// Without status-gating the driver would relabel it as a deserialization failure.
        ServiceUnavailable503,
    }

    #[derive(Debug)]
    struct ScriptedClient {
        plan: ResponsePlan,
    }

    #[async_trait]
    impl TransportClient for ScriptedClient {
        async fn send(&self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            match self.plan {
                ResponsePlan::Success => Ok(HttpResponse {
                    status: 200,
                    headers: Headers::new(),
                    body: ACCOUNT_PROPERTIES_PAYLOAD.as_bytes().to_vec(),
                }),
                ResponsePlan::Http2Incompatible => Err(TransportError::new(
                    crate::error::CosmosError::builder()
                        .with_status(crate::error::status_codes::TRANSPORT_HTTP2_INCOMPATIBLE)
                        .with_message("http2 not supported")
                        .with_source(h2::Error::from(h2::Reason::HTTP_1_1_REQUIRED))
                        .build(),
                    crate::diagnostics::RequestSentStatus::NotSent,
                )),
                ResponsePlan::ConnectionError => Err(TransportError::new(
                    crate::error::CosmosError::builder()
                        .with_status(crate::error::status_codes::TRANSPORT_CONNECTION_FAILED)
                        .with_message("simulated connection refused")
                        .build(),
                    crate::diagnostics::RequestSentStatus::NotSent,
                )),
                ResponsePlan::IoError(request_sent) => Err(TransportError::new(
                    crate::error::CosmosError::builder()
                        .with_status(crate::error::status_codes::TRANSPORT_IO_FAILED)
                        .with_message("simulated account discovery I/O failure")
                        .build(),
                    request_sent,
                )),
                ResponsePlan::ServiceUnavailable503 => Ok(HttpResponse {
                    status: 503,
                    headers: Headers::new(),
                    body: br#"{"code":"ServiceUnavailable","message":"pgcosmos extension is still starting; retry request shortly"}"#.to_vec(),
                }),
            }
        }
    }

    fn scripted_client(plan: ResponsePlan) -> Arc<dyn TransportClient> {
        let client: Box<dyn TransportClient> = Box::new(ScriptedClient { plan });
        Arc::from(client)
    }

    #[derive(Debug)]
    struct ScriptedFactory {
        configs: Mutex<Vec<HttpClientConfig>>,
        plans: Mutex<VecDeque<ResponsePlan>>,
    }

    impl ScriptedFactory {
        fn new(plans: impl IntoIterator<Item = ResponsePlan>) -> Self {
            Self {
                configs: Mutex::new(Vec::new()),
                plans: Mutex::new(plans.into_iter().collect()),
            }
        }

        fn configs(&self) -> Vec<HttpClientConfig> {
            self.configs.lock().expect("config lock poisoned").clone()
        }
    }

    impl HttpClientFactory for ScriptedFactory {
        fn build(
            &self,
            _connection_pool: &ConnectionPoolOptions,
            config: HttpClientConfig,
        ) -> crate::error::Result<Arc<dyn TransportClient>> {
            self.configs
                .lock()
                .expect("config lock poisoned")
                .push(config);

            let plan = self
                .plans
                .lock()
                .expect("plan lock poisoned")
                .pop_front()
                .unwrap_or(ResponsePlan::Success);

            Ok(scripted_client(plan))
        }
    }

    fn test_account() -> AccountReference {
        AccountReference::with_account_key(
            Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "test-key",
        )
    }

    #[cfg(feature = "unstable_dtx")]
    fn dtx_response(
        status_code: azure_core::http::StatusCode,
        is_retriable: bool,
    ) -> crate::models::DistributedTransactionResponse {
        crate::models::DistributedTransactionResponse {
            status_code,
            sub_status_code: None,
            operation_results: Vec::new(),
            idempotency_token: uuid::Uuid::nil(),
            headers: Default::default(),
            activity_id: None,
            request_charge: None,
            retry_after_ms: None,
            diagnostics: None,
            is_retriable,
            diagnostic_string: None,
            error_message: None,
            response_mode: Default::default(),
        }
    }

    #[cfg(feature = "unstable_dtx")]
    #[derive(Debug)]
    struct DtxSessionClient {
        responses: Mutex<VecDeque<HttpResponse>>,
        requests: Mutex<Vec<HttpRequest>>,
    }

    #[cfg(feature = "unstable_dtx")]
    #[async_trait]
    impl TransportClient for DtxSessionClient {
        async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            if request.url.path() == "/" {
                return Ok(HttpResponse {
                    status: 200,
                    headers: Headers::new(),
                    body: ACCOUNT_PROPERTIES_PAYLOAD.as_bytes().to_vec(),
                });
            }
            assert_eq!(request.url.path(), "/operations/dtc");
            self.requests.lock().unwrap().push(request.clone());
            Ok(self.responses.lock().unwrap().pop_front().unwrap())
        }
    }

    #[cfg(feature = "unstable_dtx")]
    #[derive(Debug)]
    struct DtxSessionFactory(Arc<DtxSessionClient>);

    #[cfg(feature = "unstable_dtx")]
    impl HttpClientFactory for DtxSessionFactory {
        fn build(
            &self,
            _: &ConnectionPoolOptions,
            _: HttpClientConfig,
        ) -> crate::error::Result<Arc<dyn TransportClient>> {
            Ok(self.0.clone())
        }
    }

    #[cfg(feature = "unstable_dtx")]
    fn dtx_session_client(token: impl Into<serde_json::Value>) -> Arc<DtxSessionClient> {
        let token = token.into();
        Arc::new(DtxSessionClient {
            responses: Mutex::new(VecDeque::from([
                HttpResponse {
                    status: 452,
                    headers: Headers::new(),
                    body: serde_json::to_vec(&serde_json::json!({
                        "isRetriable": true,
                        "operationResponses": [{
                            "index": 0,
                            "statusCode": 409,
                            "sessionToken": token,
                        }],
                    }))
                    .unwrap(),
                },
                HttpResponse {
                    status: 200,
                    headers: Headers::new(),
                    body: br#"{"operationResponses":[{"index":0,"statusCode":200}]}"#.to_vec(),
                },
            ])),
            requests: Mutex::new(Vec::new()),
        })
    }

    #[cfg(feature = "unstable_dtx")]
    async fn dtx_session_driver(
        client: Arc<DtxSessionClient>,
    ) -> (
        Arc<CosmosDriver>,
        crate::models::DistributedTransactionRequest,
    ) {
        use crate::models::{
            DistributedTransactionOperation, DistributedTransactionOperationKind,
            DistributedTransactionRequest, DistributedTransactionTarget,
            DistributedTransactionType, PartitionKeyDefinition, SystemProperties,
        };

        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_http_client_factory(Arc::new(DtxSessionFactory(client)))
            .with_connection_pool(
                ConnectionPoolOptions::builder()
                    .with_is_http2_allowed(false)
                    .with_gateway_v2_disabled(true)
                    .build()
                    .unwrap(),
            )
            .build()
            .await
            .unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let driver = runtime
            .create_driver(DriverOptions::builder(account.clone()).build())
            .await
            .unwrap();
        let properties = ContainerProperties {
            id: "coll".into(),
            partition_key: serde_json::from_str::<PartitionKeyDefinition>(r#"{"paths":["/pk"]}"#)
                .unwrap(),
            vector_embedding_policy: None,
            system_properties: SystemProperties::default(),
        };
        let container =
            ContainerReference::new(account, "db", "db_rid", "coll", "coll_rid", &properties);
        let operation = DistributedTransactionOperation::new(
            DistributedTransactionOperationKind::Delete,
            DistributedTransactionTarget::new(container, PartitionKey::from("pk"), "item"),
        )
        .with_session_token("0:1#1");
        (
            driver,
            DistributedTransactionRequest::new(DistributedTransactionType::Write, vec![operation]),
        )
    }

    #[cfg(feature = "unstable_dtx")]
    #[tokio::test]
    async fn dtx_malformed_session_token_fails_before_retry() {
        for token in ["malformed", "   ", ":1#100#1=10", " :1#100#1=10", "1:500"] {
            let client = dtx_session_client(token);
            let (driver, request) = dtx_session_driver(Arc::clone(&client)).await;

            let error = driver
                .execute_distributed_transaction(request, OperationOptions::default())
                .await
                .unwrap_err();

            assert_eq!(
                error.status().status_code(),
                azure_core::http::StatusCode::InternalServerError
            );
            assert_eq!(client.requests.lock().unwrap().len(), 1, "{token:?}");
            let diagnostics = error.diagnostics().expect("token error diagnostics");
            assert_eq!(diagnostics.status(), Some(&error.status()));
            assert_eq!(diagnostics.request_count(), 1);
            assert_eq!(
                u16::from(diagnostics.requests()[0].status().status_code()),
                452
            );
        }
    }

    #[cfg(feature = "unstable_dtx")]
    #[tokio::test]
    async fn dtx_non_string_session_token_fails_before_retry() {
        for token in [
            serde_json::json!(123),
            serde_json::json!({}),
            serde_json::json!([]),
            serde_json::json!(true),
        ] {
            let client = dtx_session_client(token.clone());
            let (driver, request) = dtx_session_driver(Arc::clone(&client)).await;

            let error = driver
                .execute_distributed_transaction(request, OperationOptions::default())
                .await
                .unwrap_err();

            assert_eq!(
                error.status().status_code(),
                azure_core::http::StatusCode::InternalServerError
            );
            assert_eq!(client.requests.lock().unwrap().len(), 1, "{token:?}");
            let diagnostics = error.diagnostics().expect("token error diagnostics");
            assert_eq!(diagnostics.status(), Some(&error.status()));
            assert_eq!(diagnostics.request_count(), 1);
            assert_eq!(
                u16::from(diagnostics.requests()[0].status().status_code()),
                452
            );
        }
    }

    #[cfg(feature = "unstable_dtx")]
    #[tokio::test]
    async fn dtx_optional_session_token_allows_retry() {
        for omit_token in [false, true] {
            let client = dtx_session_client(serde_json::Value::Null);
            if omit_token {
                let mut responses = client.responses.lock().unwrap();
                let response = responses.front_mut().unwrap();
                let mut body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
                body["operationResponses"][0]
                    .as_object_mut()
                    .unwrap()
                    .remove("sessionToken");
                response.body = serde_json::to_vec(&body).unwrap();
            }
            let (driver, request) = dtx_session_driver(Arc::clone(&client)).await;

            let response = driver
                .execute_distributed_transaction(request, OperationOptions::default())
                .await
                .unwrap();

            assert!(response.is_completed_status_code());
            assert_eq!(client.requests.lock().unwrap().len(), 2);
        }
    }

    #[cfg(feature = "unstable_dtx")]
    #[tokio::test]
    async fn dtx_captures_session_token_before_retry() {
        let client = dtx_session_client("0:1#100#1=10");
        let (driver, request) = dtx_session_driver(Arc::clone(&client)).await;
        let container = request.operations[0].target.container.clone();

        let response = driver
            .execute_distributed_transaction(request, OperationOptions::default())
            .await
            .unwrap();

        assert!(response.is_completed_status_code());
        assert_eq!(client.requests.lock().unwrap().len(), 2);
        let read = CosmosOperation::read_item(ItemReference::from_name(
            &container,
            PartitionKey::from("pk"),
            "item",
        ));
        let token = driver
            .session_manager
            .resolve_session_token(&read, None, Some("0"))
            .unwrap();
        assert_eq!(token.as_str(), "0:1#100#1=10");
    }

    #[cfg(feature = "unstable_dtx")]
    #[tokio::test]
    async fn dtx_throttle_dispatch_headers_preserve_body_and_token() {
        use crate::models::{
            DistributedTransactionType, DTX_IS_CROSS_REGION_REDIRECT_HEADER, DTX_IS_RETRY_HEADER,
        };

        for is_write in [true, false] {
            let client = dtx_session_client("0:1#100#1=10");
            let (driver, mut request) = dtx_session_driver(Arc::clone(&client)).await;
            let mut throttle_headers = Headers::new();
            throttle_headers.insert("x-ms-retry-after-ms", "0");
            let throttle = || HttpResponse {
                status: 429,
                headers: throttle_headers.clone(),
                body: Vec::new(),
            };
            {
                let mut responses = client.responses.lock().unwrap();
                if is_write {
                    responses.push_front(throttle());
                    // A throttle after the 452 must start the new token's history.
                    responses.insert(2, throttle());
                } else {
                    responses.pop_front();
                    responses.push_front(throttle());
                }
            }
            if !is_write {
                request.transaction_type = DistributedTransactionType::Read;
                request.operations[0].kind =
                    crate::models::DistributedTransactionOperationKind::Read;
            }
            let response = driver
                .execute_distributed_transaction(request, OperationOptions::default())
                .await
                .unwrap();
            assert!(response.is_completed_status_code());
            let requests = client.requests.lock().unwrap();
            assert_eq!(requests.len(), if is_write { 4 } else { 2 });
            let token_header = azure_core::http::headers::HeaderName::from_static(
                crate::models::request_header_names::DTX_IDEMPOTENCY_TOKEN,
            );
            let retry_header =
                azure_core::http::headers::HeaderName::from_static(DTX_IS_RETRY_HEADER);
            let cross_region_header = azure_core::http::headers::HeaderName::from_static(
                DTX_IS_CROSS_REGION_REDIRECT_HEADER,
            );
            for pair in requests.windows(2) {
                assert_eq!(pair[0].body, pair[1].body);
            }
            assert_eq!(
                requests[0].headers.get_str(&token_header).unwrap(),
                requests[1].headers.get_str(&token_header).unwrap()
            );
            if is_write {
                assert_ne!(
                    requests[1].headers.get_str(&token_header).unwrap(),
                    requests[2].headers.get_str(&token_header).unwrap()
                );
                assert_eq!(
                    requests[2].headers.get_str(&token_header).unwrap(),
                    requests[3].headers.get_str(&token_header).unwrap()
                );
                for (request, expected_retry) in
                    requests.iter().zip(["False", "True", "False", "True"])
                {
                    assert_eq!(
                        request.headers.get_str(&retry_header).unwrap(),
                        expected_retry
                    );
                    assert_eq!(
                        request.headers.get_str(&cross_region_header).unwrap(),
                        "False"
                    );
                }
            } else {
                for request in requests.iter() {
                    assert!(request.headers.get_str(&retry_header).is_err());
                    assert!(request.headers.get_str(&cross_region_header).is_err());
                }
            }
        }
    }

    #[cfg(feature = "unstable_dtx")]
    #[test]
    fn dtx_outer_retry_delay_stops_on_success_or_non_retriable() {
        assert!(distributed_transaction_outer_retry_delay(
            &dtx_response(azure_core::http::StatusCode::Ok, true),
            None,
            0,
            Duration::ZERO,
            None,
        )
        .is_none());
        assert!(distributed_transaction_outer_retry_delay(
            &dtx_response(azure_core::http::StatusCode::from(449_u16), false),
            None,
            0,
            Duration::ZERO,
            None,
        )
        .is_none());
    }

    #[cfg(feature = "unstable_dtx")]
    #[test]
    fn dtx_outer_retry_delay_uses_larger_retry_after() {
        let delay = distributed_transaction_outer_retry_delay(
            &dtx_response(azure_core::http::StatusCode::from(449_u16), true),
            Some(5_000),
            0,
            Duration::ZERO,
            None,
        )
        .unwrap();

        assert_eq!(delay, Duration::from_secs(5));
    }

    #[cfg(feature = "unstable_dtx")]
    #[test]
    fn dtx_outer_retry_delay_stops_at_retry_cap_and_cumulative_budget() {
        let response = dtx_response(azure_core::http::StatusCode::from(449_u16), true);
        assert!(distributed_transaction_outer_retry_delay(
            &response,
            None,
            DTX_OUTER_MAX_RETRIES,
            Duration::ZERO,
            None,
        )
        .is_none());
        assert!(distributed_transaction_outer_retry_delay(
            &response,
            Some(1_000),
            0,
            DTX_OUTER_MAX_CUMULATIVE_DELAY,
            None,
        )
        .is_none());
    }

    #[cfg(feature = "unstable_dtx")]
    #[test]
    fn dtx_outer_retry_delay_stops_at_caller_deadline() {
        let response = dtx_response(azure_core::http::StatusCode::from(449_u16), true);

        // A deadline already in the past stops the outer loop even though the
        // retry-count and cumulative-delay budgets still allow a retry.
        assert!(distributed_transaction_outer_retry_delay(
            &response,
            None,
            0,
            Duration::ZERO,
            Some(Instant::now() - Duration::from_secs(1)),
        )
        .is_none());

        // A generous deadline leaves the normal retry behavior intact.
        assert!(distributed_transaction_outer_retry_delay(
            &response,
            None,
            0,
            Duration::ZERO,
            Some(Instant::now() + Duration::from_secs(3600)),
        )
        .is_some());
    }

    #[cfg(feature = "unstable_dtx")]
    #[test]
    fn dtx_bodyless_infra_envelope_stops_outer_loop() {
        // Two-tier retry composition: after the inner bodyless classifier
        // exhausts its infra budget it surfaces the body-less 500/5411 envelope
        // as a completed transport result. `from_body` must parse that empty
        // body as non-retriable (`isRetriable` defaults to false), so the outer
        // coordinator loop stops instead of retrying a body-less envelope.
        let response = crate::models::DistributedTransactionResponse::from_body(
            azure_core::http::StatusCode::InternalServerError,
            Some(crate::error::status_codes::substatus::DTC_LEDGER_FAILURE),
            &[],
            1,
            uuid::Uuid::nil(),
        );
        assert!(!response.is_retriable);
        assert!(distributed_transaction_outer_retry_delay(
            &response,
            None,
            0,
            Duration::ZERO,
            None,
        )
        .is_none());
    }

    #[cfg(feature = "unstable_dtx")]
    #[test]
    fn dtx_body_bearing_retriable_envelope_drives_outer_loop() {
        // The complement: a body-bearing coordinator envelope that declares
        // `isRetriable` keeps the outer loop retrying (within budget). This is
        // the hand-off the inner classifier defers to for body-bearing results.
        let response = crate::models::DistributedTransactionResponse::from_body(
            azure_core::http::StatusCode::from(449_u16),
            Some(crate::error::status_codes::substatus::DTC_COORDINATOR_RACE_CONFLICT),
            br#"{"isRetriable":true}"#,
            1,
            uuid::Uuid::nil(),
        );
        assert!(response.is_retriable);
        assert!(distributed_transaction_outer_retry_delay(
            &response,
            None,
            0,
            Duration::ZERO,
            None,
        )
        .is_some());
    }

    #[tokio::test]
    async fn plan_operation_rejects_mixed_addressing() {
        // The mixed name/RID guard lives in plan_operation, the single choke
        // point every externally executable operation passes through. Calling
        // plan_operation directly (the path queries and direct callers use,
        // bypassing execute_operation) must still reject a mixed reference with
        // the deterministic CLIENT_MIXED_NAME_RID_ADDRESSING error before any
        // plan is built or signed.
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");

        // Name-addressed database parent with a RID-addressed collection leaf.
        let db = DatabaseReference::from_name(test_account(), "testdb");
        let mixed = crate::models::CosmosResourceReference::from(db)
            .with_resource_type(ResourceType::DocumentCollection)
            .with_rid("Lx1BALxJyZ8=".into());
        let operation = CosmosOperation::new(crate::models::OperationType::Read, mixed, None);

        let err = match Box::pin(driver.plan_operation(
            operation,
            &OperationOptions::default(),
            None,
            &PlanOptions::default(),
        ))
        .await
        {
            Ok(_) => panic!("mixed addressing must be rejected before planning"),
            Err(e) => e,
        };
        assert_eq!(
            err.status(),
            crate::error::status_codes::CLIENT_MIXED_NAME_RID_ADDRESSING
        );
    }

    #[tokio::test]
    async fn plan_operation_rejects_unsafe_item_name_on_point_operations() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");
        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);

        for operation in [
            CosmosOperation::read_item(ItemReference::from_name(
                &container,
                PartitionKey::from("pk1"),
                "../../../../other-db/colls/other-container/docs/target",
            )),
            CosmosOperation::delete_item(ItemReference::from_name(
                &container,
                PartitionKey::from("pk1"),
                "../../../../other-db/colls/other-container/docs/target",
            )),
        ] {
            let err = match Box::pin(driver.plan_operation(
                operation,
                &OperationOptions::default(),
                None,
                &PlanOptions::default(),
            ))
            .await
            {
                Ok(_) => panic!("unsafe item name must be rejected before planning"),
                Err(e) => e,
            };
            assert_eq!(err.status(), crate::error::status_codes::CLIENT_BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn plan_operation_rejects_unsafe_item_name_on_create_and_upsert() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");
        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);

        for operation in [
            CosmosOperation::create_item(ItemReference::from_name(
                &container,
                PartitionKey::from("pk1"),
                "../../../../other-db/colls/other-container/docs/target",
            )),
            CosmosOperation::upsert_item(ItemReference::from_name(
                &container,
                PartitionKey::from("pk1"),
                "item?query",
            )),
        ] {
            let err = match Box::pin(driver.plan_operation(
                operation,
                &OperationOptions::default(),
                None,
                &PlanOptions::default(),
            ))
            .await
            {
                Ok(_) => panic!("unsafe item name must be rejected before creation"),
                Err(error) => error,
            };
            assert_eq!(err.status(), crate::error::status_codes::CLIENT_BAD_REQUEST);
        }
    }

    #[tokio::test]
    async fn plan_operation_rejects_unsafe_transactional_batch_item_names() {
        // Native and other language SDKs submit this raw batch envelope directly
        // to the driver, so validation must not depend on the typed Rust SDK.
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");
        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);

        for body in [
            serde_json::json!([{
                "operationType": "Create",
                "resourceBody": {
                    "id": "../other-container",
                    "pk": "pk1"
                }
            }]),
            serde_json::json!([{
                "operationType": "Delete",
                "id": "item?query"
            }]),
        ] {
            let operation = CosmosOperation::batch(container.clone(), PartitionKey::from("pk1"))
                .with_body(serde_json::to_vec(&body).unwrap());
            let error = match Box::pin(driver.plan_operation(
                operation,
                &OperationOptions::default(),
                None,
                &PlanOptions::default(),
            ))
            .await
            {
                Ok(_) => panic!("unsafe transactional batch item name must be rejected"),
                Err(error) => error,
            };
            assert_eq!(
                error.status(),
                crate::error::status_codes::CLIENT_BAD_REQUEST
            );
        }
    }

    #[tokio::test]
    async fn plan_operation_rejects_unsafe_database_and_container_names() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");

        let unsafe_database = epk_test_container_with_names(
            r#"{"paths":["/pk"],"version":2}"#,
            "../other-db",
            "testcontainer",
        );
        let unsafe_container = epk_test_container_with_names(
            r#"{"paths":["/pk"],"version":2}"#,
            "testdb",
            "test/container",
        );

        for operation in [
            CosmosOperation::read_item(ItemReference::from_name(
                &unsafe_database,
                PartitionKey::from("pk1"),
                "doc1",
            )),
            CosmosOperation::query_items(unsafe_container, Some(crate::models::FeedRange::full())),
        ] {
            let error = match Box::pin(driver.plan_operation(
                operation,
                &OperationOptions::default(),
                None,
                &PlanOptions::default(),
            ))
            .await
            {
                Ok(_) => panic!("unsafe parent resource name must be rejected before planning"),
                Err(error) => error,
            };
            assert_eq!(
                error.status(),
                crate::error::status_codes::CLIENT_BAD_REQUEST
            );
        }
    }

    #[cfg(feature = "unstable_patch")]
    #[tokio::test]
    async fn patch_strategies_reject_unsafe_item_names() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");
        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);

        for strategy in [
            crate::options::PatchStrategy::ClientSide,
            crate::options::PatchStrategy::ServerSide,
        ] {
            let operation = CosmosOperation::patch_item(ItemReference::from_name(
                &container,
                PartitionKey::from("pk1"),
                "../other-container",
            ))
            .with_body(
                serde_json::to_vec(&crate::models::PatchInstructions::from(vec![
                    crate::models::PatchOperation::increment("/count", 1),
                ]))
                .unwrap(),
            );
            let options = OperationOptionsBuilder::new()
                .with_patch_strategy(strategy)
                .build();

            let error = driver
                .execute_operation(operation, options)
                .await
                .expect_err("unsafe item name must be rejected for both PATCH strategies");
            assert_eq!(
                error.status(),
                crate::error::status_codes::CLIENT_BAD_REQUEST,
                "{strategy:?}"
            );
        }
    }

    #[tokio::test]
    async fn plan_operation_allows_unsafe_item_names_when_disabled() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver = CosmosDriver::new(
            cosmos_runtime,
            DriverOptions::builder(test_account())
                .with_resource_name_validation(false)
                .build(),
        )
        .expect("CosmosDriver::new should succeed in tests");
        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);

        for operation in [
            CosmosOperation::read_item(ItemReference::from_name(
                &container,
                PartitionKey::from("pk1"),
                "../../../../other-db/colls/other-container/docs/target",
            )),
            CosmosOperation::delete_item(ItemReference::from_name(
                &container,
                PartitionKey::from("pk1"),
                "../../../../other-db/colls/other-container/docs/target",
            )),
            CosmosOperation::create_item(ItemReference::from_name(
                &container,
                PartitionKey::from("pk1"),
                "../../../../other-db/colls/other-container/docs/target",
            )),
            CosmosOperation::upsert_item(ItemReference::from_name(
                &container,
                PartitionKey::from("pk1"),
                "item?query",
            )),
        ] {
            let err = match Box::pin(driver.plan_operation(
                operation,
                &OperationOptions::default(),
                None,
                &PlanOptions::default(),
            ))
            .await
            {
                Ok(_) => panic!("the uninitialized driver should fail after name validation"),
                Err(error) => error,
            };
            assert_eq!(
                err.status(),
                crate::error::status_codes::CLIENT_DRIVER_NOT_INITIALIZED
            );
        }
    }

    #[tokio::test]
    async fn plan_operation_allows_unsafe_transactional_batch_names_when_disabled() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver = CosmosDriver::new(
            cosmos_runtime,
            DriverOptions::builder(test_account())
                .with_resource_name_validation(false)
                .build(),
        )
        .expect("CosmosDriver::new should succeed in tests");
        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);
        let operation = CosmosOperation::batch(container, PartitionKey::from("pk1")).with_body(
            serde_json::to_vec(&serde_json::json!([{
                "operationType": "Create",
                "resourceBody": {
                    "id": "../other-container",
                    "pk": "pk1"
                }
            }]))
            .unwrap(),
        );

        let error = match Box::pin(driver.plan_operation(
            operation,
            &OperationOptions::default(),
            None,
            &PlanOptions::default(),
        ))
        .await
        {
            Ok(_) => panic!("the uninitialized driver should fail after name validation"),
            Err(error) => error,
        };
        assert_eq!(
            error.status(),
            crate::error::status_codes::CLIENT_DRIVER_NOT_INITIALIZED
        );
    }

    #[tokio::test]
    async fn plan_operation_starts_end_to_end_deadline_before_planning() {
        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver = CosmosDriver::new(runtime, DriverOptions::builder(test_account()).build())
            .expect("CosmosDriver::new should succeed in tests");
        driver.initialized.store(true, Ordering::Release);
        let mut options = OperationOptions::default();
        options.end_to_end_latency_policy = Some(
            crate::options::EndToEndOperationLatencyPolicy::new(Duration::from_secs(5)),
        );
        let started = Instant::now();

        let mut plan = driver
            .plan_operation(
                CosmosOperation::read_database(DatabaseReference::from_name(
                    test_account(),
                    "testdb",
                )),
                &options,
                None,
                &PlanOptions::default(),
            )
            .await
            .unwrap();
        let finished = Instant::now();

        assert!(
            plan.operation.absolute_deadline().is_none(),
            "policy-derived planning deadlines must not remain on reusable plans"
        );
        let deadline = plan
            .take_initial_execution_deadline()
            .expect("planning should preserve the first-page deadline");
        assert!(deadline >= started + Duration::from_secs(5));
        assert!(deadline <= finished + Duration::from_secs(5));
        assert!(
            plan.take_initial_execution_deadline().is_none(),
            "the planning deadline must be consumed only once"
        );
    }

    #[tokio::test]
    async fn change_feed_planning_rejects_invalid_partition_keys() {
        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver =
            CosmosDriver::new(runtime, DriverOptions::builder(test_account()).build()).unwrap();
        driver.initialized.store(true, Ordering::Release);
        for (definition, key, expected) in [
            (
                r#"{"paths":["/pk"],"version":2}"#,
                PartitionKey::from(("a", "b")),
                crate::error::status_codes::CLIENT_PARTITION_KEY_TOO_MANY_COMPONENTS,
            ),
            (
                r#"{"paths":["/a","/b"],"kind":"Hash","version":2}"#,
                PartitionKey::from("a"),
                crate::error::status_codes::CLIENT_NON_MULTIHASH_PARTITION_KEY_ARITY_MISMATCH,
            ),
            (
                r#"{"paths":["/a","/b"],"kind":"MultiHash","version":2}"#,
                PartitionKey::from(("a", "b", "c")),
                crate::error::status_codes::CLIENT_PARTITION_KEY_TOO_MANY_COMPONENTS,
            ),
        ] {
            let container = epk_test_container(definition);
            let range = FeedRange::for_partition(key, container.partition_key_definition());
            let error = driver
                .plan_operation(
                    CosmosOperation::change_feed(container, Some(range)),
                    &OperationOptions::default(),
                    None,
                    &PlanOptions::default(),
                )
                .await
                .err()
                .expect("invalid change-feed key must fail before topology planning");
            assert_eq!(error.status(), expected);
        }
    }

    #[tokio::test]
    async fn planning_future_is_cancelled_when_deadline_elapses() {
        let deadline = Instant::now() + Duration::from_millis(20);

        let result =
            super::await_planning_or_deadline(futures::future::pending::<()>(), Some(deadline))
                .await;

        assert!(result.is_none());
        assert!(Instant::now() >= deadline);
    }

    #[test]
    fn planning_deadline_wrapper_stays_pointer_sized() {
        let state = [0_u8; 16 * 1024];
        let planning = async move {
            futures::future::pending::<()>().await;
            std::hint::black_box(state);
        };

        let wrapped = super::await_planning_or_deadline(planning, None);

        assert!(
            std::mem::size_of_val(&wrapped) <= 128,
            "deadline wrapper unexpectedly retained the unboxed planning future: {} bytes",
            std::mem::size_of_val(&wrapped)
        );
    }

    #[tokio::test]
    async fn expired_planning_deadline_wins_over_ready_future() {
        let deadline = Instant::now() - Duration::from_millis(1);

        let result =
            super::await_planning_or_deadline(futures::future::ready("completed"), Some(deadline))
                .await;

        assert!(result.is_none());
    }

    #[tokio::test]
    async fn planning_timeout_uses_typed_operation_timeout_status() {
        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver =
            CosmosDriver::new(runtime, DriverOptions::builder(test_account()).build()).unwrap();
        let operation =
            CosmosOperation::read_database(DatabaseReference::from_name(test_account(), "testdb"));
        let diagnostics = driver.new_planning_diagnostics(
            operation.resource_reference().account(),
            operation.db_operation_name(),
        );
        let error = super::planning_timeout_error(Duration::from_secs(1), diagnostics);

        assert_eq!(
            error.status().status_code(),
            azure_core::http::StatusCode::RequestTimeout
        );
        assert_eq!(
            error.status().sub_status(),
            Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT)
        );
        assert!(error.diagnostics().is_some());
    }

    #[tokio::test]
    async fn plan_operation_rejects_unresolved_patch() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");
        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);
        let operation = CosmosOperation::patch_item(crate::models::ItemReference::from_name(
            &container,
            PartitionKey::from("pk1"),
            "doc1",
        ))
        .with_body(
            serde_json::to_vec(&crate::models::PatchInstructions::from(vec![
                crate::models::PatchOperation::increment("/count", 1),
            ]))
            .unwrap(),
        );

        let err = match Box::pin(driver.plan_operation(
            operation,
            &OperationOptions::default(),
            None,
            &PlanOptions::default(),
        ))
        .await
        {
            Ok(_) => panic!("unresolved PATCH must be rejected before planning"),
            Err(err) => err,
        };

        assert_eq!(err.status(), crate::error::status_codes::CLIENT_BAD_REQUEST);
    }

    #[tokio::test]
    async fn resolve_container_by_rid_rejects_non_container_byte_length() {
        // A container RID decodes to exactly 8 bytes. A 4-byte database RID and a
        // 16-byte document RID must both be rejected up front with
        // CLIENT_INVALID_RESOURCE_ID rather than being misrouted into the
        // `colls` segment of a service request.
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");

        for byte_len in [4usize, 16] {
            let rid = crate::models::resource_id::encode_rid(&vec![0u8; byte_len]);
            let err = match driver
                .resolve_container_by_rid(&rid, OperationOptions::default())
                .await
            {
                Ok(_) => panic!("a {byte_len}-byte RID must not resolve as a container"),
                Err(e) => e,
            };
            assert_eq!(
                err.status(),
                crate::error::status_codes::CLIENT_INVALID_RESOURCE_ID,
                "{byte_len}-byte RID should be rejected as invalid"
            );
        }
    }

    #[tokio::test]
    async fn default_operation_options() {
        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        assert!(runtime
            .default_operation_options()
            .throughput_control
            .is_none());
        assert!(runtime
            .default_operation_options()
            .max_failover_retry_count
            .is_none());
        // user_agent is always available with base prefix
        assert!(runtime
            .user_agent()
            .as_str()
            .starts_with("azsdk-rust-cosmos-driver/"));
        assert!(runtime.user_agent().suffix().is_none());
        assert!(runtime.workload_id().is_none());
        assert!(runtime.correlation_id().is_none());
        assert!(runtime.user_agent_suffix().is_none());
    }

    #[tokio::test]
    async fn builder_sets_operation_options() {
        let opts = OperationOptionsBuilder::new()
            .with_max_failover_retry_count(7)
            .build();

        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_default_operation_options(opts)
            .build()
            .await
            .unwrap();

        assert_eq!(
            runtime.default_operation_options().max_failover_retry_count,
            Some(7)
        );
    }

    #[tokio::test]
    async fn builder_sets_identity_fields() {
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_workload_id(WorkloadId::new(25))
            .with_correlation_id(CorrelationId::new("aks-prod-eastus"))
            .with_user_agent_suffix(UserAgentSuffix::try_from("myapp-westus2").unwrap())
            .build()
            .await
            .unwrap();

        // user_agent_suffix takes priority for user agent computation
        assert!(runtime.user_agent().as_str().contains("myapp-westus2"));
        assert_eq!(runtime.user_agent().suffix(), Some("myapp-westus2"));
        assert_eq!(runtime.workload_id().unwrap().value(), 25);
        assert_eq!(
            runtime.correlation_id().unwrap().as_str(),
            "aks-prod-eastus"
        );
        assert_eq!(
            runtime.user_agent_suffix().unwrap().as_str(),
            "myapp-westus2"
        );
    }

    #[tokio::test]
    async fn user_agent_computed_from_suffix() {
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_user_agent_suffix(UserAgentSuffix::try_from("my-suffix").unwrap())
            .build()
            .await
            .unwrap();

        assert!(runtime
            .user_agent()
            .as_str()
            .starts_with("azsdk-rust-cosmos-driver/"));
        assert!(runtime.user_agent().as_str().contains("my-suffix"));
        assert_eq!(runtime.user_agent().suffix(), Some("my-suffix"));
    }

    #[tokio::test]
    async fn user_agent_computed_from_workload_id() {
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_workload_id(WorkloadId::new(42))
            .build()
            .await
            .unwrap();

        assert!(runtime
            .user_agent()
            .as_str()
            .starts_with("azsdk-rust-cosmos-driver/"));
        assert!(runtime.user_agent().as_str().contains("w42"));
    }

    #[tokio::test]
    async fn user_agent_computed_from_correlation_id() {
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_correlation_id(CorrelationId::new("my-correlation"))
            .build()
            .await
            .unwrap();

        assert!(runtime
            .user_agent()
            .as_str()
            .starts_with("azsdk-rust-cosmos-driver/"));
        assert!(runtime.user_agent().as_str().contains("my-correlation"));
    }

    #[tokio::test]
    async fn user_agent_suffix_takes_priority_over_workload_id() {
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_user_agent_suffix(UserAgentSuffix::try_from("suffix").unwrap())
            .with_workload_id(WorkloadId::new(25))
            .with_correlation_id(CorrelationId::new("correlation"))
            .build()
            .await
            .unwrap();

        // suffix should be used, not workload_id or correlation_id
        assert!(runtime.user_agent().as_str().contains("suffix"));
        assert!(!runtime.user_agent().as_str().contains("w25"));
        assert!(!runtime.user_agent().as_str().contains("correlation"));
    }

    #[tokio::test]
    async fn workload_id_takes_priority_over_correlation_id() {
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_workload_id(WorkloadId::new(25))
            .with_correlation_id(CorrelationId::new("correlation"))
            .build()
            .await
            .unwrap();

        // workload_id should be used, not correlation_id
        assert!(runtime.user_agent().as_str().contains("w25"));
        assert!(!runtime.user_agent().as_str().contains("correlation"));
    }

    #[tokio::test]
    async fn effective_correlation_prefers_correlation_id() {
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_correlation_id(CorrelationId::new("correlation"))
            .with_user_agent_suffix(UserAgentSuffix::try_from("suffix").unwrap())
            .build()
            .await
            .unwrap();

        assert_eq!(runtime.effective_correlation(), Some("correlation"));
    }

    #[tokio::test]
    async fn effective_correlation_falls_back_to_suffix() {
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_user_agent_suffix(UserAgentSuffix::try_from("suffix").unwrap())
            .build()
            .await
            .unwrap();

        assert_eq!(runtime.effective_correlation(), Some("suffix"));
    }

    #[tokio::test]
    async fn effective_correlation_none_when_both_unset() {
        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        assert!(runtime.effective_correlation().is_none());
    }

    #[tokio::test]
    async fn runtime_modification() {
        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();

        // Initially none
        assert!(runtime
            .default_operation_options()
            .max_failover_retry_count
            .is_none());

        // Replace runtime options atomically
        let new_opts = OperationOptionsBuilder::new()
            .with_max_failover_retry_count(5)
            .build();
        runtime.set_default_operation_options(new_opts);

        // Now set
        assert_eq!(
            runtime.default_operation_options().max_failover_retry_count,
            Some(5)
        );
    }

    #[tokio::test]
    async fn effective_options_merge_priority() {
        // Build runtime (no operation options at runtime level yet)
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();

        // Driver has no operation options override either
        let driver_options = DriverOptions::builder(test_account()).build();

        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");

        // Operation has DISABLED - should get DISABLED from operation options view
        let op_options = OperationOptionsBuilder::new()
            .with_content_response_on_write(ContentResponseOnWrite::Disabled)
            .build();
        let view = driver.operation_options_view(&op_options);
        assert_eq!(
            view.content_response_on_write(),
            Some(&ContentResponseOnWrite::Disabled)
        );

        // Operation overrides to ENABLED - should get ENABLED
        let op_options = OperationOptionsBuilder::new()
            .with_content_response_on_write(ContentResponseOnWrite::Enabled)
            .build();
        let view = driver.operation_options_view(&op_options);
        assert_eq!(
            view.content_response_on_write(),
            Some(&ContentResponseOnWrite::Enabled)
        );
    }

    #[tokio::test]
    async fn effective_options_falls_back_to_runtime() {
        // Build runtime (env-level operation options are auto-loaded)
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();

        // Driver has no override
        let driver_options = DriverOptions::builder(test_account()).build();

        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");

        // Operation sets ENABLED - should get ENABLED from operation options view
        let op_options = OperationOptionsBuilder::new()
            .with_content_response_on_write(ContentResponseOnWrite::Enabled)
            .build();
        let view = driver.operation_options_view(&op_options);
        assert_eq!(
            view.content_response_on_write(),
            Some(&ContentResponseOnWrite::Enabled)
        );

        // Operation has no override - env has no override - should be None
        let op_options = OperationOptions::default();
        let view = driver.operation_options_view(&op_options);
        assert!(view.content_response_on_write().is_none());
    }

    #[test]
    fn endpoint_for_write_region_uses_service_uri() {
        let account = AccountReference::with_account_key(
            Url::parse("https://myaccount.documents.azure.com:443/").unwrap(),
            "test-key",
        );

        let region = AccountRegion {
            name: Region::new("West US"),
            database_account_endpoint: AccountEndpoint::try_from(
                "https://myaccount-westus.documents.azure.com:443/",
            )
            .unwrap(),
        };

        let endpoint = CosmosDriver::endpoint_for_write_region(&account, Some(&region));
        assert_eq!(
            endpoint.url().host_str(),
            Some("myaccount-westus.documents.azure.com")
        );
        assert_eq!(endpoint.url().port_or_known_default(), Some(443));
    }

    #[test]
    fn endpoint_for_write_region_falls_back_when_none() {
        let account = AccountReference::with_account_key(
            Url::parse("https://myaccount.documents.azure.com:443/").unwrap(),
            "test-key",
        );

        let endpoint = CosmosDriver::endpoint_for_write_region(&account, None);
        assert_eq!(endpoint.url().as_str(), account.endpoint().as_str());
    }

    #[test]
    fn build_account_properties_request_sets_thinclient_discovery_header() {
        let endpoint = AccountEndpoint::try_from("https://test.documents.azure.com:443/").unwrap();
        let user_agent = azure_core::http::headers::HeaderValue::from_static("test-ua");

        let request =
            CosmosDriver::build_account_properties_request(&endpoint, &user_agent, &TEST_CLIENT_ID);

        let opt_in = request
            .headers
            .get_optional_str(&GATEWAY_V2_DISCOVERY_OPT_IN)
            .expect("getDatabaseAccount must send x-ms-cosmos-use-thinclient so the server emits thinClient*Locations");
        assert_eq!(
            opt_in, "true",
            "x-ms-cosmos-use-thinclient must be `true` to enable thin-client discovery"
        );
        assert_eq!(request.method, azure_core::http::Method::Get);
        assert!(request.url.as_str().starts_with(endpoint.url().as_str()));
    }

    #[test]
    fn parse_account_properties_uses_first_writable_and_readable_regions() {
        let payload = br#"{
            "_self": "",
            "id": "test",
            "_rid": "test.documents.azure.com",
            "media": "//media/",
            "addresses": "//addresses/",
            "_dbs": "//dbs/",
            "writableLocations": [
                { "name": "West US 2", "databaseAccountEndpoint": "https://test-westus2.documents.azure.com:443/" },
                { "name": "East US", "databaseAccountEndpoint": "https://test-eastus.documents.azure.com:443/" }
            ],
            "readableLocations": [
                { "name": "West US 2", "databaseAccountEndpoint": "https://test-westus2.documents.azure.com:443/" },
                { "name": " East US ", "databaseAccountEndpoint": "https://test-eastus.documents.azure.com:443/" }
            ],
            "enableMultipleWriteLocations": false,
            "userReplicationPolicy": { "minReplicaSetSize": 3, "maxReplicasetSize": 4 },
            "userConsistencyPolicy": { "defaultConsistencyLevel": "Session" },
            "systemReplicationPolicy": { "minReplicaSetSize": 3, "maxReplicasetSize": 4 },
            "readPolicy": { "primaryReadCoefficient": 1, "secondaryReadCoefficient": 1 },
            "queryEngineConfiguration": "{}"
        }"#;

        let properties = CosmosDriver::parse_account_properties_payload(payload).unwrap();

        assert_eq!(properties.write_region().unwrap().as_str(), "westus2");
        assert_eq!(properties.readable_regions().len(), 2);
        assert_eq!(properties.readable_regions()[0].as_str(), "westus2");
        assert_eq!(properties.readable_regions()[1].as_str(), "eastus");
    }

    #[test]
    fn parse_account_properties_returns_none_when_locations_missing() {
        let payload = br#"{
            "_self": "",
            "id": "test",
            "_rid": "test.documents.azure.com",
            "media": "//media/",
            "addresses": "//addresses/",
            "_dbs": "//dbs/",
            "writableLocations": [],
            "readableLocations": [],
            "enableMultipleWriteLocations": false,
            "userReplicationPolicy": { "minReplicaSetSize": 0, "maxReplicasetSize": 0 },
            "userConsistencyPolicy": { "defaultConsistencyLevel": "Session" },
            "systemReplicationPolicy": { "minReplicaSetSize": 0, "maxReplicasetSize": 0 },
            "readPolicy": { "primaryReadCoefficient": 0, "secondaryReadCoefficient": 0 },
            "queryEngineConfiguration": "{}"
        }"#;

        let properties = CosmosDriver::parse_account_properties_payload(payload).unwrap();

        assert!(properties.write_region().is_none());
        assert!(properties.readable_regions().is_empty());
    }

    #[test]
    #[cfg(feature = "reqwest")]
    fn http2_reason_http11_required_triggers_http11_downgrade() {
        let error = crate::error::CosmosError::builder()
            .with_status(crate::error::status_codes::TRANSPORT_HTTP2_INCOMPATIBLE)
            .with_message("http2 not supported")
            .with_source(h2::Error::from(h2::Reason::HTTP_1_1_REQUIRED))
            .build();

        assert!(CosmosDriver::should_downgrade_http2(
            TransportHttpVersion::Http2,
            &error,
            true,
        ));
    }

    #[test]
    fn connection_error_without_http2_signal_does_not_trigger_downgrade() {
        let error = crate::error::CosmosError::builder()
            .with_status(crate::error::status_codes::TRANSPORT_CONNECTION_FAILED)
            .with_message("connect failed")
            .build();

        assert!(!CosmosDriver::should_downgrade_http2(
            TransportHttpVersion::Http2,
            &error,
            true,
        ));
    }

    #[test]
    fn io_error_without_http2_signal_does_not_trigger_downgrade() {
        let error = crate::error::CosmosError::builder()
            .with_status(crate::error::status_codes::TRANSPORT_IO_FAILED)
            .with_message("socket reset")
            .build();

        assert!(!CosmosDriver::should_downgrade_http2(
            TransportHttpVersion::Http2,
            &error,
            true,
        ));
    }

    #[test]
    fn http11_errors_do_not_trigger_probe_back_to_http2() {
        let error = crate::error::CosmosError::builder()
            .with_status(crate::error::status_codes::TRANSPORT_CONNECTION_FAILED)
            .with_message("connect failed")
            .build();

        assert!(!CosmosDriver::should_downgrade_http2(
            TransportHttpVersion::Http11,
            &error,
            true,
        ));
    }

    #[test]
    fn downgrade_requires_http2_to_be_enabled() {
        let error = crate::error::CosmosError::builder()
            .with_status(crate::error::status_codes::TRANSPORT_CONNECTION_FAILED)
            .with_message("connect failed")
            .build();

        assert!(!CosmosDriver::should_downgrade_http2(
            TransportHttpVersion::Http2,
            &error,
            false,
        ));
    }

    #[test]
    fn alternate_http_version_switches_between_http11_and_http2() {
        assert_eq!(
            CosmosDriver::alternate_http_version(TransportHttpVersion::Http11),
            TransportHttpVersion::Http2
        );
        assert_eq!(
            CosmosDriver::alternate_http_version(TransportHttpVersion::Http2),
            TransportHttpVersion::Http11
        );
    }

    #[test]
    fn build_metadata_transport_for_version_uses_emulator_transport_selection() {
        let connection_pool = ConnectionPoolOptions::builder()
            .with_server_certificate_validation(
                crate::options::ServerCertificateValidation::RequiredUnlessEmulator,
            )
            .build()
            .unwrap();
        let factory = Arc::new(ScriptedFactory::new([
            ResponsePlan::Success,
            ResponsePlan::Success,
        ]));
        let endpoint = AccountEndpoint::try_from("https://localhost:8081/").unwrap();

        let _ = CosmosDriver::build_metadata_transport_for_version(
            &connection_pool,
            factory.clone(),
            TransportHttpVersion::Http11,
            &endpoint,
        )
        .unwrap();

        assert!(factory.configs().iter().any(|config| {
            matches!(config.version_policy, HttpVersionPolicy::Http11Only)
                && config.allow_invalid_cert
        }));
    }

    #[tokio::test]
    async fn connectivity_probe_uses_emulator_certificate_policy() {
        for policy in [
            ServerCertificateValidation::Required,
            ServerCertificateValidation::RequiredUnlessEmulator,
        ] {
            for endpoint in [
                "https://localhost:8081/",
                "https://test.documents.azure.com:443/",
            ] {
                let connection_pool = ConnectionPoolOptions::builder()
                    .with_server_certificate_validation(policy)
                    .with_is_http2_allowed(true)
                    .with_gateway_v2_disabled(false)
                    .build()
                    .unwrap();
                let factory = Arc::new(ScriptedFactory::new([]));
                let runtime = CosmosDriverRuntimeBuilder::new()
                    .with_connection_pool(connection_pool)
                    .with_http_client_factory(factory.clone())
                    .build()
                    .await
                    .unwrap();
                let bootstrap_client_count = factory.configs().len();

                let _driver = CosmosDriver::new(
                    runtime,
                    DriverOptions::builder(signed_test_account(endpoint)).build(),
                )
                .unwrap();

                // Isolate the probe client from the runtime's bootstrap clients.
                let configs = factory.configs();
                let [probe_config] = &configs[bootstrap_client_count..] else {
                    panic!("expected exactly one probe client for {policy:?}, {endpoint}");
                };
                assert_eq!(probe_config.transport_kind, Some(TransportKind::GatewayV2));
                assert_eq!(probe_config.version_policy, HttpVersionPolicy::Http2Only);
                if policy == ServerCertificateValidation::RequiredUnlessEmulator
                    && endpoint == "https://localhost:8081/"
                {
                    assert!(
                        probe_config.allow_invalid_cert,
                        "emulator probe must honor {policy:?}"
                    );
                } else {
                    assert!(
                        !probe_config.allow_invalid_cert,
                        "probe must validate certificates for {policy:?}, {endpoint}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn fetch_initial_account_properties_falls_back_to_http11_for_emulator_accounts() {
        // The bootstrap_metadata_only transport eagerly builds 2 unsharded
        // clients (metadata + dataplane) during runtime construction.
        // The emulator probe then lazily builds a sharded client for the
        // insecure emulator transport, and the HTTP/1.1 fallback builds
        // additional clients.
        let factory = Arc::new(ScriptedFactory::new([
            ResponsePlan::Success,           // bootstrap metadata (eager, unused)
            ResponsePlan::Success,           // bootstrap dataplane (eager, unused)
            ResponsePlan::Http2Incompatible, // emulator insecure transport shard
            ResponsePlan::Success,           // fallback HTTP/1.1 metadata
            ResponsePlan::Success,           // fallback HTTP/1.1 dataplane
            ResponsePlan::Success,           // fallback emulator insecure metadata
        ]));
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_connection_pool(
                ConnectionPoolOptions::builder()
                    .with_server_certificate_validation(
                        crate::options::ServerCertificateValidation::RequiredUnlessEmulator,
                    )
                    .build()
                    .unwrap(),
            )
            .with_http_client_factory(factory.clone())
            .build()
            .await
            .unwrap();
        let account = signed_test_account("https://localhost:8081/");

        let (version, properties) = CosmosDriver::fetch_initial_account_properties(
            &runtime,
            runtime.http_client_factory(),
            &account,
            &TEST_CLIENT_ID,
            false,
        )
        .await
        .unwrap();

        assert_eq!(version, TransportHttpVersion::Http11);
        assert_eq!(properties.write_region().unwrap().as_str(), "westus2");
        assert!(factory.configs().iter().any(|config| {
            matches!(config.version_policy, HttpVersionPolicy::Http11Only)
                && config.allow_invalid_cert
        }));
    }

    #[tokio::test]
    async fn refresh_account_properties_restores_http2_after_http11_success() {
        let factory = Arc::new(ScriptedFactory::new([ResponsePlan::Success]));
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_http_client_factory(factory)
            .build()
            .await
            .unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let current_transport = Arc::new(
            CosmosTransport::with_factory(
                runtime.connection_pool().clone(),
                Arc::clone(runtime.http_client_factory()),
                TransportHttpVersion::Http11,
            )
            .unwrap(),
        );
        let transport_holder = Arc::new(ArcSwap::from(current_transport));

        let properties = CosmosDriver::refresh_account_properties(
            &runtime,
            runtime.http_client_factory(),
            &account,
            &transport_holder,
            runtime.user_agent(),
            &TEST_CLIENT_ID,
            None,
            false,
            None,
        )
        .await
        .unwrap();

        assert_eq!(properties.write_region().unwrap().as_str(), "westus2");
        assert_eq!(
            transport_holder.load().negotiated_version(),
            TransportHttpVersion::Http2
        );
    }

    #[tokio::test]
    async fn refresh_account_properties_keeps_http11_when_http2_reprobe_fails() {
        let factory = Arc::new(ScriptedFactory::new([
            ResponsePlan::Http2Incompatible,
            ResponsePlan::Success,
            ResponsePlan::Success,
            ResponsePlan::Success,
        ]));
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_http_client_factory(factory)
            .build()
            .await
            .unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let current_transport = Arc::new(
            CosmosTransport::with_factory(
                runtime.connection_pool().clone(),
                Arc::clone(runtime.http_client_factory()),
                TransportHttpVersion::Http11,
            )
            .unwrap(),
        );
        let transport_holder = Arc::new(ArcSwap::from(current_transport));

        let properties = CosmosDriver::refresh_account_properties(
            &runtime,
            runtime.http_client_factory(),
            &account,
            &transport_holder,
            runtime.user_agent(),
            &TEST_CLIENT_ID,
            None,
            false,
            None,
        )
        .await
        .unwrap();

        assert_eq!(properties.write_region().unwrap().as_str(), "westus2");
        assert_eq!(
            transport_holder.load().negotiated_version(),
            TransportHttpVersion::Http11
        );
    }

    #[tokio::test]
    async fn refresh_account_properties_downgrades_to_http11_after_http2_incompatibility() {
        let factory = Arc::new(ScriptedFactory::new([
            ResponsePlan::Success,
            ResponsePlan::Success,
            ResponsePlan::Http2Incompatible,
            ResponsePlan::Success,
            ResponsePlan::Success,
        ]));
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_http_client_factory(factory)
            .build()
            .await
            .unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let current_transport = Arc::new(
            CosmosTransport::with_factory(
                runtime.connection_pool().clone(),
                Arc::clone(runtime.http_client_factory()),
                TransportHttpVersion::Http2,
            )
            .unwrap(),
        );
        let transport_holder = Arc::new(ArcSwap::from(current_transport));

        let properties = CosmosDriver::refresh_account_properties(
            &runtime,
            runtime.http_client_factory(),
            &account,
            &transport_holder,
            runtime.user_agent(),
            &TEST_CLIENT_ID,
            None,
            false,
            None,
        )
        .await
        .unwrap();

        assert_eq!(properties.write_region().unwrap().as_str(), "westus2");
        assert_eq!(
            transport_holder.load().negotiated_version(),
            TransportHttpVersion::Http11
        );
    }

    /// Compile-time assertion that functions are send.
    ///
    /// This function is never called; it only needs to compile.
    #[allow(dead_code, unreachable_code, unused_variables)]
    fn _assert_functions_are_send() {
        fn assert_send<T: Send>(_: T) {}
        let driver: &CosmosDriver = todo!();
        assert_send(driver.execute_operation(todo!(), todo!()));
        assert_send(driver.execute_singleton_operation(todo!(), todo!()));
        assert_send(driver.execute_plan(todo!(), todo!(), todo!()));
        assert_send(driver.plan_operation(todo!(), todo!(), todo!(), todo!()));
    }

    #[tokio::test]
    async fn operation_futures_stay_within_size_budget() {
        fn assert_size<T>(value: &T, budget: usize, name: &str) {
            let actual = std::mem::size_of_val(value);
            assert!(
                actual <= budget,
                "{name} future is {actual} bytes, exceeding the {budget}-byte budget"
            );
        }

        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let driver = CosmosDriver::new(runtime, DriverOptions::builder(account).build()).unwrap();
        driver.initialized.store(true, Ordering::Release);
        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);
        let operation = CosmosOperation::read_item(crate::models::ItemReference::from_name(
            &container,
            PartitionKey::from("pk1"),
            "doc1",
        ));
        let operation_options = OperationOptions::default();
        let plan_options = PlanOptions::default();

        let plan_future = driver.plan_operation(operation, &operation_options, None, &plan_options);
        assert_size(&plan_future, 1024, "plan_operation");
        let mut plan = plan_future.await.unwrap();

        let execute_future =
            driver.execute_plan(&mut plan, Some(container), OperationOptions::default());
        assert_size(&execute_future, 512, "execute_plan");
    }

    // Account properties with two readable locations for regional fallback tests.
    const MULTI_REGION_ACCOUNT_PROPERTIES: &str = r#"{
        "_self": "",
        "id": "test",
        "_rid": "test.documents.azure.com",
        "media": "//media/",
        "addresses": "//addresses/",
        "_dbs": "//dbs/",
        "writableLocations": [
            { "name": "West US 2", "databaseAccountEndpoint": "https://test-westus2.documents.azure.com:443/" }
        ],
        "readableLocations": [
            { "name": "West US 2", "databaseAccountEndpoint": "https://test-westus2.documents.azure.com:443/" },
            { "name": "East US", "databaseAccountEndpoint": "https://test-eastus.documents.azure.com:443/" }
        ],
        "enableMultipleWriteLocations": false,
        "userReplicationPolicy": { "minReplicaSetSize": 3, "maxReplicasetSize": 4 },
        "userConsistencyPolicy": { "defaultConsistencyLevel": "Session" },
        "systemReplicationPolicy": { "minReplicaSetSize": 3, "maxReplicasetSize": 4 },
        "readPolicy": { "primaryReadCoefficient": 1, "secondaryReadCoefficient": 1 },
        "queryEngineConfiguration": "{}"
    }"#;

    fn multi_region_previous_props() -> Arc<CachedAccountProperties> {
        Arc::new(serde_json::from_str(MULTI_REGION_ACCOUNT_PROPERTIES).unwrap())
    }

    #[test]
    fn logical_partition_override_keeps_physical_identity_internal() {
        let pk = PartitionKey::from("pk");
        let overrides = request_target_overrides(
            RequestTarget::logical_partition_key_with_parents(
                pk.clone(),
                "7".to_string(),
                vec!["6".to_string()],
            ),
            None,
        );

        assert_eq!(overrides.partition_key.as_ref(), Some(&pk));
        assert_eq!(
            overrides.resolved_partition_key_range_id.as_deref(),
            Some("7")
        );
        assert_eq!(
            overrides.resolved_partition_key_range_parents,
            vec!["6".to_string()]
        );
        assert_eq!(overrides.partition_key_range_id, None);
        assert_eq!(overrides.effective_partition_key_range_id(), Some("7"));
    }

    #[test]
    fn effective_partition_key_range_override_sets_feed_range() -> crate::error::Result<()> {
        let range = crate::models::FeedRange::new(
            EffectivePartitionKey::try_from("10")?,
            EffectivePartitionKey::try_from("20")?,
        )?;
        let pkrange = crate::models::FeedRange::new(
            EffectivePartitionKey::try_from("00")?,
            EffectivePartitionKey::try_from("40")?,
        )?;
        let overrides = request_target_overrides(
            RequestTarget::effective_partition_key_range_with_parents(
                range.clone(),
                "merged".to_string(),
                vec!["parent".to_string()],
                pkrange.clone(),
            ),
            Some("ct".to_string()),
        );

        assert_eq!(overrides.partition_key_range_id.as_deref(), Some("merged"));
        assert_eq!(overrides.continuation.as_deref(), Some("ct"));
        assert_eq!(overrides.feed_range, Some(range));
        assert_eq!(overrides.pkrange_bounds, Some(pkrange));
        assert_eq!(
            overrides.resolved_partition_key_range_parents.as_slice(),
            &["parent".to_string()]
        );
        Ok(())
    }

    #[test]
    fn effective_partition_key_range_override_omits_feed_range_when_full_pkrange(
    ) -> crate::error::Result<()> {
        // Full physical ranges need no additional filter, but retain thin-client routing bounds.
        let range = crate::models::FeedRange::new(
            EffectivePartitionKey::try_from("10")?,
            EffectivePartitionKey::try_from("20")?,
        )?;
        let overrides = request_target_overrides(
            RequestTarget::effective_partition_key_range(
                range.clone(),
                "pkrange".to_string(),
                range.clone(),
            ),
            None,
        );

        assert_eq!(overrides.partition_key_range_id.as_deref(), Some("pkrange"));
        assert_eq!(overrides.feed_range, None);
        assert_eq!(overrides.pkrange_bounds, Some(range));
        Ok(())
    }

    #[test]
    fn effective_partition_key_range_override_uses_only_range_routing() -> crate::error::Result<()>
    {
        let range = crate::models::FeedRange::new(
            EffectivePartitionKey::try_from("10")?,
            EffectivePartitionKey::try_from("20")?,
        )?;
        let overrides = request_target_overrides(
            RequestTarget::effective_partition_key_range(
                range.clone(),
                "pkrange".to_string(),
                range.clone(),
            ),
            None,
        );

        assert_eq!(overrides.partition_key, None);
        assert_eq!(overrides.partition_key_range_id.as_deref(), Some("pkrange"));
        assert_eq!(overrides.feed_range, None);
        assert_eq!(overrides.pkrange_bounds, Some(range));
        Ok(())
    }

    #[tokio::test]
    async fn refresh_falls_back_to_regional_endpoints_when_primary_fails() {
        // Primary metadata request fails (connection error), then the
        // regional fallback succeeds on the first regional endpoint.
        let factory = Arc::new(ScriptedFactory::new([
            ResponsePlan::ConnectionError, // primary metadata
            ResponsePlan::ConnectionError, // handle_refresh_failure re-probe
            ResponsePlan::Success,         // regional endpoint succeeds
        ]));
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_http_client_factory(factory)
            .build()
            .await
            .unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let current_transport = Arc::new(
            CosmosTransport::with_factory(
                runtime.connection_pool().clone(),
                Arc::clone(runtime.http_client_factory()),
                TransportHttpVersion::Http2,
            )
            .unwrap(),
        );
        let transport_holder = Arc::new(ArcSwap::from(current_transport));

        let result = CosmosDriver::refresh_account_properties(
            &runtime,
            runtime.http_client_factory(),
            &account,
            &transport_holder,
            runtime.user_agent(),
            &TEST_CLIENT_ID,
            Some(multi_region_previous_props()),
            false,
            None,
        )
        .await;

        assert!(
            result.is_ok(),
            "should succeed via regional fallback: {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn refresh_returns_primary_error_when_all_endpoints_fail() {
        // Primary and all regional endpoints fail. Use enough ConnectionError
        // plans to cover bootstrap transport creation + all retry attempts.
        let factory = Arc::new(ScriptedFactory::new(std::iter::repeat_n(
            ResponsePlan::ConnectionError,
            20,
        )));
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_http_client_factory(factory)
            .build()
            .await
            .unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let current_transport = Arc::new(
            CosmosTransport::with_factory(
                runtime.connection_pool().clone(),
                Arc::clone(runtime.http_client_factory()),
                TransportHttpVersion::Http2,
            )
            .unwrap(),
        );
        let transport_holder = Arc::new(ArcSwap::from(current_transport));

        let result = CosmosDriver::refresh_account_properties(
            &runtime,
            runtime.http_client_factory(),
            &account,
            &transport_holder,
            runtime.user_agent(),
            &TEST_CLIENT_ID,
            Some(multi_region_previous_props()),
            false,
            None,
        )
        .await;

        assert!(result.is_err(), "should fail when all endpoints exhausted");
    }

    #[tokio::test]
    async fn refresh_skips_regional_fallback_without_previous_props() {
        // Primary fails and no previous properties — should return error immediately.
        let factory = Arc::new(ScriptedFactory::new(std::iter::repeat_n(
            ResponsePlan::ConnectionError,
            20,
        )));
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_http_client_factory(factory)
            .build()
            .await
            .unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let current_transport = Arc::new(
            CosmosTransport::with_factory(
                runtime.connection_pool().clone(),
                Arc::clone(runtime.http_client_factory()),
                TransportHttpVersion::Http2,
            )
            .unwrap(),
        );
        let transport_holder = Arc::new(ArcSwap::from(current_transport));

        let result = CosmosDriver::refresh_account_properties(
            &runtime,
            runtime.http_client_factory(),
            &account,
            &transport_holder,
            runtime.user_agent(),
            &TEST_CLIENT_ID,
            None,
            false,
            None,
        )
        .await;

        assert!(result.is_err(), "should fail without previous props");
    }

    /// Regression: 503 with a Cosmos error envelope must surface as upstream HTTP status,
    /// not relabeled as `SERIALIZATION_RESPONSE_BODY_INVALID` ("missing field `_self`").
    #[tokio::test]
    async fn fetch_account_properties_surfaces_5xx_body_as_status_error() {
        let client = scripted_client(ResponsePlan::ServiceUnavailable503);
        let transport =
            crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);

        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let user_agent = azure_core::http::headers::HeaderValue::from("cosmos-driver-test/0.0.0");
        let client_id =
            azure_core::http::headers::HeaderValue::from("00000000-0000-4000-8000-000000000000");

        let err = CosmosDriver::fetch_account_properties_with_transport(
            &runtime,
            &transport,
            &account,
            None,
            &user_agent,
            &client_id,
            false,
            None,
        )
        .await
        .expect_err(
            "503 ServiceUnavailable response with a non-empty JSON envelope must surface as an error",
        );

        let status = err.status();
        let rendered = format!("{err:?}");

        assert_ne!(
            status,
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID,
            "5xx body must NOT be reported as a deserialization failure; \
             expected an upstream-status error (e.g. 503 ServiceUnavailable). \
             Got status={status:?} err={rendered}"
        );
        assert!(
            !rendered.contains("missing field `_self`"),
            "the user-visible error must not leak the internal \
             `missing field \\`_self\\`` serde detail. Got: {rendered}"
        );
        assert_eq!(
            u16::from(status.status_code()),
            503,
            "the surfaced error should reflect the upstream HTTP 503 status. \
             Got status={status:?} err={rendered}"
        );
        assert_eq!(
            status.sub_status(),
            None,
            "no x-ms-substatus header should remain None, not Some(0). Got: {status:?}"
        );
        let diag = err.diagnostics().expect(
            "Wire-attached diagnostics must be present once the metadata fetch is enveloped",
        );
        assert_eq!(
            diag.requests().len(),
            1,
            "single bootstrap request must produce exactly one request record. Got: {diag:?}"
        );
        let req = &diag.requests()[0];
        assert_eq!(
            u16::from(req.status().status_code()),
            503,
            "request diagnostics must echo the upstream HTTP 503. Got: {req:?}"
        );
        assert!(
            req.endpoint().contains("test.documents.azure.com"),
            "request diagnostics must record the regional endpoint contacted. Got: {req:?}"
        );
        assert!(
            err.response().is_some(),
            "with_response_parts + with_diagnostics must promote the error to Wire, exposing response(). Got: {err:?}"
        );
    }

    #[tokio::test]
    async fn operation_account_refresh_retains_admitted_throttle_policy() {
        #[derive(Debug, Default)]
        struct RecoveryClient {
            operation_calls: std::sync::atomic::AtomicUsize,
            refresh_calls: Mutex<std::collections::HashMap<String, usize>>,
        }

        #[async_trait]
        impl TransportClient for RecoveryClient {
            async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
                let mut headers = Headers::new();
                if request.url.path() == "/dbs/db" {
                    if self.operation_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        headers.insert(
                            azure_core::http::headers::HeaderName::from_static("x-ms-substatus"),
                            azure_core::http::headers::HeaderValue::from_static("1008"),
                        );
                        return Ok(HttpResponse {
                            status: 403,
                            headers,
                            body: Vec::new(),
                        });
                    }
                    return Ok(HttpResponse {
                        status: 200,
                        headers,
                        body: b"{}".to_vec(),
                    });
                }
                if request.url.path() == "/" && self.operation_calls.load(Ordering::SeqCst) > 0 {
                    *self
                        .refresh_calls
                        .lock()
                        .unwrap()
                        .entry(request.url.host_str().unwrap().to_owned())
                        .or_default() += 1;
                    headers.insert(
                        azure_core::http::headers::HeaderName::from_static("x-ms-retry-after-ms"),
                        azure_core::http::headers::HeaderValue::from_static("1"),
                    );
                    return Ok(HttpResponse {
                        status: 429,
                        headers,
                        body: Vec::new(),
                    });
                }
                Ok(HttpResponse {
                    status: 200,
                    headers,
                    body: ACCOUNT_PROPERTIES_PAYLOAD.as_bytes().to_vec(),
                })
            }
        }
        #[derive(Debug)]
        struct RecoveryFactory(Arc<RecoveryClient>);
        impl HttpClientFactory for RecoveryFactory {
            fn build(
                &self,
                _: &ConnectionPoolOptions,
                _: HttpClientConfig,
            ) -> crate::error::Result<Arc<dyn TransportClient>> {
                Ok(self.0.clone())
            }
        }

        let client = Arc::new(RecoveryClient::default());
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_http_client_factory(Arc::new(RecoveryFactory(Arc::clone(&client))))
            .with_connection_pool(
                ConnectionPoolOptions::builder()
                    .with_is_http2_allowed(false)
                    .build()
                    .unwrap(),
            )
            .with_default_operation_options(
                OperationOptionsBuilder::new()
                    .with_throttling_retry_options(
                        ThrottlingRetryOptionsBuilder::new()
                            .with_max_retry_count(0)
                            .build(),
                    )
                    .build(),
            )
            .build()
            .await
            .unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let driver = runtime
            .create_driver(DriverOptions::builder(account.clone()).build())
            .await
            .unwrap();
        let admitted = OperationOptions {
            hedging_enabled: Some(false),
            ..Default::default()
        }
        .with_resolution_snapshot(
            Arc::clone(runtime.env_override_operation_options()),
            Arc::clone(runtime.env_operation_options()),
            runtime.default_operation_options(),
            Arc::clone(driver.options.operation_options()),
        );
        runtime.set_default_operation_options(
            OperationOptionsBuilder::new()
                .with_throttling_retry_options(
                    ThrottlingRetryOptionsBuilder::new()
                        .with_max_retry_count(9)
                        .build(),
                )
                .build(),
        );
        let response = driver
            .execute_singleton_operation(
                CosmosOperation::read_database(DatabaseReference::from_name(account, "db")),
                admitted,
            )
            .await
            .unwrap();
        assert!(response.status().is_success());
        assert_eq!(client.operation_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            *client.refresh_calls.lock().unwrap(),
            std::collections::HashMap::from([
                ("test.documents.azure.com".to_owned(), 1),
                ("test-westus2.documents.azure.com".to_owned(), 1),
            ]),
            "both primary and regional refreshes must preserve the admitted zero-retry policy"
        );
    }

    #[tokio::test]
    async fn fetch_account_properties_retries_on_throttle_then_succeeds() {
        // Returns 429 (with x-ms-retry-after-ms) on the first attempt, then 200.
        // Bootstrap must retry the throttle instead of surfacing it.
        #[derive(Debug)]
        struct ThrottleThenSucceedClient {
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }

        #[async_trait]
        impl TransportClient for ThrottleThenSucceedClient {
            async fn send(&self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    let mut headers = Headers::new();
                    headers.insert(
                        azure_core::http::headers::HeaderName::from_static("x-ms-retry-after-ms"),
                        azure_core::http::headers::HeaderValue::from_static("1"),
                    );
                    Ok(HttpResponse {
                        status: 429,
                        headers,
                        body: Vec::new(),
                    })
                } else {
                    Ok(HttpResponse {
                        status: 200,
                        headers: Headers::new(),
                        body: ACCOUNT_PROPERTIES_PAYLOAD.as_bytes().to_vec(),
                    })
                }
            }
        }

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let client: Arc<dyn TransportClient> = Arc::new(ThrottleThenSucceedClient {
            calls: Arc::clone(&calls),
        });
        let transport =
            crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);

        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let user_agent = azure_core::http::headers::HeaderValue::from("cosmos-driver-test/0.0.0");

        CosmosDriver::fetch_account_properties_with_transport(
            &runtime,
            &transport,
            &account,
            None,
            &user_agent,
            &TEST_CLIENT_ID,
            false,
            None,
        )
        .await
        .expect("bootstrap must retry the 429 and then succeed");

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "expected one throttled attempt followed by one successful retry"
        );
    }

    #[tokio::test]
    async fn fetch_account_properties_honors_disabled_throttle_retries() {
        // A caller-configured `max_retry_count = 0` disables throttle retries.
        // The bootstrap probe must honor it the same way normal metadata
        // operations do: surface the 429 after a single wire attempt instead of
        // falling back to the nine-retry metadata default.
        #[derive(Debug)]
        struct AlwaysThrottleClient {
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }

        #[async_trait]
        impl TransportClient for AlwaysThrottleClient {
            async fn send(&self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut headers = Headers::new();
                headers.insert(
                    azure_core::http::headers::HeaderName::from_static("x-ms-retry-after-ms"),
                    azure_core::http::headers::HeaderValue::from_static("1"),
                );
                Ok(HttpResponse {
                    status: 429,
                    headers,
                    body: Vec::new(),
                })
            }
        }

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let client: Arc<dyn TransportClient> = Arc::new(AlwaysThrottleClient {
            calls: Arc::clone(&calls),
        });
        let transport =
            crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);

        let opts = OperationOptionsBuilder::new()
            .with_throttling_retry_options(
                ThrottlingRetryOptionsBuilder::new()
                    .with_max_retry_count(0)
                    .build(),
            )
            .build();
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_default_operation_options(opts)
            .build()
            .await
            .unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let user_agent = azure_core::http::headers::HeaderValue::from("cosmos-driver-test/0.0.0");

        let err = CosmosDriver::fetch_account_properties_with_transport(
            &runtime,
            &transport,
            &account,
            None,
            &user_agent,
            &TEST_CLIENT_ID,
            false,
            None,
        )
        .await
        .expect_err("disabled throttle retries must surface the 429");
        assert!(
            err.status().is_throttled(),
            "expected the 429 to propagate, got {err:?}"
        );

        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "max_retry_count = 0 must yield exactly one wire attempt (no retries)"
        );
    }

    // Coverage for the other non-2xx shapes the status-gating fix must handle: AAD 401
    // envelopes, plain-text proxy bodies, empty bodies, oversize bodies, and 2xx schema mismatches.

    /// Minimal `TransportClient` returning one canned `(status, body)`.
    /// Lets each coverage-gap test declare its exact wire response without growing `ResponsePlan`.
    #[derive(Debug)]
    struct RawResponseClient {
        status: u16,
        body: Vec<u8>,
    }

    #[async_trait]
    impl TransportClient for RawResponseClient {
        async fn send(&self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Ok(HttpResponse {
                status: self.status,
                headers: Headers::new(),
                body: self.body.clone(),
            })
        }
    }

    fn raw_response_client(status: u16, body: Vec<u8>) -> Arc<dyn TransportClient> {
        let client: Box<dyn TransportClient> = Box::new(RawResponseClient { status, body });
        Arc::from(client)
    }

    #[derive(Debug)]
    struct SequenceClient {
        plans: Mutex<VecDeque<ResponsePlan>>,
    }

    impl SequenceClient {
        fn new(plans: impl IntoIterator<Item = ResponsePlan>) -> Self {
            Self {
                plans: Mutex::new(plans.into_iter().collect()),
            }
        }
    }

    #[async_trait]
    impl TransportClient for SequenceClient {
        async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            let plan = self
                .plans
                .lock()
                .expect("plan lock poisoned")
                .pop_front()
                .unwrap_or(ResponsePlan::Success);

            ScriptedClient { plan }.send(request).await
        }
    }

    fn sequence_client(plans: impl IntoIterator<Item = ResponsePlan>) -> Arc<dyn TransportClient> {
        let client: Box<dyn TransportClient> = Box::new(SequenceClient::new(plans));
        Arc::from(client)
    }

    async fn drive_fetch_with(
        status: u16,
        body: Vec<u8>,
    ) -> std::result::Result<crate::driver::cache::AccountProperties, crate::error::CosmosError>
    {
        let client = raw_response_client(status, body);
        let transport =
            crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);

        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let user_agent = azure_core::http::headers::HeaderValue::from("cosmos-driver-test/0.0.0");

        CosmosDriver::fetch_account_properties_with_transport(
            &runtime,
            &transport,
            &account,
            None,
            &user_agent,
            &TEST_CLIENT_ID,
            false,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn fetch_account_properties_retries_not_sent_connectivity_failures() {
        let client = sequence_client([
            ResponsePlan::ConnectionError,
            ResponsePlan::ConnectionError,
            ResponsePlan::Success,
        ]);
        let transport =
            crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);

        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let user_agent = azure_core::http::headers::HeaderValue::from("cosmos-driver-test/0.0.0");

        let properties = CosmosDriver::fetch_account_properties_with_transport(
            &runtime,
            &transport,
            &account,
            None,
            &user_agent,
            &TEST_CLIENT_ID,
            false,
            None,
        )
        .await
        .expect("not-sent connectivity failures should be retried");

        assert_eq!(properties.write_region().unwrap().as_str(), "westus2");
    }

    #[tokio::test]
    async fn fetch_account_properties_records_retried_connectivity_attempts() {
        let client = sequence_client([
            ResponsePlan::ConnectionError,
            ResponsePlan::ConnectionError,
            ResponsePlan::ConnectionError,
        ]);
        let transport =
            crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);

        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let user_agent = azure_core::http::headers::HeaderValue::from("cosmos-driver-test/0.0.0");

        let error = CosmosDriver::fetch_account_properties_with_transport(
            &runtime,
            &transport,
            &account,
            None,
            &user_agent,
            &TEST_CLIENT_ID,
            false,
            None,
        )
        .await
        .expect_err("connectivity failures should surface after retry budget exhaustion");

        let diagnostics = error.diagnostics().expect("error should carry diagnostics");
        let requests = diagnostics.requests();
        assert_eq!(
            requests.len(),
            3,
            "initial attempt plus two retries should each have diagnostics: {diagnostics:?}"
        );
        assert_eq!(requests[0].execution_context(), ExecutionContext::Initial);
        assert_eq!(
            requests[1].execution_context(),
            ExecutionContext::TransportRetry
        );
        assert_eq!(
            requests[2].execution_context(),
            ExecutionContext::TransportRetry
        );
        assert!(requests.iter().all(|request| {
            request.request_sent() == crate::diagnostics::RequestSentStatus::NotSent
        }));
    }

    #[tokio::test]
    async fn fetch_account_properties_retries_ambiguous_io_failures() {
        for request_sent in [RequestSentStatus::Unknown, RequestSentStatus::Sent] {
            let client = sequence_client([
                ResponsePlan::IoError(request_sent),
                ResponsePlan::IoError(request_sent),
                ResponsePlan::Success,
            ]);
            let transport =
                crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);
            let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
            let account = signed_test_account("https://test.documents.azure.com:443/");
            let user_agent = HeaderValue::from("cosmos-driver-test/0.0.0");
            let properties = CosmosDriver::fetch_account_properties_with_transport(
                &runtime,
                &transport,
                &account,
                None,
                &user_agent,
                &TEST_CLIENT_ID,
                false,
                None,
            )
            .await
            .expect("account GET can retry an ambiguous I/O failure");
            assert_eq!(properties.write_region().unwrap().as_str(), "westus2");
        }
    }

    #[tokio::test]
    async fn fetch_account_properties_bounds_ambiguous_io_retries() {
        let client = sequence_client([
            ResponsePlan::IoError(RequestSentStatus::Unknown),
            ResponsePlan::IoError(RequestSentStatus::Unknown),
            ResponsePlan::IoError(RequestSentStatus::Unknown),
        ]);
        let transport =
            crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);
        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let error = CosmosDriver::fetch_account_properties_with_transport(
            &runtime,
            &transport,
            &account,
            None,
            &HeaderValue::from("cosmos-driver-test/0.0.0"),
            &TEST_CLIENT_ID,
            false,
            None,
        )
        .await
        .expect_err("the third I/O failure must exhaust the retry budget");
        assert_eq!(
            error.status(),
            crate::error::status_codes::TRANSPORT_IO_FAILED
        );
        let diagnostics = error.diagnostics().unwrap();
        let requests = diagnostics.requests();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].execution_context(), ExecutionContext::Initial);
        assert!(requests[1..]
            .iter()
            .all(|request| request.execution_context() == ExecutionContext::TransportRetry));
        assert!(requests
            .iter()
            .all(|request| request.request_sent() == RequestSentStatus::Unknown));
    }

    #[test]
    fn account_discovery_does_not_retry_configuration_or_authentication_errors() {
        for status in [
            crate::error::status_codes::CLIENT_GENERATED_401,
            crate::error::status_codes::CLIENT_HTTP_CLIENT_CONSTRUCTION_FAILED,
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID,
        ] {
            let error = crate::error::CosmosError::builder()
                .with_status(status)
                .with_message("non-connectivity failure")
                .build();
            assert!(!should_retry_account_properties_connectivity_error(
                &error, 0
            ));
        }
    }

    #[tokio::test]
    async fn fetch_account_properties_does_not_retry_wire_failures() {
        let err = drive_fetch_with(
            503,
            br#"{"code":"ServiceUnavailable","message":"server busy"}"#.to_vec(),
        )
        .await
        .expect_err("wire 503 should not use connectivity retries");

        let diagnostics = err.diagnostics().expect("error should carry diagnostics");
        assert_eq!(diagnostics.requests().len(), 1);
        assert_eq!(u16::from(err.status().status_code()), 503);
    }

    /// `TransportClient` whose `send` always fails at the connection level
    /// (no wire response), modeling a firewall-blocked / unreachable endpoint.
    #[derive(Debug)]
    struct UnreachableClient;

    #[async_trait]
    impl TransportClient for UnreachableClient {
        async fn send(&self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
            Err(TransportError::new(
                crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::TRANSPORT_GENERATED_503)
                    .with_message("injected connection failure")
                    .build(),
                RequestSentStatus::NotSent,
            ))
        }
    }

    fn unreachable_client() -> Arc<dyn TransportClient> {
        let client: Box<dyn TransportClient> = Box::new(UnreachableClient);
        Arc::from(client)
    }

    async fn drive_probe_with(status: u16) -> bool {
        let client = raw_response_client(status, Vec::new());
        let transport =
            crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);

        let account = signed_test_account("https://test.documents.azure.com:443/");
        let user_agent = azure_core::http::headers::HeaderValue::from("cosmos-driver-test/0.0.0");

        probe_endpoint_connectivity(&transport, &account, &user_agent, &TEST_CLIENT_ID).await
    }

    async fn drive_probe_unreachable() -> bool {
        let client = unreachable_client();
        let transport =
            crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);

        let account = signed_test_account("https://test.documents.azure.com:443/");
        let user_agent = azure_core::http::headers::HeaderValue::from("cosmos-driver-test/0.0.0");

        probe_endpoint_connectivity(&transport, &account, &user_agent, &TEST_CLIENT_ID).await
    }

    /// The endpoint probe gates failback on *connectivity*, not on the account
    /// read succeeding. Any wire response — including a non-2xx envelope
    /// (401/403/429/503) — proves the endpoint is reachable and should fail
    /// back, while a connection-level failure with no response keeps it out of
    /// rotation. Regression guard for issue #4597.
    #[tokio::test]
    async fn probe_treats_wire_response_as_reachable_and_transport_error_as_unreachable() {
        // Happy path: a 2xx `/probe` response is reachable.
        assert!(
            drive_probe_with(200).await,
            "a 2xx /probe response must classify as reachable"
        );

        // Non-2xx wire responses still prove connectivity → reachable.
        for status in [401u16, 403, 429, 503] {
            assert!(
                drive_probe_with(status).await,
                "HTTP {status} is a wire response and must classify as reachable \
                 (failback), not unreachable"
            );
        }

        // A connection-level failure (no wire response) → unreachable.
        assert!(
            !drive_probe_unreachable().await,
            "a transport error with no wire response must classify as unreachable"
        );
    }

    /// AAD 401 envelope on GET / (RBAC race / token expiry / IMDS hiccup) must surface
    /// upstream HTTP 401, not the synthetic `SERIALIZATION_RESPONSE_BODY_INVALID`.
    #[tokio::test]
    async fn fetch_account_properties_surfaces_aad_401_envelope() {
        let body =
            br#"{"code":"Unauthorized","message":"The input authorization token can't serve the request."}"#
                .to_vec();
        let err = drive_fetch_with(401, body)
            .await
            .expect_err("401 must surface as an error");

        let status = err.status();
        let rendered = format!("{err:?}");

        assert_ne!(
            status,
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID,
            "401 AAD envelope must not be relabeled as a serde failure. Got: {rendered}"
        );
        assert_eq!(
            u16::from(status.status_code()),
            401,
            "expected the upstream HTTP 401 to be preserved. Got status={status:?} err={rendered}"
        );
        assert!(
            !rendered.contains("missing field `_self`"),
            "must not leak the internal serde `missing field _self` detail. Got: {rendered}"
        );
    }

    /// Plain-text non-2xx body (proxy / LB / fault injector) must surface upstream HTTP status,
    /// not the opaque "expected value at line 1 column 1" serde error. The body must be
    /// reachable verbatim via `wire_payload()` for upstream-log correlation (the message
    /// itself no longer embeds it now that diagnostics are wired in).
    #[tokio::test]
    async fn fetch_account_properties_surfaces_plain_text_non_2xx_body() {
        let err = drive_fetch_with(502, b"Bad Gateway - injected upstream proxy fault".to_vec())
            .await
            .expect_err("502 must surface as an error");

        let status = err.status();
        let rendered = format!("{err:?}");

        assert_ne!(
            status,
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID,
            "plain-text non-2xx body must not be relabeled as a serde failure. Got: {rendered}"
        );
        assert_eq!(
            u16::from(status.status_code()),
            502,
            "expected upstream HTTP 502 to be preserved. Got status={status:?} err={rendered}"
        );
        let payload = err
            .wire_payload()
            .expect("non-2xx must attach the upstream wire payload for correlation");
        let body_text = match payload.body() {
            crate::models::ResponseBody::Bytes(b) => std::str::from_utf8(b).unwrap_or_default(),
            _ => "",
        };
        assert!(
            body_text.contains("Bad Gateway"),
            "wire_payload() must preserve the upstream body verbatim. Got: {body_text}"
        );
    }

    /// Empty body on a non-2xx (some intermediaries strip bodies entirely) must not panic
    /// and must still surface the upstream HTTP status.
    #[tokio::test]
    async fn fetch_account_properties_surfaces_empty_non_2xx_body() {
        let err = drive_fetch_with(503, Vec::new())
            .await
            .expect_err("503 with empty body must still surface as an error");

        let status = err.status();
        let rendered = format!("{err:?}");

        assert_ne!(
            status,
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID,
            "empty non-2xx body must not be relabeled as a serde failure. Got: {rendered}"
        );
        assert_eq!(
            u16::from(status.status_code()),
            503,
            "expected upstream HTTP 503 to be preserved. Got status={status:?} err={rendered}"
        );
    }

    /// Oversize bodies must be preserved verbatim via `wire_payload()` (no in-message
    /// excerpting / truncation any more). Diagnostics still bounds log volume because
    /// per-request entries don't carry the body — only headers, status, and timing.
    #[tokio::test]
    async fn fetch_account_properties_preserves_large_non_2xx_body_via_wire_payload() {
        let mut body = vec![b'A'; 600];
        body.extend_from_slice(b"TAIL_SENTINEL");
        let err = drive_fetch_with(500, body.clone())
            .await
            .expect_err("500 must surface as an error");

        let rendered = format!("{err}");
        assert!(
            !rendered.contains("…[truncated]"),
            "error message must no longer embed a body excerpt or truncation marker. Got: {rendered}"
        );
        let payload = err
            .wire_payload()
            .expect("non-2xx must attach the wire payload");
        let body_bytes: &[u8] = match payload.body() {
            crate::models::ResponseBody::Bytes(b) => b.as_ref(),
            _ => &[],
        };
        assert_eq!(
            body_bytes.len(),
            body.len(),
            "wire_payload() must preserve the full upstream body verbatim"
        );
        assert!(
            body_bytes.ends_with(b"TAIL_SENTINEL"),
            "wire_payload() must not truncate the tail of the body"
        );
        assert_eq!(
            u16::from(err.status().status_code()),
            500,
            "upstream HTTP 500 must still be preserved alongside the body"
        );
    }

    /// Non-UTF-8-safe truncation used to require byte-then-lossy conversion; with diagnostics
    /// wired in, the body is no longer rendered into the message at all, so multi-byte
    /// codepoints simply round-trip through `wire_payload()`.
    #[tokio::test]
    async fn fetch_account_properties_handles_non_ascii_body_without_panicking() {
        let mut body = vec![b'A'; 511];
        body.extend_from_slice("é".as_bytes());
        body.extend_from_slice(b"tail");

        let err = drive_fetch_with(500, body.clone())
            .await
            .expect_err("500 must surface as an error");

        let payload = err
            .wire_payload()
            .expect("non-2xx must attach the wire payload");
        let body_bytes: &[u8] = match payload.body() {
            crate::models::ResponseBody::Bytes(b) => b.as_ref(),
            _ => &[],
        };
        assert_eq!(
            body_bytes,
            body.as_slice(),
            "multi-byte codepoints must round-trip through wire_payload() unchanged"
        );
    }

    /// 2xx with valid JSON but wrong shape must still surface as `SERIALIZATION_RESPONSE_BODY_INVALID`
    /// — the status-gating fix must not swallow legitimate schema mismatches. Diagnostics are
    /// still attached so the call site is debuggable.
    #[tokio::test]
    async fn fetch_account_properties_2xx_invalid_body_still_reports_serialization_error() {
        let err = drive_fetch_with(200, br#"{"unexpected":"shape"}"#.to_vec())
            .await
            .expect_err("2xx with non-AccountProperties body must still error");

        assert_eq!(
            err.status(),
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID,
            "2xx parse failures must continue to be classified as \
             SERIALIZATION_RESPONSE_BODY_INVALID (the status-gating fix only \
             changes the non-2xx branch). Got: {err:?}"
        );
        assert!(
            err.wire_payload().is_some(),
            "parse-failure branch must still attach CosmosResponseHeaders / payload. Got: {err:?}"
        );
        assert!(
            err.diagnostics().is_some(),
            "parse-failure branch must also carry diagnostics now that the bootstrap fetch is enveloped. Got: {err:?}"
        );
        let diagnostics = err.diagnostics().expect("diagnostics attached above");
        assert_eq!(
            diagnostics.status(),
            Some(&crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID),
            "operation_status must reflect the synthetic serialization status, not the wire 200. \
             Otherwise diagnostics consumers see an HTTP 200 alongside a parse error. Got: {:?}",
            diagnostics.status()
        );
    }

    /// 3xx (redirect) must surface as a non-success error with the wire status preserved,
    /// not silently retried or relabeled. The bootstrap transport does NOT follow redirects
    /// — that responsibility belongs to the transport layer when explicitly configured, not
    /// to the off-pipeline metadata fetch. A 3xx therefore means "the gateway is telling us
    /// to go elsewhere and we can't honor that here," which must be visible to the caller.
    #[tokio::test]
    async fn fetch_account_properties_surfaces_3xx_as_non_success_with_wire_payload() {
        let body = br#"<html><body>Moved</body></html>"#.to_vec();
        let err = drive_fetch_with(307, body.clone())
            .await
            .expect_err("3xx must surface as an error — the bootstrap fetch must not parse a redirect body as AccountProperties");

        assert_ne!(
            err.status(),
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID,
            "3xx must NOT be reclassified as a deserialization failure (the parse must be skipped). Got: {err:?}"
        );
        assert_eq!(
            u16::from(err.status().status_code()),
            307,
            "the surfaced error must reflect the upstream redirect status. Got: {err:?}"
        );
        let payload = err
            .wire_payload()
            .expect("3xx must attach the wire payload so callers can inspect the redirect body");
        match payload.body() {
            crate::models::ResponseBody::Bytes(b) => {
                assert_eq!(
                    b.as_ref(),
                    body.as_slice(),
                    "redirect body must round-trip through wire_payload() unchanged"
                );
            }
            other => panic!("expected Bytes payload, got: {other:?}"),
        }
        assert!(
            err.diagnostics().is_some(),
            "3xx must also carry diagnostics, matching every other status-error path. Got: {err:?}"
        );
    }

    /// Transport-layer failure (e.g. connection refused, TLS handshake error) must produce
    /// a `CosmosError` with diagnostics attached. The request is marked `Sent` because
    /// `transport.send` returned an error from the wire side — the request reached the
    /// network stack but the transport layer rejected it. Without this, network failures
    /// during the 5-min background refresh would lose the diagnostics envelope and become
    /// unattributable text strings.
    #[tokio::test]
    async fn fetch_account_properties_transport_error_produces_diagnostics() {
        #[derive(Debug)]
        struct FailingTransportClient;

        #[async_trait]
        impl TransportClient for FailingTransportClient {
            async fn send(&self, _request: &HttpRequest) -> Result<HttpResponse, TransportError> {
                // Synthesize a transport-layer failure: the wire never produced an HTTP
                // status, only an azure_core / network-style error.
                let err = crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::TRANSPORT_CONNECTION_FAILED)
                    .with_message("connection refused")
                    .build();
                Err(TransportError::new(
                    err,
                    crate::diagnostics::RequestSentStatus::Sent,
                ))
            }
        }

        let client: Box<dyn TransportClient> = Box::new(FailingTransportClient);
        let client = Arc::from(client);
        let transport =
            crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);

        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let account = signed_test_account("https://test.documents.azure.com:443/");
        let user_agent = azure_core::http::headers::HeaderValue::from("cosmos-driver-test/0.0.0");

        let err = CosmosDriver::fetch_account_properties_with_transport(
            &runtime,
            &transport,
            &account,
            None,
            &user_agent,
            &TEST_CLIENT_ID,
            false,
            None,
        )
        .await
        .expect_err("transport-layer failure must surface as an error");

        let diag = err.diagnostics().expect(
            "transport-error path must attach diagnostics so off-pipeline failures stay debuggable",
        );
        assert_eq!(
            diag.requests().len(),
            3,
            "initial attempt and bounded retries must each retain diagnostics. Got: {diag:?}"
        );
        for req in diag.requests().iter() {
            assert!(req.endpoint().contains("test.documents.azure.com"));
            assert_eq!(req.request_sent(), RequestSentStatus::Sent);
        }
    }

    /// Sign-request failure (e.g. broken TokenCredential, IMDS unreachable) must produce
    /// a `CosmosError` with diagnostics attached and the request marked `NotSent`. The
    /// sign step runs before `transport.send`, so the request never reached the wire.
    /// Without this, AAD/MSI failures during the off-pipeline bootstrap fetch would lose
    /// the diagnostics envelope entirely.
    #[tokio::test]
    async fn fetch_account_properties_sign_failure_produces_diagnostics_not_sent() {
        use azure_core::credentials::{AccessToken, TokenCredential, TokenRequestOptions};

        #[derive(Debug)]
        struct BrokenCredential;

        #[async_trait]
        impl TokenCredential for BrokenCredential {
            async fn get_token(
                &self,
                _scopes: &[&str],
                _options: Option<TokenRequestOptions<'_>>,
            ) -> azure_core::Result<AccessToken> {
                Err(azure_core::Error::with_message(
                    azure_core::error::ErrorKind::Credential,
                    "broken credential",
                ))
            }
        }

        // Use a transport that would succeed if we ever got there, so a failed assertion
        // produces an obviously-wrong shape rather than a confused network-error message.
        let client = scripted_client(ResponsePlan::Success);
        let transport =
            crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(client);

        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let credential: Box<dyn TokenCredential> = Box::new(BrokenCredential);
        let account = AccountReference::with_credential(
            Url::parse("https://test.documents.azure.com:443/").unwrap(),
            Arc::from(credential),
        );
        let user_agent = azure_core::http::headers::HeaderValue::from("cosmos-driver-test/0.0.0");

        let err = CosmosDriver::fetch_account_properties_with_transport(
            &runtime,
            &transport,
            &account,
            None,
            &user_agent,
            &TEST_CLIENT_ID,
            false,
            None,
        )
        .await
        .expect_err("sign_request failure must surface as an error");

        let diag = err.diagnostics().expect(
            "sign-failure path must attach diagnostics so credential/IMDS failures stay debuggable",
        );
        assert_eq!(
            diag.requests().len(),
            1,
            "single bootstrap request entry must exist even when sign fails. Got: {diag:?}"
        );
        let req = &diag.requests()[0];
        assert_eq!(
            req.request_sent(),
            crate::diagnostics::RequestSentStatus::NotSent,
            "sign_request runs before transport.send; the request must be recorded as NotSent. Got: {req:?}"
        );
        assert!(
            req.endpoint().contains("test.documents.azure.com"),
            "request diagnostics must record the endpoint that would have been contacted. Got: {req:?}"
        );
    }

    /// End-to-end proof that the production reqwest transport built by
    /// `DefaultHttpClientFactory` actually follows 3xx redirects on the wire,
    /// which is what the inline comment in `fetch_account_properties_with_transport`
    /// promises. Without this test, a future change that flipped the redirect
    /// policy to `Policy::none()` (or any other regression that stopped
    /// following) would silently rebrand every endpoint fronted by a redirecting
    /// proxy (custom Front Door / proxy returning 307/308) as a `CosmosError` 307,
    /// even though no real client wants that behavior.
    ///
    /// Spins up a localhost HTTP/1.1 server that returns `307 Temporary
    /// Redirect` with `Location: <self>/follow` on the first request and
    /// the canonical `AccountProperties` JSON on the second, then drives a
    /// real `ReqwestTransportClient` through `fetch_account_properties_with_transport`
    /// and asserts the call succeeds with the JSON-derived `id`.
    #[tokio::test]
    async fn bootstrap_transport_follows_3xx_redirects_against_real_server() {
        use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let port = addr.port();
        let request_count = Arc::new(AtomicU32::new(0));

        let counter = Arc::clone(&request_count);
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut socket, _peer)) = listener.accept().await else {
                    return;
                };
                let mut buf = [0u8; 8192];
                let mut read = 0;
                // Read headers until CRLF CRLF. The bootstrap GET has no body so we
                // don't need Content-Length parsing here.
                loop {
                    let n = match socket.read(&mut buf[read..]).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    read += n;
                    if buf[..read].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                    if read == buf.len() {
                        break;
                    }
                }
                let request = std::str::from_utf8(&buf[..read]).unwrap_or("");
                let request_line = request.lines().next().unwrap_or("");
                let n = counter.fetch_add(1, AtomicOrdering::SeqCst);

                let response = if n == 0 {
                    assert!(
                        request_line.starts_with("GET / "),
                        "first request must hit the root path; got: {request_line:?}"
                    );
                    format!(
                        "HTTP/1.1 307 Temporary Redirect\r\n\
                         Location: http://127.0.0.1:{port}/follow\r\n\
                         Content-Length: 5\r\n\
                         Connection: close\r\n\
                         \r\n\
                         MOVED"
                    )
                } else {
                    assert!(
                        request_line.starts_with("GET /follow "),
                        "redirected request must hit /follow; got: {request_line:?}"
                    );
                    format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: application/json\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\
                         \r\n\
                         {}",
                        ACCOUNT_PROPERTIES_PAYLOAD.len(),
                        ACCOUNT_PROPERTIES_PAYLOAD,
                    )
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
        });

        let pool = ConnectionPoolOptions::default();
        let config = HttpClientConfig {
            version_policy: HttpVersionPolicy::Http11Only,
            request_timeout: std::time::Duration::from_secs(5),
            allow_invalid_cert: false,
            http2_keep_alive_while_idle: false,
            transport_kind: None,
        };
        let transport_client =
            crate::pipeline::transport::http_client_factory::DefaultHttpClientFactory::new()
                .build(&pool, config)
                .expect("DefaultHttpClientFactory must build a real reqwest-backed transport");
        let transport = crate::pipeline::transport::adaptive_transport::AdaptiveTransport::Gateway(
            transport_client,
        );

        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let account = signed_test_account(&format!("http://127.0.0.1:{port}/"));
        let user_agent = azure_core::http::headers::HeaderValue::from("cosmos-driver-test/0.0.0");
        let client_id =
            azure_core::http::headers::HeaderValue::from("00000000-0000-4000-8000-000000000000");

        let result = CosmosDriver::fetch_account_properties_with_transport(
            &runtime,
            &transport,
            &account,
            None,
            &user_agent,
            &client_id,
            false,
            None,
        )
        .await;

        // Ensure the server task has fully drained so the assertion message can
        // report the final hop count (especially if the bootstrap fetch failed).
        let _ = server.await;

        let final_count = request_count.load(AtomicOrdering::SeqCst);
        let props = result.unwrap_or_else(|err| panic!(
            "bootstrap fetch must succeed against a redirecting proxy that returns 307 -> 200 JSON; \
             this proves the reqwest transport follows redirects. saw {final_count} request(s). err: {err:?}"
        ));
        assert_eq!(
            props.id, "test",
            "fetched AccountProperties must come from the /follow hop, proving the transport followed the 307"
        );
        assert_eq!(
            final_count, 2,
            "transport must have made exactly 2 wire requests (initial + one redirect follow). Got: {final_count}"
        );
    }

    #[tokio::test]
    async fn drivers_without_user_agent_suffix_share_runtime_arc() {
        // Two drivers built from the same runtime with no per-driver
        // suffix override must share the runtime's `Arc<UserAgent>`
        // (no per-driver allocation, just an atomic refcount bump).
        let factory = Arc::new(ScriptedFactory::new(std::iter::repeat_n(
            ResponsePlan::Success,
            10,
        )));
        let runtime = Arc::new(
            CosmosDriverRuntimeBuilder::new()
                .with_http_client_factory(factory)
                .build()
                .await
                .unwrap(),
        );

        let driver_a = CosmosDriver::new(
            Arc::clone(&runtime),
            DriverOptionsBuilder::new(signed_test_account(
                "https://account-a.documents.azure.com:443/",
            ))
            .build(),
        )
        .expect("CosmosDriver::new should succeed in tests");
        let driver_b = CosmosDriver::new(
            Arc::clone(&runtime),
            DriverOptionsBuilder::new(signed_test_account(
                "https://account-b.documents.azure.com:443/",
            ))
            .build(),
        )
        .expect("CosmosDriver::new should succeed in tests");

        assert!(
            Arc::ptr_eq(driver_a.user_agent(), runtime.user_agent()),
            "driver A must share the runtime's User-Agent Arc"
        );
        assert!(
            Arc::ptr_eq(driver_b.user_agent(), runtime.user_agent()),
            "driver B must share the runtime's User-Agent Arc"
        );
        assert!(
            Arc::ptr_eq(driver_a.user_agent(), driver_b.user_agent()),
            "drivers A and B must share the same User-Agent Arc"
        );
    }

    #[tokio::test]
    async fn drivers_generate_stable_unique_client_ids() {
        let runtime = CosmosDriverRuntimeBuilder::new()
            .with_http_client_factory(Arc::new(ScriptedFactory::new(std::iter::repeat_n(
                ResponsePlan::Success,
                10,
            ))))
            .build()
            .await
            .unwrap();

        let driver_a = CosmosDriver::new(
            Arc::clone(&runtime),
            DriverOptionsBuilder::new(signed_test_account(
                "https://account-a.documents.azure.com:443/",
            ))
            .build(),
        )
        .expect("CosmosDriver::new should succeed in tests");
        let driver_b = CosmosDriver::new(
            runtime,
            DriverOptionsBuilder::new(signed_test_account(
                "https://account-b.documents.azure.com:443/",
            ))
            .build(),
        )
        .expect("CosmosDriver::new should succeed in tests");

        let client_id_a = driver_a.client_id.as_str();
        let parsed = uuid::Uuid::parse_str(client_id_a).expect("client ID must be a UUID");
        assert_eq!(parsed.get_version(), Some(uuid::Version::Random));
        assert_eq!(
            driver_a.client_id.as_str(),
            client_id_a,
            "a driver must retain one client ID for its lifetime"
        );
        assert_ne!(
            driver_a.client_id, driver_b.client_id,
            "independently-created drivers must have distinct client IDs"
        );
    }

    #[tokio::test]
    async fn driver_user_agent_suffix_override_owns_distinct_arc() {
        // A driver built with a per-driver suffix must compute its own
        // `UserAgent` (distinct allocation; suffix actually appears).
        let factory = Arc::new(ScriptedFactory::new(std::iter::repeat_n(
            ResponsePlan::Success,
            4,
        )));
        let runtime = Arc::new(
            CosmosDriverRuntimeBuilder::new()
                .with_http_client_factory(factory)
                .with_user_agent_suffix(UserAgentSuffix::try_from("runtime-default").unwrap())
                .build()
                .await
                .unwrap(),
        );

        let driver = CosmosDriver::new(
            Arc::clone(&runtime),
            DriverOptionsBuilder::new(signed_test_account(
                "https://account.documents.azure.com:443/",
            ))
            .with_user_agent_suffix(UserAgentSuffix::try_from("driver-override").unwrap())
            .build(),
        )
        .expect("CosmosDriver::new should succeed in tests");

        assert!(
            !Arc::ptr_eq(driver.user_agent(), runtime.user_agent()),
            "driver with override must NOT share the runtime's User-Agent Arc"
        );
        assert!(driver.user_agent().as_str().contains("driver-override"));
        assert!(runtime.user_agent().as_str().contains("runtime-default"));
        assert!(!driver.user_agent().as_str().contains("runtime-default"));
    }

    #[tokio::test]
    async fn driver_disabling_ppcb_recomputes_user_agent_without_ppcb_bit() {
        // A driver that disables PPCB (with no per-driver suffix override) must
        // NOT share the runtime's base `Arc<UserAgent>`: its feature flags
        // differ from the runtime's, so it recomputes its own `UserAgent` whose
        // cross-SDK feature token drops the PPCB bit (0x2) while retaining
        // HTTP/2 (0x10) -> `ft=EA`. This exercises the `None => recompute` branch
        // in `CosmosDriver::new` and proves the emitted token tracks per-driver
        // client configuration rather than a hardcoded value.
        let factory = Arc::new(ScriptedFactory::new(std::iter::repeat_n(
            ResponsePlan::Success,
            10,
        )));
        let runtime = Arc::new(
            CosmosDriverRuntimeBuilder::new()
                .with_http_client_factory(factory)
                .build()
                .await
                .unwrap(),
        );

        // The runtime's base header advertises HTTP/2 + PPCB by default (`ft=Eg`).
        assert_eq!(
            runtime.user_agent_feature_flags(),
            UserAgentFeatureFlags::HTTP2 | UserAgentFeatureFlags::PER_PARTITION_CIRCUIT_BREAKER,
        );
        assert!(
            runtime.user_agent().as_str().ends_with("; ft=Eg)"),
            "unexpected runtime User-Agent: {}",
            runtime.user_agent().as_str()
        );

        let driver = CosmosDriver::new(
            Arc::clone(&runtime),
            DriverOptionsBuilder::new(signed_test_account(
                "https://account.documents.azure.com:443/",
            ))
            .with_partition_failover_options(
                crate::options::PartitionFailoverOptions::builder()
                    .with_circuit_breaker_enabled(false)
                    .build()
                    .unwrap(),
            )
            .build(),
        )
        .expect("CosmosDriver::new should succeed in tests");

        // Distinct allocation (the recompute branch), not the shared runtime Arc.
        assert!(
            !Arc::ptr_eq(driver.user_agent(), runtime.user_agent()),
            "driver disabling PPCB must own a distinct User-Agent Arc"
        );
        // PPCB bit (0x2) dropped, HTTP/2 (0x10) retained -> `ft=EA`.
        assert!(
            driver.user_agent().as_str().ends_with("; ft=EA)"),
            "expected driver User-Agent to drop the PPCB bit (`ft=EA`): {}",
            driver.user_agent().as_str()
        );
    }

    /// Builds a `ContainerReference` from a partition-key-definition JSON blob.
    fn epk_test_container(pk_json: &str) -> ContainerReference {
        epk_test_container_with_rid(pk_json, "testcontainer_rid")
    }

    fn epk_test_container_with_rid(pk_json: &str, rid: &str) -> ContainerReference {
        epk_test_container_with_names_and_rid(pk_json, "testdb", "testcontainer", rid)
    }

    fn epk_test_container_with_names(
        pk_json: &str,
        database_name: &str,
        container_name: &str,
    ) -> ContainerReference {
        epk_test_container_with_names_and_rid(
            pk_json,
            database_name,
            container_name,
            "testcontainer_rid",
        )
    }

    fn epk_test_container_with_names_and_rid(
        pk_json: &str,
        database_name: &str,
        container_name: &str,
        rid: &str,
    ) -> ContainerReference {
        let container_props = crate::models::ContainerProperties {
            id: container_name.to_owned().into(),
            partition_key: serde_json::from_str(pk_json).unwrap(),
            vector_embedding_policy: None,
            system_properties: Default::default(),
        };
        ContainerReference::new(
            signed_test_account("https://test.documents.azure.com:443/"),
            database_name.to_owned(),
            "testdb_rid",
            container_name.to_owned(),
            rid.to_owned(),
            &container_props,
        )
    }

    #[tokio::test]
    async fn lazy_session_topology_tracks_tokens_transport_and_effective_options() {
        for (advertised, disabled) in [(false, false), (true, true), (true, false)] {
            let runtime = CosmosDriverRuntimeBuilder::new()
                .with_connection_pool(
                    ConnectionPoolOptions::builder()
                        .with_gateway_v2_disabled(disabled)
                        .build()
                        .unwrap(),
                )
                .build()
                .await
                .unwrap();
            let mut payload: serde_json::Value =
                serde_json::from_str(ACCOUNT_PROPERTIES_PAYLOAD).unwrap();
            if advertised {
                let thin = serde_json::json!([{
                    "name": "West US 2",
                    "databaseAccountEndpoint": "https://test-westus2-thin.documents.azure.com:444/"
                }]);
                payload["thinClientReadableLocations"] = thin.clone();
                payload["thinClientWritableLocations"] = thin;
            }
            let properties: CachedAccountProperties = serde_json::from_value(payload).unwrap();
            let properties = runtime
                .account_metadata_cache()
                .get_or_fetch(AccountEndpoint::from(&test_account()), || async {
                    Ok(properties)
                })
                .await
                .unwrap();
            let driver = CosmosDriver::new(
                runtime,
                DriverOptions::builder(test_account())
                    .with_partition_failover_options(
                        PartitionFailoverOptions::builder()
                            .with_partition_topology_cache_mode(PartitionTopologyCacheMode::Lazy)
                            .with_circuit_breaker_enabled(false)
                            .build()
                            .unwrap(),
                    )
                    .build(),
            )
            .unwrap();
            driver.location_state_store.sync_account_properties(
                properties,
                driver.location_state_store.default_endpoint(),
            );
            let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);
            let item =
                ItemReference::from_name(&container, PartitionKey::from("key"), "one".to_owned());
            let read = CosmosOperation::read_item(item.clone());
            let options = OperationOptions::default();

            assert!(
                driver.uses_cache_only_topology(&read, &options).await,
                "there is no session token to scope yet"
            );
            driver.session_manager.capture_session_token(
                &read,
                &CosmosResponseHeaders {
                    session_token: Some(SessionToken::new("0:1#100#1=10")),
                    ..Default::default()
                },
            );
            assert!(driver.uses_cache_only_topology(&read, &options).await);

            for operation_options in [
                OperationOptions {
                    session_capturing_disabled: Some(true),
                    ..Default::default()
                },
                OperationOptions {
                    read_consistency_strategy: Some(
                        crate::options::ReadConsistencyStrategy::Eventual,
                    ),
                    ..Default::default()
                },
            ] {
                assert!(
                    driver
                        .uses_cache_only_topology(&read, &operation_options)
                        .await
                );
            }
            assert!(
                driver
                    .uses_cache_only_topology(
                        &read
                            .clone()
                            .with_session_token(SessionToken::new("0:1#100#1=10")),
                        &options
                    )
                    .await
            );
            assert!(
                driver
                    .uses_cache_only_topology(&CosmosOperation::create_item(item), &options)
                    .await,
                "single-writer writes do not resolve automatic session tokens"
            );
        }
    }

    #[tokio::test]
    async fn lazy_topology_honors_account_ppcb_enablement_and_incident_override() {
        for override_enabled in [None, Some(false), Some(true)] {
            let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
            let mut failover = PartitionFailoverOptions::builder()
                .with_partition_topology_cache_mode(PartitionTopologyCacheMode::Lazy)
                .with_circuit_breaker_enabled(false);
            if let Some(enabled) = override_enabled {
                failover = failover.with_circuit_breaker_enabled_override(enabled);
            }
            let driver = CosmosDriver::new(
                runtime,
                DriverOptions::builder(test_account())
                    .with_partition_failover_options(failover.build().unwrap())
                    .build(),
            )
            .unwrap();
            let mut payload: serde_json::Value =
                serde_json::from_str(ACCOUNT_PROPERTIES_PAYLOAD).unwrap();
            payload["enablePerPartitionFailoverBehavior"] = serde_json::json!(true);
            payload["readableLocations"].as_array_mut().unwrap().push(serde_json::json!({
                "name": "East US", "databaseAccountEndpoint": "https://test-eastus.documents.azure.com/"
            }));
            let properties: CachedAccountProperties = serde_json::from_value(payload).unwrap();
            driver.location_state_store.sync_account_properties(
                Arc::new(properties),
                driver.location_state_store.default_endpoint(),
            );
            let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);
            let read = CosmosOperation::read_item(ItemReference::from_name(
                &container,
                PartitionKey::from("key"),
                "one".to_owned(),
            ));
            assert_eq!(
                driver
                    .uses_cache_only_topology(&read, &OperationOptions::default())
                    .await,
                override_enabled == Some(false)
            );
        }
    }

    #[tokio::test]
    async fn pkrange_continuation_is_rejected_after_container_recreation() {
        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let previous = epk_test_container_with_rid(r#"{"paths":["/pk"],"version":2}"#, "old_rid");
        let replacement =
            epk_test_container_with_rid(r#"{"paths":["/pk"],"version":2}"#, "new_rid");
        runtime.container_cache().put(replacement).await;
        let driver = CosmosDriver::new(runtime, DriverOptions::builder(test_account()).build())
            .expect("CosmosDriver::new should succeed in tests");
        let operation = CosmosOperation::read_all_partition_key_ranges(previous)
            .with_precondition(crate::models::Precondition::if_none_match("old-etag"));
        let overrides = OperationOverrides {
            region_pin: Some(Box::new(RegionPin::default())),
            ..Default::default()
        };

        let error = driver
            .execute_operation_direct(&operation, overrides, &OperationOptions::default())
            .await
            .expect_err("a partition-range continuation cannot cross container generations");

        assert_eq!(
            error.status(),
            crate::error::CosmosStatus::new(azure_core::http::StatusCode::BadRequest)
                .with_sub_status(
                    crate::error::status_codes::substatus::COLLECTION_RID_MISMATCH.value(),
                ),
        );
    }

    // ── apply_request_binary_encoding (schema-agnostic request-side encode) ──

    #[test]
    fn binary_encodes_request_body_only_for_document_item_ops() {
        use crate::models::{OperationType, ResourceType};

        // Point item ops on `Document` are the only combinations whose request
        // body qualifies for binary encoding.
        for op in [
            OperationType::Create,
            OperationType::Read,
            OperationType::Replace,
            OperationType::Upsert,
        ] {
            assert!(
                CosmosDriver::binary_encodes_request_body(ResourceType::Document, op),
                "Document + {op:?} should be binary-encodable",
            );
        }

        // Non-item operation types on `Document` are excluded from body
        // encoding (query/feed/delete/patch).
        for op in [
            OperationType::Delete,
            OperationType::Query,
            OperationType::ReadFeed,
            OperationType::Patch,
        ] {
            assert!(
                !CosmosDriver::binary_encodes_request_body(ResourceType::Document, op),
                "Document + {op:?} must not have its body binary-encoded",
            );
        }

        // Control-plane resources share the create/read/replace/upsert operation
        // types but must NEVER be binary encoded — some carry JSON bodies.
        for rt in [
            ResourceType::Database,
            ResourceType::DocumentCollection,
            ResourceType::Offer,
            ResourceType::StoredProcedure,
            ResourceType::Trigger,
            ResourceType::UserDefinedFunction,
        ] {
            for op in [
                OperationType::Create,
                OperationType::Read,
                OperationType::Replace,
                OperationType::Upsert,
            ] {
                assert!(
                    !CosmosDriver::binary_encodes_request_body(rt, op),
                    "{rt:?} + {op:?} must not be binary-encoded (control plane)",
                );
            }
        }
    }

    #[test]
    fn binary_negotiates_response_covers_item_ops_and_query() {
        use crate::models::{OperationType, ResourceType};

        // Point item ops plus query/sql-query on `Document` advertise a binary
        // response.
        for op in [
            OperationType::Create,
            OperationType::Read,
            OperationType::Replace,
            OperationType::Upsert,
            OperationType::Query,
            OperationType::SqlQuery,
        ] {
            assert!(
                CosmosDriver::binary_negotiates_response(ResourceType::Document, op),
                "Document + {op:?} should negotiate a binary response",
            );
        }

        // Change feed (`ReadFeed`) is excluded — the backend does not honor the
        // negotiation header for it.
        for op in [
            OperationType::ReadFeed,
            OperationType::Delete,
            OperationType::Patch,
        ] {
            assert!(
                !CosmosDriver::binary_negotiates_response(ResourceType::Document, op),
                "Document + {op:?} must not negotiate a binary response",
            );
        }

        // Control-plane resources never negotiate binary responses.
        for op in [OperationType::Query, OperationType::Read] {
            assert!(
                !CosmosDriver::binary_negotiates_response(ResourceType::Database, op),
                "Database + {op:?} must not negotiate a binary response (control plane)",
            );
        }
    }

    /// A query plan is service metadata (`{"partitionedQueryExecutionInfo":…}`),
    /// not documents, and the pipeline parses it as text JSON with no binary
    /// branch. Negotiating binary for it would hand the parser bytes it cannot
    /// read, so the exclusion is load-bearing rather than incidental.
    #[test]
    fn query_plan_does_not_negotiate_a_binary_response() {
        use crate::models::{OperationType, ResourceType};

        assert!(
            !CosmosDriver::binary_negotiates_response(
                ResourceType::Document,
                OperationType::QueryPlan
            ),
            "a query plan must be fetched as text; its parser has no binary path",
        );
        assert!(
            !OperationType::QueryPlan.supports_binary_response(),
            "the operation-level gate must exclude QueryPlan too, not just the driver gate",
        );
    }

    /// A caller that set `x-ms-cosmos-supported-serialization-formats` itself
    /// has stated the formats it can decode. Overwriting it would hand that
    /// caller a format it never agreed to, so the driver defers even when its
    /// own binary encoding is enabled.
    #[tokio::test]
    async fn response_negotiation_never_clobbers_a_caller_set_header() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");

        let options = OperationOptionsBuilder::new()
            .with_binary_encoding(crate::options::BinaryEncodingOptions::new().with_enabled(true))
            .build();

        let caller_set = binary_encoding_test_operation(b"{}".to_vec())
            .with_supported_serialization_formats("JsonText");
        let negotiated = driver.apply_response_negotiation(caller_set, &options, None);
        assert_eq!(
            negotiated
                .request_headers()
                .supported_serialization_formats
                .as_deref(),
            Some("JsonText"),
            "a caller-set negotiation header must survive untouched",
        );

        // Control: without a caller-set header the driver does advertise binary,
        // so the assertion above reflects the guard and not an inert path.
        let untouched = binary_encoding_test_operation(b"{}".to_vec());
        let negotiated = driver.apply_response_negotiation(untouched, &options, None);
        assert_eq!(
            negotiated
                .request_headers()
                .supported_serialization_formats
                .as_deref(),
            Some(BINARY_NEGOTIATION_FORMATS_POINT),
        );
    }

    /// A query advertises .NET's accept-list (`JsonText,CosmosBinary`) while a
    /// point op forces `CosmosBinary`. The split is deliberate: a query keeps
    /// the service's ability to answer in text, which the driver already
    /// handles per page, whereas a point response has no pipeline behind it.
    #[tokio::test]
    async fn query_advertises_accept_list_while_point_op_forces_binary() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");
        let options = OperationOptionsBuilder::new()
            .with_binary_encoding(crate::options::BinaryEncodingOptions::new().with_enabled(true))
            .build();

        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);
        let query = CosmosOperation::query_items(container, Some(crate::models::FeedRange::full()))
            .with_body(
                serde_json::to_vec(&serde_json::json!({ "query": "SELECT * FROM c" })).unwrap(),
            );
        let negotiated = driver.apply_response_negotiation(query, &options, None);
        assert_eq!(
            negotiated
                .request_headers()
                .supported_serialization_formats
                .as_deref(),
            Some("JsonText,CosmosBinary"),
            "queries must advertise both so the service can fall back to text",
        );
        // The accept-list still counts as negotiating binary, so pipeline nodes
        // keep emitting binary regardless of which format the service picks.
        assert!(negotiated.negotiates_binary_response());

        let point = binary_encoding_test_operation(b"{}".to_vec());
        let negotiated = driver.apply_response_negotiation(point, &options, None);
        assert_eq!(
            negotiated
                .request_headers()
                .supported_serialization_formats
                .as_deref(),
            Some("CosmosBinary"),
            "point ops force binary — there is no page pipeline to protect",
        );
    }

    fn binary_encoding_test_operation(body: Vec<u8>) -> CosmosOperation {
        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);
        let item =
            crate::models::ItemReference::from_name(&container, PartitionKey::from("pk1"), "doc1");
        CosmosOperation::create_item(item).with_body(body)
    }

    /// `request_text_response` is a *payload-shape* decision; the negotiation
    /// header is a *wire* decision. A caller who makes the wire decision itself
    /// must still get the payload it asked for — otherwise it silently receives
    /// `0x80` bytes, because `emits_binary_payload()` stays true and
    /// `execute_plan` skips the transcode.
    #[tokio::test]
    async fn caller_set_header_still_honors_request_text_response() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");

        let options = OperationOptionsBuilder::new()
            .with_binary_encoding(
                crate::options::BinaryEncodingOptions::new()
                    .with_enabled(true)
                    .with_request_text_response(true),
            )
            .build();

        let caller_set = binary_encoding_test_operation(b"{}".to_vec())
            .with_supported_serialization_formats("CosmosBinary");
        let negotiated = driver.apply_response_negotiation(caller_set, &options, None);

        assert_eq!(
            negotiated
                .request_headers()
                .supported_serialization_formats
                .as_deref(),
            Some("CosmosBinary"),
            "the caller-set header must still survive untouched",
        );
        assert!(
            !negotiated.emits_binary_payload(),
            "request_text_response must be recorded even when the caller set the header",
        );

        // Control: the same operation without `request_text_response` does emit
        // binary, so the assertion above reflects the flag and not a dead path.
        let binary_only = OperationOptionsBuilder::new()
            .with_binary_encoding(crate::options::BinaryEncodingOptions::new().with_enabled(true))
            .build();
        let caller_set = binary_encoding_test_operation(b"{}".to_vec())
            .with_supported_serialization_formats("CosmosBinary");
        let negotiated = driver.apply_response_negotiation(caller_set, &binary_only, None);
        assert!(negotiated.emits_binary_payload());
    }

    /// Pins the poison *wiring*, not just the flag. The tests in `dataflow`
    /// call `poison_continuation` by hand, so they stay green if the call site
    /// here is deleted — and a deleted call site is exactly the silent failure
    /// the poison exists to prevent: the page is lost and a later token
    /// resumes past it.
    #[tokio::test]
    async fn a_failed_transcode_poisons_the_plan_for_continuation_tokens() {
        let driver = transcoding_test_driver().await;
        // A lone preamble is a truncated binary buffer: `next_page` hands it
        // back as a page, and the transcode in `execute_plan` fails on it.
        let mut plan = transcoding_plan(&driver, &[&[crate::binary_json::PREAMBLE]]);

        let err = driver
            .execute_plan(&mut plan, None, OperationOptions::default())
            .await
            .expect_err("a page that cannot be transcoded must not be returned");
        assert_eq!(
            err.status(),
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID,
            "got: {err}",
        );
        assert!(
            err.diagnostics().is_some(),
            "the transcode error must retain the page diagnostics",
        );

        let err = plan
            .to_continuation_token()
            .expect_err("the plan advanced past a page the caller never received");
        assert_eq!(
            err.status().sub_status(),
            Some(crate::error::status_codes::substatus::CLIENT_CONTINUATION_TOKEN_AFTER_TRANSCODE_FAILURE),
            "got: {err}",
        );
    }

    #[tokio::test]
    async fn final_item_materialization_failure_preserves_diagnostics_and_poisons_plan() {
        use crate::driver::dataflow::{
            mocks::{response, response_with_request_diagnostics, MockLeaf},
            ItemView, PageResult, PipelineBody, PipelineResponse,
        };

        let driver = transcoding_test_driver().await;
        for text_response in [false, true] {
            let options = OperationOptionsBuilder::new()
                .with_binary_encoding(
                    crate::options::BinaryEncodingOptions::new()
                        .with_enabled(true)
                        .with_request_text_response(text_response),
                )
                .build();
            let operation = driver.apply_response_negotiation(
                binary_encoding_test_operation(b"{}".to_vec()),
                &options,
                None,
            );
            let diagnostics = response_with_request_diagnostics(1).diagnostics();
            let item = ItemView::from_binary_page(
                azure_core::Bytes::from_static(&[
                    crate::binary_json::PREAMBLE,
                    crate::binary_json::markers::STR_R1,
                    255,
                ]),
                1..3,
            )
            .unwrap();
            let page = PipelineResponse::new(
                PipelineBody::from_item_views(vec![item]),
                crate::models::CosmosResponseHeaders::default(),
                crate::models::CosmosStatus::new(azure_core::http::StatusCode::Ok),
                diagnostics.clone(),
            );
            let mut plan = OperationPlan::new(
                Pipeline::new(Box::new(MockLeaf::with_pages(vec![
                    Ok(PageResult::Page {
                        response: page,
                        is_terminal: false,
                    }),
                    Ok(PageResult::Page {
                        response: response(br#"{"id":"not-delivered"}"#),
                        is_terminal: true,
                    }),
                ]))),
                Arc::new(operation),
                PlanOptions::default(),
                false,
            );
            let error = driver
                .execute_plan(&mut plan, None, options.clone())
                .await
                .unwrap_err();
            assert_eq!(
                error.status(),
                crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID
            );
            let failure_diagnostics = error.diagnostics().unwrap();
            assert_eq!(failure_diagnostics.effective_status(), Some(error.status()));
            assert_eq!(
                failure_diagnostics.request_count(),
                diagnostics.request_count()
            );
            assert!(Arc::ptr_eq(
                &failure_diagnostics.requests(),
                &diagnostics.requests()
            ));
            assert!(plan.continuation_poisoned());
            assert_eq!(
                plan.to_continuation_token().unwrap_err().status(),
                crate::error::status_codes::CLIENT_CONTINUATION_TOKEN_AFTER_TRANSCODE_FAILURE
            );
            assert_eq!(
                driver
                    .execute_plan(&mut plan, None, options)
                    .await
                    .unwrap_err()
                    .status(),
                crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID
            );
        }
    }

    /// The token exit is the loud one; this is the quiet one. A caller that
    /// keeps pulling pages rather than minting a token would otherwise receive
    /// the page *after* the lost one and never learn a page went missing.
    #[tokio::test]
    async fn a_poisoned_plan_refuses_to_deliver_the_next_page() {
        let driver = transcoding_test_driver().await;
        // Two pages: the first fails to transcode, and the second is the one a
        // caller would silently receive in its place if the plan kept going.
        let mut plan = transcoding_plan(
            &driver,
            &[&[crate::binary_json::PREAMBLE], br#"{"id":"page-2"}"#],
        );

        driver
            .execute_plan(&mut plan, None, OperationOptions::default())
            .await
            .expect_err("the first page cannot be transcoded");

        let err = driver
            .execute_plan(&mut plan, None, OperationOptions::default())
            .await
            .expect_err("a poisoned plan must not hand back the page after the lost one");
        assert_eq!(
            err.status(),
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID,
            "got: {err}",
        );
        assert!(
            err.to_string().contains("this plan is unusable"),
            "the refusal must come from the plan's poison, not a second transcode failure; got: {err}",
        );
    }

    #[tokio::test]
    async fn malformed_binary_after_distinct_state_poisons_execution_and_continuation() {
        use crate::driver::dataflow::{
            mocks::{response, MockLeaf},
            query_plan::DistinctType,
            Distinct, PageResult, Pipeline,
        };

        let driver = transcoding_test_driver().await;
        let options = OperationOptionsBuilder::new()
            .with_binary_encoding(crate::options::BinaryEncodingOptions::new().with_enabled(true))
            .build();
        let operation = driver.apply_response_negotiation(
            CosmosOperation::query_items(
                epk_test_container(r#"{"paths":["/pk"],"version":2}"#),
                Some(FeedRange::full()),
            )
            .with_body(
                serde_json::to_vec(
                    &serde_json::json!({ "query": "SELECT DISTINCT VALUE c.n FROM c" }),
                )
                .unwrap(),
            ),
            &options,
            None,
        );
        assert!(operation.emits_binary_payload());

        let child = MockLeaf::with_pages(vec![
            Ok(PageResult::Page {
                response: response(br#"{"_rid":"","Documents":[1],"_count":1}"#),
                is_terminal: false,
            }),
            Ok(PageResult::Page {
                response: response(&[crate::binary_json::PREAMBLE]),
                is_terminal: false,
            }),
        ]);
        let root = Distinct::with_last_hash(
            Box::new(child),
            DistinctType::Ordered,
            None,
            operation.emits_binary_payload(),
        );
        let mut plan = OperationPlan::new(
            Pipeline::new(Box::new(root)),
            Arc::new(operation),
            PlanOptions::default(),
            false,
        );

        driver
            .execute_plan(&mut plan, None, OperationOptions::default())
            .await
            .expect("the first DISTINCT page should update and emit pipeline state");
        plan.to_continuation_token()
            .expect("the valid first page should leave DISTINCT resumable");

        let err = driver
            .execute_plan(&mut plan, None, OperationOptions::default())
            .await
            .expect_err("the malformed binary page must fail inside DISTINCT");
        assert_eq!(
            err.status(),
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID,
            "got: {err}",
        );

        plan.to_continuation_token()
            .expect_err("DISTINCT must refuse a token after consuming an invalid page");
        let err = driver
            .execute_plan(&mut plan, None, OperationOptions::default())
            .await
            .expect_err("poisoned DISTINCT must refuse further execution");
        assert!(
            err.to_string().contains("DISTINCT node is unusable"),
            "the refusal must come from DISTINCT poison; got: {err}",
        );
    }

    /// The control: the poison above has to come from the failed transcode,
    /// not from running `execute_plan` at all.
    #[tokio::test]
    async fn a_page_that_transcodes_cleanly_leaves_the_plan_usable() {
        let driver = transcoding_test_driver().await;
        let mut plan = transcoding_plan(&driver, &[b"{}"]);

        driver
            .execute_plan(&mut plan, None, OperationOptions::default())
            .await
            .expect("a text page transcodes to itself");

        let err = plan
            .to_continuation_token()
            .expect_err("a create_item operation cannot be tokenized");
        assert_ne!(
            err.status().sub_status(),
            Some(crate::error::status_codes::substatus::CLIENT_CONTINUATION_TOKEN_AFTER_TRANSCODE_FAILURE),
            "a plan whose page was delivered must not report transcode poisoning; got: {err}",
        );
    }

    #[tokio::test]
    async fn lossy_utf8_recovers_text_page_and_records_diagnostics() {
        let driver = transcoding_test_driver().await;
        let body = [
            b'{', b'"', b'n', b'a', b'm', b'e', b'"', b':', b'"', b'a', 0xFF, b'b', b'"', b'}',
        ];
        let mut plan = lossy_transcoding_plan(&driver, &[&body]);

        let response = driver
            .execute_plan(&mut plan, None, OperationOptions::default())
            .await
            .expect("invalid UTF-8 inside a JSON string should be recovered")
            .expect("the mock leaf returns one page");

        let crate::models::ResponseBody::Bytes(body) = response.body() else {
            panic!("expected a single response buffer");
        };
        assert_eq!(
            body.as_ref(),
            &[
                b'{', b'"', b'n', b'a', b'm', b'e', b'"', b':', b'"', b'a', 0xEF, 0xBF, 0xBD, b'b',
                b'"', b'}',
            ],
        );
        assert!(response.diagnostics().invalid_utf8_was_recovered());
    }

    /// A driver marked initialized so `execute_plan` reaches the pipeline. No
    /// request ever leaves it: the plans below are backed by a mock leaf.
    async fn transcoding_test_driver() -> Arc<CosmosDriver> {
        let runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver = CosmosDriver::new(runtime, DriverOptions::builder(test_account()).build())
            .expect("CosmosDriver::new should succeed in tests");
        driver.initialized.store(true, Ordering::Release);
        driver
    }

    /// A plan whose mock leaf yields one page per entry in `bodies`, over an
    /// operation negotiated to hand the caller text — the only configuration in
    /// which `execute_plan` transcodes.
    fn transcoding_plan(driver: &CosmosDriver, bodies: &[&[u8]]) -> OperationPlan {
        use crate::driver::dataflow::mocks::{response, MockLeaf};
        use crate::driver::dataflow::{PageResult, Pipeline};

        let options = OperationOptionsBuilder::new()
            .with_binary_encoding(
                crate::options::BinaryEncodingOptions::new()
                    .with_enabled(true)
                    .with_request_text_response(true),
            )
            .build();
        let operation = driver.apply_response_negotiation(
            binary_encoding_test_operation(b"{}".to_vec()),
            &options,
            None,
        );
        assert!(
            operation.transcodes_response_to_text(),
            "the fixture must select the transcoding path",
        );

        let last = bodies.len() - 1;
        let pages = bodies
            .iter()
            .enumerate()
            .map(|(i, body)| {
                Ok(PageResult::Page {
                    response: response(body),
                    is_terminal: i == last,
                })
            })
            .collect();
        OperationPlan::new(
            Pipeline::new(Box::new(MockLeaf::with_pages(pages))),
            std::sync::Arc::new(operation),
            PlanOptions::default(),
            false,
        )
    }

    fn lossy_transcoding_plan(driver: &CosmosDriver, bodies: &[&[u8]]) -> OperationPlan {
        use crate::driver::dataflow::mocks::{response, MockLeaf};
        use crate::driver::dataflow::{PageResult, Pipeline};

        let options = OperationOptionsBuilder::new()
            .with_binary_encoding(crate::options::BinaryEncodingOptions::new().with_enabled(true))
            .with_utf8_decoding_mode(crate::options::Utf8DecodingMode::Lossy)
            .build();
        let operation = driver.apply_response_negotiation(
            binary_encoding_test_operation(b"{}".to_vec()),
            &options,
            None,
        );
        assert!(operation.negotiates_binary_response());
        assert!(operation.transcodes_response_to_text());

        let last = bodies.len() - 1;
        let pages = bodies
            .iter()
            .enumerate()
            .map(|(i, body)| {
                Ok(PageResult::Page {
                    response: response(body),
                    is_terminal: i == last,
                })
            })
            .collect();
        OperationPlan::new(
            Pipeline::new(Box::new(MockLeaf::with_pages(pages))),
            std::sync::Arc::new(operation),
            PlanOptions::default(),
            false,
        )
    }

    /// `OperationType::supports_binary_response` admits `SqlQuery` alongside
    /// `Query`, so the format picker must treat them alike. Gating on `Query`
    /// alone would hand a query the point-op *demand* (`CosmosBinary`),
    /// removing the service's text safety valve.
    #[tokio::test]
    async fn sql_query_advertises_the_query_accept_list() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");
        let options = OperationOptionsBuilder::new()
            .with_binary_encoding(crate::options::BinaryEncodingOptions::new().with_enabled(true))
            .build();

        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);
        // Mirrors `CosmosOperation::query_items`, which points the reference at
        // `Document` — the resource type `binary_negotiates_response` gates
        // on — but with `SqlQuery` as the operation type.
        let resource_ref = crate::models::CosmosResourceReference::from(container)
            .with_resource_type(crate::models::ResourceType::Document)
            .into_feed_reference();
        let query = CosmosOperation::new(
            crate::models::OperationType::SqlQuery,
            resource_ref,
            Some(crate::models::FeedRange::full()),
        )
        .with_body(serde_json::to_vec(&serde_json::json!({ "query": "SELECT * FROM c" })).unwrap());
        let negotiated = driver.apply_response_negotiation(query, &options, None);
        assert_eq!(
            negotiated
                .request_headers()
                .supported_serialization_formats
                .as_deref(),
            Some(BINARY_NEGOTIATION_FORMATS_QUERY),
            "SqlQuery is a query: it must advertise the accept-list, not the demand",
        );
    }

    #[test]
    fn apply_request_binary_encoding_transcodes_text_body_to_binary() {
        // A caller (e.g. FFI) hands a TEXT JSON body; the driver transcodes it
        // to Cosmos binary JSON. The caller never encoded binary itself. Response
        // negotiation is a separate concern owned by `apply_response_negotiation`.
        let text = serde_json::to_vec(&serde_json::json!({ "id": "doc1", "n": 7 })).unwrap();
        assert!(!crate::binary_json::is_binary(&text));

        let op = binary_encoding_test_operation(text);
        let op = CosmosDriver::apply_request_binary_encoding(op).unwrap();

        let body = op.body().expect("body present");
        assert!(
            crate::binary_json::is_binary(body),
            "text body must be transcoded to binary on the wire",
        );
        // Decodes back to the same value.
        assert_eq!(
            crate::binary_json::decode(body).unwrap(),
            serde_json::json!({ "id": "doc1", "n": 7 }),
        );
    }

    #[test]
    fn apply_request_binary_encoding_passes_binary_body_through() {
        // A typed consumer (Rust SDK) may pre-encode to binary; the driver's
        // request-side transcode sees an already-binary body and passes it
        // through unchanged.
        let binary = crate::binary_json::encode(&serde_json::json!({ "id": "doc1", "n": 7 }));
        let op = binary_encoding_test_operation(binary.clone());
        let op = CosmosDriver::apply_request_binary_encoding(op).unwrap();

        assert_eq!(op.body().unwrap(), binary.as_slice());
    }

    #[test]
    fn apply_request_binary_encoding_errors_on_invalid_text_body() {
        // A body that is neither binary nor valid JSON surfaces as a
        // request-body serialization error.
        let op = binary_encoding_test_operation(b"{not json".to_vec());
        let err = CosmosDriver::apply_request_binary_encoding(op).unwrap_err();
        assert_eq!(
            err.status().sub_status(),
            Some(crate::error::status_codes::substatus::SERIALIZATION_REQUEST_BODY_INVALID),
        );
    }

    #[tokio::test]
    async fn query_negotiates_binary_response_without_transcoding_its_body() {
        use crate::models::FeedRange;

        // Build a driver with binary encoding enabled and run a real query
        // operation through the actual negotiation step
        // (`apply_response_negotiation`, the sole header owner that every query
        // reaches via `plan_operation`). The behavioral invariant: a query
        // advertises a binary *response* while its `application/query+json`
        // request body stays text — the body is a query spec, not a document.
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");

        let container = epk_test_container(r#"{"paths":["/pk"],"version":2}"#);
        let query_body =
            serde_json::to_vec(&serde_json::json!({ "query": "SELECT * FROM c" })).unwrap();
        let op = CosmosOperation::query_items(container, Some(FeedRange::full()))
            .with_body(query_body.clone());

        let options = OperationOptionsBuilder::new()
            .with_binary_encoding(crate::options::BinaryEncodingOptions::new().with_enabled(true))
            .build();
        let op = driver.apply_response_negotiation(op, &options, None);

        // Body is unchanged text — never transcoded to binary.
        assert_eq!(op.body().unwrap(), query_body.as_slice());
        assert!(
            !crate::binary_json::is_binary(op.body().unwrap()),
            "query body must remain text on the wire",
        );
        // Still advertises a binary response — as an accept-list, so the
        // service may answer text and the per-page decode handles it.
        assert_eq!(
            op.request_headers()
                .supported_serialization_formats
                .as_deref(),
            Some("JsonText,CosmosBinary"),
        );
    }

    /// `request_text_response` describes the payload handed back, not the
    /// encoding on the wire — so it must **not** suppress negotiation for any
    /// operation type. Both queries and point ops keep the wire binary and rely
    /// on `execute_plan` to transcode. Pins both halves so neither drifts back
    /// to the old asymmetry, where a query silently forfeited the bandwidth
    /// saving that enabling binary was meant to buy.
    #[tokio::test]
    async fn request_text_response_still_negotiates_binary_for_query_and_point_ops() {
        use crate::models::FeedRange;

        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");

        let options = OperationOptionsBuilder::new()
            .with_binary_encoding(
                crate::options::BinaryEncodingOptions::new()
                    .with_enabled(true)
                    .with_request_text_response(true),
            )
            .build();

        let query = CosmosOperation::query_items(
            epk_test_container(r#"{"paths":["/pk"],"version":2}"#),
            Some(FeedRange::full()),
        )
        .with_body(serde_json::to_vec(&serde_json::json!({ "query": "SELECT * FROM c" })).unwrap());
        let query = driver.apply_response_negotiation(query, &options, None);
        assert_eq!(
            query
                .request_headers()
                .supported_serialization_formats
                .as_deref(),
            Some("JsonText,CosmosBinary"),
            "a query keeps the wire binary and lets `execute_plan` transcode the \
             page back to text, so it must still negotiate binary",
        );

        let read = CosmosOperation::read_item(crate::models::ItemReference::from_name(
            &epk_test_container(r#"{"paths":["/pk"],"version":2}"#),
            PartitionKey::from("pk1"),
            "doc1",
        ));
        let read = driver.apply_response_negotiation(read, &options, None);
        assert_eq!(
            read.request_headers()
                .supported_serialization_formats
                .as_deref(),
            Some("CosmosBinary"),
            "a point op keeps the wire binary and transcodes back to text, so \
             it still negotiates binary",
        );

        // The wire and the emitted payload must disagree here: that divergence
        // is what stops pipeline nodes re-encoding items to binary only for
        // `execute_plan` to decode them straight back.
        for op in [&query, &read] {
            assert!(op.negotiates_binary_response(), "the wire must stay binary",);
            assert!(
                !op.emits_binary_payload(),
                "synthesized pages must emit text when the driver transcodes",
            );
        }
    }

    /// Without `request_text_response` the two formats agree, so a synthesized
    /// page emits binary and the caller decodes it. Guards against a change
    /// that makes `emits_binary_payload` unconditionally false.
    #[tokio::test]
    async fn binary_without_text_request_emits_binary_payload() {
        let cosmos_runtime = CosmosDriverRuntimeBuilder::new().build().await.unwrap();
        let driver_options = DriverOptions::builder(test_account()).build();
        let driver = CosmosDriver::new(cosmos_runtime, driver_options)
            .expect("CosmosDriver::new should succeed in tests");

        let options = OperationOptionsBuilder::new()
            .with_binary_encoding(crate::options::BinaryEncodingOptions::new().with_enabled(true))
            .build();

        let query = CosmosOperation::query_items(
            epk_test_container(r#"{"paths":["/pk"],"version":2}"#),
            Some(crate::models::FeedRange::full()),
        )
        .with_body(serde_json::to_vec(&serde_json::json!({ "query": "SELECT * FROM c" })).unwrap());
        let query = driver.apply_response_negotiation(query, &options, None);

        assert!(query.negotiates_binary_response());
        assert!(
            query.emits_binary_payload(),
            "with no text request the emitted format follows the wire",
        );
    }
}
