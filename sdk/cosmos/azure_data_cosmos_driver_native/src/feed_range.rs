// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//! Caller-constructible EPK bounds and completion-owned discovery results.

use azure_data_cosmos_driver::models::{
    effective_partition_key::EffectivePartitionKey, FeedRange as DriverFeedRange,
};

use crate::{
    bytes::{into_cosmos_bytes, CosmosBytes},
    container_ref::ContainerRefHandle,
    error::{CosmosErrorCode, CosmosStatusCode},
    partition_key::PartitionKeyHandle,
    string::{required_text, CosmosStringView},
};

/// Borrowed effective partition-key bounds (`cosmos_feed_range_t`).
///
/// Callers may construct and copy this value. Bounds are counted, even-length
/// hexadecimal text; the empty minimum is a non-NULL view with length zero.
/// Equal bounds denote a point; otherwise the interval is `[min, max)`.
/// Comparisons ignore hexadecimal case and trailing zero bytes.
///
/// This value carries no logical partition-key identity. For logical targeting,
/// supply the original partition key separately in the operation request.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CosmosFeedRange {
    /// Inclusive minimum. Input bytes must remain readable until submit returns.
    pub min_inclusive: CosmosStringView,
    /// Exclusive maximum, or the same EPK as the minimum for a point.
    pub max_exclusive: CosmosStringView,
}

impl CosmosFeedRange {
    /// Copies and validates borrowed bounds without assigning logical identity.
    ///
    /// # Safety
    /// Both views must be readable for this call.
    pub(crate) unsafe fn to_driver(self) -> Result<DriverFeedRange, CosmosErrorCode> {
        let invalid = CosmosErrorCode::CosmosErrorCodeInvalidOptionValue;
        // SAFETY: the caller keeps both counted inputs readable.
        let min = unsafe { required_text(self.min_inclusive, invalid)? };
        // SAFETY: same input allocation contract.
        let max = unsafe { required_text(self.max_exclusive, invalid)? };
        let min = EffectivePartitionKey::try_from(min).map_err(|_| invalid)?;
        let max = EffectivePartitionKey::try_from(max).map_err(|_| invalid)?;
        DriverFeedRange::new(min, max).map_err(|_| invalid)
    }
}

/// Borrowed discovery result owned by its completion.
///
/// The array and its bounds are read-only and valid until
/// [`cosmos_completion_queue_free_completions`](crate::completion::cosmos_completion_queue_free_completions)
/// frees that completion. Copy bound bytes before freeing; never free this list.
#[repr(C)]
pub struct CosmosFeedRangeList {
    /// Contiguous entries, or NULL when `count` is zero.
    pub ranges: *const CosmosFeedRange,
    /// Number of entries addressable from `ranges`.
    pub count: usize,
}

struct RangeText {
    min: String,
    max: String,
}

impl RangeText {
    fn new(range: &DriverFeedRange) -> Self {
        Self {
            min: range.min_inclusive().to_hex().to_owned(),
            max: range.max_exclusive().to_hex().to_owned(),
        }
    }

    fn view(&self) -> CosmosFeedRange {
        CosmosFeedRange {
            min_inclusive: CosmosStringView {
                data: self.min.as_ptr(),
                len: self.min.len(),
            },
            max_exclusive: CosmosStringView {
                data: self.max.as_ptr(),
                len: self.max.len(),
            },
        }
    }
}

pub(crate) struct OwnedFeedRangeList {
    view: CosmosFeedRangeList,
    _entries: Box<[CosmosFeedRange]>,
    _text: Vec<RangeText>,
}

// SAFETY: pointers reference this owner's heap allocations, read-only after construction.
unsafe impl Send for OwnedFeedRangeList {}
unsafe impl Sync for OwnedFeedRangeList {}

impl OwnedFeedRangeList {
    pub(crate) fn new(ranges: Vec<DriverFeedRange>) -> Self {
        let text = ranges.iter().map(RangeText::new).collect::<Vec<_>>();
        let entries = text.iter().map(RangeText::view).collect::<Box<[_]>>();
        Self {
            view: CosmosFeedRangeList {
                ranges: if entries.is_empty() {
                    std::ptr::null()
                } else {
                    entries.as_ptr()
                },
                count: entries.len(),
            },
            _entries: entries,
            _text: text,
        }
    }

