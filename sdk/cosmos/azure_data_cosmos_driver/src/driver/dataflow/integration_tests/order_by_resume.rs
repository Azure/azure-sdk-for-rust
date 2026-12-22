// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// cspell:ignore repolled

//! Driver-level integration tests for the cross-partition streaming
//! `ORDER BY` pipeline (`StreamingOrderedMerge`).
//!
//! Composes the real planner, merge node, snapshot, and continuation-token
//! layers against the `MockRequestExecutor` / `MockTopologyProvider` from
//! `dataflow::mocks`, mirroring `query_resume.rs`'s pattern for
//! `SequentialDrain`. Each mocked backend page uses the rewritten-envelope
//! shape (`{"_rid": ..., "Documents": [{"_rid", "orderByItems", "payload"}]}`)
//! `StreamingOrderedMerge` expects.

use crate::driver::dataflow::PipelineResponse;
use std::{sync::Arc, time::Duration};

use super::super::{
    mocks::{MockRequestExecutor, MockTopologyProvider},
    order_by::OrderByResumeValue,
    planner::build_streaming_ordered_merge,
    query_plan::{DistinctType, QueryInfo, QueryPlan, QueryRange, SortOrder},
    snapshot::{OrderByRangeToken, ValueBoundary},
    Pipeline, PipelineContext, PipelineNodeState, ResolvedRange,
};
use crate::{
    diagnostics::DiagnosticsContextBuilder,
    models::{
        effective_partition_key::EffectivePartitionKey, query_token_compatibility,
        AccountReference, ActivityId, ContainerProperties, ContainerReference, ContinuationToken,
        CosmosOperation, CosmosResponseHeaders, CosmosStatus, FeedRange, MaxItemCountHint,
        ResolvedToken, SystemProperties,
    },
    options::DiagnosticsOptions,
};

// ── Test fixtures ───────────────────────────────────────────────────────────

fn test_account() -> AccountReference {
    AccountReference::with_account_key(
        url::Url::parse("https://test.documents.azure.com:443/").unwrap(),
        "dGVzdA==",
    )
}

