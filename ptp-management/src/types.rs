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

//! PTP data types and the data sets that can be queried.

use crate::message::Reader;
use crate::{Error, Result};
use std::fmt;

/// An 8 byte PTP clock identity, displayed like linuxptp does (`001dc1.fffe.0ffad0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ClockIdentity(pub [u8; 8]);

impl ClockIdentity {
    /// The clock identity PTP implementations derive from a 48 bit MAC address by default (EUI-64 with
    /// `ff:fe` inserted in the middle).
    pub fn from_mac(mac: [u8; 6]) -> Self {
        ClockIdentity([mac[0], mac[1], mac[2], 0xff, 0xfe, mac[3], mac[4], mac[5]])
    }
}

impl fmt::Display for ClockIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = &self.0;
        write!(
            f,
            "{:02x}{:02x}{:02x}.{:02x}{:02x}.{:02x}{:02x}{:02x}",
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]
        )
    }
}

/// A clock identity plus port number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PortIdentity {
    pub clock_identity: ClockIdentity,
    pub port_number: u16,
}

impl fmt::Display for PortIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-{}", self.clock_identity, self.port_number)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockQuality {
    pub clock_class: u8,
    pub clock_accuracy: u8,
    pub offset_scaled_log_variance: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortState {
    Initializing,
    Faulty,
    Disabled,
    Listening,
    PreMaster,
    Master,
    Passive,
    Uncalibrated,
    Slave,
    /// linuxptp specific
    GrandMaster,
    Other(u8),
}

impl From<u8> for PortState {
    fn from(value: u8) -> Self {
        match value {
            1 => PortState::Initializing,
            2 => PortState::Faulty,
            3 => PortState::Disabled,
            4 => PortState::Listening,
            5 => PortState::PreMaster,
            6 => PortState::Master,
            7 => PortState::Passive,
            8 => PortState::Uncalibrated,
            9 => PortState::Slave,
            10 => PortState::GrandMaster,
            other => PortState::Other(other),
        }
    }
}

/// `DEFAULT_DATA_SET`
#[derive(Debug, Clone, PartialEq)]
pub struct DefaultDataSet {
    pub two_step: bool,
    pub slave_only: bool,
    pub number_ports: u16,
    pub priority1: u8,
    pub clock_quality: ClockQuality,
    pub priority2: u8,
    pub clock_identity: ClockIdentity,
    pub domain_number: u8,
}

/// `CURRENT_DATA_SET`
#[derive(Debug, Clone, PartialEq)]
pub struct CurrentDataSet {
    pub steps_removed: u16,
    pub offset_from_master_ns: f64,
    pub mean_path_delay_ns: f64,
}

/// `PARENT_DATA_SET`
#[derive(Debug, Clone, PartialEq)]
pub struct ParentDataSet {
    pub parent_port_identity: PortIdentity,
    pub parent_stats: bool,
    pub observed_parent_offset_scaled_log_variance: u16,
    pub observed_parent_clock_phase_change_rate: i32,
    pub grandmaster_priority1: u8,
    pub grandmaster_clock_quality: ClockQuality,
    pub grandmaster_priority2: u8,
    pub grandmaster_identity: ClockIdentity,
}

/// `TIME_STATUS_NP` (linuxptp specific)
#[derive(Debug, Clone, PartialEq)]
pub struct TimeStatus {
    pub master_offset_ns: i64,
    pub ingress_time_ns: i64,
    pub cumulative_scaled_rate_offset: i32,
    pub scaled_last_gm_phase_change: i32,
    pub gm_time_base_indicator: u16,
    pub last_gm_phase_change_ns: f64,
    pub gm_present: bool,
    pub gm_identity: ClockIdentity,
}

/// `PORT_DATA_SET`
#[derive(Debug, Clone, PartialEq)]
pub struct PortDataSet {
    pub port_identity: PortIdentity,
    pub port_state: PortState,
    pub log_min_delay_req_interval: i8,
    pub peer_mean_path_delay_ns: f64,
    pub log_announce_interval: i8,
    pub announce_receipt_timeout: u8,
    pub log_sync_interval: i8,
    pub delay_mechanism: u8,
    pub log_min_pdelay_req_interval: i8,
    pub version_number: u8,
}

/// `PORT_PROPERTIES_NP` (linuxptp specific; only answered on ptp4l's read-write socket)
#[derive(Debug, Clone, PartialEq)]
pub struct PortProperties {
    pub port_identity: PortIdentity,
    pub port_state: PortState,
    pub timestamping: u8,
    pub interface: String,
}

/// A data set that can be read with a management `GET`.
pub trait DataSet: Sized {
    const ID: ManagementId;
    /// Whether the data set exists once per port (answered by every port) rather than once per clock.
    const PER_PORT: bool;
    fn parse(data: &[u8]) -> Result<Self>;
}

/// The management ID of a data set or command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ManagementId(pub u16);

