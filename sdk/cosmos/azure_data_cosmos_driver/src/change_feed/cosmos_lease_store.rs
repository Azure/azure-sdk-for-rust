// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/02-workload-initialization.md

use std::{error::Error, fmt, num::NonZeroU32, sync::Arc};

use async_trait::async_trait;
use azure_core::http::{Etag, StatusCode};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};

use crate::{
    change_feed::{
        ChangeFeedLeaseStore, LeaseStoreEntry, LeaseStoreErrorClassification, LeaseStoreMutation,
        LeaseStorePage, LeaseStoreRetryDisposition, LeaseStoreWriteOutcome,
    },
    diagnostics::RequestSentStatus,
    models::{
        ContainerReference, ContinuationToken, CosmosOperation, CosmosResponse, FeedRange,
        ItemReference, MaxItemCountHint, Precondition, ResponseBody,
    },
    options::{OperationOptions, PlanOptions},
    CosmosDriver, CosmosError, CosmosErrorBuilder, CosmosStatus, Result,
};

/// Built-in Cosmos DB storage for opaque coordination records.
///
/// Retains the supplied driver and container without I/O. Operations inherit
/// configured routing, consistency, and write-region behavior without region pinning.
/// The client and service determine read visibility and regional write behavior;
/// a missing read is not proof that another client's write cannot exist or complete.
/// This provider performs storage operations, not initialization or ownership.
pub struct CosmosLeaseStore {
    driver: Arc<CosmosDriver>,
    container: ContainerReference,
}

#[derive(Serialize, Deserialize)]
struct StoredRecord {
    id: String,
    namespace: String,
    record_id: String,
    payload: String,
}

#[derive(Deserialize)]
struct ListedRecord {
    #[serde(flatten)]
    record: StoredRecord,
    _etag: String,
}

#[derive(Deserialize)]
struct RecordFeed {
    #[serde(rename = "Documents")]
    records: Vec<ListedRecord>,
}

impl CosmosLeaseStore {
    /// Retains container connection configuration without storage calls.
    pub fn new(driver: Arc<CosmosDriver>, container: ContainerReference) -> Self {
        Self { driver, container }
    }

    /// Validates container partitioning and TTL safety.
    ///
    /// # Errors
    ///
    /// Returns storage errors or invalid configuration if the container does
    /// not use `/id` partitioning or sets a positive default TTL (which would
    /// expire persisted lease documents). Accepts TTL disabled (`defaultTtl`
    /// absent or `null`) and `defaultTtl == -1`, without imposing lease-specific
    /// consistency, region, or account write-mode requirements.
    pub async fn validate(&self) -> Result<()> {
        let response = self
            .driver
            .execute_singleton_operation(
                CosmosOperation::read_container(self.container.clone()),
                OperationOptions::default(),
            )
            .await
            .map_err(|error| tag_failure(error, false))?;
        let properties: serde_json::Value = response
            .into_body()
            .into_single()
            .map_err(|error| tag_failure(error, false))?;
        let valid_ttl = match properties.get("defaultTtl") {
            None | Some(serde_json::Value::Null) => true,
            Some(value) => value.as_i64() == Some(-1),
        };
        if properties["partitionKey"]["paths"] != serde_json::json!(["/id"]) || !valid_ttl {
            return Err(invalid(
                "Cosmos lease storage requires /id partitioning and must not set a positive default TTL",
            ));
        }
        Ok(())
    }

    fn item(&self, id: &str) -> ItemReference {
        ItemReference::from_name(&self.container, id.to_owned().into(), id.to_owned())
    }

    async fn write(&self, operation: CosmosOperation) -> Result<CosmosResponse> {
        self.driver
            .execute_singleton_operation(operation, OperationOptions::default())
            .await
    }
}

