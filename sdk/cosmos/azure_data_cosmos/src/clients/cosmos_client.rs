// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use crate::clients::{ClientContext, DatabaseClient};
use crate::ResourceIdentity;
use azure_core::http::Url;

#[cfg(feature = "control_plane")]
use crate::{
    diagnostics::CosmosOperationContext,
    feed::QueryItemIterator,
    models::{DatabaseProperties, ResourceResponse},
    options::{CreateDatabaseOptions, QueryDatabasesOptions},
    Query,
};
#[cfg(feature = "control_plane")]
use azure_data_cosmos_driver::models::CosmosOperation;

#[cfg(feature = "control_plane")]
use azure_data_cosmos_driver::options::PlanOptions;

#[cfg(feature = "control_plane")]
use serde::Serialize;

pub use super::cosmos_client_builder::CosmosClientBuilder;

/// Client for Azure Cosmos DB.
///
/// Use [`CosmosClient::builder()`] to obtain a [`CosmosClientBuilder`] and
/// construct a configured client.
///
/// # Examples
///
/// Using Entra ID authentication:
///
/// ```rust,no_run
/// use azure_data_cosmos::{CosmosClient, AccountReference, AccountEndpoint, RoutingStrategy};
/// use azure_data_cosmos::options::{Region};
/// use std::sync::Arc;
///
/// # async fn doc() -> Result<(), Box<dyn std::error::Error>> {
/// let credential: Arc<dyn azure_core::credentials::TokenCredential> =
///     azure_identity::DeveloperToolsCredential::new(None).unwrap();
/// let endpoint: AccountEndpoint = "https://myaccount.documents.azure.com/"
///     .parse()
///     .unwrap();
/// let account = AccountReference::with_credential(endpoint, credential);
/// let client = CosmosClient::builder()
///     .build(account, RoutingStrategy::ProximityTo(Region::EAST_US))
///     .await?;
/// # Ok(())
/// # }
/// ```
///
/// Using key authentication (requires `key_auth` feature):
///
/// ```rust,no_run,ignore
/// use azure_data_cosmos::{CosmosClient, AccountReference, AccountEndpoint, RoutingStrategy};
/// use azure_data_cosmos::options::{Region};
/// use azure_core::credentials::Secret;
///
/// # async fn doc() -> Result<(), Box<dyn std::error::Error>> {
/// let endpoint: AccountEndpoint = "https://myaccount.documents.azure.com/"
///     .parse()
///     .unwrap();
/// let account = AccountReference::with_authentication_key(
///     endpoint,
///     Secret::from("my_account_key"),
/// );
/// let client = CosmosClient::builder()
///     .build(account, RoutingStrategy::ProximityTo(Region::EAST_US))
///     .await?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct CosmosClient {
    pub(crate) context: ClientContext,
}

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md
#[cfg(feature = "unstable_change_feed_processor")]
impl From<std::sync::Arc<azure_data_cosmos_driver::CosmosDriver>> for CosmosClient {
    /// Wraps an already-configured driver without rebuilding it or performing I/O.
    ///
    /// Retains its provider, credentials, routing, and runtime. SDK binary
    /// encoding honors resolved driver options with ordinary SDK defaults;
    /// SDK diagnostics emission starts with no registered handlers.
    fn from(driver: std::sync::Arc<azure_data_cosmos_driver::CosmosDriver>) -> Self {
        let info = crate::diagnostics::CosmosClientInfo::from_endpoint(driver.account().endpoint());
        let options = crate::options::OperationOptions::default();
        let binary = crate::clients::resolve_binary_encoding(
            driver
                .operation_options_view(&options)
                .binary_encoding()
                .cloned(),
        );
        Self {
            context: ClientContext::new(
                driver,
                binary,
                crate::diagnostics::DiagnosticsHandlerChain::default(),
                &info,
            ),
        }
    }
}

