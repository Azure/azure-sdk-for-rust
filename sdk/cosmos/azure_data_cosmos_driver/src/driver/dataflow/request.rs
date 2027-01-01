// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Request leaf node for the dataflow pipeline.

use crate::driver::dataflow::PipelineResponse;
use std::{sync::Arc, time::Instant};

use async_trait::async_trait;

use crate::models::{CosmosOperation, FeedRange, PartitionKey};

use super::recovery_diagnostics::RecoveryDiagnostics;
use super::{
    PageResult, PartitionRoutingRefresh, PipelineContext, PipelineNode, PipelineNodeState,
    ResolvedRange,
};

/// The target of a request node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RequestTarget {
    /// The request is to a non-partitioned resource (databases, containers, offers, etc.)
    NonPartitioned,

    /// A single logical partition key, optionally paired with its current
    /// physical partition identity for PPCB/PPAF attribution.
    LogicalPartitionKey {
        /// Logical key used to route the request.
        partition_key: PartitionKey,
        /// Cache-resolved physical identity. This is internal metadata and is
        /// not emitted as the partition-key-range request header.
        resolved_partition_key_range_id: Option<String>,
        /// Ancestors whose session vectors can seed a freshly split child.
        resolved_partition_key_range_parents: Vec<String>,
    },

    /// An EPK slice that must be queried inside a broader physical partition key range
    /// (assuming the cached topology remains valid).
    EffectivePartitionKeyRange {
        /// Owned work for checkpoints and topology recovery, even when SQL enforces it.
        range: Option<FeedRange>,
        /// SQL and the caller's scope enforce the entire owned window.
        sql_enforced: bool,
        /// Partition key range ID containing `range`.
        partition_key_range_id: String,
        /// Ancestors whose session vectors can seed this range after a split.
        partition_key_range_parents: Vec<String>,
        /// EPK range owned by the physical partition key range ID.
        partition_key_range: FeedRange,
    },
}

impl RequestTarget {
    /// Creates a logical-partition target with an optional physical identity.
    pub(crate) fn logical_partition_key(
        partition_key: PartitionKey,
        resolved_partition_key_range_id: Option<String>,
    ) -> Self {
        Self::LogicalPartitionKey {
            partition_key,
            resolved_partition_key_range_id,
            resolved_partition_key_range_parents: Vec::new(),
        }
    }

    /// Creates a logical target with a parent-aware physical identity.
    pub(crate) fn logical_partition_key_with_parents(
        partition_key: PartitionKey,
        resolved_partition_key_range_id: String,
        resolved_partition_key_range_parents: Vec<String>,
    ) -> Self {
        Self::LogicalPartitionKey {
            partition_key,
            resolved_partition_key_range_id: Some(resolved_partition_key_range_id),
            resolved_partition_key_range_parents,
        }
    }

    /// Creates a target for an effective partition key range inside a physical partition.
    #[cfg(test)]
    pub(crate) fn effective_partition_key_range(
        range: FeedRange,
        partition_key_range_id: String,
        partition_key_range: FeedRange,
    ) -> Self {
        Self::effective_partition_key_range_with_parents(
            range,
            partition_key_range_id,
            Vec::new(),
            partition_key_range,
        )
    }

    /// Creates an effective-range target with parent-aware physical identity.
    pub(crate) fn effective_partition_key_range_with_parents(
        range: FeedRange,
        partition_key_range_id: String,
        partition_key_range_parents: Vec<String>,
        partition_key_range: FeedRange,
    ) -> Self {
        let range = if range == partition_key_range {
            None
        } else {
            Some(range)
        };

        Self::EffectivePartitionKeyRange {
            range,
            sql_enforced: false,
            partition_key_range_id,
            partition_key_range_parents,
            partition_key_range,
        }
    }

    /// Only elide a filter for the sole complete plan window on this partition.
    /// Co-located IN values, explicit ranges, and independent checkpoints
    /// still need their own filters.
    pub(super) fn with_query_routing(
        mut self,
        scope: Option<&FeedRange>,
        plan_ranges: &[FeedRange],
    ) -> Self {
        let Self::EffectivePartitionKeyRange {
            range: Some(owned),
            partition_key_range: physical,
            sql_enforced,
            ..
        } = &mut self
        else {
            return self;
        };
        if scope.is_some_and(|s| !s.is_logical_partition() && !physical.is_subset_of(s)) {
            return self;
        }
        let first = plan_ranges.partition_point(|r| r.max_exclusive() <= physical.min_inclusive());
        if let [plan, rest @ ..] = &plan_ranges[first..] {
            *sql_enforced = rest
                .first()
                .is_none_or(|r| r.min_inclusive() >= physical.max_exclusive())
                && owned.min_inclusive() == plan.min_inclusive().max(physical.min_inclusive())
                && owned.max_exclusive() == plan.max_exclusive().min(physical.max_exclusive());
        }
        self
    }

    /// Returns the EPK slice owned by this request target, if any.
    fn owned_range(&self) -> Option<&FeedRange> {
        match self {
            RequestTarget::EffectivePartitionKeyRange {
                range,
                partition_key_range,
                ..
            } => Some(range.as_ref().unwrap_or(partition_key_range)),
            _ => None,
        }
    }
}

