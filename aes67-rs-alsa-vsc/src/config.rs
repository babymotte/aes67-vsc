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

//! The `alsa` section of the configuration file. The rest of the file is the management agent's.
//!
//! ```yaml
//! alsa:
//!   cardId: AES67        # applications open the card as hw:AES67
//!   cardName: AES67 VSC
//!   tickMicros: 1000     # how often the card advances; ALSA periods are multiples of it
//!   ringMillis: 128      # the card's buffer
//!   sendDelayMicros: 2000  # how far ahead of the tick outgoing audio is stamped; default: two ticks
//!   aliasFile: /var/lib/aes67-alsa-vsc/alsa-aliases.conf  # default: in the data directory
//! ```

use miette::{IntoDiagnostic, WrapErr};
use serde::Deserialize;
use std::path::{Path, PathBuf};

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
    pub tick_micros: u32,
    pub ring_millis: u32,
    /// How far ahead outgoing audio is stamped, see [`send_delay_frames`](Self::send_delay_frames).
    pub send_delay_micros: Option<u32>,
    /// Where the channel groups are written as ALSA devices; set from the data directory if missing.
    pub alias_file: Option<PathBuf>,
}

impl Default for AlsaOptions {
    fn default() -> Self {
        Self {
            card_id: "AES67".to_owned(),
            card_name: "AES67 VSC".to_owned(),
            tick_micros: 1000,
            ring_millis: 128,
            send_delay_micros: None,
            alias_file: None,
        }
    }
}

/// The send delay can be at most this many ticks: the sender's queue holds three periods.
pub const MAX_SEND_DELAY_TICKS: u32 = 3;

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

    /// Frames per tick at `sample_rate`: the configured tick, rounded to whole frames.
    pub fn tick_frames(&self, sample_rate: u32) -> u32 {
        let frames = (sample_rate as u64 * self.tick_micros as u64 + 500_000) / 1_000_000;
        frames.max(1) as u32
    }

    /// Frames per ring at `sample_rate`: the configured length, rounded up to whole ticks, at least two.
    pub fn ring_frames(&self, sample_rate: u32) -> u32 {
        let tick = self.tick_frames(sample_rate) as u64;
        let frames = (sample_rate as u64 * self.ring_millis as u64).div_ceil(1000);
        (frames.div_ceil(tick).max(2) * tick) as u32
    }

    /// How far ahead of its media time a playback frame is stamped, in frames at `sample_rate`.
    ///
    /// A tick processes the frames since the last tick, so they are up to a tick old when they reach
    /// the senders. Stamped with their own media time, their packets would leave up to a tick late
    /// and eat into the receivers' link offset. Stamped ahead by more than a tick, they are sent
    /// exactly on time, and the rest of the delay absorbs ticks that wake up late. Applications see
    /// the delay as playback latency.
    ///
    /// Defaults to two ticks; kept between one and [`MAX_SEND_DELAY_TICKS`] ticks.
    pub fn send_delay_frames(&self, sample_rate: u32) -> u32 {
        let tick = self.tick_frames(sample_rate);
        match self.send_delay_micros {
            None => 2 * tick,
            Some(micros) => {
                let frames = (sample_rate as u64 * micros as u64 + 500_000) / 1_000_000;
                (frames as u32).clamp(tick, MAX_SEND_DELAY_TICKS * tick)
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn defaults_are_one_millisecond_ticks_and_128_ms_rings() {
        let options = AlsaOptions::default();
        assert_eq!(options.tick_frames(48000), 48);
        assert_eq!(options.ring_frames(48000), 6144);
        assert_eq!(options.tick_frames(96000), 96);
        assert_eq!(options.ring_frames(96000), 12288);
        // 1 ms is not a whole number of frames at 44.1 kHz
        assert_eq!(options.tick_frames(44100), 44);
        assert_eq!(options.ring_frames(44100) % 44, 0);
        assert!(options.ring_frames(44100) >= 5645);
    }

    #[test]
    fn the_section_is_optional() {
        let file: ConfigFile = serde_yaml::from_str("webUi:\n  port: 1234\n").unwrap();
        assert_eq!(file.alsa.card_id, "AES67");
        let file: ConfigFile =
            serde_yaml::from_str("alsa:\n  cardId: Studio\n  tickMicros: 2000\n").unwrap();
        assert_eq!(file.alsa.card_id, "Studio");
        assert_eq!(file.alsa.tick_frames(48000), 96);
        assert_eq!(file.alsa.ring_millis, 128);
        assert_eq!(file.alsa.send_delay_frames(48000), 192);
    }

    #[test]
    fn the_send_delay_is_kept_between_one_and_three_ticks() {
        let mut options = AlsaOptions::default();
        assert_eq!(options.send_delay_frames(48000), 96);
        options.send_delay_micros = Some(1500);
        assert_eq!(options.send_delay_frames(48000), 72);
        options.send_delay_micros = Some(100);
        assert_eq!(options.send_delay_frames(48000), 48);
        options.send_delay_micros = Some(10_000);
        assert_eq!(options.send_delay_frames(48000), 144);
    }
}
