// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

use super::{
    cosmos_cfp_diagnostics_copy_failure, cosmos_cfp_diagnostics_copy_names,
    cosmos_cfp_diagnostics_failure_count, cosmos_cfp_diagnostics_phase_is_known,
    cosmos_cfp_diagnostics_reader_free, cosmos_cfp_diagnostics_snapshot,
    cosmos_cfp_diagnostics_snapshot_free, cosmos_diagnostics_processor_reader, status,
    CosmosCfpFailure, CosmosDiagnostics, COSMOS_STATUS_SUCCESS,
};
use azure_core::http::StatusCode;
use azure_data_cosmos_driver::{
    change_feed::processor::{
        cancellation::RunCancellation, diagnostics::ChangeFeedProcessorPhase as P,
    },
    diagnostics::DiagnosticsContext,
    models::ActivityId,
    CosmosError, CosmosStatus,
};
use std::{ptr, sync::Arc};

#[tokio::test]
async fn native_copies_outlive_borrowed_diagnostics_and_export_complete_text_with_capacity_checks()
{
    let run = RunCancellation::default();
    let name = "identity-\u{2603}".repeat(400);
    let reader = run.initialize_diagnostics(&name, "worker");
    let mut request = None;
    let result = run
        .observe_lifecycle(P::Initialization, async {
            request = Some(DiagnosticsContext::for_testing(ActivityId::new_uuid()));
            Err::<(), _>(
                CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::Forbidden))
                    .with_message("AccountKey=secret;body=private;token=c2.private")
                    .build(),
            )
        })
        .await;
    assert!(result.is_err());
    let expected = reader.driver_snapshot().unwrap();
    let expected_failure = expected.failures()[0].clone();
    reader
        .record_adapter_failure(P::ApplicationCallback, "peer-lease", &result.unwrap_err())
        .unwrap();
    let diagnostics = CosmosDiagnostics::new(Arc::new(request.unwrap()));
    let mut handle = ptr::null_mut();
    assert_eq!(
        cosmos_diagnostics_processor_reader(&diagnostics, &mut handle),
        COSMOS_STATUS_SUCCESS
    );
    let mut snapshot = ptr::null_mut();
    assert_eq!(
        cosmos_cfp_diagnostics_snapshot(handle, &mut snapshot),
        COSMOS_STATUS_SUCCESS
    );
    drop(diagnostics);
    cosmos_cfp_diagnostics_reader_free(handle);
    drop(reader);
    drop(run);
    let mut count = 0;
    assert_eq!(
        cosmos_cfp_diagnostics_failure_count(snapshot, &mut count),
        COSMOS_STATUS_SUCCESS
    );
    assert_eq!(count, 1, "native copy exports only driver-owned records");
    let (mut workload_len, mut worker_len) = (0, 0);
    assert_eq!(
        cosmos_cfp_diagnostics_copy_names(
            snapshot,
            ptr::null_mut(),
            0,
            &mut workload_len,
            &mut worker_len
        ),
        status(413)
    );
    let mut names = vec![0; workload_len + worker_len];
    assert_eq!(
        cosmos_cfp_diagnostics_copy_names(
            snapshot,
            names.as_mut_ptr(),
            names.len(),
            &mut workload_len,
            &mut worker_len
        ),
        COSMOS_STATUS_SUCCESS
    );
    assert_eq!(std::str::from_utf8(&names[..workload_len]).unwrap(), name);
    let mut record = CosmosCfpFailure {
        phase: u32::MAX,
        observed_at_seconds: 0,
        observed_at_nanoseconds: 0,
        has_lease_token: true,
        lease_token_len: 99,
        message_len: 99,
    };
    let mut required = 0;
    assert_eq!(
        cosmos_cfp_diagnostics_copy_failure(
            snapshot,
            0,
            &mut record,
            ptr::null_mut(),
            0,
            &mut required
        ),
        status(413)
    );
    assert_eq!(record.phase, u32::MAX);
    let mut bytes = vec![0xab; required];
    assert_eq!(
        cosmos_cfp_diagnostics_copy_failure(
            snapshot,
            0,
            &mut record,
            bytes.as_mut_ptr(),
            required - 1,
            &mut required
        ),
        status(413)
    );
    assert!(bytes.iter().all(|byte| *byte == 0xab));
    assert_eq!(
        cosmos_cfp_diagnostics_copy_failure(
            snapshot,
            0,
            &mut record,
            bytes.as_mut_ptr(),
            bytes.len(),
            &mut required
        ),
        COSMOS_STATUS_SUCCESS
    );
    assert_eq!(record.phase, P::Initialization as u32);
    assert!(!record.has_lease_token);
    assert_eq!(record.lease_token_len, 0);
    assert_eq!(
        record.observed_at_seconds,
        expected_failure.observed_at().unix_timestamp()
    );
    assert_eq!(
        record.observed_at_nanoseconds,
        expected_failure.observed_at().nanosecond()
    );
    let text = std::str::from_utf8(&bytes).unwrap();
    assert_eq!(text, expected_failure.message());
    assert!(text.contains("Initialization failed"));
    assert!(text.contains("403"));
    for secret in ["secret", "private", "c2."] {
        assert!(!text.contains(secret));
    }
    assert_eq!(
        cosmos_cfp_diagnostics_copy_failure(
            snapshot,
            1,
            &mut record,
            bytes.as_mut_ptr(),
            bytes.len(),
            &mut required
        ),
        status(416)
    );
    assert!(!cosmos_cfp_diagnostics_phase_is_known(u32::MAX));
    assert!(!cosmos_cfp_diagnostics_phase_is_known(0));
    assert!(cosmos_cfp_diagnostics_phase_is_known(record.phase));
    cosmos_cfp_diagnostics_snapshot_free(snapshot);
}

#[test]
fn native_missing_run_invalid_arguments_and_empty_snapshot_are_distinct() {
    let diagnostics = CosmosDiagnostics::new(Arc::new(DiagnosticsContext::for_testing(
        ActivityId::new_uuid(),
    )));
    let mut reader = ptr::null_mut();
    assert_eq!(
        cosmos_diagnostics_processor_reader(&diagnostics, &mut reader),
        status(404)
    );
    assert!(reader.is_null());
    assert_eq!(
        cosmos_diagnostics_processor_reader(ptr::null(), &mut reader),
        status(400)
    );
    assert_eq!(
        cosmos_cfp_diagnostics_snapshot(ptr::null(), ptr::null_mut()),
        status(400)
    );
    let run = RunCancellation::default();
    let reader = Box::into_raw(Box::new(super::CosmosCfpDiagnosticsReader(
        run.initialize_diagnostics("work", "worker"),
    )));
    let mut snapshot = ptr::null_mut();
    assert_eq!(
        cosmos_cfp_diagnostics_snapshot(reader, &mut snapshot),
        COSMOS_STATUS_SUCCESS
    );
    let mut count = usize::MAX;
    assert_eq!(
        cosmos_cfp_diagnostics_failure_count(snapshot, &mut count),
        COSMOS_STATUS_SUCCESS
    );
    assert_eq!(count, 0);
    cosmos_cfp_diagnostics_reader_free(reader);
    cosmos_cfp_diagnostics_snapshot_free(snapshot);
}
