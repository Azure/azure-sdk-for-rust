// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! In-memory session token cache keyed by collection resource ID.

use crate::{
    driver::cache::ContainerRoutingMap,
    models::{
        partition_key_range::PartitionKeyRangeStatus, resource_id::ResourceId,
        vector_session_token::SessionTokenValue, ContainerReference, SessionToken,
    },
};
use std::collections::{HashMap, HashSet};
use std::sync::RwLock;

use azure_core::fmt::SafeDebug;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScopingError {
    UnsafeScoping,
    UnknownProgress,
}

/// Scoped progress plus whether any progress names a range newer than the routing map.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ScopedSessionToken {
    pub(crate) token: Option<SessionToken>,
    /// Highest numeric range ID named by the progress.
    pub(crate) progress_range_id: Option<i32>,
    pub(crate) topology_lagging: bool,
}

fn unknown_range(map: &ContainerRoutingMap, id: &str) -> bool {
    map.range(id).is_none() && !map.is_gone(id)
}

/// Cached progress and range IDs for one collection, discarded together on remap.
#[derive(Debug, Default)]
struct CollectionProgress {
    by_range: HashMap<String, SessionTokenValue>,
    numeric_max: Option<(i32, String)>,
    non_numeric: Vec<String>,
}

impl CollectionProgress {
    fn observe_range(&mut self, id: &str) {
        let id = id.trim();
        if id.is_empty() {
            return;
        }
        match id.parse::<i32>() {
            Ok(number) => {
                if self
                    .numeric_max
                    .as_ref()
                    .is_none_or(|(max, _)| number > *max)
                {
                    self.numeric_max = Some((number, id.to_owned()));
                }
            }
            Err(_) if !self.non_numeric.iter().any(|known| known == id) => {
                self.non_numeric.push(id.to_owned())
            }
            Err(_) => {}
        }
    }

    fn outpaces(&self, map: &ContainerRoutingMap) -> bool {
        let high_water = map.highest_non_offline_pk_range_id();
        let numeric_lag = self.numeric_max.as_ref().is_some_and(|(max, id)| {
            if *max <= high_water {
                return false;
            }
            // A known offline or gone maximum can mask a lower, unknown split child.
            unknown_range(map, id)
                || self.by_range.keys().any(|key| {
                    let key = key.trim();
                    key.parse::<i32>().is_ok_and(|n| n > high_water) && unknown_range(map, key)
                })
        });
        numeric_lag || self.non_numeric.iter().any(|id| unknown_range(map, id))
    }
}

/// An in-memory cache of session tokens for Cosmos DB containers.
///
/// Tokens are stored **per partition-key-range within each collection**, keyed
/// by the collection's resource ID (RID). A secondary name→RID index allows
/// name-based lookups and container-recreation detection.
///
/// Thread-safety is provided via [`std::sync::RwLock`] because the lock is
/// never held across `.await` points.
#[derive(SafeDebug)]
pub(crate) struct SessionContainer {
    inner: RwLock<SessionContainerInner>,
}

#[derive(Debug, Default)]
struct SessionContainerInner {
    #[cfg(test)]
    composite_token_builds: std::sync::atomic::AtomicU64,
    /// `collection_rid → (pk_range_id → SessionTokenValue)`
    tokens: HashMap<ResourceId, CollectionProgress>,
    /// `collection_name_path → collection_rid` (name path = `dbs/{db}/colls/{coll}`)
    name_to_rid: HashMap<String, ResourceId>,
}

/// Returns the container path used as the session-token index key, reusing the
/// pre-computed path by skipping the leading `/`.
///
/// For name-addressed containers this is `dbs/{db}/colls/{coll}`; for RID-addressed
/// containers it is the RID-based path. Either way it is stable per container and
/// consistent between `set` and `resolve`, which is all the name→RID fallback needs.
fn index_path(container: &ContainerReference) -> &str {
    // base_path() returns "/dbs/.../colls/..."; skip the leading '/'.
    &container.base_path()[1..]
}

impl SessionContainer {
    /// Creates a new, empty session container.
    pub(crate) fn new() -> Self {
        Self {
            inner: RwLock::new(SessionContainerInner::default()),
        }
    }

    /// Scopes caller-owned progress without consulting or updating the session cache.
    ///
    /// Returns `Ok(None)` when the target lineage has no progress, or an error when scoping is unsafe.
    pub(crate) fn try_scope_explicit_token(
        token: &SessionToken,
        partition_key_range_id: Option<&str>,
        topology: Option<&ContainerRoutingMap>,
    ) -> Result<Option<SessionToken>, ScopingError> {
        Self::scope_explicit_token(token, partition_key_range_id, topology)
            .map(|scoped| scoped.token)
    }

