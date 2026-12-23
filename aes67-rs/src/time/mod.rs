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

//! Available clock sources:
//! - system time: used when the system clock is already synced to a PTP master
//! - passive: used when PTP is not available or required. Time is derived from RTP packet timestamps
//! - phc: used with PTP compatible network interfaces in combination with a ptp daemon like ptp4l
//! - statime: used when PTP is required but there is no external synchronization. Only possible if PTP port is not already used

mod failover;
mod phc;
mod ptp4l;
#[cfg(feature = "statime")]
mod statime;
mod status;

#[cfg(feature = "statime")]
use crate::time::statime::StatimePtpMediaClock;
use crate::{
    error::{ClockCreationError, ClockCreationResult, ClockError, ClockResult},
    formats::{Frames, FramesPerSecond},
    legs::Legs,
    nic::{find_clock_nic_with_name, phc_device_for_interface},
    time::{
        phc::{PhcClock, PhcDevice},
        ptp4l::ExpectedInterface,
    },
};
use clock_steering::{Clock as CSClock, unix::UnixClock};
use core::fmt;
use libc::{clock_gettime, clockid_t, timespec};
pub use ptp_management_client::{ClockIdentity, PortIdentity, PortState};
pub use ptp4l::{PtpInfo, PtpStatus};
use serde::{Deserialize, Serialize};
pub use status::{ClockSource, Failover, PhcLegStatus, PhcStatus};
use std::{
    io,
    ops::Sub,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, SystemTime},
};
use tokio::sync::watch;
use tosub::Subsystem;
use tracing::{error, info};
#[cfg(feature = "statime")]
use worterbuch_client::{Worterbuch, topic};

pub const NANOS_PER_SEC: u128 = 1_000_000_000;
pub const NANOS_PER_MILLI: u64 = 1_000_000;
pub const MICROS_PER_MILLI: u64 = 1_000;
pub const NANOS_PER_MICRO: u64 = 1_000;
pub const MILLIS_PER_SEC: u64 = 1_000;
pub const MICROS_PER_SEC: u64 = 1_000_000;

pub const NANOS_PER_SEC_F: f64 = 1_000_000_000.0;
pub const NANOS_PER_MILLI_F: f64 = 1_000_000.0;
pub const MICROS_PER_MILLI_F: f32 = 1_000.0;
pub const NANOS_PER_MICRO_F: f64 = 1_000.0;
pub const MILLIS_PER_SEC_F: f32 = 1_000.0;
pub const MICROS_PER_SEC_F: f64 = 1_000_000.0;

/// The clocks created last, together with the configuration they were created for. Clocks are shared
/// by everything that requests the same configuration; a different configuration replaces them.
static CLOCKS: Mutex<Option<CachedClocks>> = Mutex::new(None);

struct CachedClocks {
    key: ClockKey,
    clocks: Legs<Clock>,
}

/// The parts of a clock configuration that determine which clock is created.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClockKey {
    System {
        sample_rate: FramesPerSecond,
    },
    Phc {
        nics: Legs<PhcNic>,
        sample_rate: FramesPerSecond,
    },
    #[cfg(feature = "statime")]
    Internal {
        app_name: String,
        nics: Legs<String>,
        sample_rate: FramesPerSecond,
    },
}

impl ClockKey {
    // the app name only distinguishes internal PTP clocks
    #[cfg_attr(not(feature = "statime"), allow(unused_variables))]
    fn new(app_name: &str, mode: &Option<ClockMode>, sample_rate: FramesPerSecond) -> Self {
        match mode {
            None | Some(ClockMode::System) => ClockKey::System { sample_rate },
            Some(ClockMode::Phc { nics, .. }) => ClockKey::Phc {
                nics: nics.clone(),
                sample_rate,
            },
            #[cfg(feature = "statime")]
            Some(ClockMode::Internal { nics, .. }) => ClockKey::Internal {
                app_name: app_name.to_owned(),
                nics: nics.clone(),
                sample_rate,
            },
        }
    }
}

