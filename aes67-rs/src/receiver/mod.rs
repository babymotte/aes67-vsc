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

//! This module implements an AES67 compatible receiver.
//! Once started it uses the provided configuration to open a datagram socket and, if applicable, joins a multicast group tp receive RTP data.
//! RTP data is decoded and written to the appropriate frame of a shared memory buffer based on the receiver's current PTP media clock.

pub mod api;
pub mod config;

use crate::{
    buffer::receiver::{ReceiverBufferProducer, receiver_buffer_channel},
    error::{ConfigError, ReceiverInternalError, ReceiverInternalResult},
    legs::{Leg, Legs},
    monitoring::{Monitoring, ReceiverState, RxStats},
    nic::link_up,
    receiver::{
        api::{ReceiverApi, ReceiverApiMessage},
        config::{ReceiverConfig, ReceiverLeg},
    },
    rtcp::{
        self, ReceiverParticipant, RtcpLeg, cname,
        stats::{SourceStats, SourceTracker},
    },
    seq_window::{Reception, SeqWindow, packet_index},
    socket::{
        create_rx_socket_with_receive_buffer, rejoin_multicast, set_receive_buffer_size,
        wait_readable,
    },
    time::{Clock, MediaClock},
    utils::{LogLimiter, RepeatedErrorLog, U32_WRAP, set_realtime_priority},
};
use pnet::datalink::NetworkInterface;
use rtp_rs::{RtpReader, Seq};
use socket2::SockRef;
use std::{
    fmt, io,
    net::{IpAddr, SocketAddr, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{
    select,
    sync::{mpsc, oneshot},
};
use tosub::Subsystem;
use tracing::{debug, info, instrument, warn};

#[instrument(skip(clock, monitoring, subsys, nics))]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_receiver(
    app_id: String,
    id: String,
    label: String,
    nics: Legs<NetworkInterface>,
    config: ReceiverConfig,
    clock: Clock,
    monitoring: Monitoring,
    subsys: &Subsystem,
) -> ReceiverInternalResult<(ReceiverApi, ReceiverControl)> {
    let config = receivable_legs(config, &nics, &id);
    let receiver_id = id.clone();
    let (api_tx, api_rx) = mpsc::channel(1024);
    let (update_tx, mut update_rx) = mpsc::channel::<ReceiverUpdateRequest>(16);
    let (tx, rx) = receiver_buffer_channel(config.clone(), monitoring.clone());
    let rtcp_legs = if config.rtcp {
        Some(open_rtcp_legs(&config, nics.clone())?)
    } else {
        None
    };
    let legs = open_legs(&config, nics.clone())?;
    let sources = legs.as_ref().map(|leg| leg.source.stats());
    // a weak sender, so the receiver thread still notices when everyone else has let go of its API
    let thread_tx = api_tx.downgrade();

    let subsystem_name = id.clone();
    let subsystem = async move |s: Subsystem| {
        let rtcp = ReceiverRtcp {
            ssrc: rand::random(),
            cname: cname(&app_id),
            monitoring: monitoring.clone(),
        };
        let mut updater = ReceiverUpdater {
            id: receiver_id.clone(),
            nics,
            config: config.clone(),
            thread_tx,
            rtcp_session: rtcp_legs.and_then(|legs| rtcp.spawn(&s, legs, sources.clone())),
            rtcp,
            sources,
        };

        let receiver = Receiver {
            id,
            label,
            config,
            clock,
            api_rx,
            timestamp_offset: None,
            written: SeqWindow::new(),
            frame_range: None,
            leg_seq_mismatch_reported: false,
            monitoring,
            tx,
        };

        let (tx, mut rx) = oneshot::channel();
        let exit = Arc::new(AtomicBool::new(false));
        let exit_clone = exit.clone();
        let rid = receiver_id.clone();

        thread::Builder::new()
            .name(format!("receiver {rid}"))
            .spawn(move || {
                set_realtime_priority();
                let res = receiver.run(legs, exit_clone);
                tx.send(res).ok();
                info!("Receiver thread for '{}' stopped.", rid);
            })?;

        loop {
            select! {
                _ = s.shutdown_requested() => {
                    info!("Shutdown of receiver '{}' requested via subsystem shutdown.", receiver_id);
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
                        warn!("Could not update receiver '{}': {e}", receiver_id);
                    }
                    request.done.send(res).ok();
                }
            }
        }
    };

    subsys.spawn(subsystem_name.clone(), subsystem);

    info!("Receiver '{subsystem_name}' started successfully.");

    Ok((
        ReceiverApi::new(api_tx, rx),
        ReceiverControl { tx: update_tx },
    ))
}

/// Changes the configuration of a running receiver.
#[derive(Debug, Clone)]
pub(crate) struct ReceiverControl {
    tx: mpsc::Sender<ReceiverUpdateRequest>,
}

impl ReceiverControl {
    /// Apply a new configuration to the running receiver without interrupting the reading side.
    /// Everything but the audio format can be changed; changing it fails with
    /// [`ConfigError::RestartRequired`] and leaves the receiver as it is. So does any other error.
    /// Returns the configuration the receiver runs with now. Its link offset is the one the receiver
    /// was started with, set to the new value, so whoever reads the receiver's buffer with a copy of the
    /// original configuration follows the change.
    ///
    /// The update has been queued when this returns, so updates are applied in the order of the calls. The
    /// returned future waits for the result; the receiver takes a moment to pick the update up.
    pub(crate) async fn update(
        &self,
        config: ReceiverConfig,
        label: String,
    ) -> ReceiverInternalResult<
        impl Future<Output = ReceiverInternalResult<ReceiverConfig>> + Send + use<>,
    > {
        let (done, rx) = oneshot::channel();
        self.tx
            .send(ReceiverUpdateRequest {
                config,
                label,
                done,
            })
            .await
            .map_err(|_| ReceiverInternalError::ReceiverStopped)?;
        Ok(async move {
            rx.await
                .map_err(|_| ReceiverInternalError::ReceiverStopped)?
        })
    }
}

struct ReceiverUpdateRequest {
    config: ReceiverConfig,
    label: String,
    done: oneshot::Sender<ReceiverInternalResult<ReceiverConfig>>,
}

/// What the receiver thread changes when the receiver is updated.
pub struct ReceiverUpdate {
    config: ReceiverConfig,
    label: String,
    /// The sockets of the new sources, `None` if they did not change.
    legs: Option<Legs<ReceiverLegState>>,
    done: oneshot::Sender<()>,
}

impl fmt::Debug for ReceiverUpdate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReceiverUpdate")
            .field("config", &self.config)
            .field("label", &self.label)
            .field("new_legs", &self.legs.is_some())
            .finish()
    }
}

/// The RTCP session of a receiver. Its identity stays the same when the session is restarted for a new
/// configuration.
struct ReceiverRtcp {
    ssrc: u32,
    cname: String,
    monitoring: Monitoring,
}

impl ReceiverRtcp {
    fn spawn(
        &self,
        s: &Subsystem,
        legs: Legs<RtcpLeg>,
        sources: Legs<Arc<SourceStats>>,
    ) -> Option<Subsystem> {
        let participant = ReceiverParticipant::new(
            self.ssrc,
            self.cname.clone(),
            sources,
            self.monitoring.clone(),
        );
        s.spawn("rtcp", async move |s: Subsystem| {
            rtcp::run(s, legs, participant).await;
            Ok::<(), ReceiverInternalError>(())
        })
    }
}

