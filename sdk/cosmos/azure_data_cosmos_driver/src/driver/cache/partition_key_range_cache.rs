// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Partition key range cache for resolving effective partition keys to range IDs.
//!
//! Uses the driver's operation pipeline to fetch `/pkranges` from the service
//! and caches the resulting [`ContainerRoutingMap`] per container RID.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};

use futures::{
    channel::oneshot,
    future::{AbortHandle, Abortable, BoxFuture, Either, Shared},
    pin_mut, FutureExt,
};

use crate::models::{
    effective_partition_key::EffectivePartitionKey, partition_key_range::PkRangesResponse,
    ContainerReference, PartitionKey,
};

use super::{
    container_routing_map::{ContainerRoutingMap, RoutingMapError},
    AsyncCache,
};

/// Result of a single partition key range fetch from the service.
///
/// Callers construct this from the HTTP response: parsing the body for ranges,
/// extracting the `etag` header as `continuation`, and checking for HTTP 304 (Not Modified).
#[derive(Debug)]
pub(crate) struct PkRangeFetchResult {
    /// The partition key ranges returned in this page (empty if `not_modified` is true).
    pub ranges: Vec<crate::models::partition_key_range::PartitionKeyRange>,
    /// The continuation token (from the `etag` response header) for the next fetch.
    pub continuation: Option<String>,
    /// True if the server returned HTTP 304 Not Modified.
    pub not_modified: bool,
}

pub(crate) trait IntoPkRangeFetchOutcome {
    fn into_outcome(self) -> crate::error::Result<Option<PkRangeFetchResult>>;
}

impl IntoPkRangeFetchOutcome for Option<PkRangeFetchResult> {
    fn into_outcome(self) -> crate::error::Result<Option<PkRangeFetchResult>> {
        Ok(self)
    }
}

impl IntoPkRangeFetchOutcome for crate::error::Result<Option<PkRangeFetchResult>> {
    fn into_outcome(self) -> crate::error::Result<Option<PkRangeFetchResult>> {
        self
    }
}

/// A fill's usable map and any error hidden by its last-known-good fallback.
#[derive(Clone, Debug)]
struct RoutingMapSnapshot {
    map: Arc<ContainerRoutingMap>,
    refresh_error: Option<crate::error::CosmosError>,
    response_refresh_started: Option<Instant>,
}

impl RoutingMapSnapshot {
    fn verified_after(&self, observed_at: Instant) -> bool {
        self.response_refresh_started
            .is_some_and(|start| start > observed_at)
    }
}

impl From<ContainerRoutingMap> for RoutingMapSnapshot {
    fn from(map: ContainerRoutingMap) -> Self {
        Self {
            map: Arc::new(map),
            refresh_error: None,
            response_refresh_started: None,
        }
    }
}

type CachedRoutingMap = crate::error::Result<RoutingMapSnapshot>;
type RoutingMapLookup = crate::error::Result<Option<Arc<ContainerRoutingMap>>>;
type RoutingMapRefresh = crate::error::Result<Option<RoutingMapSnapshot>>;
type SharedFill = Shared<BoxFuture<'static, RoutingMapRefresh>>;

enum ResponseRefresh {
    AlreadyVerified,
    Pending(SharedFill),
}

const RESPONSE_REFRESH_COOLDOWN: Duration = Duration::from_secs(1);

struct PendingRoutingMap {
    result: SharedFill,
    abort: AbortHandle,
    finished: Arc<AtomicBool>,
    response_map: Option<Weak<ContainerRoutingMap>>,
    response_ranges: Option<Arc<Mutex<Vec<String>>>>,
}

impl std::fmt::Debug for PendingRoutingMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingRoutingMap").finish_non_exhaustive()
    }
}

impl PendingRoutingMap {
    fn is_finished(&self) -> bool {
        self.finished.load(Ordering::Acquire) || self.result.peek().is_some()
    }
}

