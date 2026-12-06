// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01-public-api-and-configuration.md

//! Change feed processor and estimator SDK facades.

mod estimator;
mod processor;

pub use estimator::ChangeFeedEstimator;
pub use processor::{ChangeFeedProcessor, ChangeFeedProcessorBuilder, ChangeFeedProcessorContext};
