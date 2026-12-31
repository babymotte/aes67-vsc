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
    formats::{FrameFormat, Frames, SampleReader},
    monitoring::Monitoring,
    receiver::config::ReceiverConfig,
};
use std::{
    fmt::Debug,
    ops::Range,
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
    let frame_format = config.audio_format.frame_format;
    let frames = config.duration_to_frames(RECEIVE_BUFFER_DURATION).ceil() as usize;
    let buffer = SharedBuffer::new(frames * frame_format.bytes_per_frame());
    let latest_received_frame = Arc::new(AtomicU64::new(0));
    (
        ReceiverBufferProducer {
            buffer: buffer.clone(),
            frame_format,
            frames,
            latest_received_frame: latest_received_frame.clone(),
            written_until: None,
            max_gap_fill: max_gap_fill(config.frames_in_link_offset(), frames),
        },
        ReceiverBufferConsumer {
            buffer,
            frame_format,
            frames,
            latest_received_frame,
            monitoring,
        },
    )
}

/// Writes received payloads into the shared buffer. The buffer is a ring of frames in the stream's wire
/// format, so that readers can get either the raw stream data or decoded samples.
#[derive(Debug, Clone)]
pub struct ReceiverBufferProducer {
    buffer: Arc<SharedBuffer<u8>>,
    frame_format: FrameFormat,
    /// The number of frames the buffer holds.
    frames: usize,
    /// The last frame of the newest data in the buffer, 0 if there is none. Only moves forward until it
    /// is reset.
    latest_received_frame: Arc<AtomicU64>,
    /// The frame after the newest one written so far, `None` until the first write after a reset.
    written_until: Option<Frames>,
    /// The most frames of a gap before a packet that are filled with silence, see [`max_gap_fill`].
    max_gap_fill: Frames,
}

/// How many frames before a packet a gap is filled with silence at most: twice the link offset. Readers
/// read at the playout time minus the link offset, so the frames of a gap further back than that have
/// already been played out (or muted, while they were missing) when the packet after the gap arrives;
/// the second link offset is a margin for packets arriving early and readers running late. Filling only
/// these keeps the cost of a long outage, which would otherwise clear the whole buffer at once on the
/// receiving thread, down to a few packets' worth.
fn max_gap_fill(frames_in_link_offset: Frames, buffer_frames: usize) -> Frames {
    frames_in_link_offset
        .saturating_mul(2)
        .min(buffer_frames as Frames)
}

#[derive(Debug, Clone)]
pub struct ReceiverBufferConsumer {
    buffer: Arc<SharedBuffer<u8>>,
    frame_format: FrameFormat,
    /// The number of frames the buffer holds.
    frames: usize,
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

/// The byte ranges of the buffer that hold `frames` frames starting at `ingress_time`: the frames up to
/// the end of the buffer and the ones that wrap around to its start.
fn ring_ranges(
    ingress_time: Frames,
    frames: usize,
    buffer_frames: usize,
    bytes_per_frame: usize,
) -> (Range<usize>, Range<usize>) {
    let start = (ingress_time % buffer_frames as Frames) as usize;
    let end = (start + frames).min(buffer_frames);
    let wrapped = (start + frames).saturating_sub(buffer_frames);
    (
        start * bytes_per_frame..end * bytes_per_frame,
        0..wrapped * bytes_per_frame,
    )
}

impl ReceiverBufferProducer {
    /// Pointer to the shared audio buffer, for monitoring purposes.
    pub fn buffer_pointer(&self) -> AudioBufferPointer {
        self.buffer.pointer()
    }

