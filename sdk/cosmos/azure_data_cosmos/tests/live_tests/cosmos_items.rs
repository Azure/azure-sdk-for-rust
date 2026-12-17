// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use crate::framework::{
    self,
    test_client::{partition_delete_skip_reason, AuthMode, TEST_MODE_ENV_VAR},
    TestClient, TestOptions,
};
use azure_core::http::StatusCode;
use azure_data_cosmos::{
    feed::FeedScope,
    models::ContainerProperties,
    options::{ItemReadOptions, OperationOptionsBuilder, QueryOptions, ReadConsistencyStrategy},
    CosmosError, CosmosStatus,
};
use futures::StreamExt;
use std::{error::Error, time::Duration};
use tokio::time::{sleep_until, timeout_at, Instant};

// New containers on enabled accounts have accepted deletes at ages of 5-10 minutes.
const FIRST_DELETE_AGE: Duration = Duration::from_secs(5 * 60);
const READINESS_BUDGET: Duration = Duration::from_secs(12 * 60);
const RETRY_DELAY: Duration = Duration::from_secs(30);
const FEATURE_DISABLED: &str = "Partition key delete feature is disabled for this account.";
const SUPPORT_HINT: &str =
    " Please contact Azure Support [https://azure.microsoft.com/support] to enable it.";

fn only_feature_disabled(error: &CosmosError) -> bool {
    // The driver unwraps the service's Errors array and joins its reasons with "; ".
    error.status().status_code() == StatusCode::BadRequest
        && error
            .to_string()
            .split_once(". Details: ")
            .is_some_and(|(_, reason)| {
                reason.strip_suffix(SUPPORT_HINT).unwrap_or(reason) == FEATURE_DISABLED
            })
}

async fn delete_when_ready<T>(
    created: Instant,
    mut delete: impl AsyncFnMut() -> azure_data_cosmos::Result<T>,
) -> Result<T, Box<dyn Error>> {
    let deadline = created + READINESS_BUDGET;
    let mut attempts = 0;
    let mut last_error = None;
    sleep_until(created + FIRST_DELETE_AGE).await;
    while Instant::now() < deadline {
        attempts += 1;
        eprintln!(
            "Partition-key delete attempt {attempts} at age {:?}",
            created.elapsed()
        );
        match timeout_at(deadline, delete()).await {
            Ok(Ok(response)) => return Ok(response),
            Ok(Err(error)) if only_feature_disabled(&error) => {
                eprintln!("Partition-key delete not ready: {error}");
                last_error = Some(error);
            }
            Ok(Err(error)) => return Err(error.into()),
            Err(_) => {
                let mut timeout = CosmosError::builder()
                    .with_status(CosmosStatus::new(StatusCode::RequestTimeout))
                    .with_message(format!(
                        "Partition-key delete attempt {attempts} timed out at age {:?}; delete outcome unknown",
                        created.elapsed()
                    ));
                if let Some(previous) = last_error {
                    timeout = timeout.with_source(previous);
                }
                return Err(timeout.build().into());
            }
        }
        sleep_until((Instant::now() + RETRY_DELAY).min(deadline)).await;
    }
    let message = format!(
        "Partition-key delete readiness timed out at age {:?} after {attempts} attempts",
        created.elapsed()
    );
    eprintln!("{message}");
    Err(last_error.map_or_else(|| message.into(), Into::into))
}

