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
    error::{SenderInternalError, SenderInternalResult},
    formats::{Frames, SampleWriter, max_packet_time},
    sender::config::SenderConfig,
};
use std::{
    fmt::Debug,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel},
    },
    time::Duration,
};

/// The largest period (in frames) a producer can hand over at once. Longer periods are rejected.
pub const MAX_PERIOD_FRAMES: usize = 8192;

/// How many phases a sender's buffer has, see [`sender_buffer_channel`]. 14 periods can wait for the sender
/// thread: a producer that was held up hands over all periods it missed at once, faster than they can be
/// sent. More would hardly help, packets that late have missed their playout at the receivers.
pub const SENDER_BUFFER_PHASES: usize = 16;

/// How many periods of the maximum length a packet may be ahead of the media clock, see
/// [`SenderBufferConsumer::max_lead_frames`].
const MAX_LEAD_PERIODS: usize = 5;

/// Create the buffer that carries audio from a real-time producer (e.g. an audio callback) to the
/// sender thread.
///
/// The buffer is split into `phases` equally sized phases. Each period (one producer callback) is written
/// into one phase and then handed to the sender thread as a single [`OutgoingPackets`] message. The message
/// queue holds at most `phases - 2` periods, so together with the period the sender thread is currently
/// sending and the one the producer is currently writing, the producer can never overwrite data that has
/// not been sent yet. If the sender thread falls behind, the producer drops periods instead.
pub fn sender_buffer_channel(
    config: SenderConfig,
    phases: usize,
) -> (SenderBufferProducer, SenderBufferConsumer) {
    assert!(phases >= 3, "the sender buffer needs at least 3 phases");

    let (tx, rx) = sync_channel(phases - 2);

    let bytes_per_frame = config.audio_format.frame_format.bytes_per_frame();
    let max_ptime_frames = config.audio_format.frames_in_buffer(max_packet_time()) as usize;
    // a phase holds the frames left over from the previous period (less than one packet), the current
    // period and some headroom for clock compensation
    let phase_frames = MAX_PERIOD_FRAMES + 2 * max_ptime_frames;
    let phase_len = phase_frames * bytes_per_frame;
    let buffer = SharedBuffer::new(phases * phase_len);
    let rejected_periods = Arc::new(AtomicUsize::new(0));

    (
        SenderBufferProducer {
            buffer: buffer.clone(),
            config,
            tx,
            unsent_frames: 0,
            bytes_per_frame,
            phase: 0,
            phases,
            phase_frames,
            phase_len,
            rejected_periods: rejected_periods.clone(),
        },
        SenderBufferConsumer {
            buffer,
            rx,
            rejected_periods,
            max_lead_frames: (MAX_LEAD_PERIODS * phase_frames) as Frames,
        },
    )
}

#[derive(Debug, Clone)]
pub struct SenderBufferProducer {
    buffer: Arc<SharedBuffer<u8>>,
    config: SenderConfig,
    tx: SyncSender<OutgoingPackets>,
    unsent_frames: usize,
    bytes_per_frame: usize,
    phase: usize,
    phases: usize,
    phase_frames: usize,
    phase_len: usize,
    /// Periods dropped because the sender thread was not ready, shared with the consumer for monitoring.
    rejected_periods: Arc<AtomicUsize>,
}

/// A single RTP packet's payload within the sender buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingPacketPointer {
    pub ingress_time: Frames,
    pub payload_range: Range<usize>,
}

/// One period's worth of packets, laid out back to back in one phase of the sender buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingPackets {
    first_ingress_time: Frames,
    ptime_frames: Frames,
    payload_start: usize,
    payload_len: usize,
    count: usize,
}

impl OutgoingPackets {
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Packet time of the packets in this period, in frames.
    pub fn ptime_frames(&self) -> Frames {
        self.ptime_frames
    }

    pub fn iter(&self) -> impl Iterator<Item = OutgoingPacketPointer> + '_ {
        (0..self.count).map(|i| {
            let start = self.payload_start + i * self.payload_len;
            OutgoingPacketPointer {
                ingress_time: self.first_ingress_time + i as Frames * self.ptime_frames,
                payload_range: start..start + self.payload_len,
            }
        })
    }
}

pub struct SenderBufferConsumer {
    buffer: Arc<SharedBuffer<u8>>,
    rx: Receiver<OutgoingPackets>,
    rejected_periods: Arc<AtomicUsize>,
    max_lead_frames: Frames,
}

