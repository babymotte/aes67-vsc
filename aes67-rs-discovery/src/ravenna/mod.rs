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

//! RAVENNA connection management and discovery (RAVENNA Operating Principles, sections 3.4 and 3.5):
//!
//! - the announced sessions are served by an RTSP server, as `/by-name/<session name>` and
//!   `/by-id/<session id>`
//! - the node advertises its RTSP and HTTP services via mDNS under its vendor node ID and its user
//!   defined name, the former with the `_ravenna` subtype
//! - each announced session is advertised as `<session name>._rtsp._tcp` with the `_ravenna_session`
//!   subtype
//! - sessions advertised by other nodes are followed via RTSP and stored next to the ones discovered
//!   with SAP
//!
//! mDNS runs in-process, possibly next to the system's responder (e.g. Avahi). To stay out of its way,
//! it announces a host name of its own and only runs on the audio network interfaces.

mod browse;
mod mdns;

use crate::{
    error::{DiscoveryError, DiscoveryResult},
    rtsp::{self, server::Sessions},
};
use aes67_rs::{legs::Legs, receiver::config::SessionInfo};
use mdns::Mdns;
use std::{collections::HashMap, sync::Arc};
use tokio::sync::watch;
use tosub::Subsystem;
use tracing::{info, warn};
use worterbuch_client::{Value, Worterbuch, topic};

/// The service type the sessions of RAVENNA nodes are advertised with.
const SESSION_SERVICE_TYPE: &str = "_ravenna_session._sub._rtsp._tcp.local.";

/// How the node takes part in RAVENNA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RavennaConfig {
    /// The audio network interfaces; mDNS runs on these.
    pub nics: Legs<String>,
    /// The name of the node that is unique to the device, e.g. `<vendor> <product> <serial number>`.
    pub vendor_node_id: String,
    /// The node's name as the user set it.
    pub node_name: String,
    /// The host name mDNS announces, e.g. `<hostname>-ravenna.local.`.
    pub mdns_host: String,
    /// The port of the node's web interface.
    pub http_port: u16,
    /// The port the RTSP server listens on.
    pub rtsp_port: u16,
}

/// RAVENNA while it runs.
pub(crate) struct Ravenna {
    pub(crate) config: RavennaConfig,
    app_id: String,
    wb: Worterbuch,
    sessions: watch::Sender<Arc<Sessions>>,
    /// The port the RTSP server listens on
    port: u16,
    /// The RTSP URLs published for each session
    urls: HashMap<u64, Vec<String>>,
    server: Option<Subsystem>,
    /// `None` if the mDNS responder could not be started; the RTSP server still works then.
    mdns: Option<Mdns>,
}

impl Ravenna {
    /// Start the RTSP server and advertise the node and the given sessions.
    pub(crate) async fn start(
        subsys: &Subsystem,
        app_id: String,
        wb: Worterbuch,
        config: RavennaConfig,
        sessions: &HashMap<u64, SessionInfo>,
    ) -> DiscoveryResult<Self> {
        let (sessions_tx, sessions_rx) = watch::channel(Arc::new(sessions.clone()));
        let (server, port) = rtsp::server::start(subsys, config.rtsp_port, sessions_rx)
            .await
            .map_err(|e| {
                DiscoveryError::RavennaError(format!(
                    "could not start the RTSP server on port {}: {e}",
                    config.rtsp_port
                ))
            })?;

        let mdns = match Mdns::start(subsys, app_id.clone(), wb.clone(), &config, port) {
            Ok(mut mdns) => {
                for info in sessions.values() {
                    mdns.advertise_session(info);
                }
                Some(mdns)
            }
            Err(e) => {
                warn!("Could not start mDNS for RAVENNA, the node is not advertised: {e}");
                None
            }
        };

        info!(
            "RAVENNA node '{}' ({}) started, RTSP on port {port}.",
            config.node_name, config.vendor_node_id
        );
        publish_status(&wb, &app_id, Some((&config, port)), None).await;

        let mut ravenna = Ravenna {
            config,
            app_id,
            wb,
            sessions: sessions_tx,
            port,
            urls: HashMap::new(),
            server,
            mdns,
        };
        ravenna.publish_urls(sessions).await;
        Ok(ravenna)
    }

    /// Serve and advertise these sessions from now on.
    pub(crate) async fn set_sessions(&mut self, sessions: &HashMap<u64, SessionInfo>) {
        self.sessions.send_replace(Arc::new(sessions.clone()));
        if let Some(mdns) = &mut self.mdns {
            mdns.set_sessions(sessions);
        }
        self.publish_urls(sessions).await;
    }

