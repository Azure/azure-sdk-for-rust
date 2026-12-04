// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! An existing account reached over the network: the Azure Cosmos DB Emulator or
//! a live account.

use super::{BackendAccount, ClientOptions};
use crate::{
    provision::{ControlPlaneProvisioner, Provisioner},
    RegionMap, ServiceProfile, SpecResult,
};
use async_trait::async_trait;
use azure_core::credentials::{Secret, TokenCredential};
use azure_data_cosmos::{
    options::{BinaryEncodingOptions, ConnectionPoolOptions, ServerCertificateValidation},
    AccountEndpoint, AccountReference, CosmosClient, CosmosClientBuilder, CosmosRuntime,
    RoutingStrategy,
};
use std::{fmt, sync::Arc};

/// How a remote account authenticates.
#[derive(Clone)]
pub(super) enum Credential {
    Key(Secret),
    Entra(Arc<dyn TokenCredential>),
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Credential::Key(_) => "Key",
            Credential::Entra(_) => "Entra",
        })
    }
}

/// An existing account. It's never created or deleted by the run; only the
/// databases and containers in it are.
#[derive(Debug)]
pub(super) struct EndpointAccount {
    pub profile: ServiceProfile,
    pub regions: RegionMap,
    pub endpoint: String,
    pub credential: Credential,
    pub routing: RoutingStrategy,
    /// Accept the emulator's self-signed certificate.
    pub emulator_certificates: bool,
    pub settings: RemoteSettings,
}

#[derive(Clone, Debug, Default)]
pub(super) struct RemoteSettings {
    pub gateway_v2: Option<bool>,
    pub binary: Option<bool>,
}

pub(super) async fn client(
    endpoint: &str,
    credential: &Credential,
    routing: RoutingStrategy,
    emulator_certificates: bool,
    settings: &RemoteSettings,
    options: ClientOptions,
) -> SpecResult<CosmosClient> {
    let mut builder = CosmosClientBuilder::new();
    if emulator_certificates || settings.gateway_v2.is_some() {
        let mut pool = ConnectionPoolOptions::builder();
        if emulator_certificates {
            pool = pool.with_server_certificate_validation(
                ServerCertificateValidation::RequiredUnlessEmulator,
            );
        }
        if let Some(enabled) = settings.gateway_v2 {
            pool = pool.with_gateway_v2_disabled(!enabled);
        }
        let runtime = CosmosRuntime::builder()
            .with_connection_pool(pool.build()?)
            .build()
            .await?;
        builder = builder.with_runtime(runtime);
    }
    if let Some(enabled) = settings.binary {
        builder = builder
            .with_binary_encoding_options(BinaryEncodingOptions::new().with_enabled(enabled));
    }
    if let Some(observer) = options.observer {
        builder = builder.with_transport_observer(observer);
    }
    if !options.faults.is_empty() {
        builder = builder.with_fault_injection_rules(options.faults)?;
    }
    let endpoint = endpoint.parse::<AccountEndpoint>()?;
    let account = match credential {
        Credential::Key(key) => AccountReference::with_authentication_key(endpoint, key.clone()),
        Credential::Entra(credential) => {
            AccountReference::with_credential(endpoint, credential.clone())
        }
    };
    Ok(Box::pin(builder.build(account, routing)).await?)
}

#[async_trait]
impl BackendAccount for EndpointAccount {
    fn profile(&self) -> ServiceProfile {
        self.profile
    }

    fn endpoint(&self) -> String {
        self.endpoint.clone()
    }

    fn regions(&self) -> &RegionMap {
        &self.regions
    }

    async fn client(&self, options: ClientOptions) -> SpecResult<CosmosClient> {
        client(
            &self.endpoint,
            &self.credential,
            self.routing.clone(),
            self.emulator_certificates,
            &self.settings,
            options,
        )
        .await
    }

    fn provisioner(&self) -> &dyn Provisioner {
        &ControlPlaneProvisioner
    }
}
