// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Internal representation of a Cosmos DB session token version vector.
//!
//! A session token on the wire looks like `<pkRangeId>:<version>#<globalLSN>#<region>=<lsn>#…`
//! (V2 vector format) or `<pkRangeId>:<lsn>` (V1 simple format).
//!
//! This module handles the portion **after** the colon — the token value itself.

use std::{collections::HashMap, fmt};

use azure_core::fmt::SafeDebug;

/// A parsed session-token version vector (the part after the `:`).
///
/// Layout: `<version>#<global_lsn>#<region_id>=<region_lsn>#…`
///
/// `version` is signed on the wire: `-1` is the standard value for a
/// partition with no assigned topology version.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
pub(crate) struct VectorSessionToken {
    /// Partition configuration number. Signed because the service emits `-1`
    /// for a partition with no assigned topology version — the shape returned
    /// by freshly-created ranges (e.g. immediately after a split). It must
    /// round-trip verbatim, since merged tokens are sent back on requests.
    version: i64,
    global_lsn: u64,
    /// Per-region progress. `None` marks a region with no local progress yet
    /// (the wire sentinel `-1`); `Some(lsn)` is a recorded region LSN. Because
    /// `Option<u64>` orders `None` below any `Some`, a no-progress region is
    /// naturally treated as behind in recency/merge comparisons.
    region_progress: HashMap<u64, Option<u64>>,
}

