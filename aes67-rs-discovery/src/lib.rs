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

pub mod error;
pub mod sap;
pub mod state_transformers;

use crate::error::{DiscoveryError, DiscoveryResult};
use aes67_rs::{
    formats::SessionVersion,
    legs::{Leg, Legs},
    receiver::config::SessionInfo,
};
use aes67_rs_sdp::SdpWrapper;
use sap::SapLeg;
use sdp::SessionDescription;
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, hash::Hash, time::SystemTime};
use tokio::{
    select,
    sync::{mpsc, oneshot},
};
use tosub::Subsystem;
use tracing::info;
use worterbuch_client::{Worterbuch, topic};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub description: SdpWrapper,
    pub timestamp: SystemTime,
}

impl Hash for Session {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.description.origin.session_id.hash(state);
        self.description.origin.session_version.hash(state);
    }
}

impl PartialEq for Session {
    fn eq(&self, other: &Self) -> bool {
        self.description.origin.session_id == other.description.origin.session_id
            && self.description.origin.session_version == other.description.origin.session_version
            && self.timestamp == other.timestamp
    }
}

impl Eq for Session {}

impl PartialOrd for Session {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Session {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other.timestamp.cmp(&self.timestamp)
    }
}

enum DiscoveryApiMessage {
    FetchSessionInfo {
        session_id: String,
        tx: oneshot::Sender<DiscoveryResult<Option<SessionInfo>>>,
    },

    AnnounceSession {
        session_info: Box<SessionInfo>,
        tx: oneshot::Sender<DiscoveryResult<()>>,
    },

    RevokeSession {
        session_id: u64,
        tx: oneshot::Sender<DiscoveryResult<()>>,
    },
    StartSapDiscovery {
        nics: Legs<String>,
        tx: oneshot::Sender<Result<(), DiscoveryError>>,
    },
    StopSapDiscovery {
        tx: oneshot::Sender<()>,
    },
}

#[derive(Clone)]
pub struct DiscoveryApi {
    tx: mpsc::Sender<DiscoveryApiMessage>,
}

impl DiscoveryApi {
    pub async fn fetch_session_info(
        &self,
        session_id: String,
    ) -> DiscoveryResult<Option<SessionInfo>> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DiscoveryApiMessage::FetchSessionInfo { session_id, tx })
            .await
            .ok();
        rx.await?
    }

    pub async fn announce_session(&self, session_info: SessionInfo) -> DiscoveryResult<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DiscoveryApiMessage::AnnounceSession {
                session_info: Box::new(session_info),
                tx,
            })
            .await
            .ok();
        rx.await?
    }

    pub async fn revoke_session(&self, session_id: u64) -> DiscoveryResult<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DiscoveryApiMessage::RevokeSession { session_id, tx })
            .await
            .ok();
        rx.await?
    }

    /// Start SAP on the audio network interfaces. Sessions are discovered on all of them and announced on
    /// the ones they have a leg on.
    pub async fn start_sap_discovery(&self, nics: Legs<String>) -> DiscoveryResult<()> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DiscoveryApiMessage::StartSapDiscovery { nics, tx })
            .await
            .ok();
        rx.await?
    }

    /// Stop SAP: deletions are sent for the announced sessions and the discovered sessions are
    /// forgotten. SAP can be started again afterwards, e.g. on other network interfaces.
    pub async fn stop_sap_discovery(&self) {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DiscoveryApiMessage::StopSapDiscovery { tx })
            .await
            .ok();
        rx.await.ok();
    }
}

struct ApiActor {
    subsys: Subsystem,
    api_rx: mpsc::Receiver<DiscoveryApiMessage>,
    app_id: String,
    wb: Worterbuch,
    sap: Option<Legs<SapLeg>>,
    pending_sessions: HashMap<SessionVersion, SessionInfo>,
}

pub fn start_discovery(subsys: &Subsystem, app_id: String, wb: Worterbuch) -> DiscoveryApi {
    let (api_tx, api_rx) = mpsc::channel(1024);
    subsys.spawn("discovery", |s| discovery(s, app_id, wb, api_rx));
    DiscoveryApi { tx: api_tx }
}

async fn discovery(
    subsys: Subsystem,
    app_id: String,
    wb: Worterbuch,
    api_rx: mpsc::Receiver<DiscoveryApiMessage>,
) -> DiscoveryResult<()> {
    start_state_transformers(&subsys, app_id.clone(), wb.clone());
    // let sap = start_sap_discovery(&subsys, app_id.clone(), wb.clone()).await?;

    subsys.spawn("api-actor", |s| async {
        ApiActor {
            subsys: s,
            api_rx,
            app_id,
            wb,
            sap: None,
            pending_sessions: HashMap::new(),
        }
        .run()
        .await
    });

    Ok(())
}

