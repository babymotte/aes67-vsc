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
    config::adjust_labels_for_channel_count,
    error::ConfigError,
    formats::{
        self, AudioFormat, FrameFormat, Frames, FramesPerSecond, MilliSeconds, MutableDuration,
        SampleFormat, Seconds, Session, SessionId,
    },
    legs::{Leg, Legs},
    socket::DEFAULT_MULTICAST_TTL,
    time::{ClockIdentity, MICROS_PER_MILLI_F},
};
use core::fmt;
use regex::Regex;
use sdp::{
    MediaDescription, SessionDescription,
    description::{
        common::{Address, Attribute, Bandwidth, ConnectionInformation},
        media::{MediaName, RangedPort},
        session::{TimeDescription, Timing},
    },
};
use serde::{Deserialize, Serialize};
use std::{
    io::Cursor,
    net::{IpAddr, SocketAddr},
    str::FromStr,
    sync::LazyLock,
    time::Duration,
};

static RTPMAP_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([0-9]+) (.+?[0-9]+)\/([0-9]+)\/([0-9]+)").expect("no dynamic input, can't fail")
});
static MEDIACLK_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"direct=([0-9]+)").expect("no dynamic input, can't fail"));
static CLOCK_DOMAIN_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*PTPv2\s+([0-9]+)\s*$").expect("no dynamic input, can't fail")
});
static CLOCK_DEVIATION_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*([0-9]+)\s*/\s*([0-9]+)\s*$").expect("no dynamic input, can't fail")
});
static CHANNELS_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([0-9]+) channels: (.+)").expect("no dynamic input, can't fail"));

/// The largest channel count accepted from a session description. A single frame of more channels
/// does not fit into an RTP packet on a standard Ethernet link (L16: 2 bytes per channel). Session
/// descriptions are received from the network, an unbounded count would let any announcement
/// trigger a huge allocation.
pub const MAX_SDP_CHANNELS: usize = 512;

/// The PTP version AES67 streams are referenced to.
const DEFAULT_PTP_STANDARD: &str = "IEEE1588-2008";

/// A stream's reference clock, as given by the `a=ts-refclk` attribute (RFC 7273).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefClk {
    /// `ptp=<standard>:traceable`: referenced to a PTP clock traceable to TAI, grandmaster unspecified.
    Traceable,
    /// `ptp=<standard>:<grandmaster id>[:<domain>]`
    Master {
        standard: String,
        mac: String,
        domain: u32,
    },
    /// Any other reference clock (e.g. `localmac=…` or `ntp=…`), kept verbatim.
    Other(String),
}

impl fmt::Display for RefClk {
    /// Formats the value of the `a=ts-refclk` attribute.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RefClk::Traceable => write!(f, "ptp={DEFAULT_PTP_STANDARD}:traceable"),
            RefClk::Master {
                standard,
                mac,
                domain,
            } => write!(f, "ptp={standard}:{mac}:{domain}"),
            RefClk::Other(value) => value.fmt(f),
        }
    }
}

impl RefClk {
    /// The reference clock of a stream synchronized to the given IEEE 1588-2008 grandmaster.
    pub fn ptp_grandmaster(grandmaster: ClockIdentity, domain: u8) -> Self {
        // RFC 7273 writes the EUI-64 as upper case hex pairs separated by dashes
        let mac = grandmaster
            .0
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join("-");
        RefClk::Master {
            standard: DEFAULT_PTP_STANDARD.to_owned(),
            mac,
            domain: domain as u32,
        }
    }

    /// The PTP domain of the reference clock, if it names one.
    pub fn ptp_domain(&self) -> Option<u32> {
        match self {
            RefClk::Master { domain, .. } => Some(*domain),
            RefClk::Traceable | RefClk::Other(_) => None,
        }
    }

    /// Parse the value of an `a=ts-refclk` attribute.
    pub fn parse(value: &str) -> Self {
        let value = value.trim();
        let Some(ptp) = value.strip_prefix("ptp=") else {
            return RefClk::Other(value.to_owned());
        };
        let mut parts = ptp.split(':');
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            // written by older versions of this crate
            (Some("traceable"), None, None, None) => RefClk::Traceable,
            (Some(_), Some("traceable"), None, None) => RefClk::Traceable,
            (Some(standard), Some(gmid), domain, None)
                if !standard.is_empty() && !gmid.is_empty() =>
            {
                match domain.map(str::parse).transpose() {
                    Ok(domain) => RefClk::Master {
                        standard: standard.to_owned(),
                        mac: gmid.to_owned(),
                        // the domain is optional and defaults to 0
                        domain: domain.unwrap_or(0),
                    },
                    Err(_) => RefClk::Other(value.to_owned()),
                }
            }
            _ => RefClk::Other(value.to_owned()),
        }
    }
}

impl From<(String, String, u32)> for RefClk {
    fn from(value: (String, String, u32)) -> Self {
        RefClk::Master {
            standard: value.0,
            mac: value.1,
            domain: value.2,
        }
    }
}

/// How long fetching an SDP from a URL may take.
const SDP_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialReceiverConfig {
    pub label: Option<String>,
    pub audio_format: Option<AudioFormat>,
    pub legs: Option<Legs<ReceiverLeg>>,
    pub link_offset: Option<MilliSeconds>,
    pub rtp_offset: Option<u32>,
    pub channel_labels: Vec<String>,
    pub rtcp: Option<bool>,
}

impl PartialReceiverConfig {
    pub fn with_sample_rate(sample_rate: FramesPerSecond) -> Self {
        let mut it = Self::default();
        if let Some(af) = it.audio_format.as_mut() {
            af.sample_rate = sample_rate;
        }
        it
    }

    /// Surrounding whitespace, e.g. from pasting the SDP into a text field, is ignored.
    pub fn from_sdp_content(sdp_content: &str) -> Result<Self, ConfigError> {
        let sdp_content = format!("{}\n", sdp_content.trim());
        let sd = SessionDescription::unmarshal(&mut Cursor::new(sdp_content))
            .map_err(|e| ConfigError::InvalidSdp(e.to_string()))?;
        let session_info = SessionInfo::try_from(&sd)?;
        Ok(Self::from_session_info(&session_info))
    }

