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

//! The IS-04 v1.3 resources of the node, built from its [`NodeDescription`], with asset tags
//! (BCP-002-02), group hints (BCP-002-01) and receiver capabilities (BCP-004-01).

use crate::{
    description::{
        AssetDescription, ClockDescription, NodeDescription, ReceiverCapabilities,
        ReceiverDescription, SenderDescription,
    },
    ids,
    mapping::MAPPING_API_VERSION,
    tai::{TaiTime, VersionClock},
};
use nmos_rs::{
    bcp_002_01::v1_0::{GroupHint, set_group_hints},
    bcp_002_02::v1_0::AssetInfo,
    bcp_004_01::v1_0::{ConstraintSet, Parameter, ParameterConstraint},
    common::{Rational, Tags},
};
use serde_json::{Number, Value, json};
use std::{collections::BTreeMap, net::IpAddr};
use tracing::warn;
use uuid::Uuid;

pub const NODE_API_VERSION: &str = "v1.3";
pub const CONNECTION_API_VERSION: &str = "v1.1";
/// The version of the IS-12 control protocol.
pub const CONTROL_PROTOCOL_VERSION: &str = "v1.0";
pub const CLOCK_NAME: &str = "clk0";
pub const TRANSPORT_RTP: &str = "urn:x-nmos:transport:rtp";
pub const TRANSPORT_RTP_MCAST: &str = "urn:x-nmos:transport:rtp.mcast";
pub const TRANSPORT_RTP_UCAST: &str = "urn:x-nmos:transport:rtp.ucast";
const FORMAT_AUDIO: &str = "urn:x-nmos:format:audio";
const RECEIVER_MEDIA_TYPES: [&str; 2] = ["audio/L24", "audio/L16"];
const RECEIVER_SAMPLE_DEPTHS: [u32; 2] = [24, 16];

/// The kinds of resources, each with its own `ver_*` counter in the DNS-SD TXT record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Node,
    Device,
    Source,
    Flow,
    Sender,
    Receiver,
}

impl Kind {
    pub const ALL: [Kind; 6] = [
        Kind::Node,
        Kind::Device,
        Kind::Source,
        Kind::Flow,
        Kind::Sender,
        Kind::Receiver,
    ];

    /// The path of the resources in the Node API.
    pub fn path(self) -> &'static str {
        match self {
            Kind::Node => "self",
            Kind::Device => "devices",
            Kind::Source => "sources",
            Kind::Flow => "flows",
            Kind::Sender => "senders",
            Kind::Receiver => "receivers",
        }
    }

    /// The resource type in the Registration API: in registrations, and with an `s` in paths.
    pub fn registration_type(self) -> &'static str {
        match self {
            Kind::Node => "node",
            Kind::Device => "device",
            Kind::Source => "source",
            Kind::Flow => "flow",
            Kind::Sender => "sender",
            Kind::Receiver => "receiver",
        }
    }

    /// The key of the version counter in the DNS-SD TXT record.
    pub fn txt_key(self) -> &'static str {
        match self {
            Kind::Node => "ver_slf",
            Kind::Device => "ver_dvc",
            Kind::Source => "ver_src",
            Kind::Flow => "ver_flw",
            Kind::Sender => "ver_snd",
            Kind::Receiver => "ver_rcv",
        }
    }
}

/// The base URL of the APIs, preferring an IPv4 address.
pub fn base_url(description: &NodeDescription) -> Option<String> {
    let address = description
        .api_addresses
        .iter()
        .find(|it| it.is_ipv4())
        .or(description.api_addresses.first())?;
    Some(match address {
        IpAddr::V4(ip) => format!("http://{ip}:{}", description.http_port),
        IpAddr::V6(ip) => format!("http://[{ip}]:{}", description.http_port),
    })
}

fn mac(octets: &[u8]) -> String {
    octets
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join("-")
}

fn sender_transport(sender: &SenderDescription) -> &'static str {
    match sender.destinations.iter().flatten().next() {
        Some((ip, _)) if !ip.is_multicast() => TRANSPORT_RTP_UCAST,
        _ => TRANSPORT_RTP_MCAST,
    }
}

