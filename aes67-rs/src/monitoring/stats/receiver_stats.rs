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
    formats::{Frames, MilliSeconds},
    legs::Leg,
    monitoring::{
        Delay, ReceiverStatsReport, Report, RxStats, Skew, StatsReport,
        stats::{Counter, REPORT_INTERVAL},
    },
    receiver::config::ReceiverConfig,
    seq_window::{Reception, SeqWindow, packet_index},
    time::{MICROS_PER_MILLI_F, MICROS_PER_SEC, MILLIS_PER_SEC_F},
    utils::AverageCalculationBuffer,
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

/// Average skew between the legs, accumulated over one report interval.
#[derive(Default)]
struct SkewStats {
    sum: i64,
    count: i64,
    since: Option<Instant>,
}

impl SkewStats {
    fn add(&mut self, frames: i64) {
        self.sum += frames;
        self.count += 1;
        self.since.get_or_insert_with(Instant::now);
    }

    fn due(&mut self) -> Option<i64> {
        let since = self.since?;
        if since.elapsed() < REPORT_INTERVAL || self.count == 0 {
            return None;
        }
        let average = self.sum / self.count;
        *self = SkewStats::default();
        Some(average)
    }
}

pub struct ReceiverStats {
    id: String,
    tx: mpsc::Sender<Report>,
    config: Option<ReceiverConfig>,
    delay_buffer: AverageCalculationBuffer<Frames>,
    measured_link_offset: AverageCalculationBuffer<Frames>,
    timestamp_offset: Option<u64>,
    muted: bool,
    buffer_address: Option<crate::buffer::AudioBufferPointer>,
    delays: VecDeque<Delay>,
    packet_counter: u64,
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
    skew: SkewStats,
}

impl ReceiverStats {
    pub fn new(id: String, _label: Option<String>, tx: mpsc::Sender<Report>) -> Self {
        Self {
            id,
            tx,
            config: None,
            buffer_address: None,
            measured_link_offset: AverageCalculationBuffer::new(vec![0; 1000].into()),
            delay_buffer: AverageCalculationBuffer::new(vec![0; 1000].into()),
            timestamp_offset: None,
            muted: false,
            delays: VecDeque::new(),
            packet_counter: 0,
            ptime_frames: 0,
            packet_size: 0,
            legs: [LegStats::new(), LegStats::new()],
            stream: SeqWindow::new(),
            stream_lost: Counter::default(),
            stream_late: Counter::default(),
            skew: SkewStats::default(),
        }
    }

