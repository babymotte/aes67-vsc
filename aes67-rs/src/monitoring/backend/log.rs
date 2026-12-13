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
    formats::{Frames, MilliSeconds},
    monitoring::{
        ReceiverState, ReceiverStatsReport, Report, SenderStatsReport, StateEvent, StatsReport,
    },
};
use std::collections::HashMap;
use tokio::{select, sync::broadcast};
use tosub::Subsystem;
use tracing::{info, warn};

/// Writes important events to the log and drops all other statistics.
///
/// Creation and destruction of senders and receivers are already logged elsewhere and are not
/// repeated here.
pub(super) async fn run(
    subsys: Subsystem,
    mut rx: broadcast::Receiver<Report>,
) -> Result<(), &'static str> {
    let mut receivers = HashMap::<String, ReceiverLog>::new();
    loop {
        select! {
            recv = rx.recv() => match recv {
                Ok(report) => process(&mut receivers, report),
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!("Monitoring log backend lagged behind; skipped {n} reports");
                }
                Err(broadcast::error::RecvError::Closed) => {
                    subsys.request_global_shutdown();
                    break;
                }
            },
            _ = subsys.shutdown_requested() => break,
        }
    }
    Ok(())
}

struct ReceiverLog {
    label: String,
    link_offset: MilliSeconds,
    lost_packets: usize,
    late_packets: usize,
    link_offset_exceeded: bool,
}

fn process(receivers: &mut HashMap<String, ReceiverLog>, report: Report) {
    match report {
        Report::State(StateEvent::Receiver(state)) => receiver_state(receivers, state),
        Report::Stats(StatsReport::Receiver(stats)) => receiver_stats(receivers, stats),
        Report::Stats(StatsReport::Sender(stats)) => sender_stats(stats),
        Report::State(_) | Report::Stats(StatsReport::Vsc(_)) | Report::Health(_) => {}
    }
}

fn receiver_state(receivers: &mut HashMap<String, ReceiverLog>, state: ReceiverState) {
    match state {
        ReceiverState::Created {
            id, config, label, ..
        } => {
            receivers.insert(
                id,
                ReceiverLog {
                    label,
                    link_offset: config.link_offset.get(),
                    lost_packets: 0,
                    late_packets: 0,
                    link_offset_exceeded: false,
                },
            );
        }
        ReceiverState::Renamed { id, label } => {
            if let Some(receiver) = receivers.get_mut(&id) {
                receiver.label = label;
            }
        }
        ReceiverState::Destroyed { id } => {
            receivers.remove(&id);
        }
    }
}

fn receiver_stats(receivers: &mut HashMap<String, ReceiverLog>, stats: ReceiverStatsReport) {
    match stats {
        ReceiverStatsReport::LostPackets {
            receiver,
            lost_packets,
            ..
        } => {
            let Some(r) = receivers.get_mut(&receiver) else {
                return;
            };
            let new = lost_packets.saturating_sub(r.lost_packets);
            r.lost_packets = lost_packets;
            warn!(
                "Receiver '{}' ({receiver}) lost {new} packet(s), {lost_packets} in total",
                r.label
            );
        }
        ReceiverStatsReport::LatePackets {
            receiver,
            late_packets,
            ..
        } => {
            let Some(r) = receivers.get_mut(&receiver) else {
                return;
            };
            let new = late_packets.saturating_sub(r.late_packets);
            r.late_packets = late_packets;
            warn!(
                "Receiver '{}' ({receiver}) received {new} packet(s) too late for playout, {late_packets} in total",
                r.label
            );
        }
        ReceiverStatsReport::Muted { receiver, muted } => {
            let label = receivers
                .get(&receiver)
                .map(|r| r.label.as_str())
                .unwrap_or_default();
            if muted {
                warn!("Receiver '{label}' ({receiver}) muted");
            } else {
                info!("Receiver '{label}' ({receiver}) unmuted");
            }
        }
        ReceiverStatsReport::MeasuredLinkOffset {
            receiver,
            link_offset_frames,
            link_offset_ms,
        } => measured_link_offset(receivers, receiver, link_offset_frames, link_offset_ms),
        ReceiverStatsReport::MediaClockOffsetChanged { .. }
        | ReceiverStatsReport::Delay { .. }
        | ReceiverStatsReport::NetworkDelay { .. } => {}
    }
}

fn measured_link_offset(
    receivers: &mut HashMap<String, ReceiverLog>,
    receiver: String,
    link_offset_frames: Frames,
    link_offset_ms: MilliSeconds,
) {
    let Some(r) = receivers.get_mut(&receiver) else {
        return;
    };
    let exceeded = link_offset_ms >= r.link_offset;
    if exceeded == r.link_offset_exceeded {
        return;
    }
    r.link_offset_exceeded = exceeded;
    if exceeded {
        warn!(
            "Receiver '{}' ({receiver}) needs a link offset of {link_offset_ms:.1} ms ({link_offset_frames} frames), configured is {:.1} ms",
            r.label, r.link_offset
        );
    } else {
        info!(
            "Receiver '{}' ({receiver}) is back within its configured link offset of {:.1} ms (measured {link_offset_ms:.1} ms)",
            r.label, r.link_offset
        );
    }
}

fn sender_stats(stats: SenderStatsReport) {
    match stats {
        SenderStatsReport::PacketTimeChanged {
            sender,
            ptime_frames,
            packet_size,
        } => info!(
            "Sender {sender} sends {ptime_frames} frame(s) per packet, packet size {packet_size} bytes"
        ),
    }
}
