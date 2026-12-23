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

use crate::monitoring::{PoStats, Report};
use tokio::sync::mpsc;

pub struct PlayoutStats {
    #[expect(
        dead_code,
        reason = "scaffolding: playout stats processing is not implemented yet (see TODO in process)"
    )]
    id: String,
    #[expect(
        dead_code,
        reason = "scaffolding: playout stats processing is not implemented yet (see TODO in process)"
    )]
    tx: mpsc::Sender<Report>,
}

impl PlayoutStats {
    pub fn new(id: String, tx: mpsc::Sender<Report>) -> Self {
        Self { id, tx }
    }

    pub(crate) async fn process(&self, stats: PoStats) {
        match stats {
            PoStats::BufferUnderrun => {
                // TODO
            }
        }
    }
}