    /// Write a packet's payload into the shared buffer, starting at frame `ingress_time`. Bytes that don't
    /// make up a complete frame are ignored.
    ///
    /// Frames between the newest data written so far and `ingress_time`, i.e. those of lost packets, are
    /// filled with silence (at most twice the link offset back, the frames that may still be read), so
    /// that a gap is never played out with the audio that was in the buffer one buffer duration earlier.
    /// A packet arriving late still overwrites the silence of its gap.
    pub fn write(&mut self, payload: &[u8], ingress_time: Frames) {
        let bytes_per_frame = self.frame_format.bytes_per_frame();
        let frames = (payload.len() / bytes_per_frame).min(self.frames);
        if frames == 0 {
            return;
        }

        // SAFETY: the consumer may read concurrently; unsynchronized access is an intentional trade-off,
        // see SharedBuffer. This is the only slice of the buffer on this thread.
        let buf = unsafe { self.buffer.slice_mut() };

        // all sample formats encode silence as zero bytes
        let gap = match self.written_until {
            Some(until) if ingress_time > until => (ingress_time - until).min(self.max_gap_fill),
            _ => 0,
        };
        if gap > 0 {
            let (head, wrapped) = ring_ranges(
                ingress_time - gap,
                gap as usize,
                self.frames,
                bytes_per_frame,
            );
            buf[head].fill(0);
            buf[wrapped].fill(0);
        }

        let (head, wrapped) = ring_ranges(ingress_time, frames, self.frames, bytes_per_frame);
        let pivot = head.len();
        buf[head].copy_from_slice(&payload[..pivot]);
        buf[wrapped.clone()].copy_from_slice(&payload[pivot..pivot + wrapped.len()]);

        let end = ingress_time + frames as Frames;
        if self.written_until.is_none_or(|until| end > until) {
            self.written_until = Some(end);
        }

        // packets arriving out of order must not move this backwards, otherwise readers would wait for
        // data that has already been received
        self.latest_received_frame
            .fetch_max(ingress_time + frames as Frames - 1, Ordering::Release);
    }

    /// Take note of a new link offset, which decides how far back gaps are filled with silence.
    pub fn set_link_offset(&mut self, frames_in_link_offset: Frames) {
        self.max_gap_fill = max_gap_fill(frames_in_link_offset, self.frames);
    }

    /// Forget which data has been received, e.g. because the stream's timestamps have been recalibrated.
    /// Until new data is written, readers get [`ReadResult::NotReady`].
    pub fn reset(&mut self) {
        self.latest_received_frame.store(0, Ordering::Release);
        // the data written so far was placed on a different timeline, there is no gap to fill
        self.written_until = None;
    }
}

impl ReceiverBufferConsumer {
    /// The format of the stream, which is the format of the data [`read_raw`](Self::read_raw) returns.
    pub fn frame_format(&self) -> FrameFormat {
        self.frame_format
    }

    /// Check whether `frames` frames starting at `ingress_time` are in the buffer. Returns the last
    /// received frame if they are. Missing frames are reported to the monitoring.
    fn available(&self, ingress_time: Frames, frames: usize) -> Result<Frames, ReadResult> {
        let latest_received_frame = self.latest_received_frame.load(Ordering::Acquire);
        let last_requested_frame = ingress_time + frames as Frames - 1;

        // TODO allow partial buffer read?

        if latest_received_frame < last_requested_frame {
            let missing = last_requested_frame - latest_received_frame;
            self.report_playout(ingress_time, frames, latest_received_frame);
            return Err(ReadResult::NotReady(missing as usize));
        }

        let oldest_frame_in_buffer =
            (latest_received_frame + 1).saturating_sub(self.frames as Frames);
        if oldest_frame_in_buffer > ingress_time {
            return Err(ReadResult::TooLate);
        }

        Ok(latest_received_frame)
    }

    /// Read `buffer_size` frames starting at `ingress_time` from the shared buffer and decode them into
    /// one output buffer per channel (`None` skips a channel). This never blocks: if the requested data
    /// has not been received yet, [`ReadResult::NotReady`] is returned, if it is no longer in the buffer,
    /// [`ReadResult::TooLate`].
    pub fn read<'a>(
        &mut self,
        buffers: impl Iterator<Item = Option<&'a mut [f32]>>,
        ingress_time: Frames,
        buffer_size: usize,
    ) -> ReceiverInternalResult<ReadResult> {
        let latest_received_frame = match self.available(ingress_time, buffer_size) {
            Ok(it) => it,
            Err(res) => return Ok(res),
        };

        // SAFETY: the producer may write concurrently; unsynchronized access is an intentional trade-off,
        // see SharedBuffer. The Arc keeps the buffer alive even if the receiver thread has exited.
        let buf = unsafe { self.buffer.slice() };
        let sample_format = self.frame_format.sample_format;
        let bytes_per_sample = sample_format.bytes_per_sample();
        let bytes_per_frame = self.frame_format.bytes_per_frame();
        let (head, wrapped) = ring_ranges(ingress_time, buffer_size, self.frames, bytes_per_frame);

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

            if channel >= self.frame_format.channels {
                return Ok(ReadResult::InvalidChannel(channel));
            }

            let offset = channel * bytes_per_sample;
            let frames = buf[head.clone()]
                .chunks_exact(bytes_per_frame)
                .chain(buf[wrapped.clone()].chunks_exact(bytes_per_frame));
            for (sample, frame) in output_buffer.iter_mut().zip(frames) {
                *sample = sample_format.read_sample(&frame[offset..offset + bytes_per_sample]);
            }
        }

