// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use azure_core::{
    http::{
        headers::{HeaderName, Headers},
        AsyncRawResponse, ClientOptions, Method, Request, StatusCode, Transport, Url,
    },
    Bytes,
};
use azure_core_test::http::MockHttpClient;
use azure_storage_blob::{
    models::{
        BlobClientDownloadOptions, BlobClientGetPropertiesResultHeaders,
        BlobContainerClientCreateOptions, BlobContainerClientGetPropertiesResultHeaders,
        BlobContainerClientListBlobsOptions, BlobServiceClientListContainersOptions,
        StorageErrorCode,
    },
    BlobContainerClient, BlobServiceClient, BlobServiceClientOptions, StorageError,
};
use futures::{FutureExt, TryStreamExt};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

const EXPECTED_CONTENT: &[u8] = b"is an awesome feature!";
const CONFIGURATION_NAME: &str = "configuration";
const CONFIGURATION_ID: &str = "67676767-6767-4767-8767-676767676767";
const BLOB_NAME: &str = "blob_access_point.txt";
const LAST_MODIFIED: &str = "Tue, 17 Nov 2026 23:04:55 GMT";
const CONFIGURATION_NAME_HEADER: HeaderName =
    HeaderName::from_static("x-ms-blob-access-point-configuration-name");
const CONFIGURATION_ID_HEADER: HeaderName =
    HeaderName::from_static("x-ms-blob-access-point-configuration-unique-id");

fn mock_service_client(
    mut respond: impl FnMut(usize, &Request) -> AsyncRawResponse + Send + Sync + 'static,
) -> Result<(BlobServiceClient, Arc<AtomicUsize>), Box<dyn Error>> {
    let request_count = Arc::new(AtomicUsize::new(0));
    let count = request_count.clone();
    let mock_client = Arc::new(MockHttpClient::new(move |request| {
        let response = respond(count.fetch_add(1, Ordering::SeqCst), request);
        async move { Ok(response) }.boxed()
    }));
    let client = BlobServiceClient::new(
        Url::parse("https://example.blob.core.windows.net/")?,
        None,
        Some(BlobServiceClientOptions {
            client_options: ClientOptions {
                transport: Some(Transport::new(mock_client)),
                ..Default::default()
            },
            ..Default::default()
        }),
    )?;
    Ok((client, request_count))
}

fn assert_request(request: &Request, method: Method, path: &str, query: &[(&str, &str)]) {
    assert_eq!(request.method(), method);
    assert_eq!(request.url().path(), path);
    let mut actual: Vec<_> = request.url().query_pairs().collect();
    actual.sort_unstable();
    let mut expected: Vec<_> = query
        .iter()
        .map(|(key, value)| ((*key).into(), (*value).into()))
        .collect();
    expected.sort_unstable();
    assert_eq!(actual, expected);
}

fn assert_binding_headers(request: &Request, name: Option<&str>, id: Option<&str>) {
    assert_eq!(
        request
            .headers()
            .get_optional_str(&CONFIGURATION_NAME_HEADER),
        name
    );
    assert_eq!(
        request.headers().get_optional_str(&CONFIGURATION_ID_HEADER),
        id
    );
}

fn binding_headers() -> Headers {
    let mut headers = Headers::new();
    headers.insert("x-ms-is-blob-access-point-container", "true");
    headers.insert(CONFIGURATION_NAME_HEADER, CONFIGURATION_NAME);
    headers.insert(CONFIGURATION_ID_HEADER, CONFIGURATION_ID);
    headers
}

fn blob_headers() -> Headers {
    let mut headers = Headers::new();
    headers.insert("content-length", EXPECTED_CONTENT.len().to_string());
    headers.insert("etag", "\"blob-etag\"");
    headers.insert("last-modified", LAST_MODIFIED);
    headers.insert("x-ms-blob-type", "BlockBlob");
    headers
}

