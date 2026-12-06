// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Point operation and control-plane operation handlers.

// cspell:ignore acked hexdigit llsn

use std::sync::Arc;
use std::time::Instant;

use azure_core::http::headers::{HeaderName, HeaderValue, Headers};
use azure_core::http::{AsyncRawResponse, StatusCode};
use serde::{Deserialize, Serialize};

use super::config::ContainerConfig;
use super::dispatch::{OperationType, ParsedRequest};
use super::epk::{compute_epk, extract_pk_from_body, parse_partition_key_header, Epk};
#[cfg(feature = "unstable_dtx")]
use super::response::headers::ETAG;
use super::response::headers::{
    ACTIVITY_ID, CONTINUATION, GLOBAL_COMMITTED_LSN, INTERNAL_PARTITION_ID, ITEM_LOCAL_LSN,
    ITEM_LSN, LAST_STATE_CHANGE_UTC, LOCAL_LSN, NUMBER_OF_READ_REGIONS, PARTITION_KEY_RANGE_ID,
    QUORUM_ACKED_LOCAL_LSN, QUORUM_ACKED_LSN, RESOURCE_QUOTA, RESOURCE_USAGE, SERVICE_VERSION,
    TRANSPORT_REQUEST_ID,
};
#[cfg(feature = "unstable_dtx")]
use super::response::headers::{REQUEST_CHARGE, SESSION_TOKEN, SUBSTATUS};
use super::response::{
    error_response, success_response, success_response_with_format, ResponseBuilder, ResponseFormat,
};
use super::ru_model::RequestUnitChargingModel;
use super::session::SessionToken;
use super::store::{
    current_timestamp, new_etag, ContainerMetadata, EmulatorStore, PhysicalPartition,
    StoredDocument,
};
use super::system_properties::{
    account_properties_to_json, container_to_json, database_to_json, feed_to_json,
    inject_system_properties, offer_to_json, pkranges_to_json,
};
use crate::driver::pipeline::patch_eval::apply_patch_ops;
#[cfg(feature = "unstable_dtx")]
use crate::models::PatchInstructions;
use crate::models::{
    effective_partition_key::prefix_range_end_bytes, PartitionKeyDefinition,
    MAX_SERVER_SIDE_PATCH_OPERATIONS,
};
use crate::options::ReadConsistencyStrategy;
use crate::query::ast::{
    SqlCollection, SqlCollectionExpression, SqlOrderByClause, SqlQuery, SqlScalarExpression,
    SqlSelectSpec, SqlSortOrder,
};

static OFFER_REPLACE_PENDING: HeaderName = HeaderName::from_static("x-ms-offer-replace-pending");
static INTENDED_COLLECTION_RID: HeaderName =
    HeaderName::from_static("x-ms-cosmos-intended-collection-rid");

#[cfg(feature = "unstable_dtx")]
static DTX_IDEMPOTENCY_TOKEN: HeaderName =
    HeaderName::from_static(crate::models::request_header_names::DTX_IDEMPOTENCY_TOKEN);
#[cfg(feature = "unstable_dtx")]
static DTX_OPERATION_TYPE: HeaderName =
    HeaderName::from_static(crate::models::request_header_names::DTX_OPERATION_TYPE);
#[cfg(feature = "unstable_dtx")]
static DTX_RESOURCE_TYPE: HeaderName =
    HeaderName::from_static(crate::models::request_header_names::DTX_RESOURCE_TYPE);

/// Sub-status paired with `410 Gone` when a physical partition is locked because
/// a split or merge is in progress.
const PARTITION_SPLIT_OR_MERGE_SUBSTATUS: u16 = 1007;

fn session_consistency_active(
    strategy: Option<ReadConsistencyStrategy>,
    account_default_is_session: bool,
) -> bool {
    match strategy.unwrap_or(ReadConsistencyStrategy::Default) {
        ReadConsistencyStrategy::Session => true,
        ReadConsistencyStrategy::Default => account_default_is_session,
        ReadConsistencyStrategy::Eventual
        | ReadConsistencyStrategy::LatestCommitted
        | ReadConsistencyStrategy::GlobalStrong => false,
    }
}

/// HTTP status a prepared-then-rolled-back write operation reports in an aborted
/// distributed transaction, paired with sub-status 5415 (DtcOperationRolledBack).
/// Mirrors the driver's `crate::error::status_codes::substatus::DTC_OPERATION_ROLLED_BACK`.
#[cfg(feature = "unstable_dtx")]
const DTX_ROLLED_BACK_STATUS: u16 = 453;
/// Sub-status accompanying [`DTX_ROLLED_BACK_STATUS`] (DtcOperationRolledBack).
#[cfg(feature = "unstable_dtx")]
const DTX_ROLLED_BACK_SUBSTATUS: u32 = 5415;
/// Sub-status paired with `412 PreconditionFailed` when a PATCH operation's
/// `condition` (filter predicate) is not met.
const PATCH_CONDITION_NOT_MET_SUBSTATUS: u16 = 1110;

fn patch_condition_matches(
    condition: Option<&str>,
    document: &serde_json::Value,
) -> Result<bool, String> {
    let Some(condition) = condition else {
        return Ok(true);
    };
    let sql = if condition
        .trim_start_matches(|ch: char| ch.is_ascii_whitespace())
        .split_once(|ch: char| ch.is_ascii_whitespace())
        .is_some_and(|(keyword, _)| keyword.eq_ignore_ascii_case("from"))
    {
        format!("SELECT * {condition}")
    } else {
        condition.to_owned()
    };
    let program =
        crate::query::parse(&sql).map_err(|error| format!("invalid PATCH condition: {error}"))?;
    crate::query::eval::matches_query(document, &program.query, &[])
        .map_err(|error| format!("failed to evaluate PATCH condition: {error}"))
}

/// If any non-source target region's replication queue is saturated, returns
/// a 429/3075 error response so callers can short-circuit before committing.
fn replication_back_pressure_response(
    store: &EmulatorStore,
    region_name: &str,
    start: Instant,
) -> Option<AsyncRawResponse> {
    let (target, retry_ms) = store.find_overflowed_replication_target(region_name)?;
    Some(replication_capacity_response(&target, retry_ms, start))
}

fn replication_capacity_response(target: &str, retry_ms: u64, start: Instant) -> AsyncRawResponse {
    error_response(
            StatusCode::TooManyRequests,
            Some(3075),
            "TooManyRequests",
            &format!(
                "Replication queue for target region '{}' is saturated; the source must back off and retry.",
                target
            ),
            0.0,
            "",
            start,
        )
        .with_retry_after_ms(retry_ms)
        .build()
}

/// Post-processes a dispatched response to stamp the per-request `x-ms-activity-id`
/// (echoed from the request when present) and to ensure every response carries a
/// monotonic `x-ms-transport-request-id`.
///
/// `ResponseBuilder::new` no longer pre-seeds `x-ms-transport-request-id`; point-op
/// handlers stamp it from `store.next_transport_request_id()` via
/// `decorate_point_response`, and any response that reaches this post-processor
/// without one (control-plane, error, unsupported) gets stamped here from the same
/// store counter. The `if absent` check avoids double-incrementing for point ops.
async fn finalize_response(
    store: &Arc<EmulatorStore>,
    response: AsyncRawResponse,
    activity_id: Option<&str>,
) -> AsyncRawResponse {
    let raw = response
        .try_into_raw_response()
        .await
        .expect("emulator responses are always buffered; streaming responses are not produced by this emulator");
    let mut headers = raw.headers().clone();
    if let Some(activity_id) = activity_id {
        headers.insert(
            ACTIVITY_ID.clone(),
            HeaderValue::from(activity_id.to_string()),
        );
    }
    if headers.get_optional_str(&TRANSPORT_REQUEST_ID).is_none() {
        headers.insert(
            TRANSPORT_REQUEST_ID.clone(),
            HeaderValue::from(store.next_transport_request_id().to_string()),
        );
    }
    AsyncRawResponse::from_bytes(raw.status(), headers, raw.body().as_ref().to_vec())
}

