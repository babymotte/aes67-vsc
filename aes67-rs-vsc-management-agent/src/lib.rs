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

mod autostart;
pub mod config;
mod config_store;
pub mod device;
pub mod error;
pub mod groups;
pub mod multicast_addr_pool;
pub mod names;
mod netinf_watcher;
mod nmos;
mod ravenna;
mod rest;
pub mod routing;
mod stream_status;

use crate::{
    autostart::{Autostart, Decision},
    config_store::ConfigStore,
    device::DeviceMonitor,
    error::{IoHandlerResult, ManagementAgentError, ManagementAgentResult},
    groups::ChannelGroups,
    names::ChannelNames,
    rest::{
        about, app_name, license_texts, refresh_netinfs, std_licenses, vsc_device_channel_names,
        vsc_device_groups, vsc_routing_input, vsc_routing_sender, vsc_rx_config_create,
        vsc_rx_create, vsc_rx_delete, vsc_rx_update, vsc_start, vsc_stop, vsc_tx_config_create,
        vsc_tx_create, vsc_tx_delete, vsc_tx_update,
    },
    routing::{DeviceConfig, ReceiverChannel, Routing},
};
use aes67_rs::{
    config::{Config, PtpMode},
    error::{ConfigError, VscApiError, VscApiResult},
    formats::{Session, SessionId},
    legs::{Leg, Legs},
    monitoring::{Monitoring, MonitoringBackend},
    nic::find_nic_with_name,
    receiver::{
        api::ReceiverApi,
        config::{
            PartialReceiverConfig, ReceiverConfig, ReceiverLeg, RefClk, SessionInfo, SessionLeg,
        },
    },
    sender::{
        api::SenderApi,
        config::{PartialSenderConfig, SenderConfig, SenderLeg},
    },
    time::{Clock, ClockMode, PhcNic, PtpStatus, get_primary_clock},
    vsc::VirtualSoundCardApi,
};
use aes67_rs_discovery::{DiscoveryApi, start_discovery};
use aes67_rs_nmos::{
    connection::{AUTO_PORT, AutoOr, ReceiverSetup, SenderSetup},
    mapping::RoutingChange,
};
use axum::routing::{get, post};
use axum_server::Handle;
use miette::{Context, IntoDiagnostic, Result};
use nmos::{NmosRuntime, PtpClock};
use sdp::SessionDescription;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Cursor,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    select,
    sync::{mpsc, oneshot, watch},
    task::{JoinError, JoinSet},
};
use tosub::Subsystem;
use tracing::{error, info, warn};
use worterbuch::{
    PersistenceMode,
    server::{axum::build_worterbuch_router, common::CloneableWbApi},
};
use worterbuch_client::{Key, KeyValuePair, Worterbuch, topic};

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// How long to wait for the PTP status when the virtual sound card starts, so that senders started right
/// away are announced with the actual grandmaster.
const INITIAL_PTP_STATUS_TIMEOUT: Duration = Duration::from_secs(3);

/// How often the addresses of the audio network interfaces are checked for changes, and, while the
/// virtual sound card should run but doesn't, whether it can be started.
const ADDRESS_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// How often the multicast addresses of the running senders are compared with the ones other senders
/// announce via SAP.
const ADDRESS_CONFLICT_CHECK_INTERVAL: Duration = Duration::from_secs(5);

enum VscApiMessage {
    StartVsc(oneshot::Sender<ManagementAgentResult<()>>),
    StopVsc(oneshot::Sender<ManagementAgentResult<()>>),
    CreateSender(SessionId, oneshot::Sender<ManagementAgentResult<()>>),
    CreateReceiver(SessionId, oneshot::Sender<ManagementAgentResult<()>>),
    UpdateSender(SessionId, oneshot::Sender<ManagementAgentResult<()>>),
    UpdateReceiver(SessionId, oneshot::Sender<ManagementAgentResult<()>>),
    DeleteSender(SessionId, oneshot::Sender<ManagementAgentResult<()>>),
    DeleteReceiver(SessionId, oneshot::Sender<ManagementAgentResult<()>>),
    CreateSenderConfig(oneshot::Sender<ManagementAgentResult<SessionId>>),
    CreateReceiverConfig(
        Option<Sdp>,
        oneshot::Sender<ManagementAgentResult<SessionId>>,
    ),
    SetInputSource(
        usize,
        Option<ReceiverChannel>,
        oneshot::Sender<ManagementAgentResult<()>>,
    ),
    SetSenderOutput(
        SessionId,
        usize,
        Option<usize>,
        oneshot::Sender<ManagementAgentResult<()>>,
    ),
    SetGroups(
        Option<ChannelGroups>,
        oneshot::Sender<ManagementAgentResult<()>>,
    ),
    ApplyChannelNames(oneshot::Sender<ManagementAgentResult<()>>),
    NmosActivateSender(
        SessionId,
        SenderSetup,
        oneshot::Sender<Result<SenderSetup, String>>,
    ),
    NmosActivateReceiver(
        SessionId,
        ReceiverSetup,
        oneshot::Sender<Result<ReceiverSetup, String>>,
    ),
    NmosChangeRouting(RoutingChange, oneshot::Sender<Result<(), String>>),
}

/// How many API messages can be queued. IS-05 activations that are due at the same time can only be carried
/// out together if they are all in the queue.
const API_QUEUE_LENGTH: usize = 256;

/// An IS-05 activation whose configuration is stored: all that is left to do is to switch the stream.
enum PreparedActivation {
    Sender(
        Prepared<SenderConfig>,
        SenderSetup,
        oneshot::Sender<Result<SenderSetup, String>>,
    ),
    Receiver(
        Prepared<ReceiverConfig>,
        ReceiverSetup,
        oneshot::Sender<Result<ReceiverSetup, String>>,
    ),
}

struct Prepared<C> {
    id: SessionId,
    step: SwitchStep<C>,
}

/// What an activation does to its stream.
enum SwitchStep<C> {
    Start,
    /// Hand the new configuration to the running stream.
    Update(Box<C>),
    Stop,
    /// The stream is stopped and stays so.
    Nothing,
}

/// The result of a switch that was carried out while others were.
enum Switched {
    SenderUpdated(Box<SenderConfig>, VscApiResult<()>),
    ReceiverUpdated(VscApiResult<ReceiverConfig>),
    ReceiverStopped(VscApiResult<()>),
}

/// The application that runs the management agent.
#[derive(Debug, Clone)]
pub struct AppInfo {
    /// Identifies the application, also as the root of its worterbuch keys.
    pub id: String,
    /// The version of the application's crate.
    pub version: &'static str,
    /// The third party crates the application is built from, as the JSON array that
    /// `aes67-rs-license-info` generates.
    pub libraries: &'static str,
    /// The licence texts `libraries` refers to by index, as a JSON array of strings from the same
    /// source.
    pub license_texts: &'static str,
    /// The licence notices of the Rust standard library, a gzipped HTML page from the same source.
    pub std_licenses: &'static [u8],
}

/// Optional features of the management agent, which an application turns on.
#[derive(Debug, Clone, Default)]
pub struct ManagementAgentOptions {
    /// Publish the virtual sound card as an NMOS node (IS-04, IS-05, IS-08), see the web UI's Config page.
    pub nmos: bool,
}

#[derive(serde::Deserialize)]
pub struct Sdp {
    pub sdp: Option<SdpSource>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SdpSource {
    Content(String),
    Url(String),
    SessionId(String),
}

#[derive(Clone)]
pub struct ManagementAgentApi {
    api_tx: mpsc::Sender<VscApiMessage>,
    nmos_runtime: watch::Receiver<NmosRuntime>,
    discovery: DiscoveryApi,
}

impl ManagementAgentApi {
    pub fn new(
        subsys: &Subsystem,
        app_id: String,
        wb: Worterbuch,
        io_handler: impl IoHandler + 'static,
    ) -> Self {
        let (api_tx, api_rx) = mpsc::channel(API_QUEUE_LENGTH);
        let (nmos_tx, nmos_runtime) = watch::channel(NmosRuntime::default());

        let discovery = start_discovery(subsys, app_id.clone(), wb.clone());

        let app_idc = app_id.clone();
        let wbc = wb.clone();
        let discc = discovery.clone();
        subsys.spawn("api", |s| async move {
            let api_actor = VscApiActor::new(s, app_idc, api_rx, wbc, io_handler, discc, nmos_tx);
            api_actor.run().await
        });

        Self {
            api_tx,
            nmos_runtime,
            discovery,
        }
    }

    pub(crate) fn nmos_runtime(&self) -> watch::Receiver<NmosRuntime> {
        self.nmos_runtime.clone()
    }

    pub(crate) fn discovery(&self) -> DiscoveryApi {
        self.discovery.clone()
    }

    /// Carry out an IS-05 activation of sender `id`.
    pub(crate) async fn nmos_activate_sender(
        &self,
        id: SessionId,
        request: SenderSetup,
    ) -> Result<SenderSetup, String> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::NmosActivateSender(id, request, tx))
            .await
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    }

    /// Carry out an IS-05 activation of receiver `id`.
    pub(crate) async fn nmos_activate_receiver(
        &self,
        id: SessionId,
        request: ReceiverSetup,
    ) -> Result<ReceiverSetup, String> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::NmosActivateReceiver(id, request, tx))
            .await
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    }

    /// Carry out an IS-08 activation.
    pub(crate) async fn nmos_change_routing(&self, change: RoutingChange) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::NmosChangeRouting(change, tx))
            .await
            .map_err(|e| e.to_string())?;
        rx.await.map_err(|e| e.to_string())?
    }

    pub async fn start_vsc(&self) -> ManagementAgentResult<()> {
        info!("Starting VSC …");
        let (tx, rx) = oneshot::channel();

        self.api_tx.send(VscApiMessage::StartVsc(tx)).await?;

        rx.await??;

        info!("VSC started.");

        Ok(())
    }

    pub async fn stop_vsc(&self) -> ManagementAgentResult<()> {
        info!("Stopping VSC …");
        let (tx, rx) = oneshot::channel();

        self.api_tx.send(VscApiMessage::StopVsc(tx)).await?;

        rx.await??;

        Ok(())
    }
    /// Returns the ID of the new sender.
    pub async fn create_sender_config(&self) -> ManagementAgentResult<SessionId> {
        info!("Creating sender config …");
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::CreateSenderConfig(tx))
            .await?;

        rx.await?
    }
    /// Returns the ID of the new receiver.
    pub async fn create_receiver_config(
        &self,
        sdp: Option<Sdp>,
    ) -> ManagementAgentResult<SessionId> {
        info!("Creating receiver config …");
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::CreateReceiverConfig(sdp, tx))
            .await?;

        rx.await?
    }

    pub async fn create_sender(&self, id: SessionId) -> ManagementAgentResult<()> {
        info!("Instantiating sender {id} …");
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::CreateSender(id, tx))
            .await?;

        rx.await??;

        Ok(())
    }

    pub async fn create_receiver(&self, id: SessionId) -> ManagementAgentResult<()> {
        info!("Instantiating receiver {id} …");
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::CreateReceiver(id, tx))
            .await?;

        rx.await??;

        Ok(())
    }

    pub async fn update_sender(&self, id: SessionId) -> ManagementAgentResult<()> {
        info!("Updating sender {id} …");
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::UpdateSender(id, tx))
            .await?;

        rx.await??;

        Ok(())
    }

    pub async fn update_receiver(&self, id: SessionId) -> ManagementAgentResult<()> {
        info!("Updating receiver {id} …");
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::UpdateReceiver(id, tx))
            .await?;

        rx.await??;

        Ok(())
    }

    pub async fn delete_sender(&self, id: SessionId) -> ManagementAgentResult<()> {
        info!("Deleting sender {id} …");
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::DeleteSender(id, tx))
            .await?;

        rx.await??;

        Ok(())
    }

    pub async fn delete_receiver(&self, id: SessionId) -> ManagementAgentResult<()> {
        info!("Deleting receiver {id} …");
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::DeleteReceiver(id, tx))
            .await?;

        rx.await??;

        Ok(())
    }

    /// Patch a receiver channel to a device input, or unpatch the input.
    pub async fn set_input_source(
        &self,
        input: usize,
        source: Option<ReceiverChannel>,
    ) -> ManagementAgentResult<()> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::SetInputSource(input, source, tx))
            .await?;
        rx.await?
    }

    /// Configure the channel groups of the device, or go back to stereo pairs with `None`.
    pub async fn set_groups(&self, groups: Option<ChannelGroups>) -> ManagementAgentResult<()> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::SetGroups(groups, tx))
            .await?;
        rx.await?
    }

    /// Have the audio device apply the current channel names even though that interrupts audio.
    pub async fn apply_channel_names(&self) -> ManagementAgentResult<()> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::ApplyChannelNames(tx))
            .await?;
        rx.await?
    }

    /// Patch a sender channel to a device output, or unpatch it.
    pub async fn set_sender_output(
        &self,
        sender: SessionId,
        channel: usize,
        output: Option<usize>,
    ) -> ManagementAgentResult<()> {
        let (tx, rx) = oneshot::channel();
        self.api_tx
            .send(VscApiMessage::SetSenderOutput(sender, channel, output, tx))
            .await?;
        rx.await?
    }
}

