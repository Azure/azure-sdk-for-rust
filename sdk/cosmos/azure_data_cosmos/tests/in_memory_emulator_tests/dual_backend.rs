// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Dual-backend test infrastructure that runs the same Cosmos DB operations
//! against both a real account and the in-memory emulator, then compares
//! responses.
//!
//! # Configuration
//!
//! The real account backend is configured via the `AZURE_COSMOS_CONNECTION_STRING`
//! environment variable. When the variable is unset (and `AZURE_COSMOS_TEST_MODE`
//! is not `required`), only the emulator leg runs and comparison is skipped.
//!
//! Set `AZURE_COSMOS_TEST_MODE=required` to fail when the connection string is
//! missing, or `skipped` to disable the real-account leg entirely.

use azure_core::http::{StatusCode, Url};
use azure_data_cosmos_driver::{
    driver::CosmosDriverRuntime,
    error::status_codes::substatus::{COLLECTION_CREATE_IN_PROGRESS, OWNER_RESOURCE_NOT_FOUND},
    in_memory_emulator::{
        ConsistencyLevel, InMemoryEmulatorHttpClient, VirtualAccountConfig, VirtualRegion,
    },
    models::{
        AccountReference, ConnectionString, ContainerReference, CosmosOperation, CosmosResponse,
        DatabaseReference, ItemReference,
    },
    options::{
        AvailabilityStrategy, DriverOptions, ExcludedRegions, OperationOptions,
        OperationOptionsBuilder, ReadConsistencyStrategy,
    },
    CosmosDriver,
};
use std::{error::Error, sync::Arc, time::Duration};
use tokio::time::{timeout_at, Instant};
use uuid::Uuid;

use super::read_retry::{connection_failure, retry_read};
use super::validation::{
    compare_responses, BodyValidationSpec, HeaderValidationSpec, ResponseSnapshot,
};

/// Environment variable for the real-account connection string.
const CONNECTION_STRING_ENV_VAR: &str = "AZURE_COSMOS_CONNECTION_STRING";
const AUTH_MODE_ENV_VAR: &str = "AZURE_COSMOS_AUTH_MODE";

/// Environment variable controlling test mode.
const TEST_MODE_ENV_VAR: &str = "AZURE_COSMOS_TEST_MODE";

/// Gateway URL used by the in-memory emulator.
const EMULATOR_GATEWAY_URL: &str = "https://eastus.emulator.local";

/// Holds drivers for both backends (emulator is always present, real is optional).
pub struct DualBackend {
    /// Driver wired to the in-memory emulator.
    pub emulator_driver: Arc<CosmosDriver>,
    /// Emulator store for pre-provisioning resources.
    pub emulator_store: Arc<azure_data_cosmos_driver::in_memory_emulator::EmulatorStore>,
    /// Emulator account reference for operation construction.
    pub emulator_account: AccountReference,

    /// Driver wired to a real Cosmos DB account (if configured).
    pub real_driver: Option<Arc<CosmosDriver>>,
    /// Real account reference (if configured).
    pub real_account: Option<AccountReference>,

    /// Unique run ID to isolate resources across test runs.
    pub run_id: String,
}

impl DualBackend {
    /// Sets up both backends.
    ///
    /// The emulator is always created. The real backend is created only when
    /// the environment is configured (see module-level docs).
    pub async fn setup() -> Result<Self, Box<dyn Error>> {
        super::init_test_tracing();

        let run_id = Uuid::new_v4().to_string()[..8].to_string();

        let (real_driver, real_account, continuous_backup) = match resolve_real_account().await? {
            Some((driver, account)) => {
                let continuous = driver
                    .cached_continuous_backup_enabled_for_testing()
                    .await
                    .ok_or("Missing account discovery metadata for backup-mode parity")?;
                (Some(driver), Some(account), continuous)
            }
            None => {
                println!("  [dual-backend] Real account not configured — emulator-only mode");
                (None, None, false)
            }
        };

        // ── Emulator ─────────────────────────────────────────────
        let config = VirtualAccountConfig::new(vec![VirtualRegion::new(
            "East US",
            Url::parse(EMULATOR_GATEWAY_URL).unwrap(),
        )])
        .unwrap()
        .with_consistency(ConsistencyLevel::Session)
        .with_continuous_backup(continuous_backup);

        let emulator = Arc::new(InMemoryEmulatorHttpClient::new(config));
        let emulator_store = emulator.store();
        let emulator_runtime = emulator.runtime_builder().build().await?;

        let emulator_account = AccountReference::with_account_key(
            Url::parse(EMULATOR_GATEWAY_URL).unwrap(),
            "dGVzdGtleQ==",
        );
        let emulator_driver = emulator_runtime
            .create_driver(DriverOptions::builder(emulator_account.clone()).build())
            .await?;

        Ok(Self {
            emulator_driver,
            emulator_store,
            emulator_account,
            real_driver,
            real_account,
            run_id,
        })
    }

