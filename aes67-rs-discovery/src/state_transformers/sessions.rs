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

use crate::{Session, error::DiscoveryResult};
use aes67_rs::receiver::config::SessionInfo;
use std::{
    collections::{HashMap, hash_map::Entry},
    time::Duration,
};
use tokio::{select, sync::mpsc};
use tosub::Subsystem;
use tracing::{debug, info, warn};
use worterbuch_client::{TypedPStateEvent, Worterbuch, topic};

pub async fn start(
    subsys: Subsystem,
    instance_name: String,
    worterbuch_client: Worterbuch,
) -> DiscoveryResult<()> {
    info!("Starting sessions state transformer …");

    let (mut sap_sessions, sap_subscription) = worterbuch_client
        .psubscribe::<Session>(
            topic![instance_name, "discovery", "sap", "?", "?", "?"],
            true,
            false,
            false,
            Some(Duration::from_millis(100)),
        )
        .await?;
    // sessions of RAVENNA nodes, by host and session name
    let (mut ravenna_sessions, ravenna_subscription) = worterbuch_client
        .psubscribe::<Session>(
            topic![instance_name, "discovery", "ravenna", "?", "?"],
            true,
            false,
            false,
            Some(Duration::from_millis(100)),
        )
        .await?;

    let sessions_by_name = HashMap::new();

    let result = ProcessLoop {
        worterbuch_client: worterbuch_client.clone(),
        sessions_by_id: sessions_by_name,
        instance_name,
    }
    .start(subsys, &mut sap_sessions, &mut ravenna_sessions)
    .await;

    // an event for a dropped subscription would end the connection, which others share
    for subscription in [sap_subscription, ravenna_subscription] {
        worterbuch_client.unsubscribe_async(subscription).await.ok();
    }

    result
}

/// The announcements of each session, by the key they were stored under. The same session may be announced
/// under several keys, e.g. by a redundant sender on both networks.
type Announcements = HashMap<String, Session>;

struct ProcessLoop {
    worterbuch_client: Worterbuch,
    sessions_by_id: HashMap<u64, Announcements>,
    instance_name: String,
}

impl ProcessLoop {
    async fn start(
        mut self,
        subsys: Subsystem,
        sap_sessions: &mut mpsc::UnboundedReceiver<TypedPStateEvent<Session>>,
        ravenna_sessions: &mut mpsc::UnboundedReceiver<TypedPStateEvent<Session>>,
    ) -> DiscoveryResult<()> {
        loop {
            select! {
                recv = sap_sessions.recv() => if let Some(event) = recv {
                    self.process_session(event).await?;
                } else {
                    break;
                },
                recv = ravenna_sessions.recv() => if let Some(event) = recv {
                    self.process_session(event).await?;
                } else {
                    break;
                },
                _ = subsys.shutdown_requested() => break,
            }
        }

        info!("Sessions state transformer stopped.");

        Ok(())
    }

    async fn process_session(&mut self, event: TypedPStateEvent<Session>) -> DiscoveryResult<()> {
        match event {
            TypedPStateEvent::KeyValuePairs(kvps) => {
                for kvp in kvps {
                    self.session_added(kvp.key, kvp.value).await?;
                }
            }
            TypedPStateEvent::Deleted(kvps) => {
                for kvp in kvps {
                    self.session_removed(kvp.key, kvp.value).await?;
                }
            }
        }

        Ok(())
    }

    async fn session_added(&mut self, key: String, session: Session) -> DiscoveryResult<()> {
        debug!("Session added: {:?}", session);

        let id = session.description.origin.session_id;
        let announcements = self.sessions_by_id.entry(id).or_default();
        announcements.insert(key, session);
        let latest = latest(announcements)
            .expect("cannot be empty, we just added something")
            .clone();
        let sources = sources(&self.instance_name, announcements);
        self.publish(id, &latest, &sources).await
    }

    async fn session_removed(&mut self, key: String, session: Session) -> DiscoveryResult<()> {
        debug!("Session removed: {:?}", session);

        let id = session.description.origin.session_id;

        let Entry::Occupied(mut e) = self.sessions_by_id.entry(id) else {
            return Ok(());
        };
        let announcements = e.get_mut();
        announcements.remove(&key);

        match latest(announcements).cloned() {
            Some(latest) => {
                let sources = sources(&self.instance_name, announcements);
                self.publish(id, &latest, &sources).await?
            }
            None => {
                e.remove();
                // the session is gone, including everything published about it, e.g. its receiver
                // configuration, otherwise it would still be offered for receiving
                let key = topic!(self.instance_name, "discovery", "sessions", id);
                self.worterbuch_client
                    .pdelete_async(topic!(key, "#"), true)
                    .await?;
                self.worterbuch_client.delete_async(key).await?;
            }
        }

        Ok(())
    }

