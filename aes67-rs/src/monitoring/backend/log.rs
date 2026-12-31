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
    formats::MilliSeconds,
    legs::Leg,
    monitoring::{
        Delay, ReceiverState, ReceiverStatsReport, Report, SenderCounter, SenderState,
        SenderStatsReport, StateEvent, StatsReport,
    },
};
use std::collections::HashMap;
use tokio::{select, sync::broadcast};
use tosub::Subsystem;
use tracing::{debug, info, warn};

/// Writes important events to the log and drops all other statistics.
///
/// Creation and destruction of senders and receivers are already logged elsewhere and are not
/// repeated here.
pub(super) async fn run(
    subsys: Subsystem,
    mut rx: broadcast::Receiver<Report>,
) -> Result<(), &'static str> {
    let mut log = Log::default();
    loop {
        select! {
            recv = rx.recv() => match recv {
                Ok(report) => log.process(report),
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!("Monitoring log backend lagged behind; skipped {n} reports");
                }
                // the monitored virtual sound card has stopped
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = subsys.shutdown_requested() => break,
        }
    }
    Ok(())
}

struct ReceiverLog {
    label: String,
    link_offset: MilliSeconds,
    /// Totals so far, indexed by [`scope_index`].
    lost_packets: [usize; 3],
    late_packets: [usize; 3],
    invalid_packets: usize,
    link_offset_exceeded: bool,
    /// Whether packets arrive before their timestamps on average.
    packets_early: bool,
    /// Whether the receiver has played out audio yet. Being muted before that is expected.
    has_played: bool,
}

/// Index of the stream as a whole (`None`) or one of its legs in the per-scope counters.
fn scope_index(leg: Option<Leg>) -> usize {
    leg.map_or(0, |leg| leg.index() + 1)
}

/// How a scope is described in log messages.
fn scope(leg: Option<Leg>) -> String {
    leg.map(|leg| format!(" on its {leg} leg"))
        .unwrap_or_default()
}

#[derive(Default)]
struct Log {
    receivers: HashMap<String, ReceiverLog>,
    /// The sender counter totals logged so far.
    sender_counters: HashMap<(String, SenderCounter), usize>,
}

impl Log {
    fn process(&mut self, report: Report) {
        match report {
            Report::State(StateEvent::Receiver(state)) => {
                receiver_state(&mut self.receivers, state)
            }
            Report::State(StateEvent::Sender(SenderState::Destroyed { id })) => {
                self.sender_counters.retain(|(sender, _), _| *sender != id);
            }
            Report::Stats(StatsReport::Receiver(stats)) => {
                receiver_stats(&mut self.receivers, stats)
            }
            Report::Stats(StatsReport::Sender(stats)) => self.sender_stats(stats),
            Report::State(_) | Report::Stats(StatsReport::Vsc(_)) | Report::Health(_) => {}
        }
    }

    fn sender_stats(&mut self, stats: SenderStatsReport) {
        match stats {
            SenderStatsReport::PacketTimeChanged {
                sender,
                ptime_frames,
                packet_size,
            } => info!(
                "Sender {sender} sends {ptime_frames} frame(s) per packet, packet size {packet_size} bytes"
            ),
            SenderStatsReport::LegStatus { sender, leg, up } => {
                if up {
                    info!("Sender {sender} is sending packets on its {leg} leg again");
                } else {
                    warn!("Sender {sender} cannot send packets on its {leg} leg");
                }
            }
            SenderStatsReport::Counter {
                sender,
                counter,
                count,
                ..
            } => {
                let total = self
                    .sender_counters
                    .entry((sender.clone(), counter))
                    .or_default();
                let new = count.saturating_sub(*total);
                *total = count;
                sender_counter(&sender, counter, new, count);
            }
            // the RTCP session logs receivers coming and going
            SenderStatsReport::Timing { .. }
            | SenderStatsReport::RtcpReceiver { .. }
            | SenderStatsReport::RtcpReceiverGone { .. } => {}
        }
    }
}

