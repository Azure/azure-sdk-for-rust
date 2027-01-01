// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! C ABI surface for building a `cosmos_runtime_t` — the wrapper-side bridge to
//! [`azure_data_cosmos_driver::driver::CosmosDriverRuntimeBuilder`].
//!
//! Construction is a single flat call: the host fills a
//! [`CosmosRuntimeOptions`] `#[repr(C)]` struct (sentinel-encoded, so a zeroed
//! value / NULL pointer means "driver defaults for everything") and hands it to
//! [`cosmos_runtime_build`], which validates each set field, bridges the
//! driver-side build through the wrapper's own Tokio runtime, and returns a
//! fresh `cosmos_runtime_t *`.
//!
use crate::{
    configuration::{runtime_builder, CosmosDuration, CosmosOptionalU64},
    string::{optional_text, CosmosStringView},
};
use std::time::Duration;

use azure_data_cosmos_driver::driver::CosmosDriverRuntimeBuilder;
use azure_data_cosmos_driver::options::{CorrelationId, UserAgentSuffix, WorkloadId};

use crate::error::{CosmosError, CosmosErrorCode, CosmosStatusCode};
use crate::op_request::CosmosOperationOptions;
use crate::runtime::RuntimeContext;

// ─────────────────────────────────────────────────────────────────────────────
// CPU-refresh-interval sanity range (mirrors the doc range on
// `CosmosDriverRuntimeBuilder::with_cpu_refresh_interval`). The merged
// driver does not enforce this itself — we surface invalid values via
// `INVALID_OPTION_VALUE` so external SDKs get an early, deterministic error
// instead of opaque behavior down the line.
// ─────────────────────────────────────────────────────────────────────────────

const CPU_REFRESH_INTERVAL_MIN_MS: u64 = 1_000;
const CPU_REFRESH_INTERVAL_MAX_MS: u64 = 60_000;

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

// ─────────────────────────────────────────────────────────────────────────────
// Runtime build result mapping
// ─────────────────────────────────────────────────────────────────────────────

/// Maps the outcome of [`RuntimeContext::new_with_builder`] onto the FFI
/// `(out_runtime, out_error)` contract used by [`cosmos_runtime_build`].
///
/// On success writes the runtime handle to `*out_runtime` and returns
/// `SUCCESS`. On failure returns a packed [`crate::error::CosmosStatusCode`]
/// that describes the failure and, when `out_error` is non-NULL, writes a rich
/// `cosmos_error_t *` whose `status` field carries the **same** packed value —
/// the return code and the rich error never disagree. A wrapper-side Tokio
/// runtime failure maps to `CLIENT_FFI_RUNTIME_BUILD_FAILED`; a driver-side
/// build failure surfaces the driver's own status verbatim. Callers must
/// null-check `out_runtime` before calling.
pub(crate) fn finish_runtime_build(
    result: Result<*mut RuntimeContext, RuntimeBuildError>,
    out_runtime: *mut *mut RuntimeContext,
    out_error: *mut *mut CosmosError,
) -> CosmosStatusCode {
    match result {
        Ok(ptr) => {
            // SAFETY: caller guarantees `out_runtime` is non-NULL and writable
            // for one `*mut RuntimeContext`.
            unsafe { *out_runtime = ptr };
            CosmosErrorCode::CosmosErrorCodeSuccess.as_status_code()
        }
        Err(RuntimeBuildError::TokioInit(io)) => {
            // The wrapper-side Tokio runtime couldn't be constructed — an
            // OS-level resource failure (thread limit, file descriptor
            // limit). Surface it as the dedicated
            // `CLIENT_FFI_RUNTIME_BUILD_FAILED` status. The synthesized rich
            // error is built from that *same* status so the return code and
            // `(*out_error).status` describe one failure.
            let code = CosmosErrorCode::CosmosErrorCodeRuntimeBuildFailed;
            if !out_error.is_null() {
                // `to_status` is `Some` for every non-success code.
                let status = code
                    .to_status()
                    .expect("runtime-build code always has a status");
                let driver_err = azure_data_cosmos_driver::error::CosmosError::builder()
                    .with_status(status)
                    .with_message(format!("wrapper Tokio runtime build failed: {io}"))
                    .build();
                // SAFETY: caller guarantees `out_error` is writable for one
                // `*mut CosmosError`.
                unsafe { *out_error = CosmosError::into_raw(driver_err) };
            }
            code.as_status_code()
        }
        Err(RuntimeBuildError::Driver(driver_err)) => {
            // The driver's own build failed with a real `CosmosError`. Return
            // its status verbatim (no re-classification) so the return
            // code equals the rich error's `status` field.
            let rc = CosmosStatusCode::from_driver_error(&driver_err);
            if !out_error.is_null() {
                // SAFETY: caller guarantees `out_error` is writable for one
                // `*mut CosmosError`.
                unsafe { *out_error = CosmosError::into_raw(driver_err) };
            }
            rc
        }
    }
}

