// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/06-topology-changes.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/08-health-and-persistent-failures.md

use super::diagnostics::{ChangeFeedProcessorPhase as DiagnosticPhase, Phase};
use crate::{
    change_feed::{
        bootstrap::{
            feed_mode_serde, validate_completion, validate_lease, Bounds, Lease, LeaseFeedRange,
            LeaseRecordType,
        },
        cancellation::RunCancellation,
        ownership::{retry, Acquisition, Clock, MutationGuard, OPERATION_TIMEOUT},
        ChangeFeedLeaseStore, LeaseStoreEntry, LeaseStoreMutation, LeaseStoreRetryDisposition,
        LeaseStoreWriteOutcome,
    },
    models::{ChangeFeedMode, ChangeFeedStartFrom, ContinuationToken, FeedRange},
    CosmosDriver, CosmosError, CosmosStatus, Result,
};
use azure_core::http::StatusCode;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU32,
    sync::{atomic::Ordering, Arc},
};
use time::OffsetDateTime;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Parent {
    pub(crate) id: String,
    pub(crate) feed_range: LeaseFeedRange,
    #[serde(deserialize_with = "super::bootstrap::required_nullable")]
    pub(crate) created_by_handoff_id: Option<String>,
    pub(crate) expected_version: String,
    #[serde(deserialize_with = "super::bootstrap::required_nullable")]
    pub(crate) continuation_token: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub(crate) processed_at: Option<OffsetDateTime>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Child {
    pub(crate) id: String,
    pub(crate) feed_range: LeaseFeedRange,
    #[serde(deserialize_with = "super::bootstrap::required_nullable")]
    pub(crate) continuation_token: Option<String>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Journal {
    pub(crate) id: String,
    pub(crate) record_type: LeaseRecordType,
    pub(crate) workload_identity: String,
    #[serde(with = "feed_mode_serde")]
    pub(crate) feed_mode: ChangeFeedMode,
    pub(crate) parent: Parent,
    pub(crate) start_from: ChangeFeedStartFrom,
    pub(crate) children: Vec<Child>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fence {
    id: String,
    record_type: LeaseRecordType,
    workload_identity: String,
    #[serde(with = "feed_mode_serde")]
    feed_mode: ChangeFeedMode,
    handoff_id: String,
}
pub(crate) fn failure(message: impl Into<String>) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::Conflict))
        .with_message(message.into())
        .build()
}
pub(crate) fn is_topology_event(error: &CosmosError) -> bool {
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
        crate::CosmosErrorBuilder::from_error(error.into())
            .with_context(format!("invalid record_type in {}", entry.id))
            .build()
    })
}
fn range(bounds: &Bounds) -> Result<FeedRange> {
    FeedRange::new(
        bounds.min.as_str().try_into()?,
        bounds.max.as_str().try_into()?,
    )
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
    identity: &str,
    mode: ChangeFeedMode,
    bounds: &Bounds,
) -> Result<()> {
    if let Some(token) = value {
        let rid = identity
            .rsplit('|')
            .next()
            .ok_or_else(|| failure("missing source RID"))?;
        let range = range(bounds)?;
        ContinuationToken::from_string(token.clone()).for_cfp_range(
            rid,
            mode == ChangeFeedMode::AllVersionsAndDeletes,
            &range,
            &range,
        )?;
    }

    Ok(())
}

pub(crate) async fn recover(
    source: &CosmosDriver,
    container: &crate::models::ContainerReference,
    acquisition: &Arc<Acquisition>,
    start: ChangeFeedStartFrom,
) -> Result<()> {
    let mut diagnostic = Phase::new(
        acquisition.cancellation.diagnostics(),
        DiagnosticPhase::TopologyRecovery,
        Some(acquisition.lease_id()),
    );
    acquisition.diagnostic_event("cfp.topology_decision",DiagnosticPhase::TopologyRecovery,"Parent polling suspended. Validated successors will inherit only persisted parent progress; unsaved acknowledgments may replay.");
    let result = diagnostic
        .scope(recover_inner(source, container, acquisition, start))
        .await;
    diagnostic.finish(&result,"Topology recovery failed. The transition remains blocked at its incomplete stage; durable records are retained for bounded restart reconciliation.",false);
    result
}

