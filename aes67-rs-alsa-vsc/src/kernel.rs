/*
 *  Copyright (C) 2026 Michael Bachmann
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

//! The ALSA card provided by the snd-aes67vsc kernel module, see `snd-aes67vsc/aes67vsc_uapi.h`,
//! which the `repr(C)` types here mirror.
//!
//! A [`Card`] exists while its value lives: dropping it (or exiting, or crashing) closes
//! `/dev/aes67vsc`, which disconnects the card. The rings are memory shared with ALSA applications,
//! which read and write them at the same time; they are only ever accessed through raw pointers
//! here, never through references.

use std::{
    fs::{File, OpenOptions},
    io,
    os::fd::AsRawFd,
    ptr::{self, NonNull},
    sync::atomic::{Ordering, fence},
};
use thiserror::Error;

pub const ABI_VERSION: u32 = 1;
pub const DEVICE_PATH: &str = "/dev/aes67vsc";
pub const MAX_CHANNELS: u32 = 512;

const ID_LEN: usize = 16;
const NAME_LEN: usize = 32;
const FORMAT_S32_LE: u32 = 0;

/// A direction of the card, as seen from ALSA applications.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Applications play, the VSC sends to the network.
    Playback = 0,
    /// The VSC writes what it receives from the network, applications record.
    Capture = 1,
}

/// What the ALSA application does with a direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    Closed,
    Open,
    Setup,
    Prepared,
    Running,
    Stopped,
    Unknown(u32),
}

impl StreamState {
    /// The state in lower case, as the web UI shows it.
    pub fn name(&self) -> &'static str {
        match self {
            StreamState::Closed => "closed",
            StreamState::Open => "open",
            StreamState::Setup => "setup",
            StreamState::Prepared => "prepared",
            StreamState::Running => "running",
            StreamState::Stopped => "stopped",
            StreamState::Unknown(_) => "unknown",
        }
    }
}

impl From<u32> for StreamState {
    fn from(value: u32) -> Self {
        match value {
            0 => StreamState::Closed,
            1 => StreamState::Open,
            2 => StreamState::Setup,
            3 => StreamState::Prepared,
            4 => StreamState::Running,
            5 => StreamState::Stopped,
            other => StreamState::Unknown(other),
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct RawCardConfig {
    id: [u8; ID_LEN],
    name: [u8; NAME_LEN],
    rate: u32,
    capture_channels: u32,
    playback_channels: u32,
    tick_frames: u32,
    ring_frames: u32,
    format: u32,
    card_index: i32,
    playback_delay_frames: u32,
    mmap_size: u64,
    control_offset: u64,
    capture_offset: u64,
    playback_offset: u64,
    reserved: [u64; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct RawTick {
    frame: u64,
    monotonic_ns: u64,
    seq: [u32; 2],
    reserved: [u64; 2],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct RawStreamStatus {
    seq: u32,
    state: u32,
    start_frame: u64,
    period_frames: u32,
    buffer_frames: u32,
    opens: u32,
    xruns: u32,
    reserved: [u64; 4],
}

#[repr(C)]
struct RawControl {
    abi_version: u32,
    reserved0: u32,
    last_frame: u64,
    streams: [RawStreamStatus; 2],
}

const _: () = assert!(size_of::<RawCardConfig>() == 144);
const _: () = assert!(size_of::<RawTick>() == 40);
const _: () = assert!(size_of::<RawStreamStatus>() == 64);
const _: () = assert!(size_of::<RawControl>() == 144);

// ioctl numbers as the kernel's generic _IOC encodes them (x86, arm, arm64, riscv)
const IOC_WRITE: u64 = 1;
const IOC_READ: u64 = 2;
const IOC_MAGIC: u64 = 0xA6;

const fn ioc(dir: u64, nr: u64, size: usize) -> u64 {
    (dir << 30) | ((size as u64) << 16) | (IOC_MAGIC << 8) | nr
}

const IOC_GET_VERSION: u64 = ioc(IOC_READ, 0x00, size_of::<u32>());
const IOC_CREATE_CARD: u64 = ioc(IOC_READ | IOC_WRITE, 0x01, size_of::<RawCardConfig>());
const IOC_TICK: u64 = ioc(IOC_WRITE, 0x02, size_of::<RawTick>());
const IOC_DESTROY_CARD: u64 = ioc(0, 0x03, 0);

#[derive(Debug, Error)]
pub enum CardError {
    #[error(
        "Could not open {DEVICE_PATH}: {0}. Is the snd-aes67vsc kernel module loaded, and may this user access the device?"
    )]
    Open(io::Error),
    #[error(
        "The snd-aes67vsc kernel module speaks ABI version {0}, this program needs version {ABI_VERSION}. Install the module that came with this program."
    )]
    AbiMismatch(u32),
    #[error("Invalid card configuration: {0}")]
    InvalidConfig(String),
    #[error("Could not create the ALSA card: {0}")]
    Create(io::Error),
    #[error("Could not map the card's buffers: {0}")]
    Map(io::Error),
}

/// The card to create.
#[derive(Debug, Clone)]
pub struct CardConfig {
    /// ALSA card id, e.g. "AES67": applications open it as `hw:AES67`. At most 15 ASCII characters.
    pub id: String,
    /// Human-readable name. At most 31 bytes.
    pub name: String,
    pub sample_rate: u32,
    /// Channels from the network to applications.
    pub capture_channels: u32,
    /// Channels from applications to the network.
    pub playback_channels: u32,
    /// Frames per tick; ALSA periods are multiples of it.
    pub tick_frames: u32,
    /// Frames per ring, a multiple of `tick_frames` and at least twice it.
    pub ring_frames: u32,
    /// Frame `f` of the playback ring goes out with media time `f + playback_delay_frames`; the card
    /// reports it to applications as delay. At most `ring_frames`.
    pub playback_delay_frames: u32,
}

fn c_string<const N: usize>(field: &str, value: &str) -> Result<[u8; N], CardError> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() >= N || bytes.contains(&0) {
        return Err(CardError::InvalidConfig(format!(
            "{field} must have 1 to {} bytes and no NUL",
            N - 1
        )));
    }
    let mut out = [0u8; N];
    out[..bytes.len()].copy_from_slice(bytes);
    Ok(out)
}

/// The state of one direction, read consistently from the control page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamStatus {
    /// Changes with every change of the other fields; pass it back with the tick.
    pub seq: u32,
    pub state: StreamState,
    /// The media frame at ring position 0 while running.
    pub start_frame: u64,
    pub period_frames: u32,
    pub buffer_frames: u32,
    pub opens: u32,
    pub xruns: u32,
}

impl StreamStatus {
    pub fn running(&self) -> bool {
        self.state == StreamState::Running
    }
}

/// An ALSA card provided by the kernel module, owned by this process.
pub struct Card {
    file: File,
    map: NonNull<u8>,
    raw: RawCardConfig,
}

// The mapping is owned by the card and only accessed through raw pointers.
unsafe impl Send for Card {}

impl Card {
    /// Opens the kernel module's device and registers the card.
    pub fn create(config: &CardConfig) -> Result<Self, CardError> {
        let mut raw = RawCardConfig {
            id: c_string("id", &config.id)?,
            name: c_string("name", &config.name)?,
            rate: config.sample_rate,
            capture_channels: config.capture_channels,
            playback_channels: config.playback_channels,
            tick_frames: config.tick_frames,
            ring_frames: config.ring_frames,
            format: FORMAT_S32_LE,
            card_index: -1,
            playback_delay_frames: config.playback_delay_frames,
            mmap_size: 0,
            control_offset: 0,
            capture_offset: 0,
            playback_offset: 0,
            reserved: [0; 4],
        };
        if config.tick_frames == 0
            || !config.ring_frames.is_multiple_of(config.tick_frames)
            || config.ring_frames / config.tick_frames < 2
        {
            return Err(CardError::InvalidConfig(format!(
                "the ring ({} frames) must be a multiple of at least two ticks ({} frames)",
                config.ring_frames, config.tick_frames
            )));
        }
        if config.playback_delay_frames > config.ring_frames {
            return Err(CardError::InvalidConfig(format!(
                "the playback delay ({} frames) must not exceed the ring ({} frames)",
                config.playback_delay_frames, config.ring_frames
            )));
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(DEVICE_PATH)
            .map_err(CardError::Open)?;
        let fd = file.as_raw_fd();

        let mut version = 0u32;
        // SAFETY: the ioctl writes one u32 into `version`
        if unsafe { libc::ioctl(fd, IOC_GET_VERSION as _, &mut version as *mut u32) } < 0 {
            return Err(CardError::Open(io::Error::last_os_error()));
        }
        if version != ABI_VERSION {
            return Err(CardError::AbiMismatch(version));
        }

        // SAFETY: the ioctl reads and writes one RawCardConfig
        if unsafe { libc::ioctl(fd, IOC_CREATE_CARD as _, &mut raw as *mut RawCardConfig) } < 0 {
            return Err(CardError::Create(io::Error::last_os_error()));
        }

        // SAFETY: maps the region the kernel just allocated for this file; it stays valid until it
        // is unmapped in drop, because the mapping keeps the file and the buffer alive
        let map = unsafe {
            libc::mmap(
                ptr::null_mut(),
                raw.mmap_size as usize,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if map == libc::MAP_FAILED {
            // closing the file removes the card again
            return Err(CardError::Map(io::Error::last_os_error()));
        }
        let map = NonNull::new(map.cast::<u8>()).ok_or_else(|| {
            CardError::Map(io::Error::other("the kernel returned a null mapping"))
        })?;

        Ok(Card { file, map, raw })
    }

    /// The ALSA card number, as in `hw:<number>`.
    pub fn index(&self) -> i32 {
        self.raw.card_index
    }

    /// The card's ALSA id, as in `hw:<id>`. It differs from the requested one if another card had
    /// that id already.
    pub fn id(&self) -> String {
        // ALSA's own record; modules before 0.2.0 report the requested id instead of the actual one
        if let Ok(id) = std::fs::read_to_string(format!("/proc/asound/card{}/id", self.index())) {
            let id = id.trim();
            if !id.is_empty() {
                return id.to_owned();
            }
        }
        let end = self
            .raw
            .id
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(self.raw.id.len());
        String::from_utf8_lossy(&self.raw.id[..end]).into_owned()
    }

    pub fn sample_rate(&self) -> u32 {
        self.raw.rate
    }

    pub fn channels(&self, direction: Direction) -> usize {
        match direction {
            Direction::Playback => self.raw.playback_channels as usize,
            Direction::Capture => self.raw.capture_channels as usize,
        }
    }

    pub fn tick_frames(&self) -> u32 {
        self.raw.tick_frames
    }

    pub fn ring_frames(&self) -> u32 {
        self.raw.ring_frames
    }

    pub fn playback_delay_frames(&self) -> u32 {
        self.raw.playback_delay_frames
    }

    fn control(&self) -> *const RawControl {
        // SAFETY: the control page is at control_offset inside the mapping
        unsafe { self.map.as_ptr().add(self.raw.control_offset as usize) }.cast()
    }

    fn ring(&self, direction: Direction) -> *mut i32 {
        let offset = match direction {
            Direction::Playback => self.raw.playback_offset,
            Direction::Capture => self.raw.capture_offset,
        };
        // SAFETY: the rings are inside the mapping, at page-aligned offsets
        unsafe { self.map.as_ptr().add(offset as usize) }.cast()
    }

    /// The frame of the last tick, as the kernel recorded it.
    pub fn last_frame(&self) -> u64 {
        // SAFETY: the control page is mapped while self lives
        unsafe { ptr::read_volatile(&raw const (*self.control()).last_frame) }
    }

    /// Reads the state of a direction. The kernel may change it at any time; this retries until
    /// it gets a consistent copy.
    pub fn status(&self, direction: Direction) -> StreamStatus {
        let status = unsafe { &raw const (*self.control()).streams[direction as usize] };
        loop {
            // SAFETY: the control page is mapped while self lives; all reads are volatile because
            // the kernel writes it concurrently
            let (before, raw, after) = unsafe {
                let before = ptr::read_volatile(&raw const (*status).seq);
                fence(Ordering::Acquire);
                let raw = ptr::read_volatile(status);
                fence(Ordering::Acquire);
                let after = ptr::read_volatile(&raw const (*status).seq);
                (before, raw, after)
            };
            if before % 2 == 0 && before == after {
                return StreamStatus {
                    seq: before,
                    state: raw.state.into(),
                    start_frame: raw.start_frame,
                    period_frames: raw.period_frames,
                    buffer_frames: raw.buffer_frames,
                    opens: raw.opens,
                    xruns: raw.xruns,
                };
            }
            std::hint::spin_loop();
        }
    }

    /// The ring position of a media frame while a stream started at `start_frame` runs.
    pub fn ring_position(&self, start_frame: u64, frame: u64) -> usize {
        (frame.wrapping_sub(start_frame) % self.raw.ring_frames as u64) as usize
    }

    /// Writes interleaved frames into the capture ring from `position` on, wrapping around at its
    /// end. `samples.len()` must be a multiple of the capture channels and at most the ring.
    pub fn write_capture(&self, position: usize, samples: &[i32]) {
        self.copy_ring(
            Direction::Capture,
            position,
            samples.len(),
            |ring, offset, len, src| {
                // SAFETY: copy_ring checks the bounds of the ring and of `samples`
                unsafe {
                    ptr::copy_nonoverlapping(samples.as_ptr().add(src), ring.add(offset), len)
                }
            },
        );
    }

    /// Reads interleaved frames from the playback ring from `position` on, wrapping around at its
    /// end. `samples.len()` must be a multiple of the playback channels and at most the ring.
    pub fn read_playback(&self, position: usize, samples: &mut [i32]) {
        let dst = samples.as_mut_ptr();
        self.copy_ring(
            Direction::Playback,
            position,
            samples.len(),
            |ring, offset, len, at| {
                // SAFETY: copy_ring checks the bounds of the ring and of `samples`
                unsafe { ptr::copy_nonoverlapping(ring.add(offset), dst.add(at), len) }
            },
        );
    }

    fn copy_ring(
        &self,
        direction: Direction,
        position: usize,
        samples: usize,
        mut copy: impl FnMut(*mut i32, usize, usize, usize),
    ) {
        let channels = self.channels(direction);
        let ring_frames = self.raw.ring_frames as usize;
        assert!(
            channels > 0 && samples.is_multiple_of(channels),
            "partial frames"
        );
        let frames = samples / channels;
        assert!(
            position < ring_frames && frames <= ring_frames,
            "out of the ring"
        );
        let ring = self.ring(direction);
        let first = frames.min(ring_frames - position);
        copy(ring, position * channels, first * channels, 0);
        if first < frames {
            copy(ring, 0, (frames - first) * channels, first * channels);
        }
    }

    /// Tells the kernel that all frames before `frame` have been processed, for the directions in
    /// the state `seq` describes (the `seq` of their status when the tick was processed). A
    /// direction whose status changed since then is re-anchored at `frame` (pass `u32::MAX` to
    /// re-anchor both). If `frame` went backwards or advanced by more than the ring, the card stops
    /// its running streams with an xrun.
    pub fn tick(&self, frame: u64, monotonic_ns: u64, seq: [u32; 2]) -> io::Result<()> {
        let tick = RawTick {
            frame,
            monotonic_ns,
            seq,
            reserved: [0; 2],
        };
        // SAFETY: the ioctl reads one RawTick
        if unsafe {
            libc::ioctl(
                self.file.as_raw_fd(),
                IOC_TICK as _,
                &tick as *const RawTick,
            )
        } < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Disconnects the card; dropping it does the same.
    pub fn destroy(self) -> io::Result<()> {
        // SAFETY: the ioctl takes no argument
        if unsafe { libc::ioctl(self.file.as_raw_fd(), IOC_DESTROY_CARD as _) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        // SAFETY: unmaps the mapping created in `create`; nothing refers to it after this.
        // The file is closed afterwards, which disconnects the card.
        unsafe {
            libc::munmap(self.map.as_ptr().cast(), self.raw.mmap_size as usize);
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn ioctl_numbers_match_the_kernel_header() {
        // _IOR(0xA6, 0, __u32), _IOWR(0xA6, 1, 144 bytes), _IOW(0xA6, 2, 40 bytes), _IO(0xA6, 3)
        assert_eq!(IOC_GET_VERSION, 0x8004_A600);
        assert_eq!(IOC_CREATE_CARD, 0xC090_A601);
        assert_eq!(IOC_TICK, 0x4028_A602);
        assert_eq!(IOC_DESTROY_CARD, 0x0000_A603);
    }

    #[test]
    fn ids_must_fit() {
        assert!(c_string::<16>("id", "AES67").is_ok());
        assert!(c_string::<16>("id", "").is_err());
        assert!(c_string::<16>("id", "0123456789abcdef").is_err());
        assert!(c_string::<16>("id", "a\0b").is_err());
    }
}
