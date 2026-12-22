// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use azure_data_cosmos_driver::error::{status_codes, CosmosError};
use std::{error::Error, fmt::Display, time::Duration};
use tokio::time::{sleep, timeout_at, Instant};

pub(super) fn connection_failure(error: &CosmosError) -> bool {
    let connect = |e: &CosmosError| {
        !e.is_from_wire()
            && matches!(
                e.status(),
                status_codes::TRANSPORT_CONNECTION_FAILED | status_codes::TRANSPORT_DNS_FAILED
            )
    };
    connect(error)
        || (!error.is_from_wire()
            && error.status() == status_codes::TRANSPORT_GENERATED_503
            && error
                .source()
                .and_then(|s| s.downcast_ref())
                .is_some_and(connect))
}

// Only for idempotent live reads with a known restart point, never writes or test bodies.
pub(super) async fn retry_read<T>(
    read: impl AsyncFnMut() -> Result<T, CosmosError>,
) -> Result<T, CosmosError> {
    retry_if(read, connection_failure).await
}

pub(super) async fn retry_if<T, E: Display>(
    mut read: impl AsyncFnMut() -> Result<T, E>,
    retryable: impl Fn(&E) -> bool,
) -> Result<T, E> {
    let mut result = read().await;
    let deadline = Instant::now() + Duration::from_secs(60);
    for delay in [1, 2] {
        let Err(error) = &result else { break };
        if !retryable(error) {
            break;
        }
        eprintln!("Retrying live read in {delay}s after connection failure: {error}");
        let Ok(next) = timeout_at(deadline, async {
            sleep(Duration::from_secs(delay)).await;
            read().await
        })
        .await
        else {
            break;
        };
        result = next;
    }
    result
}

#[cfg(all(
    test,
    feature = "__internal_in_memory_emulator",
    feature = "fault_injection"
))]
pub(super) mod outage {
    use super::{sleep, Duration, Instant};
    use azure_data_cosmos_driver::fault_injection::{
        FaultInjectionConditionBuilder, FaultInjectionErrorType, FaultInjectionResultBuilder,
        FaultInjectionRule, FaultInjectionRuleBuilder, FaultOperationType,
    };
    use std::{future::Future, sync::Arc};

    pub(crate) fn connection_fault(operation: FaultOperationType) -> Arc<FaultInjectionRule> {
        Arc::new(
            FaultInjectionRuleBuilder::new(
                operation.to_string(),
                FaultInjectionResultBuilder::new()
                    .with_error(FaultInjectionErrorType::ConnectionError)
                    .build(),
            )
            .with_condition(
                FaultInjectionConditionBuilder::new()
                    .with_operation_type(operation)
                    .build(),
            )
            .build(),
        )
    }

    pub(crate) async fn recover<T>(fault: &FaultInjectionRule, read: impl Future<Output = T>) -> T {
        let started = Instant::now();
        let (result, ()) = tokio::join!(read, async {
            sleep(Duration::from_millis(500)).await;
            fault.disable();
        });
        assert!(fault.hit_count() > 0);
        assert!(started.elapsed() >= Duration::from_secs(1));
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{retry_read, status_codes, CosmosError, Duration, Error, Instant};
    use azure_core::http::StatusCode;
    use azure_data_cosmos_driver::CosmosStatus;

    #[tokio::test(start_paused = true)]
    async fn hung_retry_returns_the_connection_error_at_the_deadline() {
        let started = Instant::now();
        let mut first = true;
        let error = retry_read::<()>(async || {
            if first {
                first = false;
                return Err(CosmosError::builder()
                    .with_status(status_codes::TRANSPORT_CONNECTION_FAILED)
                    .build());
            }
            std::future::pending().await
        })
        .await
        .unwrap_err();
        assert_eq!(started.elapsed(), Duration::from_secs(60));
        assert_eq!(error.status(), status_codes::TRANSPORT_CONNECTION_FAILED);
    }

    #[tokio::test(start_paused = true)]
    async fn retries_only_typed_connect_failures_and_preserves_the_last_source() {
        for (outer, inner, expected) in [
            (
                status_codes::TRANSPORT_GENERATED_503,
                status_codes::TRANSPORT_CONNECTION_FAILED,
                3,
            ),
            (
                status_codes::TRANSPORT_GENERATED_503,
                status_codes::TRANSPORT_IO_FAILED,
                1,
            ),
            (
                CosmosStatus::new(StatusCode::ServiceUnavailable),
                status_codes::TRANSPORT_CONNECTION_FAILED,
                1,
            ),
            (
                CosmosStatus::new(StatusCode::Unauthorized),
                status_codes::TRANSPORT_CONNECTION_FAILED,
                1,
            ),
            (
                status_codes::CLIENT_READ_SESSION_NOT_AVAILABLE,
                status_codes::READ_SESSION_NOT_AVAILABLE,
                1,
            ),
        ] {
            let mut attempts = 0;
            let error = retry_read::<()>(async || {
                attempts += 1;
                Err(CosmosError::builder()
                    .with_status(outer)
                    .with_source(
                        CosmosError::builder()
                            .with_status(inner)
                            .with_message(format!("attempt {attempts}"))
                            .build(),
                    )
                    .build())
            })
            .await
            .unwrap_err();
            assert_eq!(attempts, expected);
            assert_eq!(error.status(), outer);
            let cause = error
                .source()
                .unwrap()
                .downcast_ref::<CosmosError>()
                .unwrap();
            assert_eq!(cause.status(), inner);
            assert!(cause.to_string().contains(&format!("attempt {attempts}")));
        }
    }
}
