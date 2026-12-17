/*
 *  Copyright (C) 2026 Michael Bachmann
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

//! The `alsa` section of the configuration file, and how the card is timed. The rest of the file is
//! the management agent's.
//!
//! ```yaml
//! alsa:
//!   cardId: AES67        # applications open the card as hw:AES67
//!   cardName: AES67 VSC
//!   ringMillis: 128      # the card's buffer
//!   aliasFile: /var/lib/aes67-alsa-vsc/alsa-aliases.conf  # default: in the data directory
//! ```
//!
//! The tick and the send delay ([`Timing`]) are set on the web UI's Config page.

use miette::{IntoDiagnostic, WrapErr};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use tracing::warn;

#[derive(Debug, Default, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    alsa: AlsaOptions,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AlsaOptions {
    pub card_id: String,
    pub card_name: String,
    pub ring_millis: u32,
    /// Where the channel groups are written as ALSA devices; set from the data directory if missing.
    pub alias_file: Option<PathBuf>,
}

impl Default for AlsaOptions {
    fn default() -> Self {
        Self {
            card_id: "AES67".to_owned(),
            card_name: "AES67 VSC".to_owned(),
            ring_millis: 128,
            alias_file: None,
        }
    }
}

impl AlsaOptions {
    /// Reads the `alsa` section of the configuration file; a missing file or section means defaults.
    pub fn load(path: impl AsRef<Path>) -> miette::Result<Self> {
        let path = path.as_ref();
        match std::fs::read(path) {
            Ok(contents) => serde_yaml::from_slice::<ConfigFile>(&contents)
                .into_diagnostic()
                .wrap_err_with(|| format!("Invalid configuration file {}", path.display()))
                .map(|c| c.alsa),
            Err(_) => Ok(Self::default()),
        }
    }

    /// Frames per ring at `sample_rate`: the configured length, rounded up to whole ticks of
    /// `tick_frames`, at least two.
    pub fn ring_frames(&self, tick_frames: u32, sample_rate: u32) -> u32 {
        let tick = tick_frames as u64;
        let frames = (sample_rate as u64 * self.ring_millis as u64).div_ceil(1000);
        (frames.div_ceil(tick).max(2) * tick) as u32
    }
}

/// The device setting holding the tick in microseconds.
pub const TICK_MICROS: &str = "tickMicros";
/// The device setting holding the send delay in ticks.
pub const SEND_DELAY_TICKS: &str = "sendDelayTicks";

/// The shortest and the longest tick, in microseconds.
pub const TICK_MICROS_RANGE: std::ops::RangeInclusive<u32> = 100..=10_000;
/// The send delay can be at most this many ticks: the sender's queue holds three periods.
pub const MAX_SEND_DELAY_TICKS: u32 = 3;

/// How the card is timed, set on the web UI's Config page and applied when the VSC starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// How often the card moves on; ALSA periods are multiples of it.
    pub tick_micros: u32,
    /// How many ticks ahead of its media time outgoing audio is stamped, see
    /// [`send_delay_frames`](Self::send_delay_frames).
    pub send_delay_ticks: u32,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            tick_micros: 1000,
            send_delay_ticks: 2,
        }
    }
}

impl Timing {
    /// The timing from the settings, with defaults for missing ones and for those out of range.
    pub fn from_settings(tick_micros: Option<u32>, send_delay_ticks: Option<u32>) -> Self {
        let default = Self::default();
        let tick_micros = match tick_micros {
            Some(tick) if TICK_MICROS_RANGE.contains(&tick) => tick,
            Some(tick) => {
                warn!(
                    "{TICK_MICROS} {tick} is outside {}–{} µs; using {} µs.",
                    TICK_MICROS_RANGE.start(),
                    TICK_MICROS_RANGE.end(),
                    default.tick_micros
                );
                default.tick_micros
            }
            None => default.tick_micros,
        };
        let send_delay_ticks = match send_delay_ticks {
            Some(ticks) if (1..=MAX_SEND_DELAY_TICKS).contains(&ticks) => ticks,
            Some(ticks) => {
                warn!(
                    "{SEND_DELAY_TICKS} {ticks} is outside 1–{MAX_SEND_DELAY_TICKS}; using {}.",
                    default.send_delay_ticks
                );
                default.send_delay_ticks
            }
            None => default.send_delay_ticks,
        };
        Self {
            tick_micros,
            send_delay_ticks,
        }
    }

    /// Frames per tick at `sample_rate`: the tick, rounded to whole frames.
    pub fn tick_frames(&self, sample_rate: u32) -> u32 {
        let frames = (sample_rate as u64 * self.tick_micros as u64 + 500_000) / 1_000_000;
        frames.max(1) as u32
    }

    /// How far ahead of its media time a playback frame is stamped, in frames at `sample_rate`.
    ///
    /// A tick processes the frames since the last tick, so they are up to a tick old when they reach
    /// the senders. Stamped with their own media time, their packets would leave up to a tick late
    /// and eat into the receivers' link offset. Stamped ahead by more than a tick, they are sent
    /// exactly on time, and the rest of the delay absorbs ticks that wake up late. Applications see
    /// the delay as playback latency.
    pub fn send_delay_frames(&self, sample_rate: u32) -> u32 {
        self.send_delay_ticks * self.tick_frames(sample_rate)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn defaults_are_one_millisecond_ticks_and_128_ms_rings() {
        let options = AlsaOptions::default();
        let timing = Timing::default();
        assert_eq!(timing.tick_frames(48000), 48);
        assert_eq!(options.ring_frames(48, 48000), 6144);
        assert_eq!(timing.tick_frames(96000), 96);
        assert_eq!(options.ring_frames(96, 96000), 12288);
        // 1 ms is not a whole number of frames at 44.1 kHz
        assert_eq!(timing.tick_frames(44100), 44);
        assert_eq!(options.ring_frames(44, 44100) % 44, 0);
        assert!(options.ring_frames(44, 44100) >= 5645);
        assert_eq!(timing.send_delay_frames(48000), 96);
    }

    #[test]
    fn the_section_is_optional() {
        let file: ConfigFile = serde_yaml::from_str("webUi:\n  port: 1234\n").unwrap();
        assert_eq!(file.alsa.card_id, "AES67");
        let file: ConfigFile = serde_yaml::from_str("alsa:\n  cardId: Studio\n").unwrap();
        assert_eq!(file.alsa.card_id, "Studio");
        assert_eq!(file.alsa.ring_millis, 128);
    }

    #[test]
    fn settings_out_of_range_fall_back_to_defaults() {
        assert_eq!(Timing::from_settings(None, None), Timing::default());
        let timing = Timing::from_settings(Some(2000), Some(3));
        assert_eq!(timing.tick_frames(48000), 96);
        assert_eq!(timing.send_delay_frames(48000), 288);
        assert_eq!(Timing::from_settings(Some(50), Some(0)), Timing::default());
        assert_eq!(
            Timing::from_settings(Some(20_000), Some(4)),
            Timing::default()
        );
    }
}
