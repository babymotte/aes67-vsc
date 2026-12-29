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

//! The state of the node: its published resources, and the staged and active parameters of its senders
//! and receivers, which IS-05 changes through the [`ConnectionBackend`].

use crate::{
    connection::{
        Activation, ActivationMode, ActivationPatch, AutoOr, InvalidPatch, ReceiverPatch,
        ReceiverSetup, ReceiverTransportParams, SenderPatch, SenderSetup,
    },
    control::{Control, ControlSettings, MonitorKind},
    description::{LegDescription, NodeDescription},
    ids::{self, StreamKey},
    mapping::{self, Mapping, RoutingChange},
    model::{self, Kind, Registry},
    tai::TaiTime,
};
use axum::http::StatusCode;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, RwLock, RwLockReadGuard},
    time::Duration,
};
use tokio::{
    sync::{Mutex, OwnedMutexGuard, watch},
    task::JoinHandle,
};
use tracing::{debug, info, warn};
use uuid::Uuid;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Carries out IS-05 and IS-08 activations.
pub trait ConnectionBackend: Send + Sync + 'static {
    /// Make the sender `key` send as `request` says, and return the setup it has afterwards, with
    /// everything that was `auto` resolved. The activation in the request and in the result is ignored.
    fn activate_sender(
        &self,
        key: StreamKey,
        request: SenderSetup,
    ) -> BoxFuture<'_, Result<SenderSetup, String>>;

    /// Make the receiver `key` receive as `request` says, and return the setup it has afterwards, see
    /// [`activate_sender`](Self::activate_sender).
    fn activate_receiver(
        &self,
        key: StreamKey,
        request: ReceiverSetup,
    ) -> BoxFuture<'_, Result<ReceiverSetup, String>>;

    /// Change the routing between the streams and the audio device, either all of it or nothing.
    fn change_routing(&self, change: RoutingChange) -> BoxFuture<'_, Result<(), String>>;

    /// The transport parameters a session description gives each of `legs` legs. Legs it doesn't
    /// describe are left out.
    fn parse_receiver_sdp(
        &self,
        sdp: &str,
        legs: usize,
    ) -> Result<Vec<ReceiverTransportParams>, String>;

    /// Keep what controllers have set through the control protocol, for
    /// [`NodeDescription::control_settings`] after a restart.
    fn store_control_settings(
        &self,
        settings: ControlSettings,
    ) -> BoxFuture<'_, Result<(), String>>;
}

/// An error response of the APIs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub status: StatusCode,
    pub message: String,
}

impl ApiError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "No such resource")
    }

    pub fn disabled() -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "NMOS is disabled")
    }
}

impl From<InvalidPatch> for ApiError {
    fn from(value: InvalidPatch) -> Self {
        Self::new(StatusCode::BAD_REQUEST, value.0)
    }
}

/// A sender or a receiver as IS-05 sees it.
pub(crate) struct Connection<E> {
    pub key: StreamKey,
    pub staged: E,
    pub active: E,
    /// The setup last derived from the description, to notice changes made elsewhere, e.g. in the
    /// backend's own user interface.
    derived: E,
    /// The scheduled activation, if one is pending.
    pending: Option<JoinHandle<()>>,
    /// Held while an activation is carried out, see [`Core::idle`].
    idle: Arc<Mutex<()>>,
    /// An activation is being carried out. The description may show any state in between.
    activating: bool,
}

impl<E: Endpoint> Connection<E> {
    /// Take over changes made elsewhere into what is active.
    fn follow(&mut self, derived: E) {
        if self.derived != derived {
            let activation = self.active.activation().clone();
            self.active = derived.clone();
            *self.active.activation_mut() = activation;
            self.derived = derived;
        }
    }
}

pub(crate) trait Endpoint: Clone + Serialize + PartialEq + Send + Sync + 'static {
    type Patch: DeserializeOwned + Send + 'static;
    /// The kind of the IS-04 resource.
    const KIND: Kind;
    const MONITOR: MonitorKind;

    fn activation(&self) -> &Activation;
    fn activation_mut(&mut self) -> &mut Activation;
    fn requested_activation(patch: &Self::Patch) -> Option<&ActivationPatch>;
    fn stage(
        &mut self,
        patch: Self::Patch,
        legs: &[LegDescription],
        backend: &dyn ConnectionBackend,
    ) -> Result<Option<ActivationPatch>, InvalidPatch>;
    fn activate(
        backend: &dyn ConnectionBackend,
        key: StreamKey,
        request: Self,
    ) -> BoxFuture<'_, Result<Self, String>>;
    fn connections(core: &Core) -> &Mutex<HashMap<Uuid, Connection<Self>>>;
    /// The resources of this kind in `description`, with their ids and setups.
    fn derive_all(description: &NodeDescription) -> Vec<(Uuid, StreamKey, Self)>;
    /// The setup without what the backend cannot report: the activation, and the parameters of legs
    /// that are not enabled. Two setups that agree here describe the same state of the stream.
    fn settled(&self) -> Self;
}

