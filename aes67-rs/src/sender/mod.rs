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

pub mod api;
pub mod config;

use crate::{
    buffer::sender::{
        OutgoingPacketPointer, OutgoingPackets, SENDER_BUFFER_PHASES, SenderBufferConsumer,
        sender_buffer_channel,
    },
    config::Dscp,
    error::{ConfigError, SenderInternalError, SenderInternalResult, WrappedRtpPacketBuildError},
    formats::{Frames, frames_to_duration, rtp_header_len},
    legs::{Leg, Legs},
    monitoring::{Monitoring, SendOutcome},
    nic::link_up,
    rtcp::{self, RtcpLeg, SenderParticipant, cname, stats::SenderCounters},
    sender::{
        api::{SenderApi, SenderApiMessage},
        config::{SenderConfig, SenderLeg},
    },
    socket::{create_tx_socket_with_ttl, wait_writable},
    time::{Clock, MediaClock},
    utils::{RepeatedErrorLog, U32_WRAP, set_realtime_priority, sleep_precise},
};
use pnet::datalink::NetworkInterface;
use rtp_rs::{RtpPacketBuilder, Seq};
use std::{
    fmt, io,
    net::{SocketAddr, UdpSocket},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Instant,
};
use tokio::{
    select,
    sync::{mpsc, oneshot},
};
use tosub::Subsystem;
use tracing::{info, instrument, warn};

#[instrument(skip(monitoring, subsys, clock))]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_sender(
    app_id: String,
    id: String,
    label: String,
    nics: Legs<NetworkInterface>,
    dscp: Dscp,
    config: SenderConfig,
    monitoring: Monitoring,
    subsys: &Subsystem,
    clock: Clock,
) -> SenderInternalResult<(SenderApi, SenderControl)> {
    check_packet_size(&config)?;

    let sender_id = id.clone();
    let (api_tx, api_rx) = mpsc::channel(1024);
    let (update_tx, mut update_rx) = mpsc::channel::<SenderUpdateRequest>(16);
    let (tx, rx) = sender_buffer_channel(config.clone(), SENDER_BUFFER_PHASES);
    let rtcp_legs = if config.rtcp {
        Some(open_rtcp_legs(&config, nics.clone())?)
    } else {
        None
    };
    let legs = open_legs(&config, nics.clone(), dscp)?;
    let ssrc = rand::random();
    let counters = Arc::new(SenderCounters::default());
    // a weak sender, so the sender thread still notices when everyone else has let go of its API
    let thread_tx = api_tx.downgrade();

    let subsystem_name = id.clone();
    let subsystem = async move |s: Subsystem| {
        let rtcp = SenderRtcp {
            ssrc,
            cname: cname(&app_id),
            counters: counters.clone(),
            clock: clock.clone(),
            monitoring: monitoring.clone(),
        };
        let mut updater = SenderUpdater {
            nics,
            dscp,
            config: config.clone(),
            thread_tx,
            rtcp_session: rtcp_legs.and_then(|legs| rtcp.spawn(&s, legs)),
            rtcp,
        };

        let sender = Sender {
            id,
            label,
            config,
            api_rx,
            sequence_number: Seq::from(rand::random::<u16>()),
            rx,
            rtp_buffer: [0u8; 65536],
            legs,
            monitoring,
            ssrc,
            rtcp_counters: counters,
            clock,
        };

        let (tx, mut rx) = oneshot::channel();
        let exit = Arc::new(AtomicBool::new(false));
        let exit_clone = exit.clone();
        let sid = sender_id.clone();

        thread::Builder::new()
            .name(format!("sender {sid}"))
            .spawn(move || {
                set_realtime_priority();
                let res = sender.run(exit_clone);
                tx.send(res).ok();
                info!("Sender thread for '{}' stopped.", sid);
            })?;

        loop {
            select! {
                _ = s.shutdown_requested() => {
                    info!("Shutdown of sender '{}' requested via subsystem shutdown.", sender_id);
                    exit.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                res = &mut rx => {
                    s.request_local_shutdown();
                    return res?;
                }
                Some(request) = update_rx.recv() => {
                    let res = updater.update(&s, request.config, request.label).await;
                    if let Err(e) = &res {
                        warn!("Could not update sender '{}': {e}", sender_id);
                    }
                    request.done.send(res).ok();
                }
            }
        }
    };

    subsys.spawn(subsystem_name.clone(), subsystem);

    info!("Sender '{subsystem_name}' started successfully.");

    Ok((SenderApi::new(api_tx, tx), SenderControl { tx: update_tx }))
}

/// Changes the configuration of a running sender.
#[derive(Debug, Clone)]
pub(crate) struct SenderControl {
    tx: mpsc::Sender<SenderUpdateRequest>,
}

impl SenderControl {
    /// Apply a new configuration to the running sender without interrupting it. Everything but the
    /// audio format and the packet time can be changed; changing those fails with
    /// [`ConfigError::RestartRequired`] and leaves the sender as it is. So does any other error.
    ///
    /// The update has been queued when this returns, so updates are applied in the order of the calls. The
    /// returned future waits for the result; the sender takes a moment to pick the update up.
    pub(crate) async fn update(
        &self,
        config: SenderConfig,
        label: String,
    ) -> SenderInternalResult<impl Future<Output = SenderInternalResult<()>> + Send + use<>> {
        let (done, rx) = oneshot::channel();
        self.tx
            .send(SenderUpdateRequest {
                config,
                label,
                done,
            })
            .await
            .map_err(|_| SenderInternalError::SenderStopped)?;
        Ok(async move { rx.await.map_err(|_| SenderInternalError::SenderStopped)? })
    }
}

struct SenderUpdateRequest {
    config: SenderConfig,
    label: String,
    done: oneshot::Sender<SenderInternalResult<()>>,
}

/// What the sender thread changes when the sender is updated.
pub struct SenderUpdate {
    config: SenderConfig,
    label: String,
    /// The sockets of the new destinations, `None` if they did not change.
    legs: Option<Legs<SenderLegState>>,
    done: oneshot::Sender<()>,
}

impl fmt::Debug for SenderUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SenderUpdate")
            .field("config", &self.config)
            .field("label", &self.label)
            .field("new_legs", &self.legs.is_some())
            .finish()
    }
}

/// The RTCP session of a sender. Its identity stays the same when the session is restarted for a new
/// configuration.
struct SenderRtcp {
    ssrc: u32,
    cname: String,
    counters: Arc<SenderCounters>,
    clock: Clock,
    monitoring: Monitoring,
}

impl SenderRtcp {
    fn spawn(&self, s: &Subsystem, legs: Legs<RtcpLeg>) -> Option<Subsystem> {
        let participant = SenderParticipant::new(
            self.ssrc,
            self.cname.clone(),
            self.counters.clone(),
            self.clock.clone(),
            self.monitoring.clone(),
        );
        s.spawn("rtcp", async move |s: Subsystem| {
            rtcp::run(s, legs, participant).await;
            Ok::<(), SenderInternalError>(())
        })
    }
}

