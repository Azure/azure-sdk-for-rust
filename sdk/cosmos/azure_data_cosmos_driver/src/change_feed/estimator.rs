// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Read-only change feed lag estimation over persisted processor leases.

use std::{num::NonZeroU32, sync::Arc, time::Instant};

use azure_core::{fmt::SafeDebug, http::StatusCode};
use futures::future::try_join_all;
use serde::Deserialize;

use crate::{
    change_feed::{
        bootstrap::{resolve_workload_identity, LeaseDocument},
        processor::{
            cancellation::RunCancellation,
            ownership::{bounded, SystemClock},
        },
        topology::{is_partition_split_or_merge, list_leases},
        ChangeFeedLeaseStore, ChangeFeedLeaseStoreTarget, LEASE_OPERATION_TIMEOUT,
    },
    models::{
        ChangeFeedMode, ContainerReference, ContinuationToken, CosmosOperation, MaxItemCountHint,
    },
    options::{OperationOptions, PlanOptions},
    CosmosDriver, CosmosError, CosmosStatus, Result,
};

/// Estimated pending work and ownership snapshot for one change feed lease.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
pub struct ChangeFeedProcessorState {
    lease_token: String,
    owner: Option<String>,
    estimated_lag: u64,
}

impl ChangeFeedProcessorState {
    /// Returns the deterministic `<min>-<max>` lease token identifying this partition range.
    pub fn lease_token(&self) -> &str {
        &self.lease_token
    }

    /// Returns the worker currently recorded as owning this lease, if any.
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// Returns the estimated number of pending changes yet to be processed for this lease.
    pub fn estimated_lag(&self) -> u64 {
        self.estimated_lag
    }
}

/// Read-only driver estimator that computes per-lease pending change feed lag without
/// mutating leases or acquiring ownership.
pub struct ChangeFeedEstimator {
    source: Arc<CosmosDriver>,
    container: ContainerReference,
    lease_store_target: ChangeFeedLeaseStoreTarget,
    workload_name: String,
    change_feed_mode: ChangeFeedMode,
}

impl ChangeFeedEstimator {
    /// Creates an estimator for `workload_name` over `container` and `lease_store_target`
    /// without issuing I/O.
    ///
    /// # Errors
    ///
    /// Returns status 400 if `workload_name` is blank.
    pub fn new(
        source: Arc<CosmosDriver>,
        container: ContainerReference,
        lease_store_target: ChangeFeedLeaseStoreTarget,
        workload_name: impl Into<String>,
        change_feed_mode: ChangeFeedMode,
    ) -> Result<Self> {
        let workload_name = workload_name.into();
        if workload_name.trim().is_empty() {
            return Err(CosmosError::builder()
                .with_status(CosmosStatus::new(StatusCode::BadRequest))
                .with_message("workload name must not be blank")
                .build());
        }
        Ok(Self {
            source,
            container,
            lease_store_target,
            workload_name,
            change_feed_mode,
        })
    }

    /// Estimates pending work for every persisted lease in this workload.
    ///
    /// Returns an empty vector when no leases have been initialized yet. For each lease:
    /// - An uncheckpointed lease (`continuation_token == None`) reports sentinel lag `1` so
    ///   autoscalers and listeners wake up until the processor writes its first checkpoint.
    /// - A lease whose partition split while the processor was dormant (`410 Gone`) reports
    ///   sentinel lag `1`.
    /// - Otherwise polls a single item (`max_item_count = 1`) from the lease's continuation
    ///   token and computes `session_lsn - (first_item_lsn - 1)` (or `0` on `304 NotModified`).
    ///
    /// # Errors
    ///
    /// Returns container resolution, lease-store validation/listing, or source read errors.
    pub async fn current_state(&self) -> Result<Vec<ChangeFeedProcessorState>> {
        let deadline = Instant::now() + LEASE_OPERATION_TIMEOUT;
        let lease_store: Arc<dyn ChangeFeedLeaseStore> = match &self.lease_store_target {
            ChangeFeedLeaseStoreTarget::Cosmos(cosmos_lease_store) => {
                bounded(&SystemClock, deadline, cosmos_lease_store.validate()).await?;
                cosmos_lease_store.clone()
            }
            ChangeFeedLeaseStoreTarget::Custom(lease_store) => lease_store.clone(),
        };

        let (workload_identity, resolved_container) = bounded(
            &SystemClock,
            deadline,
            resolve_workload_identity(&self.source, &self.container, &self.workload_name),
        )
        .await?;

        let cancellation = RunCancellation::default();
        let leases = list_leases(
            lease_store.as_ref(),
            &SystemClock,
            &workload_identity,
            self.change_feed_mode,
            &cancellation,
            Instant::now() + LEASE_OPERATION_TIMEOUT,
        )
        .await?;

        if leases.is_empty() {
            return Ok(Vec::new());
        }

        try_join_all(
            leases
                .into_iter()
                .map(|lease| estimate_lease_lag(&self.source, &resolved_container, lease)),
        )
        .await
    }