fn xml_response(body: String) -> AsyncRawResponse {
    let mut headers = Headers::new();
    headers.insert("content-type", "application/xml");
    AsyncRawResponse::from_bytes(StatusCode::Ok, headers, body)
}

fn create_options() -> BlobContainerClientCreateOptions<'static> {
    BlobContainerClientCreateOptions {
        blob_access_point_configuration_name: Some(CONFIGURATION_NAME.into()),
        blob_access_point_configuration_unique_id: Some(CONFIGURATION_ID.into()),
        ..Default::default()
    }
}

// Creates access-point and ordinary containers, then gets and lists their properties.
// Expected: matching bindings, absent ordinary-container fields, and continuation across XML pages.
#[tokio::test]
async fn blob_access_point_create_and_verify_container_properties() -> Result<(), Box<dyn Error>> {
    let (service_client, request_count) = mock_service_client(|step, request| match step {
        // Create the access-point container (0) or ordinary container (2).
        0 | 2 => {
            let (path, name, id) = if step == 0 {
                (
                    "/container-bap",
                    Some(CONFIGURATION_NAME),
                    Some(CONFIGURATION_ID),
                )
            } else {
                ("/container-ordinary", None, None)
            };
            assert_request(request, Method::Put, path, &[("restype", "container")]);
            assert_binding_headers(request, name, id);
            AsyncRawResponse::from_bytes(StatusCode::Created, Headers::new(), Bytes::new())
        }
        // Get properties for the access-point container (1) or ordinary container (3).
        1 | 3 => {
            let (path, headers) = if step == 1 {
                ("/container-bap", binding_headers())
            } else {
                ("/container-ordinary", Headers::new())
            };
            assert_request(request, Method::Get, path, &[("restype", "container")]);
            AsyncRawResponse::from_bytes(StatusCode::Ok, headers, Bytes::new())
        }
        // List the first page (4), then follow its continuation marker (5).
        4 | 5 => {
            let mut query = vec![
                ("comp", "list"),
                ("prefix", "container-"),
                ("maxresults", "1"),
            ];
            if step == 5 {
                query.push(("marker", "next-page"));
            }
            assert_request(request, Method::Get, "/", &query);
            let (name, properties, marker) = if step == 4 {
                (
                    "container-bap",
                    format!(
                        "<IsBlobAccessPointContainer>true</IsBlobAccessPointContainer>\
                         <BlobAccessPointConfigurationName>{CONFIGURATION_NAME}</BlobAccessPointConfigurationName>\
                         <BlobAccessPointConfigurationUniqueId>{CONFIGURATION_ID}</BlobAccessPointConfigurationUniqueId>"
                    ),
                    "next-page",
                )
            } else {
                ("container-ordinary", String::new(), "")
            };
            xml_response(format!(
                "<EnumerationResults><Containers><Container><Name>{name}</Name>\
                 <Properties>{properties}</Properties></Container></Containers>\
                 <NextMarker>{marker}</NextMarker></EnumerationResults>"
            ))
        }
        _ => panic!("unexpected request: {request:?}"),
    })?;

    let container_client = service_client.blob_container_client("container-bap");
    container_client.create(Some(create_options())).await?;
    let properties = container_client.get_properties(None).await?;
    assert_eq!(properties.is_blob_access_point_container()?, Some(true));
    assert_eq!(
        properties
            .blob_access_point_configuration_name()?
            .as_deref(),
        Some(CONFIGURATION_NAME)
    );
    assert_eq!(
        properties
            .blob_access_point_configuration_unique_id()?
            .as_deref(),
        Some(CONFIGURATION_ID)
    );

    let ordinary_client = service_client.blob_container_client("container-ordinary");
    ordinary_client.create(None).await?;
    let properties = ordinary_client.get_properties(None).await?;
    assert_eq!(properties.is_blob_access_point_container()?, None);
    assert_eq!(properties.blob_access_point_configuration_name()?, None);
    assert_eq!(
        properties.blob_access_point_configuration_unique_id()?,
        None
    );

    let mut pages = service_client
        .list_containers(Some(BlobServiceClientListContainersOptions {
            prefix: Some("container-".into()),
            maxresults: Some(1),
            ..Default::default()
        }))?
        .into_pages();
    let mut found = Vec::new();
    let mut page_count = 0;
    while let Some(page) = pages.try_next().await? {
        page_count += 1;
        for container in page.into_model()?.container_items {
            let name = container.name.expect("container name");
            let properties = container.properties.expect("container properties");
            let is_access_point = match name.as_str() {
                "container-bap" => true,
                "container-ordinary" => false,
                _ => panic!("unexpected container: {name}"),
            };
            assert_eq!(
                properties.is_blob_access_point_container,
                is_access_point.then_some(true)
            );
            assert_eq!(
                properties.blob_access_point_configuration_name.as_deref(),
                is_access_point.then_some(CONFIGURATION_NAME)
            );
            assert_eq!(
                properties
                    .blob_access_point_configuration_unique_id
                    .as_deref(),
                is_access_point.then_some(CONFIGURATION_ID)
            );
            found.push(name);
        }
    }
    found.sort_unstable();
    assert_eq!(found, ["container-bap", "container-ordinary"]);
    assert_eq!(page_count, 2);
    assert_eq!(request_count.load(Ordering::SeqCst), 6);
    Ok(())
}

