// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! [`ChangeFeedPageIterator`] — async page-level stream for change feed operations.

use std::{marker::PhantomData, pin::Pin, sync::Arc, task};

use azure_data_cosmos_driver::{
    models::{ContainerReference, ContinuationToken, CosmosResponse as DriverResponse},
    options::OperationOptions,
    CosmosDriver, OperationPlan,
};
use futures::future::BoxFuture;
use futures::Stream;
use serde::de::DeserializeOwned;

use crate::diagnostics::{CosmosOperationContext, DiagnosticsHandlerChain};
use crate::{driver_bridge, feed::page::FeedBody, feed::FeedPage, models::CosmosResponse};

type DriverPageFuture = BoxFuture<'static, (OperationPlan, crate::Result<Option<DriverResponse>>)>;

/// Internal pipeline state for [`ChangeFeedPageIterator`].
#[pin_project::pin_project]
struct LiveState {
    driver: Arc<CosmosDriver>,
    container: Option<ContainerReference>,
    options: OperationOptions,
    plan: Option<OperationPlan>,
    in_flight: Option<DriverPageFuture>,
    errored: bool,
    /// Emission handler chain plus the paged operation's identity, dispatched
    /// once per page fetch (both success and failure) so change-feed pagination
    /// honors the same once-per-operation contract as singleton operations.
    diagnostics: DiagnosticsHandlerChain,
    op_context: CosmosOperationContext,
}

impl LiveState {
    fn new(
        driver: Arc<CosmosDriver>,
        container: Option<ContainerReference>,
        plan: OperationPlan,
        options: OperationOptions,
        diagnostics: DiagnosticsHandlerChain,
        op_context: CosmosOperationContext,
    ) -> Self {
        Self {
            driver,
            container,
            options,
            plan: Some(plan),
            in_flight: None,
            errored: false,
            diagnostics,
            op_context,
        }
    }

    fn poll_next_page<T: DeserializeOwned + Send + 'static>(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
    ) -> task::Poll<Option<crate::Result<FeedPage<T>>>> {
        let this = self.project();

        if *this.errored {
            return task::Poll::Ready(None);
        }

        let in_flight = match this.in_flight.as_mut() {
            Some(fut) => fut,
            None => {
                let mut plan = this
                    .plan
                    .take()
                    .expect("plan must be present between polls");
                let driver = Arc::clone(this.driver);
                let container = this.container.clone();
                let options = this.options.clone();
                let fut: DriverPageFuture = Box::pin(async move {
                    let result = driver.execute_plan(&mut plan, container, options).await;
                    (plan, result)
                });
                this.in_flight.insert(fut)
            }
        };

        let (plan, result) = match in_flight.as_mut().poll(cx) {
            task::Poll::Pending => return task::Poll::Pending,
            task::Poll::Ready(out) => out,
        };

        this.in_flight.take();
        *this.plan = Some(plan);

        match result {
            Ok(None) => {
                // The change feed is a conceptually infinite stream: "no
                // changes" surfaces as a 304 / empty page (handled below),
                // never as a drained pipeline. A `None` here therefore means
                // the pipeline drained unexpectedly — an internal invariant
                // violation. Surface it as an error rather than silently
                // ending the caller's polling loop.
                *this.errored = true;
                let err = crate::CosmosError::builder()
                    .with_status(
                        azure_data_cosmos_driver::error::status_codes::CLIENT_CHANGE_FEED_PIPELINE_UNEXPECTEDLY_DRAINED,
                    )
                    .with_message(
                        "change feed pipeline drained unexpectedly; the change feed stream is \
                         infinite and should surface empty pages (304) rather than terminating",
                    )
                    .build();
                task::Poll::Ready(Some(Err(err)))
            }
            Err(err) => {
                *this.errored = true;
                if let Some(page_diagnostics) = err.diagnostics() {
                    crate::feed::dispatch_page_diagnostics(
                        this.diagnostics,
                        this.op_context,
                        &page_diagnostics,
                        None,
                    );
                }
                task::Poll::Ready(Some(Err(err)))
            }
            Ok(Some(driver_response)) => {
                let response = driver_bridge::driver_response_to_cosmos_response(driver_response);
                let status = response.status();
                let headers = response.cosmos_headers().clone();
                let diagnostics = response.diagnostics();

                // 304 Not Modified means no changes for this partition.
                // Return an empty page — do not try to deserialize the
                // (potentially empty) body.
                if status.status_code() == azure_core::http::StatusCode::NotModified {
                    crate::feed::dispatch_page_diagnostics(
                        this.diagnostics,
                        this.op_context,
                        &diagnostics,
                        Some(0),
                    );
                    let page = FeedPage::new(Vec::new(), headers, diagnostics);
                    return task::Poll::Ready(Some(Ok(page)));
                }

                // Every change feed item is a wire-format envelope; deserialize
                // each one directly into `T` (which the caller binds to
                // `ChangeFeedItem<Doc>`) without stripping any fields.
                match deserialize_change_feed_items::<T>(response) {
                    Ok(items) => {
                        crate::feed::dispatch_page_diagnostics(
                            this.diagnostics,
                            this.op_context,
                            &diagnostics,
                            Some(items.len() as u64),
                        );
                        let page = FeedPage::new(items, headers, diagnostics);
                        task::Poll::Ready(Some(Ok(page)))
                    }
                    Err(err) => {
                        *this.errored = true;
                        crate::feed::dispatch_page_diagnostics(
                            this.diagnostics,
                            this.op_context,
                            &diagnostics,
                            None,
                        );
                        task::Poll::Ready(Some(Err(err)))
                    }
                }
            }
        }
    }

    fn to_continuation_token(&self) -> crate::Result<ContinuationToken> {
        let plan = self.plan.as_ref().ok_or_else(|| {
            crate::CosmosError::builder()
                .with_status(azure_data_cosmos_driver::error::status_codes::CLIENT_CONTINUATION_TOKEN_FETCH_IN_FLIGHT)
                .with_message("to_continuation_token called while a page fetch is in flight")
                .build()
        })?;
        plan.to_continuation_token()
    }
}

