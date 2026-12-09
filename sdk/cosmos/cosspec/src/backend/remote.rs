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
    AccountEndpoint, AccountReference, CosmosClient, CosmosClientBuilder, CosmosCredential,
    CosmosRuntime, RoutingStrategy,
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
    pub vnext_options: Option<VNextOptions>,
}

impl EndpointAccount {
    fn client_options(
        &self,
    ) -> SpecResult<(Option<ConnectionPoolOptions>, Option<BinaryEncodingOptions>)> {
        let pool = if self.emulator_certificates || self.vnext_options.is_some() {
            let mut builder = ConnectionPoolOptions::builder();
            if self.emulator_certificates {
                builder = builder.with_server_certificate_validation(
                    ServerCertificateValidation::RequiredUnlessEmulator,
                );
            }
            if let Some(vnext) = self.vnext_options {
                builder = builder.with_gateway_v2_disabled(vnext.gateway_v2_disabled);
            }
            Some(builder.build()?)
        } else {
            None
        };
        let encoding = self
            .vnext_options
            .map(|vnext| BinaryEncodingOptions::new().with_enabled(vnext.binary_encoding));
        Ok((pool, encoding))
    }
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

    async fn client(
        &self,
        runtime: CosmosRuntime,
        options: ClientOptions,
    ) -> SpecResult<CosmosClient> {
        let mut builder = CosmosClientBuilder::new().with_runtime(runtime);
        let (_, encoding) = self.client_options()?;
        if let Some(encoding) = encoding {
            builder = builder.with_binary_encoding_options(encoding);
        }
        if let Some(observer) = options.observer {
            builder = builder.with_transport_observer(observer);
        }
        if !options.faults.is_empty() {
            builder = builder.with_fault_injection_rules(options.faults)?;
        }
        let endpoint = self.endpoint.parse::<AccountEndpoint>()?;
        let credential = options
            .credential
            .unwrap_or_else(|| match &self.credential {
                Credential::Key(key) => CosmosCredential::AccountKey(key.clone()),
                Credential::Entra(credential) => {
                    CosmosCredential::TokenCredential(credential.clone())
                }
            });
        let account = match credential {
            CosmosCredential::AccountKey(key) => {
                AccountReference::with_authentication_key(endpoint, key)
            }
            CosmosCredential::TokenCredential(credential) => {
                AccountReference::with_credential(endpoint, credential)
            }
            _ => return Err("unsupported credential type".into()),
        };
        Ok(Box::pin(builder.build(account, self.routing.clone())).await?)
    }

    async fn runtime(&self) -> SpecResult<CosmosRuntime> {
        let (pool, _) = self.client_options()?;
        let mut builder = CosmosRuntime::builder();
        if let Some(pool) = pool {
            builder = builder.with_connection_pool(pool);
        }
        Ok(builder.build().await?)
    }

    fn provisioner(&self) -> &dyn Provisioner {
        &ControlPlaneProvisioner
    }
}

#[cfg(test)]
mod tests {
    use super::{Credential, EndpointAccount, VNextOptions};
    use crate::{RegionMap, ServiceProfile, SpecResult};
    use azure_core::credentials::Secret;
    use azure_data_cosmos::{options::Region, RoutingStrategy};

    fn account(
        emulator_certificates: bool,
        vnext_options: Option<VNextOptions>,
    ) -> EndpointAccount {
        EndpointAccount {
            profile: ServiceProfile::SingleRegion,
            regions: RegionMap::new(ServiceProfile::SingleRegion, |_| {
                Some(Region::SOUTH_CENTRAL_US)
            })
            .unwrap(),
            endpoint: "https://localhost:8081/".into(),
            credential: Credential::Key(Secret::new("test-key")),
            routing: RoutingStrategy::ProximityTo(Region::SOUTH_CENTRAL_US),
            emulator_certificates,
            vnext_options,
        }
    }

    #[test]
    fn vnext_matrix_controls_connection_and_encoding_options() -> SpecResult {
        for gateway_v1 in [true, false] {
            for binary in [true, false] {
                let options = VNextOptions::from_test_categories(gateway_v1, !gateway_v1, binary);
                let (pool, encoding) = account(true, options).client_options()?;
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
            for emulator in [true, false] {
                let (pool, encoding) = account(emulator, options).client_options()?;
                assert_eq!(pool.is_some(), emulator);
                assert!(encoding.is_none());
            }
        }
        Ok(())
    }
}
