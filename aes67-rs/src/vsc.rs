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

use crate::config::Dscp;
use crate::error::{SenderInternalError, SenderInternalResult};
use crate::formats::{FramesPerSecond, SessionId};
use crate::legs::Legs;
use crate::monitoring::{
    Monitoring, MonitoringBackend, VscState, VscStatsReport, start_monitoring_service,
};
use crate::sender::config::SenderConfig;
use crate::sender::start_sender;
use crate::time::{Clock, PhcStatus};
use crate::{
    error::{
        ConfigError, ReceiverInternalError, ReceiverInternalResult, ToBoxedResult, VscApiError,
        VscApiResult, VscInternalError, VscInternalResult,
    },
    receiver::{api::ReceiverApi, config::ReceiverConfig, start_receiver},
    sender::api::SenderApi,
};
use pnet::datalink::NetworkInterface;
use std::{collections::HashMap, time::Duration};
use tokio::sync::{mpsc, oneshot};
use tokio::{select, time::MissedTickBehavior};
use tosub::Subsystem;
use tracing::info;

type ApiMessageSender = mpsc::Sender<VscApiMessage>;

enum VscApiMessage {
    CreateSender(
        SenderConfig,
        oneshot::Sender<SenderInternalResult<(SenderApi, Monitoring, Clock)>>,
    ),
    DestroySenderById(SessionId, oneshot::Sender<SenderInternalResult<()>>),
    CreateReceiver(
        ReceiverConfig,
        oneshot::Sender<ReceiverInternalResult<(ReceiverApi, Monitoring, Clock)>>,
    ),
    DestroyReceiverById(SessionId, oneshot::Sender<ReceiverInternalResult<()>>),
    Stop(oneshot::Sender<()>),
}

#[derive(Debug, Clone)]
pub struct VirtualSoundCardApi {
    api_tx: mpsc::Sender<VscApiMessage>,
}

impl VirtualSoundCardApi {
    pub async fn new(
        name: String,
        subsys: &Subsystem,
        monitoring_backend: MonitoringBackend,
        clock: Clock,
        audio_nics: Legs<NetworkInterface>,
        dscp: Dscp,
    ) -> VscApiResult<Self> {
        Ok(
            VirtualSoundCardApi::try_new(name, subsys, monitoring_backend, clock, audio_nics, dscp)
                .await
                .boxed()?,
        )
    }

    async fn try_new(
        name: String,
        subsys: &Subsystem,
        monitoring_backend: MonitoringBackend,
        clock: Clock,
        audio_nics: Legs<NetworkInterface>,
        dscp: Dscp,
    ) -> VscInternalResult<Self> {
        let api_tx = VirtualSoundCardApi::create_vsc(
            name,
            subsys,
            monitoring_backend,
            clock,
            audio_nics,
            dscp,
        )
        .await?;
        Ok(VirtualSoundCardApi { api_tx })
    }

    async fn create_vsc(
        name: String,
        subsys: &Subsystem,
        monitoring_backend: MonitoringBackend,
        clock: Clock,
        audio_nics: Legs<NetworkInterface>,
        dscp: Dscp,
    ) -> VscInternalResult<ApiMessageSender> {
        if let Some(secondary) = &audio_nics.secondary
            && secondary.name == audio_nics.primary.name
        {
            return Err(ConfigError::SameNicForBothLegs(secondary.name.clone()).into());
        }

        let subsystem_name = name.clone();
        let (api_tx, api_rx) = mpsc::channel(1024);

        subsys.spawn(subsystem_name.clone(), move |s| async move {
            VirtualSoundCard::new(name, api_rx, s, monitoring_backend, clock, audio_nics, dscp)?
                .run()
                .await;
            Ok::<(), VscInternalError>(())
        });

        Ok(api_tx)
    }