impl Drop for PendingRoutingMap {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

// A cancelled waiter may not notice that the runtime dropped the worker.
struct FillCompletion(Arc<AtomicBool>);

impl Drop for FillCompletion {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn is_caller_timeout(error: &crate::error::CosmosError) -> bool {
    error.status().sub_status()
        == Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT)
}

fn response_refresh_is_cooled_down(
    expirations: &mut HashMap<(ContainerReference, String), Instant>,
    container: &ContainerReference,
    unknown_ranges: &[String],
    now: Instant,
) -> bool {
    expirations.retain(|_, cooldown_until| *cooldown_until > now);
    unknown_ranges
        .iter()
        .all(|id| expirations.contains_key(&(container.clone(), id.clone())))
}

fn incomplete_refresh_error() -> crate::error::CosmosError {
    crate::error::CosmosError::builder()
        .with_status(crate::error::status_codes::CLIENT_TOPOLOGY_RESOLUTION_FAILED)
        .with_message("partition key range refresh did not produce a complete routing map")
        .build()
}

/// Cache that maps container RIDs to their partition key routing maps.
///
/// When a partition key range ID is needed (for partition-level failover),
/// this cache computes the effective partition key (EPK) from the partition key
/// values and looks up the corresponding range ID in the routing map.
///
/// The routing map is loaded during container resolution in eager mode or on
/// first use in lazy mode, then cached until invalidated.
#[derive(Debug)]
pub(crate) struct PartitionKeyRangeCache {
    /// Keyed by [`ContainerReference`], which provides the container RID
    /// needed for the `x-ms-expected-rid` header on pkrange changefeed calls.
    cache: Arc<AsyncCache<ContainerReference, CachedRoutingMap>>,
    pending: Mutex<HashMap<ContainerReference, PendingRoutingMap>>,
    response_refresh_expirations: Arc<Mutex<HashMap<(ContainerReference, String), Instant>>>,
}

impl PartitionKeyRangeCache {
    /// Creates a new empty cache.
    pub fn new() -> Self {
        Self {
            cache: Arc::new(AsyncCache::new()),
            pending: Mutex::new(HashMap::new()),
            response_refresh_expirations: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Runs one cache-owned fill per container; dropping a waiter leaves it running.
    pub(crate) async fn try_lookup_shared<F, Fut>(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
        fetch_pk_ranges: F,
        deadline: Option<Instant>,
    ) -> RoutingMapLookup
    where
        F: Fn(ContainerReference, Option<String>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = crate::error::Result<Option<PkRangeFetchResult>>>
            + Send
            + 'static,
    {
        self.lookup_shared(container, force_refresh, fetch_pk_ranges, deadline)
            .await
            .map(|snapshot| snapshot.map(|snapshot| snapshot.map))
    }

    /// Shares the fill but surfaces refresh errors even when the previous map is retained.
    pub(crate) async fn try_lookup_shared_for_session<F, Fut>(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
        fetch_pk_ranges: F,
        deadline: Option<Instant>,
    ) -> RoutingMapLookup
    where
        F: Fn(ContainerReference, Option<String>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = crate::error::Result<Option<PkRangeFetchResult>>>
            + Send
            + 'static,
    {
        self.lookup_shared(container, force_refresh, fetch_pk_ranges, deadline)
            .await?
            .map(|snapshot| match snapshot.refresh_error {
                Some(error) => Err(error),
                None => Ok(snapshot.map),
            })
            .transpose()
    }

    /// Register a cache-owned repair without adding a waiter for each response.
    pub(crate) async fn schedule_refresh_if_current<F, Fut>(
        &self,
        container: &ContainerReference,
        observed: &Arc<ContainerRoutingMap>,
        unknown_ranges: &[String],
        fetch_pk_ranges: F,
    ) where
        F: Fn(ContainerReference, Option<String>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = crate::error::Result<Option<PkRangeFetchResult>>>
            + Send
            + 'static,
    {
        if unknown_ranges.is_empty() {
            return;
        }
        self.register_response_refresh(container, observed, unknown_ranges, None, fetch_pk_ranges)
            .await;
    }

    /// A skipped repair or a fill predating the response requires rechecking the published map.
    pub(crate) async fn verify_response_range<F, Fut>(
        &self,
        container: &ContainerReference,
        observed: &Arc<ContainerRoutingMap>,
        unknown_ranges: &[String],
        fetch_pk_ranges: F,
        observed_at: Instant,
        deadline: Option<Instant>,
    ) -> RoutingMapLookup
    where
        F: Fn(ContainerReference, Option<String>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = crate::error::Result<Option<PkRangeFetchResult>>>
            + Send
            + 'static,
    {
        let fill = match self
            .register_response_refresh(
                container,
                observed,
                unknown_ranges,
                Some(observed_at),
                fetch_pk_ranges,
            )
            .await
        {
            Some(ResponseRefresh::AlreadyVerified) => return Ok(Some(Arc::clone(observed))),
            Some(ResponseRefresh::Pending(fill)) => fill,
            None => return Ok(None),
        };
        let Some(snapshot) = Self::wait_for_fill(fill, deadline).await? else {
            return Ok(None);
        };
        if let Some(error) = snapshot.refresh_error {
            return Err(error);
        }
        if snapshot.verified_after(observed_at)
            && self
                .cached_routing_map(container)
                .await?
                .is_some_and(|map| Arc::ptr_eq(&map, &snapshot.map))
        {
            return Ok(Some(snapshot.map));
        }
        Ok(None)
    }

    async fn register_response_refresh<F, Fut>(
        &self,
        container: &ContainerReference,
        observed: &Arc<ContainerRoutingMap>,
        unknown_ranges: &[String],
        verify_since: Option<Instant>,
        fetch_pk_ranges: F,
    ) -> Option<ResponseRefresh>
    where
        F: Fn(ContainerReference, Option<String>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = crate::error::Result<Option<PkRangeFetchResult>>>
            + Send
            + 'static,
    {
        let mut waiter = None;
        self.cache
            .with_entry(container, |entry| {
                let mut pending = self.pending_fills();
                // Check under both locks: a cancelled refresh can leave only the retained map.
                let cached = entry.try_get();
                let Some(Ok(snapshot)) = cached.as_deref() else {
                    return;
                };
                if !Arc::ptr_eq(&snapshot.map, observed) {
                    return;
                }
                // A delayed waiter can resume after another waiter has completed the recheck.
                if verify_since.is_some_and(|since| snapshot.verified_after(since)) {
                    waiter = Some(ResponseRefresh::AlreadyVerified);
                    return;
                }
                if pending
                    .get(container)
                    .is_some_and(PendingRoutingMap::is_finished)
                {
                    pending.remove(container);
                }
                if verify_since.is_none()
                    && response_refresh_is_cooled_down(
                        &mut self.response_refresh_expirations(),
                        container,
                        unknown_ranges,
                        Instant::now(),
                    )
                {
                    return;
                }
                if let Some(fill) = pending.get(container).filter(|fill| {
                    !fill.is_finished()
                        && fill
                            .response_map
                            .as_ref()
                            .is_none_or(|map| Weak::ptr_eq(map, &Arc::downgrade(observed)))
                }) {
                    if verify_since.is_some() {
                        waiter = Some(ResponseRefresh::Pending(fill.result.clone()));
                    }
                    if let Some(response_ranges) = &fill.response_ranges {
                        response_ranges
                            .lock()
                            .unwrap_or_else(|error| {
                                tracing::error!(
                                    "partition key range response refresh ranges mutex poisoned"
                                );
                                error.into_inner()
                            })
                            .extend(unknown_ranges.iter().cloned());
                    }
                    return;
                }
                let previous = pending.remove(container).filter(|fill| !fill.is_finished());
                let fill = self.start_fill(
                    container,
                    true,
                    Some(Arc::clone(observed)),
                    fetch_pk_ranges,
                    previous,
                    Some(Arc::new(Mutex::new(unknown_ranges.to_vec()))),
                );
                if verify_since.is_some() {
                    waiter = Some(ResponseRefresh::Pending(fill.result.clone()));
                }
                pending.insert(container.clone(), fill);
            })
            .await;
        waiter
    }

    fn pending_fills(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<ContainerReference, PendingRoutingMap>> {
        self.pending.lock().unwrap_or_else(|error| {
            tracing::error!("partition key range fills mutex poisoned");
            error.into_inner()
        })
    }

    fn response_refresh_expirations(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<(ContainerReference, String), Instant>> {
        self.response_refresh_expirations
            .lock()
            .unwrap_or_else(|error| {
                tracing::error!("partition key range response refresh cooldown mutex poisoned");
                error.into_inner()
            })
    }

    /// Observe the scheduled repair in tests without starting a new lookup.
    #[cfg(test)]
    pub(crate) fn has_response_refresh(&self, container: &ContainerReference) -> bool {
        self.pending_fills()
            .get(container)
            .is_some_and(|fill| fill.response_map.is_some())
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_response_refresh(
        &self,
        container: &ContainerReference,
    ) -> crate::error::Result<()> {
        let result = {
            let pending = self.pending_fills();
            let fill = &pending[container];
            assert!(fill.response_map.is_some(), "expected a response repair");
            fill.result.clone()
        };
        let snapshot = tokio::time::timeout(std::time::Duration::from_secs(2), result)
            .await
            .expect("response repair must complete")?;
        match snapshot.and_then(|snapshot| snapshot.refresh_error) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn lookup_shared<F, Fut>(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
        fetch_pk_ranges: F,
        deadline: Option<Instant>,
    ) -> RoutingMapRefresh
    where
        F: Fn(ContainerReference, Option<String>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = crate::error::Result<Option<PkRangeFetchResult>>>
            + Send
            + 'static,
    {
        let lookup = loop {
            let cached = if force_refresh {
                None
            } else {
                self.cache.get(container).await
            };
            let repair = {
                let mut pending = self.pending_fills();
                if pending
                    .get(container)
                    .is_some_and(PendingRoutingMap::is_finished)
                {
                    pending.remove(container);
                }
                let fill = pending.get(container);
                if let Some(fill) = fill {
                    if fill.response_map.is_none() {
                        break fill.result.clone();
                    }
                }
                if let Some(Ok(snapshot)) = cached.as_deref() {
                    if !snapshot.map.ranges().is_empty() {
                        return Ok(Some(RoutingMapSnapshot {
                            map: Arc::clone(&snapshot.map),
                            refresh_error: None,
                            response_refresh_started: snapshot.response_refresh_started,
                        }));
                    }
                }
                if let Some(fill) = fill {
                    fill.result.clone()
                } else {
                    let fill = self.start_fill(
                        container,
                        force_refresh,
                        None,
                        fetch_pk_ranges,
                        None,
                        None,
                    );
                    let result = fill.result.clone();
                    pending.insert(container.clone(), fill);
                    break result;
                }
            };
            // A skipped or superseded repair cannot satisfy a required lookup.
            let repaired = Self::wait_for_fill(repair, deadline).await?;
            let current = self.cached_routing_map(container).await?;
            if let (Some(snapshot), Some(current)) = (repaired, current) {
                if Arc::ptr_eq(&current, &snapshot.map) {
                    return Ok(Some(snapshot));
                }
            }
        };
        Self::wait_for_fill(lookup, deadline).await
    }

    fn start_fill<F, Fut>(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
        observed: Option<Arc<ContainerRoutingMap>>,
        fetch_pk_ranges: F,
        previous: Option<PendingRoutingMap>,
        response_ranges: Option<Arc<Mutex<Vec<String>>>>,
    ) -> PendingRoutingMap
    where
        F: Fn(ContainerReference, Option<String>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = crate::error::Result<Option<PkRangeFetchResult>>>
            + Send
            + 'static,
    {
        let response_map = observed.as_ref().map(Arc::downgrade);
        let cache = Arc::clone(&self.cache);
        let response_refresh_expirations = Arc::clone(&self.response_refresh_expirations);
        let response_ranges_for_worker = response_ranges.clone();
        let container = container.clone();
        let (sender, receiver) = oneshot::channel();
        let (abort, registration) = AbortHandle::new_pair();
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = FillCompletion(Arc::clone(&finished));
        let worker = async move {
            // A new snapshot can be published before the preceding repair signals its waiters.
            if let Some(previous) = previous {
                let _ = previous.result.clone().await;
            }
            let result = Self::lookup_inner(
                &cache,
                &container,
                force_refresh,
                observed.as_ref(),
                fetch_pk_ranges,
            )
            .await;
            if let (Some(response_ranges), Ok(Some(snapshot))) =
                (response_ranges_for_worker, &result)
            {
                if snapshot.refresh_error.is_none() {
                    cache
                        .with_entry(&container, |entry| {
                            if !matches!(
                                entry.try_get().as_deref(),
                                Some(Ok(current)) if Arc::ptr_eq(&current.map, &snapshot.map)
                            ) {
                                return;
                            }
                            let response_ranges = response_ranges
                                .lock()
                                .unwrap_or_else(|error| {
                                    tracing::error!(
                                        "partition key range response refresh ranges mutex poisoned"
                                    );
                                    error.into_inner()
                                })
                                .clone();
                            let now = Instant::now();
                            let cooldown_until = now + RESPONSE_REFRESH_COOLDOWN;
                            let mut expirations =
                                response_refresh_expirations.lock().unwrap_or_else(|error| {
                                    tracing::error!(
                                        "partition key range response refresh cooldown mutex poisoned"
                                    );
                                    error.into_inner()
                                });
                            expirations.retain(|_, expiry| *expiry > now);
                            for id in response_ranges {
                                let key = (container.clone(), id.clone());
                                if snapshot.map.range(&id).is_none()
                                    && !snapshot.map.is_gone(&id)
                                {
                                    expirations.insert(key, cooldown_until);
                                } else {
                                    expirations.remove(&key);
                                }
                            }
                        })
                        .await;
                }
            }
            if force_refresh {
                let error = match &result {
                    Err(error) => Some(error),
                    Ok(Some(snapshot)) => snapshot.refresh_error.as_ref(),
                    Ok(None) => None,
                };
                if let Some(error) = error {
                    tracing::warn!(status = %error.status(), "shared partition key range refresh failed");
                }
            }
            let _ = sender.send(result);
            drop(worker_finished);
        };
        // Abortable also cancels on runtimes whose task handle only detaches.
        drop(
            azure_core::async_runtime::get_async_runtime().spawn(Box::pin(async move {
                let _ = Abortable::new(worker, registration).await;
            })),
        );
        PendingRoutingMap {
            result: async move {
                receiver.await.unwrap_or_else(|_| {
                    tracing::error!("partition key range fill stopped before completion");
                    Err(crate::error::CosmosError::builder()
                        .with_status(crate::error::status_codes::CLIENT_TOPOLOGY_RESOLUTION_FAILED)
                        .with_message("partition key range fill stopped before completion")
                        .build())
                })
            }
            .boxed()
            .shared(),
            abort,
            finished,
            response_map,
            response_ranges,
        }
    }

    async fn wait_for_fill(lookup: SharedFill, deadline: Option<Instant>) -> RoutingMapRefresh {
        let timer = crate::driver::pipeline::operation_pipeline::deadline_signal(deadline);
        pin_mut!(lookup, timer);
        match futures::future::select(timer, lookup).await {
            Either::Left(((), _)) => Err(crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::from_parts(
                    azure_core::http::StatusCode::RequestTimeout,
                    Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT),
                ))
                .with_message("partition key range lookup exceeded the caller's deadline")
                .build()),
            Either::Right((result, _)) => result,
        }
    }

    /// Resolves the partition key range ID for a given container and partition key.
    ///
    /// 1. Computes the effective partition key (EPK) from the partition key values.
    /// 2. Looks up the EPK in the cached routing map.
    /// 3. If no routing map is cached, fetches it from the service first.
    ///
    /// Returns `None` if the partition key is empty (cross-partition) or if
    /// the routing map cannot be resolved.
    pub async fn resolve_partition_key_range_id<F, Fut, R>(
        &self,
        container: &ContainerReference,
        partition_key: &PartitionKey,
        force_refresh: bool,
        fetch_pk_ranges: F,
    ) -> Option<String>
    where
        F: Fn(ContainerReference, Option<String>) -> Fut,
        Fut: std::future::Future<Output = R>,
        R: IntoPkRangeFetchOutcome,
    {
        if partition_key.is_empty() {
            return None;
        }

        let pk_def = container.partition_key_definition();
        let kind = pk_def.kind();
        let version = pk_def.version();

        let epk = EffectivePartitionKey::compute(partition_key.values(), kind, version);

        let routing_map = self
            .try_lookup_result(container, force_refresh, fetch_pk_ranges)
            .await
            .ok()
            .flatten()?;

        routing_map
            .get_range_by_effective_partition_key(&epk)
            .map(|r| r.id.clone())
    }

    /// Resolves partition key range IDs for a given container and partition key,
    /// supporting both full and prefix (hierarchical) partition keys.
    ///
    /// For full partition keys (component count == definition path count), returns
    /// a single range ID (same as [`resolve_partition_key_range_id`](Self::resolve_partition_key_range_id)).
    ///
    /// For prefix partition keys on MultiHash containers (fewer components than
    /// the definition), computes the prefix EPK range and returns all overlapping
    /// partition key range IDs, enabling fan-out queries across multiple physical
    /// partitions.
    ///
    /// Returns `None` if the partition key is empty or the routing map cannot be resolved.
    pub async fn resolve_partition_key_range_ids<F, Fut, R>(
        &self,
        container: &ContainerReference,
        partition_key: &PartitionKey,
        force_refresh: bool,
        fetch_pk_ranges: F,
    ) -> Option<Vec<String>>
    where
        F: Fn(ContainerReference, Option<String>) -> Fut,
        Fut: std::future::Future<Output = R>,
        R: IntoPkRangeFetchOutcome,
    {
        if partition_key.is_empty() {
            return None;
        }

        let pk_def = container.partition_key_definition();
        let epk_range =
            EffectivePartitionKey::compute_range(partition_key.values(), pk_def).ok()?;

        if epk_range.start == epk_range.end {
            // Full key — point lookup
            let routing_map = self
                .try_lookup_result(container, force_refresh, fetch_pk_ranges)
                .await
                .ok()
                .flatten()?;
            routing_map
                .get_range_by_effective_partition_key(&epk_range.start)
                .map(|r| vec![r.id.clone()])
        } else {
            // Prefix key — overlapping range lookup
            self.resolve_overlapping_ranges(
                container,
                &epk_range.start..&epk_range.end,
                force_refresh,
                fetch_pk_ranges,
            )
            .await
            .map(|ranges| ranges.into_iter().map(|r| r.id).collect())
        }
    }

    /// Resolves all partition key ranges that overlap with the given EPK range.
    ///
    /// Returns `None` if the routing map cannot be resolved.
    /// When `force_refresh` is true, the cached routing map is refreshed before lookup.
    pub async fn resolve_overlapping_ranges<F, Fut, R>(
        &self,
        container: &ContainerReference,
        epk_range: std::ops::Range<&EffectivePartitionKey>,
        force_refresh: bool,
        fetch_pk_ranges: F,
    ) -> Option<Vec<crate::models::partition_key_range::PartitionKeyRange>>
    where
        F: Fn(ContainerReference, Option<String>) -> Fut,
        Fut: std::future::Future<Output = R>,
        R: IntoPkRangeFetchOutcome,
    {
        self.resolve_overlapping_ranges_result(
            container,
            epk_range,
            force_refresh,
            fetch_pk_ranges,
            None,
        )
        .await
        .ok()
        .flatten()
    }

    pub(crate) async fn resolve_overlapping_ranges_result<F, Fut, R>(
        &self,
        container: &ContainerReference,
        epk_range: std::ops::Range<&EffectivePartitionKey>,
        force_refresh: bool,
        fetch_pk_ranges: F,
        deadline: Option<Instant>,
    ) -> crate::error::Result<Option<Vec<crate::models::partition_key_range::PartitionKeyRange>>>
    where
        F: Fn(ContainerReference, Option<String>) -> Fut,
        Fut: std::future::Future<Output = R>,
        R: IntoPkRangeFetchOutcome,
    {
        let routing_map = self
            .try_lookup_result_with_deadline(container, force_refresh, fetch_pk_ranges, deadline)
            .await?;
        let Some(routing_map) = routing_map else {
            return Ok(None);
        };

        Ok(Some(Self::overlapping_ranges(&routing_map, epk_range)))
    }

    /// Resolves only initialized topology, without starting or waiting for a fetch.
    pub(crate) async fn cached_overlapping_ranges(
        &self,
        container: &ContainerReference,
        epk_range: std::ops::Range<&EffectivePartitionKey>,
    ) -> crate::error::Result<Option<Vec<crate::models::partition_key_range::PartitionKeyRange>>>
    {
        let Some(cached) = self.cache.get(container).await else {
            return Ok(None);
        };
        let snapshot = cached.as_ref().as_ref().map_err(Clone::clone)?;
        Ok(Some(Self::overlapping_ranges(&snapshot.map, epk_range)))
    }

    pub(crate) fn overlapping_ranges(
        routing_map: &ContainerRoutingMap,
        epk_range: std::ops::Range<&EffectivePartitionKey>,
    ) -> Vec<crate::models::partition_key_range::PartitionKeyRange> {
        if epk_range.start == epk_range.end {
            // Point range (equality / `IN` predicate resolves to the single EPK
            // `X`). `get_overlapping_ranges` treats `X..X` as an empty
            // `std::ops::Range` and misses the owning partition when `X` sits on
            // a partition's lower boundary. Resolve via the boundary-correct
            // point lookup instead (mirrors `resolve_partition_key_range_ids`).
            return routing_map
                .get_range_by_effective_partition_key(epk_range.start)
                .cloned()
                .into_iter()
                .collect();
        }

        routing_map
            .get_overlapping_ranges(epk_range)
            .into_iter()
            .cloned()
            .collect()
    }

    /// Resolves a partition key range by its ID.
    ///
    /// Returns `None` if the routing map cannot be resolved or the ID is not found.
    /// When `force_refresh` is true, the cached routing map is refreshed before lookup.
    pub async fn resolve_partition_key_range_by_id<F, Fut, R>(
        &self,
        container: &ContainerReference,
        partition_key_range_id: &str,
        force_refresh: bool,
        fetch_pk_ranges: F,
    ) -> Option<crate::models::partition_key_range::PartitionKeyRange>
    where
        F: Fn(ContainerReference, Option<String>) -> Fut,
        Fut: std::future::Future<Output = R>,
        R: IntoPkRangeFetchOutcome,
    {
        let routing_map = self
            .try_lookup_result(container, force_refresh, fetch_pk_ranges)
            .await
            .ok()
            .flatten()?;

        routing_map.range(partition_key_range_id).cloned()
    }

    /// Looks up or fetches the routing map for a container.
    ///
    /// When `force_refresh` is true, the previous routing map's change-feed
    /// continuation token is used for an incremental fetch. If the service
    /// returns 304 Not Modified, the existing map is returned as-is.
    /// Otherwise, the new ranges are merged via [`ContainerRoutingMap::try_combine`].
    ///
    /// Returns a routing map for the container. If the initial fetch fails or
    /// returns invalid ranges, the previously cached routing map is preserved
    /// when one exists. Empty routing maps are evicted and returned as `None`.
    pub(crate) async fn try_lookup<F, Fut, R>(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
        fetch_pk_ranges: F,
    ) -> Option<Arc<ContainerRoutingMap>>
    where
        F: Fn(ContainerReference, Option<String>) -> Fut,
        Fut: std::future::Future<Output = R>,
        R: IntoPkRangeFetchOutcome,
    {
        self.try_lookup_result(container, force_refresh, fetch_pk_ranges)
            .await
            .ok()
            .flatten()
    }

    pub(crate) async fn try_lookup_result<F, Fut, R>(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
        fetch_pk_ranges: F,
    ) -> crate::error::Result<Option<Arc<ContainerRoutingMap>>>
    where
        F: Fn(ContainerReference, Option<String>) -> Fut,
        Fut: std::future::Future<Output = R>,
        R: IntoPkRangeFetchOutcome,
    {
        self.try_lookup_result_with_deadline(container, force_refresh, fetch_pk_ranges, None)
            .await
    }

    pub(crate) async fn try_lookup_result_with_deadline<F, Fut, R>(
        &self,
        container: &ContainerReference,
        force_refresh: bool,
        fetch_pk_ranges: F,
        deadline: Option<Instant>,
    ) -> crate::error::Result<Option<Arc<ContainerRoutingMap>>>
    where
        F: Fn(ContainerReference, Option<String>) -> Fut,
        Fut: std::future::Future<Output = R>,
        R: IntoPkRangeFetchOutcome,
    {
        let lookup =
            Self::lookup_inner(&self.cache, container, force_refresh, None, fetch_pk_ranges);
        let timer = crate::driver::pipeline::operation_pipeline::deadline_signal(deadline);
        pin_mut!(lookup, timer);
        match futures::future::select(timer, lookup).await {
            Either::Left(((), _)) => Err(crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::from_parts(
                    azure_core::http::StatusCode::RequestTimeout,
                    Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT),
                ))
                .with_message("partition key range lookup exceeded the caller's deadline")
                .build()),
            Either::Right((result, _)) => {
                result.map(|snapshot| snapshot.map(|snapshot| snapshot.map))
            }
        }
    }

    async fn lookup_inner<F, Fut, R>(
        cache: &AsyncCache<ContainerReference, CachedRoutingMap>,
        container: &ContainerReference,
        force_refresh: bool,
        observed: Option<&Arc<ContainerRoutingMap>>,
        fetch_pk_ranges: F,
    ) -> RoutingMapRefresh
    where
        F: Fn(ContainerReference, Option<String>) -> Fut,
        Fut: std::future::Future<Output = R>,
        R: IntoPkRangeFetchOutcome,
    {
        let key = container.clone();

        let cached_result = if force_refresh {
            let previous = cache.get(&key).await;
            let prev_continuation = previous
                .as_deref()
                .and_then(|result| result.as_ref().ok())
                .and_then(|snapshot| snapshot.map.change_feed_next_if_none_match.as_ref());
            let mut obsolete = false;
            let refreshed = cache
                .get_or_refresh_with_if(
                    key.clone(),
                    |existing| {
                        // A replacement can have the same continuation as the observed map.
                        if let Some(observed) = observed {
                            obsolete = !matches!(existing, Some(Ok(current)) if Arc::ptr_eq(&current.map, observed));
                            return !obsolete;
                        }
                        match existing {
                            Some(Ok(current)) => current.map.change_feed_next_if_none_match.as_ref() == prev_continuation,
                            _ => true,
                        }
                    },
                    |previous| {
                        let previous = previous
                            .as_deref()
                            .and_then(|result| result.as_ref().ok())
                            .map(|snapshot| Arc::clone(&snapshot.map));
                        let started = observed.map(|_| Instant::now());
                        let fetch = fetch_and_build_routing_map_result(key.clone(), previous, fetch_pk_ranges);
                        async move {
                            let mut snapshot = fetch.await?;
                            if snapshot.refresh_error.is_none() {
                                snapshot.response_refresh_started = started;
                            }
                            Ok(snapshot)
                        }
                    },
                    |result| !matches!(result, Err(error) if is_caller_timeout(error)),
                )
                .await;
            // A skipped repair must not consume a concurrent caller's forced lookup.
            let Some(refreshed) = refreshed.filter(|_| !obsolete) else {
                return Ok(None);
            };
            refreshed
        } else {
            cache
                .get_or_insert_with_if(
                    key.clone(),
                    |previous| {
                        let previous = previous
                            .as_deref()
                            .and_then(|result| result.as_ref().ok())
                            .map(|snapshot| Arc::clone(&snapshot.map));
                        fetch_and_build_routing_map_result(key.clone(), previous, fetch_pk_ranges)
                    },
                    |result| !matches!(result, Err(error) if is_caller_timeout(error)),
                )
                .await
        };

        let snapshot = match cached_result.as_ref() {
            Ok(snapshot) => snapshot.clone(),
            Err(error) => {
                cache.invalidate_if_same(&key, &cached_result).await;
                return Err(error.clone());
            }
        };

        if snapshot.map.ranges().is_empty() {
            cache.invalidate_if_same(&key, &cached_result).await;
            return Ok(None);
        }

        Ok(Some(snapshot))
    }

    /// Invalidates the cached routing map for a container.
    ///
    /// Call this when a partition split is detected (e.g., 410/1002 Gone response).
    pub async fn invalidate(&self, container: &ContainerReference) {
        self.cache
            .invalidate_with(container, || {
                self.pending_fills().remove(container);
                self.response_refresh_expirations()
                    .retain(|(key, _), _| key != container);
            })
            .await;
    }

    pub(crate) fn abort_pending_fills(&self) {
        self.pending_fills().clear();
        self.response_refresh_expirations().clear();
    }

    /// Reads initialized topology without fetching or waiting for a pending refresh.
    pub(crate) async fn cached_routing_map(
        &self,
        container: &ContainerReference,
    ) -> crate::error::Result<Option<Arc<ContainerRoutingMap>>> {
        self.cached_map_for_response(container, None).await
    }

    pub(crate) async fn cached_map_for_response(
        &self,
        container: &ContainerReference,
        observed: Option<&Arc<ContainerRoutingMap>>,
    ) -> RoutingMapLookup {
        let Some(cached) = self.cache.get(container).await else {
            return Ok(None);
        };
        let snapshot = cached.as_ref().as_ref().map_err(Clone::clone)?;
        // Dropping a failed continuation replaces the Arc without verifying the ranges.
        if observed.is_some_and(|map| !Arc::ptr_eq(map, &snapshot.map)) {
            if let Some(error) = &snapshot.refresh_error {
                return Err(error.clone());
            }
        }
        // An empty fill can be visible briefly before lookup_inner evicts it.
        Ok((!snapshot.map.ranges().is_empty()).then(|| Arc::clone(&snapshot.map)))
    }
}

/// Returns `previous` with its change-feed continuation stripped.
///
/// A failed cold recovery leaves the previous ranges usable, but its failed
/// continuation should not be retried on the next refresh.
fn without_orphaned_continuation(previous: &ContainerRoutingMap) -> ContainerRoutingMap {
    let mut unpinned = previous.clone();
    unpinned.change_feed_next_if_none_match = None;
    unpinned
}

/// Fetches partition key ranges via change-feed loop and builds a routing map.
///
/// This mirrors the SDK's routing-map-for-container pattern:
///
/// 1. Start from the previous map's continuation token (or `None` for fresh fetch).
/// 2. Continue fetching without a client-side iteration cap until the service
///    returns 304 Not Modified (see [`drain_change_feed`]).
/// 3. Accumulate all fetched ranges.
/// 4. If a previous map exists, merge via [`ContainerRoutingMap::try_combine`];
///    otherwise create a fresh routing map, with bounded retries for a
///    transient split snapshot (see [`build_complete_map_with_retry`]).
///
/// A chain resumed from an inherited continuation is region-pinned by the fetch
/// closure. If such a chain fails, the continuation is discarded and the fetch is
/// retried once as a cold chain, which also releases the pin — otherwise every
/// later refresh would replay the same token against the same unreachable region.
///
/// Every fallback that returns the previous map *after* a cold retry has run
/// goes through [`without_orphaned_continuation`], so the pin and the token it
/// protects are never left half-alive.
///
/// An empty, incomplete, or overlapping routing map is never returned here as a usable
/// result of a cold fetch: [`build_complete_map_with_retry`] retries a bounded
/// number of times first, and [`PartitionKeyRangeCache::try_lookup`] evicts
/// the cache entry and returns `None` if the map is still empty afterward, so
/// a split that has not converged can never be cached or handed to a caller as
/// "successful but empty".
async fn fetch_and_build_routing_map_result<F, Fut, R>(
    container: ContainerReference,
    previous_routing_map: Option<Arc<ContainerRoutingMap>>,
    fetch_pk_ranges: F,
) -> CachedRoutingMap
where
    F: Fn(ContainerReference, Option<String>) -> Fut,
    Fut: std::future::Future<Output = R>,
    R: IntoPkRangeFetchOutcome,
{
    fetch_and_build_routing_map_inner(
        container,
        previous_routing_map,
        fetch_pk_ranges,
        MAX_INCREMENTAL_MERGE_RETRIES,
    )
    .await
}

#[cfg(test)]
async fn fetch_and_build_routing_map<F, Fut, R>(
    container: ContainerReference,
    previous_routing_map: Option<Arc<ContainerRoutingMap>>,
    fetch_pk_ranges: F,
) -> crate::error::Result<Arc<ContainerRoutingMap>>
where
    F: Fn(ContainerReference, Option<String>) -> Fut,
    Fut: std::future::Future<Output = R>,
    R: IntoPkRangeFetchOutcome,
{
    fetch_and_build_routing_map_result(container, previous_routing_map, fetch_pk_ranges)
        .await
        .map(|snapshot| snapshot.map)
}

async fn fetch_and_build_routing_map_inner<F, Fut, R>(
    container: ContainerReference,
    previous_routing_map: Option<Arc<ContainerRoutingMap>>,
    fetch_pk_ranges: F,
    incremental_merge_retries_remaining: u32,
) -> CachedRoutingMap
where
    F: Fn(ContainerReference, Option<String>) -> Fut,
    Fut: std::future::Future<Output = R>,
    R: IntoPkRangeFetchOutcome,
{
    // A continuation inherited from the cached map is region-affine: the fetch
    // closure pins every page of a resumed chain to the region that served the
    // page before it. That pin is keyed off "this chain carries a continuation",
    // so it is only ever cleared by a chain that starts *cold*. Remember whether
    // this call resumed such a chain so a fetch failure can discard the
    // continuation and the pin together — see the `None` arm below.
    let inherited_continuation = previous_routing_map
        .as_ref()
        .and_then(|m| m.change_feed_next_if_none_match.clone());
    let resumed_pinned_chain = inherited_continuation.is_some();

    let (fetch_pk_ranges, drained_result) =
        drain_change_feed(&container, inherited_continuation, fetch_pk_ranges).await;
    let (drained, mut refresh_error) = match drained_result {
        Ok(drained) => (drained, None),
        Err(error) if is_caller_timeout(&error) => return Err(error),
        Err(error) => (None, Some(error)),
    };
    let Some((all_ranges, continuation)) = drained else {
        // Falling back to the previously cached map (when one exists) mirrors
        // the merge branch below and avoids regressing the cache to empty on
        // a single transient fetch failure.
        tracing::warn!(
            error = ?refresh_error,
            "Failed to fetch partition key ranges from service; \
             falling back to previous routing map if available"
        );
        if resumed_pinned_chain {
            // This chain resumed an inherited continuation, so the fetch
            // closure pinned it to the region that served the cached
            // page. Keeping that continuation would re-pin every later
            // force-refresh to the same — quite possibly unavailable —
            // region, so a split could never be discovered from a
            // healthy one. Retry once as a cold chain instead: "cold" is
            // defined identically in both layers as "carries no
            // continuation", so dropping the continuation here also
            // clears the pin. The two pieces of state are invalidated
            // together by construction.
            //
            // Recursion is bounded: the retry passes no previous map, so
            // `resumed_pinned_chain` is `false` inside it and it takes
            // the plain fallback below.
            tracing::debug!(
                "Region-pinned partition key range refresh failed; \
                 discarding the pinned continuation and retrying cold"
            );
            let refreshed = Box::pin(fetch_and_build_routing_map_inner(
                container,
                None,
                fetch_pk_ranges,
                0,
            ))
            .await;
            match refreshed {
                Ok(refreshed) if !refreshed.map.ranges().is_empty() => return Ok(refreshed),
                Err(error) if is_caller_timeout(&error) => return Err(error),
                Err(error) => refresh_error = Some(error),
                Ok(_) => {
                    refresh_error.get_or_insert_with(incomplete_refresh_error);
                }
            }
            // Both the pinned and the cold attempt failed. Keep serving
            // the previously cached ranges, but drop the continuation.
            return Ok(RoutingMapSnapshot {
                map: Arc::new(
                    previous_routing_map
                        .as_deref()
                        .map(without_orphaned_continuation)
                        .unwrap_or_else(ContainerRoutingMap::empty),
                ),
                refresh_error,
                response_refresh_started: None,
            });
        }
        return match (previous_routing_map, refresh_error) {
            (Some(map), refresh_error) => Ok(RoutingMapSnapshot {
                map,
                refresh_error,
                response_refresh_started: None,
            }),
            (None, Some(error)) => Err(error),
            (None, None) => Ok(ContainerRoutingMap::empty().into()),
        };
    };

    // Incremental refresh: merge new ranges into the previous routing map.
    if let Some(prev) = previous_routing_map {
        if all_ranges.is_empty() {
            let mut unchanged = (*prev).clone();
            unchanged.change_feed_next_if_none_match = continuation;
            return Ok(unchanged.into());
        }
        match prev.try_combine(all_ranges.into_values().collect(), continuation) {
            Ok(Some(map)) => return Ok(map.into()),
            Ok(None) => {
                tracing::warn!(
                    retries_remaining = incremental_merge_retries_remaining,
                    "Incremental routing map merge incomplete"
                );
            }
            Err(e) => {
                tracing::warn!(
                    retries_remaining = incremental_merge_retries_remaining,
                    error = %e,
                    "Incremental routing map merge failed"
                );
            }
        }

        if incremental_merge_retries_remaining > 0 {
            tracing::debug!(
                "Retrying incremental partition key range refresh before falling back to full refresh"
            );
            return Box::pin(fetch_and_build_routing_map_inner(
                container,
                Some(prev),
                fetch_pk_ranges,
                incremental_merge_retries_remaining - 1,
            ))
            .await;
        }

        tracing::warn!(
            "Incremental routing map merge remained invalid after retry; \
             falling back to full refresh"
        );
        let refreshed = Box::pin(fetch_and_build_routing_map_inner(
            container,
            None,
            fetch_pk_ranges,
            0,
        ))
        .await;
        return match refreshed {
            Ok(refreshed) if refreshed.map.ranges().is_empty() => Ok(RoutingMapSnapshot {
                map: Arc::new(without_orphaned_continuation(&prev)),
                response_refresh_started: None,
                refresh_error: Some(
                    refreshed
                        .refresh_error
                        .unwrap_or_else(incomplete_refresh_error),
                ),
            }),
            Ok(refreshed) => Ok(refreshed),
            Err(error) if is_caller_timeout(&error) => Err(error),
            Err(error) => Ok(RoutingMapSnapshot {
                map: Arc::new(without_orphaned_continuation(&prev)),
                response_refresh_started: None,
                refresh_error: Some(error),
            }),
        };
    }

    // Full (non-incremental) creation. Bounded-retry on invalid or empty
    // snapshots so transient partition metadata gets a short chance to
    // converge instead of being cached or returned as a usable map (see
    // `build_complete_map_with_retry`).
    build_complete_map_with_retry((all_ranges, continuation), container, fetch_pk_ranges)
        .await
        .map(Into::into)
}

/// Runs one full change-feed drain starting from `start_continuation` (`None`
/// for a cold start), following continuation links until the service returns
/// HTTP 304 Not Modified or a page fetch fails outright.
///
/// Returns the accumulated ranges (keyed by range ID; last write wins, so a
/// cascading split's later pages override any stale duplicate seen earlier in
/// the same drain) and the final continuation token, or `None` if any page
/// fetch failed.
///
/// `fetch_pk_ranges` is threaded through by value and handed back to the
/// caller alongside the result (rather than borrowed) so a bounded retry loop
/// can call this more than once without requiring `F: Clone` or `F: Sync` —
/// the fetch closures built by [`crate::driver::cosmos_driver::CosmosDriver`]
/// are `Send` but not necessarily `Sync`, and holding a `&F` across an
/// `.await` would require the latter.
async fn drain_change_feed<F, Fut, R>(
    container: &ContainerReference,
    start_continuation: Option<String>,
    fetch_pk_ranges: F,
) -> (
    F,
    crate::error::Result<
        Option<(
            HashMap<String, crate::models::partition_key_range::PartitionKeyRange>,
            Option<String>,
        )>,
    >,
)
where
    F: Fn(ContainerReference, Option<String>) -> Fut,
    Fut: std::future::Future<Output = R>,
    R: IntoPkRangeFetchOutcome,
{
    let mut all_ranges = HashMap::new();
    let mut continuation = start_continuation;
    let mut iterations_completed = 0u32;

    loop {
        let iteration = iterations_completed;
        iterations_completed += 1;

        tracing::trace!(
            iteration,
            has_continuation = continuation.is_some(),
            "Fetching partition key ranges"
        );

        let fetch = fetch_pk_ranges(container.clone(), continuation.clone());
        let result = match fetch.await.into_outcome() {
            Err(error) => return (fetch_pk_ranges, Err(error)),
            Ok(result) => match result {
                Some(r) => r,
                None => return (fetch_pk_ranges, Ok(None)),
            },
        };

        if result.not_modified {
            continuation = result.continuation.or(continuation);
            tracing::trace!(iteration, "Service returned 304 Not Modified");
            break;
        }

        continuation = result.continuation.or(continuation);

        tracing::trace!(
            iteration,
            range_count = result.ranges.len(),
            "Received partition key ranges"
        );
        all_ranges.extend(
            result
                .ranges
                .into_iter()
                .map(|range| (range.id.clone(), range)),
        );
    }

    tracing::debug!(
        iterations = iterations_completed,
        total_ranges = all_ranges.len(),
        "Partition key range fetch loop completed"
    );

    (fetch_pk_ranges, Ok(Some((all_ranges, continuation))))
}

/// Number of extra incremental attempts before falling back to a cold refresh.
///
/// Retrying once allows a lagging change-feed snapshot to converge without
/// immediately paying for a full routing-map read.
const MAX_INCREMENTAL_MERGE_RETRIES: u32 = 1;

/// Bounded number of attempts to build a complete routing map from a cold
/// fetch when the freshly retrieved ranges are empty, incomplete, or
/// overlapping. During split propagation a gateway can briefly expose
/// incompatible metadata generations; invalid snapshots are never published,
/// but a retry gives the metadata a short chance to converge.
const MAX_TRANSIENT_SNAPSHOT_ATTEMPTS: u32 = 3;

/// Base delay before an invalid-snapshot retry attempt; scaled by the attempt
/// number (50ms, then 100ms) to give a split slightly more time to settle on
/// successive tries without stalling the caller for long.
const TRANSIENT_SNAPSHOT_RETRY_BASE_DELAY_MS: i64 = 50;

/// Builds a routing map from a cold (non-incremental) fetch, retrying a
/// bounded number of times when the assembled ranges are empty, incomplete,
/// or overlapping. Gaps and overlaps are both invalid, non-cacheable maps, but
/// either can be a transient view of different metadata generations while a
/// partition split propagates.
///
/// `first_attempt` is the `(ranges, continuation)` pair the caller already
/// fetched, so the common case (a complete map on the first try) makes no
/// extra requests. `Ok(None)` (an empty range set) is retried the same as
/// invalid range snapshots. No invalid map is ever returned as usable.
async fn build_complete_map_with_retry<F, Fut, R>(
    first_attempt: (
        HashMap<String, crate::models::partition_key_range::PartitionKeyRange>,
        Option<String>,
    ),
    container: ContainerReference,
    mut fetch_pk_ranges: F,
) -> crate::error::Result<ContainerRoutingMap>
where
    F: Fn(ContainerReference, Option<String>) -> Fut,
    Fut: std::future::Future<Output = R>,
    R: IntoPkRangeFetchOutcome,
{
    let mut pending = Some(first_attempt);

    for attempt in 1..=MAX_TRANSIENT_SNAPSHOT_ATTEMPTS {
        let Some((ranges, continuation)) = pending.take() else {
            // The retry re-fetch itself failed outright; nothing left to try.
            break;
        };

        match ContainerRoutingMap::try_create(ranges.into_values().collect(), None, continuation) {
            Ok(Some(map)) => return Ok(map),
            Ok(None) => {
                tracing::warn!(attempt, "Partition key range fetch returned empty set");
            }
            Err(RoutingMapError::IncompleteRanges) => {
                tracing::debug!(
                    attempt,
                    max_attempts = MAX_TRANSIENT_SNAPSHOT_ATTEMPTS,
                    "Partition key ranges incomplete (transient split snapshot)"
                );
            }
            Err(RoutingMapError::OverlappingRanges) => {
                tracing::warn!(
                    attempt,
                    max_attempts = MAX_TRANSIENT_SNAPSHOT_ATTEMPTS,
                    "Partition key ranges overlap (transient metadata snapshot)"
                );
            }
        }

        if attempt < MAX_TRANSIENT_SNAPSHOT_ATTEMPTS {
            azure_core::sleep(azure_core::time::Duration::milliseconds(
                TRANSIENT_SNAPSHOT_RETRY_BASE_DELAY_MS * i64::from(attempt),
            ))
            .await;
            let (fp, drained) = drain_change_feed(&container, None, fetch_pk_ranges).await;
            fetch_pk_ranges = fp;
            pending = drained?;
        }
    }

    tracing::warn!(
        attempts = MAX_TRANSIENT_SNAPSHOT_ATTEMPTS,
        "Partition key ranges still invalid or empty after bounded retries; \
         likely lingering partition metadata propagation"
    );
    Ok(ContainerRoutingMap::empty())
}

/// Parses a pkranges REST response body into partition key ranges.
///
/// Invalid JSON or EPK bounds return a serialization error with the parsing source.
pub(crate) fn parse_pk_ranges_response(
    body: &[u8],
) -> crate::error::Result<Vec<crate::models::partition_key_range::PartitionKeyRange>> {
    let response: PkRangesResponse = serde_json::from_slice(body).map_err(|error| {
        crate::error::CosmosError::builder()
            .with_status(crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
            .with_message(format!(
                "failed to parse partition key ranges response: {error}"
            ))
            .with_source(error)
            .build()
    })?;
    Ok(response.partition_key_ranges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::partition_key_range::PartitionKeyRange as PkRange;

    #[tokio::test]
    async fn shared_refresh_failure_preserves_map_without_hiding_session_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for session_first in [false, true] {
            let cache = PartitionKeyRangeCache::new();
            let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
            let previous = cache
                .try_lookup(&container, false, test_fetch)
                .await
                .unwrap();
            for expected_calls in [2, 1] {
                let calls = Arc::new(AtomicUsize::new(0));
                let count = Arc::clone(&calls);
                let (release, gate) = oneshot::channel::<()>();
                let gate = gate.shared();
                let fail = move |_, continuation: Option<String>| {
                    let call = count.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        continuation.as_deref(),
                        (expected_calls == 2 && call == 0).then_some("test-etag")
                    );
                    let gate = gate.clone();
                    async move {
                        gate.await.unwrap();
                        Err::<Option<PkRangeFetchResult>, _>(
                            crate::error::CosmosError::builder()
                                .with_status(crate::error::CosmosStatus::new(
                                    if continuation.is_some() {
                                        azure_core::http::StatusCode::BadRequest
                                    } else {
                                        azure_core::http::StatusCode::Forbidden
                                    },
                                ))
                                .with_message("metadata unavailable")
                                .build(),
                        )
                    }
                };
                let session =
                    cache.try_lookup_shared_for_session(&container, true, fail.clone(), None);
                let routing = cache.try_lookup_shared(&container, true, fail, None);
                pin_mut!(session, routing);
                if session_first {
                    assert!(futures::poll!(&mut session).is_pending());
                    assert!(futures::poll!(&mut routing).is_pending());
                } else {
                    assert!(futures::poll!(&mut routing).is_pending());
                    assert!(futures::poll!(&mut session).is_pending());
                }
                assert_eq!(
                    cache
                        .cached_routing_map(&container)
                        .await
                        .unwrap()
                        .unwrap()
                        .ranges(),
                    previous.ranges()
                );
                release.send(()).unwrap();
                let (session, routing) = futures::join!(session, routing);
                assert_eq!(
                    session.unwrap_err().status().status_code(),
                    azure_core::http::StatusCode::Forbidden
                );
                assert_eq!(calls.load(Ordering::SeqCst), expected_calls);
                let retained = routing.unwrap().unwrap();
                assert_eq!(retained.ranges(), previous.ranges());
                assert_eq!(retained.change_feed_next_if_none_match, None);
                let cached = cache
                    .try_lookup_shared_for_session(
                        &container,
                        false,
                        |_, _| async {
                            panic!("a cache hit must not fetch or replay the refresh error");
                        },
                        None,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                assert!(Arc::ptr_eq(&cached, &retained));
            }
            let recovered = cache
                .try_lookup_shared_for_session(&container, true, test_fetch, None)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(recovered.ranges(), previous.ranges());
            assert_eq!(
                recovered.change_feed_next_if_none_match.as_deref(),
                Some("test-etag")
            );
        }
    }

    #[tokio::test]
    async fn failed_cold_recovery_after_invalid_incremental_refresh_preserves_error(
    ) -> crate::error::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let previous = cache
            .try_lookup(&container, false, test_fetch)
            .await
            .unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&calls);
        let error = cache
            .try_lookup_shared_for_session(
                &container,
                true,
                move |_, continuation| {
                    let call = count.fetch_add(1, Ordering::SeqCst);
                    async move {
                        match call {
                            0 | 2 => {
                                assert_eq!(continuation.as_deref(), Some("test-etag"));
                                let mut child = make_range("child".into(), "", "FF")?;
                                child.parents = Some(vec!["unknown-parent".to_owned()]);
                                Ok(Some(PkRangeFetchResult {
                                    ranges: vec![child],
                                    continuation: Some("invalid-etag".to_owned()),
                                    not_modified: false,
                                }))
                            }
                            1 | 3 => Ok(Some(PkRangeFetchResult {
                                ranges: vec![],
                                continuation,
                                not_modified: true,
                            })),
                            4 => {
                                assert_eq!(continuation, None);
                                Err(crate::error::CosmosError::builder()
                                    .with_status(crate::error::CosmosStatus::new(
                                        azure_core::http::StatusCode::BadRequest,
                                    ))
                                    .with_message("cold recovery failed")
                                    .build())
                            }
                            _ => panic!("unexpected fetch"),
                        }
                    }
                },
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.status().status_code(),
            azure_core::http::StatusCode::BadRequest
        );
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        let retained = cache.cached_routing_map(&container).await?.unwrap();
        assert_eq!(retained.ranges(), previous.ranges());
        assert_eq!(retained.change_feed_next_if_none_match, None);
        Ok(())
    }

    #[tokio::test]
    async fn cache_disposal_and_invalidation_cancel_unobserved_shared_fills() {
        struct Dropped(Option<oneshot::Sender<()>>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }

        for invalidate in [false, true] {
            let cache = PartitionKeyRangeCache::new();
            let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
            let started = Arc::new(tokio::sync::Notify::new());
            let (sender, dropped) = oneshot::channel();
            let guard = Arc::new(Dropped(Some(sender)));
            let signal = Arc::clone(&started);
            let mut waiter = Box::pin(cache.try_lookup_shared(
                &container,
                false,
                move |_, _| {
                    let guard = Arc::clone(&guard);
                    let signal = Arc::clone(&signal);
                    async move {
                        let _guard = guard;
                        signal.notify_one();
                        futures::future::pending().await
                    }
                },
                None,
            ));
            tokio::select! {
                result = &mut waiter => panic!("fill unexpectedly completed: {result:?}"),
                () = started.notified() => {}
            }
            drop(waiter);
            if invalidate {
                cache.invalidate(&container).await;
                let map = cache
                    .try_lookup_shared(&container, false, test_fetch, None)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!map.ranges().is_empty());
            } else {
                drop(cache);
            }
            tokio::time::timeout(std::time::Duration::from_secs(2), dropped)
                .await
                .expect("cache owner must cancel the worker")
                .expect("worker resources must be released");
        }
    }

    #[tokio::test]
    async fn abandoned_owner_is_taken_over_once_by_concurrent_waiters() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        {
            let owner = cache.try_lookup_result(&container, false, |_, _| {
                futures::future::pending::<crate::error::Result<Option<PkRangeFetchResult>>>()
            });
            pin_mut!(owner);
            assert!(futures::poll!(&mut owner).is_pending());
            assert!(cache
                .cached_routing_map(&container)
                .await
                .unwrap()
                .is_none());
        }
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let results = futures::future::join_all((0..8).map(|_| {
            cache.try_lookup_result(&container, false, |container, continuation| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                test_fetch(container, continuation)
            })
        }))
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let first = results[0].as_ref().unwrap().as_ref().unwrap();
        assert!(results
            .iter()
            .all(|result| { Arc::ptr_eq(first, result.as_ref().unwrap().as_ref().unwrap()) }));
    }

    #[tokio::test]
    async fn joined_callers_keep_their_own_deadlines_in_both_directions() {
        use std::{
            sync::atomic::{AtomicUsize, Ordering},
            time::Duration,
        };

        for owner_expires_first in [false, true] {
            let cache = PartitionKeyRangeCache::new();
            let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
            let now = Instant::now();
            let short = Some(now + Duration::from_millis(20));
            let long = Some(now + Duration::from_secs(2));
            let calls = AtomicUsize::new(0);
            let owner = cache.try_lookup_result_with_deadline(
                &container,
                false,
                |_, _| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    futures::future::pending::<crate::error::Result<Option<PkRangeFetchResult>>>()
                },
                if owner_expires_first { short } else { long },
            );
            pin_mut!(owner);
            assert!(futures::poll!(&mut owner).is_pending());
            let waiter = cache.try_lookup_result_with_deadline(
                &container,
                false,
                |container, token| {
                    assert!(matches!(calls.fetch_add(1, Ordering::SeqCst), 1 | 2));
                    test_fetch(container, token)
                },
                if owner_expires_first { long } else { short },
            );
            pin_mut!(waiter);
            assert!(futures::poll!(&mut waiter).is_pending());
            if owner_expires_first {
                assert!(is_caller_timeout(&owner.await.unwrap_err()));
                assert_eq!(waiter.await.unwrap().unwrap().ranges().len(), 1);
                assert_eq!(calls.load(Ordering::SeqCst), 3);
            } else {
                assert!(is_caller_timeout(&waiter.await.unwrap_err()));
                assert_eq!(calls.load(Ordering::SeqCst), 1);
                assert!(cache
                    .cached_routing_map(&container)
                    .await
                    .unwrap()
                    .is_none());
            }
        }
    }

    #[tokio::test]
    async fn owner_timeout_error_is_not_shared_or_cached_for_longer_waiter() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let (release, gate) = futures::channel::oneshot::channel::<()>();
        let gate = futures::future::FutureExt::shared(gate);
        let owner = cache.try_lookup_result(&container, false, |_, _| {
            let gate = gate.clone();
            async move {
                gate.await.unwrap();
                Err::<Option<PkRangeFetchResult>, _>(caller_timeout())
            }
        });
        pin_mut!(owner);
        assert!(futures::poll!(&mut owner).is_pending());
        let waiter = cache.try_lookup_result(&container, false, test_fetch);
        pin_mut!(waiter);
        assert!(futures::poll!(&mut waiter).is_pending());
        release.send(()).unwrap();
        assert!(is_caller_timeout(&owner.await.unwrap_err()));
        assert_eq!(waiter.await.unwrap().unwrap().ranges().len(), 1);
        assert!(cache
            .cached_routing_map(&container)
            .await
            .unwrap()
            .is_some());
    }

    fn caller_timeout() -> crate::error::CosmosError {
        crate::error::CosmosError::builder()
            .with_status(crate::error::CosmosStatus::from_parts(
                azure_core::http::StatusCode::RequestTimeout,
                Some(crate::error::status_codes::substatus::CLIENT_OPERATION_TIMEOUT),
            ))
            .with_message("caller deadline")
            .build()
    }

    #[tokio::test]
    async fn timed_out_or_cancelled_refresh_retains_last_good_map_without_cold_fallback() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let previous = cache
            .try_lookup_result(&container, false, test_fetch)
            .await
            .unwrap()
            .unwrap();
        let calls = AtomicUsize::new(0);
        let result = cache
            .try_lookup_result(&container, true, |_, token| {
                calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(token.as_deref(), Some("test-etag"));
                futures::future::ready(Err::<Option<PkRangeFetchResult>, _>(caller_timeout()))
            })
            .await;
        assert!(is_caller_timeout(&result.unwrap_err()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(
            &previous,
            &cache.cached_routing_map(&container).await.unwrap().unwrap()
        ));
        {
            let refresh = cache.try_lookup_result(&container, true, |_, token| {
                assert_eq!(token.as_deref(), Some("test-etag"));
                futures::future::pending::<crate::error::Result<Option<PkRangeFetchResult>>>()
            });
            pin_mut!(refresh);
            assert!(futures::poll!(&mut refresh).is_pending());
            assert!(Arc::ptr_eq(
                &previous,
                &cache.cached_routing_map(&container).await.unwrap().unwrap()
            ));
        }
        let refreshed = cache
            .try_lookup_result(&container, true, test_fetch)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(refreshed.ranges(), previous.ranges());
    }

    #[tokio::test]
    async fn ordinary_takeover_failure_preserves_last_good_map_after_refresh_abandonment() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for owner_times_out in [false, true] {
            let cache = PartitionKeyRangeCache::new();
            let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
            let previous = cache
                .try_lookup_result(&container, false, test_fetch)
                .await
                .unwrap()
                .unwrap();
            let (release, gate) = futures::channel::oneshot::channel::<()>();
            let gate = futures::future::FutureExt::shared(gate);
            let mut owner = Box::pin(cache.try_lookup_result(&container, true, |_, token| {
                assert_eq!(token.as_deref(), Some("test-etag"));
                let gate = gate.clone();
                async move {
                    gate.await.unwrap();
                    Err::<Option<PkRangeFetchResult>, _>(caller_timeout())
                }
            }));
            assert!(futures::poll!(&mut owner).is_pending());
            let calls = AtomicUsize::new(0);
            let waiter = cache.try_lookup_result(&container, false, |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                futures::future::ready(Err::<Option<PkRangeFetchResult>, _>(
                    crate::error::CosmosError::builder()
                        .with_status(crate::error::CosmosStatus::new(
                            azure_core::http::StatusCode::BadRequest,
                        ))
                        .with_message("takeover fetch failed")
                        .build(),
                ))
            });
            pin_mut!(waiter);
            assert!(futures::poll!(&mut waiter).is_pending());
            let joined = cache.try_lookup_result(
                &container,
                false,
                |_, _| -> futures::future::Ready<Option<PkRangeFetchResult>> {
                    panic!("joined waiter must share the takeover");
                },
            );
            pin_mut!(joined);
            assert!(futures::poll!(&mut joined).is_pending());
            assert_eq!(calls.load(Ordering::SeqCst), 0);
            if owner_times_out {
                release.send(()).unwrap();
                assert!(is_caller_timeout(&owner.await.unwrap_err()));
            } else {
                drop(owner);
            }
            let retained = waiter.await.unwrap().unwrap();
            assert_eq!(retained.ranges(), previous.ranges());
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert!(Arc::ptr_eq(&retained, &joined.await.unwrap().unwrap()));
            assert!(Arc::ptr_eq(
                &retained,
                &cache.cached_routing_map(&container).await.unwrap().unwrap()
            ));
            let ordinary = cache
                .try_lookup_result(
                    &container,
                    false,
                    |_, _| -> futures::future::Ready<Option<PkRangeFetchResult>> {
                        panic!("last-known-good map should remain initialized");
                    },
                )
                .await
                .unwrap()
                .unwrap();
            assert!(Arc::ptr_eq(&retained, &ordinary));
            cache.invalidate(&container).await;
            let after_invalidation = cache
                .try_lookup_result(&container, false, |_, token| {
                    assert!(token.is_none());
                    futures::future::ready(Err::<Option<PkRangeFetchResult>, _>(caller_timeout()))
                })
                .await;
            assert!(is_caller_timeout(&after_invalidation.unwrap_err()));
            assert!(cache
                .cached_routing_map(&container)
                .await
                .unwrap()
                .is_none());
        }
    }

    #[tokio::test]
    async fn invalidation_during_initialization_does_not_publish_old_generation() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let (release, gate) = futures::channel::oneshot::channel::<()>();
        let gate = futures::future::FutureExt::shared(gate);
        let old = cache.try_lookup_result(&container, false, |container, token| {
            let gate = gate.clone();
            async move {
                gate.await.unwrap();
                test_fetch(container, token).await
            }
        });
        pin_mut!(old);
        assert!(futures::poll!(&mut old).is_pending());
        cache.invalidate(&container).await;
        let current = cache
            .try_lookup_result(&container, false, test_fetch)
            .await
            .unwrap()
            .unwrap();
        release.send(()).unwrap();
        let old = old.await.unwrap().unwrap();
        assert!(!Arc::ptr_eq(&old, &current));
        assert!(Arc::ptr_eq(
            &current,
            &cache.cached_routing_map(&container).await.unwrap().unwrap()
        ));
    }

