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
    config::{Dscp, SocketConfig},
    error::{ConfigResult, ReceiverInternalResult, SenderInternalResult},
};
use miette::{IntoDiagnostic, Result};
use pnet::datalink::NetworkInterface;
use socket2::{
    Domain, InterfaceIndexOrAddress, Protocol as SockProto, SockAddr, SockRef, Socket,
    TcpKeepalive, Type,
};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, UdpSocket},
    num::NonZeroU32,
    os::fd::AsRawFd,
    time::Duration,
};
use tracing::{info, instrument, warn};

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

/// The receive buffer requested for RTP receive sockets, unless configured otherwise, in bytes. Linux
/// reserves twice the requested size (half of it for its own bookkeeping), and with about 2.3 kB per
/// packet of a 64 channel L24 stream at 125 µs packet time, 1 MiB holds about 110 ms of it. The kernel
/// default (`net.core.rmem_default`, usually 208 KiB) holds about 11 ms, so a short stall of the
/// receiving thread loses packets.
pub const DEFAULT_RECEIVE_BUFFER_SIZE: usize = 1024 * 1024;

/// The largest receive buffer requested for RTP receive sockets, in bytes; larger configured sizes are
/// reduced to this. With `CAP_NET_ADMIN`, requests are not capped at `net.core.rmem_max`, so a mistyped
/// size would otherwise tie up that much kernel memory per socket. 64 MiB hold seconds of the largest
/// streams.
pub const MAX_RECEIVE_BUFFER_SIZE: usize = 64 * 1024 * 1024;

/// Create a socket for receiving from `source` on `iface` with a receive buffer of
/// [`DEFAULT_RECEIVE_BUFFER_SIZE`].
#[instrument]
pub fn create_rx_socket(
    source: SocketAddr,
    iface: NetworkInterface,
) -> ReceiverInternalResult<UdpSocket> {
    create_rx_socket_with_receive_buffer(source, iface, DEFAULT_RECEIVE_BUFFER_SIZE)
}

/// Create a socket for receiving from `source` on `iface` with a receive buffer of
/// `receive_buffer_size` bytes (0 keeps the kernel default), see [`set_receive_buffer_size`].
#[instrument]
pub fn create_rx_socket_with_receive_buffer(
    source: SocketAddr,
    iface: NetworkInterface,
    receive_buffer_size: usize,
) -> ReceiverInternalResult<UdpSocket> {
    Ok(try_create_rx_socket(source, iface, receive_buffer_size)?)
}

fn try_create_rx_socket(
    source: SocketAddr,
    iface: NetworkInterface,
    receive_buffer_size: usize,
) -> ConfigResult<UdpSocket> {
    // TODO for unicast addresses check if the IP exists on this machine and reject otherwise
    // TODO for IPv4 check if the TTL allows packets to reach this machine and reject otherwise

    let socket = match &source {
        SocketAddr::V4(addr) => create_ipv4_rx_socket(*addr.ip(), iface, addr.port())?,
        SocketAddr::V6(addr) => create_ipv6_rx_socket(*addr.ip(), iface, addr.port())?,
    };

    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    // a new socket already has the kernel default
    if receive_buffer_size > 0 {
        let reserved = set_receive_buffer_size(&socket, receive_buffer_size)?;
        let requested = receive_buffer_size.min(MAX_RECEIVE_BUFFER_SIZE);
        if reserved < requested.saturating_mul(2) {
            warn!(
                "Receive buffer for stream {source} capped at {reserved} bytes (kernel reservation), \
                 requested {requested} bytes: raise net.core.rmem_max or grant CAP_NET_ADMIN"
            );
        } else {
            info!("Receive buffer for stream {source}: {reserved} bytes (kernel reservation)");
        }
    }

    Ok(socket.into())
}

/// The TTL (IPv4) or hop limit (IPv6) of multicast packets, unless configured otherwise. It is also
/// the TTL announced in the `c=` line of session descriptions.
pub const DEFAULT_MULTICAST_TTL: u8 = 32;

/// Create a socket for sending to `target` on `iface`, multicast packets are sent with
/// [`DEFAULT_MULTICAST_TTL`].
#[instrument]
pub fn create_tx_socket(
    target: SocketAddr,
    iface: NetworkInterface,
    dscp: Dscp,
) -> SenderInternalResult<UdpSocket> {
    create_tx_socket_with_ttl(target, iface, dscp, DEFAULT_MULTICAST_TTL)
}