impl Endpoint for SenderSetup {
    type Patch = SenderPatch;
    const KIND: Kind = Kind::Sender;
    const MONITOR: MonitorKind = MonitorKind::Sender;

    fn activation(&self) -> &Activation {
        &self.activation
    }

    fn activation_mut(&mut self) -> &mut Activation {
        &mut self.activation
    }

    fn requested_activation(patch: &Self::Patch) -> Option<&ActivationPatch> {
        patch.activation.as_ref()
    }

    fn stage(
        &mut self,
        patch: Self::Patch,
        legs: &[LegDescription],
        _backend: &dyn ConnectionBackend,
    ) -> Result<Option<ActivationPatch>, InvalidPatch> {
        self.apply(patch, legs)
    }

    fn activate(
        backend: &dyn ConnectionBackend,
        key: StreamKey,
        request: Self,
    ) -> BoxFuture<'_, Result<Self, String>> {
        backend.activate_sender(key, request)
    }

    fn connections(core: &Core) -> &Mutex<HashMap<Uuid, Connection<Self>>> {
        &core.senders
    }

    fn derive_all(description: &NodeDescription) -> Vec<(Uuid, StreamKey, Self)> {
        description
            .senders
            .iter()
            .map(|s| {
                (
                    ids::sender_id(&description.seed, s.key),
                    s.key,
                    SenderSetup::derive(description, s),
                )
            })
            .collect()
    }

    fn settled(&self) -> Self {
        let mut it = self.clone();
        it.activation = Activation::default();
        for params in it.transport_params.iter_mut().filter(|p| !p.rtp_enabled) {
            params.destination_ip = AutoOr::Auto;
            params.destination_port = AutoOr::Auto;
        }
        it
    }
}

impl Endpoint for ReceiverSetup {
    type Patch = ReceiverPatch;
    const KIND: Kind = Kind::Receiver;
    const MONITOR: MonitorKind = MonitorKind::Receiver;

    fn activation(&self) -> &Activation {
        &self.activation
    }

    fn activation_mut(&mut self) -> &mut Activation {
        &mut self.activation
    }

    fn requested_activation(patch: &Self::Patch) -> Option<&ActivationPatch> {
        patch.activation.as_ref()
    }

    fn stage(
        &mut self,
        patch: Self::Patch,
        legs: &[LegDescription],
        backend: &dyn ConnectionBackend,
    ) -> Result<Option<ActivationPatch>, InvalidPatch> {
        self.apply(patch, legs, |sdp| {
            backend.parse_receiver_sdp(sdp, legs.len())
        })
    }

    fn activate(
        backend: &dyn ConnectionBackend,
        key: StreamKey,
        request: Self,
    ) -> BoxFuture<'_, Result<Self, String>> {
        backend.activate_receiver(key, request)
    }

    fn connections(core: &Core) -> &Mutex<HashMap<Uuid, Connection<Self>>> {
        &core.receivers
    }

    fn derive_all(description: &NodeDescription) -> Vec<(Uuid, StreamKey, Self)> {
        description
            .receivers
            .iter()
            .map(|r| {
                (
                    ids::receiver_id(&description.seed, r.key),
                    r.key,
                    ReceiverSetup::derive(description, r),
                )
            })
            .collect()
    }

    fn settled(&self) -> Self {
        let mut it = self.clone();
        it.activation = Activation::default();
        if it.transport_file.data.is_none() {
            it.transport_file.kind = None;
        }
        for params in it.transport_params.iter_mut().filter(|p| !p.rtp_enabled) {
            params.source_ip = None;
            params.multicast_ip = None;
            params.destination_port = AutoOr::Auto;
        }
        it
    }
}

#[derive(Default)]
pub(crate) struct Published {
    /// `None` while NMOS is disabled
    pub description: Option<NodeDescription>,
    pub registry: Registry,
}

