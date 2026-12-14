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

mod backend;
mod health;
mod stats;

pub use backend::MonitoringBackend;

use crate::{
    buffer::AudioBufferPointer,
    error::{ChildAppError, ChildAppResult},
    formats::{Frames, MilliSeconds},
    legs::Leg,
    monitoring::{health::health, stats::stats},
    receiver::config::ReceiverConfig,
    sender::config::SenderConfig,
    time::{ClockSource, PhcStatus, Time},
};
use rtp_rs::Seq;
use serde::Serialize;
use std::{
    iter::Sum,
    net::IpAddr,
    ops::{Add, Div, Sub},
    time::SystemTime,
};
use tokio::{
    spawn,
    sync::{
        broadcast,
        mpsc::{self, error::TrySendError},
    },
};
use tosub::Subsystem;
use tracing::warn;

#[derive(Debug, Clone)]
pub enum MonitoringEvent {
    State(StateEvent),
    Stats(Stats),
}

#[derive(Debug, Clone)]
pub enum Report {
    State(StateEvent),
    Stats(StatsReport),
    Health(HealthReport),
}

#[derive(Debug, Clone)]
pub enum StateEvent {
    Vsc(VscState),
    Sender(SenderState),
    Receiver(ReceiverState),
}

#[derive(Debug, Clone)]
pub enum VscState {
    VscCreated,
}

#[derive(Debug, Clone)]
pub enum SenderState {
    Created {
        id: String,
        config: SenderConfig,
        label: String,
        address: AudioBufferPointer,
    },
    Renamed {
        id: String,
        label: String,
    },
    Destroyed {
        id: String,
    },
}

#[derive(Debug, Clone)]
pub enum ReceiverState {
    Created {
        id: String,
        config: Box<ReceiverConfig>,
        label: String,
        address: AudioBufferPointer,
    },
    Renamed {
        id: String,
        label: String,
    },
    Destroyed {
        id: String,
    },
}

#[derive(Debug, Clone)]
pub enum StatsReport {
    Vsc(VscStatsReport),
    Sender(SenderStatsReport),
    Receiver(ReceiverStatsReport),
}

#[derive(Debug, Clone, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Delay {
    frames: Frames,
    millis: MilliSeconds,
}

impl Add for Delay {
    type Output = Self;

    fn add(self, rhs: Self) -> Self::Output {
        Delay {
            frames: self.frames.saturating_add(rhs.frames),
            millis: self.millis + rhs.millis,
        }
    }
}

impl Sum for Delay {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        iter.fold(Delay::default(), |acc, x| acc + x)
    }
}

impl Sub for Delay {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self::Output {
        Delay {
            frames: self.frames.saturating_sub(rhs.frames),
            millis: (self.millis - rhs.millis).max(0.0),
        }
    }
}

/// The difference in arrival time between the two copies of a packet of a redundant stream. Positive
/// if the secondary leg's copy arrives later than the primary one.
#[derive(Debug, Clone, Copy, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Skew {
    pub frames: i64,
    pub millis: MilliSeconds,
}

impl Div<usize> for Delay {
    type Output = Self;

    fn div(self, rhs: usize) -> Self::Output {
        Delay {
            frames: (self.frames as f64 / rhs as f64).round() as Frames,
            millis: self.millis as MilliSeconds / rhs as MilliSeconds,
        }
    }
}

#[derive(Debug, Clone)]
pub enum VscStatsReport {
    /// What the media clock follows; reported once when the virtual sound card starts.
    ClockSource(ClockSource),
    /// The status of the PHCs the media clock follows, if it follows PHCs.
    PhcStatus(Box<PhcStatus>),
}

#[derive(Debug, Clone)]
pub enum SenderStatsReport {
    PacketTimeChanged {
        sender: String,
        ptime_frames: u64,
        packet_size: usize,
    },
    /// Packets could not be sent on a leg (`up == false`), or can be sent again.
    LegStatus { sender: String, leg: Leg, up: bool },
    /// The total of a counter so far.
    Counter {
        sender: String,
        counter: SenderCounter,
        count: usize,
        timestamp: SystemTime,
    },
    /// Send timing over the last reporting interval.
    Timing {
        sender: String,
        transmit_delay: TransmitDelay,
        max_send_duration_us: u64,
    },
}

/// What a sender counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SenderCounter {
    SentPackets(Leg),
    /// Packets that did not reach the network (send buffer full, no link).
    DroppedPackets(Leg),
    /// Packets the network stack rejected.
    FailedPackets(Leg),
    /// Audio that did not continue where the previous packet ended.
    Gaps,
    /// Packets too far ahead of the media clock, e.g. after a clock step.
    DiscardedPackets,
    /// Periods the audio side could not hand over because the sender thread was not ready.
    RejectedPeriods,
}

