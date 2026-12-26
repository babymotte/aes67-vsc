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

//! The virtual sound card's device as one JACK client: its inputs (audio from the network) are the
//! client's `capture_*` output ports, its outputs (audio to the network) the `playback_*` input ports,
//! named like the ports of JACK's own `system` client. Patched ports are
//! named after the stream channels instead, see [`crate::port_names`].

use crate::{
    common::{ClockState, JackClock, NoCancellation},
    port_names::PortNames,
    session_manager::{GraphObserver, SessionManagerNotificationHandler, start_session_manager},
};
use aes67_rs::{formats::Frames, time::Clock};
use aes67_rs_vsc_io::{
    engine::{DeviceInputs, DeviceOutputs, EngineRt},
    handler::Backend,
};
use aes67_rs_vsc_management_agent::{
    device::{DeviceInfo, DeviceMonitor},
    names::ChannelNames,
    routing::DeviceConfig,
};
use jack::{
    AudioIn, AudioOut, Client, ClientOptions, Control, LatencyType, Port, ProcessScope,
    contrib::ClosureProcessHandler,
};
use miette::{IntoDiagnostic, miette};
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};
use tokio::sync::{mpsc, watch};
use tosub::Subsystem;
#[cfg(debug_assertions)]
use tracing::error;
use tracing::info;

/// Opens the virtual sound card's device as a JACK client.
pub struct JackBackend;

impl Backend for JackBackend {
    async fn start(
        &self,
        app_id: String,
        subsys: &Subsystem,
        device: DeviceConfig,
        clock: Clock,
        engine: EngineRt,
        monitor: DeviceMonitor,
    ) -> miette::Result<Subsystem> {
        let (subsys, info) = start_device(
            app_id,
            subsys,
            device,
            clock,
            engine,
            monitor.channel_names(),
        )?;
        monitor.info(&info).await;
        Ok(subsys)
    }
}

struct State {
    capture: Vec<Port<AudioOut>>,
    playback: Vec<Port<AudioIn>>,
    /// The capture latency of each playback port: how long before the start of a cycle the oldest audio
    /// it is handed was captured. Kept up to date outside the real-time thread.
    capture_latency: Arc<[AtomicU32]>,
    engine: EngineRt,
    clock: JackClock,
    subsys: Subsystem,
    /// Whether reading the clock failed in the last cycle, so the error is logged only once.
    #[cfg(debug_assertions)]
    clock_error: bool,
}

fn start_device(
    app_id: String,
    subsys: &Subsystem,
    device: DeviceConfig,
    clock: Clock,
    engine: EngineRt,
    channel_names: watch::Receiver<ChannelNames>,
) -> miette::Result<(Subsystem, DeviceInfo)> {
    // the client is named after the application, so its ports, and the connections the session manager
    // persists for them, keep their names across restarts
    let (client, status) = Client::new(&app_id, ClientOptions::default()).into_diagnostic()?;
    info!(
        "JACK client '{}' created with status {status:?}",
        client.name()
    );

    let info = DeviceInfo {
        backend: "JACK".to_owned(),
        name: client.name().to_owned(),
        inputs: device.inputs,
        outputs: device.outputs,
        sample_rate: client.sample_rate(),
        // the JACK period may change at any time
        cycle_frames: None,
    };

    let port_names = PortNames::new(client.name(), device.inputs, device.outputs, channel_names);
    let capture = port_names
        .capture()
        .map(|name| client.register_port(name, AudioOut::default()))
        .collect::<Result<Vec<_>, _>>()
        .into_diagnostic()?;
    let playback = port_names
        .playback()
        .map(|name| client.register_port(name, AudioIn::default()))
        .collect::<Result<Vec<_>, _>>()
        .into_diagnostic()?;

    let capture_latency: Arc<[AtomicU32]> =
        (0..device.outputs).map(|_| AtomicU32::new(0)).collect();
    let observer = DeviceObserver {
        capture_latency: capture_latency.clone(),
        port_names,
    };

    let (tx, notifications) = mpsc::channel(1024);
    let notification_handler = SessionManagerNotificationHandler {
        client_id: client.name().to_owned(),
        tx,
    };
    let state = State {
        capture,
        playback,
        capture_latency,
        engine,
        clock: JackClock::new(clock),
        subsys: subsys.clone(),
        #[cfg(debug_assertions)]
        clock_error: false,
    };
    let process_handler = ClosureProcessHandler::with_state(state, process, buffer_change);

    let active_client = client
        .activate_async(notification_handler, process_handler)
        .into_diagnostic()?;

    start_session_manager(
        subsys,
        active_client,
        notifications,
        app_id,
        "device".to_owned(),
        Box::new(observer),
    )
    .map(|subsys| (subsys, info))
    .ok_or_else(|| miette!("the virtual sound card is shutting down"))
}