/// Carries out updates of a running receiver: prepares everything that can fail, then hands it to the
/// receiver thread.
struct ReceiverUpdater {
    id: String,
    nics: Legs<NetworkInterface>,
    /// The configuration the receiver currently runs with.
    config: ReceiverConfig,
    thread_tx: mpsc::WeakSender<ReceiverApiMessage>,
    rtcp: ReceiverRtcp,
    rtcp_session: Option<Subsystem>,
    /// The reception statistics of the legs' sockets, for RTCP.
    sources: Legs<Arc<SourceStats>>,
}

impl ReceiverUpdater {
    async fn update(
        &mut self,
        s: &Subsystem,
        config: ReceiverConfig,
        label: String,
    ) -> ReceiverInternalResult<ReceiverConfig> {
        let mut config = receivable_legs(config, &self.nics, &self.id);
        check_restartless_change(&self.config, &config)?;

        let sources_changed =
            config.legs.map(|leg| leg.source) != self.config.legs.map(|leg| leg.source);
        let legs = if sources_changed {
            Some(open_legs(&config, self.nics.clone())?)
        } else {
            None
        };
        let sources = legs
            .as_ref()
            .map(|legs| legs.as_ref().map(|leg| leg.source.stats()));

        // nothing can fail from here on, so the link offset can be changed for everyone sharing it
        self.config.link_offset.set(config.link_offset.get());
        config.link_offset = self.config.link_offset.clone();

        let thread_tx = self
            .thread_tx
            .upgrade()
            .ok_or(ReceiverInternalError::ReceiverStopped)?;
        let (done, applied) = oneshot::channel();
        thread_tx
            .send(ReceiverApiMessage::Update(Box::new(ReceiverUpdate {
                config: config.clone(),
                label,
                legs,
                done,
            })))
            .await
            .map_err(|_| ReceiverInternalError::ReceiverStopped)?;
        applied
            .await
            .map_err(|_| ReceiverInternalError::ReceiverStopped)?;

        let restart_rtcp =
            config.rtcp != self.config.rtcp || (config.rtcp && config.legs != self.config.legs);
        if let Some(sources) = sources {
            self.sources = sources;
        }
        self.config = config;
        if restart_rtcp {
            self.restart_rtcp(s).await;
        }

        Ok(self.config.clone())
    }

    /// Stop the RTCP session (which says goodbye to the old sender) and start a new one if RTCP is
    /// enabled. The old session's sockets must be closed first, the new ones may need the same ports.
    async fn restart_rtcp(&mut self, s: &Subsystem) {
        if let Some(session) = self.rtcp_session.take() {
            session.request_local_shutdown();
            session.join().await.ok();
        }
        if !self.config.rtcp {
            return;
        }
        // RTCP is auxiliary: the stream itself is received with its new configuration either way
        match open_rtcp_legs(&self.config, self.nics.clone()) {
            Ok(legs) => self.rtcp_session = self.rtcp.spawn(s, legs, self.sources.clone()),
            Err(e) => warn!("Could not restart RTCP of receiver '{}': {e}", self.id),
        }
    }
}

/// A change of the audio format needs a new buffer, which only a restart provides.
fn check_restartless_change(
    current: &ReceiverConfig,
    new: &ReceiverConfig,
) -> Result<(), ConfigError> {
    if current.audio_format != new.audio_format {
        return Err(ConfigError::RestartRequired("audio format"));
    }
    Ok(())
}

/// The configuration with only the legs this receiver can receive. Each leg of a redundant (SMPTE ST
/// 2022-7) stream carries a complete copy of it, so without a secondary network interface the
/// receiver receives the primary leg on its own, like a stream without redundancy.
fn receivable_legs(
    mut config: ReceiverConfig,
    nics: &Legs<NetworkInterface>,
    id: &str,
) -> ReceiverConfig {
    if config.legs.secondary.is_some() && nics.secondary.is_none() {
        warn!(
            "Receiver '{id}': the stream is redundant (SMPTE ST 2022-7), but there is no secondary network interface; receiving its primary leg only."
        );
        config.legs.secondary = None;
    }
    config
}

/// Open the sockets of all legs of the receiver.
fn open_legs(
    config: &ReceiverConfig,
    nics: Legs<NetworkInterface>,
) -> ReceiverInternalResult<Legs<ReceiverLegState>> {
    let redundant = config.legs.is_redundant();
    let buffer = config.receive_buffer_size;
    let primary = ReceiverLegState::open(
        Leg::Primary,
        config.legs.primary,
        nics.primary,
        redundant,
        buffer,
    )?;
    let secondary = match (config.legs.secondary, nics.secondary) {
        (None, _) => None,
        (Some(leg), Some(nic)) => Some(ReceiverLegState::open(
            Leg::Secondary,
            leg,
            nic,
            redundant,
            buffer,
        )?),
        (Some(_), None) => return Err(ConfigError::NoSecondaryNic.into()),
    };
    Ok(Legs { primary, secondary })
}

/// Open the RTCP sockets of all legs of the receiver.
fn open_rtcp_legs(
    config: &ReceiverConfig,
    nics: Legs<NetworkInterface>,
) -> ReceiverInternalResult<Legs<RtcpLeg>> {
    let open = |leg, config: ReceiverLeg, nic| {
        RtcpLeg::for_receiver(leg, config.source, config.origin_ip, config.rtcp_port, nic)
    };
    let primary = open(Leg::Primary, config.legs.primary, nics.primary)?;
    let secondary = match (config.legs.secondary, nics.secondary) {
        (None, _) => None,
        (Some(leg), Some(nic)) => Some(open(Leg::Secondary, leg, nic)?),
        (Some(_), None) => return Err(ConfigError::NoSecondaryNic.into()),
    };
    Ok(Legs { primary, secondary })
}

/// How long to wait before receiving again after an unexpected socket error.
const SOCKET_ERROR_BACKOFF: Duration = Duration::from_millis(10);
/// How long to wait for packets before checking for API messages, shutdown and leg timeouts.
const RECEIVE_TIMEOUT: Duration = Duration::from_millis(100);
/// A leg that has not delivered a valid packet for this long is reported as down.
const LEG_TIMEOUT: Duration = Duration::from_millis(100);
/// How often a leg that receives nothing re-joins its multicast group while its interface has a link,
/// see [`rejoin_multicast`].
const REJOIN_INTERVAL: Duration = Duration::from_secs(2);
/// The sequence tracking of a leg that has not delivered valid data for this long is reset, so that a
/// restarted stream is picked up again.
const RESET_TIMEOUT: Duration = Duration::from_secs(1);
/// Whether the timestamp of a packet that does not follow the previous one (lost or reordered
/// packets in between) fits its sequence number. `expected_ts` is the timestamp the packet right
/// after the previous one has, `diff` how many packets later than that this one is (negative for
/// earlier ones). The packets in between may have any of the sizes seen so far.
fn timestamp_consistent(
    expected_ts: u32,
    ts: u32,
    diff: i64,
    frame_range: Option<(u64, u64)>,
) -> bool {
    let Some((min, max)) = frame_range else {
        return false;
    };
    let actual = ts.wrapping_sub(expected_ts) as i32 as i64;
    let (low, high) = if diff >= 0 {
        (diff * min as i64, diff * max as i64)
    } else {
        (diff * max as i64, diff * min as i64)
    };
    (low..=high).contains(&actual)
}