/// Deserializes a change feed response body into the caller's item type.
///
/// Every change feed item is returned as a wire-format envelope
/// (`{ current, ... }`) because the SDK always sends the
/// `x-ms-cosmos-changefeed-wire-format-version` header (see
/// [`CosmosOperation::change_feed`]). Each entry in the feed body is
/// deserialized directly into `T` — which
/// [`ContainerClient::query_change_feed`](crate::clients::ContainerClient::query_change_feed)
/// binds to [`ChangeFeedItem<Doc>`](crate::models::ChangeFeedItem) — so the whole
/// envelope is preserved rather than stripped.
///
/// [`CosmosOperation::change_feed`]: azure_data_cosmos_driver::models::CosmosOperation
fn deserialize_change_feed_items<T: DeserializeOwned>(
    response: CosmosResponse,
) -> crate::Result<Vec<T>> {
    let body: FeedBody<T> = response.into_model()?;
    Ok(body.items)
}

/// A stream of pages from a Cosmos DB change feed operation.
///
/// Yields [`FeedPage<T>`] instances where `T` is
/// [`ChangeFeedItem<YourDoc>`](crate::models::ChangeFeedItem): every item is
/// returned as the wire-format envelope, so the caller reads the post-change
/// document via [`current()`](crate::models::ChangeFeedItem::current).
///
/// The stream is conceptually infinite: when a partition has no new changes
/// (304 Not Modified), an empty page is returned instead of terminating the
/// stream. The consumer decides when to stop polling.
///
/// Use [`to_continuation_token()`](Self::to_continuation_token) to capture
/// the current position for later resumption.
///
/// # Examples
///
/// ```rust,no_run
/// use azure_data_cosmos::{clients::ContainerClient, feed::FeedScope, options::ChangeFeedStartFrom};
/// use futures::StreamExt;
/// use serde::Deserialize;
///
/// #[derive(Debug, Deserialize)]
/// struct MyItem { id: String }
///
/// # async fn example(container: ContainerClient) -> Result<(), Box<dyn std::error::Error>> {
/// let mut pages = container
///     .query_change_feed::<MyItem>(
///         FeedScope::full_container(),
///         ChangeFeedStartFrom::Beginning,
///         None,
///     )
///     .await?;
///
/// while let Some(page) = pages.next().await {
///     let page = page?;
///     if page.items().is_empty() {
///         // No changes right now — checkpoint and wait before retrying.
///         let _token = pages.to_continuation_token()?;
///         break;
///     }
///     for item in page.items() {
///         println!("changed: {:?}", item.current());
///     }
///     // Checkpoint
///     let token = pages.to_continuation_token()?;
///     // save_checkpoint(token).await;
/// }
/// # Ok(())
/// # }
/// ```
#[pin_project::pin_project]
pub struct ChangeFeedPageIterator<T: Send> {
    // `state` is already heap-pinned (`Pin<Box<_>>`), so it is not a
    // structurally-pinned field of this struct. Projecting it as `&mut`
    // lets us re-derive `Pin<&mut LiveState>` via `Pin::as_mut` on each poll.
    state: Pin<Box<LiveState>>,
    _marker: PhantomData<fn() -> T>,
}