impl ManagementId {
    pub const DEFAULT_DATA_SET: Self = Self(0x2000);
    pub const CURRENT_DATA_SET: Self = Self(0x2001);
    pub const PARENT_DATA_SET: Self = Self(0x2002);
    pub const PORT_DATA_SET: Self = Self(0x2004);
    pub const TIME_STATUS_NP: Self = Self(0xC000);
    pub const PORT_PROPERTIES_NP: Self = Self(0xC004);
}

impl fmt::Display for ManagementId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#06x}", self.0)
    }
}

impl DataSet for DefaultDataSet {
    const ID: ManagementId = ManagementId::DEFAULT_DATA_SET;
    const PER_PORT: bool = false;

    fn parse(data: &[u8]) -> Result<Self> {
        let mut r = Reader::new(data);
        let flags = r.u8()?;
        r.skip(1)?;
        Ok(Self {
            two_step: flags & 0x01 != 0,
            slave_only: flags & 0x02 != 0,
            number_ports: r.u16()?,
            priority1: r.u8()?,
            clock_quality: r.clock_quality()?,
            priority2: r.u8()?,
            clock_identity: r.clock_identity()?,
            domain_number: r.u8()?,
        })
    }
}

impl DataSet for CurrentDataSet {
    const ID: ManagementId = ManagementId::CURRENT_DATA_SET;
    const PER_PORT: bool = false;

    fn parse(data: &[u8]) -> Result<Self> {
        let mut r = Reader::new(data);
        Ok(Self {
            steps_removed: r.u16()?,
            offset_from_master_ns: r.time_interval()?,
            mean_path_delay_ns: r.time_interval()?,
        })
    }
}

impl DataSet for ParentDataSet {
    const ID: ManagementId = ManagementId::PARENT_DATA_SET;
    const PER_PORT: bool = false;

    fn parse(data: &[u8]) -> Result<Self> {
        let mut r = Reader::new(data);
        let parent_port_identity = r.port_identity()?;
        let parent_stats = r.u8()? != 0;
        r.skip(1)?;
        Ok(Self {
            parent_port_identity,
            parent_stats,
            observed_parent_offset_scaled_log_variance: r.u16()?,
            observed_parent_clock_phase_change_rate: r.i32()?,
            grandmaster_priority1: r.u8()?,
            grandmaster_clock_quality: r.clock_quality()?,
            grandmaster_priority2: r.u8()?,
            grandmaster_identity: r.clock_identity()?,
        })
    }
}

impl DataSet for TimeStatus {
    const ID: ManagementId = ManagementId::TIME_STATUS_NP;
    const PER_PORT: bool = false;

    fn parse(data: &[u8]) -> Result<Self> {
        let mut r = Reader::new(data);
        let master_offset_ns = r.i64()?;
        let ingress_time_ns = r.i64()?;
        let cumulative_scaled_rate_offset = r.i32()?;
        let scaled_last_gm_phase_change = r.i32()?;
        let gm_time_base_indicator = r.u16()?;
        // ScaledNs: 96 bit nanoseconds plus 16 bit fractional nanoseconds
        let ns_msb = r.u16()?;
        let ns_lsb = r.u64()?;
        let fractional_ns = r.u16()?;
        let last_gm_phase_change_ns =
            (((ns_msb as u128) << 64) | ns_lsb as u128) as f64 + fractional_ns as f64 / 65536.0;
        Ok(Self {
            master_offset_ns,
            ingress_time_ns,
            cumulative_scaled_rate_offset,
            scaled_last_gm_phase_change,
            gm_time_base_indicator,
            last_gm_phase_change_ns,
            gm_present: r.i32()? != 0,
            gm_identity: r.clock_identity()?,
        })
    }
}

impl DataSet for PortDataSet {
    const ID: ManagementId = ManagementId::PORT_DATA_SET;
    const PER_PORT: bool = true;

    fn parse(data: &[u8]) -> Result<Self> {
        let mut r = Reader::new(data);
        Ok(Self {
            port_identity: r.port_identity()?,
            port_state: r.u8()?.into(),
            log_min_delay_req_interval: r.i8()?,
            peer_mean_path_delay_ns: r.time_interval()?,
            log_announce_interval: r.i8()?,
            announce_receipt_timeout: r.u8()?,
            log_sync_interval: r.i8()?,
            delay_mechanism: r.u8()?,
            log_min_pdelay_req_interval: r.i8()?,
            version_number: r.u8()?,
        })
    }
}

impl DataSet for PortProperties {
    const ID: ManagementId = ManagementId::PORT_PROPERTIES_NP;
    const PER_PORT: bool = true;

    fn parse(data: &[u8]) -> Result<Self> {
        let mut r = Reader::new(data);
        let port_identity = r.port_identity()?;
        let port_state = r.u8()?.into();
        let timestamping = r.u8()?;
        let interface = r.text()?;
        if interface.is_empty() {
            return Err(Error::Malformed("empty interface name"));
        }
        Ok(Self {
            port_identity,
            port_state,
            timestamping,
            interface,
        })
    }
}