struct VscApiActor<IOH: IoHandler> {
    subsys: Subsystem,
    rx: mpsc::Receiver<VscApiMessage>,
    wb: Worterbuch,
    app_id: String,
    vsc_api: Option<VirtualSoundCardApi>,
    /// While the virtual sound card runs: the subsystem everything it started runs in
    vsc_session: Option<VscSession>,
    io_handler: IOH,
    discovery: DiscoveryApi,
    /// Status of the PTP daemon synchronizing the clock, if it is monitored
    ptp_status: Option<watch::Receiver<PtpStatus>>,
    /// The reference clock announced in the senders' SDP
    refclk: RefClk,
    /// Senders that are running and announced
    running_senders: BTreeSet<SessionId>,
    /// Receivers that are running
    running_receivers: BTreeSet<SessionId>,
    /// While the virtual sound card runs: its audio network interfaces and their last known IPv4
    /// addresses, which the senders' session descriptions are based on
    audio_addresses: Option<Legs<AudioAddress>>,
    /// Starts the virtual sound card when it should run but doesn't
    autostart: Autostart,
    /// The device channels of the running virtual sound card, or the configured ones while it is stopped
    device: DeviceConfig,
    /// Which stream channels are patched to which device channels
    routing: Routing,
    /// The channel groups configured in the web UI, if they are not the default stereo pairs
    groups: Option<ChannelGroups>,
    /// The channel groups in effect, for the audio device
    groups_tx: watch::Sender<ChannelGroups>,
    /// The names of the device channels, for the audio device
    channel_names: watch::Sender<ChannelNames>,
    /// Tells the audio device to apply the names even though that interrupts audio
    apply_channel_names: watch::Sender<()>,
    /// The session descriptions of the announced senders
    announced: BTreeMap<SessionId, String>,
    /// The announced senders with a secondary leg
    redundant_announced: BTreeSet<SessionId>,
    /// What the NMOS node needs to know about the running virtual sound card
    nmos_runtime: watch::Sender<NmosRuntime>,
    /// Running senders whose multicast address another sender announces via SAP, as last reported
    address_conflicts: BTreeMap<SessionId, Vec<AddressConflict>>,
}

/// Another sender announces (via SAP) the multicast address one of our senders sends to.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddressConflict {
    /// The multicast address both send to
    pub address: IpAddr,
    /// Session ID of the other sender's announcement (a string, it may exceed the safe integer range
    /// of JSON numbers)
    pub session_id: String,
    /// Session name of the other sender's announcement
    pub name: String,
    /// Unicast address of the other sender's announcement (the `o=` line)
    pub origin: String,
}

/// A session announced via SAP, reduced to what is needed to avoid its multicast addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AnnouncedSession {
    id: u64,
    name: String,
    origin: String,
    /// The connection addresses of the session and all its media
    destinations: Vec<IpAddr>,
}

impl AnnouncedSession {
    /// Reads a session description; `None` if it cannot be parsed.
    fn parse(sdp: &str) -> Option<Self> {
        let sdp = sdp::SessionDescription::unmarshal(&mut Cursor::new(sdp)).ok()?;
        let mut destinations = Vec::new();
        for connection in sdp.connection_information.iter().chain(
            sdp.media_descriptions
                .iter()
                .filter_map(|it| it.connection_information.as_ref()),
        ) {
            if let Some(ip) = connection
                .address
                .as_ref()
                .and_then(|it| it.address.split('/').next()?.parse::<IpAddr>().ok())
                && !destinations.contains(&ip)
            {
                destinations.push(ip);
            }
        }
        Some(Self {
            id: sdp.origin.session_id,
            name: sdp.session_name,
            origin: sdp.origin.unicast_address,
            destinations,
        })
    }
}

/// The first multicast address of the agent's range (`239.69.67.1` … `239.69.255.255`, then
/// `239.69.0.1` … `239.69.66.255`) that is not `taken`.
fn free_multicast_address(taken: &BTreeSet<IpAddr>) -> Option<IpAddr> {
    (67..=255)
        .chain(0..67)
        .flat_map(|prefix| (1..=255).map(move |j| IpAddr::V4(Ipv4Addr::from([239, 69, prefix, j]))))
        .find(|candidate| !taken.contains(candidate))
}

/// For each of `own` senders (ID and multicast address), the sessions announced by others that use the
/// same address. Announcements of `own_ids` are our own.
fn address_conflicts(
    own: &[(SessionId, IpAddr)],
    own_ids: &BTreeSet<SessionId>,
    announced: &[AnnouncedSession],
) -> BTreeMap<SessionId, Vec<AddressConflict>> {
    let mut conflicts: BTreeMap<SessionId, Vec<AddressConflict>> = BTreeMap::new();
    for (id, address) in own {
        for session in announced
            .iter()
            .filter(|it| !own_ids.contains(&it.id) && it.destinations.contains(address))
        {
            conflicts.entry(*id).or_default().push(AddressConflict {
                address: *address,
                session_id: session.id.to_string(),
                name: session.name.clone(),
                origin: session.origin.clone(),
            });
        }
    }
    conflicts
}

/// A running virtual sound card: its clock, streams and monitoring run in `subsys`, so stopping it
/// stops all of them.
struct VscSession {
    subsys: Subsystem,
    /// statime keeps global state that cannot be cleaned up, so a virtual sound card that follows
    /// it can only be stopped by exiting the application.
    statime: bool,
}

/// The last known IPv4 address of an audio network interface.
struct AudioAddress {
    nic: String,
    /// Kept while the interface has no address, e.g. while its link is down
    address: Option<Ipv4Addr>,
}

/// The current IPv4 address of a network interface, if it exists and has one.
fn is_rtsp_url(url: &str) -> bool {
    url.trim()
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("rtsp://"))
}

/// Retrieve a session description from an RTSP server, as RAVENNA senders offer them.
async fn describe_rtsp(url: &str) -> Result<String, ConfigError> {
    let unavailable =
        |e: aes67_rs_discovery::rtsp::RtspError| ConfigError::SdpUnavailable(format!("{url}: {e}"));
    let url = aes67_rs_discovery::rtsp::RtspUrl::parse(url).map_err(unavailable)?;
    aes67_rs_discovery::rtsp::client::describe(
        &url,
        aes67_rs_discovery::rtsp::client::DEFAULT_TIMEOUT,
    )
    .await
    .map_err(unavailable)
}