    pub async fn create_sender(
        &self,
        config: SenderConfig,
    ) -> VscApiResult<(SenderApi, Monitoring, Clock)> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::CreateSender(config, tx))
            .await
            .ok();
        Ok(rx.await.map_err(SenderInternalError::from)??)
    }

    /// Not implemented yet: changing a running sender's configuration. Stop the sender and create a
    /// new one instead.
    pub async fn update_sender(&self, _config: SenderConfig) -> VscApiResult<SenderApi> {
        Err(VscApiError::NotImplemented)
    }

    pub async fn destroy_sender(&self, id: SessionId) -> VscApiResult<()> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::DestroySenderById(id, tx))
            .await
            .ok();
        Ok(rx.await.map_err(SenderInternalError::from)??)
    }

    pub async fn create_receiver(
        &self,
        config: ReceiverConfig,
    ) -> VscApiResult<(ReceiverApi, Monitoring, Clock)> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::CreateReceiver(config, tx))
            .await
            .ok();
        Ok(rx.await.map_err(ReceiverInternalError::from)??)
    }

    /// Not implemented yet: changing a running receiver's configuration. Stop the receiver and create a
    /// new one instead.
    pub async fn update_receiver(&self, _config: ReceiverConfig) -> VscApiResult<ReceiverApi> {
        Err(VscApiError::NotImplemented)
    }

    pub async fn destroy_receiver(&self, id: SessionId) -> VscApiResult<()> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::DestroyReceiverById(id, tx))
            .await
            .ok();
        Ok(rx.await.map_err(ReceiverInternalError::from)??)
    }

    pub async fn close(self) -> VscApiResult<()> {
        let (tx, rx) = oneshot::channel();
        self.api_tx.send(VscApiMessage::Stop(tx)).await.ok();
        Ok(rx.await.map_err(VscInternalError::from).boxed()?)
    }
}

struct VirtualSoundCard {
    name: String,
    clock: Clock,
    audio_nics: Legs<NetworkInterface>,
    /// The class sent RTP packets are marked with.
    dscp: Dscp,
    api_rx: mpsc::Receiver<VscApiMessage>,
    txs: HashMap<SessionId, SenderApi>,
    rxs: HashMap<SessionId, ReceiverApi>,
    // tx_names: HashMap<u32, String>,
    // rx_names: HashMap<u32, String>,
    monitoring: Monitoring,
    subsys: Subsystem,
}

impl VirtualSoundCard {
    fn new(
        name: String,
        api_rx: mpsc::Receiver<VscApiMessage>,
        subsys: Subsystem,
        monitoring_backend: MonitoringBackend,
        clock: Clock,
        audio_nics: Legs<NetworkInterface>,
        dscp: Dscp,
    ) -> VscInternalResult<Self> {
        info!("Creating virtual sound card '{}' …", name);
        let monitoring = start_monitoring_service(name.clone(), &subsys, monitoring_backend)?;
        monitor_clock(&subsys, &clock, monitoring.clone());
        Ok(VirtualSoundCard {
            name,
            api_rx,
            txs: HashMap::new(),
            rxs: HashMap::new(),
            // tx_names: HashMap::new(),
            // rx_names: HashMap::new(),
            monitoring,
            subsys,
            clock,
            audio_nics,
            dscp,
        })
    }

    async fn run(mut self) {
        let vsc_id = self.name.clone();

        self.monitoring.vsc_state(VscState::VscCreated);

        loop {
            select! {
                Some(msg) = self.api_rx.recv() => {
                    match msg {
                        VscApiMessage::CreateSender(config, tx) => {
                            tx.send(self.create_sender(config).await).ok();
                        }
                        VscApiMessage::DestroySenderById(id, tx) => {
                            tx.send(self.destroy_sender(id).await).ok();
                        }
                        VscApiMessage::CreateReceiver(config, tx) => {
                            tx.send(self.create_receiver(config).await).ok();
                        }
                        VscApiMessage::DestroyReceiverById(id, tx) => {
                            tx.send(self.destroy_receiver(id).await).ok();
                        }
                        VscApiMessage::Stop(tx) => {
                            info!("Stopping virtual sound card '{vsc_id}' …");
                            self.subsys.request_local_shutdown();
                            tx.send(()).ok();
                            break;
                        }
                    }
                }
                _ = self.subsys.shutdown_requested() => {
                    info!("Shutdown requested, stopping virtual sound card '{vsc_id}' …");
                    break;
                },
            }
        }

        info!("Virtual sound card '{vsc_id}' stopped.");
    }

    /// All streams of a VSC run at the sample rate of its clock.
    fn check_sample_rate(&self, stream: FramesPerSecond) -> Result<(), ConfigError> {
        check_sample_rate(stream, self.clock.sample_rate())
    }

