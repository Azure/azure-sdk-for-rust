// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Rewritten-query construction and response-envelope plumbing for the
//! cross-partition streaming `ORDER BY` pipeline.
//!
//! - **Request**: [`rewrite_query_body`] swaps only the `"query"` text for
//!   the Gateway's `QueryInfo::rewritten_query` (its resume-filter
//!   placeholder replaced with `true`), preserving `"parameters"`. On
//!   resume, [`with_resume_filter`] additionally inserts the .NET-compatible
//!   structured `"resumeFilter"` field — never rewriting the SQL or the
//!   caller's parameters.
//! - **Response**: [`parse_envelope_page`] parses a backend page into
//!   strict [`EnvelopeRow`]s (envelope shape `{"_rid", "orderByItems",
//!   "payload"}`), retaining text payloads verbatim and binary payloads as
//!   page-backed views.
//!   [`PageAggregator`] accumulates charge/diagnostics across pages, and
//!   [`PageAggregator::build_page`] emits pre-split standalone or contextual
//!   items, so the calling SDK reads each document without re-parsing an envelope.
//!
//! Backend continuations are never copied onto the emitted page's headers:
//! `OperationPlan::to_continuation_token` owns the client-issued token, and
//! a raw per-partition backend token would be meaningless to the caller.

use crate::driver::dataflow::{ItemView, PipelineBody, PipelineResponse};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::value::RawValue;

use crate::binary_json::reader::BinaryCursor;
use crate::diagnostics::{DiagnosticsContext, DiagnosticsContextBuilder};
use crate::models::{ActivityId, CosmosResponseHeaders, CosmosStatus, SessionToken};
use crate::options::DiagnosticsOptions;

use super::order_by::{self, OrderByItem, OrderByResumeValue};
use super::query_plan::SortOrder;

/// Placeholder emitted by the Gateway in rewritten streaming `ORDER BY`
/// queries so SDKs can inject a continuation resume filter.
const ORDER_BY_FILTER_PLACEHOLDER: &str = "{documentdb-formattableorderbyquery-filter}";

/// Produces the executable rewritten query used for a fresh range by replacing
/// every syntactic occurrence of the Gateway's filter placeholder with `true`,
/// never matching inside a SQL string literal, quoted identifier, or comment.
/// String literals honor Cosmos NoSQL's JSON-style backslash escapes (and
/// tolerate doubled quotes) so an escaped quote cannot desynchronize the scan.
pub(crate) fn rewritten_query_from_beginning(
    rewritten_query: &str,
) -> crate::error::Result<String> {
    let bytes = rewritten_query.as_bytes();
    let placeholder = ORDER_BY_FILTER_PLACEHOLDER.as_bytes();
    let mut offsets = Vec::new();
    let mut index = 0;
    let mut state = SqlScanState::Normal;

    while index < bytes.len() {
        match state {
            SqlScanState::Normal => {
                if bytes[index..].starts_with(placeholder) {
                    offsets.push(index);
                    index += placeholder.len();
                } else if bytes[index] == b'\'' {
                    state = SqlScanState::SingleQuoted;
                    index += 1;
                } else if bytes[index] == b'"' {
                    state = SqlScanState::DoubleQuoted;
                    index += 1;
                } else if bytes[index..].starts_with(b"--") {
                    state = SqlScanState::LineComment;
                    index += 2;
                } else if bytes[index..].starts_with(b"/*") {
                    state = SqlScanState::BlockComment;
                    index += 2;
                } else {
                    index += 1;
                }
            }
            // Cosmos NoSQL string literals use JSON-style backslash escapes
            // (`\'`, `\"`, `\\`), so a backslash always consumes the next
            // byte. Doubled quotes are also tolerated so the scanner stays
            // in sync with dialects (and this repo's own lexer) that use
            // them; both forms leave the scanner in the same state.
            SqlScanState::SingleQuoted => {
                if bytes[index] == b'\\' {
                    index += 2;
                } else if bytes[index] == b'\'' {
                    if bytes.get(index + 1) == Some(&b'\'') {
                        index += 2;
                    } else {
                        state = SqlScanState::Normal;
                        index += 1;
                    }
                } else {
                    index += 1;
                }
            }
            SqlScanState::DoubleQuoted => {
                if bytes[index] == b'\\' {
                    index += 2;
                } else if bytes[index] == b'"' {
                    if bytes.get(index + 1) == Some(&b'"') {
                        index += 2;
                    } else {
                        state = SqlScanState::Normal;
                        index += 1;
                    }
                } else {
                    index += 1;
                }
            }
            SqlScanState::LineComment => {
                if bytes[index] == b'\n' {
                    state = SqlScanState::Normal;
                }
                index += 1;
            }
            SqlScanState::BlockComment => {
                if bytes[index..].starts_with(b"*/") {
                    state = SqlScanState::Normal;
                    index += 2;
                } else {
                    index += 1;
                }
            }
        }
    }

    if offsets.is_empty() {
        return Ok(rewritten_query.to_owned());
    }
    let removed_per_placeholder = ORDER_BY_FILTER_PLACEHOLDER.len() - "true".len();
    let mut result =
        String::with_capacity(rewritten_query.len() - offsets.len() * removed_per_placeholder);
    let mut copied_through = 0;
    for offset in offsets {
        result.push_str(&rewritten_query[copied_through..offset]);
        result.push_str("true");
        copied_through = offset + ORDER_BY_FILTER_PLACEHOLDER.len();
    }
    result.push_str(&rewritten_query[copied_through..]);
    Ok(result)
}

#[derive(Clone, Copy)]
enum SqlScanState {
    Normal,
    SingleQuoted,
    DoubleQuoted,
    LineComment,
    BlockComment,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueryExecutionInfo {
    #[serde(default)]
    reverse_rid_enabled: bool,
    #[serde(default)]
    reverse_index_scan: bool,
}

/// Derives the backend's RID ordering for one resumed page. Modern backends
/// supply their index-scan direction; absent/legacy metadata falls back to the
/// first ORDER BY column, matching .NET and Java.
pub(crate) fn effective_rid_direction(
    headers: &CosmosResponseHeaders,
    first_direction: SortOrder,
) -> crate::error::Result<SortOrder> {
    let Some(raw) = headers.query_execution_info.as_deref() else {
        return Ok(first_direction);
    };
    let info: QueryExecutionInfo = serde_json::from_str(raw)
        .map_err(|source| body_error("failed to parse x-ms-cosmos-query-execution-info", source))?;
    if info.reverse_rid_enabled {
        Ok(first_direction)
    } else if info.reverse_index_scan {
        Ok(SortOrder::Descending)
    } else {
        Ok(SortOrder::Ascending)
    }
}

/// Replaces only the `"query"` field of a query operation's JSON body with
/// `rewritten_query`, preserving `"parameters"` (and any other field)
/// verbatim.
///
/// # Errors
///
/// Returns a typed error if `original_body` is missing, is not valid JSON,
/// or is not a JSON object (the query operation body is always expected to
/// be `{"query": ..., "parameters": [...]}`).
pub(crate) fn rewrite_query_body(
    original_body: Option<&[u8]>,
    rewritten_query: &str,
) -> crate::error::Result<Vec<u8>> {
    let mut value = parse_query_body(original_body)?;
    let obj = value
        .as_object_mut()
        .ok_or_else(|| body_error_msg("original query body is not a JSON object"))?;
    obj.insert(
        "query".to_owned(),
        serde_json::Value::String(rewritten_query.to_owned()),
    );
    serialize_query_body(&value, "failed to serialize rewritten query body")
}

/// Inserts the .NET-compatible structured `"resumeFilter"` field into an
/// already-rewritten query `body` (its `"query"` text already
/// placeholder-substituted with `true` by [`rewrite_query_body`]),
/// preserving `"query"`, the caller's `"parameters"`, and every other field
/// verbatim. Mirrors `SqlQuerySpec.resumeFilter`: the backend seeks to the
/// resume point with no SDK-side SQL rewriting and no generated parameters.
///
/// Rust persists one boundary per range and resumes each with `rid` present
/// and `exclude:false` (the .NET "target" partition style); the
/// already-emitted prefix of the boundary tie run is trimmed client-side
/// (see [`super::order_by::classify_row_vs_boundary`]).
///
/// # Errors
///
/// Returns a typed error if `body` is missing, is not valid JSON, or is not
/// a JSON object.
pub(crate) fn with_resume_filter(
    body: Option<&[u8]>,
    resume_values: &[OrderByResumeValue],
    rid: Option<&str>,
    exclude: bool,
) -> crate::error::Result<Vec<u8>> {
    let mut value = parse_query_body(body)?;
    let obj = value
        .as_object_mut()
        .ok_or_else(|| body_error_msg("query body is not a JSON object"))?;
    obj.insert(
        "resumeFilter".to_owned(),
        order_by::resume_filter_json(resume_values, rid, exclude),
    );
    serialize_query_body(&value, "failed to serialize query body with resume filter")
}

/// Parses a query operation's JSON body, erroring on a missing body or
/// invalid JSON.
fn parse_query_body(body: Option<&[u8]>) -> crate::error::Result<serde_json::Value> {
    let body = body.ok_or_else(|| {
        body_error_msg("cannot rewrite an ORDER BY query operation with no request body")
    })?;
    serde_json::from_slice(body)
        .map_err(|e| body_error("failed to parse original query body as JSON", e))
}

fn serialize_query_body(
    value: &serde_json::Value,
    error_message: &'static str,
) -> crate::error::Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|e| body_error(error_message, e))
}

