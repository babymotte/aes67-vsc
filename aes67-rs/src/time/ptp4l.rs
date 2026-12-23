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

//! Monitoring of the ptp4l instance that synchronizes a PHC, via its management socket.

use ptp_management_client::{
    Client, ClockIdentity, CurrentDataSet, DefaultDataSet, ParentDataSet, PortIdentity, PortState,
    TimeStatus,
};
use serde::{Serialize, Serializer};
use std::{
    path::{Path, PathBuf},
    sync::Weak,
    time::Duration,
};
use tokio::{select, sync::watch, time::MissedTickBehavior};
use tosub::Subsystem;
use tracing::{info, warn};

/// How often the PTP status is queried.
const POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The state of the PTP daemon synchronizing a clock.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum PtpStatus {
    /// The status has not been queried yet.
    Unknown,
    /// The PTP daemon could not be queried, or the instance answering does not synchronize this clock.
    Unavailable {
        reason: String,
    },
    Available(PtpInfo),
}

impl PtpStatus {
    /// The grandmaster the clock is synchronized to, if any.
    pub fn grandmaster(&self) -> Option<ClockIdentity> {
        match self {
            PtpStatus::Available(info) => info.grandmaster(),
            _ => None,
        }
    }
}

/// PTP statistics as reported by the PTP daemon.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PtpInfo {
    pub domain: u8,
    #[serde(serialize_with = "display")]
    pub clock_identity: ClockIdentity,
    #[serde(serialize_with = "display_opt")]
    pub port_state: Option<PortState>,
    /// Whether a grandmaster is present, i.e. the clock is synchronized to another clock.
    pub gm_present: bool,
    /// The grandmaster as announced by the parent. Only meaningful if `gm_present` is true; otherwise
    /// this is usually the clock itself.
    #[serde(serialize_with = "display")]
    pub grandmaster_identity: ClockIdentity,
    #[serde(serialize_with = "display")]
    pub parent_port_identity: PortIdentity,
    pub steps_removed: u16,
    /// Offset of the clock from its master as last measured. Unlike in `CURRENT_DATA_SET`, this is not
    /// clamped to ±2^47 ns, so it also shows how far off a clock is that has not been stepped yet.
    pub offset_from_master_ns: i64,
    pub mean_path_delay_ns: f64,
}

impl PtpInfo {
    /// The grandmaster the clock is synchronized to, if any.
    pub fn grandmaster(&self) -> Option<ClockIdentity> {
        self.gm_present.then_some(self.grandmaster_identity)
    }
}

fn display<S: Serializer>(value: &impl std::fmt::Display, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(value)
}

fn display_opt<S: Serializer>(value: &Option<PortState>, s: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(state) => s.collect_str(&format_args!("{state:?}")),
        None => s.serialize_none(),
    }
}

/// The network interface whose PHC ptp4l is expected to synchronize.
#[derive(Debug, Clone)]
pub(crate) struct ExpectedInterface {
    pub name: String,
    pub mac: Option<[u8; 6]>,
}

/// Directory and name prefix of per-interface read-only management sockets, e.g.
/// `/run/ptp4lro-eth0` for a ptp4l instance started with `--uds_ro_address /run/ptp4lro-eth0`.
const PER_INTERFACE_SOCKET_PREFIX: &str = "/run/ptp4lro-";

/// The management sockets to try for the ptp4l instance running on `interface`, in order of preference:
/// only the configured one if there is one, otherwise the per-interface socket
/// (`/run/ptp4lro-<interface>`) and then ptp4l's default read-only socket.
fn socket_candidates(configured: Option<&Path>, interface: &str) -> Vec<PathBuf> {
    match configured {
        Some(socket) => vec![socket.to_owned()],
        None => vec![
            PathBuf::from(format!("{PER_INTERFACE_SOCKET_PREFIX}{interface}")),
            PathBuf::from(ptp_management_client::DEFAULT_RO_SOCKET),
        ],
    }
}

