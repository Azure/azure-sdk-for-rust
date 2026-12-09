// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use async_trait::async_trait;
use azure_core::{
    credentials::{AccessToken, TokenCredential, TokenRequestOptions},
    http::StatusCode,
};
use azure_data_cosmos::{
    fault_injection::{
        CustomResponseBuilder, FaultInjectionConditionBuilder, FaultInjectionResultBuilder,
        FaultInjectionRuleBuilder, FaultOperationType,
    },
    CosmosCredential,
};
use cosspec::{
    backend::ClientOptions, spec_test, testdata::Item, HttpTap, SharedContainer, SpecResult,
};
use futures::join;
use std::{
    error::Error,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

/// A client's credential failure does not affect another client sharing its
/// runtime and cached container metadata, even when both issue reads concurrently.
#[spec_test]
pub async fn credentials_are_not_shared(
    #[profile(basic_items)] container: SharedContainer,
    tap: HttpTap,
) -> SpecResult {
    let credential = Arc::new(ControlledCredential::default());
    let first = container
        .client_with_options(credential_options(credential.clone(), "first", &tap)?)
        .await?;
    let second = container
        .client_with_options(ClientOptions {
            label: Some("second"),
            ..Default::default()
        })
        .await?;
    let expected = container.dataset().get("item-07");
    credential.failed.store(true, Ordering::SeqCst);
    tap.clear();

    let (failed, healthy) = join!(
        first.read_item(expected.partition_key(), &expected.id, None),
        second.read_item(expected.partition_key(), &expected.id, None),
    );

    assert_credential_failure(&failed.expect_err("the first client's credential must fail"));
    assert_eq!(healthy?.into_model::<Item>()?, expected);
    let reads = tap.operation("ReadItem");
    assert!(!reads.is_empty());
    assert!(reads
        .iter()
        .all(|record| record.label.as_deref() == Some("second")));
    Ok(())
}

/// A client with a failing credential cannot fall back to another client's
/// credential through shared container metadata.
#[spec_test]
pub async fn credential_failure_cannot_use_another_client(
    #[profile(basic_items)] container: SharedContainer,
    tap: HttpTap,
) -> SpecResult {
    let first = container
        .client_with_options(ClientOptions {
            label: Some("first"),
            ..Default::default()
        })
        .await?;
    let credential = Arc::new(ControlledCredential::default());
    let second = container
        .client_with_options(credential_options(credential.clone(), "second", &tap)?)
        .await?;
    let expected = container.dataset().get("item-07");
    credential.failed.store(true, Ordering::SeqCst);
    tap.clear();

    let error = second
        .read_item(expected.partition_key(), &expected.id, None)
        .await
        .expect_err("the requesting client's credential must fail");

    assert_credential_failure(&error);
    assert!(tap.operation("ReadItem").is_empty());
    let response = first
        .read_item(expected.partition_key(), &expected.id, None)
        .await?;
    assert_eq!(response.into_model::<Item>()?, expected);
    Ok(())
}

fn credential_options(
    credential: Arc<ControlledCredential>,
    label: &'static str,
    tap: &HttpTap,
) -> SpecResult<ClientOptions> {
    let ranges = tap
        .records()
        .into_iter()
        .filter(|record| record.url.contains("/pkranges"))
        .filter_map(|record| record.response_body)
        .find(|body| !body.is_empty())
        .ok_or("the seeded container did not record its partition metadata")?;

    // Replay setup metadata so synthetic tokens never reach a backend.
    // Item reads still use the real backend and its configured credentials.
    let account = response(
        FaultOperationType::MetadataReadDatabaseAccount,
        StatusCode::Ok,
        br#"{"_self":"","id":"spec","_rid":"AAAAAA=="}"#.to_vec(),
    );
    let ranges = response(
        FaultOperationType::MetadataPartitionKeyRanges,
        StatusCode::Ok,
        ranges.to_vec(),
    );
    let unchanged = response(
        FaultOperationType::MetadataPartitionKeyRanges,
        StatusCode::NotModified,
        Vec::new(),
    );
    let credential: Arc<dyn TokenCredential> = credential;
    Ok(ClientOptions {
        credential: Some(CosmosCredential::TokenCredential(credential)),
        label: Some(label),
        faults: vec![
            Arc::new(account.build()),
            Arc::new(ranges.with_hit_limit(1).build()),
            Arc::new(unchanged.build()),
        ],
        ..Default::default()
    })
}

fn response(
    operation: FaultOperationType,
    status: StatusCode,
    body: Vec<u8>,
) -> FaultInjectionRuleBuilder {
    let response = CustomResponseBuilder::new(status)
        .with_header("etag", "\"spec-ranges\"")
        .with_body(body)
        .build();
    FaultInjectionRuleBuilder::new(
        format!("credential-{operation}-{status}"),
        FaultInjectionResultBuilder::new()
            .with_custom_response(response)
            .build(),
    )
    .with_condition(
        FaultInjectionConditionBuilder::new()
            .with_operation_type(operation)
            .build(),
    )
}

fn assert_credential_failure(error: &(dyn Error + 'static)) {
    let mut source = Some(error);
    while let Some(error) = source {
        if error.is::<CredentialFailure>() {
            return;
        }
        source = error.source();
    }
    panic!("expected CredentialFailure in the error source chain: {error}");
}

#[derive(Debug)]
struct CredentialFailure;

impl std::fmt::Display for CredentialFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("spec credential is disabled")
    }
}

impl Error for CredentialFailure {}

#[derive(Debug, Default)]
struct ControlledCredential {
    failed: AtomicBool,
}

#[async_trait]
impl TokenCredential for ControlledCredential {
    async fn get_token(
        &self,
        _scopes: &[&str],
        _options: Option<TokenRequestOptions<'_>>,
    ) -> azure_core::Result<AccessToken> {
        if self.failed.load(Ordering::SeqCst) {
            return Err(azure_core::Error::new(
                azure_core::error::ErrorKind::Credential,
                CredentialFailure,
            ));
        }
        Ok(AccessToken::new(
            "spec-token",
            azure_core::time::OffsetDateTime::now_utc() + azure_core::time::Duration::hours(1),
        ))
    }
}