/// Tells the node, or its device given a `function`, apart from others (BCP-002-02).
fn asset_tags(asset: &AssetDescription, instance_id: Uuid, function: Option<&str>) -> Tags {
    let mut info = AssetInfo::new(&asset.manufacturer, &asset.product, instance_id);
    if let Some(function) = function {
        info = info.with_function(function);
    }
    let mut tags = Tags::new();
    info.insert_into(&mut tags);
    tags
}

/// Makes a sender or receiver a member of the natural group of all streams (BCP-002-01).
fn group_tags(asset: &AssetDescription, role: &str) -> Tags {
    let mut tags = Tags::new();
    match GroupHint::new(&asset.product, role) {
        Ok(hint) => set_group_hints(&mut tags, Some(hint), []),
        Err(e) => warn!("Could not add a stream to its natural group: {e}"),
    }
    tags
}

/// The streams a receiver accepts (BCP-004-01).
fn constraint_set(capabilities: &ReceiverCapabilities) -> ConstraintSet {
    let mut constraints = BTreeMap::from([
        (
            Parameter::MediaType,
            ParameterConstraint::one_of(RECEIVER_MEDIA_TYPES),
        ),
        (
            Parameter::SampleDepth,
            ParameterConstraint::one_of(RECEIVER_SAMPLE_DEPTHS),
        ),
        (
            Parameter::ChannelCount,
            ParameterConstraint {
                minimum: Some(1.into()),
                ..ParameterConstraint::at_most(capabilities.max_channels)
            },
        ),
    ]);
    if let Some(sample_rate) = capabilities.sample_rate {
        constraints.insert(
            Parameter::SampleRate,
            ParameterConstraint::one_of([Rational::from(u64::from(sample_rate))]),
        );
    }
    if let Some(packet_time) = capabilities.max_packet_time.and_then(Number::from_f64) {
        constraints.insert(
            Parameter::PacketTime,
            ParameterConstraint::at_most(packet_time),
        );
    }
    ConstraintSet {
        label: Some("Linear PCM".to_owned()),
        constraints,
        ..ConstraintSet::default()
    }
}

