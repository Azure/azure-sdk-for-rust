// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/03-single-lease-ownership.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/04-single-batch-eager-processing.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/05-shutdown-and-restart.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Single-worker change feed processor engine.
//!
//! Coordinates lease ownership, eager/deferred checkpointing, run-scoped
//! cancellation, one-page source polling, and failure diagnostics.

pub mod cancellation;
pub(crate) mod checkpoint;
pub mod diagnostics;
pub mod ownership;
mod processing;

pub use processing::{
    ChangeFeedBatch, ChangeFeedProcessingOptions, ChangeFeedProcessor, ChangeFeedStartOptions,
};
