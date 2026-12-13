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

use aes67_rs::{
    error::ClockResult,
    formats::Frames,
    time::{Clock, MediaClock},
    utils::AverageCalculationBuffer,
};
use jack::{Client, ProcessScope};
use std::ffi::c_int;
#[cfg(debug_assertions)]
use tracing::{debug, info, warn};

const MAX_DRIFT_EXCEEDED_COUNT: u16 = 10;

/// JACK's frame time, extended from 32 to 64 bits.
///
/// JACK counts frames in a `u32`, which wraps around after 2^32 frames (about 24.9 hours at 48 kHz). The
/// extended time adds up the differences between consecutive cycles instead, so it keeps increasing across
/// the wraparound.
#[derive(Debug, Default)]
struct ExtendedFrameTime {
    /// The last frame time and its extended value
    last: Option<(u32, i64)>,
}

impl ExtendedFrameTime {
    fn extend(&mut self, frame_time: u32) -> i64 {
        let extended = match self.last {
            // consecutive cycles are far less than 2^31 frames apart, so the wrapping difference is exact
            Some((last, last_extended)) => {
                last_extended + frame_time.wrapping_sub(last) as i32 as i64
            }
            None => frame_time as i64,
        };
        self.last = Some((frame_time, extended));
        extended
    }
}

pub struct JackClock {
    ptp_clock: Clock,
    frame_time: ExtendedFrameTime,
    jack_clock_offset: Option<i64>,
    drift_buffer: AverageCalculationBuffer<i64>,
    drift_exceeded_counter: u16,
}

pub enum ClockOffset {
    Stable { offset: i64, compensation: i64 },
    Unstable,
}

pub enum ClockState {
    Stable {
        current_time: Frames,
        compensation: i64,
    },
    Unstable,
}

impl JackClock {
    pub fn new(ptp_clock: Clock) -> Self {
        JackClock {
            ptp_clock,
            frame_time: ExtendedFrameTime::default(),
            jack_clock_offset: None,
            drift_buffer: AverageCalculationBuffer::new([0i64; 100].into()),
            drift_exceeded_counter: 0,
        }
    }

    pub fn update_clock(
        &mut self,
        client: &Client,
        ps: &ProcessScope,
        max_drift: Frames,
        continuously_compensate_drift: bool,
    ) -> ClockResult<ClockState> {
        let drift_buf_len =
            (client.sample_rate() as usize / 48_000) * (10_000 / ps.n_frames() as usize);
        if self.drift_buffer.len() != drift_buf_len {
            #[cfg(debug_assertions)]
            info!("Updating drift buffer length to {drift_buf_len}");
            self.drift_buffer = AverageCalculationBuffer::new(vec![0i64; drift_buf_len].into());
        }

        let cycle_start = self.frame_time.extend(ps.last_frame_time());

        let state = match self.jack_clock_offset {
            Some(offset) => self.compensate_drift(
                offset,
                cycle_start,
                ps,
                max_drift,
                continuously_compensate_drift,
            )?,
            None => self.init_clock(cycle_start, ps)?,
        };

        Ok(match state {
            ClockOffset::Stable {
                offset,
                compensation,
            } => ClockState::Stable {
                current_time: (cycle_start + offset) as Frames,
                compensation,
            },
            ClockOffset::Unstable => ClockState::Unstable,
        })
    }

    fn init_clock(&mut self, cycle_start: i64, ps: &ProcessScope) -> ClockResult<ClockOffset> {
        let t1 = ps.frames_since_cycle_start();
        let ptp_time = self.ptp_clock.current_time()?.media_time as i64;
        let t3 = ps.frames_since_cycle_start();
        let jack_time = cycle_start + (t1 as i64 + t3 as i64) / 2;

        let diff = ptp_time - jack_time;

        self.jack_clock_offset = Some(diff);

        Ok(ClockOffset::Unstable)
    }

