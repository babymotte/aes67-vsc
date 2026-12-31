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
    formats::Frames,
    legs::Leg,
    monitoring::{
        Delay, ReceiverStatsReport, Report, RxStats, Skew, StatsReport,
        stats::{Counter, REPORT_INTERVAL, delay_counter::DelayCounter},
    },
    receiver::config::ReceiverConfig,
    seq_window::{Reception, SeqWindow, packet_index},
    time::MICROS_PER_SEC,
};
use rtp_rs::Seq;
use std::{
    collections::VecDeque,
    net::IpAddr,
    time::{Instant, SystemTime},
};
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// Packets missing for this many sequence numbers on a single leg count as lost.
const LEG_WINDOW: usize = 64;
/// Packets missing for this many sequence numbers on all legs count as lost. This must cover the skew
/// between the legs of a redundant stream, otherwise packets arriving on the slower leg would be
/// counted as lost although they arrived in time: 1024 packets are 128 ms at the smallest packet time
/// of 125 µs.
const STREAM_WINDOW: usize = 1024;
/// How many report intervals the required link offset looks back: single packets that are delayed more
/// than the others are rare, but the link offset has to cover them too.
const REQUIRED_LINK_OFFSET_INTERVALS: usize = 10;
/// The most playouts without data that wait for the missing packet to arrive.
const MAX_FAILED_PLAYOUTS: usize = 64;

struct LegStats {
    window: SeqWindow<LEG_WINDOW>,
    lost: Counter,
    late: Counter,
    up: bool,
}

impl LegStats {
    fn new() -> Self {
        LegStats {
            window: SeqWindow::new(),
            lost: Counter::default(),
            late: Counter::default(),
            up: false,
        }
    }
}

/// Values accumulated over one report interval.
#[derive(Default)]
struct IntervalStats {
    sum: i64,
    count: i64,
    max: i64,
    since: Option<Instant>,
}

impl IntervalStats {
    fn add(&mut self, value: i64) {
        self.max = if self.count == 0 {
            value
        } else {
            self.max.max(value)
        };
        self.sum += value;
        self.count += 1;
        self.since.get_or_insert_with(Instant::now);
    }

    /// The average and the maximum of the values, once per report interval.
    fn due(&mut self) -> Option<(i64, i64)> {
        let since = self.since?;
        if since.elapsed() < REPORT_INTERVAL || self.count == 0 {
            return None;
        }
        let values = (self.sum / self.count, self.max);
        *self = IntervalStats::default();
        Some(values)
    }
}

/// The maximum over the last [`REQUIRED_LINK_OFFSET_INTERVALS`] report intervals.
#[derive(Default)]
struct RecentMax {
    current: IntervalStats,
    previous: VecDeque<i64>,
}

impl RecentMax {
    fn add(&mut self, value: i64) {
        self.current.add(value);
    }

    /// The maximum, once per report interval.
    fn due(&mut self) -> Option<i64> {
        let (_, max) = self.current.due()?;
        if self.previous.len() == REQUIRED_LINK_OFFSET_INTERVALS {
            self.previous.pop_front();
        }
        self.previous.push_back(max);
        self.previous.iter().max().copied()
    }
}

/// A playout that did not find all its data.
struct FailedPlayout {
    last_read_frame: Frames,
    required_link_offset: i64,
}