#[tokio::test]
#[cfg_attr(not(test_category = "live"), ignore = "requires live account")]
async fn begin_delete_by_partition_key() -> Result<(), Box<dyn Error>> {
    let auth = AuthMode::from_env();
    if auth == AuthMode::Key {
        framework::resolve_connection_string()
            .ok_or("live tests require a valid AZURE_COSMOS_CONNECTION_STRING")?;
    }
    let emulator = framework::targets_emulator();
    if let Some(reason) = partition_delete_skip_reason(auth, emulator) {
        eprintln!("SKIP begin_delete_by_partition_key: {reason}");
        return Ok(());
    }
    assert!(!emulator, "requires a live account");
    assert!(
        !std::env::var(TEST_MODE_ENV_VAR).is_ok_and(|mode| mode.eq_ignore_ascii_case("skipped")),
        "explicitly selected live tests cannot use AZURE_COSMOS_TEST_MODE=skipped"
    );
    const FLAG: &str = "AZURE_COSMOS_ACCOUNT_PARTITION_KEY_DELETE";
    if std::env::var(FLAG).as_deref() != Ok("true") {
        eprintln!(
            "SKIP begin_delete_by_partition_key: set {FLAG}=true for an enabled live account"
        );
        return Ok(());
    }
    TestClient::run_with_unique_db(
        async |run_context, database| {
            let container = run_context
                .create_container(
                    database,
                    ContainerProperties::new("PartitionDeletion", "/pk".into()),
                    None,
                )
                .await?;
            let created = Instant::now();
            let operation_options = OperationOptionsBuilder::new()
                .with_read_consistency_strategy(ReadConsistencyStrategy::LatestCommitted)
                .build();
            let read_options =
                ItemReadOptions::default().with_operation_options(operation_options.clone());
            let query_options = QueryOptions::default().with_operation_options(operation_options);
            for (pk, id) in [
                ("target", "shared"),
                ("target", "second"),
                ("control", "shared"),
            ] {
                container
                    .create_item(pk, id, &serde_json::json!({"id": id, "pk": pk}), None)
                    .await?;
                run_context
                    .read_item(&container, pk, id, Some(read_options.clone()))
                    .await?;
            }
            let response = delete_when_ready(created, || {
                container.begin_delete_by_partition_key("target", None)
            })
            .await?;
            assert!(response.status().is_success());
            assert_eq!(
                response.diagnostics().operation_name(),
                Some("begin_delete_by_partition_key")
            );
            tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    let mut hidden = true;
                    for id in ["shared", "second"] {
                        match container
                            .read_item("target", id, Some(read_options.clone()))
                            .await
                        {
                            Ok(_) => hidden = false,
                            Err(error) if error.status().status_code() == StatusCode::NotFound => {}
                            Err(error) => return Err(error),
                        }
                    }
                    let mut pages = container
                        .query_items::<String>(
                            "SELECT VALUE c.id FROM c",
                            FeedScope::partition("target"),
                            Some(query_options.clone()),
                        )
                        .await?
                        .into_pages();
                    while let Some(page) = pages.next().await {
                        hidden &= page?.into_items().is_empty();
                    }
                    if hidden {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                Ok::<_, azure_data_cosmos::CosmosError>(())
            })
            .await??;
            let control: serde_json::Value = container
                .read_item("control", "shared", Some(read_options))
                .await?
                .into_model()?;
            assert_eq!(control["pk"], "control");
            let mut pages = container
                .query_items::<String>(
                    "SELECT VALUE c.id FROM c",
                    FeedScope::full_container(),
                    Some(query_options),
                )
                .await?
                .into_pages();
            let mut ids = Vec::new();
            while let Some(page) = pages.next().await {
                ids.extend(page?.into_items());
            }
            assert_eq!(ids, ["shared"]);
            Ok(())
        },
        Some(TestOptions {
            timeout: Some(READINESS_BUDGET + Duration::from_secs(180)),
            disable_throttle_replay: true,
            ..Default::default()
        }),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::{
        delete_when_ready, FEATURE_DISABLED, FIRST_DELETE_AGE, READINESS_BUDGET, RETRY_DELAY,
        SUPPORT_HINT,
    };
    use azure_core::http::StatusCode;
    use azure_data_cosmos::{CosmosError, CosmosStatus};
    use std::future::pending;
    use tokio::time::Instant;

    fn rejection(status: StatusCode, detail: &str) -> CosmosError {
        CosmosError::builder()
            .with_status(CosmosStatus::new(status))
            .with_message(format!(
                "Cosmos DB returned HTTP {}: Unknown. Details: {detail}",
                u16::from(status)
            ))
            .build()
    }

    #[tokio::test(start_paused = true)]
    async fn ages_fixture_then_retries_disabled_delete() {
        let created = Instant::now();
        let mut ages = Vec::new();
        tokio::time::advance(RETRY_DELAY).await;
        delete_when_ready(created, async || {
            ages.push(created.elapsed());
            match ages.len() {
                1 => Err(rejection(
                    StatusCode::BadRequest,
                    &format!("{FEATURE_DISABLED}{SUPPORT_HINT}"),
                )),
                _ => Ok(()),
            }
        })
        .await
        .unwrap();
        assert_eq!(ages, [FIRST_DELETE_AGE, FIRST_DELETE_AGE + RETRY_DELAY]);
    }

    #[tokio::test(start_paused = true)]
    async fn unrelated_delete_errors_stop_immediately() {
        for error in [
            rejection(StatusCode::BadRequest, "Partition key mismatch"),
            rejection(
                StatusCode::BadRequest,
                &format!("{FEATURE_DISABLED}{SUPPORT_HINT}; Partition key mismatch"),
            ),
            rejection(StatusCode::Forbidden, FEATURE_DISABLED),
            rejection(StatusCode::TooManyRequests, "Too Many Requests"),
        ] {
            let created = Instant::now();
            let mut attempts = 0;
            let result = delete_when_ready(created, async || {
                attempts += 1;
                Err::<(), _>(error.clone())
            })
            .await;
            assert_eq!(result.unwrap_err().to_string(), error.to_string());
            assert_eq!(attempts, 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_rejection_fails_at_deadline() {
        let created = Instant::now();
        let rejection = rejection(StatusCode::BadRequest, FEATURE_DISABLED);
        let result = delete_when_ready(created, async || Err::<(), _>(rejection.clone())).await;
        assert_eq!(created.elapsed(), READINESS_BUDGET);
        assert_eq!(result.unwrap_err().to_string(), rejection.to_string());
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_retry_reports_unknown_outcome_with_prior_rejection() {
        let created = Instant::now();
        let error = rejection(StatusCode::BadRequest, FEATURE_DISABLED);
        let mut attempts = 0;
        let result = delete_when_ready(created, async || {
            attempts += 1;
            if attempts == 1 {
                return Err::<(), _>(error.clone());
            }
            pending().await
        })
        .await;
        assert_eq!(attempts, 2);
        assert_eq!(created.elapsed(), READINESS_BUDGET);
        let timeout = result.unwrap_err();
        assert!(timeout.to_string().contains("attempt 2 timed out"));
        assert!(timeout.to_string().contains("delete outcome unknown"));
        assert_eq!(timeout.source().unwrap().to_string(), error.to_string());
    }
}
