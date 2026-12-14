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
    formats::{Frames, FramesPerSecond},
    legs::Leg,
    monitoring::{
        Report, SendOutcome, SenderCounter, SenderStatsReport, StatsReport, TransmitDelay, TxStats,
        stats::{Counter, REPORT_INTERVAL},
    },
    time::{MILLIS_PER_SEC_F, Time},
};
use std::time::{Instant, SystemTime};
use tokio::sync::mpsc;
use tracing::debug;

/// What happened to the packets of one leg.
#[derive(Default)]
struct LegCounters {
    sent: Counter,
    dropped: Counter,
    failed: Counter,
}

/// Send timing, accumulated over one report interval.
#[derive(Default)]
struct Timing {
    delay_sum: i64,
    delay_max: i64,
    count: i64,
    max_send_duration_us: u64,
    since: Option<Instant>,
}

impl Timing {
    fn add(&mut self, delay_frames: i64, send_duration_us: u64) {
        if self.count == 0 {
            self.delay_max = delay_frames;
        }
        self.delay_sum += delay_frames;
        self.delay_max = self.delay_max.max(delay_frames);
        self.count += 1;
        self.max_send_duration_us = self.max_send_duration_us.max(send_duration_us);
        self.since.get_or_insert_with(Instant::now);
    }

    /// The average and maximum delay in frames and the maximum send duration, if due to be reported.
    fn due(&mut self) -> Option<(f64, i64, u64)> {
        let since = self.since?;
        if since.elapsed() < REPORT_INTERVAL || self.count == 0 {
            return None;
        }
        let due = (
            self.delay_sum as f64 / self.count as f64,
            self.delay_max,
            self.max_send_duration_us,
        );
        *self = Timing::default();
        Some(due)
    }
}

pub struct SenderStats {
    id: String,
    tx: mpsc::Sender<Report>,
    sample_rate: Option<FramesPerSecond>,
    ptime_frames: Frames,
    packet_size: usize,
    /// The ingress time the next packet should have if the audio is continuous.
    expected_next_ingress_time: Option<Frames>,
    /// Indexed by [`Leg::index`].
    legs: [LegCounters; 2],
    gaps: Counter,
    discarded: Counter,
    rejected: Counter,
    timing: Timing,
}

impl SenderStats {
    pub fn new(id: String, tx: mpsc::Sender<Report>) -> Self {
        Self {
            id,
            tx,
            sample_rate: None,
            ptime_frames: 0,
            packet_size: 0,
            expected_next_ingress_time: None,
            legs: Default::default(),
            gaps: Counter::default(),
            discarded: Counter::default(),
            rejected: Counter::default(),
            timing: Timing::default(),
        }
    }

    pub(crate) async fn process(&mut self, stats: TxStats) {
        match stats {
            TxStats::Started(config) => {
                self.sample_rate = Some(config.audio_format.sample_rate);
            }
            TxStats::PacketSent {
                ptime_frames,
                packet_size,
                ingress_time,
                seq: _,
                timing,
                legs,
            } => {
                self.process_packet_sent(ptime_frames, packet_size, ingress_time, timing, legs)
                    .await;
            }
            TxStats::PacketsDiscarded(count) => self.discarded.add(count),
            TxStats::PeriodsRejected(count) => self.rejected.add(count),
            TxStats::LegStatus { leg, up } => {
                self.send(SenderStatsReport::LegStatus {
                    sender: self.id.clone(),
                    leg,
                    up,
                })
                .await;
            }
            TxStats::RtcpReceiver { leg, receiver } => {
                self.send(SenderStatsReport::RtcpReceiver {
                    sender: self.id.clone(),
                    leg,
                    receiver,
                })
                .await;
            }
            TxStats::RtcpReceiverGone { leg, ssrc } => {
                self.send(SenderStatsReport::RtcpReceiverGone {
                    sender: self.id.clone(),
                    leg,
                    ssrc,
                })
                .await;
            }
        }
        self.report_due_stats().await;
    }

    async fn process_packet_sent(
        &mut self,
        ptime_frames: Frames,
        packet_size: usize,
        ingress_time: Frames,
        timing: Option<(Time, Time)>,
        legs: [Option<(Leg, SendOutcome)>; 2],
    ) {
        if self.ptime_frames != ptime_frames || self.packet_size != packet_size {
            debug!(
                "{}: Packet time changed from {} to {} frames, packet size from {} to {} bytes",
                self.id, self.ptime_frames, ptime_frames, self.packet_size, packet_size
            );
            self.ptime_frames = ptime_frames;
            self.packet_size = packet_size;
            self.send(SenderStatsReport::PacketTimeChanged {
                sender: self.id.clone(),
                ptime_frames,
                packet_size,
            })
            .await;
        }

        if let Some(expected) = self.expected_next_ingress_time
            && ingress_time != expected
        {
            debug!(
                "{}: Gap in the audio: expected ingress time {expected}, got {ingress_time}",
                self.id
            );
            self.gaps.add(1);
        }
        self.expected_next_ingress_time = Some(ingress_time + ptime_frames);

        for (leg, outcome) in legs.into_iter().flatten() {
            let counters = &mut self.legs[leg.index()];
            match outcome {
                SendOutcome::Sent => counters.sent.add(1),
                SendOutcome::Dropped => counters.dropped.add(1),
                SendOutcome::Failed => counters.failed.add(1),
            }
        }

        if let Some((pre_send, post_send)) = timing {
            let delay = pre_send.media_time as i64 - ingress_time as i64;
            let send_duration = (post_send - pre_send).ptp_duration.as_micros() as u64;
            self.timing.add(delay, send_duration);
        }
    }

