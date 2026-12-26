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

//! Names the device's ports after what is patched to them, e.g. `playback_1 Laptop - Left`. Ports that
//! are not patched are just called `playback_1` etc.
//!
//! Every port also has a stable name, the one it has while it is not patched. Our own session manager
//! saves connections by stable names, so they don't depend on the routing.

use aes67_rs_vsc_management_agent::names::{ChannelNames, numbered};
use jack::{Client, jack_sys};
use std::ffi::{CString, c_char, c_int};
use tokio::sync::watch;
use tracing::{info, warn};

/// The names of the device's ports.
pub struct PortNames {
    /// The client's name and a colon, what full port names start with.
    prefix: String,
    /// The capture ports, then the playback ports.
    ports: Vec<OwnPort>,
    inputs: usize,
    names: watch::Receiver<ChannelNames>,
}

/// The short names of a port.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OwnPort {
    stable: String,
    current: String,
}

impl PortNames {
    /// The names for the ports of a device with `inputs` and `outputs`, which must be registered with
    /// the names in [`capture`](Self::capture) and [`playback`](Self::playback).
    pub fn new(
        client_name: &str,
        inputs: usize,
        outputs: usize,
        mut names: watch::Receiver<ChannelNames>,
    ) -> Self {
        let current = port_names(inputs, outputs, &names.borrow_and_update());
        let stable = port_names(inputs, outputs, &ChannelNames::default());
        Self {
            prefix: format!("{client_name}:"),
            ports: stable
                .into_iter()
                .zip(current)
                .map(|(stable, current)| OwnPort { stable, current })
                .collect(),
            inputs,
            names,
        }
    }

    /// The current short names of the ports of the device inputs.
    pub fn capture(&self) -> impl Iterator<Item = &str> {
        self.ports[..self.inputs].iter().map(|p| p.current.as_str())
    }

    /// The current short names of the ports of the device outputs.
    pub fn playback(&self) -> impl Iterator<Item = &str> {
        self.ports[self.inputs..].iter().map(|p| p.current.as_str())
    }

    /// The full name of one of the client's ports.
    pub fn full(&self, short: &str) -> String {
        format!("{}{short}", self.prefix)
    }

    /// The stable full name of a port, or `full` itself if it is another client's.
    pub fn stable_name(&self, full: &str) -> String {
        self.translate(full, |p| &p.current, |p| &p.stable)
    }

    /// The current full name of the port with a stable full name, or `full` itself if it is another
    /// client's.
    pub fn current_name(&self, full: &str) -> String {
        self.translate(full, |p| &p.stable, |p| &p.current)
    }

    fn translate(
        &self,
        full: &str,
        from: impl Fn(&OwnPort) -> &String,
        to: impl Fn(&OwnPort) -> &String,
    ) -> String {
        full.strip_prefix(&self.prefix)
            .and_then(|short| self.ports.iter().find(|p| from(p) == short))
            .map_or_else(|| full.to_owned(), |p| self.full(to(p)))
    }

    /// Rename the ports if what is patched to them changed.
    pub fn update(&mut self, client: &Client) {
        if !self.names.has_changed().unwrap_or(false) {
            return;
        }
        let outputs = self.ports.len() - self.inputs;
        let targets = port_names(self.inputs, outputs, &self.names.borrow_and_update());
        for (port, name) in self.ports.iter_mut().zip(targets) {
            if port.current == name {
                continue;
            }
            let full = format!("{}{}", self.prefix, port.current);
            match rename(client, &full, &name) {
                Ok(()) => {
                    info!("JACK port '{full}' renamed to '{name}'.");
                    port.current = name;
                }
                Err(e) => warn!("Could not rename JACK port '{full}' to '{name}': {e}"),
            }
        }
    }
}

/// The short names of the ports, those of the device inputs first.
fn port_names(inputs: usize, outputs: usize, names: &ChannelNames) -> Vec<String> {
    let capture = (0..inputs).map(|i| format!("capture_{}", numbered(i, names.inputs.get(&i))));
    let playback = (0..outputs).map(|i| format!("playback_{}", numbered(i, names.outputs.get(&i))));
    capture.chain(playback).collect()
}