// Lists and reads the reference blob through existing and newly created access-point containers.
// Expected: matching properties and exact full and ranged content.
#[tokio::test]
async fn blob_access_point_list_and_download() -> Result<(), Box<dyn Error>> {
    // Read through an existing access-point container.
    verify_access_point_blob_reads("existing-container", false).await?;

    // Create a differently named access-point container, then read through it.
    verify_access_point_blob_reads("new-container", true).await
}

async fn verify_access_point_blob_reads(
    container_name: &'static str,
    create: bool,
) -> Result<(), Box<dyn Error>> {
    let (service_client, request_count) = mock_service_client(move |step, request| {
        let container_path = format!("/{container_name}");
        let blob_path = format!("{container_path}/{BLOB_NAME}");
        // Only the new-container scenario starts with a create request.
        if create && step == 0 {
            assert_request(
                request,
                Method::Put,
                &container_path,
                &[("restype", "container")],
            );
            assert_binding_headers(request, Some(CONFIGURATION_NAME), Some(CONFIGURATION_ID));
            return AsyncRawResponse::from_bytes(StatusCode::Created, Headers::new(), Bytes::new());
        }
        // Offset past creation so both scenarios share the same read steps.
        match step - usize::from(create) {
            // Get the container's access-point binding.
            0 => {
                assert_request(
                    request,
                    Method::Get,
                    &container_path,
                    &[("restype", "container")],
                );
                AsyncRawResponse::from_bytes(StatusCode::Ok, binding_headers(), Bytes::new())
            }
            // Get the blob's properties.
            1 => {
                assert_request(request, Method::Head, &blob_path, &[]);
                AsyncRawResponse::from_bytes(StatusCode::Ok, blob_headers(), Bytes::new())
            }
            // List the reference blob and its properties as XML.
            2 => {
                assert_request(
                    request,
                    Method::Get,
                    &container_path,
                    &[
                        ("restype", "container"),
                        ("comp", "list"),
                        ("prefix", BLOB_NAME),
                    ],
                );
                xml_response(format!(
                    "<EnumerationResults><Blobs><Blob><Name>{BLOB_NAME}</Name><Properties>\
                     <Content-Length>22</Content-Length><Etag>&quot;blob-etag&quot;</Etag>\
                     <Last-Modified>{LAST_MODIFIED}</Last-Modified><BlobType>BlockBlob</BlobType>\
                     <AccessTier>Hot</AccessTier></Properties></Blob></Blobs>\
                     <NextMarker /></EnumerationResults>"
                ))
            }
            // Download the full blob (3) or the requested byte range (4).
            3 | 4 => {
                assert_request(request, Method::Get, &blob_path, &[]);
                let range = request
                    .headers()
                    .get_str(&"range".into())
                    .expect("download range");
                let (content_range, content) = if step - usize::from(create) == 3 {
                    // The initial full-download range may extend past the blob's end.
                    let end: usize = range
                        .strip_prefix("bytes=0-")
                        .expect("full download starts at zero")
                        .parse()
                        .expect("inclusive range end");
                    assert!(end >= EXPECTED_CONTENT.len() - 1);
                    ("bytes 0-21/22", EXPECTED_CONTENT)
                } else {
                    // Return only bytes 3 through 12 for the explicit range.
                    assert_eq!(range, "bytes=3-12");
                    ("bytes 3-12/22", &EXPECTED_CONTENT[3..13])
                };
                let mut headers = blob_headers();
                headers.insert("content-range", content_range);
                headers.insert("content-length", content.len().to_string());
                AsyncRawResponse::from_bytes(
                    StatusCode::PartialContent,
                    headers,
                    Bytes::copy_from_slice(content),
                )
            }
            _ => panic!("unexpected request: {request:?}"),
        }
    })?;
    let container_client: BlobContainerClient =
        service_client.blob_container_client(container_name);
    if create {
        container_client.create(Some(create_options())).await?;
    }
    let properties = container_client.get_properties(None).await?;
    assert_eq!(properties.is_blob_access_point_container()?, Some(true));
    assert_eq!(
        properties
            .blob_access_point_configuration_name()?
            .as_deref(),
        Some(CONFIGURATION_NAME)
    );
    assert_eq!(
        properties
            .blob_access_point_configuration_unique_id()?
            .as_deref(),
        Some(CONFIGURATION_ID)
    );

    let blob_client = container_client.blob_client(BLOB_NAME);
    let properties = blob_client.get_properties(None).await?;
    assert_eq!(
        properties.content_length()?,
        Some(EXPECTED_CONTENT.len() as u64)
    );
    let etag = properties.etag()?.expect("blob ETag");
    let last_modified = properties
        .last_modified()?
        .expect("blob last-modified time");

    let mut pages = container_client
        .list_blobs(Some(BlobContainerClientListBlobsOptions {
            prefix: Some(BLOB_NAME.into()),
            ..Default::default()
        }))?
        .into_pages();
    let mut blob_count = 0;
    while let Some(page) = pages.try_next().await? {
        for blob in page.into_model()?.blob_items {
            assert_eq!(blob.name.as_deref(), Some(BLOB_NAME));
            let properties = blob.properties.expect("listed blob properties");
            assert_eq!(
                properties.content_length,
                Some(EXPECTED_CONTENT.len() as u64)
            );
            assert_eq!(
                properties
                    .etag
                    .expect("listed ETag")
                    .as_ref()
                    .trim_matches('"'),
                etag.as_ref().trim_matches('"')
            );
            assert_eq!(properties.last_modified, Some(last_modified));
            assert!(properties.access_tier.is_some(), "listed blob access tier");
            blob_count += 1;
        }
    }
    assert_eq!(blob_count, 1);

    let download = blob_client.download(None).await?;
    assert_eq!(
        download.properties.content_length,
        Some(EXPECTED_CONTENT.len() as u64)
    );
    assert_eq!(&download.body.collect().await?[..], EXPECTED_CONTENT);
    let download = blob_client
        .download(Some(BlobClientDownloadOptions {
            range: Some((3..13u64).into()),
            ..Default::default()
        }))
        .await?;
    assert_eq!(
        &download.body.collect().await?[..],
        &EXPECTED_CONTENT[3..13]
    );
    assert_eq!(
        request_count.load(Ordering::SeqCst),
        5 + usize::from(create)
    );
    Ok(())
}

