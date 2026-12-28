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

//! The IS-12 v1.0 control protocol: controllers read and change the device model over a WebSocket, and
//! are told about changes of the objects they subscribe to.

mod model;
mod monitor;

pub use model::ControlSettings;
pub(crate) use monitor::MonitorKind;

use crate::{core::Core, description::NodeDescription, ids::StreamKey, status::StreamStatuses};
use axum::extract::ws::{CloseFrame, Message as Frame, WebSocket, close_code};
use model::DeviceModel;
use nmos_rs::{
    is_12::v1_0::{CommandResponse, Message, Notification},
    ms_05_02::v1_0::{NcMethodStatus, NcOid},
};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    select,
    sync::{Notify, broadcast, watch},
    time::Instant,
};
use tosub::Subsystem;
use tracing::{debug, info, warn};

/// How many sets of changes a controller may be behind before it is disconnected.
const NOTIFICATION_BACKLOG: usize = 1024;
/// How often a controller is asked whether it is still there. It is disconnected if it didn't send
/// anything until the next time.
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// How long sending a message to a controller may take.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// The largest message a controller may send.
pub(crate) const MAX_MESSAGE_SIZE: usize = 1024 * 1024;

struct State {
    model: DeviceModel,
    statuses: StreamStatuses,
}

pub(crate) struct Control {
    state: Mutex<State>,
    notifications: broadcast::Sender<Arc<Vec<Notification>>>,
    settings: watch::Sender<ControlSettings>,
    /// The time the next status is due may have changed.
    rescheduled: Notify,
}

impl Control {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                model: DeviceModel::new(),
                statuses: StreamStatuses::default(),
            }),
            notifications: broadcast::Sender::new(NOTIFICATION_BACKLOG),
            settings: watch::Sender::default(),
            rescheduled: Notify::new(),
        }
    }

    /// Use the device model, and send controllers what changed.
    fn with<R>(&self, f: impl FnOnce(&mut State) -> R) -> R {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let result = f(&mut state);
        let notifications = state.model.take_notifications();
        if !notifications.is_empty() {
            // nobody may be connected
            self.notifications.send(Arc::new(notifications)).ok();
        }
        self.settings.send_if_modified(|current| {
            let changed = current != state.model.settings();
            if changed {
                *current = state.model.settings().clone();
            }
            changed
        });
        result
    }

    pub fn set_description(&self, description: &NodeDescription) {
        self.with(|state| {
            state
                .model
                .set_description(description, &state.statuses, Instant::now())
        });
        self.rescheduled.notify_one();
    }

    fn set_statuses(&self, statuses: StreamStatuses) {
        self.with(|state| {
            state.model.set_statuses(&statuses, Instant::now());
            state.statuses = statuses;
        });
    }

    /// A stream was activated through IS-05.
    pub fn activated(&self, kind: MonitorKind, key: StreamKey) {
        self.with(|state| state.model.activated(kind, key, Instant::now()));
        self.rescheduled.notify_one();
    }

    /// Answer a message of a controller.
    fn handle(&self, message: &str, subscriptions: &mut BTreeSet<NcOid>) -> Message {
        let bad_format = |message: String| {
            debug!("Invalid IS-12 message: {message}");
            Message::error(NcMethodStatus::BadCommandFormat, message)
        };
        match serde_json::from_str::<Message>(message) {
            Ok(Message::Command { commands, .. }) => {
                let responses = self.with(|state| {
                    let now = Instant::now();
                    commands
                        .iter()
                        .map(|it| CommandResponse::new(it.handle, state.model.execute(it, now)))
                        .collect::<Vec<_>>()
                });
                self.rescheduled.notify_one();
                Message::command_response(responses)
            }
            Ok(Message::Subscription {
                subscriptions: mut requested,
                ..
            }) => {
                self.with(|state| requested.retain(|oid| state.model.contains(*oid)));
                *subscriptions = requested.iter().copied().collect();
                Message::subscription_response(requested)
            }
            Ok(other) => bad_format(format!(
                "Controllers don't send messages of type {:?}",
                other.message_type()
            )),
            Err(e) => bad_format(format!("Invalid message: {e}")),
        }
    }
}

