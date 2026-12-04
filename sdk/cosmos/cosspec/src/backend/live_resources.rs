// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Live fixture lifecycle and bounded propagation/topology barriers.

use super::{remote::EndpointAccount, BackendAccount, ClientOptions, SimpleSplitMerge};
use crate::{
    http_tap, pool,
    profiles::ContainerProfile,
    provision::{ControlPlaneProvisioner, Provisioner, RU_PER_PHYSICAL_PARTITION},
    testdata::{Dataset, Item},
    HttpTap, RegionMap, ServiceProfile, SpecResult,
};
use async_trait::async_trait;
use azure_data_cosmos::{
    models::ContainerProperties,
    options::{
        AvailabilityStrategy, ExcludedRegions, ItemReadOptions, OperationOptionsBuilder,
        QueryOptions, ReadFeedRangesOptions,
    },
    CosmosClient,
};
use azure_data_cosmos_test::resource_manager::{ResourceManager, ResourceThroughput};
use futures::TryStreamExt;
use std::{fmt, future::Future, time::Duration};

pub(super) struct LiveProvisioner {
    pub manager: Option<ResourceManager>,
    pub dedicated: bool,
}

impl fmt::Debug for LiveProvisioner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveProvisioner")
            .field("resource_manager", &self.manager.is_some())
            .finish()
    }
}

#[async_trait]
impl Provisioner for LiveProvisioner {
    async fn create_database(&self, client: &CosmosClient, database: &str) -> SpecResult {
        match &self.manager {
            Some(manager) => Ok(manager.create_database(database).await?),
            None => {
                ControlPlaneProvisioner
                    .create_database(client, database)
                    .await
            }
        }
    }

    async fn delete_database(&self, client: &CosmosClient, database: &str) -> SpecResult {
        match &self.manager {
            Some(manager) => Ok(manager.delete_database(database).await?),
            None => {
                ControlPlaneProvisioner
                    .delete_database(client, database)
                    .await
            }
        }
    }

    async fn list_databases(&self, client: &CosmosClient) -> SpecResult<Vec<String>> {
        match &self.manager {
            Some(manager) => Ok(manager.list_databases().await?),
            None => ControlPlaneProvisioner.list_databases(client).await,
        }
    }

    async fn create_container(
        &self,
        client: &CosmosClient,
        database: &str,
        container: &str,
        profile: &ContainerProfile,
    ) -> SpecResult {
        match &self.manager {
            Some(manager) => {
                let resource = serde_json::to_value(ContainerProperties::new(
                    container.to_owned(),
                    profile.partition_key_path.to_owned().into(),
                ))?;
                let throughput = if profile.physical_partitions > 1 {
                    Some(ResourceThroughput::Manual(
                        u64::from(profile.physical_partitions) * RU_PER_PHYSICAL_PARTITION,
                    ))
                } else if self.dedicated {
                    Some(ResourceThroughput::Manual(1000))
                } else {
                    None
                };
                manager
                    .create_or_update_container(database, container, &resource, throughput)
                    .await?;
            }
            None => {
                ControlPlaneProvisioner
                    .create_container(client, database, container, profile)
                    .await?
            }
        }
        propagation("container visibility", || async {
            pool::container_client(client, database, container).await?;
            Ok(())
        })
        .await
    }

