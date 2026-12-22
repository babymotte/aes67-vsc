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

//! IS-04 registered operation: the node registers its resources with a Registration API, keeps them
//! up to date and sends heartbeats. Registration APIs are tried in order of priority, the next one
//! when one fails. While no Registration API can be used, the node is in peer-to-peer mode.

pub mod discovery;

use crate::{core::Core, model::Kind};
use discovery::RegistryService;
use rand::seq::SliceRandom;
use reqwest::{
    Client, RequestBuilder, StatusCode,
    header::{CONTENT_LENGTH, CONTENT_TYPE},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    select,
    sync::{Notify, watch},
    time::MissedTickBehavior,
};
use tosub::Subsystem;
use tracing::{info, warn};
use uuid::Uuid;

/// Whether and where the node is registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RegistrationMode {
    /// NMOS is disabled.
    #[default]
    Disabled,
    /// No Registration API can be used: the node is advertised for peer-to-peer discovery.
    PeerToPeer,
    /// The node is registered with a Registration API.
    Registered,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistrationStatus {
    pub mode: RegistrationMode,
    /// The Registration API the node is registered with.
    pub registry: Option<RegistryService>,
}

impl RegistrationStatus {
    pub fn is_registered(&self) -> bool {
        self.mode == RegistrationMode::Registered
    }
}

/// The timing of registered operation.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    /// How often heartbeats are sent; also how long a request may take.
    pub heartbeat: Duration,
    /// How long a registry keeps a node without heartbeats. A registry that takes over within this time
    /// may still know the node, so it is asked with a heartbeat first.
    pub garbage_collection: Duration,
    /// How long requests withdrawing the registration may take, e.g. while shutting down.
    pub unregister_timeout: Duration,
    /// How long to wait before trying the Registration APIs again after all of them failed; doubled after
    /// each round, up to `max_backoff`.
    pub min_backoff: Duration,
    pub max_backoff: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            heartbeat: Duration::from_secs(5),
            garbage_collection: Duration::from_secs(12),
            unregister_timeout: Duration::from_secs(1),
            min_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
        }
    }
}

/// The Registration APIs in the order they are tried: by priority, those with the same priority in
/// random order.
fn ordered(services: &[RegistryService]) -> Vec<RegistryService> {
    let mut services = services.to_vec();
    services.shuffle(&mut rand::rng());
    services.sort_by_key(|s| s.priority);
    services
}