pub(crate) fn intersect_feed_ranges(left: &FeedRange, right: &FeedRange) -> Option<FeedRange> {
    let min = if left.min_inclusive() >= right.min_inclusive() {
        left.min_inclusive().clone()
    } else {
        right.min_inclusive().clone()
    };
    let max = if left.max_exclusive() <= right.max_exclusive() {
        left.max_exclusive().clone()
    } else {
        right.max_exclusive().clone()
    };

    // Panicking is acceptable here since we know that left and right should be valid ranges, and thus the intersection must be too.
    (min < max).then(|| FeedRange::new(min, max).expect("we just computed valid range bounds"))
}

#[derive(Debug, PartialEq, Eq)]
enum RequestState {
    /// No request has been sent yet. The next page will trigger the initial request.
    Initial,

    /// A request has been sent and a server continuation token has been received, but not all pages have been drained yet. The next page will trigger a request with the continuation token.
    Continuing { continuation: String },

    /// All pages have been drained. No further requests will be sent.
    Drained,
}

/// Leaf node that executes one Cosmos DB request per page.
///
/// The `operation` is held as an `Arc<CosmosOperation>` so the same logical
/// operation can be shared across many `Request` nodes (e.g. in a fan-out
/// `SequentialDrain` over multiple partitions) without paying for one full
/// `CosmosOperation` copy per node. Per-request differences are applied at
/// execution time via [`OperationOverrides`](crate::pipeline::OperationOverrides),
/// not by mutating the shared operation.
pub(crate) struct Request {
    operation: Arc<CosmosOperation>,
    target: RequestTarget,
    state: RequestState,
}

impl Request {
    /// Creates a request node.
    pub(crate) fn new(
        operation: Arc<CosmosOperation>,
        target: RequestTarget,
        initial_continuation: Option<String>,
    ) -> Self {
        let initial_state = if let Some(token) = initial_continuation {
            RequestState::Continuing {
                continuation: token,
            }
        } else {
            RequestState::Initial
        };
        Self {
            operation,
            target,
            state: initial_state,
        }
    }

    #[cfg(test)]
    /// Returns the operation this request node executes.
    pub(crate) fn operation(&self) -> &CosmosOperation {
        &self.operation
    }

    #[cfg(test)]
    /// Returns the target this request node uses for routing.
    pub(crate) fn target(&self) -> &RequestTarget {
        &self.target
    }
}

#[async_trait]
impl PipelineNode for Request {
    async fn next_page(
        &mut self,
        context: &mut PipelineContext<'_>,
    ) -> crate::error::Result<PageResult> {
        let continuation = match &self.state {
            RequestState::Initial => None,
            RequestState::Continuing { continuation } => Some(continuation.clone()),
            RequestState::Drained => return Ok(PageResult::Drained),
        };

        // A different operation may have refreshed the shared routing map after
        // this reusable leaf was planned. Keep internal PPCB/PPAF and session
        // identity current before every page while preserving logical-key
        // routing when resolution is unavailable.
        self.refresh_logical_partition_identity(context, PartitionRoutingRefresh::UseCached)
            .await;

        tracing::trace!(
            target = ?self.target,
            state = ?self.state,
            "executing request node"
        );

        match context
            .execute_request(
                &self.operation,
                self.target.clone(),
                PartitionRoutingRefresh::UseCached,
                continuation.clone(),
            )
            .await
        {
            Ok(response) => Ok(self.handle_response(response)),
            Err(error) if error.status().is_partition_topology_change() => {
                self.handle_partition_topology_change(context, error, continuation)
                    .await
            }
            Err(error) => Err(error),
        }
    }

    #[cfg(test)]
    fn into_children(self) -> Vec<Box<dyn PipelineNode>> {
        Vec::new()
    }

    fn snapshot_state(&self) -> crate::error::Result<PipelineNodeState> {
        Ok(match &self.state {
            RequestState::Initial => PipelineNodeState::Request {
                server_continuation: None,
            },
            RequestState::Continuing { continuation } => PipelineNodeState::Request {
                server_continuation: Some(continuation.clone()),
            },
            RequestState::Drained => PipelineNodeState::Drained,
        })
    }

    fn feed_range(&self) -> Option<&FeedRange> {
        self.target.owned_range()
    }

    fn topology_can_change(&self) -> bool {
        // Only requests targeting EPK ranges can be affected by partition topology changes that require splitting or merging.
        // A non-partitioned request can't be affected because it doesn't rely on partition routing.
        // A logical partition key request shouldn't be affected because the gateway should route it to the correct partition even if splits have occurred,
        // but in the unlikely event it is, we retry once inline and have no need to split since a given LPK can never span multiple physical partitions.
        matches!(
            self.target,
            RequestTarget::EffectivePartitionKeyRange { .. }
        )
    }

    fn fan_out_width(&self) -> usize {
        // A Request is a single leaf targeting one partition.
        1
    }
}

