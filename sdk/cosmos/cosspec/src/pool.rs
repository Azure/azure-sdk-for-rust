// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Pooled resources: one account and one cell database per service profile per
//! run, plus the shared containers inside it.
//!
//! * The account is opened once per `(backend, service profile)` cell.
//! * The cell database holds every `SharedContainer` and every
//!   `ExclusiveContainer` of the cell. It is deleted when the process exits
//!   normally. Opening a cell sweeps cosspec databases older than 24 hours,
//!   recovering leftovers from interrupted runs or failed cleanup.
//! * With `--no-cleanup` ([`NO_CLEANUP_ARG`]), the run deletes nothing: not
//!   exclusive resources, not cell databases, and not old leftovers.
//! * Shared containers are created and seeded once per profile, then reused by
//!   every spec that asks for them.
//!
//! Pooled resources serve many trials, so they're set up outside every
//! trial's `tracing` span: their logs go to `run-logs.json`, not to whichever
//! trial needed them first.
//!
//! Every database and container the framework creates is named
//! `spec-<UUIDv7>`. The UUID's timestamp tells a sweep how old a leftover is,
//! without any other bookkeeping.

use crate::{
    backend::{Backend, BackendAccount, ClientOptions},
    profiles::ContainerProfile,
    testdata::Dataset,
    ServiceProfile, SpecResult,
};
use azure_data_cosmos::{ContainerClient, CosmosClient};
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::OnceCell;
use uuid::Uuid;

/// Prefix of every resource the framework creates.
pub(crate) const RESOURCE_PREFIX: &str = "spec-";

/// The command-line flag that keeps every resource the run creates.
pub const NO_CLEANUP_ARG: &str = "--no-cleanup";

/// Leftover databases older than this are deleted when a cell opens.
const SWEEP_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// A new resource name: `spec-<UUIDv7>`.
pub(crate) fn resource_name() -> String {
    format!("{RESOURCE_PREFIX}{}", Uuid::now_v7())
}

/// When a resource named by [`resource_name`] was created, from its UUIDv7.
///
/// Returns `None` for names the framework did not create.
pub(crate) fn created_at(name: &str) -> Option<SystemTime> {
    let uuid = Uuid::parse_str(name.strip_prefix(RESOURCE_PREFIX)?).ok()?;
    if uuid.get_version_num() != 7 {
        return None;
    }
    let (secs, nanos) = uuid.get_timestamp()?.to_unix();
    Some(UNIX_EPOCH + Duration::new(secs, nanos))
}

/// The pooled resources of one `(backend, service profile)` pair.
#[derive(Debug)]
pub(crate) struct Cell {
    pub backend: Arc<dyn Backend>,
    pub account: Arc<dyn BackendAccount>,
    pub database: String,
    pub admin: CosmosClient,
    shared: Mutex<HashMap<&'static str, Arc<OnceCell<String>>>>,
}

type CellSlot = Arc<OnceCell<Arc<Cell>>>;

type CellKey = (String, ServiceProfile);

/// Run-owned pooled resources and cleanup policy.
#[derive(Debug)]
pub(crate) struct Pool {
    run_id: String,
    cleanup: bool,
    cells: Mutex<HashMap<CellKey, CellSlot>>,
}

impl Pool {
    /// Creates a new run's pool, retaining all resources when `cleanup` is false.
    pub fn new(cleanup: bool) -> Self {
        Self {
            run_id: Uuid::now_v7().to_string(),
            cleanup,
            cells: Mutex::default(),
        }
    }

    /// The run's UUIDv7.
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// Whether this run deletes the resources it creates.
    pub fn cleanup(&self) -> bool {
        self.cleanup
    }

    /// Returns the cell for `profile`, opening it once on first use.
    pub async fn open_cell(
        self: &Arc<Self>,
        backend: &Arc<dyn Backend>,
        profile: ServiceProfile,
    ) -> SpecResult<Arc<Cell>> {
        let slot = self
            .cells
            .lock()
            .unwrap()
            .entry((backend.name().to_owned(), profile))
            .or_default()
            .clone();
        slot.get_or_try_init(|| {
            let (pool, backend) = (self.clone(), backend.clone());
            detached(async move { pool.create_cell(backend, profile).await })
        })
        .await
        .cloned()
    }