fn test_container_props() -> ContainerProperties {
    use std::borrow::Cow;
    ContainerProperties {
        id: Cow::Owned("coll".into()),
        partition_key: serde_json::from_str(r#"{"paths":["/pk"]}"#).unwrap(),
        vector_embedding_policy: None,
        system_properties: SystemProperties::default(),
    }
}

fn test_container() -> ContainerReference {
    ContainerReference::new(
        test_account(),
        "db",
        "db_rid",
        "coll",
        "coll_rid",
        &test_container_props(),
    )
}

fn order_by_operation() -> Arc<CosmosOperation> {
    Arc::new(
        CosmosOperation::query_items(test_container(), Some(FeedRange::full()))
            .with_body(br#"{"query":"SELECT * FROM c ORDER BY c.rank","parameters":[]}"#.to_vec()),
    )
}

/// Like [`order_by_operation`] but with an explicit `max_item_count`, to
/// force a precise page boundary.
fn order_by_operation_with_page_size(n: u32) -> Arc<CosmosOperation> {
    Arc::new(
        CosmosOperation::query_items(test_container(), Some(FeedRange::full()))
            .with_body(br#"{"query":"SELECT * FROM c ORDER BY c.rank","parameters":[]}"#.to_vec())
            .with_max_item_count(MaxItemCountHint::Limit(
                std::num::NonZeroU32::new(n).unwrap(),
            )),
    )
}

/// A binary-negotiated ORDER BY operation.
fn binary_order_by_operation() -> Arc<CosmosOperation> {
    Arc::new(
        CosmosOperation::query_items(test_container(), Some(FeedRange::full()))
            .with_body(br#"{"query":"SELECT * FROM c ORDER BY c.rank","parameters":[]}"#.to_vec())
            .with_supported_serialization_formats("CosmosBinary"),
    )
}

/// Like [`binary_order_by_operation`] but with an explicit `max_item_count`.
fn binary_order_by_operation_with_page_size(n: u32) -> Arc<CosmosOperation> {
    Arc::new(
        CosmosOperation::query_items(test_container(), Some(FeedRange::full()))
            .with_body(br#"{"query":"SELECT * FROM c ORDER BY c.rank","parameters":[]}"#.to_vec())
            .with_max_item_count(MaxItemCountHint::Limit(
                std::num::NonZeroU32::new(n).unwrap(),
            ))
            .with_supported_serialization_formats("CosmosBinary"),
    )
}

/// A single-ascending-column ORDER BY plan spanning the full container.
fn order_by_plan() -> QueryPlan {
    QueryPlan {
        partitioned_query_execution_info_version: 2,
        query_info: Some(QueryInfo {
            order_by: vec![SortOrder::Ascending],
            order_by_expressions: vec!["c.rank".to_owned()],
            rewritten_query: Some(
                "SELECT c._rid, [{\"item\":c.rank}] AS orderByItems, c AS payload FROM c \
                 WHERE {documentdb-formattableorderbyquery-filter} ORDER BY c.rank ASC"
                    .to_owned(),
            ),
            ..Default::default()
        }),
        query_ranges: vec![QueryRange {
            min: String::new(),
            max: "FF".to_string(),
            is_min_inclusive: true,
            is_max_inclusive: false,
        }],
        hybrid_search_query_info: None,
    }
}

/// Like [`order_by_plan`] but with `c.rank`'s sort `direction` configurable,
/// for DESC-specific coverage (`order_by_plan` stays ASC-only since many
/// existing tests depend on its exact shape).
fn order_by_plan_with_direction(direction: SortOrder) -> QueryPlan {
    let keyword = match direction {
        SortOrder::Ascending => "ASC",
        SortOrder::Descending => "DESC",
    };
    QueryPlan {
        partitioned_query_execution_info_version: 2,
        query_info: Some(QueryInfo {
            order_by: vec![direction],
            order_by_expressions: vec!["c.rank".to_owned()],
            rewritten_query: Some(format!(
                "SELECT c._rid, [{{\"item\":c.rank}}] AS orderByItems, c AS payload FROM c \
                 WHERE {{documentdb-formattableorderbyquery-filter}} ORDER BY c.rank {keyword}"
            )),
            ..Default::default()
        }),
        query_ranges: vec![QueryRange {
            min: String::new(),
            max: "FF".to_string(),
            is_min_inclusive: true,
            is_max_inclusive: false,
        }],
        hybrid_search_query_info: None,
    }
}

/// A realistic, 16-byte-encoded document `_rid` (matching real Cosmos DB's
/// hierarchical RID layout) whose little-endian document-ordinal segment is
/// `doc_id` — exercises `models::resource_id::compare_document_rids`'s
/// numeric decode path, unlike the short synthetic rids used elsewhere in
/// this file (e.g. `"a"`, `"tied-1"`), which take its raw-string fallback.
fn real_rid(doc_id: u64) -> String {
    let mut bytes = [0u8; 16];
    bytes[0..4].copy_from_slice(&[0x0A, 0x0B, 0x0C, 0x0D]);
    bytes[4..8].copy_from_slice(&[0x80, 0x01, 0x02, 0x03]);
    bytes[8..16].copy_from_slice(&doc_id.to_le_bytes());
    crate::models::resource_id::encode_rid(&bytes)
}

/// Maps a short human-readable fixture label (`"c"`, `"tied-1"`, `"docA"`) to
/// a decodable 16-byte Cosmos `_rid` whose document ordinal preserves the
/// label's lexicographic order, so fixtures exercise
/// `compare_document_rids`'s real numeric path instead of its raw-string
/// fallback. Labels must be at most 7 bytes and are packed big-endian into
/// the ordinal segment below its most significant byte, which real Cosmos
/// reserves for the child-resource type nibble. Already-encoded RIDs (e.g.
/// from [`real_rid`]) pass through unchanged so the two helpers compose.
fn label_rid(label: &str) -> String {
    if crate::models::resource_id::document_ordinal(label).is_some() {
        return label.to_owned();
    }
    let label_bytes = label.as_bytes();
    assert!(
        label_bytes.len() <= 7,
        "fixture rid label `{label}` exceeds the 7 bytes that fit in a document ordinal"
    );
    let mut ordinal = [0u8; 8];
    ordinal[1..1 + label_bytes.len()].copy_from_slice(label_bytes);
    real_rid(u64::from_be_bytes(ordinal))
}

fn resolved(min: &str, max: &str, pk_range_id: &str) -> crate::error::Result<ResolvedRange> {
    Ok(ResolvedRange {
        partition_key_range_id: pk_range_id.to_string(),
        parents: Vec::new(),
        range: FeedRange::new(
            EffectivePartitionKey::try_from(min)?,
            EffectivePartitionKey::try_from(max)?,
        )?,
    })
}

/// Builds a rewritten-envelope page with one row per `(rid, rank)` pair.
fn envelope_page(rows: &[(&str, i64)], continuation: Option<&str>) -> PipelineResponse {
    let documents: Vec<serde_json::Value> = rows
        .iter()
        .map(|(rid, rank)| {
            serde_json::json!({
                "_rid": label_rid(rid),
                "orderByItems": [{"item": rank}],
                "payload": {"id": rid, "rank": rank},
            })
        })
        .collect();
    let body = serde_json::json!({
        "_rid": "",
        "Documents": documents,
        "_count": documents.len(),
    });
    let mut diagnostics = DiagnosticsContextBuilder::new(
        ActivityId::new_uuid(),
        Arc::new(DiagnosticsOptions::default()),
    );
    diagnostics.set_operation_status(azure_core::http::StatusCode::Ok, None);
    let mut headers = CosmosResponseHeaders::new();
    headers.continuation = continuation.map(str::to_owned);
    headers.request_charge = Some(crate::models::RequestCharge::new(1.5));
    PipelineResponse::new(
        serde_json::to_vec(&body).unwrap(),
        headers,
        CosmosStatus::new(azure_core::http::StatusCode::Ok),
        Arc::new(diagnostics.complete()),
    )
}

/// Like [`envelope_page`] but encodes the feed body as Cosmos **binary** JSON,
/// exercising `parse_envelope_page`'s transcode path through the merge.
fn binary_envelope_page(rows: &[(&str, i64)], continuation: Option<&str>) -> PipelineResponse {
    let documents: Vec<serde_json::Value> = rows
        .iter()
        .map(|(rid, rank)| {
            serde_json::json!({
                "_rid": label_rid(rid),
                "orderByItems": [{"item": rank}],
                "payload": {"id": rid, "rank": rank},
            })
        })
        .collect();
    let body = serde_json::json!({
        "_rid": "",
        "Documents": documents,
        "_count": documents.len(),
    });
    let text = serde_json::to_vec(&body).unwrap();
    let binary = crate::binary_json::transcode_to_binary(&text).unwrap();
    assert!(crate::binary_json::is_binary(&binary));
    let mut diagnostics = DiagnosticsContextBuilder::new(
        ActivityId::new_uuid(),
        Arc::new(DiagnosticsOptions::default()),
    );
    diagnostics.set_operation_status(azure_core::http::StatusCode::Ok, None);
    let mut headers = CosmosResponseHeaders::new();
    headers.continuation = continuation.map(str::to_owned);
    headers.request_charge = Some(crate::models::RequestCharge::new(1.5));
    PipelineResponse::new(
        binary,
        headers,
        CosmosStatus::new(azure_core::http::StatusCode::Ok),
        Arc::new(diagnostics.complete()),
    )
}

/// Like [`envelope_page`] but JOIN-shaped: `(rid, rank, id)` rows where
/// several rows may share one `_rid` (a single document expanded by a JOIN)
/// while carrying distinct payload `id`s. Drives the `skip_count` resume path.
fn join_envelope_page(rows: &[(&str, i64, &str)], continuation: Option<&str>) -> PipelineResponse {
    let documents: Vec<serde_json::Value> = rows
        .iter()
        .map(|(rid, rank, id)| {
            serde_json::json!({
                "_rid": label_rid(rid),
                "orderByItems": [{"item": rank}],
                "payload": {"id": id},
            })
        })
        .collect();
    let body = serde_json::json!({
        "_rid": "",
        "Documents": documents,
        "_count": documents.len(),
    });
    let mut diagnostics = DiagnosticsContextBuilder::new(
        ActivityId::new_uuid(),
        Arc::new(DiagnosticsOptions::default()),
    );
    diagnostics.set_operation_status(azure_core::http::StatusCode::Ok, None);
    let mut headers = CosmosResponseHeaders::new();
    headers.continuation = continuation.map(str::to_owned);
    headers.request_charge = Some(crate::models::RequestCharge::new(1.5));
    PipelineResponse::new(
        serde_json::to_vec(&body).unwrap(),
        headers,
        CosmosStatus::new(azure_core::http::StatusCode::Ok),
        Arc::new(diagnostics.complete()),
    )
}

/// Like [`envelope_page`] but with a string sort key per row, for
/// string-boundary resume coverage.
fn string_envelope_page(rows: &[(&str, &str)], continuation: Option<&str>) -> PipelineResponse {
    let documents: Vec<serde_json::Value> = rows
        .iter()
        .map(|(rid, key)| {
            serde_json::json!({
                "_rid": label_rid(rid),
                "orderByItems": [{"item": key}],
                "payload": {"id": rid, "key": key},
            })
        })
        .collect();
    let body = serde_json::json!({
        "_rid": "",
        "Documents": documents,
        "_count": documents.len(),
    });
    let mut diagnostics = DiagnosticsContextBuilder::new(
        ActivityId::new_uuid(),
        Arc::new(DiagnosticsOptions::default()),
    );
    diagnostics.set_operation_status(azure_core::http::StatusCode::Ok, None);
    let mut headers = CosmosResponseHeaders::new();
    headers.continuation = continuation.map(str::to_owned);
    headers.request_charge = Some(crate::models::RequestCharge::new(1.5));
    PipelineResponse::new(
        serde_json::to_vec(&body).unwrap(),
        headers,
        CosmosStatus::new(azure_core::http::StatusCode::Ok),
        Arc::new(diagnostics.complete()),
    )
}

/// Like [`envelope_page`] but with a complex array sort key `[value]` per
/// row, for complex-boundary resume coverage.
fn array_envelope_page(rows: &[(&str, i64)], continuation: Option<&str>) -> PipelineResponse {
    let documents: Vec<serde_json::Value> = rows
        .iter()
        .map(|(rid, value)| {
            serde_json::json!({
                "_rid": label_rid(rid),
                "orderByItems": [{"item": [value]}],
                "payload": {"id": rid},
            })
        })
        .collect();
    let body = serde_json::json!({
        "_rid": "",
        "Documents": documents,
        "_count": documents.len(),
    });
    let mut diagnostics = DiagnosticsContextBuilder::new(
        ActivityId::new_uuid(),
        Arc::new(DiagnosticsOptions::default()),
    );
    diagnostics.set_operation_status(azure_core::http::StatusCode::Ok, None);
    let mut headers = CosmosResponseHeaders::new();
    headers.continuation = continuation.map(str::to_owned);
    headers.request_charge = Some(crate::models::RequestCharge::new(1.5));
    PipelineResponse::new(
        serde_json::to_vec(&body).unwrap(),
        headers,
        CosmosStatus::new(azure_core::http::StatusCode::Ok),
        Arc::new(diagnostics.complete()),
    )
}

/// Extracts every emitted item's `id`, in wire order. The pipeline emits a
/// pre-split `Items` body (one payload per document). A binary-negotiated merge
/// emits binary items, so each is transcoded to text before parsing — mirroring
/// the SDK's per-slice format-agnostic decode.
fn ids_in_page(page: &PipelineResponse) -> Vec<String> {
    assert!(!matches!(
        page.body(),
        crate::driver::dataflow::PipelineBody::Bytes(_)
    ));
    let items: Vec<serde_json::Value> = page.body().clone().into_items().unwrap();
    items
        .iter()
        .map(|item| item["id"].as_str().unwrap().to_owned())
        .collect()
}

/// Whether every item in an emitted page is Cosmos binary JSON. An empty page
/// (no items) is treated as binary-neutral (`true`) so a trailing empty page
/// does not fail a binary-source assertion.
fn page_is_binary(page: &PipelineResponse) -> bool {
    match page.body() {
        crate::driver::dataflow::PipelineBody::Items(items) => {
            items.iter().all(|item| crate::binary_json::is_binary(item))
        }
        crate::driver::dataflow::PipelineBody::NoPayload => true,
        crate::driver::dataflow::PipelineBody::Bytes(b) => crate::binary_json::is_binary(b),
        crate::driver::dataflow::PipelineBody::ContextualItems(items) => items
            .iter()
            .all(|item| crate::binary_json::is_binary(item.source_page())),
    }
}

async fn drain_all(pipeline: &mut Pipeline, executor: &mut MockRequestExecutor) -> Vec<String> {
    let mut ids = Vec::new();
    let mut topology = super::super::mocks::NoopTopologyProvider;
    loop {
        let mut context = PipelineContext::new(executor, Some(&mut topology));
        match pipeline.next_page(&mut context).await.unwrap() {
            Some(response) => ids.extend(ids_in_page(&response)),
            None => break,
        }
    }
    ids
}

/// Like [`drain_all`] but supplies a real topology provider, needed when a
/// split happens during iteration.
async fn drain_all_with_topology(
    pipeline: &mut Pipeline,
    executor: &mut MockRequestExecutor,
    topology: &mut MockTopologyProvider,
) -> Vec<String> {
    let mut ids = Vec::new();
    loop {
        let mut context = PipelineContext::new(executor, Some(topology));
        match pipeline.next_page(&mut context).await.unwrap() {
            Some(response) => ids.extend(ids_in_page(&response)),
            None => break,
        }
    }
    ids
}

async fn drain_one(pipeline: &mut Pipeline, executor: &mut MockRequestExecutor) -> Vec<String> {
    let mut topology = super::super::mocks::NoopTopologyProvider;
    let mut context = PipelineContext::new(executor, Some(&mut topology));
    let response = pipeline
        .next_page(&mut context)
        .await
        .unwrap()
        .expect("expected a page, not drained");
    ids_in_page(&response)
}

fn round_trip_state(state: PipelineNodeState, op: &CosmosOperation) -> PipelineNodeState {
    let token = ContinuationToken::encode(op, &state).expect("encode succeeds");
    assert!(token.as_str().starts_with("c1."));
    assert_eq!(
        query_token_compatibility::read_query(token.as_str(), "coll_rid"),
        state
    );
    let resolved = token.resolve().expect("decode succeeds");
    match resolved {
        ResolvedToken::Client(token_state) => {
            token_state
                .is_valid_for_operation(op)
                .expect("operation compatible");
            token_state.into_root_node_state()
        }
        ResolvedToken::ServerOpaque(_) => panic!("expected ClientV1 token"),
    }
}

// ── Tests ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn ordered_query_has_one_leaf_in_flight() -> crate::error::Result<()> {
    let mut topology = MockTopologyProvider::new(vec![Ok(vec![
        resolved("", "80", "pk-left")?,
        resolved("80", "FF", "pk-right")?,
    ])]);
    let mut pipeline =
        build_streaming_ordered_merge(&order_by_plan(), &mut topology, &order_by_operation(), None)
            .await?;
    super::assert_serial_leaf_requests(
        &mut pipeline,
        [
            envelope_page(&[("a", 1)], None),
            envelope_page(&[("b", 2)], None),
        ],
    )
    .await;
    Ok(())
}

#[tokio::test]
async fn slow_consumer_fetches_only_one_head_page_per_partition() -> crate::error::Result<()> {
    let operation = order_by_operation_with_page_size(1);
    let plan = order_by_plan();
    let mut topology = MockTopologyProvider::new(vec![Ok(vec![
        resolved("", "80", "pk-left")?,
        resolved("80", "FF", "pk-right")?,
    ])]);
    let mut executor = MockRequestExecutor::new(vec![
        Ok(envelope_page(
            &[("left-1", 1), ("left-3", 3), ("left-5", 5)],
            Some("left-next"),
        )),
        Ok(envelope_page(
            &[("right-2", 2), ("right-4", 4), ("right-6", 6)],
            Some("right-next"),
        )),
    ]);
    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &operation, None)
        .await
        .unwrap();

    let first = {
        let mut noop_topology = super::super::mocks::NoopTopologyProvider;
        let mut context = PipelineContext::new(&mut executor, Some(&mut noop_topology));
        pipeline.next_page(&mut context).await.unwrap().unwrap()
    };
    assert_eq!(ids_in_page(&first), vec!["left-1"]);
    assert_eq!(
        executor.continuation_calls.len(),
        2,
        "first output page may fetch one backend page per partition, but no more"
    );

    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        executor.continuation_calls.len(),
        2,
        "a paused consumer must not trigger background prefetch"
    );

    let second = {
        let mut noop_topology = super::super::mocks::NoopTopologyProvider;
        let mut context = PipelineContext::new(&mut executor, Some(&mut noop_topology));
        pipeline.next_page(&mut context).await.unwrap().unwrap()
    };
    assert_eq!(ids_in_page(&second), vec!["right-2"]);
    assert_eq!(
        executor.continuation_calls.len(),
        2,
        "buffered heads must satisfy the next page without another request"
    );

    drop(pipeline);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        executor.continuation_calls.len(),
        2,
        "dropping the stream must not schedule additional requests"
    );
    Ok(())
}

/// Baseline: two partitions each locally sorted ascending by `rank`; the
/// merge must interleave them into one globally sorted stream.
#[tokio::test]
async fn merges_two_partitions_into_global_order() -> crate::error::Result<()> {
    let op = order_by_operation();
    let plan = order_by_plan();

    let mut topology = MockTopologyProvider::new(vec![Ok(vec![
        resolved("", "80", "pk-left")?,
        resolved("80", "FF", "pk-right")?,
    ])]);
    let mut executor = MockRequestExecutor::new(vec![
        Ok(envelope_page(&[("l1", 1), ("l2", 3), ("l3", 5)], None)),
        Ok(envelope_page(&[("r1", 2), ("r2", 4), ("r3", 6)], None)),
    ]);

    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .unwrap();
    let ids = drain_all(&mut pipeline, &mut executor).await;

    assert_eq!(
        ids,
        vec!["l1", "r1", "l2", "r2", "l3", "r3"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        "rows must interleave in ascending rank order across both partitions"
    );
    Ok(())
}

/// Binary-negotiated ORDER BY pages must merge into the same global order as
/// the text path — proof the merge is format-agnostic.
#[tokio::test]
async fn merges_two_binary_partitions_into_global_order() -> crate::error::Result<()> {
    let op = binary_order_by_operation();
    let plan = order_by_plan();

    let mut topology = MockTopologyProvider::new(vec![Ok(vec![
        resolved("", "80", "pk-left")?,
        resolved("80", "FF", "pk-right")?,
    ])]);
    let mut executor = MockRequestExecutor::new(vec![
        Ok(binary_envelope_page(
            &[("l1", 1), ("l2", 3), ("l3", 5)],
            None,
        )),
        Ok(binary_envelope_page(
            &[("r1", 2), ("r2", 4), ("r3", 6)],
            None,
        )),
    ]);

    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .unwrap();
    let ids = drain_all(&mut pipeline, &mut executor).await;

    assert_eq!(
        ids,
        vec!["l1", "r1", "l2", "r2", "l3", "r3"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        "binary ORDER BY pages must interleave in the same global order as text"
    );
    Ok(())
}

fn referenced_views(response: PipelineResponse) -> Vec<crate::driver::dataflow::ItemView> {
    match response.into_body() {
        crate::driver::dataflow::PipelineBody::ContextualItems(items) => items,
        body if body.is_empty() => Vec::new(),
        _ => panic!("reference-backed binary output expected"),
    }
}

#[tokio::test]
async fn referenced_pages_survive_streaming_resume_and_pipeline_drop() -> crate::error::Result<()> {
    let op = binary_order_by_operation_with_page_size(1);
    let plan = order_by_plan();
    let ranges = vec![resolved("", "80", "left")?, resolved("80", "FF", "right")?];
    let left = crate::binary_json::test_support::reference_rows(&[("a", 1), ("c", 3)], "left");
    let right = crate::binary_json::test_support::reference_rows(&[("b", 2), ("d", 4)], "right");
    let mut topology = MockTopologyProvider::new(vec![Ok(ranges.clone())]);
    let mut executor = MockRequestExecutor::new(vec![
        Ok(super::super::mocks::response(&left)),
        Ok(super::super::mocks::response(&right)),
    ]);
    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None).await?;
    let first = {
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));
        pipeline.next_page(&mut context).await?.unwrap()
    };
    let state = round_trip_state(pipeline.snapshot_state()?, &op);
    drop(pipeline);
    let mut topology =
        MockTopologyProvider::new(vec![Ok(ranges.clone()), Ok(ranges.clone()), Ok(ranges)]);
    let mut executor = MockRequestExecutor::new(vec![
        Ok(super::super::mocks::response(&left)),
        Ok(super::super::mocks::response(&right)),
    ]);
    let mut pipeline =
        build_streaming_ordered_merge(&plan, &mut topology, &op, Some(state)).await?;
    let mut retained = referenced_views(first);
    loop {
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));
        let Some(response) = pipeline.next_page(&mut context).await? else {
            break;
        };
        retained.extend(referenced_views(response));
    }
    drop(pipeline);
    drop(left);
    drop(right);
    let actual: Vec<serde_json::Value> = retained
        .iter()
        .map(|item| item.deserialize().unwrap())
        .collect();
    assert_eq!(
        actual,
        vec![
            serde_json::json!({"id":"a","shared":"left"}),
            serde_json::json!({"id":"b","shared":"right"}),
            serde_json::json!({"id":"c","shared":"left"}),
            serde_json::json!({"id":"d","shared":"right"}),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn referenced_pages_preserve_distinct_skip_take_and_split_replacements(
) -> crate::error::Result<()> {
    let op = binary_order_by_operation_with_page_size(1);
    let mut plan = order_by_plan();
    let info = plan.query_info.as_mut().unwrap();
    info.distinct_type = DistinctType::Ordered;
    info.offset = Some(1);
    info.limit = Some(2);
    let initial = crate::binary_json::test_support::reference_rows(&[("a", 1), ("b", 2)], "same");
    let replacement =
        crate::binary_json::test_support::reference_rows(&[("b", 2), ("c", 3)], "same");
    let sibling = crate::binary_json::test_support::reference_rows(&[("d", 4)], "same");
    let mut topology = MockTopologyProvider::new(vec![
        Ok(vec![resolved("", "FF", "parent")?]),
        Ok(vec![
            resolved("", "80", "left")?,
            resolved("80", "FF", "right")?,
        ]),
    ]);
    let mut executor = MockRequestExecutor::new(vec![
        Ok(super::super::mocks::response_with_continuation(
            &initial,
            Some("next"),
        )),
        Err(super::super::mocks::gone_error()),
        Ok(super::super::mocks::response(&replacement)),
        Ok(super::super::mocks::response(&sibling)),
    ]);
    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None).await?;
    let mut retained = Vec::new();
    loop {
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));
        let Some(response) = pipeline.next_page(&mut context).await? else {
            break;
        };
        assert!(page_is_binary(&response));
        retained.extend(referenced_views(response));
    }
    drop(pipeline);
    let actual: Vec<serde_json::Value> = retained
        .iter()
        .map(|item| item.deserialize().unwrap())
        .collect();
    assert_eq!(
        actual,
        vec![
            serde_json::json!({"id":"b","shared":"same"}),
            serde_json::json!({"id":"c","shared":"same"})
        ]
    );
    assert!(retained.iter().all(|item| item.value_range().start > 0));
    Ok(())
}

