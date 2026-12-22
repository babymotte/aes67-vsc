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

use crate::engine::{EngineHandle, EngineRt, engine};
use aes67_rs::{
    formats::SessionId,
    monitoring::Monitoring,
    receiver::{api::ReceiverApi, config::ReceiverConfig},
    sender::{api::SenderApi, config::SenderConfig},
    time::Clock,
};
use aes67_rs_vsc_management_agent::{
    IoHandler,
    device::DeviceMonitor,
    error::IoHandlerResult,
    routing::{DeviceConfig, Routing},
};
use miette::{IntoDiagnostic, miette};
use std::{future::Future, time::Duration};
use tokio::{
    select,
    sync::{mpsc, oneshot},
    time::interval,
};
use tosub::Subsystem;
use tracing::{info, warn};

/// How often streams and routings the real-time thread has let go of are dropped.
const COLLECT_INTERVAL: Duration = Duration::from_millis(100);

/// An audio backend that exposes the virtual sound card's device channels to the host and runs the
/// engine's real-time half.
pub trait Backend: Send + Sync + 'static {
    /// Open the audio device with `device`'s channels and start calling `engine` from the real-time
    /// thread, timed by `clock`. The device runs in the returned subsystem, a child of `subsys`, and is
    /// closed when that subsystem is shut down. It publishes its state through `monitor`.
    fn start(
        &self,
        app_id: String,
        subsys: &Subsystem,
        device: DeviceConfig,
        clock: Clock,
        engine: EngineRt,
        monitor: DeviceMonitor,
    ) -> impl Future<Output = miette::Result<Subsystem>> + Send;
}

/// The I/O handler that patches all streams onto one audio device with a fixed number of channels.
#[derive(Clone)]
pub struct MatrixIoHandler {
    tx: mpsc::Sender<Message>,
}

impl MatrixIoHandler {
    pub fn new(subsys: &Subsystem, backend: impl Backend) -> Self {
        let (tx, rx) = mpsc::channel(1);
        subsys.spawn("matrix_io_handler", |s| async move {
            Actor {
                subsys: s,
                rx,
                backend,
                device: None,
            }
            .run()
            .await;
            Ok::<(), miette::Error>(())
        });
        Self { tx }
    }

    async fn request(
        &self,
        message: impl FnOnce(oneshot::Sender<IoHandlerResult<()>>) -> Message,
    ) -> IoHandlerResult<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.tx.send(message(resp_tx)).await.into_diagnostic()?;
        resp_rx.await.into_diagnostic()?
    }
}

type Response = oneshot::Sender<IoHandlerResult<()>>;

/// What the virtual sound card hands over when it starts.
struct VscStart {
    app_id: String,
    subsys: Subsystem,
    clock: Clock,
    device: DeviceConfig,
    routing: Routing,
    monitor: DeviceMonitor,
}

enum Message {
    VscStarted(Box<VscStart>, Response),
    VscStopped(Response),
    RoutingChanged(Routing, Response),
    SenderCreated(SenderApi, SenderConfig, Response),
    SenderDeleted(SessionId, Response),
    ReceiverCreated(ReceiverApi, ReceiverConfig, Monitoring, Response),
    ReceiverDeleted(SessionId, Response),
}

/// The open audio device and the engine feeding it.
struct Device {
    subsys: Subsystem,
    engine: EngineHandle,
}

struct Actor<B: Backend> {
    subsys: Subsystem,
    rx: mpsc::Receiver<Message>,
    backend: B,
    device: Option<Device>,
}

impl<B: Backend> Actor<B> {
    async fn run(mut self) {
        let mut collect = interval(COLLECT_INTERVAL);
        loop {
            select! {
                recv = self.rx.recv() => match recv {
                    Some(msg) => self.process(msg).await,
                    None => break,
                },
                _ = collect.tick() => if let Some(device) = &mut self.device {
                    device.engine.collect();
                },
                _ = self.subsys.shutdown_requested() => break,
            }
        }
        self.stop_device().await;
    }