    fn compensate_drift(
        &mut self,
        offset: i64,
        cycle_start: i64,
        ps: &ProcessScope,
        max_drift: Frames,
        continuously_compensate_drift: bool,
    ) -> ClockResult<ClockOffset> {
        let t1 = ps.frames_since_cycle_start();
        let ptp_time = self.ptp_clock.current_time()?.media_time as i64;
        let t3 = ps.frames_since_cycle_start();
        let jack_time = cycle_start + (t1 as i64 + t3 as i64) / 2;

        let jack_ptpt_time = jack_time + offset;

        let diff = ptp_time - jack_time;
        let drift = ptp_time - jack_ptpt_time;

        let drift_abs = drift.unsigned_abs();

        // hard reset when drift exceeds JACK buffer size
        // this will cause an audible glitch
        if drift_abs > ps.n_frames() as u64 {
            #[cfg(debug_assertions)]
            warn!("JACK clock is off by {drift} frames, resetting JACK clock.");
            self.jack_clock_offset = Some(diff);
            self.drift_exceeded_counter = 0;
            return Ok(ClockOffset::Unstable);
        }

        if drift_abs > max_drift {
            self.drift_exceeded_counter += 1;

            #[cfg(debug_assertions)]
            warn!(
                "Max JACK clock drift exceeded: {}/{} ({}/{}).",
                drift_abs, max_drift, self.drift_exceeded_counter, MAX_DRIFT_EXCEEDED_COUNT
            );

            // soft reset when drift exceeds client's requested max drift
            // this may cause an audible glitch, depending on how the receiver
            // handles the resulting timestamp inconsitency
            if self.drift_exceeded_counter >= MAX_DRIFT_EXCEEDED_COUNT {
                #[cfg(debug_assertions)]
                warn!("JACK clock is off by {drift} frames, resetting JACK clock.");
                self.jack_clock_offset = Some(diff);
                self.drift_exceeded_counter = 0;
                return Ok(ClockOffset::Stable {
                    offset: diff,
                    compensation: 0,
                });
            }
        }

        let slew = if let Some(drift) = self.drift_buffer.update(drift) {
            let slew = if continuously_compensate_drift {
                drift.signum()
            } else {
                0
            };

            #[cfg(debug_assertions)]
            if drift != 0 {
                if drift > 0 {
                    debug!(
                        "JACK clock is {} frames BEHIND; slewing jack clock by {}",
                        drift, slew
                    );
                } else {
                    debug!(
                        "JACK clock is {} frames AHEAD; slewing jack clock by {}",
                        -drift, slew
                    );
                }
            }

            slew
        } else {
            0
        };

        let updated_offset = offset + slew;

        self.jack_clock_offset = Some(updated_offset);

        Ok(ClockOffset::Stable {
            offset: updated_offset,
            compensation: slew,
        })
    }
}

/// Defers cancellation of the current thread while it exists.
///
/// The JACK implementation may stop a client's process thread with `pthread_cancel` (PipeWire's JACK
/// library does so in `jack_deactivate`). If the cancellation takes effect while the thread is inside
/// one of our callbacks (e.g. in a sleep, or a write while logging), it unwinds the callback as a foreign
/// exception, which the `catch_unwind` around the callback catches and does not rethrow, and the process
/// aborts ("FATAL: exception not rethrown"). With cancellation disabled for the duration of the callback,
/// a pending cancellation takes effect once the callback has returned to the JACK library instead.
///
/// Changing the cancel state is not a system call, so this is cheap enough for the process callback.
pub struct NoCancellation {
    previous: c_int,
}

// not exposed by the libc crate on Linux; the values are the same for glibc and musl
const PTHREAD_CANCEL_DISABLE: c_int = 1;

unsafe extern "C" {
    fn pthread_setcancelstate(state: c_int, oldstate: *mut c_int) -> c_int;
}

impl NoCancellation {
    pub fn new() -> Self {
        let mut previous = PTHREAD_CANCEL_DISABLE;
        // SAFETY: only changes the calling thread's cancel state, both arguments are valid
        unsafe { pthread_setcancelstate(PTHREAD_CANCEL_DISABLE, &mut previous) };
        Self { previous }
    }
}

impl Drop for NoCancellation {
    fn drop(&mut self) {
        let mut ignored = 0;
        // SAFETY: see above
        unsafe { pthread_setcancelstate(self.previous, &mut ignored) };
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn frame_time_keeps_increasing_across_wraparound() {
        let mut time = ExtendedFrameTime::default();
        let start = u32::MAX - 1500;
        assert_eq!(time.extend(start), start as i64);
        assert_eq!(time.extend(start + 1024), start as i64 + 1024);
        // wraps around within the next cycle
        assert_eq!(time.extend(start.wrapping_add(2048)), start as i64 + 2048);
        assert_eq!(time.extend(start.wrapping_add(3072)), start as i64 + 3072);
    }

    #[test]
    fn frame_time_follows_every_wraparound() {
        let mut time = ExtendedFrameTime::default();
        let period = 1 << 20;
        let mut frame_time = 0u32;
        time.extend(frame_time);
        // three wraparounds
        for cycle in 1..=(3u64 << 32) / period {
            frame_time = frame_time.wrapping_add(period as u32);
            assert_eq!(time.extend(frame_time), (cycle * period) as i64);
        }
    }
}
