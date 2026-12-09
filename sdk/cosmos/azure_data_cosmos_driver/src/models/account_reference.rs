// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Account reference and authentication types.

use azure_core::credentials::{Secret, TokenCredential};
use std::{hash::Hash, sync::Arc};
use url::Url;

/// The identity of a Cosmos DB account, independent of its credentials.
///
/// Equality and hashing use the parsed [`Url`] only. Use this type to compare
/// resource account identity without retaining or inspecting credentials.
#[derive(Clone, Debug)]
pub struct AccountEndpoint(Url);

impl AccountEndpoint {
    /// Creates a new account endpoint from a URL.
    pub(crate) fn new(url: Url) -> Self {
        Self(url)
    }

    /// Returns the endpoint URL.
    pub fn url(&self) -> &Url {
        &self.0
    }

    /// Returns the host portion of the endpoint URL.
    ///
    /// Returns an empty string if the URL has no host (which shouldn't
    /// happen for valid Cosmos DB endpoints).
    pub(crate) fn host(&self) -> &str {
        self.0.host_str().unwrap_or("")
    }

    /// Returns the global database account name parsed from the endpoint hostname's first label.
    ///
    /// Returns `None` for emulator, IP literal, and custom-domain hosts. The parsed value is used
    /// as the RNTBD `GlobalDatabaseAccountName` metadata token on Gateway 2.0 requests; when it
    /// cannot be parsed, Gateway 2.0 requests fall back to standard Gateway for that account.
    pub(crate) fn global_database_account_name(&self) -> Option<String> {
        let host = self.host();
        if host.is_empty() {
            return None;
        }

        if host.starts_with(|c: char| c.is_ascii_digit()) || host.contains(':') {
            return None;
        }

        let (label, suffix) = host.split_once('.')?;
        if label.is_empty() || suffix.is_empty() {
            return None;
        }

        if !suffix.starts_with("documents.") {
            return None;
        }

        Some(label.to_owned())
    }

    /// Joins a resource path to this endpoint to create a full request URL.
    ///
    /// The path should be the resource path (e.g., "/dbs/mydb/colls/mycoll").
    /// Leading slashes in the path are handled correctly.
    pub(crate) fn join_path(&self, path: &str) -> Url {
        let mut url = self.0.clone();
        // Set the path, handling leading slash
        let normalized_path = if path.starts_with('/') {
            path.to_string()
        } else if path.is_empty() {
            String::new()
        } else {
            format!("/{}", path)
        };
        url.set_path(&normalized_path);
        url
    }
}

impl PartialEq for AccountEndpoint {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for AccountEndpoint {}

impl std::fmt::Display for AccountEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0.as_str())
    }
}

impl Hash for AccountEndpoint {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl From<Url> for AccountEndpoint {
    fn from(url: Url) -> Self {
        Self::new(url)
    }
}

impl TryFrom<&str> for AccountEndpoint {
    type Error = url::ParseError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        Ok(Self::new(Url::parse(value)?))
    }
}

impl From<&AccountReference> for AccountEndpoint {
    fn from(account: &AccountReference) -> Self {
        account.0.endpoint.clone()
    }
}

impl<'de> serde::Deserialize<'de> for AccountEndpoint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Url::parse(&s)
            .map(Self::new)
            .map_err(serde::de::Error::custom)
    }
}

/// Authentication options for connecting to a Cosmos DB account.
///
/// Either key-based authentication using a master key, or token-based
/// authentication using an Azure credential (e.g., managed identity, service principal).
#[derive(Clone)]
pub enum Credential {
    /// Key-based authentication using the account's primary or secondary master key.
    AccountKey(Secret),
    /// Token-based authentication using an Azure credential.
    TokenCredential(Arc<dyn TokenCredential>),
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::AccountKey(_) => f.debug_tuple("AccountKey").field(&"***").finish(),
            Self::TokenCredential(_) => f.debug_tuple("TokenCredential").field(&"...").finish(),
        }
    }
}

impl From<Secret> for Credential {
    fn from(key: Secret) -> Self {
        Self::AccountKey(key)
    }
}

impl From<Arc<dyn TokenCredential>> for Credential {
    fn from(credential: Arc<dyn TokenCredential>) -> Self {
        Self::TokenCredential(credential)
    }
}

