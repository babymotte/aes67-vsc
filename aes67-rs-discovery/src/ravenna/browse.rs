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

//! Following the sessions other RAVENNA nodes advertise. Each one's description is retrieved via
//! RTSP and kept up to date with the changes its node announces, and stored under
//! `discovery/ravenna/<host>/<session name>`, where the sessions state transformer picks it up like
//! the ones discovered with SAP.

use super::key_segment;
use crate::{
    Session,
    rtsp::{
        RtspUrl, by_name_path,
        client::{DEFAULT_TIMEOUT, Follower},
    },
};
use aes67_rs::{legs::Legs, nic::find_nic_with_name};
use aes67_rs_sdp::SdpWrapper;
use mdns_sd::{ResolvedService, ServiceEvent};
use sdp::SessionDescription;
use std::{
    collections::HashMap,
    io::Cursor,
    net::{IpAddr, Ipv4Addr},
    time::{Duration, SystemTime},
};
use tokio::{select, sync::watch};
use tosub::Subsystem;
use tracing::{debug, info, warn};
use worterbuch_client::{Worterbuch, topic};

/// How long to wait before connecting to a session's RTSP server again.
const RECONNECT_DELAY: Duration = Duration::from_secs(2);

pub(super) async fn run(
    subsys: Subsystem,
    app_id: String,
    wb: Worterbuch,
    events: mdns_sd::Receiver<ServiceEvent>,
    own_host: String,
    nics: Legs<String>,
) {
    // the follower of each advertised session, by the full name of its advertisement
    let mut followed: HashMap<String, Followed> = HashMap::new();
    loop {
        select! {
            event = events.recv_async() => match event {
                Ok(ServiceEvent::ServiceResolved(service)) => {
                    if same_host(&service.host, &own_host) {
                        continue;
                    }
                    if let Some(it) = followed.get_mut(&service.fullname) {
                        it.update(&service, &nics);
                        continue;
                    }
                    let name = mdns_sd::instance_name_unescaped(&service.fullname);
                    let mut it = Followed {
                        name: name.clone(),
                        addresses: vec![],
                        ports: vec![],
                        candidates: watch::channel(vec![]).0,
                        task: None,
                    };
                    it.update(&service, &nics);
                    let key = topic!(
                        app_id,
                        "discovery",
                        "ravenna",
                        key_segment(&service.host),
                        key_segment(&name)
                    );
                    let (candidates, wbc) = (it.candidates.subscribe(), wb.clone());
                    it.task = subsys.spawn(
                        format!("ravenna-follow-{}", key_segment(&name)),
                        move |s: Subsystem| follow(s, candidates, key, wbc),
                    );
                    followed.insert(service.fullname.clone(), it);
                }
                Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                    if let Some(it) = followed.remove(&fullname) {
                        info!("RAVENNA session '{}' is no longer advertised.", it.name);
                        if let Some(task) = it.task {
                            task.request_local_shutdown();
                        }
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            },
            _ = subsys.shutdown_requested() => break,
        }
    }
}

/// A session that is followed.
struct Followed {
    name: String,
    /// The addresses its node has been resolved to, in the order they are tried
    addresses: Vec<IpAddr>,
    /// The ports its RTSP server has been advertised with. A node may advertise a different port on
    /// each interface, while the resolved service only has the one resolved last.
    ports: Vec<u16>,
    /// The URLs to try, in this order, when connecting
    candidates: watch::Sender<Vec<RtspUrl>>,
    task: Option<Subsystem>,
}

impl Followed {
    fn update(&mut self, service: &ResolvedService, nics: &Legs<String>) {
        for ip in addresses(service, nics) {
            if !self.addresses.contains(&ip) {
                self.addresses.push(ip);
            }
        }
        if !self.ports.contains(&service.port) {
            self.ports.push(service.port);
        }
        let path = by_name_path(&self.name);
        let candidates: Vec<RtspUrl> = self
            .addresses
            .iter()
            .flat_map(|ip| {
                self.ports
                    .iter()
                    .map(|port| RtspUrl::new(ip.to_string(), *port, path.clone()))
            })
            .collect();
        self.candidates.send_if_modified(|current| {
            if *current == candidates {
                return false;
            }
            *current = candidates;
            true
        });
    }
}

fn same_host(a: &str, b: &str) -> bool {
    a.trim_end_matches('.')
        .eq_ignore_ascii_case(b.trim_end_matches('.'))
}

/// The addresses to reach a service at, best first: IPv4 addresses in the subnet of an audio network
/// interface (primary first), other IPv4 addresses, then IPv6 ones.
fn addresses(service: &ResolvedService, nics: &Legs<String>) -> Vec<IpAddr> {
    let mut v4: Vec<Ipv4Addr> = service.get_addresses_v4().into_iter().collect();
    v4.sort();
    let mut ordered: Vec<IpAddr> = vec![];
    for (_, nic) in nics.iter() {
        let Ok(nic) = find_nic_with_name(nic) else {
            continue;
        };
        for ip in &v4 {
            let ip = IpAddr::V4(*ip);
            if !ordered.contains(&ip) && nic.ips.iter().any(|net| net.contains(ip)) {
                ordered.push(ip);
            }
        }
    }
    for ip in v4 {
        let ip = IpAddr::V4(ip);
        if !ordered.contains(&ip) {
            ordered.push(ip);
        }
    }
    for ip in service.get_addresses() {
        let ip = ip.to_ip_addr();
        if !ordered.contains(&ip) {
            ordered.push(ip);
        }
    }
    ordered
}

/// Keep the description of the session up to date under `key` until stopped, connecting to the first
/// of the `candidates` that works. It is removed while the session cannot be retrieved.
async fn follow(
    subsys: Subsystem,
    candidates: watch::Receiver<Vec<RtspUrl>>,
    key: String,
    wb: Worterbuch,
) {
    let mut stored = false;
    loop {
        let urls = candidates.borrow().clone();
        let retrieved = select! {
            retrieved = follow_once(&urls, &key, &wb, &mut stored) => retrieved,
            _ = subsys.shutdown_requested() => break,
        };
        if !retrieved && stored {
            wb.delete_async(key.clone()).await.ok();
            stored = false;
        }
        select! {
            _ = tokio::time::sleep(RECONNECT_DELAY) => {},
            _ = subsys.shutdown_requested() => break,
        }
    }
    if stored {
        wb.delete_async(key).await.ok();
    }
}

/// Follow the session over one connection, to the first of `urls` that can be connected to. Returns
/// whether its description could be retrieved.
async fn follow_once(urls: &[RtspUrl], key: &str, wb: &Worterbuch, stored: &mut bool) -> bool {
    let mut connected = None;
    for url in urls {
        match Follower::connect(url, DEFAULT_TIMEOUT, true).await {
            Ok(it) => {
                connected = Some((url, it));
                break;
            }
            Err(e) => debug!("Could not connect to {url}: {e}"),
        }
    }
    let Some((url, mut follower)) = connected else {
        return false;
    };
    let mut retrieved = false;
    loop {
        match follower.next_sdp().await {
            Ok(Some(sdp)) => match parse(&sdp) {
                Ok(description) => {
                    if !retrieved {
                        info!("Following RAVENNA session at {url}.");
                    }
                    debug!("Session description of {url}:\n{sdp}");
                    let session = Session {
                        description: SdpWrapper(description),
                        timestamp: SystemTime::now(),
                    };
                    if let Err(e) = wb.set_async(key.to_owned(), session).await {
                        warn!("Could not store the session description of {url}: {e}");
                    }
                    *stored = true;
                    retrieved = true;
                }
                Err(e) => warn!("Invalid session description at {url}: {e}"),
            },
            Ok(None) => break,
            Err(e) => {
                debug!("Lost RTSP connection to {url}: {e}");
                break;
            }
        }
    }
    retrieved
}

fn parse(sdp: &str) -> Result<SessionDescription, sdp::Error> {
    let sdp = format!("{}\r\n", sdp.trim());
    SessionDescription::unmarshal(&mut Cursor::new(sdp))
}
