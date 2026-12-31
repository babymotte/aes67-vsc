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

//! Media clock backed by a PTP hardware clock (PHC) that is synchronized by an external PTP daemon.
//!
//! Reading a PHC is a system call that typically takes microseconds, which is too expensive for the
//! real-time paths that need the current media time for every packet. Instead, this clock tracks the
//! PHC against `CLOCK_MONOTONIC_RAW`, which can be read cheaply and is never stepped or slewed by
//! anything that adjusts the system clock:
//!
//! - a background task samples the PHC/`CLOCK_MONOTONIC_RAW` pair several times a second and estimates
//!   the rate between the two clocks over the last few seconds;
//! - the current PHC time is extrapolated from the latest sample using that rate.
//!
//! The system clock is not involved at all, so the PHC may run on any timescale and the system clock may
//! be set independently.

use crate::{
    error::{ClockCreationError, ClockCreationResult, ClockError, ClockResult},
    formats::FramesPerSecond,
    legs::{Leg, Legs},
    nic::link_up,
    time::{
        MediaClock, NANOS_PER_SEC, Time, Timestamp,
        failover::{Health, LegView, STABLE_SAMPLES, Selector, health},
        ptp4l::{ExpectedInterface, PtpStatus, spawn_monitor},
        status::{Failover, PhcLegStatus, PhcStatus},
        to_media_time,
    },
};
use libc::clockid_t;
use std::{
    collections::VecDeque,
    fs::File,
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering, fence},
    },
    time::{Duration, SystemTime},
};
use tokio::{select, sync::watch, time::MissedTickBehavior};
use tosub::Subsystem;
use tracing::{debug, info, warn};

/// How often the PHC is sampled.
const SAMPLE_INTERVAL: Duration = Duration::from_millis(100);
/// The time span over which the rate between the PHC and `CLOCK_MONOTONIC_RAW` is estimated. Longer
/// spans reduce the influence of measurement noise, shorter ones follow frequency changes of the PHC
/// (e.g. caused by the PTP daemon's servo) more quickly.
const RATE_WINDOW_NS: u64 = 2_000_000_000;
/// Number of PHC reads per sample; the one with the shortest read time is used.
const READS_PER_SAMPLE: usize = 5;
/// Deviation of a sample from the extrapolated time above which the PHC is considered to have been
/// stepped. Rate estimation then starts over.
const STEP_THRESHOLD_NS: i64 = 100_000;
/// Rates further than this from 1.0 are considered measurement errors and ignored.
const MAX_RATE_DEVIATION: f64 = 0.001;

/// A media clock following a PHC, or one PHC per network for SMPTE ST 2022-7, see
/// [`failover`](super::failover).
#[derive(Debug, Clone)]
pub struct PhcClock {
    sample_rate: FramesPerSecond,
    source: Arc<PhcSource>,
    ptp_status: watch::Receiver<PtpStatus>,
    status: watch::Receiver<PhcStatus>,
}

/// A PHC to follow: its device, the network interface it belongs to and the management socket of the
/// ptp4l instance synchronizing it (`None` to look it up by interface name).
#[derive(Debug, Clone)]
pub(crate) struct PhcDevice {
    pub path: PathBuf,
    pub interface: ExpectedInterface,
    pub ptp4l_socket: Option<PathBuf>,
}

impl PhcClock {
    pub fn sample_rate(&self) -> FramesPerSecond {
        self.sample_rate
    }