/// Internal error type for [`RuntimeContext::new_with_builder`].
pub(crate) enum RuntimeBuildError {
    TokioInit(std::io::Error),
    Driver(azure_data_cosmos_driver::error::CosmosError),
}

// ─────────────────────────────────────────────────────────────────────────────
// Flat single-call construction (cosmos_runtime_options_t / cosmos_runtime_build)
//
// Per ADR 0005, Flat native ABI data model, a host fills out
// one flat `#[repr(C)]` struct in its own language and hands it across the
// boundary in a single `cosmos_runtime_build` call. This is the only
// runtime-construction surface — the per-field incremental builder was removed
// in P5 (no back-compat).
// ─────────────────────────────────────────────────────────────────────────────

/// Flat C ABI options for building a `cosmos_runtime_t` in a single call.
///
/// Every field is sentinel-encoded so a zeroed struct (or a NULL pointer
/// passed to [`cosmos_runtime_build`]) means "use the driver defaults for
/// everything":
///
/// - `workload_id`: `0` = unset (valid range otherwise `1`–`50`).
/// - `correlation_id` / `user_agent_suffix` / `wrapping_sdk_identifier`:
///   NULL/0 = unset; non-NULL/0 = explicit empty, per [`CosmosStringView`].
/// - `cpu_refresh_interval_ms`: `0` = unset (valid range otherwise
///   `1000`–`60000`).
///
/// Zero-initialize the record and set the fields you care about. Boolean fields
/// use 0 for inherit, 1 for false, and 2 for true.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CosmosRuntimeOptions {
    /// Workload identifier (valid range `1`–`50`). `0` = unset.
    pub workload_id: u8,
    /// Correlation id for client-side metrics (counted UTF-8), or NULL/0 = unset.
    pub correlation_id: CosmosStringView,
    /// User-agent suffix (counted UTF-8), or NULL/0 = unset.
    pub user_agent_suffix: CosmosStringView,
    /// Wrapping-SDK identifier prepended to the User-Agent header
    /// (counted UTF-8), or NULL/0 = unset.
    pub wrapping_sdk_identifier: CosmosStringView,
    /// CPU/memory monitoring refresh interval in milliseconds (valid range
    /// `1000`–`60000`). `0` = unset.
    pub cpu_refresh_interval_ms: u64,
    /// Runtime operation defaults, copied during construction. NULL inherits.
    pub operation_options: *const CosmosOperationOptions,
    pub proxy_allowed: i8,
    pub is_http2_allowed: i8,
    pub gateway_v2_disabled: i8,
    /// 0 inherits, 1 requires validation, 2 requires validation except for the emulator.
    pub server_certificate_validation: u32,
    /// 0 inherits; 1 selects Rustls. Other values are rejected.
    pub tls_backend: u32,
    /// Optional IP address, copied before construction returns.
    pub local_address: CosmosStringView,
    pub min_connect_timeout: CosmosDuration,
    pub max_connect_timeout: CosmosDuration,
    pub min_dataplane_request_timeout: CosmosDuration,
    pub max_dataplane_request_timeout: CosmosDuration,
    pub min_metadata_request_timeout: CosmosDuration,
    pub max_metadata_request_timeout: CosmosDuration,
    pub idle_connection_timeout: CosmosDuration,
    pub idle_http2_client_timeout: CosmosDuration,
    pub http2_health_check_interval: CosmosDuration,
    pub http2_eviction_grace_period: CosmosDuration,
    pub http2_keep_alive_interval: CosmosDuration,
    pub http2_keep_alive_timeout: CosmosDuration,
    pub tcp_keepalive_time: CosmosDuration,
    pub tcp_keepalive_interval: CosmosDuration,
    pub max_idle_connections_per_endpoint: CosmosOptionalU64,
    pub max_http2_streams_per_client: CosmosOptionalU64,
    pub http2_fan_out_threshold_percent: CosmosOptionalU64,
    pub max_http2_connections_per_endpoint: CosmosOptionalU64,
    pub min_http2_connections_per_endpoint: CosmosOptionalU64,
    pub http2_consecutive_failure_threshold: CosmosOptionalU64,
    pub tcp_keepalive_retries: CosmosOptionalU64,
    /// 0 inherits; 1 selects summary; 2 selects detailed.
    pub diagnostics_verbosity: u32,
    pub max_summary_size_bytes: CosmosOptionalU64,
    pub max_request_diagnostics: CosmosOptionalU64,
}