impl CosmosClient {
    /// Creates a new [`CosmosClientBuilder`] for constructing a `CosmosClient`.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use azure_data_cosmos::{CosmosClient, AccountReference, AccountEndpoint, RoutingStrategy};
    /// use azure_data_cosmos::options::{Region};
    ///
    /// # async fn doc() -> Result<(), Box<dyn std::error::Error>> {
    /// let credential: std::sync::Arc<dyn azure_core::credentials::TokenCredential> =
    ///     azure_identity::DeveloperToolsCredential::new(None).unwrap();
    /// let endpoint: AccountEndpoint = "https://myaccount.documents.azure.com/"
    ///     .parse()
    ///     .unwrap();
    /// let account = AccountReference::with_credential(endpoint, credential);
    /// let client = CosmosClient::builder()
    ///     .build(account, RoutingStrategy::ProximityTo(Region::EAST_US))
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn builder() -> CosmosClientBuilder {
        CosmosClientBuilder::new()
    }

    /// Returns the writable and readable regions cached from the account
    /// properties response used to initialize this client.
    ///
    /// **Unsupported internal API** used only by tests that need to mirror the
    /// topology of an optional live account.
    #[cfg(any(feature = "__internal_in_memory_emulator", feature = "fault_injection"))]
    #[doc(hidden)]
    pub async fn cached_account_regions_for_testing(
        &self,
    ) -> Option<(Vec<crate::options::Region>, Vec<crate::options::Region>)> {
        self.context
            .driver
            .cached_account_regions_for_testing()
            .await
    }

    /// Returns account configuration cached from the service metadata response.
    ///
    /// **Unsupported internal API** used only by tests that must validate the
    /// configuration of an optional live account.
    #[cfg(any(feature = "__internal_in_memory_emulator", feature = "fault_injection"))]
    #[doc(hidden)]
    pub async fn cached_account_configuration_for_testing(
        &self,
    ) -> Option<(
        String,
        bool,
        Vec<crate::options::Region>,
        Vec<crate::options::Region>,
    )> {
        self.context
            .driver
            .cached_account_configuration_for_testing()
            .await
    }

    /// Gets a [`DatabaseClient`] that can be used to access the database with the
    /// specified identity.
    ///
    /// The database may be addressed either by name or by [`ResourceId`](crate::ResourceId)
    /// (RID). Anything that converts into a [`ResourceIdentity`](crate::ResourceIdentity)
    /// is accepted — a `&str`/`String` selects name addressing, a `ResourceId`
    /// selects RID addressing.
    ///
    /// # Arguments
    /// * `database` - The name or RID of the database.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// # use azure_data_cosmos::{CosmosClient, ResourceId};
    /// # let client: CosmosClient = panic!("this is a non-running example");
    /// // By name:
    /// let db = client.database_client("my-database");
    /// // By RID:
    /// let db = client.database_client(ResourceId::from("abc123=="));
    /// ```
    pub fn database_client(&self, database: impl Into<ResourceIdentity>) -> DatabaseClient {
        DatabaseClient::new(self.context.clone(), database.into())
    }

    /// Commits an unstable distributed write transaction.
    ///
    /// **Unstable / work in progress.** Requires the disabled-by-default
    /// `unstable_dtx` feature and a service account with the DTX feature enabled.
    /// Not supported for production use; the API may change without notice.
    #[cfg(feature = "unstable_dtx")]
    pub async fn commit_distributed_write(
        &self,
        transaction: crate::clients::DistributedWriteTransaction,
    ) -> crate::Result<crate::clients::DistributedTransactionResponse> {
        crate::clients::distributed_transaction::commit_distributed_write(
            &self.context,
            transaction,
        )
        .await
    }

    /// Executes an unstable distributed read transaction.
    ///
    /// **Unstable / work in progress.** Requires the disabled-by-default
    /// `unstable_dtx` feature and a service account with the DTX feature enabled.
    /// Not supported for production use; the API may change without notice.
    #[cfg(feature = "unstable_dtx")]
    pub async fn execute_distributed_read(
        &self,
        transaction: crate::clients::DistributedReadTransaction,
    ) -> crate::Result<crate::clients::DistributedTransactionResponse> {
        crate::clients::distributed_transaction::execute_distributed_read(
            &self.context,
            transaction,
        )
        .await
    }

