// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Mock-transport tests for `BlobClient::download_into_raw()`.
//!
//! The partitioned download algorithm itself, including failure handling and cancellation, is
//! tested in `partitioned_transfer`. These tests cover what the public method adds: the normal
//! client pipeline, option forwarding, layout-aware routing, sessions, and retries.

use async_trait::async_trait;
use azure_core::{
    http::{
        headers::Headers,
        policies::{Policy, PolicyResult},
        AsyncRawResponse, ClientMethodOptions, ClientOptions, Context, FixedRetryOptions, Method,
        Request, RetryOptions, StatusCode, Transport, Url,
    },
    time::{Duration, OffsetDateTime},
    Bytes,
};
use azure_core_test::{credentials::MockCredential, http::MockHttpClient};
use azure_storage_blob::{
    models::{BlobClientDownloadOptions, EncryptionAlgorithmType, HttpRange, LayoutAwareRouting},
    BlobClient, BlobClientOptions, SessionMode, SessionOptions,
};
use futures::FutureExt as _;
use std::{
    error::Error,
    num::NonZero,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

const ETAG: &str = "\"raw-test-etag\"";
const ACCOUNT_HOST: &str = "acct.blob.core.windows.net";
const GUARD: u8 = 231;
const LAYOUT: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?>
<BlobLayout>
  <Endpoints>
    <Endpoint Index="0" Value="epa.blob.core.windows.net:443" />
    <Endpoint Index="1" Value="epb.blob.core.windows.net:443" />
  </Endpoints>
  <Ranges>
    <Range Start="0" End="14" EndpointIndex="0" />
    <Range Start="15" End="44" EndpointIndex="1" />
  </Ranges>
</BlobLayout>"#;
const SESSION: &[u8] = br#"<?xml version="1.0" encoding="utf-8"?>
<CreateSessionResult>
  <AuthenticationType>HMAC</AuthenticationType>
  <Credentials>
    <SessionKey>c2Vzc2lvbi1rZXk=</SessionKey>
    <SessionToken>raw-session</SessionToken>
  </Credentials>
  <Expiration>Wed, 01 Jan 2031 00:00:00 GMT</Expiration>
  <Id>raw-session-id</Id>
</CreateSessionResult>"#;

fn blob_data() -> Vec<u8> {
    (0..45).map(|i| (i * 13 + 5) as u8).collect()
}

#[derive(Clone, Debug)]
struct Seen {
    method: Method,
    url: Url,
    headers: Headers,
}

impl Seen {
    fn query(&self, name: &str, value: &str) -> bool {
        self.url
            .query_pairs()
            .any(|(key, found)| key == name && found == value)
    }

    fn is_data(&self) -> bool {
        self.method == Method::Get && !self.query("comp", "layout")
    }

    fn header(&self, name: &'static str) -> Option<&str> {
        self.headers.get_optional_str(&name.into())
    }
}

/// Serves a 45-byte blob with range requests, layout, and Create Session.
/// The first data request fails with 503 when `fail_first_data_request` is set.
fn mock_transport(seen: Arc<Mutex<Vec<Seen>>>, fail_first_data_request: bool) -> Transport {
    let failed = AtomicBool::new(!fail_first_data_request);
    let data = blob_data();
    Transport::new(Arc::new(MockHttpClient::new(move |request| {
        let observed = Seen {
            method: request.method(),
            url: request.url().clone(),
            headers: request.headers().clone(),
        };
        let mut headers = Headers::new();
        headers.insert("etag", ETAG);
        let response = if observed.query("comp", "session") {
            headers.insert("content-type", "application/xml");
            AsyncRawResponse::from_bytes(StatusCode::Created, headers, Bytes::from_static(SESSION))
        } else if observed.query("comp", "layout") {
            AsyncRawResponse::from_bytes(StatusCode::Ok, headers, Bytes::from_static(LAYOUT))
        } else if !failed.swap(true, Ordering::SeqCst) {
            AsyncRawResponse::from_bytes(
                StatusCode::ServiceUnavailable,
                Headers::new(),
                Bytes::new(),
            )
        } else {
            let range = observed.header("range").expect("data requests are ranged");
            let (start, end) = range
                .strip_prefix("bytes=")
                .and_then(|range| range.split_once('-'))
                .expect("bytes range");
            let (start, end) = (
                start.parse::<usize>().unwrap(),
                // Like the service, clamp a range that runs past the end of the blob.
                end.parse::<usize>().unwrap().min(data.len() - 1),
            );
            headers.insert(
                "content-range",
                format!("bytes {start}-{end}/{}", data.len()),
            );
            headers.insert("content-length", (end - start + 1).to_string());
            headers.insert("x-ms-download-hint", "layout");
            AsyncRawResponse::from_bytes(
                StatusCode::PartialContent,
                headers,
                Bytes::from(data[start..=end].to_vec()),
            )
        };
        seen.lock().unwrap().push(observed);
        async move { Ok(response) }.boxed()
    })))
}

fn blob_client(
    transport: Transport,
    session: bool,
    retry: RetryOptions,
    policies: Vec<Arc<dyn Policy>>,
) -> Result<BlobClient, Box<dyn Error>> {
    Ok(BlobClient::new(
        Url::parse(&format!("https://{ACCOUNT_HOST}/container/blob"))?,
        Some(MockCredential::new()?),
        Some(BlobClientOptions {
            session_options: Some(SessionOptions {
                mode: if session {
                    SessionMode::Enabled
                } else {
                    SessionMode::Disabled
                },
                ..Default::default()
            }),
            client_options: ClientOptions {
                retry,
                per_call_policies: policies,
                transport: Some(transport),
                ..Default::default()
            },
            ..Default::default()
        }),
    )?)
}

fn options() -> BlobClientDownloadOptions<'static> {
    BlobClientDownloadOptions {
        parallel: NonZero::new(2),
        partition_size: NonZero::new(7),
        ..Default::default()
    }
}

