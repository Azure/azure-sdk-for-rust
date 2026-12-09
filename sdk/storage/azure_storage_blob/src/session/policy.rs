// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! The pipeline policy that selects between session token and bearer token authentication.

use crate::session::{
    cache::{resource_segments, SessionCache, SessionContext, SessionTokenInfo},
    signer,
};
use async_trait::async_trait;
use azure_core::{
    error::ErrorKind,
    http::{
        headers::{AUTHORIZATION, MS_DATE},
        policies::{Policy, PolicyResult},
        Context, Method, Request, StatusCode, Url,
    },
    time::{to_rfc7231, OffsetDateTime},
    Error, Result,
};
use std::sync::Arc;

/// A pipeline policy that authenticates eligible blob download requests with a
/// session token, falling back to bearer token authentication otherwise.
///
/// This policy occupies the authentication slot in the pipeline and wraps the
/// bearer token policy it delegates to. When sessions are enabled and a request
/// uses HTTPS and is eligible, it signs the request with a session token;
/// otherwise, or when a session cannot be used, it delegates to the wrapped
/// bearer token policy.
#[derive(Debug)]
pub(crate) struct SessionAuthenticationPolicy {
    cache: Arc<dyn SessionCache>,
    fallback: Arc<dyn Policy>,
    account: String,
}

impl SessionAuthenticationPolicy {
    /// Creates a policy that signs eligible requests for `account`, delegating to
    /// `fallback` (the bearer token policy) whenever a session cannot be used.
    pub(crate) fn new(
        cache: Arc<dyn SessionCache>,
        fallback: Arc<dyn Policy>,
        account: String,
    ) -> Self {
        Self {
            cache,
            fallback,
            account,
        }
    }

    /// Signs `request` with the Shared Key protocol and sets the `Session`
    /// authorization header.
    fn sign_request(&self, request: &mut Request, session: &SessionTokenInfo) -> Result<()> {
        let (token, key) = session.credentials().ok_or_else(|| {
            Error::with_message(ErrorKind::Credential, "Session is missing credentials.")
        })?;

        // x-ms-date participates in the string-to-sign, so set it before signing.
        request.insert_header(MS_DATE, to_rfc7231(&OffsetDateTime::now_utc()));
        let signature = signer::sign(request, &self.account, key)?;
        request.insert_header(AUTHORIZATION, format!("Session {token}:{signature}"));
        Ok(())
    }
}

#[async_trait]
impl Policy for SessionAuthenticationPolicy {
    async fn send(
        &self,
        ctx: &Context,
        request: &mut Request,
        next: &[Arc<dyn Policy>],
    ) -> PolicyResult {
        // Bearer authentication enforces TLS, including explicit local test exceptions.
        if !is_request_eligible(request) {
            return self.fallback.send(ctx, request, next).await;
        }

        let context = SessionContext::new(request.url().clone());
        let Some(session) = self.cache.get_session(&context).await? else {
            return self.fallback.send(ctx, request, next).await;
        };

        self.sign_request(request, &session)?;
        let response = next[0].send(ctx, request, &next[1..]).await?;

        // On 401, drop the session and resend this request with bearer.
        if response.status() == StatusCode::Unauthorized {
            // Read the error body so the connection can be reused.
            let _ = response.into_body().collect().await;
            clear_session_headers(request);
            self.cache.invalidate_session(&context, &session).await;
            request.body_mut().reset().await?;
            return self.fallback.send(ctx, request, next).await;
        }

        Ok(response)
    }
}

fn is_request_eligible(request: &Request) -> bool {
    let url = request.url();
    if url.scheme() != "https" || request.method() != Method::Get {
        return false;
    }

    let mut segments = resource_segments(url);
    let container = segments.next();
    let blob = segments.next();
    if container.is_none() || blob.is_none() {
        return false;
    }

    !has_operation_query(url)
}

fn has_operation_query(url: &Url) -> bool {
    url.query_pairs()
        .any(|(name, _)| name.eq_ignore_ascii_case("comp") || name.eq_ignore_ascii_case("restype"))
}

