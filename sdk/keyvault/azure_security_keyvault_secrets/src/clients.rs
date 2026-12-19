// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Clients used to communicate with the service.
use crate::authorizer::KeyVaultAuthorizer;
#[cfg(all(feature = "test", feature = "unstable_fake"))]
pub use crate::generated::clients::fake;
pub use crate::generated::clients::SecretClient;
use crate::generated::clients::DEFAULT_API_VERSION;
use azure_core::{
    credentials::TokenCredential,
    fmt::SafeDebug,
    http::{
        policies::{auth::BearerTokenAuthorizationPolicy, Policy},
        ClientOptions, Pipeline, Url,
    },
    tracing, Result,
};
use std::sync::Arc;

/// Options used when creating a [`SecretClient`]
#[derive(Clone, SafeDebug)]
pub struct SecretClientOptions {
    /// The API version to use for this operation.
    pub api_version: String,
    /// Allows customization of the client.
    pub client_options: ClientOptions,
    /// Controls whether the client requires the resource specified in authentication
    /// challenges to match the Key Vault or Managed HSM domain. True by default.
    /// Disabling this option does not allow requests to a different origin from the configured endpoint.
    pub verify_challenge_resource: Option<bool>,
}

impl Default for SecretClientOptions {
    fn default() -> Self {
        Self {
            api_version: String::from(DEFAULT_API_VERSION),
            client_options: ClientOptions::default(),
            verify_challenge_resource: Some(true),
        }
    }
}

