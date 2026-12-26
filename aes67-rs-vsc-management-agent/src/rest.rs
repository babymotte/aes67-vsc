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

use crate::{
    AppInfo, ManagementAgentApi, Sdp,
    error::{LogError, ManagementAgentResult},
    groups::ChannelGroups,
    netinf_watcher,
    routing::ReceiverChannel,
};
use aes67_rs::formats::SessionId;
use axum::{
    Json,
    extract::State,
    http::header::{CONTENT_ENCODING, CONTENT_TYPE},
    response::IntoResponse,
};

pub(crate) async fn app_name(State(app_id): State<String>) -> String {
    app_id.clone()
}

/// The application's version and the libraries it is built from.
#[derive(serde::Serialize)]
pub(crate) struct About {
    version: &'static str,
    libraries: serde_json::Value,
}

pub(crate) async fn about(State(app): State<AppInfo>) -> ManagementAgentResult<Json<About>> {
    let libraries = serde_json::from_str(app.libraries).map_err(std::io::Error::from)?;
    Ok(Json(About {
        version: app.version,
        libraries,
    }))
}

/// Apart from [`about`] because of their size.
pub(crate) async fn license_texts(State(app): State<AppInfo>) -> impl IntoResponse {
    ([(CONTENT_TYPE, "application/json")], app.license_texts)
}

pub(crate) async fn std_licenses(State(app): State<AppInfo>) -> impl IntoResponse {
    let headers = [
        (CONTENT_TYPE, "text/html; charset=utf-8"),
        (CONTENT_ENCODING, "gzip"),
    ];
    (headers, app.std_licenses)
}

pub(crate) async fn refresh_netinfs(
    State(netinf_watcher): State<netinf_watcher::Handle>,
) -> ManagementAgentResult<&'static str> {
    netinf_watcher.refresh().await;
    Ok("Network interfaces refresh triggered")
}

pub(crate) async fn vsc_start(State(api): State<ManagementAgentApi>) -> ManagementAgentResult<()> {
    api.start_vsc().await?;
    Ok(())
}

pub(crate) async fn vsc_stop(State(api): State<ManagementAgentApi>) -> ManagementAgentResult<()> {
    // exits the application if the clock follows statime, see VscSession
    api.stop_vsc().await?;
    Ok(())
}

#[derive(serde::Deserialize, serde::Serialize)]
pub(crate) struct TransceiverSpec {
    id: SessionId,
}

/// Responds with the ID of the new sender.
pub(crate) async fn vsc_tx_config_create(
    State(api): State<ManagementAgentApi>,
) -> ManagementAgentResult<Json<TransceiverSpec>> {
    let id = api
        .create_sender_config()
        .await
        .log_error("Failed to create sender config")?;
    Ok(Json(TransceiverSpec { id }))
}

/// Responds with the ID of the new receiver.
pub(crate) async fn vsc_rx_config_create(
    State(api): State<ManagementAgentApi>,
    Json(sdp): Json<Option<Sdp>>,
) -> ManagementAgentResult<Json<TransceiverSpec>> {
    let id = api
        .create_receiver_config(sdp)
        .await
        .log_error("Failed to create receiver config")?;
    Ok(Json(TransceiverSpec { id }))
}

pub(crate) async fn vsc_tx_create(
    State(api): State<ManagementAgentApi>,
    Json(spec): Json<TransceiverSpec>,
) -> ManagementAgentResult<()> {
    api.create_sender(spec.id)
        .await
        .log_error("Failed to create sender")?;
    Ok(())
}

pub(crate) async fn vsc_tx_update(
    State(api): State<ManagementAgentApi>,
    Json(spec): Json<TransceiverSpec>,
) -> ManagementAgentResult<()> {
    api.update_sender(spec.id)
        .await
        .log_error("Failed to update sender")?;
    Ok(())
}

pub(crate) async fn vsc_tx_delete(
    State(api): State<ManagementAgentApi>,
    Json(spec): Json<TransceiverSpec>,
) -> ManagementAgentResult<()> {
    api.delete_sender(spec.id)
        .await
        .log_error("Failed to delete sender")?;
    Ok(())
}

pub(crate) async fn vsc_rx_create(
    State(api): State<ManagementAgentApi>,
    Json(spec): Json<TransceiverSpec>,
) -> ManagementAgentResult<()> {
    api.create_receiver(spec.id)
        .await
        .log_error("Failed to create receiver")?;
    Ok(())
}

pub(crate) async fn vsc_rx_update(
    State(api): State<ManagementAgentApi>,
    Json(spec): Json<TransceiverSpec>,
) -> ManagementAgentResult<()> {
    api.update_receiver(spec.id)
        .await
        .log_error("Failed to update receiver")?;
    Ok(())
}

pub(crate) async fn vsc_rx_delete(
    State(api): State<ManagementAgentApi>,
    Json(spec): Json<TransceiverSpec>,
) -> ManagementAgentResult<()> {
    api.delete_receiver(spec.id)
        .await
        .log_error("Failed to delete receiver")?;
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InputPatch {
    input: usize,
    source: Option<ReceiverChannel>,
}

/// Patches a receiver channel to a device input, or unpatches the input if `source` is null.
pub(crate) async fn vsc_routing_input(
    State(api): State<ManagementAgentApi>,
    Json(patch): Json<InputPatch>,
) -> ManagementAgentResult<()> {
    api.set_input_source(patch.input, patch.source)
        .await
        .log_error("Failed to patch device input")?;
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SenderPatch {
    sender: SessionId,
    channel: usize,
    output: Option<usize>,
}

/// Patches a sender channel to a device output, or unpatches the channel if `output` is null.
pub(crate) async fn vsc_routing_sender(
    State(api): State<ManagementAgentApi>,
    Json(patch): Json<SenderPatch>,
) -> ManagementAgentResult<()> {
    api.set_sender_output(patch.sender, patch.channel, patch.output)
        .await
        .log_error("Failed to patch sender channel")?;
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GroupsUpdate {
    groups: Option<ChannelGroups>,
}

/// Configures the device's channel groups, or goes back to stereo pairs if `groups` is null.
pub(crate) async fn vsc_device_groups(
    State(api): State<ManagementAgentApi>,
    Json(update): Json<GroupsUpdate>,
) -> ManagementAgentResult<()> {
    api.set_groups(update.groups)
        .await
        .log_error("Failed to set the channel groups")?;
    Ok(())
}

/// Has the audio device apply the current channel names even though that interrupts audio.
pub(crate) async fn vsc_device_channel_names(
    State(api): State<ManagementAgentApi>,
) -> ManagementAgentResult<()> {
    api.apply_channel_names()
        .await
        .log_error("Failed to apply the channel names")?;
    Ok(())
}