// Creates with a nonexistent configuration name and a valid configuration ID.
// Expected: HTTP 409 with the typed configuration-name-not-found error.
#[tokio::test]
async fn blob_access_point_create_with_nonexistent_configuration_name() -> Result<(), Box<dyn Error>>
{
    let error = create_with_invalid_binding(
        Some("nonexistent-configuration"),
        Some(CONFIGURATION_ID),
        StatusCode::Conflict,
        StorageErrorCode::BlobAccessPointConfigurationNameNotFound,
        None,
    )
    .await?;
    assert_eq!(error.status_code, StatusCode::Conflict);
    assert_eq!(
        error.error_code,
        Some(StorageErrorCode::BlobAccessPointConfigurationNameNotFound)
    );
    Ok(())
}

// Creates with a configuration ID but no configuration name.
// Expected: HTTP 400 with MissingRequiredHeader and the missing header name.
#[tokio::test]
async fn blob_access_point_create_without_configuration_name() -> Result<(), Box<dyn Error>> {
    let error = create_with_invalid_binding(
        None,
        Some(CONFIGURATION_ID),
        StatusCode::BadRequest,
        StorageErrorCode::MissingRequiredHeader,
        Some("x-ms-blob-access-point-configuration-name"),
    )
    .await?;
    assert_eq!(error.status_code, StatusCode::BadRequest);
    assert_eq!(
        error.error_code,
        Some(StorageErrorCode::MissingRequiredHeader)
    );
    assert_eq!(
        error
            .additional_error_info
            .get("HeaderName")
            .map(String::as_str),
        Some("x-ms-blob-access-point-configuration-name")
    );
    Ok(())
}