    /// Returns `true` when a real Cosmos DB account is available for comparison.
    pub fn has_real_backend(&self) -> bool {
        self.real_driver.is_some()
    }

    /// Generates a unique database name scoped to this run.
    pub fn unique_db_name(&self) -> String {
        format!("dual-test-{}", self.run_id)
    }

    /// Pre-provisions a database and container in the emulator store. Defaults to
    /// V2 `Hash`; use [`Self::provision_emulator_v1`] for V1 coverage.
    pub fn provision_emulator(&self, db: &str, container: &str, pk_path: &str) {
        self.provision_emulator_with_version(db, container, pk_path, 2);
    }

    /// Pre-provisions a V1 `Hash` container in the emulator store.
    pub fn provision_emulator_v1(&self, db: &str, container: &str, pk_path: &str) {
        self.provision_emulator_with_version(db, container, pk_path, 1);
    }

    fn provision_emulator_with_version(
        &self,
        db: &str,
        container: &str,
        pk_path: &str,
        pk_version: u32,
    ) {
        self.emulator_store.create_database(db);
        self.emulator_store.create_container(
            db,
            container,
            serde_json::from_value(serde_json::json!({
                "paths": [pk_path],
                "kind": "Hash",
                "version": pk_version,
            }))
            .unwrap(),
        );
    }

    /// Creates a database on the real account via the driver.
    ///
    /// Tolerates a 409 Conflict from the create itself: `create_database` is
    /// not idempotent, but a client-side timeout (e.g. `TransportGenerated503`
    /// after the request timeout elapses) doesn't mean the server never
    /// processed the request — a retry can legitimately observe the database
    /// already exists. Treating that as success avoids spurious test failures
    /// from slow/flaky network conditions against the real account.
    pub async fn create_real_database(&self, db_name: &str) -> Result<(), Box<dyn Error>> {
        if let (Some(driver), Some(account)) = (&self.real_driver, &self.real_account) {
            let body = serde_json::to_vec(&serde_json::json!({"id": db_name}))?;
            let op = CosmosOperation::create_database(account.clone()).with_body(body);
            let result = driver
                .execute_singleton_operation(op, OperationOptions::default())
                .await;
            let result = match result {
                Err(error) if error.status().status_code() == StatusCode::Conflict => return Ok(()),
                other => other?,
            };
            assert!(
                result.status().is_success(),
                "Failed to create real database '{}': {}",
                db_name,
                result.status(),
            );
        }
        Ok(())
    }

    /// Creates a container on the real account via the driver. Defaults to V2
    /// `Hash` partition key.
    pub async fn create_real_container(
        &self,
        db_name: &str,
        container_name: &str,
        pk_path: &str,
    ) -> Result<(), Box<dyn Error>> {
        self.create_real_container_with_version(db_name, container_name, pk_path, 2)
            .await
    }

    /// Creates a V1 `Hash` container on the real account via the driver.
    pub async fn create_real_container_v1(
        &self,
        db_name: &str,
        container_name: &str,
        pk_path: &str,
    ) -> Result<(), Box<dyn Error>> {
        self.create_real_container_with_version(db_name, container_name, pk_path, 1)
            .await
    }

    async fn create_real_container_with_version(
        &self,
        db_name: &str,
        container_name: &str,
        pk_path: &str,
        pk_version: u32,
    ) -> Result<(), Box<dyn Error>> {
        if let (Some(driver), Some(account)) = (&self.real_driver, &self.real_account) {
            let db_ref = DatabaseReference::from_name(account.clone(), db_name.to_string());
            let body = serde_json::to_vec(&serde_json::json!({
                "id": container_name,
                "partitionKey": {"paths": [pk_path], "kind": "Hash", "version": pk_version},
            }))?;
            let op = CosmosOperation::create_container(db_ref).with_body(body);
            let result = driver
                .execute_singleton_operation(op, OperationOptions::default())
                .await;
            // See `create_real_database` for why a 409 Conflict here is
            // tolerated rather than propagated: a client-side timeout on the
            // initial create attempt doesn't preclude the server having
            // already processed it.
            let result = match result {
                Err(error) if error.status().status_code() == StatusCode::Conflict => return Ok(()),
                other => other?,
            };
            assert!(
                result.status().is_success(),
                "Failed to create real container '{}/{}': {}",
                db_name,
                container_name,
                result.status(),
            );
        }
        Ok(())
    }