#[async_trait]
impl ChangeFeedLeaseStore for CosmosLeaseStore {
    fn classify_error(&self, error: &CosmosError) -> LeaseStoreErrorClassification {
        let mut source: Option<&(dyn Error + 'static)> = Some(error);
        while let Some(cause) = source {
            if let Some(failure) = cause.downcast_ref::<ProviderFailure>() {
                return failure.classification;
            }
            source = cause.source();
        }
        LeaseStoreErrorClassification {
            retry_disposition: LeaseStoreRetryDisposition::NonRetriable,
            write_outcome: LeaseStoreWriteOutcome::Unknown,
        }
    }

    async fn read(&self, namespace: &str, id: &str) -> Result<Option<LeaseStoreEntry>> {
        let result = async {
            let physical = physical_id(namespace, id)?;
            match self
                .driver
                .execute_singleton_operation(
                    CosmosOperation::read_item(self.item(&physical)),
                    OperationOptions::default(),
                )
                .await
            {
                Ok(response) => {
                    let diagnostics = response.diagnostics();
                    let decorate = |error| {
                        CosmosErrorBuilder::from_error(error)
                            .with_diagnostics(diagnostics.clone())
                            .build()
                    };
                    let version = version(&response).map_err(decorate)?;
                    let record = response.into_body().into_single().map_err(decorate)?;
                    let entry = entry(record, version, namespace).map_err(decorate)?;
                    if entry.id != id {
                        return Err(invalid("Cosmos lease record ID does not match the request"));
                    }
                    Ok(Some(entry))
                }
                Err(error) if item_not_found(&error) => Ok(None),
                Err(error) => Err(error),
            }
        }
        .await;
        result.map_err(|error| tag_failure(error, false))
    }

    async fn list(
        &self,
        namespace: &str,
        continuation: Option<&str>,
        limit: NonZeroU32,
    ) -> Result<LeaseStorePage> {
        let result = async {
            let operation =
                CosmosOperation::query_items(self.container.clone(), Some(FeedRange::full()))
                    .with_max_item_count(MaxItemCountHint::Limit(limit))
                    .with_body(serde_json::to_vec(&serde_json::json!({
                        "query": "SELECT * FROM c WHERE c.namespace = @namespace",
                        "parameters": [{"name": "@namespace", "value": namespace}]
                    }))?);
            let options = OperationOptions::default();
            let token = continuation.map(|value| ContinuationToken::from_string(value.into()));
            let mut plan = self
                .driver
                .plan_operation(operation, &options, token.as_ref(), &PlanOptions::default())
                .await?;
            let Some(response) = self
                .driver
                .execute_plan(&mut plan, Some(self.container.clone()), options)
                .await?
            else {
                return Ok(LeaseStorePage {
                    entries: Vec::new(),
                    continuation: None,
                });
            };
            let continuation = Some(plan.to_continuation_token()?.as_str().to_owned());
            let diagnostics = response.diagnostics();
            let decorate = |error| {
                CosmosErrorBuilder::from_error(error)
                    .with_diagnostics(diagnostics.clone())
                    .build()
            };
            let records: Vec<ListedRecord> = match response.into_body() {
                body @ ResponseBody::Bytes(_) => {
                    body.into_single::<RecordFeed>().map_err(decorate)?.records
                }
                body => body.into_items().map_err(decorate)?,
            };
            if records.len() > limit.get() as usize {
                return Err(invalid("Cosmos listing exceeded the requested item limit"));
            }
            let entries = records
                .into_iter()
                .map(|listed| entry(listed.record, listed._etag, namespace).map_err(decorate))
                .collect::<Result<Vec<_>>>()?;
            Ok(LeaseStorePage {
                entries,
                continuation,
            })
        }
        .await;
        result.map_err(|error| tag_failure(error, false))
    }

    async fn create(
        &self,
        namespace: &str,
        id: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let result = async {
            let record = record(namespace, id, payload)?;
            match self
                .write(
                    CosmosOperation::create_item(self.item(&record.id))
                        .with_body(serde_json::to_vec(&record)?),
                )
                .await
            {
                Ok(response) => Ok(LeaseStoreMutation::Applied(version(&response)?)),
                Err(error) if error.status().status_code() == StatusCode::Conflict => {
                    Ok(LeaseStoreMutation::AlreadyExists)
                }
                Err(error) => Err(error),
            }
        }
        .await;
        result.map_err(|error| tag_failure(error, true))
    }

    async fn replace(
        &self,
        namespace: &str,
        id: &str,
        expected_version: &str,
        payload: Vec<u8>,
    ) -> Result<LeaseStoreMutation<String>> {
        let result = async {
            let record = record(namespace, id, payload)?;
            match self
                .write(
                    CosmosOperation::replace_item(self.item(&record.id))
                        .with_precondition(Precondition::IfMatch(Etag::from(
                            expected_version.to_owned(),
                        )))
                        .with_body(serde_json::to_vec(&record)?),
                )
                .await
            {
                Ok(response) => Ok(LeaseStoreMutation::Applied(version(&response)?)),
                Err(error) => conditional(error),
            }
        }
        .await;
        result.map_err(|error| tag_failure(error, true))
    }

    async fn delete(
        &self,
        namespace: &str,
        id: &str,
        expected_version: &str,
    ) -> Result<LeaseStoreMutation<()>> {
        let result = async {
            let physical = physical_id(namespace, id)?;
            match self
                .write(
                    CosmosOperation::delete_item(self.item(&physical)).with_precondition(
                        Precondition::IfMatch(Etag::from(expected_version.to_owned())),
                    ),
                )
                .await
            {
                Ok(_) => Ok(LeaseStoreMutation::Applied(())),
                Err(error) => conditional(error),
            }
        }
        .await;
        result.map_err(|error| tag_failure(error, true))
    }
}

fn record(namespace: &str, id: &str, payload: Vec<u8>) -> Result<StoredRecord> {
    Ok(StoredRecord {
        id: physical_id(namespace, id)?,
        namespace: namespace.into(),
        record_id: id.into(),
        payload: URL_SAFE_NO_PAD.encode(payload),
    })
}

fn physical_id(namespace: &str, id: &str) -> Result<String> {
    let value = format!(
        "cfp.{}.{}",
        URL_SAFE_NO_PAD.encode(namespace),
        URL_SAFE_NO_PAD.encode(id)
    );
    if value.len() > 1023 {
        return Err(invalid(
            "namespaced lease record ID exceeds the Cosmos item ID limit",
        ));
    }
    Ok(value)
}

fn entry(record: StoredRecord, version: String, namespace: &str) -> Result<LeaseStoreEntry> {
    if record.namespace != namespace
        || record.id != physical_id(namespace, &record.record_id)?
        || version.is_empty()
    {
        return Err(invalid("invalid namespaced Cosmos lease record"));
    }
    let payload = URL_SAFE_NO_PAD.decode(record.payload).map_err(|error| {
        CosmosError::builder()
            .with_status(CosmosStatus::new(StatusCode::BadRequest))
            .with_message("invalid Cosmos lease payload encoding")
            .with_source(error)
            .build()
    })?;
    Ok(LeaseStoreEntry {
        id: record.record_id,
        payload,
        version,
    })
}

fn version(response: &CosmosResponse) -> Result<String> {
    response
        .headers()
        .etag
        .as_ref()
        .map(ToString::to_string)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| invalid("Cosmos lease response did not contain an ETag"))
}

