// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Partition split and merge recovery using create-children-then-delete-parent.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use azure_core::http::StatusCode;
use time::OffsetDateTime;

use crate::{
    change_feed::{
        processor::{
            cancellation::RunCancellation,
            diagnostics::{ChangeFeedProcessorPhase as DiagnosticPhase, DiagnosticEvent, Phase},
            errors::conflict as topology_conflict_error,
            lease_store::{
                lease_id, validate_lease, validate_lease_range, LeaseDocument, LeaseRecordType,
            },
            ownership::{self, retry, MutationGuard, OwnedLease, EXPIRATION},
        },
        ChangeFeedLeaseStore, LeaseStoreEntry, LeaseStoreMutation, LeaseStoreRetryDisposition,
        LeaseStoreWriteOutcome, LEASE_OPERATION_TIMEOUT,
    },
    clock::Clock,
    models::{
        partition_key_range::PartitionKeyRangeStatus, ChangeFeedMode, ContainerReference,
        ContinuationToken, FeedRange,
    },
    CosmosDriver, CosmosError, CosmosErrorBuilder, Result,
};

// ============================================================================
// Split/merge detection & error helpers
// ============================================================================

/// Returns whether `error` is a Cosmos DB `410 Gone` partition split/merge sub-status (`1002`/`1007`/`1008`).
pub(crate) fn is_partition_split_or_merge(error: &CosmosError) -> bool {
    error.status().status_code() == StatusCode::Gone
        && error
            .status()
            .sub_status()
            .is_some_and(|value| matches!(u16::from(value), 1002 | 1007 | 1008))
}

// ============================================================================
// Split & merge recovery (step 1 -> step 4)
// ============================================================================

/// Handles a partition split or merge for `owned_lease`.
///
/// - Physical merge/remap (1 intersection): clears suspension and resumes normal polling.
/// - Partition split (2+ intersections): creates all child leases inheriting persisted parent
///   progress, then conditionally deletes the parent lease.
pub(crate) async fn recover_split_or_merge(
    source: &CosmosDriver,
    container: &ContainerReference,
    owned_lease: &Arc<OwnedLease>,
) -> Result<()> {
    let mut diagnostic = Phase::new(
        owned_lease.cancellation.diagnostics(),
        DiagnosticPhase::TopologyRecovery,
        Some(owned_lease.lease_id()),
    );
    owned_lease.diagnostic_event(
        DiagnosticEvent::TopologyDecision,
        DiagnosticPhase::TopologyRecovery,
        "Parent polling suspended. Validated successors will inherit only persisted parent progress; unsaved acknowledgments may replay.",
    );
    let result = diagnostic
        .scope(execute_split_or_merge_recovery(
            source,
            container,
            owned_lease,
        ))
        .await;
    diagnostic.finish(
        &result,
        "Topology recovery failed; durable lease records are preserved for retry or restart.",
        false,
    );
    result
}

