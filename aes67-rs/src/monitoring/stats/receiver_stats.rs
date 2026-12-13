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
    monitoring::{Delay, ReceiverStatsReport, Report, RxStats, StatsReport},
    receiver::config::ReceiverConfig,
    time::{MICROS_PER_MILLI_F, MICROS_PER_SEC, MILLIS_PER_SEC_F},
    utils::{AverageCalculationBuffer, U16_WRAP},
};
use rtp_rs::Seq;
use std::{
    collections::{HashMap, VecDeque},
    net::IpAddr,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::mpsc;
use tracing::{debug, warn};

pub struct ReceiverStats {
    id: String,
    tx: mpsc::Sender<Report>,
    config: Option<ReceiverConfig>,
    delay_buffer: AverageCalculationBuffer<Frames>,
    measured_link_offset: AverageCalculationBuffer<Frames>,
    timestamp_offset: Option<u64>,
    skipped_packets: HashMap<Frames, Seq>,
    lost_packet_counter: usize,
    late_packet_counter: usize,
    muted: bool,
    buffer_address: Option<crate::buffer::AudioBufferPointer>,
    delays: VecDeque<Delay>,
    packet_counter: u64,
    pending_lossed_packets_detection: Option<Instant>,
    pending_late_packets_detection: Option<Instant>,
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
            skipped_packets: HashMap::new(),
            lost_packet_counter: 0,
            late_packet_counter: 0,
            muted: false,
            delays: VecDeque::new(),
            packet_counter: 0,
            pending_lossed_packets_detection: None,
            pending_late_packets_detection: None,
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
            RxStats::InconsistentTimestamp => {
                // TODO: no ReceiverStatsReport variant exists yet
            }
            RxStats::PacketReceived {
                seq,
                payload_len,
                ingress_time,
                playout_time,
                media_time_at_reception,
            } => {
                self.process_packet_reception(
                    seq,
                    payload_len,
                    ingress_time,
                    playout_time,
                    media_time_at_reception,
                )
                .await;
            }
            RxStats::OutOfOrderPacket {
                expected_timestamp,
                expected_sequence_number,
                actual_sequence_number,
            } => {
                self.process_out_of_order_packet(
                    expected_timestamp,
                    expected_sequence_number,
                    actual_sequence_number,
                )
                .await;
            }
            RxStats::MalformedRtpPacket(e) => {
                debug!("{}: Received malformed rtp packet: {e}", self.id);
                // TODO publish
            }
            RxStats::TimeTravellingPacket {
                sequence_number,
                ingress_time,
                media_time_at_reception,
            } => {
                self.process_time_travelling_packet(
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
            RxStats::PacketFromWrongSender(ip) => {
                self.process_packet_from_wrong_sender(ip).await;
            }
            RxStats::Muted(muted) => self.process_muted(muted).await,
        }
    }

    async fn process_time_travelling_packet(
        &mut self,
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
            "{}: Packet {} was received {diff} frames / {diff_usec} µs before it was sent, sender and receiver clocks must be out of sync.",
            self.id,
            u16::from(sequence_number)
        );
        // TODO collect stats + publish
    }

    async fn process_packet_reception(
        &mut self,
        seq: Seq,
        payload_len: usize,
        ingress_time: Frames,
        playout_time: Frames,
        media_time_at_reception: Frames,
    ) {
        self.packet_counter += 1;

        if media_time_at_reception > playout_time {
            let delay = media_time_at_reception - playout_time;
            self.process_late_packet(seq, ingress_time, delay).await;
        }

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

        self.skipped_packets.remove(&ingress_time);

        if let Some(pending) = &self.pending_late_packets_detection
            && pending.elapsed() >= Duration::from_secs(1)
        {
            self.tx
                .send(Report::Stats(StatsReport::Receiver(
                    ReceiverStatsReport::LatePackets {
                        receiver: self.id.clone(),
                        late_packets: self.late_packet_counter,
                        timestamp: SystemTime::now(),
                    },
                )))
                .await
                .ok();
            self.pending_late_packets_detection = None;
        }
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

        let mut missing_timestamps = vec![];

        self.skipped_packets.retain(|ts, seq| {
            let missed = ts > &ingress_time;
            if missed {
                missing_timestamps.push((*ts, *seq));
            }
            !missed
        });

        if !missing_timestamps.is_empty() {
            missing_timestamps.sort_by(|(ts_a, _), (ts_b, _)| ts_a.cmp(ts_b));
            debug!(
                "{}: Lost packets: {}",
                self.id,
                missing_timestamps
                    .iter()
                    .map(|(ts, seq)| format!("{{seq: {}, ts: {}}}", u16::from(*seq), ts))
                    .collect::<Vec<String>>()
                    .join(", ")
            );
            self.lost_packet_counter += missing_timestamps.len();
            if self.pending_lossed_packets_detection.is_none() {
                self.pending_lossed_packets_detection = Some(Instant::now());
            }
        }

        if let Some(pending) = &self.pending_lossed_packets_detection
            && pending.elapsed() >= Duration::from_secs(1)
        {
            self.tx
                .send(Report::Stats(StatsReport::Receiver(
                    ReceiverStatsReport::LostPackets {
                        receiver: self.id.clone(),
                        lost_packets: self.lost_packet_counter,
                        timestamp: SystemTime::now(),
                    },
                )))
                .await
                .ok();
            self.pending_lossed_packets_detection = None;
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

    async fn process_packet_from_wrong_sender(&self, ip: IpAddr) {
        let Some(desc) = &self.config else {
            return;
        };
        debug!(
            "{}: Received packet from wrong sender: {} (expected {})",
            self.id, ip, desc.legs.primary.origin_ip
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

    async fn process_late_packet(&mut self, seq: Seq, timestamp: Frames, delay: Frames) {
        let Some(desc) = &self.config else {
            return;
        };

        let delay_usec = desc.frames_to_duration(delay).as_micros();
        debug!(
            "{}: Late packet: {{seq: {}, ts: {}}} (received {} frames / {} µs after playout time)",
            self.id,
            u16::from(seq),
            timestamp,
            delay,
            delay_usec
        );
        self.late_packet_counter += 1;
        if self.pending_late_packets_detection.is_none() {
            self.pending_late_packets_detection = Some(Instant::now());
        }
    }

    async fn process_out_of_order_packet(
        &mut self,
        expected_timestamp: Frames,
        expected_sequence_number: Seq,
        actual_sequence_number: Seq,
    ) {
        if actual_sequence_number > expected_sequence_number {
            let diff = (actual_sequence_number - expected_sequence_number) as u32;
            for i in 0..diff {
                let skipped_timestamp = expected_timestamp + i as u64;
                self.skipped_packets.insert(
                    skipped_timestamp,
                    expected_sequence_number + (i % U16_WRAP) as u16,
                );
            }
        }
    }
}