/// One row parsed from a rewritten-envelope backend page, ready for the
/// merge heap. On the text path, `payload` retains the item's exact original
/// JSON bytes (via [`RawValue`]) rather than a re-serialized value, so the
/// emitted item is byte-identical to what the backend returned. On the
/// binary path, `payload` retains the complete page and the original value
/// span, since reference strings may point outside that span.
#[derive(Debug)]
pub(crate) struct EnvelopeRow {
    pub(crate) keys: Vec<OrderByItem>,
    pub(crate) rid: String,
    pub(crate) payload: EnvelopePayload,
}

#[derive(Debug)]
pub(crate) enum EnvelopePayload {
    Text(Box<RawValue>),
    Binary(ItemView),
}

/// A single rewritten-envelope item, as deserialized off the wire.
#[derive(Deserialize)]
struct EnvelopeItem {
    #[serde(rename = "_rid")]
    rid: Option<String>,
    #[serde(rename = "orderByItems")]
    order_by_items: Option<serde_json::Value>,
    payload: Box<RawValue>,
}

/// The standard Cosmos feed-response wire shape:
/// `{"_rid": ..., "Documents": [...], "_count": N}`. Every item is kept as
/// an owned [`RawValue`] so its exact bytes are available for
/// [`parse_envelope_item`] without a second parse-and-copy pass.
#[derive(Deserialize)]
struct RawFeedBody {
    #[serde(alias = "Documents")]
    documents: Vec<Box<RawValue>>,
}

/// Parses a child backend page's response body into envelope rows, in wire
/// order (the backend already returned them in this partition's local
/// sort order).
///
/// # Errors
///
/// Returns a typed [`crate::error::CosmosError`] with
/// [`crate::error::status_codes::SERVICE_ORDER_BY_ENVELOPE_INVALID`] for any malformed
/// envelope: a non-feed body shape, an item missing `payload` or a
/// non-empty `_rid`, or an `orderByItems` array whose length does not
/// match `order_by_column_count`.
pub(crate) fn parse_envelope_page(
    body: &PipelineBody,
    order_by_column_count: usize,
) -> crate::error::Result<Vec<EnvelopeRow>> {
    let bytes = match body {
        PipelineBody::NoPayload => return Ok(Vec::new()),
        PipelineBody::Bytes(b) => b.clone(),
        PipelineBody::Items(_) | PipelineBody::ContextualItems(_) => {
            return Err(envelope_error(
                "rewritten-query backend page returned an already-split `Items` body; \
                 expected a raw `Documents`-array feed body",
            ));
        }
    };
    if crate::binary_json::is_binary(&bytes) {
        return parse_binary_envelope_page(bytes, order_by_column_count);
    }
    let feed: RawFeedBody = serde_json::from_slice(&bytes).map_err(|e| {
        body_error(
            "failed to parse rewritten-query backend page as a feed body",
            e,
        )
    })?;
    feed.documents
        .into_iter()
        .map(|raw| parse_envelope_item(&raw, order_by_column_count))
        .collect()
}

fn parse_envelope_item(
    raw: &RawValue,
    order_by_column_count: usize,
) -> crate::error::Result<EnvelopeRow> {
    let item: EnvelopeItem = serde_json::from_str(raw.get())
        .map_err(|e| body_error("failed to parse rewritten envelope item", e))?;
    let rid = item
        .rid
        .filter(|s| !s.is_empty())
        .ok_or_else(|| envelope_error("rewritten envelope item is missing a non-empty `_rid`"))?;
    let order_by_items = item
        .order_by_items
        .ok_or_else(|| envelope_error("rewritten envelope item is missing `orderByItems`"))?;
    let keys = order_by::parse_order_by_items(&order_by_items, order_by_column_count)?;
    Ok(EnvelopeRow {
        keys,
        rid,
        payload: EnvelopePayload::Text(item.payload),
    })
}

fn parse_binary_envelope_page(
    page: bytes::Bytes,
    order_by_column_count: usize,
) -> crate::error::Result<Vec<EnvelopeRow>> {
    let mut cursor = BinaryCursor::new(&page).map_err(binary_page_error)?;
    let Some(mut root) = cursor.start_object(0).map_err(binary_page_error)? else {
        cursor.scan_value(0).map_err(binary_page_error)?;
        cursor.finish().map_err(binary_page_error)?;
        return Err(envelope_error(
            "rewritten-query backend page is not a feed body",
        ));
    };

    let mut documents = None;
    while cursor.next(&mut root).map_err(binary_page_error)? {
        let name = cursor.member_name(1).map_err(binary_page_error)?;
        if name == "Documents" || name == "documents" {
            if documents.is_some() {
                return Err(envelope_error(
                    "duplicate `Documents` in rewritten-query page",
                ));
            }
            let Some(mut array) = cursor.start_array(1).map_err(binary_page_error)? else {
                cursor.scan_value(1).map_err(binary_page_error)?;
                return Err(envelope_error(
                    "rewritten-query `Documents` is not an array",
                ));
            };
            let mut rows = Vec::new();
            while cursor.next(&mut array).map_err(binary_page_error)? {
                rows.push(parse_binary_envelope_item(
                    &mut cursor,
                    &page,
                    order_by_column_count,
                )?);
            }
            documents = Some(rows);
        } else {
            cursor.scan_value(1).map_err(binary_page_error)?;
        }
    }
    cursor.finish().map_err(binary_page_error)?;
    documents.ok_or_else(|| envelope_error("rewritten-query backend page is missing `Documents`"))
}

fn parse_binary_envelope_item(
    cursor: &mut BinaryCursor<'_>,
    page: &bytes::Bytes,
    order_by_column_count: usize,
) -> crate::error::Result<EnvelopeRow> {
    let Some(mut item) = cursor.start_object(2).map_err(binary_page_error)? else {
        cursor.scan_value(2).map_err(binary_page_error)?;
        return Err(envelope_error("rewritten envelope item is not an object"));
    };
    let mut rid = None;
    let mut order_by_items = None;
    let mut payload = None;
    let mut seen_rid = false;
    let mut seen_order_by_items = false;
    while cursor.next(&mut item).map_err(binary_page_error)? {
        let name = cursor.member_name(3).map_err(binary_page_error)?;
        match name.as_str() {
            "_rid" => {
                if seen_rid {
                    return Err(envelope_error("duplicate `_rid` in rewritten envelope"));
                }
                seen_rid = true;
                rid = match cursor.read_json_value(3).map_err(binary_page_error)? {
                    serde_json::Value::String(value) => Some(value),
                    serde_json::Value::Null => None,
                    _ => return Err(envelope_error("rewritten envelope `_rid` is not a string")),
                };
            }
            "orderByItems" => {
                if seen_order_by_items {
                    return Err(envelope_error(
                        "duplicate `orderByItems` in rewritten envelope",
                    ));
                }
                seen_order_by_items = true;
                let value = cursor.read_json_value(3).map_err(binary_page_error)?;
                order_by_items = (!value.is_null()).then_some(value);
            }
            "payload" => {
                if payload.is_some() {
                    return Err(envelope_error("duplicate `payload` in rewritten envelope"));
                }
                let range = cursor.scan_value(3).map_err(binary_page_error)?;
                payload = Some(ItemView::from_binary_page(page.clone(), range)?);
            }
            _ => {
                cursor.scan_value(3).map_err(binary_page_error)?;
            }
        }
    }

    let rid = rid
        .filter(|rid| !rid.is_empty())
        .ok_or_else(|| envelope_error("rewritten envelope item is missing a non-empty `_rid`"))?;
    let order_by_items = order_by_items
        .ok_or_else(|| envelope_error("rewritten envelope item is missing `orderByItems`"))?;
    let keys = order_by::parse_order_by_items(&order_by_items, order_by_column_count)?;
    let payload =
        payload.ok_or_else(|| envelope_error("rewritten envelope item is missing `payload`"))?;
    Ok(EnvelopeRow {
        keys,
        rid,
        payload: EnvelopePayload::Binary(payload),
    })
}