async fn execute_split_or_merge_recovery(
    source: &CosmosDriver,
    container: &ContainerReference,
    owned_lease: &Arc<OwnedLease>,
) -> Result<()> {
    let clock = &owned_lease.clock;
    let cancellation = owned_lease.cancellation.as_ref();

    // 1. Refresh online physical partition key ranges overlapping this parent lease.
    let parent_range = owned_lease.feed_range();
    let resolved =
        fetch_online_overlapping_ranges(source, container, &parent_range, clock, cancellation)
            .await?;

    // 2. Lock parent state (settling any in-flight renewal/checkpoint), clip intersections,
    //    and snapshot persisted parent progress.
    let (children, expires, parent_id) = {
        let state = cancellation
            .wait(ownership::bounded(
                clock,
                clock.now() + LEASE_OPERATION_TIMEOUT,
                async { Ok(owned_lease.state.lock().await) },
            ))
            .await?;
        if !owned_lease.can_mutate() {
            return Err(topology_conflict_error("recovery acquisition ended"));
        }
        let parent_range = &state.lease.feed_range;
        let mut children = Vec::new();
        for physical in resolved {
            let physical = FeedRange::new(physical.min_inclusive, physical.max_exclusive)?;
            if let Some(intersection) =
                crate::driver::dataflow::intersect_feed_ranges(parent_range, &physical)
            {
                validate_lease_range(&intersection)?;
                let continuation_token = state
                    .lease
                    .continuation_token
                    .as_ref()
                    .map(|token| {
                        ContinuationToken::from_string(token.clone())
                            .for_cfp_range(
                                container.rid(),
                                state.lease.feed_mode == ChangeFeedMode::AllVersionsAndDeletes,
                                parent_range,
                                &intersection,
                            )
                            .map(|token| token.as_str().to_owned())
                    })
                    .transpose()?;
                children.push(LeaseDocument {
                    id: lease_id(&intersection),
                    record_type: LeaseRecordType::Lease,
                    workload_identity: owned_lease.workload_identity.clone(),
                    feed_mode: state.lease.feed_mode,
                    feed_range: intersection,
                    owner: None,
                    continuation_token,
                    last_heartbeat_at: None,
                    processed_at: state.lease.processed_at,
                });
            }
        }
        children.sort_by(|a, b| {
            (a.feed_range.min_inclusive(), a.feed_range.max_exclusive())
                .cmp(&(b.feed_range.min_inclusive(), b.feed_range.max_exclusive()))
        });
        let mut cursor = parent_range.min_inclusive();
        for child in &children {
            if child.feed_range.min_inclusive() != cursor {
                return Err(topology_conflict_error(
                    "incomplete topology has gap/overlap",
                ));
            }
            cursor = child.feed_range.max_exclusive();
        }
        if cursor != parent_range.max_exclusive() || children.is_empty() {
            return Err(topology_conflict_error("incomplete overlapping topology"));
        }
        if children.len() == 1 {
            owned_lease.resume_after_merge();
            owned_lease.diagnostic_event(
                DiagnosticEvent::TopologyDecision,
                DiagnosticPhase::TopologyRecovery,
                "Physical remapping retains this logical lease's bounds and independent continuation; normal processing may resume.",
            );
            return Ok(());
        }
        // Mark splitting before releasing the state lock so Deferred stop will not flush
        // superseded unsaved parent progress once child creation begins.
        owned_lease.begin_split();
        let expires = state
            .lease
            .last_heartbeat_at
            .expect("confirmed parent heartbeat")
            + EXPIRATION;
        (children, expires, state.lease.id.clone())
    };

    // 3. Create (or validate existing) every child lease before deleting the parent.
    log_topology_decision(
        cancellation,
        &parent_id,
        "Replacement coverage validated. Creating child leases from persisted parent progress.",
    );
    create_child_leases(owned_lease, container.rid(), &children, expires).await?;

    // 4. All children are durably confirmed; conditionally delete the parent lease.
    log_topology_decision(
        cancellation,
        &parent_id,
        "All child leases confirmed. Conditionally deleting the parent lease.",
    );
    delete_split_parent_lease(owned_lease).await
}

fn log_topology_decision(cancellation: &RunCancellation, parent: &str, message: &str) {
    if let Some(reader) = cancellation.diagnostics() {
        reader.event(
            DiagnosticEvent::TopologyDecision,
            Some(DiagnosticPhase::TopologyRecovery),
            Some(parent),
            message,
        );
    }
}

