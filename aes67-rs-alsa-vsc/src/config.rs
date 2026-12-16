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
    }
}
