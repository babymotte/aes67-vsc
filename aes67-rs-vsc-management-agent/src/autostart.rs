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

//! Starting the virtual sound card when it should run but doesn't, e.g. because the network interface it
//! is configured to use only appears when the machine is docked.
//!
//! Only the network interfaces the user configured are watched; no other interface is ever chosen in
//! their place.

use aes67_rs::config::{Config, PtpMode};
use pnet::{datalink, ipnetwork::IpNetwork};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// The delay before the first retry after a failed start; it doubles with every further failure.
const MIN_BACKOFF: Duration = Duration::from_secs(2);
/// The longest delay between two attempts while the configured network interfaces don't change.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// What a network interface looked like when it was last checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NicStatus {
    pub up: bool,
    /// Whether it has a link
    pub running: bool,
    pub ips: Vec<IpNetwork>,
}

/// The status of each configured network interface, `None` for those that don't exist.
pub type NicSnapshot = BTreeMap<String, Option<NicStatus>>;

/// The network interfaces the virtual sound card is configured to use, for audio and for PTP.
pub fn configured_nics(config: &Config) -> BTreeSet<String> {
    let mut nics = BTreeSet::new();
    nics.insert(config.audio.nic.primary.clone());
    nics.extend(config.audio.nic.secondary.clone());
    match &config.ptp {
        Some(PtpMode::Phc {
            nic, secondary_nic, ..
        }) => {
            nics.insert(nic.clone());
            nics.extend(secondary_nic.clone());
        }
        Some(PtpMode::Internal { nic }) => {
            nics.insert(nic.clone());
        }
        Some(PtpMode::System) | None => {}
    }
    nics.retain(|nic| !nic.trim().is_empty());
    nics
}

/// The current status of the given network interfaces.
pub fn snapshot(nics: &BTreeSet<String>) -> NicSnapshot {
    let interfaces = datalink::interfaces();
    nics.iter()
        .map(|name| {
            let status = interfaces
                .iter()
                .find(|it| &it.name == name)
                .map(|it| NicStatus {
                    up: it.is_up(),
                    running: it.is_running(),
                    ips: it.ips.clone(),
                });
            (name.clone(), status)
        })
        .collect()
}

/// What to do about a virtual sound card that should run but doesn't.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Try to start it now.
    Start,
    /// Nothing for now: a start is pointless or the next attempt isn't due yet.
    Wait,
    /// Nothing for now, and the given configured network interfaces don't exist; reported only when the
    /// set of missing interfaces changed, so it can be logged without repeating itself.
    WaitForNics(Vec<String>),
}

/// Decides when to try starting a virtual sound card that should run but doesn't.
///
/// Nothing is tried while a configured network interface doesn't exist: the start would fail. Once all of
/// them exist, the start is tried right away, and after a failure again with an exponential backoff, e.g.
/// while the interface has no link or address yet, or the PTP daemon isn't running yet. Any change of the
/// configured interfaces (one appears, gets a link or an address) skips the rest of the backoff.
#[derive(Debug, Default)]
pub struct Autostart {
    /// The interfaces' status at the last check
    last_snapshot: Option<NicSnapshot>,
    /// The missing interfaces last reported
    reported_missing: Vec<String>,
    failures: u32,
    next_attempt: Option<Instant>,
}

impl Autostart {
    /// Decide what to do, given the configured interfaces' current status.
    pub fn check(&mut self, now: Instant, nics: NicSnapshot) -> Decision {
        let changed = self.last_snapshot.as_ref() != Some(&nics);
        let missing: Vec<String> = nics
            .iter()
            .filter(|(_, status)| status.is_none())
            .map(|(name, _)| name.clone())
            .collect();
        self.last_snapshot = Some(nics);

        if !missing.is_empty() {
            self.failures = 0;
            self.next_attempt = None;
            if missing != self.reported_missing {
                self.reported_missing = missing.clone();
                return Decision::WaitForNics(missing);
            }
            return Decision::Wait;
        }
        self.reported_missing.clear();

        if changed {
            self.next_attempt = None;
        }
        match self.next_attempt {
            Some(next) if now < next => Decision::Wait,
            _ => Decision::Start,
        }
    }