pub(super) async fn fetch_online_overlapping_ranges(
    source: &CosmosDriver,
    container: &ContainerReference,
    parent_range: &FeedRange,
    clock: &Clock,
    cancellation: &RunCancellation,
) -> Result<Vec<crate::models::partition_key_range::PartitionKeyRange>> {
    let deadline = clock.now() + LEASE_OPERATION_TIMEOUT;
    for attempt in 0..6 {
        cancellation.check()?;
        let result = cancellation
            .wait(ownership::bounded(clock, deadline, async {
                source
                    .resolve_overlapping_partition_key_ranges(container, parent_range, true)
                    .await?
                    .ok_or_else(|| topology_conflict_error("topology unavailable during recovery"))
            }))
            .await;
        match result {
            Ok(ranges)
                if !ranges.is_empty()
                    && ranges
                        .iter()
                        .all(|range| range.status == PartitionKeyRangeStatus::Online) =>
            {
                return Ok(ranges);
            }
            Ok(_) => {
                if attempt == 5 {
                    return Err(topology_conflict_error(
                        "topology has not converged to online replacement ranges",
                    ));
                }
                cancellation
                    .wait(ownership::bounded(clock, deadline, async {
                        clock.sleep(Duration::from_millis(100 << attempt)).await;
                        Ok(())
                    }))
                    .await?;
            }
            Err(error) => {
                let status = u16::from(error.status().status_code());
                if attempt == 5 || !(status == 429 || (500..600).contains(&status)) {
                    return Err(error);
                }
                cancellation
                    .wait(ownership::bounded(clock, deadline, async {
                        clock.sleep(Duration::from_millis(100 << attempt)).await;
                        Ok(())
                    }))
                    .await?;
            }
        }
    }
    Err(topology_conflict_error("topology refresh exhausted"))
}