/// The resources of the node, without their versions and those of receivers' `caps`.
pub fn build(description: &NodeDescription) -> BTreeMap<Kind, BTreeMap<Uuid, Value>> {
    let seed = &description.seed;
    let node_id = ids::node_id(seed);
    let device_id = ids::device_id(seed);
    let base = base_url(description);
    // IS-04 identifies an interface by its MAC address: one without (not there, or not Ethernet)
    // cannot be described, and streams are not bound to it
    let present = |name: &str| {
        description
            .interfaces
            .iter()
            .any(|it| it.name == name && it.mac.is_some())
    };
    let interface_bindings: Vec<&str> = description
        .legs
        .iter()
        .map(|it| it.interface.as_str())
        .filter(|name| present(name))
        .collect();

    let mut resources: BTreeMap<Kind, BTreeMap<Uuid, Value>> =
        Kind::ALL.iter().map(|k| (*k, BTreeMap::new())).collect();

    let clock = match &description.clock {
        ClockDescription::Internal => json!({ "name": CLOCK_NAME, "ref_type": "internal" }),
        ClockDescription::Ptp {
            traceable,
            gmid,
            locked,
        } => json!({
            "name": CLOCK_NAME,
            "ref_type": "ptp",
            "traceable": traceable,
            "version": "IEEE1588-2008",
            "gmid": mac(gmid),
            "locked": locked,
        }),
    };
    let endpoints: Vec<Value> = description
        .api_addresses
        .iter()
        .map(|ip| {
            json!({
                "host": ip.to_string(),
                "port": description.http_port,
                "protocol": "http",
                "authorization": false,
            })
        })
        .collect();
    let interfaces: Vec<Value> = description
        .interfaces
        .iter()
        .filter_map(|it| {
            Some(json!({
                "name": it.name,
                "chassis_id": null,
                "port_id": mac(&it.mac?),
            }))
        })
        .collect();
    resources.get_mut(&Kind::Node).expect("all kinds").insert(
        node_id,
        json!({
            "id": node_id,
            "label": description.label,
            "description": description.description,
            "tags": asset_tags(&description.asset, node_id, None),
            "href": base.as_ref().map(|b| format!("{b}/")).unwrap_or_default(),
            "hostname": description.hostname,
            "api": { "versions": [NODE_API_VERSION], "endpoints": endpoints },
            "caps": {},
            "services": [],
            "clocks": [clock],
            "interfaces": interfaces,
        }),
    );

    let sender_ids: Vec<Uuid> = description
        .senders
        .iter()
        .map(|s| ids::sender_id(seed, s.key))
        .collect();
    let receiver_ids: Vec<Uuid> = description
        .receivers
        .iter()
        .map(|r| ids::receiver_id(seed, r.key))
        .collect();
    let controls: Vec<Value> = base
        .iter()
        .flat_map(|b| {
            [
                json!({
                    "type": "urn:x-nmos:control:sr-ctrl/v1.1",
                    "href": format!("{b}/x-nmos/connection/{CONNECTION_API_VERSION}/"),
                    "authorization": false,
                }),
                json!({
                    "type": "urn:x-nmos:control:cm-ctrl/v1.0",
                    "href": format!("{b}/x-nmos/channelmapping/{MAPPING_API_VERSION}/"),
                    "authorization": false,
                }),
                json!({
                    "type": "urn:x-nmos:control:ncp/v1.0",
                    "href": format!(
                        "{}/x-nmos/ncp/{CONTROL_PROTOCOL_VERSION}",
                        b.replacen("http", "ws", 1),
                    ),
                    "authorization": false,
                }),
            ]
        })
        .collect();
    resources.get_mut(&Kind::Device).expect("all kinds").insert(
        device_id,
        json!({
            "id": device_id,
            "label": description.label,
            "description": description.description,
            "tags": asset_tags(
                &description.asset,
                node_id,
                Some(&description.asset.function),
            ),
            "type": "urn:x-nmos:device:generic",
            "node_id": node_id,
            "senders": sender_ids,
            "receivers": receiver_ids,
            "controls": controls,
        }),
    );

    for sender in &description.senders {
        let source_id = ids::source_id(seed, sender.key);
        let flow_id = ids::flow_id(seed, sender.key);
        let sender_id = ids::sender_id(seed, sender.key);
        let channels: Vec<Value> = sender
            .channel_labels
            .iter()
            .map(|label| json!({ "label": label }))
            .collect();
        resources.get_mut(&Kind::Source).expect("all kinds").insert(
            source_id,
            json!({
                "id": source_id,
                "label": sender.label,
                "description": "",
                "tags": {},
                "caps": {},
                "device_id": device_id,
                "parents": [],
                "clock_name": CLOCK_NAME,
                "format": FORMAT_AUDIO,
                "channels": channels,
            }),
        );
        resources.get_mut(&Kind::Flow).expect("all kinds").insert(
            flow_id,
            json!({
                "id": flow_id,
                "label": sender.label,
                "description": "",
                "tags": {},
                "source_id": source_id,
                "device_id": device_id,
                "parents": [],
                "format": FORMAT_AUDIO,
                "sample_rate": { "numerator": sender.sample_rate, "denominator": 1 },
                "media_type": format!("audio/L{}", sender.bit_depth),
                "bit_depth": sender.bit_depth,
            }),
        );
        resources.get_mut(&Kind::Sender).expect("all kinds").insert(
            sender_id,
            sender_resource(description, sender, sender_id, flow_id, &interface_bindings),
        );
    }

    for receiver in &description.receivers {
        let receiver_id = ids::receiver_id(seed, receiver.key);
        resources
            .get_mut(&Kind::Receiver)
            .expect("all kinds")
            .insert(
                receiver_id,
                receiver_resource(description, receiver, receiver_id, &interface_bindings),
            );
    }

    resources
}

