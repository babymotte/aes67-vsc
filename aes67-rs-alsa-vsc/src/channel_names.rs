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
//! which reads the names from the file written here.
//!
//! PipeWire can't rename the ports of a card while it has the card open. The script therefore watches the
//! file and has PipeWire open a direction of the card again when its names change, which interrupts the
//! audio of whatever uses it and drops its connections. So the file only gets new names for a direction
//! while no application has it open, or when the user asks for it.

use crate::aliases::write_atomically;
use aes67_rs_vsc_management_agent::{
    names::{ChannelNames, numbered},
    routing::DeviceConfig,
};
use serde::Serialize;
use std::{collections::BTreeMap, env, fs, path::PathBuf};
use tracing::{debug, info, warn};

/// The directory of the names file below `/run` (the service) or `$XDG_RUNTIME_DIR` (a user's
/// instance). The script knows both.
const DIR: &str = "aes67-alsa-vsc";

/// The port names of one direction, by device channel.
type PortNames = Vec<String>;

/// The names file, which is removed when this is dropped.
pub struct NamesFile {
    path: PathBuf,
    device: DeviceConfig,
    written: Names,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Names {
    inputs: PortNames,
    outputs: PortNames,
}

/// Which directions of the card may be interrupted.
#[derive(Debug, Clone, Copy)]
pub struct Interruptible {
    pub inputs: bool,
    pub outputs: bool,
}

impl NamesFile {
    /// Write the names for the card that is about to be created.
    pub fn create(device: DeviceConfig, names: &ChannelNames) -> Option<Self> {
        let Some(dir) = dir() else {
            debug!("No runtime directory, PipeWire gets no channel names.");
            return None;
        };
        let file = Self {
            path: dir.join("channel-names.json"),
            device,
            written: Names::new(device, names),
        };
        file.write(&file.written).then_some(file)
    }

    /// Write the names of the directions that may be interrupted, if they changed. Returns whether any
    /// names in the file are outdated afterwards.
    pub fn update(&mut self, names: &ChannelNames, interruptible: Interruptible) -> bool {
        let current = Names::new(self.device, names);
        let next = self.written.updated(&current, interruptible);
        if next != self.written && self.write(&next) {
            self.written = next;
        }
        self.written != current
    }

    fn write(&self, names: &Names) -> bool {
        let written = serde_json::to_string(names)
            .map_err(std::io::Error::from)
            .and_then(|content| write_atomically(&self.path, &content));
        match written {
            Ok(()) => {
                info!(
                    "Channel names for PipeWire written to {}.",
                    self.path.display()
                );
                true
            }
            Err(e) => {
                warn!(
                    "Could not write the channel names for PipeWire to {}: {e}",
                    self.path.display()
                );
                false
            }
        }
    }
}

impl Names {
    fn new(device: DeviceConfig, names: &ChannelNames) -> Self {
        let list = |channels: usize, names: &BTreeMap<usize, String>| {
            (0..channels)
                .map(|channel| numbered(channel, names.get(&channel)))
                .collect()
        };
        Self {
            inputs: list(device.inputs, &names.inputs),
            outputs: list(device.outputs, &names.outputs),
        }
    }

    fn updated(&self, current: &Self, interruptible: Interruptible) -> Self {
        let pick =
            |may: bool, new: &PortNames, old: &PortNames| if may { new } else { old }.clone();
        Self {
            inputs: pick(interruptible.inputs, &current.inputs, &self.inputs),
            outputs: pick(interruptible.outputs, &current.outputs, &self.outputs),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        let content = serde_json::to_value(Names::new(device, &names)).unwrap();
        assert_eq!(
            content,
            json!({
                "inputs": ["1", "2 X \"1\" - ä", "3 X \"1\" - ä"],
                "outputs": ["1 Laptop - Left", "2"],
            })
        );
    }

    #[test]
    fn directions_in_use_keep_their_names_until_they_may_be_interrupted() {
        let device = DeviceConfig {
            inputs: 1,
            outputs: 1,
        };
        let names = |name: &str| ChannelNames {
            inputs: BTreeMap::from([(0, name.to_owned())]),
            outputs: BTreeMap::from([(0, name.to_owned())]),
        };
        let dir = env::temp_dir().join(format!("aes67vsc-names-{}", std::process::id()));
        let mut file = NamesFile {
            path: dir.join("channel-names.json"),
            device,
            written: Names::new(device, &names("old")),
        };
        let content = |file: &NamesFile| -> serde_json::Value {
            serde_json::from_slice(&fs::read(&file.path).unwrap()).unwrap()
        };
        let interruptible = |inputs, outputs| Interruptible { inputs, outputs };

        assert!(!file.update(&names("old"), interruptible(true, true)));
        assert!(!file.path.exists(), "written without a change");
        assert!(file.update(&names("new"), interruptible(false, false)));
        assert!(!file.path.exists(), "written while in use");
        assert!(file.update(&names("new"), interruptible(true, false)));
        assert_eq!(
            content(&file),
            json!({ "inputs": ["1 new"], "outputs": ["1 old"] })
        );
        // changed back: nothing left to apply for the outputs
        assert!(file.update(&names("old"), interruptible(false, false)));
        assert!(!file.update(&names("new"), interruptible(true, true)));
        assert_eq!(
            content(&file),
            json!({ "inputs": ["1 new"], "outputs": ["1 new"] })
        );
        assert!(!file.update(&names("new"), interruptible(false, false)));

        drop(file);
        fs::remove_dir(&dir).unwrap();
    }
}