impl Request {
    async fn refresh_logical_partition_identity(
        &mut self,
        context: &mut PipelineContext<'_>,
        refresh: PartitionRoutingRefresh,
    ) {
        let partition_key = match &self.target {
            RequestTarget::LogicalPartitionKey { partition_key, .. } => partition_key.clone(),
            _ => return,
        };

        let resolved = match self.operation.target() {
            Some(range) => match context.resolve_ranges_if_available(range, refresh).await {
                Ok(Some(ranges)) => {
                    let resolved = super::single_resolved_range(&ranges);
                    if resolved.is_none() {
                        tracing::debug!(
                            resolved_range_count = ranges.len(),
                            "logical partition resolution did not return exactly one physical partition"
                        );
                    }
                    resolved
                        .map(|range| (range.partition_key_range_id.clone(), range.parents.clone()))
                }
                Ok(None) => None,
                Err(error) => {
                    tracing::debug!(
                        error = %error,
                        ?refresh,
                        "logical partition resolution failed; continuing without a physical partition identity"
                    );
                    None
                }
            },
            None => None,
        };

        self.target = match resolved {
            Some((id, parents)) => {
                RequestTarget::logical_partition_key_with_parents(partition_key, id, parents)
            }
            None => RequestTarget::logical_partition_key(partition_key, None),
        };
    }

    fn handle_response(&mut self, response: PipelineResponse) -> PageResult {
        if self.operation.is_change_feed() {
            return self.handle_change_feed_response(response);
        }

        let continuation = response.headers().continuation.clone();
        tracing::trace!(
            target = ?self.target,
            status = ?response.status(),
            output_continuation = ?continuation,
            "request completed"
        );
        self.state = if let Some(token) = continuation {
            RequestState::Continuing {
                continuation: token,
            }
        } else {
            RequestState::Drained
        };
        tracing::trace!(target = ?self.target, state = ?self.state, "updated request state after response");
        let is_terminal = matches!(self.state, RequestState::Drained);
        PageResult::Page {
            response,
            is_terminal,
        }
    }

    /// Handles a change feed response.
    ///
    /// Change feed is an unbounded stream: the consumer polls indefinitely and
    /// the service signals "no new changes" with `304 Not Modified` rather than
    /// ending the feed. Two behaviors differ from a normal feed read:
    ///
    /// 1. The continuation token is carried by the **ETag** header (re-sent as
    ///    `If-None-Match` on the next poll), not `x-ms-continuation`.
    /// 2. The request must **never** transition to `Drained`. Even a `304` with
    ///    no body advances the ETag, and the next poll resumes from there.
    fn handle_change_feed_response(&mut self, response: PipelineResponse) -> PageResult {
        let etag = response.headers().etag.as_ref().map(|e| e.to_string());
        tracing::trace!(
            target = ?self.target,
            status = ?response.status(),
            output_etag = ?etag,
            "change feed request completed"
        );
        if let Some(token) = etag {
            self.state = RequestState::Continuing {
                continuation: token,
            };
        }
        // If the response carried no ETag (unexpected for a change feed read),
        // keep the prior state so the next poll can retry rather than ending
        // the stream prematurely. The change feed is never terminal.
        PageResult::Page {
            response,
            is_terminal: false,
        }
    }

    async fn handle_partition_topology_change(
        &mut self,
        context: &mut PipelineContext<'_>,
        error: crate::error::CosmosError,
        continuation: Option<String>,
    ) -> crate::error::Result<PageResult> {
        // Each pipeline invocation owns fresh diagnostics; retain the failed
        // invocation until its recovery produces a page or terminal error.
        let prior_diagnostics = error.diagnostics();
        match &self.target {
            RequestTarget::NonPartitioned => {
                // Non-partitioned resources don't have partition topology changes.
                Err(error)
            }
            RequestTarget::LogicalPartitionKey { .. } => {
                // This shouldn't really happen, but it's been observed.
                // Since the original request had a logical partition key,
                // the gateway should have been able to route the request
                // to the correct partition even if it has split.
                // Refresh the internal physical identity for PPCB/PPAF, then
                // retry once while continuing to route by the logical key.
                self.refresh_logical_partition_identity(
                    context,
                    PartitionRoutingRefresh::ForceRefresh,
                )
                .await;
                let mut recovery = RecoveryDiagnostics::default();
                recovery.absorb(prior_diagnostics);
                let response = context
                    .execute_request(
                        &self.operation,
                        self.target.clone(),
                        PartitionRoutingRefresh::ForceRefresh,
                        continuation,
                    )
                    .await
                    .map_err(|error| recovery.attach_error(error))?;
                Ok(self.handle_response(recovery.attach_response(response)))
            }
            RequestTarget::EffectivePartitionKeyRange { .. } => {
                let range = self
                    .target
                    .owned_range()
                    .expect("effective partition key range target must have an owned range")
                    .clone();
                let mut recovery = RecoveryDiagnostics::default();
                recovery.absorb(prior_diagnostics);
                let replacements = self
                    .split_for_topology_change(context, &range, &mut recovery)
                    .await
                    .map_err(|error| recovery.attach_error(error))?;
                Ok(PageResult::SplitRequired {
                    replacements: replacements.with_diagnostics(recovery.take()),
                })
            }
        }
    }

