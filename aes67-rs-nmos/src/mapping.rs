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

//! IS-08 v1.0: the routing matrix between streams and the audio device as inputs and outputs whose
//! channels can be mapped.
//!
//! Names are from the matrix' point of view: what goes into it, the receivers and the outputs of the
//! audio device, are IS-08 inputs. What comes out of it, the inputs of the audio device and the
//! senders, are IS-08 outputs. Receivers can only be mapped to the device, and only the device to
//! senders.

use crate::{
    core::{ApiError, Core},
    description::{NodeDescription, ReceiverChannel},
    ids::{self, StreamKey},
    tai::TaiTime,
};
use axum::http::StatusCode;
use nmos_rs::{
    common::{Activation, ActivationMode},
    is_08::v1_0::{
        Channel, Input, InputCaps, InputChannel, Io, MapActivation, MapActivationRequest,
        MapActivations, MapEntries, MapEntry, Output, OutputCaps, Parent, Properties,
    },
};
use std::{collections::BTreeMap, sync::Arc};
use tokio::task::JoinHandle;
use tracing::{info, warn};
use uuid::Uuid;

pub const MAPPING_API_VERSION: &str = "v1.0";

/// The IS-08 input with the audio applications play to the audio device.
const DEVICE_OUTPUTS: &str = "device-outputs";
/// The IS-08 output with the audio applications record from the audio device.
const DEVICE_INPUTS: &str = "device-inputs";

/// Changes of the routing. Channels that are not mentioned stay as they are.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutingChange {
    /// The new source of inputs of the audio device, `None` for silence.
    pub device_inputs: BTreeMap<usize, Option<ReceiverChannel>>,
    /// The output of the audio device that channels of senders take, `None` for silence.
    pub senders: BTreeMap<StreamKey, BTreeMap<usize, Option<usize>>>,
}

fn receiver_input(key: StreamKey) -> String {
    format!("receiver-{key}")
}

fn sender_output(key: StreamKey) -> String {
    format!("sender-{key}")
}

fn channels(labels: impl IntoIterator<Item = String>) -> Vec<Channel> {
    labels
        .into_iter()
        .map(|label| Channel {
            label,
            ..Channel::default()
        })
        .collect()
}

fn properties(name: &str, description: &str) -> Properties {
    Properties {
        name: name.to_owned(),
        description: description.to_owned(),
        ..Properties::default()
    }
}

/// Everything that can be mapped.
pub(crate) fn io(description: &NodeDescription) -> Io {
    let device = &description.device;
    let mut io = Io::default();

    // IS-08 wants at least one channel
    if device.outputs > 0 {
        io.inputs.insert(
            DEVICE_OUTPUTS.to_owned(),
            Input {
                properties: properties(
                    "Device Outputs",
                    "What applications play to the audio device",
                ),
                parent: Parent::None,
                channels: channels((1..=device.outputs).map(|i| format!("Output {i}"))),
                caps: InputCaps::default(),
            },
        );
    }
    for receiver in &description.receivers {
        if receiver.channel_labels.is_empty() {
            continue;
        }
        io.inputs.insert(
            receiver_input(receiver.key),
            Input {
                properties: properties(&receiver.label, "Receiver"),
                parent: Parent::Receiver(ids::receiver_id(&description.seed, receiver.key)),
                channels: channels(receiver.channel_labels.iter().cloned()),
                caps: InputCaps::default(),
            },
        );
    }

    let routable = |inputs: Vec<String>| OutputCaps {
        routable_inputs: Some(inputs.into_iter().map(Some).chain([None]).collect()),
        ..OutputCaps::default()
    };
    if !device.inputs.is_empty() {
        let receivers = io.inputs.keys().filter(|id| *id != DEVICE_OUTPUTS);
        let caps = routable(receivers.cloned().collect());
        io.outputs.insert(
            DEVICE_INPUTS.to_owned(),
            Output {
                properties: properties(
                    "Device Inputs",
                    "What applications record from the audio device",
                ),
                source_id: None,
                channels: channels((1..=device.inputs.len()).map(|i| format!("Input {i}"))),
                caps,
            },
        );
    }
    for sender in &description.senders {
        if sender.channel_labels.is_empty() {
            continue;
        }
        let device_outputs = io.inputs.keys().filter(|id| *id == DEVICE_OUTPUTS);
        let caps = routable(device_outputs.cloned().collect());
        io.outputs.insert(
            sender_output(sender.key),
            Output {
                properties: properties(&sender.label, "Sender"),
                source_id: Some(ids::source_id(&description.seed, sender.key)),
                channels: channels(sender.channel_labels.iter().cloned()),
                caps,
            },
        );
    }
    io
}

