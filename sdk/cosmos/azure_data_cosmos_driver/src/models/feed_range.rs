// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Feed range type for the Cosmos DB driver.
//!
//! A [`FeedRange`] represents a contiguous range of the effective partition key (EPK) space.
//! It is used by the dataflow pipeline to target operations at one or more physical partitions.
//!
//! Feed ranges can also be serialized to base64-encoded JSON for cross-SDK storage and transport.

use azure_core::fmt::SafeDebug;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

use crate::models::{effective_partition_key::EffectivePartitionKey, ItemReference, PartitionKey};
use crate::models::{partition_key_range::PartitionKeyRange, PartitionKeyDefinition};

/// A contiguous range of the effective partition key space.
///
/// Defined by `[min_inclusive, max_exclusive)` EPK boundaries. A `FeedRange` may
/// map to one or several physical partitions depending on the current partition
/// topology.
///
/// Use [`FeedRange::full()`] for the entire key space (`""..FF`).
///
/// Serializing or converting a logical-partition range to a string retains only its
/// effective bounds. Parsing or deserializing it does not restore the
/// partition-key identity or logical routing semantics. Do not persist a
/// single-partition feed range to recreate logical scope later; preserve the
/// partition key and recreate the scope or range with the current container
/// definition. To resume an existing feed or query, use that operation's
/// continuation token and follow its documented scope requirements. A
/// serialized range is not a replacement for a continuation token.
#[derive(Clone, SafeDebug, PartialEq, Eq, Hash)]
#[safe(true)]
pub struct FeedRange(FeedRangeRepr);

#[derive(Clone, SafeDebug, PartialEq, Eq, Hash)]
#[safe(true)]
enum FeedRangeRepr {
    /// The range represents a logical partition key prefix.
    ///
    /// If the number of keys in [`FeedRangeRepr::LogicalPartition::partition_key`]
    /// is less than the number of levels in the container's partition key definition,
    /// the feed range represents all logical partitions that share that prefix
    /// (i.e. `min_inclusive < max_exclusive`).
    /// Otherwise, if the number of keys matches the number of levels, the feed
    /// range represents exactly one logical partition (i.e.
    /// `min_inclusive == max_exclusive`).
    ///
    /// This variant exists to preserve the logical partition key semantics for
    /// feed ranges that target a single logical partition or prefix, which is
    /// important for certain operations (e.g. session-token merging treats both
    /// shapes conservatively).
    LogicalPartition {
        partition_key: PartitionKey,
        min_inclusive: EffectivePartitionKey,
        max_exclusive: EffectivePartitionKey,
    },

    /// The range is defined by explicit EPK bounds.
    Range {
        min_inclusive: EffectivePartitionKey,
        max_exclusive: EffectivePartitionKey,
    },
}

#[derive(Serialize, Deserialize)]
struct FeedRangeJson {
    #[serde(rename = "Range")]
    range: RangeJson,
}

#[derive(Serialize, Deserialize)]
struct RangeJson {
    min: String,
    max: String,
    #[serde(rename = "isMinInclusive")]
    is_min_inclusive: bool,
    #[serde(rename = "isMaxInclusive")]
    is_max_inclusive: bool,
}

impl FeedRange {
    /// Creates a feed range from explicit EPK bounds.
    pub fn new(
        min_inclusive: EffectivePartitionKey,
        max_exclusive: EffectivePartitionKey,
    ) -> crate::error::Result<Self> {
        if min_inclusive > max_exclusive {
            return Err(crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(
                    azure_core::http::StatusCode::BadRequest,
                ))
                .with_message(
                    "feed range min_inclusive must be less than or equal to max_exclusive",
                )
                .build());
        }