pub struct ReceiverStats {
    id: String,
    tx: mpsc::Sender<Report>,
    config: Option<ReceiverConfig>,
    timestamp_offset: Option<u64>,
    muted: bool,
    buffer_address: Option<crate::buffer::AudioBufferPointer>,
    /// From a packet's timestamp to its arrival.
    delay: IntervalStats,
    /// The delays of all packets of the stream.
    delays: DelayCounter,
    /// From the sampling of a packet's last frame to its arrival.
    network_delay: IntervalStats,
    /// The link offset each packet and each playout needed. A packet needs its delay, otherwise it counts
    /// as late. A playout may need more, if it reads its data ahead of the playout time.
    required_link_offset: RecentMax,
    /// Playouts whose missing data has not arrived (yet), oldest first.
    failed_playouts: VecDeque<FailedPlayout>,
    ptime_frames: Frames,
    packet_size: usize,
    /// Per-leg statistics, indexed by [`Leg::index`].
    legs: [LegStats; 2],
    /// The stream as a whole, i.e. the first copy of each packet, whichever leg it arrived on. Stores
    /// the leg and arrival time of the first copy to measure the skew between the legs. Packets are
    /// identified by their position in the stream, see [`packet_index`]: some senders number the legs
    /// differently.
    stream: SeqWindow<STREAM_WINDOW, (Leg, Frames)>,
    stream_lost: Counter,
    stream_late: Counter,
    /// Packets that were discarded because of their content.
    invalid: Counter,
    skew: IntervalStats,
}

impl ReceiverStats {
    pub fn new(id: String, _label: Option<String>, tx: mpsc::Sender<Report>) -> Self {
        Self {
            id,
            tx,
            config: None,
            buffer_address: None,
            timestamp_offset: None,
            muted: false,
            delay: IntervalStats::default(),
            delays: DelayCounter::new(),
            network_delay: IntervalStats::default(),
            required_link_offset: RecentMax::default(),
            failed_playouts: VecDeque::new(),
            ptime_frames: 0,
            packet_size: 0,
            legs: [LegStats::new(), LegStats::new()],
            stream: SeqWindow::new(),
            stream_lost: Counter::default(),
            stream_late: Counter::default(),
            invalid: Counter::default(),
            skew: IntervalStats::default(),
        }
    }

    pub(crate) async fn process(&mut self, stats: RxStats) {
        match stats {
            RxStats::Started(rx_descriptor, buffer_address) => {
                self.config = Some(rx_descriptor);
                self.buffer_address = Some(buffer_address);
            }
            RxStats::Reconfigured(config) => {
                let sources_changed = self
                    .config
                    .as_ref()
                    .is_none_or(|current| current.legs != config.legs);
                if sources_changed {
                    // a different stream: what was tracked of the old one says nothing about it
                    self.timestamp_offset = None;
                    self.legs = [LegStats::new(), LegStats::new()];
                    self.stream = SeqWindow::new();
                    self.reset_required_link_offset();
                    self.delays = DelayCounter::new();
                }
                self.config = Some(config);
            }
            RxStats::BufferUnderrun => {
                // TODO: no ReceiverStatsReport variant exists yet
            }
            RxStats::InconsistentTimestamp(_) => {
                self.invalid.add(1);
                self.report_invalid_packets().await;
            }
            RxStats::PacketReceived {
                leg,
                seq,
                payload_len,
                packet_size,
                ingress_time,
                playout_time,
                media_time_at_reception,
            } => {
                self.process_packet_size(payload_len, packet_size).await;
                self.process_packet_reception(
                    leg,
                    seq,
                    payload_len,
                    ingress_time,
                    playout_time,
                    media_time_at_reception,
                )
                .await;
            }
            RxStats::PacketsUnmeasured(packets) => self.delays.add_unmeasured(packets),
            RxStats::MalformedRtpPacket(leg, e) => {
                debug!(
                    "{}: Received malformed rtp packet on {leg} leg: {e}",
                    self.id
                );
                self.invalid.add(1);
                self.report_invalid_packets().await;
            }
            RxStats::TimeTravellingPacket {
                leg,
                sequence_number,
                ingress_time,
                media_time_at_reception,
            } => {
                self.process_time_travelling_packet(
                    leg,
                    sequence_number,
                    ingress_time,
                    media_time_at_reception,
                )
                .await;
            }
            RxStats::Playout {
                ingress_time,
                buffer_size,
                latest_received_frame,
            } => self.process_playout(ingress_time, buffer_size, latest_received_frame),
            RxStats::Stopped => {
                // TODO
            }
            RxStats::MediaClockOffsetChanged(offset, rtp_timestamp) => {
                self.process_media_clock_offset_change(offset, rtp_timestamp)
                    .await;
            }
            RxStats::PacketFromWrongSender(leg, ip) => {
                self.process_packet_from_wrong_sender(leg, ip).await;
            }
            RxStats::Muted(muted) => self.process_muted(muted).await,
            RxStats::LegStatus { leg, up } => self.process_leg_status(leg, up).await,
            RxStats::RtcpSender { leg, sender } => {
                self.tx
                    .send(Report::Stats(StatsReport::Receiver(
                        ReceiverStatsReport::RtcpSender {
                            receiver: self.id.clone(),
                            leg,
                            sender,
                        },
                    )))
                    .await
                    .ok();
            }
        }
    }