impl CosmosRuntimeOptions {
    /// Applies every *set* field to `builder`, validating each with the same
    /// rules as the individual setters. Unset (sentinel) fields are left at the
    /// driver default.
    ///
    /// # Safety
    ///
    /// Each string view must satisfy [`CosmosStringView`]'s allocation contract.
    /// Embedded NUL is rejected before field-specific parsing.
    pub(crate) unsafe fn apply_to(
        &self,
        mut builder: CosmosDriverRuntimeBuilder,
    ) -> Result<CosmosDriverRuntimeBuilder, CosmosErrorCode> {
        if !self.operation_options.is_null() {
            // SAFETY: options and their borrowed arrays are valid during this call.
            builder = builder
                .with_default_operation_options(unsafe { (*self.operation_options).to_driver()? });
        }
        if self.workload_id != 0 {
            let Some(value) = WorkloadId::try_new(self.workload_id) else {
                return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue);
            };
            builder = builder.with_workload_id(value);
        }
        // SAFETY: all views are readable for this call per the caller contract.
        if let Some(value) = unsafe {
            optional_text(
                self.correlation_id,
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
            )
        }? {
            let Some(parsed) = CorrelationId::try_new(&value) else {
                return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue);
            };
            builder = builder.with_correlation_id(parsed);
        }
        // SAFETY: all views are readable for this call per the caller contract.
        if let Some(value) = unsafe {
            optional_text(
                self.user_agent_suffix,
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
            )
        }? {
            let Some(parsed) = UserAgentSuffix::try_new(&value) else {
                return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue);
            };
            builder = builder.with_user_agent_suffix(parsed);
        }
        // SAFETY: all views are readable for this call per the caller contract.
        if let Some(value) = unsafe {
            optional_text(
                self.wrapping_sdk_identifier,
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
            )
        }? {
            builder = builder.with_wrapping_sdk_identifier(value);
        }
        if self.cpu_refresh_interval_ms != 0 {
            if !(CPU_REFRESH_INTERVAL_MIN_MS..=CPU_REFRESH_INTERVAL_MAX_MS)
                .contains(&self.cpu_refresh_interval_ms)
            {
                return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue);
            }
            builder = builder
                .with_cpu_refresh_interval(Duration::from_millis(self.cpu_refresh_interval_ms));
        }
        Ok(builder)
    }
}

