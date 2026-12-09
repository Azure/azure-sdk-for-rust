// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Native runtime and client construction options.

#[cfg(test)]
mod tests;

use crate::{
    account_ref::AccountRefHandle,
    driver_options::{build_options, DriverOptionsBuildError, DriverOptionsHandle},
    error::{CosmosError, CosmosErrorCode, CosmosStatusCode, COSMOS_STATUS_SUCCESS},
    fault_injection::CosmosFaultInjectionRule,
    op_request::{decode_tristate_bool, CosmosOperationOptions},
    runtime_builder::CosmosRuntimeOptions,
    string::{optional_text, required_text, validate_array, CosmosStringView},
};
use azure_data_cosmos_driver::{
    options::{
        ConnectionPoolOptions, DiagnosticsOptions, DiagnosticsVerbosity, DriverOptions,
        PartitionFailoverOptions, PartitionTopologyCacheMode, ServerCertificateValidation,
        TlsBackend, UserAgentSuffix,
    },
    CosmosDriverRuntimeBuilder,
};
use std::time::{Duration, Instant};
use url::Url;

const INVALID: CosmosErrorCode = CosmosErrorCode::CosmosErrorCodeInvalidOptionValue;

/// Optional integer. `is_set` is 0 or 1; an unset value must be zero.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CosmosOptionalU64 {
    pub is_set: u8,
    pub value: u64,
}

impl CosmosOptionalU64 {
    fn decode<T: TryFrom<u64>>(self) -> Result<Option<T>, CosmosStatusCode> {
        match (self.is_set, self.value) {
            (0, 0) => Ok(None),
            (1, value) => T::try_from(value)
                .map(Some)
                .map_err(|_| INVALID.as_status_code()),
            _ => Err(INVALID.as_status_code()),
        }
    }
}

/// Optional exact Rust duration: seconds plus nanoseconds less than 1,000,000,000.
///
/// `is_set` is 0 or 1. Unset payloads must be zero. The full Rust Duration domain
/// is represented, but durations that overflow the platform monotonic clock are
/// rejected. Each consuming driver option also applies its own bounds.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CosmosDuration {
    pub is_set: u8,
    pub seconds: u64,
    pub nanoseconds: u32,
}

impl CosmosDuration {
    pub(crate) fn decode(self) -> Result<Option<Duration>, CosmosStatusCode> {
        match (self.is_set, self.seconds, self.nanoseconds) {
            (0, 0, 0) => Ok(None),
            (1, seconds, nanos) if nanos < 1_000_000_000 => {
                let duration = Duration::new(seconds, nanos);
                if Instant::now().checked_add(duration).is_none() {
                    return Err(INVALID.as_status_code());
                }
                Ok(Some(duration))
            }
            _ => Err(INVALID.as_status_code()),
        }
    }
}

impl CosmosRuntimeOptions {
    unsafe fn connection_pool(&self) -> Result<Option<ConnectionPoolOptions>, CosmosStatusCode> {
        let mut builder = ConnectionPoolOptions::builder();
        let mut configured = false;
        macro_rules! apply {
            ($decode:ident; $($field:ident => $setter:ident),+ $(,)?) => {$(
                if let Some(value) = self.$field.$decode()? {
                    configured = true;
                    builder = builder.$setter(value);
                }
            )+};
        }
        apply!(decode;
            min_connect_timeout => with_min_connect_timeout,
            max_connect_timeout => with_max_connect_timeout,
            min_dataplane_request_timeout => with_min_dataplane_request_timeout,
            max_dataplane_request_timeout => with_max_dataplane_request_timeout,
            min_metadata_request_timeout => with_min_metadata_request_timeout,
            max_metadata_request_timeout => with_max_metadata_request_timeout,
            idle_connection_timeout => with_idle_connection_timeout,
            idle_http2_client_timeout => with_idle_http2_client_timeout,
            http2_health_check_interval => with_http2_health_check_interval,
            http2_eviction_grace_period => with_http2_eviction_grace_period,
            http2_keep_alive_interval => with_http2_keep_alive_interval,
            http2_keep_alive_timeout => with_http2_keep_alive_timeout,
            tcp_keepalive_time => with_tcp_keepalive_time,
            tcp_keepalive_interval => with_tcp_keepalive_interval,
            max_idle_connections_per_endpoint => with_max_idle_connections_per_endpoint,
            max_http2_streams_per_client => with_max_http2_streams_per_client,
            http2_fan_out_threshold_percent => with_http2_fan_out_threshold_percent,
            max_http2_connections_per_endpoint => with_max_http2_connections_per_endpoint,
            min_http2_connections_per_endpoint => with_min_http2_connections_per_endpoint,
            http2_consecutive_failure_threshold => with_http2_consecutive_failure_threshold,
            tcp_keepalive_retries => with_tcp_keepalive_retries,
        );
        if let Some(value) =
            decode_tristate_bool(self.proxy_allowed).map_err(|e| e.as_status_code())?
        {
            configured = true;
            builder = builder.with_proxy_allowed(value);
        }
        if let Some(value) =
            decode_tristate_bool(self.is_http2_allowed).map_err(|e| e.as_status_code())?
        {
            configured = true;
            builder = builder.with_is_http2_allowed(value);
        }
        if let Some(value) =
            decode_tristate_bool(self.gateway_v2_disabled).map_err(|e| e.as_status_code())?
        {
            configured = true;
            builder = builder.with_gateway_v2_disabled(value);
        }
        configured |= self.server_certificate_validation != 0 || self.tls_backend != 0;
        builder = match self.server_certificate_validation {
            0 => builder,
            1 => builder.with_server_certificate_validation(ServerCertificateValidation::Required),
            2 => builder.with_server_certificate_validation(
                ServerCertificateValidation::RequiredUnlessEmulator,
            ),
            _ => return Err(INVALID.as_status_code()),
        };
        builder = match self.tls_backend {
            0 => builder,
            1 => builder.with_tls_backend(TlsBackend::Rustls),
            _ => return Err(INVALID.as_status_code()),
        };
        // SAFETY: input view remains live throughout construction.
        if let Some(address) =
            unsafe { optional_text(self.local_address, INVALID) }.map_err(|e| e.as_status_code())?
        {
            configured = true;
            builder =
                builder.with_local_address(address.parse().map_err(|_| INVALID.as_status_code())?);
        }
        if configured {
            builder
                .build()
                .map(Some)
                .map_err(|e| CosmosStatusCode::from_driver_error(&e))
        } else {
            Ok(None)
        }
    }
}

