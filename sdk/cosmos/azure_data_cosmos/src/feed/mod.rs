// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Types related to Cosmos DB feed operations, including query and change feed
//! iteration, pagination and related models.

use azure_core::http::Context;

use crate::diagnostics::{CosmosOperationContext, DiagnosticsContext, DiagnosticsHandlerChain};

// =========================================================================
// Public API
// =========================================================================

#[doc(inline)]
pub use azure_data_cosmos_driver::models::{ContinuationToken, FeedRange};
pub use change_feed_iterator::ChangeFeedPageIterator;
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01-public-api-and-configuration.md
#[cfg(feature = "unstable_change_feed_processor")]
pub use change_feed_processor::{
    ChangeFeedHandler, ChangeFeedProcessor, ChangeFeedProcessorBuilder, ChangeFeedProcessorContext,
};
pub use iterator::{QueryItemIterator, QueryPageIterator};
pub use page::FeedPage;
pub use query::{FeedScope, Query};
pub use query_page::QueryFeedPage;
pub use read_many::{ItemFilter, ItemScope, ItemSelector, ReadManyIterator, ReadManyResponse};

// =========================================================================
// Crate-internal re-exports
// =========================================================================

// Not gated: `models::response_body` deserializes feed envelopes on the
// default-feature data plane, not just under `control_plane`.
pub(crate) use page::FeedBody;

// =========================================================================
// Internal modules
// =========================================================================

mod change_feed_iterator;
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01-public-api-and-configuration.md
#[cfg(feature = "unstable_change_feed_processor")]
mod change_feed_processor;
#[cfg(all(
    test,
    feature = "unstable_change_feed_processor",
    feature = "__internal_in_memory_emulator"
))]
mod initialization_tests;
mod iterator;
mod page;
mod query;
mod query_page;
mod read_many;

/// Dispatches a completed feed page's diagnostics to the registered handler
/// chain, carrying the paged operation's identity ([`query_items`] /
/// [`query_change_feed`] etc. plus database/container).
///
/// This is the per-page completion seam for query and change-feed pagination,
/// mirroring the singleton completion seam on `ClientContext`: it lets metrics,
/// tracing, and sampled-logging handlers observe each page fetch, on both
/// success and failure. It is skipped when no handler is registered, so the
/// default paginated path does no diagnostics work per page.
///
/// `returned_item_count`, when supplied, feeds the `returned_rows` development
/// metric with the number of items the page yielded.
///
/// [`query_items`]: crate::clients::ContainerClient::query_items
/// [`query_change_feed`]: crate::clients::ContainerClient::query_change_feed
pub(crate) fn dispatch_page_diagnostics(
    diagnostics: &DiagnosticsHandlerChain,
    op_context: &CosmosOperationContext,
    page_diagnostics: &DiagnosticsContext,
    returned_item_count: Option<u64>,
) {
    if diagnostics.is_empty() {
        return;
    }
    let mut op = op_context.clone();
    if let Some(count) = returned_item_count {
        op = op.with_returned_item_count(count);
    }
    let cx = Context::new().with_value(op);
    diagnostics.dispatch(page_diagnostics, &cx);
}
