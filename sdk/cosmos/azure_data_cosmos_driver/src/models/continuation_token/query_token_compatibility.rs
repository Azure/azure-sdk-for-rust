// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Frozen query codec from azure_data_cosmos_driver 1.0.0 (commit
//! d7e28a1cd76e11d51f005e5d502a6c1c6299f74a).
//!
//! The reader's version dispatch and snapshot serde definitions are copied
//! from that release's continuation_token and snapshot modules. Unrelated
//! change-feed handling, documentation, and planner methods are omitted.
//! Error construction is adapted to test assertions; scalar serde types are
//! shared. This is a historical codec, not a historical query executor.

use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::driver::dataflow::{
    distinct_hash::Hash128,
    order_by::OrderByResumeValue,
    query_plan::{DistinctType, SortOrder},
    PipelineNodeState as CurrentState,
};

const SDK_V1_PREFIX: &str = "c1.";

#[derive(Debug, Serialize, Deserialize)]
enum TokenOperation {
    Query,
    ChangeFeed,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct TokenState {
    #[serde(rename = "op")]
    operation: TokenOperation,
    rid: String,
    root: PipelineNodeState,
    #[serde(rename = "cfm", default, skip_serializing_if = "Option::is_none")]
    change_feed_full_fidelity: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PipelineNodeState {
    Drained,
    Request {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_continuation: Option<String>,
    },
    SequentialDrain {
        left_most_undrained_epk: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        active_tokens: Vec<RangedToken>,
    },
    UnorderedMerge {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        active_tokens: Vec<RangedToken>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_from: Option<crate::models::ChangeFeedStartFrom>,
    },
    SkipTake {
        remaining_skip: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remaining_take: Option<u64>,
        child: Box<PipelineNodeState>,
    },
    StreamingOrderedMerge {
        directions: Vec<SortOrder>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        query_fingerprint: Option<String>,
        ranges: Vec<OrderByRangeToken>,
    },
    Distinct {
        distinct_type: DistinctType,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_hash: Option<Hash128>,
        child: Box<PipelineNodeState>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RangedToken {
    min_epk: String,
    max_epk: String,
    server_continuation: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OrderByRangeToken {
    min_epk: String,
    max_epk: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    server_continuation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    boundary: Option<ValueBoundary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ValueBoundary {
    resume_values: Vec<OrderByResumeValue>,
    last_rid: String,
    #[serde(default = "default_boundary_skip_count")]
    skip_count: u32,
}

fn default_boundary_skip_count() -> u32 {
    1
}

#[derive(Debug)]
enum ResolvedToken {
    ClientV1(TokenState),
    ServerOpaque,
}

fn parse_client_version_prefix(s: &str) -> Option<u32> {
    let after_c = s.strip_prefix('c')?;
    let dot = after_c.find('.')?;
    after_c[..dot].parse::<u32>().ok()
}

fn resolve(token: &str) -> Result<ResolvedToken, String> {
    if let Some(rest) = token.strip_prefix(SDK_V1_PREFIX) {
        let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(rest)
            .map_err(|e| format!("continuation token has invalid base64 payload: {e}"))?;
        let state: TokenState = serde_json::from_slice(&json)
            .map_err(|e| format!("continuation token has invalid JSON payload: {e}"))?;
        return Ok(ResolvedToken::ClientV1(state));
    }

    if let Some(version) = parse_client_version_prefix(token) {
        return Err(format!(
            "continuation token uses unsupported version 'c{version}.'; \
             this SDK only understands 'c1.' tokens"
        ));
    }

    Ok(ResolvedToken::ServerOpaque)
}

pub(crate) fn read_query(token: &str, rid: &str) -> CurrentState {
    let ResolvedToken::ClientV1(state) = resolve(token).expect("1.0 must read query checkpoint")
    else {
        panic!("expected 1.0 client checkpoint");
    };
    assert!(matches!(state.operation, TokenOperation::Query));
    assert_eq!(state.rid, rid);
    serde_json::from_value(serde_json::to_value(state.root).unwrap()).unwrap()
}

pub(crate) fn write_query(root: &CurrentState, rid: &str) -> String {
    let state = TokenState {
        operation: TokenOperation::Query,
        rid: rid.into(),
        root: serde_json::from_value(serde_json::to_value(root).unwrap()).unwrap(),
        change_feed_full_fidelity: None,
    };
    let json = serde_json::to_vec(&state).unwrap();
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
    let mut out = String::with_capacity(SDK_V1_PREFIX.len() + body.len());
    out.push_str(SDK_V1_PREFIX);
    out.push_str(&body);
    out
}

#[test]
fn released_reader_rejects_v2_even_when_payload_is_a_valid_query() {
    let c1 = write_query(
        &CurrentState::Request {
            server_continuation: Some("page-1".into()),
        },
        "coll_rid",
    );
    let c2 = format!("c2.{}", c1.strip_prefix("c1.").unwrap());
    assert!(resolve(&c2).unwrap_err().contains("unsupported version"));
}