    /// Open the PHCs and start tracking them. The status of the ptp4l instances synchronizing them is
    /// monitored through their management sockets.
    pub(crate) fn open(
        subsys: &Subsystem,
        devices: Legs<PhcDevice>,
        sample_rate: FramesPerSecond,
    ) -> ClockCreationResult<Self> {
        let phcs = devices
            .as_ref()
            .try_map(|device| Phc::open(&device.path, device.interface.name.clone()))?;
        let model = PublishedModel::new(phcs.primary.model());
        let source = Arc::new(PhcSource {
            phcs,
            model,
            tracking: AtomicBool::new(true),
        });

        let trackers = devices.map(|device| LegTracker {
            stable_samples: STABLE_SAMPLES,
            health: Health::Usable,
            link_up: None,
            ptp_status: spawn_monitor(
                subsys,
                device.ptp4l_socket,
                device.interface,
                Arc::downgrade(&source),
            ),
        });
        let (status_tx, ptp_status) = watch::channel(PtpStatus::Unknown);
        let (phc_status_tx, status) = watch::channel(PhcStatus {
            followed_leg: None,
            leg_difference_ns: None,
            failovers: 0,
            last_failover: None,
            legs: leg_statuses(&source.phcs, &trackers),
        });

        let name = source
            .phcs
            .iter()
            .map(|(_, phc)| phc.path.as_str())
            .collect::<Vec<_>>()
            .join("+");
        info!("Starting PHC clock sync task for {name} …");
        // the task only holds a weak reference, so it ends once no clock uses these PHCs anymore
        let sync_source = Arc::downgrade(&source);
        subsys.spawn(format!("phc-clock-sync-{name}"), move |s| async move {
            let mut interval = tokio::time::interval(SAMPLE_INTERVAL);
            interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let mut sync = SyncTask {
                source: sync_source,
                trackers,
                selector: Selector::default(),
                status_tx,
                phc_status_tx,
                agreement: None,
                last_followed: None,
                leg_difference_ns: None,
                failovers: 0,
                last_failover: None,
            };

            loop {
                select! {
                    _ = s.shutdown_requested() => break,
                    _ = interval.tick() => {},
                }
                if !sync.tick() {
                    info!("PHCs {name} are no longer in use, stopping sync task.");
                    break;
                }
            }

            if let Some(source) = sync.source.upgrade() {
                source.tracking.store(false, Ordering::Release);
            }

            Ok::<(), ClockError>(())
        });

        Ok(Self {
            sample_rate,
            source,
            ptp_status,
            status,
        })
    }

    /// The status of the PHCs and of the failover between them.
    pub fn status(&self) -> watch::Receiver<PhcStatus> {
        self.status.clone()
    }

    /// The status of the PTP daemon synchronizing the PHC currently followed.
    pub fn ptp_status(&self) -> watch::Receiver<PtpStatus> {
        self.ptp_status.clone()
    }

    /// Whether the PHCs are still being tracked. Once the sync task has stopped (e.g. because its
    /// subsystem was shut down), the clock keeps extrapolating from the last sample but no longer
    /// follows rate changes or steps of the PHC.
    pub fn is_tracking(&self) -> bool {
        self.source.tracking.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn shares_phc_with(&self, other: &PhcClock) -> bool {
        Arc::ptr_eq(&self.source, &other.source)
    }
}

impl MediaClock for PhcClock {
    fn current_time(&mut self) -> ClockResult<Time> {
        let raw = clock_ns(libc::CLOCK_MONOTONIC_RAW)?;
        let system = clock_ns(libc::CLOCK_MONOTONIC)?;
        let ptp_time = to_timestamp(self.source.model.load().extrapolate(raw));
        Ok(Time {
            media_time: to_media_time(ptp_time, self.sample_rate),
            ptp_time,
            system_time: to_timestamp(system),
        })
    }
}

/// The PHCs of a clock and the model readers extrapolate from, which follows the selected PHC.
struct PhcSource {
    phcs: Legs<Phc>,
    model: PublishedModel,
    tracking: AtomicBool,
}

impl std::fmt::Debug for PhcSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhcSource")
            .field("phcs", &self.phcs)
            .finish()
    }
}

/// What the sync task keeps per PHC.
struct LegTracker {
    /// Consecutive samples without a step.
    stable_samples: u32,
    health: Health,
    /// The link state of the PHC's network interface at the last sample.
    link_up: Option<bool>,
    ptp_status: watch::Receiver<PtpStatus>,
}

