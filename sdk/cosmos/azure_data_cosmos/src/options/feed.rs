// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Feed/query options: paging, query metrics, and continuation tokens.

use azure_data_cosmos_driver::models::{MaxItemCountHint, SessionToken};
use azure_data_cosmos_driver::options::{
    OperationOptions, PlanOptions, DEFAULT_MAX_BUFFERED_QUERY_WINDOW, DEFAULT_MAX_FAN_OUT,
};

use crate::{
    feed::ContinuationToken,
    options::{FullTextScoreScope, QueryPlanMode},
};

/// Format used when saving query and change-feed continuation tokens.
///
/// Both supported formats can be read regardless of the selected emission
/// format. Keep the default until every process that may read a token,
/// including rollback deployments, supports the newer format.
///
/// The selected format does not add support for operations that an older SDK
/// cannot resume, such as hierarchical-prefix change feeds.
///
/// # Examples
///
/// After upgrading all token readers, explicitly select the newer format for
/// each query or change feed:
///
/// ```
/// use azure_data_cosmos::options::{
///     ChangeFeedOptions, ContinuationTokenVersion, QueryOptions,
/// };
///
/// let query_options = QueryOptions::default()
///     .with_continuation_token_version(ContinuationTokenVersion::V2);
/// let change_feed_options = ChangeFeedOptions::default()
///     .with_continuation_token_version(ContinuationTokenVersion::V2);
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ContinuationTokenVersion {
    /// Emit the original format for compatibility with older SDKs.
    ///
    /// This retains legacy change-feed checkpoint limitations: a resumed feed
    /// starts polling at the first partition, and a single-partition checkpoint
    /// does not save its original start position before the first page is read.
    #[default]
    V1,
    /// Emit the newer format, retaining change-feed starts and polling progress.
    ///
    /// Enable this only after all token readers have been upgraded. SDKs that
    /// only support the original format cannot read these tokens.
    V2,
}

/// Options that apply to feed-style operations (paged reads, queries, etc.).
///
/// These settings control paging behavior — how many items the service should
/// return per page and where to resume from. They are surfaced as a separate
/// struct so other feed-style APIs can adopt them without re-declaring the
/// same fields.
///
/// Today, `FeedOptions` is composed into [`QueryOptions`] via its
/// [`feed`](QueryOptions::feed) field; [`QueryOptions`] also exposes
/// [`with_max_item_count`](QueryOptions::with_max_item_count) and
/// [`with_continuation_token`](QueryOptions::with_continuation_token)
/// shortcuts that delegate to the inner [`FeedOptions`].
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct FeedOptions {
    /// Format to emit when saving a continuation token.
    ///
    /// Defaults to [`ContinuationTokenVersion::V1`] for rolling-upgrade and
    /// rollback compatibility. Opt in to [`ContinuationTokenVersion::V2`] only
    /// after every process that reads these tokens supports it. This also applies
    /// when resuming an existing token: its format does not select the format
    /// of newly emitted tokens.
    pub continuation_token_version: ContinuationTokenVersion,

    /// Maximum number of items the service should return per page
    /// (`x-ms-max-item-count`).
    ///
    /// `None` omits the header so the SDK / service defaults apply. See
    /// [`MaxItemCountHint`] for the two explicit values.
    ///
    /// This is a _hint_ to the server, not a client-side guarantee of the
    /// maximum returned page size. In a cross-partition query, each partition
    /// may return up to this many items, so the total page size could be up
    /// to this value times the number of partitions involved.
    pub max_item_count: Option<MaxItemCountHint>,

    /// Continuation token from a prior page iterator, used to resume the feed.
    ///
    /// See [`QueryPageIterator::to_continuation_token`](crate::feed::QueryPageIterator::to_continuation_token).
    pub continuation_token: Option<ContinuationToken>,

    /// Maximum number of request leaves planned for a fresh cross-partition operation.
    ///
    /// Cross-partition queries and change feeds are expensive by design: a
    /// container can have a very large number of physical partitions, and an
    /// accidental broad query can span all of them. Ranked full-text and hybrid
    /// queries count each statistics and component request per partition toward
    /// this limit.
    ///
    /// `None` applies the default of [`DEFAULT_MAX_FAN_OUT`]. `Some(0)` is
    /// treated the same as `None` — a fan-out of zero is meaningless, so it
    /// falls back to the default rather than rejecting every operation. To run
    /// a broader cross-partition operation, set this to a larger value — there
    /// is no separate "unlimited" setting; pass a value large enough for the
    /// workload.
    ///
    /// The limit is only checked at **initial query setup**, against the
    /// partition topology and query plan at that moment. It is not a runtime cap: if a
    /// partition splits while the operation is executing and pushes the
    /// effective fan-out above this value, the operation continues to run and is
    /// not aborted. Likewise, resuming from a `continuation_token` does not
    /// re-check the limit, since the fan-out was already accepted when the
    /// operation started.
    pub max_fan_out: Option<u32>,
}