    /// Fetches the SDP from a URL, e.g. one published by a sender's web server.
    pub async fn from_sdp_url(sdp_url: &str) -> Result<Self, ConfigError> {
        let unavailable = |e: reqwest::Error| ConfigError::SdpUnavailable(e.to_string());
        let client = reqwest::Client::builder()
            .timeout(SDP_FETCH_TIMEOUT)
            .build()
            .map_err(unavailable)?;
        let sdp_content = client
            .get(sdp_url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(unavailable)?
            .text()
            .await
            .map_err(unavailable)?;
        Self::from_sdp_content(&sdp_content)
    }

    pub fn from_session_info(session_info: &SessionInfo) -> Self {
        let label = Some(session_info.name.clone());
        let audio_format = Some(AudioFormat {
            sample_rate: session_info.sample_rate,
            frame_format: FrameFormat {
                channels: session_info.channels,
                sample_format: session_info.sample_format,
            },
        });
        let legs = Some(session_info.legs.as_ref().map(ReceiverLeg::from));
        let link_offset = Some(4.0);
        let rtp_offset = Some(session_info.rtp_offset);
        let channel_labels = session_info.channel_labels.clone();

        Self {
            label,
            audio_format,
            legs,
            link_offset,
            rtp_offset,
            channel_labels,
            rtcp: session_info.rtcp,
        }
    }
}

impl Default for PartialReceiverConfig {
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
            legs: None,
            link_offset: Some(4.0),
            rtp_offset: Some(0),
            channel_labels: vec!["Left".to_owned(), "Right".to_owned()],
            rtcp: Some(true),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiverConfig {
    pub id: SessionId,
    pub label: String,
    pub audio_format: AudioFormat,
    pub legs: Legs<ReceiverLeg>,
    pub rtp_offset: u32,
    pub channel_labels: Vec<String>,
    pub link_offset: MutableDuration,
    #[serde(default)]
    pub delay_calculation_interval: Option<Seconds>,
    /// Whether to take part in RTCP: report reception to the sender and follow its reports.
    #[serde(default)]
    pub rtcp: bool,
    /// The receive buffer to request for the socket of each leg, in bytes, 0 for the kernel default.
    /// See [`DEFAULT_RECEIVE_BUFFER_SIZE`](crate::socket::DEFAULT_RECEIVE_BUFFER_SIZE).
    #[serde(default = "default_receive_buffer_size")]
    pub receive_buffer_size: usize,
}

fn default_receive_buffer_size() -> usize {
    crate::socket::DEFAULT_RECEIVE_BUFFER_SIZE
}

/// Where one leg of a stream is received from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReceiverLeg {
    /// The address the stream is sent to, i.e. the multicast group (or the local unicast address)
    /// and port to receive from.
    pub source: SocketAddr,
    /// The IP address of the sender. Packets from other senders are ignored. If it is unspecified
    /// (`0.0.0.0`), any sender is accepted, but only one at a time: the first one received, until its
    /// stream stops.
    pub origin_ip: IpAddr,
    /// The RTCP port, if it is not the RTP port + 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rtcp_port: Option<u16>,
}

impl From<&SessionLeg> for ReceiverLeg {
    fn from(leg: &SessionLeg) -> Self {
        ReceiverLeg {
            source: SocketAddr::new(leg.destination_ip, leg.destination_port),
            origin_ip: leg.origin_ip,
            rtcp_port: leg.rtcp_port,
        }
    }
}

impl ReceiverConfig {
    pub fn buffer_time(&self) -> MilliSeconds {
        (self.link_offset.get() * 20.0).max(20.0)
    }
}

impl<T: AsRef<(u64, u64)>> From<T> for Session {
    fn from(value: T) -> Self {
        let r = value.as_ref();
        let id = r.0;
        let version = r.1;
        Session { id, version }
    }
}

impl ReceiverConfig {
    pub fn bytes_per_sample(&self) -> usize {
        self.audio_format
            .frame_format
            .sample_format
            .bytes_per_sample()
    }

    pub fn bytes_per_frame(&self) -> usize {
        formats::bytes_per_frame(
            self.audio_format.frame_format.channels,
            self.audio_format.frame_format.sample_format,
        )
    }

    pub fn frames_in_link_offset(&self) -> Frames {
        formats::duration_to_frames(
            Duration::from_micros((self.link_offset.get() * MICROS_PER_MILLI_F).round() as u64),
            self.audio_format.sample_rate,
        )
        .round() as Frames
    }

    pub(crate) fn frames_in_buffer(&self, buffer_len: usize) -> u64 {
        buffer_len as u64 / self.bytes_per_frame() as u64
    }

    pub fn to_link_offset(&self, samples: usize) -> MilliSeconds {
        formats::to_link_offset(samples, self.audio_format.sample_rate)
    }

    pub fn duration_to_frames(&self, duration: Duration) -> f64 {
        formats::duration_to_frames(duration, self.audio_format.sample_rate)
    }

    pub fn frames_to_duration(&self, frames: Frames) -> Duration {
        formats::frames_to_duration(frames, self.audio_format.sample_rate)
    }