// Creates with a configuration name but no configuration ID.
// Expected: HTTP 400 with MissingRequiredHeader and the missing header name.
#[tokio::test]
async fn blob_access_point_create_without_configuration_id() -> Result<(), Box<dyn Error>> {
    let error = create_with_invalid_binding(
        Some(CONFIGURATION_NAME),
        None,
        StatusCode::BadRequest,
        StorageErrorCode::MissingRequiredHeader,
        Some("x-ms-blob-access-point-configuration-unique-id"),
    )
    .await?;
    assert_eq!(error.status_code, StatusCode::BadRequest);
    assert_eq!(
        error.error_code,
        Some(StorageErrorCode::MissingRequiredHeader)
    );
    assert_eq!(
        error
            .additional_error_info
            .get("HeaderName")
            .map(String::as_str),
        Some("x-ms-blob-access-point-configuration-unique-id")
    );
    Ok(())
}

// Creates with a configuration name and an ID belonging to another configuration.
// Expected: HTTP 409 with the typed configuration-ID-mismatch error.
#[tokio::test]
async fn blob_access_point_create_with_mismatched_configuration_id() -> Result<(), Box<dyn Error>> {
    let error = create_with_invalid_binding(
        Some(CONFIGURATION_NAME),
        Some("67676767-6767-4767-9767-676767676767"),
        StatusCode::Conflict,
        StorageErrorCode::BlobAccessPointConfigurationUniqueIdMismatch,
        None,
    )
    .await?;
    assert_eq!(error.status_code, StatusCode::Conflict);
    assert_eq!(
        error.error_code,
        Some(StorageErrorCode::BlobAccessPointConfigurationUniqueIdMismatch)
    );
    Ok(())
}