impl<T: Send + DeserializeOwned + 'static> ChangeFeedPageIterator<T> {
    /// Creates a new `ChangeFeedPageIterator` backed by the given operation plan.
    pub(crate) fn new(
        driver: Arc<CosmosDriver>,
        container: Option<ContainerReference>,
        plan: OperationPlan,
        options: OperationOptions,
        diagnostics: DiagnosticsHandlerChain,
        op_context: CosmosOperationContext,
    ) -> Self {
        Self {
            state: Box::pin(LiveState::new(
                driver,
                container,
                plan,
                options,
                diagnostics,
                op_context,
            )),
            _marker: PhantomData,
        }
    }

    /// Captures the current iterator position as a [`ContinuationToken`].
    ///
    /// Pass the returned token to a subsequent
    /// [`ContainerClient::query_change_feed()`](crate::clients::ContainerClient::query_change_feed)
    /// call using [`ChangeFeedOptions::with_continuation_token()`](crate::options::ChangeFeedOptions::with_continuation_token)
    /// to resume the change feed at the same position.
    ///
    /// Creating a token does not change the iterator or send requests to the
    /// service. The iterator can continue reading pages after the token is saved.
    ///
    /// Tokens use the original format by default. This retains legacy behavior:
    /// a resumed feed starts polling at the first partition, and a single-partition
    /// token saved before the first page requires the original start position again.
    ///
    /// Select [`ContinuationTokenVersion::V2`](crate::options::ContinuationTokenVersion::V2)
    /// with [`ChangeFeedOptions::with_continuation_token_version()`](crate::options::ChangeFeedOptions::with_continuation_token_version)
    /// after all token readers support it to preserve the next partition to poll
    /// and the original start position, including before the first page.
    /// An unpolled token preserves the requested start, not a position established
    /// by reading changes. For example, with
    /// [`ChangeFeedStartFrom::Now`](crate::options::ChangeFeedStartFrom::Now),
    /// resuming such a token starts from when the resumed feed sends its
    /// requests, not from when the token was saved.
    ///
    /// Treat the token as opaque and use a compatible SDK version when
    /// resuming it after a restart or redeployment.
    ///
    /// # Errors
    ///
    /// Returns an error if a page fetch is currently in flight.
    pub fn to_continuation_token(&self) -> crate::Result<ContinuationToken> {
        self.state.to_continuation_token()
    }
}

