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

//! The routing matrix between AES67 streams and the fixed channels of the virtual sound card's device.
//!
//! The device has a fixed number of inputs (audio from the network, filled by receivers) and outputs
//! (audio to the network, read by senders). Every destination picks at most one source: each device
//! input takes one receiver channel, each sender channel takes one device output. A source may feed
//! several destinations, but two sources never meet in one destination, so nothing is ever mixed.

use aes67_rs::formats::SessionId;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use thiserror::Error;

/// The number of device inputs and outputs if none are configured.
pub const DEFAULT_DEVICE_CHANNELS: usize = 64;

/// The largest number of device inputs or outputs that can be configured.
pub const MAX_DEVICE_CHANNELS: usize = 512;

/// The channels of the virtual sound card's device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceConfig {
    /// Channels carrying audio from the network to the host, filled by receivers.
    pub inputs: usize,
    /// Channels carrying audio from the host to the network, read by senders.
    pub outputs: usize,
}

impl Default for DeviceConfig {
    fn default() -> Self {
        Self {
            inputs: DEFAULT_DEVICE_CHANNELS,
            outputs: DEFAULT_DEVICE_CHANNELS,
        }
    }
}

impl DeviceConfig {
    /// The configuration with both channel counts limited to `1..=MAX_DEVICE_CHANNELS`.
    pub fn clamped(self) -> Self {
        Self {
            inputs: self.inputs.clamp(1, MAX_DEVICE_CHANNELS),
            outputs: self.outputs.clamp(1, MAX_DEVICE_CHANNELS),
        }
    }
}

/// One channel of a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiverChannel {
    pub receiver: SessionId,
    pub channel: usize,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RoutingError {
    #[error("device input {0} does not exist")]
    InvalidInput(usize),
    #[error("device output {0} does not exist")]
    InvalidOutput(usize),
    #[error("sender {0} has no channel {1}")]
    InvalidSenderChannel(SessionId, usize),
}

/// Which stream channel is patched to which device channel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Routing {
    /// The source of each device input, indexed by device input.
    pub inputs: Vec<Option<ReceiverChannel>>,
    /// The device output each channel of a sender takes, indexed by sender channel.
    pub senders: BTreeMap<SessionId, Vec<Option<usize>>>,
}

impl Routing {
    /// Adapt the routing to the device's channel counts: device inputs are added or removed at the end,
    /// sender channels taking a device output that no longer exists become unpatched.
    pub fn fit(&mut self, device: DeviceConfig) {
        self.inputs.resize(device.inputs, None);
        for output in self.senders.values_mut().flatten() {
            if output.is_some_and(|o| o >= device.outputs) {
                *output = None;
            }
        }
    }

    /// Forget the patches of streams that no longer exist.
    pub fn prune(&mut self, receivers: &BTreeSet<SessionId>, senders: &BTreeSet<SessionId>) {
        for input in &mut self.inputs {
            if input.is_some_and(|c| !receivers.contains(&c.receiver)) {
                *input = None;
            }
        }
        self.senders.retain(|id, _| senders.contains(id));
    }

    /// Patch a receiver with `channels` channels to the first block of as many free, contiguous device
    /// inputs, unless any of its channels is patched already. Returns whether the receiver is patched.
    pub fn patch_receiver(&mut self, id: SessionId, channels: usize) -> bool {
        if self.inputs.iter().flatten().any(|c| c.receiver == id) {
            return true;
        }
        let Some(first) = free_block(self.inputs.iter().map(Option::is_none), channels) else {
            return false;
        };
        for (channel, input) in self.inputs[first..first + channels].iter_mut().enumerate() {
            *input = Some(ReceiverChannel {
                receiver: id,
                channel,
            });
        }
        true
    }

