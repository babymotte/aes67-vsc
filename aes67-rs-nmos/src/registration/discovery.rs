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

//! Finds Registration APIs (IS-04 registered operation): a configured one, or those advertised as
//! `_nmos-register._tcp` via multicast DNS-SD on the node's interfaces and via unicast DNS-SD in the
//! DNS search domains.

use crate::{core::Core, model::NODE_API_VERSION};
use hickory_resolver::{
    TokioResolver,
    proto::rr::{Name, RData, RecordType},
    system_conf::read_system_conf,
};
use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    future::Future,
    net::IpAddr,
    pin::Pin,
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{select, sync::Notify, sync::watch};
use tosub::Subsystem;
use tracing::{debug, info, warn};

const MDNS_SERVICE_TYPE: &str = "_nmos-register._tcp.local.";
const DNS_SD_SERVICE: &str = "_nmos-register._tcp";
/// How often the DNS search domains are browsed while nothing asks for it earlier.
const UNICAST_INTERVAL: Duration = Duration::from_secs(30);
/// Browsing the DNS more often than this does not tell anything new.
const UNICAST_MIN_INTERVAL: Duration = Duration::from_secs(2);
/// The priority of a configured Registration API; discovered ones are not used next to it.
const CONFIGURED_PRIORITY: u32 = 0;
/// The priority assumed when an advertisement has none.
const DEFAULT_PRIORITY: u32 = 100;

/// Where the node looks for a Registration API.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RegistrySettings {
    /// The base URL of a Registration API (e.g. `http://registry:80`), used instead of discovering one.
    pub url: Option<String>,
    /// The domain browsed via unicast DNS-SD; the system's search domains if `None`.
    pub domain: Option<String>,
}

/// How a Registration API was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DiscoverySource {
    Configured,
    Multicast,
    Unicast,
}

/// A Registration API the node can register with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryService {
    /// The advertised instance name.
    pub name: String,
    /// The base URL, without a trailing slash, e.g. `http://10.0.0.5:80`.
    pub url: String,
    /// 0 is the highest priority; 100 and above are for development.
    pub priority: u32,
    pub source: DiscoverySource,
}

impl RegistryService {
    /// The base of the Registration API's resources, with a trailing slash.
    pub fn api_url(&self) -> String {
        format!("{}/x-nmos/registration/{NODE_API_VERSION}/", self.url)
    }
}

fn http_url(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(ip) => format!("http://{ip}:{port}"),
        IpAddr::V6(ip) => format!("http://[{ip}]:{port}"),
    }
}

fn host_url(host: &Name, port: u16) -> String {
    format!(
        "http://{}:{port}",
        host.to_ascii().trim_end_matches('.').to_ascii_lowercase()
    )
}

/// A Registration API from its DNS-SD advertisement, if the node can use it: plain HTTP without
/// authorization, supporting the node's API version.
pub(crate) fn from_advertisement(
    name: String,
    url: String,
    txt: impl Fn(&str) -> Option<String>,
    source: DiscoverySource,
) -> Option<RegistryService> {
    let proto = txt("api_proto").unwrap_or_else(|| "http".to_owned());
    let auth = txt("api_auth").unwrap_or_else(|| "false".to_owned());
    let versions = txt("api_ver").unwrap_or_default();
    if proto != "http" || auth != "false" {
        debug!("Ignoring Registration API '{name}' ({proto}, authorization {auth}).");
        return None;
    }
    if !versions.split(',').any(|v| v.trim() == NODE_API_VERSION) {
        debug!("Ignoring Registration API '{name}', it supports {versions}.");
        return None;
    }
    let priority = txt("pri")
        .and_then(|p| p.trim().parse().ok())
        .unwrap_or(DEFAULT_PRIORITY);
    Some(RegistryService {
        name,
        url,
        priority,
        source,
    })
}

/// A configured Registration API base URL, without a trailing slash or the API path, if it is one.
fn configured(url: &str) -> Option<RegistryService> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let url = url
        .split("/x-nmos")
        .next()
        .unwrap_or(url)
        .trim_end_matches('/');
    let url = if url.contains("://") {
        url.to_owned()
    } else {
        format!("http://{url}")
    };
    if reqwest::Url::parse(&url).is_err() {
        warn!("The configured NMOS registry '{url}' is not a valid URL.");
        return None;
    }
    Some(RegistryService {
        name: "configured".to_owned(),
        url,
        priority: CONFIGURED_PRIORITY,
        source: DiscoverySource::Configured,
    })
}