/// Builds a `cosmos_runtime_t *` from a flat [`CosmosRuntimeOptions`] in a
/// single call.
///
/// # Parameters
///
/// - `options` — the flat options. A NULL pointer uses the driver defaults for
///   every field.
/// - `out_runtime` — on success, receives the new runtime handle. Must be
///   non-NULL.
/// - `out_error` — optional, and populated **only for runtime-construction
///   failures** (the wrapper-side Tokio runtime or the driver-side build). On
///   those paths it receives a rich `cosmos_error_t *` whose `status` field
///   equals the returned packed status code. Pre-flight rejections (NULL
///   `out_runtime`, invalid UTF-8, out-of-range option values) return the
///   packed status code alone. If NULL the rich error is dropped. A supplied
///   output is cleared before construction and populated only on failure.
///
/// # Returns
///
/// A packed [`crate::error::CosmosStatusCode`] (`(http << 16) | sub_status`;
/// decode with `COSMOS_STATUS_HTTP` / `COSMOS_STATUS_SUB`):
///
/// - `COSMOS_STATUS_SUCCESS` (`0`) with `*out_runtime` populated.
/// - `400` / `CLIENT_FFI_NULL_ARGUMENT` when `out_runtime` is NULL.
/// - `400` / `CLIENT_FFI_INVALID_UTF8` when a string field is not valid UTF-8.
/// - `400` / `CLIENT_FFI_INVALID_OPTION_VALUE` when a field is outside its
///   documented range.
/// - `500` / `CLIENT_FFI_RUNTIME_BUILD_FAILED` when the wrapper-side Tokio
///   runtime could not be built, or the driver's own status verbatim when the
///   driver-side build failed; `*out_error` is populated when non-NULL.
#[no_mangle]
pub extern "C" fn cosmos_runtime_build(
    options: *const CosmosRuntimeOptions,
    out_runtime: *mut *mut RuntimeContext,
    out_error: *mut *mut CosmosError,
) -> CosmosStatusCode {
    if out_runtime.is_null()
        || !out_runtime.is_aligned()
        || (!out_error.is_null() && !out_error.is_aligned())
    {
        return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
    }
    // SAFETY: caller supplies writable output slots.
    unsafe {
        *out_runtime = std::ptr::null_mut();
        if !out_error.is_null() {
            *out_error = std::ptr::null_mut();
        }
    }
    if !options.is_null() && !options.is_aligned() {
        return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
    }
    let defaults = CosmosRuntimeOptions::default();
    let options = if options.is_null() {
        &defaults
    } else {
        // SAFETY: caller supplies a readable options record.
        unsafe { &*options }
    };
    // SAFETY: all borrowed inputs remain valid during this call.
    let builder = match unsafe { runtime_builder(options) } {
        Ok(builder) => builder,
        Err(status) => return status,
    };
    finish_runtime_build(
        RuntimeContext::new_with_builder(builder),
        out_runtime,
        out_error,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::string::view;

    #[test]
    fn runtime_text_rejects_nul_before_normalization() {
        let setters: [fn(&mut CosmosRuntimeOptions, CosmosStringView); 3] = [
            |o, s| o.correlation_id = s,
            |o, s| o.user_agent_suffix = s,
            |o, s| o.wrapping_sdk_identifier = s,
        ];
        for set in setters {
            for (bytes, expected) in [
                (
                    &b"valid\0junk"[..],
                    CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
                ),
                (
                    &b"valid\0\xff"[..],
                    CosmosErrorCode::CosmosErrorCodeInvalidUtf8,
                ),
            ] {
                let mut options = CosmosRuntimeOptions::default();
                set(&mut options, view(bytes));
                // SAFETY: views reference live literals for the duration of the call.
                let result = unsafe { options.apply_to(CosmosDriverRuntimeBuilder::new()) };
                assert!(matches!(result, Err(error) if error == expected));
            }
        }
    }
    use std::ffi::CString;
    use std::ptr;

    fn ok_cstr(s: &str) -> CString {
        CString::new(s).expect("test inputs must be NUL-free")
    }

    // ── Flat single-call construction (cosmos_runtime_build) ──

    #[test]
    fn runtime_options_default_is_all_unset() {
        let o = CosmosRuntimeOptions::default();
        assert_eq!(o.workload_id, 0);
        assert!(o.correlation_id.is_unset());
        assert!(o.user_agent_suffix.is_unset());
        assert!(o.wrapping_sdk_identifier.is_unset());
        assert_eq!(o.cpu_refresh_interval_ms, 0);
    }

    #[test]
    fn flat_build_rejects_null_out_runtime() {
        let opts = CosmosRuntimeOptions::default();
        let mut err: *mut CosmosError = ptr::null_mut();
        let code = cosmos_runtime_build(&opts, ptr::null_mut(), &mut err);
        assert_eq!(
            code,
            CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code()
        );
        assert!(err.is_null());
    }

    #[test]
    #[cfg(debug_assertions)]
    fn driver_construction_panic_becomes_runtime_build_error() {
        let mut runtime = ptr::null_mut();
        assert_eq!(
            cosmos_runtime_build(ptr::null(), &mut runtime, ptr::null_mut()),
            CosmosErrorCode::CosmosErrorCodeSuccess.as_status_code()
        );
        crate::runtime::cosmos_runtime_free(runtime);
        runtime = ptr::null_mut();
        let mut options = CosmosRuntimeOptions::default();
        options.cpu_refresh_interval_ms = 1000;
        let mut error = ptr::null_mut();
        assert_eq!(
            cosmos_runtime_build(&options, &mut runtime, &mut error),
            CosmosErrorCode::CosmosErrorCodeRuntimeBuildFailed.as_status_code()
        );
        assert!(runtime.is_null());
        assert!(!error.is_null());
        crate::error::cosmos_error_free(error);
    }

    #[test]
    fn flat_build_validates_fields() {
        // Out-of-range workload id.
        let mut opts = CosmosRuntimeOptions::default();
        opts.workload_id = 51;
        let mut runtime: *mut RuntimeContext = ptr::null_mut();
        let mut err: *mut CosmosError = ptr::null_mut();
        assert_eq!(
            cosmos_runtime_build(&opts, &mut runtime, &mut err),
            CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
        );
        assert!(runtime.is_null());

        // Invalid correlation id (contains a space).
        let bad = ok_cstr("has space");
        let mut opts = CosmosRuntimeOptions::default();
        opts.correlation_id = view(bad.as_bytes());
        assert_eq!(
            cosmos_runtime_build(&opts, &mut runtime, &mut err),
            CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
        );
        assert!(runtime.is_null());

        // Out-of-range cpu refresh interval.
        let mut opts = CosmosRuntimeOptions::default();
        opts.cpu_refresh_interval_ms = 999;
        assert_eq!(
            cosmos_runtime_build(&opts, &mut runtime, &mut err),
            CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
        );
        assert!(runtime.is_null());
    }

    #[test]
    fn flat_build_null_options_uses_defaults_and_builds() {
        let mut runtime: *mut RuntimeContext = ptr::null_mut();
        let mut err: *mut CosmosError = ptr::null_mut();
        // A NULL options pointer means "all driver defaults".
        let code = cosmos_runtime_build(ptr::null(), &mut runtime, &mut err);
        assert_eq!(
            code,
            CosmosErrorCode::CosmosErrorCodeSuccess.as_status_code()
        );
        assert!(!runtime.is_null());
        assert!(err.is_null());
        crate::runtime::cosmos_runtime_free(runtime);
    }

    #[test]
    fn flat_build_with_options_builds_and_is_usable() {
        // Configure a couple of fields through the flat struct and confirm the
        // resulting runtime is usable by creating a queue against it — the
        // single-call analog of `build_produces_runtime_compatible_with_cq`.
        let ua = ok_cstr("driver-native-flat-tests");
        let mut opts = CosmosRuntimeOptions::default();
        opts.workload_id = 7;
        opts.user_agent_suffix = view(ua.as_bytes());
        opts.cpu_refresh_interval_ms = 5_000;

        let mut runtime: *mut RuntimeContext = ptr::null_mut();
        let mut err: *mut CosmosError = ptr::null_mut();
        let code = cosmos_runtime_build(&opts, &mut runtime, &mut err);
        assert_eq!(
            code,
            CosmosErrorCode::CosmosErrorCodeSuccess.as_status_code(),
            "flat build must succeed for valid options"
        );
        assert!(!runtime.is_null());
        assert!(err.is_null());

        let cq = crate::completion::cosmos_completion_queue_create(runtime, std::ptr::null());
        assert!(
            !cq.is_null(),
            "completion_queue_create must accept a flat-built runtime"
        );
        crate::completion::cosmos_completion_queue_free(cq);

        crate::runtime::cosmos_runtime_free(runtime);
    }
}
