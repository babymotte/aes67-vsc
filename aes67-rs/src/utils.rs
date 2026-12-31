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

use miette::{Context, IntoDiagnostic};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use std::{
    any::Any,
    fmt::Debug,
    iter::Sum,
    ops::{Add, Div},
};
use thread_priority::{
    RealtimeThreadSchedulePolicy, ThreadPriority, ThreadSchedulePolicy,
    set_thread_priority_and_policy, thread_native_id,
};
use tokio::sync::mpsc::{self, error::TryRecvError};
use tracing::{info, warn};

use crate::time::SystemTimestamp;

pub const U8_WRAP: u16 = 256;
pub const U16_WRAP: u32 = 65536;
pub const U32_WRAP: u64 = 4294967296;

pub struct RequestResponseServerChannel<Req, Resp> {
    requests: mpsc::Receiver<Req>,
    responses: mpsc::Sender<Resp>,
}

impl<Req, Resp> RequestResponseServerChannel<Req, Resp> {
    pub async fn on_request(&mut self) -> Option<Req> {
        self.requests.recv().await
    }

    pub fn try_on_request(&mut self) -> Result<Req, TryRecvError> {
        self.requests.try_recv()
    }

    pub fn respond(&self, resp: Resp) -> bool {
        self.responses.try_send(resp).is_ok()
    }
}

