/*
 *  Copyright (C) 2026 Michael Bachmann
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

//! The clock the internal PTP client steers.

use crate::time::phc::{Model, PublishedModel, Sample};
use statime::{
    Clock, OverlayClock,
    config::TimePropertiesDS,
    time::{Duration, Time},
};
use statime_linux::clock::{LinuxClock, PortTimestampToTime};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use timestamped_socket::socket::Timestamp;

/// A clock on top of a system clock (`CLOCK_TAI`), which the PTP client steers without touching the
/// system clock. Clones share their state.
///
/// The PTP client runs on a normal thread. Real-time threads must not share a lock with it: if it was
/// preempted while holding the lock, they would have to wait until it runs again, which can take long
/// when the CPUs are busy. They read the clock with a [`ClockReader`] instead, which takes no lock.
#[derive(Debug)]
pub struct StatimeClock<C: Clock = LinuxClock> {
    steered: Arc<Mutex<Steered<C>>>,
    published: Arc<PublishedModel>,
}

#[derive(Debug)]
struct Steered<C: Clock> {
    clock: OverlayClock<C>,
    /// The frequency the clock was last set to.
    ppm: f64,
}

impl<C: Clock> Steered<C> {
    /// The steered clock as a function of the system clock's time.
    fn model(&self) -> Model {
        let system = self.clock.underlying().now();
        Model {
            reference: Sample {
                raw_ns: nanos(system),
                phc_ns: nanos(self.clock.time_from_underlying(system)),
            },
            rate: 1.0 + self.ppm / 1_000_000.0,
        }
    }
}

fn nanos(time: Time) -> u64 {
    time.secs() * 1_000_000_000 + time.subsec_nanos() as u64
}

impl<C: Clock> StatimeClock<C> {
    pub fn new(system_clock: C) -> Self {
        let steered = Steered {
            clock: OverlayClock::new(system_clock),
            ppm: 0.0,
        };
        Self {
            published: Arc::new(PublishedModel::new(steered.model())),
            steered: Arc::new(Mutex::new(steered)),
        }
    }

    /// A handle for reading the clock on real-time threads.
    pub fn reader(&self) -> ClockReader {
        ClockReader(self.published.clone())
    }

    fn steered(&self) -> MutexGuard<'_, Steered<C>> {
        self.steered.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change the clock and let the readers know.
    fn steer(
        &self,
        f: impl FnOnce(&mut Steered<C>) -> Result<Time, C::Error>,
    ) -> Result<Time, C::Error> {
        let mut steered = self.steered();
        let time = f(&mut steered)?;
        // still holding the lock, as models must be published one at a time
        self.published.store(steered.model());
        Ok(time)
    }
}

impl<C: Clock> Clone for StatimeClock<C> {
    fn clone(&self) -> Self {
        Self {
            steered: self.steered.clone(),
            published: self.published.clone(),
        }
    }
}

impl<C: Clock> Clock for StatimeClock<C> {
    type Error = C::Error;

    fn now(&self) -> Time {
        self.steered().clock.now()
    }

    fn set_frequency(&mut self, ppm: f64) -> Result<Time, Self::Error> {
        self.steer(|steered| {
            let time = steered.clock.set_frequency(ppm)?;
            steered.ppm = ppm;
            Ok(time)
        })
    }

    fn step_clock(&mut self, offset: Duration) -> Result<Time, Self::Error> {
        self.steer(|steered| steered.clock.step_clock(offset))
    }

    fn set_properties(&mut self, properties: &TimePropertiesDS) -> Result<(), Self::Error> {
        self.steered().clock.set_properties(properties)
    }
}

impl PortTimestampToTime for StatimeClock {
    fn port_timestamp_to_time(&self, timestamp: Timestamp) -> Time {
        self.steered().clock.port_timestamp_to_time(timestamp)
    }
}

/// Reads a [`StatimeClock`] without ever waiting for the PTP client.
#[derive(Debug, Clone)]
pub struct ClockReader(Arc<PublishedModel>);

impl ClockReader {
    /// The steered clock's time in ns when the system clock shows `system_ns`.
    pub fn ptp_ns(&self, system_ns: u64) -> u64 {
        self.0.load().extrapolate(system_ns)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::{
        convert::Infallible,
        sync::atomic::{AtomicU64, Ordering},
    };

    /// A system clock that shows whatever time it is set to.
    #[derive(Debug, Clone)]
    struct TestClock(Arc<AtomicU64>);

    impl Clock for TestClock {
        type Error = Infallible;

        fn now(&self) -> Time {
            Time::from_nanos(self.0.load(Ordering::Relaxed))
        }

        fn set_frequency(&mut self, _: f64) -> Result<Time, Self::Error> {
            unreachable!("the system clock is never steered")
        }

        fn step_clock(&mut self, _: Duration) -> Result<Time, Self::Error> {
            unreachable!("the system clock is never steered")
        }

        fn set_properties(&mut self, _: &TimePropertiesDS) -> Result<(), Self::Error> {
            Ok(())
        }
    }

    const START_NS: u64 = 1_798_000_000_000_000_000;

    #[test]
    fn readers_follow_the_steered_clock() {
        let system = Arc::new(AtomicU64::new(START_NS));
        let mut clock = StatimeClock::new(TestClock(system.clone()));
        let reader = clock.reader();

        let check = |clock: &StatimeClock<TestClock>| {
            // up to ten minutes without an update
            for elapsed_ms in [0, 1, 125, 1_000, 600_000] {
                let now = system.load(Ordering::Relaxed) + elapsed_ms * 1_000_000;
                let expected = nanos(
                    clock
                        .steered()
                        .clock
                        .time_from_underlying(Time::from_nanos(now)),
                );
                let read = reader.ptp_ns(now);
                assert!(
                    read.abs_diff(expected) <= 1,
                    "{elapsed_ms} ms: expected {expected}, got {read}"
                );
            }
        };

        check(&clock);
        clock.set_frequency(37.5).expect("steered");
        check(&clock);
        system.fetch_add(1_000_000_000, Ordering::Relaxed);
        check(&clock);
        clock
            .step_clock(Duration::from_fixed_nanos(-12_345_678_901i64))
            .expect("stepped");
        check(&clock);
        assert!(reader.ptp_ns(START_NS) < START_NS);
        system.fetch_add(1_000_000_000, Ordering::Relaxed);
        clock.set_frequency(-80.0).expect("steered");
        check(&clock);
    }

    #[test]
    fn readers_do_not_wait_for_the_ptp_client() {
        let clock = StatimeClock::new(TestClock(Arc::new(AtomicU64::new(START_NS))));
        let reader = clock.reader();
        // the PTP client was preempted while it was changing the clock; reading would never return if
        // it needed the lock
        let _steering = clock.steered();
        assert_eq!(reader.ptp_ns(START_NS + 5), START_NS + 5);
    }
}
