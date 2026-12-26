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

//! The state of the audio device, as the I/O handler publishes it for the web UI, below
//! `<app>/device`:
//!
//! - `info`: [`DeviceInfo`], while the device is open
//! - `streams/playback`, `streams/capture`: [`DeviceStream`], for devices that applications open
//!   (playback carries audio to the network, capture from it)
//! - `timing`: [`DeviceTiming`], for devices that are driven by the virtual sound card's own cycles
//! - `channelNamesOutdated`: whether applications see outdated channel names until told otherwise, see
//!   [`DeviceMonitor::apply_channel_names`]
//! - `groups`: the [`ChannelGroups`] in effect, published by the management agent
//!
//! Everything below `<app>/device` is removed when the device is closed.

use crate::{groups::ChannelGroups, names::ChannelNames};
use serde::{Serialize, de::DeserializeOwned};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::watch;
use tracing::warn;
use worterbuch_client::{Worterbuch, topic};

/// The audio device as a whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceInfo {
    /// The kind of device, e.g. "ALSA".
    pub backend: String,
    /// How applications find the device.
    pub name: String,
    pub inputs: usize,
    pub outputs: usize,
    pub sample_rate: u32,
    /// The frames the device moves on at once, if it has a fixed cycle.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycle_frames: Option<u32>,
}

/// How often something happened, and when it last happened (ms since the epoch).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct EventCount {
    pub count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last: Option<u64>,
}

impl EventCount {
    /// Take over a running total, remembering now as the last time if it grew.
    pub fn update(&mut self, count: u64) {
        if count > self.count {
            self.last = Some(now_millis());
        }
        self.count = count;
    }
}

/// One direction of the device, as applications use it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStream {
    /// "closed", "open", "setup", "prepared", "running" or "stopped"
    pub state: String,
    /// 0 until an application set up the stream.
    pub period_frames: u32,
    pub buffer_frames: u32,
    /// How often applications opened the stream.
    pub opens: u64,
    pub xruns: EventCount,
}

/// How punctual the virtual sound card's cycles are.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceTiming {
    /// Cycles that started more than a cycle late, so that one cycle did the work of several.
    pub late_cycles: EventCount,
    /// The latest start of a cycle since the last report, in µs after it was due.
    pub max_late_micros: u64,
}

/// Publishes the state of the audio device, and tells it which channel groups to offer and what its
/// channels are called.
#[derive(Clone)]
pub struct DeviceMonitor {
    wb: Worterbuch,
    app_id: String,
    groups: watch::Receiver<ChannelGroups>,
    channel_names: watch::Receiver<ChannelNames>,
    apply_channel_names: watch::Receiver<()>,
}

impl DeviceMonitor {
    pub(crate) fn new(
        wb: Worterbuch,
        app_id: String,
        groups: watch::Receiver<ChannelGroups>,
        channel_names: watch::Receiver<ChannelNames>,
        apply_channel_names: watch::Receiver<()>,
    ) -> Self {
        Self {
            wb,
            app_id,
            groups,
            channel_names,
            apply_channel_names,
        }
    }

    /// The channel groups in effect, which change while the device is open.
    pub fn groups(&self) -> watch::Receiver<ChannelGroups> {
        self.groups.clone()
    }

    /// The names of the patched device channels, which change while the device is open.
    pub fn channel_names(&self) -> watch::Receiver<ChannelNames> {
        self.channel_names.clone()
    }

    /// Changes when the user asks for the current channel names to be applied even though that interrupts
    /// audio. Only of interest to devices that can't always apply them right away, which tell with
    /// [`channel_names_outdated`](Self::channel_names_outdated).
    pub fn apply_channel_names(&self) -> watch::Receiver<()> {
        self.apply_channel_names.clone()
    }

    /// Whether applying the current channel names has to wait for the user, as it interrupts audio.
    pub async fn channel_names_outdated(&self, outdated: bool) {
        self.publish(
            topic!(self.app_id, "device", "channelNamesOutdated"),
            &outdated,
        )
        .await;
    }

    pub async fn info(&self, info: &DeviceInfo) {
        self.publish(topic!(self.app_id, "device", "info"), info)
            .await;
    }

    /// `direction` is "playback" or "capture".
    pub async fn stream(&self, direction: &str, stream: &DeviceStream) {
        self.publish(topic!(self.app_id, "device", "streams", direction), stream)
            .await;
    }

    /// A setting of the device from the web UI's configuration, `<app>/config/device/<name>`, if it
    /// is set and of the expected type.
    pub async fn setting<T: DeserializeOwned>(&self, name: &str) -> Option<T> {
        match self
            .wb
            .get::<T>(topic!(self.app_id, "config", "device", name))
            .await
        {
            Ok(value) => value,
            Err(e) => {
                warn!("Could not read the device setting '{name}': {e}");
                None
            }
        }
    }

    pub async fn timing(&self, timing: &DeviceTiming) {
        self.publish(topic!(self.app_id, "device", "timing"), timing)
            .await;
    }

    pub(crate) async fn clear(&self) {
        if let Err(e) = self
            .wb
            .pdelete_async(topic!(self.app_id, "device", "#"), true)
            .await
        {
            warn!("Could not remove the audio device's state: {e}");
        }
    }

    async fn publish(&self, key: String, value: &impl Serialize) {
        if let Err(e) = self.wb.set_async(key, value).await {
            warn!("Could not publish the audio device's state: {e}");
        }
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_count_remembers_when_it_grew() {
        let mut events = EventCount::default();
        events.update(0);
        assert_eq!(events.last, None);
        events.update(2);
        assert_eq!(events.count, 2);
        let last = events.last.expect("set when the count grew");
        events.update(2);
        assert_eq!(events.last, Some(last));
    }

    #[test]
    fn serializes_for_the_web_ui() {
        let stream = DeviceStream {
            state: "running".to_owned(),
            period_frames: 1536,
            buffer_frames: 6144,
            opens: 1,
            xruns: EventCount {
                count: 1,
                last: Some(5),
            },
        };
        assert_eq!(
            serde_json::to_value(&stream).unwrap(),
            serde_json::json!({
                "state": "running",
                "periodFrames": 1536,
                "bufferFrames": 6144,
                "opens": 1,
                "xruns": { "count": 1, "last": 5 }
            })
        );
    }
}
