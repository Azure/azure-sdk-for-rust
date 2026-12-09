// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use cosspec::{spec_test, testdata::Item, CredentialFailure, HttpTap, SharedContainer, SpecResult};
use std::error::Error;

/// A client's credential failure does not affect another client sharing its
/// runtime and cached container metadata.
#[spec_test]
#[requires(CredentialIsolation)]
pub async fn credentials_are_not_shared(
    #[profile(basic_items)] container: SharedContainer,
    tap: HttpTap,
) -> SpecResult {
    let [first, second] = container.authentication_clients().await?;
    let expected = container.dataset().get("item-07");
    first.fail_credential();
    tap.clear();

    let response = second
        .client()
        .read_item(expected.partition_key(), &expected.id, None)
        .await?;

    assert_eq!(response.into_model::<Item>()?, expected);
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
#[requires(CredentialIsolation)]
pub async fn credential_failure_cannot_use_another_client(
    #[profile(basic_items)] container: SharedContainer,
    tap: HttpTap,
) -> SpecResult {
    let [first, second] = container.authentication_clients().await?;
    let expected = container.dataset().get("item-07");
    second.fail_credential();
    tap.clear();

    let error = second
        .client()
        .read_item(expected.partition_key(), &expected.id, None)
        .await
        .expect_err("the requesting client's credential must fail");

    let mut source: Option<&(dyn Error + 'static)> = Some(&error);
    while let Some(error) = source {
        if error.is::<CredentialFailure>() {
            break;
        }
        source = error.source();
    }
    assert!(source.is_some(), "{error}");
    assert!(tap.operation("ReadItem").is_empty());
    let response = first
        .client()
        .read_item(expected.partition_key(), &expected.id, None)
        .await?;
    assert_eq!(response.into_model::<Item>()?, expected);
    Ok(())
}
