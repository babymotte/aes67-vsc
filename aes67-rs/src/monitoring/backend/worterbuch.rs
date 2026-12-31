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
    buffer::AudioBufferPointer,
    formats::Frames,
    legs::{Leg, Legs},
    monitoring::{
        Delay, HealthReport, ReceiverHealthReport, ReceiverState, ReceiverStatsReport, Report,
        RtcpSender, SenderCounter, SenderHealthReport, SenderState, SenderStatsReport, Skew,
        StateEvent, StatsReport, TransmitDelay, VscHealthReport, VscState, VscStatsReport,
    },
    receiver::config::ReceiverConfig,
    sender::config::SenderConfig,
    time::{PhcLegStatus, PhcStatus, PtpStatus},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, time::SystemTime};
use tokio::{select, sync::broadcast};
use tosub::Subsystem;
use tracing::{info, warn};
use worterbuch_client::{Value, Worterbuch, topic};

/// How often something happened so far, and when it last happened.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventCount {
    count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[serde(with = "serde_millis")]
    last: Option<SystemTime>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SenderStats {
    ptime_frames: Frames,
    packet_size: usize,
    legs: Legs<SenderLegStats>,
    transmit_delay: TransmitDelay,
    max_send_duration_us: u64,
    /// Audio that did not continue where the previous packet ended.
    gaps: EventCount,
    /// Packets too far ahead of the media clock, e.g. after a clock step.
    discarded_packets: EventCount,
    /// Periods the audio side could not hand over because the sender thread was not ready.
    rejected_periods: EventCount,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SenderLegStats {
    up: bool,
    sent_packets: usize,
    /// Packets that did not reach the network (send buffer full, no link).
    dropped_packets: EventCount,
    /// Packets the network stack rejected.
    failed_packets: EventCount,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReceiverStats {
    ptime_frames: Frames,
    packet_size: usize,
    clock_offset: u64,
    /// From a packet's timestamp to its arrival; negative if packets arrive before their timestamps.
    delay: Delay,
    network_delay: Delay,
    /// The smallest link offset that would have been enough recently.
    required_link_offset: Delay,
    /// Packets lost on all legs.
    lost_packets: EventCount,
    /// Packets whose first copy arrived too late for playout.
    late_packets: EventCount,
    /// Packets that were discarded because of their content.
    #[serde(default)]
    invalid_packets: EventCount,
    muted: bool,
    legs: Legs<LegStats>,
    /// The average difference in arrival time between the legs of a redundant stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    leg_skew: Option<Skew>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegStats {
    up: bool,
    lost_packets: EventCount,
    late_packets: EventCount,
    /// What the sender's RTCP packets tell about it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sender: Option<RtcpSender>,
}

/// How the status of PHCs is published, see `docs/design/monitoring.md`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PhcData {
    followed_leg: Option<Leg>,
    leg_difference_ns: Option<i64>,
    failovers: EventCount,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_failover: Option<FailoverData>,
    legs: Legs<PhcLegData>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FailoverData {
    from: Leg,
    to: Leg,
    time_change_ns: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PhcLegData {
    interface: String,
    device: String,
    link_up: Option<bool>,
    usable: bool,
    unusable_reason: Option<String>,
    frequency_offset_ppm: f64,
    ptp: PtpData,
}

/// All fields are always present, so that values of an earlier status don't linger in worterbuch.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct PtpData {
    available: bool,
    unavailable_reason: Option<String>,
    /// The clock's own identity.
    clock_identity: Option<String>,
    port_state: Option<String>,
    gm_present: Option<bool>,
    grandmaster: Option<String>,
    offset_from_master_ns: Option<i64>,
    mean_path_delay_ns: Option<f64>,
    steps_removed: Option<u16>,
}

impl From<&PhcStatus> for PhcData {
    fn from(status: &PhcStatus) -> Self {
        PhcData {
            followed_leg: status.followed_leg,
            leg_difference_ns: status.leg_difference_ns,
            failovers: EventCount {
                count: status.failovers as usize,
                last: status.last_failover.as_ref().map(|it| it.time),
            },
            last_failover: status.last_failover.as_ref().map(|it| FailoverData {
                from: it.from,
                to: it.to,
                time_change_ns: it.time_change_ns,
            }),
            legs: status.legs.as_ref().map(PhcLegData::from),
        }
    }
}

impl From<&PhcLegStatus> for PhcLegData {
    fn from(status: &PhcLegStatus) -> Self {
        PhcLegData {
            interface: status.interface.clone(),
            device: status.device.clone(),
            link_up: status.link_up,
            usable: status.usable(),
            unusable_reason: status.unusable_reason.clone(),
            frequency_offset_ppm: status.frequency_offset_ppm,
            ptp: PtpData::from(&status.ptp),
        }
    }
}

impl From<&PtpStatus> for PtpData {
    fn from(status: &PtpStatus) -> Self {
        match status {
            PtpStatus::Unknown => PtpData {
                unavailable_reason: Some("not queried yet".to_owned()),
                ..Default::default()
            },
            PtpStatus::Unavailable { reason } => PtpData {
                unavailable_reason: Some(reason.clone()),
                ..Default::default()
            },
            PtpStatus::Available(info) => PtpData {
                available: true,
                unavailable_reason: None,
                clock_identity: Some(info.clock_identity.to_string()),
                port_state: info.port_state.map(|it| format!("{it:?}")),
                gm_present: Some(info.gm_present),
                grandmaster: info.grandmaster().map(|it| it.to_string()),
                // without a master these are left over from the last synchronization
                offset_from_master_ns: info.gm_present.then_some(info.offset_from_master_ns),
                mean_path_delay_ns: info.gm_present.then_some(info.mean_path_delay_ns),
                steps_removed: Some(info.steps_removed),
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SenderData {
    config: SenderConfig,
    stats: SenderStats,
    label: String,
    address: AudioBufferPointer,
    running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReceiverData {
    config: ReceiverConfig,
    stats: ReceiverStats,
    label: String,
    address: AudioBufferPointer,
    running: bool,
}

/// Publishes the state and statistics of the virtual sound card and all its senders and receivers
/// to worterbuch.
pub(super) async fn run(
    subsys: Subsystem,
    client_name: String,
    rx: broadcast::Receiver<Report>,
    worterbuch_client: Worterbuch,
) -> Result<(), &'static str> {
    ObservabilityActor::new(subsys, client_name, rx, worterbuch_client)
        .run()
        .await;
    Ok(())
}

struct ObservabilityActor {
    subsys: Subsystem,
    client_name: String,
    rx: broadcast::Receiver<Report>,
    wb: Worterbuch,
    senders: HashMap<String, SenderData>,
    receivers: HashMap<String, ReceiverData>,
    /// Whether receivers are muted, for receivers whose mute state was reported before they were
    /// created: both are reported independently, so the creation may be processed later.
    early_receiver_muted: HashMap<String, bool>,
    running: bool,
    /// The values published by [`publish_changed`](Self::publish_changed).
    published: HashMap<String, Value>,
}

impl ObservabilityActor {
    fn new(
        subsys: Subsystem,
        client_name: String,
        rx: broadcast::Receiver<Report>,
        wb: Worterbuch,
    ) -> Self {
        Self {
            subsys,
            client_name,
            rx,
            wb,
            senders: HashMap::new(),
            receivers: HashMap::new(),
            early_receiver_muted: HashMap::new(),
            running: false,
            published: HashMap::new(),
        }
    }

    async fn run(mut self) {
        info!("Observability Subsystem started.");
        loop {
            select! {
                recv = self.rx.recv() => match recv {
                    Ok(evt) => self.process_event(evt).await,
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        warn!("Observability receiver lagged behind; skipping events");
                    },
                    Err(broadcast::error::RecvError::Closed) => {
                        // the monitored virtual sound card has stopped
                        info!("Observability event channel closed; shutting down Subsystem");
                        break;
                    },
                },
                _ = self.subsys.shutdown_requested() => break,
            }
        }
        self.unpublish_vsc().await;
        info!("Observability Subsystem stopped.");
    }

    async fn process_event(&mut self, evt: Report) {
        match evt {
            Report::State(state) => self.process_state(state).await,
            Report::Stats(stats) => self.process_stats_report(stats).await,
            Report::Health(health) => self.process_health_report(health).await,
        }
    }

    async fn process_state(&mut self, state: StateEvent) {
        match state {
            StateEvent::Vsc(e) => self.process_vsc_event(e).await,
            StateEvent::Sender(e) => self.process_sender_event(e).await,
            StateEvent::Receiver(e) => self.process_receiver_event(e).await,
        }
    }

    async fn process_vsc_event(&mut self, e: VscState) {
        match e {
            VscState::VscCreated => self.vsc_created().await,
        }
    }

    async fn process_sender_event(&mut self, e: SenderState) {
        match e {
            SenderState::Created {
                id,
                config,
                label,
                address,
            } => self.sender_created(id, label, config, address).await,
            SenderState::Renamed { id, label } => self.sender_renamed(id, label).await,
            SenderState::Updated { id, config, label } => {
                self.sender_updated(id, label, config).await
            }
            SenderState::Destroyed { id } => self.sender_destroyed(id).await,
        }
    }

    async fn process_receiver_event(&mut self, e: ReceiverState) {
        match e {
            ReceiverState::Created {
                id: name,
                config,
                label,
                address,
            } => self.receiver_created(name, label, *config, address).await,
            ReceiverState::Renamed { id, label } => self.receiver_renamed(id, label).await,
            ReceiverState::Updated { id, config, label } => {
                self.receiver_updated(id, label, *config).await
            }
            ReceiverState::Destroyed { id: name } => self.receiver_destroyed(name).await,
        }
    }

    async fn process_stats_report(&mut self, e: StatsReport) {
        match e {
            StatsReport::Vsc(r) => self.process_vsc_stats_report(r).await,
            StatsReport::Sender(r) => self.process_sender_stats_report(r).await,
            StatsReport::Receiver(r) => self.process_receiver_stats_report(r).await,
        }
    }

    async fn process_health_report(&mut self, e: HealthReport) {
        match e {
            HealthReport::Vsc(r) => self.process_vsc_health_report(r).await,
            HealthReport::Sender(r) => self.process_sender_health_report(r).await,
            HealthReport::Receiver(r) => self.process_receiver_health_report(r).await,
        }
    }

    async fn vsc_created(&mut self) {
        info!("VSC created");
        self.running = true;
        self.publish_vsc().await;
    }

    async fn sender_created(
        &mut self,
        name: String,
        label: String,
        config: SenderConfig,
        address: AudioBufferPointer,
    ) {
        let stats = SenderStats {
            legs: config.legs.as_ref().map(|_| SenderLegStats {
                up: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let data = SenderData {
            config: config.clone(),
            stats,
            label,
            address,
            running: true,
        };
        self.senders.insert(name.clone(), data.clone());
        self.publish_sender(&name, data).await;
    }

    async fn sender_renamed(&mut self, qualified_id: String, label: String) {
        let Some(data) = self.senders.get_mut(&qualified_id) else {
            return;
        };
        data.label = label.clone();
        self.publish_sender_label(&qualified_id, label).await;
    }

    async fn sender_updated(&mut self, qualified_id: String, label: String, config: SenderConfig) {
        let Some(data) = self.senders.get_mut(&qualified_id) else {
            return;
        };
        if data.config.legs.is_redundant() != config.legs.is_redundant() {
            data.stats.legs = config.legs.as_ref().map(|_| SenderLegStats {
                up: true,
                ..Default::default()
            });
        }
        data.config = config.clone();
        data.label = label.clone();
        // legs that went away must not linger
        self.wb
            .pdelete_async(topic!(qualified_id, "config", "#"), true)
            .await
            .ok();
        let prefix = topic!(qualified_id, "config", "");
        self.published.retain(|key, _| !key.starts_with(&prefix));
        self.publish_sender_config(&qualified_id, config).await;
        self.publish_sender_label(&qualified_id, label).await;
    }

    async fn sender_destroyed(&mut self, name: String) {
        self.senders.remove(&name);
        self.unpublish_sender(&name).await;
    }

    async fn receiver_created(
        &mut self,
        qualified_id: String,
        label: String,
        config: ReceiverConfig,
        address: AudioBufferPointer,
    ) {
        let stats = ReceiverStats {
            legs: config.legs.as_ref().map(|_| LegStats::default()),
            muted: self
                .early_receiver_muted
                .remove(&qualified_id)
                .unwrap_or_default(),
            ..Default::default()
        };
        let data = ReceiverData {
            config: config.clone(),
            stats,
            label,
            address,
            running: true,
        };
        self.receivers.insert(qualified_id.clone(), data.clone());
        self.publish_receiver(&qualified_id, data).await;
    }

    async fn receiver_renamed(&mut self, qualified_id: String, label: String) {
        let Some(data) = self.receivers.get_mut(&qualified_id) else {
            return;
        };
        data.label = label.clone();
        self.publish_receiver_label(&qualified_id, label).await;
    }

    async fn receiver_updated(
        &mut self,
        qualified_id: String,
        label: String,
        config: ReceiverConfig,
    ) {
        let Some(data) = self.receivers.get_mut(&qualified_id) else {
            return;
        };
        if data.config.legs != config.legs {
            // a different stream, its stats start over
            data.stats.legs = config.legs.as_ref().map(|_| LegStats::default());
        }
        data.config = config.clone();
        data.label = label.clone();
        // legs that went away must not linger
        self.wb
            .pdelete_async(topic!(qualified_id, "config", "#"), true)
            .await
            .ok();
        self.publish_receiver_config(&qualified_id, config).await;
        self.publish_receiver_label(&qualified_id, label).await;
    }

    async fn receiver_destroyed(&mut self, qualified_id: String) {
        self.receivers.remove(&qualified_id);
        self.early_receiver_muted.remove(&qualified_id);
        self.unpublish_receiver(&qualified_id).await;
    }

    async fn process_vsc_stats_report(&mut self, report: VscStatsReport) {
        match report {
            VscStatsReport::ClockSource(source) => {
                let key = topic!(self.client_name, "clock", "mode");
                self.publish_changed(key, source).await;
            }
            VscStatsReport::PhcStatus(status) => {
                let key = topic!(self.client_name, "clock");
                self.publish_changed(key, PhcData::from(&*status)).await;
            }
            VscStatsReport::PtpStatus(status) => {
                let key = topic!(self.client_name, "clock", "ptp");
                self.publish_changed(key, PtpData::from(&*status)).await;
            }
        }
    }

    async fn process_sender_stats_report(&mut self, report: SenderStatsReport) {
        match report {
            SenderStatsReport::PacketTimeChanged {
                sender,
                ptime_frames,
                packet_size,
            } => {
                self.sender_packet_size_changed(sender, ptime_frames, packet_size)
                    .await;
            }
            SenderStatsReport::LegStatus { sender, leg, up } => {
                self.update_sender_stats(sender, |stats| {
                    if let Some(leg) = sender_leg_stats(stats, leg) {
                        leg.up = up;
                    }
                })
                .await;
            }
            SenderStatsReport::Counter {
                sender,
                counter,
                count,
                timestamp,
            } => {
                let events = EventCount {
                    count,
                    last: Some(timestamp),
                };
                self.update_sender_stats(sender, |stats| match counter {
                    SenderCounter::SentPackets(leg) => {
                        if let Some(leg) = sender_leg_stats(stats, leg) {
                            leg.sent_packets = count;
                        }
                    }
                    SenderCounter::DroppedPackets(leg) => {
                        if let Some(leg) = sender_leg_stats(stats, leg) {
                            leg.dropped_packets = events;
                        }
                    }
                    SenderCounter::FailedPackets(leg) => {
                        if let Some(leg) = sender_leg_stats(stats, leg) {
                            leg.failed_packets = events;
                        }
                    }
                    SenderCounter::Gaps => stats.gaps = events,
                    SenderCounter::DiscardedPackets => stats.discarded_packets = events,
                    SenderCounter::RejectedPeriods => stats.rejected_periods = events,
                })
                .await;
            }
            SenderStatsReport::Timing {
                sender,
                transmit_delay,
                max_send_duration_us,
            } => {
                self.update_sender_stats(sender, |stats| {
                    stats.transmit_delay = transmit_delay;
                    stats.max_send_duration_us = max_send_duration_us;
                })
                .await;
            }
            SenderStatsReport::RtcpReceiver {
                sender,
                leg,
                receiver,
            } => {
                if self.senders.contains_key(&sender) {
                    let key = rtcp_receiver_key(&sender, leg, receiver.ssrc);
                    self.publish_changed(key, receiver).await;
                }
            }
            SenderStatsReport::RtcpReceiverGone { sender, leg, ssrc } => {
                let key = rtcp_receiver_key(&sender, leg, ssrc);
                self.wb.pdelete_async(topic!(key, "#"), true).await.ok();
                let prefix = topic!(key, "");
                self.published.retain(|key, _| !key.starts_with(&prefix));
            }
        }
    }

    /// Change the stats of a sender and publish what changed.
    async fn update_sender_stats(
        &mut self,
        qualified_id: String,
        update: impl FnOnce(&mut SenderStats),
    ) {
        let Some(sender) = self.senders.get_mut(&qualified_id) else {
            return;
        };
        update(&mut sender.stats);
        let stats = sender.stats.clone();
        self.publish_sender_stats(&qualified_id, stats).await;
    }

    /// Change the stats of a receiver and publish what changed.
    async fn update_receiver_stats(
        &mut self,
        qualified_id: String,
        update: impl FnOnce(&mut ReceiverStats),
    ) {
        let Some(receiver) = self.receivers.get_mut(&qualified_id) else {
            return;
        };
        update(&mut receiver.stats);
        let stats = receiver.stats.clone();
        self.publish_receiver_stats(&qualified_id, stats).await;
    }

    async fn process_receiver_stats_report(&mut self, report: ReceiverStatsReport) {
        match report {
            ReceiverStatsReport::PacketTimeChanged {
                receiver,
                ptime_frames,
                packet_size,
            } => {
                self.update_receiver_stats(receiver, |stats| {
                    stats.ptime_frames = ptime_frames;
                    stats.packet_size = packet_size;
                })
                .await;
            }
            ReceiverStatsReport::MediaClockOffsetChanged { receiver, offset } => {
                self.receiver_clock_offset_changed(receiver, offset).await;
            }

            ReceiverStatsReport::Delay { receiver, delay } => {
                self.update_receiver_stats(receiver, |stats| stats.delay = delay)
                    .await;
            }
            ReceiverStatsReport::DelayHistogram {
                receiver,
                histogram,
            } => {
                // as a single value, its parts must not be seen out of step
                if self.receivers.contains_key(&receiver)
                    && let Ok(json) = serde_json::to_value(histogram)
                {
                    self.wb
                        .set_async(topic!(receiver, "delayHistogram"), json)
                        .await
                        .ok();
                }
            }
            ReceiverStatsReport::NetworkDelay { receiver, delay } => {
                self.update_receiver_stats(receiver, |stats| stats.network_delay = delay)
                    .await;
            }
            ReceiverStatsReport::RequiredLinkOffset {
                receiver,
                link_offset,
            } => {
                self.update_receiver_stats(receiver, |stats| {
                    stats.required_link_offset = link_offset
                })
                .await;
            }
            ReceiverStatsReport::LostPackets {
                receiver,
                leg,
                lost_packets,
                timestamp,
            } => {
                self.receiver_lost_packets_changed(receiver, leg, lost_packets, timestamp)
                    .await;
            }
            ReceiverStatsReport::LatePackets {
                receiver,
                leg,
                late_packets,
                timestamp,
            } => {
                self.receiver_late_packets_changed(receiver, leg, late_packets, timestamp)
                    .await;
            }
            ReceiverStatsReport::InvalidPackets {
                receiver,
                invalid_packets,
                timestamp,
            } => {
                self.update_receiver_stats(receiver, |stats| {
                    stats.invalid_packets = EventCount {
                        count: invalid_packets,
                        last: Some(timestamp),
                    }
                })
                .await;
            }
            ReceiverStatsReport::LegStatus { receiver, leg, up } => {
                self.receiver_leg_status_changed(receiver, leg, up).await;
            }
            ReceiverStatsReport::LegSkew { receiver, skew } => {
                self.receiver_leg_skew_changed(receiver, skew).await;
            }
            ReceiverStatsReport::Muted { receiver, muted } => {
                self.receiver_muted_changed(receiver, muted).await
            }
            ReceiverStatsReport::RtcpSender {
                receiver,
                leg,
                sender,
            } => {
                self.update_receiver_stats(receiver, |stats| {
                    if let Some(leg) = leg_stats(stats, leg) {
                        leg.sender = Some(sender);
                    }
                })
                .await;
            }
        }
    }

    async fn sender_packet_size_changed(
        &mut self,
        qualified_id: String,
        ptime_frames: Frames,
        packet_size: usize,
    ) {
        self.update_sender_stats(qualified_id, |stats| {
            stats.ptime_frames = ptime_frames;
            stats.packet_size = packet_size;
        })
        .await;
    }

    async fn receiver_clock_offset_changed(&mut self, qualified_id: String, offset: u64) {
        let Some(receiver) = self.receivers.get_mut(&qualified_id) else {
            return;
        };
        receiver.stats.clock_offset = offset;
        let stats = receiver.stats.clone();
        self.publish_receiver_stats(&qualified_id, stats).await;
    }

    async fn receiver_lost_packets_changed(
        &mut self,
        qualified_id: String,
        leg: Option<Leg>,
        lost_packets: usize,
        timestamp: SystemTime,
    ) {
        let Some(receiver) = self.receivers.get_mut(&qualified_id) else {
            return;
        };
        let counter = EventCount {
            count: lost_packets,
            last: Some(timestamp),
        };
        match leg {
            None => receiver.stats.lost_packets = counter,
            Some(leg) => match leg_stats(&mut receiver.stats, leg) {
                Some(stats) => stats.lost_packets = counter,
                None => return,
            },
        }
        let stats = receiver.stats.clone();
        self.publish_receiver_stats(&qualified_id, stats).await;
    }

    async fn receiver_late_packets_changed(
        &mut self,
        qualified_id: String,
        leg: Option<Leg>,
        late_packets: usize,
        timestamp: SystemTime,
    ) {
        let Some(receiver) = self.receivers.get_mut(&qualified_id) else {
            return;
        };
        let counter = EventCount {
            count: late_packets,
            last: Some(timestamp),
        };
        match leg {
            None => receiver.stats.late_packets = counter,
            Some(leg) => match leg_stats(&mut receiver.stats, leg) {
                Some(stats) => stats.late_packets = counter,
                None => return,
            },
        }
        let stats = receiver.stats.clone();
        self.publish_receiver_stats(&qualified_id, stats).await;
    }

    async fn receiver_leg_status_changed(&mut self, qualified_id: String, leg: Leg, up: bool) {
        let Some(receiver) = self.receivers.get_mut(&qualified_id) else {
            return;
        };
        let Some(stats) = leg_stats(&mut receiver.stats, leg) else {
            return;
        };
        stats.up = up;
        let stats = receiver.stats.clone();
        self.publish_receiver_stats(&qualified_id, stats).await;
    }

    async fn receiver_leg_skew_changed(&mut self, qualified_id: String, skew: Skew) {
        let Some(receiver) = self.receivers.get_mut(&qualified_id) else {
            return;
        };
        receiver.stats.leg_skew = Some(skew);
        let stats = receiver.stats.clone();
        self.publish_receiver_stats(&qualified_id, stats).await;
    }

    async fn receiver_muted_changed(&mut self, qualified_id: String, muted: bool) {
        let Some(receiver) = self.receivers.get_mut(&qualified_id) else {
            self.early_receiver_muted.insert(qualified_id, muted);
            return;
        };
        receiver.stats.muted = muted;
        let stats = receiver.stats.clone();
        self.publish_receiver_stats(&qualified_id, stats).await;
    }

    async fn process_vsc_health_report(&mut self, report: VscHealthReport) {
        match report {}
    }

    async fn process_sender_health_report(&mut self, report: SenderHealthReport) {
        match report {}
    }

    async fn process_receiver_health_report(&mut self, report: ReceiverHealthReport) {
        match report {}
    }

    async fn publish_vsc(&self) {
        self.wb
            .set_async(topic!(self.client_name, "running"), true)
            .await
            .ok();
    }

    async fn unpublish_vsc(&mut self) {
        self.wb
            .set(topic!(self.client_name, "running"), false)
            .await
            .ok();
        let clock = topic!(self.client_name, "clock");
        self.wb
            .pdelete::<Value>(topic!(clock, "#"), true)
            .await
            .ok();
        self.published.retain(|key, _| !key.starts_with(&clock));
    }

    /// Publish an object as individual values, like [`publish_individual`], but only set the values
    /// that changed since they were last published this way.
    async fn publish_changed(&mut self, key: String, object: impl Serialize) {
        let Ok(json) = serde_json::to_value(object) else {
            return;
        };
        let mut values = vec![];
        individual_values(key, json, &mut values);
        for (key, value) in values {
            if self.published.get(&key) == Some(&value) {
                continue;
            }
            self.wb.set_async(key.clone(), value.clone()).await.ok();
            self.published.insert(key, value);
        }
    }

    async fn publish_sender(&self, qualified_id: &str, data: SenderData) {
        publish_individual(&self.wb, topic!(qualified_id), data).await;
    }

    async fn publish_sender_config(&self, qualified_id: &str, config: SenderConfig) {
        publish_individual(&self.wb, topic!(qualified_id, "config"), config).await;
    }

    async fn publish_sender_stats(&mut self, qualified_id: &str, stats: SenderStats) {
        self.publish_changed(topic!(qualified_id, "stats"), stats)
            .await;
    }

    async fn publish_sender_label(&self, qualified_id: &str, label: String) {
        publish_individual(&self.wb, topic!(qualified_id, "label"), label).await;
    }

    async fn unpublish_sender(&mut self, qualified_id: &str) {
        self.wb
            .pdelete_async(topic!(qualified_id, "#"), true)
            .await
            .ok();
        let prefix = topic!(qualified_id, "");
        self.published.retain(|key, _| !key.starts_with(&prefix));
    }

    async fn publish_receiver(&self, qualified_id: &str, data: ReceiverData) {
        publish_individual(&self.wb, topic!(qualified_id), data).await;
    }

    async fn publish_receiver_config(&self, qualified_id: &str, config: ReceiverConfig) {
        publish_individual(&self.wb, topic!(qualified_id, "config"), config).await;
    }

    async fn publish_receiver_stats(&self, qualified_id: &str, stats: ReceiverStats) {
        publish_individual(&self.wb, topic!(qualified_id, "stats"), stats).await;
    }

    async fn publish_receiver_label(&self, qualified_id: &str, label: String) {
        publish_individual(&self.wb, topic!(qualified_id, "label"), label).await;
    }

    async fn unpublish_receiver(&self, qualified_id: &str) {
        self.wb
            .pdelete_async(topic!(qualified_id, "#"), true)
            .await
            .ok();
    }
}

async fn publish_individual(wb: &Worterbuch, key: String, object: impl Serialize) {
    let Ok(json) = serde_json::to_value(object) else {
        return;
    };

    publish_individual_values(wb, key, json).await;
}

async fn publish_individual_values(wb: &Worterbuch, key: String, object: Value) {
    if let Value::Object(map) = object {
        for (k, v) in map {
            Box::pin(publish_individual_values(wb, topic!(key, k), v)).await;
        }
    } else {
        wb.set_async(key, object).await.ok();
    }
}

/// Split an object into its individual values, keyed by their path below `key`.
fn individual_values(key: String, object: Value, values: &mut Vec<(String, Value)>) {
    if let Value::Object(map) = object {
        for (k, v) in map {
            individual_values(topic!(key, k), v, values);
        }
    } else {
        values.push((key, object));
    }
}

/// Where a receiver that sends RTCP reports about a leg of a sender is published.
fn rtcp_receiver_key(sender: &str, leg: Leg, ssrc: u32) -> String {
    topic!(sender, "rtcp", leg, format!("{ssrc:08x}"))
}

fn sender_leg_stats(stats: &mut SenderStats, leg: Leg) -> Option<&mut SenderLegStats> {
    match leg {
        Leg::Primary => Some(&mut stats.legs.primary),
        Leg::Secondary => stats.legs.secondary.as_mut(),
    }
}

fn leg_stats(stats: &mut ReceiverStats, leg: Leg) -> Option<&mut LegStats> {
    match leg {
        Leg::Primary => Some(&mut stats.legs.primary),
        Leg::Secondary => stats.legs.secondary.as_mut(),
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::time::{Failover, PhcStatus};

    fn keys(status: &PhcStatus) -> HashMap<String, Value> {
        let json = serde_json::to_value(PhcData::from(status)).expect("serializable");
        let mut values = vec![];
        individual_values("app/clock".to_owned(), json, &mut values);
        values.into_iter().collect()
    }

    fn leg(interface: &str) -> PhcLegStatus {
        PhcLegStatus {
            interface: interface.to_owned(),
            device: "/dev/ptp1".to_owned(),
            link_up: Some(false),
            unusable_reason: Some("its network link is down".to_owned()),
            frequency_offset_ppm: 12.5,
            ptp: PtpStatus::Unavailable {
                reason: "no answer".to_owned(),
            },
        }
    }

    #[test]
    fn phc_status_is_published_as_individual_keys() {
        let status = PhcStatus {
            followed_leg: Some(Leg::Secondary),
            leg_difference_ns: Some(-41),
            failovers: 1,
            last_failover: Some(Failover {
                from: Leg::Primary,
                to: Leg::Secondary,
                time_change_ns: 22,
                time: SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1),
            }),
            legs: Legs::redundant(leg("eth0"), leg("eth1")),
        };
        let keys = keys(&status);

        let expect = |key: &str, value: Value| {
            assert_eq!(keys.get(&format!("app/clock/{key}")), Some(&value), "{key}");
        };
        expect("followedLeg", "secondary".into());
        expect("legDifferenceNs", (-41).into());
        expect("failovers/count", 1.into());
        expect("failovers/last", 1000.into());
        expect("lastFailover/from", "primary".into());
        expect("lastFailover/to", "secondary".into());
        expect("lastFailover/timeChangeNs", 22.into());
        expect("legs/secondary/interface", "eth1".into());
        expect("legs/primary/device", "/dev/ptp1".into());
        expect("legs/primary/linkUp", false.into());
        expect("legs/primary/usable", false.into());
        expect(
            "legs/primary/unusableReason",
            "its network link is down".into(),
        );
        expect("legs/primary/frequencyOffsetPpm", 12.5.into());
        expect("legs/primary/ptp/available", false.into());
        expect("legs/primary/ptp/unavailableReason", "no answer".into());
        // values of an earlier, available status are cleared
        expect("legs/primary/ptp/portState", Value::Null);
        expect("legs/primary/ptp/offsetFromMasterNs", Value::Null);
    }

    #[test]
    fn ptp_measurements_are_only_published_with_a_grandmaster() {
        use crate::time::{ClockIdentity, PortIdentity, PortState, PtpInfo};
        let info = |gm_present| {
            PtpStatus::Available(PtpInfo {
                domain: 0,
                clock_identity: ClockIdentity([1; 8]),
                port_state: Some(if gm_present {
                    PortState::Slave
                } else {
                    PortState::Faulty
                }),
                gm_present,
                grandmaster_identity: ClockIdentity([2; 8]),
                parent_port_identity: PortIdentity {
                    clock_identity: ClockIdentity([2; 8]),
                    port_number: 1,
                },
                steps_removed: 1,
                offset_from_master_ns: 87,
                mean_path_delay_ns: 4785.0,
            })
        };

        let synchronized = PtpData::from(&info(true));
        assert_eq!(synchronized.offset_from_master_ns, Some(87));
        assert_eq!(synchronized.mean_path_delay_ns, Some(4785.0));

        let faulty = PtpData::from(&info(false));
        assert!(faulty.available);
        assert_eq!(faulty.port_state.as_deref(), Some("Faulty"));
        assert_eq!(faulty.offset_from_master_ns, None);
        assert_eq!(faulty.mean_path_delay_ns, None);
        assert_eq!(faulty.grandmaster, None);
    }

    #[test]
    fn no_failover_publishes_no_failover_details() {
        let status = PhcStatus {
            followed_leg: Some(Leg::Primary),
            leg_difference_ns: None,
            failovers: 0,
            last_failover: None,
            legs: Legs::single(leg("eth0")),
        };
        let keys = keys(&status);

        assert_eq!(keys.get("app/clock/failovers/count"), Some(&0.into()));
        assert!(!keys.contains_key("app/clock/failovers/last"));
        assert!(
            !keys
                .keys()
                .any(|key| key.starts_with("app/clock/lastFailover"))
        );
        assert!(
            !keys
                .keys()
                .any(|key| key.starts_with("app/clock/legs/secondary"))
        );
    }
}
