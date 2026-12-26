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

//! Reading and writing the configuration of senders and receivers in worterbuch.

use aes67_rs::{
    config::adjust_labels_for_channel_count,
    error::{VscApiError, VscApiResult},
    formats::{AudioFormat, FrameFormat, Seconds, SessionId},
    legs::{Leg, Legs},
    receiver::config::{PartialReceiverConfig, ReceiverConfig, ReceiverLeg},
    sender::config::{PartialSenderConfig, SenderConfig, SenderLeg},
    socket::DEFAULT_MULTICAST_TTL,
};
use serde::de::DeserializeOwned;
use std::net::SocketAddr;
use worterbuch_client::{Key, Worterbuch, topic};

/// The configuration of the streams of the application `app_id`.
#[derive(Clone, Copy)]
pub(crate) struct ConfigStore<'a> {
    wb: &'a Worterbuch,
    app_id: &'a str,
}

impl<'a> ConfigStore<'a> {
    pub(crate) fn new(wb: &'a Worterbuch, app_id: &'a str) -> Self {
        Self { wb, app_id }
    }

    pub(crate) async fn publish_sender_config(
        &self,
        id: SessionId,
        config: &PartialSenderConfig,
    ) -> VscApiResult<()> {
        self.wb
            .set_async(topic!(self.app_id, "config", "tx", id, "autostart"), false)
            .await?;

        if let Some(label) = &config.label {
            self.wb
                .set_async(topic!(self.app_id, "config", "tx", id, "name"), label)
                .await?;
        }

        if let Some(audio_format) = &config.audio_format {
            self.wb
                .set_async(
                    topic!(self.app_id, "config", "tx", id, "channels"),
                    audio_format.frame_format.channels,
                )
                .await?;
            self.wb
                .set_async(
                    topic!(self.app_id, "config", "tx", id, "sampleFormat"),
                    audio_format.frame_format.sample_format,
                )
                .await?;
        }
        if let Some(legs) = &config.legs {
            for (leg, SenderLeg { target }) in legs.iter() {
                // IP was already set while finding a free multicast address
                self.wb
                    .set_async(
                        topic!(self.app_id, "config", "tx", id, "destination", leg, "port"),
                        target.port(),
                    )
                    .await?;
            }
        }
        if let Some(packet_time) = &config.packet_time {
            self.wb
                .set_async(
                    topic!(self.app_id, "config", "tx", id, "packetTime"),
                    packet_time,
                )
                .await?;
        }
        if let Some(payload_type) = &config.payload_type {
            self.wb
                .set_async(
                    topic!(self.app_id, "config", "tx", id, "payloadType"),
                    payload_type,
                )
                .await?;
        }
        self.wb
            .set_async(
                topic!(self.app_id, "config", "tx", id, "channelLabels"),
                &config.channel_labels,
            )
            .await?;
        self.wb
            .set_async(
                topic!(self.app_id, "config", "tx", id, "session", "version"),
                &config.version,
            )
            .await?;
        if let Some(rtcp) = config.rtcp {
            self.wb
                .set_async(topic!(self.app_id, "config", "tx", id, "rtcp"), rtcp)
                .await?;
        }
        if let Some(multicast_ttl) = config.multicast_ttl {
            self.wb
                .set_async(
                    topic!(self.app_id, "config", "tx", id, "multicastTtl"),
                    multicast_ttl,
                )
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn fetch_sender_config(&self, id: SessionId) -> VscApiResult<SenderConfig> {
        let label = self
            .config_param(
                topic!(self.app_id, "config", "tx", id, "name"),
                "sender name not configured",
            )
            .await
            .unwrap_or_else(|_| id.to_string());

        let channels = self
            .config_param(
                topic!(self.app_id, "config", "tx", id, "channels"),
                "sender channels not configured",
            )
            .await?;

        let mut channel_labels = self
            .wb
            .get(topic!(self.app_id, "config", "tx", id, "channelLabels"))
            .await?
            .unwrap_or_else(|| Vec::with_capacity(channels));
        adjust_labels_for_channel_count(channels, &mut channel_labels);

        let sample_rate = self
            .config_param(
                topic!(self.app_id, "config", "audio", "sampleRate"),
                "audio sample rate not configured",
            )
            .await?;
        let sample_format = self
            .config_param(
                topic!(self.app_id, "config", "tx", id, "sampleFormat"),
                "sender sample format not configured",
            )
            .await?;

        let frame_format = FrameFormat {
            channels,
            sample_format,
        };
        let audio_format = AudioFormat {
            sample_rate,
            frame_format,
        };
        let legs = Legs {
            primary: self.fetch_sender_leg(id, Leg::Primary).await?.ok_or(
                VscApiError::SenderConfigIncomplete("sender destination not configured"),
            )?,
            secondary: self.fetch_sender_leg(id, Leg::Secondary).await?,
        };
        let payload_type = self
            .config_param(
                topic!(self.app_id, "config", "tx", id, "payloadType"),
                "sender payload type not configured",
            )
            .await?;
        let packet_time = self
            .config_param(
                topic!(self.app_id, "config", "tx", id, "packetTime"),
                "sender packet time not configured",
            )
            .await?;

        let rtcp = self
            .wb
            .get(topic!(self.app_id, "config", "tx", id, "rtcp"))
            .await?
            .unwrap_or(false);
        let multicast_ttl = self
            .wb
            .get(topic!(self.app_id, "config", "tx", id, "multicastTtl"))
            .await?
            .unwrap_or(DEFAULT_MULTICAST_TTL);

        Ok(SenderConfig {
            id,
            label,
            audio_format,
            legs,
            payload_type,
            channel_labels,
            packet_time,
            rtcp,
            multicast_ttl,
        })
    }

    pub(crate) async fn publish_receiver_config(
        &self,
        id: SessionId,
        config: &PartialReceiverConfig,
    ) -> VscApiResult<()> {
        self.wb
            .set_async(topic!(self.app_id, "config", "rx", id, "autostart"), false)
            .await?;

        if let Some(label) = &config.label {
            self.wb
                .set_async(topic!(self.app_id, "config", "rx", id, "name"), label)
                .await?;
        }

        if let Some(audio_format) = &config.audio_format {
            self.wb
                .set_async(
                    topic!(self.app_id, "config", "rx", id, "sampleRate"),
                    audio_format.sample_rate,
                )
                .await?;
            self.wb
                .set_async(
                    topic!(self.app_id, "config", "rx", id, "channels"),
                    audio_format.frame_format.channels,
                )
                .await?;
            self.wb
                .set_async(
                    topic!(self.app_id, "config", "rx", id, "sampleFormat"),
                    audio_format.frame_format.sample_format,
                )
                .await?;
        }
        if let Some(legs) = &config.legs {
            for (
                leg,
                ReceiverLeg {
                    source,
                    origin_ip,
                    rtcp_port,
                },
            ) in legs.iter()
            {
                self.wb
                    .set_async(
                        topic!(self.app_id, "config", "rx", id, "source", leg, "ip"),
                        source.ip().to_string(),
                    )
                    .await?;
                self.wb
                    .set_async(
                        topic!(self.app_id, "config", "rx", id, "source", leg, "port"),
                        source.port(),
                    )
                    .await?;
                self.wb
                    .set_async(
                        topic!(self.app_id, "config", "rx", id, "source", leg, "origin"),
                        origin_ip.to_string(),
                    )
                    .await?;
                let rtcp_port_key =
                    topic!(self.app_id, "config", "rx", id, "source", leg, "rtcpPort");
                match rtcp_port {
                    Some(port) => self.wb.set_async(rtcp_port_key, port).await?,
                    None => self.wb.delete_async(rtcp_port_key).await?,
                };
            }
        }
        if let Some(link_offset) = &config.link_offset {
            self.wb
                .set_async(
                    topic!(self.app_id, "config", "rx", id, "linkOffset"),
                    link_offset,
                )
                .await?;
        }
        if let Some(rtp_offset) = &config.rtp_offset {
            self.wb
                .set_async(
                    topic!(self.app_id, "config", "rx", id, "rtpOffset"),
                    rtp_offset,
                )
                .await?;
        }
        self.wb
            .set_async(
                topic!(self.app_id, "config", "rx", id, "channelLabels"),
                &config.channel_labels,
            )
            .await?;
        if let Some(rtcp) = config.rtcp {
            self.wb
                .set_async(topic!(self.app_id, "config", "rx", id, "rtcp"), rtcp)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn fetch_receiver_config(
        &self,
        id: SessionId,
    ) -> VscApiResult<ReceiverConfig> {
        let label = self
            .config_param(
                topic!(self.app_id, "config", "rx", id, "name"),
                "receiver name not configured",
            )
            .await
            .unwrap_or_else(|_| id.to_string());

        let channels = self
            .config_param(
                topic!(self.app_id, "config", "rx", id, "channels"),
                "receiver channels not configured",
            )
            .await?;
        // receivers configured by hand have no sample rate of their own and run at the VSC's
        let sample_rate = match self
            .wb
            .get(topic!(self.app_id, "config", "rx", id, "sampleRate"))
            .await?
        {
            Some(sample_rate) => sample_rate,
            None => {
                self.config_param(
                    topic!(self.app_id, "config", "audio", "sampleRate"),
                    "audio sample rate not configured",
                )
                .await?
            }
        };
        let sample_format = self
            .config_param(
                topic!(self.app_id, "config", "rx", id, "sampleFormat"),
                "receiver sample format not configured",
            )
            .await?;

        let frame_format = FrameFormat {
            channels,
            sample_format,
        };
        let audio_format = AudioFormat {
            sample_rate,
            frame_format,
        };
        let channel_labels = self
            .config_param(
                topic!(self.app_id, "config", "rx", id, "channelLabels"),
                "receiver channel labels not configured",
            )
            .await?;

        let delay_calculation_interval = self
            .wb
            .get::<Seconds>(topic!(self.app_id, "config", "delayCalculationInterval"))
            .await?;

        let link_offset = self
            .config_param(
                topic!(self.app_id, "config", "rx", id, "linkOffset"),
                "receiver link offset not configured",
            )
            .await?;

        let rtp_offset = self
            .config_param(
                topic!(self.app_id, "config", "rx", id, "rtpOffset"),
                "receiver rtp offset not configured",
            )
            .await?;

        let rtcp = self
            .wb
            .get(topic!(self.app_id, "config", "rx", id, "rtcp"))
            .await?
            .unwrap_or(false);

        let receive_buffer_size = self
            .wb
            .get(topic!(self.app_id, "config", "rx", id, "receiveBufferSize"))
            .await?
            .unwrap_or(aes67_rs::socket::DEFAULT_RECEIVE_BUFFER_SIZE);

        let config = ReceiverConfig {
            id,
            audio_format,
            channel_labels,
            delay_calculation_interval,
            label,
            link_offset,
            rtp_offset,
            rtcp,
            receive_buffer_size,
            legs: Legs {
                primary: self.fetch_receiver_leg(id, Leg::Primary).await?.ok_or(
                    VscApiError::ReceiverConfigIncomplete("receiver source not configured"),
                )?,
                secondary: self.fetch_receiver_leg(id, Leg::Secondary).await?,
            },
        };
        Ok(config)
    }

    /// One leg of a sender, `None` if no destination IP is configured for it.
    pub(crate) async fn fetch_sender_leg(
        &self,
        id: SessionId,
        leg: Leg,
    ) -> VscApiResult<Option<SenderLeg>> {
        let Some(ip) = self
            .wb
            .get::<String>(topic!(
                self.app_id,
                "config",
                "tx",
                id,
                "destination",
                leg,
                "ip"
            ))
            .await?
            .filter(|it| !it.trim().is_empty())
        else {
            return Ok(None);
        };
        let port = self
            .config_param(
                topic!(self.app_id, "config", "tx", id, "destination", leg, "port"),
                "sender destination port not configured",
            )
            .await?;
        Ok(Some(SenderLeg {
            target: SocketAddr::new(ip.parse()?, port),
        }))
    }

    /// One leg of a receiver, `None` if no source IP is configured for it.
    pub(crate) async fn fetch_receiver_leg(
        &self,
        id: SessionId,
        leg: Leg,
    ) -> VscApiResult<Option<ReceiverLeg>> {
        let Some(ip) = self
            .wb
            .get::<String>(topic!(self.app_id, "config", "rx", id, "source", leg, "ip"))
            .await?
            .filter(|it| !it.trim().is_empty())
        else {
            return Ok(None);
        };
        let port = self
            .config_param(
                topic!(self.app_id, "config", "rx", id, "source", leg, "port"),
                "receiver source port not configured",
            )
            .await?;
        let origin_ip = self
            .config_param::<String>(
                topic!(self.app_id, "config", "rx", id, "source", leg, "origin"),
                "receiver origin IP not configured",
            )
            .await?
            .parse()?;
        let rtcp_port = self
            .wb
            .get(topic!(
                self.app_id,
                "config",
                "rx",
                id,
                "source",
                leg,
                "rtcpPort"
            ))
            .await?;
        Ok(Some(ReceiverLeg {
            source: SocketAddr::new(ip.parse()?, port),
            origin_ip,
            rtcp_port,
        }))
    }

    pub(crate) async fn config_param<T: DeserializeOwned>(
        &self,
        key: Key,
        msg: &'static str,
    ) -> VscApiResult<T> {
        let value = self
            .wb
            .get(key)
            .await?
            .ok_or(VscApiError::SenderConfigIncomplete(msg))?;
        Ok(value)
    }
}