    /// The start failed; returns the delay until the next attempt.
    pub fn failed(&mut self, now: Instant) -> Duration {
        let backoff = MIN_BACKOFF
            .saturating_mul(1 << self.failures.min(16))
            .min(MAX_BACKOFF);
        self.failures += 1;
        self.next_attempt = Some(now + backoff);
        backoff
    }

    /// The virtual sound card runs or should no longer run: start over.
    pub fn reset(&mut self) {
        *self = Autostart::default();
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use aes67_rs::{config::AudioConfig, legs::Legs};

    fn up(ips: &[&str]) -> Option<NicStatus> {
        Some(NicStatus {
            up: true,
            running: true,
            ips: ips
                .iter()
                .map(|ip| ip.parse().expect("valid network"))
                .collect(),
        })
    }

    fn nics(entries: &[(&str, Option<NicStatus>)]) -> NicSnapshot {
        entries
            .iter()
            .map(|(name, status)| (name.to_string(), status.clone()))
            .collect()
    }

    #[test]
    fn audio_and_ptp_interfaces_are_watched() {
        let config = Config {
            ptp: Some(PtpMode::Phc {
                nic: "dock0".to_owned(),
                ptp4l_socket: None,
                secondary_nic: Some(String::new()),
                secondary_ptp4l_socket: None,
            }),
            audio: AudioConfig {
                nic: Legs::redundant("dock0".to_owned(), "dock1".to_owned()),
                ..Default::default()
            },
        };
        assert_eq!(
            configured_nics(&config),
            BTreeSet::from(["dock0".to_owned(), "dock1".to_owned()])
        );
    }

    #[test]
    fn missing_interfaces_are_waited_for_and_reported_once() {
        let mut autostart = Autostart::default();
        let now = Instant::now();
        let undocked = nics(&[("dock0", None), ("wlan0", up(&["10.0.0.2/24"]))]);
        assert_eq!(
            autostart.check(now, undocked.clone()),
            Decision::WaitForNics(vec!["dock0".to_owned()])
        );
        assert_eq!(autostart.check(now, undocked), Decision::Wait);
    }

    #[test]
    fn start_is_tried_as_soon_as_the_interfaces_exist() {
        let mut autostart = Autostart::default();
        let now = Instant::now();
        autostart.check(now, nics(&[("dock0", None)]));
        assert_eq!(
            autostart.check(now, nics(&[("dock0", up(&[]))])),
            Decision::Start
        );
    }

    #[test]
    fn failed_starts_are_retried_with_backoff() {
        let mut autostart = Autostart::default();
        let start = Instant::now();
        let docked = nics(&[("dock0", up(&["10.0.0.2/24"]))]);
        assert_eq!(autostart.check(start, docked.clone()), Decision::Start);

        assert_eq!(autostart.failed(start), Duration::from_secs(2));
        assert_eq!(
            autostart.check(start + Duration::from_secs(1), docked.clone()),
            Decision::Wait
        );
        let retry = start + Duration::from_secs(2);
        assert_eq!(autostart.check(retry, docked.clone()), Decision::Start);

        assert_eq!(autostart.failed(retry), Duration::from_secs(4));
        assert_eq!(autostart.failed(retry), Duration::from_secs(8));
        for _ in 0..10 {
            autostart.failed(retry);
        }
        assert_eq!(autostart.failed(retry), MAX_BACKOFF);
    }

    #[test]
    fn a_changed_interface_skips_the_backoff() {
        let mut autostart = Autostart::default();
        let now = Instant::now();
        autostart.check(now, nics(&[("dock0", up(&[]))]));
        autostart.failed(now);
        autostart.failed(now);
        // the interface got its address from DHCP
        assert_eq!(
            autostart.check(now, nics(&[("dock0", up(&["10.0.0.2/24"]))])),
            Decision::Start
        );
    }

    #[test]
    fn interfaces_disappearing_again_are_reported_again() {
        let mut autostart = Autostart::default();
        let now = Instant::now();
        autostart.check(now, nics(&[("dock0", None)]));
        autostart.check(now, nics(&[("dock0", up(&[]))]));
        autostart.failed(now);
        assert_eq!(
            autostart.check(now, nics(&[("dock0", None)])),
            Decision::WaitForNics(vec!["dock0".to_owned()])
        );
        // undocking forgets earlier failures
        assert_eq!(
            autostart.check(now, nics(&[("dock0", up(&[]))])),
            Decision::Start
        );
    }
}
