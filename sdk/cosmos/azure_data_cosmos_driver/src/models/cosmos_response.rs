// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Cosmos DB operation result types.

use crate::diagnostics::DiagnosticsContext;
use crate::models::{CosmosResponseHeaders, CosmosStatus, PatchTrackingId, ResponseBody};
use crate::options::Region;
use std::sync::Arc;

/// Wire-level payload of a Cosmos DB response — the response body plus the
/// parsed Cosmos-specific headers. This is the portion of a response that
/// is also meaningful on an [`CosmosError`](crate::error::CosmosError) (which keeps its
/// own copy of [`CosmosStatus`] and the operation
/// [`DiagnosticsContext`](crate::diagnostics::DiagnosticsContext)).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub(crate) struct CosmosResponsePayload {
    /// Response body, possibly composed of multiple byte slices.
    body: ResponseBody,

    /// Extracted Cosmos-specific headers.
    headers: CosmosResponseHeaders,
}

impl CosmosResponsePayload {
    /// Creates a new payload from a body and parsed headers.
    pub(crate) fn new(body: impl Into<ResponseBody>, headers: CosmosResponseHeaders) -> Self {
        Self {
            body: body.into(),
            headers,
        }
    }

    /// Returns a reference to the typed response body.
    pub(crate) fn body(&self) -> &ResponseBody {
        &self.body
    }

    /// Consumes the payload and returns the body.
    pub(crate) fn into_body(self) -> ResponseBody {
        self.body
    }

    /// Returns a reference to the extracted headers.
    pub(crate) fn headers(&self) -> &CosmosResponseHeaders {
        &self.headers
    }

    /// Transcodes any binary JSON body to text JSON in place.
    fn transcode_body_to_text(
        &mut self,
        utf8_decoding_mode: crate::options::Utf8DecodingMode,
    ) -> crate::error::Result<bool> {
        let body = std::mem::take(&mut self.body);
        let (body, invalid_utf8_was_recovered) =
            body.transcode_to_text_with_utf8_mode_and_recovery(utf8_decoding_mode)?;
        self.body = body;
        Ok(invalid_utf8_was_recovered)
    }
}
/// Result of a Cosmos DB operation.
///
/// Contains the response body (as a [`ResponseBody`] of one or more
/// reference-counted byte slices), relevant headers, and comprehensive status
/// information for the operation.
///
/// # Schema-Agnostic Design
///
/// The driver returns response bodies as raw bytes via [`ResponseBody`].
/// The higher-level SDK (e.g., `azure_data_cosmos`) handles deserialization into
/// typed structures. This allows the driver to be reused across different
/// serialization strategies.
///
/// # Example
///
/// ```ignore
/// let result = driver.execute_operation(/* ... */).await?;
///
/// let status = result.status();
/// println!("Status: {}", status);
/// println!("RU Charge: {}", result.headers().request_charge.unwrap_or_default().value());
/// if status.is_success() {
///     let body = result.into_body();
///     // Deserialize body...
/// }
/// ```
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct CosmosResponse {
    /// Wire-level payload (body + parsed headers).
    payload: CosmosResponsePayload,

    /// Operation status including HTTP status code and optional sub-status.
    status: CosmosStatus,

    /// Full diagnostics context for this operation.
    diagnostics: Arc<DiagnosticsContext>,

    /// Whether the terminal request used operation-specific fallback routing.
    routing_fallback: bool,

    serving_region: ServingRegion,
}

#[derive(Clone, Debug)]
enum ServingRegion {
    FromDiagnostics,
    // A prior hedge can remain in diagnostics even when the final endpoint has no region.
    Preserved(Option<Region>),
}