pub(crate) async fn run(
    subsys: Subsystem,
    core: Arc<Core>,
    mut services: watch::Receiver<Vec<RegistryService>>,
    requery: Arc<Notify>,
    status: watch::Sender<RegistrationStatus>,
    timing: Timing,
) {
    let client = match Client::builder()
        .timeout(timing.heartbeat)
        .no_proxy()
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            warn!("Could not create the HTTP client for NMOS registration: {e}");
            return;
        }
    };
    let mut changes = core.subscribe();
    let mut backoff = timing.min_backoff;
    let mut last_success: Option<Instant> = None;
    // what the last registry had: one taking over from it may share its registrations
    let mut carried: BTreeMap<(Kind, Uuid), String> = BTreeMap::new();
    let set_status = |mode, registry| {
        status.send_if_modified(|current| {
            let new = RegistrationStatus { mode, registry };
            if *current == new {
                false
            } else {
                *current = new;
                true
            }
        });
    };

    'discovery: loop {
        if core.published().description.is_none() {
            set_status(RegistrationMode::Disabled, None);
            select! {
                changed = changes.changed() => if changed.is_err() { break },
                _ = subsys.shutdown_requested() => break,
            }
            continue;
        }

        // the best one that has not failed yet, from what is advertised now: others may have turned up
        // while trying the previous one
        let mut failed: BTreeSet<String> = BTreeSet::new();
        loop {
            let Some(registry) = ordered(&services.borrow_and_update())
                .into_iter()
                .find(|s| !failed.contains(&s.url))
            else {
                break;
            };
            let recent = last_success.is_some_and(|t| t.elapsed() < timing.garbage_collection);
            let mut session = Session::new(&client, registry.clone(), timing);
            if recent {
                session.registered = std::mem::take(&mut carried);
            }
            let outcome = session
                .run(
                    &subsys,
                    &core,
                    &mut changes,
                    &mut services,
                    recent,
                    &mut last_success,
                    &set_status,
                )
                .await;
            carried = std::mem::take(&mut session.registered);
            if session.was_registered {
                backoff = timing.min_backoff;
            }
            match outcome {
                Outcome::Shutdown => {
                    set_status(RegistrationMode::Disabled, None);
                    return;
                }
                Outcome::Disabled | Outcome::Gone => continue 'discovery,
                Outcome::Preempted => {
                    // withdrawn, so the next one registers from scratch
                    last_success = None;
                    continue 'discovery;
                }
                Outcome::Failed(reason) => {
                    warn!("NMOS registry {} cannot be used: {reason}", registry.url);
                    set_status(RegistrationMode::PeerToPeer, None);
                    failed.insert(registry.url);
                }
            }
        }

        if failed.is_empty() {
            // none advertised
            set_status(RegistrationMode::PeerToPeer, None);
            select! {
                changed = changes.changed() => if changed.is_err() { break },
                changed = services.changed() => if changed.is_err() { break },
                _ = subsys.shutdown_requested() => break,
            }
            continue;
        }

        // none of them works: look for others and try again later
        requery.notify_one();
        info!(
            "No NMOS registry can be used, trying again in {} s.",
            backoff.as_secs_f32()
        );
        select! {
            _ = tokio::time::sleep(backoff) => {}
            changed = services.changed() => if changed.is_err() { break },
            changed = changes.changed() => if changed.is_err() { break },
            _ = subsys.shutdown_requested() => break,
        }
        backoff = (backoff * 2).min(timing.max_backoff);
    }
    set_status(RegistrationMode::Disabled, None);
}

/// How a session with a Registration API ended.
#[derive(Debug)]
enum Outcome {
    Shutdown,
    /// NMOS was disabled; the registration was withdrawn.
    Disabled,
    /// The Registration API is no longer advertised.
    Gone,
    /// One with a higher priority is advertised; the registration was withdrawn.
    Preempted,
    /// The Registration API failed or rejected the node.
    Failed(String),
}

/// Why a request failed.
#[derive(Debug)]
enum Failure {
    /// The Registration API cannot be reached, timed out or failed (5xx).
    Unavailable(String),
    /// The Registration API refused the request (4xx); repeating it unchanged would not help.
    Rejected(StatusCode),
}

impl Failure {
    fn describe(&self) -> String {
        match self {
            Failure::Unavailable(reason) => reason.clone(),
            Failure::Rejected(status) => format!("it responded with {status}"),
        }
    }
}

async fn send(request: RequestBuilder) -> Result<StatusCode, Failure> {
    match request.send().await {
        Ok(response) if response.status().is_server_error() => Err(Failure::Unavailable(format!(
            "it responded with {}",
            response.status()
        ))),
        Ok(response) => Ok(response.status()),
        Err(e) => Err(Failure::Unavailable(error_chain(&e))),
    }
}

/// An error with its causes, which say why a request failed (refused, timed out, …).
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// The registration with one Registration API.
struct Session<'a> {
    client: &'a Client,
    registry: RegistryService,
    api: String,
    timing: Timing,
    /// The node the resources are registered under.
    node_id: Option<Uuid>,
    /// The version of each resource the Registration API has.
    registered: BTreeMap<(Kind, Uuid), String>,
    was_registered: bool,
}

fn version(resource: &Value) -> String {
    resource["version"].as_str().unwrap_or_default().to_owned()
}

fn resources(core: &Core) -> Option<Vec<(Kind, Uuid, Value)>> {
    let published = core.published();
    published.description.as_ref()?;
    Some(published.registry.snapshot())
}

