// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use std::{collections::HashMap, num::NonZero};

use azure_core::{
    fmt::SafeDebug,
    http::{pager::PagerOptions, ClientMethodOptions, Etag},
};
use time::OffsetDateTime;

use crate::models::{
    AccessTier, BlobClientDownloadInternalOptions,
    BlobContainerClientListBlobsHierarchicalInternalOptions,
    BlobContainerClientListBlobsInternalOptions, EncryptionAlgorithmType, HttpRange,
    ImmutabilityPolicyMode, ListBlobsIncludeItem,
};

/// Determines whether locality-aware routing is used for the parallel range
/// requests issued by a download.
///
/// This is a performance optimization only - the bytes returned are identical
/// regardless of the mode used. Routing is disabled by default; opt in with
/// [`LayoutAwareRouting::Enabled`] to fetch the blob's layout and send each range request
/// to the endpoint that serves it, falling back to the client's configured endpoint when no
/// layout is available.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LayoutAwareRouting {
    /// Never route range requests based on the blob's layout. All requests are sent
    /// to the client's configured endpoint.
    #[default]
    Disabled,

    /// Use locality-aware routing. The blob's layout is fetched and each range
    /// download is routed to the endpoint that serves it.
    Enabled,
}

/// Options to be passed to `BlobClient::download()`
#[derive(Clone, Default, SafeDebug)]
pub struct BlobClientDownloadOptions<'a> {
    /// The algorithm used to produce the encryption key hash. Must be provided if the encryption key is provided.
    pub encryption_algorithm: Option<EncryptionAlgorithmType>,

    /// Specifies the encryption key to use to encrypt the data provided in the request.
    pub encryption_key: Option<String>,

    /// The SHA-256 hash of the provided encryption key. Must be provided if the encryption key is provided.
    pub encryption_key_sha256: Option<String>,

    /// Specify this value to operate only on a blob with a matching Etag value.
    pub if_match: Option<Etag>,

    /// Specify this value to operate only on a blob if it has been modified since the specified date-time.
    pub if_modified_since: Option<OffsetDateTime>,

    /// Specify this value to operate only on a blob with a non-matching Etag value.
    pub if_none_match: Option<Etag>,

    /// Specifies a SQL-like where clause on blob tags to operate only on a blob with matching tags.
    pub if_tags: Option<String>,

    /// Specify this value to operate only on a blob if it has not been modified since the specified date-time.
    pub if_unmodified_since: Option<OffsetDateTime>,

    /// If specified, the operation only succeeds if the resource's lease is active and matches this ID.
    pub lease_id: Option<String>,

    /// Determines whether locality-aware routing is used for the parallel range
    /// requests issued by this download. This is a performance optimization only:
    /// the bytes returned are identical regardless of the mode.
    ///
    /// Defaults to [`LayoutAwareRouting::Disabled`].
    pub layout_aware_routing: LayoutAwareRouting,

    /// Allows customization of the method call.
    pub method_options: ClientMethodOptions<'a>,

    /// Optional. Number of concurrent network transfers to maintain for this operation.
    /// A default value will be chosen if none is provided.
    pub parallel: Option<NonZero<usize>>,

    /// Optional. Size to partition data into.
    /// A default value will be chosen if none is provided.
    pub partition_size: Option<NonZero<usize>>,

    /// Optional range of the blob to download.
    ///
    /// Accepts an [`HttpRange`] value. You can convert from standard Rust range types
    /// using `.into()`, for example `(0..100u64).into()` or `(100u64..).into()`.
    ///
    /// When set to `None`, the entire blob will be downloaded.
    pub range: Option<HttpRange>,

    /// When set to true and the request includes a Range header, the service returns the CRC64 hash for the range, as long as
    /// the range is less than or equal to 4 MiB in size.
    pub range_get_content_crc64: Option<bool>,

    /// When set to true and specified together with the `Range` header, the service returns the MD5 hash for the range, as long
    /// as the range is less than or equal to 4 MiB in size.
    pub range_get_content_md5: Option<bool>,

    /// Specifies the default request priority from 0 through 7 for each download request.
    ///
    /// Priority 0 is the highest priority, 3 is the default, and 7 is the lowest.
    /// If omitted, no priority header is sent. Values outside this range cause the service
    /// to use priority 3 instead.
    pub default_request_priority: Option<u32>,

    /// Specifies the snapshot of the blob.
    pub snapshot: Option<String>,

    /// The timeout parameter is expressed in seconds. For more information, see [Setting Timeouts for Blob Service Operations.](https://docs.microsoft.com/en-us/rest/api/storageservices/fileservices/setting-timeouts-for-blob-service-operations)
    pub timeout: Option<i32>,

    /// Specifies the version ID of the blob.
    pub version_id: Option<String>,
}