fn sender_resource(
    description: &NodeDescription,
    sender: &SenderDescription,
    id: Uuid,
    flow_id: Uuid,
    interface_bindings: &[&str],
) -> Value {
    let manifest_href = base_url(description).map(|b| {
        format!("{b}/x-nmos/connection/{CONNECTION_API_VERSION}/single/senders/{id}/transportfile")
    });
    json!({
        "id": id,
        "label": sender.label,
        "description": "",
        "tags": group_tags(&description.asset, &sender.group_role),
        "flow_id": flow_id,
        "transport": sender_transport(sender),
        "device_id": ids::device_id(&description.seed),
        "manifest_href": manifest_href,
        "interface_bindings": interface_bindings,
        "subscription": {
            "receiver_id": sender.receiver_id.filter(|_| sender.running),
            "active": sender.running,
        },
    })
}

fn receiver_resource(
    description: &NodeDescription,
    receiver: &ReceiverDescription,
    id: Uuid,
    interface_bindings: &[&str],
) -> Value {
    json!({
        "id": id,
        "label": receiver.label,
        "description": format!("{} channels", receiver.channel_labels.len()),
        "tags": group_tags(&description.asset, &receiver.group_role),
        "device_id": ids::device_id(&description.seed),
        "transport": TRANSPORT_RTP,
        "interface_bindings": interface_bindings,
        "subscription": {
            "sender_id": receiver.sender_id.filter(|_| receiver.running),
            "active": receiver.running,
        },
        "format": FORMAT_AUDIO,
        "caps": {
            "media_types": RECEIVER_MEDIA_TYPES,
            "constraint_sets": [constraint_set(&receiver.capabilities)],
        },
    })
}

#[derive(Debug, Clone)]
struct Versioned {
    content: Value,
    version: TaiTime,
    /// When the `caps` of a receiver last changed (BCP-004-01). Unused by other resources.
    caps_version: TaiTime,
}

/// The published resources with their versions, and how often each kind changed.
#[derive(Debug, Default)]
pub struct Registry {
    resources: BTreeMap<Kind, BTreeMap<Uuid, Versioned>>,
    counters: BTreeMap<Kind, u8>,
    clock: VersionClock,
}

impl Registry {
    /// Take over newly built resources. Those that differ from the published ones get a new version.
    /// Returns whether anything changed.
    pub fn update(&mut self, built: BTreeMap<Kind, BTreeMap<Uuid, Value>>) -> bool {
        let mut changed_any = false;
        for (kind, new) in built {
            let old = self.resources.entry(kind).or_default();
            let mut changed = old.len() != new.len() || old.keys().any(|id| !new.contains_key(id));
            let mut next = BTreeMap::new();
            for (id, content) in new {
                let versioned = match old.remove(&id) {
                    Some(it) if it.content == content => it,
                    old => {
                        changed = true;
                        let version = self.clock.next();
                        let caps_version = match old {
                            Some(it) if it.content["caps"] == content["caps"] => it.caps_version,
                            _ => version,
                        };
                        Versioned {
                            content,
                            version,
                            caps_version,
                        }
                    }
                };
                next.insert(id, versioned);
            }
            *old = next;
            if changed {
                let counter = self.counters.entry(kind).or_default();
                *counter = counter.wrapping_add(1);
                changed_any = true;
            }
        }
        changed_any
    }

    /// Give resource `id` a new version although its content is the same, e.g. because it was activated.
    /// Returns whether it exists.
    pub fn touch(&mut self, kind: Kind, id: &Uuid) -> bool {
        let Some(versioned) = self.resources.get_mut(&kind).and_then(|it| it.get_mut(id)) else {
            return false;
        };
        versioned.version = self.clock.next();
        let counter = self.counters.entry(kind).or_default();
        *counter = counter.wrapping_add(1);
        true
    }

    pub fn clear(&mut self) {
        let empty = Kind::ALL.iter().map(|k| (*k, BTreeMap::new())).collect();
        self.update(empty);
    }

    fn with_version(versioned: &Versioned) -> Value {
        let mut value = versioned.content.clone();
        if let Value::Object(map) = &mut value {
            map.insert("version".to_owned(), json!(versioned.version));
            if let Some(Value::Object(caps)) = map.get_mut("caps")
                && caps.contains_key("constraint_sets")
            {
                caps.insert("version".to_owned(), json!(versioned.caps_version));
            }
        }
        value
    }

