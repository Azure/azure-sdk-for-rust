// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

pub use crate::generated::clients::BlockBlobClient;

use crate::{
    generated::models::{
        BlockBlobClientCommitBlockListResultHeaders, BlockBlobClientUploadInternalOptions,
        BlockBlobClientUploadInternalResultHeaders,
    },
    models::{
        BlockBlobClientCommitBlockListOptions, BlockBlobClientStageBlockOptions,
        BlockBlobClientUploadOptions, BlockBlobClientUploadResult, BlockLookupList,
    },
    partitioned_transfer::{self, PartitionedUploadBehavior},
    SessionOptions,
};
use async_trait::async_trait;
use azure_core::{
    credentials::TokenCredential,
    fmt::SafeDebug,
    http::{Body, ClientOptions, NoFormat, RequestContent, Url},
    tracing, Bytes, Result, Uuid,
};
use futures::lock::Mutex;
use std::sync::Arc;

/// Options used when creating a [`BlockBlobClient`].
#[derive(Clone, SafeDebug)]
pub struct BlockBlobClientOptions {
    /// Allows customization of the client.
    pub client_options: ClientOptions,
    /// Options for session token authentication.
    pub session_options: Option<SessionOptions>,
    /// Specifies the version of the operation to use for requests.
    pub version: String,
}

impl Default for BlockBlobClientOptions {
    fn default() -> Self {
        Self {
            client_options: ClientOptions::default(),
            session_options: None,
            version: crate::generated::clients::BlockBlobClientOptions::default().version,
        }
    }
}

