// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Owned run readers and copied driver-only phase records. This does not start
//! a native processor or combine host-owned callback/deserialization failures.

// cspell:ignore nonoverlapping

use super::CosmosDiagnostics;
#[cfg(test)]
mod tests;
use crate::error::{CosmosStatusCode, COSMOS_STATUS_SUCCESS};
use azure_data_cosmos_driver::change_feed::processor::diagnostics::{
    ChangeFeedProcessorDiagnostics, ChangeFeedProcessorDiagnosticsSnapshot,
    ChangeFeedProcessorPhase,
};

/// Owned run reader, independent of a borrowed batch completion.
///
/// Release exactly once with [`cosmos_cfp_diagnostics_reader_free`].
pub struct CosmosCfpDiagnosticsReader(ChangeFeedProcessorDiagnostics);

/// Owned copy of driver phase records, independent of reader and completion lifetimes.
///
/// A host must combine this with its own adapter records for the same run.
/// Release exactly once with [`cosmos_cfp_diagnostics_snapshot_free`].
pub struct CosmosCfpDiagnosticsSnapshot(ChangeFeedProcessorDiagnosticsSnapshot);

/// Scalar metadata for one copied failure. Text is UTF-8 without a terminator.
#[repr(C)]
pub struct CosmosCfpFailure {
    /// Stable phase code; use [`cosmos_cfp_diagnostics_phase_is_known`] before decoding.
    pub phase: u32,
    /// UTC observation time, Unix seconds.
    pub observed_at_seconds: i64,
    /// Nanoseconds within that second.
    pub observed_at_nanoseconds: u32,
    /// Whether the record is lease-scoped.
    pub has_lease_token: bool,
    /// Bytes of lease text at the beginning of the caller's buffer.
    pub lease_token_len: usize,
    /// Bytes of message text immediately after lease text.
    pub message_len: usize,
}

fn status(http: i32) -> CosmosStatusCode {
    CosmosStatusCode(http << 16)
}

/// Obtains an owned reader before freeing the completion that owns `diagnostics`.
///
/// Returns 404 for no associated run, 400 for null arguments, and success with
/// a non-null owned reader otherwise. The borrowed diagnostics pointer must
/// remain valid for this call. This never extends the completion's lifetime.
#[no_mangle]
pub extern "C" fn cosmos_diagnostics_processor_reader(
    diagnostics: *const CosmosDiagnostics,
    out_reader: *mut *mut CosmosCfpDiagnosticsReader,
) -> CosmosStatusCode {
    if out_reader.is_null() {
        return status(400);
    }
    // SAFETY: caller provides a writable output and a live borrowed diagnostics handle.
    unsafe {
        *out_reader = std::ptr::null_mut();
        let Some(diagnostics) = diagnostics.as_ref() else {
            return status(400);
        };
        let Some(reader) = diagnostics.inner.change_feed_processor_diagnostics() else {
            return status(404);
        };
        *out_reader = Box::into_raw(Box::new(CosmosCfpDiagnosticsReader(reader)));
    }
    COSMOS_STATUS_SUCCESS
}

/// Copies the reader's current driver-owned records with no network or lease I/O.
///
/// Returns 400 for null arguments, 500 for an unavailable required diagnostic
/// store, or success with an owned snapshot (including when there are no failures).
#[no_mangle]
pub extern "C" fn cosmos_cfp_diagnostics_snapshot(
    reader: *const CosmosCfpDiagnosticsReader,
    out_snapshot: *mut *mut CosmosCfpDiagnosticsSnapshot,
) -> CosmosStatusCode {
    if out_snapshot.is_null() {
        return status(400);
    }
    // SAFETY: caller supplies live reader and writable output storage.
    unsafe {
        *out_snapshot = std::ptr::null_mut();
        let Some(reader) = reader.as_ref() else {
            return status(400);
        };
        match reader.0.driver_snapshot() {
            Ok(snapshot) => {
                *out_snapshot = Box::into_raw(Box::new(CosmosCfpDiagnosticsSnapshot(snapshot)))
            }
            Err(_) => return status(500),
        }
    }
    COSMOS_STATUS_SUCCESS
}

/// Copies workload then worker UTF-8 bytes into caller storage, without terminators.
///
/// Both length outputs are required and report complete lengths even on 413
/// (insufficient capacity). On 413 the buffer is untouched. A null buffer is
/// allowed only for a zero-capacity sizing query; 400 denotes invalid arguments.
/// The snapshot and all writable pointers must be live and must not overlap.
#[no_mangle]
pub extern "C" fn cosmos_cfp_diagnostics_copy_names(
    snapshot: *const CosmosCfpDiagnosticsSnapshot,
    buffer: *mut u8,
    capacity: usize,
    workload_len: *mut usize,
    worker_len: *mut usize,
) -> CosmosStatusCode {
    if snapshot.is_null()
        || workload_len.is_null()
        || worker_len.is_null()
        || (buffer.is_null() && capacity != 0)
    {
        return status(400);
    }
    // SAFETY: all pointers are caller-owned, valid and disjoint for their advertised sizes.
    unsafe {
        let snapshot = &(*snapshot).0;
        let workload = snapshot.workload_name().as_bytes();
        let worker = snapshot.worker_name().as_bytes();
        *workload_len = workload.len();
        *worker_len = worker.len();
        copy_text(buffer, capacity, workload, worker)
    }
}

