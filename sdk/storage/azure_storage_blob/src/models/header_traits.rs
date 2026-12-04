// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use azure_core::http::Etag;
use azure_core::time::parse_rfc7231;
use azure_core::Result;
use azure_core::{
    base64,
    http::{
        headers::{HeaderName, Headers},
        NoFormat, Response,
    },
};
use time::OffsetDateTime;

use crate::models::{
    AppendBlobClientAppendBlockResult, BlockBlobClientStageBlockResult,
    PageBlobClientUploadPagesResult,
};

const BLOB_APPEND_OFFSET: HeaderName = HeaderName::from_static("x-ms-blob-append-offset");
const BLOB_COMMITTED_BLOCK_COUNT: HeaderName =
    HeaderName::from_static("x-ms-blob-committed-block-count");
const BLOB_SEQUENCE_NUMBER: HeaderName = HeaderName::from_static("x-ms-blob-sequence-number");
const CONTENT_CRC64: HeaderName = HeaderName::from_static("x-ms-content-crc64");
const CONTENT_MD5: HeaderName = HeaderName::from_static("content-md5");
const ENCRYPTION_KEY_SHA256: HeaderName = HeaderName::from_static("x-ms-encryption-key-sha256");
const ENCRYPTION_SCOPE: HeaderName = HeaderName::from_static("x-ms-encryption-scope");
const ETAG: HeaderName = HeaderName::from_static("etag");
const LAST_MODIFIED: HeaderName = HeaderName::from_static("last-modified");
const REQUEST_SERVER_ENCRYPTED: HeaderName =
    HeaderName::from_static("x-ms-request-server-encrypted");

/// Provides access to typed response headers for `AppendBlobClient::append_block_()`
///
/// # Examples
///
/// ```ignore
/// use azure_core::{Result, http::{Response, NoFormat}};
/// use azure_storage_blob::models::{AppendBlobClientAppendBlockResult, AppendBlobClientAppendBlockResultHeaders};
/// async fn example() -> Result<()> {
///     let response: Response<AppendBlobClientAppendBlockResult, NoFormat> = unimplemented!();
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
pub trait AppendBlobClientAppendBlockResultHeaders: private::Sealed {
    fn content_md5(&self) -> Result<Option<Vec<u8>>>;
    fn etag(&self) -> Result<Option<Etag>>;
    fn last_modified(&self) -> Result<Option<OffsetDateTime>>;
    fn blob_append_offset(&self) -> Result<Option<String>>;
    fn blob_committed_block_count(&self) -> Result<Option<i32>>;
    fn content_crc64(&self) -> Result<Option<Vec<u8>>>;
    fn encryption_key_sha256(&self) -> Result<Option<String>>;
    fn encryption_scope(&self) -> Result<Option<String>>;
    fn is_server_encrypted(&self) -> Result<Option<bool>>;
}

impl AppendBlobClientAppendBlockResultHeaders
    for Response<AppendBlobClientAppendBlockResult, NoFormat>
{
    /// The blob content MD5 hash. Only returned if the full blob is read.
    fn content_md5(&self) -> Result<Option<Vec<u8>>> {
        Headers::get_optional_with(self.headers(), &CONTENT_MD5, |h| base64::decode(h.as_str()))
    }

    /// An opaque identifier for the current state of the resource.
    fn etag(&self) -> Result<Option<Etag>> {
        Headers::get_optional_as(self.headers(), &ETAG)
    }

    /// The date-time that the resource was last modified.
    fn last_modified(&self) -> Result<Option<OffsetDateTime>> {
        Headers::get_optional_with(self.headers(), &LAST_MODIFIED, |h| {
            parse_rfc7231(h.as_str())
        })
    }

    /// The offset at which the block was committed, in bytes.
    fn blob_append_offset(&self) -> Result<Option<String>> {
        Headers::get_optional_as(self.headers(), &BLOB_APPEND_OFFSET)
    }

    /// The number of committed blocks present in the blob.
    fn blob_committed_block_count(&self) -> Result<Option<i32>> {
        Headers::get_optional_as(self.headers(), &BLOB_COMMITTED_BLOCK_COUNT)
    }

    /// The CRC64 hash of the content.
    fn content_crc64(&self) -> Result<Option<Vec<u8>>> {
        Headers::get_optional_with(self.headers(), &CONTENT_CRC64, |h| {
            base64::decode(h.as_str())
        })
    }

    /// The SHA-256 hash of the provided encryption key.
    fn encryption_key_sha256(&self) -> Result<Option<String>> {
        Headers::get_optional_as(self.headers(), &ENCRYPTION_KEY_SHA256)
    }

    /// Specifies the encryption scope used to encrypt the data.
    fn encryption_scope(&self) -> Result<Option<String>> {
        Headers::get_optional_as(self.headers(), &ENCRYPTION_SCOPE)
    }

    /// Indicates whether the contents of the request are successfully encrypted.
    fn is_server_encrypted(&self) -> Result<Option<bool>> {
        Headers::get_optional_as(self.headers(), &REQUEST_SERVER_ENCRYPTED)
    }
}

