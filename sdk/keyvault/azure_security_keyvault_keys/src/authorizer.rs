// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Apply changes to this file to the copy in each Key Vault crate. These copies must be identical.

use async_lock::RwLock;
use async_trait::async_trait;
use azure_core::{
    credentials::TokenRequestOptions,
    error::{Error, ErrorKind},
    http::{
        headers::{Headers, CONTENT_LENGTH, CONTENT_TYPE, WWW_AUTHENTICATE},
        policies::auth::{Authorizer, OnChallenge, OnRequest},
        Body, Context, Request, Url,
    },
    Result,
};
use std::sync::Arc;

/// Discovers authentication parameters from a Key Vault by sending the client's first request without
/// authorization to prompt an authentication challenge.
#[derive(Debug)]
pub(crate) struct KeyVaultAuthorizer {
    challenge: RwLock<Option<CachedChallenge>>,
    verify_challenge_resource: bool,
}

#[derive(Debug)]
struct CachedChallenge {
    origin: String,
    scope: String,
}

impl CachedChallenge {
    fn verify_origin(&self, url: &Url) -> Result<()> {
        if self.origin != url.origin().ascii_serialization() {
            return Err(Error::with_message(
                ErrorKind::Other,
                "request origin does not match the Key Vault authentication challenge origin",
            ));
        }
        Ok(())
    }
}

impl KeyVaultAuthorizer {
    pub fn new(verify_challenge_resource: bool) -> Arc<Self> {
        Arc::new(Self {
            challenge: RwLock::new(None),
            verify_challenge_resource,
        })
    }

    async fn cache_challenge(&self, url: &Url, scope: String) -> Result<()> {
        let mut challenge = self.challenge.write().await;
        // Two initial requests can be challenged before either response is cached.
        if let Some(cached) = challenge.as_mut() {
            cached.verify_origin(url)?;
            cached.scope = scope;
        } else {
            *challenge = Some(CachedChallenge {
                origin: url.origin().ascii_serialization(),
                scope,
            });
        }
        Ok(())
    }

    // Parses authentication parameters from a Key Vault authentication challenge.
    //
    // Example challenges:
    //   Bearer authorization="https://login.microsoftonline.com/tenant", scope="https://vault.azure.net/.default"
    //   Bearer authorization="https://login.microsoftonline.com/tenant", resource="https://vault.azure.net"
    fn parse_scope_from_challenge(challenge: &str) -> Result<String> {
        for (i, _) in challenge.match_indices(r#"=""#) {
            if let Some(sub) = challenge.get(i.saturating_sub(8)..i) {
                if sub.ends_with("scope") || sub == "resource" {
                    let value_start = i + 2;
                    if let Some(end) = challenge[value_start..].find('"') {
                        let value = &challenge[value_start..value_start + end];
                        if value.is_empty() {
                            break;
                        }
                        return Ok(if sub.ends_with("scope") {
                            value.to_string()
                        } else {
                            format!("{value}/.default")
                        });
                    }
                }
            }
        }

        Err(Error::with_message(
            ErrorKind::DataConversion,
            format!("no scope or resource in authentication challenge: {challenge}"),
        ))
    }
}

#[async_trait]
impl OnRequest for KeyVaultAuthorizer {
    /// Runs on each request before it is sent.
    ///
    /// When authentication parameters have previously been discovered, this function authorizes the request
    /// normally. When authentication parameters aren't known, for example because the client hasn't sent a
    /// request to Key Vault, this function removes the request body and stores it in the Context so
    /// [`Self::on_challenge`] can restore it after authenticating. Removing the body in this case is important
    /// because the request is certain to fail due to its lack of authorization and because Key Vault supports
    /// an authentication scheme that protects request body data. Azure SDK clients don't support this scheme
    /// but must avoid sending unprotected data to a vault that requires it.
    async fn on_request(
        &self,
        ctx: &mut Context,
        request: &mut Request,
        authorizer: &dyn Authorizer,
    ) -> azure_core::Result<()> {
        let scope = {
            let challenge = self.challenge.read().await;
            if let Some(cached) = challenge.as_ref() {
                cached.verify_origin(request.url())?;
                // Release the read lock before awaiting credential I/O.
                Some(cached.scope.clone())
            } else {
                None
            }
        };
        if let Some(scope) = scope.filter(|scope| !scope.is_empty()) {
            authorizer
                .authorize(
                    request,
                    &[scope.as_str()],
                    TokenRequestOptions {
                        method_options: azure_core::http::ClientMethodOptions {
                            context: ctx.to_owned(),
                        },
                    },
                )
                .await
        } else {
            if request.body().is_empty() != Some(true) {
                let body = request.body_mut().take();
                ctx.insert(body);
                let headers = request.headers_mut();
                headers.remove(CONTENT_LENGTH);
                headers.remove(CONTENT_TYPE);
            }
            Ok(())
        }
    }
}

