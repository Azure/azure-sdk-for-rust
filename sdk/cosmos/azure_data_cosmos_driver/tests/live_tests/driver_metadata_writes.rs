// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Live tests for metadata writes issued directly through the driver.
//!
//! The driver defaults to `ContentResponseOnWrite::Disabled`. It must not turn
//! that into `Prefer: return=minimal` for metadata writes: the service fails
//! container replace with 500 and offer replace with 404 when the header is
//! present. These tests disable content responses explicitly and assert that
//! the metadata writes still succeed.

use crate::framework::DriverTestClient;
use azure_core::http::StatusCode;
use azure_data_cosmos_driver::{
    models::CosmosOperation,
    options::{ContentResponseOnWrite, OperationOptions},
};
use serde_json::{json, Value};
use std::error::Error;

fn content_response_disabled() -> OperationOptions {
    let mut options = OperationOptions::default();
    options.content_response_on_write = Some(ContentResponseOnWrite::Disabled);
    options
}

#[tokio::test]
#[cfg_attr(not(test_category = "live"), ignore = "requires test_category 'live'")]
pub async fn metadata_writes_succeed_with_content_response_disabled() -> Result<(), Box<dyn Error>>
{
    Box::pin(DriverTestClient::run_with_unique_db(
        async |context, database| {
            if context.uses_resource_manager() {
                println!("Skipping test: data-plane metadata writes require key auth");
                return Ok(());
            }

            let container_name = context.unique_container_name();
            let container = context
                .create_container(&database, &container_name, "/pk")
                .await?;

            // Replace container.
            let replacement = json!({
                "id": container_name,
                "partitionKey": { "paths": ["/pk"], "kind": "Hash", "version": 2 },
                "defaultTtl": 3600,
            });
            let replaced = context
                .execute_singleton_operation(
                    CosmosOperation::replace_container(container.clone())
                        .with_body(serde_json::to_vec(&replacement)?),
                    content_response_disabled(),
                )
                .await?;
            assert_eq!(replaced.status().status_code(), StatusCode::Ok);

            let read: Value = context
                .execute_singleton_operation(
                    CosmosOperation::read_container(container.clone()),
                    OperationOptions::default(),
                )
                .await?
                .into_body()
                .into_single()?;
            assert_eq!(read["defaultTtl"], 3600);

            // Replace the container's dedicated throughput offer.
            let query = json!({
                "query": "SELECT * FROM c WHERE c.offerResourceId = @rid",
                "parameters": [{ "name": "@rid", "value": container.rid() }],
            });
            let feed: Value = context
                .execute_operation(
                    CosmosOperation::query_offers(container.account().clone())
                        .with_body(serde_json::to_vec(&query)?),
                    OperationOptions::default(),
                )
                .await?
                .ok_or("offer query returned no response")?
                .into_body()
                .into_single()?;
            let mut offer = feed["Offers"]
                .as_array()
                .and_then(|offers| offers.first())
                .cloned()
                .ok_or("container has no dedicated throughput offer")?;
            let offer_id = offer["id"].as_str().ok_or("offer has no id")?.to_owned();
            let throughput = offer["content"]["offerThroughput"]
                .as_u64()
                .ok_or("offer is not manual throughput")?;
            let new_throughput = throughput + 100;
            offer["content"]["offerThroughput"] = json!(new_throughput);

            let replaced_offer = context
                .execute_singleton_operation(
                    CosmosOperation::replace_offer(container.account().clone(), offer_id.clone())
                        .with_body(serde_json::to_vec(&offer)?),
                    content_response_disabled(),
                )
                .await?;
            assert_eq!(replaced_offer.status().status_code(), StatusCode::Ok);

            let read_offer: Value = context
                .execute_singleton_operation(
                    CosmosOperation::read_offer(container.account().clone(), offer_id),
                    OperationOptions::default(),
                )
                .await?
                .into_body()
                .into_single()?;
            assert_eq!(read_offer["content"]["offerThroughput"], new_throughput);

            // Delete container.
            let deleted = context
                .execute_singleton_operation(
                    CosmosOperation::delete_container(container.clone()),
                    content_response_disabled(),
                )
                .await?;
            assert_eq!(deleted.status().status_code(), StatusCode::NoContent);

            let error = context
                .execute_singleton_operation(
                    CosmosOperation::read_container(container),
                    OperationOptions::default(),
                )
                .await
                .expect_err("deleted container must not remain readable");
            let error = error
                .downcast_ref::<azure_data_cosmos_driver::error::CosmosError>()
                .ok_or("expected a CosmosError")?;
            assert_eq!(error.status().status_code(), StatusCode::NotFound);

            Ok(())
        },
    ))
    .await
}
