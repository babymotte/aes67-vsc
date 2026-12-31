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

use crate::{formats::Frames, monitoring::DelayHistogram};
use std::time::{Instant, SystemTime};

use super::REPORT_INTERVAL;

/// The width of a bin: 0.1 ms.
const BIN_MS: f64 = 0.1;
const BINS_PER_SEC: i64 = 10_000;
/// Delays of up to 100 ms have a bin of their own.
const BINS: usize = 1_000;

/// Counts the packets of a stream by their delay, since it started.
pub(super) struct DelayCounter {
    started: SystemTime,
    bins: Vec<u64>,
    early: u64,
    beyond: u64,
    unmeasured: u64,
    sum_ms: f64,
    changed_since: Option<Instant>,
}

impl DelayCounter {
    pub fn new() -> Self {
        DelayCounter {
            started: SystemTime::now(),
            bins: vec![0; BINS],
            early: 0,
            beyond: 0,
            unmeasured: 0,
            sum_ms: 0.0,
            changed_since: None,
        }
    }

    pub fn add(&mut self, delay_frames: i64, sample_rate: Frames) {
        let sample_rate = sample_rate.max(1) as i64;
        self.sum_ms += delay_frames as f64 * 1_000.0 / sample_rate as f64;
        if delay_frames < 0 {
            self.early += 1;
        } else {
            // the upper edge belongs to the bin: a delay as long as the link offset is not late
            let bin = (delay_frames.saturating_mul(BINS_PER_SEC) - 1).max(0) / sample_rate;
            match self.bins.get_mut(bin as usize) {
                Some(count) => *count += 1,
                None => self.beyond += 1,
            }
        }
        self.changed_since.get_or_insert_with(Instant::now);
    }

    /// Take note of packets whose delay is not known.
    pub fn add_unmeasured(&mut self, packets: u64) {
        self.unmeasured += packets;
        self.changed_since.get_or_insert_with(Instant::now);
    }

    /// The counts so far, once per report interval if they have changed.
    pub fn due(&mut self) -> Option<DelayHistogram> {
        if self.changed_since?.elapsed() < REPORT_INTERVAL {
            return None;
        }
        self.changed_since = None;
        Some(self.histogram())
    }

    fn histogram(&self) -> DelayHistogram {
        DelayHistogram {
            started: self.started,
            bin_ms: BIN_MS,
            bins: self
                .bins
                .iter()
                .enumerate()
                .filter(|(_, count)| **count > 0)
                .map(|(bin, count)| (bin, *count))
                .collect(),
            early: self.early,
            beyond: self.beyond,
            unmeasured: self.unmeasured,
            sum_ms: self.sum_ms,
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn delays_are_counted_in_bins_including_their_upper_edge() {
        let mut delays = DelayCounter::new();
        // 2 ms and one frame more, at 48 kHz
        let frames = [-1, 0, 1, 96, 96, 97, 4_800, 4_801];
        for delay in frames {
            delays.add(delay, 48_000);
        }
        delays.add_unmeasured(3);

        let histogram = delays.histogram();
        assert_eq!(histogram.bins, [(0, 2), (19, 2), (20, 1), (999, 1)]);
        assert_eq!(histogram.early, 1);
        assert_eq!(histogram.beyond, 1);
        assert_eq!(histogram.unmeasured, 3);
        let sum: i64 = frames.iter().sum();
        assert!((histogram.sum_ms - sum as f64 / 48.0).abs() < 1e-6);
    }

    #[test]
    fn histogram_is_due_once_per_interval() {
        let mut delays = DelayCounter::new();
        assert!(delays.due().is_none());
        delays.add(50, 48_000);
        assert!(delays.due().is_none());
        delays.changed_since = Instant::now().checked_sub(REPORT_INTERVAL);
        assert!(delays.due().is_some());
        assert!(delays.due().is_none());
    }

    #[test]
    fn histogram_is_published_in_a_compact_form() {
        let mut delays = DelayCounter::new();
        delays.started = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        delays.add(48, 48_000);
        let json = serde_json::to_value(delays.histogram()).expect("serializable");
        assert_eq!(
            json,
            serde_json::json!({
                "started": 1000, "binMs": 0.1, "bins": [[9, 1]],
                "early": 0, "beyond": 0, "unmeasured": 0, "sumMs": 1.0
            })
        );
    }
}
