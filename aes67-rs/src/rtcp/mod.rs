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

//! RTCP (RFC 3550) for senders and receivers.
//!
//! AES67 streams don't depend on RTCP: timing comes from PTP and the SDP. It is used for monitoring:
//! receivers report how well they receive a stream, which lets a sender see who receives it, and BYE
//! tells receivers that a stream was ended on purpose.
//!
//! RTCP runs in a task of its own per sender or receiver, on the RTP port + 1 of each leg, never on the
//! threads that send or receive audio. Those only update counters, see [`stats`].

pub mod packet;
pub(crate) mod stats;

use crate::{
    error::ConfigResult,
    legs::{Leg, Legs},
    monitoring::{Monitoring, RtcpReceiver, RtcpSender, RxStats, TxStats},
    rtcp::{
        packet::{ReportBlock, RtcpPacket, SenderInfo, parse_compound, write_compound},
        stats::{ReportState, SenderCounters, SourceStats},
    },
    socket::{DEFAULT_MULTICAST_TTL, create_rtcp_socket},
    time::{Clock, MediaClock, Timestamp},
    utils::{RepeatedErrorLog, U32_WRAP},
};
use pnet::datalink::NetworkInterface;
use std::{
    collections::HashMap,
    ffi::CStr,
    io,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    select,
    time::{Instant, sleep_until},
};
use tosub::Subsystem;
use tracing::{debug, info};

/// The average time between two reports. RFC 3550 scales this with the number of participants to keep
/// RTCP at 5 % of the session bandwidth; for audio streams with a handful of receivers, this minimum is
/// far below that.
const REPORT_INTERVAL: Duration = Duration::from_secs(5);
/// Participants not heard from for this many report intervals are considered gone (RFC 3550 6.3.5).
const TIMEOUT_INTERVALS: u32 = 5;
/// The largest RTCP packet that is received.
const MAX_PACKET_SIZE: usize = 1500;
/// Seconds from the NTP epoch (1900) to the Unix epoch (1970).
const NTP_UNIX_OFFSET: u64 = 2_208_988_800;

/// The RTCP port of a stream sent to `rtp_port`.
pub fn rtcp_port(rtp_port: u16) -> u16 {
    rtp_port.wrapping_add(1)
}

/// A timestamp in NTP format: seconds since 1900 in the upper 32 bits, the fraction in the lower ones.
pub fn ntp_timestamp(time: Timestamp) -> u64 {
    let seconds = time.seconds + NTP_UNIX_OFFSET;
    let fraction = ((time.nanos as u64) << 32) / 1_000_000_000;
    (seconds << 32) | fraction
}

/// The middle 32 bits of an NTP timestamp, in which reports refer to sender reports.
fn ntp_middle(ntp_timestamp: u64) -> u32 {
    (ntp_timestamp >> 16) as u32
}

/// A duration in 1/65536 seconds, the unit of RTCP's delay since the last sender report.
fn to_rtcp_units(duration: Duration) -> u32 {
    (duration.as_secs_f64() * 65536.0).min(u32::MAX as f64) as u32
}

/// The canonical name of this participant, the same for all its streams: `<app>@<host>`.
pub fn cname(app_id: &str) -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is valid for its length, gethostname null-terminates within it on success
    let host = if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } == 0 {
        CStr::from_bytes_until_nul(&buf)
            .ok()
            .and_then(|it| it.to_str().ok())
            .unwrap_or("localhost")
            .to_owned()
    } else {
        "localhost".to_owned()
    };
    format!("{app_id}@{host}")
}

/// Randomize a report interval to between half and one and a half of it, so that participants don't
/// synchronize (RFC 3550 6.3.1). The first interval is halved.
fn randomized_interval(interval: Duration, first: bool) -> Duration {
    let base = if first { interval / 2 } else { interval };
    base.mul_f64(0.5 + rand::random::<f64>())
}

/// The RTCP socket of one leg.
pub(crate) struct RtcpLeg {
    leg: Leg,
    socket: UdpSocket,
    destination: SocketAddr,
    /// Unicast receivers send their reports to wherever the sender's RTCP comes from.
    follow_peer: bool,
    send_errors: RepeatedErrorLog,
}