/// `jack_port_rename`, which the `jack` crate doesn't offer: its `Port::set_name` calls the deprecated
/// `jack_port_set_name`, which does nothing in PipeWire's JACK library.
fn rename(client: &Client, full_name: &str, new_name: &str) -> Result<(), String> {
    type JackPortRename = unsafe extern "C" fn(
        *mut jack_sys::jack_client_t,
        *mut jack_sys::jack_port_t,
        *const c_char,
    ) -> c_int;

    let port = client.port_by_name(full_name).ok_or("no such port")?;
    let new_name = CString::new(new_name).map_err(|e| e.to_string())?;
    let library = jack_sys::library().map_err(|e| e.to_string())?;
    // SAFETY: this is the function's signature in jack.h
    let jack_port_rename = unsafe { library.get::<JackPortRename>(b"jack_port_rename\0") }
        .map_err(|e| e.to_string())?;
    // SAFETY: the client is open, the port is one of its own and exists until the client is closed
    match unsafe { jack_port_rename(client.raw(), port.raw(), new_name.as_ptr()) } {
        0 => Ok(()),
        code => Err(format!("error {code}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jack::{AudioIn, AudioOut, ClientOptions, PortFlags};
    use std::collections::BTreeMap;

    fn names(inputs: &[(usize, &str)], outputs: &[(usize, &str)]) -> ChannelNames {
        let map = |names: &[(usize, &str)]| -> BTreeMap<usize, String> {
            names.iter().map(|(i, n)| (*i, (*n).to_owned())).collect()
        };
        ChannelNames {
            inputs: map(inputs),
            outputs: map(outputs),
        }
    }

    #[test]
    fn ports_have_stable_and_current_names() {
        let (_tx, rx) = watch::channel(names(&[(1, "XCEL - 1")], &[(0, "Laptop - Left")]));
        let ports = PortNames::new("vsc", 2, 2, rx);
        assert_eq!(
            ports.capture().collect::<Vec<_>>(),
            ["capture_1", "capture_2 XCEL - 1"]
        );
        assert_eq!(
            ports.playback().collect::<Vec<_>>(),
            ["playback_1 Laptop - Left", "playback_2"]
        );
        assert_eq!(ports.stable_name("vsc:capture_2 XCEL - 1"), "vsc:capture_2");
        assert_eq!(
            ports.current_name("vsc:playback_1"),
            "vsc:playback_1 Laptop - Left"
        );
        assert_eq!(ports.stable_name("REAPER:out1"), "REAPER:out1");
        assert_eq!(ports.current_name("other:capture_2"), "other:capture_2");
    }

    /// Run with `pw-jack cargo test -p aes67-rs-jack-vsc -- --ignored`, or with a JACK server running.
    #[test]
    #[ignore = "needs a JACK server"]
    fn renamed_ports_keep_their_connections() {
        let open = |name| Client::new(name, ClientOptions::NO_START_SERVER).unwrap().0;
        let client = open("aes67-port-names-test");
        let (tx, rx) = watch::channel(names(&[(0, "XCEL - 1")], &[]));
        let mut ports = PortNames::new(client.name(), 2, 0, rx);
        for name in ports.capture() {
            client.register_port(name, AudioOut::default()).unwrap();
        }
        let first = ports.full("capture_1 XCEL - 1");
        let client = client.activate_async((), ()).unwrap();

        let other = open("aes67-port-names-peer");
        let peer = other.register_port("in", AudioIn::default()).unwrap();
        let peer_name = peer.name().unwrap();
        let other = other.activate_async((), ()).unwrap();

        let settle = || std::thread::sleep(std::time::Duration::from_millis(300));
        settle();
        client
            .as_client()
            .connect_ports_by_name(&first, &peer_name)
            .unwrap();
        settle();

        // what other applications see
        let pattern = format!("^{}:", client.as_client().name());
        let seen = || {
            settle();
            let mut ports = other
                .as_client()
                .ports(Some(&pattern), None, PortFlags::empty());
            ports.sort();
            ports
        };
        let expect = |expected: [&str; 2]| {
            let mut expected = expected.map(|n| format!("{}:{n}", client.as_client().name()));
            expected.sort();
            assert_eq!(seen(), expected);
        };
        expect(["capture_1 XCEL - 1", "capture_2"]);

        // swapped, and back to the stable names
        for (channels, expected) in [
            (
                vec![(0, "Laptop - Left")],
                ["capture_1 Laptop - Left", "capture_2"],
            ),
            (
                vec![(0, "A : B - 1"), (1, "Laptop - Left")],
                ["capture_1 A B - 1", "capture_2 Laptop - Left"],
            ),
            (
                vec![(0, "Laptop - Left"), (1, "A : B - 1")],
                ["capture_1 Laptop - Left", "capture_2 A B - 1"],
            ),
            (vec![], ["capture_1", "capture_2"]),
        ] {
            tx.send_replace(names(&channels, &[]));
            ports.update(client.as_client());
            expect(expected);
            let connected = ports.full(expected[0]);
            assert!(peer.is_connected_to(&connected).unwrap(), "{connected}");
        }
    }
}