fn node_id(snapshot: &[(Kind, Uuid, Value)]) -> Option<Uuid> {
    snapshot
        .iter()
        .find(|(kind, _, _)| *kind == Kind::Node)
        .map(|(_, id, _)| *id)
}

impl<'a> Session<'a> {
    fn new(client: &'a Client, registry: RegistryService, timing: Timing) -> Self {
        Self {
            api: registry.api_url(),
            client,
            registry,
            timing,
            node_id: None,
            registered: BTreeMap::new(),
            was_registered: false,
        }
    }

    async fn post(&self, kind: Kind, data: &Value) -> Result<StatusCode, Failure> {
        let body = json!({ "type": kind.registration_type(), "data": data });
        let response = self
            .client
            .post(format!("{}resource", self.api))
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| Failure::Unavailable(error_chain(&e)))?;
        let status = response.status();
        if status.is_server_error() {
            return Err(Failure::Unavailable(format!("it responded with {status}")));
        }
        if status.is_client_error() {
            // the registry says what is wrong with it
            let error: Value = response
                .bytes()
                .await
                .ok()
                .and_then(|body| serde_json::from_slice(&body).ok())
                .unwrap_or_default();
            let reason = error["error"].as_str().unwrap_or_default();
            let details = error["debug"].as_str().unwrap_or_default();
            warn!(
                "NMOS registry {} rejected {} {}: {status} {reason} {details}",
                self.registry.url,
                kind.registration_type(),
                data["id"].as_str().unwrap_or_default(),
            );
        }
        Ok(status)
    }

    async fn delete(
        &self,
        kind: Kind,
        id: &Uuid,
        timeout: Duration,
    ) -> Result<StatusCode, Failure> {
        send(
            self.client
                .delete(format!(
                    "{}resource/{}s/{id}",
                    self.api,
                    kind.registration_type()
                ))
                .timeout(timeout),
        )
        .await
    }

    async fn heartbeat(&self, node_id: &Uuid) -> Result<StatusCode, Failure> {
        send(
            // without a body, saying so
            self.client
                .post(format!("{}health/nodes/{node_id}", self.api))
                .header(CONTENT_LENGTH, 0),
        )
        .await
    }

    /// Register the node itself. A registration that was there already may have stale resources, so it
    /// is withdrawn first. So is one at another API version (409).
    async fn register_node(&mut self, id: Uuid, node: &Value) -> Result<(), Failure> {
        let mut status = self.post(Kind::Node, node).await?;
        if status == StatusCode::OK || status == StatusCode::CONFLICT {
            info!(
                "NMOS registry {} already has this node, registering it anew.",
                self.registry.url
            );
            self.delete(Kind::Node, &id, self.timing.heartbeat).await?;
            status = self.post(Kind::Node, node).await?;
        }
        if !status.is_success() {
            return Err(Failure::Rejected(status));
        }
        self.node_id = Some(id);
        self.registered.clear();
        self.registered.insert((Kind::Node, id), version(node));
        Ok(())
    }

    /// Bring the Registration API up to date: withdraw resources that are gone, children first, then
    /// register new and changed ones, parents first.
    async fn sync(&mut self, snapshot: &[(Kind, Uuid, Value)]) -> Result<(), Failure> {
        let current: BTreeSet<(Kind, Uuid)> =
            snapshot.iter().map(|(kind, id, _)| (*kind, *id)).collect();
        let mut stale: Vec<(Kind, Uuid)> = self
            .registered
            .keys()
            .filter(|key| !current.contains(key))
            .copied()
            .collect();
        stale.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (kind, id) in stale {
            let status = self.delete(kind, &id, self.timing.heartbeat).await?;
            if !status.is_success() && status != StatusCode::NOT_FOUND {
                warn!(
                    "NMOS registry {} did not remove {} {id}: {status}",
                    self.registry.url,
                    kind.registration_type()
                );
            }
            self.registered.remove(&(kind, id));
        }

        for (kind, id, resource) in snapshot {
            let version = version(resource);
            if self.registered.get(&(*kind, *id)) == Some(&version) {
                continue;
            }
            let status = self.post(*kind, resource).await?;
            if !status.is_success() && *kind == Kind::Node {
                return Err(Failure::Rejected(status));
            }
            // a rejected resource (logged by post()) is not tried again until it changes
            self.registered.insert((*kind, *id), version);
        }
        Ok(())
    }

    /// Register everything from scratch.
    async fn register(&mut self, snapshot: &[(Kind, Uuid, Value)]) -> Result<(), Failure> {
        let Some((_, id, node)) = snapshot.iter().find(|(kind, _, _)| *kind == Kind::Node) else {
            return Ok(());
        };
        self.register_node(*id, node).await?;
        // the first heartbeat follows the node's registration, before its other resources
        self.heartbeat(id).await?;
        self.sync(snapshot).await
    }

    /// Withdraw the registration: children first, the node last. Errors are ignored, the registry
    /// forgets the node without heartbeats anyway.
    async fn unregister(&mut self) {
        let Some(node_id) = self.node_id.take() else {
            return;
        };
        let mut registered: Vec<(Kind, Uuid)> = self.registered.keys().copied().collect();
        registered.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (kind, id) in registered {
            if kind == Kind::Node && id != node_id {
                continue;
            }
            if self
                .delete(kind, &id, self.timing.unregister_timeout)
                .await
                .is_err()
            {
                // unreachable: deleting the rest would take long and achieve nothing
                break;
            }
        }
        self.registered.clear();
        info!("Unregistered from NMOS registry {}.", self.registry.url);
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        &mut self,
        subsys: &Subsystem,
        core: &Core,
        changes: &mut watch::Receiver<u64>,
        services: &mut watch::Receiver<Vec<RegistryService>>,
        recent: bool,
        last_success: &mut Option<Instant>,
        set_status: &impl Fn(RegistrationMode, Option<RegistryService>),
    ) -> Outcome {
        let Some(snapshot) = resources(core) else {
            return Outcome::Disabled;
        };
        let Some(id) = node_id(&snapshot) else {
            return Outcome::Disabled;
        };
        changes.borrow_and_update();
        // those with a higher priority among them have failed already; only new ones are moved to
        let initial: BTreeSet<String> = services.borrow().iter().map(|s| s.url.clone()).collect();

        // a registry taking over from another one may share its registrations: ask before registering
        let known = if recent {
            match self.heartbeat(&id).await {
                Ok(status) if status.is_success() => true,
                Ok(_) => false,
                Err(e) => return Outcome::Failed(e.describe()),
            }
        } else {
            false
        };
        let registered = if known {
            self.node_id = Some(id);
            // only what changed since the previous registry had it
            self.sync(&snapshot).await
        } else {
            self.register(&snapshot).await
        };
        if let Err(e) = registered {
            return Outcome::Failed(e.describe());
        }
        *last_success = Some(Instant::now());
        self.was_registered = true;
        info!(
            "Registered with NMOS registry '{}' at {}.",
            self.registry.name, self.registry.url
        );
        set_status(RegistrationMode::Registered, Some(self.registry.clone()));

        let mut heartbeats = tokio::time::interval_at(
            tokio::time::Instant::now() + self.timing.heartbeat,
            self.timing.heartbeat,
        );
        heartbeats.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            select! {
                _ = subsys.shutdown_requested() => {
                    self.unregister().await;
                    return Outcome::Shutdown;
                }
                _ = heartbeats.tick() => {
                    let Some(node_id) = self.node_id else {
                        return Outcome::Failed("the node is not registered".to_owned());
                    };
                    let result = match self.heartbeat(&node_id).await {
                        Ok(status) if status.is_success() => Ok(()),
                        Ok(StatusCode::NOT_FOUND) | Ok(StatusCode::CONFLICT) => {
                            info!(
                                "NMOS registry {} does not know the node (anymore), registering it again.",
                                self.registry.url
                            );
                            match resources(core) {
                                Some(snapshot) => self.register(&snapshot).await,
                                None => Ok(()),
                            }
                        }
                        Ok(status) => Err(Failure::Rejected(status)),
                        Err(e) => Err(e),
                    };
                    if let Err(e) = result {
                        return Outcome::Failed(e.describe());
                    }
                    *last_success = Some(Instant::now());
                }
                changed = changes.changed() => {
                    if changed.is_err() {
                        self.unregister().await;
                        return Outcome::Shutdown;
                    }
                    let Some(snapshot) = resources(core) else {
                        self.unregister().await;
                        return Outcome::Disabled;
                    };
                    let result = if node_id(&snapshot) != self.node_id {
                        // a different node: withdraw the old one
                        self.unregister().await;
                        self.register(&snapshot).await
                    } else {
                        self.sync(&snapshot).await
                    };
                    if let Err(e) = result {
                        return Outcome::Failed(e.describe());
                    }
                    *last_success = Some(Instant::now());
                }
                changed = services.changed() => {
                    if changed.is_err() {
                        self.unregister().await;
                        return Outcome::Shutdown;
                    }
                    let (advertised, preferred) = {
                        let services = services.borrow_and_update();
                        let advertised = services.iter().any(|s| s.url == self.registry.url);
                        let preferred = services
                            .iter()
                            .filter(|s| s.priority < self.registry.priority && !initial.contains(&s.url))
                            .min_by_key(|s| s.priority)
                            .cloned();
                        (advertised, preferred)
                    };
                    if !advertised {
                        info!(
                            "NMOS registry {} is no longer advertised, looking for another one.",
                            self.registry.url
                        );
                        return Outcome::Gone;
                    }
                    if let Some(preferred) = preferred {
                        info!(
                            "NMOS registry '{}' at {} has a higher priority, moving there.",
                            preferred.name, preferred.url
                        );
                        self.unregister().await;
                        return Outcome::Preempted;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        core::test::core, ids, model::test::description, registration::discovery::DiscoverySource,
    };
    use axum::{
        Router,
        body::Bytes,
        extract::State,
        http::{Method, StatusCode as HttpStatus, Uri},
    };
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };

    const TIMING: Timing = Timing {
        heartbeat: Duration::from_millis(100),
        garbage_collection: Duration::from_millis(300),
        unregister_timeout: Duration::from_millis(200),
        min_backoff: Duration::from_millis(50),
        max_backoff: Duration::from_millis(200),
    };

    /// A Registration API that records requests.
    #[derive(Default)]
    struct Mock {
        requests: Mutex<Vec<(Method, String, Option<String>)>>,
        /// Every request fails with 500.
        fail: AtomicBool,
        /// The ids of the registered resources, possibly shared with another instance.
        known: Arc<Mutex<BTreeSet<String>>>,
    }

    impl Mock {
        fn requests(&self) -> Vec<(Method, String, Option<String>)> {
            self.requests.lock().unwrap().clone()
        }

        /// The types of the resources registered so far, in order.
        fn registered_types(&self) -> Vec<String> {
            self.requests()
                .into_iter()
                .filter(|(method, path, _)| method == Method::POST && path.ends_with("/resource"))
                .filter_map(|(_, _, kind)| kind)
                .collect()
        }

        fn count(&self, method: Method, path_part: &str) -> usize {
            self.requests()
                .iter()
                .filter(|(m, p, _)| *m == method && p.contains(path_part))
                .count()
        }

        fn forget(&self) {
            self.known.lock().unwrap().clear();
        }
    }

    async fn handle(
        State(mock): State<Arc<Mock>>,
        method: Method,
        uri: Uri,
        body: Bytes,
    ) -> HttpStatus {
        let path = uri.path().to_owned();
        let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let kind = body["type"].as_str().map(str::to_owned);
        mock.requests
            .lock()
            .unwrap()
            .push((method.clone(), path.clone(), kind));
        if mock.fail.load(Ordering::SeqCst) {
            return HttpStatus::INTERNAL_SERVER_ERROR;
        }
        let Some(rest) = path.strip_prefix("/x-nmos/registration/v1.3/") else {
            return HttpStatus::NOT_FOUND;
        };
        let mut known = mock.known.lock().unwrap();
        match (method, rest.split('/').collect::<Vec<_>>().as_slice()) {
            (Method::POST, ["resource"]) => {
                let id = body["data"]["id"].as_str().unwrap_or_default().to_owned();
                if known.insert(id) {
                    HttpStatus::CREATED
                } else {
                    HttpStatus::OK
                }
            }
            (Method::POST, ["health", "nodes", id]) => {
                if known.contains(*id) {
                    HttpStatus::OK
                } else {
                    HttpStatus::NOT_FOUND
                }
            }
            (Method::DELETE, ["resource", _, id]) => {
                if known.remove(*id) {
                    HttpStatus::NO_CONTENT
                } else {
                    HttpStatus::NOT_FOUND
                }
            }
            _ => HttpStatus::BAD_REQUEST,
        }
    }

    async fn serve(mock: Arc<Mock>, priority: u32) -> RegistryService {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().fallback(handle).with_state(mock);
        tokio::spawn(async move { axum::serve(listener, app).await.ok() });
        RegistryService {
            name: format!("mock {priority}"),
            url: format!("http://{addr}"),
            priority,
            source: DiscoverySource::Multicast,
        }
    }

    async fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    struct Harness {
        core: Arc<Core>,
        services: watch::Sender<Vec<RegistryService>>,
        status: watch::Receiver<RegistrationStatus>,
    }

    /// Run `body` with a registering node that knows `registries`; the node is shut down afterwards.
    async fn harness<F, Fut>(registries: Vec<RegistryService>, body: F)
    where
        F: FnOnce(Harness) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(2))
            .start_raw(async move |s: Subsystem| {
                let (core, _) = core().await;
                let (services_tx, services) = watch::channel(registries);
                let (status_tx, status) = watch::channel(RegistrationStatus::default());
                let c = core.clone();
                let registration = s.spawn("registration", async move |s: Subsystem| {
                    run(s, c, services, Arc::new(Notify::new()), status_tx, TIMING).await
                });
                body(Harness {
                    core,
                    services: services_tx,
                    status,
                })
                .await;
                if let Some(registration) = registration {
                    registration.request_local_shutdown();
                    registration.join().await.ok();
                }
                done_tx.send(()).ok();
                s.request_global_shutdown();
            })
            .await
            .ok();
        done_rx.try_recv().expect("test body completed");
    }

    const ORDER: [&str; 6] = ["node", "device", "source", "flow", "sender", "receiver"];

    #[tokio::test]
    async fn resources_are_registered_parents_first_and_kept_alive() {
        let mock = Arc::new(Mock::default());
        let registry = serve(mock.clone(), 10).await;
        let m = mock.clone();
        let url = registry.url.clone();
        harness(vec![registry], async move |h| {
            wait_until("registered", || h.status.borrow().is_registered()).await;
            assert_eq!(
                h.status.borrow().registry.as_ref().map(|r| r.url.clone()),
                Some(url)
            );
            assert_eq!(m.registered_types(), ORDER);
            // the first heartbeat follows the node, before the other resources
            let requests = m.requests();
            assert!(requests[1].1.contains("/health/nodes/"), "{requests:?}");
            wait_until("heartbeats", || {
                m.count(Method::POST, "/health/nodes/") >= 3
            })
            .await;
        })
        .await;
        // withdrawn on shutdown, the node last
        let requests = mock.requests();
        let last = requests.last().expect("requests");
        assert_eq!(last.0, Method::DELETE);
        assert!(last.1.contains("/resource/nodes/"), "{last:?}");
        assert!(mock.known.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn forgotten_node_is_registered_again() {
        let mock = Arc::new(Mock::default());
        let registry = serve(mock.clone(), 10).await;
        let m = mock.clone();
        harness(vec![registry], async move |h| {
            wait_until("registered", || h.status.borrow().is_registered()).await;
            m.forget();
            wait_until("registered again", || m.registered_types().len() == 12).await;
            assert_eq!(m.registered_types()[6..], ORDER);
        })
        .await;
    }

    #[tokio::test]
    async fn stale_registration_is_replaced() {
        let mock = Arc::new(Mock::default());
        let node_id = ids::node_id(&description().seed).to_string();
        mock.known.lock().unwrap().insert(node_id);
        let registry = serve(mock.clone(), 10).await;
        let m = mock.clone();
        harness(vec![registry], async move |h| {
            wait_until("registered", || h.status.borrow().is_registered()).await;
            let requests = m.requests();
            assert!(requests[0].1.ends_with("/resource"), "{requests:?}");
            assert_eq!(requests[1].0, Method::DELETE, "{requests:?}");
            assert!(requests[2].1.ends_with("/resource"), "{requests:?}");
        })
        .await;
    }

    #[tokio::test]
    async fn failing_registry_is_replaced_by_the_next_one() {
        let preferred = Arc::new(Mock::default());
        preferred.fail.store(true, Ordering::SeqCst);
        let fallback = Arc::new(Mock::default());
        let first = serve(preferred.clone(), 10).await;
        let second = serve(fallback.clone(), 20).await;
        let second_url = second.url.clone();
        let (p, f) = (preferred.clone(), fallback.clone());
        harness(vec![second, first], async move |h| {
            wait_until("registered", || h.status.borrow().is_registered()).await;
            assert_eq!(
                h.status.borrow().registry.as_ref().map(|r| r.url.clone()),
                Some(second_url)
            );
            // the preferred one was tried first
            assert!(p.count(Method::POST, "/resource") >= 1);
            assert_eq!(f.registered_types(), ORDER);

            // and when the second one fails, the first one is tried again, once it works
            p.fail.store(false, Ordering::SeqCst);
            f.fail.store(true, Ordering::SeqCst);
            wait_until("registered with the first one", || {
                p.registered_types().ends_with(&ORDER.map(str::to_owned))
            })
            .await;
            wait_until("registered", || h.status.borrow().is_registered()).await;
        })
        .await;
    }

    #[tokio::test]
    async fn registry_sharing_the_registrations_is_failed_over_to_with_a_heartbeat() {
        let first = Arc::new(Mock::default());
        let second = Arc::new(Mock {
            known: first.known.clone(),
            ..Default::default()
        });
        let first_service = serve(first.clone(), 10).await;
        let second_service = serve(second.clone(), 20).await;
        let second_url = second_service.url.clone();
        let (a, b) = (first.clone(), second.clone());
        harness(vec![first_service, second_service], async move |h| {
            wait_until("registered with the first one", || {
                a.registered_types() == ORDER
            })
            .await;
            a.fail.store(true, Ordering::SeqCst);
            wait_until("registered with the second one", || {
                h.status.borrow().registry.as_ref().map(|r| &r.url) == Some(&second_url)
            })
            .await;
            assert_eq!(b.count(Method::POST, "/resource"), 0, "{:?}", b.requests());
            assert!(b.count(Method::POST, "/health/nodes/") >= 1);

            // changes still reach it
            let mut changed = description();
            changed.senders.clear();
            h.core.set_description(Some(changed)).await;
            wait_until("sender withdrawn", || {
                b.count(Method::DELETE, "/senders/") == 1
            })
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn no_usable_registry_means_peer_to_peer() {
        let broken = Arc::new(Mock::default());
        broken.fail.store(true, Ordering::SeqCst);
        let registry = serve(broken.clone(), 10).await;
        let b = broken.clone();
        harness(vec![registry], async move |h| {
            // tried again and again, with growing pauses
            wait_until("retried", || b.count(Method::POST, "/resource") >= 3).await;
            assert_eq!(h.status.borrow().mode, RegistrationMode::PeerToPeer);
            h.services.send_replace(Vec::new());
            wait_until("peer-to-peer", || {
                h.status.borrow().mode == RegistrationMode::PeerToPeer
            })
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn changes_are_registered_and_removals_withdrawn() {
        let mock = Arc::new(Mock::default());
        let registry = serve(mock.clone(), 10).await;
        let m = mock.clone();
        harness(vec![registry], async move |h| {
            wait_until("registered", || h.status.borrow().is_registered()).await;
            let sender_id = ids::sender_id(&description().seed, 1).to_string();
            let mut changed = description();
            changed.senders.clear();
            h.core.set_description(Some(changed)).await;
            wait_until("sender withdrawn", || {
                m.requests().iter().any(|(method, path, _)| {
                    *method == Method::DELETE && path.ends_with(&format!("/senders/{sender_id}"))
                })
            })
            .await;
            // children first, then the device is updated, as it lists the senders
            let deletes: Vec<String> = m
                .requests()
                .into_iter()
                .filter(|(method, _, _)| *method == Method::DELETE)
                .map(|(_, path, _)| path.split('/').nth_back(1).unwrap().to_owned())
                .collect();
            assert_eq!(deletes, ["senders", "flows", "sources"]);
            wait_until("device updated", || {
                m.registered_types()
                    .iter()
                    .filter(|t| *t == "device")
                    .count()
                    == 2
            })
            .await;

            // disabling withdraws the node
            h.core.set_description(None).await;
            wait_until("unregistered", || m.known.lock().unwrap().is_empty()).await;
            wait_until("disabled", || {
                h.status.borrow().mode == RegistrationMode::Disabled
            })
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn new_registry_with_higher_priority_is_moved_to() {
        let current = Arc::new(Mock::default());
        let preferred = Arc::new(Mock::default());
        let a = serve(current.clone(), 50).await;
        let b = serve(preferred.clone(), 10).await;
        let (c, p) = (current.clone(), preferred.clone());
        harness(vec![a.clone()], async move |h| {
            wait_until("registered", || h.status.borrow().is_registered()).await;
            h.services.send_replace(vec![a.clone(), b.clone()]);
            wait_until("registered with the preferred one", || {
                h.status.borrow().registry.as_ref().map(|r| &r.url) == Some(&b.url)
            })
            .await;
            assert_eq!(p.registered_types(), ORDER);
            // withdrawn from the old one
            assert!(c.known.lock().unwrap().is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn failed_registry_with_higher_priority_is_not_moved_back_to() {
        let broken = Arc::new(Mock::default());
        broken.fail.store(true, Ordering::SeqCst);
        let working = Arc::new(Mock::default());
        let a = serve(broken.clone(), 10).await;
        let b = serve(working.clone(), 20).await;
        let w = working.clone();
        harness(vec![a.clone(), b.clone()], async move |h| {
            wait_until("registered", || h.status.borrow().is_registered()).await;
            // a change of the advertisements that does not concern the broken one
            let mut other = b.clone();
            other.name = "renamed".to_owned();
            h.services.send_replace(vec![a.clone(), other]);
            tokio::time::sleep(TIMING.heartbeat * 3).await;
            assert!(h.status.borrow().is_registered());
            assert_eq!(w.registered_types(), ORDER);
        })
        .await;
    }

    #[tokio::test]
    async fn registry_that_is_no_longer_advertised_is_left() {
        let first = Arc::new(Mock::default());
        let second = Arc::new(Mock::default());
        let a = serve(first.clone(), 10).await;
        let b = serve(second.clone(), 20).await;
        let s = second.clone();
        harness(vec![a, b.clone()], async move |h| {
            wait_until("registered", || h.status.borrow().is_registered()).await;
            h.services.send_replace(vec![b.clone()]);
            wait_until("registered with the second one", || {
                h.status.borrow().registry.as_ref().map(|r| &r.url) == Some(&b.url)
            })
            .await;
            assert_eq!(s.registered_types(), ORDER);
        })
        .await;
    }
}