    pub(crate) async fn process(&mut self, stats: RxStats) {
        match stats {
            RxStats::Started(rx_descriptor, buffer_address) => {
                self.config = Some(rx_descriptor);
                self.buffer_address = Some(buffer_address);
            }
            RxStats::BufferUnderrun => {
                // TODO: no ReceiverStatsReport variant exists yet
            }
            RxStats::InconsistentTimestamp(_) => {
                // TODO: no ReceiverStatsReport variant exists yet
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
            RxStats::MalformedRtpPacket(leg, e) => {
                debug!(
                    "{}: Received malformed rtp packet on {leg} leg: {e}",
                    self.id
                );
                // TODO publish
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
                latest_received_frame,
            } => {
                self.process_playout(ingress_time, latest_received_frame)
                    .await;
            }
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
                self.update_delays(payload_len, ingress_time, media_time_at_reception)
                    .await;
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

    async fn update_delays(
        &mut self,
        payload_len: usize,
        ingress_time: Frames,
        media_time_at_reception: Frames,
    ) {
        self.packet_counter += 1;

        let Some(config) = &self.config.clone() else {
            return;
        };

        // TODO monitor and report packet time
        let frames_in_packet = config.frames_in_buffer(payload_len);

        let delay = media_time_at_reception.saturating_sub(ingress_time);
        self.update_delay(config, delay).await;

        let network_delay = delay.saturating_sub(frames_in_packet);
        self.evaluate_network_delay(config, frames_in_packet, network_delay)
            .await;
    }

    async fn report_due_stats(&mut self) {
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

            if let (Some(frames), Some(config)) = (self.skew.due(), &self.config) {
                let millis = frames as f64 * MILLIS_PER_SEC_F as f64
                    / config.audio_format.sample_rate as f64;
                debug!(
                    "{}: Skew between legs: {frames} frames / {millis:.3} ms",
                    self.id
                );
                reports.push(ReceiverStatsReport::LegSkew {
                    receiver: self.id.clone(),
                    skew: Skew {
                        frames,
                        millis: millis as MilliSeconds,
                    },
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

    async fn update_delay(&mut self, config: &ReceiverConfig, delay: Frames) {
        let frames = delay;
        let delay = Delay {
            frames,
            millis: config.frames_to_duration(frames).as_micros() as MilliSeconds
                / MICROS_PER_MILLI_F,
        };
        while self.delays.len() >= 1000 {
            self.delays.pop_front();
        }
        self.delays.push_back(delay);
        if self.packet_counter.is_multiple_of(1000) {
            self.evaluate_delays().await;
        }
    }

    async fn evaluate_delays(&self) {
        let average = self.delays.iter().map(ToOwned::to_owned).sum::<Delay>() / self.delays.len();
        self.tx
            .send(Report::Stats(StatsReport::Receiver(
                ReceiverStatsReport::Delay {
                    receiver: self.id.clone(),
                    average,
                    delays: self.delays.clone().into(),
                },
            )))
            .await
            .ok();
    }

    async fn evaluate_network_delay(
        &mut self,
        config: &ReceiverConfig,
        frames_in_packet: Frames,
        network_delay: Frames,
    ) {
        if network_delay == 0 {
            // TODO report potential clock sync issue
        }

        if network_delay >= 2 * frames_in_packet {
            // TODO report potential network or clock issue
        }

        if let Some(average) = self.delay_buffer.update(network_delay) {
            let delay_duration = config.frames_to_duration_float(network_delay as f64);
            let micros = delay_duration.as_micros() as u64;
            let packets = average as f32 / frames_in_packet as f32;
            debug!("Network delay: {average} frames / {micros} µs / {packets:.1} packets");

            self.tx
                .send(Report::Stats(StatsReport::Receiver(
                    ReceiverStatsReport::NetworkDelay {
                        receiver: self.id.clone(),
                        delay: Delay {
                            frames: network_delay as Frames,
                            millis: delay_duration.as_micros() as MilliSeconds / MICROS_PER_MILLI_F,
                        },
                    },
                )))
                .await
                .ok();
        }
    }

    async fn process_playout(&mut self, ingress_time: Frames, latest_received_frame: Frames) {
        let Some(config) = &self.config else {
            return;
        };

        if ingress_time > latest_received_frame {
            return;
        }

        let data_ready_since = latest_received_frame - ingress_time;

        if let Some(measured_link_offset) = self.measured_link_offset.update(data_ready_since) {
            let link_offset_ms = measured_link_offset as f32 * MILLIS_PER_SEC_F
                / config.audio_format.sample_rate as f32;

            if link_offset_ms < config.link_offset.get() {
                debug!(
                    "Measured link offset: {measured_link_offset} frames / {link_offset_ms:.1} ms (ok)"
                );
            } else {
                debug!(
                    "Measured link offset: {measured_link_offset} frames / {link_offset_ms:.1} ms (too high)"
                );
            }
            self.tx
                .send(Report::Stats(StatsReport::Receiver(
                    ReceiverStatsReport::MeasuredLinkOffset {
                        receiver: self.id.clone(),
                        link_offset_frames: measured_link_offset,
                        link_offset_ms,
                    },
                )))
                .await
                .ok();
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
            }),
            rtp_offset: 0,
            channel_labels: vec!["Left".to_owned(), "Right".to_owned()],
            link_offset: "4".parse().expect("valid link offset"),
            delay_calculation_interval: None,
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
}