fn assert_send<T: Send>(future: T) -> T {
    future
}

#[tokio::test]
async fn download_into_raw_whole_blob_and_ranges() -> Result<(), Box<dyn Error>> {
    let data = blob_data();
    for (range, expected) in [
        (None, &data[..]),
        (Some(HttpRange::new(0, 30)), &data[..30]),
        (Some(HttpRange::new(11, 30)), &data[11..41]),
        (Some(HttpRange::from_offset(11)), &data[11..]),
        (Some(HttpRange::new(40, 100)), &data[40..]),
    ] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let blob = blob_client(
            mock_transport(seen, false),
            false,
            RetryOptions::none(),
            vec![],
        )?;
        let mut buffer = vec![GUARD; 4 + 45 + 4];
        let capacity = 45;

        // SAFETY: `buffer` is not accessed until the download completes.
        let result = assert_send(unsafe {
            blob.download_into_raw(
                buffer.as_mut_ptr().add(4),
                capacity,
                Some(BlobClientDownloadOptions {
                    range: range.clone(),
                    ..options()
                }),
            )
        })
        .await?;

        assert_eq!(result.len, expected.len(), "{range:?}");
        assert_eq!(&buffer[4..4 + expected.len()], expected, "{range:?}");
        assert!(buffer[..4].iter().all(|b| *b == GUARD));
        assert!(buffer[4 + expected.len()..].iter().all(|b| *b == GUARD));
        assert_eq!(result.properties.etag, Some(ETAG.into()));
        assert_eq!(
            result.properties.content_length,
            Some(expected.len().min(7) as u64)
        );
    }
    Ok(())
}

#[tokio::test]
async fn download_into_raw_rejects_insufficient_capacity_without_writing(
) -> Result<(), Box<dyn Error>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let blob = blob_client(
        mock_transport(seen.clone(), false),
        false,
        RetryOptions::none(),
        vec![],
    )?;
    let mut buffer = vec![GUARD; 44];

    // SAFETY: `buffer` is not accessed until the download completes.
    unsafe { blob.download_into_raw(buffer.as_mut_ptr(), buffer.len(), Some(options())) }
        .await
        .unwrap_err();

    assert!(buffer.iter().all(|b| *b == GUARD));
    // Only the initial request was made.
    assert_eq!(seen.lock().unwrap().len(), 1);
    Ok(())
}

#[derive(Debug)]
struct RequireContext;

#[derive(Clone)]
struct Marker;

#[async_trait]
impl Policy for RequireContext {
    async fn send(
        &self,
        ctx: &Context,
        request: &mut Request,
        next: &[Arc<dyn Policy>],
    ) -> PolicyResult {
        assert!(ctx.value::<Marker>().is_some());
        next[0].send(ctx, request, &next[1..]).await
    }
}