/// Dispatches a parsed request to the appropriate handler.
pub(crate) async fn handle_operation(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_headers: &Headers,
    request_body: &[u8],
) -> AsyncRawResponse {
    let start = Instant::now();
    if let Some(response) =
        intended_collection_rid_mismatch(store, region_name, parsed, request_headers, start)
    {
        return finalize_response(store, response, parsed.activity_id.as_deref()).await;
    }

    let response = match &parsed.operation {
        OperationType::ReadAccount => handle_read_account(store, parsed, start),
        OperationType::CreateDatabase => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_create_database(store, region_name, parsed, request_body, start).await
        }
        OperationType::ReadDatabase => handle_read_database(
            store,
            region_name,
            parsed.db_id.as_deref().unwrap_or(""),
            start,
        ),
        OperationType::DeleteDatabase => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_delete_database(
                store,
                region_name,
                parsed.db_id.as_deref().unwrap_or(""),
                start,
            )
            .await
        }
        OperationType::CreateContainer => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_create_container(
                store,
                region_name,
                parsed.db_id.as_deref().unwrap_or(""),
                parsed,
                request_body,
                start,
            )
            .await
        }
        OperationType::ReadContainer => handle_read_container(
            store,
            region_name,
            parsed.db_id.as_deref().unwrap_or(""),
            parsed.coll_id.as_deref().unwrap_or(""),
            start,
        ),
        OperationType::ReplaceContainer => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_replace_container(
                store,
                region_name,
                parsed.db_id.as_deref().unwrap_or(""),
                parsed.coll_id.as_deref().unwrap_or(""),
                parsed.if_match.as_deref(),
                request_body,
                start,
            )
            .await
        }
        OperationType::DeleteContainer => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_delete_container(
                store,
                region_name,
                parsed.db_id.as_deref().unwrap_or(""),
                parsed.coll_id.as_deref().unwrap_or(""),
                start,
            )
            .await
        }
        OperationType::ReadPKRanges => handle_read_pkranges(
            store,
            region_name,
            parsed.db_id.as_deref().unwrap_or(""),
            parsed.coll_id.as_deref().unwrap_or(""),
            parsed.if_none_match.as_deref(),
            start,
        ),
        OperationType::ReadFeedDatabases => {
            handle_read_feed_databases(store, region_name, parsed, start)
        }
        OperationType::ReadFeedContainers => {
            handle_read_feed_containers(store, region_name, parsed, start)
        }
        OperationType::ReadFeedItems => handle_read_feed_items(store, region_name, parsed, start),
        OperationType::Create => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_create(store, region_name, parsed, request_body, start).await
        }
        OperationType::Read => handle_read(store, region_name, parsed, start),
        OperationType::Replace => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_replace(store, region_name, parsed, request_body, start).await
        }
        OperationType::Patch => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_patch(store, region_name, parsed, request_body, start).await
        }
        OperationType::Upsert => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_upsert(store, region_name, parsed, request_body, start).await
        }
        OperationType::Delete => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_delete(store, region_name, parsed, start).await
        }
        OperationType::DeleteByPartitionKey => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_delete_by_partition_key(store, region_name, parsed, start).await
        }
        OperationType::QueryDatabases => {
            handle_query_databases(store, region_name, parsed, request_body, start)
        }
        OperationType::QueryContainers => {
            handle_query_containers(store, region_name, parsed, request_body, start)
        }
        OperationType::QueryItems => {
            handle_query_items(store, region_name, parsed, request_body, start)
        }
        OperationType::QueryPlan => {
            handle_query_plan(store, region_name, parsed, request_body, start)
        }
        OperationType::Batch => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_batch(store, region_name, parsed, request_body, start).await
        }
        OperationType::ReadFeedOffers => handle_read_feed_offers(store, region_name, parsed, start),
        OperationType::QueryOffers => {
            handle_query_offers(store, region_name, parsed, request_body, start)
        }
        OperationType::ReadOffer => handle_read_offer(store, region_name, parsed, start),
        OperationType::ReplaceOffer => {
            if !store.config().is_write_region(region_name) {
                return write_forbidden_response(start);
            }
            handle_replace_offer(store, region_name, parsed, request_body, start)
        }
        #[cfg(feature = "unstable_dtx")]
        OperationType::DistributedTransaction => {
            handle_distributed_transaction(store, region_name, request_headers, request_body, start)
                .await
        }
        OperationType::BadRequestPath(desc) => bad_request_path_response(desc, start),
        OperationType::InvalidInput(desc) => invalid_input_response(desc, start),
        OperationType::Unsupported(desc) => unsupported_response(desc, start),
    };

    #[cfg(feature = "unstable_dtx")]
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DtxRequestBody {
        operations: Vec<DtxOperation>,
    }

    #[cfg(feature = "unstable_dtx")]
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DtxOperation {
        index: usize,
        database_name: String,
        collection_name: String,
        id: String,
        partition_key: serde_json::Value,
        operation_type: String,
        #[serde(default)]
        resource_body: Option<serde_json::Value>,
        #[serde(default)]
        session_token: Option<String>,
        #[serde(default)]
        if_match: Option<String>,
        #[serde(default)]
        if_none_match: Option<String>,
    }

    #[cfg(feature = "unstable_dtx")]
    async fn handle_distributed_transaction(
        store: &Arc<EmulatorStore>,
        region_name: &str,
        request_headers: &Headers,
        request_body: &[u8],
        start: Instant,
    ) -> AsyncRawResponse {
        let Some(transaction_type) = validate_dtx_headers(request_headers) else {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Distributed transaction request is missing required DTX headers",
                0.0,
                "",
                start,
            )
            .build();
        };
        let request: DtxRequestBody = match serde_json::from_slice(request_body) {
            Ok(request) => request,
            Err(error) => {
                return error_response(
                    StatusCode::BadRequest,
                    None,
                    "BadRequest",
                    &format!("Invalid distributed transaction JSON body: {error}"),
                    0.0,
                    "",
                    start,
                )
                .build()
            }
        };

        if request.operations.is_empty() {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Distributed transaction requires at least one operation",
                0.0,
                "",
                start,
            )
            .build();
        }

        if let Err(message) = validate_dtx_operation_indexes(&request.operations) {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                &message,
                0.0,
                "",
                start,
            )
            .build();
        }

        match transaction_type {
            DtxTransactionKind::Write => {
                if !is_dtx_write_transaction(&request.operations) {
                    return error_response(
                        StatusCode::BadRequest,
                        None,
                        "BadRequest",
                        "Distributed transaction CommitDistributedTransaction header requires at least one write operation",
                        0.0,
                        "",
                        start,
                    )
                    .build();
                }
                // A write transaction can only commit in the account's write
                // region. Normal writes enforce this in the dispatch layer
                // (`handle_operation`), which the DTX path bypasses by calling
                // the `_locked` point handlers directly, so re-check it here to
                // match real-account (and normal emulator) behavior.
                if !store.config().is_write_region(region_name) {
                    return write_forbidden_response(start);
                }
                handle_dtx_write_transaction(store, region_name, &request.operations, start).await
            }
            DtxTransactionKind::Read => {
                if is_dtx_write_transaction(&request.operations) {
                    return error_response(
                        StatusCode::BadRequest,
                        None,
                        "BadRequest",
                        "Distributed transaction Read header cannot contain write operations",
                        0.0,
                        "",
                        start,
                    )
                    .build();
                }
                handle_dtx_read_transaction(store, region_name, &request.operations, start).await
            }
        }
    }

    #[cfg(feature = "unstable_dtx")]
    enum DtxTransactionKind {
        Write,
        Read,
    }

    #[cfg(feature = "unstable_dtx")]
    fn validate_dtx_headers(headers: &Headers) -> Option<DtxTransactionKind> {
        let token = headers.get_optional_str(&DTX_IDEMPOTENCY_TOKEN)?;
        if token.trim().is_empty() || uuid::Uuid::parse_str(token).is_err() {
            return None;
        }
        let resource_type = headers.get_optional_str(&DTX_RESOURCE_TYPE)?;
        if !resource_type
            .eq_ignore_ascii_case(crate::models::cosmos_headers::DTX_RESOURCE_TYPE_HEADER_VALUE)
        {
            return None;
        }
        match headers.get_optional_str(&DTX_OPERATION_TYPE)? {
            value if value.eq_ignore_ascii_case("CommitDistributedTransaction") => {
                Some(DtxTransactionKind::Write)
            }
            value if value.eq_ignore_ascii_case("Read") => Some(DtxTransactionKind::Read),
            _ => None,
        }
    }

    #[cfg(feature = "unstable_dtx")]
    fn validate_dtx_operation_indexes(operations: &[DtxOperation]) -> Result<(), String> {
        let mut seen = vec![false; operations.len()];
        for (position, operation) in operations.iter().enumerate() {
            if operation.index >= operations.len() {
                return Err(format!(
                    "Distributed transaction operation index {} is out of range for {} operations",
                    operation.index,
                    operations.len()
                ));
            }
            if operation.index != position {
                return Err(format!(
                    "Distributed transaction operation index {} does not match request position {}",
                    operation.index, position
                ));
            }
            if std::mem::replace(&mut seen[operation.index], true) {
                return Err(format!(
                    "Distributed transaction operation index {} is duplicated",
                    operation.index
                ));
            }
        }
        Ok(())
    }

    /// Per-operation outcome captured from a nested point-operation response.
    #[cfg(feature = "unstable_dtx")]
    struct DtxOpOutcome {
        status: StatusCode,
        sub_status: Option<u32>,
        etag: Option<String>,
        session_token: Option<String>,
        pk_range_id: Option<String>,
        local_lsn: Option<u64>,
        request_charge: f64,
        resource_body: Option<serde_json::Value>,
    }

    #[cfg(feature = "unstable_dtx")]
    async fn dtx_point_outcome(response: AsyncRawResponse) -> DtxOpOutcome {
        let raw = match response.try_into_raw_response().await {
            Ok(raw) => raw,
            // Emulator responses are always buffered, so a failure here is an
            // internal invariant violation, not malformed input. Synthesize a
            // 500 outcome rather than panicking inside the request handler.
            Err(_) => {
                return DtxOpOutcome {
                    status: StatusCode::InternalServerError,
                    sub_status: None,
                    etag: None,
                    session_token: None,
                    pk_range_id: None,
                    local_lsn: None,
                    request_charge: 1.0,
                    resource_body: None,
                }
            }
        };
        let status = raw.status();
        let headers = raw.headers().clone();
        let body_bytes = raw.body().as_ref();
        let sub_status = headers
            .get_optional_str(&SUBSTATUS)
            .and_then(|value| value.parse::<u32>().ok());
        let etag = headers.get_optional_str(&ETAG).map(str::to_owned);
        let session_token = headers.get_optional_str(&SESSION_TOKEN).map(str::to_owned);
        let pk_range_id = headers
            .get_optional_str(&PARTITION_KEY_RANGE_ID)
            .map(str::to_owned);
        let local_lsn = headers
            .get_optional_str(&LOCAL_LSN)
            .and_then(|value| value.parse::<u64>().ok());
        let request_charge = headers
            .get_optional_str(&REQUEST_CHARGE)
            .and_then(|value| value.parse::<f64>().ok())
            .unwrap_or(1.0);
        // Capture the resource body only for successful operations. On a
        // non-success status the body is an error envelope; using a field-name
        // heuristic (e.g. a top-level `code`) would wrongly strip valid user
        // documents that happen to contain that field.
        let resource_body = if status.is_success() && !body_bytes.is_empty() {
            serde_json::from_slice::<serde_json::Value>(body_bytes).ok()
        } else {
            None
        };
        DtxOpOutcome {
            status,
            sub_status,
            etag,
            session_token,
            pk_range_id,
            local_lsn,
            request_charge,
            resource_body,
        }
    }

    /// Serializes a single per-operation result into the `.NET`-shaped wire
    /// object consumed by `DistributedTransactionResponse::from_body`.
    #[cfg(feature = "unstable_dtx")]
    #[allow(clippy::too_many_arguments)]
    fn dtx_op_json(
        index: usize,
        status: StatusCode,
        sub_status: Option<u32>,
        etag: Option<&str>,
        session_token: Option<&str>,
        pk_range_id: Option<&str>,
        local_lsn: Option<u64>,
        request_charge: f64,
        resource_body: Option<&serde_json::Value>,
    ) -> serde_json::Value {
        let mut result = serde_json::Map::new();
        result.insert("index".to_owned(), serde_json::json!(index));
        result.insert(
            "statusCode".to_owned(),
            serde_json::json!(u16::from(status)),
        );
        result.insert(
            "subStatusCode".to_owned(),
            serde_json::json!(sub_status.unwrap_or_default()),
        );
        result.insert("isRetriable".to_owned(), serde_json::json!(false));
        if let Some(etag) = etag {
            result.insert("eTag".to_owned(), serde_json::json!(etag));
        }
        if let Some(session_token) = session_token {
            result.insert("sessionToken".to_owned(), serde_json::json!(session_token));
        }
        if let Some(pk_range_id) = pk_range_id {
            result.insert(
                "partitionKeyRangeId".to_owned(),
                serde_json::json!(pk_range_id),
            );
        }
        if let Some(local_lsn) = local_lsn {
            result.insert("localLsn".to_owned(), serde_json::json!(local_lsn));
        }
        result.insert(
            "requestCharge".to_owned(),
            serde_json::json!(request_charge),
        );
        if let Some(resource_body) = resource_body {
            result.insert("resourceBody".to_owned(), resource_body.clone());
        }
        serde_json::Value::Object(result)
    }

    #[cfg(feature = "unstable_dtx")]
    async fn execute_dtx_point_operation(
        store: &Arc<EmulatorStore>,
        region_name: &str,
        operation: &DtxOperation,
        start: Instant,
    ) -> AsyncRawResponse {
        if operation.operation_type.eq_ignore_ascii_case("Patch") {
            return handle_dtx_patch_operation(store, region_name, operation, start).await;
        }

        let operation_type = match operation.operation_type.as_str() {
            "Create" => OperationType::Create,
            "Read" => OperationType::Read,
            "Replace" => OperationType::Replace,
            "Upsert" => OperationType::Upsert,
            "Delete" => OperationType::Delete,
            other => {
                return error_response(
                    StatusCode::BadRequest,
                    None,
                    "BadRequest",
                    &format!("Unsupported DTX operation type '{other}'"),
                    0.0,
                    "",
                    start,
                )
                .build()
            }
        };

        let point_body = match operation.resource_body.as_ref().map(serde_json::to_vec) {
            None => Vec::new(),
            Some(Ok(body)) => body,
            Some(Err(error)) => {
                return error_response(
                    StatusCode::BadRequest,
                    None,
                    "BadRequest",
                    &format!("Failed to serialize DTX operation resource body: {error}"),
                    0.0,
                    "",
                    start,
                )
                .build()
            }
        };
        let parsed = ParsedRequest {
            operation: operation_type.clone(),
            db_id: Some(operation.database_name.clone()),
            coll_id: Some(operation.collection_name.clone()),
            doc_id: Some(operation.id.clone()),
            offer_id: None,
            partition_key_header: Some(operation.partition_key.to_string()),
            if_match: operation.if_match.clone(),
            if_none_match: operation.if_none_match.clone(),
            if_modified_since: None,
            session_token: operation.session_token.clone(),
            read_consistency_strategy: None,
            activity_id: None,
            content_response_on_write: true,
            offer_throughput: None,
            offer_autopilot_settings: None,
            max_item_count: None,
            continuation: None,
            partition_key_range_id: None,
            start_epk: None,
            end_epk: None,
            routing_start_epk: None,
            routing_end_epk: None,
            effective_partition_key: None,
            is_query_plan: false,
            is_batch: false,
            binary_response: false,
            is_upsert: matches!(operation_type, OperationType::Upsert),
            a_im: None,
            change_feed_wire_format_version: None,
            request_host: None,
        };

        match operation_type {
            OperationType::Create => {
                handle_create_locked(store, region_name, &parsed, &point_body, start).await
            }
            OperationType::Read => handle_read(store, region_name, &parsed, start),
            OperationType::Replace => {
                handle_replace_locked(store, region_name, &parsed, &point_body, start).await
            }
            OperationType::Upsert => {
                handle_upsert_locked(store, region_name, &parsed, &point_body, start).await
            }
            OperationType::Delete => handle_delete_locked(store, region_name, &parsed, start).await,
            _ => unreachable!(),
        }
    }

    #[cfg(feature = "unstable_dtx")]
    async fn handle_dtx_patch_operation(
        store: &Arc<EmulatorStore>,
        region_name: &str,
        operation: &DtxOperation,
        start: Instant,
    ) -> AsyncRawResponse {
        let Some(resource_body) = operation.resource_body.as_ref() else {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "DTX Patch operation requires a resourceBody",
                0.0,
                "",
                start,
            )
            .build();
        };
        let (patch, condition) = match parse_dtx_patch_body(resource_body) {
            Ok(parsed) => parsed,
            Err(message) => {
                return error_response(
                    StatusCode::BadRequest,
                    None,
                    "BadRequest",
                    &message,
                    0.0,
                    "",
                    start,
                )
                .build()
            }
        };

        let db_id = &operation.database_name;
        let coll_id = &operation.collection_name;
        let region_ref = match store.region(region_name) {
            Some(region_ref) => region_ref,
            None => return not_found_region(start),
        };
        if !region_ref.database_exists(db_id) {
            return error_response(
                StatusCode::NotFound,
                None,
                "NotFound",
                &format!("Database '{}' does not exist", operation.database_name),
                0.0,
                "",
                start,
            )
            .build();
        }

        let parsed = dtx_operation_as_parsed_request(operation);
        let result = region_ref.with_container(db_id, coll_id, |state| {
            let empty_body = serde_json::Value::Null;
            let (_, epk) = match resolve_partition_key(&parsed, &empty_body, &state.metadata) {
                Ok(value) => value,
                Err(error) => return Err(bad_partition_key_response(error, start)),
            };
            let partition = match state.find_partition(&epk) {
                Some(partition) => partition,
                None => {
                    return Err(error_response(
                        StatusCode::InternalServerError,
                        None,
                        "InternalError",
                        "No partition found for EPK",
                        1.0,
                        "",
                        start,
                    )
                    .build())
                }
            };
            if let Some(response) = check_partition_lock(partition, start) {
                return Err(response);
            }

            let charge = 1.0;
            let region_id = store.config().region_id_for(region_name);
            let new_doc = {
                let mut docs = partition.documents.write().unwrap();
                let logical = docs.entry(epk.clone()).or_default();
                let Some(current) = logical.get(&operation.id).cloned() else {
                    let token = session_token_for(
                        partition,
                        region_id,
                        incoming_session_for(&parsed, partition.id).as_ref(),
                    );
                    return Err(error_response(
                        StatusCode::NotFound,
                        None,
                        "NotFound",
                        &format!(
                            "Entity with the specified id does not exist in the system. ResourceId: {}",
                            operation.id
                        ),
                        1.0,
                        &token,
                        start,
                    )
                    .build());
                };

                if operation
                    .if_match
                    .as_ref()
                    .is_some_and(|etag| etag != &current.etag)
                {
                    let token = session_token_for(
                        partition,
                        region_id,
                        incoming_session_for(&parsed, partition.id).as_ref(),
                    );
                    return Err(error_response(
                        StatusCode::PreconditionFailed,
                        None,
                        "PreconditionFailed",
                        "One of the specified pre-condition is not met.",
                        1.0,
                        &token,
                        start,
                    )
                    .build());
                }

                match patch_condition_matches(condition.as_deref(), &current.body) {
                    Ok(true) => {}
                    Ok(false) => {
                        let token = session_token_for(
                            partition,
                            region_id,
                            incoming_session_for(&parsed, partition.id).as_ref(),
                        );
                        return Err(error_response(
                            StatusCode::PreconditionFailed,
                            Some(PATCH_CONDITION_NOT_MET_SUBSTATUS.into()),
                            "PreconditionFailed",
                            "Patch condition was not met.",
                            1.0,
                            &token,
                            start,
                        )
                        .build());
                    }
                    Err(message) => {
                        return Err(error_response(
                            StatusCode::BadRequest,
                            None,
                            "BadRequest",
                            &message,
                            1.0,
                            "",
                            start,
                        )
                        .build())
                    }
                }

                if let Some(response) =
                    check_throttle(partition, charge, store.config().throttling_enabled(), start)
                {
                    return Err(response);
                }

                let mut patched_body = current.body.clone();
                if let Err(error) = apply_patch_ops(&mut patched_body, &patch.operations) {
                    return Err(error_response(
                        StatusCode::BadRequest,
                        None,
                        "BadRequest",
                        &error.to_string(),
                        1.0,
                        "",
                        start,
                    )
                    .build());
                }

                let lsn = partition.advance_lsn();
                partition.advance_local_lsn();
                let ts = current_timestamp();
                let etag = new_etag();
                inject_system_properties(&current.rid, &current.self_link, &etag, ts, &mut patched_body);
                let body_size_bytes = serde_json::to_vec(&patched_body).map_or(0, |bytes| bytes.len());
                let new_doc = StoredDocument {
                    body: patched_body.clone(),
                    id: operation.id.clone(),
                    rid: current.rid,
                    etag: etag.clone(),
                    ts,
                    self_link: current.self_link,
                    lsn,
                    epk: epk.clone(),
                    body_size_bytes,
                    source_region: region_name.to_string(),
                };
                logical.insert(operation.id.clone(), new_doc.clone());
                new_doc
            };

            let token = session_token_for(
                partition,
                region_id,
                incoming_session_for(&parsed, partition.id).as_ref(),
            );
            let headers = Some(PointResponseHeaders::from_partition(
                partition,
                store.next_transport_request_id(),
            ));
            Ok((new_doc, token, charge, headers))
        });

        match result {
            Some(Ok((doc, token, charge, headers))) => {
                store.replicate(region_name, db_id, coll_id, &doc, false);
                // A stored document, so it is normalized the way the service
                // renders one in text. Text-only: DTX has no binary format.
                let builder = success_response_with_format(
                    StatusCode::Ok,
                    &doc.body,
                    false,
                    charge,
                    &token,
                    start,
                );
                decorate_point_response(builder, headers, Some(doc.lsn)).build()
            }
            Some(Err(response)) => response,
            None => container_not_found(db_id, coll_id, start),
        }
    }

    #[cfg(feature = "unstable_dtx")]
    fn parse_dtx_patch_body(
        resource_body: &serde_json::Value,
    ) -> Result<(PatchInstructions, Option<String>), String> {
        let mut body = resource_body.clone();
        let condition = match body.as_object_mut().and_then(|map| map.remove("condition")) {
            Some(serde_json::Value::String(condition)) if !condition.trim().is_empty() => {
                Some(condition)
            }
            Some(serde_json::Value::String(_)) => None,
            Some(_) => return Err("DTX patch condition must be a string".to_owned()),
            None => None,
        };
        let patch = serde_json::from_value::<PatchInstructions>(body)
            .map_err(|error| format!("invalid DTX patch resourceBody: {error}"))?;
        Ok((patch, condition))
    }

    #[cfg(feature = "unstable_dtx")]
    fn is_dtx_write_transaction(operations: &[DtxOperation]) -> bool {
        operations
            .iter()
            .any(|operation| !operation.operation_type.eq_ignore_ascii_case("Read"))
    }

    /// Executes a write (or mixed read/write) distributed transaction with
    /// two-phase-commit semantics: every operation is validated ("prepared")
    /// before any mutation is applied, and a runtime failure during commit
    /// rolls back every already-applied mutation.
    ///
    /// Isolation note: the prepare, commit, and rollback phases acquire the
    /// partition lock per operation rather than holding a transaction-wide lock,
    /// so the emulator's DTX atomicity guarantee assumes a single writer per
    /// partition at a time (as in the test harness). It is not isolated against
    /// concurrent writers mutating the same partition mid-transaction.
    #[cfg(feature = "unstable_dtx")]
    async fn handle_dtx_write_transaction(
        store: &Arc<EmulatorStore>,
        region_name: &str,
        operations: &[DtxOperation],
        start: Instant,
    ) -> AsyncRawResponse {
        let write_lock = store.document_write_lock();
        let _write_guard = write_lock.lock().await;
        let replication_barrier = store.replication_barrier();
        let _replication_guard = replication_barrier.read().await;
        handle_dtx_write_transaction_locked(store, region_name, operations, start).await
    }

    #[cfg(feature = "unstable_dtx")]
    async fn handle_dtx_write_transaction_locked(
        store: &Arc<EmulatorStore>,
        region_name: &str,
        operations: &[DtxOperation],
        start: Instant,
    ) -> AsyncRawResponse {
        // Phase 1 (prepare): every participant votes. Any "No" vote (a validation
        // failure such as a conflict or failed pre-condition) aborts the whole
        // transaction before a single mutation is applied.
        let votes: Vec<Option<DtxPreflightFailure>> = operations
            .iter()
            .map(|operation| preflight_dtx_write_operation(store, region_name, operation).err())
            .collect();
        if votes.iter().any(Option::is_some) {
            return dtx_write_abort_response(operations, &votes, start);
        }

        // Buffer replication for the duration of the commit so a rollback can
        // discard replicas that were never durably committed. The buffer is
        // replayed on success and dropped on abort (below), and is safe because
        // this path holds `document_write_lock` for the whole transaction.
        store.begin_dtx_replication_capture();

        // Phase 2 (commit): apply each operation, capturing a pre-image first so a
        // runtime failure (e.g. throttling) can roll back every mutation that was
        // already applied, preserving all-or-nothing semantics.
        let mut outcomes: Vec<DtxOpOutcome> = Vec::with_capacity(operations.len());
        let mut applied: Vec<(usize, DtxPreimage)> = Vec::new();
        let mut failed_index: Option<usize> = None;
        for (index, operation) in operations.iter().enumerate() {
            let is_write = !operation.operation_type.eq_ignore_ascii_case("Read");
            let preimage = if is_write {
                capture_dtx_preimage(store, region_name, operation)
            } else {
                None
            };
            let outcome = dtx_point_outcome(
                execute_dtx_point_operation(store, region_name, operation, start).await,
            )
            .await;
            // Reads legitimately return 304 Not Modified (If-None-Match); treat
            // that as committed so a mixed read/write transaction is not aborted,
            // consistent with the read path's is_read_success_status.
            let committed = if is_write {
                outcome.status.is_success()
            } else {
                is_read_success_status(outcome.status)
            };
            outcomes.push(outcome);
            if committed {
                if let Some(preimage) = preimage {
                    applied.push((index, preimage));
                }
            } else {
                failed_index = Some(index);
                break;
            }
        }

        if let Some(failed_index) = failed_index {
            for (index, preimage) in applied.iter().rev() {
                restore_dtx_preimage(store, region_name, &operations[*index], preimage);
            }
            // Drop the buffered replicas: the transaction aborted, so the
            // rolled-back writes must never reach secondary regions.
            store.abort_dtx_replication_capture();
            let failed = &outcomes[failed_index];
            return dtx_write_runtime_abort_response(
                operations,
                operations.len(),
                failed_index,
                failed.status,
                failed.sub_status,
                start,
            );
        }

        // The transaction committed; release the buffered replicas to
        // secondary regions.
        store.commit_dtx_replication_capture();
        dtx_commit_response(&outcomes, start)
    }

    /// Executes a read-only distributed transaction, producing a confirmed
    /// point-in-time snapshot across all reads. If any read fails, the reads
    /// that individually succeeded never contributed to a snapshot, so they are
    /// rewritten to 424 FailedDependency (body stripped) and the surviving
    /// failure codes are promoted into the response envelope.
    #[cfg(feature = "unstable_dtx")]
    async fn handle_dtx_read_transaction(
        store: &Arc<EmulatorStore>,
        region_name: &str,
        operations: &[DtxOperation],
        start: Instant,
    ) -> AsyncRawResponse {
        let mut outcomes: Vec<DtxOpOutcome> = Vec::with_capacity(operations.len());
        for operation in operations {
            outcomes.push(
                dtx_point_outcome(
                    execute_dtx_point_operation(store, region_name, operation, start).await,
                )
                .await,
            );
        }

        let snapshot_failed = outcomes
            .iter()
            .any(|outcome| !is_read_success_status(outcome.status));
        if snapshot_failed {
            for outcome in &mut outcomes {
                if is_read_success_status(outcome.status) {
                    outcome.status = StatusCode::FailedDependency;
                    outcome.sub_status = None;
                    outcome.etag = None;
                    outcome.session_token = None;
                    outcome.resource_body = None;
                }
            }
        }

        let envelope = promote_dtx_read_envelope(&outcomes);
        dtx_read_response(operations, envelope, &outcomes, start)
    }

    /// Snapshot of a document (and its partition LSN counters) before a write op
    /// is applied, used to roll the mutation back on abort.
    #[cfg(feature = "unstable_dtx")]
    struct DtxPreimage {
        epk: Epk,
        document: Option<StoredDocument>,
        lsn: u64,
        local_lsn: u64,
        vector_clock_version: u64,
    }

    /// Captures the current stored document (if any) targeted by a write op so
    /// it can be restored verbatim if the transaction later aborts.
    #[cfg(feature = "unstable_dtx")]
    fn capture_dtx_preimage(
        store: &Arc<EmulatorStore>,
        region_name: &str,
        operation: &DtxOperation,
    ) -> Option<DtxPreimage> {
        let region_ref = store.region(region_name)?;
        region_ref
            .with_container(
                &operation.database_name,
                &operation.collection_name,
                |state| {
                    let parsed = dtx_operation_as_parsed_request(operation);
                    let body = dtx_partition_key_body(operation);
                    let (_, epk) = resolve_partition_key(&parsed, &body, &state.metadata).ok()?;
                    let partition = state.find_partition(&epk)?;
                    let document = partition
                        .documents
                        .read()
                        .unwrap()
                        .get(&epk)
                        .and_then(|logical| logical.get(&operation.id))
                        .cloned();
                    Some(DtxPreimage {
                        epk,
                        document,
                        lsn: partition.current_lsn(),
                        local_lsn: partition.current_local_lsn(),
                        vector_clock_version: partition.current_version(),
                    })
                },
            )
            .flatten()
    }

    /// Restores a previously captured pre-image, undoing an applied write op.
    #[cfg(feature = "unstable_dtx")]
    fn restore_dtx_preimage(
        store: &Arc<EmulatorStore>,
        region_name: &str,
        operation: &DtxOperation,
        preimage: &DtxPreimage,
    ) {
        let Some(region_ref) = store.region(region_name) else {
            return;
        };
        region_ref.with_container(
            &operation.database_name,
            &operation.collection_name,
            |state| {
                let Some(partition) = state.find_partition(&preimage.epk) else {
                    return;
                };
                let mut documents = partition.documents.write().unwrap();
                let logical = documents.entry(preimage.epk.clone()).or_default();
                match &preimage.document {
                    Some(document) => {
                        logical.insert(operation.id.clone(), document.clone());
                    }
                    None => {
                        logical.remove(&operation.id);
                    }
                }
                // Reset the partition counters advanced by the applied write so
                // the abort leaves no LSN progress behind. Rollback runs in
                // reverse order, so the earliest pre-image restores the final
                // pre-transaction value.
                partition.restore_counters(
                    preimage.lsn,
                    preimage.local_lsn,
                    preimage.vector_clock_version,
                );
            },
        );
    }

    #[cfg(feature = "unstable_dtx")]
    fn is_read_success_status(status: StatusCode) -> bool {
        matches!(u16::from(status), 200 | 304)
    }

    /// Promotes the distinct per-operation codes into a read envelope status,
    /// ignoring 424 FailedDependency: a single distinct code surfaces as-is,
    /// two or more distinct codes become 207 MultiStatus.
    #[cfg(feature = "unstable_dtx")]
    fn promote_dtx_read_envelope(outcomes: &[DtxOpOutcome]) -> StatusCode {
        let mut distinct: Vec<StatusCode> = Vec::new();
        for outcome in outcomes {
            if u16::from(outcome.status) == 424 {
                continue;
            }
            if !distinct.contains(&outcome.status) {
                distinct.push(outcome.status);
            }
        }
        match distinct.as_slice() {
            [] => StatusCode::Ok,
            [single] => *single,
            _ => StatusCode::from(207_u16),
        }
    }

    #[cfg(feature = "unstable_dtx")]
    struct DtxPreflightFailure {
        status: StatusCode,
        sub_status: Option<u16>,
        message: String,
    }

    #[cfg(feature = "unstable_dtx")]
    fn preflight_failure(
        status: StatusCode,
        sub_status: Option<u16>,
        message: impl Into<String>,
    ) -> DtxPreflightFailure {
        DtxPreflightFailure {
            status,
            sub_status,
            message: message.into(),
        }
    }

    #[cfg(feature = "unstable_dtx")]
    fn preflight_dtx_write_operation(
        store: &Arc<EmulatorStore>,
        region_name: &str,
        operation: &DtxOperation,
    ) -> Result<(), DtxPreflightFailure> {
        if operation.operation_type.eq_ignore_ascii_case("Read") {
            return Ok(());
        }

        if matches!(
            operation.operation_type.as_str(),
            "Create" | "Replace" | "Upsert" | "Patch"
        ) && operation.resource_body.is_none()
        {
            return Err(preflight_failure(
                StatusCode::BadRequest,
                None,
                format!(
                    "DTX {} operation requires a resourceBody",
                    operation.operation_type
                ),
            ));
        }

        let region_ref = store.region(region_name).ok_or_else(|| {
            preflight_failure(StatusCode::NotFound, None, "Region does not exist")
        })?;
        if !region_ref.database_exists(&operation.database_name) {
            return Err(preflight_failure(
                StatusCode::NotFound,
                None,
                format!("Database '{}' does not exist", operation.database_name),
            ));
        }

        let outcome = region_ref.with_container(
            &operation.database_name,
            &operation.collection_name,
            |state| {
                let parsed = dtx_operation_as_parsed_request(operation);
                let body = operation
                    .resource_body
                    .as_ref()
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                if matches!(
                    operation.operation_type.as_str(),
                    "Create" | "Replace" | "Upsert"
                ) {
                    match body.get("id").and_then(|value| value.as_str()) {
                        Some(body_id) if body_id == operation.id => {}
                        Some(body_id) => {
                            return Err(preflight_failure(
                                StatusCode::BadRequest,
                                None,
                                format!(
                                    "Document id in request body ('{body_id}') must match the DTX operation id ('{}')",
                                    operation.id
                                ),
                            ));
                        }
                        None => {
                            return Err(preflight_failure(
                                StatusCode::BadRequest,
                                None,
                                "DTX create, replace, and upsert operations require resourceBody.id",
                            ));
                        }
                    }
                }
                let partition_key_body = dtx_partition_key_body(operation);
                let (_, epk) = resolve_partition_key(&parsed, &partition_key_body, &state.metadata).map_err(
                    |error| {
                        preflight_failure(
                            StatusCode::BadRequest,
                            None,
                            format!("invalid partition key: {error}"),
                        )
                    },
                )?;
                let partition = state.find_partition(&epk).ok_or_else(|| {
                    preflight_failure(
                        StatusCode::InternalServerError,
                        None,
                        "No partition found for EPK",
                    )
                })?;
                if partition.is_locked() {
                    return Err(preflight_failure(
                        StatusCode::Gone,
                        Some(PARTITION_SPLIT_OR_MERGE_SUBSTATUS),
                        "Partition is being split or merged.",
                    ));
                }

                let docs = partition.documents.read().unwrap();
                let existing = docs.get(&epk).and_then(|logical| logical.get(&operation.id));
                match operation.operation_type.as_str() {
                    "Create" => {
                        if existing.is_some() {
                            return Err(preflight_failure(
                                StatusCode::Conflict,
                                None,
                                format!(
                                    "Entity with the specified id already exists in the system. ResourceId: {}",
                                    operation.id
                                ),
                            ));
                        }
                    }
                    "Replace" | "Delete" => {
                        let Some(existing) = existing else {
                            return Err(preflight_failure(
                                StatusCode::NotFound,
                                None,
                                format!(
                                    "Entity with the specified id does not exist in the system. ResourceId: {}",
                                    operation.id
                                ),
                            ));
                        };
                        if operation
                            .if_match
                            .as_ref()
                            .is_some_and(|etag| etag != &existing.etag)
                        {
                            return Err(preflight_failure(
                                StatusCode::PreconditionFailed,
                                None,
                                "One of the specified pre-condition is not met.",
                            ));
                        }
                    }
                    "Patch" => {
                        let Some(existing) = existing else {
                            return Err(preflight_failure(
                                StatusCode::NotFound,
                                None,
                                format!(
                                    "Entity with the specified id does not exist in the system. ResourceId: {}",
                                    operation.id
                                ),
                            ));
                        };
                        if operation
                            .if_match
                            .as_ref()
                            .is_some_and(|etag| etag != &existing.etag)
                        {
                            return Err(preflight_failure(
                                StatusCode::PreconditionFailed,
                                None,
                                "One of the specified pre-condition is not met.",
                            ));
                        }
                        let (_, condition) = parse_dtx_patch_body(&body).map_err(|message| {
                            preflight_failure(StatusCode::BadRequest, None, message)
                        })?;
                        match patch_condition_matches(condition.as_deref(), &existing.body) {
                            Ok(true) => {}
                            Ok(false) => {
                                return Err(preflight_failure(
                                    StatusCode::PreconditionFailed,
                                    Some(PATCH_CONDITION_NOT_MET_SUBSTATUS),
                                    "Patch condition was not met.",
                                ));
                            }
                            Err(message) => {
                                return Err(preflight_failure(
                                    StatusCode::BadRequest,
                                    None,
                                    message,
                                ));
                            }
                        }
                    }
                    "Upsert" => {}
                    other => {
                        return Err(preflight_failure(
                            StatusCode::BadRequest,
                            None,
                            format!("Unsupported DTX operation type '{other}'"),
                        ));
                    }
                }
                Ok(())
            },
        );

        match outcome {
            Some(result) => result,
            None => Err(preflight_failure(
                StatusCode::NotFound,
                None,
                format!(
                    "Container '{}/{}' does not exist",
                    operation.database_name, operation.collection_name
                ),
            )),
        }
    }

    #[cfg(feature = "unstable_dtx")]
    fn dtx_operation_as_parsed_request(operation: &DtxOperation) -> ParsedRequest {
        ParsedRequest {
            operation: OperationType::Read,
            db_id: Some(operation.database_name.clone()),
            coll_id: Some(operation.collection_name.clone()),
            doc_id: Some(operation.id.clone()),
            offer_id: None,
            partition_key_header: Some(operation.partition_key.to_string()),
            if_match: operation.if_match.clone(),
            if_none_match: operation.if_none_match.clone(),
            if_modified_since: None,
            session_token: operation.session_token.clone(),
            read_consistency_strategy: None,
            activity_id: None,
            content_response_on_write: true,
            offer_throughput: None,
            offer_autopilot_settings: None,
            max_item_count: None,
            continuation: None,
            partition_key_range_id: None,
            start_epk: None,
            end_epk: None,
            routing_start_epk: None,
            routing_end_epk: None,
            effective_partition_key: None,
            is_query_plan: false,
            is_batch: false,
            binary_response: false,
            is_upsert: false,
            a_im: None,
            change_feed_wire_format_version: None,
            request_host: None,
        }
    }

    /// Returns an item document only for DTX operations whose resource body is
    /// the document itself. PATCH carries a PatchInstructions envelope, while
    /// Delete and Read have no document body to validate against the PK header.
    #[cfg(feature = "unstable_dtx")]
    fn dtx_partition_key_body(operation: &DtxOperation) -> serde_json::Value {
        if matches!(
            operation.operation_type.as_str(),
            "Create" | "Replace" | "Upsert"
        ) {
            operation
                .resource_body
                .as_ref()
                .cloned()
                .unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::Value::Null
        }
    }

    /// Builds the 200 envelope for a fully-committed write transaction.
    #[cfg(feature = "unstable_dtx")]
    fn dtx_commit_response(outcomes: &[DtxOpOutcome], start: Instant) -> AsyncRawResponse {
        let mut total_charge = 0.0;
        let operation_responses: Vec<serde_json::Value> = outcomes
            .iter()
            .enumerate()
            .map(|(index, outcome)| {
                total_charge += outcome.request_charge;
                dtx_op_json(
                    index,
                    outcome.status,
                    outcome.sub_status,
                    outcome.etag.as_deref(),
                    outcome.session_token.as_deref(),
                    outcome.pk_range_id.as_deref(),
                    outcome.local_lsn,
                    outcome.request_charge,
                    None,
                )
            })
            .collect();
        let response_body = serde_json::json!({
            "operationResponses": operation_responses,
        });
        dtx_response_builder(StatusCode::Ok, start)
            .with_request_charge(total_charge)
            .with_json_body(&response_body)
            .build()
    }

    /// Builds the 452 abort envelope for a write transaction that failed during
    /// the prepare phase. "No" voters keep their real failure code so the caller
    /// sees the root cause; every "Yes" voter was prepared but rolled back and
    /// surfaces as 453 (sub-status 5415, DtcOperationRolledBack).
    #[cfg(feature = "unstable_dtx")]
    fn dtx_write_abort_response(
        operations: &[DtxOperation],
        votes: &[Option<DtxPreflightFailure>],
        start: Instant,
    ) -> AsyncRawResponse {
        let mut diagnostic: Option<String> = None;
        let operation_responses: Vec<serde_json::Value> = votes
            .iter()
            .enumerate()
            .map(|(index, vote)| match vote {
                Some(failure) => {
                    if diagnostic.is_none() {
                        diagnostic = Some(failure.message.clone());
                    }
                    dtx_op_json(
                        operations[index].index,
                        failure.status,
                        failure.sub_status.map(u32::from),
                        None,
                        None,
                        None,
                        None,
                        1.0,
                        None,
                    )
                }
                None => dtx_op_json(
                    operations[index].index,
                    StatusCode::from(DTX_ROLLED_BACK_STATUS),
                    Some(DTX_ROLLED_BACK_SUBSTATUS),
                    None,
                    None,
                    None,
                    None,
                    1.0,
                    None,
                ),
            })
            .collect();
        let response_body = serde_json::json!({
            "isRetriable": false,
            "diagnosticString": diagnostic
                .unwrap_or_else(|| "distributed transaction aborted".to_owned()),
            "operationResponses": operation_responses,
        });
        dtx_response_builder(StatusCode::from(452_u16), start)
            .with_request_charge(1.0)
            .with_json_body(&response_body)
            .build()
    }

    /// Builds the 452 abort envelope for a write transaction that failed at
    /// commit time (after prepare succeeded). The failing participant keeps its
    /// code; all others were rolled back and surface as 453 / 5415.
    #[cfg(feature = "unstable_dtx")]
    fn dtx_write_runtime_abort_response(
        operations: &[DtxOperation],
        operation_count: usize,
        failed_index: usize,
        failed_status: StatusCode,
        failed_sub_status: Option<u32>,
        start: Instant,
    ) -> AsyncRawResponse {
        let operation_responses: Vec<serde_json::Value> = (0..operation_count)
            .map(|index| {
                if index == failed_index {
                    dtx_op_json(
                        operations[index].index,
                        failed_status,
                        failed_sub_status,
                        None,
                        None,
                        None,
                        None,
                        1.0,
                        None,
                    )
                } else {
                    dtx_op_json(
                        operations[index].index,
                        StatusCode::from(DTX_ROLLED_BACK_STATUS),
                        Some(DTX_ROLLED_BACK_SUBSTATUS),
                        None,
                        None,
                        None,
                        None,
                        1.0,
                        None,
                    )
                }
            })
            .collect();
        let response_body = serde_json::json!({
            "isRetriable": false,
            "diagnosticString":
                "distributed transaction rolled back after a participant failed to commit",
            "operationResponses": operation_responses,
        });
        dtx_response_builder(StatusCode::from(452_u16), start)
            .with_request_charge(1.0)
            .with_json_body(&response_body)
            .build()
    }

    /// Builds the response envelope for a read transaction from its (possibly
    /// rewritten) per-operation outcomes.
    #[cfg(feature = "unstable_dtx")]
    fn dtx_read_response(
        operations: &[DtxOperation],
        envelope: StatusCode,
        outcomes: &[DtxOpOutcome],
        start: Instant,
    ) -> AsyncRawResponse {
        let mut total_charge = 0.0;
        let operation_responses: Vec<serde_json::Value> = outcomes
            .iter()
            .enumerate()
            .map(|(index, outcome)| {
                total_charge += outcome.request_charge;
                dtx_op_json(
                    operations[index].index,
                    outcome.status,
                    outcome.sub_status,
                    outcome.etag.as_deref(),
                    outcome.session_token.as_deref(),
                    outcome.pk_range_id.as_deref(),
                    None,
                    outcome.request_charge,
                    outcome.resource_body.as_ref(),
                )
            })
            .collect();
        let response_body = serde_json::json!({
            "isRetriable": u16::from(envelope) == 449,
            "operationResponses": operation_responses,
        });
        dtx_response_builder(envelope, start)
            .with_request_charge(total_charge)
            .with_json_body(&response_body)
            .build()
    }

    #[cfg(feature = "unstable_dtx")]
    fn dtx_response_builder(status: StatusCode, start: Instant) -> ResponseBuilder {
        ResponseBuilder::new(status, start)
            .without_header(GLOBAL_COMMITTED_LSN.clone())
            .without_header(QUORUM_ACKED_LSN.clone())
            .without_header(QUORUM_ACKED_LOCAL_LSN.clone())
            .without_header(LOCAL_LSN.clone())
            .without_header(NUMBER_OF_READ_REGIONS.clone())
            .without_header(LAST_STATE_CHANGE_UTC.clone())
            .without_header(RESOURCE_QUOTA.clone())
            .without_header(RESOURCE_USAGE.clone())
    }
    finalize_response(store, response, parsed.activity_id.as_deref()).await
}

