# azure_data_cosmos_driver

- **Description**: Core implementation layer for Azure Cosmos DB - provides transport, routing, and protocol handling for cross-language SDK reuse
- **Edition**: 2021
- **Rust version**: 1.88

## Features

- `default`
  - `rustls`
  - `tokio`
- `fault_injection`
- `native_tls`
- `rustls`
- `tokio`
- `unstable_change_feed_processor`
- `unstable_dtx`
- `unstable_patch`

```rust
#![crate_name = "azure_data_cosmos_driver"]
#![crate_type = "lib"]
#![cfg_attr(fuzzing, recursion_limit = "256")]
pub use azure_data_cosmos_driver::models::activity_id::ActivityId;
pub use azure_data_cosmos_driver::driver::cosmos_driver::CosmosDriver;
pub use azure_data_cosmos_driver::driver::runtime::CosmosDriverRuntime;
pub use azure_data_cosmos_driver::driver::runtime::CosmosDriverRuntimeBuilder;
pub use azure_data_cosmos_driver::error::CosmosError;
pub use azure_data_cosmos_driver::error::CosmosErrorBuilder;
pub use azure_data_cosmos_driver::models::cosmos_response::CosmosResponse;
pub use azure_data_cosmos_driver::error::cosmos_status::CosmosStatus;
pub use azure_data_cosmos_driver::diagnostics::diagnostics_context::DiagnosticsContext;
pub use azure_data_cosmos_driver::options::diagnostics_options::DiagnosticsOptions;
pub use azure_data_cosmos_driver::options::diagnostics_thresholds::DiagnosticsThresholds;
pub use azure_data_cosmos_driver::options::diagnostics_options::DiagnosticsVerbosity;
pub use azure_data_cosmos_driver::options::driver_options::DriverOptions;
pub use azure_data_cosmos_driver::diagnostics::diagnostics_context::ExecutionContext;
pub use azure_data_cosmos_driver::driver::dataflow::pipeline::OperationPlan;
pub use azure_data_cosmos_driver::models::request_charge::RequestCharge;
pub use azure_data_cosmos_driver::diagnostics::diagnostics_context::RequestDiagnostics;
pub use azure_data_cosmos_driver::diagnostics::diagnostics_context::RequestHandle;
pub use azure_data_cosmos_driver::models::response_body::ResponseBody;
pub use azure_data_cosmos_driver::error::Result;
pub use azure_data_cosmos_driver::error::cosmos_status::SubStatusCode;
#[cfg(feature = "__internal_transport_observer")]
pub use azure_data_cosmos_driver::pipeline::transport::observer as transport_observer;
pub mod binary_json {
    pub use azure_data_cosmos_driver::binary_json::error::BinaryError;
    pub use azure_data_cosmos_driver::binary_json::error::Result;
    pub use azure_data_cosmos_driver::binary_json::reader::decode;
    pub use azure_data_cosmos_driver::binary_json::writer::encode;
    pub use azure_data_cosmos_driver::binary_json::de::from_slice;
    pub use azure_data_cosmos_driver::binary_json::ser::to_vec;
    pub fn is_binary(buffer: &[u8]) -> bool;
    pub fn transcode_to_binary(buffer: &[u8]) -> Result<Vec<u8>>;
    pub fn transcode_to_text(buffer: &[u8]) -> Result<Vec<u8>>;
    pub const PREAMBLE: u8 = 0x80;
    pub mod de {
        pub fn from_slice<'de, T>(buffer: &'de [u8]) -> super::Result<T> where T: serde::Deserialize<'de>;
    }
    pub mod error {
        #[derive(Clone, Debug, Eq, PartialEq)]
        #[non_exhaustive]
        pub enum BinaryError {
            UnexpectedEof { needed: usize },
            InvalidMarker { marker: u8, offset: usize },
            InvalidLength { detail: &'static str },
            InvalidUtf8 { offset: usize },
            InvalidNumber { detail: &'static str },
            UnresolvedReference { target: usize },
            UnsupportedUserString { id: usize },
            DepthLimitExceeded { limit: usize },
            MissingPreamble { found: u8 },
            TrailingBytes { remaining: usize },
            Custom(String),
        }
        impl Display for BinaryError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
        }
        impl Error for BinaryError {
        }
        pub type Result<T> = std::result::Result<T, BinaryError>;
    }
    pub mod markers {
        pub const ARR0: u8 = 0xE0;
        pub const ARR1: u8 = 0xE1;
        pub const ARR_ARR_NUM_C1C1: u8 = 0xF2;
        pub const ARR_ARR_NUM_C2C2: u8 = 0xF3;
        pub const ARR_L1: u8 = 0xE2;
        pub const ARR_L2: u8 = 0xE3;
        pub const ARR_L4: u8 = 0xE4;
        pub const ARR_LC1: u8 = 0xE5;
        pub const ARR_LC2: u8 = 0xE6;
        pub const ARR_LC4: u8 = 0xE7;
        pub const ARR_NUM_C1: u8 = 0xF0;
        pub const ARR_NUM_C2: u8 = 0xF1;
        pub const BASE64_STRING_LENGTH1: u8 = 0x71;
        pub const BASE64_STRING_LENGTH2: u8 = 0x72;
        pub const BASE64_URL_STRING_LENGTH1: u8 = 0x73;
        pub const BASE64_URL_STRING_LENGTH2: u8 = 0x74;
        pub const BINARY_1BYTE_LENGTH: u8 = 0xDD;
        pub const BINARY_2BYTE_LENGTH: u8 = 0xDE;
        pub const BINARY_4BYTE_LENGTH: u8 = 0xDF;
        pub const COMPRESSED_DATE_TIME_STRING: u8 = 0x7A;
        pub const COMPRESSED_LOWERCASE_HEX_STRING: u8 = 0x78;
        pub const COMPRESSED_UPPERCASE_HEX_STRING: u8 = 0x79;
        pub const DOUBLE_QUOTED_LOWERCASE_GUID_STRING: u8 = 0x77;
        pub const ENCODED_STRING_LENGTH_MASK: u8 = 0x7F;
        pub const ENCODED_STRING_LENGTH_MAX: u8 = 0xC0;
        pub const ENCODED_STRING_LENGTH_MIN: u8 = 0x80;
        pub const FALSE: u8 = 0xD1;
        pub const FLOAT16: u8 = 0xCF;
        pub const FLOAT32: u8 = 0xCD;
        pub const FLOAT64: u8 = 0xCE;
        pub const GUID: u8 = 0xD3;
        pub const INT16: u8 = 0xD9;
        pub const INT32: u8 = 0xDA;
        pub const INT64: u8 = 0xDB;
        pub const INT8: u8 = 0xD8;
        pub const INVALID: u8 = 0xFF;
        pub const LITERAL_INT_MAX: u8 = 0x20;
        pub const LITERAL_INT_MIN: u8 = 0x00;
        pub const LOWERCASE_GUID_STRING: u8 = 0x75;
        pub const NULL: u8 = 0xD0;
        pub const NUMBER_DOUBLE: u8 = 0xCC;
        pub const NUMBER_INT16: u8 = 0xC9;
        pub const NUMBER_INT32: u8 = 0xCA;
        pub const NUMBER_INT64: u8 = 0xCB;
        pub const NUMBER_UINT64: u8 = 0xC7;
        pub const NUMBER_UINT8: u8 = 0xC8;
        pub const OBJ0: u8 = 0xE8;
        pub const OBJ1: u8 = 0xE9;
        pub const OBJ_L1: u8 = 0xEA;
        pub const OBJ_L2: u8 = 0xEB;
        pub const OBJ_L4: u8 = 0xEC;
        pub const OBJ_LC1: u8 = 0xED;
        pub const OBJ_LC2: u8 = 0xEE;
        pub const OBJ_LC4: u8 = 0xEF;
        pub const PACKED_4BIT_STRING: u8 = 0x7B;
        pub const PACKED_5BIT_STRING: u8 = 0x7C;
        pub const PACKED_6BIT_STRING: u8 = 0x7D;
        pub const PACKED_7BIT_STRING_LENGTH1: u8 = 0x7E;
        pub const PACKED_7BIT_STRING_LENGTH2: u8 = 0x7F;
        pub const STR_L1: u8 = 0xC0;
        pub const STR_L2: u8 = 0xC1;
        pub const STR_L4: u8 = 0xC2;
        pub const STR_R1: u8 = 0xC3;
        pub const STR_R2: u8 = 0xC4;
        pub const STR_R3: u8 = 0xC5;
        pub const STR_R4: u8 = 0xC6;
        pub const SYSTEM_STRING_1BYTE_MAX: u8 = 0x40;
        pub const SYSTEM_STRING_1BYTE_MIN: u8 = 0x20;
        pub const TRUE: u8 = 0xD2;
        pub const UINT32: u8 = 0xDC;
        pub const UINT8: u8 = 0xD7;
        pub const UPPERCASE_GUID_STRING: u8 = 0x76;
        pub const USER_STRING_1BYTE_MAX: u8 = 0x60;
        pub const USER_STRING_1BYTE_MIN: u8 = 0x40;
        pub const USER_STRING_2BYTE_MAX: u8 = 0x68;
        pub const USER_STRING_2BYTE_MIN: u8 = 0x60;
    }
    pub mod reader {
        pub fn decode(buffer: &[u8]) -> super::Result<serde_json::Value>;
    }
    pub mod ser {
        pub fn to_vec<T: Serialize + ?Sized>(value: &T) -> super::Result<Vec<u8>>;
    }
    pub mod system_strings {
        pub fn system_string(index: usize) -> Option<&'static str>;
        pub fn system_string_for_marker(marker: u8) -> Option<&'static str>;
        pub const SYSTEM_STRINGS: [&str; 32] = _;
        pub const SYSTEM_STRING_COUNT: usize = 32;
    }
    pub mod writer {
        pub fn encode(value: &serde_json::Value) -> Vec<u8>;
    }
}
#[cfg(feature = "unstable_change_feed_processor")]
pub mod change_feed {
    pub use azure_data_cosmos_driver::change_feed::processor::lease_store::ChangeFeedLeaseStore;
    pub use azure_data_cosmos_driver::change_feed::processor::lease_store::ChangeFeedLeaseStoreTarget;
    pub use azure_data_cosmos_driver::change_feed::processor::cosmos_lease_store::CosmosLeaseStore;
    pub use azure_data_cosmos_driver::change_feed::processor::lease_store::LeaseStoreEntry;
    pub use azure_data_cosmos_driver::change_feed::processor::lease_store::LeaseStoreErrorClassification;
    pub use azure_data_cosmos_driver::change_feed::processor::lease_store::LeaseStoreMutation;
    pub use azure_data_cosmos_driver::change_feed::processor::lease_store::LeaseStorePage;
    pub use azure_data_cosmos_driver::change_feed::processor::lease_store::LeaseStoreRetryDisposition;
    pub use azure_data_cosmos_driver::change_feed::processor::lease_store::LeaseStoreWriteOutcome;
    pub mod processor {
        pub struct ChangeFeedBatch {
        }
        impl ChangeFeedBatch {
            pub fn abandon(self);
            pub async fn acknowledge(self, processed_at: Option<OffsetDateTime>) -> Result<()>;
            pub fn feed_range(&self) -> FeedRange;
            pub fn lease_id(&self) -> String;
            pub async fn observe_callback<T, impl std::future::Future<Output = Result<T>>: std::future::Future<Output = Result<T>>>(&self, lease_id: &str, future: impl std::future::Future<Output = Result<T>>) -> Result<T>;
            pub async fn observe_deserialization<T, impl std::future::Future<Output = Result<T>>: std::future::Future<Output = Result<T>>>(&self, lease_id: &str, future: impl std::future::Future<Output = Result<T>>) -> Result<T>;
            pub fn response(&self) -> Option<&CosmosResponse>;
            pub fn take_response(&mut self) -> Option<CosmosResponse>;
        }
        pub struct ChangeFeedEstimator {
        }
        impl ChangeFeedEstimator {
            pub async fn current_state(&self) -> Result<Vec<ChangeFeedProcessorState>>;
            pub async fn estimated_lag(&self) -> Result<u64>;
            pub fn new<impl Into<String>: Into<String>>(source: Arc<CosmosDriver>, container: ContainerReference, lease_store_target: ChangeFeedLeaseStoreTarget, workload_name: impl Into<String>, change_feed_mode: ChangeFeedMode) -> Result<Self>;
        }
        pub struct ChangeFeedProcessingOptions {
            pub start: crate::models::ChangeFeedStartFrom,
            pub max_item_count: crate::models::MaxItemCountHint,
            pub idle_delay: std::time::Duration,
        }
        pub struct ChangeFeedProcessor {
        }
        impl ChangeFeedProcessor {
            pub fn admit_running<impl FnOnce(): FnOnce()>(&self, on_running: impl FnOnce()) -> Result<()>;
            pub fn cancel(&self);
            pub async fn canceled(&self);
            pub fn configure(source: Arc<CosmosDriver>, container: ContainerReference, lease_store: ChangeFeedLeaseStoreTarget, options: ChangeFeedStartOptions) -> Result<Self>;
            pub fn diagnostics(&self) -> Option<ChangeFeedProcessorDiagnostics>;
            pub fn is_canceled(&self) -> bool;
            pub fn is_canceled_error(error: &CosmosError) -> bool;
            pub fn is_processing_stopped(&self) -> bool;
            pub fn new(source: Arc<CosmosDriver>, container: ContainerReference, lease_ownership_manager: Arc<LeaseOwnershipManager>, options: ChangeFeedProcessingOptions) -> Result<Self>;
            pub async fn next_batch(&self) -> Result<ChangeFeedBatch>;
            pub fn report_stopped(&self, result: &Result<()>);
            pub async fn start(&self) -> Result<()>;
            pub async fn stop(&self) -> Result<()>;
            pub fn stop_processing(&self);
            pub fn with_deferred_persistence(self, max_interval: Duration) -> Result<Self>;
        }
        impl Drop for ChangeFeedProcessor {
            fn drop(&mut self);
        }
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub struct ChangeFeedProcessorState {
        }
        impl ChangeFeedProcessorState {
            pub fn estimated_lag(&self) -> u64;
            pub fn lease_token(&self) -> &str;
            pub fn owner(&self) -> Option<&str>;
        }
        pub struct ChangeFeedStartOptions {
            pub bootstrap: crate::change_feed::processor::bootstrap::BootstrapOptions,
            pub processing: ChangeFeedProcessingOptions,
        }
        pub struct CosmosLeaseStore {
        }
        impl CosmosLeaseStore {
            pub fn new(driver: Arc<CosmosDriver>, container: ContainerReference) -> Self;
            pub async fn validate(&self) -> Result<()>;
        }
        #[async_trait]
        impl ChangeFeedLeaseStore for CosmosLeaseStore {
            fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification;
            async fn create(&self, namespace: &str, id: &str, payload: Vec<u8>) -> Result<LeaseStoreMutation<String>>;
            async fn delete(&self, namespace: &str, id: &str, expected_version: &str) -> Result<LeaseStoreMutation<()>>;
            async fn list(&self, namespace: &str, continuation: Option<&str>, limit: NonZeroU32) -> Result<LeaseStorePage>;
            async fn read(&self, namespace: &str, id: &str) -> Result<Option<LeaseStoreEntry>>;
            async fn replace(&self, namespace: &str, id: &str, expected_version: &str, payload: Vec<u8>) -> Result<LeaseStoreMutation<String>>;
        }
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub struct LeaseStoreEntry {
            pub id: String,
            pub payload: Vec<u8>,
            pub version: String,
        }
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub struct LeaseStoreErrorClassification {
            pub retry_disposition: LeaseStoreRetryDisposition,
            pub write_outcome: LeaseStoreWriteOutcome,
        }
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub struct LeaseStorePage {
            pub entries: Vec<LeaseStoreEntry>,
            pub continuation: Option<String>,
        }
        pub enum ChangeFeedLeaseStoreTarget {
            Cosmos(std::sync::Arc<crate::change_feed::CosmosLeaseStore>),
            Custom(std::sync::Arc<dyn ChangeFeedLeaseStore>),
        }
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub enum LeaseStoreMutation<T> {
            Applied(T),
            AlreadyExists,
            NotFound,
            VersionMismatch,
        }
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum LeaseStoreRetryDisposition {
            Retriable,
            NonRetriable,
        }
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum LeaseStoreWriteOutcome {
            NotApplied,
            Unknown,
        }
        #[async_trait]
        pub trait ChangeFeedLeaseStore: Send + Sync {
            fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification;
            async fn create(&self, namespace: &str, id: &str, payload: Vec<u8>) -> Result<LeaseStoreMutation<String>>;
            async fn delete(&self, namespace: &str, id: &str, expected_version: &str) -> Result<LeaseStoreMutation<()>>;
            async fn list(&self, namespace: &str, continuation: Option<&str>, limit: NonZeroU32) -> Result<LeaseStorePage>;
            async fn read(&self, namespace: &str, id: &str) -> Result<Option<LeaseStoreEntry>>;
            async fn replace(&self, namespace: &str, id: &str, expected_version: &str, payload: Vec<u8>) -> Result<LeaseStoreMutation<String>>;
        }
        pub mod bootstrap {
            pub async fn bootstrap_workload(driver: std::sync::Arc<crate::CosmosDriver>, container: crate::models::ContainerReference, lease_store: std::sync::Arc<dyn ChangeFeedLeaseStore>, options: BootstrapOptions) -> crate::Result<()>;
            pub struct BootstrapOptions {
                pub workload_name: String,
                pub worker_name: String,
                pub feed_mode: crate::models::ChangeFeedMode,
                pub bootstrap_timeout: std::time::Duration,
                pub verify_lease_coverage: bool,
            }
        }
        pub mod cancellation {
            pub struct RunCancellation {
            }
            impl RunCancellation {
                pub fn admit<T, impl FnOnce() -> T: FnOnce() -> T>(&self, action: impl FnOnce() -> T) -> Result<T>;
                pub fn check(&self) -> Result<()>;
                pub fn diagnostics(&self) -> Option<super::diagnostics::ChangeFeedProcessorDiagnostics>;
                pub fn error() -> CosmosError;
                pub fn is_canceled(error: &CosmosError) -> bool;
                pub fn is_requested(&self) -> bool;
                pub async fn issued<T, impl Future<Output = Result<T>>: Future<Output = Result<T>>>(&self, future: impl Future<Output = Result<T>>) -> Result<T>;
                pub fn request(&self);
                pub async fn requested(&self);
                pub async fn wait<T, impl Future<Output = Result<T>>: Future<Output = Result<T>>>(&self, future: impl Future<Output = Result<T>>) -> Result<T>;
            }
            impl Default for RunCancellation {
                fn default() -> Self;
            }
        }
        pub mod diagnostics {
            #[derive(Clone)]
            pub struct ChangeFeedProcessorDiagnostics(/* private fields */);
            impl ChangeFeedProcessorDiagnostics {
                pub fn snapshot(&self) -> Result<ChangeFeedProcessorDiagnosticsSnapshot>;
            }
            impl Debug for ChangeFeedProcessorDiagnostics {
                fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
            }
            #[derive(Clone, Debug, Eq, PartialEq)]
            pub struct ChangeFeedProcessorDiagnosticsSnapshot {
            }
            impl ChangeFeedProcessorDiagnosticsSnapshot {
                pub fn failures(&self) -> &[ChangeFeedProcessorFailure];
                pub fn worker_name(&self) -> &str;
                pub fn workload_name(&self) -> &str;
            }
            #[derive(Clone, Debug, Eq, PartialEq)]
            pub struct ChangeFeedProcessorFailure {
            }
            impl ChangeFeedProcessorFailure {
                pub fn lease_token(&self) -> Option<&str>;
                pub fn message(&self) -> &str;
                pub fn observed_at(&self) -> OffsetDateTime;
                pub fn phase(&self) -> ChangeFeedProcessorPhase;
            }
            #[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
            #[non_exhaustive]
            #[repr(u32)]
            pub enum ChangeFeedProcessorPhase {
                Initialization = 1,
                Acquisition = 2,
                Renewal = 3,
                SourceRead = 4,
                Deserialization = 5,
                ApplicationCallback = 6,
                Acknowledgment = 7,
                Checkpoint = 8,
                TopologyRecovery = 9,
                Release = 10,
                Shutdown = 11,
            }
            impl TryFrom<u32> for ChangeFeedProcessorPhase {
                type Error = CosmosError;
                fn try_from(value: u32) -> Result<Self>;
            }
        }
        pub mod ownership {
            pub struct LeaseOwnershipManager {
            }
            impl LeaseOwnershipManager {
                pub fn cancellation(&self) -> Arc<RunCancellation>;
                pub fn is_running(&self) -> bool;
                pub async fn stop(&self) -> Result<()>;
            }
        }
    }
}
pub mod diagnostics {
    #[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    pub struct CompactedRun {
        #[serde(skip_serializing_if = "Option::is_none")]
        pub region: Option<String>,
        pub endpoint: String,
        #[serde(flatten)]
        pub status: crate::models::CosmosStatus,
        pub execution_context: super::diagnostics_context::ExecutionContext,
        pub count: usize,
        #[serde(serialize_with = "azure_core::time::rfc3339::serialize")]
        pub first_start_time_utc: azure_core::time::OffsetDateTime,
        #[serde(serialize_with = "azure_core::time::rfc3339::serialize")]
        pub last_start_time_utc: azure_core::time::OffsetDateTime,
        pub total_request_charge: crate::models::RequestCharge,
        pub min_duration_ms: u64,
        pub max_duration_ms: u64,
        pub p50_duration_ms: u64,
    }
    #[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    pub struct CompactionInfo {
        pub original_request_count: usize,
        pub retained_request_count: usize,
        pub collapsed_runs: usize,
        pub total_runs: usize,
        #[serde(default, skip_serializing_if = "bool_is_false")]
        pub retained_truncated: bool,
        #[serde(default, skip_serializing_if = "usize_is_zero")]
        pub omitted_runs: usize,
        #[serde(default, skip_serializing_if = "usize_is_zero")]
        pub omitted_request_count: usize,
        pub runs: Vec<CompactedRun>,
    }
    #[non_exhaustive]
    pub struct DiagnosticsContext {
    }
    impl DiagnosticsContext {
        pub fn activity_id(&self) -> &ActivityId;
        #[cfg(feature = "unstable_change_feed_processor")]
        pub fn change_feed_processor_diagnostics(&self) -> Option<crate::change_feed::processor::diagnostics::ChangeFeedProcessorDiagnostics>;
        pub fn clone_with_status(&self, status: CosmosStatus) -> Self;
        pub fn compaction(&self) -> Option<&CompactionInfo>;
        pub fn duration(&self) -> Duration;
        pub fn effective_status(&self) -> Option<CosmosStatus>;
        pub fn fault_injection_enabled(&self) -> bool;
        pub fn hedge_diagnostics(&self) -> Option<&HedgeDiagnostics>;
        pub fn hedging_started(&self) -> bool;
        pub fn invalid_utf8_was_recovered(&self) -> bool;
        pub fn is_completed(&self) -> bool;
        pub fn is_failure(&self) -> bool;
        pub fn is_threshold_violated(&self, thresholds: &DiagnosticsThresholds) -> bool;
        pub fn is_threshold_violated_for(&self, thresholds: &DiagnosticsThresholds, operation_name: Option<&str>) -> bool;
        pub fn machine_id(&self) -> Option<&str>;
        pub fn operation_name(&self) -> Option<&str>;
        pub fn patch_tracking_id(&self) -> Option<PatchTrackingId>;
        pub fn regions_contacted(&self) -> Vec<Region>;
        pub fn request_count(&self) -> usize;
        pub fn requested_regions(&self) -> Vec<RequestedRegion>;
        pub fn requests(&self) -> Arc<Vec<RequestDiagnostics>>;
        pub fn responded_regions(&self) -> Vec<&Region>;
        pub fn retained_request_count(&self) -> usize;
        pub fn start_time(&self) -> OffsetDateTime;
        pub fn status(&self) -> Option<&CosmosStatus>;
        pub fn threshold_breach_for(&self, thresholds: &DiagnosticsThresholds, operation_name: Option<&str>) -> Option<ThresholdBreach>;
        pub fn to_json_string(&self, verbosity: Option<DiagnosticsVerbosity>) -> &str;
        pub fn total_request_charge(&self) -> RequestCharge;
        pub fn total_requested_regions(&self) -> usize;
        pub fn total_responded_regions(&self) -> usize;
    }
    impl Clone for DiagnosticsContext {
        fn clone(&self) -> Self;
    }
    impl Debug for DiagnosticsContext {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl Display for DiagnosticsContext {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl Eq for DiagnosticsContext {
    }
    impl PartialEq for DiagnosticsContext {
        fn eq(&self, other: &Self) -> bool;
    }
    #[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    pub struct FailedTransportShardDiagnostics {
    }
    impl FailedTransportShardDiagnostics {
        pub fn error(&self) -> &str;
        pub fn request_sent(&self) -> RequestSentStatus;
        pub fn transport_shard(&self) -> &TransportShardDiagnostics;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct HedgeDiagnostics {
    }
    impl HedgeDiagnostics {
        pub fn alternate_region(&self) -> Option<&Region>;
        pub fn primary_region(&self) -> &Region;
        pub fn response_region(&self) -> Option<&Region>;
        pub fn strategy_config(&self) -> HedgingStrategyConfig;
        pub fn terminal_state(&self) -> HedgeTerminalState;
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct HedgingStrategyConfig {
    }
    impl HedgingStrategyConfig {
        pub fn threshold(&self) -> HedgeThreshold;
    }
    #[derive(Clone, Debug)]
    pub struct ProxyConfig {
        pub proxy_allowed: bool,
        pub https_proxy_set: bool,
        pub http_proxy_set: bool,
    }
    impl ProxyConfig {
        pub fn from_env(proxy_allowed: bool) -> Self;
    }
    #[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    pub struct RequestDiagnostics {
    }
    impl RequestDiagnostics {
        pub fn activity_id(&self) -> Option<&ActivityId>;
        pub fn completed_at(&self) -> Option<Instant>;
        pub fn duration_ms(&self) -> u64;
        pub fn endpoint(&self) -> &str;
        pub fn error(&self) -> Option<&str>;
        pub fn events(&self) -> &[RequestEvent];
        pub fn execution_context(&self) -> ExecutionContext;
        pub fn failed_transport_shards(&self) -> &[FailedTransportShardDiagnostics];
        #[cfg(feature = "fault_injection")]
        pub fn fault_injection_evaluations(&self) -> &[crate::fault_injection::FaultInjectionEvaluation];
        pub fn local_shard_retry_count(&self) -> u32;
        pub fn operation_name(&self) -> Option<&str>;
        pub fn pipeline_type(&self) -> PipelineKind;
        pub fn region(&self) -> Option<&Region>;
        pub fn request_charge(&self) -> RequestCharge;
        pub fn request_sent(&self) -> RequestSentStatus;
        pub fn server_duration_ms(&self) -> Option<f64>;
        pub fn session_token(&self) -> Option<&str>;
        pub fn start_time(&self) -> OffsetDateTime;
        pub fn started_at(&self) -> Instant;
        pub fn status(&self) -> &CosmosStatus;
        pub fn timed_out(&self) -> bool;
        pub fn transport_http_version(&self) -> TransportHttpVersion;
        pub fn transport_kind(&self) -> TransportKind;
        pub fn transport_security(&self) -> TransportSecurity;
        pub fn transport_shard(&self) -> Option<&TransportShardDiagnostics>;
    }
    #[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    pub struct RequestEvent {
    }
    impl RequestEvent {
        pub fn details(&self) -> Option<&str>;
        pub fn duration_ms(&self) -> Option<u64>;
        pub fn event_type(&self) -> &RequestEventType;
        pub fn new(event_type: RequestEventType) -> Self;
        pub fn timestamp(&self) -> Instant;
        pub fn timestamp_utc(&self) -> OffsetDateTime;
        pub fn with_details<impl Into<String>: Into<String>>(self, details: impl Into<String>) -> Self;
        pub fn with_duration(event_type: RequestEventType, duration: Duration) -> Self;
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct RequestHandle(/* private fields */);
    #[derive(Clone, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct RequestedRegion {
        pub region: crate::options::Region,
        pub reason: ExecutionContext,
    }
    #[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    pub struct TransportShardDiagnostics {
    }
    impl TransportShardDiagnostics {
        pub fn consecutive_failures(&self) -> u32;
        pub fn estimated_inflight(&self) -> u32;
        pub fn marked_for_eviction(&self) -> bool;
        pub fn shard_id(&self) -> u64;
        pub fn total_cancellations(&self) -> u64;
        pub fn total_failures(&self) -> u64;
        pub fn total_requests(&self) -> u64;
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    #[serde(rename_all = "snake_case")]
    pub enum ExecutionContext {
        Initial,
        OperationRetry,
        TransportRetry,
        Hedging,
        RegionFailover,
        CircuitBreakerProbe,
    }
    impl ExecutionContext {
        pub fn as_str(&self) -> &'static str;
    }
    impl AsRef<str> for ExecutionContext {
        fn as_ref(&self) -> &str;
    }
    impl Display for ExecutionContext {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub enum HedgeTerminalState {
        PrimaryWonPreThreshold,
        DeadlineExceededPreThreshold,
        PrimaryWonAfterHedge,
        AlternateWon,
        #[non_exhaustive]
        BothTransient { deadline_elapsed: bool },
        CancelledAwaitingPartner,
    }
    impl HedgeTerminalState {
        pub fn as_str(&self) -> &'static str;
    }
    impl Display for HedgeTerminalState {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    #[serde(rename_all = "snake_case")]
    pub enum PipelineKind {
        Metadata,
        DataPlane,
    }
    impl PipelineKind {
        pub fn as_str(self) -> &'static str;
        pub fn is_data_plane(self) -> bool;
        pub fn is_metadata(self) -> bool;
    }
    impl AsRef<str> for PipelineKind {
        fn as_ref(&self) -> &str;
    }
    impl Display for PipelineKind {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    #[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    #[serde(rename_all = "snake_case")]
    pub enum RequestEventType {
        RoutingFallback,
        TransportStart,
        ResponseHeadersReceived,
        TransportComplete,
        TransportFailed,
        CompoundSessionTokenFallback,
    }
    impl RequestEventType {
        pub fn as_str(&self) -> &str;
        pub fn indicates_request_sent(&self) -> bool;
    }
    impl AsRef<str> for RequestEventType {
        fn as_ref(&self) -> &str;
    }
    impl Display for RequestEventType {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    #[serde(rename_all = "snake_case")]
    pub enum RequestSentStatus {
        Sent,
        NotSent,
        #[default]
        Unknown,
    }
    impl RequestSentStatus {
        pub fn as_str(&self) -> &'static str;
        pub fn definitely_not_sent(&self) -> bool;
        pub fn definitely_sent(&self) -> bool;
        pub fn may_have_been_sent(&self) -> bool;
    }
    impl AsRef<str> for RequestSentStatus {
        fn as_ref(&self) -> &str;
    }
    impl Display for RequestSentStatus {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum ThresholdBreach {
        PointLatency,
        NonPointLatency,
        RequestCharge,
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    #[serde(rename_all = "snake_case")]
    pub enum TransportHttpVersion {
        Http11,
        Http2,
    }
    impl TransportHttpVersion {
        pub fn as_str(self) -> &'static str;
        pub fn is_http11(self) -> bool;
        pub fn is_http2(self) -> bool;
    }
    impl AsRef<str> for TransportHttpVersion {
        fn as_ref(&self) -> &str;
    }
    impl Display for TransportHttpVersion {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    #[serde(rename_all = "snake_case")]
    pub enum TransportKind {
        #[default]
        Gateway,
        GatewayV2,
    }
    impl TransportKind {
        pub fn as_str(self) -> &'static str;
        pub fn is_gateway(self) -> bool;
        pub fn is_gateway_v2(self) -> bool;
    }
    impl AsRef<str> for TransportKind {
        fn as_ref(&self) -> &str;
    }
    impl Display for TransportKind {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    #[serde(rename_all = "snake_case")]
    pub enum TransportSecurity {
        #[default]
        Secure,
        EmulatorWithInsecureCertificates,
    }
    impl TransportSecurity {
        pub fn as_str(self) -> &'static str;
        pub fn is_emulator(self) -> bool;
        pub fn is_secure(self) -> bool;
    }
    impl AsRef<str> for TransportSecurity {
        fn as_ref(&self) -> &str;
    }
    impl Display for TransportSecurity {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
}
pub mod driver {
    #[derive(Debug)]
    #[non_exhaustive]
    pub struct CosmosDriver {
    }
    impl CosmosDriver {
        #[cfg(any(test, feature = "__internal_testing"))]
        pub fn __test_only_force_ppaf_enabled(&self);
        #[cfg(any(test, feature = "__internal_testing"))]
        pub fn __test_only_hub_region_cache_snapshot(&self) -> Vec<(String, String)>;
        pub fn account(&self) -> &AccountReference;
        #[cfg(feature = "unstable_dtx")]
        pub async fn execute_distributed_transaction(&self, request: crate::models::DistributedTransactionRequest, options: OperationOptions) -> crate::error::Result<crate::models::DistributedTransactionResponse>;
        pub async fn execute_operation(&self, operation: CosmosOperation, options: OperationOptions) -> crate::error::Result<Option<crate::models::CosmosResponse>>;
        pub async fn execute_plan(&self, plan: &mut OperationPlan, container: Option<ContainerReference>, options: OperationOptions) -> crate::error::Result<Option<crate::models::CosmosResponse>>;
        pub async fn execute_singleton_operation(&self, operation: CosmosOperation, options: OperationOptions) -> crate::error::Result<crate::models::CosmosResponse>;
        pub async fn initialize(&self) -> crate::error::Result<()>;
        pub fn operation_options_view<'a>(&self, operation_options: &'a OperationOptions) -> OperationOptionsView<'a>;
        pub fn options(&self) -> &DriverOptions;
        pub async fn plan_operation(&self, operation: CosmosOperation, options: &OperationOptions, continuation: Option<&ContinuationToken>, plan_options: &PlanOptions) -> crate::error::Result<OperationPlan>;
        pub async fn prime_container(&self, db_name: &str, container_name: &str) -> crate::error::Result<()>;
        pub async fn resolve_all_partition_key_ranges(&self, container: &ContainerReference, force_refresh: bool) -> crate::error::Result<Option<Vec<crate::models::partition_key_range::PartitionKeyRange>>>;
        pub async fn resolve_container(&self, db_name: &str, container_name: &str, operation_options: OperationOptions) -> crate::error::Result<ContainerReference>;
        pub async fn resolve_container_by_name(&self, db_name: &str, container_name: &str, operation_options: OperationOptions) -> crate::error::Result<ContainerReference>;
        pub async fn resolve_container_by_rid(&self, container_rid: &str, operation_options: OperationOptions) -> crate::error::Result<ContainerReference>;
        pub async fn resolve_partition_key_ranges_for_key(&self, container: &ContainerReference, partition_key: &PartitionKey, force_refresh: bool) -> crate::error::Result<Option<Vec<crate::models::partition_key_range::PartitionKeyRange>>>;
        pub fn runtime(&self) -> &CosmosDriverRuntime;
        pub fn user_agent(&self) -> &Arc<UserAgent>;
    }
    #[derive(Debug)]
    #[non_exhaustive]
    pub struct CosmosDriverRuntime {
    }
    impl CosmosDriverRuntime {
        pub fn builder() -> CosmosDriverRuntimeBuilder;
        pub fn client_options(&self) -> &ClientOptions;
        pub fn connection_pool(&self) -> &ConnectionPoolOptions;
        pub fn correlation_id(&self) -> Option<&CorrelationId>;
        pub async fn create_driver(self: &Arc<Self>, driver_options: DriverOptions) -> crate::error::Result<Arc<CosmosDriver>>;
        pub fn default_operation_options(&self) -> Arc<OperationOptions>;
        pub fn diagnostics_options(&self) -> &DiagnosticsOptions;
        pub fn effective_correlation(&self) -> Option<&str>;
        pub fn env_operation_options(&self) -> &Arc<OperationOptions>;
        pub fn env_override_operation_options(&self) -> &Arc<OperationOptions>;
        pub fn proxy_configuration(&self) -> &ProxyConfig;
        pub fn set_default_operation_options(&self, options: OperationOptions);
        pub fn user_agent(&self) -> &Arc<UserAgent>;
        pub fn user_agent_properties(&self) -> &[UserAgentProperty];
        pub fn user_agent_suffix(&self) -> Option<&UserAgentSuffix>;
        pub fn workload_id(&self) -> Option<WorkloadId>;
        pub fn wrapping_sdk_identifier(&self) -> Option<&str>;
    }
    #[derive(Clone, Debug, Default)]
    #[non_exhaustive]
    pub struct CosmosDriverRuntimeBuilder {
    }
    impl CosmosDriverRuntimeBuilder {
        pub async fn build(self) -> crate::error::Result<Arc<CosmosDriverRuntime>>;
        pub fn new() -> Self;
        pub fn with_client_options(self, options: ClientOptions) -> Self;
        pub fn with_connection_pool(self, options: ConnectionPoolOptions) -> Self;
        pub fn with_correlation_id(self, correlation_id: CorrelationId) -> Self;
        pub fn with_cpu_refresh_interval(self, interval: Duration) -> Self;
        pub fn with_default_operation_options(self, options: OperationOptions) -> Self;
        pub fn with_diagnostics_options(self, options: DiagnosticsOptions) -> Self;
        #[cfg(feature = "__internal_mocking")]
        pub fn with_mock_http_client_factory(self, factory: Arc<dyn HttpClientFactory>) -> Self;
        pub fn with_user_agent_property(self, property: UserAgentProperty) -> Self;
        pub fn with_user_agent_suffix(self, suffix: UserAgentSuffix) -> Self;
        pub fn with_workload_id(self, workload_id: WorkloadId) -> Self;
        pub fn with_wrapping_sdk_identifier<impl Into<String>: Into<String>>(self, identifier: impl Into<String>) -> Self;
    }
    pub struct OperationPlan {
    }
    impl OperationPlan {
        pub fn to_continuation_token(&self) -> crate::error::Result<ContinuationToken>;
    }
}
pub mod error {
    pub fn set_backtrace_options(options: BacktraceOptions);
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BacktraceOptions {
        pub max_captures_per_second: u32,
        pub max_resolutions_per_second: u32,
    }
    impl Default for BacktraceOptions {
        fn default() -> Self;
    }
    #[derive(Clone)]
    pub struct CosmosError {
    }
    impl CosmosError {
        pub fn backtrace(&self) -> Option<Arc<str>>;
        pub fn diagnostics(&self) -> Option<Arc<DiagnosticsContext>>;
        pub fn is_from_wire(&self) -> bool;
        pub fn patch_tracking_id(&self) -> Option<PatchTrackingId>;
        pub fn response(&self) -> Option<&CosmosResponse>;
        pub fn status(&self) -> CosmosStatus;
    }
    impl CosmosError {
        pub fn builder() -> CosmosErrorBuilder;
    }
    impl Debug for CosmosError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl Display for CosmosError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl Error for CosmosError {
        fn source(&self) -> Option<&dyn StdError + 'static>;
    }
    impl From<CosmosError> for azure_core::Error {
        fn from(error: CosmosError) -> Self;
    }
    impl From<Error> for CosmosError {
        fn from(error: serde_json::Error) -> Self;
    }
    impl From<ParseError> for CosmosError {
        fn from(error: url::ParseError) -> Self;
    }
    #[must_use = "CosmosErrorBuilder is inert until `.build()` is called"]
    pub struct CosmosErrorBuilder {
    }
    impl CosmosErrorBuilder {
        pub fn build(self) -> CosmosError;
        pub fn from_error(err: CosmosError) -> Self;
        pub fn with_arc_source(self, source: Arc<dyn StdError + Send + Sync + 'static>) -> Self;
        pub fn with_context<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(self, context: impl Into<Cow<'static, str>>) -> Self;
        pub fn with_diagnostics(self, diagnostics: Arc<DiagnosticsContext>) -> Self;
        pub fn with_message<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(self, message: impl Into<Cow<'static, str>>) -> Self;
        pub fn with_patch_tracking_id(self, id: PatchTrackingId) -> Self;
        pub fn with_response(self, response: CosmosResponse) -> Self;
        pub fn with_source<E>(self, source: E) -> Self where E: StdError + Send + Sync + 'static;
        pub fn with_status(self, status: CosmosStatus) -> Self;
    }
    #[derive(Clone, Copy, Eq, Hash, PartialEq)]
    pub struct CosmosStatus {
    }
    impl CosmosStatus {
        pub fn is_bad_request(&self) -> bool;
        pub fn is_conflict(&self) -> bool;
        pub fn is_database_account_not_found(&self) -> bool;
        pub fn is_forbidden(&self) -> bool;
        pub fn is_gone(&self) -> bool;
        pub fn is_not_found(&self) -> bool;
        pub fn is_partition_key_range_gone(&self) -> bool;
        pub fn is_precondition_failed(&self) -> bool;
        pub fn is_read_session_not_available(&self) -> bool;
        pub fn is_retry_with(&self) -> bool;
        pub fn is_service_unavailable(&self) -> bool;
        pub fn is_success(&self) -> bool;
        pub fn is_throttled(&self) -> bool;
        pub fn is_timeout(&self) -> bool;
        pub fn is_transient(&self) -> bool;
        pub fn is_transport_generated_503(&self) -> bool;
        pub fn is_unauthorized(&self) -> bool;
        pub fn is_write_forbidden(&self) -> bool;
        pub fn name(&self) -> Option<&'static str>;
        pub fn new(status_code: StatusCode) -> Self;
        pub fn status_code(&self) -> StatusCode;
        pub fn sub_status(&self) -> Option<SubStatusCode>;
        pub fn with_sub_status(self, sub_status_code: u16) -> Self;
    }
    impl Debug for CosmosStatus {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl Display for CosmosStatus {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl From<CosmosStatus> for azure_core::http::StatusCode {
        fn from(s: CosmosStatus) -> Self;
    }
    impl From<CosmosStatus> for u16 {
        fn from(s: CosmosStatus) -> Self;
    }
    impl PartialEq<CosmosStatus> for azure_core::http::StatusCode {
        fn eq(&self, other: &CosmosStatus) -> bool;
    }
    impl PartialEq<StatusCode> for CosmosStatus {
        fn eq(&self, other: &StatusCode) -> bool;
    }
    impl Serialize for CosmosStatus {
        fn serialize<S>(&self, serializer: S) -> Result<<S as >::Ok, <S as >::Error> where S: serde::Serializer;
    }
    #[derive(Clone, Copy, Eq, Hash, PartialEq, serde::Deserialize, serde::Serialize)]
    #[serde(transparent)]
    pub struct SubStatusCode(/* private fields */);
    impl SubStatusCode {
        pub fn from_header_value(s: &str) -> Option<Self>;
        pub fn name(&self, status_code: Option<StatusCode>) -> Option<&'static str>;
        pub const fn new(code: u16) -> Self;
        pub const fn value(&self) -> u16;
    }
    impl Debug for SubStatusCode {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl Default for SubStatusCode {
        fn default() -> Self;
    }
    impl Display for SubStatusCode {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl From<SubStatusCode> for u16 {
        fn from(code: SubStatusCode) -> Self;
    }
    impl From<u16> for SubStatusCode {
        fn from(value: u16) -> Self;
    }
    pub type Result<T> = std::result::Result<T, CosmosError>;
    pub mod status_codes {
        pub const AUTHENTICATION_TOKEN_ACQUISITION_FAILED: crate::error::CosmosStatus = _;
        pub const CLIENT_BAD_REQUEST: crate::error::CosmosStatus = _;
        pub const CLIENT_BUFFERED_QUERY_CONTINUATION_UNSUPPORTED: crate::error::CosmosStatus = _;
        pub const CLIENT_BUFFERED_QUERY_GROUP_LIMIT_EXCEEDED: crate::error::CosmosStatus = _;
        pub const CLIENT_BUFFERED_QUERY_REQUIRES_FINITE_WINDOW: crate::error::CosmosStatus = _;
        pub const CLIENT_BUILD_RESPONSE_INVOKED_ON_FAILURE: crate::error::CosmosStatus = _;
        pub const CLIENT_CHANGE_FEED_PIPELINE_UNEXPECTEDLY_DRAINED: crate::error::CosmosStatus = _;
        pub const CLIENT_COMPUTE_RANGE_INVOKED_WITH_EMPTY_PARTITION_KEY: crate::error::CosmosStatus = _;
        pub const CLIENT_CONNECTION_STRING_EMPTY: crate::error::CosmosStatus = _;
        pub const CLIENT_CONNECTION_STRING_MALFORMED_PART: crate::error::CosmosStatus = _;
        pub const CLIENT_CONNECTION_STRING_MISSING_ACCOUNT_ENDPOINT: crate::error::CosmosStatus = _;
        pub const CLIENT_CONNECTION_STRING_MISSING_ACCOUNT_KEY: crate::error::CosmosStatus = _;
        pub const CLIENT_CONTINUATION_TOKEN_AFTER_TRANSCODE_FAILURE: crate::error::CosmosStatus = _;
        pub const CLIENT_CONTINUATION_TOKEN_FETCH_IN_FLIGHT: crate::error::CosmosStatus = _;
        pub const CLIENT_CONTINUATION_TOKEN_INVALID_EPK_RANGE: crate::error::CosmosStatus = _;
        pub const CLIENT_CONTINUATION_TOKEN_NON_QUERY_OPERATION: crate::error::CosmosStatus = _;
        pub const CLIENT_CONTINUATION_TOKEN_ORDER_BY_STATE_INVALID: crate::error::CosmosStatus = _;
        pub const CLIENT_CONTINUATION_TOKEN_SAVED_RANGE_UNHONORED: crate::error::CosmosStatus = _;
        pub const CLIENT_CONTINUATION_TOKEN_SHAPE_MISMATCH: crate::error::CosmosStatus = _;
        pub const CLIENT_CONTINUATION_TOKEN_UNEXPECTED_NESTED_SHAPE: crate::error::CosmosStatus = _;
        pub const CLIENT_CROSS_PARTITION_FAN_OUT_EXCEEDED: crate::error::CosmosStatus = _;
        pub const CLIENT_CROSS_PARTITION_QUERY_REQUIRES_CONTAINER_REF: crate::error::CosmosStatus = _;
        pub const CLIENT_DATABASE_ACCOUNT_NOT_FOUND: crate::error::CosmosStatus = _;
        pub const CLIENT_DISTINCT_CANNOT_FORWARD_SPLIT: crate::error::CosmosStatus = _;
        pub const CLIENT_DISTINCT_CONTINUATION_UNSUPPORTED: crate::error::CosmosStatus = CLIENT_BUFFERED_QUERY_CONTINUATION_UNSUPPORTED;
        pub const CLIENT_DISTINCT_VALUE_TOO_DEEPLY_NESTED: crate::error::CosmosStatus = _;
        pub const CLIENT_DRIVER_NOT_INITIALIZED: crate::error::CosmosStatus = _;
        pub const CLIENT_DUPLICATE_FAULT_INJECTION_RULE_ID: crate::error::CosmosStatus = _;
        pub const CLIENT_FEED_RANGE_REQUIRES_FANOUT_PIPELINE: crate::error::CosmosStatus = _;
        pub const CLIENT_GENERATED_401: crate::error::CosmosStatus = _;
        pub const CLIENT_HTTP_CLIENT_CONSTRUCTION_FAILED: crate::error::CosmosStatus = _;
        pub const CLIENT_IMDS_HTTP_CLIENT_CONSTRUCTION_FAILED: crate::error::CosmosStatus = _;
        pub const CLIENT_IMDS_REQWEST_FEATURE_REQUIRED: crate::error::CosmosStatus = _;
        pub const CLIENT_INVALID_ACCOUNT_ENDPOINT_URL: crate::error::CosmosStatus = _;
        pub const CLIENT_INVALID_RESOURCE_ID: crate::error::CosmosStatus = _;
        pub const CLIENT_INVALID_URL: crate::error::CosmosStatus = _;
        pub const CLIENT_MIXED_NAME_RID_ADDRESSING: crate::error::CosmosStatus = _;
        pub const CLIENT_NON_MULTIHASH_PARTITION_KEY_ARITY_MISMATCH: crate::error::CosmosStatus = _;
        pub const CLIENT_NON_STREAMING_ORDER_BY_CONTINUATION_UNSUPPORTED: crate::error::CosmosStatus = CLIENT_BUFFERED_QUERY_CONTINUATION_UNSUPPORTED;
        pub const CLIENT_NON_STREAMING_ORDER_BY_REQUIRES_FINITE_WINDOW: crate::error::CosmosStatus = CLIENT_BUFFERED_QUERY_REQUIRES_FINITE_WINDOW;
        pub const CLIENT_NON_STREAMING_ORDER_BY_WINDOW_TOO_LARGE: crate::error::CosmosStatus = _;
        pub const CLIENT_NO_OVERLAPPING_FEED_RANGES_FOR_SESSION_TOKEN: crate::error::CosmosStatus = _;
        pub const CLIENT_NO_THROUGHPUT_OFFER_FOR_RESOURCE: crate::error::CosmosStatus = _;
        pub const CLIENT_OPAQUE_TOKEN_INVALID_FOR_CROSS_PARTITION_QUERY: crate::error::CosmosStatus = _;
        pub const CLIENT_ORDER_BY_COMPLEX_VALUE_UNSUPPORTED: crate::error::CosmosStatus = _;
        pub const CLIENT_PARTITION_KEY_EMPTY: crate::error::CosmosStatus = _;
        pub const CLIENT_PARTITION_KEY_NUMBER_NON_FINITE: crate::error::CosmosStatus = _;
        pub const CLIENT_PARTITION_KEY_TOO_MANY_COMPONENTS: crate::error::CosmosStatus = _;
        pub const CLIENT_PREFIX_PARTITION_KEY_REQUIRES_MULTIHASH: crate::error::CosmosStatus = _;
        pub const CLIENT_QUERY_PLAN_COMPLEX_PROJECTION_UNSUPPORTED: crate::error::CosmosStatus = _;
        pub const CLIENT_QUERY_PLAN_INVALID_TOP_OFFSET_LIMIT: crate::error::CosmosStatus = _;
        pub const CLIENT_QUERY_PLAN_PRODUCED_EMPTY_RANGES: crate::error::CosmosStatus = _;
        pub const CLIENT_QUERY_PLAN_RANGE_NOT_COVERED_BY_TOPOLOGY: crate::error::CosmosStatus = _;
        pub const CLIENT_QUERY_REWRITE_BODY_INVALID: crate::error::CosmosStatus = _;
        pub const CLIENT_READ_SESSION_NOT_AVAILABLE: crate::error::CosmosStatus = _;
        pub const CLIENT_REQUEST_URL_MISSING_HOST: crate::error::CosmosStatus = _;
        pub const CLIENT_REQUEST_URL_MISSING_KNOWN_PORT: crate::error::CosmosStatus = _;
        pub const CLIENT_REQWEST_FEATURE_REQUIRED: crate::error::CosmosStatus = _;
        pub const CLIENT_ROOT_NODE_CANNOT_REQUEST_SPLIT: crate::error::CosmosStatus = _;
        pub const CLIENT_SINGLETON_OPERATION_RETURNED_EMPTY_PAGE: crate::error::CosmosStatus = _;
        pub const CLIENT_SPLIT_RETRIES_EXHAUSTED: crate::error::CosmosStatus = _;
        pub const CLIENT_STREAMING_MERGE_SPLIT_REPLACEMENT_INVALID: crate::error::CosmosStatus = _;
        pub const CLIENT_THROUGHPUT_POLLER_INCOMPLETE: crate::error::CosmosStatus = _;
        pub const CLIENT_TOPOLOGY_PROVIDER_MISSING: crate::error::CosmosStatus = _;
        pub const CLIENT_TOPOLOGY_RESOLUTION_FAILED: crate::error::CosmosStatus = _;
        pub const CLIENT_UNKNOWN_CONSISTENCY_LEVEL: crate::error::CosmosStatus = _;
        pub const CLIENT_UNKNOWN_PRIORITY_LEVEL: crate::error::CosmosStatus = _;
        pub const CLIENT_UNSUPPORTED_QUERY_FEATURE: crate::error::CosmosStatus = _;
        pub const CLIENT_USER_AGENT_PROPERTY_INVALID: crate::error::CosmosStatus = _;
        pub const CLIENT_USER_AGENT_SUFFIX_INVALID: crate::error::CosmosStatus = _;
        pub const CLIENT_WRITE_FORBIDDEN: crate::error::CosmosStatus = _;
        pub const COMPLETING_PARTITION_MIGRATION: crate::error::CosmosStatus = _;
        pub const COMPLETING_SPLIT: crate::error::CosmosStatus = _;
        pub const CROSS_PARTITION_QUERY_NOT_SERVABLE: crate::error::CosmosStatus = _;
        pub const DATABASE_ACCOUNT_NOT_FOUND: crate::error::CosmosStatus = _;
        pub const NAME_CACHE_STALE: crate::error::CosmosStatus = _;
        pub const PARTITION_KEY_RANGE_GONE: crate::error::CosmosStatus = _;
        pub const READ_SESSION_NOT_AVAILABLE: crate::error::CosmosStatus = _;
        pub const RU_BUDGET_EXCEEDED: crate::error::CosmosStatus = _;
        pub const SERIALIZATION_REQUEST_BODY_INVALID: crate::error::CosmosStatus = _;
        pub const SERIALIZATION_RESPONSE_BODY_INVALID: crate::error::CosmosStatus = _;
        pub const SERVICE_ORDER_BY_ENVELOPE_INVALID: crate::error::CosmosStatus = _;
        pub const SERVICE_QUERY_PLAN_ORDER_BY_MISSING_REWRITTEN_QUERY: crate::error::CosmosStatus = _;
        pub const SERVICE_RETURNED_OBJECT_WITHOUT_RID: crate::error::CosmosStatus = _;
        pub const SERVICE_RETURNED_OFFER_WITHOUT_ID: crate::error::CosmosStatus = _;
        pub const TRANSPORT_BODY_READ_FAILED: crate::error::CosmosStatus = _;
        pub const TRANSPORT_CONNECTION_FAILED: crate::error::CosmosStatus = _;
        pub const TRANSPORT_DNS_FAILED: crate::error::CosmosStatus = _;
        pub const TRANSPORT_GENERATED_503: crate::error::CosmosStatus = _;
        pub const TRANSPORT_HTTP2_INCOMPATIBLE: crate::error::CosmosStatus = _;
        pub const TRANSPORT_IO_FAILED: crate::error::CosmosStatus = _;
        pub const WRITE_FORBIDDEN: crate::error::CosmosStatus = _;
        pub mod substatus {
            pub const AAD_TOKEN_EXPIRED: crate::error::SubStatusCode = _;
            pub const AUTHENTICATION_TOKEN_ACQUISITION_FAILED: crate::error::SubStatusCode = _;
            pub const CHANNEL_CLOSED: crate::error::SubStatusCode = _;
            pub const CLIENT_BUFFERED_QUERY_CONTINUATION_UNSUPPORTED: crate::error::SubStatusCode = _;
            pub const CLIENT_BUILD_RESPONSE_INVOKED_ON_FAILURE: crate::error::SubStatusCode = _;
            pub const CLIENT_CONNECTION_STRING_EMPTY: crate::error::SubStatusCode = _;
            pub const CLIENT_CONNECTION_STRING_MALFORMED_PART: crate::error::SubStatusCode = _;
            pub const CLIENT_CONNECTION_STRING_MISSING_ACCOUNT_KEY: crate::error::SubStatusCode = _;
            pub const CLIENT_CONTINUATION_TOKEN_AFTER_TRANSCODE_FAILURE: crate::error::SubStatusCode = _;
            pub const CLIENT_CONTINUATION_TOKEN_FETCH_IN_FLIGHT: crate::error::SubStatusCode = _;
            pub const CLIENT_CONTINUATION_TOKEN_INVALID_EPK_RANGE: crate::error::SubStatusCode = _;
            pub const CLIENT_CONTINUATION_TOKEN_NON_QUERY_OPERATION: crate::error::SubStatusCode = _;
            pub const CLIENT_CONTINUATION_TOKEN_ORDER_BY_STATE_INVALID: crate::error::SubStatusCode = _;
            pub const CLIENT_CONTINUATION_TOKEN_SAVED_RANGE_UNHONORED: crate::error::SubStatusCode = _;
            pub const CLIENT_CONTINUATION_TOKEN_SHAPE_MISMATCH: crate::error::SubStatusCode = _;
            pub const CLIENT_CPU_OVERLOAD: crate::error::SubStatusCode = _;
            pub const CLIENT_CROSS_PARTITION_FAN_OUT_EXCEEDED: crate::error::SubStatusCode = _;
            pub const CLIENT_DATABASE_ACCOUNT_NOT_FOUND: crate::error::SubStatusCode = _;
            pub const CLIENT_DISTINCT_VALUE_TOO_DEEPLY_NESTED: crate::error::SubStatusCode = _;
            pub const CLIENT_DRIVER_NOT_INITIALIZED: crate::error::SubStatusCode = _;
            pub const CLIENT_DUPLICATE_FAULT_INJECTION_RULE_ID: crate::error::SubStatusCode = _;
            pub const CLIENT_FEED_RANGE_REQUIRES_FANOUT_PIPELINE: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_CURSOR_BUSY: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_CURSOR_CLOSED: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_DELIVERY_LOST: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_FEED_EXHAUSTED: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_INVALID_HEADER: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_INVALID_OPTION_VALUE: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_INVALID_UTF8: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_NULL_ARGUMENT: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_OPERATION_CANCELLED: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_OPERATION_CONSUMED: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_PANIC: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_PRECONDITION_ALREADY_SET: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_QUEUE_FORMAT: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_QUEUE_FULL: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_QUEUE_SHUTDOWN: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_REPRESENTATION_UNSUPPORTED: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_RUNTIME_BUILD_FAILED: crate::error::SubStatusCode = _;
            pub const CLIENT_FFI_UNSUPPORTED_OPERATION_FOR_MUTATOR: crate::error::SubStatusCode = _;
            pub const CLIENT_GENERATED_401: crate::error::SubStatusCode = _;
            pub const CLIENT_HTTP_CLIENT_CONSTRUCTION_FAILED: crate::error::SubStatusCode = _;
            pub const CLIENT_IMDS_HTTP_CLIENT_CONSTRUCTION_FAILED: crate::error::SubStatusCode = _;
            pub const CLIENT_IMDS_REQWEST_FEATURE_REQUIRED: crate::error::SubStatusCode = _;
            pub const CLIENT_INVALID_ACCOUNT_ENDPOINT_URL: crate::error::SubStatusCode = _;
            pub const CLIENT_INVALID_URL: crate::error::SubStatusCode = _;
            pub const CLIENT_NO_THROUGHPUT_OFFER_FOR_RESOURCE: crate::error::SubStatusCode = _;
            pub const CLIENT_OPERATION_TIMEOUT: crate::error::SubStatusCode = _;
            pub const CLIENT_ORDER_BY_COMPLEX_VALUE_UNSUPPORTED: crate::error::SubStatusCode = _;
            pub const CLIENT_PARTITION_KEY_EMPTY: crate::error::SubStatusCode = _;
            pub const CLIENT_PARTITION_KEY_TOO_MANY_COMPONENTS: crate::error::SubStatusCode = _;
            pub const CLIENT_PREFIX_PARTITION_KEY_REQUIRES_MULTIHASH: crate::error::SubStatusCode = _;
            pub const CLIENT_QUERY_PLAN_INVALID_TOP_OFFSET_LIMIT: crate::error::SubStatusCode = _;
            pub const CLIENT_QUERY_PLAN_PRODUCED_EMPTY_RANGES: crate::error::SubStatusCode = _;
            pub const CLIENT_READ_SESSION_NOT_AVAILABLE: crate::error::SubStatusCode = _;
            pub const CLIENT_REQUEST_URL_MISSING_HOST: crate::error::SubStatusCode = _;
            pub const CLIENT_REQUEST_URL_MISSING_KNOWN_PORT: crate::error::SubStatusCode = _;
            pub const CLIENT_REQWEST_FEATURE_REQUIRED: crate::error::SubStatusCode = _;
            pub const CLIENT_ROOT_NODE_CANNOT_REQUEST_SPLIT: crate::error::SubStatusCode = _;
            pub const CLIENT_SINGLETON_OPERATION_RETURNED_EMPTY_PAGE: crate::error::SubStatusCode = _;
            pub const CLIENT_SPLIT_RETRIES_EXHAUSTED: crate::error::SubStatusCode = _;
            pub const CLIENT_STREAMING_MERGE_SPLIT_REPLACEMENT_INVALID: crate::error::SubStatusCode = _;
            pub const CLIENT_THREAD_STARVATION: crate::error::SubStatusCode = _;
            pub const CLIENT_THROUGHPUT_POLLER_INCOMPLETE: crate::error::SubStatusCode = _;
            pub const CLIENT_TOPOLOGY_PROVIDER_MISSING: crate::error::SubStatusCode = _;
            pub const CLIENT_TOPOLOGY_RESOLUTION_FAILED: crate::error::SubStatusCode = _;
            pub const CLIENT_UNKNOWN_CONSISTENCY_LEVEL: crate::error::SubStatusCode = _;
            pub const CLIENT_UNKNOWN_PRIORITY_LEVEL: crate::error::SubStatusCode = _;
            pub const CLIENT_UNSUPPORTED_QUERY_FEATURE: crate::error::SubStatusCode = _;
            pub const CLIENT_WRITE_FORBIDDEN: crate::error::SubStatusCode = _;
            pub const COLLECTION_CREATE_IN_PROGRESS: crate::error::SubStatusCode = _;
            pub const COLLECTION_RID_MISMATCH: crate::error::SubStatusCode = _;
            pub const COMPLETING_PARTITION_MIGRATION: crate::error::SubStatusCode = _;
            pub const COMPLETING_SPLIT: crate::error::SubStatusCode = _;
            pub const CROSS_PARTITION_QUERY_NOT_SERVABLE: crate::error::SubStatusCode = _;
            pub const DATABASE_ACCOUNT_NOT_FOUND: crate::error::SubStatusCode = _;
            #[cfg(feature = "unstable_dtx")]
            pub const DTC_ACCOUNT_CONFIG_FAILURE: crate::error::SubStatusCode = _;
            #[cfg(feature = "unstable_dtx")]
            pub const DTC_COORDINATOR_RACE_CONFLICT: crate::error::SubStatusCode = _;
            #[cfg(feature = "unstable_dtx")]
            pub const DTC_DISPATCH_FAILURE: crate::error::SubStatusCode = _;
            #[cfg(feature = "unstable_dtx")]
            pub const DTC_LEDGER_FAILURE: crate::error::SubStatusCode = _;
            #[cfg(feature = "unstable_dtx")]
            pub const DTC_OPERATION_ROLLED_BACK: crate::error::SubStatusCode = _;
            pub const HOT_PARTITION_KEY_THROTTLED: crate::error::SubStatusCode = _;
            pub const MALFORMED_CONTINUATION_TOKEN: crate::error::SubStatusCode = _;
            pub const NAME_CACHE_STALE: crate::error::SubStatusCode = _;
            pub const OWNER_RESOURCE_NOT_FOUND: crate::error::SubStatusCode = _;
            pub const PARTITION_KEY_MISMATCH: crate::error::SubStatusCode = _;
            pub const PARTITION_KEY_RANGE_GONE: crate::error::SubStatusCode = _;
            pub const READ_SESSION_NOT_AVAILABLE: crate::error::SubStatusCode = _;
            pub const RU_BUDGET_EXCEEDED: crate::error::SubStatusCode = _;
            pub const RU_BUDGET_EXCEEDED_FOR_MASTER: crate::error::SubStatusCode = _;
            pub const SERIALIZATION_REQUEST_BODY_INVALID: crate::error::SubStatusCode = _;
            pub const SERIALIZATION_RESPONSE_BODY_INVALID: crate::error::SubStatusCode = _;
            pub const SERVER_BARRIER_THROTTLED: crate::error::SubStatusCode = _;
            pub const SERVICE_RETURNED_OBJECT_WITHOUT_RID: crate::error::SubStatusCode = _;
            pub const SERVICE_RETURNED_OFFER_WITHOUT_ID: crate::error::SubStatusCode = _;
            pub const SYSTEM_RESOURCE_UNAVAILABLE: crate::error::SubStatusCode = _;
            pub const THROTTLE_DUE_TO_SPLIT: crate::error::SubStatusCode = _;
            pub const TRANSIT_TIMEOUT: crate::error::SubStatusCode = _;
            pub const TRANSPORT_BODY_READ_FAILED: crate::error::SubStatusCode = _;
            pub const TRANSPORT_CONNECTION_FAILED: crate::error::SubStatusCode = _;
            pub const TRANSPORT_DNS_FAILED: crate::error::SubStatusCode = _;
            pub const TRANSPORT_GENERATED_503: crate::error::SubStatusCode = _;
            pub const TRANSPORT_HTTP2_INCOMPATIBLE: crate::error::SubStatusCode = _;
            pub const TRANSPORT_IO_FAILED: crate::error::SubStatusCode = _;
            pub const UNKNOWN: crate::error::SubStatusCode = _;
            pub const WRITE_FORBIDDEN: crate::error::SubStatusCode = _;
        }
    }
}
#[cfg(feature = "fault_injection")]
pub mod fault_injection {
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct CustomResponse {
    }
    impl CustomResponse {
        pub fn body(&self) -> &[u8];
        pub fn headers(&self) -> &Headers;
        pub fn status_code(&self) -> StatusCode;
    }
    #[non_exhaustive]
    pub struct CustomResponseBuilder {
    }
    impl CustomResponseBuilder {
        pub fn build(self) -> CustomResponse;
        pub fn new(status_code: StatusCode) -> Self;
        pub fn with_body<impl Into<Vec<u8>>: Into<Vec<u8>>>(self, body: impl Into<Vec<u8>>) -> Self;
        pub fn with_header<impl Into<HeaderName>: Into<HeaderName>, impl Into<HeaderValue>: Into<HeaderValue>>(self, name: impl Into<HeaderName>, value: impl Into<HeaderValue>) -> Self;
        pub fn with_sub_status(self, code: u16) -> Self;
    }
    #[derive(Debug)]
    #[non_exhaustive]
    pub struct FaultClient {
    }
    #[async_trait]
    impl TransportClient for FaultClient {
        async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError>;
    }
    #[derive(Clone, Debug, Default)]
    #[non_exhaustive]
    pub struct FaultInjectionCondition {
    }
    impl FaultInjectionCondition {
        pub fn container_id(&self) -> Option<&str>;
        pub fn operation_type(&self) -> Option<FaultOperationType>;
        pub fn region(&self) -> Option<&Region>;
        pub fn transport_kind(&self) -> Option<TransportKind>;
    }
    #[derive(Default)]
    #[non_exhaustive]
    pub struct FaultInjectionConditionBuilder {
    }
    impl FaultInjectionConditionBuilder {
        pub fn build(self) -> FaultInjectionCondition;
        pub fn new() -> Self;
        pub fn with_container_id<impl Into<String>: Into<String>>(self, container_id: impl Into<String>) -> Self;
        pub fn with_operation_type(self, operation_type: FaultOperationType) -> Self;
        pub fn with_region(self, region: Region) -> Self;
        pub fn with_transport_kind(self, transport_kind: TransportKind) -> Self;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct FaultInjectionResult {
    }
    impl FaultInjectionResult {
        pub fn custom_response(&self) -> Option<&CustomResponse>;
        pub fn delay(&self) -> Option<Duration>;
        pub fn error_type(&self) -> Option<FaultInjectionErrorType>;
        pub fn probability(&self) -> f32;
    }
    #[non_exhaustive]
    pub struct FaultInjectionResultBuilder {
    }
    impl FaultInjectionResultBuilder {
        pub fn build(self) -> FaultInjectionResult;
        pub fn new() -> Self;
        pub fn with_custom_response(self, response: CustomResponse) -> Self;
        pub fn with_delay(self, delay: Duration) -> Self;
        pub fn with_error(self, error_type: FaultInjectionErrorType) -> Self;
        pub fn with_probability(self, probability: f32) -> Self;
    }
    impl Default for FaultInjectionResultBuilder {
        fn default() -> Self;
    }
    #[derive(Debug)]
    #[non_exhaustive]
    pub struct FaultInjectionRule {
    }
    impl FaultInjectionRule {
        pub fn condition(&self) -> &FaultInjectionCondition;
        pub fn disable(&self);
        pub fn enable(&self);
        pub fn end_time(&self) -> Option<Instant>;
        pub fn hit_count(&self) -> u32;
        pub fn hit_limit(&self) -> Option<u32>;
        pub fn id(&self) -> &str;
        pub fn is_enabled(&self) -> bool;
        pub fn result(&self) -> &FaultInjectionResult;
        pub fn start_time(&self) -> Option<Instant>;
    }
    #[non_exhaustive]
    pub struct FaultInjectionRuleBuilder {
    }
    impl FaultInjectionRuleBuilder {
        pub fn build(self) -> FaultInjectionRule;
        pub fn new<impl Into<String>: Into<String>>(id: impl Into<String>, result: FaultInjectionResult) -> Self;
        pub fn with_condition(self, condition: FaultInjectionCondition) -> Self;
        pub fn with_end_time(self, end_time: Instant) -> Self;
        pub fn with_hit_limit(self, hit_limit: u32) -> Self;
        pub fn with_result(self, result: FaultInjectionResult) -> Self;
        pub fn with_shared_state(self, enabled: Arc<AtomicBool>, hit_count: Arc<AtomicU32>) -> Self;
        pub fn with_start_time(self, start_time: Instant) -> Self;
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum FaultInjectionErrorType {
        InternalServerError,
        TooManyRequests,
        RetryWith,
        ReadSessionNotAvailable,
        Timeout,
        ServiceUnavailable,
        PartitionIsGone,
        WriteForbidden,
        DatabaseAccountNotFound,
        ConnectionError,
        ResponseTimeout,
        ResponseTimeoutAfterService,
    }
    impl Display for FaultInjectionErrorType {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl FromStr for FaultInjectionErrorType {
        type Err = CosmosError;
        fn from_str(s: &str) -> Result<Self, <Self as >::Err>;
    }
    #[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
    #[non_exhaustive]
    pub enum FaultInjectionEvaluation {
        Applied { rule_id: String },
        ProbabilityMiss { rule_id: String, probability: f32 },
        Disabled { rule_id: String },
        BeforeStartTime { rule_id: String },
        AfterEndTime { rule_id: String },
        HitLimitExhausted { rule_id: String, hit_count: u32, hit_limit: u32 },
        OperationMismatch { rule_id: String },
        RegionMismatch { rule_id: String },
        ContainerMismatch { rule_id: String },
        TransportKindMismatch { rule_id: String },
        Superseded { rule_id: String },
    }
    impl FaultInjectionEvaluation {
        pub fn rule_id(&self) -> &str;
        pub fn was_applied(&self) -> bool;
    }
    impl Display for FaultInjectionEvaluation {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl Eq for FaultInjectionEvaluation {
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum FaultOperationType {
        ReadItem,
        QueryItem,
        CreateItem,
        UpsertItem,
        ReplaceItem,
        DeleteItem,
        PatchItem,
        BatchItem,
        ChangeFeedItem,
        MetadataReadContainer,
        MetadataReadDatabaseAccount,
        MetadataQueryPlan,
        MetadataPartitionKeyRanges,
    }
    impl FaultOperationType {
        pub fn as_str(&self) -> &'static str;
        pub fn from_operation_and_resource(operation_type: &OperationType, resource_type: &ResourceType) -> Option<Self>;
    }
    impl Display for FaultOperationType {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl FromStr for FaultOperationType {
        type Err = CosmosError;
        fn from_str(s: &str) -> Result<Self, <Self as >::Err>;
    }
}
#[cfg(feature = "__internal_in_memory_emulator")]
pub mod in_memory_emulator {
    #[derive(Clone, Debug)]
    pub struct ContainerConfig {
    }
    impl ContainerConfig {
        pub fn build(self) -> crate::error::Result<Self>;
        pub fn new() -> Self;
        pub fn partition_count(&self) -> u32;
        pub fn partition_key_range_page_size(&self) -> Option<u32>;
        pub fn provisioned_throughput_ru(&self) -> Option<u64>;
        pub fn with_partition_count(self, count: u32) -> Self;
        pub fn with_partition_key_range_page_size(self, page_size: u32) -> Self;
        pub fn with_throughput(self, ru_per_second: u64) -> Self;
    }
    impl Default for ContainerConfig {
        fn default() -> Self;
    }
    #[derive(Clone, Debug, Eq)]
    pub struct EffectivePartitionKey(/* private fields */);
    impl EffectivePartitionKey {
        const MAX: Self = _;
        const MIN: Self = _;
        pub fn to_hex(&self) -> String;
    }
    impl Display for EffectivePartitionKey {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl Hash for EffectivePartitionKey {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H);
    }
    impl Ord for EffectivePartitionKey {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering;
    }
    impl PartialEq<&str> for EffectivePartitionKey {
        fn eq(&self, other: &&str) -> bool;
    }
    impl PartialEq<str> for EffectivePartitionKey {
        fn eq(&self, other: &str) -> bool;
    }
    impl PartialEq for EffectivePartitionKey {
        fn eq(&self, other: &Self) -> bool;
    }
    impl PartialOrd for EffectivePartitionKey {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering>;
    }
    impl Serialize for EffectivePartitionKey {
        fn serialize<S>(&self, serializer: S) -> Result<<S as >::Ok, <S as >::Error> where S: serde::Serializer;
    }
    impl TryFrom<&str> for EffectivePartitionKey {
        type Error = CosmosError;
        fn try_from(s: &str) -> Result<Self, <Self as >::Error>;
    }
    impl TryFrom<String> for EffectivePartitionKey {
        type Error = CosmosError;
        fn try_from(s: String) -> Result<Self, <Self as >::Error>;
    }
    impl<'de> Deserialize<'de> for EffectivePartitionKey {
        fn deserialize<D>(deserializer: D) -> Result<Self, <D as >::Error> where D: serde::Deserializer<'de>;
    }
    pub struct EmulatorStore {
    }
    impl EmulatorStore {
        pub fn add_region(&self, region: VirtualRegion, seeding: SeedingPolicy) -> crate::error::Result<()>;
        pub fn announce_failover(&self, region_name: &str) -> crate::error::Result<()>;
        pub fn begin_failover(&self, region_name: &str) -> crate::error::Result<()>;
        pub fn begin_region_removal(&self, region_name: &str) -> crate::error::Result<()>;
        pub fn cancel_region_removal(&self, region_name: &str) -> crate::error::Result<()>;
        pub fn complete_failover(&self);
        pub fn remove_region(&self, region_name: &str) -> crate::error::Result<()>;
        pub fn restore_region_write(&self, region_name: &str) -> crate::error::Result<()>;
        pub fn revoke_region_write(&self, region_name: &str) -> crate::error::Result<()>;
        pub fn set_failover_priorities(&self, order: &[&str]) -> crate::error::Result<()>;
        pub fn set_region_offline(&self, region_name: &str) -> crate::error::Result<()>;
        pub fn set_region_online(&self, region_name: &str) -> crate::error::Result<()>;
        pub fn set_write_mode(&self, mode: WriteMode);
        pub fn set_write_region(&self, region_name: &str) -> crate::error::Result<()>;
    }
    impl Debug for EmulatorStore {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    pub struct InMemoryEmulatorHttpClient {
    }
    impl InMemoryEmulatorHttpClient {
        pub fn new(config: VirtualAccountConfig) -> Self;
        pub fn runtime_builder(self: &Arc<Self>) -> crate::driver::CosmosDriverRuntimeBuilder;
        #[cfg(feature = "fault_injection")]
        pub fn runtime_builder_with_fault_rules(self: &Arc<Self>, rules: Vec<Arc<crate::fault_injection::FaultInjectionRule>>) -> crate::driver::CosmosDriverRuntimeBuilder;
        pub fn store(&self) -> Arc<EmulatorStore>;
        pub fn try_new(config: VirtualAccountConfig) -> crate::error::Result<Self>;
        pub fn with_request_observer(self, observer: Arc<dyn RequestObserver>) -> Self;
    }
    impl InMemoryEmulatorHttpClient {
        pub async fn execute_request(&self, request: &Request) -> crate::error::Result<AsyncRawResponse>;
    }
    impl Debug for InMemoryEmulatorHttpClient {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    #[derive(Clone)]
    pub struct ReplicationConfig {
    }
    impl ReplicationConfig {
        pub fn fixed(delay: Duration) -> Self;
        pub fn immediate() -> Self;
        pub fn is_immediate(&self) -> bool;
        pub fn max_buffered_replications(&self) -> usize;
        pub fn max_delay(&self) -> Duration;
        pub fn min_delay(&self) -> Duration;
        pub fn range(min: Duration, max: Duration) -> crate::error::Result<Self>;
        pub fn sample_delay(&self) -> Duration;
        pub fn with_jitter_seed(self, seed: u64) -> Self;
        pub fn with_max_buffered_replications(self, max: usize) -> Self;
        pub fn with_replication_delay_fn(self, f: std::sync::Arc<dyn Fn() -> std::time::Duration + Send + Sync>) -> Self;
    }
    impl Debug for ReplicationConfig {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl Default for ReplicationConfig {
        fn default() -> Self;
    }
    #[derive(Clone, Debug)]
    pub struct RequestUnitChargingModel {
        pub read_base_ru: f64,
        pub create_base_ru: f64,
        pub write_multiplier: f64,
        pub indexing_ru_per_property: f64,
    }
    impl RequestUnitChargingModel {
        pub fn compute_create_ru(&self, doc_size: usize, num_properties: usize) -> f64;
        pub fn compute_read_ru(&self, doc_size: usize) -> f64;
        pub fn compute_replace_or_delete_ru(&self, doc_size: usize, num_properties: usize) -> f64;
        pub fn count_properties(body: &serde_json::Value) -> usize;
    }
    impl Default for RequestUnitChargingModel {
        fn default() -> Self;
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct ResolvedRegion {
        pub name: String,
        pub status: RegionStatus,
    }
    #[derive(Clone, Debug)]
    pub struct TopologySnapshot {
        pub active: Vec<VirtualRegion>,
        pub write_mode: WriteMode,
        pub write_region: String,
        pub offline: std::collections::HashSet<String>,
        pub adding: std::collections::HashSet<String>,
        pub failing_over_from: Option<String>,
        pub next_write_region: Option<String>,
    }
    impl TopologySnapshot {
        pub fn advertised(&self) -> Vec<&VirtualRegion>;
        pub fn writable(&self, allow_multiple_write_locations: bool) -> Vec<&VirtualRegion>;
    }
    #[derive(Clone, Debug)]
    pub struct VirtualAccountConfig {
    }
    impl VirtualAccountConfig {
        pub fn active_region_names(&self) -> Vec<String>;
        pub fn active_regions(&self) -> Vec<VirtualRegion>;
        pub fn consistency(&self) -> ConsistencyLevel;
        pub fn cross_region_hedging_disabled(&self) -> Option<bool>;
        pub fn is_write_region(&self, region_name: &str) -> bool;
        pub fn new(regions: Vec<VirtualRegion>) -> crate::error::Result<Self>;
        pub fn per_partition_failover_enabled(&self) -> bool;
        pub fn region_for_url(&self, url: &Url) -> Option<ResolvedRegion>;
        pub fn region_id_for(&self, region_name: &str) -> u64;
        pub fn replication(&self) -> &ReplicationConfig;
        pub fn replication_for(&self, source: &str, target: &str) -> &ReplicationConfig;
        pub fn ru_model(&self) -> &RequestUnitChargingModel;
        pub fn set_cross_region_hedging_disabled(&self, disabled: Option<bool>);
        pub fn set_per_partition_failover(&self, enabled: bool);
        pub fn throttling_enabled(&self) -> bool;
        pub fn topology_snapshot(&self) -> TopologySnapshot;
        pub fn with_consistency(self, level: ConsistencyLevel) -> Self;
        pub fn with_continuous_backup(self, enabled: bool) -> Self;
        pub fn with_cross_region_hedging_disabled(self, disabled: bool) -> Self;
        pub fn with_per_partition_failover(self, enabled: bool) -> Self;
        pub fn with_replication_config(self, config: ReplicationConfig) -> Self;
        pub fn with_replication_override(self, source: &str, target: &str, config: ReplicationConfig) -> crate::error::Result<Self>;
        pub fn with_ru_model(self, model: RequestUnitChargingModel) -> Self;
        pub fn with_throttling_enabled(self, enabled: bool) -> Self;
        pub fn with_write_mode(self, mode: WriteMode) -> Self;
        pub fn write_mode(&self) -> WriteMode;
        pub fn write_region_name(&self) -> String;
    }
    #[derive(Clone, Debug)]
    pub struct VirtualRegion {
    }
    impl VirtualRegion {
        pub fn gateway_url(&self) -> &Url;
        pub fn name(&self) -> &str;
        pub fn new(name: &str, gateway_url: Url) -> Self;
        pub fn region_id(&self) -> u64;
        pub fn with_region_id(self, id: u64) -> Self;
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum ConsistencyLevel {
        Strong,
        BoundedStaleness,
        Session,
        ConsistentPrefix,
        Eventual,
    }
    impl ConsistencyLevel {
        pub fn as_str(&self) -> &str;
        pub fn is_session(&self) -> bool;
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum RegionStatus {
        Active,
        Draining,
        Offline,
        Retired,
    }
    impl RegionStatus {
        pub fn is_unavailable(&self) -> bool;
        pub fn is_unreachable(&self) -> bool;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub enum SeedingPolicy {
        #[default]
        Immediate,
        Delayed(std::time::Duration),
        HiddenUntilReady(std::time::Duration),
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum WriteMode {
        Single,
        Multi,
    }
    pub trait RequestObserver: Debug + Send + Sync {
        fn on_request(&self, request: &Request);
    }
    pub const DEFAULT_MAX_BUFFERED_REPLICATIONS: usize = 10_000;
}
pub mod models {
    pub use azure_data_cosmos_driver::models::effective_partition_key::EffectivePartitionKey;
    pub fn is_database_rid(rid: &str) -> bool;
    pub fn partition_key_bounds(partition_key: &crate::models::PartitionKey, definition: &crate::models::PartitionKeyDefinition) -> crate::error::Result<FeedRange>;
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct AccountReference(/* private fields */);
    impl AccountReference {
        pub fn auth(&self) -> &Credential;
        pub fn backup_endpoints(&self) -> &[Url];
        pub fn builder(endpoint: Url) -> AccountReferenceBuilder;
        pub fn endpoint(&self) -> &Url;
        pub fn with_account_key<impl Into<Secret>: Into<Secret>>(endpoint: Url, key: impl Into<Secret>) -> Self;
        pub fn with_backup_endpoints(self, endpoints: Vec<Url>) -> Self;
        pub fn with_credential(endpoint: Url, credential: Arc<dyn TokenCredential>) -> Self;
    }
    impl Eq for AccountReference {
    }
    impl From<AccountReference> for CosmosResourceReference {
        fn from(account: AccountReference) -> Self;
    }
    impl Hash for AccountReference {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H);
    }
    impl PartialEq for AccountReference {
        fn eq(&self, other: &Self) -> bool;
    }
    #[derive(Debug)]
    #[non_exhaustive]
    pub struct AccountReferenceBuilder {
    }
    impl AccountReferenceBuilder {
        pub fn auth(self, credential: Credential) -> Self;
        pub fn build(self) -> crate::error::Result<AccountReference>;
        pub fn credential(self, credential: Arc<dyn TokenCredential>) -> Self;
        pub fn endpoint(self, endpoint: Url) -> Self;
        pub fn master_key<impl Into<Secret>: Into<Secret>>(self, key: impl Into<Secret>) -> Self;
        pub fn new(endpoint: Url) -> Self;
        pub fn with_backup_endpoints(self, endpoints: Vec<Url>) -> Self;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq, serde::Deserialize, serde::Serialize)]
    #[serde(transparent)]
    pub struct ActivityId(/* private fields */);
    impl ActivityId {
        pub fn as_str(&self) -> &str;
        pub const fn from_static(value: &'static str) -> Self;
        pub fn from_string(value: String) -> Self;
        pub fn new_uuid() -> Self;
    }
    impl AsRef<str> for ActivityId {
        fn as_ref(&self) -> &str;
    }
    impl Display for ActivityId {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl From<&str> for ActivityId {
        fn from(value: &str) -> Self;
    }
    impl From<String> for ActivityId {
        fn from(value: String) -> Self;
    }
    impl FromStr for ActivityId {
        type Err = Infallible;
        fn from_str(s: &str) -> Result<Self, <Self as >::Err>;
    }
    #[derive(Clone, Debug, Default, serde::Serialize)]
    #[non_exhaustive]
    #[serde(rename_all = "camelCase")]
    pub struct AutoscaleAutoUpgradePolicy {
        #[serde(skip_serializing_if = "Option::is_none")]
        pub throughput_policy: Option<AutoscaleThroughputPolicy>,
    }
    #[derive(Clone, Debug, Default, serde::Serialize)]
    #[non_exhaustive]
    #[serde(rename_all = "camelCase")]
    pub struct AutoscaleThroughputPolicy {
        pub increment_percent: u32,
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct ConnectionString {
    }
    impl ConnectionString {
        pub fn account_endpoint(&self) -> &str;
        pub fn account_key(&self) -> &Secret;
    }
    impl FromStr for ConnectionString {
        type Err = CosmosError;
        fn from_str(connection_string: &str) -> Result<Self, <Self as >::Err>;
    }
    impl TryFrom<&Secret> for ConnectionString {
        type Error = CosmosError;
        fn try_from(secret: &Secret) -> Result<Self, <Self as >::Error>;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct ContainerReference(/* private fields */);
    impl ContainerReference {
        pub fn account(&self) -> &AccountReference;
        pub fn base_path(&self) -> &str;
        pub fn database_name(&self) -> Option<&str>;
        pub fn database_rid(&self) -> &str;
        pub fn is_by_rid(&self) -> bool;
        pub fn name(&self) -> &str;
        pub fn name_based_path(&self) -> Option<&str>;
        pub fn partition_key_definition(&self) -> &crate::models::PartitionKeyDefinition;
        pub fn rid(&self) -> &str;
        pub fn rid_based_path(&self) -> &str;
    }
    impl Eq for ContainerReference {
    }
    impl Hash for ContainerReference {
        fn hash<H: Hasher>(&self, state: &mut H);
    }
    impl PartialEq for ContainerReference {
        fn eq(&self, other: &Self) -> bool;
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct ContinuationToken(/* private fields */);
    impl ContinuationToken {
        pub fn as_str(&self) -> &str;
        pub fn from_string(token: String) -> Self;
    }
    impl Serialize for ContinuationToken {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<<S as >::Ok, <S as >::Error>;
    }
    impl<'de> Deserialize<'de> for ContinuationToken {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, <D as >::Error>;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct CosmosOperation {
    }
    impl CosmosOperation {
        pub fn allows_ambiguous_outcome_retry(&self) -> bool;
        pub fn batch(container: ContainerReference, partition_key: PartitionKey) -> Self;
        pub fn body(&self) -> Option<&[u8]>;
        pub fn change_feed(container: ContainerReference, target: Option<FeedRange>) -> Self;
        pub fn change_feed_all_versions_and_deletes(container: ContainerReference, target: Option<FeedRange>) -> Self;
        pub fn change_feed_start(&self) -> Option<&ChangeFeedStartFrom>;
        pub fn container(&self) -> Option<&ContainerReference>;
        pub fn create_container(database: DatabaseReference) -> Self;
        pub fn create_database(account: AccountReference) -> Self;
        pub fn create_item(item: ItemReference) -> Self;
        pub fn db_operation_name(&self) -> Option<&'static str>;
        pub fn delete_by_partition_key(container: ContainerReference, partition_key: PartitionKey) -> Self;
        pub fn delete_container(container: ContainerReference) -> Self;
        pub fn delete_database(database: DatabaseReference) -> Self;
        pub fn delete_item(item: ItemReference) -> Self;
        #[cfg(feature = "unstable_dtx")]
        pub fn distributed_transaction(account: AccountReference, transaction_type: crate::models::DistributedTransactionType) -> Self;
        pub fn is_change_feed(&self) -> bool;
        pub fn is_idempotent(&self) -> bool;
        pub fn is_patch_sub_operation(&self) -> bool;
        pub fn is_read_only(&self) -> bool;
        pub fn is_trivial(&self) -> bool;
        pub fn operation_type(&self) -> OperationType;
        pub fn partition_key(&self) -> Option<&PartitionKey>;
        pub fn patch_item(item: ItemReference) -> Self;
        pub fn patch_max_attempts(&self) -> Option<std::num::NonZeroU8>;
        pub fn patch_tracking_capacity(&self) -> Option<std::num::NonZeroU16>;
        pub fn patch_tracking_id(&self) -> Option<crate::models::PatchTrackingId>;
        pub fn patch_tracking_retention_seconds(&self) -> Option<std::num::NonZeroU32>;
        pub fn precondition(&self) -> Option<&Precondition>;
        pub fn query_containers(database: DatabaseReference) -> Self;
        pub fn query_databases(account: AccountReference) -> Self;
        pub fn query_items(container: ContainerReference, target: Option<FeedRange>) -> Self;
        pub fn query_offers(account: AccountReference) -> Self;
        pub fn query_plan(container: ContainerReference, supported_query_features: Cow<'static, str>) -> Self;
        pub fn read_all_containers(database: DatabaseReference) -> Self;
        pub fn read_all_databases(account: AccountReference) -> Self;
        pub fn read_all_items(container: ContainerReference, partition_key: PartitionKey) -> Self;
        pub fn read_all_items_cross_partition(container: ContainerReference) -> Self;
        pub fn read_container(container: ContainerReference) -> Self;
        pub fn read_container_by_name<impl Into<std::borrow::Cow<'static, str>>: Into<std::borrow::Cow<'static, str>>>(database: DatabaseReference, container_name: impl Into<std::borrow::Cow<'static, str>>) -> Self;
        pub fn read_container_by_rid<impl Into<std::borrow::Cow<'static, str>>: Into<std::borrow::Cow<'static, str>>, impl Into<std::borrow::Cow<'static, str>>: Into<std::borrow::Cow<'static, str>>>(account: AccountReference, db_rid: impl Into<std::borrow::Cow<'static, str>>, container_rid: impl Into<std::borrow::Cow<'static, str>>) -> Self;
        pub fn read_database(database: DatabaseReference) -> Self;
        pub fn read_item(item: ItemReference) -> Self;
        pub fn read_many<impl Into<crate::read_many::ItemSelector>: Into<crate::read_many::ItemSelector>>(container: ContainerReference, selection: impl Into<crate::read_many::ItemSelector>) -> Self;
        pub fn read_offer<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(account: AccountReference, offer_id: impl Into<Cow<'static, str>>) -> Self;
        pub fn replace_container(container: ContainerReference) -> Self;
        pub fn replace_item(item: ItemReference) -> Self;
        pub fn replace_offer<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(account: AccountReference, offer_id: impl Into<Cow<'static, str>>) -> Self;
        pub fn request_headers(&self) -> &CosmosRequestHeaders;
        pub fn resource_type(&self) -> ResourceType;
        pub fn target(&self) -> Option<&FeedRange>;
        pub fn upsert_item(item: ItemReference) -> Self;
        pub fn with_activity_id(self, activity_id: crate::models::ActivityId) -> Self;
        pub fn with_body(self, body: Vec<u8>) -> Self;
        pub fn with_change_feed_start(self, start_from: ChangeFeedStartFrom) -> Self;
        pub fn with_if_modified_since(self, value: String) -> Self;
        pub fn with_max_item_count(self, max_item_count: crate::models::MaxItemCountHint) -> Self;
        pub fn with_patch_max_attempts(self, max_attempts: std::num::NonZeroU8) -> Self;
        pub fn with_patch_tracking_capacity(self, capacity: std::num::NonZeroU16) -> Self;
        pub fn with_patch_tracking_id(self, tracking_id: crate::models::PatchTrackingId) -> Self;
        pub fn with_patch_tracking_retention_seconds(self, retention_seconds: std::num::NonZeroU32) -> Self;
        pub fn with_populate_index_metrics(self, enabled: bool) -> Self;
        pub fn with_populate_query_metrics(self, enabled: bool) -> Self;
        pub fn with_precondition(self, precondition: Precondition) -> Self;
        pub fn with_request_headers(self, headers: CosmosRequestHeaders) -> Self;
        pub fn with_session_token<impl Into<crate::models::SessionToken>: Into<crate::models::SessionToken>>(self, session_token: impl Into<crate::models::SessionToken>) -> Self;
        pub fn with_supported_serialization_formats<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(self, formats: impl Into<Cow<'static, str>>) -> Self;
    }
    #[derive(Clone, Debug, Default)]
    #[non_exhaustive]
    pub struct CosmosRequestHeaders {
        pub activity_id: Option<crate::models::ActivityId>,
        pub session_token: Option<crate::models::SessionToken>,
        pub precondition: Option<crate::models::Precondition>,
        pub offer_throughput: Option<u64>,
        pub offer_autopilot_settings: Option<OfferAutoscaleSettings>,
        pub max_item_count: Option<MaxItemCountHint>,
        pub incremental_feed: bool,
        pub full_fidelity_feed: bool,
        pub changefeed_wire_format_version: bool,
        pub if_modified_since: Option<String>,
        pub populate_index_metrics: Option<bool>,
        pub populate_query_metrics: Option<bool>,
        pub enable_cross_partition_query: bool,
        pub supported_query_features: Option<std::borrow::Cow<'static, str>>,
        pub supported_serialization_formats: Option<std::borrow::Cow<'static, str>>,
    }
    impl CosmosRequestHeaders {
        pub fn new() -> Self;
    }
    #[derive(Clone, Debug)]
    pub struct CosmosResourceReference {
    }
    impl CosmosResourceReference {
        pub fn account(&self) -> &AccountReference;
        pub fn container(&self) -> Option<&ContainerReference>;
        pub fn into_feed_reference(self) -> Self;
        pub fn link_for_signing(&self) -> String;
        pub fn request_path(&self) -> String;
        pub fn resource_type(&self) -> ResourceType;
        pub fn with_name(self, name: Cow<'static, str>) -> Self;
        pub fn with_resource_type(self, resource_type: ResourceType) -> Self;
        pub fn with_rid(self, rid: Cow<'static, str>) -> Self;
    }
    impl Display for CosmosResourceReference {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl From<ContainerReference> for CosmosResourceReference {
        fn from(container: ContainerReference) -> Self;
    }
    impl From<DatabaseReference> for CosmosResourceReference {
        fn from(database: DatabaseReference) -> Self;
    }
    impl From<ItemReference> for CosmosResourceReference {
        fn from(item: ItemReference) -> Self;
    }
    impl From<StoredProcedureReference> for CosmosResourceReference {
        fn from(sp: StoredProcedureReference) -> Self;
    }
    impl From<TriggerReference> for CosmosResourceReference {
        fn from(trigger: TriggerReference) -> Self;
    }
    impl From<UdfReference> for CosmosResourceReference {
        fn from(udf: UdfReference) -> Self;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct CosmosResponse {
    }
    impl CosmosResponse {
        pub fn body(&self) -> &ResponseBody;
        pub fn diagnostics(&self) -> Arc<DiagnosticsContext>;
        pub fn diagnostics_ref(&self) -> &Arc<DiagnosticsContext>;
        pub fn headers(&self) -> &CosmosResponseHeaders;
        pub fn into_body(self) -> ResponseBody;
        pub fn patch_tracking_id(&self) -> Option<PatchTrackingId>;
        pub fn serving_region(&self) -> Option<Region>;
        pub fn status(&self) -> CosmosStatus;
    }
    #[derive(Clone, Debug, Default)]
    #[non_exhaustive]
    pub struct CosmosResponseHeaders {
        pub activity_id: Option<crate::models::ActivityId>,
        pub request_charge: Option<crate::models::RequestCharge>,
        pub session_token: Option<crate::models::SessionToken>,
        pub etag: Option<azure_core::http::Etag>,
        pub continuation: Option<String>,
        pub item_count: Option<u32>,
        pub substatus: Option<crate::models::SubStatusCode>,
        pub index_metrics: Option<String>,
        pub query_metrics: Option<String>,
        pub server_duration_ms: Option<f64>,
        pub lsn: Option<u64>,
        pub item_lsn: Option<u64>,
        pub offer_replace_pending: Option<bool>,
        pub retry_after_ms: Option<u64>,
        pub correlated_activity_id: Option<String>,
        pub transport_request_id: Option<u32>,
        pub global_committed_lsn: Option<i64>,
        pub quorum_acked_lsn: Option<i64>,
        pub quorum_acked_local_lsn: Option<i64>,
        pub local_lsn: Option<u64>,
        pub item_local_lsn: Option<u64>,
        pub number_of_read_regions: Option<u32>,
        pub last_state_change_utc: Option<String>,
        pub gateway_version: Option<String>,
        pub service_version: Option<String>,
        pub resource_quota: Option<String>,
        pub resource_usage: Option<String>,
        pub has_tentative_writes: Option<bool>,
        pub partition_key_range_id: Option<String>,
        pub internal_partition_id: Option<String>,
        pub log_results: Option<String>,
        pub collection_index_transformation_progress: Option<i64>,
        pub collection_lazy_indexing_progress: Option<i64>,
        #[cfg(feature = "unstable_dtx")]
        pub distributed_transaction_idempotency_token: Option<uuid::Uuid>,
    }
    impl CosmosResponseHeaders {
        pub fn from_headers(headers: &Headers) -> Self;
        pub fn new() -> Self;
        pub fn to_raw_headers(&self) -> Headers;
    }
    #[derive(Clone, Copy, Eq, Hash, PartialEq)]
    pub struct CosmosStatus {
    }
    impl CosmosStatus {
        pub fn is_bad_request(&self) -> bool;
        pub fn is_conflict(&self) -> bool;
        pub fn is_database_account_not_found(&self) -> bool;
        pub fn is_forbidden(&self) -> bool;
        pub fn is_gone(&self) -> bool;
        pub fn is_not_found(&self) -> bool;
        pub fn is_partition_key_range_gone(&self) -> bool;
        pub fn is_precondition_failed(&self) -> bool;
        pub fn is_read_session_not_available(&self) -> bool;
        pub fn is_retry_with(&self) -> bool;
        pub fn is_service_unavailable(&self) -> bool;
        pub fn is_success(&self) -> bool;
        pub fn is_throttled(&self) -> bool;
        pub fn is_timeout(&self) -> bool;
        pub fn is_transient(&self) -> bool;
        pub fn is_transport_generated_503(&self) -> bool;
        pub fn is_unauthorized(&self) -> bool;
        pub fn is_write_forbidden(&self) -> bool;
        pub fn name(&self) -> Option<&'static str>;
        pub fn new(status_code: StatusCode) -> Self;
        pub fn status_code(&self) -> StatusCode;
        pub fn sub_status(&self) -> Option<SubStatusCode>;
        pub fn with_sub_status(self, sub_status_code: u16) -> Self;
    }
    impl Debug for CosmosStatus {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl Display for CosmosStatus {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl From<CosmosStatus> for azure_core::http::StatusCode {
        fn from(s: CosmosStatus) -> Self;
    }
    impl From<CosmosStatus> for u16 {
        fn from(s: CosmosStatus) -> Self;
    }
    impl PartialEq<CosmosStatus> for azure_core::http::StatusCode {
        fn eq(&self, other: &CosmosStatus) -> bool;
    }
    impl PartialEq<StatusCode> for CosmosStatus {
        fn eq(&self, other: &StatusCode) -> bool;
    }
    impl Serialize for CosmosStatus {
        fn serialize<S>(&self, serializer: S) -> Result<<S as >::Ok, <S as >::Error> where S: serde::Serializer;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct DatabaseReference(/* private fields */);
    impl DatabaseReference {
        pub fn account(&self) -> &AccountReference;
        pub fn from_name<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(account: AccountReference, name: impl Into<Cow<'static, str>>) -> Self;
        pub fn from_rid<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(account: AccountReference, rid: impl Into<Cow<'static, str>>) -> Self;
        pub fn is_by_name(&self) -> bool;
        pub fn is_by_rid(&self) -> bool;
        pub fn name(&self) -> Option<&str>;
        pub fn name_based_path(&self) -> Option<String>;
        pub fn rid(&self) -> Option<&str>;
        pub fn rid_based_path(&self) -> Option<String>;
    }
    #[cfg(feature = "unstable_dtx")]
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct DistributedTransactionOperation {
        pub kind: DistributedTransactionOperationKind,
        pub target: DistributedTransactionTarget,
        pub resource_body: Option<azure_core::Bytes>,
        pub session_token: Option<crate::models::SessionToken>,
        pub precondition: Option<crate::models::Precondition>,
        pub patch_filter_predicate: Option<std::borrow::Cow<'static, str>>,
    }
    #[cfg(feature = "unstable_dtx")]
    impl DistributedTransactionOperation {
        pub fn new(kind: DistributedTransactionOperationKind, target: DistributedTransactionTarget) -> Self;
        pub fn with_patch_filter_predicate<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(self, predicate: impl Into<Cow<'static, str>>) -> Self;
        pub fn with_precondition(self, precondition: Precondition) -> Self;
        pub fn with_resource_body<impl Into<Bytes>: Into<Bytes>>(self, body: impl Into<Bytes>) -> Self;
        pub fn with_session_token<impl Into<SessionToken>: Into<SessionToken>>(self, session_token: impl Into<SessionToken>) -> Self;
    }
    #[cfg(feature = "unstable_dtx")]
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct DistributedTransactionOperationResult {
        pub raw_response: serde_json::Map<String, serde_json::Value>,
        pub index: usize,
        pub status_code: azure_core::http::StatusCode,
        pub sub_status_code: Option<crate::models::SubStatusCode>,
        pub etag: Option<azure_core::http::Etag>,
        pub session_token: Option<crate::models::SessionToken>,
        pub partition_key_range_id: Option<String>,
        pub request_charge: Option<crate::models::RequestCharge>,
        pub resource_body: DistributedTransactionResultBody,
    }
    #[cfg(feature = "unstable_dtx")]
    impl DistributedTransactionOperationResult {
        pub fn is_completed_status_code(&self) -> bool;
        pub fn is_success_status_code(&self) -> bool;
    }
    #[cfg(feature = "unstable_dtx")]
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct DistributedTransactionRequest {
        pub transaction_type: DistributedTransactionType,
        pub operations: Vec<DistributedTransactionOperation>,
        pub idempotency_token: uuid::Uuid,
    }
    #[cfg(feature = "unstable_dtx")]
    impl DistributedTransactionRequest {
        pub fn new(transaction_type: DistributedTransactionType, operations: Vec<DistributedTransactionOperation>) -> Self;
        pub fn serialize_body(&self) -> crate::error::Result<Vec<u8>>;
    }
    #[cfg(feature = "unstable_dtx")]
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct DistributedTransactionResponse {
        pub status_code: azure_core::http::StatusCode,
        pub sub_status_code: Option<crate::models::SubStatusCode>,
        pub operation_results: Vec<DistributedTransactionOperationResult>,
        pub idempotency_token: uuid::Uuid,
        pub headers: crate::models::CosmosResponseHeaders,
        pub activity_id: Option<crate::models::ActivityId>,
        pub request_charge: Option<crate::models::RequestCharge>,
        pub retry_after_ms: Option<u64>,
        pub diagnostics: Option<std::sync::Arc<crate::diagnostics::DiagnosticsContext>>,
        pub is_retriable: bool,
        pub diagnostic_string: Option<String>,
        pub error_message: Option<String>,
    }
    #[cfg(feature = "unstable_dtx")]
    impl DistributedTransactionResponse {
        pub fn from_body(status_code: azure_core::http::StatusCode, sub_status_code: Option<crate::models::SubStatusCode>, body: &[u8], operation_count: usize, idempotency_token: Uuid) -> Self;
        pub fn is_completed_status_code(&self) -> bool;
        pub fn is_empty(&self) -> bool;
        pub fn is_success_status_code(&self) -> bool;
        pub fn len(&self) -> usize;
    }
    #[cfg(feature = "unstable_dtx")]
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct DistributedTransactionTarget {
        pub container: crate::models::ContainerReference,
        pub partition_key: crate::models::PartitionKey,
        pub id: std::borrow::Cow<'static, str>,
    }
    #[cfg(feature = "unstable_dtx")]
    impl DistributedTransactionTarget {
        pub fn new<impl Into<PartitionKey>: Into<PartitionKey>, impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(container: ContainerReference, partition_key: impl Into<PartitionKey>, id: impl Into<Cow<'static, str>>) -> Self;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    pub struct FeedRange(/* private fields */);
    impl FeedRange {
        pub fn for_partition(partition_key: PartitionKey, definition: &PartitionKeyDefinition) -> Self;
        pub fn full() -> Self;
        pub fn is_logical_partition(&self) -> bool;
        pub fn is_subset_of(&self, other: &FeedRange) -> bool;
        pub fn max_exclusive(&self) -> &EffectivePartitionKey;
        pub fn min_inclusive(&self) -> &EffectivePartitionKey;
        pub fn new(min_inclusive: EffectivePartitionKey, max_exclusive: EffectivePartitionKey) -> crate::error::Result<Self>;
        pub fn overlaps(&self, other: &FeedRange) -> bool;
    }
    impl Display for FeedRange {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl FromStr for FeedRange {
        type Err = CosmosError;
        fn from_str(s: &str) -> Result<Self, <Self as >::Err>;
    }
    impl Serialize for FeedRange {
        fn serialize<S>(&self, serializer: S) -> Result<<S as >::Ok, <S as >::Error> where S: serde::Serializer;
    }
    impl TryFrom<&PartitionKeyRange> for FeedRange {
        type Error = CosmosError;
        fn try_from(pkr: &PartitionKeyRange) -> Result<Self, <Self as >::Error>;
    }
    impl<'de> Deserialize<'de> for FeedRange {
        fn deserialize<D>(deserializer: D) -> Result<Self, <D as >::Error> where D: serde::Deserializer<'de>;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct ItemReference(/* private fields */);
    impl ItemReference {
        pub fn account(&self) -> &AccountReference;
        pub fn container(&self) -> &ContainerReference;
        pub fn from_name<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(container: &ContainerReference, partition_key: PartitionKey, item_name: impl Into<Cow<'static, str>>) -> Self;
        pub fn from_rid<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(container: &ContainerReference, partition_key: PartitionKey, item_rid: impl Into<Cow<'static, str>>) -> Self;
        pub fn is_by_name(&self) -> bool;
        pub fn is_by_rid(&self) -> bool;
        pub fn name(&self) -> Option<&str>;
        pub fn partition_key(&self) -> &PartitionKey;
        pub fn resource_link(&self) -> &str;
        pub fn rid(&self) -> Option<&str>;
    }
    #[derive(Clone, Debug, Default, serde::Serialize)]
    #[non_exhaustive]
    #[serde(rename_all = "camelCase")]
    pub struct OfferAutoscaleSettings {
        pub max_throughput: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub auto_upgrade_policy: Option<AutoscaleAutoUpgradePolicy>,
    }
    impl OfferAutoscaleSettings {
        pub fn new(max_throughput: u64) -> Self;
        pub fn with_increment_percent(self, increment_percent: u32) -> Self;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct PartitionKey(/* private fields */);
    impl PartitionKey {
        const NULL: PartitionKeyValue = PartitionKeyValue::NULL;
        const UNDEFINED: PartitionKeyValue = PartitionKeyValue::UNDEFINED;
        pub fn is_empty(&self) -> bool;
        pub fn len(&self) -> usize;
        pub fn values(&self) -> &[PartitionKeyValue];
    }
    impl AsHeaders for PartitionKey {
        type Error = CosmosError;
        type Iter = IntoIter<(HeaderName, HeaderValue)>;
        fn as_headers(&self) -> Result<<Self as >::Iter, <Self as >::Error>;
    }
    impl TryFrom<Option<f32>> for PartitionKey {
        type Error = CosmosError;
        fn try_from(value: Option<f32>) -> Result<Self, <Self as >::Error>;
    }
    impl TryFrom<Option<f64>> for PartitionKey {
        type Error = CosmosError;
        fn try_from(value: Option<f64>) -> Result<Self, <Self as >::Error>;
    }
    impl TryFrom<Vec<PartitionKeyValue>> for PartitionKey {
        type Error = CosmosError;
        fn try_from(values: Vec<PartitionKeyValue>) -> Result<Self, <Self as >::Error>;
    }
    impl TryFrom<f32> for PartitionKey {
        type Error = CosmosError;
        fn try_from(value: f32) -> Result<Self, <Self as >::Error>;
    }
    impl TryFrom<f64> for PartitionKey {
        type Error = CosmosError;
        fn try_from(value: f64) -> Result<Self, <Self as >::Error>;
    }
    impl<T1, T2, T3> From<(T1, T2, T3)> for PartitionKey where T1: Into<PartitionKeyValue>, T2: Into<PartitionKeyValue>, T3: Into<PartitionKeyValue> {
        fn from((v1, v2, v3): (T1, T2, T3)) -> Self;
    }
    impl<T1, T2> From<(T1, T2)> for PartitionKey where T1: Into<PartitionKeyValue>, T2: Into<PartitionKeyValue> {
        fn from((v1, v2): (T1, T2)) -> Self;
    }
    impl<T: Into<PartitionKeyValue>> From<T> for PartitionKey {
        fn from(value: T) -> Self;
    }
    #[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
    #[non_exhaustive]
    #[serde(rename_all = "camelCase")]
    pub struct PartitionKeyDefinition {
    }
    impl PartitionKeyDefinition {
        pub fn is_complete(&self, pk: &PartitionKey) -> bool;
        pub fn kind(&self) -> PartitionKeyKind;
        pub fn new(paths: Vec<Cow<'static, str>>) -> Self;
        pub fn paths(&self) -> &[Cow<'static, str>];
        pub fn version(&self) -> PartitionKeyVersion;
        pub fn with_kind(self, kind: PartitionKeyKind) -> Self;
        pub fn with_version(self, version: PartitionKeyVersion) -> Self;
    }
    impl From<&str> for PartitionKeyDefinition {
        fn from(value: &str) -> Self;
    }
    impl From<String> for PartitionKeyDefinition {
        fn from(value: String) -> Self;
    }
    impl<'de> Deserialize<'de> for PartitionKeyDefinition {
        fn deserialize<D>(deserializer: D) -> Result<Self, <D as >::Error> where D: serde::Deserializer<'de>;
    }
    impl<S1: Into<String>, S2: Into<String>, S3: Into<String>> From<(S1, S2, S3)> for PartitionKeyDefinition {
        fn from(value: (S1, S2, S3)) -> Self;
    }
    impl<S1: Into<String>, S2: Into<String>> From<(S1, S2)> for PartitionKeyDefinition {
        fn from(value: (S1, S2)) -> Self;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    pub struct PartitionKeyRangeReference {
    }
    impl PartitionKeyRangeReference {
        pub fn account(&self) -> &AccountReference;
        pub fn container(&self) -> &ContainerReference;
        pub fn from_range_id<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(container: &ContainerReference, range_id: impl Into<Cow<'static, str>>) -> Self;
        pub fn range_id(&self) -> &str;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct PartitionKeyValue(/* private fields */);
    impl PartitionKeyValue {
        const INFINITY: Self = _;
        const NULL: Self = _;
        const UNDEFINED: Self = _;
    }
    impl From<&'static str> for PartitionKeyValue {
        fn from(value: &'static str) -> Self;
    }
    impl From<&String> for PartitionKeyValue {
        fn from(value: &String) -> Self;
    }
    impl From<Cow<'static, str>> for PartitionKeyValue {
        fn from(value: Cow<'static, str>) -> Self;
    }
    impl From<String> for PartitionKeyValue {
        fn from(value: String) -> Self;
    }
    impl From<bool> for PartitionKeyValue {
        fn from(value: bool) -> Self;
    }
    impl From<i16> for PartitionKeyValue {
        fn from(value: i16) -> Self;
    }
    impl From<i32> for PartitionKeyValue {
        fn from(value: i32) -> Self;
    }
    impl From<i64> for PartitionKeyValue {
        fn from(value: i64) -> Self;
    }
    impl From<i8> for PartitionKeyValue {
        fn from(value: i8) -> Self;
    }
    impl From<isize> for PartitionKeyValue {
        fn from(value: isize) -> Self;
    }
    impl From<u16> for PartitionKeyValue {
        fn from(value: u16) -> Self;
    }
    impl From<u32> for PartitionKeyValue {
        fn from(value: u32) -> Self;
    }
    impl From<u64> for PartitionKeyValue {
        fn from(value: u64) -> Self;
    }
    impl From<u8> for PartitionKeyValue {
        fn from(value: u8) -> Self;
    }
    impl From<usize> for PartitionKeyValue {
        fn from(value: usize) -> Self;
    }
    impl TryFrom<Option<f32>> for PartitionKeyValue {
        type Error = CosmosError;
        fn try_from(value: Option<f32>) -> Result<Self, <Self as >::Error>;
    }
    impl TryFrom<Option<f64>> for PartitionKeyValue {
        type Error = CosmosError;
        fn try_from(value: Option<f64>) -> Result<Self, <Self as >::Error>;
    }
    impl TryFrom<f32> for PartitionKeyValue {
        type Error = CosmosError;
        fn try_from(value: f32) -> Result<Self, <Self as >::Error>;
    }
    impl TryFrom<f64> for PartitionKeyValue {
        type Error = CosmosError;
        fn try_from(value: f64) -> Result<Self, <Self as >::Error>;
    }
    impl<T: Into<PartitionKeyValue>> From<Option<T>> for PartitionKeyValue {
        fn from(value: Option<T>) -> Self;
    }
    #[derive(Clone, Debug, Default, PartialEq, serde::Deserialize, serde::Serialize)]
    #[non_exhaustive]
    pub struct PatchInstructions {
        pub operations: Vec<PatchOperation>,
    }
    impl PatchInstructions {
        pub fn filter_predicate(&self) -> Option<&str>;
        pub fn is_retry_safe(&self) -> bool;
        pub fn new() -> Self;
        pub fn with_filter_predicate<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(self, predicate: impl Into<Cow<'static, str>>) -> Self;
        pub fn with_operation(self, operation: PatchOperation) -> Self;
    }
    impl From<Vec<PatchOperation>> for PatchInstructions {
        fn from(operations: Vec<PatchOperation>) -> Self;
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub struct PatchTrackingId(/* private fields */);
    impl PatchTrackingId {
        pub fn as_uuid(&self) -> Uuid;
        pub fn new() -> Self;
    }
    impl Default for PatchTrackingId {
        fn default() -> Self;
    }
    impl Display for PatchTrackingId {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl From<Uuid> for PatchTrackingId {
        fn from(value: Uuid) -> Self;
    }
    impl FromStr for PatchTrackingId {
        type Err = Error;
        fn from_str(value: &str) -> Result<Self, <Self as >::Err>;
    }
    impl Serialize for PatchTrackingId {
        fn serialize<S>(&self, serializer: S) -> Result<<S as >::Ok, <S as >::Error> where S: serde::Serializer;
    }
    impl<'de> Deserialize<'de> for PatchTrackingId {
        fn deserialize<D>(deserializer: D) -> Result<Self, <D as >::Error> where D: serde::Deserializer<'de>;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, serde::Deserialize, serde::Serialize)]
    #[serde(transparent)]
    pub struct RequestCharge(/* private fields */);
    impl RequestCharge {
        pub fn new(value: f64) -> Self;
        pub const fn value(self) -> f64;
    }
    impl Add for RequestCharge {
        type Output = RequestCharge;
        fn add(self, rhs: Self) -> <Self as >::Output;
    }
    impl Display for RequestCharge {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl From<RequestCharge> for f64 {
        fn from(charge: RequestCharge) -> Self;
    }
    impl From<f64> for RequestCharge {
        fn from(value: f64) -> Self;
    }
    impl Ord for RequestCharge {
        fn cmp(&self, other: &Self) -> Ordering;
    }
    impl PartialOrd for RequestCharge {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering>;
    }
    impl Sum for RequestCharge {
        fn sum<I: Iterator<Item = Self>>(iter: I) -> Self;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    pub struct SessionToken(/* private fields */);
    impl SessionToken {
        pub fn as_str(&self) -> &str;
        pub fn merge(&self, other: &Self) -> crate::error::Result<Self>;
        pub fn new<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(value: impl Into<Cow<'static, str>>) -> Self;
    }
    impl AsRef<str> for SessionToken {
        fn as_ref(&self) -> &str;
    }
    impl<T: Into<std::borrow::Cow<'static, str>>> From<T> for SessionToken {
        fn from(value: T) -> Self;
    }
    impl Display for SessionToken {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct SessionTokenSegment {
    }
    impl SessionTokenSegment {
        pub fn global_lsn(&self) -> u64;
        pub fn is_as_recent_as(&self, other: &Self) -> bool;
        pub fn merge_value(&mut self, other: &Self) -> bool;
        pub fn pk_range_id(&self) -> &str;
        pub fn set_pk_range_id<impl Into<String>: Into<String>>(&mut self, id: impl Into<String>);
    }
    impl Display for SessionTokenSegment {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl FromStr for SessionTokenSegment {
        type Err = CosmosError;
        fn from_str(s: &str) -> crate::error::Result<Self>;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct StoredProcedureReference {
    }
    impl StoredProcedureReference {
        pub fn account(&self) -> &AccountReference;
        pub fn container(&self) -> &ContainerReference;
        pub fn from_name<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(container: &ContainerReference, stored_procedure_name: impl Into<Cow<'static, str>>) -> Self;
        pub fn from_rid<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(container: &ContainerReference, stored_procedure_rid: impl Into<Cow<'static, str>>) -> Self;
        pub fn is_by_name(&self) -> bool;
        pub fn is_by_rid(&self) -> bool;
        pub fn name(&self) -> Option<&str>;
        pub fn resource_link(&self) -> &str;
        pub fn rid(&self) -> Option<&str>;
    }
    #[derive(Clone, Copy, Eq, Hash, PartialEq, serde::Deserialize, serde::Serialize)]
    #[serde(transparent)]
    pub struct SubStatusCode(/* private fields */);
    impl SubStatusCode {
        pub fn from_header_value(s: &str) -> Option<Self>;
        pub fn name(&self, status_code: Option<StatusCode>) -> Option<&'static str>;
        pub const fn new(code: u16) -> Self;
        pub const fn value(&self) -> u16;
    }
    impl Debug for SubStatusCode {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl Default for SubStatusCode {
        fn default() -> Self;
    }
    impl Display for SubStatusCode {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl From<SubStatusCode> for u16 {
        fn from(code: SubStatusCode) -> Self;
    }
    impl From<u16> for SubStatusCode {
        fn from(value: u16) -> Self;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct TriggerReference {
    }
    impl TriggerReference {
        pub fn account(&self) -> &AccountReference;
        pub fn container(&self) -> &ContainerReference;
        pub fn from_name<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(container: &ContainerReference, trigger_name: impl Into<Cow<'static, str>>) -> Self;
        pub fn from_rid<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(container: &ContainerReference, trigger_rid: impl Into<Cow<'static, str>>) -> Self;
        pub fn is_by_name(&self) -> bool;
        pub fn is_by_rid(&self) -> bool;
        pub fn name(&self) -> Option<&str>;
        pub fn resource_link(&self) -> &str;
        pub fn rid(&self) -> Option<&str>;
    }
    #[derive(Clone, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct UdfReference {
    }
    impl UdfReference {
        pub fn account(&self) -> &AccountReference;
        pub fn container(&self) -> &ContainerReference;
        pub fn from_name<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(container: &ContainerReference, udf_name: impl Into<Cow<'static, str>>) -> Self;
        pub fn from_rid<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(container: &ContainerReference, udf_rid: impl Into<Cow<'static, str>>) -> Self;
        pub fn is_by_name(&self) -> bool;
        pub fn is_by_rid(&self) -> bool;
        pub fn name(&self) -> Option<&str>;
        pub fn resource_link(&self) -> &str;
        pub fn rid(&self) -> Option<&str>;
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct UserAgent {
    }
    impl UserAgent {
        pub fn as_str(&self) -> &str;
        pub fn suffix(&self) -> Option<&str>;
    }
    impl Default for UserAgent {
        fn default() -> Self;
    }
    impl Display for UserAgent {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum ChangeFeedMode {
        #[default]
        LatestVersion,
        AllVersionsAndDeletes,
    }
    #[derive(Clone, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
    #[non_exhaustive]
    #[serde(tag = "kind", content = "value", rename_all = "snake_case")]
    pub enum ChangeFeedStartFrom {
        Beginning,
        Now,
        PointInTime(time::OffsetDateTime),
    }
    #[derive(Clone, Copy, Debug, PartialEq)]
    #[non_exhaustive]
    pub enum CosmosNumber {
        Int(i64),
        Float(f64),
    }
    impl From<f64> for CosmosNumber {
        fn from(v: f64) -> Self;
    }
    impl From<i64> for CosmosNumber {
        fn from(v: i64) -> Self;
    }
    impl Serialize for CosmosNumber {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<<S as >::Ok, <S as >::Error>;
    }
    impl<'de> Deserialize<'de> for CosmosNumber {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, <D as >::Error>;
    }
    #[derive(Clone)]
    pub enum Credential {
        AccountKey(azure_core::credentials::Secret),
        TokenCredential(std::sync::Arc<dyn TokenCredential>),
    }
    impl Debug for Credential {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl From<Arc<dyn TokenCredential>> for Credential {
        fn from(credential: Arc<dyn TokenCredential>) -> Self;
    }
    impl From<Secret> for Credential {
        fn from(key: Secret) -> Self;
    }
    #[cfg(feature = "unstable_dtx")]
    #[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
    #[non_exhaustive]
    pub enum DistributedTransactionOperationKind {
        Create,
        Read,
        Replace,
        Upsert,
        Delete,
        Patch,
    }
    #[cfg(feature = "unstable_dtx")]
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DistributedTransactionResultBody {
        #[default]
        None,
        Bytes(azure_core::Bytes),
    }
    #[cfg(feature = "unstable_dtx")]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DistributedTransactionType {
        Write,
        Read,
    }
    #[cfg(feature = "unstable_dtx")]
    impl DistributedTransactionType {
        pub fn as_str(self) -> &'static str;
    }
    #[cfg(feature = "unstable_dtx")]
    impl AsRef<str> for DistributedTransactionType {
        fn as_ref(&self) -> &str;
    }
    #[cfg(feature = "unstable_dtx")]
    impl Display for DistributedTransactionType {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum MaxItemCountHint {
        ServerDecides,
        Limit(std::num::NonZeroU32),
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub enum OperationType {
        Create,
        Read,
        ReadFeed,
        Replace,
        Delete,
        Upsert,
        Query,
        SqlQuery,
        QueryPlan,
        Batch,
        Head,
        HeadFeed,
        Execute,
        Patch,
        #[cfg(feature = "unstable_dtx")]
        CommitDistributedTransaction,
        #[cfg(feature = "unstable_dtx")]
        ReadDistributedTransaction,
        DeleteByPartitionKey,
    }
    impl OperationType {
        pub fn as_str(self) -> &'static str;
        pub fn http_method(self) -> azure_core::http::Method;
        pub fn is_feed(self) -> bool;
        pub fn is_idempotent(self) -> bool;
        pub fn is_read_only(self) -> bool;
        pub fn routes_to_write_endpoints(self) -> bool;
    }
    impl AsRef<str> for OperationType {
        fn as_ref(&self) -> &str;
    }
    impl Display for OperationType {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
    #[non_exhaustive]
    pub enum PartitionKeyKind {
        #[default]
        Hash,
        MultiHash,
        Range,
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Deserialize, serde::Serialize)]
    #[non_exhaustive]
    #[serde(try_from = "u32", into = "u32")]
    pub enum PartitionKeyVersion {
        V1,
        V2,
    }
    impl PartitionKeyVersion {
        pub const fn value(self) -> u32;
    }
    impl From<PartitionKeyVersion> for u32 {
        fn from(version: PartitionKeyVersion) -> Self;
    }
    impl TryFrom<u32> for PartitionKeyVersion {
        type Error = &'static str;
        fn try_from(value: u32) -> Result<Self, <Self as >::Error>;
    }
    #[derive(Clone, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
    #[non_exhaustive]
    #[serde(tag = "op", rename_all = "lowercase")]
    pub enum PatchOperation {
        Add { path: String, value: serde_json::Value },
        Set { path: String, value: serde_json::Value },
        Replace { path: String, value: serde_json::Value },
        Remove { path: String },
        #[serde(rename = "incr", alias = "increment")]
        Increment { path: String, value: CosmosNumber },
        Move { from: String, path: String },
    }
    impl PatchOperation {
        pub fn add<impl Into<String>: Into<String>>(path: impl Into<String>, value: Value) -> Self;
        pub fn increment<impl Into<String>: Into<String>, impl Into<CosmosNumber>: Into<CosmosNumber>>(path: impl Into<String>, value: impl Into<CosmosNumber>) -> Self;
        pub fn move_value<impl Into<String>: Into<String>, impl Into<String>: Into<String>>(from: impl Into<String>, path: impl Into<String>) -> Self;
        pub fn path(&self) -> &str;
        pub fn remove<impl Into<String>: Into<String>>(path: impl Into<String>) -> Self;
        pub fn replace<impl Into<String>: Into<String>>(path: impl Into<String>, value: Value) -> Self;
        pub fn set<impl Into<String>: Into<String>>(path: impl Into<String>, value: Value) -> Self;
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum Precondition {
        IfMatch(azure_core::http::Etag),
        IfNoneMatch(azure_core::http::Etag),
    }
    impl Precondition {
        pub fn as_if_match(&self) -> Option<&Etag>;
        pub fn as_if_none_match(&self) -> Option<&Etag>;
        pub fn if_match<impl Into<Etag>: Into<Etag>>(etag: impl Into<Etag>) -> Self;
        pub fn if_none_match<impl Into<Etag>: Into<Etag>>(etag: impl Into<Etag>) -> Self;
        pub fn is_if_match(&self) -> bool;
        pub fn is_if_none_match(&self) -> bool;
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub enum ResourceType {
        DatabaseAccount,
        Database,
        DocumentCollection,
        Document,
        StoredProcedure,
        Trigger,
        UserDefinedFunction,
        PartitionKeyRange,
        Offer,
        #[cfg(feature = "unstable_dtx")]
        DistributedTransactionBatch,
    }
    impl ResourceType {
        pub fn as_str(self) -> &'static str;
        pub fn is_metadata(self) -> bool;
        pub fn is_partitioned(self, operation_type: OperationType) -> bool;
        pub fn path_segment(self) -> &'static str;
        pub fn requires_container(self) -> bool;
        pub fn requires_database(self) -> bool;
    }
    impl AsRef<str> for ResourceType {
        fn as_ref(&self) -> &str;
    }
    impl Display for ResourceType {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl FromStr for ResourceType {
        type Err = String;
        fn from_str(s: &str) -> Result<Self, <Self as >::Err>;
    }
    #[derive(Clone, Debug, Default)]
    pub enum ResponseBody {
        #[default]
        NoPayload,
        Bytes(azure_core::Bytes),
        Items(Vec<azure_core::Bytes>),
    }
    impl ResponseBody {
        pub fn empty() -> Self;
        pub fn from_bytes<impl Into<Bytes>: Into<Bytes>>(bytes: impl Into<Bytes>) -> Self;
        pub fn from_items(items: Vec<Bytes>) -> Self;
        pub fn into_items<T: DeserializeOwned>(self) -> crate::error::Result<Vec<T>>;
        pub fn into_single<T: DeserializeOwned>(self) -> crate::error::Result<T>;
        pub fn is_empty(&self) -> bool;
        pub fn items(self) -> crate::error::Result<Vec<Bytes>>;
        pub fn single(self) -> crate::error::Result<Bytes>;
    }
    impl From<Bytes> for ResponseBody {
        fn from(bytes: Bytes) -> Self;
    }
    impl From<Vec<u8>> for ResponseBody {
        fn from(bytes: Vec<u8>) -> Self;
    }
    pub const DEFAULT_PATCH_TRACKING_CAPACITY: std::num::NonZeroU16 = _;
    pub const PATCH_TRACKING_PROPERTY: &str = "_azsdkPatchTracking";
    pub const PATCH_TRACKING_RETENTION: std::time::Duration = _;
    #[allow(dead_code)]
    pub mod effective_partition_key {
        #[derive(Clone, Debug, Eq)]
        pub struct EffectivePartitionKey(/* private fields */);
        impl EffectivePartitionKey {
            const MAX: Self = _;
            const MIN: Self = _;
            pub fn to_hex(&self) -> String;
        }
        impl Display for EffectivePartitionKey {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
        }
        impl Hash for EffectivePartitionKey {
            fn hash<H: std::hash::Hasher>(&self, state: &mut H);
        }
        impl Ord for EffectivePartitionKey {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering;
        }
        impl PartialEq<&str> for EffectivePartitionKey {
            fn eq(&self, other: &&str) -> bool;
        }
        impl PartialEq<str> for EffectivePartitionKey {
            fn eq(&self, other: &str) -> bool;
        }
        impl PartialEq for EffectivePartitionKey {
            fn eq(&self, other: &Self) -> bool;
        }
        impl PartialOrd for EffectivePartitionKey {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering>;
        }
        impl Serialize for EffectivePartitionKey {
            fn serialize<S>(&self, serializer: S) -> Result<<S as >::Ok, <S as >::Error> where S: serde::Serializer;
        }
        impl TryFrom<&str> for EffectivePartitionKey {
            type Error = CosmosError;
            fn try_from(s: &str) -> Result<Self, <Self as >::Error>;
        }
        impl TryFrom<String> for EffectivePartitionKey {
            type Error = CosmosError;
            fn try_from(s: String) -> Result<Self, <Self as >::Error>;
        }
        impl<'de> Deserialize<'de> for EffectivePartitionKey {
            fn deserialize<D>(deserializer: D) -> Result<Self, <D as >::Error> where D: serde::Deserializer<'de>;
        }
    }
    #[allow(dead_code)]
    pub mod partition_key_range {
        #[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
        pub struct PartitionKeyRange {
            #[serde(rename = "id")]
            pub id: String,
            #[serde(rename = "minInclusive")]
            pub min_inclusive: crate::models::effective_partition_key::EffectivePartitionKey,
            #[serde(rename = "maxExclusive")]
            pub max_exclusive: crate::models::effective_partition_key::EffectivePartitionKey,
            #[serde(rename = "throughputFraction", default)]
            pub throughput_fraction: f64,
            #[serde(rename = "parents", skip_serializing_if = "Option::is_none")]
            pub parents: Option<Vec<String>>,
        }
        impl PartitionKeyRange {
            pub fn get_parent_ids(&self) -> HashSet<String>;
            pub fn new(id: String, min_inclusive: EffectivePartitionKey, max_exclusive: EffectivePartitionKey) -> Self;
        }
        impl Eq for PartitionKeyRange {
        }
        impl Hash for PartitionKeyRange {
            fn hash<H: Hasher>(&self, state: &mut H);
        }
        impl Ord for PartitionKeyRange {
            fn cmp(&self, other: &Self) -> std::cmp::Ordering;
        }
        impl PartialEq for PartitionKeyRange {
            fn eq(&self, other: &Self) -> bool;
        }
        impl PartialOrd for PartitionKeyRange {
            fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering>;
        }
        impl TryFrom<&PartitionKeyRange> for FeedRange {
            type Error = CosmosError;
            fn try_from(pkr: &PartitionKeyRange) -> Result<Self, <Self as >::Error>;
        }
    }
}
pub mod options {
    #[derive(Clone, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct BinaryEncodingOptions {
        pub enabled: bool,
        pub request_text_response: bool,
    }
    impl BinaryEncodingOptions {
        pub fn new() -> Self;
        pub fn with_enabled(self, enabled: bool) -> Self;
        pub fn with_request_text_response(self, request_text_response: bool) -> Self;
    }
    impl Default for BinaryEncodingOptions {
        fn default() -> Self;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct ConnectionPoolOptions {
    }
    impl ConnectionPoolOptions {
        pub fn builder() -> ConnectionPoolOptionsBuilder;
        pub fn gateway_v2_disabled(&self) -> bool;
        pub fn http2_consecutive_failure_threshold(&self) -> u32;
        pub fn http2_eviction_grace_period(&self) -> Duration;
        pub fn http2_fan_out_threshold_percent(&self) -> u8;
        pub fn http2_health_check_interval(&self) -> Duration;
        pub fn http2_keep_alive_interval(&self) -> Duration;
        pub fn http2_keep_alive_timeout(&self) -> Duration;
        pub fn idle_connection_timeout(&self) -> Option<Duration>;
        pub fn idle_http2_client_timeout(&self) -> Duration;
        pub fn is_http2_allowed(&self) -> bool;
        pub fn local_address(&self) -> Option<IpAddr>;
        pub fn max_connect_timeout(&self) -> Duration;
        pub fn max_dataplane_request_timeout(&self) -> Duration;
        pub fn max_http2_connections_per_endpoint(&self) -> usize;
        pub fn max_http2_streams_per_client(&self) -> u32;
        pub fn max_idle_connections_per_endpoint(&self) -> usize;
        pub fn max_metadata_request_timeout(&self) -> Duration;
        pub fn min_connect_timeout(&self) -> Duration;
        pub fn min_dataplane_request_timeout(&self) -> Duration;
        pub fn min_http2_connections_per_endpoint(&self) -> usize;
        pub fn min_metadata_request_timeout(&self) -> Duration;
        pub fn proxy_allowed(&self) -> bool;
        pub fn server_certificate_validation(&self) -> ServerCertificateValidation;
        pub fn tcp_keepalive_interval(&self) -> Option<Duration>;
        pub fn tcp_keepalive_retries(&self) -> Option<u32>;
        pub fn tcp_keepalive_time(&self) -> Option<Duration>;
        #[cfg(feature = "rustls")]
        pub fn tls_backend(&self) -> TlsBackend;
    }
    impl Default for ConnectionPoolOptions {
        fn default() -> Self;
    }
    #[derive(Clone, Debug, Default)]
    #[non_exhaustive]
    pub struct ConnectionPoolOptionsBuilder {
    }
    #[automatically_derived]
    impl ConnectionPoolOptionsBuilder {
        pub fn from_env() -> Self;
        pub fn from_env_override() -> Self;
    }
    impl ConnectionPoolOptionsBuilder {
        pub fn build(self) -> crate::error::Result<ConnectionPoolOptions>;
        pub fn new() -> Self;
        pub fn with_gateway_v2_disabled(self, value: bool) -> Self;
        pub fn with_http2_consecutive_failure_threshold(self, value: u32) -> Self;
        pub fn with_http2_eviction_grace_period(self, timeout: Duration) -> Self;
        pub fn with_http2_fan_out_threshold_percent(self, value: u8) -> Self;
        pub fn with_http2_health_check_interval(self, timeout: Duration) -> Self;
        pub fn with_http2_keep_alive_interval(self, timeout: Duration) -> Self;
        pub fn with_http2_keep_alive_timeout(self, timeout: Duration) -> Self;
        pub fn with_idle_connection_timeout(self, timeout: Duration) -> Self;
        pub fn with_idle_http2_client_timeout(self, timeout: Duration) -> Self;
        pub fn with_is_http2_allowed(self, value: bool) -> Self;
        pub fn with_local_address(self, addr: IpAddr) -> Self;
        pub fn with_max_connect_timeout(self, timeout: Duration) -> Self;
        pub fn with_max_dataplane_request_timeout(self, timeout: Duration) -> Self;
        pub fn with_max_http2_connections_per_endpoint(self, value: usize) -> Self;
        pub fn with_max_http2_streams_per_client(self, value: u32) -> Self;
        pub fn with_max_idle_connections_per_endpoint(self, count: usize) -> Self;
        pub fn with_max_metadata_request_timeout(self, timeout: Duration) -> Self;
        pub fn with_min_connect_timeout(self, timeout: Duration) -> Self;
        pub fn with_min_dataplane_request_timeout(self, timeout: Duration) -> Self;
        pub fn with_min_http2_connections_per_endpoint(self, value: usize) -> Self;
        pub fn with_min_metadata_request_timeout(self, timeout: Duration) -> Self;
        pub fn with_proxy_allowed(self, value: bool) -> Self;
        pub fn with_server_certificate_validation(self, value: ServerCertificateValidation) -> Self;
        pub fn with_tcp_keepalive_interval(self, timeout: Duration) -> Self;
        pub fn with_tcp_keepalive_retries(self, value: u32) -> Self;
        pub fn with_tcp_keepalive_time(self, timeout: Duration) -> Self;
        #[cfg(feature = "rustls")]
        pub fn with_tls_backend(self, value: TlsBackend) -> Self;
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct CorrelationId(/* private fields */);
    impl CorrelationId {
        const MAX_LENGTH: usize = 50;
        pub fn as_str(&self) -> &str;
        pub fn new<impl Into<String>: Into<String>>(value: impl Into<String>) -> Self;
        pub fn try_new<impl Into<String>: Into<String>>(value: impl Into<String>) -> Option<Self>;
    }
    impl AsRef<str> for CorrelationId {
        fn as_ref(&self) -> &str;
    }
    impl Display for CorrelationId {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct DiagnosticsOptions {
    }
    impl DiagnosticsOptions {
        pub fn builder() -> DiagnosticsOptionsBuilder;
        pub fn default_verbosity(&self) -> DiagnosticsVerbosity;
        pub fn max_request_diagnostics(&self) -> usize;
        pub fn max_summary_size_bytes(&self) -> usize;
    }
    impl Default for DiagnosticsOptions {
        fn default() -> Self;
    }
    #[derive(Clone, Debug, Default)]
    #[non_exhaustive]
    pub struct DiagnosticsOptionsBuilder {
    }
    #[automatically_derived]
    impl DiagnosticsOptionsBuilder {
        pub fn from_env() -> Self;
    }
    impl DiagnosticsOptionsBuilder {
        pub fn build(self) -> crate::error::Result<DiagnosticsOptions>;
        pub fn new() -> Self;
        pub fn with_default_verbosity(self, verbosity: DiagnosticsVerbosity) -> Self;
        pub fn with_max_request_diagnostics(self, max: usize) -> Self;
        pub fn with_max_summary_size_bytes(self, size: usize) -> Self;
    }
    #[derive(Clone, Copy, Debug, PartialEq)]
    #[non_exhaustive]
    pub struct DiagnosticsThresholds {
    }
    impl DiagnosticsThresholds {
        pub fn new() -> Self;
        pub fn non_point_operation_latency(&self) -> Duration;
        pub fn payload_size(&self) -> u64;
        pub fn point_operation_latency(&self) -> Duration;
        pub fn request_charge(&self) -> f64;
        #[must_use]
        pub fn with_non_point_operation_latency(self, latency: Duration) -> Self;
        #[must_use]
        pub fn with_payload_size(self, payload_size: u64) -> Self;
        #[must_use]
        pub fn with_point_operation_latency(self, latency: Duration) -> Self;
        #[must_use]
        pub fn with_request_charge(self, request_charge: f64) -> Self;
    }
    impl Default for DiagnosticsThresholds {
        fn default() -> Self;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct DriverOptions {
    }
    impl DriverOptions {
        pub fn account(&self) -> &AccountReference;
        pub fn builder(account: AccountReference) -> DriverOptionsBuilder;
        #[cfg(feature = "unstable_change_feed_processor")]
        pub fn change_feed_lease_store(&self) -> Option<&Arc<dyn ChangeFeedLeaseStore>>;
        #[cfg(feature = "fault_injection")]
        pub fn fault_injection_rules(&self) -> Option<&[Arc<FaultInjectionRule>]>;
        pub fn hedging_options(&self) -> &HedgingOptions;
        pub fn operation_options(&self) -> &Arc<OperationOptions>;
        pub fn partition_failover_options(&self) -> &PartitionFailoverOptions;
        pub fn preferred_regions(&self) -> &[Region];
        pub fn resource_name_validation_enabled(&self) -> bool;
        #[cfg(feature = "__internal_transport_observer")]
        pub fn transport_observer(&self) -> Option<&Arc<dyn TransportObserver>>;
        pub fn user_agent_suffix(&self) -> Option<&UserAgentSuffix>;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct DriverOptionsBuilder {
    }
    impl DriverOptionsBuilder {
        pub fn build(self) -> DriverOptions;
        pub fn new(account: AccountReference) -> Self;
        #[cfg(feature = "unstable_change_feed_processor")]
        pub fn with_change_feed_lease_store(self, store: Arc<dyn ChangeFeedLeaseStore>) -> Self;
        #[cfg(feature = "fault_injection")]
        pub fn with_fault_injection_rules(self, rules: Vec<Arc<FaultInjectionRule>>) -> crate::error::Result<Self>;
        pub fn with_hedging_options(self, options: HedgingOptions) -> Self;
        pub fn with_operation_options(self, options: OperationOptions) -> Self;
        pub fn with_partition_failover_options(self, options: PartitionFailoverOptions) -> Self;
        pub fn with_preferred_regions(self, regions: Vec<Region>) -> Self;
        pub fn with_resource_name_validation(self, enabled: bool) -> Self;
        #[cfg(feature = "__internal_transport_observer")]
        pub fn with_transport_observer(self, observer: Arc<dyn TransportObserver>) -> Self;
        pub fn with_user_agent_suffix(self, suffix: UserAgentSuffix) -> Self;
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    #[non_exhaustive]
    pub struct EndToEndOperationLatencyPolicy {
    }
    impl EndToEndOperationLatencyPolicy {
        pub fn new(timeout: Duration) -> Self;
        pub fn timeout(&self) -> Duration;
    }
    impl From<Duration> for EndToEndOperationLatencyPolicy {
        fn from(timeout: Duration) -> Self;
    }
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub struct ExcludedRegions(/* private fields */);
    impl ExcludedRegions {
        pub fn is_empty(&self) -> bool;
        pub fn iter(&self) -> impl Iterator<Item = &Region>;
        pub fn len(&self) -> usize;
        pub fn new() -> Self;
        pub fn with_region<impl Into<Region>: Into<Region>>(self, region: impl Into<Region>) -> Self;
    }
    impl<T: Into<crate::options::Region>> FromIterator<T> for ExcludedRegions {
        fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self;
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    pub struct HedgeThreshold(/* private fields */);
    impl HedgeThreshold {
        pub const fn get(self) -> Duration;
        pub const fn new(duration: Duration) -> Option<Self>;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct HedgingOptions {
    }
    impl HedgingOptions {
        pub fn builder() -> HedgingOptionsBuilder;
        pub fn max_concurrent_metadata_attempts(&self) -> usize;
    }
    impl Default for HedgingOptions {
        fn default() -> Self;
    }
    #[derive(Clone, Debug, Default)]
    #[non_exhaustive]
    pub struct HedgingOptionsBuilder {
    }
    impl HedgingOptionsBuilder {
        pub fn build(self) -> HedgingOptions;
        pub fn new() -> Self;
        pub fn with_max_concurrent_metadata_attempts(self, value: usize) -> Self;
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub struct HedgingStrategy {
    }
    impl HedgingStrategy {
        pub const fn new(threshold: HedgeThreshold) -> Self;
        pub const fn threshold(&self) -> HedgeThreshold;
    }
    #[derive(Clone, Debug, Default)]
    #[non_exhaustive]
    pub struct OperationOptions {
        #[cfg(feature = "unstable_patch")]
        pub patch_strategy: Option<crate::options::PatchStrategy>,
        pub read_consistency_strategy: Option<crate::options::ReadConsistencyStrategy>,
        pub excluded_regions: Option<crate::options::ExcludedRegions>,
        pub content_response_on_write: Option<crate::options::ContentResponseOnWrite>,
        pub throughput_control: Option<ThroughputControlOptions>,
        pub end_to_end_latency_policy: Option<crate::options::EndToEndOperationLatencyPolicy>,
        pub max_failover_retry_count: Option<u32>,
        pub endpoint_unavailability_ttl: Option<std::time::Duration>,
        pub session_capturing_disabled: Option<bool>,
        pub max_session_retry_count: Option<u32>,
        pub throttling_retry_options: Option<ThrottlingRetryOptions>,
        pub hedging_enabled: Option<bool>,
        pub availability_strategy: Option<crate::options::AvailabilityStrategy>,
        pub custom_headers: Option<std::collections::HashMap<azure_core::http::headers::HeaderName, azure_core::http::headers::HeaderValue>>,
        pub binary_encoding: Option<crate::options::BinaryEncodingOptions>,
        pub utf8_decoding_mode: Option<crate::options::Utf8DecodingMode>,
    }
    #[automatically_derived]
    impl OperationOptions {
        pub fn from_env() -> Self;
        pub fn from_env_override() -> Self;
    }
    #[automatically_derived]
    pub struct OperationOptionsBuilder {
    }
    #[automatically_derived]
    impl OperationOptionsBuilder {
        #[must_use]
        pub fn build(self) -> OperationOptions;
        pub fn new() -> Self;
        pub fn with_availability_strategy(self, value: AvailabilityStrategy) -> Self;
        pub fn with_binary_encoding(self, value: BinaryEncodingOptions) -> Self;
        pub fn with_content_response_on_write(self, value: ContentResponseOnWrite) -> Self;
        pub fn with_custom_headers(self, value: HashMap<HeaderName, HeaderValue>) -> Self;
        pub fn with_end_to_end_latency_policy(self, value: EndToEndOperationLatencyPolicy) -> Self;
        pub fn with_endpoint_unavailability_ttl(self, value: Duration) -> Self;
        pub fn with_excluded_regions(self, value: ExcludedRegions) -> Self;
        pub fn with_hedging_enabled(self, value: bool) -> Self;
        pub fn with_max_failover_retry_count(self, value: u32) -> Self;
        pub fn with_max_session_retry_count(self, value: u32) -> Self;
        #[cfg(feature = "unstable_patch")]
        pub fn with_patch_strategy(self, value: PatchStrategy) -> Self;
        pub fn with_read_consistency_strategy(self, value: ReadConsistencyStrategy) -> Self;
        pub fn with_session_capturing_disabled(self, value: bool) -> Self;
        pub fn with_throttling_retry_options(self, value: ThrottlingRetryOptions) -> Self;
        pub fn with_throughput_control(self, value: ThroughputControlOptions) -> Self;
        pub fn with_utf8_decoding_mode(self, value: Utf8DecodingMode) -> Self;
    }
    #[automatically_derived]
    pub struct OperationOptionsView<'a> {
    }
    #[automatically_derived]
    impl<'a> OperationOptionsView<'a> {
        pub fn availability_strategy(&self) -> Option<&AvailabilityStrategy>;
        pub fn binary_encoding(&self) -> Option<&BinaryEncodingOptions>;
        pub fn content_response_on_write(&self) -> Option<&ContentResponseOnWrite>;
        pub fn custom_headers(&self) -> Option<&HashMap<HeaderName, HeaderValue>>;
        pub fn end_to_end_latency_policy(&self) -> Option<&EndToEndOperationLatencyPolicy>;
        pub fn endpoint_unavailability_ttl(&self) -> Option<&Duration>;
        pub fn excluded_regions(&self) -> Option<&ExcludedRegions>;
        pub fn hedging_enabled(&self) -> Option<&bool>;
        pub fn max_failover_retry_count(&self) -> Option<&u32>;
        pub fn max_session_retry_count(&self) -> Option<&u32>;
        pub fn new(env: Option<::std::sync::Arc<OperationOptions>>, runtime: Option<::std::sync::Arc<OperationOptions>>, account: Option<::std::sync::Arc<OperationOptions>>, operation: Option<&'a OperationOptions>) -> Self;
        pub fn new_with_override(env_override: Option<::std::sync::Arc<OperationOptions>>, env: Option<::std::sync::Arc<OperationOptions>>, runtime: Option<::std::sync::Arc<OperationOptions>>, account: Option<::std::sync::Arc<OperationOptions>>, operation: Option<&'a OperationOptions>) -> Self;
        #[cfg(feature = "unstable_patch")]
        pub fn patch_strategy(&self) -> Option<&PatchStrategy>;
        pub fn read_consistency_strategy(&self) -> Option<&ReadConsistencyStrategy>;
        pub fn session_capturing_disabled(&self) -> Option<&bool>;
        pub fn throttling_retry_options(&self) -> ThrottlingRetryOptionsView<'_>;
        pub fn throughput_control(&self) -> ThroughputControlOptionsView<'_>;
        pub fn utf8_decoding_mode(&self) -> Option<&Utf8DecodingMode>;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct PartitionFailoverOptions {
    }
    impl PartitionFailoverOptions {
        pub fn builder() -> PartitionFailoverOptionsBuilder;
        pub fn circuit_breaker_enabled(&self) -> bool;
        pub fn consecutive_hedge_win_threshold(&self) -> u32;
        pub fn counter_reset_window(&self) -> Duration;
        pub fn failback_sweep_interval(&self) -> Duration;
        pub fn partition_topology_cache_mode(&self) -> PartitionTopologyCacheMode;
        pub fn partition_unavailability_duration(&self) -> Duration;
        pub fn read_failure_threshold(&self) -> u32;
        pub fn write_failure_threshold(&self) -> u32;
    }
    impl Default for PartitionFailoverOptions {
        fn default() -> Self;
    }
    #[derive(Clone, Debug, Default)]
    #[non_exhaustive]
    pub struct PartitionFailoverOptionsBuilder {
    }
    impl PartitionFailoverOptionsBuilder {
        pub fn build(self) -> crate::error::Result<PartitionFailoverOptions>;
        pub fn new() -> Self;
        pub fn with_circuit_breaker_enabled(self, value: bool) -> Self;
        pub fn with_consecutive_hedge_win_threshold(self, value: u32) -> Self;
        pub fn with_counter_reset_window(self, value: Duration) -> Self;
        pub fn with_failback_sweep_interval(self, value: Duration) -> Self;
        pub fn with_partition_topology_cache_mode(self, value: PartitionTopologyCacheMode) -> Self;
        pub fn with_partition_unavailability_duration(self, value: Duration) -> Self;
        pub fn with_read_failure_threshold(self, value: u32) -> Self;
        pub fn with_write_failure_threshold(self, value: u32) -> Self;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub struct PlanOptions {
        pub full_text_score_scope: crate::options::FullTextScoreScope,
        pub max_buffered_query_window: u64,
        pub query_plan_mode: crate::options::QueryPlanMode,
        pub max_fan_out: u32,
    }
    impl PlanOptions {
        pub fn with_full_text_score_scope(self, scope: FullTextScoreScope) -> Self;
        pub fn with_max_buffered_query_window(self, max_buffered_query_window: u64) -> Self;
        pub fn with_max_fan_out(self, max_fan_out: u32) -> Self;
        pub fn with_query_plan_mode(self, mode: QueryPlanMode) -> Self;
    }
    impl Default for PlanOptions {
        fn default() -> Self;
    }
    #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize)]
    #[non_exhaustive]
    #[serde(transparent)]
    pub struct Region {
    }
    impl Region {
        const APAC_SOUTHEAST_2: Region = _;
        const AUSTRALIA_CENTRAL: Region = _;
        const AUSTRALIA_CENTRAL_2: Region = _;
        const AUSTRALIA_EAST: Region = _;
        const AUSTRALIA_SOUTHEAST: Region = _;
        const AUSTRIA_EAST: Region = _;
        const BELGIUM_CENTRAL: Region = _;
        const BLEU_FRANCE_CENTRAL: Region = _;
        const BLEU_FRANCE_SOUTH: Region = _;
        const BRAZIL_SOUTH: Region = _;
        const BRAZIL_SOUTHEAST: Region = _;
        const CANADA_CENTRAL: Region = _;
        const CANADA_EAST: Region = _;
        const CENTRAL_INDIA: Region = _;
        const CENTRAL_US: Region = _;
        const CENTRAL_US_EUAP: Region = _;
        const CHILE_CENTRAL: Region = _;
        const CHINA_EAST: Region = _;
        const CHINA_EAST_2: Region = _;
        const CHINA_EAST_3: Region = _;
        const CHINA_NORTH: Region = _;
        const CHINA_NORTH_10: Region = _;
        const CHINA_NORTH_2: Region = _;
        const CHINA_NORTH_3: Region = _;
        const DELOS_CLOUD_GERMANY_CENTRAL: Region = _;
        const DELOS_CLOUD_GERMANY_NORTH: Region = _;
        const DENMARK_EAST: Region = _;
        const EAST_ASIA: Region = _;
        const EAST_EUROPE: Region = _;
        const EAST_US: Region = _;
        const EAST_US_2: Region = _;
        const EAST_US_2_EUAP: Region = _;
        const EAST_US_3: Region = _;
        const EAST_US_SLV: Region = _;
        const EAST_US_STG: Region = _;
        const FRANCE_CENTRAL: Region = _;
        const FRANCE_SOUTH: Region = _;
        const GERMANY_CENTRAL: Region = _;
        const GERMANY_NORTH: Region = _;
        const GERMANY_NORTHEAST: Region = _;
        const GERMANY_WEST_CENTRAL: Region = _;
        const INDIA_SOUTH_CENTRAL: Region = _;
        const INDONESIA_CENTRAL: Region = _;
        const ISRAEL_CENTRAL: Region = _;
        const ISRAEL_NORTHWEST: Region = _;
        const ITALY_NORTH: Region = _;
        const JAPAN_EAST: Region = _;
        const JAPAN_WEST: Region = _;
        const JIO_INDIA_CENTRAL: Region = _;
        const JIO_INDIA_WEST: Region = _;
        const KOREA_CENTRAL: Region = _;
        const KOREA_SOUTH: Region = _;
        const KOREA_SOUTH_2: Region = _;
        const MALAYSIA_SOUTH: Region = _;
        const MALAYSIA_WEST: Region = _;
        const MEXICO_CENTRAL: Region = _;
        const NEW_ZEALAND_NORTH: Region = _;
        const NORTHEAST_US_5: Region = _;
        const NORTH_CENTRAL_US: Region = _;
        const NORTH_EUROPE: Region = _;
        const NORTH_EUROPE_2: Region = _;
        const NORWAY_EAST: Region = _;
        const NORWAY_WEST: Region = _;
        const POLAND_CENTRAL: Region = _;
        const QATAR_CENTRAL: Region = _;
        const SINGAPORE_CENTRAL: Region = _;
        const SINGAPORE_NORTH: Region = _;
        const SOUTHEAST_ASIA: Region = _;
        const SOUTHEAST_US: Region = _;
        const SOUTHEAST_US_3: Region = _;
        const SOUTHEAST_US_5: Region = _;
        const SOUTHWEST_US: Region = _;
        const SOUTH_AFRICA_NORTH: Region = _;
        const SOUTH_AFRICA_WEST: Region = _;
        const SOUTH_CENTRAL_US: Region = _;
        const SOUTH_CENTRAL_US_2: Region = _;
        const SOUTH_CENTRAL_US_STG: Region = _;
        const SOUTH_INDIA: Region = _;
        const SPAIN_CENTRAL: Region = _;
        const SWEDEN_CENTRAL: Region = _;
        const SWEDEN_SOUTH: Region = _;
        const SWITZERLAND_NORTH: Region = _;
        const SWITZERLAND_WEST: Region = _;
        const TAIWAN_NORTH: Region = _;
        const TAIWAN_NORTHWEST: Region = _;
        const UAE_CENTRAL: Region = _;
        const UAE_NORTH: Region = _;
        const UK_NORTH: Region = _;
        const UK_SOUTH: Region = _;
        const UK_SOUTH_2: Region = _;
        const UK_WEST: Region = _;
        const USDOD_CENTRAL: Region = _;
        const USDOD_EAST: Region = _;
        const USDOD_SOUTHWEST: Region = _;
        const USDOD_SOUTH_CENTRAL: Region = _;
        const USDOD_WEST_CENTRAL: Region = _;
        const USGOV_ARIZONA: Region = _;
        const USGOV_IOWA: Region = _;
        const USGOV_TEXAS: Region = _;
        const USGOV_VIRGINIA: Region = _;
        const USGOV_WYOMING: Region = _;
        const USNAT_EAST: Region = _;
        const USNAT_WEST: Region = _;
        const USSEC_EAST: Region = _;
        const USSEC_WEST: Region = _;
        const USSEC_WEST_CENTRAL: Region = _;
        const WEST_CENTRAL_US: Region = _;
        const WEST_EUROPE: Region = _;
        const WEST_INDIA: Region = _;
        const WEST_US: Region = _;
        const WEST_US_2: Region = _;
        const WEST_US_3: Region = _;
        pub fn as_str(&self) -> &str;
        pub fn display_name(&self) -> &str;
        pub fn new<impl Into<Cow<'static, str>>: Into<Cow<'static, str>>>(name: impl Into<Cow<'static, str>>) -> Self;
    }
    impl AsRef<str> for Region {
        fn as_ref(&self) -> &str;
    }
    impl Display for Region {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl From<&'static str> for Region {
        fn from(name: &'static str) -> Self;
    }
    impl From<String> for Region {
        fn from(name: String) -> Self;
    }
    impl<'de> Deserialize<'de> for Region {
        fn deserialize<D>(deserializer: D) -> Result<Self, <D as >::Error> where D: Deserializer<'de>;
    }
    #[derive(Clone, Debug, Default)]
    #[non_exhaustive]
    pub struct ThrottlingRetryOptions {
        pub max_retry_count: Option<u32>,
        pub max_retry_wait_time: Option<std::time::Duration>,
    }
    #[automatically_derived]
    impl ThrottlingRetryOptions {
        pub fn from_env() -> Self;
    }
    #[automatically_derived]
    pub struct ThrottlingRetryOptionsBuilder {
    }
    #[automatically_derived]
    impl ThrottlingRetryOptionsBuilder {
        #[must_use]
        pub fn build(self) -> ThrottlingRetryOptions;
        pub fn new() -> Self;
        pub fn with_max_retry_count(self, value: u32) -> Self;
        pub fn with_max_retry_wait_time(self, value: Duration) -> Self;
    }
    #[automatically_derived]
    pub struct ThrottlingRetryOptionsView<'a> {
    }
    #[automatically_derived]
    impl<'a> ThrottlingRetryOptionsView<'a> {
        pub fn max_retry_count(&self) -> Option<&u32>;
        pub fn max_retry_wait_time(&self) -> Option<&Duration>;
        pub fn new(env: Option<::std::sync::Arc<ThrottlingRetryOptions>>, runtime: Option<::std::sync::Arc<ThrottlingRetryOptions>>, account: Option<::std::sync::Arc<ThrottlingRetryOptions>>, operation: Option<&'a ThrottlingRetryOptions>) -> Self;
    }
    #[derive(Clone, Debug, Default)]
    #[non_exhaustive]
    pub struct ThroughputControlOptions {
        pub throughput_bucket: Option<u32>,
        pub priority_level: Option<crate::options::PriorityLevel>,
    }
    #[automatically_derived]
    pub struct ThroughputControlOptionsBuilder {
    }
    #[automatically_derived]
    impl ThroughputControlOptionsBuilder {
        #[must_use]
        pub fn build(self) -> ThroughputControlOptions;
        pub fn new() -> Self;
        pub fn with_priority_level(self, value: PriorityLevel) -> Self;
        pub fn with_throughput_bucket(self, value: u32) -> Self;
    }
    #[automatically_derived]
    pub struct ThroughputControlOptionsView<'a> {
    }
    #[automatically_derived]
    impl<'a> ThroughputControlOptionsView<'a> {
        pub fn new(env: Option<::std::sync::Arc<ThroughputControlOptions>>, runtime: Option<::std::sync::Arc<ThroughputControlOptions>>, account: Option<::std::sync::Arc<ThroughputControlOptions>>, operation: Option<&'a ThroughputControlOptions>) -> Self;
        pub fn priority_level(&self) -> Option<&PriorityLevel>;
        pub fn throughput_bucket(&self) -> Option<&u32>;
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct UserAgentProperty {
    }
    impl UserAgentProperty {
        const MAX_KEY_LENGTH: usize = 16;
        const MAX_VALUE_LENGTH: usize = 32;
        pub fn key(&self) -> &str;
        pub fn try_new<impl Into<String>: Into<String>, impl Into<String>: Into<String>>(key: impl Into<String>, value: impl Into<String>) -> Result<Self, CosmosError>;
        pub fn value(&self) -> &str;
    }
    impl Display for UserAgentProperty {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct UserAgentSuffix(/* private fields */);
    impl UserAgentSuffix {
        const MAX_LENGTH: usize = 25;
        pub fn as_str(&self) -> &str;
        pub fn try_new<impl Into<String>: Into<String>>(value: impl Into<String>) -> Option<Self>;
    }
    impl AsRef<str> for UserAgentSuffix {
        fn as_ref(&self) -> &str;
    }
    impl Display for UserAgentSuffix {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl TryFrom<&str> for UserAgentSuffix {
        type Error = CosmosError;
        fn try_from(value: &str) -> Result<Self, <Self as >::Error>;
    }
    impl TryFrom<String> for UserAgentSuffix {
        type Error = CosmosError;
        fn try_from(value: String) -> Result<Self, <Self as >::Error>;
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct WorkloadId(/* private fields */);
    impl WorkloadId {
        const MAX: u8 = 50;
        const MIN: u8 = 1;
        pub fn new(value: u8) -> Self;
        pub fn try_new(value: u8) -> Option<Self>;
        pub fn value(&self) -> u8;
    }
    impl Display for WorkloadId {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl TryFrom<u8> for WorkloadId {
        type Error = &'static str;
        fn try_from(value: u8) -> Result<Self, <Self as >::Error>;
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub enum AvailabilityStrategy {
        Hedging(HedgingStrategy),
        Disabled,
    }
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    pub enum ContentResponseOnWrite {
        Enabled,
        #[default]
        Disabled,
    }
    impl Display for ContentResponseOnWrite {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl From<ContentResponseOnWrite> for bool {
        fn from(value: ContentResponseOnWrite) -> Self;
    }
    impl From<bool> for ContentResponseOnWrite {
        fn from(value: bool) -> Self;
    }
    impl FromStr for ContentResponseOnWrite {
        type Err = CosmosError;
        fn from_str(s: &str) -> Result<Self, <Self as >::Err>;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum DiagnosticsVerbosity {
        #[default]
        Default,
        Summary,
        Detailed,
    }
    impl DiagnosticsVerbosity {
        pub fn as_str(&self) -> &'static str;
    }
    impl AsRef<str> for DiagnosticsVerbosity {
        fn as_ref(&self) -> &str;
    }
    impl Display for DiagnosticsVerbosity {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl FromStr for DiagnosticsVerbosity {
        type Err = String;
        fn from_str(s: &str) -> Result<Self, <Self as >::Err>;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum FullTextScoreScope {
        #[default]
        Global,
        Local,
    }
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
    #[non_exhaustive]
    pub enum PartitionTopologyCacheMode {
        #[default]
        Eager,
        Lazy,
    }
    impl FromStr for PartitionTopologyCacheMode {
        type Err = String;
        fn from_str(value: &str) -> Result<Self, <Self as >::Err>;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub enum PatchStrategy {
        #[default]
        Auto,
        ClientSide,
        ServerSide,
    }
    impl PatchStrategy {
        pub fn as_str(&self) -> &'static str;
    }
    impl Display for PatchStrategy {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl FromStr for PatchStrategy {
        type Err = CosmosError;
        fn from_str(value: &str) -> Result<Self, <Self as >::Err>;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub enum PriorityLevel {
        #[default]
        High,
        Low,
    }
    impl PriorityLevel {
        pub fn as_str(&self) -> &'static str;
    }
    impl Display for PriorityLevel {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl FromStr for PriorityLevel {
        type Err = CosmosError;
        fn from_str(s: &str) -> Result<Self, <Self as >::Err>;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum QueryPlanMode {
        #[default]
        LocalPreferred,
        GatewayOnly,
    }
    impl QueryPlanMode {
        pub fn as_str(self) -> &'static str;
    }
    impl Display for QueryPlanMode {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl FromStr for QueryPlanMode {
        type Err = CosmosError;
        fn from_str(value: &str) -> Result<Self, <Self as >::Err>;
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub enum ReadConsistencyStrategy {
        Default,
        Eventual,
        Session,
        LatestCommitted,
        GlobalStrong,
    }
    impl ReadConsistencyStrategy {
        pub fn as_str(&self) -> &'static str;
    }
    impl Display for ReadConsistencyStrategy {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
    }
    impl FromStr for ReadConsistencyStrategy {
        type Err = CosmosError;
        fn from_str(s: &str) -> Result<Self, <Self as >::Err>;
    }
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub enum ServerCertificateValidation {
        #[default]
        Required,
        RequiredUnlessEmulator,
    }
    #[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
    #[non_exhaustive]
    pub enum TlsBackend {
        #[default]
        Rustls,
    }
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    #[non_exhaustive]
    pub enum Utf8DecodingMode {
        #[default]
        Strict,
        Lossy,
    }
    pub const DEFAULT_MAX_BUFFERED_QUERY_WINDOW: u64 = 1000;
    pub const DEFAULT_MAX_CONCURRENT_METADATA_ATTEMPTS: usize = 32;
    pub const DEFAULT_MAX_FAN_OUT: u32 = 100;
}
pub mod read_many {
    #[derive(Clone, Debug)]
    pub struct ItemFilter {
    }
    impl ItemFilter {
        pub fn with_parameter<impl Into<String>: Into<String>, impl Serialize: Serialize>(self, name: impl Into<String>, value: impl Serialize) -> crate::Result<Self>;
    }
    impl FromStr for ItemFilter {
        type Err = CosmosError;
        fn from_str(value: &str) -> crate::Result<Self>;
    }
    #[derive(Clone, Debug)]
    pub struct ItemSelector {
    }
    impl ItemSelector {
        pub fn with_filter<impl Into<ItemFilter>: Into<ItemFilter>>(self, filter: impl Into<ItemFilter>) -> Self;
    }
    #[derive(Clone, Debug)]
    #[non_exhaustive]
    pub enum ItemScope {
        Items(Vec<(crate::models::PartitionKey, String)>),
        Partitions(Vec<crate::models::PartitionKey>),
        FeedRanges(Vec<crate::models::FeedRange>),
    }
    impl From<ItemScope> for ItemSelector {
        fn from(selection: ItemScope) -> Self;
    }
}
#[cfg(feature = "__internal_mocking")]
pub mod test {
    pub use azure_data_cosmos_driver::options::connection_pool::ConnectionPoolOptions;
    #[derive(Clone, Copy, Debug)]
    pub struct HttpClientConfig {
    }
    #[derive(Clone, Debug)]
    pub struct HttpRequest {
        pub url: url::Url,
        pub method: azure_core::http::Method,
        pub headers: azure_core::http::headers::Headers,
        pub body: Option<bytes::Bytes>,
        pub timeout: Option<std::time::Duration>,
    }
    #[derive(Clone, Debug)]
    pub struct HttpResponse {
        pub status: u16,
        pub headers: azure_core::http::headers::Headers,
        pub body: Vec<u8>,
    }
    pub struct TransportError {
        pub error: crate::error::CosmosError,
        pub request_sent: crate::diagnostics::RequestSentStatus,
    }
    impl TransportError {
        pub fn new<impl Into<crate::error::CosmosError>: Into<crate::error::CosmosError>>(error: impl Into<crate::error::CosmosError>, request_sent: RequestSentStatus) -> Self;
    }
    impl Debug for TransportError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl Display for TransportError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    impl Error for TransportError {
        fn source(&self) -> Option<&dyn std::error::Error + 'static>;
    }
    pub trait HttpClientFactory: fmt::Debug + Send + Sync {
        fn build(&self, connection_pool: &ConnectionPoolOptions, config: HttpClientConfig) -> crate::error::Result<Arc<dyn TransportClient>>;
    }
    #[async_trait]
    pub trait TransportClient: Send + Sync + fmt::Debug {
        async fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError>;
    }
}
```