    async fn process(&mut self, msg: Message) {
        match msg {
            Message::VscStarted(start, resp) => {
                let res = self.start_device(*start).await;
                resp.send(res).ok();
            }
            Message::VscStopped(resp) => {
                self.stop_device().await;
                resp.send(Ok(())).ok();
            }
            Message::RoutingChanged(routing, resp) => {
                let res = self.engine().and_then(|e| {
                    e.set_routing(&routing)
                        .into_diagnostic()
                        .map_err(Into::into)
                });
                resp.send(res).ok();
            }
            Message::SenderCreated(api, config, resp) => {
                let res = self.engine().and_then(|e| {
                    e.add_sender(api, &config)
                        .into_diagnostic()
                        .map_err(Into::into)
                });
                resp.send(res).ok();
            }
            Message::SenderDeleted(id, resp) => {
                let res = match self.engine() {
                    Ok(engine) => match engine.remove_sender(id).await {
                        Ok(true) => Ok(()),
                        Ok(false) => {
                            warn!("The audio engine did not let go of sender {id} in time.");
                            Ok(())
                        }
                        Err(e) => Err(miette!(e).into()),
                    },
                    // the device and with it the engine is gone, so nothing uses the sender anymore
                    Err(_) => Ok(()),
                };
                resp.send(res).ok();
            }
            Message::ReceiverCreated(api, config, monitoring, resp) => {
                let res = self.engine().and_then(|e| {
                    e.add_receiver(api, config, monitoring)
                        .into_diagnostic()
                        .map_err(Into::into)
                });
                resp.send(res).ok();
            }
            Message::ReceiverDeleted(id, resp) => {
                let res = match self.engine() {
                    Ok(engine) => match engine.remove_receiver(id).await {
                        Ok(true) => Ok(()),
                        Ok(false) => {
                            warn!("The audio engine did not let go of receiver {id} in time.");
                            Ok(())
                        }
                        Err(e) => Err(miette!(e).into()),
                    },
                    Err(_) => Ok(()),
                };
                resp.send(res).ok();
            }
        }
    }

    fn engine(&mut self) -> IoHandlerResult<&mut EngineHandle> {
        self.device
            .as_mut()
            .map(|d| &mut d.engine)
            .ok_or_else(|| miette!("the audio device is not open").into())
    }

    async fn start_device(&mut self, start: VscStart) -> IoHandlerResult<()> {
        let VscStart {
            app_id,
            subsys,
            clock,
            device,
            routing,
            monitor,
        } = start;
        self.stop_device().await;

        info!(
            "Opening audio device with {} inputs and {} outputs …",
            device.inputs, device.outputs
        );
        let (mut engine, engine_rt) = engine();
        engine.set_routing(&routing).into_diagnostic()?;
        let device_subsys = self
            .backend
            .start(app_id, &subsys, device, clock, engine_rt, monitor)
            .await?;
        self.device = Some(Device {
            subsys: device_subsys,
            engine,
        });
        info!("Audio device opened.");
        Ok(())
    }

    async fn stop_device(&mut self) {
        if let Some(mut device) = self.device.take() {
            info!("Closing audio device …");
            device.subsys.request_local_shutdown();
            device.subsys.join().await.ok();
            device.engine.collect();
            info!("Audio device closed.");
        }
    }
}

impl IoHandler for MatrixIoHandler {
    async fn vsc_started(
        &self,
        app_id: String,
        subsys: Subsystem,
        clock: Clock,
        device: DeviceConfig,
        routing: Routing,
        monitor: DeviceMonitor,
    ) -> IoHandlerResult<()> {
        let start = VscStart {
            app_id,
            subsys,
            clock,
            device,
            routing,
            monitor,
        };
        self.request(|resp| Message::VscStarted(Box::new(start), resp))
            .await
    }

    async fn vsc_stopped(&self) -> IoHandlerResult<()> {
        self.request(Message::VscStopped).await
    }

    async fn routing_changed(&self, routing: Routing) -> IoHandlerResult<()> {
        self.request(|resp| Message::RoutingChanged(routing, resp))
            .await
    }

    async fn sender_created(
        &self,
        _app_id: String,
        _subsys: Subsystem,
        sender: SenderApi,
        config: SenderConfig,
        _clock: Clock,
        _monitoring: Monitoring,
    ) -> IoHandlerResult<()> {
        self.request(|resp| Message::SenderCreated(sender, config, resp))
            .await
    }

    async fn sender_updated(&self, _config: SenderConfig) -> IoHandlerResult<()> {
        // the channels and the packet time, all the engine knows of a sender, stay the same
        Ok(())
    }

    async fn sender_deleted(&self, id: SessionId) -> IoHandlerResult<()> {
        self.request(|resp| Message::SenderDeleted(id, resp)).await
    }

    async fn receiver_created(
        &self,
        _app_id: String,
        _subsys: Subsystem,
        receiver: ReceiverApi,
        config: ReceiverConfig,
        _clock: Clock,
        monitoring: Monitoring,
    ) -> IoHandlerResult<()> {
        self.request(|resp| Message::ReceiverCreated(receiver, config, monitoring, resp))
            .await
    }

    async fn receiver_updated(&mut self, _config: ReceiverConfig) -> IoHandlerResult<()> {
        // the channels stay the same, and the engine reads with the receiver's original configuration,
        // which shares the link offset with the new one
        Ok(())
    }

    async fn receiver_deleted(&mut self, id: SessionId) -> IoHandlerResult<()> {
        self.request(|resp| Message::ReceiverDeleted(id, resp))
            .await
    }
}