    /// Reported on their own: a stream may consist of nothing but invalid packets.
    async fn report_invalid_packets(&mut self) {
        if let Some(invalid_packets) = self.invalid.due() {
            self.tx
                .send(Report::Stats(StatsReport::Receiver(
                    ReceiverStatsReport::InvalidPackets {
                        receiver: self.id.clone(),
                        invalid_packets,
                        timestamp: SystemTime::now(),
                    },
                )))
                .await
                .ok();
        }
    }

    fn is_redundant(&self) -> bool {
        self.config
            .as_ref()
            .is_some_and(|config| config.legs.is_redundant())
    }

    async fn process_packet_size(&mut self, payload_len: usize, packet_size: usize) {
        if packet_size == self.packet_size {
            return;
        }
        let Some(config) = &self.config else {
            return;
        };
        let ptime_frames = config.frames_in_buffer(payload_len);
        debug!(
            "{}: Packet time changed from {} to {ptime_frames} frames, packet size from {} to {packet_size} bytes",
            self.id, self.ptime_frames, self.packet_size
        );
        self.ptime_frames = ptime_frames;
        self.packet_size = packet_size;
        self.tx
            .send(Report::Stats(StatsReport::Receiver(
                ReceiverStatsReport::PacketTimeChanged {
                    receiver: self.id.clone(),
                    ptime_frames,
                    packet_size,
                },
            )))
            .await
            .ok();
    }

    async fn process_time_travelling_packet(
        &mut self,
        leg: Leg,
        sequence_number: Seq,
        ingress_time: u64,
        media_time_at_reception: u64,
    ) {
        let Some(desc) = &self.config else {
            return;
        };
        let diff = ingress_time - media_time_at_reception;
        let diff_usec =
            (diff as f64 * MICROS_PER_SEC as f64 / desc.audio_format.sample_rate as f64) as u64;
        debug!(
            "{}: Packet {} on {leg} leg was received {diff} frames / {diff_usec} µs before it was sent, sender and receiver clocks must be out of sync.",
            self.id,
            u16::from(sequence_number)
        );
        // TODO collect stats + publish
    }

    async fn process_packet_reception(
        &mut self,
        leg: Leg,
        seq: Seq,
        payload_len: usize,
        ingress_time: Frames,
        playout_time: Frames,
        media_time_at_reception: Frames,
    ) {
        let late = media_time_at_reception > playout_time;
        if late {
            self.log_late_packet(
                leg,
                seq,
                ingress_time,
                media_time_at_reception - playout_time,
            );
        }

        let leg_stats = &mut self.legs[leg.index()];
        let (_, lost) = leg_stats.window.receive(seq.into(), ());
        leg_stats.lost.add(lost);
        if late {
            leg_stats.late.add(1);
        }

        let packet_index = self
            .config
            .as_ref()
            .and_then(|config| packet_index(ingress_time, config.frames_in_buffer(payload_len)));
        if let Some(packet_index) = packet_index {
            self.process_stream_reception(
                leg,
                packet_index,
                payload_len,
                ingress_time,
                media_time_at_reception,
                late,
            )
            .await;
        }

        self.report_due_stats().await;
    }