    /// Show the web UI the RTSP URLs each session is offered at.
    async fn publish_urls(&mut self, sessions: &HashMap<u64, SessionInfo>) {
        let gone: Vec<u64> = self
            .urls
            .keys()
            .filter(|id| !sessions.contains_key(id))
            .copied()
            .collect();
        for id in gone {
            self.urls.remove(&id);
            self.wb
                .pdelete_async(topic!(self.app_id, "ravenna", "sessions", id, "#"), true)
                .await
                .ok();
        }
        for (id, info) in sessions {
            let urls = session_urls(info, self.port);
            if self.urls.get(id) == Some(&urls) {
                continue;
            }
            self.wb
                .set_async(
                    topic!(self.app_id, "ravenna", "sessions", id, "urls"),
                    &urls,
                )
                .await
                .ok();
            self.urls.insert(*id, urls);
        }
    }

    /// Withdraw all advertisements, stop the RTSP server and forget the discovered sessions.
    pub(crate) async fn stop(self) {
        let Ravenna {
            config,
            app_id,
            wb,
            server,
            mdns,
            ..
        } = self;
        if let Some(mdns) = mdns {
            mdns.stop().await;
        }
        if let Some(server) = server {
            server.request_local_shutdown();
            server.join().await.ok();
        }
        wb.pdelete::<Value>(topic!(app_id, "discovery", "ravenna", "#"), true)
            .await
            .ok();
        wb.pdelete::<Value>(topic!(app_id, "ravenna", "sessions", "#"), true)
            .await
            .ok();
        publish_status(&wb, &app_id, None, None).await;
        info!("RAVENNA node '{}' stopped.", config.node_name);
    }
}

/// Show the web UI how the node takes part in RAVENNA.
pub(crate) async fn publish_status(
    wb: &Worterbuch,
    app_id: &str,
    running: Option<(&RavennaConfig, u16)>,
    error: Option<String>,
) {
    let (vendor_node_id, node_name, rtsp_port) = match running {
        Some((config, port)) => (
            Some(config.vendor_node_id.clone()),
            Some(config.node_name.clone()),
            Some(port),
        ),
        None => (None, None, None),
    };
    wb.set_async(topic!(app_id, "ravenna", "running"), running.is_some())
        .await
        .ok();
    wb.set_async(topic!(app_id, "ravenna", "vendorNodeId"), vendor_node_id)
        .await
        .ok();
    wb.set_async(topic!(app_id, "ravenna", "nodeName"), node_name)
        .await
        .ok();
    wb.set_async(topic!(app_id, "ravenna", "rtspPort"), rtsp_port)
        .await
        .ok();
    wb.set_async(topic!(app_id, "ravenna", "error"), error)
        .await
        .ok();
    if running.is_none() {
        wb.set_async(topic!(app_id, "ravenna", "conflicts"), Vec::<String>::new())
            .await
            .ok();
    }
}

/// The RTSP URLs a session is offered at: by name, at the sender's address on each of its legs.
fn session_urls(info: &SessionInfo, port: u16) -> Vec<String> {
    let path = rtsp::by_name_path(&info.session_name());
    let mut urls: Vec<String> = vec![];
    for (_, leg) in info.legs.iter() {
        let url = rtsp::RtspUrl::new(leg.origin_ip.to_string(), port, path.clone()).to_string();
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

/// A name as one level of a worterbuch key: without the separator and wildcards.
pub(crate) fn key_segment(name: &str) -> String {
    name.replace(['/', '?', '#', '*'], "_")
}

#[cfg(test)]
mod test {
    use super::*;
    use aes67_rs::{
        formats::{SampleFormat, Session},
        receiver::config::{RefClk, SessionLeg},
    };
    use std::net::IpAddr;

    fn leg(origin: [u8; 4]) -> SessionLeg {
        SessionLeg {
            destination_ip: IpAddr::from([239, 69, 1, 1]),
            destination_port: 5004,
            origin_ip: IpAddr::from(origin),
            refclk: RefClk::Traceable,
            rtcp_port: None,
        }
    }

    #[test]
    fn sessions_are_offered_by_name_on_each_leg() {
        let info = SessionInfo {
            id: Session { id: 42, version: 1 },
            name: "Stage left".to_owned(),
            legs: Legs::redundant(leg([10, 47, 1, 121]), leg([10, 47, 2, 115])),
            channels: 2,
            sample_format: SampleFormat::L24,
            sample_rate: 48_000,
            packet_time: "1".parse().expect("valid packet time"),
            channel_labels: vec![],
            rtp_offset: 0,
            payload_type: 98,
            rtcp: None,
            multicast_ttl: aes67_rs::socket::DEFAULT_MULTICAST_TTL,
        };
        assert_eq!(
            session_urls(&info, 9090),
            [
                "rtsp://10.47.1.121:9090/by-name/Stage%20left",
                "rtsp://10.47.2.115:9090/by-name/Stage%20left"
            ]
        );
    }

    #[test]
    fn names_are_usable_as_key_segments() {
        assert_eq!(key_segment("Combo In 1/2"), "Combo In 1_2");
    }
}