    #[tokio::test]
    async fn response_repair_takes_over_an_abandoned_refresh() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let previous = cache
            .try_lookup(&container, false, test_fetch)
            .await
            .unwrap();
        let mut refresh = Box::pin(cache.try_lookup_result(&container, true, |_, _| {
            futures::future::pending::<crate::error::Result<Option<PkRangeFetchResult>>>()
        }));
        assert!(futures::poll!(&mut refresh).is_pending());
        drop(refresh);

        cache
            .schedule_refresh_if_current(
                &container,
                &previous,
                &["1".to_owned()],
                |container, token| {
                    assert_eq!(token.as_deref(), Some("test-etag"));
                    test_fetch(container, token)
                },
            )
            .await;
        assert!(cache.has_response_refresh(&container));
        cache.wait_for_response_refresh(&container).await.unwrap();
        let refreshed = cache.cached_routing_map(&container).await.unwrap().unwrap();
        assert!(!Arc::ptr_eq(&previous, &refreshed));
    }

    #[tokio::test]
    async fn successful_noop_response_repair_cools_down_only_that_range() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let initial = cache
            .try_lookup(&container, false, test_fetch)
            .await
            .unwrap();
        let unknown_ranges = ["1".to_owned()];
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let refresh_calls = Arc::clone(&calls);
        cache
            .schedule_refresh_if_current(
                &container,
                &initial,
                &unknown_ranges,
                move |container, token| {
                    refresh_calls.fetch_add(1, Ordering::SeqCst);
                    test_fetch(container, token)
                },
            )
            .await;
        cache.wait_for_response_refresh(&container).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let refreshed = cache.cached_routing_map(&container).await.unwrap().unwrap();