    async fn create_sender(
        &mut self,
        config: SenderConfig,
    ) -> SenderInternalResult<(SenderApi, Monitoring, Clock)> {
        let id = config.id;
        let label = config.label.clone();
        let qualified_id = format!("{}/tx/{}", self.name, id);
        info!("Creating sender '{label}' ({qualified_id}) …");
        self.check_sample_rate(config.audio_format.sample_rate)?;

        let monitoring = self.monitoring.child(qualified_id.clone());
        let sender_api = start_sender(
            self.name.clone(),
            qualified_id.clone(),
            label,
            self.audio_nics.clone(),
            self.dscp,
            config,
            monitoring.clone(),
            &self.subsys,
            self.clock.clone(),
        )
        .await?;

        // self.tx_names.insert(id, name.clone());
        self.txs.insert(id, sender_api.clone());

        info!("Sender {qualified_id} successfully created.");
        Ok((sender_api, monitoring, self.clock.clone()))
    }

    async fn destroy_sender(&mut self, id: SessionId) -> SenderInternalResult<()> {
        info!("Destroying sender '{id}' …");

        let Some(api) = self.txs.remove(&id) else {
            return Err(SenderInternalError::NoSuchSender(id));
        };

        api.stop();

        info!("Sender '{id}' successfully destroyed.");

        Ok(())
    }

    async fn create_receiver(
        &mut self,
        config: ReceiverConfig,
    ) -> ReceiverInternalResult<(ReceiverApi, Monitoring, Clock)> {
        let id = config.id;
        let label = config.label.clone();
        let qualified_id = format!("{}/rx/{}", self.name, id);
        info!("Creating receiver '{label}' ({qualified_id}) …");
        self.check_sample_rate(config.audio_format.sample_rate)?;

        let clock = self.clock.clone();
        let monitoring = self.monitoring.child(qualified_id.clone());
        let receiver_api = start_receiver(
            self.name.clone(),
            qualified_id.clone(),
            label,
            self.audio_nics.clone(),
            config,
            clock.clone(),
            monitoring.clone(),
            &self.subsys,
        )
        .await?;

        // self.rx_names.insert(id, name.clone());
        self.rxs.insert(id, receiver_api.clone());

        info!("Receiver {qualified_id} successfully created.");
        Ok((receiver_api, monitoring, clock))
    }

    async fn destroy_receiver(&mut self, id: SessionId) -> ReceiverInternalResult<()> {
        info!("Destroying receiver '{id}' …");

        let Some(api) = self.rxs.remove(&id) else {
            return Err(ReceiverInternalError::NoSuchReceiver(id));
        };

        api.stop().await;

        info!("Receiver '{id}' successfully destroyed.");

        Ok(())
    }
}

/// Measurements of the clock (offsets, rates) are reported at most this often. Events (a PHC becoming
/// unusable, a failover, …) are reported right away.
const CLOCK_STATUS_INTERVAL: Duration = Duration::from_secs(1);

/// Report what the clock follows and, for a clock following PHCs, their status.
fn monitor_clock(subsys: &Subsystem, clock: &Clock, monitoring: Monitoring) {
    monitoring.vsc_stats(VscStatsReport::ClockSource(clock.source()));
    let Some(mut status) = clock.phc_status() else {
        return;
    };

    subsys.spawn("clock-monitoring", async move |s: Subsystem| {
        let mut interval = tokio::time::interval(CLOCK_STATUS_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut reported: Option<PhcStatus> = None;
        loop {
            let urgent = select! {
                _ = s.shutdown_requested() => break,
                changed = status.changed() => {
                    if changed.is_err() {
                        // the clock is gone
                        break;
                    }
                    true
                }
                _ = interval.tick() => false,
            };
            let current = status.borrow_and_update().clone();
            let report = match &reported {
                None => true,
                Some(reported) if urgent => reported.state_differs(&current),
                Some(reported) => *reported != current,
            };
            if report {
                monitoring.vsc_stats(VscStatsReport::PhcStatus(Box::new(current.clone())));
                reported = Some(current);
            }
        }
        Ok::<(), VscInternalError>(())
    });
}

fn check_sample_rate(stream: FramesPerSecond, vsc: FramesPerSecond) -> Result<(), ConfigError> {
    if stream == vsc {
        Ok(())
    } else {
        Err(ConfigError::SampleRateMismatch { stream, vsc })
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn streams_must_match_the_vsc_sample_rate() {
        assert!(check_sample_rate(48_000, 48_000).is_ok());
        assert!(matches!(
            check_sample_rate(96_000, 48_000),
            Err(ConfigError::SampleRateMismatch {
                stream: 96_000,
                vsc: 48_000
            })
        ));
    }
}