        self.report_playout(ingress_time, buffer_size, latest_received_frame);

        Ok(ReadResult::Ok(buffer_size))
    }

    /// Read frames starting at `ingress_time` from the shared buffer as they were received: interleaved and
    /// in the stream's wire format (see [`frame_format`](Self::frame_format)). As many complete frames are
    /// read as fit into `output_buffer`. Like [`read`](Self::read), this never blocks.
    pub fn read_raw(&mut self, output_buffer: &mut [u8], ingress_time: Frames) -> ReadResult {
        let bytes_per_frame = self.frame_format.bytes_per_frame();
        let frames = output_buffer.len() / bytes_per_frame;
        if frames == 0 {
            return ReadResult::Ok(0);
        }

        let latest_received_frame = match self.available(ingress_time, frames) {
            Ok(it) => it,
            Err(res) => return res,
        };

        // SAFETY: see read
        let buf = unsafe { self.buffer.slice() };
        let (head, wrapped) = ring_ranges(ingress_time, frames, self.frames, bytes_per_frame);
        let pivot = head.len();
        output_buffer[..pivot].copy_from_slice(&buf[head]);
        output_buffer[pivot..pivot + wrapped.len()].copy_from_slice(&buf[wrapped]);

        self.report_playout(ingress_time, frames, latest_received_frame);

        ReadResult::Ok(frames)
    }
}

mod monitoring {
    use crate::monitoring::RxStats;

    use super::*;

    impl ReceiverBufferConsumer {
        pub(crate) fn report_playout(
            &self,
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
                rtcp_port: None,
            }),
            rtp_offset: 0,
            channel_labels: vec!["Left".to_owned(), "Right".to_owned()],
            link_offset: "4".parse().expect("valid link offset"),
            delay_calculation_interval: None,
            rtcp: false,
            receive_buffer_size: crate::socket::DEFAULT_RECEIVE_BUFFER_SIZE,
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

    /// Writes a long gap before `INGRESS_TIME + 800`, with old audio in the buffer at the positions of
    /// `INGRESS_TIME` (far back in the gap) and `INGRESS_TIME + 600` (close to the packet after it).
    /// Returns what is read at both positions afterwards.
    fn read_after_long_gap(link_offset: Option<Frames>) -> (Vec<u8>, Vec<u8>) {
        let (mut tx, mut rx) = receiver_buffer_channel(config(), Monitoring::disconnected());
        if let Some(link_offset) = link_offset {
            tx.set_link_offset(link_offset);
        }
        tx.write(&payload(), INGRESS_TIME - 1_000);
        // one buffer duration earlier, the same buffer positions held audio
        tx.write(&payload(), INGRESS_TIME - 48_000);
        tx.write(&payload(), INGRESS_TIME + 600 - 48_000);
        tx.write(&payload(), INGRESS_TIME + 800);

        let mut read_at = |ingress_time| {
            let mut raw = vec![0xFFu8; payload().len()];
            assert!(matches!(
                rx.read_raw(&mut raw, ingress_time),
                ReadResult::Ok(48)
            ));
            raw
        };
        (read_at(INGRESS_TIME), read_at(INGRESS_TIME + 600))
    }

    #[test]
    fn gaps_are_filled_up_to_twice_the_link_offset() {
        // link offset 4 ms = 192 frames: the 384 frames before the packet after the gap are filled,
        // what is further back has already been played out
        let (far, near) = read_after_long_gap(None);
        assert_eq!(far, payload());
        assert!(near.iter().all(|b| *b == 0));
    }

    #[test]
    fn a_new_link_offset_changes_how_far_gaps_are_filled() {
        let (far, near) = read_after_long_gap(Some(1_000));
        assert!(far.iter().all(|b| *b == 0));
        assert!(near.iter().all(|b| *b == 0));
    }

