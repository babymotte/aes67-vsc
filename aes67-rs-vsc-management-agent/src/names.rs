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

//! The names of the device channels, taken from the stream channels patched to them.
//!
//! A device channel is named after the configured name of the stream and the label of the stream
//! channel, e.g. "Laptop - Left". The configuration of the streams is the source of truth: names only
//! ever flow from streams to device channels, whichever way the audio goes.

use crate::routing::Routing;
use aes67_rs::formats::SessionId;
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};
use tokio::{select, sync::watch};
use tosub::Subsystem;
use tracing::warn;
use worterbuch_client::{KeyValuePairs, Worterbuch, topic};

/// Changes arriving within this time are taken over together.
const DEBOUNCE: Duration = Duration::from_millis(100);

/// The longest port name, in bytes. JACK 2 allows 256 bytes including the client's name, PipeWire 255
/// for the name of a channel.
const MAX_PORT_NAME_BYTES: usize = 200;

/// The names of the patched device channels, by device channel, counted from 0. Device channels that
/// are not patched have none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelNames {
    pub inputs: BTreeMap<usize, String>,
    /// An output may feed several sender channels; it has all their names then.
    pub outputs: BTreeMap<usize, String>,
}

/// What names the channels of one stream.
#[derive(Debug, Default)]
struct Stream {
    name: String,
    channels: usize,
    labels: Vec<String>,
}

type Streams = BTreeMap<SessionId, Stream>;

impl ChannelNames {
    fn new(routing: &Routing, receivers: &Streams, senders: &Streams) -> Self {
        let inputs = routing
            .inputs
            .iter()
            .enumerate()
            .filter_map(|(input, source)| {
                let source = source.as_ref()?;
                let name = channel_name(receivers, source.receiver, source.channel)?;
                Some((input, name))
            })
            .collect();

        let mut outputs = BTreeMap::<usize, String>::new();
        for (sender, sources) in &routing.senders {
            for (channel, output) in sources.iter().enumerate() {
                let Some(output) = output else { continue };
                let Some(name) = channel_name(senders, *sender, channel) else {
                    continue;
                };
                outputs
                    .entry(*output)
                    .and_modify(|names| {
                        names.push_str(", ");
                        names.push_str(&name);
                    })
                    .or_insert(name);
            }
        }

        Self { inputs, outputs }
    }
}

/// The name of a stream channel, or `None` if no such channel is configured. Unnamed streams go by
/// their ID and unlabelled channels by their number, as in the web UI.
fn channel_name(streams: &Streams, id: SessionId, channel: usize) -> Option<String> {
    let stream = streams.get(&id).filter(|s| channel < s.channels)?;
    let name = match clean(&stream.name) {
        name if name.is_empty() => id.to_string(),
        name => name,
    };
    let label = match stream.labels.get(channel).map(|l| clean(l)) {
        Some(label) if !label.is_empty() => label,
        _ => (channel + 1).to_string(),
    };
    Some(format!("{name} - {label}"))
}

/// Audio backends hand the names to C APIs and configuration files.
fn clean(s: &str) -> String {
    let printable: String = s.chars().filter(|c| !c.is_control()).collect();
    printable.trim().to_owned()
}

/// The name of a device channel for use in a port name: its number, counted from 1, and what is patched
/// to it, e.g. "3 Laptop - Left". The number keeps ports in order where applications sort them by name,
/// and makes the names unique.
///
/// Colons are left out: they separate the client's name from the port's, and some applications cut
/// names there.
pub fn numbered(channel: usize, name: Option<&String>) -> String {
    let number = channel + 1;
    let Some(name) = name else {
        return number.to_string();
    };
    let name = name.replace(':', " ");
    let words = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut numbered = format!("{number} {words}");
    numbered.truncate(numbered.floor_char_boundary(MAX_PORT_NAME_BYTES));
    numbered
}

