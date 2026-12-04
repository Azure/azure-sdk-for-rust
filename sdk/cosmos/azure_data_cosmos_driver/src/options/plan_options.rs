// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Plan-time options for [`CosmosDriver::plan_operation`](crate::driver::CosmosDriver::plan_operation).

use crate::options::{FullTextScoreScope, QueryPlanMode};

/// Default maximum fan-out for a fresh cross-partition operation.
///
/// A plan that would fan out to more than this many leaf request nodes is
/// rejected unless the caller raises [`PlanOptions::max_fan_out`].
pub const DEFAULT_MAX_FAN_OUT: u32 = 100;

/// Default maximum for client-buffered query windows and retained GROUP BY groups.
pub const DEFAULT_MAX_BUFFERED_QUERY_WINDOW: u64 = 1000;

/// Format used when emitting SDK continuation tokens.
///
/// This setting does not restrict which supported formats can be read.
/// It does not make newly supported operation shapes, such as hierarchical-prefix
/// change feeds, resumable in SDKs that do not support them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ContinuationTokenVersion {
    /// Emit tokens readable by SDKs that only support the original format.
    ///
    /// Change-feed tokens omit the next partition to poll and the start
    /// position for single-partition feeds, retaining legacy resume behavior.
    V1,
    /// Emit tokens that retain change-feed starts and polling progress.
    ///
    /// Older SDKs that only support the original format cannot read these
    /// tokens. This is the driver default; the Rust SDK selects its own default.
    #[default]
    V2,
}

/// Options that shape how an operation is planned into a dataflow pipeline.
///
/// Unlike [`OperationOptions`](crate::options::OperationOptions), which controls
/// per-request behavior (consistency, routing, retries), `PlanOptions` controls
/// the *shape* of the plan itself. For example, how many partitions a plan
/// may fan out to.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct PlanOptions {
    /// Format to emit when capturing a continuation token.
    ///
    /// Defaults to [`ContinuationTokenVersion::V2`]. Select
    /// [`ContinuationTokenVersion::V1`] when tokens must be read by older SDKs.
    /// Both supported formats remain readable regardless of this setting.
    pub continuation_token_version: ContinuationTokenVersion,

    /// Partitions used to calculate ranked full-text statistics.
    ///
    /// Defaults to [`FullTextScoreScope::Global`].
    pub full_text_score_scope: FullTextScoreScope,

    /// Maximum global OFFSET plus effective take for window-gated buffered queries,
    /// and maximum unique groups retained by cross-partition GROUP BY.
    ///
    /// Window-gated queries require a finite TOP or LIMIT; when both exist,
    /// the smaller is used. GROUP BY does not require a query window.
    /// Defaults to [`DEFAULT_MAX_BUFFERED_QUERY_WINDOW`]. Zero is a valid limit.
    ///
    /// GROUP BY fails at runtime before retaining a group beyond this limit and does
    /// not require TOP or LIMIT. This is not a byte-level memory budget.
    pub max_buffered_query_window: u64,

    /// Query-plan provider selection for this query.
    ///
    /// Defaults to [`QueryPlanMode::LocalPreferred`].
    pub query_plan_mode: QueryPlanMode,

    /// Maximum number of leaf request nodes a fresh cross-partition plan may
    /// fan out to.
    ///
    /// Cross-partition operations are expensive by design; an accidental broad
    /// query can span a very large number of physical partitions. When a fresh
    /// plan would exceed this limit, planning fails with
    /// [`crate::error::status_codes::CLIENT_CROSS_PARTITION_FAN_OUT_EXCEEDED`](crate::error::status_codes::CLIENT_CROSS_PARTITION_FAN_OUT_EXCEEDED).
    ///
    /// The limit is enforced **only at initial plan time**, against the fan-out
    /// computed from the current partition topology. It is not a runtime cap: if
    /// a partition splits mid-execution and pushes the effective fan-out above
    /// this value, the operation keeps running and is not aborted. Likewise,
    /// resuming from a continuation token does not re-check the limit — the
    /// caller already opted in when the operation was first planned.
    ///
    /// Defaults to [`DEFAULT_MAX_FAN_OUT`].
    pub max_fan_out: u32,
}

impl Default for PlanOptions {
    fn default() -> Self {
        Self {
            continuation_token_version: ContinuationTokenVersion::V2,
            full_text_score_scope: FullTextScoreScope::default(),
            max_buffered_query_window: DEFAULT_MAX_BUFFERED_QUERY_WINDOW,
            query_plan_mode: QueryPlanMode::LocalPreferred,
            max_fan_out: DEFAULT_MAX_FAN_OUT,
        }
    }
}

impl PlanOptions {
    /// Sets the format used when capturing a continuation token.
    pub fn with_continuation_token_version(mut self, version: ContinuationTokenVersion) -> Self {
        self.continuation_token_version = version;
        self
    }

    /// Sets the partitions used to calculate ranked full-text statistics.
    pub fn with_full_text_score_scope(mut self, scope: FullTextScoreScope) -> Self {
        self.full_text_score_scope = scope;
        self
    }

    /// Sets the maximum client-buffered query window and retained GROUP BY
    /// group count.
    pub fn with_max_buffered_query_window(mut self, max_buffered_query_window: u64) -> Self {
        self.max_buffered_query_window = max_buffered_query_window;
        self
    }

    /// Sets the query-plan provider selection for this query.
    pub fn with_query_plan_mode(mut self, mode: QueryPlanMode) -> Self {
        self.query_plan_mode = mode;
        self
    }

    /// Sets the maximum fan-out for a fresh cross-partition plan.
    pub fn with_max_fan_out(mut self, max_fan_out: u32) -> Self {
        self.max_fan_out = max_fan_out;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::PlanOptions;
    use crate::driver::dataflow::{
        planner::validate_buffered_query,
        query_plan::{DistinctType, QueryInfo, QueryPlan},
    };

    #[test]
    fn buffered_admission_uses_plan_default_and_explicit_values() {
        let mut query = QueryPlan {
            query_info: Some(QueryInfo {
                distinct_type: DistinctType::Unordered,
                top: Some(1000),
                ..Default::default()
            }),
            ..Default::default()
        };
        for (maximum, take, accepted) in [
            (None, Some(1000), true),
            (None, Some(1001), false),
            (Some(1001), Some(1001), true),
            (Some(999), Some(1000), false),
            (Some(0), Some(0), true),
            (Some(0), Some(1), false),
            (Some(u64::MAX), None, false),
        ] {
            let options = maximum.map_or_else(PlanOptions::default, |maximum| {
                PlanOptions::default().with_max_buffered_query_window(maximum)
            });
            query.query_info.as_mut().unwrap().top = take;
            let result = validate_buffered_query(&query, options.max_buffered_query_window);
            assert_eq!(
                result.is_ok(),
                accepted,
                "maximum={maximum:?}, take={take:?}"
            );
            if let Err(error) = result {
                assert_eq!(
                    error.status(),
                    crate::error::status_codes::CLIENT_BUFFERED_QUERY_REQUIRES_FINITE_WINDOW
                );
            }
        }
    }
}
