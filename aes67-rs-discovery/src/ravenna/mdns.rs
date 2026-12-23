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

//! The node's and its sessions' mDNS advertisements, and the browser for other nodes' sessions.

use super::{RavennaConfig, SESSION_SERVICE_TYPE, browse};
use aes67_rs::receiver::config::SessionInfo;
use mdns_sd::{DaemonEvent, IfKind, ServiceDaemon, ServiceInfo};
use std::{collections::HashMap, time::Duration};
use tokio::select;
use tosub::Subsystem;
use tracing::{debug, warn};
use worterbuch_client::{Worterbuch, topic};

const RTSP_TYPE: &str = "_rtsp._tcp.local.";
const HTTP_TYPE: &str = "_http._tcp.local.";
const RAVENNA_RTSP_TYPE: &str = "_ravenna._sub._rtsp._tcp.local.";
const RAVENNA_HTTP_TYPE: &str = "_ravenna._sub._http._tcp.local.";

pub(super) struct Mdns {
    daemon: ServiceDaemon,
    host: String,
    rtsp_port: u16,
    /// The full names of the node's advertisements.
    node: Vec<String>,
    /// The advertised sessions by session ID: their names and the full names of their advertisements.
    sessions: HashMap<u64, (String, String)>,
    tasks: Vec<Subsystem>,
}

impl Mdns {
    /// Start the responder on the audio network interfaces, advertise the node and browse for sessions.
    pub(super) fn start(
        subsys: &Subsystem,
        app_id: String,
        wb: Worterbuch,
        config: &RavennaConfig,
        rtsp_port: u16,
    ) -> mdns_sd::Result<Self> {
        let daemon = ServiceDaemon::new()?;
        daemon.disable_interface(IfKind::All)?;
        daemon.enable_interface(
            config
                .nics
                .iter()
                .map(|(_, nic)| IfKind::Name(nic.clone()))
                .collect::<Vec<_>>(),
        )?;
        // RAVENNA uses IPv4 only
        daemon.disable_interface(IfKind::IPv6)?;

        let mut mdns = Mdns {
            daemon,
            host: config.mdns_host.clone(),
            rtsp_port,
            node: vec![],
            sessions: HashMap::new(),
            tasks: vec![],
        };

        // RAVENNA nodes browse for the subtypes, which are registered with the vendor node ID
        // (section 3.5.1); the plain types are also registered under the user defined name
        let mut services = vec![
            (RAVENNA_RTSP_TYPE, config.vendor_node_id.as_str(), rtsp_port),
            (RAVENNA_HTTP_TYPE, &config.vendor_node_id, config.http_port),
        ];
        if config.node_name != config.vendor_node_id {
            services.push((RTSP_TYPE, &config.node_name, rtsp_port));
            services.push((HTTP_TYPE, &config.node_name, config.http_port));
        }
        for (ty, instance, port) in services {
            match mdns.register(ty, instance, port) {
                Ok(fullname) => mdns.node.push(fullname),
                Err(e) => warn!("Could not advertise '{instance}' as {ty}: {e}"),
            }
        }

        let monitor = mdns.daemon.monitor()?;
        let (conflict_app, conflict_wb) = (app_id.clone(), wb.clone());
        if let Some(task) = subsys.spawn("ravenna-mdns-monitor", move |s: Subsystem| async move {
            report_conflicts(s, conflict_app, conflict_wb, monitor).await
        }) {
            mdns.tasks.push(task);
        }

        let events = mdns.daemon.browse(SESSION_SERVICE_TYPE)?;
        let own_host = mdns.host.clone();
        let nics = config.nics.clone();
        if let Some(task) = subsys.spawn("ravenna-browser", move |s: Subsystem| async move {
            browse::run(s, app_id, wb, events, own_host, nics).await
        }) {
            mdns.tasks.push(task);
        }

        Ok(mdns)
    }