    /// Patch a sender with `channels` channels to the first block of as many contiguous device outputs
    /// no other sender takes, unless it has a patch already. An existing patch is adapted to the channel
    /// count. Returns whether any of the sender's channels is patched.
    pub fn patch_sender(&mut self, id: SessionId, channels: usize, device_outputs: usize) -> bool {
        if let Some(outputs) = self.senders.get_mut(&id) {
            outputs.resize(channels, None);
            return outputs.iter().any(Option::is_some);
        }

        let taken: BTreeSet<usize> = self.senders.values().flatten().flatten().copied().collect();
        let block = free_block((0..device_outputs).map(|o| !taken.contains(&o)), channels);
        let outputs = match block {
            Some(first) => (first..first + channels).map(Some).collect(),
            None => vec![None; channels],
        };
        self.senders.insert(id, outputs);
        block.is_some()
    }

    /// Give a sender a patch with `channels` channels. Channels it didn't have before take no device
    /// output. A sender with a patch is not patched automatically anymore when it is started.
    pub fn resize_sender(&mut self, id: SessionId, channels: usize) {
        self.senders.entry(id).or_default().resize(channels, None);
    }

    /// Patch a receiver channel to a device input, or unpatch the input.
    pub fn set_input(
        &mut self,
        input: usize,
        source: Option<ReceiverChannel>,
    ) -> Result<(), RoutingError> {
        let slot = self
            .inputs
            .get_mut(input)
            .ok_or(RoutingError::InvalidInput(input))?;
        *slot = source;
        Ok(())
    }

    /// Patch a sender channel to a device output, or unpatch it. The sender must have a patch already,
    /// which it gets when it is started; `channels` is its current channel count.
    pub fn set_sender_output(
        &mut self,
        sender: SessionId,
        channel: usize,
        output: Option<usize>,
        device_outputs: usize,
    ) -> Result<(), RoutingError> {
        if output.is_some_and(|o| o >= device_outputs) {
            return Err(RoutingError::InvalidOutput(output.unwrap_or_default()));
        }
        let slot = self
            .senders
            .get_mut(&sender)
            .and_then(|outputs| outputs.get_mut(channel))
            .ok_or(RoutingError::InvalidSenderChannel(sender, channel))?;
        *slot = output;
        Ok(())
    }
}

/// The index of the first run of `len` consecutive `true` values.
fn free_block(free: impl Iterator<Item = bool>, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let mut run = 0;
    for (i, free) in free.enumerate() {
        run = if free { run + 1 } else { 0 };
        if run == len {
            return Some(i + 1 - len);
        }
    }
    None
}

#[cfg(test)]
mod test {
    use super::*;

    fn device(inputs: usize, outputs: usize) -> DeviceConfig {
        DeviceConfig { inputs, outputs }
    }

    fn routing(inputs: usize) -> Routing {
        let mut routing = Routing::default();
        routing.fit(device(inputs, inputs));
        routing
    }

    fn rx(receiver: SessionId, channel: usize) -> Option<ReceiverChannel> {
        Some(ReceiverChannel { receiver, channel })
    }

    #[test]
    fn receivers_take_the_next_free_inputs() {
        let mut routing = routing(8);
        assert!(routing.patch_receiver(1, 2));
        assert!(routing.patch_receiver(2, 3));
        assert_eq!(
            routing.inputs,
            vec![
                rx(1, 0),
                rx(1, 1),
                rx(2, 0),
                rx(2, 1),
                rx(2, 2),
                None,
                None,
                None
            ]
        );
    }

    #[test]
    fn senders_can_be_patched_before_they_are_started() {
        let mut routing = routing(8);
        assert!(routing.set_sender_output(1, 0, Some(5), 8).is_err());
        routing.resize_sender(1, 2);
        routing.set_sender_output(1, 0, Some(5), 8).expect("valid");
        assert!(routing.patch_sender(1, 2, 8));
        assert_eq!(routing.senders[&1], vec![Some(5), None]);
        routing.resize_sender(1, 3);
        assert_eq!(routing.senders[&1], vec![Some(5), None, None]);
    }