/// Keep the channel names up to date with the routing and the configured streams.
pub(crate) fn start(
    subsys: &Subsystem,
    app_id: String,
    wb: Worterbuch,
) -> watch::Sender<ChannelNames> {
    let tx = watch::Sender::new(ChannelNames::default());
    let names = tx.clone();
    subsys.spawn("channel-names", move |s: Subsystem| async move {
        run(s, app_id, wb, names).await
    });
    tx
}

/// Bring the channel names up to date right away. Keeps the last known ones if the configuration can't
/// be read.
pub(crate) async fn refresh(wb: &Worterbuch, app_id: &str, tx: &watch::Sender<ChannelNames>) {
    if let Some(names) = load(wb, app_id).await {
        tx.send_if_modified(|current| {
            let changed = *current != names;
            *current = names;
            changed
        });
    }
}

async fn run(subsys: Subsystem, app_id: String, wb: Worterbuch, tx: watch::Sender<ChannelNames>) {
    let (mut config_changes, subscription) = match wb
        .psubscribe_generic(
            topic!(app_id, "config", "#"),
            false,
            true,
            false,
            Some(DEBOUNCE),
        )
        .await
    {
        Ok(it) => it,
        Err(e) => {
            warn!("Could not follow configuration changes, device channels are not named: {e}");
            return;
        }
    };

    loop {
        refresh(&wb, &app_id, &tx).await;

        select! {
            event = config_changes.recv() => if event.is_none() { break },
            _ = subsys.shutdown_requested() => break,
        }
        // An activation changes many keys, which arrive one by one despite the aggregation. Reading all
        // streams for each of them would slow down the activations that follow it.
        select! {
            _ = tokio::time::sleep(DEBOUNCE) => {},
            _ = subsys.shutdown_requested() => break,
        }
        while config_changes.try_recv().is_ok() {}
    }

    // an event for a dropped subscription would end the connection, which others share
    wb.unsubscribe_async(subscription).await.ok();
}

async fn load(wb: &Worterbuch, app_id: &str) -> Option<ChannelNames> {
    let routing = wb
        .get::<Routing>(topic!(app_id, "config", "routing"))
        .await
        .inspect_err(|e| warn!("Could not load the routing: {e}"))
        .ok()?
        .unwrap_or_default();
    let receivers = load_streams(wb, app_id, "rx").await?;
    let senders = load_streams(wb, app_id, "tx").await?;
    Some(ChannelNames::new(&routing, &receivers, &senders))
}

async fn load_streams(wb: &Worterbuch, app_id: &str, kind: &str) -> Option<Streams> {
    wb.pget_generic(topic!(app_id, "config", kind, "?", "?"))
        .await
        .inspect_err(|e| warn!("Could not load the configured streams: {e}"))
        .ok()
        .map(streams)
}

