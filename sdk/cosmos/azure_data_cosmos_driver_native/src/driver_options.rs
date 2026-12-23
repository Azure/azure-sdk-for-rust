// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! C ABI surface for `cosmos_driver_options_t` — wraps the driver's
//! [`azure_data_cosmos_driver::options::DriverOptions`].
//!
//! Construction is a single flat call: the host fills a
//! [`CosmosDriverOptionsConfig`] `#[repr(C)]` struct and passes it, together
//! with the account handle, to
//! [`cosmos_driver_options_build`](crate::configuration::cosmos_driver_options_build).
//! Unset fields inherit the driver's defaults.
//!
//! The settings frequently confused with "per-driver" defaults
//! (excluded regions, consistency, content-response-on-write,
//! throughput control, retry counts, etc.) all live on
//! `OperationOptions` and reach this surface via the config's
//! `operation_options` pointer — not as additional fields on the driver
//! options.
//!
//! Connection-pool and runtime identity settings live on the runtime options;
//! the client can override its user-agent suffix.
//!
use crate::{
    configuration::CosmosDriverOptionsConfig,
    op_request::decode_tristate_bool,
    string::{required_text, validate_array, CosmosStringView},
};
use std::sync::Arc;

use azure_data_cosmos_driver::options::{DriverOptions, DriverOptionsBuilder, Region};

use crate::account_ref::AccountRefHandle;
use crate::error::{CosmosErrorCode, CosmosStatusCode};
use crate::fault_injection::decode_rules;

// ─────────────────────────────────────────────────────────────────────────────
// Built options handle
// ─────────────────────────────────────────────────────────────────────────────

/// The C ABI handle for a built [`DriverOptions`] value
/// (`cosmos_driver_options_t`).
pub struct DriverOptionsHandle {
    pub(crate) inner: DriverOptions,
}

impl DriverOptionsHandle {
    pub(crate) fn into_raw(inner: DriverOptions) -> *mut Self {
        Arc::into_raw(Arc::new(DriverOptionsHandle { inner })) as *mut Self
    }

    /// Clones the `Arc` for the lifetime of an FFI call without consuming the
    /// caller's pointer.
    pub(crate) fn inner_arc(p: *const DriverOptionsHandle) -> Option<Arc<DriverOptionsHandle>> {
        if p.is_null() {
            return None;
        }
        // SAFETY: caller guarantees `p` was obtained from `into_raw` and has
        // not been freed. Bumping the strong count before reconstructing the
        // `Arc` leaves the caller's reference intact.
        unsafe {
            Arc::increment_strong_count(p);
            Some(Arc::from_raw(p))
        }
    }

    fn drop_raw(p: *mut DriverOptionsHandle) {
        if p.is_null() {
            return;
        }
        // SAFETY: caller guarantees `p` was obtained from `into_raw` and has
        // not already been freed.
        unsafe {
            drop(Arc::from_raw(p as *const DriverOptionsHandle));
        }
    }
}

