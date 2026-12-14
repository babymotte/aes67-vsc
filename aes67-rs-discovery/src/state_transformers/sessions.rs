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

    let (all_sessions, _) = worterbuch_client
        .psubscribe::<Session>(
            topic![instance_name, "discovery", "sap", "?", "?", "?"],
            true,
            false,
            false,
            Some(Duration::from_millis(100)),
        )
        .await?;

    let sessions_by_name = HashMap::new();

    ProcessLoop {
        worterbuch_client,
        sessions_by_id: sessions_by_name,
        instance_name,
    }
    .start(subsys, all_sessions)
    .await?;

    Ok(())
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
        mut all_sessions: mpsc::UnboundedReceiver<TypedPStateEvent<Session>>,
    ) -> DiscoveryResult<()> {
        loop {
            select! {
                recv = all_sessions.recv() => if let Some(event) = recv {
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
        self.publish(id, &latest).await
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
            Some(latest) => self.publish(id, &latest).await?,
            None => {
                e.remove();
                self.worterbuch_client
                    .delete_async(topic!(self.instance_name, "discovery", "sessions", id))
                    .await?;
                self.worterbuch_client
                    .delete_async(topic!(
                        self.instance_name,
                        "discovery",
                        "sessions",
                        id,
                        "name"
                    ))
                    .await?;
            }
        }

        Ok(())
    }

    async fn publish(&self, id: u64, latest: &Session) -> DiscoveryResult<()> {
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
            Err(err) => warn!(
                "Failed to convert SessionDescription to SessionInfo: {}",
                err
            ),
        }

        Ok(())
    }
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
}