/// The first of the `candidates` that exists. A single candidate is returned even if it does not exist,
/// so connecting to it reports why it is not usable.
fn choose_socket(
    candidates: &[PathBuf],
    exists: impl Fn(&Path) -> bool,
) -> Result<&PathBuf, String> {
    match candidates {
        [single] => Ok(single),
        _ => candidates.iter().find(|it| exists(it)).ok_or_else(|| {
            let tried: Vec<_> = candidates
                .iter()
                .map(|it| it.display().to_string())
                .collect();
            format!("no ptp4l management socket found at {}", tried.join(" or "))
        }),
    }
}

/// Start polling the management socket of the ptp4l instance running on `interface` until `alive` can no
/// longer be upgraded. `socket` overrides the socket to use, see [`socket_candidates`].
pub(crate) fn spawn_monitor<T: Send + Sync + 'static>(
    subsys: &Subsystem,
    socket: Option<PathBuf>,
    interface: ExpectedInterface,
    alive: Weak<T>,
) -> watch::Receiver<PtpStatus> {
    let (tx, rx) = watch::channel(PtpStatus::Unknown);

    subsys.spawn(
        format!("ptp4l-monitor-{}", interface.name),
        move |s| async move {
            let mut interval = tokio::time::interval(POLL_INTERVAL);
            interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let interface_name = interface.name.clone();
            let mut monitor = Some(Monitor {
                socket,
                interface,
                client: None,
            });

            loop {
                select! {
                    _ = s.shutdown_requested() => break,
                    _ = interval.tick() => {},
                }
                if alive.strong_count() == 0 {
                    break;
                }

                let Some(mut m) = monitor.take() else {
                    break;
                };
                let Ok((m, status)) = tokio::task::spawn_blocking(move || {
                    let status = m.poll();
                    (m, status)
                })
                .await
                else {
                    break;
                };
                monitor = Some(m);

                let previous = tx.borrow().clone();
                log_change(&interface_name, &previous, &status);
                tx.send_replace(status);
            }

            Ok::<(), std::convert::Infallible>(())
        },
    );

    rx
}

fn log_change(interface: &str, previous: &PtpStatus, current: &PtpStatus) {
    match (previous, current) {
        (PtpStatus::Unavailable { reason: a }, PtpStatus::Unavailable { reason: b }) if a == b => {}
        (_, PtpStatus::Unavailable { reason }) => {
            warn!("PTP status of {interface} unavailable: {reason}")
        }
        (_, PtpStatus::Available(info)) if previous.grandmaster() != info.grandmaster() => {
            match info.grandmaster() {
                Some(gm) => info!(
                    "PTP grandmaster of {interface} is {gm} (domain {}).",
                    info.domain
                ),
                None => warn!(
                    "No PTP grandmaster present on {interface} (domain {}).",
                    info.domain
                ),
            }
        }
        _ => {}
    }
}

struct Monitor {
    /// The configured socket, if any
    socket: Option<PathBuf>,
    interface: ExpectedInterface,
    client: Option<Client>,
}

impl Monitor {
    fn poll(&mut self) -> PtpStatus {
        match self.try_poll() {
            Ok(info) => PtpStatus::Available(info),
            Err(reason) => {
                // reconnect next time, ptp4l may have been restarted on a different domain
                self.client = None;
                PtpStatus::Unavailable { reason }
            }
        }
    }

    fn try_poll(&mut self) -> Result<PtpInfo, String> {
        let client = match &mut self.client {
            Some(it) => it,
            None => {
                // resolved on every connection attempt, ptp4l may be started or reconfigured later
                let candidates = socket_candidates(self.socket.as_deref(), &self.interface.name);
                let socket = choose_socket(&candidates, Path::exists)?;
                let client = connect(socket, &self.interface)?;
                self.client.insert(client)
            }
        };
        query(client).map_err(|e| format!("{}: {e}", client.path().display()))
    }
}

fn connect(socket: &Path, interface: &ExpectedInterface) -> Result<Client, String> {
    let mut client = Client::connect(socket).map_err(|e| format!("{}: {e}", socket.display()))?;
    verify_interface(&mut client, interface)?;
    info!(
        "Monitoring ptp4l via {} (domain {}).",
        socket.display(),
        client.domain()
    );
    Ok(client)
}

