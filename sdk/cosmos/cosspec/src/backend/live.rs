// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Existing live accounts, resolved and validated once per account cell.

use super::{
    live_resources::{LiveAccount, LiveProvisioner},
    live_source::{required_env, validate_regions, AccountSource},
    remote::{self, EndpointAccount},
    Backend, BackendAccount, ClientOptions,
};
use crate::{config::LiveConfig, Capability, RegionMap, ServiceProfile, SpecResult};
use async_trait::async_trait;
use azure_data_cosmos::RoutingStrategy;
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::OnceCell;
use url::Url;

/// Runs specs against explicitly selected existing accounts.
///
/// Account identity and credentials are resolved at runtime. Shared accounts
/// never provide account isolation, arbitrary topology, or region-outage control.
#[derive(Debug)]
pub struct LiveBackend {
    config: LiveConfig,
    source: AccountSource,
    accounts: BTreeMap<ServiceProfile, OnceCell<Arc<LiveAccount>>>,
}

impl LiveBackend {
    /// Validates local references without retrieving any account secrets.
    pub fn new(config: &LiveConfig) -> SpecResult<Self> {
        let profiles = if config.current_job {
            let name = required_env("COSSPEC_LIVE_PROFILE")?;
            vec![ServiceProfile::from_name(&name).ok_or("invalid COSSPEC_LIVE_PROFILE")?]
        } else {
            config.accounts().into_keys().collect()
        };
        Ok(Self {
            config: config.clone(),
            source: AccountSource::new(config.catalog.clone()),
            accounts: profiles
                .into_iter()
                .map(|profile| (profile, OnceCell::new()))
                .collect(),
        })
    }

    async fn account(&self, profile: ServiceProfile) -> SpecResult<Arc<LiveAccount>> {
        self.accounts
            .get(&profile)
            .ok_or("live profile is not configured")?
            .get_or_try_init(|| self.open(profile))
            .await
            .cloned()
    }

    async fn open(&self, profile: ServiceProfile) -> SpecResult<Arc<LiveAccount>> {
        let source = self
            .source
            .resolve(
                profile,
                self.config.profiles.get(&profile),
                self.config.current_job,
            )
            .await?;
        let endpoint = Url::parse(&source.endpoint).map_err(|_| "invalid live endpoint")?;
        if endpoint.scheme() != "https"
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || endpoint.path() != "/"
            || endpoint.host_str().is_some_and(|host| {
                host == "localhost"
                    || host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            })
        {
            return Err(
                "live endpoint must be an HTTPS account endpoint, not a local emulator".into(),
            );
        }
        if source.merge && profile != ServiceProfile::SingleRegion {
            return Err("live split/merge currently requires a SingleRegion account".into());
        }
        let admin = remote::client(
            &source.endpoint,
            &source.credential,
            RoutingStrategy::PreferredRegions(source.regions.clone()),
            false,
            &source.settings,
            ClientOptions::default(),
        )
        .await?;
        let (consistency, multi_write, writable, readable) = admin
            .cached_account_configuration_for_testing()
            .await
            .ok_or("live account discovery omitted account configuration")?;
        validate_regions(&readable)?;
        validate_regions(&writable)?;
        if source
            .consistency
            .as_ref()
            .is_some_and(|expected| expected != &consistency)
            || source
                .multi_write
                .is_some_and(|expected| expected != multi_write)
            || (!source.regions.is_empty() && source.regions != readable)
            || readable.len() != profile.regions().len()
            || multi_write != (profile == ServiceProfile::MultiWrite)
            || writable.len() != if multi_write { readable.len() } else { 1 }
            || writable.first() != readable.first()
            || writable.iter().any(|region| !readable.contains(region))
        {
            return Err(format!("observed account topology or consistency does not match {profile} and its source metadata").into());
        }
        let regions = RegionMap::new(profile, |alias| {
            profile
                .regions()
                .iter()
                .position(|candidate| *candidate == alias)
                .map(|index| readable[index].clone())
        })?;
        if let Some(manager) = &source.manager {
            let properties = manager.account_properties().await?;
            let managed_endpoint = properties
                .pointer("/properties/documentEndpoint")
                .and_then(serde_json::Value::as_str)
                .ok_or("Resource Manager account omitted its document endpoint")?;
            if Url::parse(managed_endpoint)
                .map_err(|_| "invalid managed document endpoint")?
                .host_str()
                != endpoint.host_str()
            {
                return Err(
                    "Resource Manager identity does not match the data-plane account".into(),
                );
            }
            if source.merge
                && properties
                    .pointer("/properties/enablePartitionMerge")
                    .and_then(serde_json::Value::as_bool)
                    != Some(true)
            {
                return Err("selected live cell requires enablePartitionMerge=true".into());
            }
            if source.local_auth_disabled.is_some_and(|expected| {
                properties
                    .pointer("/properties/disableLocalAuth")
                    .and_then(serde_json::Value::as_bool)
                    != Some(expected)
            }) {
                return Err("local authentication does not match the selected live cell".into());
            }
        } else if source.merge {
            return Err("live split/merge requires Resource Manager authorization".into());
        }
        let auth = match &source.credential {
            remote::Credential::Key(_) => "key",
            remote::Credential::Entra(_) => "entra",
        };
        let metadata = json!({
            "profile": profile.name(), "source": source.source, "selector": source.selector,
            "auth": auth, "consistency": consistency, "regions": readable.iter().map(|region| region.as_str()).collect::<Vec<_>>(),
            "multi_write": multi_write, "simple_split_merge": source.merge,
            "full_fidelity_change_feed": source.full_fidelity,
            "secondary_key_available": source.secondary_key.is_some(),
            "gateway_v2_required": source.settings.gateway_v2,
            "binary": source.settings.binary,
            "local_auth_disabled": source.local_auth_disabled,
        });
        Ok(Arc::new(LiveAccount {
            remote: EndpointAccount {
                profile,
                routing: RoutingStrategy::PreferredRegions(regions.preferred()),
                regions,
                endpoint: source.endpoint,
                credential: source.credential,
                emulator_certificates: false,
                settings: source.settings,
            },
            admin,
            provisioner: LiveProvisioner {
                manager: source.manager,
                dedicated: source.merge,
            },
            merge: source.merge,
            metadata,
        }))
    }
}

#[async_trait]
impl Backend for LiveBackend {
    fn kind(&self) -> &'static str {
        "live"
    }

    fn profiles(&self) -> Vec<ServiceProfile> {
        self.accounts.keys().copied().collect()
    }

    fn capabilities(&self, profile: ServiceProfile) -> Vec<Capability> {
        let mut capabilities = profile.capabilities().to_vec();
        if self
            .accounts
            .get(&profile)
            .and_then(OnceCell::get)
            .is_some_and(|account| account.merge)
        {
            capabilities.push(Capability::SimpleSplitMerge);
        }
        capabilities
    }

    async fn prepare(&self, profiles: &[ServiceProfile]) -> SpecResult {
        for &profile in profiles {
            self.account(profile).await?;
        }
        Ok(())
    }

    fn metadata(&self) -> serde_json::Value {
        json!(self
            .accounts
            .values()
            .filter_map(OnceCell::get)
            .map(|account| &account.metadata)
            .collect::<Vec<_>>())
    }

    async fn open_account(&self, profile: ServiceProfile) -> SpecResult<Arc<dyn BackendAccount>> {
        Ok(self.account(profile).await?)
    }
}