fn start_state_transformers(subsys: &Subsystem, app_idc: String, wbc: Worterbuch) {
    subsys.spawn("state-transformers", |s| async {
        state_transformers::start(s, app_idc, wbc).await
    });
}

impl ApiActor {
    async fn run(mut self) -> DiscoveryResult<()> {
        loop {
            select! {
                Some(msg) = self.api_rx.recv() => self.process_message(msg).await?,
                _ = self.subsys.shutdown_requested() => break,
            }
        }

        Ok(())
    }

    async fn process_message(&mut self, msg: DiscoveryApiMessage) -> DiscoveryResult<()> {
        match msg {
            DiscoveryApiMessage::FetchSessionInfo { session_id, tx } => {
                tx.send(self.fetch_session_info(session_id).await).ok();
            }
            DiscoveryApiMessage::AnnounceSession { session_info, tx } => {
                tx.send(self.announce_session(*session_info).await).ok();
            }
            DiscoveryApiMessage::RevokeSession { session_id, tx } => {
                tx.send(self.revoke_session(session_id).await).ok();
            }
            DiscoveryApiMessage::StartSapDiscovery { nics, tx } => {
                tx.send(self.start_sap_discovery(nics).await).ok();
            }
            DiscoveryApiMessage::StopSapDiscovery { tx } => {
                self.stop_sap_discovery().await;
                tx.send(()).ok();
            }
        }
        Ok(())
    }

    async fn fetch_session_info(&self, session_id: String) -> DiscoveryResult<Option<SessionInfo>> {
        let key = topic!(self.app_id, "discovery", "sessions", &session_id, "config");
        let res = self.wb.get(key).await?;
        Ok(res)
    }

    async fn announce_session(&mut self, session_info: SessionInfo) -> Result<(), DiscoveryError> {
        info!(
            "Announcing session: {} with version {}",
            session_info.id.id, session_info.id.version
        );

        if let Some(sap) = &self.sap {
            announce(sap, &session_info).await?;
        } else {
            info!("SAP discovery not running, storing session for later announcement");
            self.pending_sessions
                .insert(session_info.id.id, session_info.clone());
        }

        Ok(())
    }

    async fn revoke_session(&mut self, session_id: u64) -> Result<(), DiscoveryError> {
        info!("Revoking session {}", session_id);

        if let Some(sap) = &self.sap {
            for (_, sap) in sap.iter() {
                sap.sap.delete_session(session_id).await?;
            }
        } else {
            info!("SAP discovery not running, cannot revoke session");
            self.pending_sessions.remove(&session_id);
        }

        Ok(())
    }

    async fn start_sap_discovery(&mut self, nics: Legs<String>) -> Result<(), DiscoveryError> {
        if self.sap.is_some() {
            return Err(DiscoveryError::SapAlreadyRunning);
        }

        let primary = sap::start_discovery(
            &self.subsys,
            self.app_id.clone(),
            self.wb.clone(),
            Leg::Primary,
            &nics.primary,
        )
        .await?;
        let secondary = match &nics.secondary {
            Some(nic) => Some(
                sap::start_discovery(
                    &self.subsys,
                    self.app_id.clone(),
                    self.wb.clone(),
                    Leg::Secondary,
                    nic,
                )
                .await?,
            ),
            None => None,
        };
        let sap = Legs { primary, secondary };

        for (_, session_info) in self.pending_sessions.drain() {
            announce(&sap, &session_info).await?;
        }

        self.sap = Some(sap);

        Ok(())
    }

    async fn stop_sap_discovery(&mut self) {
        let Some(sap) = self.sap.take() else {
            return;
        };
        info!("Stopping SAP discovery …");
        for (_, sap) in sap.iter() {
            sap.stop().await;
        }
    }
}

/// Announce a session on the networks it has a leg on.
async fn announce(sap: &Legs<SapLeg>, session_info: &SessionInfo) -> DiscoveryResult<()> {
    let sd = SessionDescription::from(session_info);
    for (leg, sap) in sap.iter() {
        if session_info.legs.get(leg).is_some() {
            sap.sap.announce_session(sd.clone()).await?;
        }
    }
    Ok(())
}