    pub(crate) fn view(&self) -> &CosmosFeedRangeList {
        &self.view
    }
}

/// Computed bounds and their library-allocated backing buffer.
///
/// `range` borrows from `storage`, which contains `min\0max\0` in uppercase
/// hexadecimal. View lengths exclude terminators and preserve trailing zero bytes.
/// Copy the bytes before freeing, or keep storage until the submit call returns.
/// Free `storage` exactly once with [`cosmos_bytes_free`](crate::bytes::cosmos_bytes_free);
/// do not free either bound separately. Copying this struct does not duplicate ownership.
#[repr(C)]
pub struct CosmosFeedRangeOwned {
    /// Borrowed bounds; no logical partition-key identity is encoded.
    pub range: CosmosFeedRange,
    /// Owns the bytes referenced by `range`.
    pub storage: CosmosBytes,
}

impl Default for CosmosFeedRangeOwned {
    fn default() -> Self {
        Self {
            range: CosmosFeedRange::default(),
            storage: CosmosBytes::empty(),
        }
    }
}

impl CosmosFeedRangeOwned {
    fn new(range: &DriverFeedRange) -> Self {
        let text = RangeText::new(range);
        let min_len = text.min.len();
        let max_len = text.max.len();
        let mut bytes = text.min.into_bytes();
        bytes.push(0);
        bytes.extend_from_slice(text.max.as_bytes());
        bytes.push(0);
        let storage = into_cosmos_bytes(bytes);
        Self {
            range: CosmosFeedRange {
                min_inclusive: CosmosStringView {
                    data: storage.ptr,
                    len: min_len,
                },
                max_exclusive: CosmosStringView {
                    // SAFETY: the buffer contains both bounds and their terminators.
                    data: unsafe { storage.ptr.add(min_len + 1) },
                    len: max_len,
                },
            },
            storage,
        }
    }
}

/// Computes EPK bounds using the container's partition-key definition.
///
/// `out` must be writable and must not own an unfreed buffer. Success transfers
/// its `storage` to the caller; failure clears the output. NULL pointers fail.
/// The key must match the container's path count or be a nonempty MultiHash prefix.
/// Preserve the original partition key for logical query/change-feed targeting;
/// the returned bounds alone do not retain that identity.
#[no_mangle]
pub extern "C" fn cosmos_feed_range_for_partition_key(
    container: *const ContainerRefHandle,
    pk: *const PartitionKeyHandle,
    out: *mut CosmosFeedRangeOwned,
) -> CosmosStatusCode {
    if out.is_null() {
        return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
    }
    // SAFETY: caller supplies writable output storage.
    unsafe { out.write(CosmosFeedRangeOwned::default()) };
    let (Some(container), Some(pk)) = (
        ContainerRefHandle::from_ptr(container),
        PartitionKeyHandle::from_ptr(pk),
    ) else {
        return CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
    };
    let range = match DriverFeedRange::bounds_for_partition(
        &pk.inner,
        container.inner.partition_key_definition(),
    ) {
        Ok(range) => range,
        Err(error) => return CosmosStatusCode::from_driver_error(&error),
    };
    // SAFETY: caller supplies writable output storage.
    unsafe { out.write(CosmosFeedRangeOwned::new(&range)) };
    CosmosErrorCode::CosmosErrorCodeSuccess.as_status_code()
}

#[cfg(test)]
mod tests {
    use super::{
        cosmos_feed_range_for_partition_key, CosmosFeedRange, CosmosFeedRangeOwned,
        DriverFeedRange, OwnedFeedRangeList,
    };
    use crate::{
        bytes::cosmos_bytes_free,
        error::CosmosErrorCode,
        string::{copy_utf8, view, CosmosStringView},
    };
    use azure_data_cosmos_driver::models::{PartitionKey, PartitionKeyDefinition};
    use std::ptr;

