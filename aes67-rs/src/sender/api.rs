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
    buffer::sender::SenderBufferProducer,
    error::{SenderInternalError, SenderInternalResult},
    formats::Frames,
};
use tokio::sync::mpsc;
use tracing::{error, instrument};

#[derive(Debug)]
pub enum SenderApiMessage {
    Stop,
    /// Apply a new configuration to the running sender, see [`super::SenderControl::update`].
    Update(Box<super::SenderUpdate>),
}

#[derive(Debug, Clone)]
pub struct SenderApi {
    api_tx: mpsc::Sender<SenderApiMessage>,
    tx: SenderBufferProducer,
    ingress_time: Frames,
    new_frames: usize,
    compensation: i64,
    /// Set when the current period cannot be written; it is then skipped and reported by `end_write`.
    rejected: Option<Rejection>,
}

/// Why a period was rejected. Kept separate from [`SenderInternalError`] so that `SenderApi` stays `Clone`.
#[derive(Debug, Clone, Copy)]
enum Rejection {
    InvalidCompensation {
        compensation: i64,
        buffer_len: usize,
    },
    PeriodTooLong {
        frames: usize,
        max: usize,
    },
    ChannelCountMismatch {
        configured: usize,
        provided: usize,
    },
}

impl From<Rejection> for SenderInternalError {
    fn from(value: Rejection) -> Self {
        match value {
            Rejection::InvalidCompensation {
                compensation,
                buffer_len,
            } => SenderInternalError::InvalidCompensation {
                compensation,
                buffer_len,
            },
            Rejection::PeriodTooLong { frames, max } => {
                SenderInternalError::PeriodTooLong { frames, max }
            }
            Rejection::ChannelCountMismatch {
                configured,
                provided,
            } => SenderInternalError::ChannelCountMismatch {
                configured,
                provided,
            },
        }
    }
}

impl SenderApi {
    pub fn new(api_tx: mpsc::Sender<SenderApiMessage>, tx: SenderBufferProducer) -> Self {
        Self {
            api_tx,
            tx,
            ingress_time: 0,
            new_frames: 0,
            compensation: 0,
            rejected: None,
        }
    }

    #[instrument(skip(self))]
    pub fn stop(&self) {
        if let Err(e) = self.api_tx.try_send(SenderApiMessage::Stop) {
            error!("Failed to send stop message to sender API: {e}");
        }
    }

    /// Start writing a period of `buffer_len` frames per channel, starting at media time `ingress_time`.
    ///
    /// A positive `compensation` repeats the first sample that many times, a negative one drops that many
    /// samples from the start of the period. If the period cannot be sent (see [`end_write`](Self::end_write)),
    /// the following [`write_channel`](Self::write_channel) calls do nothing.
    pub fn start_write(&mut self, ingress_time: Frames, buffer_len: usize, compensation: i64) {
        self.rejected = None;
        self.ingress_time = (ingress_time as i64 - compensation) as Frames;
        self.compensation = compensation;

        let new_frames = buffer_len as i64 + compensation;
        // a positive compensation repeats the first sample, so there needs to be one
        if new_frames < 0 || (compensation > 0 && buffer_len == 0) {
            self.new_frames = 0;
            self.rejected = Some(Rejection::InvalidCompensation {
                compensation,
                buffer_len,
            });
            return;
        }

        self.new_frames = new_frames as usize;
        if self.new_frames > self.tx.free_frames() {
            self.rejected = Some(Rejection::PeriodTooLong {
                frames: self.new_frames,
                max: self.tx.free_frames(),
            });
        }
    }

    pub fn write_channel(&mut self, ch: usize, channel_buffer: &[f32]) {
        if self.rejected.is_some() {
            return;
        }

        if ch >= self.tx.channels() {
            self.rejected = Some(Rejection::ChannelCountMismatch {
                configured: self.tx.channels(),
                provided: ch + 1,
            });
            return;
        }

        if self.compensation > 0 {
            let offset_frames = self.compensation as usize;
            // insert first sample as many times as is required for the compensation, then write the actual buffer
            if let Some(first_sample) = channel_buffer.get(0..1) {
                for i in 0..offset_frames {
                    self.tx.write_channel(ch, i, first_sample);
                }
            }
            self.tx.write_channel(ch, offset_frames, channel_buffer);
        } else if self.compensation < 0 {
            let skip = self.compensation.unsigned_abs() as usize;
            let buf = channel_buffer.get(skip..).unwrap_or_default();
            self.tx.write_channel(ch, 0, buf);
        } else {
            self.tx.write_channel(ch, 0, channel_buffer);
        }
    }