fn current_ipv4(nic: &str) -> Option<Ipv4Addr> {
    find_nic_with_name(nic)
        .ok()?
        .ips
        .iter()
        .find_map(|it| match it.ip() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
}

impl<IOH: IoHandler> VscApiActor<IOH> {
    fn new(
        subsys: Subsystem,
        app_id: String,
        rx: mpsc::Receiver<VscApiMessage>,
        wb: Worterbuch,
        io_handler: IOH,
        discovery: DiscoveryApi,
        nmos_runtime: watch::Sender<NmosRuntime>,
    ) -> Self {
        let channel_names = names::start(&subsys, app_id.clone(), wb.clone());
        Self {
            subsys,
            rx,
            wb,
            app_id,
            vsc_api: None,
            vsc_session: None,
            io_handler,
            discovery,
            ptp_status: None,
            refclk: RefClk::Traceable,
            running_senders: BTreeSet::new(),
            running_receivers: BTreeSet::new(),
            audio_addresses: None,
            autostart: Autostart::default(),
            device: DeviceConfig::default(),
            routing: Routing::default(),
            groups: None,
            groups_tx: watch::Sender::new(ChannelGroups::default()),
            channel_names,
            apply_channel_names: watch::Sender::new(()),
            announced: BTreeMap::new(),
            redundant_announced: BTreeSet::new(),
            nmos_runtime,
            address_conflicts: BTreeMap::new(),
        }
    }

    fn store(&self) -> ConfigStore<'_> {
        ConfigStore::new(&self.wb, &self.app_id)
    }

    async fn run(mut self) -> Result<()> {
        self.load_routing().await;
        let mut address_check = tokio::time::interval(ADDRESS_CHECK_INTERVAL);
        address_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut conflict_check = tokio::time::interval(ADDRESS_CONFLICT_CHECK_INTERVAL);
        conflict_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            select! {
                _ = address_check.tick() => {
                    self.check_audio_addresses().await;
                    self.check_autostart().await;
                },
                _ = conflict_check.tick() => self.check_address_conflicts().await,
                recv = self.rx.recv() => {
                    let mut next = recv;
                    while let Some(msg) = next {
                        next = self.process_api_message(msg).await?;
                        self.publish_nmos_runtime();
                    }
                },
                changed = ptp_status_changed(&mut self.ptp_status) => match changed {
                    Ok(()) => self.ptp_status_changed().await,
                    // the clock is no longer monitored, keep announcing the last known reference clock
                    Err(_) => self.ptp_status = None,
                },
                _ = self.subsys.shutdown_requested() => break,
            }
            self.publish_nmos_runtime();
        }

        Ok(())
    }

    /// Tell the NMOS node about running streams and the clock, if anything changed.
    fn publish_nmos_runtime(&self) {
        // the clock as the senders' session descriptions reference it
        let status = self
            .ptp_status
            .as_ref()
            .and_then(|status| match &*status.borrow() {
                PtpStatus::Available(info) => Some((info.grandmaster_identity.0, info.gm_present)),
                _ => None,
            });
        let ptp = match &self.refclk {
            RefClk::Traceable => Some(PtpClock {
                gmid: status.map(|(gmid, _)| gmid).unwrap_or_default(),
                locked: status.is_none_or(|(_, locked)| locked),
                traceable: true,
            }),
            RefClk::Master { mac, .. } => parse_eui64(mac).map(|gmid| PtpClock {
                gmid,
                locked: status.is_none_or(|(_, locked)| locked),
                traceable: false,
            }),
            RefClk::Other(_) => None,
        };
        let runtime = NmosRuntime {
            running_senders: self.running_senders.clone(),
            running_receivers: self.running_receivers.clone(),
            sdps: self.announced.clone(),
            ptp,
            device: self.device,
            routing: self.routing.clone(),
        };
        self.nmos_runtime.send_if_modified(|current| {
            if *current == runtime {
                return false;
            }
            *current = runtime;
            true
        });
    }

    /// Process a message. Returns the message to process next, if one was taken from the queue but not
    /// processed.
    async fn process_api_message(&mut self, msg: VscApiMessage) -> Result<Option<VscApiMessage>> {
        match msg {
            // an explicit start or stop states whether the virtual sound card should run, also after
            // a failed start and across restarts
            VscApiMessage::StartVsc(tx) => {
                self.set_autostart(true).await;
                let _ = tx.send(self.start_vsc().await);
            }
            VscApiMessage::StopVsc(tx) => {
                self.set_autostart(false).await;
                self.autostart.reset();
                let _ = tx.send(self.stop_vsc().await);
            }

            VscApiMessage::CreateSenderConfig(tx) => {
                let _ = tx.send(self.create_sender_config().await);
            }
            VscApiMessage::CreateReceiverConfig(sdp, tx) => {
                let _ = tx.send(self.create_receiver_config(sdp).await);
            }
            VscApiMessage::CreateSender(id, tx) => {
                let _ = tx.send(self.create_sender(id).await);
            }
            VscApiMessage::CreateReceiver(id, tx) => {
                let _ = tx.send(self.create_receiver(id).await);
            }
            VscApiMessage::UpdateSender(id, tx) => {
                let _ = tx.send(self.update_sender(id).await);
            }
            VscApiMessage::UpdateReceiver(id, tx) => {
                let _ = tx.send(self.update_receiver(id).await);
            }
            VscApiMessage::DeleteSender(id, tx) => {
                let _ = tx.send(self.delete_sender(id).await);
            }
            VscApiMessage::DeleteReceiver(id, tx) => {
                let _ = tx.send(self.delete_receiver(id).await);
            }
            VscApiMessage::SetInputSource(input, source, tx) => {
                let _ = tx.send(self.set_input_source(input, source).await);
            }
            VscApiMessage::SetSenderOutput(sender, channel, output, tx) => {
                let _ = tx.send(self.set_sender_output(sender, channel, output).await);
            }
            VscApiMessage::ApplyChannelNames(tx) => {
                let _ = tx.send(self.apply_channel_names().await);
            }
            VscApiMessage::SetGroups(groups, tx) => {
                let _ = tx.send(self.set_groups(groups).await);
            }
            msg @ (VscApiMessage::NmosActivateSender(..)
            | VscApiMessage::NmosActivateReceiver(..)) => {
                return Ok(self.nmos_activate(msg).await);
            }
            VscApiMessage::NmosChangeRouting(change, tx) => {
                let _ = tx.send(self.nmos_change_routing(change).await);
            }
        };

        Ok(None)
    }

    async fn set_autostart(&self, autostart: bool) {
        if let Err(e) = self
            .wb
            .set(topic!(self.app_id, "config", "autostart"), autostart)
            .await
        {
            warn!("Could not store whether the VSC should be started automatically: {e}");
        }
    }

    async fn autostart_enabled(&self) -> bool {
        self.wb
            .get(topic!(self.app_id, "config", "autostart"))
            .await
            .ok()
            .flatten()
            .unwrap_or(false)
    }

    /// Start the virtual sound card if it should run but doesn't, as soon as the network interfaces it is
    /// configured to use exist, see [`Autostart`].
    async fn check_autostart(&mut self) {
        if self.vsc_session.is_some() || !self.autostart_enabled().await {
            self.autostart.reset();
            return;
        }
        let config = match Config::load(&self.app_id, &self.wb).await {
            Ok(config) => config,
            Err(e) => {
                warn!("Could not load the configuration to start the VSC automatically: {e}");
                return;
            }
        };
        let nics = autostart::snapshot(&autostart::configured_nics(&config));
        match self.autostart.check(Instant::now(), nics) {
            Decision::Wait => {}
            Decision::WaitForNics(missing) => info!(
                "The VSC will be started as soon as its network interface(s) {} exist.",
                missing.join(", ")
            ),
            Decision::Start => {
                info!("Starting the VSC automatically …");
                match self.start_vsc().await {
                    Ok(()) => info!("VSC started."),
                    // it runs, only some of its streams could not be started
                    Err(e) if self.vsc_session.is_some() => {
                        warn!("VSC started, but not all of its streams: {e}")
                    }
                    Err(e) => {
                        let retry = self.autostart.failed(Instant::now());
                        warn!(
                            "Could not start the VSC, trying again in {} s or when its network interfaces change: {e}",
                            retry.as_secs()
                        );
                    }
                }
            }
        }
    }

    async fn start_vsc(&mut self) -> ManagementAgentResult<()> {
        if self.vsc_api.is_some() {
            return Err(VscApiError::AlreadyRunning.into());
        }

        let config = Config::load(&self.app_id, &self.wb).await?;

        info!("Starting AES67-VSC …");
        info!("Using configuration: {:?}", config);

        let Some(subsys) = self.subsys.spawn("vsc", async |s: Subsystem| {
            s.shutdown_requested().await;
            Ok::<(), ManagementAgentError>(())
        }) else {
            return Err(VscApiError::NotRunning.into());
        };
        let statime = matches!(config.ptp, Some(PtpMode::Internal { .. }));

        if let Err(e) = self.start_vsc_in(&subsys, config).await {
            // undo what has been started so far
            self.discovery.stop_sap_discovery().await;
            subsys.request_local_shutdown();
            subsys.join().await.ok();
            self.ptp_status = None;
            return Err(e);
        }
        self.vsc_session = Some(VscSession { subsys, statime });

        self.autostart_senders().await?;

        self.autostart_receivers().await?;

        Ok(())
    }

    /// Start the clock, SAP and the virtual sound card itself in `subsys`.
    async fn start_vsc_in(
        &mut self,
        subsys: &Subsystem,
        config: Config,
    ) -> ManagementAgentResult<()> {
        let name = self.app_id.clone();
        let wb = self.wb.clone();
        let clock_mode = config.ptp.map(|ptp| match ptp {
            PtpMode::System => ClockMode::System,
            PtpMode::Phc {
                nic,
                ptp4l_socket,
                secondary_nic,
                secondary_ptp4l_socket,
            } => ClockMode::Phc {
                nics: Legs {
                    primary: PhcNic {
                        name: nic,
                        ptp4l_socket,
                    },
                    // the web UI stores an empty name for "none"
                    secondary: secondary_nic
                        .filter(|it| !it.trim().is_empty())
                        .map(|name| PhcNic {
                            name,
                            ptp4l_socket: secondary_ptp4l_socket,
                        }),
                },
                subsys,
            },
            PtpMode::Internal { nic } => ClockMode::Internal {
                nics: Legs::single(nic),
            },
        });
        let clock = get_primary_clock(name.clone(), clock_mode, config.audio.sample_rate)?;
        self.watch_ptp_status(&clock).await;
        let io_clock = clock.clone();

        let audio_nics = config.audio.nic.clone().try_map(find_nic_with_name)?;

        self.discovery
            .start_sap_discovery(config.audio.nic.clone())
            .await?;

        let vsc_api = VirtualSoundCardApi::new(
            name,
            subsys,
            MonitoringBackend::Worterbuch(wb),
            clock,
            audio_nics,
            config.audio.dscp,
        )
        .await?;

        self.load_routing().await;
        self.prune_routing().await;
        self.publish_routing().await;
        self.publish_groups().await;
        // the audio device may only be able to name its channels when it is opened
        names::refresh(&self.wb, &self.app_id, &self.channel_names).await;
        if let Err(e) = self
            .io_handler
            .vsc_started(
                self.app_id.clone(),
                subsys.clone(),
                io_clock,
                self.device,
                self.routing.clone(),
                self.device_monitor(),
            )
            .await
        {
            if let Err(e) = vsc_api.close().await {
                warn!("Could not stop the virtual sound card: {e}");
            }
            return Err(e.into());
        }

        self.vsc_api = Some(vsc_api);
        self.audio_addresses = Some(config.audio.nic.clone().map(|nic| AudioAddress {
            address: current_ipv4(&nic),
            nic,
        }));

        Ok(())
    }

    async fn autostart_senders(&mut self) -> Result<(), ManagementAgentError> {
        info!("Autostarting senders …");
        let senders = self
            .wb
            .pget::<bool>(topic!(self.app_id, "config", "tx", "?", "autostart"))
            .await?;

        let senders_to_autostart = senders
            .into_iter()
            .filter_map(|kvp| if kvp.value { Some(kvp.key) } else { None });

        for sender in senders_to_autostart {
            let Some(id) = sender.split('/').nth(3).and_then(|id| id.parse().ok()) else {
                warn!("Could not parse sender id from key {}", sender);
                continue;
            };
            if let Err(e) = self
                .create_sender(id)
                .await
                .into_diagnostic()
                .wrap_err_with(|| format!("Could not autostart sender {}", id))
            {
                error!("{e}");
                eprintln!("{e:?}");
            }
        }

        Ok(())
    }

    async fn autostart_receivers(&mut self) -> Result<(), ManagementAgentError> {
        info!("Autostarting receivers …");
        let receivers = self
            .wb
            .pget::<bool>(topic!(self.app_id, "config", "rx", "?", "autostart"))
            .await?;

        let receivers_to_autostart = receivers
            .into_iter()
            .filter_map(|kvp| if kvp.value { Some(kvp.key) } else { None });

        let _: () = for receiver in receivers_to_autostart {
            let Some(id) = receiver.split('/').nth(3).and_then(|id| id.parse().ok()) else {
                warn!("Could not parse receiver id from key {}", receiver);
                continue;
            };
            if let Err(e) = self
                .create_receiver(id)
                .await
                .into_diagnostic()
                .wrap_err_with(|| format!("Could not autostart receiver {}", id))
            {
                error!("{e}");
                eprintln!("{e:?}");
            }
        };
        Ok(())
    }

    async fn stop_vsc(&mut self) -> ManagementAgentResult<()> {
        let Some(session) = self.vsc_session.take() else {
            return Err(VscApiError::NotRunning.into());
        };

        if session.statime {
            info!("The clock follows statime, which cannot be stopped cleanly; exiting …");
            self.subsys.request_global_shutdown();
            return Ok(());
        }

        info!("Stopping AES67-VSC …");

        // the streams first, each with its I/O client before its core, as when deleting them; their
        // autostart flags are kept, so they are started again with the virtual sound card
        for id in self.running_senders.clone() {
            if let Err(e) = self.delete_sender(id).await {
                warn!("Could not stop sender {id}: {e}");
            }
        }
        for id in self.running_receivers.clone() {
            if let Err(e) = self.delete_receiver(id).await {
                warn!("Could not stop receiver {id}: {e}");
            }
        }
        self.running_senders.clear();
        self.running_receivers.clear();
        self.announced.clear();
        self.redundant_announced.clear();

        if let Err(e) = self.io_handler.vsc_stopped().await {
            warn!("Could not stop the audio device: {e}");
        }
        self.device_monitor().clear().await;

        if let Some(vsc_api) = self.vsc_api.take()
            && let Err(e) = vsc_api.close().await
        {
            warn!("Could not stop the virtual sound card: {e}");
        }
        self.discovery.stop_sap_discovery().await;
        // whatever else ran for the virtual sound card, e.g. the clock
        session.subsys.request_local_shutdown();
        session.subsys.join().await.ok();

        self.ptp_status = None;
        self.refclk = RefClk::Traceable;
        self.audio_addresses = None;

        info!("AES67-VSC stopped.");

        Ok(())
    }

    /// Follow the PTP status of the clock, waiting briefly for the first one.
    async fn watch_ptp_status(&mut self, clock: &Clock) {
        let Some(mut status) = clock.ptp_status() else {
            self.ptp_status = None;
            return;
        };
        let timed_out = tokio::time::timeout(
            INITIAL_PTP_STATUS_TIMEOUT,
            status.wait_for(|it| *it != PtpStatus::Unknown),
        )
        .await
        .is_err();
        if timed_out {
            warn!(
                "No PTP status yet, senders are announced with the last known or a traceable reference clock for now."
            );
        }
        self.ptp_status = Some(status);
        self.update_refclk();
    }

    /// Update the reference clock from the PTP status. Returns whether it changed.
    fn update_refclk(&mut self) -> bool {
        let Some(status) = &self.ptp_status else {
            return false;
        };
        let Some(refclk) = changed_refclk(&self.refclk, &status.borrow()) else {
            return false;
        };
        info!("Reference clock of senders is now {refclk}.");
        self.refclk = refclk;
        true
    }

    async fn ptp_status_changed(&mut self) {
        if !self.update_refclk() {
            return;
        }
        // receivers only pick up the new reference clock from a new session version
        for id in self.running_senders.clone() {
            if let Err(e) = self.reannounce_session(id).await {
                error!("Could not re-announce session {id} with new reference clock: {e}");
            }
        }
    }

    /// Re-announce the senders when an audio network interface got a different address (e.g. a new DHCP
    /// lease after its link was down), since their session descriptions name the sending address.
    async fn check_audio_addresses(&mut self) {
        let Some(addresses) = &mut self.audio_addresses else {
            return;
        };
        let mut changed = false;
        for leg in [Some(&mut addresses.primary), addresses.secondary.as_mut()]
            .into_iter()
            .flatten()
        {
            let Some(current) = current_ipv4(&leg.nic) else {
                continue;
            };
            if leg.address != Some(current) {
                info!(
                    "Audio network interface {} has a new address {current}.",
                    leg.nic
                );
                leg.address = Some(current);
                changed = true;
            }
        }
        if !changed {
            return;
        }
        for id in self.running_senders.clone() {
            if let Err(e) = self.reannounce_session(id).await {
                error!("Could not re-announce session {id} with new address: {e}");
            }
        }
    }

    /// Warn (log and `<app id>/tx/<id>/addressConflicts`) when another sender announces the multicast
    /// address of one of the running senders, e.g. another instance that picked the same address while it
    /// had not seen this one's announcement yet. The senders keep their addresses: moving a running stream
    /// would cut off its receivers.
    async fn check_address_conflicts(&mut self) {
        if self.running_senders.is_empty() && self.address_conflicts.is_empty() {
            return;
        }
        let (own, announced) =
            match tokio::try_join!(self.own_sender_destinations(), self.announced_sessions()) {
                Ok(it) => it,
                Err(e) => {
                    warn!("Could not check the senders' multicast addresses for conflicts: {e}");
                    return;
                }
            };
        let own_ids = own.iter().map(|(id, _)| *id).collect();
        let running: Vec<_> = own
            .into_iter()
            .filter(|(id, _)| self.running_senders.contains(id))
            .collect();
        let conflicts = address_conflicts(&running, &own_ids, &announced);

        for (id, list) in &conflicts {
            if self.address_conflicts.get(id) == Some(list) {
                continue;
            }
            for c in list {
                warn!(
                    "Multicast address {} of sender {id} is also announced by session '{}' ({}) from {}; \
                     receivers that do not filter by source address will mix both streams.",
                    c.address, c.name, c.session_id, c.origin
                );
            }
            if let Err(e) = self
                .wb
                .set_async(topic!(self.app_id, "tx", id, "addressConflicts"), list)
                .await
            {
                warn!("Could not publish the address conflict of sender {id}: {e}");
            }
        }
        for id in self.address_conflicts.keys() {
            if conflicts.contains_key(id) {
                continue;
            }
            if self.running_senders.contains(id) {
                info!("Multicast address conflict of sender {id} resolved.");
            }
            if let Err(e) = self
                .wb
                .delete_async(topic!(self.app_id, "tx", id, "addressConflicts"))
                .await
            {
                warn!("Could not remove the address conflict of sender {id}: {e}");
            }
        }
        self.address_conflicts = conflicts;
    }

    /// The configured multicast addresses of all senders (both legs).
    async fn own_sender_destinations(&self) -> ManagementAgentResult<Vec<(SessionId, IpAddr)>> {
        let prefix = format!("{}/", topic!(self.app_id, "config", "tx"));
        Ok(self
            .wb
            .pget::<String>(topic!(
                self.app_id,
                "config",
                "tx",
                "?",
                "destination",
                "?",
                "ip"
            ))
            .await?
            .into_iter()
            .filter_map(|kvp| {
                let id = kvp
                    .key
                    .strip_prefix(&prefix)?
                    .split('/')
                    .next()?
                    .parse()
                    .ok()?;
                Some((id, kvp.value.parse().ok()?))
            })
            .collect())
    }

    /// All sessions discovered via SAP, including ones that cannot be received (e.g. an unsupported
    /// format): they occupy their multicast addresses all the same.
    async fn announced_sessions(&self) -> ManagementAgentResult<Vec<AnnouncedSession>> {
        Ok(self
            .wb
            .pget::<String>(topic!(self.app_id, "discovery", "sessions", "?"))
            .await?
            .into_iter()
            .filter_map(|kvp| AnnouncedSession::parse(&kvp.value))
            .collect())
    }

    async fn reannounce_session(&mut self, id: SessionId) -> ManagementAgentResult<()> {
        let config = self.store().fetch_sender_config(id).await?;
        self.increment_session_version(&config).await?;
        self.announce_session(config).await?;
        Ok(())
    }

    async fn create_sender_config(&self) -> ManagementAgentResult<SessionId> {
        self.wb
            .locked(topic!(self.app_id, "config", "tx"), || {
                self.do_create_sender_config()
            })
            .await?
    }

    async fn do_create_sender_config(&self) -> ManagementAgentResult<SessionId> {
        let id = self.next_id(true);

        // Right after SAP started, other senders on the network may not have been announced yet, so their
        // multicast addresses look free. Waiting for their announcements here would block the agent, so
        // a sender that ends up on an address someone else uses is reported by check_address_conflicts.
        let mut config = PartialSenderConfig::default();

        let port = config
            .legs
            .map(|legs| legs.primary.target.port())
            .unwrap_or(5004);
        if let Some(primary) = self
            .get_free_multicast_address(id, Leg::Primary, &[])
            .await?
        {
            let mut legs = Legs::single(SenderLeg {
                target: SocketAddr::new(primary, port),
            });
            if self.audio_nic_name(Leg::Secondary).await?.is_some()
                && let Some(secondary) = self
                    .get_free_multicast_address(id, Leg::Secondary, &[primary])
                    .await?
            {
                legs.secondary = Some(SenderLeg {
                    target: SocketAddr::new(secondary, port),
                });
            }
            config.legs = Some(legs);
        }

        self.store().publish_sender_config(id, &config).await?;

        Ok(id)
    }

    async fn create_receiver_config(
        &mut self,
        sdp: Option<Sdp>,
    ) -> ManagementAgentResult<SessionId> {
        self.wb
            .locked(topic!(self.app_id, "config", "rx"), || {
                self.do_create_receiver_config(sdp)
            })
            .await?
    }

    async fn do_create_receiver_config(
        &self,
        sdp: Option<Sdp>,
    ) -> ManagementAgentResult<SessionId> {
        let mut config = match sdp {
            Some(sdp) => match sdp.sdp {
                Some(SdpSource::Content(content)) => {
                    PartialReceiverConfig::from_sdp_content(&content)?
                }
                Some(SdpSource::Url(url)) if is_rtsp_url(&url) => {
                    PartialReceiverConfig::from_sdp_content(&describe_rtsp(&url).await?)?
                }
                Some(SdpSource::Url(url)) => PartialReceiverConfig::from_sdp_url(&url).await?,
                Some(SdpSource::SessionId(session_id)) => {
                    self.fetch_config_from_session(session_id).await?
                }
                None => PartialReceiverConfig::default(),
            },
            None => PartialReceiverConfig::default(),
        };
        // RAVENNA requires RTCP, so new receivers take part unless the sender rules it out
        config.rtcp.get_or_insert(true);

        let id = self.next_id(false);

        self.store().publish_receiver_config(id, &config).await?;

        Ok(id)
    }

    async fn fetch_config_from_session(
        &self,
        session_id: String,
    ) -> ManagementAgentResult<PartialReceiverConfig> {
        let Some(session_info) = self.discovery.fetch_session_info(session_id).await? else {
            return Err(ManagementAgentError::ConfigError(
                ConfigError::MissingReceiverConfig,
            ));
        };
        Ok(PartialReceiverConfig::from_session_info(&session_info))
    }

    fn next_id(&self, _tx: bool) -> SessionId {
        // TODO make sure this is not used yet
        // we are already in a locked context here, so anything we do here is atomic,
        // just don't use async wb API calls here
        // TODO also make sure that ids are monotonically increasing
        rand::random_range(100_000_000_000..MAX_SAFE_INTEGER)
    }

    async fn create_sender(&mut self, id: SessionId) -> ManagementAgentResult<()> {
        match &self.vsc_api {
            None => return Err(VscApiError::NotRunning.into()),
            Some(vsc_api) => {
                let config = self.store().fetch_sender_config(id).await?;
                let channels = config.audio_format.frame_format.channels;
                self.increment_session_version(&config).await?;
                let (api, monitoring, clock) = vsc_api.create_sender(config.clone()).await?;
                if let Err(e) = self
                    .io_handler
                    .sender_created(
                        self.app_id.clone(),
                        self.subsys.clone(),
                        api,
                        config.clone(),
                        clock,
                        monitoring,
                    )
                    .await
                {
                    error!("Could not create I/O handler for sender '{}': {}", id, e);
                    vsc_api.destroy_sender(id).await?;
                    return Err(e.into());
                } else {
                    self.running_senders.insert(id);
                    self.patch_sender(id, channels).await;
                    self.announce_session(config).await?;
                }
            }
        }

        Ok(())
    }

    async fn announce_session(&mut self, config: SenderConfig) -> Result<(), ManagementAgentError> {
        match self.session_info_from_sender_config(&config).await {
            Ok(info) => {
                // a leg that went away would otherwise keep announcing the old description
                if self.redundant_announced.contains(&config.id) && info.legs.secondary.is_none() {
                    self.revoke_session(config.id).await?;
                }
                if info.legs.secondary.is_some() {
                    self.redundant_announced.insert(config.id);
                } else {
                    self.redundant_announced.remove(&config.id);
                }
                let sdp = SessionDescription::from(&info).marshal();
                self.discovery.announce_session(info).await?;
                self.announced.insert(config.id, sdp);
            }
            Err(e) => {
                warn!("Could not create session info from sender config: {}", e);
            }
        }
        Ok(())
    }

    async fn revoke_session(&self, id: SessionId) -> Result<(), ManagementAgentError> {
        self.discovery.revoke_session(id).await?;
        Ok(())
    }

    async fn create_receiver(&mut self, id: SessionId) -> ManagementAgentResult<()> {
        match &self.vsc_api {
            None => return Err(VscApiError::NotRunning.into()),
            Some(vsc_api) => {
                let config = self.store().fetch_receiver_config(id).await?;
                let channels = config.audio_format.frame_format.channels;
                let (api, monitoring, clock) = vsc_api.create_receiver(config.clone()).await?;
                if let Err(e) = self
                    .io_handler
                    .receiver_created(
                        self.app_id.clone(),
                        self.subsys.clone(),
                        api,
                        config,
                        clock,
                        monitoring,
                    )
                    .await
                {
                    vsc_api.destroy_receiver(id).await?;
                    return Err(e.into());
                }
                self.running_receivers.insert(id);
                self.patch_receiver(id, channels).await;
            }
        }

        Ok(())
    }

    /// Load the device channel counts and the routing, fitted to the device.
    async fn load_routing(&mut self) {
        let default = DeviceConfig::default();
        self.device = DeviceConfig {
            inputs: device_channels(&self.wb, topic!(self.app_id, "config", "device", "inputs"))
                .await
                .unwrap_or(default.inputs),
            outputs: device_channels(&self.wb, topic!(self.app_id, "config", "device", "outputs"))
                .await
                .unwrap_or(default.outputs),
        }
        .clamped();

        self.routing = match self
            .wb
            .get::<Routing>(topic!(self.app_id, "config", "routing"))
            .await
        {
            Ok(routing) => routing.unwrap_or_default(),
            Err(e) => {
                warn!("Could not load the routing: {e}");
                Routing::default()
            }
        };
        self.routing.fit(self.device);

        self.groups = match self
            .wb
            .get::<ChannelGroups>(topic!(self.app_id, "config", "device", "groups"))
            .await
        {
            Ok(groups) => groups.map(|g| g.fitted(self.device)),
            Err(e) => {
                warn!("Could not load the channel groups: {e}");
                None
            }
        };
    }

    fn device_monitor(&self) -> DeviceMonitor {
        DeviceMonitor::new(
            self.wb.clone(),
            self.app_id.clone(),
            self.groups_tx.subscribe(),
            self.channel_names.subscribe(),
            self.apply_channel_names.subscribe(),
        )
    }

    /// The channel groups in effect: the configured ones, or stereo pairs.
    fn effective_groups(&self) -> ChannelGroups {
        self.groups
            .clone()
            .unwrap_or_else(|| ChannelGroups::stereo_pairs(self.device))
    }

    /// Hand the channel groups in effect to the audio device and the web UI.
    async fn publish_groups(&mut self) {
        let groups = self.effective_groups();
        if let Err(e) = self
            .wb
            .set(topic!(self.app_id, "device", "groups"), &groups)
            .await
        {
            warn!("Could not publish the channel groups: {e}");
        }
        self.groups_tx.send_replace(groups);
    }

    /// Configure the channel groups, or go back to stereo pairs with `None`.
    async fn set_groups(&mut self, groups: Option<ChannelGroups>) -> ManagementAgentResult<()> {
        if self.vsc_api.is_none() {
            return Err(VscApiError::NotRunning.into());
        }
        let key = topic!(self.app_id, "config", "device", "groups");
        match &groups {
            Some(groups) => {
                groups.validate(self.device)?;
                self.wb.set(key, groups).await?;
            }
            None => {
                self.wb.delete::<ChannelGroups>(key).await?;
            }
        }
        self.groups = groups;
        self.publish_groups().await;
        Ok(())
    }

    async fn apply_channel_names(&mut self) -> ManagementAgentResult<()> {
        if self.vsc_api.is_none() {
            return Err(VscApiError::NotRunning.into());
        }
        names::refresh(&self.wb, &self.app_id, &self.channel_names).await;
        self.apply_channel_names.send_replace(());
        Ok(())
    }

    /// Forget the patches of streams whose configuration has been deleted.
    async fn prune_routing(&mut self) {
        let receivers = configured_streams(&self.wb, topic!(self.app_id, "config", "rx")).await;
        let senders = configured_streams(&self.wb, topic!(self.app_id, "config", "tx")).await;
        if let (Some(receivers), Some(senders)) = (receivers, senders) {
            self.routing.prune(&receivers, &senders);
        }
    }

    /// Store the routing and hand it to the I/O handler if the virtual sound card runs.
    async fn publish_routing(&mut self) {
        if let Err(e) = self
            .wb
            .set(topic!(self.app_id, "config", "routing"), &self.routing)
            .await
        {
            warn!("Could not store the routing: {e}");
        }
        if self.vsc_api.is_some()
            && let Err(e) = self.io_handler.routing_changed(self.routing.clone()).await
        {
            warn!("Could not apply the routing: {e}");
        }
    }

    async fn patch_receiver(&mut self, id: SessionId, channels: usize) {
        if !self.routing.patch_receiver(id, channels) {
            self.prune_routing().await;
            if !self.routing.patch_receiver(id, channels) {
                warn!("No {channels} contiguous device inputs are free for receiver {id}.");
            }
        }
        self.publish_routing().await;
    }

    async fn patch_sender(&mut self, id: SessionId, channels: usize) {
        if !self.routing.patch_sender(id, channels, self.device.outputs) {
            warn!("No {channels} contiguous device outputs are free for sender {id}.");
        }
        self.publish_routing().await;
    }

    async fn set_input_source(
        &mut self,
        input: usize,
        source: Option<ReceiverChannel>,
    ) -> ManagementAgentResult<()> {
        self.routing.set_input(input, source)?;
        self.publish_routing().await;
        Ok(())
    }

    async fn set_sender_output(
        &mut self,
        sender: SessionId,
        channel: usize,
        output: Option<usize>,
    ) -> ManagementAgentResult<()> {
        self.routing
            .set_sender_output(sender, channel, output, self.device.outputs)?;
        self.publish_routing().await;
        Ok(())
    }

    /// Apply the stored configuration of sender `id` to it while it runs. Changes of its audio format
    /// or packet time restart it. A sender that is not running picks up its configuration when it is
    /// started.
    async fn update_sender(&mut self, id: SessionId) -> ManagementAgentResult<()> {
        let Some(vsc_api) = &self.vsc_api else {
            return Err(VscApiError::NotRunning.into());
        };
        if !self.running_senders.contains(&id) {
            return Ok(());
        }
        let config = self.store().fetch_sender_config(id).await?;
        let result = vsc_api.update_sender(config.clone()).await;
        self.sender_updated(config, result).await
    }

    /// Follow up on an update of a running sender.
    async fn sender_updated(
        &mut self,
        config: SenderConfig,
        result: VscApiResult<()>,
    ) -> ManagementAgentResult<()> {
        let id = config.id;
        match result {
            Ok(()) => {
                self.io_handler.sender_updated(config.clone()).await?;
                // receivers learn about a change from the new version of the session description; a
                // description that would come out the same (at the current version) is left alone
                let unchanged = match self.session_info_from_sender_config(&config).await {
                    Ok(info) => {
                        self.announced.get(&id).map(String::as_str)
                            == Some(SessionDescription::from(&info).marshal().as_str())
                    }
                    Err(_) => false,
                };
                if !unchanged {
                    self.increment_session_version(&config).await?;
                    self.announce_session(config).await?;
                }
            }
            Err(e) if e.restart_required() => {
                info!("Restarting sender {id}: {e}");
                self.delete_sender(id).await?;
                self.create_sender(id).await?;
            }
            Err(e) => return Err(e.into()),
        }

        Ok(())
    }

    /// Apply the stored configuration of receiver `id` to it while it runs. Changes of its audio
    /// format restart it. A receiver that is not running picks up its configuration when it is
    /// started.
    async fn update_receiver(&mut self, id: SessionId) -> ManagementAgentResult<()> {
        let Some(vsc_api) = &self.vsc_api else {
            return Err(VscApiError::NotRunning.into());
        };
        if !self.running_receivers.contains(&id) {
            return Ok(());
        }
        let config = self.store().fetch_receiver_config(id).await?;
        let result = vsc_api.update_receiver(config).await;
        self.receiver_updated(id, result).await
    }

    /// Follow up on an update of a running receiver.
    async fn receiver_updated(
        &mut self,
        id: SessionId,
        result: VscApiResult<ReceiverConfig>,
    ) -> ManagementAgentResult<()> {
        match result {
            Ok(applied) => self.io_handler.receiver_updated(applied).await?,
            Err(e) if e.restart_required() => {
                info!("Restarting receiver {id}: {e}");
                self.delete_receiver(id).await?;
                self.create_receiver(id).await?;
            }
            Err(e) => return Err(e.into()),
        }

        Ok(())
    }

    async fn delete_sender(&mut self, id: SessionId) -> ManagementAgentResult<()> {
        match &self.vsc_api {
            None => return Err(VscApiError::NotRunning.into()),
            Some(vsc_api) => {
                // Stop the JACK client (buffer producer) first, then destroy the sender
                // core (buffer consumer). This ensures the JACK callback can't access
                // the buffer after the consumer is destroyed.
                self.io_handler.sender_deleted(id).await?;
                self.running_senders.remove(&id);
                // its published conflicts are removed along with it, so they are to be reported again
                // should it be restarted before the next check
                self.address_conflicts.remove(&id);
                info!("Revoking session {} …", id);
                self.announced.remove(&id);
                self.redundant_announced.remove(&id);
                // TODO this needs to happen automatically whenever the sender stops, no matter what caused it (e.g. vsc shutdown)
                self.revoke_session(id).await?;
                info!("Destroying sender {} …", id);
                let res = vsc_api.destroy_sender(id).await;
                if let Err(e) = res {
                    self.wb
                        .pdelete_async(topic!(self.app_id, "tx", id, "#"), true)
                        .await?;
                    self.wb
                        .set_async(topic!(self.app_id, "config", "tx", id, "autostart"), false)
                        .await?;
                    return Err(e.into());
                }
            }
        }

        Ok(())
    }

    async fn delete_receiver(&mut self, id: SessionId) -> ManagementAgentResult<()> {
        let vsc_api = self.detach_receiver(id).await?;
        let result = vsc_api.destroy_receiver(id).await;
        self.receiver_destroyed(id, result).await
    }

    /// Have the audio device let go of receiver `id`, so that it can be destroyed with the returned API.
    async fn detach_receiver(
        &mut self,
        id: SessionId,
    ) -> ManagementAgentResult<VirtualSoundCardApi> {
        let vsc_api = self.vsc_api.clone().ok_or(VscApiError::NotRunning)?;
        // Stop the JACK client (buffer consumer) first, then destroy the receiver
        // core (buffer producer). This ensures the JACK callback can't access
        // the buffer after the producer is destroyed.
        self.io_handler.receiver_deleted(id).await?;
        self.running_receivers.remove(&id);
        Ok(vsc_api)
    }

    /// Follow up on destroying a receiver.
    async fn receiver_destroyed(
        &mut self,
        id: SessionId,
        result: VscApiResult<()>,
    ) -> ManagementAgentResult<()> {
        if let Err(e) = result {
            self.wb
                .pdelete_async(topic!(self.app_id, "rx", id, "#"), true)
                .await?;
            self.wb
                .set_async(topic!(self.app_id, "config", "rx", id, "autostart"), false)
                .await?;
            return Err(e.into());
        }

        Ok(())
    }

    /// Carry out an IS-05 activation along with all others in the queue. A controller schedules the
    /// activations of a salvo for the same time, so that everything switches at once. The streams are
    /// therefore only switched, all at the same time, once the configuration of every one of them is
    /// stored. Returns the message to process next, if one was taken from the queue but not processed.
    async fn nmos_activate(&mut self, first: VscApiMessage) -> Option<VscApiMessage> {
        let mut prepared = Vec::new();
        let mut streams = BTreeSet::new();
        let mut next = Some(first);
        let mut unprocessed = None;
        // Ends at the latest when every stream has an activation, more arrive while these are prepared.
        while let Some(msg) = next {
            match msg {
                VscApiMessage::NmosActivateSender(id, mut request, tx)
                    if streams.insert((true, id)) =>
                {
                    match self.prepare_sender_activation(id, &mut request).await {
                        Ok(step) => prepared.push(PreparedActivation::Sender(
                            Prepared { id, step },
                            request,
                            tx,
                        )),
                        Err(e) => self.sender_activated(id, request, Err(e), tx).await,
                    }
                }
                VscApiMessage::NmosActivateReceiver(id, mut request, tx)
                    if streams.insert((false, id)) =>
                {
                    match self.prepare_receiver_activation(id, &mut request).await {
                        Ok(step) => prepared.push(PreparedActivation::Receiver(
                            Prepared { id, step },
                            request,
                            tx,
                        )),
                        Err(e) => self.receiver_activated(id, request, Err(e), tx).await,
                    }
                }
                msg => {
                    unprocessed = Some(msg);
                    break;
                }
            }
            next = self.rx.try_recv().ok();
        }
        self.switch_streams(prepared).await;
        unprocessed
    }

    /// Carry out the switches of prepared activations. Running streams switch when they get to it, which
    /// takes up to 100 ms if they receive (or send) nothing, so they do it all at the same time.
    async fn switch_streams(&mut self, prepared: Vec<PreparedActivation>) {
        let mut switching = JoinSet::new();
        let mut waiting = BTreeMap::new();
        let mut remaining = Vec::new();

        for (i, activation) in prepared.into_iter().enumerate() {
            match (&activation, &self.vsc_api) {
                (
                    PreparedActivation::Sender(
                        Prepared {
                            step: SwitchStep::Update(config),
                            ..
                        },
                        ..,
                    ),
                    Some(vsc_api),
                ) => {
                    let (vsc_api, config) = (vsc_api.clone(), config.clone());
                    switching.spawn(async move {
                        let result = vsc_api.update_sender((*config).clone()).await;
                        (i, Switched::SenderUpdated(config, result))
                    });
                    waiting.insert(i, activation);
                }
                (
                    PreparedActivation::Receiver(
                        Prepared {
                            step: SwitchStep::Update(config),
                            ..
                        },
                        ..,
                    ),
                    Some(vsc_api),
                ) => {
                    let (vsc_api, config) = (vsc_api.clone(), config.clone());
                    switching.spawn(async move {
                        let result = vsc_api.update_receiver(*config).await;
                        (i, Switched::ReceiverUpdated(result))
                    });
                    waiting.insert(i, activation);
                }
                _ => remaining.push((i, activation)),
            }
        }

        for (i, activation) in remaining {
            match activation {
                PreparedActivation::Receiver(
                    Prepared {
                        id,
                        step: SwitchStep::Stop,
                    },
                    setup,
                    tx,
                ) => match self.detach_receiver(id).await {
                    Ok(vsc_api) => {
                        switching.spawn(async move {
                            let result = vsc_api.destroy_receiver(id).await;
                            (i, Switched::ReceiverStopped(result))
                        });
                        let step = SwitchStep::Stop;
                        waiting.insert(
                            i,
                            PreparedActivation::Receiver(Prepared { id, step }, setup, tx),
                        );
                    }
                    Err(e) => self.receiver_activated(id, setup, Err(text(e)), tx).await,
                },
                PreparedActivation::Receiver(Prepared { id, step }, setup, tx) => {
                    let result = match step {
                        SwitchStep::Start => self.create_receiver(id).await.map_err(text),
                        _ => Ok(()),
                    };
                    self.receiver_activated(id, setup, result, tx).await;
                }
                PreparedActivation::Sender(Prepared { id, step }, setup, tx) => {
                    let result = match step {
                        SwitchStep::Start => self.create_sender(id).await.map_err(text),
                        SwitchStep::Stop => self.delete_sender(id).await.map_err(text),
                        _ => Ok(()),
                    };
                    self.sender_activated(id, setup, result, tx).await;
                }
            }
            // report those that are done meanwhile, the time of an activation is that of its report
            while let Some(done) = switching.try_join_next() {
                self.switched(&mut switching, &mut waiting, done).await;
            }
        }
        while let Some(done) = switching.join_next().await {
            self.switched(&mut switching, &mut waiting, done).await;
        }
    }

    /// Follow up on a switch and report the result of its activation.
    async fn switched(
        &mut self,
        switching: &mut JoinSet<(usize, Switched)>,
        waiting: &mut BTreeMap<usize, PreparedActivation>,
        done: Result<(usize, Switched), JoinError>,
    ) {
        let (i, switched) = match done {
            Ok(it) => it,
            Err(e) => {
                error!("Could not carry out an IS-05 activation: {e}");
                return;
            }
        };
        match waiting.remove(&i) {
            Some(PreparedActivation::Sender(Prepared { id, .. }, setup, tx)) => {
                let result = match switched {
                    Switched::SenderUpdated(config, result) => {
                        self.sender_updated(*config, result).await.map_err(text)
                    }
                    _ => Ok(()),
                };
                self.sender_activated(id, setup, result, tx).await;
            }
            Some(PreparedActivation::Receiver(Prepared { id, step }, setup, tx)) => {
                let result = match (switched, step) {
                    // `receiver_updated` would restart it as well, but keep all others waiting
                    (Switched::ReceiverUpdated(Err(e)), _) if e.restart_required() => {
                        info!("Restarting receiver {id}: {e}");
                        match self.detach_receiver(id).await {
                            Ok(vsc_api) => {
                                switching.spawn(async move {
                                    let result = vsc_api.destroy_receiver(id).await;
                                    (i, Switched::ReceiverStopped(result))
                                });
                                let step = SwitchStep::Start;
                                waiting.insert(
                                    i,
                                    PreparedActivation::Receiver(Prepared { id, step }, setup, tx),
                                );
                                return;
                            }
                            Err(e) => Err(e),
                        }
                    }
                    (Switched::ReceiverUpdated(result), _) => {
                        self.receiver_updated(id, result).await
                    }
                    (Switched::ReceiverStopped(result), step) => {
                        match (self.receiver_destroyed(id, result).await, step) {
                            (Ok(()), SwitchStep::Start) => self.create_receiver(id).await,
                            (result, _) => result,
                        }
                    }
                    (Switched::SenderUpdated(..), _) => Ok(()),
                };
                self.receiver_activated(id, setup, result.map_err(text), tx)
                    .await;
            }
            None => {}
        }
    }

    /// Report the result of an IS-05 activation of sender `id`: the setup it has now.
    async fn sender_activated(
        &self,
        id: SessionId,
        setup: SenderSetup,
        result: Result<(), String>,
        tx: oneshot::Sender<Result<SenderSetup, String>>,
    ) {
        let result = match result {
            Ok(()) => self
                .store_autostart("tx", id, setup.master_enable)
                .await
                .map(|_| setup),
            Err(e) => Err(e),
        };
        if let Err(e) = &result {
            warn!("IS-05 activation of sender {id} failed: {e}");
        }
        let _ = tx.send(result);
    }

    /// Report the result of an IS-05 activation of receiver `id`: the setup it has now.
    async fn receiver_activated(
        &self,
        id: SessionId,
        setup: ReceiverSetup,
        result: Result<(), String>,
        tx: oneshot::Sender<Result<ReceiverSetup, String>>,
    ) {
        let result = match result {
            Ok(()) => self
                .store_autostart("rx", id, setup.master_enable)
                .await
                .map(|_| setup),
            Err(e) => Err(e),
        };
        if let Err(e) = &result {
            warn!("IS-05 activation of receiver {id} failed: {e}");
        }
        let _ = tx.send(result);
    }

    async fn store_autostart(
        &self,
        direction: &str,
        id: SessionId,
        autostart: bool,
    ) -> Result<(), String> {
        self.wb
            .set(
                topic!(self.app_id, "config", direction, id, "autostart"),
                autostart,
            )
            .await
            .map_err(text)
    }

    /// Store the destinations an IS-05 activation gives sender `id`. Completes the request with what is
    /// used where it leaves the choice to the sender.
    async fn prepare_sender_activation(
        &mut self,
        id: SessionId,
        request: &mut SenderSetup,
    ) -> Result<SwitchStep<SenderConfig>, String> {
        let mut assigned: Vec<IpAddr> = Vec::new();
        for (i, params) in request.transport_params.iter_mut().enumerate() {
            let leg = nmos::leg(i);
            let nic = self.audio_nic_name(leg).await.map_err(text)?;
            params.source_ip = nic.as_deref().and_then(current_ipv4).map(IpAddr::V4).into();
            params.source_port = AutoOr::Value(AUTO_PORT);
            let ip_key = topic!(self.app_id, "config", "tx", id, "destination", leg, "ip");
            if !params.rtp_enabled {
                match leg {
                    // without a destination on the primary network there is no sender
                    Leg::Primary if request.master_enable => {
                        return Err("VSC senders always send on their primary network".to_owned());
                    }
                    Leg::Primary => {}
                    Leg::Secondary => self.wb.set(ip_key, "").await.map_err(text)?,
                }
                continue;
            }
            let ip = match params.destination_ip {
                AutoOr::Value(ip) => {
                    self.wb.set(ip_key, ip.to_string()).await.map_err(text)?;
                    ip
                }
                AutoOr::Auto => match self.store().fetch_sender_leg(id, leg).await.map_err(text)? {
                    Some(current) => current.target.ip(),
                    None => self
                        .get_free_multicast_address(id, leg, &assigned)
                        .await
                        .map_err(text)?
                        .ok_or_else(|| "No multicast address is free".to_owned())?,
                },
            };
            assigned.push(ip);
            let port = params.destination_port.or(AUTO_PORT);
            self.wb
                .set(
                    topic!(self.app_id, "config", "tx", id, "destination", leg, "port"),
                    port,
                )
                .await
                .map_err(text)?;
            params.destination_ip = AutoOr::Value(ip);
            params.destination_port = AutoOr::Value(port);
        }
        nmos::store_peer(
            &self.wb,
            topic!(self.app_id, "config", "tx", id, "nmos", "receiverId"),
            request.receiver_id,
        )
        .await
        .map_err(text)?;

        if request.master_enable && self.vsc_api.is_none() {
            return Err("The VSC is not running".to_owned());
        }
        let running = self.running_senders.contains(&id);
        Ok(match (request.master_enable, running) {
            (true, true) => {
                let config = self.store().fetch_sender_config(id).await;
                SwitchStep::Update(Box::new(config.map_err(text)?))
            }
            (true, false) => SwitchStep::Start,
            (false, true) => SwitchStep::Stop,
            (false, false) => SwitchStep::Nothing,
        })
    }

    /// Configure receiver `id` from the session description and the transport parameters of an IS-05
    /// activation. Completes the request with what is used where it leaves the choice to the receiver.
    async fn prepare_receiver_activation(
        &mut self,
        id: SessionId,
        request: &mut ReceiverSetup,
    ) -> Result<SwitchStep<ReceiverConfig>, String> {
        let sdp = request.transport_file.data.clone();
        let mut config = match &sdp {
            Some(sdp) => {
                let mut config = PartialReceiverConfig::from_sdp_content(sdp).map_err(text)?;
                // the receiver's name and link offset are the user's
                config.label = None;
                config.link_offset = None;
                config
            }
            None => PartialReceiverConfig {
                label: None,
                audio_format: None,
                legs: None,
                link_offset: None,
                rtp_offset: None,
                channel_labels: self
                    .wb
                    .get(topic!(self.app_id, "config", "rx", id, "channelLabels"))
                    .await
                    .map_err(text)?
                    .unwrap_or_default(),
                rtcp: None,
            },
        };
        let described = config.legs.take();

        let mut legs: [Option<ReceiverLeg>; 2] = [None, None];
        for (i, params) in request.transport_params.iter_mut().enumerate().take(2) {
            let leg = nmos::leg(i);
            let own = self
                .audio_nic_name(leg)
                .await
                .map_err(text)?
                .as_deref()
                .and_then(current_ipv4)
                .map(IpAddr::V4);
            if let Some(own) = own {
                params.interface_ip = AutoOr::Value(own);
            }
            let port = params.destination_port.or(AUTO_PORT);
            params.destination_port = AutoOr::Value(port);
            if !params.rtp_enabled {
                continue;
            }
            let current = self
                .store()
                .fetch_receiver_leg(id, leg)
                .await
                .ok()
                .flatten();
            let from_sdp = described.as_ref().and_then(|it| it.get(leg)).cloned();
            // stopping a receiver that has no source doesn't give it one
            if !request.master_enable
                && current.is_none()
                && from_sdp.is_none()
                && params.source_ip.is_none()
                && params.multicast_ip.is_none()
                && port == AUTO_PORT
            {
                continue;
            }
            let destination = params
                .multicast_ip
                .or(own)
                .ok_or_else(|| format!("There is no address to receive on on the {leg} network"))?;
            // without a sender's address, any sender is accepted
            let origin_ip = params
                .source_ip
                .or(from_sdp.as_ref().map(|it| it.origin_ip))
                .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            let rtcp_port = match &from_sdp {
                Some(it) => it.rtcp_port,
                None => current.and_then(|it| it.rtcp_port),
            };
            legs[i] = Some(ReceiverLeg {
                source: SocketAddr::new(destination, port),
                origin_ip,
                rtcp_port,
            });
            params.source_ip = Some(origin_ip).filter(|it| !it.is_unspecified());
        }
        let [primary, secondary] = legs;
        match primary {
            Some(primary) => {
                if secondary.is_none() {
                    self.wb
                        .set(
                            topic!(
                                self.app_id,
                                "config",
                                "rx",
                                id,
                                "source",
                                Leg::Secondary,
                                "ip"
                            ),
                            "",
                        )
                        .await
                        .map_err(text)?;
                }
                config.legs = Some(Legs { primary, secondary });
            }
            None if request.master_enable => {
                return Err("VSC receivers always receive on their primary network".to_owned());
            }
            None => {}
        }

        self.store()
            .publish_receiver_config(id, &config)
            .await
            .map_err(text)?;
        nmos::store_peer(
            &self.wb,
            topic!(self.app_id, "config", "rx", id, "nmos", "senderId"),
            request.sender_id,
        )
        .await
        .map_err(text)?;
        nmos::store_peer(
            &self.wb,
            topic!(self.app_id, "config", "rx", id, "nmos", "transportFile"),
            sdp,
        )
        .await
        .map_err(text)?;

        // a running receiver follows the new stream without interruption, unless its audio format
        // changes, which restarts it
        if request.master_enable && self.vsc_api.is_none() {
            return Err("The VSC is not running".to_owned());
        }
        let running = self.running_receivers.contains(&id);
        Ok(match (request.master_enable, running) {
            (true, true) => {
                let config = self.store().fetch_receiver_config(id).await;
                SwitchStep::Update(Box::new(config.map_err(text)?))
            }
            (true, false) => SwitchStep::Start,
            (false, true) => SwitchStep::Stop,
            (false, false) => SwitchStep::Nothing,
        })
    }

    async fn nmos_change_routing(&mut self, change: RoutingChange) -> Result<(), String> {
        let result = self.do_nmos_change_routing(change).await;
        if let Err(e) = &result {
            warn!("IS-08 activation failed: {e}");
        }
        result
    }

    async fn do_nmos_change_routing(&mut self, change: RoutingChange) -> Result<(), String> {
        // changed on a copy, so that a change that fails halfway leaves everything as it was
        let mut routing = self.routing.clone();
        for (input, source) in change.device_inputs {
            let source = source.map(|it| ReceiverChannel {
                receiver: it.receiver,
                channel: it.channel,
            });
            routing.set_input(input, source).map_err(text)?;
        }
        for (sender, outputs) in change.senders {
            let config = self
                .store()
                .fetch_sender_config(sender)
                .await
                .map_err(text)?;
            routing.resize_sender(sender, config.audio_format.frame_format.channels);
            for (channel, output) in outputs {
                routing
                    .set_sender_output(sender, channel, output, self.device.outputs)
                    .map_err(text)?;
            }
        }
        self.routing = routing;
        self.publish_routing().await;
        Ok(())
    }

    async fn session_info_from_sender_config(
        &self,
        config: &SenderConfig,
    ) -> ManagementAgentResult<SessionInfo> {
        let id = config.id;
        let version = self.session_version(config.id).await?.unwrap_or(1);

        let iface_name = self.audio_nic_name(Leg::Primary).await?.ok_or_else(|| {
            ConfigError::NoSuchNIC("no multicast audio network interface configured".to_owned())
        })?;
        let refclk = self.refclock().await?;

        let primary = SessionLeg {
            destination_ip: config.legs.primary.target.ip(),
            destination_port: config.legs.primary.target.port(),
            origin_ip: self.origin_ip(Leg::Primary, &iface_name)?,
            refclk: refclk.clone(),
            rtcp_port: None,
        };
        let secondary = match &config.legs.secondary {
            Some(SenderLeg { target }) => {
                let iface_name = self.audio_nic_name(Leg::Secondary).await?.ok_or_else(|| {
                    ConfigError::NoSuchNIC(
                        "redundant sender, but no secondary audio network interface configured"
                            .to_owned(),
                    )
                })?;
                Some(SessionLeg {
                    destination_ip: target.ip(),
                    destination_port: target.port(),
                    origin_ip: self.origin_ip(Leg::Secondary, &iface_name)?,
                    refclk,
                    rtcp_port: None,
                })
            }
            None => None,
        };

        let id = Session { id, version };
        let name = config.label.clone();
        let channels = config.audio_format.frame_format.channels;
        let sample_format = config.audio_format.frame_format.sample_format;
        let sample_rate = config.audio_format.sample_rate;
        let packet_time = config.packet_time.clone();
        let channel_labels = config.channel_labels.clone();
        let rtp_offset = 0;
        let payload_type = config.payload_type;

        Ok(SessionInfo {
            id,
            name,
            legs: Legs { primary, secondary },
            channels,
            sample_format,
            sample_rate,
            packet_time,
            channel_labels,
            rtp_offset,
            payload_type,
            rtcp: Some(config.rtcp),
            multicast_ttl: config.multicast_ttl,
        })
    }

    async fn session_version(&self, id: SessionId) -> ManagementAgentResult<Option<u64>> {
        let key = topic!(self.app_id, "config", "tx", id, "session", "version");
        let version = self.wb.get(key).await?;
        Ok(version)
    }

    async fn increment_session_version(&self, config: &SenderConfig) -> ManagementAgentResult<()> {
        let key = topic!(self.app_id, "config", "tx", config.id, "session", "version");
        self.wb.update(key, || 1, |current| *current += 1).await?;
        Ok(())
    }

    /// The name of the audio network interface of the given leg, if one is configured.
    async fn audio_nic_name(&self, leg: Leg) -> ManagementAgentResult<Option<String>> {
        Ok(self
            .wb
            .get::<String>(topic!(self.app_id, "config", "audio", "nic", leg))
            .await?
            .filter(|it| !it.trim().is_empty()))
    }

    /// The address a sender's packets leave from on a leg: the interface's current IPv4 address, or,
    /// while it has none (e.g. while its cable is unplugged), the last known one. Without either the
    /// session cannot be described yet; it is announced once the interface has an address, see
    /// [`Self::check_audio_addresses`].
    fn origin_ip(&self, leg: Leg, nic: &str) -> ManagementAgentResult<IpAddr> {
        // TODO how does this work with unicast streams?
        current_ipv4(nic)
            .or_else(|| self.audio_addresses.as_ref()?.get(leg)?.address)
            .map(IpAddr::V4)
            .ok_or_else(|| ConfigError::NoIPAddressForNIC(nic.to_owned()).into())
    }

    async fn refclock(&self) -> ManagementAgentResult<RefClk> {
        Ok(self.refclk.clone())
    }

    /// Picks a multicast address that is neither used by one of our senders nor announced via SAP by any
    /// other sender (nor in `exclude`), and stores it as the destination of `leg` of sender `id`.
    async fn get_free_multicast_address(
        &self,
        id: SessionId,
        leg: Leg,
        exclude: &[IpAddr],
    ) -> ManagementAgentResult<Option<IpAddr>> {
        let (own, announced) =
            tokio::try_join!(self.own_sender_destinations(), self.announced_sessions())?;
        let taken: BTreeSet<IpAddr> = announced
            .into_iter()
            .flat_map(|it| it.destinations)
            .chain(own.into_iter().map(|(_, ip)| ip))
            .chain(exclude.iter().copied())
            .collect();

        let Some(address) = free_multicast_address(&taken) else {
            return Ok(None);
        };

        self.wb
            .set(
                topic!(self.app_id, "config", "tx", id, "destination", leg, "ip"),
                address.to_string(),
            )
            .await?;

        Ok(Some(address))
    }
}

