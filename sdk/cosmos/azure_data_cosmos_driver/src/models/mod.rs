// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Data models for Cosmos DB management and metadata operations.
//!
//! This module contains types representing Cosmos DB resources (accounts, databases, containers)
//! and their supporting structures. These are for **metadata/management operations only**.
//!
//! **Important**: This module does NOT contain data plane item/document types.
//! The driver is schema-agnostic - data plane operations work with raw bytes (`&[u8]`).

mod account_reference;
mod activity_id;
mod connection_string;
mod consistency_level;
mod continuation_token;
pub(crate) mod cosmos_headers;
mod cosmos_operation;
mod cosmos_resource_reference;
mod cosmos_response;
#[cfg(feature = "unstable_dtx")]
mod distributed_transaction;
mod finite_f64;
pub(crate) mod partition_key;
mod patch;
mod precondition;
mod request_charge;
pub(crate) mod resource_id;
mod resource_reference;
mod response_body;
mod session_token_segment;
mod transactional_batch;
mod user_agent;
pub(crate) mod vector_session_token;
pub(crate) use cosmos_headers::request_header_names;
pub(crate) use finite_f64::FiniteF64;
#[allow(dead_code)]
pub mod effective_partition_key;
mod feed_range;
// Used by `driver::dataflow::order_by` to hash complex resume values into
// a bounded 128-bit representation (mirrors .NET's complex-key encoding).
pub(crate) mod murmur_hash;
#[allow(dead_code)]
pub mod partition_key_range;
#[allow(dead_code)]
pub(crate) mod range;

pub use account_reference::{AccountReference, AccountReferenceBuilder, Credential};
pub use activity_id::ActivityId;
pub use connection_string::ConnectionString;
pub(crate) use consistency_level::DefaultConsistencyLevel;
#[cfg(test)]
pub(crate) use continuation_token::query_token_compatibility;
pub use continuation_token::ContinuationToken;
pub(crate) use continuation_token::ResolvedToken;
pub use cosmos_headers::{
    AutoscaleAutoUpgradePolicy, AutoscaleThroughputPolicy, CosmosRequestHeaders,
    CosmosResponseHeaders, MaxItemCountHint, OfferAutoscaleSettings,
};
pub use cosmos_operation::{ChangeFeedStartFrom, CosmosOperation};
pub use cosmos_resource_reference::CosmosResourceReference;
pub(crate) use cosmos_resource_reference::ResourcePaths;
pub use cosmos_response::CosmosResponse;
pub(crate) use cosmos_response::CosmosResponsePayload;
#[cfg(feature = "unstable_dtx")]
pub use distributed_transaction::{
    DistributedTransactionOperation, DistributedTransactionOperationKind,
    DistributedTransactionOperationResult, DistributedTransactionRequest,
    DistributedTransactionResponse, DistributedTransactionResultBody, DistributedTransactionTarget,
    DistributedTransactionType,
};
pub(crate) use patch::parse_patch_request;
pub use resource_id::is_database_rid;
// Cosmos status types are owned by `crate::error::cosmos_status` (canonical home,
// tightly coupled to the typed Cosmos error). Re-exported here for ergonomic access
// via the historic `crate::models::CosmosStatus` path used throughout the driver
// internals.
pub use crate::error::cosmos_status::{CosmosStatus, SubStatusCode};
pub use effective_partition_key::EffectivePartitionKey;
pub use feed_range::{partition_key_bounds, FeedRange};
pub use partition_key::{PartitionKey, PartitionKeyValue};
pub(crate) use patch::MAX_SERVER_SIDE_PATCH_OPERATIONS;
pub use patch::{
    CosmosNumber, PatchInstructions, PatchOperation, PatchTrackingId,
    DEFAULT_PATCH_TRACKING_CAPACITY, PATCH_TRACKING_PROPERTY, PATCH_TRACKING_RETENTION,
};
pub use precondition::Precondition;
pub use request_charge::RequestCharge;
pub use resource_reference::ContainerReference;
pub use resource_reference::{DatabaseReference, ItemReference};
pub use resource_reference::{
    PartitionKeyRangeReference, StoredProcedureReference, TriggerReference, UdfReference,
};
pub use response_body::ResponseBody;
pub use session_token_segment::SessionTokenSegment;
pub use user_agent::UserAgent;
pub(crate) use user_agent::{
    normalize_wrapping_sdk_identifier, UserAgentFeatureFlags, DRIVER_VERSION_KEY, FEATURE_FLAGS_KEY,
};

pub(crate) use account_reference::AccountEndpoint;

use serde::{Deserialize, Serialize};
use std::borrow::Cow;

/// Properties of a Cosmos DB database.
///
/// Returned by database read/query operations and used when creating databases.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[non_exhaustive]
#[serde(rename_all = "camelCase")]
#[allow(dead_code)] // Reserved wire-format model for read-database/query-databases responses.
pub(crate) struct DatabaseProperties {
    /// Unique identifier for the database within the account.
    pub id: Cow<'static, str>,

    /// System-managed properties (e.g., _rid, _ts, _etag).
    #[serde(flatten)]
    pub system_properties: SystemProperties,
}

impl DatabaseProperties {}