    /// Write the whole period at once as interleaved frames that are already in the stream's wire format,
    /// instead of one channel at a time with [`write_channel`](Self::write_channel). Bytes that don't make
    /// up a complete frame are ignored. Compensation works like it does for `write_channel`, with whole
    /// frames.
    pub fn write_raw(&mut self, frames: &[u8]) {
        if self.rejected.is_some() {
            return;
        }

        let bytes_per_frame = self.tx.bytes_per_frame();

        if self.compensation > 0 {
            let offset_frames = self.compensation as usize;
            // insert first frame as many times as is required for the compensation, then write the actual buffer
            if let Some(first_frame) = frames.get(..bytes_per_frame) {
                for i in 0..offset_frames {
                    self.tx.write_raw(i, first_frame);
                }
            }
            self.tx.write_raw(offset_frames, frames);
        } else if self.compensation < 0 {
            let skip = self.compensation.unsigned_abs() as usize * bytes_per_frame;
            let frames = frames.get(skip..).unwrap_or_default();
            self.tx.write_raw(0, frames);
        } else {
            self.tx.write_raw(0, frames);
        }
    }

    /// Hand the current period over to the sender thread.
    ///
    /// Returns an error if the period was rejected or the sender is not ready, in which case the period is
    /// dropped. Dropping a period never corrupts periods that have already been handed over.
    pub fn end_write(&mut self) -> SenderInternalResult<()> {
        if let Some(rejection) = self.rejected.take() {
            return Err(rejection.into());
        }
        self.tx.send_packets(self.ingress_time, self.new_frames)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        buffer::sender::{SenderBufferConsumer, sender_buffer_channel},
        formats::{AudioFormat, FrameFormat, SampleFormat, SampleReader},
        sender::config::SenderConfig,
    };
    use crate::{legs::Legs, sender::config::SenderLeg};