/// Carries out updates of a running sender: prepares everything that can fail, then hands it to the
/// sender thread.
struct SenderUpdater {
    nics: Legs<NetworkInterface>,
    dscp: Dscp,
    /// The configuration the sender currently runs with.
    config: SenderConfig,
    thread_tx: mpsc::WeakSender<SenderApiMessage>,
    rtcp: SenderRtcp,
    rtcp_session: Option<Subsystem>,
}

impl SenderUpdater {
    async fn update(
        &mut self,
        s: &Subsystem,
        config: SenderConfig,
        label: String,
    ) -> SenderInternalResult<()> {
        check_restartless_change(&self.config, &config)?;
        check_packet_size(&config)?;

        let sockets_changed = sockets_change(&self.config, &config);
        let legs = if sockets_changed {
            Some(open_legs(&config, self.nics.clone(), self.dscp)?)
        } else {
            None
        };

        let thread_tx = self
            .thread_tx
            .upgrade()
            .ok_or(SenderInternalError::SenderStopped)?;
        let (done, applied) = oneshot::channel();
        thread_tx
            .send(SenderApiMessage::Update(Box::new(SenderUpdate {
                config: config.clone(),
                label,
                legs,
                done,
            })))
            .await
            .map_err(|_| SenderInternalError::SenderStopped)?;
        applied
            .await
            .map_err(|_| SenderInternalError::SenderStopped)?;

        // RTCP sockets use the same destinations and multicast TTL as the stream's
        let restart_rtcp = config.rtcp != self.config.rtcp || (config.rtcp && sockets_changed);
        self.config = config;
        if restart_rtcp {
            self.restart_rtcp(s).await;
        }

        Ok(())
    }

    /// Stop the RTCP session (which says goodbye to the old destinations) and start a new one if RTCP is
    /// enabled. The old session's sockets must be closed first, the new ones may need the same ports.
    async fn restart_rtcp(&mut self, s: &Subsystem) {
        if let Some(session) = self.rtcp_session.take() {
            session.request_local_shutdown();
            session.join().await.ok();
        }
        if !self.config.rtcp {
            return;
        }
        // RTCP is auxiliary: the stream itself runs with its new configuration either way
        match open_rtcp_legs(&self.config, self.nics.clone()) {
            Ok(legs) => self.rtcp_session = self.rtcp.spawn(s, legs),
            Err(e) => warn!("Could not restart RTCP of sender: {e}"),
        }
    }
}

/// Changes of the audio format or the packet time need new buffers, which only a restart provides.
fn check_restartless_change(current: &SenderConfig, new: &SenderConfig) -> Result<(), ConfigError> {
    if current.audio_format != new.audio_format {
        return Err(ConfigError::RestartRequired("audio format"));
    }
    if current.packet_time.get() != new.packet_time.get() {
        return Err(ConfigError::RestartRequired("packet time"));
    }
    Ok(())
}

/// Whether the new configuration needs new sockets: the multicast TTL is a socket option.
fn sockets_change(current: &SenderConfig, new: &SenderConfig) -> bool {
    current.legs != new.legs || current.multicast_ttl != new.multicast_ttl
}

/// Open the sockets of all legs of the sender.
fn open_legs(
    config: &SenderConfig,
    nics: Legs<NetworkInterface>,
    dscp: Dscp,
) -> SenderInternalResult<Legs<SenderLegState>> {
    let ttl = config.multicast_ttl;
    let primary = SenderLegState::open(Leg::Primary, config.legs.primary, nics.primary, dscp, ttl)?;
    let secondary = match (config.legs.secondary, nics.secondary) {
        (None, _) => None,
        (Some(leg), Some(nic)) => Some(SenderLegState::open(Leg::Secondary, leg, nic, dscp, ttl)?),
        (Some(_), None) => return Err(ConfigError::NoSecondaryNic.into()),
    };
    Ok(Legs { primary, secondary })
}

/// Open the RTCP sockets of all legs of the sender.
fn open_rtcp_legs(
    config: &SenderConfig,
    nics: Legs<NetworkInterface>,
) -> SenderInternalResult<Legs<RtcpLeg>> {
    let ttl = config.multicast_ttl;
    let primary = RtcpLeg::for_sender(Leg::Primary, config.legs.primary.target, nics.primary, ttl)?;
    let secondary = match (config.legs.secondary, nics.secondary) {
        (None, _) => None,
        (Some(leg), Some(nic)) => Some(RtcpLeg::for_sender(Leg::Secondary, leg.target, nic, ttl)?),
        (Some(_), None) => return Err(ConfigError::NoSecondaryNic.into()),
    };
    Ok(Legs { primary, secondary })
}

/// The socket of one leg of a sender and the state of sending on it.
struct SenderLegState {
    leg: Leg,
    socket: UdpSocket,
    target: SocketAddr,
    /// The network interface the leg sends on.
    nic: String,
    send_errors: RepeatedErrorLog,
    /// Whether the leg is reported as up: its interface has a link and it has not failed to send packets
    /// for [`LEG_TIMEOUT`].
    up: bool,
    /// When the current series of failed sends started, `None` if the last send succeeded.
    failing_since: Option<Instant>,
    /// Whether the interface had a link at the last check (`None` if unknown), and when that was. Sending
    /// to an interface without a link usually succeeds, the packets are just dropped.
    link: Option<(Option<bool>, Instant)>,
}

/// The result of trying to send a packet on one leg.
enum LegSend {
    Sent,
    /// The send buffer is full.
    WouldBlock,
    Failed,
}

impl SenderLegState {
    fn open(
        leg: Leg,
        config: SenderLeg,
        nic: NetworkInterface,
        dscp: Dscp,
        multicast_ttl: u8,
    ) -> SenderInternalResult<Self> {
        Ok(SenderLegState {
            leg,
            nic: nic.name.clone(),
            socket: create_tx_socket_with_ttl(config.target, nic, dscp, multicast_ttl)?,
            target: config.target,
            send_errors: RepeatedErrorLog::default(),
            up: true,
            failing_since: None,
            link: None,
        })
    }

    /// Try to send a packet without waiting. Successes and errors other than a full send buffer are
    /// recorded right away.
    fn try_send(&mut self, packet: &[u8], now: Instant) -> LegSend {
        match self.socket.send_to(packet, self.target) {
            Ok(_) => {
                self.sent();
                LegSend::Sent
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => LegSend::WouldBlock,
            Err(e) => {
                self.failed(&e, now);
                LegSend::Failed
            }
        }
    }

    fn sent(&mut self) {
        self.send_errors.ok("Sending RTP packets");
        self.failing_since = None;
    }

    fn failed(&mut self, e: &io::Error, now: Instant) {
        self.send_errors
            .error(&format!("Could not send RTP packet on {} leg", self.leg), e);
        self.failing_since.get_or_insert(now);
    }

    /// Whether the interface has a link, checked at most every [`LINK_CHECK_INTERVAL`].
    fn link_up(&mut self, now: Instant) -> Option<bool> {
        match self.link {
            Some((up, checked)) if now.duration_since(checked) < LINK_CHECK_INTERVAL => up,
            _ => {
                let up = link_up(&self.nic);
                self.link = Some((up, now));
                up
            }
        }
    }

    /// Update whether the leg is up. Returns the new state if it changed.
    fn update_status(&mut self, now: Instant) -> Option<bool> {
        let sending = match self.failing_since {
            None => true,
            // a full send buffer during a burst must not take the leg down right away
            Some(since) => now.duration_since(since) < LEG_TIMEOUT,
        };
        let up = sending && self.link_up(now) != Some(false);
        let changed = up != self.up;
        self.up = up;
        changed.then_some(up)
    }
}

/// What happened when a packet was sent on one leg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LegResult {
    leg: Leg,
    outcome: SendOutcome,
    /// The new state of the leg (`up`), if it changed.
    status_change: Option<bool>,
}

