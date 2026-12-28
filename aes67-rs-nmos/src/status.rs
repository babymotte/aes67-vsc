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

//! What the backend tells the node about the health of its streams. The node turns it into the statuses
//! of the monitors controllers see (BCP-008-01 and BCP-008-02).

use crate::ids::StreamKey;
pub use nmos_rs::bcp_008_01::v1_0::Health;
use std::collections::BTreeMap;

/// The current state of all configured streams, also of those that are stopped.
///
/// States are reported as they are at the moment: the monitors delay and count changes as the
/// specifications demand.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamStatuses {
    pub senders: BTreeMap<StreamKey, StreamStatus>,
    pub receivers: BTreeMap<StreamKey, StreamStatus>,
    pub synchronization: Synchronization,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Condition {
    pub health: Health,
    /// Why the condition is not healthy, e.g. `eth0 is down`.
    pub message: Option<String>,
}

impl Condition {
    pub fn healthy() -> Self {
        Self {
            health: Health::Healthy,
            message: None,
        }
    }

    pub fn partially_healthy(message: impl Into<String>) -> Self {
        Self {
            health: Health::PartiallyHealthy,
            message: Some(message.into()),
        }
    }

    pub fn unhealthy(message: impl Into<String>) -> Self {
        Self {
            health: Health::Unhealthy,
            message: Some(message.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct StreamStatus {
    /// The network interfaces the stream uses: partially healthy if some of them are down, unhealthy if
    /// all are.
    pub link: Condition,
    /// Whether the packets arrive (connection status of a receiver) or are sent (transmission status of
    /// a sender). `None` if it is unknown or the stream is stopped.
    pub transport: Option<Condition>,
    /// Whether the received stream is valid (stream status of a receiver), or whether there is something
    /// valid to send (essence status of a sender). `None` if it is unknown or the stream is stopped.
    pub content: Option<Condition>,
    /// What the backend can count, also while the stream is stopped.
    pub counters: Vec<Counter>,
}

/// What the media clock follows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Synchronization {
    /// `None` if the clock follows no external source, or is the source itself.
    pub condition: Option<Condition>,
    /// The source and the interface it is received on, e.g. `00-1d-c1-ff-fe-0f-fa-d0 on eth0`. `None` if
    /// there is none.
    pub source: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CounterKind {
    /// Packets a receiver never received.
    Lost,
    /// Packets a receiver received too late.
    Late,
    /// Errors while sending.
    TransmissionError,
}

/// The number of packets something happened to since the stream was started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Counter {
    pub kind: CounterKind,
    /// Identifies the counter among those of the same kind.
    pub name: String,
    pub description: String,
    /// Starts at 0 whenever the stream is started.
    pub value: u64,
}