    /// Scopes caller-owned progress and reports whether any segment outpaces `topology`.
    pub(crate) fn scope_explicit_token(
        token: &SessionToken,
        partition_key_range_id: Option<&str>,
        topology: Option<&ContainerRoutingMap>,
    ) -> Result<ScopedSessionToken, ScopingError> {
        let map = topology.ok_or(ScopingError::UnsafeScoping)?;
        let range = partition_key_range_id
            .and_then(|id| map.range(id))
            .ok_or(ScopingError::UnsafeScoping)?;
        if range.status != PartitionKeyRangeStatus::Online {
            return Err(ScopingError::UnsafeScoping);
        }
        let parents = range.parents.as_deref().unwrap_or(&[]);
        let mut sources = parents.to_vec();
        sources.push(range.id.clone());
        let mut tokens = HashMap::new();
        let mut progress_range_id = None;
        let mut topology_lagging = false;
        let high_water = map.highest_non_offline_pk_range_id();
        for segment in token.as_str().split(',') {
            let (id, value) = match segment.split_once(':') {
                Some((id, value)) => (id.trim(), Some(value)),
                None => (segment.trim(), None),
            };
            if value.is_some() && !id.is_empty() {
                let numeric = id.parse::<i32>().ok();
                progress_range_id = progress_range_id.max(numeric);
                topology_lagging |=
                    numeric.is_none_or(|n| n > high_water) && unknown_range(map, id);
            }
            if !sources.iter().any(|source| source == id) {
                continue;
            }
            let value = value.ok_or(ScopingError::UnsafeScoping)?.trim();
            // The general parser tolerates repeated region fields; do not discard caller progress.
            let mut regions = HashSet::new();
            for progress in value.split('#').skip(2) {
                let (region, _) = progress
                    .split_once('=')
                    .ok_or(ScopingError::UnsafeScoping)?;
                if !regions.insert(
                    region
                        .parse::<u64>()
                        .map_err(|_| ScopingError::UnsafeScoping)?,
                ) {
                    return Err(ScopingError::UnsafeScoping);
                }
            }
            let value = SessionTokenValue::parse(value).map_err(|_| ScopingError::UnsafeScoping)?;
            if tokens.insert(id.to_owned(), value).is_some() {
                return Err(ScopingError::UnsafeScoping);
            }
        }

        Ok(ScopedSessionToken {
            token: Self::build_scoped_token(&tokens, &range.id, &sources)?,
            progress_range_id,
            topology_lagging,
        })
    }

    fn build_scoped_token(
        tokens: &HashMap<String, SessionTokenValue>,
        target: &str,
        sources: &[String],
    ) -> Result<Option<SessionToken>, ScopingError> {
        let mut kind = None;
        for value in sources.iter().filter_map(|id| tokens.get(id)) {
            let current = std::mem::discriminant(value);
            if kind.is_some_and(|previous| previous != current) {
                return Err(ScopingError::UnsafeScoping);
            }
            kind = Some(current);
        }
        Ok(Self::build_parent_token(tokens, target, sources))
    }

    /// Builds a composite session token string from the cached inner state.
    ///
    /// Segments are sorted by partition-key-range ID for deterministic output.
    #[cfg(any(test, feature = "unstable_dtx"))]
    fn build_composite_token(
        inner: &SessionContainerInner,
        collection_rid: &str,
    ) -> Option<SessionToken> {
        #[cfg(test)]
        inner
            .composite_token_builds
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pk_map = &inner.tokens.get(collection_rid)?.by_range;
        if pk_map.is_empty() {
            return None;
        }

        let mut entries: Vec<_> = pk_map.iter().collect();
        entries.sort_by_key(|(a, _)| *a);
        let composite: Vec<String> = entries
            .iter()
            .map(|(pk_range_id, vector)| format!("{pk_range_id}:{vector}"))
            .collect();
        Some(SessionToken::new(composite.join(",")))
    }

    /// Resolves a session token for the given container, trying first by RID
    /// then falling back to name-based resolution.
    #[cfg(any(test, feature = "unstable_dtx"))]
    pub(crate) fn resolve_session_token(
        &self,
        container: &ContainerReference,
    ) -> Option<SessionToken> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let rid = container.rid();

        // Try direct RID lookup
        if let Some(token) = Self::build_composite_token(&guard, rid) {
            return Some(token);
        }

        // Fall back to name → RID → token
        let np = index_path(container);
        if let Some(resolved_rid) = guard.name_to_rid.get(np) {
            return Self::build_composite_token(&guard, resolved_rid.as_str());
        }

