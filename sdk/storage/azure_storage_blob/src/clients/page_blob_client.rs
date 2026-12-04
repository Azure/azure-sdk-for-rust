// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

pub use crate::generated::clients::{PageBlobClient, PageBlobClientOptions};
use crate::{
    content_validation::{self, StorageUploadBody},
    models::{
        HttpRange, PageBlobClientUploadPagesInternalOptions, PageBlobClientUploadPagesOptions,
        PageBlobClientUploadPagesResult,
    },
};

use azure_core::{
    credentials::TokenCredential,
    error::ErrorKind,
    http::{
        policies::{auth::BearerTokenAuthorizationPolicy, Policy},
        NoFormat, Pipeline, RequestContent, Response, Url,
    },
    tracing, Error, Result,
};
use bytes::Bytes;
use std::sync::Arc;

impl PageBlobClient {
    /// Creates a new PageBlobClient from a blob URL.
    ///
    /// # Arguments
    ///
    /// * `blob_url` - The full URL of the Page blob, for example `https://myaccount.blob.core.windows.net/mycontainer/myblob`.
    ///   The caller is responsible for percent-encoding the URL correctly; it will be used as-is.
    /// * `credential` - An optional implementation of [`TokenCredential`] that can provide an Entra ID token to use when authenticating.
    /// * `options` - Optional configuration for the client.
    #[tracing::new("Storage.Blob.PageBlob")]
    pub fn new(
        blob_url: Url,
        credential: Option<Arc<dyn TokenCredential>>,
        options: Option<PageBlobClientOptions>,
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

    /// Gets the URL of the blob.
    pub fn url(&self) -> &Url {
        &self.endpoint
    }

    /// Writes a range of pages to the specified page blob.
    ///
    /// # Arguments
    ///
    /// * `body` - The body of the request.
    /// * `content_length` - The length of the request.
    /// * `range` - Specifies the range of the blob to operate on.
    /// * `options` - Optional parameters for the request.
    ///
    /// ## Response Headers
    ///
    /// The returned [`Response`](azure_core::http::Response) implements the [`PageBlobClientUploadPagesInternalResultHeaders`] trait, which provides
    /// access to response headers. For example:
    ///
    /// ```ignore
    /// use azure_core::{Result, http::{Response, NoFormat}};
    /// use azure_storage_blob::models::{PageBlobClientUploadPagesInternalResult, PageBlobClientUploadPagesInternalResultHeaders};
    /// async fn example() -> Result<()> {
    ///     let response: Response<PageBlobClientUploadPagesInternalResult, NoFormat> = unimplemented!();
    ///     // Access response headers
    ///     if let Some(content_md5) = response.content_md5()? {
    ///         println!("content-md5: {:?}", content_md5);
    ///     }
    ///     if let Some(etag) = response.etag()? {
    ///         println!("etag: {:?}", etag);
    ///     }
    ///     if let Some(last_modified) = response.last_modified()? {
    ///         println!("last-modified: {:?}", last_modified);
    ///     }
    ///     Ok(())
    /// }
    /// ```
    ///
    /// ### Available headers
    /// * [`content_md5`()](crate::generated::models::PageBlobClientUploadPagesInternalResultHeaders::content_md5) - content-md5
    /// * [`etag`()](crate::generated::models::PageBlobClientUploadPagesInternalResultHeaders::etag) - etag
    /// * [`last_modified`()](crate::generated::models::PageBlobClientUploadPagesInternalResultHeaders::last_modified) - last-modified
    /// * [`blob_sequence_number`()](crate::generated::models::PageBlobClientUploadPagesInternalResultHeaders::blob_sequence_number) - x-ms-blob-sequence-number
    /// * [`content_crc64`()](crate::generated::models::PageBlobClientUploadPagesInternalResultHeaders::content_crc64) - x-ms-content-crc64
    /// * [`encryption_key_sha256`()](crate::generated::models::PageBlobClientUploadPagesInternalResultHeaders::encryption_key_sha256) - x-ms-encryption-key-sha256
    /// * [`encryption_scope`()](crate::generated::models::PageBlobClientUploadPagesInternalResultHeaders::encryption_scope) - x-ms-encryption-scope
    /// * [`is_server_encrypted`()](crate::generated::models::PageBlobClientUploadPagesInternalResultHeaders::is_server_encrypted) - x-ms-request-server-encrypted
    ///
    /// [`PageBlobClientUploadPagesInternalResultHeaders`]: crate::generated::models::PageBlobClientUploadPagesInternalResultHeaders
    #[tracing::function("Storage.Blob.PageBlobClient.uploadPages")]
    pub async fn upload_pages(
        &self,
        body: RequestContent<Bytes, NoFormat>,
        content_length: u64,
        range: HttpRange,
        options: Option<PageBlobClientUploadPagesOptions<'_>>,
    ) -> Result<Response<PageBlobClientUploadPagesResult, NoFormat>> {
        let options = options.unwrap_or_default();
        let mut content_length = content_length;
        let content_validation_options = options.content_validation;

        #[allow(deprecated, reason = "Accepting possible deprecated user input.")]
        let mut options = PageBlobClientUploadPagesInternalOptions {
            encryption_algorithm: options.encryption_algorithm,
            encryption_key: options.encryption_key,
            encryption_key_sha256: options.encryption_key_sha256,
            encryption_scope: options.encryption_scope,
            if_match: options.if_match,
            if_modified_since: options.if_modified_since,
            if_none_match: options.if_none_match,
            if_sequence_number_equal_to: options.if_sequence_number_equal_to,
            if_sequence_number_less_than: options.if_sequence_number_less_than,
            if_sequence_number_less_than_or_equal_to: options
                .if_sequence_number_less_than_or_equal_to,
            if_tags: options.if_tags,
            if_unmodified_since: options.if_unmodified_since,
            lease_id: options.lease_id,
            method_options: options.method_options,
            structured_body_type: None,
            structured_content_length: None,
            timeout: options.timeout,
            transactional_content_crc64: options.transactional_content_crc64,
            transactional_content_md5: options.transactional_content_md5,
            // avoid `..Default::default()` to ensure new generated options are caught in future
        };

        let body = content_validation::apply_upload_content_validation(
            body.into(),
            content_validation_options,
            &mut options.transactional_content_crc64,
            &mut options.transactional_content_md5,
            &mut options.structured_body_type,
            &mut options.structured_content_length,
        )?;
        if let StorageUploadBody::StructuredMessage(body) = &body {
            content_length = body.len().ok_or_else(|| {
                Error::with_message(
                    ErrorKind::Other,
                    "Expected structured message to have known length.",
                )
            })?;
        }

        self.upload_pages_internal(body.into(), content_length, range, Some(options))
            .await
            .map(|r| r.to_raw_response().into())
    }
}
