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

//! The real-time engine that moves audio between the streams and the device channels.
//!
//! The engine is split in two halves. [`EngineRt`] is owned by the audio backend and called from its
//! real-time thread once per cycle: it never blocks and only allocates when a cycle is longer than any
//! before. [`EngineHandle`] is owned by the control side, which adds and removes streams and changes the
//! routing through a bounded command queue. Streams removed from the engine are handed back through a
//! second queue, so that they are dropped outside the real-time thread.

use aes67_rs::{
    buffer::receiver::ReadResult,
    formats::{Frames, SessionId},
    monitoring::{Monitoring, RxStats},
    receiver::{api::ReceiverApi, config::ReceiverConfig},
    sender::{api::SenderApi, config::SenderConfig},
};
use aes67_rs_vsc_management_agent::routing::{ReceiverChannel, Routing};
use std::{
    sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel},
    time::Duration,
};
use thiserror::Error;
use tokio::time::{Instant, sleep};

/// The largest number of streams of each kind (senders, receivers) the engine holds.
pub const MAX_STREAMS: usize = 256;

/// Commands that can wait for the real-time thread at once. Each stream change is one command.
const COMMAND_QUEUE_CAPACITY: usize = 2 * MAX_STREAMS + 16;

/// How long removing a stream waits for the real-time thread to let go of it. A backend that has stopped
/// processing never does; the stream is then dropped once the backend has stopped.
const REMOVAL_TIMEOUT: Duration = Duration::from_millis(500);

/// The period length buffers are prepared for before the backend reports its own.
const INITIAL_MAX_FRAMES: usize = 1024;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum EngineError {
    #[error("the audio engine holds the maximum of {MAX_STREAMS} streams")]
    TooManyStreams,
    #[error("the audio engine does not process commands, the audio device may have stopped")]
    QueueFull,
    #[error("the audio engine has stopped")]
    Stopped,
}

/// The device channels carrying audio from the network to the host, filled by the engine.
pub trait DeviceInputs {
    /// The buffer of device input `index` for the current cycle, if the device has that input.
    fn input(&mut self, index: usize) -> Option<&mut [f32]>;
}

/// The device channels carrying audio from the host to the network, read by the engine.
pub trait DeviceOutputs {
    /// The buffer of device output `index` for the current cycle, if the device has that output.
    fn output(&self, index: usize) -> Option<&[f32]>;

    /// How many frames before the start of the current cycle the oldest audio in device output `index`
    /// was captured. Audio computed by software in the current cycle has none.
    fn capture_latency(&self, _index: usize) -> Frames {
        0
    }
}

enum Command {
    AddReceiver(Box<RxStream>),
    RemoveReceiver(SessionId),
    AddSender(Box<TxStream>),
    RemoveSender(SessionId),
    SetRouting(Box<RtRouting>),
}

enum Retired {
    Receiver(Box<RxStream>),
    Sender(Box<TxStream>),
    Routing(#[allow(dead_code)] Box<RtRouting>),
}

/// The routing in the form the real-time thread looks it up in.
#[derive(Default)]
struct RtRouting {
    inputs: Vec<Option<ReceiverChannel>>,
    senders: Vec<(SessionId, Vec<Option<usize>>)>,
}

impl From<&Routing> for RtRouting {
    fn from(routing: &Routing) -> Self {
        Self {
            inputs: routing.inputs.clone(),
            senders: routing
                .senders
                .iter()
                .map(|(id, outputs)| (*id, outputs.clone()))
                .collect(),
        }
    }
}

struct RxStream {
    id: SessionId,
    api: ReceiverApi,
    config: ReceiverConfig,
    monitoring: Monitoring,
    muted: bool,
    /// The decoded audio of the current cycle, one buffer per channel.
    channels: Vec<Vec<f32>>,
}

impl RxStream {
    /// Read the frames to be played out at `playout_time` into the channel buffers, or silence if they
    /// are not available.
    fn read(&mut self, playout_time: Frames, frames: usize) {
        for channel in &mut self.channels {
            if channel.len() < frames {
                // only happens when a cycle is longer than any before
                channel.resize(frames, 0.0);
            }
        }

        // a link offset long enough means all frames of this cycle have arrived by now; waiting for
        // missing ones would block the real-time thread, so the cycle is muted instead and the receiver
        // stats report the link offset that would have been needed
        let ingress_time = playout_time.saturating_sub(self.config.frames_in_link_offset());
        let buffers = self.channels.iter_mut().map(|c| Some(&mut c[..frames]));
        match self.api.receive(buffers, ingress_time, frames) {
            Ok(ReadResult::Ok(_)) => self.set_muted(false),
            _ => {
                for channel in &mut self.channels {
                    channel[..frames].fill(0.0);
                }
                self.set_muted(true);
            }
        }
    }