        cache
            .schedule_refresh_if_current(&container, &refreshed, &unknown_ranges, |_, _| async {
                panic!("a cooled-down response must not start another refresh")
            })
            .await;
        assert!(!cache.has_response_refresh(&container));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let forced_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let lookup_calls = Arc::clone(&forced_calls);
        cache
            .try_lookup_shared(
                &container,
                true,
                move |container, token| {
                    lookup_calls.fetch_add(1, Ordering::SeqCst);
                    test_fetch(container, token)
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(forced_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn coalesced_response_repair_cools_down_each_reported_range() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let initial = cache
            .try_lookup(&container, false, test_fetch)
            .await
            .unwrap();
        let (release, gate) = oneshot::channel::<()>();
        let gate = gate.shared();
        let calls = Arc::new(AtomicUsize::new(0));
        let refresh_calls = Arc::clone(&calls);

        cache
            .schedule_refresh_if_current(
                &container,
                &initial,
                &["1".to_owned()],
                move |container, token| {
                    let gate = gate.clone();
                    let calls = Arc::clone(&refresh_calls);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        gate.await.unwrap();
                        test_fetch(container, token).await
                    }
                },
            )
            .await;
        cache
            .schedule_refresh_if_current(&container, &initial, &["2".to_owned()], |_, _| async {
                panic!("the in-flight refresh should be shared")
            })
            .await;

        release.send(()).unwrap();
        cache.wait_for_response_refresh(&container).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let refreshed = cache.cached_routing_map(&container).await.unwrap().unwrap();

        cache
            .schedule_refresh_if_current(&container, &refreshed, &["2".to_owned()], |_, _| async {
                panic!("a range reported during refresh must be cooled down")
            })
            .await;
        assert!(!cache.has_response_refresh(&container));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn response_refresh_cooldown_expires() {
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let range = "1".to_owned();
        let now = Instant::now();
        let mut expirations = HashMap::from([(
            (container.clone(), range.clone()),
            now + RESPONSE_REFRESH_COOLDOWN,
        )]);

        assert!(response_refresh_is_cooled_down(
            &mut expirations,
            &container,
            std::slice::from_ref(&range),
            now,
        ));
        assert!(!response_refresh_is_cooled_down(
            &mut expirations,
            &container,
            std::slice::from_ref(&range),
            now + RESPONSE_REFRESH_COOLDOWN,
        ));
    }

    #[tokio::test]
    async fn obsolete_response_cannot_replace_a_newer_map_or_consume_a_forced_lookup() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let initial = cache
            .try_lookup(&container, false, test_fetch)
            .await
            .unwrap();
        cache
            .schedule_refresh_if_current(&container, &initial, &["1".to_owned()], |_, _| async {
                panic!("an obsolete response must not fetch")
            })
            .await;
        let repair = cache.pending.lock().unwrap()[&container].result.clone();
        // Publish a different map with the same continuation before the worker runs.
        let newer = cache
            .try_lookup(&container, true, test_fetch)
            .await
            .unwrap();
        cache
            .schedule_refresh_if_current(&container, &newer, &["1".to_owned()], test_fetch)
            .await;
        let forced = cache.try_lookup_shared(&container, true, test_fetch, None);
        pin_mut!(forced);
        assert!(futures::poll!(&mut forced).is_pending());
        assert!(repair.await.unwrap().is_none());
        cache.wait_for_response_refresh(&container).await.unwrap();
        let refreshed = cache.cached_routing_map(&container).await.unwrap().unwrap();
        assert!(!Arc::ptr_eq(&newer, &refreshed));
        assert!(Arc::ptr_eq(&forced.await.unwrap().unwrap(), &refreshed));
        cache.invalidate(&container).await;
        cache
            .schedule_refresh_if_current(&container, &refreshed, &["1".to_owned()], |_, _| async {
                panic!("a response must not populate a cold map")
            })
            .await;
        assert!(!cache.has_response_refresh(&container));
        assert!(cache
            .cached_routing_map(&container)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn response_refresh_shares_work_with_forced_lookups_but_not_cached_reads() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let stale = cache
            .try_lookup(&container, false, test_fetch)
            .await
            .unwrap();
        let initial = cache
            .try_lookup(&container, true, test_fetch)
            .await
            .unwrap();
        let (release, gate) = oneshot::channel::<()>();
        let gate = gate.shared();
        cache
            .schedule_refresh_if_current(
                &container,
                &initial,
                &["1".to_owned()],
                move |container, token| {
                    let gate = gate.clone();
                    async move {
                        assert_eq!(token.as_deref(), Some("test-etag"));
                        gate.await.unwrap();
                        test_fetch(container, token).await
                    }
                },
            )
            .await;
        let no_fetch = |_, _| async { panic!("a joined lookup must not fetch") };
        cache
            .schedule_refresh_if_current(&container, &stale, &["1".to_owned()], no_fetch)
            .await;
        let forced = cache.try_lookup_shared(&container, true, no_fetch, None);
        pin_mut!(forced);
        assert!(futures::poll!(&mut forced).is_pending());
        let cached = cache
            .try_lookup_shared(&container, false, no_fetch, None)
            .await
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&cached, &initial));
        release.send(()).unwrap();
        let refreshed = forced.await.unwrap().unwrap();
        assert!(!Arc::ptr_eq(&initial, &refreshed));
        assert!(Arc::ptr_eq(
            &refreshed,
            &cache.cached_routing_map(&container).await.unwrap().unwrap()
        ));
    }