/// What discovery is set up for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Scope {
    settings: RegistrySettings,
    interfaces: Vec<String>,
}

fn scope(core: &Core) -> Option<Scope> {
    let published = core.published();
    let description = published.description.as_ref()?;
    Some(Scope {
        settings: description.registry.clone(),
        interfaces: description.api_interfaces.clone(),
    })
}

/// Keep `services` up to date with the Registration APIs the node can use, in no particular order.
/// `requery` asks for the DNS to be browsed again right away, e.g. because none of the known
/// Registration APIs works.
pub(crate) async fn run(
    subsys: Subsystem,
    core: Arc<Core>,
    services: watch::Sender<Vec<RegistryService>>,
    requery: Arc<Notify>,
) {
    let mut changes = core.subscribe();
    let mut current: Option<Scope> = None;
    let mut browser: Option<Browser> = None;
    loop {
        let wanted = scope(&core);
        if wanted != current {
            if let Some(browser) = browser.take() {
                browser.stop().await;
            }
            current = wanted;
            match &current {
                None => {
                    services.send_replace(Vec::new());
                }
                Some(scope) => match scope.settings.url.as_deref().and_then(configured) {
                    Some(service) => {
                        info!("Using the configured NMOS registry at {}.", service.url);
                        services.send_replace(vec![service]);
                    }
                    None => {
                        services.send_replace(Vec::new());
                        browser = Some(Browser::start(&subsys, scope, services.clone()));
                    }
                },
            }
        }
        select! {
            changed = changes.changed() => if changed.is_err() { break },
            _ = requery.notified() => {
                if let Some(browser) = &browser {
                    browser.requery.notify_one();
                }
            }
            _ = subsys.shutdown_requested() => break,
        }
    }
    if let Some(browser) = browser {
        browser.stop().await;
    }
}

/// Browses multicast and unicast DNS-SD while the node discovers its registry.
struct Browser {
    subsys: Option<Subsystem>,
    requery: Arc<Notify>,
}

impl Browser {
    fn start(
        parent: &Subsystem,
        scope: &Scope,
        services: watch::Sender<Vec<RegistryService>>,
    ) -> Self {
        let requery = Arc::new(Notify::new());
        let scope = scope.clone();
        let rq = requery.clone();
        let subsys = parent.spawn("browser", async move |s: Subsystem| {
            browse(s, scope, unicast_resolver(), services, rq).await;
            Ok::<(), std::convert::Infallible>(())
        });
        Self { subsys, requery }
    }

    async fn stop(self) {
        if let Some(subsys) = self.subsys {
            subsys.request_local_shutdown();
            subsys.join().await.ok();
        }
    }
}

type Found = BTreeMap<(DiscoverySource, String), RegistryService>;

fn publish(services: &watch::Sender<Vec<RegistryService>>, found: &Found) {
    let list: Vec<RegistryService> = found.values().cloned().collect();
    services.send_if_modified(|current| {
        if *current == list {
            false
        } else {
            *current = list;
            true
        }
    });
}

