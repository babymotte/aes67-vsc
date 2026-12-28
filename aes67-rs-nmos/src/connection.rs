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

//! The IS-05 v1.1 parameters of senders and receivers with the RTP transport: what is staged, what is
//! active, the constraints and how a PATCH changes them.

use crate::{
    description::{LegDescription, NodeDescription, ReceiverDescription, SenderDescription},
    tai::TaiTime,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::{Value, json};
use std::net::IpAddr;
use uuid::Uuid;

/// The port `auto` stands for (IS-05 RTP transport).
pub const AUTO_PORT: u16 = 5004;

/// A transport parameter that can be left to the device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoOr<T> {
    Auto,
    Value(T),
}

impl<T: Copy> AutoOr<T> {
    pub fn value(&self) -> Option<T> {
        match self {
            AutoOr::Auto => None,
            AutoOr::Value(it) => Some(*it),
        }
    }

    pub fn or(&self, auto: T) -> T {
        self.value().unwrap_or(auto)
    }
}

impl<T> From<Option<T>> for AutoOr<T> {
    fn from(value: Option<T>) -> Self {
        match value {
            Some(it) => AutoOr::Value(it),
            None => AutoOr::Auto,
        }
    }
}

impl<T: Serialize> Serialize for AutoOr<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            AutoOr::Auto => serializer.serialize_str("auto"),
            AutoOr::Value(it) => it.serialize(serializer),
        }
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for AutoOr<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        if value == "auto" {
            return Ok(AutoOr::Auto);
        }
        serde_json::from_value(value)
            .map(AutoOr::Value)
            .map_err(serde::de::Error::custom)
    }
}