/// How late packets left relative to their ingress time.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransmitDelay {
    pub average_ms: f32,
    pub max_ms: f32,
}

#[derive(Debug, Clone)]
pub enum ReceiverStatsReport {
    /// The packets received are of a different size than before, e.g. those of the first packet.
    PacketTimeChanged {
        receiver: String,
        ptime_frames: Frames,
        packet_size: usize,
    },
    MediaClockOffsetChanged {
        receiver: String,
        offset: u64,
    },
    Delay {
        receiver: String,
        average: Delay,
        delays: Vec<Delay>,
    },
    NetworkDelay {
        receiver: String,
        delay: Delay,
    },
    MeasuredLinkOffset {
        receiver: String,
        link_offset_frames: Frames,
        link_offset_ms: MilliSeconds,
    },
    /// The total number of packets lost so far. `leg` is `None` for the stream as a whole, i.e. for
    /// packets that were lost on all legs. Per-leg numbers are only reported for redundant streams.
    LostPackets {
        receiver: String,
        leg: Option<Leg>,
        lost_packets: usize,
        timestamp: SystemTime,
    },
    /// The total number of packets that arrived too late for playout so far. `leg` is `None` for the
    /// stream as a whole, i.e. for packets whose first copy arrived too late. Per-leg numbers are only
    /// reported for redundant streams.
    LatePackets {
        receiver: String,
        leg: Option<Leg>,
        late_packets: usize,
        timestamp: SystemTime,
    },
    Muted {
        receiver: String,
        muted: bool,
    },
    /// A leg started or stopped delivering packets.
    LegStatus {
        receiver: String,
        leg: Leg,
        up: bool,
    },
    /// The average difference in arrival time between the legs of a redundant stream.
    LegSkew {
        receiver: String,
        skew: Skew,
    },
}

#[derive(Debug, Clone)]
pub enum HealthReport {
    Vsc(VscHealthReport),
    Sender(SenderHealthReport),
    Receiver(ReceiverHealthReport),
}

#[derive(Debug, Clone)]
pub enum VscHealthReport {}

#[derive(Debug, Clone)]
pub enum SenderHealthReport {}

#[derive(Debug, Clone)]
pub enum ReceiverHealthReport {}

#[derive(Debug, Clone)]
pub enum Stats {
    /// Virtual sound card stats need no aggregation and are reported as they are.
    Vsc(VscStatsReport),
    Tx(TxStats),
    Rx(RxStats),
    Playout(PoStats),
}

#[derive(Debug, Clone)]
pub enum TxStats {
    /// The configuration of the sender; reported once when it starts.
    Started(SenderConfig),
    PacketSent {
        ptime_frames: Frames,
        packet_size: usize,
        ingress_time: Frames,
        seq: Seq,
        /// The media clock right before and after sending, if it could be read.
        timing: Option<(Time, Time)>,
        /// What happened to the packet on each leg.
        legs: [Option<(Leg, SendOutcome)>; 2],
    },
    /// Packets that were too far ahead of the media clock to be sent, e.g. after a clock step.
    PacketsDiscarded(usize),
    /// Periods the audio side could not hand over because the sender thread was not ready.
    PeriodsRejected(usize),
    /// Packets could not be sent on a leg (`up == false`), or can be sent again.
    LegStatus { leg: Leg, up: bool },
}

/// What happened to a packet on one leg of a sender.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    Sent,
    /// The packet did not reach the network: the send buffer stayed full until it was given up, or
    /// the interface has no link.
    Dropped,
    /// The network stack rejected the packet (e.g. no route).
    Failed,
}

#[derive(Debug, Clone)]
pub enum RxStats {
    Started(ReceiverConfig, AudioBufferPointer),
    BufferUnderrun,
    InconsistentTimestamp(Leg),
    PacketReceived {
        leg: Leg,
        seq: Seq,
        payload_len: usize,
        /// The size of the whole RTP packet.
        packet_size: usize,
        ingress_time: Frames,
        playout_time: Frames,
        media_time_at_reception: Frames,
    },
    MalformedRtpPacket(Leg, String),
    TimeTravellingPacket {
        leg: Leg,
        sequence_number: Seq,
        ingress_time: Frames,
        media_time_at_reception: Frames,
    },
    Playout {
        ingress_time: Frames,
        latest_received_frame: Frames,
    },
    Stopped,
    MediaClockOffsetChanged(Frames, u32),
    PacketFromWrongSender(Leg, IpAddr),
    Muted(bool),
    /// A leg started (`up`) or stopped delivering packets.
    LegStatus {
        leg: Leg,
        up: bool,
    },
}

#[derive(Debug, Clone)]
pub enum PoStats {
    BufferUnderrun,
}

#[derive(Debug, Clone)]
struct MonitoringParent(mpsc::Sender<(MonitoringEvent, String)>);

