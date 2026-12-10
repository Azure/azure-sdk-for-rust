// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

pub use crate::generated::clients::{BlobClient, BlobClientOptions};

use crate::{
    content_validation,
    generated::{
        clients::BlobClient as GeneratedBlobClient, models::BlobClientDownloadInternalOptions,
    },
    models::{
        BlobClientDownloadIntoResult, BlobClientDownloadOptions, BlobClientDownloadResult,
        BlobClientUploadOptions, BlobClientUploadResult, BlobDownloadProperties,
        DownloadContentValidation, HttpRange, StorageErrorCode,
    },
    partitioned_transfer::{self, PartitionedDownloadBehavior},
    AppendBlobClient, BlockBlobClient, PageBlobClient,
};
use async_trait::async_trait;
use azure_core::{
    base64,
    credentials::TokenCredential,
    error::ErrorKind,
    http::{
        policies::{auth::BearerTokenAuthorizationPolicy, Policy},
        AsyncRawResponse, ClientMethodOptions, Etag, NoFormat, Pipeline, RequestContent,
        StatusCode, Url, UrlExt,
    },
    stream::BytesStream,
    tracing, Bytes, Error, Result,
};
use futures::TryStreamExt;
use std::{num::NonZero, ops::Range, sync::Arc};

const KB: u64 = 1024;
const MB: u64 = 1024 * KB;

impl BlobClient {
    /// Creates a new BlobClient from a blob URL.
    ///
    /// # Arguments
    ///
    /// * `blob_url` - The full URL of the blob, for example `https://myaccount.blob.core.windows.net/mycontainer/myblob`.
    ///   The caller is responsible for percent-encoding the URL correctly; it will be used as-is.
    /// * `credential` - An optional implementation of [`TokenCredential`] that can provide an Entra ID token to use when authenticating.
    /// * `options` - Optional configuration for the client.
    #[tracing::new("Storage.Blob.Blob")]
    pub fn new(
        blob_url: Url,
        credential: Option<Arc<dyn TokenCredential>>,
        options: Option<BlobClientOptions>,
    ) -> Result<Self> {
        // Storage endpoints must be base URLs.
        if blob_url.cannot_be_a_base() {
            return Err(azure_core::Error::with_message(
                azure_core::error::ErrorKind::Other,
                format!("{blob_url} is not a valid base URL"),
            ));
        }

        let mut options = options.unwrap_or_default();
        super::apply_client_defaults(&mut options.client_options);

        let mut per_retry_policies: Vec<Arc<dyn Policy>> = Vec::default();
        if let Some(token_credential) = credential {
            if !blob_url.scheme().starts_with("https") {
                return Err(azure_core::Error::with_message(
                    azure_core::error::ErrorKind::Other,
                    format!("{blob_url} must use https"),
                ));
            }
            per_retry_policies.push(Arc::new(BearerTokenAuthorizationPolicy::new(
                token_credential,
                vec!["https://storage.azure.com/.default"],
            )));
        }

        let pipeline = Pipeline::new(
            option_env!("CARGO_PKG_NAME"),
            option_env!("CARGO_PKG_VERSION"),
            options.client_options.clone(),
            Vec::default(),
            per_retry_policies,
            None,
        );

        Ok(Self {
            endpoint: blob_url,
            version: options.version,
            pipeline,
        })
    }

    /// Returns a new instance of AppendBlobClient.
    pub fn append_blob_client(&self) -> AppendBlobClient {
        AppendBlobClient {
            endpoint: self.endpoint.clone(),
            pipeline: self.pipeline.clone(),
            version: self.version.clone(),
            tracer: self.tracer.clone(),
        }
    }

    /// Returns a new instance of BlockBlobClient.
    pub fn block_blob_client(&self) -> BlockBlobClient {
        BlockBlobClient {
            endpoint: self.endpoint.clone(),
            pipeline: self.pipeline.clone(),
            version: self.version.clone(),
            tracer: self.tracer.clone(),
        }
    }

    /// Returns a new instance of PageBlobClient.
    pub fn page_blob_client(&self) -> PageBlobClient {
        PageBlobClient {
            endpoint: self.endpoint.clone(),
            pipeline: self.pipeline.clone(),
            version: self.version.clone(),
            tracer: self.tracer.clone(),
        }
    }