    fn set_muted(&mut self, muted: bool) {
        if self.muted != muted {
            self.muted = muted;
            self.monitoring.receiver_stats(RxStats::Muted(muted));
        }
    }
}

struct TxStream {
    id: SessionId,
    api: SenderApi,
    channels: usize,
    packet_time_frames: Frames,
    /// Consecutive periods that could not be sent, for debug logging.
    #[cfg(debug_assertions)]
    failed_periods: usize,
}

impl Drop for TxStream {
    fn drop(&mut self) {
        self.api.stop();
    }
}

/// The half of the engine the audio backend calls from its real-time thread.
// streams stay in the boxes they arrive in and are handed back in, so the real-time thread never
// allocates or frees memory for them
#[allow(clippy::vec_box)]
pub struct EngineRt {
    commands: Receiver<Command>,
    retired: SyncSender<Retired>,
    receivers: Vec<Box<RxStream>>,
    senders: Vec<Box<TxStream>>,
    routing: Box<RtRouting>,
    silence: Vec<f32>,
}

/// The half of the engine the control side uses to change what the real-time thread does.
pub struct EngineHandle {
    commands: SyncSender<Command>,
    retired: Receiver<Retired>,
    receivers: usize,
    senders: usize,
    max_frames: usize,
}

/// Create a new engine without streams and with an empty routing.
pub fn engine() -> (EngineHandle, EngineRt) {
    let (commands_tx, commands_rx) = sync_channel(COMMAND_QUEUE_CAPACITY);
    // removals and routing changes are the only things handed back, so this can never fill up
    let (retired_tx, retired_rx) = sync_channel(COMMAND_QUEUE_CAPACITY);
    (
        EngineHandle {
            commands: commands_tx,
            retired: retired_rx,
            receivers: 0,
            senders: 0,
            max_frames: INITIAL_MAX_FRAMES,
        },
        EngineRt {
            commands: commands_rx,
            retired: retired_tx,
            receivers: Vec::with_capacity(MAX_STREAMS),
            senders: Vec::with_capacity(MAX_STREAMS),
            routing: Box::default(),
            silence: vec![0.0; INITIAL_MAX_FRAMES],
        },
    )
}

impl EngineRt {
    /// Apply the changes the control side has requested. Call once at the start of every cycle.
    pub fn update(&mut self) {
        while let Ok(command) = self.commands.try_recv() {
            self.apply(command);
        }
    }

    fn apply(&mut self, command: Command) {
        match command {
            Command::AddReceiver(rx) => self.receivers.push(rx),
            Command::RemoveReceiver(id) => {
                if let Some(index) = self.receivers.iter().position(|r| r.id == id) {
                    let rx = self.receivers.swap_remove(index);
                    self.retire(Retired::Receiver(rx));
                }
            }
            Command::AddSender(tx) => self.senders.push(tx),
            Command::RemoveSender(id) => {
                if let Some(index) = self.senders.iter().position(|s| s.id == id) {
                    let tx = self.senders.swap_remove(index);
                    self.retire(Retired::Sender(tx));
                }
            }
            Command::SetRouting(routing) => {
                let old = std::mem::replace(&mut self.routing, routing);
                self.retire(Retired::Routing(old));
            }
        }
    }