/// Create a socket for sending to `target` on `iface`, multicast packets are sent with the given TTL
/// (IPv4) or hop limit (IPv6). Without setting it, the kernel sends multicast with a TTL of 1, which
/// does not match the TTL announced in the session description and does not cross any router.
#[instrument]
pub fn create_tx_socket_with_ttl(
    target: SocketAddr,
    iface: NetworkInterface,
    dscp: Dscp,
    multicast_ttl: u8,
) -> SenderInternalResult<UdpSocket> {
    // the socket must match the target's address family, whatever addresses the interface has
    let socket = match target {
        SocketAddr::V4(_) => {
            let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(SockProto::UDP))?;
            socket.bind_device_by_index_v4(NonZeroU32::new(iface.index))?;
            set_multicast_if_by_index_v4(&socket, iface.index)?;
            socket.set_tos_v4(dscp.traffic_class())?;
            socket.set_multicast_ttl_v4(multicast_ttl.into())?;
            socket
        }
        SocketAddr::V6(_) => {
            let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(SockProto::UDP))?;
            socket.bind_device_by_index_v6(NonZeroU32::new(iface.index))?;
            socket.set_multicast_if_v6(iface.index)?;
            socket.set_tclass_v6(dscp.traffic_class())?;
            socket.set_multicast_hops_v6(multicast_ttl.into())?;
            socket
        }
    };

    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;

    Ok(socket.into())
}

/// Create a non-blocking socket for RTCP on `iface`, bound to `bind`: a multicast group (which is joined),
/// a local unicast address or the unspecified address. Multicast sent through the socket leaves through
/// `iface` with the given TTL (IPv4) or hop limit (IPv6).
pub(crate) fn create_rtcp_socket(
    bind: SocketAddr,
    iface: NetworkInterface,
    multicast_ttl: u8,
) -> ConfigResult<UdpSocket> {
    let index = iface.index;
    let socket = match bind {
        SocketAddr::V4(addr) => {
            let socket = if addr.ip().is_unspecified() {
                let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(SockProto::UDP))?;
                socket.set_reuse_address(true)?;
                socket.bind_device_by_index_v4(NonZeroU32::new(index))?;
                socket.bind(&SockAddr::from(bind))?;
                socket
            } else {
                create_ipv4_rx_socket(*addr.ip(), iface, addr.port())?
            };
            set_multicast_if_by_index_v4(&socket, index)?;
            socket.set_multicast_ttl_v4(multicast_ttl.into())?;
            socket
        }
        SocketAddr::V6(addr) => {
            let socket = if addr.ip().is_unspecified() {
                let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(SockProto::UDP))?;
                socket.set_reuse_address(true)?;
                socket.bind_device_by_index_v6(NonZeroU32::new(index))?;
                socket.bind(&SockAddr::from(bind))?;
                socket
            } else {
                create_ipv6_rx_socket(*addr.ip(), iface, addr.port())?
            };
            socket.set_multicast_if_v6(index)?;
            socket.set_multicast_hops_v6(multicast_ttl.into())?;
            socket
        }
    };
    socket.set_read_timeout(None)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Select the interface for outgoing IPv4 multicast by its index only. Unlike selecting it by address,
/// this doesn't fix the source address: the kernel uses the interface's current address for every packet,
/// so the socket keeps working when the address changes (e.g. with a new DHCP lease after the link was
/// down), and it can be created while the interface has no address yet.
fn set_multicast_if_by_index_v4(socket: &Socket, index: u32) -> io::Result<()> {
    let request = libc::ip_mreqn {
        imr_multiaddr: libc::in_addr { s_addr: 0 },
        imr_address: libc::in_addr { s_addr: 0 },
        imr_ifindex: index as libc::c_int,
    };
    // SAFETY: `request` is a valid ip_mreqn that lives for the duration of the call, and its size is passed
    let res = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            (&raw const request).cast(),
            size_of::<libc::ip_mreqn>() as libc::socklen_t,
        )
    };
    if res != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The most sockets [`wait_writable`] can wait for, one per leg.
const MAX_WRITABLE_SOCKETS: usize = 2;

/// Wait until at least one of the sockets has space in its send buffer or `timeout` has passed. At most
/// two sockets are supported, so that no allocation is needed.
pub(crate) fn wait_writable<'a, S: AsRawFd + 'a>(
    sockets: impl IntoIterator<Item = &'a S>,
    timeout: Duration,
) -> io::Result<()> {
    let mut fds = [libc::pollfd {
        fd: -1,
        events: libc::POLLOUT,
        revents: 0,
    }; MAX_WRITABLE_SOCKETS];
    let mut count = 0;
    for socket in sockets {
        assert!(count < MAX_WRITABLE_SOCKETS, "too many sockets to wait for");
        fds[count].fd = socket.as_raw_fd();
        count += 1;
    }
    // round up, so short timeouts don't turn into busy polling
    let timeout_ms = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
    // SAFETY: the first `count` entries of `fds` are valid pollfds, `fds` lives for the duration of the call
    if unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, timeout_ms) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(())
}

