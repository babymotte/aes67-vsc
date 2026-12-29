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
use crate::receiver::ReceiverControl;
use crate::sender::config::SenderConfig;
use crate::sender::{SenderControl, start_sender};
use crate::time::{Clock, PhcStatus, PtpStatus};
use crate::{
    error::{
        ConfigError, ReceiverInternalError, ReceiverInternalResult, ToBoxedResult, VscApiResult,
        VscInternalError, VscInternalResult,
    },
    receiver::{api::ReceiverApi, config::ReceiverConfig, start_receiver},
    sender::api::SenderApi,
};
use pnet::datalink::NetworkInterface;
use std::{collections::HashMap, time::Duration};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::{select, time::MissedTickBehavior};
use tosub::Subsystem;
use tracing::info;

type ApiMessageSender = mpsc::Sender<VscApiMessage>;

enum VscApiMessage {
    CreateSender(
        SenderConfig,
        oneshot::Sender<SenderInternalResult<(SenderApi, Monitoring, Clock)>>,
    ),
    UpdateSender(SenderConfig, oneshot::Sender<SenderInternalResult<()>>),
    DestroySenderById(SessionId, oneshot::Sender<SenderInternalResult<()>>),
    CreateReceiver(
        ReceiverConfig,
        oneshot::Sender<ReceiverInternalResult<(ReceiverApi, Monitoring, Clock)>>,
    ),
    UpdateReceiver(
        ReceiverConfig,
        oneshot::Sender<ReceiverInternalResult<ReceiverConfig>>,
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

    /// Change the configuration of a running sender without interrupting it. The audio format and the
    /// packet time cannot be changed this way: that fails with an error for which
    /// [`VscApiError::restart_required`] is true, and the sender then needs to be destroyed and created
    /// again. The sender keeps running unchanged whenever the update fails.
    pub async fn update_sender(&self, config: SenderConfig) -> VscApiResult<()> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::UpdateSender(config, tx))
            .await
            .ok();
        Ok(rx.await.map_err(SenderInternalError::from)??)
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

