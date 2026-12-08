// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Change feed options: start position and paging.

#[cfg(feature = "unstable_change_feed_processor")]
use azure_core::fmt::SafeDebug;
use azure_data_cosmos_driver::models::{MaxItemCountHint, SessionToken};
use azure_data_cosmos_driver::options::OperationOptions;

use crate::feed::ContinuationToken;
use crate::options::FeedOptions;

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01a-lease-store-abstraction.md
/// Selects storage for a change feed processor without invoking a provider.
#[cfg(feature = "unstable_change_feed_processor")]
#[derive(Clone, SafeDebug)]
#[non_exhaustive]
pub enum LeaseStoreOptions {
    /// Uses the built-in Cosmos provider with the supplied container's connection.
    CosmosDb {
        /// Container partitioned by `/id` with no positive default TTL.
        lease_container: crate::ContainerClient,
    },
    /// Uses the provider already supplied in the source driver's configuration.
    ///
    /// Building a processor fails if no provider is configured. This option
    /// receives no implementation, name, trait object, or storage callback.
    DriverConfigured,
}

// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/01-public-api-and-configuration.md
// Governing spec: sdk/cosmos/docs/specs/cfp-single-worker/07-deferred-persistence.md
/// Configures when a change feed processor persists successfully processed progress.
///
/// Eager waits for durable persistence; Deferred accepts safe progress in memory.
/// Neither policy makes application effects and checkpoints one transaction.
#[cfg(feature = "unstable_change_feed_processor")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChangeFeedCheckpointPolicy {
    /// Persist safe progress before acknowledging a successfully handled batch.
    Eager,
    /// Allow acknowledgment before persistence, permitting replay after interruption.
    Deferred {
        /// UTC elapsed-time threshold since the last persisted processing timestamp.
        ///
        /// Checked when handling a page, not by a timer. A null baseline permits
        /// immediate persistence; empty pages advance processing time only when
        /// their continuation changes. Must be positive and representable. Ordinary
        /// successful awaited shutdown flushes accepted progress regardless of the
        /// interval. A split instead inherits only saved progress, so unsaved parent
        /// acknowledgments may replay.
        max_interval: std::time::Duration,
    },
}

#[cfg(feature = "unstable_change_feed_processor")]
impl ChangeFeedCheckpointPolicy {
    /// Returns Deferred persistence with a five-minute elapsed-time threshold.
    pub fn deferred() -> Self {
        Self::Deferred {
            max_interval: std::time::Duration::from_secs(300),
        }
    }
}

#[cfg(feature = "unstable_change_feed_processor")]
impl Default for ChangeFeedCheckpointPolicy {
    fn default() -> Self {
        Self::deferred()
    }
}

/// Determines where the change feed starts reading from.
///
/// There is no default: callers pass this explicitly to
/// [`ContainerClient::query_change_feed()`](crate::clients::ContainerClient::query_change_feed).
/// It is only consulted when no continuation token is provided. If a
/// continuation token is set, it carries its own position and this value is
/// ignored.
///
/// Re-exported from the driver, which owns the mapping from each start position
/// to its wire header and persists the position in the continuation token.
pub use azure_data_cosmos_driver::models::ChangeFeedStartFrom;

/// Selects which change feed mode to read.
///
/// * [`LatestVersion`](Self::LatestVersion) (default) returns the latest
///   version of each created or replaced item.
/// * [`AllVersionsAndDeletes`](Self::AllVersionsAndDeletes) returns every
///   intermediate version plus deletes. In this mode
///   `query_change_feed::<YourDoc>()` still yields the
///   [`ChangeFeedItem<YourDoc>`](crate::models::ChangeFeedItem) envelope, so the
///   whole change envelope is preserved. See
///   [`ContainerClient::query_change_feed()`](crate::clients::ContainerClient::query_change_feed)
///   for its start-position restrictions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChangeFeedMode {
    /// Returns the latest version of each changed item ("incremental" feed).
    #[default]
    LatestVersion,

    /// Returns every intermediate version plus deletes.
    ///
    /// Each change is delivered as a
    /// [`ChangeFeedItem<YourDoc>`](crate::models::ChangeFeedItem) envelope
    /// carrying the post-change document (`current`), the pre-change document
    /// (`previous`, when available), and change
    /// [`metadata`](crate::models::ChangeFeedMetadata). Reading from the
    /// beginning is not supported for this mode because intermediate versions
    /// and deletes are only retained within the container's retention window.
    AllVersionsAndDeletes,
}