impl FeedOptions {
    /// Sets the format used when saving query or change-feed continuation tokens.
    ///
    /// See [`continuation_token_version`](Self::continuation_token_version)
    /// for rollout guidance.
    pub fn with_continuation_token_version(mut self, version: ContinuationTokenVersion) -> Self {
        self.continuation_token_version = version;
        self
    }

    /// Sets the maximum number of items the service should return per page.
    ///
    /// Pass [`MaxItemCountHint::Limit`] with a concrete page size, or
    /// [`MaxItemCountHint::ServerDecides`] to let the service choose.
    pub fn with_max_item_count(mut self, max_item_count: MaxItemCountHint) -> Self {
        self.max_item_count = Some(max_item_count);
        self
    }

    /// Sets a continuation token to resume the feed at a previous position.
    pub fn with_continuation_token(mut self, continuation_token: ContinuationToken) -> Self {
        self.continuation_token = Some(continuation_token);
        self
    }

    /// Sets the maximum number of physical partitions a fresh cross-partition
    /// operation may fan out to.
    ///
    /// See [`max_fan_out`](Self::max_fan_out) for details. There is no separate
    /// "unlimited" setting; pass a value large enough for the workload.
    pub fn with_max_fan_out(mut self, max_fan_out: u32) -> Self {
        self.max_fan_out = Some(max_fan_out);
        self
    }

    /// Builds driver [`PlanOptions`] from these feed options, applying the
    /// default fan-out when the caller did not set one (or set it to `0`).
    ///
    /// Kept as a crate-private inherent method rather than a `From`
    /// implementation so the driver's `PlanOptions` type does not appear on
    /// this crate's public surface.
    pub(crate) fn to_plan_options(&self) -> PlanOptions {
        let max_fan_out = match self.max_fan_out {
            None | Some(0) => DEFAULT_MAX_FAN_OUT,
            Some(n) => n,
        };
        let version = match self.continuation_token_version {
            ContinuationTokenVersion::V1 => {
                azure_data_cosmos_driver::options::ContinuationTokenVersion::V1
            }
            ContinuationTokenVersion::V2 => {
                azure_data_cosmos_driver::options::ContinuationTokenVersion::V2
            }
        };
        PlanOptions::default()
            .with_max_fan_out(max_fan_out)
            .with_continuation_token_version(version)
    }
}

/// Options for query operations.
///
/// Used by [`ContainerClient::query_items()`](crate::clients::ContainerClient::query_items()).
///
/// General-purpose settings such as custom headers and excluded regions are configured
/// via the [`with_operation_options`](Self::with_operation_options) setter. See [`OperationOptions`] for details.
///
/// Paging-related settings (`max_item_count`, `continuation_token`) are configured via
/// the [`feed`](Self::feed) field — see [`FeedOptions`]. The convenience setters
/// [`with_max_item_count`](Self::with_max_item_count) and
/// [`with_continuation_token`](Self::with_continuation_token) delegate to the inner
/// [`FeedOptions`].
#[derive(Clone)]
#[non_exhaustive]
pub struct QueryOptions {
    /// Partitions used for ranked full-text statistics. Defaults to
    /// [`FullTextScoreScope::Global`]. Does not change the result scope.
    pub full_text_score_scope: FullTextScoreScope,

    /// Maximum client-side buffering for cross-partition query operations that need it.
    ///
    /// The unit depends on the operation, so treat this as a relative scale rather
    /// than a byte count. Window-gated shapes (unordered DISTINCT, non-streaming
    /// ORDER BY, and buffered hybrid search) use the global OFFSET plus effective
    /// take; cross-partition GROUP BY uses the number of unique groups.
    ///
    /// Streaming query shapes, such as streaming ORDER BY and simple unordered
    /// queries, are not affected. This limit helps prevent unexpectedly high memory
    /// use from buffered queries. Use TOP or LIMIT to constrain returned rows where
    /// supported; these clauses do not reduce the groups retained by GROUP BY.
    ///
    /// Window-gated queries require a finite TOP or LIMIT. GROUP BY does not.
    /// Defaults to 1000. Zero is a valid limit.
    pub max_buffered_query_window: u64,

