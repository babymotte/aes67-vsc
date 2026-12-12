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

use crate::error::DiscoveryResult;
use tosub::Subsystem;
use worterbuch_client::Worterbuch;

mod sessions;

pub async fn start(subsys: Subsystem, id: String, worterbuch: Worterbuch) -> DiscoveryResult<()> {
    let instance_name = id.clone();
    let wb = worterbuch.clone();
    let sessions = subsys.spawn("sessions", async |s| {
        sessions::start(s, instance_name, wb).await
    });

    if let Some(sessions) = sessions {
        let _ = sessions.join().await;
    }

    Ok(())
}