pub(crate) struct Core {
    published: RwLock<Published>,
    senders: Mutex<HashMap<Uuid, Connection<SenderSetup>>>,
    receivers: Mutex<HashMap<Uuid, Connection<ReceiverSetup>>>,
    pub(crate) mapping: Mutex<Mapping>,
    /// Held while a mapping activation is carried out. Always locked before `mapping`, which must not be
    /// locked meanwhile, see [`Core::set_description`].
    pub(crate) mapping_idle: Mutex<()>,
    pub(crate) control: Control,
    pub(crate) backend: Arc<dyn ConnectionBackend>,
    /// Counts changes of the published resources or the description.
    changes: watch::Sender<u64>,
    /// How long an activation waits for the description to show its result, see [`Core::settle`].
    settle_timeout: Duration,
}

/// How long an activation waits at most for the backend's description to show it.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(2);

impl Core {
    pub fn new(backend: Arc<dyn ConnectionBackend>) -> Self {
        Self {
            published: RwLock::default(),
            senders: Mutex::default(),
            receivers: Mutex::default(),
            mapping: Mutex::default(),
            mapping_idle: Mutex::default(),
            control: Control::new(),
            backend,
            changes: watch::Sender::new(0),
            settle_timeout: SETTLE_TIMEOUT,
        }
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub fn published(&self) -> RwLockReadGuard<'_, Published> {
        self.published.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Read the published state, failing while NMOS is disabled.
    pub fn read<R>(&self, f: impl FnOnce(&NodeDescription, &Registry) -> R) -> Result<R, ApiError> {
        let published = self.published();
        let description = published
            .description
            .as_ref()
            .ok_or_else(ApiError::disabled)?;
        Ok(f(description, &published.registry))
    }

    fn legs(&self) -> Result<Vec<LegDescription>, ApiError> {
        self.read(|d, _| d.legs.clone())
    }

    /// Publish a new description, or stop publishing with `None`.
    pub async fn set_description(&self, description: Option<NodeDescription>) {
        let legs_changed = {
            let mut published = self.published.write().unwrap_or_else(|e| e.into_inner());
            if published.description == description {
                return;
            }
            let legs_changed = published.description.as_ref().map(|d| d.legs.len())
                != description.as_ref().map(|d| d.legs.len());
            match &description {
                Some(d) => {
                    published.registry.update(model::build(d));
                    // IS-08: the versions tell controllers when to look at the channel mapping again
                    if let Some(old) = &published.description {
                        let (changed, sources) = mapping::changed_sources(old, d);
                        if changed {
                            let device = ids::device_id(&d.seed);
                            published.registry.touch(Kind::Device, &device);
                        }
                        for source in sources {
                            published.registry.touch(Kind::Source, &source);
                        }
                    }
                }
                None => published.registry.clear(),
            }
            published.description = description.clone();
            if let Some(description) = &description {
                self.control.set_description(description);
            }
            legs_changed
        };
        // Nothing below may wait for an activation to complete: activations wait for descriptions, see
        // `settle`, and the next one is only published once this returns.
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
        self.sync::<SenderSetup>(description.as_ref(), legs_changed)
            .await;
        self.sync::<ReceiverSetup>(description.as_ref(), legs_changed)
            .await;
        self.sync_mapping(description.as_ref()).await;
    }

    /// An activation changes the IS-04 resource, even if it leaves everything as it was.
    fn activated<E: Endpoint>(&self, id: &Uuid, key: StreamKey) {
        self.control.activated(E::MONITOR, key);
        let touched = self
            .published
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .registry
            .touch(E::KIND, id);
        if touched {
            self.changes.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    /// Wait until the published description shows the result of an activation of stream `key`, so that
    /// everything derived from it (IS-04 resources, the transport file) agrees with what is active
    /// once the activation is reported. Gives up after `settle_timeout`.
    async fn settle<E: Endpoint>(&self, key: StreamKey, result: &E) {
        let expected = result.settled();
        self.wait_for(&format!("the activation of {key}"), |description| {
            E::derive_all(description)
                .into_iter()
                .any(|(_, k, setup)| k == key && setup.settled() == expected)
        })
        .await;
    }

    /// Wait until the published description shows `what`, or NMOS is disabled. Gives up after
    /// `settle_timeout`.
    pub(crate) async fn wait_for(&self, what: &str, shown: impl Fn(&NodeDescription) -> bool) {
        let mut changes = self.changes.subscribe();
        let deadline = tokio::time::Instant::now() + self.settle_timeout;
        loop {
            let settled = match &self.published().description {
                Some(description) => shown(description),
                // disabled meanwhile
                None => true,
            };
            if settled {
                return;
            }
            match tokio::time::timeout_at(deadline, changes.changed()).await {
                Ok(Ok(())) => {}
                _ => {
                    debug!("The description does not show {what} yet.");
                    return;
                }
            }
        }
    }

    /// Follow the senders or receivers of the description: add new ones, forget removed ones, and take
    /// over changes made elsewhere into what is active. Streams that are being activated are left to
    /// [`Self::activate`].
    async fn sync<E: Endpoint>(&self, description: Option<&NodeDescription>, legs_changed: bool) {
        let wanted = description.map(E::derive_all).unwrap_or_default();
        let mut connections = E::connections(self).lock().await;
        connections.retain(|id, connection| {
            let keep = wanted.iter().any(|(it, _, _)| it == id);
            if !keep && let Some(pending) = connection.pending.take() {
                pending.abort();
            }
            keep
        });
        for (id, key, derived) in wanted {
            match connections.get_mut(&id) {
                Some(connection) if legs_changed => {
                    if let Some(pending) = connection.pending.take() {
                        pending.abort();
                    }
                    // the result of a running activation has the wrong number of legs
                    connection.activating = false;
                    connection.staged = derived.clone();
                    connection.active = derived.clone();
                    connection.derived = derived;
                }
                Some(connection) if connection.activating => {}
                Some(connection) => connection.follow(derived),
                None => {
                    connections.insert(
                        id,
                        Connection {
                            key,
                            staged: derived.clone(),
                            active: derived.clone(),
                            derived,
                            pending: None,
                            idle: Arc::default(),
                            activating: false,
                        },
                    );
                }
            }
        }
    }

    /// The ids of the senders or receivers.
    pub async fn ids<E: Endpoint>(&self) -> Result<Vec<Uuid>, ApiError> {
        self.legs()?;
        let mut ids: Vec<Uuid> = E::connections(self).lock().await.keys().copied().collect();
        ids.sort();
        Ok(ids)
    }

    /// Wait until no activation of the sender or receiver is being carried out, and keep others from
    /// starting. What is staged, active and described agrees then. Must not be called with the
    /// connections locked, as that would hold up all of them.
    async fn idle<E: Endpoint>(&self, id: &Uuid) -> Result<OwnedMutexGuard<()>, ApiError> {
        self.legs()?;
        let idle = {
            let connections = E::connections(self).lock().await;
            let connection = connections.get(id).ok_or_else(ApiError::not_found)?;
            connection.idle.clone()
        };
        Ok(idle.lock_owned().await)
    }

    pub async fn staged<E: Endpoint>(&self, id: &Uuid) -> Result<E, ApiError> {
        let _idle = self.idle::<E>(id).await?;
        let connections = E::connections(self).lock().await;
        let connection = connections.get(id).ok_or_else(ApiError::not_found)?;
        Ok(connection.staged.clone())
    }

    pub async fn active<E: Endpoint>(&self, id: &Uuid) -> Result<E, ApiError> {
        let _idle = self.idle::<E>(id).await?;
        let connections = E::connections(self).lock().await;
        let connection = connections.get(id).ok_or_else(ApiError::not_found)?;
        Ok(connection.active.clone())
    }

    /// The stream key of a sender or receiver.
    pub async fn key<E: Endpoint>(&self, id: &Uuid) -> Result<StreamKey, ApiError> {
        let _idle = self.idle::<E>(id).await?;
        let connections = E::connections(self).lock().await;
        let connection = connections.get(id).ok_or_else(ApiError::not_found)?;
        Ok(connection.key)
    }

    /// Stage a PATCH and carry out the activation it requests. Responds with the status and the body.
    pub async fn patch<E: Endpoint>(
        self: &Arc<Self>,
        id: Uuid,
        patch: E::Patch,
    ) -> Result<(StatusCode, E), ApiError> {
        let idle = self.idle::<E>(&id).await?;
        let legs = self.legs()?;
        let mut connections = E::connections(self).lock().await;
        let connection = connections.get_mut(&id).ok_or_else(ApiError::not_found)?;

        let cancels = matches!(E::requested_activation(&patch), Some(a) if a.mode.is_none());
        if connection.pending.is_some() && !cancels {
            return Err(ApiError::new(
                StatusCode::LOCKED,
                "A scheduled activation is pending; cancel it first by setting activation.mode to null",
            ));
        }

        let Some(activation) = connection.staged.stage(patch, &legs, &*self.backend)? else {
            return Ok((StatusCode::OK, connection.staged.clone()));
        };

        match activation.mode {
            None => {
                if let Some(pending) = connection.pending.take() {
                    pending.abort();
                }
                *connection.staged.activation_mut() = Activation::default();
                Ok((StatusCode::OK, connection.staged.clone()))
            }
            Some(ActivationMode::ActivateImmediate) => {
                *connection.staged.activation_mut() = Activation::default();
                let mut response = connection.staged.clone();
                connection.activating = true;
                let activation = Activation {
                    mode: Some(ActivationMode::ActivateImmediate),
                    ..Default::default()
                };
                let key = connection.key;
                drop(connections);
                // in a task of its own, so that it is completed even if the client disconnects
                let (core, request) = (self.clone(), response.clone());
                let result =
                    tokio::spawn(
                        async move { core.activate(id, key, request, activation, idle).await },
                    )
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()));
                match result {
                    Ok(applied) => {
                        *response.activation_mut() = applied;
                        Ok((StatusCode::OK, response))
                    }
                    Err(e) => Err(ApiError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Activation failed: {e}"),
                    )),
                }
            }
            Some(mode) => {
                let requested = activation.requested_time.ok_or_else(|| {
                    ApiError::new(
                        StatusCode::BAD_REQUEST,
                        "A scheduled activation needs a requested_time",
                    )
                })?;
                let at = match mode {
                    ActivationMode::ActivateScheduledRelative => {
                        TaiTime::now().plus(requested.as_duration())
                    }
                    _ => requested,
                };
                *connection.staged.activation_mut() = Activation {
                    mode: Some(mode),
                    requested_time: Some(requested),
                    activation_time: Some(at),
                };
                let core = self.clone();
                connection.pending = Some(tokio::spawn(async move {
                    tokio::time::sleep(at.remaining()).await;
                    core.run_scheduled::<E>(id).await;
                }));
                Ok((StatusCode::ACCEPTED, connection.staged.clone()))
            }
        }
    }

