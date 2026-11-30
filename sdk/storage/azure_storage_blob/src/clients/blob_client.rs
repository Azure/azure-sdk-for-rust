// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

pub use crate::generated::clients::BlobClient;

use crate::{
    blob_layout::{build_layout_cache, CachedLayout, LayoutEndpoint},
    cache::AutoRefreshingCache,
    generated::{
        clients::BlobClient as GeneratedBlobClient,
        models::{BlobClientDownloadInternalOptions, BlobClientGetLayoutOptions},
    },
    models::{
        BlobClientDownloadIntoResult, BlobClientDownloadOptions, BlobClientDownloadResult,
        BlobClientUploadOptions, BlobClientUploadResult, BlobDownloadProperties, HttpRange,
        LayoutAwareRouting, StorageErrorCode,
    },
    partitioned_transfer::{self, PartitionedDownloadBehavior, RawDestination},
    AppendBlobClient, BlockBlobClient, PageBlobClient, SessionOptions,
};
use async_trait::async_trait;
use azure_core::{
    credentials::TokenCredential,
    error::ErrorKind,
    fmt::SafeDebug,
    http::{
        headers::Headers, AsyncRawResponse, ClientOptions, Etag, NoFormat, RequestContent,
        StatusCode, Url, UrlExt,
    },
    tracing, Bytes, Result,
};
use std::{
    future::Future,
    ops::Range,
    sync::{Arc, OnceLock},
};

/// Options used when creating a [`BlobClient`].
#[derive(Clone, SafeDebug)]
pub struct BlobClientOptions {
    /// Allows customization of the client.
    pub client_options: ClientOptions,
    /// Options for session token authentication.
    pub session_options: Option<SessionOptions>,
    /// Specifies the version of the operation to use for requests.
    pub version: String,
}