impl SenderBufferProducer {
    /// The number of frames that can still be written in the current period.
    pub fn free_frames(&self) -> usize {
        self.phase_frames - self.unsent_frames
    }

    pub fn channels(&self) -> usize {
        self.config.audio_format.frame_format.channels
    }

    /// Write one channel's samples for the current period, starting `offset_frames` frames into the period.
    ///
    /// Samples that don't fit into the current phase and channels outside the configured channel count are
    /// ignored; callers are expected to check [`free_frames`](Self::free_frames) and
    /// [`channels`](Self::channels) first.
    pub fn write_channel(&mut self, channel: usize, offset_frames: usize, channel_buffer: &[f32]) {
        let channels = self.channels();
        if channel >= channels {
            return;
        }

        let first_frame = self.unsent_frames + offset_frames;
        let frames = channel_buffer
            .len()
            .min(self.phase_frames.saturating_sub(first_frame));

        let bytes_per_sample = self
            .config
            .audio_format
            .frame_format
            .sample_format
            .bytes_per_sample();
        let bytes_per_frame = self.bytes_per_frame;
        let phase_offset = self.phase * self.phase_len;
        let channel_offset = channel * bytes_per_sample;

        // SAFETY: the consumer may read concurrently; unsynchronized access is an intentional trade-off,
        // see SharedBuffer. The Arc keeps the buffer alive even if the sender thread has exited. The phase
        // written here is never one the consumer is reading from, see sender_buffer_channel.
        let audio_buffer = unsafe { self.buffer.slice_mut() };

        for (frame_index, source_sample) in channel_buffer[..frames].iter().enumerate() {
            let frame_offset = (first_frame + frame_index) * bytes_per_frame;
            let start_index = phase_offset + frame_offset + channel_offset;
            let end_index = start_index + bytes_per_sample;

            self.config
                .audio_format
                .frame_format
                .sample_format
                .write_sample(*source_sample, &mut audio_buffer[start_index..end_index]);
        }
    }

    /// Write interleaved frames in the stream's wire format for the current period, starting `offset_frames`
    /// frames into the period.
    ///
    /// Bytes that don't make up a complete frame and frames that don't fit into the current phase are
    /// ignored; callers are expected to check [`free_frames`](Self::free_frames) first.
    pub fn write_raw(&mut self, offset_frames: usize, frames: &[u8]) {
        let first_frame = self.unsent_frames + offset_frames;
        let frame_count = (frames.len() / self.bytes_per_frame)
            .min(self.phase_frames.saturating_sub(first_frame));
        let start_index = self.phase * self.phase_len + first_frame * self.bytes_per_frame;
        let len = frame_count * self.bytes_per_frame;

        // SAFETY: see write_channel
        let audio_buffer = unsafe { self.buffer.slice_mut() };
        audio_buffer[start_index..start_index + len].copy_from_slice(&frames[..len]);
    }

    /// The size of one frame in the stream's wire format, in bytes.
    pub fn bytes_per_frame(&self) -> usize {
        self.bytes_per_frame
    }

    /// Hand the current period over to the sender thread.
    ///
    /// `ingress_time` is the media time of the first newly written frame, `written_frames` the number of
    /// frames written in this period. Frames that don't fill a complete packet are kept and sent with the
    /// next period.
    ///
    /// If the sender thread has not caught up yet, the period is dropped and
    /// [`SenderInternalError::SenderNotReady`] is returned.
    pub fn send_packets(
        &mut self,
        ingress_time: Frames,
        written_frames: usize,
    ) -> SenderInternalResult<()> {
        let ptime_frames = self.config.ptime_frames() as usize;
        if ptime_frames == 0 {
            return Err(SenderInternalError::InvalidPacketTime(
                self.config.packet_time.get(),
            ));
        }

        if written_frames > self.free_frames() {
            return Err(SenderInternalError::PeriodTooLong {
                frames: written_frames,
                max: self.free_frames(),
            });
        }

        let available_frames = written_frames + self.unsent_frames;
        let packets = available_frames / ptime_frames;

        if packets == 0 {
            // not enough data for a packet yet; keep collecting in the same phase
            self.unsent_frames = available_frames;
            return Ok(());
        }

        let phase_offset = self.phase * self.phase_len;
        let payload_len = ptime_frames * self.bytes_per_frame;

        let outgoing = OutgoingPackets {
            first_ingress_time: ingress_time - self.unsent_frames as Frames,
            ptime_frames: ptime_frames as Frames,
            payload_start: phase_offset,
            payload_len,
            count: packets,
        };

        match self.tx.try_send(outgoing) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                // drop this period; the phase was not handed over, so it can be reused for the next one
                self.unsent_frames = 0;
                self.rejected_periods.fetch_add(1, Ordering::Relaxed);
                return Err(SenderInternalError::SenderNotReady);
            }
            Err(TrySendError::Disconnected(_)) => return Err(SenderInternalError::SenderStopped),
        }

        let next_phase = (self.phase + 1) % self.phases;
        let spillover_frames = available_frames % ptime_frames;

        if spillover_frames > 0 {
            // copy spillover frames to the beginning of the next phase
            let start_index = phase_offset + packets * payload_len;
            let end_index = start_index + spillover_frames * self.bytes_per_frame;

            // SAFETY: see write_channel; neither the current nor the next phase is read by the consumer
            // at this point except for the packets just handed over, which end before start_index.
            unsafe {
                self.buffer
                    .slice_mut()
                    .copy_within(start_index..end_index, next_phase * self.phase_len);
            }
        }

        self.phase = next_phase;
        self.unsent_frames = spillover_frames;

        Ok(())
    }
}