/// Self-contained client configuration.
///
/// Zero-initialize the record. Set the rule stride when rules are supplied.
/// Construction copies all strings, arrays, rules, and operation options. Unset
/// fields retain native defaults; no runtime or sibling client is mutated.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CosmosDriverOptionsConfig {
    pub preferred_regions: *const CosmosStringView,
    pub preferred_regions_len: usize,
    /// NULL inherits. Borrowed options and their inputs are copied during construction.
    pub operation_options: *const CosmosOperationOptions,
    pub fault_injection_rules: *const CosmosFaultInjectionRule,
    pub fault_injection_rules_len: usize,
    pub fault_injection_rule_stride: usize,
    /// 0 inherits, 1 disables validation, 2 enables validation.
    pub resource_name_validation_enabled: i8,
    /// NULL/0 inherits the account's backup endpoints; non-NULL/0 explicitly clears them.
    pub backup_endpoints: *const CosmosStringView,
    pub backup_endpoints_len: usize,
    /// NULL/0 inherits runtime identity; non-NULL/0 omits the suffix for this client.
    pub user_agent_suffix: CosmosStringView,
    /// 0 inherits; 1 eager; 2 lazy.
    pub topology_cache_mode: u32,
    /// 0 inherits, 1 disables, 2 enables; native environment kill switches retain precedence.
    pub circuit_breaker_enabled: i8,
    pub read_failure_threshold: CosmosOptionalU64,
    pub write_failure_threshold: CosmosOptionalU64,
    pub consecutive_hedge_win_threshold: CosmosOptionalU64,
    pub counter_reset_window: CosmosDuration,
    pub partition_unavailability_duration: CosmosDuration,
    pub failback_sweep_interval: CosmosDuration,
}

pub(crate) unsafe fn runtime_builder(
    input: &CosmosRuntimeOptions,
) -> Result<CosmosDriverRuntimeBuilder, CosmosStatusCode> {
    // SAFETY: the input string views remain readable throughout construction.
    let mut builder = unsafe { input.apply_to(CosmosDriverRuntimeBuilder::new()) }
        .map_err(|e| e.as_status_code())?;
    let mut diagnostics = DiagnosticsOptions::builder();
    let mut configured = input.diagnostics_verbosity != 0;
    diagnostics = match input.diagnostics_verbosity {
        0 => diagnostics,
        1 => diagnostics.with_default_verbosity(DiagnosticsVerbosity::Summary),
        2 => diagnostics.with_default_verbosity(DiagnosticsVerbosity::Detailed),
        _ => return Err(INVALID.as_status_code()),
    };
    if let Some(value) = input.max_summary_size_bytes.decode()? {
        configured = true;
        diagnostics = diagnostics.with_max_summary_size_bytes(value);
    }
    if let Some(value) = input.max_request_diagnostics.decode()? {
        configured = true;
        diagnostics = diagnostics.with_max_request_diagnostics(value);
    }
    if configured {
        builder = builder.with_diagnostics_options(
            diagnostics
                .build()
                .map_err(|e| CosmosStatusCode::from_driver_error(&e))?,
        );
    }
    // SAFETY: the input's optional local-address view remains readable.
    if let Some(pool) = unsafe { input.connection_pool()? } {
        builder = builder.with_connection_pool(pool);
    }
    Ok(builder)
}