struct SyncTask {
    source: Weak<PhcSource>,
    trackers: Legs<LegTracker>,
    selector: Selector,
    status_tx: watch::Sender<PtpStatus>,
    phc_status_tx: watch::Sender<PhcStatus>,
    /// Whether the PHCs agreed at the last comparison.
    agreement: Option<bool>,
    /// The PHC followed last, kept while no PHC is followed, to recognize failovers.
    last_followed: Option<Leg>,
    /// The difference between the PHCs when both were last usable.
    leg_difference_ns: Option<i64>,
    failovers: u64,
    last_failover: Option<Failover>,
}

impl SyncTask {
    /// Sample all PHCs, select the one to follow and publish its model. Returns `false` once the PHCs are
    /// no longer in use.
    fn tick(&mut self) -> bool {
        let Some(source) = self.source.upgrade() else {
            return false;
        };
        let now_raw = match clock_ns(libc::CLOCK_MONOTONIC_RAW) {
            Ok(it) => it,
            Err(e) => {
                warn!("Could not read CLOCK_MONOTONIC_RAW: {e}");
                return true;
            }
        };

        let primary = self.assess(Leg::Primary, &source.phcs.primary);
        let secondary = match (&source.phcs.secondary, self.trackers.secondary.is_some()) {
            (Some(phc), true) => Some(self.assess(Leg::Secondary, phc)),
            _ => None,
        };
        let views = Legs { primary, secondary };

        let decision = self.selector.select(now_raw, views);
        if decision.difference_ns.is_some() {
            self.leg_difference_ns = decision.difference_ns;
        }

        if decision.agreement() != self.agreement {
            match (decision.agreement(), decision.difference_ns) {
                (Some(false), Some(difference)) => warn!(
                    "The primary and secondary PHCs differ by {difference} ns. There is no failover to a PHC                      that does not agree with the one in use."
                ),
                (Some(true), _) if self.agreement == Some(false) => {
                    info!("The primary and secondary PHCs agree again.")
                }
                _ => {}
            }
            // only changes between agreement and disagreement are of interest
            if decision.agreement().is_some() {
                self.agreement = decision.agreement();
            }
        }

        match decision.selected.and_then(|leg| views.get(leg)) {
            Some(view) => {
                if decision.changed {
                    let jump = view.model.extrapolate(now_raw) as i64
                        - source.model.load().extrapolate(now_raw) as i64;
                    let leg = decision.selected.unwrap_or(Leg::Primary);
                    let phc = source
                        .phcs
                        .get(leg)
                        .map(|it| it.path.as_str())
                        .unwrap_or_default();
                    if self.last_followed.is_some() {
                        warn!(
                            "Media clock now follows the PHC {phc} of the {leg} network interface (time changed by {jump} ns)."
                        );
                    } else {
                        info!("Media clock follows the PHC {phc} of the {leg} network interface.");
                    }
                    if let Some(from) = self.last_followed
                        && from != leg
                    {
                        self.failovers += 1;
                        self.last_failover = Some(Failover {
                            from,
                            to: leg,
                            time_change_ns: jump,
                            time: SystemTime::now(),
                        });
                    }
                    self.last_followed = Some(leg);
                }
                source.model.store(view.model);
            }
            None => {
                if decision.changed {
                    warn!(
                        "No PHC can be used, the media clock keeps running on its last rate estimate."
                    );
                }
            }
        }

        let followed = decision.selected.unwrap_or(Leg::Primary);
        if let Some(tracker) = self.trackers.get(followed) {
            let status = tracker.ptp_status.borrow().clone();
            self.status_tx.send_if_modified(|current| {
                let changed = *current != status;
                *current = status;
                changed
            });
        }

        let status = PhcStatus {
            followed_leg: decision.selected,
            leg_difference_ns: self.leg_difference_ns,
            failovers: self.failovers,
            last_failover: self.last_failover.clone(),
            legs: leg_statuses(&source.phcs, &self.trackers),
        };
        self.phc_status_tx.send_if_modified(|current| {
            let changed = *current != status;
            *current = status;
            changed
        });

        true
    }