    #[test]
    fn lost_packets_are_played_out_as_silence() {
        let (mut tx, mut rx) = receiver_buffer_channel(config(), Monitoring::disconnected());
        let frames = 48_000;
        // one buffer duration earlier, the same buffer positions held audio
        tx.write(&payload(), INGRESS_TIME - frames);
        tx.write(&payload(), INGRESS_TIME - 48);
        // the packet at INGRESS_TIME is lost
        tx.write(&payload(), INGRESS_TIME + 48);

        let (res, left, right) = read(&mut rx);
        assert!(matches!(res, ReadResult::Ok(48)));
        assert!(left.iter().chain(&right).all(|s| *s == 0.0));
        let mut raw = vec![0xFFu8; payload().len()];
        assert!(matches!(
            rx.read_raw(&mut raw, INGRESS_TIME),
            ReadResult::Ok(48)
        ));
        assert!(raw.iter().all(|b| *b == 0));

        // the lost packet arrives late after all and replaces the silence
        tx.write(&payload(), INGRESS_TIME);
        let (res, left, _) = read(&mut rx);
        assert!(matches!(res, ReadResult::Ok(48)));
        assert!(left.iter().all(|s| (s - 0.5).abs() < 1e-6));
    }

    #[test]
    fn a_gap_after_a_reset_is_not_filled() {
        let (mut tx, mut rx) = receiver_buffer_channel(config(), Monitoring::disconnected());
        tx.write(&payload(), INGRESS_TIME);
        tx.reset();
        // new timeline: the earlier data must not be overwritten as a gap
        tx.write(&payload(), INGRESS_TIME + 96);
        let mut raw = vec![0u8; payload().len()];
        assert!(matches!(
            rx.read_raw(&mut raw, INGRESS_TIME),
            ReadResult::Ok(48)
        ));
        assert_eq!(raw, payload());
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
    fn raw_frames_are_read_as_received() {
        let (mut tx, mut rx) = receiver_buffer_channel(config(), Monitoring::disconnected());
        let payload = payload();
        tx.write(&payload, INGRESS_TIME);

        let mut raw = vec![0u8; payload.len()];
        assert!(matches!(
            rx.read_raw(&mut raw, INGRESS_TIME),
            ReadResult::Ok(48)
        ));
        assert_eq!(raw, payload);

        // only complete frames are read, and not before they have been received
        let mut raw = vec![0u8; 7];
        assert!(matches!(
            rx.read_raw(&mut raw, INGRESS_TIME + 48),
            ReadResult::NotReady(1)
        ));
        assert!(matches!(
            rx.read_raw(&mut raw, INGRESS_TIME + 47),
            ReadResult::Ok(1)
        ));
        assert_eq!(&raw[..6], &payload[47 * 6..]);
    }

    #[test]
    fn frames_wrapping_around_the_end_of_the_buffer_are_read() {
        let (mut tx, mut rx) = receiver_buffer_channel(config(), Monitoring::disconnected());
        // the buffer holds 48000 frames, so this packet wraps around after 24 frames
        let ingress_time = 48_000 * 100 - 24;
        let payload: Vec<u8> = (0..48u8)
            .flat_map(|frame| [frame, 0, 0, 0x80 | frame, 0, 0])
            .collect();
        tx.write(&payload, ingress_time);

        let mut raw = vec![0u8; payload.len()];
        assert!(matches!(
            rx.read_raw(&mut raw, ingress_time),
            ReadResult::Ok(48)
        ));
        assert_eq!(raw, payload);

        let mut left = [0f32; 48];
        let mut right = [0f32; 48];
        let res = rx
            .read(
                [Some(&mut left[..]), Some(&mut right[..])].into_iter(),
                ingress_time,
                48,
            )
            .expect("read does not fail");
        assert!(matches!(res, ReadResult::Ok(48)));
        for (i, frame) in payload.chunks(6).enumerate() {
            let expected_left: f32 = SampleFormat::L24.read_sample(&frame[..3]);
            let expected_right: f32 = SampleFormat::L24.read_sample(&frame[3..]);
            assert_eq!(left[i], expected_left, "left frame {i}");
            assert_eq!(right[i], expected_right, "right frame {i}");
        }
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
