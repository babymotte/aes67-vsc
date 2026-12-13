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
    error::{ConfigError, ReceiverInternalResult},
    legs::Legs,
    monitoring::{Monitoring, ReceiverState, RxStats},
    receiver::{
        api::{ReceiverApi, ReceiverApiMessage},
        config::ReceiverConfig,
    },
    socket::create_rx_socket,
    time::{Clock, MediaClock},
    utils::{RepeatedErrorLog, U32_WRAP, set_realtime_priority},
};
use pnet::datalink::NetworkInterface;
use rtp_rs::{RtpReader, Seq};
use std::{
    io,
    net::{SocketAddr, UdpSocket},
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

#[instrument(skip(clock, monitoring, subsys))]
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
) -> ReceiverInternalResult<ReceiverApi> {
    let receiver_id = id.clone();
    let (api_tx, api_rx) = mpsc::channel(1024);
    let (tx, rx) = receiver_buffer_channel(config.clone(), monitoring.clone());
    if config.legs.is_redundant() {
        return Err(ConfigError::RedundancyNotSupported.into());
    }
    let socket = create_rx_socket(config.legs.primary.source, nics.primary)?;

    let subsystem_name = id.clone();
    let subsystem = async move |s: Subsystem| {
        let receiver = Receiver {
            id,
            label,
            config,
            clock,
            api_rx,
            last_sequence_number: None,
            last_timestamp: None,
            timestamp_offset: None,
            socket,
            monitoring,
            tx,
            last_valid_data: Instant::now(),
        };

        let (tx, rx) = oneshot::channel();
        let exit = Arc::new(AtomicBool::new(false));
        let exit_clone = exit.clone();
        let rid = receiver_id.clone();

        thread::Builder::new()
            .name(format!("receiver {rid}"))
            .spawn(move || {
                set_realtime_priority();
                let res = receiver.run(exit_clone);
                tx.send(res).ok();
                info!("Receiver thread for '{}' stopped.", rid);
            })?;

        select! {
            _ = s.shutdown_requested() => {
                info!("Shutdown of receiver '{}' requested via subsystem shutdown.", receiver_id);
                exit.store(true, Ordering::SeqCst);
                Ok(())
            }
            res = rx => {
                s.request_local_shutdown();
                res?
            }
        }
    };

    subsys.spawn(subsystem_name.clone(), subsystem);

    info!("Receiver '{subsystem_name}' started successfully.");

    Ok(ReceiverApi::new(api_tx, rx))
}

/// How long to wait before receiving again after an unexpected socket error.
const SOCKET_ERROR_BACKOFF: Duration = Duration::from_millis(10);

struct Receiver {
    id: String,
    label: String,
    config: ReceiverConfig,
    clock: Clock,
    api_rx: mpsc::Receiver<ReceiverApiMessage>,
    last_timestamp: Option<u32>,
    last_sequence_number: Option<Seq>,
    timestamp_offset: Option<u64>,
    socket: UdpSocket,
    monitoring: Monitoring,
    tx: ReceiverBufferProducer,
    last_valid_data: Instant,
}

