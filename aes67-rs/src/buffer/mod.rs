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

use crate::{
    formats::{BufferFormat, SampleReader},
    receiver::{api::DataState, config::ReceiverConfig},
};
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

impl<T: Default> SharedBuffer<T> {
    pub(crate) fn new(len: usize) -> Arc<Self> {
        let data = (0..len).map(|_| UnsafeCell::new(T::default())).collect();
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
pub struct BufferConfig {
    pub format: BufferFormat,
    pub address: String,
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

pub struct AudioBuffer<'a, 'b> {
    buf: &'a mut [u8],
    config: &'b ReceiverConfig,
}

impl<'a, 'b> AudioBuffer<'a, 'b> {
    pub fn new(buf: &'a mut [u8], config: &'b ReceiverConfig) -> Self {
        Self { buf, config }
    }

    pub fn insert(&mut self, payload: &[u8], playout_time: u64) {
        let bpf = self.config.bytes_per_frame();
        let frames_in_buffer = (self.buf.len() / bpf) as u64;
        let frame_index = playout_time % frames_in_buffer;
        let byte_index = frame_index as usize * bpf;
        let end_index = byte_index + payload.len();

        if end_index <= self.buf.len() {
            self.buf[byte_index..end_index].copy_from_slice(payload);
        } else {
            let modulo = end_index - self.buf.len();

            if !modulo.is_multiple_of(bpf) {
                panic!("wrap within frame");
            }

            let pivot = payload.len() - modulo;
            self.buf[byte_index..].copy_from_slice(&payload[..pivot]);
            self.buf[..modulo].copy_from_slice(&payload[pivot..]);
        }
    }
}

pub struct FloatingPointAudioBuffer {
    buf: Box<[f32]>,
    config: ReceiverConfig,
}

impl FloatingPointAudioBuffer {
    pub fn new(buf: Box<[f32]>, config: ReceiverConfig) -> Self {
        if !buf
            .len()
            .is_multiple_of(config.audio_format.frame_format.channels)
        {
            panic!("buffer length must be a multiple of the number of channels")
        }
        Self { buf, config }
    }

    pub fn frames(&self) -> usize {
        self.buf.len() / self.config.audio_format.frame_format.channels
    }

    pub fn insert(&mut self, payload: &[u8], playout_time: u64) {
        let sample_format = &self.config.audio_format.frame_format.sample_format;
        let buffer_len = self.buf.len();
        let channels = self.config.audio_format.frame_format.channels;

        let bytes_per_input_sample: usize = self
            .config
            .audio_format
            .frame_format
            .sample_format
            .bytes_per_sample();

        for (offset, sample) in payload.chunks(bytes_per_input_sample).enumerate() {
            let index =
                ((playout_time * channels as u64 + offset as u64) % buffer_len as u64) as usize;
            self.buf[index] = sample_format.read_sample(sample);
        }
    }

    pub fn insert_deinterlaced(&mut self, payload: &[u8], playout_time: u64) {
        let sample_format = &self.config.audio_format.frame_format.sample_format;
        let channels = self.config.audio_format.frame_format.channels;
        let chunk_size = self.buf.len() / channels;
        let channel_partitions = self.buf.chunks_mut(chunk_size);

        let bytes_per_input_sample: usize = self
            .config
            .audio_format
            .frame_format
            .sample_format
            .bytes_per_sample();

        for (channel_index, output_buffer) in channel_partitions.enumerate() {
            for (offset, sample) in payload
                .chunks(bytes_per_input_sample)
                .skip(channel_index)
                .step_by(channels)
                .enumerate()
            {
                let index = ((playout_time + offset as u64) % output_buffer.len() as u64) as usize;
                output_buffer[index] = sample_format.read_sample(sample);
            }
        }
    }

    pub fn read(&self, output_buffer: &mut [f32], playout_time: u64) -> DataState {
        let buffer_len = self.buf.len();
        let channels = self.config.audio_format.frame_format.channels;

        let start_index = ((playout_time * channels as u64) % buffer_len as u64) as usize;
        let end_index: usize = start_index + output_buffer.len();
        if end_index <= buffer_len {
            output_buffer.copy_from_slice(&self.buf[start_index..end_index]);
        } else {
            let remainder = end_index % buffer_len;
            let pivot = output_buffer.len() - remainder;
            output_buffer[..pivot].copy_from_slice(&self.buf[start_index..]);
            output_buffer[pivot..].copy_from_slice(&self.buf[..remainder]);
        }
        DataState::Ready
    }

    pub fn read_deinterlaced(
        &self,
        output_buffer: &mut [f32],
        playout_time: u64,
        channel: usize,
    ) -> DataState {
        let channels = self.config.audio_format.frame_format.channels;
        let chunk_size = self.buf.len() / channels;
        let mut channel_partitions = self.buf.chunks(chunk_size);

        let Some(rtp_buffer) = channel_partitions.nth(channel) else {
            return DataState::InvalidChannelNumber;
        };

        let start_index = (playout_time % rtp_buffer.len() as u64) as usize;
        let end_index: usize = start_index + output_buffer.len();
        if end_index <= rtp_buffer.len() {
            output_buffer.copy_from_slice(&rtp_buffer[start_index..end_index]);
        } else {
            let remainder = end_index - rtp_buffer.len();
            let pivot = output_buffer.len() - remainder;
            output_buffer[..pivot].copy_from_slice(&rtp_buffer[start_index..]);
            output_buffer[pivot..].copy_from_slice(&rtp_buffer[..remainder]);
        }
        DataState::Ready
    }
}