    async fn create_cell(
        &self,
        backend: Arc<dyn Backend>,
        profile: ServiceProfile,
    ) -> SpecResult<Arc<Cell>> {
        let account = backend.open_account(profile).await?;
        let admin = account.client(ClientOptions::default()).await?;
        if self.cleanup {
            sweep(account.as_ref(), &admin).await?;
        }
        let database = resource_name();
        let created = account
            .provisioner()
            .create_database(&admin, &database)
            .await;
        if let Err(error) = created {
            if self.cleanup {
                if let Err(cleanup_error) = account
                    .provisioner()
                    .delete_database(&admin, &database)
                    .await
                {
                    tracing::error!(%cleanup_error, "failed to clean partially created cell database");
                }
            }
            return Err(error);
        }
        Ok(Arc::new(Cell {
            backend,
            account,
            database,
            admin,
            shared: Mutex::default(),
        }))
    }

    /// Deletes every opened cell database, unless cleanup is off.
    ///
    /// Returns the kept databases as `(backend, profile, database)`, sorted.
    pub async fn close_all(&self) -> SpecResult<Vec<(String, ServiceProfile, String)>> {
        let mut opened: Vec<(String, ServiceProfile, Arc<Cell>)> = self
            .cells
            .lock()
            .unwrap()
            .iter()
            .filter_map(|((backend, profile), slot)| {
                slot.get()
                    .map(|cell| (backend.clone(), *profile, cell.clone()))
            })
            .collect();
        if !self.cleanup {
            opened.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
            return Ok(opened
                .into_iter()
                .map(|(backend, profile, cell)| (backend, profile, cell.database.clone()))
                .collect());
        }
        attempt_all(opened.iter().map(|(_, _, cell)| async move {
            cell.account
                .provisioner()
                .delete_database(&cell.admin, &cell.database)
                .await
        }))
        .await?;
        Ok(Vec::new())
    }
}

/// Runs `setup` on its own task, outside the current trial's span.
async fn detached<T: Send + 'static>(
    setup: impl Future<Output = SpecResult<T>> + Send + 'static,
) -> SpecResult<T> {
    match tokio::spawn(setup).await {
        Ok(result) => result,
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        Err(e) => Err(e.into()),
    }
}

/// Runs every cleanup step in order, even after one fails.
///
/// Returns the first error; later errors are logged so one unavailable
/// resource doesn't leave the others behind.
pub(crate) async fn attempt_all<F>(steps: impl IntoIterator<Item = F>) -> SpecResult
where
    F: Future<Output = SpecResult>,
{
    let mut first = None;
    for step in steps {
        if let Err(error) = step.await {
            if first.is_some() {
                tracing::warn!(%error, "cleanup step failed");
            } else {
                first = Some(error);
            }
        }
    }
    first.map_or(Ok(()), Err)
}

/// Deletes framework databases left behind by runs that did not clean up.
async fn sweep(account: &dyn BackendAccount, client: &CosmosClient) -> SpecResult {
    let cutoff = SystemTime::now()
        .checked_sub(SWEEP_AGE)
        .unwrap_or(UNIX_EPOCH);
    for database in account.provisioner().list_databases(client).await? {
        if created_at(&database).is_some_and(|created| created < cutoff) {
            tracing::info!(%database, "deleting stale cosspec database");
            account
                .provisioner()
                .delete_database(client, &database)
                .await?;
        }
    }
    Ok(())
}