    async fn run_scheduled<E: Endpoint>(&self, id: Uuid) {
        let Ok(idle) = self.idle::<E>(&id).await else {
            return;
        };
        let (key, request, scheduled) = {
            let mut connections = E::connections(self).lock().await;
            let Some(connection) = connections.get_mut(&id) else {
                return;
            };
            connection.pending = None;
            connection.activating = true;
            let scheduled = std::mem::take(connection.staged.activation_mut());
            (connection.key, connection.staged.clone(), scheduled)
        };
        info!("Carrying out the scheduled activation of {id} …");
        if let Err(e) = self.activate::<E>(id, key, request, scheduled, idle).await {
            warn!("The scheduled activation of {id} failed: {e}");
        }
    }

    /// Carry out an activation of a connection that is marked as `activating`, and wait until the
    /// description shows it. Returns `activation` with the time it took effect.
    async fn activate<E: Endpoint>(
        &self,
        id: Uuid,
        key: StreamKey,
        request: E,
        activation: Activation,
        idle: OwnedMutexGuard<()>,
    ) -> Result<Activation, String> {
        let result = E::activate(&*self.backend, key, request).await;
        let applied = Activation {
            activation_time: Some(TaiTime::now()),
            ..activation
        };
        if let Ok(active) = &result {
            self.settle(key, active).await;
        }

        let mut connections = E::connections(self).lock().await;
        // unless it was removed, maybe added again, or reset meanwhile
        if let Some(connection) = connections
            .get_mut(&id)
            .filter(|it| it.activating && Arc::ptr_eq(&it.idle, OwnedMutexGuard::mutex(&idle)))
        {
            connection.activating = false;
            if let Ok(active) = &result {
                connection.active = active.clone();
                *connection.active.activation_mut() = applied.clone();
            }
            // what `sync` has left out
            let derived = self.published().description.as_ref().and_then(|d| {
                E::derive_all(d)
                    .into_iter()
                    .find_map(|(it, _, derived)| (it == id).then_some(derived))
            });
            if let Some(derived) = derived {
                connection.follow(derived);
            }
        }
        drop(connections);
        result?;
        self.activated::<E>(&id, key);
        Ok(applied)
    }
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use crate::{connection::AutoOr, model::test::description};
    use serde_json::json;
    use std::{net::IpAddr, sync::Mutex as StdMutex, time::Duration};