    /// Hand something the real-time thread no longer uses to the control side to drop it there.
    fn retire(&mut self, retired: Retired) {
        // the queue is as large as the command queue, so it is only full if the control side has gone
        // away; then the real-time thread has to drop it itself
        if let Err(TrySendError::Full(it) | TrySendError::Disconnected(it)) =
            self.retired.try_send(retired)
        {
            drop(it);
        }
    }

    /// The shortest packet time of the senders, if there are any, e.g. to decide how far the backend's
    /// clock may drift before it has to be corrected.
    pub fn min_packet_time_frames(&self) -> Option<Frames> {
        self.senders.iter().map(|s| s.packet_time_frames).min()
    }

    /// Fill the device inputs with `frames` frames of the receivers' audio to be played out starting at
    /// media time `playout_time`. Unpatched inputs and those of muted receivers get silence.
    pub fn capture(&mut self, playout_time: Frames, frames: usize, inputs: &mut impl DeviceInputs) {
        for rx in &mut self.receivers {
            rx.read(playout_time, frames);
        }

        // every input of the device is written, also those the routing does not know (yet)
        for index in 0.. {
            let Some(buffer) = inputs.input(index) else {
                break;
            };
            let frames = frames.min(buffer.len());
            let source = self.routing.inputs.get(index).copied().flatten();
            let samples = source.and_then(|source| {
                self.receivers
                    .iter()
                    .find(|r| r.id == source.receiver)
                    .and_then(|r| r.channels.get(source.channel))
            });
            match samples {
                Some(samples) => buffer[..frames].copy_from_slice(&samples[..frames]),
                None => buffer[..frames].fill(0.0),
            }
        }
    }

    /// Send `frames` frames of the device outputs that start at media time `cycle_start` to the senders
    /// patched to them. `compensation` frames are repeated (if positive) or dropped (if negative) to make
    /// up for the backend's clock drifting from the media clock.
    pub fn playback(
        &mut self,
        cycle_start: Frames,
        frames: usize,
        compensation: i64,
        outputs: &impl DeviceOutputs,
    ) {
        if self.silence.len() < frames {
            // only happens when a cycle is longer than any before
            self.silence.resize(frames, 0.0);
        }
        let silence = &self.silence[..frames];

        for tx in &mut self.senders {
            let patch = self
                .routing
                .senders
                .iter()
                .find(|(id, _)| *id == tx.id)
                .map(|(_, outputs)| outputs.as_slice())
                .unwrap_or_default();

            // the period's first frame was captured the capture latency before this cycle started
            let latency = patch
                .iter()
                .flatten()
                .map(|o| outputs.capture_latency(*o))
                .max()
                .unwrap_or(0);
            tx.api
                .start_write(cycle_start.saturating_sub(latency), frames, compensation);

            for channel in 0..tx.channels {
                let samples = patch
                    .get(channel)
                    .copied()
                    .flatten()
                    .and_then(|o| outputs.output(o))
                    .map(|samples| &samples[..frames.min(samples.len())])
                    .unwrap_or(silence);
                tx.api.write_channel(channel, samples);
            }

            let _result = tx.api.end_write();
            #[cfg(debug_assertions)]
            log_send_result(tx, &_result);
        }
    }
}

/// Log failed periods without flooding the log: only the first failure and the recovery are logged.
#[cfg(debug_assertions)]
fn log_send_result(tx: &mut TxStream, result: &Result<(), aes67_rs::error::SenderInternalError>) {
    match result {
        Ok(()) if tx.failed_periods > 0 => {
            tracing::warn!(
                "Sender {} recovered after {} periods could not be sent.",
                tx.id,
                tx.failed_periods
            );
            tx.failed_periods = 0;
        }
        Ok(()) => {}
        Err(e) => {
            if tx.failed_periods == 0 {
                tracing::error!("Sender {} could not send a period: {e}", tx.id);
            }
            tx.failed_periods += 1;
        }
    }
}

impl EngineHandle {
    /// Prepare buffers of streams added from now on for periods of up to `frames` frames, so that the
    /// real-time thread does not have to grow them.
    pub fn set_max_frames(&mut self, frames: usize) {
        self.max_frames = frames;
    }