impl SenderBufferConsumer {
    /// How far (in frames) a packet's ingress time can legitimately be ahead of the media clock.
    ///
    /// The producer hands over audio as it is produced, stamped at most a few periods ahead. A packet with a
    /// larger lead carries a timestamp from a time base that is no longer valid, e.g. because the media clock
    /// was stepped. This does not depend on the number of phases: the sender thread waits for packets with a
    /// smaller lead, so a larger limit would silence the sender for longer after a step.
    pub fn max_lead_frames(&self) -> Frames {
        self.max_lead_frames
    }

    /// The number of periods the producer dropped so far because the sender thread was not ready.
    pub fn rejected_periods(&self) -> usize {
        self.rejected_periods.load(Ordering::Relaxed)
    }

    /// Pointer to the shared audio buffer, for monitoring purposes.
    pub fn buffer_pointer(&self) -> AudioBufferPointer {
        self.buffer.pointer()
    }

    /// The payload bytes of an outgoing packet.
    pub fn payload(&self, range: Range<usize>) -> &[u8] {
        // SAFETY: the producer may write concurrently; unsynchronized access is an intentional trade-off,
        // see SharedBuffer. The Arc keeps the buffer alive even if the producer has been dropped.
        unsafe { &self.buffer.slice()[range] }
    }

    /// Wait for the next period's packets.
    pub fn recv(&mut self) -> SenderInternalResult<OutgoingPackets> {
        self.rx
            .recv()
            .map_err(|_| SenderInternalError::ProducerClosed)
    }

    /// Wait for the next period's packets for at most `timeout`. Returns `Ok(None)` on timeout.
    pub fn recv_timeout(
        &mut self,
        timeout: Duration,
    ) -> SenderInternalResult<Option<OutgoingPackets>> {
        match self.rx.recv_timeout(timeout) {
            Ok(packets) => Ok(Some(packets)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(SenderInternalError::ProducerClosed),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::formats::{AudioFormat, FrameFormat, SampleFormat, SampleReader};
    use crate::{legs::Legs, sender::config::SenderLeg};

    const PHASES: usize = 5;
    const PTIME_FRAMES: usize = 48;
    const BYTES_PER_FRAME: usize = 6;

    fn config() -> SenderConfig {
        SenderConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 2,
                    sample_format: SampleFormat::L24,
                },
            },
            legs: Legs::single(SenderLeg {
                target: ([239, 69, 67, 1], 5004).into(),
            }),
            packet_time: "1".parse().expect("valid packet time"),
            payload_type: 98,
            channel_labels: vec!["Left".to_owned(), "Right".to_owned()],
            rtcp: false,
            multicast_ttl: crate::socket::DEFAULT_MULTICAST_TTL,
        }
    }

    /// Sample value for the given absolute frame, so that the order of frames can be checked.
    fn sample(frame: Frames) -> f32 {
        (frame % 1000) as f32 / 1000.0
    }

    /// Write a period whose samples encode their absolute frame number on both channels.
    fn write_period(
        tx: &mut SenderBufferProducer,
        ingress_time: Frames,
        frames: usize,
    ) -> SenderInternalResult<()> {
        let samples: Vec<f32> = (0..frames as Frames)
            .map(|i| sample(ingress_time + i))
            .collect();
        tx.write_channel(0, 0, &samples);
        tx.write_channel(1, 0, &samples);
        tx.send_packets(ingress_time, frames)
    }