#[tokio::test]
async fn download_into_raw_forwards_options() -> Result<(), Box<dyn Error>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let blob = blob_client(
        mock_transport(seen.clone(), false),
        false,
        RetryOptions::none(),
        vec![Arc::new(RequireContext)],
    )?;
    let context = Context::default().with_value(Marker);
    let conditions = [
        "if-none-match",
        "if-modified-since",
        "if-unmodified-since",
        "x-ms-if-tags",
    ];
    let mut buffer = [0u8; 45];

    // SAFETY: `buffer` is not accessed until the download completes.
    unsafe {
        blob.download_into_raw(
            buffer.as_mut_ptr(),
            buffer.len(),
            Some(BlobClientDownloadOptions {
                encryption_algorithm: Some(EncryptionAlgorithmType::Aes256),
                encryption_key: Some("test-key".into()),
                encryption_key_sha256: Some("test-hash".into()),
                if_match: Some(ETAG.into()),
                if_none_match: Some("\"other\"".into()),
                if_modified_since: Some(OffsetDateTime::UNIX_EPOCH),
                if_unmodified_since: Some(OffsetDateTime::UNIX_EPOCH),
                if_tags: Some("\"tag\"='value'".into()),
                lease_id: Some("test-lease".into()),
                method_options: ClientMethodOptions {
                    context: context.to_borrowed(),
                },
                range_get_content_md5: Some(true),
                snapshot: Some("test-snapshot".into()),
                version_id: Some("test-version".into()),
                timeout: Some(17),
                ..options()
            }),
        )
    }
    .await?;

    let seen = seen.lock().unwrap();
    let data_requests: Vec<_> = seen.iter().filter(|request| request.is_data()).collect();
    assert_eq!(data_requests.len(), 7);
    for (i, request) in data_requests.iter().enumerate() {
        for (name, value) in [
            ("x-ms-encryption-algorithm", "AES256"),
            ("x-ms-encryption-key", "test-key"),
            ("x-ms-encryption-key-sha256", "test-hash"),
            ("x-ms-lease-id", "test-lease"),
            ("x-ms-range-get-content-md5", "true"),
            ("if-match", ETAG),
        ] {
            assert_eq!(request.header(name), Some(value), "{name} on request {i}");
        }
        for (name, value) in [
            ("snapshot", "test-snapshot"),
            ("versionid", "test-version"),
            ("timeout", "17"),
        ] {
            assert!(request.query(name, value), "{name} on request {i}");
        }
        // Conditions apply to the first request, and later ranges are locked to its ETag.
        for name in conditions {
            assert_eq!(
                request.header(name).is_some(),
                i == 0,
                "{name} on request {i}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn download_into_raw_routes_ranges_by_layout() -> Result<(), Box<dyn Error>> {
    for (routing, layouts) in [
        (LayoutAwareRouting::Enabled, 1),
        (LayoutAwareRouting::Disabled, 0),
    ] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let blob = blob_client(
            mock_transport(seen.clone(), false),
            false,
            RetryOptions::none(),
            vec![],
        )?;
        let mut buffer = [0u8; 45];

        // SAFETY: `buffer` is not accessed until the download completes.
        unsafe {
            blob.download_into_raw(
                buffer.as_mut_ptr(),
                buffer.len(),
                Some(BlobClientDownloadOptions {
                    layout_aware_routing: routing,
                    ..options()
                }),
            )
        }
        .await?;

        assert_eq!(buffer[..], blob_data()[..]);
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.iter()
                .filter(|request| request.query("comp", "layout"))
                .count(),
            layouts
        );
        for request in seen.iter().filter(|request| request.is_data()) {
            let range = request.header("range").unwrap();
            let host = request.url.host_str();
            if routing == LayoutAwareRouting::Disabled || range == "bytes=0-6" {
                // The initial range is never routed.
                assert_eq!(host, Some(ACCOUNT_HOST), "{range}");
            } else {
                let start: usize = range["bytes=".len()..].split_once('-').unwrap().0.parse()?;
                let expected = if start < 15 { "epa" } else { "epb" };
                assert_eq!(
                    host,
                    Some(format!("{expected}.blob.core.windows.net").as_str())
                );
                assert_eq!(request.header("host"), Some(ACCOUNT_HOST));
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn download_into_raw_uses_sessions_and_retries() -> Result<(), Box<dyn Error>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let blob = blob_client(
        mock_transport(seen.clone(), true),
        true,
        RetryOptions::fixed(FixedRetryOptions {
            delay: Duration::milliseconds(1),
            max_retries: 1,
            ..Default::default()
        }),
        vec![],
    )?;
    let mut buffer = [0u8; 45];

    // SAFETY: `buffer` is not accessed until the download completes.
    unsafe { blob.download_into_raw(buffer.as_mut_ptr(), buffer.len(), Some(options())) }.await?;

    assert_eq!(buffer[..], blob_data()[..]);
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.iter()
            .filter(|request| request.query("comp", "session"))
            .count(),
        1
    );
    // Seven ranges, plus the retried first request.
    let data_requests: Vec<_> = seen.iter().filter(|request| request.is_data()).collect();
    assert_eq!(data_requests.len(), 8);
    for request in data_requests {
        assert!(request
            .header("authorization")
            .is_some_and(|auth| auth.starts_with("Session raw-session:")));
    }
    Ok(())
}