/// Frees a built `cosmos_driver_options_t *`. NULL is a no-op.
#[no_mangle]
pub extern "C" fn cosmos_driver_options_free(options: *mut DriverOptionsHandle) {
    if options.is_null() {
        return;
    }
    tracing::trace!(?options, "freeing cosmos_driver_options_t");
    DriverOptionsHandle::drop_raw(options);
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Decodes a `(ptr, len)` array of counted UTF-8 region names into a
/// `Vec<Region>` for the flat client configuration.
///
/// A NULL pointer with `len == 0` yields an empty list (clears the regions).
/// A NULL pointer with `len > 0`, a NULL entry, or non-UTF-8 input is an error.
///
/// # Safety
///
/// `regions` must be NULL/0 or point at `regions_len` initialized views.
/// Each view follows [`CosmosStringView`]'s allocation contract.
unsafe fn decode_preferred_regions(
    regions: *const CosmosStringView,
    regions_len: usize,
) -> Result<Vec<Region>, CosmosErrorCode> {
    validate_array(regions, regions_len)?;
    if regions_len == 0 {
        return Ok(Vec::new());
    }
    let mut owned: Vec<Region> = Vec::with_capacity(regions_len);
    for i in 0..regions_len {
        // SAFETY: `regions` is non-NULL (checked above) and the caller
        // guarantees the array has at least `regions_len` entries.
        let entry_ptr = unsafe { *regions.add(i) };
        // SAFETY: each view is readable for the duration of this call.
        let s = unsafe {
            required_text(
                entry_ptr,
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
            )
        }?;
        owned.push(Region::new(s));
    }
    Ok(owned)
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers for flat single-call driver-options construction.
// ─────────────────────────────────────────────────────────────────────────────

pub(crate) enum DriverOptionsBuildError {
    Status(CosmosStatusCode),
    Driver(azure_data_cosmos_driver::error::CosmosError),
}

impl From<CosmosStatusCode> for DriverOptionsBuildError {
    fn from(status: CosmosStatusCode) -> Self {
        Self::Status(status)
    }
}

/// Builds common driver options while retaining driver errors.
///
/// # Safety
///
/// Non-NULL inputs and their borrowed payloads must be valid during the call.
pub(crate) unsafe fn build_options(
    account: *const AccountRefHandle,
    cfg: &CosmosDriverOptionsConfig,
) -> Result<DriverOptions, DriverOptionsBuildError> {
    let account_inner = AccountRefHandle::from_ptr(account)
        .ok_or(CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code())?;

    let resource_name_validation_enabled =
        decode_tristate_bool(cfg.resource_name_validation_enabled)
            .map_err(CosmosErrorCode::as_status_code)?;

    // SAFETY: caller contract on the region array pointer + length.
    let regions =
        unsafe { decode_preferred_regions(cfg.preferred_regions, cfg.preferred_regions_len) }
            .map_err(CosmosErrorCode::as_status_code)?;
    // SAFETY: caller contract on the strided rules and nested borrowed inputs.
    let rules = unsafe {
        decode_rules(
            cfg.fault_injection_rules,
            cfg.fault_injection_rules_len,
            cfg.fault_injection_rule_stride,
        )
    }?;

    let mut builder = DriverOptionsBuilder::new(account_inner.inner.clone());
    if !regions.is_empty() {
        builder = builder.with_preferred_regions(regions);
    }
    if !cfg.operation_options.is_null() {
        // SAFETY: caller guarantees a valid operation-options record.
        let operation_options = unsafe { (*cfg.operation_options).to_driver() }
            .map_err(CosmosErrorCode::as_status_code)?;
        builder = builder.with_operation_options(operation_options);
    }
    if let Some(enabled) = resource_name_validation_enabled {
        builder = builder.with_resource_name_validation(enabled);
    }
    if !rules.is_empty() {
        builder = builder
            .with_fault_injection_rules(rules)
            .map_err(DriverOptionsBuildError::Driver)?;
    }
    Ok(builder.build())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{configuration::cosmos_driver_options_build, string::view};

    #[test]
    fn preferred_regions_reject_nul_suffix_and_invalid_metadata() {
        for (entry, expected) in [
            (
                view(b"East US\0junk"),
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
            ),
            (
                view(b"East US\0\xff"),
                CosmosErrorCode::CosmosErrorCodeInvalidUtf8,
            ),
            (
                CosmosStringView::default(),
                CosmosErrorCode::CosmosErrorCodeInvalidArgument,
            ),
        ] {
            let regions = [view(b"West US"), entry];
            // SAFETY: array and buffers remain live during decoding.
            assert_eq!(
                unsafe { decode_preferred_regions(regions.as_ptr(), 2) }.unwrap_err(),
                expected
            );
        }
        let entries = [view(b"East US")];
        // SAFETY: invalid metadata is rejected before pointer arithmetic.
        unsafe {
            assert_eq!(
                decode_preferred_regions(std::ptr::null(), 1).unwrap_err(),
                CosmosErrorCode::CosmosErrorCodeInvalidArgument
            );
            assert_eq!(
                decode_preferred_regions(entries.as_ptr(), usize::MAX).unwrap_err(),
                CosmosErrorCode::CosmosErrorCodeInvalidArgument
            );
        }
    }
    use std::ffi::CString;
    use std::ptr;

    fn ok_cstr(s: &str) -> CString {
        CString::new(s).expect("test inputs must be NUL-free")
    }

    fn make_account() -> *mut AccountRefHandle {
        crate::account_ref::tests::make_master_key_handle(
            "https://myaccount.documents.azure.com:443/",
            "fake-master-key",
        )
    }

    #[test]
    fn lifecycle_null_safe() {
        cosmos_driver_options_free(ptr::null_mut());
    }

    #[test]
    fn build_copies_fault_rule_inputs() {
        use crate::fault_injection::{
            cosmos_fault_injection_condition_default, cosmos_fault_injection_result_default,
            cosmos_fault_injection_rule_default, CosmosFaultInjectionOperationType,
        };

        let account = make_account();
        let mut id = b"owned-rule".to_vec();
        let mut container = b"items".to_vec();
        let mut body = br#"{"code":"TooManyRequests"}"#.to_vec();
        let mut condition = cosmos_fault_injection_condition_default();
        condition.operation_type =
            CosmosFaultInjectionOperationType::CosmosFaultInjectionOperationTypeReadItem as i32;
        condition.container_id = view(&container);
        let mut result = cosmos_fault_injection_result_default();
        result.custom_status_code = 429;
        result.custom_sub_status = 3200;
        result.body = body.as_ptr();
        result.body_len = body.len();
        let mut rule = cosmos_fault_injection_rule_default();
        rule.id = view(&id);
        rule.condition = &condition;
        rule.result = &result;
        rule.hit_limit = 0;
        let mut config = CosmosDriverOptionsConfig::default();
        config.fault_injection_rules = &rule;
        config.fault_injection_rules_len = 1;
        config.fault_injection_rule_stride = std::mem::size_of_val(&rule);
        let mut options = ptr::null_mut();
        assert_eq!(
            cosmos_driver_options_build(account, &config, &mut options, ptr::null_mut()),
            crate::error::COSMOS_STATUS_SUCCESS
        );
        assert!(!options.is_null());

        id.fill(0);
        container.fill(0);
        body.fill(0);
        drop(id);
        drop(container);
        drop(body);
        let handle = DriverOptionsHandle::inner_arc(options).unwrap();
        let rules = handle.inner.fault_injection_rules().unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].id(), "owned-rule");
        assert_eq!(rules[0].condition().container_id(), Some("items"));
        assert_eq!(rules[0].hit_limit(), Some(0));
        assert_eq!(
            rules[0].result().custom_response().unwrap().body(),
            br#"{"code":"TooManyRequests"}"#
        );

        drop(handle);
        cosmos_driver_options_free(options);
        crate::account_ref::cosmos_account_ref_free(account);
    }

    #[test]
    fn build_rejects_duplicate_rule_ids_and_invalid_stride() {
        use crate::fault_injection::{
            cosmos_fault_injection_condition_default, cosmos_fault_injection_result_default,
            cosmos_fault_injection_rule_default,
        };

        let account = make_account();
        let id = b"duplicate";
        let condition = cosmos_fault_injection_condition_default();
        let mut result = cosmos_fault_injection_result_default();
        result.error_type =
            crate::fault_injection::CosmosFaultInjectionErrorType::CosmosFaultInjectionErrorTypeTimeout
                as i32;
        let mut rule = cosmos_fault_injection_rule_default();
        rule.id = view(id);
        rule.condition = &condition;
        rule.result = &result;
        let rules = [rule, rule];
        let mut config = CosmosDriverOptionsConfig::default();
        config.fault_injection_rules = rules.as_ptr();
        config.fault_injection_rules_len = rules.len();
        config.fault_injection_rule_stride = std::mem::size_of_val(&rule);
        let mut options = ptr::null_mut();
        assert_ne!(
            cosmos_driver_options_build(account, &config, &mut options, ptr::null_mut()),
            crate::error::COSMOS_STATUS_SUCCESS
        );
        assert!(options.is_null());

        config.fault_injection_rules_len = 1;
        config.fault_injection_rule_stride = 1;
        assert_eq!(
            cosmos_driver_options_build(account, &config, &mut options, ptr::null_mut()),
            CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code()
        );
        assert!(options.is_null());
        crate::account_ref::cosmos_account_ref_free(account);
    }

    #[test]
    fn build_configures_resource_name_validation() {
        let account = make_account();

        for (value, expected) in [(1, false), (2, true)] {
            let mut config = CosmosDriverOptionsConfig::default();
            config.resource_name_validation_enabled = value;
            let mut options = ptr::null_mut();
            assert_eq!(
                cosmos_driver_options_build(account, &config, &mut options, ptr::null_mut()),
                crate::error::COSMOS_STATUS_SUCCESS
            );
            let handle = DriverOptionsHandle::inner_arc(options).unwrap();
            assert_eq!(handle.inner.resource_name_validation_enabled(), expected);
            drop(handle);
            cosmos_driver_options_free(options);
        }

        let mut invalid = CosmosDriverOptionsConfig::default();
        invalid.resource_name_validation_enabled = 3;
        let mut options = ptr::null_mut();
        assert_eq!(
            cosmos_driver_options_build(account, &invalid, &mut options, ptr::null_mut()),
            CosmosErrorCode::CosmosErrorCodeInvalidOptionValue.as_status_code()
        );
        assert!(options.is_null());

        crate::account_ref::cosmos_account_ref_free(account);
    }

    // ── Flat single-call construction (cosmos_driver_options_build) ──

    #[test]
    fn config_default_is_all_unset() {
        let c = CosmosDriverOptionsConfig::default();
        assert!(c.preferred_regions.is_null());
        assert_eq!(c.preferred_regions_len, 0);
        assert!(c.operation_options.is_null());
    }

    #[test]
    fn flat_build_rejects_null_args() {
        let mut opts: *mut DriverOptionsHandle = ptr::null_mut();
        let cfg = CosmosDriverOptionsConfig::default();
        // NULL account.
        assert_eq!(
            cosmos_driver_options_build(ptr::null(), &cfg, &mut opts, ptr::null_mut()),
            CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code()
        );
        assert!(opts.is_null());
        // NULL out_options.
        let account = make_account();
        assert_eq!(
            cosmos_driver_options_build(account, &cfg, ptr::null_mut(), ptr::null_mut()),
            CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code()
        );
        crate::account_ref::cosmos_account_ref_free(account);
    }

    #[test]
    fn flat_build_null_config_builds_empty() {
        let account = make_account();
        let mut opts: *mut DriverOptionsHandle = ptr::null_mut();
        // A NULL config means "no regions, default operation options".
        assert_eq!(
            cosmos_driver_options_build(account, ptr::null(), &mut opts, ptr::null_mut()),
            CosmosErrorCode::CosmosErrorCodeSuccess.as_status_code()
        );
        assert!(!opts.is_null());
        let inner = DriverOptionsHandle::inner_arc(opts).unwrap();
        assert!(inner.inner.preferred_regions().is_empty());
        drop(inner);
        cosmos_driver_options_free(opts);
        crate::account_ref::cosmos_account_ref_free(account);
    }

    #[test]
    fn flat_build_with_regions_and_options_roundtrips() {
        let account = make_account();
        let r1 = ok_cstr("East US");
        let r2 = ok_cstr("West US 3");
        let arr = [view(r1.as_bytes()), view(r2.as_bytes())];
        let op_opts = crate::op_request::cosmos_operation_options_default();

        let mut cfg = CosmosDriverOptionsConfig::default();
        cfg.preferred_regions = arr.as_ptr();
        cfg.preferred_regions_len = arr.len();
        cfg.operation_options = &op_opts;

        let mut opts: *mut DriverOptionsHandle = ptr::null_mut();
        assert_eq!(
            cosmos_driver_options_build(account, &cfg, &mut opts, ptr::null_mut()),
            CosmosErrorCode::CosmosErrorCodeSuccess.as_status_code()
        );
        let inner = DriverOptionsHandle::inner_arc(opts).unwrap();
        let names: Vec<&str> = inner
            .inner
            .preferred_regions()
            .iter()
            .map(|r| r.as_str())
            .collect();
        // Region::new normalizes (lowercased, spaces stripped) — same as the
        // incremental setter's roundtrip test.
        assert_eq!(names, vec!["eastus", "westus3"]);
        drop(inner);
        cosmos_driver_options_free(opts);
        crate::account_ref::cosmos_account_ref_free(account);
    }

    #[test]
    fn flat_build_rejects_null_region_entry() {
        let account = make_account();
        let arr = [CosmosStringView::default()];
        let mut cfg = CosmosDriverOptionsConfig::default();
        cfg.preferred_regions = arr.as_ptr();
        cfg.preferred_regions_len = 1;
        let mut opts: *mut DriverOptionsHandle = ptr::null_mut();
        assert_eq!(
            cosmos_driver_options_build(account, &cfg, &mut opts, ptr::null_mut()),
            CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code()
        );
        assert!(opts.is_null());
        crate::account_ref::cosmos_account_ref_free(account);
    }
}