    pub fn list(&self, kind: Kind) -> Vec<Value> {
        self.resources
            .get(&kind)
            .map(|it| it.values().map(Self::with_version).collect())
            .unwrap_or_default()
    }

    pub fn get(&self, kind: Kind, id: &Uuid) -> Option<Value> {
        self.resources.get(&kind)?.get(id).map(Self::with_version)
    }

    /// The node itself.
    pub fn node(&self) -> Option<Value> {
        self.resources
            .get(&Kind::Node)?
            .values()
            .next()
            .map(Self::with_version)
    }

    /// All resources with their versions, parents before children (node, devices, sources, flows,
    /// senders, receivers).
    pub fn snapshot(&self) -> Vec<(Kind, Uuid, Value)> {
        self.resources
            .iter()
            .flat_map(|(kind, resources)| {
                resources
                    .iter()
                    .map(|(id, versioned)| (*kind, *id, Self::with_version(versioned)))
            })
            .collect()
    }

    /// How often resources of `kind` changed, wrapping around.
    pub fn counter(&self, kind: Kind) -> u8 {
        self.counters.get(&kind).copied().unwrap_or_default()
    }
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use crate::description::{
        DeviceDescription, InterfaceDescription, LegDescription, ReceiverChannel, ReceiverSource,
        SenderDescription,
    };
    use nmos_rs::{bcp_004_01::v1_0::StreamParameters, is_04::v1_3};
    use std::net::Ipv4Addr;