/// A reference to a Cosmos DB account.
///
/// Contains the service endpoint and authentication credentials. Authentication
/// is required - use [`AccountReferenceBuilder`] to construct an instance.
///
/// # Examples
///
/// ```
/// use azure_data_cosmos_driver::models::AccountReference;
/// use url::Url;
///
/// // With master key authentication
/// let account = AccountReference::builder(
///     Url::parse("https://myaccount.documents.azure.com:443/").unwrap(),
/// )
/// .master_key("my-master-key")
/// .build()
/// .unwrap();
///
/// // Using the shorthand constructor
/// let account = AccountReference::with_account_key(
///     Url::parse("https://myaccount.documents.azure.com:443/").unwrap(),
///     "my-master-key",
/// );
/// ```
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct AccountReference(Arc<AccountReferenceInner>);

/// Shared state behind [`AccountReference`].
#[derive(Debug)]
struct AccountReferenceInner {
    /// The service endpoint URL (required).
    endpoint: AccountEndpoint,
    /// Authentication credentials (required).
    credential: Credential,
    /// Fallback endpoints tried when the primary endpoint is unavailable.
    backup_endpoints: Vec<Url>,
}

// Manual PartialEq implementation because Credential contains Arc<dyn TokenCredential>
// which doesn't implement PartialEq. We compare by endpoint only — credential and
// backup_endpoints are intentionally excluded. Backup endpoints are a bootstrap
// configuration concern, not an identity concern: the same account should reuse
// its driver regardless of how it was bootstrapped.
impl PartialEq for AccountReference {
    fn eq(&self, other: &Self) -> bool {
        // Fast path: clones of the same account share one allocation.
        Arc::ptr_eq(&self.0, &other.0) || self.0.endpoint == other.0.endpoint
    }
}

impl Eq for AccountReference {}

// Manual Hash implementation to match PartialEq (compares by endpoint only).
impl std::hash::Hash for AccountReference {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.endpoint.hash(state);
    }
}

impl AccountReference {
    pub(crate) fn account_endpoint(&self) -> &AccountEndpoint {
        &self.0.endpoint
    }

    /// Creates a new builder for an account reference.
    ///
    /// Use this to construct an `AccountReference` with the required authentication.
    pub fn builder(endpoint: Url) -> AccountReferenceBuilder {
        AccountReferenceBuilder::new(endpoint)
    }

    /// Creates a new account reference with account key authentication.
    ///
    /// This is a convenience method for the common case of key-based auth.
    pub fn with_account_key(endpoint: Url, key: impl Into<Secret>) -> Self {
        Self(Arc::new(AccountReferenceInner {
            endpoint: AccountEndpoint::from(endpoint),
            credential: Credential::AccountKey(key.into()),
            backup_endpoints: Vec::new(),
        }))
    }

    /// Creates a new account reference with token credential authentication.
    ///
    /// This is a convenience method for token-based auth (e.g., managed identity).
    pub fn with_credential(endpoint: Url, credential: Arc<dyn TokenCredential>) -> Self {
        Self(Arc::new(AccountReferenceInner {
            endpoint: AccountEndpoint::from(endpoint),
            credential: Credential::TokenCredential(credential),
            backup_endpoints: Vec::new(),
        }))
    }

    /// Returns the service endpoint URL.
    pub fn endpoint(&self) -> &Url {
        self.0.endpoint.url()
    }

    /// Returns the authentication options.
    ///
    /// Authentication is always present - it's required during construction.
    pub fn auth(&self) -> &Credential {
        &self.0.credential
    }

    /// Returns the backup endpoints.
    ///
    /// These are fallback endpoints tried when the primary endpoint is unavailable.
    pub fn backup_endpoints(&self) -> &[Url] {
        &self.0.backup_endpoints
    }

    /// Returns a new `AccountReference` with the given backup endpoints.
    ///
    /// This is a post-construction transformation for use when the account
    /// was created via a convenience constructor ([`with_account_key()`](Self::with_account_key),
    /// [`with_credential()`](Self::with_credential)) and backup endpoints need to be attached without
    /// going through the full builder.
    ///
    /// Existing clones of this account are unaffected.
    pub fn with_backup_endpoints(mut self, endpoints: Vec<Url>) -> Self {
        match Arc::get_mut(&mut self.0) {
            // Sole owner (the common case: an account built by a convenience
            // constructor and immediately given backup endpoints) — update in place.
            Some(inner) => inner.backup_endpoints = endpoints,
            // Shared with other handles — copy-on-write so they keep their state.
            None => {
                self.0 = Arc::new(AccountReferenceInner {
                    endpoint: self.0.endpoint.clone(),
                    credential: self.0.credential.clone(),
                    backup_endpoints: endpoints,
                })
            }
        }
        self
    }
}

