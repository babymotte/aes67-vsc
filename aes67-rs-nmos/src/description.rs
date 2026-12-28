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

//! What the backend tells the node about itself. The node turns it into NMOS resources and works out
//! which of them changed.

use crate::{control::ControlSettings, ids::StreamKey, registration::discovery::RegistrySettings};
use std::net::IpAddr;
use uuid::Uuid;

/// Everything the node publishes. The backend sends a new description whenever something may have
/// changed; resources that come out the same keep their version.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeDescription {
    /// Resource ids are derived from it, see [`crate::ids`].
    pub seed: Uuid,
    pub label: String,
    pub description: String,
    pub asset: AssetDescription,
    /// The host name of the machine.
    pub hostname: String,
    /// The port the APIs are served on.
    pub http_port: u16,
    /// The addresses the APIs are reachable at, and the node is advertised on.
    pub api_addresses: Vec<IpAddr>,
    /// The network interfaces the node is advertised on.
    pub api_interfaces: Vec<String>,
    pub clock: ClockDescription,
    pub device: DeviceDescription,
    /// The network interfaces of the node, at least those the streams use.
    pub interfaces: Vec<InterfaceDescription>,
    /// The networks streams can use: one, or two for SMPTE ST 2022-7. Their order is the order of the
    /// legs in IS-05 transport parameters.
    pub legs: Vec<LegDescription>,
    pub senders: Vec<SenderDescription>,
    pub receivers: Vec<ReceiverDescription>,
    /// Where the node finds a Registration API to register with.
    pub registry: RegistrySettings,
    /// What controllers have set through the control protocol, as last given to
    /// [`store_control_settings`](crate::ConnectionBackend::store_control_settings) before the start. Only
    /// that of the first description is used.
    pub control_settings: ControlSettings,
}

/// What the node and its device are (BCP-002-02). The node id serves as the instance identifier.
#[derive(Debug, Clone, PartialEq)]
pub struct AssetDescription {
    pub manufacturer: String,
    /// Also the name of the natural group all streams belong to (BCP-002-01), so it must neither
    /// change nor contain a colon.
    pub product: String,
    /// The version of the product.
    pub version: String,
    /// What the device does, e.g. `Decoder`.
    pub function: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ClockDescription {
    /// The streams are timed by a clock that follows no reference.
    Internal,
    /// The streams are timed by a clock synchronized by PTP.
    Ptp {
        traceable: bool,
        /// The grandmaster, or the clock itself while it follows none.
        gmid: [u8; 8],
        locked: bool,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct InterfaceDescription {
    pub name: String,
    pub mac: Option<[u8; 6]>,
}

/// The audio device applications use, and what its inputs are connected to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceDescription {
    /// The source of each input, `None` for silence.
    pub inputs: Vec<Option<ReceiverChannel>>,
    /// The number of outputs, which senders take their channels from.
    pub outputs: usize,
}

/// One channel of a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiverChannel {
    pub receiver: StreamKey,
    /// Counted from 0.
    pub channel: usize,
}

/// The network interface of one leg.
#[derive(Debug, Clone, PartialEq)]
pub struct LegDescription {
    pub interface: String,
    /// Its current address, if it has one.
    pub address: Option<IpAddr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SenderDescription {
    pub key: StreamKey,
    pub label: String,
    /// The role in the natural group (BCP-002-01), see [`ReceiverDescription::group_role`].
    pub group_role: String,
    pub channel_labels: Vec<String>,
    /// The output of the audio device each channel takes, `None` for silence. Channels at the end may
    /// be missing, they are silent, too.
    pub device_outputs: Vec<Option<usize>>,
    pub sample_rate: u32,
    /// 16 or 24
    pub bit_depth: u8,
    /// Where the sender sends to on each leg, `None` on legs it doesn't send on. As many as there are
    /// [`NodeDescription::legs`].
    pub destinations: Vec<Option<(IpAddr, u16)>>,
    /// Whether the sender is sending.
    pub running: bool,
    /// The session description while the sender is sending.
    pub sdp: Option<String>,
    /// The receiver the sender was last connected to through IS-05.
    pub receiver_id: Option<Uuid>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReceiverDescription {
    pub key: StreamKey,
    pub label: String,
    /// The role in the natural group (BCP-002-01). It must never change, not contain a colon and be
    /// unique among all senders and receivers: the specification lets a sender and a receiver share
    /// one, but the AMWA NMOS Testing Tool does not.
    pub group_role: String,
    pub channel_labels: Vec<String>,
    pub capabilities: ReceiverCapabilities,
    /// What the receiver receives on each leg, `None` on legs it doesn't receive on. As many as there
    /// are [`NodeDescription::legs`].
    pub sources: Vec<Option<ReceiverSource>>,
    /// Whether the receiver is receiving.
    pub running: bool,
    /// The sender the receiver was last connected to through IS-05.
    pub sender_id: Option<Uuid>,
    /// The session description it was last connected with through IS-05.
    pub sdp: Option<String>,
}

/// Which streams a receiver can be connected to (BCP-004-01), besides being 16 or 24 bit linear PCM.
#[derive(Debug, Clone, PartialEq)]
pub struct ReceiverCapabilities {
    /// The largest channel count of a stream, not the one the receiver is configured for.
    pub max_channels: u32,
    /// The only sample rate streams can have, `None` if it is unknown.
    pub sample_rate: Option<u32>,
    /// The longest packet time in milliseconds, `None` if it is unknown.
    pub max_packet_time: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiverSource {
    /// The sender's address.
    pub source_ip: Option<IpAddr>,
    /// The address packets are sent to: a multicast group or the receiver's own address.
    pub destination_ip: IpAddr,
    pub destination_port: u16,
}