fn intended_collection_rid_mismatch(
    store: &EmulatorStore,
    region_name: &str,
    parsed: &ParsedRequest,
    request_headers: &Headers,
    start: Instant,
) -> Option<AsyncRawResponse> {
    let intended_rid = request_headers.get_optional_str(&INTENDED_COLLECTION_RID)?;
    let targets_container_data = match parsed.operation {
        OperationType::ReadPKRanges
        | OperationType::ReadFeedItems
        | OperationType::Create
        | OperationType::Read
        | OperationType::Replace
        | OperationType::Upsert
        | OperationType::Delete
        | OperationType::DeleteByPartitionKey
        | OperationType::QueryItems
        | OperationType::QueryPlan
        | OperationType::Batch
        | OperationType::DeleteContainer
        | OperationType::ReadContainer
        | OperationType::ReplaceContainer
        | OperationType::Unsupported(_) => true,
        #[cfg(feature = "unstable_dtx")]
        OperationType::DistributedTransaction => true,
        _ => false,
    };
    if !targets_container_data {
        return None;
    }

    let db_id = parsed.db_id.as_deref()?;
    let coll_id = parsed.coll_id.as_deref()?;
    let current = store.region(region_name)?.get_container(db_id, coll_id)?;
    if current.metadata.rid == intended_rid {
        return None;
    }

    Some(
        error_response(
            StatusCode::BadRequest,
            Some(
                crate::error::status_codes::substatus::COLLECTION_RID_MISMATCH
                    .value()
                    .into(),
            ),
            "BadRequest",
            "The collection resource ID does not match the intended collection resource ID.",
            0.0,
            "",
            start,
        )
        .build(),
    )
}

// --- Control-Plane Operations ---

fn handle_read_account(
    store: &Arc<EmulatorStore>,
    parsed: &ParsedRequest,
    start: Instant,
) -> AsyncRawResponse {
    let body = account_properties_to_json(store.config(), parsed.request_host.as_deref());
    success_response(StatusCode::Ok, &body, 0.0, "", start)
        .with_item_count(1)
        .build()
}

async fn handle_create_database(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let body: serde_json::Value = match serde_json::from_slice(request_body) {
        Ok(v) => v,
        Err(_) => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Invalid JSON body",
                0.0,
                "",
                start,
            )
            .build();
        }
    };

    let db_id = match body.get("id").and_then(|v| v.as_str()) {
        Some(id) => id.to_string(),
        None => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Missing 'id' field in database creation request",
                0.0,
                "",
                start,
            )
            .build();
        }
    };

    // Serialize the (exists?, create) pair so two concurrent requests for
    // the same database id cannot both observe "does not exist" and both
    // emit 201/Created. The lock is per-`db_id` so unrelated database
    // creates run in parallel.
    let cp_lock = store.control_plane_lock_db(&db_id);
    let _cp_guard = cp_lock.lock().await;

    // Check if already exists
    if let Some(region_ref) = store.region(region_name) {
        if region_ref.database_exists(&db_id) {
            return error_response(
                StatusCode::Conflict,
                None,
                "Conflict",
                &format!(
                    "Entity with the specified id already exists in the system. ResourceId: {}",
                    db_id
                ),
                1.0,
                "",
                start,
            )
            .build();
        }
    }

    let meta = store.create_database_internal(&db_id);
    let response_body = database_to_json(&meta);
    let token = store.advance_master_partition_lsn(region_name);
    if parsed.content_response_on_write {
        success_response(StatusCode::Created, &response_body, 1.0, &token, start)
            .with_etag(&meta.etag)
            .build()
    } else {
        ResponseBuilder::new(StatusCode::Created, start)
            .with_request_charge(1.0)
            .with_session_token(&token)
            .with_etag(&meta.etag)
            .build()
    }
}

fn handle_read_database(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    db_id: &str,
    start: Instant,
) -> AsyncRawResponse {
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };

    match region_ref.get_database(db_id) {
        Some(meta) => {
            let body = database_to_json(&meta);
            success_response(StatusCode::Ok, &body, 1.0, "", start)
                .with_etag(&meta.etag)
                .build()
        }
        None => error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!(
                "Entity with the specified id does not exist in the system. ResourceId: {}",
                db_id
            ),
            0.0,
            "",
            start,
        )
        .build(),
    }
}

async fn handle_delete_database(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    db_id: &str,
    start: Instant,
) -> AsyncRawResponse {
    let control_plane_lock = store.control_plane_lock_db(db_id);
    let _guard = control_plane_lock.lock().await;
    // Delete from all regions (cascade)
    let exists = store
        .region(region_name)
        .map(|r| r.database_exists(db_id))
        .unwrap_or(false);

    if !exists {
        return error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!(
                "Entity with the specified id does not exist in the system. ResourceId: {}",
                db_id
            ),
            0.0,
            "",
            start,
        )
        .build();
    }

    // Cascade-delete: purges buffered replications for this db and prunes
    // the rid-generator's per-db collection counter.
    store.cascade_delete_database(db_id);

    let token = store.advance_master_partition_lsn(region_name);
    ResponseBuilder::new(StatusCode::NoContent, start)
        .with_request_charge(1.0)
        .with_session_token(&token)
        .build()
}

async fn handle_create_container(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    db_id: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let database_lock = store.control_plane_lock_db(db_id);
    let _database_guard = database_lock.lock().await;
    // Verify database exists
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };

    if !region_ref.database_exists(db_id) {
        return error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Database '{}' does not exist", db_id),
            0.0,
            "",
            start,
        )
        .build();
    }

    let body: serde_json::Value = match serde_json::from_slice(request_body) {
        Ok(v) => v,
        Err(_) => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Invalid JSON body",
                0.0,
                "",
                start,
            )
            .build();
        }
    };

    let coll_id = match body.get("id").and_then(|v| v.as_str()) {
        Some(id) => id.to_string(),
        None => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Missing 'id' field",
                0.0,
                "",
                start,
            )
            .build();
        }
    };

    // Check partition key definition
    let pk_def: PartitionKeyDefinition = match body.get("partitionKey") {
        Some(pk_val) => match serde_json::from_value(pk_val.clone()) {
            Ok(pk) => pk,
            Err(_) => {
                return error_response(
                    StatusCode::BadRequest,
                    None,
                    "BadRequest",
                    "Invalid partitionKey definition",
                    0.0,
                    "",
                    start,
                )
                .build();
            }
        },
        None => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Missing partitionKey definition in container creation request",
                0.0,
                "",
                start,
            )
            .build();
        }
    };

    // Check for duplicate
    // Serialize the (exists?, create) pair on the per-(db, coll)
    // control-plane lock, mirroring `handle_create_database`. Without this,
    // two concurrent CreateContainer calls for the same id can both observe
    // "not present" and both proceed to `create_container_with_config_internal`.
    let cp_lock = store.control_plane_lock_coll(db_id, &coll_id);
    let _cp_guard = cp_lock.lock().await;

    if region_ref.container_exists(db_id, &coll_id) {
        return error_response(
            StatusCode::Conflict,
            None,
            "Conflict",
            &format!("Container '{}' already exists", coll_id),
            1.0,
            "",
            start,
        )
        .build();
    }

    // Honor caller-specified provisioned throughput from `x-ms-offer-throughput`.
    // When the header is missing, `ContainerConfig::default()` keeps
    // `provisioned_throughput_ru = None` (no throttling), matching the prior
    // behavior. When present and below the 400 RU/s minimum, surface the same
    // 400/BadRequest the real service would emit instead of silently clamping.
    let mut container_config = ContainerConfig::default();
    if let Some(ru) = parsed.offer_throughput {
        container_config = container_config.with_throughput(ru);
        if let Err(err) = container_config.clone().build() {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                &err.to_string(),
                0.0,
                "",
                start,
            )
            .build();
        }
    }

    let properties = body.as_object().cloned().unwrap_or_default();
    let meta = store.create_container_with_properties_internal(
        db_id,
        &coll_id,
        pk_def,
        container_config,
        properties,
    );
    let response_body = container_to_json(&meta, store.config());
    let token = store.advance_master_partition_lsn(region_name);
    if parsed.content_response_on_write {
        success_response(StatusCode::Created, &response_body, 1.0, &token, start)
            .with_etag(&meta.etag)
            .build()
    } else {
        ResponseBuilder::new(StatusCode::Created, start)
            .with_request_charge(1.0)
            .with_session_token(&token)
            .with_etag(&meta.etag)
            .build()
    }
}

fn handle_read_container(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    db_id: &str,
    coll_id: &str,
    start: Instant,
) -> AsyncRawResponse {
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };

    if !region_ref.database_exists(db_id) {
        return error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Database '{}' does not exist", db_id),
            0.0,
            "",
            start,
        )
        .build();
    }

    match region_ref.get_container(db_id, coll_id) {
        Some(snapshot) => {
            let body = container_to_json(&snapshot.metadata, store.config());
            success_response(StatusCode::Ok, &body, 1.0, "", start)
                .with_etag(&snapshot.metadata.etag)
                .build()
        }
        None => error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Container '{}' does not exist", coll_id),
            0.0,
            "",
            start,
        )
        .build(),
    }
}

async fn handle_replace_container(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    db_id: &str,
    coll_id: &str,
    if_match: Option<&str>,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let body: serde_json::Value = match serde_json::from_slice(request_body) {
        Ok(body) => body,
        Err(_) => {
            return invalid_input_response("Invalid JSON body", start);
        }
    };
    if body.get("id").and_then(serde_json::Value::as_str) != Some(coll_id) {
        return invalid_input_response(
            "Container id in request body must match the resource id in the request URI",
            start,
        );
    }
    let partition_key: PartitionKeyDefinition = match body
        .get("partitionKey")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
    {
        Ok(Some(partition_key)) => partition_key,
        _ => {
            return invalid_input_response("Invalid partitionKey definition", start);
        }
    };

    let database_lock = store.control_plane_lock_db(db_id);
    let _database_guard = database_lock.lock().await;
    let control_plane_lock = store.control_plane_lock_coll(db_id, coll_id);
    let _container_guard = control_plane_lock.lock().await;
    let Some(existing) = store
        .region(region_name)
        .and_then(|region| region.get_container(db_id, coll_id))
    else {
        return container_not_found(db_id, coll_id, start);
    };
    if if_match.is_some_and(|etag| etag != existing.metadata.etag.as_str()) {
        return error_response(
            StatusCode::PreconditionFailed,
            None,
            "PreconditionFailed",
            "One of the specified pre-condition is not met.",
            1.0,
            "",
            start,
        )
        .build();
    }
    if existing.metadata.partition_key != partition_key {
        return invalid_input_response("Container partition key cannot be changed", start);
    }

    let properties = body.as_object().cloned().unwrap_or_default();
    if existing.metadata.properties.get("uniqueKeyPolicy") != properties.get("uniqueKeyPolicy") {
        return error_response(
            StatusCode::Forbidden,
            None,
            "Forbidden",
            "Container unique key policy cannot be changed",
            1.0,
            "",
            start,
        )
        .build();
    }
    let Some(updated) = store.replace_container_properties(db_id, coll_id, properties) else {
        return container_not_found(db_id, coll_id, start);
    };
    let token = store.advance_master_partition_lsn(region_name);
    success_response(
        StatusCode::Ok,
        &container_to_json(&updated, store.config()),
        1.0,
        &token,
        start,
    )
    .with_etag(&updated.etag)
    .build()
}

async fn handle_delete_container(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    db_id: &str,
    coll_id: &str,
    start: Instant,
) -> AsyncRawResponse {
    let database_lock = store.control_plane_lock_db(db_id);
    let _database_guard = database_lock.lock().await;
    let control_plane_lock = store.control_plane_lock_coll(db_id, coll_id);
    let _container_guard = control_plane_lock.lock().await;
    let exists = store
        .region(region_name)
        .map(|r| r.container_exists(db_id, coll_id))
        .unwrap_or(false);

    if !exists {
        return error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Container '{}' does not exist", coll_id),
            0.0,
            "",
            start,
        )
        .build();
    }

    // Cascade-delete: also purges any buffered replications targeted at this
    // container so a paused target region does not silently drop them later.
    store.cascade_delete_container(db_id, coll_id);

    let token = store.advance_master_partition_lsn(region_name);
    ResponseBuilder::new(StatusCode::NoContent, start)
        .with_request_charge(1.0)
        .with_session_token(&token)
        .build()
}

fn handle_read_pkranges(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    db_id: &str,
    coll_id: &str,
    if_none_match: Option<&str>,
    start: Instant,
) -> AsyncRawResponse {
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };

    if !region_ref.database_exists(db_id) {
        return error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Database '{}' does not exist", db_id),
            0.0,
            "",
            start,
        )
        .build();
    }

    region_ref
        .with_container(db_id, coll_id, |state| {
            if let Some(client_etag) = if_none_match {
                if client_etag == state.metadata.etag {
                    return ResponseBuilder::new(StatusCode::NotModified, start)
                        .with_request_charge(1.0)
                        .with_etag(&state.metadata.etag)
                        .build();
                }
            }

            let total = state.physical_partitions.len();
            let page_start = if_none_match
                .and_then(|token| parse_pkrange_page_token(token, &state.metadata.etag))
                .unwrap_or(0)
                .min(total);
            let page_size = state
                .metadata
                .partition_key_range_page_size
                .map(|size| size as usize)
                .unwrap_or(total.max(1));
            let page_end = page_start.saturating_add(page_size).min(total);
            let next_etag = if page_end < total {
                pkrange_page_token(page_end, &state.metadata.etag)
            } else {
                state.metadata.etag.clone()
            };
            let body = pkranges_to_json(state, page_start, page_end);
            success_response(StatusCode::Ok, &body, 1.0, "", start)
                .with_etag(&next_etag)
                .with_item_count((page_end - page_start) as u32)
                .build()
        })
        .unwrap_or_else(|| {
            error_response(
                StatusCode::NotFound,
                None,
                "NotFound",
                &format!("Container '{}' does not exist", coll_id),
                0.0,
                "",
                start,
            )
            .build()
        })
}

fn pkrange_page_token(offset: usize, etag: &str) -> String {
    format!("pkranges/{offset}/{etag}")
}

fn parse_pkrange_page_token(token: &str, expected_etag: &str) -> Option<usize> {
    let token = token.strip_prefix("pkranges/")?;
    let (offset, etag) = token.split_once('/')?;
    (etag == expected_etag)
        .then(|| offset.parse::<usize>().ok())
        .flatten()
}

fn paginate_values(
    values: Vec<serde_json::Value>,
    max_item_count: Option<i32>,
    continuation: Option<&str>,
    start: Instant,
) -> Result<(Vec<serde_json::Value>, Option<String>), AsyncRawResponse> {
    let offset = match continuation {
        Some(token) => token.parse::<usize>().map_err(|_| {
            error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Invalid continuation token",
                0.0,
                "",
                start,
            )
            .build()
        })?,
        None => 0,
    };

    let total = values.len();
    let limit = match max_item_count {
        Some(n) if n > 0 => n as usize,
        _ => total.saturating_sub(offset),
    };
    let end = offset.saturating_add(limit).min(total);
    let page = if offset >= total {
        Vec::new()
    } else {
        values[offset..end].to_vec()
    };
    let next = (end < total).then(|| end.to_string());
    Ok((page, next))
}

#[derive(Clone)]
struct DocumentFeedItem {
    body: serde_json::Value,
    cursor: DocumentFeedCursor,
    lsn: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct DocumentFeedCursor {
    epk: Epk,
    id: String,
}

#[derive(Deserialize, Serialize)]
struct DocumentFeedCursorToken {
    kind: String,
    epk: String,
    id: String,
}

const DOCUMENT_FEED_CURSOR_TOKEN_KIND: &str = "document_feed_cursor_v1";
const CHANGE_FEED_CURSOR_TOKEN_KIND: &str = "change_feed_cursor_v1";

#[derive(Clone, Debug, Deserialize, Serialize)]
struct ChangeFeedCursorToken {
    kind: String,
    lsn: u64,
    epk: String,
    id: String,
}

impl DocumentFeedCursor {
    fn to_token(&self) -> String {
        serde_json::to_string(&DocumentFeedCursorToken {
            kind: DOCUMENT_FEED_CURSOR_TOKEN_KIND.to_owned(),
            epk: self.epk.to_hex(),
            id: self.id.clone(),
        })
        .expect("document feed cursor token serialization cannot fail")
    }

    fn parse(token: &str, start: Instant) -> Result<Self, AsyncRawResponse> {
        let token: DocumentFeedCursorToken = serde_json::from_str(token)
            .map_err(|_| invalid_continuation_response("Invalid continuation token", start))?;
        if token.kind != DOCUMENT_FEED_CURSOR_TOKEN_KIND {
            return Err(invalid_continuation_response(
                "Invalid continuation token kind",
                start,
            ));
        }
        Ok(Self {
            epk: Epk::try_from(token.epk).map_err(|_| {
                invalid_continuation_response("Invalid continuation token EPK", start)
            })?,
            id: token.id,
        })
    }
}

fn invalid_continuation_response(message: &str, start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::BadRequest,
        None,
        "BadRequest",
        message,
        0.0,
        "",
        start,
    )
    .build()
}

fn paginate_document_feed_items(
    items: Vec<DocumentFeedItem>,
    max_item_count: Option<i32>,
    continuation: Option<&str>,
    start: Instant,
) -> Result<(Vec<serde_json::Value>, Option<String>), AsyncRawResponse> {
    let offset = match continuation {
        Some(token) => {
            let cursor = DocumentFeedCursor::parse(token, start)?;
            items.partition_point(|item| item.cursor <= cursor)
        }
        None => 0,
    };

    let total = items.len();
    let limit = match max_item_count {
        Some(n) if n > 0 => n as usize,
        _ => total.saturating_sub(offset),
    };
    let end = offset.saturating_add(limit).min(total);
    let page_items = if offset >= total {
        Vec::new()
    } else {
        items[offset..end].to_vec()
    };
    let next = (end < total)
        .then(|| page_items.last().map(|item| item.cursor.to_token()))
        .flatten();
    Ok((page_items.into_iter().map(|item| item.body).collect(), next))
}

/// The position of one ORDER BY row in the backend's total order:
/// ORDER BY keys, then the source document's `_rid` (in the first sort
/// column's direction), then the document cursor, then the JOIN expansion
/// index.
///
/// Unlike an offset, this position is meaningful on any subset of the rows, so
/// a parent partition's continuation stays valid on each post-split child
/// (the Cosmos contract the driver relies on when forwarding continuations).
#[derive(Clone, Debug)]
struct OrderByCursor {
    keys: Vec<Option<serde_json::Value>>,
    rid: Option<String>,
    document: DocumentFeedCursor,
    ordinal: usize,
}

struct OrderByFeedItem {
    body: serde_json::Value,
    cursor: OrderByCursor,
}

/// Serialized [`OrderByCursor`]. Each key is `[]` for `undefined` or
/// `[value]` otherwise, so `undefined` and `null` stay distinct.
#[derive(Deserialize, Serialize)]
struct OrderByCursorToken {
    kind: String,
    keys: Vec<Vec<serde_json::Value>>,
    rid: Option<String>,
    epk: String,
    id: String,
    ordinal: usize,
}

const ORDER_BY_CURSOR_TOKEN_KIND: &str = "order_by_cursor_v1";

impl OrderByCursor {
    fn to_token(&self) -> String {
        serde_json::to_string(&OrderByCursorToken {
            kind: ORDER_BY_CURSOR_TOKEN_KIND.to_owned(),
            keys: self
                .keys
                .iter()
                .map(|key| key.iter().cloned().collect())
                .collect(),
            rid: self.rid.clone(),
            epk: self.document.epk.to_hex(),
            id: self.document.id.clone(),
            ordinal: self.ordinal,
        })
        .expect("ORDER BY cursor token serialization cannot fail")
    }

    fn parse(token: &str, start: Instant) -> Result<Self, AsyncRawResponse> {
        let token: OrderByCursorToken = serde_json::from_str(token)
            .map_err(|_| invalid_continuation_response("Invalid continuation token", start))?;
        if token.kind != ORDER_BY_CURSOR_TOKEN_KIND {
            return Err(invalid_continuation_response(
                "Invalid continuation token kind",
                start,
            ));
        }
        let mut keys = Vec::with_capacity(token.keys.len());
        for key in token.keys {
            if key.len() > 1 {
                return Err(invalid_continuation_response(
                    "Invalid continuation token ORDER BY key",
                    start,
                ));
            }
            keys.push(key.into_iter().next());
        }
        Ok(Self {
            keys,
            rid: token.rid,
            document: DocumentFeedCursor {
                epk: Epk::try_from(token.epk).map_err(|_| {
                    invalid_continuation_response("Invalid continuation token EPK", start)
                })?,
                id: token.id,
            },
            ordinal: token.ordinal,
        })
    }

    fn compare(&self, other: &Self, order_by: &SqlOrderByClause) -> std::cmp::Ordering {
        crate::query::eval::compare_order_by_keys(&self.keys, &other.keys, order_by)
            .then_with(|| match (&self.rid, &other.rid) {
                (Some(a), Some(b)) => {
                    let ascending = crate::models::resource_id::compare_document_rids(a, b);
                    match order_by.items.first().map(|item| item.order) {
                        Some(SqlSortOrder::Descending) => ascending.reverse(),
                        _ => ascending,
                    }
                }
                _ => std::cmp::Ordering::Equal,
            })
            .then_with(|| self.document.cmp(&other.document))
            .then_with(|| self.ordinal.cmp(&other.ordinal))
    }
}

/// Paginates sorted ORDER BY rows by position: a continuation resumes at the
/// first row strictly after the cursor, so it skips exactly the rows already
/// returned regardless of which partition (parent or post-split child) serves
/// the resumed request.
fn paginate_order_by_items(
    items: Vec<OrderByFeedItem>,
    order_by: &SqlOrderByClause,
    max_item_count: Option<i32>,
    continuation: Option<&str>,
    start: Instant,
) -> Result<(Vec<serde_json::Value>, Option<String>), AsyncRawResponse> {
    let offset = match continuation {
        Some(token) => {
            let cursor = OrderByCursor::parse(token, start)?;
            items.partition_point(|item| {
                item.cursor.compare(&cursor, order_by) != std::cmp::Ordering::Greater
            })
        }
        None => 0,
    };

    let total = items.len();
    let limit = match max_item_count {
        Some(n) if n > 0 => n as usize,
        _ => total.saturating_sub(offset),
    };
    let end = offset.saturating_add(limit).min(total);
    let mut items = items;
    let page_items: Vec<_> = if offset >= total {
        Vec::new()
    } else {
        items.drain(offset..end).collect()
    };
    let next = (end < total)
        .then(|| page_items.last().map(|item| item.cursor.to_token()))
        .flatten();
    Ok((page_items.into_iter().map(|item| item.body).collect(), next))
}

/// Evaluates a plain ORDER BY query into position-carrying rows sorted in the
/// backend's total order. Returns `Ok(None)` for any other query shape.
fn query_order_by_feed_items(
    query: &SqlQuery,
    parameters: &[(String, serde_json::Value)],
    documents: &[DocumentFeedItem],
) -> crate::error::Result<Option<Vec<OrderByFeedItem>>> {
    let Some(order_by) = &query.order_by else {
        return Ok(None);
    };
    let bodies: Vec<&serde_json::Value> = documents.iter().map(|doc| &doc.body).collect();
    let Some(rows) =
        crate::query::eval::order_by_rows(query, parameters, &bodies).map_err(|e| {
            crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(StatusCode::BadRequest))
                .with_message(e.to_string())
                .build()
        })?
    else {
        return Ok(None);
    };
    let mut items: Vec<OrderByFeedItem> = rows
        .into_iter()
        .map(|row| {
            let document = &documents[row.source];
            OrderByFeedItem {
                body: row.value,
                cursor: OrderByCursor {
                    keys: row.keys,
                    rid: document
                        .body
                        .get("_rid")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    document: document.cursor.clone(),
                    ordinal: row.ordinal,
                },
            }
        })
        .collect();
    items.sort_by(|a, b| a.cursor.compare(&b.cursor, order_by));
    Ok(Some(items))
}

#[derive(Clone, Copy)]
struct FeedPageOptions<'a> {
    max_item_count: Option<i32>,
    continuation: Option<&'a str>,
}

impl<'a> FeedPageOptions<'a> {
    fn from_request(parsed: &'a ParsedRequest) -> Self {
        Self {
            max_item_count: parsed.max_item_count,
            continuation: parsed.continuation.as_deref(),
        }
    }
}

#[derive(Clone)]
struct FeedResponseHeaders {
    session_token: String,
    lsn: Option<u64>,
    partition_key_range_id: Option<u32>,
    internal_partition_id: Option<String>,
}

impl FeedResponseHeaders {
    fn none() -> Self {
        Self {
            session_token: String::new(),
            lsn: None,
            partition_key_range_id: None,
            internal_partition_id: None,
        }
    }
}

fn success_feed_response(
    envelope_name: &str,
    rid: impl Into<String>,
    items: Vec<serde_json::Value>,
    page_options: FeedPageOptions<'_>,
    feed_headers: FeedResponseHeaders,
    format: ResponseFormat,
    start: Instant,
) -> AsyncRawResponse {
    let (page, next) = match paginate_values(
        items,
        page_options.max_item_count,
        page_options.continuation,
        start,
    ) {
        Ok(v) => v,
        Err(response) => return response,
    };
    feed_page_response(envelope_name, rid, page, next, feed_headers, format, start)
}

fn success_document_feed_response(
    envelope_name: &str,
    rid: impl Into<String>,
    items: Vec<DocumentFeedItem>,
    page_options: FeedPageOptions<'_>,
    feed_headers: FeedResponseHeaders,
    format: ResponseFormat,
    start: Instant,
) -> AsyncRawResponse {
    let (page, next) = match paginate_document_feed_items(
        items,
        page_options.max_item_count,
        page_options.continuation,
        start,
    ) {
        Ok(v) => v,
        Err(response) => return response,
    };
    feed_page_response(envelope_name, rid, page, next, feed_headers, format, start)
}

fn feed_page_response(
    envelope_name: &str,
    rid: impl Into<String>,
    page: Vec<serde_json::Value>,
    next: Option<String>,
    feed_headers: FeedResponseHeaders,
    format: ResponseFormat,
    start: Instant,
) -> AsyncRawResponse {
    let item_count = page.len() as u32;
    let body = feed_to_json(envelope_name, page, rid);
    let mut builder = success_response_with_format(
        StatusCode::Ok,
        &body,
        format.is_binary(),
        1.0,
        &feed_headers.session_token,
        start,
    )
    .with_item_count(item_count);
    if let Some(lsn) = feed_headers.lsn {
        builder = builder.with_lsn(lsn);
    }
    if let Some(id) = feed_headers.partition_key_range_id {
        builder = builder.with_header_value(PARTITION_KEY_RANGE_ID.clone(), id);
    }
    if let Some(id) = feed_headers.internal_partition_id {
        builder = builder.with_header_value(INTERNAL_PARTITION_ID.clone(), id);
    }
    if let Some(next) = next {
        builder = builder.with_header_value(CONTINUATION.clone(), next);
    }
    builder.build()
}