/// An EUI-64 as `ts-refclk` writes it, e.g. `00-1D-C1-FF-FE-0F-FA-D0`.
fn parse_eui64(value: &str) -> Option<[u8; 8]> {
    let mut bytes = [0; 8];
    let mut parts = value.split('-');
    for byte in &mut bytes {
        *byte = u8::from_str_radix(parts.next()?, 16).ok()?;
    }
    parts.next().is_none().then_some(bytes)
}

/// An error as text, e.g. for an IS-05 response.
fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// A configured number of device channels.
async fn device_channels(wb: &Worterbuch, key: Key) -> Option<usize> {
    wb.get::<usize>(key)
        .await
        .inspect_err(|e| warn!("Could not load the device configuration: {e}"))
        .ok()
        .flatten()
}

/// The IDs of the streams configured under `parent`, if they can be listed.
async fn configured_streams(wb: &Worterbuch, parent: Key) -> Option<BTreeSet<SessionId>> {
    match wb.ls(Some(parent.clone())).await {
        Ok(ids) => Some(ids.iter().filter_map(|id| id.parse().ok()).collect()),
        // nothing was ever configured below `parent`
        Err(worterbuch_client::error::ConnectionError::ServerResponse(e))
            if e.error_code == worterbuch_client::ErrorCode::NoSuchValue =>
        {
            Some(BTreeSet::new())
        }
        Err(e) => {
            warn!("Could not list the stream configurations under {parent}: {e}");
            None
        }
    }
}