    /// Gets the URL of the resource this client is configured for.
    pub fn url(&self) -> &Url {
        &self.endpoint
    }

    /// Creates a new BlobClient targeting a specific blob version.
    ///
    /// # Arguments
    ///
    /// * `version_id` - The version ID of the blob to target.
    pub fn with_version(&self, version_id: &str) -> Result<Self> {
        let mut versioned_endpoint = self.endpoint.clone();
        {
            let mut query_builder = versioned_endpoint.query_builder();
            query_builder.set_pair("versionid", version_id);
            query_builder.build();
        }

        Ok(Self {
            endpoint: versioned_endpoint,
            pipeline: self.pipeline.clone(),
            version: self.version.clone(),
            tracer: self.tracer.clone(),
        })
    }

    /// Creates a new BlobClient targeting a specific blob snapshot.
    ///
    /// # Arguments
    ///
    /// * `snapshot` - The snapshot ID of the blob to target.
    pub fn with_snapshot(&self, snapshot: &str) -> Result<Self> {
        let mut snapshot_endpoint = self.endpoint.clone();
        {
            let mut query_builder = snapshot_endpoint.query_builder();
            query_builder.set_pair("snapshot", snapshot);
            query_builder.build();
        }

        Ok(Self {
            endpoint: snapshot_endpoint,
            pipeline: self.pipeline.clone(),
            version: self.version.clone(),
            tracer: self.tracer.clone(),
        })
    }

    /// Downloads a blob and its contents from the service.
    ///
    /// This operation performs a managed (multi-part) download, splitting the blob into
    /// parallel range requests for better performance on large blobs. The returned
    /// [`BlobClientDownloadResult::body`] contains the complete blob data, while
    /// [`BlobClientDownloadResult::properties`] and [`BlobClientDownloadResult::headers`]
    /// reflect only the initial response's metadata and properties.
    ///
    /// If the streamed bytes of this blob are to be collected into contiguous memory,
    /// consider instead calling [`BlobClient::download_into`] with a pre-allocated buffer
    /// to avoid unnecessary copies and allocations.
    ///
    /// # Arguments
    ///
    /// * `options` - Optional configuration for the request.
    ///
    /// # Notes
    ///
    /// By default, storage clients create their HTTP transport via
    /// [`azure_core::http::new_http_client()`] with automatic decompression disabled.
    /// If you set a custom transport in [`BlobClientOptions`] without also disabling
    /// automatic decompression, partitioned downloads may not succeed.
    #[tracing::function("Storage.Blob.Blob.download")]
    pub async fn download(
        &self,
        options: Option<BlobClientDownloadOptions<'_>>,
    ) -> Result<BlobClientDownloadResult> {
        let OrganizedDownloadOptions {
            options,
            parallel,
            partition_size,
            range,
            content_validation,
        } = organize_download_options(options.unwrap_or_default())?;
        let inner_client = GeneratedBlobClient {
            endpoint: self.endpoint.clone(),
            pipeline: self.pipeline.clone(),
            version: self.version.clone(),
            tracer: self.tracer.clone(),
        };
        let behavior = BlobClientDownloadBehavior::new(inner_client, options, content_validation);
        let response =
            partitioned_transfer::download(range, parallel, partition_size, Arc::new(behavior))
                .await?;
        BlobClientDownloadResult::from_headers(response)
    }

    /// Downloads a blob and its contents from the service.
    ///
    /// This operation performs a managed (multi-part) download, splitting the blob into
    /// parallel range requests for better performance on large blobs. The downloaded bytes are
    /// written directly into the provided `buffer`.
    ///
    /// # Arguments
    ///
    /// * `buffer` - Destination buffer to write the downloaded blob data into.
    /// * `options` - Optional configuration for the request.
    ///
    /// # Notes
    ///
    /// By default, storage clients create their HTTP transport via
    /// [`azure_core::http::new_http_client()`] with automatic decompression disabled.
    /// If you set a custom transport in [`BlobClientOptions`] without also disabling
    /// automatic decompression, partitioned downloads may not succeed.
    #[tracing::function("Storage.Blob.Blob.download_into")]
    pub async fn download_into(
        &self,
        buffer: &mut [u8],
        options: Option<BlobClientDownloadOptions<'_>>,
    ) -> Result<BlobClientDownloadIntoResult> {
        let OrganizedDownloadOptions {
            options,
            parallel,
            partition_size,
            range,
            content_validation,
        } = organize_download_options(options.unwrap_or_default())?;
        let inner_client = GeneratedBlobClient {
            endpoint: self.endpoint.clone(),
            pipeline: self.pipeline.clone(),
            version: self.version.clone(),
            tracer: self.tracer.clone(),
        };
        let behavior = BlobClientDownloadBehavior::new(inner_client, options, content_validation);
        let (_, headers, len) = partitioned_transfer::download_into(
            buffer,
            range,
            parallel,
            partition_size,
            Arc::new(behavior),
        )
        .await?;
        Ok(BlobClientDownloadIntoResult {
            len,
            properties: BlobDownloadProperties::from_headers(&headers)?,
            headers,
        })
    }

