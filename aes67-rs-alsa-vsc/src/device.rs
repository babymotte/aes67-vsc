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

//! The virtual sound card's device as an ALSA card of the snd-aes67vsc kernel module.
//!
//! The card has no clock of its own: a real-time thread wakes up once per tick of the media clock,
//! moves the frames since the last tick between the streams and the card's rings, and tells the
//! kernel how far the card has got. Media frame `f` of the capture ring holds what receivers play out
//! at media time `f`, and frame `f` of the playback ring is sent with media time `f`, so the card runs
//! exactly on PTP time and needs no drift compensation.

use crate::{
    config::AlsaOptions,
    kernel::{Card, CardConfig, Direction, StreamStatus},
};
use aes67_rs::{
    formats::Frames,
    time::{Clock, MediaClock, Time},
    utils::{RepeatedErrorLog, set_realtime_priority, sleep_precise},
};
use aes67_rs_vsc_io::{
    engine::{DeviceInputs, DeviceOutputs, EngineRt},
    handler::Backend,
};
use aes67_rs_vsc_management_agent::routing::DeviceConfig;
use miette::{IntoDiagnostic, miette};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use tosub::Subsystem;
use tracing::{debug, info, warn};

const NANOS_PER_SEC: i128 = 1_000_000_000;
/// Full scale of the card's 32 bit samples.
const FULL_SCALE: f32 = 2_147_483_648.0;
/// How often the tick statistics are logged (at debug level).
const STATS_INTERVAL: Duration = Duration::from_secs(10);

/// Opens the virtual sound card's device as an ALSA card.
pub struct AlsaBackend {
    options: AlsaOptions,
}

impl AlsaBackend {
    pub fn new(options: AlsaOptions) -> Self {
        Self { options }
    }
}

impl Backend for AlsaBackend {
    async fn start(
        &self,
        _app_id: String,
        subsys: &Subsystem,
        device: DeviceConfig,
        clock: Clock,
        engine: EngineRt,
    ) -> miette::Result<Subsystem> {
        let sample_rate = clock.sample_rate();
        let card = Card::create(&CardConfig {
            id: self.options.card_id.clone(),
            name: self.options.card_name.clone(),
            sample_rate,
            capture_channels: device.inputs as u32,
            playback_channels: device.outputs as u32,
            tick_frames: self.options.tick_frames(sample_rate),
            ring_frames: self.options.ring_frames(sample_rate),
        })
        .into_diagnostic()?;
        info!(
            "ALSA card hw:{} ('{}') created: {} Hz, {} inputs, {} outputs, tick {} frames, buffer {} frames",
            card.index(),
            self.options.card_id,
            sample_rate,
            device.inputs,
            device.outputs,
            card.tick_frames(),
            card.ring_frames()
        );

        let stop = Arc::new(AtomicBool::new(false));
        let (done_tx, done_rx) = oneshot::channel();
        let ticker = Ticker::new(card, clock, engine, stop.clone());
        std::thread::Builder::new()
            .name("alsa-tick".to_owned())
            .spawn(move || {
                set_realtime_priority();
                ticker.run();
                // the card is disconnected when the ticker, which owns it, is dropped
                done_tx.send(()).ok();
            })
            .into_diagnostic()?;

        subsys
            .spawn("alsa_device", |s| async move {
                s.shutdown_requested().await;
                stop.store(true, Ordering::Release);
                done_rx.await.ok();
                info!("ALSA card removed.");
                Ok::<(), miette::Error>(())
            })
            .ok_or_else(|| miette!("the virtual sound card is shutting down"))
    }
}

/// Per-channel buffers of one tick between the engine and the card's interleaved rings.
struct Channels {
    channels: Vec<Vec<f32>>,
    interleaved: Vec<i32>,
}

impl Channels {
    fn new(channels: usize, frames: usize) -> Self {
        Self {
            channels: (0..channels).map(|_| vec![0.0; frames]).collect(),
            interleaved: vec![0; channels * frames],
        }
    }

    fn interleave(&mut self) {
        let count = self.channels.len();
        for (c, channel) in self.channels.iter().enumerate() {
            for (f, sample) in channel.iter().enumerate() {
                // saturates at full scale
                self.interleaved[f * count + c] = (sample * FULL_SCALE) as i32;
            }
        }
    }

    fn deinterleave(&mut self) {
        let count = self.channels.len();
        for (c, channel) in self.channels.iter_mut().enumerate() {
            for (f, sample) in channel.iter_mut().enumerate() {
                *sample = self.interleaved[f * count + c] as f32 / FULL_SCALE;
            }
        }
    }

    fn silence(&mut self) {
        for channel in &mut self.channels {
            channel.fill(0.0);
        }
    }
}

impl DeviceInputs for Channels {
    fn input(&mut self, index: usize) -> Option<&mut [f32]> {
        self.channels.get_mut(index).map(Vec::as_mut_slice)
    }
}

impl DeviceOutputs for Channels {
    fn output(&self, index: usize) -> Option<&[f32]> {
        self.channels.get(index).map(Vec::as_slice)
    }
}

/// How punctual the ticks were since the last report.
#[derive(Default)]
struct TickStats {
    ticks: u64,
    /// ticks that woke up more than a tick late, so that they processed several
    late: u64,
    max_late_frames: Frames,
}