    #[test]
    fn receivers_need_a_contiguous_block() {
        let mut routing = routing(6);
        routing.set_input(2, rx(9, 0)).expect("valid input");
        assert!(routing.patch_receiver(1, 3));
        assert_eq!(routing.inputs[3..], [rx(1, 0), rx(1, 1), rx(1, 2)]);
        assert!(!routing.patch_receiver(2, 3), "no block of three left");
        assert!(routing.patch_receiver(3, 2));
        assert_eq!(routing.inputs[..2], [rx(3, 0), rx(3, 1)]);
    }

    #[test]
    fn patched_receivers_keep_their_patch() {
        let mut routing = routing(4);
        routing.set_input(3, rx(1, 1)).expect("valid input");
        assert!(routing.patch_receiver(1, 2));
        assert_eq!(routing.inputs, vec![None, None, None, rx(1, 1)]);
    }

    #[test]
    fn senders_take_outputs_no_other_sender_takes() {
        let mut routing = routing(4);
        assert!(routing.patch_sender(1, 2, 4));
        assert!(routing.patch_sender(2, 2, 4));
        assert!(!routing.patch_sender(3, 1, 4));
        assert_eq!(routing.senders[&1], vec![Some(0), Some(1)]);
        assert_eq!(routing.senders[&2], vec![Some(2), Some(3)]);
        assert_eq!(routing.senders[&3], vec![None]);
    }

    #[test]
    fn existing_sender_patches_follow_the_channel_count() {
        let mut routing = routing(8);
        routing.patch_sender(1, 2, 8);
        assert!(routing.patch_sender(1, 3, 8));
        assert_eq!(routing.senders[&1], vec![Some(0), Some(1), None]);
        routing.patch_sender(1, 1, 8);
        assert_eq!(routing.senders[&1], vec![Some(0)]);
    }

    #[test]
    fn outputs_can_feed_several_senders() {
        let mut routing = routing(4);
        routing.patch_sender(1, 2, 4);
        routing.patch_sender(2, 2, 4);
        routing
            .set_sender_output(2, 0, Some(0), 4)
            .expect("valid patch");
        assert_eq!(routing.senders[&2], vec![Some(0), Some(3)]);
        assert_eq!(
            routing.set_sender_output(2, 2, Some(0), 4),
            Err(RoutingError::InvalidSenderChannel(2, 2))
        );
        assert_eq!(
            routing.set_sender_output(2, 0, Some(4), 4),
            Err(RoutingError::InvalidOutput(4))
        );
    }

    #[test]
    fn fitting_to_a_smaller_device_drops_channels() {
        let mut routing = routing(4);
        routing.patch_receiver(1, 4);
        routing.patch_sender(1, 4, 4);
        routing.fit(device(2, 2));
        assert_eq!(routing.inputs, vec![rx(1, 0), rx(1, 1)]);
        assert_eq!(routing.senders[&1], vec![Some(0), Some(1), None, None]);
        routing.fit(device(3, 3));
        assert_eq!(routing.inputs, vec![rx(1, 0), rx(1, 1), None]);
    }

    #[test]
    fn pruning_frees_the_channels_of_deleted_streams() {
        let mut routing = routing(4);
        routing.patch_receiver(1, 2);
        routing.patch_receiver(2, 2);
        routing.patch_sender(3, 2, 4);
        routing.prune(&BTreeSet::from([2]), &BTreeSet::new());
        assert_eq!(routing.inputs, vec![None, None, rx(2, 0), rx(2, 1)]);
        assert!(routing.senders.is_empty());
        assert!(routing.patch_receiver(4, 2));
        assert_eq!(routing.inputs[..2], [rx(4, 0), rx(4, 1)]);
    }

    #[test]
    fn routing_round_trips_through_json() {
        let mut routing = routing(2);
        routing.patch_receiver(123, 1);
        routing.patch_sender(456, 1, 2);
        let json = serde_json::to_string(&routing).expect("serializable");
        assert_eq!(
            json,
            r#"{"inputs":[{"receiver":123,"channel":0},null],"senders":{"456":[0]}}"#
        );
        let parsed: Routing = serde_json::from_str(&json).expect("parsable");
        assert_eq!(parsed, routing);
    }
}