    pub fn description() -> NodeDescription {
        NodeDescription {
            seed: Uuid::parse_str("6f1b7a8e-3c2d-4f5e-9a0b-1c2d3e4f5a6b").unwrap(),
            label: "VSC".to_owned(),
            description: "test".to_owned(),
            asset: AssetDescription {
                manufacturer: "Acme".to_owned(),
                product: "Virtual Sound Card".to_owned(),
                version: "1.2.3".to_owned(),
                function: "Sound Card".to_owned(),
            },
            hostname: "host".to_owned(),
            http_port: 43567,
            api_addresses: vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))],
            api_interfaces: vec!["eth0".to_owned()],
            clock: ClockDescription::Ptp {
                traceable: false,
                gmid: [0, 0x1d, 0xc1, 0xff, 0xfe, 0x0f, 0xfa, 0xd0],
                locked: true,
            },
            device: DeviceDescription {
                inputs: vec![
                    Some(ReceiverChannel {
                        receiver: 2,
                        channel: 0,
                    }),
                    Some(ReceiverChannel {
                        receiver: 2,
                        channel: 1,
                    }),
                    None,
                    None,
                ],
                outputs: 4,
            },
            interfaces: vec![InterfaceDescription {
                name: "eth0".to_owned(),
                mac: Some([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]),
            }],
            legs: vec![LegDescription {
                interface: "eth0".to_owned(),
                address: Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10))),
            }],
            senders: vec![SenderDescription {
                key: 1,
                label: "Out".to_owned(),
                group_role: "Sender 01".to_owned(),
                channel_labels: vec!["L".to_owned(), "R".to_owned()],
                device_outputs: vec![Some(0), Some(1)],
                sample_rate: 48000,
                bit_depth: 24,
                destinations: vec![Some((IpAddr::V4(Ipv4Addr::new(239, 69, 1, 1)), 5004))],
                running: true,
                sdp: Some("v=0\r\n".to_owned()),
                receiver_id: None,
            }],
            receivers: vec![ReceiverDescription {
                key: 2,
                label: "In".to_owned(),
                group_role: "Receiver 01".to_owned(),
                channel_labels: vec!["1".to_owned(), "2".to_owned()],
                capabilities: ReceiverCapabilities {
                    max_channels: 512,
                    sample_rate: Some(48000),
                    max_packet_time: Some(4.0),
                },
                sources: vec![Some(ReceiverSource {
                    source_ip: Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20))),
                    destination_ip: IpAddr::V4(Ipv4Addr::new(239, 69, 2, 2)),
                    destination_port: 5004,
                })],
                running: false,
                sender_id: None,
                sdp: None,
            }],
            registry: Default::default(),
            control_settings: Default::default(),
        }
    }

    #[test]
    fn builds_all_resources() {
        let built = build(&description());
        for kind in Kind::ALL {
            assert_eq!(built[&kind].len(), 1, "{kind:?}");
        }
        let node = built[&Kind::Node].values().next().unwrap();
        assert_eq!(node["clocks"][0]["gmid"], "00-1d-c1-ff-fe-0f-fa-d0");
        assert_eq!(node["interfaces"][0]["port_id"], "aa-bb-cc-dd-ee-ff");
        assert_eq!(node["href"], "http://192.168.1.10:43567/");
        let flow = built[&Kind::Flow].values().next().unwrap();
        assert_eq!(flow["media_type"], "audio/L24");
        let sender = built[&Kind::Sender].values().next().unwrap();
        assert_eq!(sender["transport"], TRANSPORT_RTP_MCAST);
        assert_eq!(sender["interface_bindings"][0], "eth0");
    }

    #[test]
    fn interfaces_without_mac_address_are_left_out() {
        let mut description = description();
        description.interfaces.push(InterfaceDescription {
            name: "gone0".to_owned(),
            mac: None,
        });
        description.legs.push(LegDescription {
            interface: "gone0".to_owned(),
            address: None,
        });
        let built = build(&description);
        let node = built[&Kind::Node].values().next().unwrap();
        assert_eq!(node["interfaces"].as_array().unwrap().len(), 1);
        let sender = built[&Kind::Sender].values().next().unwrap();
        assert_eq!(sender["interface_bindings"], json!(["eth0"]));
        let receiver = built[&Kind::Receiver].values().next().unwrap();
        assert_eq!(receiver["interface_bindings"], json!(["eth0"]));
    }

    #[test]
    fn versions_change_only_with_content() {
        let mut registry = Registry::default();
        let mut description = description();
        assert!(registry.update(build(&description)));
        let sender_id = ids::sender_id(&description.seed, 1);
        let receiver_id = ids::receiver_id(&description.seed, 2);
        let sender_version = registry.get(Kind::Sender, &sender_id).unwrap()["version"].clone();
        let receiver_version =
            registry.get(Kind::Receiver, &receiver_id).unwrap()["version"].clone();
        let counters: Vec<u8> = Kind::ALL.iter().map(|k| registry.counter(*k)).collect();

        assert!(!registry.update(build(&description)));
        assert_eq!(
            registry.get(Kind::Sender, &sender_id).unwrap()["version"],
            sender_version
        );

        description.receivers[0].running = true;
        assert!(registry.update(build(&description)));
        assert_eq!(
            registry.get(Kind::Sender, &sender_id).unwrap()["version"],
            sender_version
        );
        assert_ne!(
            registry.get(Kind::Receiver, &receiver_id).unwrap()["version"],
            receiver_version
        );
        assert_eq!(
            registry.counter(Kind::Receiver),
            counters[5].wrapping_add(1)
        );
        assert_eq!(registry.counter(Kind::Sender), counters[4]);

        // removing a sender changes its kinds and the device listing it
        description.senders.clear();
        assert!(registry.update(build(&description)));
        assert!(registry.get(Kind::Sender, &sender_id).is_none());
        assert_eq!(registry.counter(Kind::Sender), counters[4].wrapping_add(1));
        assert_eq!(registry.counter(Kind::Device), counters[1].wrapping_add(1));
    }

    #[test]
    fn node_and_device_have_asset_tags() {
        let description = description();
        let built = build(&description);
        let expected = AssetInfo::new(
            "Acme",
            "Virtual Sound Card",
            ids::node_id(&description.seed),
        );
        let info = |kind| {
            let resource = built[&kind].values().next().unwrap();
            let tags: Tags = serde_json::from_value(resource["tags"].clone()).unwrap();
            AssetInfo::from_tags(&tags)
        };
        assert_eq!(info(Kind::Node), expected);
        assert_eq!(info(Kind::Device), expected.with_function("Sound Card"));
    }

    #[test]
    fn streams_share_a_natural_group() {
        let mut description = description();
        let hints = |description: &NodeDescription| {
            let built = build(description);
            [Kind::Sender, Kind::Receiver].map(|kind| {
                let resource = built[&kind].values().next().unwrap();
                resource["tags"]["urn:x-nmos:tag:grouphint/v1.0"].clone()
            })
        };
        let expected = [
            json!(["Virtual Sound Card:Sender 01"]),
            json!(["Virtual Sound Card:Receiver 01"]),
        ];
        assert_eq!(hints(&description), expected);

        // group hints are immutable, so they must not depend on what the user can change
        description.label = "renamed".to_owned();
        description.senders[0].label = "renamed".to_owned();
        description.receivers[0].label = "renamed".to_owned();
        assert_eq!(hints(&description), expected);
    }

    #[test]
    fn receivers_accept_only_streams_they_can_play() {
        let description = description();
        let mut registry = Registry::default();
        registry.update(build(&description));
        let receiver = registry.list(Kind::Receiver).remove(0);
        let caps: v1_3::ReceiverCaps = serde_json::from_value(receiver["caps"].clone()).unwrap();
        let sets = caps.constraint_sets().unwrap().unwrap();

        let accepts = |media_type: &str, channels: u32, sample_rate: u64, packet_time: f64| {
            let stream = StreamParameters::new()
                .with(Parameter::MediaType, media_type)
                .with(Parameter::ChannelCount, channels)
                .with(Parameter::SampleRate, Rational::from(sample_rate))
                .with(
                    Parameter::PacketTime,
                    Number::from_f64(packet_time).unwrap(),
                );
            !sets.matching(&stream).is_empty()
        };
        assert!(accepts("audio/L24", 2, 48000, 1.0));
        assert!(accepts("audio/L16", 512, 48000, 0.125));
        assert!(accepts("audio/L24", 8, 48000, 4.0));
        assert!(!accepts("audio/AM824", 2, 48000, 1.0));
        assert!(!accepts("audio/L24", 513, 48000, 1.0));
        assert!(!accepts("audio/L24", 2, 96000, 1.0));
        assert!(!accepts("audio/L24", 2, 48000, 5.0));
    }

    #[test]
    fn unknown_limits_are_not_constrained() {
        let mut description = description();
        description.receivers[0].capabilities.sample_rate = None;
        description.receivers[0].capabilities.max_packet_time = None;
        let built = build(&description);
        let receiver = built[&Kind::Receiver].values().next().unwrap();
        let set = receiver["caps"]["constraint_sets"][0].as_object().unwrap();
        assert!(!set.contains_key("urn:x-nmos:cap:format:sample_rate"));
        assert!(!set.contains_key("urn:x-nmos:cap:transport:packet_time"));
        assert!(set.contains_key("urn:x-nmos:cap:format:channel_count"));
    }

    #[test]
    fn caps_version_changes_only_with_caps() {
        let mut registry = Registry::default();
        let mut description = description();
        let id = ids::receiver_id(&description.seed, 2);
        registry.update(build(&description));
        let created = registry.get(Kind::Receiver, &id).unwrap();
        assert_eq!(created["caps"]["version"], created["version"]);

        description.receivers[0].running = true;
        registry.update(build(&description));
        registry.touch(Kind::Receiver, &id);
        let started = registry.get(Kind::Receiver, &id).unwrap();
        assert_ne!(started["version"], created["version"]);
        assert_eq!(started["caps"], created["caps"]);

        description.receivers[0].capabilities.sample_rate = Some(96000);
        registry.update(build(&description));
        let changed = registry.get(Kind::Receiver, &id).unwrap();
        assert_ne!(changed["caps"]["version"], created["caps"]["version"]);
        assert_eq!(changed["caps"]["version"], changed["version"]);

        let sender = registry.list(Kind::Sender).remove(0);
        assert!(sender.get("caps").is_none());
        let source = registry.list(Kind::Source).remove(0);
        assert_eq!(source["caps"], json!({}));
    }

    #[test]
    fn counters_wrap() {
        let mut registry = Registry::default();
        let mut description = description();
        for i in 0..300u32 {
            description.label = format!("VSC {i}");
            registry.update(build(&description));
        }
        assert_eq!(registry.counter(Kind::Node), (300 % 256) as u8);
    }
}