impl SecretClient {
    /// Creates a new SecretClient, using Entra ID authentication.
    ///
    /// # Arguments
    ///
    /// * `endpoint` - Service host. Requests, including paging continuations, must use the same scheme, host, and port.
    /// * `credential` - An implementation of [`TokenCredential`](azure_core::credentials::TokenCredential) that can provide an
    ///   Entra ID token to use when authenticating.
    /// * `options` - Optional configuration for the client.
    #[tracing::new("KeyVault")]
    pub fn new(
        endpoint: &str,
        credential: Arc<dyn TokenCredential>,
        options: Option<SecretClientOptions>,
    ) -> Result<Self> {
        let options = options.unwrap_or_default();
        let endpoint = Url::parse(endpoint)?;
        if !endpoint.scheme().starts_with("http") {
            return Err(azure_core::Error::with_message(
                azure_core::error::ErrorKind::Other,
                format!("{endpoint} must use http(s)"),
            ));
        }
        let authorizer = KeyVaultAuthorizer::new(
            endpoint.clone(),
            options.verify_challenge_resource.unwrap_or(true),
        );
        let auth_policy: Arc<dyn Policy> = Arc::new(
            BearerTokenAuthorizationPolicy::new(credential, Vec::<String>::new())
                .with_on_request(authorizer.clone())
                .with_on_challenge(authorizer.clone())
                .with_options((&options.client_options).into()),
        );
        Ok(Self {
            endpoint,
            api_version: options.api_version,
            pipeline: Pipeline::new(
                option_env!("CARGO_PKG_NAME"),
                option_env!("CARGO_PKG_VERSION"),
                options.client_options,
                vec![authorizer],
                vec![auth_policy],
                None,
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Arc, Result, SecretClient, SecretClientOptions};
    use crate::models::SecretClientListSecretPropertiesOptions;
    use azure_core::{
        error::ErrorKind,
        http::{
            headers::{Headers, AUTHORIZATION, WWW_AUTHENTICATE},
            pager::{PagerContinuation, PagerOptions},
            AsyncRawResponse, ClientOptions, StatusCode, Transport,
        },
        Bytes,
    };
    use azure_core_test::{credentials::MockCredential, http::MockHttpClient};
    use futures::{FutureExt as _, TryStreamExt as _};
    use std::sync::atomic::{AtomicUsize, Ordering};

    // cspell:ignore skiptoken
    const LIST_SECRET_PROPERTIES_RESPONSE: &[u8] =
        br#"{"nextLink":"/secrets?api-version=2025-07-01&skiptoken=page-2","value":[]}"#;

    fn continuation_options(
        continuation: PagerContinuation,
    ) -> SecretClientListSecretPropertiesOptions<'static> {
        SecretClientListSecretPropertiesOptions {
            method_options: PagerOptions {
                continuation: Some(continuation),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn fresh_pager_rejects_other_origins_before_transport() -> Result<()> {
        for verify_challenge_resource in [true, false] {
            let calls = Arc::new(AtomicUsize::new(0));
            let transport = Transport::new(Arc::new(MockHttpClient::new({
                let calls = Arc::clone(&calls);
                move |_| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    panic!("cross-origin requests must not reach the transport");
                }
            })));
            let client = SecretClient::new(
                "https://example.vault.azure.net",
                MockCredential::new()?,
                Some(SecretClientOptions {
                    verify_challenge_resource: Some(verify_challenge_resource),
                    client_options: ClientOptions {
                        transport: Some(transport),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            )?;

            for continuation in [
                PagerContinuation::Link("https://other.vault.azure.net/secrets".parse().unwrap()),
                PagerContinuation::Token("https://other.vault.azure.net/secrets".to_string()),
            ] {
                let mut pager = client
                    .list_secret_properties(Some(continuation_options(continuation)))?
                    .into_pages();
                let err = pager.try_next().await.expect_err("origin must be rejected");
                assert!(matches!(err.kind(), ErrorKind::Other));
                assert!(err.to_string().contains("origin"));
            }
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn warmed_pager_rejects_other_origins_without_sending_authorization() -> Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let transport = Transport::new(Arc::new(MockHttpClient::new({
            let calls = Arc::clone(&calls);
            move |req| {
                assert_eq!(req.url().host_str(), Some("example.vault.azure.net"));
                let attempt = calls.fetch_add(1, Ordering::SeqCst);
                let authorized = req.headers().get_str(&AUTHORIZATION).is_ok();
                async move {
                    if attempt == 0 {
                        assert!(!authorized);
                        let mut headers = Headers::new();
                        headers.insert(
                            WWW_AUTHENTICATE,
                            r#"Bearer resource="https://vault.azure.net""#,
                        );
                        Ok(AsyncRawResponse::from_bytes(
                            StatusCode::Unauthorized,
                            headers,
                            Bytes::new(),
                        ))
                    } else {
                        assert!(authorized);
                        Ok(AsyncRawResponse::from_bytes(
                            StatusCode::Ok,
                            Headers::new(),
                            Bytes::from_static(br#"{"value":[]}"#),
                        ))
                    }
                }
                .boxed()
            }
        })));
        let client = SecretClient::new(
            "https://example.vault.azure.net",
            MockCredential::new()?,
            Some(SecretClientOptions {
                client_options: ClientOptions {
                    transport: Some(transport),
                    ..Default::default()
                },
                ..Default::default()
            }),
        )?;

        let mut pager = client.list_secret_properties(None)?.into_pages();
        assert!(pager.try_next().await?.is_some());
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        for continuation in [
            PagerContinuation::Link("https://other.vault.azure.net/secrets".parse().unwrap()),
            PagerContinuation::Token("https://other.vault.azure.net/secrets".to_string()),
        ] {
            let mut pager = client
                .list_secret_properties(Some(continuation_options(continuation)))?
                .into_pages();
            let err = pager.try_next().await.expect_err("origin must be rejected");
            assert!(matches!(err.kind(), ErrorKind::Other));
            assert!(err.to_string().contains("origin"));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn list_secret_properties_keeps_body_for_into_model() -> Result<()> {
        let mock_client = Arc::new(MockHttpClient::new(|req| {
            assert_eq!(req.url().path(), "/secrets");
            async move {
                Ok(AsyncRawResponse::from_bytes(
                    StatusCode::Ok,
                    Headers::new(),
                    Bytes::from_static(LIST_SECRET_PROPERTIES_RESPONSE),
                ))
            }
            .boxed()
        }));
        let credential = MockCredential::new()?;
        let client = SecretClient::new(
            "https://example.vault.azure.net",
            credential,
            Some(SecretClientOptions {
                client_options: ClientOptions {
                    transport: Some(Transport::new(mock_client)),
                    ..Default::default()
                },
                ..Default::default()
            }),
        )?;

        let mut pager = client.list_secret_properties(None)?.into_pages();
        let page = pager.try_next().await?.expect("expected a page");

        assert_eq!(
            pager.continuation().map(AsRef::as_ref),
            Some("https://example.vault.azure.net/secrets?api-version=2025-07-01&skiptoken=page-2")
        );
        let continuation = pager.continuation().cloned();

        let page = page.into_model()?;
        assert_eq!(
            page.next_link.as_deref(),
            Some("/secrets?api-version=2025-07-01&skiptoken=page-2")
        );
        assert!(page.value.is_empty());
        assert!(pager.try_next().await?.is_some());

        let mut resumed = client
            .list_secret_properties(Some(SecretClientListSecretPropertiesOptions {
                method_options: PagerOptions {
                    continuation,
                    ..Default::default()
                },
                ..Default::default()
            }))?
            .into_pages();
        assert!(resumed.try_next().await?.is_some());

        Ok(())
    }
}