    pub fn frames_to_duration_float(&self, frames: f64) -> Duration {
        formats::frames_to_duration_float(frames, self.audio_format.sample_rate)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionInfo {
    pub id: Session,
    pub name: String,
    pub legs: Legs<SessionLeg>,
    pub channels: usize,
    pub sample_format: SampleFormat,
    pub sample_rate: FramesPerSecond,
    pub packet_time: MutableDuration,
    pub channel_labels: Vec<String>,
    pub rtp_offset: u32,
    pub payload_type: u8,
    /// Whether the sender takes part in RTCP: announced with `a=rtcp` (RFC 3605), ruled out with
    /// `b=RS:0` and `b=RR:0` (RFC 3556). `None` if the session description says neither.
    #[serde(default)]
    pub rtcp: Option<bool>,
    /// The TTL announced for IPv4 multicast addresses in the `c=` lines.
    #[serde(default = "default_multicast_ttl")]
    pub multicast_ttl: u8,
}

fn default_multicast_ttl() -> u8 {
    DEFAULT_MULTICAST_TTL
}

impl SessionInfo {
    /// The name the session is described with: its name, or its ID if it has none.
    pub fn session_name(&self) -> String {
        if self.name.trim().is_empty() {
            self.id.id.to_string()
        } else {
            self.name.clone()
        }
    }
}

/// The parts of a session description that differ between the legs of a redundant stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLeg {
    pub destination_ip: IpAddr,
    pub destination_port: u16,
    /// The IP address of the sender on this leg's network.
    pub origin_ip: IpAddr,
    pub refclk: RefClk,
    /// The RTCP port, if it is not the RTP port + 1 or is given explicitly (`a=rtcp`, RFC 3605).
    #[serde(default)]
    pub rtcp_port: Option<u16>,
}

impl From<&SessionInfo> for SessionDescription {
    fn from(value: &SessionInfo) -> Self {
        // the origin is the sender's address on the primary network
        let leg = &value.legs.primary;

        let mut sd = SessionDescription {
            version: 0,
            ..Default::default()
        };

        sd.origin.username = "-".to_owned();
        sd.origin.session_id = value.id.id;
        sd.origin.session_version = value.id.version;
        sd.origin.network_type = "IN".to_owned();
        sd.origin.address_type = if leg.origin_ip.is_ipv4() {
            "IP4".to_owned()
        } else {
            "IP6".to_owned()
        };
        sd.origin.unicast_address = leg.origin_ip.to_string();

        sd.session_name = value.session_name();

        sd.session_information = Some(format!(
            "{} channels: {}",
            value.channels,
            value.channel_labels.join(", ")
        ));

        sd.time_descriptions.push(TimeDescription {
            timing: Timing {
                start_time: 0,
                stop_time: 0,
            },
            repeat_times: vec![],
        });

        sd.attributes
            .push(Attribute::new("recvonly".to_owned(), None));

        // RAVENNA: the synchronization source of all streams of the session
        sd.attributes.push(Attribute::new(
            "clock-domain".to_owned(),
            Some(format!("PTPv2 {}", leg.refclk.ptp_domain().unwrap_or(0))),
        ));

        if value.legs.is_redundant() {
            // RFC 7104 duplication group, the order of the mids gives primary and secondary
            sd.attributes.push(Attribute::new(
                "group".to_owned(),
                Some(format!("DUP {PRIMARY_MID} {SECONDARY_MID}")),
            ));
        }

        for (leg, session_leg) in value.legs.iter() {
            let mid = value.legs.is_redundant().then_some(match leg {
                Leg::Primary => PRIMARY_MID,
                Leg::Secondary => SECONDARY_MID,
            });
            sd.media_descriptions
                .push(media_description(value, session_leg, mid));
        }

        sd
    }
}

/// Media ids of the legs of a redundant session.
const PRIMARY_MID: &str = "primary";
const SECONDARY_MID: &str = "secondary";

fn media_description(info: &SessionInfo, leg: &SessionLeg, mid: Option<&str>) -> MediaDescription {
    let address_type = if leg.destination_ip.is_ipv4() {
        "IP4"
    } else {
        "IP6"
    };

    let mut media = MediaDescription::default();
    media.media_name = MediaName {
        media: "audio".to_owned(),
        port: RangedPort {
            value: leg.destination_port as isize,
            range: None,
        },
        protos: vec!["RTP/AVP".to_owned()],
        formats: vec![info.payload_type.to_string()],
    };
    // IPv4 multicast addresses require a TTL (RFC 8866); unicast and IPv6 addresses must not have one
    let ttl = match leg.destination_ip {
        IpAddr::V4(ip) if ip.is_multicast() => Some(isize::from(info.multicast_ttl)),
        _ => None,
    };
    media.connection_information = Some(ConnectionInformation {
        network_type: "IN".to_owned(),
        address_type: address_type.to_owned(),
        address: Some(Address {
            address: leg.destination_ip.to_string(),
            ttl,
            range: None,
        }),
    });
    media.attributes.push(Attribute::new(
        "rtpmap".to_owned(),
        Some(format!(
            "{} {}/{}/{}",
            info.payload_type, info.sample_format, info.sample_rate, info.channels
        )),
    ));
    if leg.destination_ip.is_multicast() {
        // the sender's address on this leg's network, the origin only has the primary one (RFC 4570)
        media.attributes.push(Attribute::new(
            "source-filter".to_owned(),
            Some(format!(
                " incl IN {address_type} {} {}",
                leg.destination_ip, leg.origin_ip
            )),
        ));
    }
    media.attributes.push(Attribute::new(
        "ptime".to_owned(),
        Some(info.packet_time.get().to_string()),
    ));
    // RAVENNA: the frames per packet, which older RAVENNA receivers use instead of the ptime
    if let Some(frames) = framecount(info.packet_time.get(), info.sample_rate) {
        media.attributes.push(Attribute::new(
            "framecount".to_owned(),
            Some(frames.to_string()),
        ));
    }
    media.attributes.push(Attribute::new(
        "ts-refclk".to_owned(),
        Some(leg.refclk.to_string()),
    ));
    media.attributes.push(Attribute::new(
        "mediaclk".to_owned(),
        Some(format!("direct={}", info.rtp_offset)),
    ));
    // RAVENNA: the RTP timestamp at the epoch of the clock, the same as the mediaclk offset
    media.attributes.push(Attribute::new(
        "sync-time".to_owned(),
        Some(info.rtp_offset.to_string()),
    ));
    match info.rtcp {
        Some(true) => {
            let port = leg
                .rtcp_port
                .unwrap_or(crate::rtcp::rtcp_port(leg.destination_port));
            media
                .attributes
                .push(Attribute::new("rtcp".to_owned(), Some(port.to_string())));
        }
        Some(false) => {
            // no bandwidth for RTCP senders and receivers means no RTCP (RFC 3556)
            for bandwidth_type in ["RS", "RR"] {
                media.bandwidth.push(Bandwidth {
                    experimental: false,
                    bandwidth_type: bandwidth_type.to_owned(),
                    bandwidth: 0,
                });
            }
        }
        None => {}
    }
    if let Some(mid) = mid {
        media
            .attributes
            .push(Attribute::new("mid".to_owned(), Some(mid.to_owned())));
    }
    media
}

/// The RTCP port of a media description's `a=rtcp:<port> [<address>]` attribute (RFC 3605).
fn rtcp_port_attribute(media: &MediaDescription) -> Option<u16> {
    media
        .attribute("rtcp")
        .flatten()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()
}

/// Whether a session takes part in RTCP, as far as its description tells: `a=rtcp` announces it, zero
/// bandwidth for RTCP senders and receivers (`b=RS:0`, `b=RR:0`, RFC 3556) rules it out.
fn rtcp_signalled(sd: &SessionDescription, media: &MediaDescription) -> Option<bool> {
    if media.attribute("rtcp").is_some() {
        return Some(true);
    }
    let zero = |bandwidth_type: &str| {
        media
            .bandwidth
            .iter()
            .chain(&sd.bandwidth)
            .find(|it| it.bandwidth_type == bandwidth_type)
            .is_some_and(|it| it.bandwidth == 0)
    };
    (zero("RS") && zero("RR")).then_some(false)
}

/// The number of frames in a packet of the given packet time, if it is a whole number.
fn framecount(packet_time: MilliSeconds, sample_rate: FramesPerSecond) -> Option<u64> {
    let frames = packet_time as f64 * sample_rate as f64 / 1000.0;
    let rounded = frames.round();
    ((frames - rounded).abs() < 1e-3 && rounded >= 1.0).then_some(rounded as u64)
}

/// The frames per packet of a RAVENNA `a=framecount:<frames>` attribute. A range (`<min>-<max>`)
/// gives the largest.
fn parse_framecount(value: &str) -> Option<u64> {
    let frames = value.trim().rsplit('-').next()?.trim().parse().ok()?;
    (frames > 0).then_some(frames)
}

/// The PTP domain of a RAVENNA `a=clock-domain:PTPv2 <domain>` attribute, if the session has one.
fn clock_domain(sd: &SessionDescription) -> Option<u32> {
    let value = sd.attribute("clock-domain")?;
    CLOCK_DOMAIN_REGEX.captures(value)?[1].parse().ok()
}

/// Reject streams whose rate deviates from the nominal one (RAVENNA `a=clock-deviation:<num>/<den>`),
/// they cannot be played out with the local media clock.
fn check_clock_deviation(
    sd: &SessionDescription,
    media: &MediaDescription,
) -> Result<(), ConfigError> {
    let Some(value) = attribute(sd, media, "clock-deviation") else {
        return Ok(());
    };
    let deviation = CLOCK_DEVIATION_REGEX
        .captures(value)
        .and_then(|caps| Some((caps[1].parse::<u64>().ok()?, caps[2].parse::<u64>().ok()?)));
    match deviation {
        Some((num, den)) if num == den && num > 0 => Ok(()),
        Some(_) => Err(ConfigError::InvalidSdp(format!(
            "clock deviation {value} is not supported, the stream must run at its nominal rate"
        ))),
        None => Err(ConfigError::InvalidSdp(format!(
            "malformed clock deviation: {value}"
        ))),
    }
}

/// Look up an attribute that may be given at media level or, as a default for all media, at session level
/// (e.g. `ts-refclk` and `mediaclk`, RFC 7273).
fn attribute<'a>(
    sd: &'a SessionDescription,
    media: &'a MediaDescription,
    key: &str,
) -> Option<&'a str> {
    media
        .attribute(key)
        .flatten()
        .or_else(|| sd.attribute(key).map(String::as_str))
}