    async fn report_due_stats(&mut self) {
        let now = SystemTime::now();
        let mut counters = vec![];
        for leg in [Leg::Primary, Leg::Secondary] {
            let leg_counters = &mut self.legs[leg.index()];
            counters.push((SenderCounter::SentPackets(leg), leg_counters.sent.due()));
            counters.push((
                SenderCounter::DroppedPackets(leg),
                leg_counters.dropped.due(),
            ));
            counters.push((SenderCounter::FailedPackets(leg), leg_counters.failed.due()));
        }
        counters.push((SenderCounter::Gaps, self.gaps.due()));
        counters.push((SenderCounter::DiscardedPackets, self.discarded.due()));
        counters.push((SenderCounter::RejectedPeriods, self.rejected.due()));

        for (counter, count) in counters {
            if let Some(count) = count {
                self.send(SenderStatsReport::Counter {
                    sender: self.id.clone(),
                    counter,
                    count,
                    timestamp: now,
                })
                .await;
            }
        }

        if let (Some(sample_rate), Some((average, max, max_send_duration_us))) =
            (self.sample_rate, self.timing.due())
        {
            let millis =
                |frames: f64| (frames * MILLIS_PER_SEC_F as f64 / sample_rate as f64) as f32;
            self.send(SenderStatsReport::Timing {
                sender: self.id.clone(),
                transmit_delay: TransmitDelay {
                    average_ms: millis(average),
                    max_ms: millis(max as f64),
                },
                max_send_duration_us,
            })
            .await;
        }
    }

    async fn send(&self, report: SenderStatsReport) {
        self.tx
            .send(Report::Stats(StatsReport::Sender(report)))
            .await
            .ok();
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn time(media_time: Frames) -> Time {
        Time {
            media_time,
            ptp_time: Default::default(),
            system_time: Default::default(),
        }
    }

    fn packet(ingress_time: Frames, legs: [Option<(Leg, SendOutcome)>; 2]) -> TxStats {
        TxStats::PacketSent {
            ptime_frames: 48,
            packet_size: 300,
            ingress_time,
            seq: 0.into(),
            timing: Some((time(ingress_time + 48), time(ingress_time + 48))),
            legs,
        }
    }

    #[tokio::test]
    async fn packets_are_counted_per_leg_and_gaps_detected() {
        let (tx, _rx) = mpsc::channel(1024);
        let mut stats = SenderStats::new("tx".to_owned(), tx);

        let both = [
            Some((Leg::Primary, SendOutcome::Sent)),
            Some((Leg::Secondary, SendOutcome::Sent)),
        ];
        let secondary_down = [
            Some((Leg::Primary, SendOutcome::Sent)),
            Some((Leg::Secondary, SendOutcome::Failed)),
        ];
        let secondary_full = [
            Some((Leg::Primary, SendOutcome::Sent)),
            Some((Leg::Secondary, SendOutcome::Dropped)),
        ];
        // the first packet is no gap
        stats.process(packet(1000, both)).await;
        stats.process(packet(1048, secondary_down)).await;
        // 1096 is missing
        stats.process(packet(1144, secondary_full)).await;
        stats.process(packet(1192, both)).await;
        stats.process(TxStats::PeriodsRejected(2)).await;
        stats.process(TxStats::PacketsDiscarded(3)).await;

        let primary = &stats.legs[Leg::Primary.index()];
        let secondary = &stats.legs[Leg::Secondary.index()];
        assert_eq!(primary.sent.total, 4);
        assert_eq!(primary.dropped.total + primary.failed.total, 0);
        assert_eq!(secondary.sent.total, 2);
        assert_eq!(secondary.failed.total, 1);
        assert_eq!(secondary.dropped.total, 1);
        assert_eq!(stats.gaps.total, 1);
        assert_eq!(stats.rejected.total, 2);
        assert_eq!(stats.discarded.total, 3);
        // every packet left one packet time after its ingress time
        assert_eq!(stats.timing.count, 4);
        assert_eq!(stats.timing.delay_max, 48);
    }

    #[test]
    fn timing_is_averaged_over_the_interval() {
        let mut timing = Timing::default();
        timing.add(-48, 10);
        timing.add(96, 30);
        timing.add(48, 20);
        // not due before the interval has passed
        assert_eq!(timing.due(), None);
        timing.since = Some(Instant::now() - REPORT_INTERVAL);
        assert_eq!(timing.due(), Some((32.0, 96, 30)));
        // starts over
        assert_eq!(timing.due(), None);
        timing.add(-10, 5);
        timing.since = Some(Instant::now() - REPORT_INTERVAL);
        assert_eq!(timing.due(), Some((-10.0, -10, 5)));
    }
}