/// How many packets back the receiver remembers which parts of the buffer it has written, so that the
/// second copy of a packet of a redundant stream is skipped. This must cover the skew between the
/// legs: 1024 packets are 128 ms at the smallest packet time of 125 µs. Older packets are written
/// again.
const WRITTEN_WINDOW: usize = 1024;

/// How often packets with inconsistent timestamps are logged at most, per leg. The stats count all of them.
const INCONSISTENT_TIMESTAMP_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// The state of one leg of a receiver: its socket and the sequence tracking of its copy of the stream.
struct ReceiverLegState {
    leg: Leg,
    socket: UdpSocket,
    /// The multicast group the socket has joined, `None` for unicast streams.
    group: Option<IpAddr>,
    interface: String,
    interface_index: u32,
    /// When the multicast group is joined again at the earliest, while nothing is received.
    next_rejoin: Instant,
    /// The configured sender, unspecified for any sender.
    origin_ip: IpAddr,
    /// The sender whose stream is being received, if any sender is accepted.
    current_sender: Option<IpAddr>,
    last_timestamp: Option<u32>,
    last_sequence_number: Option<Seq>,
    /// The number of frames in the last packet, the timestamp of the next one is this much later.
    last_frames: Option<u64>,
    last_valid_data: Option<Instant>,
    up: bool,
    socket_errors: RepeatedErrorLog,
    inconsistent_timestamps: LogLimiter,
    /// The reception of the stream's source on this leg, for RTCP.
    source: SourceTracker,
}

impl ReceiverLegState {
    fn open(
        leg: Leg,
        config: ReceiverLeg,
        nic: NetworkInterface,
        redundant: bool,
        receive_buffer_size: usize,
    ) -> ReceiverInternalResult<Self> {
        let interface = nic.name.clone();
        let interface_index = nic.index;
        let socket = create_rx_socket_with_receive_buffer(config.source, nic, receive_buffer_size)?;
        if redundant {
            // readiness of the sockets of a redundant receiver is checked with poll, receiving must
            // then never block
            socket.set_nonblocking(true)?;
        }
        let group = Some(config.source.ip()).filter(IpAddr::is_multicast);
        Ok(ReceiverLegState {
            leg,
            socket,
            group,
            interface,
            interface_index,
            next_rejoin: Instant::now() + REJOIN_INTERVAL,
            origin_ip: config.origin_ip,
            current_sender: None,
            last_timestamp: None,
            last_sequence_number: None,
            last_frames: None,
            last_valid_data: None,
            up: false,
            socket_errors: RepeatedErrorLog::default(),
            inconsistent_timestamps: LogLimiter::new(INCONSISTENT_TIMESTAMP_LOG_INTERVAL),
            source: SourceTracker::new(Default::default()),
        })
    }

    /// Whether packets from `ip` belong to the stream. Streams of different senders must not be mixed,
    /// so if any sender is accepted, the first one is kept until the sequence tracking is reset.
    fn accepts(&self, ip: IpAddr) -> bool {
        if self.origin_ip.is_unspecified() {
            self.current_sender.is_none_or(|current| current == ip)
        } else {
            self.origin_ip == ip
        }
    }

    fn reset_sequence_tracking(&mut self) {
        self.current_sender = None;
        self.last_sequence_number = None;
        self.last_timestamp = None;
        self.last_frames = None;
    }

    /// While the leg receives nothing, join its multicast group again from time to time, in case the
    /// switch does not know about the membership, e.g. because the cable was plugged in after joining.
    fn rejoin_if_due(&mut self) {
        let Some(group) = self.group else {
            return;
        };
        let now = Instant::now();
        if now < self.next_rejoin {
            return;
        }
        self.next_rejoin = now + REJOIN_INTERVAL;
        // without a link the report would be lost again
        if link_up(&self.interface) == Some(false) {
            return;
        }
        match rejoin_multicast(&self.socket, group, self.interface_index) {
            Ok(()) => debug!(
                "Re-joined multicast group {group} on {} leg ({}).",
                self.leg, self.interface
            ),
            Err(e) => self
                .socket_errors
                .error("Could not re-join multicast group", &e),
        }
    }

    /// Whether the leg has not delivered valid data for at least `timeout`.
    fn idle_for(&self, timeout: Duration) -> bool {
        self.last_valid_data
            .is_none_or(|last| last.elapsed() >= timeout)
    }
}

struct Receiver {
    id: String,
    label: String,
    config: ReceiverConfig,
    clock: Clock,
    api_rx: mpsc::Receiver<ReceiverApiMessage>,
    /// Turns 32-bit media clock timestamps into unwrapped media times. This describes the stream
    /// relative to the local clock, so it is shared by all legs.
    timestamp_offset: Option<u64>,
    /// The packets that have been written to the buffer, shared by all legs: whichever copy of a
    /// packet arrives first is written, later copies are skipped. Packets are identified by their
    /// position in the stream (ingress time / smallest packet size), not by their sequence number:
    /// that is what decides where they are written, and a sender might number the legs differently.
    /// The sequence number of the copy that was written is kept to detect such senders, its ingress
    /// time to count positions anew when the smallest packet size changes.
    written: SeqWindow<WRITTEN_WINDOW, (Seq, u64)>,
    /// The smallest and largest number of frames in a packet of the stream so far. Senders may change
    /// the packet size at any time or alternate between sizes, e.g. 44 and 45 frames for 1 ms at
    /// 44.1 kHz.
    frame_range: Option<(u64, u64)>,
    /// Whether a sender numbering the legs of a redundant stream differently has been reported.
    leg_seq_mismatch_reported: bool,
    monitoring: Monitoring,
    tx: ReceiverBufferProducer,
}

impl Receiver {
    fn run(
        mut self,
        mut legs: Legs<ReceiverLegState>,
        exit: Arc<AtomicBool>,
    ) -> ReceiverInternalResult<()> {
        let mut receive_buffer = [0; 65_535];

        info!("Receiver '{}' started.", self.id);

        self.report_receiver_created(self.tx.buffer_pointer());

        let mut clock_errors = RepeatedErrorLog::default();
        let mut poll_errors = RepeatedErrorLog::default();
        let mut stopped = None;

        while !exit.load(Ordering::SeqCst) {
            // receive data from the socket(s); both legs of a redundant stream write into the same
            // buffer, whichever copy of a packet arrives first fills its place in the buffer

            match &mut legs.secondary {
                None => {
                    // the socket blocks for at most RECEIVE_TIMEOUT
                    self.receive(&mut legs.primary, &mut receive_buffer, &mut clock_errors);
                }
                Some(secondary) => {
                    let primary = &mut legs.primary;
                    match wait_readable([&primary.socket, &secondary.socket], RECEIVE_TIMEOUT) {
                        Ok([primary_readable, secondary_readable]) => {
                            poll_errors.ok("Waiting for RTP packets");
                            if primary_readable {
                                self.receive(primary, &mut receive_buffer, &mut clock_errors);
                            }
                            if secondary_readable {
                                self.receive(secondary, &mut receive_buffer, &mut clock_errors);
                            }
                        }
                        Err(e) => {
                            poll_errors.error("Could not wait for RTP packets", &e);
                            thread::sleep(SOCKET_ERROR_BACKOFF);
                        }
                    }
                }
            }

            self.check_leg_timeouts(&mut legs);

            // check for API messages and shutdown requests

            match self.api_rx.try_recv() {
                Ok(ReceiverApiMessage::Stop(done)) => {
                    info!("Stop of receiver '{}' requested via API.", self.id);
                    stopped = Some(done);
                    break;
                }
                Ok(ReceiverApiMessage::Update(update)) => self.apply(*update, &mut legs),
                Err(mpsc::error::TryRecvError::Empty) => {
                    // no API message, continue
                }
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    warn!("API channel closed, shutting down receiver '{}'.", self.id);
                    break;
                }
            }
        }