/// Make sure the ptp4l instance behind the socket is the one synchronizing the PHC of the interface.
/// Several instances started with the same configuration share the same socket path, so whichever
/// started last would answer.
fn verify_interface(client: &mut Client, interface: &ExpectedInterface) -> Result<(), String> {
    let socket = client.path().display().to_string();

    // only answered on the read-write socket
    match client.port_properties() {
        Ok(ports) => {
            return if ports.iter().any(|p| p.interface == interface.name) {
                Ok(())
            } else {
                let found: Vec<_> = ports.iter().map(|p| p.interface.as_str()).collect();
                Err(format!(
                    "the ptp4l instance at {socket} runs on {}, not on {}",
                    found.join(", "),
                    interface.name
                ))
            };
        }
        Err(e) if e.is_not_supported() => {}
        Err(e) => return Err(format!("{socket}: {e}")),
    }

    // otherwise rely on ptp4l deriving its clock identity from the interface's MAC address
    let Some(mac) = interface.mac else {
        warn!(
            "Cannot verify that the ptp4l instance at {socket} runs on {}, the interface has no MAC address.",
            interface.name
        );
        return Ok(());
    };
    let identity = client
        .default_data_set()
        .map_err(|e| format!("{socket}: {e}"))?
        .clock_identity;
    let expected = ClockIdentity::from_mac(mac);
    if identity == expected {
        Ok(())
    } else {
        Err(format!(
            "the ptp4l instance at {socket} has clock identity {identity}, expected {expected} for {}. \
             Give each ptp4l instance its own read-only management socket, e.g. \
             `--uds_ro_address {PER_INTERFACE_SOCKET_PREFIX}{}`.",
            interface.name, interface.name
        ))
    }
}

fn query(client: &mut Client) -> ptp_management_client::Result<PtpInfo> {
    let default: DefaultDataSet = client.get()?;
    let current: CurrentDataSet = client.get()?;
    let parent: ParentDataSet = client.get()?;
    let time_status: TimeStatus = client.get()?;
    let ports = client.port_data_sets()?;

    Ok(PtpInfo {
        domain: client.domain(),
        clock_identity: default.clock_identity,
        port_state: ports.first().map(|p| p.port_state),
        gm_present: time_status.gm_present,
        grandmaster_identity: parent.grandmaster_identity,
        parent_port_identity: parent.parent_port_identity,
        steps_removed: current.steps_removed,
        offset_from_master_ns: time_status.master_offset_ns,
        mean_path_delay_ns: current.mean_path_delay_ns,
    })
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn configured_socket_is_used_exclusively() {
        let candidates = socket_candidates(Some(Path::new("/tmp/ptp4l-custom")), "eth0");
        assert_eq!(candidates, vec![PathBuf::from("/tmp/ptp4l-custom")]);
        // even if it does not exist, so the connection error explains what is wrong
        assert_eq!(
            choose_socket(&candidates, |_| false),
            Ok(&PathBuf::from("/tmp/ptp4l-custom"))
        );
    }

    #[test]
    fn per_interface_socket_is_preferred_over_default() {
        let candidates = socket_candidates(None, "eth0");
        assert_eq!(
            choose_socket(&candidates, |_| true),
            Ok(&PathBuf::from("/run/ptp4lro-eth0"))
        );
    }

    #[test]
    fn default_socket_is_the_fallback() {
        let candidates = socket_candidates(None, "eth0");
        assert_eq!(
            choose_socket(&candidates, |it| it == Path::new("/var/run/ptp4lro")),
            Ok(&PathBuf::from("/var/run/ptp4lro"))
        );
        let none = choose_socket(&candidates, |_| false).expect_err("no socket exists");
        assert!(none.contains("/run/ptp4lro-eth0"), "{none}");
        assert!(none.contains("/var/run/ptp4lro"), "{none}");
    }
}