/// What is mapped at the moment. Channels whose source does not exist (anymore) are silent.
pub(crate) fn active_map(description: &NodeDescription) -> MapEntries {
    let device = &description.device;
    let mut map = MapEntries::new();

    if !device.inputs.is_empty() {
        let exists = |source: &ReceiverChannel| {
            description
                .receivers
                .iter()
                .any(|r| r.key == source.receiver && source.channel < r.channel_labels.len())
        };
        let entries = device.inputs.iter().map(|source| match source {
            Some(source) if exists(source) => {
                MapEntry::routed(receiver_input(source.receiver), source.channel as u32)
            }
            _ => MapEntry::unrouted(),
        });
        map.insert(DEVICE_INPUTS.to_owned(), (0..).zip(entries).collect());
    }

    for sender in &description.senders {
        if sender.channel_labels.is_empty() {
            continue;
        }
        let entries = (0..sender.channel_labels.len()).map(|channel| {
            match sender.device_outputs.get(channel) {
                Some(Some(output)) if *output < device.outputs => {
                    MapEntry::routed(DEVICE_OUTPUTS, *output as u32)
                }
                _ => MapEntry::unrouted(),
            }
        });
        map.insert(sender_output(sender.key), (0..).zip(entries).collect());
    }
    map
}

/// What changed in the active map between two descriptions: whether anything did, and the sources of
/// the senders affected. Inputs and outputs that were added or removed don't count.
pub(crate) fn changed_sources(old: &NodeDescription, new: &NodeDescription) -> (bool, Vec<Uuid>) {
    let old = active_map(old);
    let map = active_map(new);
    let changed = |id: &str| old.get(id).is_some_and(|it| Some(it) != map.get(id));
    let sources: Vec<Uuid> = new
        .senders
        .iter()
        .filter(|sender| changed(&sender_output(sender.key)))
        .map(|sender| ids::source_id(&new.seed, sender.key))
        .collect();
    (
        !sources.is_empty() || (map.contains_key(DEVICE_INPUTS) && changed(DEVICE_INPUTS)),
        sources,
    )
}

/// Translate changes of the map that passed the check against the constraints.
fn routing_change(description: &NodeDescription, action: &MapEntries) -> RoutingChange {
    let mut change = RoutingChange::default();
    if let Some(entries) = action.get(DEVICE_INPUTS) {
        for (&channel, entry) in entries {
            let source = entry.source.as_ref().and_then(|source| {
                let receiver = description
                    .receivers
                    .iter()
                    .find(|r| receiver_input(r.key) == source.input)?;
                Some(ReceiverChannel {
                    receiver: receiver.key,
                    channel: source.channel_index as usize,
                })
            });
            change.device_inputs.insert(channel as usize, source);
        }
    }
    for sender in &description.senders {
        if let Some(entries) = action.get(&sender_output(sender.key)) {
            let outputs = entries
                .iter()
                .map(|(&channel, entry)| {
                    let output = entry.source.as_ref().map(|it| it.channel_index as usize);
                    (channel as usize, output)
                })
                .collect();
            change.senders.insert(sender.key, outputs);
        }
    }
    change
}

/// Whether `map` is what `action` asks for, wherever it asks for anything.
fn shows(map: &MapEntries, action: &MapEntries) -> bool {
    action.iter().all(|(output, entries)| {
        entries.iter().all(|(channel, entry)| {
            map.get(output)
                .and_then(|it| it.get(channel))
                .is_some_and(|it| it.source == entry.source)
        })
    })
}

struct Pending {
    activation: MapActivation,
    task: JoinHandle<()>,
}

/// The activations of the map.
#[derive(Default)]
pub(crate) struct Mapping {
    pending: BTreeMap<String, Pending>,
    /// The last activation that was carried out.
    last: Activation,
}

