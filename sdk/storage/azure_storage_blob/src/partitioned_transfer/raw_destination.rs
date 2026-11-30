// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

use super::AzureResult;
use azure_core::{error::ErrorKind, Error};
use std::sync::{Arc, Mutex};

fn invalid(message: &'static str) -> Error {
    Error::with_message(ErrorKind::Other, message)
}

/// A caller-owned destination described by a raw pointer and capacity.
///
/// The pointer is stored as a pointer, never as an integer address, so it keeps the
/// provenance of the caller's allocation.
#[derive(Clone, Copy)]
pub(crate) struct RawDestination {
    pointer: *mut u8,
    capacity: usize,
}

// SAFETY: Only the unsafe constructor creates this type, and its contract makes the caller
// guarantee exclusive access to a stable allocation for the lifetime of the download. Workers
// touch the memory only through a shared `CopyGate`, which checks bounds and serializes copies.
unsafe impl Send for RawDestination {}

impl RawDestination {
    /// Describes `capacity` writable bytes starting at `pointer`.
    ///
    /// # Safety
    ///
    /// `pointer` must be valid for writes of `capacity` bytes within a single live allocation.
    /// The allocation must not move, be freed, or be accessed by anything else from the call
    /// that consumes this value until that call's future completes or is dropped.
    pub(crate) unsafe fn new(pointer: *mut u8, capacity: usize) -> Self {
        Self { pointer, capacity }
    }

    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    /// Rejects destinations whose pointer arithmetic cannot be sound.
    pub(crate) fn validate(&self) -> AzureResult<()> {
        if self.pointer.is_null()
            || self.capacity > isize::MAX as usize
            || self.pointer.addr().checked_add(self.capacity).is_none()
        {
            return Err(invalid("Invalid raw download destination or capacity."));
        }
        Ok(())
    }

    fn copy(&self, offset: usize, bytes: &[u8]) -> AzureResult<()> {
        if offset
            .checked_add(bytes.len())
            .is_none_or(|end| end > self.capacity)
        {
            return Err(Error::with_message(
                ErrorKind::Io,
                "buffer is too small to hold response body",
            ));
        }
        if !bytes.is_empty() {
            // SAFETY: The bounds are checked above. The constructor's contract guarantees the
            // allocation is valid and exclusively ours. The caller holds this gate for the whole
            // synchronous copy, so destination writes are serialized. The source HTTP bytes
            // cannot overlap the caller's exclusively held destination.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    self.pointer.add(offset),
                    bytes.len(),
                );
            }
        }
        Ok(())
    }
}

type Gate = Arc<Mutex<Option<RawDestination>>>;

/// Gives download workers a shared gate onto the destination, and revokes access on drop.
///
/// Dropping the fence locks the gate, which waits for any copy in progress, then removes
/// the destination. After `drop` returns no worker can touch the destination, even
/// though spawned tasks may still be running: aborting or dropping a task handle does not join
/// the task. All workers share the same gate, so destination copies are serialized.
pub(crate) struct CopyFence(Gate);

impl CopyFence {
    pub(crate) fn new(destination: RawDestination) -> Self {
        Self(Arc::new(Mutex::new(Some(destination))))
    }

    pub(crate) fn gate(&self) -> CopyGate {
        CopyGate(self.0.clone())
    }
}

impl Drop for CopyFence {
    fn drop(&mut self) {
        let mut destination = self.0.lock().unwrap_or_else(|error| {
            tracing::error!("Raw download copy gate was poisoned during cleanup");
            error.into_inner()
        });
        *destination = None;
    }
}

/// One worker's revocable access to the destination.
#[derive(Clone)]
pub(crate) struct CopyGate(Gate);

