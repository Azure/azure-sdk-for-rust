// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

//! Partition split and merge recovery using create-children-then-delete-parent.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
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
        bootstrap::{
            lease_id, validate_lease, validate_lease_range, validate_lock, validate_marker,
            LeaseDocument, LeaseRecordType,
        },
        processor::{
            cancellation::RunCancellation,
            diagnostics::{ChangeFeedProcessorPhase as DiagnosticPhase, Phase},
            ownership::{self, retry, Clock, MutationGuard, OwnedLease, EXPIRATION},
        },
        ChangeFeedLeaseStore, LeaseStoreEntry, LeaseStoreMutation, LeaseStoreRetryDisposition,
        LeaseStoreWriteOutcome, LEASE_OPERATION_TIMEOUT,
    },
    models::{
        partition_key_range::PartitionKeyRangeStatus, ChangeFeedMode, ContainerReference,
        ContinuationToken, FeedRange,
    },
    CosmosDriver, CosmosError, CosmosErrorBuilder, CosmosStatus, Result,
};

struct ChildPlan {
    id: String,
    feed_range: FeedRange,
    continuation_token: Option<String>,
    processed_at: Option<OffsetDateTime>,
}

pub(crate) fn failure(message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::Conflict))
        .with_message(message.into())
        .build()
}

/// Returns whether `error` is a Cosmos DB `410 Gone` partition split/merge sub-status (`1002`/`1007`/`1008`).
pub(crate) fn is_partition_split_or_merge(error: &CosmosError) -> bool {
    error.status().status_code() == StatusCode::Gone
        && error
            .status()
            .sub_status()
            .is_some_and(|value| matches!(u16::from(value), 1002 | 1007 | 1008))
}

pub(crate) fn planning_split() -> CosmosError {
    CosmosError::builder()
        .with_status(crate::error::status_codes::PARTITION_KEY_RANGE_GONE)
        .with_message("CFP planning requires explicit lease split recovery")
        .build()
}

pub(crate) fn record_type(entry: &LeaseStoreEntry) -> Result<LeaseRecordType> {
    let value: serde_json::Value = serde_json::from_slice(&entry.payload)?;
    serde_json::from_value(
        value
            .get("record_type")
            .cloned()
            .ok_or_else(|| failure(format!("missing record_type in {}", entry.id)))?,
    )
    .map_err(|error| {
        CosmosErrorBuilder::from_error(error.into())
            .with_context(format!("invalid record_type in {}", entry.id))
            .build()
    })
}

fn decision(cancellation: &RunCancellation, parent: &str, message: &str) {
    if let Some(reader) = cancellation.diagnostics() {
        reader.event(
            "cfp.topology_decision",
            Some(DiagnosticPhase::TopologyRecovery),
            Some(parent),
            message,
        );
    }
}