impl BlockBlobClient {
    /// Creates a new BlockBlobClient from a block blob URL.
    ///
    /// # Arguments
    ///
    /// * `blob_url` - The full URL of the block blob, for example `https://myaccount.blob.core.windows.net/mycontainer/myblob`.
    ///   The caller is responsible for percent-encoding the URL correctly; it will be used as-is.
    /// * `credential` - An optional implementation of [`TokenCredential`] that can provide an Entra ID token to use when authenticating.
    /// * `options` - Optional configuration for the client.
    #[tracing::new("Storage.Blob.BlockBlob")]
    pub fn new(
        blob_url: Url,
        credential: Option<Arc<dyn TokenCredential>>,
        options: Option<BlockBlobClientOptions>,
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

    /// Gets the URL of the blob.
    pub fn url(&self) -> &Url {
        &self.endpoint
    }

    /// Uploads content to a block blob, overwriting any existing blob by default.
    ///
    /// Updating an existing block blob overwrites any existing metadata on the blob. Use [`BlockBlobClientUploadOptions::if_not_exists()`] to fail instead of overwriting.
    /// To perform a partial update of the content of a block blob, use [`stage_block`](Self::stage_block) and [`commit_block_list`](Self::commit_block_list) directly.
    ///
    /// # Arguments
    ///
    /// * `content` - The content to upload.
    /// * `options` - Optional parameters for the request.
    #[tracing::function("Storage.Blob.BlockBlob.upload")]
    pub async fn upload(
        &self,
        content: RequestContent<Bytes, NoFormat>,
        options: Option<BlockBlobClientUploadOptions<'_>>,
    ) -> Result<BlockBlobClientUploadResult> {
        let options = options.unwrap_or_default();
        let parallel = options
            .parallel
            .unwrap_or_else(crate::partitioned_transfer::defaults::default_concurrency);
        let partition_size = options
            .partition_size
            .unwrap_or(crate::partitioned_transfer::defaults::DEFAULT_UPLOAD_PARTITION_SIZE);
        // Construct exhaustively to catch new options.
        let oneshot_options = BlockBlobClientUploadInternalOptions {
            blob_cache_control: options.blob_cache_control.clone(),
            blob_content_disposition: options.blob_content_disposition.clone(),
            blob_content_encoding: options.blob_content_encoding.clone(),
            blob_content_language: options.blob_content_language.clone(),
            blob_content_md5: options.blob_content_md5.clone(),
            blob_content_type: options.blob_content_type.clone(),
            blob_tags_string: options.blob_tags_string.clone(),
            encryption_algorithm: options.encryption_algorithm,
            encryption_key: options.encryption_key.clone(),
            encryption_key_sha256: options.encryption_key_sha256.clone(),
            encryption_scope: options.encryption_scope.clone(),
            if_match: options.if_match.clone(),
            if_modified_since: options.if_modified_since,
            if_none_match: options.if_none_match.clone(),
            if_tags: options.if_tags.clone(),
            if_unmodified_since: options.if_unmodified_since,
            immutability_policy_expiry: options.immutability_policy_expiry,
            immutability_policy_mode: options.immutability_policy_mode,
            lease_id: options.lease_id.clone(),
            legal_hold: options.legal_hold,
            metadata: options.metadata.clone(),
            method_options: options.method_options.clone(),
            default_request_priority: options.default_request_priority,
            structured_body_type: None,
            structured_content_length: None,
            tier: options.tier.clone(),
            timeout: options.per_request_timeout,
            transactional_content_crc64: None,
            transactional_content_md5: None,
        };
        let stage_block_options = BlockBlobClientStageBlockOptions {
            encryption_algorithm: options.encryption_algorithm,
            encryption_key: options.encryption_key.clone(),
            encryption_key_sha256: options.encryption_key_sha256.clone(),
            encryption_scope: options.encryption_scope.clone(),
            lease_id: options.lease_id.clone(),
            method_options: options.method_options.clone(),
            default_request_priority: options.default_request_priority,
            timeout: options.per_request_timeout,
            transactional_content_crc64: None,
            transactional_content_md5: None,
        };
        let commit_block_list_options = BlockBlobClientCommitBlockListOptions {
            blob_cache_control: options.blob_cache_control,
            blob_content_disposition: options.blob_content_disposition,
            blob_content_encoding: options.blob_content_encoding,
            blob_content_language: options.blob_content_language,
            blob_content_md5: options.blob_content_md5,
            blob_content_type: options.blob_content_type,
            blob_tags_string: options.blob_tags_string,
            encryption_algorithm: options.encryption_algorithm,
            encryption_key: options.encryption_key,
            encryption_key_sha256: options.encryption_key_sha256,
            encryption_scope: options.encryption_scope,
            if_match: options.if_match,
            if_modified_since: options.if_modified_since,
            if_none_match: options.if_none_match,
            if_tags: options.if_tags,
            if_unmodified_since: options.if_unmodified_since,
            immutability_policy_expiry: options.immutability_policy_expiry,
            immutability_policy_mode: options.immutability_policy_mode,
            lease_id: options.lease_id,
            legal_hold: options.legal_hold,
            metadata: options.metadata,
            method_options: options.method_options,
            default_request_priority: options.default_request_priority,
            tier: options.tier,
            timeout: options.per_request_timeout,
            transactional_content_crc64: None,
            transactional_content_md5: None,
        };
        let behavior = BlockBlobClientUploadBehavior::new(
            self,
            oneshot_options,
            stage_block_options,
            commit_block_list_options,
        );
        partitioned_transfer::upload(content.into(), parallel, partition_size, &behavior).await?;
        behavior.result.into_inner().ok_or_else(|| {
            azure_core::Error::with_message(
                azure_core::error::ErrorKind::Other,
                "Upload completed without setting result.",
            )
        })
    }
}

struct BlockInfo {
    offset: u64,
    block_id: Uuid,
}

struct BlockBlobClientUploadBehavior<'c, 'opt> {
    client: &'c BlockBlobClient,
    oneshot_options: BlockBlobClientUploadInternalOptions<'opt>,
    stage_block_options: BlockBlobClientStageBlockOptions<'opt>,
    commit_block_list_options: BlockBlobClientCommitBlockListOptions<'opt>,
    blocks: Mutex<Vec<BlockInfo>>,
    result: Mutex<Option<BlockBlobClientUploadResult>>,
}

impl<'c, 'opt> BlockBlobClientUploadBehavior<'c, 'opt> {
    fn new(
        client: &'c BlockBlobClient,
        oneshot_options: BlockBlobClientUploadInternalOptions<'opt>,
        stage_block_options: BlockBlobClientStageBlockOptions<'opt>,
        commit_block_list_options: BlockBlobClientCommitBlockListOptions<'opt>,
    ) -> Self {
        Self {
            client,
            oneshot_options,
            stage_block_options,
            commit_block_list_options,
            blocks: Mutex::new(vec![]),
            result: Mutex::new(None),
        }
    }
}

#[async_trait]
impl PartitionedUploadBehavior for BlockBlobClientUploadBehavior<'_, '_> {
    async fn transfer_oneshot(&self, content: Body) -> Result<()> {
        // This should only ever be called by a managed uploader when the length is known.
        // Otherwise, we can only buffer or error.
        // Buffering strategy must be left to the caller, so we must error.
        let Some(content_len) = content.len() else {
            return Err(azure_core::Error::with_message(
                azure_core::error::ErrorKind::Io,
                "length unknown",
            ));
        };
        let rsp = self
            .client
            .upload_internal(
                content.into(),
                content_len,
                Some(self.oneshot_options.clone()),
            )
            .await?;
        *self.result.lock().await = Some(BlockBlobClientUploadResult {
            content_md5: rsp.content_md5()?,
            content_crc64: rsp.content_crc64()?,
            encryption_key_sha256: rsp.encryption_key_sha256()?,
            encryption_scope: rsp.encryption_scope()?,
            etag: rsp.etag()?,
            is_server_encrypted: rsp.is_server_encrypted()?,
            last_modified: rsp.last_modified()?,
            version_id: rsp.version_id()?,
            raw_response: rsp.to_raw_response(),
        });
        Ok(())
    }