impl<'a> From<BlobClientDownloadOptions<'a>> for BlobClientDownloadInternalOptions<'_> {
    fn from(value: BlobClientDownloadOptions) -> Self {
        // Construct exhaustively to catch new options.
        Self {
            encryption_algorithm: value.encryption_algorithm,
            encryption_key: value.encryption_key,
            encryption_key_sha256: value.encryption_key_sha256,
            if_match: value.if_match,
            if_modified_since: value.if_modified_since,
            if_none_match: value.if_none_match,
            if_tags: value.if_tags,
            if_unmodified_since: value.if_unmodified_since,
            lease_id: value.lease_id,
            // requires into_owned due to BlobClientDownloadBehavior w/ 'static Behavior
            method_options: ClientMethodOptions {
                context: value.method_options.context.into_owned(),
            },
            range: None,
            range_get_content_crc64: value.range_get_content_crc64,
            range_get_content_md5: value.range_get_content_md5,
            default_request_priority: value.default_request_priority,
            snapshot: value.snapshot,
            structured_body_type: None,
            timeout: value.timeout,
            version_id: value.version_id,
        }
    }
}

/// Options to be passed to [`BlobContainerClient::list_blobs`](crate::BlobContainerClient::list_blobs).
#[derive(Clone, Default, SafeDebug)]
pub struct BlobContainerClientListBlobsOptions<'a> {
    /// Filters the results to return only names that are ordered before this value.
    #[cfg(feature = "arrow")]
    pub end_before: Option<String>,

    /// Specify to include additional, optional information.
    pub include: Option<Vec<ListBlobsIncludeItem>>,

    /// An opaque string value that identifies the portion of the result set to return with this operation.
    pub marker: Option<String>,

    /// Specifies the maximum number of resources to return.
    pub maxresults: Option<i32>,

    /// Allows customization of the method call.
    pub method_options: PagerOptions<'a>,

    /// Filters the results to return only resources whose name begins with the specified prefix.
    pub prefix: Option<String>,

    /// Specifies the default request priority from 0 through 7 for each page request.
    ///
    /// Priority 0 is the highest priority, 3 is the default, and 7 is the lowest.
    /// If omitted, no priority header is sent. Values outside this range cause the service
    /// to use priority 3 instead.
    pub default_request_priority: Option<u32>,

    /// Specifies the relative path to list paths from.
    pub start_from: Option<String>,

    /// The timeout parameter is expressed in seconds.
    pub timeout: Option<i32>,
}

impl BlobContainerClientListBlobsOptions<'_> {
    pub fn into_owned(self) -> BlobContainerClientListBlobsOptions<'static> {
        BlobContainerClientListBlobsOptions {
            #[cfg(feature = "arrow")]
            end_before: self.end_before,
            include: self.include,
            marker: self.marker,
            maxresults: self.maxresults,
            method_options: PagerOptions {
                context: self.method_options.context.into_owned(),
                ..self.method_options
            },
            prefix: self.prefix,
            default_request_priority: self.default_request_priority,
            start_from: self.start_from,
            timeout: self.timeout,
        }
    }

    pub(crate) fn to_internal(
        &self,
        method_options: ClientMethodOptions<'static>,
    ) -> BlobContainerClientListBlobsInternalOptions<'static> {
        BlobContainerClientListBlobsInternalOptions {
            #[cfg(feature = "arrow")]
            end_before: self.end_before.clone(),
            #[cfg(not(feature = "arrow"))]
            end_before: None,
            include: self.include.clone(),
            marker: self.marker.clone(),
            maxresults: self.maxresults,
            method_options,
            prefix: self.prefix.clone(),
            default_request_priority: self.default_request_priority,
            start_from: self.start_from.clone(),
            timeout: self.timeout,
        }
    }
}