/// Properties of a Cosmos DB container.
///
/// Returned by container read/query operations and used when creating/updating containers.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[non_exhaustive]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerProperties {
    /// Unique identifier for the container within the database.
    pub id: Cow<'static, str>,

    /// Partition key definition specifying the partition key path(s).
    pub partition_key: PartitionKeyDefinition,

    /// Vector embedding policy; drives `VectorDistance` ordering in query plans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_embedding_policy: Option<VectorEmbeddingPolicy>,

    /// System-managed properties (e.g., _rid, _ts, _etag).
    #[serde(flatten)]
    pub system_properties: SystemProperties,
}

/// Vector embedding policy of a container.
///
/// Fields the driver does not model are kept in `extra` so the policy
/// round-trips unchanged to the query planner.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VectorEmbeddingPolicy {
    /// Vector embeddings declared on the container.
    #[serde(default)]
    pub vector_embeddings: Vec<VectorEmbedding>,

    /// Properties this version of the driver does not model.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// A single vector embedding of a [`VectorEmbeddingPolicy`].
///
/// Everything except `path` is optional so an unexpected policy shape
/// cannot fail container resolution.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VectorEmbedding {
    /// Path to the property containing the vector (e.g., `/embedding`).
    pub path: String,

    /// Element data type (e.g., `float32`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_type: Option<String>,

    /// Number of dimensions in the vector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<u32>,

    /// Distance function (e.g., `cosine`, `dotproduct`, `euclidean`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distance_function: Option<String>,

    /// Properties this version of the driver does not model.
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// Partition key definition for a container.
///
/// Specifies the JSON path(s) used for partitioning data across physical partitions.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[non_exhaustive]
#[serde(rename_all = "camelCase")]
pub struct PartitionKeyDefinition {
    /// List of partition key paths (e.g., `["/tenantId"]` for single partition key).
    paths: Vec<Cow<'static, str>>,

    /// Partition key kind (Hash is the standard).
    #[serde(default)]
    kind: PartitionKeyKind,

    /// Partition key hashing version.
    ///
    /// The service omits this field for legacy V1 containers; V2 and MultiHash
    /// container definitions always include an explicit version.
    #[serde(default = "default_pk_version")]
    version: PartitionKeyVersion,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartitionKeyDefinitionWire {
    paths: Vec<Cow<'static, str>>,
    #[serde(default)]
    kind: PartitionKeyKind,
    #[serde(default)]
    version: PartitionKeyVersionWire,
}

#[derive(Default)]
enum PartitionKeyVersionWire {
    #[default]
    Missing,
    Present(PartitionKeyVersion),
}

impl<'de> Deserialize<'de> for PartitionKeyVersionWire {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        PartitionKeyVersion::deserialize(deserializer).map(Self::Present)
    }
}

impl<'de> Deserialize<'de> for PartitionKeyDefinition {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = PartitionKeyDefinitionWire::deserialize(deserializer)?;
        match wire.version {
            PartitionKeyVersionWire::Missing => Ok(Self {
                paths: wire.paths,
                kind: PartitionKeyKind::Hash,
                version: default_pk_version(),
            }),
            PartitionKeyVersionWire::Present(version)
                if wire.kind == PartitionKeyKind::MultiHash
                    && version != PartitionKeyVersion::V2 =>
            {
                Err(serde::de::Error::custom("MultiHash requires version 2"))
            }
            PartitionKeyVersionWire::Present(version) => Ok(Self {
                paths: wire.paths,
                kind: wire.kind,
                version,
            }),
        }
    }
}

impl PartitionKeyDefinition {
    /// Creates a new [`PartitionKeyDefinition`] from the provided partition key paths.
    ///
    /// The [`PartitionKeyKind`] is inferred automatically:
    /// - [`PartitionKeyKind::Hash`] for a single path
    /// - [`PartitionKeyKind::MultiHash`] for multiple paths (hierarchical partition keys)
    ///
    /// The version defaults to [`PartitionKeyVersion::V2`].
    pub fn new(paths: Vec<Cow<'static, str>>) -> Self {
        let kind = if paths.len() > 1 {
            PartitionKeyKind::MultiHash
        } else {
            PartitionKeyKind::Hash
        };
        Self {
            paths,
            kind,
            version: PartitionKeyVersion::V2,
        }
    }

    /// Returns the partition key paths.
    pub fn paths(&self) -> &[Cow<'static, str>] {
        &self.paths
    }

    /// Returns the partition key version.
    pub fn version(&self) -> PartitionKeyVersion {
        self.version
    }

    /// Returns the partition key kind.
    pub fn kind(&self) -> PartitionKeyKind {
        self.kind
    }

    /// Returns true if the given partition key value is complete for this definition (i.e. has values for all paths).
    pub fn is_complete(&self, pk: &PartitionKey) -> bool {
        pk.len() == self.paths.len()
    }

    /// Overrides the [`PartitionKeyKind`] inferred by [`new`](Self::new).
    ///
    /// Most callers should rely on the automatic inference; this setter is for
    /// the rare case where the wire-side kind must differ from the path count.
    pub fn with_kind(mut self, kind: PartitionKeyKind) -> Self {
        self.kind = kind;
        self
    }

    /// Overrides the [`PartitionKeyVersion`] (defaults to [`PartitionKeyVersion::V2`]).
    pub fn with_version(mut self, version: PartitionKeyVersion) -> Self {
        self.version = version;
        self
    }
}

