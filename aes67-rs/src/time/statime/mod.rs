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

mod statime_linux;
use crate::{
    error::{ClockCreationError, ClockCreationResult, ClockResult},
    formats::FramesPerSecond,
    time::{MediaClock, PtpStatus, Time, Timestamp, monotonic_time, to_media_time},
};
use pnet::datalink::NetworkInterface;
use statime::Clock;
pub use statime_linux::*;
use tokio::sync::watch;

#[derive(Debug, Clone)]
pub struct StatimePtpMediaClock {
    sample_rate: FramesPerSecond,
    statime_ptp_clock: StatimeClock,
    ptp_status: watch::Receiver<PtpStatus>,
}

impl StatimePtpMediaClock {
    pub fn sample_rate(&self) -> FramesPerSecond {
        self.sample_rate
    }

    /// The status of the internal PTP client.
    pub fn ptp_status(&self) -> watch::Receiver<PtpStatus> {
        self.ptp_status.clone()
    }

    pub fn new(iface: NetworkInterface, sample_rate: FramesPerSecond) -> ClockCreationResult<Self> {
        let ip = iface
            .ips
            .first()
            .ok_or_else(|| ClockCreationError::NoIPAddressForNIC(iface.name.clone()))?
            .ip();
        let (statime_ptp_clock, ptp_status) = statime_linux(iface, ip);
        Ok(StatimePtpMediaClock {
            sample_rate,
            statime_ptp_clock,
            ptp_status,
        })
    }
}

impl MediaClock for StatimePtpMediaClock {
    fn current_time(&mut self) -> ClockResult<Time> {
        let system_time = monotonic_time()?;
        let ptp_time = self.statime_ptp_clock.now();
        let ptp_time = Timestamp {
            seconds: ptp_time.secs(),
            nanos: ptp_time.subsec_nanos(),
        };
        let media_time = to_media_time(ptp_time, self.sample_rate);
        Ok(Time {
            media_time,
            ptp_time,
            system_time,
        })
    }
}