    /// Account for a packet of the stream as a whole, whichever leg it arrived on.
    async fn process_stream_reception(
        &mut self,
        leg: Leg,
        packet_index: u16,
        payload_len: usize,
        ingress_time: Frames,
        media_time_at_reception: Frames,
        late: bool,
    ) {
        let (reception, lost) = self
            .stream
            .receive(packet_index, (leg, media_time_at_reception));
        self.stream_lost.add(lost);

        match reception {
            Reception::First => {
                if late {
                    self.stream_late.add(1);
                }
                // delays are those of the copy that is actually played out
                self.update_delays(payload_len, ingress_time, media_time_at_reception);
                self.resolve_failed_playouts(payload_len, ingress_time);
            }
            Reception::Duplicate((first_leg, first_arrival)) if first_leg != leg => {
                let secondary_later = media_time_at_reception as i64 - first_arrival as i64;
                self.skew.add(match first_leg {
                    Leg::Primary => secondary_later,
                    Leg::Secondary => -secondary_later,
                });
            }
            Reception::Duplicate(_) | Reception::Outdated => {}
        }
    }

    fn update_delays(
        &mut self,
        payload_len: usize,
        ingress_time: Frames,
        media_time_at_reception: Frames,
    ) {
        let Some(config) = &self.config else {
            return;
        };
        // negative if the packet arrived before its timestamp, i.e. the sender's clock or timestamps
        // are ahead of the local media clock
        let delay = media_time_at_reception as i64 - ingress_time as i64;
        self.delay.add(delay);
        self.delays
            .add(delay, config.audio_format.sample_rate.into());
        self.required_link_offset.add(delay);
        // a packet cannot be sent before its last frame was sampled
        self.network_delay
            .add(delay - config.frames_in_buffer(payload_len) as i64);
    }

    async fn report_due_stats(&mut self) {
        self.report_invalid_packets().await;
        let now = SystemTime::now();
        let mut reports = vec![];

        if let Some(lost_packets) = self.stream_lost.due() {
            reports.push(ReceiverStatsReport::LostPackets {
                receiver: self.id.clone(),
                leg: None,
                lost_packets,
                timestamp: now,
            });
        }
        if let Some(late_packets) = self.stream_late.due() {
            reports.push(ReceiverStatsReport::LatePackets {
                receiver: self.id.clone(),
                leg: None,
                late_packets,
                timestamp: now,
            });
        }

        // for a single leg these are the same as the stream's numbers
        if self.is_redundant() {
            for leg in [Leg::Primary, Leg::Secondary] {
                let stats = &mut self.legs[leg.index()];
                if let Some(lost_packets) = stats.lost.due() {
                    reports.push(ReceiverStatsReport::LostPackets {
                        receiver: self.id.clone(),
                        leg: Some(leg),
                        lost_packets,
                        timestamp: now,
                    });
                }
                if let Some(late_packets) = stats.late.due() {
                    reports.push(ReceiverStatsReport::LatePackets {
                        receiver: self.id.clone(),
                        leg: Some(leg),
                        late_packets,
                        timestamp: now,
                    });
                }
            }

            if let (Some((frames, _)), Some(config)) = (self.skew.due(), &self.config) {
                let skew = Skew::from_frames(frames, config.audio_format.sample_rate);
                debug!(
                    "{}: Skew between legs: {frames} frames / {:.3} ms",
                    self.id, skew.millis
                );
                reports.push(ReceiverStatsReport::LegSkew {
                    receiver: self.id.clone(),
                    skew,
                });
            }
        }

        if let Some(config) = &self.config {
            let sample_rate = config.audio_format.sample_rate;
            if let Some((average, _)) = self.delay.due() {
                reports.push(ReceiverStatsReport::Delay {
                    receiver: self.id.clone(),
                    delay: Delay::from_frames(average, sample_rate),
                });
            }
            if let Some(histogram) = self.delays.due() {
                reports.push(ReceiverStatsReport::DelayHistogram {
                    receiver: self.id.clone(),
                    histogram,
                });
            }
            if let Some((average, _)) = self.network_delay.due() {
                reports.push(ReceiverStatsReport::NetworkDelay {
                    receiver: self.id.clone(),
                    delay: Delay::from_frames(average, sample_rate),
                });
            }
            if let Some(max) = self.required_link_offset.due() {
                let link_offset = Delay::from_frames(max.max(0), sample_rate);
                debug!(
                    "{}: Required link offset: {} frames / {:.2} ms (configured {:.2} ms)",
                    self.id,
                    link_offset.frames,
                    link_offset.millis,
                    config.link_offset.get()
                );
                reports.push(ReceiverStatsReport::RequiredLinkOffset {
                    receiver: self.id.clone(),
                    link_offset,
                });
            }
        }

        for report in reports {
            self.tx
                .send(Report::Stats(StatsReport::Receiver(report)))
                .await
                .ok();
        }
    }

