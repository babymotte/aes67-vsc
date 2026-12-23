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

//! Choosing the PHC a clock follows.
//!
//! A PHC can become unusable without warning: some NICs derive the PHC's increment from the link speed,
//! so without a link the PHC runs at a completely wrong rate. Every sample of a PHC is therefore checked
//! before it is used, and a clock with a PHC on each network (SMPTE ST 2022-7) fails over to the other one.
//! If no PHC is usable, the clock keeps running on its last model, which drifts only very slowly.

use crate::{
    legs::{Leg, Legs},
    time::{phc::Model, ptp4l::PtpStatus},
};
use ptp_management_client::PortState;
use std::fmt;

/// Number of consecutive samples without a step a PHC needs before it is used (again).
pub(super) const STABLE_SAMPLES: u32 = 10;
/// Largest offset from its master a synchronized PHC may have to be used.
const MAX_PTP_OFFSET_NS: i64 = 10_000;
/// Largest difference between the two PHCs at which they are considered to show the same time.
const AGREEMENT_NS: i64 = 100_000;
/// How long the primary PHC must be usable and agree with the secondary one before it is used again.
const RETURN_HOLD_NS: u64 = 5_000_000_000;

/// Whether a PHC can be used, or why not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Health {
    Usable,
    SamplingFailed(String),
    LinkDown,
    /// The PHC was stepped recently, or is being slewed faster than any servo would in normal operation.
    Unstable,
    NotSynchronized(String),
}

impl fmt::Display for Health {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Health::Usable => write!(f, "usable"),
            Health::SamplingFailed(e) => write!(f, "could not be read: {e}"),
            Health::LinkDown => write!(f, "its network link is down"),
            Health::Unstable => write!(f, "it has been stepped recently"),
            Health::NotSynchronized(reason) => write!(f, "it is not synchronized: {reason}"),
        }
    }
}

/// Assess a PHC after taking a sample.
///
/// `link_up` is `None` if the link state is unknown. The PTP status is only judged while the PTP daemon
/// tries to synchronize the PHC to a master; a PHC that is a master itself, or whose daemon is not
/// monitored, is not ruled out by it.
pub(super) fn health(
    sampling: Result<(), String>,
    stable_samples: u32,
    link_up: Option<bool>,
    ptp: &PtpStatus,
) -> Health {
    if let Err(e) = sampling {
        return Health::SamplingFailed(e);
    }
    if link_up == Some(false) {
        return Health::LinkDown;
    }
    if stable_samples < STABLE_SAMPLES {
        return Health::Unstable;
    }
    let PtpStatus::Available(info) = ptp else {
        return Health::Usable;
    };
    match info.port_state {
        Some(PortState::Slave) if !info.gm_present => {
            Health::NotSynchronized("no grandmaster present".to_owned())
        }
        Some(PortState::Slave) if info.offset_from_master_ns.abs() > MAX_PTP_OFFSET_NS => {
            Health::NotSynchronized(format!(
                "offset from master is {} ns",
                info.offset_from_master_ns
            ))
        }
        Some(
            state @ (PortState::Initializing
            | PortState::Faulty
            | PortState::Disabled
            | PortState::Listening
            | PortState::Uncalibrated),
        ) => Health::NotSynchronized(format!("PTP port is {state:?}")),
        _ => Health::Usable,
    }
}

/// The state of one PHC as seen by the [`Selector`].
#[derive(Debug, Clone, Copy)]
pub(super) struct LegView {
    pub model: Model,
    pub usable: bool,
}

/// The outcome of one [`Selector::select`] call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Decision {
    /// The PHC to follow, `None` to keep running on the last model.
    pub selected: Option<Leg>,
    /// Whether `selected` changed.
    pub changed: bool,
    /// The difference between the primary and the secondary PHC in ns, if both are usable.
    pub difference_ns: Option<i64>,
}

impl Decision {
    /// Whether both PHCs are usable and show the same time. `None` if not both are usable.
    pub fn agreement(&self) -> Option<bool> {
        self.difference_ns.map(|it| it.abs() <= AGREEMENT_NS)
    }
}