        Ok(Self(FeedRangeRepr::Range {
            min_inclusive,
            max_exclusive,
        }))
    }

    /// Creates a feed range covering the entire partition key space (`""..FF`).
    pub fn full() -> Self {
        Self(FeedRangeRepr::Range {
            min_inclusive: EffectivePartitionKey::MIN.clone(),
            max_exclusive: EffectivePartitionKey::MAX.clone(),
        })
    }

    /// Creates a feed range for the logical partition key of the given item.
    pub(crate) fn for_item(item: &ItemReference) -> Self {
        Self::for_partition(
            item.partition_key().clone(),
            item.container().partition_key_definition(),
        )
    }

    /// Creates a feed range for the given logical partition key or prefix.
    ///
    /// Because the version of the partition hashing scheme must be known to compute the effective partition key,
    /// the caller must provide a reference to the partition key definition.
    ///
    /// For full keys (component count == path count) and non-MultiHash containers
    /// this yields a point range (`min == max`); for partial HPK keys (component
    /// count < path count on a MultiHash container) it yields a real prefix range
    /// (`min < max`) so the thin-client proxy can scope the per-pkrange request
    /// down to just the prefix subrange instead of returning every row in the
    /// pkrange.
    ///
    /// The partition-key identity is retained only in this in-memory logical
    /// range. Serialization/stringification keeps the effective bounds, but
    /// parsing/deserialization cannot restore the identity or its logical
    /// routing semantics. Preserve the partition key and use the current
    /// container definition to recreate this range when needed. Use the
    /// operation's continuation token to resume an existing feed or query.
    pub fn for_partition(partition_key: PartitionKey, definition: &PartitionKeyDefinition) -> Self {
        // `compute_range` returns the right shape for both full and partial keys.
        // Fall back to a point range built from `compute` if the inputs are
        // malformed (e.g. empty values) — preserves prior behavior for that
        // edge case rather than panicking.
        let (min_inclusive, max_exclusive) =
            match EffectivePartitionKey::compute_range(partition_key.values(), definition) {
                Ok(range) => (range.start, range.end),
                Err(_) => {
                    let epk = EffectivePartitionKey::compute(
                        partition_key.values(),
                        definition.kind,
                        definition.version,
                    );
                    (epk.clone(), epk)
                }
            };
        Self(FeedRangeRepr::LogicalPartition {
            partition_key,
            min_inclusive,
            max_exclusive,
        })
    }

    /// Returns the logical partition key if this feed range represents a single logical partition or prefix.
    ///
    /// It is the caller's responsibility to determine whether the returned partition key represents a full logical partition (i.e. has values for all levels of the hierarchy)
    /// or a prefix that covers multiple logical partitions (i.e. has values for only a subset of the levels).
    pub(crate) fn partition_key(&self) -> Option<&PartitionKey> {
        match &self.0 {
            FeedRangeRepr::LogicalPartition { partition_key, .. } => Some(partition_key),
            FeedRangeRepr::Range { .. } => None,
        }
    }

    /// Returns `true` if this feed range represents a single logical partition (or
    /// a hierarchical-partition-key prefix), as opposed to an explicit `[min, max)`
    /// EPK range.
    ///
    /// Logical-partition feed ranges have implicit single-partition targeting semantics
    /// that are lost when combined with arbitrary EPK ranges, so callers that wish to
    /// merge feed ranges (for example, session-token coalescing) typically exclude this
    /// variant before doing so.
    pub fn is_logical_partition(&self) -> bool {
        matches!(self.0, FeedRangeRepr::LogicalPartition { .. })
    }

    /// Returns the inclusive lower bound of this range.
    pub fn min_inclusive(&self) -> &EffectivePartitionKey {
        match &self.0 {
            FeedRangeRepr::LogicalPartition { min_inclusive, .. } => min_inclusive,
            FeedRangeRepr::Range { min_inclusive, .. } => min_inclusive,
        }
    }

    /// Returns the exclusive upper bound of this range.
    ///
    /// NOTE: The [`min_inclusive`](FeedRange::min_inclusive) value overrides this limit. Thus, a range with
    /// `min_inclusive == max_exclusive` is valid and represents exactly one EPK value, not an empty range.
    pub fn max_exclusive(&self) -> &EffectivePartitionKey {
        match &self.0 {
            FeedRangeRepr::LogicalPartition { max_exclusive, .. } => max_exclusive,
            FeedRangeRepr::Range { max_exclusive, .. } => max_exclusive,
        }
    }

    /// Returns `true` if this feed range is entirely contained within `other`.
    ///
    /// A point range (`min_inclusive == max_exclusive`) is contained in an interval
    /// when `min_inclusive <= point < max_exclusive`, and in a point only when equal.
    pub fn is_subset_of(&self, other: &FeedRange) -> bool {
        match (self.is_point(), other.is_point()) {
            (true, _) => other.contains_epk(self.min_inclusive()),
            (false, true) => false,
            (false, false) => {
                other.min_inclusive() <= self.min_inclusive()
                    && other.max_exclusive() >= self.max_exclusive()
            }
        }
    }

    /// Returns `true` if this feed range and `other` share any portion of the EPK space.
    ///
    /// Two intervals overlap when one starts before the other ends and vice versa.
    /// A point range overlaps another range when that range contains the point.
    pub fn overlaps(&self, other: &FeedRange) -> bool {
        match (self.is_point(), other.is_point()) {
            (true, _) => other.contains_epk(self.min_inclusive()),
            (false, true) => self.contains_epk(other.min_inclusive()),
            (false, false) => {
                self.min_inclusive() < other.max_exclusive()
                    && other.min_inclusive() < self.max_exclusive()
            }
        }
    }

    fn is_point(&self) -> bool {
        self.min_inclusive() == self.max_exclusive()
    }

    fn contains_epk(&self, epk: &EffectivePartitionKey) -> bool {
        if self.is_point() {
            self.min_inclusive() == epk
        } else {
            self.min_inclusive() <= epk && epk < self.max_exclusive()
        }
    }

    fn to_json(&self) -> FeedRangeJson {
        FeedRangeJson {
            range: RangeJson {
                min: self.min_inclusive().to_hex().to_owned(),
                max: self.max_exclusive().to_hex().to_owned(),
                is_min_inclusive: true,
                is_max_inclusive: false,
            },
        }
    }

    fn from_json(json: FeedRangeJson) -> crate::error::Result<Self> {
        if !json.range.is_min_inclusive || json.range.is_max_inclusive {
            return Err(crate::error::CosmosError::builder().with_status(crate::error::CosmosStatus::new(azure_core::http::StatusCode::BadRequest)).with_message("feed range must have [min, max) semantics (isMinInclusive=true, isMaxInclusive=false)").build());
        }

        let min = EffectivePartitionKey::try_from(json.range.min)?;
        let max = EffectivePartitionKey::try_from(json.range.max)?;

        if min > max {
            return Err(crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(
                    azure_core::http::StatusCode::BadRequest,
                ))
                .with_message("feed range min must be less than or equal to max")
                .build());
        }

        Ok(Self(FeedRangeRepr::Range {
            min_inclusive: min,
            max_exclusive: max,
        }))
    }
}