impl Mapping {
    /// Drop everything from the pending activations that no longer exists.
    fn follow(&mut self, io: &Io) {
        let source_exists = |source: &InputChannel| {
            io.inputs
                .get(&source.input)
                .is_some_and(|it| (source.channel_index as usize) < it.channels.len())
        };
        self.pending.retain(|id, pending| {
            let action = &mut pending.activation.action;
            // an activation that never asked for anything has nothing to lose
            if action.is_empty() {
                return true;
            }
            action.retain(|output, entries| {
                let channels = io.outputs.get(output).map_or(0, |it| it.channels.len());
                entries.retain(|channel, entry| {
                    (*channel as usize) < channels
                        && entry.source.as_ref().is_none_or(source_exists)
                });
                !entries.is_empty()
            });
            if action.is_empty() {
                info!(
                    "Cancelling mapping activation {id}, nothing it would change exists anymore."
                );
                pending.task.abort();
            }
            !action.is_empty()
        });
    }
}

impl Core {
    /// Make the pending activations agree with the description, `None` while NMOS is disabled.
    pub async fn sync_mapping(&self, description: Option<&NodeDescription>) {
        let io = description.map(io).unwrap_or_default();
        let mut mapping = self.mapping.lock().await;
        mapping.follow(&io);
        if description.is_none() {
            for (_, pending) in std::mem::take(&mut mapping.pending) {
                pending.task.abort();
            }
        }
    }

    /// The activation carried out last and the current map.
    pub async fn active_mapping(&self) -> Result<(Activation, MapEntries), ApiError> {
        let _idle = self.mapping_idle.lock().await;
        let mapping = self.mapping.lock().await;
        Ok((mapping.last, self.read(|d, _| active_map(d))?))
    }

    pub async fn pending_mappings(&self) -> Result<MapActivations, ApiError> {
        self.read(|_, _| ())?;
        let _idle = self.mapping_idle.lock().await;
        let mapping = self.mapping.lock().await;
        let pending = mapping.pending.iter();
        Ok(pending
            .map(|(id, it)| (id.clone(), it.activation.clone()))
            .collect())
    }

    pub async fn cancel_mapping(&self, id: &str) -> Result<(), ApiError> {
        self.read(|_, _| ())?;
        let mut mapping = self.mapping.lock().await;
        let pending = mapping.pending.remove(id).ok_or_else(ApiError::not_found)?;
        pending.task.abort();
        Ok(())
    }