/// Removes the headers set while signing so a subsequent authentication attempt starts clean.
fn clear_session_headers(request: &mut Request) {
    request.headers_mut().remove(AUTHORIZATION);
    request.headers_mut().remove(MS_DATE);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        clients::STORAGE_SCOPE,
        session::cache::{StubSessionCache, TokenCredentialSessionCache},
        BlobServiceClientOptions,
    };
    use azure_core::{
        credentials::TokenCredential,
        http::{
            headers::{HeaderName, Headers},
            policies::auth::{BearerTokenAuthorizationOptions, BearerTokenAuthorizationPolicy},
            AsyncRawResponse, ClientOptions, Method, Pipeline, Transport, Url,
        },
        Bytes,
    };
    use azure_core_test::{credentials::MockCredential, http::MockHttpClient};
    use std::sync::Mutex;

    /// A terminal policy that records each request's Authorization header and
    /// returns queued responses in order.
    #[derive(Debug)]
    struct CapturingTransport {
        responses: Mutex<Vec<AsyncRawResponse>>,
        seen_auth: Mutex<Vec<Option<String>>>,
    }

    impl CapturingTransport {
        fn new(responses: Vec<AsyncRawResponse>) -> Arc<Self> {
            Arc::new(Self {
                responses: Mutex::new(responses),
                seen_auth: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl Policy for CapturingTransport {
        async fn send(
            &self,
            _ctx: &Context,
            request: &mut Request,
            _next: &[Arc<dyn Policy>],
        ) -> PolicyResult {
            let auth = request
                .headers()
                .get_optional_str(&AUTHORIZATION)
                .map(str::to_string);
            self.seen_auth.lock().unwrap().push(auth);
            Ok(self.responses.lock().unwrap().remove(0))
        }
    }

    #[derive(Debug)]
    struct DowngradeToHttp;

    #[async_trait]
    impl Policy for DowngradeToHttp {
        async fn send(
            &self,
            ctx: &Context,
            request: &mut Request,
            next: &[Arc<dyn Policy>],
        ) -> PolicyResult {
            request.url_mut().set_scheme("http").unwrap();
            next[0].send(ctx, request, &next[1..]).await
        }
    }

    fn bearer_policy() -> Arc<dyn Policy> {
        let credential: Arc<dyn TokenCredential> = MockCredential::new().unwrap();
        Arc::new(BearerTokenAuthorizationPolicy::new(
            credential,
            vec![STORAGE_SCOPE],
        ))
    }

    fn response(status: StatusCode) -> AsyncRawResponse {
        AsyncRawResponse::from_bytes(status, Headers::new(), Bytes::from_static(b""))
    }

    fn request() -> Request {
        Request::new(
            Url::parse("https://myaccount.blob.core.windows.net/mycontainer/myblob").unwrap(),
            Method::Get,
        )
    }

    fn valid_session() -> SessionTokenInfo {
        SessionTokenInfo::for_test(
            "token-abc",
            "c2Vzc2lvbi1rZXk=",
            OffsetDateTime::from_unix_timestamp(4_000_000_000).unwrap(),
        )
    }

    async fn run(
        cache: Arc<StubSessionCache>,
        transport: Arc<CapturingTransport>,
    ) -> (StatusCode, Vec<Option<String>>, usize) {
        let policy = SessionAuthenticationPolicy::new(
            cache.clone(),
            bearer_policy(),
            "myaccount".to_string(),
        );
        let next: [Arc<dyn Policy>; 1] = [transport.clone()];
        let mut request = request();
        let status = policy
            .send(&Context::new(), &mut request, &next)
            .await
            .unwrap()
            .status();
        let seen = transport.seen_auth.lock().unwrap().clone();
        let invalidated = cache.invalidate_calls();
        (status, seen, invalidated)
    }

    #[tokio::test]
    async fn eligible_request_is_signed_with_session_scheme() {
        let cache = Arc::new(StubSessionCache::new(Some(valid_session())));
        let transport = CapturingTransport::new(vec![response(StatusCode::Ok)]);

        let (status, seen, invalidated) = run(cache, transport).await;

        assert_eq!(status, StatusCode::Ok);
        assert_eq!(seen.len(), 1);
        let auth = seen[0].as_deref().unwrap();
        assert!(auth.starts_with("Session token-abc:"), "got: {auth}");
        assert_eq!(invalidated, 0);
    }

    #[tokio::test]
    async fn per_call_http_downgrade_is_rejected_before_session_acquisition() {
        let cache = Arc::new(StubSessionCache::new(Some(valid_session())));
        let transport = CapturingTransport::new(vec![response(StatusCode::Ok)]);
        let policy = Arc::new(SessionAuthenticationPolicy::new(
            cache.clone(),
            bearer_policy(),
            "myaccount".to_string(),
        ));
        let pipeline = Pipeline::new(
            None,
            None,
            ClientOptions {
                per_call_policies: vec![Arc::new(DowngradeToHttp)],
                ..Default::default()
            },
            Vec::new(),
            vec![policy, transport.clone()],
            None,
        );
        let mut request = request();

        let error = pipeline
            .send(&Context::new(), &mut request, None)
            .await
            .expect_err("HTTP downloads must not bypass bearer TLS protection");

        assert_eq!(request.url().scheme(), "http");
        assert_eq!(error.kind(), &ErrorKind::Other);
        assert!(error.get_ref().unwrap().to_string().contains("TLS"));
        assert_eq!(cache.get_calls(), 0);
        assert!(transport.seen_auth.lock().unwrap().is_empty());
        assert!(request.headers().get_optional_str(&AUTHORIZATION).is_none());
        assert!(request.headers().get_optional_str(&MS_DATE).is_none());
    }

    #[tokio::test]
    async fn explicitly_allowed_local_http_uses_bearer_without_acquiring_session() {
        let cache = Arc::new(StubSessionCache::new(Some(valid_session())));
        let transport = CapturingTransport::new(vec![response(StatusCode::Ok)]);
        let credential: Arc<dyn TokenCredential> = MockCredential::new().unwrap();
        let bearer = Arc::new(
            BearerTokenAuthorizationPolicy::new(credential, vec![STORAGE_SCOPE]).with_options(
                BearerTokenAuthorizationOptions {
                    allow_insecure_connections: true,
                },
            ),
        );
        let policy =
            SessionAuthenticationPolicy::new(cache.clone(), bearer, "myaccount".to_string());
        let next: [Arc<dyn Policy>; 1] = [transport.clone()];
        let mut request = Request::new(
            Url::parse("http://localhost/mycontainer/myblob").unwrap(),
            Method::Get,
        );

        let response = policy
            .send(&Context::new(), &mut request, &next)
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::Ok);
        assert_eq!(cache.get_calls(), 0);
        let seen = transport.seen_auth.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].as_deref().unwrap().starts_with("Bearer "));
        assert!(request.headers().get_optional_str(&MS_DATE).is_none());
    }

    #[tokio::test]
    async fn missing_session_uses_bearer() {
        let cache = Arc::new(StubSessionCache::new(None));
        let transport = CapturingTransport::new(vec![response(StatusCode::Ok)]);

        let (_status, seen, _) = run(cache, transport).await;

        assert!(seen[0].as_deref().unwrap().starts_with("Bearer "));
    }

    #[tokio::test]
    async fn ineligible_urls_use_bearer_without_accessing_cache() {
        let urls = [
            "https://myaccount.blob.core.windows.net/",
            "https://myaccount.blob.core.windows.net/mycontainer",
            "https://myaccount.blob.core.windows.net/mycontainer/myblob?comp=blocklist",
            "https://myaccount.blob.core.windows.net/mycontainer/myblob?restype=container",
            "https://myaccount.blob.core.windows.net/mycontainer/myblob?COMP=metadata",
            "https://myaccount.blob.core.windows.net/mycontainer/myblob?RESTYPE=container",
            "https://localhost:10000/devstoreaccount1",
            "https://localhost:10000/devstoreaccount1/mycontainer",
            "https://localhost:10000/devstoreaccount1/mycontainer/myblob?comp=layout",
        ];
        let cache = Arc::new(StubSessionCache::new(Some(valid_session())));
        let transport =
            CapturingTransport::new(urls.iter().map(|_| response(StatusCode::Ok)).collect());
        let policy = SessionAuthenticationPolicy::new(
            cache.clone(),
            bearer_policy(),
            "myaccount".to_string(),
        );
        let next: [Arc<dyn Policy>; 1] = [transport.clone()];

        for url in urls {
            let mut request = Request::new(Url::parse(url).unwrap(), Method::Get);
            policy
                .send(&Context::new(), &mut request, &next)
                .await
                .unwrap();
            assert!(request.headers().get_optional_str(&MS_DATE).is_none());
        }

        assert_eq!(cache.get_calls(), 0);
        assert_eq!(cache.invalidate_calls(), 0);
        assert!(transport
            .seen_auth
            .lock()
            .unwrap()
            .iter()
            .all(|auth| { auth.as_deref().unwrap().starts_with("Bearer ") }));
    }

    #[tokio::test]
    async fn blob_urls_with_versions_and_path_style_use_sessions() {
        let urls = [
            "https://myaccount.blob.core.windows.net/mycontainer/dir/myblob",
            "https://myaccount.blob.core.windows.net/mycontainer/myblob?snapshot=2026-01-01",
            "https://myaccount.blob.core.windows.net/mycontainer/myblob?versionid=v1",
            "https://localhost:10000/devstoreaccount1/mycontainer/myblob",
            "https://127.0.0.1:10000/devstoreaccount1/mycontainer/myblob",
        ];
        let cache = Arc::new(StubSessionCache::new(Some(valid_session())));
        let transport =
            CapturingTransport::new(urls.iter().map(|_| response(StatusCode::Ok)).collect());
        let policy = SessionAuthenticationPolicy::new(
            cache.clone(),
            bearer_policy(),
            "myaccount".to_string(),
        );
        let next: [Arc<dyn Policy>; 1] = [transport.clone()];

        for url in urls {
            let mut request = Request::new(Url::parse(url).unwrap(), Method::Get);
            policy
                .send(&Context::new(), &mut request, &next)
                .await
                .unwrap();
        }

        assert_eq!(cache.get_calls(), urls.len());
        assert_eq!(cache.invalidate_calls(), 0);
        assert!(transport
            .seen_auth
            .lock()
            .unwrap()
            .iter()
            .all(|auth| { auth.as_deref().unwrap().starts_with("Session token-abc:") }));
    }

    #[tokio::test]
    async fn non_get_requests_use_bearer_without_acquiring_session() {
        let cache = Arc::new(StubSessionCache::new(Some(valid_session())));
        let transport = CapturingTransport::new(
            [Method::Head, Method::Put, Method::Post, Method::Delete]
                .iter()
                .map(|_| response(StatusCode::Ok))
                .collect(),
        );
        let policy = SessionAuthenticationPolicy::new(
            cache.clone(),
            bearer_policy(),
            "myaccount".to_string(),
        );
        let next: [Arc<dyn Policy>; 1] = [transport.clone()];
        for method in [Method::Head, Method::Put, Method::Post, Method::Delete] {
            let mut request = Request::new(request().url().clone(), method);
            policy
                .send(&Context::new(), &mut request, &next)
                .await
                .unwrap();
            assert!(request.headers().get_optional_str(&MS_DATE).is_none());
        }
        assert_eq!(cache.get_calls(), 0);
        assert_eq!(cache.invalidate_calls(), 0);
        assert!(transport
            .seen_auth
            .lock()
            .unwrap()
            .iter()
            .all(|auth| { auth.as_deref().unwrap().starts_with("Bearer ") }));
    }

    #[tokio::test]
    async fn structured_message_download_uses_session() {
        let client = Arc::new(MockHttpClient::new(|_| {
            Box::pin(async {
                Ok(AsyncRawResponse::from_bytes(
                    StatusCode::Created,
                    Headers::new(),
                    Bytes::from_static(
                        b"<CreateSessionResult>\
                        <Credentials>\
                        <SessionToken>token-abc</SessionToken>\
                        <SessionKey>c2Vzc2lvbi1rZXk=</SessionKey>\
                        </Credentials>\
                        <Expiration>Wed, 01 Jan 2031 00:00:00 GMT</Expiration>\
                        </CreateSessionResult>",
                    ),
                ))
            })
        }));
        let cache = Arc::new(
            TokenCredentialSessionCache::new(
                &Url::parse("https://myaccount.blob.core.windows.net/").unwrap(),
                MockCredential::new().unwrap(),
                Some(BlobServiceClientOptions {
                    client_options: ClientOptions {
                        transport: Some(Transport::new(client)),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            )
            .unwrap(),
        );
        let transport = CapturingTransport::new(vec![response(StatusCode::Ok)]);
        let policy =
            SessionAuthenticationPolicy::new(cache, bearer_policy(), "myaccount".to_string());
        let next: [Arc<dyn Policy>; 1] = [transport.clone()];
        let mut request = request();
        request.insert_header(HeaderName::from_static("x-ms-structured-body"), "XSM/1.0");

        policy
            .send(&Context::new(), &mut request, &next)
            .await
            .unwrap();

        let seen = transport.seen_auth.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0]
            .as_deref()
            .unwrap()
            .starts_with("Session token-abc:"));
    }

    #[tokio::test]
    async fn unauthorized_invalidates_and_falls_back_to_bearer() {
        let cache = Arc::new(StubSessionCache::new(Some(valid_session())));
        let transport = CapturingTransport::new(vec![
            response(StatusCode::Unauthorized),
            response(StatusCode::Ok),
        ]);

        let (status, seen, invalidated) = run(cache.clone(), transport).await;

        assert_eq!(status, StatusCode::Ok);
        assert_eq!(seen.len(), 2, "expected exactly one retry");
        assert!(
            seen[0].as_deref().unwrap().starts_with("Session "),
            "first attempt should use a session token"
        );
        assert!(
            seen[1].as_deref().unwrap().starts_with("Bearer "),
            "retry should use bearer"
        );
        assert_eq!(cache.get_calls(), 1, "no session should be reacquired");
        assert_eq!(invalidated, 1);
    }

    #[tokio::test]
    async fn unauthorized_bearer_retry_is_not_retried_again() {
        let cache = Arc::new(StubSessionCache::new(Some(valid_session())));
        let transport = CapturingTransport::new(vec![
            response(StatusCode::Unauthorized),
            response(StatusCode::Unauthorized),
        ]);

        let (status, seen, invalidated) = run(cache, transport).await;

        assert_eq!(status, StatusCode::Unauthorized);
        assert_eq!(seen.len(), 2);
        assert!(seen[1].as_deref().unwrap().starts_with("Bearer "));
        assert_eq!(invalidated, 1);
    }
}