impl CosmosResponse {
    /// Creates a new `CosmosResponse`.
    ///
    /// This is typically called by the driver after completing an operation.
    /// The `body` may be supplied as raw bytes (e.g., `Vec<u8>`, `Bytes`) and
    /// will be wrapped as a single-part [`ResponseBody`].
    pub(crate) fn new(
        body: impl Into<ResponseBody>,
        headers: CosmosResponseHeaders,
        status: CosmosStatus,
        diagnostics: Arc<DiagnosticsContext>,
    ) -> Self {
        Self {
            payload: CosmosResponsePayload::new(body, headers),
            status,
            diagnostics,
            routing_fallback: false,
            serving_region: ServingRegion::FromDiagnostics,
        }
    }

    pub(crate) fn with_serving_region(mut self, region: Option<Region>) -> Self {
        self.serving_region = ServingRegion::Preserved(region);
        self
    }

    /// Records whether the terminal request used operation-specific fallback routing.
    pub(crate) fn with_routing_fallback(mut self, routing_fallback: bool) -> Self {
        self.routing_fallback = routing_fallback;
        self
    }

    /// Returns whether the terminal request used operation-specific fallback routing.
    pub(crate) fn routing_fallback(&self) -> bool {
        self.routing_fallback
    }

    /// Returns a reference to the wire-level payload (body + headers).
    pub(crate) fn payload(&self) -> &CosmosResponsePayload {
        &self.payload
    }

    /// Returns a reference to the typed response body.
    pub fn body(&self) -> &ResponseBody {
        self.payload.body()
    }

    /// Consumes the response and returns the body.
    pub fn into_body(self) -> ResponseBody {
        self.payload.into_body()
    }

    pub(crate) fn take_body(&mut self) -> ResponseBody {
        std::mem::take(&mut self.payload.body)
    }

    pub(crate) fn with_body(mut self, body: ResponseBody) -> Self {
        self.payload.body = body;
        self
    }

    /// Suppresses the response payload while preserving status, headers,
    /// diagnostics, and routing metadata.
    pub(crate) fn without_body(mut self) -> Self {
        self.payload.body = ResponseBody::NoPayload;
        self
    }

    pub(crate) fn transcode_body_to_text_with_utf8_mode(
        &mut self,
        utf8_decoding_mode: crate::options::Utf8DecodingMode,
    ) -> crate::error::Result<()> {
        let diagnostics = Arc::clone(&self.diagnostics);
        let invalid_utf8_was_recovered = self
            .payload
            .transcode_body_to_text(utf8_decoding_mode)
            .map_err(|error| {
                let diagnostics = Arc::new(diagnostics.clone_with_status(error.status()));
                crate::error::CosmosErrorBuilder::from_error(error)
                    .with_diagnostics(diagnostics)
                    .build()
            })?;
        if invalid_utf8_was_recovered {
            Arc::make_mut(&mut self.diagnostics).mark_invalid_utf8_recovered();
        }
        Ok(())
    }

    /// Returns a reference to the extracted headers.
    pub fn headers(&self) -> &CosmosResponseHeaders {
        self.payload.headers()
    }

    /// Returns the operation status.
    pub fn status(&self) -> CosmosStatus {
        self.status
    }

    /// Returns a cloned [`Arc`] handle to the diagnostics captured for this operation.
    ///
    /// Cloning the [`Arc`] is a cheap atomic increment, allowing the diagnostics
    /// to be retained alongside the response data when the [`CosmosResponse`] is
    /// consumed (for example, by [`into_body`](Self::into_body)). For read-only
    /// inspection, the returned handle derefs transparently to
    /// [`DiagnosticsContext`].
    pub fn diagnostics(&self) -> Arc<DiagnosticsContext> {
        Arc::clone(&self.diagnostics)
    }

    /// Returns a borrow of the diagnostics [`Arc`] without cloning it.
    pub fn diagnostics_ref(&self) -> &Arc<DiagnosticsContext> {
        &self.diagnostics
    }

    /// Returns the effective duplicate-suppression identity for a tracked PATCH.
    ///
    /// This includes IDs generated internally by the driver. It is `None` for
    /// operations that do not require PATCH tracking.
    pub fn patch_tracking_id(&self) -> Option<PatchTrackingId> {
        self.diagnostics.patch_tracking_id()
    }

