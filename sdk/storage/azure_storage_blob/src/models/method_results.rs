// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use azure_core::fmt::SafeDebug;

use crate::models::{
    AppendBlobClientAppendBlockInternalResult, BlockBlobClientStageBlockInternalResult,
    PageBlobClientUploadPagesInternalResult,
};

/// Contains results for `AppendBlobClient::append_block_internal()`
#[derive(SafeDebug)]
pub struct AppendBlobClientAppendBlockResult;

/// Contains results for `BlockBlobClient::stage_block()`
#[derive(SafeDebug)]
pub struct BlockBlobClientStageBlockResult;

/// Contains results for `PageBlobClient::upload_pages()`
#[derive(SafeDebug)]
pub struct PageBlobClientUploadPagesResult;

impl From<AppendBlobClientAppendBlockInternalResult> for AppendBlobClientAppendBlockResult {
    fn from(_value: AppendBlobClientAppendBlockInternalResult) -> Self {
        AppendBlobClientAppendBlockResult
    }
}

impl From<BlockBlobClientStageBlockInternalResult> for BlockBlobClientStageBlockResult {
    fn from(_value: BlockBlobClientStageBlockInternalResult) -> Self {
        BlockBlobClientStageBlockResult
    }
}

impl From<PageBlobClientUploadPagesInternalResult> for PageBlobClientUploadPagesResult {
    fn from(_value: PageBlobClientUploadPagesInternalResult) -> Self {
        PageBlobClientUploadPagesResult
    }
}
