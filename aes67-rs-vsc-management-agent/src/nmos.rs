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

//! The virtual sound card as an NMOS node (IS-04, IS-05, IS-08, IS-12), peer-to-peer without a registry.
//!
//! The node's description is built from the configuration in worterbuch and from what the API actor
//! reports about running streams ([`NmosRuntime`]). It is rebuilt whenever either changes, and every few
//! seconds to pick up new interface addresses. Activations go to the API actor, so they are serialized
//! with requests from the web UI.
//!
//! Configuration, set on the web UI's Config page:
//! - `config/nmos/enabled`: whether the node is published
//! - `config/nmos/label`: its label, the host name by default
//! - `config/nmos/interfaces`: the network interfaces it is advertised on, the audio interfaces by default
//! - `config/nmos/seed`: the random seed resource ids are derived from, created on first use
//! - `config/nmos/streamNumbers`: the number each stream was given when it was first published, see
//!   [`StreamNumbers`]
//! - `config/nmos/control`: what controllers have set in the device model (IS-12), e.g. labels

use crate::{
    ManagementAgentApi,
    config_store::ConfigStore,
    configured_streams, current_ipv4,
    routing::{DeviceConfig, Routing},
    stream_status,
};
use aes67_rs::{
    config::adjust_labels_for_channel_count,
    formats::{MilliSeconds, SampleFormat, SessionId},
    legs::Leg,
    nic::find_nic_with_name,
    receiver::config::{MAX_SDP_CHANNELS, PartialReceiverConfig},
};
use aes67_rs_nmos::{
    BoxFuture, ConnectionBackend, ControlSettings, NodeDescription, RegistrationStatus,
    RegistryService, RegistrySettings,
    connection::{AutoOr, ReceiverSetup, ReceiverTransportParams, SenderSetup},
    description::{
        AssetDescription, ClockDescription, DeviceDescription, InterfaceDescription,
        LegDescription, ReceiverCapabilities, ReceiverChannel, ReceiverDescription, ReceiverSource,
        SenderDescription,
    },
    ids,
    mapping::RoutingChange,
};
use axum::Router;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    sync::Arc,
    time::Duration,
};
use tokio::{select, sync::watch};
use tosub::Subsystem;
use tracing::{info, warn};
use uuid::Uuid;
use worterbuch_client::{Worterbuch, topic};

/// How often the description is rebuilt even if nothing reported a change, e.g. to pick up new
/// interface addresses.
const REFRESH_INTERVAL: Duration = Duration::from_secs(5);
/// Changes arriving within this time are taken over together.
const DEBOUNCE: Duration = Duration::from_millis(100);

/// What the VSC is for NMOS controllers (BCP-002-02), and in its RAVENNA vendor node ID. The product
/// also names the natural group of all streams (BCP-002-01), which must never change.
pub(crate) const MANUFACTURER: &str = "bbmsoft";
pub(crate) const PRODUCT: &str = "AES67-VSC";
const FUNCTION: &str = "Virtual Sound Card";

/// What the API actor knows about the running virtual sound card that the configuration doesn't say.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct NmosRuntime {
    pub running_senders: BTreeSet<SessionId>,
    pub running_receivers: BTreeSet<SessionId>,
    /// The session descriptions of the announced senders.
    pub sdps: BTreeMap<SessionId, String>,
    pub ptp: Option<PtpClock>,
    pub device: DeviceConfig,
    pub routing: Routing,
}

/// The PTP clock the senders reference, as their session descriptions announce it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PtpClock {
    /// The grandmaster, or zeros for a traceable clock whose grandmaster is unknown.
    pub gmid: [u8; 8],
    pub locked: bool,
    pub traceable: bool,
}

/// Short numbers for the streams, which give them a readable role in their natural group (BCP-002-01).
/// Roles must never change, so they can neither contain the stream's name nor its current position.
/// The numbers of deleted streams are not used again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct StreamNumbers {
    tx: BTreeMap<SessionId, u32>,
    rx: BTreeMap<SessionId, u32>,
}