async fn recover_inner(
    source: &CosmosDriver,
    container: &crate::models::ContainerReference,
    acquisition: &Arc<Acquisition>,
    start: ChangeFeedStartFrom,
) -> Result<()> {
    let clock = acquisition.clock.as_ref();
    let cancellation = acquisition.cancellation.as_ref();
    let deadline = clock.now() + OPERATION_TIMEOUT;
    let mut resolved = None;
    for attempt in 0..6 {
        cancellation.check()?;
        let result = cancellation
            .wait(super::ownership::bounded(clock, deadline, async {
                source
                    .resolve_all_partition_key_ranges(container, true)
                    .await?
                    .ok_or_else(|| failure("topology unavailable during recovery"))
            }))
            .await;
        match result {
            Ok(ranges)
                if !ranges.is_empty()
                    && ranges.iter().all(|range| {
                        range.status
                            == crate::models::partition_key_range::PartitionKeyRangeStatus::Online
                    }) =>
            {
                resolved = Some(ranges);
                break;
            }
            Ok(_) => {
                if attempt == 5 {
                    return Err(failure(
                        "topology has not converged to online replacement ranges",
                    ));
                }
                cancellation
                    .wait(super::ownership::bounded(clock, deadline, async {
                        clock
                            .sleep(std::time::Duration::from_millis(100 << attempt))
                            .await;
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
                    .wait(super::ownership::bounded(clock, deadline, async {
                        clock
                            .sleep(std::time::Duration::from_millis(100 << attempt))
                            .await;
                        Ok(())
                    }))
                    .await?;
            }
        }
    }
    let mut state = cancellation
        .wait(super::ownership::bounded(
            clock,
            clock.now() + OPERATION_TIMEOUT,
            async { Ok(acquisition.state.lock().await) },
        ))
        .await?;
    if !acquisition.active.load(Ordering::SeqCst) || acquisition.releasing.load(Ordering::SeqCst) {
        return Err(failure("recovery acquisition ended"));
    }
    if state.lease.pending_handoff_id.is_some() {
        return Err(failure("linked handoff requires restart reconciliation"));
    }
    let parent_range = range(&state.lease.feed_range.range)?;
    let mut children = Vec::new();
    for physical in resolved.expect("successful topology resolution") {
        let physical = FeedRange::new(physical.min_inclusive, physical.max_exclusive)?;
        if let Some(intersection) =
            crate::driver::dataflow::intersect_feed_ranges(&parent_range, &physical)
        {
            let bounds = Bounds::new(
                &intersection.min_inclusive().to_string(),
                &intersection.max_exclusive().to_string(),
            )?;
            children.push(Child {
                id: bounds.id(),
                feed_range: LeaseFeedRange { range: bounds },
                continuation_token: state
                    .lease
                    .continuation_token
                    .as_ref()
                    .map(|token| {
                        ContinuationToken::from_string(token.clone())
                            .for_cfp_range(
                                container.rid(),
                                state.lease.feed_mode == ChangeFeedMode::AllVersionsAndDeletes,
                                &parent_range,
                                &intersection,
                            )
                            .map(|token| token.as_str().to_owned())
                    })
                    .transpose()?,
            });
        }
    }
    children.sort_by(|a, b| a.feed_range.range.cmp(&b.feed_range.range));
    let mut cursor = state.lease.feed_range.range.min.as_str();
    for child in &children {
        if child.feed_range.range.min != cursor {
            return Err(failure("incomplete topology has gap/overlap"));
        }
        cursor = &child.feed_range.range.max;
    }
    if cursor != state.lease.feed_range.range.max || children.is_empty() {
        return Err(failure("incomplete overlapping topology"));
    }
    if children.len() == 1 {
        acquisition.suspended.store(false, Ordering::SeqCst);
        acquisition.diagnostic_event("cfp.topology_decision",DiagnosticPhase::TopologyRecovery,"Physical remapping retains this logical lease's bounds and independent continuation; normal processing may resume.");
        return Ok(());
    }
    acquisition.diagnostic_event("cfp.topology_decision",DiagnosticPhase::TopologyRecovery,"Replacement coverage validated. Preparing an immutable journal from persisted parent progress; children remain blocked.");
    let journal = Journal {
        id: format!(".handoff.{}", uuid::Uuid::new_v4()),
        record_type: LeaseRecordType::Handoff,
        workload_identity: acquisition.identity.clone(),
        feed_mode: state.lease.feed_mode,
        parent: Parent {
            id: state.lease.id.clone(),
            feed_range: state.lease.feed_range.clone(),
            created_by_handoff_id: state.lease.created_by_handoff_id.clone(),
            expected_version: state.version.clone(),
            continuation_token: state.lease.continuation_token.clone(),
            processed_at: state.lease.processed_at,
        },
        start_from: start,
        children,
    };
    let deadline = clock.now() + OPERATION_TIMEOUT;
    let deadline = deadline.min(acquisition.deadline(&state, OPERATION_TIMEOUT)?);
    let payload = serde_json::to_vec(&journal)?;
    match retry(
        acquisition.store.as_ref(),
        clock,
        deadline,
        true,
        None,
        Some(cancellation),
        || {
            acquisition
                .store
                .create(&acquisition.identity, &journal.id, payload.clone())
        },
    )
    .await
    {
        Ok(LeaseStoreMutation::Applied(version)) if !version.is_empty() => {}
        Ok(LeaseStoreMutation::AlreadyExists) => {
            let entry = retry(
                acquisition.store.as_ref(),
                clock,
                deadline,
                false,
                None,
                Some(cancellation),
                || acquisition.store.read(&acquisition.identity, &journal.id),
            )
            .await?
            .ok_or_else(|| failure("journal conflict without readable journal"))?;
            if serde_json::from_slice::<Journal>(&entry.payload)? != journal {
                return Err(failure("immutable journal mismatch"));
            }
        }
        Err(error) => {
            return Err(crate::CosmosErrorBuilder::from_error(error)
                .with_context("handoff journal creation")
                .build())
        }
        _ => return Err(failure("invalid journal create outcome")),
    }
    let invoked = std::sync::atomic::AtomicBool::new(false);
    decision(
        cancellation,
        &journal.parent.id,
        "Journal creation confirmed. Linking the parent conditionally before creating successors.",
    );
    let not_applied = std::sync::atomic::AtomicBool::new(false);
    let mut guard = MutationGuard {
        active: &acquisition.active,
        confirmed: false,
    };
    let mut lease = state.lease.clone();
    lease.pending_handoff_id = Some(journal.id.clone());
    let payload = serde_json::to_vec(&lease)?;
    let outcome = retry(
        acquisition.store.as_ref(),
        clock,
        deadline,
        true,
        Some(
            state
                .lease
                .last_heartbeat_at
                .expect("confirmed parent heartbeat")
                + super::ownership::EXPIRATION,
        ),
        Some(cancellation),
        || async {
            invoked.store(true, Ordering::SeqCst);
            not_applied.store(false, Ordering::SeqCst);
            let result = acquisition
                .store
                .replace(
                    &acquisition.identity,
                    &lease.id,
                    &state.version,
                    payload.clone(),
                )
                .await;
            not_applied.store(
                result.as_ref().is_err_and(|error| {
                    acquisition.store.classify_error(error).write_outcome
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
            acquisition.store.classify_error(error).write_outcome
                == LeaseStoreWriteOutcome::NotApplied
                || (not_applied.load(Ordering::SeqCst) && RunCancellation::is_canceled(error))
        })
    {
        guard.confirmed = true;
    }
    let outcome = outcome.map_err(|error| {
        if cancellation.is_requested()
            && acquisition.store.classify_error(&error).write_outcome
                == LeaseStoreWriteOutcome::NotApplied
        {
            return RunCancellation::error();
        }
        crate::CosmosErrorBuilder::from_error(error)
            .with_context("handoff parent linking")
            .build()
    })?;
    let LeaseStoreMutation::Applied(version) = outcome else {
        return Err(failure("parent link condition failed"));
    };
    if version.is_empty() || version == state.version {
        return Err(failure("parent link reused version"));
    }
    state.lease = lease;
    state.version = version;
    guard.confirmed = true;
    drop(state);
    decision(cancellation,&journal.parent.id,"Parent link confirmed. Successors inherit only persisted progress; pending parent acknowledgments may replay.");
    drop(guard);
    complete(
        &journal,
        Some(acquisition),
        acquisition.store.as_ref(),
        clock,
        cancellation,
    )
    .await
}
fn journal(entry: &LeaseStoreEntry, identity: &str, mode: ChangeFeedMode) -> Result<Journal> {
    let journal: Journal = serde_json::from_slice(&entry.payload)?;
    if entry.version.is_empty()
        || journal.id != entry.id
        || !journal.id.starts_with(".handoff.")
        || journal.record_type != LeaseRecordType::Handoff
        || journal.workload_identity != identity
        || journal.feed_mode != mode
        || journal.parent.expected_version.is_empty()
        || journal.children.len() < 2
        || journal.parent.id != journal.parent.feed_range.range.id()
        || matches!(journal.start_from, ChangeFeedStartFrom::Beginning)
        || (mode == ChangeFeedMode::AllVersionsAndDeletes
            && !matches!(journal.start_from, ChangeFeedStartFrom::Now))
    {
        return Err(failure(format!("invalid handoff journal {}", entry.id)));
    }
    let parent = &journal.parent.feed_range.range;
    Bounds::new(&parent.min, &parent.max)?;
    validate_progress(&journal.parent.continuation_token, identity, mode, parent)?;
    let mut cursor = parent.min.as_str();
    let mut ids = BTreeSet::new();
    for child in &journal.children {
        let bounds = &child.feed_range.range;
        Bounds::new(&bounds.min, &bounds.max)?;
        if bounds.min != cursor
            || bounds.max > parent.max
            || bounds == parent
            || child.id != bounds.id()
            || !ids.insert(&child.id)
        {
            return Err(failure(format!(
                "invalid successor coverage in {}",
                entry.id
            )));
        }
        validate_progress(&child.continuation_token, identity, mode, bounds)?;
        match &journal.parent.continuation_token {
            None if child.continuation_token.is_some() => {
                return Err(failure("invented child progress"))
            }
            Some(token) => {
                let expected = ContinuationToken::from_string(token.clone()).for_cfp_range(
                    identity.rsplit('|').next().expect("workload RID"),
                    mode == ChangeFeedMode::AllVersionsAndDeletes,
                    &range(parent)?,
                    &range(bounds)?,
                )?;
                if child.continuation_token.as_deref() != Some(expected.as_str()) {
                    return Err(failure(
                        "child seed does not derive from saved parent progress",
                    ));
                }
            }
            _ => {}
        }
        cursor = &bounds.max;
    }
    if cursor != parent.max {
        return Err(failure("incomplete handoff manifest"));
    }
    Ok(journal)
}
fn linked(lease: &Lease, journal: &Journal) -> bool {
    lease.id == journal.parent.id
        && lease.feed_range == journal.parent.feed_range
        && lease.created_by_handoff_id == journal.parent.created_by_handoff_id
        && lease.pending_handoff_id.as_deref() == Some(&journal.id)
        && lease.continuation_token == journal.parent.continuation_token
        && lease.processed_at == journal.parent.processed_at
}
fn fence(journal: &Journal) -> Fence {
    Fence {
        id: journal.parent.id.clone(),
        record_type: LeaseRecordType::RetirementFence,
        workload_identity: journal.workload_identity.clone(),
        feed_mode: journal.feed_mode,
        handoff_id: journal.id.clone(),
    }
}
fn validate_fence(entry: &LeaseStoreEntry, journal: &Journal) -> Result<()> {
    let value: Fence = serde_json::from_slice(&entry.payload)?;
    if value != fence(journal) || entry.id != value.id || entry.version.is_empty() {
        return Err(failure(format!("incompatible fence at {}", entry.id)));
    }
    Ok(())
}

pub(crate) struct Inventory {
    pub(crate) entries: BTreeMap<String, LeaseStoreEntry>,
    pub(crate) journals: BTreeMap<String, Journal>,
    pub(crate) pending: BTreeSet<String>,
    pub(crate) eligible: Vec<String>,
    pub(crate) coverage: Vec<Lease>,
    parent_journals: BTreeMap<String, String>,
}
pub(crate) async fn inventory(
    store: &dyn ChangeFeedLeaseStore,
    clock: &dyn Clock,
    identity: &str,
    mode: ChangeFeedMode,
    cancellation: &RunCancellation,
) -> Result<Inventory> {
    let mut diagnostic = Phase::new(
        cancellation.diagnostics(),
        DiagnosticPhase::TopologyRecovery,
        None,
    );
    let result = diagnostic
        .scope(inventory_at(
            store,
            clock,
            identity,
            mode,
            cancellation,
            clock.now() + OPERATION_TIMEOUT,
            false,
        ))
        .await;
    diagnostic.finish(&result,"Handoff graph validation failed; normal acquisitions remain blocked and saved records were preserved.",true);
    result
}

pub(super) async fn inventory_at(
    store: &dyn ChangeFeedLeaseStore,
    clock: &dyn Clock,
    identity: &str,
    mode: ChangeFeedMode,
    cancellation: &RunCancellation,
    deadline: std::time::Instant,
    bootstrap: bool,
) -> Result<Inventory> {
    let mut entries = BTreeMap::new();
    let mut continuation = None;
    let mut seen = BTreeSet::new();
    loop {
        let page = super::ownership::retry_limited(
            store,
            clock,
            (deadline, if bootstrap { 4 } else { 6 }),
            false,
            None,
            Some(cancellation),
            || {
                store.list(
                    identity,
                    continuation.as_deref(),
                    NonZeroU32::new(100).unwrap(),
                )
            },
        )
        .await?;
        if page.entries.len() > 100 {
            return Err(failure("provider exceeded graph listing limit"));
        }
        for entry in page.entries {
            if let Some(old) = entries.insert(entry.id.clone(), entry.clone()) {
                if old != entry {
                    return Err(failure("record changed during handoff listing"));
                }
            }
        }
        continuation = page.continuation;
        match &continuation {
            None => break,
            Some(token) if !seen.insert(token.clone()) => {
                return Err(failure("repeated graph continuation"))
            }
            _ => {}
        }
    }
    // References omitted by a partial/stale listing must be read explicitly.
    let mut checked = BTreeSet::new();
    loop {
        let mut needed = BTreeSet::new();
        for entry in entries.values() {
            cancellation.check()?;
            match record_type(entry)? {
                LeaseRecordType::Lease => {
                    let lease = validate_lease(entry, identity, mode)?;
                    needed.extend(lease.created_by_handoff_id);
                    needed.extend(lease.pending_handoff_id);
                }
                LeaseRecordType::Handoff => {
                    let value = journal(entry, identity, mode)?;
                    needed.insert(value.parent.id);
                    needed.extend(value.children.into_iter().map(|child| child.id));
                }
                LeaseRecordType::RetirementFence => {
                    let value: Fence = serde_json::from_slice(&entry.payload)?;
                    needed.insert(value.handoff_id);
                }
                _ => {}
            }
        }
        let mut added = false;
        for id in needed {
            if !entries.contains_key(&id) && checked.insert(id.clone()) {
                if let Some(entry) = super::ownership::retry_limited(
                    store,
                    clock,
                    (deadline, if bootstrap { 4 } else { 6 }),
                    false,
                    None,
                    Some(cancellation),
                    || store.read(identity, &id),
                )
                .await?
                {
                    if entry.id != id {
                        return Err(failure("mismatched referenced record ID"));
                    }
                    entries.insert(id, entry);
                    added = true;
                }
            }
        }
        if !added {
            break;
        }
    }
    let mut view = Inventory {
        entries,
        journals: BTreeMap::new(),
        pending: BTreeSet::new(),
        eligible: Vec::new(),
        coverage: Vec::new(),
        parent_journals: BTreeMap::new(),
    };
    let mut leases = BTreeMap::new();
    let mut fences = BTreeMap::new();
    for entry in view.entries.values() {
        match record_type(entry)? {
            LeaseRecordType::Info => validate_completion(entry, identity, mode)?,
            LeaseRecordType::InitializationClaim => {
                super::bootstrap::validate_claim_record(entry, identity, mode)?;
            }
            LeaseRecordType::Lease => {
                leases.insert(entry.id.clone(), validate_lease(entry, identity, mode)?);
            }
            LeaseRecordType::Handoff => {
                view.journals
                    .insert(entry.id.clone(), journal(entry, identity, mode)?);
            }
            LeaseRecordType::RetirementFence => {
                let value: Fence = serde_json::from_slice(&entry.payload)?;
                let handoff = view
                    .entries
                    .get(&value.handoff_id)
                    .ok_or_else(|| failure("fence journal missing"))?;
                let journal = journal(handoff, identity, mode)?;
                validate_fence(entry, &journal)?;
                fences.insert(entry.id.clone(), value);
            }
        }
    }
    if (!view.journals.is_empty() || !fences.is_empty()) && !view.entries.contains_key(".info") {
        return Err(failure("runtime handoff without compatible .info"));
    }
    for lease in leases.values() {
        if let Some(id) = &lease.created_by_handoff_id {
            let parent = view
                .journals
                .get(id)
                .ok_or_else(|| failure("child journal missing"))?;
            if !parent
                .children
                .iter()
                .any(|child| child.id == lease.id && child.feed_range == lease.feed_range)
            {
                return Err(failure("invalid child incoming link"));
            }
            validate_progress(
                &lease.continuation_token,
                identity,
                mode,
                &lease.feed_range.range,
            )?;
        }
        if let Some(id) = &lease.pending_handoff_id {
            if !view
                .journals
                .get(id)
                .is_some_and(|value| linked(lease, value))
            {
                return Err(failure("invalid parent outgoing link or frozen progress"));
            }
        }
    }
    let referenced: BTreeSet<_> = leases
        .values()
        .flat_map(|lease| {
            [
                lease.created_by_handoff_id.clone(),
                lease.pending_handoff_id.clone(),
            ]
        })
        .flatten()
        .chain(fences.values().map(|fence| fence.handoff_id.clone()))
        .collect();
    for id in &referenced {
        let journal = view
            .journals
            .get(id)
            .ok_or_else(|| failure("referenced handoff journal missing"))?;
        if view
            .parent_journals
            .insert(journal.parent.id.clone(), id.clone())
            .is_some_and(|old| old != *id)
        {
            return Err(failure(
                "conflicting committed journals for the same parent",
            ));
        }
    }
    let mut visited = BTreeSet::new();
    let mut roots: Vec<Lease> = leases
        .values()
        .filter(|lease| lease.created_by_handoff_id.is_none())
        .cloned()
        .collect();
    for value in view.journals.values().filter(|value| {
        value.parent.created_by_handoff_id.is_none()
            && referenced.contains(&value.id)
            && !leases.contains_key(&value.parent.id)
    }) {
        roots.push(parent_lease(value));
    }
    for root in roots {
        walk(&root.id, None, &leases, &fences, &mut view, &mut visited)?;
    }
    if visited != referenced {
        return Err(failure("unreachable, cyclic, or conflicting handoff graph"));
    }
    // Collapse pending children under the parent, but retain active descendant intervals.
    view.coverage
        .sort_by(|a, b| a.feed_range.range.cmp(&b.feed_range.range));
    for pair in view.coverage.windows(2) {
        if pair[0].feed_range.range.max > pair[1].feed_range.range.min {
            return Err(failure(format!(
                "unrelated overlapping leases {} and {}",
                pair[0].id, pair[1].id
            )));
        }
    }
    Ok(view)
}
fn parent_lease(journal: &Journal) -> Lease {
    Lease {
        id: journal.parent.id.clone(),
        record_type: LeaseRecordType::Lease,
        workload_identity: journal.workload_identity.clone(),
        feed_mode: journal.feed_mode,
        feed_range: journal.parent.feed_range.clone(),
        created_by_handoff_id: journal.parent.created_by_handoff_id.clone(),
        pending_handoff_id: Some(journal.id.clone()),
        owner: None,
        continuation_token: journal.parent.continuation_token.clone(),
        last_heartbeat_at: None,
        processed_at: journal.parent.processed_at,
    }
}
fn walk(
    id: &str,
    incoming: Option<&str>,
    leases: &BTreeMap<String, Lease>,
    fences: &BTreeMap<String, Fence>,
    view: &mut Inventory,
    visited: &mut BTreeSet<String>,
) -> Result<()> {
    let lease = leases.get(id);
    if lease.is_some_and(|lease| lease.created_by_handoff_id.as_deref() != incoming) {
        return Err(failure("conflicting incoming handoff link"));
    }
    let outgoing = lease
        .and_then(|lease| lease.pending_handoff_id.as_deref())
        .or_else(|| fences.get(id).map(|f| f.handoff_id.as_str()))
        .or_else(|| {
            if lease.is_some() {
                return None;
            }
            view.parent_journals.get(id).map(String::as_str)
        });
    let Some(outgoing) = outgoing else {
        let lease = lease.ok_or_else(|| failure(format!("missing successor {id}")))?;
        view.eligible.push(id.into());
        view.coverage.push(lease.clone());
        return Ok(());
    };
    let journal = view
        .journals
        .get(outgoing)
        .cloned()
        .ok_or_else(|| failure("missing outgoing journal"))?;
    if journal.parent.id != id
        || journal.parent.created_by_handoff_id.as_deref() != incoming
        || !visited.insert(journal.id.clone())
    {
        return Err(failure("cyclic or mismatched handoff"));
    }
    let retired = fences.contains_key(id);
    let pending = lease.is_some();
    if !retired {
        view.pending.insert(journal.id.clone());
        view.coverage.push(parent_lease(&journal));
    }
    for child in &journal.children {
        match (leases.get(&child.id), fences.get(&child.id)) {
            (None, None) if pending => {}
            (Some(lease), _)
                if lease.feed_range == child.feed_range
                    && lease.created_by_handoff_id.as_deref() == Some(&journal.id) =>
            {
                let eligible_before = view.eligible.len();
                let coverage_before = view.coverage.len();
                walk(&child.id, Some(&journal.id), leases, fences, view, visited)?;
                if !retired {
                    view.eligible.truncate(eligible_before);
                    view.coverage.truncate(coverage_before);
                }
            }
            (None, Some(f)) => {
                let successor = view
                    .journals
                    .get(&f.handoff_id)
                    .ok_or_else(|| failure("descendant journal missing"))?;
                if successor.parent.feed_range != child.feed_range {
                    return Err(failure("descendant scope mismatch"));
                }
                let eligible_before = view.eligible.len();
                let coverage_before = view.coverage.len();
                walk(&child.id, Some(&journal.id), leases, fences, view, visited)?;
                if !retired {
                    view.eligible.truncate(eligible_before);
                    view.coverage.truncate(coverage_before);
                }
            }
            _ => {
                return Err(failure(format!(
                    "missing or incompatible successor {}",
                    child.id
                )))
            }
        }
    }
    Ok(())
}

pub(crate) async fn complete(
    journal: &Journal,
    parent: Option<&Arc<Acquisition>>,
    store: &dyn ChangeFeedLeaseStore,
    clock: &dyn Clock,
    cancellation: &RunCancellation,
) -> Result<()> {
    decision(cancellation,&journal.parent.id,"Creating or validating complete successor coverage. Parent retirement and child activation remain blocked.");
    let identity = &journal.workload_identity;
    let deadline = clock.now() + OPERATION_TIMEOUT;
    for child in &journal.children {
        let existing = retry(
            store,
            clock,
            deadline,
            false,
            None,
            Some(cancellation),
            || store.read(identity, &child.id),
        )
        .await?;
        if let Some(entry) = existing {
            match record_type(&entry)? {
                LeaseRecordType::Lease => {
                    let lease = validate_lease(&entry, identity, journal.feed_mode)?;
                    if lease.created_by_handoff_id.as_deref() != Some(&journal.id)
                        || lease.feed_range != child.feed_range
                    {
                        return Err(failure(
                            "existing successor does not belong to this handoff",
                        ));
                    }
                    validate_progress(
                        &lease.continuation_token,
                        identity,
                        journal.feed_mode,
                        &child.feed_range.range,
                    )?;
                }
                LeaseRecordType::RetirementFence => {
                    let view =
                        inventory(store, clock, identity, journal.feed_mode, cancellation).await?;
                    let f: Fence = serde_json::from_slice(&entry.payload)?;
                    if !view.journals.get(&f.handoff_id).is_some_and(|j| {
                        j.parent.created_by_handoff_id.as_deref() == Some(&journal.id)
                            && j.parent.feed_range == child.feed_range
                    }) {
                        return Err(failure("invalid retired successor"));
                    }
                }
                _ => return Err(failure("successor is not a lease or matching fence")),
            }
        } else {
            let Some(parent) = parent else {
                return Err(failure("missing successor after parent retirement"));
            };
            if !parent.active.load(Ordering::SeqCst) {
                return Err(failure("handoff authority ended"));
            }
            let expires = {
                let state = cancellation
                    .wait(super::ownership::bounded(clock, deadline, async {
                        Ok(parent.state.lock().await)
                    }))
                    .await?;
                parent.deadline(&state, OPERATION_TIMEOUT)?;
                if parent.releasing.load(Ordering::SeqCst) || !linked(&state.lease, journal) {
                    return Err(failure(
                        "child creation requires valid linked parent authority",
                    ));
                }
                state
                    .lease
                    .last_heartbeat_at
                    .expect("confirmed parent heartbeat")
                    + super::ownership::EXPIRATION
            };
            let lease = Lease {
                id: child.id.clone(),
                record_type: LeaseRecordType::Lease,
                workload_identity: identity.clone(),
                feed_mode: journal.feed_mode,
                feed_range: child.feed_range.clone(),
                created_by_handoff_id: Some(journal.id.clone()),
                pending_handoff_id: None,
                owner: None,
                continuation_token: child.continuation_token.clone(),
                processed_at: journal.parent.processed_at,
                last_heartbeat_at: None,
            };
            let payload = serde_json::to_vec(&lease)?;
            let result = retry(
                store,
                clock,
                deadline,
                true,
                Some(expires),
                Some(cancellation),
                || store.create(identity, &child.id, payload.clone()),
            )
            .await;
            if let Err(error) = &result {
                let classification = store.classify_error(error);
                if cancellation.is_requested()
                    || clock.now() >= deadline
                    || classification.retry_disposition != LeaseStoreRetryDisposition::Retryable
                    || classification.write_outcome != LeaseStoreWriteOutcome::Unknown
                {
                    return Err(crate::CosmosErrorBuilder::from_error(error.clone())
                        .with_context("handoff child creation")
                        .build());
                }
            }
            match result {
                Ok(LeaseStoreMutation::Applied(version)) if !version.is_empty() => {}
                Ok(LeaseStoreMutation::AlreadyExists) | Err(_) => {
                    let entry = retry(
                        store,
                        clock,
                        deadline,
                        false,
                        None,
                        Some(cancellation),
                        || store.read(identity, &child.id),
                    )
                    .await;
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) if RunCancellation::is_canceled(&error) => {
                            return Err(result.err().unwrap_or(error))
                        }
                        Err(error) => return Err(error),
                    };
                    let Some(entry) = entry else {
                        return Err(result
                            .err()
                            .unwrap_or_else(|| failure("successor create not confirmed")));
                    };
                    let actual = validate_lease(&entry, identity, journal.feed_mode)?;
                    if actual.created_by_handoff_id.as_deref() != Some(&journal.id)
                        || actual.feed_range != child.feed_range
                    {
                        return Err(failure("incompatible successor after create"));
                    }
                    validate_progress(
                        &actual.continuation_token,
                        identity,
                        journal.feed_mode,
                        &child.feed_range.range,
                    )?;
                }
                _ => return Err(failure("invalid child create outcome")),
            }
        }
    }
    let validated = cancellation
        .wait(super::ownership::bounded(
            clock,
            deadline,
            inventory(store, clock, identity, journal.feed_mode, cancellation),
        ))
        .await?;
    if journal
        .children
        .iter()
        .any(|child| !validated.entries.contains_key(&child.id))
    {
        return Err(failure(
            "complete successor validation failed before retirement",
        ));
    }
    if let Some(parent) = parent {
        decision(cancellation,&journal.parent.id,"Successors confirmed durable. Conditionally deleting the linked parent before establishing its retirement fence.");
        let deadline = clock.now() + OPERATION_TIMEOUT;
        let state = cancellation
            .wait(super::ownership::bounded(clock, deadline, async {
                Ok(parent.state.lock().await)
            }))
            .await?;
        let deadline = deadline.min(parent.deadline(&state, OPERATION_TIMEOUT)?);
        if !parent.active.load(Ordering::SeqCst)
            || parent.releasing.load(Ordering::SeqCst)
            || !linked(&state.lease, journal)
        {
            return Err(failure("parent retirement authority unavailable"));
        }
        let invoked = std::sync::atomic::AtomicBool::new(false);
        let mut guard = MutationGuard {
            active: &parent.active,
            confirmed: false,
        };
        let outcome = retry(
            store,
            clock,
            deadline,
            true,
            Some(
                state
                    .lease
                    .last_heartbeat_at
                    .expect("confirmed parent heartbeat")
                    + super::ownership::EXPIRATION,
            ),
            Some(cancellation),
            || async {
                invoked.store(true, Ordering::SeqCst);
                store
                    .delete(identity, &state.lease.id, &state.version)
                    .await
            },
        )
        .await;
        if !invoked.load(Ordering::SeqCst)
            || outcome.as_ref().is_err_and(|error| {
                store.classify_error(error).write_outcome == LeaseStoreWriteOutcome::NotApplied
            })
        {
            guard.confirmed = true;
        } else {
            parent.active.store(false, Ordering::SeqCst);
        }
        match outcome.map_err(|error| {
            crate::CosmosErrorBuilder::from_error(error)
                .with_context("handoff parent deletion")
                .build()
        })? {
            LeaseStoreMutation::Applied(()) => {
                parent.retired.store(true, Ordering::SeqCst);
                decision(cancellation,&journal.parent.id,"Parent deletion confirmed. Children remain blocked until the same-ID retirement fence is positively confirmed.");
            }
            _ => return Err(failure("conditional parent retirement failed")),
        }
    }
    confirm_fence(journal, store, clock, cancellation)
        .await
        .map_err(|error| {
            crate::CosmosErrorBuilder::from_error(error)
                .with_context("handoff fence confirmation")
                .build()
        })
}
pub(crate) async fn confirm_fence(
    journal: &Journal,
    store: &dyn ChangeFeedLeaseStore,
    clock: &dyn Clock,
    cancellation: &RunCancellation,
) -> Result<()> {
    let mut diagnostic = Phase::new(
        cancellation.diagnostics(),
        DiagnosticPhase::TopologyRecovery,
        Some(journal.parent.id.clone()),
    );
    decision(
        cancellation,
        &journal.parent.id,
        "Confirming the same-ID retirement fence; absence alone cannot permit child activation.",
    );
    let outcome = diagnostic
        .scope(confirm_fence_inner(journal, store, clock, cancellation))
        .await;
    diagnostic.finish(&outcome,"Retirement fence confirmation failed or is unconfirmed; children remain blocked and durable handoff records are preserved.",false);
    if outcome.is_ok() {
        decision(cancellation,&journal.parent.id,"Retirement fence positively confirmed; validated successors may acquire fresh normal authority.");
    }
    outcome
}

async fn confirm_fence_inner(
    journal: &Journal,
    store: &dyn ChangeFeedLeaseStore,
    clock: &dyn Clock,
    cancellation: &RunCancellation,
) -> Result<()> {
    let deadline = clock.now() + OPERATION_TIMEOUT;
    let payload = serde_json::to_vec(&fence(journal))?;
    let result = retry(
        store,
        clock,
        deadline,
        true,
        None,
        Some(cancellation),
        || {
            store.create(
                &journal.workload_identity,
                &journal.parent.id,
                payload.clone(),
            )
        },
    )
    .await;
    if let Err(error) = &result {
        let classification = store.classify_error(error);
        if cancellation.is_requested()
            || clock.now() >= deadline
            || classification.retry_disposition != LeaseStoreRetryDisposition::Retryable
            || classification.write_outcome != LeaseStoreWriteOutcome::Unknown
        {
            return Err(error.clone());
        }
    }
    match result {
        Ok(LeaseStoreMutation::Applied(version)) if !version.is_empty() => Ok(()),
        Ok(LeaseStoreMutation::AlreadyExists) | Err(_) => {
            let entry = retry(
                store,
                clock,
                deadline,
                false,
                None,
                Some(cancellation),
                || store.read(&journal.workload_identity, &journal.parent.id),
            )
            .await?;
            let entry = entry.ok_or_else(|| failure("missing fence is not retirement proof"))?;
            validate_fence(&entry, journal)?;
            match retry(
                store,
                clock,
                deadline,
                true,
                None,
                Some(cancellation),
                || {
                    store.replace(
                        &journal.workload_identity,
                        &entry.id,
                        &entry.version,
                        payload.clone(),
                    )
                },
            )
            .await?
            {
                LeaseStoreMutation::Applied(version)
                    if !version.is_empty() && version != entry.version =>
                {
                    Ok(())
                }
                _ => Err(failure("fence confirmation failed or reused its version")),
            }
        }
        _ => Err(failure("invalid retirement fence outcome")),
    }
}