    async fn process_leg_status(&mut self, leg: Leg, up: bool) {
        let stats = &mut self.legs[leg.index()];
        stats.up = up;
        if !up {
            // packets missing during an outage are not counted as lost, the outage itself is reported
            stats.window.reset();
            if self.legs.iter().all(|it| !it.up) {
                self.stream.reset();
            }
        }
        self.tx
            .send(Report::Stats(StatsReport::Receiver(
                ReceiverStatsReport::LegStatus {
                    receiver: self.id.clone(),
                    leg,
                    up,
                },
            )))
            .await
            .ok();
    }

    /// Forget the link offset required so far, it says nothing about the packets to come.
    fn reset_required_link_offset(&mut self) {
        self.required_link_offset = RecentMax::default();
        self.failed_playouts.clear();
    }

    /// How much of the link offset a playout did not need: the frames received beyond the last one it
    /// read. With a link offset smaller by that, the playout would still have found all its data. If
    /// frames were missing, the link offset would have had to be larger by that many.
    fn process_playout(
        &mut self,
        ingress_time: Frames,
        buffer_size: usize,
        latest_received_frame: Frames,
    ) {
        let Some(config) = &self.config else {
            return;
        };
        let last_read_frame = ingress_time + buffer_size as Frames - 1;
        let spare = latest_received_frame as i64 - last_read_frame as i64;
        let required_link_offset = config.frames_in_link_offset() as i64 - spare;
        if spare >= 0 {
            self.required_link_offset.add(required_link_offset);
        } else if latest_received_frame > 0 {
            // whether a larger link offset would have helped is only known once the data arrives: during
            // an outage it never does
            if self.failed_playouts.len() == MAX_FAILED_PLAYOUTS {
                self.failed_playouts.pop_front();
            }
            self.failed_playouts.push_back(FailedPlayout {
                last_read_frame,
                required_link_offset,
            });
        }
    }

    /// Account for the playouts that were waiting for the packet that has just arrived. Those waiting for
    /// earlier data are dropped: it was lost, no link offset would have helped.
    fn resolve_failed_playouts(&mut self, payload_len: usize, ingress_time: Frames) {
        let Some(config) = &self.config else {
            return;
        };
        let packet_end = ingress_time + config.frames_in_buffer(payload_len);
        while let Some(playout) = self
            .failed_playouts
            .pop_front_if(|it| it.last_read_frame < packet_end)
        {
            if playout.last_read_frame >= ingress_time {
                self.required_link_offset.add(playout.required_link_offset);
            }
        }
    }

