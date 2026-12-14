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

//! The status of a media clock, for monitoring.

use crate::{
    legs::{Leg, Legs},
    time::{ClockIdentity, PortState, PtpStatus},
};
use serde::Serialize;
use std::time::SystemTime;

/// What a media clock follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ClockSource {
    /// The system clock (`CLOCK_TAI`).
    System,
    /// The PTP hardware clock of one network interface, or of two for SMPTE ST 2022-7.
    Phc,
    /// The internal PTP client.
    Statime,
}

/// The status of a media clock following one PHC, or one per network with failover.
#[derive(Debug, Clone, PartialEq)]
pub struct PhcStatus {
    /// The PHC the media clock follows. `None` while no PHC can be used and the media clock keeps
    /// running on its last rate estimate.
    pub followed_leg: Option<Leg>,
    /// The difference between the primary and the secondary PHC in ns when both were last usable.
    pub leg_difference_ns: Option<i64>,
    /// How often the media clock switched from one PHC to the other.
    pub failovers: u64,
    pub last_failover: Option<Failover>,
    pub legs: Legs<PhcLegStatus>,
}

/// A switch of the media clock from one PHC to the other.
#[derive(Debug, Clone, PartialEq)]
pub struct Failover {
    pub from: Leg,
    pub to: Leg,
    /// How much the media clock's time changed by the switch.
    pub time_change_ns: i64,
    pub time: SystemTime,
}

/// The status of one PHC.
#[derive(Debug, Clone, PartialEq)]
pub struct PhcLegStatus {
    /// The network interface the PHC belongs to.
    pub interface: String,
    /// The PHC device, e.g. `/dev/ptp1`.
    pub device: String,
    /// Whether the network interface has a link, `None` if unknown.
    pub link_up: Option<bool>,
    /// Why the PHC cannot be followed, `None` if it can.
    pub unusable_reason: Option<String>,
    /// The rate of the PHC relative to `CLOCK_MONOTONIC_RAW`, minus 1, in ppm.
    pub frequency_offset_ppm: f64,
    /// The status of the PTP daemon synchronizing the PHC.
    pub ptp: PtpStatus,
}

impl PhcLegStatus {
    pub fn usable(&self) -> bool {
        self.unusable_reason.is_none()
    }

    /// The part of the status that changes on events, as opposed to measurements.
    fn state(&self) -> LegState<'_> {
        let ptp = match &self.ptp {
            PtpStatus::Unknown => PtpState::Unknown,
            PtpStatus::Unavailable { reason } => PtpState::Unavailable(reason),
            PtpStatus::Available(info) => PtpState::Available(info.port_state, info.grandmaster()),
        };
        (self.link_up, &self.unusable_reason, ptp)
    }
}

type LegState<'a> = (Option<bool>, &'a Option<String>, PtpState<'a>);

#[derive(PartialEq)]
enum PtpState<'a> {
    Unknown,
    Unavailable(&'a str),
    Available(Option<PortState>, Option<ClockIdentity>),
}

impl PhcStatus {
    /// Whether anything other than measurements (offsets, rates, path delays) differs, i.e. something
    /// happened that should be reported right away.
    pub fn state_differs(&self, other: &PhcStatus) -> bool {
        self.followed_leg != other.followed_leg
            || self.failovers != other.failovers
            || self.legs.primary.state() != other.legs.primary.state()
            || self.legs.secondary.as_ref().map(PhcLegStatus::state)
                != other.legs.secondary.as_ref().map(PhcLegStatus::state)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn status() -> PhcStatus {
        let leg = PhcLegStatus {
            interface: "eth0".to_owned(),
            device: "/dev/ptp0".to_owned(),
            link_up: Some(true),
            unusable_reason: None,
            frequency_offset_ppm: 1.5,
            ptp: PtpStatus::Unknown,
        };
        PhcStatus {
            followed_leg: Some(Leg::Primary),
            leg_difference_ns: Some(10),
            failovers: 0,
            last_failover: None,
            legs: Legs::redundant(leg.clone(), leg),
        }
    }

    #[test]
    fn measurements_are_no_state_change() {
        let mut changed = status();
        changed.leg_difference_ns = Some(20);
        changed.legs.primary.frequency_offset_ppm = 2.0;
        assert!(!status().state_differs(&changed));
    }

    #[test]
    fn events_are_state_changes() {
        let mut changed = status();
        changed.followed_leg = Some(Leg::Secondary);
        assert!(status().state_differs(&changed));

        let mut changed = status();
        if let Some(secondary) = &mut changed.legs.secondary {
            secondary.link_up = Some(false);
        }
        assert!(status().state_differs(&changed));

        let mut changed = status();
        changed.legs.primary.unusable_reason = Some("its network link is down".to_owned());
        assert!(status().state_differs(&changed));

        let mut changed = status();
        changed.legs.primary.ptp = PtpStatus::Unavailable {
            reason: "no answer".to_owned(),
        };
        assert!(status().state_differs(&changed));
    }
}
