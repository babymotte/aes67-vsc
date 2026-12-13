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

//! A client for the PTP management protocol as served by linuxptp's `ptp4l` on its Unix domain
//! sockets.
//!
//! `ptp4l` offers a read-write socket (default `/var/run/ptp4l`, accessible to root only) and a
//! read-only socket (default `/var/run/ptp4lro`, accessible to everyone). `GET` requests work on
//! both, except for some linuxptp specific data sets like `PORT_PROPERTIES_NP`, which are only
//! answered on the read-write socket.
//!
//! The client is blocking. Use it from a dedicated thread or a blocking task in async code.

mod message;
mod types;

pub use message::{ALL_PORTS, Response, ResponseBody, decode_response, encode_get, error_name};
pub use types::*;

use std::{
    io,
    os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixDatagram},
    },
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

/// Default path of ptp4l's read-only management socket
pub const DEFAULT_RO_SOCKET: &str = "/var/run/ptp4lro";
/// Default path of ptp4l's read-write management socket
pub const DEFAULT_RW_SOCKET: &str = "/var/run/ptp4l";

/// Default time to wait for responses
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("no response from PTP management socket")]
    Timeout,
    #[error("request for {id} rejected: {} ({code:#06x}) {message}", error_name(*code))]
    ManagementError {
        id: ManagementId,
        code: u16,
        message: String,
    },
    #[error("malformed management message: {0}")]
    Malformed(&'static str),
}

impl Error {
    /// Whether the server does not know or does not allow the requested data set (e.g.
    /// `PORT_PROPERTIES_NP` on the read-only socket).
    pub fn is_not_supported(&self) -> bool {
        matches!(
            self,
            Error::ManagementError {
                code: 0x0002 | 0x0006,
                ..
            }
        )
    }
}

pub type Result<T> = std::result::Result<T, Error>;

static CLIENT_COUNTER: AtomicU32 = AtomicU32::new(0);

/// A management client connected to one ptp4l instance.
#[derive(Debug)]
pub struct Client {
    socket: UnixDatagram,
    path: PathBuf,
    domain: u8,
    source: PortIdentity,
    sequence_id: u16,
    timeout: Duration,
    number_ports: Option<u16>,
    buf: Box<[u8]>,
}

impl Client {
    /// Connect to the management socket at `path` and discover the PTP domain ptp4l is running on.
    /// ptp4l silently ignores requests for any other domain than its own.
    pub fn connect(path: impl AsRef<Path>) -> Result<Self> {
        let mut client = Self::connect_with_domain(path, 0)?;
        client.discover_domain()?;
        Ok(client)
    }