impl VectorSessionToken {
    /// Parses the version-vector portion of a session token string.
    ///
    /// Returns an error if the string is malformed.
    pub(crate) fn parse(s: &str) -> crate::error::Result<Self> {
        // Expected: version#globalLSN#region=lsn#region=lsn#...
        let mut parts = s.split('#');

        let version_str = parts.next().ok_or_else(|| {
            crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(
                    azure_core::http::StatusCode::BadRequest,
                ))
                .with_message("invalid session token: empty input")
                .build()
        })?;
        let version: i64 = version_str.parse().map_err(|_| {
            crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(
                    azure_core::http::StatusCode::BadRequest,
                ))
                .with_message(format!(
                    "invalid session token: bad version '{version_str}'"
                ))
                .build()
        })?;

        let global_str = parts.next().ok_or_else(|| {
            crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(
                    azure_core::http::StatusCode::BadRequest,
                ))
                .with_message(format!(
                    "invalid session token: missing global LSN in '{s}'"
                ))
                .build()
        })?;
        let global_lsn: u64 = global_str.parse().map_err(|_| {
            crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(
                    azure_core::http::StatusCode::BadRequest,
                ))
                .with_message(format!(
                    "invalid session token: bad global LSN '{global_str}'"
                ))
                .build()
        })?;

        let mut region_progress = HashMap::new();
        for segment in parts {
            if segment.is_empty() {
                continue;
            }
            let (region_str, lsn_str) = segment.split_once('=').ok_or_else(|| {
                crate::error::CosmosError::builder()
                    .with_status(crate::error::CosmosStatus::new(
                        azure_core::http::StatusCode::BadRequest,
                    ))
                    .with_message(format!(
                        "invalid session token: malformed region segment '{segment}'"
                    ))
                    .build()
            })?;
            let region_id: u64 = region_str.parse().map_err(|_| {
                crate::error::CosmosError::builder()
                    .with_status(crate::error::CosmosStatus::new(
                        azure_core::http::StatusCode::BadRequest,
                    ))
                    .with_message(format!(
                        "invalid session token: bad region id '{region_str}'"
                    ))
                    .build()
            })?;
            let lsn: i64 = lsn_str.parse().map_err(|_| {
                crate::error::CosmosError::builder()
                    .with_status(crate::error::CosmosStatus::new(
                        azure_core::http::StatusCode::BadRequest,
                    ))
                    .with_message(format!("invalid session token: bad region LSN '{lsn_str}'"))
                    .build()
            })?;
            // Region LSNs are signed on the wire: `-1` (and any negative) marks
            // a region with no local progress yet, modeled here as `None`.
            let lsn = if lsn < 0 { None } else { Some(lsn as u64) };
            region_progress.insert(region_id, lsn);
        }

        Ok(Self {
            version,
            global_lsn,
            region_progress,
        })
    }

    /// Returns the partition topology version.
    pub(crate) fn topology_version(&self) -> i64 {
        self.version
    }

    /// Returns the global logical sequence number.
    pub(crate) fn global_lsn(&self) -> u64 {
        self.global_lsn
    }

    /// Returns `true` if this token is at least as recent as `other`.
    ///
    /// A token with a higher version is always considered more recent (captures
    /// partition topology changes). For same-version tokens, compares
    /// `global_lsn` and per-region LSN values.
    ///
    /// Regions present in `other` but missing in `self` are treated as behind.
    pub(crate) fn is_as_recent_as(&self, other: &Self) -> bool {
        if self.version > other.version {
            return true;
        }
        if self.version < other.version {
            return false;
        }
        // Same version: compare LSNs
        if self.global_lsn < other.global_lsn {
            return false;
        }
        for (&region, &other_lsn) in &other.region_progress {
            match self.region_progress.get(&region) {
                Some(&self_lsn) if self_lsn >= other_lsn => {}
                _ => return false,
            }
        }
        true
    }

    /// Merges `other` into `self`, returning `true` if `self` was modified.
    ///
    /// # False-Progress Protection
    ///
    /// When versions differ (topology changed due to partition split/merge/failover),
    /// the higher-version token's `global_lsn` is used directly — **not** `max(a, b)`.
    /// Taking the max would create a "false progress" token combining a newer topology
    /// version with an older LSN that never existed in that topology.
    ///
    /// For region progress, only the higher-version's regions are kept. Regions
    /// present only in the lower-version token are dropped (they may no longer exist
    /// after the topology change). Regions present in both use `max(regionLSN)`.
    ///
    /// When versions are equal, `max(globalLSN)` and per-region `max(regionLSN)` are
    /// used, matching the behavior of all SDKs.
    ///
    /// This matches Java's `isSessionTokenFalseProgressMergeEnabled=true` (the default).
    pub(crate) fn merge(&mut self, other: &Self) -> bool {
        if self.version == other.version {
            // Same topology: take max of everything (standard merge)
            let mut changed = false;
            if other.global_lsn > self.global_lsn {
                self.global_lsn = other.global_lsn;
                changed = true;
            }
            for (&region, &other_lsn) in &other.region_progress {
                match self.region_progress.get_mut(&region) {
                    Some(entry) => {
                        if other_lsn > *entry {
                            *entry = other_lsn;
                            changed = true;
                        }
                    }
                    None => {
                        // A region present in `other` but not `self` is new
                        // progress information, even when its LSN is `None`
                        // (no-progress). Inserting it mutates the map, so the
                        // merge must report `changed = true` — otherwise callers
                        // that only persist on a `true` return would silently
                        // drop the newly-tracked region.
                        self.region_progress.insert(region, other_lsn);
                        changed = true;
                    }
                }
            }
            changed
        } else {
            // Different topology: higher-version wins for globalLSN and region set.
            let (higher, lower) = if other.version > self.version {
                (other, &*self)
            } else {
                (&*self, other)
            };

            // Build merged region map: iterate higher-version's regions,
            // take max with lower-version where both exist.
            let mut merged_regions = HashMap::with_capacity(higher.region_progress.len());
            for (&region, &higher_lsn) in &higher.region_progress {
                let merged_lsn = match lower.region_progress.get(&region) {
                    Some(&lower_lsn) => std::cmp::max(higher_lsn, lower_lsn),
                    None => higher_lsn,
                };
                merged_regions.insert(region, merged_lsn);
            }
            // Regions only in lower-version are intentionally dropped.

            let new_version = higher.version;
            let new_global_lsn = higher.global_lsn;

            let changed = self.version != new_version
                || self.global_lsn != new_global_lsn
                || self.region_progress != merged_regions;

            if changed {
                self.version = new_version;
                self.global_lsn = new_global_lsn;
                self.region_progress = merged_regions;
            }
            changed
        }
    }
}