    /// Sample a PHC and assess whether it can be used.
    fn assess(&mut self, leg: Leg, phc: &Phc) -> LegView {
        let Some(tracker) = (match leg {
            Leg::Primary => Some(&mut self.trackers.primary),
            Leg::Secondary => self.trackers.secondary.as_mut(),
        }) else {
            return LegView {
                model: phc.model(),
                usable: false,
            };
        };

        let link_up = link_up(&phc.interface);
        tracker.link_up = link_up;
        let sampling = match phc.sync() {
            Ok(Some(step)) => {
                // without a link, some PHCs run at a wrong rate, which shows as a step; that is not news
                if tracker.health == Health::Usable && link_up != Some(false) {
                    warn!("PHC {} was stepped by {step} ns.", phc.path);
                } else {
                    debug!("PHC {} was stepped by {step} ns.", phc.path);
                }
                tracker.stable_samples = 0;
                Ok(())
            }
            Ok(None) => {
                tracker.stable_samples = tracker.stable_samples.saturating_add(1);
                Ok(())
            }
            Err(e) => {
                tracker.stable_samples = 0;
                Err(e.to_string())
            }
        };
        let health = health(
            sampling,
            tracker.stable_samples,
            link_up,
            &tracker.ptp_status.borrow(),
        );
        if health != tracker.health {
            match &health {
                Health::Usable => info!(
                    "PHC {} of the {leg} network interface {} can be used again.",
                    phc.path, phc.interface
                ),
                reason => warn!(
                    "PHC {} of the {leg} network interface {} cannot be used, {reason}.",
                    phc.path, phc.interface
                ),
            }
            tracker.health = health.clone();
        }

        LegView {
            model: phc.model(),
            usable: health == Health::Usable,
        }
    }
}

/// The status of each PHC that is tracked.
fn leg_statuses(phcs: &Legs<Phc>, trackers: &Legs<LegTracker>) -> Legs<PhcLegStatus> {
    let status = |phc: &Phc, tracker: &LegTracker| PhcLegStatus {
        interface: phc.interface.clone(),
        device: phc.path.clone(),
        link_up: tracker.link_up,
        unusable_reason: match &tracker.health {
            Health::Usable => None,
            reason => Some(reason.to_string()),
        },
        frequency_offset_ppm: (phc.model().rate - 1.0) * 1e6,
        ptp: tracker.ptp_status.borrow().clone(),
    };
    Legs {
        primary: status(&phcs.primary, &trackers.primary),
        secondary: phcs
            .secondary
            .as_ref()
            .zip(trackers.secondary.as_ref())
            .map(|(phc, tracker)| status(phc, tracker)),
    }
}

/// An open PHC device and the model used to extrapolate its time.
struct Phc {
    path: String,
    /// The network interface the PHC belongs to.
    interface: String,
    /// Kept open for as long as the clock is in use, `clock_id` refers to it.
    _file: File,
    clock_id: clockid_t,
    estimator: std::sync::Mutex<Estimator>,
}

impl std::fmt::Debug for Phc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Phc").field("path", &self.path).finish()
    }
}

impl Phc {
    fn open(path: &Path, interface: String) -> ClockCreationResult<Self> {
        let display = path.display().to_string();
        let file = File::open(path)
            .map_err(|e| ClockCreationError::Open(display.clone(), e.to_string()))?;
        let clock_id = fd_to_clock_id(file.as_raw_fd());

        let mut estimator = Estimator::default();
        let sample = sample(clock_id)
            .map_err(|e| ClockCreationError::GetTime(display.clone(), e.to_string()))?;
        estimator.add(sample);

        Ok(Self {
            path: display,
            interface,
            _file: file,
            clock_id,
            estimator: std::sync::Mutex::new(estimator),
        })
    }