/// The TTL of a `c=` line's IPv4 multicast address (`<address>/<ttl>[/<number of addresses>]`), if it has
/// one.
fn connection_ttl(address: &str) -> Option<u8> {
    let mut parts = address.split('/');
    match parts.next()?.parse() {
        Ok(IpAddr::V4(ip)) if ip.is_multicast() => parts.next()?.parse().ok(),
        _ => None,
    }
}

/// Parse the address of a `c=` line: `<address>[/<ttl>][/<number of addresses>]` for IPv4,
/// `<address>[/<number of addresses>]` for IPv6.
fn parse_connection_address(address: &str) -> Result<IpAddr, ConfigError> {
    let ip = address.split('/').next().unwrap_or_default();
    ip.parse()
        .map_err(|_| ConfigError::InvalidSdp(format!("invalid connection address: {address}")))
}

/// The media descriptions of the legs of a session: the two media descriptions of a duplication group
/// (`a=group:DUP <primary mid> <secondary mid>`, RFC 7104, SMPTE ST 2022-7), otherwise the first media
/// description.
fn select_media(sd: &SessionDescription) -> Result<Legs<&MediaDescription>, ConfigError> {
    let dup_group = sd
        .attributes
        .iter()
        .filter(|a| a.key == "group")
        .filter_map(|a| a.value.as_deref())
        .map(|v| v.split_whitespace().collect::<Vec<_>>())
        .find(|tokens| tokens.first() == Some(&"DUP"));

    if let Some(tokens) = dup_group
        && let [_, primary, secondary, ..] = tokens.as_slice()
    {
        // the mids are just names, which one is primary is given by their order in the group
        let find = |mid: &str| {
            sd.media_descriptions
                .iter()
                .find(|m| m.attribute("mid").flatten() == Some(mid))
                .ok_or_else(|| {
                    ConfigError::InvalidSdp(format!("no media description with mid '{mid}'"))
                })
        };
        return Ok(Legs::redundant(find(primary)?, find(secondary)?));
    }

    sd.media_descriptions
        .first()
        .map(Legs::single)
        .ok_or_else(|| ConfigError::InvalidSdp("no media description found".to_owned()))
}

/// The (first) format of a media description and its rtpmap.
fn media_format(media: &MediaDescription) -> Result<(&str, &str), ConfigError> {
    let fmt = media
        .media_name
        .formats
        .first()
        .ok_or_else(|| ConfigError::InvalidSdp("no media format found".to_owned()))?;

    // there is one rtpmap per payload type, use the one for the (first) format of the media
    let rtpmap = media
        .attributes
        .iter()
        .filter(|a| a.key == "rtpmap")
        .filter_map(|a| a.value.as_deref())
        .find(|v| v.split_whitespace().next() == Some(fmt.as_str()))
        .ok_or_else(|| ConfigError::InvalidSdp(format!("no rtpmap found for format {fmt}")))?;

    Ok((fmt, rtpmap))
}

/// The leg-specific parts of a media description. The sender's address is taken from the
/// `a=source-filter` attribute (RFC 4570) if there is one, otherwise from the origin.
fn session_leg(
    sd: &SessionDescription,
    media: &MediaDescription,
    origin_ip: IpAddr,
) -> Result<SessionLeg, ConfigError> {
    let destination_address = media
        .connection_information
        .as_ref()
        .or(sd.connection_information.as_ref())
        .ok_or_else(|| {
            ConfigError::InvalidSdp(format!("no connection information for media {media:?}"))
        })?
        .address
        .as_ref()
        .ok_or_else(|| ConfigError::InvalidSdp("no address for media".to_owned()))?
        .address
        .to_owned();
    let destination_ip = parse_connection_address(&destination_address)?;
    let destination_port = media.media_name.port.value.to_owned() as u16;

    let origin_ip = attribute(sd, media, "source-filter")
        .and_then(source_filter_origin)
        .unwrap_or(origin_ip);

    // older RAVENNA senders only give the PTP domain of their clock
    let refclk = attribute(sd, media, "ts-refclk")
        .map(RefClk::parse)
        .or_else(|| clock_domain(sd).map(|_| RefClk::Traceable))
        .ok_or_else(|| ConfigError::InvalidSdp("no ts-refclk".to_owned()))?;

    Ok(SessionLeg {
        destination_ip,
        destination_port,
        origin_ip,
        refclk,
        rtcp_port: rtcp_port_attribute(media),
    })
}

/// The (first) source address of an inclusive source filter:
/// `incl IN <IP4|IP6|*> <destination address> <source address> …` (RFC 4570).
fn source_filter_origin(filter: &str) -> Option<IpAddr> {
    match filter.split_whitespace().collect::<Vec<_>>().as_slice() {
        ["incl", "IN", _, _, source, ..] => source.parse().ok(),
        _ => None,
    }
}

impl TryFrom<&SessionDescription> for SessionInfo {
    type Error = ConfigError;