    /// Resolves the current topology for this node's EPK range and returns
    /// a `SplitRequired` result with replacement nodes for each sub-range.
    async fn split_for_topology_change(
        &self,
        context: &mut PipelineContext<'_>,
        range: &FeedRange,
        recovery: &mut RecoveryDiagnostics,
    ) -> crate::error::Result<super::SplitReplacements> {
        let started = Instant::now();
        let result = context
            .resolve_ranges(range, PartitionRoutingRefresh::ForceRefresh)
            .await;
        let duration = started.elapsed();
        if let Some(prior) = recovery.take() {
            let RequestTarget::EffectivePartitionKeyRange {
                partition_key_range_id,
                ..
            } = &self.target
            else {
                unreachable!("only EPK targets require replacement");
            };
            let ranges = result.as_ref().map(Vec::as_slice).unwrap_or(&[]);
            recovery.absorb(Some(Arc::new(
                prior.with_topology_recovery(
                    partition_key_range_id,
                    range,
                    duration,
                    result
                        .as_ref()
                        .err()
                        .and_then(|error| error.diagnostics())
                        .map_or(std::time::Duration::ZERO, |diagnostics| {
                            diagnostics.duration()
                        }),
                    result.as_ref().err().map(|error| error.status()),
                    ranges.iter().map(|resolved| {
                        (
                            resolved.partition_key_range_id.clone(),
                            resolved.range.min_inclusive().to_hex(),
                            resolved.range.max_exclusive().to_hex(),
                        )
                    }),
                ),
            )));
        }
        let resolved = result?;

        let continuation = match &self.state {
            RequestState::Continuing { continuation } => Some(continuation.clone()),
            _ => None,
        };

        let replacement_nodes: Vec<Box<dyn PipelineNode>> = resolved
            .into_iter()
            .map(|resolved_range| {
                let ResolvedRange {
                    partition_key_range_id,
                    parents,
                    range: resolved_range,
                } = resolved_range;
                // A non-overlapping range means the topology provider broke its
                // contract; surface it as the same typed error the tiling check
                // below raises rather than panicking.
                let owned_range = intersect_feed_ranges(&resolved_range, range).ok_or_else(|| {
                    super::node::split_replacement_invalid(format!(
                        "topology provider returned range [{}, {}) which does not overlap the request's owned range [{}, {})",
                        resolved_range.min_inclusive().to_hex(),
                        resolved_range.max_exclusive().to_hex(),
                        range.min_inclusive().to_hex(),
                        range.max_exclusive().to_hex(),
                    ))
                })?;

                // A split cannot introduce a second SQL window into a child.
                // A wider replacement after a merge can, so keep its filter.
                let inherit_sql = matches!(&self.target, RequestTarget::EffectivePartitionKeyRange {
                    sql_enforced: true, partition_key_range, ..
                } if resolved_range.is_subset_of(partition_key_range));
                let mut target = RequestTarget::effective_partition_key_range_with_parents(
                    owned_range,
                    partition_key_range_id,
                    parents,
                    resolved_range,
                );
                if inherit_sql {
                    target = target.with_query_routing(self.operation.target(), std::slice::from_ref(range));
                }

                Ok(Box::new(Request::new(
                    self.operation.clone(),
                    target,
                    continuation.clone(),
                )) as Box<dyn PipelineNode>)
            })
            .collect::<crate::error::Result<Vec<_>>>()?;

        super::node::SplitReplacements::try_tiling(range, replacement_nodes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::dataflow::{mocks::*, RequestExecutor, ResolvedRange, TopologyProvider};
    use crate::models::{
        effective_partition_key::EffectivePartitionKey, ContainerProperties, ContainerReference,
        FeedRange, ItemReference, PartitionKeyDefinition,
    };

    #[derive(Clone, Debug)]
    struct PhysicalPartitionSpec {
        partition_key_range_id: String,
        parents: Vec<String>,
        range: FeedRange,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RequestSpec {
        target: RequestTarget,
        continuation: Option<String>,
    }

    struct ScenarioTopologyProvider {
        resolved_ranges: Vec<ResolvedRange>,
    }

    impl ScenarioTopologyProvider {
        fn new(partitions: &[PhysicalPartitionSpec]) -> Self {
            Self {
                resolved_ranges: partitions
                    .iter()
                    .map(|partition| ResolvedRange {
                        partition_key_range_id: partition.partition_key_range_id.clone(),
                        parents: partition.parents.clone(),
                        range: partition.range.clone(),
                    })
                    .collect(),
            }
        }
    }

    impl TopologyProvider for ScenarioTopologyProvider {
        fn resolve_ranges<'a>(
            &'a mut self,
            range: &'a FeedRange,
            _refresh: PartitionRoutingRefresh,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<Vec<ResolvedRange>>> {
            let resolved = self
                .resolved_ranges
                .iter()
                .filter(|candidate| {
                    candidate.range.min_inclusive() < range.max_exclusive()
                        && candidate.range.max_exclusive() > range.min_inclusive()
                })
                .cloned()
                .collect::<Vec<_>>();

            Box::pin(async move {
                if resolved.is_empty() {
                    Err(crate::error::CosmosError::builder()
                        .with_status(crate::error::CosmosStatus::new(
                            azure_core::http::StatusCode::BadRequest,
                        ))
                        .with_message("scenario topology produced no overlapping ranges")
                        .build())
                } else {
                    Ok(resolved)
                }
            })
        }
    }

    struct AlwaysGoneRequestExecutor;

    impl RequestExecutor for AlwaysGoneRequestExecutor {
        fn execute_request<'a>(
            &'a mut self,
            _operation: &'a CosmosOperation,
            _target: RequestTarget,
            _partition_routing_refresh: PartitionRoutingRefresh,
            _continuation: Option<String>,
        ) -> futures::future::BoxFuture<'a, crate::error::Result<PipelineResponse>> {
            Box::pin(async { Err(gone_error()) })
        }
    }

    fn physical_partition(
        min: &str,
        max: &str,
        partition_key_range_id: &str,
    ) -> crate::error::Result<PhysicalPartitionSpec> {
        Ok(PhysicalPartitionSpec {
            partition_key_range_id: partition_key_range_id.to_string(),
            parents: Vec::new(),
            range: FeedRange::new(
                EffectivePartitionKey::try_from(min)?,
                EffectivePartitionKey::try_from(max)?,
            )?,
        })
    }

    fn physical_partition_with_parents(
        min: &str,
        max: &str,
        partition_key_range_id: &str,
        parents: &[&str],
    ) -> crate::error::Result<PhysicalPartitionSpec> {
        let mut partition = physical_partition(min, max, partition_key_range_id)?;
        partition.parents = parents.iter().map(|parent| (*parent).to_string()).collect();
        Ok(partition)
    }

    fn logical_partition_operation() -> CosmosOperation {
        let account = crate::models::AccountReference::with_account_key(
            url::Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "dGVzdA==",
        );
        let properties = ContainerProperties {
            id: "coll".into(),
            partition_key: serde_json::from_str::<PartitionKeyDefinition>(
                r#"{"paths":["/pk"],"version":2}"#,
            )
            .unwrap(),
            vector_embedding_policy: None,
            system_properties: Default::default(),
        };
        let container =
            ContainerReference::new(account, "db", "db_rid", "coll", "coll_rid", &properties);
        CosmosOperation::read_item(ItemReference::from_name(
            &container,
            PartitionKey::from("pk"),
            "item",
        ))
    }

    fn logical_resolved_range(id: &str, parents: &[&str]) -> ResolvedRange {
        ResolvedRange {
            partition_key_range_id: id.to_string(),
            parents: parents.iter().map(|parent| (*parent).to_string()).collect(),
            range: FeedRange::full(),
        }
    }

    fn request_spec(target: RequestTarget, continuation: Option<&str>) -> RequestSpec {
        RequestSpec {
            target,
            continuation: continuation.map(str::to_owned),
        }
    }

    fn partition_key_request(
        min: &str,
        max: &str,
        partition_key_range_id: &str,
        continuation: Option<&str>,
    ) -> crate::error::Result<RequestSpec> {
        Ok(request_spec(
            effective_partition_key_range_target(min, max, partition_key_range_id, min, max)?,
            continuation,
        ))
    }

    fn partition_key_request_with_parents(
        min: &str,
        max: &str,
        partition_key_range_id: &str,
        parents: &[&str],
        continuation: Option<&str>,
    ) -> crate::error::Result<RequestSpec> {
        let range = FeedRange::new(
            EffectivePartitionKey::try_from(min)?,
            EffectivePartitionKey::try_from(max)?,
        )?;
        Ok(request_spec(
            RequestTarget::effective_partition_key_range_with_parents(
                range.clone(),
                partition_key_range_id.to_string(),
                parents.iter().map(|parent| (*parent).to_string()).collect(),
                range,
            ),
            continuation,
        ))
    }

    fn effective_partition_key_request(
        min: &str,
        max: &str,
        partition_key_range_id: &str,
        partition_min: &str,
        partition_max: &str,
        continuation: Option<&str>,
    ) -> crate::error::Result<RequestSpec> {
        Ok(request_spec(
            effective_partition_key_range_target(
                min,
                max,
                partition_key_range_id,
                partition_min,
                partition_max,
            )?,
            continuation,
        ))
    }

    fn build_request(spec: RequestSpec) -> Request {
        Request::new(Arc::new(operation()), spec.target, spec.continuation)
    }

    fn snapshot_request(request: &Request) -> RequestSpec {
        let continuation = match &request.state {
            RequestState::Initial => None,
            RequestState::Continuing { continuation } => Some(continuation.clone()),
            RequestState::Drained => panic!("scenario helper should not produce drained requests"),
        };

        RequestSpec {
            target: request.target.clone(),
            continuation,
        }
    }

    async fn apply_topology_round(
        requests: Vec<Request>,
        partitions: &[PhysicalPartitionSpec],
    ) -> Vec<Request> {
        let mut executor = AlwaysGoneRequestExecutor;
        let mut topology = ScenarioTopologyProvider::new(partitions);
        let mut rewritten = Vec::new();

        for mut request in requests {
            let mut context = PipelineContext::new(&mut executor, Some(&mut topology));
            match request.next_page(&mut context).await.unwrap() {
                PageResult::SplitRequired { replacements } => {
                    rewritten.extend(replacements.into_nodes().into_iter().map(|node| {
                        *node
                            .downcast::<Request>()
                            .expect("scenario helper should only produce request nodes")
                    }));
                }
                other => panic!("expected SplitRequired during topology rewrite, got {other:?}"),
            }
        }

        rewritten
    }

    async fn assert_topology_rewrite(
        initial_requests: Vec<RequestSpec>,
        topology_rounds: Vec<Vec<PhysicalPartitionSpec>>,
        expected_requests: Vec<RequestSpec>,
    ) {
        let mut current = initial_requests
            .into_iter()
            .map(build_request)
            .collect::<Vec<_>>();

        // Each round applies a new physical partition layout to the current request list.
        // We intentionally do not try to coalesce adjacent requests after repeated topology
        // changes; these tests care about correctness of ownership, not optimality.
        for partitions in topology_rounds {
            current = apply_topology_round(current, &partitions).await;
        }

        let actual = current.iter().map(snapshot_request).collect::<Vec<_>>();
        assert_eq!(actual, expected_requests);
    }

    fn effective_partition_key_range_target(
        min: &str,
        max: &str,
        partition_key_range_id: &str,
        partition_min: &str,
        partition_max: &str,
    ) -> crate::error::Result<RequestTarget> {
        Ok(RequestTarget::effective_partition_key_range(
            FeedRange::new(
                EffectivePartitionKey::try_from(min)?,
                EffectivePartitionKey::try_from(max)?,
            )?,
            partition_key_range_id.to_string(),
            FeedRange::new(
                EffectivePartitionKey::try_from(partition_min)?,
                EffectivePartitionKey::try_from(partition_max)?,
            )?,
        ))
    }

    #[tokio::test]
    async fn request_retries_logical_partition_key_topology_change_once() {
        let target =
            RequestTarget::logical_partition_key(PartitionKey::from("pk"), Some("old".to_string()));
        let mut request = Request::new(Arc::new(logical_partition_operation()), target, None);
        let mut executor = MockRequestExecutor::new(vec![Err(gone_error()), Ok(response(b"ok"))]);
        let mut topology = MockTopologyProvider::new(vec![
            Ok(vec![logical_resolved_range("old", &[])]),
            Ok(vec![logical_resolved_range("new", &["old"])]),
        ]);
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));

