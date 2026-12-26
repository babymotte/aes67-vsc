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
//! at media time `f`, and frame `f` of the playback ring is sent with media time `f` plus the send
//! delay (see [`Timing::send_delay_frames`]), so the card runs exactly on PTP time and needs no
//! drift compensation.

use crate::{
    aliases::{AliasCard, LINK, generate, linked, without_card, write_atomically},
    channel_names::{Interruptible, NamesFile},
    config::{AlsaOptions, SEND_DELAY_TICKS, TICK_MICROS, Timing},
    kernel::{Card, CardConfig, Direction, StreamState, StreamStatus},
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
use aes67_rs_vsc_management_agent::{
    device::{DeviceInfo, DeviceMonitor, DeviceStream, DeviceTiming},
    groups::ChannelGroups,
    names::ChannelNames,
    routing::DeviceConfig,
};
use miette::{IntoDiagnostic, miette};
use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{select, sync::oneshot, time::interval};
use tosub::Subsystem;
use tracing::{debug, info, warn};

const NANOS_PER_SEC: i128 = 1_000_000_000;
/// Full scale of the card's 32 bit samples.
const FULL_SCALE: f32 = 2_147_483_648.0;
/// How often the device's state is published.
const REPORT_INTERVAL: Duration = Duration::from_secs(1);
const DIRECTIONS: [(Direction, &str); 2] = [
    (Direction::Playback, "playback"),
    (Direction::Capture, "capture"),
];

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
        monitor: DeviceMonitor,
    ) -> miette::Result<Subsystem> {
        let sample_rate = clock.sample_rate();
        let timing = Timing::from_settings(
            monitor.setting(TICK_MICROS).await,
            monitor.setting(SEND_DELAY_TICKS).await,
        );
        let tick_frames = timing.tick_frames(sample_rate);
        // WirePlumber reads the names as soon as the card appears
        let mut names_file = NamesFile::create(device, &monitor.channel_names().borrow());
        let card = Card::create(&CardConfig {
            id: self.options.card_id.clone(),
            name: self.options.card_name.clone(),
            sample_rate,
            capture_channels: device.inputs as u32,
            playback_channels: device.outputs as u32,
            tick_frames,
            ring_frames: self.options.ring_frames(tick_frames, sample_rate),
            playback_delay_frames: timing.send_delay_frames(sample_rate),
        })
        .into_diagnostic()?;
        info!(
            "ALSA card hw:{} ('{}') created: {} Hz, {} inputs, {} outputs, tick {} µs ({} frames), buffer {} frames, send delay {} ticks ({} frames)",
            card.index(),
            card.id(),
            sample_rate,
            device.inputs,
            device.outputs,
            timing.tick_micros,
            card.tick_frames(),
            card.ring_frames(),
            timing.send_delay_ticks,
            card.playback_delay_frames()
        );

        monitor
            .info(&DeviceInfo {
                backend: "ALSA".to_owned(),
                name: format!("hw:{} ({})", card.index(), card.id()),
                inputs: device.inputs,
                outputs: device.outputs,
                sample_rate,
                cycle_frames: Some(card.tick_frames()),
            })
            .await;

        let aliases = self.options.alias_file.clone().map(|path| Aliases {
            path,
            card: AliasCard {
                id: card.id(),
                index: card.index(),
                sample_rate,
                capture_channels: card.channels(Direction::Capture),
                playback_channels: card.channels(Direction::Playback),
                tick_frames: card.tick_frames(),
                ring_frames: card.ring_frames(),
            },
        });

        let stop = Arc::new(AtomicBool::new(false));
        let report = Arc::new(Mutex::new(Report::default()));
        let (done_tx, done_rx) = oneshot::channel();
        let ticker = Ticker::new(card, clock, engine, stop.clone(), report.clone());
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
            .spawn("alsa_device", move |s| async move {
                let mut groups = monitor.groups();
                let mut names = monitor.channel_names();
                let mut apply_names = monitor.apply_channel_names();
                let mut publisher = Publisher::new(monitor.clone(), report, sample_rate);
                let mut names_outdated = false;
                let mut report_interval = interval(REPORT_INTERVAL);
                if let Some(aliases) = &aliases {
                    aliases.write(&groups.borrow_and_update(), &names.borrow_and_update());
                }
                loop {
                    let mut apply = false;
                    select! {
                        _ = report_interval.tick() => publisher.publish().await,
                        Ok(()) = apply_names.changed() => apply = true,
                        Ok(()) = groups.changed() => if let Some(aliases) = &aliases {
                            aliases.write(&groups.borrow_and_update(), &names.borrow());
                        },
                        Ok(()) = names.changed() => if let Some(aliases) = &aliases {
                            aliases.write(&groups.borrow(), &names.borrow_and_update());
                        },
                        _ = s.shutdown_requested() => break,
                    }
                    if let Some(file) = &mut names_file {
                        // interrupting a direction that no application has open does no harm
                        let interruptible = Interruptible {
                            inputs: apply || publisher.is_closed(Direction::Capture),
                            outputs: apply || publisher.is_closed(Direction::Playback),
                        };
                        let outdated = file.update(&names.borrow(), interruptible);
                        if outdated != names_outdated {
                            names_outdated = outdated;
                            monitor.channel_names_outdated(outdated).await;
                        }
                    }
                }
                if let Some(aliases) = &aliases {
                    aliases.remove();
                }
                stop.store(true, Ordering::Release);
                done_rx.await.ok();
                drop(names_file);
                info!("ALSA card removed.");
                Ok::<(), miette::Error>(())
            })
            .ok_or_else(|| miette!("the virtual sound card is shutting down"))
    }
}