/// Keep the monitors up to date, and the settings stored.
pub(crate) async fn run(
    subsys: Subsystem,
    core: Arc<Core>,
    mut statuses: watch::Receiver<StreamStatuses>,
) {
    let control = &core.control;
    let mut settings = control.settings.subscribe();
    let mut statuses_open = true;
    loop {
        let due = control.with(|state| {
            state.model.advance(Instant::now());
            state.model.due()
        });
        select! {
            changed = statuses.changed(), if statuses_open => match changed {
                Ok(()) => {
                    let current = statuses.borrow_and_update().clone();
                    control.set_statuses(current);
                }
                Err(_) => statuses_open = false,
            },
            _ = async {
                match due {
                    Some(due) => tokio::time::sleep_until(due).await,
                    None => std::future::pending().await,
                }
            } => {},
            _ = control.rescheduled.notified() => {},
            Ok(()) = settings.changed() => {
                let current = settings.borrow_and_update().clone();
                if let Err(e) = core.backend.store_control_settings(current).await {
                    warn!("Could not store what NMOS controllers have set: {e}");
                }
            },
            _ = subsys.shutdown_requested() => break,
        }
    }
}

/// Serve a controller until it disconnects or NMOS is disabled.
pub(crate) async fn serve(socket: WebSocket, core: Arc<Core>) {
    info!("An NMOS controller has connected to the device model.");
    let mut session = Session {
        socket,
        subscriptions: BTreeSet::new(),
        notifications: core.control.notifications.subscribe(),
    };
    match session.run(&core).await {
        Ok(()) => info!("An NMOS controller has disconnected from the device model."),
        Err(e) => info!("The connection of an NMOS controller to the device model ended: {e}"),
    }
}

struct Session {
    socket: WebSocket,
    subscriptions: BTreeSet<NcOid>,
    notifications: broadcast::Receiver<Arc<Vec<Notification>>>,
}

type SessionResult = Result<(), String>;

impl Session {
    async fn run(&mut self, core: &Core) -> SessionResult {
        let mut changes = core.subscribe();
        let mut ping = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
        let mut alive = true;
        loop {
            if core.published().description.is_none() {
                return self.close(close_code::AWAY, "NMOS was disabled").await;
            }
            select! {
                frame = self.socket.recv() => {
                    alive = true;
                    let text = match frame {
                        Some(Ok(Frame::Text(text))) => text,
                        Some(Ok(Frame::Binary(_))) => {
                            self.send(&Message::error(
                                NcMethodStatus::BadCommandFormat,
                                "Messages have to be sent as text",
                            )).await?;
                            continue;
                        }
                        // answered by the WebSocket implementation
                        Some(Ok(Frame::Ping(_) | Frame::Pong(_))) => continue,
                        None | Some(Ok(Frame::Close(_))) => return Ok(()),
                        Some(Err(e)) => return Err(e.to_string()),
                    };
                    // what happened before belongs to the previous subscriptions
                    self.send_pending().await?;
                    let response = core.control.handle(&text, &mut self.subscriptions);
                    // what the command changed is on its way before the command is reported as done
                    self.send_pending().await?;
                    self.send(&response).await?;
                },
                notifications = self.notifications.recv() => match notifications {
                    Ok(notifications) => self.notify(&notifications).await?,
                    Err(_) => return self.lagged().await,
                },
                _ = ping.tick() => {
                    if !std::mem::take(&mut alive) {
                        return Err("the controller does not respond".to_owned());
                    }
                    self.send_frame(Frame::Ping(Default::default())).await?;
                },
                changed = changes.changed() => if changed.is_err() { return Ok(()) },
            }
        }
    }

    async fn send_pending(&mut self) -> SessionResult {
        loop {
            match self.notifications.try_recv() {
                Ok(notifications) => self.notify(&notifications).await?,
                Err(broadcast::error::TryRecvError::Lagged(_)) => return self.lagged().await,
                Err(_) => return Ok(()),
            }
        }
    }

    /// Changes were lost, so what the controller knows is wrong. It has to start over.
    async fn lagged(&mut self) -> SessionResult {
        self.close(close_code::AGAIN, "Notifications were lost")
            .await?;
        Err("the controller is too slow".to_owned())
    }

    async fn notify(&mut self, notifications: &[Notification]) -> SessionResult {
        let subscribed: Vec<_> = notifications
            .iter()
            .filter(|it| self.subscriptions.contains(&it.oid))
            .cloned()
            .collect();
        if subscribed.is_empty() {
            return Ok(());
        }
        self.send(&Message::notification(subscribed)).await
    }

    async fn send(&mut self, message: &Message) -> SessionResult {
        let text = serde_json::to_string(message).map_err(|e| e.to_string())?;
        self.send_frame(Frame::Text(text.into())).await
    }

