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

#[derive(Clone, Copy, Debug)]
pub(super) struct VNextOptions {
    gateway_v2_disabled: bool,
    binary_encoding: bool,
}

impl VNextOptions {
    pub fn from_test_categories(gateway_v1: bool, gateway_v2: bool, binary: bool) -> Option<Self> {
        (gateway_v1 || gateway_v2).then_some(Self {
            gateway_v2_disabled: gateway_v1,
            binary_encoding: binary,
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

impl From<VNextOptions> for RemoteSettings {
    fn from(options: VNextOptions) -> Self {
        Self {
            gateway_v2: Some(!options.gateway_v2_disabled),
            binary: Some(options.binary_encoding),
        }
    }
}

impl RemoteSettings {
    fn client_options(
        &self,
        emulator_certificates: bool,
    ) -> SpecResult<(Option<ConnectionPoolOptions>, Option<BinaryEncodingOptions>)> {
        let pool = if emulator_certificates || self.gateway_v2.is_some() {
            let mut builder = ConnectionPoolOptions::builder();
            if emulator_certificates {
                builder = builder.with_server_certificate_validation(
                    ServerCertificateValidation::RequiredUnlessEmulator,
                );
            }
            if let Some(enabled) = self.gateway_v2 {
                builder = builder.with_gateway_v2_disabled(!enabled);
            }
            Some(builder.build()?)
        } else {
            None
        };
        let encoding = self
            .binary
            .map(|enabled| BinaryEncodingOptions::new().with_enabled(enabled));
        Ok((pool, encoding))
    }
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
    let (pool, encoding) = settings.client_options(emulator_certificates)?;
    if let Some(pool) = pool {
        let runtime = CosmosRuntime::builder()
            .with_connection_pool(pool)
            .build()
            .await?;
        builder = builder.with_runtime(runtime);
    }
    if let Some(encoding) = encoding {
        builder = builder.with_binary_encoding_options(encoding);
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

#[cfg(test)]
mod tests {
    use super::{RemoteSettings, VNextOptions};
    use crate::SpecResult;

    #[test]
    fn vnext_matrix_controls_connection_and_encoding_options() -> SpecResult {
        for gateway_v1 in [true, false] {
            for binary in [true, false] {
                let options = VNextOptions::from_test_categories(gateway_v1, !gateway_v1, binary);
                let settings = options.map(RemoteSettings::from).unwrap_or_default();
                let (pool, encoding) = settings.client_options(true)?;
                assert_eq!(pool.unwrap().gateway_v2_disabled(), gateway_v1);
                assert_eq!(encoding.unwrap().enabled, binary);
            }
        }
        Ok(())
    }

    #[test]
    fn non_matrix_backends_retain_sdk_encoding_and_runtime_defaults() -> SpecResult {
        for binary in [true, false] {
            let options = VNextOptions::from_test_categories(false, false, binary);
            let settings = options.map(RemoteSettings::from).unwrap_or_default();
            for emulator in [true, false] {
                let (pool, encoding) = settings.client_options(emulator)?;
                assert_eq!(pool.is_some(), emulator);
                assert!(encoding.is_none());
            }
        }
        Ok(())
    }
}