impl Cell {
    /// Returns the shared container for `profile`, creating and seeding it once.
    pub async fn shared_container(
        self: &Arc<Self>,
        profile: &ContainerProfile,
    ) -> SpecResult<String> {
        let slot = self
            .shared
            .lock()
            .unwrap()
            .entry(profile.name)
            .or_default()
            .clone();
        let (cell, profile) = (self.clone(), *profile);
        slot.get_or_try_init(|| {
            detached(async move {
                let name = resource_name();
                cell.account
                    .provisioner()
                    .create_container(&cell.admin, &cell.database, &name, &profile)
                    .await?;
                seed(
                    cell.account.as_ref(),
                    &cell.admin,
                    &cell.database,
                    &name,
                    &(profile.dataset)(),
                    ClientOptions::default(),
                )
                .await?;
                Ok(name)
            })
        })
        .await
        .cloned()
    }
}

/// Opens a container client.
pub(crate) async fn container_client(
    client: &CosmosClient,
    database: &str,
    container: &str,
) -> SpecResult<ContainerClient> {
    Ok(Box::pin(
        client
            .database_client(database)
            .container_client(container, None),
    )
    .await?)
}

/// Writes every item of `dataset` into a container.
pub(crate) async fn seed(
    account: &dyn BackendAccount,
    client: &CosmosClient,
    database: &str,
    container: &str,
    dataset: &Dataset,
    options: ClientOptions,
) -> SpecResult {
    if dataset.is_empty() {
        return account.ready(options, database, container, dataset).await;
    }
    let container_name = container;
    let container = container_client(client, database, container_name).await?;
    for item in dataset.all() {
        Box::pin(container.upsert_item(item.partition_key(), &item.id, &item, None)).await?;
    }
    account
        .ready(options, database, container_name, dataset)
        .await
}

#[cfg(test)]
mod tests {
    use super::{
        attempt_all, created_at, resource_name, Duration, Pool, SystemTime, RESOURCE_PREFIX,
        UNIX_EPOCH,
    };
    use crate::{
        backend::{Backend, BackendAccount, ClientOptions, InMemoryBackend},
        Capability, ServiceProfile, SpecResult,
    };
    use async_trait::async_trait;
    use std::sync::{Arc, Mutex};
    use uuid::{NoContext, Timestamp, Uuid};

    #[derive(Debug)]
    struct ExistingAccountBackend(Arc<dyn BackendAccount>);

    #[async_trait]
    impl Backend for ExistingAccountBackend {
        fn kind(&self) -> &'static str {
            "inmemory"
        }

        fn profiles(&self) -> Vec<ServiceProfile> {
            vec![self.0.profile()]
        }

        fn capabilities(&self, profile: ServiceProfile) -> Vec<Capability> {
            InMemoryBackend::default().capabilities(profile)
        }