    /// Change the configuration of a running receiver without interrupting it. The audio format cannot
    /// be changed this way: that fails with an error for which [`VscApiError::restart_required`] is
    /// true, and the receiver then needs to be destroyed and created again. The receiver keeps running
    /// unchanged whenever the update fails.
    ///
    /// Returns the configuration the receiver runs with now. Its link offset is shared with the
    /// configuration the receiver was created with, so whoever reads the receiver's buffer with a copy
    /// of that follows the new link offset right away.
    pub async fn update_receiver(&self, config: ReceiverConfig) -> VscApiResult<ReceiverConfig> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::UpdateReceiver(config, tx))
            .await
            .ok();
        Ok(rx.await.map_err(ReceiverInternalError::from)??)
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
    txs: HashMap<SessionId, (SenderApi, SenderControl)>,
    rxs: HashMap<SessionId, (ReceiverApi, ReceiverControl)>,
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
                        VscApiMessage::UpdateSender(config, tx) => {
                            respond_later(tx, self.update_sender(config).await);
                        }
                        VscApiMessage::UpdateReceiver(config, tx) => {
                            respond_later(tx, self.update_receiver(config).await);
                        }
                        VscApiMessage::DestroySenderById(id, tx) => {
                            tx.send(self.destroy_sender(id).await).ok();
                        }
                        VscApiMessage::CreateReceiver(config, tx) => {
                            tx.send(self.create_receiver(config).await).ok();
                        }
                        VscApiMessage::DestroyReceiverById(id, tx) => {
                            respond_later(tx, self.destroy_receiver(id));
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
        let (sender_api, control) = start_sender(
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
        self.txs.insert(id, (sender_api.clone(), control));

        info!("Sender {qualified_id} successfully created.");
        Ok((sender_api, monitoring, self.clock.clone()))
    }

    /// Hand a new configuration to a sender. The returned future waits until the sender uses it.
    async fn update_sender(
        &mut self,
        config: SenderConfig,
    ) -> SenderInternalResult<impl Future<Output = SenderInternalResult<()>> + Send + use<>> {
        let id = config.id;
        info!("Updating sender '{id}' …");
        let Some((_, control)) = self.txs.get(&id) else {
            return Err(SenderInternalError::NoSuchSender(id));
        };
        self.check_sample_rate(config.audio_format.sample_rate)?;
        let label = config.label.clone();
        let updated = control.update(config, label).await?;
        Ok(async move {
            updated.await?;
            info!("Sender '{id}' successfully updated.");
            Ok(())
        })
    }

    /// Hand a new configuration to a receiver. The returned future waits until the receiver uses it.
    async fn update_receiver(
        &mut self,
        config: ReceiverConfig,
    ) -> ReceiverInternalResult<
        impl Future<Output = ReceiverInternalResult<ReceiverConfig>> + Send + use<>,
    > {
        let id = config.id;
        info!("Updating receiver '{id}' …");
        let Some((_, control)) = self.rxs.get(&id) else {
            return Err(ReceiverInternalError::NoSuchReceiver(id));
        };
        self.check_sample_rate(config.audio_format.sample_rate)?;
        let label = config.label.clone();
        let updated = control.update(config, label).await?;
        Ok(async move {
            let config = updated.await?;
            info!("Receiver '{id}' successfully updated.");
            Ok(config)
        })
    }

    async fn destroy_sender(&mut self, id: SessionId) -> SenderInternalResult<()> {
        info!("Destroying sender '{id}' …");

        let Some((api, _)) = self.txs.remove(&id) else {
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
        let (receiver_api, control) = start_receiver(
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
        self.rxs.insert(id, (receiver_api.clone(), control));

        info!("Receiver {qualified_id} successfully created.");
        Ok((receiver_api, monitoring, clock))
    }

    /// Remove a receiver. The returned future stops it and waits until it has stopped.
    fn destroy_receiver(
        &mut self,
        id: SessionId,
    ) -> ReceiverInternalResult<impl Future<Output = ReceiverInternalResult<()>> + Send + use<>>
    {
        info!("Destroying receiver '{id}' …");

        let Some((api, _)) = self.rxs.remove(&id) else {
            return Err(ReceiverInternalError::NoSuchReceiver(id));
        };

        Ok(async move {
            api.stop().await;
            info!("Receiver '{id}' successfully destroyed.");
            Ok(())
        })
    }
}

/// Respond to a request once `pending` is done, without keeping other requests waiting. The threads of
/// the streams only look for requests between packets, or every 100 ms while there are none, so many
/// streams changed at once would otherwise add up to a noticeable delay.
fn respond_later<T, E>(
    tx: oneshot::Sender<Result<T, E>>,
    pending: Result<impl Future<Output = Result<T, E>> + Send + 'static, E>,
) where
    T: Send + 'static,
    E: Send + 'static,
{
    match pending {
        Ok(pending) => {
            tokio::spawn(async move { tx.send(pending.await).ok() });
        }
        Err(e) => {
            tx.send(Err(e)).ok();
        }
    }
}

/// Measurements of the clock (offsets, rates) are reported at most this often. Events (a PHC becoming
/// unusable, a failover, …) are reported right away.
const CLOCK_STATUS_INTERVAL: Duration = Duration::from_secs(1);

/// Report what the clock follows and its status: for a clock following PHCs their status, for the
/// internal PTP client its PTP status.
fn monitor_clock(subsys: &Subsystem, clock: &Clock, monitoring: Monitoring) {
    monitoring.vsc_stats(VscStatsReport::ClockSource(clock.source()));
    if let Some(status) = clock.phc_status() {
        monitor_phc_status(subsys, status, monitoring);
    } else if let Some(status) = clock.ptp_status() {
        monitor_ptp_status(subsys, status, monitoring);
    }
}

/// Report the PTP status whenever it changes. It changes at most once per BMCA run, i.e. every few
/// seconds, so there is no need to rate-limit it.
fn monitor_ptp_status(
    subsys: &Subsystem,
    mut status: watch::Receiver<PtpStatus>,
    monitoring: Monitoring,
) {
    subsys.spawn("clock-monitoring", async move |s: Subsystem| {
        loop {
            let current = status.borrow_and_update().clone();
            monitoring.vsc_stats(VscStatsReport::PtpStatus(Box::new(current)));
            select! {
                _ = s.shutdown_requested() => break,
                changed = status.changed() => if changed.is_err() {
                    // the clock is gone
                    break;
                },
            }
        }
        Ok::<(), VscInternalError>(())
    });
}

fn monitor_phc_status(
    subsys: &Subsystem,
    mut status: watch::Receiver<PhcStatus>,
    monitoring: Monitoring,
) {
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

    /// Receivers without packets take up to 100 ms to notice a request. Many of them changed at once must
    /// not wait for each other.
    #[tokio::test(flavor = "multi_thread")]
    async fn many_receivers_are_changed_at_once() {
        use crate::{
            formats::{AudioFormat, FrameFormat, SampleFormat},
            receiver::config::ReceiverLeg,
            time::UnixMediaClock,
        };
        use std::time::Instant;
        use tokio::task::JoinSet;

        // one after another this takes about 50 ms each
        const RECEIVERS: u64 = 16;
        const LIMIT: Duration = Duration::from_millis(400);

        let lo = pnet::datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let config = |id| ReceiverConfig {
            id,
            label: "test".to_owned(),
            audio_format: AudioFormat {
                sample_rate: 48_000,
                frame_format: FrameFormat {
                    channels: 1,
                    sample_format: SampleFormat::L24,
                },
            },
            legs: Legs::single(ReceiverLeg {
                source: std::net::UdpSocket::bind("127.0.0.1:0")
                    .and_then(|it| it.local_addr())
                    .expect("free port"),
                origin_ip: [127, 0, 0, 1].into(),
                rtcp_port: None,
            }),
            rtp_offset: 0,
            channel_labels: vec![],
            link_offset: "4".parse().expect("valid link offset"),
            delay_calculation_interval: None,
            rtcp: false,
            receive_buffer_size: 0,
        };

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _ = tosub::build_root("test")
            .catch_no_signals()
            .no_shutdown_on_stdin_close()
            .with_timeout(Duration::from_secs(10))
            .start_raw(async move |s: Subsystem| {
                let vsc = VirtualSoundCardApi::new(
                    "test".to_owned(),
                    &s,
                    MonitoringBackend::Log,
                    Clock::System(UnixMediaClock::system_clock(48_000)),
                    Legs::single(lo),
                    Dscp::default(),
                )
                .await
                .expect("started");
                let mut apis = Vec::new();
                for id in 0..RECEIVERS {
                    apis.push(vsc.create_receiver(config(id)).await.expect("created"));
                }

                let start = Instant::now();
                let mut updates = JoinSet::new();
                for id in 0..RECEIVERS {
                    let (vsc, config) = (vsc.clone(), config(id));
                    updates.spawn(async move {
                        let source = config.legs.primary.source;
                        let applied = vsc.update_receiver(config).await.expect("updated");
                        assert_eq!((applied.id, applied.legs.primary.source), (id, source));
                    });
                }
                updates.join_all().await;
                let updated = start.elapsed();

                let start = Instant::now();
                let mut stops = JoinSet::new();
                for id in 0..RECEIVERS {
                    let vsc = vsc.clone();
                    stops.spawn(async move { vsc.destroy_receiver(id).await.expect("destroyed") });
                }
                stops.join_all().await;
                done_tx.send((updated, start.elapsed())).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        let (updated, stopped) = done_rx
            .try_recv()
            .expect("test body completed without panicking");
        assert!(updated < LIMIT, "updates took {updated:?}");
        assert!(stopped < LIMIT, "stopping took {stopped:?}");
    }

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