/// Tells a field that is missing (`None`) from one that is `null` (`Some(None)`).
fn nullable<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivationMode {
    ActivateImmediate,
    ActivateScheduledAbsolute,
    ActivateScheduledRelative,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Activation {
    pub mode: Option<ActivationMode>,
    pub requested_time: Option<TaiTime>,
    pub activation_time: Option<TaiTime>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActivationPatch {
    #[serde(default)]
    pub mode: Option<ActivationMode>,
    #[serde(default)]
    pub requested_time: Option<TaiTime>,
}

/// The transport parameters of one leg of a sender.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SenderTransportParams {
    pub source_ip: AutoOr<IpAddr>,
    pub destination_ip: AutoOr<IpAddr>,
    pub source_port: AutoOr<u16>,
    pub destination_port: AutoOr<u16>,
    pub rtp_enabled: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SenderTransportPatch {
    pub source_ip: Option<AutoOr<IpAddr>>,
    pub destination_ip: Option<AutoOr<IpAddr>>,
    pub source_port: Option<AutoOr<u16>>,
    pub destination_port: Option<AutoOr<u16>>,
    pub rtp_enabled: Option<bool>,
}

impl SenderTransportParams {
    fn apply(&mut self, patch: SenderTransportPatch) {
        if let Some(it) = patch.source_ip {
            self.source_ip = it;
        }
        if let Some(it) = patch.destination_ip {
            self.destination_ip = it;
        }
        if let Some(it) = patch.source_port {
            self.source_port = it;
        }
        if let Some(it) = patch.destination_port {
            self.destination_port = it;
        }
        if let Some(it) = patch.rtp_enabled {
            self.rtp_enabled = it;
        }
    }
}

/// The transport parameters of one leg of a receiver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReceiverTransportParams {
    /// The sender's address, for source-specific multicast.
    pub source_ip: Option<IpAddr>,
    /// The multicast group, `None` for unicast.
    pub multicast_ip: Option<IpAddr>,
    pub interface_ip: AutoOr<IpAddr>,
    pub destination_port: AutoOr<u16>,
    pub rtp_enabled: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiverTransportPatch {
    #[serde(default, deserialize_with = "nullable")]
    pub source_ip: Option<Option<IpAddr>>,
    #[serde(default, deserialize_with = "nullable")]
    pub multicast_ip: Option<Option<IpAddr>>,
    pub interface_ip: Option<AutoOr<IpAddr>>,
    pub destination_port: Option<AutoOr<u16>>,
    pub rtp_enabled: Option<bool>,
}

impl ReceiverTransportParams {
    fn apply(&mut self, patch: ReceiverTransportPatch) {
        if let Some(it) = patch.source_ip {
            self.source_ip = it;
        }
        if let Some(it) = patch.multicast_ip {
            self.multicast_ip = it;
        }
        if let Some(it) = patch.interface_ip {
            self.interface_ip = it;
        }
        if let Some(it) = patch.destination_port {
            self.destination_port = it;
        }
        if let Some(it) = patch.rtp_enabled {
            self.rtp_enabled = it;
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TransportFile {
    pub data: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransportFilePatch {
    #[serde(default, deserialize_with = "nullable")]
    pub data: Option<Option<String>>,
    #[serde(default, deserialize_with = "nullable", rename = "type")]
    pub kind: Option<Option<String>>,
}

pub const SDP_MIME_TYPE: &str = "application/sdp";

/// What is staged for a sender, or active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SenderSetup {
    pub receiver_id: Option<Uuid>,
    pub master_enable: bool,
    pub activation: Activation,
    pub transport_params: Vec<SenderTransportParams>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SenderPatch {
    #[serde(default, deserialize_with = "nullable")]
    pub receiver_id: Option<Option<Uuid>>,
    pub master_enable: Option<bool>,
    pub activation: Option<ActivationPatch>,
    pub transport_params: Option<Vec<SenderTransportPatch>>,
}

/// What is staged for a receiver, or active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReceiverSetup {
    pub sender_id: Option<Uuid>,
    pub master_enable: bool,
    pub activation: Activation,
    pub transport_file: TransportFile,
    pub transport_params: Vec<ReceiverTransportParams>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiverPatch {
    #[serde(default, deserialize_with = "nullable")]
    pub sender_id: Option<Option<Uuid>>,
    pub master_enable: Option<bool>,
    pub activation: Option<ActivationPatch>,
    pub transport_file: Option<TransportFilePatch>,
    pub transport_params: Option<Vec<ReceiverTransportPatch>>,
}

/// A PATCH that cannot be staged.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidPatch(pub String);

fn check_leg_count<T>(params: &Option<Vec<T>>, legs: usize) -> Result<(), InvalidPatch> {
    match params {
        Some(params) if params.len() != legs => Err(InvalidPatch(format!(
            "transport_params must have {legs} element(s), one per leg, not {}",
            params.len()
        ))),
        _ => Ok(()),
    }
}

fn check_port(port: AutoOr<u16>, name: &str) -> Result<(), InvalidPatch> {
    match port {
        AutoOr::Value(0) => Err(InvalidPatch(format!("{name} must be between 1 and 65535"))),
        _ => Ok(()),
    }
}

fn check_own_address(
    value: AutoOr<IpAddr>,
    leg: &LegDescription,
    name: &str,
) -> Result<(), InvalidPatch> {
    match (value, leg.address) {
        (AutoOr::Value(ip), Some(own)) if ip != own => Err(InvalidPatch(format!(
            "{name} {ip} is not the address of {} ({own})",
            leg.interface
        ))),
        _ => Ok(()),
    }
}

impl SenderSetup {
    /// The setup the sender actually has.
    pub fn derive(node: &NodeDescription, sender: &SenderDescription) -> Self {
        let transport_params = node
            .legs
            .iter()
            .enumerate()
            .map(|(i, leg)| {
                let destination = sender.destinations.get(i).copied().flatten();
                SenderTransportParams {
                    source_ip: leg.address.into(),
                    destination_ip: destination.map(|(ip, _)| ip).into(),
                    // senders send from an ephemeral port; this is what `auto` stands for
                    source_port: AutoOr::Value(AUTO_PORT),
                    destination_port: destination.map(|(_, port)| port).into(),
                    rtp_enabled: destination.is_some(),
                }
            })
            .collect();
        Self {
            receiver_id: sender.receiver_id,
            master_enable: sender.running,
            activation: Activation::default(),
            transport_params,
        }
    }

    /// Stage `patch`, all of it or nothing. Returns the requested activation.
    pub fn apply(
        &mut self,
        patch: SenderPatch,
        legs: &[LegDescription],
    ) -> Result<Option<ActivationPatch>, InvalidPatch> {
        check_leg_count(&patch.transport_params, legs.len())?;
        let mut next = self.clone();
        if let Some(it) = patch.receiver_id {
            next.receiver_id = it;
        }
        if let Some(it) = patch.master_enable {
            next.master_enable = it;
        }
        if let Some(params) = patch.transport_params {
            for (staged, patch) in next.transport_params.iter_mut().zip(params) {
                staged.apply(patch);
            }
        }
        for (params, leg) in next.transport_params.iter().zip(legs) {
            check_own_address(params.source_ip, leg, "source_ip")?;
            check_port(params.destination_port, "destination_port")?;
            if let AutoOr::Value(port) = params.source_port
                && port != AUTO_PORT
            {
                return Err(InvalidPatch(format!(
                    "source_port can only be {AUTO_PORT} or auto, not {port}"
                )));
            }
        }
        *self = next;
        Ok(patch.activation)
    }

    pub fn constraints(legs: &[LegDescription]) -> Value {
        legs.iter()
            .map(|leg| {
                json!({
                    "source_ip": address_constraint(leg),
                    "destination_ip": {},
                    "source_port": { "enum": [AUTO_PORT] },
                    "destination_port": { "minimum": 1, "maximum": 65535 },
                    "rtp_enabled": {},
                })
            })
            .collect()
    }
}

fn address_constraint(leg: &LegDescription) -> Value {
    match leg.address {
        Some(ip) => json!({ "enum": [ip.to_string()] }),
        None => json!({}),
    }
}

impl ReceiverSetup {
    /// The setup the receiver actually has. A receiver that was never given a source is ready to receive
    /// from any sender on its first leg, so that a controller can activate it right away.
    pub fn derive(node: &NodeDescription, receiver: &ReceiverDescription) -> Self {
        let blank = receiver.sources.iter().all(Option::is_none);
        let transport_params = node
            .legs
            .iter()
            .enumerate()
            .map(|(i, leg)| {
                let source = receiver.sources.get(i).copied().flatten();
                ReceiverTransportParams {
                    source_ip: source.and_then(|it| it.source_ip),
                    multicast_ip: source
                        .map(|it| it.destination_ip)
                        .filter(IpAddr::is_multicast),
                    interface_ip: leg.address.into(),
                    // never `auto`, which must not show up in what is active
                    destination_port: AutoOr::Value(
                        source.map_or(AUTO_PORT, |it| it.destination_port),
                    ),
                    rtp_enabled: source.is_some() || (blank && i == 0),
                }
            })
            .collect();
        let transport_file = match &receiver.sdp {
            Some(sdp) => TransportFile {
                data: Some(sdp.clone()),
                kind: Some(SDP_MIME_TYPE.to_owned()),
            },
            None => TransportFile::default(),
        };
        Self {
            sender_id: receiver.sender_id,
            master_enable: receiver.running,
            activation: Activation::default(),
            transport_file,
            transport_params,
        }
    }

    /// Stage `patch`, all of it or nothing. A transport file sets the transport parameters it describes;
    /// transport parameters in the same PATCH take priority. Returns the requested activation.
    pub fn apply(
        &mut self,
        patch: ReceiverPatch,
        legs: &[LegDescription],
        parse_sdp: impl FnOnce(&str) -> Result<Vec<ReceiverTransportParams>, String>,
    ) -> Result<Option<ActivationPatch>, InvalidPatch> {
        check_leg_count(&patch.transport_params, legs.len())?;
        let mut next = self.clone();
        if let Some(it) = patch.sender_id {
            next.sender_id = it;
        }
        if let Some(it) = patch.master_enable {
            next.master_enable = it;
        }
        if let Some(file) = patch.transport_file {
            if let Some(kind) = file.kind {
                next.transport_file.kind = kind;
            }
            if let Some(data) = file.data {
                next.transport_file.data = data;
                if next.transport_file.data.is_some() && next.transport_file.kind.is_none() {
                    next.transport_file.kind = Some(SDP_MIME_TYPE.to_owned());
                }
            }
            if let Some(kind) = &next.transport_file.kind
                && kind != SDP_MIME_TYPE
            {
                return Err(InvalidPatch(format!(
                    "transport files of type {kind} are not supported, only {SDP_MIME_TYPE}"
                )));
            }
            if let Some(data) = &next.transport_file.data {
                let described = parse_sdp(data).map_err(InvalidPatch)?;
                for (i, staged) in next.transport_params.iter_mut().enumerate() {
                    match described.get(i) {
                        Some(params) => {
                            staged.source_ip = params.source_ip;
                            staged.multicast_ip = params.multicast_ip;
                            staged.destination_port = params.destination_port;
                            staged.rtp_enabled = params.rtp_enabled;
                        }
                        // e.g. a stream without ST 2022-7 on a receiver with two legs
                        None => staged.rtp_enabled = false,
                    }
                }
            }
        }
        if let Some(params) = patch.transport_params {
            for (staged, patch) in next.transport_params.iter_mut().zip(params) {
                staged.apply(patch);
            }
        }
        for (params, leg) in next.transport_params.iter().zip(legs) {
            check_own_address(params.interface_ip, leg, "interface_ip")?;
            check_port(params.destination_port, "destination_port")?;
            if let Some(ip) = params.multicast_ip
                && !ip.is_multicast()
            {
                return Err(InvalidPatch(format!(
                    "multicast_ip {ip} is not a multicast address"
                )));
            }
        }
        *self = next;
        Ok(patch.activation)
    }

    pub fn constraints(legs: &[LegDescription]) -> Value {
        legs.iter()
            .map(|leg| {
                json!({
                    "source_ip": {},
                    "multicast_ip": {},
                    "interface_ip": address_constraint(leg),
                    "destination_port": { "minimum": 1, "maximum": 65535 },
                    "rtp_enabled": {},
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::model::test::description;
    use std::net::Ipv4Addr;

    fn ip(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    #[test]
    fn receiver_without_source_can_be_activated() {
        let mut node = description();
        node.legs.push(node.legs[0].clone());
        let mut receiver = node.receivers[0].clone();
        receiver.sources = vec![None, None];
        let setup = ReceiverSetup::derive(&node, &receiver);
        let [primary, secondary] = &setup.transport_params[..] else {
            panic!("two legs expected");
        };
        assert!(primary.rtp_enabled);
        assert!(!secondary.rtp_enabled);
        for params in [primary, secondary] {
            assert_eq!(params.source_ip, None);
            assert_eq!(params.multicast_ip, None);
            assert_eq!(params.destination_port, AutoOr::Value(AUTO_PORT));
        }
    }

    #[test]
    fn auto_round_trips() {
        let v: AutoOr<u16> = serde_json::from_value(json!("auto")).unwrap();
        assert_eq!(v, AutoOr::Auto);
        let v: AutoOr<u16> = serde_json::from_value(json!(5006)).unwrap();
        assert_eq!(v, AutoOr::Value(5006));
        assert!(serde_json::from_value::<AutoOr<u16>>(json!("5006")).is_err());
        let v: AutoOr<IpAddr> = serde_json::from_value(json!("239.1.2.3")).unwrap();
        assert_eq!(serde_json::to_value(v).unwrap(), json!("239.1.2.3"));
        assert_eq!(
            serde_json::to_value(AutoOr::<u16>::Auto).unwrap(),
            json!("auto")
        );
    }

    #[test]
    fn sender_patch_is_merged() {
        let node = description();
        let mut staged = SenderSetup::derive(&node, &node.senders[0]);
        let patch: SenderPatch = serde_json::from_value(json!({
            "master_enable": false,
            "transport_params": [{ "destination_ip": "239.1.2.3", "destination_port": 5006 }],
            "activation": { "mode": "activate_immediate" },
        }))
        .unwrap();
        let activation = staged.apply(patch, &node.legs).unwrap();
        assert_eq!(
            activation.unwrap().mode,
            Some(ActivationMode::ActivateImmediate)
        );
        assert!(!staged.master_enable);
        let params = &staged.transport_params[0];
        assert_eq!(params.destination_ip, AutoOr::Value(ip(239, 1, 2, 3)));
        assert_eq!(params.destination_port, AutoOr::Value(5006));
        assert_eq!(params.source_ip, AutoOr::Value(ip(192, 168, 1, 10)));
        assert!(params.rtp_enabled);
    }

    #[test]
    fn invalid_sender_patches_change_nothing() {
        let node = description();
        let mut staged = SenderSetup::derive(&node, &node.senders[0]);
        let before = staged.clone();
        for patch in [
            json!({ "master_enable": false, "transport_params": [{}, {}] }),
            json!({ "master_enable": false, "transport_params": [{ "source_ip": "10.0.0.1" }] }),
            json!({ "master_enable": false, "transport_params": [{ "destination_port": 0 }] }),
            json!({ "master_enable": false, "transport_params": [{ "source_port": 1234 }] }),
        ] {
            let patch: SenderPatch = serde_json::from_value(patch).unwrap();
            assert!(staged.apply(patch, &node.legs).is_err());
            assert_eq!(staged, before);
        }
        // parameters this node doesn't support
        assert!(
            serde_json::from_value::<SenderPatch>(
                json!({ "transport_params": [{ "fec_enabled": true }] })
            )
            .is_err()
        );
    }

    #[test]
    fn transport_file_sets_params_and_patch_takes_priority() {
        let node = description();
        let mut staged = ReceiverSetup::derive(&node, &node.receivers[0]);
        let patch: ReceiverPatch = serde_json::from_value(json!({
            "transport_file": { "data": "v=0 ...", "type": "application/sdp" },
            "transport_params": [{ "destination_port": 5008 }],
        }))
        .unwrap();
        staged
            .apply(patch, &node.legs, |_| {
                Ok(vec![ReceiverTransportParams {
                    source_ip: Some(ip(192, 168, 1, 30)),
                    multicast_ip: Some(ip(239, 3, 3, 3)),
                    interface_ip: AutoOr::Auto,
                    destination_port: AutoOr::Value(5004),
                    rtp_enabled: true,
                }])
            })
            .unwrap();
        let params = &staged.transport_params[0];
        assert_eq!(params.source_ip, Some(ip(192, 168, 1, 30)));
        assert_eq!(params.multicast_ip, Some(ip(239, 3, 3, 3)));
        assert_eq!(params.destination_port, AutoOr::Value(5008));
        assert_eq!(params.interface_ip, AutoOr::Value(ip(192, 168, 1, 10)));
        assert_eq!(staged.transport_file.data.as_deref(), Some("v=0 ..."));
    }

    #[test]
    fn receiver_patch_can_null_values() {
        let node = description();
        let mut staged = ReceiverSetup::derive(&node, &node.receivers[0]);
        let patch: ReceiverPatch = serde_json::from_value(json!({
            "sender_id": null,
            "transport_params": [{ "source_ip": null }],
        }))
        .unwrap();
        staged.apply(patch, &node.legs, |_| unreachable!()).unwrap();
        assert_eq!(staged.transport_params[0].source_ip, None);
        assert_eq!(
            staged.transport_params[0].multicast_ip,
            Some(ip(239, 69, 2, 2))
        );
    }

    #[test]
    fn bad_transport_files_are_rejected() {
        let node = description();
        let mut staged = ReceiverSetup::derive(&node, &node.receivers[0]);
        let patch: ReceiverPatch = serde_json::from_value(json!({
            "transport_file": { "data": "garbage", "type": "application/sdp" },
        }))
        .unwrap();
        assert!(
            staged
                .apply(patch, &node.legs, |_| Err("invalid SDP".to_owned()))
                .is_err()
        );
        let patch: ReceiverPatch = serde_json::from_value(json!({
            "transport_file": { "data": "x", "type": "text/plain" },
        }))
        .unwrap();
        assert!(staged.apply(patch, &node.legs, |_| Ok(vec![])).is_err());
    }
}
