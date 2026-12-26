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

//! Test tool for the snd-aes67vsc kernel module, without any networking: creates the card, ticks
//! it from `CLOCK_MONOTONIC`, writes a sine into every capture channel and reports the level of
//! what applications play. Ticks are derived from the clock, never counted, as the VSC does it with
//! its media clock.

use aes67_rs_alsa_vsc::{
    aliases::{AliasCard, generate, write_atomically},
    kernel::{Card, CardConfig, Direction, StreamStatus},
};
use aes67_rs_vsc_management_agent::{
    groups::ChannelGroups, names::ChannelNames, routing::DeviceConfig,
};
use clap::Parser;
use std::{
    f64::consts::TAU,
    time::{Duration, Instant},
};

#[derive(Parser, Debug)]
#[command(about = "Creates an snd-aes67vsc card and drives it from CLOCK_MONOTONIC")]
struct Args {
    /// ALSA card id
    #[arg(long, default_value = "AES67")]
    id: String,
    #[arg(long, default_value_t = 48000)]
    rate: u32,
    /// Capture channels (network to applications)
    #[arg(long, default_value_t = 64)]
    capture: u32,
    /// Playback channels (applications to network)
    #[arg(long, default_value_t = 64)]
    playback: u32,
    /// Frames per tick
    #[arg(long, default_value_t = 48)]
    tick: u32,
    /// Frames per ring
    #[arg(long, default_value_t = 6144)]
    ring: u32,
    /// Frames the card reports as playback delay beyond the buffer
    #[arg(long, default_value_t = 0)]
    playback_delay: u32,
    /// Frequency of the sine written to capture channel 1; channel n gets n times this
    #[arg(long, default_value_t = 1000.0)]
    freq: f64,
    /// Stop after this many seconds; runs until killed if 0
    #[arg(long, default_value_t = 0)]
    seconds: u64,
    /// Run with SCHED_FIFO at this priority, if permitted
    #[arg(long, default_value_t = 70)]
    priority: i32,
    /// Keep the CPUs out of deep sleep states (holds /dev/cpu_dma_latency at 0)
    #[arg(long)]
    dma_latency: bool,
    /// Write ALSA devices for stereo pairs of the card's channels to this file
    #[arg(long)]
    aliases: Option<std::path::PathBuf>,
}

/// Keeps the CPUs from entering sleep states with a wakeup latency above 0 µs while it is open.
fn hold_cpu_dma_latency() -> std::io::Result<std::fs::File> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/cpu_dma_latency")?;
    file.write_all(&0i32.to_ne_bytes())?;
    Ok(file)
}

fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: writes into ts
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

fn sleep_until_ns(ns: u64) {
    let ts = libc::timespec {
        tv_sec: (ns / 1_000_000_000) as libc::time_t,
        tv_nsec: (ns % 1_000_000_000) as libc::c_long,
    };
    // SAFETY: reads ts; EINTR only wakes us early, which the loop tolerates
    unsafe {
        libc::clock_nanosleep(
            libc::CLOCK_MONOTONIC,
            libc::TIMER_ABSTIME,
            &ts,
            std::ptr::null_mut(),
        )
    };
}

fn set_realtime(priority: i32) -> bool {
    let param = libc::sched_param {
        sched_priority: priority,
    };
    // SAFETY: sets the scheduling policy of this thread
    unsafe { libc::sched_setscheduler(0, libc::SCHED_FIFO, &param) == 0 }
}

/// The media clock of this test: frames of CLOCK_MONOTONIC.
struct Clock {
    rate: u64,
}

impl Clock {
    fn frame_at(&self, ns: u64) -> u64 {
        (ns as u128 * self.rate as u128 / 1_000_000_000) as u64
    }

    fn ns_of(&self, frame: u64) -> u64 {
        (frame as u128 * 1_000_000_000 / self.rate as u128) as u64
    }
}

#[derive(Default)]
struct Report {
    ticks: u64,
    max_late_ns: u64,
    skipped_frames: u64,
    peak: Vec<i32>,
}