/// Creates a single-path [`PartitionKeyDefinition`] from a string slice.
///
/// # Examples
///
/// ```
/// use azure_data_cosmos_driver::models::PartitionKeyDefinition;
///
/// let pk_def: PartitionKeyDefinition = "/tenantId".into();
/// assert_eq!(pk_def.paths()[0].as_ref(), "/tenantId");
/// ```
impl From<&str> for PartitionKeyDefinition {
    fn from(value: &str) -> Self {
        Self::new(vec![Cow::from(value.to_string())])
    }
}

/// Creates a single-path [`PartitionKeyDefinition`] from a [`String`].
impl From<String> for PartitionKeyDefinition {
    fn from(value: String) -> Self {
        Self::new(vec![Cow::from(value)])
    }
}

/// Creates a two-path (hierarchical) [`PartitionKeyDefinition`] from a tuple.
///
/// # Examples
///
/// ```
/// use azure_data_cosmos_driver::models::{PartitionKeyDefinition, PartitionKeyKind};
///
/// let pk_def: PartitionKeyDefinition = ("/tenantId", "/userId").into();
/// assert_eq!(pk_def.paths().len(), 2);
/// assert_eq!(pk_def.kind(), PartitionKeyKind::MultiHash);
/// ```
impl<S1: Into<String>, S2: Into<String>> From<(S1, S2)> for PartitionKeyDefinition {
    fn from(value: (S1, S2)) -> Self {
        Self::new(vec![Cow::from(value.0.into()), Cow::from(value.1.into())])
    }
}

/// Creates a three-path (hierarchical) [`PartitionKeyDefinition`] from a tuple.
impl<S1: Into<String>, S2: Into<String>, S3: Into<String>> From<(S1, S2, S3)>
    for PartitionKeyDefinition
{
    fn from(value: (S1, S2, S3)) -> Self {
        Self::new(vec![
            Cow::from(value.0.into()),
            Cow::from(value.1.into()),
            Cow::from(value.2.into()),
        ])
    }
}

/// The serde default for a [`PartitionKeyDefinition`] `version` field that is
/// absent on the wire.
///
/// The Cosmos service omits `version` **only** for legacy V1 (Hash) containers;
/// V2 and MultiHash container definitions always serialize an explicit
/// `version: 2`. So an absent version unambiguously means a V1 container.
///
/// This default only affects deserialization of a version-less definition read
/// back from the service. The create path ([`PartitionKeyDefinition::new`])
/// hard-codes `V2` independently and is unaffected.
///
/// Defaulting to V2 here previously broke Gateway 2.0 (thin-client) point-op
/// routing: the client computes the EffectivePartitionKey (EPK) client-side, so
/// a V1 container mis-detected as V2 produced a V2 (MurmurHash3-128) EPK the
/// proxy could not reconcile with the container's V1 routing map, stalling
/// point operations until timeout. This matches the .NET/Java convention where
/// an absent partition-key version deserializes to V1.
fn default_pk_version() -> PartitionKeyVersion {
    PartitionKeyVersion::V1
}

/// Partition key version.
///
/// Cosmos DB uses numeric wire values for partition key version:
/// - `1` -> `V1`
/// - `2` -> `V2`
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
#[non_exhaustive]
pub enum PartitionKeyVersion {
    /// Partition key version 1.
    V1,
    /// Partition key version 2.
    V2,
}

impl PartitionKeyVersion {
    /// Returns the wire value used by Cosmos DB.
    pub const fn value(self) -> u32 {
        match self {
            PartitionKeyVersion::V1 => 1,
            PartitionKeyVersion::V2 => 2,
        }
    }
}

impl TryFrom<u32> for PartitionKeyVersion {
    type Error = &'static str;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::V1),
            2 => Ok(Self::V2),
            _ => Err("invalid partition key version; expected 1 or 2"),
        }
    }
}

impl From<PartitionKeyVersion> for u32 {
    fn from(version: PartitionKeyVersion) -> Self {
        version.value()
    }
}

/// Partition key kind.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[non_exhaustive]
pub enum PartitionKeyKind {
    /// Hash partitioning (standard, single partition key path).
    #[default]
    Hash,
    /// Multi-path (hierarchical) partition keys.
    MultiHash,
    /// Range partitioning (legacy).
    Range,
}

/// System-managed properties present on all Cosmos DB resources.
#[derive(Clone, Default, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[non_exhaustive]
pub(crate) struct SystemProperties {
    /// Resource ID (internal identifier).
    #[serde(rename = "_rid", skip_serializing_if = "Option::is_none")]
    pub rid: Option<String>,

    /// Resource timestamp (last modified time in Unix epoch seconds).
    #[serde(rename = "_ts", skip_serializing_if = "Option::is_none")]
    pub ts: Option<u64>,

    /// ETag for optimistic concurrency control.
    #[serde(rename = "_etag", skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
}

/// The type of resource being operated on.
///
/// Used to identify the Cosmos DB resource category for routing and authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ResourceType {
    /// Database account (root level).
    DatabaseAccount,
    /// A database within an account.
    Database,
    /// A container (collection) within a database.
    DocumentCollection,
    /// A document (item) within a container.
    Document,
    /// A stored procedure within a container.
    StoredProcedure,
    /// A trigger within a container.
    Trigger,
    /// A user-defined function within a container.
    UserDefinedFunction,
    /// A partition key range within a container.
    PartitionKeyRange,
    /// An offer (throughput configuration).
    Offer,
    /// Distributed transaction coordinator batch.
    #[cfg(feature = "unstable_dtx")]
    DistributedTransactionBatch,
}