    async fn transfer_partition(&self, offset: u64, content: Body) -> Result<()> {
        // This should only ever be called by a managed uploader when the length is known.
        // Otherwise, we can only buffer or error.
        // Buffering strategy must be left to the caller, so we must error.
        let Some(content_len) = content.len() else {
            return Err(azure_core::Error::with_message(
                azure_core::error::ErrorKind::Io,
                "length unknown",
            ));
        };
        let block_id = Uuid::new_v4();
        {
            self.blocks
                .lock()
                .await
                .push(BlockInfo { offset, block_id });
        }
        self.client
            .stage_block(
                block_id.as_bytes(),
                content_len,
                content.into(),
                Some(self.stage_block_options.clone()),
            )
            .await?;
        Ok(())
    }

    async fn initialize(&self, _content_len: std::option::Option<u64>) -> Result<()> {
        Ok(())
    }

    async fn finalize(&self) -> Result<()> {
        let mut blocks = self.blocks.lock().await;
        blocks.sort_by_key(|left| left.offset);
        let blocklist = BlockLookupList {
            latest: Some(
                blocks
                    .iter()
                    .map(|bi| bi.block_id.as_bytes().to_vec())
                    .collect(),
            ),
            ..Default::default()
        };
        let rsp = self
            .client
            .commit_block_list(
                blocklist.try_into()?,
                Some(self.commit_block_list_options.clone()),
            )
            .await?;
        *self.result.lock().await = Some(BlockBlobClientUploadResult {
            content_md5: rsp.content_md5()?,
            content_crc64: rsp.content_crc64()?,
            encryption_key_sha256: rsp.encryption_key_sha256()?,
            encryption_scope: rsp.encryption_scope()?,
            etag: rsp.etag()?,
            is_server_encrypted: rsp.is_server_encrypted()?,
            last_modified: rsp.last_modified()?,
            version_id: rsp.version_id()?,
            raw_response: rsp.to_raw_response(),
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{BlockBlobClient, BlockBlobClientOptions, BlockBlobClientUploadOptions};
    use azure_core::{
        http::{
            headers::{HeaderName, Headers},
            AsyncRawResponse, ClientOptions, Method, RequestContent, StatusCode, Transport, Url,
        },
        Bytes,
    };
    use azure_core_test::http::MockHttpClient;
    use futures::FutureExt;
    use std::{
        num::NonZero,
        sync::{Arc, Mutex},
    };

    #[tokio::test]
    async fn upload_default_request_priority_forwarding() -> azure_core::Result<()> {
        for default_request_priority in [None, Some(0), Some(1), Some(7), Some(8), Some(u32::MAX)] {
            for partition_size in [2, 8] {
                let requests = Arc::new(Mutex::new(Vec::new()));
                let observed = requests.clone();
                let transport = Transport::new(Arc::new(MockHttpClient::new(move |request| {
                    assert_eq!(request.method(), Method::Put);
                    let expected = default_request_priority.map(|value| value.to_string());
                    assert_eq!(
                        request
                            .headers()
                            .get_optional_str(&HeaderName::from_static("x-ms-request-priority")),
                        expected.as_deref()
                    );
                    observed.lock().unwrap().push(
                        request
                            .url()
                            .query_pairs()
                            .find(|(name, _)| name == "comp")
                            .map(|(_, value)| value.into_owned()),
                    );
                    async {
                        Ok(AsyncRawResponse::from_bytes(
                            StatusCode::Created,
                            Headers::new(),
                            Bytes::new(),
                        ))
                    }
                    .boxed()
                })));
                let client = BlockBlobClient::new(
                    Url::parse("https://example.blob.core.windows.net/container/blob")?,
                    None,
                    Some(BlockBlobClientOptions {
                        client_options: ClientOptions {
                            transport: Some(transport),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                )?;
                client
                    .upload(
                        RequestContent::from(b"data".to_vec()),
                        Some(BlockBlobClientUploadOptions {
                            default_request_priority,
                            partition_size: NonZero::new(partition_size),
                            parallel: NonZero::new(1),
                            ..Default::default()
                        }),
                    )
                    .await?;

                let requests = requests.lock().unwrap();
                if partition_size == 8 {
                    assert_eq!(*requests, vec![None]);
                } else {
                    assert_eq!(requests.len(), 3);
                    for operation in &requests[..2] {
                        assert_eq!(operation.as_deref(), Some("block"));
                    }
                    assert_eq!(requests[2].as_deref(), Some("blocklist"));
                }
            }
        }
        Ok(())
    }
}
