// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md

use azure_data_cosmos::{ContainerClient, CosmosClient, DatabaseClient, Result};
use azure_data_cosmos_driver::{
    change_feed::ChangeFeedLeaseStore,
    in_memory_emulator::{
        ConsistencyLevel, InMemoryEmulatorHttpClient, VirtualAccountConfig, VirtualRegion,
    },
    models::AccountReference,
    options::DriverOptions,
};
use std::sync::Arc;

// Only source-client resolution uses this fixture; the lease provider is scripted.
pub async fn source(provider: Option<Arc<dyn ChangeFeedLeaseStore>>) -> Result<ContainerClient> {
    let endpoint = "https://store-composition.documents.azure.com";
    let config = VirtualAccountConfig::new(vec![VirtualRegion::new("East US", endpoint.parse()?)])?
        .with_account_id("store-composition")
        .with_consistency(ConsistencyLevel::Strong);
    let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
    let store = emulator.store();
    store.create_database("cfp");
    store.create_container(
        "cfp",
        "source",
        serde_json::from_value(serde_json::json!({
            "paths": ["/id"],
            "kind": "Hash",
            "version": 2
        }))?,
    );
    let mut options = DriverOptions::builder(AccountReference::with_account_key(
        endpoint.parse()?,
        "dGVzdGtleQ==",
    ));
    if let Some(provider) = provider {
        options = options.with_change_feed_lease_store(provider);
    }
    let driver = emulator
        .runtime_builder()
        .build()
        .await?
        .create_driver(options.build())
        .await?;
    let client = CosmosClient::from(driver);
    client
        .database_client("cfp")
        .container_client("source", None)
        .await
}

pub async fn database_and_source() -> Result<(DatabaseClient, ContainerClient)> {
    let endpoint = "https://store-composition.documents.azure.com";
    let config = VirtualAccountConfig::new(vec![VirtualRegion::new("East US", endpoint.parse()?)])?
        .with_account_id("store-composition")
        .with_consistency(ConsistencyLevel::Strong);
    let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
    let store = emulator.store();
    store.create_database("cfp");
    store.create_container(
        "cfp",
        "source",
        serde_json::from_value(serde_json::json!({
            "paths": ["/id"],
            "kind": "Hash",
            "version": 2
        }))?,
    );
    let options = DriverOptions::builder(AccountReference::with_account_key(
        endpoint.parse()?,
        "dGVzdGtleQ==",
    ));
    let driver = emulator
        .runtime_builder()
        .build()
        .await?
        .create_driver(options.build())
        .await?;
    let client = CosmosClient::from(driver);
    let database = client.database_client("cfp");
    let source = database.container_client("source", None).await?;
    Ok((database, source))
}