fn validate_progress(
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

/// Lists and validates all coordination records in `workload_identity`, returning active leases.
pub(super) async fn list_leases(
    lease_store: &dyn ChangeFeedLeaseStore,
    clock: &dyn Clock,
    workload_identity: &str,
    change_feed_mode: ChangeFeedMode,
    cancellation: &RunCancellation,
    deadline: Instant,
) -> Result<Vec<LeaseDocument>> {
    let mut entries = BTreeMap::new();
    let mut continuation = None;
    let mut seen = BTreeSet::new();
    loop {
        let page = retry(
            lease_store,
            clock,
            deadline,
            false,
            None,
            Some(cancellation),
            || {
                lease_store.list(
                    workload_identity,
                    continuation.as_deref(),
                    NonZeroU32::new(1000).expect("nonzero page"),
                )
            },
        )
        .await?;
        for entry in page.entries {
            if entry.version.is_empty() {
                return Err(failure("blank record version"));
            }
            entries.insert(entry.id.clone(), entry);
        }
        match page.continuation {
            None => break,
            Some(token) if token.trim().is_empty() || !seen.insert(token.clone()) => {
                return Err(failure("invalid or looping lease listing continuation"));
            }
            Some(token) => continuation = Some(token),
        }
    }
    let mut leases = Vec::new();
    for entry in entries.values() {
        cancellation.check()?;
        match record_type(entry)? {
            LeaseRecordType::Info => validate_marker(entry, workload_identity, change_feed_mode)?,
            LeaseRecordType::InitializationClaim => {
                validate_lock(entry, workload_identity, change_feed_mode)?;
            }
            LeaseRecordType::Lease => {
                leases.push(validate_lease(entry, workload_identity, change_feed_mode)?)
            }
        }
    }
    Ok(leases)
}

/// Handles a partition split or merge for `acquisition`.
///
/// - Physical merge/remap (1 intersection): clears suspension and resumes normal polling.
/// - Partition split (2+ intersections): creates all child leases inheriting persisted parent
///   progress, then conditionally deletes the parent lease.
pub(crate) async fn recover(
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
        "cfp.topology_decision",
        DiagnosticPhase::TopologyRecovery,
        "Parent polling suspended. Validated successors will inherit only persisted parent progress; unsaved acknowledgments may replay.",
    );
    let result = diagnostic
        .scope(recover_inner(source, container, owned_lease))
        .await;
    diagnostic.finish(
        &result,
        "Topology recovery failed; durable lease records are preserved for retry or restart.",
        false,
    );
    result
}