/// Chooses the PHC to follow:
///
/// - until a PHC has been followed, any usable one is selected, the primary one preferred: the clock is
///   not on any PHC's timescale yet, so there is none to stay on (e.g. when starting with only the
///   secondary network connected);
/// - the selected PHC is kept as long as it is usable;
/// - if it becomes unusable, the other one is selected, but only if both agreed the last time both were
///   usable. Two PHCs that don't agree run on different timescales (e.g. because the networks have
///   different grandmasters, or the clock is a grandmaster on both), and switching between them would
///   make the media time jump. Without such a PHC, the clock keeps running on its last model;
/// - the primary PHC is preferred: after a failover, it is selected again once it has been usable and
///   agreed with the secondary one for [`RETURN_HOLD_NS`].
#[derive(Debug, Default)]
pub(super) struct Selector {
    selected: Option<Leg>,
    /// Whether a PHC has been followed yet, i.e. whether the clock is on a PHC's timescale.
    followed: bool,
    /// Whether the PHCs agreed the last time both were usable.
    agreed: bool,
    /// Since when the primary PHC is usable and agrees with the secondary one, while the secondary one
    /// is selected.
    primary_back_since: Option<u64>,
}

impl Selector {
    /// Whether switching to the other PHC keeps the clock on its timescale, or there is none to keep.
    fn may_switch(&self) -> bool {
        self.agreed || !self.followed
    }

