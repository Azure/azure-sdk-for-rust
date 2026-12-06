// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01-public-api-and-configuration.md

//! Change feed processor and estimator SDK facades.

mod processor;

pub use processor::{
    ChangeFeedEstimator, ChangeFeedProcessor, ChangeFeedProcessorBuilder,
    ChangeFeedProcessorContext,
};