    /// Uploads content to a block blob, overwriting any existing blob by default.
    ///
    /// Updating an existing block blob overwrites any existing metadata on the blob. Use [`BlobClientUploadOptions::if_not_exists()`] to fail instead of overwriting.
    /// To perform a partial update of the content of a block blob, use [`BlockBlobClient::stage_block()`] and [`BlockBlobClient::commit_block_list()`] directly.
    ///
    /// # Arguments
    ///
    /// * `content` - The content to upload.
    /// * `options` - Optional parameters for the request.
    pub async fn upload(
        &self,
        content: RequestContent<Bytes, NoFormat>,
        options: Option<BlobClientUploadOptions<'_>>,
    ) -> Result<BlobClientUploadResult> {
        self.block_blob_client().upload(content, options).await
    }

    /// Checks if the blob exists.
    ///
    /// Returns `true` if the blob exists, `false` if the blob does not exist, and propagates all other errors.
    pub async fn exists(&self) -> Result<bool> {
        match self.get_properties(None).await {
            Ok(_) => Ok(true),
            Err(e) if e.http_status() == Some(StatusCode::NotFound) => match e.kind() {
                ErrorKind::HttpResponse {
                    error_code: Some(error_code),
                    ..
                } if error_code == StorageErrorCode::BlobNotFound.as_ref()
                    || error_code == StorageErrorCode::ContainerNotFound.as_ref() =>
                {
                    Ok(false)
                }
                // Propagate all other error types.
                _ => Err(e),
            },
            Err(e) => Err(e),
        }
    }
}

struct BlobClientDownloadBehavior<'a> {
    client: GeneratedBlobClient,
    options: BlobClientDownloadInternalOptions<'a>,
    content_validation: DownloadContentValidation,
}

impl<'a> BlobClientDownloadBehavior<'a> {
    fn new(
        client: GeneratedBlobClient,
        options: BlobClientDownloadInternalOptions<'a>,
        content_validation: DownloadContentValidation,
    ) -> Self {
        Self {
            client,
            options,
            content_validation,
        }
    }
}