pub trait IoHandler: Clone + Send + Sync + 'static {
    /// The virtual sound card has started: the audio device it exposes is opened with `device`'s channels
    /// and runs in `subsys`, timed by `clock`. The device publishes its state through `monitor`.
    fn vsc_started(
        &self,
        app_id: String,
        subsys: Subsystem,
        clock: Clock,
        device: DeviceConfig,
        routing: Routing,
        monitor: DeviceMonitor,
    ) -> impl Future<Output = IoHandlerResult<()>> + Send;

    /// The virtual sound card is stopping; its streams have been deleted already.
    fn vsc_stopped(&self) -> impl Future<Output = IoHandlerResult<()>> + Send;

    /// Stream channels have been patched to other device channels.
    fn routing_changed(&self, routing: Routing)
    -> impl Future<Output = IoHandlerResult<()>> + Send;

    fn sender_created(
        &self,
        app_id: String,
        subsys: Subsystem,
        sender: SenderApi,
        config: SenderConfig,
        clock: Clock,
        monitoring: Monitoring,
    ) -> impl Future<Output = IoHandlerResult<()>> + Send;

    /// A running sender has a new configuration, with the same audio format and packet time.
    fn sender_updated(
        &self,
        config: SenderConfig,
    ) -> impl Future<Output = IoHandlerResult<()>> + Send;

    fn sender_deleted(&self, id: SessionId) -> impl Future<Output = IoHandlerResult<()>> + Send;

    fn receiver_created(
        &self,
        app_id: String,
        subsys: Subsystem,
        receiver: ReceiverApi,
        config: ReceiverConfig,
        clock: Clock,
        monitoring: Monitoring,
    ) -> impl Future<Output = IoHandlerResult<()>> + Send;

    /// A running receiver has a new configuration, with the same audio format. Its link offset is
    /// shared with the configuration the receiver was created with, so a handler reading with that
    /// follows the new link offset without doing anything.
    fn receiver_updated(
        &mut self,
        config: ReceiverConfig,
    ) -> impl Future<Output = IoHandlerResult<()>> + Send;

    fn receiver_deleted(
        &mut self,
        id: SessionId,
    ) -> impl Future<Output = IoHandlerResult<()>> + Send;
}