/// The streams from their keys `…/<id>/name`, `…/<id>/channels` and `…/<id>/channelLabels`. Values
/// of an unexpected type are treated as missing.
fn streams(config: KeyValuePairs) -> Streams {
    let mut streams = Streams::new();
    for kvp in config {
        let mut segments = kvp.key.rsplit('/');
        let (Some(leaf), Some(Ok(id))) = (segments.next(), segments.next().map(str::parse)) else {
            continue;
        };
        let stream: &mut Stream = streams.entry(id).or_default();
        match (leaf, kvp.value) {
            ("name", Value::String(name)) => stream.name = name,
            ("channels", channels) => {
                stream.channels = channels.as_u64().unwrap_or_default() as usize
            }
            ("channelLabels", labels) => {
                stream.labels = serde_json::from_value(labels).unwrap_or_default()
            }
            _ => {}
        }
    }
    streams
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::ReceiverChannel;
    use serde_json::json;
    use worterbuch_client::KeyValuePair;

    fn stream(id: u32, name: &str, labels: &[&str]) -> KeyValuePairs {
        let key = |leaf: &str| format!("app/config/rx/{id}/{leaf}");
        vec![
            KeyValuePair {
                key: key("name"),
                value: json!(name),
            },
            KeyValuePair {
                key: key("channels"),
                value: json!(labels.len()),
            },
            KeyValuePair {
                key: key("channelLabels"),
                value: json!(labels),
            },
        ]
    }

    fn names(map: &BTreeMap<usize, String>) -> Vec<(usize, &str)> {
        map.iter().map(|(i, n)| (*i, n.as_str())).collect()
    }

    #[test]
    fn device_channels_are_named_after_stream_channels() {
        let receivers = streams(stream(7, "XCEL 1201", &["1", "2", "3", "4"]));
        let senders = streams(stream(1, "Laptop", &["Left", "Right"]));
        let mut routing = Routing {
            inputs: vec![None; 8],
            ..Default::default()
        };
        for channel in 0..4 {
            routing.inputs[channel + 4] = Some(ReceiverChannel {
                receiver: 7,
                channel,
            });
        }
        routing.senders.insert(1, vec![Some(0), Some(1)]);

        let result = ChannelNames::new(&routing, &receivers, &senders);
        assert_eq!(
            names(&result.inputs),
            vec![
                (4, "XCEL 1201 - 1"),
                (5, "XCEL 1201 - 2"),
                (6, "XCEL 1201 - 3"),
                (7, "XCEL 1201 - 4")
            ]
        );
        assert_eq!(
            names(&result.outputs),
            vec![(0, "Laptop - Left"), (1, "Laptop - Right")]
        );
    }

    #[test]
    fn an_output_feeding_several_senders_has_all_names() {
        let mut config = stream(1, "Laptop", &["Left", "Right"]);
        config.extend(stream(2, "Stage", &["Mono"]));
        let mut routing = Routing::default();
        routing.senders.insert(1, vec![Some(3), None]);
        routing.senders.insert(2, vec![Some(3)]);
        let result = ChannelNames::new(&routing, &Streams::new(), &streams(config));
        assert_eq!(
            names(&result.outputs),
            vec![(3, "Laptop - Left, Stage - Mono")]
        );
    }

    #[test]
    fn falls_back_to_id_and_number_and_skips_missing_channels() {
        let senders = streams(stream(5, " ", &["", "R\n"]));
        let mut routing = Routing::default();
        // the third channel is not configured, and neither is sender 6
        routing.senders.insert(5, vec![Some(0), Some(1), Some(2)]);
        routing.senders.insert(6, vec![Some(3)]);
        let result = ChannelNames::new(&routing, &Streams::new(), &senders);
        assert_eq!(names(&result.outputs), vec![(0, "5 - 1"), (1, "5 - R")]);
    }

    #[test]
    fn port_names_have_numbers_but_no_colons() {
        let port = |channel, name: &str| numbered(channel, Some(&name.to_owned()));
        assert_eq!(numbered(9, None), "10");
        assert_eq!(port(0, "Laptop - Left"), "1 Laptop - Left");
        assert_eq!(port(4, "XCEL-1201 : 32 - Aux L"), "5 XCEL-1201 32 - Aux L");
        assert_eq!(port(4, "a:b - 1"), "5 a b - 1");
        let long = "ä".repeat(MAX_PORT_NAME_BYTES);
        assert_eq!(port(10, &long).len(), MAX_PORT_NAME_BYTES - 1);
    }

    #[tokio::test]
    async fn names_follow_the_configuration() {
        const APP_ID: &str = "names-test";
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(10))
            .start_raw(async move |s: Subsystem| {
                let mut config = worterbuch::Config::new(None).await.expect("config");
                config.ws_endpoint = None;
                config.tcp_endpoint = None;
                config.unix_endpoint = None;
                config.use_persistence = false;
                let wb = worterbuch_client::local_client_wrapper(
                    worterbuch::spawn_worterbuch(&s, config, None)
                        .await
                        .expect("worterbuch started"),
                );
                let mut names = start(&s, APP_ID.to_owned(), wb.clone()).subscribe();
                let key = |leaf: &str| topic!(APP_ID, "config", "tx", 1, leaf);
                let mut wait_for = async |expected: Option<&str>| {
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        names.wait_for(|n| n.outputs.get(&2).map(String::as_str) == expected),
                    )
                    .await
                    .unwrap_or_else(|_| panic!("output is not named {expected:?}"))
                    .expect("names are kept up to date");
                };

                let mut routing = Routing::default();
                routing.senders.insert(1, vec![Some(2)]);
                wb.set(key("name"), "Laptop").await.expect("set");
                wb.set(key("channels"), 1).await.expect("set");
                wb.set(key("channelLabels"), ["Left"]).await.expect("set");
                wb.set(topic!(APP_ID, "config", "routing"), &routing)
                    .await
                    .expect("set");
                wait_for(Some("Laptop - Left")).await;

                wb.set(key("channelLabels"), ["L"]).await.expect("set");
                wait_for(Some("Laptop - L")).await;

                routing.senders.insert(1, vec![None]);
                wb.set(topic!(APP_ID, "config", "routing"), &routing)
                    .await
                    .expect("set");
                wait_for(None).await;

                routing.senders.insert(1, vec![Some(2)]);
                wb.set(topic!(APP_ID, "config", "routing"), &routing)
                    .await
                    .expect("set");
                wait_for(Some("Laptop - L")).await;
                // deleting the sender
                wb.pdelete_async(topic!(APP_ID, "config", "tx", 1, "#"), true)
                    .await
                    .expect("delete");
                wait_for(None).await;

                done_tx.send(()).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        done_rx
            .try_recv()
            .expect("test body completed without panicking");
    }

    /// Everything in the agent shares one connection, which an event for a dropped subscription ends.
    #[tokio::test]
    async fn connection_outlives_the_subscriptions() {
        const APP_ID: &str = "subscriptions-test";
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(10))
            .start_raw(async move |s: Subsystem| {
                let mut config = worterbuch::Config::new(None).await.expect("config");
                config.ws_endpoint = None;
                config.tcp_endpoint = None;
                config.unix_endpoint = None;
                config.use_persistence = false;
                let wb = worterbuch_client::local_client_wrapper(
                    worterbuch::spawn_worterbuch(&s, config, None)
                        .await
                        .expect("worterbuch started"),
                );

                let wbc = wb.clone();
                let names = s
                    .spawn("names", async move |s: Subsystem| {
                        let tx = watch::Sender::new(ChannelNames::default());
                        run(s, APP_ID.to_owned(), wbc, tx).await
                    })
                    .expect("spawned");
                let wbc = wb.clone();
                let (description, descriptions) = watch::channel(None);
                let statuses = s
                    .spawn("statuses", async move |s: Subsystem| {
                        let tx = watch::Sender::new(Default::default());
                        crate::stream_status::run(s, APP_ID.to_owned(), wbc, descriptions, tx).await
                    })
                    .expect("spawned");
                tokio::time::sleep(Duration::from_millis(200)).await;
                names.request_local_shutdown();
                names.join().await.expect("names stopped");
                drop(description);
                statuses.join().await.expect("statuses stopped");

                let value = tokio::time::timeout(Duration::from_secs(5), async {
                    for key in ["config/tx/1/name", "tx/1/on", "rx/1/on", "clock/x"] {
                        wb.set_async(format!("{APP_ID}/{key}"), 1)
                            .await
                            .expect("set");
                    }
                    tokio::time::sleep(3 * DEBOUNCE).await;
                    wb.get::<i32>(topic!(APP_ID, "clock", "x"))
                        .await
                        .expect("the connection is still there")
                })
                .await
                .expect("the connection answers");
                assert_eq!(value, Some(1));

                done_tx.send(()).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        done_rx
            .try_recv()
            .expect("test body completed without panicking");
    }
}