fn binary_page_error(source: crate::binary_json::BinaryError) -> crate::error::CosmosError {
    crate::error::CosmosError::builder()
        .with_status(crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
        .with_message("failed to scan binary ORDER BY envelope")
        .with_source(source)
        .build()
}

/// Peak-memory bound on per-page diagnostics contexts retained by a single
/// [`PageAggregator`]. A selective ORDER BY can follow many empty-but-continuing
/// backend pages before one output page is emitted, so the retained set is
/// folded at this size instead of only at `build_page`.
const MAX_RETAINED_DIAGNOSTICS_SOURCES: usize = 32;

/// Preserves session progress across all pages contributing to one emitted page.
pub(crate) fn merge_session_token(
    current: &mut Option<SessionToken>,
    next: Option<&SessionToken>,
) -> crate::error::Result<()> {
    if let Some(next) = next {
        *current = Some(match current.as_ref() {
            Some(current) => current.merge(next)?,
            None => next.clone(),
        });
    }
    Ok(())
}

/// Accumulates request charge and diagnostics across every backend page
/// consumed while assembling one emitted output page, then reconstructs a
/// single [`PipelineResponse`] carrying only the raw payload items.
pub(crate) struct PageAggregator {
    request_charge: crate::models::RequestCharge,
    diagnostics_sources: Vec<Arc<DiagnosticsContext>>,
    activity_id: Option<ActivityId>,
    session_token: Option<SessionToken>,
    index_metrics: Option<String>,
    query_metrics: Option<String>,
    status: CosmosStatus,
    /// Whether [`build_page`](Self::build_page) emits the synthetic envelope as
    /// Cosmos binary JSON. Derived from the negotiated operation by the owning
    /// node, never from the bytes of an absorbed page.
    emit_binary: bool,
}

impl PageAggregator {
    /// Creates an aggregator emitting binary when the operation hands binary
    /// back to the caller (see [`CosmosOperation::emits_binary_payload`]) — not
    /// [`negotiates_binary_response`], which is the encoding asked of the
    /// service. The two differ under `request_text_response`, where the wire
    /// stays binary but merged items must be emitted as text.
    ///
    /// [`CosmosOperation::emits_binary_payload`]: crate::models::CosmosOperation::emits_binary_payload
    /// [`negotiates_binary_response`]: crate::models::CosmosOperation::negotiates_binary_response
    pub(crate) fn new(emit_binary: bool) -> Self {
        Self {
            request_charge: crate::models::RequestCharge::default(),
            diagnostics_sources: Vec::new(),
            activity_id: None,
            session_token: None,
            index_metrics: None,
            query_metrics: None,
            status: CosmosStatus::new(azure_core::http::StatusCode::Ok),
            emit_binary,
        }
    }

    pub(crate) fn seed_session_token(&mut self, session_token: Option<SessionToken>) {
        self.session_token = session_token;
    }

    pub(crate) fn session_token(&self) -> Option<&SessionToken> {
        self.session_token.as_ref()
    }

    /// Folds one consumed backend page's headers/diagnostics/status into
    /// the running aggregate. The *last* absorbed response's activity ID
    /// and status win (matching how a single multi-page fetch already
    /// surfaces "the most recent" status to callers). Query/index metrics
    /// retain the latest non-empty service-formatted value; request charge is
    /// summed across every absorbed response.
    pub(crate) fn absorb(&mut self, response: &PipelineResponse) -> crate::error::Result<()> {
        self.absorb_session_token(response).map_err(|error| {
            let mut diagnostics = super::recovery_diagnostics::RecoveryDiagnostics::default();
            diagnostics.absorb(Some(response.diagnostics()));
            diagnostics.attach_error(error)
        })?;
        self.absorb_validated(response);
        Ok(())
    }

    /// Commits session progress even when the page body later fails validation.
    pub(crate) fn absorb_session_token(
        &mut self,
        response: &PipelineResponse,
    ) -> crate::error::Result<()> {
        merge_session_token(
            &mut self.session_token,
            response.headers().session_token.as_ref(),
        )
    }

    /// Records a validated page whose session token has already been merged.
    pub(crate) fn absorb_validated(&mut self, response: &PipelineResponse) {
        let charge = response.headers().request_charge.unwrap_or_default();
        self.request_charge = self.request_charge + charge;
        self.diagnostics_sources.push(response.diagnostics());
        if let Some(id) = &response.headers().activity_id {
            self.activity_id = Some(id.clone());
        }
        if let Some(metrics) = response
            .headers()
            .index_metrics
            .as_ref()
            .filter(|metrics| !metrics.is_empty())
        {
            self.index_metrics = Some(metrics.clone());
        }
        if let Some(metrics) = response
            .headers()
            .query_metrics
            .as_ref()
            .filter(|metrics| !metrics.is_empty())
        {
            self.query_metrics = Some(metrics.clone());
        }
        self.status = response.status();
        if self.diagnostics_sources.len() >= MAX_RETAINED_DIAGNOSTICS_SOURCES {
            self.fold_diagnostics();
        }
    }

    /// Collapses the retained per-page contexts into one, bounding peak memory
    /// while keeping attempt counts exact: a folded context reports its true
    /// total via `request_count()`, so a later fold sums originals rather than
    /// retained records.
    fn fold_diagnostics(&mut self) {
        if self.diagnostics_sources.len() < 2 {
            return;
        }
        if let Some(folded) =
            DiagnosticsContext::aggregate_sub_operations(&self.diagnostics_sources)
        {
            self.diagnostics_sources.clear();
            self.diagnostics_sources.push(Arc::new(folded));
        }
    }

    pub(crate) fn attach_error(
        self,
        error: crate::error::CosmosError,
    ) -> crate::error::CosmosError {
        let mut diagnostics = super::recovery_diagnostics::RecoveryDiagnostics::default();
        for source in self.diagnostics_sources {
            diagnostics.absorb(Some(source));
        }
        diagnostics.attach_error(error)
    }

    /// Prepares one payload for the private output page.
    ///
    /// Binary payloads keep their original page and byte span until final
    /// materialization. Text payloads use the operation's output encoding.
    ///
    /// This is deliberately separate from [`build_page`](Self::build_page) so
    /// the caller can encode an item *before* committing to having emitted it.
    /// A caller that advanced its continuation state first would be unable to
    /// resume from a failure here: the row it lost is already behind the
    /// resume boundary.
    ///
    /// # Errors
    ///
    /// Returns an error if `payload` cannot be encoded to Cosmos binary JSON.
    pub(crate) fn encode_item(
        &self,
        index: usize,
        payload: &EnvelopePayload,
    ) -> crate::error::Result<ItemView> {
        if let EnvelopePayload::Binary(item) = payload {
            return Ok(item.clone());
        }
        let EnvelopePayload::Text(payload) = payload else {
            unreachable!("binary payload was handled above")
        };
        let text = payload.get().as_bytes();
        if !self.emit_binary {
            return Ok(ItemView::standalone(bytes::Bytes::copy_from_slice(text)));
        }
        crate::binary_json::transcode_to_binary(text)
            .map(bytes::Bytes::from)
            .map(ItemView::standalone)
            .map_err(|e| {
                // The payload reached here as a `RawValue`, which only checks
                // that the bytes are *syntactically* JSON — it does not walk
                // the document. So this is not "the bytes were already
                // validated"; it is the narrower claim that every value the
                // binary encoder can be handed here also round-tripped through
                // `binary_json::decode`, whose limits the encoder now matches.
                // A failure therefore indicates a driver-side encoder gap, not
                // a malformed service response, and is not retriable.
                crate::error::CosmosError::builder()
                    .with_status(crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
                    .with_message(format!(
                        "failed to re-encode merged ORDER BY item {index} to binary: {e}"
                    ))
                    .with_source(e)
                    .build()
            })
    }

    /// Builds the emitted page from the aggregate and ordered item views.
    ///
    /// The body is a [`PipelineBody::ContextualItems`] if any item retains
    /// its source page; otherwise it is [`PipelineBody::Items`]. Binary views
    /// are materialized into the output encoding at the public boundary.
    ///
    /// Preparing text payloads can fail in `encode_item`, before the caller
    /// commits a row. Final materialization can fail after the root commits
    /// progress; that failure poisons further execution and continuation capture.
    ///
    /// It's valid for no backend page to have been absorbed (page
    /// assembled entirely from previously-buffered rows); it then reports
    /// zero charge and a fresh, empty [`DiagnosticsContext`].
    pub(crate) fn build_page(self, items: Vec<ItemView>) -> PipelineResponse {
        let diagnostics = DiagnosticsContext::aggregate_sub_operations(&self.diagnostics_sources)
            .map(Arc::new)
            .unwrap_or_else(empty_diagnostics);

        let headers = CosmosResponseHeaders {
            activity_id: self.activity_id,
            request_charge: Some(self.request_charge),
            session_token: self.session_token,
            item_count: Some(items.len() as u32),
            index_metrics: self.index_metrics,
            query_metrics: self.query_metrics,
            // Omitted: `continuation` (owned by
            // `OperationPlan::to_continuation_token`) and `etag` (not
            // meaningful once pages are interleaved).
            ..Default::default()
        };

        PipelineResponse::new(
            PipelineBody::from_item_views(items),
            headers,
            self.status,
            diagnostics,
        )
    }
}

/// A fresh, empty [`DiagnosticsContext`] for a page needing no new backend
/// fetch. Uses a new activity ID since it corresponds to no real request.
fn empty_diagnostics() -> Arc<DiagnosticsContext> {
    let mut builder = DiagnosticsContextBuilder::new(
        ActivityId::new_uuid(),
        Arc::new(DiagnosticsOptions::default()),
    );
    builder.set_operation_status(azure_core::http::StatusCode::Ok, None);
    Arc::new(builder.complete())
}

/// Decodes a Cosmos binary JSON feed page to text, passing a text page through
/// unchanged (allocation-free — `Bytes::clone` is a refcount bump).
///
/// The single choke point every raw-feed consumer shares, so each is
/// binary-correct by construction rather than by convention.
pub(crate) fn normalize_page_body(bytes: &bytes::Bytes) -> crate::error::Result<bytes::Bytes> {
    if !crate::binary_json::is_binary(bytes) {
        return Ok(bytes.clone());
    }
    crate::binary_json::transcode_to_text(bytes)
        .map(bytes::Bytes::from)
        .map_err(|source| {
            crate::error::CosmosError::builder()
                .with_status(crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
                .with_message("failed to transcode binary query page to text JSON")
                .with_source(source)
                .build()
        })
}

fn envelope_error(message: impl Into<std::borrow::Cow<'static, str>>) -> crate::error::CosmosError {
    crate::error::CosmosError::builder()
        .with_status(crate::error::status_codes::SERVICE_ORDER_BY_ENVELOPE_INVALID)
        .with_message(message)
        .build()
}

fn body_error(message: &'static str, source: serde_json::Error) -> crate::error::CosmosError {
    crate::error::CosmosError::builder()
        .with_status(crate::error::status_codes::SERVICE_ORDER_BY_ENVELOPE_INVALID)
        .with_message(message)
        .with_source(source)
        .build()
}

fn body_error_msg(message: &'static str) -> crate::error::CosmosError {
    crate::error::CosmosError::builder()
        .with_status(crate::error::status_codes::SERVICE_ORDER_BY_ENVELOPE_INVALID)
        .with_message(message)
        .build()
}

#[cfg(test)]
#[path = "query_response_parsing_tests.rs"]
mod parsing_tests;

#[cfg(test)]
mod tests {
    use std::{
        hint::black_box,
        time::{Duration, Instant},
    };

    use super::*;
    use crate::binary_json::{markers, PREAMBLE};
    use crate::diagnostics::{
        ExecutionContext, HedgeDiagnostics, HedgingStrategyConfig, PipelineKind,
        TransportHttpVersion, TransportKind, TransportSecurity,
    };
    use crate::driver::dataflow::mocks::{self, response};
    use crate::driver::routing::CosmosEndpoint;
    use crate::models::RequestCharge;
    use crate::options::{DiagnosticsVerbosity, HedgeThreshold, Region};
    use azure_core::http::StatusCode;

    fn binary_string(value: &str) -> Vec<u8> {
        let mut bytes = vec![markers::ENCODED_STRING_LENGTH_MIN + value.len() as u8];
        bytes.extend_from_slice(value.as_bytes());
        bytes
    }

    fn binary_object(fields: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, value) in fields {
            body.extend(binary_string(name));
            body.extend(value);
        }
        let mut bytes = vec![
            markers::OBJ_LC1,
            u8::try_from(body.len()).unwrap(),
            u8::try_from(fields.len()).unwrap(),
        ];
        bytes.extend(body);
        bytes
    }

    fn binary_array(items: &[Vec<u8>]) -> Vec<u8> {
        let body: Vec<u8> = items.iter().flatten().copied().collect();
        let mut bytes = vec![
            markers::ARR_LC1,
            u8::try_from(body.len()).unwrap(),
            u8::try_from(items.len()).unwrap(),
        ];
        bytes.extend(body);
        bytes
    }

    fn binary_envelope(payloads: &[Vec<u8>]) -> Vec<u8> {
        let items: Vec<_> = payloads
            .iter()
            .map(|payload| {
                binary_object(&[
                    ("_rid", binary_string("row")),
                    (
                        "orderByItems",
                        binary_array(&[binary_object(&[("item", vec![1])])]),
                    ),
                    ("payload", payload.clone()),
                ])
            })
            .collect();
        let mut page = vec![PREAMBLE];
        page.extend(binary_object(&[
            ("_rid", binary_string("root")),
            ("Documents", binary_array(&items)),
            ("_count", vec![payloads.len() as u8]),
        ]));
        page
    }

    #[test]
    fn rewrite_query_body_replaces_query_and_preserves_parameters() {
        let original = br#"{"query":"SELECT * FROM c","parameters":[{"name":"@p","value":1}]}"#;
        let rewritten = rewrite_query_body(Some(original), "SELECT c._rid FROM c").unwrap();
        let value: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(value["query"], "SELECT c._rid FROM c");
        assert_eq!(value["parameters"][0]["name"], "@p");
        assert_eq!(value["parameters"][0]["value"], 1);
    }

    #[test]
    fn with_resume_filter_inserts_target_style_filter_and_preserves_caller_parameters() {
        // The caller's query text and parameters are untouched; the resume
        // point is a top-level structured `resumeFilter` (rid present,
        // exclude false), never SDK-generated SQL or parameters.
        let plain = br#"{"query":"SELECT c._rid FROM c WHERE true","parameters":[{"name":"@p","value":1}]}"#;
        let resume = [
            OrderByResumeValue::Number {
                value: 9_007_199_254_740_993_i64.into(),
            },
            OrderByResumeValue::String {
                value: "a' OR 1=1".to_owned(),
            },
        ];
        let body = with_resume_filter(Some(plain), &resume, Some("rid-1"), false).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        // Caller query and parameters are byte-for-byte preserved.
        assert_eq!(value["query"], "SELECT c._rid FROM c WHERE true");
        assert_eq!(
            value["parameters"],
            serde_json::json!([{"name": "@p", "value": 1}]),
            "caller parameters must be preserved with nothing appended"
        );
        // The resume filter is the .NET structured shape; the exact integer
        // survives the JSON round-trip and the adversarial string is a plain
        // value (never interpolated into SQL).
        assert_eq!(
            value["resumeFilter"],
            serde_json::json!({
                "value": [9_007_199_254_740_993_i64, "a' OR 1=1"],
                "rid": "rid-1",
                "exclude": false,
            })
        );
    }

    #[test]
    fn with_resume_filter_creates_no_parameters_array_and_omits_absent_rid() {
        let plain = br#"{"query":"SELECT 1"}"#;
        let body =
            with_resume_filter(Some(plain), &[OrderByResumeValue::Null], None, true).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            value.get("parameters").is_none(),
            "no parameters must be synthesized when the caller had none"
        );
        assert_eq!(
            value["resumeFilter"],
            serde_json::json!({"value": [null], "exclude": true})
        );
        assert!(
            value["resumeFilter"].get("rid").is_none(),
            "an absent rid must be omitted from the wire filter"
        );
    }

    #[test]
    fn rewritten_query_from_beginning_replaces_order_by_filter_placeholder() {
        let rewritten = "SELECT * FROM c WHERE {documentdb-formattableorderbyquery-filter}";
        assert_eq!(
            rewritten_query_from_beginning(rewritten).unwrap(),
            "SELECT * FROM c WHERE true"
        );
    }

    #[test]
    fn rewritten_query_from_beginning_preserves_query_without_placeholder() {
        let rewritten = "SELECT * FROM c";
        assert_eq!(
            rewritten_query_from_beginning(rewritten).unwrap(),
            rewritten
        );
    }

    #[test]
    fn rewritten_query_from_beginning_preserves_placeholder_in_literals_and_comments() {
        let rewritten = "SELECT * FROM c WHERE c.value = \
            '{documentdb-formattableorderbyquery-filter}' \
            AND {documentdb-formattableorderbyquery-filter} \
            /* {documentdb-formattableorderbyquery-filter} */";
        let result = rewritten_query_from_beginning(rewritten).unwrap();

        assert!(result.contains("c.value = '{documentdb-formattableorderbyquery-filter}'"));
        assert!(result.contains("AND true"));
        assert!(result.contains("/* {documentdb-formattableorderbyquery-filter} */"));
    }

    #[test]
    fn rewritten_query_from_beginning_replaces_multiple_syntactic_placeholders() {
        let rewritten = "SELECT * FROM c WHERE \
            {documentdb-formattableorderbyquery-filter} OR \
            {documentdb-formattableorderbyquery-filter}";
        assert_eq!(
            rewritten_query_from_beginning(rewritten).unwrap(),
            "SELECT * FROM c WHERE true OR true"
        );
    }

    #[test]
    fn rewritten_query_from_beginning_handles_backslash_escaped_quotes() {
        // Cosmos NoSQL literals escape quotes with a backslash. A scanner that
        // only understands doubled quotes desyncs on `\'` and then either
        // misses the real placeholder or substitutes inside a user literal.
        for (rewritten, expected) in [
            (
                "SELECT * FROM c WHERE c.n = 'don\\'t' AND \
                 {documentdb-formattableorderbyquery-filter}",
                "SELECT * FROM c WHERE c.n = 'don\\'t' AND true",
            ),
            (
                "SELECT * FROM c WHERE c.n = 'a\\\\' AND \
                 {documentdb-formattableorderbyquery-filter}",
                "SELECT * FROM c WHERE c.n = 'a\\\\' AND true",
            ),
            (
                "SELECT * FROM c WHERE c.n = \"say \\\"hi\\\"\" AND \
                 {documentdb-formattableorderbyquery-filter}",
                "SELECT * FROM c WHERE c.n = \"say \\\"hi\\\"\" AND true",
            ),
            (
                // The placeholder text inside a backslash-escaped literal is
                // still data, not a substitution point.
                "SELECT * FROM c WHERE c.n = 'x\\'{documentdb-formattableorderbyquery-filter}' \
                 AND {documentdb-formattableorderbyquery-filter}",
                "SELECT * FROM c WHERE c.n = 'x\\'{documentdb-formattableorderbyquery-filter}' \
                 AND true",
            ),
        ] {
            assert_eq!(rewritten_query_from_beginning(rewritten).unwrap(), expected);
        }
    }

    #[test]
    fn effective_rid_direction_honors_modern_execution_metadata() {
        let headers = CosmosResponseHeaders {
            query_execution_info: Some(
                r#"{"reverseRidEnabled":false,"reverseIndexScan":true}"#.to_owned(),
            ),
            ..Default::default()
        };
        assert_eq!(
            effective_rid_direction(&headers, SortOrder::Ascending).unwrap(),
            SortOrder::Descending
        );

        let headers = CosmosResponseHeaders {
            query_execution_info: Some(
                r#"{"reverseRidEnabled":false,"reverseIndexScan":false}"#.to_owned(),
            ),
            ..Default::default()
        };
        assert_eq!(
            effective_rid_direction(&headers, SortOrder::Descending).unwrap(),
            SortOrder::Ascending
        );
    }

    #[test]
    fn effective_rid_direction_uses_legacy_first_column_fallback() {
        assert_eq!(
            effective_rid_direction(&CosmosResponseHeaders::default(), SortOrder::Descending)
                .unwrap(),
            SortOrder::Descending
        );
        let headers = CosmosResponseHeaders {
            query_execution_info: Some(
                r#"{"reverseRidEnabled":true,"reverseIndexScan":false}"#.to_owned(),
            ),
            ..Default::default()
        };
        assert_eq!(
            effective_rid_direction(&headers, SortOrder::Descending).unwrap(),
            SortOrder::Descending
        );
    }

    #[test]
    fn rewrite_query_body_rejects_missing_body() {
        let err = rewrite_query_body(None, "SELECT 1").unwrap_err();
        assert_eq!(
            err.status(),
            crate::error::status_codes::SERVICE_ORDER_BY_ENVELOPE_INVALID
        );
    }

    #[test]
    fn rewrite_query_body_rejects_non_object_body() {
        let err = rewrite_query_body(Some(b"[1,2,3]"), "SELECT 1").unwrap_err();
        assert_eq!(
            err.status(),
            crate::error::status_codes::SERVICE_ORDER_BY_ENVELOPE_INVALID
        );
    }

    #[test]
    fn parse_envelope_page_parses_documents_array() {
        let body = PipelineBody::from_bytes(
            br#"{"_rid":"abc","Documents":[{"_rid":"r1","orderByItems":[{"item":1}],"payload":{"id":"d1"}},{"_rid":"r2","orderByItems":[{}],"payload":{"id":"d2"}}],"_count":2}"#.to_vec(),
        );
        let rows = parse_envelope_page(&body, 1).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].rid, "r1");
        assert_eq!(rows[0].keys, vec![OrderByItem::Number(1.0.into())]);
        assert!(matches!(
            &rows[0].payload,
            EnvelopePayload::Text(payload) if payload.get() == r#"{"id":"d1"}"#
        ));
        assert_eq!(rows[1].rid, "r2");
        assert_eq!(rows[1].keys, vec![OrderByItem::Undefined]);
    }

    #[test]
    fn parse_envelope_page_accepts_binary_feed_body() {
        let value = serde_json::json!({
            "_rid": "abc",
            "Documents": [{
                "_rid": "r1",
                "orderByItems": [{"item": 1.0}],
                "payload": {"id": "d1"}
            }],
            "_count": 1
        });
        let body = PipelineBody::from_bytes(crate::binary_json::encode(&value));
        let rows = parse_envelope_page(&body, 1).unwrap();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].rid, "r1");
        assert_eq!(rows[0].keys, vec![OrderByItem::Number(1.0.into())]);
        let EnvelopePayload::Binary(item) = &rows[0].payload else {
            panic!("expected a page-backed binary payload");
        };
        assert_eq!(
            item.deserialize::<serde_json::Value>().unwrap(),
            serde_json::json!({"id":"d1"})
        );
        assert_eq!(item.raw_value(), &item.source_page()[item.value_range()]);
    }

    #[test]
    fn binary_envelope_keeps_full_page_reference_context_for_all_offset_widths() {
        for (marker, width) in [
            (markers::STR_R1, 1),
            (markers::STR_R2, 2),
            (markers::STR_R3, 3),
            (markers::STR_R4, 4),
        ] {
            // The first property name in the root object starts at offset 4.
            // After detachment, offset 4 names the payload's own "wrong" key.
            let mut reference = vec![marker];
            reference.extend_from_slice(&4_u32.to_le_bytes()[..width]);
            let payload = binary_object(&[("wrong", reference)]);
            let page = bytes::Bytes::from(binary_envelope(std::slice::from_ref(&payload)));
            let mut rows = parse_envelope_page(&PipelineBody::from_bytes(page.clone()), 1).unwrap();
            let EnvelopePayload::Binary(item) = &rows[0].payload else {
                panic!("expected a page-backed item");
            };
            assert_eq!(item.raw_value(), payload, "reference width {width}");
            assert_eq!(item.source_page(), page, "reference width {width}");
            assert_eq!(item.source_page().as_ptr(), page.as_ptr());
            assert_eq!(
                item.deserialize::<serde_json::Value>().unwrap(),
                serde_json::json!({"wrong":"_rid"})
            );
            let mut detached = vec![PREAMBLE];
            detached.extend(payload);
            assert_eq!(
                crate::binary_json::decode(&detached).unwrap(),
                serde_json::json!({"wrong":"wrong"})
            );
            let aggregator = PageAggregator::new(true);
            let emitted = aggregator.encode_item(0, &rows.remove(0).payload).unwrap();
            assert_eq!(emitted.source_page().as_ptr(), page.as_ptr());
            assert_eq!(emitted.raw_value(), &page[emitted.value_range()]);
            let body = aggregator.build_page(vec![emitted]);
            assert!(matches!(body.body(), PipelineBody::ContextualItems(_)));
            assert_eq!(
                body.body()
                    .clone()
                    .into_items::<serde_json::Value>()
                    .unwrap(),
                vec![serde_json::json!({"wrong":"_rid"})]
            );
            let raw = body.body().clone().items().unwrap();
            assert_eq!(
                crate::binary_json::decode(&raw[0]).unwrap(),
                serde_json::json!({"wrong":"_rid"})
            );
        }
    }

    #[test]
    fn binary_envelope_validates_discarded_payloads_without_materializing_them() {
        let good = binary_object(&[("id", binary_string("kept"))]);
        for malformed in [
            vec![markers::STR_R1, 255],      // No such reference target.
            vec![markers::INT32, 1, 2],      // Truncated number.
            vec![markers::ARR_LC1, 1, 2, 0], // Declared count exceeds contents.
        ] {
            let page = binary_envelope(&[good.clone(), malformed]);
            let error = parse_envelope_page(&PipelineBody::from_bytes(page), 1).unwrap_err();
            assert_eq!(
                error.status(),
                crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID
            );
        }
    }

    #[test]
    fn binary_envelope_rejects_duplicate_structural_fields() {
        let item = binary_object(&[
            ("_rid", binary_string("one")),
            ("_rid", binary_string("two")),
            (
                "orderByItems",
                binary_array(&[binary_object(&[("item", vec![1])])]),
            ),
            ("payload", vec![markers::NULL]),
        ]);
        let mut page = vec![PREAMBLE];
        page.extend(binary_object(&[("Documents", binary_array(&[item]))]));
        let error = parse_envelope_page(&PipelineBody::from_bytes(page), 1).unwrap_err();
        assert_eq!(
            error.status(),
            crate::error::status_codes::SERVICE_ORDER_BY_ENVELOPE_INVALID
        );
    }

    #[test]
    fn contextual_items_keep_raw_duplicate_keys_but_typed_items_match_normalization() {
        #[derive(Debug, PartialEq, serde::Deserialize)]
        struct Doc {
            id: String,
        }

        let payload = binary_object(&[("id", binary_string("old")), ("id", binary_string("new"))]);
        let page = binary_envelope(std::slice::from_ref(&payload));
        let mut rows = parse_envelope_page(&PipelineBody::from_bytes(page), 1).unwrap();
        let aggregator = PageAggregator::new(true);
        let item = aggregator.encode_item(0, &rows.remove(0).payload).unwrap();
        assert_eq!(item.raw_value(), payload);
        assert_eq!(item.deserialize::<Doc>().unwrap(), Doc { id: "new".into() });
        let body = aggregator.build_page(vec![item]);
        assert_eq!(
            body.body().clone().into_items::<Doc>().unwrap(),
            vec![Doc { id: "new".into() }]
        );
    }

    #[test]
    fn binary_page_requested_as_text_and_mixed_wire_pages_emit_text() {
        let binary = PipelineBody::from_bytes(binary_envelope(&[binary_object(&[(
            "id",
            binary_string("binary"),
        )])]));
        let text = PipelineBody::from_bytes(br#"{"Documents":[{"_rid":"row","orderByItems":[{"item":2}],"payload":{"id":"text"}}]}"#.to_vec());
        let binary_row = parse_envelope_page(&binary, 1).unwrap().remove(0);
        let text_row = parse_envelope_page(&text, 1).unwrap().remove(0);
        let aggregator = PageAggregator::new(false);
        let items = [binary_row.payload, text_row.payload]
            .iter()
            .enumerate()
            .map(|(i, payload)| aggregator.encode_item(i, payload).unwrap())
            .collect();
        let private = aggregator.build_page(items);
        assert!(matches!(private.body(), PipelineBody::ContextualItems(_)));
        let body = private
            .into_response(true, false, Default::default())
            .unwrap();
        let crate::models::ResponseBody::Items(items) = body.body() else {
            panic!("text-requested merged output must contain standalone text");
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&items[0]).unwrap()["id"],
            "binary"
        );
        assert_eq!(&items[1][..], br#"{"id":"text"}"#);
    }

    #[test]
    #[ignore = "run explicitly to characterize binary ORDER BY envelope parsing"]
    fn measure_binary_order_by_envelope_parsing() {
        const FAN_OUT: usize = 16;
        const ITEMS_PER_PAGE: usize = 100;
        const ROUNDS: usize = 40;

        let pages = mocks::binary_order_by_pages(FAN_OUT, ITEMS_PER_PAGE, 1024);
        let source_bytes: usize = pages.iter().map(bytes::Bytes::len).sum();

        let start = Instant::now();
        let mut rows_seen = 0;
        for _ in 0..ROUNDS {
            for page in &pages {
                rows_seen += black_box(
                    parse_envelope_page(&PipelineBody::from_bytes(page.clone()), 1)
                        .unwrap()
                        .len(),
                );
            }
        }
        let elapsed = start.elapsed();
        assert_eq!(rows_seen, FAN_OUT * ITEMS_PER_PAGE * ROUNDS);
        println!(
            "ORDER BY envelope parse: fan_out={FAN_OUT} items_per_page={ITEMS_PER_PAGE} \
             source_bytes={source_bytes} rounds={ROUNDS} elapsed_ms={:.2}",
            elapsed.as_secs_f64() * 1000.0,
        );
    }

    #[test]
    fn normalize_page_body_decodes_a_binary_feed_body() {
        let value = serde_json::json!({
            "_rid": "abc",
            "Documents": [{"id": "d1"}, {"id": "d2"}],
            "_count": 2
        });
        let binary = bytes::Bytes::from(crate::binary_json::encode(&value));
        let text = normalize_page_body(&binary).unwrap();

        let decoded: serde_json::Value = serde_json::from_slice(&text).unwrap();
        assert_eq!(decoded["Documents"].as_array().unwrap().len(), 2);
        assert_eq!(decoded["Documents"][0]["id"], "d1");
        assert_eq!(decoded["Documents"][1]["id"], "d2");
    }

    #[test]
    fn normalize_page_body_passes_text_through_unchanged() {
        let text = bytes::Bytes::from_static(br#"{"Documents":[{"id":"d1"}],"_count":1}"#);
        assert_eq!(normalize_page_body(&text).unwrap(), text);
    }

    #[test]
    fn malformed_binary_page_is_a_response_serialization_error() {
        let body = bytes::Bytes::from(vec![crate::binary_json::PREAMBLE]);
        let err = normalize_page_body(&body).unwrap_err();

        assert_eq!(
            err.status(),
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID
        );
    }

    #[test]
    fn parse_envelope_page_empty_body_yields_no_rows() {
        let rows = parse_envelope_page(&PipelineBody::NoPayload, 1).unwrap();
        assert!(rows.is_empty());
    }

    /// A boundary parsed from a binary page must render the byte-identical
    /// `resumeFilter` as one parsed from text: the service stores every number
    /// as a `Double` and renders an integral one as `5`.
    ///
    /// `OrderByItem`'s numeric equality is value-based across variants
    /// (`I64(5) == F64(5.0)`), so only the rendered bytes can catch this.
    #[test]
    fn binary_and_text_envelopes_render_identical_resume_filters() {
        let text = br#"{"_rid":"abc","Documents":[{"_rid":"r1","orderByItems":[{"item":5}],"payload":{"id":"d1"}}],"_count":1}"#;

        // Encode the key as a `Double`, as the service stores it;
        // `transcode_to_binary` would preserve the text integer marker.
        let binary = crate::binary_json::encode(&serde_json::json!({
            "_rid": "abc",
            "Documents": [{
                "_rid": "r1",
                "orderByItems": [{ "item": serde_json::Number::from_f64(5.0).unwrap() }],
                "payload": { "id": "d1" },
            }],
            "_count": 1,
        }));

        let resume_filter = |body: Vec<u8>| {
            let rows = parse_envelope_page(&PipelineBody::from_bytes(body), 1).unwrap();
            let values: Vec<_> = rows[0]
                .keys
                .iter()
                .map(|key| key.to_resume_value().expect("scalar key"))
                .collect();
            serde_json::to_string(&crate::driver::dataflow::order_by::resume_filter_json(
                &values,
                Some(&rows[0].rid),
                false,
            ))
            .unwrap()
        };

        let from_text = resume_filter(text.to_vec());
        assert_eq!(
            from_text,
            resume_filter(binary),
            "a binary-sourced resume boundary must ship the same wire bytes as text"
        );
        assert!(
            from_text.contains(r#""value":[5]"#),
            "an integral ORDER BY key must stay an integer on the wire, got {from_text}"
        );
    }

    /// A binary-negotiated merge must carry a wide integral `Double` through the
    /// **real** page path — binary envelope in, `parse_envelope_page`,
    /// `build_page` out — and emit it as binary with its value intact.
    ///
    /// Driving the whole path matters: [`normalize_page_body`] rewrites the
    /// integral `Double` to an integer literal while splitting the envelope, so
    /// a test that hands `build_page` a hand-built float payload exercises an
    /// input the pipeline can no longer produce. 2^53 is the first integer whose
    /// neighbors are not representable, so a lossy round trip shifts it.
    #[test]
    fn binary_page_round_trips_wide_integer_through_merge() {
        #[derive(serde::Deserialize, PartialEq, Debug)]
        struct Doc {
            id: String,
            wide: u64,
        }

        const WIDE: u64 = 9_007_199_254_740_992; // 2^53

        // Encode `wide` as a `Double`, exactly as the service stores every
        // number — not via `transcode_to_binary`, which would preserve the
        // integer marker from a text literal and never exercise the coercion.
        let page = crate::binary_json::encode(&serde_json::json!({
            "_rid": "abc",
            "Documents": [{
                "_rid": "r1",
                "orderByItems": [{ "item": 1 }],
                "payload": {
                    "id": "d1",
                    "wide": serde_json::Number::from_f64(WIDE as f64).unwrap(),
                },
            }],
            "_count": 1,
        }));

        let rows = parse_envelope_page(&PipelineBody::from_bytes(page), 1).unwrap();
        let payloads: Vec<_> = rows.into_iter().map(|row| row.payload).collect();
        let aggregator = PageAggregator::new(true);
        let items = encoded_items(&aggregator, &payloads).unwrap();
        let response = aggregator.build_page(items);

        let PipelineBody::ContextualItems(items) = response.body() else {
            panic!("expected page-backed items");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].raw_value(),
            &items[0].source_page()[items[0].value_range()]
        );

        // Exact bytes, not just an equal decode: the emitted item must be the
        // canonical binary encoding of the expected document, so a change in
        // how the merge re-encodes (key order, number marker width) is caught
        // rather than absorbed by a tolerant comparison.
        let expected = crate::binary_json::encode(&serde_json::json!({
            "id": "d1",
            "wide": WIDE,
        }));
        assert_eq!(items[0].to_standalone().unwrap().as_ref(), expected);

        let doc: Doc = items[0].deserialize().unwrap();
        assert_eq!(
            doc,
            Doc {
                id: "d1".to_owned(),
                wide: WIDE,
            },
        );
    }

    /// The text deserializer rejects the float spelling of a wide integer, which
    /// is why the page path normalizes integral `Double`s rather than leaving
    /// the coercion to whichever deserializer happens to run.
    #[test]
    fn text_deserializer_rejects_float_spelling_of_wide_integer() {
        #[derive(serde::Deserialize, Debug)]
        struct Doc {
            #[allow(dead_code)]
            wide: u64,
        }

        let float_spelled = serde_json::json!({
            "wide": serde_json::Number::from_f64(9_007_199_254_740_992.0).unwrap(),
        })
        .to_string();
        assert!(
            serde_json::from_str::<Doc>(&float_spelled).is_err(),
            "a float literal must not deserialize into a u64 field"
        );
    }

    #[test]
    fn build_page_text_source_emits_text_items() {
        // A text-negotiated query keeps the item bytes verbatim — no binary
        // re-encode, so existing text ORDER BY users are unaffected.
        let payload = serde_json::value::to_raw_value(&serde_json::json!({"id":"d1"})).unwrap();
        let aggregator = PageAggregator::new(false);
        let items = encoded_items(&aggregator, &[EnvelopePayload::Text(payload)]).unwrap();
        let response = aggregator.build_page(items);
        match response.body() {
            PipelineBody::Items(items) => {
                assert_eq!(items.len(), 1);
                assert!(
                    !crate::binary_json::is_binary(&items[0]),
                    "a text source must stay text"
                );
            }
            other => panic!("expected an items body, got {other:?}"),
        }
    }

    #[test]
    fn parse_envelope_page_rejects_missing_rid() {
        let body = PipelineBody::from_bytes(
            br#"{"Documents":[{"orderByItems":[{"item":1}],"payload":{"id":"d1"}}]}"#.to_vec(),
        );
        let err = parse_envelope_page(&body, 1).unwrap_err();
        assert_eq!(
            err.status(),
            crate::error::status_codes::SERVICE_ORDER_BY_ENVELOPE_INVALID
        );
    }

    #[test]
    fn parse_envelope_page_rejects_missing_payload() {
        let body = PipelineBody::from_bytes(
            br#"{"Documents":[{"_rid":"r1","orderByItems":[{"item":1}]}]}"#.to_vec(),
        );
        let err = parse_envelope_page(&body, 1).unwrap_err();
        assert_eq!(
            err.status(),
            crate::error::status_codes::SERVICE_ORDER_BY_ENVELOPE_INVALID
        );
    }

    #[test]
    fn parse_envelope_page_preserves_explicit_null_payload() {
        let body = PipelineBody::from_bytes(
            br#"{"Documents":[{"_rid":"r1","orderByItems":[{"item":1}],"payload":null}]}"#.to_vec(),
        );
        let rows = parse_envelope_page(&body, 1).unwrap();

        assert_eq!(rows.len(), 1);
        assert!(matches!(
            &rows[0].payload,
            EnvelopePayload::Text(payload) if payload.get() == "null"
        ));
    }

    #[test]
    fn parse_envelope_page_rejects_items_body_shape() {
        let body = PipelineBody::from_items(vec![]);
        let err = parse_envelope_page(&body, 1).unwrap_err();
        assert_eq!(
            err.status(),
            crate::error::status_codes::SERVICE_ORDER_BY_ENVELOPE_INVALID
        );
    }

    #[test]
    fn page_aggregator_sums_charge_and_builds_items_body() {
        let mut aggregator = PageAggregator::new(false);
        aggregator.absorb(&response(b"{}")).unwrap();
        aggregator.absorb(&response(b"{}")).unwrap();
        let payloads = vec![
            EnvelopePayload::Text(RawValue::from_string(r#"{"id":"a"}"#.to_owned()).unwrap()),
            EnvelopePayload::Text(RawValue::from_string(r#"{"id":"b"}"#.to_owned()).unwrap()),
        ];
        let items = encoded_items(&aggregator, &payloads).unwrap();
        let page = aggregator.build_page(items);
        // The emitted body is an `Items` list of the payload bytes verbatim.
        assert_eq!(item_bytes(&page), vec![r#"{"id":"a"}"#, r#"{"id":"b"}"#]);
        assert_eq!(page.headers().item_count, Some(2));
        assert!(page.headers().continuation.is_none());
    }

    #[test]
    fn page_aggregator_merges_session_tokens() {
        fn response_with_token(token: &'static str) -> PipelineResponse {
            let mut headers = CosmosResponseHeaders::default();
            headers.session_token = Some(SessionToken::new(token));
            PipelineResponse::new(
                PipelineBody::NoPayload,
                headers,
                CosmosStatus::new(azure_core::http::StatusCode::Ok),
                empty_diagnostics(),
            )
        }

        let mut aggregator = PageAggregator::new(false);
        aggregator.absorb(&response_with_token("0:1#10")).unwrap();
        aggregator.absorb(&response_with_token("1:1#20")).unwrap();
        let page = aggregator.build_page(Vec::new());

        assert_eq!(
            page.headers()
                .session_token
                .as_ref()
                .map(SessionToken::as_str),
            Some("0:1#10,1:1#20")
        );
    }

    #[test]
    fn merged_page_keeps_each_serving_range_and_only_winning_session_tokens() {
        fn leaf(range: &str, token: &'static str, alternate_wins: bool) -> PipelineResponse {
            let mut parent = DiagnosticsContextBuilder::new(
                ActivityId::new_uuid(),
                Arc::new(DiagnosticsOptions::default()),
            );
            let mut primary = parent.clone_for_hedge_attempt();
            let record =
                |leg: &mut DiagnosticsContextBuilder, reason, region, status, token, ru| {
                    let endpoint = CosmosEndpoint::regional(
                        region,
                        url::Url::parse("https://acct.example/").unwrap(),
                    );
                    let handle = leg.start_request(
                        reason,
                        PipelineKind::DataPlane,
                        TransportSecurity::Secure,
                        TransportKind::Gateway,
                        TransportHttpVersion::Http2,
                        &endpoint,
                    );
                    let headers = CosmosResponseHeaders {
                        partition_key_range_id: Some(range.to_owned()),
                        session_token: Some(SessionToken::new(token)),
                        request_charge: Some(RequestCharge::new(ru)),
                        ..Default::default()
                    };
                    leg.record_response(handle, status, &headers);
                    headers
                };
            let config = HedgingStrategyConfig::new(
                HedgeThreshold::new(Duration::from_millis(500)).unwrap(),
            );
            let (headers, outcome) = if alternate_wins {
                let mut alternate = parent.clone_for_hedge_attempt();
                parent.record_hedge_fanout(
                    primary.leg_dispatch(Some(Region::EAST_US_2), ExecutionContext::Initial),
                    alternate.leg_dispatch(Some(Region::WEST_US_2), ExecutionContext::Hedging),
                );
                // A service reply from the losing leg is observable, but its
                // larger LSN must never advance the returned page token.
                record(
                    &mut primary,
                    ExecutionContext::Initial,
                    Region::EAST_US_2,
                    StatusCode::TooManyRequests,
                    "0:1#999",
                    2.0,
                );
                let headers = record(
                    &mut alternate,
                    ExecutionContext::Hedging,
                    Region::WEST_US_2,
                    StatusCode::Ok,
                    token,
                    3.0,
                );
                parent.merge_hedge_attempt(alternate);
                (
                    headers,
                    HedgeDiagnostics::hedge_won(config, Region::EAST_US_2, Region::WEST_US_2),
                )
            } else {
                // Pre-threshold primary: no alternate or fan-out record exists.
                let headers = record(
                    &mut primary,
                    ExecutionContext::Initial,
                    Region::EAST_US_2,
                    StatusCode::Ok,
                    token,
                    3.0,
                );
                parent.merge_hedge_attempt(primary);
                (
                    headers,
                    HedgeDiagnostics::primary_only(config, Region::EAST_US_2),
                )
            };
            parent.set_hedge_diagnostics(outcome);
            parent.mark_served_query_page(range);
            parent.set_operation_status(StatusCode::Ok, None);
            PipelineResponse::new(
                PipelineBody::NoPayload,
                headers,
                CosmosStatus::new(StatusCode::Ok),
                Arc::new(parent.complete()),
            )
        }

        let mut aggregator = PageAggregator::new(false);
        aggregator.absorb(&leaf("0", "0:1#10", true)).unwrap();
        aggregator.absorb(&leaf("1", "1:1#20", false)).unwrap();
        let page = aggregator.build_page(Vec::new());
        let diagnostics = page.diagnostics();
        assert!(diagnostics.hedging_started());
        assert_eq!(diagnostics.requested_regions().len(), 3);
        assert_eq!(diagnostics.request_count(), 3);
        assert_eq!(
            page.headers().session_token.as_ref().unwrap().as_str(),
            "0:1#10,1:1#20"
        );
        assert_eq!(page.headers().request_charge, Some(RequestCharge::new(6.0)));
        // Sum of observed replies, not the service's bill for all dispatched work.
        assert_eq!(diagnostics.total_request_charge(), RequestCharge::new(8.0));
        let json: serde_json::Value =
            serde_json::from_str(diagnostics.to_json_string(Some(DiagnosticsVerbosity::Detailed)))
                .unwrap();
        let attempts = json["requests"].as_array().unwrap();
        let losing_reply = attempts
            .iter()
            .find(|r| r["request_charge"] == 2.0)
            .unwrap();
        assert_eq!(losing_reply["region"], Region::EAST_US_2.as_str());
        assert!(losing_reply.get("served_query_page").is_none());
        assert!(losing_reply.get("partition_key_range_id").is_none());
        let serving: Vec<_> = attempts
            .iter()
            .filter(|r| r["served_query_page"] == true)
            .map(|r| {
                (
                    r["partition_key_range_id"].as_str().unwrap(),
                    r["region"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            serving,
            [
                ("0", Region::WEST_US_2.as_str()),
                ("1", Region::EAST_US_2.as_str())
            ]
        );
    }

    /// A selective ORDER BY can consume many empty-but-continuing backend pages
    /// before emitting one output page. Retaining a full context per page would
    /// grow with page count, so the aggregator folds them periodically.
    #[test]
    fn page_aggregator_folds_diagnostics_to_bound_retained_sources() {
        let mut aggregator = PageAggregator::new(false);
        for _ in 0..(MAX_RETAINED_DIAGNOSTICS_SOURCES * 4) {
            aggregator
                .absorb(&mocks::response_with_request_diagnostics(1))
                .unwrap();
            assert!(
                aggregator.diagnostics_sources.len() <= MAX_RETAINED_DIAGNOSTICS_SOURCES,
                "retained contexts must stay bounded regardless of pages consumed, got {}",
                aggregator.diagnostics_sources.len()
            );
        }
    }

    /// Folding must not lose attempts: a folded context reports its true total
    /// through `request_count()`, so the counts stay exact across any number of
    /// folds even once the retained records are capped.
    #[test]
    fn page_aggregator_folding_preserves_exact_request_count() {
        // Enough attempts to exceed the default 512-record cap, so the fold
        // path is exercised against real compaction rather than a no-op.
        const PAGES: usize = MAX_RETAINED_DIAGNOSTICS_SOURCES * 8;
        const REQUESTS_PER_PAGE: usize = 3;

        let mut aggregator = PageAggregator::new(false);
        let mut folded_before_build = false;
        for _ in 0..PAGES {
            let before = aggregator.diagnostics_sources.len();
            aggregator
                .absorb(&mocks::response_with_request_diagnostics(REQUESTS_PER_PAGE))
                .unwrap();
            // An absorb normally grows the vec by one, so a shrink means the
            // fold ran.
            folded_before_build |= aggregator.diagnostics_sources.len() < before;
        }
        let page = aggregator.build_page(Vec::new());

        assert!(
            folded_before_build,
            "the fold must engage, or this test would only cover the terminal fold"
        );
        let diagnostics = page.diagnostics();
        assert!(
            diagnostics.retained_request_count() < PAGES * REQUESTS_PER_PAGE,
            "the cap must actually engage, or this test would not exercise count preservation"
        );
        assert_eq!(
            diagnostics.request_count(),
            PAGES * REQUESTS_PER_PAGE,
            "every attempt must still be counted after incremental folding"
        );
    }

    #[test]
    fn page_aggregator_preserves_latest_non_empty_metrics() {
        fn response_with_metrics(
            index_metrics: Option<&str>,
            query_metrics: Option<&str>,
        ) -> PipelineResponse {
            let headers = CosmosResponseHeaders {
                index_metrics: index_metrics.map(str::to_owned),
                query_metrics: query_metrics.map(str::to_owned),
                ..Default::default()
            };
            PipelineResponse::new(
                PipelineBody::NoPayload,
                headers,
                CosmosStatus::new(azure_core::http::StatusCode::Ok),
                empty_diagnostics(),
            )
        }

        let mut aggregator = PageAggregator::new(false);
        aggregator
            .absorb(&response_with_metrics(
                Some(r#"{"UtilizedSingleIndexes":["first"]}"#),
                Some("retrievedDocumentCount=1"),
            ))
            .unwrap();
        aggregator
            .absorb(&response_with_metrics(Some(""), Some("")))
            .unwrap();
        let page = aggregator.build_page(Vec::new());

        assert_eq!(
            page.headers().index_metrics.as_deref(),
            Some(r#"{"UtilizedSingleIndexes":["first"]}"#)
        );
        assert_eq!(
            page.headers().query_metrics.as_deref(),
            Some("retrievedDocumentCount=1")
        );
    }

    /// Encodes every payload through the aggregator, mirroring the loop in
    /// `StreamingOrderedMerge`. Tests go through the same seam production uses
    /// so the encode step is never silently skipped.
    fn encoded_items(
        aggregator: &PageAggregator,
        payloads: &[EnvelopePayload],
    ) -> crate::error::Result<Vec<ItemView>> {
        payloads
            .iter()
            .enumerate()
            .map(|(index, payload)| aggregator.encode_item(index, payload))
            .collect()
    }

    /// The exact per-item bytes of a feed page's `Items` body, so tests assert
    /// the emitted output directly rather than a re-parsed shape.
    fn item_bytes(page: &PipelineResponse) -> Vec<String> {
        match page.body() {
            PipelineBody::Items(items) => items
                .iter()
                .map(|b| String::from_utf8(b.to_vec()).unwrap())
                .collect(),
            PipelineBody::NoPayload => Vec::new(),
            PipelineBody::Bytes(_) => panic!("expected an Items feed body"),
            PipelineBody::ContextualItems(_) => panic!("expected standalone text items"),
        }
    }

    #[test]
    fn page_aggregator_builds_empty_page_when_polled_children_yielded_no_rows() {
        // At least one page absorbed, but zero rows contributed.
        let mut aggregator = PageAggregator::new(false);
        aggregator.absorb(&response(b"{}")).unwrap();
        let page = aggregator.build_page(Vec::new());
        assert!(item_bytes(&page).is_empty());
        assert_eq!(page.headers().item_count, Some(0));
    }

    #[test]
    fn page_aggregator_with_no_absorbed_response_builds_zero_charge_page() {
        // No new fetch needed; must still build a valid zero-charge page.
        let aggregator = PageAggregator::new(false);
        let payloads = vec![EnvelopePayload::Text(
            RawValue::from_string(r#"{"id":"a"}"#.to_owned()).unwrap(),
        )];
        let items = encoded_items(&aggregator, &payloads).unwrap();
        let page = aggregator.build_page(items);
        assert_eq!(
            page.headers().request_charge,
            Some(crate::models::RequestCharge::new(0.0))
        );
        // The emitted body is the payload bytes verbatim, one item per document.
        assert_eq!(item_bytes(&page), vec![r#"{"id":"a"}"#]);
        assert_eq!(page.headers().item_count, Some(1));
    }
}
