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
    buffer::{AudioBufferPointer, SharedBuffer},
    error::ReceiverInternalResult,
    formats::{Frames, SampleReader},
    monitoring::Monitoring,
    receiver::config::ReceiverConfig,
};
use std::{
    fmt::Debug,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// How much audio the receive buffer holds per channel. Data older than this is reported as
/// [`ReadResult::TooLate`].
pub const RECEIVE_BUFFER_DURATION: Duration = Duration::from_secs(1);

pub fn receiver_buffer_channel(
    config: ReceiverConfig,
    monitoring: Monitoring,
) -> (ReceiverBufferProducer, ReceiverBufferConsumer) {
    let frames_per_channel = config.duration_to_frames(RECEIVE_BUFFER_DURATION).ceil() as usize;
    let channels = config.audio_format.frame_format.channels;
    let buffer = SharedBuffer::new(frames_per_channel * channels);
    let latest_received_frame = Arc::new(AtomicU64::new(0));
    (
        ReceiverBufferProducer {
            buffer: buffer.clone(),
            config: config.clone(),
            frames_per_channel,
            latest_received_frame: latest_received_frame.clone(),
        },
        ReceiverBufferConsumer {
            buffer,
            frames_per_channel,
            latest_received_frame,
            monitoring,
        },
    )
}

#[derive(Debug, Clone)]
pub struct ReceiverBufferProducer {
    buffer: Arc<SharedBuffer<f32>>,
    config: ReceiverConfig,
    frames_per_channel: usize,
    /// The last frame of the newest data in the buffer, 0 if there is none. Only moves forward until it
    /// is reset.
    latest_received_frame: Arc<AtomicU64>,
}

#[derive(Debug, Clone)]
pub struct ReceiverBufferConsumer {
    buffer: Arc<SharedBuffer<f32>>,
    frames_per_channel: usize,
    latest_received_frame: Arc<AtomicU64>,
    monitoring: Monitoring,
}

pub enum ReadResult {
    Ok(usize),
    NotReady(usize),
    TooLate,
    /// More output buffers were provided than the stream has channels.
    InvalidChannel(usize),
}

impl ReceiverBufferProducer {
    /// Pointer to the shared audio buffer, for monitoring purposes.
    pub fn buffer_pointer(&self) -> AudioBufferPointer {
        self.buffer.pointer()
    }

    /// Deinterlace and write audio data into the shared buffer. The buffer is partitioned into equally sized strips,
    /// one for each channel, so that audio data can be retrieved individually per channel.
    pub fn write(&mut self, payload: &[u8], ingress_time: Frames) {
        // SAFETY: the consumer may read concurrently; unsynchronized access is an intentional trade-off,
        // see SharedBuffer. This is the only slice of the buffer on this thread.
        let buf = unsafe { self.buffer.slice_mut() };
        let sample_format = &self.config.audio_format.frame_format.sample_format;
        let channels = self.config.audio_format.frame_format.channels;
        let channel_partitions = buf.chunks_mut(self.frames_per_channel);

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
                let index = ((ingress_time + offset as u64) % output_buffer.len() as u64) as usize;
                output_buffer[index] = sample_format.read_sample(sample);
            }
        }

        let frames = self.config.frames_in_buffer(payload.len());
        if frames > 0 {
            // packets arriving out of order must not move this backwards, otherwise readers would wait
            // for data that has already been received
            self.latest_received_frame
                .fetch_max(ingress_time + frames - 1, Ordering::Release);
        }
    }

    /// Forget which data has been received, e.g. because the stream's timestamps have been recalibrated.
    /// Until new data is written, readers get [`ReadResult::NotReady`].
    pub fn reset(&mut self) {
        self.latest_received_frame.store(0, Ordering::Release);
    }
}