impl Default for BlobClientOptions {
    fn default() -> Self {
        Self {
            client_options: ClientOptions::default(),
            session_options: None,
            version: crate::generated::clients::BlobClientOptions::default().version,
        }
    }
}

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
                format!("{blob_url} is not a valid base URL."),
            ));
        }

        let mut options = options.unwrap_or_default();
        let pipeline = super::build_pipeline(
            &blob_url,
            credential,
            options.session_options.as_ref(),
            &mut options.client_options,
            &options.version,
        )?;

        Ok(Self {
            endpoint: blob_url,
            pipeline,
            version: options.version,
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
        let options = options.unwrap_or_default();
        let parallel = options
            .parallel
            .unwrap_or_else(crate::partitioned_transfer::defaults::default_concurrency);
        let partition_size = options
            .partition_size
            .unwrap_or(crate::partitioned_transfer::defaults::DEFAULT_DOWNLOAD_PARTITION_SIZE);
        let inner_client = GeneratedBlobClient {
            endpoint: self.endpoint.clone(),
            pipeline: self.pipeline.clone(),
            version: self.version.clone(),
            tracer: self.tracer.clone(),
        };
        let range = options.range.clone();
        let layout_aware_routing = options.layout_aware_routing;
        let behavior = BlobClientDownloadBehavior::new(
            inner_client,
            options.into(),
            layout_aware_routing,
            range.clone(),
        );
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
        let options = options.unwrap_or_default();
        let parallel = options
            .parallel
            .unwrap_or_else(crate::partitioned_transfer::defaults::default_concurrency);
        let partition_size = options
            .partition_size
            .unwrap_or(crate::partitioned_transfer::defaults::DEFAULT_DOWNLOAD_PARTITION_SIZE);
        let inner_client = GeneratedBlobClient {
            endpoint: self.endpoint.clone(),
            pipeline: self.pipeline.clone(),
            version: self.version.clone(),
            tracer: self.tracer.clone(),
        };
        let range = options.range.clone();
        let layout_aware_routing = options.layout_aware_routing;
        let behavior = BlobClientDownloadBehavior::new(
            inner_client,
            options.into(),
            layout_aware_routing,
            range.clone(),
        );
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

    /// Downloads a blob or range into caller-owned memory.
    ///
    /// This is the unsafe counterpart of [`BlobClient::download_into()`]. It performs the
    /// same managed (multi-part) download with the same options, but each of up to
    /// `parallel` workers copies the HTTP body directly at its range offset in the
    /// destination, instead of one task copying everything. The HTTP transport still
    /// buffers response bodies, so this isn't zero-copy.
    /// Network reads and copies to disjoint destination regions can run concurrently.
    /// In parallel mode, a response body that exceeds its assigned range is rejected
    /// before it can overwrite another range, even if the destination has spare capacity.
    ///
    /// When the first response supplies range and total-length metadata, capacity is checked
    /// before any destination byte is written. Otherwise, its body is copied as a single
    /// download, and insufficient capacity can be detected after partial writes.
    /// Later range requests use the first response's ETag when available; an ETag isn't
    /// required. Conditions in `options` apply to the first request. The result's `len` is
    /// the number of bytes written, and its properties and headers come from the first response.
    ///
    /// An error can be returned while other HTTP reads are still running.
    /// Errors and cancellation can leave the destination partially
    /// written, without reporting which bytes changed.
    ///
    /// Dropping the returned future stops all writes before the destructor returns, and
    /// **can block** briefly while a copy that's already in progress finishes. Background
    /// HTTP reads can continue after that, but they can't touch the destination again.
    ///
    /// # Arguments
    ///
    /// * `destination` - Pointer to the first byte to write.
    /// * `capacity` - Number of bytes available at `destination`.
    /// * `options` - Optional configuration for the request.
    ///
    /// # Errors
    ///
    /// Returns an error if `destination` is null, `capacity` is larger than [`isize::MAX`],
    /// the range is empty, the data is larger than `capacity`, a parallel response body exceeds its range,
    /// the download is incomplete, or a request or worker fails.
    ///
    /// # Panics
    ///
    /// Panics if computing the range's exclusive end overflows `usize` while arithmetic
    /// overflow checks are enabled.
    ///
    /// # Safety
    ///
    /// * `destination` must be valid for writes of `capacity` bytes within a single live
    ///   allocation. Byte alignment is enough, and the memory can be uninitialized.
    ///   `destination` must be non-null even when `capacity` is zero.
    /// * The allocation must stay at the same address, and nothing else may read or write
    ///   the `capacity` bytes, from this call until the returned future completes or is
    ///   dropped. That includes device access.
    /// * After that, you can reuse or free the memory immediately.
    ///
    /// Prefer [`BlobClient::download_into()`] if you have a mutable slice.
    ///
    /// # Examples
    ///
    /// ```rust no_run
    /// # use azure_storage_blob::BlobClient;
    /// # async fn example(blob: &BlobClient) -> azure_core::Result<()> {
    /// let mut buffer = vec![0u8; 64 * 1024 * 1024];
    /// // SAFETY: `buffer` isn't moved or accessed until the download completes.
    /// let result = unsafe {
    ///     blob.download_into_raw(buffer.as_mut_ptr(), buffer.len(), None)
    /// }
    /// .await?;
    /// assert!(result.len <= buffer.len());
    /// # Ok(()) }
    /// ```
    pub unsafe fn download_into_raw<'a>(
        &'a self,
        destination: *mut u8,
        capacity: usize,
        options: Option<BlobClientDownloadOptions<'a>>,
    ) -> impl Future<Output = Result<BlobClientDownloadIntoResult>> + Send + 'a {
        // SAFETY: The caller upholds this method's safety contract, which matches the
        // constructor's. Wrapping the pointer here keeps it out of the future's captured state.
        let destination = unsafe { RawDestination::new(destination, capacity) };
        self.download_into_raw_internal(destination, options)
    }

    #[tracing::function("Storage.Blob.Blob.download_into_raw")]
    async fn download_into_raw_internal(
        &self,
        destination: RawDestination,
        options: Option<BlobClientDownloadOptions<'_>>,
    ) -> Result<BlobClientDownloadIntoResult> {
        let options = options.unwrap_or_default();
        let parallel = options
            .parallel
            .unwrap_or_else(crate::partitioned_transfer::defaults::default_concurrency);
        let partition_size = options
            .partition_size
            .unwrap_or(crate::partitioned_transfer::defaults::DEFAULT_DOWNLOAD_PARTITION_SIZE);
        let inner_client = GeneratedBlobClient {
            endpoint: self.endpoint.clone(),
            pipeline: self.pipeline.clone(),
            version: self.version.clone(),
            tracer: self.tracer.clone(),
        };
        let range = options.range.clone();
        let layout_aware_routing = options.layout_aware_routing;
        let behavior = BlobClientDownloadBehavior::new(
            inner_client,
            options.into(),
            layout_aware_routing,
            range.clone(),
        );
        let (_, headers, len) = partitioned_transfer::download_into_raw(
            destination,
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
    client: Arc<GeneratedBlobClient>,
    options: BlobClientDownloadInternalOptions<'a>,
    layout_aware_routing: LayoutAwareRouting,
    /// The caller-requested range, which `options.range` does not retain because it is rewritten for each partition.
    requested_range: Option<HttpRange>,
    layout_cache: OnceLock<AutoRefreshingCache<(), CachedLayout>>,
}

impl<'a> BlobClientDownloadBehavior<'a> {
    fn new(
        client: GeneratedBlobClient,
        options: BlobClientDownloadInternalOptions<'a>,
        layout_aware_routing: LayoutAwareRouting,
        requested_range: Option<HttpRange>,
    ) -> Self {
        Self {
            client: Arc::new(client),
            options,
            layout_aware_routing,
            requested_range,
            layout_cache: OnceLock::new(),
        }
    }

    /// Resolves the endpoint serving `range` from the fetched layout.
    async fn resolve_endpoint(&self, range: Option<&Range<usize>>) -> Result<Option<String>> {
        let (Some(cache), Some(range)) = (self.layout_cache.get(), range) else {
            return Ok(None);
        };
        let cached = cache.get(&()).await?;
        Ok(cached
            .layout()
            .and_then(|layout| layout.ideal_endpoint(range.start as i64))
            .map(str::to_owned))
    }

    fn layout_options(&self) -> BlobClientGetLayoutOptions<'static> {
        BlobClientGetLayoutOptions {
            encryption_algorithm: self.options.encryption_algorithm,
            encryption_key: self.options.encryption_key.clone(),
            encryption_key_sha256: self.options.encryption_key_sha256.clone(),
            if_match: self.options.if_match.clone(),
            if_modified_since: self.options.if_modified_since,
            if_none_match: self.options.if_none_match.clone(),
            if_tags: self.options.if_tags.clone(),
            if_unmodified_since: self.options.if_unmodified_since,
            lease_id: self.options.lease_id.clone(),
            range: self.requested_range.clone(),
            snapshot: self.options.snapshot.clone(),
            timeout: self.options.timeout,
            version_id: self.options.version_id.clone(),
            ..Default::default()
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
        let mut opt = self.options.clone();
        if let Some(endpoint) = self.resolve_endpoint(range.as_ref()).await? {
            opt.method_options.context = opt
                .method_options
                .context
                .clone()
                .with_value(LayoutEndpoint(endpoint));
        }
        opt.range = range.map(HttpRange::from);
        if let Some(etag) = etag_lock {
            opt.if_match = Some(etag);
            opt.if_none_match = None;
            opt.if_modified_since = None;
            opt.if_unmodified_since = None;
            opt.if_tags = None;
        }
        self.client
            .download_internal(Some(opt))
            .await
            .map(AsyncRawResponse::from)
    }

    async fn prepare(&self, initial_headers: &Headers, etag_lock: Option<&Etag>) -> Result<()> {
        if self.layout_aware_routing != LayoutAwareRouting::Enabled {
            return Ok(());
        }
        if initial_headers.get_optional_str(&"x-ms-download-hint".into()) != Some("layout") {
            return Ok(());
        }
        let mut layout_options = self.layout_options();
        if layout_options.if_match.is_none() {
            layout_options.if_match = etag_lock.cloned();
        }
        let context = self.options.method_options.context.clone().into_owned();
        self.layout_cache
            .get_or_init(|| build_layout_cache(Arc::clone(&self.client), context, layout_options));
        Ok(())
    }
}