    /// Carry out or schedule changes of the map. Responds with the status and the body.
    pub async fn activate_mapping(
        self: &Arc<Self>,
        request: MapActivationRequest,
    ) -> Result<(StatusCode, MapActivations), ApiError> {
        let _idle = self.mapping_idle.lock().await;
        let mut mapping = self.mapping.lock().await;
        self.check_mapping(&request)?;
        let locked = |output: &&String| {
            let mut pending = mapping.pending.values();
            pending.any(|it| it.activation.action.contains_key(*output))
        };
        if let Some(output) = request.action.keys().find(locked) {
            return Err(ApiError::new(
                StatusCode::LOCKED,
                format!("A scheduled activation is pending for output '{output}'"),
            ));
        }

        let id = Uuid::new_v4().to_string();
        let mode = request.activation.mode;
        let (status, activation) = match mode {
            ActivationMode::Immediate => {
                drop(mapping);
                let applied = self.apply_mapping(&request).await.map_err(|e| {
                    ApiError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Activation failed: {e}"),
                    )
                })?;
                let activation = Activation {
                    mode: Some(mode),
                    requested_time: None,
                    activation_time: Some(applied.into()),
                };
                self.mapping.lock().await.last = activation;
                (StatusCode::OK, activation)
            }
            ActivationMode::ScheduledAbsolute | ActivationMode::ScheduledRelative => {
                let requested = request.activation.requested_time.ok_or_else(|| {
                    ApiError::new(
                        StatusCode::BAD_REQUEST,
                        "A scheduled activation needs a requested_time",
                    )
                })?;
                let at = match mode {
                    ActivationMode::ScheduledRelative => {
                        TaiTime::now().plus(TaiTime::from(requested).as_duration())
                    }
                    _ => requested.into(),
                };
                let activation = Activation {
                    mode: Some(mode),
                    requested_time: Some(requested),
                    activation_time: Some(at.into()),
                };
                let (core, task_id) = (self.clone(), id.clone());
                // it has to wait for `mapping_idle`, so it can't run before it is stored
                let task = tokio::spawn(async move {
                    tokio::time::sleep(at.remaining()).await;
                    core.run_scheduled_mapping(&task_id).await;
                });
                mapping.pending.insert(
                    id.clone(),
                    Pending {
                        activation: MapActivation {
                            activation,
                            action: request.action.clone(),
                            extensions: Default::default(),
                        },
                        task,
                    },
                );
                (StatusCode::ACCEPTED, activation)
            }
        };
        let response = MapActivation {
            activation,
            action: request.action,
            extensions: Default::default(),
        };
        Ok((status, MapActivations::from([(id, response)])))
    }

    async fn run_scheduled_mapping(&self, id: &str) {
        let _idle = self.mapping_idle.lock().await;
        let pending = self.mapping.lock().await.pending.remove(id);
        let Some(Pending { activation, .. }) = pending else {
            return;
        };
        info!("Carrying out the scheduled mapping activation {id} …");
        let request = MapActivationRequest::new(
            nmos_rs::is_08::v1_0::ActivationRequest::immediate(),
            activation.action,
        );
        // what can be mapped may have changed since it was requested
        let result = match self.check_mapping(&request) {
            Ok(()) => self.apply_mapping(&request).await,
            Err(e) => Err(e.message),
        };
        match result {
            Ok(applied) => {
                self.mapping.lock().await.last = Activation {
                    activation_time: Some(applied.into()),
                    ..activation.activation
                }
            }
            Err(e) => warn!("The scheduled mapping activation {id} failed: {e}"),
        }
    }

    fn check_mapping(&self, request: &MapActivationRequest) -> Result<(), ApiError> {
        self.read(|d, _| request.check_constraints(&io(d), &active_map(d)))?
            .map_err(|e| ApiError::new(StatusCode::BAD_REQUEST, e.to_string()))
    }

    /// Hand the changes to the backend and wait until the description shows them. Returns when they took
    /// effect.
    async fn apply_mapping(&self, request: &MapActivationRequest) -> Result<TaiTime, String> {
        let change = self
            .read(|d, _| routing_change(d, &request.action))
            .map_err(|e| e.message)?;
        self.backend.change_routing(change).await?;
        let applied = TaiTime::now();
        self.wait_for("the new channel mapping", |d| {
            shows(&active_map(d), &request.action)
        })
        .await;
        Ok(applied)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        core::test::{TestBackend, core},
        model::{Kind, test::description},
    };
    use nmos_rs::is_08::v1_0::ActivationRequest;
    use std::time::Duration;

    const RECEIVER: &str = "receiver-2";
    const SENDER: &str = "sender-1";

    fn action(output: &str, channel: u32, entry: MapEntry) -> MapEntries {
        MapEntries::from([(output.to_owned(), BTreeMap::from([(channel, entry)]))])
    }

    fn immediate(action: MapEntries) -> MapActivationRequest {
        MapActivationRequest::new(ActivationRequest::immediate(), action)
    }

    fn after(secs: u64, action: MapEntries) -> MapActivationRequest {
        let time = TaiTime { secs, nanos: 0 };
        MapActivationRequest::new(ActivationRequest::after(time.into()), action)
    }

    fn changes(backend: &TestBackend) -> Vec<RoutingChange> {
        backend.routing_changes.lock().unwrap().clone()
    }

    async fn let_tasks_run() {
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn streams_and_device_are_inputs_and_outputs() {
        let description = description();
        let io = io(&description);
        assert_eq!(
            io.inputs.keys().collect::<Vec<_>>(),
            [DEVICE_OUTPUTS, RECEIVER]
        );
        assert_eq!(
            io.outputs.keys().collect::<Vec<_>>(),
            [DEVICE_INPUTS, SENDER]
        );
        assert_eq!(
            io.inputs[RECEIVER].parent,
            Parent::Receiver(ids::receiver_id(&description.seed, 2))
        );
        assert_eq!(
            io.outputs[SENDER].source_id,
            Some(ids::source_id(&description.seed, 1))
        );
        assert_eq!(io.outputs[SENDER].channels[1].label, "R");
        assert_eq!(
            io.outputs[DEVICE_INPUTS].caps.routable_inputs,
            Some(vec![Some(RECEIVER.to_owned()), None])
        );
        assert_eq!(
            io.outputs[SENDER].caps.routable_inputs,
            Some(vec![Some(DEVICE_OUTPUTS.to_owned()), None])
        );
    }

    #[test]
    fn map_shows_only_what_exists() {
        let mut description = description();
        let map = active_map(&description);
        assert_eq!(map[DEVICE_INPUTS].len(), 4);
        assert_eq!(map[DEVICE_INPUTS][&1], MapEntry::routed(RECEIVER, 1));
        assert_eq!(map[DEVICE_INPUTS][&2], MapEntry::unrouted());
        assert_eq!(map[SENDER][&0], MapEntry::routed(DEVICE_OUTPUTS, 0));

        // a sender that was never started has no patch yet, a receiver may have lost a channel, and the
        // device an output
        description.receivers[0].channel_labels.truncate(1);
        description.senders[0].device_outputs = vec![Some(9)];
        let map = active_map(&description);
        assert_eq!(map[DEVICE_INPUTS][&0], MapEntry::routed(RECEIVER, 0));
        assert_eq!(map[DEVICE_INPUTS][&1], MapEntry::unrouted());
        assert_eq!(map[SENDER].len(), 2);
        assert!(map[SENDER].values().all(|it| it.source.is_none()));
    }

    #[tokio::test]
    async fn immediate_activation_changes_only_what_it_names() {
        let (core, backend) = core().await;
        let mut request = immediate(action(DEVICE_INPUTS, 3, MapEntry::routed(RECEIVER, 1)));
        request
            .action
            .extend(action(SENDER, 1, MapEntry::unrouted()));
        let (status, response) = core.activate_mapping(request.clone()).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        let activation = response.values().next().unwrap();
        assert_eq!(activation.action, request.action);
        assert!(activation.activation.activation_time.is_some());

        let source = ReceiverChannel {
            receiver: 2,
            channel: 1,
        };
        assert_eq!(
            changes(&backend),
            [RoutingChange {
                device_inputs: BTreeMap::from([(3, Some(source))]),
                senders: BTreeMap::from([(1, BTreeMap::from([(1, None)]))]),
            }]
        );
        assert!(core.pending_mappings().await.unwrap().is_empty());
        let (last, _) = core.active_mapping().await.unwrap();
        assert_eq!(last, activation.activation);
    }

    #[tokio::test]
    async fn forbidden_mappings_are_rejected() {
        let (core, backend) = core().await;
        for action in [
            action(DEVICE_INPUTS, 0, MapEntry::routed(DEVICE_OUTPUTS, 0)),
            action(SENDER, 0, MapEntry::routed(RECEIVER, 0)),
            action(SENDER, 0, MapEntry::routed(DEVICE_OUTPUTS, 4)),
            action(SENDER, 2, MapEntry::unrouted()),
            action("sender-9", 0, MapEntry::unrouted()),
        ] {
            let error = core.activate_mapping(immediate(action)).await.unwrap_err();
            assert_eq!(error.status, StatusCode::BAD_REQUEST, "{}", error.message);
        }
        let mut request = after(1, action(SENDER, 0, MapEntry::unrouted()));
        request.activation.requested_time = None;
        let error = core.activate_mapping(request).await.unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert!(changes(&backend).is_empty());
    }

    #[tokio::test]
    async fn failed_activation_is_reported() {
        let (core, backend) = core().await;
        backend
            .fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let request = immediate(action(SENDER, 0, MapEntry::unrouted()));
        let error = core.activate_mapping(request).await.unwrap_err();
        assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
        let (last, _) = core.active_mapping().await.unwrap();
        assert_eq!(last, Activation::default());
    }

    #[tokio::test(start_paused = true)]
    async fn scheduled_activation_locks_its_outputs() {
        let (core, backend) = core().await;
        let request = after(1, action(SENDER, 0, MapEntry::unrouted()));
        let (status, response) = core.activate_mapping(request.clone()).await.unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(core.pending_mappings().await.unwrap(), response);
        let (last, _) = core.active_mapping().await.unwrap();
        assert_eq!(last, Activation::default());

        let other_channel = immediate(action(SENDER, 1, MapEntry::unrouted()));
        let error = core.activate_mapping(other_channel).await.unwrap_err();
        assert_eq!(error.status, StatusCode::LOCKED);
        let other_output = immediate(action(DEVICE_INPUTS, 0, MapEntry::unrouted()));
        core.activate_mapping(other_output).await.unwrap();
        assert_eq!(changes(&backend).len(), 1);

        tokio::time::sleep(Duration::from_millis(1100)).await;
        let_tasks_run().await;
        assert_eq!(changes(&backend).len(), 2);
        assert!(core.pending_mappings().await.unwrap().is_empty());
        let (last, _) = core.active_mapping().await.unwrap();
        assert_eq!(last.mode, Some(ActivationMode::ScheduledRelative));
        core.activate_mapping(request).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn scheduled_activation_can_be_cancelled() {
        let (core, backend) = core().await;
        let request = after(1, action(SENDER, 0, MapEntry::unrouted()));
        let (_, response) = core.activate_mapping(request).await.unwrap();
        let id = response.keys().next().unwrap();
        core.cancel_mapping(id).await.unwrap();
        let error = core.cancel_mapping(id).await.unwrap_err();
        assert_eq!(error.status, StatusCode::NOT_FOUND);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let_tasks_run().await;
        assert!(changes(&backend).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn far_away_activation_stays_pending() {
        let (core, _) = core().await;
        for mode in [
            ActivationMode::ScheduledAbsolute,
            ActivationMode::ScheduledRelative,
        ] {
            let mut request = after(u64::MAX, action(SENDER, 0, MapEntry::unrouted()));
            request.activation.mode = mode;
            let (status, response) = core.activate_mapping(request).await.unwrap();
            assert_eq!(status, StatusCode::ACCEPTED);
            let_tasks_run().await;
            core.cancel_mapping(response.keys().next().unwrap())
                .await
                .unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pending_activations_follow_the_streams() {
        let (core, backend) = core().await;
        let mut both = action(DEVICE_INPUTS, 0, MapEntry::routed(RECEIVER, 1));
        both.extend(action(SENDER, 1, MapEntry::unrouted()));
        core.activate_mapping(after(1, both)).await.unwrap();

        let mut changed = description();
        changed.receivers[0].channel_labels.truncate(1);
        core.set_description(Some(changed.clone())).await;
        let pending = core.pending_mappings().await.unwrap();
        let left = &pending.values().next().unwrap().action;
        assert_eq!(*left, action(SENDER, 1, MapEntry::unrouted()));

        changed.senders.clear();
        core.set_description(Some(changed)).await;
        assert!(core.pending_mappings().await.unwrap().is_empty());

        core.set_description(Some(description())).await;
        let request = after(1, action(SENDER, 1, MapEntry::unrouted()));
        core.activate_mapping(request).await.unwrap();
        core.set_description(None).await;
        core.set_description(Some(description())).await;
        assert!(core.pending_mappings().await.unwrap().is_empty());
        tokio::time::sleep(Duration::from_secs(2)).await;
        let_tasks_run().await;
        assert!(changes(&backend).is_empty());
    }

    #[tokio::test]
    async fn map_changes_give_device_and_source_new_versions() {
        let (core, _) = core().await;
        let versions = || {
            [Kind::Device, Kind::Source, Kind::Receiver].map(|kind| {
                let resources = core.read(|_, registry| registry.list(kind)).unwrap();
                resources[0]["version"].clone()
            })
        };
        let created = versions();

        let mut changed = description();
        changed.device.inputs[0] = None;
        core.set_description(Some(changed.clone())).await;
        let input_changed = versions();
        assert_ne!(input_changed[0], created[0]);
        assert_eq!(input_changed[1..], created[1..]);

        changed.senders[0].device_outputs[0] = Some(3);
        core.set_description(Some(changed)).await;
        let sender_changed = versions();
        assert_ne!(sender_changed[0], input_changed[0]);
        assert_ne!(sender_changed[1], input_changed[1]);
        assert_eq!(sender_changed[2], created[2]);
    }

    /// Descriptions keep coming while an activation waits for the one that shows it.
    #[tokio::test(start_paused = true)]
    async fn descriptions_are_published_during_an_activation() {
        let core = Arc::new(Core::new(Arc::new(TestBackend::default())));
        let mut changed = description();
        core.set_description(Some(changed.clone())).await;
        let output = sender_output(changed.senders[0].key);

        let corec = core.clone();
        let later = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            changed.label = "something else".to_owned();
            corec.set_description(Some(changed.clone())).await;
            tokio::time::sleep(Duration::from_millis(100)).await;
            changed.senders[0].device_outputs[0] = None;
            corec.set_description(Some(changed)).await;
        });
        let start = tokio::time::Instant::now();
        core.activate_mapping(immediate(action(&output, 0, MapEntry::default())))
            .await
            .unwrap();
        let waited = start.elapsed();
        assert!(waited >= Duration::from_millis(200), "{waited:?}");
        assert!(waited < Duration::from_millis(500), "{waited:?}");
        later.await.unwrap();
    }
}
