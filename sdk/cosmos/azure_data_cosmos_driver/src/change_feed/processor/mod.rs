// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/03-single-lease-ownership.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Single-worker change feed processor engine, estimator, bootstrap, and lease storage.

pub mod bootstrap;
pub mod cancellation;
pub(crate) mod checkpoint;
mod cosmos_lease_store;
pub mod diagnostics;
pub(crate) mod errors;
mod estimator;
mod lease_store;
pub mod ownership;
mod processing;
pub(crate) mod processor_topology;

pub use cosmos_lease_store::CosmosLeaseStore;
pub use estimator::{ChangeFeedEstimator, ChangeFeedProcessorState};
pub use lease_store::{
    ChangeFeedLeaseStore, ChangeFeedLeaseStoreTarget, LeaseStoreEntry,
    LeaseStoreErrorClassification, LeaseStoreMutation, LeaseStorePage, LeaseStoreRetryDisposition,
    LeaseStoreWriteOutcome,
};
pub(crate) use lease_store::{ConfiguredLeaseStore, LEASE_OPERATION_TIMEOUT};
pub use processing::{
    ChangeFeedBatch, ChangeFeedProcessingOptions, ChangeFeedProcessor, ChangeFeedStartOptions,
};

#[cfg(test)]
mod tests;