impl<T: Send + DeserializeOwned + 'static> Stream for ChangeFeedPageIterator<T> {
    type Item = crate::Result<FeedPage<T>>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut task::Context<'_>,
    ) -> task::Poll<Option<Self::Item>> {
        let this = self.project();
        this.state.as_mut().poll_next_page(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::deserialize_change_feed_items;
    use crate::models::{ChangeFeedItem, ChangeFeedOperationType, CosmosResponse};
    use azure_core::http::StatusCode;
    use azure_data_cosmos_driver::diagnostics::DiagnosticsContext;
    use azure_data_cosmos_driver::models::{
        ActivityId, CosmosResponseHeaders, CosmosStatus, ResponseBody,
    };
    use serde::Deserialize;
    use serde_json::json;
    use std::sync::Arc;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Doc {
        id: String,
    }

    #[test]
    fn deserializes_change_feed_page() {
        // Change feed pages carry `{ current }` envelopes; binding
        // `ChangeFeedItem<Doc>` preserves the whole envelope so the caller
        // reads the post-change document via `current()`.
        let body = json!({
             "Documents": [
                 { "current": { "id": "1" } },
                 { "current": { "id": "2" } }
             ],
             "_count": 2
        });
        let items: Vec<ChangeFeedItem<Doc>> =
            deserialize_change_feed_items(make_response(body)).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].current(), Some(&Doc { id: "1".into() }));
        assert_eq!(items[1].current(), Some(&Doc { id: "2".into() }));
    }

    #[test]
    fn preserves_envelope_metadata() {
        // The parse-only iterator must hand the caller the whole envelope. A
        // real LatestVersion read wraps each item with a partial `metadata`
        // object (positional fields, no `operationType`); that metadata must
        // survive to the caller rather than being stripped.
        let body = json!({
            "Documents": [
                { "current": { "id": "1" }, "metadata": { "lsn": 100, "crts": 1720322460 } }
            ],
            "_count": 1
        });
        let items: Vec<ChangeFeedItem<Doc>> =
            deserialize_change_feed_items(make_response(body)).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].current(), Some(&Doc { id: "1".into() }));
        let metadata = items[0].metadata().expect("metadata should survive");
        assert!(metadata.operation_type().is_none());
        assert_eq!(
            metadata.lsn(),
            Some(crate::models::LogicalSequenceNumber::from(100))
        );
    }

    #[test]
    fn deserializes_all_versions_and_deletes_page() {
        // AllVersionsAndDeletes binds `T = ChangeFeedItem<Doc>` and keeps the
        // whole envelope: create + replace + delete, with metadata and a
        // pre-image preserved rather than stripped.
        let body = json!({
            "Documents": [
                {
                    "current": { "id": "1" },
                    "metadata": { "operationType": "create", "lsn": 10, "crts": 1720322460 }
                },
                {
                    "current": { "id": "2" },
                    "previous": { "id": "2" },
                    "metadata": { "operationType": "replace", "lsn": 11, "previousImageLSN": 10 }
                },
                {
                    "previous": { "id": "3" },
                    "metadata": { "operationType": "delete", "lsn": 12, "timeToLiveExpired": true }
                }
            ],
            "_count": 3
        });

        let items: Vec<ChangeFeedItem<Doc>> =
            deserialize_change_feed_items(make_response(body)).unwrap();
        assert_eq!(items.len(), 3);

        // Create: current present, no previous.
        assert_eq!(
            items[0].operation_type(),
            Some(ChangeFeedOperationType::Create)
        );
        assert_eq!(items[0].current(), Some(&Doc { id: "1".into() }));
        assert!(items[0].previous().is_none());
        assert_eq!(
            items[0].metadata().and_then(|m| m.lsn()),
            Some(crate::models::LogicalSequenceNumber::from(10))
        );
        assert_eq!(
            items[0]
                .metadata()
                .and_then(|m| m.conflict_resolution_timestamp()),
            Some(std::time::Duration::from_secs(1720322460))
        );

        // Replace: both current and previous present.
        assert_eq!(
            items[1].operation_type(),
            Some(ChangeFeedOperationType::Replace)
        );
        assert_eq!(items[1].current(), Some(&Doc { id: "2".into() }));
        assert_eq!(items[1].previous(), Some(&Doc { id: "2".into() }));
        assert_eq!(
            items[1].metadata().and_then(|m| m.previous_image_lsn()),
            Some(crate::models::LogicalSequenceNumber::from(10))
        );

        // Delete: current absent, previous (pre-image) preserved, TTL flag set.
        assert_eq!(
            items[2].operation_type(),
            Some(ChangeFeedOperationType::Delete)
        );
        assert!(items[2].current().is_none());
        assert_eq!(items[2].previous(), Some(&Doc { id: "3".into() }));
        assert_eq!(
            items[2].metadata().and_then(|m| m.time_to_live_expired()),
            Some(true)
        );
    }

    /// Builds an SDK [`CosmosResponse`] wrapping the given JSON body so the
    /// deserialize helper can be exercised end to end.
    fn make_response(body: serde_json::Value) -> CosmosResponse {
        let bytes = azure_core::Bytes::from(serde_json::to_vec(&body).unwrap());
        let driver_body = ResponseBody::Bytes(bytes);
        let status = CosmosStatus::new(StatusCode::Ok);
        let diagnostics = Arc::new(DiagnosticsContext::for_testing(ActivityId::new_uuid()));
        CosmosResponse::from_driver_parts(
            driver_body.into(),
            CosmosResponseHeaders::new().into(),
            status,
            diagnostics,
        )
    }
}