    /// Gets the endpoint of the database account this client is connected to.
    pub fn endpoint(&self) -> &Url {
        self.context.driver.account().endpoint()
    }

    /// Executes a query against databases in the account.
    ///
    /// # Arguments
    ///
    /// * `query` - The query to execute.
    /// * `options` - Optional parameters for the request.
    ///
    /// # Examples
    ///
    /// The `query` parameter accepts anything that can be transformed [`Into`] a [`Query`].
    /// This allows simple queries without parameters to be expressed easily:
    ///
    /// ```rust,no_run
    /// # async fn doc() -> Result<(), Box<dyn std::error::Error>> {
    /// # use azure_data_cosmos::CosmosClient;
    /// # let client: CosmosClient = panic!("this is a non-running example");
    /// let dbs = client
    ///     .query_databases("SELECT * FROM dbs", None)
    ///     .await?;
    /// # }
    /// ```
    ///
    /// See [`Query`] for more information on how to specify a query.
    #[cfg(feature = "control_plane")]
    pub async fn query_databases(
        &self,
        query: impl Into<Query>,
        options: Option<QueryDatabasesOptions>,
    ) -> crate::Result<QueryItemIterator<DatabaseProperties>> {
        let options = options.unwrap_or_default();
        let query = query.into();
        let account = self.context.driver.account().clone();
        let initial_operation =
            CosmosOperation::query_databases(account).with_body(serde_json::to_vec(&query)?);
        let operation_options = options.operation;

        let plan = Box::pin(self.context.driver.plan_operation(
            initial_operation,
            &operation_options,
            None,
            &PlanOptions::default(),
        ))
        .await?;

        Ok(QueryItemIterator::new(
            self.context.driver.clone(),
            None,
            plan,
            operation_options,
            self.context.diagnostics_handlers.clone(),
            CosmosOperationContext::new().with_operation_name("query_databases"),
        ))
    }

    /// Creates a new database.
    ///
    #[doc = include_str!("../../docs/control-plane-warning.md")]
    ///
    #[doc = include_str!("../../docs/control-plane-always-returns-body.md")]
    ///
    /// # Arguments
    /// * `id` - The ID of the new database.
    /// * `options` - Optional parameters for the request.
    #[cfg(feature = "control_plane")]
    pub async fn create_database(
        &self,
        id: &str,
        options: Option<CreateDatabaseOptions>,
    ) -> crate::Result<ResourceResponse<DatabaseProperties>> {
        let options = options.unwrap_or_default();
        #[derive(Serialize)]
        struct RequestBody<'a> {
            id: &'a str,
        }

        let body = serde_json::to_vec(&RequestBody { id })?;
        let operation =
            CosmosOperation::create_database(self.context.driver.account().clone()).with_body(body);

        // Control-plane creates always need the full response body so the
        // caller can inspect the created resource properties.
        let mut operation_options = options.operation;
        operation_options.content_response_on_write =
            Some(azure_data_cosmos_driver::options::ContentResponseOnWrite::Enabled);

        let driver_result = self
            .context
            .driver
            .execute_singleton_operation(operation, operation_options)
            .await;

        Ok(ResourceResponse::new(self.context.complete_result(
            driver_result,
            || {
                CosmosOperationContext::new()
                    .with_operation_name("create_database")
                    .with_database_name(id.to_string())
            },
        )?))
    }
}

#[cfg(all(test, feature = "control_plane"))]
mod tests {
    use super::*;

    /// Compile-time assertion that `CosmosClient` async method futures are `Send`.
    ///
    /// This function is never called; it only needs to compile.
    /// If any future is not `Send`, compilation will fail.
    #[allow(dead_code, unreachable_code, unused_variables)]
    fn _assert_futures_are_send() {
        fn assert_send<T: Send>(_: T) {}
        let client: &CosmosClient = todo!();
        assert_send(client.query_databases(Query::from("SELECT * FROM dbs"), todo!()));
        assert_send(client.create_database(todo!(), todo!()));
    }
}