    /// Take a new sample. Returns the size of the step in ns if the PHC was stepped since the last sample.
    fn sync(&self) -> io::Result<Option<i64>> {
        let sample = sample(self.clock_id)?;
        Ok(self.estimator().add(sample))
    }

    fn model(&self) -> Model {
        self.estimator().model()
    }

    fn estimator(&self) -> std::sync::MutexGuard<'_, Estimator> {
        self.estimator
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// A PHC time and the `CLOCK_MONOTONIC_RAW` time at which it was read.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Sample {
    pub raw_ns: u64,
    pub phc_ns: u64,
}

/// Linear model of PHC time as a function of `CLOCK_MONOTONIC_RAW` time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Model {
    pub reference: Sample,
    /// PHC nanoseconds per `CLOCK_MONOTONIC_RAW` nanosecond.
    pub rate: f64,
}

impl Model {
    pub fn extrapolate(&self, raw_ns: u64) -> u64 {
        let elapsed = raw_ns as i64 - self.reference.raw_ns as i64;
        let phc = self.reference.phc_ns as i64 + (elapsed as f64 * self.rate).round() as i64;
        phc.max(0) as u64
    }
}

/// Estimates the [`Model`] from a series of samples.
#[derive(Debug)]
struct Estimator {
    samples: VecDeque<Sample>,
    rate: f64,
}

impl Default for Estimator {
    fn default() -> Self {
        Self {
            samples: VecDeque::new(),
            rate: 1.0,
        }
    }
}

impl Estimator {
    /// Add a sample. Returns the size of the step in ns if the sample shows the PHC was stepped.
    fn add(&mut self, sample: Sample) -> Option<i64> {
        let mut step = None;

        if self.samples.back().is_some() {
            let error = sample.phc_ns as i64 - self.model().extrapolate(sample.raw_ns) as i64;
            if error.abs() > STEP_THRESHOLD_NS {
                // the PHC was stepped, earlier samples are on a different timescale now; the frequency
                // did not change though, so the rate estimate is kept
                self.samples.clear();
                step = Some(error);
            }
        }

        self.samples.push_back(sample);
        while let Some(oldest) = self.samples.front() {
            if sample.raw_ns - oldest.raw_ns > RATE_WINDOW_NS && self.samples.len() > 2 {
                self.samples.pop_front();
            } else {
                break;
            }
        }

        if let (Some(oldest), Some(newest)) = (self.samples.front(), self.samples.back()) {
            let raw_span = newest.raw_ns - oldest.raw_ns;
            // short spans are dominated by measurement noise
            if raw_span >= RATE_WINDOW_NS / 4 {
                let rate = (newest.phc_ns as i64 - oldest.phc_ns as i64) as f64 / raw_span as f64;
                if (rate - 1.0).abs() <= MAX_RATE_DEVIATION {
                    self.rate = rate;
                }
            }
        }

        step
    }

    fn model(&self) -> Model {
        Model {
            reference: self.samples.back().copied().unwrap_or(Sample {
                raw_ns: 0,
                phc_ns: 0,
            }),
            rate: self.rate,
        }
    }
}

/// The current model, shared between the sync task (single writer) and any number of readers on
/// real-time threads. The internal PTP client publishes its clock the same way.
///
/// Readers never block or spin: models are written into a ring of three slots and published by
/// incrementing a counter, so the slot a reader reads from is only overwritten after two more models
/// have been published (usually after several hundred milliseconds). Should a reader be preempted for that
/// long, it notices and simply reads again.
#[derive(Debug)]
pub(super) struct PublishedModel {
    published: AtomicU64,
    slots: [ModelSlot; 3],
}

#[derive(Debug, Default)]
struct ModelSlot {
    raw_ns: AtomicU64,
    phc_ns: AtomicU64,
    rate: AtomicU64,
}

impl PublishedModel {
    pub(super) fn new(model: Model) -> Self {
        let it = Self {
            published: AtomicU64::new(0),
            slots: Default::default(),
        };
        it.write_slot(0, model);
        it
    }