/// Send a packet on all legs. A full send buffer is waited for only until at least one leg has taken the
/// packet, so a stuck leg never holds up the others; it drops the packet instead. Legs that are down are
/// never waited for. Returns what happened on each leg.
fn send_on_legs(legs: &mut Legs<SenderLegState>, packet: &[u8]) -> [Option<LegResult>; 2] {
    let mut legs = [Some(&mut legs.primary), legs.secondary.as_mut()];
    let now = Instant::now();

    // `None` while the leg's send buffer is full
    let mut outcomes = [None; 2];
    for (leg, outcome) in legs.iter_mut().zip(&mut outcomes) {
        if let Some(leg) = leg {
            *outcome = match leg.try_send(packet, now) {
                LegSend::Sent => Some(SendOutcome::Sent),
                LegSend::WouldBlock => None,
                LegSend::Failed => Some(SendOutcome::Failed),
            };
        }
    }
    let blocked = |leg: &Option<&mut SenderLegState>, outcome: &Option<SendOutcome>| {
        leg.is_some() && outcome.is_none()
    };

    let deadline = now + SEND_BUFFER_FULL_TIMEOUT;
    loop {
        let delivered = outcomes.contains(&Some(SendOutcome::Sent));
        let waiting_for_up_leg = legs
            .iter()
            .zip(&outcomes)
            .any(|(leg, outcome)| blocked(leg, outcome) && leg.as_ref().is_some_and(|it| it.up));
        let now = Instant::now();
        if delivered || !waiting_for_up_leg || now >= deadline {
            break;
        }

        let sockets = legs
            .iter()
            .zip(&outcomes)
            .filter(|(leg, outcome)| blocked(leg, outcome))
            .filter_map(|(leg, _)| leg.as_ref().map(|it| &it.socket));
        if let Err(e) = wait_writable(sockets, deadline - now) {
            warn!("Could not wait for send buffer space: {e}");
            break;
        }

        let now = Instant::now();
        for (leg, outcome) in legs.iter_mut().zip(&mut outcomes) {
            if let Some(leg) = leg
                && outcome.is_none()
            {
                *outcome = match leg.try_send(packet, now) {
                    LegSend::Sent => Some(SendOutcome::Sent),
                    LegSend::WouldBlock => None,
                    LegSend::Failed => Some(SendOutcome::Failed),
                };
            }
        }
    }

    let now = Instant::now();
    let mut results = [None; 2];
    for ((leg, outcome), result) in legs.iter_mut().zip(outcomes).zip(&mut results) {
        if let Some(leg) = leg {
            let outcome = match outcome {
                // the network stack accepts packets for an interface without a link, which then
                // discards them
                Some(SendOutcome::Sent) if leg.link_up(now) == Some(false) => SendOutcome::Dropped,
                Some(outcome) => outcome,
                None => {
                    leg.failed(&io::Error::from(io::ErrorKind::WouldBlock), now);
                    SendOutcome::Dropped
                }
            };
            *result = Some(LegResult {
                leg: leg.leg,
                outcome,
                status_change: leg.update_status(now),
            });
        }
    }
    results
}

struct Sender {
    id: String,
    label: String,
    config: SenderConfig,
    api_rx: mpsc::Receiver<SenderApiMessage>,
    sequence_number: Seq,
    rx: SenderBufferConsumer,
    rtp_buffer: [u8; 65536],
    /// Every packet is sent on all legs.
    legs: Legs<SenderLegState>,
    monitoring: Monitoring,
    ssrc: u32,
    /// What the RTCP sender reports count.
    rtcp_counters: Arc<SenderCounters>,
    clock: Clock,
}

impl Sender {
    fn run(mut self, exit: Arc<AtomicBool>) -> SenderInternalResult<()> {
        info!("Sender '{}' started.", self.id);

        self.report_sender_created(self.rx.buffer_pointer());

        let mut clock_errors = RepeatedErrorLog::default();
        let mut packet_errors = RepeatedErrorLog::default();
        let mut rejected_periods = 0;

        while !exit.load(Ordering::SeqCst) {
            // wait for the next period's packets, but not forever, so shutdown and API requests are
            // noticed even when no audio is being produced
            let packets = match self.rx.recv_timeout(IDLE_CHECK_INTERVAL) {
                Ok(Some(packets)) => Some(packets),
                Ok(None) => None,
                Err(_) => break,
            };

            if let Some(packets) = packets {
                self.send_period(packets, &mut clock_errors, &mut packet_errors);
            }

            // counted by the audio side, which must not send monitoring events itself
            let rejected = self.rx.rejected_periods();
            if rejected != rejected_periods {
                self.report_periods_rejected(rejected - rejected_periods);
                rejected_periods = rejected;
            }

            match self.api_rx.try_recv() {
                Ok(SenderApiMessage::Stop) => {
                    info!("Stop of sender '{}' requested via API.", self.id);
                    break;
                }
                Ok(SenderApiMessage::Update(update)) => self.apply(*update),
                Err(mpsc::error::TryRecvError::Empty) => {
                    // no API message, continue
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    warn!("API channel closed, shutting down sender '{}'.", self.id);
                    break;
                }
            }
        }

        self.report_sender_destroyed();

        info!("Sender '{}' stopped.", self.id);

        Ok(())
    }

    /// Switch to a new configuration. Packets keep their sequence numbers and timestamps, so receivers
    /// that stay with the stream see no discontinuity.
    fn apply(&mut self, update: SenderUpdate) {
        let SenderUpdate {
            config,
            label,
            legs,
            done,
        } = update;
        info!("Updating sender '{}' …", self.id);
        self.config = config;
        self.label = label;
        if let Some(legs) = legs {
            // the old sockets are closed here
            self.legs = legs;
        }
        self.report_sender_updated();
        done.send(()).ok();
    }

