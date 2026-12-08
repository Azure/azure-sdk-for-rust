// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md

//! Change feed processor, lag estimator, and lease-storage primitives.
//!
//! Providers can be supplied by Rust callers independently of any language SDK.
//! Trait objects must not cross a C ABI.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/03-single-lease-ownership.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md
pub mod processor;

pub use processor::{
    ChangeFeedLeaseStore, ChangeFeedLeaseStoreTarget, CosmosLeaseStore, LeaseStoreEntry,
    LeaseStoreErrorClassification, LeaseStoreMutation, LeaseStorePage, LeaseStoreRetryDisposition,
    LeaseStoreWriteOutcome,
};
pub(crate) use processor::{ConfiguredLeaseStore, LEASE_OPERATION_TIMEOUT};
