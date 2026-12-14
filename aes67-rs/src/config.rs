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

#[cfg(feature = "worterbuch")]
use crate::legs::Leg;
use crate::{formats::FramesPerSecond, legs::Legs};
use serde::{Deserialize, Serialize};
use std::{net::IpAddr, path::PathBuf, time::Duration};
#[cfg(feature = "worterbuch")]
use worterbuch_client::{Worterbuch, error::ConnectionResult, topic};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TelemetryConfig {
    pub endpoint: EndpointConfig,
    pub credentials: Option<Credentials>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum EndpointConfig {
    Grpc(String),
    Http(String),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Credentials {
    pub user: String,
    pub token: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SocketConfig {
    pub bind_address: IpAddr,
    pub port: u16,
    #[serde(default, with = "serde_millis")]
    pub keepalive_time: Option<Duration>,
    #[serde(default, with = "serde_millis")]
    pub keepalive_interval: Option<Duration>,
    pub keepalive_retries: Option<u32>,
    #[serde(default, with = "serde_millis")]
    pub user_timeout: Option<Duration>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum PtpMode {
    /// System mode is used when there is an external PTP daemon running on this machine that synchronizes the
    /// system TAI clock to a PTP master or the PTP master or that acts as a PTP master itself and uses the
    /// system TAI clock as source.
    /// This mode is useful if other applications on the same machine also need PTP time but there is no NIC that
    /// provides a PHC, which is often the case on laptops and consumer PCs.
    /// On desktop/general purpose devices it may not be desirable to synchronize the system time to a PTP master
    /// since the PTP master may use an arbitrary timescale.
    #[default]
    System,
    /// PHC mode is used when there is an external PTP daemon running in salve-only mode that synchronizes
    /// the PHC of the given network interface to a PTP master, potentially without synchronizing the system
    /// clock to the PHC.
    /// This mode is useful if other applications on the same machine also need PTP time but it is not acceptable
    /// to synchronize the system clock to the PTP master. Its downside is that it requires a NIC that provides a
    /// PHC, which is usually not the case on consumer hardware.
    Phc {
        nic: String,
        /// Management socket of the ptp4l instance synchronizing the PHC, used to monitor the PTP status
        /// (e.g. the current grandmaster). Defaults to `/run/ptp4lro-<nic>` if it exists, otherwise to
        /// ptp4l's default read-only socket.
        #[serde(default)]
        ptp4l_socket: Option<PathBuf>,
        /// The network interface of the secondary network for SMPTE ST 2022-7. Its PHC must be
        /// synchronized to the same grandmaster; the media clock fails over to it when the primary PHC
        /// cannot be used, e.g. because its link is down.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secondary_nic: Option<String>,
        /// Management socket of the ptp4l instance synchronizing the secondary PHC, see `ptp4l_socket`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        secondary_ptp4l_socket: Option<PathBuf>,
    },
    #[cfg(feature = "statime")]
    /// Internal mode is used when there is no external PTP daemon running. The application will start its own
    /// internal slave-only PTP client to provide a clock that is synchronized to a PTP master.
    /// This mode is useful if it is not acceptable to synchronize the system clock to the PTP master and none
    /// of the machine's NICs provides a PHC or if running an external PTP daemon is not desired. Its downside
    /// is that it requires exclusive access to the default PTP port, so no other applications on the same machine
    /// can use PTP at the same time.
    Internal { nic: String },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioConfig {
    /// The network interfaces used for audio. A secondary interface is needed for redundant
    /// (SMPTE ST 2022-7) streams.
    pub nic: Legs<String>,
    #[serde(default = "default_sample_rate")]
    pub sample_rate: FramesPerSecond,
    /// The class sent RTP packets are marked with, so switches can prioritize them.
    #[serde(default)]
    pub dscp: Dscp,
}

/// A Differentiated Services Code Point (RFC 2474): the class of service an IP packet is marked with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Dscp(u8);

impl Dscp {
    /// Assured forwarding class 4, low drop probability: the class AES67 recommends for media packets.
    pub const AF41: Dscp = Dscp(34);
    /// Expedited forwarding: the class AES67 recommends for PTP event messages.
    pub const EF: Dscp = Dscp(46);

    /// The code point with the given value, which must fit into six bits.
    pub const fn new(value: u8) -> Option<Dscp> {
        if value < 64 { Some(Dscp(value)) } else { None }
    }

    pub const fn value(self) -> u8 {
        self.0
    }

    /// The value of the IPv4 type of service or IPv6 traffic class field: the code point followed by the
    /// two ECN bits, which are left at zero.
    pub const fn traffic_class(self) -> u32 {
        (self.0 as u32) << 2
    }
}

impl Default for Dscp {
    fn default() -> Self {
        Dscp::AF41
    }
}

impl TryFrom<u8> for Dscp {
    type Error = String;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Dscp::new(value).ok_or_else(|| format!("DSCP {value} is out of range (0–63)"))
    }
}

impl From<Dscp> for u8 {
    fn from(dscp: Dscp) -> Self {
        dscp.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(Default)]
pub struct Config {
    #[serde(default)]
    pub ptp: Option<PtpMode>,
    pub audio: AudioConfig,
}

fn default_sample_rate() -> FramesPerSecond {
    48_000
}

impl Config {
    /// Loads the configuration from worterbuch.
    #[cfg(feature = "worterbuch")]
    pub async fn load(app_id: &str, wb: &Worterbuch) -> ConnectionResult<Self> {
        let ptp = wb.get::<PtpMode>(topic!(app_id, "config", "ptp")).await?;

        let audio_nic = wb
            .get::<String>(topic!(app_id, "config", "audio", "nic", Leg::Primary))
            .await?
            .unwrap_or_else(|| "eth0".to_string());
        let secondary_audio_nic = wb
            .get::<String>(topic!(app_id, "config", "audio", "nic", Leg::Secondary))
            .await?
            .filter(|it| !it.trim().is_empty());

        let audio_sample_rate = wb
            .get::<FramesPerSecond>(topic!(app_id, "config", "audio", "sampleRate"))
            .await?
            .unwrap_or(default_sample_rate());

        let dscp = wb
            .get::<Dscp>(topic!(app_id, "config", "audio", "dscp"))
            .await?
            .unwrap_or_default();

        Ok(Config {
            ptp,
            audio: AudioConfig {
                nic: Legs {
                    primary: audio_nic,
                    secondary: secondary_audio_nic,
                },
                sample_rate: audio_sample_rate,
                dscp,
            },
        })
    }
}

pub fn adjust_labels_for_channel_count(channels: usize, channel_labels: &mut Vec<String>) {
    channel_labels.retain(|it| !it.trim().is_empty());

    let len = channel_labels.len();

    if len == channels {
        return;
    }

    if len < channels {
        channel_labels.extend(((len + 1)..=channels).map(|ch| ch.to_string()));
    }

    if len > channels {
        channel_labels.truncate(channels);
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn dscp_is_shifted_past_the_ecn_bits() {
        assert_eq!(Dscp::AF41.traffic_class(), 0x88);
        assert_eq!(Dscp::EF.traffic_class(), 0xb8);
    }

    #[test]
    fn dscp_must_fit_into_six_bits() {
        assert_eq!(serde_json::from_str::<Dscp>("63").expect("valid"), Dscp(63));
        assert!(serde_json::from_str::<Dscp>("64").is_err());
        assert_eq!(
            serde_json::to_string(&Dscp::AF41).expect("serialized"),
            "34"
        );
    }

    #[test]
    fn audio_config_defaults_to_af41() {
        let config: AudioConfig =
            serde_json::from_str(r#"{"nic":{"primary":"eth0"}}"#).expect("valid config");
        assert_eq!(config.dscp, Dscp::AF41);
    }

    #[test]
    fn phc_mode_with_secondary_nic_is_parsed() {
        let mode: PtpMode = serde_json::from_str(
            r#"{"phc":{"nic":"enp6s0f0np0","ptp4lSocket":"/run/p","secondaryNic":"enp6s0f1np1","secondaryPtp4lSocket":"/run/s"}}"#,
        )
        .expect("valid PTP mode");
        let PtpMode::Phc {
            nic,
            ptp4l_socket,
            secondary_nic,
            secondary_ptp4l_socket,
        } = mode
        else {
            panic!("not PHC mode: {mode:?}");
        };
        assert_eq!(nic, "enp6s0f0np0");
        assert_eq!(ptp4l_socket, Some(PathBuf::from("/run/p")));
        assert_eq!(secondary_nic.as_deref(), Some("enp6s0f1np1"));
        assert_eq!(secondary_ptp4l_socket, Some(PathBuf::from("/run/s")));
    }

    #[test]
    fn phc_mode_without_secondary_nic_is_parsed() {
        let mode: PtpMode =
            serde_json::from_str(r#"{"phc":{"nic":"eth0"}}"#).expect("valid PTP mode");
        assert!(matches!(
            mode,
            PtpMode::Phc {
                secondary_nic: None,
                ..
            }
        ));
    }
}