impl MonitoringParent {
    fn child(&self, id: String) -> Monitoring {
        let (child, start) = self.deferred_child(id);
        spawn(start);
        child
    }

    fn deferred_child(&self, id: String) -> (Monitoring, impl Future<Output = ()> + 'static) {
        let (tx, mut rx) = mpsc::channel(1024);
        let parent_tx = self.0.clone();
        let parent = MonitoringParent(parent_tx.clone());
        let start = async move {
            while let Some(evt) = rx.recv().await {
                if parent_tx.send((evt, id.clone())).await.is_err() {
                    break;
                }
            }
        };
        (Monitoring { parent, tx }, start)
    }
}

#[derive(Debug, Clone)]
pub struct Monitoring {
    parent: MonitoringParent,
    tx: mpsc::Sender<MonitoringEvent>,
}

impl Monitoring {
    /// A monitoring handle whose events go nowhere, for unit tests.
    #[cfg(test)]
    pub(crate) fn disconnected() -> Self {
        let (parent_tx, _) = mpsc::channel(1);
        let (tx, _) = mpsc::channel(1);
        Monitoring {
            parent: MonitoringParent(parent_tx),
            tx,
        }
    }

    pub fn child(&self, id: String) -> Monitoring {
        self.parent.child(id)
    }

    pub fn vsc_state(&self, state: VscState) {
        self.tx
            .try_send(MonitoringEvent::State(StateEvent::Vsc(state)))
            .ok();
    }

    pub fn sender_state(&self, state: SenderState) {
        self.tx
            .try_send(MonitoringEvent::State(StateEvent::Sender(state)))
            .ok();
    }

    pub fn receiver_state(&self, state: ReceiverState) {
        self.tx
            .try_send(MonitoringEvent::State(StateEvent::Receiver(state)))
            .ok();
    }

    pub fn vsc_stats(&self, stats: VscStatsReport) {
        if let Err(TrySendError::Full(_)) =
            self.tx.try_send(MonitoringEvent::Stats(Stats::Vsc(stats)))
        {
            warn!("Dropping virtual sound card stats, buffer is full!");
        }
    }

    pub fn sender_stats(&self, stats: TxStats) {
        if let Err(TrySendError::Full(_)) =
            self.tx.try_send(MonitoringEvent::Stats(Stats::Tx(stats)))
        {
            warn!("Dropping sender stats, buffer is full!");
        }
    }

    pub fn receiver_stats(&self, stats: RxStats) {
        if let Err(TrySendError::Full(_)) =
            self.tx.try_send(MonitoringEvent::Stats(Stats::Rx(stats)))
        {
            warn!("Dropping receiver stats, buffer is full!");
        }
    }

    pub fn playout_stats(&self, stats: PoStats) {
        if let Err(TrySendError::Full(_)) = self
            .tx
            .try_send(MonitoringEvent::Stats(Stats::Playout(stats)))
        {
            warn!("Dropping playout stats, buffer is full!");
        }
    }
}

pub fn start_monitoring_service(
    root_id: String,
    subsys: &Subsystem,
    backend: MonitoringBackend,
) -> ChildAppResult<Monitoring> {
    let (mon_tx, mon_rx) = mpsc::channel::<(MonitoringEvent, String)>(1024);

    let client_name = root_id.clone();

    let parent = MonitoringParent(mon_tx);

    let (child, start) = parent.deferred_child(root_id);

    monitoring(client_name, mon_rx, start, subsys, backend)?;

    Ok(child)
}

fn monitoring(
    client_name: String,
    mon_rx: mpsc::Receiver<(MonitoringEvent, String)>,
    start: impl Future<Output = ()> + Send + 'static,
    subsys: &Subsystem,
    backend: MonitoringBackend,
) -> ChildAppResult<()> {
    let name = format!("{client_name}-monitoring");

    let (stats_tx, stats_rx) = mpsc::channel::<Report>(1024);
    let (observ_tx, observ_rx) = broadcast::channel::<Report>(1024);
    // subscribed before anything is sent, so the log sees every report
    let log_rx = observ_tx.subscribe();

    let stats = async |s| stats(s, mon_rx, stats_tx).await;
    let health = async |s| health(s, stats_rx, observ_tx).await;
    let log = async |s| backend::log_events(s, log_rx).await;
    let publishes = backend.publishes();
    let observability = async |s| backend.run(s, client_name, observ_rx).await;

    subsys.spawn(name, async move |s: Subsystem| {
        spawn(start);
        s.spawn("stats", stats);
        s.spawn("health", health);
        s.spawn("log", log);
        if publishes {
            s.spawn("observability", observability);
        }
        s.shutdown_requested().await;
        Ok::<(), ChildAppError>(())
    });

    Ok(())
}