/// Wait until at least one of the sockets is readable or the timeout has passed. Returns which sockets are
/// readable.
pub(crate) fn wait_readable<const N: usize>(
    sockets: [&impl AsRawFd; N],
    timeout: Duration,
) -> io::Result<[bool; N]> {
    let mut fds = sockets.map(|socket| libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    });
    let timeout_ms = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
    // SAFETY: `fds` is an array of N valid pollfds that lives for the duration of the call
    if unsafe { libc::poll(fds.as_mut_ptr(), N as libc::nfds_t, timeout_ms) } < 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
        return Ok([false; N]);
    }
    // errors are reported as readable, so that receiving from the socket reports them
    Ok(fds.map(|fd| fd.revents & (libc::POLLIN | libc::POLLERR) != 0))
}

/// Leave the multicast group a receive socket has joined on an interface, and join it again. Joining
/// makes the kernel report the membership right away. Switches with IGMP/MLD snooping only forward a
/// group to ports a membership was reported on, and a report sent while the interface had no link (or no
/// address) is lost; without a new one the switch only learns about the membership when its querier
/// asks next, which can take minutes.
pub(crate) fn rejoin_multicast(
    socket: &UdpSocket,
    group: IpAddr,
    iface_index: u32,
) -> io::Result<()> {
    let socket = SockRef::from(socket);
    match group {
        IpAddr::V4(group) => {
            let iface = InterfaceIndexOrAddress::Index(iface_index);
            // fails if the membership was lost, e.g. with the interface; joining restores it
            socket.leave_multicast_v4_n(&group, &iface).ok();
            socket.join_multicast_v4_n(&group, &iface)
        }
        IpAddr::V6(group) => {
            socket.leave_multicast_v6(&group, iface_index).ok();
            socket.join_multicast_v6(&group, iface_index)
        }
    }
}

/// Request a receive buffer of `size` bytes and return what the kernel reports for it: Linux reserves
/// twice the requested size, capped at twice `net.core.rmem_max`. If the request was capped, it is
/// repeated with `SO_RCVBUFFORCE`, which ignores the cap for processes with `CAP_NET_ADMIN` and fails
/// (ignored) for others. Sizes above [`MAX_RECEIVE_BUFFER_SIZE`] are reduced to it. A size of 0 restores
/// the kernel default (`net.core.rmem_default`), e.g. after a configured size has been removed.
pub fn set_receive_buffer_size(socket: &Socket, size: usize) -> io::Result<usize> {
    if size == 0 {
        return restore_default_receive_buffer_size(socket);
    }
    if size > MAX_RECEIVE_BUFFER_SIZE {
        warn!(
            "Requested receive buffer of {size} bytes reduced to the maximum of {MAX_RECEIVE_BUFFER_SIZE} bytes"
        );
    }
    let size = size.min(MAX_RECEIVE_BUFFER_SIZE);
    socket.set_recv_buffer_size(size)?;
    let reserved = socket.recv_buffer_size()?;
    if reserved >= size.saturating_mul(2) {
        return Ok(reserved);
    }
    let value = size.min(libc::c_int::MAX as usize) as libc::c_int;
    // SAFETY: `value` is a valid c_int that lives for the duration of the call, and its size is passed
    let forced = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUFFORCE,
            (&raw const value).cast(),
            size_of::<libc::c_int>() as libc::socklen_t,
        )
    } == 0;
    if forced {
        socket.recv_buffer_size()
    } else {
        Ok(reserved)
    }
}

