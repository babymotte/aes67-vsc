/*
 *  Copyright (C) 2025 Michael Bachmann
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

use dirs::config_local_dir;
use jack::{AsyncClient, Client, Control, NotificationHandler, PortId, ProcessHandler};
use miette::{Context, IntoDiagnostic, Result, miette};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap, hash_map::Entry},
    path::PathBuf,
    time::Duration,
};
use tokio::{fs, select, sync::mpsc, time::interval};
use tosub::Subsystem;
use tracing::{debug, error, info, instrument, warn};

/// How often a [`GraphObserver`] is called when nothing changes, to catch changes JACK doesn't notify
/// about, such as a changed latency of a port further upstream.
const OBSERVE_INTERVAL: Duration = Duration::from_secs(1);

/// Keeps track of properties of the JACK graph, such as port latencies, and keeps those of the client's
/// own ports up to date. Called outside the realtime thread.
pub trait GraphObserver: Send + Sync {
    /// Called when the client becomes active, after every notification and once every
    /// [`OBSERVE_INTERVAL`].
    fn observe(&mut self, client: &Client);

    /// The full name to save connections of a port under. The client's own ports may be renamed, their
    /// stable names never change; other ports are saved under the name they have.
    fn stable_name(&self, port: &str) -> String;

    /// The full name the port with a stable name currently has.
    fn current_name(&self, port: &str) -> String;
}

pub enum Notification {
    ThreadInit,
    Shutdown(jack::ClientStatus, String),
    SampleRate(jack::Frames),
    ClientRegistration(String, bool),
    PortRegistration(jack::PortId, bool),
    PortRename(jack::PortId, String, String),
    PortConnected(jack::PortId, jack::PortId, bool),
    GraphReorder,
    XRun(String),
}

pub struct SessionManagerNotificationHandler {
    pub client_id: String,
    pub tx: mpsc::Sender<Notification>,
}

impl NotificationHandler for SessionManagerNotificationHandler {
    fn thread_init(&self, _: &Client) {
        self.tx.try_send(Notification::ThreadInit).ok();
    }

    unsafe fn shutdown(&mut self, status: jack::ClientStatus, reason: &str) {
        self.tx
            .try_send(Notification::Shutdown(status, reason.to_owned()))
            .ok();
    }

    fn sample_rate(&mut self, _: &Client, srate: jack::Frames) -> Control {
        self.tx.try_send(Notification::SampleRate(srate)).ok();
        Control::Continue
    }

    fn client_registration(&mut self, _: &Client, name: &str, is_registered: bool) {
        self.tx
            .try_send(Notification::ClientRegistration(
                name.to_owned(),
                is_registered,
            ))
            .ok();
    }

    fn port_registration(&mut self, _: &Client, port_id: jack::PortId, is_registered: bool) {
        self.tx
            .try_send(Notification::PortRegistration(port_id, is_registered))
            .ok();
    }

    fn port_rename(
        &mut self,
        _: &Client,
        port_id: jack::PortId,
        old_name: &str,
        new_name: &str,
    ) -> Control {
        self.tx
            .try_send(Notification::PortRename(
                port_id,
                old_name.to_owned(),
                new_name.to_owned(),
            ))
            .ok();
        Control::Continue
    }

    fn ports_connected(
        &mut self,
        _: &Client,
        port_id_a: jack::PortId,
        port_id_b: jack::PortId,
        are_connected: bool,
    ) {
        self.tx
            .try_send(Notification::PortConnected(
                port_id_a,
                port_id_b,
                are_connected,
            ))
            .ok();
    }

    fn graph_reorder(&mut self, _: &Client) -> Control {
        self.tx.try_send(Notification::GraphReorder).ok();
        Control::Continue
    }

    fn xrun(&mut self, _: &Client) -> Control {
        self.tx
            .try_send(Notification::XRun(self.client_id.clone()))
            .ok();
        Control::Continue
    }
}

pub fn start_session_manager<N, P>(
    subsys: &Subsystem,
    client: AsyncClient<N, P>,
    notifications: mpsc::Receiver<Notification>,
    app_id: String,
    transceiver_id: String,
    observer: Box<dyn GraphObserver>,
) -> Option<Subsystem>
where
    N: 'static + Send + Sync + NotificationHandler,
    P: 'static + Send + ProcessHandler,
{
    subsys.spawn(format!("session_manager/{transceiver_id}"), async |s| {
        run(s, client, notifications, app_id, observer).await
    })
}

async fn run<N, P>(
    subsys: Subsystem,
    client: AsyncClient<N, P>,
    mut notifications: mpsc::Receiver<Notification>,
    app_id: String,
    mut observer: Box<dyn GraphObserver>,
) -> miette::Result<()>
where
    N: 'static + Send + Sync + NotificationHandler,
    P: 'static + Send + ProcessHandler,
{
    restore_connections(client.as_client(), &app_id, &*observer).await;

    let mut notification_handler =
        JackNotificationHandler::new(client.as_client().name().to_owned());
    // the first tick completes immediately
    let mut observe = interval(OBSERVE_INTERVAL);

    loop {
        select! {
            recv = notifications.recv() => if let Some(notification) = recv {
                notification_handler.handle_notification(client.as_client(), notification, &app_id, &*observer).await?;
                observer.observe(client.as_client());
            } else {
                break;
            },
            _ = observe.tick() => observer.observe(client.as_client()),
            _ = subsys.shutdown_requested() => break,
        }
    }

    // deactivating waits for the current process cycle to finish, which must not block the runtime
    let deactivated = tokio::task::spawn_blocking(move || {
        client
            .deactivate()
            .map(drop)
            .into_diagnostic()
            .wrap_err("Could not deactivate JACK client")
    })
    .await
    .into_diagnostic()
    .wrap_err("Deactivating JACK client panicked")
    .flatten();
    if let Err(e) = deactivated {
        error!("{e:?}");
    }

    Ok(())
}

pub struct JackNotificationHandler {
    client_name: String,
    registered_ports: BTreeSet<PortId>,
}

impl JackNotificationHandler {
    pub fn new(client_name: String) -> Self {
        JackNotificationHandler {
            client_name,
            registered_ports: BTreeSet::new(),
        }
    }

    fn is_registered(&self, port_id: &PortId) -> bool {
        self.registered_ports.contains(port_id)
    }

    async fn handle_notification(
        &mut self,
        client: &Client,
        notification: Notification,
        app_id: &str,
        observer: &dyn GraphObserver,
    ) -> miette::Result<()> {
        match notification {
            Notification::ThreadInit => {
                info!("{}: JACK thread initialized", self.client_name);
            }
            Notification::Shutdown(client_status, reason) => {
                info!(
                    "{}: JACK thread shutting down with status {:?}: {}",
                    self.client_name, client_status, reason
                );
                self.registered_ports.clear();
            }
            Notification::SampleRate(srate) => {
                info!(
                    "{}: JACK sample rate changed to {srate} Hz",
                    self.client_name
                );
            }
            Notification::ClientRegistration(name, is_registered) => {
                if is_registered {
                    info!("{}: JACK client '{name}' registered", self.client_name);
                } else {
                    info!("{}: JACK client '{name}' unregistered", self.client_name);
                }
            }
            Notification::PortRegistration(port_id, is_registered) => {
                if is_registered
                    && let Some(port) = client.port_by_id(port_id)
                    && let Ok(port_name) = port.name()
                {
                    info!("{}: JACK port '{port_name}' registered", self.client_name);
                    self.registered_ports.insert(port_id);
                    restore_connections(client, app_id, observer).await;
                } else if !is_registered {
                    info!("{}: JACK port '{port_id}' unregistered", self.client_name);
                    self.registered_ports.remove(&port_id);
                }
            }
            Notification::PortRename(_port_id, _old_name, _new_name) => {
                // our own ports are persisted under their stable names
                // TODO check if renamed ports of others affect our persisted connection table
            }
            Notification::PortConnected(port_id_a, port_id_b, are_connected) => {
                let Some(port_a) = client.port_by_id(port_id_a) else {
                    warn!("{}: Unknown port: {port_id_a}", self.client_name);
                    return Ok(());
                };
                let Some(port_b) = client.port_by_id(port_id_b) else {
                    warn!("{}: Unknown port: {port_id_b}", self.client_name);
                    return Ok(());
                };

                let other_port_id = if client.is_mine(&port_a) {
                    debug!("{}: port_a is mine: {port_id_a}", self.client_name);
                    port_id_b
                } else if client.is_mine(&port_b) {
                    debug!("{}: port_b is mine: {port_id_b}", self.client_name);
                    port_id_a
                } else {
                    debug!(
                        "{}: neither port is mine: {port_id_a}, {port_id_b}",
                        self.client_name
                    );
                    return Ok(());
                };

                if are_connected {
                    info!(
                        "{}: JACK ports connected: {port_id_a} -> {port_id_b}",
                        self.client_name
                    );
                    store_connection(
                        client,
                        port_id_a,
                        port_id_b,
                        are_connected,
                        app_id,
                        observer,
                    )
                    .await;
                } else {
                    info!(
                        "{}: JACK ports disconnected: {port_id_a} -/> {port_id_b}",
                        self.client_name
                    );

                    if self.is_registered(&other_port_id) {
                        store_connection(
                            client,
                            port_id_a,
                            port_id_b,
                            are_connected,
                            app_id,
                            observer,
                        )
                        .await;
                    } else {
                        debug!(
                            "{}: Port {} is not registered, not persisting removed connection.",
                            self.client_name, other_port_id
                        );
                    }
                }
            }
            Notification::GraphReorder => {
                info!("{}: JACK graph reorder", self.client_name);
            }
            Notification::XRun(client) => {
                // TODO report playout xrun
                warn!("{}: JACK buffer xrun in client {client}", self.client_name);
            }
        }

        Ok(())
    }
}

#[instrument(skip(client, observer))]
async fn store_connection(
    client: &Client,
    port_id_a: u32,
    port_id_b: u32,
    are_connected: bool,
    app_id: &str,
    observer: &dyn GraphObserver,
) {
    info!("Persisting port connections …");

    let Some(port) = client.port_by_id(port_id_a) else {
        warn!("Unknown port: {port_id_a}");
        return;
    };

    let Ok(this_port_name) = port.name() else {
        warn!("Could not get name of port {port_id_a}");
        return;
    };

    let Some(other_port_name) = client.port_by_id(port_id_b).and_then(|p| p.name().ok()) else {
        warn!("Could not get name of port {port_id_b}");
        return;
    };

    let this_port_name = observer.stable_name(&this_port_name);
    let other_port_name = observer.stable_name(&other_port_name);

    let mut config = match load_client_config(client, app_id).await {
        Ok(it) => it,
        Err(e) => {
            warn!("Could not load client config: {e}");
            return;
        }
    };

    if are_connected {
        add_connection(&mut config, this_port_name, other_port_name);
    } else {
        remove_connection(&mut config, this_port_name, other_port_name);
    }

    if let Err(e) = save_client_config(client, config, app_id)
        .await
        .wrap_err("Could not write client config to file")
    {
        warn!("{e}");
        return;
    }

    info!("Port connections persisted.");
}

#[instrument(skip(config))]
fn add_connection(config: &mut ClientConfig, port_name: String, other_port: String) {
    match config.connections.entry(port_name) {
        Entry::Occupied(mut e) => {
            let connections = e.get_mut();
            if !connections.iter().any(|it| it == &other_port) {
                connections.push(other_port);
            }
        }
        Entry::Vacant(e) => {
            e.insert(vec![other_port]);
        }
    }
}

#[instrument(skip(config))]
fn remove_connection(config: &mut ClientConfig, port_name: String, other_port: String) {
    info!("Removing connection from config: {port_name} -> {other_port}");
    if let Entry::Occupied(mut e) = config.connections.entry(port_name) {
        let connections = e.get_mut();
        connections.retain(|it| it != &other_port);
        if connections.is_empty() {
            e.remove();
        }
    }
}

#[instrument(skip(client, observer))]
async fn restore_connections(client: &Client, app_id: &str, observer: &dyn GraphObserver) {
    info!("Restoring port connections from persistence …");

    let config = match load_client_config(client, app_id).await {
        Ok(it) => it,
        Err(e) => {
            warn!("Could not load client config: {e}");
            return;
        }
    };

    for (port_name, connections) in config.connections {
        let port_name = observer.current_name(&port_name);
        if let Some(port) = client.port_by_name(&port_name) {
            for other_port_name in connections {
                let other_port_name = observer.current_name(&other_port_name);
                if let Some(other_port) = client.port_by_name(&other_port_name) {
                    if let Err(e) = client
                        .connect_ports(&port, &other_port)
                        .into_diagnostic()
                        .wrap_err_with(|| {
                            format!(
                                "Could not connect ports {} -> {}",
                                port_name, other_port_name
                            )
                        })
                    {
                        warn!("{e}",);
                    }
                } else {
                    warn!("Port {} not found.", other_port_name);
                }
            }
        } else {
            warn!("Port {} not found.", port_name);
        }
    }

    info!("Port connections restored from persistence.");
}

#[instrument(skip(client), err)]
async fn load_client_config(client: &Client, app_id: &str) -> Result<ClientConfig> {
    let config_file_path = client_config_file_path(client, app_id)
        .ok_or_else(|| miette!("Could not get user dir."))?;

    if let Some(parent) = config_file_path.parent() {
        fs::create_dir_all(parent)
            .await
            .into_diagnostic()
            .wrap_err("Could not create config dir")?;
    }

    let file_content = fs::read_to_string(&config_file_path).await.ok();
    let config = file_content
        .and_then(|s| serde_yaml::from_str(&s).ok())
        .unwrap_or_else(ClientConfig::default);

    Ok(config)
}

#[instrument(skip(client, config), err)]
async fn save_client_config(client: &Client, config: ClientConfig, app_id: &str) -> Result<()> {
    let config_file_path = client_config_file_path(client, app_id)
        .ok_or_else(|| miette!("Could not get user dir."))?;

    let new_yaml = serde_yaml::to_string(&config)
        .into_diagnostic()
        .wrap_err("Could not serialize new client config")?;

    fs::write(&config_file_path, new_yaml)
        .await
        .into_diagnostic()
        .wrap_err_with(|| format!("Could not write client config to {:?}", config_file_path))?;

    Ok(())
}

#[instrument(skip(client))]
fn client_config_file_path(client: &Client, app_id: &str) -> Option<PathBuf> {
    let client_name = client.name();
    config_local_dir().map(|dir| {
        dir.join(app_id)
            .join("routing")
            .join(format!("{client_name}.yaml"))
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ClientConfig {
    connections: HashMap<String, Vec<String>>,
}