    async fn close(&mut self, code: u16, reason: &'static str) -> SessionResult {
        self.send_frame(Frame::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await
    }

    async fn send_frame(&mut self, frame: Frame) -> SessionResult {
        match tokio::time::timeout(SEND_TIMEOUT, self.socket.send(frame)).await {
            Ok(result) => result.map_err(|e| e.to_string()),
            Err(_) => Err("the controller does not take messages".to_owned()),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::{
        core::test::{TestBackend, core},
        http, ids,
        model::test::description,
        status::{Condition, Counter, CounterKind, StreamStatus},
    };
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{Value, json};
    use tokio_tungstenite::tungstenite::Message as ClientFrame;

    /// Send one command and return its result.
    fn call(core: &Core, oid: NcOid, method: &str, arguments: Value) -> Value {
        let (level, index) = method.split_once('m').unwrap();
        let request = json!({
            "messageType": 0,
            "commands": [{
                "handle": 7,
                "oid": oid,
                "methodId": {
                    "level": level.parse::<u16>().unwrap(),
                    "index": index.parse::<u16>().unwrap(),
                },
                "arguments": arguments,
            }],
        });
        let response = core
            .control
            .handle(&request.to_string(), &mut BTreeSet::new());
        let response = json!(response);
        assert_eq!(response["messageType"], 1, "{response}");
        assert_eq!(response["responses"][0]["handle"], 7);
        response["responses"][0]["result"].clone()
    }

    fn id(property: &str) -> Value {
        let (level, index) = property.split_once('p').unwrap();
        json!({
            "level": level.parse::<u16>().unwrap(),
            "index": index.parse::<u16>().unwrap(),
        })
    }

    fn get(core: &Core, oid: NcOid, property: &str) -> Value {
        let result = call(core, oid, "1m1", json!({ "id": id(property) }));
        assert_eq!(result["status"], 200, "{result}");
        result["value"].clone()
    }

    fn set(core: &Core, oid: NcOid, property: &str, value: Value) -> Value {
        call(
            core,
            oid,
            "1m2",
            json!({ "id": id(property), "value": value }),
        )["status"]
            .clone()
    }

    fn oid_of(core: &Core, path: &[&str]) -> NcOid {
        let found = call(core, 1, "2m2", json!({ "path": path }));
        found["value"][0]["oid"].as_u64().unwrap() as NcOid
    }

    fn status(transport: Condition) -> StreamStatus {
        StreamStatus {
            link: Condition::healthy(),
            transport: Some(transport),
            content: Some(Condition::healthy()),
            counters: vec![Counter {
                kind: CounterKind::TransmissionError,
                name: "Dropped".to_owned(),
                description: "Dropped packets".to_owned(),
                value: 4,
            }],
        }
    }

    fn sender_status(transport: Condition) -> StreamStatuses {
        StreamStatuses {
            senders: [(1, status(transport))].into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn the_model_contains_a_monitor_for_every_stream() {
        let (core, _) = core().await;
        let members = call(&core, 1, "2m1", json!({ "recurse": true }));
        let roles: Vec<&str> = members["value"]
            .as_array()
            .unwrap()
            .iter()
            .map(|it| it["role"].as_str().unwrap())
            .collect();
        assert_eq!(
            roles,
            [
                "DeviceManager",
                "ClassManager",
                "receivers",
                "receiver-2",
                "senders",
                "sender-1"
            ]
        );
        assert_eq!(get(&core, 1, "2p2").as_array().unwrap().len(), 4);

        let seed = description().seed;
        let receiver = oid_of(&core, &["receivers", "receiver-2"]);
        assert_eq!(get(&core, receiver, "1p1"), json!([1, 2, 2, 1]));
        assert_eq!(
            get(&core, receiver, "1p7"),
            json!([{
                "contextNamespace": "x-nmos",
                "resource": {
                    "resourceType": "receiver",
                    "id": ids::receiver_id(&seed, 2),
                },
            }])
        );
        // stopped
        assert_eq!(get(&core, receiver, "3p1"), 0);
        let sender = oid_of(&core, &["senders", "sender-1"]);
        assert_eq!(get(&core, sender, "1p1"), json!([1, 2, 2, 2]));
        assert_eq!(get(&core, sender, "3p1"), 1);
        assert_eq!(get(&core, sender, "3p3"), 3);

        // every property of every object can be read
        for member in members["value"].as_array().unwrap() {
            let class = call(
                &core,
                3,
                "3m1",
                json!({ "classId": member["classId"], "includeInherited": true }),
            );
            for property in class["value"]["properties"].as_array().unwrap() {
                let oid = member["oid"].as_u64().unwrap() as NcOid;
                let result = call(&core, oid, "1m1", json!({ "id": property["id"] }));
                assert_eq!(result["status"], 200, "{member} {property}");
            }
        }
    }

    #[tokio::test]
    async fn monitors_follow_the_streams() {
        let (core, _) = core().await;
        let mut description = description();
        let before = oid_of(&core, &["receivers", "receiver-2"]);
        let mut second = description.receivers[0].clone();
        second.key = 3;
        description.receivers = vec![second];
        core.set_description(Some(description.clone())).await;
        let members = get(&core, 4, "2p2");
        assert_eq!(members.as_array().unwrap().len(), 1);
        assert_eq!(members[0]["role"], "receiver-3");
        // object ids are not used again
        assert!(members[0]["oid"].as_u64().unwrap() > before as u64);
        let gone = call(&core, before, "1m1", json!({ "id": id("1p2") }));
        assert_eq!(gone["status"], 404);

        let oid = oid_of(&core, &["receivers", "receiver-3"]);
        description.receivers[0].running = true;
        core.set_description(Some(description)).await;
        assert_eq!(get(&core, oid, "3p1"), 1);
    }

    #[tokio::test]
    async fn errors() {
        let (core, _) = core().await;
        let status = |oid, method, arguments| call(&core, oid, method, arguments)["status"].clone();
        let sender = oid_of(&core, &["senders", "sender-1"]);
        assert_eq!(status(9999, "1m1", json!({ "id": id("1p2") })), 404);
        assert_eq!(status(1, "1m99", json!({})), 501);
        // only receiver monitors have a third method
        assert_eq!(status(sender, "4m3", json!({})), 501);
        assert_eq!(status(1, "1m1", json!({ "id": id("1p99") })), 502);
        assert_eq!(status(1, "1m1", json!({})), 417);
        assert_eq!(set(&core, 1, "1p5", json!("role")), 405);
        assert_eq!(set(&core, sender, "2p1", json!(false)), 406);
        assert_eq!(set(&core, sender, "3p3", json!(3)), 200);
        for invalid in [json!(61), json!(-1), json!(1.5), json!("3"), Value::Null] {
            assert_eq!(set(&core, sender, "3p3", invalid), 417);
        }
        // sequences
        let item = |index| json!({ "id": id("2p2"), "index": index });
        assert_eq!(status(1, "1m3", item(0)), 200);
        assert_eq!(status(1, "1m3", item(4)), 414);
        assert_eq!(status(1, "1m6", item(0)), 405);
        assert_eq!(status(1, "1m7", json!({ "id": id("1p5") })), 406);
        let length = call(&core, 1, "1m7", json!({ "id": id("2p2") }));
        assert_eq!(length["value"], 4);
        let null = call(&core, 1, "1m7", json!({ "id": id("1p7") }));
        assert_eq!(null, json!({ "status": 200, "value": null }));

        for invalid in [
            "{",
            "{}",
            r#"{"messageType":7}"#,
            r#"{"messageType":1,"responses":[]}"#,
        ] {
            let response = core.control.handle(invalid, &mut BTreeSet::new());
            assert_eq!(json!(response)["messageType"], 5);
        }
    }

    #[tokio::test]
    async fn settings_survive_a_restart() {
        let (core, _) = core().await;
        let sender = oid_of(&core, &["senders", "sender-1"]);
        assert_eq!(set(&core, sender, "1p6", json!("Studio 1")), 200);
        assert_eq!(set(&core, sender, "3p3", json!(5)), 200);
        assert_eq!(set(&core, 1, "1p6", json!("Rack")), 200);
        assert_eq!(set(&core, 2, "3p6", json!("VSC 1")), 200);
        assert_eq!(get(&core, 5, "2p2")[0]["userLabel"], "Studio 1");

        let stored = serde_json::to_value(&*core.control.settings.borrow()).unwrap();
        let mut description = description();
        description.control_settings = serde_json::from_value(stored).unwrap();
        let core = Core::new(Arc::new(TestBackend::default()));
        core.set_description(Some(description)).await;
        let sender = oid_of(&core, &["senders", "sender-1"]);
        assert_eq!(get(&core, sender, "1p6"), "Studio 1");
        assert_eq!(get(&core, sender, "3p3"), 5);
        assert_eq!(get(&core, 1, "1p6"), "Rack");
        assert_eq!(get(&core, 2, "3p6"), "VSC 1");
        assert_eq!(get(&core, 5, "2p2")[0]["userLabel"], "Studio 1");
    }

    #[tokio::test(start_paused = true)]
    async fn statuses_are_reported_in_time() {
        let (core, backend) = core().await;
        let (statuses, rx) = watch::channel(sender_status(Condition::healthy()));
        let corec = core.clone();
        let monitoring = tokio::spawn(
            tosub::build_root("test")
                .catch_no_signals()
                .no_shutdown_on_stdin_close()
                .start_raw(async move |s: Subsystem| run(s, corec, rx).await),
        );
        let sender = oid_of(&core, &["senders", "sender-1"]);
        let secs = Duration::from_secs_f64;
        tokio::time::sleep(secs(0.5)).await;
        statuses
            .send(sender_status(Condition::unhealthy("no link")))
            .unwrap();
        // held back because the sender has just been started
        tokio::time::sleep(secs(2.4)).await;
        assert_eq!(get(&core, sender, "4p4"), 1);
        tokio::time::sleep(secs(0.2)).await;
        assert_eq!(get(&core, sender, "4p4"), 3);
        assert_eq!(get(&core, sender, "3p2"), "no link");
        let errors = call(&core, sender, "4m1", json!({}));
        assert_eq!(errors["value"][0]["value"], 4);

        statuses.send(sender_status(Condition::healthy())).unwrap();
        tokio::time::sleep(secs(2.9)).await;
        assert_eq!(get(&core, sender, "4p4"), 3);
        tokio::time::sleep(secs(0.2)).await;
        assert_eq!(get(&core, sender, "4p4"), 1);
        assert_eq!(get(&core, sender, "4p6"), 1);

        assert_eq!(call(&core, sender, "4m2", json!({}))["status"], 200);
        assert_eq!(get(&core, sender, "4p6"), 0);
        assert_eq!(get(&core, sender, "4p5"), Value::Null);

        set(&core, sender, "1p6", json!("label"));
        tokio::time::sleep(secs(0.1)).await;
        assert_ne!(
            *backend.control_settings.lock().unwrap(),
            ControlSettings::default()
        );
        monitoring.abort();
    }

    #[tokio::test]
    async fn controllers_are_notified() {
        let (core, _) = core().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = http::router(core.clone());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let url = format!("ws://{address}/x-nmos/ncp/v1.0");
        let (mut client, _) = tokio_tungstenite::connect_async(&url).await.unwrap();

        async fn receive(
            client: &mut (
                     impl StreamExt<Item = Result<ClientFrame, tokio_tungstenite::tungstenite::Error>>
                     + Unpin
                 ),
        ) -> Value {
            let frame = tokio::time::timeout(Duration::from_secs(5), client.next()).await;
            match frame.unwrap().unwrap().unwrap() {
                ClientFrame::Text(text) => serde_json::from_str(&text).unwrap(),
                other => panic!("{other:?}"),
            }
        }

        // unknown objects are left out
        let subscribe = json!({ "messageType": 3, "subscriptions": [1, 9999] });
        client
            .send(ClientFrame::text(subscribe.to_string()))
            .await
            .unwrap();
        assert_eq!(
            receive(&mut client).await,
            json!({ "messageType": 4, "subscriptions": [1] })
        );

        // the change arrives before the response. That of an object without a subscription doesn't
        for (oid, handle) in [(2, 1), (1, 2)] {
            let command = json!({
                "messageType": 0,
                "commands": [{
                    "handle": handle,
                    "oid": oid,
                    "methodId": { "level": 1, "index": 2 },
                    "arguments": { "id": id("1p6"), "value": "label" },
                }],
            });
            client
                .send(ClientFrame::text(command.to_string()))
                .await
                .unwrap();
        }
        // the members of the root block, which contain the label of the device manager
        let members = receive(&mut client).await;
        assert_eq!(
            members["notifications"][0]["eventData"]["propertyId"],
            id("2p2")
        );
        assert_eq!(receive(&mut client).await["responses"][0]["handle"], 1);
        let label = receive(&mut client).await;
        assert_eq!(label["messageType"], 2);
        assert_eq!(label["notifications"][0]["eventData"]["value"], "label");
        assert_eq!(receive(&mut client).await["responses"][0]["handle"], 2);

        core.set_description(None).await;
        let frame = tokio::time::timeout(Duration::from_secs(5), client.next()).await;
        assert!(matches!(frame, Ok(Some(Ok(ClientFrame::Close(_))))));
        assert!(tokio_tungstenite::connect_async(&url).await.is_err());
    }
}
