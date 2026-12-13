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

//! Monitoring backends: where the reports of the monitoring pipeline end up.
//!
//! Important events (lost or late packets, legs going down, muting, excessive link offsets, packet
//! time changes) are always written to the log, whichever backend is selected. Backends that publish
//! the full state and statistics are behind a cargo feature of the same name.

mod log;
#[cfg(feature = "worterbuch")]
mod worterbuch;

use crate::monitoring::Report;
use std::fmt;
use tokio::sync::broadcast;
use tosub::Subsystem;

/// Selects where monitoring reports are published, in addition to logging important events.
#[derive(Clone, Default)]
pub enum MonitoringBackend {
    /// Only writes important events to the log and drops all other statistics.
    #[default]
    Log,
    /// Also publishes the state and statistics of the virtual sound card and all its senders and
    /// receivers to worterbuch.
    #[cfg(feature = "worterbuch")]
    Worterbuch(worterbuch_client::Worterbuch),
}

/// Writes important events to the log. This runs with every backend.
pub(super) async fn log_events(
    subsys: Subsystem,
    rx: broadcast::Receiver<Report>,
) -> Result<(), &'static str> {
    log::run(subsys, rx).await
}

impl MonitoringBackend {
    /// Whether the backend publishes anything beyond the log.
    pub(super) fn publishes(&self) -> bool {
        !matches!(self, MonitoringBackend::Log)
    }

    /// Publish reports. Returns immediately for a backend that doesn't publish anything.
    #[cfg_attr(not(feature = "worterbuch"), allow(unused_variables))]
    pub(super) async fn run(
        self,
        subsys: Subsystem,
        client_name: String,
        rx: broadcast::Receiver<Report>,
    ) -> Result<(), &'static str> {
        match self {
            MonitoringBackend::Log => Ok(()),
            #[cfg(feature = "worterbuch")]
            MonitoringBackend::Worterbuch(wb) => worterbuch::run(subsys, client_name, rx, wb).await,
        }
    }
}

impl fmt::Debug for MonitoringBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MonitoringBackend::Log => f.write_str("Log"),
            #[cfg(feature = "worterbuch")]
            MonitoringBackend::Worterbuch(_) => f.write_str("Worterbuch"),
        }
    }
}

#[cfg(feature = "worterbuch")]
impl From<worterbuch_client::Worterbuch> for MonitoringBackend {
    fn from(wb: worterbuch_client::Worterbuch) -> Self {
        MonitoringBackend::Worterbuch(wb)
    }
}
