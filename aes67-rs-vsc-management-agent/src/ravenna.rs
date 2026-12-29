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

//! The virtual sound card as a RAVENNA node: its senders are served via RTSP and advertised via mDNS
//! together with the node, and sessions of other RAVENNA nodes are discovered (see
//! [`aes67_rs_discovery::ravenna`]). This module derives the node's configuration from the one in
//! worterbuch and hands it to discovery whenever it changes.
//!
//! Configuration, set on the web UI's Config page:
//! - `config/ravenna/enabled`: whether the node takes part in RAVENNA, on by default
//! - `config/ravenna/nodeName`: its user defined name; the NMOS label or the host name by default
//! - `config/ravenna/rtspPort`: the port of its RTSP server, [`DEFAULT_RTSP_PORT`] by default

use crate::nmos::{MANUFACTURER, PRODUCT, hostname};
use aes67_rs::legs::{Leg, Legs};
use aes67_rs_discovery::{DiscoveryApi, ravenna::RavennaConfig};
use std::time::Duration;
use tokio::select;
use tosub::Subsystem;
use tracing::warn;
use worterbuch_client::{Worterbuch, topic};

/// The port of the RTSP server unless configured otherwise. It is advertised via mDNS, so any port
/// works; this one needs no privileges.
pub const DEFAULT_RTSP_PORT: u16 = 9090;

/// Changes arriving within this time are taken over together.
const DEBOUNCE: Duration = Duration::from_millis(100);

pub(crate) fn start(
    subsys: &Subsystem,
    app_id: String,
    wb: Worterbuch,
    discovery: DiscoveryApi,
    http_port: u16,
) {
    subsys.spawn("ravenna", move |s: Subsystem| async move {
        run(s, app_id, wb, discovery, http_port).await
    });
}

async fn run(
    subsys: Subsystem,
    app_id: String,
    wb: Worterbuch,
    discovery: DiscoveryApi,
    http_port: u16,
) {
    wb.set_async(topic!(app_id, "ravenna", "supported"), true)
        .await
        .ok();
    let (mut config_changes, subscription) = match wb
        .psubscribe_generic(
            topic!(app_id, "config", "#"),
            false,
            true,
            false,
            Some(DEBOUNCE),
        )
        .await
    {
        Ok(it) => it,
        Err(e) => {
            warn!("Could not follow configuration changes, RAVENNA is not available: {e}");
            return;
        }
    };

    loop {
        let config = configuration(&wb, &app_id, http_port).await;
        discovery.configure_ravenna(config).await;

        select! {
            event = config_changes.recv() => if event.is_none() { break },
            _ = subsys.shutdown_requested() => break,
        }
        // take over changes that belong together
        tokio::time::sleep(DEBOUNCE).await;
        while config_changes.try_recv().is_ok() {}
    }

    // an event for a dropped subscription would end the connection, which others share
    wb.unsubscribe_async(subscription).await.ok();
}

/// How the node takes part in RAVENNA, `None` if it does not (disabled, or no audio interface).
async fn configuration(wb: &Worterbuch, app_id: &str, http_port: u16) -> Option<RavennaConfig> {
    let enabled = wb
        .get::<bool>(topic!(app_id, "config", "ravenna", "enabled"))
        .await
        .ok()
        .flatten()
        .unwrap_or(true);
    if !enabled {
        return None;
    }

    let primary = string(wb, topic!(app_id, "config", "audio", "nic", Leg::Primary)).await?;
    let secondary = string(wb, topic!(app_id, "config", "audio", "nic", Leg::Secondary)).await;
    let nics = Legs { primary, secondary };

    let hostname = hostname();
    let node_name = match string(wb, topic!(app_id, "config", "ravenna", "nodeName")).await {
        Some(name) => name,
        None => string(wb, topic!(app_id, "config", "nmos", "label"))
            .await
            .unwrap_or_else(|| hostname.clone()),
    };
    let rtsp_port = wb
        .get::<u16>(topic!(app_id, "config", "ravenna", "rtspPort"))
        .await
        .ok()
        .flatten()
        .unwrap_or(DEFAULT_RTSP_PORT);

    Some(RavennaConfig {
        nics,
        vendor_node_id: vendor_node_id(&hostname, machine_id().as_deref()),
        node_name,
        mdns_host: format!("{hostname}-ravenna.local."),
        http_port,
        rtsp_port,
    })
}

async fn string(wb: &Worterbuch, key: String) -> Option<String> {
    wb.get::<String>(key)
        .await
        .ok()
        .flatten()
        .map(|it| it.trim().to_owned())
        .filter(|it| !it.is_empty())
}

/// The machine's unique ID (systemd), if it has one.
fn machine_id() -> Option<String> {
    std::fs::read_to_string("/etc/machine-id")
        .ok()
        .map(|it| it.trim().to_owned())
        .filter(|it| !it.is_empty())
}

/// A name unique to this machine, as RAVENNA wants one combined from vendor, product and serial number
/// (section 3.5.1). It is an mDNS instance name, which can't be longer than 63 bytes, so long host names
/// are cut off.
fn vendor_node_id(hostname: &str, machine_id: Option<&str>) -> String {
    match machine_id {
        Some(id) => format!(
            "{MANUFACTURER} {PRODUCT} {hostname:.36} {}",
            &id[..id.len().min(8)]
        ),
        None => format!("{MANUFACTURER} {PRODUCT} {hostname:.36}"),
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn vendor_node_id_names_product_host_and_machine() {
        assert_eq!(
            vendor_node_id("studio", Some("0123456789abcdef")),
            "bbmsoft AES67-VSC studio 01234567"
        );
        assert_eq!(
            vendor_node_id("studio", Some("0123")),
            "bbmsoft AES67-VSC studio 0123"
        );
        assert_eq!(vendor_node_id("studio", None), "bbmsoft AES67-VSC studio");
    }

    #[test]
    fn vendor_node_id_fits_into_a_dns_label() {
        let id = vendor_node_id(&"h".repeat(63), Some("0123456789abcdef"));
        assert_eq!(id.len(), 63);
        assert!(id.ends_with(" 01234567"));
    }
}