    fn sender() -> (SenderApi, SenderBufferConsumer) {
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
                target: ([239, 69, 67, 1], 5004).into(),
            }),
            packet_time: "1".parse().expect("valid packet time"),
            payload_type: 98,
            channel_labels: vec!["Left".to_owned(), "Right".to_owned()],
            rtcp: false,
            multicast_ttl: crate::socket::DEFAULT_MULTICAST_TTL,
        };
        let (tx, rx) = sender_buffer_channel(config, 5);
        let (api_tx, _) = mpsc::channel(1);
        (SenderApi::new(api_tx, tx), rx)
    }

    fn write(api: &mut SenderApi, ingress_time: Frames, compensation: i64, samples: &[f32]) {
        api.start_write(ingress_time, samples.len(), compensation);
        api.write_channel(0, samples);
        api.write_channel(1, samples);
    }

    fn left_channel(rx: &SenderBufferConsumer, range: std::ops::Range<usize>) -> Vec<f32> {
        rx.payload(range)
            .chunks(6)
            .map(|frame| SampleFormat::L24.read_sample(&frame[..3]))
            .collect()
    }

    fn ramp(len: usize) -> Vec<f32> {
        (0..len).map(|i| i as f32 / 100.0).collect()
    }

    #[test]
    fn positive_compensation_repeats_first_sample() {
        let (mut api, mut rx) = sender();
        let samples = ramp(47);
        write(&mut api, 1000, 1, &samples);
        api.end_write().expect("period sent");

        let packet = rx
            .recv()
            .expect("packets")
            .iter()
            .next()
            .expect("one packet");
        assert_eq!(packet.ingress_time, 999);
        let left = left_channel(&rx, packet.payload_range);
        assert!((left[0] - samples[0]).abs() < 1e-4);
        assert!(
            left[1..]
                .iter()
                .zip(&samples)
                .all(|(a, b)| (a - b).abs() < 1e-4)
        );
    }

    #[test]
    fn negative_compensation_drops_first_samples() {
        let (mut api, mut rx) = sender();
        let samples = ramp(50);
        write(&mut api, 1000, -2, &samples);
        api.end_write().expect("period sent");

        let packet = rx
            .recv()
            .expect("packets")
            .iter()
            .next()
            .expect("one packet");
        assert_eq!(packet.ingress_time, 1002);
        let left = left_channel(&rx, packet.payload_range);
        assert!(
            left.iter()
                .zip(&samples[2..])
                .all(|(a, b)| (a - b).abs() < 1e-4)
        );
    }

    /// Interleaved L24 stereo frames whose left and right samples are their index.
    fn raw_frames(len: usize) -> Vec<u8> {
        (0..len as u8).flat_map(|i| [0, 0, i, 0, 0, i]).collect()
    }

    fn write_raw(api: &mut SenderApi, ingress_time: Frames, compensation: i64, frames: &[u8]) {
        api.start_write(ingress_time, frames.len() / 6, compensation);
        api.write_raw(frames);
    }

    #[test]
    fn raw_frames_are_sent_unchanged() {
        let (mut api, mut rx) = sender();
        let frames = raw_frames(48);
        write_raw(&mut api, 1000, 0, &frames);
        api.end_write().expect("period sent");

        let packet = rx
            .recv()
            .expect("packets")
            .iter()
            .next()
            .expect("one packet");
        assert_eq!(packet.ingress_time, 1000);
        assert_eq!(rx.payload(packet.payload_range), &frames[..]);
    }

    #[test]
    fn compensation_applies_to_raw_frames() {
        let (mut api, mut rx) = sender();
        let frames = raw_frames(47);
        write_raw(&mut api, 1000, 1, &frames);
        api.end_write().expect("period sent");
        let packet = rx
            .recv()
            .expect("packets")
            .iter()
            .next()
            .expect("one packet");
        assert_eq!(packet.ingress_time, 999);
        let payload = rx.payload(packet.payload_range);
        assert_eq!(&payload[..6], &frames[..6]);
        assert_eq!(&payload[6..], &frames[..]);

        let frames = raw_frames(50);
        write_raw(&mut api, 2000, -2, &frames);
        api.end_write().expect("period sent");
        let packet = rx
            .recv()
            .expect("packets")
            .iter()
            .next()
            .expect("one packet");
        assert_eq!(packet.ingress_time, 2002);
        assert_eq!(rx.payload(packet.payload_range), &frames[12..]);
    }

    #[test]
    fn invalid_compensation_is_rejected() {
        let (mut api, _rx) = sender();
        // must not panic
        write(&mut api, 1000, -10, &ramp(4));
        assert!(matches!(
            api.end_write(),
            Err(SenderInternalError::InvalidCompensation { .. })
        ));
        write(&mut api, 1000, 1, &[]);
        assert!(matches!(
            api.end_write(),
            Err(SenderInternalError::InvalidCompensation { .. })
        ));
    }

    #[test]
    fn too_long_period_is_rejected() {
        let (mut api, _rx) = sender();
        // must not panic
        write(&mut api, 1000, 0, &vec![0.0; 100_000]);
        assert!(matches!(
            api.end_write(),
            Err(SenderInternalError::PeriodTooLong { .. })
        ));
    }

    #[test]
    fn extra_channels_are_rejected() {
        let (mut api, _rx) = sender();
        api.start_write(1000, 48, 0);
        api.write_channel(0, &[0.0; 48]);
        api.write_channel(1, &[0.0; 48]);
        api.write_channel(2, &[0.0; 48]);
        assert!(matches!(
            api.end_write(),
            Err(SenderInternalError::ChannelCountMismatch {
                configured: 2,
                provided: 3
            })
        ));
    }

    #[test]
    fn rejected_period_does_not_affect_the_next_one() {
        let (mut api, mut rx) = sender();
        write(&mut api, 1000, -10, &ramp(4));
        assert!(api.end_write().is_err());

        write(&mut api, 1000, 0, &ramp(48));
        api.end_write().expect("period sent");
        assert_eq!(
            rx.recv()
                .expect("packets")
                .iter()
                .next()
                .map(|p| p.ingress_time),
            Some(1000)
        );
    }
}