pub fn panic_to_string(panic: Box<dyn Any + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&'static str>() {
        s.to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

pub trait GetAverage<T> {
    fn average(&self) -> T;
}

impl<N, S> GetAverage<N> for S
where
    N: Copy + TryFrom<usize, Error: Debug> + Add + Div<Output = N> + Sum<N>,
    S: AsRef<[N]>,
{
    fn average(&self) -> N {
        let slice = self.as_ref();
        slice.iter().map(ToOwned::to_owned).sum::<N>()
            / N::try_from(slice.len()).expect("cannot cast slice length to value type")
    }
}

pub struct AverageCalculationBuffer<N> {
    buffer: Box<[N]>,
    cursor: usize,
}

impl<N> AverageCalculationBuffer<N>
where
    Box<[N]>: GetAverage<N>,
{
    pub fn new(buffer: Box<[N]>) -> Self {
        Self { buffer, cursor: 0 }
    }

    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn update(&mut self, value: N) -> Option<N> {
        self.buffer[self.cursor] = value;
        self.cursor += 1;
        if self.cursor >= self.buffer.len() {
            self.cursor = 0;
            let average = self.buffer.average();
            Some(average)
        } else {
            None
        }
    }
}

pub fn set_realtime_priority() {
    let pid = thread_native_id();
    if let Err(e) = set_thread_priority_and_policy(
        pid,
        ThreadPriority::Max,
        ThreadSchedulePolicy::Realtime(RealtimeThreadSchedulePolicy::Fifo),
    )
    .into_diagnostic()
    {
        warn!("Could not set thread priority: {:?}", e);
    } else {
        info!("Successfully set real time priority for thread {pid}.");
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AtomicF32(AtomicU32);

impl AtomicF32 {
    pub fn new(val: f32) -> Self {
        Self(AtomicU32::new(val.to_bits()))
    }

    pub fn load(&self, ordering: Ordering) -> f32 {
        f32::from_bits(self.0.load(ordering))
    }

    pub fn store(&self, val: f32, ordering: Ordering) {
        self.0.store(val.to_bits(), ordering);
    }
}

pub fn prevent_deep_c_state() -> miette::Result<std::fs::File> {
    let mut f = File::options()
        .write(true)
        .open("/dev/cpu_dma_latency")
        .into_diagnostic()
        .wrap_err("Could not open /dev/cpu_dma_latency")?;
    f.write_all(&0u32.to_le_bytes())
        .into_diagnostic()
        .wrap_err("Could not write to /dev/cpu_dma_latency")?;
    // keep f alive for the duration
    Ok(f)
}

/// Keep the memory of the whole process in RAM, so that real-time threads never have to wait for a page of
/// code or data to be read back from disk after it was evicted. This includes memory allocated later. Pages
/// are locked once they are first used, so large buffers only take up the memory they actually need.
///
/// This needs an unlimited `RLIMIT_MEMLOCK` or `CAP_IPC_LOCK`. Without them nothing is locked, because
/// allocating memory would fail once the limit was reached.
pub fn lock_memory() {
    let limit = raise_memlock_limit();
    // SAFETY: only changes how the kernel manages the process' pages
    let locked =
        unsafe { libc::mlockall(libc::MCL_CURRENT | libc::MCL_FUTURE | libc::MCL_ONFAULT) } == 0;
    if locked && may_allocate_beyond(limit) {
        info!("Memory locked.");
        return;
    }
    // SAFETY: see above
    unsafe { libc::munlockall() };
    warn!(
        "Not permitted to lock memory; audio may drop out when the system runs low on memory. Grant CAP_IPC_LOCK or set the memlock limit to unlimited."
    );
}

/// Raise the soft limit of locked memory to the hard limit. Returns the limit, `RLIM_INFINITY` if there is
/// none.
fn raise_memlock_limit() -> libc::rlim_t {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid rlimit that lives for the duration of the calls
    unsafe {
        if libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut limit) != 0 {
            return 0;
        }
        let raised = libc::rlimit {
            rlim_cur: limit.rlim_max,
            ..limit
        };
        if libc::setrlimit(libc::RLIMIT_MEMLOCK, &raised) == 0 {
            raised.rlim_cur
        } else {
            limit.rlim_cur
        }
    }
}

/// Whether memory can still be allocated beyond the limit of locked memory while all memory is being locked.
/// Tried out rather than derived from the process' capabilities, which have no effect on the limit in a user
/// namespace, e.g. in a container.
fn may_allocate_beyond(limit: libc::rlim_t) -> bool {
    if limit == libc::RLIM_INFINITY {
        return true;
    }
    let Some(size) = usize::try_from(limit)
        .ok()
        .and_then(|limit| limit.checked_add(1))
    else {
        return false;
    };
    // SAFETY: maps new, inaccessible memory, which nothing refers to, and unmaps it again
    unsafe {
        let probe = libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        );
        if probe == libc::MAP_FAILED {
            return false;
        }
        libc::munmap(probe, size);
    }
    true
}

/// Sleep for `duration`, counted from `now`, the `CLOCK_MONOTONIC` time at which the duration was
/// calculated (see [`crate::time::Time::system_time`]).
pub fn sleep_precise(duration: Duration, now: SystemTimestamp) {
    let target_ns =
        now.seconds as i64 * 1_000_000_000 + now.nanos as i64 + duration.as_nanos() as i64;

    let target = libc::timespec {
        tv_sec: (target_ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (target_ns % 1_000_000_000),
    };

    unsafe {
        libc::clock_nanosleep(
            libc::CLOCK_MONOTONIC,
            libc::TIMER_ABSTIME,
            &target,
            std::ptr::null_mut(),
        );
    }
}

/// Limits how often a message is logged that may be due for every packet. Unlike [`RepeatedErrorLog`] this
/// also works when the cause comes and goes from one packet to the next.
#[derive(Debug)]
pub struct LogLimiter {
    interval: Duration,
    last: Option<Instant>,
    suppressed: usize,
}

impl LogLimiter {
    /// Allow one message per `interval`.
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            last: None,
            suppressed: 0,
        }
    }

    /// Call when a message is due at `now`. If it may be logged, returns how many were suppressed since the
    /// last one that was.
    pub fn due(&mut self, now: Instant) -> Option<usize> {
        if self
            .last
            .is_some_and(|last| now.duration_since(last) < self.interval)
        {
            self.suppressed += 1;
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.suppressed))
    }
}

/// Logs a recurring error only when it first occurs and when it stops occurring, with the number of
/// occurrences in between. Used by loops that should keep running on errors without flooding the log.
#[derive(Debug, Default)]
pub struct RepeatedErrorLog {
    count: usize,
}

impl RepeatedErrorLog {
    /// Report an occurrence of the error.
    pub fn error(&mut self, context: &str, e: &dyn std::fmt::Display) {
        if self.count == 0 {
            tracing::error!("{context}: {e}");
        }
        self.count += 1;
    }

    /// Report that the operation succeeded.
    pub fn ok(&mut self, context: &str) {
        if self.count > 0 {
            info!("{context}: recovered after {} errors.", self.count);
            self.count = 0;
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn messages_are_logged_once_per_interval() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut limiter = LogLimiter::new(Duration::from_secs(1));
        assert_eq!(limiter.due(at(0)), Some(0));
        assert_eq!(limiter.due(at(1)), None);
        assert_eq!(limiter.due(at(999)), None);
        assert_eq!(limiter.due(at(1000)), Some(2));
        assert_eq!(limiter.due(at(1001)), None);
        assert_eq!(limiter.due(at(5000)), Some(1));
        assert_eq!(limiter.due(at(9000)), Some(0));
    }
}
