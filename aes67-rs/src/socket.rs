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
    config::SocketConfig,
    error::{ConfigResult, ReceiverInternalResult, SenderInternalResult},
    receiver::config::ReceiverConfig,
};
use miette::{IntoDiagnostic, Result};
use pnet::datalink::NetworkInterface;
use socket2::{
    Domain, InterfaceIndexOrAddress, Protocol as SockProto, SockAddr, Socket, TcpKeepalive, Type,
};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket},
    num::NonZeroU32,
    time::Duration,
};
use tracing::{info, instrument};

#[instrument]
pub fn init_tcp_socket(bind_addr: IpAddr, port: u16, config: SocketConfig) -> Result<TcpListener> {
    let addr = format!("{bind_addr}:{port}");
    let addr: SocketAddr = addr.parse().into_diagnostic()?;

    let mut tcp_keepalive = TcpKeepalive::new();
    if let Some(keepalive) = config.keepalive_time {
        tcp_keepalive = tcp_keepalive.with_time(keepalive);
    }
    if let Some(keepalive) = config.keepalive_interval {
        tcp_keepalive = tcp_keepalive.with_interval(keepalive);
    }
    if let Some(retries) = config.keepalive_retries {
        tcp_keepalive = tcp_keepalive.with_retries(retries);
    }
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(SockProto::TCP)).into_diagnostic()?;

    socket.set_reuse_address(true).into_diagnostic()?;
    socket.set_nonblocking(true).into_diagnostic()?;
    socket.set_keepalive(true).into_diagnostic()?;
    socket.set_tcp_keepalive(&tcp_keepalive).into_diagnostic()?;
    socket
        .set_tcp_user_timeout(config.user_timeout)
        .into_diagnostic()?;
    socket.set_tcp_nodelay(true).into_diagnostic()?;
    socket.bind(&SockAddr::from(addr)).into_diagnostic()?;
    socket.listen(1024).into_diagnostic()?;
    let listener = socket.into();

    Ok(listener)
}

#[instrument]
pub fn create_rx_socket(
    config: &ReceiverConfig,
    iface: NetworkInterface,
) -> ReceiverInternalResult<UdpSocket> {
    Ok(try_create_rx_socket(config, iface)?)
}

fn try_create_rx_socket(
    config: &ReceiverConfig,
    iface: NetworkInterface,
) -> ConfigResult<UdpSocket> {
    // TODO for unicast addresses check if the IP exists on this machine and reject otherwise
    // TODO for IPv4 check if the TTL allows packets to reach this machine and reject otherwise

    let socket = match &config.source {
        SocketAddr::V4(addr) => create_ipv4_rx_socket(*addr.ip(), iface, addr.port())?,
        SocketAddr::V6(addr) => create_ipv6_rx_socket(*addr.ip(), iface, addr.port())?,
    };

    socket.set_read_timeout(Some(Duration::from_millis(100)))?;

    Ok(socket.into())
}

#[instrument]
pub fn create_tx_socket(
    target: SocketAddr,
    iface: NetworkInterface,
) -> SenderInternalResult<UdpSocket> {
    // the socket must match the target's address family, whatever addresses the interface has
    let socket = match target {
        SocketAddr::V4(_) => {
            let v4_address = iface
                .ips
                .iter()
                .find_map(|it| match it.ip() {
                    IpAddr::V4(ip) => Some(ip),
                    _ => None,
                })
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::AddrNotAvailable,
                        format!("interface {} has no IPv4 address", iface.name),
                    )
                })?;
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(SockProto::UDP))?;
            socket.bind_device_by_index_v4(NonZeroU32::new(iface.index))?;
            socket.set_multicast_if_v4(&v4_address)?;
            socket
        }
        SocketAddr::V6(_) => {
            let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(SockProto::UDP))?;
            socket.bind_device_by_index_v6(NonZeroU32::new(iface.index))?;
            socket.set_multicast_if_v6(iface.index)?;
            socket
        }
    };

    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;

    Ok(socket.into())
}