    /// Returns the region that actually produced this response, if known.
    ///
    /// When a hedge wins and supplies the response, this is the winning region
    /// ([`HedgeDiagnostics::response_region()`]). Otherwise, including when the
    /// driver retries a read after a hedge, this is the final attempt's region.
    ///
    /// `None` when the response carries no attempt diagnostics, or when the
    /// final attempt recorded no region (for example a request sent to the
    /// region-less global account endpoint).
    ///
    /// This is the region a region-affine continuation token belongs to, so it
    /// is what callers pin subsequent pages of a change-feed chain to.
    ///
    /// [`HedgeDiagnostics::response_region()`]: crate::diagnostics::HedgeDiagnostics::response_region
    pub fn serving_region(&self) -> Option<Region> {
        if let ServingRegion::Preserved(region) = &self.serving_region {
            return region.clone();
        }
        let diagnostics = self.diagnostics_ref();
        match diagnostics
            .hedge_diagnostics()
            .and_then(|hedge| hedge.response_region())
        {
            Some(region) => Some(region.clone()),
            None => diagnostics.requests().last()?.region().cloned(),
        }
    }

    /// Prepends the per-request diagnostics from one or more prior
    /// attempts onto this response's diagnostics, returning the response
    /// with an aggregated [`DiagnosticsContext`].
    ///
    /// Used by the dataflow layer when an earlier attempt failed (for
    /// example, with `410` / `PARTITION_KEY_RANGE_GONE`) and a subsequent
    /// retry — which gets its own per-operation pipeline invocation and
    /// therefore its own diagnostics — ultimately succeeded. Without this,
    /// callers reading `response.diagnostics().request_count()` would only
    /// see the final successful attempt; the per-operation contract is
    /// "one operation = one [`DiagnosticsContext`] capturing **every**
    /// attempt", so we splice the prior attempts in.
    ///
    /// Aggregation uses [`DiagnosticsContext::aggregate_sub_operations`],
    /// which preserves insertion order — prior attempts come first,
    /// followed by this response's own attempts.
    pub(crate) fn with_aggregated_prior_diagnostics(
        mut self,
        prior: &[Arc<DiagnosticsContext>],
    ) -> Self {
        if prior.is_empty() {
            return self;
        }
        let mut sources: Vec<Arc<DiagnosticsContext>> = prior.to_vec();
        sources.push(Arc::clone(&self.diagnostics));
        if let Some(aggregated) = DiagnosticsContext::aggregate_sub_operations(&sources) {
            // Aggregation can select an earlier race that dispatched an alternate.
            self.serving_region = ServingRegion::Preserved(self.serving_region());
            self.diagnostics = Arc::new(aggregated);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics::DiagnosticsContextBuilder;
    use crate::models::{ActivityId, CosmosResponseHeaders, RequestCharge, SubStatusCode};
    use crate::options::DiagnosticsOptions;
    use azure_core::http::StatusCode;
    use std::sync::Arc;

    fn make_status(
        status_code: Option<StatusCode>,
        sub_status_code: Option<SubStatusCode>,
    ) -> CosmosStatus {
        CosmosStatus::from_parts(status_code.unwrap_or(StatusCode::Ok), sub_status_code)
    }

    fn make_diagnostics(
        status_code: Option<StatusCode>,
        sub_status_code: Option<SubStatusCode>,
    ) -> Arc<DiagnosticsContext> {
        let mut builder = DiagnosticsContextBuilder::new(
            ActivityId::new_uuid(),
            Arc::new(DiagnosticsOptions::default()),
        );
        if let Some(status) = status_code {
            builder.set_operation_status(status, sub_status_code);
        }
        Arc::new(builder.complete())
    }

    #[test]
    fn cosmos_response_accessors() {
        let headers = CosmosResponseHeaders {
            request_charge: Some(RequestCharge::new(5.5)),
            activity_id: Some(ActivityId::from_string("test-activity".to_string())),
            ..Default::default()
        };

        let result = CosmosResponse::new(
            b"{\"id\": \"test\"}".to_vec(),
            headers,
            make_status(Some(StatusCode::Ok), None),
            make_diagnostics(Some(StatusCode::Ok), None),
        );

        let status = result.status();
        assert_eq!(status.status_code(), StatusCode::Ok);
        assert!(status.is_success());
        assert!(status.sub_status().is_none());
        match result.body() {
            ResponseBody::Bytes(b) => assert_eq!(b.as_ref(), b"{\"id\": \"test\"}"),
            _ => panic!("expected Bytes variant"),
        }
        assert_eq!(
            result.headers().request_charge,
            Some(RequestCharge::new(5.5))
        );
    }

    #[test]
    fn cosmos_response_error_status() {
        let result = CosmosResponse::new(
            b"{}".to_vec(),
            CosmosResponseHeaders::new(),
            make_status(
                Some(StatusCode::TooManyRequests),
                Some(SubStatusCode::new(3200)),
            ),
            make_diagnostics(
                Some(StatusCode::TooManyRequests),
                Some(SubStatusCode::new(3200)),
            ),
        );

        let status = result.status();
        assert!(!status.is_success());
        assert!(status.is_throttled());
        assert_eq!(status, crate::error::status_codes::RU_BUDGET_EXCEEDED);
    }

    #[test]
    fn cosmos_response_accessors_created_status() {
        let headers = CosmosResponseHeaders {
            request_charge: Some(RequestCharge::new(1.0)),
            ..Default::default()
        };
        let result = CosmosResponse::new(
            b"body".to_vec(),
            headers,
            make_status(Some(StatusCode::Created), None),
            make_diagnostics(Some(StatusCode::Created), None),
        );

        match result.body() {
            ResponseBody::Bytes(b) => assert_eq!(b.as_ref(), b"body"),
            _ => panic!("expected Bytes variant"),
        }
        assert_eq!(result.status().status_code(), StatusCode::Created);
        assert!(result.status().sub_status().is_none());
        assert_eq!(
            result.headers().request_charge,
            Some(RequestCharge::new(1.0))
        );

        let body = result.into_body();
        let bytes = body.single().unwrap();
        assert_eq!(&bytes[..], b"body");
    }

    #[test]
    fn cosmos_response_status_accessor() {
        let status = make_status(
            Some(StatusCode::NotFound),
            Some(crate::error::status_codes::substatus::READ_SESSION_NOT_AVAILABLE),
        );
        let result = CosmosResponse::new(
            b"{}".to_vec(),
            CosmosResponseHeaders::new(),
            status,
            make_diagnostics(
                Some(StatusCode::NotFound),
                Some(crate::error::status_codes::substatus::READ_SESSION_NOT_AVAILABLE),
            ),
        );

        let result_status = result.status();
        assert_eq!(result_status.status_code(), StatusCode::NotFound);
        assert!(result_status.is_read_session_not_available());
        let diagnostics = result.diagnostics();
        let diagnostics_status = diagnostics.status().unwrap();
        assert_eq!(diagnostics_status.status_code(), StatusCode::NotFound);
    }

    #[test]
    fn transcode_failure_preserves_response_diagnostics() {
        let diagnostics = make_diagnostics(Some(StatusCode::Ok), None);
        let activity_id = diagnostics.activity_id().clone();
        let mut response = CosmosResponse::new(
            vec![crate::binary_json::PREAMBLE],
            CosmosResponseHeaders::new(),
            make_status(Some(StatusCode::Ok), None),
            diagnostics,
        );

        let error = response
            .transcode_body_to_text_with_utf8_mode(crate::options::Utf8DecodingMode::Lossy)
            .expect_err("a truncated binary response must fail transcoding");
        let error_diagnostics = error
            .diagnostics()
            .expect("transcoding errors must retain response diagnostics");

        assert_eq!(error_diagnostics.activity_id(), &activity_id);
        assert_eq!(error_diagnostics.status().copied(), Some(error.status()));
    }
}
