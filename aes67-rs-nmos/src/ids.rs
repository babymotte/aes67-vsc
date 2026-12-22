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

//! Resource ids. They are derived from a random seed that is kept for the node, so a resource keeps its
//! id across restarts, and a stream that is stopped and started again is still the same resource.

use std::fmt::Display;
use uuid::Uuid;

/// A sender or receiver of the backend, e.g. its session id.
pub type StreamKey = u64;

fn derive(seed: &Uuid, name: impl Display) -> Uuid {
    Uuid::new_v5(seed, name.to_string().as_bytes())
}

pub fn node_id(seed: &Uuid) -> Uuid {
    derive(seed, "node")
}

pub fn device_id(seed: &Uuid) -> Uuid {
    derive(seed, "device")
}

pub fn source_id(seed: &Uuid, sender: StreamKey) -> Uuid {
    derive(seed, format_args!("source/{sender}"))
}

pub fn flow_id(seed: &Uuid, sender: StreamKey) -> Uuid {
    derive(seed, format_args!("flow/{sender}"))
}

pub fn sender_id(seed: &Uuid, sender: StreamKey) -> Uuid {
    derive(seed, format_args!("sender/{sender}"))
}

pub fn receiver_id(seed: &Uuid, receiver: StreamKey) -> Uuid {
    derive(seed, format_args!("receiver/{receiver}"))
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn ids_are_stable_and_distinct() {
        let seed = Uuid::parse_str("6f1b7a8e-3c2d-4f5e-9a0b-1c2d3e4f5a6b").unwrap();
        assert_eq!(sender_id(&seed, 42), sender_id(&seed, 42));
        assert_ne!(sender_id(&seed, 42), sender_id(&seed, 43));
        assert_ne!(sender_id(&seed, 42), receiver_id(&seed, 42));
        assert_ne!(source_id(&seed, 42), flow_id(&seed, 42));
        let other = Uuid::new_v4();
        assert_ne!(node_id(&seed), node_id(&other));
        assert_eq!(sender_id(&seed, 42).get_version_num(), 5);
    }
}