/// The reference clock to announce given the PTP status, if it differs from the `current` one.
///
/// Without a grandmaster (e.g. while the PTP daemon is restarting or the grandmaster is lost), the clock
/// still runs on the time of the last one, so the current reference clock is kept.
fn changed_refclk(current: &RefClk, status: &PtpStatus) -> Option<RefClk> {
    let PtpStatus::Available(info) = status else {
        return None;
    };
    let refclk = RefClk::ptp_grandmaster(info.grandmaster()?, info.domain);
    (refclk != *current).then_some(refclk)
}

/// Resolves when the PTP status changed; never resolves if there is no status to watch.
async fn ptp_status_changed(
    status: &mut Option<watch::Receiver<PtpStatus>>,
) -> Result<(), watch::error::RecvError> {
    match status {
        Some(status) => status.changed().await,
        None => std::future::pending().await,
    }
}

pub async fn init_management_agent(
    subsys: &Subsystem,
    app: AppInfo,
    bind_address: IpAddr,
    port: u16,
    data_dir: impl AsRef<Path>,
    io_handler: impl IoHandler,
    options: ManagementAgentOptions,
) -> Result<()> {
    let app_id = app.id.clone();
    let mut wb_config = worterbuch::Config::new(None).await?;
    wb_config.load_env_with_prefix("AES67_VSC")?;
    wb_config.persistence_mode = PersistenceMode::SQLite;
    wb_config.use_persistence = true;
    wb_config.data_dir = data_dir.as_ref().display().to_string();
    wb_config.ws_endpoint = None;
    wb_config.tcp_endpoint = None;
    wb_config.unix_endpoint = None;
    wb_config.extended_monitoring = true;
    let worterbuch = worterbuch::spawn_worterbuch(subsys, wb_config, None).await?;

    let wb = worterbuch_client::local_client_wrapper(worterbuch.clone());

    wb.set_grave_goods(&[
        &topic!(app_id, "metrics", "#"),
        &topic!(app_id, "discovery", "#"),
        &topic!(app_id, "tx", "#"),
        &topic!(app_id, "rx", "#"),
        &topic!(app_id, "device", "#"),
        &topic!(app_id, "networkInterfaces", "#"),
        &topic!(app_id, "nmos", "#"),
    ])
    .await
    .ok();
    wb.set_last_will(&[KeyValuePair {
        key: topic!(app_id, "running"),
        value: json!(false),
    }])
    .await
    .ok();

    Aes67VscRestApi::create(
        subsys,
        app,
        bind_address,
        port,
        worterbuch,
        io_handler,
        options,
    )
    .await?;

    Ok(())
}

