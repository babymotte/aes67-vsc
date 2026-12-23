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

//! Packet loss and duplicate detection based on RTP sequence numbers.

/// Identifies a packet by its position in the stream instead of its sequence number, for use as the
/// key of a [`SeqWindow`]. Consecutive packets differ by exactly one, and the truncated value wraps
/// like a sequence number. Copies of a packet on the legs of a redundant stream always share their
/// position, while some senders number the legs differently. `None` for empty packets.
pub(crate) fn packet_index(ingress_time: u64, frames_in_packet: u64) -> Option<u16> {
    ingress_time
        .checked_div(frames_in_packet)
        .map(|index| index as u16)
}

/// What a received packet means for a [`SeqWindow`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reception<T> {
    /// The first copy of this packet.
    First,
    /// Another copy of a packet that has already been received. Contains the value stored with the
    /// first copy.
    Duplicate(T),
    /// The packet is older than the window. It has either been counted as lost already or belongs to
    /// a stream that has restarted.
    Outdated,
}

/// Tracks which sequence numbers have been received within a sliding window of the last `N` sequence
/// numbers. A sequence number that leaves the window without having been received counts as lost, so
/// reordering within the window is tolerated and loss is reported `N` packets late.
///
/// A value of type `T` can be stored with the first copy of each packet, e.g. its arrival time, and is
/// handed back when another copy of it arrives.
pub(crate) struct SeqWindow<const N: usize, T = ()> {
    /// The highest extended sequence number received so far.
    highest: Option<u64>,
    /// The first extended sequence number received since the last reset. Sequence numbers before it
    /// were never expected and are not counted as lost.
    start: u64,
    received: Box<[Option<T>; N]>,
}

/// Extended sequence numbers start here so that they never underflow.
const EXTENDED_BASE: u64 = 1 << 32;

impl<const N: usize, T: Copy> SeqWindow<N, T> {
    pub(crate) fn new() -> Self {
        SeqWindow {
            highest: None,
            start: 0,
            received: Box::new([None; N]),
        }
    }

    /// Forget everything received so far, e.g. after an outage. Packets that were missing at this
    /// point are not counted as lost.
    pub(crate) fn reset(&mut self) {
        self.highest = None;
        self.received.fill(None);
    }

    /// Register a received packet. Returns what the packet means and how many packets have been
    /// detected as lost in the process.
    pub(crate) fn receive(&mut self, seq: u16, value: T) -> (Reception<T>, usize) {
        let n = N as u64;
        let Some(highest) = self.highest else {
            let extended = EXTENDED_BASE + seq as u64;
            self.start = extended;
            self.highest = Some(extended);
            self.received[(extended % n) as usize] = Some(value);
            return (Reception::First, 0);
        };

        let diff = seq.wrapping_sub(highest as u16) as i16 as i64;
        let extended = (highest as i64 + diff) as u64;

        if diff > 0 {
            let lost = self.advance(highest, extended);
            self.received[(extended % n) as usize] = Some(value);
            return (Reception::First, lost);
        }

        if extended < self.start || highest - extended >= n {
            return (Reception::Outdated, 0);
        }

        let slot = &mut self.received[(extended % n) as usize];
        match slot {
            Some(first) => (Reception::Duplicate(*first), 0),
            None => {
                *slot = Some(value);
                (Reception::First, 0)
            }
        }
    }

