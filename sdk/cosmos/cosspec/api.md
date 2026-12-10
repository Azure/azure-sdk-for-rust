# cosspec

- **Description**: Backend-agnostic specification tests for the Azure Cosmos DB SDK for Rust.
- **Edition**: 2021
- **Rust version**: 1.88

## Features

- `default`

```rust
#![crate_name = "cosspec"]
#![crate_type = "lib"]
pub use cosspec::profiles::ContainerProfile;
pub use cosspec::http_tap::HttpTap;
pub use cosspec::profiles::ServiceProfile;
#[macro_export]
macro_rules! assert_feed_ranges {
    ($container:expr, $n:expr $(,)?) => { ... };
}
#[macro_export]
macro_rules! assert_http_count {
    ($tap:expr, $operation:expr, $n:expr $(,)?) => { ... };
}
#[macro_export]
macro_rules! assert_http_overlap {
    ($a:expr, $b:expr $(,)?) => { ... };
}
#[macro_export]
macro_rules! assert_http_regions {
    ($tap:expr, $operation:expr, [$($region:expr),* $(,)?] $(,)?) => { ... };
}
#[macro_export]
macro_rules! assert_items_unordered {
    ($actual:expr, $expected:expr $(,)?) => { ... };
}
#[macro_export]
macro_rules! assert_status {
    ($result:expr, $status:expr $(,)?) => { ... };
    ($result:expr, $status:expr, $sub_status:expr $(,)?) => { ... };
}
#[proc_macro_attribute]
#[spec_test]
pub fn main();
#[derive(Debug)]
pub struct ExclusiveAccount {
}
impl ExclusiveAccount {
    pub async fn bring_region_online(&self, region: RegionAlias) -> SpecResult;
    pub fn client(&self) -> &CosmosClient;
    pub async fn create_container(&self, profile: ContainerProfile) -> SpecResult<ExclusiveContainer>;
    pub fn regions(&self) -> &'static [RegionAlias];
    pub async fn take_region_offline(&self, region: RegionAlias) -> SpecResult;
}
impl Inject for ExclusiveAccount {
    const KIND: ParamKind = ParamKind::ExclusiveAccount;
    async fn inject(ctx: &Arc<SpecContext>, index: usize) -> SpecResult<Self>;
}
pub struct ExclusiveContainer {
}
impl ExclusiveContainer {
    pub fn client(&self) -> &ContainerClient;
    pub async fn client_with_faults<impl IntoIterator<Item = Fault>: IntoIterator<Item = Fault>>(&self, faults: impl IntoIterator<Item = Fault>) -> SpecResult<ContainerClient>;
    pub fn dataset(&self) -> Dataset;
    pub async fn feed_range_count(&self) -> SpecResult<usize>;
    pub fn name(&self) -> &str;
    pub async fn query_all<T: DeserializeOwned + Send + 'static>(&self, query: &str) -> SpecResult<Vec<T>>;
    pub fn regions(&self) -> &'static [RegionAlias];
    pub async fn simple_partition_merge(&self) -> SpecResult;
    pub async fn simple_partition_split(&self) -> SpecResult;
    pub async fn split(&self) -> SpecResult;
}
impl Inject for ExclusiveContainer {
    const KIND: ParamKind = ParamKind::ExclusiveContainer;
    async fn inject(ctx: &Arc<SpecContext>, index: usize) -> SpecResult<Self>;
}
pub struct ExclusiveDatabase {
}
impl ExclusiveDatabase {
    pub fn client(&self) -> &DatabaseClient;
    pub async fn create_container(&self, profile: ContainerProfile) -> SpecResult<ExclusiveContainer>;
    pub fn name(&self) -> &str;
}
impl Inject for ExclusiveDatabase {
    const KIND: ParamKind = ParamKind::ExclusiveDatabase;
    async fn inject(ctx: &Arc<SpecContext>, index: usize) -> SpecResult<Self>;
}
#[derive(Debug)]
pub struct InvalidConfiguration(pub String);
impl Display for InvalidConfiguration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result;
}
impl Error for InvalidConfiguration {
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegionMap {
}
impl RegionMap {
    pub fn iter(&self) -> impl Iterator<Item = (RegionAlias, &Region)>;
    pub fn new<impl FnMut(RegionAlias) -> Option<Region>: FnMut(RegionAlias) -> Option<Region>>(profile: ServiceProfile, resolve: impl FnMut(RegionAlias) -> Option<Region>) -> SpecResult<Self>;
    pub fn preferred(&self) -> Vec<Region>;
    pub fn region(&self, alias: RegionAlias) -> SpecResult<Region>;
}
pub struct SharedContainer {
}
impl SharedContainer {
    pub fn client(&self) -> &ContainerClient;
    pub async fn client_with_faults<impl IntoIterator<Item = Fault>: IntoIterator<Item = Fault>>(&self, faults: impl IntoIterator<Item = Fault>) -> SpecResult<ContainerClient>;
    pub fn dataset(&self) -> Dataset;
    pub fn name(&self) -> &str;
    pub async fn query_all<T: DeserializeOwned + Send + 'static>(&self, query: &str) -> SpecResult<Vec<T>>;
    pub fn regions(&self) -> &'static [RegionAlias];
}
impl Inject for SharedContainer {
    const KIND: ParamKind = ParamKind::SharedContainer;
    async fn inject(ctx: &Arc<SpecContext>, index: usize) -> SpecResult<Self>;
}
#[derive(Debug)]
pub struct SpecContext {
}
impl SpecContext {
    pub fn demand(&self, capability: Capability) -> SpecResult;
    pub fn regions(&self) -> &'static [RegionAlias];
    pub fn service_profile(&self) -> ServiceProfile;
    pub fn tap(&self) -> &HttpTap;
}
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Capability {
    TopologyControl,
    SimpleSplitMerge,
    RegionControl,
    MultiRegion,
    MultiWrite,
    AccountIsolation,
}
impl Capability {
    const ALL: &'static [Capability] = _;
    pub fn name(self) -> &'static str;
}
impl Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Deserialize)]
pub enum RegionAlias {
    PrimaryReadWrite,
    SecondaryReadOnly,
    SecondaryReadWrite,
}
impl RegionAlias {
    pub fn name(self) -> &'static str;
}
impl Display for RegionAlias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
}
pub type SpecError = Box<dyn std::error::Error + Send + Sync>;
pub type SpecResult<T = ()> = Result<T, SpecError>;
pub mod backend {
    #[derive(Clone, Debug, Default)]
    pub struct ClientOptions {
        pub observer: Option<std::sync::Arc<dyn TransportObserver>>,
        pub faults: Vec<std::sync::Arc<azure_data_cosmos::fault_injection::FaultInjectionRule>>,
    }
    #[derive(Debug)]
    pub struct EmulatorBackend {
    }
    impl EmulatorBackend {
        pub fn new(config: &EmulatorConfig) -> Self;
        pub fn new_vnext(config: &EmulatorConfig) -> Self;
    }
    #[async_trait]
    impl Backend for EmulatorBackend {
        fn capabilities(&self, profile: ServiceProfile) -> Vec<Capability>;
        fn kind(&self) -> &'static str;
        async fn open_account(&self, profile: ServiceProfile) -> SpecResult<Arc<dyn BackendAccount>>;
        fn profiles(&self) -> Vec<ServiceProfile>;
    }
    #[derive(Debug)]
    pub struct InMemoryBackend {
    }
    impl InMemoryBackend {
        pub fn new(profiles: Vec<ServiceProfile>) -> Self;
    }
    #[async_trait]
    impl Backend for InMemoryBackend {
        fn capabilities(&self, profile: ServiceProfile) -> Vec<Capability>;
        fn kind(&self) -> &'static str;
        async fn open_account(&self, profile: ServiceProfile) -> SpecResult<Arc<dyn BackendAccount>>;
        fn profiles(&self) -> Vec<ServiceProfile>;
    }
    impl Default for InMemoryBackend {
        fn default() -> Self;
    }
    #[derive(Debug)]
    pub struct LiveBackend {
    }
    impl LiveBackend {
        pub fn new(config: &LiveConfig) -> SpecResult<Self>;
    }
    #[async_trait]
    impl Backend for LiveBackend {
        fn capabilities(&self, profile: ServiceProfile) -> Vec<Capability>;
        fn kind(&self) -> &'static str;
        fn metadata(&self) -> serde_json::Value;
        async fn open_account(&self, profile: ServiceProfile) -> SpecResult<Arc<dyn BackendAccount>>;
        async fn prepare(&self, profiles: &[ServiceProfile]) -> SpecResult;
        fn profiles(&self) -> Vec<ServiceProfile>;
    }
    pub struct ViaTopology<'a>(pub &'a dyn TopologyControl);
    #[async_trait]
    impl SimpleSplitMerge for ViaTopology<'_> {
        async fn simple_partition_merge(&self, database: &str, container: &str) -> SpecResult;
        async fn simple_partition_split(&self, database: &str, container: &str) -> SpecResult;
    }
    #[async_trait]
    pub trait Backend: Send + Sync + Debug {
        fn capabilities(&self, profile: ServiceProfile) -> Vec<Capability>;
        fn kind(&self) -> &'static str;
        fn metadata(&self) -> serde_json::Value;
        fn name(&self) -> &str;
        async fn open_account(&self, profile: ServiceProfile) -> SpecResult<Arc<dyn BackendAccount>>;
        async fn prepare(&self, _profiles: &[ServiceProfile]) -> SpecResult;
        fn profiles(&self) -> Vec<ServiceProfile>;
        fn supports(&self, profile: ServiceProfile) -> bool;
    }
    #[async_trait]
    pub trait BackendAccount: Send + Sync + Debug {
        async fn client(&self, options: ClientOptions) -> SpecResult<CosmosClient>;
        fn endpoint(&self) -> String;
        fn profile(&self) -> ServiceProfile;
        fn provisioner(&self) -> &dyn Provisioner;
        async fn ready(&self, _options: ClientOptions, _database: &str, _container: &str, _dataset: &crate::testdata::Dataset) -> SpecResult;
        fn region_control(&self) -> Option<&dyn RegionControl>;
        fn regions(&self) -> &RegionMap;
        fn simple_split_merge(&self) -> Option<Box<dyn SimpleSplitMerge + '_>>;
        fn topology(&self) -> Option<&dyn TopologyControl>;
    }
    #[async_trait]
    pub trait RegionControl: Send + Sync {
        async fn set_offline(&self, region: &Region) -> SpecResult;
        async fn set_online(&self, region: &Region) -> SpecResult;
    }
    #[async_trait]
    pub trait SimpleSplitMerge: Send + Sync {
        async fn simple_partition_merge(&self, database: &str, container: &str) -> SpecResult;
        async fn simple_partition_split(&self, database: &str, container: &str) -> SpecResult;
    }
    #[async_trait]
    pub trait TopologyControl: Send + Sync {
        async fn merge(&self, database: &str, container: &str, left: &FeedRange, right: &FeedRange) -> SpecResult;
        async fn partitions(&self, database: &str, container: &str) -> SpecResult<Vec<FeedRange>>;
        async fn split(&self, database: &str, container: &str, partition: &FeedRange, at: Option<EffectivePartitionKey>) -> SpecResult;
        async fn split_all(&self, database: &str, container: &str) -> SpecResult;
    }
}
pub mod config {
    #[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct BackendsConfig {
        #[serde(default)]
        pub inmemory: InMemoryConfig,
        #[serde(default)]
        pub emulator: EmulatorConfig,
        #[serde(default, rename = "emulator-vnext")]
        pub emulator_vnext: EmulatorConfig,
        #[serde(default)]
        pub live: LiveConfig,
    }
    #[derive(Clone, Debug, PartialEq, serde::Deserialize)]
    #[serde(default, deny_unknown_fields)]
    pub struct CatalogConfig {
        pub environment: String,
        pub key_vault_secret_uri_env: String,
    }
    impl Default for CatalogConfig {
        fn default() -> Self;
    }
    #[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct EmulatorConfig {
        #[serde(default)]
        pub enabled: bool,
        pub endpoint: Option<String>,
        #[serde(default)]
        pub profiles: std::collections::BTreeMap<crate::ServiceProfile, ProfileToggle>,
    }
    impl EmulatorConfig {
        pub fn endpoint(&self) -> &str;
        pub fn profiles(&self) -> Vec<ServiceProfile>;
    }
    #[derive(Clone, Debug, PartialEq, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct InMemoryConfig {
        #[serde(default = "enabled")]
        pub enabled: bool,
        #[serde(default)]
        pub profiles: std::collections::BTreeMap<crate::ServiceProfile, ProfileToggle>,
    }
    impl InMemoryConfig {
        pub fn profiles(&self) -> Vec<ServiceProfile>;
    }
    impl Default for InMemoryConfig {
        fn default() -> Self;
    }
    #[derive(Clone, Debug, PartialEq, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct LiveAccountConfig {
        #[serde(default = "enabled")]
        pub enabled: bool,
        pub endpoint: Option<String>,
        pub endpoint_env: Option<String>,
        pub selector: Option<String>,
        pub auth: Option<LiveAuth>,
        #[serde(default)]
        pub regions: std::collections::BTreeMap<crate::RegionAlias, azure_data_cosmos::options::Region>,
    }
    #[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct LiveConfig {
        #[serde(default)]
        pub enabled: bool,
        #[serde(default)]
        pub current_job: bool,
        #[serde(default)]
        pub catalog: CatalogConfig,
        #[serde(default)]
        pub profiles: std::collections::BTreeMap<crate::ServiceProfile, LiveAccountConfig>,
    }
    impl LiveConfig {
        pub fn accounts(&self) -> BTreeMap<ServiceProfile, LiveAccountConfig>;
    }
    #[derive(Clone, Debug, PartialEq, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct ProfileToggle {
        #[serde(default = "enabled")]
        pub enabled: bool,
    }
    #[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct SpecConfig {
        #[serde(default)]
        pub groups: Vec<String>,
        #[serde(default)]
        pub backends: BackendsConfig,
    }
    impl SpecConfig {
        pub fn backends(&self) -> SpecResult<Vec<Arc<dyn Backend>>>;
        pub fn load(path: &Path) -> SpecResult<Self>;
        pub fn parse(text: &str) -> SpecResult<Self>;
        pub fn validate(&self) -> SpecResult;
    }
    #[derive(Clone, Debug, PartialEq, serde::Deserialize)]
    #[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
    pub enum LiveAuth {
        Key { key_env: String },
        Entra,
    }
    pub const CONFIG_ARG: &str = "--config";
    pub const EMULATOR_ENDPOINT: &str = "https://localhost:8081/";
}
pub mod faults {
    pub use azure_data_cosmos_driver::fault_injection::FaultOperationType as Op;
    pub fn delay(operation: azure_data_cosmos::fault_injection::FaultOperationType, delay: std::time::Duration) -> Fault;
    pub fn error(operation: azure_data_cosmos::fault_injection::FaultOperationType, error: azure_data_cosmos::fault_injection::FaultInjectionErrorType) -> Fault;
    pub fn throttle(operation: azure_data_cosmos::fault_injection::FaultOperationType) -> Fault;
    #[derive(Clone, Debug)]
    pub struct Fault {
    }
    impl Fault {
        pub fn in_region(self, region: RegionAlias) -> Self;
        pub fn times(self, n: u32) -> Self;
    }
}
pub mod http_tap {
    pub fn fan_out(observers: Vec<std::sync::Arc<dyn TransportObserver>>) -> std::sync::Arc<dyn TransportObserver>;
    #[derive(Clone, Debug)]
    pub struct HttpRecord {
        pub sequence: u64,
        pub method: String,
        pub url: String,
        pub operation: Option<String>,
        pub operation_type: Option<azure_data_cosmos_driver::models::OperationType>,
        pub resource_type: Option<azure_data_cosmos_driver::models::ResourceType>,
        pub transport_mode: Option<&'static str>,
        pub execution_context: Option<azure_data_cosmos_driver::ExecutionContext>,
        pub effective_partition_key: Option<azure_data_cosmos_driver::models::EffectivePartitionKey>,
        pub consistency_level: Option<&'static str>,
        pub read_consistency_strategy: Option<azure_data_cosmos_driver::options::ReadConsistencyStrategy>,
        pub headers: Option<azure_core::http::headers::Headers>,
        pub region: Option<String>,
        pub region_alias: Option<String>,
        pub activity_id: Option<String>,
        pub label: Option<String>,
        pub started_at: std::time::Instant,
        pub completed_at: Option<std::time::Instant>,
        pub outcome: Option<azure_data_cosmos_driver::transport_observer::HttpOutcomeKind>,
        pub request_body: Option<bytes::Bytes>,
        pub response_body: Option<bytes::Bytes>,
    }
    impl HttpRecord {
        pub fn duration(&self) -> Option<Duration>;
        pub fn is(&self, operation: &str) -> bool;
        pub fn overlaps(&self, other: &HttpRecord) -> bool;
        pub fn status(&self) -> Option<u16>;
        pub fn was_cancelled(&self) -> bool;
    }
    #[derive(Clone, Debug, Default)]
    pub struct HttpTap {
    }
    impl HttpTap {
        pub fn clear(&self);
        pub fn labeled_observer<impl Into<String>: Into<String>>(&self, label: impl Into<String>) -> Arc<dyn TransportObserver>;
        pub fn new() -> Self;
        pub fn observer(&self) -> Arc<dyn TransportObserver>;
        pub fn operation(&self, operation: &str) -> Vec<HttpRecord>;
        pub fn records(&self) -> Vec<HttpRecord>;
        pub fn with_region_aliases<impl IntoIterator<Item = (String, String)>: IntoIterator<Item = (String, String)>>(aliases: impl IntoIterator<Item = (String, String)>) -> Self;
    }
    impl Inject for crate::HttpTap {
        const KIND: ParamKind = ParamKind::HttpTap;
        async fn inject(ctx: &Arc<SpecContext>, _index: usize) -> SpecResult<Self>;
    }
    impl TransportObserver for HttpTap {
        fn on_complete(&self, exchange: &HttpExchange, outcome: &HttpOutcome);
        fn on_start(&self, exchange: &HttpExchange);
    }
}
pub mod manifest {
    pub const MANIFEST_FILE: &str = "manifest.json";
    pub const MANIFEST_KIND: &str = "cosspec-run";
    pub const MANIFEST_VERSION: u32 = 1;
}
pub mod profiles {
    pub fn basic_items() -> ContainerProfile;
    pub fn empty() -> ContainerProfile;
    #[derive(Clone, Copy, Debug)]
    pub struct ContainerProfile {
        pub name: &'static str,
        pub partition_key_path: &'static str,
        pub physical_partitions: u32,
        pub dataset: fn() -> crate::testdata::Dataset,
    }
    #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Deserialize)]
    pub enum ServiceProfile {
        SingleRegion,
        MultiRead,
        MultiWrite,
    }
    impl ServiceProfile {
        const ALL: &'static [ServiceProfile] = _;
        pub fn capabilities(self) -> &'static [Capability];
        pub fn from_name(name: &str) -> Option<Self>;
        pub fn name(self) -> &'static str;
        pub fn regions(self) -> &'static [RegionAlias];
    }
    impl Display for ServiceProfile {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
}
pub mod provision {
    #[derive(Debug, Default)]
    pub struct ControlPlaneProvisioner;
    #[async_trait]
    impl Provisioner for ControlPlaneProvisioner {
        async fn create_container(&self, client: &CosmosClient, database: &str, container: &str, profile: &ContainerProfile) -> SpecResult;
        async fn create_database(&self, client: &CosmosClient, database: &str) -> SpecResult;
        async fn delete_container(&self, client: &CosmosClient, database: &str, container: &str) -> SpecResult;
        async fn delete_database(&self, client: &CosmosClient, database: &str) -> SpecResult;
        async fn list_databases(&self, client: &CosmosClient) -> SpecResult<Vec<String>>;
    }
    #[async_trait]
    pub trait Provisioner: Send + Sync + Debug {
        async fn create_container(&self, client: &CosmosClient, database: &str, container: &str, profile: &ContainerProfile) -> SpecResult;
        async fn create_database(&self, client: &CosmosClient, database: &str) -> SpecResult;
        async fn delete_container(&self, client: &CosmosClient, database: &str, container: &str) -> SpecResult;
        async fn delete_database(&self, client: &CosmosClient, database: &str) -> SpecResult;
        async fn list_databases(&self, client: &CosmosClient) -> SpecResult<Vec<String>>;
    }
    pub const RU_PER_PHYSICAL_PARTITION: u64 = 10_000;
}
pub mod results {
    #[derive(Clone, Debug, serde::Serialize)]
    pub struct PanicRecord {
        pub message: String,
        pub location: Option<String>,
        pub backtrace: String,
    }
    #[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
    pub struct ResourceRecord {
        pub kind: ResourceKind,
        pub origin: Origin,
        pub name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub database: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub profile: Option<&'static str>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub parameter: Option<&'static str>,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Origin {
        Created,
        Pooled,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ResourceKind {
        Account,
        Database,
        Container,
    }
    pub const BODY_LIMIT: usize = 4096;
    pub const NO_PRUNE_ARG: &str = "--no-prune";
    pub const RESULTS_DIR_ARG: &str = "--results-dir";
    pub const RESULT_VERSION: u32 = 1;
    pub const RUN_LOGS_FILE: &str = "run-logs.json";
}
pub mod testdata {
    #[derive(Clone, Debug, Default, Eq, PartialEq)]
    pub struct Dataset(/* private fields */);
    impl Dataset {
        pub fn all(&self) -> Vec<Item>;
        pub fn empty() -> Self;
        pub fn get(&self, id: &str) -> Item;
        pub fn is_empty(&self) -> bool;
        pub fn len(&self) -> usize;
        pub fn take(&self, n: usize) -> Vec<Item>;
    }
    #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Deserialize, serde::Serialize)]
    pub struct Item {
        pub id: String,
        pub pk: String,
        pub value: i64,
    }
    impl Item {
        pub fn new<impl Into<String>: Into<String>, impl Into<String>: Into<String>>(id: impl Into<String>, pk: impl Into<String>, value: i64) -> Self;
        pub fn partition_key(&self) -> PartitionKey;
    }
    pub mod items {
        pub fn basic_items() -> super::Dataset;
    }
}
pub mod trace_capture {
    #[derive(Clone, Debug)]
    pub struct LogRecord {
        pub t_ms: f64,
        pub level: tracing::Level,
        pub target: String,
        pub message: String,
        pub fields: Fields,
        pub span: Option<usize>,
        pub activity_id: Option<String>,
        pub file: Option<&'static str>,
        pub line: Option<u32>,
        pub trial: Option<String>,
    }
    #[derive(Clone, Debug)]
    pub struct SpanRecord {
        pub id: usize,
        pub parent: Option<usize>,
        pub name: &'static str,
        pub target: &'static str,
        pub level: tracing::Level,
        pub fields: Fields,
        pub start_ms: f64,
        pub end_ms: Option<f64>,
    }
    #[derive(Clone)]
    pub struct TraceCapture {
    }
    impl TraceCapture {
        pub fn begin<impl Into<String>: Into<String>>(&self, name: impl Into<String>, start: Instant) -> (TrialTrace, Span);
        pub fn new() -> Self;
        pub fn take_run_logs(&self) -> Vec<LogRecord>;
    }
    impl Default for TraceCapture {
        fn default() -> Self;
    }
    impl<S> Layer<S> for TraceCapture where S: Subscriber + for<'a> LookupSpan<'a> {
        fn on_close(&self, id: Id, ctx: Context<'_, S>);
        fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>);
        fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>);
        fn on_record(&self, id: &Id, values: &Record<'_>, ctx: Context<'_, S>);
    }
    #[derive(Debug, Default)]
    pub struct TrialCapture {
        pub logs: Vec<LogRecord>,
        pub spans: Vec<SpanRecord>,
    }
    pub struct TrialTrace {
    }
    impl TrialTrace {
        pub fn finish(self) -> TrialCapture;
    }
    #[derive(Clone, Debug, PartialEq)]
    pub enum FieldValue {
        Bool(bool),
        I64(i64),
        U64(u64),
        F64(f64),
        Str(String),
    }
    impl Display for FieldValue {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;
    }
    pub type Fields = Vec<(&'static str, FieldValue)>;
    pub const TRIAL_TARGET: &str = "cosspec::trial";
}
```