/// Returns the number of populated driver phase records.
///
/// Returns 400 for null arguments; success with zero means an empty snapshot.
#[no_mangle]
pub extern "C" fn cosmos_cfp_diagnostics_failure_count(
    snapshot: *const CosmosCfpDiagnosticsSnapshot,
    out_count: *mut usize,
) -> CosmosStatusCode {
    if snapshot.is_null() || out_count.is_null() {
        return status(400);
    }
    // SAFETY: live snapshot and disjoint writable output.
    unsafe {
        *out_count = (*snapshot).0.failures().len();
    }
    COSMOS_STATUS_SUCCESS
}

/// Copies one failure's scalar fields and lease/message text, without truncation.
///
/// `required` receives the complete buffer size. A sizing query uses null buffer
/// and zero capacity. On 413 neither `record` nor the buffer is modified.
/// Returns 400 for invalid pointers, 416 for an invalid index, and success for a
/// complete record only. Pointers must be live, disjoint, and sized as declared.
#[no_mangle]
pub extern "C" fn cosmos_cfp_diagnostics_copy_failure(
    snapshot: *const CosmosCfpDiagnosticsSnapshot,
    index: usize,
    record: *mut CosmosCfpFailure,
    buffer: *mut u8,
    capacity: usize,
    required: *mut usize,
) -> CosmosStatusCode {
    if snapshot.is_null()
        || record.is_null()
        || required.is_null()
        || (buffer.is_null() && capacity != 0)
    {
        return status(400);
    }
    // SAFETY: live snapshot; writable, disjoint outputs and buffer.
    unsafe {
        let Some(failure) = (*snapshot).0.failures().get(index) else {
            *required = 0;
            return status(416);
        };
        let lease = failure.lease_token().unwrap_or("").as_bytes();
        let message = failure.message().as_bytes();
        let Some(size) = lease.len().checked_add(message.len()) else {
            return status(500);
        };
        *required = size;
        let copied = copy_text(buffer, capacity, lease, message);
        if copied != COSMOS_STATUS_SUCCESS {
            return copied;
        }
        std::ptr::write(
            record,
            CosmosCfpFailure {
                phase: failure.phase() as u32,
                observed_at_seconds: failure.observed_at().unix_timestamp(),
                observed_at_nanoseconds: failure.observed_at().nanosecond(),
                has_lease_token: failure.lease_token().is_some(),
                lease_token_len: lease.len(),
                message_len: message.len(),
            },
        );
    }
    COSMOS_STATUS_SUCCESS
}

unsafe fn copy_text(
    buffer: *mut u8,
    capacity: usize,
    first: &[u8],
    second: &[u8],
) -> CosmosStatusCode {
    let Some(required) = first.len().checked_add(second.len()) else {
        return status(500);
    };
    if capacity < required {
        return status(413);
    }
    if required == 0 {
        return COSMOS_STATUS_SUCCESS;
    }
    if buffer.is_null() {
        return status(400);
    }
    // SAFETY: caller validated capacity and disjoint writable storage.
    unsafe {
        std::ptr::copy_nonoverlapping(first.as_ptr(), buffer, first.len());
        std::ptr::copy_nonoverlapping(second.as_ptr(), buffer.add(first.len()), second.len());
    }
    COSMOS_STATUS_SUCCESS
}

/// Returns whether a phase code can be decoded by this library version.
#[no_mangle]
pub extern "C" fn cosmos_cfp_diagnostics_phase_is_known(code: u32) -> bool {
    ChangeFeedProcessorPhase::try_from(code).is_ok()
}

/// Frees a library-owned reader once; null is a no-op.
#[no_mangle]
pub extern "C" fn cosmos_cfp_diagnostics_reader_free(reader: *mut CosmosCfpDiagnosticsReader) {
    if !reader.is_null() {
        // SAFETY: pointer was returned by this library and is not concurrently used.
        unsafe {
            drop(Box::from_raw(reader));
        }
    }
}
/// Frees a library-owned snapshot once; null is a no-op.
#[no_mangle]
pub extern "C" fn cosmos_cfp_diagnostics_snapshot_free(
    snapshot: *mut CosmosCfpDiagnosticsSnapshot,
) {
    if !snapshot.is_null() {
        // SAFETY: pointer was returned by this library and is not concurrently used.
        unsafe {
            drop(Box::from_raw(snapshot));
        }
    }
}