    fn make_range(id: String, min: &str, max: &str) -> crate::error::Result<PkRange> {
        Ok(PkRange::new(
            id,
            EffectivePartitionKey::try_from(min)?,
            EffectivePartitionKey::try_from(max)?,
        ))
    }

    fn test_ranges() -> crate::error::Result<Vec<PkRange>> {
        Ok(vec![make_range("0".into(), "", "FF")?])
    }

    /// Simulates a single-page change feed fetch:
    /// - First call (no continuation): returns all ranges + continuation token.
    /// - Subsequent calls (with continuation): returns 304 Not Modified.
    async fn test_fetch(
        _container: ContainerReference,
        continuation: Option<String>,
    ) -> crate::error::Result<Option<PkRangeFetchResult>> {
        Ok(if continuation.is_some() {
            Some(PkRangeFetchResult {
                ranges: vec![],
                continuation,
                not_modified: true,
            })
        } else {
            Some(PkRangeFetchResult {
                ranges: test_ranges()?,
                continuation: Some("test-etag".to_string()),
                not_modified: false,
            })
        })
    }

    #[tokio::test]
    async fn resolve_returns_range_id() {
        let cache = PartitionKeyRangeCache::new();
        let account = crate::models::AccountReference::with_account_key(
            url::Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "key",
        );
        let container_props = crate::models::ContainerProperties {
            id: "testcontainer".into(),
            partition_key: serde_json::from_str(r#"{"paths":["/pk"],"version":2}"#).unwrap(),
            vector_embedding_policy: None,
            system_properties: Default::default(),
        };
        let container = ContainerReference::new(
            account,
            "testdb",
            "testdb_rid",
            "testcontainer",
            "testcontainer_rid",
            &container_props,
        );
        let pk = PartitionKey::from("hello");

        let range_id = cache
            .resolve_partition_key_range_id(&container, &pk, false, test_fetch)
            .await;

        assert!(range_id.is_some());
        assert_eq!(range_id.unwrap(), "0");
    }

    #[tokio::test]
    async fn empty_pk_returns_none() {
        let cache = PartitionKeyRangeCache::new();
        let account = crate::models::AccountReference::with_account_key(
            url::Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "key",
        );
        let container_props = crate::models::ContainerProperties {
            id: "testcontainer".into(),
            partition_key: serde_json::from_str(r#"{"paths":["/pk"],"version":2}"#).unwrap(),
            vector_embedding_policy: None,
            system_properties: Default::default(),
        };
        let container = ContainerReference::new(
            account,
            "testdb",
            "testdb_rid",
            "testcontainer",
            "testcontainer_rid",
            &container_props,
        );
        let pk = PartitionKey::EMPTY;

        let range_id = cache
            .resolve_partition_key_range_id(&container, &pk, false, test_fetch)
            .await;

        assert!(range_id.is_none());
    }

    #[tokio::test]
    async fn force_refresh_uses_incremental_merge() {
        let cache = PartitionKeyRangeCache::new();
        let account = crate::models::AccountReference::with_account_key(
            url::Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "key",
        );
        let container_props = crate::models::ContainerProperties {
            id: "testcontainer".into(),
            partition_key: serde_json::from_str(r#"{"paths":["/pk"],"version":2}"#).unwrap(),
            vector_embedding_policy: None,
            system_properties: Default::default(),
        };
        let container = ContainerReference::new(
            account,
            "testdb",
            "testdb_rid",
            "testcontainer",
            "testcontainer_rid",
            &container_props,
        );
        let pk = PartitionKey::from("hello");

        // First call: populates the cache.
        let range_id = cache
            .resolve_partition_key_range_id(&container, &pk, false, test_fetch)
            .await;
        assert_eq!(range_id.as_deref(), Some("0"));

        // Second call with force_refresh: the test_fetch callback sees the continuation
        // from the cached map and returns 304 (not_modified), so the existing map is reused.
        let range_id = cache
            .resolve_partition_key_range_id(&container, &pk, true, test_fetch)
            .await;
        assert_eq!(range_id.as_deref(), Some("0"));
    }

    #[test]
    fn parse_pk_ranges_response_test() -> crate::error::Result<()> {
        let body = br#"{
            "PartitionKeyRanges": [
                {"id": "0", "_rid": "rid0", "minInclusive": "", "maxExclusive": "FF"}
            ]
        }"#;
        let ranges = parse_pk_ranges_response(body)?;
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].id, "0");
        Ok(())
    }

