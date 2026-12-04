// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::{
    cosmos_cursor_checkpoint_submit, cosmos_cursor_completion_free,
    cosmos_cursor_completion_take_cursor, cosmos_cursor_free, cosmos_cursor_next_submit,
    cosmos_cursor_open_submit, cosmos_cursor_queue_create, cosmos_cursor_queue_wait,
    cosmos_cursor_status, fixture, CosmosCursorCompletion, CursorHandle, ResultData,
};
use crate::{
    account_ref::{cosmos_account_ref_free, cosmos_account_ref_with_master_key},
    bytes::cosmos_bytes_free,
    completion::{
        cosmos_completion_queue_create, cosmos_completion_queue_free,
        cosmos_completion_queue_free_completions, cosmos_completion_queue_shutdown,
        cosmos_completion_queue_wait, cosmos_operation_handle_free, cosmos_operation_handle_state,
        cosmos_operation_handle_status, CompletionQueue, CosmosCompletion,
        CosmosOperationHandleState, OperationHandle,
    },
    container_ref::{cosmos_container_ref_free, ContainerRefHandle},
    cursor_request::{build_cursor_request, cosmos_cursor_request_init, CosmosCursorRequest},
    database_ref::{cosmos_database_ref_create, cosmos_database_ref_free},
    diagnostics::{
        cosmos_diagnostics_is_completed, cosmos_diagnostics_is_failure,
        cosmos_diagnostics_request_count, cosmos_diagnostics_to_json, CosmosDiagnosticsVerbosity,
    },
    driver::{cosmos_driver_free, DriverHandle},
    error::{CosmosErrorCode, COSMOS_STATUS_SUCCESS},
    feed_range::{cosmos_feed_range_for_partition_key, CosmosFeedRange, CosmosFeedRangeOwned},
    op_request::{cosmos_operation_options_default, CosmosHeaderKv, CosmosOperationRequest},
    options_snapshot::{
        cosmos_operation_options_snapshot_create, cosmos_operation_options_snapshot_free,
        cosmos_runtime_set_operation_options,
    },
    partition_key::{
        cosmos_partition_key_free, CosmosPartitionKeyComponent, CosmosPartitionKeyComponentValue,
        PartitionKeyHandle,
    },
    read_many::{
        cosmos_read_many_open_submit, cosmos_read_many_request_init, CosmosReadManyIdentity,
        CosmosReadManyParameter, CosmosReadManyRequest,
    },
    response_header::{CosmosHeaderId, CosmosValueKind},
    runtime::{cosmos_runtime_free, RuntimeContext},
    string::{copy_utf8, view},
    submit::{
        cosmos_submit_singleton_operation, cosmos_submit_singleton_operation_with_throughput_submit,
    },
    throughput::CosmosThroughputOptions,
};
use azure_data_cosmos_driver::options::OperationOptions;
use std::{
    mem::MaybeUninit,
    ops::Deref,
    ptr::{self, NonNull},
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

#[test]
fn additive_buffered_window_controls_actual_planning_and_checkpoint_independence() {
    use crate::cursor::cosmos_cursor_open_submit_v2;
    use crate::cursor_request::{cosmos_feed_options_init, CosmosFeedOptions};
    for (query, window, succeeds) in [
        ("SELECT TOP 6 * FROM c ORDER BY c.rank", None, true),
        ("SELECT TOP 6 * FROM c ORDER BY c.rank", Some(0), false),
        ("SELECT TOP 6 * FROM c ORDER BY c.rank", Some(5), false),
        ("SELECT TOP 6 * FROM c ORDER BY c.rank", Some(6), true),
        ("SELECT TOP 1001 * FROM c ORDER BY c.rank", None, false),
        ("SELECT TOP 1001 * FROM c ORDER BY c.rank", Some(1001), true),
        (
            "SELECT * FROM c ORDER BY c.rank OFFSET 1000 LIMIT 1",
            Some(1000),
            false,
        ),
        (
            "SELECT * FROM c ORDER BY c.rank OFFSET 1000 LIMIT 1",
            Some(1001),
            true,
        ),
        (
            "SELECT TOP 6 * FROM c ORDER BY c.rank",
            Some(u64::MAX),
            true,
        ),
    ] {
        let fixture = Fixture::scripted();
        let mut request = fixture.request();
        let mut legacy = cosmos_operation_options_default();
        legacy.query_plan_mode = 2;
        legacy.binary_encoding_enabled = 1;
        request.operation.options = &legacy;
        request.operation.max_item_count = -1;
        let body = serde_json::to_vec(&serde_json::json!({"query":query})).unwrap();
        request.operation.body = body.as_ptr();
        request.operation.body_len = body.len();
        let mut options = MaybeUninit::<CosmosFeedOptions>::uninit();
        cosmos_feed_options_init(options.as_mut_ptr());
        // SAFETY: initializer wrote every field.
        let mut options = unsafe { options.assume_init() };
        if let Some(window) = window {
            options.has_max_buffered_query_window = 1;
            options.max_buffered_query_window = window;
        }
        options.max_item_count_kind = 1;
        let op = cosmos_cursor_open_submit_v2(
            fixture.driver,
            &request,
            &options,
            fixture.queue,
            1,
            ptr::null_mut(),
        );
        drop(body);
        let opened = fixture.receive(op);
        // SAFETY: receive transfers ownership of a completion allocated by the queue.
        let status = unsafe { opened.as_ref() }
            .expect("cursor open returned a null completion")
            .common
            .status;
        assert_eq!(
            status == COSMOS_STATUS_SUCCESS,
            succeeds,
            "{query}, window={window:?}"
        );
        let cursor = cosmos_cursor_completion_take_cursor(opened);
        cosmos_cursor_completion_free(opened);
        if succeeds {
            let checkpoint =
                fixture.receive(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
            // SAFETY: receive transfers ownership of a completion allocated by the queue.
            let status = unsafe { checkpoint.as_ref() }
                .expect("checkpoint returned a null completion")
                .common
                .status;
            assert_eq!(status.0 & 0xffff, 20124);
            cosmos_cursor_completion_free(checkpoint);
            let mut rows = Vec::new();
            loop {
                let page = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
                let (status, end) = {
                    // SAFETY: receive transfers ownership of a completion allocated by the queue.
                    let completion =
                        unsafe { page.as_ref() }.expect("cursor next returned a null completion");
                    (completion.common.status, completion.result_kind == 4)
                };
                assert_eq!(status, COSMOS_STATUS_SUCCESS);
                if !end {
                    rows.extend(documents(page));
                }
                cosmos_cursor_completion_free(page);
                if end {
                    break;
                }
            }
            assert_eq!(rows.len(), if query.contains("OFFSET") { 0 } else { 6 });
        }
        cosmos_cursor_free(cursor);
    }
}

#[test]
fn additive_options_validate_discriminants_and_preserve_full_page_limit() {
    use crate::cursor_request::{
        build_cursor_request_v2, cosmos_feed_options_init, CosmosFeedOptions,
    };
    let fixture = Fixture::new(1);
    let mut request = fixture.request();
    let misaligned = [0_u64; 16];
    // SAFETY: deliberately invalid alignment is rejected before any record read.
    assert!(unsafe {
        build_cursor_request_v2(&request, misaligned.as_ptr().cast::<u8>().add(1).cast())
    }
    .is_err());
    request.operation.kind = 16;
    request.operation.max_item_count = -1;
    let mut options = MaybeUninit::<CosmosFeedOptions>::uninit();
    cosmos_feed_options_init(options.as_mut_ptr());
    // SAFETY: initializer wrote the complete record.
    let mut options = unsafe { options.assume_init() };
    for (kind, limit, valid) in [
        (0, 0, true),
        (0, 1, false),
        (1, 0, true),
        (1, 1, false),
        (2, 0, false),
        (2, u32::MAX, true),
        (3, 0, false),
    ] {
        options.max_item_count_kind = kind;
        options.max_item_count_limit = limit;
        // SAFETY: records remain live throughout conversion.
        let built = unsafe { build_cursor_request_v2(&request, &options) };
        assert_eq!(built.is_ok(), valid, "kind={kind}, limit={limit}");
        if kind == 2 && valid {
            assert_eq!(
                built.unwrap().operation.request_headers().max_item_count,
                Some(azure_data_cosmos_driver::models::MaxItemCountHint::Limit(
                    std::num::NonZeroU32::new(u32::MAX).unwrap()
                ))
            );
        }
    }
    options.max_item_count_kind = 0;
    options.max_item_count_limit = 0;
    options.has_max_buffered_query_window = 2;
    // SAFETY: records are readable; invalid fields must be rejected.
    assert!(unsafe { build_cursor_request_v2(&request, &options) }.is_err());
}

#[test]
fn additive_options_validate_record_and_legacy_hint_conflicts() {
    use crate::cursor_request::{
        build_cursor_request_v2, cosmos_feed_options_init, CosmosFeedOptions,
    };

    #[repr(C)]
    struct ExtendedOptions {
        options: CosmosFeedOptions,
        extension: [u8; 8],
    }

    let fixture = Fixture::new(1);
    let mut request = fixture.request();
    request.operation.kind = 16;
    request.operation.max_item_count = -1;
    let mut options = MaybeUninit::<ExtendedOptions>::zeroed();
    cosmos_feed_options_init(options.as_mut_ptr().cast());
    // SAFETY: the initializer and zeroed storage initialized the full record.
    let mut options = unsafe { options.assume_init() };
    options.options.struct_size_bytes = std::mem::size_of::<ExtendedOptions>() as u32;
    // SAFETY: the declared size matches the live extended record.
    assert!(unsafe { build_cursor_request_v2(&request, &options.options) }.is_ok());
    options.extension[0] = 1;
    // SAFETY: the declared size matches the live extended record.
    assert!(unsafe { build_cursor_request_v2(&request, &options.options) }.is_err());
    options.extension[0] = 0;
    options.options.abi_version = 2;
    // SAFETY: the declared size matches the live extended record.
    assert!(unsafe { build_cursor_request_v2(&request, &options.options) }.is_err());
    options.options.abi_version = 1;
    options.options.struct_size_bytes = (std::mem::size_of::<CosmosFeedOptions>() - 1) as u32;
    // SAFETY: the prefix is readable and the short size is rejected.
    assert!(unsafe { build_cursor_request_v2(&request, &options.options) }.is_err());
    options.options.struct_size_bytes = std::mem::size_of::<CosmosFeedOptions>() as u32;
    options.options.max_buffered_query_window = 1;
    // SAFETY: the complete record remains readable.
    assert!(unsafe { build_cursor_request_v2(&request, &options.options) }.is_err());
    options.options.max_buffered_query_window = 0;
    options.options.max_item_count_kind = 1;
    request.operation.max_item_count = 1;
    // SAFETY: both records remain readable.
    assert!(unsafe { build_cursor_request_v2(&request, &options.options) }.is_err());
    // SAFETY: null options preserve the legacy request.
    assert!(unsafe { build_cursor_request_v2(&request, ptr::null()) }.is_ok());
}

#[test]
fn additive_full_width_page_hint_executes_and_streaming_resume_keeps_options() {
    use crate::cursor::cosmos_cursor_open_submit_v2;
    use crate::cursor_request::{cosmos_feed_options_init, CosmosFeedOptions};
    for (scripted, limit) in [(true, u32::MAX), (false, 1)] {
        let fixture = if scripted {
            Fixture::scripted()
        } else {
            Fixture::new(2)
        };
        let mut request = fixture.request();
        request.operation.partition_key = ptr::null();
        request.operation.max_item_count = -1;
        let body = if scripted {
            br#"{"query":"SELECT TOP 6 * FROM c ORDER BY c.rank"}"#.as_slice()
        } else {
            br#"{"query":"SELECT * FROM c"}"#.as_slice()
        };
        request.operation.body = body.as_ptr();
        request.operation.body_len = body.len();
        let mut legacy = cosmos_operation_options_default();
        legacy.query_plan_mode = 2;
        legacy.binary_encoding_enabled = 1;
        request.operation.options = &legacy;
        let mut options = MaybeUninit::<CosmosFeedOptions>::uninit();
        cosmos_feed_options_init(options.as_mut_ptr());
        // SAFETY: initializer populated the complete record.
        let mut options = unsafe { options.assume_init() };
        options.has_max_buffered_query_window = 1;
        options.max_buffered_query_window = u64::MAX;
        options.max_item_count_kind = 2;
        options.max_item_count_limit = limit;
        let opened = fixture.receive(cosmos_cursor_open_submit_v2(
            fixture.driver,
            &request,
            &options,
            fixture.queue,
            0,
            ptr::null_mut(),
        ));
        // SAFETY: receive transfers ownership of a completion allocated by the queue.
        let status = unsafe { opened.as_ref() }
            .expect("cursor open returned a null completion")
            .common
            .status;
        assert_eq!(status, COSMOS_STATUS_SUCCESS);
        let mut cursor = cosmos_cursor_completion_take_cursor(opened);
        cosmos_cursor_completion_free(opened);
        let first = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
        let mut rows = documents(first);
        cosmos_cursor_completion_free(first);
        if !scripted {
            let checkpoint =
                fixture.receive(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
            {
                // SAFETY: token remains live through synchronous input copying.
                let completion =
                    unsafe { checkpoint.as_ref() }.expect("checkpoint returned a null completion");
                assert_eq!(completion.common.status, COSMOS_STATUS_SUCCESS);
                request.operation.continuation_token = completion.checkpoint;
            }
            options.max_buffered_query_window = 0;
            let op = cosmos_cursor_open_submit_v2(
                fixture.driver,
                &request,
                &options,
                fixture.queue,
                0,
                ptr::null_mut(),
            );
            options.max_item_count_kind = 99;
            cosmos_cursor_completion_free(checkpoint);
            cosmos_cursor_free(cursor);
            let opened = fixture.receive(op);
            // SAFETY: receive transfers ownership of a completion allocated by the queue.
            let status = unsafe { opened.as_ref() }
                .expect("resumed cursor open returned a null completion")
                .common
                .status;
            assert_eq!(status, COSMOS_STATUS_SUCCESS);
            cursor = cosmos_cursor_completion_take_cursor(opened);
            cosmos_cursor_completion_free(opened);
        }
        loop {
            let page = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
            let (status, end) = {
                // SAFETY: receive transfers ownership of a completion allocated by the queue.
                let completion =
                    unsafe { page.as_ref() }.expect("cursor next returned a null completion");
                (completion.common.status, completion.result_kind == 4)
            };
            assert_eq!(status, COSMOS_STATUS_SUCCESS);
            if !end {
                rows.extend(documents(page));
            }
            cosmos_cursor_completion_free(page);
            if end {
                break;
            }
        }
        assert_eq!(rows.len(), 6);
        cosmos_cursor_free(cursor);
    }
}

fn feed_options(
    kind: u32,
    limit: u32,
    window: Option<u64>,
) -> crate::cursor_request::CosmosFeedOptions {
    let mut options = MaybeUninit::uninit();
    crate::cursor_request::cosmos_feed_options_init(options.as_mut_ptr());
    // SAFETY: initializer wrote every field.
    let mut options = unsafe { options.assume_init() };
    options.max_item_count_kind = kind;
    options.max_item_count_limit = limit;
    if let Some(window) = window {
        options.has_max_buffered_query_window = 1;
        options.max_buffered_query_window = window;
    }
    options
}

impl Fixture {
    /// Opens through the v2 entry point and returns the completion status and cursor.
    fn open_v2(
        &self,
        request: &CosmosCursorRequest,
        options: &crate::cursor_request::CosmosFeedOptions,
    ) -> (crate::error::CosmosStatusCode, *mut CursorHandle) {
        let opened = self.receive(crate::cursor::cosmos_cursor_open_submit_v2(
            self.driver,
            request,
            options,
            self.queue,
            0,
            ptr::null_mut(),
        ));
        // SAFETY: receive transfers ownership of a completion allocated by the queue.
        let status = unsafe { opened.as_ref() }
            .expect("cursor open returned a null completion")
            .common
            .status;
        let cursor = cosmos_cursor_completion_take_cursor(opened);
        cosmos_cursor_completion_free(opened);
        (status, cursor)
    }
}

#[cfg(target_pointer_width = "64")]
#[test]
fn feed_options_abi_layout_is_stable() {
    use crate::cursor_request::CosmosFeedOptions;
    use std::mem::{align_of, offset_of, size_of};

    assert_eq!(size_of::<CosmosFeedOptions>(), 32);
    assert_eq!(align_of::<CosmosFeedOptions>(), 8);
    assert_eq!(offset_of!(CosmosFeedOptions, struct_size_bytes), 0);
    assert_eq!(offset_of!(CosmosFeedOptions, abi_version), 4);
    assert_eq!(
        offset_of!(CosmosFeedOptions, has_max_buffered_query_window),
        8
    );
    assert_eq!(offset_of!(CosmosFeedOptions, max_buffered_query_window), 16);
    assert_eq!(offset_of!(CosmosFeedOptions, max_item_count_kind), 24);
    assert_eq!(offset_of!(CosmosFeedOptions, max_item_count_limit), 28);
}

#[test]
fn additive_page_hint_reaches_wire_on_fresh_and_resumed_cursors() {
    let max = u32::MAX.to_string();
    for (kind, limit, expected) in [
        (0, 0, None),
        (1, 0, Some("-1")),
        (2, 2, Some("2")),
        (2, u32::MAX, Some(max.as_str())),
    ] {
        let hints = fixture::PageHints::default();
        let fixture = Fixture::from_handles(fixture::scripted_recording(true, hints.clone()), 2);
        let mut request = fixture.request();
        request.operation.max_item_count = -1;
        let body = br#"{"query":"SELECT * FROM c"}"#;
        request.operation.body = body.as_ptr();
        request.operation.body_len = body.len();
        let options = feed_options(kind, limit, None);

        let (status, fresh) = fixture.open_v2(&request, &options);
        assert_eq!(status, COSMOS_STATUS_SUCCESS);
        let page = fixture.receive(cosmos_cursor_next_submit(fresh, 0, ptr::null_mut()));
        // SAFETY: page is a live completion until freed.
        assert_eq!(unsafe { (*page).common.status }, COSMOS_STATUS_SUCCESS);
        cosmos_cursor_completion_free(page);
        cosmos_cursor_free(fresh);

        // Checkpoint before the first page so the resumed cursor must issue a request.
        let (status, source) = fixture.open_v2(&request, &options);
        assert_eq!(status, COSMOS_STATUS_SUCCESS);
        let checkpoint =
            fixture.receive(cosmos_cursor_checkpoint_submit(source, 0, ptr::null_mut()));
        // SAFETY: checkpoint is a live completion until freed below.
        let completion = unsafe { &*checkpoint };
        assert_eq!(completion.common.status, COSMOS_STATUS_SUCCESS);
        request.operation.continuation_token = completion.checkpoint;
        let (status, resumed) = fixture.open_v2(&request, &options);
        cosmos_cursor_completion_free(checkpoint);
        cosmos_cursor_free(source);
        assert_eq!(status, COSMOS_STATUS_SUCCESS);
        let page = fixture.receive(cosmos_cursor_next_submit(resumed, 0, ptr::null_mut()));
        // SAFETY: page is a live completion until freed.
        assert_eq!(unsafe { (*page).common.status }, COSMOS_STATUS_SUCCESS);
        cosmos_cursor_completion_free(page);
        cosmos_cursor_free(resumed);

        let sent = hints.lock().unwrap().clone();
        assert_eq!(sent.len(), 2, "kind={kind}, limit={limit}");
        for hint in sent {
            assert_eq!(hint.as_deref(), expected, "kind={kind}, limit={limit}");
        }
    }
}

#[test]
fn additive_buffered_window_applies_to_resumed_planning() {
    let fixture = Fixture::scripted();
    let mut legacy = cosmos_operation_options_default();
    legacy.query_plan_mode = 2;
    legacy.binary_encoding_enabled = 1;

    // Buffered cursors never checkpoint, so resume from a same-container query token.
    let mut source = fixture.request();
    let body = br#"{"query":"SELECT * FROM c"}"#;
    source.operation.body = body.as_ptr();
    source.operation.body_len = body.len();
    let cursor = fixture.open(&source);
    let checkpoint = fixture.receive(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
    // SAFETY: checkpoint is a live completion until freed below.
    let token = unsafe { &*checkpoint };
    assert_eq!(token.common.status, COSMOS_STATUS_SUCCESS);

    let mut request = fixture.request();
    request.operation.partition_key = ptr::null();
    request.operation.max_item_count = -1;
    request.operation.options = &legacy;
    let body = br#"{"query":"SELECT TOP 6 * FROM c ORDER BY c.rank"}"#;
    request.operation.body = body.as_ptr();
    request.operation.body_len = body.len();
    let small = feed_options(0, 0, Some(5));
    let (fresh, cursor_a) = fixture.open_v2(&request, &small);
    assert_eq!(fresh.0 & 0xffff, 20125);
    assert!(cursor_a.is_null());

    request.operation.continuation_token = token.checkpoint;
    let (resumed, cursor_b) = fixture.open_v2(&request, &small);
    assert_eq!(resumed, fresh);
    assert!(cursor_b.is_null());
    // An adequate window passes the gate and reaches the buffered-resume rejection.
    let (adequate, cursor_c) = fixture.open_v2(&request, &feed_options(0, 0, Some(6)));
    assert_eq!(adequate.0 & 0xffff, 20124);
    assert!(cursor_c.is_null());
    cosmos_cursor_completion_free(checkpoint);
    cosmos_cursor_free(cursor);
}

#[test]
fn discovery_force_refresh_and_borrowed_list_lifetimes() {
    use crate::completion::cosmos_completion_feed_ranges;
    use crate::submit::cosmos_container_read_feed_ranges_submit;
    let gate = Arc::new(fixture::Gate::default());
    let fixture = Fixture::from_handles(fixture::scripted_gated(true, Some(Arc::clone(&gate))), 2);
    let queue = cosmos_completion_queue_create(fixture.runtime, ptr::null());
    let mut rejected = COSMOS_STATUS_SUCCESS;
    assert!(cosmos_container_read_feed_ranges_submit(
        fixture.driver,
        fixture.container,
        0,
        fixture.queue,
        42,
        &mut rejected,
    )
    .is_null());
    assert_eq!(
        rejected,
        CosmosErrorCode::CosmosErrorCodeQueueFormat.as_status_code()
    );
    let initial = gate.routing_reads.load(Ordering::SeqCst);
    for refresh in [0, 1] {
        let mut status = COSMOS_STATUS_SUCCESS;
        let op = cosmos_container_read_feed_ranges_submit(
            fixture.driver,
            fixture.container,
            refresh,
            queue,
            42,
            &mut status,
        );
        assert_eq!(status, COSMOS_STATUS_SUCCESS);
        fixture.drive(op);
        let mut completion = MaybeUninit::<CosmosCompletion>::uninit();
        assert_eq!(
            cosmos_completion_queue_wait(queue, completion.as_mut_ptr(), 1, 0),
            1
        );
        // SAFETY: wait returned one initialized completion.
        let mut completion = unsafe { completion.assume_init() };
        assert_eq!(completion.user_data, 42);
        assert_eq!(completion.status, COSMOS_STATUS_SUCCESS);
        let list = cosmos_completion_feed_ranges(&completion);
        assert_eq!(cosmos_completion_feed_ranges(&completion), list);
        assert!(!list.is_null());
        // SAFETY: completion owns the entries; copy before freeing it.
        let copied = unsafe {
            assert_eq!((*list).count, 2);
            let ranges = std::slice::from_raw_parts((*list).ranges, (*list).count);
            (
                copy_utf8(ranges[1].min_inclusive).unwrap(),
                copy_utf8(ranges[1].max_exclusive).unwrap(),
            )
        };
        completion.free_inner();
        cosmos_operation_handle_free(op);
        assert_eq!(copied, ("80".to_owned(), "FF".to_owned()));
        assert!(cosmos_completion_feed_ranges(&completion).is_null());
        assert_eq!(
            gate.routing_reads.load(Ordering::SeqCst),
            initial + refresh as usize
        );
    }
    gate.routing_failure.store(true, Ordering::Release);
    let op = cosmos_container_read_feed_ranges_submit(
        fixture.driver,
        fixture.container,
        1,
        queue,
        42,
        ptr::null_mut(),
    );
    fixture.drive(op);
    let mut completion = MaybeUninit::<CosmosCompletion>::uninit();
    assert_eq!(
        cosmos_completion_queue_wait(queue, completion.as_mut_ptr(), 1, 0),
        1
    );
    // SAFETY: wait returned one initialized completion.
    let mut completion = unsafe { completion.assume_init() };
    assert_eq!(completion.status, COSMOS_STATUS_SUCCESS);
    let list = cosmos_completion_feed_ranges(&completion);
    assert!(!list.is_null());
    // SAFETY: completion still owns the list.
    assert_eq!(unsafe { (*list).count }, 2);
    completion.free_inner();
    cosmos_operation_handle_free(op);
    cosmos_completion_queue_free(queue);
}

#[test]
fn discovery_without_resolvable_topology_fails_with_topology_substatus() {
    use crate::completion::cosmos_completion_feed_ranges;
    use crate::submit::cosmos_container_read_feed_ranges_submit;
    let warm = Fixture::scripted();
    let container = ContainerRefHandle::from_ptr(warm.container)
        .unwrap()
        .inner
        .clone();
    // A second driver has a cold routing cache; its transport serves no ranges.
    let gate = Arc::new(fixture::Gate::default());
    gate.empty_routing.store(true, Ordering::Release);
    let (runtime, driver) = fixture::scripted_gated(true, Some(Arc::clone(&gate)));
    let cold = Fixture {
        runtime,
        driver,
        container: ContainerRefHandle::into_raw(container),
        queue: cosmos_completion_queue_create(runtime, ptr::null()),
        partition_key: Box::into_raw(Box::new(PartitionKeyHandle {
            inner: azure_data_cosmos_driver::models::PartitionKey::from("pk-0"),
        })),
    };
    let op = cosmos_container_read_feed_ranges_submit(
        cold.driver,
        cold.container,
        0,
        cold.queue,
        7,
        ptr::null_mut(),
    );
    cold.drive(op);
    let mut completion = MaybeUninit::<CosmosCompletion>::uninit();
    assert_eq!(
        cosmos_completion_queue_wait(cold.queue, completion.as_mut_ptr(), 1, 0),
        1
    );
    // SAFETY: wait returned one initialized completion.
    let mut completion = unsafe { completion.assume_init() };
    assert_eq!(completion.user_data, 7);
    assert_eq!(completion.status.0 >> 16, 503);
    assert_eq!(completion.status.0 & 0xffff, 20305);
    assert!(gate.routing_reads.load(Ordering::SeqCst) > 0);
    assert!(cosmos_completion_feed_ranges(&completion).is_null());
    completion.free_inner();
    cosmos_operation_handle_free(op);
}

#[test]
fn epk_scopes_keep_exact_bounds_and_rejections_never_widen_including_points() {
    for (min, max) in [("10", "20"), ("10", "10")] {
        for mode in [0, 1, 2] {
            let gate = Arc::new(fixture::Gate::default());
            *gate.expected_scope.lock().unwrap() = Some((min.to_owned(), max.to_owned()));
            let fixture =
                Fixture::from_handles(fixture::scripted_gated(true, Some(Arc::clone(&gate))), 2);
            let range = CosmosFeedRange {
                min_inclusive: view(min.as_bytes()),
                max_exclusive: view(max.as_bytes()),
            };
            let mut request = fixture.request();
            request.operation.partition_key = ptr::null();
            request.operation.feed_range = &range;
            request.change_feed_mode = mode;
            request.operation.kind = if mode == 0 { 17 } else { 0 };
            request.start_from = u32::from(mode != 0);
            let body = br#"{"query":"SELECT TOP 6 * FROM c ORDER BY c.rank"}"#;
            let mut options = cosmos_operation_options_default();
            options.query_plan_mode = 2;
            request.operation.options = &options;
            if mode == 0 {
                request.operation.body = body.as_ptr();
                request.operation.body_len = body.len();
            }
            let opened = fixture.receive(cosmos_cursor_open_submit(
                fixture.driver,
                &request,
                fixture.queue,
                0,
                ptr::null_mut(),
            ));
            // SAFETY: receive transfers ownership of a completion allocated by the queue.
            let status = unsafe { opened.as_ref() }
                .expect("scoped cursor open returned a null completion")
                .common
                .status;
            if min == max {
                assert_eq!(status.0 & 0xffff, if mode == 0 { 20302 } else { 20305 });
                assert_eq!(gate.scoped_reads.load(Ordering::SeqCst), 0);
                cosmos_cursor_completion_free(opened);
                continue;
            }
            // SAFETY: this test owns the completion until after diagnostics are read.
            let message = unsafe { opened.as_ref() }
                .expect("scoped cursor open returned a null completion")
                .common
                .message;
            let message = (!message.is_null()).then(|| {
                // SAFETY: a non-null message is NUL-terminated and owned by the live completion.
                unsafe { std::ffi::CStr::from_ptr(message) }
            });
            assert_eq!(
                status, COSMOS_STATUS_SUCCESS,
                "min={min} max={max} mode={mode}: {message:?}",
            );
            let cursor = cosmos_cursor_completion_take_cursor(opened);
            cosmos_cursor_completion_free(opened);
            let page = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
            // SAFETY: this test owns the live completion until it is freed below.
            let completion =
                unsafe { page.as_ref() }.expect("scoped cursor next returned a null completion");
            if mode == 0 {
                assert_eq!(completion.common.status, COSMOS_STATUS_SUCCESS);
            } else {
                assert_eq!(completion.common.http_status_code, 400);
                assert_eq!(completion.common.status.0 & 0xffff, 1001);
                assert_eq!(completion.common.is_from_wire, 1);
            }
            assert!(gate.scoped_reads.load(Ordering::SeqCst) >= 1);
            if mode != 0 {
                assert_eq!(gate.scoped_reads.load(Ordering::SeqCst), 1);
            }
            cosmos_cursor_completion_free(page);
            cosmos_cursor_free(cursor);
        }
    }
}

#[test]
fn disjoint_partition_equality_opens_and_resumes_at_end() {
    let fixture = Fixture::new(2);
    // Hash V2 keys (including the fixture's pk-0) are below 40.
    let range = CosmosFeedRange {
        min_inclusive: view(b"80"),
        max_exclusive: view(b"C0"),
    };
    let query = br#"{"query":"SELECT * FROM c WHERE c.pk = 'pk-0'"}"#;
    let mut request = fixture.request();
    request.operation.feed_range = &range;
    request.operation.body = query.as_ptr();
    request.operation.body_len = query.len();
    let cursor = fixture.open(&request);
    let end = fixture.receive_owned(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
    assert_eq!(end.common.status, COSMOS_STATUS_SUCCESS);
    assert_eq!(end.result_kind, 4);
    let checkpoint =
        fixture.receive_owned(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
    assert_eq!(checkpoint.common.status, COSMOS_STATUS_SUCCESS);
    assert_ne!(checkpoint.checkpoint.len, 0);
    cosmos_cursor_free(cursor);
    request.operation.continuation_token = checkpoint.checkpoint;
    let resumed = fixture.open(&request);
    let end = fixture.receive_owned(cosmos_cursor_next_submit(resumed, 0, ptr::null_mut()));
    assert_eq!(end.common.status, COSMOS_STATUS_SUCCESS);
    assert_eq!(end.result_kind, 4);
    cosmos_cursor_free(resumed);
}

#[test]
fn change_feed_resumes_only_remaining_changes_in_explicit_bounds() {
    let fixture = Fixture::scripted();
    let range = CosmosFeedRange {
        min_inclusive: view(b"10"),
        max_exclusive: view(b"20"),
    };
    let mut request = fixture.request();
    request.operation.kind = 0;
    request.operation.feed_range = &range;
    request.change_feed_mode = 1;
    request.start_from = 1;
    let cursor = fixture.open(&request);
    let next =
        |cursor| fixture.receive_owned(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
    let first = next(cursor);
    assert_eq!(
        documents(first.as_ptr()),
        [serde_json::json!({"id":"first"})]
    );
    let checkpoint =
        fixture.receive_owned(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
    assert_eq!(checkpoint.common.status, COSMOS_STATUS_SUCCESS);
    assert_ne!(checkpoint.checkpoint.len, 0);
    cosmos_cursor_free(cursor);
    request.operation.continuation_token = checkpoint.checkpoint;
    request.start_from = 0;
    let resumed = fixture.open(&request);
    let second = next(resumed);
    assert_eq!(
        documents(second.as_ptr()),
        [serde_json::json!({"id":"second"})]
    );
    let idle = next(resumed);
    assert_eq!(idle.common.http_status_code, 304);
    assert!(documents(idle.as_ptr()).is_empty());
    cosmos_cursor_free(resumed);
}

#[test]
fn too_many_partition_key_components_clear_native_bounds() {
    let fixture = Fixture::scripted();
    let key = PartitionKeyHandle {
        inner: ("tenant", "user").into(),
    };
    let mut out = CosmosFeedRangeOwned::default();
    out.range.min_inclusive = view(b"10");
    out.range.max_exclusive = view(b"20");
    out.storage.len = 1;
    let status = cosmos_feed_range_for_partition_key(fixture.container, &key, &mut out);
    assert_eq!((status.0 >> 16, status.0 & 0xffff), (400, 20101));
    assert!(out.range.min_inclusive.is_unset());
    assert!(out.range.max_exclusive.is_unset());
    assert!(out.storage.ptr.is_null());
    assert_eq!(out.storage.len, 0);
}

#[test]
fn logical_scope_is_carried_by_key_not_bounds_in_queries_and_change_feeds() {
    let fixture = Fixture::from_handles(fixture::scripted_hpk(true), 2);
    let ordinary_queue = cosmos_completion_queue_create(fixture.runtime, ptr::null());
    for mode in [0, 1, 2] {
        for levels in 1..=3 {
            let components = ["tenant", "user", "device"]
                .iter()
                .map(|s| CosmosPartitionKeyComponent {
                    kind: 0,
                    value: CosmosPartitionKeyComponentValue {
                        string_value: view(s.as_bytes()),
                    },
                })
                .collect::<Vec<_>>();
            // SAFETY: components are initialized and live.
            let pk = unsafe {
                crate::partition_key::partition_key_from_components(components.as_ptr(), levels)
            }
            .unwrap();
            let key = Box::new(PartitionKeyHandle { inner: pk.clone() });
            let mut output = CosmosFeedRangeOwned::default();
            assert_eq!(
                cosmos_feed_range_for_partition_key(fixture.container, &*key, &mut output),
                COSMOS_STATUS_SUCCESS
            );
            let mut request = fixture.request();
            request.change_feed_mode = mode;
            request.operation.kind = if mode == 0 { 17 } else { 0 };
            request.start_from = u32::from(mode != 0);
            request.operation.feed_range = &output.range;
            // SAFETY: the initialized request and bound storage are live.
            let bounds_only = unsafe { build_cursor_request(&request) }.unwrap();
            assert!(bounds_only.operation.partition_key().is_none());
            assert!(!bounds_only
                .operation
                .target()
                .unwrap()
                .is_logical_partition());
            for inline in [false, true] {
                request.operation.partition_key = if inline { ptr::null() } else { &*key };
                request.operation.partition_key_components = if inline {
                    components.as_ptr()
                } else {
                    ptr::null()
                };
                request.operation.partition_key_len = if inline { levels } else { 0 };
                // SAFETY: computed views stay live until output.storage is freed.
                let min = unsafe { copy_utf8(output.range.min_inclusive) }.unwrap();
                // SAFETY: same output lifetime.
                let max = unsafe { copy_utf8(output.range.max_exclusive) }.unwrap();
                for (lowercase, padding) in [(false, ""), (true, ""), (true, "00")] {
                    let min = format!(
                        "{}{padding}",
                        if lowercase {
                            min.to_lowercase()
                        } else {
                            min.clone()
                        }
                    );
                    let max = format!(
                        "{}{padding}",
                        if lowercase {
                            max.to_lowercase()
                        } else {
                            max.clone()
                        }
                    );
                    let equivalent = CosmosFeedRange {
                        min_inclusive: view(min.as_bytes()),
                        max_exclusive: view(max.as_bytes()),
                    };
                    request.operation.feed_range = &equivalent;
                    let mut status = COSMOS_STATUS_SUCCESS;
                    assert!(cosmos_cursor_open_submit(
                        fixture.driver,
                        &request,
                        fixture.queue,
                        0,
                        &mut status,
                    )
                    .is_null());
                    assert_eq!(
                        status,
                        CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
                    );
                    if mode == 0 {
                        for submit in [
                            crate::submit::cosmos_submit_operation,
                            crate::submit::cosmos_submit_singleton_operation,
                        ] {
                            assert!(submit(
                                fixture.driver,
                                &request.operation,
                                ordinary_queue,
                                0,
                                &mut status
                            )
                            .is_null());
                            assert_eq!(
                                status,
                                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
                            );
                        }
                    }
                }
                request.operation.feed_range = ptr::null();
                // SAFETY: the initialized request, bound storage, and key are live.
                let built = unsafe { build_cursor_request(&request) }.unwrap();
                assert_eq!(built.operation.partition_key(), Some(&pk));
                assert!(built.operation.target().unwrap().is_logical_partition());
                assert_eq!(
                    built.operation.target().unwrap().min_inclusive(),
                    bounds_only.operation.target().unwrap().min_inclusive()
                );
                if mode == 0 {
                    // SAFETY: the same inputs also exercise the non-cursor query submit conversion.
                    let direct =
                        unsafe { crate::op_request::build_request(&request.operation) }.unwrap();
                    assert_eq!(direct.operation.partition_key(), Some(&pk));
                }
                // SAFETY: key-only input is live.
                assert_eq!(
                    unsafe { build_cursor_request(&request) }
                        .unwrap()
                        .operation
                        .partition_key(),
                    Some(&pk)
                );
            }
            // SAFETY: all inputs remain live until this final conversion.
            let retained = unsafe { build_cursor_request(&request) }.unwrap();
            cosmos_bytes_free(output.storage);
            drop(key);
            drop(components);
            assert!(!bounds_only
                .operation
                .target()
                .unwrap()
                .is_logical_partition());
            assert_eq!(retained.operation.partition_key(), Some(&pk));
        }
    }
    cosmos_completion_queue_free(ordinary_queue);
}

#[test]
fn invalid_bounds_or_combined_selectors_fail_synchronously_without_execution() {
    let fixture = Fixture::scripted();
    for mode in [0, 1, 2] {
        for (min, max, with_key) in [
            ("80", "10", false),
            ("0", "FF", false),
            ("GG", "FF", false),
            ("", "FF", true),
            ("10", "20", true),
        ] {
            let range = CosmosFeedRange {
                min_inclusive: view(min.as_bytes()),
                max_exclusive: view(max.as_bytes()),
            };
            let mut request = fixture.request();
            request.operation.kind = if mode == 0 { 17 } else { 0 };
            request.change_feed_mode = mode;
            request.start_from = u32::from(mode != 0);
            request.operation.feed_range = &range;
            request.operation.partition_key = if with_key {
                fixture.partition_key
            } else {
                ptr::null()
            };
            let mut status = COSMOS_STATUS_SUCCESS;
            assert!(cosmos_cursor_open_submit(
                fixture.driver,
                &request,
                fixture.queue,
                0,
                &mut status
            )
            .is_null());
            assert_eq!(
                status,
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
            );
            if mode == 0 {
                // SAFETY: same invalid inputs are checked by the non-cursor path.
                assert!(unsafe { crate::op_request::build_request(&request.operation) }.is_err());
            }
        }
    }
}

#[test]
fn range_and_key_inputs_are_owned_after_request_conversion() {
    let fixture = Fixture::scripted();
    for mode in [0, 1, 2] {
        let mut min = b"10".to_vec();
        let mut max = b"20".to_vec();
        let range = CosmosFeedRange {
            min_inclusive: view(&min),
            max_exclusive: view(&max),
        };
        let mut request = fixture.request();
        request.operation.kind = if mode == 0 { 17 } else { 0 };
        request.change_feed_mode = mode;
        request.start_from = u32::from(mode != 0);
        request.operation.feed_range = &range;
        // SAFETY: host-owned bounds are live during conversion.
        let built = unsafe { build_cursor_request(&request) }.unwrap();
        min.fill(b'X');
        max.fill(b'X');
        assert_eq!(
            built.operation.target().unwrap().min_inclusive().to_hex(),
            "10"
        );
        assert_eq!(
            built.operation.target().unwrap().max_exclusive().to_hex(),
            "20"
        );
    }
}

#[test]
fn typed_creation_throughput_preserves_native_header_inheritance_and_copies_input() {
    let fixture = Fixture::scripted();
    let queue = cosmos_completion_queue_create(fixture.runtime, ptr::null());
    let mut account = ptr::null_mut();
    let mut database = ptr::null_mut();
    assert_eq!(
        cosmos_account_ref_with_master_key(
            view(b"https://eastus.emulator.local"),
            view(b"ZW11bGF0b3Ita2V5"),
            &mut account,
            ptr::null_mut()
        ),
        COSMOS_STATUS_SUCCESS
    );
    assert_eq!(
        cosmos_database_ref_create(account, view(b"testdb"), &mut database),
        COSMOS_STATUS_SUCCESS
    );
    let mut runtime_headers = [
        CosmosHeaderKv {
            name: view(b"x-test-inherited"),
            value: view(b"runtime"),
        },
        CosmosHeaderKv {
            name: view(b"x-ms-offer-throughput"),
            value: view(b"111"),
        },
    ];
    let mut client_headers = [
        CosmosHeaderKv {
            name: view(b"x-test-inherited"),
            value: view(b"client"),
        },
        CosmosHeaderKv {
            name: view(b"x-ms-offer-throughput"),
            value: view(b"222"),
        },
    ];
    let mut runtime_options = cosmos_operation_options_default();
    runtime_options.binary_encoding_enabled = 1;
    runtime_options.custom_headers = runtime_headers.as_ptr();
    runtime_options.custom_headers_len = runtime_headers.len();
    // SAFETY: fixture runtime and borrowed header views remain live.
    assert_eq!(
        unsafe { cosmos_runtime_set_operation_options(fixture.runtime, &runtime_options) },
        COSMOS_STATUS_SUCCESS
    );
    let mut client = cosmos_operation_options_default();
    client.custom_headers = client_headers.as_ptr();
    client.custom_headers_len = client_headers.len();
    for use_client in [false, true] {
        for kind in [1, 9] {
            for mode in 0..=8 {
                let inherited_autoscale = (2..=4).contains(&mode) || mode == 7;
                runtime_headers[1] = CosmosHeaderKv {
                    name: view(if inherited_autoscale {
                        b"x-ms-cosmos-offer-autopilot-settings"
                    } else {
                        b"x-ms-offer-throughput"
                    }),
                    value: view(if inherited_autoscale {
                        b"{\"maxThroughput\":1111}"
                    } else {
                        b"111"
                    }),
                };
                client_headers[1] = CosmosHeaderKv {
                    name: runtime_headers[1].name,
                    value: view(if inherited_autoscale {
                        b"{\"maxThroughput\":2222}"
                    } else {
                        b"222"
                    }),
                };
                // SAFETY: the live arrays are copied by this runtime-defaults call.
                assert_eq!(
                    unsafe {
                        cosmos_runtime_set_operation_options(fixture.runtime, &runtime_options)
                    },
                    COSMOS_STATUS_SUCCESS
                );
                let mut snapshot = ptr::null_mut();
                let mut timeout = -2;
                // SAFETY: live fixture and header views; output slots are writable.
                assert_eq!(
                    unsafe {
                        cosmos_operation_options_snapshot_create(
                            fixture.runtime,
                            if use_client { &client } else { ptr::null() },
                            ptr::null(),
                            &mut snapshot,
                            &mut timeout,
                        )
                    },
                    COSMOS_STATUS_SUCCESS
                );
                let mut request = fixture.request().operation;
                request.kind = kind;
                request.account = account;
                request.database = database;
                request.container = ptr::null();
                request.partition_key = ptr::null();
                request.options_snapshot = snapshot;
                if mode == 1 && !use_client {
                    request.options_snapshot = ptr::null();
                }
                request.precondition_kind = 1;
                request.precondition_etag = view(b"typed-etag");
                let body = creation_body(kind);
                request.body = body.as_ptr();
                request.body_len = body.len();
                let mut throughput = unset_throughput();
                if mode == 1 || mode == 7 {
                    throughput.throughput_kind = 1;
                    throughput.manual_throughput = 400;
                } else if (2..=4).contains(&mode) || mode == 8 {
                    throughput.throughput_kind = 2;
                    throughput.autoscale_max_throughput = 4000;
                    throughput.has_auto_upgrade_policy = u8::from(mode >= 3);
                    throughput.has_throughput_policy = u8::from(mode == 4);
                    throughput.increment_percent = if mode == 4 { 25 } else { 0 };
                }
                let mut status = COSMOS_STATUS_SUCCESS;
                let op = if mode == 5 {
                    cosmos_submit_singleton_operation(
                        fixture.driver,
                        &request,
                        queue,
                        42,
                        &mut status,
                    )
                } else {
                    cosmos_submit_singleton_operation_with_throughput_submit(
                        fixture.driver,
                        &request,
                        if mode == 0 { ptr::null() } else { &throughput },
                        queue,
                        42,
                        &mut status,
                    )
                };
                if mode >= 7 {
                    assert!(op.is_null());
                    assert_eq!(
                        status,
                        CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
                    );
                    assert_no_completion(queue);
                    // SAFETY: failed submit did not take ownership of this snapshot.
                    unsafe { cosmos_operation_options_snapshot_free(snapshot) };
                    continue;
                }
                assert!(!op.is_null());
                assert_eq!(status, COSMOS_STATUS_SUCCESS);
                if mode == 1 && !use_client {
                    runtime_headers[1] = CosmosHeaderKv {
                        name: view(b"x-ms-cosmos-offer-autopilot-settings"),
                        value: view(b"{\"maxThroughput\":1111}"),
                    };
                    // SAFETY: typed submit already captured its configuration.
                    assert_eq!(
                        unsafe {
                            cosmos_runtime_set_operation_options(fixture.runtime, &runtime_options)
                        },
                        COSMOS_STATUS_SUCCESS
                    );
                }
                *std::hint::black_box(&mut throughput) = unset_throughput();
                // SAFETY: submit copied the snapshot; caller releases its owned handle.
                unsafe { cosmos_operation_options_snapshot_free(snapshot) };
                fixture.drive(op);
                let mut completion = MaybeUninit::<CosmosCompletion>::uninit();
                assert_eq!(
                    cosmos_completion_queue_wait(queue, completion.as_mut_ptr(), 1, 1000),
                    1
                );
                // SAFETY: queue initialized the completion and owns its live body bytes.
                let mut completion = unsafe { completion.assume_init() };
                assert_eq!(completion.status, COSMOS_STATUS_SUCCESS);
                assert_eq!(completion.http_status_code, 201);
                // SAFETY: the completion retains its body allocation until freed below.
                let echoed: serde_json::Value = serde_json::from_slice(unsafe {
                    std::slice::from_raw_parts(completion.body, completion.body_len)
                })
                .unwrap();
                assert_eq!(
                    echoed["inherited"],
                    if use_client { "client" } else { "runtime" }
                );
                assert_eq!(echoed["ifMatch"], "typed-etag");
                if mode == 1 {
                    assert_eq!(echoed["throughput"], "400");
                    assert!(echoed["autoscale"].is_null());
                } else if (2..=4).contains(&mode) {
                    assert!(echoed["throughput"].is_null());
                    let expected = match mode {
                        2 => serde_json::json!({"maxThroughput":4000}),
                        3 => serde_json::json!({"maxThroughput":4000,"autoUpgradePolicy":{}}),
                        _ => {
                            serde_json::json!({"maxThroughput":4000,"autoUpgradePolicy":{"throughputPolicy":{"incrementPercent":25}}})
                        }
                    };
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(
                            echoed["autoscale"].as_str().unwrap()
                        )
                        .unwrap(),
                        expected
                    );
                } else {
                    assert_eq!(echoed["throughput"], if use_client { "222" } else { "111" });
                }
                cosmos_completion_queue_free_completions(&mut completion, 1);
                cosmos_operation_handle_free(op);
            }
        }
    }
    runtime_options.custom_headers_len = 1;
    // SAFETY: the live array is copied by this runtime-defaults call.
    assert_eq!(
        unsafe { cosmos_runtime_set_operation_options(fixture.runtime, &runtime_options) },
        COSMOS_STATUS_SUCCESS
    );
    let mut throughput = unset_throughput();
    throughput.throughput_kind = 1;
    throughput.manual_throughput = 400;
    let body = creation_body(9);
    let mut request = fixture.request().operation;
    request.account = account;
    request.database = database;
    request.container = ptr::null();
    request.partition_key = ptr::null();
    request.options_snapshot = ptr::null();
    request.body = body.as_ptr();
    request.body_len = body.len();
    let mut request_headers = [
        CosmosHeaderKv {
            name: view(b"x-test-inherited"),
            value: view(b"request"),
        },
        CosmosHeaderKv {
            name: view(b"x-ms-cosmos-offer-autopilot-settings"),
            value: view(b"{\"maxThroughput\":3333}"),
        },
    ];
    let mut request_options = cosmos_operation_options_default();
    request_options.custom_headers = request_headers.as_ptr();
    request_options.custom_headers_len = request_headers.len();
    request.options = &request_options;
    let rejected = |request: &CosmosOperationRequest, out_pre_error: bool| {
        let mut status = COSMOS_STATUS_SUCCESS;
        assert!(cosmos_submit_singleton_operation_with_throughput_submit(
            fixture.driver,
            request,
            &throughput,
            queue,
            0,
            if out_pre_error {
                &mut status
            } else {
                ptr::null_mut()
            }
        )
        .is_null());
        if out_pre_error {
            assert_eq!(
                status,
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
            );
        }
        assert_no_completion(queue);
    };
    // Per-request opposite-mode headers conflict like inherited ones.
    for kind in [1, 9] {
        request.kind = kind;
        let body = creation_body(kind);
        request.body = body.as_ptr();
        request.body_len = body.len();
        rejected(&request, true);
        rejected(&request, false);
    }
    // Kinds adjacent to CreateContainer and feed kinds stay unsupported.
    request_options.custom_headers_len = 1;
    request.options = &request_options;
    for kind in [8, 10] {
        request.kind = kind;
        rejected(&request, true);
    }
    rejected(&fixture.request().operation, true);
    request.kind = 9;
    request_headers[1] = CosmosHeaderKv {
        name: view(b"x-ms-offer-throughput"),
        value: view(b"333"),
    };
    request_options.custom_headers = request_headers.as_ptr();
    request_options.custom_headers_len = request_headers.len();
    request.options = &request_options;
    let mut status = COSMOS_STATUS_SUCCESS;
    let op = cosmos_submit_singleton_operation_with_throughput_submit(
        fixture.driver,
        &request,
        &throughput,
        queue,
        0,
        &mut status,
    );
    assert!(!op.is_null());
    assert_eq!(status, COSMOS_STATUS_SUCCESS);
    fixture.drive(op);
    let mut completion = MaybeUninit::<CosmosCompletion>::uninit();
    assert_eq!(
        cosmos_completion_queue_wait(queue, completion.as_mut_ptr(), 1, 1000),
        1
    );
    // SAFETY: queue initialized the completion and owns its live body bytes.
    let mut completion = unsafe { completion.assume_init() };
    assert_eq!(completion.status, COSMOS_STATUS_SUCCESS);
    assert_eq!(completion.http_status_code, 201);
    // SAFETY: the completion retains its body allocation until freed below.
    let echoed: serde_json::Value = serde_json::from_slice(unsafe {
        std::slice::from_raw_parts(completion.body, completion.body_len)
    })
    .unwrap();
    assert_eq!(echoed["inherited"], "request");
    assert_eq!(echoed["throughput"], "400");
    assert!(echoed["autoscale"].is_null());
    cosmos_completion_queue_free_completions(&mut completion, 1);
    cosmos_operation_handle_free(op);
    cosmos_completion_queue_free(queue);
    cosmos_database_ref_free(database);
    cosmos_account_ref_free(account);
}

#[test]
fn typed_throughput_rejects_unsupported_kind_before_reading_body() {
    let fixture = Fixture::scripted();
    let queue = cosmos_completion_queue_create(fixture.runtime, ptr::null());
    let unset = unset_throughput();
    let mut throughput = unset_throughput();
    throughput.throughput_kind = 1;
    throughput.manual_throughput = 400;
    for kind in [10, 17] {
        let mut request = fixture.request().operation;
        request.kind = kind;
        request.body = ptr::null();
        request.body_len = 1;
        for (options, expected) in [
            (ptr::null(), CosmosErrorCode::CosmosErrorCodeInvalidArgument),
            (
                &unset as *const _,
                CosmosErrorCode::CosmosErrorCodeInvalidArgument,
            ),
            (
                &throughput as *const _,
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
            ),
        ] {
            let mut status = COSMOS_STATUS_SUCCESS;
            let op = cosmos_submit_singleton_operation_with_throughput_submit(
                fixture.driver,
                &request,
                options,
                queue,
                0,
                &mut status,
            );
            assert!(op.is_null());
            assert_eq!(status, expected.as_status_code());
            assert_no_completion(queue);
        }
    }
    cosmos_completion_queue_free(queue);
}

#[test]
fn typed_throughput_rejects_null_request() {
    let fixture = Fixture::scripted();
    let queue = cosmos_completion_queue_create(fixture.runtime, ptr::null());
    let mut throughput = unset_throughput();
    throughput.throughput_kind = 1;
    throughput.manual_throughput = 400;
    let mut status = COSMOS_STATUS_SUCCESS;
    let op = cosmos_submit_singleton_operation_with_throughput_submit(
        fixture.driver,
        ptr::null(),
        &throughput,
        queue,
        0,
        &mut status,
    );
    assert!(op.is_null());
    assert_eq!(
        status,
        CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code()
    );
    assert_no_completion(queue);
    cosmos_completion_queue_free(queue);
}

fn creation_body(kind: i32) -> &'static [u8] {
    match kind {
        1 => br#"{"id":"created"}"#,
        9 => br#"{"id":"created","partitionKey":{"paths":["/pk"],"kind":"Hash","version":2}}"#,
        _ => unreachable!("unsupported create kind"),
    }
}

fn unset_throughput() -> CosmosThroughputOptions {
    CosmosThroughputOptions {
        struct_size_bytes: std::mem::size_of::<CosmosThroughputOptions>() as u32,
        abi_version: 1,
        throughput_kind: 0,
        manual_throughput: 0,
        autoscale_max_throughput: 0,
        has_auto_upgrade_policy: 0,
        has_throughput_policy: 0,
        increment_percent: 0,
    }
}

fn assert_no_completion(queue: *mut CompletionQueue) {
    let mut completion = MaybeUninit::<CosmosCompletion>::uninit();
    assert_eq!(
        cosmos_completion_queue_wait(queue, completion.as_mut_ptr(), 1, 0),
        0
    );
}

#[tokio::test]
async fn wrapped_faults_survive_cursor_error_delivery() {
    use super::Delivery;
    use crate::error::CosmosStatusCode;
    use azure_data_cosmos_driver::error::status_codes;

    for source_status in [
        status_codes::READ_SESSION_NOT_AVAILABLE,
        status_codes::WRITE_FORBIDDEN,
        status_codes::DATABASE_ACCOUNT_NOT_FOUND,
    ] {
        let error = crate::error::tests::fault_injected_error(source_status).await;
        let expected = CosmosStatusCode::from_status(error.status());
        let request_count = error.diagnostics().unwrap().request_count();
        for include_details in [false, true] {
            let operation = OperationHandle::allocate();
            let completion = Delivery {
                result: Err(error.clone()),
                cursor: None,
                op: OperationHandle::inner_arc(operation).unwrap(),
                user_data: 42,
            }
            .transfer(include_details);
            // SAFETY: transfer returned a live owned completion, freed below.
            let common = unsafe { &(*completion).common };
            assert_eq!(common.status, expected);
            assert_eq!(common.is_from_wire, 0);
            assert!(cosmos_diagnostics_is_failure(common.diagnostics));
            assert_eq!(
                cosmos_diagnostics_request_count(common.diagnostics) as usize,
                request_count
            );
            cosmos_cursor_completion_free(completion);
            cosmos_operation_handle_free(operation);
        }
    }
}

#[test]
fn read_many_cursor_selection_filter_and_owned_results() {
    for kind in [1, 2] {
        let fixture = Fixture::new(2);
        let mut options = cosmos_operation_options_default();
        options.binary_encoding_enabled = 1;
        let mut status = COSMOS_STATUS_SUCCESS;
        let op = {
            let keys = ["pk-0".to_string(), "pk-1".to_string(), "pk-2".to_string()];
            let ids = ["d0".to_string(), "d1".to_string(), "d2".to_string()];
            let components = keys
                .iter()
                .map(|key| CosmosPartitionKeyComponent {
                    kind: 0,
                    value: CosmosPartitionKeyComponentValue {
                        string_value: view(key.as_bytes()),
                    },
                })
                .collect::<Vec<_>>();
            let identities = components
                .iter()
                .enumerate()
                .map(|(i, component)| CosmosReadManyIdentity {
                    partition_key: component,
                    partition_key_len: 1,
                    item_id: if kind == 1 {
                        view(ids[i].as_bytes())
                    } else {
                        Default::default()
                    },
                })
                .collect::<Vec<_>>();
            let parameters = [CosmosReadManyParameter {
                name: view(b"@min"),
                json_value: view(b"1"),
            }];
            let mut request = MaybeUninit::<CosmosReadManyRequest>::uninit();
            // SAFETY: full initialized output storage and live nested input arrays.
            unsafe {
                cosmos_read_many_request_init(request.as_mut_ptr());
                let mut request = request.assume_init();
                request.operation.container = fixture.container;
                request.operation.options = &options;
                request.operation.max_item_count = 1;
                request.selection_kind = kind;
                request.identities = identities.as_ptr();
                request.identities_len = identities.len();
                request.filter = view(b"c.rank >= @min");
                request.parameters = parameters.as_ptr();
                request.parameters_len = parameters.len();
                cosmos_read_many_open_submit(
                    fixture.driver,
                    &request,
                    fixture.queue,
                    88,
                    &mut status,
                )
            }
        };
        assert_eq!(status, COSMOS_STATUS_SUCCESS);
        let opened = fixture.receive(op);
        // SAFETY: completion is live.
        assert_eq!(unsafe { (*opened).common.status }, COSMOS_STATUS_SUCCESS);
        let cursor = cosmos_cursor_completion_take_cursor(opened);
        assert!(!cursor.is_null());
        cosmos_cursor_completion_free(opened);
        let checkpoint =
            fixture.receive(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
        // SAFETY: checkpoint is live and owned.
        assert_eq!(unsafe { (*checkpoint).common.status.0 & 0xffff }, 20124);
        cosmos_cursor_completion_free(checkpoint);
        let mut held = Vec::new();
        let mut ranks = Vec::new();
        loop {
            let page = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
            // SAFETY: page is a live owned completion.
            if unsafe { (*page).result_kind } == 4 {
                cosmos_cursor_completion_free(page);
                break;
            }
            ranks.extend(documents(page).iter().map(|d| d["rank"].as_i64().unwrap()));
            held.push(page);
        }
        cosmos_cursor_free(cursor);
        let mut retained = Vec::new();
        for page in held {
            retained.extend(documents(page).iter().map(|d| d["rank"].as_i64().unwrap()));
            cosmos_cursor_completion_free(page);
        }
        ranks.sort();
        retained.sort();
        assert_eq!(ranks, vec![1, 2]);
        assert_eq!(retained, ranks);
    }
}

#[test]
fn only_legacy_representation_errors_recommend_cursor_migration() {
    for code in [
        CosmosErrorCode::CosmosErrorCodeRepresentationUnsupported,
        CosmosErrorCode::CosmosErrorCodeCursorClosed,
        CosmosErrorCode::CosmosErrorCodeDeliveryLost,
        CosmosErrorCode::CosmosErrorCodeInternalError,
        CosmosErrorCode::CosmosErrorCodeInvalidArgument,
    ] {
        let error = super::error(code);
        assert_eq!(
            error
                .to_string()
                .contains("use the retained cursor interface"),
            matches!(
                code,
                CosmosErrorCode::CosmosErrorCodeRepresentationUnsupported
            ),
            "{code:?}: {error}"
        );
        assert_eq!(error.status(), code.to_status().unwrap());
    }
}

#[test]
fn read_many_rejects_invalid_inputs_without_admitting_work() {
    let fixture = Fixture::new(1);
    let component = CosmosPartitionKeyComponent {
        kind: 0,
        value: CosmosPartitionKeyComponentValue {
            string_value: view(b"pk-0"),
        },
    };
    let invalid = CosmosErrorCode::CosmosErrorCodeInvalidOptionValue;
    let argument = CosmosErrorCode::CosmosErrorCodeInvalidArgument;
    let cases = [
        ("short prefix", invalid),
        ("short record", invalid),
        ("unknown version", invalid),
        ("reserved", invalid),
        ("selection kind", invalid),
        ("resume", invalid),
        ("identities null count", argument),
        ("identities overflow", argument),
        ("parameters null count", argument),
        ("parameters overflow", argument),
        ("key null count", argument),
        (
            "key too long",
            CosmosErrorCode::CosmosErrorCodeTooManyPartitionKeyComponents,
        ),
        ("missing item id", argument),
        ("partition with item id", invalid),
        (
            "invalid filter UTF-8",
            CosmosErrorCode::CosmosErrorCodeInvalidUtf8,
        ),
        ("invalid predicate", invalid),
        ("parameters without filter", invalid),
        ("invalid parameter JSON", invalid),
        ("duplicate parameter", invalid),
        ("unused parameter", invalid),
        ("mixed selection fields", invalid),
    ];
    for (case, expected) in cases {
        let mut identity = CosmosReadManyIdentity {
            partition_key: &component,
            partition_key_len: 1,
            item_id: view(b"d0"),
        };
        let mut parameters = [
            CosmosReadManyParameter {
                name: view(b"@min"),
                json_value: view(b"1"),
            },
            CosmosReadManyParameter {
                name: view(b"@min"),
                json_value: view(b"2"),
            },
        ];
        let mut storage = MaybeUninit::<CosmosReadManyRequest>::uninit();
        // SAFETY: init receives writable storage for the complete record.
        unsafe {
            cosmos_read_many_request_init(storage.as_mut_ptr());
        }
        // SAFETY: init initialized every field.
        let mut request = unsafe { storage.assume_init() };
        request.operation.container = fixture.container;
        request.selection_kind = 1;
        request.identities = &identity;
        request.identities_len = 1;
        request.filter = view(b"c.rank >= @min");
        request.parameters = parameters.as_ptr();
        request.parameters_len = 1;
        match case {
            "short prefix" => request.struct_size_bytes = 4,
            "short record" => request.struct_size_bytes -= 1,
            "unknown version" => request.abi_version = 2,
            "reserved" => request.reserved[0] = 1,
            "selection kind" => request.selection_kind = 3,
            "resume" => request.operation.continuation_token = view(b"token"),
            "identities null count" => request.identities = ptr::null(),
            "identities overflow" => request.identities_len = usize::MAX,
            "parameters null count" => request.parameters = ptr::null(),
            "parameters overflow" => request.parameters_len = usize::MAX,
            "key null count" => identity.partition_key = ptr::null(),
            "key too long" => identity.partition_key_len = 4,
            "missing item id" => identity.item_id = Default::default(),
            "partition with item id" => request.selection_kind = 2,
            "invalid filter UTF-8" => request.filter = view(b"\xff"),
            "invalid predicate" => request.filter = view(b"true) OR true"),
            "parameters without filter" => request.filter = Default::default(),
            "invalid parameter JSON" => parameters[0].json_value = view(b"{"),
            "duplicate parameter" => request.parameters_len = 2,
            "unused parameter" => parameters[0].name = view(b"@unused"),
            "mixed selection fields" => request.operation.item_id = view(b"d0"),
            _ => unreachable!(),
        }
        // Keep pointers tied to the final mutated input records.
        if !matches!(case, "identities null count") {
            request.identities = &identity;
        }
        if case != "parameters null count" {
            request.parameters = parameters.as_ptr();
        }
        let mut status = COSMOS_STATUS_SUCCESS;
        // SAFETY: all readable inputs are live; invalid counts must be rejected before access.
        let operation = unsafe {
            cosmos_read_many_open_submit(fixture.driver, &request, fixture.queue, 0, &mut status)
        };
        assert!(operation.is_null(), "{case} was admitted");
        assert_eq!(status, expected.as_status_code(), "{case}");
        let mut result = ptr::null_mut();
        let mut count = 0;
        assert_eq!(
            cosmos_cursor_queue_wait(fixture.queue, &mut result, 1, 0, &mut count),
            COSMOS_STATUS_SUCCESS
        );
        assert_eq!(count, 0, "{case} queued a completion");
    }
    // A valid open still fits the one-slot queue after all rejected submissions.
    let mut request = fixture.request();
    let body = br#"{"query":"SELECT * FROM c"}"#;
    request.operation.body = body.as_ptr();
    request.operation.body_len = body.len();
    let cursor = fixture.open(&request);
    cosmos_cursor_free(cursor);
}

#[test]
fn read_many_versioned_extension_requires_zero_bytes() {
    #[repr(C)]
    struct Extended {
        request: CosmosReadManyRequest,
        extension: [u8; 8],
    }
    let fixture = Fixture::new(1);
    for extension in [[1; 8], [0; 8]] {
        let mut storage = MaybeUninit::<CosmosReadManyRequest>::uninit();
        // SAFETY: output storage is full-size and writable.
        unsafe {
            cosmos_read_many_request_init(storage.as_mut_ptr());
        }
        // SAFETY: request is completely initialized.
        let mut input = Extended {
            request: unsafe { storage.assume_init() },
            extension,
        };
        input.request.struct_size_bytes = std::mem::size_of::<Extended>() as u32;
        input.request.operation.container = fixture.container;
        input.request.selection_kind = 2;
        let mut status = COSMOS_STATUS_SUCCESS;
        // SAFETY: Extended backs every declared byte; no nested input arrays.
        let operation = unsafe {
            cosmos_read_many_open_submit(
                fixture.driver,
                &input.request,
                fixture.queue,
                0,
                &mut status,
            )
        };
        if extension[0] != 0 {
            assert!(operation.is_null());
            assert_eq!(
                status,
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
            );
        } else {
            assert_eq!(status, COSMOS_STATUS_SUCCESS);
            let opened = fixture.receive(operation);
            // SAFETY: opened is an owned live completion.
            assert_eq!(unsafe { (*opened).common.status }, COSMOS_STATUS_SUCCESS);
            let cursor = cosmos_cursor_completion_take_cursor(opened);
            cosmos_cursor_completion_free(opened);
            let end = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
            // SAFETY: end is an owned live completion.
            assert_eq!(unsafe { (*end).result_kind }, 4);
            cosmos_cursor_completion_free(end);
            cosmos_cursor_free(cursor);
        }
    }
}

#[test]
fn read_many_native_prefixes_return_all_matching_identities() {
    let fixture = Fixture::from_handles(fixture::create_with_hpk(true, true).unwrap(), 2);
    let components = [
        CosmosPartitionKeyComponent {
            kind: 0,
            value: CosmosPartitionKeyComponentValue {
                string_value: view(b"tenant"),
            },
        },
        CosmosPartitionKeyComponent {
            kind: 0,
            value: CosmosPartitionKeyComponentValue {
                string_value: view(b"pk-5"),
            },
        },
    ];
    for kind in [1, 2] {
        for filtered in [false, true] {
            let id = if kind == 1 {
                view(b"shared")
            } else {
                Default::default()
            };
            let identities = [
                CosmosReadManyIdentity {
                    partition_key: components.as_ptr(),
                    partition_key_len: 2,
                    item_id: id,
                },
                CosmosReadManyIdentity {
                    partition_key: components.as_ptr(),
                    partition_key_len: 1,
                    item_id: id,
                },
            ];
            let mut storage = MaybeUninit::<CosmosReadManyRequest>::uninit();
            // SAFETY: storage is writable for the complete initialized request.
            unsafe {
                cosmos_read_many_request_init(storage.as_mut_ptr());
            }
            // SAFETY: init wrote every field.
            let mut request = unsafe { storage.assume_init() };
            request.operation.container = fixture.container;
            request.operation.max_item_count = 1;
            let mut options = cosmos_operation_options_default();
            options.binary_encoding_enabled = 1;
            request.operation.options = &options;
            request.selection_kind = kind;
            request.identities = identities.as_ptr();
            request.identities_len = identities.len();
            if filtered {
                request.filter = view(b"c.rank >= 3");
            }
            let mut status = COSMOS_STATUS_SUCCESS;
            // SAFETY: fixture handles and input arrays remain live throughout submission.
            let operation = unsafe {
                cosmos_read_many_open_submit(
                    fixture.driver,
                    &request,
                    fixture.queue,
                    0,
                    &mut status,
                )
            };
            assert_eq!(status, COSMOS_STATUS_SUCCESS);
            let opened = fixture.receive(operation);
            // SAFETY: opened is an owned completion.
            assert_eq!(unsafe { (*opened).common.status }, COSMOS_STATUS_SUCCESS);
            let cursor = cosmos_cursor_completion_take_cursor(opened);
            cosmos_cursor_completion_free(opened);
            let mut ranks = Vec::new();
            loop {
                let page = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
                // SAFETY: page is an owned completion.
                if unsafe { (*page).result_kind } == 4 {
                    cosmos_cursor_completion_free(page);
                    break;
                }
                ranks.extend(
                    documents(page)
                        .iter()
                        .map(|doc| doc["rank"].as_i64().unwrap()),
                );
                cosmos_cursor_completion_free(page);
            }
            cosmos_cursor_free(cursor);
            ranks.sort();
            assert_eq!(
                ranks,
                if filtered {
                    vec![3, 4, 5]
                } else {
                    vec![0, 1, 2, 3, 4, 5]
                }
            );
        }
    }
}

struct Fixture {
    runtime: *mut RuntimeContext,
    driver: *mut DriverHandle,
    container: *mut ContainerRefHandle,
    queue: *mut CompletionQueue,
    partition_key: *mut PartitionKeyHandle,
}

struct OwnedCompletion(NonNull<CosmosCursorCompletion>);

impl OwnedCompletion {
    fn as_ptr(&self) -> *mut CosmosCursorCompletion {
        self.0.as_ptr()
    }
}

impl Deref for OwnedCompletion {
    type Target = CosmosCursorCompletion;

    fn deref(&self) -> &Self::Target {
        // SAFETY: this owner retains the transferred completion until Drop.
        unsafe { self.0.as_ref() }
    }
}

impl Drop for OwnedCompletion {
    fn drop(&mut self) {
        cosmos_cursor_completion_free(self.as_ptr());
    }
}

impl Fixture {
    fn new(capacity: u32) -> Self {
        Self::from_handles(fixture::create(true).unwrap(), capacity)
    }

    fn scripted() -> Self {
        Self::from_handles(fixture::scripted(true), 2)
    }

    fn from_handles(
        (runtime, driver): (*mut RuntimeContext, *mut DriverHandle),
        capacity: u32,
    ) -> Self {
        let rt = RuntimeContext::inner_arc(runtime).unwrap();
        let dr = DriverHandle::inner_arc(driver).unwrap();
        let container = rt
            .tokio
            .block_on(
                dr.inner
                    .resolve_container("testdb", "testcoll", OperationOptions::default()),
            )
            .unwrap();
        Self {
            runtime,
            driver,
            container: ContainerRefHandle::into_raw(container),
            queue: cosmos_cursor_queue_create(runtime, capacity),
            partition_key: Box::into_raw(Box::new(PartitionKeyHandle {
                inner: azure_data_cosmos_driver::models::PartitionKey::from("pk-0"),
            })),
        }
    }
}

#[test]
fn non_streaming_order_by_retains_all_rows_after_unsupported_checkpoint() {
    for page_size in [1, 2] {
        let fixture = Fixture::scripted();
        let mut request = fixture.request();
        let body = br#"{"query":"SELECT TOP 6 * FROM c ORDER BY c.rank"}"#;
        request.operation.body = body.as_ptr();
        request.operation.body_len = body.len();
        request.operation.max_item_count = page_size;
        let mut options = cosmos_operation_options_default();
        options.query_plan_mode = 2;
        options.binary_encoding_enabled = 1;
        request.operation.options = &options;
        let cursor = fixture.open(&request);
        let mut ranks = Vec::new();
        let mut unsupported = false;
        loop {
            let page = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
            // SAFETY: page is a live completion.
            if unsafe { (*page).result_kind } == 4 {
                cosmos_cursor_completion_free(page);
                break;
            }
            ranks.extend(
                documents(page)
                    .iter()
                    .map(|doc| doc["rank"].as_i64().unwrap()),
            );
            cosmos_cursor_completion_free(page);
            let checkpoint =
                fixture.receive(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
            // SAFETY: checkpoint is a live completion.
            let status = unsafe { (*checkpoint).common.status };
            if status != COSMOS_STATUS_SUCCESS {
                assert_eq!(status.0 & 0xffff, 20124);
                unsupported = true;
            }
            cosmos_cursor_completion_free(checkpoint);
        }
        assert_eq!(ranks, vec![0, 1, 2, 3, 4, 5]);
        assert!(unsupported);
        cosmos_cursor_free(cursor);
    }
}

#[test]
fn change_feed_checkpoint_before_next_preserves_start() {
    for mode in [1, 2] {
        for start in [1, 2, 3] {
            if mode == 2 && start != 2 {
                continue;
            }
            for logical in [false, true] {
                let fixture = Fixture::scripted();
                let mut request = fixture.request();
                request.operation.kind = 0;
                if logical {
                    request.operation.partition_key = fixture.partition_key;
                }
                request.change_feed_mode = mode;
                request.start_from = start;
                if start == 3 {
                    request.start_time = view(b"2023-11-14T00:00:00Z");
                }
                let cursor = fixture.open(&request);
                for supplied_start in [0, if start == 2 { 1 } else { 2 }] {
                    let checkpoint = fixture.receive(cosmos_cursor_checkpoint_submit(
                        cursor,
                        0,
                        ptr::null_mut(),
                    ));
                    // SAFETY: the borrowed checkpoint remains live through Open.
                    unsafe {
                        request.operation.continuation_token = (*checkpoint).checkpoint;
                    }
                    request.start_from = supplied_start;
                    request.start_time = Default::default();
                    let resumed = fixture.open(&request);
                    cosmos_cursor_completion_free(checkpoint);
                    let page =
                        fixture.receive(cosmos_cursor_next_submit(resumed, 0, ptr::null_mut()));
                    // SAFETY: the owned completion remains live until freed below.
                    unsafe {
                        assert_eq!((*page).common.status, COSMOS_STATUS_SUCCESS);
                        assert_eq!(
                            (*page).common.http_status_code,
                            if start == 2 && (mode == 1 || logical) {
                                304
                            } else {
                                200
                            }
                        );
                    }
                    cosmos_cursor_completion_free(page);
                    cosmos_cursor_free(resumed);
                }
                cosmos_cursor_free(cursor);
            }
        }
    }
}

#[test]
fn hierarchical_prefix_cursor_checkpoints_traverse_both_overlapping_ranges() {
    for (mode, key) in [
        (
            1,
            azure_data_cosmos_driver::models::PartitionKey::from("tenant"),
        ),
        (
            1,
            azure_data_cosmos_driver::models::PartitionKey::from(("tenant", "user")),
        ),
        (
            2,
            azure_data_cosmos_driver::models::PartitionKey::from("tenant"),
        ),
        (
            2,
            azure_data_cosmos_driver::models::PartitionKey::from(("tenant", "user")),
        ),
    ] {
        let fixture = Fixture::from_handles(fixture::scripted_hpk(true), 2);
        let key = Box::into_raw(Box::new(PartitionKeyHandle { inner: key }));
        let mut request = fixture.request();
        request.operation.kind = 0;
        request.operation.partition_key = key;
        request.change_feed_mode = mode;
        request.start_from = if mode == 2 { 2 } else { 1 };
        let mut cursor = fixture.open(&request);
        let mut ids = Vec::new();
        for poll in 0..5 {
            let checkpoint =
                fixture.receive(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
            // SAFETY: checkpoint stays live until the resumed cursor copies it.
            unsafe {
                request.operation.continuation_token = (*checkpoint).checkpoint;
            }
            request.start_from = if poll % 2 != 0 {
                0
            } else if mode == 2 {
                1
            } else {
                2
            };
            let resumed = fixture.open(&request);
            cosmos_cursor_completion_free(checkpoint);
            cosmos_cursor_free(cursor);
            cursor = resumed;
            let page = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
            ids.extend(documents(page).into_iter().map(|doc| {
                let item = if mode == 2 { &doc["current"] } else { &doc };
                item["id"].as_str().unwrap().to_owned()
            }));
            cosmos_cursor_completion_free(page);
        }
        ids.sort();
        assert_eq!(ids, ["0d0", "0d1", "1d0", "1d1"]);
        cosmos_cursor_free(cursor);
        cosmos_partition_key_free(key);
    }
}

#[test]
fn change_feed_idle_resume_envelopes_and_service_rejection() {
    for mode in [1, 2] {
        let fixture = Fixture::scripted();
        let mut request = fixture.request();
        request.operation.kind = 0;
        request.change_feed_mode = mode;
        request.start_from = 2;
        let cursor = fixture.open(&request);
        let mut saw_idle = false;
        let mut saw_items = false;
        for _ in 0..6 {
            let page = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
            // SAFETY: completion is owned and live.
            unsafe {
                assert_eq!((*page).result_kind, 2);
                assert_eq!((*page).common.status, COSMOS_STATUS_SUCCESS);
                if (*page).common.http_status_code == 304 {
                    saw_idle = true;
                } else {
                    let docs = documents(page);
                    assert_eq!(docs.len(), 2);
                    if mode == 2 {
                        assert_eq!(docs[0]["previous"]["rank"], -1);
                        assert_eq!(docs[1]["metadata"]["lsn"], 2);
                    } else {
                        assert_eq!(docs[0]["Documents"][0], "application-field");
                    }
                    saw_items = true;
                }
            }
            cosmos_cursor_completion_free(page);
        }
        assert!(saw_idle && saw_items);
        let checkpoint =
            fixture.receive(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
        // SAFETY: token view remains live throughout the Open call.
        unsafe {
            request.operation.continuation_token = (*checkpoint).checkpoint;
        }
        request.start_from = 0;
        let resumed = fixture.open(&request);
        cosmos_cursor_completion_free(checkpoint);
        cosmos_cursor_free(cursor);
        let page = fixture.receive(cosmos_cursor_next_submit(resumed, 0, ptr::null_mut()));
        // SAFETY: completion is live.
        unsafe {
            assert_eq!((*page).common.http_status_code, 304);
            assert_eq!((*page).result_kind, 2);
        }
        cosmos_cursor_completion_free(page);
        cosmos_cursor_free(resumed);
    }
    let fixture = Fixture::scripted();
    let mut request = fixture.request();
    request.operation.kind = 0;
    request.change_feed_mode = 2;
    request.start_from = 1;
    let cursor = fixture.open(&request);
    let page = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
    // SAFETY: completion is live. Well-formed unsupported starts reach the transport.
    unsafe {
        assert_eq!((*page).common.http_status_code, 400);
        assert_eq!((*page).common.is_from_wire, 1);
    }
    cosmos_cursor_completion_free(page);
    cosmos_cursor_free(cursor);
}

impl Fixture {
    fn request(&self) -> CosmosCursorRequest {
        let mut request = MaybeUninit::uninit();
        cosmos_cursor_request_init(request.as_mut_ptr());
        // SAFETY: initializer wrote the complete record.
        let mut request = unsafe { request.assume_init() };
        request.operation.kind = 17;
        request.operation.container = self.container;
        request.operation.max_item_count = 1;
        request
    }

    fn drive(&self, op: *mut OperationHandle) {
        assert!(!op.is_null());
        let rt = RuntimeContext::inner_arc(self.runtime).unwrap();
        rt.tokio.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                while cosmos_operation_handle_state(op)
                    == CosmosOperationHandleState::CosmosOperationHandleStateInFlight
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        });
    }

    fn receive(&self, op: *mut OperationHandle) -> *mut CosmosCursorCompletion {
        self.drive(op);
        let mut completion = ptr::null_mut();
        let mut count = 0;
        assert_eq!(
            cosmos_cursor_queue_wait(self.queue, &mut completion, 1, 0, &mut count),
            COSMOS_STATUS_SUCCESS
        );
        assert_eq!(count, 1);
        assert!(
            !completion.is_null(),
            "delivered completion must be non-null"
        );
        cosmos_operation_handle_free(op);
        completion
    }

    fn receive_owned(&self, op: *mut OperationHandle) -> OwnedCompletion {
        OwnedCompletion(
            NonNull::new(self.receive(op)).expect("delivered completion must be non-null"),
        )
    }

    fn open(&self, request: &CosmosCursorRequest) -> *mut CursorHandle {
        let mut error = COSMOS_STATUS_SUCCESS;
        let op = cosmos_cursor_open_submit(self.driver, request, self.queue, 123, &mut error);
        assert_eq!(error, COSMOS_STATUS_SUCCESS);
        let completion = self.receive(op);
        // SAFETY: completion is owned and live.
        unsafe {
            assert_eq!((*completion).common.status, COSMOS_STATUS_SUCCESS);
            assert_eq!((*completion).result_kind, 1);
        }
        let cursor = cosmos_cursor_completion_take_cursor(completion);
        assert!(!cursor.is_null());
        assert!(cosmos_cursor_completion_take_cursor(completion).is_null());
        cosmos_cursor_completion_free(completion);
        cursor
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        cosmos_completion_queue_free(self.queue);
        cosmos_container_ref_free(self.container);
        cosmos_partition_key_free(self.partition_key);
        cosmos_driver_free(self.driver);
        cosmos_runtime_free(self.runtime);
    }
}

fn documents(completion: *const CosmosCursorCompletion) -> Vec<serde_json::Value> {
    // SAFETY: all views are borrowed from a live completion.
    unsafe {
        let page = &*completion;
        assert_eq!(page.common.status, COSMOS_STATUS_SUCCESS);
        match page.body_kind {
            0 => Vec::new(),
            1 => {
                let json: serde_json::Value = serde_json::from_slice(std::slice::from_raw_parts(
                    page.common.body,
                    page.common.body_len,
                ))
                .unwrap();
                json["Documents"].as_array().unwrap().clone()
            }
            2 => {
                if page.items_len == 0 {
                    return Vec::new();
                }
                std::slice::from_raw_parts(page.items, page.items_len)
                    .iter()
                    .map(|item| {
                        serde_json::from_slice(std::slice::from_raw_parts(item.data, item.len))
                            .unwrap()
                    })
                    .collect()
            }
            kind => panic!("unexpected body kind {kind}"),
        }
    }
}

fn assert_reduced_query(
    query: &str,
    mut expected: Vec<serde_json::Value>,
    expected_requests: [u32; 2],
    retained_checkpoint_unsupported: bool,
) {
    for (page_size, requests) in [1, 2].into_iter().zip(expected_requests) {
        for binary in [1, 2] {
            let fixture = Fixture::scripted();
            let mut request = fixture.request();
            request.operation.partition_key = ptr::null_mut();
            let body = serde_json::to_vec(&serde_json::json!({"query":query})).unwrap();
            request.operation.body = body.as_ptr();
            request.operation.body_len = body.len();
            request.operation.max_item_count = page_size;
            let mut options = cosmos_operation_options_default();
            options.query_plan_mode = 2;
            options.binary_encoding_enabled = binary;
            options.binary_encoding_request_text_response = 2;
            request.operation.options = &options;
            let cursor = fixture.open(&request);
            let mut values = Vec::new();
            let mut retained = Vec::new();
            let mut charge = 0.0;
            let mut ended = false;
            let mut unsupported = false;
            if retained_checkpoint_unsupported {
                let checkpoint = fixture.receive_owned(cosmos_cursor_checkpoint_submit(
                    cursor,
                    0,
                    ptr::null_mut(),
                ));
                assert_eq!(checkpoint.common.status.0 & 0xffff, 20124, "{query}");
                unsupported = true;
            }
            for _ in 0..20 {
                let page =
                    fixture.receive_owned(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
                assert_eq!(page.common.status, COSMOS_STATUS_SUCCESS, "{query}");
                let common = &page.common;
                // SAFETY: all header entries are owned by this live completion.
                unsafe {
                    if common.headers_len > 0 {
                        for header in std::slice::from_raw_parts(common.headers, common.headers_len)
                        {
                            if header.id == CosmosHeaderId::CosmosHeaderIdRequestCharge {
                                assert_eq!(header.value.kind, CosmosValueKind::F64.0);
                                charge += header.value.payload.f64_value;
                            }
                        }
                    }
                }
                if page.result_kind == 4 {
                    ended = true;
                    break;
                }
                assert_eq!(page.result_kind, 2);
                values.extend(documents(page.as_ptr()));
                retained.push(page);
                let checkpoint = fixture.receive_owned(cosmos_cursor_checkpoint_submit(
                    cursor,
                    0,
                    ptr::null_mut(),
                ));
                let status = checkpoint.common.status;
                if retained_checkpoint_unsupported && values.len() < expected.len() {
                    assert_eq!(status.0 & 0xffff, 20124, "{query}");
                    unsupported = true;
                } else {
                    assert_eq!(status, COSMOS_STATUS_SUCCESS, "{query}");
                }
            }
            assert!(ended, "query did not drain: {query}");
            assert_eq!(unsupported, retained_checkpoint_unsupported);
            assert_eq!(charge, f64::from(requests) * 1.5, "{query}");
            let checkpoint =
                fixture.receive_owned(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
            assert_eq!(checkpoint.common.status, COSMOS_STATUS_SUCCESS);
            if !retained_checkpoint_unsupported {
                request.operation.continuation_token = checkpoint.checkpoint;
                let resumed = fixture.open(&request);
                let end =
                    fixture.receive_owned(cosmos_cursor_next_submit(resumed, 0, ptr::null_mut()));
                assert_eq!(end.common.status, COSMOS_STATUS_SUCCESS);
                assert_eq!(end.result_kind, 4);
                cosmos_cursor_free(resumed);
            }
            drop(checkpoint);
            cosmos_cursor_free(cursor);
            assert_eq!(
                retained
                    .iter()
                    .flat_map(|page| documents(page.as_ptr()))
                    .collect::<Vec<_>>(),
                values,
                "completion bodies must outlive the cursor"
            );
            drop(retained);
            values.sort_by_key(serde_json::Value::to_string);
            expected.sort_by_key(serde_json::Value::to_string);
            assert_eq!(
                values, expected,
                "{query}, page size {page_size}, binary {binary}"
            );
        }
    }
}

#[test]
fn cross_partition_aggregate_cursor_outputs_and_charges() {
    for (operator, expected) in [
        ("COUNT(1)", serde_json::json!(6)),
        ("SUM(c.amount)", serde_json::json!(180)),
        ("MIN(c.amount)", serde_json::json!(5)),
        ("MAX(c.amount)", serde_json::json!(100)),
        ("AVG(c.amount)", serde_json::json!(30)),
    ] {
        assert_reduced_query(
            &format!("SELECT VALUE {operator} FROM c"),
            vec![expected],
            [4, 2],
            true,
        );
    }
    assert_reduced_query(
        "SELECT COUNT(1) AS count, SUM(c.amount) AS total, MIN(c.amount) AS min, MAX(c.amount) AS max, AVG(c.amount) AS avg FROM c",
        vec![serde_json::json!({"count":6,"total":180,"min":5,"max":100,"avg":30})],
        [4, 2],
        true,
    );
    assert_reduced_query(
        "SELECT VALUE COUNT(1) FROM c WHERE false",
        vec![serde_json::json!(0)],
        [2, 2],
        true,
    );
}

#[test]
fn cross_partition_group_by_cursor_retains_groups_after_checkpoint_rejection() {
    assert_reduced_query(
        "SELECT c.category AS category, COUNT(1) AS count, SUM(c.amount) AS total, MIN(c.amount) AS min, MAX(c.amount) AS max, AVG(c.amount) AS avg FROM c GROUP BY c.category",
        vec![
            serde_json::json!({"category":"a","count":3,"total":60,"min":10,"max":30,"avg":20}),
            serde_json::json!({"category":"b","count":2,"total":20,"min":5,"max":15,"avg":10}),
            serde_json::json!({"category":"c","count":1,"total":100,"min":100,"max":100,"avg":100}),
        ],
        [5, 3],
        true,
    );
    assert_reduced_query(
        "SELECT c.category AS category, COUNT(1) AS count FROM c WHERE false GROUP BY c.category",
        vec![],
        [2, 2],
        true,
    );
}

#[test]
fn cross_partition_distinct_count_cursor_is_terminal_and_supports_checkpoints() {
    assert_reduced_query(
        "SELECT VALUE COUNT(1) FROM (SELECT DISTINCT VALUE c.category FROM c) AS t",
        vec![serde_json::json!(3)],
        [6, 4],
        false,
    );
    assert_reduced_query(
        "SELECT VALUE COUNT(1) FROM (SELECT DISTINCT VALUE c.category FROM c WHERE false) AS t",
        vec![serde_json::json!(0)],
        [2, 2],
        false,
    );
}

#[test]
fn populated_queries_page_checkpoint_and_wrapper_prefetch() {
    for page_size in [1, 2] {
        for query in [
            "SELECT * FROM c",
            "SELECT * FROM c ORDER BY c.rank",
            "SELECT DISTINCT TOP 6 VALUE c.group FROM c",
        ] {
            let fixture = Fixture::new(2);
            let mut request = fixture.request();
            let body = serde_json::to_vec(&serde_json::json!({"query": query})).unwrap();
            request.operation.body = body.as_ptr();
            request.operation.body_len = body.len();
            request.operation.max_item_count = page_size;
            let mut options = cosmos_operation_options_default();
            options.binary_encoding_request_text_response = 2;
            request.operation.options = &options;
            let cursor = fixture.open(&request);
            let mut values = Vec::new();
            let mut retained = Vec::new();
            let mut unsupported = false;
            loop {
                let op = cosmos_cursor_next_submit(cursor, 9, ptr::null_mut());
                let page = fixture.receive(op);
                // SAFETY: page is owned and live.
                let kind = unsafe { (*page).result_kind };
                if kind == 4 {
                    cosmos_cursor_completion_free(page);
                    break;
                }
                assert_eq!(kind, 2);
                values.extend(documents(page));
                retained.push(page);
                let checkpoint =
                    fixture.receive(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
                // SAFETY: checkpoint is owned and live.
                unsafe {
                    if (*checkpoint).common.status != COSMOS_STATUS_SUCCESS {
                        assert_eq!((*checkpoint).common.status.0 & 0xffff, 20124);
                        unsupported = true;
                    }
                }
                cosmos_cursor_completion_free(checkpoint);
            }
            for _ in 0..2 {
                let end = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
                // SAFETY: end is owned and live.
                unsafe {
                    assert_eq!((*end).result_kind, 4);
                }
                cosmos_cursor_completion_free(end);
            }
            cosmos_cursor_free(cursor);
            let reread: Vec<_> = retained.iter().flat_map(|page| documents(*page)).collect();
            assert_eq!(reread, values);
            for page in retained {
                cosmos_cursor_completion_free(page);
            }
            if query.contains("DISTINCT") {
                values.sort_by_key(|v| v.as_i64());
                assert_eq!(values, vec![0, 1, 2]);
                assert!(unsupported);
            } else {
                let mut ranks: Vec<_> =
                    values.iter().map(|v| v["rank"].as_i64().unwrap()).collect();
                if !query.contains("ORDER BY") {
                    ranks.sort();
                }
                assert_eq!(ranks, vec![0, 1, 2, 3, 4, 5]);
            }
        }
    }
}

#[test]
fn cross_partition_read_all_preserves_driver_rejection() {
    let fixture = Fixture::new(1);
    let mut request = fixture.request();
    request.operation.kind = 16;
    let completion = fixture.receive(cosmos_cursor_open_submit(
        fixture.driver,
        &request,
        fixture.queue,
        0,
        ptr::null_mut(),
    ));
    // SAFETY: completion is live and owned until freed below.
    unsafe {
        assert_eq!((*completion).common.status.0 >> 16, 400);
        assert_eq!((*completion).common.status.0 & 0xffff, 20112);
        assert!((*completion).cursor.is_null());
    }
    cosmos_cursor_completion_free(completion);
}

#[test]
fn admission_busy_shutdown_and_abandon_are_observable() {
    let mut fixture = Fixture::new(1);
    let mut request = fixture.request();
    request.operation.kind = 15;
    request.operation.partition_key = fixture.partition_key;
    let cursor = fixture.open(&request);
    let op = cosmos_cursor_next_submit(cursor, 0, ptr::null_mut());
    let mut status = COSMOS_STATUS_SUCCESS;
    assert!(cosmos_cursor_next_submit(cursor, 0, &mut status).is_null());
    assert_eq!(
        status,
        CosmosErrorCode::CosmosErrorCodeCursorBusy.as_status_code()
    );
    assert!(
        cosmos_cursor_open_submit(fixture.driver, &request, fixture.queue, 0, &mut status)
            .is_null()
    );
    assert_eq!(
        status,
        CosmosErrorCode::CosmosErrorCodeQueueFull.as_status_code()
    );
    fixture.drive(op);
    assert!(cosmos_cursor_checkpoint_submit(cursor, 0, &mut status).is_null());
    assert_eq!(
        status,
        CosmosErrorCode::CosmosErrorCodeCursorBusy.as_status_code()
    );
    cosmos_completion_queue_free(fixture.queue);
    fixture.queue = ptr::null_mut();
    assert_eq!(
        cosmos_operation_handle_status(op),
        CosmosErrorCode::CosmosErrorCodeDeliveryLost.as_status_code()
    );
    assert_eq!(
        cosmos_cursor_status(cursor),
        CosmosErrorCode::CosmosErrorCodeDeliveryLost.as_status_code()
    );
    cosmos_operation_handle_free(op);
    cosmos_cursor_free(cursor);

    let fixture = Fixture::new(1);
    let mut request = fixture.request();
    request.operation.kind = 15;
    request.operation.partition_key = fixture.partition_key;
    let cursor = fixture.open(&request);
    let op = cosmos_cursor_next_submit(cursor, 0, ptr::null_mut());
    cosmos_completion_queue_shutdown(fixture.queue);
    let page = fixture.receive(op);
    // SAFETY: completion is owned and live.
    unsafe {
        assert_eq!((*page).common.status, COSMOS_STATUS_SUCCESS);
        assert_eq!((*page).result_kind, 2);
    }
    assert_eq!(cosmos_cursor_status(cursor), COSMOS_STATUS_SUCCESS);
    cosmos_cursor_completion_free(page);
    cosmos_cursor_free(cursor);
}

#[test]
fn published_page_survives_cursor_free() {
    let fixture = Fixture::new(1);
    let mut request = fixture.request();
    request.operation.kind = 15;
    request.operation.partition_key = fixture.partition_key;
    let cursor = fixture.open(&request);
    let op = cosmos_cursor_next_submit(cursor, 7, ptr::null_mut());
    fixture.drive(op);
    cosmos_cursor_free(cursor);
    let page = fixture.receive(op);
    // SAFETY: page is owned and live even after cursor free.
    unsafe {
        assert_eq!((*page).common.status, COSMOS_STATUS_SUCCESS);
        assert_eq!((*page).result_kind, 2);
    }
    cosmos_cursor_completion_free(page);
}

#[test]
fn page_and_error_diagnostics_live_until_completion_free() {
    for failed in [false, true] {
        let gate = Arc::new(fixture::Gate::default());
        let fixture = Fixture::from_handles(fixture::scripted_gated(true, Some(gate.clone())), 1);
        let mut request = fixture.request();
        request.operation.kind = 15;
        request.operation.partition_key = fixture.partition_key;
        let cursor = fixture.open(&request);
        gate.failure
            .store(if failed { 2 } else { 0 }, Ordering::Release);
        gate.release.notify_one();
        let op = cosmos_cursor_next_submit(cursor, 0, ptr::null_mut());
        fixture.drive(op);
        let weak = {
            let queue = CompletionQueue::inner_arc(fixture.queue).unwrap();
            let state = queue.cursor.as_ref().unwrap().inner.lock().unwrap();
            let diagnostics = match &state.deliveries.front().unwrap().result {
                Ok(ResultData::Page(page)) => page.diagnostics(),
                Err(error) => error.diagnostics().unwrap(),
                _ => panic!("expected page or error diagnostics"),
            };
            Arc::downgrade(&diagnostics)
        };
        let page = fixture.receive(op);
        // SAFETY: the page owns this borrowed handle until completion free.
        let diagnostics = unsafe { (*page).common.diagnostics };
        assert!(!diagnostics.is_null());
        let mut json = ptr::null();
        let mut len = 0;
        assert_eq!(
            cosmos_diagnostics_to_json(
                diagnostics,
                CosmosDiagnosticsVerbosity::DETAILED,
                &mut json,
                &mut len,
            ),
            COSMOS_STATUS_SUCCESS
        );
        // SAFETY: JSON bytes are borrowed from the live completion.
        let rendered = unsafe { std::slice::from_raw_parts(json, len) }.to_vec();
        if !failed {
            gate.release.notify_one();
            let next = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
            cosmos_cursor_completion_free(next);
        }
        cosmos_cursor_free(cursor);
        drop(fixture);
        assert!(weak.upgrade().is_some());
        assert!(cosmos_diagnostics_is_completed(diagnostics));
        assert_eq!(cosmos_diagnostics_is_failure(diagnostics), failed);
        assert_eq!(cosmos_diagnostics_request_count(diagnostics), 1);
        // SAFETY: the original completion still owns the rendered bytes.
        assert_eq!(unsafe { std::slice::from_raw_parts(json, len) }, rendered);
        cosmos_cursor_completion_free(page);
        assert!(weak.upgrade().is_none());
    }
}

#[test]
fn versions_kinds_and_queue_format_fail_before_execution() {
    let fixture = Fixture::new(1);
    let mut request = fixture.request();
    for version in [0, 1, 3] {
        request.abi_version = version;
        // SAFETY: full initialized request.
        assert!(unsafe { build_cursor_request(&request) }.is_err());
    }
    request.abi_version = 2;
    request.struct_size_bytes = 8;
    // SAFETY: full allocation with deliberately short declared prefix.
    assert!(unsafe { build_cursor_request(&request) }.is_err());
    request.struct_size_bytes = std::mem::size_of::<CosmosCursorRequest>() as u32;
    for kind in [0, 1, 18, 99, -1] {
        request.operation.kind = kind;
        // SAFETY: full initialized request.
        assert!(unsafe { build_cursor_request(&request) }.is_err());
    }
    request.operation.kind = 15;
    request.operation.partition_key = fixture.partition_key;
    let legacy = cosmos_completion_queue_create(fixture.runtime, ptr::null());
    let mut status = COSMOS_STATUS_SUCCESS;
    assert!(cosmos_cursor_open_submit(fixture.driver, &request, legacy, 0, &mut status).is_null());
    assert_eq!(
        status,
        CosmosErrorCode::CosmosErrorCodeQueueFormat.as_status_code()
    );
    let mut out = ptr::null_mut();
    let mut count = 99;
    assert_eq!(
        cosmos_cursor_queue_wait(legacy, &mut out, 1, 0, &mut count),
        status
    );
    assert_eq!(count, 0);
    cosmos_completion_queue_free(legacy);
    let cursor = fixture.open(&request);
    let op = cosmos_cursor_next_submit(cursor, 0, ptr::null_mut());
    fixture.drive(op);
    let mut legacy_out = MaybeUninit::<CosmosCompletion>::uninit();
    assert_eq!(
        cosmos_completion_queue_wait(fixture.queue, legacy_out.as_mut_ptr(), 1, 0),
        0
    );
    let page = fixture.receive(op);
    cosmos_cursor_completion_free(page);
    cosmos_cursor_free(cursor);
}

#[test]
fn change_feed_start_validation_preserves_well_formed_avad_starts() {
    let fixture = Fixture::new(1);
    let mut request = fixture.request();
    request.operation.kind = 0;
    request.change_feed_mode = 2;
    // SAFETY: full initialized request; missing fresh start is invalid.
    assert!(unsafe { build_cursor_request(&request) }.is_err());
    for start in [1, 2] {
        request.start_from = start;
        // SAFETY: full initialized request.
        assert!(unsafe { build_cursor_request(&request) }.is_ok());
    }
    request.start_from = 3;
    request.start_time = view(b"2026-09-18T12:00:00Z");
    // SAFETY: full initialized request with valid UTF-8.
    assert!(unsafe { build_cursor_request(&request) }.is_ok());
    request.start_time = view(b"2026-13-99T25:00:00Z");
    // SAFETY: full initialized request; malformed date is rejected.
    assert!(unsafe { build_cursor_request(&request) }.is_err());
    request.start_from = 2;
    request.start_time = view(b"2026-09-18T12:00:00Z");
    // SAFETY: full initialized request; time with Now is rejected.
    assert!(unsafe { build_cursor_request(&request) }.is_err());
}

#[test]
fn concurrent_admission_has_one_winner_and_preserves_capacity() {
    let fixture = Fixture::new(1);
    let mut request = fixture.request();
    request.operation.kind = 15;
    request.operation.partition_key = fixture.partition_key;
    let cursor = fixture.open(&request);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
    let workers: Vec<_> = [false, true]
        .into_iter()
        .map(|checkpoint| {
            let barrier = barrier.clone();
            let cursor = cursor as usize;
            std::thread::spawn(move || {
                barrier.wait();
                let mut status = COSMOS_STATUS_SUCCESS;
                let op = if checkpoint {
                    cosmos_cursor_checkpoint_submit(cursor as *const CursorHandle, 0, &mut status)
                } else {
                    cosmos_cursor_next_submit(cursor as *const CursorHandle, 0, &mut status)
                };
                (op as usize, status)
            })
        })
        .collect();
    barrier.wait();
    let outcomes: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(outcomes.iter().filter(|(op, _)| *op != 0).count(), 1);
    assert_eq!(
        outcomes.iter().find(|(op, _)| *op == 0).unwrap().1,
        CosmosErrorCode::CosmosErrorCodeCursorBusy.as_status_code()
    );
    let op = outcomes.iter().find(|(op, _)| *op != 0).unwrap().0 as *mut OperationHandle;
    let completion = fixture.receive(op);
    cosmos_cursor_completion_free(completion);
    let next = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
    cosmos_cursor_completion_free(next);
    cosmos_cursor_free(cursor);
}

#[test]
fn binary_items_survive_cursor_release() {
    binary_item_pages_survive_release(false);
}

#[test]
fn referenced_binary_items_survive_cursor_release() {
    binary_item_pages_survive_release(true);
}

fn binary_item_pages_survive_release(scripted: bool) {
    let fixture = if scripted {
        Fixture::scripted()
    } else {
        Fixture::new(2)
    };
    let mut request = fixture.request();
    let body: &[u8] = if scripted {
        br#"{"query":"SELECT TOP 6 * FROM c ORDER BY c.rank"}"#
    } else {
        br#"{"query":"SELECT * FROM c ORDER BY c.rank"}"#
    };
    request.operation.body = body.as_ptr();
    request.operation.body_len = body.len();
    request.operation.max_item_count = 2;
    let mut options = cosmos_operation_options_default();
    options.binary_encoding_enabled = 2;
    options.query_plan_mode = if scripted { 2 } else { 0 };
    request.operation.options = &options;
    let cursor = fixture.open(&request);
    let mut pages = Vec::new();
    let mut source_snapshots = Vec::new();
    loop {
        let page = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
        // SAFETY: page is a live, owned completion.
        unsafe {
            assert_eq!((*page).common.status, COSMOS_STATUS_SUCCESS);
            if (*page).result_kind == 4 {
                cosmos_cursor_completion_free(page);
                break;
            }
            assert_eq!((*page).body_kind, 2);
            assert!((*page).items_len <= 2);
            assert!((*page).common.body.is_null());
            assert_eq!((*page).common.body_len, 0);
            let mut snapshots = Vec::new();
            for item in std::slice::from_raw_parts((*page).items, (*page).items_len) {
                snapshots.push((
                    item.data,
                    std::slice::from_raw_parts(item.data, item.len).to_vec(),
                ));
            }
            source_snapshots.push(snapshots);
        }
        pages.push(page);
    }
    cosmos_cursor_free(cursor);
    let mut ranks = Vec::new();
    assert_eq!(pages.len(), source_snapshots.len());
    for (page, snapshots) in pages.into_iter().zip(source_snapshots) {
        // SAFETY: each page owns its item views independently of the freed cursor.
        unsafe {
            if (*page).items_len > 0 {
                for (index, item) in std::slice::from_raw_parts((*page).items, (*page).items_len)
                    .iter()
                    .enumerate()
                {
                    let bytes = std::slice::from_raw_parts(item.data, item.len);
                    assert_eq!(bytes.first(), Some(&0x80));
                    let value: serde_json::Value =
                        azure_data_cosmos_driver::binary_json::from_slice(bytes).unwrap();
                    let (original_source, snapshot) = &snapshots[index];
                    assert_eq!(bytes.as_ptr(), *original_source);
                    assert_eq!(bytes, snapshot);
                    if scripted {
                        assert_eq!(value["shared"], "reference outside every document");
                    }
                    ranks.push(value["rank"].as_i64().unwrap());
                }
            }
        }
        cosmos_cursor_completion_free(page);
    }
    assert_eq!(ranks, vec![0, 1, 2, 3, 4, 5]);
}

#[test]
fn legacy_feeds_report_checkpoint_or_representation_errors() {
    for singleton in [false, true] {
        for (binary, query, expected) in [
            (false, "SELECT DISTINCT TOP 6 VALUE c.group FROM c", 20124),
            (
                false,
                "SELECT * FROM c ORDER BY c.rank",
                CosmosErrorCode::CosmosErrorCodeRepresentationUnsupported
                    .as_status_code()
                    .0
                    & 0xffff,
            ),
            (
                true,
                "SELECT * FROM c ORDER BY c.rank",
                CosmosErrorCode::CosmosErrorCodeRepresentationUnsupported
                    .as_status_code()
                    .0
                    & 0xffff,
            ),
        ] {
            let fixture = Fixture::new(1);
            let legacy = cosmos_completion_queue_create(fixture.runtime, ptr::null());
            let mut request = fixture.request();
            let body = serde_json::to_vec(&serde_json::json!({"query":query})).unwrap();
            request.operation.body = body.as_ptr();
            request.operation.body_len = body.len();
            let mut options = cosmos_operation_options_default();
            options.binary_encoding_enabled = if binary { 2 } else { 1 };
            request.operation.options = &options;
            let submit = if singleton {
                crate::submit::cosmos_submit_singleton_operation
            } else {
                crate::submit::cosmos_submit_operation
            };
            let op = submit(
                fixture.driver,
                &request.operation,
                legacy,
                0,
                ptr::null_mut(),
            );
            fixture.drive(op);
            let mut completion = MaybeUninit::<CosmosCompletion>::uninit();
            assert_eq!(
                cosmos_completion_queue_wait(legacy, completion.as_mut_ptr(), 1, 0),
                1
            );
            // SAFETY: exactly one completion was written above.
            let mut completion = unsafe { completion.assume_init() };
            assert_eq!(completion.status.0 & 0xffff, expected);
            assert_eq!(cosmos_operation_handle_status(op), completion.status);
            crate::completion::cosmos_completion_queue_free_completions(&mut completion, 1);
            cosmos_operation_handle_free(op);
            cosmos_completion_queue_free(legacy);
        }
    }
}

#[test]
fn change_feed_time_and_beginning_execute_and_mode_mismatch_is_rejected() {
    let fixture = Fixture::scripted();
    for start in [1, 3] {
        let mut request = fixture.request();
        request.operation.kind = 0;
        request.change_feed_mode = 1;
        request.start_from = start;
        if start == 3 {
            request.start_time = view(b"2026-09-18T12:00:00Z");
        }
        let cursor = fixture.open(&request);
        let page = fixture.receive(cosmos_cursor_next_submit(cursor, 0, ptr::null_mut()));
        assert_eq!(documents(page).len(), 2);
        cosmos_cursor_completion_free(page);
        let checkpoint =
            fixture.receive(cosmos_cursor_checkpoint_submit(cursor, 0, ptr::null_mut()));
        // SAFETY: the counted token stays valid until the new Open copies it.
        unsafe {
            assert_eq!((*checkpoint).common.status, COSMOS_STATUS_SUCCESS);
            request.operation.continuation_token = (*checkpoint).checkpoint;
        }
        request.change_feed_mode = 2;
        request.start_from = 0;
        request.start_time = crate::string::CosmosStringView::default();
        let opened = fixture.receive(cosmos_cursor_open_submit(
            fixture.driver,
            &request,
            fixture.queue,
            0,
            ptr::null_mut(),
        ));
        // SAFETY: the failed open completion is owned and live.
        unsafe {
            assert_ne!((*opened).common.status, COSMOS_STATUS_SUCCESS);
            assert!((*opened).cursor.is_null());
        }
        cosmos_cursor_completion_free(opened);
        cosmos_cursor_completion_free(checkpoint);
        cosmos_cursor_free(cursor);
    }
}

#[test]
fn panic_error_and_timeout_during_io_are_terminal() {
    for failure in [1, 2, 3] {
        let gate = std::sync::Arc::new(fixture::Gate::default());
        let fixture = Fixture::from_handles(fixture::scripted_gated(true, Some(gate.clone())), 1);
        let mut request = fixture.request();
        request.operation.kind = 15;
        request.operation.partition_key = fixture.partition_key;
        let mut options = cosmos_operation_options_default();
        options.end_to_end_timeout_ms = 1_000;
        request.operation.options = &options;
        let cursor = fixture.open(&request);
        let op = cosmos_cursor_next_submit(cursor, 0, ptr::null_mut());
        let rt = RuntimeContext::inner_arc(fixture.runtime).unwrap();
        rt.tokio.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
                .await
                .unwrap();
        });
        if failure == 3 {
            rt.tokio.block_on(async {
                tokio::time::pause();
                tokio::time::advance(Duration::from_secs(2)).await;
            });
        } else {
            gate.failure
                .store(failure, std::sync::atomic::Ordering::Release);
            gate.release.notify_one();
        }
        fixture.drive(op);
        let terminal = cosmos_operation_handle_status(op);
        let completion = fixture.receive(op);
        assert_ne!(terminal, COSMOS_STATUS_SUCCESS);
        assert_eq!(cosmos_cursor_status(cursor), terminal);
        // SAFETY: completion remains owned and live.
        unsafe {
            assert_eq!((*completion).common.status, terminal);
            assert_eq!((*completion).result_kind, 0);
            if failure == 3 {
                assert_eq!(terminal.0 >> 16, 408);
                assert!(!(*completion).common.diagnostics.is_null());
            }
        }
        let mut status = COSMOS_STATUS_SUCCESS;
        assert!(cosmos_cursor_next_submit(cursor, 0, &mut status).is_null());
        assert_eq!(
            status,
            CosmosErrorCode::CosmosErrorCodeCursorClosed.as_status_code()
        );
        cosmos_cursor_completion_free(completion);
        cosmos_cursor_free(cursor);
    }
}

#[test]
fn abandon_during_io_and_free_during_io_retain_task_owners() {
    for abandon in [false, true] {
        let gate = std::sync::Arc::new(fixture::Gate::default());
        let mut fixture =
            Fixture::from_handles(fixture::scripted_gated(true, Some(gate.clone())), 1);
        let mut request = fixture.request();
        request.operation.kind = 15;
        request.operation.partition_key = fixture.partition_key;
        let cursor = fixture.open(&request);
        let op = cosmos_cursor_next_submit(cursor, 0, ptr::null_mut());
        let rt = RuntimeContext::inner_arc(fixture.runtime).unwrap();
        rt.tokio.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), gate.entered.notified())
                .await
                .unwrap();
        });
        cosmos_cursor_free(cursor);
        if abandon {
            cosmos_completion_queue_free(fixture.queue);
            fixture.queue = ptr::null_mut();
        } else {
            cosmos_completion_queue_shutdown(fixture.queue);
        }
        gate.release.notify_one();
        if abandon {
            fixture.drive(op);
            assert_eq!(
                cosmos_operation_handle_status(op),
                CosmosErrorCode::CosmosErrorCodeDeliveryLost.as_status_code()
            );
            cosmos_operation_handle_free(op);
        } else {
            let page = fixture.receive(op);
            // SAFETY: completion outlives the freed cursor and the shutdown request.
            unsafe {
                assert_eq!((*page).result_kind, 2);
                assert_eq!((*page).common.status, COSMOS_STATUS_SUCCESS);
            }
            cosmos_cursor_completion_free(page);
        }
    }
}