    async fn process_media_clock_offset_change(&mut self, offset: u64, rtp_timestamp: u32) {
        debug!("Calibrating timestamp offset at RTP timestamp {rtp_timestamp}");

        let needs_update = if let Some(previous_offset) = self.timestamp_offset {
            if previous_offset != offset {
                warn!(
                    "{}: RTP timestamp offset changed from {previous_offset} to {offset}, this may lead to audio interruptions",
                    self.id
                );
                true
            } else {
                debug!("Offset did not change ({offset})");
                false
            }
        } else {
            debug!("Offset: {offset}");
            true
        };

        if needs_update {
            // packet positions are relative to the offset, the old ones are meaningless now
            self.stream.reset();
            self.reset_required_link_offset();
            self.delays = DelayCounter::new();
            self.timestamp_offset = Some(offset);
            self.tx
                .send(Report::Stats(crate::monitoring::StatsReport::Receiver(
                    ReceiverStatsReport::MediaClockOffsetChanged {
                        receiver: self.id.clone(),
                        offset,
                    },
                )))
                .await
                .ok();
        }
    }

    async fn process_packet_from_wrong_sender(&self, leg: Leg, ip: IpAddr) {
        let Some(desc) = &self.config else {
            return;
        };
        let expected = desc.legs.get(leg).map(|it| it.origin_ip);
        debug!(
            "{}: Received packet from wrong sender on {leg} leg: {} (expected {:?})",
            self.id, ip, expected
        );
        // TODO collect stats + publish
    }

    async fn process_muted(&mut self, muted: bool) {
        let already_muted = self.muted;
        if already_muted != muted {
            self.muted = muted;
            self.tx
                .send(Report::Stats(StatsReport::Receiver(
                    ReceiverStatsReport::Muted {
                        receiver: self.id.clone(),
                        muted,
                    },
                )))
                .await
                .ok();
        }
    }

    fn log_late_packet(&self, leg: Leg, seq: Seq, timestamp: Frames, delay: Frames) {
        let Some(desc) = &self.config else {
            return;
        };

        let delay_usec = desc.frames_to_duration(delay).as_micros();
        debug!(
            "{}: Late packet on {leg} leg: {{seq: {}, ts: {}}} (received {} frames / {} µs after playout time)",
            self.id,
            u16::from(seq),
            timestamp,
            delay,
            delay_usec
        );
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        buffer::AudioBufferPointer,
        formats::{AudioFormat, FrameFormat, SampleFormat},
        legs::Legs,
        receiver::config::ReceiverLeg,
    };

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

    /// A stereo L24 packet of `frames` frames with a 12 byte RTP header.
    fn packet(seq: u16, ingress_time: Frames, frames: usize) -> RxStats {
        RxStats::PacketReceived {
            leg: Leg::Primary,
            seq: seq.into(),
            payload_len: frames * 6,
            packet_size: 12 + frames * 6,
            ingress_time,
            playout_time: ingress_time + 192,
            media_time_at_reception: ingress_time + 48,
        }
    }

    #[tokio::test]
    async fn delays_of_early_packets_are_negative() {
        let (tx, _rx) = mpsc::channel(1024);
        let mut stats = ReceiverStats::new("rx".to_owned(), None, tx);
        stats
            .process(RxStats::Started(config(), AudioBufferPointer::new(0, 0)))
            .await;

        let early = |seq: u16, ingress_time: Frames, arrival: Frames| RxStats::PacketReceived {
            leg: Leg::Primary,
            seq: seq.into(),
            payload_len: 48 * 6,
            packet_size: 12 + 48 * 6,
            ingress_time,
            playout_time: ingress_time + 192,
            media_time_at_reception: arrival,
        };
        // 10 frames before its timestamp, and 30 frames after it
        stats.process(early(0, 48_000, 47_990)).await;
        stats.process(early(1, 48_048, 48_078)).await;

        assert_eq!(stats.delay.sum, 20);
        assert_eq!(stats.delay.count, 2);
        // minus the 48 frames of the packet
        assert_eq!(stats.network_delay.sum, 20 - 2 * 48);
    }

