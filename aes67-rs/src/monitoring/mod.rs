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
mod queue;
mod stats;

pub use backend::MonitoringBackend;
#[cfg(test)]
pub(crate) use queue::EventReceiver;

use crate::{
    buffer::AudioBufferPointer,
    error::{ChildAppError, ChildAppResult},
    formats::{Frames, FramesPerSecond, MilliSeconds},
    legs::Leg,
    monitoring::{
        health::health,
        queue::{EventSender, Full, event_queue},
        stats::stats,
    },
    receiver::config::ReceiverConfig,
    sender::config::SenderConfig,
    time::{ClockSource, MILLIS_PER_SEC_F, PhcStatus, PtpStatus, Time},
};
use rtp_rs::Seq;
use serde::Serialize;
use std::{
    net::IpAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};
use tokio::{
    spawn,
    sync::{broadcast, mpsc},
};
use tosub::Subsystem;
use tracing::debug;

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
    /// The running sender has a new configuration; its audio format is the same.
    Updated {
        id: String,
        config: SenderConfig,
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
    /// The running receiver has a new configuration; its audio format is the same.
    Updated {
        id: String,
        config: Box<ReceiverConfig>,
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

/// A duration in media time that may be negative, e.g. the delay of a packet that arrived before its
/// timestamp.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Delay {
    pub frames: i64,
    pub millis: MilliSeconds,
}

impl Delay {
    pub fn from_frames(frames: i64, sample_rate: FramesPerSecond) -> Self {
        Delay {
            frames,
            millis: (frames as f64 * MILLIS_PER_SEC_F as f64 / sample_rate as f64) as MilliSeconds,
        }
    }
}

/// The difference in arrival time between the two copies of a packet of a redundant stream. Positive
/// if the secondary leg's copy arrives later than the primary one.
pub type Skew = Delay;

/// A receiver of a sender's stream, as its RTCP receiver reports describe it.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RtcpReceiver {
    pub ssrc: u32,
    /// The receiver's canonical name (RTCP SDES CNAME), once it has sent one.
    pub cname: Option<String>,
    /// Where the receiver's reports come from.
    pub address: IpAddr,
    /// The fraction of packets lost between the receiver's last two reports, from 0 to 1.
    pub fraction_lost: f32,
    /// The packets lost since the receiver started receiving; negative if it received duplicates.
    pub cumulative_lost: i32,
    /// Interarrival jitter.
    pub jitter_ms: f32,
    /// The round trip time between the sender and the receiver, once the receiver has received a
    /// sender report.
    pub round_trip_ms: Option<f32>,
}

/// The sender of a receiver's stream, as its RTCP packets describe it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RtcpSender {
    pub ssrc: u32,
    /// The sender's canonical name (RTCP SDES CNAME), once it has sent one.
    pub cname: Option<String>,
    /// Whether the sender has ended the stream (RTCP BYE) and not sent a report since.
    pub ended: bool,
}