        async fn open_account(
            &self,
            _profile: ServiceProfile,
        ) -> SpecResult<Arc<dyn BackendAccount>> {
            Ok(self.0.clone())
        }
    }

    fn resource_from(time: SystemTime) -> String {
        let elapsed = time.duration_since(UNIX_EPOCH).unwrap();
        let timestamp = Timestamp::from_unix(NoContext, elapsed.as_secs(), elapsed.subsec_nanos());
        format!("{RESOURCE_PREFIX}{}", Uuid::new_v7(timestamp))
    }

    #[tokio::test]
    async fn startup_sweeps_only_old_framework_databases_unless_cleanup_is_disabled() {
        for cleanup in [true, false] {
            let account = InMemoryBackend::default()
                .open_account(ServiceProfile::SingleRegion)
                .await
                .unwrap();
            let admin = account.client(ClientOptions::default()).await.unwrap();
            let now = SystemTime::now();
            let stale = resource_from(now - Duration::from_secs(25 * 60 * 60));
            let databases = [
                stale.clone(),
                resource_from(now - Duration::from_secs(23 * 60 * 60)),
                resource_from(now - Duration::from_secs(3 * 60 * 60)),
                resource_name(),
                "test-db-legacy".to_owned(),
                "spec-not-a-uuid".to_owned(),
                "spec-67e55044-10b1-426f-9247-bb680e5fe0c8".to_owned(),
            ];
            for database in &databases {
                account
                    .provisioner()
                    .create_database(&admin, database)
                    .await
                    .unwrap();
            }
            let backend: Arc<dyn Backend> = Arc::new(ExistingAccountBackend(account.clone()));
            let pool = Arc::new(Pool::new(cleanup));
            let cell = pool
                .open_cell(&backend, ServiceProfile::SingleRegion)
                .await
                .unwrap();
            let mut expected: Vec<_> = databases
                .into_iter()
                .filter(|database| !cleanup || *database != stale)
                .chain([cell.database.clone()])
                .collect();
            expected.sort();
            let mut actual = account.provisioner().list_databases(&admin).await.unwrap();
            actual.sort();
            assert_eq!(actual, expected, "startup with cleanup={cleanup}");

            pool.close_all().await.unwrap();
            expected.retain(|database| !cleanup || *database != cell.database);
            let mut actual = account.provisioner().list_databases(&admin).await.unwrap();
            actual.sort();
            assert_eq!(actual, expected, "self-cleaning with cleanup={cleanup}");
        }
    }

    #[tokio::test]
    async fn concurrent_trials_share_one_cell_per_pool() {
        let pool = Arc::new(Pool::new(true));
        let backend: Arc<dyn Backend> = Arc::new(InMemoryBackend::default());
        let (first, second) = tokio::join!(
            pool.open_cell(&backend, ServiceProfile::SingleRegion),
            pool.open_cell(&backend, ServiceProfile::SingleRegion),
        );
        let (first, second) = (first.unwrap(), second.unwrap());
        assert!(Arc::ptr_eq(&first, &second));
        assert!(pool.close_all().await.unwrap().is_empty());
        assert!(first
            .account
            .provisioner()
            .list_databases(&first.admin)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn pools_isolate_cells_and_cleanup_policy() {
        let cleanup = Arc::new(Pool::new(true));
        let retain = Arc::new(Pool::new(false));
        let backend: Arc<dyn Backend> = Arc::new(InMemoryBackend::default());
        let cleaned = cleanup
            .open_cell(&backend, ServiceProfile::SingleRegion)
            .await
            .unwrap();
        let kept = retain
            .open_cell(&backend, ServiceProfile::SingleRegion)
            .await
            .unwrap();
        assert_ne!(cleanup.run_id(), retain.run_id());
        assert_ne!(cleaned.database, kept.database);
        assert!(cleanup.close_all().await.unwrap().is_empty());
        assert_eq!(
            retain.close_all().await.unwrap(),
            [(
                "inmemory".to_owned(),
                ServiceProfile::SingleRegion,
                kept.database.clone(),
            )]
        );
        assert!(cleaned
            .account
            .provisioner()
            .list_databases(&cleaned.admin)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            kept.account
                .provisioner()
                .list_databases(&kept.admin)
                .await
                .unwrap(),
            std::slice::from_ref(&kept.database)
        );
    }

    #[tokio::test]
    async fn attempt_all_runs_every_step_and_returns_the_first_error() {
        let ran = Mutex::new(Vec::new());
        let result = attempt_all((0..4).map(|i| {
            let ran = &ran;
            async move {
                ran.lock().unwrap().push(i);
                if i == 1 || i == 2 {
                    SpecResult::Err(format!("step {i} failed").into())
                } else {
                    Ok(())
                }
            }
        }))
        .await;
        assert_eq!(result.unwrap_err().to_string(), "step 1 failed");
        assert_eq!(*ran.lock().unwrap(), [0, 1, 2, 3]);
    }

    #[test]
    fn resource_names_carry_their_creation_time() {
        let before = SystemTime::now() - Duration::from_millis(1);
        let name = resource_name();
        let created = created_at(&name).expect("framework names parse");
        assert!(name.starts_with("spec-"));
        assert!(created >= before && created <= SystemTime::now());
    }

    #[test]
    fn foreign_names_have_no_creation_time() {
        assert_eq!(created_at("customers"), None);
        assert_eq!(created_at("spec-not-a-uuid"), None);
        assert_eq!(
            created_at("spec-67e55044-10b1-426f-9247-bb680e5fe0c8"),
            None,
            "UUIDv4 has no timestamp"
        );
    }
}
