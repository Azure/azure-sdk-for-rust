// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

#include "test_common.h"

extern cosmos_status_code_t cosmos_test_cursor_fixture(
    uint32_t scripted, cosmos_runtime_t **runtime, cosmos_driver_t **driver);

static int text_equals(cosmos_string_view_t text, const char *expected) {
    return text.len == strlen(expected) && !memcmp(text.data, expected, text.len);
}

static int test_partition_key_bounds_storage(void) {
    int result = TEST_PASS;
    cosmos_runtime_t *runtime = NULL;
    cosmos_driver_t *driver = NULL;
    cosmos_container_ref_t *container = NULL;
    cosmos_partition_key_t *key = NULL;
    cosmos_completion_queue_t *queue = NULL, *cursor_queue = NULL;
    cosmos_feed_range_owned_t owned = {0};
    char *min = NULL, *max = NULL;
    cosmos_partition_key_component_t components[3] = {0};
    components[0].kind = components[1].kind = components[2].kind =
        COSMOS_PARTITION_KEY_COMPONENT_KIND_STRING;
    components[0].value.string_value = SV("tenant");
    components[1].value.string_value = SV("user");
    components[2].value.string_value = SV("device");
    REQUIRE(!cosmos_test_cursor_fixture(2, &runtime, &driver), "create hierarchical fixture");
    REQUIRE(!cosmos_driver_resolve_container_blocking(runtime, driver, SV("testdb"),
        SV("testcoll"), &container, NULL), "resolve container");
    queue = cosmos_completion_queue_create(runtime, NULL);
    cursor_queue = cosmos_cursor_queue_create(runtime, 2);
    REQUIRE(queue && cursor_queue, "create queues for scope validation");
    for (size_t levels = 1; levels <= 3; ++levels) {
        REQUIRE(!cosmos_partition_key_create(components, levels, &key), "partition key");
        REQUIRE(!cosmos_feed_range_for_partition_key(container, key, &owned), "compute bounds");
        const cosmos_feed_range_t range = owned.range;
        ASSERT(range.min_inclusive.data == owned.storage.ptr &&
            range.max_exclusive.data == owned.storage.ptr + range.min_inclusive.len + 1 &&
            owned.storage.len == range.min_inclusive.len + range.max_exclusive.len + 2,
            "views address min and max in one owned buffer");
        ASSERT(range.min_inclusive.data[range.min_inclusive.len] == 0 &&
            range.max_exclusive.data[range.max_exclusive.len] == 0, "terminators excluded from view lengths");
        ASSERT((range.min_inclusive.len == range.max_exclusive.len &&
            !memcmp(range.min_inclusive.data, range.max_exclusive.data, range.min_inclusive.len)) == (levels == 3),
            "full key is a point; shorter keys are intervals");
        for (uint32_t mode = 0; mode <= 2; ++mode) {
            cosmos_cursor_request_t request;
            cosmos_cursor_request_init(&request);
            request.operation.container = container;
            request.operation.kind = mode == 0 ? 17 : 0;
            request.operation.partition_key = key;
            request.operation.feed_range = &range;
            request.change_feed_mode = mode;
            request.start_from = mode == 0 ? 0 : 1;
            cosmos_status_code_t status = 0;
            ASSERT(!cosmos_cursor_open_submit(driver, &request, NULL, cursor_queue, 0, &status) &&
                COSMOS_STATUS_SUB(status) == COSMOS_SUB_STATUS_CLIENT_FFI_INVALID_OPTION_VALUE,
                "equal key and bounds reject before cursor submit");
            if (mode == 0) {
                ASSERT(!cosmos_submit_operation(driver, &request.operation, queue, 0, &status) &&
                    COSMOS_STATUS_SUB(status) == COSMOS_SUB_STATUS_CLIENT_FFI_INVALID_OPTION_VALUE,
                    "equal key and bounds reject before ordinary query submit");
            }
        }
        min = malloc(range.min_inclusive.len + 1);
        max = malloc(range.max_exclusive.len + 1);
        REQUIRE(min && max, "allocate host copies");
        memcpy(min, range.min_inclusive.data, range.min_inclusive.len + 1);
        memcpy(max, range.max_exclusive.data, range.max_exclusive.len + 1);
        size_t min_len = range.min_inclusive.len, max_len = range.max_exclusive.len;
        cosmos_bytes_free(owned.storage); owned = (cosmos_feed_range_owned_t){0};
        ASSERT(strlen(min) == min_len && strlen(max) == max_len, "host copies outlive native storage");
        free(min); min = NULL;
        free(max); max = NULL;
        cosmos_partition_key_free(key); key = NULL;
    }
    ASSERT(cosmos_feed_range_for_partition_key(NULL, NULL, &owned) != 0 &&
        !owned.storage.ptr && !owned.range.min_inclusive.data, "failure clears output");
cleanup:
    free(min);
    free(max);
    cosmos_bytes_free(owned.storage);
    cosmos_partition_key_free(key);
    cosmos_completion_queue_free(cursor_queue);
    cosmos_completion_queue_free(queue);
    cosmos_container_ref_free(container);
    cosmos_driver_free(driver);
    cosmos_runtime_free(runtime);
    return result;
}