    /// Query-plan provider selection for this query.
    ///
    /// Defaults to [`QueryPlanMode::LocalPreferred`].
    pub query_plan_mode: QueryPlanMode,

    /// General-purpose options that apply to this request.
    /// See [`OperationOptions`] for available settings and layered resolution behavior.
    pub operation: OperationOptions,

    /// Feed-paging options (max item count, continuation token) for this query.
    /// See [`FeedOptions`].
    pub feed: FeedOptions,

    /// Session token for session-consistent queries.
    pub session_token: Option<SessionToken>,

    /// When `true`, request that the service include index utilization metrics
    /// in the response (`x-ms-cosmos-populateindexmetrics`). The decoded JSON is
    /// surfaced via `QueryFeedPage::index_metrics()`.
    pub populate_index_metrics: Option<bool>,

    /// When `true`, request that the service include per-query metrics in the
    /// response (`x-ms-documentdb-populatequerymetrics`). Surfaced via
    /// `QueryFeedPage::query_metrics()`.
    pub populate_query_metrics: Option<bool>,
}

impl Default for QueryOptions {
    fn default() -> Self {
        Self {
            full_text_score_scope: FullTextScoreScope::default(),
            max_buffered_query_window: DEFAULT_MAX_BUFFERED_QUERY_WINDOW,
            query_plan_mode: QueryPlanMode::default(),
            operation: OperationOptions::default(),
            feed: FeedOptions::default(),
            session_token: None,
            populate_index_metrics: None,
            populate_query_metrics: None,
        }
    }
}

impl QueryOptions {
    /// Sets the format used when saving query continuation tokens.
    ///
    /// Defaults to [`ContinuationTokenVersion::V1`]. Opt in to
    /// [`ContinuationTokenVersion::V2`] only after all token readers support it.
    pub fn with_continuation_token_version(mut self, version: ContinuationTokenVersion) -> Self {
        self.feed = self.feed.with_continuation_token_version(version);
        self
    }

    /// Sets the partitions used for ranked full-text statistics.
    pub fn with_full_text_score_scope(mut self, scope: FullTextScoreScope) -> Self {
        self.full_text_score_scope = scope;
        self
    }

    /// Sets the maximum client-buffered query window and retained GROUP BY
    /// group count.
    ///
    /// GROUP BY fails if it would retain more unique groups than this value.
    pub fn with_max_buffered_query_window(mut self, max_buffered_query_window: u64) -> Self {
        self.max_buffered_query_window = max_buffered_query_window;
        self
    }

    /// Sets the query-plan provider selection for this query.
    pub fn with_query_plan_mode(mut self, mode: QueryPlanMode) -> Self {
        self.query_plan_mode = mode;
        self
    }

    /// Sets the session token for this request.
    pub fn with_session_token(mut self, session_token: impl Into<SessionToken>) -> Self {
        self.session_token = Some(session_token.into());
        self
    }

    /// Sets the [`OperationOptions`] for this request.
    pub fn with_operation_options(mut self, operation: OperationOptions) -> Self {
        self.operation = operation;
        self
    }

    /// Sets the [`FeedOptions`] (max item count, continuation token) for this query.
    pub fn with_feed_options(mut self, feed: FeedOptions) -> Self {
        self.feed = feed;
        self
    }

    /// Enables or disables index-utilization metric collection for this query.
    pub fn with_populate_index_metrics(mut self, enable: bool) -> Self {
        self.populate_index_metrics = Some(enable);
        self
    }

    /// Enables or disables per-query metric collection for this query.
    pub fn with_populate_query_metrics(mut self, enable: bool) -> Self {
        self.populate_query_metrics = Some(enable);
        self
    }

    /// Sets the maximum number of items the service should return per page.
    ///
    /// Delegates to [`FeedOptions::with_max_item_count`] on the inner
    /// [`feed`](Self::feed). Pass [`MaxItemCountHint::Limit`] with a concrete
    /// page size, or [`MaxItemCountHint::ServerDecides`] to let the service
    /// choose.
    pub fn with_max_item_count(mut self, max_item_count: MaxItemCountHint) -> Self {
        self.feed = self.feed.with_max_item_count(max_item_count);
        self
    }

    /// Sets a continuation token to resume the query at a previous position.
    ///
    /// Delegates to [`FeedOptions::with_continuation_token`] on the inner
    /// [`feed`](Self::feed).
    pub fn with_continuation_token(mut self, continuation_token: ContinuationToken) -> Self {
        self.feed = self.feed.with_continuation_token(continuation_token);
        self
    }