impl fmt::Display for VectorSessionToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.version, self.global_lsn)?;
        // Sort region IDs for deterministic output
        let mut regions: Vec<_> = self.region_progress.iter().collect();
        regions.sort_by_key(|&(&k, _)| k);
        for (&region, &lsn) in &regions {
            // Round-trip a no-progress region back to the wire sentinel `-1`.
            match lsn {
                Some(v) => write!(f, "#{}={}", region, v)?,
                None => write!(f, "#{}=-1", region)?,
            }
        }
        Ok(())
    }
}

/// A parsed session token value, either V1 (simple LSN) or V2 (version vector).
///
/// V1 tokens are a bare integer LSN (e.g., `500`), used by older Cosmos DB
/// configurations. V2 tokens carry a version, global LSN, and per-region
/// progress (e.g., `1#100#1=20#2=5`).
///
/// Parsing tries V2 first; if that fails, falls back to V1.
#[derive(Clone, SafeDebug, PartialEq, Eq)]
pub(crate) enum SessionTokenValue {
    /// V1 simple token: a single LSN value.
    Simple(u64),
    /// V2 vector token: version + global LSN + per-region progress.
    Vector(VectorSessionToken),
}

impl SessionTokenValue {
    /// The capture parser tolerates malformed fields that can't establish routing or progress.
    pub(crate) fn parse_response(value: &str) -> Option<Self> {
        let parsed = Self::parse(value).ok()?;
        if parsed.global_lsn() > i64::MAX as u64 {
            return None;
        }
        if let Self::Vector(vector) = &parsed {
            let mut regions = value.split('#').skip(2);
            if vector.version < -1
                || regions.clone().count() != vector.region_progress.len()
                || regions.any(|field| field.contains("=-") && !field.ends_with("=-1"))
                || vector
                    .region_progress
                    .keys()
                    .any(|&id| id > i32::MAX as u64)
            {
                return None;
            }
        }
        Some(parsed)
    }

    /// Verifies a single response against a re-scoped caller barrier, independently of capture.
    pub(crate) fn response_satisfies(response: &str, required: &str) -> bool {
        let Some((target, required)) = required.split_once(':') else {
            return false;
        };
        let response = match response.split_once(':') {
            Some((range, value)) if range == target => value,
            Some(_) => return false,
            None => response,
        };
        match (Self::parse_response(response), Self::parse(required)) {
            (Some(Self::Simple(actual)), Ok(Self::Simple(required))) => actual >= required,
            (Some(Self::Vector(actual)), Ok(Self::Vector(required))) => {
                if actual.version == required.version {
                    return actual.region_progress.len() == required.region_progress.len()
                        && actual.is_as_recent_as(&required);
                }
                // Across versions only progress in regions common to both topologies is comparable.
                actual.version > required.version
                    && actual.region_progress.iter().all(|(region, lsn)| {
                        required
                            .region_progress
                            .get(region)
                            .is_none_or(|min| lsn >= min)
                    })
            }
            _ => false,
        }
    }

    /// Returns the global logical sequence number.
    pub(crate) fn global_lsn(&self) -> u64 {
        match self {
            Self::Simple(lsn) => *lsn,
            Self::Vector(v) => v.global_lsn(),
        }
    }

