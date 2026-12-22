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

use crate::{ids::StreamKey, registration::discovery::RegistrySettings};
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
    /// The host name of the machine.
    pub hostname: String,
    /// The port the APIs are served on.
    pub http_port: u16,
    /// The addresses the APIs are reachable at, and the node is advertised on.
    pub api_addresses: Vec<IpAddr>,
    /// The network interfaces the node is advertised on.
    pub api_interfaces: Vec<String>,
    pub clock: ClockDescription,
    /// The network interfaces of the node, at least those the streams use.
    pub interfaces: Vec<InterfaceDescription>,
    /// The networks streams can use: one, or two for SMPTE ST 2022-7. Their order is the order of the
    /// legs in IS-05 transport parameters.
    pub legs: Vec<LegDescription>,
    pub senders: Vec<SenderDescription>,
    pub receivers: Vec<ReceiverDescription>,
    /// Where the node finds a Registration API to register with.
    pub registry: RegistrySettings,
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
    pub channel_labels: Vec<String>,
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
    pub channels: usize,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiverSource {
    /// The sender's address.
    pub source_ip: Option<IpAddr>,
    /// The address packets are sent to: a multicast group or the receiver's own address.
    pub destination_ip: IpAddr,
    pub destination_port: u16,
}