    pub fn select(&mut self, now_raw_ns: u64, legs: Legs<LegView>) -> Decision {
        let usable = |leg| legs.get(leg).is_some_and(|it: &LegView| it.usable);
        let difference_ns = match &legs.secondary {
            Some(secondary) if legs.primary.usable && secondary.usable => Some(
                legs.primary.model.extrapolate(now_raw_ns) as i64
                    - secondary.model.extrapolate(now_raw_ns) as i64,
            ),
            _ => None,
        };
        if let Some(difference) = difference_ns {
            self.agreed = difference.abs() <= AGREEMENT_NS;
        }
        let agrees_now = difference_ns.is_some_and(|it| it.abs() <= AGREEMENT_NS);

        let previous = self.selected;
        let selected = match previous {
            Some(Leg::Primary) if usable(Leg::Primary) => Some(Leg::Primary),
            Some(Leg::Secondary) if usable(Leg::Secondary) => {
                if agrees_now {
                    let since = *self.primary_back_since.get_or_insert(now_raw_ns);
                    if now_raw_ns.saturating_sub(since) >= RETURN_HOLD_NS {
                        Some(Leg::Primary)
                    } else {
                        Some(Leg::Secondary)
                    }
                } else {
                    Some(Leg::Secondary)
                }
            }
            // the selected PHC is no longer usable
            Some(current) => {
                let other = match current {
                    Leg::Primary => Leg::Secondary,
                    Leg::Secondary => Leg::Primary,
                };
                (usable(other) && self.may_switch()).then_some(other)
            }
            // running on the last model (or on none yet); any usable PHC is better, but the secondary
            // one only if it is known to agree with the primary one
            None => {
                if usable(Leg::Primary) {
                    Some(Leg::Primary)
                } else {
                    (usable(Leg::Secondary) && self.may_switch()).then_some(Leg::Secondary)
                }
            }
        };
        self.followed |= selected.is_some();
        if selected != Some(Leg::Secondary) || !agrees_now {
            self.primary_back_since = None;
        }
        self.selected = selected;

        Decision {
            selected,
            changed: selected != previous,
            difference_ns,
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::time::{
        phc::Sample,
        ptp4l::{PtpInfo, PtpStatus},
    };
    use ptp_management_client::{ClockIdentity, PortIdentity};

    const SEC: u64 = 1_000_000_000;

    fn model(phc_offset_ns: i64) -> Model {
        Model {
            reference: Sample {
                raw_ns: 0,
                phc_ns: (1_000 * SEC as i64 + phc_offset_ns) as u64,
            },
            rate: 1.0,
        }
    }

    fn view(phc_offset_ns: i64, usable: bool) -> LegView {
        LegView {
            model: model(phc_offset_ns),
            usable,
        }
    }

    fn both(primary: LegView, secondary: LegView) -> Legs<LegView> {
        Legs::redundant(primary, secondary)
    }

    fn ptp(state: PortState, gm_present: bool, offset_from_master_ns: i64) -> PtpStatus {
        PtpStatus::Available(PtpInfo {
            domain: 0,
            clock_identity: ClockIdentity([0; 8]),
            port_state: Some(state),
            gm_present,
            grandmaster_identity: ClockIdentity([1; 8]),
            parent_port_identity: PortIdentity {
                clock_identity: ClockIdentity([1; 8]),
                port_number: 1,
            },
            steps_removed: 1,
            offset_from_master_ns,
            mean_path_delay_ns: 5_000.0,
        })
    }

    #[test]
    fn health_checks() {
        let synced = ptp(PortState::Slave, true, 20);
        assert_eq!(
            health(Ok(()), STABLE_SAMPLES, Some(true), &synced),
            Health::Usable
        );
        assert_eq!(
            health(Ok(()), STABLE_SAMPLES, None, &PtpStatus::Unknown),
            Health::Usable
        );
        assert_eq!(
            health(Err("e".to_owned()), STABLE_SAMPLES, Some(true), &synced),
            Health::SamplingFailed("e".to_owned())
        );
        assert_eq!(
            health(Ok(()), STABLE_SAMPLES, Some(false), &synced),
            Health::LinkDown
        );
        assert_eq!(
            health(Ok(()), STABLE_SAMPLES - 1, Some(true), &synced),
            Health::Unstable
        );
        assert!(matches!(
            health(
                Ok(()),
                STABLE_SAMPLES,
                Some(true),
                &ptp(PortState::Slave, true, 5_000_000)
            ),
            Health::NotSynchronized(_)
        ));
        assert!(matches!(
            health(
                Ok(()),
                STABLE_SAMPLES,
                Some(true),
                &ptp(PortState::Slave, false, 0)
            ),
            Health::NotSynchronized(_)
        ));
        assert!(matches!(
            health(
                Ok(()),
                STABLE_SAMPLES,
                Some(true),
                &ptp(PortState::Uncalibrated, true, 0)
            ),
            Health::NotSynchronized(_)
        ));
        // a grandmaster has no master to be synchronized to
        assert_eq!(
            health(
                Ok(()),
                STABLE_SAMPLES,
                Some(true),
                &ptp(PortState::Master, false, 0)
            ),
            Health::Usable
        );
    }

    #[test]
    fn fails_over_to_agreeing_secondary_and_returns_after_hold() {
        let mut selector = Selector::default();
        let d = selector.select(0, both(view(0, true), view(50, true)));
        assert_eq!(d.selected, Some(Leg::Primary));
        // the first PHC the clock follows
        assert!(d.changed);
        assert_eq!(d.agreement(), Some(true));
        let d = selector.select(SEC / 20, both(view(0, true), view(50, true)));
        assert!(!d.changed);

        // the primary link goes down
        let d = selector.select(SEC / 10, both(view(95_000_000, false), view(50, true)));
        assert_eq!(d.selected, Some(Leg::Secondary));
        assert!(d.changed);

        // the primary is usable again, but still being slewed back
        let d = selector.select(10 * SEC, both(view(3_000_000_000, true), view(50, true)));
        assert_eq!(d.selected, Some(Leg::Secondary));
        assert_eq!(d.agreement(), Some(false));

        // it agrees again, but only returns after the hold time
        let d = selector.select(20 * SEC, both(view(0, true), view(50, true)));
        assert_eq!(d.selected, Some(Leg::Secondary));
        let d = selector.select(24 * SEC, both(view(0, true), view(50, true)));
        assert_eq!(d.selected, Some(Leg::Secondary));
        let d = selector.select(25 * SEC, both(view(0, true), view(50, true)));
        assert_eq!(d.selected, Some(Leg::Primary));
        assert!(d.changed);
    }

    #[test]
    fn hold_time_restarts_when_primary_fails_again() {
        let mut selector = Selector::default();
        selector.select(0, both(view(0, true), view(0, true)));
        selector.select(SEC, both(view(0, false), view(0, true)));
        selector.select(2 * SEC, both(view(0, true), view(0, true)));
        selector.select(5 * SEC, both(view(0, false), view(0, true)));
        let d = selector.select(6 * SEC, both(view(0, true), view(0, true)));
        assert_eq!(d.selected, Some(Leg::Secondary));
        let d = selector.select(10 * SEC, both(view(0, true), view(0, true)));
        assert_eq!(d.selected, Some(Leg::Secondary));
        let d = selector.select(11 * SEC, both(view(0, true), view(0, true)));
        assert_eq!(d.selected, Some(Leg::Primary));
    }

    #[test]
    fn no_failover_to_disagreeing_secondary() {
        let mut selector = Selector::default();
        // e.g. a grandmaster on both networks: the PHCs run independently
        let d = selector.select(0, both(view(0, true), view(5 * SEC as i64, true)));
        assert_eq!(d.selected, Some(Leg::Primary));
        assert_eq!(d.agreement(), Some(false));

        let d = selector.select(SEC, both(view(0, false), view(5 * SEC as i64, true)));
        assert_eq!(d.selected, None);
        assert!(d.changed);

        // the primary comes back
        let d = selector.select(2 * SEC, both(view(0, true), view(5 * SEC as i64, true)));
        assert_eq!(d.selected, Some(Leg::Primary));
    }

    #[test]
    fn single_phc_runs_on_last_model_while_unusable() {
        let mut selector = Selector::default();
        let legs = |usable| Legs::single(view(0, usable));
        assert_eq!(selector.select(0, legs(true)).selected, Some(Leg::Primary));
        let d = selector.select(SEC, legs(false));
        assert_eq!(d.selected, None);
        assert!(d.changed);
        assert_eq!(d.difference_ns, None);
        let d = selector.select(2 * SEC, legs(true));
        assert_eq!(d.selected, Some(Leg::Primary));
        assert!(d.changed);
    }

    #[test]
    fn last_known_agreement_allows_failover_while_secondary_was_recovering() {
        let mut selector = Selector::default();
        selector.select(0, both(view(0, true), view(0, true)));
        // the secondary is briefly unusable, the primary stays selected
        let d = selector.select(SEC, both(view(0, true), view(0, false)));
        assert_eq!(d.selected, Some(Leg::Primary));
        // the secondary is back, then the primary fails: the last comparison showed agreement
        selector.select(2 * SEC, both(view(0, true), view(0, true)));
        let d = selector.select(3 * SEC, both(view(0, false), view(0, true)));
        assert_eq!(d.selected, Some(Leg::Secondary));
    }

    #[test]
    fn running_on_last_model_prefers_primary_and_needs_agreement_for_secondary() {
        let mut selector = Selector::default();
        selector.select(0, both(view(0, true), view(0, true)));
        selector.select(SEC, both(view(0, false), view(0, false)));
        let d = selector.select(2 * SEC, both(view(0, false), view(0, true)));
        assert_eq!(d.selected, Some(Leg::Secondary));

        let mut selector = Selector::default();
        selector.select(0, Legs::single(view(0, true)));
        selector.select(SEC, Legs::single(view(0, false)));
        // never compared with the primary the clock followed, so the secondary is not trusted
        let d = selector.select(2 * SEC, both(view(0, false), view(0, true)));
        assert_eq!(d.selected, None);
    }

    #[test]
    fn secondary_is_followed_if_the_primary_was_never_usable() {
        // e.g. started with only the secondary network connected
        let mut selector = Selector::default();
        let d = selector.select(0, both(view(5_000_000_000, false), view(0, false)));
        assert_eq!(d.selected, None);
        let d = selector.select(SEC, both(view(5_000_000_000, false), view(0, true)));
        assert_eq!(d.selected, Some(Leg::Secondary));
        assert!(d.changed);

        // the primary network is connected; the PHCs disagree until ptp4l has synchronized the primary
        let d = selector.select(2 * SEC, both(view(5_000_000_000, true), view(0, true)));
        assert_eq!(d.selected, Some(Leg::Secondary));
        // once they agree, the primary is preferred again after the hold time
        selector.select(10 * SEC, both(view(20, true), view(0, true)));
        let d = selector.select(16 * SEC, both(view(20, true), view(0, true)));
        assert_eq!(d.selected, Some(Leg::Primary));

        // from now on the secondary is only trusted while it agrees
        let d = selector.select(17 * SEC, both(view(20, false), view(0, true)));
        assert_eq!(d.selected, Some(Leg::Secondary));
    }
}