        self.report_receiver_destroyed();

        info!("Receiver '{}' stopped.", self.id);

        // the stop request is acknowledged once the receiver has actually stopped
        if let Some(done) = stopped {
            done.send(()).ok();
        }

        Ok(())
    }

    /// Switch to a new configuration. A new source is picked up like a restarted stream: the buffer and
    /// all timing derived from the old stream are reset.
    fn apply(&mut self, update: ReceiverUpdate, legs: &mut Legs<ReceiverLegState>) {
        let ReceiverUpdate {
            config,
            label,
            legs: new_legs,
            done,
        } = update;
        info!("Updating receiver '{}' …", self.id);

        let new_stream = new_legs.is_some()
            || config.legs != self.config.legs
            || config.rtp_offset != self.config.rtp_offset;
        match new_legs {
            // the old sockets are closed here
            Some(new_legs) => *legs = new_legs,
            None => {
                // the sockets stay, a new receive buffer size is applied to them (0: the kernel
                // default again)
                let resize = config.receive_buffer_size != self.config.receive_buffer_size;
                for leg in [Some(&mut legs.primary), legs.secondary.as_mut()]
                    .into_iter()
                    .flatten()
                {
                    if let Some(leg_config) = config.legs.get(leg.leg) {
                        leg.origin_ip = leg_config.origin_ip;
                    }
                    if resize
                        && let Err(e) = set_receive_buffer_size(
                            &SockRef::from(&leg.socket),
                            config.receive_buffer_size,
                        )
                    {
                        warn!(
                            "Could not change the receive buffer of receiver '{}' on {} leg: {e}",
                            self.id, leg.leg
                        );
                    }
                }
            }
        }
        if new_stream {
            for leg in [Some(&mut legs.primary), legs.secondary.as_mut()]
                .into_iter()
                .flatten()
            {
                leg.reset_sequence_tracking();
            }
            self.timestamp_offset = None;
            self.written.reset();
            self.frame_range = None;
            self.leg_seq_mismatch_reported = false;
            self.tx.reset();
        }

        // the link offset may change without a new stream
        self.tx.set_link_offset(config.frames_in_link_offset());
        self.config = config;
        self.label = label;
        self.report_receiver_updated();
        done.send(()).ok();
    }

    /// Receive and process one packet on the given leg, if there is one.
    fn receive(
        &mut self,
        leg: &mut ReceiverLegState,
        receive_buffer: &mut [u8],
        clock_errors: &mut RepeatedErrorLog,
    ) {
        match leg.socket.recv_from(receive_buffer) {
            Ok((len, addr)) => {
                leg.socket_errors.ok("Receiving RTP packets");
                // errors only affect this packet, they never stop the receiver
                match self.clock.current_time() {
                    Ok(time) => {
                        clock_errors.ok("Media clock of receiver");
                        if let Err(e) = self.rtp_data_received(
                            leg,
                            &receive_buffer[..len],
                            addr,
                            time.media_time,
                        ) {
                            clock_errors.error("Could not process RTP packet", &e);
                        }
                    }
                    Err(e) => clock_errors.error("Could not read media clock of receiver", &e),
                }
            }
            Err(e) => match e.kind() {
                io::ErrorKind::WouldBlock
                | io::ErrorKind::TimedOut
                | io::ErrorKind::Interrupted => {
                    // this is expected if no one is actually sending data to this multicast group
                }
                _ => {
                    leg.socket_errors.error("Could not receive RTP packets", &e);
                    // don't spin on persistent errors
                    thread::sleep(SOCKET_ERROR_BACKOFF);
                }
            },
        }
    }

    /// Report legs that stopped delivering packets and reset the sequence tracking of legs that have
    /// been idle for long enough that the stream may have restarted.
    fn check_leg_timeouts(&mut self, legs: &mut Legs<ReceiverLegState>) {
        for leg in [Some(&mut legs.primary), legs.secondary.as_mut()]
            .into_iter()
            .flatten()
        {
            if leg.up && leg.idle_for(LEG_TIMEOUT) {
                leg.up = false;
                self.report_leg_status(leg.leg, false);
            }
            if !leg.up {
                leg.rejoin_if_due();
            }
            if leg.last_sequence_number.is_some() && leg.idle_for(RESET_TIMEOUT) {
                debug!(
                    "No valid RTP data received on {} leg for more than {RESET_TIMEOUT:?}, resetting sequence tracking.",
                    leg.leg
                );
                leg.reset_sequence_tracking();
            }
        }

        if self.timestamp_offset.is_some()
            && legs.primary.idle_for(RESET_TIMEOUT)
            && legs
                .secondary
                .as_ref()
                .is_none_or(|it| it.idle_for(RESET_TIMEOUT))
        {
            debug!(
                "No valid RTP data received for more than {RESET_TIMEOUT:?}, resetting timestamp offset."
            );
            self.timestamp_offset = None;
            self.written.reset();
            self.frame_range = None;
        }
    }

    fn rtp_data_received(
        &mut self,
        leg: &mut ReceiverLegState,
        data: &[u8],
        addr: SocketAddr,
        media_time_at_reception: u64,
    ) -> ReceiverInternalResult<()> {
        if !leg.accepts(addr.ip()) {
            self.report_packet_from_wrong_sender(leg.leg, addr);
            return Ok(());
        }

        let rtp = match RtpReader::new(data) {
            Ok(it) => it,
            Err(e) => {
                self.report_malformed_packet(leg.leg, e);
                return Ok(());
            }
        };

        let seq = rtp.sequence_number();
        // all timestamp tracking below happens in the media clock domain, i.e. with the stream's
        // mediaclk offset already removed; otherwise wrap detection and calibration would be off
        // for any stream with a non-zero offset
        let ts = media_clock_timestamp(rtp.timestamp(), self.config.rtp_offset);

        let mut ts_wrapped = false;
        let mut seq_wrapped = false;

        let frames_in_packet = self.config.frames_in_buffer(rtp.payload().len());
        let index_frames = self.track_packet_size(frames_in_packet);

        if let (Some(last_ts), Some(last_seq)) = (leg.last_timestamp, leg.last_sequence_number) {
            let expected_seq = last_seq.next();
            let expected_ts =
                last_ts.wrapping_add(leg.last_frames.unwrap_or(frames_in_packet) as u32);
            if seq != expected_seq {
                debug!(
                    "Inconsistent sequence number on {} leg: {} (last was {})",
                    leg.leg,
                    u16::from(seq),
                    u16::from(last_seq)
                );

                let diff = seq - expected_seq;
                if timestamp_consistent(expected_ts, ts, diff as i64, self.frame_range) {
                    debug!(
                        "Timestamp of out-of-order packet is consistent with sequence id, queuing it for playout"
                    );
                } else {
                    if let Some(suppressed) = leg.inconsistent_timestamps.due(Instant::now()) {
                        warn!(
                            "Timestamp of out-of-order packet {} on {} leg of receiver '{}' is not consistent with sequence id, discarding it ({suppressed} more since the last warning)",
                            u16::from(seq),
                            leg.leg,
                            self.id
                        );
                    }
                    self.report_inconsistent_timestamp(leg.leg);
                    return Ok(());
                }
            }

            ts_wrapped = ts < last_ts;
            seq_wrapped = u16::from(seq) < u16::from(last_seq);
        }

        if seq_wrapped || self.timestamp_offset.is_none() {
            self.calibrate_timestamp_offset(ts)?;
        }

        if ts_wrapped {
            debug!("RTP timestamp wrapped");
            self.calibrate_timestamp_offset(ts)?;
        }

        leg.current_sender = Some(addr.ip());
        leg.last_sequence_number = Some(seq);
        leg.last_timestamp = Some(ts);
        leg.last_frames = Some(frames_in_packet);

        let Some(ingress_time) = self.unwrapped_timestamp(ts) else {
            return Ok(());
        };

        let link_offset_frames = self.config.frames_in_link_offset();
        let playout_time = ingress_time + link_offset_frames;

        self.report_packet_received(
            leg.leg,
            media_time_at_reception,
            &rtp,
            seq,
            ingress_time,
            playout_time,
        );
        // transit time in timestamp units, for the jitter
        let transit = media_time_at_reception as i64 - ingress_time as i64;
        leg.source
            .packet_received(rtp.ssrc(), u16::from(seq), transit);

        if ingress_time > media_time_at_reception {
            self.report_time_travelling_packet(
                leg.leg,
                media_time_at_reception,
                &rtp,
                ingress_time,
            );
            // slightly early packets come from a sender whose clock or timestamps are ahead, which the
            // stats report; packets a wrap ahead were placed with the wrong wrap offset
            if ingress_time - media_time_at_reception > U32_WRAP / 2 {
                self.calibrate_timestamp_offset(ts)?;
            }
        }

        leg.last_valid_data = Some(Instant::now());
        if !leg.up {
            leg.up = true;
            self.report_leg_status(leg.leg, true);
        }

        if let Some(packet_index) = packet_index(ingress_time, index_frames)
            && let (Reception::Duplicate((first_seq, _)), _) =
                self.written.receive(packet_index, (seq, ingress_time))
        {
            if first_seq != seq && !self.leg_seq_mismatch_reported {
                self.leg_seq_mismatch_reported = true;
                warn!(
                    "Sender of receiver '{}' uses different sequence numbers on the legs of the redundant stream for the same data ({} and {}); this violates SMPTE ST 2022-7, matching copies by timestamp instead.",
                    self.id,
                    u16::from(first_seq),
                    u16::from(seq)
                );
            }
            // the other leg's copy of this packet is already in the buffer
            return Ok(());
        }

        self.tx.write(rtp.payload(), ingress_time);

        Ok(())
    }

    /// Unwrapped media time of a packet, given its timestamp in the media clock domain.
    fn unwrapped_timestamp(&self, media_clock_ts: u32) -> Option<u64> {
        self.timestamp_offset
            .map(|ts_offset| ts_offset + media_clock_ts as u64)
    }

    /// Take note of the size of a packet. Returns the number of frames that positions in the stream
    /// are counted in for duplicate detection: the smallest packet size so far, so that no two packets
    /// ever get the same position, whatever sizes the sender alternates between. When a smaller packet
    /// arrives, positions are counted differently from then on, also those of the packets written
    /// before.
    fn track_packet_size(&mut self, frames_in_packet: u64) -> u64 {
        if frames_in_packet == 0 {
            return self.frame_range.map_or(0, |(min, _)| min);
        }
        match self.frame_range {
            None => {
                self.frame_range = Some((frames_in_packet, frames_in_packet));
            }
            Some((min, max)) if frames_in_packet < min => {
                debug!(
                    "Packet size of receiver '{}' went down to {frames_in_packet} frames.",
                    self.id
                );
                self.frame_range = Some((frames_in_packet, max));
                self.rekey_written(frames_in_packet);
            }
            Some((min, max)) if frames_in_packet > max => {
                self.frame_range = Some((min, frames_in_packet));
            }
            Some(_) => {}
        }
        self.frame_range.map_or(frames_in_packet, |(min, _)| min)
    }

    /// Count the positions of the packets written so far in `index_frames` frames.
    fn rekey_written(&mut self, index_frames: u64) {
        let mut written: Vec<(Seq, u64)> = self.written.values().collect();
        written.sort_unstable_by_key(|(_, ingress_time)| *ingress_time);
        self.written.reset();
        for (seq, ingress_time) in written {
            if let Some(index) = packet_index(ingress_time, index_frames) {
                self.written.receive(index, (seq, ingress_time));
            }
        }
    }

    /// Calibrate the offset that turns a 32-bit media clock timestamp into an unwrapped media time.
    #[instrument(skip(self))]
    fn calibrate_timestamp_offset(&mut self, media_clock_ts: u32) -> ReceiverInternalResult<()> {
        let media_time = self.clock.current_time()?.media_time;
        let Some(offset) = timestamp_wrap_offset(media_time, media_clock_ts) else {
            // Either the clock has wrapped while the packet was in flight or the local clock is not
            // properly synced to PTP. Skipping calibration.
            return Ok(());
        };

        debug!("Sender timestamp has wrapped {} times", offset / U32_WRAP);

        self.report_media_clock_offset_changed(offset, media_clock_ts);

        if self.timestamp_offset != Some(offset) {
            // data received so far was placed using a different offset
            self.tx.reset();
            self.written.reset();
        }

        self.timestamp_offset = Some(offset);

        Ok(())
    }
}