#[cfg(feature = "unstable_change_feed_processor")]
impl ChangeFeedMode {
    pub(crate) fn to_driver(self) -> azure_data_cosmos_driver::models::ChangeFeedMode {
        match self {
            ChangeFeedMode::LatestVersion => {
                azure_data_cosmos_driver::models::ChangeFeedMode::LatestVersion
            }
            ChangeFeedMode::AllVersionsAndDeletes => {
                azure_data_cosmos_driver::models::ChangeFeedMode::AllVersionsAndDeletes
            }
        }
    }
}

/// Options for change feed operations.
///
/// Used by [`ContainerClient::query_change_feed()`](crate::clients::ContainerClient::query_change_feed).
///
/// General-purpose settings such as custom headers and excluded regions are
/// configured via [`with_operation_options`](Self::with_operation_options).
/// See [`OperationOptions`] for details.
///
/// Paging-related settings (`max_item_count`, `continuation_token`) are
/// configured via the [`feed`](Self::feed) field — see [`FeedOptions`]. The
/// convenience setters [`with_max_item_count`](Self::with_max_item_count) and
/// [`with_continuation_token`](Self::with_continuation_token) delegate to the
/// inner [`FeedOptions`].
///
/// The start position is **not** part of these options: it is a required
/// argument of
/// [`ContainerClient::query_change_feed()`](crate::clients::ContainerClient::query_change_feed).
/// When a continuation token is set, that start position is ignored because the
/// token carries its own.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct ChangeFeedOptions {
    /// General-purpose options that apply to this request.
    /// See [`OperationOptions`] for available settings and layered resolution behavior.
    pub operation: OperationOptions,

    /// Feed-paging options (max item count, continuation token) for this change feed read.
    /// See [`FeedOptions`].
    pub feed: FeedOptions,

    /// Session token for session-consistent reads.
    pub session_token: Option<SessionToken>,

    /// Which change feed mode to read. Defaults to [`ChangeFeedMode::LatestVersion`].
    pub mode: ChangeFeedMode,
}

impl ChangeFeedOptions {
    /// Sets which change feed mode to read.
    pub fn with_mode(mut self, mode: ChangeFeedMode) -> Self {
        self.mode = mode;
        self
    }

    /// Sets the session token for this request.
    pub fn with_session_token(mut self, token: impl Into<SessionToken>) -> Self {
        self.session_token = Some(token.into());
        self
    }

    /// Sets the [`OperationOptions`] for this request.
    pub fn with_operation_options(mut self, operation: OperationOptions) -> Self {
        self.operation = operation;
        self
    }

    /// Sets the [`FeedOptions`] (max item count, continuation token) for this request.
    pub fn with_feed_options(mut self, feed: FeedOptions) -> Self {
        self.feed = feed;
        self
    }

    /// Sets the maximum number of items the service should return per page.
    ///
    /// Delegates to [`FeedOptions::with_max_item_count`] on the inner
    /// [`feed`](Self::feed).
    pub fn with_max_item_count(mut self, max_item_count: MaxItemCountHint) -> Self {
        self.feed = self.feed.with_max_item_count(max_item_count);
        self
    }

    /// Sets a continuation token to resume the change feed at a previous position.
    ///
    /// When continuation is set, the `start_from` argument to
    /// [`query_change_feed`](crate::clients::ContainerClient::query_change_feed)
    /// is ignored because the token carries its own position.
    pub fn with_continuation_token(mut self, token: ContinuationToken) -> Self {
        self.feed = self.feed.with_continuation_token(token);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_mode_is_latest_version() {
        assert_eq!(ChangeFeedMode::default(), ChangeFeedMode::LatestVersion);
        assert_eq!(
            ChangeFeedOptions::default().mode,
            ChangeFeedMode::LatestVersion
        );
    }
}
