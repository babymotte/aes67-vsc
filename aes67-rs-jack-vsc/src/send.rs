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

use crate::{
    common::{ClockState, JackClock, NoCancellation},
    session_manager::{GraphObserver, SessionManagerNotificationHandler, start_session_manager},
};
#[cfg(debug_assertions)]
use aes67_rs::error::SenderInternalError;
use aes67_rs::{
    formats::Frames,
    monitoring::Monitoring,
    sender::{api::SenderApi, config::SenderConfig},
    time::Clock,
};
use jack::{
    AudioIn, Client, ClientOptions, Control, LatencyType, Port, ProcessScope,
    contrib::ClosureProcessHandler,
};
use miette::IntoDiagnostic;
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};
use tokio::sync::mpsc;
use tosub::Subsystem;
#[cfg(debug_assertions)]
use tracing::{error, info, warn};

struct State {
    sender: SenderApi,
    ports: Vec<Port<AudioIn>>,
    /// The largest capture latency of the input ports: how long before the start of a cycle the
    /// oldest audio it is handed was captured. Kept up to date outside the realtime thread.
    capture_latency: Arc<AtomicU32>,
    clock: JackClock,
    subsys: Subsystem,
    config: SenderConfig,
    /// Number of consecutive periods that could not be sent and the kind of the last error, for debug logging.
    #[cfg(debug_assertions)]
    failed_periods: Option<(usize, std::mem::Discriminant<SenderInternalError>)>,
}

impl Drop for State {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        info!("JACK recording stopped.");
        self.sender.stop();
    }
}

pub async fn start_recording(
    app_id: String,
    subsys: Subsystem,
    sender: SenderApi,
    config: SenderConfig,
    clock: Clock,
    _monitoring: Monitoring,
) -> miette::Result<Option<Subsystem>> {
    // TODO evaluate client status
    let (client, _status) =
        Client::new(&config.label, ClientOptions::default()).into_diagnostic()?;
    #[cfg(debug_assertions)]
    info!(
        "JACK client '{}' created with status {:?}",
        config.label, _status
    );

    let mut ports = vec![];

    for l in config.channel_labels.clone().iter() {
        let label = l.to_owned();
        ports.push(
            client
                .register_port(&label, AudioIn::default())
                .into_diagnostic()?,
        );
    }

    let capture_latency = Arc::new(AtomicU32::new(0));
    let latency_observer = observe_capture_latency(
        ports.iter().filter_map(|port| port.name().ok()).collect(),
        capture_latency.clone(),
    );

    let (tx, notifications) = mpsc::channel(1024);
    let client_id = config.label.clone();
    let notification_handler = SessionManagerNotificationHandler { client_id, tx };
    let process_handler_state = State {
        sender,
        ports,
        capture_latency,
        clock: JackClock::new(clock),
        subsys: subsys.clone(),
        config: config.clone(),
        #[cfg(debug_assertions)]
        failed_periods: None,
    };
    let process_handler =
        ClosureProcessHandler::with_state(process_handler_state, process, buffer_change);

    let active_client = client
        .activate_async(notification_handler, process_handler)
        .into_diagnostic()?;
    let session_manager = start_session_manager(
        &subsys,
        active_client,
        notifications,
        app_id,
        format!("tx/{}", config.id),
        Some(latency_observer),
    );

    Ok(session_manager)
}

/// Keep `capture_latency` at the largest capture latency of the ports with the given names.
///
/// Audio that software clients write into the ports is computed in the cycle it is handed over in and has
/// no capture latency; audio from a hardware input was captured during earlier cycles, which JACK reports
/// as the capture latency of the ports it flows through.
fn observe_capture_latency(
    port_names: Vec<String>,
    capture_latency: Arc<AtomicU32>,
) -> GraphObserver {
    Box::new(move |client: &Client| {
        let latency = port_names
            .iter()
            .filter_map(|name| client.port_by_name(name))
            .filter_map(|port| port.get_latency_range(LatencyType::Capture).ok())
            .map(|(_, max)| max)
            .max()
            .unwrap_or(0);
        let previous = capture_latency.swap(latency, Ordering::Relaxed);
        if previous != latency {
            tracing::info!(
                "Capture latency of '{}' changed from {previous} to {latency} frames.",
                client.name()
            );
        }
    })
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
    // Check for shutdown early to avoid accessing resources during teardown
    // and prevent logging races that can cause RefCell panics
    if state.subsys.is_shut_down() {
        return Control::Quit;
    }

    let max_drift = state
        .config
        .packet_time
        .frames(state.config.audio_format.sample_rate);

    let (cycle_start, compensation) = match state.clock.update_clock(client, ps, max_drift, true) {
        Ok(ClockState::Stable {
            current_time,
            compensation,
        }) => (current_time, compensation),
        Ok(ClockState::Unstable) => {
            return Control::Continue;
        }
        Err(_e) => {
            #[cfg(debug_assertions)]
            error!("Could not get current media time: {_e}");
            return Control::Quit;
        }
    };

    // the period's first frame was captured (or computed, for audio from software clients) the capture
    // latency before this cycle started
    let ingress_time = cycle_start - state.capture_latency.load(Ordering::Relaxed) as Frames;

    state
        .sender
        .start_write(ingress_time, ps.n_frames() as usize, compensation);

    for (ch, port) in state.ports.iter().enumerate() {
        state.sender.write_channel(ch, port.as_slice(ps));
    }

    let _result = state.sender.end_write();
    // TODO send errors to monitoring
    #[cfg(debug_assertions)]
    log_send_result(&mut state.failed_periods, &_result);

    Control::Continue
}

/// Log failed periods without flooding the log: only the first failure, every change of error kind and the
/// recovery are logged.
#[cfg(debug_assertions)]
fn log_send_result(
    failed_periods: &mut Option<(usize, std::mem::Discriminant<SenderInternalError>)>,
    result: &Result<(), SenderInternalError>,
) {
    match (result, failed_periods.as_mut()) {
        (Ok(()), None) => {}
        (Ok(()), Some((count, _))) => {
            warn!("Sender recovered after {count} periods could not be sent.");
            *failed_periods = None;
        }
        (Err(e), None) => {
            error!("Could not send period: {e}");
            *failed_periods = Some((1, std::mem::discriminant(e)));
        }
        (Err(e), Some((count, last_kind))) => {
            let kind = std::mem::discriminant(e);
            if *last_kind != kind {
                error!("Could not send period ({count} periods failed so far): {e}");
                *last_kind = kind;
            }
            *count += 1;
        }
    }
}