    #[tokio::test]
    async fn required_link_offset_is_the_largest_one_needed() {
        let (tx, _rx) = mpsc::channel(1024);
        let mut stats = ReceiverStats::new("rx".to_owned(), None, tx);
        stats
            .process(RxStats::Started(config(), AudioBufferPointer::new(0, 0)))
            .await;
        // 4 ms
        let configured = 192;

        let playout = |ingress_time: Frames, latest_received_frame: Frames| RxStats::Playout {
            ingress_time,
            buffer_size: 96,
            latest_received_frame,
        };
        // 100 frames received beyond the last one read
        stats.process(playout(10_000, 10_000 + 95 + 100)).await;
        // just enough
        stats.process(playout(10_096, 10_096 + 95)).await;
        assert_eq!(stats.required_link_offset.current.max, configured);

        // received data ahead of the media clock: less is needed than configured
        let mut stats = ReceiverStats::new("rx".to_owned(), None, mpsc::channel(1).0);
        stats
            .process(RxStats::Started(config(), AudioBufferPointer::new(0, 0)))
            .await;
        stats.process(playout(10_000, 10_000 + 95 + 100)).await;
        assert_eq!(stats.required_link_offset.current.max, configured - 100);
    }

    async fn started() -> ReceiverStats {
        let mut stats = ReceiverStats::new("rx".to_owned(), None, mpsc::channel(1024).0);
        stats
            .process(RxStats::Started(config(), AudioBufferPointer::new(0, 0)))
            .await;
        stats
    }

    /// A packet of 48 frames that arrives `delay` frames after its timestamp.
    fn delayed_packet(seq: u16, ingress_time: Frames, delay: Frames) -> RxStats {
        RxStats::PacketReceived {
            leg: Leg::Primary,
            seq: seq.into(),
            payload_len: 48 * 6,
            packet_size: 12 + 48 * 6,
            ingress_time,
            playout_time: ingress_time + 192,
            media_time_at_reception: ingress_time + delay,
        }
    }

    #[tokio::test]
    async fn required_link_offset_covers_late_packets_no_playout_missed() {
        let mut stats = started().await;
        stats.process(delayed_packet(0, 48_000, 50)).await;
        stats.process(delayed_packet(1, 48_048, 200)).await;
        stats.process(delayed_packet(2, 48_096, 160)).await;
        // the playout found all its data and 100 frames more
        stats
            .process(RxStats::Playout {
                ingress_time: 47_900,
                buffer_size: 144,
                latest_received_frame: 48_143,
            })
            .await;
        assert_eq!(stats.stream_late.total, 1);
        assert_eq!(stats.required_link_offset.current.max, 200);
    }

    #[tokio::test]
    async fn delays_are_reported_as_histogram_and_start_over_with_a_new_source() {
        let (tx, mut rx) = mpsc::channel(1024);
        let mut stats = ReceiverStats::new("rx".to_owned(), None, tx);
        stats
            .process(RxStats::Started(config(), AudioBufferPointer::new(0, 0)))
            .await;
        stats.process(delayed_packet(0, 48_000, 48)).await;
        // the same packet again does not count
        stats.process(delayed_packet(0, 48_000, 90)).await;
        stats.process(RxStats::PacketsUnmeasured(2)).await;
        tokio::time::sleep(REPORT_INTERVAL).await;
        stats.process(delayed_packet(1, 48_048, 200)).await;

        let mut histogram = None;
        while let Ok(report) = rx.try_recv() {
            if let Report::Stats(StatsReport::Receiver(ReceiverStatsReport::DelayHistogram {
                histogram: it,
                ..
            })) = report
            {
                histogram = Some(it);
            }
        }
        let histogram = histogram.expect("histogram reported");
        assert_eq!(histogram.bins, [(9, 1), (41, 1)]);
        assert_eq!(histogram.unmeasured, 2);

        let mut other = config();
        other.legs.primary.source = ([239, 69, 67, 2], 5004).into();
        stats.process(RxStats::Reconfigured(other)).await;
        stats.delays.add(48, 48_000);
        tokio::time::sleep(REPORT_INTERVAL).await;
        let histogram = stats.delays.due().expect("due");
        assert_eq!(histogram.bins, [(9, 1)]);
    }

