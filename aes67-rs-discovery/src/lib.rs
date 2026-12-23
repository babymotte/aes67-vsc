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
pub mod ravenna;
pub mod rtsp;
pub mod sap;
pub mod state_transformers;

use crate::error::{DiscoveryError, DiscoveryResult};
use aes67_rs::{
    legs::{Leg, Legs},
    receiver::config::SessionInfo,
};
use aes67_rs_sdp::SdpWrapper;
use ravenna::{Ravenna, RavennaConfig};
use sap::SapLeg;
use sdp::SessionDescription;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    hash::Hash,
    time::{Duration, SystemTime},
};
use tokio::{
    select,
    sync::{mpsc, oneshot},
    time::MissedTickBehavior,
};
use tosub::Subsystem;
use tracing::{info, warn};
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
    ConfigureRavenna {
        config: Option<RavennaConfig>,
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

    /// Take part in RAVENNA with the given configuration, or not at all with `None`: serve the announced
    /// sessions via RTSP, advertise the node and its sessions via mDNS and follow the sessions of other
    /// nodes. Nothing changes if the configuration is the same as before.
    pub async fn configure_ravenna(&self, config: Option<RavennaConfig>) {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(DiscoveryApiMessage::ConfigureRavenna { config, tx })
            .await
            .ok();
        rx.await.ok();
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

/// How often SAP is tried again on an audio network interface it could not be started on, e.g. because
/// the interface has no address while its cable is unplugged.
const SAP_RETRY_INTERVAL: Duration = Duration::from_secs(2);

struct ApiActor {
    subsys: Subsystem,
    api_rx: mpsc::Receiver<DiscoveryApiMessage>,
    app_id: String,
    wb: Worterbuch,
    /// The audio network interfaces SAP runs on, while it is started
    nics: Option<Legs<String>>,
    /// SAP on each leg, indexed by [`Leg::index`]; `None` until it could be started there
    sap: [Option<SapLeg>; 2],
    /// Why SAP could not be started on each leg, to report each reason once
    sap_errors: [Option<String>; 2],
    /// The sessions to announce, by session ID. Each is announced on the legs it has, as soon as SAP runs
    /// there.
    sessions: HashMap<u64, SessionInfo>,
    /// How to take part in RAVENNA, if at all
    ravenna_config: Option<RavennaConfig>,
    /// RAVENNA while it runs; `None` while it is not configured or could not be started
    ravenna: Option<Ravenna>,
    /// Why RAVENNA could not be started, to report each reason once
    ravenna_error: Option<String>,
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
            nics: None,
            sap: [None, None],
            sap_errors: [None, None],
            sessions: HashMap::new(),
            ravenna_config: None,
            ravenna: None,
            ravenna_error: None,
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
        let mut retry = tokio::time::interval(SAP_RETRY_INTERVAL);
        retry.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            select! {
                Some(msg) = self.api_rx.recv() => self.process_message(msg).await?,
                _ = retry.tick(), if self.sap_missing() || self.ravenna_missing() => {
                    self.start_missing_sap().await;
                    self.start_missing_ravenna().await;
                }
                _ = self.subsys.shutdown_requested() => break,
            }
        }

        if let Some(ravenna) = self.ravenna.take() {
            ravenna.stop().await;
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
            DiscoveryApiMessage::ConfigureRavenna { config, tx } => {
                self.configure_ravenna(config).await;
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

    /// SAP on the legs it runs on.
    fn running_sap(&self) -> impl Iterator<Item = (Leg, &SapLeg)> {
        [Leg::Primary, Leg::Secondary]
            .into_iter()
            .filter_map(|leg| Some((leg, self.sap[leg.index()].as_ref()?)))
    }

    async fn announce_session(&mut self, session_info: SessionInfo) -> Result<(), DiscoveryError> {
        info!(
            "Announcing session: {} with version {}",
            session_info.id.id, session_info.id.version
        );

        let sd = SessionDescription::from(&session_info);
        for (leg, sap) in self.running_sap() {
            if session_info.legs.get(leg).is_some() {
                sap.sap.announce_session(sd.clone()).await?;
            }
        }
        self.sessions.insert(session_info.id.id, session_info);
        if let Some(ravenna) = &mut self.ravenna {
            ravenna.set_sessions(&self.sessions).await;
        }

        Ok(())
    }

    async fn revoke_session(&mut self, session_id: u64) -> Result<(), DiscoveryError> {
        info!("Revoking session {}", session_id);

        self.sessions.remove(&session_id);
        if let Some(ravenna) = &mut self.ravenna {
            ravenna.set_sessions(&self.sessions).await;
        }
        for (_, sap) in self.running_sap() {
            sap.sap.delete_session(session_id).await?;
        }

        Ok(())
    }

    /// Start SAP on the given interfaces. Where it cannot be started yet, e.g. because the interface has
    /// no address while its cable is unplugged, it is tried again until it can.
    async fn start_sap_discovery(&mut self, nics: Legs<String>) -> Result<(), DiscoveryError> {
        if self.nics.is_some() {
            return Err(DiscoveryError::SapAlreadyRunning);
        }
        self.nics = Some(nics);
        self.start_missing_sap().await;
        Ok(())
    }

    /// Whether SAP is started, but not yet running on all its interfaces.
    fn sap_missing(&self) -> bool {
        self.nics
            .as_ref()
            .is_some_and(|nics| nics.iter().any(|(leg, _)| self.sap[leg.index()].is_none()))
    }

    async fn start_missing_sap(&mut self) {
        let Some(nics) = self.nics.clone() else {
            return;
        };
        for (leg, nic) in nics.iter() {
            if self.sap[leg.index()].is_some() {
                continue;
            }
            match sap::start_discovery(&self.subsys, self.app_id.clone(), self.wb.clone(), leg, nic)
                .await
            {
                Ok(sap) => {
                    self.sap_errors[leg.index()] = None;
                    // sessions announced while SAP was not running here
                    let sessions = self
                        .sessions
                        .values()
                        .filter(|it| it.legs.get(leg).is_some());
                    for session_info in sessions {
                        let sd = SessionDescription::from(session_info);
                        if let Err(e) = sap.sap.announce_session(sd).await {
                            warn!(
                                "Could not announce session {} on {leg} network interface {nic}: {e}",
                                session_info.id.id
                            );
                        }
                    }
                    self.sap[leg.index()] = Some(sap);
                }
                Err(e) => {
                    let reason = e.to_string();
                    if self.sap_errors[leg.index()].as_ref() != Some(&reason) {
                        warn!(
                            "Could not start SAP on {leg} network interface {nic}, retrying: {reason}"
                        );
                        self.sap_errors[leg.index()] = Some(reason);
                    }
                }
            }
        }
    }

    async fn configure_ravenna(&mut self, config: Option<RavennaConfig>) {
        if config == self.ravenna_config {
            return;
        }
        if let Some(ravenna) = self.ravenna.take() {
            ravenna.stop().await;
        }
        self.ravenna_config = config;
        self.ravenna_error = None;
        if self.ravenna_config.is_none() {
            ravenna::publish_status(&self.wb, &self.app_id, None, None).await;
        }
        self.start_missing_ravenna().await;
    }

    /// Whether RAVENNA is configured, but could not be started yet.
    fn ravenna_missing(&self) -> bool {
        self.ravenna_config.is_some() && self.ravenna.is_none()
    }

    async fn start_missing_ravenna(&mut self) {
        if !self.ravenna_missing() {
            return;
        }
        let Some(config) = self.ravenna_config.clone() else {
            return;
        };
        match Ravenna::start(
            &self.subsys,
            self.app_id.clone(),
            self.wb.clone(),
            config,
            &self.sessions,
        )
        .await
        {
            Ok(ravenna) => {
                self.ravenna = Some(ravenna);
                self.ravenna_error = None;
            }
            Err(e) => {
                let reason = e.to_string();
                if self.ravenna_error.as_ref() != Some(&reason) {
                    warn!("Could not start RAVENNA, retrying: {reason}");
                    ravenna::publish_status(&self.wb, &self.app_id, None, Some(reason.clone()))
                        .await;
                    self.ravenna_error = Some(reason);
                }
            }
        }
    }

    async fn stop_sap_discovery(&mut self) {
        if self.nics.take().is_none() {
            return;
        }
        info!("Stopping SAP discovery …");
        for sap in &mut self.sap {
            if let Some(sap) = sap.take() {
                sap.stop().await;
            }
        }
        self.sap_errors = [None, None];
    }
}
