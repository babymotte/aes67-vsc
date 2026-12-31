/*
 *  Copyright (C) 2025 Michael Bachmann
 *
 *  This program is free software: you can redistribute it and/or modify
 *  it under the terms of the GNU Affero General Public License as published by
 *  the Free Software Foundation, either version 3 of the License, or
 *  (at your option) any later version.
 *
 *  This program is distributed in the hope that it will be useful,
 *  but WITHOUT ANY WARRANTY; without even the implied warranty of
 *  MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
 *  GNU Affero General Public License for more details.
 *
 *  You should have received a copy of the GNU Affero General Public License
 *  along with this program.  If not, see <https://www.gnu.org/licenses/>.
 */

use serde::{Deserialize, Serialize};
use std::{
    cell::UnsafeCell,
    fmt::{self, Debug},
    slice::{from_raw_parts, from_raw_parts_mut},
    sync::Arc,
};

pub mod receiver;
pub mod sender;

/// A fixed-size heap buffer that is shared between a real-time producer and a real-time consumer.
///
/// Access to the buffer contents is deliberately **not** synchronized: for audio data, low overhead and
/// non-blocking access matter more than ruling out torn or stale samples (see the producer/consumer
/// types in [`receiver`] and [`sender`]). What this type *does* guarantee is the buffer's lifetime: it
/// is always held in an [`Arc`] by both sides, so the memory is only freed once both the producer and
/// the consumer have been dropped. Cloning the `Arc` happens once at setup; the hot path only
/// dereferences it and never touches the reference count.
///
/// Note that whichever side drops the last reference also frees the memory, which may be a real-time
/// thread. This only happens during teardown.
pub(crate) struct SharedBuffer<T> {
    data: Box<[UnsafeCell<T>]>,
}

// SAFETY: the buffer is used to exchange plain sample data between threads. Concurrent unsynchronized
// access is an intentional trade-off (see the type docs); all such access goes through the `unsafe`
// accessors below, whose callers accept that contract.
unsafe impl<T: Send> Sync for SharedBuffer<T> {}

impl<T: Default + Clone> SharedBuffer<T> {
    /// A buffer of default values. For numbers, which are zero, its pages only take up memory once they are
    /// written to, so the parts of a generously sized buffer that are never used cost nothing.
    pub(crate) fn new(len: usize) -> Arc<Self> {
        let data = Box::into_raw(vec![T::default(); len].into_boxed_slice());
        // SAFETY: UnsafeCell<T> is #[repr(transparent)], so both slices have the same layout, and the
        // pointer comes from a box that is not used any more
        let data = unsafe { Box::from_raw(data as *mut [UnsafeCell<T>]) };
        Arc::new(Self { data })
    }
}

impl<T> SharedBuffer<T> {
    pub(crate) fn len(&self) -> usize {
        self.data.len()
    }

    fn as_mut_ptr(&self) -> *mut T {
        // UnsafeCell<T> is #[repr(transparent)], so a slice of them has the same layout as a slice of T
        UnsafeCell::raw_get(self.data.as_ptr())
    }

    /// Pointer to the buffer for monitoring/reporting purposes.
    pub(crate) fn pointer(&self) -> AudioBufferPointer {
        AudioBufferPointer::new(self.as_mut_ptr() as usize, self.len())
    }

    /// Get the buffer contents for reading.
    /// # Safety
    /// The other side of the buffer may write to it concurrently. Callers accept that the data they read
    /// may be stale or partially overwritten; they must not rely on it for anything but audio samples.
    pub(crate) unsafe fn slice(&self) -> &[T] {
        unsafe { from_raw_parts(self.as_mut_ptr(), self.len()) }
    }

    /// Get the buffer contents for writing.
    /// # Safety
    /// The other side of the buffer may read from it concurrently, and there must be no other live
    /// slice obtained from this buffer on the calling thread while the returned slice is in use.
    #[allow(clippy::mut_from_ref)]
    pub(crate) unsafe fn slice_mut(&self) -> &mut [T] {
        unsafe { from_raw_parts_mut(self.as_mut_ptr(), self.len()) }
    }
}

impl<T> Debug for SharedBuffer<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SharedBuffer")
            .field("ptr", &self.as_mut_ptr())
            .field("len", &self.len())
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioBufferPointer {
    ptr: usize,
    len: usize,
}

impl AudioBufferPointer {
    pub fn new(ptr: usize, len: usize) -> Self {
        Self { ptr, len }
    }

    pub fn from_slice<T>(slice: &[T]) -> Self {
        Self::new(slice.as_ptr() as usize, slice.len())
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}