impl StreamNumbers {
    fn sender_role(&mut self, id: SessionId) -> String {
        format!("Sender {:02}", Self::number(&mut self.tx, id))
    }

    fn receiver_role(&mut self, id: SessionId) -> String {
        format!("Receiver {:02}", Self::number(&mut self.rx, id))
    }

    fn number(numbers: &mut BTreeMap<SessionId, u32>, id: SessionId) -> u32 {
        let next = numbers.values().max().map_or(1, |it| it + 1);
        *numbers.entry(id).or_insert(next)
    }
}

/// Start the NMOS node of application `app_id`, whose APIs are served on `http_port`. Returns the router
/// serving them.
pub(crate) fn start(
    subsys: &Subsystem,
    app_id: String,
    wb: Worterbuch,
    api: ManagementAgentApi,
    http_port: u16,
) -> Router {
    let (tx, rx) = watch::channel(None);
    let (statuses_tx, statuses) = watch::channel(Default::default());
    let runtime = api.nmos_runtime();
    let backend = Backend {
        api,
        wb: wb.clone(),
        app_id: app_id.clone(),
    };
    let (status_wb, status_app, descriptions) = (wb.clone(), app_id.clone(), rx.clone());
    subsys.spawn("nmos-stream-status", move |s: Subsystem| async move {
        stream_status::run(s, status_app, status_wb, descriptions, statuses_tx).await
    });
    let node = aes67_rs_nmos::start(subsys, rx, statuses, Arc::new(backend));
    let (status_wb, status_app) = (wb.clone(), app_id.clone());
    let (registration, registries) = (node.registration, node.registries);
    subsys.spawn("nmos-registration-status", move |s: Subsystem| async move {
        publish_registration(s, status_app, status_wb, registration, registries).await
    });
    subsys.spawn("nmos-model", move |s: Subsystem| async move {
        run(s, app_id, wb, runtime, http_port, tx).await
    });
    node.router
}

/// Show the web UI whether and where the node is registered, and which registries it found.
async fn publish_registration(
    subsys: Subsystem,
    app_id: String,
    wb: Worterbuch,
    mut registration: watch::Receiver<RegistrationStatus>,
    mut registries: watch::Receiver<Vec<RegistryService>>,
) {
    loop {
        let status = registration.borrow_and_update().clone();
        let found = registries.borrow_and_update().clone();
        wb.set_async(topic!(app_id, "nmos", "registration"), status)
            .await
            .ok();
        wb.set_async(topic!(app_id, "nmos", "registries"), found)
            .await
            .ok();
        select! {
            changed = registration.changed() => if changed.is_err() { break },
            changed = registries.changed() => if changed.is_err() { break },
            _ = subsys.shutdown_requested() => break,
        }
    }
}

