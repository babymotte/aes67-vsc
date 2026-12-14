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

//! What senders and receivers count for RTCP. The sender and receiver threads update the counts and the
//! RTCP task reads them. Each value is an atomic of its own, so a report may combine values from
//! slightly different moments, which is fine for reports.

use crate::rtcp::packet::ReportBlock;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

/// What a sender has sent, for its sender reports.
#[derive(Debug, Default)]
pub(crate) struct SenderCounters {
    packets: AtomicU32,
    octets: AtomicU32,
}

impl SenderCounters {
    /// Count a packet with `payload_len` bytes of payload.
    pub(crate) fn packet_sent(&self, payload_len: usize) {
        // RFC 3550 counts wrap around
        self.packets.fetch_add(1, Ordering::Relaxed);
        self.octets.fetch_add(payload_len as u32, Ordering::Relaxed);
    }

    pub(crate) fn packets(&self) -> u32 {
        self.packets.load(Ordering::Relaxed)
    }

    pub(crate) fn octets(&self) -> u32 {
        self.octets.load(Ordering::Relaxed)
    }
}

/// A larger jump in sequence numbers than this is a new stream, unless it is followed by the packet
/// after it (RFC 3550 appendix A.1).
const MAX_DROPOUT: u16 = 3000;
/// Packets up to this far behind the highest sequence number are late, not a new stream.
const MAX_MISORDER: u16 = 100;

/// Tracks the reception of one source on one leg, see RFC 3550 appendix A.1 and A.8. Owned by the
/// receiver thread, which publishes the results to a [`SourceStats`].
#[derive(Debug, Default)]
pub(crate) struct SourceTracker {
    ssrc: Option<u32>,
    base_seq: u32,
    max_seq: u16,
    /// The number of times the sequence number wrapped, shifted by 16 bits.
    cycles: u32,
    /// The sequence number that confirms a jump to a new stream.
    bad_seq: Option<u16>,
    received: u32,
    last_transit: Option<i64>,
    /// The jitter in timestamp units, times 16.
    jitter_q4: i64,
    shared: Arc<SourceStats>,
}

impl SourceTracker {
    pub(crate) fn new(shared: Arc<SourceStats>) -> Self {
        SourceTracker {
            shared,
            ..Default::default()
        }
    }

    /// Where the results are published.
    pub(crate) fn stats(&self) -> Arc<SourceStats> {
        self.shared.clone()
    }

    fn init(&mut self, ssrc: u32, seq: u16) {
        self.ssrc = Some(ssrc);
        self.base_seq = seq as u32;
        self.max_seq = seq;
        self.cycles = 0;
        self.bad_seq = None;
        self.received = 0;
        self.last_transit = None;
        self.jitter_q4 = 0;
    }

    /// Record a packet with sequence number `seq` of source `ssrc`. `transit` is the arrival time minus
    /// the packet's timestamp, in timestamp units.
    pub(crate) fn packet_received(&mut self, ssrc: u32, seq: u16, transit: i64) {
        if self.ssrc != Some(ssrc) {
            self.init(ssrc, seq);
        } else {
            let delta = seq.wrapping_sub(self.max_seq);
            if delta < MAX_DROPOUT {
                if seq < self.max_seq {
                    self.cycles = self.cycles.wrapping_add(1 << 16);
                }
                self.max_seq = seq;
            } else if delta <= u16::MAX - MAX_MISORDER {
                // a large jump: the sender has probably restarted, which the next packet confirms
                if self.bad_seq == Some(seq) {
                    self.init(ssrc, seq);
                } else {
                    self.bad_seq = Some(seq.wrapping_add(1));
                    return;
                }
            }
            // otherwise a duplicate or late packet, which still counts as received
        }

        self.received = self.received.wrapping_add(1);

        if let Some(last_transit) = self.last_transit {
            let d = (transit - last_transit).abs();
            self.jitter_q4 += d - ((self.jitter_q4 + 8) >> 4);
        }
        self.last_transit = Some(transit);

        self.publish();
    }

    fn publish(&self) {
        let shared = &self.shared;
        let Some(ssrc) = self.ssrc else {
            return;
        };
        shared.ssrc.store(ssrc, Ordering::Relaxed);
        shared.base_seq.store(self.base_seq, Ordering::Relaxed);
        shared
            .extended_max_seq
            .store(self.cycles | self.max_seq as u32, Ordering::Relaxed);
        shared.received.store(self.received, Ordering::Relaxed);
        shared
            .jitter
            .store((self.jitter_q4 >> 4).max(0) as u32, Ordering::Relaxed);
        shared.known.store(true, Ordering::Release);
    }
}

/// The reception of one source on one leg, as the RTCP task sees it.
#[derive(Debug, Default)]
pub(crate) struct SourceStats {
    known: AtomicBool,
    ssrc: AtomicU32,
    base_seq: AtomicU32,
    extended_max_seq: AtomicU32,
    received: AtomicU32,
    jitter: AtomicU32,
}

impl SourceStats {
    /// The source's SSRC, once a packet has been received.
    pub(crate) fn ssrc(&self) -> Option<u32> {
        self.known
            .load(Ordering::Acquire)
            .then(|| self.ssrc.load(Ordering::Relaxed))
    }
}

/// Turns the reception counts of a source into report blocks, remembering what was reported last for
/// the fraction lost since then.
#[derive(Debug, Default)]
pub(crate) struct ReportState {
    ssrc: Option<u32>,
    expected_prior: u32,
    received_prior: u32,
}