fn sender_counter(sender: &str, counter: SenderCounter, new: usize, total: usize) {
    match counter {
        SenderCounter::SentPackets(_) => {}
        // a leg that is down is reported as such, its losses are only of interest in detail
        SenderCounter::DroppedPackets(leg) => debug!(
            "Sender {sender} dropped {new} packet(s) on its {leg} leg (send buffer full or no link), {total} in total"
        ),
        SenderCounter::FailedPackets(leg) => debug!(
            "Sender {sender} could not send {new} packet(s) on its {leg} leg, {total} in total"
        ),
        SenderCounter::Gaps => {
            warn!("Audio of sender {sender} was interrupted {new} time(s), {total} in total")
        }
        // the sender logs these itself, with details
        SenderCounter::DiscardedPackets => debug!(
            "Sender {sender} discarded {new} packet(s) too far ahead of the media clock, {total} in total"
        ),
        SenderCounter::RejectedPeriods => warn!(
            "Sender {sender} could not take {new} period(s) of audio because it was not ready, {total} in total"
        ),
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
                    lost_packets: [0; 3],
                    late_packets: [0; 3],
                    invalid_packets: 0,
                    link_offset_exceeded: false,
                    packets_early: false,
                    has_played: false,
                },
            );
        }
        ReceiverState::Updated { id, config, label } => {
            if let Some(receiver) = receivers.get_mut(&id) {
                receiver.label = label;
                receiver.link_offset = config.link_offset.get();
            }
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
        ReceiverStatsReport::PacketTimeChanged {
            receiver,
            ptime_frames,
            packet_size,
        } => {
            let Some(r) = receivers.get(&receiver) else {
                return;
            };
            info!(
                "Receiver '{}' ({receiver}) receives {ptime_frames} frame(s) per packet, packet size {packet_size} bytes",
                r.label
            );
        }
        ReceiverStatsReport::LostPackets {
            receiver,
            leg,
            lost_packets,
            ..
        } => {
            let Some(r) = receivers.get_mut(&receiver) else {
                return;
            };
            let total = &mut r.lost_packets[scope_index(leg)];
            let new = lost_packets.saturating_sub(*total);
            *total = lost_packets;
            let message = format!(
                "Receiver '{}' ({receiver}) lost {new} packet(s){}, {lost_packets} in total",
                r.label,
                scope(leg)
            );
            // packets lost on a single leg of a redundant stream are usually covered by the other leg
            if leg.is_some() {
                info!("{message}");
            } else {
                warn!("{message}");
            }
        }
        ReceiverStatsReport::LatePackets {
            receiver,
            leg,
            late_packets,
            ..
        } => {
            let Some(r) = receivers.get_mut(&receiver) else {
                return;
            };
            let total = &mut r.late_packets[scope_index(leg)];
            let new = late_packets.saturating_sub(*total);
            *total = late_packets;
            let message = format!(
                "Receiver '{}' ({receiver}) received {new} packet(s){} too late for playout, {late_packets} in total",
                r.label,
                scope(leg)
            );
            if leg.is_some() {
                info!("{message}");
            } else {
                warn!("{message}");
            }
        }
        ReceiverStatsReport::InvalidPackets {
            receiver,
            invalid_packets,
            ..
        } => {
            let Some(r) = receivers.get_mut(&receiver) else {
                return;
            };
            let new = invalid_packets.saturating_sub(r.invalid_packets);
            r.invalid_packets = invalid_packets;
            warn!(
                "Receiver '{}' ({receiver}) discarded {new} invalid packet(s), {invalid_packets} in total",
                r.label
            );
        }
        ReceiverStatsReport::LegStatus { receiver, leg, up } => {
            let label = receivers
                .get(&receiver)
                .map(|r| r.label.as_str())
                .unwrap_or_default();
            if up {
                info!("Receiver '{label}' ({receiver}) is receiving packets on its {leg} leg");
            } else {
                warn!("Receiver '{label}' ({receiver}) stopped receiving packets on its {leg} leg");
            }
        }
        ReceiverStatsReport::Muted { receiver, muted } => {
            let Some(r) = receivers.get_mut(&receiver) else {
                return;
            };
            let label = &r.label;
            match (muted, r.has_played) {
                // until the first data has arrived
                (true, false) => debug!("Receiver '{label}' ({receiver}) muted"),
                (true, true) => warn!("Receiver '{label}' ({receiver}) muted"),
                (false, _) => {
                    r.has_played = true;
                    info!("Receiver '{label}' ({receiver}) unmuted");
                }
            }
        }
        ReceiverStatsReport::RequiredLinkOffset {
            receiver,
            link_offset,
        } => required_link_offset(receivers, receiver, link_offset),
        ReceiverStatsReport::Delay { receiver, delay } => early_packets(receivers, receiver, delay),
        ReceiverStatsReport::MediaClockOffsetChanged { .. }
        | ReceiverStatsReport::NetworkDelay { .. }
        | ReceiverStatsReport::DelayHistogram { .. }
        | ReceiverStatsReport::LegSkew { .. }
        | ReceiverStatsReport::RtcpSender { .. } => {}
    }
}

fn early_packets(receivers: &mut HashMap<String, ReceiverLog>, receiver: String, delay: Delay) {
    let Some(r) = receivers.get_mut(&receiver) else {
        return;
    };
    let early = delay.frames < 0;
    if early == r.packets_early {
        return;
    }
    r.packets_early = early;
    if early {
        warn!(
            "Packets of receiver '{}' ({receiver}) arrive {:.2} ms before their timestamps: the sender's clock or timestamps are ahead of the local media clock",
            r.label, -delay.millis
        );
    } else {
        info!(
            "Packets of receiver '{}' ({receiver}) no longer arrive before their timestamps",
            r.label
        );
    }
}

fn required_link_offset(
    receivers: &mut HashMap<String, ReceiverLog>,
    receiver: String,
    link_offset: Delay,
) {
    let Some(r) = receivers.get_mut(&receiver) else {
        return;
    };
    let Delay {
        frames: link_offset_frames,
        millis: link_offset_ms,
    } = link_offset;
    let exceeded = link_offset_ms > r.link_offset;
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
            "Receiver '{}' ({receiver}) is back within its configured link offset of {:.1} ms (needs {link_offset_ms:.1} ms)",
            r.label, r.link_offset
        );
    }
}