/// Options to be passed to [`BlobContainerClient::list_blobs_hierarchical`](crate::BlobContainerClient::list_blobs_hierarchical).
#[derive(Clone, Default, SafeDebug)]
pub struct BlobContainerClientListBlobsHierarchicalOptions<'a> {
    /// Filters the results to return only names that are ordered before this value.
    #[cfg(feature = "arrow")]
    pub end_before: Option<String>,

    /// Specify to include additional, optional information.
    pub include: Option<Vec<ListBlobsIncludeItem>>,

    /// An opaque string value that identifies the portion of the result set to return with this operation.
    pub marker: Option<String>,

    /// Specifies the maximum number of resources to return.
    pub maxresults: Option<i32>,

    /// Allows customization of the method call.
    pub method_options: PagerOptions<'a>,

    /// Filters the results to return only resources whose name begins with the specified prefix.
    pub prefix: Option<String>,

    /// Specifies the default request priority from 0 through 7 for each page request.
    ///
    /// Priority 0 is the highest priority, 3 is the default, and 7 is the lowest.
    /// If omitted, no priority header is sent. Values outside this range cause the service
    /// to use priority 3 instead.
    pub default_request_priority: Option<u32>,

    /// Specifies the relative path to list paths from.
    pub start_from: Option<String>,

    /// The timeout parameter is expressed in seconds.
    pub timeout: Option<i32>,
}

impl BlobContainerClientListBlobsHierarchicalOptions<'_> {
    pub fn into_owned(self) -> BlobContainerClientListBlobsHierarchicalOptions<'static> {
        BlobContainerClientListBlobsHierarchicalOptions {
            #[cfg(feature = "arrow")]
            end_before: self.end_before,
            include: self.include,
            marker: self.marker,
            maxresults: self.maxresults,
            method_options: PagerOptions {
                context: self.method_options.context.into_owned(),
                ..self.method_options
            },
            prefix: self.prefix,
            default_request_priority: self.default_request_priority,
            start_from: self.start_from,
            timeout: self.timeout,
        }
    }

    pub(crate) fn to_internal(
        &self,
        method_options: ClientMethodOptions<'static>,
    ) -> BlobContainerClientListBlobsHierarchicalInternalOptions<'static> {
        BlobContainerClientListBlobsHierarchicalInternalOptions {
            #[cfg(feature = "arrow")]
            end_before: self.end_before.clone(),
            #[cfg(not(feature = "arrow"))]
            end_before: None,
            include: self.include.clone(),
            marker: self.marker.clone(),
            maxresults: self.maxresults,
            method_options,
            prefix: self.prefix.clone(),
            default_request_priority: self.default_request_priority,
            start_from: self.start_from.clone(),
            timeout: self.timeout,
        }
    }
}