    pub(crate) fn to_plan_options(&self) -> PlanOptions {
        self.feed
            .to_plan_options()
            .with_max_buffered_query_window(self.max_buffered_query_window)
            .with_query_plan_mode(self.query_plan_mode)
            .with_full_text_score_scope(self.full_text_score_scope)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ContinuationTokenVersion, FeedOptions, PlanOptions, QueryOptions, QueryPlanMode,
        DEFAULT_MAX_FAN_OUT,
    };
    use crate::options::ChangeFeedOptions;
    use azure_data_cosmos_driver::options::ContinuationTokenVersion as DriverVersion;

    #[test]
    fn token_emission_policy_is_forwarded_without_changing_driver_default() {
        assert_eq!(
            PlanOptions::default().continuation_token_version,
            DriverVersion::V2
        );
        assert_eq!(
            FeedOptions::default()
                .to_plan_options()
                .continuation_token_version,
            DriverVersion::V1
        );
        for (version, expected) in [
            (ContinuationTokenVersion::V1, DriverVersion::V1),
            (ContinuationTokenVersion::V2, DriverVersion::V2),
        ] {
            assert_eq!(
                QueryOptions::default()
                    .with_continuation_token_version(version)
                    .to_plan_options()
                    .continuation_token_version,
                expected
            );
            assert_eq!(
                ChangeFeedOptions::default()
                    .with_continuation_token_version(version)
                    .feed
                    .to_plan_options()
                    .continuation_token_version,
                expected
            );
        }
    }

    #[test]
    fn query_plan_options_preserve_defaults() {
        let plan = QueryOptions::default().to_plan_options();
        assert_eq!(plan.max_buffered_query_window, 1000);
        assert_eq!(plan.query_plan_mode, QueryPlanMode::LocalPreferred);
        assert_eq!(plan.max_fan_out, DEFAULT_MAX_FAN_OUT);
        assert_eq!(
            plan.full_text_score_scope,
            azure_data_cosmos_driver::options::FullTextScoreScope::Global
        );
    }

    #[test]
    fn query_plan_options_map_query_fields_and_feed_limits() {
        for maximum in [0, 999, 1001, u64::MAX] {
            for mode in [QueryPlanMode::LocalPreferred, QueryPlanMode::GatewayOnly] {
                for (max_fan_out, expected) in [(0, DEFAULT_MAX_FAN_OUT), (250, 250)] {
                    let options = QueryOptions::default()
                        .with_max_buffered_query_window(100)
                        .with_max_buffered_query_window(maximum)
                        .with_query_plan_mode(mode)
                        .with_feed_options(FeedOptions::default().with_max_fan_out(max_fan_out));
                    let plan = options.to_plan_options();
                    assert_eq!(plan.max_buffered_query_window, maximum);
                    assert_eq!(plan.query_plan_mode, mode);
                    assert_eq!(plan.max_fan_out, expected);
                    assert_eq!(
                        plan.full_text_score_scope,
                        azure_data_cosmos_driver::options::FullTextScoreScope::Global
                    );
                }
            }
        }
    }

    #[test]
    fn full_text_scope_is_forwarded_to_the_driver() {
        for scope in [
            azure_data_cosmos_driver::options::FullTextScoreScope::Global,
            azure_data_cosmos_driver::options::FullTextScoreScope::Local,
        ] {
            let options = QueryOptions::default().with_full_text_score_scope(scope);
            assert_eq!(options.full_text_score_scope, scope);
            assert_eq!(options.to_plan_options().full_text_score_scope, scope);
        }
    }

    #[test]
    fn plan_options_uses_default_fan_out_when_unset() {
        let plan_options = FeedOptions::default().to_plan_options();
        assert_eq!(plan_options.max_fan_out, DEFAULT_MAX_FAN_OUT);
    }

    #[test]
    fn plan_options_treats_zero_fan_out_as_default() {
        let feed = FeedOptions::default().with_max_fan_out(0);
        let plan_options = feed.to_plan_options();
        assert_eq!(plan_options.max_fan_out, DEFAULT_MAX_FAN_OUT);
    }

    #[test]
    fn plan_options_carries_explicit_fan_out() {
        let feed = FeedOptions::default().with_max_fan_out(250);
        let plan_options = feed.to_plan_options();
        assert_eq!(plan_options.max_fan_out, 250);
    }
}
