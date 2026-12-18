// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use azure_data_cosmos_driver::options::{
    OperationOptions, OperationOptionsBuilder, ThrottlingRetryOptionsBuilder,
};
use std::time::Duration;

// Shared live accounts can throttle fixture provisioning beyond the default 30s.
// Keep Retry-After handling in the transport, not a second retry loop around the test.
pub(super) fn options() -> OperationOptions {
    OperationOptionsBuilder::new()
        .with_throttling_retry_options(
            ThrottlingRetryOptionsBuilder::new()
                .with_max_retry_count(18)
                .with_max_retry_wait_time(Duration::from_secs(90))
                .build(),
        )
        .with_end_to_end_latency_policy(Duration::from_secs(120).into())
        .build()
}