async fn create_child_leases(
    owned_lease: &Arc<OwnedLease>,
    container_rid: &str,
    children: &[LeaseDocument],
    expires: OffsetDateTime,
) -> Result<()> {
    let lease_store = owned_lease.lease_store.as_ref();
    let clock = &owned_lease.clock;
    let cancellation = owned_lease.cancellation.as_ref();
    let workload_identity = &owned_lease.workload_identity;
    let deadline = clock.now() + LEASE_OPERATION_TIMEOUT;

    for child in children {
        cancellation.check()?;
        if !owned_lease.can_mutate() {
            return Err(topology_conflict_error(
                "split authority ended before child creation",
            ));
        }
        let payload = serde_json::to_vec(child)?;
        match retry(
            lease_store,
            clock,
            deadline,
            true,
            Some(expires),
            Some(cancellation),
            || lease_store.create(workload_identity, &child.id, payload.clone()),
        )
        .await
        {
            Ok(LeaseStoreMutation::Applied(version)) if !version.is_empty() => {}
            Ok(LeaseStoreMutation::AlreadyExists) => {
                read_and_validate_existing_child_lease(
                    lease_store,
                    clock,
                    deadline,
                    container_rid,
                    child,
                    cancellation,
                )
                .await?;
            }
            Ok(_) => {
                return Err(topology_conflict_error(
                    "invalid child lease create outcome",
                ));
            }
            Err(error)
                if lease_store.classify_error(&error).write_outcome
                    == LeaseStoreWriteOutcome::Unknown
                    && lease_store.classify_error(&error).retry_disposition
                        == LeaseStoreRetryDisposition::Retriable
                    && clock.now() < deadline
                    && !cancellation.is_requested() =>
            {
                let entry = retry(
                    lease_store,
                    clock,
                    deadline,
                    false,
                    None,
                    Some(cancellation),
                    || lease_store.read(workload_identity, &child.id),
                )
                .await?;
                match entry {
                    Some(entry) => validate_existing_child_lease(&entry, container_rid, child)?,
                    None => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

async fn read_and_validate_existing_child_lease(
    lease_store: &dyn ChangeFeedLeaseStore,
    clock: &Clock,
    deadline: Instant,
    container_rid: &str,
    child: &LeaseDocument,
    cancellation: &RunCancellation,
) -> Result<()> {
    let entry = retry(
        lease_store,
        clock,
        deadline,
        false,
        None,
        Some(cancellation),
        || lease_store.read(&child.workload_identity, &child.id),
    )
    .await?
    .ok_or_else(|| {
        topology_conflict_error("child lease create conflict without a readable lease")
    })?;
    validate_existing_child_lease(&entry, container_rid, child)
}

fn validate_existing_child_lease(
    entry: &LeaseStoreEntry,
    container_rid: &str,
    child: &LeaseDocument,
) -> Result<()> {
    let lease = validate_lease(entry, &child.workload_identity, child.feed_mode)?;
    if lease.feed_range != child.feed_range {
        return Err(topology_conflict_error(
            "existing child lease range mismatch",
        ));
    }
    validate_child_continuation_token(
        &lease.continuation_token,
        container_rid,
        child.feed_mode,
        &child.feed_range,
    )
}

fn validate_child_continuation_token(
    value: &Option<String>,
    container_rid: &str,
    change_feed_mode: ChangeFeedMode,
    feed_range: &FeedRange,
) -> Result<()> {
    if let Some(token) = value {
        ContinuationToken::from_string(token.clone()).for_cfp_range(
            container_rid,
            change_feed_mode == ChangeFeedMode::AllVersionsAndDeletes,
            feed_range,
            feed_range,
        )?;
    }
    Ok(())
}

async fn delete_split_parent_lease(owned_lease: &Arc<OwnedLease>) -> Result<()> {
    let lease_store = owned_lease.lease_store.as_ref();
    let clock = &owned_lease.clock;
    let cancellation = owned_lease.cancellation.as_ref();
    let workload_identity = &owned_lease.workload_identity;
    let deadline = clock.now() + LEASE_OPERATION_TIMEOUT;

    let state = cancellation
        .wait(ownership::bounded(clock, deadline, async {
            Ok(owned_lease.state.lock().await)
        }))
        .await?;
    if !owned_lease.can_mutate() {
        return Err(topology_conflict_error(
            "split authority ended before parent deletion",
        ));
    }
    let deadline = deadline.min(owned_lease.deadline(&state, LEASE_OPERATION_TIMEOUT)?);
    let expires = state
        .lease
        .last_heartbeat_at
        .expect("confirmed parent heartbeat")
        + EXPIRATION;
    let invoked = AtomicBool::new(false);
    let not_applied = AtomicBool::new(false);
    let mut guard = MutationGuard::new(owned_lease);
    let outcome = retry(
        lease_store,
        clock,
        deadline,
        true,
        Some(expires),
        Some(cancellation),
        || async {
            invoked.store(true, Ordering::SeqCst);
            not_applied.store(false, Ordering::SeqCst);
            let result = lease_store
                .delete(
                    workload_identity,
                    &state.lease.id,
                    &state.optimistic_concurrency_token,
                )
                .await;
            not_applied.store(
                result.as_ref().is_err_and(|error| {
                    lease_store.classify_error(error).write_outcome
                        == LeaseStoreWriteOutcome::NotApplied
                }),
                Ordering::SeqCst,
            );
            result
        },
    )
    .await;
    if !invoked.load(Ordering::SeqCst)
        || outcome.as_ref().is_err_and(|error| {
            lease_store.classify_error(error).write_outcome == LeaseStoreWriteOutcome::NotApplied
                || (not_applied.load(Ordering::SeqCst) && RunCancellation::is_canceled(error))
        })
    {
        guard.confirmed = true;
    }
    match outcome {
        Ok(LeaseStoreMutation::Applied(()) | LeaseStoreMutation::NotFound) => {
            guard.confirmed = true;
            owned_lease.mark_deleted();
            Ok(())
        }
        Ok(_) => Err(topology_conflict_error(
            "parent lease deletion condition failed",
        )),
        Err(error) => {
            if cancellation.is_requested()
                && lease_store.classify_error(&error).write_outcome
                    == LeaseStoreWriteOutcome::NotApplied
            {
                return Err(RunCancellation::error());
            }
            Err(CosmosErrorBuilder::from_error(error)
                .with_context("parent lease deletion")
                .build())
        }
    }
}