impl ResourceType {
    /// Returns the string representation of this resource type.
    pub fn as_str(self) -> &'static str {
        match self {
            ResourceType::DatabaseAccount => "database_account",
            ResourceType::Database => "database",
            ResourceType::DocumentCollection => "document_collection",
            ResourceType::Document => "document",
            ResourceType::StoredProcedure => "stored_procedure",
            ResourceType::Trigger => "trigger",
            ResourceType::UserDefinedFunction => "user_defined_function",
            ResourceType::PartitionKeyRange => "partition_key_range",
            ResourceType::Offer => "offer",
            #[cfg(feature = "unstable_dtx")]
            ResourceType::DistributedTransactionBatch => "distributed_transaction_batch",
        }
    }

    /// Returns the URL path segment for this resource type.
    pub fn path_segment(self) -> &'static str {
        match self {
            ResourceType::DatabaseAccount => "",
            ResourceType::Database => "dbs",
            ResourceType::DocumentCollection => "colls",
            ResourceType::Document => "docs",
            ResourceType::StoredProcedure => "sprocs",
            ResourceType::Trigger => "triggers",
            ResourceType::UserDefinedFunction => "udfs",
            ResourceType::PartitionKeyRange => "pkranges",
            ResourceType::Offer => "offers",
            #[cfg(feature = "unstable_dtx")]
            ResourceType::DistributedTransactionBatch => "distributedtransactionbatch",
        }
    }

    /// Returns true if this resource type is metadata (not data plane items).
    pub fn is_metadata(self) -> bool {
        matches!(
            self,
            ResourceType::DatabaseAccount
                | ResourceType::Database
                | ResourceType::DocumentCollection
                | ResourceType::PartitionKeyRange
                | ResourceType::Offer
        )
    }

    /// Returns true if this resource type requires a container reference.
    pub fn requires_container(self) -> bool {
        matches!(
            self,
            ResourceType::Document
                | ResourceType::DocumentCollection
                | ResourceType::StoredProcedure
                | ResourceType::Trigger
                | ResourceType::UserDefinedFunction
                | ResourceType::PartitionKeyRange
        )
    }

    /// Returns true if this resource type supports partition-level failover.
    ///
    /// Documents are partitioned for all operations except [`OperationType::QueryPlan`],
    /// which is a gateway-only metadata operation that is not scoped to a specific
    /// physical partition. Stored procedures are only partitioned when the operation
    /// is [`OperationType::Execute`] (i.e. executing the sproc against a specific
    /// partition). CRUD operations on stored procedure metadata are not partition-scoped.
    pub fn is_partitioned(self, operation_type: OperationType) -> bool {
        match self {
            ResourceType::Document => operation_type != OperationType::QueryPlan,
            ResourceType::DocumentCollection => {
                operation_type == OperationType::DeleteByPartitionKey
            }
            ResourceType::StoredProcedure => operation_type == OperationType::Execute,
            _ => false,
        }
    }

    /// Returns true if this resource type requires a database reference.
    pub fn requires_database(self) -> bool {
        matches!(
            self,
            ResourceType::Database
                | ResourceType::DocumentCollection
                | ResourceType::Document
                | ResourceType::StoredProcedure
                | ResourceType::Trigger
                | ResourceType::UserDefinedFunction
                | ResourceType::PartitionKeyRange
        )
    }
}

impl std::fmt::Display for ResourceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl AsRef<str> for ResourceType {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::str::FromStr for ResourceType {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().replace(' ', "_").as_str() {
            "database_account" | "account" => Ok(ResourceType::DatabaseAccount),
            "database" | "db" => Ok(ResourceType::Database),
            "document_collection" | "collection" | "container" => {
                Ok(ResourceType::DocumentCollection)
            }
            "document" | "item" => Ok(ResourceType::Document),
            "stored_procedure" | "sproc" => Ok(ResourceType::StoredProcedure),
            "trigger" => Ok(ResourceType::Trigger),
            "user_defined_function" | "udf" => Ok(ResourceType::UserDefinedFunction),
            "partition_key_range" | "pkrange" => Ok(ResourceType::PartitionKeyRange),
            "offer" => Ok(ResourceType::Offer),
            #[cfg(feature = "unstable_dtx")]
            "distributed_transaction_batch" | "distributedtransactionbatch" => {
                Ok(ResourceType::DistributedTransactionBatch)
            }
            _ => Err(format!(
                "Unknown resource type: '{}'. Expected one of: database_account, database, \
                 document_collection, document, stored_procedure, trigger, \
                 user_defined_function, partition_key_range, offer",
                s
            )),
        }
    }
}

