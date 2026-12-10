// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.
// cspell:ignore AZURESUBSCRIPTION ACCESSTOKEN

//! Resolving account references without persisting credentials.

use super::remote::{Credential, RemoteSettings};
use crate::{
    config::{CatalogConfig, LiveAccountConfig, LiveAuth},
    RegionMap, ServiceProfile, SpecResult,
};
use azure_core::credentials::{Secret, TokenCredential};
use azure_data_cosmos::options::Region;
use azure_data_cosmos_test::resource_manager::{
    resource_manager, ResourceManager, ResourceManagerConfig,
};
use azure_identity::{AzurePipelinesCredential, DeveloperToolsCredential};
use azure_security_keyvault_secrets::{models::SecretClientGetSecretOptions, SecretClient};
use serde::Deserialize;
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::OnceCell;
use url::Url;

pub(super) fn required_env(name: &str) -> SpecResult<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("required environment variable {name} is missing or empty").into())
}

pub(super) fn optional_bool(name: &str) -> SpecResult<Option<bool>> {
    match std::env::var(name).as_deref() {
        Ok("true") => Ok(Some(true)),
        Ok("false") => Ok(Some(false)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        _ => Err(format!("{name} must be true or false").into()),
    }
}

pub(super) fn credential() -> SpecResult<Arc<dyn TokenCredential>> {
    if std::env::var_os("SYSTEM_TEAMPROJECTID").is_some()
        || std::env::var("TF_BUILD").as_deref() == Ok("True")
    {
        Ok(AzurePipelinesCredential::new(
            required_env("AZURESUBSCRIPTION_TENANT_ID")?,
            required_env("AZURESUBSCRIPTION_CLIENT_ID")?,
            &required_env("AZURESUBSCRIPTION_SERVICE_CONNECTION_ID")?,
            required_env("SYSTEM_ACCESSTOKEN")?,
            None,
        )?)
    } else {
        Ok(DeveloperToolsCredential::new(None)?)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    version: u32,
    accounts: BTreeMap<String, CatalogAccount>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CatalogAccount {
    endpoint: String,
    key: Secret,
    secondary_key: Option<Secret>,
    database: Option<String>,
    consistency: String,
    test_category: String,
    multi_write: bool,
    multi_region: bool,
    regions: Vec<Region>,
    full_fidelity_change_feed: Option<bool>,
}

pub(super) struct AccountSource {
    config: CatalogConfig,
    catalog: OnceCell<Catalog>,
}

impl std::fmt::Debug for AccountSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccountSource").finish_non_exhaustive()
    }
}

impl AccountSource {
    pub fn new(config: CatalogConfig) -> Self {
        Self {
            config,
            catalog: OnceCell::new(),
        }
    }

    async fn catalog(&self) -> SpecResult<&Catalog> {
        self.catalog
            .get_or_try_init(|| async {
                let raw = match std::env::var(&self.config.environment) {
                    Ok(value) => value,
                    Err(std::env::VarError::NotPresent) => {
                        let uri = required_env(&self.config.key_vault_secret_uri_env)?;
                        let url = Url::parse(&uri).map_err(|_| "invalid Key Vault secret URI")?;
                        let segments: Vec<_> = url
                            .path_segments()
                            .ok_or("invalid Key Vault secret URI")?
                            .collect();
                        if url.scheme() != "https"
                            || url.host_str().is_none()
                            || !url.username().is_empty()
                            || url.password().is_some()
                            || url.query().is_some()
                            || url.fragment().is_some()
                            || !(segments.len() == 2 || segments.len() == 3)
                            || segments[0] != "secrets"
                            || segments[1].is_empty()
                            || segments.get(2).is_some_and(|version| version.is_empty())
                        {
                            return Err(
                                "expected an HTTPS Key Vault /secrets/name[/version] URI".into()
                            );
                        }
                        let client = SecretClient::new(
                            url.origin().ascii_serialization().as_str(),
                            credential()?,
                            None,
                        )?;
                        let options = SecretClientGetSecretOptions {
                            secret_version: segments.get(2).map(|version| (*version).to_owned()),
                            ..Default::default()
                        };
                        let secret = client
                            .get_secret(segments[1], Some(options))
                            .await?
                            .into_model()?;
                        secret
                            .value
                            .ok_or("Key Vault catalog secret has no value")?
                    }
                    Err(_) => {
                        return Err("catalog environment variable is not valid Unicode".into())
                    }
                };
                let catalog: Catalog = serde_json::from_str(&raw)
                    .map_err(|_| "invalid secret account catalog JSON; payload omitted")?;
                if catalog.version != 1 || catalog.accounts.is_empty() {
                    return Err(
                        "account catalog must have version 1 and at least one account".into(),
                    );
                }
                Ok(catalog)
            })
            .await
    }

    pub async fn resolve(
        &self,
        profile: ServiceProfile,
        config: Option<&LiveAccountConfig>,
        current_job: bool,
    ) -> SpecResult<ResolvedSource> {
        let selector = if current_job && required_env("COSSPEC_LIVE_SOURCE")? == "catalog" {
            Some(required_env("COSSPEC_LIVE_SELECTOR")?)
        } else {
            config.and_then(|config| config.selector.clone())
        };
        if let Some(selector) = selector {
            let catalog = self.catalog().await?;
            let account = catalog
                .accounts
                .get(&selector)
                .ok_or("logical account selector is absent from the secret catalog")?;
            validate_regions(&account.regions)?;
            if account.key.secret().trim().is_empty()
                || account
                    .secondary_key
                    .as_ref()
                    .is_some_and(|key| key.secret().trim().is_empty())
                || account.test_category.trim().is_empty()
                || account
                    .database
                    .as_ref()
                    .is_some_and(|name| name.trim().is_empty())
                || account.multi_region != (account.regions.len() > 1)
                || (account.multi_write && !account.multi_region)
            {
                return Err(
                    "selected catalog account has invalid credentials or topology metadata".into(),
                );
            }
            validate_consistency(&account.consistency)?;
            if current_job && required_env("COSSPEC_LIVE_CONSISTENCY")? != account.consistency {
                return Err("catalog consistency does not match the selected matrix cell".into());
            }
            return Ok(ResolvedSource {
                endpoint: account.endpoint.clone(),
                credential: Credential::Key(account.key.clone()),
                regions: account.regions.clone(),
                consistency: Some(account.consistency.clone()),
                multi_write: Some(account.multi_write),
                manager: None,
                merge: false,
                local_auth_disabled: None,
                selector: Some(selector),
                full_fidelity: account.full_fidelity_change_feed,
                secondary_key: account.secondary_key.clone(),
                settings: RemoteSettings::default(),
                source: "catalog",
            });
        }
        if current_job {
            let source = required_env("COSSPEC_LIVE_SOURCE")?;
            let (endpoint, auth, settings) = match source.as_str() {
                "deployment" => (
                    required_env("ACCOUNT_HOST")?,
                    Credential::Entra(credential()?),
                    RemoteSettings {
                        binary: optional_bool("COSSPEC_LIVE_BINARY")?,
                        ..Default::default()
                    },
                ),
                "gateway_v2" | "gateway_v2_multi_region" => {
                    let prefix = if source == "gateway_v2" {
                        "AZURE_COSMOS_GW_V2"
                    } else {
                        "AZURE_COSMOS_GW_V2_MULTI_REGION"
                    };
                    (
                        required_env(&format!("{prefix}_ENDPOINT"))?,
                        Credential::Key(Secret::new(required_env(&format!("{prefix}_KEY"))?)),
                        RemoteSettings {
                            gateway_v2: Some(true),
                            binary: None,
                        },
                    )
                }
                _ => return Err("unknown COSSPEC_LIVE_SOURCE".into()),
            };
            let manager = if source == "deployment" {
                Some(resource_manager(
                    ResourceManagerConfig {
                        endpoint: std::env::var("COSMOS_RESOURCE_MANAGER_URL")
                            .unwrap_or_else(|_| "https://management.azure.com/".into()),
                        subscription_id: required_env("COSMOS_SUBSCRIPTION_ID")?,
                        resource_group: required_env("COSMOS_RESOURCE_GROUP")?,
                        account_name: required_env("COSMOS_ACCOUNT_NAME")?,
                        location: std::env::var("COSMOS_LOCATION").ok(),
                    },
                    credential()?,
                )?)
            } else {
                None
            };
            let merge = optional_bool("COSSPEC_LIVE_MERGE")?.unwrap_or(false);
            let consistency = required_env("COSSPEC_LIVE_CONSISTENCY")?;
            validate_consistency(&consistency)?;
            return Ok(ResolvedSource {
                endpoint,
                credential: auth,
                regions: if source == "deployment" {
                    required_env("COSSPEC_DEPLOYED_ACCOUNT_REGIONS")?
                        .split(';')
                        .map(|region| Region::from(region.to_owned()))
                        .collect()
                } else {
                    Vec::new()
                },
                consistency: Some(consistency),
                multi_write: None,
                manager,
                merge,
                local_auth_disabled: optional_bool("COSSPEC_LIVE_LOCAL_AUTH_DISABLED")?,
                selector: None,
                full_fidelity: None,
                secondary_key: None,
                settings,
                source: if source == "deployment" {
                    "deployment"
                } else {
                    "gateway_v2"
                },
            });
        }
        let config = config.ok_or("live account configuration is missing")?;
        let endpoint = match (&config.endpoint, &config.endpoint_env) {
            (Some(endpoint), None) => endpoint.clone(),
            (None, Some(name)) => required_env(name)?,
            _ => return Err("live account needs an endpoint reference".into()),
        };
        let (auth, manager) = match &config.auth {
            Some(LiveAuth::Key { key_env }) => {
                (Credential::Key(Secret::new(required_env(key_env)?)), None)
            }
            Some(LiveAuth::Entra) => {
                let credential = credential()?;
                let manager = azure_data_cosmos_test::resource_manager::resource_manager_from_env(
                    credential.clone(),
                )?;
                (Credential::Entra(credential), Some(manager))
            }
            None => return Err("live account needs an authentication reference".into()),
        };
        Ok(ResolvedSource {
            endpoint,
            credential: auth,
            regions: RegionMap::new(profile, |alias| config.regions.get(&alias).cloned())?
                .preferred(),
            consistency: None,
            multi_write: None,
            manager,
            merge: false,
            local_auth_disabled: None,
            selector: None,
            full_fidelity: None,
            secondary_key: None,
            settings: RemoteSettings::default(),
            source: "environment",
        })
    }
}

pub(super) struct ResolvedSource {
    pub endpoint: String,
    pub credential: Credential,
    pub regions: Vec<Region>,
    pub consistency: Option<String>,
    pub multi_write: Option<bool>,
    pub manager: Option<ResourceManager>,
    pub merge: bool,
    pub local_auth_disabled: Option<bool>,
    pub selector: Option<String>,
    pub full_fidelity: Option<bool>,
    pub secondary_key: Option<Secret>,
    pub settings: RemoteSettings,
    pub source: &'static str,
}

pub(super) fn validate_regions(regions: &[Region]) -> SpecResult {
    if regions.is_empty()
        || regions
            .iter()
            .any(|region| region.as_str().trim().is_empty())
    {
        return Err("account topology must contain nonempty regions".into());
    }
    for (index, region) in regions.iter().enumerate() {
        if regions[..index].contains(region) {
            return Err("account topology contains duplicate regions".into());
        }
    }
    Ok(())
}

fn validate_consistency(value: &str) -> SpecResult {
    if !matches!(
        value,
        "Strong" | "BoundedStaleness" | "Session" | "ConsistentPrefix" | "Eventual"
    ) {
        return Err("account consistency is not recognized".into());
    }
    Ok(())
}