/// Keeps the capture latencies up to date with the JACK graph and the port names with the routing.
struct DeviceObserver {
    capture_latency: Arc<[AtomicU32]>,
    port_names: PortNames,
}

impl GraphObserver for DeviceObserver {
    fn observe(&mut self, client: &Client) {
        self.port_names.update(client);
        self.update_capture_latency(client);
    }

    fn stable_name(&self, port: &str) -> String {
        self.port_names.stable_name(port)
    }

    fn current_name(&self, port: &str) -> String {
        self.port_names.current_name(port)
    }
}

impl DeviceObserver {
    /// Keep each entry of `capture_latency` at the largest capture latency of the port with the same
    /// index.
    ///
    /// Audio that software clients write into the ports is computed in the cycle it is handed over in and
    /// has no capture latency; audio from a hardware input was captured during earlier cycles, which JACK
    /// reports as the capture latency of the ports it flows through.
    fn update_capture_latency(&self, client: &Client) {
        for (name, latency) in self.port_names.playback().zip(self.capture_latency.iter()) {
            let current = client
                .port_by_name(&self.port_names.full(name))
                .and_then(|port| port.get_latency_range(LatencyType::Capture).ok())
                .map(|(_, max)| max)
                .unwrap_or(0);
            let previous = latency.swap(current, Ordering::Relaxed);
            if previous != current {
                info!("Capture latency of '{name}' changed from {previous} to {current} frames.");
            }
        }
    }
}

fn buffer_change(_: &mut State, _client: &Client, _buffer_len: jack::Frames) -> Control {
    let _no_cancellation = NoCancellation::new();
    #[cfg(debug_assertions)]
    {
        use aes67_rs::time::MILLIS_PER_SEC_F;
        let buffer_ms = _buffer_len as f32 * MILLIS_PER_SEC_F / _client.sample_rate() as f32;
        info!("JACK buffer size changed to {_buffer_len} frames / {buffer_ms:.1} ms");
    }
    Control::Continue
}

fn process(state: &mut State, client: &Client, ps: &ProcessScope) -> Control {
    let _no_cancellation = NoCancellation::new();
    // check for shutdown early to avoid accessing resources during teardown
    if state.subsys.is_shut_down() {
        silence(state, ps);
        return Control::Quit;
    }

    state.engine.update();

    let frames = ps.n_frames() as usize;
    // the clock may drift by less than a packet before senders would have to skip or repeat a packet
    let max_drift = state
        .engine
        .min_packet_time_frames()
        .unwrap_or(frames as Frames);

    let (cycle_start, compensation) = match state.clock.update_clock(client, ps, max_drift, true) {
        Ok(ClockState::Stable {
            current_time,
            compensation,
        }) => {
            #[cfg(debug_assertions)]
            {
                state.clock_error = false;
            }
            (current_time, compensation)
        }
        Ok(ClockState::Unstable) => {
            silence(state, ps);
            return Control::Continue;
        }
        Err(_e) => {
            #[cfg(debug_assertions)]
            if !state.clock_error {
                state.clock_error = true;
                error!("Could not get current media time: {_e}");
            }
            silence(state, ps);
            return Control::Continue;
        }
    };

    // the period written in this cycle is played during the next one: its first frame is played one
    // period after this cycle started
    let playout_time = cycle_start + frames as Frames;
    state.engine.capture(
        playout_time,
        frames,
        &mut Capture {
            ports: &mut state.capture,
            ps,
        },
    );
    state.engine.playback(
        cycle_start,
        frames,
        compensation,
        &Playback {
            ports: &state.playback,
            capture_latency: &state.capture_latency,
            ps,
        },
    );

    Control::Continue
}

fn silence(state: &mut State, ps: &ProcessScope) {
    for port in &mut state.capture {
        port.as_mut_slice(ps).fill(0.0);
    }
}

struct Capture<'a> {
    ports: &'a mut [Port<AudioOut>],
    ps: &'a ProcessScope,
}

impl DeviceInputs for Capture<'_> {
    fn input(&mut self, index: usize) -> Option<&mut [f32]> {
        let ps = self.ps;
        self.ports.get_mut(index).map(|port| port.as_mut_slice(ps))
    }
}

struct Playback<'a> {
    ports: &'a [Port<AudioIn>],
    capture_latency: &'a [AtomicU32],
    ps: &'a ProcessScope,
}

impl DeviceOutputs for Playback<'_> {
    fn output(&self, index: usize) -> Option<&[f32]> {
        self.ports.get(index).map(|port| port.as_slice(self.ps))
    }

    fn capture_latency(&self, index: usize) -> Frames {
        self.capture_latency
            .get(index)
            .map(|latency| latency.load(Ordering::Relaxed) as Frames)
            .unwrap_or(0)
    }
}
