// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Read-only change feed processor lag estimator.

use std::sync::Arc;

use azure_core::http::StatusCode;
use azure_data_cosmos_driver::change_feed::{
    processor::{ChangeFeedEstimator as DriverChangeFeedEstimator, ChangeFeedProcessorState},
    ChangeFeedLeaseStoreTarget, CosmosLeaseStore,
};

use crate::{
    clients::ContainerClient,
    options::{ChangeFeedMode, LeaseStoreOptions},
    CosmosError, CosmosStatus,
};

/// Estimates pending work for an existing change feed processor workload without acquiring
/// leases or mutating persisted progress.
///
/// Reuses the same [`LeaseStoreOptions`] (`CosmosDb` or `DriverConfigured`) and workload identity
/// as [`ChangeFeedProcessorBuilder`](crate::feed::ChangeFeedProcessorBuilder).
///
/// # Examples
///
/// ```rust no_run
/// use azure_data_cosmos::{
///     clients::ContainerClient,
///     feed::ChangeFeedEstimator,
///     options::{ChangeFeedMode, LeaseStoreOptions},
/// };
///
/// async fn check_lag(
///     monitored_container: ContainerClient,
///     lease_container: ContainerClient,
/// ) -> azure_data_cosmos::Result<u64> {
///     let estimator = ChangeFeedEstimator::new(
///         ChangeFeedMode::LatestVersion,
///         monitored_container,
///         LeaseStoreOptions::CosmosDb { lease_container },
///         "orders-processor",
///     )?;
///     estimator.estimated_lag().await
/// }
/// ```
pub struct ChangeFeedEstimator {
    driver_estimator: DriverChangeFeedEstimator,
}

impl std::fmt::Debug for ChangeFeedEstimator {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChangeFeedEstimator")
            .finish_non_exhaustive()
    }
}

impl ChangeFeedEstimator {
    /// Creates a read-only estimator for `workload_name` without performing network I/O.
    ///
    /// # Errors
    ///
    /// Returns status 400 if `workload_name` is blank or if [`LeaseStoreOptions::DriverConfigured`]
    /// is selected without a lease store registered on the monitored container's driver.
    pub fn new(
        change_feed_mode: ChangeFeedMode,
        monitored_container: ContainerClient,
        lease_store: LeaseStoreOptions,
        workload_name: impl Into<String>,
    ) -> crate::Result<Self> {
        let (source_driver, source_container) = monitored_container.change_feed_source();
        let lease_store_target = match lease_store {
            LeaseStoreOptions::CosmosDb { lease_container } => {
                let (lease_driver, lease_ref) = lease_container.change_feed_source();
                ChangeFeedLeaseStoreTarget::Cosmos(Arc::new(CosmosLeaseStore::new(
                    lease_driver,
                    lease_ref,
                )))
            }
            LeaseStoreOptions::DriverConfigured => {
                let store = source_driver
                    .options()
                    .change_feed_lease_store()
                    .cloned()
                    .ok_or_else(|| {
                        CosmosError::builder()
                            .with_status(CosmosStatus::new(StatusCode::BadRequest))
                            .with_message(
                                "DriverConfigured requires a lease store in the source driver's configuration",
                            )
                            .build()
                    })?;
                ChangeFeedLeaseStoreTarget::Custom(store)
            }
        };
        let driver_estimator = DriverChangeFeedEstimator::new(
            source_driver,
            source_container,
            lease_store_target,
            workload_name,
            change_feed_mode.to_driver(),
        )?;
        Ok(Self { driver_estimator })
    }

    /// Returns the estimated pending change count and recorded owner for every persisted lease.
    ///
    /// Returns an empty vector if the workload has not yet initialized leases. Uncheckpointed
    /// leases and dormant split leases report sentinel lag `1`.
    ///
    /// # Errors
    ///
    /// Returns container resolution, lease-store validation/listing, or source read errors.
    pub async fn current_state(&self) -> crate::Result<Vec<ChangeFeedProcessorState>> {
        self.driver_estimator.current_state().await
    }

    /// Returns the total estimated pending changes summed across all persisted leases.
    ///
    /// Returns `0` when no leases exist yet.
    ///
    /// # Errors
    ///
    /// Returns container resolution, lease-store validation/listing, or source read errors.
    pub async fn estimated_lag(&self) -> crate::Result<u64> {
        self.driver_estimator.estimated_lag().await
    }
}