    /// Send one period's packets, pacing them according to their ingress times. Errors are logged and the
    /// affected packets dropped; they never stop the sender.
    fn send_period(
        &mut self,
        packets: OutgoingPackets,
        clock_errors: &mut RepeatedErrorLog,
        packet_errors: &mut RepeatedErrorLog,
    ) {
        let ptime_frames = packets.ptime_frames();
        let max_lead_frames = self.rx.max_lead_frames();
        let mut discarded = 0;
        let mut max_discarded_lead = 0;

        for OutgoingPacketPointer {
            ingress_time,
            payload_range,
        } in packets.iter()
        {
            match self.clock.current_time() {
                Ok(current_time) => {
                    clock_errors.ok("Media clock of sender");
                    let frames_to_packet = ingress_time as i64 - current_time.media_time as i64;
                    match pacing(frames_to_packet, ptime_frames, max_lead_frames) {
                        Pacing::SendNow => {}
                        Pacing::Sleep(frames) => {
                            sleep_precise(
                                frames_to_duration(frames, self.config.audio_format.sample_rate),
                                current_time.system_time,
                            );
                        }
                        Pacing::Discard => {
                            discarded += 1;
                            max_discarded_lead = max_discarded_lead.max(frames_to_packet);
                            continue;
                        }
                    }
                }
                // without a clock, packets can't be paced; sending them right away is the best option
                Err(e) => clock_errors.error("Could not read media clock of sender", &e),
            }

            // sending errors are handled per leg, these are errors building the packet
            match self.send(ingress_time, payload_range) {
                Ok(()) => packet_errors.ok("Building RTP packets"),
                Err(e) => packet_errors.error("Could not build RTP packet", &e),
            }
        }

        if discarded > 0 {
            self.report_packets_discarded(discarded);
            warn!(
                "Sender '{}' discarded {discarded} packets that were up to {max_discarded_lead} frames ahead of the media clock. The media clock has probably been stepped.",
                self.id
            );
        }
    }

    fn send(
        &mut self,
        ingress_time: Frames,
        payload_range: Range<usize>,
    ) -> SenderInternalResult<()> {
        let payload_type = self.config.payload_type;
        let seq = self.sequence_number;
        self.sequence_number = seq.next();
        let timestamp = (ingress_time % U32_WRAP) as u32;

        let payload = self.rx.payload(payload_range);
        let payload_len = payload.len();

        let len = RtpPacketBuilder::new()
            .payload_type(payload_type)
            .sequence(seq)
            .timestamp(timestamp)
            .payload(payload)
            .ssrc(self.ssrc)
            .build_into(&mut self.rtp_buffer)
            .map_err(WrappedRtpPacketBuildError)?;

        let max = self
            .legs
            .iter()
            .map(|(_, leg)| max_rtp_packet_size(leg.target))
            .fold(usize::MAX, usize::min);
        if len > max {
            return Err(SenderInternalError::MaxMTUExceeded { size: len, max });
        }

        let pre_send = self.clock.current_time();

        // errors are logged per leg, a failing leg never stops the other one
        let results = send_on_legs(&mut self.legs, &self.rtp_buffer[..len]);
        self.rtcp_counters.packet_sent(payload_len);

        let post_send = self.clock.current_time();

        for result in results.iter().flatten() {
            if let Some(up) = result.status_change {
                self.report_leg_status(result.leg, up);
            }
        }

        // timing stats are optional, clock errors are already reported by the caller
        let timing = match (pre_send, post_send) {
            (Ok(pre_send), Ok(post_send)) => Some((pre_send, post_send)),
            _ => None,
        };
        self.report_packet_sent(
            self.config.ptime_frames(),
            len,
            ingress_time,
            seq,
            timing,
            results.map(|it| it.map(|it| (it.leg, it.outcome))),
        );

        Ok(())
    }
}

/// How often a leg checks whether its interface has a link.
const LINK_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// How long a leg may fail to send packets before it is reported as down.
const LEG_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);

/// How long to wait for space in the socket's send buffer before a packet is dropped. The buffer fills up
/// when a large burst of packets is due at once, e.g. after the audio source fell behind; the network
/// interface drains it at line rate, so waiting briefly gets the packets out instead of losing them.
const SEND_BUFFER_FULL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(5);

/// How often the sender thread checks for shutdown and API requests while no audio is being produced.
const IDLE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// The largest RTP packet that fits into a single, unfragmented UDP datagram on a standard Ethernet link
/// (MTU 1500 bytes minus IP and UDP headers).
fn max_rtp_packet_size(target: SocketAddr) -> usize {
    match target {
        SocketAddr::V4(_) => 1500 - 20 - 8,
        SocketAddr::V6(_) => 1500 - 40 - 8,
    }
}