fn success_change_feed_response(
    rid: impl Into<String>,
    items: Vec<DocumentFeedItem>,
    max_item_count: Option<i32>,
    continuation: Option<&str>,
    feed_headers: FeedResponseHeaders,
    start: Instant,
) -> AsyncRawResponse {
    let mut items = items;
    items.sort_by(|left, right| (left.lsn, &left.cursor).cmp(&(right.lsn, &right.cursor)));
    let offset = match continuation {
        Some("*") => items.len(),
        Some(token) => match parse_change_feed_cursor(token, start) {
            Ok(cursor) => items
                .partition_point(|item| (item.lsn, &item.cursor) <= (cursor.lsn, &cursor.cursor)),
            Err(response) => {
                return response;
            }
        },
        None => 0,
    };
    let limit = match max_item_count {
        Some(value) if value > 0 => value as usize,
        _ => items.len().saturating_sub(offset),
    };
    let end = offset.saturating_add(limit).min(items.len());
    let page = if offset >= items.len() {
        Vec::new()
    } else {
        items[offset..end].to_vec()
    };
    let checkpoint = page
        .is_empty()
        .then(|| {
            continuation
                .filter(|token| *token != "*")
                .map(str::to_owned)
        })
        .flatten()
        .or_else(|| {
            page.last()
                .or_else(|| items.get(offset.saturating_sub(1)))
                .or_else(|| items.last())
                .map(change_feed_cursor_token)
        })
        .unwrap_or_else(|| {
            change_feed_cursor_token_for(
                0,
                &(DocumentFeedCursor {
                    epk: Epk::MIN,
                    id: String::new(),
                }),
            )
        });

    if page.is_empty() {
        let mut builder = ResponseBuilder::new(StatusCode::NotModified, start)
            .with_request_charge(1.0)
            .with_session_token(&feed_headers.session_token)
            .with_etag(&checkpoint);
        if let Some(lsn) = feed_headers.lsn {
            builder = builder.with_lsn(lsn);
        }
        if let Some(id) = feed_headers.partition_key_range_id {
            builder = builder.with_header_value(PARTITION_KEY_RANGE_ID.clone(), id);
        }
        if let Some(id) = feed_headers.internal_partition_id {
            builder = builder.with_header_value(INTERNAL_PARTITION_ID.clone(), id);
        }
        return builder.build();
    }

    let item_count = page.len() as u32;
    let body = feed_to_json(
        "Documents",
        page.into_iter().map(|item| item.body).collect(),
        rid,
    );
    let mut builder = success_response_with_format(
        StatusCode::Ok,
        &body,
        false,
        1.0,
        &feed_headers.session_token,
        start,
    )
    .with_item_count(item_count)
    .with_etag(&checkpoint);
    if let Some(lsn) = feed_headers.lsn {
        builder = builder.with_lsn(lsn);
    }
    if let Some(id) = feed_headers.partition_key_range_id {
        builder = builder.with_header_value(PARTITION_KEY_RANGE_ID.clone(), id);
    }
    if let Some(id) = feed_headers.internal_partition_id {
        builder = builder.with_header_value(INTERNAL_PARTITION_ID.clone(), id);
    }
    builder.build()
}

struct ChangeFeedCursor {
    lsn: u64,
    cursor: DocumentFeedCursor,
}

fn change_feed_cursor_token(item: &DocumentFeedItem) -> String {
    change_feed_cursor_token_for(item.lsn, &item.cursor)
}

fn change_feed_cursor_token_for(lsn: u64, cursor: &DocumentFeedCursor) -> String {
    serde_json::to_string(
        &(ChangeFeedCursorToken {
            kind: CHANGE_FEED_CURSOR_TOKEN_KIND.to_owned(),
            lsn,
            epk: cursor.epk.to_hex(),
            id: cursor.id.clone(),
        }),
    )
    .expect("change feed cursor token serialization cannot fail")
}

fn parse_change_feed_cursor(
    token: &str,
    start: Instant,
) -> Result<ChangeFeedCursor, AsyncRawResponse> {
    let token: ChangeFeedCursorToken = serde_json::from_str(token)
        .map_err(|_| invalid_continuation_response("Invalid change feed continuation", start))?;
    if token.kind != CHANGE_FEED_CURSOR_TOKEN_KIND {
        return Err(invalid_continuation_response(
            "Invalid change feed continuation",
            start,
        ));
    }
    Ok(ChangeFeedCursor {
        lsn: token.lsn,
        cursor: DocumentFeedCursor {
            epk: Epk::try_from(token.epk).map_err(|_| {
                invalid_continuation_response("Invalid change feed continuation", start)
            })?,
            id: token.id,
        },
    })
}

#[derive(Deserialize)]
struct QuerySpec {
    query: String,
    #[serde(default)]
    parameters: Vec<QueryParameter>,
}

#[derive(Deserialize)]
struct QueryParameter {
    name: String,
    value: serde_json::Value,
}

fn parse_query_spec(
    request_body: &[u8],
    start: Instant,
) -> Result<(String, Vec<(String, serde_json::Value)>), AsyncRawResponse> {
    let spec: QuerySpec = serde_json::from_slice(request_body).map_err(|e| {
        error_response(
            StatusCode::BadRequest,
            None,
            "BadRequest",
            &format!("Invalid query JSON body: {e}"),
            0.0,
            "",
            start,
        )
        .build()
    })?;
    if spec.query.trim().is_empty() {
        return Err(error_response(
            StatusCode::BadRequest,
            None,
            "BadRequest",
            "Query text must not be empty",
            0.0,
            "",
            start,
        )
        .build());
    }
    let parameters = spec
        .parameters
        .into_iter()
        .map(|p| (p.name, p.value))
        .collect();
    Ok((spec.query, parameters))
}

fn execute_query_feed(
    envelope_name: &str,
    rid: impl Into<String>,
    values: Vec<serde_json::Value>,
    parsed: &ParsedRequest,
    request_body: &[u8],
    feed_headers: FeedResponseHeaders,
    start: Instant,
) -> AsyncRawResponse {
    let (query, parameters) = match parse_query_spec(request_body, start) {
        Ok(v) => v,
        Err(response) => return response,
    };
    let results = match crate::query::eval::query_documents(&query, &parameters, &values) {
        Ok(results) => results,
        Err(e) => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                &e.to_string(),
                0.0,
                "",
                start,
            )
            .build();
        }
    };
    success_feed_response(
        envelope_name,
        rid,
        results,
        FeedPageOptions::from_request(parsed),
        feed_headers,
        ResponseFormat::from(parsed.binary_response),
        start,
    )
}

fn execute_document_query_feed(
    envelope_name: &str,
    rid: impl Into<String>,
    documents: Vec<DocumentFeedItem>,
    parsed: &ParsedRequest,
    request_body: &[u8],
    feed_headers: FeedResponseHeaders,
    start: Instant,
) -> AsyncRawResponse {
    let (query, parameters) = match parse_query_spec(request_body, start) {
        Ok(v) => v,
        Err(response) => return response,
    };
    match query_document_feed_items(&query, &parameters, &documents) {
        Ok(Some(results)) => success_document_feed_response(
            envelope_name,
            rid,
            results,
            FeedPageOptions::from_request(parsed),
            feed_headers,
            ResponseFormat::from(parsed.binary_response),
            start,
        ),
        Ok(None) => {
            let program = match crate::query::parse(&query) {
                Ok(program) => program,
                Err(e) => {
                    return error_response(
                        StatusCode::BadRequest,
                        None,
                        "BadRequest",
                        &e.to_string(),
                        0.0,
                        "",
                        start,
                    )
                    .build();
                }
            };
            match query_order_by_feed_items(&program.query, &parameters, &documents) {
                Ok(Some(items)) => {
                    let order_by = program
                        .query
                        .order_by
                        .as_ref()
                        .expect("ORDER BY feed items imply an ORDER BY clause");
                    let page_options = FeedPageOptions::from_request(parsed);
                    return match paginate_order_by_items(
                        items,
                        order_by,
                        page_options.max_item_count,
                        page_options.continuation,
                        start,
                    ) {
                        Ok((page, next)) => feed_page_response(
                            envelope_name,
                            rid,
                            page,
                            next,
                            feed_headers,
                            ResponseFormat::from(parsed.binary_response),
                            start,
                        ),
                        Err(response) => response,
                    };
                }
                Ok(None) => {}
                Err(e) => {
                    return error_response(
                        StatusCode::BadRequest,
                        None,
                        "BadRequest",
                        &e.to_string(),
                        0.0,
                        "",
                        start,
                    )
                    .build();
                }
            }
            let values: Vec<_> = documents.into_iter().map(|doc| doc.body).collect();
            let results = match crate::query::eval::query_documents(&query, &parameters, &values) {
                Ok(results) => results,
                Err(e) => {
                    return error_response(
                        StatusCode::BadRequest,
                        None,
                        "BadRequest",
                        &e.to_string(),
                        0.0,
                        "",
                        start,
                    )
                    .build();
                }
            };
            success_feed_response(
                envelope_name,
                rid,
                results,
                FeedPageOptions::from_request(parsed),
                feed_headers,
                ResponseFormat::from(parsed.binary_response),
                start,
            )
        }
        Err(e) => error_response(
            StatusCode::BadRequest,
            None,
            "BadRequest",
            &e.to_string(),
            0.0,
            "",
            start,
        )
        .build(),
    }
}

fn query_document_feed_items(
    sql: &str,
    parameters: &[(String, serde_json::Value)],
    documents: &[DocumentFeedItem],
) -> crate::error::Result<Option<Vec<DocumentFeedItem>>> {
    let program = crate::query::parse(sql).map_err(|e| {
        crate::error::CosmosError::builder()
            .with_status(crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
            .with_message(format!("failed to parse query: {e}"))
            .with_source(e)
            .build()
    })?;
    let query = &program.query;
    if !supports_document_cursor_continuation(query) {
        return Ok(None);
    }

    let mut results = Vec::new();
    for document in documents {
        if crate::query::eval::matches_query(&document.body, query, parameters).map_err(|e| {
            crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(StatusCode::BadRequest))
                .with_message(e.to_string())
                .build()
        })? {
            let body = crate::query::eval::project_defined(&document.body, query, parameters)
                .map_err(|e| {
                    crate::error::CosmosError::builder()
                        .with_status(crate::error::CosmosStatus::new(StatusCode::BadRequest))
                        .with_message(e.to_string())
                        .build()
                })?;
            let Some(body) = body else { continue };
            results.push(DocumentFeedItem {
                body,
                cursor: document.cursor.clone(),
                lsn: document.lsn,
            });
        }
    }
    Ok(Some(results))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PartialQueryCursor {
    kind: String,
    rid: String,
    query_hash: crate::driver::dataflow::distinct_hash::Hash128,
    epk: String,
    id: String,
}

const PARTIAL_QUERY_CURSOR_KIND: &str = "partial_query_cursor_v1";

fn supports_partial_cursor(
    query: &SqlQuery,
    parsed: &ParsedRequest,
    logical_partition: bool,
) -> bool {
    let range_scoped = parsed.partition_key_range_id.is_some()
        || parsed.start_epk.is_some()
        || parsed.routing_start_epk.is_some();
    let partial_projection = match &query.select.spec {
        SqlSelectSpec::Value(value) => {
            matches!(value.as_ref(), SqlScalarExpression::ArrayCreate(_))
                && contains_aggregate_expression(value)
        }
        SqlSelectSpec::List(items) => items.iter().any(|item| {
            item.alias.as_deref() == Some("payload")
                && (query.group_by.is_some() || contains_aggregate_expression(&item.expression))
        }),
        SqlSelectSpec::Star => false,
    };
    !logical_partition
        && range_scoped
        && is_plain_root_from(query)
        && query.order_by.is_none()
        && query.select.top.is_none()
        && query.offset_limit.is_none()
        && (partial_projection || (query.select.distinct && query.group_by.is_none()))
}

fn query_partial_page(
    query: &str,
    parameters: &[(String, serde_json::Value)],
    documents: &[DocumentFeedItem],
    rid: &str,
    parsed: &ParsedRequest,
    start: Instant,
) -> Result<(Vec<serde_json::Value>, Option<String>), AsyncRawResponse> {
    let query_hash = crate::driver::dataflow::distinct_hash::hash_value(
        &serde_json::json!({"query": query, "parameters": parameters}),
    )
    .map_err(|error| invalid_continuation_response(&error.to_string(), start))?;
    let offset = match &parsed.continuation {
        Some(token) => {
            let cursor: PartialQueryCursor = serde_json::from_str(token).map_err(|_| {
                invalid_continuation_response("Invalid partial-query continuation", start)
            })?;
            if cursor.kind != PARTIAL_QUERY_CURSOR_KIND
                || cursor.rid != rid
                || cursor.query_hash != query_hash
            {
                return Err(invalid_continuation_response(
                    "Partial-query continuation does not match this query or container",
                    start,
                ));
            }
            let cursor = DocumentFeedCursor {
                epk: Epk::try_from(cursor.epk).map_err(|_| {
                    invalid_continuation_response("Invalid partial-query continuation EPK", start)
                })?,
                id: cursor.id,
            };
            documents.partition_point(|document| document.cursor <= cursor)
        }
        None => 0,
    };
    // A source slice is completely consumed before advancing its cursor.
    // Grouped/root DISTINCT rows cannot outnumber the documents in the slice.
    let limit = parsed
        .max_item_count
        .filter(|limit| *limit > 0)
        .map_or(100, |limit| limit as usize);
    let end = offset.saturating_add(limit).min(documents.len());
    let values: Vec<_> = documents[offset..end]
        .iter()
        .map(|document| document.body.clone())
        .collect();
    let page = crate::query::eval::query_documents(query, parameters, &values)
        .map_err(|error| invalid_continuation_response(&error.to_string(), start))?;
    let next = if end < documents.len() {
        let cursor = &documents[end - 1].cursor;
        Some(
            serde_json::to_string(&PartialQueryCursor {
                kind: PARTIAL_QUERY_CURSOR_KIND.into(),
                rid: rid.into(),
                query_hash,
                epk: cursor.epk.to_hex(),
                id: cursor.id.clone(),
            })
            .map_err(|error| {
                error_response(
                    StatusCode::InternalServerError,
                    None,
                    "InternalError",
                    &format!("failed to serialize partial-query cursor: {error}"),
                    0.0,
                    "",
                    start,
                )
                .build()
            })?,
        )
    } else {
        None
    };
    Ok((page, next))
}

fn supports_document_cursor_continuation(query: &SqlQuery) -> bool {
    if query.select.distinct
        || query.select.top.is_some()
        || query.group_by.is_some()
        || query.order_by.is_some()
        || query.offset_limit.is_some()
        || !is_plain_root_from(query)
    {
        return false;
    }
    match &query.select.spec {
        SqlSelectSpec::Star => true,
        SqlSelectSpec::List(items) => !items
            .iter()
            .any(|item| contains_aggregate_expression(&item.expression)),
        SqlSelectSpec::Value(expr) => !contains_aggregate_expression(expr),
    }
}

fn is_plain_root_from(query: &SqlQuery) -> bool {
    match &query.from {
        None => true,
        Some(from) => matches!(
            &from.collection,
            SqlCollectionExpression::Aliased {
                collection: SqlCollection::Path { path, .. },
                ..
            } if path.is_empty()
        ),
    }
}

fn contains_aggregate_expression(expr: &SqlScalarExpression) -> bool {
    match expr {
        SqlScalarExpression::FunctionCall {
            name, is_udf, args, ..
        } => {
            (!is_udf
                && matches!(
                    name.to_ascii_uppercase().as_str(),
                    "COUNT" | "SUM" | "AVG" | "MIN" | "MAX"
                ))
                || args.iter().any(contains_aggregate_expression)
        }
        SqlScalarExpression::Binary { left, right, .. }
        | SqlScalarExpression::Coalesce { left, right } => {
            contains_aggregate_expression(left) || contains_aggregate_expression(right)
        }
        SqlScalarExpression::Unary { operand, .. }
        | SqlScalarExpression::IsNull {
            expression: operand,
            ..
        } => contains_aggregate_expression(operand),
        SqlScalarExpression::Conditional {
            condition,
            if_true,
            if_false,
        } => {
            contains_aggregate_expression(condition)
                || contains_aggregate_expression(if_true)
                || contains_aggregate_expression(if_false)
        }
        SqlScalarExpression::Between {
            expression,
            low,
            high,
            ..
        } => {
            contains_aggregate_expression(expression)
                || contains_aggregate_expression(low)
                || contains_aggregate_expression(high)
        }
        SqlScalarExpression::In {
            expression, items, ..
        } => {
            contains_aggregate_expression(expression)
                || items.iter().any(contains_aggregate_expression)
        }
        SqlScalarExpression::Like {
            expression,
            pattern,
            ..
        } => contains_aggregate_expression(expression) || contains_aggregate_expression(pattern),
        SqlScalarExpression::MemberRef { source, .. } => contains_aggregate_expression(source),
        SqlScalarExpression::MemberIndexer { source, index } => {
            contains_aggregate_expression(source) || contains_aggregate_expression(index)
        }
        SqlScalarExpression::ArrayCreate(items) => items.iter().any(contains_aggregate_expression),
        SqlScalarExpression::ObjectCreate(props) => props
            .iter()
            .any(|prop| contains_aggregate_expression(&prop.expression)),
        SqlScalarExpression::Exists(_)
        | SqlScalarExpression::Subquery(_)
        | SqlScalarExpression::Array(_) => true,
        SqlScalarExpression::Literal(_)
        | SqlScalarExpression::PropertyRef(_)
        | SqlScalarExpression::ParameterRef(_) => false,
    }
}

fn handle_read_feed_databases(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    start: Instant,
) -> AsyncRawResponse {
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };
    let databases: Vec<_> = region_ref
        .list_databases()
        .iter()
        .map(database_to_json)
        .collect();
    success_feed_response(
        "Databases",
        "",
        databases,
        FeedPageOptions::from_request(parsed),
        FeedResponseHeaders::none(),
        ResponseFormat::Text,
        start,
    )
}

fn handle_query_databases(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };
    let databases: Vec<_> = region_ref
        .list_databases()
        .iter()
        .map(database_to_json)
        .collect();
    execute_query_feed(
        "Databases",
        "",
        databases,
        parsed,
        request_body,
        FeedResponseHeaders::none(),
        start,
    )
}

fn handle_read_feed_containers(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    start: Instant,
) -> AsyncRawResponse {
    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };
    let Some(db) = region_ref.get_database(db_id) else {
        return error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Database '{}' does not exist", db_id),
            0.0,
            "",
            start,
        )
        .build();
    };
    let containers: Vec<_> = region_ref
        .list_containers(db_id)
        .iter()
        .map(|meta| container_to_json(meta, store.config()))
        .collect();
    success_feed_response(
        "DocumentCollections",
        db.rid,
        containers,
        FeedPageOptions::from_request(parsed),
        FeedResponseHeaders::none(),
        ResponseFormat::Text,
        start,
    )
}

fn handle_query_containers(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };
    let Some(db) = region_ref.get_database(db_id) else {
        return error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Database '{}' does not exist", db_id),
            0.0,
            "",
            start,
        )
        .build();
    };
    let containers: Vec<_> = region_ref
        .list_containers(db_id)
        .iter()
        .map(|meta| container_to_json(meta, store.config()))
        .collect();
    execute_query_feed(
        "DocumentCollections",
        db.rid,
        containers,
        parsed,
        request_body,
        FeedResponseHeaders::none(),
        start,
    )
}

fn handle_read_feed_offers(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    start: Instant,
) -> AsyncRawResponse {
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };
    let offers: Vec<_> = region_ref.list_offers().iter().map(offer_to_json).collect();
    success_feed_response(
        "Offers",
        "",
        offers,
        FeedPageOptions::from_request(parsed),
        FeedResponseHeaders::none(),
        ResponseFormat::Text,
        start,
    )
}

fn handle_query_offers(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };
    let offers: Vec<_> = region_ref.list_offers().iter().map(offer_to_json).collect();
    execute_query_feed(
        "Offers",
        "",
        offers,
        parsed,
        request_body,
        FeedResponseHeaders::none(),
        start,
    )
}

fn handle_read_offer(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    start: Instant,
) -> AsyncRawResponse {
    let offer_id = parsed.offer_id.as_deref().unwrap_or("");
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };
    match region_ref.get_offer(offer_id) {
        Some(offer) => {
            let body = offer_to_json(&offer);
            success_response(StatusCode::Ok, &body, 1.0, "", start)
                .with_etag(&offer.etag)
                .build()
        }
        None => error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Offer '{}' does not exist", offer_id),
            0.0,
            "",
            start,
        )
        .build(),
    }
}

fn parse_offer_throughput(request_body: &[u8], start: Instant) -> Result<u64, AsyncRawResponse> {
    let body: serde_json::Value = serde_json::from_slice(request_body).map_err(|_| {
        error_response(
            StatusCode::BadRequest,
            None,
            "BadRequest",
            "Invalid JSON body",
            0.0,
            "",
            start,
        )
        .build()
    })?;
    let throughput = body
        .pointer("/content/offerThroughput")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| {
            error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Missing or invalid content.offerThroughput",
                0.0,
                "",
                start,
            )
            .build()
        })?;
    let config = ContainerConfig::default().with_throughput(throughput);
    if let Err(e) = config.build() {
        return Err(error_response(
            StatusCode::BadRequest,
            None,
            "BadRequest",
            &e.to_string(),
            0.0,
            "",
            start,
        )
        .build());
    }
    Ok(throughput)
}

fn handle_replace_offer(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let offer_id = parsed.offer_id.as_deref().unwrap_or("");
    let throughput = match parse_offer_throughput(request_body, start) {
        Ok(v) => v,
        Err(response) => return response,
    };
    let Some(offer) = store.replace_offer_internal(offer_id, throughput) else {
        return error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Offer '{}' does not exist", offer_id),
            0.0,
            "",
            start,
        )
        .build();
    };
    let token = store.advance_master_partition_lsn(region_name);
    let body = offer_to_json(&offer);
    success_response(StatusCode::Ok, &body, 1.0, &token, start)
        .with_etag(&offer.etag)
        .with_header_value(OFFER_REPLACE_PENDING.clone(), "false")
        .build()
}

fn collect_item_documents(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    start: Instant,
) -> Result<
    (
        String,
        Vec<DocumentFeedItem>,
        String,
        FeedResponseHeaders,
        bool,
    ),
    AsyncRawResponse,
> {
    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let coll_id = parsed.coll_id.as_deref().unwrap_or("");
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return Err(not_found_region(start)),
    };
    if !region_ref.database_exists(db_id) {
        return Err(error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Database '{}' does not exist", db_id),
            0.0,
            "",
            start,
        )
        .build());
    }

    let session_consistency_active = session_consistency_active(
        parsed.read_consistency_strategy,
        store.config().consistency().is_session(),
    );
    // Parse valid tokens for response-token preservation on every consistency;
    // only malformed-token rejection and progress enforcement are Session-gated.
    let incoming_sessions = match parsed.session_token.as_deref() {
        Some(raw) => match super::session::parse_composite_session_token(raw) {
            Ok(tokens) => tokens,
            Err(parse_err) => {
                if session_consistency_active {
                    return Err(error_response(
                        StatusCode::BadRequest,
                        None,
                        "BadRequest",
                        &format!("Invalid session token: {}", parse_err),
                        0.0,
                        "",
                        start,
                    )
                    .build());
                }
                Vec::new()
            }
        },
        None => Vec::new(),
    };

    let result = region_ref.with_container(db_id, coll_id, |state| {
        let requested_epk = match parsed.partition_key_header.as_deref() {
            Some(header) => match parse_partition_key_header(header) {
                Ok(components) if components.is_empty() => None,
                // A partial hierarchical partition key (fewer components than the
                // container's PK paths) targets a *prefix* of logical partitions.
                // Real Cosmos scopes such reads via the `x-ms-start-epk`/
                // `x-ms-end-epk` range (below) rather than an exact point EPK, so
                // don't compute a point to exact-match here — that would compare a
                // 2-component prefix EPK against 3-component item EPKs and drop
                // every row.
                Ok(components) if components.len() < state.metadata.partition_key.paths().len() => {
                    None
                }
                Ok(components) => Some(compute_epk(
                    &components,
                    state.metadata.partition_key.kind(),
                    state.metadata.partition_key.version(),
                )),
                Err(e) => return Err(bad_partition_key_response(e, start)),
            },
            None => None,
        };
        let start_epk = parsed.start_epk.as_deref().map(Epk::try_from).transpose()
            .map_err(|error| bad_partition_key_response(error, start))?;
        let end_epk = parsed.end_epk.as_deref().map(Epk::try_from).transpose()
            .map_err(|error| bad_partition_key_response(error, start))?;
        let routing_start_epk = parsed.routing_start_epk.as_deref().map(Epk::try_from).transpose()
            .map_err(|error| bad_partition_key_response(error, start))?;
        let routing_end_epk = parsed.routing_end_epk.as_deref().map(Epk::try_from).transpose()
            .map_err(|error| bad_partition_key_response(error, start))?;
        let effective_scope = parsed.effective_partition_key.as_deref().map(Epk::try_from).transpose()
            .map_err(|error| bad_partition_key_response(error, start))?
            .map(|min| {
                let max = Epk::from_bytes(prefix_range_end_bytes(min.as_bytes()));
                min..max
            });
        // A query that pins an explicit physical partition key range id must fail
        // with 410/1002 (PartitionKeyRangeGone) when that range no longer exists
        // (e.g. it was split away). Real Cosmos surfaces PartitionKeyRangeGone here
        // so the client refreshes its pkrange cache and re-resolves to the child
        // ranges; returning an empty 200 instead would silently drop the remaining
        // results of a continuation issued before the split.
        if let Some(requested_id) = parsed.partition_key_range_id.as_deref() {
            let exists = state
                .physical_partitions
                .iter()
                .any(|partition| partition.id.to_string() == requested_id);
            if !exists {
                return Err(error_response(
                    StatusCode::Gone,
                    Some(1002),
                    "Gone",
                    "The partition key range specified by the request is no longer present (split/merge).",
                    0.0,
                    "",
                    start,
                )
                .build());
            }
        }
        let mut docs = Vec::new();
        let mut token_parts = Vec::new();
        let mut max_lsn = 0_u64;
        let mut selected_partition: Option<(u32, String)> = None;
        let mut multiple_partitions = false;
        for partition in &state.physical_partitions {
            if effective_scope.as_ref().is_some_and(|scope|
                partition.epk_max <= scope.start || partition.epk_min >= scope.end
            ) {
                continue;
            }
            if routing_start_epk.as_ref().is_some_and(|min| partition.epk_max <= *min)
                || routing_end_epk.as_ref().is_some_and(|max| partition.epk_min >= *max)
            {
                continue;
            }
            if parsed
                .partition_key_range_id
                .as_deref()
                .is_some_and(|id| id != partition.id.to_string())
            {
                continue;
            }
            let overlaps_scope = if let Some(requested_epk) = requested_epk.as_ref() {
                partition.contains_epk(requested_epk)
            } else {
                start_epk
                    .as_ref()
                    .is_none_or(|min| partition.epk_max > *min)
                    && end_epk.as_ref().is_none_or(|max| partition.epk_min < *max)
            };
            if !overlaps_scope {
                continue;
            }
            if let Some(response) = check_partition_lock(partition, start) {
                return Err(response);
            }
            match &selected_partition {
                None => selected_partition = Some((partition.id, partition.rid.clone())),
                Some((id, _)) if *id == partition.id => {}
                Some(_) => multiple_partitions = true,
            }
            max_lsn = max_lsn.max(partition.current_lsn());
            let region_id = store.config().region_id_for(region_name);
            let incoming_session = incoming_sessions
                .iter()
                .find(|token| token.pkrange_id == partition.id)
                .cloned();
            if session_consistency_active {
                if let Some(incoming) = incoming_session.as_ref() {
                    if incoming.version > partition.current_version()
                        || (incoming.version == partition.current_version()
                            && incoming.global_lsn > partition.current_lsn())
                    {
                        let requested = SessionToken::format_v2(
                            partition.id,
                            incoming.version,
                            incoming.global_lsn,
                            super::session::RegionId(region_id),
                            super::session::LocalLsn(incoming.global_lsn),
                            &incoming.region_progress,
                        );
                        return Err(error_response(
                            StatusCode::NotFound,
                            Some(1002),
                            "ReadSessionNotAvailable",
                            "The read session is not available for the input session token.",
                            0.0,
                            &requested,
                            start,
                        )
                        .build());
                    }
                }
            }
            token_parts.push(session_token_for(
                partition,
                region_id,
                incoming_session.as_ref(),
            ));
            let stored = partition.documents.read().unwrap();
            for (epk, logical) in stored.iter() {
                if effective_scope.as_ref().is_some_and(|scope| !scope.contains(epk)) {
                    continue;
                }
                if requested_epk
                    .as_ref()
                    .is_some_and(|requested| requested != epk)
                {
                    continue;
                }
                if start_epk.as_ref().is_some_and(|min| epk < min) {
                    continue;
                }
                if end_epk.as_ref().is_some_and(|max| epk >= max) {
                    continue;
                }
                docs.extend(logical.iter().map(|(id, doc)| DocumentFeedItem {
                    body: doc.body.clone(),
                    cursor: DocumentFeedCursor {
                        epk: epk.clone(),
                        id: id.clone(),
                    },
                    lsn: doc.lsn,
                }));
            }
        }
        docs.sort_by(|left, right| left.cursor.cmp(&right.cursor));
        let (partition_key_range_id, internal_partition_id) = if multiple_partitions {
            (None, None)
        } else {
            match selected_partition {
                Some((id, internal_id)) => (Some(id), Some(internal_id)),
                None => (None, None),
            }
        };
        Ok((
            state.metadata.rid.clone(),
            docs,
            token_parts.join(","),
            FeedResponseHeaders {
                session_token: String::new(),
                lsn: Some(max_lsn),
                partition_key_range_id,
                internal_partition_id,
            },
            requested_epk.is_some(),
        ))
    });

    match result {
        Some(Ok(v)) => Ok(v),
        Some(Err(response)) => Err(response),
        None => Err(container_not_found(db_id, coll_id, start)),
    }
}

