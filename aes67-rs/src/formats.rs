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
    error::ConfigError,
    receiver::config::ReceiverConfig,
    time::{MICROS_PER_SEC, MILLIS_PER_SEC_F},
    utils::AtomicF32,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    fmt::{self, Debug},
    str::FromStr,
    sync::Arc,
    time::Duration,
};

pub type Seconds = u32;
pub type MilliSeconds = f32;
pub type NanoSeconds = u128;
pub type Frames = u64;
pub type FramesPerSecond = u32;
pub type BitDepth = u8;
pub type PayloadType = u8;
pub type SessionId = u64;
pub type SessionVersion = u64;

#[derive(Clone)]
pub struct MutableDuration(pub Arc<AtomicF32>);

impl Debug for MutableDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.get().fmt(f)
    }
}

impl From<&MutableDuration> for MilliSeconds {
    fn from(value: &MutableDuration) -> Self {
        value.get()
    }
}

impl FromStr for MutableDuration {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        s.parse::<f32>()
            .map_err(|_| ConfigError::InvalidPacketTimeFormat(s.to_owned()))
            .map(|value| MutableDuration(Arc::new(AtomicF32::new(value))))
    }
}

impl MutableDuration {
    pub fn get(&self) -> f32 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn frames(&self, sample_rate: FramesPerSecond) -> Frames {
        frames_in_buffer(self.get(), sample_rate)
    }
}

impl Serialize for MutableDuration {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_f32(self.0.load(std::sync::atomic::Ordering::Relaxed))
    }
}