/// Check that packets with the configured format and packet time fit into a single UDP datagram.
fn check_packet_size(config: &SenderConfig) -> SenderInternalResult<()> {
    let size = rtp_header_len() + config.send_buffer_len();
    // packets must fit on every leg
    let max = config
        .legs
        .iter()
        .map(|(_, leg)| max_rtp_packet_size(leg.target))
        .fold(usize::MAX, usize::min);
    if size > max {
        return Err(SenderInternalError::MaxMTUExceeded { size, max });
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Pacing {
    /// The packet is due (or overdue), send it right away.
    SendNow,
    /// The packet is due later, sleep for the given number of frames before sending it.
    Sleep(Frames),
    /// The packet's ingress time is too far ahead of the media clock to be valid, drop it.
    Discard,
}

/// Decide when to send a packet whose ingress time is `frames_to_packet` frames ahead of the media clock
/// (negative if it lies in the past).
///
/// A packet is sent when its last frame is due, `ptime_frames` after its ingress time, like a hardware
/// sender that sends each packet as soon as it is complete. Audio usually arrives in periods of several
/// packets; pacing them spreads each period evenly over its duration instead of sending it as one burst,
/// which receivers with small queues may not cope with, and keeps the delay between a packet's timestamp
/// and its arrival constant. Packets that are already due are sent right away.
///
/// Packets more than `max_lead_frames` ahead are discarded: their timestamps belong to a time base that is
/// no longer valid (e.g. the media clock was stepped backwards), and waiting for them could block the
/// sender indefinitely.
fn pacing(frames_to_packet: i64, ptime_frames: Frames, max_lead_frames: Frames) -> Pacing {
    let frames_to_due = frames_to_packet + ptime_frames as i64;
    if frames_to_packet > max_lead_frames as i64 {
        Pacing::Discard
    } else if frames_to_due > 0 {
        Pacing::Sleep(frames_to_due as Frames)
    } else {
        Pacing::SendNow
    }
}

#[cfg(test)]
mod leg_test {
    use super::*;
    use pnet::datalink;

    fn leg() -> SenderLegState {
        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let target = std::net::UdpSocket::bind("127.0.0.1:0")
            .expect("bound")
            .local_addr()
            .expect("address");
        SenderLegState::open(
            Leg::Secondary,
            SenderLeg { target },
            iface,
            Dscp::default(),
            1,
        )
        .expect("leg opened")
    }

    #[test]
    fn leg_is_down_while_its_link_is_down() {
        let mut leg = leg();
        let now = Instant::now();
        assert_eq!(leg.update_status(now), None);

        // sending still succeeds, the packets are dropped by the interface
        leg.sent();
        leg.link = Some((Some(false), now));
        assert_eq!(leg.update_status(now), Some(false));
        assert_eq!(leg.update_status(now), None);

        leg.link = Some((Some(true), now));
        assert_eq!(leg.update_status(now), Some(true));
    }

    #[test]
    fn leg_is_down_once_sending_failed_for_a_while() {
        let mut leg = leg();
        let now = Instant::now();
        leg.link = Some((None, now));
        leg.failed(&io::Error::from(io::ErrorKind::WouldBlock), now);
        // a short burst does not take the leg down
        assert_eq!(leg.update_status(now + LEG_TIMEOUT / 2), None);
        leg.link = Some((None, now + LEG_TIMEOUT));
        assert_eq!(leg.update_status(now + LEG_TIMEOUT), Some(false));
        leg.sent();
        assert_eq!(leg.update_status(now + LEG_TIMEOUT), Some(true));
    }

    #[test]
    fn each_legs_outcome_is_reported() {
        let mut primary = leg();
        primary.leg = Leg::Primary;
        let mut secondary = leg();
        // sending to the broadcast address is refused, the socket doesn't allow broadcasts
        secondary.target = ([255, 255, 255, 255], 5004).into();
        let mut legs = Legs::redundant(primary, secondary);

        let [primary, secondary] = send_on_legs(&mut legs, &[0; 16]);
        let primary = primary.expect("primary result");
        let secondary = secondary.expect("secondary result");
        assert_eq!(primary.leg, Leg::Primary);
        assert_eq!(primary.outcome, SendOutcome::Sent);
        assert_eq!(secondary.leg, Leg::Secondary);
        assert_eq!(secondary.outcome, SendOutcome::Failed);

        let mut single = Legs::single(leg());
        let [primary, secondary] = send_on_legs(&mut single, &[0; 16]);
        assert_eq!(primary.map(|it| it.outcome), Some(SendOutcome::Sent));
        assert_eq!(secondary, None);
    }

    #[test]
    fn packets_sent_without_link_are_dropped() {
        let mut single = Legs::single(leg());
        single.primary.link = Some((Some(false), Instant::now()));

        let [primary, _] = send_on_legs(&mut single, &[0; 16]);
        let primary = primary.expect("primary result");
        // the network stack accepted the packet, but the interface discards it
        assert_eq!(primary.outcome, SendOutcome::Dropped);
        assert_eq!(primary.status_change, Some(false));
    }

    #[test]
    fn link_state_is_cached() {
        let mut leg = leg();
        let now = Instant::now();
        leg.link = Some((Some(false), now));
        assert_eq!(leg.link_up(now + LINK_CHECK_INTERVAL / 2), Some(false));
        // the loopback interface has a link (or its state is unknown), so a new check doesn't say down
        assert_ne!(leg.link_up(now + LINK_CHECK_INTERVAL), Some(false));
    }
}

#[cfg(test)]
mod pacing_test {
    use super::*;
    use crate::sender::config::SenderLeg;

    #[test]
    fn a_new_multicast_ttl_opens_new_sockets() {
        let config = SenderConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: crate::formats::AudioFormat {
                sample_rate: 48_000,
                frame_format: crate::formats::FrameFormat {
                    channels: 2,
                    sample_format: crate::formats::SampleFormat::L24,
                },
            },
            legs: Legs::single(SenderLeg {
                target: ([239, 69, 67, 1], 5004).into(),
            }),
            packet_time: "1".parse().expect("valid packet time"),
            payload_type: 98,
            channel_labels: vec![],
            rtcp: false,
            multicast_ttl: crate::socket::DEFAULT_MULTICAST_TTL,
        };
        let mut renamed = config.clone();
        renamed.label = "renamed".to_owned();
        assert!(!sockets_change(&config, &renamed));
        let mut ttl = config.clone();
        ttl.multicast_ttl = 7;
        assert!(sockets_change(&config, &ttl));
        let mut moved = config.clone();
        moved.legs.primary.target = ([239, 69, 67, 2], 5004).into();
        assert!(sockets_change(&config, &moved));
    }

    #[test]
    fn packet_size_is_checked_against_udp_limits() {
        let mut config = SenderConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: crate::formats::AudioFormat {
                sample_rate: 48_000,
                frame_format: crate::formats::FrameFormat {
                    channels: 8,
                    sample_format: crate::formats::SampleFormat::L24,
                },
            },
            legs: Legs::single(SenderLeg {
                target: ([239, 69, 67, 1], 5004).into(),
            }),
            packet_time: "1".parse().expect("valid packet time"),
            payload_type: 98,
            channel_labels: vec![],
            rtcp: false,
            multicast_ttl: crate::socket::DEFAULT_MULTICAST_TTL,
        };
        // 8 channels L24, 1 ms: 12 + 1152 bytes
        assert!(check_packet_size(&config).is_ok());
        // 11 channels: 12 + 1584 bytes, too large for any UDP datagram
        config.audio_format.frame_format.channels = 11;
        assert!(matches!(
            check_packet_size(&config),
            Err(SenderInternalError::MaxMTUExceeded {
                size: 1596,
                max: 1472
            })
        ));

        // 81 channels L24, 0.125 ms (6 frames): 12 + 1458 = 1470 bytes, fits IPv4 but not IPv6
        config.audio_format.frame_format.channels = 81;
        config.packet_time = "0.125".parse().expect("valid packet time");
        assert!(check_packet_size(&config).is_ok());
        config.legs.primary.target = "[ff02::1]:5004".parse().expect("valid address");
        assert!(matches!(
            check_packet_size(&config),
            Err(SenderInternalError::MaxMTUExceeded {
                size: 1470,
                max: 1452
            })
        ));

        // packets must fit on every leg
        let v4 = SenderLeg {
            target: ([239, 69, 67, 1], 5004).into(),
        };
        let v6 = SenderLeg {
            target: "[ff02::1]:5004".parse().expect("valid address"),
        };
        config.legs = Legs::redundant(v4, v4);
        assert!(check_packet_size(&config).is_ok());
        config.legs = Legs::redundant(v4, v6);
        assert!(matches!(
            check_packet_size(&config),
            Err(SenderInternalError::MaxMTUExceeded { max: 1452, .. })
        ));
    }

    #[test]
    fn complete_packets_are_sent_now() {
        assert_eq!(pacing(-1_000_000, 48, 40_000), Pacing::SendNow);
        // the packet's last frame is due right now
        assert_eq!(pacing(-48, 48, 40_000), Pacing::SendNow);
    }

    #[test]
    fn packets_are_held_back_until_complete() {
        assert_eq!(pacing(-47, 48, 40_000), Pacing::Sleep(1));
        assert_eq!(pacing(0, 48, 40_000), Pacing::Sleep(48));
        assert_eq!(pacing(480, 48, 40_000), Pacing::Sleep(528));
        assert_eq!(pacing(40_000, 48, 40_000), Pacing::Sleep(40_048));
    }

    /// The times at which the packets of a period are sent, if the period with the given ingress times
    /// is handed to the sender at `handover`.
    fn send_times(handover: i64, ingress_times: &[i64], ptime: Frames) -> Vec<i64> {
        let mut now = handover;
        ingress_times
            .iter()
            .map(|ingress| {
                if let Pacing::Sleep(frames) = pacing(ingress - now, ptime, 40_000) {
                    now += frames as i64;
                }
                now
            })
            .collect()
    }

    #[test]
    fn a_period_is_spread_over_its_duration() {
        // a period of four packets of 6 frames, handed over when its first frame is due
        assert_eq!(send_times(0, &[0, 6, 12, 18], 6), [6, 12, 18, 24]);
    }

    #[test]
    fn a_late_period_is_sent_right_away() {
        // the same period, handed over when all of it is already complete
        assert_eq!(send_times(30, &[0, 6, 12, 18], 6), [30, 30, 30, 30]);
        // partly complete
        assert_eq!(send_times(15, &[0, 6, 12, 18], 6), [15, 15, 18, 24]);
    }

    #[test]
    fn packets_too_far_ahead_are_discarded() {
        assert_eq!(pacing(40_001, 48, 40_000), Pacing::Discard);
        // e.g. after the media clock was stepped back by years
        assert_eq!(pacing(i64::MAX / 2, 48, 40_000), Pacing::Discard);
    }
}