    /// The values stored with the packets in the window.
    pub(crate) fn values(&self) -> impl Iterator<Item = T> + '_ {
        self.received.iter().flatten().copied()
    }

    /// Move the window forward so that `new_highest` is its newest sequence number. Returns the number
    /// of sequence numbers that left the window without having been received.
    fn advance(&mut self, highest: u64, new_highest: u64) -> usize {
        let n = N as u64;
        let mut lost = 0;
        // the sequence numbers that leave the window, including ones that never entered it because
        // the window jumps by more than its size
        let leaving = (highest + 1).saturating_sub(n)..=new_highest.saturating_sub(n);
        for seq in leaving {
            if seq < self.start {
                continue;
            }
            if seq > highest || self.received[(seq % n) as usize].is_none() {
                lost += 1;
            }
        }
        if new_highest - highest >= n {
            self.received.fill(None);
        } else {
            for seq in highest + 1..=new_highest {
                self.received[(seq % n) as usize] = None;
            }
        }
        self.highest = Some(new_highest);
        lost
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn packet_index_counts_packets_and_wraps() {
        assert_eq!(packet_index(4800, 48), Some(100));
        assert_eq!(packet_index(4847, 48), Some(100));
        assert_eq!(packet_index(4848, 48), Some(101));
        assert_eq!(packet_index(48 * 65_536 + 48, 48), Some(1));
        assert_eq!(packet_index(4800, 0), None);
    }

    /// Feed sequence numbers into a window and return the total loss.
    fn lost<const N: usize>(
        window: &mut SeqWindow<N>,
        seqs: impl IntoIterator<Item = u16>,
    ) -> usize {
        seqs.into_iter().map(|seq| window.receive(seq, ()).1).sum()
    }

    #[test]
    fn consecutive_packets_are_not_lost() {
        let mut window = SeqWindow::<8>::new();
        assert_eq!(lost(&mut window, 0..100), 0);
    }

    #[test]
    fn missing_packets_are_lost_once_they_leave_the_window() {
        let mut window = SeqWindow::<8>::new();
        // 3 and 4 are missing, but the window (3..=10) still contains them
        assert_eq!(lost(&mut window, [0, 1, 2, 5, 6, 7, 8, 9, 10]), 0);
        // now they leave it
        assert_eq!(lost(&mut window, [11, 12]), 2);
        assert_eq!(lost(&mut window, 13..30), 0);
    }

    #[test]
    fn reordered_packets_within_the_window_are_not_lost() {
        let mut window = SeqWindow::<8>::new();
        assert_eq!(lost(&mut window, [0, 2, 1, 5, 3, 4, 6]), 0);
        assert_eq!(lost(&mut window, 7..40), 0);
    }

    #[test]
    fn duplicates_and_outdated_packets_are_recognized() {
        let mut window = SeqWindow::<8, u32>::new();
        assert_eq!(window.receive(0, 100), (Reception::First, 0));
        assert_eq!(window.receive(1, 101), (Reception::First, 0));
        assert_eq!(window.receive(0, 200), (Reception::Duplicate(100), 0));
        for seq in 2..20 {
            window.receive(seq, 0);
        }
        assert_eq!(window.receive(1, 0), (Reception::Outdated, 0));
    }

    #[test]
    fn sequence_number_wrap_is_handled() {
        let mut window = SeqWindow::<8>::new();
        let seqs = (65_000..=u16::MAX).chain(0..100);
        assert_eq!(lost(&mut window, seqs), 0);
        // 100 is missing
        assert_eq!(lost(&mut window, 101..120), 1);
    }

    #[test]
    fn jumps_larger_than_the_window_count_all_skipped_packets() {
        let mut window = SeqWindow::<8>::new();
        lost(&mut window, 0..10);
        // 10..=29 are missing
        assert_eq!(lost(&mut window, [30]), 20 - 7);
        assert_eq!(lost(&mut window, 31..50), 7);
    }

    #[test]
    fn packets_before_the_first_one_are_not_lost() {
        let mut window = SeqWindow::<8>::new();
        assert_eq!(lost(&mut window, 1000..1100), 0);
    }

    #[test]
    fn reset_forgets_missing_packets() {
        let mut window = SeqWindow::<8>::new();
        lost(&mut window, [0, 1, 2, 5]);
        window.reset();
        assert_eq!(lost(&mut window, 500..600), 0);
    }

    #[test]
    fn merged_legs_only_lose_packets_missing_on_both() {
        let mut primary = SeqWindow::<16>::new();
        let mut secondary = SeqWindow::<16>::new();
        let mut merged = SeqWindow::<16>::new();
        let (mut primary_lost, mut secondary_lost, mut merged_lost) = (0, 0, 0);
        for seq in 0..200u16 {
            // odd packets are lost on the primary leg, every third on the secondary one
            if seq % 2 == 0 {
                primary_lost += primary.receive(seq, ()).1;
                merged_lost += merged.receive(seq, ()).1;
            }
            if seq % 3 != 0 {
                secondary_lost += secondary.receive(seq, ()).1;
                merged_lost += merged.receive(seq, ()).1;
            }
        }
        // the window lags behind by 16 packets
        assert!(primary_lost > 80, "{primary_lost}");
        assert!(secondary_lost > 50, "{secondary_lost}");
        // only odd multiples of 3 are missing on both legs: 3, 9, 15, …
        let expected = (0..184u16).filter(|s| s % 2 == 1 && s % 3 == 0).count();
        assert_eq!(merged_lost, expected);
    }
}