impl CopyGate {
    /// Copies `bytes` to `offset`, or fails once the fence has been dropped.
    ///
    /// The lock is held only for this synchronous call, never across an await point.
    pub(crate) fn copy(&self, offset: usize, bytes: &[u8]) -> AzureResult<()> {
        self.0
            .lock()
            .map_err(|_| invalid("Raw download copy gate was poisoned."))?
            .as_ref()
            .ok_or_else(|| invalid("Raw download writes were cancelled."))?
            .copy(offset, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn invalid_destinations_are_rejected() {
        let mut buffer = [0u8; 8];
        for destination in [
            (std::ptr::null_mut(), 0),
            (buffer.as_mut_ptr(), isize::MAX as usize + 1),
            (std::ptr::without_provenance_mut(usize::MAX), 1),
        ] {
            // SAFETY: Never used to access memory; only validated.
            let destination = unsafe { RawDestination::new(destination.0, destination.1) };
            destination.validate().unwrap_err();
        }
        // SAFETY: `buffer` is valid and exclusive.
        unsafe { RawDestination::new(buffer.as_mut_ptr(), buffer.len()) }
            .validate()
            .unwrap();
    }

    #[test]
    fn copies_are_bounds_checked_without_writing() {
        let mut buffer = [231u8; 8];
        // SAFETY: `buffer` is valid and exclusive until the assertions below.
        let destination = unsafe { RawDestination::new(buffer.as_mut_ptr(), 4) };
        destination.copy(usize::MAX, &[1]).unwrap_err();
        destination.copy(3, &[1, 2]).unwrap_err();
        destination.copy(0, &[1, 2, 3, 4, 5]).unwrap_err();
        destination.copy(4, &[]).unwrap();
        destination.copy(2, &[7, 8]).unwrap();
        assert_eq!(buffer, [231, 231, 7, 8, 231, 231, 231, 231]);
    }

    #[test]
    fn shared_gate_serializes_copies() {
        let mut buffer = [231u8; 8];
        // SAFETY: `buffer` is valid and exclusive until the fence is dropped after the worker joins.
        let destination = unsafe { RawDestination::new(buffer.as_mut_ptr(), buffer.len()) };
        let fence = CopyFence::new(destination);
        let busy = fence.gate();
        let other = fence.gate();
        let in_progress = busy.0.lock().unwrap();
        let (started, start) = mpsc::channel();
        let (done, finish) = mpsc::channel();
        let worker = thread::spawn(move || {
            started.send(()).unwrap();
            other.copy(4, &[3, 4]).unwrap();
            done.send(()).unwrap();
        });

        start.recv().unwrap();
        finish.recv_timeout(Duration::from_millis(50)).unwrap_err();
        in_progress.as_ref().unwrap().copy(0, &[1, 2]).unwrap();
        drop(in_progress);
        finish.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        drop(fence);
        assert_eq!(buffer, [1, 2, 231, 231, 3, 4, 231, 231]);
    }

    #[test]
    fn dropping_the_fence_waits_for_a_copy_in_progress_and_revokes_access() {
        let mut buffer = [231u8; 8];
        // SAFETY: `buffer` is valid and exclusive; the fence is dropped before it is reused.
        let destination = unsafe { RawDestination::new(buffer.as_mut_ptr(), buffer.len()) };
        let fence = CopyFence::new(destination);
        let busy = fence.gate();
        let idle = fence.gate();

        // Hold the shared gate's lock as a copy in progress would.
        let in_progress = busy.0.lock().unwrap();
        let (started, start) = mpsc::channel();
        let (done, finish) = mpsc::channel();
        let destructor = thread::spawn(move || {
            started.send(()).unwrap();
            drop(fence);
            done.send(()).unwrap();
        });
        start.recv().unwrap();
        // The destructor must be blocked on the busy gate.
        finish.recv_timeout(Duration::from_millis(50)).unwrap_err();
        in_progress.as_ref().unwrap().copy(0, &[1, 2]).unwrap();
        drop(in_progress);
        finish.recv_timeout(Duration::from_secs(5)).unwrap();
        destructor.join().unwrap();

        busy.copy(2, &[9]).unwrap_err();
        idle.copy(2, &[9]).unwrap_err();
        buffer.fill(99);
        assert_eq!(buffer, [99; 8]);
    }
}