impl RtcpLeg {
    /// The RTCP socket of a leg of a sender that sends RTP to `rtp_target`. Multicast reports are sent
    /// with the stream's TTL, so that they reach as far as the stream.
    pub(crate) fn for_sender(
        leg: Leg,
        rtp_target: SocketAddr,
        nic: NetworkInterface,
        multicast_ttl: u8,
    ) -> ConfigResult<Self> {
        let destination = SocketAddr::new(rtp_target.ip(), rtcp_port(rtp_target.port()));
        let bind = if rtp_target.ip().is_multicast() {
            // receivers send their reports to the group
            destination
        } else {
            // receivers send their reports back to where the sender reports come from
            let any = match rtp_target.ip() {
                IpAddr::V4(_) => IpAddr::from([0u8; 4]),
                IpAddr::V6(_) => IpAddr::from([0u16; 8]),
            };
            SocketAddr::new(any, destination.port())
        };
        Self::open(leg, bind, destination, false, nic, multicast_ttl)
    }

    /// The RTCP socket of a leg of a receiver that receives RTP on `rtp_source` from `origin_ip`. RTCP
    /// uses `port`, if given, otherwise the RTP port + 1. Multicast reports are sent with
    /// [`DEFAULT_MULTICAST_TTL`], the TTL senders announce unless configured otherwise.
    pub(crate) fn for_receiver(
        leg: Leg,
        rtp_source: SocketAddr,
        origin_ip: IpAddr,
        port: Option<u16>,
        nic: NetworkInterface,
    ) -> ConfigResult<Self> {
        let port = port.unwrap_or(rtcp_port(rtp_source.port()));
        let bind = SocketAddr::new(rtp_source.ip(), port);
        if rtp_source.ip().is_multicast() {
            Self::open(leg, bind, bind, false, nic, DEFAULT_MULTICAST_TTL)
        } else {
            let destination = SocketAddr::new(origin_ip, bind.port());
            Self::open(leg, bind, destination, true, nic, DEFAULT_MULTICAST_TTL)
        }
    }

    fn open(
        leg: Leg,
        bind: SocketAddr,
        destination: SocketAddr,
        follow_peer: bool,
        nic: NetworkInterface,
        multicast_ttl: u8,
    ) -> ConfigResult<Self> {
        let socket = UdpSocket::from_std(create_rtcp_socket(bind, nic, multicast_ttl)?)?;
        Ok(RtcpLeg {
            leg,
            socket,
            destination,
            follow_peer,
            send_errors: RepeatedErrorLog::default(),
        })
    }

    async fn send(&mut self, packets: &[RtcpPacket]) {
        // a unicast receiver of any sender doesn't know where to report to before it hears from it
        if self.destination.ip().is_unspecified() {
            return;
        }
        let data = write_compound(packets);
        match self.socket.send_to(&data, self.destination).await {
            Ok(_) => self.send_errors.ok("Sending RTCP packets"),
            Err(e) => self.send_errors.error(
                &format!("Could not send RTCP packet on {} leg", self.leg),
                &e,
            ),
        }
    }
}

/// One side of an RTCP session: what it sends and how it handles what it receives.
pub(crate) trait Participant: Send + 'static {
    /// The compound packet to send on a leg at each report interval.
    fn report(&mut self, leg: Leg) -> Vec<RtcpPacket>;
    /// The compound packet to send on a leg when leaving the session.
    fn bye(&mut self, leg: Leg) -> Vec<RtcpPacket>;
    /// Handle the packets of a compound packet received on a leg. Returns whether they came from the
    /// sender of the stream.
    fn received(&mut self, leg: Leg, packets: Vec<RtcpPacket>, from: SocketAddr) -> bool;
    /// Called at each report interval, e.g. to drop participants that went silent.
    fn expire(&mut self) {}
}

enum Event {
    Shutdown,
    Report,
    Received(Leg, io::Result<(usize, SocketAddr)>),
}

async fn recv_from(leg: Option<&RtcpLeg>, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    match leg {
        Some(leg) => leg.socket.recv_from(buf).await,
        None => std::future::pending().await,
    }
}

/// Run the RTCP session of a sender or receiver until the subsystem is shut down, then leave it.
pub(crate) async fn run(subsys: Subsystem, legs: Legs<RtcpLeg>, participant: impl Participant) {
    run_with_interval(subsys, legs, participant, REPORT_INTERVAL).await;
}