fn handle_read_feed_items(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    start: Instant,
) -> AsyncRawResponse {
    // The service only supports the AllVersionsAndDeletes (full-fidelity) change
    // feed starting from `Now` or resuming from a continuation. A `Beginning`
    // start (no `If-None-Match`) or a `PointInTime` start (`If-Modified-Since`)
    // is rejected with 400. The SDK relies on the service to gate these, so
    // mirror that here.
    if is_full_fidelity_feed(parsed.a_im.as_deref()) {
        if let Some(response) = reject_unsupported_full_fidelity_start(parsed, start) {
            return response;
        }
    }
    match collect_item_documents(store, region_name, parsed, start) {
        Ok((rid, docs, token, mut headers, _)) => {
            // Both public change-feed modes deserialize `ChangeFeedItem<T>`
            // envelopes. The in-memory store currently retains only the latest
            // document state, so it synthesizes one minimal `create` envelope
            // per current document. This exercises LatestVersion pagination and
            // continuation end-to-end while full version/delete history remains
            // an explicit emulator limitation. Plain read-feed requests omit
            // `A-IM` and continue to return flat documents.
            let full_fidelity = is_full_fidelity_feed(parsed.a_im.as_deref());
            let structured_change_feed =
                full_fidelity || parsed.change_feed_wire_format_version.is_some();
            let docs = if parsed.a_im.is_some() && structured_change_feed {
                docs.into_iter()
                    .map(|doc| change_feed_envelope(doc, full_fidelity))
                    .collect()
            } else {
                docs
            };
            headers.session_token = token;
            if parsed.a_im.is_some() {
                success_change_feed_response(
                    rid,
                    docs,
                    parsed.max_item_count,
                    parsed
                        .if_none_match
                        .as_deref()
                        .or(parsed.continuation.as_deref()),
                    headers,
                    start,
                )
            } else {
                success_document_feed_response(
                    "Documents",
                    rid,
                    docs,
                    FeedPageOptions::from_request(parsed),
                    headers,
                    ResponseFormat::Text,
                    start,
                )
            }
        }
        Err(response) => response,
    }
}

/// Returns `true` when the `A-IM` header selects the full-fidelity
/// (AllVersionsAndDeletes) change feed.
fn is_full_fidelity_feed(a_im: Option<&str>) -> bool {
    a_im.is_some_and(|value| value.eq_ignore_ascii_case("Full-Fidelity Feed"))
}

/// Rejects AllVersionsAndDeletes change-feed reads that start from an
/// unsupported position.
///
/// Returns `Some(400)` for a `Beginning` start (no `If-None-Match`) or a
/// `PointInTime` start (`If-Modified-Since` present), and `None` for `Now`
/// (`If-None-Match: *`) or a resume (`If-None-Match: <etag>`).
fn reject_unsupported_full_fidelity_start(
    parsed: &ParsedRequest,
    start: Instant,
) -> Option<AsyncRawResponse> {
    let reason = if parsed.if_modified_since.is_some() {
        "a point-in-time start"
    } else if parsed.if_none_match.is_none() {
        "a start from the beginning"
    } else {
        return None;
    };

    Some(
        error_response(
            StatusCode::BadRequest,
            None,
            "BadRequest",
            &format!(
                "The AllVersionsAndDeletes change feed mode does not support {reason}; \
                 start from Now or resume from a continuation token."
            ),
            0.0,
            "",
            start,
        )
        .build(),
    )
}

/// Wraps a current document body in the public change-feed envelope.
///
/// `crts` is taken from the document's `_ts` when available; `lsn` and
/// `previous` are omitted because the store does not track them. LatestVersion
/// metadata omits `operationType`, matching the service contract. The limited
/// full-fidelity simulation labels each retained document as a creation because
/// the emulator does not retain historical operations.
fn change_feed_envelope(doc: DocumentFeedItem, full_fidelity: bool) -> DocumentFeedItem {
    let crts = doc
        .body
        .get("_ts")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let metadata = if full_fidelity {
        serde_json::json!({
            "operationType": "create",
            "lsn": doc.lsn,
            "crts": crts,
        })
    } else {
        serde_json::json!({
            "lsn": doc.lsn,
            "crts": crts,
        })
    };
    DocumentFeedItem {
        body: serde_json::json!({
            "current": doc.body,
            "metadata": metadata,
        }),
        cursor: doc.cursor,
        lsn: doc.lsn,
    }
}

fn handle_query_items(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    match collect_item_documents(store, region_name, parsed, start) {
        Ok((rid, docs, token, mut headers, logical_partition)) => {
            headers.session_token = token;
            let (query, parameters) = match parse_query_spec(request_body, start) {
                Ok(query) => query,
                Err(response) => return response,
            };
            let program = match crate::query::parse(&query) {
                Ok(program) => program,
                Err(error) => {
                    return invalid_continuation_response(
                        &format!("failed to parse query: {error}"),
                        start,
                    )
                }
            };
            // Logical-partition queries bypass client reduction. Only scoped
            // backend projections may be divided into mergeable source slices.
            if supports_partial_cursor(&program.query, parsed, logical_partition) {
                return match query_partial_page(&query, &parameters, &docs, &rid, parsed, start) {
                    Ok((page, next)) => feed_page_response(
                        "Documents",
                        rid,
                        page,
                        next,
                        headers,
                        ResponseFormat::from(parsed.binary_response),
                        start,
                    ),
                    Err(response) => response,
                };
            }
            execute_document_query_feed(
                "Documents",
                rid,
                docs,
                parsed,
                request_body,
                headers,
                start,
            )
        }
        Err(response) => response,
    }
}

#[cfg(test)]
fn synthesize_offset_limit_rewritten_query(
    original_query: &str,
    offset: u64,
    limit: u64,
) -> Option<String> {
    crate::query::local_plan_adapter::synthesize_offset_limit_rewritten_query(
        original_query,
        offset,
        limit,
    )
}

#[cfg(test)]
fn synthesize_order_by_rewritten_query(
    original_query: &str,
    order_by_expressions: &[String],
) -> Option<String> {
    crate::query::local_plan_adapter::synthesize_order_by_rewritten_query(
        original_query,
        order_by_expressions,
    )
}

fn handle_query_plan(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let coll_id = parsed.coll_id.as_deref().unwrap_or("");
    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };
    if !region_ref.database_exists(db_id) {
        return error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Database '{}' does not exist", db_id),
            0.0,
            "",
            start,
        )
        .build();
    }
    let Some(container) = region_ref.get_container(db_id, coll_id) else {
        return container_not_found(db_id, coll_id, start);
    };
    let (query, parameters) = match parse_query_spec(request_body, start) {
        Ok(v) => v,
        Err(response) => return response,
    };
    let program = match crate::query::parse(&query) {
        Ok(program) => program,
        Err(e) => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                &format!("failed to parse query: {e}"),
                0.0,
                "",
                start,
            )
            .build();
        }
    };
    let plan = match crate::query::emulator_plan::generate(
        &program.query,
        &query,
        &parameters,
        &container.metadata.partition_key,
    ) {
        Ok(plan) => plan,
        Err(e) => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                &e.to_string(),
                0.0,
                "",
                start,
            )
            .build();
        }
    };

    let body = match serde_json::to_value(plan) {
        Ok(body) => body,
        Err(e) => {
            return error_response(
                StatusCode::InternalServerError,
                None,
                "InternalError",
                &format!("failed to serialize query plan: {e}"),
                0.0,
                "",
                start,
            )
            .build();
        }
    };
    success_response(StatusCode::Ok, &body, 1.0, "", start)
        .with_item_count(1)
        .build()
}

#[derive(Clone, Deserialize)]
#[serde(tag = "operationType", rename_all_fields = "camelCase")]
enum BatchOperation {
    Create {
        id: Option<String>,
        resource_body: serde_json::Value,
    },
    Upsert {
        id: Option<String>,
        resource_body: serde_json::Value,
        #[serde(default)]
        if_match: Option<String>,
        #[serde(default)]
        if_none_match: Option<String>,
    },
    Replace {
        id: String,
        resource_body: serde_json::Value,
        #[serde(default)]
        if_match: Option<String>,
    },
    Read {
        id: String,
        #[serde(default)]
        if_match: Option<String>,
        #[serde(default)]
        if_none_match: Option<String>,
    },
    Delete {
        id: String,
        #[serde(default)]
        if_match: Option<String>,
    },
}

/// Per-operation RU charge the emulator reports for a batch operation.
///
/// A stand-in: the emulator does not model RU accounting. The value is
/// deliberately **fractional**, because a real account's charges are — a live
/// two-item batch billed `6.2857142857142856` RU per operation. An integral
/// stub would be the one input that makes text normalization rewrite an
/// emulator-authored number (`1.0` into `1`), a difference the service can
/// never produce and so not one worth reproducing.
const BATCH_OPERATION_CHARGE: f64 = 1.24;

fn batch_result(
    status_code: u16,
    resource_body: Option<serde_json::Value>,
    etag: Option<&str>,
) -> serde_json::Value {
    let mut result = serde_json::Map::new();
    result.insert("statusCode".to_string(), serde_json::json!(status_code));
    if let Some(body) = resource_body {
        result.insert("resourceBody".to_string(), body);
    }
    if let Some(etag) = etag {
        result.insert("eTag".to_string(), serde_json::json!(etag));
    }
    result.insert(
        "requestCharge".to_string(),
        serde_json::json!(BATCH_OPERATION_CHARGE),
    );
    serde_json::Value::Object(result)
}

fn failed_batch_results(
    len: usize,
    failure_index: usize,
    failure_status: u16,
    failure_body: Option<serde_json::Value>,
) -> Vec<serde_json::Value> {
    (0..len)
        .map(|i| {
            if i == failure_index {
                batch_result(failure_status, failure_body.clone(), None)
            } else {
                batch_result(424, None, None)
            }
        })
        .collect()
}

fn batch_bad_request(message: impl AsRef<str>, start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::BadRequest,
        None,
        "BadRequest",
        message.as_ref(),
        0.0,
        "",
        start,
    )
    .build()
}

fn batch_doc_id(
    explicit_id: Option<&str>,
    body: &serde_json::Value,
    start: Instant,
) -> Result<String, AsyncRawResponse> {
    let body_id = body.get("id").and_then(|v| v.as_str());
    match (explicit_id, body_id) {
        (Some(id), Some(body_id)) if id != body_id => Err(batch_bad_request(
            "Document id in request body must match the batch operation id",
            start,
        )),
        (Some(id), _) => Ok(id.to_string()),
        (None, Some(body_id)) => Ok(body_id.to_string()),
        (None, None) => Err(batch_bad_request("Missing 'id' field in document", start)),
    }
}

fn validate_batch_body_partition_key(
    body: &serde_json::Value,
    expected_components: &[super::epk::PartitionKeyComponent],
    meta: &ContainerMetadata,
    start: Instant,
) -> Result<(), AsyncRawResponse> {
    let body_components = extract_pk_from_body(body, meta.partition_key.paths())
        .map_err(|e| bad_partition_key_response(e, start))?;
    if body_components != expected_components {
        return Err(batch_bad_request(
            "Transactional batch operations must use the batch partition key",
            start,
        ));
    }
    Ok(())
}

async fn handle_batch(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    #[cfg(feature = "unstable_dtx")]
    let write_lock = store.document_write_lock();
    #[cfg(feature = "unstable_dtx")]
    let _write_guard = write_lock.lock().await;
    let replication_barrier = store.replication_barrier();
    let _replication_guard = replication_barrier.read().await;

    const MAX_BATCH_OPERATIONS: usize = 100;
    const MAX_BATCH_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;

    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let coll_id = parsed.coll_id.as_deref().unwrap_or("");

    if request_body.len() > MAX_BATCH_PAYLOAD_BYTES {
        return error_response(
            StatusCode::PayloadTooLarge,
            None,
            "RequestEntityTooLarge",
            "Transactional batch payload exceeds the maximum allowed size",
            0.0,
            "",
            start,
        )
        .build();
    }

    let operations: Vec<BatchOperation> = match serde_json::from_slice(request_body) {
        Ok(ops) => ops,
        Err(e) => return batch_bad_request(format!("Invalid batch JSON body: {e}"), start),
    };
    if operations.len() > MAX_BATCH_OPERATIONS {
        return batch_bad_request("Transactional batch cannot exceed 100 operations", start);
    }

    let batch_pk_components = match parsed.partition_key_header.as_deref() {
        Some(header) => match parse_partition_key_header(header) {
            Ok(components) if !components.is_empty() => components,
            Ok(_) => {
                return batch_bad_request(
                    "Transactional batch requires a non-empty partition key",
                    start,
                )
            }
            Err(e) => return bad_partition_key_response(e, start),
        },
        None => {
            return batch_bad_request(
                "Transactional batch requires x-ms-documentdb-partitionkey",
                start,
            )
        }
    };

    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };
    if !region_ref.database_exists(db_id) {
        return error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!("Database '{}' does not exist", db_id),
            0.0,
            "",
            start,
        )
        .build();
    }

    let result = region_ref.with_container(db_id, coll_id, |state| {
        let epk = compute_epk(
            &batch_pk_components,
            state.metadata.partition_key.kind(),
            state.metadata.partition_key.version(),
        );
        let partition = match state.find_partition(&epk) {
            Some(p) => p,
            None => {
                return Err(error_response(
                    StatusCode::InternalServerError,
                    None,
                    "InternalError",
                    "No partition found for EPK",
                    1.0,
                    "",
                    start,
                )
                .build());
            }
        };
        if let Some(response) = check_partition_lock(partition, start) {
            return Err(response);
        }

        let has_write = operations
            .iter()
            .any(|op| !matches!(op, BatchOperation::Read { .. }));
        // A transactional batch must evaluate all operations against one
        // stable partition snapshot, including read-only batches. Holding the
        // document write lock prevents concurrent point writes from changing
        // the snapshot while the batch is being evaluated.
        let mut docs_guard = partition.documents.write().unwrap();
        let mut working_docs = docs_guard.clone();
        let batch_lsn = if has_write {
            partition.current_lsn() + 1
        } else {
            partition.current_lsn()
        };
        let mut results = Vec::with_capacity(operations.len());
        let mut changes: Vec<(StoredDocument, bool)> = Vec::new();

        for (index, operation) in operations.iter().enumerate() {
            let logical = working_docs.entry(epk.clone()).or_default();
            match operation {
                BatchOperation::Create { id, resource_body } => {
                    validate_batch_body_partition_key(
                        resource_body,
                        &batch_pk_components,
                        &state.metadata,
                        start,
                    )?;
                    let doc_id = batch_doc_id(id.as_deref(), resource_body, start)?;
                    if logical.contains_key(&doc_id) {
                        results = failed_batch_results(operations.len(), index, 409, None);
                        return Ok((results, Vec::new(), String::new(), 1.0, None, None));
                    }
                    if unique_key_conflicts(&state.metadata, logical, &doc_id, resource_body) {
                        results = failed_batch_results(operations.len(), index, 409, None);
                        return Ok((results, Vec::new(), String::new(), 1.0, None, None));
                    }
                    let mut body = resource_body.clone();
                    let (_, doc_rid) = store.rid_generator().next_document_rid(
                        state.metadata.numeric_db_id,
                        state.metadata.numeric_coll_id,
                    );
                    let ts = current_timestamp();
                    let etag = new_etag();
                    let self_link = format!("{}docs/{}/", state.metadata.self_link, doc_rid);
                    inject_system_properties(&doc_rid, &self_link, &etag, ts, &mut body);
                    let body_size_bytes = serde_json::to_vec(resource_body).map_or(0, |v| v.len());
                    let stored = StoredDocument {
                        body: body.clone(),
                        id: doc_id.clone(),
                        rid: doc_rid,
                        etag: etag.clone(),
                        ts,
                        self_link,
                        lsn: batch_lsn,
                        epk: epk.clone(),
                        body_size_bytes,
                        source_region: region_name.to_string(),
                    };
                    logical.insert(doc_id, stored.clone());
                    changes.push((stored.clone(), false));
                    results.push(batch_result(
                        201,
                        parsed.content_response_on_write.then_some(body),
                        Some(&etag),
                    ));
                }
                BatchOperation::Upsert {
                    id,
                    resource_body,
                    if_match,
                    if_none_match,
                } => {
                    validate_batch_body_partition_key(
                        resource_body,
                        &batch_pk_components,
                        &state.metadata,
                        start,
                    )?;
                    let doc_id = batch_doc_id(id.as_deref(), resource_body, start)?;
                    if let Some(existing) = logical.get(&doc_id) {
                        if if_match.as_ref().is_some_and(|etag| etag != &existing.etag)
                            || if_none_match.as_deref() == Some("*")
                        {
                            results = failed_batch_results(operations.len(), index, 412, None);
                            return Ok((results, Vec::new(), String::new(), 1.0, None, None));
                        }
                    }
                    if unique_key_conflicts(&state.metadata, logical, &doc_id, resource_body) {
                        results = failed_batch_results(operations.len(), index, 409, None);
                        return Ok((results, Vec::new(), String::new(), 1.0, None, None));
                    }
                    let status = if logical.contains_key(&doc_id) {
                        200
                    } else {
                        201
                    };
                    let mut body = resource_body.clone();
                    let (doc_rid, self_link) = logical
                        .get(&doc_id)
                        .map(|existing| (existing.rid.clone(), existing.self_link.clone()))
                        .unwrap_or_else(|| {
                            let (_, rid) = store.rid_generator().next_document_rid(
                                state.metadata.numeric_db_id,
                                state.metadata.numeric_coll_id,
                            );
                            let link = format!("{}docs/{}/", state.metadata.self_link, rid);
                            (rid, link)
                        });
                    let ts = current_timestamp();
                    let etag = new_etag();
                    inject_system_properties(&doc_rid, &self_link, &etag, ts, &mut body);
                    let body_size_bytes = serde_json::to_vec(resource_body).map_or(0, |v| v.len());
                    let stored = StoredDocument {
                        body: body.clone(),
                        id: doc_id.clone(),
                        rid: doc_rid,
                        etag: etag.clone(),
                        ts,
                        self_link,
                        lsn: batch_lsn,
                        epk: epk.clone(),
                        body_size_bytes,
                        source_region: region_name.to_string(),
                    };
                    logical.insert(doc_id, stored.clone());
                    changes.push((stored.clone(), false));
                    results.push(batch_result(
                        status,
                        parsed.content_response_on_write.then_some(body),
                        Some(&etag),
                    ));
                }
                BatchOperation::Replace {
                    id,
                    resource_body,
                    if_match,
                } => {
                    validate_batch_body_partition_key(
                        resource_body,
                        &batch_pk_components,
                        &state.metadata,
                        start,
                    )?;
                    let doc_id = batch_doc_id(Some(id), resource_body, start)?;
                    let Some(existing) = logical.get(&doc_id).cloned() else {
                        results = failed_batch_results(operations.len(), index, 404, None);
                        return Ok((results, Vec::new(), String::new(), 1.0, None, None));
                    };
                    if if_match.as_ref().is_some_and(|etag| etag != &existing.etag) {
                        results = failed_batch_results(operations.len(), index, 412, None);
                        return Ok((results, Vec::new(), String::new(), 1.0, None, None));
                    }
                    if unique_key_conflicts(&state.metadata, logical, &doc_id, resource_body) {
                        results = failed_batch_results(operations.len(), index, 409, None);
                        return Ok((results, Vec::new(), String::new(), 1.0, None, None));
                    }
                    let mut body = resource_body.clone();
                    let ts = current_timestamp();
                    let etag = new_etag();
                    inject_system_properties(
                        &existing.rid,
                        &existing.self_link,
                        &etag,
                        ts,
                        &mut body,
                    );
                    let body_size_bytes = serde_json::to_vec(resource_body).map_or(0, |v| v.len());
                    let stored = StoredDocument {
                        body: body.clone(),
                        id: doc_id.clone(),
                        rid: existing.rid,
                        etag: etag.clone(),
                        ts,
                        self_link: existing.self_link,
                        lsn: batch_lsn,
                        epk: epk.clone(),
                        body_size_bytes,
                        source_region: region_name.to_string(),
                    };
                    logical.insert(doc_id, stored.clone());
                    changes.push((stored.clone(), false));
                    results.push(batch_result(
                        200,
                        parsed.content_response_on_write.then_some(body),
                        Some(&etag),
                    ));
                }
                BatchOperation::Read {
                    id,
                    if_match,
                    if_none_match,
                } => {
                    let Some(existing) = logical.get(id) else {
                        results = failed_batch_results(operations.len(), index, 404, None);
                        return Ok((results, Vec::new(), String::new(), 1.0, None, None));
                    };
                    if if_match.as_ref().is_some_and(|etag| etag != &existing.etag) {
                        results = failed_batch_results(operations.len(), index, 412, None);
                        return Ok((results, Vec::new(), String::new(), 1.0, None, None));
                    }
                    if if_none_match
                        .as_ref()
                        .is_some_and(|etag| etag == &existing.etag)
                    {
                        results.push(batch_result(304, None, Some(&existing.etag)));
                    } else {
                        results.push(batch_result(
                            200,
                            Some(existing.body.clone()),
                            Some(&existing.etag),
                        ));
                    }
                }
                BatchOperation::Delete { id, if_match } => {
                    let Some(existing) = logical.get(id).cloned() else {
                        results = failed_batch_results(operations.len(), index, 404, None);
                        return Ok((results, Vec::new(), String::new(), 1.0, None, None));
                    };
                    if if_match.as_ref().is_some_and(|etag| etag != &existing.etag) {
                        results = failed_batch_results(operations.len(), index, 412, None);
                        return Ok((results, Vec::new(), String::new(), 1.0, None, None));
                    }
                    logical.remove(id);
                    let tombstone = StoredDocument {
                        body: serde_json::Value::Null,
                        id: id.clone(),
                        rid: existing.rid,
                        etag: existing.etag.clone(),
                        ts: current_timestamp(),
                        self_link: existing.self_link,
                        lsn: batch_lsn,
                        epk: epk.clone(),
                        body_size_bytes: 0,
                        source_region: region_name.to_string(),
                    };
                    changes.push((tombstone, true));
                    results.push(batch_result(204, None, Some(&existing.etag)));
                }
            }
        }

        if has_write {
            *docs_guard = working_docs;
            partition.advance_lsn();
            partition.advance_local_lsn();
        }
        let documents_in_partition = docs_guard
            .values()
            .map(std::collections::BTreeMap::len)
            .sum::<usize>();
        let region_id = store.config().region_id_for(region_name);
        let token = session_token_for(
            partition,
            region_id,
            incoming_session_for(parsed, partition.id).as_ref(),
        );
        let headers = Some(PointResponseHeaders::from_partition_snapshot(
            partition,
            store.next_transport_request_id(),
            documents_in_partition,
        ));
        let charge = results
            .iter()
            .filter_map(|r| r.get("requestCharge").and_then(|v| v.as_f64()))
            .sum::<f64>();
        Ok((results, changes, token, charge, headers, Some(batch_lsn)))
    });

    match result {
        Some(Ok((results, changes, token, charge, headers, lsn))) => {
            for (doc, is_delete) in changes {
                store.replicate(region_name, db_id, coll_id, &doc, is_delete);
            }
            // A real Cosmos DB account returns 207 MultiStatus when any
            // individual operation in the batch failed (statusCode >= 300),
            // and 200 OK only when every operation succeeded.
            let has_failure = results.iter().any(|r| {
                r.get("statusCode")
                    .and_then(|v| v.as_u64())
                    .is_some_and(|s| s >= 300)
            });
            let status = if has_failure {
                StatusCode::MultiStatus
            } else {
                StatusCode::Ok
            };
            let body = serde_json::Value::Array(results);
            // Each result may embed a stored `resourceBody`, so the array is
            // normalized the way the service renders a stored document. The
            // envelope's own numbers ride along, but none of them can be
            // rewritten: `statusCode` is already an integer, and both a real
            // charge and [`BATCH_OPERATION_CHARGE`] are fractional. Text-only:
            // batch has no binary format.
            let mut builder =
                success_response_with_format(status, &body, false, charge, &token, start);
            if let Some(lsn) = lsn {
                builder = builder.with_lsn(lsn);
            }
            decorate_point_response(builder, headers, None).build()
        }
        Some(Err(response)) => response,
        None => container_not_found(db_id, coll_id, start),
    }
}

