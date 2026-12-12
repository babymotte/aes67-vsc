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

mod health;
mod observability;
mod stats;

use crate::{
    buffer::AudioBufferPointer,
    error::{ChildAppError, ChildAppResult},
    formats::{Frames, MilliSeconds},
    monitoring::{health::health, observability::observability, stats::stats},
    receiver::config::ReceiverConfig,
    sender::config::SenderConfig,
    time::Time,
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
use worterbuch_client::Worterbuch;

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
        config: ReceiverConfig,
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
pub enum VscStatsReport {}

#[derive(Debug, Clone)]
pub enum SenderStatsReport {
    PacketTimeChanged {
        sender: String,
        ptime_frames: u64,
        packet_size: usize,
    },
}

#[derive(Debug, Clone)]
pub enum ReceiverStatsReport {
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
    LostPackets {
        receiver: String,
        lost_packets: usize,
        timestamp: SystemTime,
    },
    LatePackets {
        receiver: String,
        late_packets: usize,
        timestamp: SystemTime,
    },
    Muted {
        receiver: String,
        muted: bool,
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
    Tx(TxStats),
    Rx(RxStats),
    Playout(PoStats),
}

#[derive(Debug, Clone)]
pub enum TxStats {
    BufferOverflow,
    PacketSent {
        ptime_frames: Frames,
        packet_size: usize,
        ingress_time: Frames,
        seq: Seq,
        pre_send: Time,
        post_send: Time,
    },
}

#[derive(Debug, Clone)]
pub enum RxStats {
    Started(ReceiverConfig, AudioBufferPointer),
    BufferUnderrun,
    InconsistentTimestamp,
    PacketReceived {
        seq: Seq,
        payload_len: usize,
        ingress_time: Frames,
        playout_time: Frames,
        media_time_at_reception: Frames,
    },
    OutOfOrderPacket {
        expected_timestamp: Frames,
        expected_sequence_number: Seq,
        actual_sequence_number: Seq,
    },
    MalformedRtpPacket(String),
    TimeTravellingPacket {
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
    PacketFromWrongSender(IpAddr),
    Muted(bool),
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
    worterbuch_client: Worterbuch,
) -> ChildAppResult<Monitoring> {
    let (mon_tx, mon_rx) = mpsc::channel::<(MonitoringEvent, String)>(1024);

    let client_name = root_id.clone();

    let parent = MonitoringParent(mon_tx);

    let (child, start) = parent.deferred_child(root_id);

    monitoring(client_name, mon_rx, start, subsys, worterbuch_client)?;

    Ok(child)
}

fn monitoring(
    client_name: String,
    mon_rx: mpsc::Receiver<(MonitoringEvent, String)>,
    start: impl Future<Output = ()> + Send + 'static,
    subsys: &Subsystem,
    worterbuch_client: Worterbuch,
) -> ChildAppResult<()> {
    #[cfg(feature = "tokio-metrics")]
    let app_id = client_name.clone();
    let name = format!("{client_name}-monitoring");

    let (stats_tx, stats_rx) = mpsc::channel::<Report>(1024);
    let (observ_tx, observ_rx) = broadcast::channel::<Report>(1024);

    let stats = async |s| stats(s, mon_rx, stats_tx).await;
    let health = async |s| health(s, stats_rx, observ_tx).await;
    let wb = worterbuch_client.clone();
    let observability = async |s| observability(s, client_name, observ_rx, wb).await;

    subsys.spawn(name, async move |s: Subsystem| {
        spawn(start);
        s.spawn("stats", stats);
        s.spawn("health", health);
        s.spawn("observability", observability);
        s.shutdown_requested().await;
        Ok::<(), ChildAppError>(())
    });

    Ok(())
}