async fn run_with_interval(
    subsys: Subsystem,
    mut legs: Legs<RtcpLeg>,
    mut participant: impl Participant,
    interval: Duration,
) {
    let mut primary_buf = [0u8; MAX_PACKET_SIZE];
    let mut secondary_buf = [0u8; MAX_PACKET_SIZE];
    let mut receive_errors = RepeatedErrorLog::default();
    let mut next_report = Instant::now() + randomized_interval(interval, true);

    loop {
        let event = select! {
            _ = subsys.shutdown_requested() => Event::Shutdown,
            _ = sleep_until(next_report) => Event::Report,
            res = recv_from(Some(&legs.primary), &mut primary_buf) => Event::Received(Leg::Primary, res),
            res = recv_from(legs.secondary.as_ref(), &mut secondary_buf) => Event::Received(Leg::Secondary, res),
        };

        match event {
            Event::Shutdown => {
                for leg in [Some(&mut legs.primary), legs.secondary.as_mut()]
                    .into_iter()
                    .flatten()
                {
                    let packets = participant.bye(leg.leg);
                    leg.send(&packets).await;
                }
                break;
            }
            Event::Report => {
                participant.expire();
                for leg in [Some(&mut legs.primary), legs.secondary.as_mut()]
                    .into_iter()
                    .flatten()
                {
                    let packets = participant.report(leg.leg);
                    leg.send(&packets).await;
                }
                next_report = Instant::now() + randomized_interval(interval, false);
            }
            Event::Received(leg, Ok((len, from))) => {
                receive_errors.ok("Receiving RTCP packets");
                let data = match leg {
                    Leg::Primary => &primary_buf[..len],
                    Leg::Secondary => &secondary_buf[..len],
                };
                let packets = match parse_compound(data) {
                    Ok(it) => it,
                    Err(e) => {
                        debug!("Ignoring malformed RTCP packet from {from} on {leg} leg: {e}");
                        continue;
                    }
                };
                let from_sender = participant.received(leg, packets, from);
                if let Some(leg) = legs.get_mut(leg)
                    && from_sender
                    && leg.follow_peer
                {
                    leg.destination = from;
                }
            }
            Event::Received(leg, Err(e)) => {
                receive_errors.error(&format!("Could not receive RTCP packet on {leg} leg"), &e);
                // don't spin on persistent errors
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }

    info!("RTCP session ended.");
}

/// A receiver of the stream, as the sender sees it.
struct RemoteReceiver {
    cname: Option<String>,
    address: IpAddr,
    last_heard: Instant,
}

/// The sender side of an RTCP session: sends sender reports and collects the receivers' reports.
pub(crate) struct SenderParticipant {
    ssrc: u32,
    cname: String,
    counters: Arc<SenderCounters>,
    clock: Clock,
    clock_errors: RepeatedErrorLog,
    monitoring: Monitoring,
    receivers: HashMap<(Leg, u32), RemoteReceiver>,
}

impl SenderParticipant {
    pub(crate) fn new(
        ssrc: u32,
        cname: String,
        counters: Arc<SenderCounters>,
        clock: Clock,
        monitoring: Monitoring,
    ) -> Self {
        SenderParticipant {
            ssrc,
            cname,
            counters,
            clock,
            clock_errors: RepeatedErrorLog::default(),
            monitoring,
            receivers: HashMap::new(),
        }
    }

    fn sdes(&self) -> RtcpPacket {
        RtcpPacket::SourceDescription(vec![(self.ssrc, Some(self.cname.clone()))])
    }

    /// The round trip time to a receiver whose report refers to one of our sender reports.
    fn round_trip(&mut self, block: &ReportBlock) -> Option<Duration> {
        if block.last_sr == 0 {
            return None;
        }
        let now = ntp_middle(ntp_timestamp(self.clock.current_time().ok()?.ptp_time));
        let rtt = now
            .wrapping_sub(block.last_sr)
            .wrapping_sub(block.delay_since_last_sr);
        // a negative round trip time means the clock was stepped
        (rtt < 1 << 31).then(|| Duration::from_secs_f64(rtt as f64 / 65536.0))
    }

    fn report_receiver(&mut self, leg: Leg, ssrc: u32, block: &ReportBlock) {
        let round_trip = self.round_trip(block);
        let sample_rate = self.clock.sample_rate();
        let Some(receiver) = self.receivers.get(&(leg, ssrc)) else {
            return;
        };
        self.monitoring.sender_stats(TxStats::RtcpReceiver {
            leg,
            receiver: RtcpReceiver {
                ssrc,
                cname: receiver.cname.clone(),
                address: receiver.address,
                fraction_lost: block.fraction_lost as f32 / 256.0,
                cumulative_lost: block.cumulative_lost,
                jitter_ms: block.jitter as f32 * 1000.0 / sample_rate as f32,
                round_trip_ms: round_trip.map(|it| it.as_secs_f32() * 1000.0),
            },
        });
    }

    fn receiver_gone(&mut self, leg: Leg, ssrc: u32) {
        if let Some(receiver) = self.receivers.remove(&(leg, ssrc)) {
            info!(
                "RTCP receiver {ssrc:08x} at {} left {leg} leg.",
                receiver.address
            );
            self.monitoring
                .sender_stats(TxStats::RtcpReceiverGone { leg, ssrc });
        }
    }
}

impl Participant for SenderParticipant {
    fn report(&mut self, _leg: Leg) -> Vec<RtcpPacket> {
        let report = match self.clock.current_time() {
            Ok(time) => {
                self.clock_errors.ok("Media clock for RTCP");
                RtcpPacket::SenderReport {
                    ssrc: self.ssrc,
                    info: SenderInfo {
                        ntp_timestamp: ntp_timestamp(time.ptp_time),
                        rtp_timestamp: (time.media_time % U32_WRAP) as u32,
                        packet_count: self.counters.packets(),
                        octet_count: self.counters.octets(),
                    },
                    reports: vec![],
                }
            }
            Err(e) => {
                self.clock_errors
                    .error("Could not read media clock for RTCP sender report", &e);
                // without a clock, there is no sender report, but the session goes on
                RtcpPacket::ReceiverReport {
                    ssrc: self.ssrc,
                    reports: vec![],
                }
            }
        };
        vec![report, self.sdes()]
    }

    fn bye(&mut self, _leg: Leg) -> Vec<RtcpPacket> {
        vec![
            RtcpPacket::ReceiverReport {
                ssrc: self.ssrc,
                reports: vec![],
            },
            RtcpPacket::Bye {
                ssrcs: vec![self.ssrc],
                reason: None,
            },
        ]
    }

    fn received(&mut self, leg: Leg, packets: Vec<RtcpPacket>, from: SocketAddr) -> bool {
        let now = Instant::now();
        let mut reports = vec![];
        for packet in packets {
            match packet {
                RtcpPacket::SenderReport {
                    ssrc,
                    reports: blocks,
                    ..
                }
                | RtcpPacket::ReceiverReport {
                    ssrc,
                    reports: blocks,
                } => {
                    // our own reports come back through the multicast loop
                    if ssrc == self.ssrc {
                        continue;
                    }
                    if let Some(block) = blocks.into_iter().find(|it| it.ssrc == self.ssrc) {
                        let receiver = self.receivers.entry((leg, ssrc)).or_insert_with(|| {
                            info!(
                                "RTCP receiver {ssrc:08x} at {} reports on {leg} leg.",
                                from.ip()
                            );
                            RemoteReceiver {
                                cname: None,
                                address: from.ip(),
                                last_heard: now,
                            }
                        });
                        receiver.address = from.ip();
                        receiver.last_heard = now;
                        reports.push((ssrc, block));
                    }
                }
                RtcpPacket::SourceDescription(chunks) => {
                    for (ssrc, cname) in chunks {
                        if let Some(receiver) = self.receivers.get_mut(&(leg, ssrc)) {
                            receiver.last_heard = now;
                            if cname.is_some() {
                                receiver.cname = cname;
                            }
                        }
                    }
                }
                RtcpPacket::Bye { ssrcs, .. } => {
                    for ssrc in ssrcs {
                        self.receiver_gone(leg, ssrc);
                    }
                }
                RtcpPacket::Other { .. } => {}
            }
        }
        // after the SDES, so that the CNAME of a new receiver is reported right away
        for (ssrc, block) in reports {
            self.report_receiver(leg, ssrc, &block);
        }
        false
    }

    fn expire(&mut self) {
        let timeout = REPORT_INTERVAL * TIMEOUT_INTERVALS;
        let gone: Vec<_> = self
            .receivers
            .iter()
            .filter(|(_, it)| it.last_heard.elapsed() > timeout)
            .map(|(key, _)| *key)
            .collect();
        for (leg, ssrc) in gone {
            self.receiver_gone(leg, ssrc);
        }
    }
}

/// What a receiver knows about the sender on one leg.
#[derive(Default)]
struct SenderState {
    report: ReportState,
    /// The middle bits of the last sender report's NTP timestamp, and when it arrived.
    last_sr: Option<(u32, Instant)>,
    /// What was reported to monitoring last.
    reported: Option<RtcpSender>,
}

/// The receiver side of an RTCP session: sends receiver reports about the stream's sender and follows
/// what the sender reports.
pub(crate) struct ReceiverParticipant {
    ssrc: u32,
    cname: String,
    sources: Legs<Arc<SourceStats>>,
    senders: [SenderState; 2],
    monitoring: Monitoring,
}

impl ReceiverParticipant {
    pub(crate) fn new(
        ssrc: u32,
        cname: String,
        sources: Legs<Arc<SourceStats>>,
        monitoring: Monitoring,
    ) -> Self {
        ReceiverParticipant {
            ssrc,
            cname,
            sources,
            senders: Default::default(),
            monitoring,
        }
    }

    fn receiver_report(&mut self, leg: Leg) -> RtcpPacket {
        let state = &mut self.senders[leg.index()];
        let (last_sr, delay) = match state.last_sr {
            Some((last_sr, received)) => (last_sr, to_rtcp_units(received.elapsed())),
            None => (0, 0),
        };
        let reports = self
            .sources
            .get(leg)
            .and_then(|source| state.report.report(source, last_sr, delay))
            .into_iter()
            .collect();
        RtcpPacket::ReceiverReport {
            ssrc: self.ssrc,
            reports,
        }
    }
}

impl Participant for ReceiverParticipant {
    fn report(&mut self, leg: Leg) -> Vec<RtcpPacket> {
        vec![
            self.receiver_report(leg),
            RtcpPacket::SourceDescription(vec![(self.ssrc, Some(self.cname.clone()))]),
        ]
    }

    fn bye(&mut self, leg: Leg) -> Vec<RtcpPacket> {
        vec![
            self.receiver_report(leg),
            RtcpPacket::Bye {
                ssrcs: vec![self.ssrc],
                reason: None,
            },
        ]
    }

    fn received(&mut self, leg: Leg, packets: Vec<RtcpPacket>, _from: SocketAddr) -> bool {
        // the sender is the source of the RTP packets on this leg
        let Some(source) = self.sources.get(leg).and_then(|it| it.ssrc()) else {
            return false;
        };
        let state = &mut self.senders[leg.index()];
        let mut sender = state.reported.clone().unwrap_or(RtcpSender {
            ssrc: source,
            cname: None,
            ended: false,
        });
        if sender.ssrc != source {
            sender = RtcpSender {
                ssrc: source,
                cname: None,
                ended: false,
            };
        }

        let mut from_sender = false;
        for packet in packets {
            match packet {
                RtcpPacket::SenderReport { ssrc, info, .. } if ssrc == source => {
                    state.last_sr = Some((ntp_middle(info.ntp_timestamp), Instant::now()));
                    sender.ended = false;
                    from_sender = true;
                }
                RtcpPacket::SourceDescription(chunks) => {
                    for (ssrc, cname) in chunks {
                        if ssrc == source && cname.is_some() {
                            sender.cname = cname;
                            from_sender = true;
                        }
                    }
                }
                RtcpPacket::Bye { ssrcs, .. } if ssrcs.contains(&source) => {
                    sender.ended = true;
                    from_sender = true;
                }
                _ => {}
            }
        }

        if from_sender && state.reported.as_ref() != Some(&sender) {
            if sender.ended {
                info!(
                    "Sender {:08x} ended the stream on {leg} leg (RTCP BYE).",
                    sender.ssrc
                );
            }
            state.reported = Some(sender.clone());
            self.monitoring
                .receiver_stats(RxStats::RtcpSender { leg, sender });
        }
        from_sender
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{rtcp::stats::SourceTracker, time::UnixMediaClock};

    #[test]
    fn ntp_timestamps_count_from_1900() {
        let ntp = ntp_timestamp(Timestamp {
            seconds: 1,
            nanos: 500_000_000,
        });
        assert_eq!(ntp >> 32, NTP_UNIX_OFFSET + 1);
        assert_eq!(ntp & 0xffff_ffff, 1 << 31);
        assert_eq!(
            ntp_middle(ntp),
            ((NTP_UNIX_OFFSET + 1) as u32) << 16 | 0x8000
        );
    }

    #[test]
    fn report_intervals_are_randomized_around_the_interval() {
        for _ in 0..100 {
            let first = randomized_interval(REPORT_INTERVAL, true);
            assert!(first >= REPORT_INTERVAL / 4 && first <= REPORT_INTERVAL * 3 / 4);
            let next = randomized_interval(REPORT_INTERVAL, false);
            assert!(next >= REPORT_INTERVAL / 2 && next <= REPORT_INTERVAL * 3 / 2);
        }
    }

    #[test]
    fn cname_names_the_app_and_host() {
        let cname = cname("aes67-vsc");
        assert!(cname.starts_with("aes67-vsc@"), "{cname}");
        assert!(cname.len() > "aes67-vsc@".len());
    }

    fn receiver_participant() -> (ReceiverParticipant, SourceTracker) {
        let source = Arc::new(SourceStats::default());
        let participant = ReceiverParticipant::new(
            1,
            "rx@host".to_owned(),
            Legs::single(source.clone()),
            Monitoring::disconnected(),
        );
        (participant, SourceTracker::new(source))
    }

    fn from() -> SocketAddr {
        ([192, 168, 1, 2], 5005).into()
    }

    #[test]
    fn receiver_reports_on_the_source_and_its_last_sender_report() {
        let (mut participant, mut tracker) = receiver_participant();

        // nothing received yet: an empty report, and the SDES
        let packets = participant.report(Leg::Primary);
        assert_eq!(
            packets[0],
            RtcpPacket::ReceiverReport {
                ssrc: 1,
                reports: vec![]
            }
        );
        assert_eq!(
            packets[1],
            RtcpPacket::SourceDescription(vec![(1, Some("rx@host".to_owned()))])
        );

        for seq in [10, 11, 13] {
            tracker.packet_received(99, seq, 0);
        }
        let ntp = 0x1234_5678_9abc_def0;
        let from_sender = participant.received(
            Leg::Primary,
            vec![RtcpPacket::SenderReport {
                ssrc: 99,
                info: SenderInfo {
                    ntp_timestamp: ntp,
                    ..Default::default()
                },
                reports: vec![],
            }],
            from(),
        );
        assert!(from_sender);

        match &participant.report(Leg::Primary)[0] {
            RtcpPacket::ReceiverReport { ssrc: 1, reports } => {
                assert_eq!(reports.len(), 1);
                assert_eq!(reports[0].ssrc, 99);
                assert_eq!(reports[0].cumulative_lost, 1);
                assert_eq!(reports[0].extended_highest_seq, 13);
                assert_eq!(reports[0].last_sr, 0x5678_9abc);
                // just received
                assert!(reports[0].delay_since_last_sr < 65536 / 10);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn receiver_ignores_packets_of_others() {
        let (mut participant, mut tracker) = receiver_participant();
        tracker.packet_received(99, 1, 0);
        // another receiver's report
        let from_sender = participant.received(
            Leg::Primary,
            vec![
                RtcpPacket::ReceiverReport {
                    ssrc: 5,
                    reports: vec![],
                },
                RtcpPacket::Bye {
                    ssrcs: vec![5],
                    reason: None,
                },
            ],
            from(),
        );
        assert!(!from_sender);
        assert!(participant.senders[0].reported.is_none());
    }

    #[test]
    fn receiver_follows_the_senders_name_and_bye() {
        let (mut participant, mut tracker) = receiver_participant();
        tracker.packet_received(99, 1, 0);
        participant.received(
            Leg::Primary,
            vec![RtcpPacket::SourceDescription(vec![(
                99,
                Some("tx@host".to_owned()),
            )])],
            from(),
        );
        let reported = || participant.senders[0].reported.clone();
        assert_eq!(
            reported(),
            Some(RtcpSender {
                ssrc: 99,
                cname: Some("tx@host".to_owned()),
                ended: false
            })
        );

        participant.received(
            Leg::Primary,
            vec![RtcpPacket::Bye {
                ssrcs: vec![99],
                reason: None,
            }],
            from(),
        );
        assert!(
            participant.senders[0]
                .reported
                .as_ref()
                .expect("reported")
                .ended
        );

        // a new sender report means the stream is back
        participant.received(
            Leg::Primary,
            vec![RtcpPacket::SenderReport {
                ssrc: 99,
                info: SenderInfo::default(),
                reports: vec![],
            }],
            from(),
        );
        assert!(
            !participant.senders[0]
                .reported
                .as_ref()
                .expect("reported")
                .ended
        );
    }

    fn sender_participant() -> SenderParticipant {
        SenderParticipant::new(
            42,
            "tx@host".to_owned(),
            Arc::new(SenderCounters::default()),
            Clock::System(UnixMediaClock::system_clock(48_000)),
            Monitoring::disconnected(),
        )
    }

    fn block(ssrc: u32) -> ReportBlock {
        ReportBlock {
            ssrc,
            fraction_lost: 64,
            cumulative_lost: 3,
            jitter: 48,
            ..Default::default()
        }
    }

    #[test]
    fn sender_sends_sender_reports_with_its_counts() {
        let counters = Arc::new(SenderCounters::default());
        let mut participant = sender_participant();
        participant.counters = counters.clone();
        counters.packet_sent(288);
        counters.packet_sent(288);

        let packets = participant.report(Leg::Primary);
        match &packets[0] {
            RtcpPacket::SenderReport {
                ssrc,
                info,
                reports,
            } => {
                assert_eq!(*ssrc, 42);
                assert_eq!(info.packet_count, 2);
                assert_eq!(info.octet_count, 576);
                assert!(info.ntp_timestamp >> 32 > NTP_UNIX_OFFSET);
                assert!(reports.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(
            packets[1],
            RtcpPacket::SourceDescription(vec![(42, Some("tx@host".to_owned()))])
        );
    }

    #[test]
    fn sender_tracks_receivers_until_they_leave() {
        let mut participant = sender_participant();
        let rr = |ssrc, about| RtcpPacket::ReceiverReport {
            ssrc,
            reports: vec![block(about)],
        };

        // reports about other senders and our own packets are ignored
        participant.received(Leg::Primary, vec![rr(7, 43), rr(42, 42)], from());
        assert!(participant.receivers.is_empty());

        participant.received(
            Leg::Primary,
            vec![
                rr(7, 42),
                RtcpPacket::SourceDescription(vec![(7, Some("rx@host".to_owned()))]),
            ],
            from(),
        );
        let receiver = participant
            .receivers
            .get(&(Leg::Primary, 7))
            .expect("receiver known");
        assert_eq!(receiver.cname.as_deref(), Some("rx@host"));
        assert_eq!(receiver.address, from().ip());

        participant.received(
            Leg::Primary,
            vec![RtcpPacket::Bye {
                ssrcs: vec![7],
                reason: None,
            }],
            from(),
        );
        assert!(participant.receivers.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn silent_receivers_expire() {
        let mut participant = sender_participant();
        participant.received(
            Leg::Primary,
            vec![RtcpPacket::ReceiverReport {
                ssrc: 7,
                reports: vec![block(42)],
            }],
            from(),
        );
        tokio::time::advance(REPORT_INTERVAL * TIMEOUT_INTERVALS).await;
        participant.expire();
        assert_eq!(participant.receivers.len(), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        participant.expire();
        assert!(participant.receivers.is_empty());
    }

    #[test]
    fn round_trip_time_is_derived_from_the_last_sender_report() {
        let mut participant = sender_participant();
        let now = ntp_middle(ntp_timestamp(
            participant.clock.current_time().expect("clock").ptp_time,
        ));
        // the receiver got our report 30 ms ago and held it for 10 ms
        let answered = ReportBlock {
            last_sr: now.wrapping_sub(to_rtcp_units(Duration::from_millis(30))),
            delay_since_last_sr: to_rtcp_units(Duration::from_millis(10)),
            ..block(42)
        };
        let rtt = participant.round_trip(&answered).expect("round trip");
        assert!(
            rtt >= Duration::from_millis(19) && rtt < Duration::from_millis(25),
            "{rtt:?}"
        );
        assert_eq!(participant.round_trip(&block(42)), None);
    }

    /// A sender and a receiver session talking to each other over the loopback interface.
    #[tokio::test]
    async fn sender_and_receiver_exchange_reports_over_multicast() {
        let lo = pnet::datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let group: IpAddr = [239, 69, 251, 99].into();
        let rtp: SocketAddr = (group, 46_000).into();

        let sender_leg = RtcpLeg::for_sender(Leg::Primary, rtp, lo.clone(), DEFAULT_MULTICAST_TTL)
            .expect("sender leg");
        let mut receiver_leg =
            RtcpLeg::for_receiver(Leg::Primary, rtp, [127, 0, 0, 1].into(), None, lo)
                .expect("receiver leg");

        let source = Arc::new(SourceStats::default());
        let mut tracker = SourceTracker::new(source.clone());
        tracker.packet_received(42, 1, 0);
        let mut receiver = ReceiverParticipant::new(
            7,
            "rx@host".to_owned(),
            Legs::single(source),
            Monitoring::disconnected(),
        );
        let mut sender = sender_participant();

        // the receiver reports to the group, where the sender receives the report
        receiver_leg.send(&receiver.report(Leg::Primary)).await;
        let mut buf = [0u8; MAX_PACKET_SIZE];
        let (len, from) = tokio::time::timeout(
            Duration::from_secs(1),
            sender_leg.socket.recv_from(&mut buf),
        )
        .await
        .expect("report received")
        .expect("receivable");
        let packets = parse_compound(&buf[..len]).expect("valid");
        sender.received(Leg::Primary, packets, from);
        let remote = sender
            .receivers
            .get(&(Leg::Primary, 7))
            .expect("receiver known");
        assert_eq!(remote.cname.as_deref(), Some("rx@host"));
    }

    /// The next monitoring event `f` picks, waiting at most two seconds.
    async fn next_event<T>(
        rx: &mut crate::monitoring::EventReceiver<crate::monitoring::MonitoringEvent>,
        f: impl Fn(crate::monitoring::MonitoringEvent) -> Option<T>,
    ) -> T {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(it) = f(rx.recv().await.expect("monitoring open")) {
                    break it;
                }
            }
        })
        .await
        .expect("event reported")
    }

    /// A sender and a receiver session running against each other over the loopback interface, until
    /// the receiver leaves.
    #[tokio::test]
    async fn sessions_report_to_each_other_and_say_goodbye() {
        use crate::monitoring::{MonitoringEvent, Stats};

        let lo = pnet::datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let rtp: SocketAddr = ([239, 69, 251, 98], 46_010).into();
        let interval = Duration::from_millis(50);

        let (tx_monitoring, mut tx_events) = Monitoring::channel();
        let (rx_monitoring, mut rx_events) = Monitoring::channel();

        let mut sender = sender_participant();
        sender.monitoring = tx_monitoring;
        let sender_legs = Legs::single(
            RtcpLeg::for_sender(Leg::Primary, rtp, lo.clone(), DEFAULT_MULTICAST_TTL).expect("leg"),
        );

        let source = Arc::new(SourceStats::default());
        let mut tracker = SourceTracker::new(source.clone());
        tracker.packet_received(42, 1, 0);
        let receiver =
            ReceiverParticipant::new(7, "rx@host".to_owned(), Legs::single(source), rx_monitoring);
        let receiver_legs = Legs::single(
            RtcpLeg::for_receiver(Leg::Primary, rtp, [127, 0, 0, 1].into(), None, lo).expect("leg"),
        );

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                s.spawn("tx", async move |s: Subsystem| {
                    run_with_interval(s, sender_legs, sender, interval).await;
                    Ok::<(), miette::Report>(())
                });
                let rx = s
                    .spawn("rx", async move |s: Subsystem| {
                        run_with_interval(s, receiver_legs, receiver, interval).await;
                        Ok::<(), miette::Report>(())
                    })
                    .expect("spawned");

                let receiver = next_event(&mut tx_events, |event| match event {
                    MonitoringEvent::Stats(Stats::Tx(TxStats::RtcpReceiver { leg, receiver }))
                        if receiver.cname.is_some() =>
                    {
                        Some((leg, receiver))
                    }
                    _ => None,
                })
                .await;
                assert_eq!(receiver.0, Leg::Primary);
                assert_eq!(receiver.1.ssrc, 7);
                assert_eq!(receiver.1.cname.as_deref(), Some("rx@host"));

                let sender = next_event(&mut rx_events, |event| match event {
                    MonitoringEvent::Stats(Stats::Rx(RxStats::RtcpSender { sender, .. })) => {
                        Some(sender)
                    }
                    _ => None,
                })
                .await;
                assert_eq!(
                    sender,
                    RtcpSender {
                        ssrc: 42,
                        cname: Some("tx@host".to_owned()),
                        ended: false
                    }
                );

                // the receiver leaves, which the sender learns right away
                rx.request_local_shutdown();
                let gone = next_event(&mut tx_events, |event| match event {
                    MonitoringEvent::Stats(Stats::Tx(TxStats::RtcpReceiverGone {
                        ssrc, ..
                    })) => Some(ssrc),
                    _ => None,
                })
                .await;
                assert_eq!(gone, 7);

                done_tx.send(()).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        done_rx
            .try_recv()
            .expect("test body completed without panicking");
    }
}