impl ReportState {
    /// The report block for the source, `None` while nothing has been received. `last_sr` and
    /// `delay_since_last_sr` describe the last sender report received from it.
    pub(crate) fn report(
        &mut self,
        stats: &SourceStats,
        last_sr: u32,
        delay_since_last_sr: u32,
    ) -> Option<ReportBlock> {
        let ssrc = stats.ssrc()?;
        let base_seq = stats.base_seq.load(Ordering::Relaxed);
        let extended_max_seq = stats.extended_max_seq.load(Ordering::Relaxed);
        let received = stats.received.load(Ordering::Relaxed);

        if self.ssrc != Some(ssrc) {
            *self = ReportState {
                ssrc: Some(ssrc),
                ..Default::default()
            };
        }

        let expected = extended_max_seq.wrapping_sub(base_seq).wrapping_add(1);
        let cumulative_lost = expected as i64 - received as i64;

        let expected_interval = expected.wrapping_sub(self.expected_prior) as i64;
        let received_interval = received.wrapping_sub(self.received_prior) as i64;
        self.expected_prior = expected;
        self.received_prior = received;
        let lost_interval = expected_interval - received_interval;
        let fraction_lost = if expected_interval <= 0 || lost_interval <= 0 {
            0
        } else {
            ((lost_interval << 8) / expected_interval).min(255) as u8
        };

        Some(ReportBlock {
            ssrc,
            fraction_lost,
            cumulative_lost: cumulative_lost.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
            extended_highest_seq: extended_max_seq,
            jitter: stats.jitter.load(Ordering::Relaxed),
            last_sr,
            delay_since_last_sr,
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn tracker() -> (SourceTracker, Arc<SourceStats>) {
        let shared = Arc::new(SourceStats::default());
        (SourceTracker::new(shared.clone()), shared)
    }

    fn report(state: &mut ReportState, stats: &SourceStats) -> ReportBlock {
        state.report(stats, 0, 0).expect("source known")
    }

    #[test]
    fn nothing_is_reported_before_a_packet_arrived() {
        let (_, stats) = tracker();
        assert_eq!(ReportState::default().report(&stats, 0, 0), None);
    }

    #[test]
    fn losses_are_counted_across_sequence_number_wraps() {
        let (mut tracker, stats) = tracker();
        let mut state = ReportState::default();
        for seq in [65530u16, 65531, 65533, 65535, 0, 1, 3] {
            tracker.packet_received(7, seq, 0);
        }
        let block = report(&mut state, &stats);
        assert_eq!(block.ssrc, 7);
        assert_eq!(block.extended_highest_seq, 0x1_0003);
        // 10 expected, 7 received
        assert_eq!(block.cumulative_lost, 3);
        assert_eq!(block.fraction_lost, (3 * 256 / 10) as u8);

        // the fraction is about the time since the previous report
        for seq in 4..=13 {
            tracker.packet_received(7, seq, 0);
        }
        let block = report(&mut state, &stats);
        assert_eq!(block.cumulative_lost, 3);
        assert_eq!(block.fraction_lost, 0);
    }

    #[test]
    fn duplicates_make_the_loss_negative() {
        let (mut tracker, stats) = tracker();
        for seq in [1, 2, 2, 3] {
            tracker.packet_received(7, seq, 0);
        }
        let block = report(&mut ReportState::default(), &stats);
        assert_eq!(block.cumulative_lost, -1);
        assert_eq!(block.fraction_lost, 0);
    }

    #[test]
    fn a_restarted_stream_is_picked_up_after_two_packets() {
        let (mut tracker, stats) = tracker();
        let mut state = ReportState::default();
        for seq in 100..110 {
            tracker.packet_received(7, seq, 0);
        }
        report(&mut state, &stats);

        // a single far-off packet is ignored
        tracker.packet_received(7, 40_000, 0);
        assert_eq!(report(&mut state, &stats).extended_highest_seq, 109);

        tracker.packet_received(7, 50_000, 0);
        tracker.packet_received(7, 50_001, 0);
        let block = report(&mut state, &stats);
        assert_eq!(block.extended_highest_seq, 50_001);
        assert_eq!(block.cumulative_lost, 0);
    }

    #[test]
    fn a_new_source_starts_over() {
        let (mut tracker, stats) = tracker();
        let mut state = ReportState::default();
        for seq in [1, 5] {
            tracker.packet_received(7, seq, 0);
        }
        assert_eq!(report(&mut state, &stats).cumulative_lost, 3);
        for seq in [1000, 1001] {
            tracker.packet_received(8, seq, 0);
        }
        let block = report(&mut state, &stats);
        assert_eq!(block.ssrc, 8);
        assert_eq!(block.cumulative_lost, 0);
        assert_eq!(block.extended_highest_seq, 1001);
    }

    #[test]
    fn jitter_follows_transit_time_variation() {
        let (mut tracker, stats) = tracker();
        // constant transit: no jitter
        for seq in 0..100 {
            tracker.packet_received(7, seq, 50);
        }
        assert_eq!(report(&mut ReportState::default(), &stats).jitter, 0);

        // transit alternating by 16 converges towards 16
        for seq in 100..1000u16 {
            tracker.packet_received(7, seq, 50 + 16 * (seq % 2) as i64);
        }
        let jitter = report(&mut ReportState::default(), &stats).jitter;
        assert!((15..=16).contains(&jitter), "{jitter}");
    }

    #[test]
    fn sender_counters_wrap() {
        let counters = SenderCounters::default();
        counters.octets.store(u32::MAX, Ordering::Relaxed);
        counters.packet_sent(10);
        assert_eq!(counters.packets(), 1);
        assert_eq!(counters.octets(), 9);
    }
}