#[async_trait]
impl OnChallenge for KeyVaultAuthorizer {
    /// Runs when a request receives an authentication challenge.
    ///
    /// This function extracts authentication parameters from the challenge, restores the body
    /// saved by [`Self::on_request`], if any, and authorizes the request.
    async fn on_challenge(
        &self,
        context: &Context,
        request: &mut Request,
        authorizer: &dyn Authorizer,
        headers: &Headers,
    ) -> Result<()> {
        let challenge = headers.get_str(&WWW_AUTHENTICATE)?;
        let scope = KeyVaultAuthorizer::parse_scope_from_challenge(challenge)?;
        if self.verify_challenge_resource {
            // the challenge resource's host must match the requested domain's host
            let challenge_url = Url::parse(&scope).map_err(|_| {
                Error::with_message(
                    ErrorKind::DataConversion,
                    format!("invalid audience in challenge: {challenge}"),
                )
            })?;
            let challenge_host = challenge_url.host_str().ok_or_else(|| {
                Error::with_message(
                    ErrorKind::DataConversion,
                    format!("invalid audience in challenge: {challenge}"),
                )
            })?;
            let request_host = request.url().host_str().ok_or_else(|| {
                // should be impossible because the client already sent the request and received a response
                Error::with_message(
                    ErrorKind::DataConversion,
                    format!("invalid request URL: {}", request.url()),
                )
            })?;
            if !request_host.ends_with(format!(".{challenge_host}").as_str()) {
                return Err(Error::with_message(
                    ErrorKind::Other,
                    format!(
                            "challenge resource '{scope}' doesn't match the requested domain '{request_host}'. Set verify_challenge_resource in client options to disable this validation if necessary. See https://aka.ms/azsdk/blog/vault-uri for more information`"
                )));
            }
        }
        self.cache_challenge(request.url(), scope.clone()).await?;
        if let Some(saved_body) = context.value::<Body>() {
            request.set_body(saved_body);
            request.insert_header(
                CONTENT_LENGTH,
                saved_body
                    .len()
                    .ok_or_else(|| Error::with_message(ErrorKind::Io, "length unknown"))?
                    .to_string(),
            );
            request.insert_header(CONTENT_TYPE, "application/json");
        }
        let options = TokenRequestOptions {
            method_options: azure_core::http::ClientMethodOptions {
                context: context.to_owned(),
            },
        };
        authorizer
            .authorize(request, &[scope.as_str()], options)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use azure_core::{
        credentials::{AccessToken, Secret, TokenCredential, TokenRequestOptions},
        http::{
            headers::{HeaderName, Headers, WWW_AUTHENTICATE},
            policies::{auth::BearerTokenAuthorizationPolicy, Policy},
            AsyncRawResponse, Context, Method, Pipeline, Request, StatusCode, Transport, Url,
        },
        time::{Duration, OffsetDateTime},
        Bytes,
    };
    use azure_core_test::http::MockHttpClient;
    use futures::FutureExt;
    use serde_json::json;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    };
    use tokio::sync::Notify;

    #[derive(Clone, Debug)]
    struct MockCredential {
        calls: Arc<AtomicUsize>,
        expected_scope: String,
        tokens: Arc<[AccessToken]>,
    }