    async fn publish(&self, id: u64, latest: &Session, sources: &[&str]) -> DiscoveryResult<()> {
        self.worterbuch_client
            .set_async(
                topic!(self.instance_name, "discovery", "sessions", id, "sources"),
                sources,
            )
            .await?;
        self.worterbuch_client
            .set_async(
                topic!(self.instance_name, "discovery", "sessions", id),
                &latest.description,
            )
            .await?;
        self.worterbuch_client
            .set_async(
                topic!(self.instance_name, "discovery", "sessions", id, "name"),
                &latest.description.session_name,
            )
            .await?;

        match SessionInfo::try_from(&latest.description.0) {
            Ok(session) => {
                self.worterbuch_client
                    .set_async(
                        topic!(self.instance_name, "discovery", "sessions", id, "config"),
                        session,
                    )
                    .await?;
            }
            Err(err) => {
                warn!(
                    "Failed to convert SessionDescription to SessionInfo: {}",
                    err
                );
                // a configuration from an earlier version of the session no longer applies
                self.worterbuch_client
                    .delete_async(topic!(
                        self.instance_name,
                        "discovery",
                        "sessions",
                        id,
                        "config"
                    ))
                    .await?;
            }
        }

        Ok(())
    }
}

/// How a session was discovered (`SAP`, `RAVENNA`), as told by the keys its announcements are stored
/// under: `<instance>/discovery/<sap|ravenna>/…`.
fn sources(instance_name: &str, announcements: &Announcements) -> Vec<&'static str> {
    let prefix = format!("{instance_name}/discovery/");
    let mut sources: Vec<&'static str> = announcements
        .keys()
        .filter_map(|key| key.strip_prefix(&prefix)?.split('/').next())
        .filter_map(|source| match source {
            "sap" => Some("SAP"),
            "ravenna" => Some("RAVENNA"),
            _ => None,
        })
        .collect();
    sources.sort_unstable();
    sources.dedup();
    sources
}

/// The announcement with the highest session version; the most recent one if several have the same version.
fn latest(announcements: &Announcements) -> Option<&Session> {
    announcements.values().max_by_key(|it| {
        (
            it.description.origin.session_version,
            std::cmp::Reverse(*it),
        )
    })
}

#[cfg(test)]
mod test {
    use super::*;
    use aes67_rs_sdp::SdpWrapper;
    use sdp::SessionDescription;
    use std::{
        io::Cursor,
        time::{Duration, SystemTime},
    };