mod monitoring {
    use crate::{
        buffer::AudioBufferPointer,
        formats::Frames,
        monitoring::{SenderState, TxStats},
        time::Time,
    };

    use super::*;

    impl Sender {
        pub(crate) fn report_sender_created(&self, buffer: AudioBufferPointer) {
            self.monitoring
                .sender_stats(TxStats::Started(self.config.clone()));
            self.monitoring.sender_state(SenderState::Created {
                id: self.id.clone(),
                label: self.label.clone(),
                config: self.config.clone(),
                address: buffer,
            });
        }

        pub(crate) fn report_sender_updated(&self) {
            self.monitoring
                .sender_stats(TxStats::Started(self.config.clone()));
            self.monitoring.sender_state(SenderState::Updated {
                id: self.id.clone(),
                label: self.label.clone(),
                config: self.config.clone(),
            });
        }

        pub(crate) fn report_packet_sent(
            &self,
            ptime_frames: Frames,
            packet_size: usize,
            ingress_time: Frames,
            seq: Seq,
            timing: Option<(Time, Time)>,
            legs: [Option<(Leg, SendOutcome)>; 2],
        ) {
            self.monitoring.sender_stats(TxStats::PacketSent {
                ptime_frames,
                packet_size,
                ingress_time,
                seq,
                timing,
                legs,
            });
        }

        pub(crate) fn report_packets_discarded(&self, count: usize) {
            self.monitoring
                .sender_stats(TxStats::PacketsDiscarded(count));
        }

        pub(crate) fn report_periods_rejected(&self, count: usize) {
            self.monitoring
                .sender_stats(TxStats::PeriodsRejected(count));
        }

        pub(crate) fn report_leg_status(&self, leg: Leg, up: bool) {
            self.monitoring.sender_stats(TxStats::LegStatus { leg, up });
        }

        pub(crate) fn report_sender_destroyed(&self) {
            self.monitoring.sender_state(SenderState::Destroyed {
                id: self.id.clone(),
            });
        }
    }
}

