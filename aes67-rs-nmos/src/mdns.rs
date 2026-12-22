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

//! Advertises the node as `_nmos-node._tcp` over mDNS (peer-to-peer discovery, IS-04 without a
//! registry). The advertisement is withdrawn while the node is registered with a registry.
//!
//! The responder runs in-process, possibly next to the system's (e.g. Avahi). To stay out of its way, it
//! announces a host name of its own (`<hostname>-nmos.local.`) and only runs on the interfaces the node
//! is advertised on.

use crate::{
    core::Core,
    model::{Kind, NODE_API_VERSION},
    registration::RegistrationStatus,
};
use mdns_sd::{IfKind, ServiceDaemon, ServiceInfo};
use std::{collections::HashMap, net::IpAddr, sync::Arc, time::Duration};
use tokio::{select, sync::watch};
use tosub::Subsystem;
use tracing::{info, warn};

const SERVICE_TYPE: &str = "_nmos-node._tcp.local.";

/// What is advertised.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    instance: String,
    host: String,
    port: u16,
    addresses: Vec<IpAddr>,
    interfaces: Vec<String>,
    txt: Vec<(String, String)>,
}

fn target(core: &Core, registered: bool) -> Option<Target> {
    if registered {
        return None;
    }
    let published = core.published();
    let description = published.description.as_ref()?;
    if description.api_addresses.is_empty() {
        return None;
    }
    let mut txt = vec![
        ("api_proto".to_owned(), "http".to_owned()),
        ("api_ver".to_owned(), NODE_API_VERSION.to_owned()),
        ("api_auth".to_owned(), "false".to_owned()),
    ];
    for kind in Kind::ALL {
        txt.push((
            kind.txt_key().to_owned(),
            published.registry.counter(kind).to_string(),
        ));
    }
    Some(Target {
        instance: description.label.clone(),
        host: format!("{}-nmos.local.", description.hostname),
        port: description.http_port,
        addresses: description.api_addresses.clone(),
        interfaces: description.api_interfaces.clone(),
        txt,
    })
}

struct Advertiser {
    daemon: ServiceDaemon,
    interfaces: Vec<String>,
    fullname: Option<String>,
}

impl Advertiser {
    fn start(interfaces: &[String]) -> mdns_sd::Result<Self> {
        let daemon = ServiceDaemon::new()?;
        if !interfaces.is_empty() {
            daemon.disable_interface(IfKind::All)?;
            daemon.enable_interface(
                interfaces
                    .iter()
                    .map(|name| IfKind::Name(name.clone()))
                    .collect::<Vec<_>>(),
            )?;
        }
        Ok(Self {
            daemon,
            interfaces: interfaces.to_vec(),
            fullname: None,
        })
    }

    /// Announce `target`, replacing what was announced before.
    fn register(&mut self, target: &Target) -> mdns_sd::Result<()> {
        let properties: HashMap<String, String> = target.txt.iter().cloned().collect();
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            &target.instance,
            &target.host,
            &target.addresses[..],
            target.port,
            properties,
        )?;
        let fullname = info.get_fullname().to_owned();
        if let Some(previous) = self.fullname.take()
            && previous != fullname
        {
            self.daemon.unregister(&previous).ok();
        }
        self.daemon.register(info)?;
        self.fullname = Some(fullname);
        Ok(())
    }

    /// Withdraw the announcement and stop the responder.
    async fn stop(self) {
        let Self {
            daemon, fullname, ..
        } = self;
        tokio::task::spawn_blocking(move || {
            if let Some(fullname) = fullname
                && let Ok(status) = daemon.unregister(&fullname)
            {
                // the goodbye packets go out before the daemon stops
                status.recv_timeout(Duration::from_secs(1)).ok();
            }
            daemon.shutdown().ok();
        })
        .await
        .ok();
    }
}

pub(crate) async fn run(
    subsys: Subsystem,
    core: Arc<Core>,
    mut status: watch::Receiver<RegistrationStatus>,
) {
    let mut changes = core.subscribe();
    let mut advertised: Option<(Advertiser, Target)> = None;
    loop {
        let registered = status.borrow_and_update().is_registered();
        let wanted = target(&core, registered);
        if advertised.as_ref().map(|(_, t)| t) != wanted.as_ref() {
            advertised = update(advertised, wanted).await;
        }
        select! {
            changed = changes.changed() => if changed.is_err() { break },
            changed = status.changed() => if changed.is_err() { break },
            _ = subsys.shutdown_requested() => break,
        }
    }
    if let Some((advertiser, _)) = advertised {
        advertiser.stop().await;
        info!("The NMOS node is no longer advertised.");
    }
}

async fn update(
    advertised: Option<(Advertiser, Target)>,
    wanted: Option<Target>,
) -> Option<(Advertiser, Target)> {
    let mut advertiser = match (advertised, &wanted) {
        (Some((advertiser, _)), Some(target)) if advertiser.interfaces == target.interfaces => {
            advertiser
        }
        (Some((advertiser, _)), _) => {
            advertiser.stop().await;
            if wanted.is_none() {
                info!("The NMOS node is no longer advertised.");
                return None;
            }
            match Advertiser::start(&wanted.as_ref()?.interfaces) {
                Ok(it) => it,
                Err(e) => {
                    warn!("Could not start the mDNS responder: {e}");
                    return None;
                }
            }
        }
        (None, Some(target)) => match Advertiser::start(&target.interfaces) {
            Ok(it) => it,
            Err(e) => {
                warn!("Could not start the mDNS responder: {e}");
                return None;
            }
        },
        (None, None) => return None,
    };
    let target = wanted?;
    match advertiser.register(&target) {
        Ok(()) => {
            info!(
                "Advertising the NMOS node '{}' on {} at port {}.",
                target.instance,
                target
                    .addresses
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", "),
                target.port
            );
            Some((advertiser, target))
        }
        Err(e) => {
            warn!("Could not advertise the NMOS node: {e}");
            advertiser.stop().await;
            None
        }
    }
}