// --- Point Operations ---

/// Resolves the partition key components and EPK for a point operation.
///
/// Returns `BadRequest` when the partition key header or extracted document
/// values are malformed (matches gateway behavior so client bugs surface
/// with the same status code as against a real account).
fn resolve_partition_key(
    parsed: &ParsedRequest,
    body: &serde_json::Value,
    meta: &ContainerMetadata,
) -> crate::error::Result<(Vec<super::epk::PartitionKeyComponent>, Epk)> {
    let pk_components = if let Some(pk_header) = &parsed.partition_key_header {
        let header_components = parse_partition_key_header(pk_header)?;
        if !body.is_null() {
            let body_components = extract_pk_from_body(body, meta.partition_key.paths())?;
            if body_components != header_components {
                return Err(
                    crate::error::CosmosError
                        ::builder()
                        .with_status(
                            crate::error::CosmosStatus::new(
                                azure_core::http::StatusCode::BadRequest
                            )
                        )
                        .with_message(
                            "partition key extracted from the document does not match the request header"
                        )
                        .build()
                );
            }
        }
        header_components
    } else if body.is_null() {
        // Read / Delete callers pass a `Null` body — there is nothing to
        // extract a partition key from. Real Cosmos rejects point operations
        // that omit the partition key header in this case with 400 BadRequest;
        // mirror that so dual-backend tests stay consistent.
        return Err(crate::error::CosmosError::builder()
            .with_status(crate::error::CosmosStatus::new(
                azure_core::http::StatusCode::BadRequest,
            ))
            .with_message("missing 'x-ms-documentdb-partitionkey' header on point operation")
            .build());
    } else {
        extract_pk_from_body(body, meta.partition_key.paths())?
    };

    let epk = compute_epk(
        &pk_components,
        meta.partition_key.kind(),
        meta.partition_key.version(),
    );

    Ok((pk_components, epk))
}

/// Builds a 400 BadRequest response from a partition-key resolution error.
fn bad_partition_key_response(err: crate::error::CosmosError, start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::BadRequest,
        None,
        "BadRequest",
        &err.to_string(),
        0.0,
        "",
        start,
    )
    .build()
}

/// Builds a V2 session token for a partition in the given region.
///
/// `current_local_lsn` reflects the writes applied at *this* region (locally
/// produced + replicated in) and is the value the real Cosmos DB gateway
/// includes in the per-region segment of the token. Using `current_lsn`
/// (which tracks the global high-water LSN) for both components produces
/// tokens that look correct only on single-region accounts.
fn session_token_for(
    partition: &PhysicalPartition,
    region_id: u64,
    incoming: Option<&SessionToken>,
) -> String {
    use super::session::{LocalLsn, RegionId};
    let prior: &[(u64, u64)] = incoming.map_or(&[], |t| t.region_progress.as_slice());
    SessionToken::format_v2(
        partition.id,
        partition.current_version(),
        partition.current_lsn(),
        RegionId(region_id),
        LocalLsn(partition.current_local_lsn()),
        prior,
    )
}

/// Pulls the incoming session-token entry for a specific partition out of the
/// request, if any. Operations that enforce session-token validity parse and
/// reject malformed tokens before calling this response-token helper.
fn incoming_session_for(parsed: &ParsedRequest, pkrange_id: u32) -> Option<SessionToken> {
    let raw = parsed.session_token.as_deref()?;
    let tokens = super::session::parse_composite_session_token(raw).ok()?;
    tokens
        .into_iter()
        .find(|token| token.pkrange_id == pkrange_id)
}

pub(crate) struct PointResponseHeaders {
    partition_key_range_id: u32,
    internal_partition_id: String,
    transport_request_id: u32,
    global_committed_lsn: u64,
    quorum_acked_lsn: u64,
    quorum_acked_local_lsn: u64,
    local_lsn: u64,
    resource_usage: String,
}

impl PointResponseHeaders {
    /// Builds the response-header snapshot from a partition reference.
    ///
    /// Captured under the containers read lock but **after** the per-partition
    /// write lock has already been released, so the document-count component of
    /// x-ms-resource-usage is best-effort and may race with concurrent
    /// writers on the same partition. This matches real Cosmos DB, where
    /// x-ms-resource-usage is also a best-effort snapshot.
    fn from_partition(partition: &PhysicalPartition, transport_request_id: u32) -> Self {
        let documents = partition.documents.read().unwrap();
        let documents_in_partition = documents
            .values()
            .map(std::collections::BTreeMap::len)
            .sum::<usize>();
        Self::from_partition_snapshot(partition, transport_request_id, documents_in_partition)
    }

    fn from_partition_snapshot(
        partition: &PhysicalPartition,
        transport_request_id: u32,
        documents_in_partition: usize,
    ) -> Self {
        Self {
            partition_key_range_id: partition.id,
            internal_partition_id: partition.rid.clone(),
            transport_request_id,
            global_committed_lsn: partition.current_lsn(),
            quorum_acked_lsn: partition.current_lsn(),
            quorum_acked_local_lsn: partition.current_local_lsn(),
            local_lsn: partition.current_local_lsn(),
            resource_usage: format!(
                "documentSize=0;documentsSize={documents_in_partition};documentsCount={documents_in_partition};collectionSize={documents_in_partition};"
            ),
        }
    }
}

fn decorate_point_response(
    builder: ResponseBuilder,
    headers: Option<PointResponseHeaders>,
    item_lsn: Option<u64>,
) -> ResponseBuilder {
    let Some(headers) = headers else {
        return builder;
    };

    let builder = builder
        .with_header_value(
            PARTITION_KEY_RANGE_ID.clone(),
            headers.partition_key_range_id,
        )
        .with_header_value(INTERNAL_PARTITION_ID.clone(), headers.internal_partition_id)
        .with_header_value(TRANSPORT_REQUEST_ID.clone(), headers.transport_request_id)
        .with_header_value(GLOBAL_COMMITTED_LSN.clone(), headers.global_committed_lsn)
        .with_header_value(QUORUM_ACKED_LSN.clone(), headers.quorum_acked_lsn)
        .with_header_value(
            QUORUM_ACKED_LOCAL_LSN.clone(),
            headers.quorum_acked_local_lsn,
        )
        .with_header_value(LOCAL_LSN.clone(), headers.local_lsn)
        .with_header_value(NUMBER_OF_READ_REGIONS.clone(), 0)
        .with_header_value(
            LAST_STATE_CHANGE_UTC.clone(),
            "Thu, 01 Jan 1970 00:00:00 GMT",
        )
        // GATEWAY_VERSION is intentionally NOT overridden here — `ResponseBuilder::new`
        // already pre-seeds it to `"version=emulator"` for every response. Doc-plane and
        // control-plane responses both flow through that default, so dual-backend tests
        // do not need a per-handler allowlist for divergent gateway version values.
        .with_header_value(SERVICE_VERSION.clone(), "version=emulator")
        .with_header_value(
            RESOURCE_QUOTA.clone(),
            "documentSize=10240;documentsSize=10485760;documentsCount=-1;collectionSize=10485760;",
        )
        .with_header_value(RESOURCE_USAGE.clone(), headers.resource_usage);

    if let Some(item_lsn) = item_lsn {
        builder
            .with_header_value(ITEM_LSN.clone(), item_lsn)
            .with_header_value(ITEM_LOCAL_LSN.clone(), headers.local_lsn)
    } else {
        builder
    }
}

/// Returns a 410/1007 response if the partition is locked (split/merge in progress).
fn check_partition_lock(partition: &PhysicalPartition, start: Instant) -> Option<AsyncRawResponse> {
    if partition.is_locked() {
        Some(
            error_response(
                StatusCode::Gone,
                Some(PARTITION_SPLIT_OR_MERGE_SUBSTATUS.into()),
                "Gone",
                "Partition is being split or merged.",
                0.0,
                "",
                start,
            )
            .build(),
        )
    } else {
        None
    }
}

/// Returns a 429/3200 response if the partition's throughput budget is exhausted.
fn check_throttle(
    partition: &PhysicalPartition,
    charge: f64,
    throttling_enabled: bool,
    start: Instant,
) -> Option<AsyncRawResponse> {
    if !throttling_enabled {
        return None;
    }
    if let Some(tracker) = &partition.throughput_tracker {
        if let Err(retry_after_ms) = tracker.try_consume(charge) {
            return Some(
                error_response(
                    StatusCode::TooManyRequests,
                    Some(3200),
                    "TooManyRequests",
                    "Request rate is large. Please retry after sometime.",
                    0.0,
                    "",
                    start,
                )
                .with_retry_after_ms(retry_after_ms)
                .build(),
            );
        }
    }
    None
}

/// Parses a request body as either Cosmos binary JSON (when it begins with the
/// `0x80` preamble) or UTF-8 text JSON.
///
/// This mirrors the SDK's response-side auto-detection so the emulator accepts
/// binary-encoded item writes when the client negotiated binary, letting the
/// full encode → store → decode loop be validated locally. Returns `Err(())` on
/// a malformed body; callers turn that into a `400 BadRequest`.
fn decode_request_body(request_body: &[u8]) -> Result<serde_json::Value, ()> {
    if crate::binary_json::is_binary(request_body) {
        crate::binary_json::decode(request_body).map_err(|_| ())
    } else {
        serde_json::from_slice(request_body).map_err(|_| ())
    }
}

const MAX_REQUEST_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;
const MAX_ITEM_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;

fn oversized_item_response(start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::PayloadTooLarge,
        None,
        "RequestEntityTooLarge",
        "Request size is too large",
        0.0,
        "",
        start,
    )
    .build()
}

fn unique_key_conflicts(
    metadata: &ContainerMetadata,
    documents: &std::collections::BTreeMap<String, StoredDocument>,
    candidate_id: &str,
    candidate: &serde_json::Value,
) -> bool {
    let Some(unique_keys) = metadata
        .properties
        .get("uniqueKeyPolicy")
        .and_then(|policy| policy.get("uniqueKeys"))
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };

    unique_keys.iter().any(|unique_key| {
        let Some(paths) = unique_key
            .get("paths")
            .and_then(serde_json::Value::as_array)
        else {
            return false;
        };
        let candidate_values: Vec<_> = paths
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(|path| {
                candidate
                    .pointer(path)
                    .cloned()
                    .unwrap_or(serde_json::Value::Null)
            })
            .collect();
        !candidate_values.is_empty()
            && documents.iter().any(|(existing_id, existing)| {
                existing_id != candidate_id
                    && paths
                        .iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(|path| {
                            existing
                                .body
                                .pointer(path)
                                .cloned()
                                .unwrap_or(serde_json::Value::Null)
                        })
                        .zip(&candidate_values)
                        .all(|(existing, candidate)| unique_key_values_equal(&existing, candidate))
            })
    })
}

fn unique_key_values_equal(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    match (left, right) {
        (serde_json::Value::Number(left), serde_json::Value::Number(right)) => {
            left.as_f64() == right.as_f64()
        }
        _ => left == right,
    }
}

fn user_document_size(document: &serde_json::Value) -> usize {
    let mut document = document.clone();
    if let Some(object) = document.as_object_mut() {
        for property in ["_rid", "_self", "_etag", "_ts", "_attachments"] {
            object.remove(property);
        }
    }
    serde_json::to_vec(&document).map_or(usize::MAX, |body| body.len())
}

fn unique_key_conflict_response(start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::Conflict,
        None,
        "Conflict",
        "Resource with specified ID, name, or unique index already exists",
        1.0,
        "",
        start,
    )
    .build()
}

async fn handle_create(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    #[cfg(feature = "unstable_dtx")]
    let write_lock = store.document_write_lock();
    #[cfg(feature = "unstable_dtx")]
    let _write_guard = write_lock.lock().await;
    let replication_barrier = store.replication_barrier();
    let _replication_guard = replication_barrier.read().await;

    handle_create_locked(store, region_name, parsed, request_body, start).await
}

async fn handle_create_locked(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let coll_id = parsed.coll_id.as_deref().unwrap_or("");

    if let Some(resp) = replication_back_pressure_response(store, region_name, start) {
        return resp;
    }
    if request_body.len() > MAX_REQUEST_PAYLOAD_BYTES {
        return oversized_item_response(start);
    }

    let mut body: serde_json::Value = match decode_request_body(request_body) {
        Ok(v) => v,
        Err(_) => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Invalid JSON body",
                0.0,
                "",
                start,
            )
            .build();
        }
    };
    if user_document_size(&body) > MAX_ITEM_PAYLOAD_BYTES {
        return oversized_item_response(start);
    }

    let doc_id = match body.get("id").and_then(|v| v.as_str()) {
        Some(id) => id.to_string(),
        None => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Missing 'id' field in document",
                0.0,
                "",
                start,
            )
            .build();
        }
    };

    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };

    let result = region_ref.with_container(db_id, coll_id, |state| {
        let (_, epk) = match resolve_partition_key(parsed, &body, &state.metadata) {
            Ok(v) => v,
            Err(e) => return Err(bad_partition_key_response(e, start)),
        };

        let partition = match state.find_partition(&epk) {
            Some(p) => p,
            None => {
                return Err(error_response(
                    StatusCode::InternalServerError,
                    None,
                    "InternalError",
                    "No partition found for EPK",
                    1.0,
                    "",
                    start,
                )
                .build());
            }
        };

        // Check partition lock (split/merge in progress)
        if let Some(response) = check_partition_lock(partition, start) {
            return Err(response);
        }

        // Check for conflict
        {
            let docs = partition.documents.read().unwrap();
            if let Some(logical) = docs.get(&epk) {
                if logical.contains_key(&doc_id) {
                    let region_id = store.config().region_id_for(region_name);
                    let token = session_token_for(partition, region_id, incoming_session_for(parsed, partition.id).as_ref());
                    return Err(error_response(
                        StatusCode::Conflict,
                        None,
                        "Conflict",
                        &format!(
                            "Entity with the specified id already exists in the system. ResourceId: {}",
                            doc_id
                        ),
                        1.0,
                        &token,
                        start,
                    )
                    .build());
                }
            }
        }

        // Compute RU charge eagerly, but do NOT debit the throttle bucket
        // until we are sure we will commit the write. Throttling under the
        // read-lock probe means concurrent conflicts (returning 1.0 RU) would
        // mismatch the bucket debit, producing non-deterministic
        // RU-budget assertions in throttling tests.
        let num_props = RequestUnitChargingModel::count_properties(&body);
        let charge = store
            .config()
            .ru_model()
            .compute_create_ru(request_body.len(), num_props);

        let stored_doc = {
            let mut docs = partition.documents.write().unwrap();
            let logical = docs.entry(epk.clone()).or_default();
            if logical.contains_key(&doc_id) {
                let region_id = store.config().region_id_for(region_name);
                let token = session_token_for(partition, region_id, incoming_session_for(parsed, partition.id).as_ref());
                return Err(error_response(
                    StatusCode::Conflict,
                    None,
                    "Conflict",
                    &format!(
                        "Entity with the specified id already exists in the system. ResourceId: {}",
                        doc_id
                    ),
                    1.0,
                    &token,
                    start,
                )
                .build());
            }
            if unique_key_conflicts(&state.metadata, logical, &doc_id, &body) {
                return Err(unique_key_conflict_response(start));
            }

            // Debit the throttle bucket only now that the conflict check has
            // passed under the write lock: on a 429 the response
            // RU charge matches the actual debit.
            if let Some(response) = check_throttle(partition, charge, store.config().throttling_enabled(), start) {
                return Err(response);
            }

            let lsn = partition.advance_lsn();
            partition.advance_local_lsn();
            let (_, doc_rid) = store.rid_generator().next_document_rid(
                state.metadata.numeric_db_id,
                state.metadata.numeric_coll_id,
            );
            let ts = current_timestamp();
            let etag = new_etag();
            let self_link = format!("{}docs/{}/", state.metadata.self_link, doc_rid);

            inject_system_properties(&doc_rid, &self_link, &etag, ts, &mut body);
            // Cache the *wire* size (the bytes the caller sent), not the
            // post-injection size, so read-RU and create-RU evaluate the
            // same `compute_..._ru(size)` formula on identical inputs.
            // Without this the same doc was charged 1 KB on create and 2 KB
            // on read whenever the system-prop overhead pushed it across a
            // power-of-two bucket.
            let body_size_bytes = request_body.len();
            let stored_doc = StoredDocument {
                body: body.clone(),
                id: doc_id.clone(),
                rid: doc_rid,
                etag: etag.clone(),
                ts,
                self_link,
                lsn,
                epk: epk.clone(),
                body_size_bytes,
                source_region: region_name.to_string(),
            };
            logical.insert(doc_id.clone(), stored_doc.clone());
            stored_doc
        };

        let region_id = store.config().region_id_for(region_name);
        let token = session_token_for(partition, region_id, incoming_session_for(parsed, partition.id).as_ref());
        let headers = Some(PointResponseHeaders::from_partition(
            partition,
            store.next_transport_request_id(),
        ));

        Ok((stored_doc, token, charge, body, headers))
    });

    match result {
        Some(Ok((doc, token, charge, response_body, headers))) => {
            // Trigger replication
            store.replicate(region_name, db_id, coll_id, &doc, false);

            let builder = if parsed.content_response_on_write {
                success_response_with_format(
                    StatusCode::Created,
                    &response_body,
                    parsed.binary_response,
                    charge,
                    &token,
                    start,
                )
                .with_etag(&doc.etag)
                .with_lsn(doc.lsn)
            } else {
                ResponseBuilder::new(StatusCode::Created, start)
                    .with_request_charge(charge)
                    .with_session_token(&token)
                    .with_etag(&doc.etag)
                    .with_lsn(doc.lsn)
            };

            decorate_point_response(builder, headers, Some(doc.lsn)).build()
        }
        Some(Err(response)) => response,
        None => container_not_found(db_id, coll_id, start),
    }
}

fn handle_read(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    start: Instant,
) -> AsyncRawResponse {
    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let coll_id = parsed.coll_id.as_deref().unwrap_or("");
    let doc_id = parsed.doc_id.as_deref().unwrap_or("");

    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };

    let result = region_ref.with_container(db_id, coll_id, |state| {
        let empty_body = serde_json::Value::Null;
        let (_, epk) = match resolve_partition_key(parsed, &empty_body, &state.metadata) {
            Ok(v) => v,
            Err(e) => return Err(bad_partition_key_response(e, start)),
        };

        let partition = match state.find_partition(&epk) {
            Some(p) => p,
            None => {
                return Err(error_response(
                    StatusCode::InternalServerError,
                    None,
                    "InternalError",
                    "No partition found for EPK",
                    1.0,
                    "",
                    start,
                )
                .build());
            }
        };

        let region_id = store.config().region_id_for(region_name);
        let token = session_token_for(
            partition,
            region_id,
            incoming_session_for(parsed, partition.id).as_ref(),
        );

        // Check partition lock
        if let Some(response) = check_partition_lock(partition, start) {
            return Err(response);
        }

        // Check forced session unavailability (one-shot)
        if partition.session_state.check_and_clear_forced_for(&epk) {
            return Err(error_response(
                StatusCode::NotFound,
                Some(1002),
                "ReadSessionNotAvailable",
                "The read session is not available for the input session token.",
                0.0,
                &token,
                start,
            )
            .build());
        }

        // Session consistency check (V2-aware: compare version first, then globalLSN).
        //
        // On a 1002 (ReadSessionNotAvailable) the response token echoes the
        // *requested* LSN/version rather than the partition's current
        // watermark. Returning the partition's higher LSN would mislead the
        // client into thinking its caught up — the caller would retry with
        // a token that the partition trivially satisfies and treat the
        // failure as transient. Echoing back what they asked for makes the
        // mismatch visible.
        let session_consistency_active = session_consistency_active(
            parsed.read_consistency_strategy,
            store.config().consistency().is_session(),
        );
        if session_consistency_active {
            if let Some(session_header) = &parsed.session_token {
                let tokens = match super::session::parse_composite_session_token(session_header) {
                    Ok(tokens) => tokens,
                    Err(parse_err) => {
                        return Err(error_response(
                            StatusCode::BadRequest,
                            None,
                            "BadRequest",
                            &format!("Invalid session token: {}", parse_err),
                            0.0,
                            &token,
                            start,
                        )
                        .build());
                    }
                };
                for st in &tokens {
                    if st.pkrange_id == partition.id {
                        let partition_version = partition.current_version();
                        // 1002 echoes back what the client requested. We
                        // intentionally pass `LocalLsn(st.global_lsn)` so the
                        // emitted token mirrors the requested global LSN —
                        // this is *not* the partition's true local LSN. See
                        // the comment block above for why echoing is needed.
                        let request_token = SessionToken::format_v2(
                            partition.id,
                            st.version,
                            st.global_lsn,
                            super::session::RegionId(region_id),
                            super::session::LocalLsn(st.global_lsn),
                            // Preserve the rest of the client's known
                            // multi-region progress on the echoed token.
                            &st.region_progress,
                        );
                        if st.version > partition_version
                            || (st.version == partition_version
                                && st.global_lsn > partition.current_lsn())
                        {
                            return Err(error_response(
                                StatusCode::NotFound,
                                Some(1002),
                                "ReadSessionNotAvailable",
                                "The read session is not available for the input session token.",
                                0.0,
                                &request_token,
                                start,
                            )
                            .build());
                        }
                    }
                }
            }
        }

        // Lookup document
        let docs = partition.documents.read().unwrap();
        if let Some(logical) = docs.get(&epk) {
            if let Some(doc) = logical.get(doc_id) {
                let charge = store
                    .config()
                    .ru_model()
                    .compute_read_ru(doc.body_size_bytes);
                let lsn = partition.current_lsn();
                let item_lsn = doc.lsn;
                let body = doc.body.clone();
                let etag = doc.etag.clone();
                drop(docs);
                let headers = Some(PointResponseHeaders::from_partition(
                    partition,
                    store.next_transport_request_id(),
                ));
                if parsed.if_none_match.as_deref() == Some(etag.as_str())
                    || parsed.if_none_match.as_deref() == Some("*")
                {
                    let builder = ResponseBuilder::new(StatusCode::NotModified, start)
                        .with_request_charge(charge)
                        .with_session_token(&token)
                        .with_etag(&etag);
                    return Err(decorate_point_response(builder, headers, Some(item_lsn)).build());
                }
                return Ok((body, etag, token, charge, lsn, item_lsn, headers));
            }
        }

        let lsn = partition.current_lsn();
        drop(docs);
        let headers = Some(PointResponseHeaders::from_partition(
            partition,
            store.next_transport_request_id(),
        ));
        let builder = error_response(
            StatusCode::NotFound,
            None,
            "NotFound",
            &format!(
                "Entity with the specified id does not exist in the system. ResourceId: {}",
                doc_id
            ),
            0.0,
            &token,
            start,
        )
        .with_lsn(lsn);
        Err(decorate_point_response(builder, headers, Some(lsn)).build())
    });

    match result {
        Some(Ok((body, etag, token, charge, lsn, item_lsn, headers))) => {
            let builder = success_response_with_format(
                StatusCode::Ok,
                &body,
                parsed.binary_response,
                charge,
                &token,
                start,
            )
            .with_etag(&etag)
            .with_lsn(lsn);
            decorate_point_response(builder, headers, Some(item_lsn)).build()
        }
        Some(Err(response)) => response,
        None => container_not_found(db_id, coll_id, start),
    }
}

async fn handle_replace(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    #[cfg(feature = "unstable_dtx")]
    let write_lock = store.document_write_lock();
    #[cfg(feature = "unstable_dtx")]
    let _write_guard = write_lock.lock().await;
    let replication_barrier = store.replication_barrier();
    let _replication_guard = replication_barrier.read().await;

    handle_replace_locked(store, region_name, parsed, request_body, start).await
}

async fn handle_patch(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    #[cfg(feature = "unstable_dtx")]
    let write_lock = store.document_write_lock();
    #[cfg(feature = "unstable_dtx")]
    let _write_guard = write_lock.lock().await;
    let replication_barrier = store.replication_barrier();
    let _replication_guard = replication_barrier.read().await;

    handle_patch_locked(store, region_name, parsed, request_body, start).await
}