/// Alternating text and binary backend pages must remain format-agnostic
/// through the complete ordered pipeline. The duplicate `b` straddles the
/// encoding boundary; the global window applies after it is removed.
#[tokio::test]
async fn mixed_backend_formats_flow_through_ordered_distinct_and_skip_take(
) -> crate::error::Result<()> {
    let op = binary_order_by_operation_with_page_size(2);
    let mut plan = order_by_plan();
    {
        let info = plan.query_info.as_mut().unwrap();
        info.distinct_type = DistinctType::Ordered;
        info.offset = Some(1);
        info.limit = Some(3);
    }

    let mut topology = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor = MockRequestExecutor::new(vec![
        Ok(envelope_page(&[("a", 1), ("b", 2)], Some("page-2"))),
        Ok(binary_envelope_page(&[("b", 2), ("c", 3)], Some("page-3"))),
        Ok(envelope_page(&[("d", 4), ("e", 5)], None)),
    ]);

    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .unwrap();
    let mut ids = Vec::new();
    let mut emitted_pages = 0usize;
    let mut noop_topology = super::super::mocks::NoopTopologyProvider;
    loop {
        let mut context = PipelineContext::new(&mut executor, Some(&mut noop_topology));
        match pipeline.next_page(&mut context).await.unwrap() {
            Some(response) => {
                let page_ids = ids_in_page(&response);
                if !page_ids.is_empty() {
                    assert!(
                        page_is_binary(&response),
                        "negotiated binary output must not follow each backend page's format"
                    );
                    emitted_pages += 1;
                }
                ids.extend(page_ids);
            }
            None => break,
        }
    }

    assert_eq!(ids, vec!["b", "c", "d"]);
    assert!(
        emitted_pages >= 2,
        "the window must span output pages for the composition test to be meaningful"
    );
    assert_eq!(
        executor.continuation_calls.len(),
        3,
        "all three alternating backend pages must be consumed"
    );
    Ok(())
}

/// Regression: a binary-negotiated merge must emit binary on every output page,
/// including pages served entirely from buffered rows. With page size 1 and one
/// 3-row backend page, pages 2 and 3 consume no backend response.
#[tokio::test]
async fn binary_merge_keeps_every_page_binary_including_buffer_only_pages(
) -> crate::error::Result<()> {
    let op = binary_order_by_operation_with_page_size(1);
    let plan = order_by_plan();

    let mut topology = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor = MockRequestExecutor::new(vec![Ok(binary_envelope_page(
        &[("a", 1), ("b", 2), ("c", 3)],
        None,
    ))]);

    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .unwrap();

    let mut formats = Vec::new();
    let mut ids = Vec::new();
    let mut noop_topology = super::super::mocks::NoopTopologyProvider;
    loop {
        let mut context = PipelineContext::new(&mut executor, Some(&mut noop_topology));
        match pipeline.next_page(&mut context).await.unwrap() {
            Some(response) => {
                let page_ids = ids_in_page(&response);
                // `page_is_binary` is vacuously true for an empty page.
                if !page_ids.is_empty() {
                    formats.push(page_is_binary(&response));
                }
                ids.extend(page_ids);
            }
            None => break,
        }
    }

    assert_eq!(
        ids,
        vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
        "all rows must still be emitted in order",
    );
    // The single backend page fills 3 rows; page size 1 emits 3 pages.
    assert!(
        formats.len() >= 3,
        "expected at least 3 output pages, got {}",
        formats.len()
    );
    assert!(
        formats.iter().all(|&is_binary| is_binary),
        "every page of a binary-sourced merge must stay binary, got {formats:?}",
    );
    Ok(())
}