pub type SystemTimestamp = Timestamp;
pub type PtpTimestamp = Timestamp;

pub enum ClockMode<'a> {
    System,
    Phc {
        nics: Legs<PhcNic>,
        subsys: &'a Subsystem,
    },
    #[cfg(feature = "statime")]
    Internal {
        nics: Legs<String>,
        wb: Worterbuch,
    },
}

/// A NIC whose PHC is synchronized by an external ptp4l instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhcNic {
    /// The name of the network interface.
    pub name: String,
    /// Path of the management socket of the ptp4l instance synchronizing the PHC. `None` uses
    /// `/run/ptp4lro-<interface>` if it exists, otherwise ptp4l's default read-only socket. When several
    /// ptp4l instances run on the same machine, each needs its own socket, e.g.
    /// `--uds_ro_address /run/ptp4lro-<interface>`.
    pub ptp4l_socket: Option<PathBuf>,
}

impl PhcNic {
    /// A NIC whose ptp4l instance's management socket is looked up automatically.
    pub fn new(name: impl Into<String>) -> Self {
        PhcNic {
            name: name.into(),
            ptp4l_socket: None,
        }
    }
}

fn all_tracking(clocks: &Legs<Clock>) -> bool {
    clocks.iter().all(|(_, clock)| clock.is_tracking())
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct Timestamp {
    pub seconds: u64,
    pub nanos: u32,
}

impl From<clock_steering::Timestamp> for Timestamp {
    fn from(value: clock_steering::Timestamp) -> Self {
        Timestamp {
            seconds: value.seconds as u64,
            nanos: value.nanos,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Time {
    pub media_time: Frames,
    pub ptp_time: Timestamp,
    /// `CLOCK_MONOTONIC` at the time the clock was read. This is unaffected by steps of the system clock
    /// and can be used to sleep until a given media time, see [`crate::utils::sleep_precise`].
    pub system_time: Timestamp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClockDuration {
    pub media_duration: Frames,
    pub ptp_duration: Duration,
}

impl fmt::Display for ClockDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} frames ({:?})",
            self.media_duration, self.ptp_duration
        )
    }
}

impl Sub for Time {
    type Output = ClockDuration;

    fn sub(self, rhs: Self) -> Self::Output {
        let self_ptp = timestamp_to_duration(self.ptp_time);
        let rhs_ptp = timestamp_to_duration(rhs.ptp_time);
        let media_duration = self.media_time.saturating_sub(rhs.media_time);
        let ptp_duration = self_ptp.saturating_sub(rhs_ptp);
        ClockDuration {
            media_duration,
            ptp_duration,
        }
    }
}

impl Time {
    pub fn ptp_time_millis(&self) -> u64 {
        timestamp_to_duration(self.ptp_time).as_millis() as u64
    }
}

pub trait MediaClock: Clone + Send + 'static {
    fn current_time(&mut self) -> ClockResult<Time>;
}

#[derive(Debug, Clone)]
pub enum Clock {
    System(UnixMediaClock),
    Phc(PhcClock),
    #[cfg(feature = "statime")]
    Statime(StatimePtpMediaClock),
}

impl Clock {
    pub fn sample_rate(&self) -> FramesPerSecond {
        match self {
            Clock::System(clock) => clock.sample_rate,
            Clock::Phc(clock) => clock.sample_rate(),
            #[cfg(feature = "statime")]
            Clock::Statime(clock) => clock.sample_rate(),
        }
    }

    /// Whether the clock still follows its time source. A clock that stopped doing so (e.g. because the
    /// task tracking it was shut down) is replaced the next time a clock is requested.
    fn is_tracking(&self) -> bool {
        match self {
            Clock::System(_) => true,
            Clock::Phc(clock) => clock.is_tracking(),
            #[cfg(feature = "statime")]
            Clock::Statime(_) => true,
        }
    }