    fn try_from(sd: &SessionDescription) -> Result<Self, Self::Error> {
        let origin_ip = sd.origin.unicast_address.parse()?;

        let Legs {
            primary: media,
            secondary: secondary_media,
        } = select_media(sd)?;

        let (fmt, rtpmap) = media_format(media)?;
        if let Some(secondary) = secondary_media
            && media_format(secondary)? != (fmt, rtpmap)
        {
            return Err(ConfigError::InvalidSdp(
                "the legs of the DUP group have different formats".to_owned(),
            ));
        }

        let (payload_type, sample_format, sample_rate, channels) =
            if let Some(caps) = RTPMAP_REGEX.captures(rtpmap) {
                // the regex only guarantees digits, the numbers may still overflow
                let sample_rate: FramesPerSecond = caps[3]
                    .parse()
                    .map_err(|_| ConfigError::InvalidSdp("invalid sample rate".to_owned()))?;
                let channels: usize = caps[4]
                    .parse()
                    .map_err(|_| ConfigError::InvalidSdp("invalid channel count".to_owned()))?;
                (caps[1].to_owned(), caps[2].parse()?, sample_rate, channels)
            } else {
                return Err(ConfigError::InvalidSdp("malformed rtpmap".to_owned()));
            };

        if sample_rate == 0 {
            return Err(ConfigError::InvalidSdp("sample rate is 0".to_owned()));
        }
        if !(1..=MAX_SDP_CHANNELS).contains(&channels) {
            return Err(ConfigError::InvalidSdp(format!(
                "channel count {channels} out of range 1..={MAX_SDP_CHANNELS}"
            )));
        }

        let no_labels = |count| Vec::with_capacity(count);

        let mut channel_labels = if let Some(i) = &sd.session_information {
            if let Some(caps) = CHANNELS_REGEX.captures(i) {
                caps[2].split(", ").map(|it| it.to_owned()).collect()
            } else {
                no_labels(channels)
            }
        } else {
            no_labels(channels)
        };
        adjust_labels_for_channel_count(channels, &mut channel_labels);

        if payload_type != fmt {
            return Err(ConfigError::InvalidSdp(
                "rtpmap and media description payload types do not match".to_owned(),
            ));
        }

        let packet_time = if let Some(ptime) =
            attribute(sd, media, "ptime").and_then(|p| p.trim().parse().ok())
        {
            ptime
        } else if let Some(frames) = attribute(sd, media, "framecount").and_then(parse_framecount) {
            // older RAVENNA senders only give the frames per packet
            MutableDuration::from_str(&(frames as f64 * 1000.0 / sample_rate as f64).to_string())?
        } else {
            return Err(ConfigError::InvalidSdp("no ptime".to_owned()));
        };

        check_clock_deviation(sd, media)?;
        if let Some(secondary) = secondary_media {
            check_clock_deviation(sd, secondary)?;
        }

        let name = sd.session_name.clone();
        let session_id = sd.origin.session_id;
        let session_version = sd.origin.session_version;

        let frame_format = FrameFormat {
            channels,
            sample_format,
        };
        let audio_format = AudioFormat {
            frame_format,
            sample_rate,
        };
        let session_id = Session {
            id: session_id,
            version: session_version,
        };

        let rtp_offset = attribute(sd, media, "mediaclk")
            .and_then(|clk| {
                if let Some(caps) = MEDIACLK_REGEX.captures(clk) {
                    caps[1].parse().ok()
                } else {
                    None
                }
            })
            // RAVENNA: the RTP timestamp at the epoch, only valid with a clock domain
            .or_else(|| {
                clock_domain(sd)?;
                attribute(sd, media, "sync-time")?.trim().parse().ok()
            })
            .unwrap_or(0);

        let payload_type = payload_type
            .parse()
            .map_err(|_| ConfigError::InvalidSdp("invalid payload type".to_owned()))?;

        let rtcp = rtcp_signalled(sd, media);

        let legs = Legs {
            primary: media,
            secondary: secondary_media,
        }
        .try_map(|media| session_leg(sd, media, origin_ip))?;

        let multicast_ttl = media
            .connection_information
            .as_ref()
            .or(sd.connection_information.as_ref())
            .and_then(|it| it.address.as_ref())
            .and_then(|it| connection_ttl(&it.address))
            .unwrap_or(DEFAULT_MULTICAST_TTL);

        Ok(SessionInfo {
            id: session_id,
            name,
            channels,
            legs,
            packet_time,
            sample_format: audio_format.frame_format.sample_format,
            sample_rate: audio_format.sample_rate,
            channel_labels,
            rtp_offset,
            payload_type,
            rtcp,
            multicast_ttl,
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn grandmaster_refclk_is_formatted_as_in_rfc_7273() {
        let gm = ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x0f, 0xfa, 0xd0]);
        let refclk = RefClk::ptp_grandmaster(gm, 0);
        assert_eq!(
            refclk.to_string(),
            "ptp=IEEE1588-2008:00-1D-C1-FF-FE-0F-FA-D0:0"
        );
        assert_eq!(RefClk::parse(&refclk.to_string()), refclk);
    }
    use std::io::Cursor;

    fn parse(sdp: &str) -> Result<SessionInfo, ConfigError> {
        let sdp = sdp.replace('\n', "\r\n");
        let sd = SessionDescription::unmarshal(&mut Cursor::new(&sdp)).expect("valid SDP syntax");
        SessionInfo::try_from(&sd)
    }

    /// Media-level reference clock and offset, IPv4 multicast with TTL, as sent by most AES67 devices.
    const TYPICAL: &str = "v=0
o=- 1311738121 1311738122 IN IP4 192.168.1.1
s=Stage left I/O
i=2 channels: Left, Right
t=0 0
m=audio 5004 RTP/AVP 97
c=IN IP4 239.69.1.1/32
a=recvonly
a=rtpmap:97 L24/48000/2
a=ptime:1
a=ts-refclk:ptp=IEEE1588-2008:39-A7-94-FF-FE-07-CB-D0:0
a=mediaclk:direct=963214424
";

    #[test]
    fn receiver_config_is_created_from_sdp_content() {
        // pasted SDP often has plain line feeds and surrounding whitespace
        for sdp in [
            TYPICAL.to_owned(),
            TYPICAL.replace('\n', "\r\n"),
            format!("\n  {}\n\n", TYPICAL.trim()),
        ] {
            let config = PartialReceiverConfig::from_sdp_content(&sdp).expect("valid AES67 SDP");
            assert_eq!(config.label.as_deref(), Some("Stage left I/O"));
            assert_eq!(
                config.legs,
                Some(Legs::single(ReceiverLeg {
                    source: SocketAddr::from(([239, 69, 1, 1], 5004)),
                    origin_ip: IpAddr::from([192, 168, 1, 1]),
                    rtcp_port: None,
                }))
            );
            assert_eq!(config.rtp_offset, Some(963214424));
            assert_eq!(config.channel_labels, vec!["Left", "Right"]);
            let format = config.audio_format.expect("audio format");
            assert_eq!(format.sample_rate, 48_000);
            assert_eq!(format.frame_format.channels, 2);
            assert_eq!(format.frame_format.sample_format, SampleFormat::L24);
        }
    }

    #[test]
    fn invalid_sdp_content_is_an_error() {
        assert!(matches!(
            PartialReceiverConfig::from_sdp_content("this is not an SDP"),
            Err(ConfigError::InvalidSdp(_))
        ));
    }

    /// Serves one HTTP response on a local port and returns the URL to request it from.
    fn serve_once(status: &'static str, body: &'static str) -> String {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("free port");
        let url = format!(
            "http://{}/stream.sdp",
            listener.local_addr().expect("bound")
        );
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("request");
            // the request ends with an empty line
            for line in BufReader::new(&stream).lines() {
                if line.map_or(true, |it| it.is_empty()) {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .ok();
        });
        url
    }

    #[tokio::test]
    async fn receiver_config_is_created_from_sdp_url() {
        let config = PartialReceiverConfig::from_sdp_url(&serve_once("200 OK", TYPICAL))
            .await
            .expect("SDP served");
        assert_eq!(config.label.as_deref(), Some("Stage left I/O"));
    }

    #[tokio::test]
    async fn unavailable_sdp_url_is_not_parsed() {
        let not_found = serve_once("404 Not Found", "<html>not found</html>");
        assert!(matches!(
            PartialReceiverConfig::from_sdp_url(&not_found).await,
            Err(ConfigError::SdpUnavailable(_))
        ));
        // nothing listens on the port any more
        assert!(matches!(
            PartialReceiverConfig::from_sdp_url(&not_found).await,
            Err(ConfigError::SdpUnavailable(_))
        ));
    }

    /// A redundant stream as announced by a real device: RFC 7104 duplication group, a source filter per
    /// leg and a session level connection that repeats the primary leg's.
    const REDUNDANT: &str = "v=0
o=- 4 0 IN IP4 10.47.1.109
s=Anubis_611465_4
c=IN IP4 239.1.1.109/15
t=0 0
a=clock-domain:PTPv2 0
a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-0F-FA-D0:0
a=mediaclk:direct=0
a=group:DUP Primary Secondary
m=audio 5004 RTP/AVP 98
c=IN IP4 239.1.1.109/15
a=rtpmap:98 L24/48000/8
a=source-filter: incl IN IP4 239.1.1.109 10.47.1.109
a=clock-domain:PTPv2 0
a=sync-time:0
a=framecount:48
a=palign:0
a=ptime:1
a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-0F-FA-D0:0
a=mediaclk:direct=0
a=recvonly
a=mid:Primary
m=audio 5004 RTP/AVP 98
c=IN IP4 239.1.2.210/15
a=rtpmap:98 L24/48000/8
a=source-filter: incl IN IP4 239.1.2.210 10.47.2.102
a=clock-domain:PTPv2 0
a=sync-time:0
a=framecount:48
a=palign:0
a=ptime:1
a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-0F-FA-D0:0
a=mediaclk:direct=0
a=recvonly
a=mid:Secondary
";

    #[test]
    fn redundant_sdp_is_parsed() {
        let info = parse(REDUNDANT).expect("valid redundant SDP");
        let refclk = RefClk::Master {
            standard: "IEEE1588-2008".to_owned(),
            mac: "00-1D-C1-FF-FE-0F-FA-D0".to_owned(),
            domain: 0,
        };
        assert_eq!(
            info.legs,
            Legs::redundant(
                SessionLeg {
                    destination_ip: IpAddr::from([239, 1, 1, 109]),
                    destination_port: 5004,
                    origin_ip: IpAddr::from([10, 47, 1, 109]),
                    refclk: refclk.clone(),
                    rtcp_port: None,
                },
                SessionLeg {
                    destination_ip: IpAddr::from([239, 1, 2, 210]),
                    destination_port: 5004,
                    // from the source filter, the o= line only has the primary network's address
                    origin_ip: IpAddr::from([10, 47, 2, 102]),
                    refclk,
                    rtcp_port: None,
                }
            )
        );
        assert_eq!(info.channels, 8);
        assert_eq!(info.payload_type, 98);
    }

    #[test]
    fn primary_leg_is_given_by_the_order_in_the_dup_group() {
        let sdp = REDUNDANT.replace(
            "a=group:DUP Primary Secondary",
            "a=group:DUP Secondary Primary",
        );
        let info = parse(&sdp).expect("valid redundant SDP");
        assert_eq!(
            info.legs.primary.destination_ip,
            IpAddr::from([239, 1, 2, 210])
        );
        assert_eq!(
            info.legs.secondary.expect("secondary leg").destination_ip,
            IpAddr::from([239, 1, 1, 109])
        );
    }

    #[test]
    fn dup_group_with_unknown_mid_is_an_error() {
        let sdp = REDUNDANT.replace(
            "a=group:DUP Primary Secondary",
            "a=group:DUP Primary Tertiary",
        );
        assert!(matches!(parse(&sdp), Err(ConfigError::InvalidSdp(_))));
    }

    #[test]
    fn dup_group_legs_must_have_the_same_format() {
        let sdp = REDUNDANT.replacen("a=rtpmap:98 L24/48000/8", "a=rtpmap:98 L24/48000/2", 1);
        assert!(matches!(parse(&sdp), Err(ConfigError::InvalidSdp(_))));
    }

    #[test]
    fn redundant_receiver_config_is_created_from_sdp() {
        let config = PartialReceiverConfig::from_sdp_content(REDUNDANT).expect("valid SDP");
        let legs = config.legs.expect("legs");
        assert_eq!(
            legs.secondary,
            Some(ReceiverLeg {
                source: SocketAddr::from(([239, 1, 2, 210], 5004)),
                origin_ip: IpAddr::from([10, 47, 2, 102]),
                rtcp_port: None,
            })
        );
    }

    #[test]
    fn out_of_range_rtpmap_numbers_are_an_error() {
        for rtpmap in [
            "97 L24/99999999999999999999/2",
            "97 L24/48000/99999999999999999999999",
            "97 L24/48000/18446744073709551615",
            "97 L24/48000/513",
            "97 L24/48000/0",
            "97 L24/0/2",
        ] {
            let sdp = TYPICAL.replace("97 L24/48000/2", rtpmap);
            let res = parse(&sdp);
            assert!(
                matches!(res, Err(ConfigError::InvalidSdp(_))),
                "{rtpmap}: {res:?}"
            );
        }
    }

    #[test]
    fn max_channel_count_is_accepted() {
        let rtpmap = format!("97 L16/48000/{MAX_SDP_CHANNELS}");
        let sdp = TYPICAL.replace("97 L24/48000/2", &rtpmap);
        let info = parse(&sdp).expect("valid SDP");
        assert_eq!(info.channels, MAX_SDP_CHANNELS);
        assert_eq!(info.channel_labels.len(), MAX_SDP_CHANNELS);
    }

    #[test]
    fn typical_sdp_is_parsed() {
        let info = parse(TYPICAL).expect("valid AES67 SDP");
        assert_eq!(
            info.legs.primary.destination_ip,
            IpAddr::from([239, 69, 1, 1])
        );
        assert_eq!(info.legs.primary.destination_port, 5004);
        assert_eq!(info.legs.primary.origin_ip, IpAddr::from([192, 168, 1, 1]));
        assert_eq!(info.payload_type, 97);
        assert_eq!(info.sample_format, SampleFormat::L24);
        assert_eq!(info.sample_rate, 48_000);
        assert_eq!(info.channels, 2);
        assert_eq!(info.channel_labels, vec!["Left", "Right"]);
        assert_eq!(info.rtp_offset, 963214424);
        assert_eq!(
            info.legs.primary.refclk,
            RefClk::Master {
                standard: "IEEE1588-2008".to_owned(),
                mac: "39-A7-94-FF-FE-07-CB-D0".to_owned(),
                domain: 0
            }
        );
    }

    #[test]
    fn session_level_clock_attributes_unicast_and_multiple_formats_are_supported() {
        let sdp = "v=0
o=- 1 1 IN IP4 192.168.1.2
s=Unicast
t=0 0
a=ts-refclk:ptp=IEEE1588-2008:traceable
a=mediaclk:direct=1000
m=audio 5006 RTP/AVP 98 96
c=IN IP4 192.168.1.3
a=rtpmap:96 L24/48000/8
a=rtpmap:98 L16/96000/4
a=ptime:0.125
";
        let info = parse(sdp).expect("valid SDP");
        assert_eq!(
            info.legs.primary.destination_ip,
            IpAddr::from([192, 168, 1, 3])
        );
        assert_eq!(info.legs.primary.refclk, RefClk::Traceable);
        assert_eq!(info.rtp_offset, 1000);
        // the rtpmap of the first format is used, not the first rtpmap
        assert_eq!(info.payload_type, 98);
        assert_eq!(info.sample_format, SampleFormat::L16);
        assert_eq!(info.sample_rate, 96_000);
        assert_eq!(info.channels, 4);
    }

    #[test]
    fn media_level_attributes_override_session_level_ones() {
        let sdp = TYPICAL.replace(
            "t=0 0\n",
            "t=0 0\na=mediaclk:direct=5\na=ts-refclk:ptp=IEEE1588-2008:traceable\n",
        );
        let info = parse(&sdp).expect("valid SDP");
        assert_eq!(info.rtp_offset, 963214424);
        assert!(matches!(info.legs.primary.refclk, RefClk::Master { .. }));
    }

    #[test]
    fn ipv6_is_supported() {
        let sdp = TYPICAL
            .replace("c=IN IP4 239.69.1.1/32", "c=IN IP6 ff15::1:2")
            .replace("IN IP4 192.168.1.1", "IN IP6 fd00::1");
        let info = parse(&sdp).expect("valid SDP");
        assert_eq!(
            info.legs.primary.destination_ip,
            "ff15::1:2".parse::<IpAddr>().expect("ip")
        );
        assert_eq!(
            info.legs.primary.origin_ip,
            "fd00::1".parse::<IpAddr>().expect("ip")
        );
    }

    #[test]
    fn ts_refclk_forms_are_parsed() {
        let master = |standard: &str, mac: &str, domain| RefClk::Master {
            standard: standard.to_owned(),
            mac: mac.to_owned(),
            domain,
        };
        assert_eq!(
            RefClk::parse("ptp=IEEE1588-2008:39-A7-94-FF-FE-07-CB-D0:3"),
            master("IEEE1588-2008", "39-A7-94-FF-FE-07-CB-D0", 3)
        );
        // the domain is optional
        assert_eq!(
            RefClk::parse("ptp=IEEE802.1AS-2011:39-A7-94-FF-FE-07-CB-D0"),
            master("IEEE802.1AS-2011", "39-A7-94-FF-FE-07-CB-D0", 0)
        );
        assert_eq!(
            RefClk::parse("ptp=IEEE1588-2008:traceable"),
            RefClk::Traceable
        );
        assert_eq!(RefClk::parse("ptp=traceable"), RefClk::Traceable);
        assert_eq!(
            RefClk::parse("localmac=7C-E9-D3-1B-9A-AF"),
            RefClk::Other("localmac=7C-E9-D3-1B-9A-AF".to_owned())
        );
        assert_eq!(
            RefClk::parse("ptp=IEEE1588-2008:39-A7-94-FF-FE-07-CB-D0:x"),
            RefClk::Other("ptp=IEEE1588-2008:39-A7-94-FF-FE-07-CB-D0:x".to_owned())
        );
    }

    fn session_info(destination_ip: IpAddr, refclk: RefClk) -> SessionInfo {
        SessionInfo {
            id: Session { id: 42, version: 7 },
            name: "Test".to_owned(),
            legs: Legs::single(SessionLeg {
                destination_ip,
                destination_port: 5004,
                origin_ip: IpAddr::from([192, 168, 1, 10]),
                refclk,
                rtcp_port: None,
            }),
            channels: 2,
            sample_format: SampleFormat::L16,
            sample_rate: 48_000,
            packet_time: "1".parse().expect("valid packet time"),
            channel_labels: vec!["L".to_owned(), "R".to_owned()],
            rtp_offset: 12345,
            payload_type: 97,
            rtcp: None,
            multicast_ttl: DEFAULT_MULTICAST_TTL,
        }
    }

    fn round_trip(info: &SessionInfo) -> (String, SessionInfo) {
        let text = SessionDescription::from(info).marshal();
        let sd = SessionDescription::unmarshal(&mut Cursor::new(&text)).expect("valid SDP syntax");
        (
            text,
            SessionInfo::try_from(&sd).expect("own SDP is accepted"),
        )
    }

    #[test]
    fn multicast_ttl_is_announced_and_parsed() {
        let mut info = session_info(IpAddr::from([239, 69, 1, 1]), RefClk::Traceable);
        info.multicast_ttl = 7;
        let (text, parsed) = round_trip(&info);
        assert!(text.contains("c=IN IP4 239.69.1.1/7\r\n"), "{text}");
        assert_eq!(parsed.multicast_ttl, 7);

        // the TTL of the c= line, the default without one
        assert_eq!(parse(TYPICAL).expect("valid SDP").multicast_ttl, 32);
        let sdp = TYPICAL.replace("239.69.1.1/32", "239.69.1.1/15/2");
        assert_eq!(parse(&sdp).expect("valid SDP").multicast_ttl, 15);
        let sdp = TYPICAL.replace("239.69.1.1/32", "192.168.1.3");
        let info = parse(&sdp).expect("valid SDP");
        assert_eq!(info.multicast_ttl, DEFAULT_MULTICAST_TTL);
    }

    #[test]
    fn generated_redundant_sdp_round_trips() {
        let mut info = session_info(IpAddr::from([239, 69, 1, 1]), RefClk::Traceable);
        let secondary = SessionLeg {
            destination_ip: IpAddr::from([239, 70, 1, 1]),
            destination_port: 5006,
            origin_ip: IpAddr::from([192, 168, 2, 10]),
            refclk: RefClk::Traceable,
            rtcp_port: None,
        };
        info.legs.secondary = Some(secondary.clone());

        let (text, parsed) = round_trip(&info);
        assert!(text.contains("a=group:DUP primary secondary\r\n"), "{text}");
        assert!(
            text.contains("a=source-filter: incl IN IP4 239.70.1.1 192.168.2.10\r\n"),
            "{text}"
        );
        assert!(text.contains("a=mid:secondary\r\n"), "{text}");
        assert_eq!(parsed.legs, info.legs);
        assert_eq!(parsed.channels, info.channels);
    }

    #[test]
    fn generated_single_leg_sdp_has_no_dup_group() {
        let info = session_info(IpAddr::from([239, 69, 1, 1]), RefClk::Traceable);
        let (text, parsed) = round_trip(&info);
        assert!(!text.contains("a=group"), "{text}");
        assert!(!text.contains("a=mid"), "{text}");
        assert!(
            text.contains("a=source-filter: incl IN IP4 239.69.1.1 192.168.1.10\r\n"),
            "{text}"
        );
        assert_eq!(parsed.legs, info.legs);
    }

    #[test]
    fn generated_sdp_round_trips() {
        for (ip, refclk, expected_c, expected_refclk) in [
            (
                IpAddr::from([239, 69, 1, 1]),
                RefClk::Traceable,
                "c=IN IP4 239.69.1.1/32\r\n",
                "a=ts-refclk:ptp=IEEE1588-2008:traceable\r\n",
            ),
            (
                IpAddr::from([192, 168, 1, 20]),
                RefClk::Master {
                    standard: "IEEE1588-2008".to_owned(),
                    mac: "00-1D-C1-FF-FE-0F-FA-D0".to_owned(),
                    domain: 0,
                },
                "c=IN IP4 192.168.1.20\r\n",
                "a=ts-refclk:ptp=IEEE1588-2008:00-1D-C1-FF-FE-0F-FA-D0:0\r\n",
            ),
            (
                "ff15::1".parse().expect("ip"),
                RefClk::Traceable,
                "c=IN IP6 ff15::1\r\n",
                "a=ts-refclk:ptp=IEEE1588-2008:traceable\r\n",
            ),
        ] {
            let info = session_info(ip, refclk.clone());
            let (text, parsed) = round_trip(&info);
            assert!(text.contains(expected_c), "{text}");
            assert!(text.contains(expected_refclk), "{text}");
            assert_eq!(parsed.legs.primary.destination_ip, ip);
            assert_eq!(parsed.legs.primary.refclk, refclk);
            assert_eq!(parsed.sample_format, SampleFormat::L16);
            assert_eq!(parsed.rtp_offset, 12345);
            assert_eq!(parsed.channel_labels, info.channel_labels);
            assert_eq!(parsed.id, info.id);
        }
    }

    #[test]
    fn generated_sdp_signals_whether_the_sender_takes_part_in_rtcp() {
        let mut info = session_info(IpAddr::from([239, 69, 1, 1]), RefClk::Traceable);

        info.rtcp = Some(true);
        let (text, parsed) = round_trip(&info);
        assert!(text.contains("a=rtcp:5005\r\n"), "{text}");
        assert!(!text.contains("b="), "{text}");
        assert_eq!(parsed.rtcp, Some(true));
        assert_eq!(parsed.legs.primary.rtcp_port, Some(5005));

        info.rtcp = Some(false);
        let (text, parsed) = round_trip(&info);
        assert!(text.contains("b=RS:0\r\nb=RR:0\r\n"), "{text}");
        assert!(!text.contains("a=rtcp"), "{text}");
        assert_eq!(parsed.rtcp, Some(false));
        assert_eq!(parsed.legs.primary.rtcp_port, None);

        info.rtcp = None;
        let (text, parsed) = round_trip(&info);
        assert!(!text.contains("a=rtcp") && !text.contains("b="), "{text}");
        assert_eq!(parsed.rtcp, None);
    }

    #[test]
    fn rtcp_port_and_address_are_read_from_the_rtcp_attribute() {
        let sdp = TYPICAL.replace("a=ptime:1\n", "a=ptime:1\na=rtcp:5011 IN IP4 239.69.1.2\n");
        let info = parse(&sdp).expect("valid SDP");
        assert_eq!(info.rtcp, Some(true));
        assert_eq!(info.legs.primary.rtcp_port, Some(5011));

        let config = PartialReceiverConfig::from_session_info(&info);
        assert_eq!(config.rtcp, Some(true));
        assert_eq!(config.legs.expect("legs").primary.rtcp_port, Some(5011));
    }

    #[test]
    fn rtcp_is_off_only_with_zero_bandwidth_for_rtcp_senders_and_receivers() {
        // session level bandwidth applies to all media
        let off = TYPICAL.replace("t=0 0\n", "b=RS:0\nb=RR:0\nt=0 0\n");
        let info = parse(&off).expect("valid SDP");
        assert_eq!(info.rtcp, Some(false));
        assert_eq!(
            PartialReceiverConfig::from_session_info(&info).rtcp,
            Some(false)
        );

        // receivers may still report
        let partly = TYPICAL.replace(
            "c=IN IP4 239.69.1.1/32\n",
            "c=IN IP4 239.69.1.1/32\nb=RS:0\n",
        );
        assert_eq!(parse(&partly).expect("valid SDP").rtcp, None);

        assert_eq!(parse(TYPICAL).expect("valid SDP").rtcp, None);
    }

    #[test]
    fn generated_sdp_has_ravenna_attributes() {
        let refclk = RefClk::Master {
            standard: "IEEE1588-2008".to_owned(),
            mac: "00-1D-C1-FF-FE-0F-FA-D0".to_owned(),
            domain: 3,
        };
        let info = session_info(IpAddr::from([239, 69, 1, 1]), refclk);
        let (text, parsed) = round_trip(&info);
        assert!(text.contains("a=clock-domain:PTPv2 3\r\n"), "{text}");
        assert!(text.contains("a=framecount:48\r\n"), "{text}");
        assert!(text.contains("a=sync-time:12345\r\n"), "{text}");
        assert_eq!(parsed.rtp_offset, 12345);

        // no grandmaster known yet: domain 0
        let info = session_info(IpAddr::from([239, 69, 1, 1]), RefClk::Traceable);
        let (text, _) = round_trip(&info);
        assert!(text.contains("a=clock-domain:PTPv2 0\r\n"), "{text}");
    }

    #[test]
    fn framecount_is_only_given_for_whole_frames() {
        assert_eq!(framecount(1.0, 48_000), Some(48));
        assert_eq!(framecount(0.125, 48_000), Some(6));
        assert_eq!(framecount(0.333, 48_000), None);
        assert_eq!(framecount(1.0, 44_100), None);
    }

    /// An SDP as sent by older RAVENNA devices: no ptime, mediaclk or ts-refclk, only the RAVENNA
    /// attributes.
    const RAVENNA_ONLY: &str = "v=0
o=- 1423986 1423994 IN IP4 169.254.98.63
s=AOIP44-serial-1614 : 2
c=IN IP4 239.65.125.63/32
t=0 0
a=clock-domain:PTPv2 0
m=audio 5004 RTP/AVP 98
c=IN IP4 239.65.125.63/32
a=rtpmap:98 L24/44100/8
a=sync-time:2777
a=framecount:32-64
a=recvonly
";

    #[test]
    fn ravenna_only_sdp_is_parsed() {
        let info = parse(RAVENNA_ONLY).expect("valid RAVENNA SDP");
        assert_eq!(info.sample_rate, 44_100);
        assert_eq!(info.channels, 8);
        assert_eq!(info.rtp_offset, 2777);
        assert_eq!(info.legs.primary.refclk, RefClk::Traceable);
        // the largest packet of the range
        assert!((info.packet_time.get() - 64_000.0 / 44_100.0).abs() < 1e-4);
    }

    #[test]
    fn sync_time_needs_a_clock_domain() {
        let sdp = TYPICAL.replace("a=mediaclk:direct=963214424\n", "a=sync-time:2777\n");
        assert_eq!(parse(&sdp).expect("valid").rtp_offset, 0);
        let sdp = sdp.replace("t=0 0\n", "t=0 0\na=clock-domain:PTPv2 0\n");
        assert_eq!(parse(&sdp).expect("valid").rtp_offset, 2777);
    }

    #[test]
    fn mediaclk_takes_precedence_over_sync_time() {
        let sdp =
            TYPICAL.replace("t=0 0\n", "t=0 0\na=clock-domain:PTPv2 0\n") + "a=sync-time:2777\n";
        assert_eq!(parse(&sdp).expect("valid").rtp_offset, 963214424);
    }

    #[test]
    fn clock_deviation_other_than_nominal_is_rejected() {
        assert!(parse(&(TYPICAL.to_owned() + "a=clock-deviation:1/1\n")).is_ok());
        assert!(parse(&(TYPICAL.to_owned() + "a=clock-deviation:1000/1000\n")).is_ok());
        assert!(matches!(
            parse(&(TYPICAL.to_owned() + "a=clock-deviation:1001/1000\n")),
            Err(ConfigError::InvalidSdp(_))
        ));
        assert!(matches!(
            parse(&(TYPICAL.to_owned() + "a=clock-deviation:garbage\n")),
            Err(ConfigError::InvalidSdp(_))
        ));
    }
}