/// Options to be passed to `BlockBlobClient::upload()`
#[derive(Clone, Default, SafeDebug)]
pub struct BlockBlobClientUploadOptions<'a> {
    /// Specifies the blob's Cache-Control. If specified, this property is stored with the blob and returned with a read request.
    pub blob_cache_control: Option<String>,

    /// Specifies the blob's Content-Disposition. If specified, this property is stored with the blob and returned with a read
    /// request.
    pub blob_content_disposition: Option<String>,

    /// Specifies the blob's Content-Encoding. If specified, this property is stored with the blob and returned with a read request.
    pub blob_content_encoding: Option<String>,

    /// Specifies the blob's Content-Language. If specified, this property is stored with the blob and returned with a read request.
    pub blob_content_language: Option<String>,

    /// The MD5 hash of the blob content that is stored as a property on the blob. Note: This hash is not validated.
    pub blob_content_md5: Option<Vec<u8>>,

    /// Specifies the blob's Content-Type. If specified, this property is stored with the blob and returned with a read request.
    pub blob_content_type: Option<String>,

    /// The blob tags.
    ///
    /// This is the percent-encoded `x-ms-tags` header value (`key=value&key2=value2`).
    /// Use [`Self::with_tags`] to set this from a `HashMap<String, String>` or `BlobTags`.
    pub blob_tags_string: Option<String>,

    /// The algorithm used to produce the encryption key hash. Must be provided if the encryption key is provided.
    pub encryption_algorithm: Option<EncryptionAlgorithmType>,

    /// Specifies the encryption key to use to encrypt the data provided in the request.
    pub encryption_key: Option<String>,

    /// The SHA-256 hash of the provided encryption key. Must be provided if the encryption key is provided.
    pub encryption_key_sha256: Option<String>,

    /// Specifies the encryption scope used to encrypt the data.
    pub encryption_scope: Option<String>,

    /// The date-time that indicates the time at which the blob immutability policy will expire.
    pub immutability_policy_expiry: Option<OffsetDateTime>,

    /// Indicates the immutability policy mode of the blob.
    pub immutability_policy_mode: Option<ImmutabilityPolicyMode>,

    /// Specify this value to operate only on a blob with a matching Etag value.
    pub if_match: Option<Etag>,

    /// Specify this value to operate only on a blob if it has been modified since the specified date-time.
    pub if_modified_since: Option<OffsetDateTime>,

    /// Specify this value to operate only on a blob with a non-matching Etag value.
    pub if_none_match: Option<Etag>,

    /// Specifies a SQL-like where clause on blob tags to operate only on a blob with matching tags.
    pub if_tags: Option<String>,

    /// Specify this value to operate only on a blob if it has not been modified since the specified date-time.
    pub if_unmodified_since: Option<OffsetDateTime>,

    /// If specified, the operation only succeeds if the resource's lease is active and matches this ID.
    pub lease_id: Option<String>,

    /// Indicates whether the blob has a legal hold.
    pub legal_hold: Option<bool>,

    /// The metadata headers.
    pub metadata: Option<HashMap<String, String>>,

    /// Allows customization of the method call.
    pub method_options: ClientMethodOptions<'a>,

    /// Optional. Number of concurrent network transfers to maintain for this operation.
    /// A default value will be chosen if none is provided.
    pub parallel: Option<NonZero<usize>>,

    /// Optional. Size to partition data into.
    /// A default value will be chosen if none is provided.
    pub partition_size: Option<NonZero<u64>>,

    /// Optional. The server-side timeout to apply on each individual request. This is not a timeout for the whole operation.
    /// The timeout parameter is expressed in seconds. For more information, see
    /// [Setting Timeouts for Blob Service Operations.](https://docs.microsoft.com/rest/api/storageservices/fileservices/setting-timeouts-for-blob-service-operations)
    pub per_request_timeout: Option<i32>,

    /// Specifies the default request priority from 0 through 7 for each upload request,
    /// including staging blocks and committing the block list.
    ///
    /// Priority 0 is the highest priority, 3 is the default, and 7 is the lowest.
    /// If omitted, no priority header is sent. Values outside this range cause the service
    /// to use priority 3 instead.
    pub default_request_priority: Option<u32>,

    /// The tier to be set on the blob.
    pub tier: Option<AccessTier>,
}

#[cfg(test)]
mod tests {
    use super::{
        BlobClientDownloadInternalOptions, BlobClientDownloadOptions,
        BlobContainerClientListBlobsHierarchicalOptions, BlobContainerClientListBlobsOptions,
    };

    #[test]
    fn download_default_request_priority_conversion() {
        for default_request_priority in [None, Some(0), Some(1), Some(7), Some(8), Some(u32::MAX)] {
            let options = BlobClientDownloadOptions {
                default_request_priority,
                ..Default::default()
            };
            let internal = BlobClientDownloadInternalOptions::from(options);
            assert_eq!(internal.default_request_priority, default_request_priority);
        }
    }

    #[test]
    fn list_blobs_default_request_priority_conversion() {
        for default_request_priority in [None, Some(0), Some(1), Some(7), Some(8), Some(u32::MAX)] {
            let options = BlobContainerClientListBlobsOptions {
                default_request_priority,
                ..Default::default()
            }
            .into_owned();
            assert_eq!(options.default_request_priority, default_request_priority);
            let internal = options.to_internal(Default::default());
            assert_eq!(internal.default_request_priority, default_request_priority);
        }
    }

    #[test]
    fn list_blobs_hierarchical_default_request_priority_conversion() {
        for default_request_priority in [None, Some(0), Some(1), Some(7), Some(8), Some(u32::MAX)] {
            let options = BlobContainerClientListBlobsHierarchicalOptions {
                default_request_priority,
                ..Default::default()
            }
            .into_owned();
            assert_eq!(options.default_request_priority, default_request_priority);
            let internal = options.to_internal(Default::default());
            assert_eq!(internal.default_request_priority, default_request_priority);
        }
    }
}