/// The type of operation being performed.
///
/// Used to determine HTTP method, retry behavior, and authorization requirements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum OperationType {
    /// Create a new resource.
    Create,
    /// Read an existing resource.
    Read,
    /// Read a feed (list) of resources.
    ReadFeed,
    /// Replace an existing resource.
    Replace,
    /// Delete a resource.
    Delete,
    /// Create or replace a resource.
    Upsert,
    /// Execute a query.
    Query,
    /// Execute a SQL query.
    SqlQuery,
    /// Get a query plan.
    ///
    /// The only constructor for an operation of this kind is the private
    /// `CosmosOperation::query_plan`
    /// (test-only, gated on the `__internal_testing` cargo feature). It pre-populates the four mandatory headers the Gateway
    /// requires (`x-ms-cosmos-is-query-plan-request`,
    /// `x-ms-cosmos-supported-query-features`, `x-ms-documentdb-isquery`,
    /// `Content-Type: application/query+json`); other code paths cannot
    /// produce this variant.
    QueryPlan,
    /// Execute a batch operation.
    Batch,
    /// Check resource existence (HEAD).
    Head,
    /// Check feed existence (HEAD).
    HeadFeed,
    /// Execute a stored procedure.
    Execute,
    /// Patch an item using a server-style operation list.
    ///
    /// Depending on [`crate::options::PatchStrategy`], the driver sends PATCH
    /// to the service or decomposes it into a tracked [`OperationType::Read`]
    /// and ETag-guarded [`OperationType::Replace`].
    Patch,
    /// Commit a distributed write transaction.
    #[cfg(feature = "unstable_dtx")]
    CommitDistributedTransaction,
    /// Execute a distributed read transaction.
    #[cfg(feature = "unstable_dtx")]
    ReadDistributedTransaction,
    /// Start asynchronously deleting items with a complete logical partition key from a container.
    ///
    /// Successful execution confirms initiation, not completed deletion. Physical deletion
    /// may take several hours, and progress can't be monitored. The service attempts to
    /// hide affected items, but some aggregate queries may still include them.
    /// Deletion consumes the same request units as deleting the items individually.
    DeleteByPartitionKey,
}

impl OperationType {
    /// Returns true if this operation type is a feed operation that returns multiple results.
    pub fn is_feed(self) -> bool {
        matches!(
            self,
            OperationType::ReadFeed
                | OperationType::HeadFeed
                | OperationType::Query
                | OperationType::SqlQuery
        )
    }

    /// True for the point item ops (create/read/replace/upsert) whose **request
    /// body** is eligible for Cosmos binary encoding. Necessary but not
    /// sufficient: the full gate also requires [`ResourceType::Document`] (see
    /// `CosmosDriver::binary_encodes_request_body`).
    ///
    /// Query is intentionally excluded: a query request body is a
    /// `{"query":..., "parameters":[...]}` spec sent as `application/query+json`,
    /// not a document, so it must not be transcoded to binary. Query still
    /// negotiates a binary *response* — see [`supports_binary_response`].
    ///
    /// [`supports_binary_response`]: OperationType::supports_binary_response
    pub(crate) fn supports_binary_request_body(self) -> bool {
        matches!(
            self,
            OperationType::Create
                | OperationType::Read
                | OperationType::Replace
                | OperationType::Upsert
        )
    }

    /// True for the ops that may negotiate a binary **response** via the
    /// `x-ms-cosmos-supported-serialization-formats` header. This is a superset
    /// of [`supports_binary_request_body`](OperationType::supports_binary_request_body):
    /// the point item ops plus `Query` / `SqlQuery`.
    ///
    /// `ReadFeed` / change feed is intentionally excluded: the backend only
    /// honors the negotiation header for `Query`, and returns a binary response
    /// for a `ReadFeed`-with-partition-key request as a known bug — so change
    /// feed must never advertise binary.
    pub(crate) fn supports_binary_response(self) -> bool {
        self.supports_binary_request_body()
            || matches!(self, OperationType::Query | OperationType::SqlQuery)
    }

    /// Returns the HTTP method for this operation type.
    pub fn http_method(self) -> azure_core::http::Method {
        use azure_core::http::Method;
        match self {
            OperationType::Create
            | OperationType::Upsert
            | OperationType::Query
            | OperationType::SqlQuery
            | OperationType::Batch
            | OperationType::QueryPlan
            | OperationType::DeleteByPartitionKey
            | OperationType::Execute => Method::Post,
            #[cfg(feature = "unstable_dtx")]
            OperationType::CommitDistributedTransaction
            | OperationType::ReadDistributedTransaction => Method::Post,
            OperationType::Delete => Method::Delete,
            OperationType::Read => Method::Get,
            OperationType::ReadFeed => Method::Get,
            OperationType::Replace => Method::Put,
            OperationType::Head | OperationType::HeadFeed => Method::Head,
            OperationType::Patch => Method::Patch,
        }
    }

    /// Returns true if the operation does not modify server state.
    pub fn is_read_only(self) -> bool {
        match self {
            OperationType::Read
            | OperationType::ReadFeed
            | OperationType::Query
            | OperationType::SqlQuery
            | OperationType::QueryPlan
            | OperationType::Head
            | OperationType::HeadFeed => true,
            #[cfg(feature = "unstable_dtx")]
            OperationType::ReadDistributedTransaction => true,
            _ => false,
        }
    }

    /// Returns true if this operation must be routed to write endpoints.
    pub fn routes_to_write_endpoints(self) -> bool {
        match self {
            #[cfg(feature = "unstable_dtx")]
            OperationType::CommitDistributedTransaction
            | OperationType::ReadDistributedTransaction => true,
            _ => !self.is_read_only(),
        }
    }