#[instrument]
pub fn create_ipv4_rx_socket(
    ip_addr: Ipv4Addr,
    iface: NetworkInterface,
    port: u16,
) -> ConfigResult<Socket> {
    info!(
        "Creating IPv4 {} RX socket for stream {}:{} at {}",
        if ip_addr.is_multicast() {
            "multicast"
        } else {
            "unicast"
        },
        ip_addr,
        port,
        iface.name
    );

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(SockProto::UDP))?;

    socket.set_reuse_address(true)?;

    if ip_addr.is_multicast() {
        socket.join_multicast_v4_n(&ip_addr, &InterfaceIndexOrAddress::Index(iface.index))?;
        socket.bind(&SockAddr::from(SocketAddr::new(IpAddr::V4(ip_addr), port)))?;
    } else {
        // fails if the address does not belong to this machine
        socket.bind_device_by_index_v4(NonZeroU32::new(iface.index))?;
        socket.bind(&SockAddr::from(SocketAddr::new(IpAddr::V4(ip_addr), port)))?;
    }
    Ok(socket)
}

#[instrument]
pub fn create_ipv6_rx_socket(
    ip_addr: Ipv6Addr,
    iface: NetworkInterface,
    port: u16,
) -> ConfigResult<Socket> {
    info!(
        "Creating IPv6 {} RX socket for stream {}:{} at {}",
        if ip_addr.is_multicast() {
            "multicast"
        } else {
            "unicast"
        },
        ip_addr,
        port,
        iface.name
    );

    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(SockProto::UDP))?;

    socket.set_reuse_address(true)?;
    socket.set_read_timeout(Some(Duration::from_millis(250)))?;

    if ip_addr.is_multicast() {
        socket.join_multicast_v6(&ip_addr, iface.index)?;
        socket.bind(&SockAddr::from(SocketAddr::new(IpAddr::V6(ip_addr), port)))?;
    } else {
        // fails if the address does not belong to this machine
        socket.bind_device_by_index_v6(NonZeroU32::new(iface.index))?;
        socket.bind(&SockAddr::from(SocketAddr::new(IpAddr::V6(ip_addr), port)))?;
    }
    Ok(socket)
}

#[cfg(test)]
mod test {
    use super::*;
    use pnet::datalink;

    fn loopback() -> NetworkInterface {
        datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback interface")
    }

    #[test]
    fn tx_socket_matches_target_address_family() {
        for local in [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ] {
            let receiver = UdpSocket::bind((local, 0)).expect("receiver bound");
            receiver
                .set_read_timeout(Some(Duration::from_secs(1)))
                .expect("timeout set");
            let target = receiver.local_addr().expect("receiver address");

            // loopback has both IPv4 and IPv6 addresses
            let socket = create_tx_socket(target, loopback()).expect("socket created");
            let mut sent = false;
            for _ in 0..100 {
                // the socket is non-blocking
                match socket.send_to(b"rtp", target) {
                    Ok(_) => {
                        sent = true;
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(1))
                    }
                    Err(e) => panic!("sending to {target} failed: {e}"),
                }
            }
            assert!(sent);

            let mut buf = [0u8; 16];
            let (len, _) = receiver.recv_from(&mut buf).expect("packet received");
            assert_eq!(&buf[..len], b"rtp");
        }
    }

    #[test]
    fn unicast_ipv4_rx_socket_receives_data() {
        let socket: UdpSocket = create_ipv4_rx_socket(Ipv4Addr::LOCALHOST, loopback(), 0)
            .expect("socket created")
            .into();
        socket
            .set_read_timeout(Some(Duration::from_secs(1)))
            .expect("timeout set");
        let addr = socket.local_addr().expect("socket is bound");
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("sender bound");
        sender.send_to(b"rtp", addr).expect("packet sent");

        let mut buf = [0u8; 16];
        let (len, _) = socket.recv_from(&mut buf).expect("packet received");
        assert_eq!(&buf[..len], b"rtp");
    }
}