    /// Returns the total estimated pending changes summed across all persisted leases.
    ///
    /// Returns `0` when no leases exist yet.
    ///
    /// # Errors
    ///
    /// Returns container resolution, lease-store validation/listing, or source read errors.
    pub async fn estimated_lag(&self) -> Result<u64> {
        let states = self.current_state().await?;
        Ok(states.iter().fold(0_u64, |total, state| {
            total.saturating_add(state.estimated_lag)
        }))
    }
}

#[derive(Deserialize)]
struct EstimatorFeedBody {
    #[serde(rename = "Documents", default)]
    documents: Vec<serde_json::Value>,
}

/// Computes the estimated pending change count for a single `LeaseDocument`.
async fn estimate_lease_lag(
    source: &CosmosDriver,
    container: &ContainerReference,
    lease: LeaseDocument,
) -> Result<ChangeFeedProcessorState> {
    let Some(continuation_token) = lease.continuation_token else {
        // Mirror .NET (#5847): an uncheckpointed lease reports sentinel lag 1 so downstream
        // scalers/listeners know the workload has not yet written a baseline checkpoint.
        return Ok(ChangeFeedProcessorState {
            lease_token: lease.id,
            owner: lease.owner,
            estimated_lag: 1,
        });
    };

    let mut operation = match lease.feed_mode {
        ChangeFeedMode::LatestVersion => {
            CosmosOperation::change_feed(container.clone(), Some(lease.feed_range.clone()))
        }
        ChangeFeedMode::AllVersionsAndDeletes => {
            CosmosOperation::change_feed_all_versions_and_deletes(
                container.clone(),
                Some(lease.feed_range.clone()),
            )
        }
    }
    .with_max_item_count(MaxItemCountHint::Limit(
        NonZeroU32::new(1).expect("nonzero limit"),
    ));
    operation.change_feed_processing = true;

    let token = ContinuationToken::from_string(continuation_token);
    let options = OperationOptions::default();

    let mut plan = match source
        .plan_operation(operation, &options, Some(&token), &PlanOptions::default())
        .await
    {
        Ok(plan) => plan,
        Err(error) if is_partition_split_or_merge(&error) => {
            // Mirror .NET (#4285): dormant partition split reports sentinel lag 1.
            return Ok(ChangeFeedProcessorState {
                lease_token: lease.id,
                owner: lease.owner,
                estimated_lag: 1,
            });
        }
        Err(error) => return Err(error),
    };

    let response = match source
        .execute_plan(&mut plan, Some(container.clone()), options)
        .await
    {
        Ok(Some(response)) => response,
        Ok(None) => {
            return Ok(ChangeFeedProcessorState {
                lease_token: lease.id,
                owner: lease.owner,
                estimated_lag: 0,
            });
        }
        Err(error) if is_partition_split_or_merge(&error) => {
            return Ok(ChangeFeedProcessorState {
                lease_token: lease.id,
                owner: lease.owner,
                estimated_lag: 1,
            });
        }
        Err(error) => return Err(error),
    };

    if response.status().status_code() == StatusCode::NotModified {
        return Ok(ChangeFeedProcessorState {
            lease_token: lease.id,
            owner: lease.owner,
            estimated_lag: 0,
        });
    }

    let session_lsn = response
        .headers()
        .session_token
        .as_ref()
        .and_then(|token| extract_lsn_from_session_token(token.as_str()));

    let feed: EstimatorFeedBody = response.into_body().into_single()?;
    let Some(first_document) = feed.documents.first() else {
        return Ok(ChangeFeedProcessorState {
            lease_token: lease.id,
            owner: lease.owner,
            estimated_lag: 0,
        });
    };

    let estimated_lag = match (session_lsn, extract_first_item_lsn(first_document)) {
        (Some(latest_lsn), Some(first_item_lsn)) if first_item_lsn > 0 => {
            let last_query_lsn = first_item_lsn - 1;
            latest_lsn.saturating_sub(last_query_lsn)
        }
        // Missing or unparseable LSN when at least one pending document was returned.
        _ => 1,
    };

    Ok(ChangeFeedProcessorState {
        lease_token: lease.id,
        owner: lease.owner,
        estimated_lag,
    })
}