/// A binary-negotiated merge resumed from a continuation token must keep the
/// global order across the checkpoint and keep emitting binary. The mid-page
/// checkpoint also exercises the value-boundary resume path.
#[tokio::test]
async fn binary_merge_resumed_from_continuation_preserves_order_and_stays_binary(
) -> crate::error::Result<()> {
    let op = binary_order_by_operation_with_page_size(1);
    let plan = order_by_plan();

    let mut topology1 = MockTopologyProvider::new(vec![Ok(vec![
        resolved("", "80", "pk-left")?,
        resolved("80", "FF", "pk-right")?,
    ])]);
    let mut executor1 = MockRequestExecutor::new(vec![
        Ok(binary_envelope_page(&[("l1", 1), ("l2", 3)], None)),
        Ok(binary_envelope_page(&[("r1", 2), ("r2", 4)], None)),
    ]);
    let mut pipeline1 = build_streaming_ordered_merge(&plan, &mut topology1, &op, None)
        .await
        .unwrap();

    let mut noop = super::super::mocks::NoopTopologyProvider;
    let mut context = PipelineContext::new(&mut executor1, Some(&mut noop));
    let first = pipeline1
        .next_page(&mut context)
        .await
        .unwrap()
        .expect("expected a first page");
    assert_eq!(ids_in_page(&first), vec!["l1".to_owned()]);
    assert!(
        page_is_binary(&first),
        "a binary-sourced merge must emit binary before the checkpoint"
    );

    let state = pipeline1.snapshot_state().unwrap();
    drop(pipeline1);

    // The mock re-serves full pages, so the client-side discard must strip the
    // already-emitted "l1" row.
    let resumed_state = round_trip_state(state, &op);
    // A two-range resume re-resolves per saved range, so queue a result each.
    let ranges = vec![
        resolved("", "80", "pk-left")?,
        resolved("80", "FF", "pk-right")?,
    ];
    let mut topology2 =
        MockTopologyProvider::new(vec![Ok(ranges.clone()), Ok(ranges.clone()), Ok(ranges)]);
    let mut executor2 = MockRequestExecutor::new(vec![
        Ok(binary_envelope_page(&[("l1", 1), ("l2", 3)], None)),
        Ok(binary_envelope_page(&[("r1", 2), ("r2", 4)], None)),
    ]);
    let mut pipeline2 =
        build_streaming_ordered_merge(&plan, &mut topology2, &op, Some(resumed_state))
            .await
            .unwrap();

    let mut ids = Vec::new();
    let mut formats = Vec::new();
    let mut noop2 = super::super::mocks::NoopTopologyProvider;
    loop {
        let mut context = PipelineContext::new(&mut executor2, Some(&mut noop2));
        match pipeline2.next_page(&mut context).await.unwrap() {
            Some(response) => {
                let page_ids = ids_in_page(&response);
                if !page_ids.is_empty() {
                    formats.push(page_is_binary(&response));
                }
                ids.extend(page_ids);
            }
            None => break,
        }
    }

    assert_eq!(
        ids,
        vec!["r1", "l2", "r2"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        "resumed binary merge must continue the global order without \
         re-emitting the pre-checkpoint row"
    );
    assert!(
        formats.iter().all(|&is_binary| is_binary),
        "every page after a binary resume must stay binary, got {formats:?}"
    );
    Ok(())
}

/// A single partition, single page: the trivial case must still flow
/// through the merge machinery correctly (no fan-out needed).
#[tokio::test]
async fn single_partition_passthrough() -> crate::error::Result<()> {
    let op = order_by_operation();
    let plan = order_by_plan();

    let mut topology = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor =
        MockRequestExecutor::new(vec![Ok(envelope_page(&[("a", 1), ("b", 2)], None))]);

    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .unwrap();
    let ids = drain_all(&mut pipeline, &mut executor).await;
    assert_eq!(ids, vec!["a".to_owned(), "b".to_owned()]);
    Ok(())
}

/// An empty backend page carrying a continuation must be transparently
/// re-polled, not mistaken for "drained" or surfaced as an empty result.
#[tokio::test]
async fn empty_page_with_continuation_is_repolled() -> crate::error::Result<()> {
    let op = order_by_operation();
    let plan = order_by_plan();

    let mut topology = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor = MockRequestExecutor::new(vec![
        Ok(envelope_page(&[], Some("ct-empty"))),
        Ok(envelope_page(&[("a", 1)], None)),
    ]);

    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .unwrap();
    let ids = drain_all(&mut pipeline, &mut executor).await;
    assert_eq!(ids, vec!["a".to_owned()]);
    assert_eq!(
        executor.continuation_calls,
        vec![None, Some("ct-empty".to_owned())]
    );
    Ok(())
}

/// Empty total result must surface as a single empty, terminal page
/// (matching a plain `Request`), not an error.
#[tokio::test]
async fn empty_total_result_surfaces_as_terminal_empty_page() -> crate::error::Result<()> {
    let op = order_by_operation();
    let plan = order_by_plan();

    let mut topology = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor = MockRequestExecutor::new(vec![Ok(envelope_page(&[], None))]);

    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .unwrap();
    let ids = drain_all(&mut pipeline, &mut executor).await;
    assert!(ids.is_empty());
    Ok(())
}

/// Baseline resume: session 1 drains one page (continuation "ct-1"
/// pending); session 2 must forward it, not fresh-start.
#[tokio::test]
async fn resume_with_unchanged_topology_forwards_continuation() -> crate::error::Result<()> {
    let op = order_by_operation_with_page_size(1);
    let plan = order_by_plan();

    let mut topology1 = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor1 =
        MockRequestExecutor::new(vec![Ok(envelope_page(&[("a", 1)], Some("ct-1")))]);
    let mut pipeline1 = build_streaming_ordered_merge(&plan, &mut topology1, &op, None)
        .await
        .unwrap();
    let ids1 = drain_one(&mut pipeline1, &mut executor1).await;
    assert_eq!(ids1, vec!["a".to_owned()]);
    let state = pipeline1.snapshot_state().unwrap();
    match &state {
        PipelineNodeState::StreamingOrderedMerge { ranges, .. } => {
            assert_eq!(ranges.len(), 1);
            assert_eq!(ranges[0].server_continuation, Some("ct-1".to_owned()));
            assert!(
                ranges[0].boundary.is_some(),
                "boundary must be recorded even though a plain continuation is also available"
            );
        }
        other => panic!("expected StreamingOrderedMerge snapshot, got {other:?}"),
    }
    drop(pipeline1);

    let resumed_state = round_trip_state(state, &op);
    let mut topology2 = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor2 = MockRequestExecutor::new(vec![Ok(envelope_page(&[("b", 2)], None))]);
    let mut pipeline2 =
        build_streaming_ordered_merge(&plan, &mut topology2, &op, Some(resumed_state))
            .await
            .unwrap();
    let ids2 = drain_all(&mut pipeline2, &mut executor2).await;
    assert_eq!(ids2, vec!["b".to_owned()]);
    assert_eq!(
        executor2.continuation_calls,
        vec![Some("ct-1".to_owned())],
        "resume must reuse the saved plain continuation when topology is unchanged"
    );
    Ok(())
}

/// Regression: a mid-page checkpoint (no safe `server_continuation`)
/// resumed against unchanged topology must apply the value-boundary
/// resume path, not a fresh restart that re-emits delivered rows.
#[tokio::test]
async fn resume_with_unchanged_topology_and_no_saved_continuation_does_not_duplicate_rows(
) -> crate::error::Result<()> {
    let op = order_by_operation_with_page_size(1);
    let plan = order_by_plan();

    // `max_item_count = 1` surfaces one row per call, leaving two rows
    // buffered — the "mid-page" case forcing `server_continuation = None`.
    let mut topology1 = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor1 = MockRequestExecutor::new(vec![Ok(envelope_page(
        &[("a", 1), ("b", 2), ("c", 3)],
        None,
    ))]);
    let mut pipeline1 = build_streaming_ordered_merge(&plan, &mut topology1, &op, None)
        .await
        .unwrap();
    let ids1 = drain_one(&mut pipeline1, &mut executor1).await;
    assert_eq!(ids1, vec!["a".to_owned()]);

    let state = pipeline1.snapshot_state().unwrap();
    match &state {
        PipelineNodeState::StreamingOrderedMerge { ranges, .. } => {
            assert_eq!(ranges.len(), 1);
            assert_eq!(
                ranges[0].server_continuation, None,
                "buffer held unread rows at checkpoint time, so no plain \
                 continuation is safe to save"
            );
            assert!(
                ranges[0].boundary.is_some(),
                "a row was already emitted, so a resume boundary must be recorded"
            );
        }
        other => panic!("expected StreamingOrderedMerge snapshot, got {other:?}"),
    }
    drop(pipeline1);

    let resumed_state = round_trip_state(state, &op);
    // Mock re-returns the full unfiltered page (mock can't evaluate SQL
    // filters); the client-side discard must strip the "a" row back out.
    let mut topology2 = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor2 = MockRequestExecutor::new(vec![Ok(envelope_page(
        &[("a", 1), ("b", 2), ("c", 3)],
        None,
    ))]);
    let mut pipeline2 =
        build_streaming_ordered_merge(&plan, &mut topology2, &op, Some(resumed_state))
            .await
            .unwrap();
    let ids2 = drain_all(&mut pipeline2, &mut executor2).await;
    assert_eq!(
        ids2,
        vec!["b".to_owned(), "c".to_owned()],
        "row \"a\" was already emitted before the checkpoint and must not \
         be re-emitted on resume"
    );
    Ok(())
}

/// Catalog-sourced regression for `equal_key_resume_requiring_skip_count`:
/// resuming a tied-row value boundary on unchanged topology must apply
/// the `_rid`-aware discard, not a fresh restart.
#[tokio::test]
async fn catalog_equal_key_resume_requiring_skip_count_replays_correctly(
) -> crate::error::Result<()> {
    const CATALOG_JSON: &str =
        include_str!("../../../../tests/fixtures/streaming_order_by_scenarios.json");

    // Parse generically and pick out only the one scenario this test needs.
    let catalog: serde_json::Value =
        serde_json::from_str(CATALOG_JSON).expect("catalog must parse as JSON");
    let scenario = catalog["scenarios"]
        .as_array()
        .expect("catalog must have a scenarios array")
        .iter()
        .find(|s| s["id"] == "equal_key_resume_requiring_skip_count")
        .expect("catalog must contain scenario equal_key_resume_requiring_skip_count");

    let expected_ids: Vec<String> = scenario["expectedIds"]
        .as_array()
        .expect("scenario must declare expectedIds")
        .iter()
        .map(|v| {
            v.as_str()
                .expect("expectedIds entries must be strings")
                .to_owned()
        })
        .collect();

    let rows: Vec<(String, i64, String)> = scenario["mock"]["partitions"][0]["pages"][0]["rows"]
        .as_array()
        .expect("scenario must declare mock rows")
        .iter()
        .map(|row| {
            let rid = row["_rid"]
                .as_str()
                .or_else(|| row["rid"].as_str())
                .expect("row must have a rid")
                .to_owned();
            let item = row["orderByItems"][0]["item"]
                .as_i64()
                .expect("this scenario's sort key is a plain integer");
            // A JOIN row's payload `id` is distinct from its `_rid` (several
            // rows share one document's `_rid`), so read it explicitly.
            let id = row["payload"]["id"]
                .as_str()
                .expect("row payload must have an id")
                .to_owned();
            (rid, item, id)
        })
        .collect();
    let row_refs: Vec<(&str, i64, &str)> = rows
        .iter()
        .map(|(rid, rank, id)| (rid.as_str(), *rank, id.as_str()))
        .collect();

    let checkpoint = &scenario["checkpoint"];
    let resume_values: Vec<OrderByResumeValue> =
        serde_json::from_value(checkpoint["resumeValues"].clone())
            .expect("checkpoint.resumeValues must parse as OrderByResumeValue");
    let last_rid = label_rid(
        checkpoint["lastRid"]
            .as_str()
            .expect("checkpoint must declare lastRid"),
    );
    // A real boundary always emitted at least the boundary row, so a fixture
    // that omits `skipCount` resumes as 1.
    let skip_count = checkpoint
        .get("skipCount")
        .and_then(|v| v.as_u64())
        .map_or(1, |n| n as u32);

    let op = order_by_operation();
    let plan = order_by_plan();
    let resumed_state = PipelineNodeState::StreamingOrderedMerge {
        directions: vec![SortOrder::Ascending],
        query_fingerprint: None,
        ranges: vec![OrderByRangeToken {
            min_epk: String::new(),
            max_epk: "FF".to_owned(),
            server_continuation: None,
            boundary: Some(ValueBoundary {
                resume_values,
                last_rid,
                skip_count,
            }),
        }],
    };

    let mut topology = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor = MockRequestExecutor::new(vec![Ok(join_envelope_page(&row_refs, None))]);
    let mut pipeline =
        build_streaming_ordered_merge(&plan, &mut topology, &op, Some(resumed_state))
            .await
            .unwrap();
    let ids = drain_all(&mut pipeline, &mut executor).await;
    assert_eq!(
        ids, expected_ids,
        "scenario {} drained ids do not match the catalog's expectedIds",
        scenario["id"]
    );
    Ok(())
}

/// Split during live iteration: the merge must splice in replacement
/// ranges and keep global ordering across the remaining rows.
#[tokio::test]
async fn split_mid_merge_splices_replacements_and_preserves_order() -> crate::error::Result<()> {
    let op = order_by_operation();
    let plan = order_by_plan();

    // The split child (a `Request`) resolves the new topology once when it
    // produces its replacement nodes; the merge consumes those directly, so no
    // second resolution is queued.
    let mut topology = MockTopologyProvider::new(vec![
        Ok(vec![resolved("", "FF", "pk-0")?]),
        Ok(vec![
            resolved("", "80", "pk-left")?,
            resolved("80", "FF", "pk-right")?,
        ]),
    ]);
    let mut executor = MockRequestExecutor::new(vec![
        Err(super::super::mocks::gone_error()),
        Ok(envelope_page(&[("l1", 1), ("l2", 3)], None)),
        Ok(envelope_page(&[("r1", 2), ("r2", 4)], None)),
    ]);

    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .unwrap();
    let ids = drain_all_with_topology(&mut pipeline, &mut executor, &mut topology).await;
    assert_eq!(
        ids,
        vec!["l1", "r1", "l2", "r2"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    );
    Ok(())
}

/// Regression for the in-flight split ordering defect: the split happens
/// while *replenishing the popped winner mid-pop-loop* (not during the
/// initial fill), fanning P0 into two sub-ranges. Both replacements must be
/// filled before the next selection, or P0b's `10, 20` would be skipped and
/// P1's `50` emitted ahead of them. A default (large) page cap keeps popping
/// within a single page so the mis-ordering would surface immediately.
#[tokio::test]
async fn split_during_replenish_fills_all_replacements_preserving_order() -> crate::error::Result<()>
{
    let op = order_by_operation();
    let plan = order_by_plan();

    // Initial resolve yields two live partitions; P0 then splits, resolving
    // the post-split topology once when it produces its replacement nodes
    // (the merge consumes them directly, without a second resolution).
    let mut topology = MockTopologyProvider::new(vec![
        Ok(vec![
            resolved("", "80", "pk-p0")?,
            resolved("80", "FF", "pk-p1")?,
        ]),
        Ok(vec![
            resolved("", "40", "pk-a")?,
            resolved("40", "80", "pk-b")?,
        ]),
    ]);
    // P0's first page delivers 1, 2 (continuation pending); replenishing it
    // 410s into a split. Each replacement carries P0's forwarded continuation
    // (Cosmos contract), so it resumes past the `2` boundary with no client
    // discard: P0a resumes with 3, P0b with 10, 20.
    let mut executor = MockRequestExecutor::new(vec![
        Ok(envelope_page(&[("d1", 1), ("d2", 2)], Some("p0-ct"))),
        Ok(envelope_page(&[("d50", 50)], None)),
        Err(super::super::mocks::gone_error()),
        Ok(envelope_page(&[("d3", 3)], None)),
        Ok(envelope_page(&[("d10", 10), ("d20", 20)], None)),
    ]);

    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .unwrap();
    let ids = drain_all_with_topology(&mut pipeline, &mut executor, &mut topology).await;
    assert_eq!(
        ids,
        vec!["d1", "d2", "d3", "d10", "d20", "d50"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        "the second split replacement's rows (10, 20) must precede 50"
    );
    Ok(())
}

/// Companion to the large-cap regression: a page cap that fills exactly as a
/// mid-pop-loop split completes must checkpoint immediately after the split
/// (snapshotting both replacements), then resume in global order. Page 1
/// yields 1, 2, 3; the persisted token resumes 10, 20, 50 across the split.
#[tokio::test]
async fn split_during_replenish_checkpoint_resumes_in_global_order() -> crate::error::Result<()> {
    let op = order_by_operation_with_page_size(3);
    let plan = order_by_plan();

    let mut topology1 = MockTopologyProvider::new(vec![
        Ok(vec![
            resolved("", "80", "pk-p0")?,
            resolved("80", "FF", "pk-p1")?,
        ]),
        Ok(vec![
            resolved("", "40", "pk-a")?,
            resolved("40", "80", "pk-b")?,
        ]),
    ]);
    let mut executor1 = MockRequestExecutor::new(vec![
        Ok(envelope_page(&[("d1", 1), ("d2", 2)], Some("p0-ct"))),
        Ok(envelope_page(&[("d50", 50)], None)),
        Err(super::super::mocks::gone_error()),
        Ok(envelope_page(&[("d3", 3)], None)),
        Ok(envelope_page(&[("d10", 10), ("d20", 20)], None)),
    ]);

    let mut pipeline1 = build_streaming_ordered_merge(&plan, &mut topology1, &op, None)
        .await
        .unwrap();
    let page1 = {
        let mut context = PipelineContext::new(&mut executor1, Some(&mut topology1));
        pipeline1
            .next_page(&mut context)
            .await
            .unwrap()
            .expect("expected a first page")
    };
    assert_eq!(
        ids_in_page(&page1),
        vec!["d1".to_owned(), "d2".to_owned(), "d3".to_owned()],
        "page 1 stops at the cap right after the split"
    );

    let state = pipeline1.snapshot_state().unwrap();
    match &state {
        PipelineNodeState::StreamingOrderedMerge { ranges, .. } => {
            assert_eq!(
                ranges.len(),
                2,
                "both post-split children (P0b + P1) must survive into the checkpoint"
            );
        }
        other => panic!("expected StreamingOrderedMerge snapshot, got {other:?}"),
    }
    drop(pipeline1);

    let resumed_state = round_trip_state(state, &op);
    // On resume both saved ranges are unchanged; P0b re-seeks past its value
    // boundary (mock returns 10, 20 unfiltered), P1 restarts fresh (50).
    let mut topology2 = MockTopologyProvider::new(vec![
        Ok(vec![resolved("40", "80", "pk-b")?]),
        Ok(vec![resolved("80", "FF", "pk-p1")?]),
    ]);
    let mut executor2 = MockRequestExecutor::new(vec![
        Ok(envelope_page(&[("d10", 10), ("d20", 20)], None)),
        Ok(envelope_page(&[("d50", 50)], None)),
    ]);
    let mut pipeline2 =
        build_streaming_ordered_merge(&plan, &mut topology2, &op, Some(resumed_state))
            .await
            .unwrap();
    let resumed = drain_all(&mut pipeline2, &mut executor2).await;
    assert_eq!(
        resumed,
        vec!["d10", "d20", "d50"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        "resume continues the global order across the split checkpoint"
    );
    Ok(())
}

/// Two full snapshot/resume cycles over a JOIN tie run: one document (`docA`)
/// expands into four result rows sharing its `_rid`, so the boundary's
/// `skip_count` must accumulate across cycles — each cycle emits two more
/// docA rows, and the next resume skips exactly the ones already delivered.
/// Every result id must appear exactly once across all three pages.
#[tokio::test]
async fn two_snapshot_resume_cycles_accumulate_join_skip_count() -> crate::error::Result<()> {
    // Page size 2 forces a checkpoint mid-tie-run. The mock can't honor the
    // structured resumeFilter, so it re-returns the whole page each cycle and
    // the client-side `skip_count` discard trims the already-emitted prefix.
    let op = order_by_operation_with_page_size(2);
    let plan = order_by_plan();
    let full_page = || {
        join_envelope_page(
            &[
                ("docA", 5, "a1"),
                ("docA", 5, "a2"),
                ("docA", 5, "a3"),
                ("docA", 5, "a4"),
                ("docB", 6, "b1"),
            ],
            None,
        )
    };

    let mut collected: Vec<String> = Vec::new();
    let mut resume: Option<PipelineNodeState> = None;
    // Cycle 0 emits a1,a2; cycle 1 emits a3,a4; cycle 2 emits b1 (terminal).
    for cycle in 0..3 {
        let mut topology = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
        let mut executor = MockRequestExecutor::new(vec![Ok(full_page())]);
        let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, resume.clone())
            .await
            .unwrap();
        collected.extend(drain_one(&mut pipeline, &mut executor).await);
        if cycle < 2 {
            resume = Some(round_trip_state(pipeline.snapshot_state().unwrap(), &op));
        }
    }

    assert_eq!(
        collected,
        vec!["a1", "a2", "a3", "a4", "b1"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        "each JOIN result row is emitted exactly once across two resume cycles"
    );
    Ok(())
}

/// Regression: after a split, both sub-ranges resume from the same
/// boundary; the `_rid`-aware discard must avoid dropping/duplicating rows.
#[tokio::test]
async fn resume_after_split_with_emitted_ties_has_no_omissions_or_duplicates(
) -> crate::error::Result<()> {
    let op = order_by_operation();
    let plan = order_by_plan();
    let resumed_state = PipelineNodeState::StreamingOrderedMerge {
        directions: vec![SortOrder::Ascending],
        query_fingerprint: None,
        ranges: vec![OrderByRangeToken {
            min_epk: String::new(),
            max_epk: "FF".to_owned(),
            server_continuation: None,
            boundary: Some(ValueBoundary {
                resume_values: vec![OrderByResumeValue::Number { value: 5.0.into() }],
                last_rid: label_rid("c"),
                skip_count: 1,
            }),
        }],
    };

    // The saved range resolves to two post-split sub-ranges.
    let mut topology = MockTopologyProvider::new(vec![Ok(vec![
        resolved("", "80", "pk-left")?,
        resolved("80", "FF", "pk-right")?,
    ])]);
    // Mock can't honor the server-side filter, so each sub-range returns
    // rows unfiltered. `[,80)` holds a, c (emitted), e (unemitted tie),
    // m (rank 7); `[80,FF)` holds b (emitted), z (rank 6).
    let mut executor = MockRequestExecutor::new(vec![
        Ok(envelope_page(
            &[("a", 5), ("c", 5), ("e", 5), ("m", 7)],
            None,
        )),
        Ok(envelope_page(&[("b", 5), ("z", 6)], None)),
    ]);

    let mut pipeline =
        build_streaming_ordered_merge(&plan, &mut topology, &op, Some(resumed_state))
            .await
            .unwrap();
    let ids = drain_all(&mut pipeline, &mut executor).await;
    assert_eq!(
        ids,
        vec!["e", "z", "m"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        "already-emitted tied rows (a, b, c) are dropped by `_rid`; the \
         unemitted tied row `e` survives with no duplicates"
    );
    Ok(())
}

/// Array/object ORDER BY sort keys are not supported: the envelope parser
/// rejects the page deterministically instead of silently mis-ordering it
/// (matching the Python and JavaScript SDKs). Sorting complex values needs
/// the backend's structural hash order, which the client cannot reproduce
/// from JSON alone.
#[tokio::test]
async fn complex_order_by_values_are_rejected() -> crate::error::Result<()> {
    let op = order_by_operation();
    let plan = order_by_plan();
    let mut topology = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor = MockRequestExecutor::new(vec![Ok(array_envelope_page(&[("a", 5)], None))]);

    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .expect("planning succeeds; the complex value only surfaces on the first page");
    let mut noop = super::super::mocks::NoopTopologyProvider;
    let mut context = PipelineContext::new(&mut executor, Some(&mut noop));
    let error = pipeline
        .next_page(&mut context)
        .await
        .expect_err("an array ORDER BY value must fail the query");
    assert_eq!(
        error.status().sub_status(),
        Some(crate::error::status_codes::substatus::CLIENT_ORDER_BY_COMPLEX_VALUE_UNSUPPORTED),
    );
    assert!(
        error.to_string().contains("not currently supported"),
        "the error must say complex sort keys are unsupported: {error}"
    );
    Ok(())
}

/// Regression: a saved sub-range resolving to a wider merged partition
/// must be clipped to scope, not rejected as "over-covering".
#[tokio::test]
async fn resume_after_merge_clips_widened_range_and_drains() -> crate::error::Result<()> {
    let op = order_by_operation();
    let plan = order_by_plan();
    let resumed_state = PipelineNodeState::StreamingOrderedMerge {
        directions: vec![SortOrder::Ascending],
        query_fingerprint: None,
        ranges: vec![OrderByRangeToken {
            min_epk: String::new(),
            max_epk: "80".to_owned(),
            server_continuation: None,
            boundary: Some(ValueBoundary {
                resume_values: vec![OrderByResumeValue::Number { value: 5.0.into() }],
                last_rid: label_rid("c"),
                skip_count: 1,
            }),
        }],
    };

    // Post-merge: the saved [,80) sub-range is now served by a wider
    // physical partition [,FF).
    let mut topology = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-merged")?])]);
    let mut executor = MockRequestExecutor::new(vec![Ok(envelope_page(
        &[("a", 5), ("c", 5), ("e", 5), ("n", 8)],
        None,
    ))]);

    let mut pipeline =
        build_streaming_ordered_merge(&plan, &mut topology, &op, Some(resumed_state))
            .await
            .expect("resume across a merge (widened physical range) must not be rejected");
    let ids = drain_all(&mut pipeline, &mut executor).await;
    assert_eq!(
        ids,
        vec!["e", "n"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        "already-emitted rows (a, c) are dropped; the range's unemitted rows drain"
    );
    Ok(())
}

/// A continuation token shaped for a different node type (e.g.
/// `SequentialDrain`) must be rejected with a clear shape-mismatch error.
#[tokio::test]
async fn resume_rejects_wrong_node_shape() {
    let op = order_by_operation();
    let plan = order_by_plan();

    let wrong_shape = PipelineNodeState::SequentialDrain {
        left_most_undrained_epk: String::new(),
        active_tokens: vec![],
    };

    let mut topology = MockTopologyProvider::new(vec![]);
    let err = build_streaming_ordered_merge(&plan, &mut topology, &op, Some(wrong_shape))
        .await
        .unwrap_err();
    assert_eq!(
        err.status(),
        crate::error::status_codes::CLIENT_CONTINUATION_TOKEN_SHAPE_MISMATCH
    );
}

/// A `Drained` continuation token must short-circuit to a drained pipeline
/// without issuing any requests.
#[tokio::test]
async fn resume_from_drained_short_circuits() {
    let op = order_by_operation();
    let plan = order_by_plan();

    let mut topology = MockTopologyProvider::new(vec![]);
    let mut executor = MockRequestExecutor::new(vec![]);
    let mut pipeline =
        build_streaming_ordered_merge(&plan, &mut topology, &op, Some(PipelineNodeState::Drained))
            .await
            .unwrap();
    let ids = drain_all(&mut pipeline, &mut executor).await;
    assert!(ids.is_empty());
}

/// Request charge is summed across every backend page; the emitted page
/// never carries a raw backend continuation header.
#[tokio::test]
async fn aggregates_request_charge_and_omits_backend_continuation_header(
) -> crate::error::Result<()> {
    let op = order_by_operation();
    let plan = order_by_plan();

    let mut topology = MockTopologyProvider::new(vec![Ok(vec![
        resolved("", "80", "pk-left")?,
        resolved("80", "FF", "pk-right")?,
    ])]);
    let mut executor = MockRequestExecutor::new(vec![
        Ok(envelope_page(&[("l1", 1)], None)),
        Ok(envelope_page(&[("r1", 2)], None)),
    ]);

    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .unwrap();
    let mut noop_topology = super::super::mocks::NoopTopologyProvider;
    let mut context = PipelineContext::new(&mut executor, Some(&mut noop_topology));
    let response = pipeline
        .next_page(&mut context)
        .await
        .unwrap()
        .expect("expected a page");
    assert_eq!(
        response.headers().request_charge,
        Some(crate::models::RequestCharge::new(3.0)),
        "charge from both partitions' pages must be summed"
    );
    assert!(response.headers().continuation.is_none());
    Ok(())
}

// ── Query-shape / continuation-binding regression ───────────────────────────

/// Asserts a recorded request body carries the .NET-compatible structured
/// `resumeFilter` (Rust's per-range "target" style: `rid` present,
/// `exclude:false`) — not a fresh query, an SDK-generated `@cosmos...`
/// parameter, or an inline SQL seek predicate.
fn assert_is_resume_filtered_query(body: &str) {
    let value: serde_json::Value =
        serde_json::from_str(body).expect("recorded request body must be valid JSON");
    assert!(
        !body.contains("{documentdb-formattableorderbyquery-filter}"),
        "the resume filter placeholder must be substituted, not sent verbatim: {body}"
    );
    assert!(
        !body.contains("@cosmosResumeFilter"),
        "resume must not synthesize query parameters: {body}"
    );
    let query = value["query"].as_str().expect("body has a query string");
    assert!(
        !query.contains("IS_NUMBER(") && !query.contains(" > @") && !query.contains(" < @"),
        "resume must not rewrite the SQL with a seek predicate: {query}"
    );
    let filter = &value["resumeFilter"];
    assert!(
        filter.is_object(),
        "a value-boundary resume must carry a structured resumeFilter: {body}"
    );
    assert!(
        filter["value"].is_array() && !filter["value"].as_array().unwrap().is_empty(),
        "resumeFilter.value must be a non-empty array: {body}"
    );
    assert!(
        filter["rid"].is_string(),
        "Rust resumes each range target-style with its own rid present: {body}"
    );
    assert_eq!(
        filter["exclude"],
        serde_json::Value::Bool(false),
        "Rust resumes target-style with exclude:false: {body}"
    );
}

/// Shared driver for a fresh → mid-page resume-filtered → second-resume
/// cycle, asserting the resume-filtered query's backend continuation is
/// never snapshotted into the plain `server_continuation` nor replayed
/// against the plain query on the next resume.
///
/// This is the end-to-end regression for the query-shape binding bug:
/// before the fix, once a resume-filtered child reached an empty buffer
/// with a live backend continuation, `snapshot_state` stored that opaque,
/// filtered-query-bound token in the plain field, and the next resume fed
/// it to the plain query — an opaque-token/query-shape mismatch (400 /
/// duplication / omission risk).
///
/// Each session emits one row (`max_item_count = 1`): session 1 emits the
/// first row and buffers the rest (mid-page checkpoint); session 2 resumes
/// via the resume-filtered query, emits one row, and checkpoints with an
/// empty buffer while its continuation is still live; session 3 resumes
/// again and drains the last row. The mock can't evaluate the server-side
/// filter, so pages return unfiltered — the client-side discard strips
/// already-emitted rows. Since the mock replies FIFO regardless of the
/// token handed to it, drained order alone wouldn't prove token binding,
/// so recorded request bodies and continuation calls are inspected directly.
async fn run_resume_filtered_binding_cycle(
    session1_page: &[(&str, i64)],
    session2_page: &[(&str, i64)],
    session3_page: &[(&str, i64)],
    resume_filtered_ct: &str,
    expected_order: &[&str],
) -> crate::error::Result<()> {
    let op = order_by_operation_with_page_size(1);
    let plan = order_by_plan();

    // ── Session 1: fresh, mid-page checkpoint ───────────────────────────
    let mut topology1 = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor1 =
        MockRequestExecutor::new(vec![Ok(envelope_page(session1_page, Some("s1-more")))]);
    let mut pipeline1 = build_streaming_ordered_merge(&plan, &mut topology1, &op, None)
        .await
        .unwrap();
    let ids1 = drain_one(&mut pipeline1, &mut executor1).await;
    assert_eq!(ids1.len(), 1, "page size 1 must surface exactly one row");
    // The fresh child ran the plain rewritten query: the Gateway
    // resume-filter placeholder was replaced with `true` (never wrapped as
    // an outer subquery, and never sent verbatim).
    let fresh_body = executor1.body_text(0);
    assert!(
        !fresh_body.contains("SELECT VALUE r FROM ("),
        "session 1 must issue the plain rewritten query, not a wrapped subquery: {fresh_body}"
    );
    assert!(
        !fresh_body.contains("{documentdb-formattableorderbyquery-filter}"),
        "session 1 must substitute the fresh placeholder, not send it verbatim: {fresh_body}"
    );
    assert!(
        fresh_body.contains("WHERE true"),
        "a fresh streaming ORDER BY query replaces the placeholder with `true`: {fresh_body}"
    );

    let state1 = pipeline1.snapshot_state().unwrap();
    match &state1 {
        PipelineNodeState::StreamingOrderedMerge { ranges, .. } => {
            assert_eq!(ranges.len(), 1);
            assert_eq!(
                ranges[0].server_continuation, None,
                "mid-page checkpoint holds unread rows, so no plain continuation is safe"
            );
            assert!(
                ranges[0].boundary.is_some(),
                "a row was emitted, so a scalar resume boundary must be recorded"
            );
        }
        other => panic!("expected StreamingOrderedMerge snapshot, got {other:?}"),
    }
    drop(pipeline1);

    // ── Session 2: scalar value-boundary resume-filtered query ──────────
    let resumed1 = round_trip_state(state1, &op);
    let mut topology2 = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor2 = MockRequestExecutor::new(vec![Ok(envelope_page(
        session2_page,
        Some(resume_filtered_ct),
    ))]);
    let mut pipeline2 = build_streaming_ordered_merge(&plan, &mut topology2, &op, Some(resumed1))
        .await
        .unwrap();
    let ids2 = drain_one(&mut pipeline2, &mut executor2).await;
    assert_eq!(ids2.len(), 1);

    // The resume must run the resume-filtered `_rid`-aware query with a
    // *fresh* start (no forwarded backend continuation).
    assert_eq!(
        executor2.continuation_calls,
        vec![None],
        "a value-boundary resume starts the resume-filtered query fresh"
    );
    assert_is_resume_filtered_query(&executor2.body_text(0));

    let state2 = pipeline2.snapshot_state().unwrap();
    let (state2_continuation, state2_boundary_rid) = match &state2 {
        PipelineNodeState::StreamingOrderedMerge { ranges, .. } => {
            assert_eq!(ranges.len(), 1);
            (
                ranges[0].server_continuation.clone(),
                ranges[0].boundary.as_ref().map(|b| b.last_rid.clone()),
            )
        }
        other => panic!("expected StreamingOrderedMerge snapshot, got {other:?}"),
    };
    // The core assertion: the resume-filtered query's live backend
    // continuation is NOT captured into the plain `server_continuation`
    // field. Before the fix this was `Some(resume_filtered_ct)`.
    assert_eq!(
        state2_continuation, None,
        "a resume-filtered value-boundary child must never snapshot its backend \
         continuation into the plain server_continuation field"
    );
    assert_eq!(
        state2_boundary_rid,
        Some(label_rid(&ids2[0])),
        "the scalar boundary must advance to the row just emitted"
    );
    drop(pipeline2);

    // ── Session 3: second resume ────────────────────────────────────────
    let resumed2 = round_trip_state(state2, &op);
    let mut topology3 = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor3 = MockRequestExecutor::new(vec![Ok(envelope_page(session3_page, None))]);
    let mut pipeline3 = build_streaming_ordered_merge(&plan, &mut topology3, &op, Some(resumed2))
        .await
        .unwrap();
    let ids3 = drain_all(&mut pipeline3, &mut executor3).await;

    // The decisive proof: the second resume rebuilds the resume-filtered
    // query from the scalar boundary and starts it fresh. It must NOT replay
    // the resume-filtered token against the plain query.
    assert!(
        !executor3
            .continuation_calls
            .contains(&Some(resume_filtered_ct.to_owned())),
        "the resume-filtered backend continuation must never be replayed on resume; \
         continuation_calls = {:?}",
        executor3.continuation_calls
    );
    assert_eq!(
        executor3.continuation_calls.first(),
        Some(&None),
        "the second resume must start the rebuilt resume-filtered query fresh, not forward a token"
    );
    assert_is_resume_filtered_query(&executor3.body_text(0));

    // End-to-end correctness: every row is delivered exactly once, in order.
    let mut all_ids = ids1;
    all_ids.extend(ids2);
    all_ids.extend(ids3);
    assert_eq!(
        all_ids,
        expected_order
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        "across two snapshot/resume cycles every row must be delivered exactly once, in order"
    );
    Ok(())
}

/// Regression (distinct keys): a resume-filtered checkpoint with a live
/// continuation must not persist it; next resume re-derives from boundary.
#[tokio::test]
async fn resume_filtered_query_never_replays_backend_continuation_against_plain_query(
) -> crate::error::Result<()> {
    run_resume_filtered_binding_cycle(
        &[("a", 1), ("b", 2)],
        &[("a", 1), ("b", 2)],
        &[("b", 2), ("c", 3)],
        "resume-filtered-ct-1",
        &["a", "b", "c"],
    )
    .await?;
    Ok(())
}

/// Regression (tied keys): correctness rests on the `_rid` tiebreak
/// surviving the resume-filtered snapshot without mis-binding.
#[tokio::test]
async fn resume_filtered_query_with_tied_keys_never_replays_backend_continuation(
) -> crate::error::Result<()> {
    run_resume_filtered_binding_cycle(
        &[("a", 5), ("b", 5)],
        &[("a", 5), ("b", 5)],
        &[("b", 5), ("c", 5)],
        "resume-filtered-ct-tied",
        &["a", "b", "c"],
    )
    .await?;
    Ok(())
}

/// A resume whose boundary value is a string full of SQL special characters
/// (quote, backslash, newline, tab, non-ASCII) must travel in the structured
/// `resumeFilter.value`, never inlined as SQL text. Asserts the recorded
/// request body: the raw string never appears in the query SQL, no
/// `@cosmos...` parameter is synthesized, and the `resumeFilter` carries the
/// exact string verbatim as a plain value.
#[tokio::test]
async fn string_boundary_resume_travels_in_resume_filter_not_inline_sql() -> crate::error::Result<()>
{
    let nasty = "a' OR 1=1 -- \\ \n\t\u{2713}";
    let op = order_by_operation();
    let plan = order_by_plan();
    let resumed_state = PipelineNodeState::StreamingOrderedMerge {
        directions: vec![SortOrder::Ascending],
        query_fingerprint: None,
        ranges: vec![OrderByRangeToken {
            min_epk: String::new(),
            max_epk: "FF".to_owned(),
            server_continuation: None,
            boundary: Some(ValueBoundary {
                resume_values: vec![OrderByResumeValue::String {
                    value: nasty.to_owned(),
                }],
                last_rid: label_rid("rid-1"),
                skip_count: 1,
            }),
        }],
    };

    let mut topology = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor = MockRequestExecutor::new(vec![Ok(envelope_page(&[], None))]);
    let mut pipeline =
        build_streaming_ordered_merge(&plan, &mut topology, &op, Some(resumed_state))
            .await
            .unwrap();
    let _ = drain_all(&mut pipeline, &mut executor).await;

    let body = executor.body_text(0);
    let value: serde_json::Value =
        serde_json::from_str(&body).expect("recorded request body must be valid JSON");
    let query = value["query"].as_str().expect("body has a query string");
    assert!(
        !body.contains("@cosmosResumeFilter"),
        "no query parameter may be synthesized: {body}"
    );
    // The adversarial text must never leak into the SQL — only into the filter.
    for needle in ["OR 1=1", "'", "\\"] {
        assert!(
            !query.contains(needle),
            "boundary text {needle:?} must not appear in the query SQL: {query}"
        );
    }
    assert_eq!(
        value["resumeFilter"]["value"][0],
        serde_json::Value::String(nasty.to_owned()),
        "the exact boundary string round-trips as the resumeFilter value"
    );
    Ok(())
}

/// Asserts a recorded request body's resume filter carries `expected` as its
/// first `resumeFilter.value` entry and never inlines it into the SQL.
fn assert_string_resume_filter_boundary(body: &str, expected: &str) {
    let value: serde_json::Value =
        serde_json::from_str(body).expect("recorded request body must be valid JSON");
    let query = value["query"].as_str().expect("body has a query string");
    assert!(
        !query.contains(expected),
        "boundary text {expected:?} must not appear in the query SQL: {query}"
    );
    assert_eq!(
        value["resumeFilter"]["value"][0],
        serde_json::Value::String(expected.to_owned()),
        "the boundary string travels verbatim in the resumeFilter value"
    );
}

/// Repeated resume with string sort keys carrying SQL special characters:
/// fresh → checkpoint → resume → checkpoint → resume. Every resumed request
/// body must bind the boundary string as a parameter (never inline it), the
/// binding must survive each token serialize/deserialize round-trip, and all
/// rows must be delivered exactly once in order.
#[tokio::test]
async fn repeated_string_boundary_resume_binds_parameter_each_cycle() -> crate::error::Result<()> {
    // Keys sort a < b < c and each carries a distinct special character.
    let (ka, kb, kc) = ("k1' ", "k2\\", "k3\t");
    let op = order_by_operation_with_page_size(1);
    let plan = order_by_plan();

    // ── Session 1: fresh, emit "a", checkpoint mid-page ─────────────────
    let mut topology1 = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor1 = MockRequestExecutor::new(vec![Ok(string_envelope_page(
        &[("a", ka), ("b", kb), ("c", kc)],
        Some("s1-more"),
    ))]);
    let mut pipeline1 = build_streaming_ordered_merge(&plan, &mut topology1, &op, None)
        .await
        .unwrap();
    let ids1 = drain_one(&mut pipeline1, &mut executor1).await;
    assert_eq!(ids1, vec!["a".to_owned()]);
    let state1 = pipeline1.snapshot_state().unwrap();
    drop(pipeline1);

    // ── Session 2: resume from the "a" (ka) boundary ────────────────────
    let resumed1 = round_trip_state(state1, &op);
    let mut topology2 = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor2 = MockRequestExecutor::new(vec![Ok(string_envelope_page(
        &[("b", kb), ("c", kc)],
        Some("s2-more"),
    ))]);
    let mut pipeline2 = build_streaming_ordered_merge(&plan, &mut topology2, &op, Some(resumed1))
        .await
        .unwrap();
    let ids2 = drain_one(&mut pipeline2, &mut executor2).await;
    assert_eq!(ids2, vec!["b".to_owned()]);
    assert_string_resume_filter_boundary(&executor2.body_text(0), ka);
    let state2 = pipeline2.snapshot_state().unwrap();
    drop(pipeline2);

    // ── Session 3: second resume from the "b" (kb) boundary ─────────────
    let resumed2 = round_trip_state(state2, &op);
    let mut topology3 = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor3 =
        MockRequestExecutor::new(vec![Ok(string_envelope_page(&[("c", kc)], None))]);
    let mut pipeline3 = build_streaming_ordered_merge(&plan, &mut topology3, &op, Some(resumed2))
        .await
        .unwrap();
    let ids3 = drain_all(&mut pipeline3, &mut executor3).await;
    assert_eq!(ids3, vec!["c".to_owned()]);
    assert_string_resume_filter_boundary(&executor3.body_text(0), kb);

    let mut all = ids1;
    all.extend(ids2);
    all.extend(ids3);
    assert_eq!(
        all,
        vec!["a", "b", "c"]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        "across two string-boundary resume cycles every row is delivered once, in order"
    );
    Ok(())
}

// ── Full-key tie, direction-aware, multi-page, two-resume regression ───────

/// Drives one direction's full-key-tie resume regression end to end: six
/// documents, all tied on `rank`, with real (16-byte-encoded) rids in
/// `direction`'s document-ordinal order — matching how the real backend
/// returns a tied run within a partition (see `order_by::compare_rids`).
///
/// Exercises, together:
///  - a tie run spanning more than one raw backend page fetch, both before
///    (session A) and after (session C, where an entire page is discarded
///    and the fetch loop must continue to the next one) a checkpoint;
///  - two full snapshot/resume cycles (A -> B -> C);
///  - the resume request carrying the structured `resumeFilter` (the
///    direction lives in the query's `ORDER BY` clause), with the numeric
///    `_rid` tie-break applied client-side (a base64 `_rid` string does not
///    sort in document order).
///
/// Every one of the six rids must be delivered exactly once, in strict
/// `direction` order — proving no duplicates and no omissions.
async fn tied_full_key_resume_spans_pages_and_two_cycles(
    direction: SortOrder,
) -> crate::error::Result<()> {
    const RANK: i64 = 5;
    // Ordinals in `direction`'s document order, matching real backend
    // behavior for a full-key tie within one partition.
    let ordinals: [u64; 6] = match direction {
        SortOrder::Ascending => [10, 20, 30, 40, 50, 60],
        SortOrder::Descending => [60, 50, 40, 30, 20, 10],
    };
    let rid = |i: usize| real_rid(ordinals[i]);
    let rows: Vec<(String, i64)> = (0..6).map(|i| (rid(i), RANK)).collect();
    let refs = |range: std::ops::Range<usize>| -> Vec<(&str, i64)> {
        rows[range].iter().map(|(r, v)| (r.as_str(), *v)).collect()
    };
    let order_keyword = match direction {
        SortOrder::Ascending => "ASC",
        SortOrder::Descending => "DESC",
    };

    let op = order_by_operation_with_page_size(1);
    let plan = order_by_plan_with_direction(direction);

    // ── Session A: fresh. The tie run spans two raw backend page fetches
    // (rid(0),rid(1) then rid(2),rid(3)) before any checkpoint. ──
    let mut topology_a = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor_a = MockRequestExecutor::new(vec![
        Ok(envelope_page(&refs(0..2), Some("bp-1"))),
        Ok(envelope_page(&refs(2..4), None)),
    ]);
    let mut pipeline_a = build_streaming_ordered_merge(&plan, &mut topology_a, &op, None)
        .await
        .unwrap();
    let mut ids_a = Vec::new();
    ids_a.extend(drain_one(&mut pipeline_a, &mut executor_a).await); // rid(0): backend page 1
    ids_a.extend(drain_one(&mut pipeline_a, &mut executor_a).await); // rid(1): still buffered
    ids_a.extend(drain_one(&mut pipeline_a, &mut executor_a).await); // rid(2): fetches backend page 2
    assert_eq!(ids_a, vec![rid(0), rid(1), rid(2)]);
    assert_eq!(
        executor_a.query_bodies.len(),
        2,
        "the tie run must have spanned exactly two raw backend page fetches"
    );

    let state_a = pipeline_a.snapshot_state().unwrap();
    match &state_a {
        PipelineNodeState::StreamingOrderedMerge { ranges, .. } => {
            assert_eq!(ranges.len(), 1);
            assert_eq!(
                ranges[0].server_continuation, None,
                "rid(3) is still buffered (unread) from backend page 2, so no plain \
                 continuation is safe to save"
            );
        }
        other => panic!("expected StreamingOrderedMerge snapshot, got {other:?}"),
    }
    drop(pipeline_a);

    // ── Session B: first resume. The mock can't evaluate the SQL filter, so
    // it replays the whole unfiltered tie run; the client-side discard
    // strips rid(0)..=rid(2) (already emitted), surfacing only rid(3). ──
    let resumed_a = round_trip_state(state_a, &op);
    let mut topology_b = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor_b = MockRequestExecutor::new(vec![
        Ok(envelope_page(&refs(0..4), Some("bp-2"))),
        Ok(envelope_page(&refs(4..6), None)),
    ]);
    let mut pipeline_b =
        build_streaming_ordered_merge(&plan, &mut topology_b, &op, Some(resumed_a))
            .await
            .unwrap();
    let ids_b = drain_one(&mut pipeline_b, &mut executor_b).await;
    assert_eq!(
        ids_b,
        vec![rid(3)],
        "already-emitted rid(0)..=rid(2) must be discarded client-side"
    );
    assert_eq!(
        executor_b.continuation_calls,
        vec![None],
        "a value-boundary resume starts the resume-filtered query fresh"
    );
    assert_eq!(
        executor_b.query_bodies.len(),
        1,
        "rid(3) surfaced from the first backend page alone; the second must not be fetched yet"
    );
    let body_b = executor_b.body_text(0);
    assert_is_resume_filtered_query(&body_b);
    let body_b_value: serde_json::Value = serde_json::from_str(&body_b).unwrap();
    assert!(
        body_b_value["query"]
            .as_str()
            .unwrap()
            .contains(&format!("ORDER BY c.rank {order_keyword}")),
        "{body_b}: the query's ORDER BY direction must match {direction:?}"
    );
    assert_eq!(
        body_b_value["resumeFilter"]["value"][0],
        serde_json::json!(RANK),
        "the boundary value travels in the structured resumeFilter, not inline SQL"
    );

    let state_b = pipeline_b.snapshot_state().unwrap();
    match &state_b {
        PipelineNodeState::StreamingOrderedMerge { ranges, .. } => {
            assert_eq!(
                ranges[0].server_continuation, None,
                "a resume-filtered child's continuation must never be snapshotted, even \
                 though its buffer is now empty and \"bp-2\" is technically still live"
            );
        }
        other => panic!("expected StreamingOrderedMerge snapshot, got {other:?}"),
    }
    drop(pipeline_b);

    // ── Session C: second resume. Backend page 1 here (rid(0)..=rid(3)) is
    // *entirely* discarded (every row ties at-or-before the rid(3)
    // boundary) — the discard must stay active across that whole page and
    // into backend page 2, where rid(4) finally survives. ──
    let resumed_b = round_trip_state(state_b, &op);
    let mut topology_c = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor_c = MockRequestExecutor::new(vec![
        Ok(envelope_page(&refs(0..4), Some("bp-3"))),
        Ok(envelope_page(&refs(4..6), None)),
    ]);
    let mut pipeline_c =
        build_streaming_ordered_merge(&plan, &mut topology_c, &op, Some(resumed_b))
            .await
            .unwrap();
    let ids_c = drain_all(&mut pipeline_c, &mut executor_c).await;
    assert_eq!(
        ids_c,
        vec![rid(4), rid(5)],
        "already-emitted rid(0)..=rid(3) must be discarded again on this second resume"
    );
    assert_eq!(
        executor_c.query_bodies.len(),
        2,
        "the fully-discarded first page must not stop the fetch loop before the second"
    );
    assert_eq!(
        executor_c.continuation_calls.first(),
        Some(&None),
        "the second resume must start the rebuilt resume-filtered query fresh — never \
         forwarding session B's live \"bp-2\" continuation, which its snapshot never kept"
    );

    // End-to-end: every row delivered exactly once, in strict `direction`
    // rid order — proving no duplicates and no omissions.
    let mut all_ids = ids_a;
    all_ids.extend(ids_b);
    all_ids.extend(ids_c);
    assert_eq!(
        all_ids,
        (0..6).map(rid).collect::<Vec<_>>(),
        "every tied row must be delivered exactly once, in strict {direction:?} rid order"
    );
    Ok(())
}

#[tokio::test]
async fn ascending_full_key_ties_span_backend_pages_and_survive_two_resumes(
) -> crate::error::Result<()> {
    tied_full_key_resume_spans_pages_and_two_cycles(SortOrder::Ascending).await
}

#[tokio::test]
async fn descending_full_key_ties_span_backend_pages_and_survive_two_resumes(
) -> crate::error::Result<()> {
    tied_full_key_resume_spans_pages_and_two_cycles(SortOrder::Descending).await
}

/// End-to-end: a token minted by one query must not resume a different one.
/// The client builds the resume filter itself from the saved boundary, so a
/// query-text or parameter change would otherwise silently return wrong rows
/// (the service never sees the original query to object). The token is
/// fingerprinted on the *original* body, not the Gateway-rewritten text, so a
/// service-side rewrite change never invalidates in-flight tokens.
#[tokio::test]
async fn resume_against_a_different_query_is_rejected() -> crate::error::Result<()> {
    // One row per page so a single `next_page` stops at a clean boundary.
    let op = order_by_operation_with_page_size(1);
    let plan = order_by_plan();

    let mut topology = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let mut executor =
        MockRequestExecutor::new(vec![Ok(envelope_page(&[("d1", 1)], Some("ct-1")))]);
    let mut pipeline = build_streaming_ordered_merge(&plan, &mut topology, &op, None)
        .await
        .unwrap();
    drain_one(&mut pipeline, &mut executor).await;
    let state = pipeline.snapshot_state().unwrap();
    drop(pipeline);

    // Same query text and parameters: resumes cleanly.
    let mut topology_ok = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    build_streaming_ordered_merge(
        &plan,
        &mut topology_ok,
        &op,
        Some(round_trip_state(state.clone(), &op)),
    )
    .await
    .expect("the query that minted the token resumes");

    // Same shape (one ascending column) but different parameter values, so
    // `directions` alone cannot tell them apart.
    let other_op = Arc::new(
        CosmosOperation::query_items(test_container(), Some(FeedRange::full()))
            .with_body(
                br#"{"query":"SELECT * FROM c WHERE c.tenant = @t ORDER BY c.rank","parameters":[{"name":"@t","value":"other"}]}"#
                    .to_vec(),
            )
            .with_max_item_count(MaxItemCountHint::Limit(
                std::num::NonZeroU32::new(1).unwrap(),
            )),
    );
    let mut topology_bad = MockTopologyProvider::new(vec![Ok(vec![resolved("", "FF", "pk-0")?])]);
    let err = build_streaming_ordered_merge(
        &plan,
        &mut topology_bad,
        &other_op,
        Some(round_trip_state(state, &other_op)),
    )
    .await
    .err()
    .expect("a token minted by a different query must be rejected");
    assert_eq!(
        err.status().sub_status(),
        Some(
            crate::error::status_codes::substatus::CLIENT_CONTINUATION_TOKEN_ORDER_BY_STATE_INVALID
        ),
        "got: {err}"
    );
    Ok(())
}