impl ReceiverBufferConsumer {
    /// Read `buffer_size` frames starting at `ingress_time` from the shared buffer, one output buffer per
    /// channel (`None` skips a channel). This never blocks: if the requested data has not been received
    /// yet, [`ReadResult::NotReady`] is returned, if it is no longer in the buffer, [`ReadResult::TooLate`].
    pub fn read<'a>(
        &mut self,
        buffers: impl Iterator<Item = Option<&'a mut [f32]>>,
        ingress_time: Frames,
        buffer_size: usize,
    ) -> ReceiverInternalResult<ReadResult> {
        // SAFETY: the producer may write concurrently; unsynchronized access is an intentional trade-off,
        // see SharedBuffer. The Arc keeps the buffer alive even if the receiver thread has exited.
        let buf = unsafe { self.buffer.slice() };

        let mut latest_received_frame = 0;

        for (channel, output_buffer) in buffers.enumerate() {
            let Some(output_buffer) = output_buffer else {
                continue;
            };

            debug_assert_eq!(
                buffer_size,
                output_buffer.len(),
                "expected buffer of length {}, but got buffer of length {}",
                buffer_size,
                output_buffer.len()
            );

            let last_requested_frame = ingress_time + output_buffer.len() as Frames - 1;
            latest_received_frame = self.latest_received_frame.load(Ordering::Acquire);

            // TODO allow partial buffer read?

            if latest_received_frame < last_requested_frame {
                let missing = last_requested_frame - latest_received_frame;
                return Ok(ReadResult::NotReady(missing as usize));
            }

            let oldest_frame_in_buffer =
                (latest_received_frame + 1).saturating_sub(self.frames_per_channel as Frames);
            if oldest_frame_in_buffer > ingress_time {
                return Ok(ReadResult::TooLate);
            }

            let Some(rtp_buffer) = buf.chunks(self.frames_per_channel).nth(channel) else {
                return Ok(ReadResult::InvalidChannel(channel));
            };

            let start_index = (ingress_time % rtp_buffer.len() as u64) as usize;
            let end_index: usize = start_index + output_buffer.len();
            if end_index <= rtp_buffer.len() {
                output_buffer.copy_from_slice(&rtp_buffer[start_index..end_index]);
            } else {
                let remainder = end_index - rtp_buffer.len();
                let pivot = output_buffer.len() - remainder;
                output_buffer[..pivot].copy_from_slice(&rtp_buffer[start_index..]);
                output_buffer[pivot..].copy_from_slice(&rtp_buffer[..remainder]);
            }
        }

        if latest_received_frame > 0 {
            self.report_playout(ingress_time, buffer_size, latest_received_frame);
        }

        Ok(ReadResult::Ok(buffer_size))
    }
}

mod monitoring {
    use crate::monitoring::RxStats;

    use super::*;

    impl ReceiverBufferConsumer {
        pub(crate) fn report_playout(
            &mut self,
            ingress_time: Frames,
            buffer_size: usize,
            latest_received_frame: Frames,
        ) {
            self.monitoring.receiver_stats(RxStats::Playout {
                ingress_time,
                buffer_size,
                latest_received_frame,
            });
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        formats::{AudioFormat, FrameFormat, SampleFormat},
        legs::Legs,
        receiver::config::ReceiverLeg,
    };

    const INGRESS_TIME: Frames = 1_000_000;