// TODO track sessions from which receivers were created and keep them up to date with changed SDP files

pub struct Aes67VscRestApi {}

impl Aes67VscRestApi {
    pub async fn create(
        subsys: &Subsystem,
        app: AppInfo,
        bind_address: IpAddr,
        port: u16,
        worterbuch: CloneableWbApi,
        io_handler: impl IoHandler,
        options: ManagementAgentOptions,
    ) -> Result<()> {
        let app_id = app.id.clone();
        let wb = worterbuch_client::local_client_wrapper(worterbuch.clone());

        let wbc = wb.clone();

        info!("Starting VSC management agent …");
        // starts the virtual sound card right away if it is set to start automatically
        let api = ManagementAgentApi::new(subsys, app_id.clone(), wb.clone(), io_handler);

        ravenna::start(subsys, app_id.clone(), wb.clone(), api.discovery(), port);

        let nmos = options
            .nmos
            .then(|| nmos::start(subsys, app_id.clone(), wb, api.clone(), port));

        let name = "aes67-rs-vsc-management-agent".to_owned();

        info!("Starting VSC management agent REST API …");
        subsys.spawn(name, async move |s: Subsystem| {
            let address = SocketAddr::new(bind_address, port);
            run_rest_api(s, app, address, worterbuch, wbc, api, nmos).await
        });

        Ok(())
    }
}

async fn run_rest_api(
    subsys: Subsystem,
    app: AppInfo,
    address: SocketAddr,
    worterbuch: CloneableWbApi,
    wb: Worterbuch,
    api: ManagementAgentApi,
    nmos: Option<axum::Router>,
) -> ManagementAgentResult<()> {
    info!("Starting AES67-VSC REST API …");
    let app_id = app.id.clone();
    let port = address.port();

    let netinf_watcher =
        netinf_watcher::start(&subsys, app_id.clone(), Duration::from_secs(3), wb).await;

    let listener = TcpListener::bind(address).await?;

    let app = build_worterbuch_router(
        &subsys,
        worterbuch,
        false,
        port,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        true,
    )
    .await?
    .route(
        "/api/v1/backend/app-name",
        get(app_name).with_state(app_id.clone()),
    )
    .route("/api/v1/backend/about", get(about).with_state(app.clone()))
    .route(
        "/api/v1/backend/license-texts",
        get(license_texts).with_state(app.clone()),
    )
    .route(
        "/api/v1/backend/std-licenses",
        get(std_licenses).with_state(app),
    )
    .route(
        "/api/v1/refresh/netinf",
        post(refresh_netinfs).with_state(netinf_watcher),
    );

    let app = app
        .route("/api/v1/vsc/start", post(vsc_start).with_state(api.clone()))
        .route("/api/v1/vsc/stop", post(vsc_stop).with_state(api.clone()))
        .route(
            "/api/v1/vsc/tx/create/config",
            post(vsc_tx_config_create).with_state(api.clone()),
        )
        .route(
            "/api/v1/vsc/tx/create",
            post(vsc_tx_create).with_state(api.clone()),
        )
        .route(
            "/api/v1/vsc/tx/update",
            post(vsc_tx_update).with_state(api.clone()),
        )
        .route(
            "/api/v1/vsc/tx/delete",
            post(vsc_tx_delete).with_state(api.clone()),
        )
        .route(
            "/api/v1/vsc/rx/create/config",
            post(vsc_rx_config_create).with_state(api.clone()),
        )
        .route(
            "/api/v1/vsc/rx/create",
            post(vsc_rx_create).with_state(api.clone()),
        )
        .route(
            "/api/v1/vsc/rx/update",
            post(vsc_rx_update).with_state(api.clone()),
        )
        .route(
            "/api/v1/vsc/rx/delete",
            post(vsc_rx_delete).with_state(api.clone()),
        )
        .route(
            "/api/v1/vsc/routing/input",
            post(vsc_routing_input).with_state(api.clone()),
        )
        .route(
            "/api/v1/vsc/routing/sender",
            post(vsc_routing_sender).with_state(api.clone()),
        )
        .route(
            "/api/v1/vsc/device/groups",
            post(vsc_device_groups).with_state(api.clone()),
        )
        .route(
            "/api/v1/vsc/device/channel-names/apply",
            post(vsc_device_channel_names).with_state(api.clone()),
        );
    // the NMOS APIs below /x-nmos, ahead of the web UI, which serves every other path
    let app = match nmos {
        Some(nmos) => app.merge(nmos),
        None => app,
    };

    info!("REST API is listening on {}", listener.local_addr()?);
    info!("Web UI is available at http://127.0.0.1:{port}",);

    let handle = Handle::new();

    let mut server = axum_server::from_tcp(listener.into_std()?)?;
    server.http_builder().http2().enable_connect_protocol();

    let mut serve = Box::pin(
        server
            .handle(handle.clone())
            .serve(app.into_make_service_with_connect_info::<SocketAddr>()),
    );

    select! {
        res = &mut serve => res?,
        _ = subsys.shutdown_requested() => {
            handle.graceful_shutdown(Some(Duration::from_secs(5)));
            serve.await?;
        },
    }

    info!("AES67-VSC REST API stopped.");

    Ok(())
}

#[cfg(test)]
mod refclk_test {
    use super::*;
    use aes67_rs::time::{ClockIdentity, PortIdentity, PtpInfo};

    const GM: ClockIdentity = ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x0f, 0xfa, 0xd0]);
    const OTHER_GM: ClockIdentity = ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x0f, 0xfa, 0xd1]);

    fn status(grandmaster: ClockIdentity, gm_present: bool, domain: u8) -> PtpStatus {
        PtpStatus::Available(PtpInfo {
            domain,
            clock_identity: ClockIdentity([1; 8]),
            port_state: None,
            gm_present,
            grandmaster_identity: grandmaster,
            parent_port_identity: PortIdentity {
                clock_identity: grandmaster,
                port_number: 1,
            },
            steps_removed: 1,
            offset_from_master_ns: 0,
            mean_path_delay_ns: 0.0,
        })
    }

    #[test]
    fn eui64_as_refclk_writes_it() {
        let RefClk::Master { mac, .. } = RefClk::ptp_grandmaster(GM, 0) else {
            panic!("not a grandmaster");
        };
        assert_eq!(parse_eui64(&mac), Some(GM.0));
        assert_eq!(parse_eui64("00-1D-C1"), None);
        assert_eq!(parse_eui64("00-1D-C1-FF-FE-0F-FA-D0-00"), None);
    }

    #[test]
    fn grandmaster_replaces_traceable() {
        assert_eq!(
            changed_refclk(&RefClk::Traceable, &status(GM, true, 0)),
            Some(RefClk::ptp_grandmaster(GM, 0))
        );
    }

    #[test]
    fn same_grandmaster_is_no_change() {
        let current = RefClk::ptp_grandmaster(GM, 0);
        assert_eq!(changed_refclk(&current, &status(GM, true, 0)), None);
    }

    #[test]
    fn new_grandmaster_or_domain_is_a_change() {
        let current = RefClk::ptp_grandmaster(GM, 0);
        assert_eq!(
            changed_refclk(&current, &status(OTHER_GM, true, 0)),
            Some(RefClk::ptp_grandmaster(OTHER_GM, 0))
        );
        assert_eq!(
            changed_refclk(&current, &status(GM, true, 5)),
            Some(RefClk::ptp_grandmaster(GM, 5))
        );
    }

    #[test]
    fn last_grandmaster_is_kept_without_a_grandmaster() {
        let current = RefClk::ptp_grandmaster(GM, 0);
        assert_eq!(changed_refclk(&current, &status(OTHER_GM, false, 0)), None);
        assert_eq!(changed_refclk(&current, &PtpStatus::Unknown), None);
        assert_eq!(
            changed_refclk(
                &current,
                &PtpStatus::Unavailable {
                    reason: "ptp4l not running".to_owned()
                }
            ),
            None
        );
    }
}

#[cfg(test)]
mod address_test {
    use super::*;

    fn session(id: u64, destinations: &[[u8; 4]]) -> AnnouncedSession {
        AnnouncedSession {
            id,
            name: format!("session {id}"),
            origin: "192.168.67.2".to_owned(),
            destinations: destinations.iter().map(|it| IpAddr::from(*it)).collect(),
        }
    }

    #[test]
    fn announced_destinations_come_from_session_and_media_connections() {
        let sdp = "v=0\r\no=- 1234 5 IN IP4 192.168.67.2\r\ns=Redundant\r\nc=IN IP4 239.69.1.1/32\r\nt=0 0\r\n\
                   m=audio 5004 RTP/AVP 98\r\na=rtpmap:98 L24/48000/2\r\n\
                   m=audio 5004 RTP/AVP 98\r\nc=IN IP4 239.70.1.1/32\r\na=rtpmap:98 L24/48000/2\r\n\
                   m=audio 5006 RTP/AVP 98\r\nc=IN IP4 239.69.1.1/32\r\na=rtpmap:98 L24/48000/2\r\n";
        assert_eq!(
            AnnouncedSession::parse(sdp),
            Some(AnnouncedSession {
                id: 1234,
                name: "Redundant".to_owned(),
                origin: "192.168.67.2".to_owned(),
                destinations: vec![IpAddr::from([239, 69, 1, 1]), IpAddr::from([239, 70, 1, 1])],
            })
        );
        assert_eq!(AnnouncedSession::parse("not a session description"), None);
    }

    #[test]
    fn free_address_skips_taken_ones_and_wraps_around() {
        let mut taken = BTreeSet::new();
        assert_eq!(
            free_multicast_address(&taken),
            Some(IpAddr::from([239, 69, 67, 1]))
        );
        taken.extend([[239, 69, 67, 1], [239, 69, 67, 2]].map(IpAddr::from));
        assert_eq!(
            free_multicast_address(&taken),
            Some(IpAddr::from([239, 69, 67, 3]))
        );
        taken
            .extend((67..=255).flat_map(|p| (1..=255).map(move |j| IpAddr::from([239, 69, p, j]))));
        assert_eq!(
            free_multicast_address(&taken),
            Some(IpAddr::from([239, 69, 0, 1]))
        );
        taken.extend((0..67).flat_map(|p| (1..=255).map(move |j| IpAddr::from([239, 69, p, j]))));
        assert_eq!(free_multicast_address(&taken), None);
    }

    #[test]
    fn conflicts_are_foreign_sessions_on_the_address_of_a_running_sender() {
        let own = [
            (1, IpAddr::from([239, 69, 67, 1])),
            (2, IpAddr::from([239, 69, 67, 2])),
        ];
        let own_ids = BTreeSet::from([1, 2, 3]);
        let announced = [
            // our own announcements
            session(1, &[[239, 69, 67, 1]]),
            session(3, &[[239, 69, 67, 2]]),
            // other senders
            session(99, &[[239, 69, 67, 1]]),
            session(98, &[[239, 69, 67, 5], [239, 70, 67, 1]]),
        ];
        let conflicts = address_conflicts(&own, &own_ids, &announced);
        assert_eq!(
            conflicts,
            BTreeMap::from([(
                1,
                vec![AddressConflict {
                    address: IpAddr::from([239, 69, 67, 1]),
                    session_id: "99".to_owned(),
                    name: "session 99".to_owned(),
                    origin: "192.168.67.2".to_owned(),
                }]
            )])
        );
        assert!(address_conflicts(&own, &own_ids, &announced[..2]).is_empty());
    }
}

#[cfg(test)]
mod sap_address_test {
    use super::*;

    #[derive(Clone)]
    pub(super) struct NoIo;

    impl IoHandler for NoIo {
        async fn vsc_started(
            &self,
            _: String,
            _: Subsystem,
            _: Clock,
            _: DeviceConfig,
            _: Routing,
            _: DeviceMonitor,
        ) -> IoHandlerResult<()> {
            Ok(())
        }

        async fn vsc_stopped(&self) -> IoHandlerResult<()> {
            Ok(())
        }

