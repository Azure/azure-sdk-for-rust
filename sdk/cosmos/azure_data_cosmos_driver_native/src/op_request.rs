// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Flat C ABI request surface for the two canonical submit entry points
//! ([`crate::submit::cosmos_submit_operation`] and
//! [`crate::submit::cosmos_submit_singleton_operation`]).
//!
//! ## Why this module exists
//!
//! The original surface exposed ~60 functions: one factory per operation
//! kind (`cosmos_operation_create_item`, `_read_database`, …), a family of
//! per-operation mutators (`cosmos_operation_with_body`, …), and a full
//! options-builder (`cosmos_operation_options_builder_*`). That is a lot of
//! ABI for host SDKs to bind and keep in sync.
//!
//! This module collapses all of it into **two `#[repr(C)]` structs** the
//! host fills out in its own language and hands across the boundary in a
//! single submit call:
//!
//! - [`CosmosOperationOptions`] — a flat mirror of the driver's
//!   [`azure_data_cosmos_driver::options::OperationOptions`]. Every field is
//!   tri-state encoded so the host can express "inherit" vs. an explicit
//!   value/`false` without an opaque builder (see [`OptOf`]).
//! - [`CosmosOperationRequest`] — `kind` + the reference handles, ids,
//!   partition key, feed range, body, per-op tweaks, continuation token, and
//!   a pointer to the options struct.
//!
//! The wrapper validates the request, builds the driver's `CosmosOperation`
//! + `OperationOptions` internally, and dispatches to the requested driver
//! method.
//!
//! Reference *handles* (`cosmos_account_ref_t`, `cosmos_container_ref_t`, …)
//! and partition-key handles retain Rust state. Feed ranges are caller-owned
//! bounds values, copied and validated synchronously before submit returns.

use crate::{
    configuration::CosmosDuration,
    string::{optional_text, required_text, validate_array, CosmosStringView},
};
use std::collections::HashMap;
use std::num::{NonZeroU16, NonZeroU32, NonZeroU8};

use azure_core::http::headers::{HeaderName, HeaderValue};
use azure_core::http::Etag;
use azure_data_cosmos_driver::options::{
    AvailabilityStrategy, BinaryEncodingOptions, ContentResponseOnWrite,
    EndToEndOperationLatencyPolicy, ExcludedRegions, HedgeThreshold, HedgingStrategy,
    OperationOptions, PatchStrategy, PriorityLevel, QueryPlanMode, ReadConsistencyStrategy, Region,
    ThrottlingRetryOptions, ThroughputControlOptions,
};
use azure_data_cosmos_driver::{
    models::{
        ActivityId, ContainerReference, ContinuationToken, CosmosOperation, FeedRange,
        ItemReference, MaxItemCountHint, OperationType, PartitionKey, PatchInstructions,
        PatchTrackingId, Precondition, SessionToken,
    },
    options::PlanOptions,
};

use crate::account_ref::AccountRefHandle;
use crate::container_ref::ContainerRefHandle;
use crate::database_ref::DatabaseRefHandle;
use crate::error::CosmosErrorCode;
use crate::feed_range::CosmosFeedRange;
use crate::options_snapshot::OperationOptionsSnapshot;
use crate::partition_key::{CosmosPartitionKeyComponent, PartitionKeyHandle};

// ─────────────────────────────────────────────────────────────────────────────
// Sentinels for tri-state scalar fields
// ─────────────────────────────────────────────────────────────────────────────

/// `OptOf` documents the encoding the host uses for the scalar option
/// fields on [`CosmosOperationOptions`]:
///
/// - **enum fields** (`*_strategy`, `content_response_on_write`): `0` = unset
///   (inherit), any other value = the corresponding driver variant.
/// - **tri-state bools** (`session_capturing_disabled`, `hedging_enabled`,
///   and binary-encoding flags): `0` = unset, `1` = `false`, `2` = `true`.
/// - **i64 numeric fields** (retry counters/bucket): `< 0` = unset,
///   `0..=u32::MAX` = the value; larger values are rejected.
/// - **exact durations**: zeroed is unset; `is_set = 1` specifies a duration.
/// - **array fields** (`excluded_regions`, `custom_headers`): NULL with length
///   `0` = unset (inherit); non-NULL with length `0` clears inherited values.
///   NULL with a nonzero length is invalid.
///
/// It is a documentation marker only — the fields are plain integers /
/// pointers so the struct stays `#[repr(C)]`.
pub struct OptOf;

pub(crate) const TRISTATE_UNSET: i8 = 0;
const TRISTATE_FALSE: i8 = 1;
const TRISTATE_TRUE: i8 = 2;

/// Decodes a tri-state bool. Returns `Err(INVALID_OPTION_VALUE)` for an
/// out-of-range discriminant.
pub(crate) fn decode_tristate_bool(v: i8) -> Result<Option<bool>, CosmosErrorCode> {
    match v {
        TRISTATE_UNSET => Ok(None),
        TRISTATE_FALSE => Ok(Some(false)),
        TRISTATE_TRUE => Ok(Some(true)),
        _ => Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue),
    }
}