async fn run(
    subsys: Subsystem,
    app_id: String,
    wb: Worterbuch,
    mut runtime: watch::Receiver<NmosRuntime>,
    http_port: u16,
    tx: watch::Sender<Option<NodeDescription>>,
) {
    let seed = match seed(&wb, &app_id).await {
        Ok(seed) => seed,
        Err(e) => {
            warn!("Could not load the NMOS node's seed, NMOS is not available: {e}");
            return;
        }
    };
    let numbers_key = topic!(app_id, "config", "nmos", "streamNumbers");
    let mut numbers = match wb.get::<StreamNumbers>(numbers_key.clone()).await {
        Ok(numbers) => numbers.unwrap_or_default(),
        Err(e) => {
            warn!("Could not load the NMOS stream numbers, NMOS is not available: {e}");
            return;
        }
    };
    let control_settings = match wb
        .get::<ControlSettings>(control_settings_key(&app_id))
        .await
    {
        Ok(settings) => settings.unwrap_or_default(),
        Err(e) => {
            warn!("Could not load what NMOS controllers have set, NMOS is not available: {e}");
            return;
        }
    };
    wb.set_async(topic!(app_id, "nmos", "supported"), true)
        .await
        .ok();
    wb.set_async(topic!(app_id, "nmos", "nodeId"), ids::node_id(&seed))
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
            warn!("Could not follow configuration changes, NMOS is not available: {e}");
            return;
        }
    };
    let mut refresh = tokio::time::interval(REFRESH_INTERVAL);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let rt = runtime.borrow_and_update().clone();
        let known_numbers = numbers.clone();
        let description = describe(&wb, &app_id, seed, &mut numbers, &rt, http_port)
            .await
            .map(|it| NodeDescription {
                control_settings: control_settings.clone(),
                ..it
            });
        // stored before they are published, so that they are still the same after a restart
        if numbers != known_numbers
            && let Err(e) = wb.set(numbers_key.clone(), &numbers).await
        {
            warn!("Could not store the NMOS stream numbers: {e}");
        }
        let url = description
            .as_ref()
            .and_then(aes67_rs_nmos::model::base_url);
        tx.send_if_modified(|current| {
            if *current == description {
                return false;
            }
            *current = description;
            true
        });
        wb.set_async(topic!(app_id, "nmos", "url"), url).await.ok();

        select! {
            event = config_changes.recv() => if event.is_none() { break },
            changed = runtime.changed() => if changed.is_err() { break },
            _ = refresh.tick() => {},
            _ = subsys.shutdown_requested() => break,
        }
        // take over changes that belong together, e.g. a sender's configuration written key by key
        tokio::time::sleep(DEBOUNCE).await;
        while config_changes.try_recv().is_ok() {}
    }

    // an event for a dropped subscription would end the connection, which others share
    wb.unsubscribe_async(subscription).await.ok();
}

/// The seed resource ids are derived from, created on first use.
async fn seed(
    wb: &Worterbuch,
    app_id: &str,
) -> Result<Uuid, worterbuch_client::error::ConnectionError> {
    let key = topic!(app_id, "config", "nmos", "seed");
    if let Some(seed) = wb
        .get::<String>(key.clone())
        .await?
        .and_then(|it| Uuid::parse_str(&it).ok())
    {
        return Ok(seed);
    }
    let seed = Uuid::new_v4();
    wb.set(key, seed.to_string()).await?;
    info!("Created the NMOS node's seed {seed}.");
    Ok(seed)
}

pub(crate) fn hostname() -> String {
    let hostname = gethostname::gethostname().to_string_lossy().into_owned();
    // the first label of a fully qualified name
    hostname.split('.').next().unwrap_or("aes67-vsc").to_owned()
}

/// A non-empty string from worterbuch.
async fn string(wb: &Worterbuch, key: String) -> Option<String> {
    wb.get::<String>(key)
        .await
        .ok()
        .flatten()
        .filter(|it| !it.trim().is_empty())
}

/// The audio network interfaces, one per leg.
async fn audio_nics(wb: &Worterbuch, app_id: &str) -> Vec<String> {
    let mut nics = Vec::new();
    if let Some(primary) = string(wb, topic!(app_id, "config", "audio", "nic", Leg::Primary)).await
    {
        nics.push(primary);
        if let Some(secondary) =
            string(wb, topic!(app_id, "config", "audio", "nic", Leg::Secondary)).await
        {
            nics.push(secondary);
        }
    }
    nics
}

pub(crate) fn leg(index: usize) -> Leg {
    if index == 0 {
        Leg::Primary
    } else {
        Leg::Secondary
    }
}

fn mac(nic: &str) -> Option<[u8; 6]> {
    let mac = find_nic_with_name(nic).ok()?.mac?;
    Some(mac.octets())
}

fn uuid_value(value: Option<String>) -> Option<Uuid> {
    value.and_then(|it| Uuid::parse_str(&it).ok())
}