    async fn delete_container(
        &self,
        client: &CosmosClient,
        database: &str,
        container: &str,
    ) -> SpecResult {
        match &self.manager {
            Some(manager) => Ok(manager.delete_container(database, container).await?),
            None => {
                ControlPlaneProvisioner
                    .delete_container(client, database, container)
                    .await
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct LiveAccount {
    pub remote: EndpointAccount,
    pub admin: CosmosClient,
    pub provisioner: LiveProvisioner,
    pub merge: bool,
    pub metadata: serde_json::Value,
}

#[async_trait]
impl BackendAccount for LiveAccount {
    fn profile(&self) -> ServiceProfile {
        self.remote.profile
    }
    fn endpoint(&self) -> String {
        self.remote.endpoint.clone()
    }
    fn regions(&self) -> &RegionMap {
        &self.remote.regions
    }
    fn provisioner(&self) -> &dyn Provisioner {
        &self.provisioner
    }
    async fn client(&self, options: ClientOptions) -> SpecResult<CosmosClient> {
        self.remote.client(options).await
    }
    fn simple_split_merge(&self) -> Option<Box<dyn SimpleSplitMerge + '_>> {
        self.merge
            .then(|| Box::new(LiveTopology(self)) as Box<dyn SimpleSplitMerge>)
    }

    async fn ready(
        &self,
        options: ClientOptions,
        database: &str,
        container: &str,
        dataset: &Dataset,
    ) -> SpecResult {
        for (_, region) in self.remote.regions.iter() {
            let tap = HttpTap::default();
            let mut observers = vec![tap.labeled_observer(crate::context::HARNESS_LABEL)];
            observers.extend(options.observer.iter().cloned());
            let client = self
                .remote
                .client(ClientOptions {
                    observer: Some(http_tap::fan_out(observers)),
                    faults: Vec::new(),
                })
                .await?;
            let excluded: ExcludedRegions = self
                .remote
                .regions
                .preferred()
                .into_iter()
                .filter(|candidate| candidate != region)
                .collect();
            let operation_options = OperationOptionsBuilder::new()
                .with_excluded_regions(excluded)
                .with_availability_strategy(AvailabilityStrategy::Disabled)
                .with_max_session_retry_count(0)
                .build();
            propagation("regional fixture readiness", || {
                let options =
                    ItemReadOptions::default().with_operation_options(operation_options.clone());
                let query_options =
                    QueryOptions::default().with_operation_options(operation_options.clone());
                let client = &client;
                async move {
                    let container = pool::container_client(client, database, container).await?;
                    if dataset.is_empty() {
                        let iterator = Box::pin(container.query_items::<serde_json::Value>(
                            "SELECT TOP 1 * FROM c",
                            azure_data_cosmos::FeedScope::full_container(),
                            Some(query_options),
                        ))
                        .await?;
                        let _: Vec<_> = Box::pin(iterator.try_collect()).await?;
                    } else {
                        for item in dataset.all() {
                            let response = Box::pin(container.read_item(
                                item.partition_key(),
                                &item.id,
                                Some(options.clone()),
                            ))
                            .await?;
                            if response.into_model::<Item>()? != item {
                                return Err(
                                    "regional fixture data differs from the seeded dataset".into(),
                                );
                            }
                        }
                    }
                    Ok(())
                }
            })
            .await?;
            let reads = tap.records();
            if !reads.iter().any(|record| {
                (dataset.is_empty() || record.is("ReadItem"))
                    && record.region.as_deref() == Some(region.as_str())
                    && record.status() == Some(200)
            }) {
                return Err(
                    "readiness did not observe a successful read in the requested region".into(),
                );
            }
            if self.remote.settings.gateway_v2 == Some(true)
                && !reads.iter().any(|record| {
                    record.transport_mode == Some("GatewayV2")
                        && record.status() == Some(200)
                        && record.region.as_deref() == Some(region.as_str())
                })
            {
                return Err("Gateway V2 fixture did not produce Gateway V2 traffic".into());
            }
        }
        Ok(())
    }
}

fn propagation_error(error: &crate::SpecError) -> bool {
    let Some(error) = error.downcast_ref::<azure_data_cosmos::CosmosError>() else {
        return false;
    };
    let status = error.status();
    match u16::from(status.status_code()) {
        404 => matches!(
            status.sub_status().map(|status| status.value()),
            None | Some(0 | 1002 | 1013)
        ),
        403 => status.sub_status().map(|status| status.value()) == Some(5302),
        401 => error.to_string().contains(
            "The MAC signature found in the HTTP request is not the same as the computed signature",
        ),
        _ => false,
    }
}

async fn propagation<F, Fut>(phase: &str, mut probe: F) -> SpecResult
where
    F: FnMut() -> Fut,
    Fut: Future<Output = SpecResult>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
    loop {
        match tokio::time::timeout_at(deadline, probe()).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(error)) if propagation_error(&error) => {
                tracing::info!(phase, "waiting for live fixture propagation");
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err(format!("{phase} timed out").into()),
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{phase} timed out waiting for propagation").into());
        }
        tokio::time::sleep_until(
            (tokio::time::Instant::now() + Duration::from_millis(500)).min(deadline),
        )
        .await;
    }
}

struct LiveTopology<'a>(&'a LiveAccount);

impl LiveTopology<'_> {
    async fn count(&self, database: &str, container: &str) -> SpecResult<usize> {
        let container = pool::container_client(&self.0.admin, database, container).await?;
        Ok(Box::pin(container.read_feed_ranges(Some(
            ReadFeedRangesOptions::default().with_force_refresh(true),
        )))
        .await?
        .len())
    }

    fn owned(database: &str, container: &str) -> SpecResult {
        if pool::created_at(database).is_none() || pool::created_at(container).is_none() {
            return Err(
                "live topology operations require harness-owned exclusive resources".into(),
            );
        }
        Ok(())
    }

    async fn wait(
        &self,
        database: &str,
        container: &str,
        expected: usize,
        timeout: Duration,
    ) -> SpecResult {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let count = tokio::time::timeout_at(deadline, self.count(database, container))
                .await
                .map_err(|_| "live topology polling timed out")??;
            if count == expected {
                return Ok(());
            }
            if count > 2 || tokio::time::Instant::now() >= deadline {
                return Err(
                    format!("live topology expected {expected} ranges, observed {count}").into(),
                );
            }
            tokio::time::sleep_until(
                (tokio::time::Instant::now() + Duration::from_secs(15)).min(deadline),
            )
            .await;
        }
    }
}

#[async_trait]
impl SimpleSplitMerge for LiveTopology<'_> {
    async fn simple_partition_split(&self, database: &str, container: &str) -> SpecResult {
        Self::owned(database, container)?;
        if self.count(database, container).await? != 1 {
            return Err("live split requires exactly one starting range".into());
        }
        self.0
            .provisioner
            .manager
            .as_ref()
            .ok_or("live split requires Resource Manager")?
            .replace_container_throughput(database, container, ResourceThroughput::Manual(13_000))
            .await?;
        self.wait(database, container, 2, Duration::from_secs(15 * 60))
            .await
    }

    async fn simple_partition_merge(&self, database: &str, container: &str) -> SpecResult {
        Self::owned(database, container)?;
        if self.count(database, container).await? != 2 {
            return Err("live merge requires exactly two starting ranges".into());
        }
        let manager = self
            .0
            .provisioner
            .manager
            .as_ref()
            .ok_or("live merge requires Resource Manager")?;
        manager
            .replace_container_throughput(database, container, ResourceThroughput::Manual(4000))
            .await?;
        manager.merge_partitions(database, container).await?;
        self.wait(database, container, 1, Duration::from_secs(60 * 60))
            .await
    }
}