async fn create_with_invalid_binding(
    name: Option<&'static str>,
    id: Option<&'static str>,
    status: StatusCode,
    code: StorageErrorCode,
    missing_header: Option<&'static str>,
) -> Result<StorageError, Box<dyn Error>> {
    let (client, request_count) = mock_service_client(move |step, request| {
        assert_eq!(step, 0, "unexpected extra request");
        assert_request(
            request,
            Method::Put,
            "/container",
            &[("restype", "container")],
        );
        assert_binding_headers(request, name, id);
        let mut headers = Headers::new();
        headers.insert("content-type", "application/xml");
        headers.insert("x-ms-error-code", code.to_string());
        headers.insert("x-ms-request-id", "mock-request-id");
        let details = missing_header
            .map(|header| format!("<HeaderName>{header}</HeaderName>"))
            .unwrap_or_default();
        AsyncRawResponse::from_bytes(status, headers, format!(
            "<Error><Code>{code}</Code><Message>Invalid configuration binding.</Message>{details}</Error>"
        ))
    })?;
    let error = client
        .blob_container_client("container")
        .create(Some(BlobContainerClientCreateOptions {
            blob_access_point_configuration_name: name.map(str::to_owned),
            blob_access_point_configuration_unique_id: id.map(str::to_owned),
            ..Default::default()
        }))
        .await
        .expect_err("invalid binding must fail");
    let error = StorageError::try_from(error)?;
    assert_eq!(error.request_id.as_deref(), Some("mock-request-id"));
    assert_eq!(
        error.message.as_deref(),
        Some("Invalid configuration binding.")
    );
    assert_eq!(request_count.load(Ordering::SeqCst), 1);
    Ok(error)
}

// Exercises all four combinations of optional configuration request headers.
// Expected: each header is sent only when its corresponding option is supplied.
#[tokio::test]
async fn blob_access_point_create_optional_headers() -> Result<(), Box<dyn Error>> {
    for (name, id) in [
        (None, None),
        (Some(CONFIGURATION_NAME), None),
        (Some(CONFIGURATION_NAME), Some(CONFIGURATION_ID)),
        (None, Some(CONFIGURATION_ID)),
    ] {
        let (client, request_count) = mock_service_client(move |step, request| {
            assert_eq!(step, 0, "unexpected extra request");
            assert_request(
                request,
                Method::Put,
                "/container",
                &[("restype", "container")],
            );
            assert_binding_headers(request, name, id);
            AsyncRawResponse::from_bytes(StatusCode::Created, Headers::new(), Bytes::new())
        })?;
        client
            .blob_container_client("container")
            .create(Some(BlobContainerClientCreateOptions {
                blob_access_point_configuration_name: name.map(str::to_owned),
                blob_access_point_configuration_unique_id: id.map(str::to_owned),
                ..Default::default()
            }))
            .await?;
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
    }
    Ok(())
}

// Parses absent, true, false, and invalid access-point status headers.
// Expected: optional values are preserved and an invalid boolean returns a parsing error.
#[tokio::test]
async fn blob_access_point_get_properties_header_parsing() -> Result<(), Box<dyn Error>> {
    for status in [None, Some("true"), Some("false"), Some("invalid")] {
        let (client, request_count) = mock_service_client(move |step, request| {
            assert_eq!(step, 0, "unexpected extra request");
            assert_request(
                request,
                Method::Get,
                "/container",
                &[("restype", "container")],
            );
            let mut headers = Headers::new();
            if let Some(status) = status {
                headers = binding_headers();
                headers.insert("x-ms-is-blob-access-point-container", status);
            }
            AsyncRawResponse::from_bytes(StatusCode::Ok, headers, Bytes::new())
        })?;
        let properties = client
            .blob_container_client("container")
            .get_properties(None)
            .await?;
        if status == Some("invalid") {
            assert!(properties.is_blob_access_point_container().is_err());
        } else {
            assert_eq!(
                properties.is_blob_access_point_container()?,
                status.map(|value| value == "true")
            );
        }
        assert_eq!(
            properties
                .blob_access_point_configuration_name()?
                .as_deref(),
            status.map(|_| CONFIGURATION_NAME)
        );
        assert_eq!(
            properties
                .blob_access_point_configuration_unique_id()?
                .as_deref(),
            status.map(|_| CONFIGURATION_ID)
        );
        assert_eq!(request_count.load(Ordering::SeqCst), 1);
    }
    Ok(())
}