    #[test]
    fn borrowed_bounds_are_copied_and_validated() {
        for (min, max) in [(b"".as_slice(), b"FF".as_slice()), (b"3a00", b"3A0000")] {
            let mut min = min.to_vec();
            let mut max = max.to_vec();
            let value = CosmosFeedRange {
                min_inclusive: view(&min),
                max_exclusive: view(&max),
            };
            // SAFETY: both host-owned buffers are live.
            let owned = unsafe { value.to_driver() }.unwrap();
            min.fill(b'X');
            max.fill(b'X');
            assert!(!owned.is_logical_partition());
            assert!(owned.is_subset_of(&DriverFeedRange::full()));
        }
        for (min, max) in [
            (view(b"80"), view(b"10")),
            (view(b"F"), view(b"FF")),
            (view(b"GG"), view(b"FF")),
            (view(b"10\0"), view(b"FF")),
            (view(b"\xff"), view(b"FF")),
            (CosmosStringView::default(), view(b"FF")),
            (
                view(b""),
                CosmosStringView {
                    data: ptr::null(),
                    len: 2,
                },
            ),
            (
                view(b""),
                CosmosStringView {
                    data: b"FF".as_ptr(),
                    len: usize::MAX,
                },
            ),
        ] {
            // SAFETY: invalid metadata is rejected before dereferencing; remaining buffers are live.
            assert!(unsafe {
                CosmosFeedRange {
                    min_inclusive: min,
                    max_exclusive: max,
                }
                .to_driver()
            }
            .is_err());
        }
    }

    #[test]
    fn computed_storage_uses_existing_bytes_free_and_carries_only_bounds() {
        let definition: PartitionKeyDefinition = serde_json::from_value(
            serde_json::json!({"paths":["/tenant","/user"],"kind":"MultiHash","version":2}),
        )
        .unwrap();
        for key in [
            PartitionKey::from("tenant"),
            PartitionKey::from(("tenant", "user")),
        ] {
            let logical = DriverFeedRange::for_partition(key, &definition);
            let owned = CosmosFeedRangeOwned::new(&logical);
            // SAFETY: storage owns both live views.
            let copied = unsafe { owned.range.to_driver() }.unwrap();
            assert!(!copied.is_logical_partition());
            assert_eq!(copied.min_inclusive(), logical.min_inclusive());
            assert_eq!(copied.max_exclusive(), logical.max_exclusive());
            // SAFETY: the output buffer remains allocated.
            let bytes = unsafe { std::slice::from_raw_parts(owned.storage.ptr, owned.storage.len) };
            assert_eq!(
                bytes,
                format!(
                    "{}\0{}\0",
                    logical.min_inclusive().to_hex(),
                    logical.max_exclusive().to_hex()
                )
                .as_bytes()
            );
            cosmos_bytes_free(owned.storage);
            assert_eq!(copied.min_inclusive(), logical.min_inclusive());
        }
    }

    #[test]
    fn list_copies_out_bounds_before_owner_drop() {
        let list = OwnedFeedRangeList::new(vec![DriverFeedRange::full()]);
        // SAFETY: the owner keeps the single entry's views readable.
        let copied = unsafe {
            let range = &*list.view().ranges;
            (
                copy_utf8(range.min_inclusive).unwrap(),
                copy_utf8(range.max_exclusive).unwrap(),
            )
        };
        drop(list);
        assert_eq!(copied, (String::new(), "FF".to_owned()));
        let empty = OwnedFeedRangeList::new(Vec::new());
        assert!(empty.view().ranges.is_null());
        assert_eq!(empty.view().count, 0);
    }

    #[test]
    fn partition_key_output_is_cleared_on_error() {
        let mut out = CosmosFeedRangeOwned::default();
        out.range.min_inclusive = view(b"sentinel");
        let invalid = CosmosErrorCode::CosmosErrorCodeInvalidArgument.as_status_code();
        assert_eq!(
            cosmos_feed_range_for_partition_key(ptr::null(), ptr::null(), &mut out),
            invalid
        );
        assert!(out.storage.ptr.is_null());
        assert_eq!(out.storage.len, 0);
        assert!(out.range.min_inclusive.is_unset());
        assert!(out.range.max_exclusive.is_unset());
        assert_eq!(
            cosmos_feed_range_for_partition_key(ptr::null(), ptr::null(), ptr::null_mut()),
            invalid
        );
    }
}