/// Extracts the partition's global LSN from a Cosmos DB `x-ms-session-token` header value.
///
/// Supports both V2 (`{pkrange}:{version}#{global_lsn}#{region}={local_lsn}`) and V1
/// (`{pkrange}:{lsn}` / `{pkrange}:-1#{lsn}`) formats.
fn extract_lsn_from_session_token(session_token: &str) -> Option<u64> {
    let first_range = session_token.split(',').next()?.trim();
    if first_range.is_empty() {
        return None;
    }
    let after_colon = first_range.split_once(':')?.1;
    let mut segments = after_colon.split('#');
    let first = segments.next()?;
    let lsn_str = segments.next().unwrap_or(first);
    lsn_str.trim().parse::<u64>().ok()
}

/// Extracts the LSN from a flat change feed document (`_lsn`) or a structured
/// `SeparateMetadataWithCrts` envelope (`metadata.lsn` or `current._lsn`).
fn extract_first_item_lsn(document: &serde_json::Value) -> Option<u64> {
    let value = document
        .get("_lsn")
        .or_else(|| document.get("metadata").and_then(|m| m.get("lsn")))
        .or_else(|| document.get("current").and_then(|c| c.get("_lsn")))?;
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|s| s.parse::<u64>().ok()))
}

#[cfg(test)]
mod tests {
    use super::{extract_first_item_lsn, extract_lsn_from_session_token};
    use serde_json::json;

    #[test]
    fn parses_v1_and_v2_session_token_lsns() {
        assert_eq!(extract_lsn_from_session_token("0:1#100#0=100"), Some(100));
        assert_eq!(
            extract_lsn_from_session_token("0:1#42#0=42,1:1#10#0=10"),
            Some(42)
        );
        assert_eq!(extract_lsn_from_session_token("0:-1#17"), Some(17));
        assert_eq!(extract_lsn_from_session_token("0:5"), Some(5));
        assert_eq!(extract_lsn_from_session_token(""), None);
        assert_eq!(extract_lsn_from_session_token("invalid"), None);
    }

    #[test]
    fn extracts_lsn_from_latest_and_avad_documents() {
        assert_eq!(
            extract_first_item_lsn(&json!({ "id": "1", "_lsn": 12 })),
            Some(12)
        );
        assert_eq!(
            extract_first_item_lsn(&json!({ "id": "1", "_lsn": "15" })),
            Some(15)
        );
        assert_eq!(
            extract_first_item_lsn(&json!({ "current": { "id": "1" }, "metadata": { "lsn": 27 } })),
            Some(27)
        );
        assert_eq!(
            extract_first_item_lsn(
                &json!({ "current": { "id": "1", "_lsn": 31 }, "metadata": {} })
            ),
            Some(31)
        );
        assert_eq!(extract_first_item_lsn(&json!({ "id": "1" })), None);
    }
}
