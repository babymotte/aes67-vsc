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

//! The names of the card's channels for PipeWire.
//!
//! ALSA has no names for the channels of a card, but PipeWire names its ports after them if it is told
//! to when it opens the card. That is done by the WirePlumber script `aes67vsc.lua` of this repository,
//! which reads the names from the file written here. The names are those from when the card was created:
//! PipeWire would have to close and open the card again to change them.

use crate::aliases::write_atomically;
use aes67_rs_vsc_management_agent::{
    names::{ChannelNames, numbered},
    routing::DeviceConfig,
};
use serde_json::json;
use std::{collections::BTreeMap, env, fs, path::PathBuf};
use tracing::{debug, info, warn};

/// The directory of the names file below `/run` (the service) or `$XDG_RUNTIME_DIR` (a user's
/// instance). The script knows both.
const DIR: &str = "aes67-alsa-vsc";

/// The names file, which is removed when this is dropped.
pub struct NamesFile {
    path: PathBuf,
}

impl NamesFile {
    /// Write the names for the card that is about to be created.
    pub fn write(device: DeviceConfig, names: &ChannelNames) -> Option<Self> {
        let Some(dir) = dir() else {
            debug!("No runtime directory, PipeWire gets no channel names.");
            return None;
        };
        let path = dir.join("channel-names.json");
        match write_atomically(&path, &content(device, names)) {
            Ok(()) => {
                info!("Channel names for PipeWire written to {}.", path.display());
                Some(Self { path })
            }
            Err(e) => {
                warn!(
                    "Could not write the channel names for PipeWire to {}: {e}",
                    path.display()
                );
                None
            }
        }
    }
}

impl Drop for NamesFile {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_file(&self.path) {
            warn!("Could not remove {}: {e}", self.path.display());
        }
    }
}

fn dir() -> Option<PathBuf> {
    // set by systemd for the service
    env::var_os("RUNTIME_DIRECTORY")
        .map(PathBuf::from)
        .or_else(|| env::var_os("XDG_RUNTIME_DIR").map(|dir| PathBuf::from(dir).join(DIR)))
}

/// One name per device channel, which the script makes the whole port name.
fn content(device: DeviceConfig, names: &ChannelNames) -> String {
    let list = |channels: usize, names: &BTreeMap<usize, String>| {
        (0..channels)
            .map(|channel| numbered(channel, names.get(&channel)))
            .collect::<Vec<_>>()
    };
    json!({
        "inputs": list(device.inputs, &names.inputs),
        "outputs": list(device.outputs, &names.outputs),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_one_name_per_channel() {
        let names = ChannelNames {
            inputs: BTreeMap::from([(1, "X \"1\" - ä".to_owned()), (2, "X \"1\" - ä".to_owned())]),
            outputs: BTreeMap::from([(0, "Laptop - Left".to_owned()), (7, "gone".to_owned())]),
        };
        let device = DeviceConfig {
            inputs: 3,
            outputs: 2,
        };
        let content: serde_json::Value = serde_json::from_str(&content(device, &names)).unwrap();
        assert_eq!(
            content,
            json!({
                "inputs": ["1", "2 X \"1\" - ä", "3 X \"1\" - ä"],
                "outputs": ["1 Laptop - Left", "2"],
            })
        );
    }
}