static int test_discovery_and_scoped_cursor(void) {
    int result = TEST_PASS;
    cosmos_runtime_t *runtime = NULL;
    cosmos_driver_t *driver = NULL;
    cosmos_container_ref_t *container = NULL;
    cosmos_completion_queue_t *queue = NULL, *cursor_queue = NULL;
    char *min = NULL, *max = NULL;
    cosmos_operation_handle_t *op = NULL;
    cosmos_completion_t completion = {0};
    int has_completion = 0;
    cosmos_cursor_completion_t *opened = NULL;
    cosmos_cursor_t *cursor = NULL;
    cosmos_status_code_t status = 0;
    REQUIRE(!cosmos_test_cursor_fixture(1, &runtime, &driver), "create native fixture");
    REQUIRE(!cosmos_driver_resolve_container_blocking(runtime, driver, SV("testdb"),
        SV("testcoll"), &container, NULL), "resolve container");
    queue = cosmos_completion_queue_create(runtime, NULL);
    REQUIRE(queue, "create discovery queue");
    op = cosmos_container_read_feed_ranges_submit(driver, container, 1, queue, 42, &status);
    REQUIRE(op && !status, "submit forced discovery");
    REQUIRE(cosmos_completion_queue_wait(queue, &completion, 1, 10000) == 1, "receive discovery");
    has_completion = 1;
    REQUIRE(!completion.status && completion.user_data == 42, "status and correlation preserved");
    const cosmos_feed_range_list_t *list = cosmos_completion_feed_ranges(&completion);
    REQUIRE(list && list->count == 2 && list->ranges, "completion owns contiguous range values");
    ASSERT(cosmos_completion_feed_ranges(&completion) == list, "accessor borrows without detaching");
    ASSERT(text_equals(list->ranges[0].min_inclusive, "") &&
        text_equals(list->ranges[0].max_exclusive, "80") &&
        text_equals(list->ranges[1].min_inclusive, "80") &&
        text_equals(list->ranges[1].max_exclusive, "FF"), "exact discovery bounds");
    min = malloc(list->ranges[0].min_inclusive.len + 1);
    max = malloc(list->ranges[0].max_exclusive.len + 1);
    REQUIRE(min && max, "allocate host copies");
    cosmos_feed_range_t range = {
        {(const uint8_t *)min, list->ranges[0].min_inclusive.len},
        {(const uint8_t *)max, list->ranges[0].max_exclusive.len}
    };
    memcpy(min, list->ranges[0].min_inclusive.data, range.min_inclusive.len);
    memcpy(max, list->ranges[0].max_exclusive.data, range.max_exclusive.len);
    cosmos_completion_queue_free_completions(&completion, 1);
    has_completion = 0;
    ASSERT(!cosmos_completion_feed_ranges(&completion), "free clears backing");
    ASSERT(text_equals(range.min_inclusive, "") && text_equals(range.max_exclusive, "80"),
        "caller value and copied bytes outlive completion");
    cosmos_operation_handle_free(op); op = NULL;
    cursor_queue = cosmos_cursor_queue_create(runtime, 2);
    REQUIRE(cursor_queue, "create cursor queue");
    for (uint32_t mode = 0; mode <= 2; ++mode) {
        cosmos_cursor_request_t request;
        cosmos_cursor_request_init(&request);
        ASSERT(request.abi_version == 2, "initializer selects value-based request version");
        request.operation.kind = mode == 0 ? 17 : 0;
        request.change_feed_mode = mode;
        request.start_from = mode == 2 ? 2 : (mode == 1 ? 1 : 0);
        request.operation.container = container;
        request.operation.feed_range = &range;
        const char *sql = "{\"query\":\"SELECT TOP 6 * FROM c ORDER BY c.rank\"}";
        if (mode == 0) {
            request.operation.body = (const uint8_t *)sql;
            request.operation.body_len = strlen(sql);
        }
        cosmos_operation_options_t options = cosmos_operation_options_default();
        options.query_plan_mode = 2;
        request.operation.options = &options;
        request.abi_version = 1;
        ASSERT(!cosmos_cursor_open_submit(driver, &request, NULL, cursor_queue, 43, &status) &&
            status != 0, "opaque-handle request version rejects before inspecting range");
        request.abi_version = 2;
        cosmos_feed_range_t invalid = {SV("80"), SV("10")};
        request.operation.feed_range = &invalid;
        ASSERT(!cosmos_cursor_open_submit(driver, &request, NULL, cursor_queue, 43, &status) &&
            status != 0, "malformed bounds reject synchronously");
        request.operation.feed_range = &range;
        op = cosmos_cursor_open_submit(driver, &request, NULL, cursor_queue, 43, &status);
        REQUIRE(op && !status, "submit scoped query or change feed");
        memset(max, 'X', range.max_exclusive.len);
        size_t count = 0;
        REQUIRE(!cosmos_cursor_queue_wait(cursor_queue, &opened, 1, 10000, &count) && count == 1,
            "receive after caller overwrites bounds");
        REQUIRE(!opened->common.status && opened->result_kind == 1, "scoped cursor opened");
        cursor = cosmos_cursor_completion_take_cursor(opened);
        cosmos_cursor_free(cursor); cursor = NULL;
        cosmos_cursor_completion_free(opened); opened = NULL;
        cosmos_operation_handle_free(op); op = NULL;
        memcpy(max, "80", 2);
    }
cleanup:
    cosmos_cursor_free(cursor);
    cosmos_cursor_completion_free(opened);
    if (has_completion) cosmos_completion_queue_free_completions(&completion, 1);
    cosmos_operation_handle_free(op);
    free(min);
    free(max);
    cosmos_completion_queue_free(cursor_queue);
    cosmos_completion_queue_free(queue);
    cosmos_container_ref_free(container);
    cosmos_driver_free(driver);
    cosmos_runtime_free(runtime);
    return result;
}

TEST_SUITE_BEGIN("feed_ranges")
    TEST_REGISTER(partition_key_bounds_storage)
    TEST_REGISTER(discovery_and_scoped_cursor)
TEST_SUITE_END("feed_ranges")