/// Decodes a full-width unsigned option with a signed unset sentinel.
fn decode_opt_u32(v: i64) -> Result<Option<u32>, CosmosErrorCode> {
    if v < 0 {
        Ok(None)
    } else {
        u32::try_from(v)
            .map(Some)
            .map_err(|_| CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
    }
}

/// Builds [`PlanOptions`] from a C `max_fan_out` value. `0` means "unset" and
/// yields the driver default; any other value opts into a specific maximum
/// fan-out. Using `u32` (matching the C surface) avoids any truncation when
/// mapping onto the driver's `u32` limit.
fn plan_options_from_max_fan_out(max_fan_out: u32) -> PlanOptions {
    if max_fan_out > 0 {
        PlanOptions::default().with_max_fan_out(max_fan_out)
    } else {
        PlanOptions::default()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// cosmos_read_consistency_strategy_t  (0 = unset)
// ─────────────────────────────────────────────────────────────────────────────

/// Tri-state mirror of [`ReadConsistencyStrategy`] for the flat options
/// struct. `0` (`Unset`) means "inherit from a lower-priority layer".
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CosmosReadConsistencyStrategy {
    /// Inherit from account / runtime / environment.
    CosmosReadConsistencyStrategyUnset = 0,
    /// Use the default behavior for the chosen consistency level.
    CosmosReadConsistencyStrategyDefault = 1,
    /// Eventual consistency.
    CosmosReadConsistencyStrategyEventual = 2,
    /// Session consistency (the driver's typical default).
    CosmosReadConsistencyStrategySession = 3,
    /// Read the latest version across all regions (single-master / Strong).
    CosmosReadConsistencyStrategyGlobalStrong = 4,
    /// Read the latest committed version using a quorum read.
    CosmosReadConsistencyStrategyLatestCommitted = 5,
}

impl CosmosReadConsistencyStrategy {
    /// Validates a host-supplied `i32` discriminant and returns the matching
    /// variant, or a `CLIENT_FFI_INVALID_OPTION_VALUE` pre-flight status for
    /// an unknown value.
    ///
    /// The flat options struct stores this field as a raw `i32` (not as this
    /// enum directly): loading an out-of-range value as a fieldless
    /// `#[repr(i32)]` enum would be instant undefined behavior, so the host's
    /// bytes are validated here before any variant is materialized.
    fn from_i32(raw: i32) -> Result<Self, CosmosErrorCode> {
        Ok(match raw {
            0 => Self::CosmosReadConsistencyStrategyUnset,
            1 => Self::CosmosReadConsistencyStrategyDefault,
            2 => Self::CosmosReadConsistencyStrategyEventual,
            3 => Self::CosmosReadConsistencyStrategySession,
            4 => Self::CosmosReadConsistencyStrategyGlobalStrong,
            5 => Self::CosmosReadConsistencyStrategyLatestCommitted,
            _ => return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue),
        })
    }

    fn to_driver(self) -> Result<Option<ReadConsistencyStrategy>, CosmosErrorCode> {
        Ok(match self {
            Self::CosmosReadConsistencyStrategyUnset => None,
            Self::CosmosReadConsistencyStrategyDefault => Some(ReadConsistencyStrategy::Default),
            Self::CosmosReadConsistencyStrategyEventual => Some(ReadConsistencyStrategy::Eventual),
            Self::CosmosReadConsistencyStrategySession => Some(ReadConsistencyStrategy::Session),
            Self::CosmosReadConsistencyStrategyGlobalStrong => {
                Some(ReadConsistencyStrategy::GlobalStrong)
            }
            Self::CosmosReadConsistencyStrategyLatestCommitted => {
                Some(ReadConsistencyStrategy::LatestCommitted)
            }
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// cosmos_patch_strategy_t  (0 = unset)
// ─────────────────────────────────────────────────────────────────────────────

/// Tri-state mirror of [`PatchStrategy`] for the flat options struct.
/// `0` (`Unset`) means "inherit from a lower-priority layer".
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CosmosPatchStrategy {
    /// Inherit from account / runtime / environment.
    CosmosPatchStrategyUnset = 0,
    /// Let the driver choose from instruction safety and service limits.
    CosmosPatchStrategyAuto = 1,
    /// Always use client-side read-modify-write execution.
    CosmosPatchStrategyClientSide = 2,
    /// Always send the PATCH to the service.
    CosmosPatchStrategyServerSide = 3,
}

impl CosmosPatchStrategy {
    fn from_i32(raw: i32) -> Result<Self, CosmosErrorCode> {
        Ok(match raw {
            0 => Self::CosmosPatchStrategyUnset,
            1 => Self::CosmosPatchStrategyAuto,
            2 => Self::CosmosPatchStrategyClientSide,
            3 => Self::CosmosPatchStrategyServerSide,
            _ => return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue),
        })
    }

    fn to_driver(self) -> Option<PatchStrategy> {
        match self {
            Self::CosmosPatchStrategyUnset => None,
            Self::CosmosPatchStrategyAuto => Some(PatchStrategy::Auto),
            Self::CosmosPatchStrategyClientSide => Some(PatchStrategy::ClientSide),
            Self::CosmosPatchStrategyServerSide => Some(PatchStrategy::ServerSide),
        }
    }
}

/// Tri-state mirror of [`QueryPlanMode`] for the flat options struct.
/// `0` (`Unset`) means "use the LocalPreferred default".
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CosmosQueryPlanMode {
    /// Use the LocalPreferred default.
    CosmosQueryPlanModeUnset = 0,
    /// Prefer local planning, falling back to the Gateway before execution.
    CosmosQueryPlanModeLocalPreferred = 1,
    /// Always request query plans from the Gateway.
    CosmosQueryPlanModeGatewayOnly = 2,
}

impl CosmosQueryPlanMode {
    fn from_i32(raw: i32) -> Result<Self, CosmosErrorCode> {
        Ok(match raw {
            0 => Self::CosmosQueryPlanModeUnset,
            1 => Self::CosmosQueryPlanModeLocalPreferred,
            2 => Self::CosmosQueryPlanModeGatewayOnly,
            _ => return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue),
        })
    }

    fn to_driver(self) -> Option<QueryPlanMode> {
        match self {
            Self::CosmosQueryPlanModeUnset => None,
            Self::CosmosQueryPlanModeLocalPreferred => Some(QueryPlanMode::LocalPreferred),
            Self::CosmosQueryPlanModeGatewayOnly => Some(QueryPlanMode::GatewayOnly),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// cosmos_content_response_on_write_t  (0 = unset)
// ─────────────────────────────────────────────────────────────────────────────

/// Tri-state mirror of [`ContentResponseOnWrite`]. `0` (`Unset`) inherits.
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CosmosContentResponseOnWriteOpt {
    /// Inherit from a lower-priority layer.
    CosmosContentResponseOnWriteOptUnset = 0,
    /// Server returns no body on write responses.
    CosmosContentResponseOnWriteOptDisabled = 1,
    /// Server returns the written resource in the response body.
    CosmosContentResponseOnWriteOptEnabled = 2,
}

impl CosmosContentResponseOnWriteOpt {
    /// Validates a host-supplied `i32` discriminant and returns the matching
    /// variant, or a `CLIENT_FFI_INVALID_OPTION_VALUE` pre-flight status for
    /// an unknown value. See [`CosmosReadConsistencyStrategy::from_i32`] for
    /// why the field is read as a raw `i32`.
    fn from_i32(raw: i32) -> Result<Self, CosmosErrorCode> {
        Ok(match raw {
            0 => Self::CosmosContentResponseOnWriteOptUnset,
            1 => Self::CosmosContentResponseOnWriteOptDisabled,
            2 => Self::CosmosContentResponseOnWriteOptEnabled,
            _ => return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue),
        })
    }

    fn to_driver(self) -> Result<Option<ContentResponseOnWrite>, CosmosErrorCode> {
        Ok(match self {
            Self::CosmosContentResponseOnWriteOptUnset => None,
            Self::CosmosContentResponseOnWriteOptDisabled => Some(ContentResponseOnWrite::Disabled),
            Self::CosmosContentResponseOnWriteOptEnabled => Some(ContentResponseOnWrite::Enabled),
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// cosmos_header_kv_t
// ─────────────────────────────────────────────────────────────────────────────

/// A single custom request/operation header. Both views are
/// counted UTF-8 and borrowed for the duration of the submit call;
/// the wrapper copies them before returning.
#[repr(C)]
pub struct CosmosHeaderKv {
    /// Required header name (counted UTF-8, non-NULL and nonempty).
    pub name: CosmosStringView,
    /// Required header value (counted UTF-8, non-NULL; empty is allowed).
    pub value: CosmosStringView,
}

/// Decodes a `(ptr, len)` header array into a driver `HashMap`. NULL / `0`
/// length yields `None`; an empty-but-non-NULL slice yields `Some(empty)`.
///
/// Each header name is validated against the RFC 7230 `token` grammar and each
/// value against visible ASCII plus space; a name/value carrying disallowed
/// bytes (separators or non-`tchar` in names, control or non-ASCII bytes in
/// either) is rejected with
/// [`CosmosErrorCode::CosmosErrorCodeInvalidHeader`] before it can reach
/// transport processing.
///
/// # Safety
///
/// `headers` must be NULL/0 or point at `len` initialized entries in one allocation.
/// Each view follows [`CosmosStringView`]'s allocation contract.
pub(crate) unsafe fn decode_headers(
    headers: *const CosmosHeaderKv,
    len: usize,
) -> Result<Option<HashMap<HeaderName, HeaderValue>>, CosmosErrorCode> {
    validate_array(headers, len)?;
    if headers.is_null() {
        return Ok(None);
    }
    if len == 0 {
        return Ok(Some(HashMap::new()));
    }
    // SAFETY: caller contract above.
    let slice = unsafe { std::slice::from_raw_parts(headers, len) };
    let mut map = HashMap::with_capacity(len);
    for kv in slice {
        // SAFETY: header views remain readable throughout the call.
        let name =
            unsafe { required_text(kv.name, CosmosErrorCode::CosmosErrorCodeInvalidHeader) }?;
        // SAFETY: header views remain readable throughout the call.
        let value =
            unsafe { required_text(kv.value, CosmosErrorCode::CosmosErrorCodeInvalidHeader) }?;
        if !header_name_is_valid(&name) || !header_value_is_valid(&value) {
            return Err(CosmosErrorCode::CosmosErrorCodeInvalidHeader);
        }
        map.insert(HeaderName::from(name), HeaderValue::from(value));
    }
    Ok(Some(map))
}

/// A valid header name is a non-empty RFC 7230 `token`: every byte must be a
/// `tchar` (visible ASCII excluding separators). This rejects field-name
/// separators such as `:`, `/`, `(`, `)`, `,`, and `@` up front rather than
/// letting them fail later while building the request.
fn header_name_is_valid(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(is_tchar)
}

/// RFC 7230 `tchar`: `"!" / "#" / "$" / "%" / "&" / "'" / "*" / "+" / "-" /
/// "." / "^" / "_" / "`" / "|" / "~" / DIGIT / ALPHA`.
fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

/// A valid header value contains only visible ASCII characters and spaces
/// (no control characters or non-ASCII bytes).
fn header_value_is_valid(value: &str) -> bool {
    value.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
}

// ─────────────────────────────────────────────────────────────────────────────
// cosmos_operation_options_t  (flat, #[repr(C)])
// ─────────────────────────────────────────────────────────────────────────────

/// Flat C ABI mirror of the driver's
/// [`azure_data_cosmos_driver::options::OperationOptions`].
///
/// Every field is tri-state encoded (see [`OptOf`]) so the host can
/// distinguish "inherit from a lower layer" from an explicit value. A
/// pointer to this struct rides on [`CosmosOperationRequest::options`]; pass
/// NULL there to use the driver/runtime defaults for every field.
///
/// Construct with [`cosmos_operation_options_default`] to obtain an
/// all-unset value, then set the fields you care about.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CosmosOperationOptions {
    /// Read consistency strategy, encoded as a [`CosmosReadConsistencyStrategy`]
    /// discriminant. `0` (`Unset`) inherits. Stored as a raw `i32` so an
    /// out-of-range host value is validated (not UB) on conversion.
    pub read_consistency_strategy: i32,
    /// Whether write responses include the resource body, encoded as a
    /// [`CosmosContentResponseOnWriteOpt`] discriminant. `0` (`Unset`)
    /// inherits. Stored as a raw `i32` for the same reason as above.
    pub content_response_on_write: i32,
    /// PATCH execution strategy, encoded as a [`CosmosPatchStrategy`]
    /// discriminant. `0` (`Unset`) inherits. Stored as a raw `i32` so invalid
    /// host values can be rejected before materializing the enum.
    pub patch_strategy: i32,
    /// Disable automatic session token management. Tri-state bool.
    pub session_capturing_disabled: i8,
    /// Max region-failover retries. `< 0` = unset.
    pub max_failover_retry_count: i64,
    /// Max session-consistency retries on 404/1002. `< 0` = unset.
    pub max_session_retry_count: i64,
    /// End-to-end timeout (milliseconds). `< 0` = unset.
    pub end_to_end_timeout_ms: i64,
    /// Endpoint unavailability TTL. An unset value inherits.
    pub endpoint_unavailability_ttl: CosmosDuration,
    /// Excluded regions — array of counted UTF-8 region ids.
    /// NULL / `0` length = unset; non-NULL with `0` length clears exclusions.
    pub excluded_regions: *const CosmosStringView,
    /// Number of entries in `excluded_regions`.
    pub excluded_regions_len: usize,
    /// Custom headers added to every request for the operation.
    /// NULL / `0` length = none.
    pub custom_headers: *const CosmosHeaderKv,
    /// Number of entries in `custom_headers`.
    pub custom_headers_len: usize,

    /// Whether Cosmos binary JSON is used on the wire. Tri-state bool
    /// (`0` unset / `1` false / `2` true).
    ///
    /// When true, the driver transcodes a **text** request body to binary
    /// before sending it (an already-binary body is passed through) and
    /// advertises `CosmosBinary`, so the caller never encodes binary itself.
    /// An explicit `false` (`1`) is the text opt-out: it forces binary **off**
    /// for this operation regardless of any account/runtime default. `unset`
    /// inherits a lower layer, which enables binary encoding by default, so an
    /// all-unset options struct negotiates binary.
    ///
    /// The response side is uniform across operation types: point reads,
    /// writes that echo content, and queries all negotiate a binary response,
    /// so a host that enables this flag receives response bodies — including
    /// query result items — as Cosmos binary JSON and must decode them. Detect
    /// with the `0x80` preamble. (A query's *request* body stays text either
    /// way, since it carries a query spec rather than a document.) See
    /// [`binary_encoding_request_text_response`](Self::binary_encoding_request_text_response)
    /// for the text opt-out.
    pub binary_encoding_enabled: i8,
    /// Whether the driver transcodes the binary response back to **text** JSON.
    /// Tri-state bool (`0` unset / `1` false / `2` true).
    ///
    /// Only meaningful when [`binary_encoding_enabled`](Self::binary_encoding_enabled)
    /// resolves to true: the wire stays binary in both directions and the
    /// driver hands back text. `unset` / `false` returns the binary response
    /// as-is. Setting this to `2` is honored even when
    /// [`binary_encoding_enabled`](Self::binary_encoding_enabled) is left
    /// unset, since binary is enabled by default.
    ///
    /// This applies to every operation type, queries included: the wire keeps
    /// the bandwidth saving and the driver transcodes each response body — for
    /// a query, each result item — back to text before handing it over.
    ///
    /// Note the returned text is re-serialized by the driver rather than being
    /// the service's original bytes: values are preserved, but object keys are
    /// emitted in sorted order and numbers use Rust's shortest round-trip
    /// rendering. Hosts needing byte-exact service output must explicitly
    /// disable binary encoding by setting
    /// [`binary_encoding_enabled`](Self::binary_encoding_enabled) to `1`.
    pub binary_encoding_request_text_response: i8,
    /// Query-plan mode encoded as a [`CosmosQueryPlanMode`] discriminant.
    /// `0` (`Unset`) uses LocalPreferred. Raw `i32` storage allows invalid host
    /// values to be rejected before materializing the enum.
    pub query_plan_mode: i32,
    /// Throughput bucket. `< 0` inherits; otherwise must fit `u32`.
    pub throughput_bucket: i64,
    /// Priority level: `0` inherits, `1` High, `2` Low.
    pub priority_level: i32,
    /// Throttling retry count. `< 0` inherits; otherwise must fit `u32`.
    pub max_throttle_retry_count: i64,
    /// Cumulative throttle retry wait per transport invocation.
    /// Unset inherits; an explicitly set zero disables waiting.
    pub max_throttle_retry_wait_time: CosmosDuration,
    /// Hedging master switch: `0` inherits, `1` false, `2` true.
    pub hedging_enabled: i8,
    /// Availability strategy: `0` inherits, `1` disabled, `2` hedging.
    pub availability_strategy: i32,
    /// Positive hedge threshold; setting it enables hedging unless disabled.
    pub hedge_threshold: CosmosDuration,
}

impl CosmosOperationOptions {
    fn to_plan_options(&self, max_fan_out: u32) -> Result<PlanOptions, CosmosErrorCode> {
        let mode = CosmosQueryPlanMode::from_i32(self.query_plan_mode)?
            .to_driver()
            .unwrap_or_default();
        Ok(plan_options_from_max_fan_out(max_fan_out).with_query_plan_mode(mode))
    }

    /// Builds the driver [`OperationOptions`] from this flat struct.
    ///
    /// # Safety
    ///
    /// All views follow [`CosmosStringView`]'s allocation contract; arrays
    /// contain the declared number of initialized elements in one allocation.
    pub(crate) unsafe fn to_driver(&self) -> Result<OperationOptions, CosmosErrorCode> {
        let mut opts = OperationOptions::default();

        opts.read_consistency_strategy =
            CosmosReadConsistencyStrategy::from_i32(self.read_consistency_strategy)?.to_driver()?;
        opts.content_response_on_write =
            CosmosContentResponseOnWriteOpt::from_i32(self.content_response_on_write)?
                .to_driver()?;
        opts.patch_strategy = CosmosPatchStrategy::from_i32(self.patch_strategy)?.to_driver();
        CosmosQueryPlanMode::from_i32(self.query_plan_mode)?;
        opts.session_capturing_disabled = decode_tristate_bool(self.session_capturing_disabled)?;

        opts.max_failover_retry_count = decode_opt_u32(self.max_failover_retry_count)?;
        opts.max_session_retry_count = decode_opt_u32(self.max_session_retry_count)?;
        let mut throughput = ThroughputControlOptions::default();
        throughput.throughput_bucket = decode_opt_u32(self.throughput_bucket)?;
        throughput.priority_level = match self.priority_level {
            0 => None,
            1 => Some(PriorityLevel::High),
            2 => Some(PriorityLevel::Low),
            _ => return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue),
        };
        if throughput.throughput_bucket.is_some() || throughput.priority_level.is_some() {
            opts.throughput_control = Some(throughput);
        }
        let mut throttling = ThrottlingRetryOptions::default();
        throttling.max_retry_count = decode_opt_u32(self.max_throttle_retry_count)?;
        throttling.max_retry_wait_time = self
            .max_throttle_retry_wait_time
            .decode()
            .map_err(|_| CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)?;
        if throttling.max_retry_count.is_some() || throttling.max_retry_wait_time.is_some() {
            opts.throttling_retry_options = Some(throttling);
        }
        opts.hedging_enabled = decode_tristate_bool(self.hedging_enabled)?;
        let hedge_threshold = self
            .hedge_threshold
            .decode()
            .map_err(|_| CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)?;
        opts.availability_strategy = match (self.availability_strategy, hedge_threshold) {
            (0, None) => None,
            (1, None) => Some(AvailabilityStrategy::Disabled),
            (0 | 2, Some(threshold)) => {
                let threshold = HedgeThreshold::new(threshold)
                    .ok_or(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)?;
                Some(AvailabilityStrategy::Hedging(HedgingStrategy::new(
                    threshold,
                )))
            }
            _ => return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue),
        };

        if self.end_to_end_timeout_ms >= 0 {
            let dur = std::time::Duration::from_millis(self.end_to_end_timeout_ms as u64);
            opts.end_to_end_latency_policy = Some(EndToEndOperationLatencyPolicy::from(dur));
        }
        opts.endpoint_unavailability_ttl = self
            .endpoint_unavailability_ttl
            .decode()
            .map_err(|_| CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)?;

        // SAFETY: caller contract on the array pointer + length.
        if let Some(regions) =
            unsafe { decode_regions(self.excluded_regions, self.excluded_regions_len)? }
        {
            opts.excluded_regions = Some(regions);
        }

        // SAFETY: caller contract on the array pointer + length.
        if let Some(headers) =
            unsafe { decode_headers(self.custom_headers, self.custom_headers_len)? }
        {
            opts.custom_headers = Some(headers);
        }

        // Each flag is tri-state; an explicitly requested text response is
        // honored even when `enabled` is unset.
        let enabled = decode_tristate_bool(self.binary_encoding_enabled)?;
        let request_text_response =
            decode_tristate_bool(self.binary_encoding_request_text_response)?;
        if enabled.is_some() || request_text_response.is_some() {
            let mut binary_encoding = BinaryEncodingOptions::default();
            if let Some(enabled) = enabled {
                binary_encoding = binary_encoding.with_enabled(enabled);
            }
            if let Some(request_text_response) = request_text_response {
                binary_encoding = binary_encoding.with_request_text_response(request_text_response);
            }
            opts.binary_encoding = Some(binary_encoding);
        }

        Ok(opts)
    }
}

/// Decodes a `(ptr, len)` region-id array into an [`ExcludedRegions`].
/// NULL / `0` length yields `None`. A non-NULL pointer with `0` length clears
/// inherited exclusions.
///
/// # Safety
///
/// `regions` must be NULL/0 or point at `len` initialized views in one allocation.
/// Each view follows [`CosmosStringView`]'s allocation contract.
unsafe fn decode_regions(
    regions: *const CosmosStringView,
    len: usize,
) -> Result<Option<ExcludedRegions>, CosmosErrorCode> {
    validate_array(regions, len)?;
    if regions.is_null() {
        return Ok(None);
    }
    if len == 0 {
        return Ok(Some(ExcludedRegions::new()));
    }
    // SAFETY: caller contract above.
    let slice = unsafe { std::slice::from_raw_parts(regions, len) };
    let mut out = Vec::with_capacity(len);
    for &p in slice {
        // SAFETY: each region view remains readable throughout the call.
        let s = unsafe { required_text(p, CosmosErrorCode::CosmosErrorCodeInvalidOptionValue) }?;
        out.push(Region::from(s));
    }
    Ok(Some(out.into_iter().collect()))
}

/// Returns an all-unset [`CosmosOperationOptions`] by value. The host
/// mutates the fields it cares about and leaves the rest at their inherit
/// sentinels.
#[no_mangle]
pub extern "C" fn cosmos_operation_options_default() -> CosmosOperationOptions {
    CosmosOperationOptions {
        read_consistency_strategy: CosmosReadConsistencyStrategy::CosmosReadConsistencyStrategyUnset
            as i32,
        content_response_on_write:
            CosmosContentResponseOnWriteOpt::CosmosContentResponseOnWriteOptUnset as i32,
        patch_strategy: CosmosPatchStrategy::CosmosPatchStrategyUnset as i32,
        query_plan_mode: CosmosQueryPlanMode::CosmosQueryPlanModeUnset as i32,
        session_capturing_disabled: TRISTATE_UNSET,
        max_failover_retry_count: -1,
        max_session_retry_count: -1,
        end_to_end_timeout_ms: -1,
        endpoint_unavailability_ttl: CosmosDuration::default(),
        excluded_regions: std::ptr::null(),
        excluded_regions_len: 0,
        custom_headers: std::ptr::null(),
        custom_headers_len: 0,
        binary_encoding_enabled: TRISTATE_UNSET,
        binary_encoding_request_text_response: TRISTATE_UNSET,
        throughput_bucket: -1,
        priority_level: 0,
        max_throttle_retry_count: -1,
        max_throttle_retry_wait_time: CosmosDuration::default(),
        hedging_enabled: TRISTATE_UNSET,
        availability_strategy: 0,
        hedge_threshold: CosmosDuration::default(),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// cosmos_operation_kind_t
// ─────────────────────────────────────────────────────────────────────────────

/// Discriminates which driver `CosmosOperation` factory a
/// [`CosmosOperationRequest`] maps to. Append-only: new kinds get new
/// trailing discriminants so the ABI stays stable.
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CosmosOperationKind {
    /// Invalid / uninitialized — always rejected (`400` / `CLIENT_FFI_NULL_ARGUMENT`).
    CosmosOperationKindInvalid = 0,

    // Account-scope.
    /// `CosmosOperation::create_database` — requires `account`.
    CosmosOperationKindCreateDatabase = 1,
    /// `CosmosOperation::read_all_databases` — requires `account`.
    CosmosOperationKindReadAllDatabases = 2,
    /// `CosmosOperation::query_databases` — requires `account` + body.
    CosmosOperationKindQueryDatabases = 3,
    /// `CosmosOperation::query_offers` — requires `account` + body.
    CosmosOperationKindQueryOffers = 4,
    /// `CosmosOperation::read_offer` — requires `account` + `resource_link`.
    CosmosOperationKindReadOffer = 5,
    /// `CosmosOperation::replace_offer` — requires `account` + `resource_link` + body.
    CosmosOperationKindReplaceOffer = 6,

    // Database-scope.
    /// `CosmosOperation::read_database` — requires `database`.
    CosmosOperationKindReadDatabase = 7,
    /// `CosmosOperation::delete_database` — requires `database`.
    CosmosOperationKindDeleteDatabase = 8,
    /// `CosmosOperation::create_container` — requires `database` + body.
    CosmosOperationKindCreateContainer = 9,
    /// `CosmosOperation::read_all_containers` — requires `database`.
    CosmosOperationKindReadAllContainers = 10,
    /// `CosmosOperation::query_containers` — requires `database` + body.
    CosmosOperationKindQueryContainers = 11,

    // Container-scope.
    /// `CosmosOperation::read_container` — requires `container`.
    CosmosOperationKindReadContainer = 12,
    /// `CosmosOperation::replace_container` — requires `container` + body.
    CosmosOperationKindReplaceContainer = 13,
    /// `CosmosOperation::delete_container` — requires `container`.
    CosmosOperationKindDeleteContainer = 14,
    /// `CosmosOperation::read_all_items` — requires `container` + `partition_key`.
    CosmosOperationKindReadAllItems = 15,
    /// `CosmosOperation::read_all_items_cross_partition` — requires `container`.
    CosmosOperationKindReadAllItemsCrossPartition = 16,
    /// `CosmosOperation::query_items` — requires `container` + body; `feed_range` optional.
    CosmosOperationKindQueryItems = 17,
    /// `CosmosOperation::batch` — requires `container` + `partition_key` + body.
    CosmosOperationKindBatch = 18,

    // Item-scope.
    /// `CosmosOperation::create_item` — requires `container` + `partition_key` + body.
    CosmosOperationKindCreateItem = 19,
    /// `CosmosOperation::read_item` — requires `container` + `partition_key` + `item_id`.
    CosmosOperationKindReadItem = 20,
    /// `CosmosOperation::upsert_item` — requires `container` + `partition_key` + body.
    CosmosOperationKindUpsertItem = 21,
    /// `CosmosOperation::replace_item` — requires `container` + `partition_key` + `item_id` + body.
    CosmosOperationKindReplaceItem = 22,
    /// `CosmosOperation::delete_item` — requires `container` + `partition_key` + `item_id`.
    CosmosOperationKindDeleteItem = 23,
    /// `CosmosOperation::patch_item` — requires `container` + `partition_key` + `item_id` + body.
    CosmosOperationKindPatchItem = 24,
    /// [`CosmosOperation::delete_by_partition_key`] requires `container` and a
    /// complete partition key, without an item ID or request body.
    ///
    /// Completion reports initiation, not completed background deletion.
    CosmosOperationKindDeleteByPartitionKey = 25,
}

impl CosmosOperationKind {
    /// Validates a host-supplied `i32` discriminant and returns the matching
    /// variant, or a `CLIENT_FFI_INVALID_OPTION_VALUE` pre-flight status for an
    /// unknown value.
    ///
    /// The request struct stores `kind` as a raw `i32` (not as this enum
    /// directly): loading an out-of-range value as a fieldless `#[repr(i32)]`
    /// enum would be instant undefined behavior, so the host's bytes are
    /// validated here before any variant is materialized.
    fn from_i32(raw: i32) -> Result<Self, CosmosErrorCode> {
        Ok(match raw {
            0 => Self::CosmosOperationKindInvalid,
            1 => Self::CosmosOperationKindCreateDatabase,
            2 => Self::CosmosOperationKindReadAllDatabases,
            3 => Self::CosmosOperationKindQueryDatabases,
            4 => Self::CosmosOperationKindQueryOffers,
            5 => Self::CosmosOperationKindReadOffer,
            6 => Self::CosmosOperationKindReplaceOffer,
            7 => Self::CosmosOperationKindReadDatabase,
            8 => Self::CosmosOperationKindDeleteDatabase,
            9 => Self::CosmosOperationKindCreateContainer,
            10 => Self::CosmosOperationKindReadAllContainers,
            11 => Self::CosmosOperationKindQueryContainers,
            12 => Self::CosmosOperationKindReadContainer,
            13 => Self::CosmosOperationKindReplaceContainer,
            14 => Self::CosmosOperationKindDeleteContainer,
            15 => Self::CosmosOperationKindReadAllItems,
            16 => Self::CosmosOperationKindReadAllItemsCrossPartition,
            17 => Self::CosmosOperationKindQueryItems,
            18 => Self::CosmosOperationKindBatch,
            19 => Self::CosmosOperationKindCreateItem,
            20 => Self::CosmosOperationKindReadItem,
            21 => Self::CosmosOperationKindUpsertItem,
            22 => Self::CosmosOperationKindReplaceItem,
            23 => Self::CosmosOperationKindDeleteItem,
            24 => Self::CosmosOperationKindPatchItem,
            25 => Self::CosmosOperationKindDeleteByPartitionKey,
            _ => return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue),
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// cosmos_precondition_kind_t
// ─────────────────────────────────────────────────────────────────────────────

/// Selects which optimistic-concurrency precondition (if any) to attach.
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CosmosPreconditionKind {
    /// No precondition.
    CosmosPreconditionKindNone = 0,
    /// `If-Match: <etag>` — requires `precondition_etag`.
    CosmosPreconditionKindIfMatch = 1,
    /// `If-None-Match: <etag>` — requires `precondition_etag`.
    CosmosPreconditionKindIfNoneMatch = 2,
}

impl CosmosPreconditionKind {
    /// Validates a host-supplied `i32` discriminant and returns the matching
    /// variant, or a `CLIENT_FFI_INVALID_OPTION_VALUE` pre-flight status for an
    /// unknown value. See [`CosmosOperationKind::from_i32`] for why the field
    /// is read as a raw `i32`.
    fn from_i32(raw: i32) -> Result<Self, CosmosErrorCode> {
        Ok(match raw {
            0 => Self::CosmosPreconditionKindNone,
            1 => Self::CosmosPreconditionKindIfMatch,
            2 => Self::CosmosPreconditionKindIfNoneMatch,
            _ => return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue),
        })
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// cosmos_operation_request_t
// ─────────────────────────────────────────────────────────────────────────────

/// Self-describing request passed to the two submit entry points. The host
/// fills out the fields relevant to `kind`; irrelevant fields must be left
/// NULL / sentinel (strict validation rejects mismatches with
/// `400` / `CLIENT_FFI_NULL_ARGUMENT`).
///
/// All pointers are borrowed for the duration of the submit call only.
/// This unversioned record requires matching native 0.5.0 bindings. Hosts must
/// verify the exact library version and artifact hash before passing range values.
#[repr(C)]
pub struct CosmosOperationRequest {
    /// Which operation to build, encoded as a [`CosmosOperationKind`]
    /// discriminant. Stored as a raw `i32` so an out-of-range host value is
    /// validated (not UB) before dispatch.
    pub kind: i32,

    /// Account reference. Required for account-scope kinds; otherwise NULL.
    pub account: *const AccountRefHandle,
    /// Database reference. Required for database-scope kinds; otherwise NULL.
    pub database: *const DatabaseRefHandle,
    /// Container reference. Required for container/item-scope kinds; otherwise NULL.
    pub container: *const ContainerRefHandle,

    /// Item id (counted UTF-8). Required for item-scope kinds that
    /// address a specific document; otherwise NULL.
    pub item_id: CosmosStringView,
    /// Offer resource link (counted UTF-8). Required for the offer
    /// kinds; otherwise NULL.
    pub resource_link: CosmosStringView,

    /// Partition key handle. Required for item operations, `read_all_items`, `batch`, and
    /// `delete_by_partition_key` unless `partition_key_components` is supplied instead.
    /// Optional for queries and change feeds to retain logical scope.
    pub partition_key: *const PartitionKeyHandle,
    /// Inline partition-key components, assembled by the host in one array so
    /// no separate partition-key construction call is needed. When
    /// `partition_key_components` is non-NULL and `partition_key_len > 0` this
    /// takes precedence over the `partition_key` handle. Each element is a
    /// [`CosmosPartitionKeyComponent`].
    pub partition_key_components: *const CosmosPartitionKeyComponent,
    /// Number of elements in `partition_key_components`. `0` = use the
    /// `partition_key` handle instead.
    pub partition_key_len: usize,
    /// Borrowed bounds for queries and change feeds, copied and validated before submit returns.
    /// NULL with no partition key targets the full range. Bounds and a partition key
    /// are mutually exclusive, even when they describe the same scope.
    pub feed_range: *const CosmosFeedRange,

    /// Pointer to the first byte of the request body, borrowed for the
    /// duration of the submit call. NULL iff `body_len == 0` ("no body"). The
    /// wrapper copies the bytes into a driver-owned `Vec<u8>` before returning,
    /// so the host may free the buffer immediately after submit. Mirrors the
    /// completion's `body` / `body_len` output fields.
    pub body: *const u8,
    /// Number of bytes addressable from `body`. `0` = no body.
    pub body_len: usize,

    /// Session token override (counted UTF-8). NULL/0 = unset.
    pub session_token: CosmosStringView,
    /// Activity id override (counted UTF-8). NULL/0 = auto-generate.
    pub activity_id: CosmosStringView,
    /// Continuation token to resume a feed (counted UTF-8). NULL/0 = none.
    /// Only meaningful for feed kinds dispatched through
    /// `cosmos_submit_operation`.
    pub continuation_token: CosmosStringView,

    /// Max item count hint for feeds. `< 0` = unset.
    pub max_item_count: i32,
    /// Maximum number of physical partitions a fresh cross-partition feed may
    /// fan out to. `0` = unset (the driver default of 100 applies). Only
    /// meaningful for feed kinds dispatched through `cosmos_submit_operation`.
    ///
    /// The limit is enforced only at initial query setup; if a partition splits
    /// mid-execution and pushes the fan-out higher, the operation keeps running.
    /// It is also ignored when resuming from a `continuation_token`.
    pub max_fan_out: u32,
    /// PATCH read-modify-write attempt budget. `0` = unset.
    pub patch_max_attempts: u8,
    /// Populate index metrics. Tri-state bool (`0` unset / `1` false / `2` true).
    pub populate_index_metrics: i8,
    /// Populate query metrics. Tri-state bool (`0` unset / `1` false / `2` true).
    pub populate_query_metrics: i8,

    /// Precondition selector, encoded as a [`CosmosPreconditionKind`]
    /// discriminant. Stored as a raw `i32` so an out-of-range host value is
    /// validated (not UB) before use.
    pub precondition_kind: i32,
    /// ETag for the precondition (counted UTF-8). Required iff
    /// `precondition_kind` is not `None`.
    pub precondition_etag: CosmosStringView,

    /// Per-call options. NULL = use driver/runtime defaults.
    pub options: *const CosmosOperationOptions,
    /// Stable PATCH tracking UUID (counted UTF-8). NULL/0 = generate one
    /// for this invocation.
    pub patch_tracking_id: CosmosStringView,
    /// Maximum number of PATCH tracking entries retained on the item. The
    /// oldest entry is evicted when full. `0` = use the driver default.
    pub patch_tracking_capacity: u16,
    /// Age-based retention window in whole seconds. Capacity pressure can
    /// evict an entry earlier. `0` = use the driver default.
    pub patch_tracking_retention_seconds: u32,
    /// Optional admission snapshot. Overrides the shared fields in `options`;
    /// `options.query_plan_mode` remains per submit. Borrowed only until submit returns.
    pub options_snapshot: *const OperationOptionsSnapshot,
}

// ─────────────────────────────────────────────────────────────────────────────
// Conversion: request → (CosmosOperation, OperationOptions)
// ─────────────────────────────────────────────────────────────────────────────

/// Holds the fully-built driver inputs ready to hand to a driver method.
pub(crate) struct BuiltRequest {
    pub(crate) snapshot: Option<OperationOptionsSnapshot>,
    pub(crate) operation: CosmosOperation,
    pub(crate) options: OperationOptions,
    pub(crate) patch_tracking_id: Option<PatchTrackingId>,
    /// Inbound continuation token (if the host supplied one). Threaded into
    /// [`azure_data_cosmos_driver::driver::CosmosDriver::plan_operation`] by
    /// the feed submit entry point; ignored by the singleton entry point.
    pub(crate) continuation: Option<ContinuationToken>,
    /// Plan-time options (e.g. maximum fan-out). Threaded into
    /// [`azure_data_cosmos_driver::driver::CosmosDriver::plan_operation`] by
    /// the feed submit entry point; ignored by the singleton entry point.
    pub(crate) plan_options: PlanOptions,
}

/// Validates `request` and builds the driver `CosmosOperation` +
/// `OperationOptions` (+ optional inbound continuation token).
///
/// # Safety
///
/// `request` must be non-NULL and all of its non-NULL pointer fields must
/// reference valid data (per the per-field contracts on
/// [`CosmosOperationRequest`]) for the duration of the call.
pub(crate) unsafe fn build_request(
    request: *const CosmosOperationRequest,
) -> Result<BuiltRequest, CosmosErrorCode> {
    // SAFETY: forwarded request allocation contract.
    unsafe { build_request_with_operation(request, None) }
}

pub(crate) unsafe fn build_request_with_operation(
    request: *const CosmosOperationRequest,
    operation: Option<CosmosOperation>,
) -> Result<BuiltRequest, CosmosErrorCode> {
    if request.is_null() {
        return Err(CosmosErrorCode::CosmosErrorCodeInvalidArgument);
    }
    // SAFETY: non-NULL checked; caller guarantees a valid struct.
    let req = unsafe { &*request };

    // SAFETY: request fields satisfy the caller's allocation contract.
    let operation = match operation {
        // SAFETY: forwarded request allocation contract.
        Some(operation) => unsafe { apply_inline_mutators(operation, req)? },
        // SAFETY: forwarded request allocation contract.
        None => unsafe { build_operation(req)? },
    };
    // SAFETY: tracking view satisfies the caller's allocation contract.
    let operation = unsafe {
        apply_patch_tracking_fields(
            operation,
            req.patch_tracking_id,
            req.patch_tracking_capacity,
            req.patch_tracking_retention_seconds,
        )
    }?;
    let (operation, patch_tracking_id) = resolve_patch_tracking_id(operation);

    // SAFETY: a non-NULL snapshot is a live handle borrowed for this call.
    let snapshot = unsafe { req.options_snapshot.as_ref() }.cloned();
    let options = if let Some(snapshot) = &snapshot {
        snapshot.options.clone()
    } else if req.options.is_null() {
        OperationOptions::default()
    } else {
        // SAFETY: non-NULL checked; caller guarantees a valid struct.
        unsafe { (*req.options).to_driver()? }
    };

    // SAFETY: continuation view remains readable for this call.
    let continuation = unsafe {
        optional_text(
            req.continuation_token,
            CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
        )
    }?
    .map(ContinuationToken::from_string);

    // A `max_fan_out` of 0 means "unset": fall back to the driver default. A
    // non-zero value opts into a broader (or narrower) fan-out.
    let plan_options = if req.options.is_null() {
        plan_options_from_max_fan_out(req.max_fan_out)
    } else {
        // SAFETY: non-NULL checked; caller guarantees a valid struct.
        unsafe { (*req.options).to_plan_options(req.max_fan_out)? }
    };

    Ok(BuiltRequest {
        snapshot,
        operation,
        options,
        patch_tracking_id,
        continuation,
        plan_options,
    })
}

fn resolve_patch_tracking_id(
    mut operation: CosmosOperation,
) -> (CosmosOperation, Option<PatchTrackingId>) {
    if operation.operation_type() != OperationType::Patch {
        return (operation, None);
    }
    let instructions = operation
        .body()
        .and_then(|body| serde_json::from_slice::<PatchInstructions>(body).ok());
    let requires_tracking = patch_requires_tracking(
        operation.patch_tracking_id().is_some(),
        instructions.as_ref(),
    );
    if !requires_tracking {
        return (operation, None);
    }

    let tracking_id = operation
        .patch_tracking_id()
        .unwrap_or_else(PatchTrackingId::new);
    operation = operation.with_patch_tracking_id(tracking_id);
    (operation, Some(tracking_id))
}

fn patch_requires_tracking(
    caller_supplied_tracking_id: bool,
    instructions: Option<&PatchInstructions>,
) -> bool {
    caller_supplied_tracking_id
        || instructions.is_some_and(|instructions| !instructions.is_retry_safe())
}

/// Builds just the [`CosmosOperation`] (factory + inline mutators) from a
/// validated request.
///
/// # Safety
///
/// See [`build_request`].
unsafe fn build_operation(
    req: &CosmosOperationRequest,
) -> Result<CosmosOperation, CosmosErrorCode> {
    use CosmosOperationKind as K;

    // Validate the host-supplied `kind` discriminant before materializing the
    // enum (the field is a raw `i32` to avoid UB on an out-of-range value).
    let kind = CosmosOperationKind::from_i32(req.kind)?;

    // Borrow the reference handles the kind needs. `require_*` enforces
    // strict scope checking — a kind that needs a container rejects a NULL
    // container, and (below) each factory ignores fields outside its scope
    // only after we've confirmed the in-scope ones are present.
    let op = match kind {
        K::CosmosOperationKindInvalid => {
            return Err(CosmosErrorCode::CosmosErrorCodeInvalidArgument)
        }

        // ── Account-scope ────────────────────────────────────────────────
        K::CosmosOperationKindCreateDatabase => {
            CosmosOperation::create_database(require_account(req)?)
        }
        K::CosmosOperationKindReadAllDatabases => {
            CosmosOperation::read_all_databases(require_account(req)?)
        }
        K::CosmosOperationKindQueryDatabases => {
            CosmosOperation::query_databases(require_account(req)?)
        }
        K::CosmosOperationKindQueryOffers => CosmosOperation::query_offers(require_account(req)?),
        K::CosmosOperationKindReadOffer => {
            // SAFETY: resource link is readable for this call.
            let link = unsafe { require_text(req.resource_link) }?;
            CosmosOperation::read_offer(require_account(req)?, link)
        }
        K::CosmosOperationKindReplaceOffer => {
            // SAFETY: resource link is readable for this call.
            let link = unsafe { require_text(req.resource_link) }?;
            CosmosOperation::replace_offer(require_account(req)?, link)
        }

        // ── Database-scope ───────────────────────────────────────────────
        K::CosmosOperationKindReadDatabase => {
            CosmosOperation::read_database(require_database(req)?)
        }
        K::CosmosOperationKindDeleteDatabase => {
            CosmosOperation::delete_database(require_database(req)?)
        }
        K::CosmosOperationKindCreateContainer => {
            CosmosOperation::create_container(require_database(req)?)
        }
        K::CosmosOperationKindReadAllContainers => {
            CosmosOperation::read_all_containers(require_database(req)?)
        }
        K::CosmosOperationKindQueryContainers => {
            CosmosOperation::query_containers(require_database(req)?)
        }

        // ── Container-scope ──────────────────────────────────────────────
        K::CosmosOperationKindReadContainer => {
            CosmosOperation::read_container(require_container(req)?)
        }
        K::CosmosOperationKindReplaceContainer => {
            CosmosOperation::replace_container(require_container(req)?)
        }
        K::CosmosOperationKindDeleteContainer => {
            CosmosOperation::delete_container(require_container(req)?)
        }
        K::CosmosOperationKindReadAllItems => {
            let container = require_container(req)?;
            let pk = require_partition_key(req)?;
            CosmosOperation::read_all_items(container, pk)
        }
        K::CosmosOperationKindReadAllItemsCrossPartition => {
            CosmosOperation::read_all_items_cross_partition(require_container(req)?)
        }
        K::CosmosOperationKindQueryItems => {
            let container = require_container(req)?;
            // SAFETY: all borrowed request fields remain live during conversion.
            let range = unsafe { request_feed_range(req, &container)? };
            CosmosOperation::query_items(container, Some(range))
        }
        K::CosmosOperationKindBatch => {
            let container = require_container(req)?;
            let pk = require_partition_key(req)?;
            CosmosOperation::batch(container, pk)
        }
        K::CosmosOperationKindDeleteByPartitionKey => {
            let container = require_container(req)?;
            let pk = require_partition_key(req)?;
            CosmosOperation::delete_by_partition_key(container, pk)
        }

        // ── Item-scope ───────────────────────────────────────────────────
        // SAFETY: request fields are readable for this call.
        K::CosmosOperationKindCreateItem => {
            CosmosOperation::create_item(unsafe { require_item_ref(req) }?)
        }
        // SAFETY: request fields are readable for this call.
        K::CosmosOperationKindReadItem => {
            CosmosOperation::read_item(unsafe { require_item_ref(req) }?)
        }
        // SAFETY: request fields are readable for this call.
        K::CosmosOperationKindUpsertItem => {
            CosmosOperation::upsert_item(unsafe { require_item_ref(req) }?)
        }
        // SAFETY: request fields are readable for this call.
        K::CosmosOperationKindReplaceItem => {
            CosmosOperation::replace_item(unsafe { require_item_ref(req) }?)
        }
        // SAFETY: request fields are readable for this call.
        K::CosmosOperationKindDeleteItem => {
            CosmosOperation::delete_item(unsafe { require_item_ref(req) }?)
        }
        // SAFETY: request fields are readable for this call.
        K::CosmosOperationKindPatchItem => {
            CosmosOperation::patch_item(unsafe { require_item_ref(req) }?)
        }
    };

    // SAFETY: caller contract on the request's pointer fields.
    unsafe { apply_inline_mutators(op, req) }
}

/// Applies the inline per-operation tweaks (body, session token, activity
/// id, max item count, precondition, patch attempts, metrics flags) carried
/// directly on the request struct.
///
/// The continuation token is **not** handled here: it is a planner input,
/// not an operation header, so the submit entry point threads it through
/// [`azure_data_cosmos_driver::driver::CosmosDriver::plan_operation`].
///
/// # Safety
///
/// See [`build_request`].
unsafe fn apply_inline_mutators(
    mut op: CosmosOperation,
    req: &CosmosOperationRequest,
) -> Result<CosmosOperation, CosmosErrorCode> {
    // Body.
    if req.body_len > 0 {
        if req.body.is_null() {
            return Err(CosmosErrorCode::CosmosErrorCodeInvalidArgument);
        }
        // SAFETY: body non-NULL and body_len valid per caller contract.
        let bytes = unsafe { std::slice::from_raw_parts(req.body, req.body_len) };
        op = op.with_body(bytes.to_vec());
    }

    // Session token.
    // SAFETY: view remains readable throughout the call.
    if let Some(token) = unsafe {
        optional_text(
            req.session_token,
            CosmosErrorCode::CosmosErrorCodeInvalidHeader,
        )
    }? {
        op = op.with_session_token(SessionToken::new(token));
    }

    // Activity id.
    // SAFETY: view remains readable throughout the call.
    if let Some(aid) = unsafe {
        optional_text(
            req.activity_id,
            CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
        )
    }? {
        op = op.with_activity_id(ActivityId::from_string(aid));
    }

    // Max item count (`< 0` = unset; `0` rejected — driver enforces NonZeroU32).
    if req.max_item_count >= 0 {
        let hint = if req.max_item_count == 0 {
            return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue);
        } else {
            // SAFETY-of-invariant: value is > 0 here.
            MaxItemCountHint::Limit(NonZeroU32::new(req.max_item_count as u32).unwrap())
        };
        op = op.with_max_item_count(hint);
    }

    // Precondition. Validate the host-supplied discriminant before
    // materializing the enum (the field is a raw `i32` to avoid UB).
    match CosmosPreconditionKind::from_i32(req.precondition_kind)? {
        CosmosPreconditionKind::CosmosPreconditionKindNone => {}
        CosmosPreconditionKind::CosmosPreconditionKindIfMatch => {
            // SAFETY: view remains readable throughout the call.
            let etag = unsafe {
                required_text(
                    req.precondition_etag,
                    CosmosErrorCode::CosmosErrorCodeInvalidHeader,
                )
            }?;
            op = op.with_precondition(Precondition::if_match(Etag::from(etag)));
        }
        CosmosPreconditionKind::CosmosPreconditionKindIfNoneMatch => {
            // SAFETY: view remains readable throughout the call.
            let etag = unsafe {
                required_text(
                    req.precondition_etag,
                    CosmosErrorCode::CosmosErrorCodeInvalidHeader,
                )
            }?;
            op = op.with_precondition(Precondition::if_none_match(Etag::from(etag)));
        }
    }

    // Patch attempts (`0` = unset).
    if req.patch_max_attempts > 0 {
        let n = NonZeroU8::new(req.patch_max_attempts)
            .ok_or(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)?;
        op = op.with_patch_max_attempts(n);
    }

    // Metrics flags (tri-state bools).
    if let Some(v) = decode_tristate_bool(req.populate_index_metrics)? {
        op = op.with_populate_index_metrics(v);
    }
    if let Some(v) = decode_tristate_bool(req.populate_query_metrics)? {
        op = op.with_populate_query_metrics(v);
    }

    Ok(op)
}

unsafe fn apply_patch_tracking_fields(
    mut operation: CosmosOperation,
    tracking_id: CosmosStringView,
    tracking_capacity: u16,
    tracking_retention_seconds: u32,
) -> Result<CosmosOperation, CosmosErrorCode> {
    if tracking_id.is_unset() && tracking_capacity == 0 && tracking_retention_seconds == 0 {
        return Ok(operation);
    }
    if operation.operation_type() != OperationType::Patch {
        return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue);
    }
    // SAFETY: tracking view remains readable for this call.
    let fields = unsafe {
        parse_patch_tracking_fields(tracking_id, tracking_capacity, tracking_retention_seconds)
    }?;
    if let Some(tracking_id) = fields.tracking_id {
        operation = operation.with_patch_tracking_id(tracking_id);
    }
    if let Some(capacity) = fields.tracking_capacity {
        operation = operation.with_patch_tracking_capacity(capacity);
    }
    if let Some(retention_seconds) = fields.tracking_retention_seconds {
        operation = operation.with_patch_tracking_retention_seconds(retention_seconds);
    }
    Ok(operation)
}

#[derive(Debug)]
struct ParsedPatchTrackingFields {
    tracking_id: Option<PatchTrackingId>,
    tracking_capacity: Option<NonZeroU16>,
    tracking_retention_seconds: Option<std::num::NonZeroU32>,
}

unsafe fn parse_patch_tracking_fields(
    tracking_id: CosmosStringView,
    tracking_capacity: u16,
    tracking_retention_seconds: u32,
) -> Result<ParsedPatchTrackingFields, CosmosErrorCode> {
    let tracking_id = if tracking_id.is_unset() {
        None
    } else {
        Some(
            // SAFETY: tracking view remains readable for this call.
            unsafe { require_text(tracking_id) }?
                .parse::<PatchTrackingId>()
                .map_err(|_| CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)?,
        )
    };
    Ok(ParsedPatchTrackingFields {
        tracking_id,
        tracking_capacity: NonZeroU16::new(tracking_capacity),
        tracking_retention_seconds: std::num::NonZeroU32::new(tracking_retention_seconds),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Strict-scope reference accessors
// ─────────────────────────────────────────────────────────────────────────────

fn require_account(
    req: &CosmosOperationRequest,
) -> Result<azure_data_cosmos_driver::models::AccountReference, CosmosErrorCode> {
    let inner = AccountRefHandle::from_ptr(req.account)
        .ok_or(CosmosErrorCode::CosmosErrorCodeInvalidArgument)?;
    Ok(inner.inner.clone())
}

fn require_database(
    req: &CosmosOperationRequest,
) -> Result<azure_data_cosmos_driver::models::DatabaseReference, CosmosErrorCode> {
    let inner = DatabaseRefHandle::from_ptr(req.database)
        .ok_or(CosmosErrorCode::CosmosErrorCodeInvalidArgument)?;
    Ok(inner.inner.clone())
}

fn require_container(req: &CosmosOperationRequest) -> Result<ContainerReference, CosmosErrorCode> {
    let inner = ContainerRefHandle::from_ptr(req.container)
        .ok_or(CosmosErrorCode::CosmosErrorCodeInvalidArgument)?;
    Ok(inner.inner.clone())
}

fn require_partition_key(req: &CosmosOperationRequest) -> Result<PartitionKey, CosmosErrorCode> {
    // Inline tagged-union path (preferred): assemble the partition key in one
    // shot from the components carried directly on the request, with no
    // builder/handle FFI round-trips.
    if !req.partition_key_components.is_null() && req.partition_key_len > 0 {
        // SAFETY: per the `CosmosOperationRequest` contract (see
        // `build_request`), `partition_key_components` points to
        // `partition_key_len` initialized components valid for this call.
        return unsafe {
            crate::partition_key::partition_key_from_components(
                req.partition_key_components,
                req.partition_key_len,
            )
        };
    }
    // Fallback: a pre-built `cosmos_partition_key_t` handle.
    let inner = PartitionKeyHandle::from_ptr(req.partition_key)
        .ok_or(CosmosErrorCode::CosmosErrorCodeInvalidArgument)?;
    Ok(inner.inner.clone())
}

/// Resolves mutually exclusive explicit bounds or a logical key.
///
/// # Safety
/// The request's range and partition-key inputs must remain readable for this call.
pub(crate) unsafe fn request_feed_range(
    req: &CosmosOperationRequest,
    container: &ContainerReference,
) -> Result<FeedRange, CosmosErrorCode> {
    let has_key = !req.partition_key.is_null() || req.partition_key_len > 0;
    if !req.feed_range.is_null() && has_key {
        return Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue);
    }
    validate_array(req.partition_key_components, req.partition_key_len)?;
    // SAFETY: a non-NULL range points to a readable caller-owned value.
    let bounds = unsafe { req.feed_range.as_ref() }
        // SAFETY: the caller keeps the range's counted views readable.
        .map(|range| unsafe { range.to_driver() })
        .transpose()?;
    if has_key {
        Ok(FeedRange::for_partition(
            require_partition_key(req)?,
            container.partition_key_definition(),
        ))
    } else {
        Ok(bounds.unwrap_or_else(FeedRange::full))
    }
}

/// Builds an [`ItemReference`] from `container` + `partition_key` + `item_id`,
/// rejecting a NULL in any of the three.
unsafe fn require_item_ref(req: &CosmosOperationRequest) -> Result<ItemReference, CosmosErrorCode> {
    let container = require_container(req)?;
    let pk = require_partition_key(req)?;
    // SAFETY: request input view remains readable for this call.
    let item_id = unsafe { require_text(req.item_id) }?;
    Ok(ItemReference::from_name(&container, pk, item_id))
}

// ─────────────────────────────────────────────────────────────────────────────
// String helpers
// ─────────────────────────────────────────────────────────────────────────────

/// Copies required identifiers or protocol tokens, rejecting embedded NUL.
unsafe fn require_text(view: CosmosStringView) -> Result<String, CosmosErrorCode> {
    // SAFETY: caller guarantees the view remains readable throughout the call.
    unsafe { required_text(view, CosmosErrorCode::CosmosErrorCodeInvalidOptionValue) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::partition_key::{
        CosmosPartitionKeyComponentKind, CosmosPartitionKeyComponentValue, CosmosStringView,
    };
    use crate::string::view;
    use azure_data_cosmos_driver::models::PatchOperation;

    #[test]
    fn supplied_id_opts_retry_safe_patch_into_tracking() {
        let instructions = PatchInstructions::new()
            .with_operation(PatchOperation::set("/name", serde_json::json!("after")));

        assert!(!patch_requires_tracking(false, Some(&instructions)));
        assert!(patch_requires_tracking(true, Some(&instructions)));
    }

    #[test]
    fn patch_tracking_fields_map_to_driver_operation() {
        let tracking_id = std::ffi::CString::new("7f5241c9-d7c2-4071-97a3-43bdebf6ef8f").unwrap();

        // SAFETY: tracking_id remains alive throughout parsing.
        let parsed =
            unsafe { parse_patch_tracking_fields(view(tracking_id.as_bytes()), 17, 23) }.unwrap();

        assert_eq!(
            parsed.tracking_id.unwrap().to_string(),
            "7f5241c9-d7c2-4071-97a3-43bdebf6ef8f"
        );
        assert_eq!(parsed.tracking_capacity, NonZeroU16::new(17));
        assert_eq!(
            parsed.tracking_retention_seconds,
            std::num::NonZeroU32::new(23)
        );
    }

    #[test]
    fn invalid_patch_tracking_id_is_rejected() {
        let tracking_id = std::ffi::CString::new("not-a-uuid").unwrap();
        // SAFETY: tracking_id remains alive throughout parsing.
        let result = unsafe { parse_patch_tracking_fields(view(tracking_id.as_bytes()), 0, 0) };

        assert_eq!(
            result.unwrap_err(),
            CosmosErrorCode::CosmosErrorCodeInvalidOptionValue
        );
    }

    #[test]
    fn patch_tracking_fields_are_rejected_for_non_patch_operation() {
        let operation = CosmosOperation::read_all_databases(
            azure_data_cosmos_driver::models::AccountReference::with_account_key(
                azure_core::http::Url::parse("https://localhost").unwrap(),
                "test-key",
            ),
        );

        // SAFETY: unset view has no allocation to read.
        let result =
            unsafe { apply_patch_tracking_fields(operation, CosmosStringView::default(), 17, 0) };

        assert_eq!(
            result.unwrap_err(),
            CosmosErrorCode::CosmosErrorCodeInvalidOptionValue
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn operation_request_abi_layout_is_stable() {
        use std::mem::{offset_of, size_of};

        assert_eq!(size_of::<CosmosOperationRequest>(), 232);
        assert_eq!(offset_of!(CosmosOperationRequest, options_snapshot), 224);
        assert_eq!(offset_of!(CosmosOperationRequest, kind), 0);
        assert_eq!(offset_of!(CosmosOperationRequest, account), 8);
        assert_eq!(offset_of!(CosmosOperationRequest, database), 16);
        assert_eq!(offset_of!(CosmosOperationRequest, container), 24);
        assert_eq!(offset_of!(CosmosOperationRequest, item_id), 32);
        assert_eq!(offset_of!(CosmosOperationRequest, resource_link), 48);
        assert_eq!(offset_of!(CosmosOperationRequest, partition_key), 64);
        assert_eq!(
            offset_of!(CosmosOperationRequest, partition_key_components),
            72
        );
        assert_eq!(offset_of!(CosmosOperationRequest, partition_key_len), 80);
        assert_eq!(offset_of!(CosmosOperationRequest, feed_range), 88);
        assert_eq!(offset_of!(CosmosOperationRequest, body), 96);
        assert_eq!(offset_of!(CosmosOperationRequest, body_len), 104);
        assert_eq!(offset_of!(CosmosOperationRequest, session_token), 112);
        assert_eq!(offset_of!(CosmosOperationRequest, activity_id), 128);
        assert_eq!(offset_of!(CosmosOperationRequest, continuation_token), 144);
        assert_eq!(offset_of!(CosmosOperationRequest, max_item_count), 160);
        assert_eq!(offset_of!(CosmosOperationRequest, max_fan_out), 164);
        assert_eq!(offset_of!(CosmosOperationRequest, patch_max_attempts), 168);
        assert_eq!(
            offset_of!(CosmosOperationRequest, populate_index_metrics),
            169
        );
        assert_eq!(
            offset_of!(CosmosOperationRequest, populate_query_metrics),
            170
        );
        assert_eq!(offset_of!(CosmosOperationRequest, precondition_kind), 172);
        assert_eq!(offset_of!(CosmosOperationRequest, precondition_etag), 176);
        assert_eq!(offset_of!(CosmosOperationRequest, options), 192);
        assert_eq!(offset_of!(CosmosOperationRequest, patch_tracking_id), 200);
        assert_eq!(
            offset_of!(CosmosOperationRequest, patch_tracking_capacity),
            216
        );
        assert_eq!(
            offset_of!(CosmosOperationRequest, patch_tracking_retention_seconds),
            220
        );
    }
    #[test]
    fn tristate_bool_decodes_sentinels() {
        assert_eq!(decode_tristate_bool(TRISTATE_UNSET), Ok(None));
        assert_eq!(decode_tristate_bool(TRISTATE_FALSE), Ok(Some(false)));
        assert_eq!(decode_tristate_bool(TRISTATE_TRUE), Ok(Some(true)));
    }

    #[test]
    fn inline_partition_key_preserves_embedded_nul() {
        let bytes = b"tenant\0admin";
        let components = [CosmosPartitionKeyComponent {
            kind: CosmosPartitionKeyComponentKind::STRING.0,
            value: CosmosPartitionKeyComponentValue {
                string_value: CosmosStringView {
                    data: bytes.as_ptr(),
                    len: bytes.len(),
                },
            },
        }];
        // SAFETY: all-zero bit patterns are valid for this pointer-and-integer
        // FFI input struct. The fields read by `require_partition_key` are set below.
        let mut request: CosmosOperationRequest = unsafe { std::mem::zeroed() };
        request.partition_key_components = components.as_ptr();
        request.partition_key_len = components.len();

        assert_eq!(
            require_partition_key(&request),
            Ok(PartitionKey::from("tenant\0admin".to_owned()))
        );
    }

    #[test]
    fn tristate_bool_rejects_out_of_range() {
        assert_eq!(
            decode_tristate_bool(3),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );
        assert_eq!(
            decode_tristate_bool(-1),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );
    }

    #[test]
    fn header_validation_accepts_visible_ascii() {
        assert!(header_name_is_valid("x-ms-custom"));
        assert!(header_value_is_valid("some value 123"));
        // Non-separator tchar punctuation is a valid token.
        assert!(header_name_is_valid("X-Foo_Bar.Baz!~"));
    }

    #[test]
    fn header_validation_rejects_empty_or_control_or_non_ascii() {
        // Empty / space-bearing names are rejected.
        assert!(!header_name_is_valid(""));
        assert!(!header_name_is_valid("bad name"));
        // RFC 7230 separators are not valid tchar and are rejected in names.
        assert!(!header_name_is_valid("bad:name"));
        assert!(!header_name_is_valid("bad/name"));
        assert!(!header_name_is_valid("bad(name)"));
        assert!(!header_name_is_valid("bad,name"));
        assert!(!header_name_is_valid("bad@name"));
        // Control characters are rejected in names and values.
        assert!(!header_name_is_valid("bad\nname"));
        assert!(!header_value_is_valid("bad\tvalue"));
        assert!(!header_value_is_valid("line\nbreak"));
        // Non-ASCII bytes are rejected in names and values.
        assert!(!header_name_is_valid("naïve"));
        assert!(!header_value_is_valid("café"));
    }

    #[test]
    fn opt_u32_treats_negative_as_unset() {
        assert_eq!(decode_opt_u32(-1), Ok(None));
        assert_eq!(decode_opt_u32(i64::MIN), Ok(None));
        assert_eq!(decode_opt_u32(0), Ok(Some(0)));
        assert_eq!(decode_opt_u32(7), Ok(Some(7)));
        assert_eq!(decode_opt_u32(i64::from(u32::MAX)), Ok(Some(u32::MAX)));
        assert_eq!(
            decode_opt_u32(i64::from(u32::MAX) + 1),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );
    }

    #[test]
    fn flat_groups_preserve_zero_and_validate_discriminants() {
        let mut options = cosmos_operation_options_default();
        options.throughput_bucket = 0;
        options.max_throttle_retry_count = i64::from(u32::MAX);
        options.max_throttle_retry_wait_time = CosmosDuration {
            is_set: 1,
            ..CosmosDuration::default()
        };
        options.max_failover_retry_count = i64::from(u32::MAX);
        options.max_session_retry_count = i64::from(u32::MAX);
        options.hedging_enabled = 1;
        options.availability_strategy = 2;
        options.hedge_threshold = CosmosDuration {
            is_set: 1,
            seconds: 0,
            nanoseconds: 1,
        };
        // SAFETY: default option arrays are NULL/0.
        let decoded = unsafe { options.to_driver() }.unwrap();
        assert_eq!(
            decoded.throughput_control.unwrap().throughput_bucket,
            Some(0)
        );
        assert_eq!(
            decoded
                .throttling_retry_options
                .as_ref()
                .unwrap()
                .max_retry_count,
            Some(u32::MAX)
        );
        assert_eq!(
            decoded
                .throttling_retry_options
                .unwrap()
                .max_retry_wait_time,
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(decoded.max_failover_retry_count, Some(u32::MAX));
        assert_eq!(decoded.max_session_retry_count, Some(u32::MAX));
        assert_eq!(decoded.hedging_enabled, Some(false));
        assert!(matches!(
            decoded.availability_strategy,
            Some(AvailabilityStrategy::Hedging(strategy))
                if strategy.threshold().get() == std::time::Duration::from_nanos(1)
        ));
        options.availability_strategy = 0;
        // SAFETY: arrays remain NULL/0.
        assert!(matches!(
            unsafe { options.to_driver() }
                .unwrap()
                .availability_strategy,
            Some(AvailabilityStrategy::Hedging(_))
        ));
        for (kind, threshold) in [(1, Some(1)), (2, None), (2, Some(0)), (3, None)] {
            options.availability_strategy = kind;
            options.hedge_threshold =
                threshold.map_or(CosmosDuration::default(), |nanos| CosmosDuration {
                    is_set: 1,
                    seconds: 0,
                    nanoseconds: nanos,
                });
            // SAFETY: arrays remain NULL/0.
            assert_eq!(
                unsafe { options.to_driver() }.unwrap_err(),
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue
            );
        }
    }

    #[test]
    fn exact_operation_durations_reject_invalid_payloads() {
        let invalid = CosmosDuration {
            is_set: 1,
            seconds: 0,
            nanoseconds: 1_000_000_000,
        };
        for field in 0..3 {
            let mut options = cosmos_operation_options_default();
            match field {
                0 => options.endpoint_unavailability_ttl = invalid,
                1 => options.max_throttle_retry_wait_time = invalid,
                _ => options.hedge_threshold = invalid,
            }
            // SAFETY: all borrowed inputs are unset.
            assert_eq!(
                unsafe { options.to_driver() }.unwrap_err(),
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue
            );
        }
    }

    #[test]
    fn explicit_empty_regions_clear_and_null_nonempty_is_rejected() {
        let region = CosmosStringView::default();
        // SAFETY: zero length never dereferences this valid pointer.
        assert_eq!(
            unsafe { decode_regions(&region, 0) }.unwrap(),
            Some(ExcludedRegions::new())
        );
        // SAFETY: invalid NULL/1 is rejected before any dereference.
        assert!(unsafe { decode_regions(std::ptr::null(), 1) }.is_err());
    }

    #[test]
    fn max_fan_out_maps_to_plan_options() {
        // Zero = unset => driver default.
        let default = PlanOptions::default().max_fan_out;
        assert_eq!(plan_options_from_max_fan_out(0).max_fan_out, default);
        // Non-zero = explicit opt-in.
        assert_eq!(plan_options_from_max_fan_out(1).max_fan_out, 1);
        assert_eq!(plan_options_from_max_fan_out(250).max_fan_out, 250);
        assert_eq!(
            plan_options_from_max_fan_out(u32::MAX).max_fan_out,
            u32::MAX
        );
    }

    #[test]
    fn read_consistency_strategy_maps_to_driver() {
        use CosmosReadConsistencyStrategy as S;
        assert_eq!(S::CosmosReadConsistencyStrategyUnset.to_driver(), Ok(None));
        assert_eq!(
            S::CosmosReadConsistencyStrategyDefault.to_driver(),
            Ok(Some(ReadConsistencyStrategy::Default))
        );
        assert_eq!(
            S::CosmosReadConsistencyStrategyEventual.to_driver(),
            Ok(Some(ReadConsistencyStrategy::Eventual))
        );
        assert_eq!(
            S::CosmosReadConsistencyStrategySession.to_driver(),
            Ok(Some(ReadConsistencyStrategy::Session))
        );
        assert_eq!(
            S::CosmosReadConsistencyStrategyGlobalStrong.to_driver(),
            Ok(Some(ReadConsistencyStrategy::GlobalStrong))
        );
        assert_eq!(
            S::CosmosReadConsistencyStrategyLatestCommitted.to_driver(),
            Ok(Some(ReadConsistencyStrategy::LatestCommitted))
        );
    }

    #[test]
    fn content_response_on_write_maps_to_driver() {
        use CosmosContentResponseOnWriteOpt as C;
        assert_eq!(
            C::CosmosContentResponseOnWriteOptUnset.to_driver(),
            Ok(None)
        );
        assert_eq!(
            C::CosmosContentResponseOnWriteOptDisabled.to_driver(),
            Ok(Some(ContentResponseOnWrite::Disabled))
        );
        assert_eq!(
            C::CosmosContentResponseOnWriteOptEnabled.to_driver(),
            Ok(Some(ContentResponseOnWrite::Enabled))
        );
    }

    #[test]
    fn patch_strategy_maps_to_driver() {
        use CosmosPatchStrategy as S;
        for (strategy, expected) in [
            (S::CosmosPatchStrategyUnset, None),
            (S::CosmosPatchStrategyAuto, Some(PatchStrategy::Auto)),
            (
                S::CosmosPatchStrategyClientSide,
                Some(PatchStrategy::ClientSide),
            ),
            (
                S::CosmosPatchStrategyServerSide,
                Some(PatchStrategy::ServerSide),
            ),
        ] {
            let mut options = cosmos_operation_options_default();
            options.patch_strategy = strategy as i32;
            // SAFETY: all pointer fields are NULL / len 0.
            let driver = unsafe { options.to_driver() }.expect("options convert");
            assert_eq!(driver.patch_strategy, expected);
        }
    }

    #[test]
    fn query_plan_mode_maps_to_driver() {
        use CosmosQueryPlanMode as M;
        for (mode, expected) in [
            (M::CosmosQueryPlanModeUnset, QueryPlanMode::LocalPreferred),
            (
                M::CosmosQueryPlanModeLocalPreferred,
                QueryPlanMode::LocalPreferred,
            ),
            (
                M::CosmosQueryPlanModeGatewayOnly,
                QueryPlanMode::GatewayOnly,
            ),
        ] {
            let mut options = cosmos_operation_options_default();
            options.query_plan_mode = mode as i32;
            let driver = options.to_plan_options(250).expect("options convert");
            assert_eq!(driver.query_plan_mode, expected);
            assert_eq!(driver.max_fan_out, 250);
            assert_eq!(driver.max_buffered_query_window, 1000);
        }
    }

    #[test]
    fn read_consistency_from_i32_validates_range() {
        use CosmosReadConsistencyStrategy as S;
        assert_eq!(S::from_i32(0), Ok(S::CosmosReadConsistencyStrategyUnset));
        assert_eq!(
            S::from_i32(4),
            Ok(S::CosmosReadConsistencyStrategyGlobalStrong)
        );
        assert_eq!(
            S::from_i32(5),
            Ok(S::CosmosReadConsistencyStrategyLatestCommitted)
        );
        assert_eq!(
            S::from_i32(6),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );
        assert_eq!(
            S::from_i32(-1),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );
    }

    #[test]
    fn content_response_from_i32_validates_range() {
        use CosmosContentResponseOnWriteOpt as C;
        assert_eq!(C::from_i32(0), Ok(C::CosmosContentResponseOnWriteOptUnset));
        assert_eq!(
            C::from_i32(2),
            Ok(C::CosmosContentResponseOnWriteOptEnabled)
        );
        assert_eq!(
            C::from_i32(3),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );
    }

    #[test]
    fn patch_strategy_from_i32_validates_range() {
        use CosmosPatchStrategy as S;
        assert_eq!(S::from_i32(0), Ok(S::CosmosPatchStrategyUnset));
        assert_eq!(S::from_i32(1), Ok(S::CosmosPatchStrategyAuto));
        assert_eq!(S::from_i32(2), Ok(S::CosmosPatchStrategyClientSide));
        assert_eq!(S::from_i32(3), Ok(S::CosmosPatchStrategyServerSide));
        assert_eq!(
            S::from_i32(4),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );
        assert_eq!(
            S::from_i32(-1),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );

        let mut options = cosmos_operation_options_default();
        options.patch_strategy = 4;
        // SAFETY: all pointer fields are NULL / len 0.
        assert!(matches!(
            unsafe { options.to_driver() },
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        ));
    }

    #[test]
    fn query_plan_mode_from_i32_validates_range() {
        use CosmosQueryPlanMode as M;
        assert_eq!(M::from_i32(0), Ok(M::CosmosQueryPlanModeUnset));
        assert_eq!(M::from_i32(1), Ok(M::CosmosQueryPlanModeLocalPreferred));
        assert_eq!(M::from_i32(2), Ok(M::CosmosQueryPlanModeGatewayOnly));
        assert_eq!(
            M::from_i32(3),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );

        let mut options = cosmos_operation_options_default();
        options.query_plan_mode = 3;
        // SAFETY: all pointer fields are NULL / len 0.
        assert!(matches!(
            unsafe { options.to_driver() },
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        ));
    }

    #[test]
    fn operation_kind_from_i32_validates_range() {
        use CosmosOperationKind as K;
        assert_eq!(K::from_i32(0), Ok(K::CosmosOperationKindInvalid));
        assert_eq!(K::from_i32(24), Ok(K::CosmosOperationKindPatchItem));
        assert_eq!(
            K::from_i32(25),
            Ok(K::CosmosOperationKindDeleteByPartitionKey)
        );
        assert_eq!(
            K::from_i32(26),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );
        assert_eq!(
            K::from_i32(-1),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );
    }

    #[test]
    fn precondition_kind_from_i32_validates_range() {
        use CosmosPreconditionKind as P;
        assert_eq!(P::from_i32(0), Ok(P::CosmosPreconditionKindNone));
        assert_eq!(P::from_i32(2), Ok(P::CosmosPreconditionKindIfNoneMatch));
        assert_eq!(
            P::from_i32(3),
            Err(CosmosErrorCode::CosmosErrorCodeInvalidOptionValue)
        );
    }

    #[test]
    fn options_default_is_all_unset() {
        let o = cosmos_operation_options_default();
        assert_eq!(
            o.read_consistency_strategy,
            CosmosReadConsistencyStrategy::CosmosReadConsistencyStrategyUnset as i32
        );
        assert_eq!(
            o.content_response_on_write,
            CosmosContentResponseOnWriteOpt::CosmosContentResponseOnWriteOptUnset as i32
        );
        assert_eq!(
            o.patch_strategy,
            CosmosPatchStrategy::CosmosPatchStrategyUnset as i32
        );
        assert_eq!(
            o.query_plan_mode,
            CosmosQueryPlanMode::CosmosQueryPlanModeUnset as i32
        );
        assert_eq!(o.session_capturing_disabled, TRISTATE_UNSET);
        assert_eq!(o.max_failover_retry_count, -1);
        assert_eq!(o.max_session_retry_count, -1);
        assert_eq!(o.end_to_end_timeout_ms, -1);
        assert_eq!(o.endpoint_unavailability_ttl.is_set, 0);
        assert!(o.excluded_regions.is_null());
        assert_eq!(o.excluded_regions_len, 0);
        assert!(o.custom_headers.is_null());
        assert_eq!(o.custom_headers_len, 0);
        assert_eq!(o.binary_encoding_enabled, TRISTATE_UNSET);
        assert_eq!(o.binary_encoding_request_text_response, TRISTATE_UNSET);
    }

    #[test]
    fn default_options_convert_to_empty_driver_options() {
        // An all-unset flat struct must produce a driver `OperationOptions`
        // with every field left at `None` (pure inherit).
        let o = cosmos_operation_options_default();
        // SAFETY: all pointer fields are NULL / len 0, so no dereference occurs.
        let driver = unsafe { o.to_driver() }.expect("default options convert");
        assert_eq!(driver.read_consistency_strategy, None);
        assert_eq!(driver.content_response_on_write, None);
        assert_eq!(driver.patch_strategy, None);
        assert_eq!(
            o.to_plan_options(0).unwrap().query_plan_mode,
            QueryPlanMode::LocalPreferred
        );
        assert_eq!(driver.session_capturing_disabled, None);
        assert_eq!(driver.max_failover_retry_count, None);
        assert_eq!(driver.max_session_retry_count, None);
        assert_eq!(driver.end_to_end_latency_policy, None);
        assert_eq!(driver.excluded_regions, None);
        assert!(driver.throughput_control.is_none());
        assert!(driver.binary_encoding.is_none());
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn operation_options_abi_layout_is_stable() {
        use std::mem::{offset_of, size_of};

        assert_eq!(size_of::<CosmosOperationOptions>(), 184);
        assert_eq!(
            offset_of!(CosmosOperationOptions, read_consistency_strategy),
            0
        );
        assert_eq!(
            offset_of!(CosmosOperationOptions, content_response_on_write),
            4
        );
        assert_eq!(offset_of!(CosmosOperationOptions, patch_strategy), 8);
        assert_eq!(
            offset_of!(CosmosOperationOptions, session_capturing_disabled),
            12
        );
        assert_eq!(
            offset_of!(CosmosOperationOptions, binary_encoding_enabled),
            96
        );
        assert_eq!(
            offset_of!(
                CosmosOperationOptions,
                binary_encoding_request_text_response
            ),
            97
        );
        assert_eq!(offset_of!(CosmosOperationOptions, query_plan_mode), 100);
        assert_eq!(
            offset_of!(CosmosOperationOptions, max_failover_retry_count),
            16
        );
        assert_eq!(
            offset_of!(CosmosOperationOptions, max_session_retry_count),
            24
        );
        assert_eq!(offset_of!(CosmosOperationOptions, throughput_bucket), 104);
        assert_eq!(offset_of!(CosmosOperationOptions, priority_level), 112);
        assert_eq!(
            offset_of!(CosmosOperationOptions, max_throttle_retry_count),
            120
        );
        assert_eq!(
            offset_of!(CosmosOperationOptions, max_throttle_retry_wait_time),
            128
        );
        assert_eq!(offset_of!(CosmosOperationOptions, hedging_enabled), 152);
        assert_eq!(
            offset_of!(CosmosOperationOptions, availability_strategy),
            156
        );
        assert_eq!(offset_of!(CosmosOperationOptions, hedge_threshold), 160);
    }

    #[test]
    fn binary_encoding_flags_convert_to_driver_option() {
        // enabled = true, request_text = true → the driver option is built with
        // both flags set. An FFI host that deals only in text can thus get a
        // binary wire and a text response without encoding anything itself.
        let mut o = cosmos_operation_options_default();
        o.binary_encoding_enabled = TRISTATE_TRUE;
        o.binary_encoding_request_text_response = TRISTATE_TRUE;
        // SAFETY: all pointer fields are NULL / len 0.
        let driver = unsafe { o.to_driver() }.expect("options convert");
        let be = driver.binary_encoding.expect("binary encoding set");
        assert!(be.enabled);
        assert!(be.request_text_response);
    }

    #[test]
    fn binary_encoding_enabled_without_text_response() {
        let mut o = cosmos_operation_options_default();
        o.binary_encoding_enabled = TRISTATE_TRUE;
        // request_text_response left unset → defaults to false.
        // SAFETY: all pointer fields are NULL / len 0.
        let driver = unsafe { o.to_driver() }.expect("options convert");
        let be = driver.binary_encoding.expect("binary encoding set");
        assert!(be.enabled);
        assert!(!be.request_text_response);
    }

    #[test]
    fn binary_encoding_unset_yields_no_option() {
        let o = cosmos_operation_options_default();
        // SAFETY: all pointer fields are NULL / len 0.
        let driver = unsafe { o.to_driver() }.expect("options convert");
        assert!(driver.binary_encoding.is_none());
    }

    #[test]
    fn text_response_is_honored_without_an_explicit_enabled_flag() {
        let mut o = cosmos_operation_options_default();
        o.binary_encoding_request_text_response = TRISTATE_TRUE;
        // SAFETY: all pointer fields are NULL / len 0.
        let driver = unsafe { o.to_driver() }.expect("options convert");
        let be = driver
            .binary_encoding
            .expect("an explicit text-response request must be carried through");
        assert!(be.request_text_response);
    }

    #[test]
    fn binary_encoding_explicit_false_is_honored() {
        // enabled = false is an *explicit* opt-out: it must produce
        // `Some(disabled)` so the driver forces binary off for this operation
        // rather than inheriting an account/runtime default (which `None` does).
        let mut o = cosmos_operation_options_default();
        o.binary_encoding_enabled = TRISTATE_FALSE;
        // request_text_response set but irrelevant when binary is off.
        o.binary_encoding_request_text_response = TRISTATE_TRUE;
        // SAFETY: all pointer fields are NULL / len 0.
        let driver = unsafe { o.to_driver() }.expect("options convert");
        let be = driver
            .binary_encoding
            .expect("explicit false must be honored as Some(disabled)");
        assert!(!be.enabled);
    }

    #[test]
    fn required_text_rejects_null() {
        assert_eq!(
            // SAFETY: NULL is rejected before reading.
            unsafe { require_text(CosmosStringView::default()) },
            Err(CosmosErrorCode::CosmosErrorCodeInvalidArgument)
        );
    }

    #[test]
    fn headers_validate_complete_values_and_own_copies() {
        let header_error = CosmosErrorCode::CosmosErrorCodeInvalidHeader;
        for (bytes, expected) in [
            (&b"abc\0invalid"[..], header_error),
            (
                &b"abc\0\xff"[..],
                CosmosErrorCode::CosmosErrorCodeInvalidUtf8,
            ),
        ] {
            for name_is_invalid in [true, false] {
                let headers = [CosmosHeaderKv {
                    name: view(if name_is_invalid { bytes } else { b"x-custom" }),
                    value: view(if name_is_invalid { b"value" } else { bytes }),
                }];
                // SAFETY: header array and bytes remain live throughout decoding.
                assert_eq!(
                    unsafe { decode_headers(headers.as_ptr(), 1) }.unwrap_err(),
                    expected
                );
            }
        }
        let headers = {
            let name = b"x-custom".to_vec();
            let value = b"full-value".to_vec();
            let entries = [CosmosHeaderKv {
                name: view(&name),
                value: view(&value),
            }];
            // SAFETY: array and both buffers remain live throughout decoding.
            unsafe { decode_headers(entries.as_ptr(), 1) }
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            headers.get(&HeaderName::from("x-custom")).unwrap(),
            &HeaderValue::from("full-value")
        );
        let empty: [CosmosHeaderKv; 0] = [];
        // SAFETY: zero-length arrays are not dereferenced; oversized metadata is rejected.
        unsafe {
            assert!(decode_headers(std::ptr::null(), 0).unwrap().is_none());
            assert!(decode_headers(empty.as_ptr(), 0)
                .unwrap()
                .unwrap()
                .is_empty());
            assert_eq!(
                decode_headers(std::ptr::null(), 1).unwrap_err(),
                CosmosErrorCode::CosmosErrorCodeInvalidArgument
            );
            assert_eq!(
                decode_headers(empty.as_ptr(), usize::MAX).unwrap_err(),
                CosmosErrorCode::CosmosErrorCodeInvalidArgument
            );
        }
    }

    #[test]
    fn excluded_regions_validate_every_entry_before_normalization() {
        for (input, expected) in [
            (
                view(b"East US\0invalid"),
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
            let regions = [view(b"West US"), input];
            // SAFETY: both views and the array remain live.
            assert_eq!(
                unsafe { decode_regions(regions.as_ptr(), 2) }.unwrap_err(),
                expected
            );
        }
        let regions = [view(b"East US")];
        // SAFETY: malformed metadata is rejected without reading.
        unsafe {
            assert_eq!(
                decode_regions(std::ptr::null(), 1).unwrap_err(),
                CosmosErrorCode::CosmosErrorCodeInvalidArgument
            );
            assert_eq!(
                decode_regions(regions.as_ptr(), usize::MAX).unwrap_err(),
                CosmosErrorCode::CosmosErrorCodeInvalidArgument
            );
        }
    }

    #[tokio::test]
    async fn built_request_owns_text_before_async_execution() {
        let built = {
            let account = AccountRefHandle {
                inner: azure_data_cosmos_driver::models::AccountReference::with_account_key(
                    azure_core::http::Url::parse("https://localhost").unwrap(),
                    "key",
                ),
            };
            let session = b"session-value".to_vec();
            let continuation = "é-continuation".as_bytes().to_vec();
            let region = b"East US".to_vec();
            let regions = [view(&region)];
            let mut options = cosmos_operation_options_default();
            options.excluded_regions = regions.as_ptr();
            options.excluded_regions_len = 1;
            // SAFETY: all-zero representation is valid for this integer-and-pointer request.
            let mut request: CosmosOperationRequest = unsafe { std::mem::zeroed() };
            request.kind = CosmosOperationKind::CosmosOperationKindReadAllDatabases as i32;
            request.account = &account;
            request.session_token = view(&session);
            request.continuation_token = view(&continuation);
            request.max_item_count = -1;
            request.options = &options;
            // SAFETY: all request inputs remain live until build_request returns.
            unsafe { build_request(&request) }.unwrap()
        };
        tokio::spawn(async move {
            assert_eq!(built.continuation.unwrap().as_str(), "é-continuation");
            assert_eq!(
                built
                    .operation
                    .request_headers()
                    .session_token
                    .as_ref()
                    .unwrap()
                    .as_str(),
                "session-value"
            );
            assert!(built.options.throughput_control.is_none());
            assert_eq!(
                built
                    .options
                    .excluded_regions
                    .unwrap()
                    .iter()
                    .cloned()
                    .collect::<Vec<_>>(),
                vec![Region::from("East US")]
            );
        })
        .await
        .unwrap();
    }

    #[test]
    fn offer_links_and_continuations_validate_complete_values() {
        let account = AccountRefHandle {
            inner: azure_data_cosmos_driver::models::AccountReference::with_account_key(
                azure_core::http::Url::parse("https://localhost").unwrap(),
                "key",
            ),
        };
        for (bytes, expected) in [
            (
                &b"offers/valid\0suffix"[..],
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
            ),
            (
                &b"offers/valid\0\xff"[..],
                CosmosErrorCode::CosmosErrorCodeInvalidUtf8,
            ),
        ] {
            // SAFETY: all-zero representation is valid for this integer-and-pointer request.
            let mut request: CosmosOperationRequest = unsafe { std::mem::zeroed() };
            request.kind = CosmosOperationKind::CosmosOperationKindReadOffer as i32;
            request.account = &account;
            request.resource_link = view(bytes);
            request.max_item_count = -1;
            // SAFETY: request inputs remain live throughout construction.
            assert!(matches!(unsafe { build_request(&request) }, Err(error) if error == expected));
            request.kind = CosmosOperationKind::CosmosOperationKindReadAllDatabases as i32;
            request.resource_link = CosmosStringView::default();
            request.continuation_token = view(bytes);
            // SAFETY: request inputs remain live throughout construction.
            assert!(matches!(unsafe { build_request(&request) }, Err(error) if error == expected));
        }
    }

    #[test]
    fn request_tokens_reject_nul_suffixes_and_invalid_utf8() {
        type SetText = fn(&mut CosmosOperationRequest, CosmosStringView);
        let setters: [(SetText, CosmosErrorCode); 3] = [
            (
                |r, s| r.session_token = s,
                CosmosErrorCode::CosmosErrorCodeInvalidHeader,
            ),
            (
                |r, s| r.activity_id = s,
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue,
            ),
            (
                |r, s| {
                    r.precondition_kind = 1;
                    r.precondition_etag = s;
                },
                CosmosErrorCode::CosmosErrorCodeInvalidHeader,
            ),
        ];
        for (set, nul_error) in setters {
            for (bytes, expected) in [
                (
                    &b"7f5241c9-d7c2-4071-97a3-43bdebf6ef8f\0junk"[..],
                    nul_error,
                ),
                (
                    &b"valid\0\xff"[..],
                    CosmosErrorCode::CosmosErrorCodeInvalidUtf8,
                ),
            ] {
                // SAFETY: request consists only of integers and pointers.
                let mut request: CosmosOperationRequest = unsafe { std::mem::zeroed() };
                request.max_item_count = -1;
                set(&mut request, view(bytes));
                let operation = CosmosOperation::read_all_databases(
                    azure_data_cosmos_driver::models::AccountReference::with_account_key(
                        azure_core::http::Url::parse("https://localhost").unwrap(),
                        "key",
                    ),
                );
                // SAFETY: all active views reference live literals.
                assert_eq!(
                    unsafe { apply_inline_mutators(operation, &request) }.unwrap_err(),
                    expected
                );
            }
        }
        // SAFETY: views reference live literals.
        unsafe {
            assert_eq!(
                require_text(view(b"doc\0suffix")).unwrap_err(),
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue
            );
            assert_eq!(
                parse_patch_tracking_fields(
                    view(b"7f5241c9-d7c2-4071-97a3-43bdebf6ef8f\0junk"),
                    0,
                    0
                )
                .unwrap_err(),
                CosmosErrorCode::CosmosErrorCodeInvalidOptionValue
            );
            assert_eq!(
                parse_patch_tracking_fields(
                    view(b"7f5241c9-d7c2-4071-97a3-43bdebf6ef8f\0\xff"),
                    0,
                    0
                )
                .unwrap_err(),
                CosmosErrorCode::CosmosErrorCodeInvalidUtf8
            );
        }
    }
}