#[cfg(test)]
mod realtime_test {
    use super::*;
    use crate::sender::config::SenderLeg;
    use crate::{
        formats::{AudioFormat, FrameFormat, SampleFormat},
        time::UnixMediaClock,
    };
    use pnet::datalink;
    use std::{
        collections::BTreeMap,
        time::{Duration, Instant},
    };

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "real-time test, takes a few seconds"]
    async fn large_periods_are_sent_completely() {
        let (received, errors) = run_sender(0, 0).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(received, 1706);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "real-time test, takes a few seconds"]
    async fn sender_recovers_from_stale_time_base() {
        // the first 3 periods carry timestamps years ahead of the clock, as after a large backwards step
        let (received, errors) = run_sender(3, 48_000 * 3600 * 24 * 365 * 10).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(received, 1706 - 3 * PERIOD / 48);
    }

    /// Start a sender with the given legs, send `periods` periods of one packet each and return the
    /// packets received on each of the `receivers`.
    async fn send_redundant(
        legs: Legs<SenderLeg>,
        receivers: Vec<UdpSocket>,
        periods: usize,
    ) -> Vec<Vec<Vec<u8>>> {
        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let config = SenderConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 2,
                    sample_format: SampleFormat::L24,
                },
            },
            legs,
            packet_time: "1".parse().expect("valid packet time"),
            payload_type: 98,
            channel_labels: vec![],
            rtcp: false,
            multicast_ttl: crate::socket::DEFAULT_MULTICAST_TTL,
        };

        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                let mut clock = Clock::System(UnixMediaClock::system_clock(48_000));
                let mut api = start_sender(
                    "app".to_owned(),
                    "tx".to_owned(),
                    "test".to_owned(),
                    Legs::redundant(iface.clone(), iface),
                    Dscp::default(),
                    config,
                    Monitoring::disconnected(),
                    &s,
                    clock.clone(),
                )
                .await
                .expect("sender started")
                .0;

                let start = clock.current_time().expect("time").media_time;
                for period in 0..periods {
                    // a loaded test machine may not let the sender thread pick up the previous period
                    // in time; the period is then rejected and can be written again
                    let deadline = Instant::now() + Duration::from_millis(500);
                    loop {
                        api.start_write(start + period as Frames * 48, 48, 0);
                        api.write_channel(0, &[period as f32 / 100.0; 48]);
                        api.write_channel(1, &[0.0; 48]);
                        match api.end_write() {
                            Ok(()) => break,
                            Err(SenderInternalError::SenderNotReady)
                                if Instant::now() < deadline => {}
                            Err(e) => panic!("period not sent: {e}"),
                        }
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    // let the sender thread pick up the period, like a real-time audio callback would
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }

                let received = tokio::task::spawn_blocking(move || {
                    receivers
                        .iter()
                        .map(|receiver| {
                            receiver
                                .set_read_timeout(Some(Duration::from_millis(500)))
                                .expect("timeout set");
                            let mut packets = vec![];
                            let mut buf = [0u8; 2048];
                            while let Ok((len, _)) = receiver.recv_from(&mut buf) {
                                packets.push(buf[..len].to_vec());
                            }
                            packets
                        })
                        .collect::<Vec<_>>()
                })
                .await
                .expect("receivers");
                result_tx.send(received).ok();

                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        result_rx.try_recv().expect("test body completed")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn redundant_sender_sends_identical_packets_on_both_legs() {
        let primary = UdpSocket::bind("127.0.0.1:0").expect("bound");
        let secondary = UdpSocket::bind("127.0.0.1:0").expect("bound");
        let legs = Legs::redundant(
            SenderLeg {
                target: primary.local_addr().expect("address"),
            },
            SenderLeg {
                target: secondary.local_addr().expect("address"),
            },
        );

        let received = send_redundant(legs, vec![primary, secondary], 5).await;

        assert_eq!(received[0].len(), 5);
        // same sequence numbers, timestamps, SSRC and payload
        assert_eq!(received[0], received[1]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failing_leg_does_not_affect_the_other_leg() {
        let primary = UdpSocket::bind("127.0.0.1:0").expect("bound");
        let legs = Legs::redundant(
            SenderLeg {
                target: primary.local_addr().expect("address"),
            },
            // sending to the broadcast address is refused, the socket doesn't allow broadcasts
            SenderLeg {
                target: ([255, 255, 255, 255], 5004).into(),
            },
        );

        let received = send_redundant(legs, vec![primary], 5).await;

        assert_eq!(received[0].len(), 5);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn idle_sender_stops_on_shutdown() {
        let receiver = UdpSocket::bind("127.0.0.1:0").expect("receiver bound");
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout set");
        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let config = SenderConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 2,
                    sample_format: SampleFormat::L24,
                },
            },
            legs: Legs::single(SenderLeg {
                target: receiver.local_addr().expect("address"),
            }),
            packet_time: "1".parse().expect("valid packet time"),
            payload_type: 98,
            channel_labels: vec![],
            rtcp: false,
            multicast_ttl: crate::socket::DEFAULT_MULTICAST_TTL,
        };

        let write_period = |api: &mut SenderApi, clock: &mut Clock| {
            let now = clock.current_time().expect("time").media_time;
            api.start_write(now, 48, 0);
            api.write_channel(0, &[0.0; 48]);
            api.write_channel(1, &[0.0; 48]);
            api.end_write()
        };

        let (api_tx, api_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                let mut clock = Clock::System(UnixMediaClock::system_clock(48_000));
                let mut api = start_sender(
                    "app".to_owned(),
                    "tx".to_owned(),
                    "test".to_owned(),
                    Legs::single(iface),
                    Dscp::default(),
                    config,
                    Monitoring::disconnected(),
                    &s,
                    clock.clone(),
                )
                .await
                .expect("sender started")
                .0;

                // make sure the sender thread is up and running
                write_period(&mut api, &mut clock).expect("period sent");
                let mut buf = [0u8; 2048];
                tokio::task::spawn_blocking(move || {
                    receiver.recv_from(&mut buf).expect("packet received");
                })
                .await
                .expect("receiver");

                api_tx.send((api, clock)).ok();
                // from now on, no audio is produced
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;

        let (mut api, mut clock) = api_rx.recv().expect("sender api");
        thread::sleep(IDLE_CHECK_INTERVAL * 3);
        assert!(matches!(
            write_period(&mut api, &mut clock),
            Err(SenderInternalError::SenderStopped)
        ));
    }

    /// The stop request is handled on the sender thread, which is not a runtime thread; stopping must
    /// neither panic there nor leave the sender subsystem running.
    #[tokio::test]
    async fn sender_stops_via_api() {
        const ID: &str = "stop-via-api";
        // panics on the sender thread don't fail the test by themselves
        let panicked = Arc::new(AtomicBool::new(false));
        let previous_hook = Arc::new(std::panic::take_hook());
        {
            let panicked = panicked.clone();
            let previous_hook = previous_hook.clone();
            std::panic::set_hook(Box::new(move |info| {
                if thread::current().name() == Some(&format!("sender {ID}")) {
                    panicked.store(true, Ordering::SeqCst);
                }
                previous_hook(info);
            }));
        }
        let receiver = UdpSocket::bind("127.0.0.1:0").expect("receiver bound");
        receiver
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout set");
        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let config = SenderConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 2,
                    sample_format: SampleFormat::L24,
                },
            },
            legs: Legs::single(SenderLeg {
                target: receiver.local_addr().expect("address"),
            }),
            packet_time: "1".parse().expect("valid packet time"),
            payload_type: 98,
            channel_labels: vec![],
            rtcp: false,
            multicast_ttl: crate::socket::DEFAULT_MULTICAST_TTL,
        };

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                let mut clock = Clock::System(UnixMediaClock::system_clock(48_000));
                let mut api = start_sender(
                    "app".to_owned(),
                    ID.to_owned(),
                    "test".to_owned(),
                    Legs::single(iface),
                    Dscp::default(),
                    config,
                    Monitoring::disconnected(),
                    &s,
                    clock.clone(),
                )
                .await
                .expect("sender started")
                .0;

                // make sure the sender thread is up and running
                let now = clock.current_time().expect("time").media_time;
                api.start_write(now, 48, 0);
                api.write_channel(0, &[0.0; 48]);
                api.write_channel(1, &[0.0; 48]);
                api.end_write().expect("period sent");
                let mut buf = [0u8; 2048];
                tokio::task::spawn_blocking(move || {
                    receiver.recv_from(&mut buf).expect("packet received");
                })
                .await
                .expect("receiver");

                api.stop();
                // the sender thread ends ...
                let deadline = Instant::now() + Duration::from_secs(1);
                loop {
                    api.start_write(now, 48, 0);
                    if matches!(api.end_write(), Err(SenderInternalError::SenderStopped)) {
                        break;
                    }
                    assert!(Instant::now() < deadline, "sender did not stop");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                // ... and so does its subsystem; had it failed, the root would report a crash
                tokio::time::sleep(Duration::from_millis(100)).await;

                done_tx.send(()).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await
            .expect("root ran");
        done_rx
            .try_recv()
            .expect("test body completed without panicking");
        assert!(!panicked.load(Ordering::SeqCst), "sender thread panicked");
    }

    /// A running sender switches to a new destination and payload type without a gap in its sequence
    /// numbers, and refuses changes that need a restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn sender_is_updated_live() {
        let receiver = |timeout| {
            let socket = UdpSocket::bind("127.0.0.1:0").expect("receiver bound");
            socket.set_read_timeout(Some(timeout)).expect("timeout set");
            socket
        };
        let first = receiver(Duration::from_secs(2));
        let second = receiver(Duration::from_secs(2));
        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let config = SenderConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 2,
                    sample_format: SampleFormat::L24,
                },
            },
            legs: Legs::single(SenderLeg {
                target: first.local_addr().expect("address"),
            }),
            packet_time: "1".parse().expect("valid packet time"),
            payload_type: 98,
            channel_labels: vec![],
            rtcp: false,
            multicast_ttl: crate::socket::DEFAULT_MULTICAST_TTL,
        };

        let (result_tx, result_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                let mut clock = Clock::System(UnixMediaClock::system_clock(48_000));
                let (mut api, control) = start_sender(
                    "app".to_owned(),
                    "app/tx/1".to_owned(),
                    "test".to_owned(),
                    Legs::single(iface),
                    Dscp::default(),
                    config.clone(),
                    Monitoring::disconnected(),
                    &s,
                    clock.clone(),
                )
                .await
                .expect("sender started");

                let receive = |socket: UdpSocket| {
                    tokio::task::spawn_blocking(move || {
                        let mut buf = [0u8; 2048];
                        let len = socket.recv(&mut buf).expect("packet received");
                        (buf[..len].to_vec(), socket)
                    })
                };

                let now = clock.current_time().expect("time").media_time;
                api.start_write(now, 48, 0);
                api.write_channel(0, &[0.0; 48]);
                api.write_channel(1, &[0.0; 48]);
                api.end_write().expect("period sent");
                let (before, first) = receive(first).await.expect("receiver");

                let mut updated = config.clone();
                updated.legs = Legs::single(SenderLeg {
                    target: second.local_addr().expect("address"),
                });
                updated.payload_type = 99;
                control
                    .update(updated.clone(), "renamed".to_owned())
                    .await
                    .expect("update queued")
                    .await
                    .expect("sender updated");

                api.start_write(now + 48, 48, 0);
                api.write_channel(0, &[0.0; 48]);
                api.write_channel(1, &[0.0; 48]);
                api.end_write().expect("period sent");
                let (after, _) = receive(second).await.expect("receiver");
                let stale = tokio::task::spawn_blocking(move || {
                    first
                        .set_read_timeout(Some(Duration::from_millis(200)))
                        .expect("timeout set");
                    first.recv(&mut [0u8; 2048]).is_ok()
                })
                .await
                .expect("receiver");

                let mut ptime = updated.clone();
                ptime.packet_time = "2".parse().expect("valid packet time");
                let ptime = control
                    .update(ptime, "test".to_owned())
                    .await
                    .expect("update queued")
                    .await;
                let mut format = updated.clone();
                format.audio_format.frame_format.channels = 4;
                let format = control
                    .update(format, "test".to_owned())
                    .await
                    .expect("update queued")
                    .await;

                result_tx.send((before, after, stale, ptime, format)).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;

        let (before, after, stale, ptime, format) = result_rx.recv().expect("test completed");
        let before = rtp_rs::RtpReader::new(&before).expect("RTP packet");
        let after = rtp_rs::RtpReader::new(&after).expect("RTP packet");
        assert_eq!(before.payload_type(), 98);
        assert_eq!(after.payload_type(), 99);
        assert_eq!(after.sequence_number(), before.sequence_number().next());
        assert_eq!(after.ssrc(), before.ssrc());
        assert!(
            !stale,
            "packet sent to the old destination after the update"
        );
        for result in [ptime, format] {
            assert!(
                matches!(
                    result,
                    Err(SenderInternalError::ConfigError(
                        ConfigError::RestartRequired(_)
                    ))
                ),
                "{result:?}"
            );
        }
    }

    /// A sender taking part in RTCP leaves the session (RTCP BYE) when it is stopped.
    #[tokio::test]
    async fn rtcp_bye_is_sent_when_the_sender_stops() {
        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let group = std::net::Ipv4Addr::new(239, 69, 251, 97);
        let rtcp: UdpSocket = crate::socket::create_ipv4_rx_socket(group, iface.clone(), 46_021)
            .expect("rtcp listener")
            .into();
        rtcp.set_read_timeout(Some(Duration::from_secs(2)))
            .expect("timeout set");
        let config = SenderConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 2,
                    sample_format: SampleFormat::L24,
                },
            },
            legs: Legs::single(SenderLeg {
                target: (group, 46_020).into(),
            }),
            packet_time: "1".parse().expect("valid packet time"),
            payload_type: 98,
            channel_labels: vec![],
            rtcp: true,
            multicast_ttl: crate::socket::DEFAULT_MULTICAST_TTL,
        };

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                let clock = Clock::System(UnixMediaClock::system_clock(48_000));
                let api = start_sender(
                    "app".to_owned(),
                    "rtcp-bye".to_owned(),
                    "test".to_owned(),
                    Legs::single(iface),
                    Dscp::default(),
                    config,
                    Monitoring::disconnected(),
                    &s,
                    clock,
                )
                .await
                .expect("sender started")
                .0;

                api.stop();
                let packets = tokio::task::spawn_blocking(move || {
                    let mut buf = [0u8; 1500];
                    loop {
                        let (len, _) = rtcp.recv_from(&mut buf).expect("RTCP received");
                        let packets =
                            crate::rtcp::packet::parse_compound(&buf[..len]).expect("valid RTCP");
                        if packets
                            .iter()
                            .any(|it| matches!(it, crate::rtcp::packet::RtcpPacket::Bye { .. }))
                        {
                            break packets;
                        }
                    }
                })
                .await
                .expect("listener");
                // a BYE is part of a compound packet that starts with a report
                assert!(matches!(
                    packets[0],
                    crate::rtcp::packet::RtcpPacket::ReceiverReport { .. }
                ));

                done_tx.send(()).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        done_rx
            .try_recv()
            .expect("test body completed without panicking");
    }

    const PERIOD: usize = 4096;
    const PERIODS: usize = 20;

    async fn run_sender(
        stale_periods: usize,
        stale_offset: Frames,
    ) -> (usize, BTreeMap<String, usize>) {
        let receiver = UdpSocket::bind("127.0.0.1:0").expect("receiver bound");
        receiver
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("timeout set");
        let target = receiver.local_addr().expect("local addr");
        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");

        let config = SenderConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 2,
                    sample_format: SampleFormat::L24,
                },
            },
            legs: Legs::single(SenderLeg { target }),
            packet_time: "1".parse().expect("valid packet time"),
            payload_type: 98,
            channel_labels: vec!["Left".to_owned(), "Right".to_owned()],
            rtcp: false,
            multicast_ttl: crate::socket::DEFAULT_MULTICAST_TTL,
        };

        let (result_tx, result_rx) = std::sync::mpsc::channel();

        let result = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                let mut clock = Clock::System(UnixMediaClock::system_clock(48_000));
                let mut api = start_sender(
                    "app".to_owned(),
                    "tx".to_owned(),
                    "test".to_owned(),
                    Legs::single(iface),
                    Dscp::default(),
                    config,
                    Monitoring::disconnected(),
                    &s,
                    clock.clone(),
                )
                .await
                .expect("sender started")
                .0;

                let producer = thread::spawn(move || {
                    let mut errors = BTreeMap::<String, usize>::new();
                    let samples = vec![0.1f32; PERIOD];
                    for period in 0..PERIODS {
                        let mut now = clock.current_time().expect("time").media_time;
                        if period < stale_periods {
                            now += stale_offset;
                        }
                        api.start_write(now, PERIOD, 0);
                        api.write_channel(0, &samples);
                        api.write_channel(1, &samples);
                        if let Err(e) = api.end_write() {
                            *errors.entry(e.to_string()).or_default() += 1;
                        }
                        thread::sleep(Duration::from_micros((PERIOD as u64 * 1_000_000) / 48_000));
                    }
                    errors
                });

                let mut received = 0;
                let mut buf = [0u8; 2048];
                while receiver.recv_from(&mut buf).is_ok() {
                    received += 1;
                }
                let errors = producer.join().expect("producer");
                s.request_global_shutdown();
                println!("received {received} packets, producer errors: {errors:?}");
                result_tx.send((received, errors)).ok();
                Ok::<(), miette::Report>(())
            })
            .await;
        println!("{result:?}");
        result_rx.recv().expect("test result")
    }
}