    /// Deletes a database on the real account (best-effort cleanup).
    pub async fn cleanup_real_database(&self, db_name: &str) {
        if let (Some(driver), Some(account)) = (&self.real_driver, &self.real_account) {
            let db_ref = DatabaseReference::from_name(account.clone(), db_name.to_string());
            let _ = driver
                .execute_singleton_operation(
                    CosmosOperation::delete_database(db_ref),
                    OperationOptions::default(),
                )
                .await;
        }
    }

    /// Proves that each advertised read region can serve the seed without failover.
    pub async fn wait_for_sentinel_readable_from_all_regions(
        driver: &CosmosDriver,
        item: ItemReference,
    ) -> Result<(), Box<dyn Error>> {
        let (_, regions) = driver
            .cached_account_regions_for_testing()
            .await
            .filter(|(_, readable)| !readable.is_empty())
            .ok_or("missing readable regions for sentinel probe")?;
        let deadline = Instant::now() + super::setup_timeout();
        for region in &regions {
            let excluded: ExcludedRegions =
                regions.iter().filter(|r| *r != region).cloned().collect();
            let opts = OperationOptionsBuilder::new()
                .with_excluded_regions(excluded)
                .with_read_consistency_strategy(ReadConsistencyStrategy::Eventual)
                .with_max_failover_retry_count(0)
                .with_max_session_retry_count(0)
                .with_availability_strategy(AvailabilityStrategy::Disabled)
                .build();
            let mut backoff = Duration::from_millis(250);
            loop {
                let probe = driver.execute_singleton_operation(
                    CosmosOperation::read_item(item.clone()),
                    opts.clone(),
                );
                match timeout_at(deadline, probe)
                    .await
                    .map_err(|_| format!("sentinel probe timed out in {region}"))?
                {
                    Ok(response) => {
                        let served = response.serving_region();
                        if response.status().status_code() != StatusCode::Ok
                            || served.as_ref() != Some(region)
                        {
                            return Err(format!(
                                "sentinel probe for {region} returned {} from {served:?}",
                                response.status()
                            )
                            .into());
                        }
                        break;
                    }
                    Err(e) => {
                        let status = e.status();
                        let propagating = status.is_not_found()
                            || (status.status_code() == StatusCode::NotFound
                                && matches!(
                                    status.sub_status(),
                                    Some(COLLECTION_CREATE_IN_PROGRESS | OWNER_RESOURCE_NOT_FOUND)
                                ))
                            || (status.status_code() == StatusCode::Unauthorized
                                && e.to_string().contains(
                                    "The MAC signature found in the HTTP request is not the same as the computed signature",
                                ));
                        if !(propagating || connection_failure(&e))
                            || Instant::now() + backoff >= deadline
                        {
                            return Err(e.into());
                        }
                    }
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
        }
        Ok(())
    }

    /// Executes an operation against both backends and compares results.
    ///
    /// `build_op` receives an `AccountReference` and a `ContainerReference` and
    /// must return a `(CosmosOperation, OperationOptions)` pair. It is called
    /// twice: once for the emulator, once for the real account.
    ///
    /// Returns `(emulator_response, Option<real_response>)`.
    pub async fn execute_and_compare<F>(
        &self,
        emulator_container: &ContainerReference,
        real_container: Option<&ContainerReference>,
        build_op: F,
        header_spec: &HeaderValidationSpec,
        body_spec: BodyValidationSpec,
    ) -> Result<(CosmosResponse, Option<CosmosResponse>), Box<dyn Error>>
    where
        F: Fn(&ContainerReference) -> (CosmosOperation, OperationOptions),
    {
        // Run against emulator
        let (emu_op, emu_opts) = build_op(emulator_container);
        let emu_response = self
            .emulator_driver
            .execute_singleton_operation(emu_op, emu_opts)
            .await?;

        // Run against real account (if available)
        let real_response =
            if let (Some(driver), Some(real_ctr)) = (&self.real_driver, real_container) {
                let (real_op, real_opts) = build_op(real_ctr);
                let resp = driver
                    .execute_singleton_operation(real_op, real_opts)
                    .await?;
                Some(resp)
            } else {
                None
            };

        // Compare when both are available
        if let Some(ref real_resp) = real_response {
            let real_snap = ResponseSnapshot::capture(real_resp, "real");
            let emu_snap = ResponseSnapshot::capture(&emu_response, "emulator");
            compare_responses(&real_snap, &emu_snap, header_spec, body_spec);
        }

        Ok((emu_response, real_response))
    }

    /// Convenience: execute an operation built from `AccountReference` (for
    /// account-level operations like create-database).
    pub async fn execute_account_op_and_compare<F>(
        &self,
        build_op: F,
        header_spec: &HeaderValidationSpec,
        body_spec: BodyValidationSpec,
    ) -> Result<(CosmosResponse, Option<CosmosResponse>), Box<dyn Error>>
    where
        F: Fn(&AccountReference) -> (CosmosOperation, OperationOptions),
    {
        let (emu_op, emu_opts) = build_op(&self.emulator_account);
        let emu_response = self
            .emulator_driver
            .execute_singleton_operation(emu_op, emu_opts)
            .await?;

        let real_response =
            if let (Some(driver), Some(account)) = (&self.real_driver, &self.real_account) {
                let (real_op, real_opts) = build_op(account);
                let resp = driver
                    .execute_singleton_operation(real_op, real_opts)
                    .await?;
                Some(resp)
            } else {
                None
            };

        if let Some(ref real_resp) = real_response {
            let real_snap = ResponseSnapshot::capture(real_resp, "real");
            let emu_snap = ResponseSnapshot::capture(&emu_response, "emulator");
            compare_responses(&real_snap, &emu_snap, header_spec, body_spec);
        }

        Ok((emu_response, real_response))
    }
}

/// Tries to connect to a real Cosmos DB account from environment variables.
///
/// Returns `Ok(None)` when the env var is unset and mode is not `required`.
async fn resolve_real_account(
) -> Result<Option<(Arc<CosmosDriver>, AccountReference)>, Box<dyn Error>> {
    if std::env::var(AUTH_MODE_ENV_VAR).is_ok_and(|value| value.eq_ignore_ascii_case("aad")) {
        return Ok(None);
    }

    let mode = std::env::var(TEST_MODE_ENV_VAR)
        .unwrap_or_default()
        .to_lowercase();

    if mode == "skipped" {
        return Ok(None);
    }

    let conn_str_raw = match std::env::var(CONNECTION_STRING_ENV_VAR) {
        Ok(val) if !val.is_empty() => val,
        _ => {
            if mode == "required" {
                panic!(
                    "{} is not set but test mode is 'required'",
                    CONNECTION_STRING_ENV_VAR
                );
            }
            return Ok(None);
        }
    };

    // The CI test-setup script sets the value to "emulator" as a sentinel
    // when the Docker Cosmos DB Emulator is running. That is not a real
    // connection string — treat it as "not configured" for dual-backend.
    if conn_str_raw.eq_ignore_ascii_case("emulator") {
        return Ok(None);
    }

    let conn_str: ConnectionString = conn_str_raw.parse()?;
    let endpoint: Url = conn_str.account_endpoint().parse()?;
    let key = conn_str.account_key().secret().to_string();
    let account = AccountReference::with_account_key(endpoint, key);

    let pool = super::external_connection_pool(conn_str.account_endpoint())?;

    let runtime = CosmosDriverRuntime::builder()
        .with_connection_pool(pool)
        .build()
        .await?;

    let driver = discover_account(&runtime, &account).await?;
    Ok(Some((driver, account)))
}

async fn discover_account(
    runtime: &Arc<CosmosDriverRuntime>,
    account: &AccountReference,
) -> azure_data_cosmos_driver::error::Result<Arc<CosmosDriver>> {
    retry_read(async || {
        runtime
            .create_driver(DriverOptions::builder(account.clone()).build())
            .await
    })
    .await
}

#[cfg(all(test, feature = "fault_injection"))]
mod tests {
    use super::super::read_retry::outage::{connection_fault, recover};
    use super::{
        discover_account, AccountReference, CosmosOperation, DualBackend,
        InMemoryEmulatorHttpClient, ItemReference, OperationOptions, StatusCode,
        VirtualAccountConfig, VirtualRegion, COLLECTION_CREATE_IN_PROGRESS,
        OWNER_RESOURCE_NOT_FOUND,
    };
    use azure_data_cosmos_driver::{
        fault_injection::{
            CustomResponseBuilder, FaultInjectionConditionBuilder, FaultInjectionResultBuilder,
            FaultInjectionRuleBuilder, FaultOperationType,
        },
        models::PartitionKey,
        options::Region,
    };
    use std::{error::Error, sync::Arc, time::Duration};
    use tokio::time::Instant;

    #[tokio::test(start_paused = true)]
    async fn sentinel_waits_for_advertised_satellite_after_account_recovery(
    ) -> Result<(), Box<dyn Error>> {
        let east = "https://eastus2.emulator.local";
        let emulator = Arc::new(InMemoryEmulatorHttpClient::new(VirtualAccountConfig::new(
            vec![
                VirtualRegion::new("East US 2", east.parse()?),
                VirtualRegion::new("West US 3", "https://westus3.emulator.local".parse()?),
            ],
        )?));
        emulator.store().create_database("db");
        emulator
            .store()
            .create_container("db", "coll", "/pk".into());
        let account_fault = connection_fault(FaultOperationType::MetadataReadDatabaseAccount);
        let read_fault = |id, region, response: CustomResponseBuilder| {
            Arc::new(
                FaultInjectionRuleBuilder::new(
                    id,
                    FaultInjectionResultBuilder::new()
                        .with_custom_response(response.build())
                        .build(),
                )
                .with_condition(
                    FaultInjectionConditionBuilder::new()
                        .with_operation_type(FaultOperationType::ReadItem)
                        .with_region(region)
                        .build(),
                )
                .with_hit_limit(1)
                .build(),
            )
        };
        let owner = read_fault(
            "east-owner",
            Region::EAST_US_2,
            CustomResponseBuilder::new(StatusCode::NotFound)
                .with_sub_status(OWNER_RESOURCE_NOT_FOUND.value()),
        );
        let satellite = read_fault(
            "west-provisioning",
            Region::WEST_US_3,
            CustomResponseBuilder::new(StatusCode::NotFound)
                .with_sub_status(COLLECTION_CREATE_IN_PROGRESS.value()),
        );
        let mismatch = read_fault(
            "west-mac-mismatch",
            Region::WEST_US_3,
            CustomResponseBuilder::new(StatusCode::Unauthorized).with_body(
                r#"{"message":"The MAC signature found in the HTTP request is not the same as the computed signature."}"#,
            ),
        );
        mismatch.disable();
        let unauthorized = read_fault(
            "west-unauthorized",
            Region::WEST_US_3,
            CustomResponseBuilder::new(StatusCode::Unauthorized)
                .with_body(r#"{"message":"Missing MAC signature"}"#),
        );
        unauthorized.disable();
        let runtime = emulator
            .runtime_builder_with_fault_rules(vec![
                account_fault.clone(),
                owner.clone(),
                satellite.clone(),
                mismatch.clone(),
                unauthorized.clone(),
            ])
            .build()
            .await?;
        let account = AccountReference::with_account_key(east.parse()?, "dGVzdGtleQ==");
        let driver = recover(&account_fault, discover_account(&runtime, &account)).await?;
        let container = driver
            .resolve_container("db", "coll", OperationOptions::default())
            .await?;
        let seed = ItemReference::from_name(&container, PartitionKey::from("pk1"), "seed");
        driver
            .execute_singleton_operation(
                CosmosOperation::create_item(seed.clone())
                    .with_body(br#"{"pk":"pk1","id":"seed"}"#.to_vec()),
                OperationOptions::default(),
            )
            .await?;
        let started = Instant::now();
        DualBackend::wait_for_sentinel_readable_from_all_regions(&driver, seed.clone()).await?;
        assert_eq!(owner.hit_count(), 1);
        assert_eq!(satellite.hit_count(), 1);
        assert!(started.elapsed() >= Duration::from_millis(500));

        mismatch.enable();
        let started = Instant::now();
        DualBackend::wait_for_sentinel_readable_from_all_regions(&driver, seed.clone()).await?;
        assert_eq!(mismatch.hit_count(), 1);
        assert!(started.elapsed() >= Duration::from_millis(250));

        unauthorized.enable();
        let error = DualBackend::wait_for_sentinel_readable_from_all_regions(&driver, seed)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Missing MAC signature"));
        Ok(())
    }
}