    fn config() -> ReceiverConfig {
        ReceiverConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 2,
                    sample_format: SampleFormat::L24,
                },
            },
            legs: Legs::single(ReceiverLeg {
                source: ([239, 69, 67, 1], 5004).into(),
                origin_ip: [192, 168, 1, 1].into(),
            }),
            rtp_offset: 0,
            channel_labels: vec!["Left".to_owned(), "Right".to_owned()],
            link_offset: "4".parse().expect("valid link offset"),
            delay_calculation_interval: None,
        }
    }

    /// 48 interleaved stereo L24 frames: left = 0.5, right = -0.5
    fn payload() -> Vec<u8> {
        [[0x40u8, 0x00, 0x00], [0xC0, 0x00, 0x00]]
            .iter()
            .cycle()
            .take(96)
            .flatten()
            .copied()
            .collect()
    }

    fn read(rx: &mut ReceiverBufferConsumer) -> (ReadResult, Vec<f32>, Vec<f32>) {
        let mut left = vec![0f32; 48];
        let mut right = vec![0f32; 48];
        let res = rx
            .read(
                [Some(&mut left[..]), Some(&mut right[..])].into_iter(),
                INGRESS_TIME,
                48,
            )
            .expect("read does not fail");
        (res, left, right)
    }

    #[test]
    fn written_frames_can_be_read() {
        let (mut tx, mut rx) = receiver_buffer_channel(config(), Monitoring::disconnected());
        tx.write(&payload(), INGRESS_TIME);

        let (res, left, right) = read(&mut rx);
        assert!(matches!(res, ReadResult::Ok(48)));
        assert!(left.iter().all(|s| (s - 0.5).abs() < 1e-6));
        assert!(right.iter().all(|s| (s + 0.5).abs() < 1e-6));
    }

    #[test]
    fn each_channel_holds_the_full_buffer_duration() {
        let mut config = config();
        config.audio_format.frame_format.channels = 64;
        let channel_payload =
            |value: u8| -> Vec<u8> { (0..48 * 64).flat_map(|_| [value, 0, 0]).collect() };
        let (mut tx, mut rx) = receiver_buffer_channel(config, Monitoring::disconnected());
        let frames_per_channel = 48_000;

        tx.write(&channel_payload(0x10), INGRESS_TIME);
        // just under one buffer duration later, the first packet must still be readable
        tx.write(
            &channel_payload(0x20),
            INGRESS_TIME + frames_per_channel - 48,
        );

        let mut out: Vec<Vec<f32>> = vec![vec![0.0; 48]; 64];
        let res = rx
            .read(out.iter_mut().map(|b| Some(&mut b[..])), INGRESS_TIME, 48)
            .expect("read");
        assert!(matches!(res, ReadResult::Ok(48)));
        assert!(out.iter().flatten().all(|s| (s - 0.125).abs() < 1e-6));

        // one more packet pushes it out
        tx.write(&channel_payload(0x30), INGRESS_TIME + frames_per_channel);
        let res = rx
            .read(out.iter_mut().map(|b| Some(&mut b[..])), INGRESS_TIME, 48)
            .expect("read");
        assert!(matches!(res, ReadResult::TooLate));
    }

    #[test]
    fn out_of_order_packets_do_not_move_latest_frame_backwards() {
        let (mut tx, mut rx) = receiver_buffer_channel(config(), Monitoring::disconnected());
        tx.write(&payload(), INGRESS_TIME);
        tx.write(&payload(), INGRESS_TIME + 96);
        // the packet in between arrives late
        tx.write(&payload(), INGRESS_TIME + 48);

        let (res, _, _) = read(&mut rx);
        assert!(matches!(res, ReadResult::Ok(48)));
        let mut buf = [0f32; 48];
        let res = rx
            .read([Some(&mut buf[..])].into_iter(), INGRESS_TIME + 96, 48)
            .expect("read");
        assert!(matches!(res, ReadResult::Ok(48)));
    }

    #[test]
    fn reset_forgets_received_data() {
        let (mut tx, mut rx) = receiver_buffer_channel(config(), Monitoring::disconnected());
        tx.write(&payload(), INGRESS_TIME);
        tx.reset();
        let (res, _, _) = read(&mut rx);
        assert!(matches!(res, ReadResult::NotReady(_)));
    }

    #[test]
    fn too_many_channels_are_reported() {
        let (mut tx, mut rx) = receiver_buffer_channel(config(), Monitoring::disconnected());
        tx.write(&payload(), INGRESS_TIME);
        let mut bufs = vec![vec![0f32; 48]; 3];
        let res = rx
            .read(bufs.iter_mut().map(|b| Some(&mut b[..])), INGRESS_TIME, 48)
            .expect("read");
        assert!(matches!(res, ReadResult::InvalidChannel(2)));
    }

    #[test]
    fn consumer_outlives_producer() {
        let (mut tx, mut rx) = receiver_buffer_channel(config(), Monitoring::disconnected());
        tx.write(&payload(), INGRESS_TIME);
        // simulates the receiver thread exiting while the consumer keeps reading
        drop(tx);

        let (res, left, _) = read(&mut rx);
        assert!(matches!(res, ReadResult::Ok(48)));
        assert!(left.iter().all(|s| (s - 0.5).abs() < 1e-6));
    }
}