        let page = unwrap_page(request.next_page(&mut context).await);

        assert_eq!(page.body_bytes(), b"ok");
        assert_eq!(
            executor.refresh_calls,
            vec![
                PartitionRoutingRefresh::UseCached,
                PartitionRoutingRefresh::ForceRefresh
            ]
        );
        assert_eq!(executor.continuation_calls, vec![None, None]);
        assert_eq!(
            executor.target_calls,
            vec![
                RequestTarget::logical_partition_key(
                    PartitionKey::from("pk"),
                    Some("old".to_string())
                ),
                RequestTarget::logical_partition_key_with_parents(
                    PartitionKey::from("pk"),
                    "new".to_string(),
                    vec!["old".to_string()],
                ),
            ]
        );
        assert_eq!(
            topology.refresh_calls,
            vec![
                PartitionRoutingRefresh::UseCached,
                PartitionRoutingRefresh::ForceRefresh
            ]
        );
    }

    #[tokio::test]
    async fn request_returns_second_logical_partition_key_topology_change() {
        let target =
            RequestTarget::logical_partition_key(PartitionKey::from("pk"), Some("old".to_string()));
        let mut request = Request::new(Arc::new(logical_partition_operation()), target, None);
        let mut executor = MockRequestExecutor::new(vec![Err(gone_error()), Err(gone_error())]);
        let mut topology = MockTopologyProvider::new(vec![
            Ok(vec![logical_resolved_range("old", &[])]),
            Ok(vec![logical_resolved_range("new", &["old"])]),
        ]);
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));

        let error = request.next_page(&mut context).await.unwrap_err();

        assert!(error.status().is_partition_topology_change());
        assert_eq!(
            executor.refresh_calls,
            vec![
                PartitionRoutingRefresh::UseCached,
                PartitionRoutingRefresh::ForceRefresh
            ]
        );
        assert_eq!(executor.continuation_calls, vec![None, None]);
        assert_eq!(
            topology.refresh_calls,
            vec![
                PartitionRoutingRefresh::UseCached,
                PartitionRoutingRefresh::ForceRefresh
            ]
        );
    }

    #[tokio::test]
    async fn logical_partition_topology_refresh_failure_retries_without_identity() {
        let target =
            RequestTarget::logical_partition_key(PartitionKey::from("pk"), Some("old".to_string()));
        let mut request = Request::new(Arc::new(logical_partition_operation()), target, None);
        let mut executor = MockRequestExecutor::new(vec![Err(gone_error()), Ok(response(b"ok"))]);
        let mut topology = MockTopologyProvider::new(vec![
            Ok(vec![logical_resolved_range("old", &[])]),
            Err(gone_error()),
        ]);
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));

        let page = unwrap_page(request.next_page(&mut context).await);

        assert_eq!(page.body_bytes(), b"ok");
        assert_eq!(
            executor.target_calls[1],
            RequestTarget::logical_partition_key(PartitionKey::from("pk"), None)
        );
        assert_eq!(
            topology.refresh_calls,
            vec![
                PartitionRoutingRefresh::UseCached,
                PartitionRoutingRefresh::ForceRefresh
            ]
        );
    }

    #[tokio::test]
    async fn logical_partition_without_topology_provider_retries_without_identity() {
        let target =
            RequestTarget::logical_partition_key(PartitionKey::from("pk"), Some("old".to_string()));
        let mut request = Request::new(Arc::new(logical_partition_operation()), target, None);
        let mut executor = MockRequestExecutor::new(vec![Err(gone_error()), Ok(response(b"ok"))]);
        let mut context = PipelineContext::new(&mut executor, None);

        let page = unwrap_page(request.next_page(&mut context).await);

        assert_eq!(page.body_bytes(), b"ok");
        assert_eq!(
            executor.target_calls[1],
            RequestTarget::logical_partition_key(PartitionKey::from("pk"), None)
        );
    }

    #[tokio::test]
    async fn logical_partition_refreshes_identity_before_each_page() {
        let target =
            RequestTarget::logical_partition_key(PartitionKey::from("pk"), Some("0".to_string()));
        let mut request = Request::new(Arc::new(logical_partition_operation()), target, None);
        let mut executor = MockRequestExecutor::new(vec![
            Ok(response_with_continuation(b"page1", Some("token"))),
            Ok(response(b"page2")),
        ]);
        let mut topology = MockTopologyProvider::new(vec![
            Ok(vec![logical_resolved_range("0", &[])]),
            Ok(vec![logical_resolved_range("1", &["0"])]),
        ]);
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));

        assert_eq!(
            unwrap_page(request.next_page(&mut context).await).body_bytes(),
            b"page1"
        );
        assert_eq!(
            unwrap_page(request.next_page(&mut context).await).body_bytes(),
            b"page2"
        );

        assert_eq!(
            executor.target_calls,
            vec![
                RequestTarget::logical_partition_key(
                    PartitionKey::from("pk"),
                    Some("0".to_string())
                ),
                RequestTarget::logical_partition_key_with_parents(
                    PartitionKey::from("pk"),
                    "1".to_string(),
                    vec!["0".to_string()],
                ),
            ]
        );
        assert_eq!(
            topology.refresh_calls,
            vec![
                PartitionRoutingRefresh::UseCached,
                PartitionRoutingRefresh::UseCached
            ]
        );
    }

    #[tokio::test]
    async fn request_does_not_retry_non_topology_gone() {
        let mut request = Request::new(Arc::new(operation()), logical_partition_target(), None);
        let mut executor = MockRequestExecutor::new(vec![Err(non_topology_gone_error())]);
        let mut topology = NoopTopologyProvider;
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));

        let error = request.next_page(&mut context).await.unwrap_err();

        assert!(!error.status().is_partition_topology_change());
        assert_eq!(
            executor.refresh_calls,
            vec![PartitionRoutingRefresh::UseCached]
        );
        assert_eq!(executor.continuation_calls, vec![None]);
    }

    #[tokio::test]
    async fn request_tracks_server_continuation_for_next_page() {
        let mut request = Request::new(Arc::new(operation()), logical_partition_target(), None);
        let mut executor = MockRequestExecutor::new(vec![
            Ok(response_with_continuation(b"page1", Some("token-1"))),
            Ok(response_with_continuation(b"page2", Some("token-2"))),
        ]);
        let mut topology = NoopTopologyProvider;
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));

        let page1 = unwrap_page(request.next_page(&mut context).await);
        let page2 = unwrap_page(request.next_page(&mut context).await);

        assert_eq!(page1.body_bytes(), b"page1");
        assert_eq!(page2.body_bytes(), b"page2");
        assert_eq!(
            executor.continuation_calls,
            vec![None, Some("token-1".to_string())]
        );
        assert_eq!(
            request.state,
            RequestState::Continuing {
                continuation: "token-2".to_string()
            }
        );
    }

    #[tokio::test]
    async fn request_uses_restored_continuation_on_first_page() {
        let mut request = Request::new(
            Arc::new(operation()),
            logical_partition_target(),
            Some("restored-token".to_string()),
        );
        let mut executor = MockRequestExecutor::new(vec![Ok(response(b"page"))]);
        let mut topology = NoopTopologyProvider;
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));

        let page = unwrap_page(request.next_page(&mut context).await);

        assert_eq!(page.body_bytes(), b"page");
        assert_eq!(
            executor.continuation_calls,
            vec![Some("restored-token".to_string())]
        );
        assert_eq!(request.state, RequestState::Drained);
    }

    // ── Topology rewrite scenarios ───────────────────────────────────────

    #[tokio::test]
    async fn sql_window_keeps_ownership_through_split_and_filters_after_merge() -> crate::Result<()>
    {
        let window = FeedRange::new("20".try_into()?, "60".try_into()?)?;
        let target = effective_partition_key_range_target("20", "60", "0", "", "80")?
            .with_query_routing(None, &[window]);
        let children = apply_topology_round(
            vec![build_request(request_spec(target, Some("page")))],
            &[
                physical_partition("", "40", "1")?,
                physical_partition("40", "80", "2")?,
            ],
        )
        .await;
        assert_eq!(children.len(), 2);
        assert!(children.iter().all(|child| matches!(
            child.target(),
            RequestTarget::EffectivePartitionKeyRange {
                sql_enforced: true,
                ..
            }
        )));
        let merged = apply_topology_round(children, &[physical_partition("", "80", "3")?]).await;
        assert_eq!(
            merged.iter().map(snapshot_request).collect::<Vec<_>>(),
            [
                effective_partition_key_request("20", "40", "3", "", "80", Some("page"))?,
                effective_partition_key_request("40", "60", "3", "", "80", Some("page"))?,
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn topology_rewrite_handles_simple_split() -> crate::error::Result<()> {
        assert_topology_rewrite(
            vec![partition_key_request("", "80", "0", Some("server-token"))?],
            vec![vec![
                physical_partition_with_parents("", "40", "1", &["0"])?,
                physical_partition_with_parents("40", "80", "2", &["0"])?,
            ]],
            vec![
                partition_key_request_with_parents("", "40", "1", &["0"], Some("server-token"))?,
                partition_key_request_with_parents("40", "80", "2", &["0"], Some("server-token"))?,
            ],
        )
        .await;
        Ok(())
    }

    #[tokio::test]
    async fn topology_rewrite_handles_simple_merge() -> crate::error::Result<()> {
        assert_topology_rewrite(
            vec![
                partition_key_request("", "40", "left", Some("merge-token"))?,
                partition_key_request("40", "80", "right", None)?,
            ],
            vec![vec![physical_partition("", "80", "merged")?]],
            vec![
                effective_partition_key_request("", "40", "merged", "", "80", Some("merge-token"))?,
                effective_partition_key_request("40", "80", "merged", "", "80", None)?,
            ],
        )
        .await;
        Ok(())
    }

    #[tokio::test]
    async fn topology_rewrite_leaves_unchanged_neighbors_alone() -> crate::error::Result<()> {
        assert_topology_rewrite(
            vec![
                partition_key_request("", "40", "left", Some("ct"))?,
                partition_key_request("40", "80", "right", None)?,
            ],
            vec![vec![
                physical_partition("", "40", "left")?,
                physical_partition("40", "60", "right-a")?,
                physical_partition("60", "80", "right-b")?,
            ]],
            vec![
                partition_key_request("", "40", "left", Some("ct"))?,
                partition_key_request("40", "60", "right-a", None)?,
                partition_key_request("60", "80", "right-b", None)?,
            ],
        )
        .await;
        Ok(())
    }

    #[tokio::test]
    async fn topology_rewrite_can_return_from_merged_epk_slices_to_exact_pk_ranges(
    ) -> crate::error::Result<()> {
        assert_topology_rewrite(
            vec![
                effective_partition_key_request("", "40", "merged", "", "80", Some("ct"))?,
                effective_partition_key_request("40", "80", "merged", "", "80", None)?,
            ],
            vec![vec![
                physical_partition("", "40", "left")?,
                physical_partition("40", "80", "right")?,
            ]],
            vec![
                partition_key_request("", "40", "left", Some("ct"))?,
                partition_key_request("40", "80", "right", None)?,
            ],
        )
        .await;
        Ok(())
    }

    #[tokio::test]
    async fn topology_rewrite_handles_merge_then_different_split_mid_pipeline(
    ) -> crate::error::Result<()> {
        assert_topology_rewrite(
            vec![
                partition_key_request("00", "20", "a", Some("ct"))?,
                partition_key_request("20", "40", "b", None)?,
                partition_key_request("40", "80", "c", None)?,
            ],
            vec![
                vec![
                    physical_partition("00", "40", "merged-left")?,
                    physical_partition("40", "80", "c")?,
                ],
                vec![
                    physical_partition("00", "10", "split-a")?,
                    physical_partition("10", "30", "split-b")?,
                    physical_partition("30", "50", "split-c")?,
                    physical_partition("50", "80", "split-d")?,
                ],
            ],
            vec![
                partition_key_request("00", "10", "split-a", Some("ct"))?,
                effective_partition_key_request("10", "20", "split-b", "10", "30", Some("ct"))?,
                effective_partition_key_request("20", "30", "split-b", "10", "30", None)?,
                effective_partition_key_request("30", "40", "split-c", "30", "50", None)?,
                effective_partition_key_request("40", "50", "split-c", "30", "50", None)?,
                partition_key_request("50", "80", "split-d", None)?,
            ],
        )
        .await;
        Ok(())
    }

    #[tokio::test]
    async fn topology_provider_error_propagates() -> crate::error::Result<()> {
        let mut request = Request::new(Arc::new(operation()), epk_range_target()?, None);
        let mut executor = MockRequestExecutor::new(vec![Err(gone_error())]);
        let mut topology =
            MockTopologyProvider::new(vec![Err(crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(
                    azure_core::http::StatusCode::BadRequest,
                ))
                .with_message("topology fetch failed")
                .build())]);
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));

        let err = request.next_page(&mut context).await.unwrap_err();
        let rendered = err.to_string();
        assert!(
            rendered.ends_with("topology fetch failed"),
            "unexpected: {rendered}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn non_partitioned_topology_change_not_retried() {
        let mut request = Request::new(Arc::new(operation()), RequestTarget::NonPartitioned, None);
        let mut executor = MockRequestExecutor::new(vec![Err(gone_error())]);
        let mut topology = NoopTopologyProvider;
        let mut context = PipelineContext::new(&mut executor, Some(&mut topology));

        let err = request.next_page(&mut context).await.unwrap_err();
        assert!(err.status().is_partition_topology_change());
    }
}