#[async_trait]
impl PartitionedDownloadBehavior for BlobClientDownloadBehavior<'_> {
    async fn transfer_range(
        &self,
        range: Option<Range<usize>>,
        etag_lock: Option<Etag>,
    ) -> Result<AsyncRawResponse> {
        const SM_TYPE: &str = "XSM/1.0; properties=crc64";
        let mut opt = self.options.clone();
        opt.range = range.map(HttpRange::from);
        if let Some(etag) = etag_lock {
            opt.if_match = Some(etag);
            opt.if_none_match = None;
            opt.if_modified_since = None;
            opt.if_unmodified_since = None;
            opt.if_tags = None;
        }
        if let DownloadContentValidation::Crc64Nvme | DownloadContentValidation::Auto =
            self.content_validation
        {
            match &opt.range {
                Some(range) if range.length().map(|len| len <= 4 * MB).unwrap_or(false) => {
                    opt.range_get_content_crc64 = Some(true)
                }
                _ => opt.structured_body_type = Some(SM_TYPE.into()),
            }
        }
        let response = self.client.download_internal(Some(opt)).await?;
        if let Some(structured_body_type) = response
            .headers()
            .get_optional_str(&"x-ms-structured-body".into())
        {
            if structured_body_type != SM_TYPE {
                return Err(Error::with_message(
                    ErrorKind::Other,
                    format!(
                        "Unexpected structured body type: {structured_body_type}. Expected: {SM_TYPE}"
                    ),
                ));
            }
            let (status, headers, body) = response.deconstruct();
            let decode_body = content_validation::structured_message::decode::decode(
                body.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
                    .into_async_read(),
            );
            Ok(AsyncRawResponse::new(
                status,
                headers,
                Box::pin(decode_body),
            ))
        } else if let Some(crc64) = response
            .headers()
            .get_optional_str(&"x-ms-content-crc64".into())
            .map(|s| s.to_string())
        {
            let (status, headers, body) = response.deconstruct();
            let content = body.collect().await?;
            let expected_crc = base64::decode(crc64)?;
            let mut digest = crc_fast::Digest::new(crc_fast::CrcAlgorithm::Crc64Nvme);
            digest.update(&content);
            let actual_crc = digest.finalize().to_le_bytes();
            if expected_crc != actual_crc {
                return Err(Error::with_message(
                    ErrorKind::Other,
                    "CRC64 validation failed for the downloaded content.",
                ));
            }
            Ok(AsyncRawResponse::new(
                status,
                headers,
                Box::pin(BytesStream::new(content)),
            ))
        } else if let Some(md5) = response
            .headers()
            .get_optional_str(&"content-md5".into())
            .map(|s| s.to_string())
        {
            todo!("shouldn't be auto-validating unless `content_validation` is what's in use")
        } else {
            Ok(response.into())
        }
    }
}

struct OrganizedDownloadOptions<'a> {
    options: BlobClientDownloadInternalOptions<'a>,
    parallel: NonZero<usize>,
    partition_size: NonZero<usize>,
    range: Option<HttpRange>,
    content_validation: DownloadContentValidation,
}
fn organize_download_options(
    options: BlobClientDownloadOptions<'_>,
) -> Result<OrganizedDownloadOptions<'static>> {
    #[allow(deprecated, reason = "Accepting possible deprecated user input.")]
    let content_validation = match (
        options.content_validation,
        &options.range_get_content_crc64,
        &options.range_get_content_md5,
    ) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            return Err(Error::with_message(
                    ErrorKind::Other,
                    "Cannot specify both content validation and a deprecated transactional CRC/MD5 header.",
                ));
        }
        (Some(validation), None, None) => validation,
        // if old options were provided, disable modern content validation.
        // no headers will be altered and the old options will remain honored
        (None, Some(_), _) | (None, _, Some(_)) => DownloadContentValidation::Disabled,
        (None, None, None) => Default::default(),
    };
    let parallel = options
        .parallel
        .unwrap_or_else(crate::partitioned_transfer::defaults::default_concurrency);
    let partition_size = options
        .partition_size
        .unwrap_or(crate::partitioned_transfer::defaults::DEFAULT_DOWNLOAD_PARTITION_SIZE);
    let range = options.range;
    #[allow(deprecated, reason = "Accepting possible deprecated user input.")]
    let options = BlobClientDownloadInternalOptions {
        encryption_algorithm: options.encryption_algorithm,
        encryption_key: options.encryption_key,
        encryption_key_sha256: options.encryption_key_sha256,
        if_match: options.if_match,
        if_modified_since: options.if_modified_since,
        if_none_match: options.if_none_match,
        if_tags: options.if_tags,
        if_unmodified_since: options.if_unmodified_since,
        lease_id: options.lease_id,
        // requires into_owned due to BlobClientDownloadBehavior w/ 'static Behavior
        method_options: ClientMethodOptions {
            context: options.method_options.context.into_owned(),
        },
        // handled dynamically per-request in BlobClientDownloadBehavior
        range: None,
        // already checked these are statically good to go if Some
        range_get_content_crc64: options.range_get_content_crc64,
        range_get_content_md5: options.range_get_content_md5,
        snapshot: options.snapshot,
        // handled dynamically per-request in BlobClientDownloadBehavior
        structured_body_type: None,
        timeout: options.timeout,
        version_id: options.version_id,
        // avoid `..Default::default()` to ensure new generated options are caught in future
    };

    Ok(OrganizedDownloadOptions {
        options,
        parallel,
        partition_size,
        range,
        content_validation,
    })
}