    #[tokio::test]
    async fn failed_playouts_count_once_their_data_arrives() {
        let failed = |last_read_frame: Frames, latest_received_frame: Frames| RxStats::Playout {
            ingress_time: last_read_frame - 95,
            buffer_size: 96,
            latest_received_frame,
        };

        let mut stats = started().await;
        stats.process(delayed_packet(0, 48_000, 50)).await;
        // 40 frames are missing
        stats.process(failed(48_087, 48_047)).await;
        assert_eq!(stats.required_link_offset.current.max, 50);
        stats.process(delayed_packet(1, 48_048, 50)).await;
        assert_eq!(stats.required_link_offset.current.max, 192 + 40);

        // an outage: the missing data never arrives
        let mut stats = started().await;
        stats.process(delayed_packet(0, 48_000, 50)).await;
        for i in 1..=200 {
            stats.process(failed(48_047 + i * 96, 48_047)).await;
        }
        assert_eq!(stats.failed_playouts.len(), MAX_FAILED_PLAYOUTS);
        stats.process(delayed_packet(1, 96_000, 50)).await;
        assert!(stats.failed_playouts.is_empty());
        assert_eq!(stats.required_link_offset.current.max, 50);
    }

    #[test]
    fn required_link_offset_is_held_for_some_intervals() {
        let mut required = RecentMax::default();
        let mut interval = |value| {
            required.add(value);
            required.current.since = Instant::now().checked_sub(REPORT_INTERVAL);
            required.due()
        };
        assert_eq!(interval(200), Some(200));
        for _ in 1..REQUIRED_LINK_OFFSET_INTERVALS {
            assert_eq!(interval(50), Some(200));
        }
        assert_eq!(interval(50), Some(50));
    }

    #[tokio::test]
    async fn packet_time_is_reported_when_it_changes() {
        let (tx, mut rx) = mpsc::channel(1024);
        let mut stats = ReceiverStats::new("rx".to_owned(), None, tx);
        stats
            .process(RxStats::Started(config(), AudioBufferPointer::new(0, 0)))
            .await;

        stats.process(packet(0, 48_000, 48)).await;
        stats.process(packet(1, 48_048, 48)).await;
        stats.process(packet(2, 48_096, 6)).await;
        drop(stats);

        let mut changes = Vec::new();
        while let Some(report) = rx.recv().await {
            if let Report::Stats(StatsReport::Receiver(ReceiverStatsReport::PacketTimeChanged {
                ptime_frames,
                packet_size,
                ..
            })) = report
            {
                changes.push((ptime_frames, packet_size));
            }
        }
        assert_eq!(changes, [(48, 300), (6, 48)]);
    }

    #[tokio::test]
    async fn invalid_packets_are_reported_without_any_valid_one() {
        let (tx, mut rx) = mpsc::channel(1024);
        let mut stats = ReceiverStats::new("rx".to_owned(), None, tx);
        let malformed = || RxStats::MalformedRtpPacket(Leg::Primary, "too short".to_owned());
        stats.process(malformed()).await;
        stats
            .process(RxStats::InconsistentTimestamp(Leg::Primary))
            .await;
        // not more often than once per interval
        assert!(rx.try_recv().is_err());
        stats.invalid.changed_since = Instant::now().checked_sub(REPORT_INTERVAL);
        stats.process(malformed()).await;
        assert!(matches!(
            rx.try_recv(),
            Ok(Report::Stats(StatsReport::Receiver(
                ReceiverStatsReport::InvalidPackets {
                    invalid_packets: 3,
                    ..
                }
            )))
        ));
    }
}