async fn browse(
    subsys: Subsystem,
    scope: Scope,
    resolver: Result<TokioResolver, String>,
    services: watch::Sender<Vec<RegistryService>>,
    requery: Arc<Notify>,
) {
    let mut found = Found::new();

    let daemon = match start_mdns(&scope.interfaces) {
        Ok(daemon) => Some(daemon),
        Err(e) => {
            warn!("Could not browse for NMOS registries via mDNS: {e}");
            None
        }
    };
    let events = daemon
        .as_ref()
        .and_then(|d| match d.browse(MDNS_SERVICE_TYPE) {
            Ok(events) => Some(events),
            Err(e) => {
                warn!("Could not browse for NMOS registries via mDNS: {e}");
                None
            }
        });

    let resolver = match resolver {
        Ok(resolver) => Some(resolver),
        Err(e) => {
            warn!("Could not browse for NMOS registries via unicast DNS-SD: {e}");
            None
        }
    };
    let domains = unicast_domains(&scope.settings);
    if resolver.is_some() {
        info!(
            "Browsing for NMOS registries via mDNS and via unicast DNS-SD in: {}",
            if domains.is_empty() {
                "no domain (none configured)".to_owned()
            } else {
                domains
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        );
    }

    let mut next_unicast = tokio::time::Instant::now();
    let mut last_unicast: Option<Instant> = None;
    // runs next to everything else: a DNS server that doesn't respond takes it many seconds
    let mut browsing: Option<Pin<Box<dyn Future<Output = Found> + Send + '_>>> = None;
    loop {
        select! {
            event = recv_mdns(events.as_ref()) => match event {
                Some(event) => if handle_mdns(&mut found, event) {
                    publish(&services, &found);
                },
                None => break,
            },
            _ = tokio::time::sleep_until(next_unicast), if resolver.is_some() && browsing.is_none() => {
                browsing = resolver
                    .as_ref()
                    .map(|resolver| Box::pin(browse_unicast(resolver, &domains)) as _);
            }
            current = finished(&mut browsing) => {
                browsing = None;
                replace_unicast(&mut found, current);
                publish(&services, &found);
                last_unicast = Some(Instant::now());
                next_unicast = tokio::time::Instant::now() + UNICAST_INTERVAL;
            }
            _ = requery.notified() => {
                // browse again soon, but not in a tight loop
                let earliest = last_unicast.map(|t| t + UNICAST_MIN_INTERVAL).unwrap_or_else(Instant::now);
                next_unicast = next_unicast.min(tokio::time::Instant::from_std(earliest));
            }
            _ = subsys.shutdown_requested() => break,
        }
    }

    if let Some(daemon) = daemon {
        tokio::task::spawn_blocking(move || {
            daemon.stop_browse(MDNS_SERVICE_TYPE).ok();
            daemon.shutdown().ok();
        })
        .await
        .ok();
    }
}

fn start_mdns(interfaces: &[String]) -> mdns_sd::Result<ServiceDaemon> {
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
    Ok(daemon)
}

/// The result of what is running, never if nothing is.
async fn finished<T>(running: &mut Option<Pin<Box<dyn Future<Output = T> + Send + '_>>>) -> T {
    match running {
        Some(running) => running.await,
        None => std::future::pending().await,
    }
}

async fn recv_mdns(events: Option<&mdns_sd::Receiver<ServiceEvent>>) -> Option<ServiceEvent> {
    match events {
        Some(events) => events.recv_async().await.ok(),
        None => std::future::pending().await,
    }
}

/// Take in an mDNS event. Returns whether the services changed.
fn handle_mdns(found: &mut Found, event: ServiceEvent) -> bool {
    match event {
        ServiceEvent::ServiceResolved(service) => {
            let name = mdns_sd::instance_name_unescaped(&service.fullname);
            let addresses = service.get_addresses_v4();
            let Some(ip) = addresses
                .iter()
                .min()
                .map(|ip| IpAddr::V4(*ip))
                .or_else(|| {
                    service
                        .get_addresses()
                        .iter()
                        .next()
                        .map(|ip| ip.to_ip_addr())
                })
            else {
                return false;
            };
            let url = http_url(ip, service.get_port());
            let key = (DiscoverySource::Multicast, service.fullname.clone());
            let Some(registry) = from_advertisement(
                name,
                url,
                |key| service.get_property_val_str(key).map(str::to_owned),
                DiscoverySource::Multicast,
            ) else {
                return found.remove(&key).is_some();
            };
            if found.get(&key) == Some(&registry) {
                return false;
            }
            info!(
                "Found NMOS registry '{}' at {} (priority {}) via mDNS.",
                registry.name, registry.url, registry.priority
            );
            found.insert(key, registry);
            true
        }
        ServiceEvent::ServiceRemoved(_, fullname) => {
            let removed = found.remove(&(DiscoverySource::Multicast, fullname));
            if let Some(registry) = &removed {
                info!(
                    "NMOS registry '{}' is no longer advertised via mDNS.",
                    registry.name
                );
            }
            removed.is_some()
        }
        _ => false,
    }
}

fn unicast_resolver() -> Result<TokioResolver, String> {
    TokioResolver::builder_tokio()
        .map_err(|e| e.to_string())?
        .build()
        .map_err(|e| e.to_string())
}

/// The domains to browse: the configured one, or the system's domain and search list. The mDNS
/// domain is browsed via multicast anyway.
fn unicast_domains(settings: &RegistrySettings) -> Vec<Name> {
    let mut domains: Vec<Name> = match settings.domain.as_deref().map(str::trim) {
        Some(domain) if !domain.is_empty() => Name::from_str(domain).into_iter().collect(),
        _ => match read_system_conf() {
            Ok((config, _)) => config
                .domain()
                .into_iter()
                .chain(config.search())
                .cloned()
                .collect(),
            Err(e) => {
                warn!("Could not read the DNS search domains: {e}");
                Vec::new()
            }
        },
    };
    for domain in &mut domains {
        domain.set_fqdn(true);
    }
    let local = Name::from_str("local.").expect("valid name");
    domains.retain(|d| *d != local && !d.is_root());
    domains.dedup();
    domains
}

/// Browse the domains for Registration APIs.
async fn browse_unicast(resolver: &TokioResolver, domains: &[Name]) -> Found {
    resolver.clear_cache();
    let mut current = Found::new();
    for domain in domains {
        let Ok(service) = Name::from_str(DNS_SD_SERVICE).and_then(|s| s.append_domain(domain))
        else {
            continue;
        };
        let instances = match resolver.lookup(service.clone(), RecordType::PTR).await {
            Ok(lookup) => lookup
                .answers()
                .iter()
                .filter_map(|r| match &r.data {
                    RData::PTR(ptr) => Some(ptr.0.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            Err(e) => {
                debug!("No NMOS registries advertised in {domain}: {e}");
                continue;
            }
        };
        for instance in instances {
            if let Some(registry) = resolve_unicast(resolver, &instance, &service).await {
                current.insert((DiscoverySource::Unicast, instance.to_string()), registry);
            }
        }
    }
    current
}

/// Replace the Registration APIs in `found` that were found via unicast DNS-SD.
fn replace_unicast(found: &mut Found, current: Found) {
    let before: Vec<_> = found
        .iter()
        .filter(|((source, _), _)| *source == DiscoverySource::Unicast)
        .map(|(_, r)| r.clone())
        .collect();
    found.retain(|(source, _), _| *source != DiscoverySource::Unicast);
    for registry in current.values() {
        if !before.contains(registry) {
            info!(
                "Found NMOS registry '{}' at {} (priority {}) via unicast DNS-SD.",
                registry.name, registry.url, registry.priority
            );
        }
    }
    for registry in &before {
        if !current.values().any(|r| r == registry) {
            info!(
                "NMOS registry '{}' is no longer advertised via unicast DNS-SD.",
                registry.name
            );
        }
    }
    found.extend(current);
}

/// The Registration API advertised as `instance`, from its SRV, TXT and address records.
async fn resolve_unicast(
    resolver: &TokioResolver,
    instance: &Name,
    service: &Name,
) -> Option<RegistryService> {
    let srv = resolver
        .lookup(instance.clone(), RecordType::SRV)
        .await
        .ok()?
        .answers()
        .iter()
        .filter_map(|r| match &r.data {
            RData::SRV(srv) => Some(srv.clone()),
            _ => None,
        })
        .min_by_key(|srv| srv.priority)?;
    let txt: BTreeMap<String, String> =
        match resolver.lookup(instance.clone(), RecordType::TXT).await {
            Ok(lookup) => lookup
                .answers()
                .iter()
                .filter_map(|r| match &r.data {
                    RData::TXT(txt) => Some(txt.txt_data.clone()),
                    _ => None,
                })
                .flat_map(|strings| strings.into_vec())
                .filter_map(|s| {
                    let s = String::from_utf8_lossy(&s).into_owned();
                    let (key, value) = s.split_once('=')?;
                    Some((key.to_ascii_lowercase(), value.to_owned()))
                })
                .collect(),
            Err(e) => {
                debug!("No TXT record for {instance}: {e}");
                BTreeMap::new()
            }
        };
    // only if it can be reached; by name though, which stays the same when DNS hands out its
    // addresses in turns, and the HTTP client tries all of them
    let ips = resolver.lookup_ip(srv.target.clone()).await.ok()?;
    ips.iter().next()?;
    let name = instance_label(instance, service);
    from_advertisement(
        name,
        host_url(&srv.target, srv.port),
        |key| txt.get(key).cloned(),
        DiscoverySource::Unicast,
    )
}

/// The instance part of a DNS-SD service instance name.
fn instance_label(instance: &Name, service: &Name) -> String {
    let labels = instance.num_labels().saturating_sub(service.num_labels());
    instance
        .iter()
        .take(labels as usize)
        .map(|l| String::from_utf8_lossy(l).into_owned())
        .collect::<Vec<_>>()
        .join(".")
}

#[cfg(test)]
mod test {
    use super::*;

    fn txt(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    fn advertised(pairs: &[(&str, &str)]) -> Option<RegistryService> {
        from_advertisement(
            "reg".to_owned(),
            "http://10.0.0.5:80".to_owned(),
            txt(pairs),
            DiscoverySource::Multicast,
        )
    }

    /// A DNS server that doesn't respond keeps lookups busy for many seconds, which must not hold up
    /// the browser, seen here by how fast it shuts down.
    #[tokio::test]
    async fn unresponsive_dns_does_not_block_browsing() {
        use hickory_resolver::{
            config::{ConnectionConfig, NameServerConfig, ResolverConfig},
            net::runtime::TokioRuntimeProvider,
        };

        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut connection = ConnectionConfig::udp();
        connection.port = silent.local_addr().unwrap().port();
        let server = NameServerConfig::new("127.0.0.1".parse().unwrap(), true, vec![connection]);
        let resolver = TokioResolver::builder_with_config(
            ResolverConfig::from_name_servers(vec![server]),
            TokioRuntimeProvider::default(),
        )
        .build()
        .map_err(|e| e.to_string());

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(5))
            .start_raw(async move |s: Subsystem| {
                let scope = Scope {
                    settings: RegistrySettings {
                        url: None,
                        domain: Some("example.test".to_owned()),
                    },
                    interfaces: vec!["lo".to_owned()],
                };
                let services = watch::Sender::new(Vec::new());
                let browser = s
                    .spawn("browser", async move |s: Subsystem| {
                        browse(s, scope, resolver, services, Arc::default()).await;
                        Ok::<(), std::convert::Infallible>(())
                    })
                    .expect("spawned");
                // the lookup is running
                let mut buf = [0; 512];
                tokio::time::timeout(Duration::from_secs(2), silent.recv_from(&mut buf))
                    .await
                    .expect("DNS queried")
                    .unwrap();
                let start = Instant::now();
                browser.request_local_shutdown();
                browser.join().await.ok();
                done_tx.send(start.elapsed()).ok();
                s.request_global_shutdown();
                Ok::<(), std::convert::Infallible>(())
            })
            .await;
        let elapsed = done_rx.try_recv().expect("test body completed");
        assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
    }

    #[test]
    fn usable_registries_are_taken() {
        let registry = advertised(&[
            ("api_proto", "http"),
            ("api_ver", "v1.0,v1.1,v1.2,v1.3"),
            ("api_auth", "false"),
            ("pri", "10"),
        ])
        .expect("usable");
        assert_eq!(registry.priority, 10);
        assert_eq!(
            registry.api_url(),
            "http://10.0.0.5:80/x-nmos/registration/v1.3/"
        );
    }

    #[test]
    fn unusable_registries_are_ignored() {
        let base = [("api_ver", "v1.3"), ("pri", "10")];
        assert!(advertised(&[base[0], base[1], ("api_proto", "https")]).is_none());
        assert!(advertised(&[base[0], base[1], ("api_auth", "true")]).is_none());
        assert!(advertised(&[("api_ver", "v1.2"), ("pri", "10")]).is_none());
        assert!(advertised(&[("pri", "10")]).is_none());
    }

    #[test]
    fn missing_priority_is_lowest_production_priority() {
        let registry = advertised(&[("api_ver", "v1.3")]).expect("usable");
        assert_eq!(registry.priority, DEFAULT_PRIORITY);
    }

    #[test]
    fn configured_urls_are_normalized() {
        for url in [
            "registry:8080",
            "http://registry:8080/",
            "http://registry:8080/x-nmos/registration/v1.3/",
        ] {
            assert_eq!(
                configured(url).expect("valid").url,
                "http://registry:8080",
                "{url}"
            );
        }
        assert!(configured("  ").is_none());
    }

    #[test]
    fn instance_labels_are_extracted() {
        let service = Name::from_str("_nmos-register._tcp.homelab.").unwrap();
        let instance = Name::from_str("easy-nmos-registry._nmos-register._tcp.homelab.").unwrap();
        assert_eq!(instance_label(&instance, &service), "easy-nmos-registry");
    }

    #[test]
    fn configured_domain_is_browsed() {
        let domains = unicast_domains(&RegistrySettings {
            url: None,
            domain: Some("studio.example".to_owned()),
        });
        assert_eq!(domains, vec![Name::from_str("studio.example.").unwrap()]);
    }

    #[test]
    fn unicast_registry_is_addressed_by_name() {
        let host = Name::from_ascii("Registry.Example.").unwrap();
        assert_eq!(host_url(&host, 8010), "http://registry.example:8010");
    }
}
