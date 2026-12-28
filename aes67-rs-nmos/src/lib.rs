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

//! An AMWA NMOS node: the IS-04 v1.3 Node API, the IS-05 v1.1 Connection API for RTP senders and
//! receivers, registration with a Registration API found via DNS-SD (unicast or multicast) or
//! configured, and peer-to-peer discovery via mDNS while no registry can be used. The IS-08 v1.0
//! Channel Mapping API controls the routing between the streams and the audio device. Controllers follow
//! the health of the streams with the monitors of BCP-008-01 and BCP-008-02, over the IS-12 v1.0 control
//! protocol.
//!
//! The backend describes the node with a [`NodeDescription`] whenever something may have changed, and
//! carries out activations through a [`ConnectionBackend`]. [`start`] returns the router serving the
//! APIs below `/x-nmos`, to be merged into the backend's HTTP server, and the state of the
//! registration.

pub mod connection;
mod control;
mod core;
pub mod description;
mod http;
pub mod ids;
pub mod mapping;
mod mdns;
pub mod model;
pub mod registration;
pub mod status;
pub mod tai;

pub use crate::core::{BoxFuture, ConnectionBackend};
pub use control::ControlSettings;
pub use description::NodeDescription;
pub use registration::{
    RegistrationMode, RegistrationStatus,
    discovery::{DiscoverySource, RegistryService, RegistrySettings},
};

use crate::core::Core;
use axum::Router;
use registration::Timing;
use status::StreamStatuses;
use std::sync::Arc;
use tokio::{
    select,
    sync::{Notify, watch},
};
use tosub::Subsystem;
use tracing::info;

/// A running node.
pub struct Node {
    /// Serves the APIs below `/x-nmos`.
    pub router: Router,
    /// Whether and where the node is registered.
    pub registration: watch::Receiver<RegistrationStatus>,
    /// The Registration APIs the node can use.
    pub registries: watch::Receiver<Vec<RegistryService>>,
}

/// Start the node in a child of `subsys`. It publishes the descriptions it receives, nothing while it
/// receives `None`. `statuses` tells it how the streams are doing.
pub fn start(
    subsys: &Subsystem,
    descriptions: watch::Receiver<Option<NodeDescription>>,
    statuses: watch::Receiver<StreamStatuses>,
    backend: Arc<dyn ConnectionBackend>,
) -> Node {
    let core = Arc::new(Core::new(backend));
    let (registration_tx, registration) = watch::channel(RegistrationStatus::default());
    let (registries_tx, registries) = watch::channel(Vec::new());
    let corec = core.clone();
    subsys.spawn("nmos", move |s: Subsystem| {
        run(
            s,
            corec,
            descriptions,
            statuses,
            registration_tx,
            registries_tx,
        )
    });
    Node {
        router: http::router(core),
        registration,
        registries,
    }
}

async fn run(
    subsys: Subsystem,
    core: Arc<Core>,
    mut descriptions: watch::Receiver<Option<NodeDescription>>,
    statuses: watch::Receiver<StreamStatuses>,
    registration: watch::Sender<RegistrationStatus>,
    registries: watch::Sender<Vec<RegistryService>>,
) {
    let requery = Arc::new(Notify::new());
    let corec = core.clone();
    let status = registration.subscribe();
    subsys.spawn("mdns", move |s: Subsystem| mdns::run(s, corec, status));
    let corec = core.clone();
    let rq = requery.clone();
    let services = registries.subscribe();
    subsys.spawn("registry-discovery", move |s: Subsystem| {
        registration::discovery::run(s, corec, registries, rq)
    });
    let corec = core.clone();
    subsys.spawn("registration", move |s: Subsystem| {
        registration::run(s, corec, services, requery, registration, Timing::default())
    });
    let corec = core.clone();
    subsys.spawn("control", move |s: Subsystem| {
        control::run(s, corec, statuses)
    });
    loop {
        let description = descriptions.borrow_and_update().clone();
        let enabled = description.is_some();
        let was_enabled = core.published().description.is_some();
        core.set_description(description).await;
        if enabled != was_enabled {
            info!(
                "The NMOS node is {}.",
                if enabled { "enabled" } else { "disabled" }
            );
        }
        select! {
            changed = descriptions.changed() => if changed.is_err() { break },
            _ = subsys.shutdown_requested() => break,
        }
    }
    core.set_description(None).await;
}
