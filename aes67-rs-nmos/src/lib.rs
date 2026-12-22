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

//! A peer-to-peer AMWA NMOS node: the IS-04 v1.3 Node API, the IS-05 v1.1 Connection API for RTP
//! senders and receivers, and DNS-SD over mDNS so controllers find the node without a registry.
//!
//! The backend describes the node with a [`NodeDescription`] whenever something may have changed, and
//! carries out activations through a [`ConnectionBackend`]. [`start`] returns the router serving the
//! APIs below `/x-nmos`, to be merged into the backend's HTTP server.

pub mod connection;
mod core;
pub mod description;
mod http;
pub mod ids;
mod mdns;
pub mod model;
pub mod tai;

pub use crate::core::{BoxFuture, ConnectionBackend};
pub use description::NodeDescription;

use crate::core::Core;
use axum::Router;
use std::sync::Arc;
use tokio::{select, sync::watch};
use tosub::Subsystem;
use tracing::info;

/// Start the node in a child of `subsys`. It publishes the descriptions it receives, nothing while it
/// receives `None`.
pub fn start(
    subsys: &Subsystem,
    descriptions: watch::Receiver<Option<NodeDescription>>,
    backend: Arc<dyn ConnectionBackend>,
) -> Router {
    let core = Arc::new(Core::new(backend));
    let corec = core.clone();
    subsys.spawn("nmos", move |s: Subsystem| run(s, corec, descriptions));
    http::router(core)
}

async fn run(
    subsys: Subsystem,
    core: Arc<Core>,
    mut descriptions: watch::Receiver<Option<NodeDescription>>,
) {
    let corec = core.clone();
    subsys.spawn("mdns", move |s: Subsystem| mdns::run(s, corec));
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