        async fn routing_changed(&self, _: Routing) -> IoHandlerResult<()> {
            Ok(())
        }

        async fn sender_created(
            &self,
            _: String,
            _: Subsystem,
            _: SenderApi,
            _: SenderConfig,
            _: Clock,
            _: Monitoring,
        ) -> IoHandlerResult<()> {
            Ok(())
        }

        async fn sender_updated(&self, _: SenderConfig) -> IoHandlerResult<()> {
            Ok(())
        }

        async fn sender_deleted(&self, _: SessionId) -> IoHandlerResult<()> {
            Ok(())
        }

        async fn receiver_created(
            &self,
            _: String,
            _: Subsystem,
            _: ReceiverApi,
            _: ReceiverConfig,
            _: Clock,
            _: Monitoring,
        ) -> IoHandlerResult<()> {
            Ok(())
        }

        async fn receiver_updated(&mut self, _: ReceiverConfig) -> IoHandlerResult<()> {
            Ok(())
        }

        async fn receiver_deleted(&mut self, _: SessionId) -> IoHandlerResult<()> {
            Ok(())
        }
    }

    /// A new sender gets a multicast address that no other sender announces via SAP, also when the other
    /// session cannot be received (here: AM824, a format aes67-rs does not support).
    #[tokio::test]
    async fn new_sender_avoids_addresses_announced_via_sap() {
        const APP_ID: &str = "address-test";
        // receivable: the discovery publishes a receiver config for it
        let receivable = "v=0\r\no=- 900 1 IN IP4 192.168.67.2\r\ns=Receivable\r\nt=0 0\r\n\
                          m=audio 5004 RTP/AVP 98\r\nc=IN IP4 239.69.67.1/32\r\na=rtpmap:98 L24/48000/2\r\n\
                          a=ptime:1\r\na=mediaclk:direct=0\r\na=ts-refclk:ptp=IEEE1588-2008:traceable\r\n";
        // not receivable by aes67-rs, but its sender uses the address all the same
        let unsupported = "v=0\r\no=- 901 1 IN IP4 192.168.67.3\r\ns=Unsupported\r\nt=0 0\r\n\
                           m=audio 5004 RTP/AVP 97\r\nc=IN IP4 239.69.67.2/32\r\na=rtpmap:97 AM824/48000/2\r\n\
                           a=ptime:1\r\na=mediaclk:direct=0\r\na=ts-refclk:ptp=IEEE1588-2008:traceable\r\n";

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
                let api = ManagementAgentApi::new(&s, APP_ID.to_owned(), wb.clone(), NoIo);

                // what SAP discovery stores for each received announcement
                for (id, sdp) in [(900, receivable), (901, unsupported)] {
                    let session = json!({
                        "description": sdp,
                        "timestamp": { "secs_since_epoch": 0, "nanos_since_epoch": 0 },
                    });
                    wb.set(
                        topic!(APP_ID, "discovery", "sap", "primary", "192.168.67.2", id),
                        session,
                    )
                    .await
                    .expect("set");
                }
                // wait until the discovery has processed both announcements
                let deadline = Instant::now() + Duration::from_secs(5);
                while wb
                    .get::<SessionInfo>(topic!(APP_ID, "discovery", "sessions", 900, "config"))
                    .await
                    .expect("get")
                    .is_none()
                    || wb
                        .get::<String>(topic!(APP_ID, "discovery", "sessions", 901))
                        .await
                        .expect("get")
                        .is_none()
                {
                    assert!(Instant::now() < deadline, "announcements not processed");
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }

                let mut addresses = Vec::new();
                for _ in 0..2 {
                    let id = api.create_sender_config().await.expect("sender config");
                    addresses.push(
                        wb.get::<String>(topic!(
                            APP_ID,
                            "config",
                            "tx",
                            id,
                            "destination",
                            "primary",
                            "ip"
                        ))
                        .await
                        .expect("get"),
                    );
                }
                done_tx.send(addresses).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;

        let addresses = done_rx
            .try_recv()
            .expect("test body completed without panicking");
        assert_eq!(
            addresses,
            [
                Some("239.69.67.3".to_owned()),
                Some("239.69.67.4".to_owned())
            ]
        );
    }
}

#[cfg(test)]
mod nmos_routing_test {
    use super::{sap_address_test::NoIo, *};
    use aes67_rs_nmos::description::ReceiverChannel as NmosReceiverChannel;

    const APP_ID: &str = "nmos-routing-test";

    fn change(
        device_inputs: impl IntoIterator<Item = (usize, Option<(SessionId, usize)>)>,
        senders: impl IntoIterator<Item = (SessionId, Vec<(usize, Option<usize>)>)>,
    ) -> RoutingChange {
        RoutingChange {
            device_inputs: device_inputs
                .into_iter()
                .map(|(input, source)| {
                    let source =
                        source.map(|(receiver, channel)| NmosReceiverChannel { receiver, channel });
                    (input, source)
                })
                .collect(),
            senders: senders
                .into_iter()
                .map(|(id, outputs)| (id, outputs.into_iter().collect()))
                .collect(),
        }
    }

    async fn stored(wb: &Worterbuch) -> Option<Routing> {
        wb.get(topic!(APP_ID, "config", "routing"))
            .await
            .expect("get")
    }

    /// Runs `test` with the ID of a configured sender that has never been started.
    async fn with_sender<F>(
        test: impl FnOnce(ManagementAgentApi, Worterbuch, SessionId) -> F + Send + 'static,
    ) where
        F: Future<Output = ()> + Send,
    {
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
                wb.set(topic!(APP_ID, "config", "audio", "sampleRate"), 48000)
                    .await
                    .expect("set");
                let api = ManagementAgentApi::new(&s, APP_ID.to_owned(), wb.clone(), NoIo);
                let sender = api.create_sender_config().await.expect("sender config");
                test(api, wb, sender).await;
                done_tx.send(()).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        done_rx
            .try_recv()
            .expect("test body completed without panicking");
    }

    #[tokio::test]
    async fn changes_are_applied_and_stored() {
        with_sender(async |api, wb, sender| {
            api.nmos_change_routing(change(
                [(0, Some((7, 1))), (3, Some((7, 0)))],
                [(sender, vec![(1, Some(5))])],
            ))
            .await
            .expect("valid change");
            let routing = stored(&wb).await.expect("stored");
            let source = |channel| {
                Some(ReceiverChannel {
                    receiver: 7,
                    channel,
                })
            };
            assert_eq!(routing.inputs[..4], [source(1), None, None, source(0)]);
            // the channel the change doesn't mention gets no device output
            assert_eq!(routing.senders[&sender], [None, Some(5)]);

            api.nmos_change_routing(change([(0, None)], [(sender, vec![(0, Some(2))])]))
                .await
                .expect("valid change");
            let routing = stored(&wb).await.expect("stored");
            assert_eq!(routing.inputs[..4], [None, None, None, source(0)]);
            assert_eq!(routing.senders[&sender], [Some(2), Some(5)]);
        })
        .await;
    }

    /// Each failing change starts with a valid part, which must not be applied either.
    #[tokio::test]
    async fn failing_changes_leave_the_routing_untouched() {
        with_sender(async |api, wb, sender| {
            let valid = || change([(0, Some((7, 0)))], [(sender, vec![(0, Some(1))])]);
            api.nmos_change_routing(valid())
                .await
                .expect("valid change");
            let before = stored(&wb).await.expect("stored");

            let unpatch = (0, None);
            let failing = [
                ("no such input", change([unpatch, (64, None)], [])),
                (
                    "no such output",
                    change([unpatch], [(sender, vec![(0, None), (1, Some(64))])]),
                ),
                (
                    "no such sender channel",
                    change([unpatch], [(sender, vec![(0, None), (2, Some(0))])]),
                ),
                (
                    "no such sender",
                    change(
                        [unpatch],
                        [
                            (sender, vec![(0, None)]),
                            (SessionId::MAX, vec![(0, Some(0))]),
                        ],
                    ),
                ),
            ];
            for (name, change) in failing {
                assert!(api.nmos_change_routing(change).await.is_err(), "{name}");
                assert_eq!(stored(&wb).await.as_ref(), Some(&before), "{name}");
            }

            // nor is anything of them left in the agent's memory, which the next change would store
            api.nmos_change_routing(change([(1, None)], []))
                .await
                .expect("valid change");
            assert_eq!(stored(&wb).await, Some(before));
        })
        .await;
    }
}

#[cfg(test)]
mod nmos_salvo_test {
    use super::{sap_address_test::NoIo, *};
    use aes67_rs_nmos::connection::{ReceiverTransportParams, TransportFile};

    const APP_ID: &str = "nmos-salvo-test";
    /// Receivers without packets take 50 ms on average to notice a change, so one after another this many
    /// would need about 800 ms.
    const RECEIVERS: usize = 16;
    const LIMIT: Duration = Duration::from_millis(400);

    fn setup(port: u16, channels: usize) -> ReceiverSetup {
        let sdp = format!(
            "v=0\r\no=- {port} 1 IN IP4 127.0.0.1\r\ns=Test\r\nt=0 0\r\n\
             m=audio {port} RTP/AVP 98\r\nc=IN IP4 127.0.0.1\r\n\
             a=rtpmap:98 L24/48000/{channels}\r\na=ptime:1\r\na=mediaclk:direct=0\r\n\
             a=ts-refclk:ptp=IEEE1588-2008:traceable\r\n"
        );
        ReceiverSetup {
            sender_id: None,
            master_enable: true,
            activation: Default::default(),
            transport_file: TransportFile {
                data: Some(sdp),
                kind: Some("application/sdp".to_owned()),
            },
            transport_params: vec![ReceiverTransportParams {
                source_ip: Some(IpAddr::V4(Ipv4Addr::LOCALHOST)),
                multicast_ip: None,
                interface_ip: AutoOr::Auto,
                destination_port: AutoOr::Value(port),
                rtp_enabled: true,
            }],
        }
    }

    /// Activate all receivers at the same time. Returns the results and how long it took.
    async fn salvo(
        api: &ManagementAgentApi,
        setups: Vec<(SessionId, ReceiverSetup)>,
    ) -> (BTreeMap<SessionId, Result<ReceiverSetup, String>>, Duration) {
        let start = Instant::now();
        let mut activations = JoinSet::new();
        for (id, setup) in setups {
            let api = api.clone();
            activations.spawn(async move { (id, api.nmos_activate_receiver(id, setup).await) });
        }
        let results = activations.join_all().await.into_iter().collect();
        (results, start.elapsed())
    }

    /// Receivers activated at the same time switch together, and one that fails doesn't affect the others.
    #[tokio::test(flavor = "multi_thread")]
    async fn simultaneous_activations_do_not_wait_for_each_other() {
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
                let lo = pnet_loopback();
                wb.set(topic!(APP_ID, "config", "audio", "sampleRate"), 48000)
                    .await
                    .expect("set");
                wb.set(topic!(APP_ID, "config", "audio", "nic", "primary"), lo)
                    .await
                    .expect("set");
                wb.set(topic!(APP_ID, "config", "ptp"), "system")
                    .await
                    .expect("set");
                let api = ManagementAgentApi::new(&s, APP_ID.to_owned(), wb.clone(), NoIo);
                api.start_vsc().await.expect("started");
                let mut ids = Vec::new();
                for _ in 0..RECEIVERS {
                    ids.push(api.create_receiver_config(None).await.expect("created"));
                }
                let port = |i: usize| 20_000 + 2 * i as u16;
                let running = |api: &ManagementAgentApi| {
                    api.nmos_runtime().borrow().running_receivers.clone()
                };
                let all = |channels, enable, first_port: usize| {
                    ids.iter()
                        .enumerate()
                        .map(|(i, id)| {
                            let mut setup = setup(port(first_port + i), channels);
                            setup.master_enable = enable;
                            (*id, setup)
                        })
                        .collect::<Vec<_>>()
                };

                let (results, _) = salvo(&api, all(2, true, 0)).await;
                assert!(results.values().all(Result::is_ok), "{results:?}");

                // one activation fails
                let mut setups = all(2, true, 100);
                setups[3].1.transport_file.data = Some("nonsense".to_owned());
                let (results, switched) = salvo(&api, setups).await;
                for (i, id) in ids.iter().enumerate() {
                    assert_eq!(results[id].is_ok(), i != 3, "{:?}", results[id]);
                    let stored = wb
                        .get::<u16>(topic!(
                            APP_ID, "config", "rx", id, "source", "primary", "port"
                        ))
                        .await
                        .expect("get");
                    let expected = if i == 3 { port(i) } else { port(100 + i) };
                    assert_eq!(stored, Some(expected));
                }

                // another audio format restarts the receivers
                let (results, restarted) = salvo(&api, all(1, true, 200)).await;
                assert!(results.values().all(Result::is_ok), "{results:?}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert_eq!(running(&api).len(), RECEIVERS);

                let (results, stopped) = salvo(&api, all(1, false, 200)).await;
                assert!(results.values().all(Result::is_ok), "{results:?}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert!(running(&api).is_empty());
                for id in &ids {
                    let autostart = wb
                        .get::<bool>(topic!(APP_ID, "config", "rx", id, "autostart"))
                        .await
                        .expect("get");
                    assert_eq!(autostart, Some(false));
                }

                done_tx.send([switched, restarted, stopped]).ok();
                s.request_global_shutdown();
                Ok::<(), miette::Report>(())
            })
            .await;
        let took = done_rx
            .try_recv()
            .expect("test body completed without panicking");
        assert!(took.iter().all(|it| *it < LIMIT), "{took:?}");
    }

    fn pnet_loopback() -> String {
        ["lo", "lo0"]
            .into_iter()
            .find(|it| find_nic_with_name(it).is_ok())
            .expect("loopback")
            .to_owned()
    }
}