fn main() {
    let args = Args::parse();
    let card = match Card::create(&CardConfig {
        id: args.id.clone(),
        name: "AES67 VSC test".to_owned(),
        sample_rate: args.rate,
        capture_channels: args.capture,
        playback_channels: args.playback,
        tick_frames: args.tick,
        ring_frames: args.ring,
        playback_delay_frames: args.playback_delay,
    }) {
        Ok(card) => card,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    println!(
        "card hw:{} ({}): {} Hz, {} capture / {} playback channels, tick {} frames, ring {} frames",
        card.index(),
        card.id(),
        args.rate,
        args.capture,
        args.playback,
        args.tick,
        args.ring
    );
    if let Some(path) = &args.aliases {
        let groups = ChannelGroups::stereo_pairs(DeviceConfig {
            inputs: args.capture as usize,
            outputs: args.playback as usize,
        });
        let alias_card = AliasCard {
            id: card.id(),
            index: card.index(),
            sample_rate: args.rate,
            capture_channels: args.capture as usize,
            playback_channels: args.playback as usize,
            tick_frames: args.tick,
            ring_frames: args.ring,
        };
        if let Err(e) = write_atomically(
            path,
            &generate(&alias_card, &groups, &ChannelNames::default()),
        ) {
            eprintln!("could not write {}: {e}", path.display());
            std::process::exit(1);
        }
        println!("aliases written to {}", path.display());
    }
    if !set_realtime(args.priority) {
        println!("running without SCHED_FIFO");
    }
    let _dma_latency = if args.dma_latency {
        match hold_cpu_dma_latency() {
            Ok(file) => {
                println!("holding /dev/cpu_dma_latency at 0");
                Some(file)
            }
            Err(e) => {
                println!("could not hold /dev/cpu_dma_latency: {e}");
                None
            }
        }
    } else {
        None
    };

    let clock = Clock {
        rate: args.rate as u64,
    };
    let tick = args.tick as u64;
    let ring = args.ring as u64;
    let capture_channels = card.channels(Direction::Capture);
    let playback_channels = card.channels(Direction::Playback);
    let mut capture = vec![0i32; tick as usize * capture_channels];
    let mut playback = vec![0i32; tick as usize * playback_channels];

    let started = Instant::now();
    let mut next_report = started + Duration::from_secs(1);
    let mut report = Report {
        peak: vec![0; playback_channels],
        ..Default::default()
    };
    let mut last_status = [None::<StreamStatus>; 2];
    let mut processed = clock.frame_at(monotonic_ns()) / tick * tick;

    loop {
        let deadline = clock.ns_of(processed + tick);
        sleep_until_ns(deadline);
        let now = monotonic_ns();
        // the frame this tick covers, from the clock: late wakeups never add or drop samples
        let frame = clock.frame_at(now) / tick * tick;
        if frame <= processed {
            continue;
        }
        report.max_late_ns = report.max_late_ns.max(now.saturating_sub(deadline));

        let status = [
            card.status(Direction::Playback),
            card.status(Direction::Capture),
        ];
        // more than a ring behind: the frames in between are lost anyway
        let first = processed.max(frame.saturating_sub(ring));
        report.skipped_frames += first - processed;

        let mut chunk = first;
        while chunk < frame {
            let capture_status = status[Direction::Capture as usize];
            if capture_status.running() && chunk >= capture_status.start_frame {
                for (i, sample) in capture.chunks_mut(capture_channels).enumerate() {
                    let t = (chunk + i as u64) as f64 / args.rate as f64;
                    for (ch, s) in sample.iter_mut().enumerate() {
                        let x = 0.5 * (TAU * args.freq * (ch + 1) as f64 * t).sin();
                        *s = (x * i32::MAX as f64) as i32;
                    }
                }
                card.write_capture(
                    card.ring_position(capture_status.start_frame, chunk),
                    &capture,
                );
            }
            let playback_status = status[Direction::Playback as usize];
            if playback_status.running() && chunk >= playback_status.start_frame {
                card.read_playback(
                    card.ring_position(playback_status.start_frame, chunk),
                    &mut playback,
                );
                for sample in playback.chunks(playback_channels) {
                    for (peak, s) in report.peak.iter_mut().zip(sample) {
                        *peak = (*peak).max(s.saturating_abs());
                    }
                }
            }
            chunk += tick;
        }

        if let Err(e) = card.tick(frame, clock.ns_of(frame), [status[0].seq, status[1].seq]) {
            eprintln!("tick failed: {e}");
            std::process::exit(1);
        }
        processed = frame;
        report.ticks += 1;

        for (dir, name) in [(0, "playback"), (1, "capture")] {
            let s = status[dir];
            let changed = last_status[dir]
                .map(|l| (l.state, l.start_frame, l.xruns) != (s.state, s.start_frame, s.xruns))
                .unwrap_or(true);
            if changed {
                println!(
                    "{name}: {:?}, start frame {}, period {} / buffer {} frames, {} opens, {} xruns",
                    s.state, s.start_frame, s.period_frames, s.buffer_frames, s.opens, s.xruns
                );
                last_status[dir] = Some(s);
            }
        }

        let wall = Instant::now();
        if wall >= next_report {
            let peak = report.peak.iter().copied().max().unwrap_or(0) as f64 / i32::MAX as f64;
            let active = report
                .peak
                .iter()
                .enumerate()
                .filter(|(_, p)| **p > 0)
                .map(|(i, _)| (i + 1).to_string())
                .collect::<Vec<_>>();
            println!(
                "{} ticks, max late {} µs, {} frames skipped, playback peak {:.3} on channels [{}]",
                report.ticks,
                report.max_late_ns / 1000,
                report.skipped_frames,
                peak,
                active.join(",")
            );
            report = Report {
                peak: vec![0; playback_channels],
                ..Default::default()
            };
            next_report += Duration::from_secs(1);
            if args.seconds > 0 && wall.duration_since(started).as_secs() >= args.seconds {
                break;
            }
        }
    }
    // dropping the card disconnects it
}