    /// Returns true if the operation is idempotent (safe to retry).
    pub fn is_idempotent(self) -> bool {
        match self {
            OperationType::Read
            | OperationType::ReadFeed
            | OperationType::Query
            | OperationType::SqlQuery
            | OperationType::QueryPlan
            | OperationType::Head
            | OperationType::HeadFeed
            | OperationType::Replace
            | OperationType::Delete => true,
            #[cfg(feature = "unstable_dtx")]
            OperationType::CommitDistributedTransaction
            | OperationType::ReadDistributedTransaction => true,
            _ => false,
        }
    }

    /// Returns the string representation of this operation type.
    pub fn as_str(self) -> &'static str {
        match self {
            OperationType::Create => "create",
            OperationType::Read => "read",
            OperationType::ReadFeed => "read_feed",
            OperationType::Replace => "replace",
            OperationType::Delete => "delete",
            OperationType::DeleteByPartitionKey => "delete_by_partition_key",
            OperationType::Upsert => "upsert",
            OperationType::Query => "query",
            OperationType::SqlQuery => "sql_query",
            OperationType::QueryPlan => "query_plan",
            OperationType::Batch => "batch",
            OperationType::Head => "head",
            OperationType::HeadFeed => "head_feed",
            OperationType::Execute => "execute",
            OperationType::Patch => "patch",
            #[cfg(feature = "unstable_dtx")]
            OperationType::CommitDistributedTransaction => "commit_distributed_transaction",
            #[cfg(feature = "unstable_dtx")]
            OperationType::ReadDistributedTransaction => "read_distributed_transaction",
        }
    }
}

impl std::fmt::Display for OperationType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl AsRef<str> for OperationType {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

/// Tracks partition progress to support read-your-writes consistency within a session.
///
/// A token supplied by the caller takes precedence over cached progress. If a
/// request omits the token, it cannot guarantee read-your-writes for that request.
///
/// Tokens require effective Session consistency and a read, batch, or multi-write request.
/// Otherwise, they are stripped without session-related metadata loading.
/// Caller-supplied single tokens, bare or range-prefixed, pass through unchanged on both gateways
/// without parsing, validation, range matching, session-only topology loading, or fallback.
/// Both gateways scope compound (comma-separated) tokens to the target
/// partition and its known parents. Invalid unrelated segments do not suppress valid target progress.
/// Whitespace around range IDs and values is ignored.
/// Duplicate selected ranges of the same kind are merged. If a selected value is
/// malformed or the selection mixes simple and vector values, the driver omits
/// the entire token without substituting cached progress.
///
/// If the driver can't load the initial partition map for a caller-supplied compound
/// token, it returns an error without sending the data request. If a later refresh
/// fails, the driver uses the last map to select valid target or parent progress.
/// Retries and hedges share one request-side lookup or refresh per page and fan-out partition request.
/// Automatic cached progress is always scoped, even when it contains only one range.
/// If the driver can't safely select progress, it omits the token and records a
/// diagnostic without changing the configured consistency or read strategy.
///
/// If a captured response token names an unknown range in an initialized partition map,
/// the driver waits for a refresh before returning. Refresh failure preserves the response.
///
/// If a replay-safe read with a scoped caller token reports a different serving range, the
/// driver checks the refreshed map. When the map confirms the new target and
/// the original compound token can be scoped to it, the driver retries once
/// unless the response token already proves the required progress for that range.
/// A retry can incur an additional request charge even with capture disabled.
/// A change feed starting from `Now` keeps its first checkpoint instead of retrying.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionToken(Cow<'static, str>);

impl SessionToken {
    /// Creates a new session token with the given value.
    pub fn new(value: impl Into<Cow<'static, str>>) -> Self {
        Self(value.into())
    }

    /// Returns the session token value as a string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Merges this session token with another, returning the combined result.
    ///
    /// Both tokens may be compound (comma-separated segments). Segments with
    /// the same partition key range ID are merged using version-aware logic
    /// (higher version wins, then per-region LSN max). Segments with distinct
    /// IDs are kept as separate entries in the resulting compound token.
    ///
    /// This is the primary API for combining session tokens without exposing
    /// internal token format details.
    pub fn merge(&self, other: &Self) -> crate::error::Result<Self> {
        use std::collections::HashMap;

        let mut pk_order: Vec<String> = Vec::new();
        let mut pk_map: HashMap<String, SessionTokenSegment> = HashMap::new();

        for raw in self.as_str().split(',').chain(other.as_str().split(',')) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let seg: SessionTokenSegment = trimmed.parse()?;
            let pk_id = seg.pk_range_id().to_owned();
            match pk_map.get_mut(&pk_id) {
                Some(existing) => {
                    existing.merge_value(&seg);
                }
                None => {
                    pk_order.push(pk_id.clone());
                    pk_map.insert(pk_id, seg);
                }
            }
        }

        let merged: Vec<String> = pk_order
            .iter()
            .filter_map(|id| pk_map.get(id).map(|seg| seg.to_string()))
            .collect();

        Ok(Self::new(merged.join(",")))
    }
}

impl<T: Into<Cow<'static, str>>> From<T> for SessionToken {
    fn from(value: T) -> Self {
        Self::new(value)
    }
}