    fn write_slot(&self, index: u64, model: Model) {
        let slot = &self.slots[(index % 3) as usize];
        slot.raw_ns.store(model.reference.raw_ns, Ordering::Relaxed);
        slot.phc_ns.store(model.reference.phc_ns, Ordering::Relaxed);
        slot.rate.store(model.rate.to_bits(), Ordering::Relaxed);
    }

    /// Must only be called from one thread at a time.
    pub(super) fn store(&self, model: Model) {
        let next = self.published.load(Ordering::Relaxed) + 1;
        // a reader that sees any of the slot's new values must also see that the model before this one has
        // been published, which is how it recognizes that its slot was rewritten
        fence(Ordering::Release);
        self.write_slot(next, model);
        self.published.store(next, Ordering::Release);
    }

    pub(super) fn load(&self) -> Model {
        loop {
            let before = self.published.load(Ordering::Acquire);
            let slot = &self.slots[(before % 3) as usize];
            let model = Model {
                reference: Sample {
                    raw_ns: slot.raw_ns.load(Ordering::Relaxed),
                    phc_ns: slot.phc_ns.load(Ordering::Relaxed),
                },
                rate: f64::from_bits(slot.rate.load(Ordering::Relaxed)),
            };
            fence(Ordering::Acquire);
            // the slot is only rewritten when `before + 3` is published, and writing it starts after
            // `before + 2` has been published
            if self.published.load(Ordering::Relaxed) <= before + 1 {
                return model;
            }
        }
    }
}

/// Read the PHC several times, each read bracketed by `CLOCK_MONOTONIC_RAW` reads, and use the read with
/// the shortest bracket, assuming the PHC was read in the middle of it.
fn sample(clock_id: clockid_t) -> io::Result<Sample> {
    let mut best: Option<(u64, Sample)> = None;
    for _ in 0..READS_PER_SAMPLE {
        let raw_1 = clock_ns(libc::CLOCK_MONOTONIC_RAW)?;
        let phc_ns = clock_ns(clock_id)?;
        let raw_2 = clock_ns(libc::CLOCK_MONOTONIC_RAW)?;
        let read_time = raw_2 - raw_1;
        if best.is_none_or(|(best_read_time, _)| read_time < best_read_time) {
            let raw_ns = raw_1 + read_time / 2;
            best = Some((read_time, Sample { raw_ns, phc_ns }));
        }
    }
    best.map(|(_, sample)| sample)
        .ok_or_else(|| io::Error::other("no PHC reads"))
}