/// Convert an RTP timestamp into the local media clock's 32-bit timestamp domain by removing the
/// stream's mediaclk offset (`a=mediaclk:direct=<offset>`, RFC 7273).
fn media_clock_timestamp(rtp_timestamp: u32, rtp_offset: u32) -> u32 {
    rtp_timestamp.wrapping_sub(rtp_offset)
}

/// The media time of the last 32-bit wrap before `media_time`, i.e. the value that needs to be added to
/// a 32-bit media clock timestamp to get an unwrapped media time.
///
/// Returns `None` if the timestamp is ahead of the local clock's wrapped time, which means the local clock
/// either wrapped while the packet was in flight or is not properly synced.
fn timestamp_wrap_offset(media_time: u64, media_clock_ts: u32) -> Option<u64> {
    let local_wrapped_timestamp = (media_time % U32_WRAP) as u32;
    if local_wrapped_timestamp < media_clock_ts {
        return None;
    }
    Some((media_time / U32_WRAP) * U32_WRAP)
}

mod monitoring {
    use crate::{buffer::AudioBufferPointer, formats::Frames};

    use super::*;

    impl Receiver {
        pub(crate) fn report_receiver_created(&mut self, buffer: AudioBufferPointer) {
            self.monitoring.receiver_state(ReceiverState::Created {
                id: self.id.clone(),
                label: self.label.clone(),
                config: Box::new(self.config.clone()),
                address: buffer,
            });
        }

        pub(crate) fn report_receiver_updated(&mut self) {
            self.monitoring.receiver_state(ReceiverState::Updated {
                id: self.id.clone(),
                label: self.label.clone(),
                config: Box::new(self.config.clone()),
            });
        }