async fn recover_inner(
    source: &CosmosDriver,
    container: &ContainerReference,
    owned_lease: &Arc<OwnedLease>,
) -> Result<()> {
    let clock = owned_lease.clock.as_ref();
    let cancellation = owned_lease.cancellation.as_ref();

    // 1. Refresh online physical partition key ranges from Cosmos.
    let resolved = refresh_online_ranges(source, container, clock, cancellation).await?;

    // 2. Lock parent state (settling any in-flight renewal/checkpoint), clip intersections,
    //    and snapshot persisted parent progress.
    let (children, change_feed_mode, expires, parent_id) = {
        let state = cancellation
            .wait(ownership::bounded(
                clock,
                clock.now() + LEASE_OPERATION_TIMEOUT,
                async { Ok(owned_lease.state.lock().await) },
            ))
            .await?;
        if !owned_lease.can_mutate() {
            return Err(failure("recovery acquisition ended"));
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
                children.push(ChildPlan {
                    id: lease_id(&intersection),
                    feed_range: intersection,
                    continuation_token,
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
                return Err(failure("incomplete topology has gap/overlap"));
            }
            cursor = child.feed_range.max_exclusive();
        }
        if cursor != parent_range.max_exclusive() || children.is_empty() {
            return Err(failure("incomplete overlapping topology"));
        }
        if children.len() == 1 {
            owned_lease.resume_after_merge();
            owned_lease.diagnostic_event(
                "cfp.topology_decision",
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
        (
            children,
            state.lease.feed_mode,
            expires,
            state.lease.id.clone(),
        )
    };

    // 3. Create (or validate existing) every child lease before deleting the parent.
    decision(
        cancellation,
        &parent_id,
        "Replacement coverage validated. Creating child leases from persisted parent progress.",
    );
    create_children(
        owned_lease,
        container.rid(),
        &children,
        change_feed_mode,
        expires,
    )
    .await?;

    // 4. All children are durably confirmed; conditionally delete the parent lease.
    decision(
        cancellation,
        &parent_id,
        "All child leases confirmed. Conditionally deleting the parent lease.",
    );
    delete_parent(owned_lease).await
}

async fn refresh_online_ranges(
    source: &CosmosDriver,
    container: &ContainerReference,
    clock: &dyn Clock,
    cancellation: &RunCancellation,
) -> Result<Vec<crate::models::partition_key_range::PartitionKeyRange>> {
    let deadline = clock.now() + LEASE_OPERATION_TIMEOUT;
    for attempt in 0..6 {
        cancellation.check()?;
        let result = cancellation
            .wait(ownership::bounded(clock, deadline, async {
                source
                    .resolve_all_partition_key_ranges(container, true)
                    .await?
                    .ok_or_else(|| failure("topology unavailable during recovery"))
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
                    return Err(failure(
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
    Err(failure("topology refresh exhausted"))
}

async fn create_children(
    owned_lease: &Arc<OwnedLease>,
    container_rid: &str,
    children: &[ChildPlan],
    change_feed_mode: ChangeFeedMode,
    expires: OffsetDateTime,
) -> Result<()> {
    let lease_store = owned_lease.lease_store.as_ref();
    let clock = owned_lease.clock.as_ref();
    let cancellation = owned_lease.cancellation.as_ref();
    let workload_identity = &owned_lease.workload_identity;
    let deadline = clock.now() + LEASE_OPERATION_TIMEOUT;

    for child in children {
        cancellation.check()?;
        if !owned_lease.can_mutate() {
            return Err(failure("split authority ended before child creation"));
        }
        let lease = LeaseDocument {
            id: child.id.clone(),
            record_type: LeaseRecordType::Lease,
            workload_identity: workload_identity.clone(),
            feed_mode: change_feed_mode,
            feed_range: child.feed_range.clone(),
            owner: None,
            continuation_token: child.continuation_token.clone(),
            last_heartbeat_at: None,
            processed_at: child.processed_at,
        };
        let payload = serde_json::to_vec(&lease)?;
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
                validate_existing_child(
                    lease_store,
                    clock,
                    deadline,
                    workload_identity,
                    container_rid,
                    change_feed_mode,
                    child,
                    cancellation,
                )
                .await?;
            }
            Ok(_) => return Err(failure("invalid child lease create outcome")),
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
                    Some(entry) => {
                        validate_existing_child_entry(
                            &entry,
                            workload_identity,
                            container_rid,
                            change_feed_mode,
                            child,
                        )?;
                    }
                    None => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn validate_existing_child(
    lease_store: &dyn ChangeFeedLeaseStore,
    clock: &dyn Clock,
    deadline: Instant,
    workload_identity: &str,
    container_rid: &str,
    change_feed_mode: ChangeFeedMode,
    child: &ChildPlan,
    cancellation: &RunCancellation,
) -> Result<()> {
    let entry = retry(
        lease_store,
        clock,
        deadline,
        false,
        None,
        Some(cancellation),
        || lease_store.read(workload_identity, &child.id),
    )
    .await?
    .ok_or_else(|| failure("child lease create conflict without a readable lease"))?;
    validate_existing_child_entry(
        &entry,
        workload_identity,
        container_rid,
        change_feed_mode,
        child,
    )
}

fn validate_existing_child_entry(
    entry: &LeaseStoreEntry,
    workload_identity: &str,
    container_rid: &str,
    change_feed_mode: ChangeFeedMode,
    child: &ChildPlan,
) -> Result<()> {
    let lease = validate_lease(entry, workload_identity, change_feed_mode)?;
    if lease.feed_range != child.feed_range {
        return Err(failure("existing child lease range mismatch"));
    }
    validate_progress(
        &lease.continuation_token,
        container_rid,
        change_feed_mode,
        &child.feed_range,
    )
}

async fn delete_parent(owned_lease: &Arc<OwnedLease>) -> Result<()> {
    let lease_store = owned_lease.lease_store.as_ref();
    let clock = owned_lease.clock.as_ref();
    let cancellation = owned_lease.cancellation.as_ref();
    let workload_identity = &owned_lease.workload_identity;
    let deadline = clock.now() + LEASE_OPERATION_TIMEOUT;

    let state = cancellation
        .wait(ownership::bounded(clock, deadline, async {
            Ok(owned_lease.state.lock().await)
        }))
        .await?;
    if !owned_lease.can_mutate() {
        return Err(failure("split authority ended before parent deletion"));
    }
    owned_lease.deadline(&state, LEASE_OPERATION_TIMEOUT)?;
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
            owned_lease.retire();
            Ok(())
        }
        Ok(_) => Err(failure("parent lease deletion condition failed")),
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