/// Builder for constructing an [`AccountReference`].
///
/// Authentication must be configured before calling `build()`.
///
/// # Example
///
/// ```
/// use azure_data_cosmos_driver::models::AccountReference;
/// use url::Url;
///
/// let account = AccountReference::builder(
///     Url::parse("https://myaccount.documents.azure.com:443/").unwrap(),
/// )
/// .master_key("my-master-key")
/// .build()
/// .unwrap();
/// ```
#[derive(Debug)]
#[non_exhaustive]
pub struct AccountReferenceBuilder {
    endpoint: AccountEndpoint,
    credential: Option<Credential>,
    backup_endpoints: Vec<Url>,
}

impl AccountReferenceBuilder {
    /// Creates a new builder with the specified endpoint.
    pub fn new(endpoint: Url) -> Self {
        Self {
            endpoint: AccountEndpoint::from(endpoint),
            credential: None,
            backup_endpoints: Vec::new(),
        }
    }

    /// Sets the service endpoint URL.
    pub fn endpoint(mut self, endpoint: Url) -> Self {
        self.endpoint = AccountEndpoint::from(endpoint);
        self
    }

    /// Sets master key authentication.
    pub fn master_key(mut self, key: impl Into<Secret>) -> Self {
        self.credential = Some(Credential::AccountKey(key.into()));
        self
    }

    /// Sets token credential authentication.
    pub fn credential(mut self, credential: Arc<dyn TokenCredential>) -> Self {
        self.credential = Some(Credential::TokenCredential(credential));
        self
    }

    /// Sets authentication options directly.
    pub fn auth(mut self, credential: Credential) -> Self {
        self.credential = Some(credential);
        self
    }

    /// Sets backup endpoints for fallback when the primary endpoint is unavailable.
    pub fn with_backup_endpoints(mut self, endpoints: Vec<Url>) -> Self {
        self.backup_endpoints = endpoints;
        self
    }