/// Give the socket the receive buffer a new socket gets, `net.core.rmem_default`. The kernel reserves
/// twice the requested size, so half of it is requested.
fn restore_default_receive_buffer_size(socket: &Socket) -> io::Result<usize> {
    let default: usize = std::fs::read_to_string("/proc/sys/net/core/rmem_default")?
        .trim()
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    socket.set_recv_buffer_size(default / 2)?;
    socket.recv_buffer_size()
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
    use std::time::Instant;

    #[test]
    fn multicast_group_is_received_after_rejoining() {
        let lo = pnet::datalink::interfaces()
            .into_iter()
            .find(|it| it.is_loopback())
            .expect("loopback");
        let group = Ipv4Addr::new(239, 69, 251, 17);
        let rx: UdpSocket = create_ipv4_rx_socket(group, lo.clone(), 0)
            .expect("rx socket")
            .into();
        rx.set_read_timeout(Some(Duration::from_secs(1)))
            .expect("timeout");
        let port = rx.local_addr().expect("bound").port();

        rejoin_multicast(&rx, IpAddr::V4(group), lo.index).expect("rejoined");
        // also when the membership was lost
        SockRef::from(&rx)
            .leave_multicast_v4_n(&group, &InterfaceIndexOrAddress::Index(lo.index))
            .expect("left");
        rejoin_multicast(&rx, IpAddr::V4(group), lo.index).expect("joined again");

        let tx = create_tx_socket(
            SocketAddr::new(IpAddr::V4(group), port),
            lo,
            Dscp::default(),
        )
        .expect("tx");
        SockRef::from(&tx)
            .set_multicast_loop_v4(true)
            .expect("loop");
        tx.send_to(b"rtp", (group, port)).expect("sent");
        let mut buf = [0; 16];
        let (len, _) = rx.recv_from(&mut buf).expect("received after rejoining");
        assert_eq!(&buf[..len], b"rtp");
    }

    /// A connected, non-blocking socket pair whose sending end is full.
    fn full_socket_pair() -> (
        std::os::unix::net::UnixDatagram,
        std::os::unix::net::UnixDatagram,
    ) {
        let (tx, rx) = std::os::unix::net::UnixDatagram::pair().expect("socket pair");
        tx.set_nonblocking(true).expect("non-blocking");
        loop {
            match tx.send(&[0; 1024]) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        (tx, rx)
    }

    #[test]
    fn waits_until_a_socket_has_space_in_its_send_buffer() {
        let (full, rx) = full_socket_pair();
        let (also_full, _also_rx) = full_socket_pair();
        let reader = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            // drain everything, like a network interface sending out the queued packets
            rx.set_nonblocking(true).expect("non-blocking");
            let mut buf = [0; 1024];
            while rx.recv(&mut buf).is_ok() {}
            rx
        });

        let start = Instant::now();
        wait_writable([&also_full, &full], Duration::from_secs(5)).expect("waited");
        let elapsed = start.elapsed();
        let _rx = reader.join().expect("reader");

        assert!(full.send(&[1; 1024]).is_ok());
        assert!(elapsed >= Duration::from_millis(15), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }

    #[test]
    fn waiting_gives_up_when_send_buffers_stay_full() {
        let (full, _rx) = full_socket_pair();

        let start = Instant::now();
        wait_writable([&full], Duration::from_millis(20)).expect("waited");
        let elapsed = start.elapsed();

        assert_eq!(
            full.send(&[1; 1024]).expect_err("buffer is full").kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(elapsed >= Duration::from_millis(20), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(500), "{elapsed:?}");
    }

    use pnet::datalink;

    /// Sends one packet to an administratively scoped multicast group. Run with
    /// `AES67_TEST_MULTICAST_NIC=<interface> cargo test -- --ignored multicast_is_sent`.
    #[test]
    #[ignore = "sends to the network, set AES67_TEST_MULTICAST_NIC"]
    fn multicast_is_sent_from_the_interfaces_current_address() {
        let name =
            std::env::var("AES67_TEST_MULTICAST_NIC").expect("AES67_TEST_MULTICAST_NIC is set");
        let iface = datalink::interfaces()
            .into_iter()
            .find(|it| it.name == name)
            .expect("interface exists");
        let socket = create_tx_socket(
            "239.255.67.67:5004".parse().expect("address"),
            iface,
            Dscp::default(),
        )
        .expect("socket created");
        let sock_ref = socket2::SockRef::from(&socket);
        // no source address is fixed, the kernel picks the interface's current one
        assert_eq!(
            sock_ref.multicast_if_v4().expect("multicast interface"),
            Ipv4Addr::UNSPECIFIED
        );
        socket
            .send_to(&[0; 16], "239.255.67.67:5004")
            .expect("sent");
    }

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
            let socket =
                create_tx_socket(target, loopback(), Dscp::default()).expect("socket created");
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
    fn tx_socket_marks_packets_with_the_dscp() {
        let dscp = Dscp::new(46).expect("valid DSCP");
        let v4 = create_tx_socket(
            "239.255.67.67:5004".parse().expect("address"),
            loopback(),
            dscp,
        )
        .expect("socket created");
        assert_eq!(SockRef::from(&v4).tos_v4().expect("TOS"), 0xb8);
        let v6 = create_tx_socket(
            "[ff15::67]:5004".parse().expect("address"),
            loopback(),
            dscp,
        )
        .expect("socket created");
        assert_eq!(SockRef::from(&v6).tclass_v6().expect("traffic class"), 0xb8);
    }

    #[test]
    fn tx_socket_uses_the_multicast_ttl() {
        let v4 = SocketAddr::from((Ipv4Addr::new(239, 255, 67, 67), 5004));
        let v6 = SocketAddr::from(("ff15::1".parse::<Ipv6Addr>().expect("ip"), 5004));

        let socket = create_tx_socket(v4, loopback(), Dscp::default()).expect("socket created");
        let ttl = SockRef::from(&socket).multicast_ttl_v4().expect("ttl");
        assert_eq!(ttl, u32::from(DEFAULT_MULTICAST_TTL));

        let socket =
            create_tx_socket_with_ttl(v4, loopback(), Dscp::default(), 5).expect("socket created");
        assert_eq!(SockRef::from(&socket).multicast_ttl_v4().expect("ttl"), 5);

        let socket =
            create_tx_socket_with_ttl(v6, loopback(), Dscp::default(), 7).expect("socket created");
        assert_eq!(SockRef::from(&socket).multicast_hops_v6().expect("hops"), 7);
    }

    #[test]
    fn rtcp_socket_uses_the_multicast_ttl() {
        // unspecified addresses: no multicast group needs to be joined on the loopback interface
        let v4 = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0));
        let v6 = SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0));

        let socket = create_rtcp_socket(v4, loopback(), 5).expect("socket created");
        assert_eq!(SockRef::from(&socket).multicast_ttl_v4().expect("ttl"), 5);

        let socket = create_rtcp_socket(v6, loopback(), 7).expect("socket created");
        assert_eq!(SockRef::from(&socket).multicast_hops_v6().expect("hops"), 7);
    }

    #[test]
    fn readable_sockets_are_reported() {
        let a = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bound");
        let b = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bound");
        let timeout = Duration::from_millis(10);
        assert_eq!(
            wait_readable([&a, &b], timeout).expect("poll"),
            [false, false]
        );

        let sender = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bound");
        sender
            .send_to(b"rtp", b.local_addr().expect("address"))
            .expect("sent");
        assert_eq!(
            wait_readable([&a, &b], Duration::from_secs(1)).expect("poll"),
            [false, true]
        );
    }

    #[test]
    fn receive_buffer_is_set_or_the_cap_reported() {
        let default = Socket::new(Domain::IPV4, Type::DGRAM, None)
            .expect("socket")
            .recv_buffer_size()
            .expect("default size");
        let socket = Socket::new(Domain::IPV4, Type::DGRAM, None).expect("socket");
        // small enough for any cap: the kernel reserves exactly twice the requested size
        assert_eq!(
            set_receive_buffer_size(&socket, 64 * 1024).expect("set"),
            128 * 1024
        );
        // the default size is granted or capped, and what is returned is what the kernel reports
        let reserved = set_receive_buffer_size(&socket, DEFAULT_RECEIVE_BUFFER_SIZE).expect("set");
        assert_eq!(reserved, socket.recv_buffer_size().expect("size"));
        assert!(reserved > default, "{reserved} <= {default}");

        // 0 restores what a new socket gets
        assert_eq!(set_receive_buffer_size(&socket, 0).expect("set"), default);
        assert_eq!(socket.recv_buffer_size().expect("size"), default);

        // never more than the maximum, also where SO_RCVBUFFORCE succeeds
        let reserved = set_receive_buffer_size(&socket, usize::MAX / 4).expect("set");
        assert!(reserved <= 2 * MAX_RECEIVE_BUFFER_SIZE, "{reserved}");
    }

    #[test]
    fn rx_socket_gets_the_receive_buffer() {
        let source = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let kernel_default = Socket::new(Domain::IPV4, Type::DGRAM, None)
            .expect("socket")
            .recv_buffer_size()
            .expect("default size");
        let size = |socket: &UdpSocket| SockRef::from(socket).recv_buffer_size().expect("size");

        let socket =
            create_rx_socket_with_receive_buffer(source, loopback(), 0).expect("socket created");
        assert_eq!(size(&socket), kernel_default);

        let socket = create_rx_socket_with_receive_buffer(source, loopback(), 96 * 1024)
            .expect("socket created");
        assert_eq!(size(&socket), 192 * 1024);

        let socket = create_rx_socket(source, loopback()).expect("socket created");
        assert!(size(&socket) > kernel_default);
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