    /// Check that each packet's payload contains the frames its ingress time says it does.
    fn assert_payloads_match_ingress_times(rx: &SenderBufferConsumer, packets: &OutgoingPackets) {
        for packet in packets.iter() {
            let payload = rx.payload(packet.payload_range.clone());
            assert_eq!(payload.len(), PTIME_FRAMES * BYTES_PER_FRAME);
            for (i, frame) in payload.chunks(BYTES_PER_FRAME).enumerate() {
                let expected = sample(packet.ingress_time + i as Frames);
                let left: f32 = SampleFormat::L24.read_sample(&frame[..3]);
                let right: f32 = SampleFormat::L24.read_sample(&frame[3..]);
                assert!(
                    (left - expected).abs() < 1e-4 && (right - expected).abs() < 1e-4,
                    "packet at {} frame {i}: expected {expected}, got {left}/{right}",
                    packet.ingress_time
                );
            }
        }
    }

    fn ingress_times(packets: &OutgoingPackets) -> Vec<Frames> {
        packets.iter().map(|p| p.ingress_time).collect()
    }

    #[test]
    fn written_frames_are_sent_as_packets() {
        let (mut tx, mut rx) = sender_buffer_channel(config(), PHASES);

        tx.write_channel(0, 0, &[0.5; 48]);
        tx.write_channel(1, 0, &[-0.5; 48]);
        tx.send_packets(1000, 48).expect("packet queued");

        let packets = rx.recv().expect("packets received");
        assert_eq!(ingress_times(&packets), vec![1000]);
        let payload = rx.payload(packets.iter().next().expect("one packet").payload_range);
        assert_eq!(payload.len(), 48 * 2 * 3);
        assert_eq!(&payload[..3], &[0x40, 0x00, 0x00]);
        assert_eq!(&payload[3..6], &[0xC0, 0x00, 0x00]);
    }

    #[test]
    fn spillover_frames_are_sent_with_next_period() {
        let (mut tx, mut rx) = sender_buffer_channel(config(), PHASES);

        write_period(&mut tx, 1000, 100).expect("period queued");
        write_period(&mut tx, 1100, 100).expect("period queued");

        let first = rx.recv().expect("first period");
        let second = rx.recv().expect("second period");
        assert_eq!(ingress_times(&first), vec![1000, 1048]);
        assert_eq!(ingress_times(&second), vec![1096, 1144]);
        assert_payloads_match_ingress_times(&rx, &first);
        assert_payloads_match_ingress_times(&rx, &second);
    }

    #[test]
    fn periods_shorter_than_a_packet_are_collected() {
        let (mut tx, mut rx) = sender_buffer_channel(config(), PHASES);

        for i in 0..6 {
            write_period(&mut tx, 1000 + i * 16, 16).expect("period accepted");
        }

        let first = rx.recv().expect("first packet");
        let second = rx.recv().expect("second packet");
        assert_eq!(ingress_times(&first), vec![1000]);
        assert_eq!(ingress_times(&second), vec![1048]);
        assert_payloads_match_ingress_times(&rx, &first);
        assert_payloads_match_ingress_times(&rx, &second);
    }

    #[test]
    fn max_period_length_is_supported() {
        let (mut tx, mut rx) = sender_buffer_channel(config(), PHASES);

        for i in 0..2 {
            write_period(
                &mut tx,
                1000 + (i * MAX_PERIOD_FRAMES) as Frames,
                MAX_PERIOD_FRAMES,
            )
            .expect("period queued");
        }

        let first = rx.recv().expect("first period");
        let second = rx.recv().expect("second period");
        assert_eq!(first.len(), MAX_PERIOD_FRAMES / PTIME_FRAMES);
        assert_eq!(
            first.len() + second.len(),
            2 * MAX_PERIOD_FRAMES / PTIME_FRAMES
        );
        assert_payloads_match_ingress_times(&rx, &first);
        assert_payloads_match_ingress_times(&rx, &second);
    }

    #[test]
    fn too_long_period_is_rejected() {
        let (mut tx, _rx) = sender_buffer_channel(config(), PHASES);
        let frames = tx.free_frames() + 1;

        // must not panic
        let res = write_period(&mut tx, 1000, frames);
        assert!(matches!(
            res,
            Err(SenderInternalError::PeriodTooLong { .. })
        ));
    }