impl<'de> Deserialize<'de> for MutableDuration {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = f32::deserialize(deserializer)?;
        Ok(MutableDuration(Arc::new(AtomicF32::new(value))))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Session {
    pub id: u64,
    pub version: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
pub struct BufferFormat {
    pub buffer_len: usize,
    pub audio_format: AudioFormat,
}

impl BufferFormat {
    pub fn for_rtp_playout_buffer(buffer_time: MilliSeconds, audio_format: AudioFormat) -> Self {
        let buffer_len = audio_format.bytes_per_buffer(buffer_time);
        Self {
            buffer_len,
            audio_format,
        }
    }

    pub fn frames_per_buffer(&self) -> usize {
        self.buffer_len / self.audio_format.frame_format.bytes_per_frame()
    }

    pub fn bytes_per_buffer(&self) -> usize {
        self.audio_format.frame_format.bytes_per_frame() * self.frames_per_buffer()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioFormat {
    pub sample_rate: FramesPerSecond,
    pub frame_format: FrameFormat,
}

impl AudioFormat {
    pub fn bytes_per_buffer(&self, buffer_time: MilliSeconds) -> usize {
        self.samples_per_link_offset_buffer(buffer_time)
            * self.frame_format.sample_format.bytes_per_sample()
    }

    pub fn samples_per_link_offset_buffer(&self, link_offset: MilliSeconds) -> usize {
        self.frame_format.channels * self.frames_in_buffer(link_offset) as usize
    }

    pub fn frames_in_buffer(&self, buffer_time: MilliSeconds) -> Frames {
        frames_in_buffer(buffer_time, self.sample_rate)
    }

    pub fn samples_in_buffer(&self, buffer_time: MilliSeconds) -> usize {
        samples_in_buffer(buffer_time, self.sample_rate, self.frame_format.channels)
    }
}

impl From<&ReceiverConfig> for AudioFormat {
    fn from(value: &ReceiverConfig) -> Self {
        Self {
            sample_rate: value.audio_format.sample_rate,
            frame_format: value.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FrameFormat {
    pub channels: usize,
    pub sample_format: SampleFormat,
}

impl From<&ReceiverConfig> for FrameFormat {
    fn from(value: &ReceiverConfig) -> Self {
        Self {
            channels: value.audio_format.frame_format.channels,
            sample_format: value.audio_format.frame_format.sample_format,
        }
    }
}

impl FrameFormat {
    pub fn bytes_per_frame(&self) -> usize {
        self.samples_per_frame() * self.sample_format.bytes_per_sample()
    }

    pub fn samples_per_frame(&self) -> usize {
        self.channels
    }

    pub fn sample_index_in_buffer_frame(&self, channel: usize) -> usize {
        channel * self.sample_format.bytes_per_sample()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub enum SampleFormat {
    L16,
    L24,
}

impl fmt::Display for SampleFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SampleFormat::L16 => write!(f, "L16"),
            SampleFormat::L24 => write!(f, "L24"),
        }
    }
}

impl FromStr for SampleFormat {
    type Err = ConfigError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "L16" => Ok(SampleFormat::L16),
            "L24" => Ok(SampleFormat::L24),
            other => Err(ConfigError::UnsupportedSampleFormat(other.to_owned())),
        }
    }
}

impl TryFrom<BitDepth> for SampleFormat {
    type Error = ConfigError;

    fn try_from(value: BitDepth) -> Result<Self, Self::Error> {
        match value {
            16 => Ok(SampleFormat::L16),
            24 => Ok(SampleFormat::L24),
            _ => Err(ConfigError::UnsupportedSampleFormat(format!(
                "unsupported bit depth: {value}"
            ))),
        }
    }
}

pub trait SampleReader<S> {
    fn read_sample(&self, buffer: &[u8]) -> S;
}

impl SampleReader<f32> for SampleFormat {
    fn read_sample(&self, buffer: &[u8]) -> f32 {
        self.read_f32(buffer)
    }
}

impl SampleReader<i32> for SampleFormat {
    fn read_sample(&self, buffer: &[u8]) -> i32 {
        self.read_i32(buffer)
    }
}

pub trait SampleWriter<S> {
    fn write_sample(&self, sample: S, buffer: &mut [u8]);
}

impl SampleWriter<f32> for SampleFormat {
    fn write_sample(&self, sample: f32, buffer: &mut [u8]) {
        self.write_f32(sample, buffer)
    }
}

impl SampleFormat {
    fn read_f32(&self, buffer: &[u8]) -> f32 {
        match self {
            SampleFormat::L16 => bytes_to_f32_2_bytes(buffer),
            SampleFormat::L24 => bytes_to_f32_3_bytes(buffer),
        }
    }

    fn read_i32(&self, buffer: &[u8]) -> i32 {
        match self {
            SampleFormat::L16 => bytes_to_i32_2_bytes(buffer),
            SampleFormat::L24 => bytes_to_i32_3_bytes(buffer),
        }
    }

    fn write_f32(&self, sample: f32, buffer: &mut [u8]) {
        match self {
            SampleFormat::L16 => f32_to_bytes_2_bytes(sample, buffer),
            SampleFormat::L24 => f32_to_bytes_3_bytes(sample, buffer),
        }
    }

    pub fn bytes_per_sample(&self) -> usize {
        match self {
            SampleFormat::L16 => 2,
            SampleFormat::L24 => 3,
        }
    }
}

fn bytes_to_f32_2_bytes(bytes: &[u8]) -> f32 {
    let value = bytes_to_i32_2_bytes(bytes);
    if value >= 0 {
        value as f32 / i16::MAX as f32
    } else {
        (value + 1) as f32 / i16::MAX as f32
    }
}

fn bytes_to_f32_3_bytes(bytes: &[u8]) -> f32 {
    let value = bytes_to_i32_3_bytes(bytes);

    if value >= 0 {
        value as f32 / 0x7FFFFF as f32 // Max 24-bit signed value
    } else {
        (value + 1) as f32 / 0x7FFFFF as f32 // Max 24-bit signed value
    }
}

fn f32_to_bytes_2_bytes(sample: f32, bytes: &mut [u8]) {
    debug_assert_eq!(
        bytes.len(),
        2,
        "target buffer must be 2 bytes long, but was {}",
        bytes.len()
    );
    let sample_i32 = if sample > 0.0 {
        (sample * i16::MAX as f32) as i16
    } else {
        (sample * i16::MAX as f32) as i16 + 1
    };
    i32_to_bytes_2_bytes(sample_i32, bytes);
}

fn f32_to_bytes_3_bytes(sample: f32, bytes: &mut [u8]) {
    debug_assert_eq!(
        bytes.len(),
        3,
        "target buffer must be 3 bytes long, but was {}",
        bytes.len()
    );
    let sample_i32 = if sample > 0.0 {
        (sample * i32::MAX as f32) as i32
    } else {
        (sample * i32::MAX as f32) as i32 + 1
    };
    i32_to_bytes_3_bytes(sample_i32, bytes);
}

fn bytes_to_i32_2_bytes(bytes: &[u8]) -> i32 {
    debug_assert_eq!(
        bytes.len(),
        2,
        "target buffer must be 2 bytes long, but was {}",
        bytes.len()
    );
    i16::from_be_bytes([bytes[0], bytes[1]]) as i32
}

fn bytes_to_i32_3_bytes(bytes: &[u8]) -> i32 {
    debug_assert_eq!(
        bytes.len(),
        3,
        "target buffer must be 3 bytes long, but was {}",
        bytes.len()
    );
    let mut value = ((bytes[0] as i32) << 16) | ((bytes[1] as i32) << 8) | (bytes[2] as i32);

    // Sign extend from 24-bit to 32-bit
    if value & 0x800000 != 0 {
        value |= !0xFFFFFF;
    }
    value
}

fn i32_to_bytes_2_bytes(sample: i16, bytes: &mut [u8]) {
    bytes.copy_from_slice(&sample.to_be_bytes());
}

fn i32_to_bytes_3_bytes(sample: i32, bytes: &mut [u8]) {
    bytes.copy_from_slice(&sample.to_be_bytes()[..3]);
}

pub fn rtp_header_len() -> usize {
    12
}

pub fn max_samplerate() -> FramesPerSecond {
    96000
}

pub fn max_bit_depth() -> usize {
    32
}

pub fn max_packet_time() -> MilliSeconds {
    4.0
}

pub fn bytes_per_sample(bit_depth: usize) -> usize {
    bit_depth / 8
}

pub fn bytes_per_frame(channels: usize, sample_format: SampleFormat) -> usize {
    channels * sample_format.bytes_per_sample()
}

pub fn duration_to_frames(duration: Duration, sample_rate: FramesPerSecond) -> f64 {
    (sample_rate as f64 * duration.as_micros() as f64) / MICROS_PER_SEC as f64
}

pub fn frames_to_duration(frames: Frames, sample_rate: FramesPerSecond) -> Duration {
    Duration::from_micros(
        ((frames as f64 / sample_rate as f64) * MICROS_PER_SEC as f64).round() as u64,
    )
}

pub fn frames_to_duration_float(frames: f64, sample_rate: FramesPerSecond) -> Duration {
    Duration::from_micros(((frames / sample_rate as f64) * MICROS_PER_SEC as f64).round() as u64)
}

pub fn packets_in_link_offset(link_offset: MilliSeconds, packet_time: MilliSeconds) -> usize {
    (link_offset / packet_time).round() as usize
}

pub fn frames_in_buffer(buffer_time: MilliSeconds, sample_rate: FramesPerSecond) -> Frames {
    ((sample_rate as f32 * buffer_time) / MILLIS_PER_SEC_F).round() as Frames
}

pub fn samples_in_buffer(
    buffer_time: MilliSeconds,
    sample_rate: FramesPerSecond,
    channels: usize,
) -> usize {
    frames_in_buffer(buffer_time, sample_rate) as usize * channels
}

pub fn link_offset_buffer_size(
    channels: usize,
    link_offset: MilliSeconds,
    sample_rate: FramesPerSecond,
    sample_format: SampleFormat,
) -> usize {
    samples_per_link_offset_buffer(channels, link_offset, sample_rate)
        * sample_format.bytes_per_sample()
}

pub fn samples_per_link_offset_buffer(
    channels: usize,
    link_offset: MilliSeconds,
    sample_rate: FramesPerSecond,
) -> usize {
    channels * frames_in_buffer(link_offset, sample_rate) as usize
}

pub fn to_link_offset(samples: usize, sample_rate: FramesPerSecond) -> MilliSeconds {
    (samples as f32 * MILLIS_PER_SEC_F) / sample_rate as f32
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn sample_formats_are_parsed() {
        assert_eq!("L16".parse::<SampleFormat>().ok(), Some(SampleFormat::L16));
        assert_eq!("L24".parse::<SampleFormat>().ok(), Some(SampleFormat::L24));
        assert!("L32".parse::<SampleFormat>().is_err());
    }

    #[test]
    fn frames_per_link_offset_buffer_works() {
        assert_eq!(192, frames_in_buffer(4.0, 48_000));
    }
}