    /// What the clock follows.
    pub fn source(&self) -> ClockSource {
        match self {
            Clock::System(_) => ClockSource::System,
            Clock::Phc(_) => ClockSource::Phc,
            #[cfg(feature = "statime")]
            Clock::Statime(_) => ClockSource::Statime,
        }
    }

    /// The status of the PHCs the clock follows, for a clock following PHCs.
    pub fn phc_status(&self) -> Option<watch::Receiver<PhcStatus>> {
        match self {
            Clock::Phc(clock) => Some(clock.status()),
            _ => None,
        }
    }

    /// The status of the PTP daemon synchronizing the clock, if it is monitored.
    pub fn ptp_status(&self) -> Option<watch::Receiver<PtpStatus>> {
        match self {
            Clock::System(_) => None,
            Clock::Phc(clock) => Some(clock.ptp_status()),
            #[cfg(feature = "statime")]
            Clock::Statime(_) => None,
        }
    }
}

impl MediaClock for Clock {
    fn current_time(&mut self) -> ClockResult<Time> {
        match self {
            Clock::System(clock) => clock.current_time(),
            Clock::Phc(clock) => clock.current_time(),
            #[cfg(feature = "statime")]
            Clock::Statime(clock) => clock.current_time(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UnixMediaClock {
    unix_clock: UnixClock,
    sample_rate: FramesPerSecond,
}

impl UnixMediaClock {
    pub fn system_clock(sample_rate: FramesPerSecond) -> Self {
        UnixMediaClock {
            unix_clock: UnixClock::CLOCK_TAI,
            sample_rate,
        }
    }
}

impl MediaClock for UnixMediaClock {
    fn current_time(&mut self) -> ClockResult<Time> {
        #[cfg(debug_assertions)]
        let start = std::time::Instant::now();

        let now = self.unix_clock.now();

        #[cfg(debug_assertions)]
        let end = std::time::Instant::now();

        #[cfg(debug_assertions)]
        {
            let time = (end - start).as_micros();
            if time > 500 {
                tracing::warn!("Getting time took {time} µs",);
            }
        }

        let ptp_time = match now {
            Ok(it) => it.into(),
            Err(e) => return Err(ClockError::other(e)),
        };
        let system_time = monotonic_time()?;
        let media_time = to_media_time(ptp_time, self.sample_rate);
        Ok(Time {
            media_time,
            ptp_time,
            system_time,
        })
    }
}

/// The current `CLOCK_MONOTONIC` time.
pub fn monotonic_time() -> ClockResult<Timestamp> {
    let tp = get_time(libc::CLOCK_MONOTONIC)?;
    Ok(Timestamp {
        seconds: tp.tv_sec as u64,
        nanos: tp.tv_nsec as u32,
    })
}

pub fn timestamp_to_duration(ts: Timestamp) -> Duration {
    Duration::new(ts.seconds, ts.nanos)
}

pub fn timespec_to_duration(tp: timespec) -> Duration {
    Duration::new(tp.tv_sec as u64, tp.tv_nsec as u32)
}

pub fn to_system_time(ts: Timestamp) -> SystemTime {
    SystemTime::UNIX_EPOCH + timestamp_to_duration(ts)
}

pub fn to_media_time(ptp_time: Timestamp, sample_rate: FramesPerSecond) -> u64 {
    let ptp_nanos = timestamp_to_duration(ptp_time).as_nanos();
    let total_frames = (ptp_nanos * sample_rate as u128) / NANOS_PER_SEC;
    total_frames as u64
}

pub fn get_time(clock_id: clockid_t) -> io::Result<timespec> {
    let mut tp = timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { clock_gettime(clock_id, &mut tp) } != 0 {
        let e = io::Error::last_os_error();
        error!("Could not get current time of clock {clock_id}: {e}");
        Err(e)
    } else {
        Ok(tp)
    }
}

/// Get the primary clock for the given configuration.
///
/// Clocks are shared: as long as the configuration stays the same, every call returns the same clock.
/// Requesting a different configuration creates a new clock; clocks handed out earlier keep working.
/// Errors are not cached, so a failed attempt (e.g. because the PTP daemon was not running yet) can
/// simply be repeated.
pub fn get_primary_clock(
    app_name: String,
    ptp_mode: Option<ClockMode>,
    sample_rate: FramesPerSecond,
) -> ClockCreationResult<Clock> {
    Ok(get_clocks(app_name, ptp_mode, sample_rate)?.primary)
}

fn get_clocks(
    app_name: String,
    ptp_mode: Option<ClockMode>,
    sample_rate: FramesPerSecond,
) -> ClockCreationResult<Legs<Clock>> {
    let key = ClockKey::new(&app_name, &ptp_mode, sample_rate);
    let mut cache = CLOCKS.lock().unwrap_or_else(PoisonError::into_inner);

    if let Some(cached) = cache.as_ref() {
        if cached.key == key && all_tracking(&cached.clocks) {
            return Ok(cached.clocks.clone());
        }
        // the internal PTP clock holds the PTP ports for the rest of the process' lifetime, a second
        // one could not be started
        #[cfg(feature = "statime")]
        if matches!(cached.key, ClockKey::Internal { .. }) {
            return Err(ClockCreationError::InternalClockInUse);
        }
    }

    let clocks = create_clocks(app_name, ptp_mode, sample_rate)?;
    *cache = Some(CachedClocks {
        key,
        clocks: clocks.clone(),
    });
    Ok(clocks)
}

#[cfg_attr(not(feature = "statime"), allow(unused_variables))]
fn create_clocks(
    app_name: String,
    ptp_mode: Option<ClockMode>,
    sample_rate: FramesPerSecond,
) -> ClockCreationResult<Legs<Clock>> {
    match ptp_mode {
        None | Some(ClockMode::System) => create_system_clock(sample_rate)
            .map(Clock::System)
            .map(Legs::single),
        // a single clock that fails over between the PHCs
        Some(ClockMode::Phc { nics, subsys }) => create_phc_clock(subsys, sample_rate, nics)
            .map(Clock::Phc)
            .map(Legs::single),
        #[cfg(feature = "statime")]
        Some(ClockMode::Internal { nics, wb }) => {
            let redundant = nics.is_redundant();
            let primary = create_statime_clock(
                if redundant {
                    topic!(app_name, "clock", "primary")
                } else {
                    topic!(app_name, "clock")
                },
                sample_rate,
                wb.clone(),
                nics.primary,
            )
            .map(Clock::Statime)?;
            let secondary = nics
                .secondary
                .map(|nic| {
                    create_statime_clock(
                        topic!(app_name, "clock", "secondary"),
                        sample_rate,
                        wb,
                        nic,
                    )
                    .map(Clock::Statime)
                })
                .transpose()?;
            Ok(Legs { primary, secondary })
        }
    }
}

fn create_system_clock(sample_rate: FramesPerSecond) -> ClockCreationResult<UnixMediaClock> {
    info!("Creating new system clock …");
    let clock = UnixMediaClock::system_clock(sample_rate);
    Ok(clock)
}

fn create_phc_clock(
    subsys: &Subsystem,
    sample_rate: FramesPerSecond,
    nics: Legs<PhcNic>,
) -> ClockCreationResult<PhcClock> {
    let devices = nics.try_map(|nic| {
        info!("Creating new PHC clock on NIC {} …", nic.name);
        let iface = find_clock_nic_with_name(&nic.name)?;
        let Some(path) = phc_device_for_interface(&iface)? else {
            return Err(ClockCreationError::PtpNotSupported(iface.name.clone()));
        };
        Ok(PhcDevice {
            path,
            interface: ExpectedInterface {
                name: iface.name.clone(),
                mac: iface.mac.map(|mac| mac.octets()),
            },
            ptp4l_socket: nic.ptp4l_socket,
        })
    })?;
    if let Some(secondary) = &devices.secondary
        && same_phc(&devices.primary.path, &secondary.path)
    {
        return Err(ClockCreationError::SamePhcForBothLegs(
            devices.primary.interface.name.clone(),
            secondary.interface.name.clone(),
            devices.primary.path.display().to_string(),
        ));
    }
    PhcClock::open(subsys, devices, sample_rate)
}

/// Whether two PHC device paths refer to the same clock (two ports of a NIC may share one).
fn same_phc(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

#[cfg(feature = "statime")]
fn create_statime_clock(
    app_name: String,
    sample_rate: FramesPerSecond,
    wb: Worterbuch,
    nic: String,
) -> ClockCreationResult<StatimePtpMediaClock> {
    info!("Creating new statime clock on NIC {nic} …");
    let iface = find_clock_nic_with_name(&nic)?;
    let clock = StatimePtpMediaClock::new(app_name, iface, sample_rate, wb)?;
    Ok(clock)
}

pub fn to_nanos(tp: timespec) -> i128 {
    tp.tv_sec as i128 * NANOS_PER_SEC as i128 + tp.tv_nsec as i128
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::legs::Leg;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_phc_reached_through_a_link_is_the_same_phc() {
        let dir = std::env::temp_dir().join(format!("aes67-same-phc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let ptp0 = dir.join("ptp0");
        let ptp1 = dir.join("ptp1");
        let link = dir.join("link");
        std::fs::write(&ptp0, "").expect("ptp0");
        std::fs::write(&ptp1, "").expect("ptp1");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&ptp0, &link).expect("link");

        assert!(same_phc(&ptp0, &ptp0));
        assert!(same_phc(&ptp0, &link));
        assert!(!same_phc(&ptp0, &ptp1));

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The clock cache is global, tests using it must not run concurrently.
    static CACHE_LOCK: Mutex<()> = Mutex::new(());

    fn in_root<F>(f: impl FnOnce(Subsystem) -> F + Send + 'static)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        // panics inside the root are caught by it, so completion is reported separately
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = runtime
            .block_on(
                tosub::build_root("test")
                    .catch_no_signals()
                    .no_shutdown_on_stdin_close()
                    .with_timeout(Duration::from_secs(1))
                    .start_raw(async move |s: Subsystem| {
                        f(s.clone()).await;
                        done_tx.send(()).ok();
                        s.request_global_shutdown();
                        Ok::<(), ClockCreationError>(())
                    }),
            )
            .expect("root ran");
        done_rx
            .try_recv()
            .expect("test body completed without panicking");
    }

    fn media_time(clock: &mut Clock) -> Frames {
        clock.current_time().expect("time").media_time
    }

    #[test]
    fn errors_are_not_cached_and_configuration_changes_are_applied() {
        let _lock = CACHE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        in_root(async |s| {
            let failed = get_primary_clock(
                "test".to_owned(),
                Some(ClockMode::Phc {
                    nics: Legs::single(PhcNic::new("no-such-nic")),
                    subsys: &s,
                }),
                48_000,
            );
            assert!(matches!(failed, Err(ClockCreationError::NoSuchNIC(_))));

            // a failed attempt does not prevent creating a clock afterwards
            let mut clock_48k = get_primary_clock("test".to_owned(), None, 48_000).expect("clock");
            // a different configuration yields a different clock
            let mut clock_96k =
                get_primary_clock("test".to_owned(), Some(ClockMode::System), 96_000)
                    .expect("clock");

            let ratio = media_time(&mut clock_96k) as f64 / media_time(&mut clock_48k) as f64;
            assert!((ratio - 2.0).abs() < 1e-6, "{ratio}");
        });
    }

    /// Run with `AES67_TEST_PHC_NIC=<interface> cargo test -- --ignored phc_clocks`.
    #[test]
    #[ignore = "needs a NIC with a PHC, set AES67_TEST_PHC_NIC"]
    fn phc_clocks_are_shared_and_replaced_when_no_longer_tracked() {
        let _lock = CACHE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let nic = std::env::var("AES67_TEST_PHC_NIC").expect("AES67_TEST_PHC_NIC is set");

        let first = Arc::new(Mutex::new(None));
        let first_clone = first.clone();
        let nic_clone = nic.clone();
        in_root(async move |s| {
            let mode = || ClockMode::Phc {
                nics: Legs::single(PhcNic::new(nic_clone.clone())),
                subsys: &s,
            };
            let Clock::Phc(a) =
                get_primary_clock("test".to_owned(), Some(mode()), 48_000).expect("clock")
            else {
                panic!("not a PHC clock")
            };
            let Clock::Phc(b) =
                get_primary_clock("test".to_owned(), Some(mode()), 48_000).expect("clock")
            else {
                panic!("not a PHC clock")
            };
            assert!(a.shares_phc_with(&b));
            assert!(a.is_tracking());
            *first_clone.lock().expect("lock") = Some(a);
        });

        // the subsystem running the sync task has shut down
        let first = first.lock().expect("lock").take().expect("clock");
        assert!(!first.is_tracking());

        in_root(async move |s| {
            let Clock::Phc(replacement) = get_primary_clock(
                "test".to_owned(),
                Some(ClockMode::Phc {
                    nics: Legs::single(PhcNic::new(nic)),
                    subsys: &s,
                }),
                48_000,
            )
            .expect("clock") else {
                panic!("not a PHC clock")
            };
            assert!(!replacement.shares_phc_with(&first));
            assert!(replacement.is_tracking());
        });
    }

    /// Run with `AES67_TEST_PHC_NIC=<interface> [AES67_TEST_PTP4L_SOCKET=<path>] cargo test -- --ignored
    /// --nocapture ptp_status`. Prints the status; expects it to be available.
    #[test]
    #[ignore = "needs a NIC with a PHC synchronized by ptp4l, set AES67_TEST_PHC_NIC"]
    fn ptp_status_is_reported() {
        let _lock = CACHE_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let nic = std::env::var("AES67_TEST_PHC_NIC").expect("AES67_TEST_PHC_NIC is set");
        let socket = std::env::var("AES67_TEST_PTP4L_SOCKET")
            .ok()
            .map(PathBuf::from);

        in_root(async move |s| {
            let clock = get_primary_clock(
                "test".to_owned(),
                Some(ClockMode::Phc {
                    nics: Legs::single(PhcNic {
                        name: nic,
                        ptp4l_socket: socket,
                    }),
                    subsys: &s,
                }),
                48_000,
            )
            .expect("clock");
            let mut status = clock.ptp_status().expect("PTP status is monitored");
            let status = tokio::time::timeout(
                Duration::from_secs(5),
                status.wait_for(|it| *it != PtpStatus::Unknown),
            )
            .await
            .expect("status within 5 s")
            .expect("monitor running")
            .clone();
            println!("{status:#?}");
            println!("{}", serde_json::to_string(&status).expect("serializable"));
            assert!(matches!(status, PtpStatus::Available(_)), "{status:?}");

            // the PHC status carries the same PTP status once the next sample has been taken
            let mut phc_status = clock.phc_status().expect("PHC status");
            let phc_status = tokio::time::timeout(
                Duration::from_secs(1),
                phc_status.wait_for(|it| it.legs.primary.ptp == status),
            )
            .await
            .expect("PHC status within 1 s")
            .expect("sync task running")
            .clone();
            println!("{phc_status:#?}");
            assert_eq!(phc_status.followed_leg, Some(Leg::Primary));
            assert!(phc_status.legs.primary.usable(), "{phc_status:?}");
            assert!(phc_status.legs.secondary.is_none());
            assert_eq!(phc_status.failovers, 0);
        });
    }
}
