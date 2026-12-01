// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Live-account tests for azure_data_cosmos_driver.
//!
//! These tests are ignored unless `test_category = "live"` is set. They cover
//! service behavior that emulators do not reproduce.

// The framework module is shared across test binaries; not all exports are used
// by every binary.
#![allow(dead_code, unused_imports)]

mod framework;
mod live_tests;
