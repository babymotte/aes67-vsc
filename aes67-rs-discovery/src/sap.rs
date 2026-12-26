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
    Session,
    error::{DiscoveryError, DiscoveryResult},
};
use aes67_rs::legs::Leg;
use aes67_rs_sdp::SdpWrapper;
use sap_rs::{Event, Sap, SapConfig};
use std::time::{Duration, SystemTime};
use tokio::select;
use tosub::Subsystem;
use tracing::{debug, info};
use worterbuch_client::{Value, Worterbuch, topic};

/// The longest time between two announcements of a session announced with the SAP configuration used
/// here. Once SAP has listened this long, every session announced on the network has been seen at least
/// once.
pub fn max_announcement_interval() -> Duration {
    let config = SapConfig::default();
    config
        .announcement_interval
        .mul_f64(1.0 + config.announcement_jitter)
}

/// SAP on one of the audio network interfaces: announces sessions and stores the ones it discovers.
pub struct SapLeg {
    pub sap: Sap,
    task: Option<Subsystem>,
}

impl SapLeg {
    /// Send deletions for the announced sessions, stop discovering and forget the discovered
    /// sessions. Returns once SAP has stopped.
    pub async fn stop(&self) {
        if let Some(task) = &self.task {
            task.request_local_shutdown();
            task.join().await.ok();
        }
    }
}

pub async fn start_discovery(
    subsys: &Subsystem,
    app_id: String,
    wb: Worterbuch,
    leg: Leg,
    iface_name: &str,
) -> DiscoveryResult<SapLeg> {
    info!("Starting SAP discovery on {leg} network interface {iface_name} …");

    let (sap, mut events) = Sap::new(iface_name, SapConfig::default()).await?;

    let sapc = sap.clone();
    let task = subsys.spawn(format!("sap-{leg}"), move |s| async move {
        // TODO fetch current discovery entries
        // TODO track session age and remove old ones

        loop {
            select! {
                _ = s.shutdown_requested() => break,
                evt = events.recv() => match evt {
                    Some(msg) => process_event(msg, leg, &app_id, &wb).await?,
                    None => break,
                }
            }
        }

        // sends a deletion for each announced session
        sapc.shutdown().await;
        // what was discovered on this leg is no longer kept up to date
        wb.pdelete::<Value>(topic!(app_id, "discovery", "sap", leg, "#"), true)
            .await?;

        info!("SAP discovery on {leg} network interface stopped.");

        Ok::<(), DiscoveryError>(())
    });

    Ok(SapLeg { sap, task })
}

/// Announcements are stored per leg, so that a session that is announced on both networks stays known while
/// one of them is down.
async fn process_event(
    msg: Event,
    leg: Leg,
    instance_name: &str,
    wb: &Worterbuch,
) -> DiscoveryResult<()> {
    match msg {
        Event::SessionFound(sa) => {
            let key = topic!(
                instance_name,
                "discovery",
                "sap",
                leg,
                sa.originating_source.to_string(),
                sa.msg_id_hash
            );

            debug!(
                "SDP {} was announced by {}:\n{}",
                sa.msg_id_hash, sa.originating_source, sa.sdp
            );

            let session = Session {
                description: SdpWrapper(sa.sdp),
                timestamp: SystemTime::now(),
            };

            wb.set_async(key, session).await?;
        }
        Event::SessionUpdated { current, .. } => {
            let key = topic!(
                instance_name,
                "discovery",
                "sap",
                leg,
                current.originating_source.to_string(),
                current.msg_id_hash
            );

            debug!(
                "SDP {} was updated by {}:\n{}",
                current.msg_id_hash, current.originating_source, current.sdp
            );

            let session = Session {
                description: SdpWrapper(current.sdp),
                timestamp: SystemTime::now(),
            };

            wb.set_async(key, session).await?;
        }
        Event::SessionLost(sa) => {
            let key = topic!(
                instance_name,
                "discovery",
                "sap",
                leg,
                sa.originating_source.to_string(),
                sa.msg_id_hash
            );
            debug!(
                "SDP {} was deleted by {}.",
                sa.msg_id_hash, sa.originating_source
            );
            wb.delete_async(key).await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn max_announcement_interval_covers_the_jitter() {
        let config = SapConfig::default();
        let max = max_announcement_interval();
        assert!(max > config.announcement_interval);
        assert!(max < config.announcement_interval * 2);
    }
}