        pub(crate) fn report_packet_received(
            &mut self,
            leg: Leg,
            media_time_at_reception: u64,
            rtp: &RtpReader<'_>,
            seq: Seq,
            ingress_time: Frames,
            playout_time: Frames,
        ) {
            self.monitoring.receiver_stats(RxStats::PacketReceived {
                leg,
                seq,
                payload_len: rtp.payload().len(),
                packet_size: rtp.payload_offset()
                    + rtp.payload().len()
                    + usize::from(rtp.padding().unwrap_or(0)),
                ingress_time,
                playout_time,
                media_time_at_reception,
            });
        }

        pub(crate) fn report_media_clock_offset_changed(
            &mut self,
            offset: u64,
            rtp_timestamp: u32,
        ) {
            self.monitoring
                .receiver_stats(RxStats::MediaClockOffsetChanged(offset, rtp_timestamp));
        }

        pub(crate) fn report_packet_from_wrong_sender(&mut self, leg: Leg, addr: SocketAddr) {
            self.monitoring
                .receiver_stats(RxStats::PacketFromWrongSender(leg, addr.ip()));
        }

        pub(crate) fn report_malformed_packet(&mut self, leg: Leg, e: rtp_rs::RtpReaderError) {
            self.monitoring
                .receiver_stats(RxStats::MalformedRtpPacket(leg, format!("{e:?}")));
        }

        pub(crate) fn report_inconsistent_timestamp(&mut self, leg: Leg) {
            self.monitoring
                .receiver_stats(RxStats::InconsistentTimestamp(leg));
        }

        pub(crate) fn report_time_travelling_packet(
            &mut self,
            leg: Leg,
            media_time_at_reception: u64,
            rtp: &RtpReader<'_>,
            ingress_time: u64,
        ) {
            self.monitoring
                .receiver_stats(RxStats::TimeTravellingPacket {
                    leg,
                    sequence_number: rtp.sequence_number(),
                    ingress_time,
                    media_time_at_reception,
                });
        }

        pub(crate) fn report_leg_status(&mut self, leg: Leg, up: bool) {
            self.monitoring
                .receiver_stats(RxStats::LegStatus { leg, up });
        }

        pub(crate) fn report_receiver_destroyed(&mut self) {
            self.monitoring.receiver_state(ReceiverState::Destroyed {
                id: self.id.clone(),
            });
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::receiver::config::ReceiverLeg;

    /// The stop request is handled on the receiver thread, which is not a runtime thread; stopping must
    /// not panic there.
    #[tokio::test]
    async fn receiver_stops_via_api() {
        use crate::{
            formats::{AudioFormat, FrameFormat, SampleFormat},
            time::UnixMediaClock,
        };
        use pnet::datalink;

        const ID: &str = "stop-via-api";
        // panics on the receiver thread don't fail the test by themselves
        let panicked = Arc::new(AtomicBool::new(false));
        let previous_hook = Arc::new(std::panic::take_hook());
        {
            let panicked = panicked.clone();
            std::panic::set_hook(Box::new(move |info| {
                if thread::current().name() == Some(&format!("receiver {ID}")) {
                    panicked.store(true, Ordering::SeqCst);
                }
                previous_hook(info);
            }));
        }

        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        // a free unicast port
        let source = std::net::UdpSocket::bind("127.0.0.1:0")
            .expect("bound")
            .local_addr()
            .expect("address");
        let config = ReceiverConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 2,
                    sample_format: SampleFormat::L24,
                },
            },
            legs: Legs::single(ReceiverLeg {
                source,
                origin_ip: [127, 0, 0, 1].into(),
                rtcp_port: None,
            }),
            rtp_offset: 0,
            channel_labels: vec![],
            link_offset: "4".parse().expect("valid link offset"),
            delay_calculation_interval: None,
            rtcp: false,
            receive_buffer_size: crate::socket::DEFAULT_RECEIVE_BUFFER_SIZE,
        };

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                let api = start_receiver(
                    "app".to_owned(),
                    ID.to_owned(),
                    "test".to_owned(),
                    Legs::single(iface),
                    config,
                    Clock::System(UnixMediaClock::system_clock(48_000)),
                    Monitoring::disconnected(),
                    &s,
                )
                .await
                .expect("receiver started")
                .0;

                // let the receiver thread start up
                tokio::time::sleep(Duration::from_millis(100)).await;
                // acknowledged once the receiver thread has stopped
                tokio::time::timeout(Duration::from_secs(1), api.stop())
                    .await
                    .expect("receiver stopped");
                tokio::time::sleep(Duration::from_millis(100)).await;