fn conditional<T>(error: CosmosError) -> Result<LeaseStoreMutation<T>> {
    match error.status().status_code() {
        StatusCode::NotFound if item_not_found(&error) => Ok(LeaseStoreMutation::NotFound),
        StatusCode::PreconditionFailed => Ok(LeaseStoreMutation::VersionMismatch),
        _ => Err(error),
    }
}

fn item_not_found(error: &CosmosError) -> bool {
    error.status().status_code() == StatusCode::NotFound
        && error
            .status()
            .sub_status()
            .is_none_or(|status| status.value() == 0)
}

#[derive(Debug)]
struct ProviderFailure {
    classification: LeaseStoreErrorClassification,
    cause: CosmosError,
}
impl fmt::Display for ProviderFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.cause.fmt(formatter)
    }
}
impl Error for ProviderFailure {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.cause)
    }
}

fn tag_failure(error: CosmosError, mutation: bool) -> CosmosError {
    let retriable = error.status()
        != crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID
        && error.status() != crate::error::status_codes::SERIALIZATION_REQUEST_BODY_INVALID
        && matches!(
            error.status().status_code(),
            StatusCode::RequestTimeout
                | StatusCode::TooManyRequests
                | StatusCode::InternalServerError
                | StatusCode::BadGateway
                | StatusCode::ServiceUnavailable
                | StatusCode::GatewayTimeout
        );
    let not_applied = !mutation
        || error.diagnostics().is_some_and(|diagnostics| {
            let requests = diagnostics.requests();
            !requests.is_empty()
                && requests.iter().all(|request| {
                    request.request_sent() == RequestSentStatus::NotSent
                        || request.status().status_code() == StatusCode::TooManyRequests
                })
        });
    let classification = LeaseStoreErrorClassification {
        retry_disposition: if retriable {
            LeaseStoreRetryDisposition::Retriable
        } else {
            LeaseStoreRetryDisposition::NonRetriable
        },
        write_outcome: if not_applied {
            LeaseStoreWriteOutcome::NotApplied
        } else {
            LeaseStoreWriteOutcome::Unknown
        },
    };
    CosmosErrorBuilder::from_error(error.clone())
        .with_source(ProviderFailure {
            classification,
            cause: error,
        })
        .build()
}

fn invalid(message: &str) -> CosmosError {
    CosmosError::builder()
        .with_status(CosmosStatus::new(StatusCode::BadRequest))
        .with_message(message.to_owned())
        .build()
}