impl AsRef<str> for SessionToken {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for SessionToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};

    #[test]
    fn supports_binary_request_body_covers_only_bodied_point_ops() {
        // Matches the binary-encoding spec §2 scope table: create/read/replace/
        // upsert. `delete` is excluded (no request or response body); query,
        // feed, batch, and stored-procedure paths are deferred.
        for op in [
            OperationType::Create,
            OperationType::Read,
            OperationType::Replace,
            OperationType::Upsert,
        ] {
            assert!(
                op.supports_binary_request_body(),
                "{op:?} should be supported"
            );
        }
        for op in [
            OperationType::Delete,
            OperationType::Query,
            OperationType::SqlQuery,
            OperationType::ReadFeed,
            OperationType::Batch,
            OperationType::Execute,
            OperationType::Patch,
        ] {
            assert!(
                !op.supports_binary_request_body(),
                "{op:?} should not be supported"
            );
        }
    }

    #[test]
    fn partition_key_version_numeric_mapping() {
        assert_eq!(
            PartitionKeyVersion::try_from(1),
            Ok(PartitionKeyVersion::V1)
        );
        assert_eq!(
            PartitionKeyVersion::try_from(2),
            Ok(PartitionKeyVersion::V2)
        );
        assert!(PartitionKeyVersion::try_from(3).is_err());
        assert_eq!(u32::from(PartitionKeyVersion::V1), 1);
        assert_eq!(u32::from(PartitionKeyVersion::V2), 2);
    }

    #[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
    struct VersionEnvelope {
        version: PartitionKeyVersion,
    }

    #[test]
    fn partition_key_version_serde_uses_wire_values() {
        let parsed_v1: VersionEnvelope = serde_json::from_str(r#"{"version":1}"#).unwrap();
        let parsed_v2: VersionEnvelope = serde_json::from_str(r#"{"version":2}"#).unwrap();

        assert_eq!(parsed_v1.version, PartitionKeyVersion::V1);
        assert_eq!(parsed_v2.version, PartitionKeyVersion::V2);

        let serialized = serde_json::to_string(&VersionEnvelope {
            version: PartitionKeyVersion::V2,
        })
        .unwrap();
        assert_eq!(serialized, r#"{"version":2}"#);
    }

    #[test]
    fn partition_key_definition_defaults_and_getters() {
        let parsed: PartitionKeyDefinition = serde_json::from_str(r#"{"paths":["/pk"]}"#).unwrap();

        assert_eq!(parsed.paths().len(), 1);
        assert_eq!(parsed.paths()[0].as_ref(), "/pk");
        // An absent `version` on the wire means a legacy V1 (Hash) container:
        // the service only omits `version` for V1; V2/MultiHash always send an
        // explicit `version: 2`. See `default_pk_version`.
        assert_eq!(parsed.version(), PartitionKeyVersion::V1);
        assert_eq!(parsed.kind(), PartitionKeyKind::Hash);
    }

    #[test]
    fn partition_key_definition_explicit_versions_honored() {
        // An explicit `version` on the wire is always honored as-is; only an
        // absent version defaults (to V1).
        let v1: PartitionKeyDefinition =
            serde_json::from_str(r#"{"paths":["/pk"],"version":1}"#).unwrap();
        let v2: PartitionKeyDefinition =
            serde_json::from_str(r#"{"paths":["/pk"],"version":2}"#).unwrap();

        assert_eq!(v1.version(), PartitionKeyVersion::V1);
        assert_eq!(v2.version(), PartitionKeyVersion::V2);
    }

    #[test]
    fn partition_key_definition_version_less_multihash_normalizes_to_v1_hash() {
        let parsed: PartitionKeyDefinition =
            serde_json::from_str(r#"{"paths":["/a","/b"],"kind":"MultiHash"}"#).unwrap();

        assert_eq!(parsed.kind(), PartitionKeyKind::Hash);
        assert_eq!(parsed.version(), PartitionKeyVersion::V1);
    }

    #[test]
    fn partition_key_definition_explicit_null_version_is_rejected() {
        let result =
            serde_json::from_str::<PartitionKeyDefinition>(r#"{"paths":["/pk"],"version":null}"#);

        assert!(result.is_err());
    }

    #[test]
    fn partition_key_definition_explicit_v1_multihash_is_rejected() {
        let result = serde_json::from_str::<PartitionKeyDefinition>(
            r#"{"paths":["/a","/b"],"kind":"MultiHash","version":1}"#,
        );

        assert!(result.is_err());
    }

    #[test]
    fn partition_key_definition_new_single_path() {
        let pk_def = PartitionKeyDefinition::new(vec![Cow::from("/tenantId")]);
        assert_eq!(pk_def.paths().len(), 1);
        assert_eq!(pk_def.paths()[0].as_ref(), "/tenantId");
        assert_eq!(pk_def.kind(), PartitionKeyKind::Hash);
        assert_eq!(pk_def.version(), PartitionKeyVersion::V2);
    }

    #[test]
    fn partition_key_definition_new_multi_path() {
        let pk_def =
            PartitionKeyDefinition::new(vec![Cow::from("/tenantId"), Cow::from("/userId")]);
        assert_eq!(pk_def.paths().len(), 2);
        assert_eq!(pk_def.kind(), PartitionKeyKind::MultiHash);
    }

    #[test]
    fn partition_key_definition_from_str() {
        let pk_def: PartitionKeyDefinition = "/pk".into();
        assert_eq!(pk_def.paths().len(), 1);
        assert_eq!(pk_def.paths()[0].as_ref(), "/pk");
        assert_eq!(pk_def.kind(), PartitionKeyKind::Hash);
    }

    #[test]
    fn partition_key_definition_from_string() {
        let pk_def: PartitionKeyDefinition = String::from("/pk").into();
        assert_eq!(pk_def.paths().len(), 1);
        assert_eq!(pk_def.kind(), PartitionKeyKind::Hash);
    }

    #[test]
    fn partition_key_definition_from_pair() {
        let pk_def: PartitionKeyDefinition = ("/a", "/b").into();
        assert_eq!(pk_def.paths().len(), 2);
        assert_eq!(pk_def.kind(), PartitionKeyKind::MultiHash);
    }

    #[test]
    fn partition_key_definition_from_triple() {
        let pk_def: PartitionKeyDefinition = ("/a", "/b", "/c").into();
        assert_eq!(pk_def.paths().len(), 3);
        assert_eq!(pk_def.kind(), PartitionKeyKind::MultiHash);
    }

    #[test]
    fn partition_key_kind_multihash_serde() {
        let json = r#"{"paths":["/a","/b"],"kind":"MultiHash","version":2}"#;
        let parsed: PartitionKeyDefinition = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.kind(), PartitionKeyKind::MultiHash);
        assert_eq!(parsed.paths().len(), 2);

        let serialized = serde_json::to_string(&parsed).unwrap();
        assert_eq!(serialized, json);
    }

    #[test]
    fn partition_key_definition_round_trip_serde() {
        let pk_def: PartitionKeyDefinition = "/partitionKey".into();
        let json = serde_json::to_string(&pk_def).unwrap();
        assert_eq!(
            json,
            r#"{"paths":["/partitionKey"],"kind":"Hash","version":2}"#
        );
        let parsed: PartitionKeyDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, pk_def);
    }

    #[test]
    fn session_token_merge_same_pk_range() {
        let a = SessionToken::new("0:1#100#3=50");
        let b = SessionToken::new("0:1#200#3=60");
        let merged = a.merge(&b).unwrap();
        assert_eq!(merged.as_str(), "0:1#200#3=60");
    }

    #[test]
    fn session_token_merge_different_pk_ranges() {
        let a = SessionToken::new("0:1#100#3=50");
        let b = SessionToken::new("1:1#200#3=60");
        let merged = a.merge(&b).unwrap();
        assert_eq!(merged.as_str(), "0:1#100#3=50,1:1#200#3=60");
    }

    #[test]
    fn session_token_merge_compound() {
        let a = SessionToken::new("0:1#100#3=50,1:1#200#3=60");
        let b = SessionToken::new("0:1#150#3=55,2:1#300#3=70");
        let merged = a.merge(&b).unwrap();
        // pk 0: merged (max), pk 1: kept, pk 2: kept
        assert_eq!(merged.as_str(), "0:1#150#3=55,1:1#200#3=60,2:1#300#3=70");
    }

    #[test]
    fn session_token_merge_cross_version() {
        let a = SessionToken::new("0:1#500#1=100");
        let b = SessionToken::new("0:2#200#1=50");
        let merged = a.merge(&b).unwrap();
        // Higher version (2) wins for globalLSN; region 1: max(100, 50) = 100
        assert_eq!(merged.as_str(), "0:2#200#1=100");
    }
}

/// Size budgets for the hot-path model types.
///
/// `CosmosOperation` and `CosmosResponse` are moved and cloned throughout the
/// driver pipeline (planner, dataflow, retry). Keeping them small keeps those
/// moves cheap and keeps futures that hold them small.
///
/// Budgets are set above the current actual sizes, so adding a field is not an
/// automatic failure — but growing past the budget is, which forces a conscious
/// decision: does the new state belong inline, or behind a `Box` / `Arc` / rare
/// storage? When a change legitimately needs more room, raise the budget
/// deliberately rather than silently.
///
/// The four concrete handles (`AccountReference`, `DatabaseReference`,
/// `ContainerReference`, `ItemReference`) are newtypes over an `Arc<…Inner>`, so
/// they are pointer-sized and their budgets are tight on purpose: a regression
/// there means someone re-inlined state that should be shared.
/// `CosmosResourceReference` stays inline — it holds a resource type, an account
/// handle, a scope, and an optional identifier — so its budget is correspondingly
/// larger.
#[cfg(test)]
mod size_budgets {
    use super::*;
    use std::mem::size_of;

    /// Asserts `size_of::<T>() <= budget`, reporting the actual size.
    macro_rules! assert_size {
        ($t:ty, $budget:expr) => {{
            let actual = size_of::<$t>();
            assert!(
                actual <= $budget,
                concat!(
                    "size_of::<",
                    stringify!($t),
                    ">() = {} exceeds budget of {} bytes. \
                     Consider boxing/sharing the new state instead of inlining it, \
                     or raise the budget deliberately if the growth is warranted."
                ),
                actual,
                $budget
            );
        }};
    }

    #[test]
    fn model_sizes_within_budget() {
        assert_size!(CosmosOperation, 448);

        // TODO: Separate investigations into reducing response header size
        assert_size!(CosmosResponse, 900);
        assert_size!(CosmosRequestHeaders, 300);
        assert_size!(CosmosResponseHeaders, 800);

        // Pointer-sized (or near it) by construction — see the module docs.
        assert_size!(CosmosResourceReference, 72);
        assert_size!(AccountReference, 8);
        assert_size!(DatabaseReference, 8);
        assert_size!(ContainerReference, 8);
        assert_size!(ItemReference, 8);

        assert_size!(FeedRange, 80);
    }
}