    /// Records activations and resolves `auto` destinations to a fixed address.
    #[derive(Default)]
    pub struct TestBackend {
        pub sender_activations: StdMutex<Vec<(StreamKey, SenderSetup)>>,
        pub routing_changes: StdMutex<Vec<RoutingChange>>,
        pub control_settings: StdMutex<ControlSettings>,
        pub fail: std::sync::atomic::AtomicBool,
    }

    impl ConnectionBackend for TestBackend {
        fn activate_sender(
            &self,
            key: StreamKey,
            mut request: SenderSetup,
        ) -> BoxFuture<'_, Result<SenderSetup, String>> {
            Box::pin(async move {
                if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err("nope".to_owned());
                }
                self.sender_activations
                    .lock()
                    .unwrap()
                    .push((key, request.clone()));
                for params in &mut request.transport_params {
                    if params.destination_ip == AutoOr::Auto {
                        params.destination_ip = AutoOr::Value("239.9.9.9".parse().unwrap());
                    }
                }
                Ok(request)
            })
        }

        fn activate_receiver(
            &self,
            _key: StreamKey,
            request: ReceiverSetup,
        ) -> BoxFuture<'_, Result<ReceiverSetup, String>> {
            Box::pin(async move { Ok(request) })
        }

        fn change_routing(&self, change: RoutingChange) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async move {
                if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err("nope".to_owned());
                }
                self.routing_changes.lock().unwrap().push(change);
                Ok(())
            })
        }

        fn parse_receiver_sdp(
            &self,
            _sdp: &str,
            _legs: usize,
        ) -> Result<Vec<ReceiverTransportParams>, String> {
            Ok(vec![])
        }

        fn store_control_settings(
            &self,
            settings: ControlSettings,
        ) -> BoxFuture<'_, Result<(), String>> {
            *self.control_settings.lock().unwrap() = settings;
            Box::pin(async { Ok(()) })
        }
    }

    pub async fn core() -> (Arc<Core>, Arc<TestBackend>) {
        let backend = Arc::new(TestBackend::default());
        let mut core = Core::new(backend.clone());
        // the test description never shows activations
        core.settle_timeout = Duration::ZERO;
        let core = Arc::new(core);
        core.set_description(Some(description())).await;
        (core, backend)
    }

    fn patch(value: serde_json::Value) -> SenderPatch {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    async fn immediate_activation() {
        let (core, backend) = core().await;
        let id = ids::sender_id(&description().seed, 1);
        let (status, response) = core
            .patch::<SenderSetup>(
                id,
                patch(json!({
                    "transport_params": [{ "destination_ip": "auto" }],
                    "activation": { "mode": "activate_immediate" },
                })),
            )
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            response.activation.mode,
            Some(ActivationMode::ActivateImmediate)
        );
        assert!(response.activation.activation_time.is_some());
        assert_eq!(backend.sender_activations.lock().unwrap().len(), 1);

        let staged = core.staged::<SenderSetup>(&id).await.unwrap();
        assert_eq!(staged.activation, Activation::default());

        // activating again changes nothing but the version
        let version = |core: &Core| {
            core.read(|_, r| r.get(Kind::Sender, &id).unwrap()["version"].clone())
                .unwrap()
        };
        let before = version(&core);
        core.patch::<SenderSetup>(
            id,
            patch(json!({ "activation": { "mode": "activate_immediate" } })),
        )
        .await
        .unwrap();
        assert_ne!(version(&core), before);

        let active = core.active::<SenderSetup>(&id).await.unwrap();
        assert_eq!(
            active.transport_params[0].destination_ip,
            AutoOr::Value("239.9.9.9".parse::<IpAddr>().unwrap())
        );
        assert_eq!(
            active.activation.mode,
            Some(ActivationMode::ActivateImmediate)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn activation_waits_for_the_description() {
        let backend = Arc::new(TestBackend::default());
        let core = Arc::new(Core::new(backend));
        let mut description = description();
        core.set_description(Some(description.clone())).await;
        let id = ids::sender_id(&description.seed, 1);

        // the backend's description shows the new destination a little later
        let corec = core.clone();
        let later = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            description.senders[0].destinations[0] = Some(("239.9.9.9".parse().unwrap(), 5004));
            corec.set_description(Some(description)).await;
        });
        let start = tokio::time::Instant::now();
        core.patch::<SenderSetup>(
            id,
            patch(json!({
                "transport_params": [{ "destination_ip": "auto" }],
                "activation": { "mode": "activate_immediate" },
            })),
        )
        .await
        .unwrap();
        let waited = start.elapsed();
        assert!(waited >= Duration::from_millis(300), "{waited:?}");
        assert!(waited < SETTLE_TIMEOUT, "{waited:?}");
        later.await.unwrap();
        let shown = core.read(|d, _| d.senders[0].destinations[0]).unwrap();
        assert_eq!(shown, Some(("239.9.9.9".parse().unwrap(), 5004)));
    }

    /// Two receivers with the keys 2 and 3.
    fn two_receivers() -> (NodeDescription, [Uuid; 2]) {
        let mut description = description();
        let mut second = description.receivers[0].clone();
        second.key = 3;
        description.receivers.push(second);
        let ids = [2, 3].map(|key| ids::receiver_id(&description.seed, key));
        (description, ids)
    }

    fn receiver_patch(value: serde_json::Value) -> ReceiverPatch {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    async fn simultaneous_activations_do_not_wait_for_each_other_to_settle() {
        let mut core = Core::new(Arc::new(TestBackend::default()));
        core.settle_timeout = Duration::from_millis(1500);
        let core = Arc::new(core);
        let (mut description, ids) = two_receivers();
        core.set_description(Some(description.clone())).await;

        let requested = TaiTime::now().plus(Duration::from_millis(100));
        for id in ids {
            let (status, _) = core
                .patch::<ReceiverSetup>(
                    id,
                    receiver_patch(json!({
                        "master_enable": true,
                        "activation": {
                            "mode": "activate_scheduled_absolute",
                            "requested_time": requested,
                        },
                    })),
                )
                .await
                .unwrap();
            assert_eq!(status, StatusCode::ACCEPTED);
        }
        let err = core
            .patch::<ReceiverSetup>(ids[1], receiver_patch(json!({ "master_enable": false })))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::LOCKED);

        // the description never shows that the first receiver is running
        tokio::time::sleep(Duration::from_millis(300)).await;
        description.receivers[1].running = true;
        let start = std::time::Instant::now();
        core.set_description(Some(description)).await;
        let second = core.active::<ReceiverSetup>(&ids[1]).await.unwrap();
        assert!(second.master_enable);
        let waited = start.elapsed();
        assert!(waited < Duration::from_millis(700), "{waited:?}");

        // its state is only available once it is reliable
        let first = core.active::<ReceiverSetup>(&ids[0]).await.unwrap();
        assert!(first.master_enable);
        let waited = start.elapsed();
        assert!(waited > Duration::from_millis(700), "{waited:?}");

        for setup in [first, second] {
            let activation = setup.activation;
            assert_eq!(activation.requested_time, Some(requested));
            let late = activation.activation_time.unwrap().as_duration() - requested.as_duration();
            assert!(late < Duration::from_millis(700), "{late:?}");
        }
        for id in ids {
            let staged = core.staged::<ReceiverSetup>(&id).await.unwrap();
            assert_eq!(staged.activation, Activation::default());
        }
    }

    /// The description may show an activation bit by bit.
    #[tokio::test(start_paused = true)]
    async fn descriptions_are_published_during_an_activation() {
        let core = Arc::new(Core::new(Arc::new(TestBackend::default())));
        let (mut description, ids) = two_receivers();
        core.set_description(Some(description.clone())).await;

        let corec = core.clone();
        let later = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            // not the result yet, and a change of another receiver
            description.receivers[0].sources[0] = None;
            description.receivers[1].running = true;
            corec.set_description(Some(description.clone())).await;
            let other = corec.active::<ReceiverSetup>(&ids[1]).await.unwrap();
            assert!(other.master_enable);
            tokio::time::sleep(Duration::from_millis(100)).await;
            description.receivers[0] = model::test::description().receivers[0].clone();
            description.receivers[0].running = true;
            corec.set_description(Some(description)).await;
        });
        let start = tokio::time::Instant::now();
        core.patch::<ReceiverSetup>(
            ids[0],
            receiver_patch(json!({
                "master_enable": true,
                "activation": { "mode": "activate_immediate" },
            })),
        )
        .await
        .unwrap();
        let waited = start.elapsed();
        assert!(waited >= Duration::from_millis(200), "{waited:?}");
        assert!(waited < Duration::from_millis(500), "{waited:?}");
        later.await.unwrap();
        let active = core.active::<ReceiverSetup>(&ids[0]).await.unwrap();
        assert!(active.master_enable);
        assert!(active.transport_params[0].multicast_ip.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn activation_is_completed_if_the_client_disconnects() {
        let core = Arc::new(Core::new(Arc::new(TestBackend::default())));
        let (mut description, ids) = two_receivers();
        core.set_description(Some(description.clone())).await;
        let request = core.patch::<ReceiverSetup>(
            ids[0],
            receiver_patch(json!({
                "master_enable": true,
                "activation": { "mode": "activate_immediate" },
            })),
        );
        tokio::time::timeout(Duration::from_millis(100), request)
            .await
            .expect_err("still waiting for the description");

        let active = core.active::<ReceiverSetup>(&ids[0]).await.unwrap();
        assert!(active.master_enable);
        assert!(active.activation.activation_time.is_some());
        // changes made elsewhere are followed again
        description.receivers[0].running = true;
        core.set_description(Some(description.clone())).await;
        description.receivers[0].running = false;
        core.set_description(Some(description)).await;
        let active = core.active::<ReceiverSetup>(&ids[0]).await.unwrap();
        assert!(!active.master_enable);
    }

    #[tokio::test]
    async fn failed_activation_keeps_active() {
        let (core, backend) = core().await;
        backend
            .fail
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let id = ids::sender_id(&description().seed, 1);
        let before = core.active::<SenderSetup>(&id).await.unwrap();
        let err = core
            .patch::<SenderSetup>(
                id,
                patch(json!({
                    "master_enable": false,
                    "activation": { "mode": "activate_immediate" },
                })),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(core.active::<SenderSetup>(&id).await.unwrap(), before);
        // what was staged is kept
        assert!(!core.staged::<SenderSetup>(&id).await.unwrap().master_enable);
    }

    #[tokio::test(start_paused = true)]
    async fn scheduled_activation_locks_until_done_or_cancelled() {
        let (core, backend) = core().await;
        let id = ids::sender_id(&description().seed, 1);
        let (status, response) = core
            .patch::<SenderSetup>(
                id,
                patch(json!({
                    "master_enable": false,
                    "activation": { "mode": "activate_scheduled_relative", "requested_time": "1:0" },
                })),
            )
            .await
            .unwrap();
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(response.activation.activation_time.is_some());

        let err = core
            .patch::<SenderSetup>(id, patch(json!({ "master_enable": true })))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::LOCKED);
        assert!(backend.sender_activations.lock().unwrap().is_empty());

        tokio::time::sleep(Duration::from_millis(1100)).await;
        // let the activation task run
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(backend.sender_activations.lock().unwrap().len(), 1);
        let active = core.active::<SenderSetup>(&id).await.unwrap();
        assert!(!active.master_enable);
        assert_eq!(
            active.activation.mode,
            Some(ActivationMode::ActivateScheduledRelative)
        );
        let staged = core.staged::<SenderSetup>(&id).await.unwrap();
        assert_eq!(staged.activation, Activation::default());

        // cancelling
        core.patch::<SenderSetup>(
            id,
            patch(json!({
                "activation": { "mode": "activate_scheduled_relative", "requested_time": "1:0" },
            })),
        )
        .await
        .unwrap();
        let (status, response) = core
            .patch::<SenderSetup>(id, patch(json!({ "activation": { "mode": null } })))
            .await
            .unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(response.activation, Activation::default());
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(backend.sender_activations.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn changes_made_elsewhere_become_active() {
        let (core, _) = core().await;
        let mut description = description();
        let id = ids::receiver_id(&description.seed, 2);
        assert!(
            !core
                .active::<ReceiverSetup>(&id)
                .await
                .unwrap()
                .master_enable
        );
        description.receivers[0].running = true;
        core.set_description(Some(description.clone())).await;
        assert!(
            core.active::<ReceiverSetup>(&id)
                .await
                .unwrap()
                .master_enable
        );
        // staged stays what the controller staged
        assert!(
            !core
                .staged::<ReceiverSetup>(&id)
                .await
                .unwrap()
                .master_enable
        );

        description.receivers.clear();
        core.set_description(Some(description)).await;
        assert_eq!(
            core.active::<ReceiverSetup>(&id).await.unwrap_err(),
            ApiError::not_found()
        );
        core.set_description(None).await;
        assert_eq!(
            core.ids::<ReceiverSetup>().await.unwrap_err(),
            ApiError::disabled()
        );
    }
}