/// Computes explicit EPK bounds for a partition key without retaining its logical identity.
///
/// A complete key yields a point; a MultiHash prefix covers all keys with that prefix.
/// Unlike [`FeedRange::for_partition`], the result is an explicit range with no
/// logical-partition semantics.
///
/// # Errors
///
/// Returns an error if the key is empty, exceeds the number of paths, or is a prefix
/// for a non-MultiHash definition.
pub fn partition_key_bounds(
    partition_key: &PartitionKey,
    definition: &PartitionKeyDefinition,
) -> crate::error::Result<FeedRange> {
    let bounds = EffectivePartitionKey::compute_range(partition_key.values(), definition)?;
    FeedRange::new(bounds.start, bounds.end)
}

impl TryFrom<&PartitionKeyRange> for FeedRange {
    type Error = crate::error::CosmosError;

    /// Creates a `FeedRange` from a driver `PartitionKeyRange`.
    ///
    /// Partition key ranges from the service always use `[min, max)` semantics
    /// (min inclusive, max exclusive). Returns an error if the range is inverted.
    fn try_from(pkr: &PartitionKeyRange) -> Result<Self, Self::Error> {
        if pkr.min_inclusive > pkr.max_exclusive {
            return Err(crate::error::CosmosError::builder()
                .with_status(crate::error::CosmosStatus::new(
                    azure_core::http::StatusCode::BadRequest,
                ))
                .with_message("partition key range min_inclusive must be <= max_exclusive")
                .build());
        }

        Ok(Self(FeedRangeRepr::Range {
            min_inclusive: pkr.min_inclusive.clone(),
            max_exclusive: pkr.max_exclusive.clone(),
        }))
    }
}

impl fmt::Display for FeedRange {
    /// Formats this feed range as a base64-encoded JSON string.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let json_str = serde_json::to_string(&self.to_json()).map_err(|_| fmt::Error)?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(json_str.as_bytes());
        f.write_str(&encoded)
    }
}

impl FromStr for FeedRange {
    type Err = crate::error::CosmosError;

    /// Parses a feed range from a base64-encoded JSON string.
    ///
    /// # Errors
    ///
    /// Returns an error if the base64 or JSON is invalid, either bound is not
    /// even-length hexadecimal, or the range lacks ordered `[min, max)` bounds.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let decoded_bytes = base64::engine::general_purpose::STANDARD
            .decode(s)
            .map_err(|e| {
                crate::error::CosmosError::builder()
                    .with_status(crate::error::CosmosStatus::new(
                        azure_core::http::StatusCode::BadRequest,
                    ))
                    .with_message("feed range is not valid base64")
                    .with_source(e)
                    .build()
            })?;