pub(super) fn clock_ns(clock_id: clockid_t) -> io::Result<u64> {
    let mut tp = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: tp is a valid timespec to write to
    if unsafe { libc::clock_gettime(clock_id, &mut tp) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(tp.tv_sec as u64 * NANOS_PER_SEC as u64 + tp.tv_nsec as u64)
}

pub(super) fn to_timestamp(nanos: u64) -> Timestamp {
    Timestamp {
        seconds: nanos / NANOS_PER_SEC as u64,
        nanos: (nanos % NANOS_PER_SEC as u64) as u32,
    }
}

/// The dynamic POSIX clock id of an open PHC device, see `FD_TO_CLOCKID` in the kernel's
/// `Documentation/driver-api/ptp.rst`.
fn fd_to_clock_id(fd: i32) -> clockid_t {
    ((!(fd as clockid_t)) << 3) | 3
}

#[cfg(test)]
mod test {
    use super::*;

    const SEC: u64 = 1_000_000_000;

    /// Samples of a PHC that runs `ppm` faster than `CLOCK_MONOTONIC_RAW`, taken every 100 ms.
    fn samples(ppm: f64, start_raw: u64, start_phc: u64, count: u64) -> Vec<Sample> {
        (0..count)
            .map(|i| {
                let raw_elapsed = i * SAMPLE_INTERVAL.as_nanos() as u64;
                Sample {
                    raw_ns: start_raw + raw_elapsed,
                    phc_ns: start_phc + (raw_elapsed as f64 * (1.0 + ppm / 1e6)) as u64,
                }
            })
            .collect()
    }

    #[test]
    fn rate_is_estimated() {
        let mut estimator = Estimator::default();
        for sample in samples(8.8, 1000 * SEC, 17_000_000 * SEC, 40) {
            assert_eq!(estimator.add(sample), None);
        }
        let model = estimator.model();
        assert!((model.rate - 1.000_008_8).abs() < 1e-9, "{}", model.rate);

        // extrapolating 100 ms ahead is accurate to well below a microsecond
        let raw = model.reference.raw_ns + SAMPLE_INTERVAL.as_nanos() as u64;
        let expected = model.reference.phc_ns + (100_000_000.0 * 1.000_008_8) as u64;
        assert!((model.extrapolate(raw) as i64 - expected as i64).abs() < 10);
    }

    #[test]
    fn steps_are_detected_and_rate_is_kept() {
        let mut estimator = Estimator::default();
        for sample in samples(8.8, 1000 * SEC, 17_000_000 * SEC, 40) {
            estimator.add(sample);
        }
        let rate = estimator.model().rate;
        let last = *estimator.samples.back().expect("samples");

        // the PTP daemon steps the PHC back by one second
        let stepped = Sample {
            raw_ns: last.raw_ns + 100_000_000,
            phc_ns: last.phc_ns + 100_000_880 - SEC,
        };
        let step = estimator.add(stepped).expect("step detected");
        assert!((step + SEC as i64).abs() < 1000, "{step}");
        assert_eq!(estimator.model().reference, stepped);
        assert_eq!(estimator.model().rate, rate);
    }

    #[test]
    fn rate_needs_minimum_span() {
        let mut estimator = Estimator::default();
        // 400 ms of samples are too short for a reliable rate
        for sample in samples(8.8, SEC, SEC, 5) {
            estimator.add(sample);
        }
        assert_eq!(estimator.model().rate, 1.0);
        // ... 500 ms are enough
        for sample in samples(8.8, SEC, SEC, 6).into_iter().skip(5) {
            estimator.add(sample);
        }
        assert!((estimator.model().rate - 1.000_008_8).abs() < 1e-8);
    }

    #[test]
    fn published_model_round_trips() {
        let model = |i: u64| Model {
            reference: Sample {
                raw_ns: i,
                phc_ns: i * 2,
            },
            rate: 1.0 + i as f64 * 1e-6,
        };
        let published = PublishedModel::new(model(0));
        assert_eq!(published.load(), model(0));
        for i in 1..10 {
            published.store(model(i));
            assert_eq!(published.load(), model(i));
        }
    }

    /// Compares the extrapolated time against direct PHC reads. Run with
    /// `AES67_TEST_PHC=/dev/ptpX cargo test -- --ignored phc_tracking`.
    #[test]
    #[ignore = "needs a PHC device, set AES67_TEST_PHC"]
    fn phc_tracking_is_accurate() {
        let path = std::env::var("AES67_TEST_PHC").expect("AES67_TEST_PHC is set");
        let phc = Phc::open(Path::new(&path), String::new()).expect("PHC opened");

        let mut max_error = 0i64;
        for i in 0..50 {
            std::thread::sleep(SAMPLE_INTERVAL);
            phc.sync().expect("sampled");
            // check half way between two samples, where the extrapolation error is largest
            std::thread::sleep(SAMPLE_INTERVAL / 2);
            let direct = sample(phc.clock_id).expect("direct read");
            let error = phc.model().extrapolate(direct.raw_ns) as i64 - direct.phc_ns as i64;
            if i >= 30 {
                max_error = max_error.max(error.abs());
            }
        }
        println!("max extrapolation error after warm-up: {max_error} ns");
        assert!(max_error < 2_000, "{max_error} ns");
    }
}