#[derive(Debug, Clone)]
pub enum VscStatsReport {
    /// What the media clock follows; reported once when the virtual sound card starts.
    ClockSource(ClockSource),
    /// The status of the PHCs the media clock follows, if it follows PHCs.
    PhcStatus(Box<PhcStatus>),
    /// The status of the internal PTP client, if the media clock follows it.
    PtpStatus(Box<PtpStatus>),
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
    /// A receiver sent an RTCP receiver report about one leg of the stream.
    RtcpReceiver {
        sender: String,
        leg: Leg,
        receiver: RtcpReceiver,
    },
    /// A receiver left (RTCP BYE) or has not sent RTCP for a while.
    RtcpReceiverGone { sender: String, leg: Leg, ssrc: u32 },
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

/// How many packets of a stream arrived with which delay since `started`: the time from a packet's
/// timestamp to its arrival. Of redundant streams, the copy that arrives first counts.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DelayHistogram {
    /// Changes when counting starts over, e.g. for a different source.
    #[serde(with = "serde_millis")]
    pub started: SystemTime,
    /// The width of a bin in ms. Bin `i` holds the delays above `i * bin_ms`, up to and including
    /// `(i + 1) * bin_ms`; the first one also those of 0.
    pub bin_ms: f64,
    /// Index and packet count of the bins that are not empty.
    pub bins: Vec<(usize, u64)>,
    /// Packets that arrived before their timestamps.
    pub early: u64,
    /// Packets with a delay beyond the last bin.
    pub beyond: u64,
    /// Packets that were received, but could not be measured because monitoring was overloaded.
    pub unmeasured: u64,
    /// The sum of all delays, for the average.
    pub sum_ms: f64,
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
    /// The average time from a packet's timestamp to its arrival, over the last reporting interval.
    /// Negative if packets arrive before their timestamps, i.e. the sender's clock or timestamps are
    /// ahead of the local media clock.
    Delay {
        receiver: String,
        delay: Delay,
    },
    /// The delays of all packets so far.
    DelayHistogram {
        receiver: String,
        histogram: DelayHistogram,
    },
    /// The average delay minus the packet time: the time from when the last frame of a packet was
    /// sampled to its arrival, over the last reporting interval. Includes the sender's latency.
    NetworkDelay {
        receiver: String,
        delay: Delay,
    },
    /// The smallest link offset that would recently (over the last ten reporting intervals) have been
    /// enough for every playout, and for no packet to count as late.
    RequiredLinkOffset {
        receiver: String,
        link_offset: Delay,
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
    /// The total number of packets discarded so far because they were no valid RTP packets, or their
    /// timestamps did not continue the stream.
    InvalidPackets {
        receiver: String,
        invalid_packets: usize,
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
    /// What the sender's RTCP packets on one leg tell about it changed.
    RtcpSender {
        receiver: String,
        leg: Leg,
        sender: RtcpSender,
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
    /// A receiver sent an RTCP receiver report about one leg of the stream.
    RtcpReceiver { leg: Leg, receiver: RtcpReceiver },
    /// A receiver left (RTCP BYE) or has not sent RTCP for a while.
    RtcpReceiverGone { leg: Leg, ssrc: u32 },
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
    /// The receiver has a new configuration, e.g. a different source.
    Reconfigured(ReceiverConfig),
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
    /// This many received packets were not reported, because the event buffer was full.
    PacketsUnmeasured(u64),
    MalformedRtpPacket(Leg, String),
    TimeTravellingPacket {
        leg: Leg,
        sequence_number: Seq,
        ingress_time: Frames,
        media_time_at_reception: Frames,
    },
    /// Frames were read for playout, or some of them were missing: then the latest received frame is
    /// before the last one requested.
    Playout {
        ingress_time: Frames,
        buffer_size: usize,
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
    /// What the sender's RTCP packets on one leg tell about it changed.
    RtcpSender {
        leg: Leg,
        sender: RtcpSender,
    },
}

#[derive(Debug, Clone)]
pub enum PoStats {
    BufferUnderrun,
}

/// How many events of a stream can wait for the monitoring, which runs on a normal thread and may have to
/// wait for its turn when the CPUs are busy. With the most events a stream can cause, at the smallest packet
/// time on two legs, that is around 100 ms.
const EVENT_QUEUE_CAPACITY: usize = 2048;

#[derive(Debug, Clone)]
struct MonitoringParent(mpsc::Sender<(MonitoringEvent, String)>);

impl MonitoringParent {
    fn child(&self, id: String) -> Monitoring {
        let (child, start) = self.deferred_child(id);
        spawn(start);
        child
    }

    fn deferred_child(&self, id: String) -> (Monitoring, impl Future<Output = ()> + 'static) {
        let (tx, mut rx) = event_queue(EVENT_QUEUE_CAPACITY);
        let parent_tx = self.0.clone();
        let parent = MonitoringParent(parent_tx.clone());
        let start = async move {
            while let Some(evt) = rx.recv().await {
                if parent_tx.send((evt, id.clone())).await.is_err() {
                    break;
                }
            }
        };
        (Monitoring::new(parent, tx), start)
    }
}

/// Reports events to the monitoring. Reporting never waits for another thread, so real-time threads can do
/// it; if the monitoring does not keep up, events are dropped.
#[derive(Debug, Clone)]
pub struct Monitoring {
    parent: MonitoringParent,
    tx: EventSender<MonitoringEvent>,
    /// Received packets whose events were dropped and that have not been reported as such yet.
    unmeasured_packets: Arc<AtomicU64>,
}

impl Monitoring {
    fn new(parent: MonitoringParent, tx: EventSender<MonitoringEvent>) -> Self {
        Monitoring {
            parent,
            tx,
            unmeasured_packets: Arc::default(),
        }
    }

    /// A monitoring handle whose events go nowhere, e.g. for unit tests.
    pub fn disconnected() -> Self {
        let (parent_tx, _) = mpsc::channel(1);
        let (tx, _) = event_queue(2);
        Monitoring::new(MonitoringParent(parent_tx), tx)
    }

    /// A monitoring handle whose events can be read from the returned receiver, for unit tests.
    #[cfg(test)]
    pub(crate) fn channel() -> (Self, EventReceiver<MonitoringEvent>) {
        let (parent_tx, _) = mpsc::channel(1);
        let (tx, rx) = event_queue(1024);
        let monitoring = Monitoring::new(MonitoringParent(parent_tx), tx);
        (monitoring, rx)
    }

    pub fn child(&self, id: String) -> Monitoring {
        self.parent.child(id)
    }

    pub fn vsc_state(&self, state: VscState) {
        self.tx
            .send(MonitoringEvent::State(StateEvent::Vsc(state)))
            .ok();
    }

    pub fn sender_state(&self, state: SenderState) {
        self.tx
            .send(MonitoringEvent::State(StateEvent::Sender(state)))
            .ok();
    }

    pub fn receiver_state(&self, state: ReceiverState) {
        self.tx
            .send(MonitoringEvent::State(StateEvent::Receiver(state)))
            .ok();
    }

    pub fn vsc_stats(&self, stats: VscStatsReport) {
        if let Err(Full) = self.tx.send(MonitoringEvent::Stats(Stats::Vsc(stats))) {
            debug!("Dropping virtual sound card stats, buffer is full.");
        }
    }

    pub fn sender_stats(&self, stats: TxStats) {
        if let Err(Full) = self.tx.send(MonitoringEvent::Stats(Stats::Tx(stats))) {
            debug!("Dropping sender stats, buffer is full.");
        }
    }

    pub fn receiver_stats(&self, stats: RxStats) {
        self.report_unmeasured_packets();
        let is_packet = matches!(stats, RxStats::PacketReceived { .. });
        if let Err(Full) = self.tx.send(MonitoringEvent::Stats(Stats::Rx(stats))) {
            debug!("Dropping receiver stats, buffer is full.");
            if is_packet {
                self.unmeasured_packets.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Catch up on reporting dropped packet events, once there is space in the buffer again.
    fn report_unmeasured_packets(&self) {
        if self.unmeasured_packets.load(Ordering::Relaxed) == 0 {
            return;
        }
        let packets = self.unmeasured_packets.swap(0, Ordering::Relaxed);
        if packets == 0 {
            return;
        }
        let event = MonitoringEvent::Stats(Stats::Rx(RxStats::PacketsUnmeasured(packets)));
        if self.tx.send(event).is_err() {
            // still no space, keep them for the next time
            self.unmeasured_packets
                .fetch_add(packets, Ordering::Relaxed);
        }
    }

    pub fn playout_stats(&self, stats: PoStats) {
        if let Err(Full) = self.tx.send(MonitoringEvent::Stats(Stats::Playout(stats))) {
            debug!("Dropping playout stats, buffer is full.");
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

#[cfg(test)]
mod test {
    use super::*;

    /// The queues are allocated for every stream.
    #[test]
    fn event_queues_stay_small() {
        let size = size_of::<MonitoringEvent>();
        assert!(size <= 256, "an event takes {size} bytes");
    }

    #[test]
    fn dropped_packet_events_are_reported_once_there_is_space() {
        let (parent_tx, _) = mpsc::channel(1);
        let (tx, mut rx) = event_queue(2);
        let monitoring = Monitoring::new(MonitoringParent(parent_tx), tx);
        let packet = || RxStats::PacketReceived {
            leg: Leg::Primary,
            seq: 0.into(),
            payload_len: 288,
            packet_size: 300,
            ingress_time: 0,
            playout_time: 192,
            media_time_at_reception: 50,
        };
        for _ in 0..5 {
            monitoring.receiver_stats(packet());
        }
        // only packets count
        monitoring.receiver_stats(RxStats::BufferUnderrun);
        while rx.try_recv().is_some() {}

        monitoring.receiver_stats(packet());
        assert!(matches!(
            rx.try_recv(),
            Some(MonitoringEvent::Stats(Stats::Rx(
                RxStats::PacketsUnmeasured(3)
            )))
        ));
        assert!(matches!(
            rx.try_recv(),
            Some(MonitoringEvent::Stats(Stats::Rx(
                RxStats::PacketReceived { .. }
            )))
        ));
        assert!(rx.try_recv().is_none());
    }
}