        let json: FeedRangeJson = serde_json::from_slice(&decoded_bytes).map_err(|e| {
            crate::error::CosmosError::builder()
                .with_status(crate::error::status_codes::SERIALIZATION_RESPONSE_BODY_INVALID)
                .with_message("feed range JSON is invalid")
                .with_source(e)
                .build()
        })?;

        Self::from_json(json)
    }
}

impl Serialize for FeedRange {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.to_json().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FeedRange {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let json = FeedRangeJson::deserialize(deserializer)?;
        Self::from_json(json).map_err(|e| serde::de::Error::custom(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_bounds_reject_non_multihash_prefix() {
        let definition = PartitionKeyDefinition::from(("/tenant", "/user"))
            .with_kind(crate::models::PartitionKeyKind::Hash);
        let error = partition_key_bounds(&"tenant".into(), &definition).unwrap_err();
        assert_eq!(
            error.status(),
            crate::error::status_codes::CLIENT_NON_MULTIHASH_PARTITION_KEY_ARITY_MISMATCH
        );
    }

    #[test]
    fn full_range() {
        let full = FeedRange::full();
        assert_eq!(full.min_inclusive().to_hex(), "");
        assert_eq!(full.max_exclusive().to_hex(), "FF");
    }

    #[test]
    fn is_subset_of_full() -> crate::error::Result<()> {
        let full = FeedRange::full();
        let sub = FeedRange::new(
            EffectivePartitionKey::try_from("00")?,
            EffectivePartitionKey::try_from("80")?,
        )?;
        assert!(sub.is_subset_of(&full));
        assert!(!full.is_subset_of(&sub));
        Ok(())
    }

    #[test]
    fn is_subset_of_self() -> crate::error::Result<()> {
        let range = FeedRange::new(
            EffectivePartitionKey::try_from("20")?,
            EffectivePartitionKey::try_from("80")?,
        )?;
        assert!(range.is_subset_of(&range));
        Ok(())
    }

    #[test]
    fn overlaps_basic() -> crate::error::Result<()> {
        let a = FeedRange::new(
            EffectivePartitionKey::try_from("00")?,
            EffectivePartitionKey::try_from("50")?,
        )?;
        let b = FeedRange::new(
            EffectivePartitionKey::try_from("30")?,
            EffectivePartitionKey::try_from("80")?,
        )?;
        assert!(a.overlaps(&b));
        assert!(b.overlaps(&a));
        Ok(())
    }

    #[test]
    fn overlaps_adjacent_no_overlap() -> crate::error::Result<()> {
        let a = FeedRange::new(
            EffectivePartitionKey::try_from("00")?,
            EffectivePartitionKey::try_from("50")?,
        )?;
        let b = FeedRange::new(
            EffectivePartitionKey::try_from("50")?,
            EffectivePartitionKey::try_from("FF")?,
        )?;
        assert!(!a.overlaps(&b));
        assert!(!b.overlaps(&a));
        Ok(())
    }

    #[test]
    fn overlaps_disjoint() -> crate::error::Result<()> {
        let a = FeedRange::new(
            EffectivePartitionKey::try_from("00")?,
            EffectivePartitionKey::try_from("30")?,
        )?;
        let b = FeedRange::new(
            EffectivePartitionKey::try_from("50")?,
            EffectivePartitionKey::try_from("FF")?,
        )?;
        assert!(!a.overlaps(&b));
        assert!(!b.overlaps(&a));
        Ok(())
    }

    #[test]
    fn point_ranges_use_half_open_containment() -> crate::error::Result<()> {
        let range = |min: &str, max: &str| -> crate::error::Result<FeedRange> {
            FeedRange::new(
                EffectivePartitionKey::try_from(min)?,
                EffectivePartitionKey::try_from(max)?,
            )
        };
        for (a, b, subset, overlap) in [
            (range("10", "10")?, range("10", "10")?, true, true),
            (range("10", "10")?, range("20", "20")?, false, false),
            (range("10", "10")?, range("10", "20")?, true, true),
            (range("20", "20")?, range("10", "20")?, false, false),
            (range("10", "20")?, range("10", "10")?, false, true),
            (range("10", "20")?, range("20", "20")?, false, false),
        ] {
            assert_eq!(a.is_subset_of(&b), subset, "{a:?} subset of {b:?}");
            assert_eq!(a.overlaps(&b), overlap, "{a:?} overlaps {b:?}");
        }
        Ok(())
    }

    #[test]
    fn display_round_trip() -> crate::error::Result<()> {
        let range = FeedRange::new(
            EffectivePartitionKey::try_from("3FFFFFFFFFFF")?,
            EffectivePartitionKey::try_from("7FFFFFFFFFFF")?,
        )?;

        let serialized = range.to_string();
        let parsed: FeedRange = serialized.parse()?;

        assert_eq!(parsed, range);
        Ok(())
    }

    #[test]
    fn serde_json_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let range = FeedRange::new(
            EffectivePartitionKey::try_from("")?,
            EffectivePartitionKey::try_from("FF")?,
        )?;

        let json = serde_json::to_string(&range)?;
        let parsed: FeedRange = serde_json::from_str(&json)?;

        assert_eq!(parsed, range);
        Ok(())
    }

    #[test]
    fn try_from_partition_key_range() -> crate::error::Result<()> {
        let pkr = PartitionKeyRange::new(
            "0".to_string(),
            EffectivePartitionKey::try_from("")?,
            EffectivePartitionKey::try_from("FF")?,
        );
        let feed_range = FeedRange::try_from(&pkr)?;

        assert_eq!(feed_range.min_inclusive().to_hex(), "");
        assert_eq!(feed_range.max_exclusive().to_hex(), "FF");
        Ok(())
    }

    #[test]
    fn from_str_invalid_base64() {
        assert!("not-valid-base64!!!".parse::<FeedRange>().is_err());
    }

    #[test]
    fn from_str_invalid_json() {
        let encoded = base64::engine::general_purpose::STANDARD.encode(b"not json");
        assert!(encoded.parse::<FeedRange>().is_err());
    }

    #[test]
    fn from_str_rejects_max_inclusive() {
        let json = r#"{"Range":{"min":"","max":"FF","isMinInclusive":true,"isMaxInclusive":true}}"#;
        let encoded = base64::engine::general_purpose::STANDARD.encode(json.as_bytes());
        assert!(encoded.parse::<FeedRange>().is_err());
    }

    #[test]
    fn serde_rejects_min_not_inclusive() {
        let json =
            r#"{"Range":{"min":"","max":"FF","isMinInclusive":false,"isMaxInclusive":false}}"#;
        assert!(serde_json::from_str::<FeedRange>(json).is_err());
    }

    #[test]
    fn from_str_rejects_inverted_range() {
        let json =
            r#"{"Range":{"min":"FF","max":"","isMinInclusive":true,"isMaxInclusive":false}}"#;
        let encoded = base64::engine::general_purpose::STANDARD.encode(json.as_bytes());
        assert!(encoded.parse::<FeedRange>().is_err());
    }

    #[test]
    fn serde_rejects_inverted_range() {
        let json =
            r#"{"Range":{"min":"FF","max":"","isMinInclusive":true,"isMaxInclusive":false}}"#;
        assert!(serde_json::from_str::<FeedRange>(json).is_err());
    }

    #[test]
    fn json_and_base64_reject_malformed_epk_bounds() {
        for malformed in [
            "4", "408", "GG", "40G0", "4080GG", "4080x", "é", "4080é", "😀", "８０",
        ] {
            for (min, max) in [(malformed, "FF"), ("", malformed)] {
                let json = serde_json::json!({
                    "Range": {
                        "min": min,
                        "max": max,
                        "isMinInclusive": true,
                        "isMaxInclusive": false
                    }
                })
                .to_string();
                assert!(serde_json::from_str::<FeedRange>(&json).is_err());
                let encoded = base64::engine::general_purpose::STANDARD.encode(json.as_bytes());
                assert!(encoded.parse::<FeedRange>().is_err());
            }
        }
    }

    #[test]
    fn json_and_base64_preserve_epk_padding() -> Result<(), Box<dyn std::error::Error>> {
        let json = r#"{"Range":{"min":"3a0000","max":"3a00ff","isMinInclusive":true,"isMaxInclusive":false}}"#;
        let range: FeedRange = serde_json::from_str(json)?;
        assert_eq!(range.min_inclusive().to_hex(), "3A0000");
        assert_eq!(range.max_exclusive().to_hex(), "3A00FF");
        assert_eq!(
            range.min_inclusive(),
            &EffectivePartitionKey::try_from("3A")?
        );
        let parsed: FeedRange = range.to_string().parse()?;
        assert_eq!(parsed.min_inclusive().to_hex(), "3A0000");
        assert_eq!(parsed.max_exclusive().to_hex(), "3A00FF");
        Ok(())
    }
}
