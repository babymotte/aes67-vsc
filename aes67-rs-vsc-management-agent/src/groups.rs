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

//! Named groups of device channels, e.g. a stereo pair or an 8-channel bus, that the audio device
//! may offer to applications as devices of their own.

use crate::routing::DeviceConfig;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The longest group name, in characters.
pub const MAX_GROUP_NAME_CHARS: usize = 64;

/// Consecutive device channels under one name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelGroup {
    pub name: String,
    /// The first device channel, counted from 0.
    pub first: usize,
    pub channels: usize,
}

impl ChannelGroup {
    /// The device channels after the last one of the group.
    pub fn end(&self) -> usize {
        self.first + self.channels
    }
}

/// The groups of device inputs and outputs. No device channel is in two groups.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChannelGroups {
    pub inputs: Vec<ChannelGroup>,
    pub outputs: Vec<ChannelGroup>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum GroupError {
    #[error("group '{0}' has no channels")]
    Empty(String),
    #[error("a group has no name")]
    NoName,
    #[error(
        "the name of group '{0}' is longer than {MAX_GROUP_NAME_CHARS} characters or has control characters"
    )]
    InvalidName(String),
    #[error("group '{0}' goes beyond the device's {1} {2}")]
    OutOfRange(String, usize, &'static str),
    #[error("groups '{0}' and '{1}' share channels")]
    Overlap(String, String),
}

impl ChannelGroups {
    /// Stereo pairs of all channels, and a mono group for an odd last channel.
    pub fn stereo_pairs(device: DeviceConfig) -> Self {
        Self {
            inputs: pairs(device.inputs, "In"),
            outputs: pairs(device.outputs, "Out"),
        }
    }

    pub fn validate(&self, device: DeviceConfig) -> Result<(), GroupError> {
        validate(&self.inputs, device.inputs, "inputs")?;
        validate(&self.outputs, device.outputs, "outputs")
    }

    /// The groups without those that do not fit `device`.
    pub fn fitted(mut self, device: DeviceConfig) -> Self {
        self.inputs.retain(|g| g.end() <= device.inputs);
        self.outputs.retain(|g| g.end() <= device.outputs);
        self
    }
}

fn pairs(channels: usize, prefix: &str) -> Vec<ChannelGroup> {
    (0..channels)
        .step_by(2)
        .map(|first| {
            let width = (channels - first).min(2);
            let name = if width == 2 {
                format!("{prefix} {}+{}", first + 1, first + 2)
            } else {
                format!("{prefix} {}", first + 1)
            };
            ChannelGroup {
                name,
                first,
                channels: width,
            }
        })
        .collect()
}

fn validate(
    groups: &[ChannelGroup],
    channels: usize,
    kind: &'static str,
) -> Result<(), GroupError> {
    for group in groups {
        if group.name.trim().is_empty() {
            return Err(GroupError::NoName);
        }
        if group.name.chars().count() > MAX_GROUP_NAME_CHARS
            || group.name.chars().any(char::is_control)
        {
            return Err(GroupError::InvalidName(group.name.clone()));
        }
        if group.channels == 0 {
            return Err(GroupError::Empty(group.name.clone()));
        }
        if group.end() > channels {
            return Err(GroupError::OutOfRange(group.name.clone(), channels, kind));
        }
    }
    let mut sorted: Vec<&ChannelGroup> = groups.iter().collect();
    sorted.sort_by_key(|g| g.first);
    for pair in sorted.windows(2) {
        if pair[0].end() > pair[1].first {
            return Err(GroupError::Overlap(
                pair[0].name.clone(),
                pair[1].name.clone(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(name: &str, first: usize, channels: usize) -> ChannelGroup {
        ChannelGroup {
            name: name.to_owned(),
            first,
            channels,
        }
    }

    const DEVICE: DeviceConfig = DeviceConfig {
        inputs: 5,
        outputs: 4,
    };

    #[test]
    fn stereo_pairs_cover_all_channels() {
        let groups = ChannelGroups::stereo_pairs(DEVICE);
        assert_eq!(
            groups.inputs,
            vec![
                group("In 1+2", 0, 2),
                group("In 3+4", 2, 2),
                group("In 5", 4, 1)
            ]
        );
        assert_eq!(groups.outputs.len(), 2);
        assert_eq!(groups.validate(DEVICE), Ok(()));
    }

    #[test]
    fn rejects_bad_groups() {
        let check = |inputs: Vec<ChannelGroup>| {
            ChannelGroups {
                inputs,
                outputs: vec![],
            }
            .validate(DEVICE)
        };
        assert_eq!(check(vec![group(" ", 0, 1)]), Err(GroupError::NoName));
        assert_eq!(
            check(vec![group("a", 0, 0)]),
            Err(GroupError::Empty("a".to_owned()))
        );
        assert_eq!(
            check(vec![group("a\n", 0, 1)]),
            Err(GroupError::InvalidName("a\n".to_owned()))
        );
        assert_eq!(
            check(vec![group("a", 4, 2)]),
            Err(GroupError::OutOfRange("a".to_owned(), 5, "inputs"))
        );
        assert_eq!(
            check(vec![group("b", 2, 2), group("a", 0, 3)]),
            Err(GroupError::Overlap("a".to_owned(), "b".to_owned()))
        );
        assert_eq!(check(vec![group("b", 2, 3), group("a", 0, 2)]), Ok(()));
    }

    #[test]
    fn fitting_drops_groups_beyond_the_device() {
        let groups = ChannelGroups::stereo_pairs(DeviceConfig {
            inputs: 8,
            outputs: 8,
        })
        .fitted(DEVICE);
        assert_eq!(groups.inputs.len(), 2);
        assert_eq!(groups.outputs.len(), 2);
    }
}
