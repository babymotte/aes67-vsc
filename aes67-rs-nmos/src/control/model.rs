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

//! The device model of MS-05-02: a tree of objects controllers read and change with commands.
//!
//! ```text
//! root
//! ├── DeviceManager
//! ├── ClassManager
//! ├── receivers
//! │   └── receiver-<key>    a receiver monitor (BCP-008-01) for every receiver
//! └── senders
//!     └── sender-<key>      a sender monitor (BCP-008-02) for every sender
//! ```

use crate::{
    control::monitor::{Monitor, MonitorKind},
    description::NodeDescription,
    ids::{self, StreamKey},
    status::{CounterKind, StreamStatus, StreamStatuses},
};
use nmos_rs::{
    bcp_008_01::v1_0::{
        self as bcp_008_01, DEFAULT_STATUS_REPORTING_DELAY,
        classes::{nc_receiver_monitor, nc_status_monitor},
    },
    bcp_008_02::v1_0::{self as bcp_008_02, classes::nc_sender_monitor},
    is_12::v1_0::{Command, Notification},
    ms_05_02::v1_0::{
        Method, NcBlockMemberDescriptor, NcClassDescriptor, NcClassId, NcDatatypeDescriptor,
        NcDeviceGenericState, NcDeviceOperationalState, NcManufacturer, NcMethodResult,
        NcMethodStatus, NcOid, NcProduct, NcPropertyChangedEventData, NcPropertyConstraints,
        NcPropertyConstraintsNumber, NcPropertyDescriptor, NcPropertyId, NcResetCause,
        NcTouchpoint, NcTouchpointResourceNmosType, class_descriptors,
        classes::{
            nc_block, nc_class_manager, nc_device_manager,
            nc_object::{self, properties as object},
            nc_worker,
        },
        datatype_descriptors,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    time::Duration,
};
use tokio::time::Instant;
use tracing::warn;
use uuid::Uuid;

/// The version of MS-05-02.
const NC_VERSION: &str = "v1.0.0";

const DEVICE_MANAGER_OID: NcOid = 2;
const CLASS_MANAGER_OID: NcOid = 3;
const RECEIVERS_OID: NcOid = 4;
const SENDERS_OID: NcOid = 5;
/// The ids from here on are given to monitors, and never used again.
const FIRST_DYNAMIC_OID: NcOid = 100;

/// The longest status reporting delay in seconds.
const MAX_STATUS_REPORTING_DELAY: u32 = 60;

/// Everything controllers can change, to be kept across restarts: the values of properties by the path
/// of the object's roles (separated by `/`, without the root block's) and the property's id.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ControlSettings(BTreeMap<String, BTreeMap<String, Value>>);

impl ControlSettings {
    fn get(&self, path: &str, id: NcPropertyId) -> Option<&Value> {
        self.0.get(path)?.get(&id.to_string())
    }

    fn set(&mut self, path: &str, id: NcPropertyId, value: Value) {
        self.0
            .entry(path.to_owned())
            .or_default()
            .insert(id.to_string(), value);
    }
}

struct Object {
    class: NcClassId,
    description: String,
    /// The path in [`ControlSettings`].
    path: String,
    properties: HashMap<NcPropertyId, Value>,
    /// The members of a block.
    members: Vec<NcOid>,
    monitor: Option<StreamMonitor>,
}

struct StreamMonitor {
    kind: MonitorKind,
    key: StreamKey,
    monitor: Monitor,
}

impl Object {
    fn role(&self) -> &str {
        self.properties[&object::ROLE].as_str().unwrap_or_default()
    }

    fn oid_property(&self, id: NcPropertyId) -> Option<NcOid> {
        self.properties
            .get(&id)?
            .as_u64()
            .and_then(|it| it.try_into().ok())
    }
}

/// A failed command.
type Failure = (NcMethodStatus, String);
type CommandResult = Result<NcMethodResult, Failure>;

fn failure<T>(status: NcMethodStatus, message: impl Into<String>) -> Result<T, Failure> {
    Err((status, message.into()))
}

fn value<T: Serialize + ?Sized>(value: &T) -> CommandResult {
    NcMethodResult::with_value(value).map_err(|e| (NcMethodStatus::DeviceError, e.to_string()))
}

fn arguments<M: Method>(command: &Command) -> Result<M, Failure> {
    command
        .arguments_of::<M>()
        .map_err(|e| (NcMethodStatus::ParameterError, e.to_string()))
}

pub(crate) struct DeviceModel {
    objects: BTreeMap<NcOid, Object>,
    next_oid: NcOid,
    /// Without inherited elements.
    classes: Vec<NcClassDescriptor>,
    /// With inherited elements.
    full_classes: HashMap<NcClassId, NcClassDescriptor>,
    datatypes: Vec<NcDatatypeDescriptor>,
    settings: ControlSettings,
    /// Set once the first description has provided the settings.
    initialized: bool,
    notifications: Vec<Notification>,
}

impl DeviceModel {
    pub fn new() -> Self {
        let mut classes = class_descriptors();
        classes.extend(bcp_008_01::class_descriptors());
        classes.extend(bcp_008_02::class_descriptors());
        classes.sort_by(|a, b| a.class_id.cmp(&b.class_id));
        classes.dedup_by(|a, b| a.class_id == b.class_id);
        let mut datatypes = datatype_descriptors();
        datatypes.extend(bcp_008_01::datatype_descriptors());
        datatypes.extend(bcp_008_02::datatype_descriptors());
        datatypes.sort_by(|a, b| a.name.cmp(&b.name));
        datatypes.dedup_by(|a, b| a.name == b.name);
        let full_classes = classes
            .iter()
            .filter_map(|it| Some((it.class_id.clone(), it.with_inherited(&classes)?)))
            .collect();
        Self {
            objects: BTreeMap::new(),
            next_oid: FIRST_DYNAMIC_OID,
            classes,
            full_classes,
            datatypes,
            settings: ControlSettings::default(),
            initialized: false,
            notifications: Vec::new(),
        }
    }

    pub fn settings(&self) -> &ControlSettings {
        &self.settings
    }

    /// The property changes since the last call.
    pub fn take_notifications(&mut self) -> Vec<Notification> {
        std::mem::take(&mut self.notifications)
    }

    pub fn contains(&self, oid: NcOid) -> bool {
        self.objects.contains_key(&oid)
    }

    /// Follow the node: its streams and what it says about itself.
    pub fn set_description(
        &mut self,
        description: &NodeDescription,
        statuses: &StreamStatuses,
        now: Instant,
    ) {
        if !self.initialized {
            self.initialized = true;
            self.settings = description.control_settings.clone();
            self.build(description);
        }
        let seed = &description.seed;
        let receivers = description.receivers.iter().map(|it| {
            (
                it.key,
                ids::receiver_id(seed, it.key),
                it.label.as_str(),
                it.running,
            )
        });
        self.sync_monitors(MonitorKind::Receiver, receivers.collect(), statuses, now);
        let senders = description.senders.iter().map(|it| {
            (
                it.key,
                ids::sender_id(seed, it.key),
                it.label.as_str(),
                it.running,
            )
        });
        self.sync_monitors(MonitorKind::Sender, senders.collect(), statuses, now);
    }

    /// Create all objects but the monitors.
    fn build(&mut self, description: &NodeDescription) {
        let asset = &description.asset;
        self.insert(
            nc_block::ROOT_OID,
            None,
            nc_block::ROOT_ROLE,
            nc_block::CLASS_ID,
            "The root block of the device",
            [
                (nc_block::properties::ENABLED, json!(true)),
                (nc_block::properties::MEMBERS, json!([])),
            ],
        );
        self.insert(
            DEVICE_MANAGER_OID,
            Some(nc_block::ROOT_OID),
            nc_device_manager::ROLE,
            nc_device_manager::CLASS_ID,
            "Information about the device",
            {
                use nc_device_manager::properties::*;
                [
                    (NC_VERSION, json!(self::NC_VERSION)),
                    (
                        MANUFACTURER,
                        json!(NcManufacturer {
                            name: asset.manufacturer.clone(),
                            organization_id: None,
                            website: None,
                            extensions: Default::default(),
                        }),
                    ),
                    (
                        PRODUCT,
                        json!(NcProduct {
                            name: asset.product.clone(),
                            key: asset.product.clone(),
                            revision_level: asset.version.clone(),
                            brand_name: None,
                            uuid: None,
                            description: Some(asset.function.clone()),
                            extensions: Default::default(),
                        }),
                    ),
                    // as in the IS-04 instance identifier
                    (
                        SERIAL_NUMBER,
                        json!(ids::node_id(&description.seed).to_string()),
                    ),
                    (USER_INVENTORY_CODE, Value::Null),
                    (DEVICE_NAME, Value::Null),
                    (DEVICE_ROLE, Value::Null),
                    (
                        OPERATIONAL_STATE,
                        json!(NcDeviceOperationalState {
                            generic: NcDeviceGenericState::NormalOperation,
                            device_specific_details: None,
                            extensions: Default::default(),
                        }),
                    ),
                    (RESET_CAUSE, json!(NcResetCause::Unknown)),
                    (MESSAGE, Value::Null),
                ]
            },
        );
        self.insert(
            CLASS_MANAGER_OID,
            Some(nc_block::ROOT_OID),
            nc_class_manager::ROLE,
            nc_class_manager::CLASS_ID,
            "The classes and datatypes of the device model",
            [
                (
                    nc_class_manager::properties::CONTROL_CLASSES,
                    json!(self.classes),
                ),
                (
                    nc_class_manager::properties::DATATYPES,
                    json!(self.datatypes),
                ),
            ],
        );
        for (oid, role, description) in [
            (RECEIVERS_OID, "receivers", "The monitors of all receivers"),
            (SENDERS_OID, "senders", "The monitors of all senders"),
        ] {
            self.insert(
                oid,
                Some(nc_block::ROOT_OID),
                role,
                nc_block::CLASS_ID,
                description,
                [
                    (nc_block::properties::ENABLED, json!(true)),
                    (nc_block::properties::MEMBERS, json!([])),
                ],
            );
        }
        // nobody can have seen the objects without them
        self.notifications.clear();
    }

    /// Add an object to the block `owner`. Values controllers have set replace the given ones.
    fn insert(
        &mut self,
        oid: NcOid,
        owner: Option<NcOid>,
        role: &str,
        class: NcClassId,
        description: impl Into<String>,
        properties: impl IntoIterator<Item = (NcPropertyId, Value)>,
    ) {
        let path = match owner.and_then(|it| self.objects.get(&it)) {
            Some(owner) if !owner.path.is_empty() => format!("{}/{role}", owner.path),
            Some(_) => role.to_owned(),
            None => String::new(),
        };
        let mut all: HashMap<NcPropertyId, Value> = [
            (object::CLASS_ID, json!(class)),
            (object::OID, json!(oid)),
            (object::CONSTANT_OID, json!(oid < FIRST_DYNAMIC_OID)),
            (object::OWNER, json!(owner)),
            (object::ROLE, json!(role)),
            (object::USER_LABEL, Value::Null),
            (object::TOUCHPOINTS, Value::Null),
            (object::RUNTIME_PROPERTY_CONSTRAINTS, Value::Null),
        ]
        .into_iter()
        .collect();
        all.extend(properties);
        let mut it = Object {
            class,
            description: description.into(),
            path,
            properties: all,
            members: Vec::new(),
            monitor: None,
        };
        for descriptor in &self.full_classes[&it.class].properties {
            if let Some(value) = self.settings.get(&it.path, descriptor.id) {
                if self.check(&it, descriptor, value).is_ok() {
                    it.properties.insert(descriptor.id, value.clone());
                } else {
                    warn!("Ignoring the stored value {value} of {}.", descriptor.name);
                }
            }
        }
        self.objects.insert(oid, it);
        if let Some(owner) = owner {
            if let Some(block) = self.objects.get_mut(&owner) {
                block.members.push(oid);
            }
            self.update_members(owner);
        }
    }

    fn sync_monitors(
        &mut self,
        kind: MonitorKind,
        // key, id of the IS-04 resource, label, running
        streams: Vec<(StreamKey, Uuid, &str, bool)>,
        statuses: &StreamStatuses,
        now: Instant,
    ) {
        let (block, noun) = match kind {
            MonitorKind::Receiver => (RECEIVERS_OID, "receiver"),
            MonitorKind::Sender => (SENDERS_OID, "sender"),
        };
        let removed: Vec<NcOid> = self
            .monitors(kind)
            .filter(|(_, key)| !streams.iter().any(|(it, ..)| it == key))
            .map(|(oid, _)| oid)
            .collect();
        if !removed.is_empty() {
            self.objects.retain(|oid, _| !removed.contains(oid));
            if let Some(block) = self.objects.get_mut(&block) {
                block.members.retain(|oid| !removed.contains(oid));
            }
            self.update_members(block);
        }
        for (key, id, label, running) in streams {
            let description = format!("Monitors {noun} '{label}'");
            let known = self.monitors(kind).find(|(_, it)| *it == key);
            let oid = match known {
                Some((oid, _)) => oid,
                None => self.add_monitor(kind, key, id, block, noun, &description, now),
            };
            let Some(it) = self.objects.get_mut(&oid) else {
                continue;
            };
            if it.description != description {
                it.description = description;
                self.update_members(block);
            }
            self.update_monitor(oid, |monitor| {
                if running == monitor.is_active() {
                    return;
                }
                if running {
                    monitor.activate(now);
                } else {
                    monitor.deactivate(now);
                }
            });
            if known.is_none()
                && let Some(status) = status_of(statuses, kind, key)
            {
                self.update_monitor(oid, |monitor| {
                    monitor.observe(status, &statuses.synchronization, now)
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_monitor(
        &mut self,
        kind: MonitorKind,
        key: StreamKey,
        id: Uuid,
        block: NcOid,
        noun: &str,
        description: &str,
        now: Instant,
    ) -> NcOid {
        let oid = self.next_oid;
        self.next_oid += 1;
        // the properties of both classes have the same ids
        let (class, resource, auto_reset) = match kind {
            MonitorKind::Receiver => (
                nc_receiver_monitor::CLASS_ID,
                NcTouchpointResourceNmosType::Receiver,
                nc_receiver_monitor::properties::AUTO_RESET_COUNTERS_AND_MESSAGES,
            ),
            MonitorKind::Sender => (
                nc_sender_monitor::CLASS_ID,
                NcTouchpointResourceNmosType::Sender,
                nc_sender_monitor::properties::AUTO_RESET_COUNTERS_AND_MESSAGES,
            ),
        };
        let delay = nc_status_monitor::properties::STATUS_REPORTING_DELAY;
        let constraints = NcPropertyConstraints::Number(NcPropertyConstraintsNumber {
            property_id: delay,
            default_value: Some(json!(DEFAULT_STATUS_REPORTING_DELAY)),
            maximum: Some(MAX_STATUS_REPORTING_DELAY.into()),
            minimum: Some(0.into()),
            step: Some(1.into()),
            extensions: Default::default(),
        });
        let mut properties = vec![
            (nc_worker::properties::ENABLED, json!(true)),
            (delay, json!(DEFAULT_STATUS_REPORTING_DELAY)),
            (auto_reset, json!(true)),
            (
                object::TOUCHPOINTS,
                json!([NcTouchpoint::nmos(resource, id)]),
            ),
            (object::RUNTIME_PROPERTY_CONSTRAINTS, json!([constraints])),
        ];
        let monitor = Monitor::new(kind, Duration::ZERO, true);
        properties.extend(monitor.properties());
        self.insert(
            oid,
            Some(block),
            &format!("{noun}-{key}"),
            class,
            description,
            properties,
        );
        if let Some(it) = self.objects.get_mut(&oid) {
            it.monitor = Some(StreamMonitor { kind, key, monitor });
        }
        self.apply_monitor_settings(oid, now);
        oid
    }

    /// Hand the writable properties of a monitor over to it.
    fn apply_monitor_settings(&mut self, oid: NcOid, now: Instant) {
        let Some(it) = self.objects.get_mut(&oid) else {
            return;
        };
        let delay = it.properties[&nc_status_monitor::properties::STATUS_REPORTING_DELAY]
            .as_u64()
            .unwrap_or(DEFAULT_STATUS_REPORTING_DELAY.into());
        let auto_reset = it.properties
            [&nc_receiver_monitor::properties::AUTO_RESET_COUNTERS_AND_MESSAGES]
            != false;
        self.update_monitor(oid, |monitor| {
            monitor.set_auto_reset(auto_reset);
            monitor.set_delay(Duration::from_secs(delay), now);
        });
    }

    fn monitors(&self, kind: MonitorKind) -> impl Iterator<Item = (NcOid, StreamKey)> + '_ {
        self.objects.iter().filter_map(move |(oid, it)| {
            let monitor = it.monitor.as_ref().filter(|it| it.kind == kind)?;
            Some((*oid, monitor.key))
        })
    }

    /// Change a monitor and take over its properties.
    fn update_monitor(&mut self, oid: NcOid, update: impl FnOnce(&mut Monitor)) {
        let Some(it) = self
            .objects
            .get_mut(&oid)
            .and_then(|it| it.monitor.as_mut())
        else {
            return;
        };
        update(&mut it.monitor);
        for (id, value) in it.monitor.properties() {
            self.set_value(oid, id, value);
        }
    }

    /// Set the value of a property and tell controllers if it changed.
    fn set_value(&mut self, oid: NcOid, id: NcPropertyId, value: Value) {
        let Some(it) = self.objects.get_mut(&oid) else {
            return;
        };
        if it.properties.get(&id) == Some(&value) {
            return;
        }
        it.properties.insert(id, value.clone());
        self.notifications.push(Notification::property_changed(
            oid,
            NcPropertyChangedEventData::value_changed(id, value),
        ));
    }

    pub fn set_statuses(&mut self, statuses: &StreamStatuses, now: Instant) {
        for kind in [MonitorKind::Receiver, MonitorKind::Sender] {
            for (oid, key) in self.monitors(kind).collect::<Vec<_>>() {
                if let Some(status) = status_of(statuses, kind, key) {
                    self.update_monitor(oid, |monitor| {
                        monitor.observe(status, &statuses.synchronization, now)
                    });
                }
            }
        }
    }

    /// A running stream was activated again.
    pub fn activated(&mut self, kind: MonitorKind, key: StreamKey, now: Instant) {
        let oid = self.monitors(kind).find(|(_, it)| *it == key);
        if let Some((oid, _)) = oid {
            self.update_monitor(oid, |monitor| {
                if monitor.is_active() {
                    monitor.activate(now);
                }
            });
        }
    }

    /// Report the statuses that are due by now.
    pub fn advance(&mut self, now: Instant) {
        for kind in [MonitorKind::Receiver, MonitorKind::Sender] {
            for (oid, _) in self.monitors(kind).collect::<Vec<_>>() {
                self.update_monitor(oid, |monitor| monitor.advance(now));
            }
        }
    }

    /// When [`advance`](Self::advance) has to be called next.
    pub fn due(&self) -> Option<Instant> {
        self.objects
            .values()
            .filter_map(|it| it.monitor.as_ref()?.monitor.due())
            .min()
    }

    fn descriptor(&self, oid: NcOid) -> Option<NcBlockMemberDescriptor> {
        let it = self.objects.get(&oid)?;
        Some(NcBlockMemberDescriptor {
            description: Some(it.description.clone()),
            role: it.role().to_owned(),
            oid,
            constant_oid: it.properties[&object::CONSTANT_OID] == true,
            class_id: it.class.clone(),
            user_label: it.properties[&object::USER_LABEL]
                .as_str()
                .map(str::to_owned),
            owner: it.oid_property(object::OWNER)?,
            extensions: Default::default(),
        })
    }

    fn update_members(&mut self, block: NcOid) {
        let Some(it) = self.objects.get(&block) else {
            return;
        };
        let members: Vec<_> = it
            .members
            .iter()
            .filter_map(|it| self.descriptor(*it))
            .collect();
        self.set_value(block, nc_block::properties::MEMBERS, json!(members));
    }

    /// The members of a block, those of nested blocks after their block.
    fn members(&self, block: &Object, recurse: bool) -> Vec<NcBlockMemberDescriptor> {
        let mut members = Vec::new();
        for oid in &block.members {
            members.extend(self.descriptor(*oid));
            if recurse && let Some(it) = self.objects.get(oid) {
                members.extend(self.members(it, true));
            }
        }
        members
    }

    pub fn execute(&mut self, command: &Command, now: Instant) -> NcMethodResult {
        self.try_execute(command, now)
            .unwrap_or_else(|(status, message)| NcMethodResult::error(status, message))
    }

    fn try_execute(&mut self, command: &Command, now: Instant) -> CommandResult {
        use nc_block::*;
        use nc_class_manager::{GetControlClass, GetDatatype};
        use nc_object::*;

        let Some(it) = self.objects.get(&command.oid) else {
            return failure(
                NcMethodStatus::BadOid,
                format!("There is no object {}", command.oid),
            );
        };
        let method = command.method_id;
        let class = &self.full_classes[&it.class];
        if !class.methods.iter().any(|it| it.id == method) {
            return failure(
                NcMethodStatus::MethodNotImplemented,
                format!("{} has no method {method}", class.name),
            );
        }
        // the ids of methods are only unique within a class
        if method.level == 1 {
            return match method {
                Get::ID => {
                    let id = arguments::<Get>(command)?.id;
                    self.property(it, id)?;
                    value(&it.properties[&id])
                }
                Set::ID => {
                    let Set { id, value } = arguments(command)?;
                    self.set(command.oid, id, value, now)
                }
                GetSequenceItem::ID => {
                    let GetSequenceItem { id, index } = arguments(command)?;
                    let sequence = self.sequence(it, id)?.map_or(&[][..], Vec::as_slice);
                    match sequence.get(index as usize) {
                        Some(item) => value(item),
                        None => failure(
                            NcMethodStatus::IndexOutOfBounds,
                            format!("Property {id} has {} items", sequence.len()),
                        ),
                    }
                }
                GetSequenceLength::ID => {
                    let id = arguments::<GetSequenceLength>(command)?.id;
                    value(&self.sequence(it, id)?.map(Vec::len))
                }
                SetSequenceItem::ID => {
                    self.immutable_sequence(it, arguments::<SetSequenceItem>(command)?.id)
                }
                AddSequenceItem::ID => {
                    self.immutable_sequence(it, arguments::<AddSequenceItem>(command)?.id)
                }
                RemoveSequenceItem::ID => {
                    self.immutable_sequence(it, arguments::<RemoveSequenceItem>(command)?.id)
                }
                _ => not_implemented(),
            };
        }
        if it.class == nc_block::CLASS_ID {
            return match method {
                GetMemberDescriptors::ID => {
                    let recurse = arguments::<GetMemberDescriptors>(command)?.recurse;
                    value(&self.members(it, recurse))
                }
                FindMembersByPath::ID => {
                    let path = arguments::<FindMembersByPath>(command)?.path;
                    value(&self.find_by_path(it, &path))
                }
                FindMembersByRole::ID => {
                    let query: FindMembersByRole = arguments(command)?;
                    value(&find_by_role(self.members(it, query.recurse), &query))
                }
                FindMembersByClassId::ID => {
                    let query: FindMembersByClassId = arguments(command)?;
                    let mut members = self.members(it, query.recurse);
                    members.retain(|it| {
                        it.class_id == query.class_id
                            || query.include_derived
                                && it.class_id.is_or_derives_from(&query.class_id)
                    });
                    value(&members)
                }
                _ => not_implemented(),
            };
        }
        if it.class == nc_class_manager::CLASS_ID {
            return match method {
                GetControlClass::ID => {
                    let query: GetControlClass = arguments(command)?;
                    let class = if query.include_inherited {
                        self.full_classes.get(&query.class_id)
                    } else {
                        self.classes.iter().find(|it| it.class_id == query.class_id)
                    };
                    match class {
                        Some(class) => value(class),
                        None => failure(
                            NcMethodStatus::ParameterError,
                            format!("There is no class {}", query.class_id),
                        ),
                    }
                }
                GetDatatype::ID => {
                    let query: GetDatatype = arguments(command)?;
                    let datatype = self.datatypes.iter().find(|it| it.name == query.name);
                    let datatype = if query.include_inherited {
                        datatype.and_then(|it| it.with_inherited(&self.datatypes))
                    } else {
                        datatype.cloned()
                    };
                    match datatype {
                        Some(datatype) => value(&datatype),
                        None => failure(
                            NcMethodStatus::ParameterError,
                            format!("There is no datatype {}", query.name),
                        ),
                    }
                }
                _ => not_implemented(),
            };
        }
        let Some(StreamMonitor { kind, monitor, .. }) = &it.monitor else {
            return not_implemented();
        };
        let reset = match (kind, method) {
            (MonitorKind::Receiver, nc_receiver_monitor::GetLostPacketCounters::ID) => {
                return value(&monitor.counters(CounterKind::Lost));
            }
            (MonitorKind::Receiver, nc_receiver_monitor::GetLatePacketCounters::ID) => {
                return value(&monitor.counters(CounterKind::Late));
            }
            (MonitorKind::Sender, nc_sender_monitor::GetTransmissionErrorCounters::ID) => {
                return value(&monitor.counters(CounterKind::TransmissionError));
            }
            (MonitorKind::Receiver, nc_receiver_monitor::ResetCountersAndMessages::ID) => true,
            (MonitorKind::Sender, nc_sender_monitor::ResetCountersAndMessages::ID) => true,
            _ => false,
        };
        if !reset {
            return not_implemented();
        }
        self.update_monitor(command.oid, Monitor::reset);
        Ok(NcMethodResult::ok())
    }

    fn property(&self, it: &Object, id: NcPropertyId) -> Result<&NcPropertyDescriptor, Failure> {
        let class = &self.full_classes[&it.class];
        match class.properties.iter().find(|it| it.id == id) {
            Some(property) => Ok(property),
            None => failure(
                NcMethodStatus::PropertyNotImplemented,
                format!("{} has no property {id}", class.name),
            ),
        }
    }

    /// The items of a sequence, `None` if it is null.
    fn sequence<'a>(
        &self,
        it: &'a Object,
        id: NcPropertyId,
    ) -> Result<Option<&'a Vec<Value>>, Failure> {
        let property = self.property(it, id)?;
        if !property.is_sequence {
            return failure(
                NcMethodStatus::InvalidRequest,
                format!("{} is no sequence", property.name),
            );
        }
        Ok(it.properties[&id].as_array())
    }

    /// No sequence of the model can be changed.
    fn immutable_sequence(&self, it: &Object, id: NcPropertyId) -> CommandResult {
        self.sequence(it, id)?;
        failure(
            NcMethodStatus::Readonly,
            format!("Property {id} is read-only"),
        )
    }

    fn check(
        &self,
        it: &Object,
        property: &NcPropertyDescriptor,
        value: &Value,
    ) -> Result<(), Failure> {
        if property.is_read_only {
            return failure(
                NcMethodStatus::Readonly,
                format!("{} is read-only", property.name),
            );
        }
        // has no meaning for monitors, the only workers there are
        if property.id == nc_worker::properties::ENABLED {
            return failure(
                NcMethodStatus::InvalidRequest,
                "Monitors are always enabled",
            );
        }
        let constraints: Vec<NcPropertyConstraints> =
            serde_json::from_value(it.properties[&object::RUNTIME_PROPERTY_CONSTRAINTS].clone())
                .unwrap_or_default();
        property
            .check_value(value, &constraints, &self.datatypes)
            .map_err(|e| (NcMethodStatus::ParameterError, e.to_string()))
    }

    fn set(&mut self, oid: NcOid, id: NcPropertyId, value: Value, now: Instant) -> CommandResult {
        let it = &self.objects[&oid];
        self.check(it, self.property(it, id)?, &value)?;
        let owner = it.oid_property(object::OWNER);
        let is_monitor = it.monitor.is_some();
        self.settings.set(&it.path.clone(), id, value.clone());
        self.set_value(oid, id, value);
        if is_monitor {
            self.apply_monitor_settings(oid, now);
        }
        if id == object::USER_LABEL
            && let Some(owner) = owner
        {
            self.update_members(owner);
        }
        Ok(NcMethodResult::ok())
    }

    fn find_by_path(&self, block: &Object, path: &[String]) -> Vec<NcBlockMemberDescriptor> {
        let mut block = block;
        let mut found = None;
        for role in path {
            let member = block.members.iter().find_map(|oid| {
                Some((*oid, self.objects.get(oid).filter(|it| it.role() == role)?))
            });
            let Some((oid, it)) = member else {
                return vec![];
            };
            found = Some(oid);
            block = it;
        }
        found
            .and_then(|it| self.descriptor(it))
            .into_iter()
            .collect()
    }
}

fn not_implemented() -> CommandResult {
    failure(
        NcMethodStatus::MethodNotImplemented,
        "The method is not implemented",
    )
}

fn status_of(
    statuses: &StreamStatuses,
    kind: MonitorKind,
    key: StreamKey,
) -> Option<&StreamStatus> {
    match kind {
        MonitorKind::Receiver => statuses.receivers.get(&key),
        MonitorKind::Sender => statuses.senders.get(&key),
    }
}

fn find_by_role(
    mut members: Vec<NcBlockMemberDescriptor>,
    query: &nc_block::FindMembersByRole,
) -> Vec<NcBlockMemberDescriptor> {
    let fold = |role: &str| {
        if query.case_sensitive {
            role.to_owned()
        } else {
            role.to_lowercase()
        }
    };
    let wanted = fold(&query.role);
    members.retain(|it| {
        let role = fold(&it.role);
        if query.match_whole_string {
            role == wanted
        } else {
            role.contains(&wanted)
        }
    });
    members
}