/// Applies a server-side single-document PATCH atomically.
async fn handle_patch_locked(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let coll_id = parsed.coll_id.as_deref().unwrap_or("");
    let doc_id = parsed.doc_id.as_deref().unwrap_or("");

    if let Some(response) = replication_back_pressure_response(store, region_name, start) {
        return response;
    }
    if request_body.len() > MAX_REQUEST_PAYLOAD_BYTES {
        return oversized_item_response(start);
    }

    let patch_request = match crate::models::parse_patch_request(request_body) {
        Ok(request) => request,
        Err(_) => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Invalid JSON patch body",
                0.0,
                "",
                start,
            )
            .build()
        }
    };
    let condition = patch_request.filter_predicate().map(str::to_owned);
    let instructions = patch_request;

    if instructions.operations.is_empty() {
        return error_response(
            StatusCode::BadRequest,
            None,
            "BadRequest",
            "The patch operation list cannot be empty.",
            0.0,
            "",
            start,
        )
        .build();
    }

    if instructions.operations.len() > MAX_SERVER_SIDE_PATCH_OPERATIONS {
        return error_response(
            StatusCode::BadRequest,
            None,
            "BadRequest",
            &format!(
                "The number of patch operations cannot exceed {MAX_SERVER_SIDE_PATCH_OPERATIONS}."
            ),
            0.0,
            "",
            start,
        )
        .build();
    }

    let region = match store.region(region_name) {
        Some(region) => region,
        None => return not_found_region(start),
    };

    let result = region.with_container(db_id, coll_id, |state| {
        let (_, epk) =
            match resolve_partition_key(parsed, &serde_json::Value::Null, &state.metadata) {
                Ok(partition_key) => partition_key,
                Err(error) => return Err(bad_partition_key_response(error, start)),
            };

        let partition = match state.find_partition(&epk) {
            Some(partition) => partition,
            None => {
                return Err(error_response(
                    StatusCode::InternalServerError,
                    None,
                    "InternalError",
                    "No partition found for EPK",
                    1.0,
                    "",
                    start,
                )
                .build())
            }
        };

        if let Some(response) = check_partition_lock(partition, start) {
            return Err(response);
        }

        let region_id = store.config().region_id_for(region_name);
        let token = session_token_for(
            partition,
            region_id,
            incoming_session_for(parsed, partition.id).as_ref(),
        );

        let (new_document, charge) = {
            let mut documents = partition.documents.write().unwrap();
            let logical_partition = match documents.get_mut(&epk) {
                Some(logical_partition) => logical_partition,
                None => return Err(patch_not_found(doc_id, &token, start)),
            };
            let current = match logical_partition.get(doc_id).cloned() {
                Some(current) => current,
                None => return Err(patch_not_found(doc_id, &token, start)),
            };
            let charge = store.config().ru_model().compute_replace_or_delete_ru(
                current.body_size_bytes,
                instructions.operations.len(),
            );

            if parsed
                .if_match
                .as_ref()
                .is_some_and(|if_match| if_match != "*" && if_match != &current.etag)
            {
                return Err(error_response(
                    StatusCode::PreconditionFailed,
                    None,
                    "PreconditionFailed",
                    "One of the specified pre-condition is not met.",
                    1.0,
                    &token,
                    start,
                )
                .build());
            }
            if parsed
                .if_none_match
                .as_ref()
                .is_some_and(|if_none_match| if_none_match == "*" || if_none_match == &current.etag)
            {
                return Err(error_response(
                    StatusCode::PreconditionFailed,
                    None,
                    "PreconditionFailed",
                    "One of the specified pre-condition is not met.",
                    1.0,
                    &token,
                    start,
                )
                .build());
            }

            match patch_condition_matches(condition.as_deref(), &current.body) {
                Ok(true) => {}
                Ok(false) => {
                    return Err(error_response(
                        StatusCode::PreconditionFailed,
                        Some(PATCH_CONDITION_NOT_MET_SUBSTATUS.into()),
                        "PreconditionFailed",
                        "Patch condition was not met.",
                        1.0,
                        &token,
                        start,
                    )
                    .build());
                }
                Err(message) => {
                    return Err(error_response(
                        StatusCode::BadRequest,
                        None,
                        "BadRequest",
                        &message,
                        1.0,
                        &token,
                        start,
                    )
                    .build());
                }
            }

            let mut patched_body = current.body.clone();
            if let Err(error) = apply_patch_ops(&mut patched_body, &instructions.operations) {
                return Err(error_response(
                    StatusCode::BadRequest,
                    None,
                    "BadRequest",
                    &error.to_string(),
                    1.0,
                    &token,
                    start,
                )
                .build());
            }

            match patched_body.get("id").and_then(|value| value.as_str()) {
                Some(body_id) if body_id == doc_id => {}
                Some(_) => {
                    return Err(error_response(
                        StatusCode::BadRequest,
                        None,
                        "BadRequest",
                        "Document id in request body must match the resource id in the request URI",
                        1.0,
                        &token,
                        start,
                    )
                    .build());
                }
                None => {
                    return Err(error_response(
                        StatusCode::BadRequest,
                        None,
                        "BadRequest",
                        "Missing 'id' field in document",
                        1.0,
                        &token,
                        start,
                    )
                    .build());
                }
            }

            let patched_components =
                match extract_pk_from_body(&patched_body, state.metadata.partition_key.paths()) {
                    Ok(components) => components,
                    Err(error) => return Err(bad_partition_key_response(error, start)),
                };
            let patched_epk = compute_epk(
                &patched_components,
                state.metadata.partition_key.kind(),
                state.metadata.partition_key.version(),
            );
            if patched_epk != epk {
                return Err(error_response(
                    StatusCode::BadRequest,
                    None,
                    "BadRequest",
                    "The partition key value cannot be changed by a patch operation.",
                    1.0,
                    &token,
                    start,
                )
                .build());
            }

            if user_document_size(&patched_body) > MAX_ITEM_PAYLOAD_BYTES {
                return Err(oversized_item_response(start));
            }
            if unique_key_conflicts(&state.metadata, logical_partition, doc_id, &patched_body) {
                return Err(unique_key_conflict_response(start));
            }

            if let Some(response) = check_throttle(
                partition,
                charge,
                store.config().throttling_enabled(),
                start,
            ) {
                return Err(response);
            }

            let lsn = partition.advance_lsn();
            partition.advance_local_lsn();
            let timestamp = current_timestamp();
            let etag = new_etag();
            inject_system_properties(
                &current.rid,
                &current.self_link,
                &etag,
                timestamp,
                &mut patched_body,
            );
            let body_size_bytes = serde_json::to_vec(&patched_body).map_or(0, |bytes| bytes.len());
            let new_document = StoredDocument {
                body: patched_body,
                id: doc_id.to_string(),
                rid: current.rid,
                etag,
                ts: timestamp,
                self_link: current.self_link,
                lsn,
                epk: epk.clone(),
                body_size_bytes,
                source_region: region_name.to_string(),
            };
            logical_partition.insert(doc_id.to_string(), new_document.clone());
            (new_document, charge)
        };

        let token = session_token_for(
            partition,
            region_id,
            incoming_session_for(parsed, partition.id).as_ref(),
        );
        let headers = Some(PointResponseHeaders::from_partition(
            partition,
            store.next_transport_request_id(),
        ));
        Ok((new_document, token, charge, headers))
    });

    match result {
        Some(Ok((document, token, charge, headers))) => {
            store.replicate(region_name, db_id, coll_id, &document, false);
            let builder = if parsed.content_response_on_write {
                success_response_with_format(
                    StatusCode::Ok,
                    &document.body,
                    parsed.binary_response,
                    charge,
                    &token,
                    start,
                )
                .with_etag(&document.etag)
                .with_lsn(document.lsn)
            } else {
                ResponseBuilder::new(StatusCode::Ok, start)
                    .with_request_charge(charge)
                    .with_session_token(&token)
                    .with_etag(&document.etag)
                    .with_lsn(document.lsn)
            };
            decorate_point_response(builder, headers, Some(document.lsn)).build()
        }
        Some(Err(response)) => response,
        None => container_not_found(db_id, coll_id, start),
    }
}

fn patch_not_found(doc_id: &str, token: &str, start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::NotFound,
        None,
        "NotFound",
        &format!("Entity with the specified id does not exist in the system. ResourceId: {doc_id}"),
        1.0,
        token,
        start,
    )
    .build()
}

async fn handle_replace_locked(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let coll_id = parsed.coll_id.as_deref().unwrap_or("");
    let doc_id = parsed.doc_id.as_deref().unwrap_or("");

    if let Some(resp) = replication_back_pressure_response(store, region_name, start) {
        return resp;
    }
    if request_body.len() > MAX_REQUEST_PAYLOAD_BYTES {
        return oversized_item_response(start);
    }

    let mut body: serde_json::Value = match decode_request_body(request_body) {
        Ok(v) => v,
        Err(_) => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Invalid JSON body",
                0.0,
                "",
                start,
            )
            .build();
        }
    };
    if user_document_size(&body) > MAX_ITEM_PAYLOAD_BYTES {
        return oversized_item_response(start);
    }

    let body_id = match body.get("id").and_then(|value| value.as_str()) {
        Some(body_id) => body_id.to_owned(),
        None => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Missing 'id' field in document",
                0.0,
                "",
                start,
            )
            .build();
        }
    };

    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };

    let result = region_ref.with_container(db_id, coll_id, |state| {
        let (_, epk) = match resolve_partition_key(parsed, &body, &state.metadata) {
            Ok(v) => v,
            Err(e) => return Err(bad_partition_key_response(e, start)),
        };

        let partition = match state.find_partition(&epk) {
            Some(p) => p,
            None => {
                return Err(error_response(
                    StatusCode::InternalServerError,
                    None,
                    "InternalError",
                    "No partition found for EPK",
                    1.0,
                    "",
                    start,
                )
                .build());
            }
        };

        // Check partition lock (split/merge in progress)
        if let Some(response) = check_partition_lock(partition, start) {
            return Err(response);
        }

        let region_id = store.config().region_id_for(region_name);
        let token = session_token_for(partition, region_id, incoming_session_for(parsed, partition.id).as_ref());

        // Cosmos rejects PK mutation on Replace: the partition key value(s)
        // extracted from the new body must match the existing document's
        // stored EPK. Without this check the new body could route to a
        // different physical partition while the original doc would remain
        // orphaned on the old partition (silent divergence in tests).
        let body_components = match super::epk::extract_pk_from_body(
            &body,
            state.metadata.partition_key.paths(),
        ) {
            Ok(v) => v,
            Err(e) => return Err(bad_partition_key_response(e, start)),
        };
        let body_epk = super::epk::compute_epk(
            &body_components,
            state.metadata.partition_key.kind(),
            state.metadata.partition_key.version(),
        );
        if body_epk != epk {
            return Err(error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "PartitionKey extracted from document doesn't match the partition key supplied on the request. \
                 Partition key values are immutable on Replace.",
                1.0,
                &token,
                start,
            )
            .build());
        }

        // Lookup existing under a *read* lock so concurrent reads on the
        // partition are not blocked while we run precondition / throttle
        // checks. We re-acquire a write lock at commit time below.
        let existing_etag = {
            let docs = partition.documents.read().unwrap();
            let existing = docs.get(&epk).and_then(|l| l.get(doc_id));
            match existing {
                Some(e) => {
                    if e.epk != epk {
                        return Err(error_response(
                            StatusCode::BadRequest,
                            None,
                            "BadRequest",
                            "PartitionKey of the existing document does not match the partition key on the request. \
                             Partition key values are immutable on Replace.",
                            1.0,
                            &token,
                            start,
                        )
                        .build());
                    }
                    e.etag.clone()
                }
                None => {
                    return Err(error_response(
                        StatusCode::NotFound,
                        None,
                        "NotFound",
                        &format!(
                            "Entity with the specified id does not exist in the system. ResourceId: {}",
                            doc_id
                        ),
                        0.0,
                        &token,
                        start,
                    )
                    .build());
                }
            }
        };

        // If-Match precondition check
        if let Some(if_match) = &parsed.if_match {
            if *if_match != existing_etag {
                return Err(error_response(
                    StatusCode::PreconditionFailed,
                    None,
                    "PreconditionFailed",
                    "One of the specified pre-condition is not met.",
                    1.0,
                    &token,
                    start,
                )
                .build());
            }
        }

        // Compute RU charge eagerly. Throttle debit is deferred to the
        // post-precondition write-lock window so a 429 only fires when the
        // operation would otherwise have committed. Without this,
        // a throttled-and-then-NotFound replace would still have charged
        // the per-second budget for work that never landed.
        let num_props = RequestUnitChargingModel::count_properties(&body);
        let charge = store
            .config()
            .ru_model()
            .compute_replace_or_delete_ru(request_body.len(), num_props);

        // Replace
        let (new_doc, renamed_from) = {
            let mut docs = partition.documents.write().unwrap();
            let logical = match docs.get_mut(&epk) {
                Some(logical) => logical,
                None => {
                    return Err(error_response(
                        StatusCode::NotFound,
                        None,
                        "NotFound",
                        &format!(
                            "Entity with the specified id does not exist in the system. ResourceId: {}",
                            doc_id
                        ),
                        0.0,
                        &token,
                        start,
                    )
                    .build());
                }
            };
            let current = match logical.get(doc_id).cloned() {
                Some(current) => current,
                None => {
                    return Err(error_response(
                        StatusCode::NotFound,
                        None,
                        "NotFound",
                        &format!(
                            "Entity with the specified id does not exist in the system. ResourceId: {}",
                            doc_id
                        ),
                        0.0,
                        &token,
                        start,
                    )
                    .build());
                }
            };
            if let Some(if_match) = &parsed.if_match {
                if *if_match != current.etag {
                    return Err(error_response(
                        StatusCode::PreconditionFailed,
                        None,
                        "PreconditionFailed",
                        "One of the specified pre-condition is not met.",
                        1.0,
                        &token,
                        start,
                    )
                    .build());
                }
            }
            if body_id != doc_id && logical.contains_key(&body_id) {
                return Err(unique_key_conflict_response(start));
            }
            if unique_key_conflicts(&state.metadata, logical, doc_id, &body) {
                return Err(unique_key_conflict_response(start));
            }

            // Debit the throttle bucket only after preconditions pass under
            // the write lock.
            if let Some(response) = check_throttle(
                partition,
                charge,
                store.config().throttling_enabled(),
                start,
            ) {
                return Err(response);
            }

            let lsn = partition.advance_lsn();
            partition.advance_local_lsn();
            let ts = current_timestamp();
            let etag = new_etag();

            inject_system_properties(&current.rid, &current.self_link, &etag, ts, &mut body);
            // See create handler for rationale — cache wire size.
            let body_size_bytes = request_body.len();
            let mut renamed_from = None;
            if body_id != doc_id {
                let mut tombstone = current.clone();
                tombstone.lsn = lsn;
                tombstone.ts = ts;
                tombstone.source_region = region_name.to_owned();
                renamed_from = Some(tombstone);
                logical.remove(doc_id);
            }
            let new_doc = StoredDocument {
                body: body.clone(),
                id: body_id.clone(),
                rid: current.rid,
                etag: etag.clone(),
                ts,
                self_link: current.self_link,
                lsn,
                epk: epk.clone(),
                body_size_bytes,
                source_region: region_name.to_string(),
            };
            logical.insert(body_id.clone(), new_doc.clone());
            (new_doc, renamed_from)
        };

        // Recompute the session token after the write committed so the success
        // response reflects the advanced LSN. The earlier `token` is computed
        // before `advance_lsn` and is only correct for the error paths above
        // (which do not advance the partition), mirroring how handle_create and
        // handle_upsert compute the token post-commit.
        let token = session_token_for(
            partition,
            region_id,
            incoming_session_for(parsed, partition.id).as_ref(),
        );
        let headers = Some(PointResponseHeaders::from_partition(
            partition,
            store.next_transport_request_id(),
        ));

        Ok((new_doc, renamed_from, token, charge, body, headers))
    });

    match result {
        Some(Ok((doc, renamed_from, token, charge, response_body, headers))) => {
            if let Some(renamed_from) = renamed_from {
                store.replicate(region_name, db_id, coll_id, &renamed_from, true);
            }
            store.replicate(region_name, db_id, coll_id, &doc, false);

            let builder = if parsed.content_response_on_write {
                success_response_with_format(
                    StatusCode::Ok,
                    &response_body,
                    parsed.binary_response,
                    charge,
                    &token,
                    start,
                )
                .with_etag(&doc.etag)
                .with_lsn(doc.lsn)
            } else {
                ResponseBuilder::new(StatusCode::Ok, start)
                    .with_request_charge(charge)
                    .with_session_token(&token)
                    .with_etag(&doc.etag)
                    .with_lsn(doc.lsn)
            };

            decorate_point_response(builder, headers, Some(doc.lsn)).build()
        }
        Some(Err(response)) => response,
        None => container_not_found(db_id, coll_id, start),
    }
}

async fn handle_upsert(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    #[cfg(feature = "unstable_dtx")]
    let write_lock = store.document_write_lock();
    #[cfg(feature = "unstable_dtx")]
    let _write_guard = write_lock.lock().await;
    let replication_barrier = store.replication_barrier();
    let _replication_guard = replication_barrier.read().await;

    handle_upsert_locked(store, region_name, parsed, request_body, start).await
}

async fn handle_upsert_locked(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    request_body: &[u8],
    start: Instant,
) -> AsyncRawResponse {
    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let coll_id = parsed.coll_id.as_deref().unwrap_or("");

    if let Some(resp) = replication_back_pressure_response(store, region_name, start) {
        return resp;
    }
    if request_body.len() > MAX_REQUEST_PAYLOAD_BYTES {
        return oversized_item_response(start);
    }

    let mut body: serde_json::Value = match decode_request_body(request_body) {
        Ok(v) => v,
        Err(_) => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Invalid JSON body",
                0.0,
                "",
                start,
            )
            .build();
        }
    };
    if user_document_size(&body) > MAX_ITEM_PAYLOAD_BYTES {
        return oversized_item_response(start);
    }

    let doc_id = match body.get("id").and_then(|v| v.as_str()) {
        Some(id) => id.to_string(),
        None => {
            return error_response(
                StatusCode::BadRequest,
                None,
                "BadRequest",
                "Missing 'id' field in document",
                0.0,
                "",
                start,
            )
            .build();
        }
    };

    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };

    let result = region_ref.with_container(db_id, coll_id, |state| {
        let (_, epk) = match resolve_partition_key(parsed, &body, &state.metadata) {
            Ok(v) => v,
            Err(e) => return Err(bad_partition_key_response(e, start)),
        };

        let partition = match state.find_partition(&epk) {
            Some(p) => p,
            None => {
                return Err(error_response(
                    StatusCode::InternalServerError,
                    None,
                    "InternalError",
                    "No partition found for EPK",
                    1.0,
                    "",
                    start,
                )
                .build());
            }
        };

        // Check partition lock
        if let Some(response) = check_partition_lock(partition, start) {
            return Err(response);
        }

        // The create-vs-replace decision, RU charge, throttle debit, and
        // commit must all happen under the write lock for correctness:
        // a previous version probed existence under a read lock, then
        // re-acquired a write lock and inserted unconditionally, which let a
        // concurrent create slip in between probe and commit. The upsert
        // would then return 201 Created while overwriting an existing
        // document, charge create-RU for what was semantically a replace,
        // and allocate a fresh `_rid` for a document the prior writer's
        // client believed already had a stable RID.
        //
        // RID allocation is deferred to the write lock so we don't burn a
        // monotonic counter slot on a path that turns out to be a replace.
        let num_props = RequestUnitChargingModel::count_properties(&body);
        let (new_doc, status, charge) = {
            let mut docs = partition.documents.write().unwrap();
            let logical = docs.entry(epk.clone()).or_default();
            if let Some(if_match) = parsed.if_match.as_ref() {
                if logical
                    .get(&doc_id)
                    .is_some_and(|existing| *if_match != existing.etag)
                {
                    return Err(error_response(
                        StatusCode::PreconditionFailed,
                        None,
                        "PreconditionFailed",
                        "One of the specified pre-condition is not met.",
                        1.0,
                        "",
                        start,
                    )
                    .build());
                }
            }
            if unique_key_conflicts(&state.metadata, logical, &doc_id, &body) {
                return Err(unique_key_conflict_response(start));
            }
            let (status, rid, self_link) = match logical.get(&doc_id) {
                Some(existing) => (
                    StatusCode::Ok,
                    existing.rid.clone(),
                    existing.self_link.clone(),
                ),
                None => {
                    let (_, doc_rid) = store.rid_generator().next_document_rid(
                        state.metadata.numeric_db_id,
                        state.metadata.numeric_coll_id,
                    );
                    let self_link = format!("{}docs/{}/", state.metadata.self_link, doc_rid);
                    (StatusCode::Created, doc_rid, self_link)
                }
            };

            let charge = if status == StatusCode::Created {
                store
                    .config()
                    .ru_model()
                    .compute_create_ru(request_body.len(), num_props)
            } else {
                store
                    .config()
                    .ru_model()
                    .compute_replace_or_delete_ru(request_body.len(), num_props)
            };

            // Throttle debit only after the create-vs-replace decision is
            // locked in, so the reported RU charge matches the
            // bucket debit even when the operation is rejected with 429.
            if let Some(response) = check_throttle(
                partition,
                charge,
                store.config().throttling_enabled(),
                start,
            ) {
                return Err(response);
            }

            let lsn = partition.advance_lsn();
            partition.advance_local_lsn();
            let ts = current_timestamp();
            let etag = new_etag();

            inject_system_properties(&rid, &self_link, &etag, ts, &mut body);
            // See create handler for rationale — cache wire size.
            let body_size_bytes = request_body.len();
            let new_doc = StoredDocument {
                body: body.clone(),
                id: doc_id.clone(),
                rid,
                etag: etag.clone(),
                ts,
                self_link,
                lsn,
                epk: epk.clone(),
                body_size_bytes,
                source_region: region_name.to_string(),
            };
            logical.insert(doc_id.clone(), new_doc.clone());
            (new_doc, status, charge)
        };

        let region_id = store.config().region_id_for(region_name);
        let token = session_token_for(
            partition,
            region_id,
            incoming_session_for(parsed, partition.id).as_ref(),
        );
        let headers = Some(PointResponseHeaders::from_partition(
            partition,
            store.next_transport_request_id(),
        ));
        Ok((new_doc, status, token, charge, body, headers))
    });

    match result {
        Some(Ok((doc, status, token, charge, response_body, headers))) => {
            store.replicate(region_name, db_id, coll_id, &doc, false);

            let builder = if parsed.content_response_on_write {
                success_response_with_format(
                    status,
                    &response_body,
                    parsed.binary_response,
                    charge,
                    &token,
                    start,
                )
                .with_etag(&doc.etag)
                .with_lsn(doc.lsn)
            } else {
                ResponseBuilder::new(status, start)
                    .with_request_charge(charge)
                    .with_session_token(&token)
                    .with_etag(&doc.etag)
                    .with_lsn(doc.lsn)
            };

            decorate_point_response(builder, headers, Some(doc.lsn)).build()
        }
        Some(Err(response)) => response,
        None => container_not_found(db_id, coll_id, start),
    }
}

async fn handle_delete_by_partition_key(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    start: Instant,
) -> AsyncRawResponse {
    #[cfg(feature = "unstable_dtx")]
    let write_lock = store.document_write_lock();
    #[cfg(feature = "unstable_dtx")]
    let _write_guard = write_lock.lock().await;
    let replication_barrier = store.replication_barrier();
    let _replication_guard = replication_barrier.write().await;
    let mut reservation = store.replication_batch_reservation(region_name);

    if let Some(response) = replication_back_pressure_response(store, region_name, start) {
        return response;
    }
    let Some(region) = store.region(region_name) else {
        return not_found_region(start);
    };
    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let coll_id = parsed.coll_id.as_deref().unwrap_or("");
    let result = region.with_container(db_id, coll_id, |state| {
        let (components, epk) =
            resolve_partition_key(parsed, &serde_json::Value::Null, &state.metadata)
                .map_err(|error| bad_partition_key_response(error, start))?;
        if components.len() != state.metadata.partition_key.paths().len() {
            return Err(invalid_input_response(
                "deleting by partition key requires a complete logical partition key",
                start,
            ));
        }
        let Some(partition) = state.find_partition(&epk) else {
            return Err(invalid_input_response(
                "no partition found for partition key",
                start,
            ));
        };
        if let Some(response) = check_partition_lock(partition, start) {
            return Err(response);
        }
        let tombstones;
        let charge;
        {
            let mut documents = partition.documents.write().unwrap();
            let deletion_charge = documents.get(&epk).map_or(0.0, |logical| {
                logical
                    .values()
                    .map(|document| {
                        store.config().ru_model().compute_replace_or_delete_ru(
                            document.body_size_bytes,
                            RequestUnitChargingModel::count_properties(&document.body),
                        )
                    })
                    .sum()
            });
            reservation
                .try_reserve(documents.get(&epk).map_or(0, |logical| logical.len()))
                .map_err(|target| replication_capacity_response(&target, 100, start))?;
            charge = 1.0;
            if let Some(response) = check_throttle(
                partition,
                charge,
                store.config().throttling_enabled(),
                start,
            ) {
                return Err(response);
            }
            // Remove one logical partition atomically; later writes aren't in scope.
            tombstones = documents
                .remove(&epk)
                .unwrap_or_default()
                .into_values()
                .map(|mut document| {
                    document.body = serde_json::Value::Null;
                    document.body_size_bytes = 0;
                    document.lsn = partition.advance_lsn();
                    partition.advance_local_lsn();
                    document.ts = current_timestamp();
                    document.source_region = region_name.to_owned();
                    document
                })
                .collect::<Vec<_>>();
            if store.config().throttling_enabled() {
                if let Some(tracker) = &partition.throughput_tracker {
                    tracker.queue_background_charge(deletion_charge);
                }
            }
        }
        let token = session_token_for(
            partition,
            store.config().region_id_for(region_name),
            incoming_session_for(parsed, partition.id).as_ref(),
        );
        let headers =
            PointResponseHeaders::from_partition(partition, store.next_transport_request_id());
        Ok((tombstones, token, charge, headers))
    });
    match result {
        Some(Ok((tombstones, token, charge, headers))) => {
            for tombstone in tombstones {
                store.replicate_reserved_delete(
                    region_name,
                    db_id,
                    coll_id,
                    &tombstone,
                    &mut reservation,
                );
            }
            decorate_point_response(
                ResponseBuilder::new(StatusCode::Ok, start)
                    .with_request_charge(charge)
                    .with_session_token(&token),
                Some(headers),
                None,
            )
            .build()
        }
        Some(Err(response)) => response,
        None => container_not_found(db_id, coll_id, start),
    }
}

async fn handle_delete(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    start: Instant,
) -> AsyncRawResponse {
    #[cfg(feature = "unstable_dtx")]
    let write_lock = store.document_write_lock();
    #[cfg(feature = "unstable_dtx")]
    let _write_guard = write_lock.lock().await;
    let replication_barrier = store.replication_barrier();
    let _replication_guard = replication_barrier.read().await;

    handle_delete_locked(store, region_name, parsed, start).await
}