    /// Builds the account reference.
    ///
    /// # Errors
    ///
    /// Returns an error if authentication has not been configured.
    pub fn build(self) -> crate::error::Result<AccountReference> {
        let credential = self.credential.ok_or_else(|| {
            crate::error::CosmosError::builder().with_status(crate::error::CosmosStatus::new(azure_core::http::StatusCode::BadRequest)).with_message("Authentication is required. Use master_key() or credential() to set credentials.").build()
        })?;

        Ok(AccountReference(Arc::new(AccountReferenceInner {
            endpoint: self.endpoint,
            credential,
            backup_endpoints: self.backup_endpoints,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_endpoint_join_path_with_leading_slash() {
        let endpoint =
            AccountEndpoint::try_from("https://myaccount.documents.azure.com:443/").unwrap();
        let url = endpoint.join_path("/dbs/mydb/colls/mycoll");
        assert_eq!(url.path(), "/dbs/mydb/colls/mycoll");
        assert_eq!(url.host_str(), Some("myaccount.documents.azure.com"));
    }

    #[test]
    fn account_endpoint_join_path_without_leading_slash() {
        let endpoint =
            AccountEndpoint::try_from("https://myaccount.documents.azure.com:443/").unwrap();
        let url = endpoint.join_path("dbs/mydb/colls/mycoll");
        assert_eq!(url.path(), "/dbs/mydb/colls/mycoll");
    }

    #[test]
    fn account_endpoint_join_path_empty() {
        let endpoint =
            AccountEndpoint::try_from("https://myaccount.documents.azure.com:443/").unwrap();
        let url = endpoint.join_path("");
        // Empty path is normalized to "/" by the URL library
        assert_eq!(url.path(), "/");
    }

    #[test]
    fn account_endpoint_host() {
        let endpoint =
            AccountEndpoint::try_from("https://myaccount.documents.azure.com:443/").unwrap();
        assert_eq!(endpoint.host(), "myaccount.documents.azure.com");
    }

    #[test]
    fn global_database_account_name_extracts_only_cosmos_hosts() {
        let cases = [
            ("https://myaccount.documents.azure.com/", Some("myaccount")),
            (
                "https://my-account-123.documents.azure.com/",
                Some("my-account-123"),
            ),
            ("https://myacct.documents.azure.us/", Some("myacct")),
            ("https://myacct.documents.azure.cn:443/", Some("myacct")),
            ("https://localhost:8081/", None),
            ("https://127.0.0.1:8081/", None),
            ("https://[::1]:8081/", None),
            ("https://my.custom.domain/", None),
            ("https://example.com/", None),
        ];

        for (url, expected) in cases {
            let endpoint = AccountEndpoint::try_from(url).unwrap();
            assert_eq!(
                endpoint.global_database_account_name().as_deref(),
                expected,
                "unexpected account name for {url}"
            );
        }
    }

    #[test]
    fn builder_with_master_key() {
        let account =
            AccountReference::builder(Url::parse("https://test.documents.azure.com:443/").unwrap())
                .master_key("my-secret-key")
                .build()
                .unwrap();

        match account.auth() {
            Credential::AccountKey(key) => assert_eq!(key.secret(), "my-secret-key"),
            _ => panic!("Expected AccountKey auth"),
        }
    }

    #[test]
    fn builder_requires_auth() {
        let result =
            AccountReference::builder(Url::parse("https://test.documents.azure.com:443/").unwrap())
                .build();

        assert!(result.is_err());
    }

    #[test]
    fn builder_endpoint_setter_uses_url() {
        let account = AccountReference::builder(
            Url::parse("https://initial.documents.azure.com:443/").unwrap(),
        )
        .endpoint(Url::parse("https://override.documents.azure.com:443/").unwrap())
        .master_key("my-secret-key")
        .build()
        .unwrap();

        assert_eq!(
            account.endpoint().as_str(),
            "https://override.documents.azure.com/"
        );
    }

    #[test]
    fn shorthand_with_master_key() {
        let account = AccountReference::with_account_key(
            Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "my-secret-key",
        );

        match account.auth() {
            Credential::AccountKey(key) => assert_eq!(key.secret(), "my-secret-key"),
            _ => panic!("Expected AccountKey auth"),
        }
    }

    #[test]
    fn account_endpoint_deserialize_valid_url() {
        let endpoint: AccountEndpoint =
            serde_json::from_str(r#""https://myaccount.documents.azure.com:443/""#).unwrap();
        assert_eq!(endpoint.host(), "myaccount.documents.azure.com");
    }

    #[test]
    fn account_endpoint_deserialize_invalid_url() {
        let result: serde_json::Result<AccountEndpoint> =
            serde_json::from_str(r#""not a valid url""#);
        assert!(result.is_err());
    }

    #[test]
    fn account_reference_equality_ignores_auth() {
        let account1 = AccountReference::with_account_key(
            Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "key1",
        );

        let account2 = AccountReference::with_account_key(
            Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "key2",
        );

        // Same endpoint, different keys - should be equal
        assert_eq!(account1, account2);
    }

    #[test]
    fn shorthand_has_empty_backup_endpoints() {
        let account = AccountReference::with_account_key(
            Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "key",
        );
        assert!(account.backup_endpoints().is_empty());
    }

    #[test]
    fn builder_sets_backup_endpoints() {
        let backup = vec![
            Url::parse("https://backup1.documents.azure.com:443/").unwrap(),
            Url::parse("https://backup2.documents.azure.com:443/").unwrap(),
        ];
        let account =
            AccountReference::builder(Url::parse("https://test.documents.azure.com:443/").unwrap())
                .master_key("key")
                .with_backup_endpoints(backup.clone())
                .build()
                .unwrap();

        assert_eq!(account.backup_endpoints(), &backup);
    }

    #[test]
    fn builder_default_backup_endpoints_is_empty() {
        let account =
            AccountReference::builder(Url::parse("https://test.documents.azure.com:443/").unwrap())
                .master_key("key")
                .build()
                .unwrap();

        assert!(account.backup_endpoints().is_empty());
    }

    #[test]
    fn with_backup_endpoints_updates_sole_owner_in_place() {
        let account = AccountReference::with_account_key(
            Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "key",
        );
        let backup = vec![Url::parse("https://backup.documents.azure.com:443/").unwrap()];

        let updated = account.with_backup_endpoints(backup.clone());

        assert_eq!(updated.backup_endpoints(), &backup);
    }

    #[test]
    fn with_backup_endpoints_does_not_affect_existing_clones() {
        let original = AccountReference::with_account_key(
            Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "key",
        );
        let backup = vec![Url::parse("https://backup.documents.azure.com:443/").unwrap()];

        // `original` is still alive, so the state is shared and this must copy-on-write.
        let updated = original.clone().with_backup_endpoints(backup.clone());

        assert_eq!(updated.backup_endpoints(), &backup);
        assert!(
            original.backup_endpoints().is_empty(),
            "the shared path must not mutate state observed by existing clones"
        );
    }
}