                done_tx.send(()).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        done_rx
            .try_recv()
            .expect("test body completed without panicking");
        assert!(!panicked.load(Ordering::SeqCst), "receiver thread panicked");
    }

    const WRAPS: u64 = 5;

    /// Simulates a sender with the given mediaclk offset and returns the media time the receiver
    /// reconstructs for a packet stamped at `sender_media_time`, received `delay` frames later.
    fn reconstruct(sender_media_time: u64, rtp_offset: u32, delay: u64) -> Option<u64> {
        let rtp_timestamp = ((sender_media_time + rtp_offset as u64) % U32_WRAP) as u32;
        let ts = media_clock_timestamp(rtp_timestamp, rtp_offset);
        let offset = timestamp_wrap_offset(sender_media_time + delay, ts)?;
        Some(offset + ts as u64)
    }

    #[test]
    fn zero_offset_is_reconstructed() {
        let media_time = WRAPS * U32_WRAP + 0x1234_5678;
        assert_eq!(reconstruct(media_time, 0, 48), Some(media_time));
    }

    #[test]
    fn non_zero_offset_is_reconstructed() {
        // RTP timestamp does not wrap: 0x1000 + 0x9000_0000
        let media_time = WRAPS * U32_WRAP + 0x1000;
        assert_eq!(reconstruct(media_time, 0x9000_0000, 48), Some(media_time));
    }

    #[test]
    fn non_zero_offset_is_reconstructed_when_rtp_timestamp_wrapped() {
        // RTP timestamp wraps although the media clock does not: 0x8000_0000 + 0x9000_0000
        let media_time = WRAPS * U32_WRAP + 0x8000_0000;
        assert_eq!(reconstruct(media_time, 0x9000_0000, 48), Some(media_time));
    }

    #[test]
    fn calibration_is_skipped_when_local_clock_wrapped_in_flight() {
        let media_time = (WRAPS + 1) * U32_WRAP - 10;
        assert_eq!(reconstruct(media_time, 0x9000_0000, 48), None);
    }

    /// Each leg of a redundant stream delivers only half of the packets; together they must fill the
    /// buffer without gaps.
    #[tokio::test]
    async fn redundant_legs_complement_each_other() {
        // even packets only on the primary leg, odd ones only on the secondary leg
        receive_redundant(|i| {
            if i % 2 == 0 {
                &[(Leg::Primary, false, 0)]
            } else {
                &[(Leg::Secondary, false, 0)]
            }
        })
        .await;
    }

    /// Both legs deliver every packet, the secondary one after the primary one. The secondary copies
    /// carry different samples, so if any of them were written the buffer content would be wrong.
    #[tokio::test]
    async fn second_copy_of_a_packet_is_skipped() {
        receive_redundant(|_| &[(Leg::Primary, false, 0), (Leg::Secondary, true, 0)]).await;
    }

    /// A sender numbers the legs differently. Copies are matched by their position in the stream, so
    /// the secondary copies are skipped while the primary leg delivers, and once it stops (cable
    /// pulled) all secondary packets are written.
    #[tokio::test]
    async fn copies_are_matched_by_timestamp_not_sequence_number() {
        receive_redundant(|i| {
            if i < 50 {
                &[(Leg::Primary, false, 0), (Leg::Secondary, true, 100)]
            } else {
                &[(Leg::Secondary, false, 100)]
            }
        })
        .await;
    }

    /// Packets alternate between two sizes, as senders do whose packet time is not a whole number of
    /// frames (e.g. 44 and 45 frames for 1 ms at 44.1 kHz). Each packet must be written once, none
    /// may be taken for a copy of another.
    #[tokio::test]
    async fn alternating_packet_sizes_are_received() {
        receive_redundant_sized(|_| &[(Leg::Primary, false, 0)], |i| 44 + i % 2).await;
    }

    #[tokio::test]
    async fn alternating_packet_sizes_are_received_redundantly() {
        receive_redundant_sized(
            |i| {
                if i % 3 == 0 {
                    &[(Leg::Secondary, false, 0)]
                } else {
                    &[(Leg::Primary, false, 0), (Leg::Secondary, true, 0)]
                }
            },
            |i| 44 + i % 2,
        )
        .await;
    }

    /// The sender changes its packet time while the stream runs.
    #[tokio::test]
    async fn packet_size_changes_mid_stream() {
        receive_redundant_sized(
            |_| &[(Leg::Primary, false, 0), (Leg::Secondary, true, 0)],
            |i| if i < 50 { 48 } else { 12 },
        )
        .await;
    }

    #[test]
    fn timestamps_of_lost_packets_may_have_any_size_seen() {
        // two packets of 44 or 45 frames are missing
        assert!(timestamp_consistent(1000, 1000 + 88, 2, Some((44, 45))));
        assert!(timestamp_consistent(1000, 1000 + 90, 2, Some((44, 45))));
        assert!(!timestamp_consistent(1000, 1000 + 91, 2, Some((44, 45))));
        assert!(!timestamp_consistent(1000, 1000 + 87, 2, Some((44, 45))));
        // a late packet, across the wrap
        assert!(timestamp_consistent(
            10,
            10u32.wrapping_sub(48),
            -1,
            Some((48, 48))
        ));
        assert!(!timestamp_consistent(10, 10, -1, Some((48, 48))));
        assert!(!timestamp_consistent(10, 10, 0, None));
    }

    /// Send a stream to a redundant receiver and check that the buffer holds the expected samples.
    /// `route` gives the legs each packet is sent on, in order, whether that copy is corrupted
    /// (carries samples other than the expected ones) and the offset added to its sequence number.
    async fn receive_redundant(route: fn(u64) -> &'static [(Leg, bool, u16)]) {
        receive_redundant_sized(route, |_| 48).await
    }

    /// Like [`receive_redundant`], with `frames(i)` frames in packet `i`.
    async fn receive_redundant_sized(
        route: fn(u64) -> &'static [(Leg, bool, u16)],
        frames_in: fn(u64) -> u64,
    ) {
        use crate::{
            buffer::receiver::ReadResult,
            formats::{AudioFormat, FrameFormat, SampleFormat, SampleReader, SampleWriter},
            time::UnixMediaClock,
        };
        use pnet::datalink;
        use rtp_rs::RtpPacketBuilder;

        const PACKETS: u64 = 100;
        const CHANNELS: usize = 2;
        let sample_format = SampleFormat::L24;
        // the first frame of each packet, and of the end of the stream
        let starts: Vec<u64> = (0..=PACKETS)
            .scan(0, |next, i| {
                let start = *next;
                *next += frames_in(i);
                Some(start)
            })
            .collect();
        let total_frames = starts[PACKETS as usize];

        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let free_port = || {
            std::net::UdpSocket::bind("127.0.0.1:0")
                .expect("bound")
                .local_addr()
                .expect("address")
        };
        let (primary, secondary) = (free_port(), free_port());
        let leg = |source| ReceiverLeg {
            source,
            origin_ip: [127, 0, 0, 1].into(),
            rtcp_port: None,
        };
        let config = ReceiverConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: CHANNELS,
                    sample_format,
                },
            },
            legs: Legs::redundant(leg(primary), leg(secondary)),
            rtp_offset: 0,
            channel_labels: vec![],
            link_offset: "4".parse().expect("valid link offset"),
            delay_calculation_interval: None,
            rtcp: false,
            receive_buffer_size: crate::socket::DEFAULT_RECEIVE_BUFFER_SIZE,
        };

        let mut clock = Clock::System(UnixMediaClock::system_clock(48_000));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                let mut api = start_receiver(
                    "app".to_owned(),
                    "redundant".to_owned(),
                    "test".to_owned(),
                    Legs::redundant(iface.clone(), iface),
                    config,
                    clock.clone(),
                    Monitoring::disconnected(),
                    &s,
                )
                .await
                .expect("receiver started")
                .0;

                // the value of a frame's first channel, never 0 so that gaps are noticed
                let value = |frame: u64| ((frame + 1) * 1000) as f32 / (1 << 23) as f32;

                // packets from the recent past, so they are still in the buffer when read
                let start = clock.current_time().expect("time").media_time - total_frames - 10 * 48;
                let sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("bound");
                let mut packet = [0u8; 2048];
                for i in 0..PACKETS {
                    let first_frame = starts[i as usize];
                    let mut payload = vec![0u8; frames_in(i) as usize * CHANNELS * 3];
                    for &(leg, corrupted, seq_offset) in route(i) {
                        for (frame, samples) in payload.chunks_mut(CHANNELS * 3).enumerate() {
                            let frame = first_frame + frame as u64;
                            let value = if corrupted {
                                -value(frame)
                            } else {
                                value(frame)
                            };
                            sample_format.write_sample(value, &mut samples[..3]);
                        }
                        let len = RtpPacketBuilder::new()
                            .payload_type(98)
                            .sequence(Seq::from((i as u16).wrapping_add(seq_offset)))
                            .timestamp(((start + first_frame) % U32_WRAP) as u32)
                            .payload(&payload)
                            .build_into(&mut packet)
                            .expect("packet built");
                        let target = match leg {
                            Leg::Primary => primary,
                            Leg::Secondary => secondary,
                        };
                        sender.send_to(&packet[..len], target).expect("sent");
                    }
                }

                let frames = total_frames as usize;
                let mut left = vec![0.0f32; frames];
                let deadline = Instant::now() + Duration::from_secs(1);
                loop {
                    let buffers = [Some(left.as_mut_slice())].into_iter();
                    match api.receive(buffers, start, frames).expect("read") {
                        ReadResult::Ok(_) => break,
                        ReadResult::NotReady(_) if Instant::now() < deadline => {
                            tokio::time::sleep(Duration::from_millis(10)).await
                        }
                        _ => panic!("data not received"),
                    }
                }

                for (frame, sample) in left.iter().enumerate() {
                    let mut expected = [0u8; 3];
                    sample_format.write_sample(value(frame as u64), &mut expected);
                    let expected: f32 = sample_format.read_sample(&expected);
                    assert_eq!(*sample, expected, "frame {frame}");
                }

                api.stop().await;
                done_tx.send(()).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        done_rx
            .try_recv()
            .expect("test body completed without panicking");
    }

    /// A running receiver switches to a new source, shares its new link offset with copies of its
    /// original configuration, and refuses changes that need a restart.
    #[tokio::test(flavor = "multi_thread")]
    async fn receiver_is_updated_live() {
        use crate::{
            buffer::receiver::ReadResult,
            formats::{AudioFormat, FrameFormat, SampleFormat, SampleReader, SampleWriter},
            time::UnixMediaClock,
        };
        use pnet::datalink;
        use rtp_rs::RtpPacketBuilder;

        const FRAMES_PER_PACKET: u64 = 48;
        const PACKETS: u64 = 20;
        let sample_format = SampleFormat::L24;

        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let free_port = || {
            std::net::UdpSocket::bind("127.0.0.1:0")
                .expect("bound")
                .local_addr()
                .expect("address")
        };
        let (old_source, new_source) = (free_port(), free_port());
        let leg = |source| ReceiverLeg {
            source,
            origin_ip: [127, 0, 0, 1].into(),
            rtcp_port: None,
        };
        let config = ReceiverConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 1,
                    sample_format,
                },
            },
            legs: Legs::single(leg(old_source)),
            rtp_offset: 0,
            channel_labels: vec![],
            link_offset: "4".parse().expect("valid link offset"),
            delay_calculation_interval: None,
            rtcp: false,
            receive_buffer_size: crate::socket::DEFAULT_RECEIVE_BUFFER_SIZE,
        };
        // what the reading side holds on to
        let reader_config = config.clone();

        let mut clock = Clock::System(UnixMediaClock::system_clock(48_000));
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                let (mut api, control) = start_receiver(
                    "app".to_owned(),
                    "app/rx/1".to_owned(),
                    "test".to_owned(),
                    Legs::single(iface),
                    config.clone(),
                    clock.clone(),
                    Monitoring::disconnected(),
                    &s,
                )
                .await
                .expect("receiver started");

                let mut format = config.clone();
                format.audio_format.frame_format.channels = 2;
                let refused = control
                    .update(format, "test".to_owned())
                    .await
                    .expect("update queued")
                    .await;
                assert!(
                    matches!(
                        refused,
                        Err(ReceiverInternalError::ConfigError(
                            ConfigError::RestartRequired(_)
                        ))
                    ),
                    "{refused:?}"
                );
                assert_eq!(reader_config.link_offset.get(), 4.0);

                let mut updated = config.clone();
                updated.legs = Legs::single(leg(new_source));
                updated.link_offset = "8".parse().expect("valid link offset");
                let applied = control
                    .update(updated, "renamed".to_owned())
                    .await
                    .expect("update queued")
                    .await
                    .expect("receiver updated");
                assert_eq!(applied.legs.primary.source, new_source);
                assert_eq!(reader_config.link_offset.get(), 8.0);

                let value = |frame: u64| ((frame + 1) * 1000) as f32 / (1 << 23) as f32;
                let start = clock.current_time().expect("time").media_time
                    - (PACKETS + 10) * FRAMES_PER_PACKET;
                let sender = std::net::UdpSocket::bind("127.0.0.1:0").expect("bound");
                let mut payload = vec![0u8; FRAMES_PER_PACKET as usize * 3];
                let mut packet = [0u8; 2048];
                for i in 0..PACKETS {
                    for (frame, sample) in payload.chunks_mut(3).enumerate() {
                        sample_format
                            .write_sample(value(i * FRAMES_PER_PACKET + frame as u64), sample);
                    }
                    let len = RtpPacketBuilder::new()
                        .payload_type(98)
                        .sequence(Seq::from(i as u16))
                        .timestamp(((start + i * FRAMES_PER_PACKET) % U32_WRAP) as u32)
                        .payload(&payload)
                        .build_into(&mut packet)
                        .expect("packet built");
                    sender.send_to(&packet[..len], new_source).expect("sent");
                }

                let frames = (PACKETS * FRAMES_PER_PACKET) as usize;
                let mut samples = vec![0.0f32; frames];
                let deadline = Instant::now() + Duration::from_secs(1);
                loop {
                    let buffers = [Some(samples.as_mut_slice())].into_iter();
                    match api.receive(buffers, start, frames).expect("read") {
                        ReadResult::Ok(_) => break,
                        ReadResult::NotReady(_) if Instant::now() < deadline => {
                            tokio::time::sleep(Duration::from_millis(10)).await
                        }
                        _ => panic!("data from the new source not received"),
                    }
                }
                for (frame, sample) in samples.iter().enumerate() {
                    let mut expected = [0u8; 3];
                    sample_format.write_sample(value(frame as u64), &mut expected);
                    let expected: f32 = sample_format.read_sample(&expected);
                    assert_eq!(*sample, expected, "frame {frame}");
                }

                api.stop().await;
                done_tx.send(()).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        done_rx
            .try_recv()
            .expect("test body completed without panicking");
    }

    #[tokio::test]
    async fn receivers_of_any_sender_keep_the_current_one() {
        let iface = pnet::datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let open = |origin_ip| {
            let config = ReceiverLeg {
                source: ([127, 0, 0, 1], 0).into(),
                origin_ip,
                rtcp_port: None,
            };
            ReceiverLegState::open(Leg::Primary, config, iface.clone(), false, 0).expect("leg")
        };
        let [first, second] = [[10, 0, 0, 1], [10, 0, 0, 2]].map(IpAddr::from);

        let leg = open(first);
        assert!(leg.accepts(first));
        assert!(!leg.accepts(second));

        let mut leg = open([0, 0, 0, 0].into());
        assert!(leg.accepts(first));
        assert!(leg.accepts(second));
        leg.current_sender = Some(first);
        assert!(leg.accepts(first));
        assert!(!leg.accepts(second));
        // the stream stopped
        leg.reset_sequence_tracking();
        assert!(leg.accepts(second));
    }

    #[tokio::test]
    async fn redundant_stream_is_received_on_its_primary_leg_without_a_secondary_nic() {
        use crate::formats::{AudioFormat, FrameFormat, SampleFormat};
        use pnet::datalink;

        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let leg = ReceiverLeg {
            source: ([127, 0, 0, 1], 0).into(),
            origin_ip: [127, 0, 0, 1].into(),
            rtcp_port: None,
        };
        let config = ReceiverConfig {
            id: 1,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 2,
                    sample_format: SampleFormat::L24,
                },
            },
            legs: Legs::redundant(leg, leg),
            rtp_offset: 0,
            channel_labels: vec![],
            link_offset: "4".parse().expect("valid link offset"),
            delay_calculation_interval: None,
            rtcp: false,
            receive_buffer_size: crate::socket::DEFAULT_RECEIVE_BUFFER_SIZE,
        };
        // opening both legs needs both interfaces
        assert!(matches!(
            open_legs(&config, Legs::single(iface.clone())),
            Err(crate::error::ReceiverInternalError::ConfigError(
                ConfigError::NoSecondaryNic
            ))
        ));

        // with both interfaces, both legs are received
        let both = receivable_legs(
            config.clone(),
            &Legs::redundant(iface.clone(), iface.clone()),
            "test",
        );
        assert!(both.legs.is_redundant());

        // with only a primary interface, the primary leg is received on its own
        let primary_only = receivable_legs(config.clone(), &Legs::single(iface.clone()), "test");
        assert_eq!(primary_only.legs.primary, config.legs.primary);
        assert!(primary_only.legs.secondary.is_none());
        let legs = open_legs(&primary_only, Legs::single(iface)).expect("primary leg opened");
        assert!(legs.secondary.is_none());
    }
}
