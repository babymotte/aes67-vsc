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
    time::{
        MediaClock, NANOS_PER_SEC, Time, Timestamp,
        ptp4l::{ExpectedInterface, PtpStatus, spawn_monitor},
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
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering, fence},
    },
    time::Duration,
};
use tokio::{select, sync::watch, time::MissedTickBehavior};
use tosub::Subsystem;
use tracing::{error, info, warn};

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

#[derive(Debug, Clone)]
pub struct PhcClock {
    sample_rate: FramesPerSecond,
    phc: Arc<Phc>,
    ptp_status: watch::Receiver<PtpStatus>,
}

/// The ptp4l instance synchronizing a PHC.
#[derive(Debug, Clone)]
pub(crate) struct Ptp4lInstance {
    /// Path of its management socket, if configured; otherwise it is looked up by interface name
    pub socket: Option<PathBuf>,
    /// The interface it is expected to run on
    pub interface: ExpectedInterface,
}

impl PhcClock {
    /// Open the PHC at `path` (e.g. `/dev/ptp0`) and start tracking it. If `ptp4l` is given, the
    /// status of the PTP daemon is monitored through its management socket.
    pub(crate) fn open(
        subsys: &Subsystem,
        path: impl AsRef<Path>,
        sample_rate: FramesPerSecond,
        ptp4l: Option<Ptp4lInstance>,
    ) -> ClockCreationResult<Self> {
        let path = path.as_ref();
        let phc = Arc::new(Phc::open(path)?);

        info!("Starting PHC clock sync task for {} …", path.display());
        // the task only holds a weak reference, so it ends once no clock uses this PHC anymore
        let sync_phc = Arc::downgrade(&phc);
        let phc_path = phc.path.clone();
        subsys.spawn(
            format!("phc-clock-sync-{}", path.display()),
            move |s| async move {
                let mut interval = tokio::time::interval(SAMPLE_INTERVAL);
                interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
                let mut failing = false;

                loop {
                    select! {
                        _ = s.shutdown_requested() => break,
                        _ = interval.tick() => {},
                    }

                    let Some(phc) = sync_phc.upgrade() else {
                        info!("PHC {phc_path} is no longer in use, stopping sync task.");
                        break;
                    };

                    match phc.sync() {
                        Ok(Some(step)) => {
                            warn!("PHC {phc_path} was stepped by {step} ns.")
                        }
                        Ok(None) => {}
                        Err(e) => {
                            if !failing {
                                error!("Failed to sample PHC {phc_path}: {e}");
                            }
                            failing = true;
                            continue;
                        }
                    }

                    if failing {
                        info!("Sampling PHC {phc_path} works again.");
                        failing = false;
                    }
                }

                if let Some(phc) = sync_phc.upgrade() {
                    phc.tracking.store(false, Ordering::Release);
                }

                Ok::<(), ClockError>(())
            },
        );

        let ptp_status = match ptp4l {
            Some(ptp4l) => {
                spawn_monitor(subsys, ptp4l.socket, ptp4l.interface, Arc::downgrade(&phc))
            }
            None => {
                watch::channel(PtpStatus::Unavailable {
                    reason: "PTP daemon is not monitored".to_owned(),
                })
                .1
            }
        };

        Ok(Self {
            sample_rate,
            phc,
            ptp_status,
        })
    }

    /// The status of the PTP daemon synchronizing the PHC.
    pub fn ptp_status(&self) -> watch::Receiver<PtpStatus> {
        self.ptp_status.clone()
    }

    /// Whether the PHC is still being tracked. Once the sync task has stopped (e.g. because its
    /// subsystem was shut down), the clock keeps extrapolating from the last sample but no longer
    /// follows rate changes or steps of the PHC.
    pub fn is_tracking(&self) -> bool {
        self.phc.tracking.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn shares_phc_with(&self, other: &PhcClock) -> bool {
        Arc::ptr_eq(&self.phc, &other.phc)
    }
}

impl MediaClock for PhcClock {
    fn current_time(&mut self) -> ClockResult<Time> {
        let raw = clock_ns(libc::CLOCK_MONOTONIC_RAW)?;
        let system = clock_ns(libc::CLOCK_MONOTONIC)?;
        let ptp_time = to_timestamp(self.phc.model.load().extrapolate(raw));
        Ok(Time {
            media_time: to_media_time(ptp_time, self.sample_rate),
            ptp_time,
            system_time: to_timestamp(system),
        })
    }
}

/// An open PHC device and the model used to extrapolate its time.
struct Phc {
    path: String,
    /// Kept open for as long as the clock is in use, `clock_id` refers to it.
    _file: File,
    clock_id: clockid_t,
    model: PublishedModel,
    estimator: std::sync::Mutex<Estimator>,
    tracking: AtomicBool,
}

impl std::fmt::Debug for Phc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Phc").field("path", &self.path).finish()
    }
}

impl Phc {
    fn open(path: &Path) -> ClockCreationResult<Self> {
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
            _file: file,
            clock_id,
            model: PublishedModel::new(estimator.model()),
            estimator: std::sync::Mutex::new(estimator),
            tracking: AtomicBool::new(true),
        })
    }

    /// Take a new sample and publish the updated model. Returns the size of the step in ns if the PHC
    /// was stepped since the last sample.
    fn sync(&self) -> io::Result<Option<i64>> {
        let sample = sample(self.clock_id)?;
        let mut estimator = match self.estimator.lock() {
            Ok(it) => it,
            Err(poisoned) => poisoned.into_inner(),
        };
        let step = estimator.add(sample);
        self.model.store(estimator.model());
        Ok(step)
    }
}

/// A PHC time and the `CLOCK_MONOTONIC_RAW` time at which it was read.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Sample {
    raw_ns: u64,
    phc_ns: u64,
}

/// Linear model of PHC time as a function of `CLOCK_MONOTONIC_RAW` time.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Model {
    reference: Sample,
    /// PHC nanoseconds per `CLOCK_MONOTONIC_RAW` nanosecond.
    rate: f64,
}

impl Model {
    fn extrapolate(&self, raw_ns: u64) -> u64 {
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
/// real-time threads.
///
/// Readers never block or spin: models are written into a ring of three slots and published by
/// incrementing a counter, so the slot a reader reads from is only overwritten after two more models
/// have been published (i.e. after several hundred milliseconds). Should a reader be preempted for that
/// long, it notices and simply reads again.
#[derive(Debug)]
struct PublishedModel {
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
    fn new(model: Model) -> Self {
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
    fn store(&self, model: Model) {
        let next = self.published.load(Ordering::Relaxed) + 1;
        self.write_slot(next, model);
        self.published.store(next, Ordering::Release);
    }

    fn load(&self) -> Model {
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

fn clock_ns(clock_id: clockid_t) -> io::Result<u64> {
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

fn to_timestamp(nanos: u64) -> Timestamp {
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
        let phc = Phc::open(Path::new(&path)).expect("PHC opened");

        let mut max_error = 0i64;
        for i in 0..50 {
            std::thread::sleep(SAMPLE_INTERVAL);
            phc.sync().expect("sampled");
            // check half way between two samples, where the extrapolation error is largest
            std::thread::sleep(SAMPLE_INTERVAL / 2);
            let direct = sample(phc.clock_id).expect("direct read");
            let error = phc.model.load().extrapolate(direct.raw_ns) as i64 - direct.phc_ns as i64;
            if i >= 30 {
                max_error = max_error.max(error.abs());
            }
        }
        println!("max extrapolation error after warm-up: {max_error} ns");
        assert!(max_error < 2_000, "{max_error} ns");
    }
}
