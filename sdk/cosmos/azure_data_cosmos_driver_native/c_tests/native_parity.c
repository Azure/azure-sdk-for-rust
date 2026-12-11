// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

#include "test_common.h"

static int test_runtime_configuration_validation(void) {
    int result = TEST_PASS;
    cosmos_runtime_t *runtime = NULL;
    cosmos_operation_options_t operation_options = cosmos_operation_options_default();
    operation_options.endpoint_unavailability_ttl =
        (cosmos_duration_t){.is_set = 1, .seconds = 0, .nanoseconds = 1};
    operation_options.max_throttle_retry_wait_time =
        (cosmos_duration_t){.is_set = 1, .seconds = 0, .nanoseconds = 1};
    operation_options.hedge_threshold =
        (cosmos_duration_t){.is_set = 1, .seconds = 0, .nanoseconds = 1};
    operation_options.hedging_enabled = 2;
    operation_options.availability_strategy = 2;
    cosmos_runtime_options_t options = {0};
    options.operation_options = &operation_options;
    REQUIRE(!cosmos_runtime_build(&options, &runtime, NULL),
            "runtime accepts exact sub-ms defaults through operation_options");
    cosmos_runtime_free(runtime);
    runtime = NULL;
    options = (cosmos_runtime_options_t){0};
    options.proxy_allowed = 9;
    ASSERT(cosmos_runtime_build(&options, &runtime, NULL) != 0 && !runtime,
        "malformed tri-state rejects without runtime");
    operation_options = cosmos_operation_options_default();
    operation_options.max_throttle_retry_wait_time =
        (cosmos_duration_t){.is_set = 1, .seconds = 0, .nanoseconds = 1000000000};
    options = (cosmos_runtime_options_t){0};
    options.operation_options = &operation_options;
    ASSERT(cosmos_runtime_build(&options, &runtime, NULL) != 0 && !runtime,
        "runtime rejects non-normalized duration through operation_options");
    operation_options = cosmos_operation_options_default();
    operation_options.hedge_threshold =
        (cosmos_duration_t){.is_set = 1, .seconds = 0, .nanoseconds = 0};
    options = (cosmos_runtime_options_t){0};
    options.operation_options = &operation_options;
    ASSERT(cosmos_runtime_build(&options, &runtime, NULL) != 0 && !runtime,
        "runtime rejects an explicit zero hedge threshold");
cleanup:
    cosmos_runtime_free(runtime);
    return result;
}

static int test_flat_client_validation(void) {
    int result = TEST_PASS;
    cosmos_account_ref_t *account = NULL;
    cosmos_driver_options_t *built = NULL;
    cosmos_error_t *error = NULL;
    REQUIRE(!cosmos_account_ref_with_master_key(SV("https://primary.invalid"),
        SV("ZW11bGF0b3Ita2V5"), &account, NULL), "create client account");
    cosmos_driver_options_config_t options = {0};
    cosmos_operation_options_t operation_options = cosmos_operation_options_default();
    operation_options.endpoint_unavailability_ttl =
        (cosmos_duration_t){.is_set = 1, .seconds = 0, .nanoseconds = 500000};
    operation_options.max_throttle_retry_wait_time =
        (cosmos_duration_t){.is_set = 1, .seconds = 0, .nanoseconds = 250000};
    operation_options.hedge_threshold =
        (cosmos_duration_t){.is_set = 1, .seconds = 0, .nanoseconds = 1};
    operation_options.hedging_enabled = 2;
    operation_options.availability_strategy = 2;
    options.operation_options = &operation_options;
    cosmos_string_view_t regions[] = {SV("East US")};
    options.preferred_regions = regions;
    options.preferred_regions_len = 1;
    options.resource_name_validation_enabled = 1;
    options.topology_cache_mode = 2;
    REQUIRE(!cosmos_driver_options_build(account, &options, &built, NULL),
        "zero-initialized client configures regions, topology, and exact defaults");
    cosmos_driver_options_free(built);
    built = NULL;
    options = (cosmos_driver_options_config_t){0};
    options.read_failure_threshold.value = 2;
    ASSERT(cosmos_driver_options_build(account, &options, &built, NULL) != 0 && !built,
        "unset inline field rejects nonzero payload");
    operation_options = cosmos_operation_options_default();
    operation_options.endpoint_unavailability_ttl =
        (cosmos_duration_t){.is_set = 1, .seconds = 0, .nanoseconds = 1000000000};
    options = (cosmos_driver_options_config_t){0};
    options.operation_options = &operation_options;
    ASSERT(cosmos_driver_options_build(account, &options, &built, NULL) != 0 && !built,
        "client rejects non-normalized duration through operation_options");
    operation_options = cosmos_operation_options_default();
    operation_options.hedge_threshold =
        (cosmos_duration_t){.is_set = 1, .seconds = 0, .nanoseconds = 0};
    options = (cosmos_driver_options_config_t){0};
    options.operation_options = &operation_options;
    ASSERT(cosmos_driver_options_build(account, &options, &built, NULL) != 0 && !built,
        "client rejects an explicit zero hedge threshold");
    options = (cosmos_driver_options_config_t){0};
    options.read_failure_threshold.is_set = 1;
    options.read_failure_threshold.value = 0;
    cosmos_status_code_t status = cosmos_driver_options_build(account, &options, &built, &error);
    ASSERT(status != 0 && !built && error && error->status == status,
        "driver build failure returns matching rich error");
cleanup:
    cosmos_error_free(error);
    cosmos_driver_options_free(built);
    cosmos_account_ref_free(account);
    return result;
}

TEST_SUITE_BEGIN("native_parity")
    TEST_REGISTER(runtime_configuration_validation)
    TEST_REGISTER(flat_client_validation)
TEST_SUITE_END("native_parity")