    #[test]
    fn parse_pk_ranges_response_rejects_malformed_bounds() {
        for field in ["minInclusive", "maxExclusive"] {
            for invalid in ["A", "00A", "0G", "GG", "00GG", "é", "00😀"] {
                let mut range = serde_json::json!({
                    "id": "0", "minInclusive": "", "maxExclusive": "FF"
                });
                range[field] = invalid.into();
                let body = serde_json::json!({"PartitionKeyRanges": [range]}).to_string();
                let Err(error) = parse_pk_ranges_response(body.as_bytes()) else {
                    panic!("accepted invalid {field}: {invalid:?}");
                };
                assert_eq!(
                    error.status(),
                    crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID
                );
                let Some(source) = std::error::Error::source(&error)
                    .and_then(|source| source.downcast_ref::<serde_json::Error>())
                else {
                    panic!("missing JSON parsing error source");
                };
                assert!(source.is_data());
                assert!(source.line() > 0);
                assert!(source.column() > 0);
                assert!(error.to_string().contains("partition key ranges response"));
                assert!(error.to_string().contains(&source.to_string()));
            }
        }
    }

    #[test]
    fn parse_pk_ranges_response_accepts_empty_lowercase_and_max_bounds() -> crate::error::Result<()>
    {
        let body = br#"{
            "PartitionKeyRanges": [
                {"id": "0", "minInclusive": "", "maxExclusive": "ab"},
                {"id": "1", "minInclusive": "ab", "maxExclusive": "FF"}
            ]
        }"#;
        let ranges = parse_pk_ranges_response(body)?;
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0].min_inclusive, EffectivePartitionKey::MIN);
        assert_eq!(
            ranges[0].max_exclusive,
            EffectivePartitionKey::try_from("AB")?
        );
        assert_eq!(ranges[1].min_inclusive, ranges[0].max_exclusive);
        assert_eq!(ranges[1].max_exclusive, EffectivePartitionKey::MAX);
        Ok(())
    }

    #[tokio::test]
    async fn malformed_bounds_error_is_propagated_and_not_cached() -> crate::error::Result<()> {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let result = cache
            .try_lookup_result(&container, false, |_, _| async {
                Ok::<_, crate::error::CosmosError>(Some(PkRangeFetchResult {
                    ranges: parse_pk_ranges_response(
                        br#"{"PartitionKeyRanges":[{"id":"0","minInclusive":"","maxExclusive":"00GG"}]}"#,
                    )?,
                    continuation: None,
                    not_modified: false,
                }))
            })
            .await;
        let Err(error) = result else {
            panic!("malformed routing metadata must return an error");
        };
        assert_eq!(
            error.status(),
            crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID
        );
        assert!(std::error::Error::source(&error).is_some());
        assert!(cache
            .try_lookup_result(&container, false, test_fetch)
            .await?
            .is_some());
        Ok(())
    }

    // =========================================================================
    // Tests for resolve_partition_key_range_ids (MultiHash / prefix HPK)
    // =========================================================================

    fn make_container(pk_json: &str) -> ContainerReference {
        let account = crate::models::AccountReference::with_account_key(
            url::Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "key",
        );
        let container_props = crate::models::ContainerProperties {
            id: "testcontainer".into(),
            partition_key: serde_json::from_str(pk_json).unwrap(),
            vector_embedding_policy: None,
            system_properties: Default::default(),
        };
        ContainerReference::new(
            account,
            "testdb",
            "testdb_rid",
            "testcontainer",
            "testcontainer_rid",
            &container_props,
        )
    }

    fn routing_map(ranges: Vec<PkRange>, continuation: &str) -> Arc<ContainerRoutingMap> {
        Arc::new(
            ContainerRoutingMap::try_create(ranges, None, Some(continuation.to_string()))
                .unwrap()
                .unwrap(),
        )
    }

    /// A fetch function returning two partition key ranges split at the midpoint "80".
    /// Range "0": ["", "80"), Range "1": ["80", "FF")
    async fn two_range_fetch(
        _container: ContainerReference,
        continuation: Option<String>,
    ) -> crate::error::Result<Option<PkRangeFetchResult>> {
        Ok(if continuation.is_some() {
            Some(PkRangeFetchResult {
                ranges: vec![],
                continuation,
                not_modified: true,
            })
        } else {
            Some(PkRangeFetchResult {
                ranges: vec![
                    make_range("0".into(), "", "80")?,
                    make_range("1".into(), "80", "FF")?,
                ],
                continuation: Some("test-etag".to_string()),
                not_modified: false,
            })
        })
    }

    #[tokio::test]
    async fn resolve_ids_empty_pk_returns_none() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(
            r#"{"paths":["/tenantId","/userId","/sessionId"],"kind":"MultiHash","version":2}"#,
        );

        let result = cache
            .resolve_partition_key_range_ids(&container, &PartitionKey::EMPTY, false, test_fetch)
            .await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn resolve_ids_full_multihash_returns_single_id() {
        let cache = PartitionKeyRangeCache::new();
        let container =
            make_container(r#"{"paths":["/tenantId","/userId"],"kind":"MultiHash","version":2}"#);
        let pk = PartitionKey::from(("tenant1", "user1"));

        let result = cache
            .resolve_partition_key_range_ids(&container, &pk, false, test_fetch)
            .await;

        assert!(result.is_some());
        let ids = result.unwrap();
        assert_eq!(ids.len(), 1);
        assert_eq!(ids[0], "0"); // single range ["", "FF") contains everything
    }

    #[tokio::test]
    async fn resolve_ids_prefix_multihash_returns_multiple_ids() {
        let cache = PartitionKeyRangeCache::new();
        // 3-path MultiHash container
        let container = make_container(
            r#"{"paths":["/tenantId","/userId","/sessionId"],"kind":"MultiHash","version":2}"#,
        );
        // Prefix key: only 1 of 3 components → prefix EPK range spans multiple ranges
        let pk = PartitionKey::from("tenant1");

        let result = cache
            .resolve_partition_key_range_ids(&container, &pk, false, two_range_fetch)
            .await;

        assert!(result.is_some());
        let ids = result.unwrap();
        // The prefix EPK for "tenant1" is a 32-char hex string starting with a digit 0-3
        // (due to 0x3F mask). With ranges split at "80", the prefix range [epk, epk+"FF")
        // falls entirely within range "0" (["", "80")). So we expect 1 ID.
        // This validates the prefix path is exercised (via resolve_overlapping_ranges).
        assert_eq!(ids, vec!["0".to_string()]);
    }

    #[tokio::test]
    async fn resolve_ids_non_multihash_returns_single_id() {
        let cache = PartitionKeyRangeCache::new();
        // Single-hash container (non-MultiHash)
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let pk = PartitionKey::from("hello");

        let result = cache
            .resolve_partition_key_range_ids(&container, &pk, false, test_fetch)
            .await;

        assert!(result.is_some());
        let ids = result.unwrap();
        assert_eq!(ids, vec!["0".to_string()]);
    }

    #[tokio::test]
    async fn resolve_ids_matches_single_resolve() {
        // Full MultiHash key via resolve_partition_key_range_ids should produce the
        // same result as resolve_partition_key_range_id.
        let cache = PartitionKeyRangeCache::new();
        let container =
            make_container(r#"{"paths":["/tenantId","/userId"],"kind":"MultiHash","version":2}"#);
        let pk = PartitionKey::from(("tenant1", "user1"));

        let single = cache
            .resolve_partition_key_range_id(&container, &pk, false, test_fetch)
            .await;
        let plural = cache
            .resolve_partition_key_range_ids(&container, &pk, false, test_fetch)
            .await;

        assert_eq!(single.as_deref(), Some("0"));
        assert_eq!(plural.as_deref(), Some(vec!["0".to_string()].as_slice()));
    }

    // =========================================================================
    // Tests for resolve_all_partition_key_ranges / resolve_partition_key_ranges_for_key
    // (scenarios matching CosmosDriver public methods)
    // =========================================================================

    #[tokio::test]
    async fn try_lookup_returns_all_ranges() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);

        let routing_map = cache.try_lookup(&container, false, two_range_fetch).await;

        assert!(routing_map.is_some());
        let ranges = routing_map.unwrap().ranges().to_vec();
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0].id, "0");
        assert_eq!(ranges[1].id, "1");
    }

    #[tokio::test]
    async fn try_lookup_empty_routing_map_returns_none() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);

        /// Simulates a service failure: returns no ranges and no continuation.
        async fn empty_fetch(
            _container: ContainerReference,
            _continuation: Option<String>,
        ) -> Option<PkRangeFetchResult> {
            Some(PkRangeFetchResult {
                ranges: vec![],
                continuation: None,
                not_modified: true,
            })
        }

        let routing_map = cache.try_lookup(&container, false, empty_fetch).await;

        assert!(routing_map.is_none());
    }

    #[tokio::test]
    async fn try_lookup_fetch_failure_returns_none() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);

        /// Simulates a complete fetch failure (e.g., network error).
        async fn failing_fetch(
            _container: ContainerReference,
            _continuation: Option<String>,
        ) -> Option<PkRangeFetchResult> {
            None
        }

        let routing_map = cache.try_lookup(&container, false, failing_fetch).await;

        assert!(routing_map.is_none());
    }

    #[tokio::test]
    async fn resolve_overlapping_ranges_full_key_returns_single_range() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let pk = PartitionKey::from("hello");

        let pk_def = container.partition_key_definition();
        let epk_range = EffectivePartitionKey::compute_range(pk.values(), pk_def).unwrap();

        // Full key: start == end, so this is a point lookup via get_range_by_effective_partition_key.
        assert_eq!(epk_range.start, epk_range.end);

        // Use try_lookup + manual point lookup (mirrors CosmosDriver::resolve_partition_key_ranges_for_key)
        let routing_map = cache
            .try_lookup(&container, false, test_fetch)
            .await
            .unwrap();
        let range = routing_map.get_range_by_effective_partition_key(&epk_range.start);

        assert!(range.is_some());
        assert_eq!(range.unwrap().id, "0");
    }

    #[tokio::test]
    async fn resolve_overlapping_ranges_prefix_key_returns_multiple() {
        let cache = PartitionKeyRangeCache::new();
        // 3-path MultiHash container with two ranges split at "80"
        let container = make_container(
            r#"{"paths":["/tenantId","/userId","/sessionId"],"kind":"MultiHash","version":2}"#,
        );
        // Prefix key with only 2 of 3 components
        let pk = PartitionKey::from(("tenant1", "user1"));

        let pk_def = container.partition_key_definition();
        let epk_range = EffectivePartitionKey::compute_range(pk.values(), pk_def).unwrap();

        // Prefix key: start != end
        assert_ne!(epk_range.start, epk_range.end);

        let ranges = cache
            .resolve_overlapping_ranges(
                &container,
                &epk_range.start..&epk_range.end,
                false,
                two_range_fetch,
            )
            .await;

        assert!(ranges.is_some());
        // Prefix EPK range may overlap one or both physical ranges depending on hash
        let ranges = ranges.unwrap();
        assert!(!ranges.is_empty());
        // All returned ranges should have valid IDs
        for r in &ranges {
            assert!(!r.id.is_empty());
        }
    }

    #[tokio::test]
    async fn resolve_overlapping_ranges_point_resolves_to_owning_partition_including_boundary(
    ) -> crate::error::Result<()> {
        // Option B (issues #4574 / #4638): an equality / `IN` predicate yields a
        // *point* EPK range `X..X`. `get_overlapping_ranges` treats that as an
        // empty `std::ops::Range` and misses the owning partition when `X` sits
        // on a partition's lower boundary, so `resolve_overlapping_ranges` must
        // route points through the boundary-correct point lookup instead.
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);

        // Point strictly inside range "0" ["", "80").
        let inside = EffectivePartitionKey::try_from("40")?;
        let ranges = cache
            .resolve_overlapping_ranges(&container, &inside..&inside, false, two_range_fetch)
            .await
            .unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].id, "0");

        // Point exactly on the boundary "80" == range "1".min_inclusive. This is
        // the case `get_overlapping_ranges(X..X)` would miss (returns empty).
        let boundary = EffectivePartitionKey::try_from("80")?;
        let ranges = cache
            .resolve_overlapping_ranges(&container, &boundary..&boundary, false, two_range_fetch)
            .await
            .unwrap();
        assert_eq!(ranges.len(), 1);
        assert_eq!(ranges[0].id, "1");
        Ok(())
    }

    #[tokio::test]
    async fn resolve_overlapping_ranges_empty_map_returns_none() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(
            r#"{"paths":["/tenantId","/userId","/sessionId"],"kind":"MultiHash","version":2}"#,
        );
        let pk = PartitionKey::from("tenant1");

        let pk_def = container.partition_key_definition();
        let epk_range = EffectivePartitionKey::compute_range(pk.values(), pk_def).unwrap();

        /// Returns an empty routing map.
        async fn empty_fetch(
            _container: ContainerReference,
            _continuation: Option<String>,
        ) -> Option<PkRangeFetchResult> {
            Some(PkRangeFetchResult {
                ranges: vec![],
                continuation: None,
                not_modified: true,
            })
        }

        let ranges = cache
            .resolve_overlapping_ranges(
                &container,
                &epk_range.start..&epk_range.end,
                false,
                empty_fetch,
            )
            .await;

        assert!(ranges.is_none());
    }

    #[tokio::test]
    async fn force_refresh_repopulates_after_empty_cache() -> crate::error::Result<()> {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);

        let call_count = Arc::new(AtomicUsize::new(0));

        // First fetch: returns empty (simulates transient failure)
        let count = call_count.clone();
        let empty_fetch = move |_container: ContainerReference, _continuation: Option<String>| {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Some(PkRangeFetchResult {
                    ranges: vec![],
                    continuation: None,
                    not_modified: true,
                })
            }
        };

        // First lookup rejects the empty routing map and evicts it.
        assert!(cache
            .try_lookup(&container, false, empty_fetch)
            .await
            .is_none());

        // Force refresh with a fetch that returns valid ranges
        let recovering_fetch = |_container: ContainerReference, continuation: Option<String>| async move {
            Ok::<_, crate::error::CosmosError>(Some(match continuation {
                Some(continuation) => PkRangeFetchResult {
                    ranges: vec![],
                    continuation: Some(continuation),
                    not_modified: true,
                },
                None => PkRangeFetchResult {
                    ranges: vec![make_range("0".into(), "", "FF")?],
                    continuation: Some("etag-2".to_string()),
                    not_modified: false,
                },
            }))
        };

        let map2 = cache
            .try_lookup(&container, true, recovering_fetch)
            .await
            .unwrap();
        assert_eq!(map2.ranges().len(), 1);
        assert_eq!(map2.ranges()[0].id, "0");
        Ok(())
    }

    #[tokio::test]
    async fn drains_more_than_ten_partition_range_pages() -> crate::error::Result<()> {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        const BOUNDARIES: [&str; 12] = [
            "", "10", "20", "30", "40", "50", "60", "70", "80", "90", "A0", "FF",
        ];

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let call_count = Arc::new(AtomicUsize::new(0));
        let continuations_seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let count = call_count.clone();
        let seen = continuations_seen.clone();
        let paged_fetch = move |_container: ContainerReference, continuation: Option<String>| {
            let count = count.clone();
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(continuation.clone());
                let page = count.fetch_add(1, Ordering::SeqCst);
                if page == BOUNDARIES.len() - 1 {
                    return Ok(Some(PkRangeFetchResult {
                        ranges: vec![],
                        continuation,
                        not_modified: true,
                    }));
                }

                Ok::<_, crate::error::CosmosError>(Some(PkRangeFetchResult {
                    ranges: vec![make_range(
                        page.to_string(),
                        BOUNDARIES[page],
                        BOUNDARIES[page + 1],
                    )?],
                    continuation: Some(format!("etag-{page}")),
                    not_modified: false,
                }))
            }
        };

        let routing_map = cache
            .try_lookup(&container, false, paged_fetch)
            .await
            .unwrap();

        assert_eq!(routing_map.ranges().len(), BOUNDARIES.len() - 1);
        assert_eq!(call_count.load(Ordering::SeqCst), BOUNDARIES.len());
        let expected = std::iter::once(None)
            .chain((0..BOUNDARIES.len() - 1).map(|page| Some(format!("etag-{page}"))))
            .collect::<Vec<_>>();
        assert_eq!(*continuations_seen.lock().unwrap(), expected);
        Ok(())
    }

    #[tokio::test]
    async fn redelivered_ranges_are_deduplicated_by_id() -> crate::error::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let call_count = Arc::new(AtomicUsize::new(0));
        let count = call_count.clone();

        let result =
            fetch_and_build_routing_map(container, None, move |_container, continuation| {
                let count = count.clone();
                async move {
                    Ok::<_, crate::error::CosmosError>(Some(
                        match count.fetch_add(1, Ordering::SeqCst) {
                            0 => PkRangeFetchResult {
                                ranges: vec![make_range("0".into(), "", "80")?],
                                continuation: Some("etag-before-split".to_string()),
                                not_modified: false,
                            },
                            1 => PkRangeFetchResult {
                                ranges: vec![
                                    make_range("0".into(), "", "80")?,
                                    make_range("1".into(), "80", "FF")?,
                                ],
                                continuation: Some("etag-after-split".to_string()),
                                not_modified: false,
                            },
                            2 => PkRangeFetchResult {
                                ranges: vec![],
                                continuation,
                                not_modified: true,
                            },
                            call => panic!("unexpected fetch call: {call}"),
                        },
                    ))
                }
            })
            .await?;

        assert_eq!(result.ranges().len(), 2);
        assert_eq!(result.ranges()[0].id, "0");
        assert_eq!(result.ranges()[1].id, "1");
        Ok(())
    }

    #[tokio::test]
    async fn immediate_not_modified_preserves_previous_ranges() -> crate::error::Result<()> {
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let previous = routing_map(test_ranges()?, "etag-previous");

        let result = fetch_and_build_routing_map(
            container,
            Some(previous),
            |_container, continuation| async move {
                Some(PkRangeFetchResult {
                    ranges: vec![],
                    continuation,
                    not_modified: true,
                })
            },
        )
        .await?;

        assert_eq!(result.ranges().len(), 1);
        assert_eq!(
            result.change_feed_next_if_none_match.as_deref(),
            Some("etag-previous")
        );
        Ok(())
    }

    #[tokio::test]
    async fn not_modified_wins_over_non_empty_payload() -> crate::error::Result<()> {
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let previous = routing_map(test_ranges()?, "etag-previous");

        let result = fetch_and_build_routing_map(
            container,
            Some(previous),
            |_container, _continuation| async {
                Ok::<_, crate::error::CosmosError>(Some(PkRangeFetchResult {
                    ranges: vec![make_range("ignored".into(), "", "80")?],
                    continuation: Some("etag-advanced".to_string()),
                    not_modified: true,
                }))
            },
        )
        .await?;

        assert_eq!(result.ranges().len(), 1);
        assert_eq!(result.ranges()[0].id, "0");
        assert_eq!(
            result.change_feed_next_if_none_match.as_deref(),
            Some("etag-advanced")
        );
        Ok(())
    }

    #[tokio::test]
    async fn terminal_page_advances_continuation_without_range_changes() -> crate::error::Result<()>
    {
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let previous = routing_map(test_ranges()?, "etag-previous");

        let result = fetch_and_build_routing_map(
            container,
            Some(previous),
            |_container, _continuation| async {
                Some(PkRangeFetchResult {
                    ranges: vec![],
                    continuation: Some("etag-advanced".to_string()),
                    not_modified: true,
                })
            },
        )
        .await?;

        assert_eq!(result.ranges().len(), 1);
        assert_eq!(
            result.change_feed_next_if_none_match.as_deref(),
            Some("etag-advanced")
        );
        Ok(())
    }

    #[tokio::test]
    async fn real_wire_not_modified_preserves_last_data_etag() -> crate::error::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let call_count = Arc::new(AtomicUsize::new(0));
        let count = call_count.clone();

        let result =
            fetch_and_build_routing_map(container, None, move |_container, _continuation| {
                let count = count.clone();
                async move {
                    Ok::<_, crate::error::CosmosError>(Some(
                        if count.fetch_add(1, Ordering::SeqCst) == 0 {
                            PkRangeFetchResult {
                                ranges: test_ranges()?,
                                continuation: Some("etag-data".to_string()),
                                not_modified: false,
                            }
                        } else {
                            PkRangeFetchResult {
                                ranges: vec![],
                                continuation: None,
                                not_modified: true,
                            }
                        },
                    ))
                }
            })
            .await?;

        assert_eq!(result.ranges().len(), 1);
        assert_eq!(
            result.change_feed_next_if_none_match.as_deref(),
            Some("etag-data")
        );
        assert_eq!(call_count.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn mid_drain_failure_does_not_cache_partial_map() -> crate::error::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let call_count = Arc::new(AtomicUsize::new(0));
        let count = call_count.clone();
        let failing_fetch = move |_container: ContainerReference, _continuation: Option<String>| {
            let count = count.clone();
            async move {
                Ok::<_, crate::error::CosmosError>(
                    if count.fetch_add(1, Ordering::SeqCst) & 1 == 0 {
                        Some(PkRangeFetchResult {
                            ranges: vec![make_range("0".into(), "", "80")?],
                            continuation: Some("etag-partial".to_string()),
                            not_modified: false,
                        })
                    } else {
                        None
                    },
                )
            }
        };

        assert!(cache
            .try_lookup(&container, false, failing_fetch.clone())
            .await
            .is_none());
        assert!(cache
            .try_lookup(&container, false, failing_fetch)
            .await
            .is_none());
        assert_eq!(call_count.load(Ordering::SeqCst), 4);
        Ok(())
    }

    #[tokio::test]
    async fn missing_continuation_preserves_previous_map() -> crate::error::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let previous = routing_map(test_ranges()?, "etag-previous");
        let call_count = Arc::new(AtomicUsize::new(0));
        let count = call_count.clone();

        let result = fetch_and_build_routing_map(
            container,
            Some(previous),
            move |_container, continuation| {
                let count = count.clone();
                async move {
                    Ok::<_, crate::error::CosmosError>(Some(
                        if count.fetch_add(1, Ordering::SeqCst) == 0 {
                            let mut updated = make_range("0".into(), "", "FF")?;
                            updated.throughput_fraction = 0.5;
                            PkRangeFetchResult {
                                ranges: vec![updated],
                                continuation: None,
                                not_modified: false,
                            }
                        } else {
                            PkRangeFetchResult {
                                ranges: vec![],
                                continuation,
                                not_modified: true,
                            }
                        },
                    ))
                }
            },
        )
        .await?;

        assert_eq!(result.ranges()[0].id, "0");
        assert_eq!(result.ranges()[0].throughput_fraction, 0.5);
        assert_eq!(
            result.change_feed_next_if_none_match.as_deref(),
            Some("etag-previous")
        );
        assert_eq!(call_count.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn unknown_incremental_parent_can_converge_on_incremental_retry(
    ) -> crate::error::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let previous = routing_map(test_ranges()?, "etag-previous");
        let call_count = Arc::new(AtomicUsize::new(0));
        let count = call_count.clone();

        let result = fetch_and_build_routing_map(
            container,
            Some(previous),
            move |_container, continuation| {
                let count = count.clone();
                async move {
                    Ok::<_, crate::error::CosmosError>(Some(
                        match count.fetch_add(1, Ordering::SeqCst) {
                            0 => {
                                assert_eq!(continuation.as_deref(), Some("etag-previous"));
                                let mut child = make_range("child".into(), "", "FF")?;
                                child.parents = Some(vec!["ghost-parent".to_string()]);
                                PkRangeFetchResult {
                                    ranges: vec![child],
                                    continuation: Some("etag-child".to_string()),
                                    not_modified: false,
                                }
                            }
                            1 => {
                                assert_eq!(continuation.as_deref(), Some("etag-child"));
                                PkRangeFetchResult {
                                    ranges: vec![],
                                    continuation,
                                    not_modified: true,
                                }
                            }
                            2 => {
                                assert_eq!(
        continuation.as_deref(),
        Some("etag-previous"),
        "the first merge failure must retry the inherited incremental ETag"
    );
                                let mut left = make_range("left".into(), "", "80")?;
                                left.parents = Some(vec!["0".to_string()]);
                                let mut right = make_range("right".into(), "80", "FF")?;
                                right.parents = Some(vec!["0".to_string()]);
                                PkRangeFetchResult {
                                    ranges: vec![left, right],
                                    continuation: Some("etag-child-retry".to_string()),
                                    not_modified: false,
                                }
                            }
                            3 => {
                                assert_eq!(continuation.as_deref(), Some("etag-child-retry"));
                                PkRangeFetchResult {
                                    ranges: vec![],
                                    continuation,
                                    not_modified: true,
                                }
                            }
                            call => panic!("unexpected fetch call: {call}"),
                        },
                    ))
                }
            },
        )
        .await?;

        assert_eq!(result.ranges()[0].id, "left");
        assert_eq!(result.ranges()[1].id, "right");
        assert_eq!(
            result.change_feed_next_if_none_match.as_deref(),
            Some("etag-child-retry")
        );
        assert_eq!(call_count.load(Ordering::SeqCst), 4);
        Ok(())
    }

    /// A cold retry that comes back empty must not hand the previous map's
    /// continuation back to the caller.
    ///
    /// The ranges survive — a stale map still routes better than no map — but
    /// the continuation does not. The cold retry ran with `previous = None`,
    /// which is what releases the region pin, so any continuation left on the
    /// map would now be a region-affine ETag with nothing pinning it to the
    /// region that issued it. The next resumed refresh could then send it
    /// somewhere it means nothing.
    #[tokio::test]
    async fn failed_full_refresh_after_merge_failure_drops_orphaned_continuation(
    ) -> crate::error::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let previous = routing_map(test_ranges()?, "etag-previous");
        let call_count = Arc::new(AtomicUsize::new(0));
        let count = call_count.clone();

        let result = super::fetch_and_build_routing_map_result(
            container,
            Some(previous),
            move |_container, continuation| {
                let count = count.clone();
                async move {
                    Ok::<_, crate::error::CosmosError>(match count.fetch_add(1, Ordering::SeqCst) {
                        0 => {
                            let mut child = make_range("child".into(), "", "FF")?;
                            child.parents = Some(vec!["ghost-parent".to_string()]);
                            Some(PkRangeFetchResult {
                                ranges: vec![child],
                                continuation: Some("etag-child".to_string()),
                                not_modified: false,
                            })
                        }
                        1 => Some(PkRangeFetchResult {
                            ranges: vec![],
                            continuation,
                            not_modified: true,
                        }),
                        2 => {
                            let mut child = make_range("child".into(), "", "FF")?;
                            child.parents = Some(vec!["ghost-parent".to_string()]);
                            Some(PkRangeFetchResult {
                                ranges: vec![child],
                                continuation: Some("etag-child-retry".to_string()),
                                not_modified: false,
                            })
                        }
                        3 => Some(PkRangeFetchResult {
                            ranges: vec![],
                            continuation,
                            not_modified: true,
                        }),
                        4 => None,
                        call => panic!("unexpected fetch call: {call}"),
                    })
                }
            },
        )
        .await?;

        assert_eq!(
            result.refresh_error.unwrap().status(),
            crate::error::status_codes::CLIENT_TOPOLOGY_RESOLUTION_FAILED
        );
        assert_eq!(result.map.ranges()[0].id, "0");
        assert_eq!(
            result.map.change_feed_next_if_none_match, None,
            "the cold retry released the pin, so its continuation is orphaned \
             and must be dropped with it",
        );
        assert_eq!(call_count.load(Ordering::SeqCst), 5);
        Ok(())
    }

    #[tokio::test]
    async fn overlapping_incremental_page_retries_once_before_full_refresh(
    ) -> crate::error::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let previous = routing_map(test_ranges()?, "etag-previous");
        let call_count = Arc::new(AtomicUsize::new(0));
        let count = call_count.clone();

        let result = fetch_and_build_routing_map(
            container,
            Some(previous),
            move |_container, continuation| {
                let count = count.clone();
                async move {
                    Ok::<_, crate::error::CosmosError>(Some(
                        match count.fetch_add(1, Ordering::SeqCst) {
                            0 | 2 => {
                                let mut left = make_range("left".into(), "", "AA")?;
                                left.parents = Some(vec!["0".to_string()]);
                                let mut right = make_range("right".into(), "80", "FF")?;
                                right.parents = Some(vec!["0".to_string()]);
                                PkRangeFetchResult {
                                    ranges: vec![left, right],
                                    continuation: Some(format!("etag-overlap-{continuation:?}")),
                                    not_modified: false,
                                }
                            }
                            1 | 3 | 5 => PkRangeFetchResult {
                                ranges: vec![],
                                continuation,
                                not_modified: true,
                            },
                            4 => PkRangeFetchResult {
                                ranges: vec![
                                    make_range("full-left".into(), "", "80")?,
                                    make_range("full-right".into(), "80", "FF")?,
                                ],
                                continuation: Some("etag-full".to_string()),
                                not_modified: false,
                            },
                            call => panic!("unexpected fetch call: {call}"),
                        },
                    ))
                }
            },
        )
        .await?;

        assert_eq!(result.ranges()[0].id, "full-left");
        assert_eq!(result.ranges()[1].id, "full-right");
        assert_eq!(
            result.change_feed_next_if_none_match.as_deref(),
            Some("etag-full")
        );
        assert_eq!(call_count.load(Ordering::SeqCst), 6);
        Ok(())
    }

    #[tokio::test]
    async fn per_page_retry_does_not_restart_completed_pages() -> crate::error::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let first_page_attempts = Arc::new(AtomicUsize::new(0));
        let second_page_attempts = Arc::new(AtomicUsize::new(0));
        let first = first_page_attempts.clone();
        let second = second_page_attempts.clone();

        let result =
            fetch_and_build_routing_map(container, None, move |_container, continuation| {
                let first = first.clone();
                let second = second.clone();
                async move {
                    Ok::<_, crate::error::CosmosError>(Some(match continuation.as_deref() {
                        None => {
                            first.fetch_add(1, Ordering::SeqCst);
                            PkRangeFetchResult {
                                ranges: vec![make_range("0".into(), "", "80")?],
                                continuation: Some("etag-1".to_string()),
                                not_modified: false,
                            }
                        }
                        Some("etag-1") => {
                            // The request pipeline retries internally; the drain sees
                            // only the successful page result.
                            second.fetch_add(2, Ordering::SeqCst);
                            PkRangeFetchResult {
                                ranges: vec![make_range("1".into(), "80", "FF")?],
                                continuation: Some("etag-2".to_string()),
                                not_modified: false,
                            }
                        }
                        Some("etag-2") => PkRangeFetchResult {
                            ranges: vec![],
                            continuation,
                            not_modified: true,
                        },
                        other => panic!("unexpected continuation: {other:?}"),
                    }))
                }
            })
            .await?;

        assert_eq!(result.ranges().len(), 2);
        assert_eq!(first_page_attempts.load(Ordering::SeqCst), 1);
        assert_eq!(second_page_attempts.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn empty_snapshot_awaiting_eviction_is_not_initialized_topology() {
        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        // Model a concurrent read between completion of the fill and eviction by lookup_inner.
        cache
            .cache
            .get_or_insert_with(container.clone(), || async {
                Ok(ContainerRoutingMap::empty().into())
            })
            .await;
        assert!(cache
            .cached_routing_map(&container)
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn empty_routing_map_is_not_cached() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let call_count = Arc::new(AtomicUsize::new(0));
        let count = call_count.clone();
        let empty_fetch = move |_container: ContainerReference, _continuation: Option<String>| {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Some(PkRangeFetchResult {
                    ranges: vec![],
                    continuation: None,
                    not_modified: true,
                })
            }
        };

        // A consistently empty result is retried up to
        // `MAX_TRANSIENT_SNAPSHOT_ATTEMPTS` times per lookup (bounded convergence
        // for a transient split snapshot) before the lookup gives up, so each
        // `try_lookup` call makes that many fetches — but the map is still
        // never cached as a usable result.
        assert!(cache
            .try_lookup(&container, false, empty_fetch.clone())
            .await
            .is_none());
        assert!(cache
            .try_lookup(&container, false, empty_fetch)
            .await
            .is_none());
        assert_eq!(
            call_count.load(Ordering::SeqCst),
            2 * MAX_TRANSIENT_SNAPSHOT_ATTEMPTS as usize
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cold_fetch_retries_incomplete_snapshot_until_it_converges() -> crate::error::Result<()>
    {
        // A partition split can leave `/pkranges` structurally incomplete for
        // a brief window (parent gone, children not yet visible). The first
        // cold drain here only sees the left half of the space; the second
        // cold drain (triggered by the bounded retry) sees the full space,
        // once the split has settled.
        use std::sync::atomic::{AtomicUsize, Ordering};

        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let cold_entries = Arc::new(AtomicUsize::new(0));
        let entries = cold_entries.clone();

        let result =
            fetch_and_build_routing_map(container, None, move |_container, continuation| {
                let entries = entries.clone();
                async move {
                    if continuation.is_some() {
                        return Ok(Some(PkRangeFetchResult {
                            ranges: vec![],
                            continuation,
                            not_modified: true,
                        }));
                    }
                    let entry = entries.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, crate::error::CosmosError>(Some(if entry == 0 {
                        // First cold attempt: transient split snapshot missing
                        // the right half of the EPK space.
                        PkRangeFetchResult {
                            ranges: vec![make_range("0".into(), "", "80")?],
                            continuation: Some("etag-incomplete".to_string()),
                            not_modified: false,
                        }
                    } else {
                        // Retry: the split has settled and the full space is covered.
                        PkRangeFetchResult {
                            ranges: vec![
                                make_range("0".into(), "", "80")?,
                                make_range("1".into(), "80", "FF")?,
                            ],
                            continuation: Some("etag-complete".to_string()),
                            not_modified: false,
                        }
                    }))
                }
            })
            .await?;

        assert_eq!(result.ranges().len(), 2);
        // Converged on the second cold attempt, well within the bound.
        assert_eq!(cold_entries.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn cold_fetch_gives_up_after_bounded_retries_when_still_incomplete(
    ) -> crate::error::Result<()> {
        // If the snapshot never converges (e.g. a stuck split), the cache
        // must give up after a bounded number of attempts rather than
        // retrying forever, and must never cache or return the incomplete
        // result as a usable map.
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let cold_entries = Arc::new(AtomicUsize::new(0));
        let entries = cold_entries.clone();

        let still_incomplete_fetch =
            move |_container: ContainerReference, continuation: Option<String>| {
                let entries = entries.clone();
                async move {
                    if continuation.is_some() {
                        return Ok(Some(PkRangeFetchResult {
                            ranges: vec![],
                            continuation,
                            not_modified: true,
                        }));
                    }
                    entries.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, crate::error::CosmosError>(Some(PkRangeFetchResult {
                        ranges: vec![make_range("0".into(), "", "80")?],
                        continuation: Some("etag-incomplete".to_string()),
                        not_modified: false,
                    }))
                }
            };

        let routing_map = cache
            .try_lookup(&container, false, still_incomplete_fetch)
            .await;

        assert!(routing_map.is_none());
        assert_eq!(
            cold_entries.load(Ordering::SeqCst),
            MAX_TRANSIENT_SNAPSHOT_ATTEMPTS as usize
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn cold_fetch_retries_overlapping_snapshot_until_it_converges() -> crate::error::Result<()>
    {
        // Lagging split metadata can briefly expose incompatible generations.
        // The overlap remains invalid and is never published, but the next cold
        // snapshot can converge to a complete, non-overlapping topology.
        use std::sync::atomic::{AtomicUsize, Ordering};

        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let cold_entries = Arc::new(AtomicUsize::new(0));
        let entries = cold_entries.clone();

        let result =
            fetch_and_build_routing_map(container, None, move |_container, continuation| {
                let entries = entries.clone();
                async move {
                    if continuation.is_some() {
                        return Ok(Some(PkRangeFetchResult {
                            ranges: vec![],
                            continuation,
                            not_modified: true,
                        }));
                    }
                    let entry = entries.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, crate::error::CosmosError>(Some(if entry == 0 {
                        // "0" covers ["", "90") and "1" covers ["80", "FF"), so
                        // ["80", "90") is double-covered.
                        PkRangeFetchResult {
                            ranges: vec![
                                make_range("0".into(), "", "90")?,
                                make_range("1".into(), "80", "FF")?,
                            ],
                            continuation: Some("etag-overlap".to_string()),
                            not_modified: false,
                        }
                    } else {
                        PkRangeFetchResult {
                            ranges: vec![
                                make_range("0".into(), "", "80")?,
                                make_range("1".into(), "80", "FF")?,
                            ],
                            continuation: Some("etag-converged".to_string()),
                            not_modified: false,
                        }
                    }))
                }
            })
            .await?;

        assert_eq!(result.ranges().len(), 2);
        assert_eq!(cold_entries.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn cold_fetch_gives_up_after_bounded_retries_when_still_overlapping(
    ) -> crate::error::Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);
        let cold_entries = Arc::new(AtomicUsize::new(0));
        let entries = cold_entries.clone();

        let still_overlapping_fetch =
            move |_container: ContainerReference, continuation: Option<String>| {
                let entries = entries.clone();
                async move {
                    if continuation.is_some() {
                        return Ok(Some(PkRangeFetchResult {
                            ranges: vec![],
                            continuation,
                            not_modified: true,
                        }));
                    }
                    entries.fetch_add(1, Ordering::SeqCst);
                    Ok::<_, crate::error::CosmosError>(Some(PkRangeFetchResult {
                        ranges: vec![
                            make_range("0".into(), "", "90")?,
                            make_range("1".into(), "80", "FF")?,
                        ],
                        continuation: Some("etag-overlap".to_string()),
                        not_modified: false,
                    }))
                }
            };

        let routing_map = cache
            .try_lookup(&container, false, still_overlapping_fetch)
            .await;

        assert!(routing_map.is_none());
        assert_eq!(
            cold_entries.load(Ordering::SeqCst),
            MAX_TRANSIENT_SNAPSHOT_ATTEMPTS as usize
        );
        Ok(())
    }

    #[tokio::test]
    async fn force_refresh_with_transient_fetch_failure_preserves_previous_map() {
        // A force-refresh that hits a transient fetch failure on iteration 0
        // must NOT regress the cached routing map to empty: the cached map is
        // the only thing keeping routing decisions working until the next
        // successful refresh.
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);

        // Seed the cache with two ranges via a successful initial lookup.
        let seeded = cache
            .try_lookup(&container, false, two_range_fetch)
            .await
            .unwrap();
        assert_eq!(seeded.ranges().len(), 2);

        // Force-refresh with a fetcher that fails on the first call.
        let call_count = Arc::new(AtomicUsize::new(0));
        let count = call_count.clone();
        let failing_fetch = move |_container: ContainerReference, _continuation: Option<String>| {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                None
            }
        };

        let refreshed = cache
            .try_lookup(&container, true, failing_fetch)
            .await
            .unwrap();

        assert_eq!(
            call_count.load(Ordering::SeqCst),
            2,
            "the pinned attempt fails, then one cold retry is issued before fallback"
        );
        assert_eq!(
            refreshed.ranges().len(),
            2,
            "force-refresh on transient failure must preserve the previously cached map"
        );
        assert_eq!(refreshed.ranges()[0].id, "0");
        assert_eq!(refreshed.ranges()[1].id, "1");

        // The cached entry observed by a subsequent non-refresh lookup must
        // also be the preserved map, not the empty placeholder that would
        // result from the previous bug.
        let after = cache
            .try_lookup(&container, false, |_, _| async {
                if true {
                    panic!("non-refresh lookup must hit cache, not call fetcher");
                }
                None
            })
            .await
            .unwrap();
        assert_eq!(after.ranges().len(), 2);
    }

    #[tokio::test]
    async fn force_refresh_with_unavailable_pinned_region_retries_cold() -> crate::error::Result<()>
    {
        // A refresh that resumes a cached continuation is pinned to the region
        // that served the previous page. When that region is unavailable the
        // pinned fetch must not be the end of the story: the continuation is
        // discarded and the fetch retried cold, which is hedge-eligible and can
        // land in a healthy region.
        use std::sync::{Arc, Mutex};

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);

        // Seed the cache. `two_range_fetch` stores continuation "test-etag".
        let seeded = cache
            .try_lookup(&container, false, two_range_fetch)
            .await
            .unwrap();
        assert_eq!(seeded.ranges().len(), 2);
        assert_eq!(
            seeded.change_feed_next_if_none_match.as_deref(),
            Some("test-etag")
        );

        // "test-etag" is affine to a region that is now down; a cold call is
        // served by a healthy region and observes a completed split.
        let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let recorder = seen.clone();
        let failover_fetch = move |_container: ContainerReference, continuation: Option<String>| {
            let recorder = recorder.clone();
            async move {
                recorder.lock().unwrap().push(continuation.clone());
                Ok::<_, crate::error::CosmosError>(match continuation.as_deref() {
                    // Pinned region: unreachable.
                    Some("test-etag") => None,
                    // Healthy region drained the cold chain.
                    Some(_) => Some(PkRangeFetchResult {
                        ranges: vec![],
                        continuation,
                        not_modified: true,
                    }),
                    // Cold first page from the healthy region.
                    None => Some(PkRangeFetchResult {
                        ranges: vec![
                            make_range("2".into(), "", "40")?,
                            make_range("3".into(), "40", "80")?,
                            make_range("1".into(), "80", "FF")?,
                        ],
                        continuation: Some("healthy-etag".to_string()),
                        not_modified: false,
                    }),
                })
            }
        };

        let refreshed = cache
            .try_lookup(&container, true, failover_fetch)
            .await
            .unwrap();

        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen[0].as_deref(),
            Some("test-etag"),
            "the first attempt resumes the pinned chain"
        );
        assert_eq!(
            seen[1], None,
            "the failed pinned chain must be retried cold so the region pin is released"
        );
        assert_eq!(
            refreshed.ranges().len(),
            3,
            "the cold retry's post-split map must replace the stale cached one"
        );
        assert_eq!(
            refreshed.change_feed_next_if_none_match.as_deref(),
            Some("healthy-etag"),
            "the adopted map carries the healthy region's continuation"
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_pinned_refresh_clears_stale_continuation() -> crate::error::Result<()> {
        // When both the pinned attempt and the cold retry fail, the cached
        // ranges are kept (routing must keep working) but the region-affine
        // continuation is dropped. Without that, every later force-refresh
        // would replay the same token against the same unreachable region and
        // the container could never recover a routing map from a healthy one.
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };

        let cache = PartitionKeyRangeCache::new();
        let container = make_container(r#"{"paths":["/pk"],"version":2}"#);

        let seeded = cache
            .try_lookup(&container, false, two_range_fetch)
            .await
            .unwrap();
        assert_eq!(seeded.ranges().len(), 2);

        let call_count = Arc::new(AtomicUsize::new(0));
        let count = call_count.clone();
        let all_regions_down = move |_container: ContainerReference,
                                     _continuation: Option<String>| {
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Err::<Option<PkRangeFetchResult>, _>(
                    crate::error::CosmosError::builder()
                        .with_status(crate::error::CosmosStatus::from_parts(
                            azure_core::http::StatusCode::ServiceUnavailable,
                            None,
                        ))
                        .with_message("transient metadata failure")
                        .build(),
                )
            }
        };

        let refreshed = cache
            .try_lookup_result(&container, true, &all_regions_down)
            .await
            .expect("a failed refresh must preserve a valid cached map")
            .unwrap();

        assert_eq!(
            call_count.load(Ordering::SeqCst),
            2,
            "pinned attempt plus exactly one cold retry — the retry must not recurse"
        );
        assert_eq!(
            refreshed.ranges().len(),
            2,
            "cached ranges survive so routing keeps working"
        );
        assert!(
            refreshed.change_feed_next_if_none_match.is_none(),
            "the region-affine continuation must be discarded with its pin"
        );

        let refreshed = cache
            .try_lookup_result(&container, true, all_regions_down)
            .await?
            .unwrap();
        assert_eq!(call_count.load(Ordering::SeqCst), 3);
        assert_eq!(refreshed.ranges().len(), 2);

        // The container is no longer wedged: the next force-refresh starts a
        // cold, hedge-eligible chain instead of replaying the pinned token.
        let seen = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
        let recorder = seen.clone();
        let recovered_fetch = move |_container: ContainerReference,
                                    continuation: Option<String>| {
            let recorder = recorder.clone();
            async move {
                recorder.lock().unwrap().push(continuation.clone());
                Ok::<_, crate::error::CosmosError>(if continuation.is_some() {
                    Some(PkRangeFetchResult {
                        ranges: vec![],
                        continuation,
                        not_modified: true,
                    })
                } else {
                    let mut ranges = vec![
                        make_range("2".into(), "", "40")?,
                        make_range("3".into(), "40", "80")?,
                        make_range("1".into(), "80", "FF")?,
                    ];
                    for child in &mut ranges[..2] {
                        child.parents = Some(vec!["0".to_string()]);
                    }
                    Some(PkRangeFetchResult {
                        ranges,
                        continuation: Some("recovered-etag".to_string()),
                        not_modified: false,
                    })
                })
            }
        };

        let recovered = cache
            .try_lookup(&container, true, recovered_fetch)
            .await
            .unwrap();

        assert_eq!(
            *seen.lock().unwrap(),
            vec![None, Some("recovered-etag".to_string())],
            "recovery must start cold and drain through the terminal page"
        );
        assert_eq!(recovered.ranges().len(), 3);
        assert_eq!(
            recovered.change_feed_next_if_none_match.as_deref(),
            Some("recovered-etag")
        );
        Ok(())
    }
}