    #[test]
    fn full_queue_drops_period_without_overwriting_queued_ones() {
        let (mut tx, mut rx) = sender_buffer_channel(config(), PHASES);
        let queue_len = PHASES - 2;

        let mut ingress_time = 1000;
        for _ in 0..queue_len {
            write_period(&mut tx, ingress_time, 480).expect("period queued");
            ingress_time += 480;
        }

        // the sender thread has not picked anything up yet, so further periods must be dropped
        for _ in 0..2 * PHASES {
            let res = write_period(&mut tx, ingress_time, 480);
            assert!(matches!(res, Err(SenderInternalError::SenderNotReady)));
            ingress_time += 480;
        }
        // the consumer can tell how many were dropped
        assert_eq!(rx.rejected_periods(), 2 * PHASES);

        for i in 0..queue_len {
            let packets = rx.recv().expect("queued period");
            assert_eq!(packets.len(), 10);
            assert_eq!(
                packets.iter().next().map(|p| p.ingress_time),
                Some(1000 + 480 * i as Frames)
            );
            assert_payloads_match_ingress_times(&rx, &packets);
        }

        // once the sender has caught up, periods are accepted again
        write_period(&mut tx, ingress_time, 480).expect("period queued");
        let packets = rx.recv().expect("new period");
        assert_payloads_match_ingress_times(&rx, &packets);
    }

    #[test]
    fn periods_missed_by_a_late_producer_are_all_queued() {
        let (mut tx, mut rx) = sender_buffer_channel(config(), SENDER_BUFFER_PHASES);
        // the sender thread is still sending a period
        write_period(&mut tx, 1000, 144).expect("period queued");
        let in_flight = rx.recv().expect("first period");

        let ingress_time = |i: usize| 1144 + 144 * i as Frames;
        let missed = SENDER_BUFFER_PHASES - 2;
        for i in 0..missed {
            write_period(&mut tx, ingress_time(i), 144).expect("period queued");
        }

        assert_payloads_match_ingress_times(&rx, &in_flight);
        for i in 0..missed {
            let packets = rx.recv().expect("queued period");
            assert_eq!(ingress_times(&packets)[0], ingress_time(i));
            assert_payloads_match_ingress_times(&rx, &packets);
        }
        assert_eq!(rx.rejected_periods(), 0);
    }

    #[test]
    fn a_longer_queue_does_not_make_the_sender_wait_longer_after_a_clock_step() {
        let (_tx, short) = sender_buffer_channel(config(), PHASES);
        let (_tx, long) = sender_buffer_channel(config(), SENDER_BUFFER_PHASES);
        assert_eq!(short.max_lead_frames(), long.max_lead_frames());
        // less than a second
        assert!(long.max_lead_frames() < 48_000);
    }

    #[test]
    fn period_being_sent_is_not_overwritten() {
        let (mut tx, mut rx) = sender_buffer_channel(config(), PHASES);

        let mut ingress_time = 1000;
        write_period(&mut tx, ingress_time, 480).expect("period queued");
        ingress_time += 480;
        // the sender thread picks up the first period and is still sending it ...
        let in_flight = rx.recv().expect("first period");

        // ... while the producer keeps writing as fast as it can
        for _ in 0..4 * PHASES {
            write_period(&mut tx, ingress_time, 480).ok();
            ingress_time += 480;
        }

        assert_payloads_match_ingress_times(&rx, &in_flight);
    }

    #[test]
    fn producer_outlives_consumer() {
        let (mut tx, rx) = sender_buffer_channel(config(), PHASES);
        // simulates the sender thread exiting while the producer keeps writing
        drop(rx);
        let res = write_period(&mut tx, 1000, 48);
        assert!(matches!(res, Err(SenderInternalError::SenderStopped)));
    }

    #[test]
    fn consumer_outlives_producer() {
        let (mut tx, mut rx) = sender_buffer_channel(config(), PHASES);
        tx.write_channel(0, 0, &[0.25; 48]);
        tx.write_channel(1, 0, &[0.25; 48]);
        tx.send_packets(1000, 48).expect("packet queued");
        drop(tx);

        let packets = rx.recv().expect("queued packet is still delivered");
        let packet = packets.iter().next().expect("one packet");
        assert_eq!(&rx.payload(packet.payload_range)[..3], &[0x20, 0x00, 0x00]);
        assert!(rx.recv().is_err());
    }
}