    fn register(&self, ty: &str, instance: &str, port: u16) -> mdns_sd::Result<String> {
        let info = ServiceInfo::new(
            ty,
            instance,
            &self.host,
            (),
            port,
            HashMap::<String, String>::new(),
        )?
        // the addresses of each interface are announced on that interface
        .enable_addr_auto();
        let fullname = info.get_fullname().to_owned();
        self.daemon.register(info)?;
        debug!("Advertising {fullname} via mDNS.");
        Ok(fullname)
    }

    fn unregister(&self, fullname: &str) {
        debug!("No longer advertising {fullname} via mDNS.");
        self.daemon.unregister(fullname).ok();
    }

    /// Advertise a session, unless it already is under its current name.
    pub(super) fn advertise_session(&mut self, info: &SessionInfo) {
        let name = info.session_name();
        if let Some((advertised, fullname)) = self.sessions.get(&info.id.id) {
            if *advertised == name {
                return;
            }
            self.unregister(&fullname.clone());
            self.sessions.remove(&info.id.id);
        }
        match self.register(SESSION_SERVICE_TYPE, &name, self.rtsp_port) {
            Ok(fullname) => {
                self.sessions.insert(info.id.id, (name, fullname));
            }
            Err(e) => warn!("Could not advertise session '{name}' via mDNS: {e}"),
        }
    }

    /// Advertise exactly these sessions.
    pub(super) fn set_sessions(&mut self, sessions: &HashMap<u64, SessionInfo>) {
        let gone: Vec<u64> = self
            .sessions
            .keys()
            .filter(|id| !sessions.contains_key(id))
            .copied()
            .collect();
        for id in gone {
            if let Some((_, fullname)) = self.sessions.remove(&id) {
                self.unregister(&fullname);
            }
        }
        for info in sessions.values() {
            self.advertise_session(info);
        }
    }

    /// Withdraw all advertisements and stop the responder.
    pub(super) async fn stop(self) {
        let Mdns {
            daemon,
            node,
            sessions,
            tasks,
            ..
        } = self;
        for task in tasks {
            task.request_local_shutdown();
            task.join().await.ok();
        }
        let fullnames: Vec<String> = node
            .into_iter()
            .chain(sessions.into_values().map(|(_, fullname)| fullname))
            .collect();
        tokio::task::spawn_blocking(move || {
            let pending: Vec<_> = fullnames
                .iter()
                .filter_map(|fullname| daemon.unregister(fullname).ok())
                .collect();
            // the goodbye packets go out before the daemon stops
            for status in pending {
                status.recv_timeout(Duration::from_secs(1)).ok();
            }
            daemon.shutdown().ok();
        })
        .await
        .ok();
    }
}

/// Show the web UI which names are in use by other nodes. RAVENNA wants the user to resolve such
/// conflicts (section 3.5.1.2); meanwhile the responder advertises the name with a suffix.
async fn report_conflicts(
    subsys: Subsystem,
    app_id: String,
    wb: Worterbuch,
    events: mdns_sd::Receiver<DaemonEvent>,
) {
    let mut conflicts: Vec<String> = vec![];
    wb.set_async(topic!(app_id, "ravenna", "conflicts"), &conflicts)
        .await
        .ok();
    loop {
        select! {
            event = events.recv_async() => match event {
                Ok(DaemonEvent::NameChange(change)) => {
                    warn!(
                        "The name {} is already used on the network, it is advertised as {} instead.",
                        change.original, change.new_name
                    );
                    if !conflicts.contains(&change.original) {
                        conflicts.push(change.original);
                        wb.set_async(topic!(app_id, "ravenna", "conflicts"), &conflicts)
                            .await
                            .ok();
                    }
                }
                Ok(DaemonEvent::Error(e)) => debug!("mDNS error: {e}"),
                Ok(_) => {}
                Err(_) => break,
            },
            _ = subsys.shutdown_requested() => break,
        }
    }
}