/// Provides access to typed response headers for `BlockBlobClient::stage_block()`
///
/// # Examples
///
/// ```ignore
/// use azure_core::{Result, http::{Response, NoFormat}};
/// use azure_storage_blob::models::{BlockBlobClientStageBlockResult, BlockBlobClientStageBlockResultHeaders};
/// async fn example() -> Result<()> {
///     let response: Response<BlockBlobClientStageBlockResult, NoFormat> = unimplemented!();
///     // Access response headers
///     if let Some(content_md5) = response.content_md5()? {
///         println!("content-md5: {:?}", content_md5);
///     }
///     if let Some(content_crc64) = response.content_crc64()? {
///         println!("x-ms-content-crc64: {:?}", content_crc64);
///     }
///     if let Some(encryption_key_sha256) = response.encryption_key_sha256()? {
///         println!("x-ms-encryption-key-sha256: {:?}", encryption_key_sha256);
///     }
///     Ok(())
/// }
/// ```
pub trait BlockBlobClientStageBlockResultHeaders: private::Sealed {
    fn content_md5(&self) -> Result<Option<Vec<u8>>>;
    fn content_crc64(&self) -> Result<Option<Vec<u8>>>;
    fn encryption_key_sha256(&self) -> Result<Option<String>>;
    fn encryption_scope(&self) -> Result<Option<String>>;
    fn is_server_encrypted(&self) -> Result<Option<bool>>;
}

impl BlockBlobClientStageBlockResultHeaders
    for Response<BlockBlobClientStageBlockResult, NoFormat>
{
    /// The blob content MD5 hash. Only returned if the full blob is read.
    fn content_md5(&self) -> Result<Option<Vec<u8>>> {
        Headers::get_optional_with(self.headers(), &CONTENT_MD5, |h| base64::decode(h.as_str()))
    }

    /// The CRC64 hash of the content.
    fn content_crc64(&self) -> Result<Option<Vec<u8>>> {
        Headers::get_optional_with(self.headers(), &CONTENT_CRC64, |h| {
            base64::decode(h.as_str())
        })
    }

    /// The SHA-256 hash of the provided encryption key.
    fn encryption_key_sha256(&self) -> Result<Option<String>> {
        Headers::get_optional_as(self.headers(), &ENCRYPTION_KEY_SHA256)
    }

    /// Specifies the encryption scope used to encrypt the data.
    fn encryption_scope(&self) -> Result<Option<String>> {
        Headers::get_optional_as(self.headers(), &ENCRYPTION_SCOPE)
    }

    /// Indicates whether the contents of the request are successfully encrypted.
    fn is_server_encrypted(&self) -> Result<Option<bool>> {
        Headers::get_optional_as(self.headers(), &REQUEST_SERVER_ENCRYPTED)
    }
}

/// Provides access to typed response headers for `PageBlobClient::upload_pages()`
///
/// # Examples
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
pub trait PageBlobClientUploadPagesInternalResultHeaders: private::Sealed {
    fn content_md5(&self) -> Result<Option<Vec<u8>>>;
    fn etag(&self) -> Result<Option<Etag>>;
    fn last_modified(&self) -> Result<Option<OffsetDateTime>>;
    fn blob_sequence_number(&self) -> Result<Option<i64>>;
    fn content_crc64(&self) -> Result<Option<Vec<u8>>>;
    fn encryption_key_sha256(&self) -> Result<Option<String>>;
    fn encryption_scope(&self) -> Result<Option<String>>;
    fn is_server_encrypted(&self) -> Result<Option<bool>>;
}

impl PageBlobClientUploadPagesInternalResultHeaders
    for Response<PageBlobClientUploadPagesResult, NoFormat>
{
    /// The blob content MD5 hash. Only returned if the full blob is read.
    fn content_md5(&self) -> Result<Option<Vec<u8>>> {
        Headers::get_optional_with(self.headers(), &CONTENT_MD5, |h| base64::decode(h.as_str()))
    }

    /// An opaque identifier for the current state of the resource.
    fn etag(&self) -> Result<Option<Etag>> {
        Headers::get_optional_as(self.headers(), &ETAG)
    }

    /// The date-time that the resource was last modified.
    fn last_modified(&self) -> Result<Option<OffsetDateTime>> {
        Headers::get_optional_with(self.headers(), &LAST_MODIFIED, |h| {
            parse_rfc7231(h.as_str())
        })
    }

    /// The current sequence number for a page blob.
    fn blob_sequence_number(&self) -> Result<Option<i64>> {
        Headers::get_optional_as(self.headers(), &BLOB_SEQUENCE_NUMBER)
    }

    /// The CRC64 hash of the content.
    fn content_crc64(&self) -> Result<Option<Vec<u8>>> {
        Headers::get_optional_with(self.headers(), &CONTENT_CRC64, |h| {
            base64::decode(h.as_str())
        })
    }

    /// The SHA-256 hash of the provided encryption key.
    fn encryption_key_sha256(&self) -> Result<Option<String>> {
        Headers::get_optional_as(self.headers(), &ENCRYPTION_KEY_SHA256)
    }

    /// Specifies the encryption scope used to encrypt the data.
    fn encryption_scope(&self) -> Result<Option<String>> {
        Headers::get_optional_as(self.headers(), &ENCRYPTION_SCOPE)
    }

    /// Indicates whether the contents of the request are successfully encrypted.
    fn is_server_encrypted(&self) -> Result<Option<bool>> {
        Headers::get_optional_as(self.headers(), &REQUEST_SERVER_ENCRYPTED)
    }
}

mod private {
    use super::AppendBlobClientAppendBlockResult;
    use super::BlockBlobClientStageBlockResult;
    use super::PageBlobClientUploadPagesResult;
    use azure_core::http::{NoFormat, Response};

    pub trait Sealed {}

    impl Sealed for Response<AppendBlobClientAppendBlockResult, NoFormat> {}
    impl Sealed for Response<BlockBlobClientStageBlockResult, NoFormat> {}
    impl Sealed for Response<PageBlobClientUploadPagesResult, NoFormat> {}
}