    impl MockCredential {
        fn new(tokens: Vec<AccessToken>, expected_scope: String) -> Self {
            Self {
                calls: Arc::new(AtomicUsize::new(0)),
                expected_scope,
                tokens: tokens.into(),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl TokenCredential for MockCredential {
        async fn get_token(
            &self,
            scopes: &[&str],
            _: Option<TokenRequestOptions<'_>>,
        ) -> azure_core::Result<AccessToken> {
            let index = self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(
                scopes,
                [self.expected_scope.as_str()],
                "unexpected scopes in token request"
            );
            self.tokens.get(index).cloned().ok_or_else(|| {
                azure_core::Error::with_message(
                    azure_core::error::ErrorKind::Credential,
                    "no more mock tokens",
                )
            })
        }
    }

    #[derive(Debug)]
    struct BlockingCredential {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl TokenCredential for BlockingCredential {
        async fn get_token(
            &self,
            scopes: &[&str],
            _: Option<TokenRequestOptions<'_>>,
        ) -> azure_core::Result<AccessToken> {
            assert_eq!(scopes, ["https://a.b/.default"]);
            self.entered.notify_one();
            self.release.notified().await;
            Ok(AccessToken {
                token: Secret::new("token".to_string()),
                expires_on: OffsetDateTime::now_utc() + Duration::seconds(3600),
            })
        }
    }

    #[test]
    fn empty_challenge_values_are_rejected() {
        for challenge in [
            r#"Bearer authorization="https://login.microsoftonline.com/tenant", scope="""#,
            r#"Bearer authorization="https://login.microsoftonline.com/tenant", resource="""#,
            r#"Bearer authorization="https://login.microsoftonline.com/tenant", scope="", resource="https://a.b""#,
        ] {
            assert!(KeyVaultAuthorizer::parse_scope_from_challenge(challenge).is_err());
        }
    }

    #[tokio::test]
    async fn challenge_retries_with_original_body() {
        let expected_body = json!({
            "value": "secret-value",
        })
        .to_string();
        let expected_bytes = Bytes::from(expected_body.clone());

        let observed_bodies = Arc::new(Mutex::new(Vec::new()));
        let requests = Arc::new(AtomicUsize::new(0));

        let transport = Transport::new(Arc::new(MockHttpClient::new({
            let observed_bodies = Arc::clone(&observed_bodies);
            let requests = Arc::clone(&requests);
            move |req| {
                let observed_bodies = Arc::clone(&observed_bodies);
                let attempts = Arc::clone(&requests);
                async move {
                    let body_bytes = Bytes::from(req.body());
                    observed_bodies
                        .lock()
                        .expect("failed to lock observed bodies")
                        .push(body_bytes);

                    let attempt = attempts.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        assert_eq!(req.body().is_empty(), Some(true), "first request should have empty body");
                        let mut headers = Headers::new();
                        headers.insert(WWW_AUTHENTICATE, r#"Bearer authorization="https://login.microsoftonline.com/tenant", resource="https://a.b""#);
                        Ok(AsyncRawResponse::from_bytes(
                            StatusCode::Unauthorized,
                            headers,
                            Bytes::new(),
                        ))
                    } else {
                        Ok(AsyncRawResponse::from_bytes(
                            StatusCode::Ok,
                            Headers::new(),
                            Bytes::new(),
                        ))
                    }
                }
                .boxed()
            }
        })));

        let mock_credential = Arc::new(MockCredential::new(
            vec![AccessToken {
                token: Secret::new("token".to_string()),
                expires_on: OffsetDateTime::now_utc() + Duration::seconds(600),
            }],
            "https://a.b/.default".to_string(),
        ));

        let authorizer = KeyVaultAuthorizer::new(true);
        let auth_policy: Arc<dyn Policy> = Arc::new(
            BearerTokenAuthorizationPolicy::new(mock_credential.clone(), Vec::<String>::new())
                .with_on_request(authorizer.clone())
                .with_on_challenge(authorizer),
        );

        let client_options = azure_core::http::ClientOptions {
            transport: Some(transport),
            ..Default::default()
        };

        let pipeline = Pipeline::new(
            option_env!("CARGO_PKG_NAME"),
            option_env!("CARGO_PKG_VERSION"),
            client_options,
            Vec::default(),
            vec![auth_policy],
            None,
        );

        let endpoint = Url::parse("https://vault.a.b").expect("valid url");
        let mut request = Request::new(endpoint, Method::Put);
        request.insert_header("content-type", "application/json");
        request.set_body(expected_bytes.clone());

        pipeline
            .send(&Context::default(), &mut request, None)
            .await
            .expect("request should succeed");

        assert_eq!(
            requests.load(Ordering::SeqCst),
            2,
            "expected retry after challenge"
        );
        assert_eq!(
            mock_credential.call_count(),
            1,
            "credential should be called once (during challenge)"
        );

        let bodies = observed_bodies
            .lock()
            .expect("failed to lock observed bodies for assertion");
        assert_eq!(bodies.len(), 2, "transport should observe two requests");
        assert_eq!(
            &bodies[0],
            &Bytes::new(),
            "first request body should be empty"
        );
        assert_eq!(
            &bodies[1], &expected_bytes,
            "second request should have the expected body"
        );
    }

    #[tokio::test]
    async fn challenge_resource_verification() {
        let mock_credential = Arc::new(MockCredential::new(
            vec![AccessToken {
                token: Secret::new("token".to_string()),
                expires_on: OffsetDateTime::now_utc() + Duration::seconds(3600),
            }],
            "https://a.b/.default".to_string(),
        ));

        let transport = Transport::new(Arc::new(MockHttpClient::new({
            move |_| {
                async move {
                    let mut headers = Headers::new();
                    headers.insert(WWW_AUTHENTICATE, r#"Bearer authorization="https://login.microsoftonline.com/tenant", resource="https://a.b""#);
                    Ok(AsyncRawResponse::from_bytes(
                        StatusCode::Unauthorized,
                        headers,
                        Bytes::new(),
                    ))
                }
                .boxed()
            }
        })));
        let client_options = azure_core::http::ClientOptions {
            transport: Some(transport),
            ..Default::default()
        };

        let authorizer = KeyVaultAuthorizer::new(true);
        let auth_policy: Arc<dyn Policy> = Arc::new(
            BearerTokenAuthorizationPolicy::new(mock_credential.clone(), Vec::<String>::new())
                .with_on_request(authorizer.clone())
                .with_on_challenge(authorizer),
        );
        let pipeline = Pipeline::new(
            option_env!("CARGO_PKG_NAME"),
            option_env!("CARGO_PKG_VERSION"),
            client_options,
            Vec::default(),
            vec![auth_policy],
            None,
        );

        let mut request = Request::new(
            Url::parse("https://vault.c.d/keys/foo").unwrap(),
            Method::Get,
        );
        let err = pipeline
            .send(&Context::default(), &mut request, None)
            .await
            .unwrap_err();
        match err.kind() {
            ErrorKind::Other => {
                let inner_message = err.into_inner().unwrap().to_string();
                assert!(inner_message.contains("https://aka.ms/azsdk/blog/vault-uri"));
            }
            _ => panic!("unexpected error kind: {err:?}"),
        }
    }

    #[tokio::test]
    async fn rejected_challenge_is_not_cached() {
        let mock_credential = Arc::new(MockCredential::new(
            vec![AccessToken {
                token: Secret::new("token".to_string()),
                expires_on: OffsetDateTime::now_utc() + Duration::seconds(3600),
            }],
            "https://a.b/.default".to_string(),
        ));
        let requests = Arc::new(AtomicUsize::new(0));
        let transport = Transport::new(Arc::new(MockHttpClient::new({
            let requests = Arc::clone(&requests);
            move |req| {
                let requests = Arc::clone(&requests);
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    assert!(
                        req.headers()
                            .get_str(&HeaderName::from_static("authorization"))
                            .is_err(),
                        "rejected challenge must not authorize later requests"
                    );
                    assert_eq!(req.body().is_empty(), Some(true), "request body should be stripped");

                    let mut headers = Headers::new();
                    headers.insert(WWW_AUTHENTICATE, r#"Bearer authorization="https://login.microsoftonline.com/tenant", resource="https://a.b""#);
                    Ok(AsyncRawResponse::from_bytes(
                        StatusCode::Unauthorized,
                        headers,
                        Bytes::new(),
                    ))
                }
                .boxed()
            }
        })));
        let client_options = azure_core::http::ClientOptions {
            transport: Some(transport),
            ..Default::default()
        };

        let authorizer = KeyVaultAuthorizer::new(true);
        let auth_policy: Arc<dyn Policy> = Arc::new(
            BearerTokenAuthorizationPolicy::new(mock_credential.clone(), Vec::<String>::new())
                .with_on_request(authorizer.clone())
                .with_on_challenge(authorizer),
        );
        let pipeline = Pipeline::new(
            option_env!("CARGO_PKG_NAME"),
            option_env!("CARGO_PKG_VERSION"),
            client_options,
            Vec::default(),
            vec![auth_policy],
            None,
        );

        for _ in 0..2 {
            let mut request = Request::new(
                Url::parse("https://vault.c.d/keys/foo").unwrap(),
                Method::Put,
            );
            request.insert_header("content-type", "application/json");
            request.set_body(Bytes::from_static(b"{\"value\":\"secret\"}"));
            pipeline
                .send(&Context::default(), &mut request, None)
                .await
                .expect_err("challenge resource validation should fail");
        }

        assert_eq!(requests.load(Ordering::SeqCst), 2);
        assert_eq!(
            mock_credential.call_count(),
            0,
            "credential should not be called for rejected challenges"
        );
    }

    #[tokio::test]
    async fn concurrent_challenges_cannot_replace_the_cached_origin() {
        for verify_resource in [true, false] {
            let authorizer = KeyVaultAuthorizer::new(verify_resource);
            let url = Url::parse("https://vault.a.b/").unwrap();
            authorizer
                .cache_challenge(&url, "first".into())
                .await
                .unwrap();
            for other in [
                "https://other.a.b/",
                "http://vault.a.b/",
                "https://vault.a.b:8443/",
            ] {
                authorizer
                    .cache_challenge(&Url::parse(other).unwrap(), "other".into())
                    .await
                    .expect_err("a different origin must not replace the cached challenge");
            }
            authorizer
                .cache_challenge(
                    &Url::parse("https://VAULT.a.b:0443/keys?version=2").unwrap(),
                    "updated".into(),
                )
                .await
                .unwrap();
            let challenge = authorizer.challenge.read().await;
            assert_eq!(challenge.as_ref().unwrap().scope, "updated");
        }
    }

    #[tokio::test]
    async fn credential_io_does_not_hold_the_challenge_read_lock() {
        let authorizer = KeyVaultAuthorizer::new(true);
        let url = Url::parse("https://vault.a.b/").unwrap();
        authorizer
            .cache_challenge(&url, "https://a.b/.default".to_string())
            .await
            .unwrap();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let credential = Arc::new(BlockingCredential {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        let auth_policy: Arc<dyn Policy> = Arc::new(
            BearerTokenAuthorizationPolicy::new(credential, Vec::<String>::new())
                .with_on_request(authorizer.clone()),
        );
        let transport = Transport::new(Arc::new(MockHttpClient::new(|_| {
            async {
                Ok(AsyncRawResponse::from_bytes(
                    StatusCode::Ok,
                    Headers::new(),
                    Bytes::new(),
                ))
            }
            .boxed()
        })));
        let pipeline = Pipeline::new(
            option_env!("CARGO_PKG_NAME"),
            option_env!("CARGO_PKG_VERSION"),
            azure_core::http::ClientOptions {
                transport: Some(transport),
                ..Default::default()
            },
            Vec::new(),
            vec![auth_policy],
            None,
        );
        let task = tokio::spawn(async move {
            let mut request = Request::new(url, Method::Get);
            pipeline.send(&Context::default(), &mut request, None).await
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
            .await
            .expect("credential should be called");
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            authorizer.cache_challenge(
                &Url::parse("https://vault.a.b/").unwrap(),
                "https://updated.a.b/.default".to_string(),
            ),
        )
        .await
        .expect("credential I/O must not retain the challenge read lock")
        .unwrap();
        release.notify_one();
        assert_eq!(task.await.unwrap().unwrap().status(), StatusCode::Ok);
        assert_eq!(
            authorizer.challenge.read().await.as_ref().unwrap().scope,
            "https://updated.a.b/.default"
        );
    }

    #[tokio::test]
    async fn cached_challenge_authorizes_next_request_without_new_challenge() {
        for verify_resource in [true, false] {
            check_cached_challenge(verify_resource).await;
        }
    }

    async fn check_cached_challenge(verify_resource: bool) {
        // Positive-path counterpart to `rejected_challenge_is_not_cached`: after a valid challenge is
        // verified and its scope cached, a later request to the same vault must be authorized up front
        // from the cache, without eliciting another 401 challenge. The rejection test alone would still
        // pass if challenge caching were removed entirely, so this test guards that caching still happens.
        let mock_credential = Arc::new(MockCredential::new(
            vec![
                AccessToken {
                    token: Secret::new("token".to_string()),
                    expires_on: OffsetDateTime::now_utc() + Duration::seconds(3600),
                },
                AccessToken {
                    token: Secret::new("token".to_string()),
                    expires_on: OffsetDateTime::now_utc() + Duration::seconds(3600),
                },
            ],
            "https://a.b/.default".to_string(),
        ));
        let requests = Arc::new(AtomicUsize::new(0));
        let transport = Transport::new(Arc::new(MockHttpClient::new({
            let requests = Arc::clone(&requests);
            move |req| {
                let requests = Arc::clone(&requests);
                async move {
                    let attempt = requests.fetch_add(1, Ordering::SeqCst);
                    let authorized = req
                        .headers()
                        .get_str(&HeaderName::from_static("authorization"))
                        .is_ok();
                    match attempt {
                        // First request is unauthenticated and body-stripped; respond with a challenge.
                        0 => {
                            assert!(!authorized, "first request must not be authorized");
                            assert_eq!(
                                req.body().is_empty(),
                                Some(true),
                                "first request body should be stripped"
                            );
                            let mut headers = Headers::new();
                            headers.insert(WWW_AUTHENTICATE, r#"******"https://login.microsoftonline.com/tenant", resource="https://a.b""#);
                            Ok(AsyncRawResponse::from_bytes(
                                StatusCode::Unauthorized,
                                headers,
                                Bytes::new(),
                            ))
                        }
                        // The retried first request (attempt 1) and the entire second request (attempt 2)
                        // must already carry authorization from the cached challenge -- no further 401.
                        1 | 2 => {
                            assert!(
                                authorized,
                                "request {attempt} should be authorized from the cached challenge"
                            );
                            Ok(AsyncRawResponse::from_bytes(
                                StatusCode::Ok,
                                Headers::new(),
                                Bytes::new(),
                            ))
                        }
                        other => panic!(
                            "unexpected request #{other}; the cached challenge should have prevented another challenge round trip"
                        ),
                    }
                }
                .boxed()
            }
        })));
        let client_options = azure_core::http::ClientOptions {
            transport: Some(transport),
            ..Default::default()
        };

        let authorizer = KeyVaultAuthorizer::new(verify_resource);
        let auth_policy: Arc<dyn Policy> = Arc::new(
            BearerTokenAuthorizationPolicy::new(mock_credential.clone(), Vec::<String>::new())
                .with_on_request(authorizer.clone())
                .with_on_challenge(authorizer),
        );
        let pipeline = Pipeline::new(
            option_env!("CARGO_PKG_NAME"),
            option_env!("CARGO_PKG_VERSION"),
            client_options,
            Vec::default(),
            vec![auth_policy],
            None,
        );

        // First request elicits the challenge and caches the validated scope.
        let mut first = Request::new(
            Url::parse("https://vault.a.b/keys/foo").unwrap(),
            Method::Put,
        );
        first.insert_header("content-type", "application/json");
        first.set_body(Bytes::from_static(b"{\"value\":\"secret\"}"));
        pipeline
            .send(&Context::default(), &mut first, None)
            .await
            .expect("first request should succeed after the challenge");

        let calls = mock_credential.call_count();
        for url in ["https://other.a.b/", "https://vault.a.b:8443/"] {
            let mut request = Request::new(Url::parse(url).unwrap(), Method::Get);
            let err = pipeline
                .send(&Context::default(), &mut request, None)
                .await
                .expect_err("expected an origin mismatch");
            assert!(err
                .into_inner()
                .unwrap()
                .to_string()
                .contains("request origin"));
            assert!(request
                .headers()
                .get_str(&HeaderName::from_static("authorization"))
                .is_err());
        }
        assert_eq!(mock_credential.call_count(), calls);
        assert_eq!(requests.load(Ordering::SeqCst), 2);

        // Second request must be authorized up front from the cache, with no new challenge.
        let mut second = Request::new(
            Url::parse("https://VAULT.a.b:443/keys/bar?page=2").unwrap(),
            Method::Put,
        );
        second.insert_header("content-type", "application/json");
        second.set_body(Bytes::from_static(b"{\"value\":\"secret\"}"));
        pipeline
            .send(&Context::default(), &mut second, None)
            .await
            .expect("second request should succeed using the cached challenge");

        assert_eq!(
            requests.load(Ordering::SeqCst),
            3,
            "expected a challenge + retry for the first request and a single cached-auth request for the second"
        );
        assert!(
            mock_credential.call_count() >= 1,
            "credential should have been used to authorize the requests"
        );
    }

    #[tokio::test]
    async fn concurrency() {
        let num_tasks = 10;
        let mut handles = Vec::new();

        // maps request ID to the number of attempts made for that request
        let request_tracker =
            Arc::new(Mutex::new(std::collections::HashMap::<String, usize>::new()));

        let transport = Transport::new(Arc::new(MockHttpClient::new({
            let request_tracker = request_tracker.clone();
            move |req| {
                let request_tracker = request_tracker.clone();
                async move {
                    let request_id = req
                        .headers()
                        .get_str(&HeaderName::from_static("request-id"))
                        .unwrap()
                        .to_string();

                    let mut tracker = request_tracker.lock().unwrap();
                    let entry = tracker.entry(request_id.clone()).or_insert(0);
                    *entry += 1;
                    let attempt = *entry;

                    let body_bytes = Bytes::from(req.body());
                    if attempt == 1 {
                        let mut headers = Headers::new();
                        headers.insert(
                            WWW_AUTHENTICATE,
                            r#"Bearer authorization="https://login.microsoftonline.com/tenant", resource="https://a.b""#,
                        );
                        Ok(AsyncRawResponse::from_bytes(
                            StatusCode::Unauthorized,
                            headers,
                            Bytes::new(),
                        ))
                    } else {
                        let expected_body = Bytes::from(format!("body-{}", request_id));
                        if body_bytes != expected_body {
                            return Ok(AsyncRawResponse::from_bytes(
                                StatusCode::BadRequest,
                                Headers::new(),
                                Bytes::from(format!(
                                    "Body mismatch. Expected: {:?}, Got: {:?}",
                                    expected_body, body_bytes
                                )),
                            ));
                        }

                        Ok(AsyncRawResponse::from_bytes(
                            StatusCode::Ok,
                            Headers::new(),
                            Bytes::new(),
                        ))
                    }
                }
                .boxed()
            }
        })));

        let mock_credential = Arc::new(MockCredential::new(
            (0..num_tasks)
                .map(|_| AccessToken {
                    token: Secret::new("token".to_string()),
                    expires_on: OffsetDateTime::now_utc() + Duration::seconds(3600),
                })
                .collect(),
            "https://a.b/.default".to_string(),
        ));

        let authorizer = KeyVaultAuthorizer::new(true);
        let auth_policy: Arc<dyn Policy> = Arc::new(
            BearerTokenAuthorizationPolicy::new(mock_credential.clone(), Vec::<String>::new())
                .with_on_request(authorizer.clone())
                .with_on_challenge(authorizer),
        );

        let client_options = azure_core::http::ClientOptions {
            transport: Some(transport),
            ..Default::default()
        };

        let pipeline = Pipeline::new(
            option_env!("CARGO_PKG_NAME"),
            option_env!("CARGO_PKG_VERSION"),
            client_options,
            Vec::default(),
            vec![auth_policy],
            None,
        );
        let pipeline = Arc::new(pipeline);

        for i in 0..num_tasks {
            let pipeline = pipeline.clone();
            handles.push(tokio::spawn(async move {
                let endpoint = Url::parse("https://vault.a.b").expect("valid url");
                let mut request = Request::new(endpoint, Method::Put);
                let request_id = format!("{i}");
                request.insert_header("request-id", &request_id);
                request.insert_header("content-type", "application/json");
                request.set_body(Bytes::from(format!("body-{request_id}")));

                pipeline.send(&Context::default(), &mut request, None).await
            }));
        }

        for result in futures::future::join_all(handles).await {
            let response = result.expect("task failed").expect("request failed");
            let status = response.status();
            assert_eq!(
                StatusCode::Ok,
                status,
                "Request failed with status: {status}"
            );
        }
    }

    #[test]
    fn parse_scope_both_parameters() {
        for challenge in [
            r#"Bearer authorization="https://login.microsoftonline.com/tenant", resource="https://first", scope="https://second/.default""#,
            r#"Bearer authorization="https://login.microsoftonline.com/tenant", scope="https://first/.default", resource="https://second""#,
        ] {
            let scope = KeyVaultAuthorizer::parse_scope_from_challenge(challenge).unwrap();
            assert_eq!(
                "https://first/.default", scope,
                "should prefer the first value found"
            );
        }
    }

    #[test]
    fn parse_scope_no_audience() {
        for challenge in [
            r#"Bearer authorization="https://login.microsoftonline.com/tenant""#,
            "...",
        ] {
            let err = KeyVaultAuthorizer::parse_scope_from_challenge(challenge)
                .expect_err("challenge contained no audience");
            assert!(err.to_string().contains(challenge));
        }
    }

    #[test]
    fn parse_scope_with_resource_parameter() {
        for challenge in [
            r#"Bearer authorization="https://login.microsoftonline.com/tenant", resource="https://a.b""#,
            r#"Bearer resource="https://a.b", authorization="https://login.microsoftonline.com/tenant""#,
        ] {
            let scope = KeyVaultAuthorizer::parse_scope_from_challenge(challenge).unwrap();
            assert_eq!("https://a.b/.default", scope);
        }
    }

    #[test]
    fn parse_scope_with_scope_parameter() {
        for challenge in [
            r#"Bearer authorization="https://login.microsoftonline.com/tenant", scope="https://a.b/.default""#,
            r#"Bearer scope="https://a.b/.default", authorization="https://login.microsoftonline.com/tenant""#,
        ] {
            let scope = KeyVaultAuthorizer::parse_scope_from_challenge(challenge).unwrap();
            assert_eq!("https://a.b/.default", scope);
        }
    }

    /// Sends a request through a pipeline with [`KeyVaultAuthorizer`] to test
    /// challenge-response domain matching. The mock transport always returns
    /// a 401 with a `WWW-Authenticate` header whose resource is `challenge_resource`.
    /// On success the pipeline completes; on domain mismatch it returns an error
    /// containing `"doesn't match"`.
    async fn send_challenge_request(
        request_url: &str,
        challenge_resource: &str,
    ) -> azure_core::Result<()> {
        let challenge_scope = format!("{challenge_resource}/.default");
        let transport = Transport::new(Arc::new(MockHttpClient::new({
            let challenge_resource = challenge_resource.to_string();
            let requests = Arc::new(AtomicUsize::new(0));
            move |_| {
                let challenge_resource = challenge_resource.clone();
                let requests = Arc::clone(&requests);
                async move {
                    let attempt = requests.fetch_add(1, Ordering::SeqCst);
                    if attempt == 0 {
                        let mut headers = Headers::new();
                        headers.insert(
                            WWW_AUTHENTICATE,
                            format!(
                                r#"Bearer authorization="https://login.microsoftonline.com/tenant", resource="{challenge_resource}""#
                            ),
                        );
                        Ok(AsyncRawResponse::from_bytes(
                            StatusCode::Unauthorized,
                            headers,
                            Bytes::new(),
                        ))
                    } else {
                        Ok(AsyncRawResponse::from_bytes(
                            StatusCode::Ok,
                            Headers::new(),
                            Bytes::new(),
                        ))
                    }
                }
                .boxed()
            }
        })));

        let mock_credential = Arc::new(MockCredential::new(
            vec![AccessToken {
                token: Secret::new("token".to_string()),
                expires_on: OffsetDateTime::now_utc() + Duration::seconds(600),
            }],
            challenge_scope,
        ));

        let authorizer = KeyVaultAuthorizer::new(true);
        let auth_policy: Arc<dyn Policy> = Arc::new(
            BearerTokenAuthorizationPolicy::new(mock_credential, Vec::<String>::new())
                .with_on_request(authorizer.clone())
                .with_on_challenge(authorizer),
        );

        let pipeline = Pipeline::new(
            option_env!("CARGO_PKG_NAME"),
            option_env!("CARGO_PKG_VERSION"),
            azure_core::http::ClientOptions {
                transport: Some(transport),
                ..Default::default()
            },
            Vec::default(),
            vec![auth_policy],
            None,
        );

        let mut request = Request::new(Url::parse(request_url).unwrap(), Method::Get);
        pipeline
            .send(&Context::default(), &mut request, None)
            .await?;
        Ok(())
    }

    // cspell:ignore myvault hostexample hostvault
    #[tokio::test]
    async fn on_challenge_subdomain_matches() {
        send_challenge_request(
            "https://myvault.vault.azure.net/keys",
            "https://vault.azure.net",
        )
        .await
        .expect("subdomain should match");
    }

    #[tokio::test]
    async fn on_challenge_without_period_separator_does_not_match() {
        let err = send_challenge_request(
            "https://hostvault.azure.net/keys",
            "https://vault.azure.net",
        )
        .await
        .expect_err("missing period separator should fail");
        assert!(err
            .into_inner()
            .unwrap()
            .to_string()
            .contains("doesn't match"),);
    }

    #[tokio::test]
    async fn on_challenge_different_domain_does_not_match() {
        let err = send_challenge_request("https://vault.evil.com/keys", "https://vault.azure.net")
            .await
            .expect_err("different domain should fail");
        assert!(err
            .into_inner()
            .unwrap()
            .to_string()
            .contains("doesn't match"),);
    }

    #[tokio::test]
    async fn on_challenge_trailing_period_on_request_host() {
        // Trailing FQDN root dot on the request host must not bypass domain verification.
        let err = send_challenge_request(
            "https://myvault.vault.azure.net./keys",
            "https://vault.azure.net",
        )
        .await
        .expect_err("trailing period on request host should not match");
        assert!(err
            .into_inner()
            .unwrap()
            .to_string()
            .contains("doesn't match"),);
    }

    #[tokio::test]
    async fn on_challenge_trailing_period_without_separator_does_not_match() {
        let err = send_challenge_request(
            "https://hostvault.azure.net./keys",
            "https://vault.azure.net",
        )
        .await
        .expect_err("trailing periods should not mask missing separator");
        assert!(err
            .into_inner()
            .unwrap()
            .to_string()
            .contains("doesn't match"),);
    }
}