    fn send(&self, command: Command) -> Result<(), EngineError> {
        self.commands.try_send(command).map_err(|e| match e {
            TrySendError::Full(_) => EngineError::QueueFull,
            TrySendError::Disconnected(_) => EngineError::Stopped,
        })
    }

    pub fn add_receiver(
        &mut self,
        api: ReceiverApi,
        config: ReceiverConfig,
        monitoring: Monitoring,
    ) -> Result<(), EngineError> {
        if self.receivers >= MAX_STREAMS {
            return Err(EngineError::TooManyStreams);
        }
        let channels = vec![vec![0.0; self.max_frames]; config.audio_format.frame_format.channels];
        self.send(Command::AddReceiver(Box::new(RxStream {
            id: config.id,
            api,
            config,
            monitoring,
            muted: false,
            channels,
        })))?;
        self.receivers += 1;
        Ok(())
    }

    pub fn add_sender(&mut self, api: SenderApi, config: &SenderConfig) -> Result<(), EngineError> {
        if self.senders >= MAX_STREAMS {
            return Err(EngineError::TooManyStreams);
        }
        self.send(Command::AddSender(Box::new(TxStream {
            id: config.id,
            api,
            channels: config.audio_format.frame_format.channels,
            packet_time_frames: config.packet_time.frames(config.audio_format.sample_rate),
            #[cfg(debug_assertions)]
            failed_periods: 0,
        })))?;
        self.senders += 1;
        Ok(())
    }

    /// Remove a receiver and wait until the real-time thread has let go of it. Returns whether it did
    /// so in time.
    pub async fn remove_receiver(&mut self, id: SessionId) -> Result<bool, EngineError> {
        self.send(Command::RemoveReceiver(id))?;
        self.receivers = self.receivers.saturating_sub(1);
        Ok(self
            .wait_for(|r| matches!(r, Retired::Receiver(rx) if rx.id == id))
            .await)
    }

    /// Remove a sender and wait until the real-time thread has let go of it. Returns whether it did so in
    /// time.
    pub async fn remove_sender(&mut self, id: SessionId) -> Result<bool, EngineError> {
        self.send(Command::RemoveSender(id))?;
        self.senders = self.senders.saturating_sub(1);
        Ok(self
            .wait_for(|r| matches!(r, Retired::Sender(tx) if tx.id == id))
            .await)
    }

    pub fn set_routing(&mut self, routing: &Routing) -> Result<(), EngineError> {
        self.send(Command::SetRouting(Box::new(routing.into())))
    }

    /// Drop everything the real-time thread has handed back.
    pub fn collect(&mut self) {
        while self.retired.try_recv().is_ok() {}
    }