/// The alias file of the card's channel groups.
struct Aliases {
    path: PathBuf,
    card: AliasCard,
}

impl Aliases {
    fn write(&self, groups: &ChannelGroups, names: &ChannelNames) {
        match write_atomically(&self.path, &generate(&self.card, groups, names)) {
            Ok(()) => {
                info!(
                    "ALSA devices of {} input and {} output channel groups written to {}.",
                    groups.inputs.len(),
                    groups.outputs.len(),
                    self.path.display()
                );
                if !linked(&self.path) {
                    info!(
                        "To offer them to applications: sudo ln -s {} {LINK}",
                        self.path.display()
                    );
                }
            }
            Err(e) => warn!(
                "Could not write the ALSA devices of the channel groups to {}: {e}",
                self.path.display()
            ),
        }
    }

    /// The aliases cannot open the card while it is gone, so they go with it. The file stays, for the
    /// link to it.
    fn remove(&self) {
        if let Err(e) = write_atomically(&self.path, &without_card()) {
            warn!("Could not update {}: {e}", self.path.display());
        }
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

/// What the tick thread hands to the publisher. The tick thread only ever tries to lock it, so it
/// never waits for the publisher.
#[derive(Default)]
struct Report {
    status: [Option<StreamStatus>; 2],
    /// ticks that woke up more than a tick late, so that they processed several, since the start
    late_ticks: u64,
    /// the latest wake-up since the publisher last looked
    max_late_frames: Frames,
}

/// Publishes the reports of the tick thread.
struct Publisher {
    monitor: DeviceMonitor,
    report: Arc<Mutex<Report>>,
    streams: [Option<DeviceStream>; 2],
    timing: DeviceTiming,
    late_frames_to_micros: f64,
    /// by direction
    closed: [bool; 2],
}

impl Publisher {
    fn new(monitor: DeviceMonitor, report: Arc<Mutex<Report>>, sample_rate: u32) -> Self {
        Self {
            monitor,
            report,
            streams: [None, None],
            timing: DeviceTiming::default(),
            late_frames_to_micros: 1_000_000.0 / sample_rate as f64,
            closed: [false; 2],
        }
    }

    /// Whether no application had the direction open at the last report.
    fn is_closed(&self, direction: Direction) -> bool {
        self.closed[direction as usize]
    }

    async fn publish(&mut self) {
        let (status, late_ticks, max_late_frames) = {
            let Ok(mut report) = self.report.lock() else {
                return;
            };
            (
                report.status,
                report.late_ticks,
                std::mem::take(&mut report.max_late_frames),
            )
        };

        for (i, (direction, name)) in DIRECTIONS.iter().enumerate() {
            let Some(status) = status[*direction as usize] else {
                continue;
            };
            self.closed[*direction as usize] = matches!(status.state, StreamState::Closed);
            let previous = &mut self.streams[i];
            let mut stream = previous.clone().unwrap_or_default();
            stream.state = status.state.name().to_owned();
            stream.period_frames = status.period_frames;
            stream.buffer_frames = status.buffer_frames;
            stream.opens = status.opens as u64;
            stream.xruns.update(status.xruns as u64);
            if previous.as_ref() != Some(&stream) {
                if stream.xruns.count > previous.as_ref().map_or(0, |p| p.xruns.count) {
                    warn!("ALSA {name} stream: xrun ({} so far)", stream.xruns.count);
                }
                self.monitor.stream(name, &stream).await;
                *previous = Some(stream);
            }
        }

        if late_ticks > self.timing.late_cycles.count {
            debug!("{} ALSA ticks more than a tick late so far", late_ticks);
        }
        self.timing.late_cycles.update(late_ticks);
        self.timing.max_late_micros =
            (max_late_frames as f64 * self.late_frames_to_micros).round() as u64;
        self.monitor.timing(&self.timing).await;
    }
}

struct Ticker {
    card: Card,
    clock: Clock,
    engine: EngineRt,
    stop: Arc<AtomicBool>,
    tick: Frames,
    ring: Frames,
    /// how far ahead of its media time a playback frame is stamped
    send_delay: Frames,
    sample_rate: i128,
    inputs: Channels,
    outputs: Channels,
    /// the frame of the last tick
    processed: Option<Frames>,
    clock_errors: RepeatedErrorLog,
    report: Arc<Mutex<Report>>,
    late_ticks: u64,
    max_late_frames: Frames,
    next_report: Instant,
}

impl Ticker {
    fn new(
        card: Card,
        clock: Clock,
        engine: EngineRt,
        stop: Arc<AtomicBool>,
        report: Arc<Mutex<Report>>,
    ) -> Self {
        let tick = card.tick_frames() as usize;
        Self {
            inputs: Channels::new(card.channels(Direction::Capture), tick),
            outputs: Channels::new(card.channels(Direction::Playback), tick),
            tick: tick as Frames,
            ring: card.ring_frames() as Frames,
            send_delay: card.playback_delay_frames() as Frames,
            sample_rate: card.sample_rate() as i128,
            card,
            clock,
            engine,
            stop,
            processed: None,
            clock_errors: RepeatedErrorLog::default(),
            report,
            late_ticks: 0,
            max_late_frames: 0,
            next_report: Instant::now(),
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
                    self.tick_card(&now, frame, [status[0].seq, status[1].seq]);
                    self.count(&now, processed, frame, status);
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
        // processed up to a tick (plus however late this tick is) after its media time; stamped
        // ahead, the senders send it on time
        self.engine
            .playback(chunk + self.send_delay, frames, 0, &self.outputs);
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

    /// Counts how late the tick woke up, and hands the counts and the streams' status to the
    /// publisher from time to time.
    fn count(&mut self, now: &Time, processed: Frames, frame: Frames, status: [StreamStatus; 2]) {
        if frame - processed > self.tick {
            self.late_ticks += 1;
        }
        let late = now.media_time.saturating_sub(processed + self.tick);
        self.max_late_frames = self.max_late_frames.max(late);

        let wall = Instant::now();
        if wall < self.next_report {
            return;
        }
        // never waits: if the publisher holds the lock, the next tick tries again
        if let Ok(mut report) = self.report.try_lock() {
            report.status = status.map(Some);
            report.late_ticks = self.late_ticks;
            report.max_late_frames = report.max_late_frames.max(self.max_late_frames);
            self.max_late_frames = 0;
            self.next_report = wall + REPORT_INTERVAL / 4;
        }
    }
}