        None
    }

    /// Checks token presence without serializing the container-wide composite.
    pub(crate) fn has_session_token(&self, container: &ContainerReference) -> bool {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let has_tokens = |rid: &str| {
            guard
                .tokens
                .get(rid)
                .is_some_and(|progress| !progress.by_range.is_empty())
        };
        has_tokens(container.rid())
            || guard
                .name_to_rid
                .get(index_path(container))
                .is_some_and(|rid| has_tokens(rid.as_str()))
    }

    /// Resolves the session token for a single partition-key range as
    /// `<pk_range_id>:<vector>`.
    ///
    /// Used on the RNTBD/thin-client path where a request targets exactly one
    /// physical partition: that backend rejects a multi-range composite token
    /// (`"Session token specified is invalid."`), so a partition-scoped request
    /// must carry only its own range's token. Returns `None` when no token has
    /// been cached for that range yet (the request is then sent without one).
    #[cfg(any(test, feature = "unstable_dtx"))]
    pub(crate) fn resolve_session_token_for_range(
        &self,
        container: &ContainerReference,
        pk_range_id: &str,
    ) -> Option<SessionToken> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());

        let lookup = |rid: &str| -> Option<SessionToken> {
            let vector = guard.tokens.get(rid)?.by_range.get(pk_range_id)?;
            Some(SessionToken::new(format!("{pk_range_id}:{vector}")))
        };

        let rid = container.rid();
        if let Some(token) = lookup(rid) {
            return Some(token);
        }
        let np = index_path(container);
        let resolved_rid = guard.name_to_rid.get(np)?;
        lookup(resolved_rid.as_str())
    }

    /// Resolves the session token for a specific partition key range.
    ///
    /// If the target range has no token, parent ranges are merged and emitted
    /// using the target range ID. This mirrors the gateway's parent walk for
    /// freshly split children.
    #[cfg(any(test, feature = "unstable_dtx"))]
    pub(crate) fn resolve_session_token_for_partition_key_range(
        &self,
        container: &ContainerReference,
        partition_key_range_id: &str,
        parents: &[String],
    ) -> Option<SessionToken> {
        if let Some(token) = self.resolve_session_token_for_range(container, partition_key_range_id)
        {
            return Some(token);
        }

        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        let progress = guard.tokens.get(container.rid()).or_else(|| {
            let np = index_path(container);
            guard
                .name_to_rid
                .get(np)
                .and_then(|resolved_rid| guard.tokens.get(resolved_rid))
        })?;

        Self::build_parent_token(&progress.by_range, partition_key_range_id, parents)
    }

    fn build_parent_token(
        pk_map: &HashMap<String, SessionTokenValue>,
        partition_key_range_id: &str,
        parents: &[String],
    ) -> Option<SessionToken> {
        let mut merged: Option<SessionTokenValue> = None;
        for parent in parents {
            let Some(parent_token) = pk_map.get(parent) else {
                continue;
            };
            match &mut merged {
                Some(current) => {
                    current.merge(parent_token);
                }
                None => merged = Some(parent_token.clone()),
            }
        }

        merged.map(|token| SessionToken::new(format!("{partition_key_range_id}:{token}")))
    }

    /// Scopes cached progress to the target lineage using the shared merge rules.
    pub(crate) fn try_resolve_session_token_for_gateway(
        &self,
        container: &ContainerReference,
        partition_key_range_id: Option<&str>,
        topology: Option<&ContainerRoutingMap>,
    ) -> Result<Option<SessionToken>, ScopingError> {
        self.scope_cached_token(container, partition_key_range_id, topology)
            .map(|scoped| scoped.token)
    }

    /// Scopes cached progress and reports whether any cached range outpaces `topology`.
    pub(crate) fn scope_cached_token(
        &self,
        container: &ContainerReference,
        partition_key_range_id: Option<&str>,
        topology: Option<&ContainerRoutingMap>,
    ) -> Result<ScopedSessionToken, ScopingError> {
        let unscoped = || ScopedSessionToken {
            token: None,
            progress_range_id: None,
            topology_lagging: false,
        };
        let guard = self.inner.read().unwrap_or_else(|error| error.into_inner());
        let rid = if guard
            .tokens
            .get(container.rid())
            .is_some_and(|progress| !progress.by_range.is_empty())
        {
            container.rid()
        } else {
            let Some(rid) = guard.name_to_rid.get(index_path(container)) else {
                return Ok(unscoped());
            };
            rid.as_str()
        };
        let Some(progress) = guard.tokens.get(rid) else {
            return Ok(unscoped());
        };
        let tokens = &progress.by_range;
        let map = topology.ok_or(ScopingError::UnsafeScoping)?;
        let range = partition_key_range_id
            .and_then(|id| map.range(id))
            .ok_or(ScopingError::UnsafeScoping)?;
        if range.status != PartitionKeyRangeStatus::Online {
            return Err(ScopingError::UnsafeScoping);
        }
        let mut sources = range.parents.clone().unwrap_or_default();
        sources.push(range.id.clone());
        let token = Self::build_scoped_token(tokens, &range.id, &sources)?;
        // A retired range may be an unrecorded ancestor after multiple splits.
        if token.is_none() && tokens.keys().any(|id| map.range(id).is_none()) {
            return Err(ScopingError::UnknownProgress);
        }
        Ok(ScopedSessionToken {
            topology_lagging: token.is_some() && progress.outpaces(map),
            token,
            progress_range_id: progress.numeric_max.as_ref().map(|(max, _)| *max),
        })
    }

    #[cfg(test)]
    pub(crate) fn composite_token_build_count(&self) -> u64 {
        self.inner
            .read()
            .unwrap()
            .composite_token_builds
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Stores (or merges) a session token for a given container.
    ///
    /// The `session_token_value` is the raw `x-ms-session-token` header value
    /// which may contain multiple comma-separated `<pkRangeId>:<vector>` segments.
    ///
    /// A differing existing name→RID mapping is left unchanged. Container
    /// recreation remaps names explicitly through [`Self::remap_container`], so a
    /// late response from the old container cannot restore stale session state.
    #[cfg(test)]
    pub(crate) fn set_session_token(
        &self,
        container: &ContainerReference,
        session_token_value: &str,
    ) {
        self.capture_ranges(container, session_token_value);
    }

    pub(crate) fn capture_ranges<'a>(
        &self,
        container: &ContainerReference,
        token: &'a str,
    ) -> Vec<&'a str> {
        self.set_session_token_inner(container, token, false)
            .expect("non-strict capture ignores malformed segments")
    }

    /// Stores or merges a session token and returns an error if any segment is malformed.
    #[cfg(feature = "unstable_dtx")]
    pub(crate) fn set_session_token_checked(
        &self,
        container: &ContainerReference,
        session_token_value: &str,
    ) -> crate::error::Result<()> {
        self.set_session_token_inner(container, session_token_value, true)
            .map(drop)
    }

    fn set_session_token_inner<'a>(
        &self,
        container: &ContainerReference,
        session_token_value: &'a str,
        strict: bool,
    ) -> crate::error::Result<Vec<&'a str>> {
        let mut parsed = Vec::new();
        for segment in session_token_value.split(',') {
            let segment = segment.trim();
            if segment.is_empty() {
                continue;
            }
            match segment.split_once(':') {
                Some((pk_range_id, token_str)) => match SessionTokenValue::parse(token_str) {
                    Ok(token) => parsed.push((pk_range_id, token)),
                    Err(error) if strict => return Err(error),
                    Err(_) => continue,
                },
                None if strict => {
                    return Err(crate::error::CosmosError::builder()
                        .with_status(crate::error::CosmosStatus::new(
                            azure_core::http::StatusCode::BadRequest,
                        ))
                        .with_message("invalid session token segment: missing ':'")
                        .build())
                }
                None => continue,
            }
        }

        let collection_rid = container.rid();
        let np = index_path(container);
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());

        let rid = ResourceId::new(collection_rid.to_owned());

        if guard
            .name_to_rid
            .get(np)
            .is_some_and(|current| current.as_str() != collection_rid)
        {
            return Ok(Vec::new());
        }
        guard.name_to_rid.insert(np.to_owned(), rid.clone());

        let progress = guard.tokens.entry(rid).or_default();

        Ok(parsed
            .into_iter()
            .filter_map(|(pk_range_id, new_token)| {
                progress.observe_range(pk_range_id);
                progress
                    .by_range
                    .entry(pk_range_id.to_owned())
                    .and_modify(|existing| {
                        existing.merge(&new_token);
                    })
                    .or_insert(new_token);
                (!pk_range_id.is_empty()).then_some(pk_range_id)
            })
            .collect())
    }

    /// Atomically moves a name-addressed container's session state to a new RID.
    ///
    /// Returns `false` when the name already points to a third RID, indicating
    /// that a newer recreation won and this caller must not move the mapping
    /// backwards.
    pub(crate) fn remap_container(
        &self,
        old: &ContainerReference,
        new: &ContainerReference,
    ) -> bool {
        let old_path = index_path(old);
        if old_path != index_path(new) || old.is_by_rid() || new.is_by_rid() {
            return false;
        }

        let old_rid = ResourceId::new(old.rid().to_owned());
        let new_rid = ResourceId::new(new.rid().to_owned());
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());

        if guard
            .name_to_rid
            .get(old_path)
            .is_some_and(|current| current != &old_rid && current != &new_rid)
        {
            return false;
        }

        guard.tokens.remove(&old_rid);
        guard.name_to_rid.insert(old_path.to_owned(), new_rid);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        AccountReference, ContainerProperties, PartitionKeyDefinition, SystemProperties,
    };
    use std::borrow::Cow;
    use url::Url;

    fn test_container(db_name: &str, coll_name: &str, coll_rid: &str) -> ContainerReference {
        let account = AccountReference::with_account_key(
            Url::parse("https://test.documents.azure.com:443/").unwrap(),
            "dGVzdA==",
        );
        let pk_def: PartitionKeyDefinition = serde_json::from_str(r#"{"paths":["/pk"]}"#).unwrap();
        let props = ContainerProperties {
            id: Cow::Owned(coll_name.to_owned()),
            partition_key: pk_def,
            vector_embedding_policy: None,
            system_properties: SystemProperties::default(),
        };
        ContainerReference::new(
            account,
            db_name.to_owned(),
            "db_rid1".to_owned(),
            coll_name.to_owned(),
            coll_rid.to_owned(),
            &props,
        )
    }

    fn topology(ranges: serde_json::Value) -> ContainerRoutingMap {
        ContainerRoutingMap::try_create(serde_json::from_value(ranges).unwrap(), None, None)
            .unwrap()
            .unwrap()
    }

    #[test]
    fn explicit_compound_scoping_preserves_complete_vectors_and_original() {
        let map = topology(serde_json::json!([
            {"id":"0","minInclusive":"","maxExclusive":"80"},
            {"id":"1","minInclusive":"80","maxExclusive":"C0"},
            {"id":"2","minInclusive":"C0","maxExclusive":"FF"}
        ]));
        let original = "0:1#100#1=90#2=-1,1:2#20#3=18";
        let token = SessionToken::new(original);
        for (target, expected) in [("0", "0:1#100#1=90#2=-1"), ("1", "1:2#20#3=18")] {
            assert_eq!(
                SessionContainer::try_scope_explicit_token(&token, Some(target), Some(&map)),
                Ok(Some(SessionToken::new(expected)))
            );
            assert_eq!(token.as_str(), original);
        }
        assert_eq!(
            SessionContainer::try_scope_explicit_token(&token, Some("2"), Some(&map)),
            Ok(None)
        );
    }

    #[test]
    fn explicit_compound_scoping_trims_ids_and_values() {
        let map = topology(serde_json::json!([
            {"id":"0","minInclusive":"","maxExclusive":"FF"}
        ]));
        for original in ["2:1#7,0 :1#99", "2:1#7,0: 1#99", " 2 : 1#7 , 0 : 1#99 "] {
            let token = SessionToken::new(original);
            assert_eq!(
                SessionContainer::try_scope_explicit_token(&token, Some("0"), Some(&map)),
                Ok(Some(SessionToken::new("0:1#99")))
            );
            assert_eq!(token.as_str(), original);
        }
        for original in ["0:1#99, 0 : 1#100", "2:1#7,0 : 1#99#1=90#1=80"] {
            assert_eq!(
                SessionContainer::try_scope_explicit_token(
                    &SessionToken::new(original),
                    Some("0"),
                    Some(&map),
                ),
                Err(ScopingError::UnsafeScoping),
            );
        }
        let map = topology(serde_json::json!([
            {"id":"2","minInclusive":"","maxExclusive":"FF","parents":["0"]}
        ]));
        assert_eq!(
            SessionContainer::try_scope_explicit_token(
                &SessionToken::new("0 : 100,2 : 1#99"),
                Some("2"),
                Some(&map),
            ),
            Err(ScopingError::UnsafeScoping),
        );
    }

    #[test]
    fn automatic_and_explicit_scoping_merge_all_parent_and_child_progress() {
        let map = topology(serde_json::json!([
            {"id":"2","minInclusive":"","maxExclusive":"FF","parents":["0","1"]}
        ]));
        for (original, expected) in [
            ("0:1#100#1=90,1:1#110#2=100", "2:1#110#1=90#2=100"),
            (
                "0:1#100#1=90,1:1#110#2=100,2:1#105#1=95",
                "2:1#110#1=95#2=100",
            ),
            ("0:100,1:200", "2:200"),
        ] {
            let token = SessionToken::new(original);
            assert_eq!(
                SessionContainer::try_scope_explicit_token(&token, Some("2"), Some(&map)),
                Ok(Some(SessionToken::new(expected)))
            );
            assert_eq!(token.as_str(), original);
            let cache = SessionContainer::new();
            let container = test_container("db", "coll", "rid");
            cache.set_session_token(&container, original);
            assert_eq!(
                cache
                    .try_resolve_session_token_for_gateway(&container, Some("2"), Some(&map))
                    .unwrap(),
                Some(SessionToken::new(expected)),
            );
        }
        let mixed = SessionToken::new("0:100,1:1#10#2=9");
        assert_eq!(
            SessionContainer::try_scope_explicit_token(&mixed, Some("2"), Some(&map)),
            Err(ScopingError::UnsafeScoping)
        );
        let cache = SessionContainer::new();
        let container = test_container("db", "coll", "rid");
        cache.set_session_token(&container, mixed.as_str());
        assert_eq!(
            cache.try_resolve_session_token_for_gateway(&container, Some("2"), Some(&map)),
            Err(ScopingError::UnsafeScoping),
        );
    }

    #[test]
    fn explicit_compound_scoping_preserves_split_parent_progress_for_either_child() {
        let map = topology(serde_json::json!([
            {"id":"2","minInclusive":"","maxExclusive":"40","parents":["0"]},
            {"id":"3","minInclusive":"40","maxExclusive":"80","parents":["0"]},
            {"id":"1","minInclusive":"80","maxExclusive":"FF"}
        ]));
        let token = SessionToken::new("0:1#100#1=90,1:1#200#2=150");
        for target in ["2", "3"] {
            assert_eq!(
                SessionContainer::try_scope_explicit_token(&token, Some(target), Some(&map)),
                Ok(Some(SessionToken::new(format!("{target}:1#100#1=90"))))
            );
        }
    }

    #[test]
    fn explicit_compound_scoping_declines_missing_or_untrusted_identity() {
        let map = topology(serde_json::json!([
            {"id":"0","minInclusive":"","maxExclusive":"80"},
            {"id":"1","minInclusive":"80","maxExclusive":"FF"}
        ]));
        let token = SessionToken::new("0:1#100,1:1#200");
        for (target, topology) in [
            (None, Some(&map)),
            (Some("0"), None),
            (Some("old"), Some(&map)),
        ] {
            assert_eq!(
                SessionContainer::try_scope_explicit_token(&token, target, topology),
                Err(ScopingError::UnsafeScoping)
            );
        }
        for original in [
            "0:1#100,0:1#200",
            "0:1#100#1=90#1=1,1:1#200",
            "0:1#100##1=90,1:1#200",
            "0:future-format,1:1#200",
            "0:1#100,0",
        ] {
            let token = SessionToken::new(original);
            assert_eq!(
                SessionContainer::try_scope_explicit_token(&token, Some("0"), Some(&map)),
                Err(ScopingError::UnsafeScoping)
            );
            assert_eq!(token.as_str(), original);
        }
        let unknown_lineage = topology(serde_json::json!([
            {"id":"2","minInclusive":"","maxExclusive":"80","parents":["1"]},
            {"id":"3","minInclusive":"80","maxExclusive":"FF","parents":["0"]}
        ]));
        let token = SessionToken::new("0:1#300,2:1#100");
        assert_eq!(
            SessionContainer::try_scope_explicit_token(&token, Some("2"), Some(&unknown_lineage),),
            Ok(Some(SessionToken::new("2:1#100")))
        );
        let offline = topology(serde_json::json!([
            {"id":"0","minInclusive":"","maxExclusive":"80","status":"offline"},
            {"id":"1","minInclusive":"80","maxExclusive":"FF"}
        ]));
        let token = SessionToken::new("0:1#100,1:1#200");
        assert_eq!(
            SessionContainer::try_scope_explicit_token(&token, Some("0"), Some(&offline)),
            Err(ScopingError::UnsafeScoping)
        );
    }

    #[test]
    fn gateway_explicit_scoping_ignores_invalid_unrelated_progress() {
        let map = topology(serde_json::json!([
            {"id":"0","minInclusive":"","maxExclusive":"20"},
            {"id":"1","minInclusive":"20","maxExclusive":"FF"}
        ]));
        for unrelated in [
            "2:1#7",
            "1:future-format",
            "1:1#10#1=9#1=8",
            "1:1#10,1:1#20",
            "garbage",
            ":1#7",
            "",
        ] {
            for original in [format!("{unrelated},0:1#99"), format!("0:1#99,{unrelated}")] {
                let token = SessionToken::new(original.clone());
                assert_eq!(
                    SessionContainer::try_scope_explicit_token(&token, Some("0"), Some(&map)),
                    Ok(Some(SessionToken::new("0:1#99"))),
                    "{original}"
                );
                assert_eq!(token.as_str(), original);
            }
        }
    }

    #[test]
    fn gateway_explicit_scoping_validates_and_merges_target_lineage_only() {
        let map = topology(serde_json::json!([
            {"id":"2","minInclusive":"","maxExclusive":"FF","parents":["0","1"]}
        ]));
        let token = SessionToken::new("unknown:bad,0:1#100#1=90,1:1#110#2=100,2:1#105#1=95");
        assert_eq!(
            SessionContainer::try_scope_explicit_token(&token, Some("2"), Some(&map)),
            Ok(Some(SessionToken::new("2:1#110#1=95#2=100")))
        );
        for original in [
            "unknown:bad,2:1#99,2:1#100",
            "unknown:bad,2:1#99#1=90#1=1",
            "unknown:bad,2:1#99,0:future-format",
            "unknown:bad,2:1#99,0:100",
            "unknown:bad,2:1#99,0:1#10,0:1#20",
            "unknown:bad,2:1#99,0",
            "unknown:bad,2:future-format,0:1#99",
        ] {
            assert_eq!(
                SessionContainer::try_scope_explicit_token(
                    &SessionToken::new(original),
                    Some("2"),
                    Some(&map),
                ),
                Err(ScopingError::UnsafeScoping),
                "{original}"
            );
        }
    }

    #[test]
    fn empty_container_returns_none() {
        let sc = SessionContainer::new();
        let c = test_container("db1", "c1", "rid1");
        assert!(sc.resolve_session_token(&c).is_none());
    }

    #[test]
    fn explicit_scoping_reports_progress_newer_than_topology() {
        let parent = topology(serde_json::json!([
            {"id":"0","minInclusive":"","maxExclusive":"80"},
            {"id":"1","minInclusive":"80","maxExclusive":"FF","status":"offline"}
        ]));
        let split = topology(serde_json::json!([
            {"id":"2","minInclusive":"","maxExclusive":"40","parents":["0"]},
            {"id":"3","minInclusive":"40","maxExclusive":"80","parents":["0"]},
            {"id":"1","minInclusive":"80","maxExclusive":"FF"}
        ]));
        for (original, map, target, lagging, highest) in [
            ("0:1#14#1=8,2:1#90#1=89", &parent, "0", true, Some(2)),
            ("0:1#14#1=8,x:1#90", &parent, "0", true, Some(0)),
            ("0:1#14#1=8,1:1#90", &parent, "0", false, Some(1)),
            ("0:1#14#1=8,malformed, :1#9", &parent, "0", false, Some(0)),
            ("0:1#14#1=8,2:1#90#1=89", &split, "2", false, Some(2)),
            ("0:1#14#1=8,x:1#90", &split, "2", true, Some(0)),
        ] {
            let scoped = SessionContainer::scope_explicit_token(
                &SessionToken::new(original),
                Some(target),
                Some(map),
            )
            .unwrap();
            assert!(scoped.token.is_some(), "{original}");
            assert_eq!(scoped.topology_lagging, lagging, "{original}");
            assert_eq!(scoped.progress_range_id, highest, "{original}");
        }
    }

    #[test]
    fn numeric_high_water_detects_lag_despite_known_offline_maximum() {
        let map = topology(serde_json::json!([
            {"id":"0","minInclusive":"","maxExclusive":"80"},
            {"id":"3","minInclusive":"80","maxExclusive":"FF","status":"offline","parents":["1"]}
        ]));
        assert_eq!(map.highest_non_offline_pk_range_id(), 0);
        assert!(map.range("2").is_none());
        assert!(!map.is_gone("2"));

        for (original, highest, lagging) in [
            ("0:1#14#1=8,2:1#90#1=89,3:1#100", 3, true),
            ("0:1#14#1=8,3:1#100,2:1#90#1=89", 3, true),
            ("0:1#14#1=8,1:1#90", 1, false),
            ("0:1#14#1=8,1:1#90,3:1#100", 3, false),
        ] {
            let sc = SessionContainer::new();
            let container = test_container("db1", "c1", "rid1");
            for segment in original.split(',') {
                sc.set_session_token(&container, segment);
            }
            for scoped in [
                SessionContainer::scope_explicit_token(
                    &SessionToken::new(original),
                    Some("0"),
                    Some(&map),
                ),
                sc.scope_cached_token(&container, Some("0"), Some(&map)),
            ] {
                let scoped = scoped.unwrap();
                assert_eq!(scoped.token, Some(SessionToken::new("0:1#14#1=8")));
                assert_eq!(scoped.progress_range_id, Some(highest));
                assert_eq!(scoped.topology_lagging, lagging, "{original}");
            }
        }
    }

    #[test]
    fn non_numeric_high_water_checks_known_and_gone_ids_and_resets_on_remap() {
        let map = topology(serde_json::json!([
            {"id":"0","minInclusive":"","maxExclusive":"80","parents":["retired"]},
            {"id":"known","minInclusive":"80","maxExclusive":"FF","status":"offline"}
        ]));
        for (id, lagging) in [("known", false), ("retired", false), ("unknown", true)] {
            let sc = SessionContainer::new();
            let container = test_container("db1", "c1", "rid1");
            let original = format!("0:1#14#1=8,{id}:1#90");
            sc.set_session_token(&container, &original);
            for scoped in [
                SessionContainer::scope_explicit_token(
                    &SessionToken::new(original),
                    Some("0"),
                    Some(&map),
                ),
                sc.scope_cached_token(&container, Some("0"), Some(&map)),
            ] {
                assert_eq!(scoped.unwrap().topology_lagging, lagging, "{id}");
            }

            let replacement = test_container("db1", "c1", "rid2");
            assert!(sc.remap_container(&container, &replacement));
            sc.set_session_token(&replacement, "0:1#5");
            assert!(
                !sc.scope_cached_token(&replacement, Some("0"), Some(&map))
                    .unwrap()
                    .topology_lagging
            );
        }
    }

    #[test]
    fn cached_scoping_tracks_captured_range_high_water() {
        let sc = SessionContainer::new();
        let original = test_container("db1", "c1", "rid1");
        let parent = topology(serde_json::json!([
            {"id":"0","minInclusive":"","maxExclusive":"FF"}
        ]));
        let split = topology(serde_json::json!([
            {"id":"2","minInclusive":"","maxExclusive":"80","parents":["0"]},
            {"id":"3","minInclusive":"80","maxExclusive":"FF","parents":["0"]}
        ]));
        sc.set_session_token(&original, "0:1#14#1=8");
        let scoped = sc.scope_cached_token(&original, Some("0"), Some(&parent));
        assert!(!scoped.unwrap().topology_lagging);
        sc.set_session_token(&original, "2:1#90#1=89");
        let scoped = sc
            .scope_cached_token(&original, Some("0"), Some(&parent))
            .unwrap();
        assert_eq!(
            scoped.token.as_ref().map(SessionToken::as_str),
            Some("0:1#14#1=8")
        );
        assert_eq!(scoped.progress_range_id, Some(2));
        assert!(scoped.topology_lagging);
        let scoped = sc
            .scope_cached_token(&original, Some("2"), Some(&split))
            .unwrap();
        assert_eq!(
            scoped.token.as_ref().map(SessionToken::as_str),
            Some("2:1#90#1=89")
        );
        assert!(!scoped.topology_lagging);

        // A remap drops the old high-water along with the old tokens.
        let replacement = test_container("db1", "c1", "rid2");
        assert!(sc.remap_container(&original, &replacement));
        sc.set_session_token(&replacement, "0:1#5");
        let scoped = sc
            .scope_cached_token(&replacement, Some("0"), Some(&parent))
            .unwrap();
        assert_eq!(scoped.progress_range_id, Some(0));
        assert!(!scoped.topology_lagging);
    }

    #[test]
    fn cached_progress_for_retired_parent_is_ambiguous_without_lineage() {
        let sc = SessionContainer::new();
        let c = test_container("db1", "c1", "rid1");
        let split = topology(serde_json::json!([
            {"id":"0","minInclusive":"","maxExclusive":"80"},
            {"id":"2","minInclusive":"80","maxExclusive":"C0","parents":["1"]},
            {"id":"3","minInclusive":"C0","maxExclusive":"FF","parents":["1"]}
        ]));
        sc.set_session_token(&c, "1:1#20");
        assert_eq!(
            sc.scope_cached_token(&c, Some("0"), Some(&split)),
            Err(ScopingError::UnknownProgress)
        );

        sc.set_session_token(&c, "x:1#30");
        assert_eq!(
            sc.scope_cached_token(&c, Some("0"), Some(&split)),
            Err(ScopingError::UnknownProgress)
        );
    }

    #[test]
    fn token_presence_preserves_rid_name_fallback_and_remapping() {
        let sc = SessionContainer::new();
        let original = test_container("db1", "c1", "rid1");
        let replacement = test_container("db1", "c1", "rid2");
        let unrelated = test_container("db1", "c2", "rid3");
        assert!(!sc.has_session_token(&original));
        sc.set_session_token(&original, "malformed");
        assert!(!sc.has_session_token(&original));

        sc.set_session_token(&original, "0:1#100#1=10,1:1#200#1=20");
        assert!(sc.has_session_token(&original));
        assert!(sc.has_session_token(&replacement));
        assert!(!sc.has_session_token(&unrelated));

        assert!(sc.remap_container(&original, &replacement));
        assert!(!sc.has_session_token(&original));
        assert!(!sc.has_session_token(&replacement));
        sc.set_session_token(&replacement, "2:1#300#1=30");
        assert!(sc.has_session_token(&replacement));
        assert!(sc.has_session_token(&original));
    }

    #[test]
    fn set_and_get_single_token() {
        let sc = SessionContainer::new();
        let c = test_container("db1", "c1", "rid1");
        sc.set_session_token(&c, "0:1#100#1=10");
        let token = sc.resolve_session_token(&c).unwrap();
        assert_eq!(token.as_str(), "0:1#100#1=10");
    }

    #[test]
    fn set_and_get_token_with_negative_region_lsn() {
        // Regression: a `-1` region LSN must not cause the token to be dropped
        // (previously parsed as u64, which silently stored nothing and broke
        // read-your-writes).
        let sc = SessionContainer::new();
        let c = test_container("db1", "c1", "rid1");
        sc.set_session_token(&c, "0:0#2#2=-1");
        let token = sc.resolve_session_token(&c).unwrap();
        assert_eq!(token.as_str(), "0:0#2#2=-1");
    }

    #[test]
    fn merge_updates_existing() {
        let sc = SessionContainer::new();
        let c = test_container("db1", "c1", "rid1");
        sc.set_session_token(&c, "0:1#100#1=10");
        sc.set_session_token(&c, "0:1#200#1=20");
        let token = sc.resolve_session_token(&c).unwrap();
        assert!(token.as_str().contains("200"));
    }

    #[test]
    fn compound_token_multiple_pk_ranges() {
        let sc = SessionContainer::new();
        let c = test_container("db1", "c1", "rid1");
        sc.set_session_token(&c, "0:1#100#1=10,1:1#200#1=20");
        let token = sc.resolve_session_token(&c).unwrap();
        let s = token.as_str();
        assert!(s.contains("0:") && s.contains("1:"));
    }

    #[test]
    fn resolves_specific_partition_key_range_token() {
        let sc = SessionContainer::new();
        let c = test_container("db1", "c1", "rid1");
        sc.set_session_token(&c, "0:1#100#1=10,1:1#200#1=20");

        let token = sc
            .resolve_session_token_for_partition_key_range(&c, "1", &[])
            .unwrap();

        assert_eq!(token.as_str(), "1:1#200#1=20");
    }

    #[test]
    fn resolves_child_partition_key_range_from_parent_tokens() {
        let sc = SessionContainer::new();
        let c = test_container("db1", "c1", "rid1");
        sc.set_session_token(&c, "parent_a:1#100#1=10,parent_b:1#200#1=20");

        let token = sc
            .resolve_session_token_for_partition_key_range(
                &c,
                "child",
                &["parent_a".to_owned(), "parent_b".to_owned()],
            )
            .unwrap();

        assert_eq!(token.as_str(), "child:1#200#1=20");
    }

    #[test]
    fn resolve_for_range_returns_only_that_range() {
        // The RNTBD/thin-client path rejects a multi-range composite on a
        // partition-scoped request, so a scoped resolve must return exactly one
        // `<pk_range_id>:<vector>` segment even when other ranges are cached.
        let sc = SessionContainer::new();
        let c = test_container("db1", "c1", "rid1");
        sc.set_session_token(&c, "0:0#2#2=-1,1:0#1#2=-1");

        assert_eq!(
            sc.resolve_session_token_for_range(&c, "0")
                .unwrap()
                .as_str(),
            "0:0#2#2=-1",
        );
        assert_eq!(
            sc.resolve_session_token_for_range(&c, "1")
                .unwrap()
                .as_str(),
            "1:0#1#2=-1",
        );
        // A range with no cached token yields nothing (request sent without one).
        assert!(sc.resolve_session_token_for_range(&c, "2").is_none());
    }

    #[test]
    fn resolve_for_range_uses_name_fallback() {
        let sc = SessionContainer::new();
        let c_actual = test_container("db1", "c1", "rid_actual");
        sc.set_session_token(&c_actual, "0:1#100#1=10");

        let c_lookup = test_container("db1", "c1", "rid_different");
        assert_eq!(
            sc.resolve_session_token_for_range(&c_lookup, "0")
                .unwrap()
                .as_str(),
            "0:1#100#1=10",
        );
    }

    #[test]
    fn name_based_resolution_fallback() {
        let sc = SessionContainer::new();
        // Set token with container having rid "rid_actual"
        let c_actual = test_container("db1", "c1", "rid_actual");
        sc.set_session_token(&c_actual, "0:1#100");

        // Resolve with a container having a different rid but same name
        // should fall back through name→RID index
        let c_lookup = test_container("db1", "c1", "rid_different");
        let token = sc.resolve_session_token(&c_lookup).unwrap();
        assert_eq!(token.as_str(), "0:1#100");
    }

    #[test]
    fn explicit_remap_clears_old_tokens_and_rejects_late_capture() {
        let sc = SessionContainer::new();
        let c_old = test_container("db1", "c1", "rid_old");
        sc.set_session_token(&c_old, "0:1#100#1=10");

        let c_new = test_container("db1", "c1", "rid_new");
        assert!(sc.remap_container(&c_old, &c_new));
        sc.set_session_token(&c_new, "0:1#50#1=5");
        sc.set_session_token(&c_old, "0:1#500#1=50");

        let old_token = sc.resolve_session_token(&c_old).unwrap();
        assert_eq!(old_token.as_str(), "0:1#50#1=5");
        assert!(sc.resolve_session_token(&c_new).is_some());

        let c_different_name = test_container("db1", "other", "rid_old");
        assert!(sc.resolve_session_token(&c_different_name).is_none());
    }

    #[test]
    fn stale_remap_cannot_replace_newer_mapping() {
        let sc = SessionContainer::new();
        let c1 = test_container("db1", "c1", "rid1");
        let c2 = test_container("db1", "c1", "rid2");
        let c3 = test_container("db1", "c1", "rid3");

        sc.set_session_token(&c1, "0:1#10");
        assert!(sc.remap_container(&c1, &c2));
        assert!(sc.remap_container(&c2, &c3));
        assert!(!sc.remap_container(&c1, &c2));
    }
}