/// The node as it should be published, `None` if NMOS is disabled.
async fn describe(
    wb: &Worterbuch,
    app_id: &str,
    seed: Uuid,
    numbers: &mut StreamNumbers,
    runtime: &NmosRuntime,
    http_port: u16,
) -> Option<NodeDescription> {
    let enabled = wb
        .get::<bool>(topic!(app_id, "config", "nmos", "enabled"))
        .await
        .ok()
        .flatten()
        .unwrap_or(false);
    if !enabled {
        return None;
    }
    let hostname = hostname();
    let label = string(wb, topic!(app_id, "config", "nmos", "label"))
        .await
        .unwrap_or_else(|| hostname.clone());

    let audio_nics = audio_nics(wb, app_id).await;
    let api_interfaces = wb
        .get::<Vec<String>>(topic!(app_id, "config", "nmos", "interfaces"))
        .await
        .ok()
        .flatten()
        .map(|it| {
            it.into_iter()
                .filter(|nic| !nic.trim().is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|it| !it.is_empty())
        .unwrap_or_else(|| audio_nics.clone());
    let api_addresses = api_interfaces
        .iter()
        .filter_map(|nic| current_ipv4(nic))
        .map(IpAddr::V4)
        .collect();
    let mut interface_names: Vec<&String> = audio_nics.iter().chain(&api_interfaces).collect();
    interface_names.sort();
    interface_names.dedup();
    let interfaces = interface_names
        .into_iter()
        .map(|name| InterfaceDescription {
            name: name.clone(),
            mac: mac(name),
        })
        .collect();
    let legs: Vec<LegDescription> = audio_nics
        .iter()
        .map(|nic| LegDescription {
            interface: nic.clone(),
            address: current_ipv4(nic).map(IpAddr::V4),
        })
        .collect();
    let clock = match runtime.ptp {
        Some(PtpClock {
            gmid,
            locked,
            traceable,
        }) => ClockDescription::Ptp {
            traceable,
            gmid,
            locked,
        },
        None => ClockDescription::Internal,
    };

    let store = ConfigStore::new(wb, app_id);
    let mut senders = Vec::new();
    for id in configured_streams(wb, topic!(app_id, "config", "tx"))
        .await
        .unwrap_or_default()
    {
        let Ok(config) = store.fetch_sender_config(id).await else {
            continue;
        };
        let sdp = runtime.sdps.get(&id).cloned();
        // the configuration changes before the running sender does. Taking the destinations from the
        // session description makes both change at once, so that a controller fetching the transport
        // file after an activation never gets the previous one
        let destinations = sdp
            .as_deref()
            .and_then(|sdp| sdp_destinations(sdp, legs.len()))
            .unwrap_or_else(|| {
                (0..legs.len())
                    .map(|i| {
                        config
                            .legs
                            .get(leg(i))
                            .map(|it| (it.target.ip(), it.target.port()))
                    })
                    .collect()
            });
        senders.push(SenderDescription {
            key: id,
            label: config.label,
            group_role: numbers.sender_role(id),
            channel_labels: config.channel_labels,
            // empty until the sender is started or routed for the first time
            device_outputs: runtime
                .routing
                .senders
                .get(&id)
                .cloned()
                .unwrap_or_default(),
            sample_rate: config.audio_format.sample_rate,
            bit_depth: bit_depth(config.audio_format.frame_format.sample_format),
            destinations,
            running: runtime.running_senders.contains(&id),
            sdp,
            receiver_id: uuid_value(
                string(wb, topic!(app_id, "config", "tx", id, "nmos", "receiverId")).await,
            ),
        });
    }

    // all streams run at the sample rate of the VSC
    let sample_rate = wb
        .get::<u32>(topic!(app_id, "config", "audio", "sampleRate"))
        .await
        .ok()
        .flatten();
    let mut receivers = Vec::new();
    for id in configured_streams(wb, topic!(app_id, "config", "rx"))
        .await
        .unwrap_or_default()
    {
        let (label, channels, mut channel_labels, sources) =
            match store.fetch_receiver_config(id).await {
                Ok(config) => {
                    let sources = (0..legs.len())
                        .map(|i| {
                            config.legs.get(leg(i)).map(|it| ReceiverSource {
                                source_ip: Some(it.origin_ip).filter(|it| !it.is_unspecified()),
                                destination_ip: it.source.ip(),
                                destination_port: it.source.port(),
                            })
                        })
                        .collect();
                    (
                        config.label,
                        config.audio_format.frame_format.channels,
                        config.channel_labels,
                        sources,
                    )
                }
                // not configured completely yet, e.g. created without a session description: still a
                // receiver a controller can connect
                Err(_) => {
                    let label = string(wb, topic!(app_id, "config", "rx", id, "name"))
                        .await
                        .unwrap_or_else(|| id.to_string());
                    let channels = wb
                        .get::<usize>(topic!(app_id, "config", "rx", id, "channels"))
                        .await
                        .ok()
                        .flatten()
                        .unwrap_or(2);
                    (label, channels, vec![], vec![None; legs.len()])
                }
            };
        adjust_labels_for_channel_count(channels, &mut channel_labels);
        // an activation keeps the link offset. The first frame of a packet has to be played out that long
        // after it was sampled, but only arrives once the whole packet was sampled
        let max_packet_time = wb
            .get::<MilliSeconds>(topic!(app_id, "config", "rx", id, "linkOffset"))
            .await
            .ok()
            .flatten()
            .and_then(millis);
        receivers.push(ReceiverDescription {
            key: id,
            label,
            group_role: numbers.receiver_role(id),
            channel_labels,
            capabilities: ReceiverCapabilities {
                max_channels: MAX_SDP_CHANNELS as u32,
                sample_rate,
                max_packet_time,
            },
            sources,
            running: runtime.running_receivers.contains(&id),
            sender_id: uuid_value(
                string(wb, topic!(app_id, "config", "rx", id, "nmos", "senderId")).await,
            ),
            sdp: string(
                wb,
                topic!(app_id, "config", "rx", id, "nmos", "transportFile"),
            )
            .await,
        });
    }

    let device = DeviceDescription {
        inputs: (0..runtime.device.inputs)
            .map(|input| runtime.routing.inputs.get(input).copied().flatten())
            .map(|source| {
                source.map(|it| ReceiverChannel {
                    receiver: it.receiver,
                    channel: it.channel,
                })
            })
            .collect(),
        outputs: runtime.device.outputs,
    };

    let registry = RegistrySettings {
        url: string(wb, topic!(app_id, "config", "nmos", "registry", "url")).await,
        domain: string(wb, topic!(app_id, "config", "nmos", "registry", "domain")).await,
    };

    Some(NodeDescription {
        seed,
        label,
        description: format!("AES67 virtual sound card ({app_id})"),
        asset: AssetDescription {
            manufacturer: MANUFACTURER.to_owned(),
            product: PRODUCT.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            function: FUNCTION.to_owned(),
        },
        hostname,
        http_port,
        api_addresses,
        api_interfaces,
        clock,
        device,
        interfaces,
        legs,
        senders,
        receivers,
        registry,
        control_settings: ControlSettings::default(),
    })
}

/// The shortest decimal number that stands for `value`: 0.3 rather than 0.30000001192092896.
fn millis(value: MilliSeconds) -> Option<f64> {
    value.to_string().parse().ok()
}

fn bit_depth(format: SampleFormat) -> u8 {
    match format {
        SampleFormat::L16 => 16,
        SampleFormat::L24 => 24,
    }
}

/// Where a session description sends each of `legs` legs, `None` for legs it doesn't describe.
fn sdp_destinations(sdp: &str, legs: usize) -> Option<Vec<Option<(IpAddr, u16)>>> {
    let described = PartialReceiverConfig::from_sdp_content(sdp).ok()?.legs?;
    Some(
        (0..legs)
            .map(|i| {
                described
                    .get(leg(i))
                    .map(|it| (it.source.ip(), it.source.port()))
            })
            .collect(),
    )
}

/// The transport parameters a session description gives each leg.
pub(crate) fn sdp_transport_params(
    sdp: &str,
    legs: usize,
) -> Result<Vec<ReceiverTransportParams>, String> {
    let config = PartialReceiverConfig::from_sdp_content(sdp).map_err(|e| e.to_string())?;
    let described = config
        .legs
        .ok_or_else(|| "the session description describes no stream".to_owned())?;
    Ok((0..legs)
        .filter_map(|i| described.get(leg(i)))
        .map(|it| ReceiverTransportParams {
            source_ip: Some(it.origin_ip),
            multicast_ip: Some(it.source.ip()).filter(IpAddr::is_multicast),
            interface_ip: AutoOr::Auto,
            destination_port: AutoOr::Value(it.source.port()),
            rtp_enabled: true,
        })
        .collect())
}

fn control_settings_key(app_id: &str) -> String {
    topic!(app_id, "config", "nmos", "control")
}

struct Backend {
    api: ManagementAgentApi,
    wb: Worterbuch,
    app_id: String,
}

impl ConnectionBackend for Backend {
    fn activate_sender(
        &self,
        key: SessionId,
        request: SenderSetup,
    ) -> BoxFuture<'_, Result<SenderSetup, String>> {
        Box::pin(self.api.nmos_activate_sender(key, request))
    }

    fn activate_receiver(
        &self,
        key: SessionId,
        request: ReceiverSetup,
    ) -> BoxFuture<'_, Result<ReceiverSetup, String>> {
        Box::pin(self.api.nmos_activate_receiver(key, request))
    }

    fn change_routing(&self, change: RoutingChange) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(self.api.nmos_change_routing(change))
    }

    fn parse_receiver_sdp(
        &self,
        sdp: &str,
        legs: usize,
    ) -> Result<Vec<ReceiverTransportParams>, String> {
        sdp_transport_params(sdp, legs)
    }

    fn store_control_settings(
        &self,
        settings: ControlSettings,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            self.wb
                .set(control_settings_key(&self.app_id), settings)
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// Store which peer a stream was connected to through IS-05, or forget it.
pub(crate) async fn store_peer(
    wb: &Worterbuch,
    key: String,
    value: Option<impl ToString>,
) -> Result<(), worterbuch_client::error::ConnectionError> {
    match value {
        Some(value) => wb.set(key, json!(value.to_string())).await,
        None => wb.delete::<serde_json::Value>(key).await.map(|_| ()),
    }
}

#[cfg(test)]
mod test {
    use super::*;

    const REDUNDANT: &str = "v=0
o=- 345678 345979 IN IP4 10.0.1.2
s=redundant
t=0 0
a=recvonly
a=group:DUP primary secondary
m=audio 5004 RTP/AVP 98
c=IN IP4 239.69.22.33/32
a=rtpmap:98 L24/48000/2
a=ptime:1
a=ts-refclk:ptp=IEEE1588-2008:00-11-22-FF-FE-33-44-55:0
a=mediaclk:direct=0
a=mid:primary
m=audio 5006 RTP/AVP 98
c=IN IP4 239.69.44.55/32
a=rtpmap:98 L24/48000/2
a=ptime:1
a=ts-refclk:ptp=IEEE1588-2008:00-11-22-FF-FE-33-44-55:0
a=mediaclk:direct=0
a=mid:secondary
";
    const SINGLE: &str = include_str!("../../test/single.sdp");

    #[test]
    fn stream_numbers_are_permanent() {
        let mut numbers = StreamNumbers::default();
        assert_eq!(numbers.sender_role(900), "Sender 01");
        assert_eq!(numbers.sender_role(100), "Sender 02");
        assert_eq!(numbers.receiver_role(500), "Receiver 01");

        let stored = serde_json::to_value(&numbers).unwrap();
        let mut numbers: StreamNumbers = serde_json::from_value(stored).unwrap();
        assert_eq!(numbers.sender_role(100), "Sender 02");
        assert_eq!(numbers.sender_role(900), "Sender 01");
        assert_eq!(numbers.sender_role(50), "Sender 03");
        assert_eq!(numbers.receiver_role(501), "Receiver 02");
    }

    #[test]
    fn millis_have_no_rounding_noise() {
        assert_eq!(millis(0.3), Some(0.3));
        assert_eq!(millis(4.0), Some(4.0));
    }

    /// While a sender's configuration is ahead of the sender, it is described as it is sending.
    #[tokio::test]
    async fn running_senders_are_described_by_their_sdp() {
        const APP_ID: &str = "sender-description-test";
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(10))
            .start_raw(async move |s: Subsystem| {
                let mut config = worterbuch::Config::new(None).await.expect("config");
                config.ws_endpoint = None;
                config.tcp_endpoint = None;
                config.unix_endpoint = None;
                config.use_persistence = false;
                let wb = worterbuch_client::local_client_wrapper(
                    worterbuch::spawn_worterbuch(&s, config, None)
                        .await
                        .expect("worterbuch started"),
                );
                for (key, value) in [
                    ("audio/sampleRate", json!(48000)),
                    ("audio/nic/primary", json!("no-such-nic")),
                    ("nmos/enabled", json!(true)),
                    ("tx/1/channels", json!(2)),
                    ("tx/1/sampleFormat", json!("L24")),
                    ("tx/1/packetTime", json!(1.0)),
                    ("tx/1/payloadType", json!(98)),
                    ("tx/1/destination/primary/ip", json!("239.1.2.3")),
                    ("tx/1/destination/primary/port", json!(6000)),
                ] {
                    wb.set(format!("{APP_ID}/config/{key}"), value)
                        .await
                        .expect("set");
                }
                let mut runtime = NmosRuntime::default();
                let mut destinations = Vec::new();
                for sdp in [None, Some(REDUNDANT)] {
                    runtime.sdps = sdp.map(|it| (1, it.to_owned())).into_iter().collect();
                    let numbers = &mut StreamNumbers::default();
                    let node = describe(&wb, APP_ID, Uuid::nil(), numbers, &runtime, 80)
                        .await
                        .expect("enabled");
                    destinations.push(node.senders[0].destinations.clone());
                }
                done_tx.send(destinations).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        let destinations = done_rx
            .try_recv()
            .expect("test body completed without panicking");
        let to = |ip: [u8; 4], port| vec![Some((IpAddr::from(ip), port))];
        assert_eq!(
            destinations,
            [to([239, 1, 2, 3], 6000), to([239, 69, 22, 33], 5004)]
        );
    }

    #[test]
    fn sdp_gives_destinations_per_leg() {
        let primary = Some((IpAddr::from([239, 69, 22, 33]), 5004));
        let secondary = Some((IpAddr::from([239, 69, 44, 55]), 5006));
        assert_eq!(
            sdp_destinations(REDUNDANT, 2),
            Some(vec![primary, secondary])
        );
        assert_eq!(sdp_destinations(REDUNDANT, 1), Some(vec![primary]));
        assert_eq!(sdp_destinations(SINGLE, 2).map(|it| it[1]), Some(None));
        assert_eq!(sdp_destinations("garbage", 1), None);
    }

    #[test]
    fn sdp_gives_transport_params_per_leg() {
        let params = sdp_transport_params(SINGLE, 2).unwrap();
        assert_eq!(params.len(), 1);
        assert!(params[0].rtp_enabled);
        assert!(params[0].source_ip.is_some());

        let params = sdp_transport_params(REDUNDANT, 2).unwrap();
        assert_eq!(params.len(), 2);
        assert_ne!(params[0].multicast_ip, params[1].multicast_ip);

        let params = sdp_transport_params(REDUNDANT, 1).unwrap();
        assert_eq!(params.len(), 1);

        assert!(sdp_transport_params("garbage", 1).is_err());
    }
}
