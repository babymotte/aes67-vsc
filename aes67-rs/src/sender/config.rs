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
    formats::{
        AudioFormat, FrameFormat, Frames, MilliSeconds, MutableDuration, PayloadType, SampleFormat,
        SessionId, SessionVersion,
    },
    legs::Legs,
    socket::DEFAULT_MULTICAST_TTL,
};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialSenderConfig {
    pub label: Option<String>,
    pub audio_format: Option<AudioFormat>,
    pub legs: Option<Legs<SenderLeg>>,
    pub payload_type: Option<PayloadType>,
    pub channel_labels: Vec<String>,
    pub packet_time: Option<MilliSeconds>,
    pub version: Option<SessionVersion>,
    pub rtcp: Option<bool>,
    /// See [`SenderConfig::multicast_ttl`].
    #[serde(default)]
    pub multicast_ttl: Option<u8>,
}

impl Default for PartialSenderConfig {
    fn default() -> Self {
        Self {
            label: Some("".to_owned()),
            audio_format: Some(AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 2,
                    sample_format: SampleFormat::L24,
                },
            }),
            legs: Some(Legs::single(SenderLeg {
                target: SocketAddr::from(([239, 69, 67, 1], 5004)),
            })),
            payload_type: Some(98),
            channel_labels: vec!["Left".to_owned(), "Right".to_owned()],
            packet_time: Some(1.0),
            version: Some(1),
            rtcp: Some(false),
            multicast_ttl: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SenderConfig {
    pub id: SessionId,
    pub label: String,
    pub audio_format: AudioFormat,
    pub legs: Legs<SenderLeg>,
    pub packet_time: MutableDuration,
    pub payload_type: PayloadType,
    pub channel_labels: Vec<String>,
    /// Whether to take part in RTCP: send sender reports and collect the receivers' reports.
    #[serde(default)]
    pub rtcp: bool,
    /// The TTL (IPv4) or hop limit (IPv6) of the stream's multicast packets, also announced in its
    /// session description.
    #[serde(default = "default_multicast_ttl")]
    pub multicast_ttl: u8,
}

fn default_multicast_ttl() -> u8 {
    DEFAULT_MULTICAST_TTL
}

/// Where one leg of a stream is sent to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SenderLeg {
    /// The multicast group (or unicast address) and port the stream is sent to.
    pub target: SocketAddr,
}

impl SenderConfig {
    pub fn ptime_frames(&self) -> Frames {
        self.packet_time.frames(self.audio_format.sample_rate)
    }

    pub fn send_buffer_len(&self) -> usize {
        self.audio_format.bytes_per_buffer(self.packet_time.get())
    }
}
