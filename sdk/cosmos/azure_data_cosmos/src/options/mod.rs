// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Per-request options types for Cosmos DB SDK operations.

// =========================================================================
// Public API
// =========================================================================

#[doc(inline)]
pub use azure_data_cosmos_driver::models::{MaxItemCountHint, Precondition, SessionToken};
#[cfg(feature = "unstable_patch")]
#[doc(inline)]
pub use azure_data_cosmos_driver::options::PatchStrategy;
#[doc(inline)]
pub use azure_data_cosmos_driver::options::{
    AvailabilityStrategy, BinaryEncodingOptions, ConnectionPoolOptions,
    ConnectionPoolOptionsBuilder, ContentResponseOnWrite, DiagnosticsOptions,
    DiagnosticsOptionsBuilder, DiagnosticsVerbosity, EndToEndOperationLatencyPolicy,
    ExcludedRegions, FullTextScoreScope, HedgeThreshold, HedgingStrategy, OperationOptions,
    OperationOptionsBuilder, PartitionFailoverOptions, PartitionFailoverOptionsBuilder,
    PartitionTopologyCacheMode, PriorityLevel, QueryPlanMode, ReadConsistencyStrategy, Region,
    ServerCertificateValidation, ThrottlingRetryOptions, ThrottlingRetryOptionsBuilder,
    ThroughputControlOptions, ThroughputControlOptionsBuilder, TlsBackend, UserAgentSuffix,
    Utf8DecodingMode,
};
pub use batch::{
    BatchDeleteOptions, BatchOptions, BatchReadOptions, BatchReplaceOptions, BatchUpsertOptions,
};
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01-public-api-and-configuration.md
#[cfg(feature = "unstable_change_feed_processor")]
pub use change_feed::{ChangeFeedCheckpointPolicy, LeaseStoreOptions};
pub use change_feed::{ChangeFeedMode, ChangeFeedOptions, ChangeFeedStartFrom};
pub(crate) use client::CosmosClientOptions;
#[cfg(feature = "unstable_delete_by_partition_key")]
pub use container::DeleteByPartitionKeyOptions;
pub use container::{ContainerClientOptions, ReadContainerOptions};
#[cfg(feature = "control_plane")]
pub use container::{
    CreateContainerOptions, DeleteContainerOptions, QueryContainersOptions, ReplaceContainerOptions,
};
#[cfg(feature = "control_plane")]
pub use database::{
    CreateDatabaseOptions, DeleteDatabaseOptions, QueryDatabasesOptions, ReadDatabaseOptions,
};
pub use feed::{FeedOptions, QueryOptions};
pub use feed_ranges::ReadFeedRangesOptions;
#[cfg(feature = "unstable_patch")]
pub use item::PatchItemOptions;
pub use item::{ItemReadOptions, ItemWriteOptions};
pub use read_many::ReadManyOptions;
pub use routing_strategy::RoutingStrategy;
#[cfg(feature = "control_plane")]
pub use throughput::ThroughputOptions;

// =========================================================================
// Internal modules
// =========================================================================

mod batch;
mod change_feed;
mod client;
mod container;
#[cfg(feature = "control_plane")]
mod database;
mod feed;
mod feed_ranges;
mod item;
mod read_many;
mod routing_strategy;
#[cfg(feature = "control_plane")]
mod throughput;