    /// Parses a session token value string, trying V2 (vector) first, then V1 (simple).
    pub(crate) fn parse(s: &str) -> crate::error::Result<Self> {
        if let Ok(vector) = VectorSessionToken::parse(s) {
            return Ok(Self::Vector(vector));
        }
        // V1 fallback: bare integer
        let lsn: u64 = s.parse().map_err(|_| {
            crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(
                    azure_core::http::StatusCode::BadRequest,
                ))
                .with_message(format!(
                    "invalid session token value: '{s}' is not a valid V2 vector or V1 integer"
                ))
                .build()
        })?;
        Ok(Self::Simple(lsn))
    }

    /// Merges `other` into `self`, returning `true` if `self` was modified.
    ///
    /// Merging across token types (V1 with V2) is not meaningful — the newer
    /// token type wins outright when types differ.
    pub(crate) fn merge(&mut self, other: &Self) -> bool {
        match (self as &Self, other) {
            (Self::Vector(_), Self::Vector(other_v)) => {
                if let Self::Vector(ref mut self_v) = self {
                    self_v.merge(other_v)
                } else {
                    unreachable!()
                }
            }
            (Self::Simple(self_lsn), Self::Simple(other_lsn)) => {
                if other_lsn > self_lsn {
                    *self = Self::Simple(*other_lsn);
                    true
                } else {
                    false
                }
            }
            // V2 supersedes V1
            (Self::Simple(_), Self::Vector(_)) => {
                *self = other.clone();
                true
            }
            // V2 stays; V1 is obsolete
            (Self::Vector(_), Self::Simple(_)) => false,
        }
    }

    /// Returns `true` if this token is at least as recent as `other`.
    #[allow(dead_code)] // Will be used by PKRange cache resolution
    pub(crate) fn is_as_recent_as(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Vector(a), Self::Vector(b)) => a.is_as_recent_as(b),
            (Self::Simple(a), Self::Simple(b)) => a >= b,
            // V2 is always more recent than V1
            (Self::Vector(_), Self::Simple(_)) => true,
            (Self::Simple(_), Self::Vector(_)) => false,
        }
    }
}