async fn handle_delete_locked(
    store: &Arc<EmulatorStore>,
    region_name: &str,
    parsed: &ParsedRequest,
    start: Instant,
) -> AsyncRawResponse {
    let db_id = parsed.db_id.as_deref().unwrap_or("");
    let coll_id = parsed.coll_id.as_deref().unwrap_or("");
    let doc_id = parsed.doc_id.as_deref().unwrap_or("");

    if let Some(resp) = replication_back_pressure_response(store, region_name, start) {
        return resp;
    }

    let region_ref = match store.region(region_name) {
        Some(r) => r,
        None => return not_found_region(start),
    };

    let result = region_ref.with_container(db_id, coll_id, |state| {
        let empty_body = serde_json::Value::Null;
        let (_, epk) = match resolve_partition_key(parsed, &empty_body, &state.metadata) {
            Ok(v) => v,
            Err(e) => return Err(bad_partition_key_response(e, start)),
        };

        let partition = match state.find_partition(&epk) {
            Some(p) => p,
            None => {
                return Err(error_response(
                    StatusCode::InternalServerError,
                    None,
                    "InternalError",
                    "No partition found for EPK",
                    1.0,
                    "",
                    start,
                )
                .build());
            }
        };

        // Check partition lock (split/merge in progress)
        if let Some(response) = check_partition_lock(partition, start) {
            return Err(response);
        }

        let region_id = store.config().region_id_for(region_name);
        let token = session_token_for(partition, region_id, incoming_session_for(parsed, partition.id).as_ref());

        // Look up the existing doc under a *read* lock; only escalate to
        // a write lock at commit time so throttled / precondition-failed
        // requests do not serialize other writers/readers.
        let existing = {
            let docs = partition.documents.read().unwrap();
            match docs.get(&epk).and_then(|l| l.get(doc_id)).cloned() {
                Some(e) => e,
                None => {
                    return Err(error_response(
                        StatusCode::NotFound,
                        None,
                        "NotFound",
                        &format!(
                            "Entity with the specified id does not exist in the system. ResourceId: {}",
                            doc_id
                        ),
                        0.0,
                        &token,
                        start,
                    )
                    .build());
                }
            }
        };

        // If-Match precondition
        if let Some(if_match) = &parsed.if_match {
            if *if_match != existing.etag {
                return Err(error_response(
                    StatusCode::PreconditionFailed,
                    None,
                    "PreconditionFailed",
                    "One of the specified pre-condition is not met.",
                    1.0,
                    &token,
                    start,
                )
                .build());
            }
        }

        // Compute RU charge eagerly. Throttle debit is deferred to the
        // post-precondition write-lock window so a 429 only fires when the
        // operation would otherwise have committed.
        let num_props = RequestUnitChargingModel::count_properties(&existing.body);
        let body_size = existing.body_size_bytes;
        let charge = store
            .config()
            .ru_model()
            .compute_replace_or_delete_ru(body_size, num_props);

        let tombstone = {
            let mut docs = partition.documents.write().unwrap();
            let logical = match docs.get_mut(&epk) {
                Some(logical) => logical,
                None => {
                    return Err(error_response(
                        StatusCode::NotFound,
                        None,
                        "NotFound",
                        &format!(
                            "Entity with the specified id does not exist in the system. ResourceId: {}",
                            doc_id
                        ),
                        0.0,
                        &token,
                        start,
                    )
                    .build());
                }
            };
            let current = match logical.get(doc_id).cloned() {
                Some(current) => current,
                None => {
                    return Err(error_response(
                        StatusCode::NotFound,
                        None,
                        "NotFound",
                        &format!(
                            "Entity with the specified id does not exist in the system. ResourceId: {}",
                            doc_id
                        ),
                        0.0,
                        &token,
                        start,
                    )
                    .build());
                }
            };
            if let Some(if_match) = &parsed.if_match {
                if *if_match != current.etag {
                    return Err(error_response(
                        StatusCode::PreconditionFailed,
                        None,
                        "PreconditionFailed",
                        "One of the specified pre-condition is not met.",
                        1.0,
                        &token,
                        start,
                    )
                    .build());
                }
            }

            // Debit the throttle bucket only after preconditions pass under
            // the write lock.
            if let Some(response) = check_throttle(
                partition,
                charge,
                store.config().throttling_enabled(),
                start,
            ) {
                return Err(response);
            }

            let lsn = partition.advance_lsn();
            partition.advance_local_lsn();
            logical.remove(doc_id);

            StoredDocument {
                body: serde_json::Value::Null,
                id: doc_id.to_string(),
                rid: current.rid,
                etag: current.etag,
                ts: current_timestamp(),
                self_link: current.self_link,
                lsn,
                epk: current.epk,
                body_size_bytes: 0,
                source_region: region_name.to_string(),
            }
        };

        // Recompute the session token after the delete committed so the success
        // response reflects the advanced LSN. The earlier `token` is computed
        // before `advance_lsn` and is only correct for the error paths above
        // (which do not advance the partition), mirroring how handle_create and
        // handle_upsert compute the token post-commit.
        let token = session_token_for(
            partition,
            region_id,
            incoming_session_for(parsed, partition.id).as_ref(),
        );
        let headers = Some(PointResponseHeaders::from_partition(
            partition,
            store.next_transport_request_id(),
        ));

        Ok((tombstone, token, charge, headers))
    });

    match result {
        Some(Ok((tombstone, token, charge, headers))) => {
            store.replicate(region_name, db_id, coll_id, &tombstone, true);

            let builder = ResponseBuilder::new(StatusCode::NoContent, start)
                .with_request_charge(charge)
                .with_session_token(&token)
                .with_lsn(tombstone.lsn);
            decorate_point_response(builder, headers, None).build()
        }
        Some(Err(response)) => response,
        None => container_not_found(db_id, coll_id, start),
    }
}

// --- Helper Responses ---

fn write_forbidden_response(start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::Forbidden,
        Some(3),
        "Forbidden",
        "Write operations are not allowed on this region.",
        0.0,
        "",
        start,
    )
    .build()
}

/// Response for a request routed to a region that is no longer part of the
/// account.
///
/// Shape verified against the live service: removing a region makes its regional
/// endpoint return `403 Forbidden` with `x-ms-substatus: 1008`, a
/// `"Database Account {id} does not exist"` message, the account id, and
/// **empty** location lists.
pub(crate) fn database_account_not_found_response(
    account_id: &str,
    start: Instant,
) -> AsyncRawResponse {
    let body = serde_json::json!({
        "code": "Forbidden",
        "message": format!("Database Account {account_id} does not exist"),
        "writableLocations": [],
        "readableLocations": [],
        "id": account_id,
    });

    ResponseBuilder::new(StatusCode::Forbidden, start)
        .with_request_charge(0.0)
        .with_session_token("")
        .with_json_body(&body)
        .with_substatus(1008)
        .build()
}

fn bad_request_path_response(path: &str, start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::BadRequest,
        None,
        "BadRequest",
        &format!("Invalid request path: {}", path),
        0.0,
        "",
        start,
    )
    .build()
}

fn invalid_input_response(message: &str, start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::BadRequest,
        None,
        "BadRequest",
        &format!("One of the input values is invalid. {message}"),
        0.0,
        "",
        start,
    )
    .build()
}

fn unsupported_response(operation: &str, start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::NotImplemented,
        None,
        "NotImplemented",
        &format!(
            "Operation '{}' is not supported by the in-memory emulator.",
            operation
        ),
        0.0,
        "",
        start,
    )
    .build()
}

fn not_found_region(start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::NotFound,
        None,
        "NotFound",
        "Region not found",
        0.0,
        "",
        start,
    )
    .build()
}

fn container_not_found(db_id: &str, coll_id: &str, start: Instant) -> AsyncRawResponse {
    error_response(
        StatusCode::NotFound,
        None,
        "NotFound",
        &format!("Container '{}/{}' does not exist", db_id, coll_id),
        0.0,
        "",
        start,
    )
    .build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::in_memory_emulator::{
        config::{VirtualAccountConfig, VirtualRegion},
        dispatch::parse_request,
        response::headers::ETAG,
    };
    use azure_core::http::{Method, Request};
    use url::Url;

    #[tokio::test]
    async fn delete_by_partition_key_validates_request_and_accepts_empty_partition(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let endpoint = Url::parse("https://east.local")?;
        let store = Arc::new(EmulatorStore::new(VirtualAccountConfig::new(vec![
            VirtualRegion::new("East", endpoint.clone()),
            VirtualRegion::new("West", Url::parse("https://west.local")?),
        ])?));
        store.create_database("db");
        store.create_container("db", "coll", ("/tenant", "/user").into());
        for (region, container, key, status) in [
            ("East", "coll", None, StatusCode::BadRequest),
            ("East", "coll", Some("not-json"), StatusCode::BadRequest),
            ("East", "coll", Some("[\"tenant\"]"), StatusCode::BadRequest),
            (
                "East",
                "coll",
                Some("[\"tenant\",\"user\",\"extra\"]"),
                StatusCode::BadRequest,
            ),
            (
                "East",
                "missing",
                Some("[\"tenant\",\"user\"]"),
                StatusCode::NotFound,
            ),
            (
                "West",
                "coll",
                Some("[\"tenant\",\"user\"]"),
                StatusCode::Forbidden,
            ),
            (
                "East",
                "coll",
                Some("[\"tenant\",\"user\"]"),
                StatusCode::Ok,
            ),
        ] {
            let mut request = Request::new(
                endpoint.join(&format!(
                    "/dbs/db/colls/{container}/operations/partitionkeydelete"
                ))?,
                Method::Post,
            );
            if let Some(key) = key {
                request.insert_header("x-ms-documentdb-partitionkey", key);
            }
            let response = handle_operation(
                &store,
                region,
                &parse_request(&request),
                request.headers(),
                &[],
            )
            .await
            .try_into_raw_response()
            .await?;
            assert_eq!(
                response.status(),
                status,
                "region={region}, container={container}, key={key:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn document_feed_rejects_malformed_epk_headers() -> Result<(), Box<dyn std::error::Error>> {
        let endpoint = Url::parse("https://east.local")?;
        let store = EmulatorStore::new(VirtualAccountConfig::new(vec![VirtualRegion::new(
            "East",
            endpoint.clone(),
        )])?);
        store.create_database("db");
        store.create_container("db", "coll", "/pk".into());

        for header in ["x-ms-start-epk", "x-ms-end-epk"] {
            for value in ["0", "00zz", "é"] {
                let mut request =
                    Request::new(endpoint.join("/dbs/db/colls/coll/docs")?, Method::Get);
                request.insert_header("x-ms-read-key-type", "EffectivePartitionKeyRange");
                request.insert_header(header, value);
                let result = collect_item_documents(
                    &store,
                    "East",
                    &parse_request(&request),
                    Instant::now(),
                );
                assert!(
                    matches!(result, Err(response) if response.status() == StatusCode::BadRequest)
                );
            }
        }

        let mut request = Request::new(endpoint.join("/dbs/db/colls/coll/docs")?, Method::Get);
        request.insert_header("x-ms-read-key-type", "EffectivePartitionKeyRange");
        request.insert_header("x-ms-start-epk", "");
        request.insert_header("x-ms-end-epk", "ff");
        assert!(
            collect_item_documents(&store, "East", &parse_request(&request), Instant::now(),)
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn session_consistency_activation_matches_strategy_and_account_default() {
        for strategy in [None, Some(ReadConsistencyStrategy::Default)] {
            assert!(session_consistency_active(strategy, true));
            assert!(!session_consistency_active(strategy, false));
        }
        assert!(session_consistency_active(
            Some(ReadConsistencyStrategy::Session),
            false
        ));
        for strategy in [
            ReadConsistencyStrategy::Eventual,
            ReadConsistencyStrategy::LatestCommitted,
            ReadConsistencyStrategy::GlobalStrong,
        ] {
            assert!(!session_consistency_active(Some(strategy), true));
            assert!(!session_consistency_active(Some(strategy), false));
        }
    }

    #[test]
    fn synthesize_rewrite_replaces_trailing_offset_limit() {
        let rewritten =
            synthesize_offset_limit_rewritten_query("SELECT * FROM c OFFSET 5 LIMIT 10", 5, 10)
                .unwrap();
        assert_eq!(rewritten, "SELECT * FROM c OFFSET 0 LIMIT 15");
    }

    #[test]
    fn synthesize_rewrite_ignores_property_named_offset() {
        assert!(synthesize_offset_limit_rewritten_query("SELECT c.offset FROM c", 0, 3).is_none());
        assert_eq!(
            synthesize_offset_limit_rewritten_query(
                "SELECT c.offset FROM c OFFSET 1 LIMIT 2",
                1,
                2
            )
            .as_deref(),
            Some("SELECT c.offset FROM c OFFSET 0 LIMIT 3")
        );
    }

    #[test]
    fn synthesize_rewrite_targets_outer_offset_not_nested_subquery() {
        // The SELECT list contains a subquery with its own OFFSET/LIMIT. Only the
        // outer trailing clause (at bracket depth zero) must be rewritten; the
        // nested subquery's OFFSET/LIMIT must survive verbatim.
        let query = "SELECT (SELECT VALUE x FROM x OFFSET 1 LIMIT 2) AS s FROM c OFFSET 5 LIMIT 10";
        let rewritten = synthesize_offset_limit_rewritten_query(query, 5, 10).unwrap();
        assert_eq!(
            rewritten,
            "SELECT (SELECT VALUE x FROM x OFFSET 1 LIMIT 2) AS s FROM c OFFSET 0 LIMIT 15"
        );
    }

    #[test]
    fn pkrange_page_token_round_trips_offset_and_etag() {
        let token = pkrange_page_token(1_000, "\"etag/with/slashes\"");

        assert_eq!(
            parse_pkrange_page_token(&token, "\"etag/with/slashes\""),
            Some(1_000)
        );
        assert_eq!(parse_pkrange_page_token(&token, "\"other-etag\""), None);
    }

    #[test]
    fn order_by_rewrite_strips_offset_limit_window() {
        // The per-partition envelope must carry only `ORDER BY <exprs>`; the
        // OFFSET/LIMIT window is applied globally by the client's SkipTake.
        let rewritten = synthesize_order_by_rewritten_query(
            "SELECT * FROM c ORDER BY c.rank ASC OFFSET 2 LIMIT 3",
            &["c.rank".to_owned()],
        )
        .unwrap();
        assert!(
            !rewritten.to_ascii_uppercase().contains("OFFSET"),
            "envelope must not push OFFSET/LIMIT per partition: {rewritten}"
        );
        assert!(rewritten.ends_with("ORDER BY c.rank ASC"));
    }

    #[test]
    fn order_by_rewrite_strips_leading_top() {
        // `SELECT TOP n` combined with ORDER BY: TOP is applied globally by the
        // client, so the envelope drops it and keeps the projection.
        let star = synthesize_order_by_rewritten_query(
            "SELECT TOP 3 * FROM c ORDER BY c.rank",
            &["c.rank".to_owned()],
        )
        .unwrap();
        assert!(star.contains(r#""payload": c"#));
        assert!(!star.to_ascii_uppercase().contains(" TOP "));

        let value = synthesize_order_by_rewritten_query(
            "SELECT TOP 5 VALUE c.id FROM c ORDER BY c.rank",
            &["c.rank".to_owned()],
        )
        .unwrap();
        assert!(value.contains(r#""payload": c.id"#));
    }

    #[test]
    fn order_by_rewrite_preserves_supported_projection_shapes() {
        let select_star = synthesize_order_by_rewritten_query(
            "SELECT * FROM c ORDER BY c.rank",
            &["c.rank".to_owned()],
        )
        .unwrap();
        assert!(select_star.contains(r#""payload": c"#));

        let select_value = synthesize_order_by_rewritten_query(
            "SELECT VALUE c.id FROM c ORDER BY c.rank",
            &["c.rank".to_owned()],
        )
        .unwrap();
        assert!(select_value.contains(r#""payload": c.id"#));

        let join_value = synthesize_order_by_rewritten_query(
            "SELECT VALUE t FROM c JOIN t IN c.tags ORDER BY c.rank",
            &["c.rank".to_owned()],
        )
        .unwrap();
        assert!(join_value.contains(r#""payload": t"#));
    }

    #[test]
    fn order_by_rewrite_builds_select_list_payload() {
        let rewritten = synthesize_order_by_rewritten_query(
            "SELECT c.id FROM c ORDER BY c.rank",
            &["c.rank".to_owned()],
        )
        .unwrap();
        assert!(rewritten.contains(r#""payload": {"id": c.id}"#));
    }

    #[test]
    fn order_by_rewrite_ignores_order_property_identifier() {
        let rewritten = synthesize_order_by_rewritten_query(
            "SELECT * FROM c WHERE c.order > 0 ORDER BY c.rank",
            &["c.rank".to_owned()],
        )
        .unwrap();

        assert!(rewritten
            .contains("WHERE (c.order > 0) AND {documentdb-formattableorderbyquery-filter}"));
        assert!(rewritten.ends_with("ORDER BY c.rank"));
    }

    #[test]
    fn order_by_rewrite_uses_outer_clauses_around_scalar_subquery() {
        let rewritten = synthesize_order_by_rewritten_query(
            "SELECT VALUE (SELECT VALUE t FROM t IN c.tags) FROM c ORDER BY c.rank",
            &["c.rank".to_owned()],
        )
        .unwrap();
        assert!(rewritten.contains(r#""payload": (SELECT VALUE t FROM t IN c.tags)} FROM c WHERE"#));
        assert!(rewritten.ends_with("ORDER BY c.rank"));
    }

    fn document_item(epk: &str, id: &str) -> crate::error::Result<DocumentFeedItem> {
        document_item_with_lsn(epk, id, 0)
    }

    fn document_item_with_lsn(
        epk: &str,
        id: &str,
        lsn: u64,
    ) -> crate::error::Result<DocumentFeedItem> {
        Ok(DocumentFeedItem {
            body: serde_json::json!({ "id": id }),
            cursor: DocumentFeedCursor {
                epk: Epk::try_from(epk)?,
                id: id.to_owned(),
            },
            lsn,
        })
    }

    fn ids(values: &[serde_json::Value]) -> Vec<&str> {
        values
            .iter()
            .map(|value| value["id"].as_str().expect("test document has id"))
            .collect()
    }

    #[test]
    fn item_size_uses_json_representation_independent_of_request_encoding() {
        let document = serde_json::json!({
            "id": "escape-heavy",
            "pk": "A",
            "value": "\"".repeat((MAX_ITEM_PAYLOAD_BYTES / 2) + 1),
        });
        let text = serde_json::to_vec(&document).unwrap();
        let binary = crate::binary_json::encode(&document);

        assert!(text.len() > MAX_ITEM_PAYLOAD_BYTES);
        assert!(binary.len() <= MAX_REQUEST_PAYLOAD_BYTES);
        assert!(user_document_size(&document) > MAX_ITEM_PAYLOAD_BYTES);
    }

    #[tokio::test]
    async fn change_feed_resume_skips_consumed_prefix() -> crate::error::Result<()> {
        let items: Vec<_> = (1..=5)
            .map(|lsn| document_item_with_lsn("01", &format!("item-{lsn}"), lsn))
            .collect::<crate::error::Result<_>>()?;
        let first = success_change_feed_response(
            "rid",
            items.clone(),
            Some(2),
            None,
            FeedResponseHeaders::none(),
            Instant::now(),
        )
        .try_into_raw_response()
        .await
        .unwrap();
        let checkpoint = first
            .headers()
            .get_optional_str(&ETAG)
            .expect("change feed page must return an ETag")
            .to_owned();

        let second = success_change_feed_response(
            "rid",
            items,
            Some(2),
            Some(&checkpoint),
            FeedResponseHeaders::none(),
            Instant::now(),
        )
        .try_into_raw_response()
        .await
        .unwrap();
        let body: serde_json::Value = serde_json::from_slice(second.body().as_ref()).unwrap();
        assert_eq!(
            ids(body["Documents"].as_array().unwrap()),
            ["item-3", "item-4"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn change_feed_empty_resume_preserves_checkpoint() -> crate::error::Result<()> {
        let item = document_item_with_lsn("01", "item-1", 1)?;
        let checkpoint = change_feed_cursor_token(&item);
        let headers = FeedResponseHeaders {
            session_token: String::new(),
            lsn: None,
            partition_key_range_id: Some(7),
            internal_partition_id: Some("partition-rid".to_owned()),
        };
        let response = success_change_feed_response(
            "rid",
            vec![item],
            Some(2),
            Some(&checkpoint),
            headers,
            Instant::now(),
        )
        .try_into_raw_response()
        .await
        .unwrap();

        assert_eq!(response.status(), StatusCode::NotModified);
        assert_eq!(
            response.headers().get_optional_str(&ETAG),
            Some(checkpoint.as_str())
        );
        assert_eq!(
            response.headers().get_optional_str(&PARTITION_KEY_RANGE_ID),
            Some("7")
        );
        assert_eq!(
            response.headers().get_optional_str(&INTERNAL_PARTITION_ID),
            Some("partition-rid")
        );
        Ok(())
    }

    #[tokio::test]
    async fn change_feed_now_checkpoints_at_highest_lsn() -> crate::error::Result<()> {
        let items = vec![
            document_item_with_lsn("01", "item-1", 1)?,
            document_item_with_lsn("01", "item-2", 2)?,
        ];
        let response = success_change_feed_response(
            "rid",
            items,
            Some(2),
            Some("*"),
            FeedResponseHeaders::none(),
            Instant::now(),
        )
        .try_into_raw_response()
        .await
        .unwrap();
        let checkpoint = response
            .headers()
            .get_optional_str(&ETAG)
            .expect("Now must produce a resumable checkpoint");
        let cursor = parse_change_feed_cursor(checkpoint, Instant::now()).unwrap();

        assert_eq!(response.status(), StatusCode::NotModified);
        assert_eq!(cursor.lsn, 2);
        assert_eq!(cursor.cursor.id, "item-2");
        Ok(())
    }

    #[test]
    fn change_feed_cursor_rejects_foreign_token_kind() {
        let token = serde_json::json!({
            "kind": "query_cursor_v1",
            "lsn": 1,
            "epk": "01",
            "id": "item-1"
        })
        .to_string();

        assert!(parse_change_feed_cursor(&token, Instant::now()).is_err());
    }

    #[test]
    fn change_feed_cursor_rejects_malformed_epk_hex() {
        for epk in ["0", "00zz", "é"] {
            let token = serde_json::json!({
                "kind": CHANGE_FEED_CURSOR_TOKEN_KIND,
                "lsn": 1,
                "epk": epk,
                "id": "item-1"
            })
            .to_string();
            assert!(matches!(
                parse_change_feed_cursor(&token, Instant::now()),
                Err(response) if response.status() == StatusCode::BadRequest
            ));
        }
    }

    #[test]
    fn document_and_change_feed_cursors_preserve_valid_epk_encodings(
    ) -> Result<(), AsyncRawResponse> {
        for epk in [
            "",
            "FF",
            "ff",
            "aB",
            "010000",
            "0123456789abcdef0123456789abcdef01ab",
        ] {
            let document_token = serde_json::json!({
                "kind": DOCUMENT_FEED_CURSOR_TOKEN_KIND,
                "epk": epk,
                "id": "item-1",
            })
            .to_string();
            let document_cursor = DocumentFeedCursor::parse(&document_token, Instant::now())?;
            assert_eq!(document_cursor.epk.to_hex(), epk.to_ascii_uppercase());

            let change_token = serde_json::json!({
                "kind": CHANGE_FEED_CURSOR_TOKEN_KIND,
                "lsn": 1,
                "epk": epk,
                "id": "item-1",
            })
            .to_string();
            let change_cursor = parse_change_feed_cursor(&change_token, Instant::now())?;
            assert_eq!(change_cursor.cursor.epk.to_hex(), epk.to_ascii_uppercase());
        }
        Ok(())
    }

    #[test]
    fn unique_key_numbers_follow_service_double_equivalence() {
        assert!(unique_key_values_equal(
            &serde_json::json!(1),
            &serde_json::json!(1.0)
        ));
        assert!(unique_key_values_equal(
            &serde_json::json!(9_007_199_254_740_992_u64),
            &serde_json::json!(9_007_199_254_740_993_u64)
        ));
    }

    #[test]
    fn document_feed_cursor_skips_already_returned_low_child_prefix_after_split(
    ) -> crate::error::Result<()> {
        let start = Instant::now();
        let parent = vec![
            document_item("01", "hash-a-0")?,
            document_item("02", "hash-a-1")?,
            document_item("80", "hash-e-0")?,
        ];
        let (_page, continuation) =
            paginate_document_feed_items(parent, Some(1), None, start).unwrap();

        let low_child = vec![
            document_item("01", "hash-a-0")?,
            document_item("02", "hash-a-1")?,
        ];
        let (page, next) =
            paginate_document_feed_items(low_child, Some(10), continuation.as_deref(), start)
                .unwrap();

        assert_eq!(ids(&page), vec!["hash-a-1"]);
        assert!(next.is_none());
        Ok(())
    }

    #[test]
    fn document_feed_cursor_does_not_skip_high_child_after_split() -> crate::error::Result<()> {
        let start = Instant::now();
        let parent = vec![
            document_item("01", "hash-a-0")?,
            document_item("02", "hash-a-1")?,
            document_item("80", "hash-e-0")?,
        ];
        let (_page, continuation) =
            paginate_document_feed_items(parent, Some(1), None, start).unwrap();

        let high_child = vec![document_item("80", "hash-e-0")?];
        let (page, next) =
            paginate_document_feed_items(high_child, Some(10), continuation.as_deref(), start)
                .unwrap();

        assert_eq!(ids(&page), vec!["hash-e-0"]);
        assert!(next.is_none());
        Ok(())
    }

    fn ranked_item(epk: &str, id: &str, rank: i64) -> crate::error::Result<DocumentFeedItem> {
        let mut item = document_item(epk, id)?;
        item.body = serde_json::json!({ "id": id, "rank": rank });
        Ok(item)
    }

    fn order_by_page(
        sql: &str,
        documents: &[DocumentFeedItem],
        max_item_count: i32,
        continuation: Option<&str>,
    ) -> (Vec<serde_json::Value>, Option<String>) {
        let program = crate::query::parse(sql).unwrap();
        let items = query_order_by_feed_items(&program.query, &[], documents)
            .unwrap()
            .expect("plain ORDER BY uses cursor continuations");
        paginate_order_by_items(
            items,
            program.query.order_by.as_ref().unwrap(),
            Some(max_item_count),
            continuation,
            Instant::now(),
        )
        .unwrap()
    }

    /// A parent partition's ORDER BY continuation, forwarded to every
    /// post-split child, must resume each child after exactly the rows the
    /// parent already returned. An offset continuation would instead skip the
    /// first N rows of *each* child.
    #[test]
    fn order_by_cursor_survives_split_without_loss_or_duplicates() -> crate::error::Result<()> {
        for sql in [
            "SELECT * FROM c ORDER BY c.rank",
            "SELECT * FROM c ORDER BY c.rank DESC",
        ] {
            let low = vec![
                ranked_item("01", "a", 1)?,
                ranked_item("02", "b", 2)?,
                ranked_item("03", "c", 2)?,
                ranked_item("04", "d", 5)?,
            ];
            let high = vec![
                ranked_item("81", "e", 1)?,
                ranked_item("82", "f", 2)?,
                ranked_item("83", "g", 3)?,
                ranked_item("84", "h", 4)?,
            ];
            let parent: Vec<_> = low.iter().chain(&high).cloned().collect();

            let (all, _) = order_by_page(sql, &parent, 100, None);
            let (first, continuation) = order_by_page(sql, &parent, 3, None);
            let continuation = continuation.expect("more rows remain");

            let (low_rest, low_next) = order_by_page(sql, &low, 100, Some(&continuation));
            let (high_rest, high_next) = order_by_page(sql, &high, 100, Some(&continuation));
            assert!(low_next.is_none() && high_next.is_none());

            let mut resumed: Vec<_> = ids(&first);
            resumed.extend(ids(&low_rest));
            resumed.extend(ids(&high_rest));
            resumed.sort_unstable();
            let mut expected = ids(&all);
            expected.sort_unstable();
            assert_eq!(resumed, expected, "{sql}");
        }
        Ok(())
    }

    #[test]
    fn order_by_cursor_rejects_document_feed_token() -> crate::error::Result<()> {
        let token = document_item("01", "a")?.cursor.to_token();
        assert!(OrderByCursor::parse(&token, Instant::now()).is_err());
        Ok(())
    }

    #[test]
    fn document_feed_cursor_rejects_malformed_epk_hex() {
        for epk in ["0", "00zz", "é"] {
            let token = serde_json::json!({
                "kind": DOCUMENT_FEED_CURSOR_TOKEN_KIND,
                "epk": epk,
                "id": "item1"
            })
            .to_string();
            assert!(matches!(
                DocumentFeedCursor::parse(&token, Instant::now()),
                Err(response) if response.status() == StatusCode::BadRequest
            ));
        }
    }

    #[test]
    fn document_feed_cursor_pagination_requires_cursor_sorted_items() -> crate::error::Result<()> {
        let start = Instant::now();
        let mut items = vec![
            document_item("80", "hash-e-0")?,
            document_item("01", "hash-a-0")?,
            document_item("02", "hash-a-1")?,
        ];
        items.sort_by(|left, right| left.cursor.cmp(&right.cursor));

        let (page, continuation) =
            paginate_document_feed_items(items, Some(1), None, start).unwrap();

        assert_eq!(ids(&page), vec!["hash-a-0"]);
        assert!(continuation.is_some());
        Ok(())
    }
}