struct Ticker {
    card: Card,
    clock: Clock,
    engine: EngineRt,
    stop: Arc<AtomicBool>,
    tick: Frames,
    ring: Frames,
    sample_rate: i128,
    inputs: Channels,
    outputs: Channels,
    /// the frame of the last tick
    processed: Option<Frames>,
    clock_errors: RepeatedErrorLog,
    stats: TickStats,
    next_stats: Instant,
}

impl Ticker {
    fn new(card: Card, clock: Clock, engine: EngineRt, stop: Arc<AtomicBool>) -> Self {
        let tick = card.tick_frames() as usize;
        Self {
            inputs: Channels::new(card.channels(Direction::Capture), tick),
            outputs: Channels::new(card.channels(Direction::Playback), tick),
            tick: tick as Frames,
            ring: card.ring_frames() as Frames,
            sample_rate: card.sample_rate() as i128,
            card,
            clock,
            engine,
            stop,
            processed: None,
            clock_errors: RepeatedErrorLog::default(),
            stats: TickStats::default(),
            next_stats: Instant::now() + STATS_INTERVAL,
        }
    }

    fn run(mut self) {
        while !self.stop.load(Ordering::Acquire) {
            self.engine.update();

            let now = match self.clock.current_time() {
                Ok(now) => {
                    self.clock_errors.ok("Reading the media clock");
                    now
                }
                Err(e) => {
                    // without a clock the card stands still; applications see an xrun once it
                    // moves again
                    self.clock_errors
                        .error("Could not read the media clock", &e);
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                }
            };

            // the tick's frame follows from the clock, it is never counted: waking up late only
            // makes a tick process more frames
            let frame = now.media_time / self.tick * self.tick;
            match self.processed {
                Some(processed) if frame <= processed && processed - frame <= self.ring / 2 => {
                    // early, or the clock stepped back a little: wait for the next tick
                    self.sleep_until(&now, processed + self.tick);
                    continue;
                }
                Some(processed) if frame <= processed || frame - processed > self.ring => {
                    // the clock stepped, or this thread stalled for longer than a ring: the card
                    // stops running streams (xrun) and the ticks start over from here
                    warn!(
                        "The media clock jumped by {} frames; restarting the card's streams.",
                        frame as i128 - processed as i128
                    );
                    self.tick_card(&now, frame, [u32::MAX; 2]);
                }
                Some(processed) => {
                    let status = [
                        self.card.status(Direction::Playback),
                        self.card.status(Direction::Capture),
                    ];
                    let mut chunk = processed;
                    while chunk < frame {
                        self.process(chunk, &status);
                        chunk += self.tick;
                    }
                    self.count(frame - processed);
                    self.tick_card(&now, frame, [status[0].seq, status[1].seq]);
                }
                None => self.tick_card(&now, frame, [u32::MAX; 2]),
            }
            self.processed = Some(frame);
            self.sleep_until(&now, frame + self.tick);
        }
    }

    /// Moves the frames `[chunk, chunk + tick)` between the streams and the rings.
    fn process(&mut self, chunk: Frames, status: &[StreamStatus; 2]) {
        let frames = self.tick as usize;

        // receivers are read even while no application records, to keep their state up to date
        self.engine.capture(chunk, frames, &mut self.inputs);
        let capture = status[Direction::Capture as usize];
        if capture.running() && chunk >= capture.start_frame {
            self.inputs.interleave();
            self.card.write_capture(
                self.card.ring_position(capture.start_frame, chunk),
                &self.inputs.interleaved,
            );
        }

        // senders get silence while no application plays
        let playback = status[Direction::Playback as usize];
        if playback.running() && chunk >= playback.start_frame {
            self.card.read_playback(
                self.card.ring_position(playback.start_frame, chunk),
                &mut self.outputs.interleaved,
            );
            self.outputs.deinterleave();
        } else {
            self.outputs.silence();
        }
        self.engine.playback(chunk, frames, 0, &self.outputs);
    }

    fn tick_card(&mut self, now: &Time, frame: Frames, seq: [u32; 2]) {
        let monotonic_ns = self.monotonic_ns(now, frame).max(0) as u64;
        if let Err(e) = self.card.tick(frame, monotonic_ns, seq) {
            warn!("Could not advance the ALSA card: {e}");
        }
    }

    /// The `CLOCK_MONOTONIC` time of media frame `frame`, from the clock reading `now`.
    fn monotonic_ns(&self, now: &Time, frame: Frames) -> i128 {
        let now_ns =
            now.system_time.seconds as i128 * NANOS_PER_SEC + now.system_time.nanos as i128;
        now_ns + (frame as i128 - now.media_time as i128) * NANOS_PER_SEC / self.sample_rate
    }

    fn sleep_until(&self, now: &Time, frame: Frames) {
        let ahead_ns = (frame as i128 - now.media_time as i128) * NANOS_PER_SEC / self.sample_rate;
        if ahead_ns > 0 {
            sleep_precise(Duration::from_nanos(ahead_ns as u64), now.system_time);
        }
    }

    fn count(&mut self, frames: Frames) {
        self.stats.ticks += 1;
        let late = frames.saturating_sub(self.tick);
        if late > 0 {
            self.stats.late += 1;
        }
        self.stats.max_late_frames = self.stats.max_late_frames.max(late);

        let now = Instant::now();
        if now >= self.next_stats {
            let stats = std::mem::take(&mut self.stats);
            debug!(
                "{} ticks, {} of them more than a tick late, at most by {} frames",
                stats.ticks, stats.late, stats.max_late_frames
            );
            self.next_stats = now + STATS_INTERVAL;
        }
    }
}