impl fmt::Display for SessionTokenValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Simple(lsn) => write!(f, "{lsn}"),
            Self::Vector(v) => v.fmt(f),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_barrier_compares_topologies_and_shared_regions() {
        let required = "2:1#26#1=20#2=-1";
        for (response, satisfied) in [
            ("1#26#1=20#2=-1", true),
            ("2:1#26#1=20#2=-1", true),
            ("3:1#26#1=20#2=-1", false),
            ("1#30#2=0#1=21", true),
            ("1#25#1=20#2=0", false),
            ("1#30#1=19#2=0", false),
            ("1#30#1=20", false),
            ("1#30#1=20#3=0", false),
            ("1#30#1=20#2=0#3=0", false),
            ("1#30#1=19#1=21#2=0", false),
            ("1#30#1=21#2=-2", false),
            ("1#30##1=20#2=0", false),
            ("0#90#1=30#2=0", false),
            ("2#1#1=20#3=0", true),
            ("2#99#1=19#3=0", false),
            ("2#1#3=0", true),
            ("2#1#3=-2", false),
            ("2#18446744073709551615", false),
            ("30", false),
        ] {
            assert_eq!(
                SessionTokenValue::response_satisfies(response, required),
                satisfied,
                "{response}"
            );
        }
        assert!(SessionTokenValue::response_satisfies("2:26", "2:26"));
        assert!(!SessionTokenValue::response_satisfies("25", "2:26"));
        assert!(!SessionTokenValue::response_satisfies(
            "18446744073709551615",
            "2:26"
        ));
        assert!(!SessionTokenValue::response_satisfies("1#30", "2:26"));
    }

    /// Helper to build a `VectorSessionToken` for assertions without parsing.
    /// Region LSNs are given as `i64` for terse literals; `-1` (and any
    /// negative) maps to the `None` no-progress marker.
    fn make_token(version: i64, global_lsn: u64, regions: &[(u64, i64)]) -> VectorSessionToken {
        VectorSessionToken {
            version,
            global_lsn,
            region_progress: regions
                .iter()
                .map(|&(region, lsn)| (region, if lsn < 0 { None } else { Some(lsn as u64) }))
                .collect(),
        }
    }

    #[test]
    fn parse_simple_token() {
        let t = VectorSessionToken::parse("1#100#1=20#2=5#3=30").unwrap();
        assert_eq!(t, make_token(1, 100, &[(1, 20), (2, 5), (3, 30)]));
    }

    // `-1` is the service's standard "no assigned topology version" marker and
    // is what freshly-created ranges return right after a split. Rejecting it
    // broke every cross-partition page merge on a post-split topology, because
    // `PageAggregator::absorb` only parses tokens once it has two to merge.
    #[test]
    fn parse_unset_version() {
        let t = VectorSessionToken::parse("-1#510").unwrap();
        assert_eq!(t, make_token(-1, 510, &[]));
        assert_eq!(t.global_lsn(), 510);
    }

    #[test]
    fn unset_version_round_trips_verbatim() {
        // Merged tokens go back on the wire, so `-1` must not be normalized.
        for raw in ["-1#510", "-1#51#1=20"] {
            assert_eq!(VectorSessionToken::parse(raw).unwrap().to_string(), raw);
        }
    }

    #[test]
    fn unset_version_merges_as_lower_than_assigned_version() {
        let mut unset = VectorSessionToken::parse("-1#510").unwrap();
        let assigned = VectorSessionToken::parse("2#400#1=7").unwrap();
        // Differing versions: the higher version wins outright, so the older
        // topology's larger global LSN must not leak through as false progress.
        assert!(unset.merge(&assigned));
        assert_eq!(unset, make_token(2, 400, &[(1, 7)]));
        assert!(assigned.is_as_recent_as(&VectorSessionToken::parse("-1#510").unwrap()));
    }

    #[test]
    fn compound_token_with_unset_versions_merges() {
        let merged = crate::models::SessionToken::new("0:-1#510")
            .merge(&crate::models::SessionToken::new("1:-1#42"))
            .unwrap();
        assert_eq!(merged.as_str(), "0:-1#510,1:-1#42");
    }

    #[test]
    fn parse_negative_region_lsn() {
        let t = VectorSessionToken::parse("0#3#12=-1").unwrap();
        assert_eq!(t, make_token(0, 3, &[(12, -1)]));
        assert_eq!(t.to_string(), "0#3#12=-1");
    }

    #[test]
    fn parse_no_regions() {
        let t = VectorSessionToken::parse("2#50").unwrap();
        assert_eq!(t, make_token(2, 50, &[]));
    }

    #[test]
    fn parse_invalid_no_hash() {
        assert!(VectorSessionToken::parse("nope").is_err());
    }

    #[test]
    fn parse_invalid_lsn() {
        assert!(VectorSessionToken::parse("1#abc").is_err());
    }

    #[test]
    fn parse_invalid_region_format() {
        assert!(VectorSessionToken::parse("1#100#bad").is_err());
    }

    #[test]
    fn parse_produces_expected_structure() {
        let t = VectorSessionToken::parse("1#100#1=20#2=5").unwrap();
        assert_eq!(t, make_token(1, 100, &[(1, 20), (2, 5)]));
    }

    #[test]
    fn display_formats_expected_string() {
        let t = make_token(1, 100, &[(1, 20)]);
        assert_eq!(t.to_string(), "1#100#1=20");
    }

    #[test]
    fn display_regions_sorted() {
        let t = make_token(1, 100, &[(3, 30), (1, 10), (2, 20)]);
        assert_eq!(t.to_string(), "1#100#1=10#2=20#3=30");
    }

    #[test]
    fn merge_takes_max_global_lsn() {
        let mut a = VectorSessionToken::parse("1#100#1=10").unwrap();
        let b = VectorSessionToken::parse("1#200#1=10").unwrap();
        assert!(a.merge(&b));
        assert_eq!(a, make_token(1, 200, &[(1, 10)]));
    }

    #[test]
    fn merge_takes_max_region_lsn() {
        let mut a = VectorSessionToken::parse("1#100#1=10#2=20").unwrap();
        let b = VectorSessionToken::parse("1#100#1=30#2=5").unwrap();
        assert!(a.merge(&b));
        assert_eq!(a, make_token(1, 100, &[(1, 30), (2, 20)]));
    }

    #[test]
    fn merge_union_regions() {
        let mut a = VectorSessionToken::parse("1#100#1=10").unwrap();
        let b = VectorSessionToken::parse("1#100#2=20").unwrap();
        assert!(a.merge(&b));
        assert_eq!(a, make_token(1, 100, &[(1, 10), (2, 20)]));
    }

    #[test]
    fn merge_none_region_stays_none_not_zero() {
        // A no-progress region (`None` / wire `-1`) merged into a token that
        // lacks it must stay `None`, not be bumped to `Some(0)` (the old i64
        // `or_insert(0)` floor over-stated progress as LSN 0).
        let mut a = VectorSessionToken::parse("1#100").unwrap();
        let b = VectorSessionToken::parse("1#100#7=-1").unwrap();
        // Adding a brand-new region (even a no-progress `None`) mutates the map,
        // so `merge` must report `true`.
        assert!(a.merge(&b));
        assert_eq!(a, make_token(1, 100, &[(7, -1)]));
        assert_eq!(a.to_string(), "1#100#7=-1");
    }

    #[test]
    fn merge_some_region_overrides_none() {
        // A recorded LSN (`Some`) is strictly more recent than no-progress
        // (`None`), so it wins the per-region max.
        let mut a = VectorSessionToken::parse("1#100#7=-1").unwrap();
        let b = VectorSessionToken::parse("1#100#7=5").unwrap();
        assert!(a.merge(&b));
        assert_eq!(a, make_token(1, 100, &[(7, 5)]));
    }

    #[test]
    fn merge_higher_version_wins() {
        let mut a = VectorSessionToken::parse("1#100").unwrap();
        let b = VectorSessionToken::parse("5#100").unwrap();
        assert!(a.merge(&b));
        assert_eq!(a, make_token(5, 100, &[]));
    }

    #[test]
    fn merge_cross_version_uses_higher_version_global_lsn() {
        // False-progress protection: when versions differ, use the
        // higher-version's globalLSN, not max(both).
        let mut a = VectorSessionToken::parse("1#500#1=100").unwrap();
        let b = VectorSessionToken::parse("2#200#1=50").unwrap();
        assert!(a.merge(&b));
        // Higher version (2) wins — its globalLSN=200 is used, not max(500,200).
        // Region 1 exists in both: max(100, 50) = 100.
        assert_eq!(a, make_token(2, 200, &[(1, 100)]));
    }

    #[test]
    fn merge_cross_version_drops_lower_version_only_regions() {
        // Region 2 only exists in the lower-version token — it should be dropped
        // because the topology changed and that region may no longer exist.
        let mut a = VectorSessionToken::parse("1#100#1=10#2=20").unwrap();
        let b = VectorSessionToken::parse("2#50#1=5").unwrap();
        assert!(a.merge(&b));
        // Version 2 wins. Region 1: max(10, 5) = 10. Region 2: dropped.
        assert_eq!(a, make_token(2, 50, &[(1, 10)]));
    }

    #[test]
    fn merge_cross_version_takes_max_of_shared_regions() {
        // When a region exists in both tokens, take max even across versions.
        let mut a = VectorSessionToken::parse("1#100#1=50#2=30").unwrap();
        let b = VectorSessionToken::parse("2#80#1=10#2=40").unwrap();
        assert!(a.merge(&b));
        // Version 2 wins for globalLSN. Region 1: max(50, 10). Region 2: max(30, 40).
        assert_eq!(a, make_token(2, 80, &[(1, 50), (2, 40)]));
    }

    #[test]
    fn merge_cross_version_higher_version_new_region() {
        // Higher-version has a region that lower-version doesn't — keep it.
        let mut a = VectorSessionToken::parse("1#100#1=10").unwrap();
        let b = VectorSessionToken::parse("2#80#1=5#3=25").unwrap();
        assert!(a.merge(&b));
        // Version 2 wins. Region 1: max(10, 5). Region 3: new from higher version.
        assert_eq!(a, make_token(2, 80, &[(1, 10), (3, 25)]));
    }

    #[test]
    fn is_as_recent_as_same() {
        let a = VectorSessionToken::parse("1#100#1=10#2=20").unwrap();
        assert!(a.is_as_recent_as(&a));
    }

    #[test]
    fn is_as_recent_as_higher() {
        let a = VectorSessionToken::parse("1#200#1=30#2=25").unwrap();
        let b = VectorSessionToken::parse("1#100#1=10#2=20").unwrap();
        assert!(a.is_as_recent_as(&b));
    }

    #[test]
    fn is_as_recent_as_lower() {
        let a = VectorSessionToken::parse("1#50#1=10").unwrap();
        let b = VectorSessionToken::parse("1#100#1=10").unwrap();
        assert!(!a.is_as_recent_as(&b));
    }

    #[test]
    fn is_as_recent_as_missing_region() {
        let a = VectorSessionToken::parse("1#100#1=10").unwrap();
        let b = VectorSessionToken::parse("1#100#1=10#2=20").unwrap();
        assert!(!a.is_as_recent_as(&b));
    }

    #[test]
    fn is_as_recent_as_higher_version() {
        // A higher version token is always more recent, even with lower LSNs
        let a = VectorSessionToken::parse("2#50#1=5").unwrap();
        let b = VectorSessionToken::parse("1#100#1=10").unwrap();
        assert!(a.is_as_recent_as(&b));
        assert!(!b.is_as_recent_as(&a));
    }

    // === SessionTokenValue tests ===

    #[test]
    fn parse_v2_token() {
        let t = SessionTokenValue::parse("1#100#1=10").unwrap();
        assert!(matches!(t, SessionTokenValue::Vector(_)));
    }

    #[test]
    fn parse_v1_simple_token() {
        let t = SessionTokenValue::parse("500").unwrap();
        assert!(matches!(t, SessionTokenValue::Simple(500)));
    }

    #[test]
    fn v1_display_formats_expected_string() {
        assert_eq!(SessionTokenValue::Simple(12345).to_string(), "12345");
    }

    #[test]
    fn parse_invalid_returns_err() {
        assert!(SessionTokenValue::parse("not_a_token").is_err());
        assert!(SessionTokenValue::parse("").is_err());
    }

    #[test]
    fn v1_merge_takes_max() {
        let mut a = SessionTokenValue::parse("100").unwrap();
        let b = SessionTokenValue::parse("200").unwrap();
        assert!(a.merge(&b));
        assert_eq!(a, SessionTokenValue::Simple(200));
    }

    #[test]
    fn v1_merge_no_change_when_lower() {
        let mut a = SessionTokenValue::parse("200").unwrap();
        let b = SessionTokenValue::parse("100").unwrap();
        assert!(!a.merge(&b));
        assert_eq!(a, SessionTokenValue::Simple(200));
    }

    #[test]
    fn v2_supersedes_v1_on_merge() {
        let mut a = SessionTokenValue::parse("500").unwrap();
        let b = SessionTokenValue::parse("1#100#1=10").unwrap();
        assert!(a.merge(&b));
        assert!(matches!(a, SessionTokenValue::Vector(_)));
    }

    #[test]
    fn v2_not_replaced_by_v1_on_merge() {
        let mut a = SessionTokenValue::parse("1#100#1=10").unwrap();
        let b = SessionTokenValue::parse("99999").unwrap();
        assert!(!a.merge(&b));
        assert!(matches!(a, SessionTokenValue::Vector(_)));
    }

    #[test]
    fn v1_is_as_recent_as() {
        let a = SessionTokenValue::parse("200").unwrap();
        let b = SessionTokenValue::parse("100").unwrap();
        assert!(a.is_as_recent_as(&b));
        assert!(!b.is_as_recent_as(&a));
    }

    #[test]
    fn v2_always_more_recent_than_v1() {
        let v2 = SessionTokenValue::parse("1#50#1=5").unwrap();
        let v1 = SessionTokenValue::parse("99999").unwrap();
        assert!(v2.is_as_recent_as(&v1));
        assert!(!v1.is_as_recent_as(&v2));
    }
}