impl Receiver {
    fn run(mut self, exit: Arc<AtomicBool>) -> ReceiverInternalResult<()> {
        let mut receive_buffer = [0; 65_535];

        info!("Receiver '{}' started.", self.id);

        self.report_receiver_created(self.tx.buffer_pointer());

        let mut socket_errors = RepeatedErrorLog::default();
        let mut clock_errors = RepeatedErrorLog::default();
        let mut stopped = None;

        while !exit.load(Ordering::SeqCst) {
            // receive data from socket

            match self.socket.recv_from(&mut receive_buffer) {
                Ok((len, addr)) => {
                    socket_errors.ok("Receiving RTP packets");
                    // errors only affect this packet, they never stop the receiver
                    match self.clock.current_time() {
                        Ok(time) => {
                            clock_errors.ok("Media clock of receiver");
                            if let Err(e) = self.rtp_data_received(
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
                        socket_errors.error("Could not receive RTP packets", &e);
                        // don't spin on persistent errors
                        thread::sleep(SOCKET_ERROR_BACKOFF);
                    }
                },
            }

            // check for API messages and shutdown requests

            match self.api_rx.try_recv() {
                Ok(ReceiverApiMessage::Stop(done)) => {
                    info!("Stop of receiver '{}' requested via API.", self.id);
                    stopped = Some(done);
                    break;
                }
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

    fn rtp_data_received(
        &mut self,
        data: &[u8],
        addr: SocketAddr,
        media_time_at_reception: u64,
    ) -> ReceiverInternalResult<()> {
        if addr.ip() != self.config.legs.primary.origin_ip {
            self.report_packet_from_wrong_sender(addr);
            return Ok(());
        }

        let rtp = match RtpReader::new(data) {
            Ok(it) => it,
            Err(e) => {
                self.report_malformed_packet(e);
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

        if self.last_valid_data.elapsed().as_secs() >= 1 {
            warn!(
                "No valid RTP data received for more than 1 second, resetting sequence tracking."
            );
            self.reset_sequence_tracking();
        }

        if let (Some(last_ts), Some(last_seq)) = (self.last_timestamp, self.last_sequence_number) {
            let expected_seq = last_seq.next();
            let expected_ts = last_ts.wrapping_add(frames_in_packet as u32);
            if seq != expected_seq {
                debug!(
                    "Inconsistent sequence number: {} (last was {})",
                    u16::from(seq),
                    u16::from(last_seq)
                );

                let diff = seq - expected_seq;
                let consistent_ts = expected_ts as i64 + frames_in_packet as i64 * diff as i64;
                if consistent_ts == ts as i64 {
                    debug!(
                        "Timestamp of out-of-order packet is consistent with sequence id, queuing it for playout"
                    );
                    if let Some(ts_offset) = self.timestamp_offset {
                        self.report_out_of_order_packet(&rtp, expected_seq, expected_ts, ts_offset);
                    }
                } else {
                    warn!(
                        "Timestamp of out-of-order packet {} is not consistent with sequence id, discarding it",
                        u16::from(rtp.sequence_number())
                    );
                    self.report_inconsistent_timestamp();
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

        self.last_sequence_number = Some(seq);
        self.last_timestamp = Some(ts);

        let Some(ingress_time) = self.unwrapped_timestamp(ts) else {
            return Ok(());
        };

        let link_offset_frames = self.config.frames_in_link_offset();
        let playout_time = ingress_time + link_offset_frames;

        self.report_packet_received(
            media_time_at_reception,
            &rtp,
            seq,
            ingress_time,
            playout_time,
        );

        if ingress_time > media_time_at_reception {
            self.report_time_travelling_packet(media_time_at_reception, &rtp, ingress_time);
            self.calibrate_timestamp_offset(ts)?;
            // TODO check how far packet is off and if it is save to insert into the buffer
            // return Ok(());
        }

        self.last_valid_data = Instant::now();

        self.tx.write(rtp.payload(), ingress_time);

        Ok(())
    }

    /// Unwrapped media time of a packet, given its timestamp in the media clock domain.
    fn unwrapped_timestamp(&self, media_clock_ts: u32) -> Option<u64> {
        self.timestamp_offset
            .map(|ts_offset| ts_offset + media_clock_ts as u64)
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
        }

        self.timestamp_offset = Some(offset);

        Ok(())
    }

    fn reset_sequence_tracking(&mut self) {
        self.last_sequence_number = None;
        self.last_timestamp = None;
        self.timestamp_offset = None;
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
                config: self.config.clone(),
                address: buffer,
            });
        }

        pub(crate) fn report_packet_received(
            &mut self,
            media_time_at_reception: u64,
            rtp: &RtpReader<'_>,
            seq: Seq,
            ingress_time: Frames,
            playout_time: Frames,
        ) {
            self.monitoring.receiver_stats(RxStats::PacketReceived {
                seq,
                payload_len: rtp.payload().len(),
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

        pub(crate) fn report_packet_from_wrong_sender(&mut self, addr: SocketAddr) {
            self.monitoring
                .receiver_stats(RxStats::PacketFromWrongSender(addr.ip()));
        }

        pub(crate) fn report_malformed_packet(&mut self, e: rtp_rs::RtpReaderError) {
            self.monitoring
                .receiver_stats(RxStats::MalformedRtpPacket(format!("{e:?}")));
        }

        pub(crate) fn report_inconsistent_timestamp(&mut self) {
            self.monitoring
                .receiver_stats(RxStats::InconsistentTimestamp);
        }

        pub(crate) fn report_out_of_order_packet(
            &mut self,
            rtp: &RtpReader<'_>,
            expected_seq: Seq,
            expected_ts: u32,
            ts_offset: u64,
        ) {
            self.monitoring.receiver_stats(RxStats::OutOfOrderPacket {
                expected_timestamp: ts_offset + expected_ts as u64,
                expected_sequence_number: expected_seq,
                actual_sequence_number: rtp.sequence_number(),
            });
        }

        pub(crate) fn report_time_travelling_packet(
            &mut self,
            media_time_at_reception: u64,
            rtp: &RtpReader<'_>,
            ingress_time: u64,
        ) {
            self.monitoring
                .receiver_stats(RxStats::TimeTravellingPacket {
                    sequence_number: rtp.sequence_number(),
                    ingress_time,
                    media_time_at_reception,
                });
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
            }),
            rtp_offset: 0,
            channel_labels: vec![],
            link_offset: "4".parse().expect("valid link offset"),
            delay_calculation_interval: None,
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
                .expect("receiver started");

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
}