/// Builds independent client options with ordered backups, identity, and topology overrides.
///
/// A NULL `input` inherits defaults. `out` must be non-NULL. When `out` is non-NULL, `error` is
/// cleared if supplied and receives a rich error when one is available.
/// Validation failures return a status without a rich error. Free a returned
/// error with [`cosmos_error_free()`](crate::error::cosmos_error_free).
#[no_mangle]
pub extern "C" fn cosmos_driver_options_build(
    account: *const AccountRefHandle,
    input: *const CosmosDriverOptionsConfig,
    out: *mut *mut DriverOptionsHandle,
    error: *mut *mut CosmosError,
) -> CosmosStatusCode {
    if out.is_null() || !out.is_aligned() || (!error.is_null() && !error.is_aligned()) {
        return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
    }
    // SAFETY: caller supplies a writable output slot.
    unsafe {
        *out = std::ptr::null_mut();
        if !error.is_null() {
            *error = std::ptr::null_mut();
        }
    };
    let build = || -> Result<DriverOptions, DriverOptionsBuildError> {
        if !input.is_null() && !input.is_aligned() {
            return Err(CosmosErrorCode::CosmosErrorCodeInvalidArgument
                .as_status_code()
                .into());
        }
        let defaults = CosmosDriverOptionsConfig::default();
        let input = if input.is_null() {
            &defaults
        } else {
            // SAFETY: caller supplies a readable record and borrowed payloads.
            unsafe { &*input }
        };
        // SAFETY: the record and its borrowed inputs remain valid during this call.
        let base = unsafe { build_options(account, input)? };
        let mut account = base.account().clone();
        validate_array(input.backup_endpoints, input.backup_endpoints_len)
            .map_err(|e| e.as_status_code())?;
        if !input.backup_endpoints.is_null() {
            let mut endpoints = Vec::with_capacity(input.backup_endpoints_len);
            for index in 0..input.backup_endpoints_len {
                // SAFETY: validated array metadata; caller guarantees readable string views.
                let text = unsafe { required_text(*input.backup_endpoints.add(index), INVALID) }
                    .map_err(|e| e.as_status_code())?;
                let endpoint = Url::parse(&text).map_err(|_| INVALID.as_status_code())?;
                if !matches!(endpoint.scheme(), "http" | "https") || endpoint.host_str().is_none() {
                    return Err(INVALID.as_status_code().into());
                }
                endpoints.push(endpoint);
            }
            account = account.with_backup_endpoints(endpoints);
        }
        let mut builder = DriverOptions::builder(account)
            .with_operation_options((**base.operation_options()).clone())
            .with_preferred_regions(base.preferred_regions().to_vec())
            .with_partition_failover_options(base.partition_failover_options().clone())
            .with_hedging_options(base.hedging_options().clone())
            .with_resource_name_validation(base.resource_name_validation_enabled());
        if let Some(rules) = base.fault_injection_rules() {
            builder = builder
                .with_fault_injection_rules(rules.to_vec())
                .map_err(DriverOptionsBuildError::Driver)?;
        }
        // SAFETY: counted identity view remains live until return.
        if let Some(suffix) = unsafe { optional_text(input.user_agent_suffix, INVALID) }
            .map_err(|e| e.as_status_code())?
        {
            builder = builder.with_user_agent_suffix(
                UserAgentSuffix::try_new(suffix).ok_or(INVALID.as_status_code())?,
            );
        }
        {
            let config = input;
            let mut options = PartitionFailoverOptions::builder();
            let mut configured =
                config.topology_cache_mode != 0 || config.circuit_breaker_enabled != 0;
            options = match config.topology_cache_mode {
                0 => options,
                1 => options.with_partition_topology_cache_mode(PartitionTopologyCacheMode::Eager),
                2 => options.with_partition_topology_cache_mode(PartitionTopologyCacheMode::Lazy),
                _ => return Err(INVALID.as_status_code().into()),
            };
            if let Some(value) = decode_tristate_bool(config.circuit_breaker_enabled)
                .map_err(|e| e.as_status_code())?
            {
                options = options.with_circuit_breaker_enabled(value);
            }
            macro_rules! apply {
                ($($field:ident => $setter:ident),+ $(,)?) => {$(
                    if let Some(value) = config.$field.decode()? {
                        configured = true;
                        options = options.$setter(value);
                    }
                )+};
            }
            apply!(
                read_failure_threshold => with_read_failure_threshold,
                write_failure_threshold => with_write_failure_threshold,
                consecutive_hedge_win_threshold => with_consecutive_hedge_win_threshold,
                counter_reset_window => with_counter_reset_window,
                partition_unavailability_duration => with_partition_unavailability_duration,
                failback_sweep_interval => with_failback_sweep_interval,
            );
            if configured {
                builder = builder.with_partition_failover_options(
                    options.build().map_err(DriverOptionsBuildError::Driver)?,
                );
            }
        }
        Ok(builder.build())
    };
    match build() {
        Ok(options) => {
            // SAFETY: caller supplies a writable output slot.
            unsafe { *out = DriverOptionsHandle::into_raw(options) };
            COSMOS_STATUS_SUCCESS
        }
        Err(DriverOptionsBuildError::Status(status)) => status,
        Err(DriverOptionsBuildError::Driver(driver_error)) => {
            let status = CosmosStatusCode::from_driver_error(&driver_error);
            if !error.is_null() {
                // SAFETY: caller supplies a writable error slot.
                unsafe { *error = CosmosError::into_raw(driver_error) };
            }
            status
        }
    }
}