    fn session(version: u64, age_secs: u64) -> Session {
        let sdp = format!(
            "v=0\r\no=- 1 {version} IN IP4 10.0.0.1\r\ns=test\r\nt=0 0\r\nm=audio 5004 RTP/AVP 98\r\n"
        );
        Session {
            description: SdpWrapper(
                SessionDescription::unmarshal(&mut Cursor::new(sdp)).expect("valid SDP"),
            ),
            timestamp: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000 - age_secs),
        }
    }

    fn version(session: Option<&Session>) -> Option<u64> {
        session.map(|it| it.description.origin.session_version)
    }

    #[test]
    fn highest_version_wins_regardless_of_age() {
        let mut announcements = Announcements::new();
        announcements.insert("primary".to_owned(), session(2, 10));
        announcements.insert("secondary".to_owned(), session(1, 0));
        assert_eq!(version(latest(&announcements)), Some(2));
    }

    #[test]
    fn newest_announcement_wins_within_a_version() {
        let mut announcements = Announcements::new();
        announcements.insert("primary".to_owned(), session(1, 10));
        announcements.insert("secondary".to_owned(), session(1, 0));
        assert_eq!(
            latest(&announcements).map(|it| it.timestamp),
            Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000))
        );
    }

    const INSTANCE: &str = "test";

    /// A complete AES67 session description, from which a receiver configuration can be derived.
    fn valid_session(id: u64, version: u64, rtpmap: &str) -> Session {
        let sdp = format!(
            "v=0\r\no=- {id} {version} IN IP4 10.0.0.1\r\ns=test\r\nt=0 0\r\n\
             m=audio 5004 RTP/AVP 98\r\nc=IN IP4 239.69.1.1/32\r\na=rtpmap:{rtpmap}\r\n\
             a=ptime:1\r\na=mediaclk:direct=0\r\na=ts-refclk:ptp=IEEE1588-2008:traceable\r\n"
        );
        Session {
            description: SdpWrapper(
                SessionDescription::unmarshal(&mut Cursor::new(sdp)).expect("valid SDP"),
            ),
            timestamp: SystemTime::UNIX_EPOCH,
        }
    }

    /// Runs `test` against a process loop publishing to an in-memory worterbuch.
    async fn with_process_loop<F, Fut>(test: F)
    where
        F: FnOnce(ProcessLoop, Worterbuch) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(1))
            .start_raw(async move |s: Subsystem| {
                let mut config = worterbuch::Config::new(None).await.expect("config");
                config.ws_endpoint = None;
                config.tcp_endpoint = None;
                config.unix_endpoint = None;
                config.use_persistence = false;
                let api = worterbuch::spawn_worterbuch(&s, config, None)
                    .await
                    .expect("worterbuch started");
                let wb = worterbuch_client::local_client_wrapper(api);
                let process_loop = ProcessLoop {
                    worterbuch_client: wb.clone(),
                    sessions_by_id: HashMap::new(),
                    instance_name: INSTANCE.to_owned(),
                };
                test(process_loop, wb).await;
                done_tx.send(()).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        done_rx
            .try_recv()
            .expect("test body completed without panicking");
    }

    /// The keys published for sessions.
    async fn published(wb: &Worterbuch) -> Vec<String> {
        let mut keys: Vec<String> = wb
            .pget::<serde_json::Value>(topic!(INSTANCE, "discovery", "sessions", "#"))
            .await
            .expect("pget")
            .into_iter()
            .map(|it| it.key)
            .collect();
        keys.sort();
        keys
    }

    #[tokio::test]
    async fn revoked_session_is_removed_completely() {
        with_process_loop(|mut process_loop, wb| async move {
            process_loop
                .session_added("a".to_owned(), valid_session(7, 1, "98 L24/48000/2"))
                .await
                .expect("added");
            assert_eq!(
                published(&wb).await,
                [
                    "test/discovery/sessions/7",
                    "test/discovery/sessions/7/config",
                    "test/discovery/sessions/7/name",
                    "test/discovery/sessions/7/sources"
                ]
            );

            process_loop
                .session_removed("a".to_owned(), valid_session(7, 1, "98 L24/48000/2"))
                .await
                .expect("removed");
            assert!(published(&wb).await.is_empty());
        })
        .await;
    }

    #[tokio::test]
    async fn config_of_an_earlier_version_is_removed_if_the_new_one_is_unusable() {
        with_process_loop(|mut process_loop, wb| async move {
            process_loop
                .session_added("a".to_owned(), valid_session(7, 1, "98 L24/48000/2"))
                .await
                .expect("added");
            process_loop
                .session_added("a".to_owned(), valid_session(7, 2, "98 L32/48000/2"))
                .await
                .expect("added");
            assert_eq!(
                published(&wb).await,
                [
                    "test/discovery/sessions/7",
                    "test/discovery/sessions/7/name",
                    "test/discovery/sessions/7/sources"
                ]
            );
        })
        .await;
    }

    #[test]
    fn session_survives_losing_one_of_two_announcements() {
        let mut announcements = Announcements::new();
        announcements.insert("primary".to_owned(), session(1, 0));
        announcements.insert("secondary".to_owned(), session(1, 0));
        announcements.remove("secondary");
        assert_eq!(version(latest(&announcements)), Some(1));
        announcements.remove("primary");
        assert_eq!(version(latest(&announcements)), None);
    }

    #[test]
    fn sources_are_taken_from_the_announcement_keys() {
        let session = valid_session(7, 1, "98 L24/48000/2");
        let announcements: Announcements = [
            "test/discovery/sap/primary/10.0.0.1/123",
            "test/discovery/sap/secondary/10.0.1.1/123",
            "test/discovery/ravenna/host.local./Mic",
            "other",
        ]
        .into_iter()
        .map(|key| (key.to_owned(), session.clone()))
        .collect();
        assert_eq!(sources("test", &announcements), ["RAVENNA", "SAP"]);
    }
}