    async fn wait_for(&mut self, done: impl Fn(&Retired) -> bool) -> bool {
        let deadline = Instant::now() + REMOVAL_TIMEOUT;
        loop {
            while let Ok(retired) = self.retired.try_recv() {
                if done(&retired) {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            sleep(Duration::from_millis(2)).await;
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use aes67_rs::buffer::receiver::ReceiverBufferProducer;
    use aes67_rs::buffer::sender::SenderBufferConsumer;
    use aes67_rs::{
        buffer::{receiver::receiver_buffer_channel, sender::sender_buffer_channel},
        formats::{AudioFormat, FrameFormat, SampleFormat, SampleReader},
        legs::Legs,
        receiver::config::ReceiverLeg,
        sender::config::SenderLeg,
    };
    use std::collections::BTreeMap;
    use tokio::sync::mpsc;

    const FRAMES: usize = 48;
    const INGRESS_TIME: Frames = 1_000_000;
    /// The receivers' link offset of 4 ms
    const LINK_OFFSET: Frames = 192;

    fn audio_format(channels: usize) -> AudioFormat {
        AudioFormat {
            sample_rate: 48_000,
            frame_format: FrameFormat {
                channels,
                sample_format: SampleFormat::L24,
            },
        }
    }

    fn receiver(id: SessionId) -> (ReceiverApi, ReceiverConfig, ReceiverBufferProducer) {
        let config = ReceiverConfig {
            id,
            label: "rx".to_owned(),
            audio_format: audio_format(2),
            legs: Legs::single(ReceiverLeg {
                source: ([239, 69, 67, 1], 5004).into(),
                origin_ip: [192, 168, 1, 1].into(),
                rtcp_port: None,
            }),
            rtp_offset: 0,
            channel_labels: vec!["L".to_owned(), "R".to_owned()],
            link_offset: "4".parse().expect("valid link offset"),
            delay_calculation_interval: None,
            rtcp: false,
            receive_buffer_size: aes67_rs::socket::DEFAULT_RECEIVE_BUFFER_SIZE,
        };
        let (producer, consumer) =
            receiver_buffer_channel(config.clone(), Monitoring::disconnected());
        let (api_tx, _) = mpsc::channel(1);
        (ReceiverApi::new(api_tx, consumer), config, producer)
    }

    fn sender(id: SessionId) -> (SenderApi, SenderConfig, SenderBufferConsumer) {
        let config = SenderConfig {
            id,
            label: "tx".to_owned(),
            audio_format: audio_format(2),
            legs: Legs::single(SenderLeg {
                target: ([239, 69, 67, 2], 5004).into(),
            }),
            packet_time: "1".parse().expect("valid packet time"),
            payload_type: 98,
            channel_labels: vec!["L".to_owned(), "R".to_owned()],
            rtcp: false,
            multicast_ttl: aes67_rs::socket::DEFAULT_MULTICAST_TTL,
        };
        let (producer, consumer) = sender_buffer_channel(config.clone(), 5);
        let (api_tx, _) = mpsc::channel(1);
        (SenderApi::new(api_tx, producer), config, consumer)
    }

    /// 48 stereo L24 frames: left = 0.5, right = -0.5
    fn payload() -> Vec<u8> {
        [[0x40u8, 0x00, 0x00], [0xC0, 0x00, 0x00]]
            .iter()
            .cycle()
            .take(2 * FRAMES)
            .flatten()
            .copied()
            .collect()
    }

    fn rx(receiver: SessionId, channel: usize) -> Option<ReceiverChannel> {
        Some(ReceiverChannel { receiver, channel })
    }

    struct Buffers(Vec<Vec<f32>>);

    impl Buffers {
        fn new(channels: usize, value: f32) -> Self {
            Self(vec![vec![value; FRAMES]; channels])
        }
    }

    impl DeviceInputs for Buffers {
        fn input(&mut self, index: usize) -> Option<&mut [f32]> {
            self.0.get_mut(index).map(Vec::as_mut_slice)
        }
    }

    impl DeviceOutputs for Buffers {
        fn output(&self, index: usize) -> Option<&[f32]> {
            self.0.get(index).map(Vec::as_slice)
        }
    }

    fn all(samples: &[f32], value: f32) -> bool {
        samples.iter().all(|s| (s - value).abs() < 1e-6)
    }

    #[test]
    fn receiver_channels_are_played_out_on_their_inputs() {
        let (mut handle, mut rt) = engine();
        let (api, config, mut producer) = receiver(1);
        handle
            .add_receiver(api, config, Monitoring::disconnected())
            .expect("added");
        let routing = Routing {
            // right to input 0 and 3, left to input 2, input 1 unpatched
            inputs: vec![rx(1, 1), None, rx(1, 0), rx(1, 1)],
            senders: BTreeMap::new(),
        };
        handle.set_routing(&routing).expect("routing set");
        rt.update();

        producer.write(&payload(), INGRESS_TIME);
        let mut inputs = Buffers::new(4, 1.0);
        rt.capture(INGRESS_TIME + LINK_OFFSET, FRAMES, &mut inputs);

        assert!(all(&inputs.0[0], -0.5));
        assert!(all(&inputs.0[1], 0.0));
        assert!(all(&inputs.0[2], 0.5));
        assert!(all(&inputs.0[3], -0.5));
    }

    #[test]
    fn inputs_of_receivers_without_data_are_silent() {
        let (mut handle, mut rt) = engine();
        let (api, config, _producer) = receiver(1);
        handle
            .add_receiver(api, config, Monitoring::disconnected())
            .expect("added");
        handle
            .set_routing(&Routing {
                inputs: vec![rx(1, 0), rx(2, 0)],
                senders: BTreeMap::new(),
            })
            .expect("routing set");
        rt.update();

        let mut inputs = Buffers::new(2, 1.0);
        rt.capture(INGRESS_TIME + LINK_OFFSET, FRAMES, &mut inputs);
        assert!(all(&inputs.0[0], 0.0), "receiver has no data");
        assert!(all(&inputs.0[1], 0.0), "receiver does not exist");
    }

    #[test]
    fn sender_channels_take_their_outputs() {
        let (mut handle, mut rt) = engine();
        let (api, config, mut consumer) = sender(7);
        handle.add_sender(api, &config).expect("added");
        handle
            .set_routing(&Routing {
                inputs: vec![],
                // left from output 1, right unpatched
                senders: BTreeMap::from([(7, vec![Some(1), None])]),
            })
            .expect("routing set");
        rt.update();
        assert_eq!(rt.min_packet_time_frames(), Some(48));

        let mut outputs = Buffers::new(2, 0.25);
        outputs.0[1].fill(0.5);
        rt.playback(INGRESS_TIME, FRAMES, 0, &outputs);

        let packets = consumer.recv().expect("period sent");
        let packet = packets.iter().next().expect("one packet");
        assert_eq!(packet.ingress_time, INGRESS_TIME);
        let frames: Vec<_> = consumer
            .payload(packet.payload_range)
            .chunks(6)
            .map(|frame| {
                (
                    SampleFormat::L24.read_sample(&frame[..3]),
                    SampleFormat::L24.read_sample(&frame[3..]),
                )
            })
            .collect();
        assert_eq!(frames.len(), FRAMES);
        assert!(
            frames
                .iter()
                .all(|&(l, r): &(f32, f32)| (l - 0.5).abs() < 1e-6 && r == 0.0)
        );
    }

    #[tokio::test]
    async fn removed_streams_are_handed_back() {
        let (mut handle, mut rt) = engine();
        let (api, config, _producer) = receiver(1);
        handle
            .add_receiver(api, config, Monitoring::disconnected())
            .expect("added");
        let (api, config, _consumer) = sender(2);
        handle.add_sender(api, &config).expect("added");
        rt.update();

        let rt_thread = std::thread::spawn(move || {
            for _ in 0..100 {
                rt.update();
                std::thread::sleep(Duration::from_millis(1));
            }
            rt
        });
        assert_eq!(handle.remove_receiver(1).await, Ok(true));
        assert_eq!(handle.remove_sender(2).await, Ok(true));
        let rt = rt_thread.join().expect("real-time thread ran");
        assert!(rt.receivers.is_empty());
        assert!(rt.senders.is_empty());
        assert_eq!(rt.min_packet_time_frames(), None);
    }

    #[tokio::test]
    async fn removal_gives_up_without_a_real_time_thread() {
        let (mut handle, _rt) = engine();
        let (api, config, _producer) = receiver(1);
        handle
            .add_receiver(api, config, Monitoring::disconnected())
            .expect("added");
        assert_eq!(handle.remove_receiver(1).await, Ok(false));
    }
}