    /// Connect to the management socket at `path`, using a known PTP domain.
    pub fn connect_with_domain(path: impl AsRef<Path>, domain: u8) -> Result<Self> {
        let pid = std::process::id();
        let counter = CLIENT_COUNTER.fetch_add(1, Ordering::Relaxed);
        // the abstract namespace needs no file system permissions and is cleaned up automatically
        let name = format!("ptp-management-{pid}-{counter}");
        let addr = SocketAddr::from_abstract_name(name.as_bytes())?;
        let socket = UnixDatagram::bind_addr(&addr)?;
        socket.connect(path.as_ref())?;
        Ok(Self {
            socket,
            path: path.as_ref().to_owned(),
            domain,
            source: PortIdentity {
                clock_identity: ClockIdentity([0; 8]),
                port_number: pid as u16,
            },
            sequence_id: 0,
            timeout: DEFAULT_TIMEOUT,
            number_ports: None,
            buf: vec![0; 1500].into_boxed_slice(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The PTP domain requests are sent for
    pub fn domain(&self) -> u8 {
        self.domain
    }

    pub fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }

    /// Read a data set that exists once per clock.
    pub fn get<T: DataSet>(&mut self) -> Result<T> {
        let mut responses = self.get_raw(T::ID, 1)?;
        let (_, data) = responses.pop().ok_or(Error::Timeout)?;
        T::parse(&data)
    }

    /// Read a data set from every port of the clock.
    pub fn get_ports<T: DataSet>(&mut self) -> Result<Vec<T>> {
        let number_ports = match self.number_ports {
            Some(it) if T::PER_PORT => it,
            None if T::PER_PORT => {
                let ports = self.get::<DefaultDataSet>()?.number_ports;
                self.number_ports = Some(ports);
                ports
            }
            _ => 1,
        };
        self.get_raw(T::ID, number_ports as usize)?
            .into_iter()
            .map(|(_, data)| T::parse(&data))
            .collect()
    }

    pub fn default_data_set(&mut self) -> Result<DefaultDataSet> {
        self.get()
    }

    pub fn current_data_set(&mut self) -> Result<CurrentDataSet> {
        self.get()
    }

    pub fn parent_data_set(&mut self) -> Result<ParentDataSet> {
        self.get()
    }

    pub fn time_status(&mut self) -> Result<TimeStatus> {
        self.get()
    }

    pub fn port_data_sets(&mut self) -> Result<Vec<PortDataSet>> {
        self.get_ports()
    }

    /// Only answered on ptp4l's read-write socket.
    pub fn port_properties(&mut self) -> Result<Vec<PortProperties>> {
        self.get_ports()
    }

    /// Send a `GET` for any management ID to all ports and collect up to `max_responses` responses,
    /// returning the source port and TLV data of each. Returns as soon as `max_responses` have
    /// been received, otherwise when the timeout expires, which is only an error if no response
    /// was received at all. A rejected request yields [`Error::ManagementError`].
    pub fn get_raw(
        &mut self,
        id: ManagementId,
        max_responses: usize,
    ) -> Result<Vec<(PortIdentity, Vec<u8>)>> {
        self.sequence_id = self.sequence_id.wrapping_add(1);
        let sequence_id = self.sequence_id;
        let request = encode_get(self.domain, sequence_id, self.source, ALL_PORTS, id);
        self.drain()?;
        self.socket.send(&request)?;

        let deadline = Instant::now() + self.timeout;
        let mut responses = Vec::new();
        while responses.len() < max_responses {
            let Some(response) = self.receive(deadline)? else {
                break;
            };
            if response.sequence_id != sequence_id
                || response.domain != self.domain
                || response.id != id
            {
                continue;
            }
            match response.body {
                ResponseBody::Data(data) => responses.push((response.source, data)),
                ResponseBody::Error { code, message } => {
                    return Err(Error::ManagementError { id, code, message });
                }
            }
        }

        if responses.is_empty() {
            Err(Error::Timeout)
        } else {
            Ok(responses)
        }
    }

    fn discover_domain(&mut self) -> Result<()> {
        if self.get::<DefaultDataSet>().is_ok() {
            return Ok(());
        }

        // send a request for every other domain at once, using the domain as sequence ID, and
        // keep the domain of whichever request gets answered
        self.drain()?;
        for domain in 1..=u8::MAX {
            let request = encode_get(
                domain,
                domain as u16,
                self.source,
                ALL_PORTS,
                ManagementId::DEFAULT_DATA_SET,
            );
            self.socket.send(&request)?;
        }

        let deadline = Instant::now() + self.timeout;
        while let Some(response) = self.receive(deadline)? {
            if response.id == ManagementId::DEFAULT_DATA_SET
                && response.sequence_id == response.domain as u16
            {
                self.domain = response.domain;
                self.sequence_id = response.domain as u16;
                return Ok(());
            }
        }
        Err(Error::Timeout)
    }

    /// Receive the next management response, or `None` once the deadline has passed.
    fn receive(&mut self, deadline: Instant) -> Result<Option<Response>> {
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            self.socket.set_read_timeout(Some(deadline - now))?;
            let len = match self.socket.recv(&mut self.buf) {
                Ok(len) => len,
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    return Ok(None);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            // ignore anything that is not a well formed management response
            if let Ok(Some(response)) = decode_response(&self.buf[..len]) {
                return Ok(Some(response));
            }
        }
    }

    /// Discard late responses to earlier requests.
    fn drain(&mut self) -> Result<()> {
        self.socket.set_nonblocking(true)?;
        let result = loop {
            match self.socket.recv(&mut self.buf) {
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e.into()),
            }
        };
        self.socket.set_nonblocking(false)?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    const PTP4L_CLOCK: ClockIdentity =
        ClockIdentity([0x3c, 0xfd, 0xfe, 0xff, 0xfe, 0x1b, 0x2d, 0xe2]);
    const GM: ClockIdentity = ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x0f, 0xfa, 0xd0]);

    const DEFAULT_DATA_SET: &str = "0d12004a000000000000000000000000000000003cfdfefffe1b2de200000007007f000000000000000010920000020000010016200003000001fffffeffffff3cfdfefffe1b2de20000";
    const CURRENT_DATA_SET: &str = "0d120048000000000000000000000000000000003cfdfefffe1b2de200000007007f00000000000000001092000002000001001420010001ffffffffffdb00000000000012a40000";
    const PARENT_DATA_SET: &str = "0d120056000000000000000000000000000000003cfdfefffe1b2de200000007007f0000000000000000109200000200000100222002001dc1fffe0ffad100040000ffff7ffffffff7f8fef06070001dc1fffe0ffad0";
    const TIME_STATUS_NP: &str = "0d120068000000000000000000000000000000003cfdfefffe1b2de200000007007f000000000000000010920000020000010034c000ffffffffffffffef003f64d1e6d1fb920000000000000000000000000000000000000000000000000001001dc1fffe0ffad0";
    const PORT_DATA_SET: &str = "0d120050000000000000000000000000000000003cfdfefffe1b2de200010007007f00000000000000001092000002000001001c20043cfdfefffe1b2de2000109000000000000000000010300010002";
    const NOT_SUPPORTED: &str = "0d12003c000000000000000000000000000000003cfdfefffe1b2de200000007007f0000000000000000109200000200000200080006c00400000000";
    const NO_SUCH_ID: &str = "0d12003c000000000000000000000000000000003cfdfefffe1b2de200010007007f0000000000000000109200000200000200080002777700000000";

    fn data_of<T: DataSet>(fixture: &str) -> T {
        let response = decode_response(&hex(fixture)).unwrap().unwrap();
        assert_eq!(response.sequence_id, 7);
        assert_eq!(response.domain, 0);
        assert_eq!(response.source.clock_identity, PTP4L_CLOCK);
        assert_eq!(response.id, T::ID);
        let ResponseBody::Data(data) = response.body else {
            panic!("expected data, got {:?}", response.body);
        };
        T::parse(&data).unwrap()
    }

    #[test]
    fn get_request_matches_pmc() {
        let request = encode_get(
            0,
            7,
            PortIdentity {
                clock_identity: ClockIdentity([0; 8]),
                port_number: 4242,
            },
            ALL_PORTS,
            ManagementId::DEFAULT_DATA_SET,
        );
        let expected = [
            "0d020036",         // type, version, length
            "00",               // domain
            &"00".repeat(15),   // minorSdoId, flags, correction, reserved
            "0000000000000000", // source clock identity
            "1092",             // source port number
            "0007",             // sequence ID
            "04",               // control
            "7f",               // log message interval
            &"ff".repeat(10),   // target port identity
            "0000",             // boundary hops
            "00",               // action GET
            "00",               // reserved
            "0001",
            "0002",
            "2000", // MANAGEMENT TLV for DEFAULT_DATA_SET
        ]
        .concat();
        assert_eq!(request, hex(&expected));
    }

    #[test]
    fn clock_identity_formats_like_linuxptp() {
        assert_eq!(GM.to_string(), "001dc1.fffe.0ffad0");
        assert_eq!(
            ClockIdentity::from_mac([0x3c, 0xfd, 0xfe, 0x1b, 0x2d, 0xe2]),
            PTP4L_CLOCK
        );
    }

    #[test]
    fn parses_default_data_set() {
        let ds: DefaultDataSet = data_of(DEFAULT_DATA_SET);
        assert!(ds.two_step);
        assert!(ds.slave_only);
        assert_eq!(ds.number_ports, 1);
        assert_eq!(ds.priority1, 255);
        assert_eq!(ds.clock_quality.clock_class, 255);
        assert_eq!(ds.clock_quality.clock_accuracy, 0xfe);
        assert_eq!(ds.clock_quality.offset_scaled_log_variance, 0xffff);
        assert_eq!(ds.priority2, 255);
        assert_eq!(ds.clock_identity, PTP4L_CLOCK);
        assert_eq!(ds.domain_number, 0);
    }

    #[test]
    fn parses_current_data_set() {
        let ds: CurrentDataSet = data_of(CURRENT_DATA_SET);
        assert_eq!(ds.steps_removed, 1);
        assert_eq!(ds.offset_from_master_ns, -37.0);
        assert!((ds.mean_path_delay_ns - 4772.0).abs() < 1.0);
    }

    #[test]
    fn parses_parent_data_set() {
        let ds: ParentDataSet = data_of(PARENT_DATA_SET);
        // the parent is a boundary clock port, not the grandmaster itself
        assert_eq!(
            ds.parent_port_identity.clock_identity,
            ClockIdentity([0x00, 0x1d, 0xc1, 0xff, 0xfe, 0x0f, 0xfa, 0xd1])
        );
        assert_eq!(ds.parent_port_identity.port_number, 4);
        assert_eq!(ds.grandmaster_identity, GM);
        assert_eq!(ds.grandmaster_priority1, 0xf7);
        assert_eq!(ds.grandmaster_clock_quality.clock_class, 0xf8);
        assert_eq!(
            ds.grandmaster_clock_quality.offset_scaled_log_variance,
            0xf060
        );
        assert_eq!(ds.grandmaster_priority2, 0x70);
    }

    #[test]
    fn parses_time_status() {
        let ts: TimeStatus = data_of(TIME_STATUS_NP);
        assert_eq!(ts.master_offset_ns, -17);
        assert!(ts.gm_present);
        assert_eq!(ts.gm_identity, GM);
    }

    #[test]
    fn parses_port_data_set() {
        let ds: PortDataSet = data_of(PORT_DATA_SET);
        assert_eq!(ds.port_identity.clock_identity, PTP4L_CLOCK);
        assert_eq!(ds.port_identity.port_number, 1);
        assert_eq!(ds.port_state, PortState::Slave);
        assert_eq!(ds.log_announce_interval, 1);
        assert_eq!(ds.announce_receipt_timeout, 3);
        assert_eq!(ds.delay_mechanism, 1);
        assert_eq!(ds.version_number, 2);
    }

    #[test]
    fn parses_error_status() {
        let response = decode_response(&hex(NOT_SUPPORTED)).unwrap().unwrap();
        assert_eq!(response.id, ManagementId::PORT_PROPERTIES_NP);
        assert_eq!(
            response.body,
            ResponseBody::Error {
                code: 0x0006,
                message: String::new()
            }
        );

        let response = decode_response(&hex(NO_SUCH_ID)).unwrap().unwrap();
        assert_eq!(response.id, ManagementId(0x7777));
        assert!(matches!(
            response.body,
            ResponseBody::Error { code: 0x0002, .. }
        ));
    }

    #[test]
    fn rejects_truncated_messages() {
        let msg = hex(PARENT_DATA_SET);
        for len in 0..msg.len() {
            let Ok(Some(response)) = decode_response(&msg[..len]) else {
                continue;
            };
            panic!("truncated message of {len} bytes was accepted: {response:?}");
        }
    }

    #[test]
    fn requests_are_not_responses() {
        let request = encode_get(0, 1, ALL_PORTS, ALL_PORTS, ManagementId::DEFAULT_DATA_SET);
        assert_eq!(decode_response(&request).unwrap(), None);
    }

    /// Run with `AES67_TEST_PTP4L_SOCKET=/var/run/ptp4lro cargo test -p ptp-management -- --ignored`
    #[test]
    #[ignore = "needs a running ptp4l"]
    fn live_ptp4l() {
        let path = std::env::var("AES67_TEST_PTP4L_SOCKET").unwrap_or(DEFAULT_RO_SOCKET.to_owned());
        let mut client = Client::connect(&path).unwrap();
        let default = client.default_data_set().unwrap();
        println!("domain {}: {default:?}", client.domain());
        println!("{:?}", client.current_data_set().unwrap());
        println!("{:?}", client.parent_data_set().unwrap());
        println!("{:?}", client.time_status().unwrap());
        let ports = client.port_data_sets().unwrap();
        println!("{ports:?}");
        assert_eq!(ports.len(), default.number_ports as usize);
        match client.port_properties() {
            Ok(props) => println!("{props:?}"),
            Err(e) => {
                assert!(e.is_not_supported(), "{e}");
                println!("{e}");
            }
        }
    }
}
